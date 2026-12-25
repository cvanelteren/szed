use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use editor::Editor;
use gpui::{
    AnyElement, App, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable, Hsla,
    InteractiveElement, IntoElement, MouseButton, MouseDownEvent, MouseMoveEvent,
    ParentElement, PathBuilder, Pixels, Point, Render, ScrollDelta, ScrollEvent,
    SharedString, Styled, Subscription, Task, TextRun, WeakEntity, Window, canvas, div, fill,
    point, px, size,
};
use org_core::{
    ForceLayout, GraphFilter, KnowledgeGraph, LayoutConfig, NoteFormat, build_graph,
    local_subgraph,
};
use theme::ActiveTheme as _;
use ui::{
    Button, ButtonSize, ButtonStyle, Color, Icon, IconName, Label, LabelSize, TintColor,
    prelude::*,
};
use util::ResultExt as _;
use workspace::{
    Workspace,
    item::{Item, TabContentParams},
};

use crate::open_note_location;
use crate::vault_store::{OrgVaultEvent, OrgVaultStore};

// Repulsion compares every pair on the UI thread. Keep the initial spiral for larger graphs.
const MAX_SIMULATED_NODES: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GraphMode {
    Global,
    Local,
}

#[derive(Debug, Clone)]
pub enum OrgGraphEvent {
    Updated,
}

#[derive(Debug, Clone, Copy)]
enum DragState {
    Pan {
        last_pos: Point<Pixels>,
    },
    Node {
        node_index: usize,
        moved: bool,
        start_pos: Point<Pixels>,
    },
}

pub struct OrgGraphView {
    workspace: WeakEntity<Workspace>,
    vault_store: Entity<OrgVaultStore>,
    focus_handle: FocusHandle,
    mode: GraphMode,
    local_hops: usize,
    filter: GraphFilter,
    search_editor: Entity<Editor>,
    graph: Arc<KnowledgeGraph>,
    layout: ForceLayout,
    pan: Point<f32>,
    zoom: f32,
    hovered_node: Option<usize>,
    drag_state: Option<DragState>,
    canvas_bounds: Rc<std::cell::Cell<Bounds<Pixels>>>,
    sim_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<OrgGraphEvent> for OrgGraphView {}

impl Focusable for OrgGraphView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl OrgGraphView {
    pub fn open(
        workspace: &mut Workspace,
        mode: GraphMode,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let Some(store) = OrgVaultStore::for_workspace(cx.entity_id(), cx) else {
            return;
        };
        let weak_workspace = cx.weak_entity();
        let view = cx.new(|cx| Self::new(weak_workspace, store, mode, window, cx));
        workspace.add_item_to_center(Box::new(view), window, cx);
    }

    pub fn new(
        workspace: WeakEntity<Workspace>,
        vault_store: Entity<OrgVaultStore>,
        mode: GraphMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text("Filter notes or tags…", window, cx);
            editor
        });

        let search_sub = cx.subscribe(&search_editor, |this, editor, event, cx| {
            if matches!(event, editor::EditorEvent::BufferEdited) {
                this.filter.search = editor.read(cx).text(cx);
                this.rebuild_graph(cx);
            }
        });

        let store_sub = cx.subscribe(&vault_store, |this, _, event: &OrgVaultEvent, cx| {
            match event {
                OrgVaultEvent::Updated => this.rebuild_graph(cx),
                OrgVaultEvent::ActiveNoteChanged => {
                    if this.mode == GraphMode::Local {
                        this.rebuild_graph(cx);
                    } else {
                        cx.notify();
                    }
                }
            }
        });

