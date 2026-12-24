use std::path::{Path, PathBuf};

use chrono::Local;
use editor::{Editor, ToPoint as _};
use gpui::{
    App, Context, DismissEvent, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    Render, WeakEntity, Window, div, px,
};
use theme::ActiveTheme as _;
use ui::{Button, ButtonStyle, Color, Label, LabelSize, prelude::*};
use workspace::{ModalView, Workspace};

use crate::{daily, open_note_location, show_status_toast, vault_store::OrgVaultStore};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureKind {
    Todo,
    Note,
    Citation,
}

impl CaptureKind {
    fn label(self) -> &'static str {
        match self {
            Self::Todo => "TODO",
            Self::Note => "Note",
            Self::Citation => "Code Citation",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureDestination {
    DailyNote,
    Inbox,
}

impl CaptureDestination {
    fn label(self) -> &'static str {
        match self {
            Self::DailyNote => "Today's Daily Note",
            Self::Inbox => "inbox.org",
        }
    }
}

pub struct QuickCaptureModal {
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    title_editor: Entity<Editor>,
    kind: CaptureKind,
    destination: CaptureDestination,
    source_link: Option<String>,
    excerpt: Option<String>,
}

impl EventEmitter<DismissEvent> for QuickCaptureModal {}
impl ModalView for QuickCaptureModal {}

impl Focusable for QuickCaptureModal {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.title_editor.focus_handle(cx)
    }
}

impl QuickCaptureModal {
    pub fn open(workspace: WeakEntity<Workspace>, window: &mut Window, cx: &mut App) {
        let (source_link, excerpt) = capture_active_editor_context(&workspace, cx);
        let Some(ws) = workspace.upgrade() else {
            return;
        };
        let ws_weak = workspace;
        ws.update(cx, |workspace, cx| {
            workspace.toggle_modal(window, cx, |window, cx| {
                let title_editor = cx.new(|cx| {
                    let mut editor = Editor::single_line(window, cx);
                    editor.set_placeholder_text("Capture headline or task…", window, cx);
                    editor
                });
                let default_kind = if excerpt.is_some() {
                    CaptureKind::Citation
                } else {
                    CaptureKind::Todo
                };
                Self {
                    workspace: ws_weak,
                    focus_handle: cx.focus_handle(),
                    title_editor,
                    kind: default_kind,
                    destination: CaptureDestination::DailyNote,
                    source_link,
                    excerpt,
                }
            });
        });
    }

    fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let title = self.title_editor.read(cx).text(cx).trim().to_string();
        if title.is_empty() {
            cx.emit(DismissEvent);
            return;
        }

        let Some(ws) = self.workspace.upgrade() else {
            cx.emit(DismissEvent);
            return;
        };
        let Some(store) = OrgVaultStore::for_workspace(ws.entity_id(), cx) else {
            cx.emit(DismissEvent);
            return;
        };
        let Some(vault_root) = store.read(cx).vault_root().map(Path::to_path_buf) else {
            show_status_toast(&self.workspace, "Open a folder to capture Org notes.", cx);
            cx.emit(DismissEvent);
            return;
        };

        let today = Local::now().date_naive();
        let target_path = match self.destination {
            CaptureDestination::DailyNote => match daily::ensure_daily_note(&vault_root, today) {
                Ok(path) => path,
                Err(err) => {
                    show_status_toast(&self.workspace, format!("Capture error: {err:#}"), cx);
                    cx.emit(DismissEvent);
                    return;
                }
            },
            CaptureDestination::Inbox => {
                let inbox = vault_root.join("inbox.org");
                if !inbox.exists() {
                    let header = "#+TITLE: Inbox\n#+FILETAGS: :inbox:\n\n";
                    if let Err(err) = std::fs::write(&inbox, header) {
                        show_status_toast(&self.workspace, format!("Inbox error: {err:#}"), cx);
                        cx.emit(DismissEvent);
                        return;
                    }
                }
                inbox
            }
        };

        let now = Local::now();
        let timestamp = now.format("[%Y-%m-%d %a %H:%M]").to_string();
        let mut entry = match self.kind {
            CaptureKind::Todo => format!("\n* TODO {title}\n  Captured {timestamp}\n"),
            CaptureKind::Note => format!("\n* {title}\n  Captured {timestamp}\n"),
            CaptureKind::Citation => format!("\n* {title} :citation:\n  Captured {timestamp}\n"),
        };

