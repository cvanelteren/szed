use std::collections::HashMap as StdHashMap;

use anyhow::{Context as _, Result};
use editor::Editor;
use gpui::{
    Context, Entity, EventEmitter, InteractiveElement, MouseButton, StatefulInteractiveElement,
    Subscription, Window, actions, prelude::*,
};
use jupyter_protocol::{ExecuteReply, ExecuteRequest, ExpressionResult, MediaType, ReplyStatus};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use ui::{CopyButton, IconButtonShape, Tooltip, prelude::*};

use crate::kernels::KernelStatus;

actions!(
    notebook,
    [
        /// Toggles the notebook variable explorer drawer.
        ToggleVariableExplorer,
        /// Refreshes variables in the notebook variable explorer.
        RefreshVariables,
    ]
);

pub const INSPECTION_EXPRESSION_KEY: &str = "__zed_variable_explorer";
pub const INSPECTION_STREAM_PREFIX: &str = "__ZED_VAR_EXPLORER__:";

const DRAWER_HEIGHT: f32 = 250.0;
const DETAIL_PANE_WIDTH: f32 = 320.0;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableInfo {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    #[serde(default)]
    pub shape: Option<String>,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableListPayload {
    pub variables: Vec<VariableInfo>,
    #[serde(default)]
    pub total_count: usize,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableDetail {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    #[serde(default)]
    pub shape: Option<String>,
    #[serde(default)]
    pub dtype: Option<String>,
    #[serde(default)]
    pub memory_bytes: Option<u64>,
    pub value: String,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VariableDetailResponse {
    pub found: bool,
    #[serde(default)]
    pub variable: Option<VariableDetail>,
}

/// Kernel language adapter for collecting variable metadata via silent Jupyter
/// `execute_request` messages. Additional language adapters (e.g. Julia, R)
/// can implement this trait and register in `INSPECTOR_ADAPTERS`.
pub trait VariableInspectorAdapter: Send + Sync {
    fn language(&self) -> &'static str;
    fn supports_language(&self, language: &str) -> bool;
    fn list_variables_request(&self) -> ExecuteRequest;
    fn inspect_variable_request(&self, variable_name: &str) -> Option<ExecuteRequest>;
}

pub struct PythonVariableInspector;

static PYTHON_VARIABLE_INSPECTOR: PythonVariableInspector = PythonVariableInspector;

static INSPECTOR_ADAPTERS: &[&dyn VariableInspectorAdapter] = &[&PYTHON_VARIABLE_INSPECTOR];

pub fn inspector_for_language(language: &str) -> Option<&'static dyn VariableInspectorAdapter> {
    INSPECTOR_ADAPTERS
        .iter()
        .copied()
        .find(|adapter| adapter.supports_language(language))
}

const PYTHON_LIST_VARIABLES_SCRIPT: &str = r#"
import json, reprlib, types

_hidden = {}
try:
    _get_ip = _ns.get("get_ipython")
    _ip = _get_ip() if callable(_get_ip) else None
    if _ip is not None:
        _hidden = getattr(_ip, "user_ns_hidden", {}) or {}
except Exception:
    pass

_fallback_hidden = {"In", "Out", "exit", "quit", "get_ipython", "open"}
_repr = reprlib.Repr()
_repr.maxlevel = 3
_repr.maxtuple = 6
_repr.maxlist = 6
_repr.maxarray = 6
_repr.maxdict = 4
_repr.maxset = 6
_repr.maxfrozenset = 6
_repr.maxdeque = 6
_repr.maxstring = 120
_repr.maxlong = 60
_repr.maxother = 120

_max_vars = 250
_max_preview = 160

def _is_internal(name, value):
    if not isinstance(name, str) or name.startswith("_"):
        return True
    if name in _hidden and _hidden[name] is value:
        return True
    if not _hidden and name in _fallback_hidden:
        return True
    if isinstance(
        value,
        (
            types.ModuleType,
            types.FunctionType,
            types.BuiltinFunctionType,
            types.BuiltinMethodType,
            types.MethodType,
            type,
        ),
    ):
        return True
    module_name = getattr(type(value), "__module__", "") or ""
    if module_name.startswith(("IPython", "ipykernel", "jupyter", "traitlets")):
        return True
    return False

def _get_shape(value):
    try:
        shape = getattr(value, "shape", None)
        if isinstance(shape, (tuple, list)) and all(isinstance(dim, int) for dim in shape):
            return "(" + ", ".join(str(dim) for dim in shape) + ("," if len(shape) == 1 else "") + ")"
    except Exception:
        pass
    try:
        return str(len(value))
    except Exception:
        return None

def _get_preview(value):
    try:
        text = _repr.repr(value)
    except Exception as exc:
        return f"<repr error: {type(exc).__name__}>"
    text = " ".join(text.split())
    if len(text) > _max_preview:
        text = text[: _max_preview - 1] + "\u2026"
    return text

_items = [(name, value) for name, value in list(_ns.items()) if not _is_internal(name, value)]
_items.sort(key=lambda item: (item[0].lower(), item[0]))
_total = len(_items)
_variables = []
for _name, _value in _items[:_max_vars]:
    _value_type = type(_value)
    _variables.append({
        "name": _name,
        "type": getattr(_value_type, "__name__", str(_value_type)),
        "shape": _get_shape(_value),
        "value": _get_preview(_value),
    })

class _ZedRawJson:
    def __init__(self, payload):
        self._payload = payload
    def __repr__(self):
        return self._payload

_out[0] = _ZedRawJson(json.dumps({
    "variables": _variables,
    "total_count": _total,
    "truncated": _total > _max_vars,
}))
"#;

const PYTHON_INSPECT_VARIABLE_SCRIPT: &str = r#"
import json, reprlib, sys

class _ZedRawJson:
    def __init__(self, payload):
        self._payload = payload
    def __repr__(self):
        return self._payload

def _get_shape(value):
    try:
        shape = getattr(value, "shape", None)
        if isinstance(shape, (tuple, list)) and all(isinstance(dim, int) for dim in shape):
            return "(" + ", ".join(str(dim) for dim in shape) + ("," if len(shape) == 1 else "") + ")"
    except Exception:
        pass
    try:
        return str(len(value))
    except Exception:
        return None

def _get_dtype(value):
    try:
        dtype = getattr(value, "dtype", None)
        if dtype is not None:
            return str(dtype)
    except Exception:
        pass
    return None

def _get_memory_bytes(value):
    try:
        nbytes = getattr(value, "nbytes", None)
        if isinstance(nbytes, int) and nbytes >= 0:
            return nbytes
    except Exception:
        pass
    try:
        size = sys.getsizeof(value)
        if isinstance(size, int) and size >= 0:
            return size
    except Exception:
        pass
    return None

if _target not in _ns:
    _out[0] = _ZedRawJson(json.dumps({"found": False, "variable": None}))
else:
    _value = _ns[_target]
    _value_type = type(_value)
    _module_name = getattr(_value_type, "__module__", "") or ""
    _qualname = getattr(_value_type, "__qualname__", getattr(_value_type, "__name__", str(_value_type)))
    _full_type = f"{_module_name}.{_qualname}" if _module_name not in ("", "builtins", "__main__") else _qualname

    _repr = reprlib.Repr()
    _repr.maxlevel = 4
    _repr.maxtuple = 50
    _repr.maxlist = 50
    _repr.maxarray = 50
    _repr.maxdict = 30
    _repr.maxset = 50
    _repr.maxfrozenset = 50
    _repr.maxdeque = 50
    _repr.maxstring = 4000
    _repr.maxlong = 200
    _repr.maxother = 4000

    _max_chars = 4000
    try:
        _text = _repr.repr(_value)
    except Exception as exc:
        _text = f"<repr error: {type(exc).__name__}>"

    _truncated = len(_text) > _max_chars
    if _truncated:
        _text = _text[: _max_chars - 1] + "\u2026"

    _out[0] = _ZedRawJson(json.dumps({
        "found": True,
        "variable": {
            "name": _target,
            "type": _full_type,
            "shape": _get_shape(_value),
            "dtype": _get_dtype(_value),
            "memory_bytes": _get_memory_bytes(_value),
            "value": _text,
            "truncated": _truncated,
        },
    }))
"#;

impl PythonVariableInspector {
    /// Wraps a multi-statement Python script in a single `user_expressions`
    /// evaluation so it executes in an isolated scope with real builtins,
    /// leaves no symbols in the user's namespace, and returns raw JSON directly
    /// in `execute_reply.user_expressions` (avoiding ZMQ shell/iopub races).
    fn build_silent_request(script: &str, target_variable: Option<&str>) -> ExecuteRequest {
        let escaped_script = serde_json::to_string(script).unwrap_or_else(|_| "\"\"".to_string());
        let expression = match target_variable {
            Some(variable_name) => {
                let escaped_target =
                    serde_json::to_string(variable_name).unwrap_or_else(|_| "\"\"".to_string());
                format!(
                    "(lambda _b, _ns, _out: (_b.exec({escaped_script}, {{\"_ns\": _ns, \"_out\": _out, \"_target\": {escaped_target}}}), _out[0])[1])(__import__(\"builtins\"), locals(), [None])"
                )
            }
            None => format!(
                "(lambda _b, _ns, _out: (_b.exec({escaped_script}, {{\"_ns\": _ns, \"_out\": _out}}), _out[0])[1])(__import__(\"builtins\"), locals(), [None])"
            ),
        };

        let mut user_expressions = StdHashMap::new();
        user_expressions.insert(INSPECTION_EXPRESSION_KEY.to_string(), expression);

        ExecuteRequest {
            code: String::new(),
            silent: true,
            store_history: false,
            user_expressions: Some(user_expressions),
            allow_stdin: false,
            stop_on_error: false,
        }
    }
}

impl VariableInspectorAdapter for PythonVariableInspector {
    fn language(&self) -> &'static str {
        "python"
    }

    fn supports_language(&self, language: &str) -> bool {
        matches!(
            language.trim().to_ascii_lowercase().as_str(),
            "python" | "python3" | "ipython"
        )
    }

    fn list_variables_request(&self) -> ExecuteRequest {
        Self::build_silent_request(PYTHON_LIST_VARIABLES_SCRIPT, None)
    }

    fn inspect_variable_request(&self, variable_name: &str) -> Option<ExecuteRequest> {
        Some(Self::build_silent_request(
            PYTHON_INSPECT_VARIABLE_SCRIPT,
            Some(variable_name),
        ))
    }
}

pub fn parse_inspection_response<T: DeserializeOwned>(
    reply: &ExecuteReply,
    stream_output: &str,
) -> Result<T> {
    if let Some(expression_result) = reply
        .user_expressions
        .as_ref()
        .and_then(|expressions| expressions.get(INSPECTION_EXPRESSION_KEY))
    {
        match expression_result {
            ExpressionResult::Ok { data, .. } => {
                for media_type in &data.content {
                    if let MediaType::Json(json_value) = media_type {
                        return serde_json::from_value(json_value.clone())
                            .context("Failed to deserialize JSON variable inspection payload");
                    }
                }
                for media_type in &data.content {
                    if let MediaType::Plain(plain_text) = media_type {
                        let trimmed = plain_text.trim();
                        let json_text = trimmed
                            .strip_prefix(INSPECTION_STREAM_PREFIX)
                            .unwrap_or(trimmed);
                        return serde_json::from_str(json_text).context(
                            "Failed to parse plain-text JSON variable inspection payload",
                        );
                    }
                }
            }
            ExpressionResult::Error { ename, evalue, .. } => {
                anyhow::bail!("Kernel variable inspection error ({ename}): {evalue}");
            }
        }
    }

    if let Some(json_line) = stream_output
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(INSPECTION_STREAM_PREFIX))
    {
        return serde_json::from_str(json_line.trim())
            .context("Failed to parse streamed JSON variable inspection payload");
    }

    if reply.status != ReplyStatus::Ok {
        if let Some(error) = &reply.error {
            anyhow::bail!(
                "Kernel inspection failed ({}): {}",
                error.ename,
                error.evalue
            );
        }
        anyhow::bail!("Kernel inspection failed with status {:?}", reply.status);
    }

    anyhow::bail!("Kernel did not return variable inspection data")
}

