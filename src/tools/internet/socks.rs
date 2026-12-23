//! A loopback SOCKS5 relay in front of the embedded Tor client.
//!
//! yt-dlp (and anything else that speaks SOCKS) cannot drive an in-process
//! Arti client, and arti-client 0.49 exports no proxy listener. So ravyra runs
//! the thinnest possible one here: bind 127.0.0.1, accept SOCKS5 CONNECTs,
//! and hand every requested `host:port` to [`TorClient::connect`].
//!
//! Two properties matter more than the code does:
//!
//! * **The bind address is hard-coded to loopback.** The relay is not a
//!   general-purpose proxy and must never be reachable from the LAN — a
//!   neighbour's machine would otherwise get ravyra's Tor exit for free.
//! * **Hostnames are never resolved locally.** `TorClient::connect` takes the
//!   name as a string precisely so DNS happens on the far side of the circuit;
//!   resolving here would leak the hostname (and the timing) to the local
//!   resolver, which is the one thing a Tor client exists to avoid.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use arti_client::{DataStream, TorClient};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tor_rtcompat::PreferredRuntime;

/// The only address this relay ever listens on.
const LISTEN_IP: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);
/// How long a single CONNECT may take to establish its Tor circuit.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// How long a relayed connection may go without moving a byte before it is
/// dropped. Circuits go stale, and a stream that neither side ever finishes
/// would otherwise hold a worker forever.
///
/// This bounds *silence*, not duration: a download that trickles along for an
/// hour is healthy and stays. See [`pump`].
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// How much one relayed chunk may carry before the pump looks at the clock.
const CHUNK: usize = 16 * 1024;

/// SOCKS5 reply codes this relay can emit. Only the two it actually needs are
/// defined: a code that is never sent is a code nobody can reason about.
mod reply {
    pub const SUCCEEDED: u8 = 0x00;
    pub const HOST_UNREACHABLE: u8 = 0x04;
}

/// One relay: the shared Tor client plus its counters.
///
/// The client sits behind a lock rather than being fixed at start-up, because a
/// relay whose exit has gone bad has to be *pointed* somewhere else: see
/// [`Relay::rotate_client`]. The lock is held only for the instant a connection
/// clones its handle, never across a relayed byte, so the pump pays nothing.
pub struct Relay {
    client: RwLock<Arc<TorClient<PreferredRuntime>>>,
    accepted: AtomicU64,
    failed: AtomicU64,
    stopped: AtomicBool,
    /// Serialises rotations against each other, so two concurrent retries
    /// cannot swap the client twice and count one rotation.
    rotation: Mutex<()>,
}

/// A running relay: the bound address, the counters, and the accept task.
pub struct RelayHandle {
    /// The `127.0.0.1:port` a SOCKS client should be pointed at.
    pub addr: SocketAddr,
    relay: Arc<Relay>,
    accept_task: tokio::task::JoinHandle<()>,
}

impl RelayHandle {
    /// Stop relaying: the accept loop returns and the port stops answering.
    ///
    /// Idempotent, and safe to call from a shutdown path that may run after the
    /// task has already finished.
    pub fn stop(&self) {
        self.relay.stop();
        self.accept_task.abort();
    }

    /// Send the relay's next connections over a fresh Tor circuit.
    ///
    /// The port does not change, so a proxy address already handed to a child
    /// process stays valid; only the route underneath it is new.
    pub fn rotate(&self, client: Arc<TorClient<PreferredRuntime>>) {
        self.relay.rotate_client(client);
    }
}

impl Relay {
    fn new(client: Arc<TorClient<PreferredRuntime>>) -> Self {
        Self {
            client: RwLock::new(client),
            accepted: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            rotation: Mutex::new(()),
        }
    }

