use std::mem;
use std::sync::Arc;

use anyhow::Result;
use base64::{
    Engine as _, alphabet,
    engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig},
};
use gpui::{
    App, ClipboardItem, Context, Image, ImageFormat, Pixels, RenderImage, SharedString, Task,
    Window, div, img, px,
};
use settings::Settings as _;
use ui::{IntoElement, Label, LabelSize, Styled, prelude::*};
use util::ResultExt as _;

use crate::outputs::{OutputContent, plain};
use crate::repl_settings::ReplSettings;

const MAX_IMAGE_PIXELS: u64 = 64_000_000;
const BASELINE_CSS_DPI: f32 = 96.0;
const HIDPI_DPI_THRESHOLD: f32 = 144.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageDisplayMetadata {
    pub width: Option<f32>,
    pub height: Option<f32>,
    pub needs_background: Option<String>,
}

impl ImageDisplayMetadata {
    pub fn from_jupyter_metadata(
        metadata: Option<&serde_json::Map<String, serde_json::Value>>,
        mime_type: &str,
    ) -> Self {
        let Some(metadata) = metadata else {
            return Self::default();
        };

        let mime_meta = metadata.get(mime_type).and_then(|value| value.as_object());
        let width = mime_meta
            .and_then(|map| map.get("width"))
            .and_then(|value| value.as_f64())
            .map(|value| value as f32)
            .filter(|value| value.is_finite() && *value > 0.0);
        let height = mime_meta
            .and_then(|map| map.get("height"))
            .and_then(|value| value.as_f64())
            .map(|value| value as f32)
            .filter(|value| value.is_finite() && *value > 0.0);
        let needs_background = mime_meta
            .and_then(|map| map.get("needs_background"))
            .or_else(|| metadata.get("needs_background"))
            .and_then(|value| value.as_str())
            .map(ToString::to_string);

        Self {
            width,
            height,
            needs_background,
        }
    }

    pub(crate) fn resolved_logical_size(&self, intrinsic_w: f32, intrinsic_h: f32) -> (f32, f32) {
        if intrinsic_w <= 0.0 || intrinsic_h <= 0.0 {
            return (1.0, 1.0);
        }
        match (self.width, self.height) {
            (Some(width), Some(height)) => (width, height),
            (Some(width), None) => (width, intrinsic_h * (width / intrinsic_w)),
            (None, Some(height)) => (intrinsic_w * (height / intrinsic_h), height),
            (None, None) => (intrinsic_w, intrinsic_h),
        }
    }
}

struct DecodedImage {
    clipboard_image: Arc<Image>,
    logical_width: f32,
    logical_height: f32,
    image: Arc<RenderImage>,
}

enum ImageState {
    Loading,
    Loaded(DecodedImage),
    Error(SharedString),
}

/// ImageView renders an image inline in an editor or notebook cell, supporting
/// asynchronous decoding and HiDPI/Retina PNG sizing metadata.
pub struct ImageView {
    metadata: ImageDisplayMetadata,
    state: ImageState,
    _decode_task: Task<()>,
}

pub const STANDARD_INDIFFERENT: GeneralPurpose = GeneralPurpose::new(
    &alphabet::STANDARD,
    GeneralPurposeConfig::new()
        .with_encode_padding(false)
        .with_decode_padding_mode(DecodePaddingMode::Indifferent),
);

/// Parses a PNG's `pHYs` chunk (when unit == meters) and returns `(dpi_x, dpi_y)`.
pub(crate) fn parse_png_dpi(bytes: &[u8]) -> Option<(f32, f32)> {
    const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if bytes.len() < 8 || &bytes[..8] != PNG_SIGNATURE {
        return None;
    }

    let mut offset = 8usize;
    while offset + 12 <= bytes.len() {
        let length = u32::from_be_bytes(bytes[offset..offset + 4].try_into().ok()?) as usize;
        let chunk_type = &bytes[offset + 4..offset + 8];
        let data_start = offset + 8;
        let data_end = data_start.checked_add(length)?;
        let next_offset = data_end.checked_add(4)?;
        if next_offset > bytes.len() {
            return None;
        }

        if chunk_type == b"pHYs" && length == 9 {
            let ppu_x = u32::from_be_bytes(bytes[data_start..data_start + 4].try_into().ok()?);
            let ppu_y = u32::from_be_bytes(bytes[data_start + 4..data_start + 8].try_into().ok()?);
            let unit = bytes[data_start + 8];
            if unit == 1 && ppu_x > 0 && ppu_y > 0 {
                let dpi_x = ppu_x as f32 * 0.0254;
                let dpi_y = ppu_y as f32 * 0.0254;
                return Some((dpi_x, dpi_y));
            }
            return None;
        }

        if chunk_type == b"IDAT" || chunk_type == b"IEND" {
            break;
        }
        offset = next_offset;
    }

    None
}

