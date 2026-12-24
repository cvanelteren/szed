use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use chrono::Local;
use gpui::{
    Action, App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, Pixels, Render, ScrollHandle, StatefulInteractiveElement as _,
    Styled, Subscription, WeakEntity, Window, div, px,
};
use org_core::{
    AgendaItem, AgendaQuery, AgendaScope, BacklinkEntry, LinkKind, OutgoingLinkEntry, TextEdit,
    UnlinkedMention, cycle_todo_at_line, find_unlinked_mentions, query_agenda,
};
use theme::ActiveTheme as _;
use ui::{
    Button, ButtonSize, ButtonStyle, Color, Icon, IconButton, IconName, IconSize, Label, LabelSize,
    TintColor, Tooltip, prelude::*,
};
use workspace::{
    Workspace,
    dock::{DockPosition, Panel, PanelEvent},
};

use crate::vault_store::{OrgVaultEvent, OrgVaultStore};
use crate::{
    OpenDailyNote, OpenKnowledgeGraph, OpenPreviewToTheSide, QuickCapture, ToggleVaultPanel,
    apply_text_edits_to_path, open_note_location, show_status_toast,
};

const ORG_VAULT_PANEL_KEY: &str = "OrgVaultPanel";
const DEFAULT_PANEL_WIDTH: Pixels = px(380.);
const DEFAULT_PANEL_HEIGHT: Pixels = px(320.);
const MIN_PANEL_WIDTH: Pixels = px(260.);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VaultPanelTab {
    Links,
    Agenda,
    Tags,
}

pub struct OrgVaultPanel {
    workspace: WeakEntity<Workspace>,
    vault_store: Entity<OrgVaultStore>,
    focus_handle: FocusHandle,
    dock_position: DockPosition,
    is_zoomed: bool,
    active_tab: VaultPanelTab,
    agenda_scope: AgendaScope,
    selected_tag: Option<String>,
    scroll_handle: ScrollHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for OrgVaultPanel {}

impl Focusable for OrgVaultPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl OrgVaultPanel {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        vault_store: Entity<OrgVaultStore>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store_sub = cx.subscribe(&vault_store, |_, _, _event: &OrgVaultEvent, cx| {
            cx.notify();
        });

        Self {
            workspace,
            vault_store,
            focus_handle: cx.focus_handle(),
            dock_position: DockPosition::Right,
            is_zoomed: false,
            active_tab: VaultPanelTab::Links,
            agenda_scope: AgendaScope::Today,
            selected_tag: None,
            scroll_handle: ScrollHandle::new(),
            _subscriptions: vec![store_sub],
        }
    }

    fn convert_unlinked_mention(&self, mention: &UnlinkedMention, cx: &mut Context<Self>) {
        let store = self.vault_store.read(cx);
        let Some(active_doc) = store.active_document() else {
            return;
        };
        let replacement = if let Some(file_id) = &active_doc.file_id {
            format!("[[id:{file_id}][{}]]", mention.matched_term)
        } else {
            format!("[[{}]]", active_doc.title)
        };
        let edit = TextEdit {
            byte_range: mention.byte_range.clone(),
            replacement,
            cursor_byte: None,
        };
        apply_text_edits_to_path(&self.workspace, mention.source_path.clone(), vec![edit], cx);
        self.vault_store
            .update(cx, |store, cx| store.schedule_full_scan(cx));
        show_status_toast(
            &self.workspace,
            format!("Linked mention in {}", mention.source_title),
            cx,
        );
    }

