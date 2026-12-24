use crate::editing::TextEdit;
use crate::model::{OrgDocument, OrgTable, TableRow};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableCellLocation {
    pub line: usize,
    pub column_byte: usize,
    pub cell_index: usize,
}

pub fn format_table(table: &OrgTable) -> String {
    let column_count = table
        .rows
        .iter()
        .filter_map(|row| match row {
            TableRow::Cells(cells) => Some(cells.len()),
            TableRow::Hline => None,
        })
        .max()
        .unwrap_or(0);

    if column_count == 0 {
        return String::new();
    }

    let mut column_widths = vec![1usize; column_count];
    let mut column_numeric = vec![true; column_count];
    let mut column_has_data = vec![false; column_count];
    let first_hline_index = table
        .rows
        .iter()
        .position(|row| matches!(row, TableRow::Hline));

    for (row_idx, row) in table.rows.iter().enumerate() {
        let is_header_row = first_hline_index.is_some_and(|hline_idx| row_idx < hline_idx);
        if let TableRow::Cells(cells) = row {
            for (index, cell) in cells.iter().enumerate() {
                let trimmed = cell.trim();
                let width = trimmed.chars().count();
                if width > column_widths[index] {
                    column_widths[index] = width;
                }
                if !is_header_row && !trimmed.is_empty() {
                    column_has_data[index] = true;
                    if !is_numeric_cell(trimmed) {
                        column_numeric[index] = false;
                    }
                }
            }
        }
    }
    for index in 0..column_count {
        if !column_has_data[index] {
            column_numeric[index] = false;
        }
    }

    let mut lines = Vec::with_capacity(table.rows.len());
    for (row_idx, row) in table.rows.iter().enumerate() {
        let is_header_row = first_hline_index.is_some_and(|hline_idx| row_idx < hline_idx);
        match row {
            TableRow::Hline => {
                let mut line = String::from(&table.indent);
                line.push('|');
                for (index, width) in column_widths.iter().enumerate() {
                    if index > 0 {
                        line.push('+');
                    }
                    for _ in 0..(width + 2) {
                        line.push('-');
                    }
                }
                line.push('|');
                lines.push(line);
            }
            TableRow::Cells(cells) => {
                let mut line = String::from(&table.indent);
                line.push('|');
                for index in 0..column_count {
                    let text = cells.get(index).map(|s| s.trim()).unwrap_or("");
                    let char_len = text.chars().count();
                    let pad = column_widths[index].saturating_sub(char_len);
                    line.push(' ');
                    if !is_header_row && column_numeric[index] && !text.is_empty() {
                        for _ in 0..pad {
                            line.push(' ');
                        }
                        line.push_str(text);
                    } else {
                        line.push_str(text);
                        for _ in 0..pad {
                            line.push(' ');
                        }
                    }
                    line.push_str(" |");
                }
                lines.push(line);
            }
        }
    }

    lines.join("\n")
}

fn is_numeric_cell(text: &str) -> bool {
    let cleaned = text.trim_end_matches('%').replace([',', '_'], "");
    cleaned.parse::<f64>().is_ok()
}

pub fn format_table_at_line(document: &OrgDocument, line: usize) -> Option<TextEdit> {
    let table = document.table_at_line(line)?;
    let formatted = format_table(table);
    Some(TextEdit {
        byte_range: table.byte_range.clone(),
        replacement: formatted,
        cursor_byte: None,
    })
}

pub fn next_table_cell(
    document: &OrgDocument,
    line: usize,
    column_byte: usize,
) -> Option<(Option<TextEdit>, TableCellLocation)> {
    let table = document.table_at_line(line)?;
    let formatted = format_table(table);
    let formatted_lines: Vec<&str> = formatted.lines().collect();
    let row_index = line.checked_sub(table.start_line)?;
    let current_line = *formatted_lines.get(row_index)?;

    let pipes = pipe_positions(current_line);
    let current_cell = cell_index_for_column(&pipes, column_byte);
    let num_cells = pipes.len().saturating_sub(1);

    let edit = if document
        .raw_text
        .get(table.byte_range.clone())
        .is_some_and(|original| original != formatted)
    {
        Some(TextEdit {
            byte_range: table.byte_range.clone(),
            replacement: formatted.clone(),
            cursor_byte: None,
        })
    } else {
        None
    };

    if current_cell + 1 < num_cells {
        let next_col = pipes[current_cell + 1] + 2;
        return Some((
            edit,
            TableCellLocation {
                line,
                column_byte: next_col.min(current_line.len()),
                cell_index: current_cell + 1,
            },
        ));
    }

    for candidate_row in (row_index + 1)..formatted_lines.len() {
        if !matches!(table.rows.get(candidate_row), Some(TableRow::Hline)) {
            let candidate_pipes = pipe_positions(formatted_lines[candidate_row]);
            let col = candidate_pipes.first().map(|pos| pos + 2).unwrap_or(0);
            return Some((
                edit,
                TableCellLocation {
                    line: table.start_line + candidate_row,
                    column_byte: col,
                    cell_index: 0,
                },
            ));
        }
    }

    // At the last cell of the last row: append a new blank row and place cursor in its first cell.
    let col_count = table
        .rows
        .iter()
        .filter_map(|row| match row {
            TableRow::Cells(cells) => Some(cells.len()),
            TableRow::Hline => None,
        })
        .max()
        .unwrap_or(1);
    let mut updated_table = table.clone();
    updated_table
        .rows
        .push(TableRow::Cells(vec![String::new(); col_count]));
    let new_formatted = format_table(&updated_table);
    let new_last_line = new_formatted.lines().last().unwrap_or("");
    let new_pipes = pipe_positions(new_last_line);
    let col = new_pipes.first().map(|pos| pos + 2).unwrap_or(0);

    Some((
        Some(TextEdit {
            byte_range: table.byte_range.clone(),
            replacement: new_formatted,
            cursor_byte: None,
        }),
        TableCellLocation {
            line: table.end_line + 1,
            column_byte: col,
            cell_index: 0,
        },
    ))
}

