use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::sync::OnceLock;

use regex::Regex;

use crate::model::{
    BabelHeaderArgs, CheckboxItem, CheckboxState, FoldKind, FoldRegion, Heading, LinkKind,
    MathSpan, NoteFormat, OrgDocument, OrgLink, OrgTable, OrgTimestamp, ProgressCookie,
    ProgressCookieKind, SrcBlock, TableRow, TodoKeywords,
};
use crate::timestamp::extract_timestamps_in_line;

struct LineSpan<'a> {
    index: usize,
    text: &'a str,
    byte_start: usize,
    byte_end: usize,
}

fn compute_line_spans(content: &str) -> Vec<LineSpan<'_>> {
    let mut lines = Vec::new();
    let mut offset = 0usize;
    for (index, segment) in content.split_inclusive('\n').enumerate() {
        let stripped = segment
            .strip_suffix('\n')
            .unwrap_or(segment)
            .strip_suffix('\r')
            .unwrap_or_else(|| segment.strip_suffix('\n').unwrap_or(segment));
        let byte_end = offset + stripped.len();
        lines.push(LineSpan {
            index,
            text: stripped,
            byte_start: offset,
            byte_end,
        });
        offset += segment.len();
    }
    if lines.is_empty() {
        lines.push(LineSpan {
            index: 0,
            text: "",
            byte_start: 0,
            byte_end: 0,
        });
    }
    lines
}

pub fn parse_note(path: &Path, content: &str) -> OrgDocument {
    match NoteFormat::from_path(path).unwrap_or(NoteFormat::Org) {
        NoteFormat::Org => parse_org_note(path, content),
        NoteFormat::Markdown => parse_markdown_note(path, content),
    }
}

