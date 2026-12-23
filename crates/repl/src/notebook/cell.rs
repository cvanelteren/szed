use std::sync::Arc;
use std::time::{Duration, Instant};

use editor::{Editor, EditorMode, MultiBuffer, SizingBehavior};
use futures::{StreamExt as _, future::Shared};
use gpui::{
    App, Entity, EventEmitter, Focusable, Hsla, InteractiveElement, RetainAllImageCache,
    StatefulInteractiveElement, Task, prelude::*,
};
use jupyter_protocol::{JupyterMessage, JupyterMessageContent, Stdio};
use language::{Buffer, Language, LanguageRegistry};
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use nbformat::v4::{CellId, CellMetadata, CellType};
use settings::Settings as _;
use ui::{CommonAnimationExt, IconButtonShape, prelude::*};
use util::ResultExt;
use zed_actions::notebook::InterruptKernel;

use crate::{
    notebook::{CODE_BLOCK_INSET, GUTTER_WIDTH},
    outputs::{
        Output,
        latex::preprocess_markdown_math,
        plain::{self, MAX_RETAINED_STREAM_BYTES, TerminalOutput},
        user_error::ErrorView,
    },
    repl_settings::ReplSettings,
};

const DEFAULT_VISIBLE_OUTPUTS_PER_CELL: usize = 24;
const OUTPUT_PAGE_INCREMENT: usize = 24;
const STREAM_FLUSH_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Copy, Clone, PartialEq, PartialOrd)]
pub enum CellPosition {
    First,
    Middle,
    Last,
}

pub enum CellControlType {
    RunCell,
    RerunCell,
    StopCell,
    ClearCell,
    CellOptions,
    CollapseCell,
    ExpandCell,
}

pub enum CellEvent {
    Run(CellId),
    FocusedIn(CellId),
    InputReply {
        value: String,
        parent_message: JupyterMessage,
    },
}

pub enum MarkdownCellEvent {
    FinishedEditing,
    Run(CellId),
}

impl CellControlType {
    fn icon_name(&self) -> IconName {
        match self {
            CellControlType::RunCell => IconName::PlayFilled,
            CellControlType::RerunCell => IconName::ArrowCircle,
            CellControlType::StopCell => IconName::Stop,
            CellControlType::ClearCell => IconName::ListX,
            CellControlType::CellOptions => IconName::Ellipsis,
            CellControlType::CollapseCell => IconName::ChevronDown,
            CellControlType::ExpandCell => IconName::ChevronRight,
        }
    }
    fn id(&self) -> &'static str {
        match self {
            CellControlType::RunCell => "CellControlType::RunCell",
            CellControlType::RerunCell => "CellControlType::RerunCell",
            CellControlType::StopCell => "CellControlType::StopCell",
            CellControlType::ClearCell => "CellControlType::ClearCell",
            CellControlType::CellOptions => "CellControlType::CellOptions",
            CellControlType::CollapseCell => "CellControlType::CollapseCelln",
            CellControlType::ExpandCell => "CellControlType::ExpandCell",
        }
    }
}

pub struct CellControl {
    button: IconButton,
}

impl CellControl {
    fn new(id: impl Into<SharedString>, control_type: CellControlType) -> Self {
        let icon_name = control_type.icon_name();
        let id = id.into();
        let button = IconButton::new(id, icon_name)
            .icon_size(IconSize::Small)
            .shape(IconButtonShape::Square);
        Self { button }
    }
}

impl Clickable for CellControl {
    fn on_click(
        self,
        handler: impl Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
    ) -> Self {
        let button = self.button.on_click(handler);
        Self { button }
    }

    fn cursor_style(self, _cursor_style: gpui::CursorStyle) -> Self {
        self
    }
}

/// A notebook cell
#[derive(Clone)]
pub enum Cell {
    Code(Entity<CodeCell>),
    Markdown(Entity<MarkdownCell>),
    Raw(Entity<RawCell>),
}

pub(crate) enum MovementDirection {
    Start,
    End,
}

fn convert_outputs(
    outputs: &[nbformat::v4::Output],
    window: &mut Window,
    cx: &mut App,
) -> Vec<Output> {
    outputs
        .iter()
        .map(|output| match output {
            nbformat::v4::Output::Stream { text, .. } => Output::Stream {
                content: cx.new(|cx| TerminalOutput::from_bounded(&text.0, window, cx)),
            },
            nbformat::v4::Output::DisplayData(display_data) => {
                Output::new_with_metadata(&display_data.data, Some(&display_data.metadata), None, window, cx)
            }
            nbformat::v4::Output::ExecuteResult(execute_result) => Output::new_with_metadata(
                &execute_result.data,
                Some(&execute_result.metadata),
                None,
                window,
                cx,
            ),
            nbformat::v4::Output::Error(error) => Output::ErrorOutput(ErrorView {
                ename: error.ename.clone(),
                evalue: error.evalue.clone(),
                traceback: cx.new(|cx| {
                    TerminalOutput::from_bounded(&error.traceback.join("\n"), window, cx)
                }),
            }),
        })
        .collect()
}

impl Cell {
    pub fn id(&self, cx: &App) -> CellId {
        match self {
            Cell::Code(code_cell) => code_cell.read(cx).id().clone(),
            Cell::Markdown(markdown_cell) => markdown_cell.read(cx).id().clone(),
            Cell::Raw(raw_cell) => raw_cell.read(cx).id().clone(),
        }
    }

    pub fn current_source(&self, cx: &App) -> String {
        match self {
            Cell::Code(code_cell) => code_cell.read(cx).current_source(cx),
            Cell::Markdown(markdown_cell) => markdown_cell.read(cx).current_source(cx),
            Cell::Raw(raw_cell) => raw_cell.read(cx).source.clone(),
        }
    }

    pub fn to_nbformat_cell(&self, cx: &App) -> nbformat::v4::Cell {
        match self {
            Cell::Code(code_cell) => code_cell.read(cx).to_nbformat_cell(cx),
            Cell::Markdown(markdown_cell) => markdown_cell.read(cx).to_nbformat_cell(cx),
            Cell::Raw(raw_cell) => raw_cell.read(cx).to_nbformat_cell(),
        }
    }

    pub fn is_dirty(&self, cx: &App) -> bool {
        match self {
            Cell::Code(code_cell) => code_cell.read(cx).is_dirty(cx),
            Cell::Markdown(markdown_cell) => markdown_cell.read(cx).is_dirty(cx),
            Cell::Raw(_) => false,
        }
    }

    pub fn load(
        cell: &nbformat::v4::Cell,
        languages: &Arc<LanguageRegistry>,
        notebook_language: Shared<Task<Option<Arc<Language>>>>,
        window: &mut Window,
        cx: &mut App,
    ) -> Self {
        match cell {
            nbformat::v4::Cell::Markdown {
                id,
                metadata,
                source,
                attachments,
            } => {
                let source = source.concat();

                let entity = cx.new(|cx| {
                    MarkdownCell::new(
                        id.clone(),
                        metadata.clone(),
                        source,
                        attachments.clone(),
                        languages.clone(),
                        window,
                        cx,
                    )
                });

                Cell::Markdown(entity)
            }
            nbformat::v4::Cell::Code {
                id,
                metadata,
                execution_count,
                source,
                outputs,
            } => {
                let text = source.concat();
                let raw_outputs = outputs.clone();

                // Defer output entity hydration until the cell is rendered in the
                // virtualized list so large notebooks open instantaneously.
                Cell::Code(cx.new(|cx| {
                    CodeCell::new(
                        CellSource::Existing {
                            execution_count: *execution_count,
                            outputs: Vec::new(),
                            raw_outputs,
                        },
                        id.clone(),
                        metadata.clone(),
                        text,
                        languages.clone(),
                        notebook_language,
                        window,
                        cx,
                    )
                }))
            }
            nbformat::v4::Cell::Raw {
                id,
                metadata,
                source,
            } => Cell::Raw(cx.new(|_| RawCell {
                id: id.clone(),
                metadata: metadata.clone(),
                source: source.concat(),
                selected: false,
                cell_position: None,
            })),
        }
    }

