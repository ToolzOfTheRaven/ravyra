//! MCP stdio transport: a JSON-RPC 2.0 client over a child process's stdin/stdout.
//!
//! MCP's stdio transport is newline-delimited JSON — unlike LSP, there is no
//! `Content-Length` framing. One reader task owns stdout and routes responses
//! to the pending request that owns each numeric id; one stderr task keeps a
//! short tail so a failed launch (missing `npx`, bad package name, crashed
//! server) can report the *real* cause instead of "connection closed".
//!
//! The child is placed in its own process group so shutdown reaches scripts
//! that spawned grandchildren (`npx` → `node`), the same way `bash` kills its
//! process tree.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{oneshot, Mutex, OnceCell};

use super::config::McpServerConfig;

/// MCP protocol version this client advertises. 2024-11-05 is the broadest
/// common denominator across official and community MCP SDKs.
pub const PROTOCOL_VERSION: &str = "2024-11-05";

/// Timeout for `initialize` and `tools/list`. A server that cannot answer
/// these in 30 seconds is broken, not slow.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Timeout for one `tools/call`. MCP tools can do real work (queries, builds),
/// so this is deliberately longer than the handshake, while Esc can still
/// interrupt a call from outside via the worker's cancel flag.
const CALL_TIMEOUT: Duration = Duration::from_secs(180);

/// How many stderr lines to retain for failure diagnostics.
const STDERR_TAIL: usize = 20;

/// Result of a JSON-RPC response, as delivered to the waiting request.
type Response = std::result::Result<Value, String>;

/// A live stdio MCP server.
#[derive(Debug)]
pub struct McpClient {
    name: String,
    stdin: Mutex<ChildStdin>,
    child: Mutex<Child>,
    next_id: AtomicU64,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Response>>>>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
    /// Whether the reader task has ended (server closed stdout / died).
    closed: OnceCell<()>,
}

impl McpClient {
    /// Spawn a server and complete the MCP `initialize` handshake.
    pub async fn spawn(name: &str, cfg: &McpServerConfig) -> Result<Arc<Self>> {
        let mut command = Command::new(&cfg.command);
        command
            .args(&cfg.args)
            .envs(&cfg.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        crate::tools::own_process_group(command.as_std_mut());

        let mut child = command.spawn().with_context(|| {
            format!(
                "could not start MCP server '{name}' (`{}`): check that the command exists on PATH",
                cfg.command
            )
        })?;
        let stdin = child.stdin.take().context("MCP stdin was not piped")?;
        let stdout = child.stdout.take().context("MCP stdout was not piped")?;
        let stderr = child.stderr.take().context("MCP stderr was not piped")?;

        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Response>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let stderr_tail: Arc<Mutex<VecDeque<String>>> =
            Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL)));

        let client = Arc::new(Self {
            name: name.to_string(),
            stdin: Mutex::new(stdin),
            child: Mutex::new(child),
            next_id: AtomicU64::new(1),
            pending: pending.clone(),
            stderr_tail: stderr_tail.clone(),
            closed: OnceCell::new(),
        });

        let reader_pending = pending.clone();
        let reader_name = name.to_string();
        let reader_closed = client.closed.clone();
        tokio::spawn(async move {
            read_stdout(&reader_name, stdout, reader_pending).await;
            let _ = reader_closed.set(());
        });
        let err_name = name.to_string();
        tokio::spawn(async move {
            read_stderr(&err_name, stderr, stderr_tail).await;
        });

        let init = client
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {"name": "ravyra", "version": env!("CARGO_PKG_VERSION")}
                }),
                HANDSHAKE_TIMEOUT,
            )
            .await
            .with_context(|| format!("MCP server '{name}' failed to initialize"))?;
        // A server may request a different version in its response; we accept
        // whatever it negotiated rather than failing on a compatible variant.
        if init.get("protocolVersion").is_none() {
            bail!("MCP server '{name}' answered initialize without a protocolVersion");
        }
        client
            .notify("notifications/initialized", json!({}))
            .await?;
        Ok(client)
    }

    /// Request the server's tool catalog (`tools/list`).
    pub async fn list_tools(&self) -> Result<Vec<Value>> {
        let response = self
            .request("tools/list", json!({}), HANDSHAKE_TIMEOUT)
            .await
            .with_context(|| format!("MCP server '{}' failed to list tools", self.name))?;
        response["tools"]
            .as_array()
            .cloned()
            .context("MCP tools/list returned no 'tools' array")
    }

    /// Invoke one tool (`tools/call`) and return the raw MCP result object.
    pub async fn call_tool(&self, tool: &str, arguments: Value) -> Result<Value> {
        self.request(
            "tools/call",
            json!({"name": tool, "arguments": arguments}),
            CALL_TIMEOUT,
        )
        .await
        .with_context(|| {
            format!(
                "MCP server '{}' failed while running tool '{tool}'",
                self.name
            )
        })
    }

    /// Send a JSON-RPC request and wait for its correlated response.
    async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(error) = self.write_line(&message).await {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }
        let outcome = match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(self.closed_reason().await),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(format!(
                    "MCP server '{}' did not answer '{method}' within {}s",
                    self.name,
                    timeout.as_secs()
                ))
            }
        };
        match outcome {
            Ok(value) => Ok(value),
            Err(reason) => bail!("{reason}{}", self.stderr_hint().await),
        }
    }

    /// Send a JSON-RPC notification (no id, no response expected).
    async fn notify(&self, method: &str, params: Value) -> Result<()> {
        self.write_line(&json!({"jsonrpc": "2.0", "method": method, "params": params}))
            .await
    }

    async fn write_line(&self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_string(value).context("serializing MCP JSON-RPC request")?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(line.as_bytes())
            .await
            .context("writing to MCP server stdin")?;
        stdin.flush().await.context("flushing MCP server stdin")
    }

    /// Terminate the server and its whole process group.
    pub async fn shutdown(&self) {
        #[cfg(unix)]
        {
            let pid = {
                let child = self.child.lock().await;
                child.id()
            };
            if let Some(pid) = pid {
                let _ = crate::tools::signal_process_group(pid as i32, libc::SIGTERM);
            }
        }
        let mut child = self.child.lock().await;
        let _ = child.kill().await;
        let _ = child.wait().await;
    }

    /// Reason the reader task gives when a response channel drops.
    ///
    /// Stderr is appended once by `stderr_hint`, so this stays plain.
    async fn closed_reason(&self) -> String {
        format!(
            "MCP server '{}' closed its stdout before answering",
            self.name
        )
    }

    /// Last lines of stderr, when the server printed anything useful.
    async fn stderr_hint(&self) -> String {
        let tail = self.stderr_tail.lock().await;
        if tail.is_empty() {
            String::new()
        } else {
            format!(
                "\nserver stderr: {}",
                tail.iter().cloned().collect::<Vec<_>>().join(" | ")
            )
        }
    }
}