pub fn parse_org_note(path: &Path, content: &str) -> OrgDocument {
    let lines = compute_line_spans(content);
    let mut todo_keywords = TodoKeywords::default();
    let mut explicit_title: Option<String> = None;
    let mut author: Option<String> = None;
    let mut date: Option<String> = None;
    let mut bibliography: Option<String> = None;
    let mut aliases: Vec<String> = Vec::new();
    let mut filetags: Vec<String> = Vec::new();
    let mut file_properties: BTreeMap<String, String> = BTreeMap::new();
    let mut file_properties_range: Option<Range<usize>> = None;
    let mut file_id: Option<String> = None;

    // First pass for file-level keywords so #+TODO: is known before parsing headings.
    for line in &lines {
        let trimmed = line.text.trim();
        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+TITLE:") {
            let value = rest.trim();
            if !value.is_empty() {
                explicit_title = Some(value.to_string());
            }
        } else if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+AUTHOR:") {
            let value = rest.trim();
            if !value.is_empty() {
                author = Some(value.to_string());
            }
        } else if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+DATE:") {
            let value = rest.trim();
            if !value.is_empty() {
                date = Some(value.to_string());
            }
        } else if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+BIBLIOGRAPHY:") {
            let value = rest.trim();
            if !value.is_empty() {
                bibliography = Some(value.to_string());
            }
        } else if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+FILETAGS:") {
            for tag in parse_tag_tokens(rest.trim()) {
                if !filetags.contains(&tag) {
                    filetags.push(tag);
                }
            }
        } else if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+ROAM_ALIASES:") {
            for alias in parse_roam_aliases(rest.trim()) {
                if !aliases.contains(&alias) {
                    aliases.push(alias);
                }
            }
        } else if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+TODO:")
            .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "#+SEQ_TODO:"))
            .or_else(|| strip_prefix_ignore_ascii_case(trimmed, "#+TYP_TODO:"))
        {
            if let Some(parsed) = parse_todo_directive(rest) {
                todo_keywords = parsed;
            }
        }
    }

    let mut headings: Vec<Heading> = Vec::new();
    let mut links: Vec<OrgLink> = Vec::new();
    let mut checkboxes: Vec<CheckboxItem> = Vec::new();
    let mut tables: Vec<OrgTable> = Vec::new();
    let mut src_blocks: Vec<SrcBlock> = Vec::new();
    let mut timestamps: Vec<OrgTimestamp> = Vec::new();
    let mut fold_regions: Vec<FoldRegion> = Vec::new();
    let mut math_spans: Vec<MathSpan> = Vec::new();

    let mut pending_block_name: Option<String> = None;
    let mut line_index = 0usize;

    while line_index < lines.len() {
        let line = &lines[line_index];
        let text = line.text;
        let trimmed = text.trim();

        // File-level property drawer (before the first heading).
        if headings.is_empty() && trimmed.eq_ignore_ascii_case(":PROPERTIES:") {
            if let Some((drawer_end, props, byte_range)) = parse_drawer(&lines, line_index) {
                if let Some(id_val) = props.get("ID") {
                    file_id = Some(id_val.clone());
                }
                if let Some(roam_aliases) = props.get("ROAM_ALIASES") {
                    for alias in parse_roam_aliases(roam_aliases) {
                        if !aliases.contains(&alias) {
                            aliases.push(alias);
                        }
                    }
                }
                file_properties = props;
                file_properties_range = Some(byte_range);
                let label = file_id
                    .as_ref()
                    .map(|_| "PROPERTIES (ID)".to_string())
                    .or_else(|| Some("PROPERTIES".to_string()));
                if drawer_end > line_index {
                    fold_regions.push(FoldRegion {
                        kind: FoldKind::PropertyDrawer,
                        start_line: line_index,
                        end_line: drawer_end,
                        level: 0,
                        label,
                    });
                }
                line_index = drawer_end + 1;
                continue;
            }
        }

        // Track #+NAME: for the immediately following src block.
        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+NAME:") {
            let name = rest.trim();
            if !name.is_empty() {
                pending_block_name = Some(name.to_string());
            }
            line_index += 1;
            continue;
        }

        // #+BEGIN_SRC ... #+END_SRC
        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+BEGIN_SRC") {
            let header_line = line_index;
            let (language, header_args) = parse_babel_header(rest);
            let mut end_line = line_index;
            let mut found_end = false;
            for scan in (line_index + 1)..lines.len() {
                if strip_prefix_ignore_ascii_case(lines[scan].text.trim(), "#+END_SRC").is_some() {
                    end_line = scan;
                    found_end = true;
                    break;
                }
            }
            if found_end {
                let code_start_line = (header_line + 1).min(end_line);
                let code_end_line = end_line.saturating_sub(1).max(code_start_line);
                let code_byte_start = lines
                    .get(header_line + 1)
                    .map(|l| l.byte_start)
                    .unwrap_or(lines[end_line].byte_start);
                let code_byte_end = lines[end_line].byte_start;
                let code = content
                    .get(code_byte_start..code_byte_end)
                    .unwrap_or("")
                    .trim_end_matches(['\r', '\n'])
                    .to_string();
                let block_byte_range = lines[header_line].byte_start..lines[end_line].byte_end;
                let results_byte_range = detect_following_results(&lines, end_line + 1);

                src_blocks.push(SrcBlock {
                    name: pending_block_name.take(),
                    language: language.clone(),
                    header_args,
                    code,
                    header_line,
                    code_start_line,
                    code_end_line,
                    end_line,
                    code_byte_range: code_byte_start..code_byte_end,
                    block_byte_range,
                    results_byte_range,
                });

                if end_line > header_line {
                    fold_regions.push(FoldRegion {
                        kind: FoldKind::Block,
                        start_line: header_line,
                        end_line,
                        level: 0,
                        label: Some(format!("SRC {language}")),
                    });
                }

                line_index = end_line + 1;
                continue;
            }
        }

        // Other #+BEGIN_<TYPE> ... #+END_<TYPE> blocks
        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+BEGIN_") {
            let block_type = rest.split_whitespace().next().unwrap_or("").to_uppercase();
            if !block_type.is_empty() && block_type != "SRC" {
                let end_marker = format!("#+END_{block_type}");
                let mut end_line = None;
                for scan in (line_index + 1)..lines.len() {
                    if strip_prefix_ignore_ascii_case(lines[scan].text.trim(), &end_marker)
                        .is_some()
                    {
                        end_line = Some(scan);
                        break;
                    }
                }
                if let Some(end_idx) = end_line {
                    if block_type == "EXPORT"
                        && rest
                            .split_whitespace()
                            .nth(1)
                            .is_some_and(|kind| kind.eq_ignore_ascii_case("latex"))
                    {
                        let body_start = lines
                            .get(line_index + 1)
                            .map(|l| l.byte_start)
                            .unwrap_or(lines[end_idx].byte_start);
                        let body_end = lines[end_idx].byte_start;
                        let body = content.get(body_start..body_end).unwrap_or("").trim();
                        if !body.is_empty() {
                            math_spans.push(MathSpan {
                                display: true,
                                content: body.to_string(),
                                byte_range: body_start..body_end,
                                line: line_index,
                            });
                        }
                    } else {
                        for scan in (line_index + 1)..end_idx {
                            extract_links_in_line(
                                lines[scan].text,
                                scan,
                                lines[scan].byte_start,
                                &mut links,
                            );
                        }
                    }
                    fold_regions.push(FoldRegion {
                        kind: FoldKind::Block,
                        start_line: line_index,
                        end_line: end_idx,
                        level: 0,
                        label: Some(block_type),
                    });
                    pending_block_name = None;
                    line_index = end_idx + 1;
                    continue;
                }
            }
        }

        if !trimmed.is_empty() && !trimmed.starts_with("#+") {
            pending_block_name = None;
        }

        // Heading (*+ ...)
        if let Some(mut heading) = parse_org_heading(line, &todo_keywords) {
            let mut next_line = line_index + 1;

            // Optional planning line right below heading (SCHEDULED/DEADLINE/CLOSED).
            if let Some(plan_line) = lines.get(next_line)
                && is_planning_line(plan_line.text)
            {
                heading.planning_line = Some(next_line);
                let plan_timestamps =
                    extract_timestamps_in_line(plan_line.text, next_line, plan_line.byte_start);
                assign_planning_timestamps(plan_line.text, plan_line.byte_start, &plan_timestamps, &mut heading);
                timestamps.extend(plan_timestamps);
                next_line += 1;
            }

            // Optional :PROPERTIES: drawer immediately following heading/planning line.
            if let Some(drawer_line) = lines.get(next_line)
                && drawer_line.text.trim().eq_ignore_ascii_case(":PROPERTIES:")
                && let Some((drawer_end, props, byte_range)) = parse_drawer(&lines, next_line)
            {
                heading.id = props.get("ID").cloned();
                if let Some(roam_aliases) = props.get("ROAM_ALIASES") {
                    for alias in parse_roam_aliases(roam_aliases) {
                        if !aliases.contains(&alias) {
                            aliases.push(alias);
                        }
                    }
                }
                heading.properties = props;
                heading.properties_drawer_range = Some(byte_range);
                let label = heading
                    .id
                    .as_ref()
                    .map(|_| "PROPERTIES (ID)".to_string())
                    .or_else(|| Some("PROPERTIES".to_string()));
                if drawer_end > next_line {
                    fold_regions.push(FoldRegion {
                        kind: FoldKind::PropertyDrawer,
                        start_line: next_line,
                        end_line: drawer_end,
                        level: heading.level,
                        label,
                    });
                }
                next_line = drawer_end + 1;
            }

            // Links and timestamps inside the heading text itself.
            let heading_timestamps = extract_timestamps_in_line(text, line_index, line.byte_start);
            heading.timestamps.extend(heading_timestamps.clone());
            timestamps.extend(heading_timestamps);
            extract_links_in_line(text, line_index, line.byte_start, &mut links);
            extract_math_in_line(text, line_index, line.byte_start, &mut math_spans);

            headings.push(heading);
            line_index = next_line;
            continue;
        }

        // Generic drawers (:LOGBOOK:, etc.)
        if is_drawer_start(trimmed)
            && let Some((drawer_end, _, _)) = parse_drawer(&lines, line_index)
        {
            let drawer_name = trimmed.trim_matches(':').to_string();
            if drawer_end > line_index {
                fold_regions.push(FoldRegion {
                    kind: FoldKind::Drawer,
                    start_line: line_index,
                    end_line: drawer_end,
                    level: headings.last().map(|h| h.level).unwrap_or(0),
                    label: Some(drawer_name),
                });
            }
            line_index = drawer_end + 1;
            continue;
        }

        // Org tables (contiguous lines starting with '|')
        if trimmed.starts_with('|') {
            let start_line = line_index;
            let indent_len = text.len() - text.trim_start().len();
            let indent = text[..indent_len].to_string();
            let mut rows = Vec::new();
            let mut end_line = start_line;
            while end_line < lines.len() && lines[end_line].text.trim().starts_with('|') {
                let row_text = lines[end_line].text.trim();
                rows.push(parse_table_row(row_text));
                extract_links_in_line(
                    lines[end_line].text,
                    end_line,
                    lines[end_line].byte_start,
                    &mut links,
                );
                end_line += 1;
            }
            let last_line = end_line - 1;
            tables.push(OrgTable {
                start_line,
                end_line: last_line,
                byte_range: lines[start_line].byte_start..lines[last_line].byte_end,
                indent,
                rows,
            });
            line_index = end_line;
            continue;
        }

        // Display math block delimited by $$ ... $$ or \[ ... \] spanning multiple lines.
        if trimmed == "$$" || trimmed == r"\[" {
            let close_delim = if trimmed == "$$" { "$$" } else { r"\]" };
            if let Some(close_line) = ((line_index + 1)..lines.len())
                .find(|&scan| lines[scan].text.trim() == close_delim)
            {
                let inner_start = lines
                    .get(line_index + 1)
                    .map(|l| l.byte_start)
                    .unwrap_or(lines[close_line].byte_start);
                let inner_end = lines[close_line].byte_start;
                let math_content = content.get(inner_start..inner_end).unwrap_or("").trim();
                if !math_content.is_empty() {
                    math_spans.push(MathSpan {
                        display: true,
                        content: math_content.to_string(),
                        byte_range: lines[line_index].byte_start..lines[close_line].byte_end,
                        line: line_index,
                    });
                }
                line_index = close_line + 1;
                continue;
            }
        }

        // Checkboxes
        if let Some(checkbox) = parse_checkbox_line(line) {
            checkboxes.push(checkbox);
        }

        // Regular line timestamps, links, and inline math.
        let line_timestamps = extract_timestamps_in_line(text, line_index, line.byte_start);
        if let Some(current_heading) = headings.last_mut() {
            current_heading.timestamps.extend(line_timestamps.clone());
        }
        timestamps.extend(line_timestamps);
        extract_links_in_line(text, line_index, line.byte_start, &mut links);
        extract_math_in_line(text, line_index, line.byte_start, &mut math_spans);

        line_index += 1;
    }

    // Compute subtree ranges and inherited tags for all headings.
    let last_line_index = lines.len().saturating_sub(1);
    let total_bytes = content.len();
    for index in 0..headings.len() {
        let level = headings[index].level;
        let mut subtree_end_line = last_line_index;
        let mut subtree_end_byte = total_bytes;

        for next in (index + 1)..headings.len() {
            if headings[next].level <= level {
                subtree_end_line = headings[next].line.saturating_sub(1);
                subtree_end_byte = lines
                    .get(subtree_end_line)
                    .map(|l| l.byte_end)
                    .unwrap_or(headings[index].line_byte_range.end);
                break;
            }
        }

        headings[index].subtree_end_line = subtree_end_line;
        headings[index].subtree_end_byte = subtree_end_byte;

        if subtree_end_line > headings[index].line {
            fold_regions.push(FoldRegion {
                kind: FoldKind::Heading,
                start_line: headings[index].line,
                end_line: subtree_end_line,
                level,
                label: Some(headings[index].title.clone()),
            });
        }
    }

    // Compute inherited tags (filetags + ancestor heading tags + own tags).
    let mut ancestor_stack: Vec<(usize, Vec<String>)> = Vec::new();
    for heading in &mut headings {
        while ancestor_stack
            .last()
            .is_some_and(|(ancestor_level, _)| *ancestor_level >= heading.level)
        {
            ancestor_stack.pop();
        }
        let mut combined = filetags.clone();
        for (_, ancestor_tags) in &ancestor_stack {
            for tag in ancestor_tags {
                if !combined.contains(tag) {
                    combined.push(tag.clone());
                }
            }
        }
        for tag in &heading.tags {
            if !combined.contains(tag) {
                combined.push(tag.clone());
            }
        }
        heading.inherited_tags = combined;
        ancestor_stack.push((heading.level, heading.tags.clone()));
    }

    fold_regions.sort_by_key(|region| (region.start_line, std::cmp::Reverse(region.end_line)));

    let title = explicit_title
        .clone()
        .or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(|stem| stem.to_string())
        })
        .unwrap_or_else(|| "Untitled".to_string());

    OrgDocument {
        path: path.to_path_buf(),
        format: NoteFormat::Org,
        title,
        explicit_title,
        author,
        date,
        bibliography,
        aliases,
        filetags,
        todo_keywords,
        file_id,
        file_properties,
        file_properties_range,
        headings,
        links,
        checkboxes,
        tables,
        src_blocks,
        timestamps,
        fold_regions,
        math_spans,
        raw_text: content.to_string(),
    }
}

