use std::cell::RefCell;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::PathBuf;
use std::rc::Rc;

use anyhow::Result;
use gpui::{App, ClipboardItem, Context, Entity, SharedString, Task, Window, div, prelude::*};
use html_to_markdown::markdown::{
    CodeHandler, HeadingHandler, ListHandler, ParagraphHandler, StyledTextHandler, TableHandler,
    WebpageChromeRemover,
};
use html_to_markdown::{TagHandler, convert_html_to_markdown};
use language::Buffer;
use ui::{Button, ButtonStyle, Icon, IconName, IconSize, Label, LabelSize, h_flex, prelude::*, v_flex};
use util::ResultExt as _;

use crate::outputs::OutputContent;
use crate::outputs::image::{ImageDisplayMetadata, ImageView};
use crate::outputs::markdown::MarkdownView;
use crate::outputs::svg::SvgView;

const ASYNC_HTML_CONVERT_THRESHOLD_BYTES: usize = 16 * 1024;
const MAX_STATIC_HTML_CONVERT_BYTES: usize = 256 * 1024;
const MAX_SOURCE_PREVIEW_CHARS: usize = 8 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InteractiveHtmlKind {
    Plotly,
    Bokeh,
    Plotato,
    VegaLite,
    Vega,
    InteractiveJs,
}

impl InteractiveHtmlKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Plotly => "Plotly",
            Self::Bokeh => "Bokeh",
            Self::Plotato => "Plotato",
            Self::VegaLite => "Vega-Lite",
            Self::Vega => "Vega",
            Self::InteractiveJs => "Interactive HTML/JS",
        }
    }
}

/// Optional sibling static visual from the same Jupyter MIME bundle (e.g. a
/// `image/svg+xml` or `image/png` fallback paired with Plotly/Bokeh/HTML).
pub enum SiblingVisualPreview {
    Svg(String, ImageDisplayMetadata),
    RasterBase64(String, ImageDisplayMetadata),
}

enum InlineVisual {
    Svg(Entity<SvgView>),
    Image(Entity<ImageView>),
}

enum StaticPreviewState {
    None,
    Loading,
    Ready {
        markdown: Entity<MarkdownView>,
        truncated: bool,
    },
}

/// Renders `text/html` and interactive JS/visualization outputs (Plotly, Bokeh,
/// Plotato `to_embed_html()`, Vega-Lite, HTML tables, inline SVGs/images).
pub struct HtmlView {
    raw_html: String,
    interactive_kind: Option<InteractiveHtmlKind>,
    title: Option<String>,
    inline_visual: Option<InlineVisual>,
    static_preview: StaticPreviewState,
    show_source: bool,
    browser_error: Option<SharedString>,
    _convert_task: Task<()>,
}

/// Detects whether an HTML payload contains interactive JavaScript or known
/// scientific visualization widgets (Plotly, Bokeh, Plotato, Vega-Lite).
pub fn detect_interactive_html_kind(html: &str) -> Option<InteractiveHtmlKind> {
    let lower = html.to_ascii_lowercase();
    if lower.contains("plotato") {
        return Some(InteractiveHtmlKind::Plotato);
    }
    if lower.contains("plotly") {
        return Some(InteractiveHtmlKind::Plotly);
    }
    if lower.contains("bokeh") || lower.contains("bk-root") {
        return Some(InteractiveHtmlKind::Bokeh);
    }
    if lower.contains("vega-lite") || lower.contains("vegalite") || lower.contains("vegaembed") {
        return Some(InteractiveHtmlKind::VegaLite);
    }
    if lower.contains("<script")
        || lower.contains("<canvas")
        || lower.contains("<iframe")
        || lower.contains("javascript:")
    {
        return Some(InteractiveHtmlKind::InteractiveJs);
    }
    None
}

/// Extracts the first inline `<svg ...>...</svg>` element from an HTML snippet.
pub fn extract_inline_svg(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<svg")?;
    let after_tag = lower.get(start + 4..)?;
    if !after_tag.starts_with(|c: char| c.is_whitespace() || c == '>') {
        return None;
    }
    let end_rel = lower[start..].find("</svg>")?;
    let end = start + end_rel + "</svg>".len();
    Some(html[start..end].to_string())
}