    /// Bind the loopback listener and spawn the accept loop.
    ///
    /// Port 0 lets the kernel pick a free port, which is what makes this safe
    /// to start per agent run: no fixed port to collide with, and the real
    /// address is reported back to the caller.
    pub async fn start(client: Arc<TorClient<PreferredRuntime>>) -> Result<RelayHandle> {
        let listener = TcpListener::bind((LISTEN_IP, 0))
            .await
            .context("binding the loopback SOCKS5 relay")?;
        let addr = listener.local_addr()?;
        let relay = Arc::new(Relay::new(client));
        let accept_task = tokio::spawn(accept_loop(Arc::clone(&relay), listener));
        Ok(RelayHandle {
            addr,
            relay,
            accept_task,
        })
    }

    /// Stop accepting new connections.
    ///
    /// In-flight streams are *not* torn down here: a download in progress must
    /// survive the caller dropping the handle, and the process exit closes the
    /// rest. Idempotent, so shutdown paths can call it freely.
    pub fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
    }

    pub fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::SeqCst)
    }

    /// Point every *new* connection at a client with a fresh isolation token.
    ///
    /// Streams already pumping keep the client they cloned, which is right: a
    /// download in progress must not be yanked out from under the caller. What
    /// changes is where the next yt-dlp run lands — a different circuit, hence a
    /// different route and usually a different exit. The listener and its port
    /// are untouched, so the proxy address yt-dlp was already given stays valid.
    pub fn rotate_client(&self, client: Arc<TorClient<PreferredRuntime>>) {
        let _guard = self.rotation.lock().unwrap_or_else(|e| e.into_inner());
        let mut slot = self.client.write().unwrap_or_else(|e| e.into_inner());
        *slot = client;
    }
}

