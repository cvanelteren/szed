use std::collections::HashSet;
use std::path::{Path, PathBuf};

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, ImageSource,
    InteractiveElement, IntoElement, ParentElement, Render, RetainAllImageCache, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled, Subscription, WeakEntity, Window, div,
    img, px,
};
use org_core::{
    CheckboxState, LinkKind, OrgDocument, OrgLink, parse_note, toggle_checkbox_at_line,
};
use theme::ActiveTheme as _;
use ui::{
    Button, ButtonSize, ButtonStyle, Color, Icon, IconName, IconSize, Label, LabelSize, TintColor,
    prelude::*,
};
use workspace::{
    Workspace,
    item::{Item, TabContentParams},
};

use crate::export;
use crate::math_cache::{AssetState, OrgMediaCache, RenderedAssetKey};
use crate::vault_store::{OrgVaultEvent, OrgVaultStore};
use crate::{apply_text_edits_to_path, open_note_location};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrgPreviewMode {
    Pinned,
    Follow,
}

#[derive(Debug, Clone)]
pub enum OrgPreviewEvent {
    Updated,
}

pub struct OrgPreviewView {
    workspace: WeakEntity<Workspace>,
    vault_store: Entity<OrgVaultStore>,
    focus_handle: FocusHandle,
    mode: OrgPreviewMode,
    pinned_path: Option<PathBuf>,
    collapsed_headings: HashSet<usize>,
    scroll_handle: ScrollHandle,
    image_cache: Entity<RetainAllImageCache>,
    media_cache: OrgMediaCache,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<OrgPreviewEvent> for OrgPreviewView {}

impl Focusable for OrgPreviewView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl OrgPreviewView {
    pub fn open(
        workspace: WeakEntity<Workspace>,
        mode: OrgPreviewMode,
        split_to_side: bool,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(ws) = workspace.upgrade() else {
            return;
        };
        let Some(store) = OrgVaultStore::for_workspace(ws.entity_id(), cx) else {
            return;
        };
        let pinned_path = if mode == OrgPreviewMode::Pinned {
            store.read(cx).active_note_path().map(Path::to_path_buf)
        } else {
            None
        };
        let view = cx.new(|cx| Self::new(workspace.clone(), store, mode, pinned_path, window, cx));
        ws.update(cx, |workspace, cx| {
            if split_to_side {
                let active_pane = workspace.active_pane().clone();
                let adjacent = workspace.adjacent_pane_of(&active_pane, window, cx);
                adjacent.update(cx, |pane, cx| {
                    pane.add_item(Box::new(view), true, false, None, window, cx);
                });
            } else {
                workspace.add_item_to_center(Box::new(view), window, cx);
            }
        });
    }

    pub fn new(
        workspace: WeakEntity<Workspace>,
        vault_store: Entity<OrgVaultStore>,
        mode: OrgPreviewMode,
        pinned_path: Option<PathBuf>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let store_sub = cx.subscribe(&vault_store, |this, _, event: &OrgVaultEvent, cx| {
            match event {
                OrgVaultEvent::Updated => cx.notify(),
                OrgVaultEvent::ActiveNoteChanged => {
                    if this.mode == OrgPreviewMode::Follow {
                        this.collapsed_headings.clear();
                        cx.notify();
                    }
                }
            }
        });

        Self {
            workspace,
            vault_store,
            focus_handle: cx.focus_handle(),
            mode,
            pinned_path,
            collapsed_headings: HashSet::new(),
            scroll_handle: ScrollHandle::new(),
            image_cache: RetainAllImageCache::new(cx),
            media_cache: OrgMediaCache::default(),
            _subscriptions: vec![store_sub],
        }
    }

    fn current_path(&self, cx: &App) -> Option<PathBuf> {
        match self.mode {
            OrgPreviewMode::Pinned => self
                .pinned_path
                .clone()
                .or_else(|| self.vault_store.read(cx).active_note_path().map(Path::to_path_buf)),
            OrgPreviewMode::Follow => self
                .vault_store
                .read(cx)
                .active_note_path()
                .map(Path::to_path_buf)
                .or_else(|| self.pinned_path.clone()),
        }
    }

    fn current_document(&self, cx: &App) -> Option<OrgDocument> {
        let path = self.current_path(cx)?;
        if let Some(indexed) = self.vault_store.read(cx).index().document(&path) {
            return Some(indexed.clone());
        }
        std::fs::read_to_string(&path)
            .ok()
            .map(|text| parse_note(&path, &text))
    }