        let mut view = Self {
            workspace,
            vault_store,
            focus_handle: cx.focus_handle(),
            mode,
            local_hops: 2,
            filter: GraphFilter::all(),
            search_editor,
            graph: Arc::new(KnowledgeGraph::default()),
            layout: ForceLayout::initialize(0, LayoutConfig::default()),
            pan: point(0.0, 0.0),
            zoom: 1.0,
            hovered_node: None,
            drag_state: None,
            canvas_bounds: Rc::new(std::cell::Cell::new(Bounds::default())),
            sim_task: None,
            _subscriptions: vec![search_sub, store_sub],
        };
        view.rebuild_graph(cx);
        view
    }

    fn rebuild_graph(&mut self, cx: &mut Context<Self>) {
        let store = self.vault_store.read(cx);
        let full = build_graph(store.index(), &self.filter);
        let graph = match self.mode {
            GraphMode::Global => full,
            GraphMode::Local => {
                if let Some(active) = store.active_note_path() {
                    local_subgraph(&full, active, self.local_hops)
                } else {
                    full
                }
            }
        };

        let node_count = graph.nodes.len();
        self.layout = ForceLayout::initialize(node_count, LayoutConfig::default());
        self.graph = Arc::new(graph);
        self.hovered_node = None;
        self.drag_state = None;
        self.start_simulation_loop(cx);
        cx.notify();
    }

    fn start_simulation_loop(&mut self, cx: &mut Context<Self>) {
        if self.layout.settled || !(2..=MAX_SIMULATED_NODES).contains(&self.graph.nodes.len()) {
            self.sim_task = None;
            return;
        }
        self.sim_task = Some(cx.spawn(async move |this, cx| {
            for _ in 0..240 {
                cx.background_executor()
                    .timer(Duration::from_millis(16))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        this.layout.step(&this.graph.edges);
                        cx.notify();
                        !this.layout.settled
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    fn screen_to_world(&self, screen_pos: Point<Pixels>) -> (f32, f32) {
        let bounds = self.canvas_bounds.get();
        let center_x = f32::from(bounds.origin.x + bounds.size.width * 0.5);
        let center_y = f32::from(bounds.origin.y + bounds.size.height * 0.5);
        let wx = (f32::from(screen_pos.x) - center_x - self.pan.x) / self.zoom;
        let wy = (f32::from(screen_pos.y) - center_y - self.pan.y) / self.zoom;
        (wx, wy)
    }

    fn hit_test_node(&self, screen_pos: Point<Pixels>) -> Option<usize> {
        let (wx, wy) = self.screen_to_world(screen_pos);
        let mut best: Option<(usize, f32)> = None;
        for (idx, node) in self.graph.nodes.iter().enumerate() {
            let Some(&(nx, ny)) = self.layout.positions.get(idx) else {
                continue;
            };
            let radius = node_radius(node.degree()) + 5.0 / self.zoom.max(0.3);
            let dx = wx - nx;
            let dy = wy - ny;
            let dist_sq = dx * dx + dy * dy;
            if dist_sq <= radius * radius && best.is_none_or(|(_, best_sq)| dist_sq < best_sq) {
                best = Some((idx, dist_sq));
            }
        }
        best.map(|(idx, _)| idx)
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().colors();
        let node_count = self.graph.nodes.len();
        let edge_count = self.graph.edges.len();

        h_flex()
            .px_3()
            .py_2()
            .gap_2()
            .items_center()
            .border_b_1()
            .border_color(theme.border_variant)
            .bg(theme.toolbar_background)
            .child(
                Button::new("graph-mode-global", "Global")
                    .size(ButtonSize::Compact)
                    .style(if self.mode == GraphMode::Global {
                        ButtonStyle::Tinted(TintColor::Accent)
                    } else {
                        ButtonStyle::Subtle
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.mode = GraphMode::Global;
                        this.rebuild_graph(cx);
                    })),
            )
            .child(
                Button::new("graph-mode-local", format!("Local ({} hops)", self.local_hops))
                    .size(ButtonSize::Compact)
                    .style(if self.mode == GraphMode::Local {
                        ButtonStyle::Tinted(TintColor::Accent)
                    } else {
                        ButtonStyle::Subtle
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.mode == GraphMode::Local {
                            this.local_hops = (this.local_hops % 3) + 1;
                        } else {
                            this.mode = GraphMode::Local;
                        }
                        this.rebuild_graph(cx);
                    })),
            )
            .child(
                div()
                    .w(px(200.))
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border_variant)
                    .bg(theme.editor_background)
                    .child(self.search_editor.clone()),
            )
            .child(
                Button::new("graph-orphans", "Orphans")
                    .size(ButtonSize::Compact)
                    .style(if self.filter.include_orphans {
                        ButtonStyle::Tinted(TintColor::Accent)
                    } else {
                        ButtonStyle::Subtle
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.filter.include_orphans = !this.filter.include_orphans;
                        this.rebuild_graph(cx);
                    })),
            )
            .child(
                Button::new("graph-md", ".md")
                    .size(ButtonSize::Compact)
                    .style(if self.filter.include_markdown {
                        ButtonStyle::Tinted(TintColor::Accent)
                    } else {
                        ButtonStyle::Subtle
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.filter.include_markdown = !this.filter.include_markdown;
                        this.rebuild_graph(cx);
                    })),
            )
            .child(
                Button::new("graph-fit", "Reset View")
                    .size(ButtonSize::Compact)
                    .style(ButtonStyle::Outlined)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.pan = point(0.0, 0.0);
                        this.zoom = 1.0;
                        this.layout.reheat();
                        this.start_simulation_loop(cx);
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                Label::new(format!("{node_count} nodes · {edge_count} edges"))
                    .size(LabelSize::XSmall)
                    .color(Color::Muted),
            )
    }
}

