use std::path::PathBuf;

use editor::scroll::Autoscroll;
use editor::{Editor, EditorEvent, SelectionEffects};
use gpui::{
    Action, App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, Pixels, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled, Subscription, Task, WeakEntity, Window, div, px,
};
use project::{Event as ProjectEvent, Project};
use text::{Bias, Point};
use theme::ActiveTheme as _;
use ui::{
    Button, ButtonSize, ButtonStyle, Color, Icon, IconButton, IconName, IconSize, Label, LabelSize,
    TintColor, Tooltip, prelude::*,
};
use workspace::{
    OpenOptions, OpenVisible, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use crate::model::{ClaimEntry, CrossModelVerdict, HumanReview, HumanStatus, Severity, Verdict};
use crate::store::{LoadedLedger, discover_and_load_ledgers, save_review_decision};
use crate::validate::ClaimValidation;
use crate::{JumpToSelectedClaim, Refresh, SelectNextClaim, SelectPreviousClaim, ToggleFocus};

const EVIDENCE_REVIEW_PANEL_KEY: &str = "EvidenceReviewPanel";
const DEFAULT_PANEL_WIDTH: Pixels = px(520.);
const DEFAULT_PANEL_HEIGHT: Pixels = px(380.);
const MIN_PANEL_WIDTH: Pixels = px(320.);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimFilter {
    All,
    Incorrect,
    Partial,
    Paywalled,
    NeedsCheck,
    Verified,
    Unreviewed,
    QuoteMissing,
}

impl ClaimFilter {
    const ALL_FILTERS: [Self; 8] = [
        Self::All,
        Self::Incorrect,
        Self::Partial,
        Self::Paywalled,
        Self::NeedsCheck,
        Self::Verified,
        Self::Unreviewed,
        Self::QuoteMissing,
    ];

    fn id(self) -> &'static str {
        match self {
            Self::All => "evidence-filter-all",
            Self::Incorrect => "evidence-filter-incorrect",
            Self::Partial => "evidence-filter-partial",
            Self::Paywalled => "evidence-filter-paywalled",
            Self::NeedsCheck => "evidence-filter-needs-check",
            Self::Verified => "evidence-filter-verified",
            Self::Unreviewed => "evidence-filter-unreviewed",
            Self::QuoteMissing => "evidence-filter-quote-missing",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Incorrect => "INCORRECT",
            Self::Partial => "PARTIAL",
            Self::Paywalled => "PAYWALLED",
            Self::NeedsCheck => "NEEDS_CHECK",
            Self::Verified => "VERIFIED",
            Self::Unreviewed => "Unreviewed",
            Self::QuoteMissing => "Quote Missing",
        }
    }

    fn matches(
        self,
        claim: &ClaimEntry,
        review: &HumanReview,
        validation: Option<&ClaimValidation>,
    ) -> bool {
        match self {
            Self::All => true,
            Self::Incorrect => claim.audit.verdict == Verdict::Incorrect,
            Self::Partial => claim.audit.verdict == Verdict::Partial,
            Self::Paywalled => {
                claim.audit.verdict == Verdict::Paywalled || claim.citation.source_access.is_restricted()
            }
            Self::NeedsCheck => claim.audit.verdict == Verdict::NeedsCheck,
            Self::Verified => claim.audit.verdict == Verdict::Verified,
            Self::Unreviewed => !review.status.is_reviewed(),
            Self::QuoteMissing => validation.is_some_and(|result| result.quote_missing),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct LedgerSummary {
    total: usize,
    reviewed: usize,
    incorrect: usize,
    partial: usize,
    paywalled: usize,
    quote_missing: usize,
}

impl LedgerSummary {
    fn from_loaded(loaded: &LoadedLedger) -> Self {
        let mut summary = Self {
            total: loaded.ledger.claims.len(),
            ..Default::default()
        };
        for (index, claim) in loaded.ledger.claims.iter().enumerate() {
            let review = loaded.effective_review(claim);
            if review.status.is_reviewed() {
                summary.reviewed += 1;
            }
            match claim.audit.verdict {
                Verdict::Incorrect => summary.incorrect += 1,
                Verdict::Partial => summary.partial += 1,
                Verdict::Paywalled => summary.paywalled += 1,
                Verdict::Verified | Verdict::NeedsCheck => {}
            }
            if claim.audit.verdict != Verdict::Paywalled
                && claim.citation.source_access.is_restricted()
            {
                summary.paywalled += 1;
            }
            if loaded
                .validation
                .for_claim_index(index)
                .is_some_and(|validation| validation.quote_missing)
            {
                summary.quote_missing += 1;
            }
        }
        summary
    }
}

#[derive(Debug, Clone)]
struct StatusNotice {
    message: String,
    is_error: bool,
}

pub struct EvidenceReviewPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    focus_handle: FocusHandle,
    dock_position: DockPosition,
    is_zoomed: bool,

    ledgers: Vec<LoadedLedger>,
    load_errors: Vec<(PathBuf, String)>,
    active_ledger_index: usize,
    active_filter: ClaimFilter,
    selected_claim_id: Option<String>,
    loading: bool,

    note_editor: Entity<Editor>,
    syncing_note_editor: bool,
    note_dirty: bool,
    status_notice: Option<StatusNotice>,

    list_scroll_handle: ScrollHandle,
    detail_scroll_handle: ScrollHandle,
    _refresh_task: Option<Task<()>>,
    _save_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for EvidenceReviewPanel {}

impl Focusable for EvidenceReviewPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EvidenceReviewPanel {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();

        let note_editor = cx.new(|cx| {
            let mut editor = Editor::auto_height(2, 4, window, cx);
            editor.set_placeholder_text("Add reviewer note...", window, cx);
            editor.set_soft_wrap();
            editor.set_show_indent_guides(false, cx);
            editor.set_show_wrap_guides(false, cx);
            editor.disable_mouse_wheel_zoom();
            editor
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe(
            &note_editor,
            |this, _editor, event: &EditorEvent, cx| {
                if matches!(event, EditorEvent::BufferEdited) && !this.syncing_note_editor {
                    this.note_dirty = true;
                    cx.notify();
                }
            },
        ));

        subscriptions.push(cx.subscribe_in(
            &project,
            window,
            |this, _, event: &ProjectEvent, window, cx| {
                if matches!(
                    event,
                    ProjectEvent::WorktreeAdded(_) | ProjectEvent::WorktreeRemoved(_)
                ) {
                    this.refresh(window, cx);
                }
            },
        ));

        let mut panel = Self {
            workspace,
            project,
            focus_handle,
            dock_position: DockPosition::Right,
            is_zoomed: false,
            ledgers: Vec::new(),
            load_errors: Vec::new(),
            active_ledger_index: 0,
            active_filter: ClaimFilter::All,
            selected_claim_id: None,
            loading: false,
            note_editor,
            syncing_note_editor: false,
            note_dirty: false,
            status_notice: None,
            list_scroll_handle: ScrollHandle::new(),
            detail_scroll_handle: ScrollHandle::new(),
            _refresh_task: None,
            _save_task: None,
            _subscriptions: subscriptions,
        };
        panel.refresh(window, cx);
        panel
    }

    fn workspace_roots(&self, cx: &App) -> Vec<PathBuf> {
        self.project
            .read(cx)
            .visible_worktrees(cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .collect()
    }

    pub fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let roots = self.workspace_roots(cx);
        let previous_ledger_path = self
            .active_ledger()
            .map(|loaded| loaded.ledger_path.clone());
        let previous_claim_id = self.selected_claim_id.clone();

        self.loading = true;
        cx.notify();

        let background = cx.background_spawn(async move { discover_and_load_ledgers(&roots) });
        self._refresh_task = Some(cx.spawn_in(window, async move |this, cx| {
            let (ledgers, load_errors) = background.await;
            let update_result = this.update_in(cx, |this, window, cx| {
                this.loading = false;
                this.ledgers = ledgers;
                this.load_errors = load_errors;

                if let Some(prev_path) = previous_ledger_path
                    && let Some(found_index) = this
                        .ledgers
                        .iter()
                        .position(|loaded| loaded.ledger_path == prev_path)
                {
                    this.active_ledger_index = found_index;
                } else if this.active_ledger_index >= this.ledgers.len() {
                    this.active_ledger_index = 0;
                }

                this.selected_claim_id = previous_claim_id;
                this.ensure_valid_selection(window, cx);
                cx.notify();
            });
            if let Err(error) = update_result {
                log::debug!("evidence_review: panel dropped before refresh completed: {error:#}");
            }
        }));
    }

    fn active_ledger(&self) -> Option<&LoadedLedger> {
        self.ledgers.get(self.active_ledger_index)
    }

    fn filtered_claim_indices(&self) -> Vec<usize> {
        let Some(loaded) = self.active_ledger() else {
            return Vec::new();
        };
        loaded
            .ledger
            .claims
            .iter()
            .enumerate()
            .filter_map(|(index, claim)| {
                let review = loaded.effective_review(claim);
                let validation = loaded.validation.for_claim_index(index);
                self.active_filter
                    .matches(claim, &review, validation)
                    .then_some(index)
            })
            .collect()
    }

    fn filter_count(&self, filter: ClaimFilter) -> usize {
        let Some(loaded) = self.active_ledger() else {
            return 0;
        };
        loaded
            .ledger
            .claims
            .iter()
            .enumerate()
            .filter(|(index, claim)| {
                let review = loaded.effective_review(claim);
                let validation = loaded.validation.for_claim_index(*index);
                filter.matches(claim, &review, validation)
            })
            .count()
    }

    fn selected_claim_index(&self, filtered: &[usize]) -> Option<usize> {
        let loaded = self.active_ledger()?;
        if let Some(selected_id) = self.selected_claim_id.as_deref()
            && let Some(&claim_index) = filtered.iter().find(|&&index| {
                loaded
                    .ledger
                    .claims
                    .get(index)
                    .is_some_and(|claim| claim.claim_id == selected_id)
            })
        {
            return Some(claim_index);
        }
        filtered.first().copied()
    }

    fn ensure_valid_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let filtered = self.filtered_claim_indices();
        let next_claim_id = self.selected_claim_index(&filtered).and_then(|index| {
            self.active_ledger()
                .and_then(|loaded| loaded.ledger.claims.get(index))
                .map(|claim| claim.claim_id.clone())
        });
        let changed = self.selected_claim_id != next_claim_id;
        self.selected_claim_id = next_claim_id;
        if changed || !self.note_dirty {
            self.sync_note_editor_from_selection(window, cx);
        }
    }

    fn sync_note_editor_from_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let note_text = self
            .active_ledger()
            .and_then(|loaded| {
                let selected_id = self.selected_claim_id.as_deref()?;
                let claim = loaded
                    .ledger
                    .claims
                    .iter()
                    .find(|claim| claim.claim_id == selected_id)?;
                loaded.effective_review(claim).note
            })
            .unwrap_or_default();

        self.syncing_note_editor = true;
        self.note_editor.update(cx, |editor, cx| {
            editor.set_text(note_text, window, cx);
        });
        self.syncing_note_editor = false;
        self.note_dirty = false;
    }

    fn select_paper(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index < self.ledgers.len() && self.active_ledger_index != index {
            self.active_ledger_index = index;
            self.selected_claim_id = None;
            self.status_notice = None;
            self.ensure_valid_selection(window, cx);
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn load_ledgers_for_test(
        &mut self,
        ledgers: Vec<LoadedLedger>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.ledgers = ledgers;
        self.active_ledger_index = 0;
        self.selected_claim_id = None;
        self.ensure_valid_selection(window, cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn selected_claim_id(&self) -> Option<&str> {
        self.selected_claim_id.as_deref()
    }

    fn select_filter(&mut self, filter: ClaimFilter, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_filter != filter {
            self.active_filter = filter;
            self.ensure_valid_selection(window, cx);
            cx.notify();
        }
    }

    fn select_claim_by_id(
        &mut self,
        claim_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.selected_claim_id.as_deref() != Some(claim_id.as_str()) {
            self.selected_claim_id = Some(claim_id);
            self.sync_note_editor_from_selection(window, cx);
            cx.notify();
        }
    }

    fn move_selection(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        let filtered = self.filtered_claim_indices();
        if filtered.is_empty() {
            return;
        }
        let Some(loaded) = self.active_ledger() else {
            return;
        };
        let current_pos = self
            .selected_claim_index(&filtered)
            .and_then(|claim_index| filtered.iter().position(|&index| index == claim_index))
            .unwrap_or(0);
        let max_pos = filtered.len().saturating_sub(1);
        let next_pos = if delta >= 0 {
            current_pos.saturating_add(delta as usize).min(max_pos)
        } else {
            current_pos.saturating_sub(delta.unsigned_abs())
        };
        if let Some(&next_claim_index) = filtered.get(next_pos)
            && let Some(claim) = loaded.ledger.claims.get(next_claim_index)
        {
            let next_id = claim.claim_id.clone();
            self.select_claim_by_id(next_id, window, cx);
        }
    }

    fn select_next_claim(
        &mut self,
        _: &SelectNextClaim,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_selection(1, window, cx);
    }

    fn select_previous_claim(
        &mut self,
        _: &SelectPreviousClaim,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_selection(-1, window, cx);
    }

    fn jump_to_selected_claim(
        &mut self,
        _: &JumpToSelectedClaim,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filtered = self.filtered_claim_indices();
        let Some(claim_index) = self.selected_claim_index(&filtered) else {
            return;
        };
        let Some(loaded) = self.active_ledger() else {
            return;
        };
        let Some(claim) = loaded.ledger.claims.get(claim_index) else {
            return;
        };
        let abs_path = loaded.resolve_manuscript_path(&claim.manuscript.file);
        let line_one_indexed = claim.manuscript.line;
        self.open_manuscript_line(abs_path, line_one_indexed, window, cx);
    }

    fn refresh_action(&mut self, _: &Refresh, window: &mut Window, cx: &mut Context<Self>) {
        self.refresh(window, cx);
    }

    fn open_manuscript_line(
        &mut self,
        abs_path: PathBuf,
        line_one_indexed: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !abs_path.exists() {
            self.status_notice = Some(StatusNotice {
                message: format!("Manuscript file not found: {}", abs_path.display()),
                is_error: true,
            });
            cx.notify();
            return;
        }

        let workspace = self.workspace.clone();
        // Manuscript line numbers in the schema are 1-indexed; GPUI editor rows are 0-indexed.
        let target_row = line_one_indexed.saturating_sub(1);

        cx.spawn_in(window, async move |this, cx| {
            let open_result = async {
                let opened = workspace
                    .update_in(cx, |workspace, window, cx| {
                        workspace.open_paths(
                            vec![abs_path.clone()],
                            OpenOptions {
                                visible: Some(OpenVisible::All),
                                ..Default::default()
                            },
                            None,
                            window,
                            cx,
                        )
                    })?
                    .await;

                if let Some(Some(Ok(item))) = opened.first()
                    && let Some(editor) = item.downcast::<Editor>().map(|entity| entity.downgrade())
                {
                    editor.update_in(cx, |editor, window, cx| {
                        let snapshot = editor.buffer().read(cx).snapshot(cx);
                        let row = (target_row as u32).min(snapshot.max_point().row);
                        let target = snapshot.clip_point(Point::new(row, 0), Bias::Left);
                        let anchor = snapshot.anchor_before(target);
                        editor.change_selections(
                            SelectionEffects::scroll(Autoscroll::center()).unfold(),
                            window,
                            cx,
                            |selections| selections.select_anchor_ranges([anchor..anchor]),
                        );
                        editor.focus_handle(cx).focus(window, cx);
                        cx.notify();
                    })?;
                }
                anyhow::Ok(())
            }
            .await;

            if let Err(error) = open_result {
                let notify_result = this.update(cx, |panel, cx| {
                    panel.status_notice = Some(StatusNotice {
                        message: format!("Failed to open {}: {error:#}", abs_path.display()),
                        is_error: true,
                    });
                    cx.notify();
                });
                if let Err(inner) = notify_result {
                    log::debug!("evidence_review: failed to report open error: {inner:#}");
                }
            }
        })
        .detach();
    }

    fn persist_review(
        &mut self,
        status: HumanStatus,
        clear_note: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let filtered = self.filtered_claim_indices();
        let Some(claim_index) = self.selected_claim_index(&filtered) else {
            return;
        };
        let Some(loaded) = self.active_ledger() else {
            return;
        };
        let Some(claim) = loaded.ledger.claims.get(claim_index) else {
            return;
        };

        let ledger_path = loaded.ledger_path.clone();
        let paper_id = loaded.ledger.paper_id.clone();
        let claim_id = claim.claim_id.clone();
        let ledger_index = self.active_ledger_index;
        let note = if clear_note {
            String::new()
        } else {
            self.note_editor.read(cx).text(cx)
        };

        if clear_note {
            self.syncing_note_editor = true;
            self.note_editor.update(cx, |editor, cx| {
                editor.set_text("", window, cx);
            });
            self.syncing_note_editor = false;
            self.note_dirty = false;
        }

        let save_task = cx.background_spawn(async move {
            save_review_decision(&ledger_path, &paper_id, &claim_id, status, Some(&note))
                .map(|(review, sidecar)| (claim_id, review, sidecar))
        });

        self._save_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = save_task.await;
            let update_result = this.update_in(cx, |this, window, cx| match result {
                Ok((_saved_claim_id, saved_review, updated_sidecar)) => {
                    if let Some(loaded) = this.ledgers.get_mut(ledger_index) {
                        loaded.sidecar = updated_sidecar;
                    }
                    this.note_dirty = false;
                    this.status_notice = Some(StatusNotice {
                        message: format!(
                            "Saved '{}' to claim_evidence.reviews.json",
                            saved_review.status.label()
                        ),
                        is_error: false,
                    });
                    this.ensure_valid_selection(window, cx);
                    cx.notify();
                }
                Err(error) => {
                    this.status_notice = Some(StatusNotice {
                        message: format!("Failed to save review: {error:#}"),
                        is_error: true,
                    });
                    cx.notify();
                }
            });
            if let Err(error) = update_result {
                log::debug!("evidence_review: panel dropped before save finished: {error:#}");
            }
        }));
    }

    fn save_note_keeping_status(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let filtered = self.filtered_claim_indices();
        let current_status = self
            .selected_claim_index(&filtered)
            .and_then(|index| {
                let loaded = self.active_ledger()?;
                let claim = loaded.ledger.claims.get(index)?;
                Some(loaded.effective_review(claim).status)
            })
            .unwrap_or(HumanStatus::Pending);
        self.persist_review(current_status, false, window, cx);
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors();
        let status = cx.theme().status();
        let active_ledger = self.active_ledger();
        let summary = active_ledger
            .map(LedgerSummary::from_loaded)
            .unwrap_or_default();

        v_flex()
            .gap_1p5()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(theme.border_variant)
            .child(
                h_flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .min_w_0()
                            .child(Icon::new(IconName::CheckDouble).size(IconSize::Small))
                            .child(Label::new("Evidence Review").size(LabelSize::Small))
                            .when(self.loading, |row| {
                                row.child(
                                    Label::new("scanning...")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                            }),
                    )
                    .child(
                        IconButton::new("evidence-refresh-btn", IconName::RotateCcw)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Refresh Evidence Ledgers"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.refresh(window, cx);
                            })),
                    ),
            )
            .when(self.ledgers.len() > 1, |header| {
                header.child(
                    h_flex().gap_1().flex_wrap().children(
                        self.ledgers.iter().enumerate().map(|(index, loaded)| {
                            let is_active = index == self.active_ledger_index;
                            let title = format!(
                                "{} ({})",
                                loaded.display_label(),
                                loaded.ledger.claims.len()
                            );
                            Button::new(("evidence-paper", index), title)
                                .size(ButtonSize::Compact)
                                .style(if is_active {
                                    ButtonStyle::Tinted(TintColor::Accent)
                                } else {
                                    ButtonStyle::Subtle
                                })
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.select_paper(index, window, cx);
                                }))
                        }),
                    ),
                )
            })
            .when_some(active_ledger, |header, loaded| {
                header
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_ui_xs(cx)
                            .text_color(theme.text_muted)
                            .child(SharedString::from(format!(
                                "{} [{}]",
                                loaded.ledger.paper_title, loaded.ledger.paper_id
                            ))),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .flex_wrap()
                            .child(render_pill(
                                format!("INCORRECT: {}", summary.incorrect),
                                if summary.incorrect > 0 {
                                    status.error_background
                                } else {
                                    theme.element_background
                                },
                                if summary.incorrect > 0 {
                                    status.error_border
                                } else {
                                    theme.border_variant
                                },
                                if summary.incorrect > 0 {
                                    Color::Error
                                } else {
                                    Color::Muted
                                },
                            ))
                            .child(render_pill(
                                format!("PARTIAL: {}", summary.partial),
                                if summary.partial > 0 {
                                    status.warning_background
                                } else {
                                    theme.element_background
                                },
                                if summary.partial > 0 {
                                    status.warning_border
                                } else {
                                    theme.border_variant
                                },
                                if summary.partial > 0 {
                                    Color::Warning
                                } else {
                                    Color::Muted
                                },
                            ))
                            .child(render_pill(
                                format!("PAYWALLED: {}", summary.paywalled),
                                if summary.paywalled > 0 {
                                    status.warning_background
                                } else {
                                    theme.element_background
                                },
                                if summary.paywalled > 0 {
                                    status.warning_border
                                } else {
                                    theme.border_variant
                                },
                                if summary.paywalled > 0 {
                                    Color::Warning
                                } else {
                                    Color::Muted
                                },
                            ))
                            .child(render_pill(
                                format!("Quote Missing: {}", summary.quote_missing),
                                if summary.quote_missing > 0 {
                                    status.error_background
                                } else {
                                    theme.element_background
                                },
                                if summary.quote_missing > 0 {
                                    status.error_border
                                } else {
                                    theme.border_variant
                                },
                                if summary.quote_missing > 0 {
                                    Color::Error
                                } else {
                                    Color::Muted
                                },
                            ))
                            .child(render_pill(
                                format!("Reviewed: {} / {}", summary.reviewed, summary.total),
                                if summary.total > 0 && summary.reviewed == summary.total {
                                    status.success_background
                                } else {
                                    theme.element_background
                                },
                                if summary.total > 0 && summary.reviewed == summary.total {
                                    status.success_border
                                } else {
                                    theme.border_variant
                                },
                                if summary.total > 0 && summary.reviewed == summary.total {
                                    Color::Success
                                } else {
                                    Color::Default
                                },
                            )),
                    )
                    .child(
                        h_flex().gap_1().flex_wrap().children(
                            ClaimFilter::ALL_FILTERS.iter().copied().map(|filter| {
                                let count = self.filter_count(filter);
                                let active = self.active_filter == filter;
                                Button::new(filter.id(), format!("{} ({count})", filter.label()))
                                    .size(ButtonSize::Compact)
                                    .style(if active {
                                        ButtonStyle::Tinted(TintColor::Accent)
                                    } else {
                                        ButtonStyle::Subtle
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.select_filter(filter, window, cx);
                                    }))
                            }),
                        ),
                    )
            })
    }

    fn render_claim_list(
        &self,
        loaded: &LoadedLedger,
        filtered: &[usize],
        selected_index: Option<usize>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().colors();
        let status_colors = cx.theme().status();

        v_flex()
            .p_2()
            .gap_1()
            .when(filtered.is_empty(), |container| {
                container.child(
                    div().p_2().child(
                        Label::new("No claims match the active filter.")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .children(filtered.iter().copied().enumerate().filter_map(|(row_idx, claim_index)| {
                let claim = loaded.ledger.claims.get(claim_index)?;
                let review = loaded.effective_review(claim);
                let validation = loaded.validation.for_claim_index(claim_index);
                let has_validation_warning =
                    validation.is_some_and(|item| !item.is_valid() || item.quote_missing);
                let is_selected = selected_index == Some(claim_index);
                let claim_id = claim.claim_id.clone();

                let (verdict_bg, verdict_border, verdict_color) =
                    verdict_badge_colors(claim.audit.verdict, status_colors, theme);
                let (review_bg, review_border, review_color) =
                    human_status_badge_colors(review.status, status_colors, theme);

                Some(v_flex()
                    .id(("evidence-claim-row", row_idx))
                    .px_2()
                    .py_1p5()
                    .gap_1()
                    .rounded_md()
                    .border_1()
                    .border_color(if is_selected {
                        theme.border_focused
                    } else {
                        theme.border_variant
                    })
                    .bg(if is_selected {
                        theme.element_selected
                    } else {
                        theme.element_background
                    })
                    .hover(|style| style.bg(theme.element_hover))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.select_claim_by_id(claim_id.clone(), window, cx);
                    }))
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_1p5()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .min_w_0()
                                    .child(render_pill(
                                        claim.audit.verdict.as_str(),
                                        verdict_bg,
                                        verdict_border,
                                        verdict_color,
                                    ))
                                    .child(
                                        Label::new(claim.manuscript.line_label())
                                            .size(LabelSize::XSmall)
                                            .color(Color::Default),
                                    )
                                    .child(
                                        Label::new(format!("@{}", claim.citation.bib_key))
                                            .size(LabelSize::XSmall)
                                            .color(Color::Accent),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .when(has_validation_warning, |row| {
                                        row.child(
                                            Icon::new(IconName::Warning)
                                                .size(IconSize::XSmall)
                                                .color(Color::Warning),
                                        )
                                    })
                                    .child(render_pill(
                                        review.status.label(),
                                        review_bg,
                                        review_border,
                                        review_color,
                                    )),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_ui_xs(cx)
                            .text_color(theme.text_muted)
                            .child(SharedString::from(truncate_preview(
                                &claim.manuscript.quote,
                                120,
                            ))),
                    ))
            }))
    }

    fn render_claim_detail(
        &self,
        loaded: &LoadedLedger,
        claim_index: usize,
        claim: &ClaimEntry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme().colors();
        let status_colors = cx.theme().status();
        let review = loaded.effective_review(claim);
        let validation = loaded.validation.for_claim_index(claim_index);

        let manuscript_path = loaded.resolve_manuscript_path(&claim.manuscript.file);
        let manuscript_line = claim.manuscript.line;
        let source_url = claim.citation.primary_source_url();
        let citation_metadata = claim.citation.display_metadata();
        let quote_trimmed = claim.evidence.verbatim_quote.trim();
        let locator_trimmed = claim.evidence.locator.trim();

        let (verdict_bg, verdict_border, verdict_color) =
            verdict_badge_colors(claim.audit.verdict, status_colors, theme);
        let (access_bg, access_border, access_color) =
            source_access_badge_colors(claim.citation.source_access, status_colors);
        let (severity_bg, severity_border, severity_color) =
            severity_badge_colors(claim.audit.severity, status_colors, theme);

        let mut warning_messages: Vec<String> = validation
            .map(|item| {
                item.issues
                    .iter()
                    .map(|issue| format!("[{}] {}", issue.rule.code(), issue.message))
                    .collect()
            })
            .unwrap_or_default();
        if validation.is_some_and(|item| item.quote_missing)
            && !warning_messages
                .iter()
                .any(|message| message.contains("missing_verbatim_quote"))
        {
            warning_messages.push(
                "Missing primary-source verbatim quote for this claim.".to_string(),
            );
        }

        v_flex()
            .p_3()
            .gap_3()
            // Section 1: Manuscript Claim
            .child(
                v_flex()
                    .gap_1p5()
                    .p_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border_variant)
                    .bg(theme.element_background)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .flex_wrap()
                                    .child(
                                        Label::new("Manuscript Claim")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(render_pill(
                                        claim.manuscript.line_label(),
                                        theme.editor_background,
                                        theme.border_variant,
                                        Color::Default,
                                    ))
                                    .child(render_pill(
                                        format!("@{}", claim.citation.bib_key),
                                        status_colors.info_background,
                                        status_colors.info_border,
                                        Color::Accent,
                                    ))
                                    .when_some(
                                        claim
                                            .manuscript
                                            .section
                                            .as_deref()
                                            .filter(|section| !section.trim().is_empty()),
                                        |row, section| {
                                            row.child(
                                                Label::new(format!("Section: {section}"))
                                                    .size(LabelSize::XSmall)
                                                    .color(Color::Muted),
                                            )
                                        },
                                    ),
                            )
                            .child(
                                Button::new("evidence-jump-to-line", "Jump to line")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Tinted(TintColor::Accent))
                                    .start_icon(
                                        Icon::new(IconName::ArrowUpRight).size(IconSize::XSmall),
                                    )
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_manuscript_line(
                                            manuscript_path.clone(),
                                            manuscript_line,
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .p_2()
                            .rounded_sm()
                            .border_1()
                            .border_color(theme.border_variant)
                            .bg(theme.editor_background)
                            .text_ui_sm(cx)
                            .text_color(theme.text)
                            .child(SharedString::from(claim.manuscript.quote.clone())),
                    )
                    .when_some(citation_metadata, |section, metadata| {
                        section.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_ui_xs(cx)
                                .text_color(theme.text_muted)
                                .child(SharedString::from(metadata)),
                        )
                    }),
            )
            // Section 2: Primary-Source Evidence
            .child(
                v_flex()
                    .gap_1p5()
                    .p_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(if !warning_messages.is_empty() {
                        status_colors.warning_border
                    } else {
                        theme.border_variant
                    })
                    .bg(theme.element_background)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .gap_1()
                                    .items_center()
                                    .flex_wrap()
                                    .child(
                                        Label::new("Primary-Source Evidence")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(render_pill(
                                        claim.citation.source_access.label(),
                                        access_bg,
                                        access_border,
                                        access_color,
                                    ))
                                    .when(!locator_trimmed.is_empty(), |row| {
                                        row.child(render_pill(
                                            locator_trimmed.to_string(),
                                            theme.editor_background,
                                            theme.border_variant,
                                            Color::Default,
                                        ))
                                    })
                                    .when_some(
                                        claim
                                            .evidence
                                            .table_or_fig
                                            .as_deref()
                                            .filter(|text| !text.trim().is_empty()),
                                        |row, table_or_fig| {
                                            row.child(render_pill(
                                                table_or_fig.to_string(),
                                                theme.editor_background,
                                                theme.border_variant,
                                                Color::Muted,
                                            ))
                                        },
                                    ),
                            )
                            .when_some(source_url, |row, url| {
                                row.child(
                                    Button::new("evidence-open-source", "Open DOI/Source")
                                        .size(ButtonSize::Compact)
                                        .style(ButtonStyle::Outlined)
                                        .start_icon(
                                            Icon::new(IconName::Link).size(IconSize::XSmall),
                                        )
                                        .on_click(move |_, _, cx| {
                                            cx.open_url(&url);
                                        }),
                                )
                            }),
                    )
                    .when(!warning_messages.is_empty(), |section| {
                        section.child(
                            v_flex()
                                .gap_1()
                                .p_2()
                                .rounded_sm()
                                .border_1()
                                .border_color(status_colors.error_border)
                                .bg(status_colors.error_background)
                                .children(warning_messages.into_iter().map(|warning| {
                                    h_flex()
                                        .gap_1()
                                        .items_start()
                                        .child(
                                            Icon::new(IconName::Warning)
                                                .size(IconSize::XSmall)
                                                .color(Color::Error),
                                        )
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w_0()
                                                .text_ui_xs(cx)
                                                .text_color(theme.text)
                                                .child(SharedString::from(warning)),
                                        )
                                })),
                        )
                    })
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .p_2p5()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.editor_background)
                            .text_ui_sm(cx)
                            .text_color(if quote_trimmed.is_empty() {
                                theme.text_muted
                            } else {
                                theme.text
                            })
                            .child(SharedString::from(if quote_trimmed.is_empty() {
                                "No verbatim primary-source quote provided.".to_string()
                            } else {
                                format!("\"{quote_trimmed}\"")
                            })),
                    )
                    .when_some(
                        claim
                            .evidence
                            .notes
                            .as_deref()
                            .filter(|notes| !notes.trim().is_empty()),
                        |section, notes| {
                            section.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .text_ui_xs(cx)
                                    .text_color(theme.text_muted)
                                    .child(SharedString::from(format!("Evidence note: {notes}"))),
                            )
                        },
                    ),
            )
            // Section 3: Audit & Cross-Model Info
            .child(
                v_flex()
                    .gap_1p5()
                    .p_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border_variant)
                    .bg(theme.element_background)
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .flex_wrap()
                            .child(
                                Label::new("Audit Assessment")
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            )
                            .child(render_pill(
                                claim.audit.verdict.as_str(),
                                verdict_bg,
                                verdict_border,
                                verdict_color,
                            ))
                            .child(render_pill(
                                format!("severity: {}", claim.audit.severity.as_str()),
                                severity_bg,
                                severity_border,
                                severity_color,
                            ))
                            .child(
                                Label::new(format!("Auditor: {}", loaded.ledger.auditor_model))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_ui_sm(cx)
                            .text_color(theme.text)
                            .child(SharedString::from(claim.audit.rationale.clone())),
                    )
                    .when_some(
                        claim
                            .audit
                            .proposed_fix
                            .as_deref()
                            .filter(|fix| !fix.trim().is_empty()),
                        |section, fix| {
                            section.child(
                                v_flex()
                                    .gap_0p5()
                                    .p_2()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(theme.border_variant)
                                    .bg(theme.editor_background)
                                    .child(
                                        Label::new("Proposed Fix")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Accent),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .text_ui_xs(cx)
                                            .text_color(theme.text)
                                            .child(SharedString::from(fix.to_string())),
                                    ),
                            )
                        },
                    )
                    .when_some(
                        claim
                            .audit
                            .manuscript_diff
                            .as_deref()
                            .filter(|diff| !diff.trim().is_empty()),
                        |section, diff| {
                            section.child(
                                v_flex()
                                    .gap_0p5()
                                    .p_2()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(theme.border_variant)
                                    .bg(theme.editor_background)
                                    .child(
                                        Label::new("Diff Preview")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .text_ui_xs(cx)
                                            .text_color(theme.text)
                                            .child(SharedString::from(diff.to_string())),
                                    ),
                            )
                        },
                    )
                    .when(claim.cross_model_check.has_content(), |section| {
                        let verifier_name = claim
                            .cross_model_check
                            .model
                            .as_deref()
                            .or(loaded.ledger.verifier_model.as_deref())
                            .unwrap_or("cross-model verifier");
                        section.child(
                            v_flex()
                                .gap_1()
                                .p_2()
                                .rounded_sm()
                                .border_1()
                                .border_color(theme.border_variant)
                                .bg(theme.editor_background)
                                .child(
                                    h_flex()
                                        .gap_1p5()
                                        .items_center()
                                        .flex_wrap()
                                        .child(
                                            Label::new(format!("Cross-Model Check: {verifier_name}"))
                                                .size(LabelSize::XSmall)
                                                .color(Color::Muted),
                                        )
                                        .when_some(
                                            claim.cross_model_check.verdict,
                                            |row, verifier_verdict| {
                                                let (bg, border, color) =
                                                    cross_model_badge_colors(
                                                        verifier_verdict,
                                                        status_colors,
                                                        theme,
                                                    );
                                                row.child(render_pill(
                                                    verifier_verdict.as_str(),
                                                    bg,
                                                    border,
                                                    color,
                                                ))
                                            },
                                        ),
                                )
                                .when_some(
                                    claim
                                        .cross_model_check
                                        .notes
                                        .as_deref()
                                        .filter(|notes| !notes.trim().is_empty()),
                                    |box_el, notes| {
                                        box_el.child(
                                            div()
                                                .w_full()
                                                .min_w_0()
                                                .text_ui_xs(cx)
                                                .text_color(theme.text)
                                                .child(SharedString::from(notes.to_string())),
                                        )
                                    },
                                ),
                        )
                    }),
            )
            // Section 4: Human Review Controls
            .child(
                v_flex()
                    .gap_2()
                    .p_2p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border_variant)
                    .bg(theme.element_background)
                    .child(
                        h_flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                h_flex()
                                    .gap_1p5()
                                    .items_center()
                                    .child(
                                        Label::new("Human Review")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child({
                                        let (bg, border, color) = human_status_badge_colors(
                                            review.status,
                                            status_colors,
                                            theme,
                                        );
                                        render_pill(review.status.label(), bg, border, color)
                                    }),
                            )
                            .when_some(review.reviewed_at.clone(), |row, reviewed_at| {
                                row.child(
                                    Label::new(format!("Updated: {reviewed_at}"))
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_1p5()
                            .flex_wrap()
                            .child(
                                Button::new("evidence-approve-btn", "Approve")
                                    .size(ButtonSize::Compact)
                                    .style(if review.status == HumanStatus::Approved {
                                        ButtonStyle::Tinted(TintColor::Success)
                                    } else {
                                        ButtonStyle::Outlined
                                    })
                                    .start_icon(Icon::new(IconName::Check).size(IconSize::XSmall))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.persist_review(
                                            HumanStatus::Approved,
                                            false,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("evidence-reject-btn", "Reject")
                                    .size(ButtonSize::Compact)
                                    .style(if review.status == HumanStatus::Rejected {
                                        ButtonStyle::Tinted(TintColor::Error)
                                    } else {
                                        ButtonStyle::Outlined
                                    })
                                    .start_icon(Icon::new(IconName::Close).size(IconSize::XSmall))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.persist_review(
                                            HumanStatus::Rejected,
                                            false,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("evidence-followup-btn", "Needs Follow-up")
                                    .size(ButtonSize::Compact)
                                    .style(if review.status == HumanStatus::NeedsFollowup {
                                        ButtonStyle::Tinted(TintColor::Warning)
                                    } else {
                                        ButtonStyle::Outlined
                                    })
                                    .start_icon(
                                        Icon::new(IconName::Warning).size(IconSize::XSmall),
                                    )
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.persist_review(
                                            HumanStatus::NeedsFollowup,
                                            false,
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("evidence-reset-btn", "Reset")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Subtle)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.persist_review(
                                            HumanStatus::Pending,
                                            true,
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .w_full()
                                    .px_2()
                                    .py_1()
                                    .rounded_sm()
                                    .border_1()
                                    .border_color(theme.border)
                                    .bg(theme.editor_background)
                                    .child(self.note_editor.clone()),
                            )
                            .child(
                                h_flex()
                                    .justify_between()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Label::new("Keyboard: j/k or Up/Down navigate, Enter jumps to line")
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .child(
                                        Button::new("evidence-save-note-btn", "Save Note")
                                            .size(ButtonSize::Compact)
                                            .style(if self.note_dirty {
                                                ButtonStyle::Tinted(TintColor::Accent)
                                            } else {
                                                ButtonStyle::Outlined
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.save_note_keeping_status(window, cx);
                                            })),
                                    ),
                            ),
                    )
                    .when_some(self.status_notice.clone(), |section, notice| {
                        section.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_ui_xs(cx)
                                .text_color(if notice.is_error {
                                    status_colors.error
                                } else {
                                    theme.text_muted
                                })
                                .child(SharedString::from(notice.message)),
                        )
                    }),
            )
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors();
        let status_colors = cx.theme().status();

        v_flex()
            .p_4()
            .gap_2()
            .child(Label::new("No claim_evidence.json ledgers found in this workspace.").size(LabelSize::Small))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .text_ui_xs(cx)
                    .text_color(theme.text_muted)
                    .child(SharedString::from(
                        "Place a v1.0 claim_evidence.json file inside a workspace directory (up to 3 levels deep) and click Refresh.",
                    )),
            )
            .when(!self.load_errors.is_empty(), |container| {
                container.child(
                    v_flex()
                        .gap_1()
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(status_colors.error_border)
                        .bg(status_colors.error_background)
                        .child(
                            Label::new("Ledger load errors:")
                                .size(LabelSize::XSmall)
                                .color(Color::Error),
                        )
                        .children(self.load_errors.iter().map(|(path, message)| {
                            div()
                                .w_full()
                                .min_w_0()
                                .text_ui_xs(cx)
                                .text_color(theme.text)
                                .child(SharedString::from(format!(
                                    "{}: {message}",
                                    path.display()
                                )))
                        })),
                )
            })
    }
}