    fn toggle_checkbox_in_source(
        &self,
        doc: &OrgDocument,
        line: usize,
        cx: &mut Context<Self>,
    ) {
        if let Some(edits) = toggle_checkbox_at_line(doc, line) {
            apply_text_edits_to_path(&self.workspace, doc.path.clone(), edits, cx);
            self.vault_store
                .update(cx, |store, cx| store.schedule_full_scan(cx));
        }
    }

    fn follow_preview_link(
        &self,
        source_path: &Path,
        link: &OrgLink,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if link.kind == LinkKind::Url {
            cx.open_url(&link.target);
            return;
        }
        let index = self.vault_store.read(cx).index().clone();
        if let Some(resolved) = index.resolve_link(source_path, link) {
            if resolved
                .path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
            {
                let uri = format!("pdf://{}", resolved.path.display());
                extension_views::open_custom_view_in_workspace(
                    self.workspace.clone(),
                    "pdf".to_string(),
                    uri,
                    true,
                    window,
                    cx,
                );
                return;
            }
            open_note_location(
                self.workspace.clone(),
                resolved.path,
                resolved.heading_line,
                false,
                window,
                cx,
            );
        }
    }

    fn render_embed_or_link(
        &mut self,
        source_path: &Path,
        link: &OrgLink,
        elem_id: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let border_variant = cx.theme().colors().border_variant;
        let border = cx.theme().colors().border;
        let element_background = cx.theme().colors().element_background;
        let index = self.vault_store.read(cx).index().clone();
        let resolved_path = index
            .resolve_link(source_path, link)
            .map(|r| r.path)
            .or_else(|| {
                let rel = Path::new(&link.target);
                let candidate = if rel.is_absolute() {
                    rel.to_path_buf()
                } else {
                    source_path
                        .parent()
                        .unwrap_or(Path::new("."))
                        .join(rel)
                };
                candidate.exists().then_some(candidate)
            });

        if let Some(path) = &resolved_path {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default();

            // Raster images via RetainAllImageCache
            if matches!(ext.as_str(), "png" | "jpg" | "jpeg" | "webp" | "gif") {
                return div()
                    .my_2()
                    .p_1()
                    .rounded_md()
                    .border_1()
                    .border_color(border_variant)
                    .child(
                        img(ImageSource::from(path.clone()))
                            .max_w(px(640.))
                            .max_h(px(420.))
                            .object_fit(gpui::ObjectFit::Contain),
                    )
                    .into_any_element();
            }

            // SVG embeds rasterized via GPUI SvgRenderer
            if ext == "svg" {
                let state = self.media_cache.get_or_render(
                    RenderedAssetKey::SvgFile { path: path.clone() },
                    cx.weak_entity(),
                    cx,
                );
                return match state {
                    AssetState::Ready(render_img) => div()
                        .my_2()
                        .p_2()
                        .rounded_md()
                        .border_1()
                        .border_color(border_variant)
                        .child(
                            img(ImageSource::Render(render_img))
                                .max_w(px(640.))
                                .max_h(px(420.))
                                .object_fit(gpui::ObjectFit::Contain),
                        )
                        .into_any_element(),
                    AssetState::Loading => Label::new("Rendering SVG…")
                        .size(LabelSize::XSmall)
                        .color(Color::Muted)
                        .into_any_element(),
                    AssetState::Failed(err) => Label::new(format!("SVG error: {err}"))
                        .size(LabelSize::XSmall)
                        .color(Color::Warning)
                        .into_any_element(),
                };
            }

            // PDF embeds with page thumbnail + click to open in native pdf-viewer!
            if ext == "pdf" {
                let page = link
                    .anchor
                    .as_deref()
                    .and_then(|a| a.strip_prefix("page="))
                    .and_then(|n| n.parse::<u32>().ok())
                    .unwrap_or(1);
                let state = self.media_cache.get_or_render(
                    RenderedAssetKey::PdfPage {
                        path: path.clone(),
                        page,
                    },
                    cx.weak_entity(),
                    cx,
                );
                let pdf_path = path.clone();
                let filename = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("document.pdf")
                    .to_string();

                return v_flex()
                    .id(("pdf-embed", elem_id))
                    .my_2()
                    .p_2()
                    .gap_1p5()
                    .rounded_md()
                    .border_1()
                    .border_color(border)
                    .bg(element_background)
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let uri = format!("pdf://{}", pdf_path.display());
                        extension_views::open_custom_view_in_workspace(
                            this.workspace.clone(),
                            "pdf".to_string(),
                            uri,
                            true,
                            window,
                            cx,
                        );
                    }))
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(Icon::new(IconName::FileDoc).size(IconSize::Small))
                            .child(Label::new(format!("{filename} (page {page})")).size(LabelSize::Small))
                            .child(
                                Label::new("Click to open in PDF viewer")
                                    .size(LabelSize::XSmall)
                                    .color(Color::Accent),
                            ),
                    )
                    .when_some(
                        match state {
                            AssetState::Ready(img_data) => Some(img_data),
                            _ => None,
                        },
                        |el, render_img| {
                            el.child(
                                img(ImageSource::Render(render_img))
                                    .max_w(px(520.))
                                    .max_h(px(360.))
                                    .object_fit(gpui::ObjectFit::Contain),
                            )
                        },
                    )
                    .into_any_element();
            }
        }

        // Standard clickable wiki/id/file/url link pill.
        let label = link
            .alias
            .clone()
            .unwrap_or_else(|| link.target.clone());
        let src = source_path.to_path_buf();
        let link_clone = link.clone();
        Button::new(("org-prev-link", elem_id), format!("↗ {label}"))
            .size(ButtonSize::Compact)
            .style(ButtonStyle::Subtle)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.follow_preview_link(&src, &link_clone, window, cx);
            }))
            .into_any_element()
    }

    fn render_math_block(
        &mut self,
        source: &str,
        display: bool,
        dark_mode: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let element_background = cx.theme().colors().element_background;
        let state = self.media_cache.get_or_render(
            RenderedAssetKey::Math {
                source: source.to_string(),
                display,
                dark_mode,
            },
            cx.weak_entity(),
            cx,
        );
        match state {
            AssetState::Ready(render_img) => div()
                .my_1()
                .px_2()
                .py_1()
                .when(display, |d| d.flex().justify_center())
                .child(img(ImageSource::Render(render_img)).object_fit(gpui::ObjectFit::Contain))
                .into_any_element(),
            AssetState::Loading | AssetState::Failed(_) => div()
                .my_1()
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(element_background)
                .child(
                    Label::new(if display {
                        format!("$$ {source} $$")
                    } else {
                        format!("${source}$")
                    })
                    .size(LabelSize::Small)
                    .color(Color::Accent),
                )
                .into_any_element(),
        }
    }
}

