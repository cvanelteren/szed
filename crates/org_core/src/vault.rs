use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::path::{Path, PathBuf};

use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};

use crate::editing::TextEdit;
use crate::model::{LinkKind, NoteFormat, OrgDocument, OrgLink};
use crate::parser::parse_note;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdTarget {
    pub id: String,
    pub path: PathBuf,
    pub heading_line: Option<usize>,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedLinkTarget {
    pub path: PathBuf,
    pub heading_line: Option<usize>,
    pub anchor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BacklinkEntry {
    pub source_path: PathBuf,
    pub source_title: String,
    pub line: usize,
    pub column: usize,
    pub byte_range: Range<usize>,
    pub link_kind: LinkKind,
    pub target_heading_line: Option<usize>,
    pub context_line: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutgoingLinkEntry {
    pub link: OrgLink,
    pub resolved: Option<ResolvedLinkTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagOccurrence {
    pub path: PathBuf,
    pub title: String,
    pub heading_line: Option<usize>,
    pub heading_title: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamePlan {
    pub old_path: PathBuf,
    pub new_path: PathBuf,
    pub file_edits: BTreeMap<PathBuf, Vec<TextEdit>>,
}

#[derive(Debug, Clone, Default)]
pub struct VaultIndex {
    pub root: PathBuf,
    documents: BTreeMap<PathBuf, OrgDocument>,
    id_map: HashMap<String, IdTarget>,
    duplicate_ids: HashMap<String, Vec<IdTarget>>,
    backlinks_by_path: HashMap<PathBuf, Vec<BacklinkEntry>>,
    outgoing_by_path: HashMap<PathBuf, Vec<OutgoingLinkEntry>>,
    tags_index: BTreeMap<String, Vec<TagOccurrence>>,
}

impl VaultIndex {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            ..Default::default()
        }
    }

    pub fn scan_directory(root: &Path) -> Self {
        let mut index = Self::new(root.to_path_buf());
        let walker = WalkBuilder::new(root)
            .hidden(true)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .build();

        for entry in walker.flatten() {
            if !entry.file_type().is_some_and(|ft| ft.is_file()) {
                continue;
            }
            let path = entry.path();
            if NoteFormat::from_path(path).is_none() {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(path) {
                let doc = parse_note(path, &content);
                index.documents.insert(path.to_path_buf(), doc);
            }
        }
        index.rebuild_derived_indexes();
        index
    }

    pub fn upsert_document(&mut self, path: PathBuf, content: &str) {
        if NoteFormat::from_path(&path).is_none() {
            return;
        }
        let doc = parse_note(&path, content);
        self.documents.insert(path, doc);
        self.rebuild_derived_indexes();
    }

    pub fn remove_document(&mut self, path: &Path) -> bool {
        if self.documents.remove(path).is_some() {
            self.rebuild_derived_indexes();
            true
        } else {
            false
        }
    }

    pub fn document(&self, path: &Path) -> Option<&OrgDocument> {
        self.documents.get(path)
    }

    pub fn documents(&self) -> impl Iterator<Item = &OrgDocument> {
        self.documents.values()
    }

    pub fn document_count(&self) -> usize {
        self.documents.len()
    }

    pub fn id_target(&self, id: &str) -> Option<&IdTarget> {
        self.id_map.get(id)
    }

    pub fn all_ids(&self) -> impl Iterator<Item = &IdTarget> {
        self.id_map.values()
    }

    pub fn duplicate_ids(&self) -> &HashMap<String, Vec<IdTarget>> {
        &self.duplicate_ids
    }

    pub fn backlinks_for(&self, target_path: &Path) -> &[BacklinkEntry] {
        self.backlinks_by_path
            .get(target_path)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn backlinks_for_heading(&self, target_path: &Path, heading_line: usize) -> Vec<&BacklinkEntry> {
        self.backlinks_for(target_path)
            .iter()
            .filter(|entry| entry.target_heading_line == Some(heading_line))
            .collect()
    }

    pub fn outgoing_links_for(&self, source_path: &Path) -> &[OutgoingLinkEntry] {
        self.outgoing_by_path
            .get(source_path)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn tags(&self) -> &BTreeMap<String, Vec<TagOccurrence>> {
        &self.tags_index
    }

    pub fn resolve_link(&self, source_path: &Path, link: &OrgLink) -> Option<ResolvedLinkTarget> {
        match link.kind {
            LinkKind::Url => None,
            LinkKind::Id => {
                let target = self.id_map.get(&link.target)?;
                Some(ResolvedLinkTarget {
                    path: target.path.clone(),
                    heading_line: target.heading_line,
                    anchor: None,
                })
            }
            LinkKind::Heading => {
                let doc = self.documents.get(source_path)?;
                let heading_line = find_heading_line(doc, &link.target);
                Some(ResolvedLinkTarget {
                    path: source_path.to_path_buf(),
                    heading_line,
                    anchor: Some(link.target.clone()),
                })
            }
            LinkKind::File | LinkKind::Wiki | LinkKind::Embed => {
                self.resolve_note_or_file(source_path, &link.target, link.anchor.as_deref())
            }
        }
    }

    fn resolve_note_or_file(
        &self,
        source_path: &Path,
        target: &str,
        anchor: Option<&str>,
    ) -> Option<ResolvedLinkTarget> {
        if target.is_empty() {
            if let Some(anchor_text) = anchor
                && let Some(doc) = self.documents.get(source_path)
            {
                return Some(ResolvedLinkTarget {
                    path: source_path.to_path_buf(),
                    heading_line: find_heading_line(doc, anchor_text),
                    anchor: Some(anchor_text.to_string()),
                });
            }
            return None;
        }

        // 1. Exact ID match if someone wrote [[uuid]]
        if let Some(id_target) = self.id_map.get(target) {
            return Some(ResolvedLinkTarget {
                path: id_target.path.clone(),
                heading_line: id_target.heading_line,
                anchor: anchor.map(str::to_string),
            });
        }

        // 2. Relative path from source file's directory or vault root.
        let mut candidate_paths = Vec::new();
        let raw_path = Path::new(target);
        if raw_path.is_absolute() {
            candidate_paths.push(raw_path.to_path_buf());
        } else {
            if let Some(parent) = source_path.parent() {
                candidate_paths.push(normalize_path(&parent.join(raw_path)));
                if raw_path.extension().is_none() {
                    candidate_paths.push(normalize_path(&parent.join(format!("{target}.org"))));
                    candidate_paths.push(normalize_path(&parent.join(format!("{target}.md"))));
                }
            }
            candidate_paths.push(normalize_path(&self.root.join(raw_path)));
            if raw_path.extension().is_none() {
                candidate_paths.push(normalize_path(&self.root.join(format!("{target}.org"))));
                candidate_paths.push(normalize_path(&self.root.join(format!("{target}.md"))));
            }
        }

        for candidate in &candidate_paths {
            if let Some(doc) = self.documents.get(candidate) {
                let heading_line = anchor.and_then(|a| find_heading_line(doc, a));
                return Some(ResolvedLinkTarget {
                    path: candidate.clone(),
                    heading_line,
                    anchor: anchor.map(str::to_string),
                });
            }
        }

        // 3. Unique filename stem match across indexed notes.
        let target_lower = target.to_ascii_lowercase();
        let target_stem_lower = Path::new(target)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(target)
            .to_ascii_lowercase();

        let stem_matches: Vec<&OrgDocument> = self
            .documents
            .values()
            .filter(|doc| {
                doc.path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| stem.to_ascii_lowercase() == target_stem_lower)
            })
            .collect();

        if stem_matches.len() == 1 {
            let doc = stem_matches[0];
            let heading_line = anchor.and_then(|a| find_heading_line(doc, a));
            return Some(ResolvedLinkTarget {
                path: doc.path.clone(),
                heading_line,
                anchor: anchor.map(str::to_string),
            });
        }

        // 4. Title or alias match (case-insensitive).
        if let Some(doc) = self.documents.values().find(|doc| {
            doc.title.to_ascii_lowercase() == target_lower
                || doc
                    .aliases
                    .iter()
                    .any(|alias| alias.to_ascii_lowercase() == target_lower)
        }) {
            let heading_line = anchor.and_then(|a| find_heading_line(doc, a));
            return Some(ResolvedLinkTarget {
                path: doc.path.clone(),
                heading_line,
                anchor: anchor.map(str::to_string),
            });
        }

        // 5. Existing non-note asset on disk (images, PDFs, SVGs, etc.).
        for candidate in candidate_paths {
            if candidate.exists() {
                return Some(ResolvedLinkTarget {
                    path: candidate,
                    heading_line: None,
                    anchor: anchor.map(str::to_string),
                });
            }
        }

        None
    }

    /// Computes a link-safe rename plan across the vault.
    /// `[[id:...]]` links remain untouched; `[[wiki]]` and `[[file:...]]` links are rewritten.
    pub fn compute_rename_plan(&self, old_path: &Path, new_name_or_path: &Path) -> Option<RenamePlan> {
        let old_doc = self.documents.get(old_path)?;
        let new_path = if new_name_or_path.is_absolute() {
            new_name_or_path.to_path_buf()
        } else {
            let parent = old_path.parent().unwrap_or(&self.root);
            let mut candidate = parent.join(new_name_or_path);
            if candidate.extension().is_none() {
                if let Some(ext) = old_path.extension() {
                    candidate.set_extension(ext);
                } else {
                    candidate.set_extension("org");
                }
            }
            candidate
        };

        let new_stem = new_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("note")
            .to_string();

        let mut file_edits: BTreeMap<PathBuf, Vec<TextEdit>> = BTreeMap::new();

        // Update #+TITLE: in the renamed document if it matches the old stem or title.
        if old_doc.format == NoteFormat::Org {
            if let Some(pos) = old_doc.raw_text.find("#+TITLE:") {
                let line_end = old_doc.raw_text[pos..]
                    .find('\n')
                    .map(|rel| pos + rel)
                    .unwrap_or(old_doc.raw_text.len());
                file_edits.entry(old_path.to_path_buf()).or_default().push(TextEdit {
                    byte_range: pos..line_end,
                    replacement: format!("#+TITLE: {new_stem}"),
                    cursor_byte: None,
                });
            }
        }

        for (source_path, outgoing) in &self.outgoing_by_path {
            for entry in outgoing {
                let Some(resolved) = &entry.resolved else {
                    continue;
                };
                if resolved.path != old_path {
                    continue;
                }
                // ID links survive renames untouched!
                if entry.link.kind == LinkKind::Id {
                    continue;
                }
                let replacement = rewrite_link_target(&entry.link, &new_stem, &new_path, source_path);
                if replacement != entry.link.raw {
                    file_edits.entry(source_path.clone()).or_default().push(TextEdit {
                        byte_range: entry.link.byte_range.clone(),
                        replacement,
                        cursor_byte: None,
                    });
                }
            }
        }

        Some(RenamePlan {
            old_path: old_path.to_path_buf(),
            new_path,
            file_edits,
        })
    }

    fn rebuild_derived_indexes(&mut self) {
        self.id_map.clear();
        self.duplicate_ids.clear();
        self.backlinks_by_path.clear();
        self.outgoing_by_path.clear();
        self.tags_index.clear();

        // 1. Index all :ID: values and tags.
        let mut id_entries = Vec::new();
        for doc in self.documents.values() {
            if let Some(file_id) = &doc.file_id {
                id_entries.push(IdTarget {
                    id: file_id.clone(),
                    path: doc.path.clone(),
                    heading_line: None,
                    title: doc.title.clone(),
                });
            }
            for tag in &doc.filetags {
                self.tags_index
                    .entry(tag.clone())
                    .or_default()
                    .push(TagOccurrence {
                        path: doc.path.clone(),
                        title: doc.title.clone(),
                        heading_line: None,
                        heading_title: None,
                    });
            }

            for heading in &doc.headings {
                if let Some(heading_id) = &heading.id {
                    id_entries.push(IdTarget {
                        id: heading_id.clone(),
                        path: doc.path.clone(),
                        heading_line: Some(heading.line),
                        title: heading.title.clone(),
                    });
                }
                for tag in &heading.tags {
                    self.tags_index
                        .entry(tag.clone())
                        .or_default()
                        .push(TagOccurrence {
                            path: doc.path.clone(),
                            title: doc.title.clone(),
                            heading_line: Some(heading.line),
                            heading_title: Some(heading.title.clone()),
                        });
                }
            }
        }
        for entry in id_entries {
            self.record_id(entry);
        }

        // 2. Resolve outgoing links and populate incoming backlinks.
        let paths: Vec<PathBuf> = self.documents.keys().cloned().collect();
        for source_path in paths {
            let Some(doc) = self.documents.get(&source_path) else {
                continue;
            };
            let source_title = doc.title.clone();
            let doc_links = doc.links.clone();
            let mut outgoing = Vec::with_capacity(doc_links.len());

            for link in doc_links {
                let resolved = self.resolve_link(&source_path, &link);
                if let Some(ref target) = resolved {
                    self.backlinks_by_path
                        .entry(target.path.clone())
                        .or_default()
                        .push(BacklinkEntry {
                            source_path: source_path.clone(),
                            source_title: source_title.clone(),
                            line: link.line,
                            column: link.column,
                            byte_range: link.byte_range.clone(),
                            link_kind: link.kind,
                            target_heading_line: target.heading_line,
                            context_line: link.context_line.clone(),
                        });
                }
                outgoing.push(OutgoingLinkEntry { link, resolved });
            }

            self.outgoing_by_path.insert(source_path, outgoing);
        }
    }

    fn record_id(&mut self, entry: IdTarget) {
        if let Some(existing) = self.id_map.get(&entry.id).cloned() {
            let dups = self.duplicate_ids.entry(entry.id.clone()).or_default();
            if dups.is_empty() {
                dups.push(existing);
            }
            dups.push(entry);
        } else {
            self.id_map.insert(entry.id.clone(), entry);
        }
    }
}

fn find_heading_line(doc: &OrgDocument, query: &str) -> Option<usize> {
    let query_lower = query.trim().to_ascii_lowercase();
    doc.headings
        .iter()
        .find(|heading| heading.title.to_ascii_lowercase() == query_lower)
        .or_else(|| {
            doc.headings.iter().find(|heading| {
                slugify(&heading.title) == slugify(&query_lower)
            })
        })
        .map(|heading| heading.line)
}

pub fn slugify(input: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in input.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                slug.push(lower);
            }
            prev_dash = false;
        } else if !prev_dash && !slug.is_empty() {
            slug.push('-');
            prev_dash = true;
        }
    }
    slug.trim_end_matches('-').to_string()
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                components.pop();
            }
            other => components.push(other),
        }
    }
    components.iter().collect()
}

