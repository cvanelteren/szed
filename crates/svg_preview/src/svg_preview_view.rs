use std::collections::HashSet;
use std::mem;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use editor::{Editor, EditorEvent, EditorSettings, RevealInFileManager, actions::SelectAll};
use file_icons::FileIcons;
use gpui::{
    Action, AnyElement, App, Bounds, Context, CursorStyle, DevicePixels, DispatchPhase, Element,
    ElementId, Entity, EntityId, EventEmitter, FocusHandle, Focusable, Font, Global,
    GlobalElementId, InspectorElementId, InteractiveElement, IntoElement, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, ParsedSvg, PinchEvent, Pixels,
    Point, Render, RenderImage, SMOOTH_SVG_SCALE_FACTOR, ScrollDelta, ScrollEvent, Style, Styled,
    Subscription, SvgSize, Task, WeakEntity, Window, checkerboard, div, img, point, px, rgb, size,
};
use language::{Buffer, BufferEvent};
use multi_buffer::MultiBuffer;
use project::ProjectPath;
use settings::Settings;
use theme_settings::ThemeSettings;
use ui::{Tooltip, prelude::*};
use util::ResultExt as _;
use util::paths::PathExt;
use workspace::item::{HighlightedText, Item, ItemBufferKind, ItemEvent, ItemHandle};
use workspace::notifications::NotifyResultExt;
use workspace::{
    Pane, SaveIntent, ToolbarItemEvent, ToolbarItemLocation, ToolbarItemView, Workspace,
    WorkspaceId,
};

use crate::{
    CycleBackground, FitToView, OpenFollowingPreview, OpenPreview, OpenPreviewToTheSide,
    OpenSourceToTheSide, ResetZoom, ShowSource, SvgPreviewBackground, SvgPreviewSettings, ZoomIn,
    ZoomOut, ZoomToActualSize,
};

const MIN_ZOOM: f32 = 0.1;
const MAX_ZOOM: f32 = 20.0;
const ZOOM_STEP: f32 = 1.2;
const SCROLL_LINE_MULTIPLIER: f32 = 20.0;
const CHECKERBOARD_BASE_SQUARE_SIZE: f32 = 16.0;
const FIT_TO_VIEW_PADDING: f32 = 24.0;
const MAX_RASTER_DIMENSION: u32 = 4096;
const RERASTER_UPPER_RATIO: f32 = 1.2;
const RERASTER_LOWER_RATIO: f32 = 0.75;
const RERASTER_DEBOUNCE: Duration = Duration::from_millis(60);
const ZOOM_EDITOR_MIN_DIGITS: usize = 3;
const ZOOM_EDITOR_MAX_DIGITS: usize = 4;
const ZOOM_EDITOR_APPROX_CHAR_WIDTH: f32 = 8.0;
const ZOOM_EDITOR_HORIZONTAL_PADDING: f32 = 12.0;

#[derive(Default)]
struct SuppressedAutoPreviewBuffers(HashSet<EntityId>);

impl Global for SuppressedAutoPreviewBuffers {}

