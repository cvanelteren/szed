//! Pluggable PDF rendering and text-extraction backends.
//!
//! The [`PdfBackend`] trait isolates PDF-engine logic from the JSON-RPC sidecar
//! session. [`AutoPdfBackend`] automatically selects the fastest available
//! runtime backend in priority order:
//! 1. In-process `libpdfium` (dynamically loaded on Unix, ~10x faster than CLI)
//! 2. In-process `libpoppler-glib` + `libcairo` (dynamically loaded on Unix)
//! 3. Portable Poppler CLI tools (`pdfinfo`, `pdftoppm`, `pdftotext`)

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use extension_sidecar::{
    PageDimensions, TextBox,
    shm::{MAX_TILE_BYTES, MAX_TILE_DIMENSION},
};
use smol::process::{Command, Stdio};
use std::path::Path;

/// Default US Letter page dimensions in typographic points (8.5" x 11" at 72 pt/in).
const DEFAULT_PAGE_WIDTH_PT: f32 = 612.0;
const DEFAULT_PAGE_HEIGHT_PT: f32 = 792.0;
/// Upper page bound passed to `pdfinfo -f 1 -l ...` so a single invocation yields
/// per-page dimensions for multi-page documents.
const PDFINFO_MAX_PAGES_ARG: &str = "100000";

/// Abstraction over a PDF rendering and text-extraction engine.
///
/// All page numbers are **1-indexed** (`1..=page_count`), and all page
/// coordinates are expressed in typographic points (`72 pt = 1 in`).
pub trait PdfBackend: Send + Sync {
    /// Returns the dimensions (in typographic points) for every page of the
    /// PDF document at `path`, ordered by 1-indexed page number.
    fn page_dimensions(&self, path: &Path) -> Result<Vec<PageDimensions>>;

    /// Renders 1-indexed `page` of the PDF at `path` at the requested `dpi`.
    ///
    /// Returns `(width_px, height_px, rgba8_pixels)`.
    fn render_page_rgba(&self, path: &Path, page: u32, dpi: f32) -> Result<(u32, u32, Vec<u8>)>;

    /// Extracts word-level [`TextBox`] overlays (in page-point coordinates)
    /// for 1-indexed `page` of the PDF at `path`.
    fn extract_text_boxes(&self, path: &Path, page: u32) -> Result<Vec<TextBox>>;

    /// Drops any cached in-memory document handle associated with `path`.
    fn invalidate_document(&self, _path: &Path) {}

    /// Returns whether concurrent calls to [`PdfBackend::render_page_rgba`] scale
    /// across multiple worker threads without internal mutex serialization.
    fn supports_parallel_renders(&self) -> bool {
        true
    }

    /// Returns a human-readable identifier for logging and diagnostics.
    fn backend_name(&self) -> &'static str {
        "custom"
    }
}

impl<B: PdfBackend> PdfBackend for std::sync::Arc<B> {
    fn page_dimensions(&self, path: &Path) -> Result<Vec<PageDimensions>> {
        (**self).page_dimensions(path)
    }

    fn render_page_rgba(&self, path: &Path, page: u32, dpi: f32) -> Result<(u32, u32, Vec<u8>)> {
        (**self).render_page_rgba(path, page, dpi)
    }

    fn extract_text_boxes(&self, path: &Path, page: u32) -> Result<Vec<TextBox>> {
        (**self).extract_text_boxes(path, page)
    }

    fn invalidate_document(&self, path: &Path) {
        (**self).invalidate_document(path)
    }

    fn supports_parallel_renders(&self) -> bool {
        (**self).supports_parallel_renders()
    }

    fn backend_name(&self) -> &'static str {
        (**self).backend_name()
    }
}

/// Computes target raster dimensions in pixels for a page at `dpi`, clamping
/// proportionally so the resulting RGBA8 buffer never exceeds [`MAX_TILE_DIMENSION`]
/// or [`MAX_TILE_BYTES`].
pub fn compute_raster_dimensions(width_pt: f32, height_pt: f32, dpi: f32) -> Result<(u32, u32)> {
    ensure!(
        width_pt.is_finite() && height_pt.is_finite() && width_pt > 0.0 && height_pt > 0.0,
        "invalid page dimensions: {width_pt}x{height_pt} pt"
    );
    let dpi_clamped = if dpi.is_finite() {
        dpi.clamp(18.0, 600.0)
    } else {
        144.0
    };

    let mut width_f = (width_pt * dpi_clamped / 72.0).max(1.0);
    let mut height_f = (height_pt * dpi_clamped / 72.0).max(1.0);

    let max_dim = MAX_TILE_DIMENSION as f32;
    if width_f > max_dim || height_f > max_dim {
        let scale = (max_dim / width_f).min(max_dim / height_f);
        width_f = (width_f * scale).max(1.0);
        height_f = (height_f * scale).max(1.0);
    }

    let max_pixels = (MAX_TILE_BYTES / 4) as f64;
    let pixel_count = (width_f as f64) * (height_f as f64);
    if pixel_count > max_pixels {
        let scale = (max_pixels / pixel_count).sqrt() as f32;
        width_f = (width_f * scale).max(1.0);
        height_f = (height_f * scale).max(1.0);
    }

    let width = (width_f.floor() as u32).clamp(1, MAX_TILE_DIMENSION);
    let height = (height_f.floor() as u32).clamp(1, MAX_TILE_DIMENSION);
    Ok((width, height))
}

/// Runtime-selected PDF backend that prefers in-process native libraries when
/// present and falls back transparently to [`PopplerBackend`].
pub enum AutoPdfBackend {
    #[cfg(unix)]
    Pdfium(native::PdfiumBackend),
    #[cfg(unix)]
    PopplerGlib(native::PopplerGlibBackend),
    PopplerCli(PopplerBackend),
}

impl AutoPdfBackend {
    /// Detects and initializes the fastest available PDF backend on this machine.
    ///
    /// Honors the optional `ZED_PDF_BACKEND` environment variable (`pdfium`,
    /// `poppler-glib`, or `poppler`) to force a specific backend for testing.
    pub fn detect() -> Self {
        let preferred = std::env::var("ZED_PDF_BACKEND")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase());

        #[cfg(unix)]
        {
            if preferred.as_deref() == Some("poppler") || preferred.as_deref() == Some("cli") {
                return Self::PopplerCli(PopplerBackend::new());
            }
            if preferred.as_deref() == Some("poppler-glib") {
                if let Some(backend) = native::PopplerGlibBackend::try_load() {
                    return Self::PopplerGlib(backend);
                }
                return Self::PopplerCli(PopplerBackend::new());
            }
            if preferred.as_deref() == Some("pdfium") {
                if let Some(backend) = native::PdfiumBackend::try_load() {
                    return Self::Pdfium(backend);
                }
                return Self::PopplerCli(PopplerBackend::new());
            }
            if let Some(backend) = native::PdfiumBackend::try_load() {
                return Self::Pdfium(backend);
            }
            if let Some(backend) = native::PopplerGlibBackend::try_load() {
                return Self::PopplerGlib(backend);
            }
        }

        let _ = preferred;
        Self::PopplerCli(PopplerBackend::new())
    }
}

impl Default for AutoPdfBackend {
    fn default() -> Self {
        Self::detect()
    }
}

impl PdfBackend for AutoPdfBackend {
    fn page_dimensions(&self, path: &Path) -> Result<Vec<PageDimensions>> {
        match self {
            #[cfg(unix)]
            Self::Pdfium(backend) => backend.page_dimensions(path),
            #[cfg(unix)]
            Self::PopplerGlib(backend) => backend.page_dimensions(path),
            Self::PopplerCli(backend) => backend.page_dimensions(path),
        }
    }