/// Accept connections until the relay is stopped or the listener dies.
async fn accept_loop(relay: Arc<Relay>, listener: TcpListener) {
    loop {
        if relay.is_stopped() {
            return;
        }
        match listener.accept().await {
            Ok((stream, _peer)) => {
                // Clone per connection: the spawned task outlives this iteration,
                // and the counters are shared with the handle the caller holds.
                // The peer address is deliberately not logged — the relay has no
                // business keeping a record of who connected through it.
                let relay = Arc::clone(&relay);
                // Read the *current* client per connection rather than capturing
                // one at start-up: that is what lets a rotation take effect on
                // the next connection without disturbing this one.
                let client = Arc::clone(&relay.client.read().unwrap_or_else(|e| e.into_inner()));
                tokio::spawn(async move {
                    if serve_connection(client, stream).await.is_err() {
                        relay.failed.fetch_add(1, Ordering::Relaxed);
                    } else {
                        relay.accepted.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            Err(error) => {
                // m2: through the sink. The relay task outlives the turn that
                // started it, so this fires while the TUI is drawing.
                crate::notify::note(format!("ravyra: SOCKS5 relay accept loop ended: {error}"));
                return;
            }
        }
    }
}

/// Drive one client connection through the SOCKS5 handshake into a relay.
async fn serve_connection(
    client: Arc<TorClient<PreferredRuntime>>,
    mut stream: TcpStream,
) -> Result<()> {
    negotiate(&mut stream).await?;
    let (host, port) = match read_request(&mut stream).await? {
        Some(target) => target,
        None => return Ok(()), // client hung up mid-handshake; nothing to relay
    };
    // A tuple is not `Display`, and every message below needs to name the target.
    let target = format!("{host}:{port}");

    let upstream =
        match tokio::time::timeout(CONNECT_TIMEOUT, client.connect((host.as_str(), port))).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(error)) => {
                // Report the failure to the client instead of just closing: yt-dlp
                // turns "host unreachable" into a useful message, while a bare EOF
                // looks like a crashed proxy.
                relay_failure(&mut stream, &target, &error.to_string()).await?;
                return Err(anyhow!("Tor could not reach {target}: {error:#}"));
            }
            Err(_) => {
                relay_failure(&mut stream, &target, "circuit timed out").await?;
                bail!(
                    "opening a Tor circuit to {target} timed out after {} s",
                    CONNECT_TIMEOUT.as_secs()
                );
            }
        };

    stream.write_all(&reply_bytes(reply::SUCCEEDED)).await?;
    stream.flush().await?;
    pump(stream, upstream).await
}

/// SOCKS5 greeting: offer "no authentication" and accept nothing else.
///
/// No-auth is the only method because the authentication itself is the Tor
/// circuit — a username/password field would be decoration, and offering it
/// would invite clients to send credentials ravyra has no use for.
async fn negotiate<S>(stream: &mut S) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut header = [0u8; 2];
    stream
        .read_exact(&mut header)
        .await
        .context("reading the SOCKS5 greeting")?;
    if header[0] != 0x05 {
        bail!("not a SOCKS5 client — version byte is {}", header[0]);
    }
    let method_count = header[1] as usize;
    let mut methods = vec![0u8; method_count];
    if method_count > 0 {
        stream.read_exact(&mut methods).await?;
    }
    let no_auth = methods.contains(&0x00);
    // Always answer, even on refusal: a client waiting for a reply would hang
    // until its own timeout otherwise.
    let chosen = if no_auth { 0x00 } else { 0xFF };
    stream.write_all(&[0x05, chosen]).await?;
    stream.flush().await?;
    if !no_auth {
        bail!(
            "the SOCKS5 client offered methods {methods:?} but ravyra only accepts 'no authentication'"
        );
    }
    Ok(())
}

/// Fill `buf` completely, treating a clean peer shutdown as EOF rather than error.
///
/// `read_exact` reports a short read as `Err(early eof)`, which would turn every
/// client that hangs up mid-request into a counted failure. The first read of a
/// request is the one place a disconnect is expected, so it uses `read` and maps
/// `Ok(0)` to `None`; later reads still require the full bytes, because a
/// truncated address or port is a protocol violation, not a disconnect.
async fn read_request<S>(stream: &mut S) -> Result<Option<(String, u16)>>
where
    S: AsyncRead + Unpin,
{
    let mut head = [0u8; 4];
    let filled = stream
        .read(&mut head)
        .await
        .context("reading the SOCKS5 request")?;
    if filled == 0 {
        return Ok(None);
    }
    if filled < head.len() {
        bail!(
            "the client sent {filled} of {} request bytes and then stopped",
            head.len()
        );
    }
    if head[0] != 0x05 {
        bail!("SOCKS5 request with unexpected version {}", head[0]);
    }
    if head[1] != 0x01 {
        bail!(
            "unsupported SOCKS5 command {} — only CONNECT (0x01) is relayed; \
             BIND and UDP ASSOCIATE have no meaning over a Tor stream",
            head[1]
        );
    }
    // RSV is reserved and must be zero; we ignore it rather than rejecting, since
    // clients differ in whether they send it at all.
    match head[3] {
        0x01 => {
            let mut addr = [0u8; 4];
            stream.read_exact(&mut addr).await?;
            Ok(Some((
                format_ip(IpAddr::from(addr)),
                read_port(stream).await?,
            )))
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            let mut domain = vec![0u8; len[0] as usize];
            stream.read_exact(&mut domain).await?;
            let host = String::from_utf8_lossy(&domain).into_owned();
            Ok(Some((host, read_port(stream).await?)))
        }
        0x04 => bail!("IPv6 targets (ATYP 4) are not supported by the Tor relay"),
        other => bail!("unsupported SOCKS5 address type {other:#04x}"),
    }
}

async fn read_port<S>(stream: &mut S) -> Result<u16>
where
    S: AsyncRead + Unpin,
{
    let mut port = [0u8; 2];
    stream.read_exact(&mut port).await?;
    Ok(u16::from_be_bytes(port))
}

fn format_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => v6.to_string(),
    }
}