pub fn parse_markdown_note(path: &Path, content: &str) -> OrgDocument {
    let lines = compute_line_spans(content);
    let mut explicit_title: Option<String> = None;
    let mut author: Option<String> = None;
    let mut date: Option<String> = None;
    let mut aliases: Vec<String> = Vec::new();
    let mut filetags: Vec<String> = Vec::new();
    let mut file_id: Option<String> = None;
    let mut file_properties: BTreeMap<String, String> = BTreeMap::new();
    let mut start_line = 0usize;

    // Parse simple YAML frontmatter (--- ... ---)
    if lines.first().is_some_and(|line| line.text.trim() == "---") {
        if let Some(end_idx) = (1..lines.len())
            .find(|&idx| matches!(lines[idx].text.trim(), "---" | "..."))
        {
            let mut active_list_key: Option<String> = None;
            for line in &lines[1..end_idx] {
                let trimmed = line.text.trim();
                if let Some(item) = trimmed.strip_prefix("- ") {
                    let cleaned = item.trim().trim_matches(['"', '\'']).to_string();
                    if let Some(key) = &active_list_key {
                        match key.as_str() {
                            "tags" => {
                                let tag = cleaned.trim_start_matches('#').to_string();
                                if !tag.is_empty() && !filetags.contains(&tag) {
                                    filetags.push(tag);
                                }
                            }
                            "aliases" => {
                                if !cleaned.is_empty() && !aliases.contains(&cleaned) {
                                    aliases.push(cleaned);
                                }
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                active_list_key = None;
                if let Some((raw_key, raw_value)) = trimmed.split_once(':') {
                    let key = raw_key.trim().to_ascii_lowercase();
                    let value = raw_value.trim().trim_matches(['"', '\'']);
                    if value.is_empty() {
                        active_list_key = Some(key);
                        continue;
                    }
                    file_properties.insert(key.clone(), value.to_string());
                    match key.as_str() {
                        "title" => explicit_title = Some(value.to_string()),
                        "author" => author = Some(value.to_string()),
                        "date" => date = Some(value.to_string()),
                        "id" => file_id = Some(value.to_string()),
                        "tags" => {
                            for token in value
                                .trim_matches(['[', ']'])
                                .split([',', ' '])
                                .map(|s| s.trim().trim_matches(['"', '\'', '#']))
                                .filter(|s| !s.is_empty())
                            {
                                if !filetags.iter().any(|existing| existing == token) {
                                    filetags.push(token.to_string());
                                }
                            }
                        }
                        "aliases" => {
                            for token in value
                                .trim_matches(['[', ']'])
                                .split(',')
                                .map(|s| s.trim().trim_matches(['"', '\'']))
                                .filter(|s| !s.is_empty())
                            {
                                if !aliases.iter().any(|existing| existing == token) {
                                    aliases.push(token.to_string());
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            start_line = end_idx + 1;
        }
    }

    let mut headings: Vec<Heading> = Vec::new();
    let mut links: Vec<OrgLink> = Vec::new();
    let mut checkboxes: Vec<CheckboxItem> = Vec::new();
    let mut src_blocks: Vec<SrcBlock> = Vec::new();
    let mut timestamps: Vec<OrgTimestamp> = Vec::new();
    let mut fold_regions: Vec<FoldRegion> = Vec::new();
    let mut math_spans: Vec<MathSpan> = Vec::new();

    let mut line_index = start_line;
    let inline_tag_re = markdown_inline_tag_regex();
    let md_link_re = markdown_link_regex();

    while line_index < lines.len() {
        let line = &lines[line_index];
        let text = line.text;
        let trimmed = text.trim();

        // Fenced code blocks
        if trimmed.starts_with("```") {
            let lang = trimmed.trim_start_matches('`').trim().to_string();
            if let Some(end_idx) = ((line_index + 1)..lines.len())
                .find(|&scan| lines[scan].text.trim().starts_with("```"))
            {
                let code_start = lines
                    .get(line_index + 1)
                    .map(|l| l.byte_start)
                    .unwrap_or(lines[end_idx].byte_start);
                let code_end = lines[end_idx].byte_start;
                src_blocks.push(SrcBlock {
                    name: None,
                    language: lang,
                    header_args: BabelHeaderArgs::default(),
                    code: content
                        .get(code_start..code_end)
                        .unwrap_or("")
                        .trim_end_matches(['\r', '\n'])
                        .to_string(),
                    header_line: line_index,
                    code_start_line: (line_index + 1).min(end_idx),
                    code_end_line: end_idx.saturating_sub(1),
                    end_line: end_idx,
                    code_byte_range: code_start..code_end,
                    block_byte_range: lines[line_index].byte_start..lines[end_idx].byte_end,
                    results_byte_range: None,
                });
                line_index = end_idx + 1;
                continue;
            }
        }

        // ATX Headings (# .. ######)
        if trimmed.starts_with('#') {
            let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
            if (1..=6).contains(&hashes)
                && trimmed.as_bytes().get(hashes).is_some_and(|&b| b == b' ')
            {
                let title = trimmed[hashes..].trim().to_string();
                if explicit_title.is_none() && hashes == 1 && !title.is_empty() {
                    explicit_title = Some(title.clone());
                }
                headings.push(Heading {
                    level: hashes,
                    line: line_index,
                    line_byte_range: line.byte_start..line.byte_end,
                    subtree_end_line: line_index,
                    subtree_end_byte: line.byte_end,
                    todo_state: None,
                    todo_is_done: false,
                    priority: None,
                    title: title.clone(),
                    raw_title: title,
                    tags: Vec::new(),
                    inherited_tags: filetags.clone(),
                    id: None,
                    properties: BTreeMap::new(),
                    properties_drawer_range: None,
                    scheduled: None,
                    deadline: None,
                    closed: None,
                    planning_line: None,
                    timestamps: Vec::new(),
                    progress_cookie: None,
                });
            }
        }

        if let Some(checkbox) = parse_checkbox_line(line) {
            checkboxes.push(checkbox);
        }

        // Wiki links & embeds
        extract_links_in_line(text, line_index, line.byte_start, &mut links);

        // Standard Markdown links [label](target)
        for captures in md_link_re.captures_iter(text) {
            let Some(full) = captures.get(0) else {
                continue;
            };
            let is_embed = captures
                .name("bang")
                .is_some_and(|m| m.as_str() == "!");
            let label = captures.name("label").map(|m| m.as_str().trim().to_string());
            let raw_target = captures
                .name("target")
                .map(|m| m.as_str().trim())
                .unwrap_or("");
            if raw_target.is_empty() {
                continue;
            }
            let (kind, target, anchor) = classify_markdown_target(raw_target, is_embed);
            links.push(OrgLink {
                kind,
                raw: full.as_str().to_string(),
                target,
                anchor,
                alias: label.filter(|s| !s.is_empty()),
                is_embed,
                line: line_index,
                column: full.start(),
                byte_range: (line.byte_start + full.start())..(line.byte_start + full.end()),
                context_line: text.trim().to_string(),
            });
        }

        // Inline #tags
        for captures in inline_tag_re.captures_iter(text) {
            if let Some(tag_match) = captures.name("tag") {
                let tag = tag_match.as_str().to_string();
                if !filetags.contains(&tag) {
                    filetags.push(tag);
                }
            }
        }

        let line_ts = extract_timestamps_in_line(text, line_index, line.byte_start);
        timestamps.extend(line_ts);
        extract_math_in_line(text, line_index, line.byte_start, &mut math_spans);
        line_index += 1;
    }

    let last_line_index = lines.len().saturating_sub(1);
    for index in 0..headings.len() {
        let level = headings[index].level;
        let mut subtree_end_line = last_line_index;
        for next in (index + 1)..headings.len() {
            if headings[next].level <= level {
                subtree_end_line = headings[next].line.saturating_sub(1);
                break;
            }
        }
        headings[index].subtree_end_line = subtree_end_line;
        headings[index].subtree_end_byte = lines
            .get(subtree_end_line)
            .map(|l| l.byte_end)
            .unwrap_or(content.len());
        if subtree_end_line > headings[index].line {
            fold_regions.push(FoldRegion {
                kind: FoldKind::Heading,
                start_line: headings[index].line,
                end_line: subtree_end_line,
                level,
                label: Some(headings[index].title.clone()),
            });
        }
    }

    let title = explicit_title
        .clone()
        .or_else(|| {
            path.file_stem()
                .and_then(|stem| stem.to_str())
                .map(|stem| stem.to_string())
        })
        .unwrap_or_else(|| "Untitled".to_string());

    OrgDocument {
        path: path.to_path_buf(),
        format: NoteFormat::Markdown,
        title,
        explicit_title,
        author,
        date,
        bibliography: None,
        aliases,
        filetags,
        todo_keywords: TodoKeywords::default(),
        file_id,
        file_properties,
        file_properties_range: None,
        headings,
        links,
        checkboxes,
        tables: Vec::new(),
        src_blocks,
        timestamps,
        fold_regions,
        math_spans,
        raw_text: content.to_string(),
    }
}

fn parse_org_heading(line: &LineSpan<'_>, todo_keywords: &TodoKeywords) -> Option<Heading> {
    let text = line.text;
    let stars = text.bytes().take_while(|&b| b == b'*').count();
    if stars == 0 || text.as_bytes().get(stars) != Some(&b' ') {
        return None;
    }

    let rest = text[stars + 1..].trim_end();
    let (body_without_tags, tags) = extract_heading_tags(rest);
    let mut cursor = body_without_tags.trim_start();

    let mut todo_state = None;
    let mut todo_is_done = false;
    if let Some(first_word) = cursor.split_whitespace().next()
        && let Some(is_done) = todo_keywords.classify(first_word)
    {
        todo_state = Some(first_word.to_string());
        todo_is_done = is_done;
        cursor = cursor[first_word.len()..].trim_start();
    }

    let mut priority = None;
    if cursor.len() >= 4
        && cursor.starts_with("[#")
        && cursor.as_bytes().get(3) == Some(&b']')
        && cursor
            .as_bytes()
            .get(2)
            .is_some_and(|b| b.is_ascii_alphabetic())
    {
        priority = Some(cursor.as_bytes()[2] as char);
        cursor = cursor[4..].trim_start();
    }

    let raw_title = cursor.trim().to_string();
    let progress_cookie = find_progress_cookie(text, line.byte_start);
    let title = strip_progress_cookie_text(&raw_title);

    Some(Heading {
        level: stars,
        line: line.index,
        line_byte_range: line.byte_start..line.byte_end,
        subtree_end_line: line.index,
        subtree_end_byte: line.byte_end,
        todo_state,
        todo_is_done,
        priority,
        title,
        raw_title,
        tags,
        inherited_tags: Vec::new(),
        id: None,
        properties: BTreeMap::new(),
        properties_drawer_range: None,
        scheduled: None,
        deadline: None,
        closed: None,
        planning_line: None,
        timestamps: Vec::new(),
        progress_cookie,
    })
}

fn extract_heading_tags(text: &str) -> (&str, Vec<String>) {
    let trimmed = text.trim_end();
    if !trimmed.ends_with(':') {
        return (trimmed, Vec::new());
    }
    let Some(last_ws) = trimmed.rfind(|ch: char| ch.is_whitespace()) else {
        if trimmed.starts_with(':') && trimmed.len() > 2 {
            let tags = parse_tag_tokens(trimmed);
            if !tags.is_empty() {
                return ("", tags);
            }
        }
        return (trimmed, Vec::new());
    };
    let candidate = &trimmed[last_ws + 1..];
    if !candidate.starts_with(':') || candidate.len() < 3 {
        return (trimmed, Vec::new());
    }
    let tags = parse_tag_tokens(candidate);
    if tags.is_empty() {
        (trimmed, Vec::new())
    } else {
        (trimmed[..last_ws].trim_end(), tags)
    }
}

fn parse_tag_tokens(raw: &str) -> Vec<String> {
    let mut tags = Vec::new();
    for segment in raw.split(':') {
        let candidate = segment.trim();
        if !candidate.is_empty()
            && candidate
                .chars()
                .all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '@' | '#' | '%' | '-' | '/'))
        {
            if !tags.iter().any(|t| t == candidate) {
                tags.push(candidate.to_string());
            }
        }
    }
    tags
}

fn parse_roam_aliases(raw: &str) -> Vec<String> {
    let mut aliases = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for ch in raw.chars() {
        match ch {
            '"' => {
                if in_quotes {
                    let trimmed = current.trim();
                    if !trimmed.is_empty() {
                        aliases.push(trimmed.to_string());
                    }
                    current.clear();
                    in_quotes = false;
                } else {
                    if !current.trim().is_empty() {
                        aliases.push(current.trim().to_string());
                        current.clear();
                    }
                    in_quotes = true;
                }
            }
            c if c.is_whitespace() && !in_quotes => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    aliases.push(trimmed.to_string());
                }
                current.clear();
            }
            c => current.push(c),
        }
    }
    let trimmed = current.trim();
    if !trimmed.is_empty() {
        aliases.push(trimmed.to_string());
    }
    aliases
}

fn parse_todo_directive(raw: &str) -> Option<TodoKeywords> {
    let mut active = Vec::new();
    let mut done = Vec::new();
    let mut in_done = false;
    for token in raw.split_whitespace() {
        if token == "|" {
            in_done = true;
            continue;
        }
        // Strip Emacs fast-selection / logging suffixes like TODO(t) or DONE(d!)
        let keyword = token.split('(').next().unwrap_or(token).trim();
        if keyword.is_empty() {
            continue;
        }
        if in_done {
            done.push(keyword.to_string());
        } else {
            active.push(keyword.to_string());
        }
    }
    if active.is_empty() && done.is_empty() {
        return None;
    }
    if done.is_empty() && active.len() >= 2 {
        if let Some(last) = active.pop() {
            done.push(last);
        }
    }
    Some(TodoKeywords { active, done })
}

fn is_planning_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("SCHEDULED:")
        || trimmed.starts_with("DEADLINE:")
        || trimmed.starts_with("CLOSED:")
}

fn assign_planning_timestamps(
    line: &str,
    line_byte_start: usize,
    timestamps: &[OrgTimestamp],
    heading: &mut Heading,
) {
    for ts in timestamps {
        let rel_start = ts.byte_range.start.saturating_sub(line_byte_start);
        let prefix = line.get(..rel_start).unwrap_or("").trim_end();
        if prefix.ends_with("SCHEDULED:") {
            heading.scheduled = Some(ts.clone());
        } else if prefix.ends_with("DEADLINE:") {
            heading.deadline = Some(ts.clone());
        } else if prefix.ends_with("CLOSED:") {
            heading.closed = Some(ts.clone());
        }
    }
}

fn is_drawer_start(trimmed: &str) -> bool {
    trimmed.len() >= 3
        && trimmed.starts_with(':')
        && trimmed.ends_with(':')
        && !trimmed.eq_ignore_ascii_case(":END:")
        && trimmed[1..trimmed.len() - 1]
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn parse_drawer(
    lines: &[LineSpan<'_>],
    start_line: usize,
) -> Option<(usize, BTreeMap<String, String>, Range<usize>)> {
    let mut properties = BTreeMap::new();
    for scan in (start_line + 1)..lines.len() {
        let trimmed = lines[scan].text.trim();
        if trimmed.eq_ignore_ascii_case(":END:") {
            let range = lines[start_line].byte_start..lines[scan].byte_end;
            return Some((scan, properties, range));
        }
        if let Some(rest) = trimmed.strip_prefix(':')
            && let Some((key, value)) = rest.split_once(':')
        {
            let clean_key = key.trim().to_ascii_uppercase();
            if !clean_key.is_empty() {
                properties.insert(clean_key, value.trim().to_string());
            }
        }
    }
    None
}

fn parse_babel_header(raw: &str) -> (String, BabelHeaderArgs) {
    let mut tokens = raw.split_whitespace();
    let language = tokens.next().unwrap_or("text").to_string();
    let mut args = BabelHeaderArgs::default();
    let remaining: Vec<&str> = tokens.collect();

    let mut index = 0usize;
    while index < remaining.len() {
        let token = remaining[index];
        if let Some(flag) = token.strip_prefix(':') {
            let flag_lower = flag.to_ascii_lowercase();
            let mut values = Vec::new();
            index += 1;
            while index < remaining.len() && !remaining[index].starts_with(':') {
                values.push(remaining[index]);
                index += 1;
            }
            let joined = values.join(" ");
            match flag_lower.as_str() {
                "session" => {
                    args.session = Some(if joined.is_empty() {
                        "default".to_string()
                    } else {
                        joined
                    });
                }
                "results" => {
                    args.results = values.into_iter().map(|s| s.to_ascii_lowercase()).collect();
                }
                "file" => {
                    if !joined.is_empty() {
                        args.file = Some(joined);
                    }
                }
                "tangle" => {
                    if !joined.is_empty() {
                        args.tangle = Some(joined);
                    }
                }
                "mkdirp" => {
                    args.mkdirp = matches!(joined.to_ascii_lowercase().as_str(), "yes" | "true" | "t");
                }
                "noweb" => {
                    args.noweb = matches!(joined.to_ascii_lowercase().as_str(), "yes" | "true" | "t" | "tangle");
                }
                "exports" => {
                    if !joined.is_empty() {
                        args.exports = Some(joined);
                    }
                }
                "dir" => {
                    if !joined.is_empty() {
                        args.dir = Some(joined);
                    }
                }
                "var" => {
                    for entry in values {
                        if let Some((var_name, var_val)) = entry.split_once('=') {
                            args.vars
                                .insert(var_name.to_string(), var_val.trim_matches('"').to_string());
                        }
                    }
                }
                other => {
                    args.extra.insert(other.to_string(), joined);
                }
            }
        } else {
            index += 1;
        }
    }

    (language, args)
}

fn detect_following_results(lines: &[LineSpan<'_>], start_line: usize) -> Option<Range<usize>> {
    let mut scan = start_line;
    while scan < lines.len() && lines[scan].text.trim().is_empty() {
        scan += 1;
    }
    let header = lines.get(scan)?;
    if strip_prefix_ignore_ascii_case(header.text.trim(), "#+RESULTS:").is_none() {
        return None;
    }
    let results_start = header.byte_start;
    let mut end_line = scan;
    let mut cursor = scan + 1;

    if let Some(first_body) = lines.get(cursor) {
        let trimmed = first_body.text.trim();
        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+BEGIN_") {
            let block_type = rest.split_whitespace().next().unwrap_or("").to_uppercase();
            let end_marker = format!("#+END_{block_type}");
            while cursor < lines.len() {
                end_line = cursor;
                if strip_prefix_ignore_ascii_case(lines[cursor].text.trim(), &end_marker).is_some() {
                    break;
                }
                cursor += 1;
            }
        } else {
            while cursor < lines.len() {
                let line_trimmed = lines[cursor].text.trim();
                if line_trimmed.starts_with(':')
                    || line_trimmed.starts_with('|')
                    || line_trimmed.starts_with("[[")
                {
                    end_line = cursor;
                    cursor += 1;
                } else {
                    break;
                }
            }
        }
    }

    Some(results_start..lines[end_line].byte_end)
}

fn parse_table_row(trimmed_row: &str) -> TableRow {
    let inner = trimmed_row.trim_matches('|');
    if !inner.is_empty() && inner.chars().all(|ch| matches!(ch, '-' | '+' | '=' | ' ')) {
        return TableRow::Hline;
    }
    let mut cells: Vec<String> = trimmed_row
        .trim_start_matches('|')
        .trim_end_matches('|')
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect();
    if cells.is_empty() {
        cells.push(String::new());
    }
    TableRow::Cells(cells)
}

fn parse_checkbox_line(line: &LineSpan<'_>) -> Option<CheckboxItem> {
    let text = line.text;
    let indent = text.len() - text.trim_start().len();
    let rest = &text[indent..];
    let (bullet, after_bullet) = if let Some(after) = rest.strip_prefix("- ") {
        ("-".to_string(), after)
    } else if let Some(after) = rest.strip_prefix("+ ") {
        ("+".to_string(), after)
    } else if let Some(after) = rest.strip_prefix("* ") && indent > 0 {
        ("*".to_string(), after)
    } else {
        let digits_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits_len > 0
            && rest.as_bytes().get(digits_len).is_some_and(|&b| b == b'.' || b == b')')
            && rest.as_bytes().get(digits_len + 1) == Some(&b' ')
        {
            (
                rest[..=digits_len].to_string(),
                &rest[digits_len + 2..],
            )
        } else {
            return None;
        }
    };

    let state = if after_bullet.starts_with("[ ]") {
        CheckboxState::Unchecked
    } else if after_bullet.starts_with("[X]") || after_bullet.starts_with("[x]") {
        CheckboxState::Checked
    } else if after_bullet.starts_with("[-]") {
        CheckboxState::Partial
    } else {
        return None;
    };

    let bracket_offset = text.len() - after_bullet.len();
    let item_text = after_bullet.get(3..).unwrap_or("").trim().to_string();

    Some(CheckboxItem {
        line: line.index,
        indent,
        bullet,
        state,
        text: item_text,
        bracket_byte_range: (line.byte_start + bracket_offset)
            ..(line.byte_start + bracket_offset + 3),
        line_byte_range: line.byte_start..line.byte_end,
    })
}

fn progress_cookie_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"\[([0-9]*/[0-9]*|[0-9]*%)\]").expect("cookie regex")
    })
}

pub(crate) fn find_progress_cookie(line: &str, line_byte_start: usize) -> Option<ProgressCookie> {
    let m = progress_cookie_regex().find(line)?;
    let kind = if m.as_str().contains('%') {
        ProgressCookieKind::Percent
    } else {
        ProgressCookieKind::Fraction
    };
    Some(ProgressCookie {
        kind,
        byte_range: (line_byte_start + m.start())..(line_byte_start + m.end()),
    })
}

fn strip_progress_cookie_text(title: &str) -> String {
    progress_cookie_regex()
        .replace_all(title, "")
        .trim()
        .to_string()
}

fn org_link_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?P<bang>!?)\[\[(?P<target>[^\[\]]+?)\](?:\[(?P<desc>[^\[\]]*?)\])?\]")
            .expect("org link regex")
    })
}

