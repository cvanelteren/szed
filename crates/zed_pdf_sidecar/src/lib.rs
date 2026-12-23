//! Zed PDF viewer sidecar speaking the generic `extension_sidecar` JSON-RPC 2.0 protocol.
//!
//! Reads [`ViewEvent`] notifications (and optional requests) from stdin and emits
//! [`HostCommand`] notifications to stdout, transferring rendered RGBA8 page tiles
//! through [`ShmTileWriter`].

pub mod backend;

use crate::backend::PdfBackend;
use anyhow::{Context as _, Result};
use extension_sidecar::{
    HOST_COMMAND_METHOD, HighlightRect, HostCommand, JsonRpcError, JsonRpcMessage,
    JsonRpcNotification, JsonRpcResponse, PageDimensions, ShmTileWriter, TextBox, TilePayload,
    UiAlign, UiNode, UiTone, VIEW_EVENT_METHOD, ViewEvent, error_codes,
};
use lru::LruCache;
use parking_lot::{Condvar, Mutex};
use serde_json::json;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::{BufRead, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Base rasterization DPI at 100% zoom (`scale = 1.0`).
pub const BASE_DPI: f32 = 144.0;
/// Minimum supported zoom factor.
pub const MIN_SCALE: f32 = 0.25;
/// Maximum supported zoom factor.
pub const MAX_SCALE: f32 = 4.0;
/// Minimum physical rasterization DPI passed to the PDF backend.
const MIN_RENDER_DPI: f32 = 72.0;
/// Maximum physical rasterization DPI passed to the PDF backend.
const MAX_RENDER_DPI: f32 = 432.0;
/// Maximum number of concurrent page-rendering worker threads for parallel backends.
const MAX_PARALLEL_RENDERS: usize = 4;
/// Zoom increment/decrement applied by toolbar `+` / `-` buttons.
pub const ZOOM_STEP: f32 = 0.25;
/// Number of initial pages pre-rendered immediately upon opening a PDF.
const INITIAL_PREFETCH_PAGES: u32 = 3;
/// Default opacity for search highlights.
const SEARCH_HIGHLIGHT_OPACITY: f32 = 0.4;
/// Default opacity for SyncTeX / forward-search highlights.
const EXTENSION_HIGHLIGHT_OPACITY: f32 = 0.35;
/// Pulse duration in milliseconds for extension-driven highlights.
const EXTENSION_HIGHLIGHT_PULSE_MS: u32 = 1500;
/// Default maximum number of rendered tiles kept in the sidecar LRU cache.
pub const DEFAULT_SIDECAR_CACHE_MAX_TILES: usize = 48;
/// Default maximum RGBA memory budget (128 MiB) kept in the sidecar LRU cache.
pub const DEFAULT_SIDECAR_CACHE_MAX_BYTES: usize = 128 * 1024 * 1024;

/// Cache key identifying a rendered page at a quantized rasterization DPI (0.5 DPI step).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TileCacheKey {
    pub page: u32,
    pub raster_dpi_half: u32,
}

impl TileCacheKey {
    pub fn new(page: u32, render_dpi: f32) -> Self {
        let raster_dpi_half = if render_dpi.is_finite() && render_dpi > 0.0 {
            (render_dpi * 2.0).round() as u32
        } else {
            (BASE_DPI * 2.0) as u32
        };
        Self {
            page,
            raster_dpi_half,
        }
    }
}

#[derive(Clone)]
struct CachedRenderedTile {
    width: u32,
    height: u32,
    rgba: Arc<Vec<u8>>,
    shm_payload: Option<TilePayload>,
    byte_size: usize,
}

/// Bounded LRU cache of rendered RGBA page tiles with live SHM descriptor reuse.
pub struct RenderedTileCache {
    entries: LruCache<TileCacheKey, CachedRenderedTile>,
    max_bytes: usize,
    total_bytes: usize,
    hits: u64,
    misses: u64,
}

impl RenderedTileCache {
    /// Creates a new cache bounded by both `max_tiles` and `max_bytes`.
    pub fn new(max_tiles: usize, max_bytes: usize) -> Self {
        let capacity = NonZeroUsize::new(max_tiles.max(1)).unwrap_or(NonZeroUsize::MIN);
        Self {
            entries: LruCache::new(capacity),
            max_bytes: max_bytes.max(1),
            total_bytes: 0,
            hits: 0,
            misses: 0,
        }
    }

    /// Returns the number of cached tiles.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if no tiles are cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns total RGBA bytes currently retained in the cache.
    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    /// Returns the cumulative number of cache hits.
    pub fn hits(&self) -> u64 {
        self.hits
    }

    /// Returns the cumulative number of cache misses.
    pub fn misses(&self) -> u64 {
        self.misses
    }

    /// Drops all cached tiles and resets byte accounting.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }

    /// Looks up a cached tile and returns a valid [`TilePayload`], reusing its
    /// live SHM descriptor when still retained by `shm`, or re-writing the cached
    /// RGBA buffer to `shm` without re-invoking the PDF backend.
    pub fn get_or_rewrite_shm(
        &mut self,
        key: TileCacheKey,
        shm: &mut ShmTileWriter,
    ) -> Result<Option<TilePayload>> {
        let Some(entry) = self.entries.get_mut(&key) else {
            self.misses += 1;
            return Ok(None);
        };
        self.hits += 1;

        if let Some(TilePayload::SharedMemory { path, .. }) = entry.shm_payload.as_ref() {
            if shm.is_segment_live(path) {
                return Ok(entry.shm_payload.clone());
            }
        }

        let payload = shm.write_tile(&entry.rgba, entry.width, entry.height)?;
        entry.shm_payload = Some(payload.clone());
        Ok(Some(payload))
    }

    /// Inserts a newly rendered tile into the cache, evicting LRU entries as
    /// needed to stay within the configured count and byte budgets.
    pub fn insert(
        &mut self,
        key: TileCacheKey,
        width: u32,
        height: u32,
        rgba: Arc<Vec<u8>>,
        shm_payload: Option<TilePayload>,
    ) {
        let byte_size = rgba.len();
        if let Some(previous) = self.entries.pop(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.byte_size);
        }

        if byte_size > self.max_bytes {
            return;
        }

        while self.total_bytes.saturating_add(byte_size) > self.max_bytes {
            let Some((_, evicted)) = self.entries.pop_lru() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(evicted.byte_size);
        }

        if let Some((_, evicted)) = self.entries.push(
            key,
            CachedRenderedTile {
                width,
                height,
                rgba,
                shm_payload,
                byte_size,
            },
        ) {
            self.total_bytes = self.total_bytes.saturating_sub(evicted.byte_size);
        }
        self.total_bytes = self.total_bytes.saturating_add(byte_size);
    }
}

/// Deferred page rasterization request produced by control-plane event handling.
#[derive(Debug, Clone)]
pub struct PendingRenderBatch {
    pub document_epoch: u64,
    pub path: PathBuf,
    pub pages: Vec<u32>,
    pub logical_dpi: f32,
    pub render_dpi: f32,
    pub emit_search_overlays: bool,
}

/// Stateful PDF viewer sidecar session parameterized by a [`PdfBackend`].
pub struct PdfSidecarSession<B: PdfBackend> {
    backend: B,
    shm: ShmTileWriter,
    tile_cache: RenderedTileCache,
    document_epoch: u64,
    current_path: Option<PathBuf>,
    current_uri: Option<String>,
    pages: Vec<PageDimensions>,
    scale: f32,
    active_page: u32,
    viewport_width_px: Option<f32>,
    scale_factor: f32,
    search_query: String,
    search_matches: Vec<HighlightRect>,
    text_boxes_cache: HashMap<u32, Vec<TextBox>>,
    visible_pages: BTreeSet<u32>,
}

impl<B: PdfBackend> PdfSidecarSession<B> {
    /// Creates a new session using the default shared-memory tile directory.
    pub fn new(backend: B) -> Result<Self> {
        let shm = ShmTileWriter::new()?;
        Ok(Self::with_shm_writer(backend, shm))
    }

    /// Creates a new session with an explicit [`ShmTileWriter`] (useful in tests).
    pub fn with_shm_writer(backend: B, shm: ShmTileWriter) -> Self {
        Self {
            backend,
            shm,
            tile_cache: RenderedTileCache::new(
                DEFAULT_SIDECAR_CACHE_MAX_TILES,
                DEFAULT_SIDECAR_CACHE_MAX_BYTES,
            ),
            document_epoch: 0,
            current_path: None,
            current_uri: None,
            pages: Vec::new(),
            scale: 1.0,
            active_page: 1,
            viewport_width_px: None,
            scale_factor: 2.0,
            search_query: String::new(),
            search_matches: Vec::new(),
            text_boxes_cache: HashMap::new(),
            visible_pages: BTreeSet::new(),
        }
    }

    /// Overrides the sidecar LRU tile cache capacity (useful in tests).
    pub fn with_tile_cache_limits(mut self, max_tiles: usize, max_bytes: usize) -> Self {
        self.tile_cache = RenderedTileCache::new(max_tiles, max_bytes);
        self
    }

    /// Returns the currently loaded PDF path, if any.
    pub fn current_path(&self) -> Option<&Path> {
        self.current_path.as_deref()
    }

    /// Returns the currently loaded page dimensions.
    pub fn pages(&self) -> &[PageDimensions] {
        &self.pages
    }

    /// Returns the current zoom scale (`1.0` = 100%).
    pub fn scale(&self) -> f32 {
        self.scale
    }

    /// Returns the effective rasterization DPI (`144.0 * scale`).
    pub fn current_dpi(&self) -> f32 {
        BASE_DPI * self.scale
    }