    fn toggle_agenda_item_todo(&self, item: &AgendaItem, cx: &mut Context<Self>) {
        let index = self.vault_store.read(cx).index().clone();
        let Some(doc) = index.document(&item.path) else {
            return;
        };
        let Some(edits) = cycle_todo_at_line(doc, item.line, Some(Local::now().naive_local()))
        else {
            return;
        };
        apply_text_edits_to_path(&self.workspace, item.path.clone(), edits, cx);
        self.vault_store
            .update(cx, |store, cx| store.schedule_full_scan(cx));
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors();
        let store = self.vault_store.read(cx);
        let note_count = store.index().document_count();
        let scanning = store.is_scanning();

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
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(Icon::new(IconName::Book).size(IconSize::Small))
                            .child(Label::new("Org Vault").size(LabelSize::Small))
                            .child(
                                Label::new(if scanning {
                                    "indexing…".to_string()
                                } else {
                                    format!("{note_count} notes")
                                })
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                IconButton::new("org-daily-btn", IconName::FileDoc)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Open Today's Daily Note"))
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        window.dispatch_action(Box::new(OpenDailyNote), cx);
                                    })),
                            )
                            .child(
                                IconButton::new("org-capture-btn", IconName::Plus)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Quick Capture"))
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        window.dispatch_action(Box::new(QuickCapture), cx);
                                    })),
                            )
                            .child(
                                IconButton::new("org-graph-btn", IconName::GitBranch)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Open Knowledge Graph"))
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        window.dispatch_action(Box::new(OpenKnowledgeGraph), cx);
                                    })),
                            )
                            .child(
                                IconButton::new("org-preview-btn", IconName::Eye)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Open Live Org Preview"))
                                    .on_click(cx.listener(|_, _, window, cx| {
                                        window.dispatch_action(Box::new(OpenPreviewToTheSide), cx);
                                    })),
                            )
                            .child(
                                IconButton::new("org-refresh-btn", IconName::RotateCcw)
                                    .icon_size(IconSize::Small)
                                    .tooltip(Tooltip::text("Re-index Vault"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.vault_store.update(cx, |store, cx| {
                                            store.schedule_full_scan(cx);
                                        });
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(self.tab_button("tab-links", "Links", VaultPanelTab::Links, cx))
                    .child(self.tab_button("tab-agenda", "Agenda", VaultPanelTab::Agenda, cx))
                    .child(self.tab_button("tab-tags", "Tags", VaultPanelTab::Tags, cx)),
            )
    }

    fn tab_button(
        &self,
        id: &'static str,
        label: &'static str,
        tab: VaultPanelTab,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let active = self.active_tab == tab;
        Button::new(id, label)
            .size(ButtonSize::Compact)
            .style(if active {
                ButtonStyle::Tinted(TintColor::Accent)
            } else {
                ButtonStyle::Subtle
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.active_tab = tab;
                cx.notify();
            }))
    }

    fn render_links_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors();
        let store = self.vault_store.read(cx);
        let index = store.index().clone();
        let active_path = store.active_note_path().map(Path::to_path_buf);
        let active_line = store.active_cursor_line();

        let Some(active_path) = active_path else {
            return v_flex()
                .p_3()
                .gap_2()
                .child(
                    Label::new("Open an .org or .md note to inspect backlinks & mentions.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                );
        };

        let active_doc = index.document(&active_path);
        let active_title = active_doc
            .map(|doc| doc.title.clone())
            .unwrap_or_else(|| active_path.display().to_string());
        let active_heading = active_doc
            .and_then(|doc| doc.heading_at_line(active_line))
            .map(|h| (h.line, h.title.clone(), h.id.clone()));

        let backlinks: Vec<BacklinkEntry> = index.backlinks_for(&active_path).to_vec();
        let heading_backlinks: Vec<BacklinkEntry> = active_heading
            .as_ref()
            .map(|(line, _, _)| {
                backlinks
                    .iter()
                    .filter(|b| b.target_heading_line == Some(*line))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let unlinked = find_unlinked_mentions(&index, &active_path);
        let outgoing: Vec<OutgoingLinkEntry> = index.outgoing_links_for(&active_path).to_vec();

        // Group backlinks by source file.
        let mut grouped_backlinks: BTreeMap<PathBuf, Vec<BacklinkEntry>> = BTreeMap::new();
        for entry in backlinks {
            grouped_backlinks
                .entry(entry.source_path.clone())
                .or_default()
                .push(entry);
        }

        v_flex()
            .p_3()
            .gap_3()
            .child(
                v_flex()
                    .gap_0p5()
                    .child(Label::new(active_title).size(LabelSize::Default))
                    .when_some(active_heading, |this, (_, heading_title, id)| {
                        this.child(
                            Label::new(match id {
                                Some(id) => format!("§ {heading_title} (id:{id})"),
                                None => format!("§ {heading_title}"),
                            })
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                        )
                    }),
            )
            // Heading-specific backlinks (when cursor is on an :ID: heading)
            .when(!heading_backlinks.is_empty(), |this| {
                this.child(
                    v_flex()
                        .gap_1()
                        .child(
                            Label::new(format!(
                                "Heading Backlinks ({})",
                                heading_backlinks.len()
                            ))
                            .size(LabelSize::XSmall)
                            .color(Color::Accent),
                        )
                        .children(heading_backlinks.into_iter().enumerate().map(|(i, bl)| {
                            let target_path = bl.source_path.clone();
                            let target_line = bl.line;
                            div()
                                .id(("hbl", i))
                                .px_2()
                                .py_1()
                                .rounded_md()
                                .bg(theme.element_background)
                                .hover(|s| s.bg(theme.element_hover))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    open_note_location(
                                        this.workspace.clone(),
                                        target_path.clone(),
                                        Some(target_line),
                                        false,
                                        window,
                                        cx,
                                    );
                                }))
                                .child(Label::new(bl.source_title).size(LabelSize::Small))
                                .child(
                                    Label::new(bl.context_line)
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                )
                        })),
                )
            })
            // Linked Mentions
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        Label::new(format!(
                            "Linked Mentions ({})",
                            grouped_backlinks.values().map(Vec::len).sum::<usize>()
                        ))
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                    )
                    .when(grouped_backlinks.is_empty(), |this| {
                        this.child(
                            Label::new("No linked mentions yet.")
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .children(grouped_backlinks.into_iter().enumerate().map(
                        |(group_idx, (_, entries))| {
                            let source_title = entries
                                .first()
                                .map(|e| e.source_title.clone())
                                .unwrap_or_default();
                            v_flex()
                                .gap_1()
                                .p_2()
                                .rounded_md()
                                .bg(theme.element_background)
                                .border_1()
                                .border_color(theme.border_variant)
                                .child(
                                    Label::new(format!("{} ({})", source_title, entries.len()))
                                        .size(LabelSize::Small),
                                )
                                .children(entries.into_iter().enumerate().map(|(item_idx, bl)| {
                                    let path = bl.source_path.clone();
                                    let line = bl.line;
                                    div()
                                        .id(("bl", group_idx * 1000 + item_idx))
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded_sm()
                                        .hover(|s| s.bg(theme.element_hover))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            open_note_location(
                                                this.workspace.clone(),
                                                path.clone(),
                                                Some(line),
                                                false,
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child(
                                            Label::new(format!(
                                                "L{}: {}",
                                                line + 1,
                                                truncate_preview(&bl.context_line, 90)
                                            ))
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                        )
                                }))
                        },
                    )),
            )
            // Unlinked Mentions (with 1-click Link conversion)
            .child(
                v_flex()
                    .gap_1p5()
                    .child(
                        Label::new(format!("Unlinked Mentions ({})", unlinked.len()))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .when(unlinked.is_empty(), |this| {
                        this.child(
                            Label::new("No unlinked mentions found.")
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                    })
                    .children(unlinked.into_iter().take(40).enumerate().map(|(i, mention)| {
                        let open_path = mention.source_path.clone();
                        let open_line = mention.line;
                        let mention_for_link = mention.clone();
                        h_flex()
                            .p_2()
                            .gap_2()
                            .justify_between()
                            .items_center()
                            .rounded_md()
                            .bg(theme.element_background)
                            .border_1()
                            .border_color(theme.border_variant)
                            .child(
                                v_flex()
                                    .id(("um", i))
                                    .flex_1()
                                    .min_w_0()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        open_note_location(
                                            this.workspace.clone(),
                                            open_path.clone(),
                                            Some(open_line),
                                            false,
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child(Label::new(mention.source_title).size(LabelSize::Small))
                                    .child(
                                        Label::new(format!(
                                            "L{}: {}",
                                            mention.line + 1,
                                            truncate_preview(&mention.context_line, 72)
                                        ))
                                        .size(LabelSize::XSmall)
                                        .color(Color::Muted),
                                    ),
                            )
                            .child(
                                Button::new(("link-btn", i), "Link")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Outlined)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.convert_unlinked_mention(&mention_for_link, cx);
                                    })),
                            )
                    })),
            )
            // Outgoing Links
            .child(
                v_flex()
                    .gap_1()
                    .child(
                        Label::new(format!("Outgoing Links ({})", outgoing.len()))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
                    .children(outgoing.into_iter().enumerate().map(|(i, entry)| {
                        let is_broken =
                            entry.resolved.is_none() && entry.link.kind != LinkKind::Url;
                        let label_text = entry
                            .link
                            .alias
                            .clone()
                            .unwrap_or_else(|| entry.link.target.clone());
                        let resolved = entry.resolved.clone();
                        let url_target = (entry.link.kind == LinkKind::Url)
                            .then(|| entry.link.target.clone());

                        h_flex()
                            .id(("out", i))
                            .px_2()
                            .py_1()
                            .justify_between()
                            .rounded_sm()
                            .hover(|s| s.bg(theme.element_hover))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(url) = &url_target {
                                    cx.open_url(url);
                                } else if let Some(target) = &resolved {
                                    open_note_location(
                                        this.workspace.clone(),
                                        target.path.clone(),
                                        target.heading_line,
                                        false,
                                        window,
                                        cx,
                                    );
                                }
                            }))
                            .child(
                                Label::new(label_text)
                                    .size(LabelSize::Small)
                                    .color(if is_broken {
                                        Color::Warning
                                    } else {
                                        Color::Default
                                    }),
                            )
                            .when(is_broken, |this| {
                                this.child(
                                    Label::new("unresolved")
                                        .size(LabelSize::XSmall)
                                        .color(Color::Warning),
                                )
                            })
                    })),
            )
    }

    fn render_agenda_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors().clone();
        let index = self.vault_store.read(cx).index().clone();
        let today = Local::now().date_naive();
        let items = query_agenda(&index, &AgendaQuery::new(self.agenda_scope, today));

        v_flex()
            .p_3()
            .gap_2p5()
            .child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .child(self.agenda_scope_btn("ag-today", "Today", AgendaScope::Today, cx))
                    .child(self.agenda_scope_btn("ag-week", "Week", AgendaScope::Week, cx))
                    .child(self.agenda_scope_btn("ag-overdue", "Overdue", AgendaScope::Overdue, cx))
                    .child(self.agenda_scope_btn("ag-all", "All TODOs", AgendaScope::AllTodos, cx)),
            )
            .when(items.is_empty(), |this| {
                this.child(
                    Label::new("No matching agenda items.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .children(items.into_iter().take(120).enumerate().map(|(i, item)| {
                let item_for_toggle = item.clone();
                let open_path = item.path.clone();
                let open_line = item.line;
                let state_label = item
                    .todo_state
                    .clone()
                    .unwrap_or_else(|| "ITEM".to_string());
                let date_label = item.effective_date.map(|d| {
                    if item.is_overdue {
                        format!("OVERDUE {}", d.format("%Y-%m-%d"))
                    } else {
                        d.format("%Y-%m-%d").to_string()
                    }
                });

                h_flex()
                    .p_2()
                    .gap_2()
                    .items_start()
                    .rounded_md()
                    .bg(theme.element_background)
                    .border_1()
                    .border_color(if item.is_overdue {
                        theme.border_focused
                    } else {
                        theme.border_variant
                    })
                    .child(
                        Button::new(("ag-toggle", i), state_label)
                            .size(ButtonSize::Compact)
                            .style(if item.todo_is_done {
                                ButtonStyle::Subtle
                            } else {
                                ButtonStyle::Tinted(TintColor::Accent)
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_agenda_item_todo(&item_for_toggle, cx);
                            })),
                    )
                    .child(
                        v_flex()
                            .id(("ag-item", i))
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, window, cx| {
                                open_note_location(
                                    this.workspace.clone(),
                                    open_path.clone(),
                                    Some(open_line),
                                    false,
                                    window,
                                    cx,
                                );
                            }))
                            .child(
                                h_flex()
                                    .gap_1()
                                    .when_some(item.priority, |row, prio| {
                                        row.child(
                                            Label::new(format!("[#{prio}]"))
                                                .size(LabelSize::XSmall)
                                                .color(Color::Warning),
                                        )
                                    })
                                    .child(Label::new(item.heading_title).size(LabelSize::Small)),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        Label::new(item.doc_title)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                    .when_some(date_label, |row, date_str| {
                                        row.child(
                                            Label::new(date_str)
                                                .size(LabelSize::XSmall)
                                                .color(if item.is_overdue {
                                                    Color::Error
                                                } else {
                                                    Color::Accent
                                                }),
                                        )
                                    }),
                            ),
                    )
            }))
    }

    fn agenda_scope_btn(
        &self,
        id: &'static str,
        label: &'static str,
        scope: AgendaScope,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        Button::new(id, label)
            .size(ButtonSize::Compact)
            .style(if self.agenda_scope == scope {
                ButtonStyle::Tinted(TintColor::Accent)
            } else {
                ButtonStyle::Subtle
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.agenda_scope = scope;
                cx.notify();
            }))
    }

    fn render_tags_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors();
        let index = self.vault_store.read(cx).index().clone();
        let tags: Vec<(String, usize)> = index
            .tags()
            .iter()
            .map(|(tag, occs)| (tag.clone(), occs.len()))
            .collect();

        let selected_occurrences = self
            .selected_tag
            .as_ref()
            .and_then(|tag| index.tags().get(tag))
            .cloned()
            .unwrap_or_default();

        v_flex()
            .p_3()
            .gap_2p5()
            .when(tags.is_empty(), |this| {
                this.child(
                    Label::new("No tags indexed in this vault yet.")
                        .size(LabelSize::Small)
                        .color(Color::Muted),
                )
            })
            .child(
                h_flex().gap_1().flex_wrap().children(
                    tags.into_iter().enumerate().map(|(i, (tag, count))| {
                        let is_selected = self.selected_tag.as_deref() == Some(tag.as_str());
                        let tag_for_click = tag.clone();
                        Button::new(("tag-pill", i), format!("#{tag} ({count})"))
                            .size(ButtonSize::Compact)
                            .style(if is_selected {
                                ButtonStyle::Tinted(TintColor::Accent)
                            } else {
                                ButtonStyle::Outlined
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.selected_tag.as_deref() == Some(tag_for_click.as_str()) {
                                    this.selected_tag = None;
                                } else {
                                    this.selected_tag = Some(tag_for_click.clone());
                                }
                                cx.notify();
                            }))
                    }),
                ),
            )
            .when_some(self.selected_tag.clone(), |this, selected| {
                this.child(
                    v_flex()
                        .gap_1()
                        .child(
                            Label::new(format!(
                                "Notes tagged :{selected}: ({})",
                                selected_occurrences.len()
                            ))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                        )
                        .children(selected_occurrences.into_iter().enumerate().map(|(i, occ)| {
                            let path = occ.path.clone();
                            let line = occ.heading_line;
                            div()
                                .id(("tag-occ", i))
                                .px_2()
                                .py_1p5()
                                .rounded_md()
                                .bg(theme.element_background)
                                .hover(|s| s.bg(theme.element_hover))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    open_note_location(
                                        this.workspace.clone(),
                                        path.clone(),
                                        line,
                                        false,
                                        window,
                                        cx,
                                    );
                                }))
                                .child(Label::new(occ.title).size(LabelSize::Small))
                                .when_some(occ.heading_title, |el, heading| {
                                    el.child(
                                        Label::new(format!("§ {heading}"))
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    )
                                })
                        })),
                )
            })
    }
}