    fn render_page_rgba(&self, path: &Path, page: u32, dpi: f32) -> Result<(u32, u32, Vec<u8>)> {
        match self {
            #[cfg(unix)]
            Self::Pdfium(backend) => backend.render_page_rgba(path, page, dpi),
            #[cfg(unix)]
            Self::PopplerGlib(backend) => backend.render_page_rgba(path, page, dpi),
            Self::PopplerCli(backend) => backend.render_page_rgba(path, page, dpi),
        }
    }

    fn extract_text_boxes(&self, path: &Path, page: u32) -> Result<Vec<TextBox>> {
        match self {
            #[cfg(unix)]
            Self::Pdfium(backend) => backend.extract_text_boxes(path, page),
            #[cfg(unix)]
            Self::PopplerGlib(backend) => backend.extract_text_boxes(path, page),
            Self::PopplerCli(backend) => backend.extract_text_boxes(path, page),
        }
    }

    fn invalidate_document(&self, path: &Path) {
        match self {
            #[cfg(unix)]
            Self::Pdfium(backend) => backend.invalidate_document(path),
            #[cfg(unix)]
            Self::PopplerGlib(backend) => backend.invalidate_document(path),
            Self::PopplerCli(backend) => backend.invalidate_document(path),
        }
    }

    fn supports_parallel_renders(&self) -> bool {
        match self {
            #[cfg(unix)]
            Self::Pdfium(backend) => backend.supports_parallel_renders(),
            #[cfg(unix)]
            Self::PopplerGlib(backend) => backend.supports_parallel_renders(),
            Self::PopplerCli(backend) => backend.supports_parallel_renders(),
        }
    }

    fn backend_name(&self) -> &'static str {
        match self {
            #[cfg(unix)]
            Self::Pdfium(backend) => backend.backend_name(),
            #[cfg(unix)]
            Self::PopplerGlib(backend) => backend.backend_name(),
            Self::PopplerCli(backend) => backend.backend_name(),
        }
    }
}

/// [`PdfBackend`] implementation backed by the Poppler CLI suite
/// (`pdfinfo`, `pdftoppm`, and `pdftotext`).
#[derive(Debug, Clone)]
pub struct PopplerBackend {
    pdfinfo_bin: String,
    pdftoppm_bin: String,
    pdftotext_bin: String,
}

impl Default for PopplerBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl PopplerBackend {
    /// Creates a new [`PopplerBackend`] using `pdfinfo`, `pdftoppm`, and
    /// `pdftotext` from `PATH`.
    pub fn new() -> Self {
        Self {
            pdfinfo_bin: "pdfinfo".to_owned(),
            pdftoppm_bin: "pdftoppm".to_owned(),
            pdftotext_bin: "pdftotext".to_owned(),
        }
    }

    /// Overrides the executable paths for the Poppler tools.
    pub fn with_binaries(
        pdfinfo_bin: impl Into<String>,
        pdftoppm_bin: impl Into<String>,
        pdftotext_bin: impl Into<String>,
    ) -> Self {
        Self {
            pdfinfo_bin: pdfinfo_bin.into(),
            pdftoppm_bin: pdftoppm_bin.into(),
            pdftotext_bin: pdftotext_bin.into(),
        }
    }

    fn run_command(&self, program: &str, args: &[String]) -> Result<Vec<u8>> {
        let output = smol::block_on(async {
            Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .output()
                .await
        })
        .with_context(|| format!("failed to execute `{program}`"))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            bail!(
                "`{program}` exited with {}: {}",
                output.status,
                stderr.trim()
            );
        }

        Ok(output.stdout)
    }
}

impl PdfBackend for PopplerBackend {
    fn page_dimensions(&self, path: &Path) -> Result<Vec<PageDimensions>> {
        let path_str = path.to_string_lossy().into_owned();
        let detailed_args = vec![
            "-f".to_owned(),
            "1".to_owned(),
            "-l".to_owned(),
            PDFINFO_MAX_PAGES_ARG.to_owned(),
            path_str.clone(),
        ];
        if let Ok(detailed_bytes) = self.run_command(&self.pdfinfo_bin, &detailed_args) {
            let detailed = String::from_utf8_lossy(&detailed_bytes);
            if let Ok(pages) = parse_pdfinfo_output(&detailed) {
                return Ok(pages);
            }
        }

        let summary_bytes = self.run_command(&self.pdfinfo_bin, std::slice::from_ref(&path_str))?;
        let summary = String::from_utf8_lossy(&summary_bytes);
        parse_pdfinfo_output(&summary)
    }

    fn render_page_rgba(&self, path: &Path, page: u32, dpi: f32) -> Result<(u32, u32, Vec<u8>)> {
        ensure!(page >= 1, "PDF page numbers are 1-indexed, got {page}");
        let dpi_clamped = dpi.clamp(18.0, 600.0);
        let page_str = page.to_string();
        let dpi_str = format!("{dpi_clamped:.2}");
        let path_str = path.to_string_lossy().into_owned();

        let args = vec![
            "-r".to_owned(),
            dpi_str,
            "-f".to_owned(),
            page_str.clone(),
            "-l".to_owned(),
            page_str,
            "-singlefile".to_owned(),
            path_str,
        ];

        let ppm_bytes = self
            .run_command(&self.pdftoppm_bin, &args)
            .with_context(|| format!("failed to render page {page} with pdftoppm"))?;

        parse_ppm_p6_to_rgba(&ppm_bytes)
            .with_context(|| format!("failed to decode PPM output for page {page}"))
    }

    fn extract_text_boxes(&self, path: &Path, page: u32) -> Result<Vec<TextBox>> {
        ensure!(page >= 1, "PDF page numbers are 1-indexed, got {page}");
        let page_str = page.to_string();
        let path_str = path.to_string_lossy().into_owned();

        let args = vec![
            "-f".to_owned(),
            page_str.clone(),
            "-l".to_owned(),
            page_str,
            "-bbox-layout".to_owned(),
            path_str,
            "-".to_owned(),
        ];

        let xhtml_bytes = self
            .run_command(&self.pdftotext_bin, &args)
            .with_context(|| format!("failed to extract text boxes for page {page}"))?;
        let xhtml = String::from_utf8_lossy(&xhtml_bytes);
        Ok(parse_pdftotext_bbox(&xhtml, page))
    }

    fn backend_name(&self) -> &'static str {
        "poppler-cli"
    }
}

#[cfg(unix)]
pub mod native {
    use super::{PdfBackend, PopplerBackend, compute_raster_dimensions};
    use anyhow::{Context as _, Result, anyhow, bail, ensure};
    use extension_sidecar::{PageDimensions, TextBox};
    use parking_lot::Mutex;
    use std::ffi::{CString, c_char, c_double, c_int, c_ulong, c_void};
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;
    use std::time::SystemTime;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct FileStamp {
        path: PathBuf,
        modified: Option<SystemTime>,
        file_len: u64,
    }

    impl FileStamp {
        fn for_path(path: &Path) -> Self {
            let metadata = std::fs::metadata(path).ok();
            let modified = metadata.as_ref().and_then(|meta| meta.modified().ok());
            let file_len = metadata.as_ref().map(|meta| meta.len()).unwrap_or(0);
            Self {
                path: path.to_path_buf(),
                modified,
                file_len,
            }
        }
    }