    pub(crate) fn move_to(&self, direction: MovementDirection, window: &mut Window, cx: &mut App) {
        fn move_in_editor(
            editor: &Entity<Editor>,
            direction: MovementDirection,
            window: &mut Window,
            cx: &mut App,
        ) {
            editor.update(cx, |editor, cx| {
                match direction {
                    MovementDirection::Start => {
                        editor.move_to_beginning(&Default::default(), window, cx);
                    }
                    MovementDirection::End => {
                        editor.move_to_end(&Default::default(), window, cx);
                    }
                }
                editor.focus_handle(cx).focus(window, cx);
            })
        }

        match self {
            Cell::Code(cell) => {
                cell.update(cx, |cell, cx| {
                    move_in_editor(&cell.editor, direction, window, cx)
                });
            }
            Cell::Markdown(cell) => {
                cell.update(cx, |cell, cx| {
                    cell.set_editing(true);
                    move_in_editor(&cell.editor, direction, window, cx);

                    cx.notify();
                });
            }
            _ => {}
        }
    }

    pub(crate) fn editor<'a>(&'a self, cx: &'a App) -> Option<&'a Entity<Editor>> {
        match self {
            Cell::Code(cell) => Some(cell.read(cx).editor()),
            Cell::Markdown(cell) => Some(cell.read(cx).editor()),
            _ => None,
        }
    }
}

pub trait RenderableCell: Render {
    const CELL_TYPE: CellType;

    fn id(&self) -> &CellId;
    fn cell_type(&self) -> CellType;
    fn metadata(&self) -> &CellMetadata;
    fn source(&self) -> &String;
    fn selected(&self) -> bool;
    fn set_selected(&mut self, selected: bool) -> &mut Self;
    fn selected_bg_color(&self, _window: &mut Window, cx: &mut Context<Self>) -> Hsla {
        if self.selected() {
            let mut color = cx.theme().colors().element_hover;
            color.fade_out(0.5);
            color
        } else {
            // Not sure if this is correct, previous was TODO: this is wrong
            gpui::transparent_black()
        }
    }
    fn control(&self, _window: &mut Window, _cx: &mut Context<Self>) -> Option<CellControl> {
        None
    }

    fn cell_position_spacer(
        &self,
        is_first: bool,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let cell_position = self.cell_position();

        if (cell_position == Some(&CellPosition::First) && is_first)
            || (cell_position == Some(&CellPosition::Last) && !is_first)
        {
            Some(div().flex().w_full().h(DynamicSpacing::Base12.px(cx)))
        } else {
            None
        }
    }

    fn gutter(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_selected = self.selected();

        div()
            .relative()
            .self_stretch()
            .w(px(GUTTER_WIDTH))
            .child(
                div()
                    .w(px(GUTTER_WIDTH))
                    .flex()
                    .flex_none()
                    .justify_center()
                    .h_full()
                    .child(
                        div()
                            .flex_none()
                            .w(px(1.))
                            .h_full()
                            .when(is_selected, |this| this.bg(cx.theme().colors().icon_accent))
                            .when(!is_selected, |this| this.bg(cx.theme().colors().border)),
                    ),
            )
            .when_some(self.control(window, cx), |this, control| {
                this.child(
                    div()
                        .absolute()
                        .top(px(CODE_BLOCK_INSET - 2.0))
                        .left_0()
                        .flex()
                        .flex_none()
                        .w(px(GUTTER_WIDTH))
                        .h(px(GUTTER_WIDTH + 12.0))
                        .items_center()
                        .justify_center()
                        .bg(cx.theme().colors().tab_bar_background)
                        .child(control.button),
                )
            })
    }

    fn cell_position(&self) -> Option<&CellPosition>;
    fn set_cell_position(&mut self, position: CellPosition) -> &mut Self;
}

pub trait RunnableCell: RenderableCell {
    fn execution_count(&self) -> Option<i32>;
    fn set_execution_count(&mut self, count: i32) -> &mut Self;
    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) -> ();
}

/// Creates a cell's buffer along with a task that keeps its injections resolved.
/// This task is subscribed to `LanguageRegistry`'s changes, so that the cell is re-parsed
/// whenever loaded languages change. This is a simpler version of what
/// `LspStore::maintain_buffer_languages` does for other project buffers, but this way does not
/// require registering each cell as a project buffer.
fn new_cell_buffer(
    source: &str,
    languages: Arc<LanguageRegistry>,
    cx: &mut App,
) -> (Entity<Buffer>, Task<()>) {
    let buffer = cx.new(|cx| {
        let buffer = Buffer::local(source, cx);
        buffer.set_language_registry(languages.clone());
        buffer
    });

    let weak_buffer = buffer.downgrade();
    let mut registry_changes = languages.subscribe();
    let reparse_task = cx.spawn(async move |cx| {
        while registry_changes.next().await.is_some() {
            let updated = weak_buffer.update(cx, |buffer, cx| {
                if buffer.contains_unknown_injections() {
                    buffer.reparse(cx, false);
                }
            });
            if updated.is_err() {
                break;
            }
        }
    });

    (buffer, reparse_task)
}

pub struct MarkdownCell {
    id: CellId,
    metadata: CellMetadata,
    attachments: Option<serde_json::Value>,
    image_cache: Entity<RetainAllImageCache>,
    source: String,
    editor: Entity<Editor>,
    markdown: Entity<Markdown>,
    editing: bool,
    selected: bool,
    cell_position: Option<CellPosition>,
    _editor_subscription: gpui::Subscription,
    _reparse_task: Task<()>,
}

impl EventEmitter<MarkdownCellEvent> for MarkdownCell {}

impl MarkdownCell {
    pub fn new(
        id: CellId,
        metadata: CellMetadata,
        source: String,
        attachments: Option<serde_json::Value>,
        languages: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (buffer, reparse_task) = new_cell_buffer(&source, languages.clone(), cx);
        let multi_buffer = cx.new(|cx| MultiBuffer::singleton(buffer.clone(), cx));

        let markdown_language = languages.language_for_name("Markdown");
        cx.spawn_in(window, async move |_this, cx| {
            if let Some(markdown) = markdown_language.await.log_err() {
                buffer.update(cx, |buffer, cx| {
                    buffer.set_language(Some(markdown), cx);
                });
            }
        })
        .detach();

        let editor = cx.new(|cx| {
            let mut editor = Editor::new(
                EditorMode::Full {
                    scale_ui_elements_with_buffer_font_size: false,
                    show_active_line_background: false,
                    sizing_behavior: SizingBehavior::SizeByContent,
                },
                multi_buffer,
                None,
                window,
                cx,
            );

            editor.set_show_gutter(false, cx);
            editor.set_use_modal_editing(true);
            editor.disable_mouse_wheel_zoom();
            editor.disable_scrollbars_and_minimap(window, cx);
            editor
        });

        let rendered_source = preprocess_markdown_math(&source);
        let markdown = cx.new(|cx| Markdown::new(rendered_source.into(), None, None, cx));

        let editor_subscription =
            cx.subscribe(&editor, move |this, _editor, event, cx| match event {
                editor::EditorEvent::Blurred => {
                    if this.editing {
                        this.editing = false;
                        cx.emit(MarkdownCellEvent::FinishedEditing);
                        cx.notify();
                    }
                }
                _ => {}
            });

        let start_editing = source.is_empty();
        Self {
            id,
            metadata,
            attachments,
            image_cache: RetainAllImageCache::new(cx),
            source,
            editor,
            markdown,
            editing: start_editing,
            selected: false,
            cell_position: None,
            _editor_subscription: editor_subscription,
            _reparse_task: reparse_task,
        }
    }

    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    pub fn current_source(&self, cx: &App) -> String {
        let editor = self.editor.read(cx);
        let buffer = editor.buffer().read(cx);
        buffer
            .as_singleton()
            .map(|b| b.read(cx).text())
            .unwrap_or_default()
    }