    /// Returns the 1-indexed active page.
    pub fn active_page(&self) -> u32 {
        self.active_page
    }

    /// Returns the current search query.
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    /// Returns the current search highlight matches.
    pub fn search_matches(&self) -> &[HighlightRect] {
        &self.search_matches
    }

    /// Returns the sidecar rendered-tile LRU cache statistics.
    pub fn tile_cache(&self) -> &RenderedTileCache {
        &self.tile_cache
    }

    /// Returns the current document reload/open epoch.
    pub fn document_epoch(&self) -> u64 {
        self.document_epoch
    }

    /// Handles a single [`ViewEvent`] synchronously and returns all resulting [`HostCommand`]s.
    pub fn handle_event(&mut self, event: ViewEvent) -> Vec<HostCommand> {
        let (mut commands, pending_batch) = self.handle_event_control(event);
        if let Some(batch) = pending_batch {
            self.render_batch_sync(&batch, &mut commands);
        }
        commands
    }

    /// Handles the fast control-plane part of a [`ViewEvent`], returning immediate
    /// [`HostCommand`]s and an optional [`PendingRenderBatch`] for cache lookup /
    /// asynchronous background rasterization.
    pub fn handle_event_control(
        &mut self,
        event: ViewEvent,
    ) -> (Vec<HostCommand>, Option<PendingRenderBatch>) {
        match event {
            ViewEvent::Open { uri, path } => self.handle_open(uri, path),
            ViewEvent::Reload => self.handle_reload(),
            ViewEvent::Resize {
                width_px,
                height_px: _,
                scale_factor,
            } => {
                self.viewport_width_px = Some(width_px);
                if scale_factor.is_finite() {
                    self.scale_factor = scale_factor.clamp(1.0, 3.0);
                }
                (Vec::new(), None)
            }
            ViewEvent::RequestTiles { pages, dpi } => self.handle_request_tiles(pages, dpi),
            ViewEvent::Zoom { scale } => self.handle_zoom(scale),
            ViewEvent::Click {
                page,
                x_pt,
                y_pt,
                modifiers,
                button: _,
            } => {
                if modifiers.control || modifiers.command {
                    let path_value = self
                        .current_path
                        .as_ref()
                        .map(|path| path.to_string_lossy().into_owned());
                    (
                        vec![HostCommand::EmitExtensionMessage {
                            target_extension: None,
                            method: "pdf.clicked".to_owned(),
                            params: json!({
                                "path": path_value,
                                "page": page,
                                "x_pt": x_pt,
                                "y_pt": y_pt,
                            }),
                        }],
                        None,
                    )
                } else {
                    (Vec::new(), None)
                }
            }
            ViewEvent::UiAction { id, value } => self.handle_ui_action(&id, value),
            ViewEvent::Search { query } => (self.handle_search(query), None),
            ViewEvent::EditorEvent { .. } => (Vec::new(), None),
            ViewEvent::ExtensionMessage {
                from_extension: _,
                method,
                params,
            } => self.handle_extension_message(&method, params),
            ViewEvent::RunCommand { .. } => (Vec::new(), None),
        }
    }

    fn handle_open(
        &mut self,
        uri: String,
        path: Option<String>,
    ) -> (Vec<HostCommand>, Option<PendingRenderBatch>) {
        let Some(resolved_path) = path
            .map(PathBuf::from)
            .or_else(|| path_from_file_uri(&uri))
        else {
            return (
                vec![HostCommand::ShowStatus {
                    message: format!("Cannot resolve PDF file path from URI `{uri}`"),
                    tone: UiTone::Error,
                }],
                None,
            );
        };

        self.backend.invalidate_document(&resolved_path);
        let pages = match self.backend.page_dimensions(&resolved_path) {
            Ok(pages) => pages,
            Err(err) => {
                return (
                    vec![HostCommand::ShowStatus {
                        message: format!("Failed to open PDF: {err}"),
                        tone: UiTone::Error,
                    }],
                    None,
                );
            }
        };

        self.document_epoch = self.document_epoch.wrapping_add(1);
        self.tile_cache.clear();
        self.text_boxes_cache.clear();
        self.search_query.clear();
        self.search_matches.clear();
        self.visible_pages.clear();

        let title = resolved_path
            .file_name()
            .and_then(|name| name.to_str())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| "PDF Viewer".to_owned());

        self.current_path = Some(resolved_path.clone());
        self.current_uri = Some(uri);
        self.pages = pages;
        self.scale = 1.0;
        self.active_page = 1;

        let commands = vec![
            HostCommand::SetTitle { title },
            HostCommand::SetPages {
                pages: self.pages.clone(),
                preserve_scroll: false,
            },
            self.build_chrome_command(),
        ];

        let initial_count = INITIAL_PREFETCH_PAGES.min(self.pages.len() as u32);
        let initial_pages: Vec<u32> = (1..=initial_count).collect();
        for &page in &initial_pages {
            self.visible_pages.insert(page);
        }