/// Own stdout: route every response to its waiting request, and fail all
/// waiters if the stream ends.
async fn read_stdout(
    name: &str,
    stdout: tokio::process::ChildStdout,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<Response>>>>,
) {
    let mut lines = BufReader::new(stdout).lines();
    loop {
        match lines.next_line().await {
            Ok(Some(line)) if line.trim().is_empty() => continue,
            Ok(Some(line)) => match serde_json::from_str::<Value>(&line) {
                Ok(value) => dispatch_response(name, value, &pending).await,
                Err(error) => {
                    // Malformed stdout is a protocol violation, not a reason to
                    // kill the reader: a later valid response may still arrive.
                    // Routed through `notify` so a TUI screen is never smudged.
                    crate::notify::note(format!(
                        "ignoring malformed MCP output from '{name}': {error}"
                    ));
                }
            },
            Ok(None) => break,
            Err(_) => break,
        }
    }
    let reason = format!("MCP server '{name}' exited or closed stdout");
    for (_, tx) in pending.lock().await.drain() {
        let _ = tx.send(Err(reason.clone()));
    }
}

/// One JSON-RPC message: a response (numeric id, no method) resolves a
/// pending request; notifications and requests from the server are ignored.
async fn dispatch_response(
    name: &str,
    value: Value,
    pending: &Arc<Mutex<HashMap<u64, oneshot::Sender<Response>>>>,
) {
    let Some(id) = value.get("id").and_then(Value::as_u64) else {
        return;
    };
    if value.get("method").is_some() {
        return;
    }
    let tx = pending.lock().await.remove(&id);
    let Some(tx) = tx else {
        return;
    };
    let response = if let Some(error) = value.get("error") {
        let code = error["code"].as_i64().unwrap_or(-32603);
        let message = error["message"]
            .as_str()
            .unwrap_or("unknown JSON-RPC error");
        Err(format!(
            "MCP server '{name}' returned error {code}: {message}"
        ))
    } else {
        Ok(value.get("result").cloned().unwrap_or(Value::Null))
    };
    let _ = tx.send(response);
}

/// Keep a bounded tail of stderr so launch failures are explainable.
async fn read_stderr(
    name: &str,
    stderr: tokio::process::ChildStderr,
    tail: Arc<Mutex<VecDeque<String>>>,
) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim().to_string();
        if line.is_empty() {
            continue;
        }
        let mut tail = tail.lock().await;
        if tail.len() == STDERR_TAIL {
            tail.pop_front();
        }
        tail.push_back(format!("[{name}] {line}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn speaks_stdio_jsonrpc_with_a_scripted_server() {
        // A tiny Python MCP server: answers initialize, notifications/initialized,
        // tools/list and tools/call over newline-delimited JSON.
        let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if msg.get("id") is None:
        continue
    if method == "initialize":
        result = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "test", "version": "1"}}
    elif method == "tools/list":
        result = {"tools": [{"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}}]}
    elif method == "tools/call":
        result = {"content": [{"type": "text", "text": msg["params"]["arguments"]["text"]}]}
    else:
        result = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}) + "\n")
    sys.stdout.flush()
"#;
        let cfg = McpServerConfig {
            command: "python3".into(),
            args: vec!["-c".into(), script.into()],
            env: Default::default(),
            enabled: true,
        };
        let client = McpClient::spawn("echo", &cfg).await.unwrap();
        let tools = client.list_tools().await.unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "echo");
        let result = client
            .call_tool("echo", json!({"text": "hello mcp"}))
            .await
            .unwrap();
        assert_eq!(result["content"][0]["text"], "hello mcp");
        client.shutdown().await;
    }

    #[tokio::test]
    async fn reports_missing_executable_with_the_server_name() {
        let cfg = McpServerConfig {
            command: "ravyra-definitely-not-a-real-mcp-binary".into(),
            args: vec![],
            env: Default::default(),
            enabled: true,
        };
        let error = McpClient::spawn("ghost", &cfg)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("ghost"));
        assert!(error.contains("ravyra-definitely-not-a-real-mcp-binary"));
    }
}
