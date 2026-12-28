use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SCHEMA_VERSION: &str = "1.0";

fn default_schema_version() -> String {
    SCHEMA_VERSION.to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimEvidenceLedger {
    pub schema_version: String,
    pub paper_id: String,
    pub paper_title: String,
    pub manuscript_root: String,
    pub generated_at: String,
    pub auditor_model: String,
    #[serde(default)]
    pub verifier_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_report: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    pub claims: Vec<ClaimEntry>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimEntry {
    pub claim_id: String,
    pub manuscript: ManuscriptRef,
    pub citation: CitationRef,
    pub evidence: EvidenceRef,
    pub audit: AuditAssessment,
    #[serde(default)]
    pub cross_model_check: CrossModelCheck,
    #[serde(default)]
    pub human_review: HumanReview,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManuscriptRef {
    pub file: String,
    pub line: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_end: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    pub quote: String,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ManuscriptRef {
    pub fn line_label(&self) -> String {
        match self.line_end {
            Some(end) if end > self.line => format!("{}:{}-{}", self.file, self.line, end),
            _ => format!("{}:{}", self.file, self.line),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CitationYear {
    Number(i64),
    Text(String),
}

impl fmt::Display for CitationYear {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Number(year) => write!(formatter, "{year}"),
            Self::Text(text) => formatter.write_str(text),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CitationRef {
    pub bib_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authors: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<CitationYear>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub doi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_pdf: Option<String>,
    pub source_access: SourceAccess,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CitationRef {
    pub fn primary_source_url(&self) -> Option<String> {
        if let Some(url) = self.url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            return Some(url.to_string());
        }
        let doi = self.doi.as_deref().map(str::trim).filter(|s| !s.is_empty())?;
        if doi.starts_with("http://") || doi.starts_with("https://") {
            return Some(doi.to_string());
        }
        let stripped = doi
            .strip_prefix("doi:")
            .or_else(|| doi.strip_prefix("DOI:"))
            .unwrap_or(doi)
            .trim();
        if stripped.is_empty() {
            None
        } else {
            Some(format!("https://doi.org/{stripped}"))
        }
    }

    pub fn display_metadata(&self) -> Option<String> {
        let mut parts = Vec::new();
        if let Some(authors) = self
            .authors
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(authors.to_string());
        }
        if let Some(year) = &self.year {
            let year_text = year.to_string();
            if !year_text.trim().is_empty() {
                parts.push(format!("({year_text})"));
            }
        }
        if let Some(title) = self
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            parts.push(title.to_string());
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" - "))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceAccess {
    FullText,
    AcceptedMs,
    Preprint,
    AbstractOnly,
    Paywalled,
    ComputedLocal,
}

impl SourceAccess {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::FullText => "full_text",
            Self::AcceptedMs => "accepted_ms",
            Self::Preprint => "preprint",
            Self::AbstractOnly => "abstract_only",
            Self::Paywalled => "paywalled",
            Self::ComputedLocal => "computed_local",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::FullText => "Full Text",
            Self::AcceptedMs => "Accepted MS",
            Self::Preprint => "Preprint",
            Self::AbstractOnly => "Abstract Only",
            Self::Paywalled => "Paywalled",
            Self::ComputedLocal => "Computed Local",
        }
    }

    pub fn is_restricted(self) -> bool {
        matches!(self, Self::AbstractOnly | Self::Paywalled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRef {
    pub verbatim_quote: String,
    pub locator: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table_or_fig: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Verdict {
    Verified,
    Partial,
    Incorrect,
    Paywalled,
    NeedsCheck,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "VERIFIED",
            Self::Partial => "PARTIAL",
            Self::Incorrect => "INCORRECT",
            Self::Paywalled => "PAYWALLED",
            Self::NeedsCheck => "NEEDS_CHECK",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    None,
    Low,
    Medium,
    High,
    Critical,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Critical => "critical",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditAssessment {
    pub verdict: Verdict,
    pub severity: Severity,
    pub rationale: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposed_fix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manuscript_diff: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum CrossModelVerdict {
    Verified,
    Partial,
    Incorrect,
    Paywalled,
    NeedsCheck,
    Agree,
    Disagree,
}

impl CrossModelVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "VERIFIED",
            Self::Partial => "PARTIAL",
            Self::Incorrect => "INCORRECT",
            Self::Paywalled => "PAYWALLED",
            Self::NeedsCheck => "NEEDS_CHECK",
            Self::Agree => "AGREE",
            Self::Disagree => "DISAGREE",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossModelCheck {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdict: Option<CrossModelVerdict>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl CrossModelCheck {
    pub fn has_content(&self) -> bool {
        self.model
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
            || self.verdict.is_some()
            || self
                .notes
                .as_deref()
                .is_some_and(|text| !text.trim().is_empty())
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HumanStatus {
    #[default]
    Pending,
    Approved,
    Rejected,
    NeedsFollowup,
}

impl HumanStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::NeedsFollowup => "needs_followup",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Approved => "Approved",
            Self::Rejected => "Rejected",
            Self::NeedsFollowup => "Needs Follow-up",
        }
    }

    pub fn is_reviewed(self) -> bool {
        self != Self::Pending
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanReview {
    #[serde(default)]
    pub status: HumanStatus,
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub reviewed_at: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewSidecarFile {
    #[serde(default = "default_schema_version")]
    pub schema_version: String,
    #[serde(default)]
    pub paper_id: String,
    #[serde(default)]
    pub ledger_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub reviews: BTreeMap<String, HumanReview>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl Default for ReviewSidecarFile {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION.to_string(),
            paper_id: String::new(),
            ledger_file: String::new(),
            updated_at: None,
            reviews: BTreeMap::new(),
            extra: BTreeMap::new(),
        }
    }
}