/// Extracts the base64 payload from the first `<img src="data:image/...;base64,...">` tag.
pub fn extract_data_uri_image_base64(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let marker = "data:image/";
    let start = lower.find(marker)?;
    let rest_lower = &lower[start..];
    let base64_marker = ";base64,";
    let b64_offset = rest_lower.find(base64_marker)?;
    let payload_start = start + b64_offset + base64_marker.len();
    let rest = &html[payload_start..];
    let end = rest
        .find(|ch: char| ch == '"' || ch == '\'' || ch == ')' || ch == ' ' || ch == '>')
        .unwrap_or(rest.len());
    let payload = rest[..end].trim();
    if payload.is_empty() {
        None
    } else {
        Some(payload.to_string())
    }
}

/// Extracts a human-readable title from `<title>`, `<h1>`, or `<h2>` in HTML.
pub fn extract_html_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    for tag in ["title", "h1", "h2"] {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        if let Some(start) = lower.find(&open)
            && let Some(gt_rel) = lower[start..].find('>')
        {
            let content_start = start + gt_rel + 1;
            if let Some(end_rel) = lower[content_start..].find(&close) {
                let raw = html[content_start..content_start + end_rel].trim();
                let cleaned = strip_html_tags(raw);
                if !cleaned.is_empty() {
                    return Some(cleaned);
                }
            }
        }
    }
    None
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Wraps a `application/vnd.plotly.v1+json` figure specification into a standalone HTML page.
pub fn build_plotly_html(spec: &serde_json::Value) -> String {
    let spec_json = serde_json::to_string(spec).unwrap_or_else(|_| "{}".to_string());
    let safe_json = spec_json.replace("</script>", "<\\/script>");
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8" />
  <title>Plotly Output</title>
  <script src="https://cdn.plot.ly/plotly-2.35.2.min.js"></script>
  <style>html, body, #plot {{ margin: 0; padding: 0; width: 100%; height: 100vh; }}</style>
</head>
<body>
  <div id="plot"></div>
  <script>
    const spec = {safe_json};
    Plotly.newPlot('plot', spec.data || [], spec.layout || {{}}, spec.config || {{ responsive: true }});
  </script>
</body>
</html>"#
    )
}

/// Wraps a Vega or Vega-Lite JSON specification into a standalone HTML page.
pub fn build_vega_html(spec: &serde_json::Value, is_vega_lite: bool) -> String {
    let spec_json = serde_json::to_string(spec).unwrap_or_else(|_| "{}".to_string());
    let safe_json = spec_json.replace("</script>", "<\\/script>");
    let title = if is_vega_lite {
        "Vega-Lite Output"
    } else {
        "Vega Output"
    };
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8" />
  <title>{title}</title>
  <script src="https://cdn.jsdelivr.net/npm/vega@5"></script>
  <script src="https://cdn.jsdelivr.net/npm/vega-lite@5"></script>
  <script src="https://cdn.jsdelivr.net/npm/vega-embed@6"></script>
  <style>body {{ margin: 16px; font-family: system-ui, sans-serif; }}</style>
</head>
<body>
  <div id="vis"></div>
  <script>
    vegaEmbed('#vis', {safe_json}, {{ actions: true }});
  </script>
</body>
</html>"#
    )
}

/// Wraps an `application/javascript` cell output in a standalone HTML page.
pub fn build_javascript_html(js_code: &str) -> String {
    let safe_js = js_code.replace("</script>", "<\\/script>");
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8" />
  <title>JavaScript Output</title>
</head>
<body>
  <div id="output"></div>
  <script>{safe_js}</script>
</body>
</html>"#
    )
}

fn ensure_complete_html_document(html: &str) -> String {
    let trimmed = html.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("<!doctype") || lower.starts_with("<html") {
        trimmed.to_string()
    } else {
        format!(
            r#"<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <style>body {{ margin: 16px; font-family: system-ui, -apple-system, sans-serif; }}</style>
</head>
<body>
{trimmed}
</body>
</html>"#
        )
    }
}

pub fn write_temp_html_preview(html: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir().join("szed-notebook-html");
    std::fs::create_dir_all(&dir)?;

    let mut hasher = DefaultHasher::new();
    html.hash(&mut hasher);
    let file_name = format!("output-{:016x}.html", hasher.finish());
    let path = dir.join(file_name);

    let document = ensure_complete_html_document(html);
    std::fs::write(&path, document)?;
    Ok(path)
}

