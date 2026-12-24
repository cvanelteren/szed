use std::collections::BTreeMap;
use std::ops::Range;

use chrono::{Local, NaiveDateTime, Timelike};
use uuid::Uuid;

use crate::model::{
    CheckboxState, OrgDocument, OrgTimestamp, PlanningKind, ProgressCookieKind, SrcBlock,
};
use crate::parser::find_progress_cookie;
use crate::timestamp::{TimestampShiftUnit, format_org_timestamp, shift_timestamp};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub byte_range: Range<usize>,
    pub replacement: String,
    pub cursor_byte: Option<usize>,
}

impl TextEdit {
    pub fn apply(&self, source: &str) -> String {
        let mut output = String::with_capacity(
            source.len() - (self.byte_range.end - self.byte_range.start) + self.replacement.len(),
        );
        output.push_str(&source[..self.byte_range.start]);
        output.push_str(&self.replacement);
        output.push_str(&source[self.byte_range.end..]);
        output
    }
}

pub fn apply_edits(source: &str, mut edits: Vec<TextEdit>) -> String {
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.byte_range.start));
    let mut result = source.to_string();
    for edit in edits {
        result = edit.apply(&result);
    }
    result
}

pub fn cycle_todo_at_line(
    document: &OrgDocument,
    line: usize,
    now: Option<NaiveDateTime>,
) -> Option<Vec<TextEdit>> {
    let heading = document.heading_at_line(line)?;
    let heading_line_text = document.raw_text.get(heading.line_byte_range.clone())?;
    let stars = heading_line_text.bytes().take_while(|&b| b == b'*').count();
    let after_stars = heading_line_text.get(stars + 1..)?;

    let next_state = document
        .todo_keywords
        .next_state(heading.todo_state.as_deref());

    let new_heading_line = match (&heading.todo_state, &next_state) {
        (Some(current), Some((next_kw, _))) => {
            let trimmed_start = after_stars.len() - after_stars.trim_start().len();
            let rest = after_stars
                .get(trimmed_start + current.len()..)
                .unwrap_or("");
            format!("{} {}{}", "*".repeat(stars), next_kw, rest)
        }
        (Some(current), None) => {
            let trimmed_start = after_stars.len() - after_stars.trim_start().len();
            let rest = after_stars
                .get(trimmed_start + current.len()..)
                .unwrap_or("")
                .trim_start();
            format!("{} {}", "*".repeat(stars), rest)
        }
        (None, Some((next_kw, _))) => {
            format!("{} {} {}", "*".repeat(stars), next_kw, after_stars.trim_start())
        }
        (None, None) => return None,
    };

    let mut edits = vec![TextEdit {
        byte_range: heading.line_byte_range.clone(),
        replacement: new_heading_line,
        cursor_byte: None,
    }];

    let transitioned_to_done =
        !heading.todo_is_done && next_state.as_ref().is_some_and(|(_, is_done)| *is_done);
    let transitioned_from_done =
        heading.todo_is_done && !next_state.as_ref().is_some_and(|(_, is_done)| *is_done);

    if transitioned_to_done {
        let now_dt = now.unwrap_or_else(|| Local::now().naive_local());
        let closed_ts = format_org_timestamp(
            now_dt.date(),
            Some((now_dt.hour() as u8, now_dt.minute() as u8)),
            None,
            None,
            None,
            false,
        );
        if let Some(plan_edit) = upsert_planning_entry_raw(
            &document.raw_text,
            heading.line_byte_range.end,
            heading.planning_line,
            PlanningKind::Closed,
            &closed_ts,
        ) {
            edits.push(plan_edit);
        }
    } else if transitioned_from_done
        && let Some(remove_edit) =
            remove_planning_entry_raw(&document.raw_text, heading.planning_line, PlanningKind::Closed)
    {
        edits.push(remove_edit);
    }

    Some(edits)
}