#[derive(Clone, Copy, Debug)]
pub enum SvgPreviewEvent {
    TitleChanged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SvgPreviewMode {
    /// The preview always shows the contents of the provided buffer.
    Default,
    /// The preview follows the last active editor of an SVG file.
    Follow,
}

#[derive(Clone)]
struct LoadedSvg {
    parsed: Arc<ParsedSvg>,
    render_image: Arc<RenderImage>,
    intrinsic_size: (f32, f32),
    rendered_scale: f32,
    content_revision: u64,
}

#[derive(Clone)]
enum SvgLoadState {
    Loading,
    Empty,
    Error(SharedString),
    Loaded(LoadedSvg),
}

pub struct SvgPreviewView {
    focus_handle: FocusHandle,
    workspace: WeakEntity<Workspace>,
    mode: SvgPreviewMode,
    buffer: Option<Entity<Buffer>>,
    load_state: SvgLoadState,
    content_revision: u64,
    zoom_level: f32,
    pan_offset: Point<Pixels>,
    last_mouse_position: Option<Point<Pixels>>,
    container_bounds: Option<Bounds<Pixels>>,
    display_scale_factor: f32,
    has_applied_initial_fit: bool,
    background: SvgPreviewBackground,
    pending_reraster_target: Option<(u32, u32)>,
    _refresh_task: Task<()>,
    _reraster_task: Task<()>,
    _buffer_subscription: Option<Subscription>,
    _workspace_subscription: Option<Subscription>,
}

pub(crate) fn clamp_zoom(zoom: f32) -> f32 {
    if !zoom.is_finite() {
        return 1.0;
    }
    zoom.clamp(MIN_ZOOM, MAX_ZOOM)
}

pub(crate) fn cycle_background_mode(background: SvgPreviewBackground) -> SvgPreviewBackground {
    match background {
        SvgPreviewBackground::Checkerboard => SvgPreviewBackground::Light,
        SvgPreviewBackground::Light => SvgPreviewBackground::Dark,
        SvgPreviewBackground::Dark => SvgPreviewBackground::Checkerboard,
    }
}

pub(crate) fn compute_fit_to_view_zoom(
    container_bounds: Bounds<Pixels>,
    intrinsic_size: (f32, f32),
    allow_upscale: bool,
) -> f32 {
    let (svg_width, svg_height) = intrinsic_size;
    if svg_width <= 0.0 || svg_height <= 0.0 {
        return 1.0;
    }

    let container_width: f32 = container_bounds.size.width.into();
    let container_height: f32 = container_bounds.size.height.into();
    let available_width = (container_width - FIT_TO_VIEW_PADDING * 2.0).max(1.0);
    let available_height = (container_height - FIT_TO_VIEW_PADDING * 2.0).max(1.0);

    let scale_x = available_width / svg_width;
    let scale_y = available_height / svg_height;
    let fit_scale = scale_x.min(scale_y);
    let bounded = if allow_upscale {
        fit_scale
    } else {
        fit_scale.min(1.0)
    };
    clamp_zoom(bounded)
}

pub(crate) fn compute_target_raster_size(
    intrinsic_size: (f32, f32),
    zoom_level: f32,
    display_scale_factor: f32,
) -> (u32, u32) {
    let (svg_width, svg_height) = intrinsic_size;
    if svg_width <= 0.0 || svg_height <= 0.0 {
        return (1, 1);
    }

    let effective_scale = (zoom_level * display_scale_factor.max(1.0)).max(0.5);
    let mut target_width = svg_width * effective_scale;
    let mut target_height = svg_height * effective_scale;

    let max_dimension = MAX_RASTER_DIMENSION as f32;
    let clamp_ratio = (max_dimension / target_width)
        .min(max_dimension / target_height)
        .min(1.0);
    target_width *= clamp_ratio;
    target_height *= clamp_ratio;

    (
        (target_width.round() as u32).clamp(1, MAX_RASTER_DIMENSION),
        (target_height.round() as u32).clamp(1, MAX_RASTER_DIMENSION),
    )
}

pub(crate) fn effective_raster_scale(intrinsic_size: (f32, f32), pixel_size: (u32, u32)) -> f32 {
    let (svg_width, svg_height) = intrinsic_size;
    if svg_width <= 0.0 || svg_height <= 0.0 {
        return 1.0;
    }
    let scale_x = pixel_size.0 as f32 / svg_width;
    let scale_y = pixel_size.1 as f32 / svg_height;
    scale_x.min(scale_y).max(0.01)
}

pub(crate) fn needs_rerasterization(
    intrinsic_size: (f32, f32),
    rendered_scale: f32,
    zoom_level: f32,
    display_scale_factor: f32,
) -> bool {
    let target_pixels =
        compute_target_raster_size(intrinsic_size, zoom_level, display_scale_factor);
    let desired_scale = effective_raster_scale(intrinsic_size, target_pixels);
    if rendered_scale <= 0.0 {
        return true;
    }
    let ratio = desired_scale / rendered_scale;
    ratio > RERASTER_UPPER_RATIO || ratio < RERASTER_LOWER_RATIO
}

pub(crate) fn is_empty_svg_content(content: &str) -> bool {
    content.trim().is_empty()
}

impl SvgPreviewView {
    pub fn new(
        mode: SvgPreviewMode,
        active_buffer: Entity<MultiBuffer>,
        workspace_handle: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let workspace_subscription = if mode == SvgPreviewMode::Follow
                && let Some(workspace) = workspace_handle.upgrade()
            {
                Some(Self::subscribe_to_workspace(workspace, window, cx))
            } else {
                None
            };

            let buffer = active_buffer.read_with(cx, |buffer, _cx| buffer.as_singleton());

            let subscription = buffer
                .as_ref()
                .map(|buffer| Self::create_buffer_subscription(buffer, window, cx));

            let default_background = SvgPreviewSettings::get_global(cx).default_background;

            let mut this = Self {
                focus_handle: cx.focus_handle(),
                workspace: workspace_handle,
                mode,
                buffer,
                load_state: SvgLoadState::Loading,
                content_revision: 0,
                zoom_level: 1.0,
                pan_offset: Point::default(),
                last_mouse_position: None,
                container_bounds: None,
                display_scale_factor: window.scale_factor().max(1.0),
                has_applied_initial_fit: false,
                background: default_background,
                pending_reraster_target: None,
                _refresh_task: Task::ready(()),
                _reraster_task: Task::ready(()),
                _buffer_subscription: subscription,
                _workspace_subscription: workspace_subscription,
            };
            this.render_image(window, cx);

            this
        })
    }

    fn is_dragging(&self) -> bool {
        self.last_mouse_position.is_some()
    }

    pub fn zoom_level(&self) -> f32 {
        self.zoom_level
    }

    pub fn pan_offset(&self) -> Point<Pixels> {
        self.pan_offset
    }

    pub fn background(&self) -> SvgPreviewBackground {
        self.background
    }

    pub fn intrinsic_size(&self) -> Option<(f32, f32)> {
        match &self.load_state {
            SvgLoadState::Loaded(loaded) => Some(loaded.intrinsic_size),
            _ => None,
        }
    }

    fn subscribe_to_workspace(
        workspace: Entity<Workspace>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            &workspace,
            window,
            move |this: &mut SvgPreviewView, workspace, event: &workspace::Event, window, cx| {
                if let workspace::Event::ActiveItemChanged = event {
                    let workspace = workspace.read(cx);
                    if let Some(active_item) = workspace.active_item(cx)
                        && let Some(buffer) = active_item.act_as::<MultiBuffer>(cx)
                        && Self::is_svg_file(&buffer, cx)
                    {
                        let Some(buffer) = buffer.read(cx).as_singleton() else {
                            return;
                        };
                        if this.buffer.as_ref() != Some(&buffer) {
                            this._buffer_subscription =
                                Some(Self::create_buffer_subscription(&buffer, window, cx));
                            this.buffer = Some(buffer);
                            this.has_applied_initial_fit = false;
                            this.zoom_level = 1.0;
                            this.pan_offset = Point::default();
                            this.render_image(window, cx);
                            cx.emit(SvgPreviewEvent::TitleChanged);
                            cx.notify();
                        }
                    } else if workspace
                        .active_item(cx)
                        .is_none_or(|item| item.item_id() != cx.entity_id())
                    {
                        this.buffer = None;
                        this._buffer_subscription = None;
                        this.set_load_state(SvgLoadState::Loading, window, cx);
                        cx.emit(SvgPreviewEvent::TitleChanged);
                    }
                }
            },
        )
    }

    fn render_image(&mut self, window: &Window, cx: &mut Context<Self>) {
        let Some(buffer) = self.buffer.as_ref() else {
            return;
        };

        self.content_revision = self.content_revision.wrapping_add(1);
        let revision = self.content_revision;
        let display_scale_factor = window.scale_factor().max(1.0);
        self.display_scale_factor = display_scale_factor;
        let current_zoom = self.zoom_level;
        let has_initial_fit = self.has_applied_initial_fit;
        let container_bounds = self.container_bounds;

        let renderer = cx.svg_renderer();
        let snapshot = buffer.read(cx).snapshot();

        let background_task = cx.background_spawn(async move {
            let text = snapshot.text();
            if is_empty_svg_content(&text) {
                return SvgLoadState::Empty;
            }

            let parsed = match renderer.parse_svg(text.as_bytes()) {
                Ok(parsed) => Arc::new(parsed),
                Err(error) => return SvgLoadState::Error(error.to_string().into()),
            };

            let baseline_image = match renderer.render_parsed(&parsed, SvgSize::ScaleFactor(1.0)) {
                Ok(image) => image,
                Err(error) => return SvgLoadState::Error(error.to_string().into()),
            };

            let baseline_size = baseline_image.size(0);
            let intrinsic_width =
                (i32::from(baseline_size.width) as f32 / SMOOTH_SVG_SCALE_FACTOR).max(1.0);
            let intrinsic_height =
                (i32::from(baseline_size.height) as f32 / SMOOTH_SVG_SCALE_FACTOR).max(1.0);
            let intrinsic_size = (intrinsic_width, intrinsic_height);

            let effective_zoom = if !has_initial_fit && let Some(bounds) = container_bounds {
                compute_fit_to_view_zoom(bounds, intrinsic_size, false)
            } else {
                current_zoom
            };

            let baseline_scale = effective_raster_scale(
                intrinsic_size,
                (
                    i32::from(baseline_size.width).max(1) as u32,
                    i32::from(baseline_size.height).max(1) as u32,
                ),
            );

            let (final_image, final_scale) = if needs_rerasterization(
                intrinsic_size,
                baseline_scale,
                effective_zoom,
                display_scale_factor,
            ) {
                let (target_width, target_height) = compute_target_raster_size(
                    intrinsic_size,
                    effective_zoom,
                    display_scale_factor,
                );
                let exact_size = size(
                    DevicePixels(target_width as i32),
                    DevicePixels(target_height as i32),
                );
                match renderer.render_parsed(&parsed, SvgSize::ExactSize(exact_size)) {
                    Ok(image) => {
                        let rendered_size = image.size(0);
                        let scale = effective_raster_scale(
                            intrinsic_size,
                            (
                                i32::from(rendered_size.width).max(1) as u32,
                                i32::from(rendered_size.height).max(1) as u32,
                            ),
                        );
                        (image, scale)
                    }
                    Err(_) => (baseline_image, baseline_scale),
                }
            } else {
                (baseline_image, baseline_scale)
            };

            SvgLoadState::Loaded(LoadedSvg {
                parsed,
                render_image: final_image,
                intrinsic_size,
                rendered_scale: final_scale,
                content_revision: revision,
            })
        });

        self.pending_reraster_target = None;
        self._reraster_task = Task::ready(());
        self._refresh_task = cx.spawn_in(window, async move |this, cx| {
            let next_state = background_task.await;

            this.update_in(cx, |view, window, cx| {
                if view.content_revision != revision {
                    if let SvgLoadState::Loaded(loaded) = next_state {
                        window.drop_image(loaded.render_image).log_err();
                    }
                    return;
                }
                if let SvgLoadState::Loaded(ref loaded) = next_state
                    && !view.has_applied_initial_fit
                    && let Some(bounds) = view.container_bounds
                {
                    view.zoom_level =
                        compute_fit_to_view_zoom(bounds, loaded.intrinsic_size, false);
                    view.pan_offset = Point::default();
                    view.has_applied_initial_fit = true;
                }
                view.set_load_state(next_state, window, cx);
            })
            .ok();
        });
    }

    fn schedule_rerasterization(
        &mut self,
        debounce: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let SvgLoadState::Loaded(loaded) = &self.load_state else {
            return;
        };

        let intrinsic_size = loaded.intrinsic_size;
        let display_scale_factor = window.scale_factor().max(1.0);
        self.display_scale_factor = display_scale_factor;

        if !needs_rerasterization(
            intrinsic_size,
            loaded.rendered_scale,
            self.zoom_level,
            display_scale_factor,
        ) {
            return;
        }

        let (target_width, target_height) =
            compute_target_raster_size(intrinsic_size, self.zoom_level, display_scale_factor);
        if self.pending_reraster_target == Some((target_width, target_height)) {
            return;
        }
        self.pending_reraster_target = Some((target_width, target_height));
        let parsed = loaded.parsed.clone();
        let revision = loaded.content_revision;
        let renderer = cx.svg_renderer();
        let background_executor = cx.background_executor().clone();

        self._reraster_task = cx.spawn_in(window, async move |this, cx| {
            if debounce {
                background_executor.timer(RERASTER_DEBOUNCE).await;
            }

            let rendered = background_executor
                .spawn(async move {
                    let exact_size = size(
                        DevicePixels(target_width as i32),
                        DevicePixels(target_height as i32),
                    );
                    renderer.render_parsed(&parsed, SvgSize::ExactSize(exact_size))
                })
                .await;

            let Ok(render_image) = rendered else {
                this.update(cx, |view, _| {
                    if view.pending_reraster_target == Some((target_width, target_height)) {
                        view.pending_reraster_target = None;
                    }
                })
                .ok();
                return;
            };

            let rendered_size = render_image.size(0);
            let new_scale = effective_raster_scale(
                intrinsic_size,
                (
                    i32::from(rendered_size.width).max(1) as u32,
                    i32::from(rendered_size.height).max(1) as u32,
                ),
            );

            this.update_in(cx, |view, window, cx| {
                if view.pending_reraster_target == Some((target_width, target_height)) {
                    view.pending_reraster_target = None;
                }
                if let SvgLoadState::Loaded(current) = &mut view.load_state
                    && current.content_revision == revision
                {
                    let previous_image = mem::replace(&mut current.render_image, render_image);
                    window.drop_image(previous_image).log_err();
                    current.rendered_scale = new_scale;
                    cx.notify();
                } else {
                    window.drop_image(render_image).log_err();
                }
            })
            .ok();
        });
    }

    fn set_load_state(
        &mut self,
        next_state: SvgLoadState,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let SvgLoadState::Loaded(previous) = mem::replace(&mut self.load_state, next_state) {
            window.drop_image(previous.render_image).log_err();
        }
        cx.notify();
    }

    pub fn open_for_project_path(
        project_path: ProjectPath,
        workspace: &mut Workspace,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let open_buffer = workspace
            .project()
            .update(cx, |project, cx| project.open_buffer(project_path, cx));

        cx.spawn_in(window, async move |workspace, cx| {
            let Some(buffer) = open_buffer
                .await
                .notify_workspace_async_err(workspace.clone(), cx)
            else {
                return;
            };

            workspace
                .update_in(cx, |workspace, window, cx| {
                    let buffer = cx.new(|cx| MultiBuffer::singleton(buffer, cx));
                    let pane = workspace.active_pane().clone();
                    Self::open_preview_in_pane(workspace, buffer, pane, window, cx);
                })
                .ok();
        })
        .detach();
    }

    fn find_existing_preview_item_index(
        pane: &Pane,
        buffer: &Entity<MultiBuffer>,
        cx: &App,
    ) -> Option<usize> {
        let buffer_id = buffer.read(cx).as_singleton()?.entity_id();
        pane.items_of_type::<SvgPreviewView>()
            .find(|view| {
                view.read(cx).mode == SvgPreviewMode::Default
                    && view
                        .read(cx)
                        .buffer
                        .as_ref()
                        .is_some_and(|buffer| buffer.entity_id() == buffer_id)
            })
            .and_then(|view| pane.index_for_item(&view))
    }

    fn find_existing_source_editor(
        pane: &Pane,
        buffer: &Entity<Buffer>,
        cx: &App,
    ) -> Option<(Entity<Editor>, usize)> {
        let buffer_id = buffer.entity_id();
        let editor = pane.items_of_type::<Editor>().find(|editor| {
            editor
                .read(cx)
                .buffer()
                .read(cx)
                .as_singleton()
                .is_some_and(|candidate| candidate.entity_id() == buffer_id)
        })?;
        let index = pane.index_for_item(&editor)?;
        Some((editor, index))
    }

    pub fn resolve_active_item_as_svg_buffer(
        workspace: &Workspace,
        cx: &mut Context<Workspace>,
    ) -> Option<Entity<MultiBuffer>> {
        workspace
            .active_item(cx)?
            .act_as::<MultiBuffer>(cx)
            .filter(|buffer| Self::is_svg_file(&buffer, cx))
    }

    fn create_svg_view(
        mode: SvgPreviewMode,
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<SvgPreviewView> {
        let workspace_handle = workspace.weak_handle();
        SvgPreviewView::new(mode, buffer, workspace_handle, window, cx)
    }

    fn create_buffer_subscription(
        buffer: &Entity<Buffer>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Subscription {
        cx.subscribe_in(
            buffer,
            window,
            move |this, _buffer, event: &BufferEvent, window, cx| match event {
                BufferEvent::Edited { .. } | BufferEvent::Saved | BufferEvent::Reloaded => {
                    this.render_image(window, cx);
                }
                BufferEvent::FileHandleChanged => {
                    this.render_image(window, cx);
                    cx.emit(SvgPreviewEvent::TitleChanged);
                }
                _ => {}
            },
        )
    }

    pub fn is_svg_path(path: &Path) -> bool {
        path.extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"))
    }

    pub fn is_svg_file(buffer: &Entity<MultiBuffer>, cx: &App) -> bool {
        buffer
            .read(cx)
            .as_singleton()
            .and_then(|buffer| buffer.read(cx).file())
            .is_some_and(|file| Self::is_svg_path(Path::new(file.file_name(cx))))
    }

    pub fn open_preview_in_pane(
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        Self::activate_or_add_preview(workspace, buffer, pane, true, true, window, cx);
    }

    pub fn open_preview_to_the_side_of_pane(
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        origin_pane: Entity<Pane>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) {
        let target_pane = workspace.adjacent_pane_of(&origin_pane, window, cx);
        Self::activate_or_add_preview(workspace, buffer, target_pane, false, false, window, cx);
    }

    fn activate_or_add_preview(
        workspace: &mut Workspace,
        buffer: Entity<MultiBuffer>,
        pane: Entity<Pane>,
        activate: bool,
        focus: bool,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<SvgPreviewView> {
        let existing_view_index =
            Self::find_existing_preview_item_index(pane.read(cx), &buffer, cx);
        let view = if let Some(existing_view_index) = existing_view_index {
            pane.update(cx, |pane, cx| {
                pane.activate_item(existing_view_index, activate, focus, window, cx);
                pane.item_for_index(existing_view_index)
                    .and_then(|item| item.downcast::<SvgPreviewView>())
            })
        } else {
            None
        };

        let view = match view {
            Some(existing) => existing,
            None => {
                let created =
                    Self::create_svg_view(SvgPreviewMode::Default, workspace, buffer, window, cx);
                pane.update(cx, |pane, cx| {
                    pane.add_item(Box::new(created.clone()), activate, focus, None, window, cx)
                });
                created
            }
        };
        cx.notify();
        view
    }

    pub fn register(workspace: &mut Workspace, window: &mut Window, cx: &mut Context<Workspace>) {
        cx.default_global::<SuppressedAutoPreviewBuffers>();
        let workspace_entity = cx.entity();
        cx.subscribe_in(
            &workspace_entity,
            window,
            |workspace, _, event: &workspace::Event, window, cx| {
                let workspace::Event::ItemAdded { item } = event else {
                    return;
                };
                if !SvgPreviewSettings::get_global(cx).open_svg_files_in_preview
                    || workspace.is_restoring()
                {
                    return;
                }
                let Some(editor) = item.downcast::<Editor>() else {
                    return;
                };
                let multi_buffer = editor.read(cx).buffer().clone();
                if !Self::is_svg_file(&multi_buffer, cx) {
                    return;
                }
                let Some(singleton_buffer) = multi_buffer.read(cx).as_singleton() else {
                    return;
                };
                if cx
                    .global_mut::<SuppressedAutoPreviewBuffers>()
                    .0
                    .remove(&singleton_buffer.entity_id())
                {
                    return;
                }
                let Some(pane) = workspace.pane_for_item_id(item.item_id()) else {
                    return;
                };
                let replaces_editor = !item.is_dirty(cx);
                let replaces_temporary_editor =
                    replaces_editor && pane.read(cx).is_active_preview_item(item.item_id());
                let activate = workspace.active_pane() == &pane
                    && pane
                        .read(cx)
                        .active_item()
                        .is_some_and(|active_item| active_item.item_id() == item.item_id());
                let focus = editor.focus_handle(cx).contains_focused(window, cx);
                let preview = Self::activate_or_add_preview(
                    workspace,
                    multi_buffer,
                    pane.clone(),
                    activate,
                    focus,
                    window,
                    cx,
                );
                if !replaces_editor {
                    return;
                }
                pane.update(cx, |pane, cx| {
                    if replaces_temporary_editor {
                        pane.replace_preview_item_id(preview.entity_id(), window, cx);
                    } else {
                        pane.remove_item(item.item_id(), false, false, window, cx);
                    }
                });
            },
        )
        .detach();

        workspace.register_action(move |workspace, _: &OpenPreview, window, cx| {
            if let Some(item) = workspace.item_for_action(window, cx)
                && let Some(buffer) = item.act_as::<MultiBuffer>(cx)
                && Self::is_svg_file(&buffer, cx)
                && let Some(pane) = workspace.pane_for_item_id(item.item_id())
            {
                Self::open_preview_in_pane(workspace, buffer, pane, window, cx);
            }
        });

        workspace.register_action(move |workspace, _: &OpenPreviewToTheSide, window, cx| {
            if let Some(buffer) = Self::resolve_active_item_as_svg_buffer(workspace, cx) {
                let pane = workspace.active_pane().clone();
                Self::open_preview_to_the_side_of_pane(workspace, buffer, pane, window, cx);
            }
        });

        workspace.register_action(move |workspace, _: &OpenFollowingPreview, window, cx| {
            if let Some(buffer) = Self::resolve_active_item_as_svg_buffer(workspace, cx)
                && Self::is_svg_file(&buffer, cx)
            {
                let view =
                    Self::create_svg_view(SvgPreviewMode::Follow, workspace, buffer, window, cx);
                workspace.active_pane().update(cx, |pane, cx| {
                    pane.add_item(Box::new(view), true, true, None, window, cx)
                });
                cx.notify();
            }
        });
    }

    pub fn zoom_in(&mut self, _: &ZoomIn, window: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom_level * ZOOM_STEP, None, false, window, cx);
    }

    pub fn zoom_out(&mut self, _: &ZoomOut, window: &mut Window, cx: &mut Context<Self>) {
        self.set_zoom(self.zoom_level / ZOOM_STEP, None, false, window, cx);
    }

    pub fn reset_zoom(&mut self, _: &ResetZoom, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_level = 1.0;
        self.pan_offset = Point::default();
        self.has_applied_initial_fit = true;
        self.schedule_rerasterization(false, window, cx);
        cx.notify();
    }

    pub fn zoom_to_actual_size(
        &mut self,
        _: &ZoomToActualSize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.reset_zoom(&ResetZoom, window, cx);
    }

    pub fn fit_to_view(&mut self, _: &FitToView, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((bounds, intrinsic_size)) = self.container_bounds.zip(self.intrinsic_size()) {
            self.zoom_level = compute_fit_to_view_zoom(bounds, intrinsic_size, true);
            self.pan_offset = Point::default();
            self.has_applied_initial_fit = true;
            self.schedule_rerasterization(false, window, cx);
            cx.notify();
        }
    }

    pub fn cycle_background(
        &mut self,
        _: &CycleBackground,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.background = cycle_background_mode(self.background);
        cx.notify();
    }

    pub fn set_background(&mut self, background: SvgPreviewBackground, cx: &mut Context<Self>) {
        if self.background != background {
            self.background = background;
            cx.notify();
        }
    }

    pub fn show_source(&mut self, _: &ShowSource, window: &mut Window, cx: &mut Context<Self>) {
        let Some(buffer) = self.buffer.clone() else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let preview_id = cx.entity_id();

        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                let Some(pane) = workspace.pane_for_item_id(preview_id) else {
                    return;
                };

                if let Some((_editor, existing_index)) =
                    Self::find_existing_source_editor(pane.read(cx), &buffer, cx)
                {
                    pane.update(cx, |pane, cx| {
                        pane.activate_item(existing_index, true, true, window, cx);
                    });
                } else {
                    let project = workspace.project().clone();
                    cx.default_global::<SuppressedAutoPreviewBuffers>()
                        .0
                        .insert(buffer.entity_id());
                    let editor =
                        cx.new(|cx| Editor::for_buffer(buffer.clone(), Some(project), window, cx));
                    workspace.add_item(
                        pane.clone(),
                        Box::new(editor),
                        None,
                        true,
                        true,
                        window,
                        cx,
                    );
                }

                pane.update(cx, |pane, cx| {
                    pane.close_item_by_id(preview_id, SaveIntent::Skip, window, cx)
                })
                .detach_and_log_err(cx);
            });
        });
    }

    pub fn open_source_to_the_side(
        &mut self,
        _: &OpenSourceToTheSide,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(buffer) = self.buffer.clone() else {
            return;
        };
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let preview_id = cx.entity_id();

        window.defer(cx, move |window, cx| {
            workspace.update(cx, |workspace, cx| {
                let Some(origin_pane) = workspace.pane_for_item_id(preview_id) else {
                    return;
                };
                let target_pane = workspace.adjacent_pane_of(&origin_pane, window, cx);
                if let Some((_editor, existing_index)) =
                    Self::find_existing_source_editor(target_pane.read(cx), &buffer, cx)
                {
                    target_pane.update(cx, |pane, cx| {
                        pane.activate_item(existing_index, true, true, window, cx);
                    });
                } else {
                    let project = workspace.project().clone();
                    cx.default_global::<SuppressedAutoPreviewBuffers>()
                        .0
                        .insert(buffer.entity_id());
                    let editor =
                        cx.new(|cx| Editor::for_buffer(buffer.clone(), Some(project), window, cx));
                    workspace.add_item(target_pane, Box::new(editor), None, true, true, window, cx);
                }
            });
        });
    }

    fn reveal_in_file_manager(
        &mut self,
        _: &RevealInFileManager,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(workspace) = self.workspace.upgrade() else {
            return;
        };
        let Some(abs_path) = self.abs_path(cx) else {
            return;
        };
        workspace.update(cx, |workspace, cx| {
            workspace
                .project()
                .update(cx, |project, cx| project.reveal_path(&abs_path, cx));
        });
    }

    fn abs_path(&self, cx: &App) -> Option<std::path::PathBuf> {
        let buffer = self.buffer.as_ref()?;
        let file = buffer.read(cx).file()?;
        file.as_local().map(|local| local.abs_path(cx))
    }

    fn set_zoom(
        &mut self,
        new_zoom: f32,
        zoom_center: Option<Point<Pixels>>,
        debounce_reraster: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let old_zoom = self.zoom_level;
        self.zoom_level = clamp_zoom(new_zoom);
        self.has_applied_initial_fit = true;

        if let Some((center, bounds)) = zoom_center.zip(self.container_bounds)
            && old_zoom > 0.0
        {
            let relative_center = point(
                center.x - bounds.origin.x - bounds.size.width / 2.0,
                center.y - bounds.origin.y - bounds.size.height / 2.0,
            );
            let mouse_offset_from_svg = relative_center - self.pan_offset;
            let zoom_ratio = self.zoom_level / old_zoom;
            self.pan_offset += mouse_offset_from_svg * (1.0 - zoom_ratio);
        }

        self.schedule_rerasterization(debounce_reraster, window, cx);
        cx.notify();
    }

    fn handle_scroll_wheel(
        &mut self,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.modifiers.control || event.modifiers.platform {
            let delta: f32 = match event.delta {
                ScrollDelta::Pixels(pixels) => pixels.y.into(),
                ScrollDelta::Lines(lines) => lines.y * SCROLL_LINE_MULTIPLIER,
            };
            let zoom_factor = if delta > 0.0 {
                1.0 + delta.abs() * 0.01
            } else {
                1.0 / (1.0 + delta.abs() * 0.01)
            };
            self.set_zoom(
                self.zoom_level * zoom_factor,
                Some(event.position),
                true,
                window,
                cx,
            );
        } else {
            let delta = match event.delta {
                ScrollDelta::Pixels(pixels) => pixels,
                ScrollDelta::Lines(lines) => lines.map(|delta| px(delta * SCROLL_LINE_MULTIPLIER)),
            };
            self.pan_offset += delta;
            cx.notify();
        }
    }

    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if event.button == MouseButton::Left || event.button == MouseButton::Middle {
            self.last_mouse_position = Some(event.position);
            cx.notify();
        }
    }

    fn handle_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.last_mouse_position = None;
        cx.notify();
    }

    fn handle_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.is_dragging() {
            if let Some(last_position) = self.last_mouse_position {
                let delta = event.position - last_position;
                self.pan_offset += delta;
            }
            self.last_mouse_position = Some(event.position);
            cx.notify();
        }
    }

    fn handle_pinch(&mut self, event: &PinchEvent, window: &mut Window, cx: &mut Context<Self>) {
        let zoom_factor = 1.0 + event.delta;
        self.set_zoom(
            self.zoom_level * zoom_factor,
            Some(event.position),
            true,
            window,
            cx,
        );
    }

    fn render_error_state(
        &self,
        title: &'static str,
        detail: SharedString,
        is_error: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let icon_color = if is_error { Color::Error } else { Color::Muted };

        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .p_6()
            .child(
                v_flex()
                    .max_w(px(480.0))
                    .gap_3()
                    .p_5()
                    .rounded_md()
                    .border_1()
                    .border_color(cx.theme().colors().border)
                    .bg(cx.theme().colors().surface_background)
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(
                                Icon::new(if is_error {
                                    IconName::Warning
                                } else {
                                    IconName::Image
                                })
                                .color(icon_color),
                            )
                            .child(Label::new(title).weight(gpui::FontWeight::SEMIBOLD)),
                    )
                    .child(
                        div()
                            .p_2()
                            .rounded_sm()
                            .bg(cx.theme().colors().editor_background)
                            .child(
                                Label::new(detail)
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                            ),
                    )
                    .when(self.buffer.is_some(), |this| {
                        this.child(
                            h_flex()
                                .gap_2()
                                .pt_1()
                                .child(
                                    Button::new("svg-error-show-source", "Show XML Source")
                                        .start_icon(Icon::new(IconName::Code).size(IconSize::Small))
                                        .style(ButtonStyle::Filled)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.show_source(&ShowSource, window, cx);
                                        })),
                                )
                                .child(
                                    Button::new("svg-error-split-source", "Split XML Source")
                                        .start_icon(
                                            Icon::new(IconName::Split).size(IconSize::Small),
                                        )
                                        .style(ButtonStyle::Subtle)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.open_source_to_the_side(
                                                &OpenSourceToTheSide,
                                                window,
                                                cx,
                                            );
                                        })),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }
}

