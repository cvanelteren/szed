use std::path::PathBuf;

use chrono::Local;
use editor::scroll::Autoscroll;
use editor::{Editor, SelectionEffects, ToOffset as _, ToPoint as _};
use gpui::{
    App, ClipboardItem, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable,
    KeyDownEvent, Render, WeakEntity, Window, div, px,
};
use org_core::{
    LinkKind, NoteFormat, PlanningKind, TextEdit, cycle_todo_at_line, ensure_file_id,
    ensure_heading_id, format_org_timestamp, format_table_at_line, next_table_cell,
    parse_natural_date, parse_note, previous_table_cell, set_heading_tags,
    shift_timestamp_at_offset, table_new_row_edit, toggle_checkbox_at_line,
    upsert_planning_timestamp,
};
use text::Point;
use theme::ActiveTheme as _;
use ui::{Button, ButtonStyle, Label, LabelSize, prelude::*};
use uuid::Uuid;
use workspace::{ModalView, Workspace};

use crate::folding::with_folding_registry;
use crate::vault_store::OrgVaultStore;
use crate::{
    active_editor_and_text, apply_text_edits_to_editor, apply_text_edits_to_path,
    open_note_location, show_status_toast,
};

pub fn handle_cycle_fold(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut App) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let doc = parse_note(&path, &text);
    let cycled = with_folding_registry(cx, |registry, cx| {
        registry.sync_creases(&editor, &doc, window, cx);
        registry.cycle_fold_at_cursor(&editor, &doc, window, cx)
    });
    if !cycled {
        // When inside a table, Tab navigates to the next cell & aligns.
        if handle_table_next_cell(workspace, window, cx) {
            return;
        }
    }
}

pub fn handle_cycle_global_fold(
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let doc = parse_note(&path, &text);
    let stage = with_folding_registry(cx, |registry, cx| {
        registry.sync_creases(&editor, &doc, window, cx);
        registry.cycle_global_fold(&editor, &doc, window, cx)
    });
    show_status_toast(&workspace, format!("Org outline: {stage}"), cx);
}

pub fn handle_fold_all_drawers(
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let doc = parse_note(&path, &text);
    with_folding_registry(cx, |registry, cx| {
        registry.sync_creases(&editor, &doc, window, cx);
        registry.fold_all_drawers(&editor, &doc, window, cx);
    });
}

pub fn handle_cycle_todo(workspace: WeakEntity<Workspace>, _window: &mut Window, cx: &mut App) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let line = cursor_line_and_offset(&editor, cx).0;
    let doc = parse_note(&path, &text);
    if let Some(edits) = cycle_todo_at_line(&doc, line, Some(Local::now().naive_local())) {
        apply_text_edits_to_editor(&editor, edits, cx);
    }
}

pub fn handle_toggle_checkbox(
    workspace: WeakEntity<Workspace>,
    _window: &mut Window,
    cx: &mut App,
) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let line = cursor_line_and_offset(&editor, cx).0;
    let doc = parse_note(&path, &text);
    if let Some(edits) = toggle_checkbox_at_line(&doc, line) {
        apply_text_edits_to_editor(&editor, edits, cx);
    }
}

pub fn handle_ensure_heading_id(
    workspace: WeakEntity<Workspace>,
    _window: &mut Window,
    cx: &mut App,
) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let line = cursor_line_and_offset(&editor, cx).0;
    let doc = parse_note(&path, &text);
    let (id, edit) = if let Some(res) = ensure_heading_id(&doc, line) {
        res
    } else {
        ensure_file_id(&doc)
    };
    if let Some(edit) = edit {
        apply_text_edits_to_editor(&editor, vec![edit], cx);
    }
    let link = format!("[[id:{id}]]");
    cx.write_to_clipboard(ClipboardItem::new_string(link.clone()));
    show_status_toast(&workspace, format!("Copied {link} to clipboard"), cx);
}