pub fn toggle_checkbox_at_line(document: &OrgDocument, line: usize) -> Option<Vec<TextEdit>> {
    let target_index = document
        .checkboxes
        .iter()
        .position(|checkbox| checkbox.line == line)?;
    let target = &document.checkboxes[target_index];
    let new_state = match target.state {
        CheckboxState::Checked => CheckboxState::Unchecked,
        CheckboxState::Unchecked | CheckboxState::Partial => CheckboxState::Checked,
    };
    let new_token = match new_state {
        CheckboxState::Checked => "[X]",
        CheckboxState::Unchecked => "[ ]",
        CheckboxState::Partial => "[-]",
    };

    let mut edits = vec![TextEdit {
        byte_range: target.bracket_byte_range.clone(),
        replacement: new_token.to_string(),
        cursor_byte: None,
    }];

    // Recompute checkbox states for progress cookies on ancestor list items and enclosing heading.
    let mut updated_states: Vec<CheckboxState> = document
        .checkboxes
        .iter()
        .map(|item| item.state)
        .collect();
    updated_states[target_index] = new_state;

    // Update parent checkbox progress cookies if any exist in enclosing heading.
    let enclosing_heading = document.heading_at_line(line);
    let heading_start_line = enclosing_heading.map(|h| h.line).unwrap_or(0);
    let heading_end_line = enclosing_heading
        .map(|h| h.subtree_end_line)
        .unwrap_or(usize::MAX);

    // Check ancestor list items (strictly smaller indent above target_index within same heading).
    let mut current_indent = target.indent;
    for candidate_idx in (0..target_index).rev() {
        let candidate = &document.checkboxes[candidate_idx];
        if candidate.line < heading_start_line {
            break;
        }
        if candidate.indent < current_indent {
            current_indent = candidate.indent;
            let (done, total) = count_direct_child_checkboxes(
                &document.checkboxes,
                &updated_states,
                candidate_idx,
                heading_end_line,
            );
            if total > 0 {
                let candidate_state = if done == total {
                    CheckboxState::Checked
                } else if done == 0 {
                    CheckboxState::Unchecked
                } else {
                    CheckboxState::Partial
                };
                if candidate_state != updated_states[candidate_idx] {
                    updated_states[candidate_idx] = candidate_state;
                    let token = match candidate_state {
                        CheckboxState::Checked => "[X]",
                        CheckboxState::Unchecked => "[ ]",
                        CheckboxState::Partial => "[-]",
                    };
                    edits.push(TextEdit {
                        byte_range: candidate.bracket_byte_range.clone(),
                        replacement: token.to_string(),
                        cursor_byte: None,
                    });
                }
                if let Some(line_text) = document.raw_text.get(candidate.line_byte_range.clone())
                    && let Some(cookie) =
                        find_progress_cookie(line_text, candidate.line_byte_range.start)
                {
                    let formatted = format_progress_cookie(cookie.kind, done, total);
                    edits.push(TextEdit {
                        byte_range: cookie.byte_range,
                        replacement: formatted,
                        cursor_byte: None,
                    });
                }
            }
        }
    }

    // Update enclosing heading progress cookie if present.
    if let Some(heading) = enclosing_heading
        && let Some(cookie) = &heading.progress_cookie
    {
        // Count top-level checkboxes directly under this heading (up to first child heading).
        let first_child_heading_line = document
            .headings
            .iter()
            .find(|h| h.line > heading.line && h.line <= heading.subtree_end_line)
            .map(|h| h.line)
            .unwrap_or(heading.subtree_end_line + 1);

        let heading_boxes: Vec<(usize, usize)> = document
            .checkboxes
            .iter()
            .enumerate()
            .filter(|(_, item)| item.line > heading.line && item.line < first_child_heading_line)
            .map(|(idx, item)| (idx, item.indent))
            .collect();

        if let Some(min_indent) = heading_boxes.iter().map(|(_, indent)| *indent).min() {
            let mut done = 0usize;
            let mut total = 0usize;
            for (idx, indent) in heading_boxes {
                if indent == min_indent {
                    total += 1;
                    if updated_states[idx] == CheckboxState::Checked {
                        done += 1;
                    }
                }
            }
            if total > 0 {
                edits.push(TextEdit {
                    byte_range: cookie.byte_range.clone(),
                    replacement: format_progress_cookie(cookie.kind, done, total),
                    cursor_byte: None,
                });
            }
        }
    }

    Some(edits)
}

fn count_direct_child_checkboxes(
    checkboxes: &[crate::model::CheckboxItem],
    states: &[CheckboxState],
    parent_index: usize,
    heading_end_line: usize,
) -> (usize, usize) {
    let parent_indent = checkboxes[parent_index].indent;
    let mut child_indent: Option<usize> = None;
    let mut done = 0usize;
    let mut total = 0usize;

    for idx in (parent_index + 1)..checkboxes.len() {
        let item = &checkboxes[idx];
        if item.line > heading_end_line || item.indent <= parent_indent {
            break;
        }
        let target_indent = *child_indent.get_or_insert(item.indent);
        if item.indent == target_indent {
            total += 1;
            if states[idx] == CheckboxState::Checked {
                done += 1;
            }
        }
    }
    (done, total)
}