    fn dlopen_first(candidates: &[&str]) -> Option<*mut c_void> {
        for name in candidates {
            let Ok(c_name) = CString::new(*name) else {
                continue;
            };
            // SAFETY: `c_name` is a valid NUL-terminated string passed to `dlopen`.
            let handle = unsafe { libc::dlopen(c_name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
            if !handle.is_null() {
                return Some(handle);
            }
        }
        None
    }

    unsafe fn load_symbol<T: Copy>(handle: *mut c_void, name: &str) -> Option<T> {
        let c_name = CString::new(name).ok()?;
        // SAFETY: `handle` is a valid `dlopen` handle and `c_name` is NUL-terminated.
        let symbol = unsafe { libc::dlsym(handle, c_name.as_ptr()) };
        if symbol.is_null() {
            return None;
        }
        // SAFETY: Caller specifies the exact C ABI function pointer type `T`.
        Some(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&symbol) })
    }

    // -------------------------------------------------------------------------
    // Dynamic PDFium backend
    // -------------------------------------------------------------------------

    const FPDF_BITMAP_BGRA: c_int = 4;
    const FPDF_ANNOT: c_int = 0x01;
    const FPDF_REVERSE_BYTE_ORDER: c_int = 0x10;

    struct PdfiumApi {
        _handle: *mut c_void,
        load_document: unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_void,
        close_document: unsafe extern "C" fn(*mut c_void),
        get_page_count: unsafe extern "C" fn(*mut c_void) -> c_int,
        get_page_size_by_index:
            unsafe extern "C" fn(*mut c_void, c_int, *mut c_double, *mut c_double) -> c_int,
        load_page: unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void,
        close_page: unsafe extern "C" fn(*mut c_void),
        bitmap_create_ex:
            unsafe extern "C" fn(c_int, c_int, c_int, *mut c_void, c_int) -> *mut c_void,
        bitmap_fill_rect: unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int, c_int, c_ulong),
        render_page_bitmap: unsafe extern "C" fn(
            *mut c_void,
            *mut c_void,
            c_int,
            c_int,
            c_int,
            c_int,
            c_int,
            c_int,
        ),
        bitmap_destroy: unsafe extern "C" fn(*mut c_void),
    }

    // SAFETY: All calls into `PdfiumApi` are serialized through `PdfiumBackend`'s mutex.
    unsafe impl Send for PdfiumApi {}
    // SAFETY: All calls into `PdfiumApi` are serialized through `PdfiumBackend`'s mutex.
    unsafe impl Sync for PdfiumApi {}

    fn pdfium_api() -> Option<&'static PdfiumApi> {
        static API: OnceLock<Option<PdfiumApi>> = OnceLock::new();
        API.get_or_init(|| {
            #[cfg(target_os = "macos")]
            let candidates = [
                "libpdfium.dylib",
                "/opt/homebrew/lib/libpdfium.dylib",
                "/usr/local/lib/libpdfium.dylib",
            ];
            #[cfg(not(target_os = "macos"))]
            let candidates = [
                "libpdfium.so",
                "libpdfium.so.1",
                "/usr/lib/libpdfium.so",
                "/usr/local/lib/libpdfium.so",
                "/usr/lib/x86_64-linux-gnu/libpdfium.so",
                "/usr/lib/aarch64-linux-gnu/libpdfium.so",
            ];

            let handle = dlopen_first(&candidates)?;
            // SAFETY: Symbols match PDFium's stable public C API (`fpdfview.h`).
            let loaded = unsafe {
                let init_library: unsafe extern "C" fn() = load_symbol(handle, "FPDF_InitLibrary")?;
                let load_document = load_symbol(handle, "FPDF_LoadDocument")?;
                let close_document = load_symbol(handle, "FPDF_CloseDocument")?;
                let get_page_count = load_symbol(handle, "FPDF_GetPageCount")?;
                let get_page_size_by_index = load_symbol(handle, "FPDF_GetPageSizeByIndex")?;
                let load_page = load_symbol(handle, "FPDF_LoadPage")?;
                let close_page = load_symbol(handle, "FPDF_ClosePage")?;
                let bitmap_create_ex = load_symbol(handle, "FPDFBitmap_CreateEx")?;
                let bitmap_fill_rect = load_symbol(handle, "FPDFBitmap_FillRect")?;
                let render_page_bitmap = load_symbol(handle, "FPDF_RenderPageBitmap")?;
                let bitmap_destroy = load_symbol(handle, "FPDFBitmap_Destroy")?;

                init_library();
                PdfiumApi {
                    _handle: handle,
                    load_document,
                    close_document,
                    get_page_count,
                    get_page_size_by_index,
                    load_page,
                    close_page,
                    bitmap_create_ex,
                    bitmap_fill_rect,
                    render_page_bitmap,
                    bitmap_destroy,
                }
            };
            Some(loaded)
        })
        .as_ref()
    }

    struct CachedPdfiumDocument {
        stamp: FileStamp,
        doc: *mut c_void,
        pages: Vec<PageDimensions>,
        api: &'static PdfiumApi,
    }

    // SAFETY: Accessed exclusively while holding `PdfiumBackend`'s mutex.
    unsafe impl Send for CachedPdfiumDocument {}

    impl Drop for CachedPdfiumDocument {
        fn drop(&mut self) {
            if !self.doc.is_null() {
                // SAFETY: `self.doc` was returned by `FPDF_LoadDocument` and has not been closed.
                unsafe { (self.api.close_document)(self.doc) };
                self.doc = std::ptr::null_mut();
            }
        }
    }

    /// In-process [`PdfBackend`] dynamically linked against `libpdfium` at runtime.
    pub struct PdfiumBackend {
        api: &'static PdfiumApi,
        cached_doc: Mutex<Option<CachedPdfiumDocument>>,
        text_fallback: PopplerBackend,
    }

    impl PdfiumBackend {
        /// Attempts to load `libpdfium` from the system library search path.
        pub fn try_load() -> Option<Self> {
            let api = pdfium_api()?;
            Some(Self {
                api,
                cached_doc: Mutex::new(None),
                text_fallback: PopplerBackend::new(),
            })
        }

        fn ensure_document<'a>(
            &self,
            guard: &'a mut Option<CachedPdfiumDocument>,
            path: &Path,
        ) -> Result<&'a CachedPdfiumDocument> {
            let stamp = FileStamp::for_path(path);
            let is_fresh = guard
                .as_ref()
                .is_some_and(|cached| cached.stamp == stamp);
            if !is_fresh {
                // Close previous document before opening the updated file.
                *guard = None;
                let c_path = CString::new(path.as_os_str().as_bytes())
                    .context("PDF path contains interior NUL byte")?;
                // SAFETY: `c_path` is a valid NUL-terminated path; mutex serializes PDFium access.
                let doc = unsafe { (self.api.load_document)(c_path.as_ptr(), std::ptr::null()) };
                if doc.is_null() {
                    bail!("PDFium failed to open `{}`", path.display());
                }

                // SAFETY: `doc` is a valid non-null `FPDF_DOCUMENT`.
                let page_count = unsafe { (self.api.get_page_count)(doc) };
                if page_count < 0 {
                    // SAFETY: `doc` is valid and will not be used again.
                    unsafe { (self.api.close_document)(doc) };
                    bail!("PDFium reported invalid page count {page_count}");
                }

                let mut pages = Vec::with_capacity(page_count as usize);
                for index in 0..page_count {
                    let mut width_pt: c_double = 0.0;
                    let mut height_pt: c_double = 0.0;
                    // SAFETY: `doc` is valid and `index` is within `0..page_count`.
                    let ok = unsafe {
                        (self.api.get_page_size_by_index)(
                            doc,
                            index,
                            &mut width_pt,
                            &mut height_pt,
                        )
                    };
                    let (width_pt, height_pt) = if ok != 0 && width_pt > 0.0 && height_pt > 0.0 {
                        (width_pt as f32, height_pt as f32)
                    } else {
                        (super::DEFAULT_PAGE_WIDTH_PT, super::DEFAULT_PAGE_HEIGHT_PT)
                    };
                    pages.push(PageDimensions {
                        page: (index as u32) + 1,
                        width_pt,
                        height_pt,
                    });
                }

                *guard = Some(CachedPdfiumDocument {
                    stamp,
                    doc,
                    pages,
                    api: self.api,
                });
            }

            guard
                .as_ref()
                .ok_or_else(|| anyhow!("PDFium document cache unexpectedly empty"))
        }
    }

    impl PdfBackend for PdfiumBackend {
        fn page_dimensions(&self, path: &Path) -> Result<Vec<PageDimensions>> {
            let mut guard = self.cached_doc.lock();
            let cached = self.ensure_document(&mut guard, path)?;
            Ok(cached.pages.clone())
        }

        fn render_page_rgba(
            &self,
            path: &Path,
            page: u32,
            dpi: f32,
        ) -> Result<(u32, u32, Vec<u8>)> {
            ensure!(page >= 1, "PDF page numbers are 1-indexed, got {page}");
            let mut guard = self.cached_doc.lock();
            let cached = self.ensure_document(&mut guard, path)?;
            let page_index = (page - 1) as usize;
            let page_dim = cached
                .pages
                .get(page_index)
                .ok_or_else(|| anyhow!("page {page} out of bounds (total {})", cached.pages.len()))?;

            let (width, height) =
                compute_raster_dimensions(page_dim.width_pt, page_dim.height_pt, dpi)?;
            let stride = (width as usize)
                .checked_mul(4)
                .ok_or_else(|| anyhow!("PDFium stride overflow"))?;
            let buffer_len = stride
                .checked_mul(height as usize)
                .ok_or_else(|| anyhow!("PDFium RGBA buffer overflow"))?;
            let mut rgba = vec![0u8; buffer_len];

            // SAFETY: `cached.doc` is open and mutex-protected; `rgba` outlives `bitmap`.
            unsafe {
                let fpdf_page = (self.api.load_page)(cached.doc, page_index as c_int);
                if fpdf_page.is_null() {
                    bail!("PDFium failed to load page {page}");
                }
                let bitmap = (self.api.bitmap_create_ex)(
                    width as c_int,
                    height as c_int,
                    FPDF_BITMAP_BGRA,
                    rgba.as_mut_ptr().cast::<c_void>(),
                    stride as c_int,
                );
                if bitmap.is_null() {
                    (self.api.close_page)(fpdf_page);
                    bail!("PDFium failed to create {width}x{height} bitmap");
                }
                (self.api.bitmap_fill_rect)(
                    bitmap,
                    0,
                    0,
                    width as c_int,
                    height as c_int,
                    0xFFFF_FFFF,
                );
                // `FPDF_REVERSE_BYTE_ORDER` outputs RGBA8 directly, avoiding a post-render swap.
                (self.api.render_page_bitmap)(
                    bitmap,
                    fpdf_page,
                    0,
                    0,
                    width as c_int,
                    height as c_int,
                    0,
                    FPDF_ANNOT | FPDF_REVERSE_BYTE_ORDER,
                );
                (self.api.bitmap_destroy)(bitmap);
                (self.api.close_page)(fpdf_page);
            }

            Ok((width, height, rgba))
        }

        fn extract_text_boxes(&self, path: &Path, page: u32) -> Result<Vec<TextBox>> {
            self.text_fallback.extract_text_boxes(path, page)
        }

        fn invalidate_document(&self, path: &Path) {
            let mut guard = self.cached_doc.lock();
            if guard
                .as_ref()
                .is_some_and(|cached| cached.stamp.path == path)
            {
                *guard = None;
            }
        }

        fn supports_parallel_renders(&self) -> bool {
            false
        }

        fn backend_name(&self) -> &'static str {
            "pdfium"
        }
    }

    // -------------------------------------------------------------------------
    // Dynamic Poppler-GLib + Cairo backend
    // -------------------------------------------------------------------------

    const CAIRO_FORMAT_ARGB32: c_int = 0;

    struct PopplerGlibApi {
        _poppler_handle: *mut c_void,
        _cairo_handle: *mut c_void,
        _gobject_handle: *mut c_void,
        document_new_from_file:
            unsafe extern "C" fn(*const c_char, *const c_char, *mut *mut c_void) -> *mut c_void,
        document_get_n_pages: unsafe extern "C" fn(*mut c_void) -> c_int,
        document_get_page: unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void,
        page_get_size: unsafe extern "C" fn(*mut c_void, *mut c_double, *mut c_double),
        page_render: unsafe extern "C" fn(*mut c_void, *mut c_void),
        g_object_unref: unsafe extern "C" fn(*mut c_void),
        cairo_image_surface_create_for_data:
            unsafe extern "C" fn(*mut u8, c_int, c_int, c_int, c_int) -> *mut c_void,
        cairo_create: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
        cairo_set_source_rgb: unsafe extern "C" fn(*mut c_void, c_double, c_double, c_double),
        cairo_paint: unsafe extern "C" fn(*mut c_void),
        cairo_scale: unsafe extern "C" fn(*mut c_void, c_double, c_double),
        cairo_destroy: unsafe extern "C" fn(*mut c_void),
        cairo_surface_destroy: unsafe extern "C" fn(*mut c_void),
    }

    // SAFETY: All calls into `PopplerGlibApi` are serialized through `PopplerGlibBackend`'s mutex.
    unsafe impl Send for PopplerGlibApi {}
    // SAFETY: All calls into `PopplerGlibApi` are serialized through `PopplerGlibBackend`'s mutex.
    unsafe impl Sync for PopplerGlibApi {}

    fn poppler_glib_api() -> Option<&'static PopplerGlibApi> {
        static API: OnceLock<Option<PopplerGlibApi>> = OnceLock::new();
        API.get_or_init(|| {
            #[cfg(target_os = "macos")]
            let (poppler_names, cairo_names, gobject_names) = (
                [
                    "libpoppler-glib.8.dylib",
                    "/opt/homebrew/lib/libpoppler-glib.8.dylib",
                    "/usr/local/lib/libpoppler-glib.8.dylib",
                ],
                [
                    "libcairo.2.dylib",
                    "/opt/homebrew/lib/libcairo.2.dylib",
                    "/usr/local/lib/libcairo.2.dylib",
                ],
                [
                    "libgobject-2.0.0.dylib",
                    "/opt/homebrew/lib/libgobject-2.0.0.dylib",
                    "/usr/local/lib/libgobject-2.0.0.dylib",
                ],
            );
            #[cfg(not(target_os = "macos"))]
            let (poppler_names, cairo_names, gobject_names) = (
                ["libpoppler-glib.so.8", "libpoppler-glib.so"],
                ["libcairo.so.2", "libcairo.so"],
                ["libgobject-2.0.so.0", "libgobject-2.0.so"],
            );

            let poppler_handle = dlopen_first(&poppler_names)?;
            let cairo_handle = dlopen_first(&cairo_names)?;
            let gobject_handle = dlopen_first(&gobject_names)?;

            // SAFETY: Symbols match stable public Poppler-GLib, Cairo, and GObject C ABIs.
            unsafe {
                Some(PopplerGlibApi {
                    _poppler_handle: poppler_handle,
                    _cairo_handle: cairo_handle,
                    _gobject_handle: gobject_handle,
                    document_new_from_file: load_symbol(
                        poppler_handle,
                        "poppler_document_new_from_file",
                    )?,
                    document_get_n_pages: load_symbol(
                        poppler_handle,
                        "poppler_document_get_n_pages",
                    )?,
                    document_get_page: load_symbol(poppler_handle, "poppler_document_get_page")?,
                    page_get_size: load_symbol(poppler_handle, "poppler_page_get_size")?,
                    page_render: load_symbol(poppler_handle, "poppler_page_render")?,
                    g_object_unref: load_symbol(gobject_handle, "g_object_unref")?,
                    cairo_image_surface_create_for_data: load_symbol(
                        cairo_handle,
                        "cairo_image_surface_create_for_data",
                    )?,
                    cairo_create: load_symbol(cairo_handle, "cairo_create")?,
                    cairo_set_source_rgb: load_symbol(cairo_handle, "cairo_set_source_rgb")?,
                    cairo_paint: load_symbol(cairo_handle, "cairo_paint")?,
                    cairo_scale: load_symbol(cairo_handle, "cairo_scale")?,
                    cairo_destroy: load_symbol(cairo_handle, "cairo_destroy")?,
                    cairo_surface_destroy: load_symbol(cairo_handle, "cairo_surface_destroy")?,
                })
            }
        })
        .as_ref()
    }

    struct CachedPopplerDocument {
        stamp: FileStamp,
        doc: *mut c_void,
        pages: Vec<PageDimensions>,
        api: &'static PopplerGlibApi,
    }

    // SAFETY: Accessed exclusively while holding `PopplerGlibBackend`'s mutex.
    unsafe impl Send for CachedPopplerDocument {}

    impl Drop for CachedPopplerDocument {
        fn drop(&mut self) {
            if !self.doc.is_null() {
                // SAFETY: `self.doc` is a valid GObject owned by this cache entry.
                unsafe { (self.api.g_object_unref)(self.doc) };
                self.doc = std::ptr::null_mut();
            }
        }
    }

    /// In-process [`PdfBackend`] dynamically linked against `libpoppler-glib` and `libcairo`.
    pub struct PopplerGlibBackend {
        api: &'static PopplerGlibApi,
        cached_doc: Mutex<Option<CachedPopplerDocument>>,
        text_fallback: PopplerBackend,
    }

    impl PopplerGlibBackend {
        /// Attempts to load `libpoppler-glib`, `libcairo`, and `libgobject-2.0`.
        pub fn try_load() -> Option<Self> {
            let api = poppler_glib_api()?;
            Some(Self {
                api,
                cached_doc: Mutex::new(None),
                text_fallback: PopplerBackend::new(),
            })
        }

        fn ensure_document<'a>(
            &self,
            guard: &'a mut Option<CachedPopplerDocument>,
            path: &Path,
        ) -> Result<&'a CachedPopplerDocument> {
            let stamp = FileStamp::for_path(path);
            let is_fresh = guard
                .as_ref()
                .is_some_and(|cached| cached.stamp == stamp);
            if !is_fresh {
                *guard = None;
                let abs_path = if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
                };
                let uri = encode_file_uri(&abs_path)?;
                // SAFETY: `uri` is a valid NUL-terminated URI string.
                let doc = unsafe {
                    (self.api.document_new_from_file)(
                        uri.as_ptr(),
                        std::ptr::null(),
                        std::ptr::null_mut(),
                    )
                };
                if doc.is_null() {
                    bail!("Poppler-GLib failed to open `{}`", path.display());
                }

                // SAFETY: `doc` is a valid `PopplerDocument`.
                let page_count = unsafe { (self.api.document_get_n_pages)(doc) };
                if page_count < 0 {
                    // SAFETY: `doc` is valid and being released.
                    unsafe { (self.api.g_object_unref)(doc) };
                    bail!("Poppler-GLib reported invalid page count {page_count}");
                }

                let mut pages = Vec::with_capacity(page_count as usize);
                for index in 0..page_count {
                    // SAFETY: `doc` is valid and `index` is within `0..page_count`.
                    let page_handle = unsafe { (self.api.document_get_page)(doc, index) };
                    let (width_pt, height_pt) = if !page_handle.is_null() {
                        let mut width: c_double = 0.0;
                        let mut height: c_double = 0.0;
                        // SAFETY: `page_handle` is a valid `PopplerPage`.
                        unsafe {
                            (self.api.page_get_size)(page_handle, &mut width, &mut height);
                            (self.api.g_object_unref)(page_handle);
                        }
                        if width > 0.0 && height > 0.0 {
                            (width as f32, height as f32)
                        } else {
                            (super::DEFAULT_PAGE_WIDTH_PT, super::DEFAULT_PAGE_HEIGHT_PT)
                        }
                    } else {
                        (super::DEFAULT_PAGE_WIDTH_PT, super::DEFAULT_PAGE_HEIGHT_PT)
                    };
                    pages.push(PageDimensions {
                        page: (index as u32) + 1,
                        width_pt,
                        height_pt,
                    });
                }

                *guard = Some(CachedPopplerDocument {
                    stamp,
                    doc,
                    pages,
                    api: self.api,
                });
            }

            guard
                .as_ref()
                .ok_or_else(|| anyhow!("Poppler-GLib document cache unexpectedly empty"))
        }
    }

    impl PdfBackend for PopplerGlibBackend {
        fn page_dimensions(&self, path: &Path) -> Result<Vec<PageDimensions>> {
            let mut guard = self.cached_doc.lock();
            let cached = self.ensure_document(&mut guard, path)?;
            Ok(cached.pages.clone())
        }

        fn render_page_rgba(
            &self,
            path: &Path,
            page: u32,
            dpi: f32,
        ) -> Result<(u32, u32, Vec<u8>)> {
            ensure!(page >= 1, "PDF page numbers are 1-indexed, got {page}");
            let mut guard = self.cached_doc.lock();
            let cached = self.ensure_document(&mut guard, path)?;
            let page_index = (page - 1) as usize;
            let page_dim = cached
                .pages
                .get(page_index)
                .ok_or_else(|| anyhow!("page {page} out of bounds (total {})", cached.pages.len()))?;

            let (width, height) =
                compute_raster_dimensions(page_dim.width_pt, page_dim.height_pt, dpi)?;
            let stride = (width as usize)
                .checked_mul(4)
                .ok_or_else(|| anyhow!("Cairo stride overflow"))?;
            let buffer_len = stride
                .checked_mul(height as usize)
                .ok_or_else(|| anyhow!("Cairo RGBA buffer overflow"))?;
            let mut pixels = vec![0u8; buffer_len];

            let scale_x = (width as f64) / (page_dim.width_pt as f64);
            let scale_y = (height as f64) / (page_dim.height_pt as f64);

            // SAFETY: `cached.doc` is open and mutex-protected; `pixels` outlives `surface`.
            unsafe {
                let poppler_page = (self.api.document_get_page)(cached.doc, page_index as c_int);
                if poppler_page.is_null() {
                    bail!("Poppler-GLib failed to load page {page}");
                }
                let surface = (self.api.cairo_image_surface_create_for_data)(
                    pixels.as_mut_ptr(),
                    CAIRO_FORMAT_ARGB32,
                    width as c_int,
                    height as c_int,
                    stride as c_int,
                );
                if surface.is_null() {
                    (self.api.g_object_unref)(poppler_page);
                    bail!("Cairo failed to create {width}x{height} image surface");
                }
                let cairo_ctx = (self.api.cairo_create)(surface);
                if cairo_ctx.is_null() {
                    (self.api.cairo_surface_destroy)(surface);
                    (self.api.g_object_unref)(poppler_page);
                    bail!("Cairo failed to create rendering context");
                }
                (self.api.cairo_set_source_rgb)(cairo_ctx, 1.0, 1.0, 1.0);
                (self.api.cairo_paint)(cairo_ctx);
                (self.api.cairo_scale)(cairo_ctx, scale_x, scale_y);
                (self.api.page_render)(poppler_page, cairo_ctx);
                (self.api.cairo_destroy)(cairo_ctx);
                (self.api.cairo_surface_destroy)(surface);
                (self.api.g_object_unref)(poppler_page);
            }

            // Cairo `CAIRO_FORMAT_ARGB32` stores native-endian 0xAARRGGBB on an opaque white fill.
            #[cfg(target_endian = "little")]
            for pixel in pixels.chunks_exact_mut(4) {
                pixel.swap(0, 2);
                pixel[3] = 255;
            }
            #[cfg(target_endian = "big")]
            for pixel in pixels.chunks_exact_mut(4) {
                let red = pixel[1];
                let green = pixel[2];
                let blue = pixel[3];
                pixel[0] = red;
                pixel[1] = green;
                pixel[2] = blue;
                pixel[3] = 255;
            }

            Ok((width, height, pixels))
        }

        fn extract_text_boxes(&self, path: &Path, page: u32) -> Result<Vec<TextBox>> {
            self.text_fallback.extract_text_boxes(path, page)
        }

        fn invalidate_document(&self, path: &Path) {
            let mut guard = self.cached_doc.lock();
            if guard
                .as_ref()
                .is_some_and(|cached| cached.stamp.path == path)
            {
                *guard = None;
            }
        }

        fn supports_parallel_renders(&self) -> bool {
            false
        }

        fn backend_name(&self) -> &'static str {
            "poppler-glib"
        }
    }

    fn encode_file_uri(path: &Path) -> Result<CString> {
        let bytes = path.as_os_str().as_bytes();
        let mut encoded = String::with_capacity(7 + bytes.len());
        encoded.push_str("file://");
        for &byte in bytes {
            let unreserved = byte.is_ascii_alphanumeric()
                || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~');
            if unreserved {
                encoded.push(byte as char);
            } else {
                use std::fmt::Write as _;
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
        CString::new(encoded).context("encoded file URI contains interior NUL byte")
    }
}

/// Parses a binary PPM (`P6`, 8-bit `maxval == 255`) image buffer and expands
/// its tightly packed RGB pixels into an RGBA8 buffer with opaque alpha (`255`).
pub fn parse_ppm_p6_to_rgba(bytes: &[u8]) -> Result<(u32, u32, Vec<u8>)> {
    let mut pos = 0;

    let magic =
        read_ppm_token(bytes, &mut pos).ok_or_else(|| anyhow!("missing PPM magic header"))?;
    ensure!(
        magic == b"P6",
        "unsupported PPM format: expected P6, got {:?}",
        String::from_utf8_lossy(magic)
    );

    let width = parse_ppm_u32(bytes, &mut pos, "width")?;
    let height = parse_ppm_u32(bytes, &mut pos, "height")?;
    let maxval = parse_ppm_u32(bytes, &mut pos, "maxval")?;

    ensure!(
        width > 0 && height > 0,
        "invalid PPM P6 dimensions: {width}x{height}"
    );
    ensure!(
        maxval == 255,
        "unsupported PPM P6 maxval: expected 255, got {maxval}"
    );

    // Per the Netpbm P6 specification, exactly one single whitespace byte
    // separates `maxval` from the binary raster payload.
    ensure!(
        pos < bytes.len() && is_ppm_whitespace(bytes[pos]),
        "missing whitespace separator after PPM P6 maxval"
    );
    pos += 1;

    let pixel_count = (width as usize)
        .checked_mul(height as usize)
        .ok_or_else(|| anyhow!("PPM P6 dimensions overflow: {width}x{height}"))?;
    let expected_rgb_bytes = pixel_count
        .checked_mul(3)
        .ok_or_else(|| anyhow!("PPM P6 RGB buffer size overflow"))?;
    let rgba_len = pixel_count
        .checked_mul(4)
        .ok_or_else(|| anyhow!("PPM P6 RGBA buffer size overflow"))?;

    let rgb = &bytes[pos..];
    ensure!(
        rgb.len() >= expected_rgb_bytes,
        "truncated PPM P6 pixel data: expected {expected_rgb_bytes} bytes, got {}",
        rgb.len()
    );

    let mut rgba = vec![255u8; rgba_len];
    for (src, dst) in rgb[..expected_rgb_bytes]
        .chunks_exact(3)
        .zip(rgba.chunks_exact_mut(4))
    {
        dst[0] = src[0];
        dst[1] = src[1];
        dst[2] = src[2];
    }

    Ok((width, height, rgba))
}

fn is_ppm_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c)
}

