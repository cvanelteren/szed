use settings::{RegisterSetting, Settings};

pub use settings::SvgPreviewBackground;

#[derive(Clone, Copy, Debug, RegisterSetting)]
pub struct SvgPreviewSettings {
    pub open_svg_files_in_preview: bool,
    pub default_background: SvgPreviewBackground,
}

impl Default for SvgPreviewSettings {
    fn default() -> Self {
        Self {
            open_svg_files_in_preview: true,
            default_background: SvgPreviewBackground::Checkerboard,
        }
    }
}

impl Settings for SvgPreviewSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let content = content.svg_preview.clone().unwrap_or_default();
        Self {
            open_svg_files_in_preview: content.open_svg_files_in_preview.unwrap_or(true),
            default_background: content.default_background.unwrap_or_default(),
        }
    }
}