fn extract_links_in_line(
    line_text: &str,
    line_index: usize,
    line_byte_start: usize,
    out: &mut Vec<OrgLink>,
) {
    for captures in org_link_regex().captures_iter(line_text) {
        let Some(full) = captures.get(0) else {
            continue;
        };
        let is_embed = captures
            .name("bang")
            .is_some_and(|m| m.as_str() == "!");
        let raw_target = captures
            .name("target")
            .map(|m| m.as_str().trim())
            .unwrap_or("");
        if raw_target.is_empty() {
            continue;
        }
        let explicit_desc = captures
            .name("desc")
            .map(|m| m.as_str().trim().to_string())
            .filter(|s| !s.is_empty());

        let (kind, target, anchor, alias) =
            parse_org_or_wiki_target(raw_target, explicit_desc, is_embed);

        out.push(OrgLink {
            kind,
            raw: full.as_str().to_string(),
            target,
            anchor,
            alias,
            is_embed,
            line: line_index,
            column: full.start(),
            byte_range: (line_byte_start + full.start())..(line_byte_start + full.end()),
            context_line: line_text.trim().to_string(),
        });
    }
}

fn parse_org_or_wiki_target(
    raw_target: &str,
    explicit_desc: Option<String>,
    is_embed: bool,
) -> (LinkKind, String, Option<String>, Option<String>) {
    if let Some(id_val) = strip_prefix_ignore_ascii_case(raw_target, "id:") {
        return (
            LinkKind::Id,
            id_val.trim().to_string(),
            None,
            explicit_desc,
        );
    }

    if raw_target.starts_with("http://")
        || raw_target.starts_with("https://")
        || raw_target.starts_with("mailto:")
    {
        return (
            LinkKind::Url,
            raw_target.to_string(),
            None,
            explicit_desc,
        );
    }

    if let Some(file_rest) = strip_prefix_ignore_ascii_case(raw_target, "file:") {
        let (path_part, anchor) = split_target_anchor(file_rest);
        let kind = if is_embed {
            LinkKind::Embed
        } else {
            LinkKind::File
        };
        return (kind, path_part, anchor, explicit_desc);
    }

    if let Some(heading_target) = raw_target.strip_prefix('*') {
        return (
            LinkKind::Heading,
            heading_target.trim().to_string(),
            None,
            explicit_desc,
        );
    }

    // Obsidian wiki-link syntax: [[Target#Heading|Alias]] or ![[file.png]]
    let (before_pipe, pipe_alias) = match raw_target.split_once('|') {
        Some((left, right)) => (left.trim(), Some(right.trim().to_string())),
        None => (raw_target, None),
    };
    let alias = explicit_desc.or(pipe_alias);
    let (target, anchor) = split_target_anchor(before_pipe);
    let kind = if is_embed {
        LinkKind::Embed
    } else {
        LinkKind::Wiki
    };
    (kind, target, anchor, alias)
}

