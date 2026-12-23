//! # JSON Output for REPL
//!
//! This module provides an interactive JSON viewer for displaying JSON data in the REPL.
//! It supports collapsible/expandable tree views for objects and arrays with pagination
//! so huge JSON payloads remain responsive.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use gpui::{App, ClipboardItem, Context, Entity, Window, div, prelude::*};
use language::Buffer;
use serde_json::Value;
use ui::{Disclosure, LabelSize, prelude::*};

use crate::outputs::OutputContent;

const DEFAULT_JSON_CHILDREN_LIMIT: usize = 100;
const JSON_CHILDREN_PAGE_INCREMENT: usize = 100;
const MAX_JSON_RENDER_DEPTH: usize = 32;
const MAX_JSON_STRING_PREVIEW_CHARS: usize = 512;

pub struct JsonView {
    root: Arc<Value>,
    expanded_paths: HashMap<String, bool>,
    child_limits: HashMap<String, usize>,
}

impl JsonView {
    pub fn from_value(value: Value) -> anyhow::Result<Self> {
        let mut expanded_paths = HashMap::new();
        expanded_paths.insert("root".to_string(), true);

        Ok(Self {
            root: Arc::new(value),
            expanded_paths,
            child_limits: HashMap::new(),
        })
    }

    fn toggle_path(&mut self, path: &str, cx: &mut Context<Self>) {
        let current = self.expanded_paths.get(path).copied().unwrap_or(false);
        self.expanded_paths.insert(path.to_string(), !current);
        cx.notify();
    }

    fn show_more_children(&mut self, path: &str, cx: &mut Context<Self>) {
        let current = self.child_limit(path);
        self.child_limits.insert(
            path.to_string(),
            current.saturating_add(JSON_CHILDREN_PAGE_INCREMENT),
        );
        cx.notify();
    }

    fn child_limit(&self, path: &str) -> usize {
        self.child_limits
            .get(path)
            .copied()
            .unwrap_or(DEFAULT_JSON_CHILDREN_LIMIT)
    }

    fn is_expanded(&self, path: &str) -> bool {
        self.expanded_paths.get(path).copied().unwrap_or(false)
    }

    fn path_hash(path: &str) -> u64 {
        let mut hasher = DefaultHasher::new();
        path.hash(&mut hasher);
        hasher.finish()
    }

    fn render_value(
        &self,
        path: String,
        key: Option<&str>,
        value: &Value,
        depth: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if depth >= MAX_JSON_RENDER_DEPTH {
            return self.render_line(
                path,
                key,
                "… (max depth reached)",
                depth,
                Color::Muted,
                window,
                cx,
            );
        }

        let indent = depth * 12;

        match value {
            Value::Object(map) if map.is_empty() => {
                self.render_line(path, key, "{}", depth, Color::Muted, window, cx)
            }
            Value::Object(map) => {
                let is_expanded = self.is_expanded(&path);
                let preview = if is_expanded {
                    String::new()
                } else {
                    format!("{{ {} fields }}", map.len())
                };
                let limit = self.child_limit(&path);
                let remaining = map.len().saturating_sub(limit);

                v_flex()
                    .child(
                        h_flex()
                            .gap_1()
                            .pl(px(indent as f32))
                            .cursor_pointer()
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener({
                                    let path = path.clone();
                                    move |this, _, _, cx| {
                                        this.toggle_path(&path, cx);
                                    }
                                }),
                            )
                            .child(Disclosure::new(
                                ("json-disclosure", Self::path_hash(&path)),
                                is_expanded,
                            ))
                            .child(
                                h_flex()
                                    .gap_1()
                                    .when_some(key, |this, k| {
                                        this.child(
                                            Label::new(format!("{}: ", k)).color(Color::Accent),
                                        )
                                    })
                                    .when(!is_expanded, |this| {
                                        this.child(Label::new("{").color(Color::Muted))
                                            .child(
                                                Label::new(format!(" {} ", preview))
                                                    .color(Color::Muted),
                                            )
                                            .child(Label::new("}").color(Color::Muted))
                                    }),
                            ),
                    )
                    .when(is_expanded, |this| {
                        let path_for_more = path.clone();
                        this.children(
                            map.iter()
                                .take(limit)
                                .map(|(k, v)| {
                                    let child_path = format!("{}.{}", path, k);
                                    self.render_value(child_path, Some(k), v, depth + 1, window, cx)
                                })
                                .collect::<Vec<_>>(),
                        )
                        .when(remaining > 0, |this| {
                            this.child(
                                div()
                                    .pl(px(((depth + 1) * 16) as f32))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        gpui::MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.show_more_children(&path_for_more, cx);
                                        }),
                                    )
                                    .child(
                                        Label::new(format!(
                                            "Show {} more ({remaining} remaining)…",
                                            remaining.min(JSON_CHILDREN_PAGE_INCREMENT)
                                        ))
                                        .size(LabelSize::XSmall)
                                        .color(Color::Accent),
                                    ),
                            )
                        })
                    })
                    .into_any_element()
            }
            Value::Array(arr) if arr.is_empty() => {
                self.render_line(path, key, "[]", depth, Color::Muted, window, cx)
            }
            Value::Array(arr) => {
                let is_expanded = self.is_expanded(&path);
                let preview = if is_expanded {
                    String::new()
                } else {
                    format!("[ {} items ]", arr.len())
                };
                let limit = self.child_limit(&path);
                let remaining = arr.len().saturating_sub(limit);

                v_flex()
                    .child(
                        h_flex()
                            .gap_1()
                            .pl(px(indent as f32))
                            .cursor_pointer()
                            .on_mouse_down(
                                gpui::MouseButton::Left,
                                cx.listener({
                                    let path = path.clone();
                                    move |this, _, _, cx| {
                                        this.toggle_path(&path, cx);
                                    }
                                }),
                            )
                            .child(Disclosure::new(
                                ("json-disclosure", Self::path_hash(&path)),
                                is_expanded,
                            ))
                            .child(
                                h_flex()
                                    .gap_1()
                                    .when_some(key, |this, k| {
                                        this.child(
                                            Label::new(format!("{}: ", k)).color(Color::Accent),
                                        )
                                    })
                                    .when(!is_expanded, |this| {
                                        this.child(Label::new("[").color(Color::Muted))
                                            .child(
                                                Label::new(format!(" {} ", preview))
                                                    .color(Color::Muted),
                                            )
                                            .child(Label::new("]").color(Color::Muted))
                                    }),
                            ),
                    )
                    .when(is_expanded, |this| {
                        let path_for_more = path.clone();
                        this.children(
                            arr.iter()
                                .enumerate()
                                .take(limit)
                                .map(|(i, v)| {
                                    let child_path = format!("{}[{}]", path, i);
                                    self.render_value(child_path, None, v, depth + 1, window, cx)
                                })
                                .collect::<Vec<_>>(),
                        )
                        .when(remaining > 0, |this| {
                            this.child(
                                div()
                                    .pl(px(((depth + 1) * 16) as f32))
                                    .cursor_pointer()
                                    .on_mouse_down(
                                        gpui::MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            this.show_more_children(&path_for_more, cx);
                                        }),
                                    )
                                    .child(
                                        Label::new(format!(
                                            "Show {} more ({remaining} remaining)…",
                                            remaining.min(JSON_CHILDREN_PAGE_INCREMENT)
                                        ))
                                        .size(LabelSize::XSmall)
                                        .color(Color::Accent),
                                    ),
                            )
                        })
                    })
                    .into_any_element()
            }
            Value::String(s) => {
                let display = if s.chars().count() > MAX_JSON_STRING_PREVIEW_CHARS {
                    let prefix: String = s.chars().take(MAX_JSON_STRING_PREVIEW_CHARS).collect();
                    format!("\"{prefix}…\" ({} chars)", s.chars().count())
                } else {
                    format!("\"{}\"", s)
                };
                self.render_line(path, key, &display, depth, Color::Success, window, cx)
            }
            Value::Number(n) => {
                let display = n.to_string();
                self.render_line(path, key, &display, depth, Color::Modified, window, cx)
            }
            Value::Bool(b) => {
                let display = b.to_string();
                self.render_line(path, key, &display, depth, Color::Info, window, cx)
            }
            Value::Null => self.render_line(path, key, "null", depth, Color::Disabled, window, cx),
        }
    }

    fn render_line(
        &self,
        _path: String,
        key: Option<&str>,
        value: &str,
        depth: usize,
        color: Color,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        let indent = depth * 16;

        h_flex()
            .pl(px(indent as f32))
            .gap_1()
            .when_some(key, |this, k| {
                this.child(Label::new(format!("{}: ", k)).color(Color::Accent))
            })
            .child(Label::new(value.to_string()).color(color))
            .into_any_element()
    }
}

