pub mod babel;
pub mod capture;
pub mod daily;
pub mod editor_controller;
pub mod export;
pub mod folding;
pub mod graph_view;
pub mod math_cache;
pub mod preview_view;
pub mod vault_panel;
pub mod vault_store;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use editor::scroll::Autoscroll;
use editor::{Editor, EditorEvent, SelectionEffects};
use gpui::{App, Entity, Focusable as _, Subscription, WeakEntity, Window, actions, prelude::*};
use org_core::{NoteFormat, TextEdit, parse_note};
use text::{Bias, Point};
use util::ResultExt as _;
use workspace::{
    OpenOptions, OpenVisible, Toast, Workspace, notifications::NotificationId,
};

use crate::capture::QuickCaptureModal;
use crate::editor_controller::{InlinePromptKind, OrgPromptModal, cursor_line_and_offset};
use crate::folding::with_folding_registry;
use crate::graph_view::{GraphMode, OrgGraphView};
use crate::preview_view::{OrgPreviewMode, OrgPreviewView};
use crate::vault_panel::OrgVaultPanel;
use crate::vault_store::OrgVaultStore;

actions!(
    org_mode,
    [
        /// Toggles focus on the Org Vault dock panel (Backlinks, Agenda & Tags).
        ToggleVaultPanel,
        /// Opens the global interactive Org Knowledge Graph.
        OpenKnowledgeGraph,
        /// Opens the local neighborhood Org Knowledge Graph following the active note.
        OpenLocalGraph,
        /// Opens the live Org Preview view.
        OpenPreview,
        /// Opens the live Org Preview view split to the side.
        OpenPreviewToTheSide,
        /// Opens a following Org Preview view that tracks the active note.
        OpenFollowingPreview,
        /// Cycles Org heading/drawer/block fold state (FOLDED -> CHILDREN -> SUBTREE).
        CycleFold,
        /// Cycles global Org outline visibility (OVERVIEW -> CONTENTS -> SHOW ALL).
        CycleGlobalFold,
        /// Folds all property and logbook drawers in the active Org document.
        FoldAllDrawers,
        /// Cycles the TODO state of the enclosing Org heading (auto-updating CLOSED:).
        CycleTodo,
        /// Toggles the Org checkbox on the current line and updates parent progress cookies.
        ToggleCheckbox,
        /// Edits tags on the enclosing Org heading.
        EditTags,
        /// Ensures an :ID: property exists on the current heading/file and copies [[id:...]].
        EnsureHeadingId,
        /// Inserts an active Org timestamp (<YYYY-MM-DD Day>) at the cursor.
        InsertActiveTimestamp,
        /// Inserts an inactive Org timestamp ([YYYY-MM-DD Day]) at the cursor.
        InsertInactiveTimestamp,
        /// Schedules the enclosing Org heading (SCHEDULED: <...>).
        ScheduleHeading,
        /// Sets a deadline on the enclosing Org heading (DEADLINE: <...>).
        SetDeadline,
        /// Increments the date/time field of the Org timestamp under cursor.
        ShiftTimestampUp,
        /// Decrements the date/time field of the Org timestamp under cursor.
        ShiftTimestampDown,
        /// Aligns and formats the Org table under cursor.
        TableFormat,
        /// Aligns the Org table and jumps to the next cell (adding a row at the end).
        TableNextCell,
        /// Aligns the Org table and jumps to the previous cell.
        TablePrevCell,
        /// Inserts a new aligned row below the current Org table row.
        TableNewRow,
        /// Follows the [[wiki-link]], [[id:...]], or [[file:...]] under cursor (creating missing notes).
        FollowLink,
        /// Renames the active note and updates incoming wiki/file links across the vault.
        RenameNote,
        /// Opens or creates today's Org daily note with open-task carry-over.
        OpenDailyNote,
        /// Opens the previous day's Org daily note.
        PrevDailyNote,
        /// Opens the next day's Org daily note.
        NextDailyNote,
        /// Opens the Org Quick Capture modal (TODO, Note, or Code Citation).
        QuickCapture,
        /// Executes the #+BEGIN_SRC Org-Babel block at cursor.
        RunBabelBlock,
        /// Executes all #+BEGIN_SRC Org-Babel blocks in the active Org document.
        RunAllBabelBlocks,
        /// Clears inline Org-Babel / Jupyter outputs in the active editor.
        ClearBabelOutputs,
        /// Tangles all :tangle source blocks in the active Org document to files.
        TangleFile,
        /// Transpiles the active Org note to Typst and opens live typst-sync preview.
        ExportTypstPreview,
        /// Transpiles and compiles the active Org note to PDF via Typst and opens it.
        ExportTypstPdf,
    ]
);