fn classify_markdown_target(
    raw_target: &str,
    is_embed: bool,
) -> (LinkKind, String, Option<String>) {
    if raw_target.starts_with("http://")
        || raw_target.starts_with("https://")
        || raw_target.starts_with("mailto:")
    {
        return (LinkKind::Url, raw_target.to_string(), None);
    }
    let (target, anchor) = split_target_anchor(raw_target);
    let kind = if is_embed {
        LinkKind::Embed
    } else if target.is_empty() && anchor.is_some() {
        LinkKind::Heading
    } else {
        LinkKind::File
    };
    (kind, target, anchor)
}

fn split_target_anchor(input: &str) -> (String, Option<String>) {
    if let Some((left, right)) = input.split_once("::") {
        return (
            left.trim().to_string(),
            Some(right.trim().trim_start_matches('*').to_string()),
        );
    }
    if let Some((left, right)) = input.split_once('#') {
        return (left.trim().to_string(), Some(right.trim().to_string()));
    }
    (input.trim().to_string(), None)
}

fn markdown_link_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?P<bang>!?)\[(?P<label>[^\[\]]*)\]\((?P<target>[^) \t\r\n]+)\)")
            .expect("markdown link regex")
    })
}

fn markdown_inline_tag_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(r"(?:^|[ \t])#(?P<tag>[A-Za-z][A-Za-z0-9_/-]*)").expect("md tag regex")
    })
}