impl Render for JsonView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let root = self.root.clone();
        let root_element = self.render_value("root".to_string(), None, &root, 0, window, cx);
        div().w_full().child(root_element)
    }
}

impl OutputContent for JsonView {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        serde_json::to_string_pretty(self.root.as_ref())
            .ok()
            .map(ClipboardItem::new_string)
    }

    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn has_buffer_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn buffer_content(&mut self, _window: &mut Window, cx: &mut App) -> Option<Entity<Buffer>> {
        let json_text = serde_json::to_string_pretty(self.root.as_ref()).ok()?;
        let buffer = cx.new(|cx| {
            let mut buffer =
                Buffer::local(json_text, cx).with_language(language::PLAIN_TEXT.clone(), cx);
            buffer.set_capability(language::Capability::ReadOnly, cx);
            buffer
        });
        Some(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_json_view_from_value_root_expanded() {
        let view = JsonView::from_value(serde_json::json!({"key": "value"})).unwrap();
        assert!(
            view.is_expanded("root"),
            "root should be expanded by default"
        );
    }

    #[test]
    fn test_json_view_is_expanded_unknown_path() {
        let view = JsonView::from_value(serde_json::json!({"key": "value"})).unwrap();
        assert!(
            !view.is_expanded("root.key"),
            "non-root paths should not be expanded by default"
        );
        assert!(
            !view.is_expanded("nonexistent"),
            "unknown paths should not be expanded"
        );
    }

    #[gpui::test]
    fn test_json_view_toggle_path(cx: &mut gpui::App) {
        let view =
            cx.new(|_cx| JsonView::from_value(serde_json::json!({"nested": {"a": 1}})).unwrap());

        view.update(cx, |view, cx| {
            assert!(!view.is_expanded("root.nested"));
            view.toggle_path("root.nested", cx);
            assert!(view.is_expanded("root.nested"));
            view.toggle_path("root.nested", cx);
            assert!(!view.is_expanded("root.nested"));
        });
    }

    #[gpui::test]
    fn test_json_view_pagination(cx: &mut gpui::App) {
        let big_array = Value::Array((0..250).map(Value::from).collect());
        let view = cx.new(|_cx| JsonView::from_value(big_array).unwrap());

        view.update(cx, |view, cx| {
            assert_eq!(view.child_limit("root"), DEFAULT_JSON_CHILDREN_LIMIT);
            view.show_more_children("root", cx);
            assert_eq!(
                view.child_limit("root"),
                DEFAULT_JSON_CHILDREN_LIMIT + JSON_CHILDREN_PAGE_INCREMENT
            );
        });
    }
}
