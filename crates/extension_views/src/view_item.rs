use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, ensure};
use collections::{HashMap, HashSet};
use editor::{Editor, SelectionEffects, scroll::Autoscroll};
use extension_sidecar::{
    process::{SidecarClient, SidecarConfig, SidecarProcess},
    protocol::{
        HighlightRect, HostCommand, LinkTarget, Modifiers as ProtocolModifiers,
        MouseButton as ProtocolMouseButton, PageDimensions, TextBox, TilePayload, UiNode, UiTone,
        ViewEvent,
    },
    shm::{MAX_TILE_BYTES, MAX_TILE_DIMENSION, read_shm_tile},
};
use file_icons::FileIcons;
use futures::{StreamExt as _, future::Either, future::select};
use gpui::{
    App, AppContext as _, Bounds, Context, Entity, EventEmitter, FocusHandle, Focusable,
    ImageSource, InteractiveElement, IntoElement, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement, Pixels, Render, RenderImage, ScrollDelta, ScrollEvent, ScrollHandle,
    SharedString, StatefulInteractiveElement, Styled, Subscription, Task, WeakEntity, Window,
    actions, canvas, div, img, point, px,
};
use language::{Bias, Point};
use lru::LruCache;
use parking_lot::Mutex;
use project::Project;
use smallvec::smallvec;
use theme::ActiveTheme;
use ui::{Icon, prelude::*};
use util::ResultExt as _;
use workspace::{
    OpenOptions, OpenVisible, Pane, Workspace,
    invalid_item_view::InvalidItemView,
    item::{Item, ItemEvent, ProjectItem},
};

use crate::chrome::{render_ui_node, tone_color};
use crate::document_item::{ExtensionDocumentEvent, ExtensionDocumentItem};
use crate::registry::{
    BusMessage, ExtensionViewRegistry, RegisteredCustomView, resolve_sidecar_cwd,
};

const PAGE_GAP_PX: f32 = 16.0;
const PAGE_TOP_PADDING_PX: f32 = 16.0;
const DEFAULT_DPI: f32 = 144.0;
const MIN_ZOOM: f32 = 0.25;
const MAX_ZOOM: f32 = 4.0;
const ZOOM_STEP_BUTTON: f32 = 0.25;
const ZOOM_STEP_WHEEL: f32 = 0.125;
const ZOOM_SETTLE_DEBOUNCE_MS: u64 = 120;
const TILE_OVERSCAN_PAGES: usize = 2;
const MAX_TILES_PER_REQUEST: usize = 8;
const HOST_TILE_CACHE_MAX_ENTRIES: usize = 36;
const HOST_TILE_CACHE_MAX_BYTES: usize = 192 * 1024 * 1024;

actions!(
    extension_views,
    [ZoomIn, ZoomOut, FitWidth, NextPage, PrevPage, Reload]
);

pub(crate) fn quantize_dpi(dpi: f32) -> u32 {
    if dpi.is_finite() && dpi > 0.0 {
        dpi.round().max(1.0) as u32
    } else {
        DEFAULT_DPI as u32
    }
}