pub fn format_memory_bytes(bytes: u64) -> String {
    const KILOBYTE: f64 = 1024.0;
    const MEGABYTE: f64 = 1024.0 * 1024.0;
    const GIGABYTE: f64 = 1024.0 * 1024.0 * 1024.0;

    let bytes_f64 = bytes as f64;
    if bytes_f64 >= GIGABYTE {
        format!("{:.2} GB", bytes_f64 / GIGABYTE)
    } else if bytes_f64 >= MEGABYTE {
        format!("{:.2} MB", bytes_f64 / MEGABYTE)
    } else if bytes_f64 >= KILOBYTE {
        format!("{:.1} KB", bytes_f64 / KILOBYTE)
    } else {
        format!("{bytes} B")
    }
}

pub enum VariableExplorerEvent {
    RefreshRequested,
    InspectVariableRequested(String),
    CloseRequested,
}

pub struct VariableExplorer {
    variables: Vec<VariableInfo>,
    total_count: usize,
    truncated: bool,
    is_open: bool,
    auto_refresh: bool,
    is_loading: bool,
    has_fetched: bool,
    kernel_status: KernelStatus,
    language: Option<String>,
    unsupported_language: Option<String>,
    error: Option<String>,
    filter_editor: Entity<Editor>,
    filter_query: String,
    selected_variable_name: Option<String>,
    selected_variable_detail: Option<VariableDetail>,
    is_loading_detail: bool,
    detail_error: Option<String>,
    _filter_subscription: Subscription,
}