pub fn handle_insert_timestamp(
    workspace: WeakEntity<Workspace>,
    active: bool,
    _window: &mut Window,
    cx: &mut App,
) {
    let Some((editor, _, _)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let today = Local::now().date_naive();
    let ts = format_org_timestamp(today, None, None, None, None, active);
    let (_, offset) = cursor_line_and_offset(&editor, cx);
    apply_text_edits_to_editor(
        &editor,
        vec![TextEdit {
            byte_range: offset..offset,
            replacement: ts,
            cursor_byte: None,
        }],
        cx,
    );
}

pub fn handle_shift_timestamp(
    workspace: WeakEntity<Workspace>,
    delta: i32,
    _window: &mut Window,
    cx: &mut App,
) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let (_, offset) = cursor_line_and_offset(&editor, cx);
    let doc = parse_note(&path, &text);
    if let Some(edit) = shift_timestamp_at_offset(&doc, offset, delta) {
        apply_text_edits_to_editor(&editor, vec![edit], cx);
    }
}

pub fn handle_table_format(workspace: WeakEntity<Workspace>, _window: &mut Window, cx: &mut App) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let line = cursor_line_and_offset(&editor, cx).0;
    let doc = parse_note(&path, &text);
    if let Some(edit) = format_table_at_line(&doc, line) {
        apply_text_edits_to_editor(&editor, vec![edit], cx);
    }
}

pub fn handle_table_next_cell(
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return false;
    };
    let (line, col) = cursor_line_and_col(&editor, cx);
    let doc = parse_note(&path, &text);
    let Some((edit, next_loc)) = next_table_cell(&doc, line, col) else {
        return false;
    };
    if let Some(edit) = edit {
        apply_text_edits_to_editor(&editor, vec![edit], cx);
    }
    move_editor_cursor(&editor, next_loc.line, next_loc.column_byte, window, cx);
    true
}

pub fn handle_table_prev_cell(
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return false;
    };
    let (line, col) = cursor_line_and_col(&editor, cx);
    let doc = parse_note(&path, &text);
    let Some((edit, prev_loc)) = previous_table_cell(&doc, line, col) else {
        return false;
    };
    if let Some(edit) = edit {
        apply_text_edits_to_editor(&editor, vec![edit], cx);
    }
    move_editor_cursor(&editor, prev_loc.line, prev_loc.column_byte, window, cx);
    true
}

pub fn handle_table_new_row(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut App) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let line = cursor_line_and_offset(&editor, cx).0;
    let doc = parse_note(&path, &text);
    if let Some((edit, new_loc)) = table_new_row_edit(&doc, line) {
        apply_text_edits_to_editor(&editor, vec![edit], cx);
        move_editor_cursor(&editor, new_loc.line, new_loc.column_byte, window, cx);
    }
}

pub fn handle_follow_link(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut App) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let (_, offset) = cursor_line_and_offset(&editor, cx);
    let doc = parse_note(&path, &text);
    let Some(link) = doc.link_at_offset(offset) else {
        show_status_toast(&workspace, "No Org/Wiki link under cursor.", cx);
        return;
    };

    if link.kind == LinkKind::Url {
        cx.open_url(&link.target);
        return;
    }

    let Some(ws) = workspace.upgrade() else {
        return;
    };
    let Some(store) = OrgVaultStore::for_workspace(ws.entity_id(), cx) else {
        return;
    };
    let index = store.read(cx).index().clone();

    if let Some(resolved) = index.resolve_link(&path, link) {
        if resolved
            .path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"))
        {
            let uri = format!("pdf://{}", resolved.path.display());
            extension_views::open_custom_view_in_workspace(
                workspace,
                "pdf".to_string(),
                uri,
                true,
                window,
                cx,
            );
            return;
        }
        open_note_location(workspace, resolved.path, resolved.heading_line, false, window, cx);
        return;
    }

    // Missing wiki/file target -> create a new Org note with #+TITLE: and :ID: drawer!
    if matches!(link.kind, LinkKind::Wiki | LinkKind::File) && !link.target.trim().is_empty() {
        let vault_root = store
            .read(cx)
            .vault_root()
            .map(|p| p.to_path_buf())
            .or_else(|| path.parent().map(|p| p.to_path_buf()));
        let Some(root) = vault_root else {
            return;
        };
        let target_clean = link.target.trim();
        let new_path: PathBuf = if target_clean.contains('.') {
            root.join(target_clean)
        } else {
            root.join(format!("{}.org", org_core::vault::slugify(target_clean)))
        };
        if let Some(parent) = new_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if !new_path.exists() {
            let new_id = Uuid::new_v4();
            let template = if NoteFormat::from_path(&new_path) == Some(NoteFormat::Markdown) {
                format!("---\ntitle: {target_clean}\nid: {new_id}\n---\n\n# {target_clean}\n\n")
            } else {
                format!(":PROPERTIES:\n:ID: {new_id}\n:END:\n#+TITLE: {target_clean}\n\n* Overview\n")
            };
            if let Err(err) = std::fs::write(&new_path, &template) {
                show_status_toast(&workspace, format!("Failed to create note: {err:#}"), cx);
                return;
            }
            store.update(cx, |store, cx| {
                store.upsert_immediate(new_path.clone(), &template, cx);
            });
            show_status_toast(
                &workspace,
                format!("Created note {}", new_path.display()),
                cx,
            );
        }
        open_note_location(workspace, new_path, None, false, window, cx);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlinePromptKind {
    Schedule,
    Deadline,
    EditTags,
    RenameNote,
}

impl InlinePromptKind {
    fn title(self) -> &'static str {
        match self {
            Self::Schedule => "Schedule Heading",
            Self::Deadline => "Set Heading Deadline",
            Self::EditTags => "Edit Heading Tags",
            Self::RenameNote => "Rename Note (Link-Safe)",
        }
    }

    fn placeholder(self) -> &'static str {
        match self {
            Self::Schedule | Self::Deadline => "today, +2d, mon, 2026-12-31 +1w -2d",
            Self::EditTags => "tag1 tag2 (or :tag1:tag2:)",
            Self::RenameNote => "New note filename or slug (e.g. research-hub.org)",
        }
    }
}