fn skip_ppm_ws_and_comments(bytes: &[u8], pos: &mut usize) {
    while *pos < bytes.len() {
        let b = bytes[*pos];
        if is_ppm_whitespace(b) {
            *pos += 1;
        } else if b == b'#' {
            *pos += 1;
            while *pos < bytes.len() && bytes[*pos] != b'\n' {
                *pos += 1;
            }
        } else {
            break;
        }
    }
}

fn read_ppm_token<'a>(bytes: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    skip_ppm_ws_and_comments(bytes, pos);
    let start = *pos;
    while *pos < bytes.len() && !is_ppm_whitespace(bytes[*pos]) && bytes[*pos] != b'#' {
        *pos += 1;
    }
    if *pos > start {
        Some(&bytes[start..*pos])
    } else {
        None
    }
}

fn parse_ppm_u32(bytes: &[u8], pos: &mut usize, field: &str) -> Result<u32> {
    let token = read_ppm_token(bytes, pos).ok_or_else(|| anyhow!("missing PPM P6 {field}"))?;
    let text = std::str::from_utf8(token).with_context(|| format!("non-UTF-8 PPM P6 {field}"))?;
    text.parse::<u32>()
        .with_context(|| format!("invalid PPM P6 {field}: `{text}`"))
}

/// Parses the stdout of `pdfinfo` (either single-summary or `-f 1 -l N`
/// per-page output) into a 1-indexed list of [`PageDimensions`].
pub fn parse_pdfinfo_output(stdout: &str) -> Result<Vec<PageDimensions>> {
    let mut page_count: Option<u32> = None;
    let mut default_size: Option<(f32, f32)> = None;
    let mut per_page_sizes: Vec<PageDimensions> = Vec::new();

    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Pages:") {
            if let Ok(count) = rest.trim().parse::<u32>() {
                page_count = Some(count);
            }
        } else if let Some(rest) = trimmed.strip_prefix("Page size:") {
            if let Some(dims) = parse_size_pts(rest) {
                default_size = Some(dims);
            }
        } else if let Some(rest) = trimmed.strip_prefix("Page ") {
            if let Some((page_num_str, size_part)) = rest.split_once("size:") {
                if let (Ok(page_num), Some((width_pt, height_pt))) = (
                    page_num_str.trim().parse::<u32>(),
                    parse_size_pts(size_part),
                ) {
                    if page_num >= 1 {
                        per_page_sizes.push(PageDimensions {
                            page: page_num,
                            width_pt,
                            height_pt,
                        });
                    }
                }
            }
        }
    }

    if !per_page_sizes.is_empty() {
        per_page_sizes.sort_by_key(|p| p.page);
        return Ok(per_page_sizes);
    }

    let count =
        page_count.ok_or_else(|| anyhow!("pdfinfo output did not contain a `Pages:` field"))?;
    let (width_pt, height_pt) =
        default_size.unwrap_or((DEFAULT_PAGE_WIDTH_PT, DEFAULT_PAGE_HEIGHT_PT));

    Ok((1..=count)
        .map(|page| PageDimensions {
            page,
            width_pt,
            height_pt,
        })
        .collect())
}