fn rewrite_link_target(
    link: &OrgLink,
    new_stem: &str,
    new_path: &Path,
    source_path: &Path,
) -> String {
    let prefix = if link.is_embed { "!" } else { "" };
    match link.kind {
        LinkKind::Wiki | LinkKind::Embed if link.raw.contains("[[") => {
            let mut inner = new_stem.to_string();
            if let Some(anchor) = &link.anchor {
                inner.push('#');
                inner.push_str(anchor);
            }
            if let Some(alias) = &link.alias {
                if link.raw.contains("][") {
                    format!("{prefix}[[{inner}][{alias}]]")
                } else {
                    format!("{prefix}[[{inner}|{alias}]]")
                }
            } else {
                format!("{prefix}[[{inner}]]")
            }
        }
        LinkKind::File => {
            let rel = path_relative_to(new_path, source_path.parent().unwrap_or(Path::new(".")));
            let mut inner = format!("file:{}", rel.display());
            if let Some(anchor) = &link.anchor {
                inner.push_str("::*");
                inner.push_str(anchor);
            }
            if let Some(alias) = &link.alias {
                format!("{prefix}[[{inner}][{alias}]]")
            } else {
                format!("{prefix}[[{inner}]]")
            }
        }
        _ => link.raw.clone(),
    }
}