    pub fn is_dirty(&self, cx: &App) -> bool {
        self.editor.read(cx).buffer().read(cx).is_dirty(cx)
    }

    pub fn to_nbformat_cell(&self, cx: &App) -> nbformat::v4::Cell {
        let source = self.current_source(cx);
        let source_lines: Vec<String> = source.lines().map(|l| format!("{}\n", l)).collect();

        nbformat::v4::Cell::Markdown {
            id: self.id.clone(),
            metadata: self.metadata.clone(),
            source: source_lines,
            attachments: self.attachments.clone(),
        }
    }

    pub fn is_editing(&self) -> bool {
        self.editing
    }

    pub fn set_editing(&mut self, editing: bool) {
        self.editing = editing;
    }

    pub fn reparse_markdown(&mut self, cx: &mut Context<Self>) {
        let editor = self.editor.read(cx);
        let buffer = editor.buffer().read(cx);
        let source = buffer
            .as_singleton()
            .map(|b| b.read(cx).text())
            .unwrap_or_default();

        self.source = source.clone();
        let rendered_source = preprocess_markdown_math(&source);
        self.markdown.update(cx, |markdown, cx| {
            markdown.reset(rendered_source.into(), cx);
        });
    }

    /// Called when user presses Shift+Enter or Ctrl+Enter while editing.
    /// Finishes editing and signals to move to the next cell.
    pub fn run(&mut self, cx: &mut Context<Self>) {
        if self.editing {
            self.editing = false;
            cx.emit(MarkdownCellEvent::FinishedEditing);
            cx.emit(MarkdownCellEvent::Run(self.id.clone()));
            cx.notify();
        }
    }
}

impl RenderableCell for MarkdownCell {
    const CELL_TYPE: CellType = CellType::Markdown;

    fn id(&self) -> &CellId {
        &self.id
    }

    fn cell_type(&self) -> CellType {
        CellType::Markdown
    }

    fn metadata(&self) -> &CellMetadata {
        &self.metadata
    }

    fn source(&self) -> &String {
        &self.source
    }

    fn selected(&self) -> bool {
        self.selected
    }

    fn set_selected(&mut self, selected: bool) -> &mut Self {
        self.selected = selected;
        self
    }

    fn control(&self, _window: &mut Window, _: &mut Context<Self>) -> Option<CellControl> {
        None
    }

    fn cell_position(&self) -> Option<&CellPosition> {
        self.cell_position.as_ref()
    }

    fn set_cell_position(&mut self, cell_position: CellPosition) -> &mut Self {
        self.cell_position = Some(cell_position);
        self
    }
}

impl Render for MarkdownCell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // If editing, show the editor
        if self.editing {
            return v_flex()
                .size_full()
                .children(self.cell_position_spacer(true, window, cx))
                .child(
                    h_flex()
                        .w_full()
                        .pr_6()
                        .rounded_xs()
                        .items_start()
                        .gap(DynamicSpacing::Base08.rems(cx))
                        .bg(self.selected_bg_color(window, cx))
                        .child(self.gutter(window, cx))
                        .child(
                            div()
                                .flex_1()
                                .p_3()
                                .bg(cx.theme().colors().editor_background)
                                .rounded_sm()
                                .child(self.editor.clone())
                                .on_mouse_down(
                                    gpui::MouseButton::Left,
                                    cx.listener(|_this, _event, _window, _cx| {
                                        // Prevent the click from propagating
                                    }),
                                ),
                        ),
                )
                .children(self.cell_position_spacer(false, window, cx));
        }

        // Preview mode - show rendered markdown

        let style = MarkdownStyle::themed(MarkdownFont::Preview, window, cx);

        v_flex()
            .size_full()
            .children(self.cell_position_spacer(true, window, cx))
            .child(
                h_flex()
                    .w_full()
                    .pr_6()
                    .rounded_xs()
                    .items_start()
                    .gap(DynamicSpacing::Base08.rems(cx))
                    .bg(self.selected_bg_color(window, cx))
                    .child(self.gutter(window, cx))
                    .child(
                        v_flex()
                            .image_cache(self.image_cache.clone())
                            .id("markdown-content")
                            .size_full()
                            .flex_1()
                            .p_3()
                            .font_ui(cx)
                            .text_size(TextSize::Default.rems(cx))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _event, window, cx| {
                                this.editing = true;
                                window.focus(&this.editor.focus_handle(cx), cx);
                                cx.notify();
                            }))
                            .child(MarkdownElement::new(self.markdown.clone(), style)),
                    ),
            )
            .children(self.cell_position_spacer(false, window, cx))
    }
}

struct PendingCellInput {
    prompt: String,
    password: bool,
    editor: Entity<Editor>,
    parent_message: JupyterMessage,
}

struct PendingStreamChunk {
    stream_name: &'static str,
    text: String,
}

pub struct CodeCell {
    id: CellId,
    metadata: CellMetadata,
    execution_count: Option<i32>,
    source: String,
    editor: Entity<editor::Editor>,
    outputs: Vec<Output>,
    raw_outputs: Vec<nbformat::v4::Output>,
    outputs_hydrated: bool,
    outputs_collapsed: bool,
    visible_output_limit: usize,
    pending_input: Option<PendingCellInput>,
    pending_stream: Option<PendingStreamChunk>,
    last_stream_flush: Option<Instant>,
    _stream_flush_task: Task<()>,
    selected: bool,
    cell_position: Option<CellPosition>,
    _language_task: Task<()>,
    _reparse_task: Task<()>,
    execution_start_time: Option<Instant>,
    execution_duration: Option<Duration>,
    is_executing: bool,
}

impl EventEmitter<CellEvent> for CodeCell {}

pub(super) enum CellSource {
    /// Crate a new empty cell
    None,
    /// Backed by an existing notebook cell
    Existing {
        execution_count: Option<i32>,
        outputs: Vec<Output>,
        raw_outputs: Vec<nbformat::v4::Output>,
    },
}

impl CellSource {
    fn into_outputs(self) -> (Option<i32>, Vec<Output>, Vec<nbformat::v4::Output>) {
        match self {
            CellSource::Existing {
                execution_count,
                outputs,
                raw_outputs,
            } => (execution_count, outputs, raw_outputs),
            CellSource::None => Default::default(),
        }
    }
}