fn parse_size_pts(input: &str) -> Option<(f32, f32)> {
    let (width_part, rest) = input.split_once('x')?;
    let width_pt = width_part.trim().parse::<f32>().ok()?;
    let height_token = rest.split_whitespace().next()?;
    let height_pt = height_token.parse::<f32>().ok()?;
    if width_pt.is_finite() && height_pt.is_finite() && width_pt > 0.0 && height_pt > 0.0 {
        Some((width_pt, height_pt))
    } else {
        None
    }
}

/// Parses `<word xMin="..." yMin="..." xMax="..." yMax="...">text</word>`
/// elements produced by `pdftotext -bbox-layout` into [`TextBox`] overlays.
pub fn parse_pdftotext_bbox(xhtml: &str, page: u32) -> Vec<TextBox> {
    let mut boxes = Vec::new();
    let mut remaining = xhtml;

    while let Some(word_start) = remaining.find("<word") {
        let after_tag = &remaining[word_start + "<word".len()..];
        let Some(first_char) = after_tag.chars().next() else {
            break;
        };
        if !first_char.is_whitespace() && first_char != '>' {
            remaining = after_tag;
            continue;
        }

        let Some(open_end) = after_tag.find('>') else {
            break;
        };
        let attrs = &after_tag[..open_end];
        let body_and_rest = &after_tag[open_end + 1..];
        let Some(close_idx) = body_and_rest.find("</word>") else {
            break;
        };
        let raw_text = &body_and_rest[..close_idx];
        remaining = &body_and_rest[close_idx + "</word>".len()..];

        let Some(x_min) = parse_xml_attr_f32(attrs, "xMin") else {
            continue;
        };
        let Some(y_min) = parse_xml_attr_f32(attrs, "yMin") else {
            continue;
        };
        let Some(x_max) = parse_xml_attr_f32(attrs, "xMax") else {
            continue;
        };
        let Some(y_max) = parse_xml_attr_f32(attrs, "yMax") else {
            continue;
        };

        let text = decode_xml_entities(raw_text);
        if text.is_empty() {
            continue;
        }

        boxes.push(TextBox {
            page,
            x_pt: x_min,
            y_pt: y_min,
            width_pt: (x_max - x_min).max(0.0),
            height_pt: (y_max - y_min).max(0.0),
            text,
        });
    }

    boxes
}