fn decode_base64_image(
    base64_encoded_data: &str,
    metadata: &ImageDisplayMetadata,
) -> Result<DecodedImage> {
    let filtered = base64_encoded_data.replace(&[' ', '\n', '\t', '\r', '\x0b', '\x0c'][..], "");
    let bytes = STANDARD_INDIFFERENT.decode(filtered)?;

    let format = image::guess_format(&bytes)?;
    let png_dpi = if format == image::ImageFormat::Png {
        parse_png_dpi(&bytes)
    } else {
        None
    };

    let reader = image::ImageReader::with_format(std::io::Cursor::new(&bytes), format);
    if let Ok((w, h)) = reader.into_dimensions() {
        let pixel_count = (w as u64).saturating_mul(h as u64);
        if pixel_count > MAX_IMAGE_PIXELS {
            anyhow::bail!(
                "image dimensions {w}x{h} exceed maximum supported pixel count ({MAX_IMAGE_PIXELS})"
            );
        }
    }

    let mut data = image::load_from_memory_with_format(&bytes, format)?.into_rgba8();

    // Convert from RGBA to BGRA.
    for pixel in data.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }

    let pixel_height = data.height();
    let pixel_width = data.width();

    let (intrinsic_width, intrinsic_height) = match png_dpi {
        Some((dpi_x, dpi_y))
            if metadata.width.is_none()
                && metadata.height.is_none()
                && dpi_x >= HIDPI_DPI_THRESHOLD
                && dpi_y >= HIDPI_DPI_THRESHOLD =>
        {
            (
                (pixel_width as f32 * BASELINE_CSS_DPI / dpi_x).max(1.0),
                (pixel_height as f32 * BASELINE_CSS_DPI / dpi_y).max(1.0),
            )
        }
        _ => (pixel_width as f32, pixel_height as f32),
    };

    let (logical_width, logical_height) =
        metadata.resolved_logical_size(intrinsic_width, intrinsic_height);

    let gpui_image_data = RenderImage::new(vec![image::Frame::new(data)]);

    let format = match format {
        image::ImageFormat::Png => ImageFormat::PNG,
        image::ImageFormat::Jpeg => ImageFormat::JPEG,
        image::ImageFormat::Gif => ImageFormat::GIF,
        image::ImageFormat::WebP => ImageFormat::WEBP,
        image::ImageFormat::Tiff => ImageFormat::TIFF,
        image::ImageFormat::Bmp => ImageFormat::BMP,
        image::ImageFormat::Ico => ImageFormat::ICO,
        format => {
            anyhow::bail!("unsupported image format {format:?}");
        }
    };

    // Convert back to a GPUI image for use with the clipboard
    let clipboard_image = Arc::new(Image::from_bytes(format, bytes));

    Ok(DecodedImage {
        clipboard_image,
        logical_width,
        logical_height,
        image: Arc::new(gpui_image_data),
    })
}

impl ImageView {
    #[cfg(test)]
    pub fn from(base64_encoded_data: &str) -> Result<Self> {
        Self::from_with_metadata(base64_encoded_data, ImageDisplayMetadata::default())
    }

    #[cfg(test)]
    pub fn from_with_metadata(
        base64_encoded_data: &str,
        metadata: ImageDisplayMetadata,
    ) -> Result<Self> {
        let decoded = decode_base64_image(base64_encoded_data, &metadata)?;
        Ok(ImageView {
            metadata,
            state: ImageState::Loaded(decoded),
            _decode_task: Task::ready(()),
        })
    }