fn format_progress_cookie(kind: ProgressCookieKind, done: usize, total: usize) -> String {
    match kind {
        ProgressCookieKind::Fraction => format!("[{done}/{total}]"),
        ProgressCookieKind::Percent => {
            let pct = (done * 100).checked_div(total).unwrap_or(0);
            format!("[{pct}%]")
        }
    }
}

pub fn set_heading_tags(
    document: &OrgDocument,
    line: usize,
    tags: &[String],
) -> Option<TextEdit> {
    let heading = document.heading_at_line(line)?;
    let line_text = document.raw_text.get(heading.line_byte_range.clone())?;

    // Strip existing trailing :tag1:tag2: if present.
    let without_tags = strip_trailing_tags(line_text);
    let cleaned_tags: Vec<String> = tags
        .iter()
        .map(|tag| tag.trim().trim_matches(':').to_string())
        .filter(|tag| !tag.is_empty())
        .collect();

    let new_line = if cleaned_tags.is_empty() {
        without_tags.to_string()
    } else {
        format!("{} :{}:", without_tags, cleaned_tags.join(":"))
    };

    Some(TextEdit {
        byte_range: heading.line_byte_range.clone(),
        replacement: new_line,
        cursor_byte: None,
    })
}

fn strip_trailing_tags(line: &str) -> &str {
    let trimmed = line.trim_end();
    if !trimmed.ends_with(':') {
        return trimmed;
    }
    if let Some(last_ws) = trimmed.rfind(|ch: char| ch.is_whitespace()) {
        let candidate = &trimmed[last_ws + 1..];
        if candidate.starts_with(':')
            && candidate.len() >= 3
            && candidate[1..candidate.len() - 1]
                .chars()
                .all(|ch| ch.is_alphanumeric() || matches!(ch, ':' | '_' | '@' | '#' | '%' | '-' | '/'))
        {
            return trimmed[..last_ws].trim_end();
        }
    }
    trimmed
}

pub fn ensure_heading_id(document: &OrgDocument, line: usize) -> Option<(String, Option<TextEdit>)> {
    let heading = document.heading_at_line(line)?;
    if let Some(existing_id) = &heading.id {
        return Some((existing_id.clone(), None));
    }

    let new_id = Uuid::new_v4().to_string();
    if let Some(drawer_range) = &heading.properties_drawer_range {
        let drawer_text = document.raw_text.get(drawer_range.clone())?;
        if let Some(first_newline) = drawer_text.find('\n') {
            let insert_at = drawer_range.start + first_newline + 1;
            return Some((
                new_id.clone(),
                Some(TextEdit {
                    byte_range: insert_at..insert_at,
                    replacement: format!(":ID: {new_id}\n"),
                    cursor_byte: None,
                }),
            ));
        }
    }

    let insert_line_end = heading
        .planning_line
        .and_then(|plan_line| line_byte_end(&document.raw_text, plan_line))
        .unwrap_or(heading.line_byte_range.end);

    let drawer = format!("\n:PROPERTIES:\n:ID: {new_id}\n:END:");
    Some((
        new_id,
        Some(TextEdit {
            byte_range: insert_line_end..insert_line_end,
            replacement: drawer,
            cursor_byte: None,
        }),
    ))
}

pub fn ensure_file_id(document: &OrgDocument) -> (String, Option<TextEdit>) {
    if let Some(existing) = &document.file_id {
        return (existing.clone(), None);
    }
    let new_id = Uuid::new_v4().to_string();
    if let Some(drawer_range) = &document.file_properties_range
        && let Some(drawer_text) = document.raw_text.get(drawer_range.clone())
        && let Some(first_newline) = drawer_text.find('\n')
    {
        let insert_at = drawer_range.start + first_newline + 1;
        return (
            new_id.clone(),
            Some(TextEdit {
                byte_range: insert_at..insert_at,
                replacement: format!(":ID: {new_id}\n"),
                cursor_byte: None,
            }),
        );
    }

    (
        new_id.clone(),
        Some(TextEdit {
            byte_range: 0..0,
            replacement: format!(":PROPERTIES:\n:ID: {new_id}\n:END:\n"),
            cursor_byte: None,
        }),
    )
}