pub fn init(cx: &mut App) {
    OrgVaultStore::init_global(cx);

    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        let workspace_entity = cx.entity();
        let workspace_weak = workspace_entity.downgrade();
        let vault_store = OrgVaultStore::register_for_workspace(workspace, &workspace_entity, cx);

        let panel = cx.new(|cx| {
            OrgVaultPanel::new(workspace_weak.clone(), vault_store.clone(), window, cx)
        });
        workspace.add_panel(panel, window, cx);

        register_workspace_actions(workspace, workspace_weak.clone());
        observe_active_org_editor(workspace_entity, vault_store, window, cx);
    })
    .detach();
}

fn register_workspace_actions(workspace: &mut Workspace, ws: WeakEntity<Workspace>) {
    workspace.register_action(|workspace, _: &ToggleVaultPanel, window, cx| {
        workspace.toggle_panel_focus::<OrgVaultPanel>(window, cx);
    });
    workspace.register_action(|workspace, _: &OpenKnowledgeGraph, window, cx| {
        OrgGraphView::open(workspace, GraphMode::Global, window, cx);
    });
    workspace.register_action(|workspace, _: &OpenLocalGraph, window, cx| {
        OrgGraphView::open(workspace, GraphMode::Local, window, cx);
    });
    workspace.register_action(|workspace, _: &OpenPreview, window, cx| {
        OrgPreviewView::open(workspace, OrgPreviewMode::Pinned, false, window, cx);
    });
    workspace.register_action(|workspace, _: &OpenPreviewToTheSide, window, cx| {
        OrgPreviewView::open(workspace, OrgPreviewMode::Pinned, true, window, cx);
    });
    workspace.register_action(|workspace, _: &OpenFollowingPreview, window, cx| {
        OrgPreviewView::open(workspace, OrgPreviewMode::Follow, true, window, cx);
    });
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &CycleFold, window, cx| {
            editor_controller::handle_cycle_fold(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &CycleGlobalFold, window, cx| {
            editor_controller::handle_cycle_global_fold(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &FoldAllDrawers, window, cx| {
            editor_controller::handle_fold_all_drawers(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &CycleTodo, window, cx| {
            editor_controller::handle_cycle_todo(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &ToggleCheckbox, window, cx| {
            editor_controller::handle_toggle_checkbox(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &EditTags, window, cx| {
            OrgPromptModal::open(ws.clone(), InlinePromptKind::EditTags, window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &EnsureHeadingId, window, cx| {
            editor_controller::handle_ensure_heading_id(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &InsertActiveTimestamp, window, cx| {
            editor_controller::handle_insert_timestamp(ws.clone(), true, window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &InsertInactiveTimestamp, window, cx| {
            editor_controller::handle_insert_timestamp(ws.clone(), false, window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &ScheduleHeading, window, cx| {
            OrgPromptModal::open(ws.clone(), InlinePromptKind::Schedule, window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &SetDeadline, window, cx| {
            OrgPromptModal::open(ws.clone(), InlinePromptKind::Deadline, window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &ShiftTimestampUp, window, cx| {
            editor_controller::handle_shift_timestamp(ws.clone(), 1, window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &ShiftTimestampDown, window, cx| {
            editor_controller::handle_shift_timestamp(ws.clone(), -1, window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &TableFormat, window, cx| {
            editor_controller::handle_table_format(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &TableNextCell, window, cx| {
            editor_controller::handle_table_next_cell(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &TablePrevCell, window, cx| {
            editor_controller::handle_table_prev_cell(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &TableNewRow, window, cx| {
            editor_controller::handle_table_new_row(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &FollowLink, window, cx| {
            editor_controller::handle_follow_link(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &RenameNote, window, cx| {
            OrgPromptModal::open(ws.clone(), InlinePromptKind::RenameNote, window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &OpenDailyNote, window, cx| {
            daily::open_today_daily_note(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &PrevDailyNote, window, cx| {
            daily::open_adjacent_daily_note(ws.clone(), -1, window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &NextDailyNote, window, cx| {
            daily::open_adjacent_daily_note(ws.clone(), 1, window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &QuickCapture, window, cx| {
            QuickCaptureModal::open(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &RunBabelBlock, window, cx| {
            babel::run_babel_block_at_cursor(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &RunAllBabelBlocks, window, cx| {
            babel::run_all_babel_blocks(ws.clone(), window, cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &ClearBabelOutputs, _window, cx| {
            babel::clear_babel_outputs(ws.clone(), cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &TangleFile, _window, cx| {
            babel::tangle_active_document(ws.clone(), cx);
        });
    }
    {
        let ws = ws.clone();
        workspace.register_action(move |_, _: &ExportTypstPreview, window, cx| {
            export::open_typst_live_preview(ws.clone(), window, cx);
        });
    }
    {
        workspace.register_action(move |_, _: &ExportTypstPdf, window, cx| {
            export::export_org_to_pdf(ws.clone(), window, cx);
        });
    }
}

fn observe_active_org_editor(
    workspace_entity: Entity<Workspace>,
    vault_store: Entity<OrgVaultStore>,
    window: &mut Window,
    cx: &mut gpui::Context<Workspace>,
) {
    let editor_sub: Rc<RefCell<Option<Subscription>>> = Rc::new(RefCell::new(None));
    let workspace_id = workspace_entity.entity_id();

    cx.on_release(move |_, cx| {
        OrgVaultStore::unregister_workspace(workspace_id, cx);
    })
    .detach();

    cx.subscribe_in(
        &workspace_entity,
        window,
        move |workspace, _, event: &workspace::Event, window, cx| {
            if !matches!(event, workspace::Event::ActiveItemChanged) {
                return;
            }
            let active_editor = workspace
                .active_item(cx)
                .and_then(|item| item.act_as::<Editor>(cx));
            let Some(editor) = active_editor else {
                *editor_sub.borrow_mut() = None;
                return;
            };

            sync_editor_to_vault_and_folds(&editor, &vault_store, window, cx);

            let vault_store_for_editor = vault_store.clone();
            let sub = cx.subscribe_in(
                &editor,
                window,
                move |_, editor, event: &EditorEvent, window, cx| {
                    if matches!(
                        event,
                        EditorEvent::BufferEdited
                            | EditorEvent::Saved
                            | EditorEvent::SelectionsChanged { local: true }
                    ) {
                        sync_editor_to_vault_and_folds(editor, &vault_store_for_editor, window, cx);
                    }
                },
            );
            *editor_sub.borrow_mut() = Some(sub);
        },
    )
    .detach();
}

fn sync_editor_to_vault_and_folds(
    editor: &Entity<Editor>,
    vault_store: &Entity<OrgVaultStore>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(singleton) = editor.read(cx).buffer().read(cx).as_singleton() else {
        return;
    };
    let abs_path = singleton
        .read(cx)
        .file()
        .and_then(|f| f.as_local())
        .map(|local| local.abs_path(cx));
    let (cursor_line, _) = cursor_line_and_offset(editor, cx);

    if let Some(path) = &abs_path
        && NoteFormat::from_path(path) == Some(NoteFormat::Org)
    {
        let text = singleton.read(cx).text();
        let doc = parse_note(path, &text);
        with_folding_registry(cx, |registry, cx| {
            registry.sync_creases(editor, &doc, window, cx);
        });
    }

    vault_store.update(cx, |store, cx| {
        store.set_active_editor_context(abs_path, cursor_line, Some(singleton), cx);
    });
}

pub(crate) fn active_editor_and_text(
    workspace: &WeakEntity<Workspace>,
    cx: &App,
) -> Option<(Entity<Editor>, PathBuf, String)> {
    let ws = workspace.upgrade()?;
    let editor = ws
        .read(cx)
        .active_item(cx)
        .and_then(|item| item.act_as::<Editor>(cx))?;
    let singleton = editor.read(cx).buffer().read(cx).as_singleton()?;
    let path = singleton
        .read(cx)
        .file()
        .and_then(|f| f.as_local())
        .map(|local| local.abs_path(cx))
        .unwrap_or_else(|| PathBuf::from("untitled.org"));
    let text = singleton.read(cx).text();
    Some((editor, path, text))
}

pub(crate) fn apply_text_edits_to_editor(
    editor: &Entity<Editor>,
    mut edits: Vec<TextEdit>,
    cx: &mut App,
) {
    if edits.is_empty() {
        return;
    }
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.byte_range.start));
    let Some(singleton) = editor.read(cx).buffer().read(cx).as_singleton() else {
        return;
    };
    singleton.update(cx, |buffer, cx| {
        buffer.edit(
            edits
                .into_iter()
                .map(|edit| (edit.byte_range, edit.replacement)),
            None,
            cx,
        );
    });
}

/// Applies edits to `abs_path` through `Project::open_local_buffer` so open editor tabs
/// update live with full undo history and zero file-watcher clobbering.
pub(crate) fn apply_text_edits_to_path(
    workspace: &WeakEntity<Workspace>,
    abs_path: PathBuf,
    mut edits: Vec<TextEdit>,
    cx: &mut App,
) {
    if edits.is_empty() {
        return;
    }
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.byte_range.start));
    let Some(ws) = workspace.upgrade() else {
        return;
    };
    let project = ws.read(cx).project().clone();
    let buffer_task = project.update(cx, |project, cx| {
        project.open_local_buffer(abs_path.clone(), cx)
    });

    cx.spawn(async move |cx| {
        match buffer_task.await {
            Ok(buffer) => {
                let save_task = cx.update(|cx| {
                    buffer.update(cx, |buf, cx| {
                        buf.edit(
                            edits
                                .into_iter()
                                .map(|edit| (edit.byte_range, edit.replacement)),
                            None,
                            cx,
                        );
                    });
                    project.update(cx, |project, cx| project.save_buffer(buffer.clone(), cx))
                });
                save_task.await.log_err();
            }
            Err(_) => {
                // Fallback for files outside the open project.
                if let Ok(existing) = std::fs::read_to_string(&abs_path) {
                    let updated = org_core::editing::apply_edits(&existing, edits);
                    std::fs::write(&abs_path, updated).log_err();
                }
            }
        }
    })
    .detach();
}

pub(crate) fn open_note_location(
    workspace: WeakEntity<Workspace>,
    abs_path: PathBuf,
    line: Option<usize>,
    split_to_side: bool,
    window: &mut Window,
    cx: &mut App,
) {
    window
        .spawn(cx, async move |cx| {
            let opened = workspace
                .update_in(cx, |workspace, window, cx| {
                    let pane = if split_to_side {
                        let active = workspace.active_pane().clone();
                        Some(workspace.adjacent_pane_of(&active, window, cx).downgrade())
                    } else {
                        None
                    };
                    workspace.open_paths(
                        vec![abs_path],
                        OpenOptions {
                            visible: Some(OpenVisible::All),
                            ..Default::default()
                        },
                        pane,
                        window,
                        cx,
                    )
                })?
                .await;

            if let Some(target_line) = line
                && let Some(Some(Ok(item))) = opened.first()
                && let Some(editor) = item.downcast::<Editor>().map(|e| e.downgrade())
            {
                editor.update_in(cx, |editor, window, cx| {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    let row = (target_line as u32).min(snapshot.max_point().row);
                    let target = snapshot.clip_point(Point::new(row, 0), Bias::Left);
                    let anchor = snapshot.anchor_before(target);
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()).unfold(),
                        window,
                        cx,
                        |s| s.select_anchor_ranges([anchor..anchor]),
                    );
                    editor.focus_handle(cx).focus(window, cx);
                    cx.notify();
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

pub(crate) fn show_status_toast(
    workspace: &WeakEntity<Workspace>,
    message: impl Into<String>,
    cx: &mut App,
) {
    struct OrgStatusToast;
    let message = message.into();
    if let Some(ws) = workspace.upgrade() {
        ws.update(cx, |workspace, cx| {
            workspace.show_toast(
                Toast::new(NotificationId::unique::<OrgStatusToast>(), message).autohide(),
                cx,
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    async fn dispatch_graph_and_preview_actions_in_workspace(cx: &mut gpui::TestAppContext) {
        use workspace::{AppState, MultiWorkspace};

        let _state = cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let state = AppState::test(cx);
            editor::init(cx);
            init(cx);
            state
        });
        let project = project::Project::test(fs::FakeFs::new(cx.executor()), [], cx).await;
        let (root, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = root.read_with(cx, |root, _| root.workspace().clone());
        workspace.update_in(cx, |workspace, window, cx| {
            window.focus(&workspace.focus_handle(cx), cx);
        });
        cx.run_until_parked();

        cx.dispatch_action(OpenKnowledgeGraph);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.active_item_as::<OrgGraphView>(cx).is_some());
        });
        workspace.update(cx, |_, cx| {
            let store = OrgVaultStore::for_workspace(cx.entity_id(), cx).expect("registered vault");
            store.update(cx, |store, cx| {
                store.upsert_immediate("a.org".into(), "#+TITLE: A\n[[B]]", cx);
                store.upsert_immediate("b.org".into(), "#+TITLE: B", cx);
                store.set_active_editor_context(Some("a.org".into()), 0, None, cx);
            });
        });
        cx.run_until_parked();
        cx.dispatch_action(OpenLocalGraph);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert_eq!(workspace.items_of_type::<OrgGraphView>(cx).count(), 2);
        });
        cx.dispatch_action(ToggleVaultPanel);
        cx.run_until_parked();
        workspace.update_in(cx, |workspace, window, cx| {
            let panel = workspace.panel::<OrgVaultPanel>(cx).expect("registered panel");
            assert!(panel.focus_handle(cx).contains_focused(window, cx));
        });
        cx.dispatch_action(OpenPreviewToTheSide);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            assert!(workspace.item_of_type::<OrgPreviewView>(cx).is_some());
        });
    }

    #[test]
    fn daily_note_template_carries_over_open_todos() {
        let dir = tempfile::tempdir().unwrap();
        let day1 = chrono::NaiveDate::from_ymd_opt(2026, 12, 23).unwrap();
        let day2 = chrono::NaiveDate::from_ymd_opt(2026, 12, 24).unwrap();
        let day1_path = daily::daily_note_path(dir.path(), day1);
        std::fs::create_dir_all(day1_path.parent().unwrap()).unwrap();
        std::fs::write(
            &day1_path,
            "* Tasks\n** TODO [#A] Carry me :work:\n** DONE Already finished\n",
        )
        .unwrap();

        let template = daily::build_daily_note_template(dir.path(), day2);
        assert!(template.contains("** TODO [#A] Carry me :work:"));
        assert!(!template.contains("Already finished"));
        assert!(template.contains(":ID:"));
    }
}