pub struct OrgPromptModal {
    workspace: WeakEntity<Workspace>,
    kind: InlinePromptKind,
    input_editor: Entity<Editor>,
    focus_handle: FocusHandle,
}

impl EventEmitter<DismissEvent> for OrgPromptModal {}
impl ModalView for OrgPromptModal {}

impl Focusable for OrgPromptModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input_editor.focus_handle(cx)
    }
}

impl OrgPromptModal {
    pub fn open(
        workspace: WeakEntity<Workspace>,
        kind: InlinePromptKind,
        window: &mut Window,
        cx: &mut App,
    ) {
        let initial_value = match kind {
            InlinePromptKind::EditTags => active_editor_and_text(&workspace, cx)
                .and_then(|(editor, path, text)| {
                    let line = cursor_line_and_offset(&editor, cx).0;
                    let doc = parse_note(&path, &text);
                    doc.heading_at_line(line).map(|h| h.tags.join(" "))
                })
                .unwrap_or_default(),
            InlinePromptKind::RenameNote => active_editor_and_text(&workspace, cx)
                .and_then(|(_, path, _)| {
                    path.file_name()
                        .and_then(|n| n.to_str())
                        .map(str::to_string)
                })
                .unwrap_or_default(),
            InlinePromptKind::Schedule | InlinePromptKind::Deadline => "today".to_string(),
        };

        let Some(ws) = workspace.upgrade() else {
            return;
        };
        let ws_weak = workspace;
        ws.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                let input_editor = cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_placeholder_text(kind.placeholder(), window, cx);
                    if !initial_value.is_empty() {
                        editor.set_text(initial_value, window, cx);
                    }
                    editor
                });
                Self {
                    workspace: ws_weak,
                    kind,
                    input_editor,
                    focus_handle: cx.focus_handle(),
                }
            });
        });
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.input_editor.read(cx).text(cx).trim().to_string();
        match self.kind {
            InlinePromptKind::Schedule | InlinePromptKind::Deadline => {
                let today = Local::now().date_naive();
                let Some(ts) = parse_natural_date(&value, today, true) else {
                    show_status_toast(
                        &self.workspace,
                        format!("Could not parse date: `{value}`"),
                        cx,
                    );
                    return;
                };
                if let Some((editor, path, text)) = active_editor_and_text(&self.workspace, cx) {
                    let line = cursor_line_and_offset(&editor, cx).0;
                    let doc = parse_note(&path, &text);
                    let planning_kind = if self.kind == InlinePromptKind::Schedule {
                        PlanningKind::Scheduled
                    } else {
                        PlanningKind::Deadline
                    };
                    if let Some(edit) = upsert_planning_timestamp(&doc, line, planning_kind, &ts) {
                        apply_text_edits_to_editor(&editor, vec![edit], cx);
                    }
                }
            }
            InlinePromptKind::EditTags => {
                if let Some((editor, path, text)) = active_editor_and_text(&self.workspace, cx) {
                    let line = cursor_line_and_offset(&editor, cx).0;
                    let doc = parse_note(&path, &text);
                    let tags: Vec<String> = value
                        .split(|c: char| c.is_whitespace() || c == ':' || c == ',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if let Some(edit) = set_heading_tags(&doc, line, &tags) {
                        apply_text_edits_to_editor(&editor, vec![edit], cx);
                    }
                }
            }
            InlinePromptKind::RenameNote => {
                if value.is_empty() {
                    cx.emit(DismissEvent);
                    return;
                }
                if let Some((_, old_path, _)) = active_editor_and_text(&self.workspace, cx)
                    && let Some(ws) = self.workspace.upgrade()
                    && let Some(store) = OrgVaultStore::for_workspace(ws.entity_id(), cx)
                {
                    let index = store.read(cx).index().clone();
                    if let Some(plan) = index.compute_rename_plan(&old_path, std::path::Path::new(&value)) {
                        let rewritten_count = plan.file_edits.len();
                        for (file_path, edits) in plan.file_edits {
                            apply_text_edits_to_path(&self.workspace, file_path, edits, cx);
                        }
                        if let Err(err) = std::fs::rename(&plan.old_path, &plan.new_path) {
                            show_status_toast(
                                &self.workspace,
                                format!("Rename failed: {err:#}"),
                                cx,
                            );
                        } else {
                            store.update(cx, |store, cx| store.schedule_full_scan(cx));
                            open_note_location(
                                self.workspace.clone(),
                                plan.new_path,
                                None,
                                false,
                                window,
                                cx,
                            );
                            show_status_toast(
                                &self.workspace,
                                format!(
                                    "Renamed note & updated links in {rewritten_count} file(s)"
                                ),
                                cx,
                            );
                        }
                    }
                }
            }
        }
        cx.emit(DismissEvent);
    }
}