fn format_byte_size(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

impl HtmlView {
    pub fn new(
        html: String,
        explicit_kind: Option<InteractiveHtmlKind>,
        sibling_preview: Option<SiblingVisualPreview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let interactive_kind = explicit_kind.or_else(|| detect_interactive_html_kind(&html));
        let title = extract_html_title(&html);

        // Prefer a crisp sibling visual from the MIME bundle, then any inline
        // `<svg>` or base64 `<img src="data:image/...">` inside the HTML itself.
        let inline_visual = if let Some(preview) = sibling_preview {
            match preview {
                SiblingVisualPreview::Svg(svg, metadata) => {
                    Some(InlineVisual::Svg(cx.new(|cx| SvgView::new(svg, metadata, window, cx))))
                }
                SiblingVisualPreview::RasterBase64(b64, metadata) => {
                    Some(InlineVisual::Image(cx.new(|cx| {
                        ImageView::from_base64_async(b64, metadata, window, cx)
                    })))
                }
            }
        } else if let Some(inline_svg) = extract_inline_svg(&html) {
            Some(InlineVisual::Svg(cx.new(|cx| {
                SvgView::new(inline_svg, ImageDisplayMetadata::default(), window, cx)
            })))
        } else if let Some(b64) = extract_data_uri_image_base64(&html) {
            Some(InlineVisual::Image(cx.new(|cx| {
                ImageView::from_base64_async(b64, ImageDisplayMetadata::default(), window, cx)
            })))
        } else {
            None
        };

        let should_convert_markdown = !html.trim().is_empty();
        let (static_preview, convert_task) = if !should_convert_markdown {
            (StaticPreviewState::None, Task::ready(()))
        } else if html.len() <= ASYNC_HTML_CONVERT_THRESHOLD_BYTES {
            let state = match html_to_markdown(&html) {
                Ok(md) if !md.trim().is_empty() => StaticPreviewState::Ready {
                    markdown: cx.new(|cx| MarkdownView::from(md, cx)),
                    truncated: false,
                },
                _ => StaticPreviewState::None,
            };
            (state, Task::ready(()))
        } else {
            let truncated = html.len() > MAX_STATIC_HTML_CONVERT_BYTES;
            let html_slice = if truncated {
                let mut end = MAX_STATIC_HTML_CONVERT_BYTES;
                while end > 0 && !html.is_char_boundary(end) {
                    end -= 1;
                }
                html[..end].to_string()
            } else {
                html.clone()
            };

            let bg_task = cx.background_spawn(async move { html_to_markdown(&html_slice).ok() });
            let task = cx.spawn_in(window, async move |this, cx| {
                let markdown_text = bg_task.await;
                this.update(cx, |view, cx| {
                    view.static_preview = match markdown_text {
                        Some(md) if !md.trim().is_empty() => StaticPreviewState::Ready {
                            markdown: cx.new(|cx| MarkdownView::from(md, cx)),
                            truncated,
                        },
                        _ => StaticPreviewState::None,
                    };
                    cx.notify();
                })
                .ok();
            });
            (StaticPreviewState::Loading, task)
        };

        Self {
            raw_html: html,
            interactive_kind,
            title,
            inline_visual,
            static_preview,
            show_source: false,
            browser_error: None,
            _convert_task: convert_task,
        }
    }

    pub fn from_plotly(
        spec: &serde_json::Value,
        sibling_preview: Option<SiblingVisualPreview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let title = spec
            .get("layout")
            .and_then(|layout| layout.get("title"))
            .and_then(|title| {
                title
                    .as_str()
                    .or_else(|| title.get("text").and_then(|t| t.as_str()))
            })
            .map(ToString::to_string);
        let html = build_plotly_html(spec);
        let mut view = Self::new(
            html,
            Some(InteractiveHtmlKind::Plotly),
            sibling_preview,
            window,
            cx,
        );
        if title.is_some() {
            view.title = title;
        }
        view
    }

    pub fn from_vega(
        spec: &serde_json::Value,
        is_vega_lite: bool,
        sibling_preview: Option<SiblingVisualPreview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let title = spec
            .get("title")
            .and_then(|title| {
                title
                    .as_str()
                    .or_else(|| title.get("text").and_then(|t| t.as_str()))
            })
            .map(ToString::to_string);
        let html = build_vega_html(spec, is_vega_lite);
        let kind = if is_vega_lite {
            InteractiveHtmlKind::VegaLite
        } else {
            InteractiveHtmlKind::Vega
        };
        let mut view = Self::new(html, Some(kind), sibling_preview, window, cx);
        if title.is_some() {
            view.title = title;
        }
        view
    }

    pub fn from_javascript(js_code: String, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let html = build_javascript_html(&js_code);
        Self::new(html, Some(InteractiveHtmlKind::InteractiveJs), None, window, cx)
    }

    #[cfg(test)]
    pub fn interactive_kind(&self) -> Option<InteractiveHtmlKind> {
        self.interactive_kind
    }

    #[cfg(test)]
    pub fn has_inline_visual(&self) -> bool {
        self.inline_visual.is_some()
    }

    fn open_in_browser(&mut self, cx: &mut Context<Self>) {
        let html = self.raw_html.clone();
        let write_task = cx.background_spawn(async move { write_temp_html_preview(&html) });
        cx.spawn(async move |this, cx| {
            let result = write_task.await;
            this.update(cx, |view, cx| match result {
                Ok(path) => {
                    view.browser_error = None;
                    let url = format!("file://{}", path.to_string_lossy());
                    cx.open_url(&url);
                    cx.notify();
                }
                Err(error) => {
                    log::error!("Failed to write temporary HTML preview: {error:?}");
                    view.browser_error =
                        Some(format!("Failed to open HTML in browser: {error}").into());
                    cx.notify();
                }
            })
            .log_err();
        })
        .detach();
    }
}

impl Render for HtmlView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show_toolbar = self.interactive_kind.is_some()
            || self.show_source
            || matches!(
                self.static_preview,
                StaticPreviewState::Ready {
                    truncated: true,
                    ..
                }
            );

        let header = if show_toolbar {
            let kind_label = self
                .interactive_kind
                .map(InteractiveHtmlKind::label)
                .unwrap_or("HTML");
            let size_label = format_byte_size(self.raw_html.len());
            let title_text = match &self.title {
                Some(title) => format!("{kind_label}: {title} ({size_label})"),
                None => format!("{kind_label} ({size_label})"),
            };

            Some(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .pb_1()
                    .border_b_1()
                    .border_color(cx.theme().colors().border_variant)
                    .child(
                        h_flex()
                            .gap_1p5()
                            .items_center()
                            .child(
                                Icon::new(IconName::ToolWeb)
                                    .size(IconSize::XSmall)
                                    .color(Color::Accent),
                            )
                            .child(
                                Label::new(title_text)
                                    .size(LabelSize::XSmall)
                                    .color(Color::Muted),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(
                                Button::new("open-html-browser", "Open Interactive View")
                                    .style(ButtonStyle::Subtle)
                                    .label_size(LabelSize::XSmall)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_in_browser(cx);
                                    })),
                            )
                            .child(
                                Button::new(
                                    "toggle-html-source",
                                    if self.show_source {
                                        "Preview"
                                    } else {
                                        "HTML Source"
                                    },
                                )
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::XSmall)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_source = !this.show_source;
                                    cx.notify();
                                })),
                            ),
                    ),
            )
        } else {
            None
        };

        let body = if self.show_source {
            let preview_text = if self.raw_html.len() > MAX_SOURCE_PREVIEW_CHARS {
                let mut end = MAX_SOURCE_PREVIEW_CHARS;
                while end > 0 && !self.raw_html.is_char_boundary(end) {
                    end -= 1;
                }
                format!(
                    "{}\n\n... [truncated {} remaining bytes]",
                    &self.raw_html[..end],
                    self.raw_html.len() - end
                )
            } else {
                self.raw_html.clone()
            };

            div()
                .w_full()
                .p_2()
                .rounded_sm()
                .bg(cx.theme().colors().editor_background)
                .font_buffer(cx)
                .text_xs()
                .text_color(cx.theme().colors().text_muted)
                .child(preview_text)
                .into_any_element()
        } else {
            let mut body_col = v_flex().w_full().gap_2();

            if let Some(visual) = &self.inline_visual {
                body_col = body_col.child(match visual {
                    InlineVisual::Svg(svg_view) => svg_view.clone().into_any_element(),
                    InlineVisual::Image(image_view) => image_view.clone().into_any_element(),
                });
            }

            match &self.static_preview {
                StaticPreviewState::Loading => {
                    body_col = body_col.child(
                        Label::new("Rendering HTML...")
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                    );
                }
                StaticPreviewState::Ready {
                    markdown,
                    truncated,
                } => {
                    body_col = body_col.child(markdown.clone());
                    if *truncated {
                        body_col = body_col.child(
                            Label::new(
                                "Large HTML preview truncated inline — open interactive view or buffer for full content.",
                            )
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                        );
                    }
                }
                StaticPreviewState::None => {
                    if self.inline_visual.is_none() && self.interactive_kind.is_some() {
                        body_col = body_col.child(
                            Label::new(
                                "Interactive JavaScript output ready. Click \"Open Interactive View\" to explore with full interactivity.",
                            )
                            .size(LabelSize::Small)
                            .color(Color::Muted),
                        );
                    }
                }
            }

            body_col.into_any_element()
        };

        let mut container = v_flex().w_full().gap_2();
        if show_toolbar {
            container = container
                .p_2()
                .rounded_md()
                .border_1()
                .border_color(cx.theme().colors().border_variant)
                .bg(cx.theme().colors().surface_background);
        }

        container
            .children(header)
            .when_some(self.browser_error.clone(), |this, error| {
                this.child(Label::new(error).size(LabelSize::XSmall).color(Color::Error))
            })
            .child(body)
    }
}

