//! # Table Output for REPL
//!
//! This module provides functionality to render tabular data in Zed's REPL output.
//!
//! It supports the [Frictionless Data Table Schema](https://specs.frictionlessdata.io/table-schema/)
//! for data interchange, implemented by Pandas in Python and Polars for Deno.
use gpui::{AnyElement, ClipboardItem, TextRun};
use jupyter_protocol::media::datatable::{FieldType, TableSchema, TabularDataResource};
use serde_json::Value;
use settings::Settings;
use theme_settings::ThemeSettings;
use ui::{
    Button, ButtonStyle, IntoElement, Label, LabelSize, Styled, div, h_flex, prelude::*, v_flex,
};
use util::markdown::MarkdownEscaped;

use crate::outputs::OutputContent;

const MAX_MEASURED_ROWS: usize = 200;
const MAX_CELL_DISPLAY_CHARS: usize = 120;
const DEFAULT_VISIBLE_ROWS: usize = 100;
const ROW_PAGE_INCREMENT: usize = 100;
const MAX_COLUMN_WIDTH_PX: f32 = 420.0;

/// TableView renders tabular data inline in a buffer or notebook cell with
/// bounded column measurement and incremental row pagination for large tables.
pub struct TableView {
    pub table: TabularDataResource,
    pub widths: Vec<Pixels>,
    visible_rows: usize,
}

fn cell_content(row: &Value, field: &str) -> String {
    match row.get(field) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        Some(Value::Array(arr)) => format!("{:?}", arr),
        Some(Value::Object(obj)) => format!("{:?}", obj),
        Some(Value::Null) | None => String::new(),
    }
}

fn display_cell_content(row: &Value, field: &str) -> String {
    let raw = cell_content(row, field);
    if raw.chars().count() <= MAX_CELL_DISPLAY_CHARS {
        raw
    } else {
        let truncated: String = raw.chars().take(MAX_CELL_DISPLAY_CHARS).collect();
        format!("{truncated}…")
    }
}

const TABLE_Y_PADDING_MULTIPLE: f32 = 0.5;

impl TableView {
    pub fn new(table: &TabularDataResource, window: &mut Window, cx: &mut App) -> Self {
        let mut widths = Vec::with_capacity(table.schema.fields.len());

        let text_system = window.text_system();
        let text_style = window.text_style();
        let text_font = ThemeSettings::get_global(cx).buffer_font.clone();
        let font_size = ThemeSettings::get_global(cx).buffer_font_size(cx);
        let mut runs = [TextRun {
            len: 0,
            font: text_font,
            color: text_style.color,
            ..Default::default()
        }];

        let max_col_width = px(MAX_COLUMN_WIDTH_PX);

        for field in table.schema.fields.iter() {
            runs[0].len = field.name.len();
            let mut width = text_system
                .layout_line(&field.name, font_size, &runs, None)
                .width
                .min(max_col_width);

            let Some(data) = table.data.as_ref() else {
                widths.push(width);
                continue;
            };

            // Measure at most MAX_MEASURED_ROWS rows so 100k-row DataFrames never block the UI.
            for row in data.iter().take(MAX_MEASURED_ROWS) {
                let content = display_cell_content(row, &field.name);
                runs[0].len = content.len();
                let cell_width = window
                    .text_system()
                    .layout_line(&content, font_size, &runs, None)
                    .width
                    .min(max_col_width);

                width = width.max(cell_width);
            }

            widths.push(width)
        }

        Self {
            table: table.clone(),
            widths,
            visible_rows: DEFAULT_VISIBLE_ROWS,
        }
    }

    #[cfg(test)]
    pub fn visible_row_limit(&self) -> usize {
        self.visible_rows
    }

    pub fn total_rows(&self) -> usize {
        self.table.data.as_ref().map_or(0, Vec::len)
    }

    pub fn show_more_rows(&mut self, cx: &mut Context<Self>) {
        self.visible_rows = self
            .visible_rows
            .saturating_add(ROW_PAGE_INCREMENT)
            .min(self.total_rows());
        cx.notify();
    }

    pub fn show_all_rows(&mut self, cx: &mut Context<Self>) {
        self.visible_rows = self.total_rows();
        cx.notify();
    }

    fn create_clipboard_content(table: &TabularDataResource) -> String {
        let data = match table.data.as_ref() {
            Some(data) => data,
            None => return String::new(),
        };
        let schema = &table.schema;

        let mut markdown = format!(
            "| {} |\n",
            table
                .schema
                .fields
                .iter()
                .map(|field| field.name.clone())
                .collect::<Vec<_>>()
                .join(" | ")
        );

        markdown.push_str("|---");
        for _ in 1..table.schema.fields.len() {
            markdown.push_str("|---");
        }
        markdown.push_str("|\n");

        let body = data.iter().map(|record: &Value| {
            let row_content = schema
                .fields
                .iter()
                .map(|field| MarkdownEscaped(&cell_content(record, &field.name)).to_string())
                .collect::<Vec<_>>();

            row_content.join(" | ")
        });

        for row in body {
            markdown.push_str(&format!("| {} |\n", row));
        }

        markdown
    }