impl EventEmitter<VariableExplorerEvent> for VariableExplorer {}

impl VariableExplorer {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Filter variables...", window, cx);
            editor
        });

        let filter_subscription = cx.subscribe(&filter_editor, |this, editor, event, cx| {
            if matches!(event, editor::EditorEvent::BufferEdited) {
                this.filter_query = editor.read(cx).text(cx);
                cx.notify();
            }
        });

        Self {
            variables: Vec::new(),
            total_count: 0,
            truncated: false,
            is_open: false,
            auto_refresh: true,
            is_loading: false,
            has_fetched: false,
            kernel_status: KernelStatus::Shutdown,
            language: None,
            unsupported_language: None,
            error: None,
            filter_editor,
            filter_query: String::new(),
            selected_variable_name: None,
            selected_variable_detail: None,
            is_loading_detail: false,
            detail_error: None,
            _filter_subscription: filter_subscription,
        }
    }

    pub fn is_open(&self) -> bool {
        self.is_open
    }

    pub fn set_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.is_open != open {
            self.is_open = open;
            cx.notify();
        }
    }

    pub fn toggle(&mut self, cx: &mut Context<Self>) -> bool {
        self.is_open = !self.is_open;
        cx.notify();
        self.is_open
    }

    pub fn auto_refresh(&self) -> bool {
        self.auto_refresh
    }

    pub fn set_auto_refresh(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.auto_refresh != enabled {
            self.auto_refresh = enabled;
            cx.notify();
        }
    }

    pub fn has_fetched(&self) -> bool {
        self.has_fetched
    }

    pub fn variable_count(&self) -> usize {
        self.total_count.max(self.variables.len())
    }

    pub fn variables(&self) -> &[VariableInfo] {
        &self.variables
    }

    pub fn selected_variable_name(&self) -> Option<&str> {
        self.selected_variable_name.as_deref()
    }

    pub fn selected_variable_detail(&self) -> Option<&VariableDetail> {
        self.selected_variable_detail.as_ref()
    }

    pub fn filter_query(&self) -> &str {
        &self.filter_query
    }

    pub fn set_filter_query(&mut self, query: String, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_query = query.clone();
        self.filter_editor.update(cx, |editor, cx| {
            editor.set_text(query, window, cx);
        });
        cx.notify();
    }

    pub fn filtered_variables(&self) -> Vec<&VariableInfo> {
        let query = self.filter_query.trim().to_ascii_lowercase();
        if query.is_empty() {
            return self.variables.iter().collect();
        }

        self.variables
            .iter()
            .filter(|variable| {
                variable.name.to_ascii_lowercase().contains(&query)
                    || variable.type_name.to_ascii_lowercase().contains(&query)
                    || variable
                        .shape
                        .as_deref()
                        .is_some_and(|shape| shape.to_ascii_lowercase().contains(&query))
                    || variable.value.to_ascii_lowercase().contains(&query)
            })
            .collect()
    }

    pub fn set_kernel_state(
        &mut self,
        status: KernelStatus,
        language: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.kernel_status = status;
        self.language = language;
        cx.notify();
    }

    pub fn set_loading(&mut self, loading: bool, cx: &mut Context<Self>) {
        self.is_loading = loading;
        if loading {
            self.error = None;
            self.unsupported_language = None;
        }
        cx.notify();
    }

    pub fn set_unsupported_language(&mut self, language: String, cx: &mut Context<Self>) {
        self.is_loading = false;
        self.error = None;
        self.unsupported_language = Some(language);
        self.variables.clear();
        self.total_count = 0;
        self.truncated = false;
        self.clear_selection();
        cx.notify();
    }

    pub fn set_variables(&mut self, payload: VariableListPayload, cx: &mut Context<Self>) {
        self.total_count = payload.total_count.max(payload.variables.len());
        self.truncated = payload.truncated;
        self.variables = payload.variables;
        self.is_loading = false;
        self.has_fetched = true;
        self.error = None;
        self.unsupported_language = None;

        if let Some(selected_name) = &self.selected_variable_name
            && !self
                .variables
                .iter()
                .any(|variable| &variable.name == selected_name)
        {
            self.clear_selection();
        }
        cx.notify();
    }

    pub fn set_error(&mut self, message: String, cx: &mut Context<Self>) {
        self.is_loading = false;
        self.error = Some(message);
        cx.notify();
    }

    pub fn select_variable(&mut self, variable_name: String, cx: &mut Context<Self>) {
        if self.selected_variable_name.as_deref() == Some(variable_name.as_str()) {
            self.clear_selection();
            cx.notify();
            return;
        }

        self.selected_variable_name = Some(variable_name.clone());
        self.selected_variable_detail = None;
        self.is_loading_detail = true;
        self.detail_error = None;
        cx.emit(VariableExplorerEvent::InspectVariableRequested(
            variable_name,
        ));
        cx.notify();
    }

    pub fn set_detail_loading(&mut self, variable_name: &str, cx: &mut Context<Self>) {
        if self.selected_variable_name.as_deref() == Some(variable_name) {
            self.is_loading_detail = true;
            self.detail_error = None;
            cx.notify();
        }
    }

    pub fn set_detail(
        &mut self,
        variable_name: &str,
        response: VariableDetailResponse,
        cx: &mut Context<Self>,
    ) {
        if self.selected_variable_name.as_deref() != Some(variable_name) {
            return;
        }

        self.is_loading_detail = false;
        if response.found {
            self.selected_variable_detail = response.variable;
            self.detail_error = None;
        } else {
            self.selected_variable_detail = None;
            self.detail_error = Some(format!(
                "Variable `{variable_name}` is no longer defined in the kernel."
            ));
        }
        cx.notify();
    }

    pub fn set_detail_error(
        &mut self,
        variable_name: &str,
        message: String,
        cx: &mut Context<Self>,
    ) {
        if self.selected_variable_name.as_deref() != Some(variable_name) {
            return;
        }

        self.is_loading_detail = false;
        self.detail_error = Some(message);
        cx.notify();
    }

    pub fn reset(&mut self, cx: &mut Context<Self>) {
        self.variables.clear();
        self.total_count = 0;
        self.truncated = false;
        self.is_loading = false;
        self.has_fetched = false;
        self.error = None;
        self.unsupported_language = None;
        self.clear_selection();
        cx.notify();
    }

    fn clear_selection(&mut self) {
        self.selected_variable_name = None;
        self.selected_variable_detail = None;
        self.is_loading_detail = false;
        self.detail_error = None;
    }

    fn render_header(
        &self,
        filtered_count: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let total = self.variable_count();
        let has_filter = !self.filter_query.trim().is_empty();
        let count_label = if has_filter {
            format!("{filtered_count} / {total}")
        } else if self.truncated {
            format!("{}+ / {total}", self.variables.len())
        } else {
            format!("{total}")
        };

        let is_connected = self.kernel_status.is_connected();
        let auto_refresh = self.auto_refresh;

        h_flex()
            .w_full()
            .px_3()
            .py_1()
            .gap_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().tab_bar_background)
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        Icon::new(IconName::Table)
                            .size(IconSize::Small)
                            .color(Color::Muted),
                    )
                    .child(Label::new("Variables").size(LabelSize::Small))
                    .child(
                        div()
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .bg(cx.theme().colors().element_background)
                            .child(
                                Label::new(count_label)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                    .when(self.is_loading, |this| {
                        this.child(
                            Label::new("Refreshing...")
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(
                        h_flex()
                            .w(px(200.0))
                            .px_1p5()
                            .py_0p5()
                            .gap_1()
                            .items_center()
                            .rounded_sm()
                            .border_1()
                            .border_color(cx.theme().colors().border)
                            .bg(cx.theme().colors().editor_background)
                            .child(
                                Icon::new(IconName::MagnifyingGlass)
                                    .size(IconSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(div().flex_1().min_w_0().child(self.filter_editor.clone()))
                            .when(!self.filter_query.is_empty(), |this| {
                                this.child(
                                    IconButton::new("clear-variable-filter", IconName::Close)
                                        .icon_size(IconSize::XSmall)
                                        .shape(IconButtonShape::Square)
                                        .tooltip(Tooltip::text("Clear filter"))
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.set_filter_query(String::new(), window, cx);
                                        })),
                                )
                            }),
                    )
                    .child(
                        Button::new("toggle-auto-refresh-variables", "Auto")
                            .label_size(LabelSize::XSmall)
                            .style(if auto_refresh {
                                ButtonStyle::Tinted(ui::TintColor::Accent)
                            } else {
                                ButtonStyle::Subtle
                            })
                            .tooltip(Tooltip::text(if auto_refresh {
                                "Auto-refresh on cell execution: On"
                            } else {
                                "Auto-refresh on cell execution: Off"
                            }))
                            .on_click(cx.listener(|this, _, _window, cx| {
                                let next_value = !this.auto_refresh;
                                this.set_auto_refresh(next_value, cx);
                            })),
                    )
                    .child(
                        IconButton::new("refresh-variables", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .disabled(!is_connected)
                            .tooltip(|_window, cx| {
                                Tooltip::for_action("Refresh variables", &RefreshVariables, cx)
                            })
                            .on_click(cx.listener(|_this, _, _window, cx| {
                                cx.emit(VariableExplorerEvent::RefreshRequested);
                            })),
                    )
                    .child(
                        IconButton::new("close-variable-explorer", IconName::Close)
                            .icon_size(IconSize::Small)
                            .tooltip(|_window, cx| {
                                Tooltip::for_action(
                                    "Close Variable Explorer",
                                    &ToggleVariableExplorer,
                                    cx,
                                )
                            })
                            .on_click(cx.listener(|_this, _, _window, cx| {
                                cx.emit(VariableExplorerEvent::CloseRequested);
                            })),
                    ),
            )
    }

    fn render_table_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        h_flex()
            .w_full()
            .px_3()
            .py_1()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().surface_background)
            .child(
                div().w(px(140.0)).flex_none().child(
                    Label::new("Name")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
            )
            .child(
                div().w(px(110.0)).flex_none().child(
                    Label::new("Type")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
            )
            .child(
                div().w(px(95.0)).flex_none().child(
                    Label::new("Size / Shape")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
            )
            .child(
                div().flex_1().min_w_0().child(
                    Label::new("Value")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                ),
            )
            .child(div().w(px(24.0)).flex_none())
    }

    fn render_table_body(
        &self,
        filtered: &[&VariableInfo],
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        if let Some(unsupported_language) = &self.unsupported_language {
            return v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .px_4()
                .child(
                    Label::new(format!(
                        "Variable inspection is not supported for {unsupported_language} kernels yet."
                    ))
                    .size(LabelSize::Small)
                    .color(Color::Muted),
                )
                .into_any_element();
        }

        if let Some(error) = &self.error {
            let error_text = error.clone();
            return v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .px_4()
                .child(
                    Label::new(error_text)
                        .size(LabelSize::Small)
                        .color(Color::Error),
                )
                .child(
                    Button::new("retry-variable-refresh", "Retry")
                        .label_size(LabelSize::Small)
                        .on_click(cx.listener(|_this, _, _window, cx| {
                            cx.emit(VariableExplorerEvent::RefreshRequested);
                        })),
                )
                .into_any_element();
        }

        if !self.kernel_status.is_connected() && self.variables.is_empty() {
            let message = match self.kernel_status {
                KernelStatus::Starting | KernelStatus::Restarting => "Starting kernel...",
                KernelStatus::Error => "Kernel error — restart the kernel to inspect variables.",
                KernelStatus::Shutdown | KernelStatus::ShuttingDown => {
                    "Start a kernel to inspect variables."
                }
                KernelStatus::Idle | KernelStatus::Busy => "No variables defined yet.",
            };
            return v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .px_4()
                .child(
                    Label::new(message)
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element();
        }

        if self.variables.is_empty() {
            return v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .px_4()
                .child(
                    Label::new("No variables defined yet. Run a cell to inspect variables.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .into_any_element();
        }

        if filtered.is_empty() {
            let query = self.filter_query.clone();
            return v_flex()
                .flex_1()
                .size_full()
                .items_center()
                .justify_center()
                .gap_1p5()
                .px_4()
                .child(
                    Label::new(format!("No variables match \"{query}\"."))
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
                .child(
                    Button::new("clear-empty-variable-filter", "Clear filter")
                        .label_size(LabelSize::Small)
                        .style(ButtonStyle::Subtle)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_filter_query(String::new(), window, cx);
                        })),
                )
                .into_any_element();
        }

        let colors = cx.theme().colors();
        let selected_name = self.selected_variable_name.as_deref();

        div()
            .id("variable-explorer-rows")
            .flex_1()
            .w_full()
            .overflow_y_scroll()
            .children(filtered.iter().enumerate().map(|(index, variable)| {
                let is_selected = selected_name == Some(variable.name.as_str());
                let variable_name = variable.name.clone();
                let copy_value = variable.value.clone();
                let shape_text = variable.shape.clone().unwrap_or_else(|| "—".to_string());

                h_flex()
                    .id(("variable-row", index))
                    .w_full()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .items_center()
                    .cursor_pointer()
                    .border_b_1()
                    .border_color(colors.border_variant.opacity(0.4))
                    .when(is_selected, |this| this.bg(colors.element_selected))
                    .when(!is_selected, |this| {
                        this.hover(|style| style.bg(colors.element_hover))
                    })
                    .on_click(cx.listener(move |this, _, _window, cx| {
                        this.select_variable(variable_name.clone(), cx);
                    }))
                    .child(
                        div()
                            .w(px(140.0))
                            .flex_none()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_buffer(cx)
                            .text_xs()
                            .text_color(colors.text)
                            .child(variable.name.clone()),
                    )
                    .child(
                        div()
                            .w(px(110.0))
                            .flex_none()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_buffer(cx)
                            .text_xs()
                            .text_color(colors.text_accent)
                            .child(variable.type_name.clone()),
                    )
                    .child(
                        div()
                            .w(px(95.0))
                            .flex_none()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_buffer(cx)
                            .text_xs()
                            .text_color(colors.text_muted)
                            .child(shape_text),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .font_buffer(cx)
                            .text_xs()
                            .text_color(colors.text_muted)
                            .child(variable.value.clone()),
                    )
                    .child(
                        div()
                            .w(px(24.0))
                            .flex_none()
                            .flex()
                            .justify_end()
                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                cx.stop_propagation();
                            })
                            .child(
                                CopyButton::new(("copy-var-value", index), copy_value)
                                    .icon_size(IconSize::XSmall)
                                    .tooltip_label("Copy value"),
                            ),
                    )
            }))
            .into_any_element()
    }

    fn render_detail_pane(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let selected_name = self.selected_variable_name.as_deref()?;
        let summary = self
            .variables
            .iter()
            .find(|variable| variable.name == selected_name);

        let colors = cx.theme().colors();
        let display_type = self
            .selected_variable_detail
            .as_ref()
            .map(|detail| detail.type_name.clone())
            .or_else(|| summary.map(|variable| variable.type_name.clone()))
            .unwrap_or_default();
        let display_shape = self
            .selected_variable_detail
            .as_ref()
            .and_then(|detail| detail.shape.clone())
            .or_else(|| summary.and_then(|variable| variable.shape.clone()));
        let display_dtype = self
            .selected_variable_detail
            .as_ref()
            .and_then(|detail| detail.dtype.clone());
        let display_memory = self
            .selected_variable_detail
            .as_ref()
            .and_then(|detail| detail.memory_bytes)
            .map(format_memory_bytes);
        let display_value = self
            .selected_variable_detail
            .as_ref()
            .map(|detail| detail.value.clone())
            .or_else(|| summary.map(|variable| variable.value.clone()))
            .unwrap_or_default();
        let is_truncated = self
            .selected_variable_detail
            .as_ref()
            .is_some_and(|detail| detail.truncated);

        Some(
            v_flex()
                .w(px(DETAIL_PANE_WIDTH))
                .flex_none()
                .h_full()
                .border_l_1()
                .border_color(colors.border)
                .bg(colors.surface_background)
                .child(
                    h_flex()
                        .w_full()
                        .px_3()
                        .py_1()
                        .gap_2()
                        .items_center()
                        .justify_between()
                        .border_b_1()
                        .border_color(colors.border_variant)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .font_buffer(cx)
                                .text_xs()
                                .text_color(colors.text)
                                .child(selected_name.to_string()),
                        )
                        .child(
                            h_flex()
                                .gap_1()
                                .items_center()
                                .child(
                                    CopyButton::new("copy-detail-name", selected_name.to_string())
                                        .icon_size(IconSize::XSmall)
                                        .tooltip_label("Copy variable name"),
                                )
                                .child(
                                    CopyButton::new("copy-detail-value", display_value.clone())
                                        .icon_size(IconSize::XSmall)
                                        .tooltip_label("Copy value"),
                                )
                                .child(
                                    IconButton::new("close-variable-detail", IconName::Close)
                                        .icon_size(IconSize::XSmall)
                                        .shape(IconButtonShape::Square)
                                        .tooltip(Tooltip::text("Close inspector"))
                                        .on_click(cx.listener(|this, _, _window, cx| {
                                            this.clear_selection();
                                            cx.notify();
                                        })),
                                ),
                        ),
                )
                .child(
                    v_flex()
                        .w_full()
                        .px_3()
                        .py_1p5()
                        .gap_1()
                        .border_b_1()
                        .border_color(colors.border_variant)
                        .child(
                            h_flex()
                                .gap_2()
                                .child(
                                    Label::new("Type")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .text_ellipsis()
                                        .font_buffer(cx)
                                        .text_xs()
                                        .text_color(colors.text_accent)
                                        .child(display_type),
                                ),
                        )
                        .when_some(display_shape, |this, shape| {
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Label::new("Shape")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        div()
                                            .font_buffer(cx)
                                            .text_xs()
                                            .text_color(colors.text)
                                            .child(shape),
                                    ),
                            )
                        })
                        .when_some(display_dtype, |this, dtype| {
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Label::new("Dtype")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        div()
                                            .font_buffer(cx)
                                            .text_xs()
                                            .text_color(colors.text)
                                            .child(dtype),
                                    ),
                            )
                        })
                        .when_some(display_memory, |this, memory| {
                            this.child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Label::new("Memory")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        div()
                                            .font_buffer(cx)
                                            .text_xs()
                                            .text_color(colors.text)
                                            .child(memory),
                                    ),
                            )
                        }),
                )
                .child(
                    div()
                        .id("variable-detail-value")
                        .flex_1()
                        .w_full()
                        .p_2()
                        .overflow_y_scroll()
                        .overflow_x_scroll()
                        .bg(colors.editor_background)
                        .font_buffer(cx)
                        .text_xs()
                        .text_color(colors.text)
                        .when_some(self.detail_error.clone(), |this, error| {
                            this.child(
                                Label::new(error)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Error),
                            )
                        })
                        .when(self.detail_error.is_none(), |this| {
                            this.child(display_value)
                                .when(self.is_loading_detail, |this| {
                                    this.child(
                                        div().mt_1().child(
                                            Label::new("Loading full value...")
                                                .size(LabelSize::XSmall)
                                                .color(Color::Muted),
                                        ),
                                    )
                                })
                                .when(is_truncated && !self.is_loading_detail, |this| {
                                    this.child(
                                        div().mt_1().child(
                                            Label::new("Value preview truncated")
                                                .size(LabelSize::XSmall)
                                                .color(Color::Muted),
                                        ),
                                    )
                                })
                        }),
                ),
        )
    }
}