impl Render for EvidenceReviewPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panel_background = cx.theme().colors().panel_background;
        let border_variant = cx.theme().colors().border_variant;
        let filtered = self.filtered_claim_indices();
        let selected_index = self.selected_claim_index(&filtered);

        v_flex()
            .id("evidence-review-panel")
            .key_context("EvidenceReviewPanel")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::select_next_claim))
            .on_action(cx.listener(Self::select_previous_claim))
            .on_action(cx.listener(Self::jump_to_selected_claim))
            .on_action(cx.listener(Self::refresh_action))
            .size_full()
            .bg(panel_background)
            .child(self.render_header(cx))
            .child(match self.active_ledger() {
                None => div()
                    .id("evidence-empty-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(self.render_empty_state(cx))
                    .into_any_element(),
                Some(loaded) => v_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("evidence-claim-list-scroll")
                            .h(px(210.))
                            .border_b_1()
                            .border_color(border_variant)
                            .overflow_y_scroll()
                            .track_scroll(&self.list_scroll_handle)
                            .child(self.render_claim_list(loaded, &filtered, selected_index, cx)),
                    )
                    .child(
                        div()
                            .id("evidence-claim-detail-scroll")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .track_scroll(&self.detail_scroll_handle)
                            .child(
                                match selected_index
                                    .and_then(|index| {
                                        loaded.ledger.claims.get(index).map(|claim| (index, claim))
                                    }) {
                                    Some((index, claim)) => self
                                        .render_claim_detail(loaded, index, claim, cx)
                                        .into_any_element(),
                                    None => div()
                                        .p_4()
                                        .child(
                                            Label::new(
                                                "Select a claim to inspect primary-source evidence.",
                                            )
                                            .size(LabelSize::Small)
                                            .color(Color::Muted),
                                        )
                                        .into_any_element(),
                                },
                            ),
                    )
                    .into_any_element(),
            })
    }
}

