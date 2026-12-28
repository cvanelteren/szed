use std::ops::Range;
use std::path::{Path, PathBuf};

use aho_corasick::{AhoCorasickBuilder, MatchKind};
use serde::{Deserialize, Serialize};

use crate::model::OrgDocument;
use crate::vault::VaultIndex;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnlinkedMention {
    pub source_path: PathBuf,
    pub source_title: String,
    pub matched_term: String,
    pub line: usize,
    pub column: usize,
    pub byte_range: Range<usize>,
    pub context_line: String,
}

const MIN_MENTION_TERM_LEN: usize = 3;

/// Finds all unlinked textual mentions of `target_path`'s title and aliases across
/// other notes in `vault` using an Aho-Corasick automaton with word-boundary checks,
/// skipping existing links, code blocks, and directive/property lines.
pub fn find_unlinked_mentions(vault: &VaultIndex, target_path: &Path) -> Vec<UnlinkedMention> {
    let Some(target_doc) = vault.document(target_path) else {
        return Vec::new();
    };

    let mut terms: Vec<String> = Vec::new();
    if target_doc.title.chars().count() >= MIN_MENTION_TERM_LEN {
        terms.push(target_doc.title.clone());
    }
    for alias in &target_doc.aliases {
        if alias.chars().count() >= MIN_MENTION_TERM_LEN
            && !terms.iter().any(|existing| existing.eq_ignore_ascii_case(alias))
        {
            terms.push(alias.clone());
        }
    }

    if terms.is_empty() {
        return Vec::new();
    }

    let Ok(automaton) = AhoCorasickBuilder::new()
        .ascii_case_insensitive(true)
        .match_kind(MatchKind::LeftmostLongest)
        .build(&terms)
    else {
        return Vec::new();
    };

    let mut mentions = Vec::new();

    for doc in vault.documents() {
        if doc.path == target_path {
            continue;
        }
        collect_mentions_in_doc(doc, &automaton, &terms, &mut mentions);
    }

    mentions
}

fn collect_mentions_in_doc(
    doc: &OrgDocument,
    automaton: &aho_corasick::AhoCorasick,
    terms: &[String],
    out: &mut Vec<UnlinkedMention>,
) {
    let content = &doc.raw_text;
    let mut offset = 0usize;

    for (line_index, segment) in content.split_inclusive('\n').enumerate() {
        let line_text = segment.trim_end_matches(['\r', '\n']);
        let line_start = offset;
        let line_end = offset + line_text.len();
        offset += segment.len();

        let trimmed = line_text.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("#+")
            || trimmed.starts_with(':')
            || trimmed.starts_with("---")
        {
            continue;
        }

        // Skip lines inside source code blocks.
        if doc
            .src_blocks
            .iter()
            .any(|block| line_index >= block.header_line && line_index <= block.end_line)
        {
            continue;
        }

        for mat in automaton.find_iter(line_text) {
            let abs_start = line_start + mat.start();
            let abs_end = line_start + mat.end();

            if !has_word_boundaries(line_text, mat.start(), mat.end()) {
                continue;
            }

            // Skip matches that fall inside an existing link range or URL.
            let inside_link = doc.links.iter().any(|link| {
                link.byte_range.start < abs_end && abs_start < link.byte_range.end
            });
            if inside_link {
                continue;
            }

            // Also guard against matches inside raw [[...]] even if malformed.
            if is_inside_brackets(line_text, mat.start(), mat.end()) {
                continue;
            }

            let matched_term = terms
                .get(mat.pattern().as_usize())
                .cloned()
                .unwrap_or_else(|| line_text[mat.start()..mat.end()].to_string());

            if abs_end <= line_end {
                out.push(UnlinkedMention {
                    source_path: doc.path.clone(),
                    source_title: doc.title.clone(),
                    matched_term,
                    line: line_index,
                    column: mat.start(),
                    byte_range: abs_start..abs_end,
                    context_line: trimmed.to_string(),
                });
            }
        }
    }
}

fn has_word_boundaries(text: &str, start: usize, end: usize) -> bool {
    let before_ok = text
        .get(..start)
        .and_then(|prefix| prefix.chars().next_back())
        .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
    let after_ok = text
        .get(end..)
        .and_then(|suffix| suffix.chars().next())
        .is_none_or(|ch| !ch.is_alphanumeric() && ch != '_');
    before_ok && after_ok
}

fn is_inside_brackets(line: &str, start: usize, end: usize) -> bool {
    let prefix = line.get(..start).unwrap_or("");
    let suffix = line.get(end..).unwrap_or("");
    let open_pos = prefix.rfind("[[");
    let close_before = prefix.rfind("]]");
    let in_open = match (open_pos, close_before) {
        (Some(open), Some(close)) => open > close,
        (Some(_), None) => true,
        _ => false,
    };
    in_open && suffix.contains("]]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_unlinked_mentions_excluding_existing_links_and_code() {
        let mut vault = VaultIndex::new(PathBuf::from("/vault"));
        vault.upsert_document(
            PathBuf::from("/vault/quantum.org"),
            "#+TITLE: Quantum Graph\n#+ROAM_ALIASES: \"QGraph\"\n",
        );
        vault.upsert_document(
            PathBuf::from("/vault/notes.org"),
            r#"#+TITLE: Daily Notes
We discussed Quantum Graph today.
Already linked [[Quantum Graph]] here.
Also mentioned QGraph in passing.
Subword QuantumGraph should not match.
#+BEGIN_SRC python
# Quantum Graph inside code block ignored
#+END_SRC
"#,
        );

        let mentions = find_unlinked_mentions(&vault, Path::new("/vault/quantum.org"));
        assert_eq!(mentions.len(), 2);
        assert_eq!(mentions[0].line, 1);
        assert_eq!(mentions[1].line, 3);
    }
}