    /// Decodes a base64-encoded image asynchronously on a background thread so
    /// high-DPI plots never stall the GPUI UI thread.
    pub fn from_base64_async(
        base64_encoded_data: String,
        metadata: ImageDisplayMetadata,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let metadata_for_bg = metadata.clone();
        let decode_bg = cx.background_spawn(async move {
            match decode_base64_image(&base64_encoded_data, &metadata_for_bg) {
                Ok(decoded) => ImageState::Loaded(decoded),
                Err(error) => ImageState::Error(format!("Failed to load image: {error}").into()),
            }
        });

        let decode_task = cx.spawn_in(window, async move |this, cx| {
            let next_state = decode_bg.await;
            let updated = this.update_in(cx, |view, window, cx| {
                if let ImageState::Loaded(previous) = mem::replace(&mut view.state, next_state) {
                    window.drop_image(previous.image).log_err();
                }
                cx.notify();
            });
            if updated.is_err() {
                log::debug!("ImageView dropped before async image decode completed");
            }
        });

        Self {
            metadata,
            state: ImageState::Loading,
            _decode_task: decode_task,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_loaded(&self) -> bool {
        matches!(self.state, ImageState::Loaded(_))
    }

    #[cfg(test)]
    pub(crate) fn logical_dimensions(&self) -> Option<(f32, f32)> {
        match &self.state {
            ImageState::Loaded(decoded) => Some((decoded.logical_width, decoded.logical_height)),
            _ => None,
        }
    }

    fn scaled_size(
        logical_width: f32,
        logical_height: f32,
        line_height: Pixels,
        max_width: Option<Pixels>,
        max_height: Option<Pixels>,
    ) -> (Pixels, Pixels) {
        let (mut height, mut width) = if logical_height / f32::from(line_height) == u8::MAX as f32 {
            let height = u8::MAX as f32 * line_height;
            let width = Pixels::from(logical_width * f32::from(height) / logical_height);
            (height, width)
        } else {
            (Pixels::from(logical_height), Pixels::from(logical_width))
        };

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

        (height, width)
    }
}

impl Render for ImageView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        match &self.state {
            ImageState::Loading => div()
                .py_1()
                .child(
                    Label::new("Decoding image...")
                        .color(Color::Muted)
                        .size(LabelSize::Small),
                )
                .into_any_element(),
            ImageState::Error(message) => div()
                .py_1()
                .child(
                    Label::new(message.clone())
                        .color(Color::Error)
                        .size(LabelSize::Small),
                )
                .into_any_element(),
            ImageState::Loaded(decoded) => {
                let settings = ReplSettings::get_global(cx);
                let line_height = window.line_height();

                let max_width = plain::max_width_for_columns(settings.max_columns, window, cx);
                let max_height = if settings.output_max_height_lines > 0 {
                    Some(line_height * settings.output_max_height_lines as f32)
                } else {
                    None
                };

                let (height, width) = Self::scaled_size(
                    decoded.logical_width,
                    decoded.logical_height,
                    line_height,
                    max_width,
                    max_height,
                );

                let image = decoded.image.clone();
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

impl OutputContent for ImageView {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        match &self.state {
            ImageState::Loaded(decoded) => {
                Some(ClipboardItem::new_image(decoded.clipboard_image.as_ref()))
            }
            _ => None,
        }
    }

    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        matches!(self.state, ImageState::Loaded(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use serde_json::json;
    use settings::SettingsStore;

    fn encode_test_image(width: u32, height: u32) -> String {
        let image_buffer =
            image::ImageBuffer::from_pixel(width, height, image::Rgba([0, 0, 0, 255]));
        let image = image::DynamicImage::ImageRgba8(image_buffer);

        let mut bytes = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut bytes);
        if let Err(error) = image.write_to(&mut cursor, image::ImageFormat::Png) {
            panic!("failed to encode test image: {error}");
        }

        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn encode_test_image_with_dpi(width: u32, height: u32, dpi: u32) -> String {
        let image_buffer =
            image::ImageBuffer::from_pixel(width, height, image::Rgba([10, 20, 30, 255]));
        let image = image::DynamicImage::ImageRgba8(image_buffer);

        let mut raw_png = Vec::new();
        let mut cursor = std::io::Cursor::new(&mut raw_png);
        image
            .write_to(&mut cursor, image::ImageFormat::Png)
            .expect("encode png");

        // Insert a pHYs chunk right after IHDR (8 byte signature + 25 byte IHDR = 33 bytes).
        let ppu = ((dpi as f64) / 0.0254).round() as u32;
        let mut phys_data = Vec::with_capacity(9);
        phys_data.extend_from_slice(&ppu.to_be_bytes());
        phys_data.extend_from_slice(&ppu.to_be_bytes());
        phys_data.push(1); // meters

        let mut with_phys = Vec::with_capacity(raw_png.len() + 21);
        with_phys.extend_from_slice(&raw_png[..33]);
        with_phys.extend_from_slice(&(9u32).to_be_bytes());
        with_phys.extend_from_slice(b"pHYs");
        with_phys.extend_from_slice(&phys_data);
        // CRC placeholder: our parser reads pHYs before image crate decodes; image crate
        // ignores CRC mismatch on ancillary chunks or we compute exact CRC32.
        let crc = crc32_chunk(b"pHYs", &phys_data);
        with_phys.extend_from_slice(&crc.to_be_bytes());
        with_phys.extend_from_slice(&raw_png[33..]);

        base64::engine::general_purpose::STANDARD.encode(with_phys)
    }

    fn crc32_chunk(chunk_type: &[u8; 4], data: &[u8]) -> u32 {
        let mut crc: u32 = 0xffff_ffff;
        for &byte in chunk_type.iter().chain(data.iter()) {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                if (crc & 1) != 0 {
                    crc = (crc >> 1) ^ 0xedb8_8320;
                } else {
                    crc >>= 1;
                }
            }
        }
        !crc
    }

    #[test]
    fn test_image_view_scaled_size_respects_limits() {
        let encoded = encode_test_image(200, 120);
        let image_view = match ImageView::from(&encoded) {
            Ok(view) => view,
            Err(error) => panic!("failed to decode image view: {error}"),
        };

        let (logical_width, logical_height) = image_view.logical_dimensions().unwrap();
        let line_height = Pixels::from(10.0);
        let max_width = Pixels::from(50.0);
        let max_height = Pixels::from(40.0);
        let (height, width) = ImageView::scaled_size(
            logical_width,
            logical_height,
            line_height,
            Some(max_width),
            Some(max_height),
        );

        assert_eq!(f32::from(width), 50.0);
        assert_eq!(f32::from(height), 30.0);
    }

    #[test]
    fn test_image_view_scaled_size_unbounded() {
        let encoded = encode_test_image(200, 120);
        let image_view = match ImageView::from(&encoded) {
            Ok(view) => view,
            Err(error) => panic!("failed to decode image view: {error}"),
        };

        let (logical_width, logical_height) = image_view.logical_dimensions().unwrap();
        let line_height = Pixels::from(10.0);
        let (height, width) =
            ImageView::scaled_size(logical_width, logical_height, line_height, None, None);

        assert_eq!(f32::from(width), 200.0);
        assert_eq!(f32::from(height), 120.0);
    }

    #[test]
    fn test_hidpi_png_uses_jupyter_metadata_dimensions() {
        let encoded = encode_test_image(1280, 960);
        let metadata_json = json!({
            "image/png": {
                "width": 640,
                "height": 480
            },
            "needs_background": "light"
        });
        let metadata = ImageDisplayMetadata::from_jupyter_metadata(
            metadata_json.as_object(),
            "image/png",
        );
        let view = ImageView::from_with_metadata(&encoded, metadata).unwrap();
        assert_eq!(view.logical_dimensions(), Some((640.0, 480.0)));
        assert_eq!(view.metadata.needs_background.as_deref(), Some("light"));
    }

    #[test]
    fn test_hidpi_png_uses_phys_dpi_when_metadata_absent() {
        let encoded = encode_test_image_with_dpi(400, 200, 192);
        let view = ImageView::from(&encoded).unwrap();
        let (w, h) = view.logical_dimensions().unwrap();
        assert!((w - 200.0).abs() < 1.0, "expected ~200 logical px, got {w}");
        assert!((h - 100.0).abs() < 1.0, "expected ~100 logical px, got {h}");
    }

    #[gpui::test]
    async fn test_image_view_async_decode(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });

        let encoded = encode_test_image(64, 48);
        let cx = cx.add_empty_window();
        let view = cx.update(|window, cx| {
            cx.new(|cx| {
                ImageView::from_base64_async(
                    encoded,
                    ImageDisplayMetadata::default(),
                    window,
                    cx,
                )
            })
        });

        cx.run_until_parked();

        view.read_with(cx, |view, _| {
            assert!(view.is_loaded());
            assert_eq!(view.logical_dimensions(), Some((64.0, 48.0)));
        });
    }
}