impl CodeCell {
    pub(super) fn new(
        cell_source: CellSource,
        id: CellId,
        metadata: CellMetadata,
        source: String,
        languages: Arc<LanguageRegistry>,
        notebook_language: Shared<Task<Option<Arc<Language>>>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (buffer, reparse_task) = new_cell_buffer(&source, languages, cx);
        let multi_buffer = cx.new(|cx| MultiBuffer::singleton(buffer.clone(), cx));

        let editor = cx.new(|cx| {
            let mut editor = Editor::new(
                EditorMode::Full {
                    scale_ui_elements_with_buffer_font_size: false,
                    show_active_line_background: false,
                    sizing_behavior: SizingBehavior::SizeByContent,
                },
                multi_buffer,
                None,
                window,
                cx,
            );

            editor.disable_mouse_wheel_zoom();
            editor.disable_scrollbars_and_minimap(window, cx);
            editor.set_text(source.clone(), window, cx);
            editor.set_show_gutter(false, cx);
            editor.set_use_modal_editing(true);
            editor
        });

        let language_task = cx.spawn_in(window, async move |_this, cx| {
            let language = notebook_language.await;
            buffer.update(cx, |buffer, cx| {
                buffer.set_language(language.clone(), cx);
            });
        });

        let (execution_count, outputs, raw_outputs) = cell_source.into_outputs();
        let outputs_hydrated = raw_outputs.is_empty() || !outputs.is_empty();

        Self {
            id,
            metadata,
            execution_count,
            source,
            editor,
            outputs,
            raw_outputs,
            outputs_hydrated,
            outputs_collapsed: false,
            visible_output_limit: DEFAULT_VISIBLE_OUTPUTS_PER_CELL,
            pending_input: None,
            pending_stream: None,
            last_stream_flush: None,
            _stream_flush_task: Task::ready(()),
            selected: false,
            cell_position: None,
            execution_start_time: None,
            execution_duration: None,
            is_executing: false,
            _language_task: language_task,
            _reparse_task: reparse_task,
        }
    }

    pub fn set_language(&mut self, language: Option<Arc<Language>>, cx: &mut Context<Self>) {
        self.editor.update(cx, |editor, cx| {
            editor.buffer().update(cx, |buffer, cx| {
                if let Some(buffer) = buffer.as_singleton() {
                    buffer.update(cx, |buffer, cx| {
                        buffer.set_language(language, cx);
                    });
                }
            });
        });
    }

    pub fn editor(&self) -> &Entity<editor::Editor> {
        &self.editor
    }

    pub fn current_source(&self, cx: &App) -> String {
        let editor = self.editor.read(cx);
        let buffer = editor.buffer().read(cx);
        buffer
            .as_singleton()
            .map(|b| b.read(cx).text())
            .unwrap_or_default()
    }

    pub fn is_dirty(&self, cx: &App) -> bool {
        self.editor.read(cx).buffer().read(cx).is_dirty(cx)
    }

    pub fn to_nbformat_cell(&self, cx: &App) -> nbformat::v4::Cell {
        let source = self.current_source(cx);
        let source_lines: Vec<String> = source.lines().map(|l| format!("{}\n", l)).collect();

        nbformat::v4::Cell::Code {
            id: self.id.clone(),
            metadata: self.metadata.clone(),
            execution_count: self.execution_count,
            source: source_lines,
            outputs: self.raw_outputs.clone(),
        }
    }

    pub fn has_outputs(&self) -> bool {
        !self.outputs.is_empty() || !self.raw_outputs.is_empty() || self.pending_stream.is_some()
    }

    pub fn has_pending_input(&self) -> bool {
        self.pending_input.is_some()
    }

    pub fn clear_pending_input(&mut self) {
        self.pending_input = None;
    }

    pub fn clear_outputs(&mut self) {
        self.outputs.clear();
        self.raw_outputs.clear();
        self.outputs_hydrated = true;
        self.outputs_collapsed = false;
        self.visible_output_limit = DEFAULT_VISIBLE_OUTPUTS_PER_CELL;
        self.pending_input = None;
        self.pending_stream = None;
        self.last_stream_flush = None;
        self._stream_flush_task = Task::ready(());
        self.execution_duration = None;
    }

    pub fn toggle_outputs_collapsed(&mut self, cx: &mut Context<Self>) {
        self.outputs_collapsed = !self.outputs_collapsed;
        cx.notify();
    }

    pub fn outputs_collapsed(&self) -> bool {
        self.outputs_collapsed
    }

    pub fn rendered_outputs_len(&self) -> usize {
        self.outputs.len()
    }

    pub fn is_outputs_hydrated(&self) -> bool {
        self.outputs_hydrated
    }

    pub fn ensure_outputs_hydrated(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.outputs_hydrated {
            return;
        }
        self.outputs_hydrated = true;
        if !self.raw_outputs.is_empty() {
            self.outputs = convert_outputs(&self.raw_outputs, window, cx);
        }
    }

    pub fn has_execution_count(&self) -> bool {
        self.execution_count.is_some()
    }

    pub fn clear_execution_count(&mut self) {
        self.execution_count = None;
    }

    pub fn start_execution(&mut self) {
        self.execution_start_time = Some(Instant::now());
        self.execution_duration = None;
        self.pending_input = None;
        self.is_executing = true;
    }

    pub fn finish_execution(&mut self) {
        if let Some(start_time) = self.execution_start_time.take() {
            self.execution_duration = Some(start_time.elapsed());
        }
        self.pending_input = None;
        self.is_executing = false;
    }

    pub fn is_executing(&self) -> bool {
        self.is_executing
    }

    pub fn handle_input_request(
        &mut self,
        message: &JupyterMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let JupyterMessageContent::InputRequest(input_request) = &message.content {
            self.flush_pending_stream(window, cx);
            let prompt = input_request.prompt.clone();
            let password = input_request.password;

            let editor = cx.new(|cx| {
                let mut editor = Editor::single_line(window, cx);
                editor.set_placeholder_text("Type here and press Enter", window, cx);
                if password {
                    editor.set_masked(true, cx);
                }
                editor
            });
            window.focus(&editor.focus_handle(cx), cx);

            self.pending_input = Some(PendingCellInput {
                prompt,
                password,
                editor,
                parent_message: message.clone(),
            });
            cx.notify();
        }
    }

