pub mod client;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use collections::HashMap;
use editor::{Editor, EditorEvent, ToPoint as _};
use gpui::{
    Action, AnyElement, App, AppContext as _, ClipboardItem, Context, ElementId, Entity,
    EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, KeyContext,
    ParentElement, Pixels, Render, ScrollHandle, SharedString, StatefulInteractiveElement as _,
    Styled, Subscription, Task, WeakEntity, Window, actions, div, px,
};
use language::LanguageRegistry;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use project::ProjectPath;
use theme::ActiveTheme as _;
use ui::{
    Button, ButtonSize, ButtonStyle, Color, Icon, IconButton, IconName, IconSize, Label, LabelSize,
    ScrollAxes, Scrollbars, Tooltip, WithScrollbar as _, prelude::*,
};
use util::ResultExt as _;
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use crate::client::{
    CliOrcaTransport, DEFAULT_TRANSCRIPT_LIMIT, DisplayTranscriptItem, MAX_TRANSCRIPT_LIMIT,
    OrcaAgentSession, OrcaAgentState, OrcaApiError, OrcaInstalledAgent, OrcaRuntimeStatus,
    OrcaTranscript, OrcaTransport, current_epoch_millis, group_transcript_entries,
};

const ORCA_PANEL_KEY: &str = "OrcaPanel";
const DEFAULT_PANEL_WIDTH: Pixels = px(560.);
const DEFAULT_PANEL_HEIGHT: Pixels = px(360.);
const MIN_PANEL_WIDTH: Pixels = px(320.);
const FAST_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const IDLE_POLL_INTERVAL: Duration = Duration::from_secs(5);

actions!(
    orca_panel,
    [
        /// Toggles the Orca Chats panel.
        Toggle,
        /// Toggles focus on the Orca Chats panel.
        ToggleFocus,
        /// Refreshes Orca chat sessions and the active transcript.
        Refresh,
        /// Sends the drafted reply to the selected Orca chat.
        SendMessage,
        /// Sends the drafted reply with `--now` to steer an active turn.
        SendMessageNow,
        /// Shows or hides the Orca sessions list sidebar.
        ToggleSessionList,
        /// Toggles filtering sessions to the active workspace.
        ToggleWorkspaceFilter,
        /// Toggles the inline new Orca chat launcher bar.
        ToggleNewChatBar,
        /// Inserts the active editor file path and line range into the composer.
        InsertActiveFileContext,
        /// Copies the selected Orca session ID to the clipboard.
        CopySessionId,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        let workspace_handle = cx.weak_entity();
        let panel = cx.new(|cx| OrcaPanel::new(workspace_handle, window, cx));
        workspace.add_panel(panel, window, cx);
        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<OrcaPanel>(window, cx);
        });
        workspace.register_action(|workspace, _: &Toggle, window, cx| {
            workspace.toggle_panel_focus::<OrcaPanel>(window, cx);
        });
    })
    .detach();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionFilter {
    Chats,
    Working,
    All,
}

impl SessionFilter {
    fn label(self) -> &'static str {
        match self {
            Self::Chats => "Chats",
            Self::Working => "Working",
            Self::All => "All",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ConnectionState {
    Connecting,
    Connected(OrcaRuntimeStatus),
    Offline(String),
}

#[derive(Debug, Clone)]
struct PendingOutboundMessage {
    session_id: String,
    text: String,
    status_label: String,
    steer_now: bool,
}

#[derive(Debug, Clone)]
struct StatusNotice {
    message: String,
    is_error: bool,
}

struct RenderedTranscriptEntry {
    item: DisplayTranscriptItem,
    markdown: Option<Entity<Markdown>>,
}

pub struct OrcaPanel {
    workspace: WeakEntity<Workspace>,
    transport: Arc<dyn OrcaTransport>,
    focus_handle: FocusHandle,
    dock_position: DockPosition,
    is_active: bool,
    is_zoomed: bool,
    flexible_size: bool,

    connection_state: ConnectionState,
    sessions: Vec<OrcaAgentSession>,
    selected_session_id: Option<String>,
    session_filter: SessionFilter,
    workspace_only: bool,
    show_session_list: bool,
    show_tools: bool,

    search_editor: Entity<Editor>,
    composer_editor: Entity<Editor>,
    new_chat_prompt_editor: Entity<Editor>,
    steer_now: bool,
    sending_message: bool,
    launching_chat: bool,

    transcript_limit: usize,
    transcript: Option<OrcaTranscript>,
    rendered_entries: Vec<RenderedTranscriptEntry>,
    transcript_error: Option<String>,
    transcript_loading: bool,
    transcript_request_generation: u64,
    pending_outbound: Vec<PendingOutboundMessage>,

    installed_agents: Vec<OrcaInstalledAgent>,
    installed_agents_loaded: bool,
    show_new_chat_bar: bool,
    selected_launch_agent: Option<String>,

    status_notice: Option<StatusNotice>,
    sessions_loading: bool,
    sessions_refresh_in_flight: bool,
    transcript_refresh_in_flight: bool,

    sessions_scroll_handle: ScrollHandle,
    transcript_scroll_handle: ScrollHandle,

    poll_task: Option<Task<()>>,
    _sessions_task: Option<Task<()>>,
    _transcript_task: Option<Task<()>>,
    _send_task: Option<Task<()>>,
    _launch_task: Option<Task<()>>,
    _installed_agents_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for OrcaPanel {}

impl Focusable for OrcaPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl OrcaPanel {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_transport(workspace, Arc::new(CliOrcaTransport::new()), window, cx)
    }

    pub fn new_with_transport(
        workspace: WeakEntity<Workspace>,
        transport: Arc<dyn OrcaTransport>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();

        let search_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Filter Orca chats…", window, cx);
            editor
        });

        let composer_editor = cx.new(|cx| {
            let mut editor = Editor::auto_height(2, 6, window, cx);
            editor.set_placeholder_text(
                "Reply to Orca chat… (Enter to send, Shift+Enter for newline)",
                window,
                cx,
            );
            editor.set_soft_wrap();
            editor.set_show_indent_guides(false, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.disable_mouse_wheel_zoom();
            editor
        });

        let new_chat_prompt_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Optional opening prompt for new chat…", window, cx);
            editor
        });

        let search_sub = cx.subscribe(&search_editor, |_this, _editor, event: &EditorEvent, cx| {
            if matches!(event, EditorEvent::BufferEdited) {
                cx.notify();
            }
        });