struct SvgContentElement {
    svg_view: Entity<SvgPreviewView>,
}

impl SvgContentElement {
    fn new(svg_view: Entity<SvgPreviewView>) -> Self {
        Self { svg_view }
    }
}

impl Element for SvgContentElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<(AnyElement, bool)>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        (
            window.request_layout(
                Style {
                    size: size(relative(1.).into(), relative(1.).into()),
                    ..Default::default()
                },
                [],
                cx,
            ),
            (),
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let display_scale_factor = window.scale_factor().max(1.0);
        let border_color = cx.theme().colors().border;
        let checkerboard_color = cx.theme().colors().panel_background;

        let (render_image, intrinsic_size, zoom_level, pan_offset, background, is_dragging) =
            self.svg_view.update(cx, |view, cx| {
                view.container_bounds = Some(bounds);

                let loaded = match &view.load_state {
                    SvgLoadState::Loaded(loaded) => Some((
                        loaded.render_image.clone(),
                        loaded.intrinsic_size,
                        loaded.rendered_scale,
                    )),
                    _ => None,
                };

                if let Some((render_image, intrinsic_size, rendered_scale)) = loaded {
                    if !view.has_applied_initial_fit {
                        view.zoom_level = compute_fit_to_view_zoom(bounds, intrinsic_size, false);
                        view.pan_offset = Point::default();
                        view.has_applied_initial_fit = true;
                    }

                    if (view.display_scale_factor - display_scale_factor).abs() > f32::EPSILON
                        || needs_rerasterization(
                            intrinsic_size,
                            rendered_scale,
                            view.zoom_level,
                            display_scale_factor,
                        )
                    {
                        view.display_scale_factor = display_scale_factor;
                        view.schedule_rerasterization(true, window, cx);
                    }

                    (
                        Some(render_image),
                        intrinsic_size,
                        view.zoom_level,
                        view.pan_offset,
                        view.background,
                        view.is_dragging(),
                    )
                } else {
                    (
                        None,
                        (0.0, 0.0),
                        view.zoom_level,
                        view.pan_offset,
                        view.background,
                        view.is_dragging(),
                    )
                }
            });

        let render_image = render_image?;
        let scaled_width = px(intrinsic_size.0 * zoom_level);
        let scaled_height = px(intrinsic_size.1 * zoom_level);
        let left = bounds.size.width / 2.0 - scaled_width / 2.0 + pan_offset.x;
        let top = bounds.size.height / 2.0 - scaled_height / 2.0 + pan_offset.y;

        let background_layer = match background {
            SvgPreviewBackground::Checkerboard => {
                let square_size = (CHECKERBOARD_BASE_SQUARE_SIZE * zoom_level).clamp(8.0, 48.0);
                div()
                    .size_full()
                    .bg(checkerboard(checkerboard_color, square_size))
            }
            SvgPreviewBackground::Light => div().size_full().bg(rgb(0xffffff)),
            SvgPreviewBackground::Dark => div().size_full().bg(rgb(0x18181b)),
        };

        let mut content = div()
            .relative()
            .size_full()
            .child(
                div()
                    .absolute()
                    .left(left)
                    .top(top)
                    .w(scaled_width)
                    .h(scaled_height)
                    .child(
                        div()
                            .size_full()
                            .absolute()
                            .top_0()
                            .left_0()
                            .child(background_layer)
                            .border_1()
                            .border_color(border_color),
                    )
                    .child(
                        img(render_image)
                            .id(("svg-preview-image", self.svg_view.entity_id()))
                            .size_full()
                            .with_fallback(|| {
                                h_flex()
                                    .p_4()
                                    .gap_2()
                                    .child(Icon::new(IconName::Warning))
                                    .child("Failed to render SVG image")
                                    .into_any_element()
                            }),
                    ),
            )
            .into_any_element();

        content.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
        Some((content, is_dragging))
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some((mut element, is_dragging)) = prepaint.take() else {
            return;
        };

        if is_dragging {
            let svg_view = self.svg_view.downgrade();
            window.on_mouse_event(move |_event: &MouseUpEvent, phase, _window, cx| {
                if phase == DispatchPhase::Bubble
                    && let Some(entity) = svg_view.upgrade()
                {
                    entity.update(cx, |this, cx| {
                        this.last_mouse_position = None;
                        cx.notify();
                    });
                }
            });
        }

        element.paint(window, cx);
    }
}