    pub fn submit_input(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pending_input) = self.pending_input.take() {
            let value = pending_input.editor.read(cx).text(cx);

            let display_text = if pending_input.password {
                format!(
                    "{}{}\n",
                    pending_input.prompt,
                    "*".repeat(value.chars().count())
                )
            } else {
                format!("{}{}\n", pending_input.prompt, value)
            };
            self.append_stream_now("stdout", &display_text, window, cx);

            cx.emit(CellEvent::InputReply {
                value,
                parent_message: pending_input.parent_message,
            });
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_pending_input_text_for_test(
        &mut self,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(pending) = &self.pending_input {
            pending.editor.update(cx, |editor, cx| {
                editor.set_text(text, window, cx);
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_input_details(&self) -> Option<(&str, bool)> {
        self.pending_input
            .as_ref()
            .map(|pending| (pending.prompt.as_str(), pending.password))
    }

    /// Displays a kernel-level failure (e.g. the kernel failed to launch because
    /// Python is not installed) as an error output on this cell, so the user gets
    /// feedback instead of a spinner that never resolves.
    pub fn show_kernel_error(
        &mut self,
        error_message: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ensure_outputs_hydrated(window, cx);
        self.outputs.push(Output::ErrorOutput(ErrorView {
            ename: "Kernel Error".to_string(),
            evalue: "cell could not be executed".to_string(),
            traceback: cx.new(|cx| TerminalOutput::from_bounded(error_message, window, cx)),
        }));
        self.raw_outputs
            .push(nbformat::v4::Output::Error(nbformat::v4::ErrorOutput {
                ename: "Kernel Error".to_string(),
                evalue: "cell could not be executed".to_string(),
                traceback: error_message.lines().map(ToString::to_string).collect(),
            }));
        self.execution_start_time = None;
        self.pending_input = None;
        self.is_executing = false;
        cx.notify();
    }

    pub fn execution_duration(&self) -> Option<Duration> {
        self.execution_duration
    }

    fn format_duration(duration: Duration) -> String {
        let total_secs = duration.as_secs_f64();
        if total_secs < 1.0 {
            format!("{:.0}ms", duration.as_millis())
        } else if total_secs < 60.0 {
            format!("{:.1}s", total_secs)
        } else {
            let minutes = (total_secs / 60.0).floor() as u64;
            let secs = total_secs % 60.0;
            format!("{}m {:.1}s", minutes, secs)
        }
    }

    fn clear_if_wait_marker(&mut self) {
        if matches!(self.outputs.last(), Some(Output::ClearOutputWaitMarker)) {
            self.outputs.clear();
            self.raw_outputs.clear();
        }
    }

    fn append_raw_stream(raw_outputs: &mut Vec<nbformat::v4::Output>, name: &str, text: &str) {
        if let Some(nbformat::v4::Output::Stream {
            name: last_name,
            text: last_text,
        }) = raw_outputs.last_mut()
            && last_name == name
        {
            last_text.0.push_str(text);
            if last_text.0.len() > MAX_RETAINED_STREAM_BYTES {
                let keep_tail = MAX_RETAINED_STREAM_BYTES - (MAX_RETAINED_STREAM_BYTES / 4);
                let head_keep = MAX_RETAINED_STREAM_BYTES / 4;
                let mut head_end = head_keep.min(last_text.0.len());
                while head_end > 0 && !last_text.0.is_char_boundary(head_end) {
                    head_end -= 1;
                }
                let mut tail_start = last_text.0.len().saturating_sub(keep_tail);
                while tail_start < last_text.0.len() && !last_text.0.is_char_boundary(tail_start) {
                    tail_start += 1;
                }
                if tail_start > head_end {
                    let mut compacted = String::with_capacity(MAX_RETAINED_STREAM_BYTES + 64);
                    compacted.push_str(&last_text.0[..head_end]);
                    compacted.push_str("\n... [earlier output omitted to cap memory] ...\n");
                    compacted.push_str(&last_text.0[tail_start..]);
                    last_text.0 = compacted;
                }
            }
            return;
        }

        let initial = if text.len() > MAX_RETAINED_STREAM_BYTES {
            let mut end = MAX_RETAINED_STREAM_BYTES;
            while end > 0 && !text.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}\n... [output truncated] ...\n", &text[..end])
        } else {
            text.to_string()
        };
        raw_outputs.push(nbformat::v4::Output::Stream {
            name: name.to_string(),
            text: nbformat::v4::MultilineString(initial),
        });
    }

    fn append_stream_now(
        &mut self,
        stream_name: &str,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if text.is_empty() {
            return;
        }
        self.ensure_outputs_hydrated(window, cx);
        self.clear_if_wait_marker();
        Self::append_raw_stream(&mut self.raw_outputs, stream_name, text);

        if let Some(Output::Stream { content }) = self.outputs.last_mut() {
            content.update(cx, |terminal, cx| {
                terminal.append_text(text, cx);
                cx.notify();
            });
        } else {
            self.outputs.push(Output::Stream {
                content: cx.new(|cx| TerminalOutput::from_bounded(text, window, cx)),
            });
        }
        self.last_stream_flush = Some(Instant::now());
    }

    pub fn flush_pending_stream(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pending) = self.pending_stream.take() {
            self.append_stream_now(pending.stream_name, &pending.text, window, cx);
            cx.notify();
        }
    }

    pub fn update_display_data(
        &mut self,
        data: &jupyter_protocol::Media,
        metadata: &serde_json::Map<String, serde_json::Value>,
        display_id: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.ensure_outputs_hydrated(window, cx);
        let mut updated = false;
        for output in &mut self.outputs {
            if output.display_id().as_deref() == Some(display_id) {
                *output = Output::new_with_metadata(
                    data,
                    Some(metadata),
                    Some(display_id.to_owned()),
                    window,
                    cx,
                );
                updated = true;
            }
        }
        if updated {
            cx.notify();
        }
        updated
    }

    pub fn handle_message(
        &mut self,
        message: &JupyterMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match &message.content {
            JupyterMessageContent::StreamContent(stream) => {
                let name = match stream.name {
                    Stdio::Stdout => "stdout",
                    Stdio::Stderr => "stderr",
                };
                let should_flush_immediately = self.pending_stream.is_none()
                    && self
                        .last_stream_flush
                        .is_none_or(|last| last.elapsed() >= STREAM_FLUSH_INTERVAL);

                if should_flush_immediately {
                    self.append_stream_now(name, &stream.text, window, cx);
                    cx.notify();
                    return;
                }

                // Coalesce high-frequency stream bursts (~60fps) without blocking the UI thread.
                if let Some(pending) = self.pending_stream.as_mut() {
                    if pending.stream_name == name {
                        pending.text.push_str(&stream.text);
                        return;
                    } else {
                        self.flush_pending_stream(window, cx);
                    }
                }

                self.pending_stream = Some(PendingStreamChunk {
                    stream_name: name,
                    text: stream.text.clone(),
                });
                let background_executor = cx.background_executor().clone();
                self._stream_flush_task = cx.spawn_in(window, async move |this, cx| {
                    background_executor.timer(STREAM_FLUSH_INTERVAL).await;
                    this.update_in(cx, |cell, window, cx| {
                        cell.flush_pending_stream(window, cx);
                    })
                    .ok();
                });
                return;
            }
            JupyterMessageContent::InputRequest(_) => {
                self.handle_input_request(message, window, cx);
                return;
            }
            JupyterMessageContent::DisplayData(display_data) => {
                self.flush_pending_stream(window, cx);
                self.ensure_outputs_hydrated(window, cx);
                self.clear_if_wait_marker();
                let display_id = display_data
                    .transient
                    .as_ref()
                    .and_then(|t| t.display_id.clone());
                self.outputs.push(Output::new_with_metadata(
                    &display_data.data,
                    Some(&display_data.metadata),
                    display_id,
                    window,
                    cx,
                ));
                self.raw_outputs.push(nbformat::v4::Output::DisplayData(
                    nbformat::v4::DisplayData {
                        data: display_data.data.clone(),
                        metadata: display_data.metadata.clone(),
                    },
                ));
            }
            JupyterMessageContent::ExecuteResult(execute_result) => {
                self.flush_pending_stream(window, cx);
                self.ensure_outputs_hydrated(window, cx);
                self.clear_if_wait_marker();
                let display_id = execute_result
                    .transient
                    .as_ref()
                    .and_then(|t| t.display_id.clone());
                self.outputs.push(Output::new_with_metadata(
                    &execute_result.data,
                    Some(&execute_result.metadata),
                    display_id,
                    window,
                    cx,
                ));
                self.raw_outputs.push(nbformat::v4::Output::ExecuteResult(
                    nbformat::v4::ExecuteResult {
                        execution_count: execute_result.execution_count,
                        data: execute_result.data.clone(),
                        metadata: execute_result.metadata.clone(),
                    },
                ));
            }
            JupyterMessageContent::UpdateDisplayData(update) => {
                self.flush_pending_stream(window, cx);
                if let Some(display_id) = update.transient.display_id.as_deref() {
                    self.update_display_data(&update.data, &update.metadata, display_id, window, cx);
                }
                return;
            }
            JupyterMessageContent::ClearOutput(options) => {
                self.pending_stream = None;
                self._stream_flush_task = Task::ready(());
                self.ensure_outputs_hydrated(window, cx);
                if !options.wait {
                    self.outputs.clear();
                    self.raw_outputs.clear();
                } else {
                    self.outputs.push(Output::ClearOutputWaitMarker);
                }
            }
            JupyterMessageContent::ExecuteInput(input) => {
                self.execution_count = serde_json::to_value(&input.execution_count)
                    .ok()
                    .and_then(|v| v.as_i64())
                    .map(|v| v as i32);
            }
            JupyterMessageContent::ExecuteReply(reply) => {
                self.flush_pending_stream(window, cx);
                for payload in &reply.payload {
                    if let jupyter_protocol::Payload::Page { data, .. } = payload {
                        self.ensure_outputs_hydrated(window, cx);
                        self.outputs.push(Output::new(data, None, window, cx));
                    }
                }
                self.finish_execution();
            }
            JupyterMessageContent::ErrorOutput(error) => {
                self.flush_pending_stream(window, cx);
                self.ensure_outputs_hydrated(window, cx);
                self.clear_if_wait_marker();
                self.outputs.push(Output::ErrorOutput(ErrorView {
                    ename: error.ename.clone(),
                    evalue: error.evalue.clone(),
                    traceback: cx.new(|cx| {
                        TerminalOutput::from_bounded(&error.traceback.join("\n"), window, cx)
                    }),
                }));
                self.raw_outputs
                    .push(nbformat::v4::Output::Error(nbformat::v4::ErrorOutput {
                        ename: error.ename.clone(),
                        evalue: error.evalue.clone(),
                        traceback: error.traceback.clone(),
                    }));
            }
            _ => {}
        }
        cx.notify();
    }

    pub fn gutter_output(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_selected = self.selected();
        let is_collapsed = self.outputs_collapsed;
        let toggle_icon = if is_collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };

        div()
            .relative()
            .self_stretch()
            .w(px(GUTTER_WIDTH))
            .child(
                div()
                    .w(px(GUTTER_WIDTH))
                    .flex()
                    .flex_none()
                    .justify_center()
                    .h_full()
                    .child(
                        div()
                            .flex_none()
                            .w(px(1.))
                            .h_full()
                            .when(is_selected, |this| this.bg(cx.theme().colors().icon_accent))
                            .when(!is_selected, |this| this.bg(cx.theme().colors().border)),
                    ),
            )
            .when(self.has_outputs(), |this| {
                this.child(
                    div()
                        .absolute()
                        .top(px(CODE_BLOCK_INSET - 2.0))
                        .left_0()
                        .flex()
                        .flex_none()
                        .w(px(GUTTER_WIDTH))
                        .h(px(GUTTER_WIDTH + 12.0))
                        .items_center()
                        .justify_center()
                        .bg(cx.theme().colors().tab_bar_background)
                        .child(
                            IconButton::new(
                                (ElementId::from(self.id.to_string()), "toggle-output"),
                                toggle_icon,
                            )
                            .icon_size(IconSize::XSmall)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_outputs_collapsed(cx);
                            })),
                        ),
                )
            })
    }
}

