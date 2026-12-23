use gpui::{App, AppContext, ClipboardItem, Context, Entity, Window, div, prelude::*};
use language::Buffer;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownStyle};
use ui::{Button, ButtonStyle, Label, LabelSize, h_flex, prelude::*, v_flex};

use crate::outputs::OutputContent;
use crate::outputs::latex::preprocess_markdown_math;

const MAX_INLINE_MARKDOWN_BYTES: usize = 128 * 1024;

pub struct MarkdownView {
    full_source: String,
    markdown: Entity<Markdown>,
    truncated: bool,
    expanded: bool,
}

fn prepare_markdown_for_display(source: &str, expanded: bool) -> (String, bool) {
    let (slice, truncated) = if !expanded && source.len() > MAX_INLINE_MARKDOWN_BYTES {
        let mut end = MAX_INLINE_MARKDOWN_BYTES;
        while end > 0 && !source.is_char_boundary(end) {
            end -= 1;
        }
        (&source[..end], true)
    } else {
        (source, false)
    };
    (preprocess_markdown_math(slice), truncated)
}

impl MarkdownView {
    pub fn from(text: String, cx: &mut Context<Self>) -> Self {
        let (prepared, truncated) = prepare_markdown_for_display(&text, false);
        let markdown = cx.new(|cx| Markdown::new(prepared.into(), None, None, cx));

        Self {
            full_source: text,
            markdown,
            truncated,
            expanded: false,
        }
    }

    fn toggle_expanded(&mut self, cx: &mut Context<Self>) {
        self.expanded = !self.expanded;
        let (prepared, truncated) = prepare_markdown_for_display(&self.full_source, self.expanded);
        self.truncated = truncated;
        self.markdown.update(cx, |markdown, cx| {
            markdown.reset(prepared.into(), cx);
        });
        cx.notify();
    }
}

impl OutputContent for MarkdownView {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        Some(ClipboardItem::new_string(self.full_source.clone()))
    }

    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn has_buffer_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn buffer_content(&mut self, _: &mut Window, cx: &mut App) -> Option<Entity<Buffer>> {
        let source = self.full_source.clone();
        let buffer = cx.new(|cx| {
            let mut buffer =
                Buffer::local(source, cx).with_language(language::PLAIN_TEXT.clone(), cx);
            buffer.set_capability(language::Capability::ReadOnly, cx);
            buffer
        });
        Some(buffer)
    }
}

impl Render for MarkdownView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let style = markdown_style(window, cx);
        let is_truncated = self.truncated;
        let is_expanded = self.expanded;
        let total_kb = self.full_source.len() / 1024;

        v_flex()
            .w_full()
            .gap_1()
            .child(div().w_full().child(MarkdownElement::new(self.markdown.clone(), style)))
            .when(is_truncated || is_expanded, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .child(
                            Label::new(if is_truncated {
                                format!("Markdown output truncated ({total_kb} KB total)")
                            } else {
                                format!("Showing full markdown ({total_kb} KB)")
                            })
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                        )
                        .child(
                            Button::new(
                                "toggle-markdown-truncate",
                                if is_truncated {
                                    "Show All"
                                } else {
                                    "Collapse"
                                },
                            )
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_expanded(cx);
                            })),
                        ),
                )
            })
    }
}

fn markdown_style(window: &Window, cx: &App) -> MarkdownStyle {
    MarkdownStyle::themed(MarkdownFont::Editor, window, cx)
}