pub fn upsert_planning_timestamp(
    document: &OrgDocument,
    line: usize,
    kind: PlanningKind,
    timestamp: &OrgTimestamp,
) -> Option<TextEdit> {
    let heading = document.heading_at_line(line)?;
    upsert_planning_entry_raw(
        &document.raw_text,
        heading.line_byte_range.end,
        heading.planning_line,
        kind,
        &timestamp.raw,
    )
}

fn upsert_planning_entry_raw(
    source: &str,
    heading_line_end: usize,
    planning_line: Option<usize>,
    kind: PlanningKind,
    raw_timestamp: &str,
) -> Option<TextEdit> {
    let keyword = match kind {
        PlanningKind::Scheduled => "SCHEDULED:",
        PlanningKind::Deadline => "DEADLINE:",
        PlanningKind::Closed => "CLOSED:",
    };

    if let Some(plan_line_idx) = planning_line
        && let Some(plan_range) = line_byte_range(source, plan_line_idx)
        && let Some(plan_text) = source.get(plan_range.clone())
    {
        let updated = if let Some(start) = plan_text.find(keyword) {
            let after_kw = &plan_text[start + keyword.len()..];
            let ts_end = after_kw
                .find(['>', ']'])
                .map(|idx| start + keyword.len() + idx + 1)
                .unwrap_or(plan_text.len());
            format!(
                "{}{} {}{}",
                &plan_text[..start],
                keyword,
                raw_timestamp,
                &plan_text[ts_end..]
            )
        } else {
            format!("{} {} {}", plan_text.trim_end(), keyword, raw_timestamp)
        };
        return Some(TextEdit {
            byte_range: plan_range,
            replacement: updated,
            cursor_byte: None,
        });
    }

    Some(TextEdit {
        byte_range: heading_line_end..heading_line_end,
        replacement: format!("\n{keyword} {raw_timestamp}"),
        cursor_byte: None,
    })
}

fn remove_planning_entry_raw(
    source: &str,
    planning_line: Option<usize>,
    kind: PlanningKind,
) -> Option<TextEdit> {
    let plan_line_idx = planning_line?;
    let plan_range = line_byte_range(source, plan_line_idx)?;
    let plan_text = source.get(plan_range.clone())?;
    let keyword = match kind {
        PlanningKind::Scheduled => "SCHEDULED:",
        PlanningKind::Deadline => "DEADLINE:",
        PlanningKind::Closed => "CLOSED:",
    };
    let start = plan_text.find(keyword)?;
    let after_kw = &plan_text[start + keyword.len()..];
    let ts_end = after_kw
        .find(['>', ']'])
        .map(|idx| start + keyword.len() + idx + 1)
        .unwrap_or(plan_text.len());

    let mut remaining = String::new();
    remaining.push_str(plan_text[..start].trim_end());
    let tail = plan_text[ts_end..].trim_start();
    if !remaining.is_empty() && !tail.is_empty() {
        remaining.push(' ');
    }
    remaining.push_str(tail);

    if remaining.trim().is_empty() {
        // Delete the entire planning line including its leading newline if possible.
        let delete_start = plan_range.start.saturating_sub(1);
        Some(TextEdit {
            byte_range: delete_start..plan_range.end,
            replacement: String::new(),
            cursor_byte: None,
        })
    } else {
        Some(TextEdit {
            byte_range: plan_range,
            replacement: remaining,
            cursor_byte: None,
        })
    }
}