impl OutputContent for HtmlView {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        Some(ClipboardItem::new_string(self.raw_html.clone()))
    }

    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn has_buffer_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn buffer_content(&mut self, _window: &mut Window, cx: &mut App) -> Option<Entity<Buffer>> {
        let source = self.raw_html.clone();
        let buffer = cx.new(|cx| {
            let mut buffer =
                Buffer::local(source, cx).with_language(language::PLAIN_TEXT.clone(), cx);
            buffer.set_capability(language::Capability::ReadOnly, cx);
            buffer
        });
        Some(buffer)
    }
}

/// Convert HTML to Markdown for rendering in the REPL.
pub fn html_to_markdown(html: &str) -> Result<String> {
    let mut handlers: Vec<TagHandler> = vec![
        // WebpageChromeRemover must come first to skip style, script, head, nav tags
        Rc::new(RefCell::new(WebpageChromeRemover)),
        Rc::new(RefCell::new(ParagraphHandler)),
        Rc::new(RefCell::new(HeadingHandler)),
        Rc::new(RefCell::new(ListHandler)),
        Rc::new(RefCell::new(TableHandler::new())),
        Rc::new(RefCell::new(StyledTextHandler)),
        Rc::new(RefCell::new(CodeHandler)),
    ];

    let markdown = convert_html_to_markdown(html.as_bytes(), &mut handlers)?;
    Ok(clean_markdown_tables(&markdown))
}