fn node_radius(degree: usize) -> f32 {
    (6.0 + (degree as f32).sqrt() * 2.8).min(20.0)
}

impl Render for OrgGraphView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let bg_color = colors.editor_background;
        let edge_base_color = colors.border;
        let accent_color = colors.text_accent;
        let active_node_color = colors.border_focused;
        let org_node_color = colors.text_accent;
        let md_node_color = colors.icon_muted;
        let text_color = colors.text;
        let muted_text_color = colors.text_muted;

        let graph = self.graph.clone();
        let positions = self.layout.positions.clone();
        let pan = self.pan;
        let zoom = self.zoom;
        let hovered = self.hovered_node;
        let active_note_path: Option<PathBuf> = self
            .vault_store
            .read(cx)
            .active_note_path()
            .map(|p| p.to_path_buf());
        let canvas_bounds_cell = self.canvas_bounds.clone();
        let font = window.text_style().font();

        let hovered_neighbors: HashSet<usize> = hovered
            .map(|id| {
                let mut set = graph.neighbors(id);
                set.insert(id);
                set
            })
            .unwrap_or_default();

        v_flex()
            .id("org-graph-view")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(bg_color)
            .child(self.render_toolbar(cx))
            .child(
                div()
                    .id("org-graph-canvas-host")
                    .flex_1()
                    .size_full()
                    .overflow_hidden()
                    .on_scroll(cx.listener(|this, event: &ScrollEvent, _, cx| {
                        let dy = match event.delta {
                            ScrollDelta::Lines(delta) => delta.y * 18.0,
                            ScrollDelta::Pixels(delta) => f32::from(delta.y),
                        };
                        let factor = if dy > 0.0 { 1.09 } else { 0.92 };
                        this.zoom = (this.zoom * factor).clamp(0.2, 4.0);
                        cx.notify();
                    }))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, event: &MouseDownEvent, _, cx| {
                            if let Some(node_idx) = this.hit_test_node(event.position) {
                                this.drag_state = Some(DragState::Node {
                                    node_index: node_idx,
                                    moved: false,
                                    start_pos: event.position,
                                });
                            } else {
                                this.drag_state = Some(DragState::Pan {
                                    last_pos: event.position,
                                });
                            }
                            cx.notify();
                        }),
                    )
                    .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                        match this.drag_state {
                            Some(DragState::Pan { last_pos }) => {
                                let dx = f32::from(event.position.x - last_pos.x);
                                let dy = f32::from(event.position.y - last_pos.y);
                                this.pan.x += dx;
                                this.pan.y += dy;
                                this.drag_state = Some(DragState::Pan {
                                    last_pos: event.position,
                                });
                                cx.notify();
                            }
                            Some(DragState::Node {
                                node_index,
                                start_pos,
                                ..
                            }) => {
                                let dist_moved = (f32::from(event.position.x - start_pos.x)).hypot(
                                    f32::from(event.position.y - start_pos.y),
                                );
                                let (wx, wy) = this.screen_to_world(event.position);
                                this.layout.pin_node(node_index, wx, wy);
                                this.drag_state = Some(DragState::Node {
                                    node_index,
                                    moved: dist_moved > 4.0,
                                    start_pos,
                                });
                                this.start_simulation_loop(cx);
                                cx.notify();
                            }
                            None => {
                                let hit = this.hit_test_node(event.position);
                                if hit != this.hovered_node {
                                    this.hovered_node = hit;
                                    cx.notify();
                                }
                            }
                        }
                    }))
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            if let Some(DragState::Node {
                                node_index,
                                moved,
                                ..
                            }) = this.drag_state.take()
                            {
                                this.layout.unpin_node(node_index);
                                if !moved
                                    && let Some(node) = this.graph.nodes.get(node_index)
                                {
                                    open_note_location(
                                        this.workspace.clone(),
                                        node.path.clone(),
                                        None,
                                        true,
                                        window,
                                        cx,
                                    );
                                }
                            } else {
                                this.drag_state = None;
                            }
                            cx.notify();
                        }),
                    )
                    .child(
                        canvas(
                            move |bounds, _, _| {
                                canvas_bounds_cell.set(bounds);
                                bounds
                            },
                            move |bounds, _, window, cx| {
                                let center_x = f32::from(bounds.origin.x + bounds.size.width * 0.5);
                                let center_y =
                                    f32::from(bounds.origin.y + bounds.size.height * 0.5);
                                let to_screen = |wx: f32, wy: f32| -> Point<Pixels> {
                                    point(
                                        px(center_x + pan.x + wx * zoom),
                                        px(center_y + pan.y + wy * zoom),
                                    )
                                };

                                // 1. Paint edges.
                                for edge in &graph.edges {
                                    let (Some(&(x1, y1)), Some(&(x2, y2))) = (
                                        positions.get(edge.source),
                                        positions.get(edge.target),
                                    ) else {
                                        continue;
                                    };
                                    if (x1, y1) == (x2, y2) {
                                        continue;
                                    }
                                    let is_highlighted = hovered.is_some_and(|h| {
                                        edge.source == h || edge.target == h
                                    });
                                    let edge_color: Hsla = if is_highlighted {
                                        accent_color
                                    } else if hovered.is_some() {
                                        edge_base_color.opacity(0.18)
                                    } else {
                                        edge_base_color.opacity(0.55)
                                    };
                                    let stroke_width = if is_highlighted { px(2.0) } else { px(1.1) };
                                    let mut builder = PathBuilder::stroke(stroke_width);
                                    builder.move_to(to_screen(x1, y1));
                                    builder.line_to(to_screen(x2, y2));
                                    if let Ok(path) = builder.build() {
                                        window.paint_path(path, edge_color);
                                    }
                                }

                                // 2. Paint nodes & labels.
                                let show_labels = zoom >= 0.55 || graph.nodes.len() <= 40;
                                for (idx, node) in graph.nodes.iter().enumerate() {
                                    let Some(&(wx, wy)) = positions.get(idx) else {
                                        continue;
                                    };
                                    let pos = to_screen(wx, wy);
                                    let radius = node_radius(node.degree()) * zoom.clamp(0.5, 1.8);
                                    let is_active = active_note_path
                                        .as_deref()
                                        .is_some_and(|p| p == node.path);
                                    let is_hovered = hovered == Some(idx);
                                    let dimmed = hovered.is_some()
                                        && !hovered_neighbors.contains(&idx);

                                    let mut fill_color = if is_active {
                                        active_node_color
                                    } else if node.format == NoteFormat::Org {
                                        org_node_color
                                    } else {
                                        md_node_color
                                    };
                                    if dimmed {
                                        fill_color = fill_color.opacity(0.2);
                                    }

                                    let node_bounds = Bounds {
                                        origin: point(pos.x - px(radius), pos.y - px(radius)),
                                        size: size(px(radius * 2.0), px(radius * 2.0)),
                                    };
                                    window.paint_quad(
                                        fill(node_bounds, fill_color)
                                            .corner_radii(px(radius))
                                            .border_widths(if is_hovered || is_active {
                                                px(2.0)
                                            } else {
                                                px(0.0)
                                            })
                                            .border_color(text_color),
                                    );

                                    if (show_labels && bounds.contains(&pos)) || is_hovered || is_active {
                                        let label_str: SharedString =
                                            node.title.replace(['\r', '\n'], " ").into();
                                        let label_color = if dimmed {
                                            muted_text_color.opacity(0.25)
                                        } else if is_hovered || is_active {
                                            text_color
                                        } else {
                                            muted_text_color
                                        };
                                        let font_size = px(11.0);
                                        let run = TextRun {
                                            len: label_str.len(),
                                            font: font.clone(),
                                            color: label_color,
                                            background_color: None,
                                            underline: None,
                                            strikethrough: None,
                                        };
                                        let shaped = window.text_system().shape_line(
                                            label_str,
                                            font_size,
                                            &[run],
                                            None,
                                        );
                                        let label_origin = point(
                                            pos.x - shaped.width * 0.5,
                                            pos.y + px(radius + 3.0),
                                        );
                                        shaped
                                            .paint(
                                                label_origin,
                                                px(14.0),
                                                gpui::TextAlign::Left,
                                                None,
                                                window,
                                                cx,
                                            )
                                            .log_err();
                                    }
                                }
                            },
                        )
                        .size_full(),
                    ),
            )
    }
}

impl Item for OrgGraphView {
    type Event = OrgGraphEvent;

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::GitBranch))
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        match self.mode {
            GraphMode::Global => "Org Knowledge Graph".into(),
            GraphMode::Local => "Org Local Graph".into(),
        }
    }

    fn tab_content(&self, params: TabContentParams, _window: &Window, _cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(0, _cx))
            .single_line()
            .color(params.text_color())
            .into_any_element()
    }
}