pub fn shift_timestamp_at_offset(
    document: &OrgDocument,
    byte_offset: usize,
    delta: i32,
) -> Option<TextEdit> {
    let ts = document.timestamps.iter().find(|ts| {
        ts.byte_range.start <= byte_offset && byte_offset <= ts.byte_range.end
    })?;
    let rel = byte_offset.saturating_sub(ts.byte_range.start);
    let unit = if rel <= 5 {
        TimestampShiftUnit::Year
    } else if rel <= 8 {
        TimestampShiftUnit::Month
    } else if ts.time.is_some() && rel >= 16 {
        TimestampShiftUnit::Hour
    } else {
        TimestampShiftUnit::Day
    };
    let shifted = shift_timestamp(ts, delta, unit);
    Some(TextEdit {
        byte_range: ts.byte_range.clone(),
        replacement: shifted.raw,
        cursor_byte: Some(byte_offset),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BabelResultMode {
    Output,
    Value,
    Table,
    File,
    Raw,
    Silent,
}

impl BabelResultMode {
    pub fn from_header_args(args: &[String], has_file: bool) -> Self {
        if args.iter().any(|a| a == "silent" || a == "none") {
            return Self::Silent;
        }
        if has_file || args.iter().any(|a| a == "file") {
            return Self::File;
        }
        if args.iter().any(|a| a == "table") {
            return Self::Table;
        }
        if args.iter().any(|a| a == "raw" || a == "drawer") {
            return Self::Raw;
        }
        if args.iter().any(|a| a == "value") {
            return Self::Value;
        }
        Self::Output
    }
}

pub fn upsert_babel_results(
    block: &SrcBlock,
    output_text: &str,
    mode: BabelResultMode,
    file_path: Option<&str>,
) -> Option<TextEdit> {
    if mode == BabelResultMode::Silent {
        return None;
    }

    let formatted_body = match mode {
        BabelResultMode::Silent => return None,
        BabelResultMode::File => {
            let target = file_path.unwrap_or(output_text.trim());
            format!("[[file:{target}]]")
        }
        BabelResultMode::Raw => output_text.trim_end().to_string(),
        BabelResultMode::Table => format_as_org_table(output_text),
        BabelResultMode::Output | BabelResultMode::Value => {
            let trimmed = output_text.trim_end_matches('\n');
            if trimmed.is_empty() {
                ": (no output)".to_string()
            } else if trimmed.lines().count() <= 12 {
                trimmed
                    .lines()
                    .map(|line| format!(": {line}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            } else {
                format!("#+BEGIN_EXAMPLE\n{trimmed}\n#+END_EXAMPLE")
            }
        }
    };

    let results_block = format!("#+RESULTS:\n{formatted_body}");
    if let Some(existing_range) = &block.results_byte_range {
        Some(TextEdit {
            byte_range: existing_range.clone(),
            replacement: results_block,
            cursor_byte: None,
        })
    } else {
        let insert_at = block.block_byte_range.end;
        Some(TextEdit {
            byte_range: insert_at..insert_at,
            replacement: format!("\n\n{results_block}"),
            cursor_byte: None,
        })
    }
}

fn format_as_org_table(output_text: &str) -> String {
    let mut lines = Vec::new();
    for row in output_text.lines() {
        let trimmed = row.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('|') {
            lines.push(trimmed.to_string());
        } else {
            let sep = if trimmed.contains('\t') { '\t' } else { ',' };
            let cells: Vec<&str> = trimmed.split(sep).map(|c| c.trim()).collect();
            lines.push(format!("| {} |", cells.join(" | ")));
        }
    }
    if lines.is_empty() {
        ": (empty table)".to_string()
    } else {
        lines.join("\n")
    }
}

/// Extracts all `:tangle <path>` source blocks, expanding Noweb `<<block-name>>` references
/// when `:noweb yes` (or `:noweb tangle`) is enabled.
pub fn tangle_document(document: &OrgDocument) -> BTreeMap<String, String> {
    let mut named_blocks: BTreeMap<&str, &str> = BTreeMap::new();
    for block in &document.src_blocks {
        if let Some(name) = &block.name {
            named_blocks.insert(name.as_str(), block.code.as_str());
        }
    }

    let mut tangled: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for block in &document.src_blocks {
        let Some(target) = &block.header_args.tangle else {
            continue;
        };
        if target.eq_ignore_ascii_case("no") || target.is_empty() {
            continue;
        }
        let target_path = if target.eq_ignore_ascii_case("yes") {
            default_tangle_filename(&document.path, &block.language)
        } else {
            target.clone()
        };
        let code = if block.header_args.noweb {
            expand_noweb(&block.code, &named_blocks, 0)
        } else {
            block.code.clone()
        };
        tangled.entry(target_path).or_default().push(code);
    }

    tangled
        .into_iter()
        .map(|(path, chunks)| (path, format!("{}\n", chunks.join("\n\n"))))
        .collect()
}

fn expand_noweb(code: &str, named_blocks: &BTreeMap<&str, &str>, depth: usize) -> String {
    if depth >= 8 {
        return code.to_string();
    }
    let mut output_lines = Vec::new();
    for line in code.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("<<") && trimmed.ends_with(">>") && trimmed.len() > 4 {
            let ref_name = &trimmed[2..trimmed.len() - 2];
            if let Some(referenced) = named_blocks.get(ref_name) {
                let indent_len = line.len() - line.trim_start().len();
                let indent = &line[..indent_len];
                let expanded = expand_noweb(referenced, named_blocks, depth + 1);
                for expanded_line in expanded.lines() {
                    if expanded_line.is_empty() {
                        output_lines.push(String::new());
                    } else {
                        output_lines.push(format!("{indent}{expanded_line}"));
                    }
                }
                continue;
            }
        }
        output_lines.push(line.to_string());
    }
    output_lines.join("\n")
}

fn default_tangle_filename(org_path: &std::path::Path, language: &str) -> String {
    let stem = org_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("tangled");
    let ext = match language.to_ascii_lowercase().as_str() {
        "python" | "py" => "py",
        "rust" | "rs" => "rs",
        "bash" | "sh" | "shell" => "sh",
        "julia" | "jl" => "jl",
        "r" => "R",
        "javascript" | "js" => "js",
        "typescript" | "ts" => "ts",
        "sql" => "sql",
        "typst" => "typ",
        _ => "txt",
    };
    format!("{stem}.{ext}")
}

fn line_byte_range(source: &str, target_line: usize) -> Option<Range<usize>> {
    let mut offset = 0usize;
    for (index, segment) in source.split_inclusive('\n').enumerate() {
        let stripped = segment.trim_end_matches(['\r', '\n']);
        if index == target_line {
            return Some(offset..(offset + stripped.len()));
        }
        offset += segment.len();
    }
    None
}

fn line_byte_end(source: &str, target_line: usize) -> Option<usize> {
    line_byte_range(source, target_line).map(|range| range.end)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use chrono::NaiveDate;

    use super::*;
    use crate::parser::parse_org_note;

    #[test]
    fn cycles_todo_and_manages_closed_timestamp() {
        let input = "* TODO Ship feature\n";
        let doc = parse_org_note(Path::new("a.org"), input);
        let now = NaiveDate::from_ymd_opt(2026, 12, 24)
            .unwrap()
            .and_hms_opt(10, 15, 0)
            .unwrap();

        // TODO -> NEXT (default sequence: TODO NEXT WAITING | DONE CANCELLED)
        let edits = cycle_todo_at_line(&doc, 0, Some(now)).unwrap();
        let step1 = apply_edits(input, edits);
        assert_eq!(step1, "* NEXT Ship feature\n");

        // Advance to DONE via custom #+TODO: TODO | DONE
        let simple = "#+TODO: TODO | DONE\n* TODO Ship feature\n";
        let doc2 = parse_org_note(Path::new("a.org"), simple);
        let edits2 = cycle_todo_at_line(&doc2, 1, Some(now)).unwrap();
        let done_text = apply_edits(simple, edits2);
        assert!(done_text.contains("* DONE Ship feature"));
        assert!(done_text.contains("CLOSED: [2026-12-24 Thu 10:15]"));

        // Cycling past DONE removes CLOSED timestamp
        let doc3 = parse_org_note(Path::new("a.org"), &done_text);
        let edits3 = cycle_todo_at_line(&doc3, 1, Some(now)).unwrap();
        let cleared = apply_edits(&done_text, edits3);
        assert!(cleared.contains("* Ship feature"));
        assert!(!cleared.contains("CLOSED:"));
    }

    #[test]
    fn toggles_checkbox_and_updates_progress_cookie() {
        let input = "* Tasks [0/2]\n- [ ] First\n- [ ] Second\n";
        let doc = parse_org_note(Path::new("tasks.org"), input);
        let edits = toggle_checkbox_at_line(&doc, 1).unwrap();
        let updated = apply_edits(input, edits);
        assert_eq!(updated, "* Tasks [1/2]\n- [X] First\n- [ ] Second\n");
    }

    #[test]
    fn tangles_with_noweb_expansion() {
        let input = r#"#+NAME: imports
#+BEGIN_SRC python
import math
#+END_SRC

#+BEGIN_SRC python :tangle app.py :noweb yes
<<imports>>
print(math.pi)
#+END_SRC
"#;
        let doc = parse_org_note(Path::new("doc.org"), input);
        let files = tangle_document(&doc);
        assert_eq!(
            files.get("app.py").map(String::as_str),
            Some("import math\nprint(math.pi)\n")
        );
    }
}
