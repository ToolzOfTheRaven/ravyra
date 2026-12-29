//! The `App` root: construction and the trivial questions it answers.

use crate::tui::render::kitty;
use ratatui::layout::Rect;
use ravyra_infrastructure::compaction;
use ravyra_infrastructure::models::ModelConfig;
use std::path::PathBuf;
use std::time::Instant;

use super::App;
use super::git::detect_git_branch;
use super::model::AgentState;
use super::{recall, throughput::Throughput};
impl App {
    #[allow(clippy::too_many_arguments)]
    pub fn new_with_vision(
        model: String,
        base_url: String,
        thinking: ravyra_infrastructure::models::ThinkingMode,
        vision: ravyra_infrastructure::models::VisionMode,
        workdir: PathBuf,
        home: PathBuf,
        user_name: String,
        server_context: Option<usize>,
        model_supports_images: bool,
    ) -> Self {
        let context_window = compaction::resolve_context_window(server_context);
        // Read before `home` is moved into the struct below: the panel's Recall
        // section needs the same directory the stores live in.
        let recall = recall::read(&home);
        // Seeded from the display fields so the field is never empty; startup
        // immediately replaces it with the real config via `set_model_config`,
        // which is the one that carries the API key.
        let model_config =
            ModelConfig::new_with_vision(base_url.clone(), model.clone(), thinking, vision);
        Self {
            model,
            base_url: Some(base_url),
            thinking: Some(thinking.label().to_string()),
            model_config,
            home,
            user_name,
            dialog: None,
            preview: None,
            opening_theme: None,
            workdir: workdir.clone(),
            state: AgentState::Idle,
            transcript: Vec::new(),
            queue: Vec::new(),
            queue_on_hold: false,
            cancel_pending: false,
            input: String::new(),
            cursor: 0,
            attachments: Vec::new(),
            palette_sel: 0,
            skill_commands: Vec::new(),
            history: Vec::new(),
            history_pos: None,
            scroll: 0,
            auto_scroll: true,
            max_scroll: 0,
            scroll_target: 0,
            streaming: None,
            session_tokens: 0,
            stream_weighted: 0,
            throughput: Throughput::default(),
            git_branch: detect_git_branch(&workdir),
            git_branch_checked: Instant::now(),
            recall,
            context_window,
            chat_area: Rect::default(),
            input_area: Rect::default(),
            view_scroll: 0,
            new_output: false,
            selection: None,
            pending_drag: None,
            pending_scrollbar_drag: None,
            compacting: false,
            compaction_started: None,
            vision,
            model_supports_images,
            inline_images: false,
            image_anchors: Vec::new(),
            born: Instant::now(),
        }
    }

    /// Set inline-image mode from terminal capability (called by the TUI at
    /// startup). Off renders a labeled text placeholder instead of layers.
    pub fn set_inline_images(&mut self, on: bool) {
        self.inline_images = on;
    }

    /// Replace the active model configuration.
    ///
    /// Called at startup with the config loaded from `models.yaml` (which is
    /// where the endpoint and the API key live), and by `UiEvent::ModelChanged`
    /// so the view always seeds `/model` from what the worker actually confirmed
    /// rather than from the strings the status bar happens to show.
    pub fn set_model_config(&mut self, cfg: ModelConfig) {
        self.model_config = cfg;
    }

    /// Terminal-absolute image anchors from the most recent render; the
    /// event loop passes them to the graphics layer after each draw.
    pub fn image_anchors(&self) -> &[kitty::ImageAnchor] {
        &self.image_anchors
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.state, AgentState::Thinking | AgentState::Running)
    }
}