/// Clean up markdown table formatting and ensure tables have separator rows.
fn clean_markdown_tables(markdown: &str) -> String {
    let lines: Vec<&str> = markdown.lines().collect();
    let mut result: Vec<String> = Vec::new();
    let mut in_table = false;
    let mut has_separator = false;

    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();

        if trimmed.starts_with('|') {
            let normalized = normalize_table_row(trimmed);

            if !in_table {
                // Starting a new table
                in_table = true;
                has_separator = false;
            }

            // Check if this line is a separator row
            if trimmed.contains("---") {
                has_separator = true;
            }

            result.push(normalized.clone());

            // If this is the first row and no separator exists yet,
            // check if next row is a table row (not separator) and add one
            if !has_separator {
                let next_is_table_row = i + 1 < lines.len()
                    && lines[i + 1].trim().starts_with('|')
                    && !lines[i + 1].contains("---");

                if next_is_table_row {
                    // Insert separator after first row
                    let col_count = normalized.matches('|').count().saturating_sub(1);
                    if col_count > 0 {
                        let separator = (0..col_count)
                            .map(|_| "---")
                            .collect::<Vec<_>>()
                            .join(" | ");
                        result.push(format!("| {} |", separator));
                        has_separator = true;
                    }
                }
            }
        } else {
            // Not a table row
            if !trimmed.is_empty() {
                result.push(trimmed.to_string());
            }
            in_table = false;
            has_separator = false;
        }
    }

    result.join("\n")
}