fn path_relative_to(target: &Path, base: &Path) -> PathBuf {
    let target_components: Vec<_> = target.components().collect();
    let base_components: Vec<_> = base.components().collect();
    let mut common = 0usize;
    while common < target_components.len()
        && common < base_components.len()
        && target_components[common] == base_components[common]
    {
        common += 1;
    }
    let mut relative = PathBuf::new();
    for _ in common..base_components.len() {
        relative.push("..");
    }
    for component in &target_components[common..] {
        relative.push(component.as_os_str());
    }
    relative
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::editing::apply_edits;

    #[test]
    fn indexes_hybrid_vault_backlinks_and_ids() {
        let mut vault = VaultIndex::new(PathBuf::from("/vault"));
        vault.upsert_document(
            PathBuf::from("/vault/alpha.org"),
            ":PROPERTIES:\n:ID: alpha-id\n:END:\n#+TITLE: Alpha Note\nSee [[Beta Note]] and [[beta-md]].\n",
        );
        vault.upsert_document(
            PathBuf::from("/vault/beta-md.md"),
            "---\ntitle: Beta Note\n---\nBack to [[id:alpha-id][Alpha]] and [[Alpha Note]].\n",
        );

        let alpha_backlinks = vault.backlinks_for(Path::new("/vault/alpha.org"));
        assert_eq!(alpha_backlinks.len(), 2);

        let beta_backlinks = vault.backlinks_for(Path::new("/vault/beta-md.md"));
        assert_eq!(beta_backlinks.len(), 2);

        // Rename alpha.org -> gamma.org: [[id:alpha-id]] untouched, [[Alpha Note]] rewritten.
        let plan = vault
            .compute_rename_plan(Path::new("/vault/alpha.org"), Path::new("gamma.org"))
            .expect("rename plan");
        let beta_edits = plan.file_edits.get(Path::new("/vault/beta-md.md")).unwrap();
        assert_eq!(beta_edits.len(), 1);
        let updated_beta = apply_edits(
            &vault.document(Path::new("/vault/beta-md.md")).unwrap().raw_text,
            beta_edits.clone(),
        );
        assert!(updated_beta.contains("[[id:alpha-id][Alpha]]"));
        assert!(updated_beta.contains("[[gamma]]"));
    }
}