        let composer_sub = cx.subscribe(
            &composer_editor,
            |_this, _editor, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::BufferEdited) {
                    cx.notify();
                }
            },
        );

        Self {
            workspace,
            transport,
            focus_handle,
            dock_position: DockPosition::Right,
            is_active: false,
            is_zoomed: false,
            flexible_size: false,
            connection_state: ConnectionState::Connecting,
            sessions: Vec::new(),
            selected_session_id: None,
            session_filter: SessionFilter::Chats,
            workspace_only: false,
            show_session_list: true,
            show_tools: true,
            search_editor,
            composer_editor,
            new_chat_prompt_editor,
            steer_now: false,
            sending_message: false,
            launching_chat: false,
            transcript_limit: DEFAULT_TRANSCRIPT_LIMIT,
            transcript: None,
            rendered_entries: Vec::new(),
            transcript_error: None,
            transcript_loading: false,
            transcript_request_generation: 0,
            pending_outbound: Vec::new(),
            installed_agents: Vec::new(),
            installed_agents_loaded: false,
            show_new_chat_bar: false,
            selected_launch_agent: None,
            status_notice: None,
            sessions_loading: false,
            sessions_refresh_in_flight: false,
            transcript_refresh_in_flight: false,
            sessions_scroll_handle: ScrollHandle::new(),
            transcript_scroll_handle: ScrollHandle::new(),
            poll_task: None,
            _sessions_task: None,
            _transcript_task: None,
            _send_task: None,
            _launch_task: None,
            _installed_agents_task: None,
            _subscriptions: vec![search_sub, composer_sub],
        }
    }

    fn workspace_roots(&self, cx: &App) -> Vec<PathBuf> {
        let Some(workspace) = self.workspace.upgrade() else {
            return Vec::new();
        };
        workspace
            .read(cx)
            .project()
            .read(cx)
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .collect()
    }

    fn language_registry(&self, cx: &App) -> Option<Arc<LanguageRegistry>> {
        self.workspace
            .upgrade()
            .map(|workspace| workspace.read(cx).project().read(cx).languages().clone())
    }

    fn selected_session(&self) -> Option<&OrcaAgentSession> {
        let selected_id = self.selected_session_id.as_deref()?;
        self.sessions
            .iter()
            .find(|session| session.orca_session_id == selected_id)
    }

    fn filtered_sessions(&self, cx: &App) -> Vec<OrcaAgentSession> {
        let query = self.search_editor.read(cx).text(cx);
        let workspace_roots = if self.workspace_only {
            self.workspace_roots(cx)
        } else {
            Vec::new()
        };

        self.sessions
            .iter()
            .filter(|session| match self.session_filter {
                SessionFilter::Chats => session.kind.is_chat(),
                SessionFilter::Working => session.state.is_active(),
                SessionFilter::All => true,
            })
            .filter(|session| {
                !self.workspace_only || session.matches_workspace_roots(&workspace_roots)
            })
            .filter(|session| session.matches_query(&query))
            .cloned()
            .collect()
    }

    fn current_poll_interval(&self) -> Duration {
        let selected_working = self
            .selected_session()
            .is_some_and(|session| session.state.is_working())
            || self
                .transcript
                .as_ref()
                .and_then(|transcript| transcript.state.as_ref())
                .is_some_and(OrcaAgentState::is_working);

        if selected_working || !self.pending_outbound.is_empty() || self.sending_message {
            FAST_POLL_INTERVAL
        } else {
            IDLE_POLL_INTERVAL
        }
    }

    fn start_polling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.poll_task.is_some() {
            return;
        }
        self.poll_task = Some(cx.spawn_in(window, async move |this, cx| {
            loop {
                let interval = match this.read_with(cx, |panel, _| {
                    if panel.is_active {
                        Some(panel.current_poll_interval())
                    } else {
                        None
                    }
                }) {
                    Ok(Some(interval)) => interval,
                    _ => break,
                };

                cx.background_executor().timer(interval).await;

                let should_continue = this
                    .update_in(cx, |panel, window, cx| {
                        if !panel.is_active {
                            return false;
                        }
                        panel.refresh_sessions(false, window, cx);
                        panel.refresh_selected_transcript(false, window, cx);
                        true
                    })
                    .unwrap_or(false);

                if !should_continue {
                    break;
                }
            }
        }));
    }

    fn stop_polling(&mut self) {
        self.poll_task = None;
    }

    pub fn refresh_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh_sessions(true, window, cx);
        self.refresh_selected_transcript(true, window, cx);
    }

    fn refresh_sessions(
        &mut self,
        show_loading: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sessions_refresh_in_flight {
            return;
        }
        self.sessions_refresh_in_flight = true;
        if show_loading {
            self.sessions_loading = true;
            cx.notify();
        }

        let transport = Arc::clone(&self.transport);
        self._sessions_task = Some(cx.spawn_in(window, async move |this, cx| {
            let fetch_result = cx
                .background_spawn(async move {
                    let status = transport.status().await;
                    let agents = transport.list_agents().await;
                    (status, agents)
                })
                .await;

            this.update_in(cx, |panel, window, cx| {
                panel.sessions_refresh_in_flight = false;
                panel.sessions_loading = false;

                let (status_result, agents_result) = fetch_result;
                match status_result {
                    Ok(status) => {
                        if status.reachable {
                            panel.connection_state = ConnectionState::Connected(status);
                        } else {
                            panel.connection_state = ConnectionState::Offline(format!(
                                "Orca runtime is {} (not reachable).",
                                status.runtime_state
                            ));
                        }
                    }
                    Err(err) => {
                        panel.connection_state = ConnectionState::Offline(err.to_string());
                    }
                }

                match agents_result {
                    Ok(sessions) => {
                        panel.sessions = sessions;
                        if matches!(panel.connection_state, ConnectionState::Connecting) {
                            panel.connection_state =
                                ConnectionState::Connected(OrcaRuntimeStatus {
                                    app_running: true,
                                    runtime_state: "ready".to_string(),
                                    reachable: true,
                                    app_version: None,
                                    runtime_id: None,
                                });
                        }

                        let selected_still_present = panel
                            .selected_session_id
                            .as_deref()
                            .is_some_and(|selected_id| {
                                panel
                                    .sessions
                                    .iter()
                                    .any(|session| session.orca_session_id == selected_id)
                            });

                        if !selected_still_present {
                            let auto_select = panel
                                .filtered_sessions(cx)
                                .into_iter()
                                .next()
                                .or_else(|| {
                                    panel
                                        .sessions
                                        .iter()
                                        .find(|session| session.kind.is_chat())
                                        .cloned()
                                })
                                .or_else(|| panel.sessions.first().cloned());

                            if let Some(session) = auto_select {
                                panel.select_session(session.orca_session_id, window, cx);
                            } else {
                                panel.selected_session_id = None;
                                panel.transcript = None;
                                panel.rendered_entries.clear();
                            }
                        }
                    }
                    Err(err) => {
                        if matches!(panel.connection_state, ConnectionState::Connected(_)) {
                            panel.status_notice = Some(StatusNotice {
                                message: format!("Failed to list Orca sessions: {err}"),
                                is_error: true,
                            });
                        }
                    }
                }

                cx.notify();
            })
            .log_err();
        }));
    }

    pub fn select_session(
        &mut self,
        session_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_session_id.as_deref() == Some(session_id.as_str()) {
            self.refresh_selected_transcript(false, window, cx);
            return;
        }
        self.selected_session_id = Some(session_id);
        self.transcript_limit = DEFAULT_TRANSCRIPT_LIMIT;
        self.transcript = None;
        self.rendered_entries.clear();
        self.transcript_error = None;
        self.transcript_refresh_in_flight = false;
        self.transcript_request_generation = self.transcript_request_generation.wrapping_add(1);
        self.refresh_selected_transcript(true, window, cx);
        cx.notify();
    }

    fn refresh_selected_transcript(
        &mut self,
        show_loading: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session_id) = self.selected_session_id.clone() else {
            return;
        };
        if self.transcript_refresh_in_flight && !show_loading {
            return;
        }
        self.transcript_refresh_in_flight = true;
        if show_loading {
            self.transcript_loading = true;
            cx.notify();
        }

        let limit = self.transcript_limit;
        let generation = self.transcript_request_generation;
        let transport = Arc::clone(&self.transport);

        self._transcript_task = Some(cx.spawn_in(window, async move |this, cx| {
            let session_id_for_fetch = session_id.clone();
            let result = cx
                .background_spawn(async move {
                    transport
                        .read_transcript(&session_id_for_fetch, limit)
                        .await
                })
                .await;

            this.update_in(cx, |panel, _window, cx| {
                if panel.transcript_request_generation != generation
                    || panel.selected_session_id.as_deref() != Some(session_id.as_str())
                {
                    return;
                }
                panel.transcript_refresh_in_flight = false;
                panel.transcript_loading = false;

                match result {
                    Ok(transcript) => {
                        panel.transcript_error = None;
                        panel.apply_transcript_update(transcript, cx);
                    }
                    Err(err) => {
                        let friendly = if let Some(api_error) = err.downcast_ref::<OrcaApiError>() {
                            if api_error.code == "agent_no_transcript" {
                                format!(
                                    "Transcript unavailable for this session: {}",
                                    api_error.message
                                )
                            } else {
                                api_error.to_string()
                            }
                        } else {
                            err.to_string()
                        };
                        panel.transcript_error = Some(friendly);
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn apply_transcript_update(&mut self, transcript: OrcaTranscript, cx: &mut Context<Self>) {
        // Clear any optimistic outbound bubbles once the transcript echoes them back.
        let session_id = transcript.orca_session_id.clone();
        self.pending_outbound.retain(|pending| {
            if pending.session_id != session_id {
                return true;
            }
            let echoed = transcript.entries.iter().any(|entry| match entry {
                client::TranscriptEntry::Message { role, text } => {
                    role == "user" && text.trim() == pending.text.trim()
                }
                _ => false,
            });
            !echoed
        });

        let was_empty = self.transcript.is_none();
        let changed = self
            .transcript
            .as_ref()
            .is_none_or(|previous| previous != &transcript);

        if !changed {
            return;
        }

        let was_near_bottom = self.is_transcript_near_bottom();
        let grouped = group_transcript_entries(&transcript.entries);
        let language_registry = self.language_registry(cx);

        self.rendered_entries = grouped
            .into_iter()
            .map(|item| {
                let markdown = match &item {
                    DisplayTranscriptItem::Message { text, .. } => {
                        let text = SharedString::from(text.clone());
                        let registry = language_registry.clone();
                        Some(cx.new(|cx| Markdown::new(text, registry, None, cx)))
                    }
                    _ => None,
                };
                RenderedTranscriptEntry { item, markdown }
            })
            .collect();
        self.transcript = Some(transcript);

        if was_empty || was_near_bottom {
            self.transcript_scroll_handle.scroll_to_bottom();
        }
    }

    fn is_transcript_near_bottom(&self) -> bool {
        let max_offset = self.transcript_scroll_handle.max_offset().y;
        if max_offset <= px(1.) {
            return true;
        }
        let current_offset = self.transcript_scroll_handle.offset().y;
        // ScrollHandle y-offsets are negative when scrolled down toward `-max_offset`.
        (current_offset + max_offset).abs() <= px(96.)
    }

    fn load_older_entries(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.transcript_limit >= MAX_TRANSCRIPT_LIMIT {
            return;
        }
        self.transcript_limit = MAX_TRANSCRIPT_LIMIT;
        self.refresh_selected_transcript(true, window, cx);
    }

    fn send_current_message(
        &mut self,
        steer_now: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.sending_message {
            return;
        }
        let Some(session) = self.selected_session().cloned() else {
            self.status_notice = Some(StatusNotice {
                message: "Select an Orca chat before sending a message.".to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        };
        if !session.kind.is_chat() {
            self.status_notice = Some(StatusNotice {
                message: "Direct replies are supported for Orca chat sessions (terminal sessions are read-only here).".to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        }

        let text = self.composer_editor.read(cx).text(cx);
        let trimmed = text.trim().to_string();
        if trimmed.is_empty() {
            return;
        }

        self.composer_editor.update(cx, |editor, cx| {
            editor.clear(window, cx);
        });

        let session_id = session.orca_session_id;
        self.sending_message = true;
        self.status_notice = None;
        self.pending_outbound.push(PendingOutboundMessage {
            session_id: session_id.clone(),
            text: trimmed.clone(),
            status_label: if steer_now {
                "Steering…".to_string()
            } else {
                "Sending…".to_string()
            },
            steer_now,
        });
        self.transcript_scroll_handle.scroll_to_bottom();
        cx.notify();

        let transport = Arc::clone(&self.transport);
        self._send_task = Some(cx.spawn_in(window, async move |this, cx| {
            let session_id_for_send = session_id.clone();
            let text_for_send = trimmed.clone();
            let result = cx
                .background_spawn(async move {
                    transport
                        .send_message(&session_id_for_send, &text_for_send, steer_now)
                        .await
                })
                .await;

            this.update_in(cx, |panel, window, cx| {
                panel.sending_message = false;
                match result {
                    Ok(receipt) => {
                        let receipt_label = receipt.status.clone().unwrap_or_else(|| {
                            if steer_now {
                                "Steered".to_string()
                            } else {
                                "Sent".to_string()
                            }
                        });
                        for pending in &mut panel.pending_outbound {
                            if pending.session_id == session_id && pending.text == trimmed {
                                pending.status_label = receipt_label.clone();
                            }
                        }
                        if let Some(detail) = receipt.detail.filter(|detail| !detail.is_empty()) {
                            panel.status_notice = Some(StatusNotice {
                                message: detail,
                                is_error: false,
                            });
                        }
                        panel.refresh_sessions(false, window, cx);
                        panel.refresh_selected_transcript(false, window, cx);
                    }
                    Err(err) => {
                        panel.pending_outbound.retain(|pending| {
                            !(pending.session_id == session_id && pending.text == trimmed)
                        });
                        if panel.composer_editor.read(cx).text(cx).trim().is_empty() {
                            panel.composer_editor.update(cx, |editor, cx| {
                                editor.set_text(trimmed.clone(), window, cx);
                            });
                        }
                        panel.status_notice = Some(StatusNotice {
                            message: format!("Failed to send message: {err}"),
                            is_error: true,
                        });
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn ensure_installed_agents_loaded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.installed_agents_loaded {
            return;
        }
        let transport = Arc::clone(&self.transport);
        self._installed_agents_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move { transport.list_installed_agents().await })
                .await;
            this.update(cx, |panel, cx| {
                panel.installed_agents_loaded = true;
                match result {
                    Ok(agents) if !agents.is_empty() => {
                        if panel.selected_launch_agent.is_none() {
                            panel.selected_launch_agent = agents
                                .iter()
                                .find(|agent| agent.is_default)
                                .or_else(|| agents.first())
                                .map(|agent| agent.id.clone());
                        }
                        panel.installed_agents = agents;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        panel.status_notice = Some(StatusNotice {
                            message: format!("Could not query installed Orca agents: {err}"),
                            is_error: true,
                        });
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn launch_new_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.launching_chat {
            return;
        }
        let Some(agent_id) = self
            .selected_launch_agent
            .clone()
            .or_else(|| self.installed_agents.first().map(|agent| agent.id.clone()))
        else {
            self.status_notice = Some(StatusNotice {
                message: "No installed Orca agent selected.".to_string(),
                is_error: true,
            });
            cx.notify();
            return;
        };

        let prompt_text = self.new_chat_prompt_editor.read(cx).text(cx);
        let prompt = prompt_text.trim().to_string();
        let workspace_root = self.workspace_roots(cx).into_iter().next();

        self.launching_chat = true;
        self.status_notice = None;
        cx.notify();

        let transport = Arc::clone(&self.transport);
        self._launch_task = Some(cx.spawn_in(window, async move |this, cx| {
            let prompt_for_launch = (!prompt.is_empty()).then_some(prompt);
            let result = cx
                .background_spawn(async move {
                    transport
                        .launch_chat(
                            &agent_id,
                            workspace_root.as_deref(),
                            prompt_for_launch.as_deref(),
                        )
                        .await
                })
                .await;

            this.update_in(cx, |panel, window, cx| {
                panel.launching_chat = false;
                match result {
                    Ok(launch_result) => {
                        panel.new_chat_prompt_editor.update(cx, |editor, cx| {
                            editor.clear(window, cx);
                        });
                        panel.show_new_chat_bar = false;
                        if let Some(session_id) = launch_result.orca_session_id {
                            panel.select_session(session_id, window, cx);
                        }
                        panel.status_notice = Some(StatusNotice {
                            message: launch_result
                                .detail
                                .unwrap_or_else(|| "Launched new Orca chat.".to_string()),
                            is_error: false,
                        });
                        panel.refresh_sessions(false, window, cx);
                    }
                    Err(err) => {
                        panel.status_notice = Some(StatusNotice {
                            message: format!("Failed to launch Orca chat: {err}"),
                            is_error: true,
                        });
                    }
                }
                cx.notify();
            })
            .log_err();
        }));
    }

    fn insert_active_file_context(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(reference) = self.active_editor_reference(cx) else {
            self.status_notice = Some(StatusNotice {
                message: "No active file editor to reference.".to_string(),
                is_error: false,
            });
            cx.notify();
            return;
        };

        self.composer_editor.update(cx, |editor, cx| {
            let current = editor.text(cx);
            let prefix = if current.is_empty() || current.ends_with(char::is_whitespace) {
                ""
            } else {
                " "
            };
            editor.insert(&format!("{prefix}`{reference}` "), window, cx);
            window.focus(&editor.focus_handle(cx), cx);
        });
        cx.notify();
    }

    fn active_editor_reference(&self, cx: &App) -> Option<String> {
        let workspace = self.workspace.upgrade()?;
        let workspace_ref = workspace.read(cx);
        let editor = workspace_ref
            .active_item(cx)
            .and_then(|item| item.downcast::<Editor>())?;
        let editor_ref = editor.read(cx);
        let buffer = editor_ref.buffer().read(cx).as_singleton()?;
        let file = buffer.read(cx).file()?;
        let project_path = ProjectPath {
            worktree_id: file.worktree_id(cx),
            path: file.path().clone(),
        };
        let display_path = workspace_ref
            .project()
            .read(cx)
            .absolute_path(&project_path, cx)
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| file.path().as_unix_str().to_string());

        let snapshot = editor_ref.buffer().read(cx).snapshot(cx);
        let selection = editor_ref
            .selections
            .pending_anchor()
            .or_else(|| editor_ref.selections.disjoint_anchors().last());

        if let Some(selection) = selection {
            let start = selection.start.to_point(&snapshot);
            let end = selection.end.to_point(&snapshot);
            let start_line = start.row + 1;
            let end_line = end.row + 1;
            if start_line == end_line {
                Some(format!("{display_path}:L{start_line}"))
            } else {
                Some(format!("{display_path}:L{start_line}-L{end_line}"))
            }
        } else {
            Some(display_path)
        }
    }

    fn copy_selected_session_id(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.selected_session() else {
            return;
        };
        let canonical = session.canonical_session_id();
        cx.write_to_clipboard(ClipboardItem::new_string(canonical.clone()));
        self.status_notice = Some(StatusNotice {
            message: format!("Copied {canonical}"),
            is_error: false,
        });
        cx.notify();
    }

    fn state_color(state: &OrcaAgentState, cx: &App) -> gpui::Hsla {
        match state {
            OrcaAgentState::Working => cx.theme().colors().text_accent,
            OrcaAgentState::Blocked | OrcaAgentState::Waiting => cx.theme().status().warning,
            OrcaAgentState::Done => cx.theme().status().success,
            OrcaAgentState::Unknown(_) => cx.theme().colors().text_muted,
        }
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (status_color, status_tooltip) = match &self.connection_state {
            ConnectionState::Connecting => (
                cx.theme().status().warning,
                "Connecting to Orca runtime…".to_string(),
            ),
            ConnectionState::Connected(status) => {
                let version = status
                    .app_version
                    .as_deref()
                    .map(|ver| format!(" v{ver}"))
                    .unwrap_or_default();
                (
                    cx.theme().status().success,
                    format!("Connected to Orca{version} ({})", status.runtime_state),
                )
            }
            ConnectionState::Offline(reason) => {
                (cx.theme().status().error, format!("Orca offline: {reason}"))
            }
        };

        let working_count = self
            .sessions
            .iter()
            .filter(|session| session.state.is_active())
            .count();

        let toggle_sidebar_icon = if self.show_session_list {
            IconName::ThreadsSidebarLeftOpen
        } else {
            IconName::ThreadsSidebarLeftClosed
        };

        let has_workspace_roots = !self.workspace_roots(cx).is_empty();

        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().toolbar_background)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1p5()
                    .min_w_0()
                    .child(
                        IconButton::new("orca-toggle-sessions", toggle_sidebar_icon)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text(if self.show_session_list {
                                "Hide Orca sessions list"
                            } else {
                                "Show Orca sessions list"
                            }))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.show_session_list = !this.show_session_list;
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("orca-connection-dot")
                            .w(px(8.))
                            .h(px(8.))
                            .rounded_full()
                            .bg(status_color)
                            .tooltip(Tooltip::text(status_tooltip)),
                    )
                    .child(
                        Label::new("Orca Chats")
                            .size(LabelSize::Small)
                            .color(Color::Default),
                    )
                    .when(working_count > 0, |row| {
                        let accent = cx.theme().colors().text_accent;
                        row.child(
                            div()
                                .px_1p5()
                                .py(px(1.))
                                .rounded_full()
                                .bg(accent.opacity(0.16))
                                .text_xs()
                                .text_color(accent)
                                .child(format!("{working_count} active")),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_0p5()
                    .when(has_workspace_roots, |row| {
                        let active = self.workspace_only;
                        row.child(
                            Button::new(
                                "orca-workspace-scope",
                                if active { "Workspace" } else { "All" },
                            )
                            .style(if active {
                                ButtonStyle::Tinted(ui::TintColor::Accent)
                            } else {
                                ButtonStyle::Subtle
                            })
                            .size(ButtonSize::Compact)
                            .tooltip(Tooltip::text(if active {
                                "Showing Orca chats matching this workspace (click for all)"
                            } else {
                                "Showing all Orca chats (click to filter to this workspace)"
                            }))
                            .on_click(cx.listener(
                                |this, _, _window, cx| {
                                    this.workspace_only = !this.workspace_only;
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .child(
                        IconButton::new("orca-new-chat", IconName::Plus)
                            .icon_size(IconSize::Small)
                            .toggle_state(self.show_new_chat_bar)
                            .tooltip(Tooltip::text("Start a new Orca chat in this workspace"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_new_chat_bar = !this.show_new_chat_bar;
                                if this.show_new_chat_bar {
                                    this.ensure_installed_agents_loaded(window, cx);
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        IconButton::new("orca-refresh", IconName::RefreshTitle)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Refresh Orca sessions and transcript"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh_all(window, cx);
                            })),
                    ),
            )
    }

    fn render_new_chat_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        if !self.show_new_chat_bar {
            return div().into_any_element();
        }

        let agent_buttons = if self.installed_agents.is_empty() {
            vec![
                div()
                    .text_xs()
                    .text_color(cx.theme().colors().text_muted)
                    .child(if self.installed_agents_loaded {
                        "No installed Orca agents reported."
                    } else {
                        "Loading installed Orca agents…"
                    })
                    .into_any_element(),
            ]
        } else {
            self.installed_agents
                .iter()
                .map(|agent| {
                    let selected = self.selected_launch_agent.as_deref() == Some(agent.id.as_str());
                    let agent_id = agent.id.clone();
                    Button::new(
                        SharedString::from(format!("orca-launch-agent-{}", agent.id)),
                        agent.name.clone(),
                    )
                    .size(ButtonSize::Compact)
                    .style(if selected {
                        ButtonStyle::Tinted(ui::TintColor::Accent)
                    } else {
                        ButtonStyle::Subtle
                    })
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        this.selected_launch_agent = Some(agent_id.clone());
                        cx.notify();
                    }))
                    .into_any_element()
                })
                .collect()
        };

        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .px_2()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().surface_background)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        Label::new("New Orca Chat")
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .child(
                        IconButton::new("orca-close-new-chat", IconName::Close)
                            .icon_size(IconSize::XSmall)
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.show_new_chat_bar = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_1()
                    .children(agent_buttons),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(cx.theme().colors().border_variant)
                            .bg(cx.theme().colors().editor_background)
                            .child(self.new_chat_prompt_editor.clone()),
                    )
                    .child(
                        Button::new(
                            "orca-launch-submit",
                            if self.launching_chat {
                                "Starting…"
                            } else {
                                "Start"
                            },
                        )
                        .style(ButtonStyle::Filled)
                        .size(ButtonSize::Compact)
                        .disabled(self.launching_chat || self.selected_launch_agent.is_none())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.launch_new_chat(window, cx);
                        })),
                    ),
            )
            .into_any_element()
    }

    fn render_notice_banner(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(notice) = &self.status_notice else {
            return div().into_any_element();
        };
        let color = if notice.is_error {
            cx.theme().status().error
        } else {
            cx.theme().colors().text_accent
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(color.opacity(0.35))
            .bg(color.opacity(0.10))
            .child(
                div()
                    .flex_1()
                    .text_xs()
                    .text_color(cx.theme().colors().text)
                    .child(notice.message.clone()),
            )
            .child(
                IconButton::new("orca-dismiss-notice", IconName::Close)
                    .icon_size(IconSize::XSmall)
                    .on_click(cx.listener(|this, _, _window, cx| {
                        this.status_notice = None;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    fn render_sessions_sidebar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let now_ms = current_epoch_millis();
        let filtered = self.filtered_sessions(cx);
        let chats_count = self
            .sessions
            .iter()
            .filter(|session| session.kind.is_chat())
            .count();
        let working_count = self
            .sessions
            .iter()
            .filter(|session| session.state.is_active())
            .count();
        let all_count = self.sessions.len();

        let filter_chip = |filter: SessionFilter, count: usize, cx: &mut Context<Self>| {
            let selected = self.session_filter == filter;
            Button::new(
                SharedString::from(format!("orca-filter-{}", filter.label())),
                format!("{} ({})", filter.label(), count),
            )
            .size(ButtonSize::Compact)
            .style(if selected {
                ButtonStyle::Tinted(ui::TintColor::Accent)
            } else {
                ButtonStyle::Subtle
            })
            .on_click(cx.listener(move |this, _, _window, cx| {
                this.session_filter = filter;
                cx.notify();
            }))
        };

        let mut list_content = div().flex().flex_col().gap_0p5().p_1();

        if filtered.is_empty() {
            let empty_text = match &self.connection_state {
                ConnectionState::Offline(reason) => format!("Orca unavailable: {reason}"),
                ConnectionState::Connecting if self.sessions_loading => {
                    "Loading Orca sessions…".to_string()
                }
                _ if self.workspace_only => {
                    "No Orca chats match this workspace. Switch scope to All to see other workspaces."
                        .to_string()
                }
                _ => "No matching Orca sessions.".to_string(),
            };
            list_content = list_content.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(cx.theme().colors().text_muted)
                    .child(empty_text),
            );
        } else {
            for (index, session) in filtered.into_iter().enumerate() {
                let is_selected =
                    self.selected_session_id.as_deref() == Some(session.orca_session_id.as_str());
                let session_id = session.orca_session_id.clone();
                let state_color = Self::state_color(&session.state, cx);
                let title = session.display_title();
                let subtitle = session.subtitle();
                let updated = session.relative_updated_label(now_ms);
                let preview = session
                    .last_assistant_message
                    .as_deref()
                    .map(|message| truncate_preview(message, 84))
                    .unwrap_or_default();

                let row_bg = if is_selected {
                    cx.theme().colors().element_selected
                } else {
                    cx.theme().colors().ghost_element_background
                };

                list_content = list_content.child(
                    div()
                        .id(ElementId::Name(SharedString::from(format!(
                            "orca-session-row-{index}"
                        ))))
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(row_bg)
                        .hover(|style| style.bg(cx.theme().colors().element_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.select_session(session_id.clone(), window, cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_1()
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap_1p5()
                                        .min_w_0()
                                        .flex_1()
                                        .child(
                                            div()
                                                .w(px(7.))
                                                .h(px(7.))
                                                .rounded_full()
                                                .flex_shrink_0()
                                                .bg(state_color),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .truncate()
                                                .text_xs()
                                                .font_weight(gpui::FontWeight::MEDIUM)
                                                .text_color(cx.theme().colors().text)
                                                .child(title),
                                        ),
                                )
                                .when(!updated.is_empty(), |row| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_xs()
                                            .text_color(cx.theme().colors().text_muted)
                                            .child(updated),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .min_w_0()
                                .when(!session.kind.is_chat(), |row| {
                                    let muted = cx.theme().colors().text_muted;
                                    row.child(
                                        div()
                                            .px_1()
                                            .rounded_sm()
                                            .bg(muted.opacity(0.15))
                                            .text_xs()
                                            .text_color(muted)
                                            .child(session.kind.label().to_string()),
                                    )
                                })
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(cx.theme().colors().text_muted)
                                        .child(subtitle),
                                ),
                        )
                        .when(!preview.is_empty(), |card| {
                            card.child(
                                div()
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().colors().text_muted.opacity(0.85))
                                    .child(preview),
                            )
                        }),
                );
            }
        }

        div()
            .w(px(230.))
            .flex_shrink_0()
            .h_full()
            .flex()
            .flex_col()
            .border_r_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().panel_background)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_1p5()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .border_1()
                            .border_color(cx.theme().colors().border_variant)
                            .bg(cx.theme().colors().editor_background)
                            .child(
                                Icon::new(IconName::MagnifyingGlass)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(div().flex_1().min_w_0().child(self.search_editor.clone())),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_0p5()
                            .child(filter_chip(SessionFilter::Chats, chats_count, cx))
                            .child(filter_chip(SessionFilter::Working, working_count, cx))
                            .child(filter_chip(SessionFilter::All, all_count, cx)),
                    ),
            )
            .child(
                div()
                    .id("orca-sessions-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.sessions_scroll_handle)
                    .custom_scrollbars(Scrollbars::new(ScrollAxes::Vertical), window, cx)
                    .child(list_content),
            )
    }

    fn render_transcript_pane(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected_session = self.selected_session().cloned();

        let Some(session) = selected_session else {
            return div()
                .flex_1()
                .min_w_0()
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap_2()
                .p_4()
                .child(
                    Icon::new(IconName::Chat)
                        .size(IconSize::XLarge)
                        .color(Color::Muted),
                )
                .child(
                    Label::new("Select an Orca chat to read and reply")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Button::new("orca-empty-refresh", "Refresh Sessions")
                        .style(ButtonStyle::Subtle)
                        .size(ButtonSize::Compact)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.refresh_all(window, cx);
                        })),
                )
                .into_any_element();
        };

        let live_state = self
            .transcript
            .as_ref()
            .and_then(|transcript| transcript.state.as_ref())
            .unwrap_or(&session.state);
        let state_color = Self::state_color(live_state, cx);
        let can_load_older = self.transcript.as_ref().is_some_and(|transcript| {
            transcript.limited && self.transcript_limit < MAX_TRANSCRIPT_LIMIT
        });

        let chat_header = div()
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .px_2p5()
            .py_1p5()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().surface_background)
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .flex_1()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .min_w_0()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(cx.theme().colors().text)
                                    .child(session.display_title()),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .px_1p5()
                                    .py(px(1.))
                                    .rounded_full()
                                    .bg(state_color.opacity(0.16))
                                    .text_xs()
                                    .text_color(state_color)
                                    .child(live_state.label().to_string()),
                            ),
                    )
                    .child(
                        div()
                            .truncate()
                            .text_xs()
                            .text_color(cx.theme().colors().text_muted)
                            .child(session.subtitle()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap_0p5()
                    .flex_shrink_0()
                    .child(
                        Button::new(
                            "orca-toggle-tools",
                            if self.show_tools { "Tools" } else { "No tools" },
                        )
                        .size(ButtonSize::Compact)
                        .style(if self.show_tools {
                            ButtonStyle::Subtle
                        } else {
                            ButtonStyle::Transparent
                        })
                        .tooltip(Tooltip::text(
                            "Show or hide tool call summaries in transcript",
                        ))
                        .on_click(cx.listener(|this, _, _window, cx| {
                            this.show_tools = !this.show_tools;
                            cx.notify();
                        })),
                    )
                    .child(
                        IconButton::new("orca-copy-session-id", IconName::Copy)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Copy Orca session ID"))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                this.copy_selected_session_id(cx);
                            })),
                    ),
            );

        let markdown_style = MarkdownStyle::themed(MarkdownFont::Agent, window, cx);
        let mut messages_column = div().flex().flex_col().gap_2().p_2p5();

        if can_load_older {
            messages_column = messages_column.child(
                div().flex().justify_center().child(
                    Button::new(
                        "orca-load-older",
                        format!("Load up to {MAX_TRANSCRIPT_LIMIT} messages"),
                    )
                    .size(ButtonSize::Compact)
                    .style(ButtonStyle::Subtle)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.load_older_entries(window, cx);
                    })),
                ),
            );
        }

        if let Some(transcript_error) = &self.transcript_error {
            let error_color = cx.theme().status().warning;
            messages_column = messages_column.child(
                div()
                    .p_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(error_color.opacity(0.4))
                    .bg(error_color.opacity(0.08))
                    .text_xs()
                    .text_color(cx.theme().colors().text)
                    .child(transcript_error.clone()),
            );
        } else if self.transcript_loading && self.rendered_entries.is_empty() {
            messages_column = messages_column.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(cx.theme().colors().text_muted)
                    .child("Loading live transcript…"),
            );
        } else if self.rendered_entries.is_empty()
            && self
                .pending_outbound
                .iter()
                .all(|pending| pending.session_id != session.orca_session_id)
        {
            messages_column = messages_column.child(
                div()
                    .p_3()
                    .text_xs()
                    .text_color(cx.theme().colors().text_muted)
                    .child("No transcript entries yet."),
            );
        }

        for (index, entry) in self.rendered_entries.iter().enumerate() {
            match &entry.item {
                DisplayTranscriptItem::Message { role, text } => {
                    let is_user = role.eq_ignore_ascii_case("user");
                    let role_label = if is_user {
                        "You".to_string()
                    } else if role.eq_ignore_ascii_case("assistant") {
                        session.agent.clone()
                    } else {
                        role.clone()
                    };
                    let bubble_bg = if is_user {
                        cx.theme().colors().text_accent.opacity(0.10)
                    } else {
                        cx.theme().colors().surface_background
                    };
                    let border_color = if is_user {
                        cx.theme().colors().text_accent.opacity(0.30)
                    } else {
                        cx.theme().colors().border_variant
                    };
                    let text_for_copy = text.clone();

                    let body: AnyElement = if let Some(markdown) = &entry.markdown {
                        div()
                            .text_ui(cx)
                            .child(MarkdownElement::new(
                                markdown.clone(),
                                markdown_style.clone(),
                            ))
                            .into_any_element()
                    } else {
                        div()
                            .text_sm()
                            .text_color(cx.theme().colors().text)
                            .child(text.clone())
                            .into_any_element()
                    };

                    messages_column = messages_column.child(
                        div()
                            .id(ElementId::Name(SharedString::from(format!(
                                "orca-msg-{index}"
                            ))))
                            .flex()
                            .flex_col()
                            .gap_1()
                            .p_2()
                            .rounded_md()
                            .border_1()
                            .border_color(border_color)
                            .bg(bubble_bg)
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(if is_user {
                                                cx.theme().colors().text_accent
                                            } else {
                                                cx.theme().colors().text_muted
                                            })
                                            .child(role_label),
                                    )
                                    .child(
                                        IconButton::new(
                                            SharedString::from(format!("orca-copy-msg-{index}")),
                                            IconName::Copy,
                                        )
                                        .icon_size(IconSize::XSmall)
                                        .tooltip(Tooltip::text("Copy message"))
                                        .on_click(
                                            cx.listener(move |this, _, _window, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    text_for_copy.clone(),
                                                ));
                                                this.status_notice = Some(StatusNotice {
                                                    message: "Copied message to clipboard"
                                                        .to_string(),
                                                    is_error: false,
                                                });
                                                cx.notify();
                                            }),
                                        ),
                                    ),
                            )
                            .child(body),
                    );
                }
                DisplayTranscriptItem::ToolGroup { tools } => {
                    if !self.show_tools {
                        continue;
                    }
                    let summary = format_tool_group_summary(tools);
                    messages_column = messages_column.child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .bg(cx.theme().colors().element_background.opacity(0.6))
                            .child(
                                Icon::new(IconName::ToolTerminal)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(cx.theme().colors().text_muted)
                                    .child(summary),
                            ),
                    );
                }
                DisplayTranscriptItem::Error { text } => {
                    let error_color = cx.theme().status().error;
                    messages_column = messages_column.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .p_2()
                            .rounded_md()
                            .border_1()
                            .border_color(error_color.opacity(0.45))
                            .bg(error_color.opacity(0.10))
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(error_color)
                                    .child("Error"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().colors().text)
                                    .child(text.clone()),
                            ),
                    );
                }
                DisplayTranscriptItem::Other { kind, summary } => {
                    messages_column = messages_column.child(
                        div()
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .border_1()
                            .border_color(cx.theme().colors().border_variant)
                            .text_xs()
                            .text_color(cx.theme().colors().text_muted)
                            .child(format!("[{kind}] {summary}")),
                    );
                }
            }
        }

        // Optimistic outbound bubbles awaiting transcript echo
        for pending in self
            .pending_outbound
            .iter()
            .filter(|pending| pending.session_id == session.orca_session_id)
        {
            let accent = cx.theme().colors().text_accent;
            let status_tag = if pending.steer_now {
                format!("{} (steer)", pending.status_label)
            } else {
                pending.status_label.clone()
            };
            messages_column = messages_column.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(accent.opacity(0.4))
                    .bg(accent.opacity(0.08))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(accent)
                                    .child("You"),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().colors().text_muted)
                                    .child(status_tag),
                            ),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().colors().text)
                            .child(pending.text.clone()),
                    ),
            );
        }

        let composer_is_empty = self.composer_editor.read(cx).text(cx).trim().is_empty();
        let is_chat_session = session.kind.is_chat();

        let composer = if is_chat_session {
            let mut composer_context = KeyContext::new_with_defaults(cx.platform_info().os);
            composer_context.add("OrcaPanelComposer");

            div()
                .key_context(composer_context)
                .on_action(cx.listener(|this, _: &SendMessage, window, cx| {
                    this.send_current_message(this.steer_now, window, cx);
                }))
                .on_action(cx.listener(|this, _: &SendMessageNow, window, cx| {
                    this.send_current_message(true, window, cx);
                }))
                .flex()
                .flex_col()
                .gap_1p5()
                .p_2()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background)
                .child(
                    div()
                        .px_2()
                        .py_1p5()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().colors().border)
                        .bg(cx.theme().colors().editor_background)
                        .child(self.composer_editor.clone()),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .child(
                                    Button::new("orca-attach-active-file", "Attach File")
                                        .start_icon(Icon::new(IconName::Link).size(IconSize::XSmall))
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Subtle)
                                        .tooltip(Tooltip::text(
                                            "Insert active editor file path and line range",
                                        ))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.insert_active_file_context(window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("orca-toggle-steer-now", "Steer now")
                                        .size(ButtonSize::Compact)
                                        .style(if self.steer_now {
                                            ButtonStyle::Tinted(ui::TintColor::Warning)
                                        } else {
                                            ButtonStyle::Subtle
                                        })
                                        .tooltip(Tooltip::text(
                                            "Send with --now to steer a running turn instead of queueing",
                                        ))
                                        .on_click(cx.listener(|this, _, _window, cx| {
                                            this.steer_now = !this.steer_now;
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            Button::new(
                                "orca-send-message",
                                if self.sending_message {
                                    "Sending…"
                                } else if self.steer_now {
                                    "Steer"
                                } else {
                                    "Send"
                                },
                            )
                            .start_icon(Icon::new(IconName::Send).size(IconSize::XSmall))
                            .size(ButtonSize::Compact)
                            .style(ButtonStyle::Filled)
                            .disabled(self.sending_message || composer_is_empty)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.send_current_message(this.steer_now, window, cx);
                            })),
                        ),
                )
                .into_any_element()
        } else {
            div()
                .px_2p5()
                .py_2()
                .border_t_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background)
                .text_xs()
                .text_color(cx.theme().colors().text_muted)
                .child("Terminal agent sessions are read-only here. Switch to a chat session to send replies.")
                .into_any_element()
        };

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(chat_header)
            .child(
                div()
                    .id("orca-transcript-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.transcript_scroll_handle)
                    .custom_scrollbars(Scrollbars::new(ScrollAxes::Vertical), window, cx)
                    .child(messages_column),
            )
            .child(composer)
            .into_any_element()
    }
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let single_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn format_tool_group_summary(tools: &[client::ToolCallSummary]) -> String {
    if tools.len() == 1 {
        let tool = &tools[0];
        return match tool.state.as_deref() {
            Some(state) if !state.is_empty() => format!("Tool: {} ({state})", tool.name),
            _ => format!("Tool: {}", tool.name),
        };
    }

    let mut counts: HashMap<&str, usize> = HashMap::default();
    let mut order: Vec<&str> = Vec::new();
    for tool in tools {
        let entry = counts.entry(tool.name.as_str()).or_insert_with(|| {
            order.push(tool.name.as_str());
            0
        });
        *entry += 1;
    }

    let summary_parts: Vec<String> = order
        .into_iter()
        .take(4)
        .map(|name| {
            let count = counts.get(name).copied().unwrap_or(1);
            if count > 1 {
                format!("{name} ×{count}")
            } else {
                name.to_string()
            }
        })
        .collect();

    let suffix = if counts.len() > 4 { ", …" } else { "" };
    format!(
        "{} tool calls: {}{suffix}",
        tools.len(),
        summary_parts.join(", ")
    )
}

