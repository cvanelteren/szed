use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use anyhow::{Context as _, Result};
use gpui::{App, Context, RenderImage, Task, WeakEntity, prelude::*};
use org_core::latex_to_typst_math;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RenderedAssetKey {
    Math {
        source: String,
        display: bool,
        dark_mode: bool,
    },
    SvgFile {
        path: PathBuf,
    },
    PdfPage {
        path: PathBuf,
        page: u32,
    },
}

pub enum AssetState {
    Loading,
    Ready(Arc<RenderImage>),
    Failed(String),
}

struct CachedAsset {
    state: Arc<OnceLock<Result<Arc<RenderImage>, String>>>,
    _task: Task<()>,
}

/// Content-hashed background rasterizer for:
/// - LaTeX & Typst math (`typst compile --format svg` + GPUI native `cx.svg_renderer()`)
/// - Local `.svg` embeds (via GPUI `cx.svg_renderer()`)
/// - Local `.pdf` page thumbnails (`pdftoppm -png -singlefile`)
#[derive(Default)]
pub struct OrgMediaCache {
    entries: HashMap<RenderedAssetKey, CachedAsset>,
}

impl OrgMediaCache {
    pub fn clear(&mut self, cx: &mut App) {
        for entry in self.entries.values() {
            if let Some(Ok(image)) = entry.state.get() {
                cx.drop_image(image.clone(), None);
            }
        }
        self.entries.clear();
    }

    pub fn get_or_render<V: 'static>(
        &mut self,
        key: RenderedAssetKey,
        view: WeakEntity<V>,
        cx: &mut Context<V>,
    ) -> AssetState {
        if let Some(existing) = self.entries.get(&key) {
            return match existing.state.get() {
                Some(Ok(img)) => AssetState::Ready(img.clone()),
                Some(Err(err)) => AssetState::Failed(err.clone()),
                None => AssetState::Loading,
            };
        }

        let state = Arc::new(OnceLock::new());
        let svg_renderer = cx.svg_renderer();
        let key_clone = key.clone();
        let state_clone = state.clone();

        let task = cx.spawn(async move |_, cx| {
            let rendered = cx
                .background_spawn(async move {
                    match key_clone {
                        RenderedAssetKey::Math {
                            source,
                            display,
                            dark_mode,
                        } => render_math_via_typst(&source, display, dark_mode, &svg_renderer).await,
                        RenderedAssetKey::SvgFile { path } => {
                            render_svg_file(&path, &svg_renderer)
                        }
                        RenderedAssetKey::PdfPage { path, page } => {
                            render_pdf_thumbnail(&path, page, &svg_renderer).await
                        }
                    }
                })
                .await
                .map_err(|err| format!("{err:#}"));

            let _ = state_clone.set(rendered);
            let _ = view.update(cx, |_, cx| cx.notify());
        });

        self.entries.insert(key, CachedAsset { state, _task: task });
        AssetState::Loading
    }
}

async fn render_math_via_typst(
    source: &str,
    display: bool,
    dark_mode: bool,
    svg_renderer: &gpui::SvgRenderer,
) -> Result<Arc<RenderImage>> {
    let typst_expr = latex_to_typst_math(source);
    let fg = if dark_mode { "#e6edf3" } else { "#1f2328" };
    let font_size = if display { "14pt" } else { "11pt" };
    let math_block = if display {
        format!("$ {typst_expr} $")
    } else {
        format!("${typst_expr}$")
    };
    let doc = format!(
        "#set page(width: auto, height: auto, margin: 4pt, fill: none)\n#set text(size: {font_size}, fill: rgb(\"{fg}\"))\n{math_block}\n"
    );

    let unique = uuid::Uuid::new_v4();
    let tmp_dir = std::env::temp_dir().join("szed-org-math");
    std::fs::create_dir_all(&tmp_dir)?;
    let typ_file = tmp_dir.join(format!("{unique}.typ"));
    let svg_file = tmp_dir.join(format!("{unique}.svg"));
    std::fs::write(&typ_file, doc)?;

    let output = util::command::new_command("typst")
        .args([
            "compile",
            "--format",
            "svg",
            &typ_file.to_string_lossy(),
            &svg_file.to_string_lossy(),
        ])
        .output()
        .await
        .context("failed to run `typst compile` for math")?;

    let _ = std::fs::remove_file(&typ_file);
    if !output.status.success() {
        let _ = std::fs::remove_file(&svg_file);
        anyhow::bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }

    let svg_bytes = std::fs::read(&svg_file)?;
    let _ = std::fs::remove_file(&svg_file);
    rasterize_svg_bytes(&svg_bytes, 2.0, svg_renderer)
}

fn render_svg_file(path: &Path, svg_renderer: &gpui::SvgRenderer) -> Result<Arc<RenderImage>> {
    let bytes =
        std::fs::read(path).with_context(|| format!("failed to read SVG {}", path.display()))?;
    rasterize_svg_bytes(&bytes, 1.5, svg_renderer)
}

fn rasterize_svg_bytes(
    bytes: &[u8],
    scale: f32,
    svg_renderer: &gpui::SvgRenderer,
) -> Result<Arc<RenderImage>> {
    let parsed = svg_renderer
        .parse_svg(bytes)
        .map_err(|err| anyhow::anyhow!("SVG parse error: {err}"))?;
    svg_renderer
        .render_parsed(&parsed, scale)
        .map_err(|err| anyhow::anyhow!("SVG rasterize error: {err}"))
}

async fn render_pdf_thumbnail(
    path: &Path,
    page: u32,
    svg_renderer: &gpui::SvgRenderer,
) -> Result<Arc<RenderImage>> {
    let unique = uuid::Uuid::new_v4();
    let tmp_dir = std::env::temp_dir().join("szed-org-pdf");
    std::fs::create_dir_all(&tmp_dir)?;
    let prefix = tmp_dir.join(format!("{unique}"));
    let page_str = page.max(1).to_string();

    let output = util::command::new_command("pdftoppm")
        .args([
            "-png",
            "-r",
            "110",
            "-singlefile",
            "-f",
            &page_str,
            "-l",
            &page_str,
            &path.to_string_lossy(),
            &prefix.to_string_lossy(),
        ])
        .output()
        .await
        .context("failed to invoke `pdftoppm` for PDF embed thumbnail")?;

    let png_path = prefix.with_extension("png");
    if !output.status.success() || !png_path.exists() {
        let _ = std::fs::remove_file(&png_path);
        anyhow::bail!("{}", String::from_utf8_lossy(&output.stderr).trim());
    }

    let png_bytes = std::fs::read(&png_path)?;
    let _ = std::fs::remove_file(&png_path);

    let decoded = gpui::Image::from_bytes(gpui::ImageFormat::PNG, png_bytes);
    decoded
        .to_image_data(svg_renderer.clone())
        .map_err(|err| anyhow::anyhow!("PNG decode error: {err}"))
}