    pub fn render_row(
        &self,
        schema: &TableSchema,
        is_header: bool,
        row: &Value,
        window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let theme = cx.theme();

        let line_height = window.line_height();

        let row_cells = schema
            .fields
            .iter()
            .zip(self.widths.iter())
            .map(|(field, width)| {
                let container = match field.field_type {
                    FieldType::String => div(),

                    FieldType::Number
                    | FieldType::Integer
                    | FieldType::Date
                    | FieldType::Time
                    | FieldType::Datetime
                    | FieldType::Year
                    | FieldType::Duration
                    | FieldType::Yearmonth => v_flex().items_end(),

                    _ => div(),
                };

                let value = display_cell_content(row, &field.name);

                let mut cell = container
                    .min_w(*width + px(22.))
                    .w(*width + px(22.))
                    .overflow_x_hidden()
                    .child(value)
                    .px_2()
                    .py((TABLE_Y_PADDING_MULTIPLE / 2.0) * line_height)
                    .border_color(theme.colors().border);

                if is_header {
                    cell = cell.border_1().bg(theme.colors().border_focused)
                } else {
                    cell = cell.border_1()
                }
                cell
            })
            .collect::<Vec<_>>();

        let mut total_width = px(0.);
        for width in self.widths.iter() {
            // Width fudge factor: border + 2 (heading), padding
            total_width += *width + px(22.);
        }

        h_flex()
            .w(total_width)
            .children(row_cells)
            .into_any_element()
    }
}

impl Render for TableView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let data = match &self.table.data {
            Some(data) => data,
            None => return div().into_any_element(),
        };

        let total_rows = data.len();
        let shown_rows = self.visible_rows.min(total_rows);
        let remaining_rows = total_rows.saturating_sub(shown_rows);
        let col_count = self.table.schema.fields.len();

        let mut headings = serde_json::Map::new();
        for field in &self.table.schema.fields {
            headings.insert(field.name.clone(), Value::String(field.name.clone()));
        }
        let header = self.render_row(
            &self.table.schema,
            true,
            &Value::Object(headings),
            window,
            cx,
        );

        let body = data
            .iter()
            .take(shown_rows)
            .map(|row| self.render_row(&self.table.schema, false, row, window, cx));

        v_flex()
            .w_full()
            .gap_1()
            .child(
                v_flex()
                    .id("table")
                    .overflow_x_scroll()
                    .w_full()
                    .child(header)
                    .children(body),
            )
            .when(remaining_rows > 0, |this| {
                this.child(
                    h_flex()
                        .gap_2()
                        .items_center()
                        .pt_1()
                        .child(
                            Label::new(format!(
                                "Showing {shown_rows} of {total_rows} rows · {col_count} columns"
                            ))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                        )
                        .child(
                            Button::new(
                                "table-show-more",
                                format!("Show {} more", remaining_rows.min(ROW_PAGE_INCREMENT)),
                            )
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_more_rows(cx);
                            })),
                        )
                        .child(
                            Button::new("table-show-all", format!("Show all ({total_rows})"))
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::XSmall)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_all_rows(cx);
                                })),
                        ),
                )
            })
            .into_any_element()
    }
}

impl OutputContent for TableView {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        Some(ClipboardItem::new_string(Self::create_clipboard_content(
            &self.table,
        )))
    }

    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use jupyter_protocol::media::datatable::TableSchemaField;
    use serde_json::json;
    use settings::SettingsStore;

    #[gpui::test]
    async fn test_large_table_paginates_rows(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
        });

        let rows: Vec<Value> = (0..350)
            .map(|i| json!({ "id": i, "label": format!("row-{i}") }))
            .collect();
        let resource = TabularDataResource {
            schema: TableSchema {
                fields: vec![
                    TableSchemaField {
                        name: "id".to_string(),
                        field_type: FieldType::Integer,
                        ..Default::default()
                    },
                    TableSchemaField {
                        name: "label".to_string(),
                        field_type: FieldType::String,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            data: Some(rows),
            ..Default::default()
        };

        let cx = cx.add_empty_window();
        let table = cx.update(|window, cx| cx.new(|cx| TableView::new(&resource, window, cx)));

        table.read_with(cx, |table, _| {
            assert_eq!(table.total_rows(), 350);
            assert_eq!(table.visible_row_limit(), DEFAULT_VISIBLE_ROWS);
        });

        table.update(cx, |table, cx| table.show_more_rows(cx));
        table.read_with(cx, |table, _| {
            assert_eq!(
                table.visible_row_limit(),
                DEFAULT_VISIBLE_ROWS + ROW_PAGE_INCREMENT
            );
        });

        table.update(cx, |table, cx| table.show_all_rows(cx));
        table.read_with(cx, |table, _| {
            assert_eq!(table.visible_row_limit(), 350);
        });
    }
}