impl RenderableCell for CodeCell {
    const CELL_TYPE: CellType = CellType::Code;

    fn id(&self) -> &CellId {
        &self.id
    }

    fn cell_type(&self) -> CellType {
        CellType::Code
    }

    fn metadata(&self) -> &CellMetadata {
        &self.metadata
    }

    fn source(&self) -> &String {
        &self.source
    }

    fn control(&self, _window: &mut Window, cx: &mut Context<Self>) -> Option<CellControl> {
        let control_type = if self.is_executing {
            CellControlType::StopCell
        } else if self.has_outputs() {
            CellControlType::RerunCell
        } else {
            CellControlType::RunCell
        };

        Some(
            CellControl::new(control_type.id(), control_type).on_click(cx.listener(
                move |this, _, window, cx| {
                    if this.is_executing {
                        window.dispatch_action(Box::new(InterruptKernel), cx);
                    } else {
                        this.run(window, cx);
                    }
                },
            )),
        )
    }

    fn selected(&self) -> bool {
        self.selected
    }

    fn set_selected(&mut self, selected: bool) -> &mut Self {
        self.selected = selected;
        self
    }

    fn cell_position(&self) -> Option<&CellPosition> {
        self.cell_position.as_ref()
    }

    fn set_cell_position(&mut self, cell_position: CellPosition) -> &mut Self {
        self.cell_position = Some(cell_position);
        self
    }

    fn gutter(&self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let is_selected = self.selected();
        let execution_count = self.execution_count;

        div()
            .relative()
            .self_stretch()
            .w(px(GUTTER_WIDTH))
            .child(
                div()
                    .w(px(GUTTER_WIDTH))
                    .flex()
                    .flex_none()
                    .justify_center()
                    .h_full()
                    .child(
                        div()
                            .flex_none()
                            .w(px(1.))
                            .h_full()
                            .when(is_selected, |this| this.bg(cx.theme().colors().icon_accent))
                            .when(!is_selected, |this| this.bg(cx.theme().colors().border)),
                    ),
            )
            .when_some(self.control(window, cx), |this, control| {
                this.child(
                    div()
                        .absolute()
                        .top(px(CODE_BLOCK_INSET - 2.0))
                        .left_0()
                        .flex()
                        .flex_col()
                        .w(px(GUTTER_WIDTH))
                        .items_center()
                        .justify_center()
                        .bg(cx.theme().colors().tab_bar_background)
                        .child(control.button)
                        .when_some(execution_count, |this, count| {
                            this.child(
                                div()
                                    .mt_1()
                                    .text_xs()
                                    .text_color(cx.theme().colors().text_muted)
                                    .child(format!("{}", count)),
                            )
                        }),
                )
            })
    }
}

impl RunnableCell for CodeCell {
    fn run(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        cx.emit(CellEvent::Run(self.id.clone()));
    }

    fn execution_count(&self) -> Option<i32> {
        self.execution_count.filter(|&count| count > 0)
    }

    fn set_execution_count(&mut self, count: i32) -> &mut Self {
        self.execution_count = Some(count);
        self
    }
}