pub fn previous_table_cell(
    document: &OrgDocument,
    line: usize,
    column_byte: usize,
) -> Option<(Option<TextEdit>, TableCellLocation)> {
    let table = document.table_at_line(line)?;
    let formatted = format_table(table);
    let formatted_lines: Vec<&str> = formatted.lines().collect();
    let row_index = line.checked_sub(table.start_line)?;
    let current_line = *formatted_lines.get(row_index)?;

    let pipes = pipe_positions(current_line);
    let current_cell = cell_index_for_column(&pipes, column_byte);

    let edit = if document
        .raw_text
        .get(table.byte_range.clone())
        .is_some_and(|original| original != formatted)
    {
        Some(TextEdit {
            byte_range: table.byte_range.clone(),
            replacement: formatted.clone(),
            cursor_byte: None,
        })
    } else {
        None
    };

    if current_cell > 0 {
        let prev_col = pipes[current_cell - 1] + 2;
        return Some((
            edit,
            TableCellLocation {
                line,
                column_byte: prev_col.min(current_line.len()),
                cell_index: current_cell - 1,
            },
        ));
    }

    for candidate_row in (0..row_index).rev() {
        if !matches!(table.rows.get(candidate_row), Some(TableRow::Hline)) {
            let candidate_pipes = pipe_positions(formatted_lines[candidate_row]);
            let last_cell = candidate_pipes.len().saturating_sub(2);
            let col = candidate_pipes
                .get(last_cell)
                .map(|pos| pos + 2)
                .unwrap_or(0);
            return Some((
                edit,
                TableCellLocation {
                    line: table.start_line + candidate_row,
                    column_byte: col,
                    cell_index: last_cell,
                },
            ));
        }
    }

    None
}

pub fn table_new_row_edit(
    document: &OrgDocument,
    line: usize,
) -> Option<(TextEdit, TableCellLocation)> {
    let table = document.table_at_line(line)?;
    let row_index = line.checked_sub(table.start_line)?;
    let col_count = table
        .rows
        .iter()
        .filter_map(|row| match row {
            TableRow::Cells(cells) => Some(cells.len()),
            TableRow::Hline => None,
        })
        .max()
        .unwrap_or(1);

    let mut updated = table.clone();
    let insert_at = (row_index + 1).min(updated.rows.len());
    updated
        .rows
        .insert(insert_at, TableRow::Cells(vec![String::new(); col_count]));
    let formatted = format_table(&updated);
    let inserted_line = formatted.lines().nth(insert_at).unwrap_or("");
    let pipes = pipe_positions(inserted_line);
    let col = pipes.first().map(|pos| pos + 2).unwrap_or(0);

    Some((
        TextEdit {
            byte_range: table.byte_range.clone(),
            replacement: formatted,
            cursor_byte: None,
        },
        TableCellLocation {
            line: table.start_line + insert_at,
            column_byte: col,
            cell_index: 0,
        },
    ))
}

fn pipe_positions(line: &str) -> Vec<usize> {
    line.char_indices()
        .filter_map(|(index, ch)| (ch == '|').then_some(index))
        .collect()
}

fn cell_index_for_column(pipes: &[usize], column_byte: usize) -> usize {
    if pipes.len() < 2 {
        return 0;
    }
    for index in 0..(pipes.len() - 1) {
        if column_byte <= pipes[index + 1] {
            return index;
        }
    }
    pipes.len() - 2
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::parser::parse_org_note;

    #[test]
    fn formats_org_table_with_numeric_alignment() {
        let input = "| Name | Score |\n|---|\n| Alice | 100 |\n| Bob | 9.5 |\n";
        let doc = parse_org_note(Path::new("test.org"), input);
        let edit = format_table_at_line(&doc, 0).expect("table edit");
        assert_eq!(
            edit.replacement,
            "| Name  | Score |\n|-------+-------|\n| Alice |   100 |\n| Bob   |   9.5 |"
        );
    }
}