        if let Some(link) = &self.source_link {
            entry.push_str(&format!("  Source: {link}\n"));
        }
        if let Some(excerpt) = &self.excerpt
            && !excerpt.trim().is_empty()
        {
            entry.push_str("#+BEGIN_QUOTE\n");
            entry.push_str(excerpt.trim());
            entry.push_str("\n#+END_QUOTE\n");
        }

        let existing = std::fs::read_to_string(&target_path).unwrap_or_default();
        let updated = format!("{existing}{entry}");
        if let Err(err) = std::fs::write(&target_path, &updated) {
            show_status_toast(&self.workspace, format!("Failed to save capture: {err:#}"), cx);
            cx.emit(DismissEvent);
            return;
        }

        store.update(cx, |store, cx| {
            store.upsert_immediate(target_path.clone(), &updated, cx);
        });
        show_status_toast(
            &self.workspace,
            format!(
                "Captured {} to {}",
                self.kind.label(),
                target_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("note")
            ),
            cx,
        );
        let line = updated.lines().count().saturating_sub(1);
        open_note_location(self.workspace.clone(), target_path, Some(line), false, window, cx);
        cx.emit(DismissEvent);
    }
}

impl Render for QuickCaptureModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors();
        let _ = &self.focus_handle;

        v_flex()
            .w(px(520.))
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
            .child(
                h_flex()
                    .justify_between()
                    .child(Label::new("Org Quick Capture").size(LabelSize::Default))
                    .child(
                        Label::new("Enter to save · Esc to cancel")
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    ),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("cap-todo", "TODO")
                            .style(if self.kind == CaptureKind::Todo {
                                ButtonStyle::Tinted(ui::TintColor::Accent)
                            } else {
                                ButtonStyle::Subtle
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.kind = CaptureKind::Todo;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("cap-note", "Note")
                            .style(if self.kind == CaptureKind::Note {
                                ButtonStyle::Tinted(ui::TintColor::Accent)
                            } else {
                                ButtonStyle::Subtle
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.kind = CaptureKind::Note;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("cap-cite", "Citation")
                            .style(if self.kind == CaptureKind::Citation {
                                ButtonStyle::Tinted(ui::TintColor::Accent)
                            } else {
                                ButtonStyle::Subtle
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.kind = CaptureKind::Citation;
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("cap-dest", self.destination.label())
                            .style(ButtonStyle::Outlined)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.destination = match this.destination {
                                    CaptureDestination::DailyNote => CaptureDestination::Inbox,
                                    CaptureDestination::Inbox => CaptureDestination::DailyNote,
                                };
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.editor_background)
                    .child(self.title_editor.clone()),
            )
            .when_some(self.source_link.clone(), |this, link| {
                this.child(
                    Label::new(format!("Back-reference: {link}"))
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                )
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cap-cancel", "Cancel")
                            .style(ButtonStyle::Subtle)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(DismissEvent))),
                    )
                    .child(
                        Button::new("cap-save", "Capture")
                            .style(ButtonStyle::Filled)
                            .on_click(cx.listener(|this, _, window, cx| this.submit(window, cx))),
                    ),
            )
    }
}

fn capture_active_editor_context(
    workspace: &WeakEntity<Workspace>,
    cx: &App,
) -> (Option<String>, Option<String>) {
    let Some(ws) = workspace.upgrade() else {
        return (None, None);
    };
    let Some(editor) = ws
        .read(cx)
        .active_item(cx)
        .and_then(|item| item.act_as::<Editor>(cx))
    else {
        return (None, None);
    };

    let ed = editor.read(cx);
    let buffer_entity = ed.buffer().clone();
    let Some(singleton) = buffer_entity.read(cx).as_singleton() else {
        return (None, None);
    };
    let snapshot = buffer_entity.read(cx).snapshot(cx);
    let selection = ed.selections.newest_anchor();
    let start_point = selection.start.to_point(&snapshot);
    let end_point = selection.end.to_point(&snapshot);

    let abs_path: Option<PathBuf> = singleton
        .read(cx)
        .file()
        .and_then(|f| f.as_local())
        .map(|local| local.abs_path(cx));

    let source_link = abs_path.map(|path| {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file");
        format!("[[file:{}::{}][{}:{}]]", path.display(), start_point.row + 1, name, start_point.row + 1)
    });

    let excerpt = if start_point != end_point {
        let text: String = snapshot.text_for_range(start_point..end_point).collect();
        let trimmed = text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.chars().take(1200).collect())
        }
    } else {
        None
    };

    (source_link, excerpt)
}