fn inline_math_regex() -> &'static Regex {
    static REGEX: OnceLock<Regex> = OnceLock::new();
    REGEX.get_or_init(|| {
        Regex::new(
            r"(?P<display_dollar>\$\$(?P<dd>[^$]+?)\$\$)|(?P<display_bracket>\\\[(?P<db>.+?)\\\])|(?P<inline_paren>\\\((?P<ip>.+?)\\\))|(?P<inline_dollar>\$(?P<id>[^ \t\r\n$][^$]*?[^ \t\r\n$]|[^ \t\r\n$])\$)",
        )
        .expect("math regex")
    })
}

fn extract_math_in_line(
    line_text: &str,
    line_index: usize,
    line_byte_start: usize,
    out: &mut Vec<MathSpan>,
) {
    for captures in inline_math_regex().captures_iter(line_text) {
        let Some(full) = captures.get(0) else {
            continue;
        };
        let (display, content) = if let Some(m) = captures.name("dd") {
            (true, m.as_str().trim())
        } else if let Some(m) = captures.name("db") {
            (true, m.as_str().trim())
        } else if let Some(m) = captures.name("ip") {
            (false, m.as_str().trim())
        } else if let Some(m) = captures.name("id") {
            (false, m.as_str().trim())
        } else {
            continue;
        };
        if !content.is_empty() {
            out.push(MathSpan {
                display,
                content: content.to_string(),
                byte_range: (line_byte_start + full.start())..(line_byte_start + full.end()),
                line: line_index,
            });
        }
    }
}