impl Render for SvgPreviewView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("SvgPreview")
            .key_context("SvgPreview")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(Self::zoom_in))
            .on_action(cx.listener(Self::zoom_out))
            .on_action(cx.listener(Self::reset_zoom))
            .on_action(cx.listener(Self::zoom_to_actual_size))
            .on_action(cx.listener(Self::fit_to_view))
            .on_action(cx.listener(Self::cycle_background))
            .on_action(cx.listener(Self::show_source))
            .on_action(cx.listener(Self::open_source_to_the_side))
            .on_action(cx.listener(Self::reveal_in_file_manager))
            .size_full()
            .relative()
            .bg(cx.theme().colors().editor_background)
            .child(if self.buffer.is_none() {
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .child(Label::new("No SVG file selected").color(Color::Muted))
                    .into_any_element()
            } else {
                match &self.load_state {
                    SvgLoadState::Loaded(_) => div()
                        .id("svg-canvas-container")
                        .size_full()
                        .overflow_hidden()
                        .cursor(if self.is_dragging() {
                            CursorStyle::ClosedHand
                        } else {
                            CursorStyle::OpenHand
                        })
                        .on_scroll(cx.listener(Self::handle_scroll_wheel))
                        .on_pinch(cx.listener(Self::handle_pinch))
                        .on_mouse_down(MouseButton::Left, cx.listener(Self::handle_mouse_down))
                        .on_mouse_down(MouseButton::Middle, cx.listener(Self::handle_mouse_down))
                        .on_mouse_up(MouseButton::Left, cx.listener(Self::handle_mouse_up))
                        .on_mouse_up(MouseButton::Middle, cx.listener(Self::handle_mouse_up))
                        .on_mouse_move(cx.listener(Self::handle_mouse_move))
                        .child(SvgContentElement::new(cx.entity()))
                        .into_any_element(),
                    SvgLoadState::Empty => self.render_error_state(
                        "Empty SVG file",
                        "Add <svg> markup to render a vector preview.".into(),
                        false,
                        cx,
                    ),
                    SvgLoadState::Error(error) => {
                        self.render_error_state("Unable to render SVG", error.clone(), true, cx)
                    }
                    SvgLoadState::Loading => v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .p_4()
                        .child(Label::new("Rendering SVG...").color(Color::Muted))
                        .into_any_element(),
                }
            })
    }
}