impl Render for VariableExplorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.is_open {
            return div().into_any_element();
        }

        let filtered = self.filtered_variables();
        let filtered_count = filtered.len();
        let colors = cx.theme().colors();

        v_flex()
            .w_full()
            .h(px(DRAWER_HEIGHT))
            .flex_none()
            .border_t_1()
            .border_color(colors.border)
            .bg(colors.panel_background)
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .child(self.render_header(filtered_count, window, cx))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .child(self.render_table_header(cx))
                            .child(self.render_table_body(&filtered, cx)),
                    )
                    .children(self.render_detail_pane(cx)),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use jupyter_protocol::{ExecutionCount, Media, ReplyError};
    use serde_json::json;
    use settings::SettingsStore;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn test_inspector_adapter_lookup() {
        assert!(inspector_for_language("python").is_some());
        assert!(inspector_for_language("Python3").is_some());
        assert!(inspector_for_language("IPython").is_some());
        assert!(inspector_for_language("julia").is_none());
        assert!(inspector_for_language("r").is_none());
    }

    #[test]
    fn test_python_requests_are_silent_without_history() {
        let adapter = inspector_for_language("python").expect("python adapter should exist");

        let list_request = adapter.list_variables_request();
        assert!(list_request.silent);
        assert!(!list_request.store_history);
        assert!(!list_request.allow_stdin);
        assert!(!list_request.stop_on_error);
        assert!(list_request.code.is_empty());
        assert!(
            list_request
                .user_expressions
                .as_ref()
                .is_some_and(|expressions| expressions.contains_key(INSPECTION_EXPRESSION_KEY))
        );

        let detail_request = adapter
            .inspect_variable_request("my_array")
            .expect("python adapter should support detail inspection");
        assert!(detail_request.silent);
        assert!(!detail_request.store_history);
        assert!(!detail_request.allow_stdin);
        assert!(
            detail_request
                .user_expressions
                .as_ref()
                .and_then(|expressions| expressions.get(INSPECTION_EXPRESSION_KEY))
                .is_some_and(|expr| expr.contains("my_array"))
        );
    }

    #[test]
    fn test_parse_inspection_response_plain_and_json_and_stream() -> Result<()> {
        let payload_json = json!({
            "variables": [
                { "name": "x", "type": "int", "shape": null, "value": "42" },
                { "name": "arr", "type": "ndarray", "shape": "(3, 4)", "value": "array([[0, 1]])" }
            ],
            "total_count": 2,
            "truncated": false
        });

        let mut plain_expressions = StdHashMap::new();
        plain_expressions.insert(
            INSPECTION_EXPRESSION_KEY.to_string(),
            ExpressionResult::Ok {
                data: Media::new(vec![MediaType::Plain(payload_json.to_string())]),
                metadata: serde_json::Map::new(),
            },
        );
        let plain_reply = ExecuteReply {
            status: ReplyStatus::Ok,
            execution_count: ExecutionCount::new(0),
            payload: Vec::new(),
            user_expressions: Some(plain_expressions),
            error: None,
        };
        let parsed: VariableListPayload = parse_inspection_response(&plain_reply, "")?;
        assert_eq!(parsed.variables.len(), 2);
        assert_eq!(parsed.variables[0].name, "x");
        assert_eq!(parsed.variables[1].shape.as_deref(), Some("(3, 4)"));

        let mut json_expressions = StdHashMap::new();
        json_expressions.insert(
            INSPECTION_EXPRESSION_KEY.to_string(),
            ExpressionResult::Ok {
                data: Media::new(vec![MediaType::Json(payload_json.clone())]),
                metadata: serde_json::Map::new(),
            },
        );
        let json_reply = ExecuteReply {
            status: ReplyStatus::Ok,
            execution_count: ExecutionCount::new(0),
            payload: Vec::new(),
            user_expressions: Some(json_expressions),
            error: None,
        };
        let parsed_json: VariableListPayload = parse_inspection_response(&json_reply, "")?;
        assert_eq!(parsed_json, parsed);

        let stream_reply = ExecuteReply::default();
        let stream_output = format!("noise\n{INSPECTION_STREAM_PREFIX}{payload_json}\n");
        let parsed_stream: VariableListPayload =
            parse_inspection_response(&stream_reply, &stream_output)?;
        assert_eq!(parsed_stream, parsed);

        let mut error_expressions = StdHashMap::new();
        error_expressions.insert(
            INSPECTION_EXPRESSION_KEY.to_string(),
            ExpressionResult::Error {
                ename: "NameError".to_string(),
                evalue: "name 'x' is not defined".to_string(),
                traceback: Vec::new(),
            },
        );
        let error_reply = ExecuteReply {
            status: ReplyStatus::Ok,
            execution_count: ExecutionCount::new(0),
            payload: Vec::new(),
            user_expressions: Some(error_expressions),
            error: None,
        };
        assert!(parse_inspection_response::<VariableListPayload>(&error_reply, "").is_err());

        let failed_reply = ExecuteReply {
            status: ReplyStatus::Error,
            execution_count: ExecutionCount::new(0),
            payload: Vec::new(),
            user_expressions: None,
            error: Some(Box::new(ReplyError {
                ename: "RuntimeError".to_string(),
                evalue: "kernel boom".to_string(),
                traceback: Vec::new(),
            })),
        };
        assert!(parse_inspection_response::<VariableListPayload>(&failed_reply, "").is_err());

        Ok(())
    }

    #[test]
    fn test_format_memory_bytes() {
        assert_eq!(format_memory_bytes(512), "512 B");
        assert_eq!(format_memory_bytes(2048), "2.0 KB");
        assert_eq!(format_memory_bytes(3 * 1024 * 1024), "3.00 MB");
        assert_eq!(format_memory_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn test_python_inspector_expressions_in_python3() {
        let Ok(check) = smol::block_on(
            smol::process::Command::new("python3")
                .arg("--version")
                .output(),
        ) else {
            return;
        };
        if !check.status.success() {
            return;
        }

        let adapter = inspector_for_language("python").expect("python adapter");
        let list_expr = adapter
            .list_variables_request()
            .user_expressions
            .and_then(|mut map| map.remove(INSPECTION_EXPRESSION_KEY))
            .expect("list expression");
        let detail_expr = adapter
            .inspect_variable_request("arr")
            .and_then(|req| req.user_expressions)
            .and_then(|mut map| map.remove(INSPECTION_EXPRESSION_KEY))
            .expect("detail expression");
        let missing_expr = adapter
            .inspect_variable_request("does_not_exist")
            .and_then(|req| req.user_expressions)
            .and_then(|mut map| map.remove(INSPECTION_EXPRESSION_KEY))
            .expect("missing detail expression");

        let harness = r#"
import json, math, sys

def helper_func():
    return 1

class ArrayLike:
    shape = (10, 4)
    dtype = "float64"
    nbytes = 320
    def __repr__(self):
        return "ArrayLike(10x4)"

class BrokenRepr:
    def __repr__(self):
        raise RuntimeError("broken repr")

ns = {
    "__name__": "__main__",
    "__builtins__": __builtins__,
    "math": math,
    "helper_func": helper_func,
    "ArrayLike": ArrayLike,
    "In": [],
    "Out": {},
    "_private": 123,
    "x": 42,
    "arr": ArrayLike(),
    "broken": BrokenRepr(),
    "type": "shadowed",
    "list": [1, 2, 3],
}

list_expr, detail_expr, missing_expr = sys.argv[1], sys.argv[2], sys.argv[3]
list_out = repr(eval(list_expr, ns, ns))
detail_out = repr(eval(detail_expr, ns, ns))
missing_out = repr(eval(missing_expr, ns, ns))
leaked = [k for k in ns if k.startswith("_Zed") or k in ("_b", "_ns", "_out", "_target")]
print(json.dumps({
    "list": json.loads(list_out),
    "detail": json.loads(detail_out),
    "missing": json.loads(missing_out),
    "leaked": leaked,
}))
"#;

        let output = smol::block_on(
            smol::process::Command::new("python3")
                .args(["-c", harness, &list_expr, &detail_expr, &missing_expr])
                .output(),
        )
        .expect("python3 harness should execute");
        assert!(
            output.status.success(),
            "python3 harness failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let result: serde_json::Value =
            serde_json::from_slice(&output.stdout).expect("harness output should be valid JSON");
        assert_eq!(result["leaked"], json!([]));

        let list_payload: VariableListPayload =
            serde_json::from_value(result["list"].clone()).expect("valid VariableListPayload");
        let names: Vec<&str> = list_payload
            .variables
            .iter()
            .map(|variable| variable.name.as_str())
            .collect();
        assert_eq!(names, vec!["arr", "broken", "list", "type", "x"]);
        assert_eq!(list_payload.variables[0].shape.as_deref(), Some("(10, 4)"));
        assert_eq!(list_payload.variables[2].shape.as_deref(), Some("3"));

        let detail_response: VariableDetailResponse =
            serde_json::from_value(result["detail"].clone()).expect("valid VariableDetailResponse");
        assert!(detail_response.found);
        let detail = detail_response.variable.expect("detail should be present");
        assert_eq!(detail.name, "arr");
        assert_eq!(detail.shape.as_deref(), Some("(10, 4)"));
        assert_eq!(detail.dtype.as_deref(), Some("float64"));
        assert_eq!(detail.memory_bytes, Some(320));

        let missing_response: VariableDetailResponse =
            serde_json::from_value(result["missing"].clone())
                .expect("valid missing VariableDetailResponse");
        assert!(!missing_response.found);
        assert!(missing_response.variable.is_none());
    }

    #[gpui::test]
    async fn test_variable_explorer_filtering_and_selection(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let cx = cx.add_empty_window();
        let requested_inspections = Rc::new(RefCell::new(Vec::<String>::new()));

        let explorer = cx.update(|window, cx| {
            let explorer = cx.new(|cx| VariableExplorer::new(window, cx));
            let requested = requested_inspections.clone();
            cx.subscribe(&explorer, move |_explorer, event, _cx| {
                if let VariableExplorerEvent::InspectVariableRequested(name) = event {
                    requested.borrow_mut().push(name.clone());
                }
            })
            .detach();
            explorer
        });

        explorer.update(cx, |explorer, cx| {
            explorer.set_variables(
                VariableListPayload {
                    variables: vec![
                        VariableInfo {
                            name: "alpha".to_string(),
                            type_name: "float".to_string(),
                            shape: None,
                            value: "0.01".to_string(),
                        },
                        VariableInfo {
                            name: "matrix".to_string(),
                            type_name: "ndarray".to_string(),
                            shape: Some("(128, 64)".to_string()),
                            value: "array([[1.0, 2.0]])".to_string(),
                        },
                        VariableInfo {
                            name: "labels".to_string(),
                            type_name: "list".to_string(),
                            shape: Some("128".to_string()),
                            value: "['cat', 'dog']".to_string(),
                        },
                    ],
                    total_count: 3,
                    truncated: false,
                },
                cx,
            );
        });

        explorer.update_in(cx, |explorer, window, cx| {
            explorer.set_filter_query("ndarray".to_string(), window, cx);
            assert_eq!(explorer.filtered_variables().len(), 1);
            assert_eq!(explorer.filtered_variables()[0].name, "matrix");

            explorer.set_filter_query("128".to_string(), window, cx);
            assert_eq!(explorer.filtered_variables().len(), 2);

            explorer.set_filter_query("CAT".to_string(), window, cx);
            assert_eq!(explorer.filtered_variables().len(), 1);
            assert_eq!(explorer.filtered_variables()[0].name, "labels");

            explorer.set_filter_query(String::new(), window, cx);
            assert_eq!(explorer.filtered_variables().len(), 3);
        });

        explorer.update(cx, |explorer, cx| {
            explorer.select_variable("matrix".to_string(), cx);
            assert_eq!(explorer.selected_variable_name(), Some("matrix"));

            // Stale detail for a different variable is ignored.
            explorer.set_detail(
                "alpha",
                VariableDetailResponse {
                    found: true,
                    variable: Some(VariableDetail {
                        name: "alpha".to_string(),
                        type_name: "float".to_string(),
                        shape: None,
                        dtype: None,
                        memory_bytes: Some(24),
                        value: "0.01".to_string(),
                        truncated: false,
                    }),
                },
                cx,
            );
            assert!(explorer.selected_variable_detail().is_none());

            // Matching detail populates the detail pane.
            explorer.set_detail(
                "matrix",
                VariableDetailResponse {
                    found: true,
                    variable: Some(VariableDetail {
                        name: "matrix".to_string(),
                        type_name: "numpy.ndarray".to_string(),
                        shape: Some("(128, 64)".to_string()),
                        dtype: Some("float64".to_string()),
                        memory_bytes: Some(65536),
                        value: "array([[1.0, 2.0]])".to_string(),
                        truncated: false,
                    }),
                },
                cx,
            );
            assert_eq!(
                explorer
                    .selected_variable_detail()
                    .map(|detail| detail.dtype.as_deref()),
                Some(Some("float64"))
            );

            // Refreshing without `matrix` clears the stale selection.
            explorer.set_variables(
                VariableListPayload {
                    variables: vec![VariableInfo {
                        name: "alpha".to_string(),
                        type_name: "float".to_string(),
                        shape: None,
                        value: "0.01".to_string(),
                    }],
                    total_count: 1,
                    truncated: false,
                },
                cx,
            );
            assert!(explorer.selected_variable_name().is_none());
            assert!(explorer.selected_variable_detail().is_none());
        });

        assert_eq!(requested_inspections.borrow().as_slice(), &["matrix"]);
    }
}