pub(crate) fn strip_prefix_ignore_ascii_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() {
        return None;
    }
    let head = input.get(..prefix.len())?;
    if head.eq_ignore_ascii_case(prefix) {
        input.get(prefix.len()..)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rich_org_document() {
        let content = r#":PROPERTIES:
:ID: file-uuid-1
:ROAM_ALIASES: "Org Note" Alias2
:END:
#+TITLE: Research Hub
#+FILETAGS: :science:notes:
#+TODO: TODO NEXT | DONE CANCELLED

* TODO [#A] Run experiment [1/2] :ml:bench:
SCHEDULED: <2026-12-24 Thu> DEADLINE: <2026-12-28 Mon +1w>
:PROPERTIES:
:ID: heading-uuid-1
:END:
See [[id:other-uuid][Other Note]] and [[Methods#Setup|Method Setup]] and ![[plot.png]].
- [X] Load dataset
- [ ] Train model

#+NAME: train_step
#+BEGIN_SRC python :session ml :var lr=0.01 :results output :tangle train.py
print("hello", lr)
#+END_SRC

#+RESULTS:
: hello 0.01

| Metric | Value |
|--------+-------|
| Loss   | 0.12  |

Inline math $E = mc^2$ and display $$\sum_{i=1}^n x_i$$.
"#;
        let doc = parse_org_note(Path::new("hub.org"), content);
        assert_eq!(doc.title, "Research Hub");
        assert_eq!(doc.file_id.as_deref(), Some("file-uuid-1"));
        assert_eq!(doc.aliases, vec!["Org Note", "Alias2"]);
        assert_eq!(doc.filetags, vec!["science", "notes"]);
        assert_eq!(doc.headings.len(), 1);
        let heading = &doc.headings[0];
        assert_eq!(heading.todo_state.as_deref(), Some("TODO"));
        assert_eq!(heading.priority, Some('A'));
        assert_eq!(heading.title, "Run experiment");
        assert_eq!(heading.tags, vec!["ml", "bench"]);
        assert_eq!(heading.inherited_tags, vec!["science", "notes", "ml", "bench"]);
        assert_eq!(heading.id.as_deref(), Some("heading-uuid-1"));
        assert!(heading.scheduled.is_some());
        assert!(heading.deadline.is_some());
        assert_eq!(doc.checkboxes.len(), 2);
        assert_eq!(doc.links.len(), 3);
        assert_eq!(doc.src_blocks.len(), 1);
        assert_eq!(doc.src_blocks[0].name.as_deref(), Some("train_step"));
        assert_eq!(doc.src_blocks[0].header_args.session.as_deref(), Some("ml"));
        assert_eq!(doc.src_blocks[0].header_args.tangle.as_deref(), Some("train.py"));
        assert!(doc.src_blocks[0].results_byte_range.is_some());
        assert_eq!(doc.tables.len(), 1);
        assert_eq!(doc.math_spans.len(), 2);
    }

    #[test]
    fn parses_hybrid_markdown_note() {
        let content = r#"---
title: Obsidian Migration
id: md-123
aliases: [ObsNote, Migration]
tags: [pkm, markdown]
---

# Overview

Links to [[Research Hub]] and [[id:heading-uuid-1][Experiment]] and ![[paper.pdf#page=2]].
Also #workflow tag.
- [ ] Port daily notes
"#;
        let doc = parse_markdown_note(Path::new("migration.md"), content);
        assert_eq!(doc.format, NoteFormat::Markdown);
        assert_eq!(doc.title, "Obsidian Migration");
        assert_eq!(doc.file_id.as_deref(), Some("md-123"));
        assert_eq!(doc.aliases, vec!["ObsNote", "Migration"]);
        assert!(doc.filetags.contains(&"pkm".to_string()));
        assert!(doc.filetags.contains(&"workflow".to_string()));
        assert_eq!(doc.links.len(), 3);
        assert_eq!(doc.checkboxes.len(), 1);
    }
}