impl Focusable for SvgPreviewView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<SvgPreviewEvent> for SvgPreviewView {}

impl Item for SvgPreviewView {
    type Event = SvgPreviewEvent;

    fn tab_icon(&self, _window: &Window, cx: &App) -> Option<Icon> {
        self.buffer
            .as_ref()
            .and_then(|buffer| buffer.read(cx).file())
            .and_then(|file| FileIcons::get_icon(file.path().as_std_path(), cx))
            .map(Icon::from_path)
            .or_else(|| Some(Icon::new(IconName::Image)))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let abs_path = self.abs_path(cx)?;
        Some(abs_path.compact().to_string_lossy().into_owned().into())
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.buffer
            .as_ref()
            .and_then(|buffer| buffer.read(cx).file())
            .map(|file| format!("Preview {}", file.file_name(cx)).into())
            .unwrap_or_else(|| "SVG Preview".into())
    }

    fn breadcrumb_location(&self, cx: &App) -> ToolbarItemLocation {
        if EditorSettings::get_global(cx).toolbar.breadcrumbs && self.buffer.is_some() {
            ToolbarItemLocation::PrimaryLeft
        } else {
            ToolbarItemLocation::Hidden
        }
    }

    fn breadcrumbs(&self, cx: &App) -> Option<(Vec<HighlightedText>, Option<Font>)> {
        let buffer = self.buffer.as_ref()?;
        let file = buffer.read(cx).file()?;
        let text = if let Some(workspace) = self.workspace.upgrade() {
            let project = workspace.read(cx).project().read(cx);
            let mut path = file.path().to_rel_path_buf();
            if project.visible_worktrees(cx).count() > 1
                && let Some(worktree) = project.worktree_for_id(file.worktree_id(cx), cx)
            {
                path = worktree.read(cx).root_name().join(&path);
            }
            path.display(project.path_style(cx)).to_string()
        } else {
            file.file_name(cx).to_string()
        };
        let font = ThemeSettings::get_global(cx).buffer_font.clone();

        Some((
            vec![HighlightedText {
                text: text.into(),
                highlights: vec![],
            }],
            Some(font),
        ))
    }

    fn tab_extra_context_menu_actions(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Vec<(SharedString, Box<dyn Action>)> {
        vec![
            ("Show XML Source".into(), Box::new(ShowSource)),
            (
                "Open XML Source to the Side".into(),
                Box::new(OpenSourceToTheSide),
            ),
        ]
    }

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _workspace_id: Option<WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>>
    where
        Self: Sized,
    {
        let Some(buffer) = self.buffer.clone() else {
            return Task::ready(None);
        };
        let workspace = self.workspace.clone();
        let mode = self.mode;
        let zoom_level = self.zoom_level;
        let pan_offset = self.pan_offset;
        let background = self.background;
        let has_applied_initial_fit = self.has_applied_initial_fit;

        let cloned = cx.new(|cx| {
            let workspace_subscription = if mode == SvgPreviewMode::Follow
                && let Some(workspace_entity) = workspace.upgrade()
            {
                Some(Self::subscribe_to_workspace(workspace_entity, window, cx))
            } else {
                None
            };
            let buffer_subscription = Some(Self::create_buffer_subscription(&buffer, window, cx));
            let mut view = Self {
                focus_handle: cx.focus_handle(),
                workspace,
                mode,
                buffer: Some(buffer),
                load_state: SvgLoadState::Loading,
                content_revision: 0,
                zoom_level,
                pan_offset,
                last_mouse_position: None,
                container_bounds: None,
                display_scale_factor: window.scale_factor().max(1.0),
                has_applied_initial_fit,
                background,
                pending_reraster_target: None,
                _refresh_task: Task::ready(()),
                _reraster_task: Task::ready(()),
                _buffer_subscription: buffer_subscription,
                _workspace_subscription: workspace_subscription,
            };
            view.render_image(window, cx);
            view
        });

        Task::ready(Some(cloned))
    }

    fn has_deleted_file(&self, cx: &App) -> bool {
        self.buffer
            .as_ref()
            .and_then(|buffer| buffer.read(cx).file())
            .is_some_and(|file| file.disk_state().is_deleted())
    }

    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }

    fn telemetry_event_text(&self) -> Option<&'static str> {
        Some("svg preview: open")
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        match event {
            SvgPreviewEvent::TitleChanged => {
                f(ItemEvent::UpdateTab);
                f(ItemEvent::UpdateBreadcrumbs);
            }
        }
    }
}

pub struct SvgPreviewToolbarControls {
    svg_view: Option<WeakEntity<SvgPreviewView>>,
    _subscription: Option<Subscription>,
    zoom_editor: Option<Entity<Editor>>,
    _zoom_subscription: Option<Subscription>,
}

impl Default for SvgPreviewToolbarControls {
    fn default() -> Self {
        Self::new()
    }
}

impl SvgPreviewToolbarControls {
    pub fn new() -> Self {
        Self {
            svg_view: None,
            _subscription: None,
            zoom_editor: None,
            _zoom_subscription: None,
        }
    }