impl Panel for EvidenceReviewPanel {
    fn persistent_name() -> &'static str {
        "EvidenceReviewPanel"
    }

    fn panel_key() -> &'static str {
        EVIDENCE_REVIEW_PANEL_KEY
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

    fn icon(&self, _window: &Window, _cx: &App) -> Option<IconName> {
        Some(IconName::CheckDouble)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Evidence Review")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        12
    }

    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        self.is_zoomed
    }

    fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.is_zoomed = zoomed;
        cx.notify();
    }
}

fn render_pill(
    text: impl Into<SharedString>,
    background: gpui::Hsla,
    border: gpui::Hsla,
    color: Color,
) -> impl IntoElement {
    div()
        .px_1p5()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .bg(background)
        .child(Label::new(text).size(LabelSize::XSmall).color(color))
}

fn verdict_badge_colors(
    verdict: Verdict,
    status: &theme::StatusColors,
    theme: &theme::ThemeColors,
) -> (gpui::Hsla, gpui::Hsla, Color) {
    match verdict {
        Verdict::Verified => (
            status.success_background,
            status.success_border,
            Color::Success,
        ),
        Verdict::Partial => (
            status.warning_background,
            status.warning_border,
            Color::Warning,
        ),
        Verdict::Incorrect => (status.error_background, status.error_border, Color::Error),
        Verdict::Paywalled => (
            status.conflict_background,
            status.conflict_border,
            Color::Warning,
        ),
        Verdict::NeedsCheck => (theme.element_background, theme.border_variant, Color::Info),
    }
}