impl Panel for OrcaPanel {
    fn persistent_name() -> &'static str {
        "OrcaPanel"
    }

    fn panel_key() -> &'static str {
        ORCA_PANEL_KEY
    }

    fn activation_focus_handle(&self, cx: &App) -> FocusHandle {
        if self.selected_session_id.is_some() {
            self.composer_editor.focus_handle(cx)
        } else {
            self.search_editor.focus_handle(cx)
        }
    }

    fn position(&self, _window: &Window, _cx: &App) -> DockPosition {
        self.dock_position
    }

    fn position_is_valid(&self, _position: DockPosition) -> bool {
        true
    }

    fn set_position(
        &mut self,
        position: DockPosition,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dock_position = position;
        cx.notify();
    }

    fn default_size(&self, window: &Window, cx: &App) -> Pixels {
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => DEFAULT_PANEL_WIDTH,
            DockPosition::Bottom => DEFAULT_PANEL_HEIGHT,
        }
    }

    fn min_size(&self, window: &Window, cx: &App) -> Option<Pixels> {
        match self.position(window, cx) {
            DockPosition::Left | DockPosition::Right => Some(MIN_PANEL_WIDTH),
            DockPosition::Bottom => None,
        }
    }

    fn supports_flexible_size(&self) -> bool {
        true
    }

    fn has_flexible_size(&self, _window: &Window, _cx: &App) -> bool {
        self.flexible_size
    }

    fn set_flexible_size(&mut self, flexible: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.flexible_size = flexible;
        cx.notify();
    }

    fn icon(&self, _window: &Window, _cx: &App) -> Option<IconName> {
        Some(IconName::Chat)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Orca Chats")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        9
    }

    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        self.is_zoomed
    }

    fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.is_zoomed = zoomed;
        cx.notify();
    }

    fn set_active(&mut self, active: bool, window: &mut Window, cx: &mut Context<Self>) {
        let was_active = self.is_active;
        self.is_active = active;
        if active {
            if !was_active {
                self.refresh_all(window, cx);
            }
            self.start_polling(window, cx);
        } else {
            self.stop_polling();
        }
        cx.notify();
    }
}