    fn start_editing_zoom(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(svg_view) = self.svg_view.as_ref().and_then(|view| view.upgrade()) else {
            return;
        };
        let zoom_level = svg_view.read(cx).zoom_level;
        let zoom_percentage = (zoom_level * 100.0).round() as i32;

        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(zoom_percentage.to_string(), window, cx);
            editor.set_text_style_refinement(gpui::TextStyleRefinement {
                color: Some(cx.theme().colors().text),
                text_align: Some(gpui::TextAlign::Center),
                font_size: Some(TextSize::Small.rems(cx).into()),
                ..Default::default()
            });
            editor.select_all(&SelectAll, window, cx);
            editor
        });

        let subscription = cx.subscribe_in(&editor, window, {
            move |this, editor, event, window, cx| match event {
                EditorEvent::Blurred => this.commit_edit(window, cx),
                EditorEvent::Edited { .. } => {
                    let text = editor.read(cx).text(cx);
                    let sanitized = text
                        .chars()
                        .filter(|character| character.is_ascii_digit())
                        .take(ZOOM_EDITOR_MAX_DIGITS)
                        .collect::<String>();
                    if sanitized != text {
                        editor.update(cx, |editor, cx| editor.set_text(sanitized, window, cx));
                    }
                    cx.notify();
                }
                _ => {}
            }
        });

        editor.focus_handle(cx).focus(window, cx);

        self.zoom_editor = Some(editor);
        self._zoom_subscription = Some(subscription);
        cx.notify();
    }

    fn commit_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.zoom_editor.as_ref() else {
            self.cancel_edit(cx);
            return;
        };

        let input = editor.read(cx).text(cx);
        let parsed = input.trim().parse::<u32>().ok().filter(|value| *value > 0);

        let Some(parsed) = parsed else {
            self.cancel_edit(cx);
            return;
        };

        self._zoom_subscription = None;
        self.zoom_editor = None;

        let new_zoom = clamp_zoom(parsed as f32 / 100.0);
        if let Some(svg_view) = self.svg_view.as_ref().and_then(|view| view.upgrade()) {
            svg_view.update(cx, |view, cx| {
                view.set_zoom(new_zoom, None, false, window, cx);
            });
        }

        cx.notify();
    }

    fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        self.zoom_editor = None;
        self._zoom_subscription = None;
        cx.notify();
    }

    fn background_label(background: SvgPreviewBackground) -> &'static str {
        match background {
            SvgPreviewBackground::Checkerboard => "Checker",
            SvgPreviewBackground::Light => "Light",
            SvgPreviewBackground::Dark => "Dark",
        }
    }

    fn background_swatch(background: SvgPreviewBackground, cx: &App) -> AnyElement {
        let border_color = cx.theme().colors().border;
        let swatch = div()
            .size(px(12.0))
            .rounded(px(2.0))
            .border_1()
            .border_color(border_color);

        match background {
            SvgPreviewBackground::Checkerboard => swatch
                .bg(checkerboard(cx.theme().colors().panel_background, 6.0))
                .into_any_element(),
            SvgPreviewBackground::Light => swatch.bg(rgb(0xffffff)).into_any_element(),
            SvgPreviewBackground::Dark => swatch.bg(rgb(0x18181b)).into_any_element(),
        }
    }
}

impl Render for SvgPreviewToolbarControls {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(svg_view) = self.svg_view.as_ref().and_then(|view| view.upgrade()) else {
            return div().into_any_element();
        };

        let view_state = svg_view.read(cx);
        let zoom_level = view_state.zoom_level;
        let background = view_state.background;
        let intrinsic_size = view_state.intrinsic_size();
        let has_buffer = view_state.buffer.is_some();

        h_flex()
            .gap_1()
            .items_center()
            .when_some(intrinsic_size, |this, (width, height)| {
                let dimensions = format!("{}×{}", width.round() as u32, height.round() as u32);
                this.child(
                    div().px_1().child(
                        Label::new(dimensions)
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    ),
                )
            })
            .child(
                div()
                    .id("svg-background-toggle")
                    .px_1p5()
                    .py_0p5()
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|style| style.bg(cx.theme().colors().element_hover))
                    .tooltip(move |_window, cx| {
                        Tooltip::for_action(
                            format!(
                                "Background: {} (click to cycle)",
                                Self::background_label(background)
                            ),
                            &CycleBackground,
                            cx,
                        )
                    })
                    .on_click({
                        let svg_view = svg_view.downgrade();
                        move |_, window, cx| {
                            if let Some(view) = svg_view.upgrade() {
                                view.update(cx, |this, cx| {
                                    this.cycle_background(&CycleBackground, window, cx);
                                });
                            }
                        }
                    })
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(Self::background_swatch(background, cx))
                            .child(
                                Label::new(Self::background_label(background))
                                    .size(LabelSize::Small),
                            ),
                    ),
            )
            .child(
                IconButton::new("svg-zoom-out", IconName::Dash)
                    .icon_size(IconSize::Small)
                    .tooltip(|_window, cx| Tooltip::for_action("Zoom Out", &ZoomOut, cx))
                    .on_click({
                        let svg_view = svg_view.downgrade();
                        move |_, window, cx| {
                            if let Some(view) = svg_view.upgrade() {
                                view.update(cx, |this, cx| {
                                    this.zoom_out(&ZoomOut, window, cx);
                                });
                            }
                        }
                    }),
            )
            .child(if let Some(editor) = self.zoom_editor.as_ref() {
                let editor_width = px((editor
                    .read(cx)
                    .text(cx)
                    .chars()
                    .count()
                    .clamp(ZOOM_EDITOR_MIN_DIGITS, ZOOM_EDITOR_MAX_DIGITS)
                    as f32
                    * ZOOM_EDITOR_APPROX_CHAR_WIDTH)
                    + ZOOM_EDITOR_HORIZONTAL_PADDING);

                h_flex()
                    .w(editor_width)
                    .capture_key_down(|event, _window, cx| {
                        if event.keystroke.modifiers.control || event.keystroke.modifiers.platform {
                            return;
                        }
                        if let Some(text) = event.keystroke.key_char.as_deref()
                            && !text.chars().all(|character| character.is_ascii_digit())
                        {
                            cx.stop_propagation();
                        }
                    })
                    .child(editor.clone())
                    .on_action::<menu::Confirm>(move |_: &menu::Confirm, window, cx| {
                        window.blur(cx);
                    })
                    .on_action(cx.listener(|this, _: &menu::Cancel, _, cx| {
                        this.cancel_edit(cx);
                    }))
                    .into_any_element()
            } else {
                let zoom_percentage = format!("{}%", (zoom_level * 100.0).round() as i32);
                h_flex()
                    .px_1()
                    .cursor_pointer()
                    .child(Label::new(zoom_percentage).size(LabelSize::Small))
                    .id("svg-zoom-label")
                    .tooltip(|_window, cx| {
                        Tooltip::with_meta(
                            "Edit Zoom",
                            Some(&ResetZoom),
                            "Right-click to reset to 100%.",
                            cx,
                        )
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.start_editing_zoom(window, cx);
                    }))
                    .on_mouse_down(MouseButton::Right, {
                        let svg_view = svg_view.downgrade();
                        move |_, window, cx| {
                            if let Some(view) = svg_view.upgrade() {
                                view.update(cx, |this, cx| {
                                    this.reset_zoom(&ResetZoom, window, cx);
                                });
                            }
                        }
                    })
                    .into_any_element()
            })
            .child(
                IconButton::new("svg-zoom-in", IconName::Plus)
                    .icon_size(IconSize::Small)
                    .tooltip(|_window, cx| Tooltip::for_action("Zoom In", &ZoomIn, cx))
                    .on_click({
                        let svg_view = svg_view.downgrade();
                        move |_, window, cx| {
                            if let Some(view) = svg_view.upgrade() {
                                view.update(cx, |this, cx| {
                                    this.zoom_in(&ZoomIn, window, cx);
                                });
                            }
                        }
                    }),
            )
            .child(
                IconButton::new("svg-fit-to-view", IconName::Maximize)
                    .icon_size(IconSize::Small)
                    .tooltip(|_window, cx| Tooltip::for_action("Fit to Pane", &FitToView, cx))
                    .on_click({
                        let svg_view = svg_view.downgrade();
                        move |_, window, cx| {
                            if let Some(view) = svg_view.upgrade() {
                                view.update(cx, |this, cx| {
                                    this.fit_to_view(&FitToView, window, cx);
                                });
                            }
                        }
                    }),
            )
            .child(
                IconButton::new("svg-reset-zoom", IconName::RotateCcw)
                    .icon_size(IconSize::Small)
                    .tooltip(|_window, cx| Tooltip::for_action("Reset Zoom (100%)", &ResetZoom, cx))
                    .on_click({
                        let svg_view = svg_view.downgrade();
                        move |_, window, cx| {
                            if let Some(view) = svg_view.upgrade() {
                                view.update(cx, |this, cx| {
                                    this.reset_zoom(&ResetZoom, window, cx);
                                });
                            }
                        }
                    }),
            )
            .when(has_buffer, |this| {
                this.child(
                    IconButton::new("svg-split-source", IconName::Split)
                        .icon_size(IconSize::Small)
                        .tooltip(|_window, cx| {
                            Tooltip::for_action(
                                "Open XML Source to the Side",
                                &OpenSourceToTheSide,
                                cx,
                            )
                        })
                        .on_click({
                            let svg_view = svg_view.downgrade();
                            move |_, window, cx| {
                                if let Some(view) = svg_view.upgrade() {
                                    view.update(cx, |this, cx| {
                                        this.open_source_to_the_side(
                                            &OpenSourceToTheSide,
                                            window,
                                            cx,
                                        );
                                    });
                                }
                            }
                        }),
                )
                .child(
                    IconButton::new("svg-show-source", IconName::Code)
                        .icon_size(IconSize::Small)
                        .tooltip(|_window, cx| {
                            Tooltip::for_action("Show XML Source", &ShowSource, cx)
                        })
                        .on_click({
                            let svg_view = svg_view.downgrade();
                            move |_, window, cx| {
                                if let Some(view) = svg_view.upgrade() {
                                    view.update(cx, |this, cx| {
                                        this.show_source(&ShowSource, window, cx);
                                    });
                                }
                            }
                        }),
                )
            })
            .into_any_element()
    }
}

