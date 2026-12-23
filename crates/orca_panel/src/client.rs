use std::env;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, anyhow};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::Value;
use util::command::Stdio;

pub const ORCA_SESSION_ID_PREFIX: &str = "orca_session_id:";
pub const DEFAULT_TRANSCRIPT_LIMIT: usize = 40;
pub const MAX_TRANSCRIPT_LIMIT: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaRuntimeStatus {
    pub app_running: bool,
    pub runtime_state: String,
    pub reachable: bool,
    pub app_version: Option<String>,
    pub runtime_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrcaAgentKind {
    Chat,
    Terminal,
    Other(String),
}

impl OrcaAgentKind {
    pub fn from_raw(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "chat" => Self::Chat,
            "terminal" => Self::Terminal,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn is_chat(&self) -> bool {
        matches!(self, Self::Chat)
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Chat => "Chat",
            Self::Terminal => "Terminal",
            Self::Other(other) => other.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrcaAgentState {
    Working,
    Blocked,
    Waiting,
    Done,
    Unknown(String),
}

impl OrcaAgentState {
    pub fn from_raw(value: Option<&str>) -> Self {
        match value.map(|raw| raw.to_ascii_lowercase()).as_deref() {
            Some("working") => Self::Working,
            Some("blocked") => Self::Blocked,
            Some("waiting") => Self::Waiting,
            Some("done") => Self::Done,
            Some(other) if !other.is_empty() => Self::Unknown(other.to_string()),
            _ => Self::Unknown("unknown".to_string()),
        }
    }

    pub fn is_working(&self) -> bool {
        matches!(self, Self::Working)
    }

    pub fn needs_attention(&self) -> bool {
        matches!(self, Self::Blocked | Self::Waiting)
    }

    pub fn is_active(&self) -> bool {
        self.is_working() || self.needs_attention()
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Working => "Working",
            Self::Blocked => "Blocked",
            Self::Waiting => "Waiting",
            Self::Done => "Done",
            Self::Unknown(other) => other.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaAgentSession {
    pub orca_session_id: String,
    pub kind: OrcaAgentKind,
    pub agent: String,
    pub state: OrcaAgentState,
    pub worktree_id: Option<String>,
    pub workspace: Option<String>,
    pub repo: Option<String>,
    pub host_id: Option<String>,
    pub pane_key: Option<String>,
    pub title: Option<String>,
    pub last_assistant_message: Option<String>,
    pub updated_at_ms: Option<i64>,
}

impl OrcaAgentSession {
    pub fn canonical_session_id(&self) -> String {
        canonicalize_session_id(&self.orca_session_id)
    }

    pub fn display_title(&self) -> String {
        if let Some(title) = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
        {
            return title.to_string();
        }
        if let Some(workspace) = self
            .workspace
            .as_deref()
            .map(str::trim)
            .filter(|workspace| !workspace.is_empty())
        {
            return format!("{} ({})", workspace, self.agent);
        }
        format!("{} session", self.agent)
    }

    pub fn subtitle(&self) -> String {
        let mut parts = Vec::new();
        if !self.agent.is_empty() {
            parts.push(self.agent.clone());
        }
        if let Some(repo) = self.repo.as_deref().filter(|repo| !repo.is_empty()) {
            parts.push(repo.to_string());
        }
        if let Some(workspace) = self
            .workspace
            .as_deref()
            .filter(|workspace| !workspace.is_empty())
        {
            if self.repo.as_deref() != Some(workspace) {
                parts.push(workspace.to_string());
            }
        }
        parts.join(" · ")
    }

    pub fn worktree_path(&self) -> Option<PathBuf> {
        let worktree_id = self.worktree_id.as_deref()?;
        if let Some((_, path_part)) = worktree_id.split_once("::") {
            let trimmed = path_part.trim();
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
        if worktree_id.starts_with('/') || worktree_id.contains(":\\") {
            return Some(PathBuf::from(worktree_id));
        }
        None
    }

    pub fn matches_workspace_roots(&self, workspace_roots: &[PathBuf]) -> bool {
        if workspace_roots.is_empty() {
            return false;
        }
        if let Some(session_path) = self.worktree_path() {
            for root in workspace_roots {
                if session_path == *root
                    || session_path.starts_with(root)
                    || root.starts_with(&session_path)
                {
                    return true;
                }
            }
        }
        if let Some(repo_name) = self.repo.as_deref().filter(|repo| !repo.is_empty()) {
            for root in workspace_roots {
                if root
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.eq_ignore_ascii_case(repo_name))
                {
                    return true;
                }
            }
        }
        false
    }

    pub fn matches_query(&self, query: &str) -> bool {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return true;
        }
        let needle = trimmed.to_ascii_lowercase();
        let haystacks = [
            self.title.as_deref(),
            self.workspace.as_deref(),
            self.repo.as_deref(),
            Some(self.agent.as_str()),
            self.last_assistant_message.as_deref(),
            Some(self.orca_session_id.as_str()),
        ];
        haystacks
            .into_iter()
            .flatten()
            .any(|field| field.to_ascii_lowercase().contains(&needle))
    }

    pub fn relative_updated_label(&self, now_ms: i64) -> String {
        let Some(updated_at_ms) = self.updated_at_ms else {
            return String::new();
        };
        format_relative_timestamp(updated_at_ms, now_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEntry {
    Message { role: String, text: String },
    Tool { name: String, state: Option<String> },
    Error { text: String },
    Other { kind: String, summary: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaTranscript {
    pub orca_session_id: String,
    pub kind: OrcaAgentKind,
    pub agent: String,
    pub source: Option<String>,
    pub state: Option<OrcaAgentState>,
    pub limited: bool,
    pub entries: Vec<TranscriptEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallSummary {
    pub name: String,
    pub state: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayTranscriptItem {
    Message { role: String, text: String },
    ToolGroup { tools: Vec<ToolCallSummary> },
    Error { text: String },
    Other { kind: String, summary: String },
}

/// Collapses consecutive tool-execution entries into compact groups while preserving
/// message ordering so long tool sequences do not bury conversation turns.
pub fn group_transcript_entries(entries: &[TranscriptEntry]) -> Vec<DisplayTranscriptItem> {
    let mut grouped = Vec::with_capacity(entries.len());
    for entry in entries {
        match entry {
            TranscriptEntry::Tool { name, state } => {
                let summary = ToolCallSummary {
                    name: name.clone(),
                    state: state.clone(),
                };
                if let Some(DisplayTranscriptItem::ToolGroup { tools }) = grouped.last_mut() {
                    tools.push(summary);
                } else {
                    grouped.push(DisplayTranscriptItem::ToolGroup {
                        tools: vec![summary],
                    });
                }
            }
            TranscriptEntry::Message { role, text } => {
                grouped.push(DisplayTranscriptItem::Message {
                    role: role.clone(),
                    text: text.clone(),
                });
            }
            TranscriptEntry::Error { text } => {
                grouped.push(DisplayTranscriptItem::Error { text: text.clone() });
            }
            TranscriptEntry::Other { kind, summary } => {
                grouped.push(DisplayTranscriptItem::Other {
                    kind: kind.clone(),
                    summary: summary.clone(),
                });
            }
        }
    }
    grouped
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaSendReceipt {
    pub request_id: Option<String>,
    pub status: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaInstalledAgent {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaLaunchResult {
    pub orca_session_id: Option<String>,
    pub outcome_kind: Option<String>,
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaApiError {
    pub code: String,
    pub message: String,
}

impl std::fmt::Display for OrcaApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.code.is_empty() {
            write!(formatter, "{}", self.message)
        } else {
            write!(formatter, "{} ({})", self.message, self.code)
        }
    }
}

impl std::error::Error for OrcaApiError {}

pub fn canonicalize_session_id(session_id: &str) -> String {
    let trimmed = session_id.trim();
    if trimmed.starts_with(ORCA_SESSION_ID_PREFIX) {
        trimmed.to_string()
    } else {
        format!("{ORCA_SESSION_ID_PREFIX}{trimmed}")
    }
}

pub fn strip_session_id_prefix(session_id: &str) -> &str {
    session_id
        .trim()
        .strip_prefix(ORCA_SESSION_ID_PREFIX)
        .unwrap_or_else(|| session_id.trim())
}

pub fn current_epoch_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub fn format_relative_timestamp(timestamp_ms: i64, now_ms: i64) -> String {
    let delta_seconds = (now_ms - timestamp_ms).max(0) / 1000;
    if delta_seconds < 45 {
        "now".to_string()
    } else if delta_seconds < 3600 {
        format!("{}m", delta_seconds / 60)
    } else if delta_seconds < 86_400 {
        format!("{}h", delta_seconds / 3600)
    } else {
        format!("{}d", delta_seconds / 86_400)
    }
}

/// Resolves the Orca CLI executable without falling back to GNOME's `/usr/bin/orca`
/// screen reader on Linux.
pub fn resolve_orca_cli_binary() -> Option<PathBuf> {
    let explicit_override = env::var_os("SZED_ORCA_CLI").map(PathBuf::from);
    let session_command = env::var_os("ORCA_CLI_COMMAND").map(PathBuf::from);
    let xdg_config_home = env::var_os("XDG_CONFIG_HOME").map(PathBuf::from);
    let home_dir = env::var_os("HOME").map(PathBuf::from);
    let path_var = env::var_os("PATH");

    resolve_orca_cli_binary_with_inputs(
        explicit_override.as_deref(),
        session_command.as_deref(),
        xdg_config_home.as_deref(),
        home_dir.as_deref(),
        path_var.as_deref(),
        cfg!(target_os = "linux"),
    )
}

fn resolve_orca_cli_binary_with_inputs(
    explicit_override: Option<&Path>,
    session_command: Option<&Path>,
    xdg_config_home: Option<&Path>,
    home_dir: Option<&Path>,
    path_var: Option<&std::ffi::OsStr>,
    is_linux: bool,
) -> Option<PathBuf> {
    if let Some(candidate) = explicit_override.filter(|path| !path.as_os_str().is_empty()) {
        if is_executable_file(candidate) {
            return Some(candidate.to_path_buf());
        }
    }

    if let Some(candidate) = session_command.filter(|path| !path.as_os_str().is_empty()) {
        if is_executable_file(candidate) {
            return Some(candidate.to_path_buf());
        }
    }

    let mut shim_candidates = Vec::new();
    if is_linux {
        if let Some(xdg) = xdg_config_home {
            shim_candidates.push(xdg.join("orca/linux-orca-cli-shim/orca-ide"));
        }
        if let Some(home) = home_dir {
            shim_candidates.push(home.join(".config/orca/linux-orca-cli-shim/orca-ide"));
        }
    } else if let Some(home) = home_dir {
        shim_candidates.push(home.join(".config/orca/orca-cli-shim/orca-ide"));
        shim_candidates.push(home.join(".config/orca/orca-cli-shim/orca"));
    }

    for candidate in shim_candidates {
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }

    let path_names: &[&str] = if is_linux {
        // Never resolve bare `orca` from PATH on Linux because `/usr/bin/orca` is the
        // GNOME Orca screen reader.
        &["orca-ide"]
    } else if cfg!(target_os = "windows") {
        &["orca-ide.exe", "orca-ide.cmd", "orca.exe", "orca.cmd"]
    } else {
        &["orca-ide", "orca"]
    };

    if let Some(path_var) = path_var {
        for directory in env::split_paths(path_var) {
            for binary_name in path_names {
                let candidate = directory.join(binary_name);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[async_trait]
pub trait OrcaTransport: Send + Sync {
    async fn status(&self) -> Result<OrcaRuntimeStatus>;
    async fn list_agents(&self) -> Result<Vec<OrcaAgentSession>>;
    async fn read_transcript(&self, session_id: &str, limit: usize) -> Result<OrcaTranscript>;
    async fn send_message(
        &self,
        session_id: &str,
        text: &str,
        steer_now: bool,
    ) -> Result<OrcaSendReceipt>;
    async fn list_installed_agents(&self) -> Result<Vec<OrcaInstalledAgent>>;
    async fn launch_chat(
        &self,
        agent_id: &str,
        worktree_path: Option<&Path>,
        prompt: Option<&str>,
    ) -> Result<OrcaLaunchResult>;
}

pub struct CliOrcaTransport {
    binary_override: Option<PathBuf>,
    environment: Option<String>,
}

impl Default for CliOrcaTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl CliOrcaTransport {
    pub fn new() -> Self {
        Self {
            binary_override: None,
            environment: None,
        }
    }

    pub fn with_binary(binary: PathBuf) -> Self {
        Self {
            binary_override: Some(binary),
            environment: None,
        }
    }

    pub fn with_environment(mut self, environment: Option<String>) -> Self {
        self.environment = environment.filter(|value| !value.trim().is_empty());
        self
    }

    fn resolve_binary(&self) -> Result<PathBuf> {
        if let Some(binary) = &self.binary_override {
            return Ok(binary.clone());
        }
        resolve_orca_cli_binary().ok_or_else(|| {
            anyhow!(
                "Orca CLI (`orca-ide`) was not found. Start Orca or set `ORCA_CLI_COMMAND` / `SZED_ORCA_CLI`."
            )
        })
    }

    async fn run_json_command(&self, args: &[String]) -> Result<Value> {
        let binary = self.resolve_binary()?;
        let mut command = util::command::new_command(&binary);
        command.args(args);
        if let Some(environment) = &self.environment {
            command.arg("--environment").arg(environment);
        }
        command.arg("--json");
        command.stdin(Stdio::null());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());

        let output = command
            .output()
            .await
            .with_context(|| format!("failed to execute Orca CLI at {}", binary.display()))?;

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        parse_orca_envelope_str(stdout.trim(), stderr.trim(), output.status.success())
    }
}

#[async_trait]
impl OrcaTransport for CliOrcaTransport {
    async fn status(&self) -> Result<OrcaRuntimeStatus> {
        let result = self.run_json_command(&["status".to_string()]).await?;
        parse_status_result(&result)
    }

    async fn list_agents(&self) -> Result<Vec<OrcaAgentSession>> {
        let result = self
            .run_json_command(&["agent".to_string(), "list".to_string()])
            .await?;
        parse_agent_list_result(&result)
    }

    async fn read_transcript(&self, session_id: &str, limit: usize) -> Result<OrcaTranscript> {
        let clamped_limit = limit.clamp(1, MAX_TRANSCRIPT_LIMIT);
        let canonical_id = canonicalize_session_id(session_id);
        let result = self
            .run_json_command(&[
                "agent".to_string(),
                "read".to_string(),
                canonical_id,
                "--limit".to_string(),
                clamped_limit.to_string(),
            ])
            .await?;
        parse_transcript_result(&result)
    }

    async fn send_message(
        &self,
        session_id: &str,
        text: &str,
        steer_now: bool,
    ) -> Result<OrcaSendReceipt> {
        let canonical_id = canonicalize_session_id(session_id);
        let mut args = vec![
            "agent".to_string(),
            "send".to_string(),
            "--id".to_string(),
            canonical_id,
            "--text".to_string(),
            text.to_string(),
        ];
        if steer_now {
            args.push("--now".to_string());
        }
        let result = self.run_json_command(&args).await?;
        parse_send_receipt(&result)
    }

    async fn list_installed_agents(&self) -> Result<Vec<OrcaInstalledAgent>> {
        let result = self
            .run_json_command(&["agent".to_string(), "installed".to_string()])
            .await?;
        parse_installed_agents_result(&result)
    }

    async fn launch_chat(
        &self,
        agent_id: &str,
        worktree_path: Option<&Path>,
        prompt: Option<&str>,
    ) -> Result<OrcaLaunchResult> {
        let mut args = vec![
            "agent".to_string(),
            "launch".to_string(),
            "--agent".to_string(),
            agent_id.to_string(),
            "--surface".to_string(),
            "chat".to_string(),
        ];
        if let Some(path) = worktree_path {
            args.push("--worktree".to_string());
            args.push(format!("path:{}", path.display()));
        }
        if let Some(prompt_text) = prompt.map(str::trim).filter(|text| !text.is_empty()) {
            args.push("--prompt".to_string());
            args.push(prompt_text.to_string());
        }
        let result = self.run_json_command(&args).await?;
        parse_launch_result(&result)
    }
}

#[derive(Debug, Deserialize)]
struct RawOrcaEnvelope {
    ok: bool,
    result: Option<Value>,
    error: Option<RawOrcaError>,
}

#[derive(Debug, Deserialize)]
struct RawOrcaError {
    #[serde(default)]
    code: String,
    #[serde(default)]
    message: String,
}

pub fn parse_orca_envelope_str(stdout: &str, stderr: &str, exited_ok: bool) -> Result<Value> {
    if !stdout.is_empty() {
        if let Ok(envelope) = serde_json::from_str::<RawOrcaEnvelope>(stdout) {
            if envelope.ok {
                return envelope
                    .result
                    .ok_or_else(|| anyhow!("Orca CLI returned ok=true with an empty result"));
            }
            if let Some(error) = envelope.error {
                return Err(OrcaApiError {
                    code: error.code,
                    message: if error.message.is_empty() {
                        "Orca CLI request failed".to_string()
                    } else {
                        error.message
                    },
                }
                .into());
            }
            return Err(anyhow!("Orca CLI returned ok=false without error details"));
        }
    }

    if !exited_ok {
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            "Orca CLI exited with a non-zero status"
        };
        return Err(anyhow!("{detail}"));
    }

    Err(anyhow!(
        "Failed to parse Orca CLI JSON output: {}",
        truncate_for_error(stdout, 240)
    ))
}

fn truncate_for_error(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawStatusResult {
    app: Option<RawAppStatus>,
    runtime: Option<RawRuntimeInfo>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAppStatus {
    #[serde(default)]
    running: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawRuntimeInfo {
    #[serde(default)]
    state: String,
    #[serde(default)]
    reachable: bool,
    app_version: Option<String>,
    runtime_id: Option<String>,
}

pub fn parse_status_result(value: &Value) -> Result<OrcaRuntimeStatus> {
    let raw: RawStatusResult =
        serde_json::from_value(value.clone()).context("invalid Orca status payload")?;
    let app_running = raw.app.map(|app| app.running).unwrap_or(false);
    let runtime = raw.runtime;
    Ok(OrcaRuntimeStatus {
        app_running,
        runtime_state: runtime
            .as_ref()
            .map(|info| info.state.clone())
            .unwrap_or_else(|| "unknown".to_string()),
        reachable: runtime.as_ref().is_some_and(|info| info.reachable),
        app_version: runtime.as_ref().and_then(|info| info.app_version.clone()),
        runtime_id: runtime.and_then(|info| info.runtime_id),
    })
}

#[derive(Debug, Deserialize)]
struct RawAgentListResult {
    #[serde(default)]
    agents: Vec<RawAgentSession>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawAgentSession {
    orca_session_id: Option<String>,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    agent: String,
    state: Option<String>,
    worktree_id: Option<String>,
    workspace: Option<String>,
    repo: Option<String>,
    host_id: Option<String>,
    pane_key: Option<String>,
    title: Option<String>,
    last_assistant_message: Option<String>,
    updated_at: Option<i64>,
}

pub fn parse_agent_list_result(value: &Value) -> Result<Vec<OrcaAgentSession>> {
    let raw: RawAgentListResult =
        serde_json::from_value(value.clone()).context("invalid Orca agent list payload")?;
    let mut sessions: Vec<OrcaAgentSession> = raw
        .agents
        .into_iter()
        .filter_map(|entry| {
            let session_id = entry
                .orca_session_id
                .map(|id| strip_session_id_prefix(&id).to_string())
                .filter(|id| !id.is_empty())?;
            Some(OrcaAgentSession {
                orca_session_id: session_id,
                kind: OrcaAgentKind::from_raw(&entry.kind),
                agent: entry.agent,
                state: OrcaAgentState::from_raw(entry.state.as_deref()),
                worktree_id: entry.worktree_id,
                workspace: entry.workspace,
                repo: entry.repo,
                host_id: entry.host_id,
                pane_key: entry.pane_key,
                title: entry.title,
                last_assistant_message: entry.last_assistant_message,
                updated_at_ms: entry.updated_at,
            })
        })
        .collect();

    sessions.sort_by(|left, right| {
        right
            .updated_at_ms
            .unwrap_or(0)
            .cmp(&left.updated_at_ms.unwrap_or(0))
            .then_with(|| left.orca_session_id.cmp(&right.orca_session_id))
    });
    Ok(sessions)
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawTranscriptResult {
    #[serde(default)]
    orca_session_id: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    agent: String,
    source: Option<String>,
    state: Option<String>,
    #[serde(default)]
    limited: bool,
    #[serde(default)]
    entries: Vec<Value>,
}

pub fn parse_transcript_result(value: &Value) -> Result<OrcaTranscript> {
    let raw: RawTranscriptResult =
        serde_json::from_value(value.clone()).context("invalid Orca transcript payload")?;

    let entries = raw
        .entries
        .into_iter()
        .map(parse_transcript_entry)
        .collect();

    Ok(OrcaTranscript {
        orca_session_id: strip_session_id_prefix(&raw.orca_session_id).to_string(),
        kind: OrcaAgentKind::from_raw(&raw.kind),
        agent: raw.agent,
        source: raw.source,
        state: raw
            .state
            .as_deref()
            .map(|state| OrcaAgentState::from_raw(Some(state))),
        limited: raw.limited,
        entries,
    })
}

fn parse_transcript_entry(entry: Value) -> TranscriptEntry {
    let kind = entry
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    match kind {
        "message" => {
            let role = entry
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("assistant")
                .to_string();
            let text = entry
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            TranscriptEntry::Message { role, text }
        }
        "tool" => {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("tool")
                .to_string();
            let state = entry
                .get("state")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            TranscriptEntry::Tool { name, state }
        }
        "error" => {
            let text = entry
                .get("text")
                .or_else(|| entry.get("message"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            TranscriptEntry::Error { text }
        }
        other => {
            let summary = entry
                .get("text")
                .or_else(|| entry.get("message"))
                .or_else(|| entry.get("name"))
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| truncate_for_error(&entry.to_string(), 160));
            TranscriptEntry::Other {
                kind: other.to_string(),
                summary,
            }
        }
    }
}

pub fn parse_send_receipt(value: &Value) -> Result<OrcaSendReceipt> {
    let request_id = value
        .get("requestId")
        .or_else(|| {
            value
                .get("receipt")
                .and_then(|receipt| receipt.get("requestId"))
        })
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let status = value
        .get("status")
        .or_else(|| value.get("delivery"))
        .or_else(|| value.get("outcome").and_then(|outcome| outcome.get("kind")))
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let detail = value
        .get("detail")
        .or_else(|| value.get("message"))
        .or_else(|| {
            value
                .get("receipt")
                .and_then(|receipt| receipt.get("detail"))
        })
        .and_then(Value::as_str)
        .map(ToString::to_string);

    Ok(OrcaSendReceipt {
        request_id,
        status,
        detail,
    })
}

#[derive(Debug, Deserialize)]
struct RawInstalledAgentsResult {
    #[serde(default)]
    agents: Vec<RawInstalledAgent>,
}

#[derive(Debug, Deserialize)]
struct RawInstalledAgent {
    id: String,
    name: String,
    #[serde(default)]
    default: bool,
}

pub fn parse_installed_agents_result(value: &Value) -> Result<Vec<OrcaInstalledAgent>> {
    let raw: RawInstalledAgentsResult =
        serde_json::from_value(value.clone()).context("invalid Orca installed agents payload")?;
    Ok(raw
        .agents
        .into_iter()
        .map(|agent| OrcaInstalledAgent {
            id: agent.id,
            name: agent.name,
            is_default: agent.default,
        })
        .collect())
}

pub fn parse_launch_result(value: &Value) -> Result<OrcaLaunchResult> {
    let orca_session_id = value
        .get("orcaSessionId")
        .or_else(|| {
            value
                .get("outcome")
                .and_then(|outcome| outcome.get("orcaSessionId"))
        })
        .or_else(|| {
            value
                .get("session")
                .and_then(|session| session.get("orcaSessionId"))
        })
        .and_then(Value::as_str)
        .map(|id| strip_session_id_prefix(id).to_string())
        .filter(|id| !id.is_empty());

    let outcome_kind = value
        .get("outcome")
        .and_then(|outcome| outcome.get("kind"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    let detail = value
        .get("receipt")
        .and_then(|receipt| receipt.get("detail"))
        .or_else(|| value.get("detail"))
        .and_then(Value::as_str)
        .map(ToString::to_string);

    Ok(OrcaLaunchResult {
        orca_session_id,
        outcome_kind,
        detail,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_status_and_agent_list_envelopes() {
        let status_json = json!({
            "id": "local-status",
            "ok": true,
            "result": {
                "app": { "running": true },
                "runtime": {
                    "state": "ready",
                    "reachable": true,
                    "appVersion": "1.4.310",
                    "runtimeId": "rt-1"
                }
            }
        })
        .to_string();
        let status_value = parse_orca_envelope_str(&status_json, "", true).unwrap();
        let status = parse_status_result(&status_value).unwrap();
        assert!(status.app_running);
        assert!(status.reachable);
        assert_eq!(status.runtime_state, "ready");
        assert_eq!(status.app_version.as_deref(), Some("1.4.310"));

        let list_json = json!({
            "id": "list-1",
            "ok": true,
            "result": {
                "agents": [
                    {
                        "orcaSessionId": "older-id",
                        "kind": "terminal",
                        "agent": "codex",
                        "state": "done",
                        "worktreeId": "wt-1::/home/casper/projects/zed",
                        "workspace": "zed",
                        "repo": "zed",
                        "title": "Older terminal",
                        "updatedAt": 1000
                    },
                    {
                        "orcaSessionId": "orca_session_id:newer-id",
                        "kind": "chat",
                        "agent": "antigravity",
                        "state": "working",
                        "worktreeId": "wt-2::/home/casper/tipping",
                        "workspace": "tipping",
                        "repo": "tipping",
                        "title": "Tipping Points",
                        "lastAssistantMessage": "Proving theorem 2...",
                        "updatedAt": 5000
                    }
                ]
            }
        })
        .to_string();
        let list_value = parse_orca_envelope_str(&list_json, "", true).unwrap();
        let agents = parse_agent_list_result(&list_value).unwrap();
        assert_eq!(agents.len(), 2);
        assert_eq!(agents[0].orca_session_id, "newer-id");
        assert_eq!(agents[0].canonical_session_id(), "orca_session_id:newer-id");
        assert!(agents[0].kind.is_chat());
        assert!(agents[0].state.is_working());
        assert_eq!(
            agents[0].worktree_path(),
            Some(PathBuf::from("/home/casper/tipping"))
        );
        assert!(agents[0].matches_workspace_roots(&[PathBuf::from("/home/casper/tipping")]));
        assert!(!agents[0].matches_workspace_roots(&[PathBuf::from("/home/casper/projects/zed")]));
        assert!(agents[1].matches_workspace_roots(&[PathBuf::from("/home/casper/projects/zed")]));
    }

    #[test]
    fn parses_transcript_and_groups_consecutive_tools() {
        let transcript_value = json!({
            "orcaSessionId": "8724d599-bbb8-4b41-b1ad-8e5985580e0b",
            "kind": "chat",
            "agent": "antigravity",
            "source": "chat",
            "state": "done",
            "limited": true,
            "entries": [
                { "kind": "message", "role": "user", "text": "Run the proof check" },
                { "kind": "tool", "name": "read_file", "state": "completed" },
                { "kind": "tool", "name": "run_command", "state": "completed" },
                { "kind": "message", "role": "assistant", "text": "All Lean theorems compiled." },
                { "kind": "error", "text": "Transient warning" },
                { "kind": "custom_event", "text": "Future entry type" }
            ]
        });

        let transcript = parse_transcript_result(&transcript_value).unwrap();
        assert_eq!(transcript.entries.len(), 6);
        assert!(transcript.limited);
        assert_eq!(transcript.state, Some(OrcaAgentState::Done));

        let grouped = group_transcript_entries(&transcript.entries);
        assert_eq!(grouped.len(), 5);
        assert!(matches!(
            &grouped[0],
            DisplayTranscriptItem::Message { role, text }
                if role == "user" && text == "Run the proof check"
        ));
        assert!(matches!(
            &grouped[1],
            DisplayTranscriptItem::ToolGroup { tools } if tools.len() == 2
        ));
        assert!(matches!(
            &grouped[2],
            DisplayTranscriptItem::Message { role, .. } if role == "assistant"
        ));
        assert!(matches!(&grouped[3], DisplayTranscriptItem::Error { .. }));
        assert!(matches!(
            &grouped[4],
            DisplayTranscriptItem::Other { kind, summary }
                if kind == "custom_event" && summary == "Future entry type"
        ));
    }

    #[test]
    fn surfaces_structured_orca_api_errors() {
        let error_json = json!({
            "id": "err-1",
            "ok": false,
            "error": {
                "code": "agent_no_transcript",
                "message": "Orca can't read antigravity transcripts"
            }
        })
        .to_string();

        let err = parse_orca_envelope_str(&error_json, "", false).unwrap_err();
        let api_error = err.downcast_ref::<OrcaApiError>().unwrap();
        assert_eq!(api_error.code, "agent_no_transcript");
        assert!(
            api_error
                .message
                .contains("can't read antigravity transcripts")
        );
    }

    #[test]
    fn formats_relative_timestamps() {
        assert_eq!(format_relative_timestamp(100_000, 110_000), "now");
        assert_eq!(format_relative_timestamp(100_000, 400_000), "5m");
        assert_eq!(format_relative_timestamp(100_000, 7_300_000), "2h");
        assert_eq!(format_relative_timestamp(100_000, 173_000_000), "2d");
    }

    #[test]
    fn linux_resolution_ignores_bare_orca_on_path() {
        let temp_dir =
            std::env::temp_dir().join(format!("orca-panel-resolve-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let bare_orca = temp_dir.join("orca");
        std::fs::write(&bare_orca, "#!/bin/sh\necho gnome-orca\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&bare_orca, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let resolved = resolve_orca_cli_binary_with_inputs(
            None,
            None,
            None,
            None,
            Some(temp_dir.as_os_str()),
            true,
        );
        assert_eq!(resolved, None);

        let orca_ide = temp_dir.join("orca-ide");
        std::fs::write(&orca_ide, "#!/bin/sh\necho orca-ide\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&orca_ide, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let resolved = resolve_orca_cli_binary_with_inputs(
            None,
            None,
            None,
            None,
            Some(temp_dir.as_os_str()),
            true,
        );
        assert_eq!(resolved, Some(orca_ide));

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