/// A SOCKS5 CONNECT reply: VER, RSV, RSP, ATYP, then a zeroed bound address.
///
/// The leading `0x05` is the version byte a client checks before it looks at
/// anything else. Sending the reply code first makes the client read `0x00` as
/// the version and abort the connection — even though the relay reached the
/// target and the circuit is perfectly good. The bound address is left zeroed
/// because the relay does not know one: the client is told nothing about the
/// far end on purpose.
fn reply_bytes(code: u8) -> [u8; 10] {
    [
        0x05, // VER
        0x00, // RSV
        code, // RSP
        0x01, // ATYP: IPv4
        0, 0, 0, 0, // BND.ADDR
        0, 0, // BND.PORT
    ]
}

/// Reply with a failure code and close.
async fn relay_failure<S>(stream: &mut S, target: &str, reason: &str) -> Result<()>
where
    S: AsyncWrite + Unpin,
{
    // m2: a refusal happens inside a running tool call; stderr would land in
    // the middle of the frame.
    crate::notify::note(format!("ravyra: SOCKS5 relay refusing {target}: {reason}"));
    let response = reply_bytes(reply::HOST_UNREACHABLE);
    let _ = stream.write_all(&response).await;
    let _ = stream.flush().await;
    Ok(())
}

/// The pump's heartbeat: milliseconds since the pump started, stamped by
/// whichever direction last moved a byte.
type Heartbeat = Arc<AtomicU64>;

/// How long the pump has relayed nothing, in milliseconds.
///
/// The heartbeat is a timestamp rather than a counter, so this is a subtraction:
/// no reset bookkeeping, and a direction that wakes up simply moves the mark.
fn quiet_for(started: Instant, heartbeat: &Heartbeat) -> u64 {
    started.elapsed().as_millis() as u64 - heartbeat.load(Ordering::Relaxed)
}

/// Resolve once the connection has relayed nothing for [`IDLE_TIMEOUT`].
///
/// Sleeps to the next deadline instead of polling: if a byte lands first, the
/// next pass simply recomputes a longer wait.
async fn idle_watch(started: Instant, heartbeat: &Heartbeat) {
    loop {
        let quiet = Duration::from_millis(quiet_for(started, heartbeat));
        let remaining = IDLE_TIMEOUT.saturating_sub(quiet);
        if remaining.is_zero() {
            return;
        }
        tokio::time::sleep(remaining).await;
    }
}