        let batch = self.build_render_batch(resolved_path, initial_pages, self.current_dpi());
        (commands, batch)
    }

    fn handle_reload(&mut self) -> (Vec<HostCommand>, Option<PendingRenderBatch>) {
        let Some(path) = self.current_path.clone() else {
            return (
                vec![HostCommand::ShowStatus {
                    message: "No PDF document is currently open".to_owned(),
                    tone: UiTone::Warning,
                }],
                None,
            );
        };

        self.backend.invalidate_document(&path);
        let pages = match self.backend.page_dimensions(&path) {
            Ok(pages) => pages,
            Err(err) => {
                return (
                    vec![HostCommand::ShowStatus {
                        message: format!("Failed to reload PDF: {err}"),
                        tone: UiTone::Error,
                    }],
                    None,
                );
            }
        };

        // Do not unlink SHM segments eagerly on reload: the host may still be
        // reading an in-flight tile on a background thread. `ShmTileWriter`
        // bounds retained segments automatically via ring rotation.
        self.document_epoch = self.document_epoch.wrapping_add(1);
        self.tile_cache.clear();
        self.text_boxes_cache.clear();
        self.pages = pages;

        let total_pages = self.pages.len() as u32;
        if total_pages == 0 {
            self.active_page = 1;
            self.visible_pages.clear();
        } else {
            self.active_page = self.active_page.clamp(1, total_pages);
            self.visible_pages
                .retain(|&page| page >= 1 && page <= total_pages);
        }

        if !self.search_query.is_empty() {
            let query = self.search_query.clone();
            self.recompute_search_matches(&query);
        }

        let commands = vec![
            HostCommand::SetPages {
                pages: self.pages.clone(),
                preserve_scroll: true,
            },
            self.build_chrome_command(),
        ];

        let pages_to_render = self.pages_to_rerender();
        let batch = self.build_render_batch(path, pages_to_render, self.current_dpi());
        (commands, batch)
    }

    fn handle_request_tiles(
        &mut self,
        pages: Vec<u32>,
        dpi: f32,
    ) -> (Vec<HostCommand>, Option<PendingRenderBatch>) {
        let total_pages = self.pages.len() as u32;
        let Some(path) = self.current_path.clone() else {
            return (Vec::new(), None);
        };
        if total_pages == 0 {
            return (Vec::new(), None);
        }

        let effective_dpi = if dpi.is_finite() && dpi > 0.0 {
            dpi
        } else {
            self.current_dpi()
        };

        let mut seen = HashSet::with_capacity(pages.len());
        let valid_pages: Vec<u32> = pages
            .into_iter()
            .filter(|&page| page >= 1 && page <= total_pages && seen.insert(page))
            .collect();

        if valid_pages.is_empty() {
            return (Vec::new(), None);
        }

        self.visible_pages = valid_pages.iter().copied().collect();

        let mut commands = Vec::new();
        if let Some(&first_page) = valid_pages.first() {
            if self.active_page != first_page {
                self.active_page = first_page;
                commands.push(self.build_chrome_command());
            }
        }

        let batch = self.build_render_batch(path, valid_pages, effective_dpi);
        (commands, batch)
    }

    fn handle_zoom(&mut self, scale: f32) -> (Vec<HostCommand>, Option<PendingRenderBatch>) {
        let clamped = scale.clamp(MIN_SCALE, MAX_SCALE);
        self.scale = clamped;

        let commands = vec![self.build_chrome_command()];
        let batch = if let Some(path) = self.current_path.clone() {
            if !self.pages.is_empty() {
                let pages_to_render = self.pages_to_rerender();
                self.build_render_batch(path, pages_to_render, self.current_dpi())
            } else {
                None
            }
        } else {
            None
        };
        (commands, batch)
    }

    fn handle_ui_action(
        &mut self,
        id: &str,
        value: Option<String>,
    ) -> (Vec<HostCommand>, Option<PendingRenderBatch>) {
        let total_pages = self.pages.len() as u32;
        match id {
            "prev_page" => {
                if total_pages > 0 && self.active_page > 1 {
                    self.active_page -= 1;
                    (
                        vec![
                            self.build_chrome_command(),
                            HostCommand::ScrollTo {
                                page: self.active_page,
                                x_pt: 0.0,
                                y_pt: 0.0,
                            },
                        ],
                        None,
                    )
                } else {
                    (Vec::new(), None)
                }
            }
            "next_page" => {
                if total_pages > 0 && self.active_page < total_pages {
                    self.active_page += 1;
                    (
                        vec![
                            self.build_chrome_command(),
                            HostCommand::ScrollTo {
                                page: self.active_page,
                                x_pt: 0.0,
                                y_pt: 0.0,
                            },
                        ],
                        None,
                    )
                } else {
                    (Vec::new(), None)
                }
            }
            "zoom_in" => self.handle_zoom(self.scale + ZOOM_STEP),
            "zoom_out" => self.handle_zoom(self.scale - ZOOM_STEP),
            "fit_width" => {
                let target_scale = self.compute_fit_width_scale();
                self.handle_zoom(target_scale)
            }
            "reload" => self.handle_reload(),
            "search" => (self.handle_search(value.unwrap_or_default()), None),
            _ => (Vec::new(), None),
        }
    }

    fn handle_search(&mut self, query: String) -> Vec<HostCommand> {
        let trimmed = query.trim().to_owned();
        let previous_pages: BTreeSet<u32> = self.search_matches.iter().map(|h| h.page).collect();

        self.search_query = trimmed.clone();
        self.search_matches.clear();

        let mut commands = Vec::new();
        if trimmed.is_empty() {
            for page in previous_pages {
                let text_boxes = self.text_boxes_cache.get(&page).cloned().unwrap_or_default();
                commands.push(HostCommand::SetOverlays {
                    page,
                    highlights: Vec::new(),
                    text_boxes,
                    links: Vec::new(),
                });
            }
            commands.push(self.build_chrome_command());
            return commands;
        }

        self.recompute_search_matches(&trimmed);

        let matched_pages: BTreeSet<u32> = self.search_matches.iter().map(|h| h.page).collect();
        let affected_pages: BTreeSet<u32> = previous_pages.union(&matched_pages).copied().collect();

        for page in affected_pages {
            let highlights = self.highlights_for_page(page);
            let text_boxes = self.text_boxes_cache.get(&page).cloned().unwrap_or_default();
            commands.push(HostCommand::SetOverlays {
                page,
                highlights,
                text_boxes,
                links: Vec::new(),
            });
        }

        if let Some(first_match) = self.search_matches.first() {
            self.active_page = first_match.page;
            commands.push(HostCommand::ScrollTo {
                page: first_match.page,
                x_pt: first_match.x_pt,
                y_pt: first_match.y_pt,
            });
        }

        commands.push(self.build_chrome_command());
        commands
    }

    fn handle_extension_message(
        &mut self,
        method: &str,
        params: serde_json::Value,
    ) -> (Vec<HostCommand>, Option<PendingRenderBatch>) {
        if !self.extension_message_matches_current_path(&params) {
            return (Vec::new(), None);
        }
        match method {
            "pdf.scroll_to" => {
                let Some(raw_page) = params.get("page").and_then(|value| value.as_u64()) else {
                    return (Vec::new(), None);
                };
                let page = if self.pages.is_empty() {
                    raw_page.max(1) as u32
                } else {
                    (raw_page as u32).clamp(1, self.pages.len() as u32)
                };
                let x_pt = params
                    .get("x_pt")
                    .and_then(|value| value.as_f64())
                    .unwrap_or(0.0) as f32;
                let y_pt = params
                    .get("y_pt")
                    .and_then(|value| value.as_f64())
                    .unwrap_or(0.0) as f32;

                self.active_page = page;
                (
                    vec![
                        self.build_chrome_command(),
                        HostCommand::ScrollTo { page, x_pt, y_pt },
                    ],
                    None,
                )
            }
            "pdf.highlight" => {
                let Some(page) = params
                    .get("page")
                    .and_then(|value| value.as_u64())
                    .map(|page| page as u32)
                else {
                    return (Vec::new(), None);
                };

                let mut highlights = Vec::new();
                if let Some(rects) = params.get("rects").and_then(|value| value.as_array()) {
                    for rect in rects {
                        let x_pt = rect
                            .get("x_pt")
                            .and_then(|value| value.as_f64())
                            .unwrap_or(0.0) as f32;
                        let y_pt = rect
                            .get("y_pt")
                            .and_then(|value| value.as_f64())
                            .unwrap_or(0.0) as f32;
                        let width_pt = rect
                            .get("width_pt")
                            .and_then(|value| value.as_f64())
                            .unwrap_or(0.0) as f32;
                        let height_pt = rect
                            .get("height_pt")
                            .and_then(|value| value.as_f64())
                            .unwrap_or(0.0) as f32;
                        highlights.push(HighlightRect {
                            page,
                            x_pt,
                            y_pt,
                            width_pt,
                            height_pt,
                            tone: UiTone::Accent,
                            opacity: EXTENSION_HIGHLIGHT_OPACITY,
                            pulse_ms: Some(EXTENSION_HIGHLIGHT_PULSE_MS),
                        });
                    }
                }

                let text_boxes = self.text_boxes_cache.get(&page).cloned().unwrap_or_default();
                (
                    vec![HostCommand::SetOverlays {
                        page,
                        highlights,
                        text_boxes,
                        links: Vec::new(),
                    }],
                    None,
                )
            }
            "pdf.reload" => self.handle_reload(),
            _ => (Vec::new(), None),
        }
    }

    fn extension_message_matches_current_path(&self, params: &serde_json::Value) -> bool {
        let Some(raw_path) = params.get("path").and_then(|value| value.as_str()) else {
            return true;
        };
        let Some(current) = self.current_path.as_deref() else {
            return false;
        };
        let Some(incoming) = path_from_file_uri(raw_path) else {
            return false;
        };
        paths_match(current, &incoming)
    }

    fn recompute_search_matches(&mut self, query: &str) {
        let Some(path) = self.current_path.clone() else {
            return;
        };

        let needle = query.to_lowercase();
        self.search_matches.clear();

        let page_numbers: Vec<u32> = self.pages.iter().map(|page| page.page).collect();
        for page in page_numbers {
            if !self.text_boxes_cache.contains_key(&page) {
                if let Ok(boxes) = self.backend.extract_text_boxes(&path, page) {
                    self.text_boxes_cache.insert(page, boxes);
                }
            }

            if let Some(boxes) = self.text_boxes_cache.get(&page) {
                for text_box in boxes {
                    if text_box.text.to_lowercase().contains(&needle) {
                        self.search_matches.push(HighlightRect {
                            page: text_box.page,
                            x_pt: text_box.x_pt,
                            y_pt: text_box.y_pt,
                            width_pt: text_box.width_pt,
                            height_pt: text_box.height_pt,
                            tone: UiTone::Warning,
                            opacity: SEARCH_HIGHLIGHT_OPACITY,
                            pulse_ms: None,
                        });
                    }
                }
            }
        }
    }

    fn highlights_for_page(&self, page: u32) -> Vec<HighlightRect> {
        self.search_matches
            .iter()
            .filter(|highlight| highlight.page == page)
            .cloned()
            .collect()
    }

    fn raster_dpi_for(&self, logical_dpi: f32) -> f32 {
        let hidpi_boost = (self.scale_factor / 2.0).max(1.0);
        (logical_dpi * hidpi_boost).clamp(MIN_RENDER_DPI, MAX_RENDER_DPI)
    }

    fn build_render_batch(
        &self,
        path: PathBuf,
        pages: Vec<u32>,
        logical_dpi: f32,
    ) -> Option<PendingRenderBatch> {
        if pages.is_empty() {
            return None;
        }
        Some(PendingRenderBatch {
            document_epoch: self.document_epoch,
            path,
            pages,
            logical_dpi,
            render_dpi: self.raster_dpi_for(logical_dpi),
            emit_search_overlays: !self.search_query.is_empty(),
        })
    }

    fn search_overlay_for_page(&mut self, path: &Path, page: u32) -> HostCommand {
        if !self.text_boxes_cache.contains_key(&page) {
            match self.backend.extract_text_boxes(path, page) {
                Ok(boxes) => {
                    self.text_boxes_cache.insert(page, boxes);
                }
                Err(err) => {
                    log::warn!("failed to extract text boxes for page {page}: {err}");
                }
            }
        }
        let text_boxes = self.text_boxes_cache.get(&page).cloned().unwrap_or_default();
        let highlights = self.highlights_for_page(page);
        HostCommand::SetOverlays {
            page,
            highlights,
            text_boxes,
            links: Vec::new(),
        }
    }

    fn render_batch_sync(&mut self, batch: &PendingRenderBatch, commands: &mut Vec<HostCommand>) {
        let mut cached_payloads: HashMap<u32, TilePayload> = HashMap::new();
        let mut uncached_pages: Vec<u32> = Vec::new();

        for &page in &batch.pages {
            let cache_key = TileCacheKey::new(page, batch.render_dpi);
            match self.tile_cache.get_or_rewrite_shm(cache_key, &mut self.shm) {
                Ok(Some(payload)) => {
                    cached_payloads.insert(page, payload);
                }
                Ok(None) => {
                    uncached_pages.push(page);
                }
                Err(err) => {
                    log::error!("failed to rewrite cached tile for page {page} to SHM: {err}");
                    uncached_pages.push(page);
                }
            }
        }

        let mut freshly_rendered: HashMap<u32, Result<(u32, u32, Vec<u8>)>> =
            HashMap::with_capacity(uncached_pages.len());

        if uncached_pages.len() == 1 || !self.backend.supports_parallel_renders() {
            for page in uncached_pages {
                let rendered = self
                    .backend
                    .render_page_rgba(&batch.path, page, batch.render_dpi);
                freshly_rendered.insert(page, rendered);
            }
        } else if !uncached_pages.is_empty() {
            let backend = &self.backend;
            let path_ref = batch.path.as_path();
            let render_dpi = batch.render_dpi;
            let next_index = AtomicUsize::new(0);
            let worker_count = uncached_pages.len().min(MAX_PARALLEL_RENDERS);

            std::thread::scope(|scope| {
                let handles: Vec<_> = (0..worker_count)
                    .map(|_| {
                        let next_index = &next_index;
                        let pages_slice = &uncached_pages;
                        scope.spawn(move || {
                            let mut local = Vec::new();
                            loop {
                                let index = next_index.fetch_add(1, Ordering::Relaxed);
                                if index >= pages_slice.len() {
                                    break;
                                }
                                let page = pages_slice[index];
                                let rendered =
                                    backend.render_page_rgba(path_ref, page, render_dpi);
                                local.push((page, rendered));
                            }
                            local
                        })
                    })
                    .collect();

                for handle in handles {
                    if let Ok(local) = handle.join() {
                        for (page, rendered) in local {
                            freshly_rendered.insert(page, rendered);
                        }
                    }
                }
            });
        }

        for &page in &batch.pages {
            if let Some(tile) = cached_payloads.remove(&page) {
                commands.push(HostCommand::SetTile {
                    page,
                    dpi: batch.logical_dpi,
                    tile,
                });
            } else if let Some(rendered) = freshly_rendered.remove(&page) {
                match rendered {
                    Ok((width, height, rgba)) => match self.shm.write_tile(&rgba, width, height) {
                        Ok(tile) => {
                            let cache_key = TileCacheKey::new(page, batch.render_dpi);
                            self.tile_cache.insert(
                                cache_key,
                                width,
                                height,
                                Arc::new(rgba),
                                Some(tile.clone()),
                            );
                            commands.push(HostCommand::SetTile {
                                page,
                                dpi: batch.logical_dpi,
                                tile,
                            });
                        }
                        Err(err) => {
                            log::error!("failed to write tile for page {page} to SHM: {err}");
                            commands.push(HostCommand::ShowStatus {
                                message: format!("Failed to buffer rendered page {page}: {err}"),
                                tone: UiTone::Error,
                            });
                        }
                    },
                    Err(err) => {
                        log::error!("failed to render page {page}: {err}");
                        commands.push(HostCommand::ShowStatus {
                            message: format!("Failed to render page {page}: {err}"),
                            tone: UiTone::Error,
                        });
                    }
                }
            }

            if batch.emit_search_overlays {
                commands.push(self.search_overlay_for_page(&batch.path, page));
            }
        }
    }

    fn pages_to_rerender(&self) -> Vec<u32> {
        let total_pages = self.pages.len() as u32;
        if total_pages == 0 {
            return Vec::new();
        }
        if !self.visible_pages.is_empty() {
            return self
                .visible_pages
                .iter()
                .copied()
                .filter(|&page| page >= 1 && page <= total_pages)
                .collect();
        }
        let start = self.active_page.clamp(1, total_pages);
        let end = (start + INITIAL_PREFETCH_PAGES - 1).min(total_pages);
        (start..=end).collect()
    }

    fn compute_fit_width_scale(&self) -> f32 {
        let Some(viewport_width_px) = self.viewport_width_px else {
            return 1.0;
        };
        let Some(page_dims) = self
            .pages
            .iter()
            .find(|page| page.page == self.active_page)
            .or_else(|| self.pages.first())
        else {
            return 1.0;
        };
        if page_dims.width_pt <= 0.0 || viewport_width_px <= 0.0 {
            return 1.0;
        }
        ((viewport_width_px - 32.0).max(100.0) / page_dims.width_pt).clamp(MIN_SCALE, MAX_SCALE)
    }

    fn build_chrome_command(&self) -> HostCommand {
        let total_pages = self.pages.len();
        let page_indicator = if total_pages == 0 {
            "0 / 0".to_owned()
        } else {
            format!("{} / {}", self.active_page, total_pages)
        };
        let zoom_percent = format!("{}%", (self.scale * 100.0).round() as u32);

        let toolbar = UiNode::Row {
            gap: 6.0,
            align: UiAlign::Center,
            children: vec![
                UiNode::Button {
                    id: "prev_page".to_owned(),
                    label: "Prev".to_owned(),
                    icon: Some("chevron_left".to_owned()),
                    tooltip: Some("Previous page".to_owned()),
                    disabled: self.active_page <= 1 || total_pages == 0,
                },
                UiNode::Badge {
                    text: page_indicator,
                    tone: UiTone::Default,
                },
                UiNode::Button {
                    id: "next_page".to_owned(),
                    label: "Next".to_owned(),
                    icon: Some("chevron_right".to_owned()),
                    tooltip: Some("Next page".to_owned()),
                    disabled: total_pages == 0 || self.active_page >= total_pages as u32,
                },
                UiNode::Divider,
                UiNode::Button {
                    id: "zoom_out".to_owned(),
                    label: "-".to_owned(),
                    icon: None,
                    tooltip: Some("Zoom out".to_owned()),
                    disabled: self.scale <= MIN_SCALE,
                },
                UiNode::Label {
                    text: zoom_percent,
                    tone: UiTone::Muted,
                },
                UiNode::Button {
                    id: "zoom_in".to_owned(),
                    label: "+".to_owned(),
                    icon: None,
                    tooltip: Some("Zoom in".to_owned()),
                    disabled: self.scale >= MAX_SCALE,
                },
                UiNode::Button {
                    id: "fit_width".to_owned(),
                    label: "Fit Width".to_owned(),
                    icon: None,
                    tooltip: Some("Fit page to viewport width".to_owned()),
                    disabled: total_pages == 0,
                },
                UiNode::Divider,
                UiNode::Button {
                    id: "reload".to_owned(),
                    label: "Reload".to_owned(),
                    icon: Some("arrow_circle".to_owned()),
                    tooltip: Some("Reload PDF".to_owned()),
                    disabled: self.current_path.is_none(),
                },
                UiNode::Spacer,
                UiNode::TextInput {
                    id: "search".to_owned(),
                    value: self.search_query.clone(),
                    placeholder: Some("Search PDF...".to_owned()),
                },
            ],
        };

        let status = if !self.search_query.is_empty() {
            let count = self.search_matches.len();
            if count == 1 {
                Some("1 match".to_owned())
            } else {
                Some(format!("{count} matches"))
            }
        } else if total_pages > 0 {
            Some(format!("Page {} of {total_pages}", self.active_page))
        } else {
            None
        };

        HostCommand::SetChrome {
            toolbar: Some(toolbar),
            sidebar: None,
            status,
        }
    }
}