impl Render for OrgPreviewView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors().clone();
        let dark_mode = matches!(cx.theme().appearance(), theme::Appearance::Dark);
        let Some(doc) = self.current_document(cx) else {
            return v_flex()
                .id("org-preview-empty")
                .track_focus(&self.focus_handle)
                .size_full()
                .p_6()
                .bg(colors.editor_background)
                .child(
                    Label::new("Open an .org or .md note to preview it live.")
                        .color(Color::Muted),
                );
        };

        let mut body_elements: Vec<AnyElement> = Vec::new();
        let lines: Vec<&str> = doc.raw_text.lines().collect();
        let mut line_idx = 0usize;
        let mut hidden_until_level: Option<usize> = None;
        let mut in_drawer = false;
        let mut elem_counter = 0usize;

        while line_idx < lines.len() {
            let line = lines[line_idx];
            let trimmed = line.trim();

            // Check heading first (to exit hidden collapsed section if level <= collapsed level).
            if let Some(heading) = doc.exact_heading_at_line(line_idx) {
                if let Some(collapsed_level) = hidden_until_level
                    && heading.level <= collapsed_level
                {
                    hidden_until_level = None;
                }
                if hidden_until_level.is_none() {
                    let is_collapsed = self.collapsed_headings.contains(&heading.line);
                    let heading_line = heading.line;
                    let level = heading.level;
                    let label_size = match level {
                        1 => LabelSize::Large,
                        2 => LabelSize::Default,
                        _ => LabelSize::Small,
                    };

                    let mut header_row = h_flex()
                        .id(("prev-h", heading_line))
                        .mt_3()
                        .mb_1()
                        .gap_2()
                        .items_center()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.collapsed_headings.remove(&heading_line) {
                                this.collapsed_headings.insert(heading_line);
                            }
                            cx.notify();
                        }))
                        .child(
                            Icon::new(if is_collapsed {
                                IconName::ChevronRight
                            } else {
                                IconName::ChevronDown
                            })
                            .size(IconSize::Small)
                            .color(Color::Muted),
                        );

                    if let Some(todo) = &heading.todo_state {
                        header_row = header_row.child(
                            div()
                                .px_1p5()
                                .py_0p5()
                                .rounded_sm()
                                .bg(colors.element_background)
                                .child(
                                    Label::new(todo.clone())
                                        .size(LabelSize::XSmall)
                                        .color(if heading.todo_is_done {
                                            Color::Success
                                        } else {
                                            Color::Accent
                                        }),
                                ),
                        );
                    }
                    if let Some(prio) = heading.priority {
                        header_row = header_row.child(
                            Label::new(format!("[#{prio}]"))
                                .size(LabelSize::XSmall)
                                .color(Color::Warning),
                        );
                    }
                    header_row = header_row.child(Label::new(heading.title.clone()).size(label_size));
                    for tag in &heading.tags {
                        header_row = header_row.child(
                            Label::new(format!(":{tag}:"))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        );
                    }
                    body_elements.push(header_row.into_any_element());

                    if is_collapsed {
                        hidden_until_level = Some(heading.level);
                    }
                }
                line_idx += 1;
                continue;
            }

            if hidden_until_level.is_some() {
                line_idx += 1;
                continue;
            }

            // Skip drawers & metadata directives in reading view.
            if trimmed.eq_ignore_ascii_case(":PROPERTIES:")
                || trimmed.eq_ignore_ascii_case(":LOGBOOK:")
            {
                in_drawer = true;
                line_idx += 1;
                continue;
            }
            if in_drawer {
                if trimmed.eq_ignore_ascii_case(":END:") {
                    in_drawer = false;
                }
                line_idx += 1;
                continue;
            }

            // Source blocks
            if let Some(block) = doc.src_blocks.iter().find(|b| b.header_line == line_idx) {
                let code_el = v_flex()
                    .my_2()
                    .p_3()
                    .gap_1()
                    .rounded_md()
                    .bg(colors.element_background)
                    .border_1()
                    .border_color(colors.border_variant)
                    .child(
                        h_flex()
                            .justify_between()
                            .child(
                                Label::new(format!(
                                    "{}{}",
                                    block.language,
                                    block
                                        .header_args
                                        .session
                                        .as_ref()
                                        .map(|s| format!(" · :session {s}"))
                                        .unwrap_or_default()
                                ))
                                .size(LabelSize::XSmall)
                                .color(Color::Accent),
                            ),
                    )
                    .child(
                        Label::new(block.code.clone())
                            .size(LabelSize::Small)
                            .color(Color::Default),
                    );
                body_elements.push(code_el.into_any_element());
                line_idx = block.end_line + 1;
                continue;
            }

            // Org tables
            if let Some(table) = doc.tables.iter().find(|t| t.start_line == line_idx) {
                let mut table_el = v_flex()
                    .my_2()
                    .rounded_md()
                    .border_1()
                    .border_color(colors.border_variant)
                    .overflow_hidden();

                for (r_idx, row) in table.rows.iter().enumerate() {
                    if let org_core::TableRow::Cells(cells) = row {
                        let is_header = r_idx == 0;
                        let mut row_el = h_flex()
                            .border_b_1()
                            .border_color(colors.border_variant)
                            .when(is_header, |r| r.bg(colors.element_background));
                        for cell in cells {
                            row_el = row_el.child(
                                div()
                                    .flex_1()
                                    .px_2()
                                    .py_1()
                                    .child(Label::new(cell.clone()).size(LabelSize::Small)),
                            );
                        }
                        table_el = table_el.child(row_el);
                    }
                }
                body_elements.push(table_el.into_any_element());
                line_idx = table.end_line + 1;
                continue;
            }

            // Interactive checkboxes (clicking toggles the source buffer live!)
            if let Some(cb) = doc.checkboxes.iter().find(|c| c.line == line_idx) {
                let checked = cb.state == CheckboxState::Checked;
                let doc_clone = doc.clone();
                let cb_line = cb.line;
                let cb_row = h_flex()
                    .id(("prev-cb", cb_line))
                    .pl(px((cb.indent as f32) * 8.0))
                    .py_0p5()
                    .gap_2()
                    .items_center()
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_checkbox_in_source(&doc_clone, cb_line, cx);
                    }))
                    .child(
                        Label::new(match cb.state {
                            CheckboxState::Checked => "☑",
                            CheckboxState::Unchecked => "☐",
                            CheckboxState::Partial => "⊟",
                        })
                        .color(if checked {
                            Color::Success
                        } else {
                            Color::Muted
                        }),
                    )
                    .child(
                        Label::new(cb.text.clone())
                            .size(LabelSize::Small)
                            .color(if checked {
                                Color::Muted
                            } else {
                                Color::Default
                            }),
                    );
                body_elements.push(cb_row.into_any_element());
                line_idx += 1;
                continue;
            }

            // Skip raw #+ directives in body
            if trimmed.starts_with("#+") {
                line_idx += 1;
                continue;
            }

            // Display math spans on this line
            let line_math: Vec<_> = doc
                .math_spans
                .iter()
                .filter(|m| m.line == line_idx)
                .cloned()
                .collect();

            // Links/embeds on this line
            let line_links: Vec<OrgLink> = doc
                .links
                .iter()
                .filter(|l| l.line == line_idx)
                .cloned()
                .collect();

            if !trimmed.is_empty() && !trimmed.starts_with("$$") {
                body_elements.push(
                    div()
                        .py_0p5()
                        .child(Label::new(line.to_string()).size(LabelSize::Small))
                        .into_any_element(),
                );
            }

            for math in line_math {
                let el = self.render_math_block(&math.content, math.display, dark_mode, cx);
                body_elements.push(el);
            }

            for link in line_links {
                elem_counter += 1;
                let el = self.render_embed_or_link(&doc.path, &link, elem_counter, cx);
                body_elements.push(el);
            }

            line_idx += 1;
        }

        let _ = &self.image_cache;

        v_flex()
            .id("org-preview-view")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(colors.editor_background)
            .child(
                h_flex()
                    .px_3()
                    .py_2()
                    .gap_2()
                    .justify_between()
                    .items_center()
                    .border_b_1()
                    .border_color(colors.border_variant)
                    .bg(colors.toolbar_background)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(Label::new(doc.title.clone()).size(LabelSize::Default))
                            .children(doc.filetags.iter().map(|tag| {
                                Label::new(format!(":{tag}:"))
                                    .size(LabelSize::XSmall)
                                    .color(Color::Accent)
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(
                                Button::new(
                                    "org-prev-follow",
                                    if self.mode == OrgPreviewMode::Follow {
                                        "Following"
                                    } else {
                                        "Pinned"
                                    },
                                )
                                .size(ButtonSize::Compact)
                                .style(if self.mode == OrgPreviewMode::Follow {
                                    ButtonStyle::Tinted(TintColor::Accent)
                                } else {
                                    ButtonStyle::Subtle
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.mode = match this.mode {
                                        OrgPreviewMode::Follow => {
                                            this.pinned_path = this.current_path(cx);
                                            OrgPreviewMode::Pinned
                                        }
                                        OrgPreviewMode::Pinned => OrgPreviewMode::Follow,
                                    };
                                    cx.notify();
                                })),
                            )
                            .child(
                                Button::new("org-prev-typst", "Typst Preview")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Outlined)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        export::open_typst_live_preview(
                                            this.workspace.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            )
                            .child(
                                Button::new("org-prev-pdf", "Export PDF")
                                    .size(ButtonSize::Compact)
                                    .style(ButtonStyle::Outlined)
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        export::export_org_to_pdf(
                                            this.workspace.clone(),
                                            window,
                                            cx,
                                        );
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .id("org-preview-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .p_5()
                    .child(v_flex().max_w(px(820.)).gap_1().children(body_elements)),
            )
    }
}

impl Item for OrgPreviewView {
    type Event = OrgPreviewEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::Eye))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        if let Some(path) = self.current_path(cx)
            && let Some(name) = path.file_name().and_then(|n| n.to_str())
        {
            return format!("Preview {name}").into();
        }
        "Org Preview".into()
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(0, cx))
            .single_line()
            .color(params.text_color())
            .into_any_element()
    }
}
