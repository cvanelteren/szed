use gpui::{App, actions};
use workspace::Workspace;

pub mod svg_preview_settings;
pub mod svg_preview_view;

pub use crate::svg_preview_settings::{SvgPreviewBackground, SvgPreviewSettings};
pub use crate::svg_preview_view::{SvgPreviewMode, SvgPreviewToolbarControls, SvgPreviewView};
pub use zed_actions::preview::svg::{OpenPreview, OpenPreviewToTheSide};

actions!(
    svg,
    [
        /// Opens a following SVG preview that syncs with the editor.
        OpenFollowingPreview,
        /// Zooms in on the rendered SVG.
        ZoomIn,
        /// Zooms out of the rendered SVG.
        ZoomOut,
        /// Resets zoom to 100% and centers the SVG.
        ResetZoom,
        /// Fits the rendered SVG to the current pane viewport.
        FitToView,
        /// Zooms the rendered SVG to 100% actual size.
        ZoomToActualSize,
        /// Cycles the SVG preview background between checkerboard, light, and dark.
        CycleBackground,
        /// Switches from the SVG preview to the raw XML source editor.
        ShowSource,
        /// Opens the raw XML source editor in an adjacent split pane.
        OpenSourceToTheSide
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        crate::svg_preview_view::SvgPreviewView::register(workspace, window, cx);
    })
    .detach();
}
