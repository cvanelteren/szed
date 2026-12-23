use std::mem;
use std::sync::Arc;

use gpui::{
    App, ClipboardItem, Context, DevicePixels, Entity, ParsedSvg, Pixels, RenderImage,
    SMOOTH_SVG_SCALE_FACTOR, SharedString, SvgSize, Task, Window, div, img, px, size,
};
use language::Buffer;
use settings::Settings as _;
use ui::{IntoElement, Label, Styled, prelude::*};
use util::ResultExt as _;

use crate::outputs::image::ImageDisplayMetadata;
use crate::outputs::{OutputContent, plain};
use crate::repl_settings::ReplSettings;

const MAX_SVG_SOURCE_BYTES: usize = 16 * 1024 * 1024;
const MAX_SVG_RASTER_DIMENSION: u32 = 4096;

#[derive(Clone)]
struct LoadedSvg {
    _parsed: Arc<ParsedSvg>,
    render_image: Arc<RenderImage>,
    intrinsic_size: (f32, f32),
}

enum SvgRenderState {
    Loading,
    Loaded(LoadedSvg),
    Error(SharedString),
}

/// Renders `image/svg+xml` notebook and REPL outputs using GPUI's native `SvgRenderer`.
///
/// Parsing and rasterization happen asynchronously on a background thread so large
/// scientific figures (Matplotlib, Plotato, Seaborn, Graphviz, etc.) never block the UI.
pub struct SvgView {
    raw_svg: SharedString,
    metadata: ImageDisplayMetadata,
    state: SvgRenderState,
    _render_task: Task<()>,
}

pub(crate) fn compute_svg_raster_size(
    intrinsic_size: (f32, f32),
    scale_factor: f32,
) -> (u32, u32) {
    let (svg_width, svg_height) = intrinsic_size;
    if !svg_width.is_finite()
        || !svg_height.is_finite()
        || svg_width <= 0.0
        || svg_height <= 0.0
    {
        return (1, 1);
    }

    let effective_scale = scale_factor.clamp(1.0, 4.0);
    let mut target_width = svg_width * effective_scale;
    let mut target_height = svg_height * effective_scale;

    let max_dimension = MAX_SVG_RASTER_DIMENSION as f32;
    let clamp_ratio = (max_dimension / target_width)
        .min(max_dimension / target_height)
        .min(1.0);
    target_width *= clamp_ratio;
    target_height *= clamp_ratio;

    (
        (target_width.round() as u32).clamp(1, MAX_SVG_RASTER_DIMENSION),
        (target_height.round() as u32).clamp(1, MAX_SVG_RASTER_DIMENSION),
    )
}

fn scale_logical_dimensions(
    logical_width: f32,
    logical_height: f32,
    max_width: Option<Pixels>,
    max_height: Option<Pixels>,
) -> (Pixels, Pixels) {
    let mut width = Pixels::from(logical_width.max(1.0));
    let mut height = Pixels::from(logical_height.max(1.0));

    let mut scale: f32 = 1.0;
    if let Some(max_width) = max_width
        && width > max_width
    {
        scale = scale.min(max_width / width);
    }
    if let Some(max_height) = max_height
        && height > max_height
    {
        scale = scale.min(max_height / height);
    }
    if scale < 1.0 {
        width *= scale;
        height *= scale;
    }

    (width, height)
}