/// Runs the synchronous newline-delimited JSON-RPC 2.0 event loop over `reader` and `writer`.
pub fn run_stdio_loop<B, R, W>(
    session: &mut PdfSidecarSession<B>,
    reader: R,
    mut writer: W,
) -> Result<()>
where
    B: PdfBackend,
    R: BufRead,
    W: Write,
{
    for line_result in reader.lines() {
        let line = line_result.context("failed to read JSON-RPC line from stdin")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let message: JsonRpcMessage = match serde_json::from_str(trimmed) {
            Ok(msg) => msg,
            Err(err) => {
                log::warn!("ignoring malformed JSON-RPC message: {err}");
                continue;
            }
        };

        match message {
            JsonRpcMessage::Notification(notif) => {
                if notif.method == VIEW_EVENT_METHOD {
                    match serde_json::from_value::<ViewEvent>(notif.params) {
                        Ok(event) => {
                            let commands = session.handle_event(event);
                            write_host_commands(&mut writer, &commands)?;
                        }
                        Err(err) => {
                            log::warn!("invalid `{VIEW_EVENT_METHOD}` params: {err}");
                        }
                    }
                }
            }
            JsonRpcMessage::Request(req) => {
                let response = match req.method.as_str() {
                    "ping" => JsonRpcResponse::ok(req.id, json!({ "pong": true })),
                    VIEW_EVENT_METHOD => match serde_json::from_value::<ViewEvent>(req.params) {
                        Ok(event) => {
                            let commands = session.handle_event(event);
                            write_host_commands(&mut writer, &commands)?;
                            JsonRpcResponse::ok(req.id, json!({ "ok": true }))
                        }
                        Err(err) => JsonRpcResponse::err(
                            req.id,
                            JsonRpcError::new(
                                error_codes::INVALID_PARAMS,
                                format!("invalid view/event params: {err}"),
                            ),
                        ),
                    },
                    other => JsonRpcResponse::err(
                        req.id,
                        JsonRpcError::new(
                            error_codes::METHOD_NOT_FOUND,
                            format!("unsupported method `{other}`"),
                        ),
                    ),
                };
                write_json_line(&mut writer, &response)?;
            }
            JsonRpcMessage::Response(_) => {}
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ActiveRenderTarget {
    document_epoch: u64,
    key: TileCacheKey,
}

#[derive(Debug, Clone)]
struct RenderJob {
    document_epoch: u64,
    path: PathBuf,
    page: u32,
    logical_dpi: f32,
    render_dpi: f32,
    key: TileCacheKey,
    emit_search_overlay: bool,
}

struct RenderCoordinatorState {
    current_document_epoch: u64,
    active_targets: HashSet<ActiveRenderTarget>,
    in_progress: HashSet<ActiveRenderTarget>,
    pending: VecDeque<RenderJob>,
    closed: bool,
}

struct SharedTileStore {
    document_epoch: u64,
    shm: ShmTileWriter,
    cache: RenderedTileCache,
}

/// Runs the non-blocking JSON-RPC 2.0 event loop with asynchronous worker-thread
/// rasterization, per-page tile streaming, bounded LRU caching, and stale-job
/// cancellation whenever newer scroll/zoom/reload requests supersede pending pages.
pub fn run_stdio_loop_async<B, R, W>(
    mut session: PdfSidecarSession<Arc<B>>,
    reader: R,
    writer: W,
) -> Result<()>
where
    B: PdfBackend + 'static,
    R: BufRead,
    W: Write + Send,
{
    let backend = Arc::clone(&session.backend);
    let initial_epoch = session.document_epoch;
    let shm_writer = std::mem::replace(&mut session.shm, ShmTileWriter::new()?);
    let tile_cache = std::mem::replace(
        &mut session.tile_cache,
        RenderedTileCache::new(1, 1),
    );

    let shared_store = Arc::new(Mutex::new(SharedTileStore {
        document_epoch: initial_epoch,
        shm: shm_writer,
        cache: tile_cache,
    }));
    let shared_writer = Arc::new(Mutex::new(writer));
    let coordinator = Arc::new((
        Mutex::new(RenderCoordinatorState {
            current_document_epoch: initial_epoch,
            active_targets: HashSet::new(),
            in_progress: HashSet::new(),
            pending: VecDeque::new(),
            closed: false,
        }),
        Condvar::new(),
    ));
    let search_state: Arc<Mutex<Vec<HighlightRect>>> = Arc::new(Mutex::new(Vec::new()));

    let worker_count = if backend.supports_parallel_renders() {
        MAX_PARALLEL_RENDERS
    } else {
        1
    };

    let result = std::thread::scope(|scope| -> Result<()> {
        let mut worker_handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            let worker_backend = Arc::clone(&backend);
            let worker_store = Arc::clone(&shared_store);
            let worker_writer = Arc::clone(&shared_writer);
            let worker_coordinator = Arc::clone(&coordinator);
            let worker_search_state = Arc::clone(&search_state);

            worker_handles.push(scope.spawn(move || {
                let (state_lock, condvar) = &*worker_coordinator;
                loop {
                    let job = {
                        let mut state = state_lock.lock();
                        loop {
                            if let Some(next_job) = state.pending.pop_front() {
                                let target = ActiveRenderTarget {
                                    document_epoch: next_job.document_epoch,
                                    key: next_job.key,
                                };
                                if next_job.document_epoch != state.current_document_epoch
                                    || !state.active_targets.contains(&target)
                                    || state.in_progress.contains(&target)
                                {
                                    continue;
                                }
                                state.in_progress.insert(target);
                                break Some(next_job);
                            }
                            if state.closed {
                                break None;
                            }
                            condvar.wait(&mut state);
                        }
                    };

                    let Some(job) = job else {
                        break;
                    };

                    let target = ActiveRenderTarget {
                        document_epoch: job.document_epoch,
                        key: job.key,
                    };

                    let rendered =
                        worker_backend.render_page_rgba(&job.path, job.page, job.render_dpi);

                    let should_emit = {
                        let mut state = state_lock.lock();
                        state.in_progress.remove(&target);
                        job.document_epoch == state.current_document_epoch
                            && state.active_targets.contains(&target)
                    };

                    let mut commands_to_emit = Vec::new();
                    match rendered {
                        Ok((width, height, rgba)) => {
                            let rgba_arc = Arc::new(rgba);
                            let mut store = worker_store.lock();
                            if store.document_epoch == job.document_epoch {
                                if should_emit {
                                    match store.shm.write_tile(&rgba_arc, width, height) {
                                        Ok(tile) => {
                                            store.cache.insert(
                                                job.key,
                                                width,
                                                height,
                                                Arc::clone(&rgba_arc),
                                                Some(tile.clone()),
                                            );
                                            commands_to_emit.push(HostCommand::SetTile {
                                                page: job.page,
                                                dpi: job.logical_dpi,
                                                tile,
                                            });
                                        }
                                        Err(err) => {
                                            log::error!(
                                                "failed to write tile for page {} to SHM: {err}",
                                                job.page
                                            );
                                            commands_to_emit.push(HostCommand::ShowStatus {
                                                message: format!(
                                                    "Failed to buffer rendered page {}: {err}",
                                                    job.page
                                                ),
                                                tone: UiTone::Error,
                                            });
                                        }
                                    }
                                } else {
                                    store.cache.insert(job.key, width, height, rgba_arc, None);
                                }
                            }
                        }
                        Err(err) => {
                            if should_emit {
                                log::error!("failed to render page {}: {err}", job.page);
                                commands_to_emit.push(HostCommand::ShowStatus {
                                    message: format!("Failed to render page {}: {err}", job.page),
                                    tone: UiTone::Error,
                                });
                            }
                        }
                    }

                    if should_emit && job.emit_search_overlay {
                        let text_boxes = worker_backend
                            .extract_text_boxes(&job.path, job.page)
                            .unwrap_or_default();
                        let highlights: Vec<HighlightRect> = worker_search_state
                            .lock()
                            .iter()
                            .filter(|highlight| highlight.page == job.page)
                            .cloned()
                            .collect();
                        commands_to_emit.push(HostCommand::SetOverlays {
                            page: job.page,
                            highlights,
                            text_boxes,
                            links: Vec::new(),
                        });
                    }

                    if !commands_to_emit.is_empty() {
                        let mut writer_guard = worker_writer.lock();
                        if let Err(err) = write_host_commands(&mut *writer_guard, &commands_to_emit)
                        {
                            log::debug!("failed to stream rendered tile to stdout: {err}");
                        }
                    }
                }
            }));
        }

        let dispatch_event =
            |session: &mut PdfSidecarSession<Arc<B>>, event: ViewEvent| -> Result<()> {
            let previous_epoch = session.document_epoch;
            let (mut immediate_commands, pending_batch) = session.handle_event_control(event);

            *search_state.lock() = session.search_matches.clone();

            if session.document_epoch != previous_epoch {
                let mut store = shared_store.lock();
                store.document_epoch = session.document_epoch;
                store.cache.clear();
            }

            if let Some(batch) = pending_batch {
                let mut uncached_jobs = Vec::new();
                let mut new_targets = HashSet::with_capacity(batch.pages.len());

                {
                    let mut store_guard = shared_store.lock();
                    let SharedTileStore { shm, cache, .. } = &mut *store_guard;
                    for &page in &batch.pages {
                        let key = TileCacheKey::new(page, batch.render_dpi);
                        let target = ActiveRenderTarget {
                            document_epoch: batch.document_epoch,
                            key,
                        };
                        new_targets.insert(target);

                        match cache.get_or_rewrite_shm(key, shm) {
                            Ok(Some(tile)) => {
                                immediate_commands.push(HostCommand::SetTile {
                                    page,
                                    dpi: batch.logical_dpi,
                                    tile,
                                });
                                if batch.emit_search_overlays {
                                    immediate_commands
                                        .push(session.search_overlay_for_page(&batch.path, page));
                                }
                            }
                            Ok(None) => {
                                uncached_jobs.push(RenderJob {
                                    document_epoch: batch.document_epoch,
                                    path: batch.path.clone(),
                                    page,
                                    logical_dpi: batch.logical_dpi,
                                    render_dpi: batch.render_dpi,
                                    key,
                                    emit_search_overlay: batch.emit_search_overlays,
                                });
                            }
                            Err(err) => {
                                log::error!(
                                    "failed to rewrite cached tile for page {page} to SHM: {err}"
                                );
                                uncached_jobs.push(RenderJob {
                                    document_epoch: batch.document_epoch,
                                    path: batch.path.clone(),
                                    page,
                                    logical_dpi: batch.logical_dpi,
                                    render_dpi: batch.render_dpi,
                                    key,
                                    emit_search_overlay: batch.emit_search_overlays,
                                });
                            }
                        }
                    }
                }

                if !immediate_commands.is_empty() {
                    let mut writer_guard = shared_writer.lock();
                    write_host_commands(&mut *writer_guard, &immediate_commands)?;
                }

                {
                    let (state_lock, condvar) = &*coordinator;
                    let mut state = state_lock.lock();
                    state.current_document_epoch = batch.document_epoch;
                    // Replacing `active_targets` and `pending` immediately cancels any
                    // superseded scroll/zoom jobs before workers pick them up.
                    state.active_targets = new_targets;
                    state.pending.clear();
                    for job in uncached_jobs {
                        let target = ActiveRenderTarget {
                            document_epoch: job.document_epoch,
                            key: job.key,
                        };
                        if !state.in_progress.contains(&target) {
                            state.pending.push_back(job);
                        }
                    }
                    condvar.notify_all();
                }
            } else if !immediate_commands.is_empty() {
                let mut writer_guard = shared_writer.lock();
                write_host_commands(&mut *writer_guard, &immediate_commands)?;
            }

            Ok(())
        };

        let mut loop_error: Option<anyhow::Error> = None;
        for line_result in reader.lines() {
            let line = match line_result.context("failed to read JSON-RPC line from stdin") {
                Ok(line) => line,
                Err(err) => {
                    loop_error = Some(err);
                    break;
                }
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let message: JsonRpcMessage = match serde_json::from_str(trimmed) {
                Ok(msg) => msg,
                Err(err) => {
                    log::warn!("ignoring malformed JSON-RPC message: {err}");
                    continue;
                }
            };

            match message {
                JsonRpcMessage::Notification(notif) => {
                    if notif.method == VIEW_EVENT_METHOD {
                        match serde_json::from_value::<ViewEvent>(notif.params) {
                            Ok(event) => {
                                if let Err(err) = dispatch_event(&mut session, event) {
                                    loop_error = Some(err);
                                    break;
                                }
                            }
                            Err(err) => {
                                log::warn!("invalid `{VIEW_EVENT_METHOD}` params: {err}");
                            }
                        }
                    }
                }
                JsonRpcMessage::Request(req) => {
                    let response = match req.method.as_str() {
                        "ping" => JsonRpcResponse::ok(req.id, json!({ "pong": true })),
                        VIEW_EVENT_METHOD => match serde_json::from_value::<ViewEvent>(req.params) {
                            Ok(event) => {
                                if let Err(err) = dispatch_event(&mut session, event) {
                                    loop_error = Some(err);
                                    break;
                                }
                                JsonRpcResponse::ok(req.id, json!({ "ok": true }))
                            }
                            Err(err) => JsonRpcResponse::err(
                                req.id,
                                JsonRpcError::new(
                                    error_codes::INVALID_PARAMS,
                                    format!("invalid view/event params: {err}"),
                                ),
                            ),
                        },
                        other => JsonRpcResponse::err(
                            req.id,
                            JsonRpcError::new(
                                error_codes::METHOD_NOT_FOUND,
                                format!("unsupported method `{other}`"),
                            ),
                        ),
                    };
                    let mut writer_guard = shared_writer.lock();
                    if let Err(err) = write_json_line(&mut *writer_guard, &response) {
                        loop_error = Some(err);
                        break;
                    }
                }
                JsonRpcMessage::Response(_) => {}
            }
        }

        {
            let (state_lock, condvar) = &*coordinator;
            let mut state = state_lock.lock();
            state.closed = true;
            condvar.notify_all();
        }

        for handle in worker_handles {
            if let Err(err) = handle.join() {
                log::error!("PDF render worker panicked: {err:?}");
            }
        }

        if let Some(err) = loop_error {
            return Err(err);
        }
        Ok(())
    });

    result
}

fn write_host_commands<W: Write>(writer: &mut W, commands: &[HostCommand]) -> Result<()> {
    for command in commands {
        let params = serde_json::to_value(command).context("failed to serialize HostCommand")?;
        let notification = JsonRpcNotification::new(HOST_COMMAND_METHOD, params);
        write_json_line(writer, &notification)?;
    }
    Ok(())
}

fn write_json_line<W: Write, T: serde::Serialize>(writer: &mut W, value: &T) -> Result<()> {
    let encoded = serde_json::to_string(value).context("failed to serialize JSON-RPC message")?;
    writeln!(writer, "{encoded}").context("failed to write JSON-RPC message to stdout")?;
    writer
        .flush()
        .context("failed to flush JSON-RPC message to stdout")?;
    Ok(())
}

fn path_from_file_uri(uri: &str) -> Option<PathBuf> {
    if let Some(rest) = uri.strip_prefix("file://") {
        let decoded = rest.replace("%20", " ");
        Some(PathBuf::from(decoded))
    } else if !uri.is_empty() && !uri.contains("://") {
        Some(PathBuf::from(uri))
    } else {
        None
    }
}

fn paths_match(current: &Path, incoming: &Path) -> bool {
    if current.as_os_str().is_empty() || incoming.as_os_str().is_empty() {
        return false;
    }
    if current == incoming {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (current.canonicalize(), incoming.canonicalize()) {
        if ca == cb {
            return true;
        }
    }
    current.ends_with(incoming) || incoming.ends_with(current)
}

#[cfg(test)]
mod tests {
    use super::*;
    use extension_sidecar::{Modifiers, MouseButton, TilePayload, read_shm_tile};
    use std::io::Cursor;
    use std::sync::Mutex as StdMutex;
    use std::time::Duration;

    struct MockPdfBackend {
        pages: StdMutex<Vec<PageDimensions>>,
        text_boxes: HashMap<u32, Vec<TextBox>>,
        render_calls: StdMutex<Vec<(u32, f32)>>,
        extract_calls: StdMutex<Vec<u32>>,
        invalidate_calls: StdMutex<Vec<PathBuf>>,
        render_delay: Option<Duration>,
        parallel: bool,
    }

    impl MockPdfBackend {
        fn new(page_count: u32) -> Self {
            let pages = (1..=page_count)
                .map(|page| PageDimensions {
                    page,
                    width_pt: 612.0,
                    height_pt: 792.0,
                })
                .collect();

            let mut text_boxes = HashMap::new();
            text_boxes.insert(
                1,
                vec![
                    TextBox {
                        page: 1,
                        x_pt: 72.0,
                        y_pt: 100.0,
                        width_pt: 80.0,
                        height_pt: 14.0,
                        text: "Introduction".to_owned(),
                    },
                    TextBox {
                        page: 1,
                        x_pt: 160.0,
                        y_pt: 100.0,
                        width_pt: 60.0,
                        height_pt: 14.0,
                        text: "Theorem".to_owned(),
                    },
                ],
            );
            text_boxes.insert(
                2,
                vec![TextBox {
                    page: 2,
                    x_pt: 90.0,
                    y_pt: 240.0,
                    width_pt: 70.0,
                    height_pt: 14.0,
                    text: "theorem".to_owned(),
                }],
            );

            Self {
                pages: StdMutex::new(pages),
                text_boxes,
                render_calls: StdMutex::new(Vec::new()),
                extract_calls: StdMutex::new(Vec::new()),
                invalidate_calls: StdMutex::new(Vec::new()),
                render_delay: None,
                parallel: true,
            }
        }

        fn with_delay(mut self, delay: Duration, parallel: bool) -> Self {
            self.render_delay = Some(delay);
            self.parallel = parallel;
            self
        }
    }

    impl PdfBackend for MockPdfBackend {
        fn page_dimensions(&self, _path: &Path) -> Result<Vec<PageDimensions>> {
            Ok(self.pages.lock().unwrap().clone())
        }

        fn render_page_rgba(&self, _path: &Path, page: u32, dpi: f32) -> Result<(u32, u32, Vec<u8>)> {
            if let Some(delay) = self.render_delay {
                std::thread::sleep(delay);
            }
            self.render_calls.lock().unwrap().push((page, dpi));
            let red = (page & 0xff) as u8;
            let rgba = vec![
                red, 10, 20, 255, red, 30, 40, 255, red, 50, 60, 255, red, 70, 80, 255,
            ];
            Ok((2, 2, rgba))
        }

        fn extract_text_boxes(&self, _path: &Path, page: u32) -> Result<Vec<TextBox>> {
            self.extract_calls.lock().unwrap().push(page);
            Ok(self.text_boxes.get(&page).cloned().unwrap_or_default())
        }

        fn invalidate_document(&self, path: &Path) {
            self.invalidate_calls
                .lock()
                .unwrap()
                .push(path.to_path_buf());
        }

        fn supports_parallel_renders(&self) -> bool {
            self.parallel
        }
    }

    fn make_session(page_count: u32) -> (PdfSidecarSession<MockPdfBackend>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let shm = ShmTileWriter::new_in(dir.path().to_path_buf()).unwrap();
        let session = PdfSidecarSession::with_shm_writer(MockPdfBackend::new(page_count), shm);
        (session, dir)
    }

    #[test]
    fn open_emits_title_pages_chrome_and_initial_tiles() {
        let (mut session, _dir) = make_session(5);

        let commands = session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetTitle { title } if title == "paper.pdf"
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetPages { pages, preserve_scroll }
                if pages.len() == 5 && !preserve_scroll
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetChrome { toolbar: Some(_), .. }
        )));

        let tiles: Vec<_> = commands
            .iter()
            .filter_map(|c| match c {
                HostCommand::SetTile { page, dpi, tile } => Some((*page, *dpi, tile)),
                _ => None,
            })
            .collect();
        assert_eq!(tiles.len(), 3);
        assert_eq!(tiles[0].0, 1);
        assert!((tiles[0].1 - BASE_DPI).abs() < 0.01);

        if let TilePayload::SharedMemory {
            path,
            offset,
            len,
            width,
            height,
        } = tiles[0].2
        {
            assert_eq!(*width, 2);
            assert_eq!(*height, 2);
            let pixels = read_shm_tile(path, *offset, *len).unwrap();
            assert_eq!(pixels[0], 1);
        } else {
            panic!("expected SharedMemory tile payload");
        }
    }

    #[test]
    fn reload_preserves_scroll_and_zoom_and_invalidates_cache() {
        let (mut session, _dir) = make_session(4);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });
        session.handle_event(ViewEvent::UiAction {
            id: "zoom_in".to_owned(),
            value: None,
        });
        assert!((session.scale() - 1.25).abs() < 0.01);

        let calls_before_reload = session.backend.render_calls.lock().unwrap().len();
        let commands = session.handle_event(ViewEvent::Reload);
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetPages { preserve_scroll: true, .. }
        )));
        let expected_dpi = BASE_DPI * 1.25;
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetTile { dpi, .. } if (*dpi - expected_dpi).abs() < 0.01
        )));
        // Reload must invalidate both document cache and rendered tile cache so pages re-render.
        assert!(session.backend.render_calls.lock().unwrap().len() > calls_before_reload);
        assert!(session.backend.invalidate_calls.lock().unwrap().len() >= 2);
    }

    #[test]
    fn tile_cache_avoids_rerender_on_duplicate_requests_and_zoom_roundtrip() {
        let (mut session, _dir) = make_session(5);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });
        assert_eq!(session.backend.render_calls.lock().unwrap().len(), 3);

        // Requesting pages 1..=4 immediately after Open must hit cache for pages 1..=3
        // and only render page 4.
        let cmds = session.handle_event(ViewEvent::RequestTiles {
            pages: vec![1, 2, 3, 4],
            dpi: BASE_DPI,
        });
        assert_eq!(session.backend.render_calls.lock().unwrap().len(), 4);
        assert_eq!(session.tile_cache().hits(), 3);
        let tile_count = cmds
            .iter()
            .filter(|c| matches!(c, HostCommand::SetTile { .. }))
            .count();
        assert_eq!(tile_count, 4);

        // Zoom in to 1.25x (renders 4 new tiles), then zoom back to 1.0x (all 4 hit cache).
        session.handle_event(ViewEvent::Zoom { scale: 1.25 });
        let calls_after_zoom_in = session.backend.render_calls.lock().unwrap().len();
        assert_eq!(calls_after_zoom_in, 8);

        let zoom_back_cmds = session.handle_event(ViewEvent::Zoom { scale: 1.0 });
        assert_eq!(
            session.backend.render_calls.lock().unwrap().len(),
            calls_after_zoom_in
        );
        assert_eq!(session.tile_cache().hits(), 7);
        assert_eq!(
            zoom_back_cmds
                .iter()
                .filter(|c| matches!(c, HostCommand::SetTile { .. }))
                .count(),
            4
        );
    }

    #[test]
    fn tile_cache_evicts_lru_when_byte_budget_exceeded() {
        let dir = tempfile::tempdir().unwrap();
        let mut shm = ShmTileWriter::new_in(dir.path().to_path_buf()).unwrap();
        // Each 2x2 RGBA tile is 16 bytes; budget of 32 bytes fits at most 2 tiles.
        let mut cache = RenderedTileCache::new(10, 32);
        let rgba1 = Arc::new(vec![1u8; 16]);
        let rgba2 = Arc::new(vec![2u8; 16]);
        let rgba3 = Arc::new(vec![3u8; 16]);

        cache.insert(TileCacheKey::new(1, 144.0), 2, 2, rgba1, None);
        cache.insert(TileCacheKey::new(2, 144.0), 2, 2, rgba2, None);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 32);

        // Touch page 1 so page 2 becomes least-recently used.
        assert!(
            cache
                .get_or_rewrite_shm(TileCacheKey::new(1, 144.0), &mut shm)
                .unwrap()
                .is_some()
        );

        // Inserting page 3 must evict page 2, keeping pages 1 and 3.
        cache.insert(TileCacheKey::new(3, 144.0), 2, 2, rgba3, None);
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.total_bytes(), 32);
        assert!(
            cache
                .get_or_rewrite_shm(TileCacheKey::new(2, 144.0), &mut shm)
                .unwrap()
                .is_none()
        );
        assert!(
            cache
                .get_or_rewrite_shm(TileCacheKey::new(1, 144.0), &mut shm)
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn async_loop_cancels_superseded_scroll_and_zoom_renders() {
        let dir = tempfile::tempdir().unwrap();
        let shm = ShmTileWriter::new_in(dir.path().to_path_buf()).unwrap();
        let backend = Arc::new(MockPdfBackend::new(30).with_delay(Duration::from_millis(8), false));
        let session = PdfSidecarSession::with_shm_writer(Arc::clone(&backend), shm);

        // Open, then rapidly jump through intermediate page ranges to pages 28..=30.
        let events = vec![
            ViewEvent::Open {
                uri: "file:///tmp/long.pdf".to_owned(),
                path: Some("/tmp/long.pdf".to_owned()),
            },
            ViewEvent::RequestTiles {
                pages: vec![5, 6, 7, 8],
                dpi: BASE_DPI,
            },
            ViewEvent::RequestTiles {
                pages: vec![12, 13, 14, 15],
                dpi: BASE_DPI,
            },
            ViewEvent::RequestTiles {
                pages: vec![20, 21, 22, 23],
                dpi: BASE_DPI,
            },
            ViewEvent::RequestTiles {
                pages: vec![28, 29, 30],
                dpi: BASE_DPI,
            },
        ];

        let mut input = String::new();
        for event in events {
            let notif = JsonRpcNotification::new(
                VIEW_EVENT_METHOD,
                serde_json::to_value(event).unwrap(),
            );
            input.push_str(&serde_json::to_string(&notif).unwrap());
            input.push('\n');
        }

        let mut output = Vec::new();
        run_stdio_loop_async(session, Cursor::new(input), &mut output).unwrap();

        let output_str = String::from_utf8(output).unwrap();
        let emitted: Vec<HostCommand> = output_str
            .lines()
            .map(|line| {
                let notif: JsonRpcNotification = serde_json::from_str(line).unwrap();
                assert_eq!(notif.method, HOST_COMMAND_METHOD);
                serde_json::from_value(notif.params).unwrap()
            })
            .collect();

        let emitted_tile_pages: BTreeSet<u32> = emitted
            .iter()
            .filter_map(|cmd| match cmd {
                HostCommand::SetTile { page, .. } => Some(*page),
                _ => None,
            })
            .collect();

        // Final requested pages MUST all be emitted.
        assert!(emitted_tile_pages.contains(&28));
        assert!(emitted_tile_pages.contains(&29));
        assert!(emitted_tile_pages.contains(&30));

        // Intermediate superseded pages must have been cancelled (never rendered).
        let rendered_pages = backend.render_calls.lock().unwrap().len();
        assert!(
            rendered_pages <= 5,
            "expected stale intermediate pages to be cancelled, but rendered {rendered_pages} pages"
        );
    }

    #[test]
    fn async_loop_cancels_intermediate_zoom_levels_and_streams_control_first() {
        let dir = tempfile::tempdir().unwrap();
        let shm = ShmTileWriter::new_in(dir.path().to_path_buf()).unwrap();
        let backend = Arc::new(MockPdfBackend::new(6).with_delay(Duration::from_millis(8), false));
        let session = PdfSidecarSession::with_shm_writer(Arc::clone(&backend), shm);

        // Rapid zoom sequence: 1.0 -> 1.25 -> 1.5 -> 2.0.
        let events = vec![
            ViewEvent::Open {
                uri: "file:///tmp/zoom.pdf".to_owned(),
                path: Some("/tmp/zoom.pdf".to_owned()),
            },
            ViewEvent::Zoom { scale: 1.25 },
            ViewEvent::Zoom { scale: 1.5 },
            ViewEvent::Zoom { scale: 2.0 },
        ];

        let mut input = String::new();
        for event in events {
            let notif = JsonRpcNotification::new(
                VIEW_EVENT_METHOD,
                serde_json::to_value(event).unwrap(),
            );
            input.push_str(&serde_json::to_string(&notif).unwrap());
            input.push('\n');
        }

        let mut output = Vec::new();
        run_stdio_loop_async(session, Cursor::new(input), &mut output).unwrap();

        let output_str = String::from_utf8(output).unwrap();
        let emitted: Vec<HostCommand> = output_str
            .lines()
            .map(|line| {
                let notif: JsonRpcNotification = serde_json::from_str(line).unwrap();
                serde_json::from_value(notif.params).unwrap()
            })
            .collect();

        // SetPages must arrive immediately before any SetTile.
        let first_pages_idx = emitted
            .iter()
            .position(|cmd| matches!(cmd, HostCommand::SetPages { .. }))
            .unwrap();
        let first_tile_idx = emitted
            .iter()
            .position(|cmd| matches!(cmd, HostCommand::SetTile { .. }))
            .unwrap();
        assert!(first_pages_idx < first_tile_idx);

        // Final zoom 2.0 (288 DPI) tiles for pages 1..=3 must all be emitted.
        let final_dpi_pages: BTreeSet<u32> = emitted
            .iter()
            .filter_map(|cmd| match cmd {
                HostCommand::SetTile { page, dpi, .. }
                    if (*dpi - BASE_DPI * 2.0).abs() < 0.01 =>
                {
                    Some(*page)
                }
                _ => None,
            })
            .collect();
        assert_eq!(final_dpi_pages, BTreeSet::from([1, 2, 3]));

        // Intermediate zoom levels (1.25x and 1.5x) must be cancelled instead of rendering all 12 pages.
        let total_renders = backend.render_calls.lock().unwrap().len();
        assert!(
            total_renders <= 5,
            "expected intermediate zoom renders to be cancelled, got {total_renders} renders"
        );
    }

    #[test]
    fn zoom_in_and_out_updates_scale_and_rerenders() {
        let (mut session, _dir) = make_session(2);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        let zoom_in_cmds = session.handle_event(ViewEvent::UiAction {
            id: "zoom_in".to_owned(),
            value: None,
        });
        assert!((session.scale() - 1.25).abs() < 0.01);
        assert!(zoom_in_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SetTile { dpi, .. } if (*dpi - BASE_DPI * 1.25).abs() < 0.01
        )));

        let zoom_out_cmds = session.handle_event(ViewEvent::UiAction {
            id: "zoom_out".to_owned(),
            value: None,
        });
        assert!((session.scale() - 1.0).abs() < 0.01);
        assert!(zoom_out_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SetTile { dpi, .. } if (*dpi - BASE_DPI).abs() < 0.01
        )));

        session.handle_event(ViewEvent::Resize {
            width_px: 1200.0,
            height_px: 900.0,
            scale_factor: 2.0,
        });
        let fit_cmds = session.handle_event(ViewEvent::UiAction {
            id: "fit_width".to_owned(),
            value: None,
        });
        let expected_fit_scale = (1200.0 - 32.0) / 612.0;
        assert!((session.scale() - expected_fit_scale).abs() < 0.001);
        assert!(
            fit_cmds
                .iter()
                .any(|c| matches!(c, HostCommand::SetTile { .. }))
        );

        let next_cmds = session.handle_event(ViewEvent::UiAction {
            id: "next_page".to_owned(),
            value: None,
        });
        assert_eq!(session.active_page(), 2);
        assert!(next_cmds.iter().any(|c| matches!(
            c,
            HostCommand::ScrollTo { page: 2, .. }
        )));

        let prev_cmds = session.handle_event(ViewEvent::UiAction {
            id: "prev_page".to_owned(),
            value: None,
        });
        assert_eq!(session.active_page(), 1);
        assert!(prev_cmds.iter().any(|c| matches!(
            c,
            HostCommand::ScrollTo { page: 1, .. }
        )));
    }

    #[test]
    fn search_highlights_matching_text_boxes_and_scrolls_to_first_match() {
        let (mut session, _dir) = make_session(2);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        let commands = session.handle_event(ViewEvent::Search {
            query: "THEOREM".to_owned(),
        });

        assert_eq!(session.search_matches().len(), 2);
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetOverlays { page: 1, highlights, .. } if highlights.len() == 1
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::SetOverlays { page: 2, highlights, .. } if highlights.len() == 1
        )));
        assert!(commands.iter().any(|c| matches!(
            c,
            HostCommand::ScrollTo { page: 1, x_pt, y_pt }
                if (*x_pt - 160.0).abs() < 0.01 && (*y_pt - 100.0).abs() < 0.01
        )));
    }

    #[test]
    fn ctrl_or_cmd_click_emits_pdf_clicked_extension_message() {
        let (mut session, _dir) = make_session(2);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        let plain = session.handle_event(ViewEvent::Click {
            page: 1,
            x_pt: 50.0,
            y_pt: 75.0,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
        });
        assert!(plain.is_empty());

        let ctrl_click = session.handle_event(ViewEvent::Click {
            page: 2,
            x_pt: 120.5,
            y_pt: 340.25,
            modifiers: Modifiers {
                control: true,
                ..Modifiers::default()
            },
            button: MouseButton::Left,
        });
        assert_eq!(ctrl_click.len(), 1);
        assert_eq!(
            ctrl_click[0],
            HostCommand::EmitExtensionMessage {
                target_extension: None,
                method: "pdf.clicked".to_owned(),
                params: json!({
                    "path": "/tmp/paper.pdf",
                    "page": 2,
                    "x_pt": 120.5,
                    "y_pt": 340.25,
                }),
            }
        );

        let cmd_click = session.handle_event(ViewEvent::Click {
            page: 1,
            x_pt: 10.0,
            y_pt: 20.0,
            modifiers: Modifiers {
                command: true,
                ..Modifiers::default()
            },
            button: MouseButton::Left,
        });
        assert_eq!(cmd_click.len(), 1);
        assert!(matches!(
            &cmd_click[0],
            HostCommand::EmitExtensionMessage { method, .. } if method == "pdf.clicked"
        ));
    }

    #[test]
    fn extension_messages_scroll_to_highlight_and_reload() {
        let (mut session, _dir) = make_session(4);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        let scroll_cmds = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.scroll_to".to_owned(),
            params: json!({ "page": 3, "x_pt": 42.0, "y_pt": 180.0 }),
        });
        assert_eq!(session.active_page(), 3);
        assert!(scroll_cmds.iter().any(|c| matches!(
            c,
            HostCommand::ScrollTo { page: 3, x_pt, y_pt }
                if (*x_pt - 42.0).abs() < 0.01 && (*y_pt - 180.0).abs() < 0.01
        )));

        let highlight_cmds = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.highlight".to_owned(),
            params: json!({
                "page": 3,
                "rects": [{ "x_pt": 10.0, "y_pt": 20.0, "width_pt": 200.0, "height_pt": 14.0 }]
            }),
        });
        assert_eq!(highlight_cmds.len(), 1);
        match &highlight_cmds[0] {
            HostCommand::SetOverlays {
                page, highlights, ..
            } => {
                assert_eq!(*page, 3);
                assert_eq!(highlights.len(), 1);
                assert_eq!(highlights[0].tone, UiTone::Accent);
                assert_eq!(highlights[0].pulse_ms, Some(1500));
                assert!((highlights[0].width_pt - 200.0).abs() < 0.01);
            }
            other => panic!("expected SetOverlays, got {other:?}"),
        }

        let reload_cmds = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.reload".to_owned(),
            params: json!({}),
        });
        assert!(reload_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SetPages { preserve_scroll: true, .. }
        )));

        let ignored_scroll = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.scroll_to".to_owned(),
            params: json!({ "path": "/tmp/other.pdf", "page": 1, "x_pt": 0.0, "y_pt": 0.0 }),
        });
        assert!(ignored_scroll.is_empty());
        assert_eq!(session.active_page(), 3);

        let ignored_highlight = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.highlight".to_owned(),
            params: json!({
                "path": "/tmp/other.pdf",
                "page": 1,
                "rects": [{ "x_pt": 1.0, "y_pt": 2.0, "width_pt": 3.0, "height_pt": 4.0 }]
            }),
        });
        assert!(ignored_highlight.is_empty());

        let ignored_reload = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.reload".to_owned(),
            params: json!({ "path": "/tmp/other.pdf" }),
        });
        assert!(ignored_reload.is_empty());

        let suffix_scroll = session.handle_event(ViewEvent::ExtensionMessage {
            from_extension: "latex".to_owned(),
            method: "pdf.scroll_to".to_owned(),
            params: json!({ "path": "paper.pdf", "page": 2, "x_pt": 10.0, "y_pt": 20.0 }),
        });
        assert_eq!(session.active_page(), 2);
        assert!(suffix_scroll.iter().any(|c| matches!(
            c,
            HostCommand::ScrollTo { page: 2, .. }
        )));
    }

    #[test]
    fn stdio_loop_processes_view_events_and_emits_host_commands() {
        let (mut session, _dir) = make_session(2);
        let open_event = JsonRpcNotification::new(
            VIEW_EVENT_METHOD,
            serde_json::to_value(ViewEvent::Open {
                uri: "file:///tmp/demo.pdf".to_owned(),
                path: Some("/tmp/demo.pdf".to_owned()),
            })
            .unwrap(),
        );
        let input = format!("{}\n", serde_json::to_string(&open_event).unwrap());
        let mut output = Vec::new();

        run_stdio_loop(&mut session, Cursor::new(input), &mut output).unwrap();

        let output_str = String::from_utf8(output).unwrap();
        let emitted: Vec<HostCommand> = output_str
            .lines()
            .map(|line| {
                let notif: JsonRpcNotification = serde_json::from_str(line).unwrap();
                assert_eq!(notif.method, HOST_COMMAND_METHOD);
                serde_json::from_value(notif.params).unwrap()
            })
            .collect();

        assert!(emitted.iter().any(|c| matches!(
            c,
            HostCommand::SetTitle { title } if title == "demo.pdf"
        )));
        assert!(emitted.iter().any(|c| matches!(c, HostCommand::SetTile { .. })));
    }

    #[test]
    fn hidpi_scale_factor_boosts_raster_dpi_while_preserving_logical_tile_dpi() {
        let (mut session, _dir) = make_session(2);
        session.handle_event(ViewEvent::Resize {
            width_px: 1200.0,
            height_px: 900.0,
            scale_factor: 3.0,
        });

        let commands = session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        let tile_dpis: Vec<f32> = commands
            .iter()
            .filter_map(|c| match c {
                HostCommand::SetTile { dpi, .. } => Some(*dpi),
                _ => None,
            })
            .collect();
        assert_eq!(tile_dpis.len(), 2);
        assert!(tile_dpis.iter().all(|&dpi| (dpi - BASE_DPI).abs() < 0.01));

        let render_calls = session.backend.render_calls.lock().unwrap().clone();
        assert_eq!(render_calls.len(), 2);
        assert!(
            render_calls
                .iter()
                .all(|&(_, dpi)| (dpi - 216.0).abs() < 0.01)
        );

        session.backend.render_calls.lock().unwrap().clear();
        let zoom_cmds = session.handle_event(ViewEvent::Zoom { scale: 3.0 });
        assert!(zoom_cmds.iter().any(|c| matches!(
            c,
            HostCommand::SetTile { dpi, .. } if (*dpi - BASE_DPI * 3.0).abs() < 0.01
        )));
        let zoomed_calls = session.backend.render_calls.lock().unwrap().clone();
        assert!(
            zoomed_calls
                .iter()
                .all(|&(_, dpi)| (dpi - MAX_RENDER_DPI).abs() < 0.01)
        );
    }

    #[test]
    fn text_box_extraction_is_lazy_until_search() {
        let (mut session, _dir) = make_session(3);
        let open_cmds = session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        assert!(
            !open_cmds
                .iter()
                .any(|c| matches!(c, HostCommand::SetOverlays { .. }))
        );
        assert!(session.backend.extract_calls.lock().unwrap().is_empty());

        let search_cmds = session.handle_event(ViewEvent::Search {
            query: "theorem".to_owned(),
        });
        assert!(!session.backend.extract_calls.lock().unwrap().is_empty());
        assert!(
            search_cmds
                .iter()
                .any(|c| matches!(c, HostCommand::SetOverlays { .. }))
        );
    }

    #[test]
    fn parallel_request_tiles_preserves_page_order() {
        let (mut session, _dir) = make_session(6);
        session.handle_event(ViewEvent::Open {
            uri: "file:///tmp/paper.pdf".to_owned(),
            path: Some("/tmp/paper.pdf".to_owned()),
        });

        let commands = session.handle_event(ViewEvent::RequestTiles {
            pages: vec![1, 2, 3, 4, 5, 6],
            dpi: BASE_DPI,
        });

        let tile_pages: Vec<u32> = commands
            .iter()
            .filter_map(|c| match c {
                HostCommand::SetTile { page, tile, .. } => {
                    if let TilePayload::SharedMemory {
                        path, offset, len, ..
                    } = tile
                    {
                        let pixels = read_shm_tile(path, *offset, *len).unwrap();
                        assert_eq!(pixels[0], (*page & 0xff) as u8);
                    }
                    Some(*page)
                }
                _ => None,
            })
            .collect();
        assert_eq!(tile_pages, vec![1, 2, 3, 4, 5, 6]);
    }
}