/// Copy `reader` into `writer` until the reader ends, stamping the heartbeat
/// with every chunk moved.
///
/// This is `tokio::io::copy` written out by hand for one reason: `copy` hides
/// its reads, and the pump cannot notice idleness in bytes it never sees.
async fn relay_bytes<R, W>(
    reader: &mut R,
    writer: &mut W,
    started: Instant,
    heartbeat: &Heartbeat,
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffer = vec![0u8; CHUNK];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        writer.write_all(&buffer[..read]).await?;
        heartbeat.store(started.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

/// Copy bytes in both directions until either side finishes.
///
/// Each endpoint is split into read/write halves first, so a direction that
/// finishes does not leave the other one wedged. A third branch watches for
/// silence: when neither side has moved for [`IDLE_TIMEOUT`] the connection is
/// hung, and dropping it frees the worker.
///
/// Idleness is measured across the *connection*, not per direction. A client
/// waiting on a slow origin, or an origin thinking before it answers, is
/// healthy — timing a direction on its own would kill every slow download.
async fn pump(client: TcpStream, upstream: DataStream) -> Result<()> {
    let (mut client_read, mut client_write) = tokio::io::split(client);
    let (mut upstream_read, mut upstream_write) = tokio::io::split(upstream);
    let started = Instant::now();
    let heartbeat: Heartbeat = Arc::new(AtomicU64::new(0));

    tokio::select! {
        result = relay_bytes(&mut client_read, &mut upstream_write, started, &heartbeat) => {
            result.context("relaying client bytes into the Tor circuit")?;
        }
        result = relay_bytes(&mut upstream_read, &mut client_write, started, &heartbeat) => {
            result.context("relaying Tor bytes back to the client")?;
        }
        _ = idle_watch(started, &heartbeat) => {
            bail!(
                "dropping a connection that relayed nothing for {} s",
                IDLE_TIMEOUT.as_secs()
            );
        }
    }
    Ok(())
}

/// The `127.0.0.1:port` string yt-dlp's `--proxy` flag wants.
pub fn proxy_arg(addr: SocketAddr) -> String {
    format!("socks5://{addr}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Backdate a start time far enough that the heartbeat decides the answer.
    fn long_ago(millis: u64) -> Instant {
        Instant::now() - Duration::from_millis(millis)
    }

    #[test]
    fn a_connection_that_moved_a_moment_ago_is_not_hung() {
        let started = long_ago(180_000);
        let heartbeat = Arc::new(AtomicU64::new(179_000));
        assert!(quiet_for(started, &heartbeat) < IDLE_TIMEOUT.as_millis() as u64);
    }

    #[test]
    fn a_connection_that_has_gone_silent_is_hung() {
        let started = long_ago(180_000);
        let heartbeat = Arc::new(AtomicU64::new(0));
        assert!(quiet_for(started, &heartbeat) >= IDLE_TIMEOUT.as_millis() as u64);
    }

    #[test]
    fn the_relay_listens_only_on_loopback() {
        assert!(LISTEN_IP.is_loopback());
    }

    #[test]
    fn proxy_arg_is_a_socks5_url() {
        let addr: SocketAddr = "127.0.0.1:9050".parse().unwrap();
        assert_eq!(proxy_arg(addr), "socks5://127.0.0.1:9050");
    }

    /// One end each for a scripted client and the relay, joined by an in-memory
    /// pipe.
    ///
    /// Both ends stay whole `DuplexStream`s rather than split halves: the
    /// handshake needs to write a greeting *and* read the reply on the same
    /// handle, and `tokio::io::split` hands back `(ReadHalf, WriteHalf)` —
    /// binding those in the other order silently reads back the bytes you sent
    /// yourself, which misreports the handshake and blocks whenever the byte
    /// you wait for never arrives.
    fn duplex_pair() -> (tokio::io::DuplexStream, tokio::io::DuplexStream) {
        tokio::io::duplex(4096)
    }

    #[tokio::test]
    async fn the_greeting_selects_no_authentication() {
        // `negotiate` writes the method selection on the relay side; the client
        // half reads it back. Both halves must stay alive, or the pipe closes
        // before the reply lands.
        let (mut relay, mut client) = duplex_pair();
        let task = tokio::spawn(async move {
            // 0x05, one method count, method 0x00.
            client.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
            negotiate(&mut relay).await.unwrap();
            let mut reply = [0u8; 2];
            client.read_exact(&mut reply).await.unwrap();
            reply
        });
        assert_eq!(task.await.unwrap(), [0x05, 0x00]);
    }

    #[tokio::test]
    async fn a_client_offering_only_password_auth_is_refused() {
        let (mut relay, mut client) = duplex_pair();
        let task = tokio::spawn(async move {
            // Method 0x02 (username/password) is not offered by ravyra.
            client.write_all(&[0x05, 0x01, 0x02]).await.unwrap();
            // `negotiate` owns the whole greeting: it reads the header *and* the
            // method list, and answers the refusal even though it fails — a
            // silent close would hang the client until its own timeout.
            let error = negotiate(&mut relay).await.unwrap_err().to_string();
            let mut reply = [0u8; 2];
            client.read_exact(&mut reply).await.unwrap();
            (reply, error)
        });
        let (reply, error) = task.await.unwrap();
        assert_eq!(reply, [0x05, 0xFF]);
        assert!(error.contains("no authentication"));
    }

    #[tokio::test]
    async fn a_non_socks5_greeting_is_rejected() {
        let (mut relay, mut client) = duplex_pair();
        let task = tokio::spawn(async move {
            client.write_all(&[0x04, 0x00]).await.unwrap();
            negotiate(&mut relay).await.unwrap_err().to_string()
        });
        assert!(task.await.unwrap().contains("not a SOCKS5 client"));
    }

    #[tokio::test]
    async fn a_domain_request_is_parsed_without_resolving_it() {
        let (mut relay, mut client) = duplex_pair();
        let task = tokio::spawn(async move {
            // CONNECT, ATYP 3 (domain), "example.onion", port 443.
            let host = "example.onion";
            client
                .write_all(&[0x05, 0x01, 0x00, 0x03, host.len() as u8])
                .await
                .unwrap();
            client.write_all(host.as_bytes()).await.unwrap();
            client.write_all(&[0x01, 0xBB]).await.unwrap();
            read_request(&mut relay).await.unwrap()
        });
        assert_eq!(
            task.await.unwrap(),
            Some(("example.onion".to_string(), 443))
        );
    }

    #[tokio::test]
    async fn an_ipv4_request_is_parsed_as_a_literal_address() {
        let (mut relay, mut client) = duplex_pair();
        let task = tokio::spawn(async move {
            client
                .write_all(&[0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, 0x05, 0x02])
                .await
                .unwrap();
            read_request(&mut relay).await.unwrap()
        });
        assert_eq!(task.await.unwrap(), Some(("127.0.0.1".to_string(), 1282)));
    }

    #[tokio::test]
    async fn udp_associate_and_ipv6_are_refused_by_name() {
        let (mut relay, mut client) = duplex_pair();
        let udp = tokio::spawn(async move {
            client.write_all(&[0x05, 0x02, 0x00, 0x01]).await.unwrap();
            read_request(&mut relay).await.unwrap_err().to_string()
        });
        assert!(udp.await.unwrap().contains("only CONNECT"));

        let (mut relay, mut client) = duplex_pair();
        let v6 = tokio::spawn(async move {
            client.write_all(&[0x05, 0x01, 0x00, 0x04]).await.unwrap();
            read_request(&mut relay).await.unwrap_err().to_string()
        });
        assert!(v6.await.unwrap().contains("IPv6"));
    }

    #[tokio::test]
    async fn a_client_that_hangs_up_mid_request_is_not_an_error() {
        let (mut relay, client) = duplex_pair();
        // The peer has to actually go away. Keeping the write half alive leaves
        // the pipe open, and `read_exact` then waits for bytes nobody sends.
        drop(client);
        // Zero bytes read == the peer closed; that is a normal disconnect, not
        // a failure worth counting or logging.
        assert!(read_request(&mut relay).await.unwrap().is_none());
    }

    #[test]
    fn a_reply_carries_the_version_byte_before_the_code() {
        // Regression: the reply used to start with RSP, so every client read the
        // code as the version and failed with "wrong version" even though the
        // Tor circuit had opened fine.
        let reply = reply_bytes(reply::SUCCEEDED);
        assert_eq!(reply, [0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            reply_bytes(reply::HOST_UNREACHABLE)[2],
            reply::HOST_UNREACHABLE
        );
    }

    #[tokio::test]
    async fn a_failure_reply_names_the_target_and_carries_the_code() {
        let (mut relay, mut client) = duplex_pair();
        let task = tokio::spawn(async move {
            relay_failure(&mut relay, "example.onion:443", "circuit timed out")
                .await
                .unwrap();
            let mut reply = [0u8; 10];
            client.read_exact(&mut reply).await.unwrap();
            reply
        });
        let reply = task.await.unwrap();
        // VER first, then the code: a client validates the version byte before
        // it ever looks at RSP.
        assert_eq!(reply[0], 0x05);
        assert_eq!(reply[2], reply::HOST_UNREACHABLE);
    }
}
