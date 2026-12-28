use std::collections::{BTreeMap, HashMap};

use crate::model::{ClaimEntry, ClaimEvidenceLedger, SCHEMA_VERSION, SourceAccess, Verdict};

const PLACEHOLDER_STRINGS: &[&str] = &["", "-", "--", "n/a", "na", "none", "null", "tbd"];

pub fn is_meaningful_text(value: &str) -> bool {
    let normalized = value.trim().to_ascii_lowercase();
    !PLACEHOLDER_STRINGS.contains(&normalized.as_str())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ValidationRule {
    SchemaVersion,
    DuplicateClaimId,
    InvalidManuscriptLine,
    InvalidLineRange,
    MissingLocator,
    MissingVerbatimQuote,
    UnverifiedSourceAccess,
}

impl ValidationRule {
    pub fn code(self) -> &'static str {
        match self {
            Self::SchemaVersion => "schema.version",
            Self::DuplicateClaimId => "semantic.duplicate_claim_id",
            Self::InvalidManuscriptLine => "schema.type",
            Self::InvalidLineRange => "semantic.line_range",
            Self::MissingLocator => "semantic.missing_locator",
            Self::MissingVerbatimQuote => "semantic.missing_verbatim_quote",
            Self::UnverifiedSourceAccess => "semantic.unverified_source_access",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationIssue {
    pub rule: ValidationRule,
    pub claim_id: Option<String>,
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimValidation {
    pub has_quote: bool,
    pub has_locator: bool,
    pub quote_missing: bool,
    pub paywalled_verified: bool,
    pub duplicate_claim_id: bool,
    pub issues: Vec<ValidationIssue>,
}

impl ClaimValidation {
    pub fn is_valid(&self) -> bool {
        self.issues.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LedgerValidation {
    pub ok: bool,
    pub total_claims: usize,
    pub passing_claims: usize,
    pub quote_missing_claim_ids: Vec<String>,
    pub paywalled_claim_ids: Vec<String>,
    pub issues: Vec<ValidationIssue>,
    pub per_claim: Vec<ClaimValidation>,
    pub by_claim_id: BTreeMap<String, ClaimValidation>,
}

impl LedgerValidation {
    pub fn for_claim_index(&self, index: usize) -> Option<&ClaimValidation> {
        self.per_claim.get(index)
    }

    pub fn for_claim(&self, claim_id: &str) -> Option<&ClaimValidation> {
        self.by_claim_id.get(claim_id)
    }
}

pub fn validate_claim(claim: &ClaimEntry, index: usize) -> ClaimValidation {
    let claim_path = format!("$.claims[{index}]");
    let claim_id = if claim.claim_id.trim().is_empty() {
        format!("index:{index}")
    } else {
        claim.claim_id.clone()
    };

    let has_quote = is_meaningful_text(&claim.evidence.verbatim_quote);
    let has_locator = is_meaningful_text(&claim.evidence.locator);
    let source_access = claim.citation.source_access;
    let verdict = claim.audit.verdict;
    let quote_missing = !has_quote && source_access != SourceAccess::ComputedLocal;
    let mut paywalled_verified = false;
    let mut issues = Vec::new();

    if claim.manuscript.line < 1 {
        issues.push(ValidationIssue {
            rule: ValidationRule::InvalidManuscriptLine,
            claim_id: Some(claim_id.clone()),
            path: format!("{claim_path}.manuscript.line"),
            message: "manuscript.line must be a positive integer.".to_string(),
        });
    }

    if let Some(line_end) = claim.manuscript.line_end {
        if line_end < 1 {
            issues.push(ValidationIssue {
                rule: ValidationRule::InvalidManuscriptLine,
                claim_id: Some(claim_id.clone()),
                path: format!("{claim_path}.manuscript.line_end"),
                message: "manuscript.line_end must be a positive integer or null.".to_string(),
            });
        } else if claim.manuscript.line >= 1 && line_end < claim.manuscript.line {
            issues.push(ValidationIssue {
                rule: ValidationRule::InvalidLineRange,
                claim_id: Some(claim_id.clone()),
                path: format!("{claim_path}.manuscript.line_end"),
                message: "manuscript.line_end must be >= manuscript.line.".to_string(),
            });
        }
    }

    if matches!(verdict, Verdict::Verified | Verdict::Incorrect) {
        if !has_locator {
            issues.push(ValidationIssue {
                rule: ValidationRule::MissingLocator,
                claim_id: Some(claim_id.clone()),
                path: format!("{claim_path}.evidence.locator"),
                message: format!(
                    "Claim with verdict {} must include a non-empty evidence.locator.",
                    verdict.as_str()
                ),
            });
        }
        if !has_quote && source_access != SourceAccess::ComputedLocal {
            issues.push(ValidationIssue {
                rule: ValidationRule::MissingVerbatimQuote,
                claim_id: Some(claim_id.clone()),
                path: format!("{claim_path}.evidence.verbatim_quote"),
                message: format!(
                    "Claim with verdict {} (source_access={}) must include a non-empty evidence.verbatim_quote.",
                    verdict.as_str(),
                    source_access.as_str()
                ),
            });
        }
    }

    if source_access.is_restricted() && verdict == Verdict::Verified {
        paywalled_verified = true;
        issues.push(ValidationIssue {
            rule: ValidationRule::UnverifiedSourceAccess,
            claim_id: Some(claim_id),
            path: format!("{claim_path}.audit.verdict"),
            message: format!(
                "Claim with citation.source_access='{}' cannot have audit.verdict='VERIFIED'.",
                source_access.as_str()
            ),
        });
    }

    ClaimValidation {
        has_quote,
        has_locator,
        quote_missing,
        paywalled_verified,
        duplicate_claim_id: false,
        issues,
    }
}

pub fn validate_ledger(ledger: &ClaimEvidenceLedger) -> LedgerValidation {
    let mut issues = Vec::new();
    if ledger.schema_version != SCHEMA_VERSION {
        issues.push(ValidationIssue {
            rule: ValidationRule::SchemaVersion,
            claim_id: None,
            path: "$.schema_version".to_string(),
            message: format!(
                "schema_version must be '{SCHEMA_VERSION}', got '{}'.",
                ledger.schema_version
            ),
        });
    }

    let mut seen_ids: HashMap<String, usize> = HashMap::new();
    let mut per_claim = Vec::with_capacity(ledger.claims.len());
    let mut by_claim_id = BTreeMap::new();
    let mut quote_missing_claim_ids = Vec::new();
    let mut paywalled_claim_ids = Vec::new();
    let mut passing_claims = 0usize;

    for (index, claim) in ledger.claims.iter().enumerate() {
        let mut claim_validation = validate_claim(claim, index);
        if !claim.claim_id.trim().is_empty() {
            if let Some(&first_index) = seen_ids.get(&claim.claim_id) {
                claim_validation.duplicate_claim_id = true;
                claim_validation.issues.push(ValidationIssue {
                    rule: ValidationRule::DuplicateClaimId,
                    claim_id: Some(claim.claim_id.clone()),
                    path: format!("$.claims[{index}].claim_id"),
                    message: format!(
                        "Duplicate claim_id '{}' (first seen at claims[{first_index}]).",
                        claim.claim_id
                    ),
                });
            } else {
                seen_ids.insert(claim.claim_id.clone(), index);
            }
        }

        if claim_validation.quote_missing {
            quote_missing_claim_ids.push(claim.claim_id.clone());
        }
        if claim.citation.source_access.is_restricted() {
            paywalled_claim_ids.push(claim.claim_id.clone());
        }
        if claim_validation.is_valid() {
            passing_claims += 1;
        }

        issues.extend(claim_validation.issues.iter().cloned());
        by_claim_id
            .entry(claim.claim_id.clone())
            .and_modify(|existing: &mut ClaimValidation| {
                existing.quote_missing |= claim_validation.quote_missing;
                existing.paywalled_verified |= claim_validation.paywalled_verified;
                existing.duplicate_claim_id |= claim_validation.duplicate_claim_id;
                existing.issues.extend(claim_validation.issues.iter().cloned());
            })
            .or_insert_with(|| claim_validation.clone());
        per_claim.push(claim_validation);
    }

    LedgerValidation {
        ok: issues.is_empty(),
        total_claims: ledger.claims.len(),
        passing_claims,
        quote_missing_claim_ids,
        paywalled_claim_ids,
        issues,
        per_claim,
        by_claim_id,
    }
}