pub(crate) fn compute_anchored_zoom_scroll(
    old_offset_x: f32,
    old_offset_y: f32,
    viewport_height: f32,
    old_zoom: f32,
    new_zoom: f32,
) -> (f32, f32) {
    let effective_height = if viewport_height > 1.0 {
        viewport_height
    } else {
        800.0
    };
    let ratio = new_zoom / old_zoom.max(0.01);
    let old_scroll_top = (-old_offset_y).max(0.0);
    let center_y = old_scroll_top + effective_height * 0.5;
    let new_scroll_top = (center_y * ratio - effective_height * 0.5).max(0.0);
    let new_offset_x = old_offset_x * ratio;
    (new_offset_x, -new_scroll_top)
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct VirtualizedWindow {
    pub first_visible_index: usize,
    pub last_visible_index: usize,
    pub render_start: usize,
    pub render_end: usize,
    pub top_spacer_px: f32,
    pub bottom_spacer_px: f32,
}

/// Precomputed page geometry index providing O(1) offset lookup, O(log N) viewport
/// windowing, and subpixel-exact virtualized spacer dimensions.
#[derive(Debug, Default, Clone)]
pub(crate) struct PageLayoutIndex {
    pages: Vec<PageDimensions>,
    cumulative_height_pt: Vec<f64>,
    page_num_to_index: HashMap<u32, usize>,
    total_height_pt: f64,
}

impl PageLayoutIndex {
    pub(crate) fn set_pages(&mut self, pages: Vec<PageDimensions>) {
        self.cumulative_height_pt.clear();
        self.cumulative_height_pt.reserve(pages.len());
        self.page_num_to_index.clear();
        let mut running_pt = 0.0f64;
        for (index, page) in pages.iter().enumerate() {
            self.cumulative_height_pt.push(running_pt);
            self.page_num_to_index.insert(page.page, index);
            running_pt += page.height_pt as f64;
        }
        self.total_height_pt = running_pt;
        self.pages = pages;
    }

    pub(crate) fn pages(&self) -> &[PageDimensions] {
        &self.pages
    }

    pub(crate) fn len(&self) -> usize {
        self.pages.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    pub(crate) fn top_px_for_index(&self, index: usize, zoom: f32) -> f32 {
        (PAGE_TOP_PADDING_PX as f64
            + self.cumulative_height_pt[index] * (zoom as f64)
            + (index as f64) * (PAGE_GAP_PX as f64)) as f32
    }

    pub(crate) fn bottom_px_for_index(&self, index: usize, zoom: f32) -> f32 {
        self.top_px_for_index(index, zoom) + self.pages[index].height_pt * zoom
    }

    pub(crate) fn page_y_offset(&self, target_page: u32, zoom: f32) -> f32 {
        if let Some(&index) = self.page_num_to_index.get(&target_page) {
            return self.top_px_for_index(index, zoom);
        }
        if self.pages.is_empty() {
            PAGE_TOP_PADDING_PX
        } else {
            (PAGE_TOP_PADDING_PX as f64
                + self.total_height_pt * (zoom as f64)
                + (self.pages.len() as f64) * (PAGE_GAP_PX as f64)) as f32
        }
    }

    pub(crate) fn visible_index_range(
        &self,
        scroll_top: f32,
        viewport_height: f32,
        zoom: f32,
    ) -> Option<(usize, usize)> {
        let count = self.pages.len();
        if count == 0 {
            return None;
        }
        let effective_height = if viewport_height > 1.0 {
            viewport_height
        } else {
            800.0
        };
        let scroll_bottom = scroll_top + effective_height;

        // Binary search for the first page whose bottom >= scroll_top.
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.bottom_px_for_index(mid, zoom) < scroll_top {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let first_visible = lo;

        if first_visible >= count {
            return Some((count - 1, count - 1));
        }

        // Binary search for the first page whose top > scroll_bottom.
        let mut lo_end = first_visible;
        let mut hi_end = count;
        while lo_end < hi_end {
            let mid = lo_end + (hi_end - lo_end) / 2;
            if self.top_px_for_index(mid, zoom) <= scroll_bottom {
                lo_end = mid + 1;
            } else {
                hi_end = mid;
            }
        }

        if lo_end == first_visible {
            // Viewport fell in the gap between pages; anchor to the nearest visible edge.
            let edge = if scroll_top <= PAGE_TOP_PADDING_PX {
                0
            } else {
                first_visible.min(count - 1)
            };
            Some((edge, edge))
        } else {
            Some((first_visible, lo_end - 1))
        }
    }

    pub(crate) fn virtualized_window(
        &self,
        scroll_top: f32,
        viewport_height: f32,
        zoom: f32,
        overscan: usize,
    ) -> Option<VirtualizedWindow> {
        let (first_visible_index, last_visible_index) =
            self.visible_index_range(scroll_top, viewport_height, zoom)?;
        let count = self.pages.len();
        let render_start = first_visible_index.saturating_sub(overscan);
        let render_end = (last_visible_index + overscan).min(count - 1);

        // Flex column `.gap(PAGE_GAP_PX)` adds one gap between the top spacer and `render_start`,
        // so the top spacer height omits that trailing gap to keep page Y offsets subpixel-exact.
        let top_spacer_px = if render_start > 0 {
            (self.cumulative_height_pt[render_start] * (zoom as f64)
                + ((render_start - 1) as f64) * (PAGE_GAP_PX as f64)) as f32
        } else {
            0.0
        };

        let bottom_spacer_px = if render_end + 1 < count {
            let skipped_count = count - 1 - render_end;
            let rendered_end_bottom_pt =
                self.cumulative_height_pt[render_end] + (self.pages[render_end].height_pt as f64);
            let skipped_height_pt = (self.total_height_pt - rendered_end_bottom_pt).max(0.0);
            (skipped_height_pt * (zoom as f64)
                + ((skipped_count - 1) as f64) * (PAGE_GAP_PX as f64)) as f32
        } else {
            0.0
        };

        Some(VirtualizedWindow {
            first_visible_index,
            last_visible_index,
            render_start,
            render_end,
            top_spacer_px,
            bottom_spacer_px,
        })
    }

    /// Returns page numbers ordered with visible pages first, followed by
    /// alternating forward/backward overscan prefetch pages.
    pub(crate) fn prioritized_request_pages(
        &self,
        first_visible_index: usize,
        last_visible_index: usize,
        overscan: usize,
    ) -> Vec<u32> {
        let count = self.pages.len();
        if count == 0 {
            return Vec::new();
        }
        let first = first_visible_index.min(count - 1);
        let last = last_visible_index.min(count - 1);
        let mut ordered = Vec::with_capacity((last - first + 1) + overscan * 2);

        for index in first..=last {
            ordered.push(self.pages[index].page);
        }
        for delta in 1..=overscan {
            if let Some(next_index) = last.checked_add(delta)
                && next_index < count
            {
                ordered.push(self.pages[next_index].page);
            }
            if let Some(prev_index) = first.checked_sub(delta) {
                ordered.push(self.pages[prev_index].page);
            }
        }
        ordered
    }

    pub(crate) fn fit_width_scale(
        &self,
        viewport_width_px: f32,
        active_index: usize,
    ) -> Option<f32> {
        if viewport_width_px <= 0.0 {
            return None;
        }
        let page_dim = self
            .pages
            .get(active_index)
            .or_else(|| self.pages.first())?;
        if page_dim.width_pt <= 0.0 {
            return None;
        }
        Some(((viewport_width_px - 32.0).max(100.0) / page_dim.width_pt).clamp(MIN_ZOOM, MAX_ZOOM))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct HostTileKey {
    pub page: u32,
    pub dpi_key: u32,
}

struct HostTileEntry<T> {
    value: T,
    document_epoch: u64,
    byte_size: usize,
}

/// Bounded LRU GPU texture cache keyed by `(page, dpi_key)` with fallback
/// selection across DPI levels and reload epochs so pages never flash blank
/// during interactive zoom or live reload.
pub(crate) struct HostTileCache<T> {
    entries: LruCache<HostTileKey, HostTileEntry<T>>,
    page_dpis: HashMap<u32, Vec<u32>>,
    max_bytes: usize,
    total_bytes: usize,
}

impl<T> HostTileCache<T> {
    pub(crate) fn new(max_entries: usize, max_bytes: usize) -> Self {
        let capacity = NonZeroUsize::new(max_entries.max(1)).unwrap_or(NonZeroUsize::MIN);
        Self {
            entries: LruCache::new(capacity),
            page_dpis: HashMap::default(),
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    fn remove_page_dpi_index(&mut self, key: HostTileKey) {
        if let Some(dpis) = self.page_dpis.get_mut(&key.page) {
            dpis.retain(|&dpi| dpi != key.dpi_key);
            if dpis.is_empty() {
                self.page_dpis.remove(&key.page);
            }
        }
    }

    pub(crate) fn insert(
        &mut self,
        page: u32,
        dpi: f32,
        document_epoch: u64,
        byte_size: usize,
        value: T,
    ) -> Vec<T> {
        let dpi_key = quantize_dpi(dpi);
        let key = HostTileKey { page, dpi_key };
        let mut evicted = Vec::new();

        if let Some(previous) = self.entries.pop(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.byte_size);
            self.remove_page_dpi_index(key);
            evicted.push(previous.value);
        }

        while self.total_bytes.saturating_add(byte_size) > self.max_bytes && !self.entries.is_empty()
        {
            if let Some((evicted_key, evicted_entry)) = self.entries.pop_lru() {
                self.total_bytes = self.total_bytes.saturating_sub(evicted_entry.byte_size);
                self.remove_page_dpi_index(evicted_key);
                evicted.push(evicted_entry.value);
            }
        }

        if let Some((evicted_key, evicted_entry)) = self.entries.push(
            key,
            HostTileEntry {
                value,
                document_epoch,
                byte_size,
            },
        ) {
            self.total_bytes = self.total_bytes.saturating_sub(evicted_entry.byte_size);
            self.remove_page_dpi_index(evicted_key);
            evicted.push(evicted_entry.value);
        }

        self.total_bytes = self.total_bytes.saturating_add(byte_size);
        let dpis = self.page_dpis.entry(page).or_default();
        if !dpis.contains(&dpi_key) {
            dpis.push(dpi_key);
        }
        evicted
    }

    pub(crate) fn has_fresh_exact(&self, page: u32, target_dpi: f32, current_epoch: u64) -> bool {
        let key = HostTileKey {
            page,
            dpi_key: quantize_dpi(target_dpi),
        };
        self.entries
            .peek(&key)
            .is_some_and(|entry| entry.document_epoch == current_epoch)
    }

    pub(crate) fn has_any_for_page(&self, page: u32) -> bool {
        self.page_dpis
            .get(&page)
            .is_some_and(|dpis| !dpis.is_empty())
    }

    /// Returns the best cached tile for `page` along with whether it is an exact,
    /// current-epoch DPI match. Marks the chosen entry as most-recently used.
    pub(crate) fn best_for_page(
        &mut self,
        page: u32,
        target_dpi: f32,
        current_epoch: u64,
    ) -> Option<(&T, bool)> {
        let target_dpi_key = quantize_dpi(target_dpi);
        let exact_key = HostTileKey {
            page,
            dpi_key: target_dpi_key,
        };
        if self
            .entries
            .peek(&exact_key)
            .is_some_and(|entry| entry.document_epoch == current_epoch)
        {
            return self
                .entries
                .get(&exact_key)
                .map(|entry| (&entry.value, true));
        }

        let dpis = self.page_dpis.get(&page)?;
        let mut best_key: Option<(HostTileKey, bool, u32, bool)> = None;
        for &dpi_key in dpis {
            let candidate_key = HostTileKey { page, dpi_key };
            let Some(entry) = self.entries.peek(&candidate_key) else {
                continue;
            };
            let is_current_epoch = entry.document_epoch == current_epoch;
            let distance = dpi_key.abs_diff(target_dpi_key);
            let is_higher_or_equal = dpi_key >= target_dpi_key;

            let is_better = match best_key {
                None => true,
                Some((_, best_epoch, best_dist, best_higher)) => {
                    (is_current_epoch && !best_epoch)
                        || (is_current_epoch == best_epoch
                            && (distance < best_dist
                                || (distance == best_dist && is_higher_or_equal && !best_higher)))
                }
            };
            if is_better {
                best_key = Some((candidate_key, is_current_epoch, distance, is_higher_or_equal));
            }
        }

        let (chosen_key, _, _, _) = best_key?;
        self.entries
            .get(&chosen_key)
            .map(|entry| (&entry.value, false))
    }

    pub(crate) fn retain_pages(&mut self, valid_pages: &HashSet<u32>) -> Vec<T> {
        let obsolete_keys: Vec<HostTileKey> = self
            .entries
            .iter()
            .map(|(key, _)| *key)
            .filter(|key| !valid_pages.contains(&key.page))
            .collect();
        let mut evicted = Vec::with_capacity(obsolete_keys.len());
        for key in obsolete_keys {
            if let Some(entry) = self.entries.pop(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(entry.byte_size);
                self.remove_page_dpi_index(key);
                evicted.push(entry.value);
            }
        }
        evicted
    }

    pub(crate) fn clear(&mut self) -> Vec<T> {
        let mut evicted = Vec::with_capacity(self.entries.len());
        while let Some((_, entry)) = self.entries.pop_lru() {
            evicted.push(entry.value);
        }
        self.page_dpis.clear();
        self.total_bytes = 0;
        evicted
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtensionViewEvent {
    TitleChanged,
}

#[allow(dead_code)]
#[derive(Default)]
struct PageOverlays {
    highlights: Vec<HighlightRect>,
    text_boxes: Vec<TextBox>,
    links: Vec<LinkTarget>,
}

/// GPUI-native custom view pane backed by an extension sidecar process.
pub struct ExtensionViewItem {
    document_item: Option<Entity<ExtensionDocumentItem>>,
    project: Entity<Project>,
    workspace: Option<WeakEntity<Workspace>>,
    registered_view: RegisteredCustomView,
    uri: String,
    abs_path: Option<PathBuf>,
    title: SharedString,
    focus_handle: FocusHandle,
    scroll_handle: ScrollHandle,
    zoom: f32,
    pending_zoom_actions: Arc<AtomicU32>,
    zoom_debounce_task: Option<Task<()>>,
    toolbar: Option<UiNode>,
    sidebar: Option<UiNode>,
    text_inputs: HashMap<String, Entity<Editor>>,
    status: Option<(String, UiTone)>,
    page_layout: PageLayoutIndex,
    tile_cache: HostTileCache<Arc<RenderImage>>,
    document_epoch: u64,
    decode_generation: u64,
    overlays: HashMap<u32, PageOverlays>,
    page_bounds: Arc<Mutex<HashMap<u32, Bounds<Pixels>>>>,
    last_viewport_size: Arc<Mutex<(f32, f32)>>,
    last_request_signature: Option<(usize, usize, u32, u64)>,
    last_visible_indices: Option<(usize, usize)>,
    in_flight_requests: HashMap<u32, (u32, u64)>,
    _sidecar: Option<SidecarProcess>,
    sidecar_client: Option<SidecarClient>,
    _tasks: Vec<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ExtensionViewEvent> for ExtensionViewItem {}

impl Focusable for ExtensionViewItem {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl ExtensionViewItem {
    /// Creates a file-backed custom view for an [`ExtensionDocumentItem`].
    pub fn new(
        document_item: Entity<ExtensionDocumentItem>,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (registered_view, abs_path, file_name) = {
            let item = document_item.read(cx);
            (
                item.registered_view().clone(),
                item.abs_path().clone(),
                item.file_name(),
            )
        };

        let uri = format!("file://{}", abs_path.display());
        let title: SharedString = registered_view
            .entry
            .title
            .clone()
            .map(|t| format!("{file_name} ({t})"))
            .unwrap_or(file_name)
            .into();

        let doc_subscription = cx.subscribe_in(&document_item, window, Self::on_document_event);

        let mut this = Self {
            document_item: Some(document_item),
            project,
            workspace: None,
            registered_view,
            uri,
            abs_path: Some(abs_path),
            title,
            focus_handle: cx.focus_handle(),
            scroll_handle: ScrollHandle::new(),
            zoom: 1.0,
            pending_zoom_actions: Arc::new(AtomicU32::new(1)),
            zoom_debounce_task: None,
            toolbar: None,
            sidebar: None,
            text_inputs: HashMap::default(),
            status: None,
            page_layout: PageLayoutIndex::default(),
            tile_cache: HostTileCache::new(
                HOST_TILE_CACHE_MAX_ENTRIES,
                HOST_TILE_CACHE_MAX_BYTES,
            ),
            document_epoch: 0,
            decode_generation: 0,
            overlays: HashMap::default(),
            page_bounds: Arc::new(Mutex::new(HashMap::default())),
            last_viewport_size: Arc::new(Mutex::new((0.0, 0.0))),
            last_request_signature: None,
            last_visible_indices: None,
            in_flight_requests: HashMap::default(),
            _sidecar: None,
            sidecar_client: None,
            _tasks: Vec::new(),
            _subscriptions: vec![doc_subscription],
        };

        this.start_sidecar(window, cx);
        this
    }

    /// Opens a virtual-URI custom view (e.g. `typst-preview:///path/to/doc.typ`).
    pub fn open_virtual(
        view_id: &str,
        uri: String,
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut App,
    ) -> Result<Entity<Self>> {
        let registry = ExtensionViewRegistry::try_global(cx)
            .context("ExtensionViewRegistry is not initialized")?;
        let registered_view = registry
            .get_view_by_id(view_id)
            .or_else(|| registry.match_uri_scheme(&uri))
            .ok_or_else(|| anyhow!("no registered custom view for view_id '{view_id}' or uri '{uri}'"))?;

        let abs_path = uri_to_path(&uri);
        let title: SharedString = registered_view
            .entry
            .title
            .clone()
            .or_else(|| {
                abs_path
                    .as_ref()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    .map(|name| format!("{name} Preview"))
            })
            .unwrap_or_else(|| view_id.to_string())
            .into();

        Ok(cx.new(|cx| {
            let mut this = Self {
                document_item: None,
                project,
                workspace: Some(workspace),
                registered_view,
                uri,
                abs_path,
                title,
                focus_handle: cx.focus_handle(),
                scroll_handle: ScrollHandle::new(),
                zoom: 1.0,
                pending_zoom_actions: Arc::new(AtomicU32::new(1)),
                zoom_debounce_task: None,
                toolbar: None,
                sidebar: None,
                text_inputs: HashMap::default(),
                status: None,
                page_layout: PageLayoutIndex::default(),
                tile_cache: HostTileCache::new(
                    HOST_TILE_CACHE_MAX_ENTRIES,
                    HOST_TILE_CACHE_MAX_BYTES,
                ),
                document_epoch: 0,
                decode_generation: 0,
                overlays: HashMap::default(),
                page_bounds: Arc::new(Mutex::new(HashMap::default())),
                last_viewport_size: Arc::new(Mutex::new((0.0, 0.0))),
                last_request_signature: None,
                last_visible_indices: None,
                in_flight_requests: HashMap::default(),
                _sidecar: None,
                sidecar_client: None,
                _tasks: Vec::new(),
                _subscriptions: Vec::new(),
            };
            this.start_sidecar(window, cx);
            this
        }))
    }

    /// Sends a [`ViewEvent`] to the view's running sidecar process, or dispatches it
    /// to the extension's pure-WASM `handle_view_event` handler when no sidecar is configured.
    pub fn send_view_event(
        &self,
        event: &ViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ViewEvent::Zoom { .. } => {
                self.pending_zoom_actions.fetch_add(1, Ordering::Relaxed);
            }
            ViewEvent::UiAction { id, .. } if is_zoom_action_id(id) => {
                self.pending_zoom_actions.fetch_add(1, Ordering::Relaxed);
            }
            ViewEvent::Resize { .. } | ViewEvent::Reload | ViewEvent::Open { .. } => {
                self.pending_zoom_actions.fetch_max(1, Ordering::Relaxed);
            }
            _ => {}
        }

        if let Some(client) = &self.sidecar_client {
            if let Err(err) = client.send_view_event(event) {
                log::warn!(
                    "failed to send view event to sidecar for '{}': {err:#}",
                    self.registered_view.view_id
                );
            }
        } else if self.registered_view.sidecar_entry.is_none() {
            self.dispatch_wasm_view_event(event, window, cx);
        }
    }

    fn dispatch_wasm_view_event(
        &self,
        event: &ViewEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let event_json = match serde_json::to_string(event) {
            Ok(json) => json,
            Err(err) => {
                log::warn!(
                    "failed to serialize view event for WASM view '{}': {err:#}",
                    self.registered_view.view_id
                );
                return;
            }
        };

        let extension = self.registered_view.extension.clone();
        let view_id = self.registered_view.view_id.clone();

        cx.spawn_in(window, async move |this, cx| {
            match extension
                .handle_view_event(view_id.as_ref(), event_json)
                .await
            {
                Ok(Some(response_json)) => match parse_wasm_host_commands(&response_json) {
                    Ok(commands) => {
                        let _ = this.update_in(cx, |view, window, cx| {
                            for command in commands {
                                view.handle_host_command(command, window, cx);
                            }
                        });
                    }
                    Err(err) => {
                        log::warn!(
                            "failed to parse host commands from WASM view '{}': {err:#}",
                            view_id
                        );
                    }
                },
                Ok(None) => {}
                Err(err) => {
                    log::warn!(
                        "WASM handle_view_event failed for view '{}': {err:#}",
                        view_id
                    );
                }
            }
        })
        .detach();
    }

    pub fn view_id(&self) -> &str {
        self.registered_view.view_id.as_ref()
    }

    pub fn extension_id(&self) -> Arc<str> {
        self.registered_view.extension_id()
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }

    fn on_document_event(
        &mut self,
        _item: &Entity<ExtensionDocumentItem>,
        event: &ExtensionDocumentEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ExtensionDocumentEvent::FileChanged => {
                self.document_epoch = self.document_epoch.wrapping_add(1);
                self.in_flight_requests.clear();
                self.last_request_signature = None;
                self.send_view_event(&ViewEvent::Reload, window, cx);
            }
            ExtensionDocumentEvent::TitleChanged => {
                cx.emit(ExtensionViewEvent::TitleChanged);
                cx.notify();
            }
        }
    }

    fn start_sidecar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sidecar_entry) = self.registered_view.sidecar_entry.as_ref() else {
            let open_event = ViewEvent::Open {
                uri: self.uri.clone(),
                path: self
                    .abs_path
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
            };
            self.dispatch_wasm_view_event(&open_event, window, cx);
            return;
        };

        let work_dir = self.registered_view.extension.work_dir();
        let Some(binary_path) =
            ExtensionViewRegistry::resolve_sidecar_binary(sidecar_entry, work_dir.as_ref())
        else {
            let msg = format!(
                "Sidecar binary '{}' not found for view '{}'",
                sidecar_entry.binary.as_deref().unwrap_or("<unnamed>"),
                self.registered_view.view_id
            );
            log::warn!("{msg}");
            self.status = Some((msg, UiTone::Warning));
            return;
        };

        let extension_id = self.registered_view.extension_id();
        let sidecar_cwd = resolve_sidecar_cwd(extension_id.as_ref(), work_dir.as_ref());
        let mut config = SidecarConfig::new(binary_path).args(sidecar_entry.args.iter().cloned());
        if sidecar_cwd.is_dir() {
            config = config.cwd(sidecar_cwd);
        }

        let mut process = match SidecarProcess::spawn(config) {
            Ok(process) => process,
            Err(err) => {
                let msg = format!("Failed to start sidecar: {err:#}");
                log::error!("{msg}");
                self.status = Some((msg, UiTone::Error));
                return;
            }
        };

        let client = process.client();
        let host_commands_rx = process.take_host_commands();

        self.pending_zoom_actions.fetch_max(1, Ordering::Relaxed);
        let open_event = ViewEvent::Open {
            uri: self.uri.clone(),
            path: self
                .abs_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
        };
        if let Err(err) = client.send_view_event(&open_event) {
            log::warn!("failed to send initial ViewEvent::Open: {err:#}");
        }

        let ext_id = self.registered_view.extension.manifest().id.to_string();
        let view_id = self.registered_view.view_id.to_string();
        let mut bus_targets = vec![ext_id.clone()];
        if view_id != ext_id {
            bus_targets.push(view_id);
        }
        let bus_rx = ExtensionViewRegistry::try_global(cx)
            .map(|registry| registry.bus().subscribe_targets(bus_targets));

        self._tasks.clear();
        self.sidecar_client = Some(client.clone());
        self._sidecar = Some(process);

        if let Some(mut host_commands_rx) = host_commands_rx {
            let task = cx.spawn_in(window, async move |this, cx| {
                let mut bus_rx = bus_rx;
                let mut stream_closed = false;
                loop {
                    if let Some(bus) = bus_rx.as_mut() {
                        match select(host_commands_rx.next(), bus.next()).await {
                            Either::Left((Some(command), _)) => {
                                if this
                                    .update_in(cx, |view, window, cx| {
                                        view.handle_host_command(command, window, cx);
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Either::Left((None, _)) => {
                                stream_closed = true;
                                break;
                            }
                            Either::Right((Some(bus_msg), _)) => {
                                let event = ViewEvent::ExtensionMessage {
                                    from_extension: bus_msg.from_extension,
                                    method: bus_msg.method,
                                    params: bus_msg.params,
                                };
                                let _ = client.send_view_event(&event);
                            }
                            Either::Right((None, _)) => {
                                bus_rx = None;
                            }
                        }
                    } else {
                        match host_commands_rx.next().await {
                            Some(command) => {
                                if this
                                    .update_in(cx, |view, window, cx| {
                                        view.handle_host_command(command, window, cx);
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            None => {
                                stream_closed = true;
                                break;
                            }
                        }
                    }
                }
                if stream_closed {
                    let _ = this.update_in(cx, |view, window, cx| {
                        view.on_sidecar_disconnected(window, cx);
                    });
                }
            });
            self._tasks.push(task);
        }
    }

    fn on_sidecar_disconnected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.sidecar_client = None;
        self._sidecar = None;
        self.zoom_debounce_task = None;
        self.in_flight_requests.clear();
        self.last_request_signature = None;
        self.decode_generation = self.decode_generation.wrapping_add(1);
        let msg = format!(
            "Sidecar process for '{}' exited unexpectedly. Click Reload to restart.",
            self.registered_view.view_id
        );
        log::error!("{msg}");
        self.handle_host_command(
            HostCommand::ShowStatus {
                message: msg,
                tone: UiTone::Error,
            },
            window,
            cx,
        );
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.document_epoch = self.document_epoch.wrapping_add(1);
        self.in_flight_requests.clear();
        self.last_request_signature = None;
        if self.registered_view.sidecar_entry.is_some()
            && self.sidecar_client.as_ref().is_none_or(|c| c.is_closed())
        {
            self.status = Some(("Restarting sidecar…".to_string(), UiTone::Muted));
            self.decode_generation = self.decode_generation.wrapping_add(1);
            self.start_sidecar(window, cx);
            cx.notify();
        } else {
            self.send_view_event(&ViewEvent::Reload, window, cx);
        }
    }

    fn drop_evicted_images(evicted: Vec<Arc<RenderImage>>, window: &mut Window) {
        for image in evicted {
            window.drop_image(image).log_err();
        }
    }

    fn current_scroll_top(&self) -> f32 {
        (-f32::from(self.scroll_handle.offset().y)).max(0.0)
    }

    fn current_viewport_height(&self) -> f32 {
        let raw_height = self.last_viewport_size.lock().1;
        if raw_height > 1.0 { raw_height } else { 800.0 }
    }

    fn apply_interactive_zoom(
        &mut self,
        next_zoom: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let clamped_zoom = next_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        if (clamped_zoom - self.zoom).abs() < 0.001 {
            return;
        }

        let old_offset = self.scroll_handle.offset();
        let (new_offset_x, new_offset_y) = compute_anchored_zoom_scroll(
            f32::from(old_offset.x),
            f32::from(old_offset.y),
            self.current_viewport_height(),
            self.zoom,
            clamped_zoom,
        );
        self.zoom = clamped_zoom;
        self.scroll_handle
            .set_offset(point(px(new_offset_x), px(new_offset_y)));
        self.last_request_signature = None;
        cx.notify();

        // Debounce crisp re-rasterization so intermediate scroll/pinch zoom steps
        // rescale existing GPU textures smoothly at 60/120fps without flooding the sidecar.
        let settled_zoom = self.zoom;
        self.zoom_debounce_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(ZOOM_SETTLE_DEBOUNCE_MS))
                .await;
            let _ = this.update_in(cx, |view, window, cx| {
                view.zoom_debounce_task = None;
                view.commit_settled_zoom(settled_zoom, window, cx);
            });
        }));
    }

    fn commit_settled_zoom(
        &mut self,
        settled_zoom: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.in_flight_requests.clear();
        self.last_request_signature = None;
        self.send_view_event(
            &ViewEvent::Zoom {
                scale: settled_zoom,
            },
            window,
            cx,
        );
        self.request_visible_tiles(window, true, cx);
    }

    fn handle_zoom_ui_action(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        match id {
            "zoom_in" => {
                let target = ((self.zoom / ZOOM_STEP_BUTTON).round() + 1.0) * ZOOM_STEP_BUTTON;
                self.apply_interactive_zoom(target, window, cx);
            }
            "zoom_out" => {
                let target = ((self.zoom / ZOOM_STEP_BUTTON).round() - 1.0) * ZOOM_STEP_BUTTON;
                self.apply_interactive_zoom(target, window, cx);
            }
            "fit_width" => {
                let viewport_width = self.last_viewport_size.lock().0;
                let active_index = self
                    .page_layout
                    .visible_index_range(
                        self.current_scroll_top(),
                        self.current_viewport_height(),
                        self.zoom,
                    )
                    .map(|(first, _)| first)
                    .unwrap_or(0);
                if let Some(target_zoom) = self
                    .page_layout
                    .fit_width_scale(viewport_width, active_index)
                {
                    self.apply_interactive_zoom(target_zoom, window, cx);
                } else {
                    self.send_view_event(
                        &ViewEvent::UiAction {
                            id: id.to_owned(),
                            value: None,
                        },
                        window,
                        cx,
                    );
                }
            }
            _ => {
                self.send_view_event(
                    &ViewEvent::UiAction {
                        id: id.to_owned(),
                        value: None,
                    },
                    window,
                    cx,
                );
            }
        }
    }

    fn sync_text_inputs(
        &mut self,
        node: &UiNode,
        active_ids: &mut HashSet<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match node {
            UiNode::Row { children, .. } | UiNode::Column { children, .. } => {
                for child in children {
                    self.sync_text_inputs(child, active_ids, window, cx);
                }
            }
            UiNode::TextInput {
                id,
                value,
                placeholder,
            } => {
                active_ids.insert(id.clone());
                if let Some(existing) = self.text_inputs.get(id) {
                    if let Some(placeholder) = placeholder {
                        let placeholder = placeholder.clone();
                        existing.update(cx, |editor, cx| {
                            editor.set_placeholder_text(&placeholder, window, cx);
                        });
                    }
                } else {
                    let view_weak = cx.entity().downgrade();
                    let action_id = id.clone();
                    let initial_value = value.clone();
                    let placeholder_text = placeholder.clone();
                    let editor = cx.new(|cx| {
                        let mut editor = Editor::single_line(window, cx);
                        if let Some(placeholder) = placeholder_text {
                            editor.set_placeholder_text(&placeholder, window, cx);
                        }
                        if !initial_value.is_empty() {
                            editor.set_text(initial_value, window, cx);
                        }
                        let editor_handle = cx.entity().downgrade();
                        editor
                            .register_action::<menu::Confirm>(move |_, window, cx| {
                                let Some(editor) = editor_handle.upgrade() else {
                                    return;
                                };
                                let text = editor.read(cx).text(cx);
                                let _ = view_weak.update(cx, |view, cx| {
                                    view.send_view_event(
                                        &ViewEvent::UiAction {
                                            id: action_id.clone(),
                                            value: Some(text),
                                        },
                                        window,
                                        cx,
                                    );
                                });
                            })
                            .detach();
                        editor
                    });
                    self.text_inputs.insert(id.clone(), editor);
                }
            }
            UiNode::Label { .. }
            | UiNode::Button { .. }
            | UiNode::Spacer
            | UiNode::Divider
            | UiNode::Badge { .. } => {}
        }
    }

    fn handle_host_command(
        &mut self,
        command: HostCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            HostCommand::SetTitle { title } => {
                self.title = title.into();
                cx.emit(ExtensionViewEvent::TitleChanged);
                cx.notify();
            }
            HostCommand::SetChrome {
                toolbar,
                sidebar,
                status,
            } => {
                let mut active_input_ids = HashSet::default();
                if let Some(toolbar_node) = toolbar.as_ref() {
                    self.sync_text_inputs(toolbar_node, &mut active_input_ids, window, cx);
                }
                if let Some(sidebar_node) = sidebar.as_ref() {
                    self.sync_text_inputs(sidebar_node, &mut active_input_ids, window, cx);
                }
                self.text_inputs
                    .retain(|id, _| active_input_ids.contains(id));
                self.toolbar = toolbar;
                self.sidebar = sidebar;
                if let Some(status_text) = status {
                    self.status = Some((status_text, UiTone::Default));
                }
                cx.notify();
            }
            HostCommand::SetPages {
                pages,
                preserve_scroll,
            } => {
                let saved_offset = self.scroll_handle.offset();
                let shrank = pages.len() < self.page_layout.len();
                let dimensions_changed = self.page_layout.pages() != pages.as_slice();
                if !preserve_scroll {
                    self.document_epoch = self.document_epoch.wrapping_add(1);
                    self.decode_generation = self.decode_generation.wrapping_add(1);
                    let evicted = self.tile_cache.clear();
                    Self::drop_evicted_images(evicted, window);
                    self.overlays.clear();
                    self.page_bounds.lock().clear();
                    self.in_flight_requests.clear();
                } else {
                    self.document_epoch = self.document_epoch.wrapping_add(1);
                    self.in_flight_requests.clear();
                    if shrank {
                        let valid_pages: HashSet<u32> = pages.iter().map(|p| p.page).collect();
                        let evicted = self.tile_cache.retain_pages(&valid_pages);
                        Self::drop_evicted_images(evicted, window);
                        self.overlays.retain(|page, _| valid_pages.contains(page));
                        self.page_bounds
                            .lock()
                            .retain(|page, _| valid_pages.contains(page));
                    }
                }
                if dimensions_changed {
                    self.page_layout.set_pages(pages);
                }
                self.last_request_signature = None;
                if preserve_scroll {
                    self.scroll_handle.set_offset(saved_offset);
                } else {
                    self.scroll_handle.set_offset(point(px(0.0), px(0.0)));
                }
                self.request_visible_tiles(window, true, cx);
                if dimensions_changed || !preserve_scroll {
                    cx.notify();
                }
            }
            HostCommand::SetTile { page, dpi, tile } => {
                let tile_dpi = if dpi.is_finite() && dpi > 0.0 {
                    dpi
                } else {
                    DEFAULT_DPI * self.zoom
                };
                let tile_dpi_key = quantize_dpi(tile_dpi);
                let tile_epoch = self.document_epoch;
                if self
                    .in_flight_requests
                    .get(&page)
                    .is_some_and(|&(req_dpi, req_epoch)| {
                        req_dpi == tile_dpi_key && req_epoch == tile_epoch
                    })
                {
                    self.in_flight_requests.remove(&page);
                }

                if dpi.is_finite() && dpi > 0.0 {
                    let next_zoom = (dpi / DEFAULT_DPI).clamp(MIN_ZOOM, MAX_ZOOM);
                    if (next_zoom - self.zoom).abs() > 0.005 {
                        let pending = self.pending_zoom_actions.load(Ordering::Relaxed);
                        if self.zoom_debounce_task.is_some()
                            || (pending == 0 && !self.tile_cache.is_empty())
                        {
                            // Keep interactive zoom smooth: never let an older-DPI tile
                            // snap `self.zoom` back. Still discard decode if a crisp tile
                            // at the current DPI already exists.
                            if self
                                .tile_cache
                                .has_fresh_exact(page, DEFAULT_DPI * self.zoom, tile_epoch)
                            {
                                return;
                            }
                        } else {
                            if pending > 0 {
                                self.pending_zoom_actions
                                    .store(pending - 1, Ordering::Relaxed);
                            }
                            let old_offset = self.scroll_handle.offset();
                            let (new_x, new_y) = compute_anchored_zoom_scroll(
                                f32::from(old_offset.x),
                                f32::from(old_offset.y),
                                self.current_viewport_height(),
                                self.zoom,
                                next_zoom,
                            );
                            self.zoom = next_zoom;
                            self.scroll_handle.set_offset(point(px(new_x), px(new_y)));
                            self.last_request_signature = None;
                            self.in_flight_requests.clear();
                        }
                    }
                }

                let decode_generation = self.decode_generation;
                let decode_task =
                    cx.background_spawn(async move { decode_tile_to_render_image(&tile) });
                cx.spawn_in(window, async move |this, cx| {
                    let decoded = decode_task.await;
                    let _ = this.update_in(cx, |view, window, cx| {
                        if view.decode_generation != decode_generation {
                            return;
                        }
                        match decoded {
                            Ok((render_image, byte_size)) => {
                                let evicted = view.tile_cache.insert(
                                    page,
                                    tile_dpi,
                                    tile_epoch,
                                    byte_size,
                                    render_image,
                                );
                                Self::drop_evicted_images(evicted, window);
                                cx.notify();
                            }
                            Err(err) => {
                                log::warn!("failed to decode tile for page {page}: {err:#}");
                            }
                        }
                    });
                })
                .detach();
            }
            HostCommand::SetOverlays {
                page,
                highlights,
                text_boxes,
                links,
            } => {
                self.overlays.insert(
                    page,
                    PageOverlays {
                        highlights,
                        text_boxes,
                        links,
                    },
                );
                cx.notify();
            }
            HostCommand::ScrollTo {
                page,
                x_pt: _,
                y_pt,
            } => {
                let cur_x = self.scroll_handle.offset().x;
                let target_y = self.page_layout.page_y_offset(page, self.zoom) + y_pt * self.zoom;
                self.scroll_handle
                    .set_offset(point(cur_x, px(-target_y.max(0.0))));
                self.request_visible_tiles(window, true, cx);
                cx.notify();
            }
            HostCommand::OpenLocation {
                path,
                line,
                column,
                focus,
            } => {
                if let Some(workspace) = self.workspace.clone() {
                    open_location_in_workspace(workspace, PathBuf::from(path), line, column, focus, window, cx);
                }
            }
            HostCommand::OpenCustomView {
                view_id,
                uri,
                split,
            } => {
                if let Some(workspace) = self.workspace.clone() {
                    open_custom_view_in_workspace(workspace, view_id, uri, split, window, cx);
                }
            }
            HostCommand::EmitExtensionMessage {
                target_extension,
                method,
                params,
            } => {
                if let Some(registry) = ExtensionViewRegistry::try_global(cx) {
                    registry.bus().publish(BusMessage {
                        from_extension: self.extension_id().to_string(),
                        target_extension,
                        method,
                        params,
                    });
                }
            }
            HostCommand::SendLspRequest {
                language_server,
                method,
                params,
            } => {
                send_lsp_request_in_project(&self.project, &language_server, &method, params, cx);
            }
            HostCommand::ShowStatus { message, tone } => {
                self.status = Some((message, tone));
                cx.notify();
            }
        }
    }

    fn request_visible_tiles(
        &mut self,
        window: &mut Window,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let scroll_top = self.current_scroll_top();
        let viewport_height = self.current_viewport_height();
        let Some((first_idx, last_idx)) =
            self.page_layout
                .visible_index_range(scroll_top, viewport_height, self.zoom)
        else {
            return;
        };

        let target_dpi = DEFAULT_DPI * self.zoom;
        let target_dpi_key = quantize_dpi(target_dpi);
        let current_epoch = self.document_epoch;
        let signature = (first_idx, last_idx, target_dpi_key, current_epoch);
        let visible_changed = self.last_visible_indices != Some((first_idx, last_idx));
        self.last_visible_indices = Some((first_idx, last_idx));

        if !force && self.last_request_signature == Some(signature) {
            return;
        }
        let _ = visible_changed;

        // During active interactive zoom, defer crisp re-rasterization until the
        // debounce timer settles so GPU scaling stays at 60/120fps. Still request
        // any visible page that has no fallback tile at all.
        let zoom_in_progress = self.zoom_debounce_task.is_some();
        let prioritized_pages =
            self.page_layout
                .prioritized_request_pages(first_idx, last_idx, TILE_OVERSCAN_PAGES);

        let mut missing_pages = Vec::new();
        for page in prioritized_pages {
            if self
                .tile_cache
                .has_fresh_exact(page, target_dpi, current_epoch)
            {
                continue;
            }
            if zoom_in_progress && self.tile_cache.has_any_for_page(page) {
                continue;
            }
            if self
                .in_flight_requests
                .get(&page)
                .is_some_and(|&(req_dpi, req_epoch)| {
                    req_dpi == target_dpi_key && req_epoch == current_epoch
                })
            {
                continue;
            }
            missing_pages.push(page);
            if missing_pages.len() >= MAX_TILES_PER_REQUEST {
                break;
            }
        }

        if !zoom_in_progress {
            self.last_request_signature = Some(signature);
        }

        if !missing_pages.is_empty() {
            for &page in &missing_pages {
                self.in_flight_requests
                    .insert(page, (target_dpi_key, current_epoch));
            }
            self.send_view_event(
                &ViewEvent::RequestTiles {
                    pages: missing_pages,
                    dpi: target_dpi,
                },
                window,
                cx,
            );
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modifiers = &event.keystroke.modifiers;
        let primary_modifier = modifiers.control || modifiers.platform;
        let no_extra_modifiers = !modifiers.alt && !modifiers.function;

        let action_id = match event.keystroke.key.as_str() {
            "=" | "+" if primary_modifier && no_extra_modifiers => Some("zoom_in"),
            "-" if primary_modifier && no_extra_modifiers && !modifiers.shift => Some("zoom_out"),
            "0" if primary_modifier && no_extra_modifiers && !modifiers.shift => Some("fit_width"),
            "pagedown"
                if !primary_modifier
                    && !modifiers.alt
                    && !modifiers.shift
                    && !modifiers.function =>
            {
                Some("next_page")
            }
            "pageup"
                if !primary_modifier
                    && !modifiers.alt
                    && !modifiers.shift
                    && !modifiers.function =>
            {
                Some("prev_page")
            }
            _ => None,
        };

        if let Some(id) = action_id {
            if matches!(id, "zoom_in" | "zoom_out" | "fit_width") {
                self.handle_zoom_ui_action(id, window, cx);
            } else {
                self.send_view_event(
                    &ViewEvent::UiAction {
                        id: id.to_string(),
                        value: None,
                    },
                    window,
                    cx,
                );
            }
            cx.stop_propagation();
        }
    }

    fn handle_page_mouse_down(
        &mut self,
        page: u32,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let bounds = self.page_bounds.lock().get(&page).copied();
        let (x_pt, y_pt) = if let Some(bounds) = bounds {
            let local_x = f32::from(event.position.x - bounds.origin.x).max(0.0);
            let local_y = f32::from(event.position.y - bounds.origin.y).max(0.0);
            let scale = self.zoom.max(0.01);
            (local_x / scale, local_y / scale)
        } else {
            (0.0, 0.0)
        };

        let modifiers = ProtocolModifiers {
            shift: event.modifiers.shift,
            control: event.modifiers.control,
            alt: event.modifiers.alt,
            command: event.modifiers.platform,
        };
        let button = match event.button {
            MouseButton::Left => ProtocolMouseButton::Left,
            MouseButton::Middle => ProtocolMouseButton::Middle,
            MouseButton::Right => ProtocolMouseButton::Right,
            _ => ProtocolMouseButton::Left,
        };

        self.send_view_event(
            &ViewEvent::Click {
                page,
                x_pt,
                y_pt,
                modifiers,
                button,
            },
            window,
            cx,
        );
        cx.notify();
    }
}

impl Render for ExtensionViewItem {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.request_visible_tiles(window, false, cx);

        let theme = cx.theme();
        let bg_color = theme.colors().editor_background;
        let border_color = theme.colors().border_variant;
        let surface_bg = theme.colors().surface_background;

        let view_weak = cx.entity().downgrade();
        let on_action: Arc<dyn Fn(String, Option<String>, &mut Window, &mut App) + Send + Sync> =
            Arc::new(move |id, value, window, cx| {
                let _ = view_weak.update(cx, |this, cx| {
                    if id == "reload" {
                        this.reload(window, cx);
                        return;
                    }
                    if matches!(id.as_str(), "zoom_in" | "zoom_out" | "fit_width") {
                        this.handle_zoom_ui_action(&id, window, cx);
                        return;
                    }
                    this.send_view_event(&ViewEvent::UiAction { id, value }, window, cx);
                });
            });

        let toolbar_element = self.toolbar.as_ref().map(|toolbar| {
            div()
                .w_full()
                .px_3()
                .py_1p5()
                .border_b_1()
                .border_color(border_color)
                .bg(surface_bg)
                .child(render_ui_node(
                    toolbar,
                    &self.text_inputs,
                    Arc::clone(&on_action),
                    cx,
                ))
        });

        let sidebar_element = self.sidebar.as_ref().map(|sidebar| {
            div()
                .w(px(220.0))
                .h_full()
                .p_2()
                .border_r_1()
                .border_color(border_color)
                .bg(surface_bg)
                .child(render_ui_node(
                    sidebar,
                    &self.text_inputs,
                    Arc::clone(&on_action),
                    cx,
                ))
        });

        let mut pages_column = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(PAGE_GAP_PX))
            .py(px(PAGE_TOP_PADDING_PX))
            .px_4()
            .w_full();

        if self.page_layout.is_empty() {
            pages_column = pages_column.child(
                div()
                    .py_8()
                    .text_sm()
                    .text_color(theme.colors().text_muted)
                    .child("Loading document…"),
            );
        } else if let Some(virtual_window) = self.page_layout.virtualized_window(
            self.current_scroll_top(),
            self.current_viewport_height(),
            self.zoom,
            TILE_OVERSCAN_PAGES,
        ) {
            if virtual_window.top_spacer_px > 0.0 {
                pages_column = pages_column
                    .child(div().w_full().h(px(virtual_window.top_spacer_px)).flex_shrink_0());
            }

            let target_dpi = DEFAULT_DPI * self.zoom;
            let current_epoch = self.document_epoch;
            let pages = self.page_layout.pages();

            for page_index in virtual_window.render_start..=virtual_window.render_end {
                let page_dim = pages[page_index];
                let page_num = page_dim.page;
                let width_px = px(page_dim.width_pt * self.zoom);
                let height_px = px(page_dim.height_pt * self.zoom);
                let tile = self
                    .tile_cache
                    .best_for_page(page_num, target_dpi, current_epoch)
                    .map(|(image, _)| Arc::clone(image));
                let highlights = self
                    .overlays
                    .get(&page_num)
                    .map(|ov| ov.highlights.clone())
                    .unwrap_or_default();
                let page_bounds_ref = Arc::clone(&self.page_bounds);

                let mut page_box = div()
                    .id(("ext-view-page", page_num as usize))
                    .relative()
                    .w(width_px)
                    .h(height_px)
                    .flex_shrink_0()
                    .bg(gpui::white())
                    .border_1()
                    .border_color(border_color)
                    .overflow_hidden()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event, window, cx| {
                            this.handle_page_mouse_down(page_num, event, window, cx);
                        }),
                    )
                    .child(
                        canvas(
                            move |bounds, _window, _cx| {
                                page_bounds_ref.lock().insert(page_num, bounds);
                            },
                            |_, _, _, _| {},
                        )
                        .absolute()
                        .inset_0(),
                    );

                if let Some(render_image) = tile {
                    page_box = page_box.child(
                        img(ImageSource::Render(render_image))
                            .id(("ext-view-tile", page_num as usize))
                            .size_full(),
                    );
                } else {
                    page_box = page_box.child(
                        div()
                            .size_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_xs()
                            .text_color(theme.colors().text_muted)
                            .child(format!("Page {}", page_index + 1)),
                    );
                }

                for hl in highlights {
                    let color = tone_color(hl.tone, cx).opacity(hl.opacity.clamp(0.0, 1.0));
                    page_box = page_box.child(
                        div()
                            .absolute()
                            .left(px(hl.x_pt * self.zoom))
                            .top(px(hl.y_pt * self.zoom))
                            .w(px(hl.width_pt * self.zoom))
                            .h(px(hl.height_pt * self.zoom))
                            .bg(color)
                            .rounded_xs(),
                    );
                }

                pages_column = pages_column.child(page_box);
            }

            if virtual_window.bottom_spacer_px > 0.0 {
                pages_column = pages_column.child(
                    div()
                        .w_full()
                        .h(px(virtual_window.bottom_spacer_px))
                        .flex_shrink_0(),
                );
            }
        }

        let sidecar_disconnected = self.registered_view.sidecar_entry.is_some()
            && self.sidecar_client.as_ref().is_none_or(|c| c.is_closed());
        let element_bg = theme.colors().element_background;
        let element_hover = theme.colors().element_hover;
        let text_color = theme.colors().text;
        let status_bar = self.status.as_ref().map(|(message, tone)| {
            let mut bar = div()
                .w_full()
                .px_3()
                .py_1()
                .border_t_1()
                .border_color(border_color)
                .bg(surface_bg)
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .text_xs()
                .text_color(tone_color(*tone, cx))
                .child(message.clone());

            if sidecar_disconnected {
                bar = bar.child(
                    div()
                        .id("ext-view-reload-sidecar")
                        .px_2()
                        .py_0p5()
                        .rounded_sm()
                        .border_1()
                        .border_color(border_color)
                        .bg(element_bg)
                        .hover(move |style| style.bg(element_hover))
                        .cursor_pointer()
                        .text_color(text_color)
                        .child("Reload")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.reload(window, cx);
                        })),
                );
            }

            bar
        });

        div()
            .track_focus(&self.focus_handle(cx))
            .key_context("ExtensionView")
            .on_action(cx.listener(|this, _: &ZoomIn, window, cx| {
                this.handle_zoom_ui_action("zoom_in", window, cx);
            }))
            .on_action(cx.listener(|this, _: &ZoomOut, window, cx| {
                this.handle_zoom_ui_action("zoom_out", window, cx);
            }))
            .on_action(cx.listener(|this, _: &FitWidth, window, cx| {
                this.handle_zoom_ui_action("fit_width", window, cx);
            }))
            .on_action(cx.listener(|this, _: &NextPage, window, cx| {
                this.send_view_event(
                    &ViewEvent::UiAction {
                        id: "next_page".to_owned(),
                        value: None,
                    },
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &PrevPage, window, cx| {
                this.send_view_event(
                    &ViewEvent::UiAction {
                        id: "prev_page".to_owned(),
                        value: None,
                    },
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &Reload, window, cx| {
                this.reload(window, cx);
            }))
            .on_key_down(cx.listener(Self::handle_key_down))
            .size_full()
            .flex()
            .flex_col()
            .bg(bg_color)
            .children(toolbar_element)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_row()
                    .children(sidebar_element)
                    .child({
                        let viewport_size_ref = Arc::clone(&self.last_viewport_size);
                        let resize_client = self.sidecar_client.clone();
                        let view_weak_for_resize = cx.entity().downgrade();
                        let is_pure_wasm = self.registered_view.sidecar_entry.is_none();
                        div()
                            .id("extension-view-viewport")
                            .relative()
                            .flex_1()
                            .h_full()
                            .overflow_scroll()
                            .track_scroll(&self.scroll_handle)
                            .on_scroll(cx.listener(
                                |this, event: &ScrollEvent, window, cx| {
                                    if event.modifiers.control || event.modifiers.platform {
                                        let delta_y = match event.delta {
                                            ScrollDelta::Lines(lines) => lines.y,
                                            ScrollDelta::Pixels(pixels) => f32::from(pixels.y),
                                        };
                                        if delta_y > 0.0 {
                                            this.apply_interactive_zoom(
                                                this.zoom + ZOOM_STEP_WHEEL,
                                                window,
                                                cx,
                                            );
                                            cx.stop_propagation();
                                        } else if delta_y < 0.0 {
                                            this.apply_interactive_zoom(
                                                this.zoom - ZOOM_STEP_WHEEL,
                                                window,
                                                cx,
                                            );
                                            cx.stop_propagation();
                                        }
                                        return;
                                    }
                                    let previous_visible = this.last_visible_indices;
                                    this.request_visible_tiles(window, false, cx);
                                    if this.last_visible_indices != previous_visible {
                                        cx.notify();
                                    }
                                    cx.defer_in(window, |this, window, cx| {
                                        let before = this.last_visible_indices;
                                        this.request_visible_tiles(window, false, cx);
                                        if this.last_visible_indices != before {
                                            cx.notify();
                                        }
                                    });
                                },
                            ))
                            .child(
                                canvas(
                                    move |bounds, window, cx| {
                                        let width_px = f32::from(bounds.size.width);
                                        let height_px = f32::from(bounds.size.height);
                                        let mut prev = viewport_size_ref.lock();
                                        if (prev.0 - width_px).abs() > 2.0
                                            || (prev.1 - height_px).abs() > 2.0
                                        {
                                            let height_changed = (prev.1 - height_px).abs() > 2.0;
                                            *prev = (width_px, height_px);
                                            let scale_factor = window.scale_factor();
                                            let resize_event = ViewEvent::Resize {
                                                width_px,
                                                height_px,
                                                scale_factor,
                                            };
                                            if let Some(client) = &resize_client {
                                                let _ = client.send_view_event(&resize_event);
                                                if height_changed {
                                                    let view_weak = view_weak_for_resize.clone();
                                                    window.defer(cx, move |window, cx| {
                                                        let _ = view_weak.update(cx, |this, cx| {
                                                            let before = this.last_visible_indices;
                                                            this.request_visible_tiles(
                                                                window, false, cx,
                                                            );
                                                            if this.last_visible_indices != before {
                                                                cx.notify();
                                                            }
                                                        });
                                                    });
                                                }
                                            } else if is_pure_wasm {
                                                let view_weak = view_weak_for_resize.clone();
                                                window.defer(cx, move |window, cx| {
                                                    let _ = view_weak.update(cx, |this, cx| {
                                                        this.send_view_event(
                                                            &resize_event,
                                                            window,
                                                            cx,
                                                        );
                                                        if height_changed {
                                                            let before = this.last_visible_indices;
                                                            this.request_visible_tiles(
                                                                window, false, cx,
                                                            );
                                                            if this.last_visible_indices != before {
                                                                cx.notify();
                                                            }
                                                        }
                                                    });
                                                });
                                            }
                                        }
                                    },
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .inset_0(),
                            )
                            .child(pages_column)
                    }),
            )
            .children(status_bar)
    }
}

impl Item for ExtensionViewItem {
    type Event = ExtensionViewEvent;

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        match event {
            ExtensionViewEvent::TitleChanged => {
                f(ItemEvent::UpdateTab);
            }
        }
    }

    fn added_to_workspace(
        &mut self,
        workspace: &mut Workspace,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.workspace = Some(workspace.weak_handle());
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        if let Some(doc_item) = &self.document_item {
            f(doc_item.entity_id(), doc_item.read(cx));
        }
    }

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        self.title.clone()
    }

    fn tab_tooltip_text(&self, _cx: &App) -> Option<SharedString> {
        if let Some(abs_path) = &self.abs_path {
            Some(abs_path.to_string_lossy().into_owned().into())
        } else {
            Some(self.uri.clone().into())
        }
    }

    fn tab_icon(&self, _window: &Window, cx: &App) -> Option<Icon> {
        let path = self.abs_path.as_ref()?;
        FileIcons::get_icon(path, cx).map(Icon::from_path)
    }

    fn can_split(&self) -> bool {
        false
    }

    fn buffer_kind(&self, _cx: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }
}

impl ProjectItem for ExtensionViewItem {
    type Item = ExtensionDocumentItem;

    fn for_project_item(
        project: Entity<Project>,
        _pane: Option<&Pane>,
        item: Entity<Self::Item>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self
    where
        Self: Sized,
    {
        Self::new(item, project, window, cx)
    }

    fn for_broken_project_item(
        abs_path: &Path,
        is_local: bool,
        e: &anyhow::Error,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<InvalidItemView>
    where
        Self: Sized,
    {
        Some(InvalidItemView::new(abs_path, is_local, e, window, cx))
    }
}

/// Parses a JSON payload returned by a pure-WASM extension into one or more [`HostCommand`]s.
///
/// Accepts either a JSON array (`Vec<HostCommand>`) or a single [`HostCommand`] object.
pub(crate) fn parse_wasm_host_commands(json: &str) -> Result<Vec<HostCommand>> {
    let trimmed = json.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<HostCommand>>(trimmed)
            .context("failed to deserialize HostCommand array from WASM extension")
    } else {
        let single = serde_json::from_str::<HostCommand>(trimmed)
            .context("failed to deserialize HostCommand from WASM extension")?;
        Ok(vec![single])
    }
}

fn is_zoom_action_id(id: &str) -> bool {
    let lower = id.to_ascii_lowercase();
    lower.contains("zoom") || lower.contains("fit") || lower.contains("scale")
}

fn validate_tile_dimensions(width: u32, height: u32) -> Result<usize> {
    ensure!(
        width > 0 && height > 0 && width <= MAX_TILE_DIMENSION && height <= MAX_TILE_DIMENSION,
        "tile dimensions {width}x{height} are out of bounds (max {MAX_TILE_DIMENSION}x{MAX_TILE_DIMENSION})"
    );
    let byte_len = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .context("tile dimensions overflow byte size")?;
    ensure!(
        byte_len <= MAX_TILE_BYTES,
        "tile byte size {byte_len} exceeds maximum allowed {MAX_TILE_BYTES} bytes"
    );
    Ok(byte_len)
}

pub(crate) fn swizzle_rgba_to_bgra_in_place(bytes: &mut [u8]) {
    for pixel in bytes.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
}

/// Decodes a [`TilePayload`] into a GPUI [`RenderImage`] and its RGBA/BGRA byte size.
pub(crate) fn decode_tile_to_render_image(tile: &TilePayload) -> Result<(Arc<RenderImage>, usize)> {
    let mut rgba = match tile {
        TilePayload::SharedMemory {
            path,
            offset,
            len,
            width,
            height,
        } => {
            let expected_len = validate_tile_dimensions(*width, *height)?;
            ensure!(
                *len == expected_len,
                "shared memory tile byte length {len} does not match expected {expected_len} for {width}x{height}"
            );
            let bytes = read_shm_tile(path, *offset, *len)?;
            image::RgbaImage::from_raw(*width, *height, bytes)
                .context("shared memory tile dimensions do not match RGBA buffer length")?
        }
        TilePayload::InlineRgbaBase64 {
            data,
            width,
            height,
        } => {
            let expected_len = validate_tile_dimensions(*width, *height)?;
            ensure!(
                data.len() <= (MAX_TILE_BYTES / 3 + 1) * 4,
                "inline RGBA base64 payload exceeds maximum allowed size"
            );
            let bytes = tile
                .decode_inline_bytes()?
                .context("expected inline RGBA bytes")?;
            ensure!(
                bytes.len() == expected_len,
                "inline RGBA tile byte length {} does not match expected {expected_len} for {width}x{height}",
                bytes.len()
            );
            image::RgbaImage::from_raw(*width, *height, bytes)
                .context("inline RGBA tile dimensions do not match buffer length")?
        }
        TilePayload::InlinePngBase64 { data } => {
            ensure!(
                data.len() <= MAX_TILE_BYTES,
                "inline PNG base64 payload length {} exceeds maximum allowed {MAX_TILE_BYTES} bytes",
                data.len()
            );
            let png_bytes = tile
                .decode_inline_bytes()?
                .context("expected inline PNG bytes")?;
            let decoded = image::load_from_memory(&png_bytes)
                .context("failed to decode inline PNG tile")?;
            validate_tile_dimensions(decoded.width(), decoded.height())?;
            decoded.to_rgba8()
        }
    };

    let byte_size = rgba.as_raw().len();
    // GPUI uploads RenderImage frames as BGRA8 textures.
    swizzle_rgba_to_bgra_in_place(rgba.as_mut());

    Ok((
        Arc::new(RenderImage::new(smallvec![image::Frame::new(rgba)])),
        byte_size,
    ))
}

/// Opens a file in `workspace` and jumps to `(line, column)` (1-based).
pub(crate) fn open_location_in_workspace(
    workspace: WeakEntity<Workspace>,
    abs_path: PathBuf,
    line: u32,
    column: u32,
    focus: bool,
    window: &mut Window,
    cx: &mut App,
) {
    window
        .spawn(cx, async move |cx| {
            let opened = workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_paths(
                        vec![abs_path],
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
                && let Some(editor) = item.downcast::<Editor>().map(|editor| editor.downgrade())
            {
                let row = line.saturating_sub(1);
                let col = column.saturating_sub(1);
                editor.update_in(cx, |editor, window, cx| {
                    let snapshot = editor.buffer().read(cx).snapshot(cx);
                    let target = snapshot.clip_point(Point::new(row, col), Bias::Left);
                    let anchor = snapshot.anchor_before(target);
                    editor.change_selections(
                        SelectionEffects::scroll(Autoscroll::center()).unfold(),
                        window,
                        cx,
                        |s| s.select_anchor_ranges([anchor..anchor]),
                    );
                    if focus {
                        editor.focus_handle(cx).focus(window, cx);
                    }
                    cx.notify();
                })?;
            }
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
}

/// Opens an [`ExtensionViewItem`] for `(view_id, uri)` in `workspace`, optionally split to the side.
pub(crate) fn open_custom_view_in_workspace(
    workspace: WeakEntity<Workspace>,
    view_id: String,
    uri: String,
    split: bool,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace_entity) = workspace.upgrade() else {
        return;
    };
    workspace_entity.update(cx, |workspace, cx| {
        open_custom_view_on_workspace(workspace, view_id, uri, split, window, cx);
    });
}

/// Opens an [`ExtensionViewItem`] directly on an already-borrowed [`Workspace`].
pub(crate) fn open_custom_view_on_workspace(
    workspace: &mut Workspace,
    view_id: String,
    uri: String,
    split: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let workspace_weak = workspace.weak_handle();
    let active_pane = workspace.active_pane().clone();
    let target_pane = if split {
        workspace.adjacent_pane_of(&active_pane, window, cx)
    } else {
        active_pane
    };

    // Reuse an already-open view with the same view_id and uri in the target pane.
    let existing_idx = {
        let pane = target_pane.read(cx);
        pane.items_of_type::<ExtensionViewItem>()
            .find(|view| {
                let v = view.read(cx);
                v.view_id() == view_id && v.uri() == uri
            })
            .and_then(|view| pane.index_for_item(&view))
    };

    if let Some(idx) = existing_idx {
        target_pane.update(cx, |pane, cx| {
            pane.activate_item(idx, true, !split, window, cx);
        });
        return;
    }

    match ExtensionViewItem::open_virtual(&view_id, uri, project, workspace_weak, window, cx) {
        Ok(view) => {
            target_pane.update(cx, |pane, cx| {
                pane.add_item(Box::new(view), true, !split, None, window, cx);
            });
        }
        Err(err) => {
            log::warn!("failed to open custom view '{view_id}': {err:#}");
        }
    }
}

/// Executes an LSP request (currently `workspace/executeCommand`) against a running language server.
pub(crate) fn send_lsp_request_in_project(
    project: &Entity<Project>,
    language_server: &str,
    method: &str,
    params: serde_json::Value,
    cx: &mut App,
) {
    if method != "workspace/executeCommand" {
        log::debug!(
            "ignoring unsupported extension LSP request method '{method}' for server '{language_server}'"
        );
        return;
    }

    let Some(command) = params
        .get("command")
        .and_then(|value| value.as_str())
        .map(ToOwned::to_owned)
    else {
        log::warn!("workspace/executeCommand missing 'command' field in params");
        return;
    };

    let arguments = params
        .get("arguments")
        .and_then(|value| value.as_array())
        .cloned()
        .unwrap_or_default();

    let server_id = project
        .read(cx)
        .language_server_statuses(cx)
        .find(|(_, status)| status.name.0.as_ref().eq_ignore_ascii_case(language_server))
        .map(|(id, _)| id);

    let Some(server_id) = server_id else {
        log::debug!(
            "no running language server named '{language_server}' for command '{command}'"
        );
        return;
    };

    let lsp_store = project.read(cx).lsp_store();
    let task = lsp_store.update(cx, |lsp_store, cx| {
        lsp_store.execute_lsp_command(server_id, command.clone(), arguments, cx)
    });

    cx.spawn(async move |_cx| {
        if let Err(err) = task.await {
            log::warn!("extension LSP command '{command}' failed: {err:#}");
        }
    })
    .detach();
}

fn uri_to_path(uri: &str) -> Option<PathBuf> {
    if let Some(rest) = uri.strip_prefix("file://") {
        return Some(PathBuf::from(rest));
    }
    let (_, rest) = uri.split_once("://")?;
    if rest.starts_with('/') {
        Some(PathBuf::from(rest))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pages(count: u32, width_pt: f32, height_pt: f32) -> Vec<PageDimensions> {
        (1..=count)
            .map(|page| PageDimensions {
                page,
                width_pt,
                height_pt,
            })
            .collect()
    }

    #[test]
    fn page_layout_index_virtualized_spacers_match_non_virtualized_positions() {
        let mut pages = Vec::new();
        for page in 1..=200 {
            let (width_pt, height_pt) = if page % 5 == 0 {
                (841.89, 595.28)
            } else {
                (612.0, 792.0)
            };
            pages.push(PageDimensions {
                page,
                width_pt,
                height_pt,
            });
        }

        let mut layout = PageLayoutIndex::default();
        layout.set_pages(pages.clone());

        for &zoom in &[0.5_f32, 1.0, 1.5, 2.25] {
            let full_content_height: f64 = pages
                .iter()
                .map(|p| (p.height_pt as f64) * (zoom as f64))
                .sum::<f64>()
                + ((pages.len() - 1) as f64) * (PAGE_GAP_PX as f64);

            for &scroll_top in &[0.0_f32, 500.0, 12_345.0, 80_000.0, full_content_height as f32] {
                let win = layout
                    .virtualized_window(scroll_top, 900.0, zoom, TILE_OVERSCAN_PAGES)
                    .expect("non-empty document should produce a virtualized window");

                // Only visible ± overscan pages are materialized (constant bounded count).
                let rendered_count = win.render_end - win.render_start + 1;
                assert!(
                    rendered_count <= 12,
                    "expected small virtualized slice for 200-page PDF, got {rendered_count}"
                );

                // Reconstruct total column height with top/bottom spacers and verify subpixel equivalence.
                let mut reconstructed_height = 0.0_f64;
                let mut child_count = 0usize;
                if win.top_spacer_px > 0.0 {
                    reconstructed_height += win.top_spacer_px as f64;
                    child_count += 1;
                }
                let first_rendered_top_inside_column = if child_count > 0 {
                    reconstructed_height + PAGE_GAP_PX as f64
                } else {
                    0.0
                };
                for idx in win.render_start..=win.render_end {
                    if child_count > 0 {
                        reconstructed_height += PAGE_GAP_PX as f64;
                    }
                    reconstructed_height += (pages[idx].height_pt as f64) * (zoom as f64);
                    child_count += 1;
                }
                if win.bottom_spacer_px > 0.0 {
                    reconstructed_height += PAGE_GAP_PX as f64 + win.bottom_spacer_px as f64;
                }

                assert!(
                    (reconstructed_height - full_content_height).abs() < 0.1,
                    "total virtualized height mismatch at zoom={zoom} scroll={scroll_top}: {reconstructed_height} vs {full_content_height}"
                );

                let expected_first_top =
                    (layout.top_px_for_index(win.render_start, zoom) - PAGE_TOP_PADDING_PX) as f64;
                assert!(
                    (first_rendered_top_inside_column - expected_first_top).abs() < 0.1,
                    "first rendered page Y offset mismatch at zoom={zoom} scroll={scroll_top}: {first_rendered_top_inside_column} vs {expected_first_top}"
                );
            }
        }
    }

    #[test]
    fn page_layout_index_visible_range_and_prioritized_prefetch_order() {
        let mut layout = PageLayoutIndex::default();
        layout.set_pages(make_pages(20, 612.0, 792.0));

        // Scroll directly to page 10 (index 9).
        let page10_top = layout.page_y_offset(10, 1.0);
        let (first, last) = layout
            .visible_index_range(page10_top + 10.0, 900.0, 1.0)
            .unwrap();
        assert_eq!((first, last), (9, 10));

        // Visible pages [10, 11] must precede prefetch pages [12, 9, 13, 8].
        let prioritized = layout.prioritized_request_pages(first, last, 2);
        assert_eq!(prioritized, vec![10, 11, 12, 9, 13, 8]);
    }

    #[test]
    fn host_tile_cache_lru_eviction_by_count_and_byte_budget() {
        // Max 4 entries, max 250 bytes -> inserting 3 x 100-byte tiles must evict LRU.
        let mut cache: HostTileCache<&'static str> = HostTileCache::new(4, 250);
        assert!(cache.insert(1, 144.0, 1, 100, "p1").is_empty());
        assert!(cache.insert(2, 144.0, 1, 100, "p2").is_empty());
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 200);

        // Touch page 1 so page 2 becomes LRU.
        let (val, exact) = cache.best_for_page(1, 144.0, 1).unwrap();
        assert_eq!(*val, "p1");
        assert!(exact);

        // Inserting page 3 (100 bytes) exceeds 250-byte budget and evicts page 2.
        let evicted = cache.insert(3, 144.0, 1, 100, "p3");
        assert_eq!(evicted, vec!["p2"]);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 200);
        assert!(!cache.has_any_for_page(2));
        assert!(cache.has_fresh_exact(1, 144.0, 1));
        assert!(cache.has_fresh_exact(3, 144.0, 1));
    }

    #[test]
    fn host_tile_cache_fallback_prefers_current_epoch_and_closest_dpi() {
        let mut cache: HostTileCache<&'static str> = HostTileCache::new(8, 10_000);
        cache.insert(1, 144.0, 1, 100, "epoch1_144");
        cache.insert(1, 216.0, 1, 100, "epoch1_216");

        // During interactive zoom to 180 DPI (equidistant from 144 and 216), prefer higher DPI (216) for sharper downscale.
        let (val, exact) = cache.best_for_page(1, 180.0, 1).unwrap();
        assert_eq!(*val, "epoch1_216");
        assert!(!exact);

        // After live reload (epoch 2), old epoch tile stays visible as non-exact fallback (zero flash).
        assert!(!cache.has_fresh_exact(1, 144.0, 2));
        let (fallback, exact_after_reload) = cache.best_for_page(1, 144.0, 2).unwrap();
        assert_eq!(*fallback, "epoch1_144");
        assert!(!exact_after_reload);

        // Once fresh epoch-2 tile arrives at 288 DPI, fallback prefers epoch-2 over stale epoch-1.
        cache.insert(1, 288.0, 2, 100, "epoch2_288");
        let (fresh_fallback, _) = cache.best_for_page(1, 144.0, 2).unwrap();
        assert_eq!(*fresh_fallback, "epoch2_288");
    }

    #[test]
    fn compute_anchored_zoom_scroll_preserves_viewport_center() {
        // Viewport height 800, scrolled down 1000 px -> center is at 1400 px.
        // Doubling zoom from 1.0 -> 2.0 should move center to 2800 px -> scroll_top = 2400 px (offset_y = -2400).
        let (new_x, new_y) = compute_anchored_zoom_scroll(-20.0, -1000.0, 800.0, 1.0, 2.0);
        assert!((new_x - (-40.0)).abs() < 0.01);
        assert!((new_y - (-2400.0)).abs() < 0.01);
    }

    #[test]
    fn swizzle_rgba_to_bgra_in_place_swaps_red_and_blue() {
        let mut pixels = vec![10, 20, 30, 255, 200, 100, 50, 128];
        swizzle_rgba_to_bgra_in_place(&mut pixels);
        assert_eq!(pixels, vec![30, 20, 10, 255, 50, 100, 200, 128]);
    }
}