/// Normalize a table row by trimming cells and ensuring consistent spacing.
fn normalize_table_row(row: &str) -> String {
    let parts: Vec<&str> = row.split('|').collect();
    let normalized: Vec<String> = parts.iter().map(|cell| cell.trim().to_string()).collect();
    normalized.join(" | ").trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_html_table_to_markdown() {
        let html = r#"<table>
            <thead><tr><th>A</th><th>B</th></tr></thead>
            <tbody><tr><td>1</td><td>x</td></tr></tbody>
        </table>"#;

        let md = html_to_markdown(html).unwrap();
        assert!(md.contains("|"));
        assert!(md.contains("---"));
    }

    #[test]
    fn test_html_with_headings() {
        let html = "<h1>Title</h1><p>Content</p>";
        let md = html_to_markdown(html).unwrap();
        assert!(md.contains("# Title"));
    }

    #[test]
    fn test_pandas_dataframe_html() {
        let html = r#"<table border="1" class="dataframe">
            <thead><tr><th></th><th>A</th><th>B</th></tr></thead>
            <tbody>
                <tr><th>0</th><td>1</td><td>x</td></tr>
                <tr><th>1</th><td>2</td><td>y</td></tr>
            </tbody>
        </table>"#;

        let md = html_to_markdown(html).unwrap();
        assert!(md.contains("|"));
        for line in md.lines() {
            if line.contains("|") {
                assert!(
                    line.starts_with("|"),
                    "Table line should start with |: {:?}",
                    line
                );
            }
        }
    }

    #[test]
    fn test_table_format_normalized() {
        let html = r#"<table>
  <thead>
    <tr><th>Name</th><th>Age</th></tr>
  </thead>
  <tbody>
    <tr><td>Alice</td><td>25</td></tr>
  </tbody>
</table>"#;

        let md = html_to_markdown(html).unwrap();

        assert!(md.contains("| Name | Age |"));
        assert!(md.contains("| --- | --- |"));
        assert!(md.contains("| Alice | 25 |"));
    }

    #[test]
    fn test_style_tags_are_filtered() {
        let html = r#"<style>
            .dataframe { border: 1px solid; }
        </style>
        <table>
            <thead><tr><th>A</th></tr></thead>
            <tbody><tr><td>1</td></tr></tbody>
        </table>"#;

        let md = html_to_markdown(html).unwrap();

        assert!(!md.contains("dataframe"));
        assert!(!md.contains("border"));
        assert!(md.contains("| A |"));
    }

    #[test]
    fn test_table_without_thead() {
        let html = r#"<table>
            <tr><th>Feature</th><th>Supported</th></tr>
            <tr><td>Tables</td><td>✓</td></tr>
            <tr><td>Lists</td><td>✓</td></tr>
        </table>"#;

        let md = html_to_markdown(html).unwrap();

        assert!(
            md.contains("| --- | --- |"),
            "Missing separator row: {}",
            md
        );
        assert!(md.contains("| Feature | Supported |"));
        assert!(md.contains("| Tables | ✓ |"));
    }

    #[test]
    fn test_detect_interactive_frameworks() {
        assert_eq!(
            detect_interactive_html_kind(r#"<div id="p"></div><script>Plotly.newPlot('p',[])</script>"#),
            Some(InteractiveHtmlKind::Plotly)
        );
        assert_eq!(
            detect_interactive_html_kind(r#"<div class="bk-root"></div><script>Bokeh.embed</script>"#),
            Some(InteractiveHtmlKind::Bokeh)
        );
        assert_eq!(
            detect_interactive_html_kind(r#"<div data-plotato="true"><svg></svg><script></script></div>"#),
            Some(InteractiveHtmlKind::Plotato)
        );
        assert_eq!(
            detect_interactive_html_kind(r#"<canvas id="c"></canvas>"#),
            Some(InteractiveHtmlKind::InteractiveJs)
        );
        assert_eq!(
            detect_interactive_html_kind(r#"<table><tr><td>Static</td></tr></table>"#),
            None
        );
    }

    #[test]
    fn test_extract_inline_svg_and_data_uri_image() {
        let svg_html = r#"<div class="plotato-embed"><svg width="10" height="10"><rect width="10" height="10"/></svg><script>init()</script></div>"#;
        let svg = extract_inline_svg(svg_html).expect("should extract inline svg");
        assert!(svg.starts_with("<svg"));
        assert!(svg.ends_with("</svg>"));

        let img_html = r#"<div><img src="data:image/png;base64,iVBORw0KGgo=" /></div>"#;
        let b64 = extract_data_uri_image_base64(img_html).expect("should extract base64");
        assert_eq!(b64, "iVBORw0KGgo=");
    }
}