fn parse_xml_attr_f32(attrs: &str, name: &str) -> Option<f32> {
    let mut search = attrs;
    while let Some(idx) = search.find(name) {
        let after_name = &search[idx + name.len()..];
        let after_ws = after_name.trim_start();
        if let Some(after_eq) = after_ws.strip_prefix('=') {
            let after_eq_ws = after_eq.trim_start();
            let quote = after_eq_ws.chars().next()?;
            if quote == '"' || quote == '\'' {
                let value_rest = &after_eq_ws[1..];
                let end_quote = value_rest.find(quote)?;
                return value_rest[..end_quote].trim().parse::<f32>().ok();
            }
        }
        search = after_name;
    }
    None
}

fn decode_xml_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }

    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after_amp = &rest[amp + 1..];
        if let Some(semi) = after_amp.find(';') {
            let entity = &after_amp[..semi];
            let decoded_char = match entity {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                    u32::from_str_radix(&entity[2..], 16)
                        .ok()
                        .and_then(char::from_u32)
                }
                _ if entity.starts_with('#') => {
                    entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                }
                _ => None,
            };
            if let Some(ch) = decoded_char {
                out.push(ch);
            } else {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
            rest = &after_amp[semi + 1..];
        } else {
            out.push('&');
            rest = after_amp;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_raster_dimensions_respects_tile_limits() {
        let (width, height) = compute_raster_dimensions(612.0, 792.0, 144.0).unwrap();
        assert_eq!((width, height), (1224, 1584));

        // Oversized poster page at high DPI must clamp proportionally below MAX_TILE_BYTES.
        let (poster_w, poster_h) = compute_raster_dimensions(4000.0, 6000.0, 432.0).unwrap();
        assert!(poster_w <= MAX_TILE_DIMENSION);
        assert!(poster_h <= MAX_TILE_DIMENSION);
        assert!((poster_w as usize) * (poster_h as usize) * 4 <= MAX_TILE_BYTES);
    }

    #[test]
    fn parse_pdfinfo_uniform_pages() {
        let stdout = "\
Title:          Attention Is All You Need
Pages:          3
Page size:      612 x 792 pts (letter)
Page rot:       0
File size:      2215244 bytes
";
        let pages = parse_pdfinfo_output(stdout).unwrap();
        assert_eq!(
            pages,
            vec![
                PageDimensions {
                    page: 1,
                    width_pt: 612.0,
                    height_pt: 792.0,
                },
                PageDimensions {
                    page: 2,
                    width_pt: 612.0,
                    height_pt: 792.0,
                },
                PageDimensions {
                    page: 3,
                    width_pt: 612.0,
                    height_pt: 792.0,
                },
            ]
        );
    }

    #[test]
    fn parse_pdfinfo_per_page_mixed_dimensions() {
        let stdout = "\
Pages:          2
Page    1 size: 595.28 x 841.89 pts (A4)
Page    1 rot:  0
Page    2 size: 841.89 x 595.28 pts (A4)
Page    2 rot:  0
";
        let pages = parse_pdfinfo_output(stdout).unwrap();
        assert_eq!(pages.len(), 2);
        assert_eq!(pages[0].page, 1);
        assert!((pages[0].width_pt - 595.28).abs() < 0.01);
        assert!((pages[0].height_pt - 841.89).abs() < 0.01);
        assert_eq!(pages[1].page, 2);
        assert!((pages[1].width_pt - 841.89).abs() < 0.01);
        assert!((pages[1].height_pt - 595.28).abs() < 0.01);
    }

    #[test]
    fn parse_pdfinfo_missing_pages_errors() {
        let err = parse_pdfinfo_output("Title: Empty\n").unwrap_err();
        assert!(err.to_string().contains("Pages:"));
    }

    #[test]
    fn parse_pdftotext_bbox_extracts_words_and_unescapes_entities() {
        let xhtml = r#"<!DOCTYPE html PUBLIC "-//W3C//DTD XHTML 1.0 Transitional//EN">
<html xmlns="http://www.w3.org/1999/xhtml">
<body>
<doc>
  <page width="612.000000" height="792.000000">
    <flow>
      <block xMin="72.00" yMin="72.00" xMax="250.00" yMax="90.00">
        <line xMin="72.00" yMin="72.00" xMax="250.00" yMax="90.00">
          <word xMin="72.00" yMin="72.50" xMax="120.25" yMax="84.50">Theorem</word>
          <word xMin="125.00" yMin="72.50" xMax="180.00" yMax="84.50">A&amp;B&lt;1&gt;</word>
          <word xMin="185.00" yMin="72.50" xMax="220.00" yMax="84.50">&#x3B1;=&quot;x&quot;</word>
        </line>
      </block>
    </flow>
  </page>
</doc>
</body>
</html>"#;

        let boxes = parse_pdftotext_bbox(xhtml, 2);
        assert_eq!(boxes.len(), 3);

        assert_eq!(boxes[0].page, 2);
        assert_eq!(boxes[0].text, "Theorem");
        assert!((boxes[0].x_pt - 72.0).abs() < 0.01);
        assert!((boxes[0].y_pt - 72.5).abs() < 0.01);
        assert!((boxes[0].width_pt - 48.25).abs() < 0.01);
        assert!((boxes[0].height_pt - 12.0).abs() < 0.01);

        assert_eq!(boxes[1].text, "A&B<1>");
        assert_eq!(boxes[2].text, "α=\"x\"");
    }

    #[test]
    fn parse_ppm_p6_valid_pixels_and_whitespace_first_byte() {
        let mut ppm = b"P6\n2 1\n255\n".to_vec();
        ppm.extend_from_slice(&[0x20, 0x0a, 0x23, 10, 20, 30]);

        let (width, height, rgba) = parse_ppm_p6_to_rgba(&ppm).unwrap();
        assert_eq!(width, 2);
        assert_eq!(height, 1);
        assert_eq!(rgba, vec![0x20, 0x0a, 0x23, 255, 10, 20, 30, 255]);
    }

    #[test]
    fn parse_ppm_p6_with_header_comments() {
        let mut ppm =
            b"P6\n# generated by pdftoppm\n2 # width comment\n2\n# maxval comment\n255\n".to_vec();
        ppm.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 128, 64, 32]);

        let (width, height, rgba) = parse_ppm_p6_to_rgba(&ppm).unwrap();
        assert_eq!(width, 2);
        assert_eq!(height, 2);
        assert_eq!(
            rgba,
            vec![
                255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 128, 64, 32, 255,
            ]
        );
    }

    #[test]
    fn parse_ppm_p6_truncated_buffer_errors() {
        let mut ppm = b"P6\n2 2\n255\n".to_vec();
        ppm.extend_from_slice(&[1, 2, 3, 4, 5]);

        let err = parse_ppm_p6_to_rgba(&ppm).unwrap_err();
        assert!(err.to_string().contains("truncated"));
    }

    #[test]
    fn parse_ppm_p6_rejects_invalid_magic_and_maxval() {
        let bad_magic = b"P3\n1 1\n255\n255 0 0\n";
        assert!(parse_ppm_p6_to_rgba(bad_magic).is_err());

        let bad_maxval = b"P6\n1 1\n65535\n\x00\x00\x00\x00\x00\x00";
        assert!(parse_ppm_p6_to_rgba(bad_maxval).is_err());
    }

    fn write_minimal_two_page_pdf(path: &Path) {
        // Minimal valid PDF 1.4 with two pages of different dimensions:
        // page 1: 200x300 pt with a red rectangle; page 2: 300x200 pt with a blue rectangle.
        let mut pdf = Vec::new();
        pdf.extend_from_slice(b"%PDF-1.4\n");

        let mut offsets = vec![0usize];
        let mut push_obj = |body: &[u8]| {
            offsets.push(pdf.len());
            pdf.extend_from_slice(body);
        };

        push_obj(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");
        push_obj(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R 5 0 R] /Count 2 >>\nendobj\n");
        push_obj(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] /Contents 4 0 R >>\nendobj\n",
        );
        let stream1 = b"1 0 0 rg 10 10 180 280 re f\n";
        push_obj(
            format!(
                "4 0 obj\n<< /Length {} >>\nstream\n{}endstream\nendobj\n",
                stream1.len(),
                std::str::from_utf8(stream1).unwrap()
            )
            .as_bytes(),
        );
        push_obj(
            b"5 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 200] /Contents 6 0 R >>\nendobj\n",
        );
        let stream2 = b"0 0 1 rg 10 10 280 180 re f\n";
        push_obj(
            format!(
                "6 0 obj\n<< /Length {} >>\nstream\n{}endstream\nendobj\n",
                stream2.len(),
                std::str::from_utf8(stream2).unwrap()
            )
            .as_bytes(),
        );

        let xref_offset = pdf.len();
        pdf.extend_from_slice(format!("xref\n0 {}\n", offsets.len()).as_bytes());
        pdf.extend_from_slice(b"0000000000 65535 f \n");
        for offset in &offsets[1..] {
            pdf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        pdf.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
                offsets.len()
            )
            .as_bytes(),
        );
        std::fs::write(path, pdf).unwrap();
    }

    #[test]
    fn native_and_auto_backends_render_valid_rgba_colors_and_mixed_page_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let pdf_path = dir.path().join("synthetic.pdf");
        write_minimal_two_page_pdf(&pdf_path);

        let verify_backend = |backend: &dyn PdfBackend| {
            let pages = backend.page_dimensions(&pdf_path).unwrap();
            assert_eq!(pages.len(), 2, "backend={}", backend.backend_name());
            assert!((pages[0].width_pt - 200.0).abs() < 1.0);
            assert!((pages[0].height_pt - 300.0).abs() < 1.0);
            assert!((pages[1].width_pt - 300.0).abs() < 1.0);
            assert!((pages[1].height_pt - 200.0).abs() < 1.0);

            // Page 1 center pixel should be red (R > 200, G < 50, B < 50, A == 255).
            let (width1, height1, rgba1) = backend.render_page_rgba(&pdf_path, 1, 72.0).unwrap();
            assert_eq!(rgba1.len(), (width1 as usize) * (height1 as usize) * 4);
            let center1 = ((height1 as usize / 2) * (width1 as usize) + (width1 as usize / 2)) * 4;
            assert!(
                rgba1[center1] > 200 && rgba1[center1 + 1] < 50 && rgba1[center1 + 2] < 50 && rgba1[center1 + 3] == 255,
                "expected red center pixel on page 1 for {}, got {:?}",
                backend.backend_name(),
                &rgba1[center1..center1 + 4]
            );

            // Page 2 center pixel should be blue (R < 50, G < 50, B > 200, A == 255).
            let (width2, height2, rgba2) = backend.render_page_rgba(&pdf_path, 2, 72.0).unwrap();
            assert_eq!(rgba2.len(), (width2 as usize) * (height2 as usize) * 4);
            let center2 = ((height2 as usize / 2) * (width2 as usize) + (width2 as usize / 2)) * 4;
            assert!(
                rgba2[center2] < 50 && rgba2[center2 + 1] < 50 && rgba2[center2 + 2] > 200 && rgba2[center2 + 3] == 255,
                "expected blue center pixel on page 2 for {}, got {:?}",
                backend.backend_name(),
                &rgba2[center2..center2 + 4]
            );

            backend.invalidate_document(&pdf_path);
        };

        let auto_backend = AutoPdfBackend::detect();
        verify_backend(&auto_backend);

        #[cfg(unix)]
        {
            if let Some(pdfium) = native::PdfiumBackend::try_load() {
                verify_backend(&pdfium);
            }
            if let Some(poppler_glib) = native::PopplerGlibBackend::try_load() {
                verify_backend(&poppler_glib);
            }
        }
    }
}