impl Render for CodeCell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.outputs_collapsed {
            self.ensure_outputs_hydrated(window, cx);
        }

        let output_max_height = ReplSettings::get_global(cx).output_max_height_lines;
        let output_max_height = if output_max_height > 0 {
            Some(window.line_height() * output_max_height as f32)
        } else {
            None
        };
        let output_max_width =
            plain::max_width_for_columns(ReplSettings::get_global(cx).max_columns, window, cx);
        // get the language from the editor's buffer
        let language_name = self
            .editor
            .read(cx)
            .buffer()
            .read(cx)
            .as_singleton()
            .and_then(|buffer| buffer.read(cx).language())
            .map(|lang| lang.name().to_string());

        let pending_input_element = self.pending_input.as_ref().map(|pending_input| {
            let prompt_label = if pending_input.prompt.is_empty() {
                "Input:".to_string()
            } else {
                pending_input.prompt.clone()
            };

            div()
                .mt_2()
                .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                    this.submit_input(window, cx);
                }))
                .w_full()
                .child(
                    v_flex()
                        .gap_1()
                        .child(Label::new(prompt_label).color(Color::Muted).size(LabelSize::Small))
                        .child(
                            h_flex()
                                .gap_2()
                                .items_center()
                                .child(
                                    div()
                                        .flex_1()
                                        .px_2()
                                        .py_1()
                                        .border_1()
                                        .border_color(cx.theme().colors().border_focused)
                                        .bg(cx.theme().colors().editor_background)
                                        .rounded_md()
                                        .child(pending_input.editor.clone()),
                                )
                                .child(
                                    Button::new(
                                        (ElementId::from(self.id.to_string()), "submit-stdin"),
                                        "Submit",
                                    )
                                    .style(ButtonStyle::Filled)
                                    .label_size(LabelSize::Small)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.submit_input(window, cx);
                                    })),
                                ),
                        ),
                )
        });

        let total_outputs = self.outputs.len();
        let shown_outputs = self.visible_output_limit.min(total_outputs);
        let hidden_outputs = total_outputs.saturating_sub(shown_outputs);
        let outputs_collapsed = self.outputs_collapsed;
        let show_output_area = self.has_outputs()
            || self.pending_input.is_some()
            || self.execution_duration.is_some()
            || self.is_executing;

        v_flex()
            .size_full()
            // TODO: Move base cell render into trait impl so we don't have to repeat this
            .children(self.cell_position_spacer(true, window, cx))
            // Editor portion
            .child(
                h_flex()
                    .w_full()
                    .pr_6()
                    .rounded_xs()
                    .items_start()
                    .gap(DynamicSpacing::Base08.rems(cx))
                    .bg(self.selected_bg_color(window, cx))
                    .child(self.gutter(window, cx))
                    .child(
                        div().py_1p5().w_full().child(
                            div()
                                .relative()
                                .flex()
                                .size_full()
                                .flex_1()
                                .py_3()
                                .px_5()
                                .rounded_lg()
                                .border_1()
                                .border_color(cx.theme().colors().border)
                                .bg(cx.theme().colors().editor_background)
                                .child(div().w_full().child(self.editor.clone()))
                                // lang badge in top-right corner
                                .when_some(language_name, |this, name| {
                                    this.child(
                                        div()
                                            .absolute()
                                            .top_1()
                                            .right_2()
                                            .px_2()
                                            .py_0p5()
                                            .rounded_md()
                                            .bg(cx.theme().colors().element_background.opacity(0.7))
                                            .text_xs()
                                            .text_color(cx.theme().colors().text_muted)
                                            .child(name),
                                    )
                                }),
                        ),
                    ),
            )
            .when(show_output_area, |this| {
                let execution_time_label = self.execution_duration.map(Self::format_duration);
                let is_executing = self.is_executing;
                let cell_id_str = self.id.to_string();
                this.child(
                    h_flex()
                        .w_full()
                        .pr_6()
                        .rounded_xs()
                        .items_start()
                        .gap(DynamicSpacing::Base08.rems(cx))
                        .bg(self.selected_bg_color(window, cx))
                        .child(self.gutter_output(window, cx))
                        .child(
                            div().py_1p5().w_full().child(
                                v_flex()
                                    .size_full()
                                    .flex_1()
                                    .py_3()
                                    .px_5()
                                    .rounded_lg()
                                    .border_1()
                                    .border_color(cx.theme().colors().border_variant)
                                    // execution status/time at the TOP
                                    .when(
                                        is_executing || execution_time_label.is_some(),
                                        |this| {
                                            let time_element = if is_executing {
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(IconName::ArrowCircle)
                                                            .size(IconSize::XSmall)
                                                            .color(Color::Warning)
                                                            .with_rotate_animation(2)
                                                            .into_any_element(),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(
                                                                cx.theme().colors().text_muted,
                                                            )
                                                            .child("Running..."),
                                                    )
                                                    .into_any_element()
                                            } else if let Some(duration_text) =
                                                execution_time_label.clone()
                                            {
                                                h_flex()
                                                    .gap_1()
                                                    .items_center()
                                                    .child(
                                                        Icon::new(IconName::Check)
                                                            .size(IconSize::XSmall)
                                                            .color(Color::Success),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_xs()
                                                            .text_color(
                                                                cx.theme().colors().text_muted,
                                                            )
                                                            .child(duration_text),
                                                    )
                                                    .into_any_element()
                                            } else {
                                                div().into_any_element()
                                            };
                                            this.child(div().mb_2().child(time_element))
                                        },
                                    )
                                    .when(outputs_collapsed, |this| {
                                        let output_count =
                                            self.outputs.len().max(self.raw_outputs.len());
                                        this.child(
                                            h_flex()
                                                .gap_2()
                                                .items_center()
                                                .child(
                                                    Label::new(format!(
                                                        "{output_count} output{} collapsed",
                                                        if output_count == 1 { "" } else { "s" }
                                                    ))
                                                    .size(LabelSize::Small)
                                                    .color(Color::Muted),
                                                )
                                                .child(
                                                    Button::new(
                                                        (
                                                            ElementId::from(cell_id_str.clone()),
                                                            "expand-outputs",
                                                        ),
                                                        "Expand",
                                                    )
                                                    .style(ButtonStyle::Subtle)
                                                    .label_size(LabelSize::XSmall)
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.toggle_outputs_collapsed(cx);
                                                    })),
                                                ),
                                        )
                                    })
                                    .when(!outputs_collapsed, |this| {
                                        this.child(
                                            v_flex()
                                                .id((
                                                    ElementId::from(cell_id_str.clone()),
                                                    "output-scroll",
                                                ))
                                                .w_full()
                                                .gap_2()
                                                .when_some(output_max_width, |div, max_width| {
                                                    div.max_w(max_width).overflow_x_scroll()
                                                })
                                                .when_some(output_max_height, |div, max_height| {
                                                    div.max_h(max_height).overflow_y_scroll()
                                                })
                                                .children(
                                                    self.outputs
                                                        .iter()
                                                        .take(shown_outputs)
                                                        .map(|output| {
                                                            div().children(
                                                                output.content(window, cx),
                                                            )
                                                        }),
                                                )
                                                .when(hidden_outputs > 0, |this| {
                                                    this.child(
                                                        h_flex()
                                                            .gap_2()
                                                            .pt_1()
                                                            .items_center()
                                                            .child(
                                                                Label::new(format!(
                                                                    "Showing {shown_outputs} of {total_outputs} outputs"
                                                                ))
                                                                .size(LabelSize::XSmall)
                                                                .color(Color::Muted),
                                                            )
                                                            .child(
                                                                Button::new(
                                                                    (
                                                                        ElementId::from(
                                                                            cell_id_str.clone(),
                                                                        ),
                                                                        "cell-show-more-outputs",
                                                                    ),
                                                                    format!(
                                                                        "Show {} more",
                                                                        hidden_outputs.min(
                                                                            OUTPUT_PAGE_INCREMENT
                                                                        )
                                                                    ),
                                                                )
                                                                .style(ButtonStyle::Subtle)
                                                                .label_size(LabelSize::XSmall)
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.visible_output_limit =
                                                                            this.visible_output_limit
                                                                                .saturating_add(
                                                                                    OUTPUT_PAGE_INCREMENT,
                                                                                );
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                            )
                                                            .child(
                                                                Button::new(
                                                                    (
                                                                        ElementId::from(
                                                                            cell_id_str.clone(),
                                                                        ),
                                                                        "cell-show-all-outputs",
                                                                    ),
                                                                    "Show all",
                                                                )
                                                                .style(ButtonStyle::Subtle)
                                                                .label_size(LabelSize::XSmall)
                                                                .on_click(cx.listener(
                                                                    |this, _, _, cx| {
                                                                        this.visible_output_limit =
                                                                            this.outputs.len();
                                                                        cx.notify();
                                                                    },
                                                                )),
                                                            ),
                                                    )
                                                }),
                                        )
                                    })
                                    .children(pending_input_element),
                            ),
                        ),
                )
            })
            // TODO: Move base cell render into trait impl so we don't have to repeat this
            .children(self.cell_position_spacer(false, window, cx))
    }
}

pub struct RawCell {
    id: CellId,
    metadata: CellMetadata,
    source: String,
    selected: bool,
    cell_position: Option<CellPosition>,
}