impl Render for OrcaPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("OrcaPanel");

        div()
            .key_context(key_context)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &Refresh, window, cx| {
                this.refresh_all(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSessionList, _window, cx| {
                this.show_session_list = !this.show_session_list;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleWorkspaceFilter, _window, cx| {
                this.workspace_only = !this.workspace_only;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleNewChatBar, window, cx| {
                this.show_new_chat_bar = !this.show_new_chat_bar;
                if this.show_new_chat_bar {
                    this.ensure_installed_agents_loaded(window, cx);
                }
                cx.notify();
            }))
            .on_action(
                cx.listener(|this, _: &InsertActiveFileContext, window, cx| {
                    this.insert_active_file_context(window, cx);
                }),
            )
            .on_action(cx.listener(|this, _: &CopySessionId, _window, cx| {
                this.copy_selected_session_id(cx);
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().colors().panel_background)
            .child(self.render_header(cx))
            .child(self.render_new_chat_bar(cx))
            .child(self.render_notice_banner(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .when(self.show_session_list, |body| {
                        body.child(self.render_sessions_sidebar(window, cx))
                    })
                    .child(self.render_transcript_pane(window, cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    use anyhow::Result;
    use async_trait::async_trait;
    use gpui::TestAppContext;
    use parking_lot::Mutex;

    use crate::client::{OrcaAgentKind, OrcaLaunchResult, OrcaSendReceipt, TranscriptEntry};

    #[derive(Default)]
    struct MockState {
        sessions: Vec<OrcaAgentSession>,
        transcripts: HashMap<String, OrcaTranscript>,
        sent_messages: Vec<(String, String, bool)>,
        fail_next_send: Option<String>,
        installed_agents: Vec<OrcaInstalledAgent>,
        launched_chats: Vec<(String, Option<PathBuf>, Option<String>)>,
    }

    struct MockOrcaTransport {
        state: Arc<Mutex<MockState>>,
    }

    impl MockOrcaTransport {
        fn new(state: MockState) -> (Self, Arc<Mutex<MockState>>) {
            let shared = Arc::new(Mutex::new(state));
            (
                Self {
                    state: Arc::clone(&shared),
                },
                shared,
            )
        }
    }

    #[async_trait]
    impl OrcaTransport for MockOrcaTransport {
        async fn status(&self) -> Result<OrcaRuntimeStatus> {
            Ok(OrcaRuntimeStatus {
                app_running: true,
                runtime_state: "ready".to_string(),
                reachable: true,
                app_version: Some("1.4.310".to_string()),
                runtime_id: Some("mock-rt".to_string()),
            })
        }

        async fn list_agents(&self) -> Result<Vec<OrcaAgentSession>> {
            Ok(self.state.lock().sessions.clone())
        }

        async fn read_transcript(&self, session_id: &str, _limit: usize) -> Result<OrcaTranscript> {
            let guard = self.state.lock();
            guard.transcripts.get(session_id).cloned().ok_or_else(|| {
                OrcaApiError {
                    code: "agent_no_transcript".to_string(),
                    message: format!("No transcript for {session_id}"),
                }
                .into()
            })
        }

        async fn send_message(
            &self,
            session_id: &str,
            text: &str,
            steer_now: bool,
        ) -> Result<OrcaSendReceipt> {
            let mut guard = self.state.lock();
            if let Some(error_message) = guard.fail_next_send.take() {
                return Err(anyhow::anyhow!(error_message));
            }
            guard
                .sent_messages
                .push((session_id.to_string(), text.to_string(), steer_now));
            if let Some(transcript) = guard.transcripts.get_mut(session_id) {
                transcript.entries.push(TranscriptEntry::Message {
                    role: "user".to_string(),
                    text: text.to_string(),
                });
            }
            Ok(OrcaSendReceipt {
                request_id: Some("req-123".to_string()),
                status: Some(if steer_now {
                    "steered".to_string()
                } else {
                    "accepted".to_string()
                }),
                detail: None,
            })
        }

        async fn list_installed_agents(&self) -> Result<Vec<OrcaInstalledAgent>> {
            Ok(self.state.lock().installed_agents.clone())
        }

        async fn launch_chat(
            &self,
            agent_id: &str,
            worktree_path: Option<&Path>,
            prompt: Option<&str>,
        ) -> Result<OrcaLaunchResult> {
            let mut guard = self.state.lock();
            guard.launched_chats.push((
                agent_id.to_string(),
                worktree_path.map(Path::to_path_buf),
                prompt.map(ToString::to_string),
            ));
            let new_id = "launched-chat-1".to_string();
            guard.sessions.insert(
                0,
                OrcaAgentSession {
                    orca_session_id: new_id.clone(),
                    kind: OrcaAgentKind::Chat,
                    agent: agent_id.to_string(),
                    state: OrcaAgentState::Working,
                    worktree_id: worktree_path.map(|path| format!("wt::{}", path.display())),
                    workspace: Some("szed".to_string()),
                    repo: Some("zed".to_string()),
                    host_id: Some("local".to_string()),
                    pane_key: None,
                    title: Some("New research chat".to_string()),
                    last_assistant_message: None,
                    updated_at_ms: Some(9_999_999),
                },
            );
            guard.transcripts.insert(
                new_id.clone(),
                OrcaTranscript {
                    orca_session_id: new_id.clone(),
                    kind: OrcaAgentKind::Chat,
                    agent: agent_id.to_string(),
                    source: Some("chat".to_string()),
                    state: Some(OrcaAgentState::Working),
                    limited: false,
                    entries: prompt
                        .map(|text| {
                            vec![TranscriptEntry::Message {
                                role: "user".to_string(),
                                text: text.to_string(),
                            }]
                        })
                        .unwrap_or_default(),
                },
            );
            Ok(OrcaLaunchResult {
                orca_session_id: Some(new_id),
                outcome_kind: Some("chat".to_string()),
                detail: Some("Started chat".to_string()),
            })
        }
    }

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = settings::SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
    }

    #[gpui::test]
    async fn panel_lists_sessions_reads_transcript_and_sends_reply(cx: &mut TestAppContext) {
        init_test(cx);

        let mut transcripts = HashMap::default();
        transcripts.insert(
            "chat-1".to_string(),
            OrcaTranscript {
                orca_session_id: "chat-1".to_string(),
                kind: OrcaAgentKind::Chat,
                agent: "antigravity".to_string(),
                source: Some("chat".to_string()),
                state: Some(OrcaAgentState::Done),
                limited: false,
                entries: vec![
                    TranscriptEntry::Message {
                        role: "user".to_string(),
                        text: "Check proof stability".to_string(),
                    },
                    TranscriptEntry::Tool {
                        name: "read_file".to_string(),
                        state: Some("completed".to_string()),
                    },
                    TranscriptEntry::Tool {
                        name: "run_command".to_string(),
                        state: Some("completed".to_string()),
                    },
                    TranscriptEntry::Message {
                        role: "assistant".to_string(),
                        text: "Lean theorem verified.".to_string(),
                    },
                ],
            },
        );

        let (transport, shared_state) = MockOrcaTransport::new(MockState {
            sessions: vec![
                OrcaAgentSession {
                    orca_session_id: "chat-1".to_string(),
                    kind: OrcaAgentKind::Chat,
                    agent: "antigravity".to_string(),
                    state: OrcaAgentState::Done,
                    worktree_id: Some("wt-1::/home/casper/tipping".to_string()),
                    workspace: Some("tipping".to_string()),
                    repo: Some("tipping".to_string()),
                    host_id: Some("local".to_string()),
                    pane_key: None,
                    title: Some("Lean 4 Proofs".to_string()),
                    last_assistant_message: Some("Lean theorem verified.".to_string()),
                    updated_at_ms: Some(5000),
                },
                OrcaAgentSession {
                    orca_session_id: "term-1".to_string(),
                    kind: OrcaAgentKind::Terminal,
                    agent: "codex".to_string(),
                    state: OrcaAgentState::Working,
                    worktree_id: Some("wt-2::/home/casper/projects/zed".to_string()),
                    workspace: Some("zed".to_string()),
                    repo: Some("zed".to_string()),
                    host_id: Some("local".to_string()),
                    pane_key: None,
                    title: Some("Terminal worker".to_string()),
                    last_assistant_message: None,
                    updated_at_ms: Some(4000),
                },
            ],
            transcripts,
            sent_messages: Vec::new(),
            fail_next_send: None,
            installed_agents: vec![OrcaInstalledAgent {
                id: "claude".to_string(),
                name: "Claude".to_string(),
                is_default: true,
            }],
            launched_chats: Vec::new(),
        });

        let (panel, cx) = cx.add_window_view(|window, cx| {
            OrcaPanel::new_with_transport(
                WeakEntity::new_invalid(),
                Arc::new(transport),
                window,
                cx,
            )
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.refresh_all(window, cx);
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.sessions.len(), 2);
            assert_eq!(panel.selected_session_id.as_deref(), Some("chat-1"));
            assert_eq!(panel.filtered_sessions(cx).len(), 1); // Default filter = Chats
            assert_eq!(panel.rendered_entries.len(), 3); // user, grouped tools, assistant
            assert!(matches!(
                panel.connection_state,
                ConnectionState::Connected(_)
            ));
        });

        // Draft and send a reply
        panel.update_in(cx, |panel, window, cx| {
            panel.composer_editor.update(cx, |editor, cx| {
                editor.set_text("Please also run the simulation script.", window, cx);
            });
            panel.send_current_message(true, window, cx);
        });
        cx.run_until_parked();

        let sent = shared_state.lock().sent_messages.clone();
        assert_eq!(
            sent,
            vec![(
                "chat-1".to_string(),
                "Please also run the simulation script.".to_string(),
                true
            )]
        );

        panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.composer_editor.read(cx).text(cx), "");
            assert!(panel.pending_outbound.is_empty()); // Echoed in transcript and cleared
            assert_eq!(panel.rendered_entries.len(), 4);
        });

        // Launch a new chat via the launcher
        panel.update_in(cx, |panel, window, cx| {
            panel.ensure_installed_agents_loaded(window, cx);
        });
        cx.run_until_parked();

        panel.update_in(cx, |panel, window, cx| {
            panel.new_chat_prompt_editor.update(cx, |editor, cx| {
                editor.set_text("Summarize section 3", window, cx);
            });
            panel.launch_new_chat(window, cx);
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, _| {
            assert_eq!(
                panel.selected_session_id.as_deref(),
                Some("launched-chat-1")
            );
            assert_eq!(panel.rendered_entries.len(), 1);
        });
    }

    #[gpui::test]
    async fn panel_guards_terminal_sessions_restores_failed_draft_and_filters(
        cx: &mut TestAppContext,
    ) {
        init_test(cx);

        let (transport, shared_state) = MockOrcaTransport::new(MockState {
            sessions: vec![
                OrcaAgentSession {
                    orca_session_id: "chat-alpha".to_string(),
                    kind: OrcaAgentKind::Chat,
                    agent: "antigravity".to_string(),
                    state: OrcaAgentState::Done,
                    worktree_id: Some("wt-1::/home/casper/tipping".to_string()),
                    workspace: Some("tipping".to_string()),
                    repo: Some("tipping".to_string()),
                    host_id: Some("local".to_string()),
                    pane_key: None,
                    title: Some("Social Tipping Paper".to_string()),
                    last_assistant_message: Some("Theorem 1 proved".to_string()),
                    updated_at_ms: Some(9000),
                },
                OrcaAgentSession {
                    orca_session_id: "term-beta".to_string(),
                    kind: OrcaAgentKind::Terminal,
                    agent: "codex".to_string(),
                    state: OrcaAgentState::Working,
                    worktree_id: Some("wt-2::/home/casper/projects/zed".to_string()),
                    workspace: Some("zed".to_string()),
                    repo: Some("zed".to_string()),
                    host_id: Some("local".to_string()),
                    pane_key: None,
                    title: Some("Build Worker".to_string()),
                    last_assistant_message: None,
                    updated_at_ms: Some(8000),
                },
            ],
            transcripts: HashMap::default(),
            sent_messages: Vec::new(),
            fail_next_send: Some("runtime_unavailable".to_string()),
            installed_agents: Vec::new(),
            launched_chats: Vec::new(),
        });

        let (panel, cx) = cx.add_window_view(|window, cx| {
            OrcaPanel::new_with_transport(
                WeakEntity::new_invalid(),
                Arc::new(transport),
                window,
                cx,
            )
        });

        panel.update_in(cx, |panel, window, cx| {
            panel.refresh_all(window, cx);
        });
        cx.run_until_parked();

        // Failed send restores draft and clears optimistic bubble
        panel.update_in(cx, |panel, window, cx| {
            panel.composer_editor.update(cx, |editor, cx| {
                editor.set_text("Retryable draft", window, cx);
            });
            panel.send_current_message(false, window, cx);
        });
        cx.run_until_parked();

        panel.read_with(cx, |panel, cx| {
            assert_eq!(panel.composer_editor.read(cx).text(cx), "Retryable draft");
            assert!(panel.pending_outbound.is_empty());
            assert!(panel.status_notice.as_ref().is_some_and(|n| n.is_error));
        });

        // Terminal sessions refuse direct replies without invoking transport
        panel.update_in(cx, |panel, window, cx| {
            panel.session_filter = SessionFilter::All;
            panel.select_session("term-beta".to_string(), window, cx);
            panel.send_current_message(false, window, cx);
        });
        cx.run_until_parked();

        assert!(shared_state.lock().sent_messages.is_empty());
        panel.read_with(cx, |panel, cx| {
            assert!(
                panel
                    .status_notice
                    .as_ref()
                    .is_some_and(|notice| notice.is_error && notice.message.contains("read-only"))
            );
            assert_eq!(panel.filtered_sessions(cx).len(), 2);
        });

        // Search filter narrows session list
        panel.update_in(cx, |panel, window, cx| {
            panel.search_editor.update(cx, |editor, cx| {
                editor.set_text("Tipping", window, cx);
            });
        });
        panel.read_with(cx, |panel, cx| {
            let filtered = panel.filtered_sessions(cx);
            assert_eq!(filtered.len(), 1);
            assert_eq!(filtered[0].orca_session_id, "chat-alpha");
        });

        // Deactivating panel stops polling cleanly
        panel.update_in(cx, |panel, window, cx| {
            panel.set_active(true, window, cx);
            assert!(panel.poll_task.is_some());
            panel.set_active(false, window, cx);
            assert!(panel.poll_task.is_none());
        });
        cx.run_until_parked();
    }

    #[test]
    #[ignore = "requires a running local Orca runtime"]
    fn live_orca_cli_smoke_test() {
        smol::block_on(async {
            let transport = CliOrcaTransport::new();
            let status = transport.status().await.expect("live orca status");
            assert!(
                status.reachable,
                "expected local Orca runtime to be reachable"
            );

            let sessions = transport.list_agents().await.expect("live orca agent list");
            assert!(
                !sessions.is_empty(),
                "expected at least one Orca session in local runtime"
            );

            if let Some(chat) = sessions.iter().find(|session| session.kind.is_chat()) {
                let transcript = transport
                    .read_transcript(&chat.orca_session_id, 10)
                    .await
                    .expect("live orca transcript read");
                assert_eq!(transcript.orca_session_id, chat.orca_session_id);
            }

            let installed = transport
                .list_installed_agents()
                .await
                .expect("live orca installed agents");
            assert!(!installed.is_empty());
        });
    }

    #[test]
    fn summarizes_repeated_tool_calls_compactly() {
        let tools = vec![
            client::ToolCallSummary {
                name: "read_file".to_string(),
                state: Some("completed".to_string()),
            },
            client::ToolCallSummary {
                name: "read_file".to_string(),
                state: Some("completed".to_string()),
            },
            client::ToolCallSummary {
                name: "run_command".to_string(),
                state: Some("completed".to_string()),
            },
        ];
        assert_eq!(
            format_tool_group_summary(&tools),
            "3 tool calls: read_file ×2, run_command"
        );
    }
}