fn cross_model_badge_colors(
    verdict: CrossModelVerdict,
    status: &theme::StatusColors,
    theme: &theme::ThemeColors,
) -> (gpui::Hsla, gpui::Hsla, Color) {
    match verdict {
        CrossModelVerdict::Verified | CrossModelVerdict::Agree => (
            status.success_background,
            status.success_border,
            Color::Success,
        ),
        CrossModelVerdict::Partial | CrossModelVerdict::Paywalled => (
            status.warning_background,
            status.warning_border,
            Color::Warning,
        ),
        CrossModelVerdict::Incorrect | CrossModelVerdict::Disagree => {
            (status.error_background, status.error_border, Color::Error)
        }
        CrossModelVerdict::NeedsCheck => {
            (theme.element_background, theme.border_variant, Color::Info)
        }
    }
}

fn source_access_badge_colors(
    access: crate::model::SourceAccess,
    status: &theme::StatusColors,
) -> (gpui::Hsla, gpui::Hsla, Color) {
    match access {
        crate::model::SourceAccess::FullText
        | crate::model::SourceAccess::AcceptedMs
        | crate::model::SourceAccess::Preprint
        | crate::model::SourceAccess::ComputedLocal => (
            status.info_background,
            status.info_border,
            Color::Info,
        ),
        crate::model::SourceAccess::AbstractOnly | crate::model::SourceAccess::Paywalled => (
            status.warning_background,
            status.warning_border,
            Color::Warning,
        ),
    }
}

fn severity_badge_colors(
    severity: Severity,
    status: &theme::StatusColors,
    theme: &theme::ThemeColors,
) -> (gpui::Hsla, gpui::Hsla, Color) {
    match severity {
        Severity::Critical | Severity::High => {
            (status.error_background, status.error_border, Color::Error)
        }
        Severity::Medium => (
            status.warning_background,
            status.warning_border,
            Color::Warning,
        ),
        Severity::Low | Severity::None => {
            (theme.element_background, theme.border_variant, Color::Muted)
        }
    }
}

fn human_status_badge_colors(
    review_status: HumanStatus,
    status: &theme::StatusColors,
    theme: &theme::ThemeColors,
) -> (gpui::Hsla, gpui::Hsla, Color) {
    match review_status {
        HumanStatus::Approved => (
            status.success_background,
            status.success_border,
            Color::Success,
        ),
        HumanStatus::Rejected => (status.error_background, status.error_border, Color::Error),
        HumanStatus::NeedsFollowup => (
            status.warning_background,
            status.warning_border,
            Color::Warning,
        ),
        HumanStatus::Pending => (theme.element_background, theme.border_variant, Color::Muted),
    }
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}...")
    } else {
        collected
    }
}