impl RawCell {
    pub fn new(id: CellId, metadata: CellMetadata, source: String) -> Self {
        Self {
            id,
            metadata,
            source,
            selected: false,
            cell_position: None,
        }
    }

    pub fn current_source(&self) -> String {
        self.source.clone()
    }

    pub fn metadata(&self) -> &CellMetadata {
        &self.metadata
    }

    pub fn set_source(&mut self, source: String) {
        self.source = source;
    }

    pub fn to_nbformat_cell(&self) -> nbformat::v4::Cell {
        let source_lines: Vec<String> = self.source.lines().map(|l| format!("{}\n", l)).collect();

        nbformat::v4::Cell::Raw {
            id: self.id.clone(),
            metadata: self.metadata.clone(),
            source: source_lines,
        }
    }
}

impl RenderableCell for RawCell {
    const CELL_TYPE: CellType = CellType::Raw;

    fn id(&self) -> &CellId {
        &self.id
    }

    fn cell_type(&self) -> CellType {
        CellType::Raw
    }

    fn metadata(&self) -> &CellMetadata {
        &self.metadata
    }

    fn source(&self) -> &String {
        &self.source
    }

    fn selected(&self) -> bool {
        self.selected
    }

    fn set_selected(&mut self, selected: bool) -> &mut Self {
        self.selected = selected;
        self
    }

    fn cell_position(&self) -> Option<&CellPosition> {
        self.cell_position.as_ref()
    }

    fn set_cell_position(&mut self, cell_position: CellPosition) -> &mut Self {
        self.cell_position = Some(cell_position);
        self
    }
}

impl Render for RawCell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            // TODO: Move base cell render into trait impl so we don't have to repeat this
            .children(self.cell_position_spacer(true, window, cx))
            .child(
                h_flex()
                    .w_full()
                    .pr_2()
                    .rounded_xs()
                    .items_start()
                    .gap(DynamicSpacing::Base08.rems(cx))
                    .bg(self.selected_bg_color(window, cx))
                    .child(self.gutter(window, cx))
                    .child(
                        div()
                            .flex()
                            .size_full()
                            .flex_1()
                            .p_3()
                            .font_ui(cx)
                            .text_size(TextSize::Default.rems(cx))
                            .child(self.source.clone()),
                    ),
            )
            // TODO: Move base cell render into trait impl so we don't have to repeat this
            .children(self.cell_position_spacer(false, window, cx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use collections::HashSet;
    use futures::FutureExt as _;
    use gpui::TestAppContext;
    use indoc::indoc;
    use language::LanguageConfig;
    use settings::SettingsStore;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });
    }

    /// Returns markdown-inline language for immediate registration into a buffer's language repo.
    fn markdown_inline_lang() -> Language {
        Language::new(
            LanguageConfig {
                name: "Markdown-Inline".into(),
                hidden: true,
                ..LanguageConfig::default()
            },
            Some(tree_sitter_md::INLINE_LANGUAGE.into()),
        )
        .with_highlights_query("(emphasis) @emphasis")
        .unwrap()
    }

    /// Registers Markdown-Inline the way the app does: available by name, but
    /// only loaded once a buffer's injection first asks for it.
    fn register_markdown_inline_lazily(languages: &LanguageRegistry) {
        languages.register_native_grammars([("markdown-inline", tree_sitter_md::INLINE_LANGUAGE)]);
        languages.register_test_language(LanguageConfig {
            name: "Markdown-Inline".into(),
            grammar: Some("markdown-inline".into()),
            hidden: true,
            ..LanguageConfig::default()
        });
    }

    fn assert_layer_languages(editor: &Entity<Editor>, expected_langs: &[&str], cx: &App) {
        let buffer = editor.read(cx).buffer().read(cx).as_singleton().unwrap();
        let snapshot = buffer.read(cx).snapshot();
        let actual = snapshot
            .syntax_layers_languages()
            .map(|language| language.name().to_string())
            .collect::<HashSet<String>>();

        let expected = expected_langs
            .iter()
            .map(|name| name.to_string())
            .collect::<HashSet<String>>();
        assert_eq!(
            expected, actual,
            "cell languages mismatch: expected {expected:?}, got {actual:?}"
        )
    }

    fn run_cell_language_test(cx: &mut TestAppContext, cell_source: &str, expected_langs: &[&str]) {
        init_test(cx);

        let languages = Arc::new(LanguageRegistry::test(cx.executor()));

        languages.add(languages::json_lang());
        languages.add(languages::rust_lang());
        languages.add(languages::markdown_lang());
        languages.add(Arc::new(markdown_inline_lang()));

        let metadata: CellMetadata = serde_json::from_str("{}").unwrap();

        let cx = cx.add_empty_window();
        let cell = cx.update(|window, cx| {
            cx.new(|cx| {
                MarkdownCell::new(
                    uuid::Uuid::new_v4().into(),
                    metadata,
                    cell_source.to_string(),
                    None,
                    languages,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();

        cell.read_with(cx, |cell, cx| {
            assert_layer_languages(&cell.editor, expected_langs, cx)
        });
    }

    #[gpui::test]
    fn test_markdown_cell_parses_injections(cx: &mut TestAppContext) {
        run_cell_language_test(cx, "Hello, World!", &["Markdown", "Markdown-Inline"]);
        run_cell_language_test(
            cx,
            indoc! {r#"
                Some *emphasized* text
                ```json
                { "foo": "bar" }
                ```
            "#},
            &["Markdown", "Markdown-Inline", "JSON"],
        );
        run_cell_language_test(
            cx,
            indoc! {r#"
                ```json
                [ "a", "b", { "foo": "bar" }]
                ```
                ```rs
                fn main() {
                    println!("Hello, World!");
                }
                ```
            "#},
            &["Markdown", "JSON", "Rust"],
        );
    }

    #[gpui::test]
    fn test_markdown_cell_parses_lazily_loaded_injections(cx: &mut TestAppContext) {
        init_test(cx);

        let languages = Arc::new(LanguageRegistry::test(cx.executor()));
        languages.add(languages::markdown_lang());
        register_markdown_inline_lazily(&languages);

        let metadata: CellMetadata = serde_json::from_str("{}").unwrap();

        let cx = cx.add_empty_window();
        let cell = cx.update(|window, cx| {
            cx.new(|cx| {
                MarkdownCell::new(
                    uuid::Uuid::new_v4().into(),
                    metadata,
                    "Some *emphasized* text".to_string(),
                    None,
                    languages,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();

        cell.read_with(cx, |cell, cx| {
            assert_layer_languages(&cell.editor, &["Markdown", "Markdown-Inline"], cx)
        });
    }

    #[gpui::test]
    fn test_code_cell_parses_lazily_loaded_injections(cx: &mut TestAppContext) {
        init_test(cx);

        let languages = Arc::new(LanguageRegistry::test(cx.executor()));
        languages.add(languages::markdown_lang());
        register_markdown_inline_lazily(&languages);

        // Any kernel language can inject others; Markdown is the injecting
        // language available to these tests.
        let notebook_language = Task::ready(Some(languages::markdown_lang())).shared();
        let metadata: CellMetadata = serde_json::from_str("{}").unwrap();

        let cx = cx.add_empty_window();
        let cell = cx.update(|window, cx| {
            cx.new(|cx| {
                CodeCell::new(
                    CellSource::None,
                    uuid::Uuid::new_v4().into(),
                    metadata,
                    "Some *emphasized* text".to_string(),
                    languages,
                    notebook_language,
                    window,
                    cx,
                )
            })
        });
        cx.run_until_parked();

        cell.read_with(cx, |cell, cx| {
            assert_layer_languages(&cell.editor, &["Markdown", "Markdown-Inline"], cx)
        });
    }
}
