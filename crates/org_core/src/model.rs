use std::collections::BTreeMap;
use std::ops::Range;
use std::path::PathBuf;

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum NoteFormat {
    Org,
    Markdown,
}

impl NoteFormat {
    pub fn from_path(path: &std::path::Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "org" | "org_archive" => Some(Self::Org),
            "md" | "markdown" => Some(Self::Markdown),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoKeywords {
    pub active: Vec<String>,
    pub done: Vec<String>,
}

impl Default for TodoKeywords {
    fn default() -> Self {
        Self {
            active: vec![
                "TODO".to_string(),
                "NEXT".to_string(),
                "WAITING".to_string(),
            ],
            done: vec!["DONE".to_string(), "CANCELLED".to_string()],
        }
    }
}

impl TodoKeywords {
    pub fn all(&self) -> impl Iterator<Item = (&str, bool)> {
        self.active
            .iter()
            .map(|keyword| (keyword.as_str(), false))
            .chain(self.done.iter().map(|keyword| (keyword.as_str(), true)))
    }

    pub fn classify(&self, word: &str) -> Option<bool> {
        if self.active.iter().any(|keyword| keyword == word) {
            Some(false)
        } else if self.done.iter().any(|keyword| keyword == word) {
            Some(true)
        } else {
            None
        }
    }

    pub fn next_state(&self, current: Option<&str>) -> Option<(String, bool)> {
        let sequence: Vec<(&str, bool)> = self.all().collect();
        if sequence.is_empty() {
            return None;
        }
        match current {
            None => sequence
                .first()
                .map(|(keyword, is_done)| ((*keyword).to_string(), *is_done)),
            Some(current_keyword) => {
                let index = sequence
                    .iter()
                    .position(|(keyword, _)| *keyword == current_keyword);
                match index {
                    Some(position) if position + 1 < sequence.len() => {
                        let (keyword, is_done) = sequence[position + 1];
                        Some((keyword.to_string(), is_done))
                    }
                    Some(_) => None,
                    None => sequence
                        .first()
                        .map(|(keyword, is_done)| ((*keyword).to_string(), *is_done)),
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepeaterKind {
    Cumulative, // +
    CatchUp,    // ++
    Restart,    // .+
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TimeUnit {
    Hour,
    Day,
    Week,
    Month,
    Year,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repeater {
    pub kind: RepeaterKind,
    pub count: u32,
    pub unit: TimeUnit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WarningDelay {
    pub count: u32,
    pub unit: TimeUnit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgTimestamp {
    pub active: bool,
    pub date: NaiveDate,
    pub time: Option<(u8, u8)>,
    pub end_time: Option<(u8, u8)>,
    pub repeater: Option<Repeater>,
    pub warning: Option<WarningDelay>,
    pub raw: String,
    pub byte_range: Range<usize>,
    pub line: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlanningKind {
    Scheduled,
    Deadline,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CheckboxState {
    Unchecked,
    Checked,
    Partial,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckboxItem {
    pub line: usize,
    pub indent: usize,
    pub bullet: String,
    pub state: CheckboxState,
    pub text: String,
    pub bracket_byte_range: Range<usize>,
    pub line_byte_range: Range<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProgressCookieKind {
    Fraction,
    Percent,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressCookie {
    pub kind: ProgressCookieKind,
    pub byte_range: Range<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heading {
    pub level: usize,
    pub line: usize,
    pub line_byte_range: Range<usize>,
    pub subtree_end_line: usize,
    pub subtree_end_byte: usize,
    pub todo_state: Option<String>,
    pub todo_is_done: bool,
    pub priority: Option<char>,
    pub title: String,
    pub raw_title: String,
    pub tags: Vec<String>,
    pub inherited_tags: Vec<String>,
    pub id: Option<String>,
    pub properties: BTreeMap<String, String>,
    pub properties_drawer_range: Option<Range<usize>>,
    pub scheduled: Option<OrgTimestamp>,
    pub deadline: Option<OrgTimestamp>,
    pub closed: Option<OrgTimestamp>,
    pub planning_line: Option<usize>,
    pub timestamps: Vec<OrgTimestamp>,
    pub progress_cookie: Option<ProgressCookie>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LinkKind {
    Id,
    Wiki,
    File,
    Heading,
    Url,
    Embed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgLink {
    pub kind: LinkKind,
    pub raw: String,
    pub target: String,
    pub anchor: Option<String>,
    pub alias: Option<String>,
    pub is_embed: bool,
    pub line: usize,
    pub column: usize,
    pub byte_range: Range<usize>,
    pub context_line: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableRow {
    Hline,
    Cells(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgTable {
    pub start_line: usize,
    pub end_line: usize,
    pub byte_range: Range<usize>,
    pub indent: String,
    pub rows: Vec<TableRow>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BabelHeaderArgs {
    pub session: Option<String>,
    pub results: Vec<String>,
    pub file: Option<String>,
    pub tangle: Option<String>,
    pub mkdirp: bool,
    pub noweb: bool,
    pub exports: Option<String>,
    pub dir: Option<String>,
    pub vars: BTreeMap<String, String>,
    pub extra: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SrcBlock {
    pub name: Option<String>,
    pub language: String,
    pub header_args: BabelHeaderArgs,
    pub code: String,
    pub header_line: usize,
    pub code_start_line: usize,
    pub code_end_line: usize,
    pub end_line: usize,
    pub code_byte_range: Range<usize>,
    pub block_byte_range: Range<usize>,
    pub results_byte_range: Option<Range<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FoldKind {
    Heading,
    PropertyDrawer,
    Drawer,
    Block,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FoldRegion {
    pub kind: FoldKind,
    pub start_line: usize,
    pub end_line: usize,
    pub level: usize,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MathSpan {
    pub display: bool,
    pub content: String,
    pub byte_range: Range<usize>,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrgDocument {
    pub path: PathBuf,
    pub format: NoteFormat,
    pub title: String,
    pub explicit_title: Option<String>,
    pub author: Option<String>,
    pub date: Option<String>,
    pub bibliography: Option<String>,
    pub aliases: Vec<String>,
    pub filetags: Vec<String>,
    pub todo_keywords: TodoKeywords,
    pub file_id: Option<String>,
    pub file_properties: BTreeMap<String, String>,
    pub file_properties_range: Option<Range<usize>>,
    pub headings: Vec<Heading>,
    pub links: Vec<OrgLink>,
    pub checkboxes: Vec<CheckboxItem>,
    pub tables: Vec<OrgTable>,
    pub src_blocks: Vec<SrcBlock>,
    pub timestamps: Vec<OrgTimestamp>,
    pub fold_regions: Vec<FoldRegion>,
    pub math_spans: Vec<MathSpan>,
    pub raw_text: String,
}

impl OrgDocument {
    pub fn heading_at_line(&self, line: usize) -> Option<&Heading> {
        self.headings
            .iter()
            .rfind(|heading| heading.line <= line && line <= heading.subtree_end_line)
    }

    pub fn exact_heading_at_line(&self, line: usize) -> Option<&Heading> {
        self.headings.iter().find(|heading| heading.line == line)
    }

    pub fn link_at_offset(&self, byte_offset: usize) -> Option<&OrgLink> {
        self.links
            .iter()
            .find(|link| link.byte_range.start <= byte_offset && byte_offset <= link.byte_range.end)
    }

    pub fn src_block_at_line(&self, line: usize) -> Option<&SrcBlock> {
        self.src_blocks
            .iter()
            .find(|block| block.header_line <= line && line <= block.end_line)
    }

    pub fn table_at_line(&self, line: usize) -> Option<&OrgTable> {
        self.tables
            .iter()
            .find(|table| table.start_line <= line && line <= table.end_line)
    }

    pub fn all_tags(&self) -> Vec<String> {
        let mut tags = self.filetags.clone();
        for heading in &self.headings {
            for tag in &heading.tags {
                if !tags.contains(tag) {
                    tags.push(tag.clone());
                }
            }
        }
        tags.sort();
        tags
    }
}
