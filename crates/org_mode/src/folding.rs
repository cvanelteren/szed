use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use editor::display_map::{Crease, CreaseId, CreaseMetadata, FoldPlaceholder};
use editor::{Anchor, Editor, ToPoint as _};
use gpui::{App, Context, Entity, EntityId, SharedString, Window};
use org_core::{FoldKind, FoldRegion, OrgDocument};
use text::Point;
use ui::IconName;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeadingFoldStage {
    Folded,
    Children,
    Subtree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobalFoldStage {
    Overview,
    Contents,
    ShowAll,
}

#[derive(Default)]
pub struct OrgFoldingRegistry {
    editors: HashMap<EntityId, EditorFoldingState>,
}

struct EditorFoldingState {
    crease_ids: Vec<CreaseId>,
    heading_stages: HashMap<usize, HeadingFoldStage>,
    global_stage: GlobalFoldStage,
    initial_drawers_folded: bool,
}

impl Default for EditorFoldingState {
    fn default() -> Self {
        Self {
            crease_ids: Vec::new(),
            heading_stages: HashMap::new(),
            global_stage: GlobalFoldStage::ShowAll,
            initial_drawers_folded: false,
        }
    }
}

impl OrgFoldingRegistry {
    pub fn remove_editor(&mut self, editor_id: EntityId) {
        self.editors.remove(&editor_id);
    }

    /// Synchronizes Org heading, drawer, and block fold regions into `Editor` creases
    /// using Zed's public `insert_creases` / `remove_creases` APIs (zero edits to `crates/editor`).
    pub fn sync_creases(
        &mut self,
        editor: &Entity<Editor>,
        document: &OrgDocument,
        window: &mut Window,
        cx: &mut App,
    ) {
        let editor_id = editor.entity_id();
        let state = self.editors.entry(editor_id).or_default();
        let previous_ids = std::mem::take(&mut state.crease_ids);

        let mut drawer_ranges_to_fold: Vec<Range<Point>> = Vec::new();
        let should_autofold_drawers = !state.initial_drawers_folded;

        let new_ids = editor.update(cx, |editor, cx| {
            if !previous_ids.is_empty() {
                editor.remove_creases(previous_ids, cx);
            }
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let default_placeholder = editor.default_fold_placeholder(cx);
            let max_row = snapshot.max_point().row;

            let mut creases: Vec<Crease<Anchor>> = Vec::new();
            for region in &document.fold_regions {
                if region.end_line <= region.start_line {
                    continue;
                }
                let start_row = (region.start_line as u32).min(max_row);
                let end_row = (region.end_line as u32).min(max_row);
                if end_row <= start_row {
                    continue;
                }

                let start_col = snapshot.line_len(multi_buffer::MultiBufferRow(start_row));
                let end_col = snapshot.line_len(multi_buffer::MultiBufferRow(end_row));
                let start_point = Point::new(start_row, start_col);
                let end_point = Point::new(end_row, end_col);
                let anchor_range =
                    snapshot.anchor_before(start_point)..snapshot.anchor_after(end_point);

                let (icon, label): (IconName, SharedString) = match region.kind {
                    FoldKind::PropertyDrawer => (
                        IconName::FileGeneric,
                        region
                            .label
                            .clone()
                            .unwrap_or_else(|| "PROPERTIES".to_string())
                            .into(),
                    ),
                    FoldKind::Drawer => (
                        IconName::FileGeneric,
                        region
                            .label
                            .clone()
                            .unwrap_or_else(|| "DRAWER".to_string())
                            .into(),
                    ),
                    FoldKind::Block => (
                        IconName::Code,
                        region
                            .label
                            .clone()
                            .unwrap_or_else(|| "BLOCK".to_string())
                            .into(),
                    ),
                    FoldKind::Heading => (
                        IconName::ChevronRight,
                        region
                            .label
                            .clone()
                            .unwrap_or_else(|| "…".to_string())
                            .into(),
                    ),
                };

                let placeholder = if region.kind == FoldKind::PropertyDrawer {
                    FoldPlaceholder {
                        type_tag: default_placeholder.type_tag,
                        ..default_placeholder.clone()
                    }
                } else {
                    default_placeholder.clone()
                };

                let crease = Crease::simple(anchor_range, placeholder)
                    .with_metadata(CreaseMetadata { icon_path: icon.path().into(), label });
                creases.push(crease);

                if should_autofold_drawers && region.kind == FoldKind::PropertyDrawer {
                    drawer_ranges_to_fold.push(start_point..end_point);
                }
            }

            editor.insert_creases(creases, cx)
        });

        state.crease_ids = new_ids;

        if should_autofold_drawers && !drawer_ranges_to_fold.is_empty() {
            state.initial_drawers_folded = true;
            editor.update(cx, |editor, cx| {
                editor.fold_ranges(drawer_ranges_to_fold, false, window, cx);
            });
        } else if should_autofold_drawers {
            state.initial_drawers_folded = true;
        }
    }

    /// Implements authentic Org-mode `TAB` visibility cycling at the cursor line:
    /// - On a heading: `FOLDED` -> `CHILDREN` -> `SUBTREE`
    /// - On a drawer or `#+BEGIN_*` block: toggles folded/unfolded.
    pub fn cycle_fold_at_cursor(
        &mut self,
        editor: &Entity<Editor>,
        document: &OrgDocument,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let cursor_row = editor.read(cx).selections.newest_anchor().head();
        let cursor_line = {
            let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
            cursor_row.to_point(&snapshot).row as usize
        };

        // 1. Exact heading on cursor line -> 3-state Emacs cycle.
        if let Some(heading) = document.exact_heading_at_line(cursor_line) {
            if heading.subtree_end_line <= heading.line {
                return false;
            }
            let state = self.editors.entry(editor.entity_id()).or_default();
            let next_stage = match state
                .heading_stages
                .get(&heading.line)
                .copied()
                .unwrap_or(HeadingFoldStage::Subtree)
            {
                HeadingFoldStage::Subtree => HeadingFoldStage::Folded,
                HeadingFoldStage::Folded => {
                    let has_children = document.headings.iter().any(|child| {
                        child.line > heading.line
                            && child.line <= heading.subtree_end_line
                            && child.level > heading.level
                    });
                    if has_children {
                        HeadingFoldStage::Children
                    } else {
                        HeadingFoldStage::Subtree
                    }
                }
                HeadingFoldStage::Children => HeadingFoldStage::Subtree,
            };
            state.heading_stages.insert(heading.line, next_stage);

            editor.update(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                let full_range = line_end_to_line_end(&snapshot, heading.line, heading.subtree_end_line);
                match next_stage {
                    HeadingFoldStage::Folded => {
                        editor.unfold_ranges(std::slice::from_ref(&full_range), true, false, cx);
                        editor.fold_ranges(vec![full_range], false, window, cx);
                    }
                    HeadingFoldStage::Children => {
                        editor.unfold_ranges(&[full_range], true, false, cx);
                        let mut child_folds = Vec::new();
                        let immediate_child_level = document
                            .headings
                            .iter()
                            .filter(|child| {
                                child.line > heading.line
                                    && child.line <= heading.subtree_end_line
                            })
                            .map(|child| child.level)
                            .min()
                            .unwrap_or(heading.level + 1);

                        // Fold body text of each immediate child heading so only child headlines show.
                        for child in document.headings.iter().filter(|child| {
                            child.line > heading.line
                                && child.line <= heading.subtree_end_line
                                && child.level == immediate_child_level
                                && child.subtree_end_line > child.line
                        }) {
                            child_folds.push(line_end_to_line_end(
                                &snapshot,
                                child.line,
                                child.subtree_end_line,
                            ));
                        }
                        if !child_folds.is_empty() {
                            editor.fold_ranges(child_folds, false, window, cx);
                        }
                    }
                    HeadingFoldStage::Subtree => {
                        editor.unfold_ranges(&[full_range], true, false, cx);
                    }
                }
            });
            return true;
        }

        // 2. Drawer or block starting on cursor line -> toggle fold.
        if let Some(region) = document.fold_regions.iter().find(|r| {
            r.start_line == cursor_line && r.kind != FoldKind::Heading && r.end_line > r.start_line
        }) {
            let state = self.editors.entry(editor.entity_id()).or_default();
            let currently_folded = matches!(
                state.heading_stages.get(&region.start_line),
                Some(HeadingFoldStage::Folded)
            );
            let next_stage = if currently_folded {
                HeadingFoldStage::Subtree
            } else {
                HeadingFoldStage::Folded
            };
            state.heading_stages.insert(region.start_line, next_stage);

            editor.update(cx, |editor, cx| {
                let snapshot = editor.buffer().read(cx).snapshot(cx);
                let range = line_end_to_line_end(&snapshot, region.start_line, region.end_line);
                if currently_folded {
                    editor.unfold_ranges(&[range], true, false, cx);
                } else {
                    editor.fold_ranges(vec![range], false, window, cx);
                }
            });
            return true;
        }

        false
    }

    /// Implements global Org-mode `Shift-TAB` visibility cycling:
    /// `OVERVIEW` (top-level `*` headings only) -> `CONTENTS` (all headings) -> `SHOW ALL`.
    pub fn cycle_global_fold(
        &mut self,
        editor: &Entity<Editor>,
        document: &OrgDocument,
        window: &mut Window,
        cx: &mut App,
    ) -> &'static str {
        let state = self.editors.entry(editor.entity_id()).or_default();
        let next_stage = match state.global_stage {
            GlobalFoldStage::ShowAll => GlobalFoldStage::Overview,
            GlobalFoldStage::Overview => GlobalFoldStage::Contents,
            GlobalFoldStage::Contents => GlobalFoldStage::ShowAll,
        };
        state.global_stage = next_stage;

        editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let full_doc = Point::new(0, 0)..snapshot.max_point();
            editor.unfold_ranges(&[full_doc], true, false, cx);

            match next_stage {
                GlobalFoldStage::Overview => {
                    let min_level = document
                        .headings
                        .iter()
                        .map(|h| h.level)
                        .min()
                        .unwrap_or(1);
                    let ranges: Vec<Range<Point>> = document
                        .headings
                        .iter()
                        .filter(|h| h.level == min_level && h.subtree_end_line > h.line)
                        .map(|h| line_end_to_line_end(&snapshot, h.line, h.subtree_end_line))
                        .collect();
                    if !ranges.is_empty() {
                        editor.fold_ranges(ranges, false, window, cx);
                    }
                }
                GlobalFoldStage::Contents => {
                    // Fold each heading's non-heading body while keeping all heading lines visible.
                    let mut ranges = Vec::new();
                    for (idx, heading) in document.headings.iter().enumerate() {
                        let next_heading_line = document
                            .headings
                            .get(idx + 1)
                            .map(|next| next.line)
                            .unwrap_or(heading.subtree_end_line + 1);
                        let body_end = next_heading_line
                            .saturating_sub(1)
                            .min(heading.subtree_end_line);
                        if body_end > heading.line {
                            ranges.push(line_end_to_line_end(&snapshot, heading.line, body_end));
                        }
                    }
                    if !ranges.is_empty() {
                        editor.fold_ranges(ranges, false, window, cx);
                    }
                }
                GlobalFoldStage::ShowAll => {
                    // Keep property drawers tidily folded.
                    let drawer_ranges: Vec<Range<Point>> = document
                        .fold_regions
                        .iter()
                        .filter(|r| {
                            r.kind == FoldKind::PropertyDrawer && r.end_line > r.start_line
                        })
                        .map(|r| line_end_to_line_end(&snapshot, r.start_line, r.end_line))
                        .collect();
                    if !drawer_ranges.is_empty() {
                        editor.fold_ranges(drawer_ranges, false, window, cx);
                    }
                }
            }
        });

        match next_stage {
            GlobalFoldStage::Overview => "OVERVIEW",
            GlobalFoldStage::Contents => "CONTENTS",
            GlobalFoldStage::ShowAll => "SHOW ALL",
        }
    }

    pub fn fold_all_drawers(
        &mut self,
        editor: &Entity<Editor>,
        document: &OrgDocument,
        window: &mut Window,
        cx: &mut App,
    ) {
        let drawers: Vec<&FoldRegion> = document
            .fold_regions
            .iter()
            .filter(|r| {
                matches!(r.kind, FoldKind::PropertyDrawer | FoldKind::Drawer)
                    && r.end_line > r.start_line
            })
            .collect();
        if drawers.is_empty() {
            return;
        }
        editor.update(cx, |editor, cx| {
            let snapshot = editor.buffer().read(cx).snapshot(cx);
            let ranges = drawers
                .into_iter()
                .map(|r| line_end_to_line_end(&snapshot, r.start_line, r.end_line))
                .collect();
            editor.fold_ranges(ranges, false, window, cx);
        });
    }
}