impl Render for OrgVaultPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors();

        v_flex()
            .id("org-vault-panel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(theme.panel_background)
            .child(self.render_header(cx))
            .child(
                div()
                    .id("org-vault-panel-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .child(match self.active_tab {
                        VaultPanelTab::Links => self.render_links_tab(cx).into_any_element(),
                        VaultPanelTab::Agenda => self.render_agenda_tab(cx).into_any_element(),
                        VaultPanelTab::Tags => self.render_tags_tab(cx).into_any_element(),
                    }),
            )
    }
}

impl Panel for OrgVaultPanel {
    fn persistent_name() -> &'static str {
        "OrgVaultPanel"
    }

    fn panel_key() -> &'static str {
        ORG_VAULT_PANEL_KEY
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
        Some(IconName::Book)
    }

    fn icon_tooltip(&self, _window: &Window, _cx: &App) -> Option<&'static str> {
        Some("Org Vault (Backlinks, Agenda & Tags)")
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleVaultPanel)
    }

    fn activation_priority(&self) -> u32 {
        11
    }

    fn is_zoomed(&self, _window: &Window, _cx: &App) -> bool {
        self.is_zoomed
    }

    fn set_zoomed(&mut self, zoomed: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.is_zoomed = zoomed;
        cx.notify();
    }
}

fn truncate_preview(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}