impl EventEmitter<ToolbarItemEvent> for SvgPreviewToolbarControls {}

impl ToolbarItemView for SvgPreviewToolbarControls {
    fn set_active_pane_item(
        &mut self,
        active_pane_item: Option<&dyn ItemHandle>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ToolbarItemLocation {
        self.svg_view = None;
        self._subscription = None;
        self.zoom_editor = None;
        self._zoom_subscription = None;

        if let Some(item) = active_pane_item.and_then(|item| item.downcast::<SvgPreviewView>()) {
            self._subscription = Some(cx.observe(&item, |_, _, cx| {
                cx.notify();
            }));
            self.svg_view = Some(item.downgrade());
            cx.notify();
            return ToolbarItemLocation::PrimaryRight;
        }

        ToolbarItemLocation::Hidden
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs::{FakeFs, Fs as _};
    use gpui::{TestAppContext, UpdateGlobal as _, VisualTestContext, WindowHandle};
    use project::Project;
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use util::rel_path::rel_path;
    use workspace::MultiWorkspace;

    const SAMPLE_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100" viewBox="0 0 200 100"><rect width="200" height="100" fill="red"/></svg>"#;
    const UPDATED_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="200" viewBox="0 0 400 200"><circle cx="200" cy="100" r="80" fill="blue"/></svg>"#;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            crate::init(cx);
        });
    }

    async fn svg_workspace(
        cx: &mut TestAppContext,
        files: serde_json::Value,
    ) -> (
        Arc<FakeFs>,
        Entity<Project>,
        Entity<Workspace>,
        WindowHandle<MultiWorkspace>,
    ) {
        init_test(cx);
        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), files).await;
        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let multi_workspace =
            cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
        let workspace = multi_workspace
            .update(cx, |multi_workspace, _, _| {
                multi_workspace.workspace().clone()
            })
            .expect("test workspace should exist");
        (fs, project, workspace, multi_workspace)
    }

    fn test_project_path(project: &Entity<Project>, relative_path: &str, cx: &App) -> ProjectPath {
        let worktree_id = project
            .read(cx)
            .worktrees(cx)
            .next()
            .expect("test project should have a worktree")
            .read(cx)
            .id();
        ProjectPath {
            worktree_id,
            path: rel_path(relative_path).into(),
        }
    }

    fn set_auto_preview_enabled(cx: &mut App, enabled: bool) {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .svg_preview
                    .get_or_insert_default()
                    .open_svg_files_in_preview = Some(enabled);
            });
        });
    }

    #[test]
    fn test_clamp_zoom_bounds_and_non_finite() {
        assert_eq!(clamp_zoom(0.01), MIN_ZOOM);
        assert_eq!(clamp_zoom(50.0), MAX_ZOOM);
        assert_eq!(clamp_zoom(1.5), 1.5);
        assert_eq!(clamp_zoom(f32::NAN), 1.0);
        assert_eq!(clamp_zoom(f32::INFINITY), 1.0);
    }

    #[test]
    fn test_fit_to_view_zoom_downscale_and_upscale() {
        let viewport = Bounds::from_corners(point(px(0.0), px(0.0)), point(px(448.0), px(248.0)));
        // Available viewport after 24px padding on each side is 400 x 200.
        assert!((compute_fit_to_view_zoom(viewport, (800.0, 400.0), false) - 0.5).abs() < 1e-4);
        assert!((compute_fit_to_view_zoom(viewport, (100.0, 50.0), false) - 1.0).abs() < 1e-4);
        assert!((compute_fit_to_view_zoom(viewport, (100.0, 50.0), true) - 4.0).abs() < 1e-4);
    }

    #[test]
    fn test_target_raster_size_hidpi_and_cap_preserves_aspect_ratio() {
        assert_eq!(
            compute_target_raster_size((200.0, 100.0), 1.0, 2.0),
            (400, 200)
        );
        assert_eq!(
            compute_target_raster_size((200.0, 100.0), 3.0, 2.0),
            (1200, 600)
        );
        assert_eq!(
            compute_target_raster_size((2000.0, 1000.0), 4.0, 2.0),
            (MAX_RASTER_DIMENSION, MAX_RASTER_DIMENSION / 2)
        );
    }

    #[test]
    fn test_needs_rerasterization_thresholds_and_cap() {
        assert!(!needs_rerasterization((200.0, 100.0), 2.0, 1.0, 2.0));
        assert!(needs_rerasterization((200.0, 100.0), 2.0, 2.0, 2.0));
        assert!(needs_rerasterization((200.0, 100.0), 4.0, 1.0, 1.0));
        // Already at MAX_RASTER_DIMENSION cap: further zooming should not churn re-rasterization.
        let capped_scale = MAX_RASTER_DIMENSION as f32 / 2000.0;
        assert!(!needs_rerasterization(
            (2000.0, 1000.0),
            capped_scale,
            10.0,
            2.0
        ));
    }

    #[test]
    fn test_cycle_background_mode_sequence() {
        assert_eq!(
            cycle_background_mode(SvgPreviewBackground::Checkerboard),
            SvgPreviewBackground::Light
        );
        assert_eq!(
            cycle_background_mode(SvgPreviewBackground::Light),
            SvgPreviewBackground::Dark
        );
        assert_eq!(
            cycle_background_mode(SvgPreviewBackground::Dark),
            SvgPreviewBackground::Checkerboard
        );
    }

    #[test]
    fn test_is_svg_path_and_empty_detection() {
        assert!(SvgPreviewView::is_svg_path(Path::new("figure.svg")));
        assert!(SvgPreviewView::is_svg_path(Path::new("PLOT.SVG")));
        assert!(!SvgPreviewView::is_svg_path(Path::new("figure.png")));
        assert!(is_empty_svg_content(""));
        assert!(is_empty_svg_content("   \n\t  "));
        assert!(!is_empty_svg_content(SAMPLE_SVG));
    }

    #[gpui::test]
    async fn test_renders_valid_svg_with_intrinsic_dimensions(cx: &mut TestAppContext) {
        let (_fs, project, workspace, multi_workspace) = svg_workspace(
            cx,
            json!({
                "diagram.svg": SAMPLE_SVG,
            }),
        )
        .await;

        let open_task = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_path(
                        test_project_path(&project, "diagram.svg", cx),
                        None,
                        true,
                        window,
                        cx,
                    )
                })
            })
            .expect("window update should succeed");
        open_task.await.expect("svg file should open");
        cx.run_until_parked();

        let preview = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<SvgPreviewView>(cx)
                .expect("opening .svg should activate SvgPreviewView")
        });

        let intrinsic_size = preview.read_with(cx, |view, _| view.intrinsic_size());
        assert_eq!(intrinsic_size, Some((200.0, 100.0)));
    }

    #[gpui::test]
    async fn test_empty_and_malformed_svg_show_graceful_error_and_recover(cx: &mut TestAppContext) {
        let (_fs, project, workspace, multi_workspace) = svg_workspace(
            cx,
            json!({
                "broken.svg": "   ",
            }),
        )
        .await;

        let open_task = multi_workspace
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_path(
                        test_project_path(&project, "broken.svg", cx),
                        None,
                        true,
                        window,
                        cx,
                    )
                })
            })
            .expect("window update should succeed");
        open_task.await.expect("empty svg should open");
        cx.run_until_parked();

        let preview = workspace.read_with(cx, |workspace, cx| {
            workspace
                .active_item_as::<SvgPreviewView>(cx)
                .expect("SvgPreviewView should be active")
        });

        preview.read_with(cx, |view, _| {
            assert!(matches!(view.load_state, SvgLoadState::Empty));
        });

        let buffer = preview.read_with(cx, |view, _| {
            view.buffer.clone().expect("preview should hold buffer")
        });

        buffer.update(cx, |buffer, cx| {
            buffer.set_text("<svg><unclosed", cx);
        });
        cx.run_until_parked();

        preview.read_with(cx, |view, _| {
            assert!(matches!(view.load_state, SvgLoadState::Error(_)));
        });

        buffer.update(cx, |buffer, cx| {
            buffer.set_text(SAMPLE_SVG, cx);
        });
        cx.run_until_parked();

        preview.read_with(cx, |view, _| {
            assert!(matches!(view.load_state, SvgLoadState::Loaded(_)));
            assert_eq!(view.intrinsic_size(), Some((200.0, 100.0)));
        });
    }

    #[gpui::test]
    async fn test_zoom_fit_reset_background_and_rerasterization(cx: &mut TestAppContext) {
        let (_fs, project, workspace, multi_workspace) = svg_workspace(
            cx,
            json!({
                "figure.svg": SAMPLE_SVG,
            }),
        )
        .await;

        let visual_cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let open_task = workspace.update_in(visual_cx, |workspace, window, cx| {
            workspace.open_path(
                test_project_path(&project, "figure.svg", cx),
                None,
                true,
                window,
                cx,
            )
        });
        open_task.await.expect("figure.svg should open");
        visual_cx.run_until_parked();

        let preview = workspace.read_with(visual_cx, |workspace, cx| {
            workspace
                .active_item_as::<SvgPreviewView>(cx)
                .expect("SvgPreviewView should be active")
        });

        preview.update_in(visual_cx, |view, window, cx| {
            for _ in 0..6 {
                view.zoom_in(&ZoomIn, window, cx);
            }
        });
        visual_cx.run_until_parked();

        let zoomed_level = preview.read_with(visual_cx, |view, _| view.zoom_level());
        assert!(zoomed_level > 2.5);
        let rendered_scale = preview.read_with(visual_cx, |view, _| match &view.load_state {
            SvgLoadState::Loaded(loaded) => loaded.rendered_scale,
            _ => 0.0,
        });
        assert!(
            rendered_scale > 2.5,
            "zooming in past baseline supersampling should trigger vector re-rasterization (got rendered_scale={rendered_scale})"
        );

        preview.update_in(visual_cx, |view, window, cx| {
            view.zoom_out(&ZoomOut, window, cx);
        });
        visual_cx.run_until_parked();
        assert!(preview.read_with(visual_cx, |view, _| view.zoom_level()) < zoomed_level);

        preview.update_in(visual_cx, |view, window, cx| {
            view.container_bounds = Some(Bounds::from_corners(
                point(px(0.0), px(0.0)),
                point(px(448.0), px(248.0)),
            ));
            view.fit_to_view(&FitToView, window, cx);
        });
        visual_cx.run_until_parked();
        assert!((preview.read_with(visual_cx, |view, _| view.zoom_level()) - 2.0).abs() < 1e-3);

        // Verify drag panning updates pan_offset and ResetZoom clears it.
        preview.update_in(visual_cx, |view, window, cx| {
            view.handle_mouse_down(
                &MouseDownEvent {
                    button: MouseButton::Left,
                    position: point(px(100.0), px(100.0)),
                    ..Default::default()
                },
                window,
                cx,
            );
            view.handle_mouse_move(
                &MouseMoveEvent {
                    position: point(px(142.0), px(82.0)),
                    pressed_button: Some(MouseButton::Left),
                    ..Default::default()
                },
                window,
                cx,
            );
            view.handle_mouse_up(
                &MouseUpEvent {
                    button: MouseButton::Left,
                    position: point(px(142.0), px(82.0)),
                    ..Default::default()
                },
                window,
                cx,
            );
        });
        preview.read_with(visual_cx, |view, _| {
            assert_eq!(view.pan_offset(), point(px(42.0), px(-18.0)));
        });

        preview.update_in(visual_cx, |view, window, cx| {
            view.reset_zoom(&ResetZoom, window, cx);
        });
        visual_cx.run_until_parked();
        preview.read_with(visual_cx, |view, _| {
            assert_eq!(view.zoom_level(), 1.0);
            assert_eq!(view.pan_offset(), Point::default());
        });

        preview.update_in(visual_cx, |view, window, cx| {
            assert_eq!(view.background(), SvgPreviewBackground::Checkerboard);
            view.cycle_background(&CycleBackground, window, cx);
            assert_eq!(view.background(), SvgPreviewBackground::Light);
            view.cycle_background(&CycleBackground, window, cx);
            assert_eq!(view.background(), SvgPreviewBackground::Dark);
            view.cycle_background(&CycleBackground, window, cx);
            assert_eq!(view.background(), SvgPreviewBackground::Checkerboard);
        });
    }

    #[gpui::test]
    async fn test_live_reload_on_disk_change_preserves_zoom_and_background(
        cx: &mut TestAppContext,
    ) {
        let (fs, project, workspace, multi_workspace) = svg_workspace(
            cx,
            json!({
                "live.svg": SAMPLE_SVG,
            }),
        )
        .await;

        let visual_cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let open_task = workspace.update_in(visual_cx, |workspace, window, cx| {
            workspace.open_path(
                test_project_path(&project, "live.svg", cx),
                None,
                true,
                window,
                cx,
            )
        });
        open_task.await.expect("live.svg should open");
        visual_cx.run_until_parked();

        let preview = workspace.read_with(visual_cx, |workspace, cx| {
            workspace
                .active_item_as::<SvgPreviewView>(cx)
                .expect("SvgPreviewView should be active")
        });

        preview.update_in(visual_cx, |view, window, cx| {
            view.set_zoom(2.5, None, false, window, cx);
            view.set_background(SvgPreviewBackground::Dark, cx);
        });
        visual_cx.run_until_parked();

        fs.save(
            Path::new(path!("/project/live.svg")),
            &UPDATED_SVG.into(),
            language::LineEnding::Unix,
        )
        .await
        .expect("updating svg file on disk should succeed");
        visual_cx.run_until_parked();

        preview.read_with(visual_cx, |view, _| {
            assert_eq!(view.intrinsic_size(), Some((400.0, 200.0)));
            assert_eq!(view.zoom_level(), 2.5);
            assert_eq!(view.background(), SvgPreviewBackground::Dark);
        });
    }

    #[gpui::test]
    async fn test_mode_toggle_and_split_between_preview_and_xml_source(cx: &mut TestAppContext) {
        let (_fs, project, workspace, multi_workspace) = svg_workspace(
            cx,
            json!({
                "chart.svg": SAMPLE_SVG,
            }),
        )
        .await;

        let visual_cx = &mut VisualTestContext::from_window(multi_workspace.into(), cx);
        let open_task = workspace.update_in(visual_cx, |workspace, window, cx| {
            workspace.open_path(
                test_project_path(&project, "chart.svg", cx),
                None,
                true,
                window,
                cx,
            )
        });
        open_task.await.expect("chart.svg should open");
        visual_cx.run_until_parked();

        let preview = workspace.read_with(visual_cx, |workspace, cx| {
            workspace
                .active_item_as::<SvgPreviewView>(cx)
                .expect("opening chart.svg should default to SvgPreviewView")
        });

        // Switch from preview to raw XML source editor.
        preview.update_in(visual_cx, |view, window, cx| {
            view.show_source(&ShowSource, window, cx);
        });
        visual_cx.run_until_parked();

        workspace.read_with(visual_cx, |workspace, cx| {
            assert!(
                workspace.active_item_as::<Editor>(cx).is_some(),
                "ShowSource should switch active item to XML Editor"
            );
            assert!(
                workspace.active_item_as::<SvgPreviewView>(cx).is_none(),
                "ShowSource should close the preview item"
            );
        });

        // Switch back to SVG preview via OpenPreview.
        workspace.update_in(visual_cx, |workspace, window, cx| {
            let buffer = SvgPreviewView::resolve_active_item_as_svg_buffer(workspace, cx)
                .expect("active XML editor should resolve as SVG buffer");
            let pane = workspace.active_pane().clone();
            SvgPreviewView::open_preview_in_pane(workspace, buffer, pane, window, cx);
        });
        visual_cx.run_until_parked();

        let preview = workspace.read_with(visual_cx, |workspace, cx| {
            workspace
                .active_item_as::<SvgPreviewView>(cx)
                .expect("OpenPreview should activate SvgPreviewView again")
        });

        // Split raw XML source side-by-side without closing preview.
        preview.update_in(visual_cx, |view, window, cx| {
            view.open_source_to_the_side(&OpenSourceToTheSide, window, cx);
        });
        visual_cx.run_until_parked();

        workspace.read_with(visual_cx, |workspace, cx| {
            assert_eq!(
                workspace.panes().len(),
                2,
                "OpenSourceToTheSide should open a split pane"
            );
            let has_preview = workspace.panes().iter().any(|pane| {
                pane.read(cx)
                    .items_of_type::<SvgPreviewView>()
                    .next()
                    .is_some()
            });
            let has_editor = workspace
                .panes()
                .iter()
                .any(|pane| pane.read(cx).items_of_type::<Editor>().next().is_some());
            assert!(has_preview, "preview pane should remain open");
            assert!(has_editor, "XML source editor should be open in split pane");
        });

        // Verify disabling open_svg_files_in_preview opens new .svg files directly as XML Editor.
        visual_cx.update(|_window, cx| set_auto_preview_enabled(cx, false));
        let (_fs2, project2, workspace2, multi_workspace2) = svg_workspace(
            cx,
            json!({
                "raw.svg": SAMPLE_SVG,
            }),
        )
        .await;
        cx.update(|cx| set_auto_preview_enabled(cx, false));
        let open_raw = multi_workspace2
            .update(cx, |multi_workspace, window, cx| {
                multi_workspace.workspace().update(cx, |workspace, cx| {
                    workspace.open_path(
                        test_project_path(&project2, "raw.svg", cx),
                        None,
                        true,
                        window,
                        cx,
                    )
                })
            })
            .expect("window update should succeed");
        open_raw.await.expect("raw.svg should open");
        cx.run_until_parked();

        workspace2.read_with(cx, |workspace, cx| {
            assert!(
                workspace.active_item_as::<Editor>(cx).is_some(),
                "disabling open_svg_files_in_preview should open raw XML editor"
            );
            assert!(workspace.active_item_as::<SvgPreviewView>(cx).is_none());
        });
    }
}