impl SvgView {
    pub fn new(
        svg_source: String,
        metadata: ImageDisplayMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let raw_svg: SharedString = svg_source.clone().into();
        let display_scale_factor = window.scale_factor().max(1.0);

        if svg_source.trim().is_empty() {
            return Self {
                raw_svg,
                metadata,
                state: SvgRenderState::Error("Empty SVG output".into()),
                _render_task: Task::ready(()),
            };
        }

        if svg_source.len() > MAX_SVG_SOURCE_BYTES {
            return Self {
                raw_svg,
                metadata,
                state: SvgRenderState::Error(
                    format!(
                        "SVG output exceeds maximum supported size ({:.1} MB)",
                        svg_source.len() as f64 / (1024.0 * 1024.0)
                    )
                    .into(),
                ),
                _render_task: Task::ready(()),
            };
        }

        let renderer = cx.svg_renderer();
        let background_task = cx.background_spawn(async move {
            let parsed = match renderer.parse_svg(svg_source.as_bytes()) {
                Ok(parsed) => Arc::new(parsed),
                Err(error) => return SvgRenderState::Error(format!("Invalid SVG: {error}").into()),
            };

            let baseline_image = match renderer.render_parsed(&parsed, SvgSize::ScaleFactor(1.0)) {
                Ok(image) => image,
                Err(error) => {
                    return SvgRenderState::Error(format!("Failed to render SVG: {error}").into());
                }
            };

            let baseline_size = baseline_image.size(0);
            let intrinsic_width =
                (i32::from(baseline_size.width) as f32 / SMOOTH_SVG_SCALE_FACTOR).max(1.0);
            let intrinsic_height =
                (i32::from(baseline_size.height) as f32 / SMOOTH_SVG_SCALE_FACTOR).max(1.0);
            let intrinsic_size = (intrinsic_width, intrinsic_height);

            let (target_width, target_height) =
                compute_svg_raster_size(intrinsic_size, display_scale_factor.max(2.0));
            let baseline_width = i32::from(baseline_size.width).max(1) as u32;
            let baseline_height = i32::from(baseline_size.height).max(1) as u32;

            let render_image = if target_width != baseline_width || target_height != baseline_height
            {
                let exact_size = size(
                    DevicePixels(target_width as i32),
                    DevicePixels(target_height as i32),
                );
                renderer
                    .render_parsed(&parsed, SvgSize::ExactSize(exact_size))
                    .unwrap_or(baseline_image)
            } else {
                baseline_image
            };

            SvgRenderState::Loaded(LoadedSvg {
                _parsed: parsed,
                render_image,
                intrinsic_size,
            })
        });

        let render_task = cx.spawn_in(window, async move |this, cx| {
            let next_state = background_task.await;
            let updated = this.update_in(cx, |view, window, cx| {
                if let SvgRenderState::Loaded(previous) = mem::replace(&mut view.state, next_state) {
                    window.drop_image(previous.render_image).log_err();
                }
                cx.notify();
            });
            if updated.is_err() {
                log::debug!("SvgView dropped before background SVG render completed");
            }
        });

        Self {
            raw_svg,
            metadata,
            state: SvgRenderState::Loading,
            _render_task: render_task,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_loaded(&self) -> bool {
        matches!(self.state, SvgRenderState::Loaded(_))
    }

    #[cfg(test)]
    pub(crate) fn error_message(&self) -> Option<&str> {
        match &self.state {
            SvgRenderState::Error(message) => Some(message.as_ref()),
            _ => None,
        }
    }

    fn display_size(
        &self,
        intrinsic_size: (f32, f32),
        max_width: Option<Pixels>,
        max_height: Option<Pixels>,
    ) -> (Pixels, Pixels) {
        let (logical_width, logical_height) =
            self.metadata.resolved_logical_size(intrinsic_size.0, intrinsic_size.1);
        scale_logical_dimensions(logical_width, logical_height, max_width, max_height)
    }
}

impl Render for SvgView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.state {
            SvgRenderState::Loading => div()
                .py_1()
                .child(Label::new("Rendering SVG...").color(Color::Muted).size(LabelSize::Small))
                .into_any_element(),
            SvgRenderState::Error(message) => div()
                .py_1()
                .child(Label::new(message.clone()).color(Color::Error).size(LabelSize::Small))
                .into_any_element(),
            SvgRenderState::Loaded(loaded) => {
                let settings = ReplSettings::get_global(cx);
                let max_width = plain::max_width_for_columns(settings.max_columns, window, cx);
                let max_height = if settings.output_max_height_lines > 0 {
                    Some(window.line_height() * settings.output_max_height_lines as f32)
                } else {
                    None
                };

                let (width, height) =
                    self.display_size(loaded.intrinsic_size, max_width, max_height);
                let image = loaded.render_image.clone();
                let mut container = h_flex().rounded_sm().overflow_hidden();
                match self.metadata.needs_background.as_deref() {
                    Some("light") => {
                        container = container.bg(gpui::white()).p(px(4.));
                    }
                    Some("dark") => {
                        container = container.bg(gpui::black()).p(px(4.));
                    }
                    _ => {}
                }

                container.child(img(image).w(width).h(height)).into_any_element()
            }
        }
    }
}

impl OutputContent for SvgView {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        Some(ClipboardItem::new_string(self.raw_svg.to_string()))
    }

    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn has_buffer_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn buffer_content(&mut self, _window: &mut Window, cx: &mut App) -> Option<Entity<Buffer>> {
        let source = self.raw_svg.to_string();
        let buffer = cx.new(|cx| {
            let mut buffer =
                Buffer::local(source, cx).with_language(language::PLAIN_TEXT.clone(), cx);
            buffer.set_capability(language::Capability::ReadOnly, cx);
            buffer
        });
        Some(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use settings::SettingsStore;

    #[test]
    fn test_compute_svg_raster_size_clamps_large_dimensions() {
        let (width, height) = compute_svg_raster_size((3000.0, 1500.0), 2.0);
        assert_eq!(width, MAX_SVG_RASTER_DIMENSION);
        assert_eq!(height, MAX_SVG_RASTER_DIMENSION / 2);
    }

    #[gpui::test]
    async fn test_svg_view_renders_valid_svg_via_gpui_renderer(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });

        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" width="120" height="80">
            <rect width="120" height="80" fill="blue"/>
            <circle cx="60" cy="40" r="24" fill="white"/>
        </svg>"#;

        let cx = cx.add_empty_window();
        let view = cx.update(|window, cx| {
            cx.new(|cx| SvgView::new(svg.to_string(), ImageDisplayMetadata::default(), window, cx))
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert!(
                view.is_loaded(),
                "expected SVG to load, got error: {:?}",
                view.error_message()
            );
        });
    }

    #[gpui::test]
    async fn test_svg_view_reports_invalid_svg_error(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });

        let cx = cx.add_empty_window();
        let view = cx.update(|window, cx| {
            cx.new(|cx| {
                SvgView::new(
                    "<not-valid-svg".to_string(),
                    ImageDisplayMetadata::default(),
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert!(!view.is_loaded());
            assert!(view.error_message().is_some());
        });
    }
}