fn line_end_to_line_end(
    snapshot: &multi_buffer::MultiBufferSnapshot,
    start_line: usize,
    end_line: usize,
) -> Range<Point> {
    let max_row = snapshot.max_point().row;
    let start_row = (start_line as u32).min(max_row);
    let end_row = (end_line as u32).min(max_row);
    let start_col = snapshot.line_len(multi_buffer::MultiBufferRow(start_row));
    let end_col = snapshot.line_len(multi_buffer::MultiBufferRow(end_row));
    Point::new(start_row, start_col)..Point::new(end_row, end_col)
}

pub fn with_folding_registry<R>(
    cx: &mut App,
    f: impl FnOnce(&mut OrgFoldingRegistry, &mut App) -> R,
) -> R {
    if !cx.has_global::<GlobalFoldingRegistry>() {
        cx.set_global(GlobalFoldingRegistry(Rc::new(RefCell::new(
            OrgFoldingRegistry::default(),
        ))));
    }
    let registry = Rc::clone(&cx.global::<GlobalFoldingRegistry>().0);
    let mut guard = registry.borrow_mut();
    f(&mut guard, cx)
}

struct GlobalFoldingRegistry(Rc<RefCell<OrgFoldingRegistry>>);
impl gpui::Global for GlobalFoldingRegistry {}

#[allow(dead_code)]
fn _assert_context_unused(_: &mut Context<Editor>) {}