impl Render for OrgPromptModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors();
        let _ = &self.focus_handle;

        v_flex()
            .w(px(460.))
            .p_4()
            .gap_3()
            .elevation_3(cx)
            .bg(theme.elevated_surface_background)
            .border_1()
            .border_color(theme.border)
            .rounded_lg()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "enter" {
                    this.submit(window, cx);
                } else if event.keystroke.key == "escape" {
                    cx.emit(DismissEvent);
                }
            }))
            .child(Label::new(self.kind.title()).size(LabelSize::Default))
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.editor_background)
                    .child(self.input_editor.clone()),
            )
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("prompt-cancel", "Cancel")
                            .style(ButtonStyle::Subtle)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("prompt-ok", "Apply")
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

pub fn cursor_line_and_offset(editor: &Entity<Editor>, cx: &App) -> (usize, usize) {
    let ed = editor.read(cx);
    let snapshot = ed.buffer().read(cx).snapshot(cx);
    let head = ed.selections.newest_anchor().head();
    let point = head.to_point(&snapshot);
    let offset = head.to_offset(&snapshot).0;
    (point.row as usize, offset)
}

fn cursor_line_and_col(editor: &Entity<Editor>, cx: &App) -> (usize, usize) {
    let ed = editor.read(cx);
    let snapshot = ed.buffer().read(cx).snapshot(cx);
    let head = ed.selections.newest_anchor().head();
    let point = head.to_point(&snapshot);
    (point.row as usize, point.column as usize)
}

fn move_editor_cursor(
    editor: &Entity<Editor>,
    line: usize,
    column_byte: usize,
    window: &mut Window,
    cx: &mut App,
) {
    editor.update(cx, |editor, cx| {
        let snapshot = editor.buffer().read(cx).snapshot(cx);
        let max_row = snapshot.max_point().row;
        let row = (line as u32).min(max_row);
        let line_len = snapshot.line_len(multi_buffer::MultiBufferRow(row));
        let col = (column_byte as u32).min(line_len);
        let anchor = snapshot.anchor_before(Point::new(row, col));
        editor.change_selections(
            SelectionEffects::scroll(Autoscroll::fit()),
            window,
            cx,
            |s| s.select_anchor_ranges([anchor..anchor]),
        );
        cx.notify();
    });
}
