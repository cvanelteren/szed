pub mod model;
pub mod panel;
pub mod store;
pub mod validate;

use gpui::{App, actions, prelude::*};
use workspace::Workspace;

pub use crate::panel::EvidenceReviewPanel;

actions!(
    evidence_review,
    [
        /// Toggles focus on the Evidence Review dock panel.
        ToggleFocus,
        /// Refreshes claim_evidence.json ledgers from the workspace.
        Refresh,
        /// Selects the next claim in the Evidence Review panel.
        SelectNextClaim,
        /// Selects the previous claim in the Evidence Review panel.
        SelectPreviousClaim,
        /// Opens the manuscript file at the selected claim's line.
        JumpToSelectedClaim,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, window, cx| {
        let Some(window) = window else {
            return;
        };
        let workspace_weak = cx.weak_entity();
        let project = workspace.project().clone();
        let panel = cx.new(|cx| EvidenceReviewPanel::new(workspace_weak, project, window, cx));
        workspace.add_panel(panel, window, cx);

        workspace.register_action(|workspace, _: &ToggleFocus, window, cx| {
            workspace.toggle_panel_focus::<EvidenceReviewPanel>(window, cx);
        });
        workspace.register_action(|workspace, _: &Refresh, window, cx| {
            if let Some(panel) = workspace.panel::<EvidenceReviewPanel>(cx) {
                panel.update(cx, |panel, cx| {
                    panel.refresh(window, cx);
                });
            }
        });
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::Path;

    use serde_json::json;

    use crate::model::{
        AuditAssessment, CitationRef, CitationYear, ClaimEntry, ClaimEvidenceLedger,
        CrossModelCheck, CrossModelVerdict, EvidenceRef, HumanReview, HumanStatus, ManuscriptRef,
        SCHEMA_VERSION, Severity, SourceAccess, Verdict,
    };
    use crate::store::{
        discover_ledgers, load_ledger, reviews_sidecar_path, save_review_decision,
    };
    use crate::validate::{ValidationRule, validate_ledger};

    use super::*;

    fn sample_claim(
        claim_id: &str,
        source_access: SourceAccess,
        verdict: Verdict,
        verbatim_quote: &str,
        locator: &str,
    ) -> ClaimEntry {
        ClaimEntry {
            claim_id: claim_id.to_string(),
            manuscript: ManuscriptRef {
                file: "manuscript.tex".to_string(),
                line: 42,
                line_end: Some(44),
                section: Some("Methods".to_string()),
                quote: "Prior benchmark studies reported a 15% reduction in runtime.".to_string(),
                extra: BTreeMap::new(),
            },
            citation: CitationRef {
                bib_key: "smith2023".to_string(),
                authors: Some("Smith and Lee".to_string()),
                year: Some(CitationYear::Number(2023)),
                title: Some("Synthetic Benchmark Analysis".to_string()),
                doi: Some("10.1000/example.2023.01".to_string()),
                url: None,
                local_pdf: None,
                source_access,
                extra: BTreeMap::new(),
            },
            evidence: EvidenceRef {
                verbatim_quote: verbatim_quote.to_string(),
                locator: locator.to_string(),
                page: Some("p. 7".to_string()),
                table_or_fig: Some("Table 2".to_string()),
                notes: None,
                extra: BTreeMap::new(),
            },
            audit: AuditAssessment {
                verdict,
                severity: Severity::Medium,
                rationale: "Checked reported percentage against Table 2.".to_string(),
                proposed_fix: None,
                manuscript_diff: None,
                extra: BTreeMap::new(),
            },
            cross_model_check: CrossModelCheck {
                model: Some("verifier-model-a".to_string()),
                verdict: Some(CrossModelVerdict::Agree),
                notes: Some("Confirmed directly from Table 2.".to_string()),
                extra: BTreeMap::new(),
            },
            human_review: HumanReview::default(),
            extra: BTreeMap::new(),
        }
    }

    fn sample_ledger(claims: Vec<ClaimEntry>) -> ClaimEvidenceLedger {
        ClaimEvidenceLedger {
            schema_version: SCHEMA_VERSION.to_string(),
            paper_id: "sample-benchmark-study".to_string(),
            paper_title: "Synthetic Benchmark Evaluation Paper".to_string(),
            manuscript_root: ".".to_string(),
            generated_at: "2026-01-15T12:00:00Z".to_string(),
            auditor_model: "auditor-model-a".to_string(),
            verifier_model: Some("verifier-model-a".to_string()),
            source_report: None,
            notes: None,
            claims,
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn schema_parsing_preserves_unknown_fields_and_year_variants() {
        let raw = json!({
            "schema_version": "1.0",
            "paper_id": "synthetic-study-01",
            "paper_title": "Synthetic Study on Algorithm Scaling",
            "manuscript_root": ".",
            "generated_at": "2026-01-20T09:30:00Z",
            "auditor_model": "model-auditor",
            "verifier_model": null,
            "future_top_level_field": "kept",
            "claims": [
                {
                    "claim_id": "study:draft.tex:12:doe2022a",
                    "manuscript": {
                        "file": "draft.tex",
                        "line": 12,
                        "section": "Introduction",
                        "quote": "Doe et al. observed linear convergence.",
                        "extra_ms_key": 7
                    },
                    "citation": {
                        "bib_key": "doe2022a",
                        "year": "2022a",
                        "doi": "10.1000/example.doe.2022",
                        "source_access": "full_text"
                    },
                    "evidence": {
                        "verbatim_quote": "Our experiments exhibit linear convergence across all tested sizes.",
                        "locator": "Section 3, p. 5"
                    },
                    "audit": {
                        "verdict": "VERIFIED",
                        "severity": "none",
                        "rationale": "Exact match to primary text."
                    },
                    "cross_model_check": {},
                    "human_review": {
                        "status": "pending",
                        "note": null,
                        "reviewed_at": null
                    }
                }
            ]
        });

        let parsed: ClaimEvidenceLedger =
            serde_json::from_value(raw).expect("valid v1 ledger should parse");
        assert_eq!(parsed.paper_id, "synthetic-study-01");
        assert_eq!(
            parsed.extra.get("future_top_level_field"),
            Some(&json!("kept"))
        );
        assert_eq!(
            parsed.claims[0].citation.year,
            Some(CitationYear::Text("2022a".to_string()))
        );
        assert_eq!(
            parsed.claims[0].citation.primary_source_url().as_deref(),
            Some("https://doi.org/10.1000/example.doe.2022")
        );

        let round_tripped = serde_json::to_value(&parsed).expect("should serialize");
        assert_eq!(round_tripped["future_top_level_field"], json!("kept"));
        assert_eq!(round_tripped["claims"][0]["manuscript"]["extra_ms_key"], json!(7));
    }

    #[test]
    fn validator_accepts_valid_full_text_and_computed_local_claims() {
        let ledger = sample_ledger(vec![
            sample_claim(
                "paper:main.tex:10:smith2023",
                SourceAccess::FullText,
                Verdict::Verified,
                "Runtime decreased by 15% under the proposed index.",
                "Table 2, p. 7",
            ),
            sample_claim(
                "paper:main.tex:20:local_script",
                SourceAccess::ComputedLocal,
                Verdict::Verified,
                "",
                "scripts/reproduce_table2.py::run_summary",
            ),
            sample_claim(
                "paper:main.tex:30:paywalled2021",
                SourceAccess::Paywalled,
                Verdict::Paywalled,
                "",
                "DOI landing page only",
            ),
        ]);

        let validation = validate_ledger(&ledger);
        assert!(validation.ok, "unexpected issues: {:?}", validation.issues);
        assert_eq!(validation.total_claims, 3);
        assert_eq!(validation.passing_claims, 3);
        assert_eq!(
            validation.quote_missing_claim_ids,
            vec!["paper:main.tex:30:paywalled2021".to_string()]
        );
        assert_eq!(
            validation.paywalled_claim_ids,
            vec!["paper:main.tex:30:paywalled2021".to_string()]
        );
    }

    #[test]
    fn validator_flags_missing_quote_missing_locator_paywalled_verified_and_duplicates() {
        let ledger = sample_ledger(vec![
            sample_claim(
                "dup-id",
                SourceAccess::FullText,
                Verdict::Verified,
                "n/a",
                "Section 2",
            ),
            sample_claim(
                "dup-id",
                SourceAccess::FullText,
                Verdict::Incorrect,
                "Observed accuracy was 71%, not 85%.",
                "TBD",
            ),
            sample_claim(
                "abstract-rubber-stamp",
                SourceAccess::AbstractOnly,
                Verdict::Verified,
                "Abstract states improvement over baseline.",
                "Abstract",
            ),
            sample_claim(
                "paywalled-rubber-stamp",
                SourceAccess::Paywalled,
                Verdict::Verified,
                "Publisher snippet.",
                "p. 1",
            ),
        ]);

        let validation = validate_ledger(&ledger);
        assert!(!validation.ok);
        assert_eq!(validation.passing_claims, 0);

        let rules: Vec<ValidationRule> = validation.issues.iter().map(|issue| issue.rule).collect();
        assert!(rules.contains(&ValidationRule::MissingVerbatimQuote));
        assert!(rules.contains(&ValidationRule::MissingLocator));
        assert!(rules.contains(&ValidationRule::DuplicateClaimId));
        assert_eq!(
            rules
                .iter()
                .filter(|&&rule| rule == ValidationRule::UnverifiedSourceAccess)
                .count(),
            2
        );
        assert!(
            validation
                .for_claim("abstract-rubber-stamp")
                .is_some_and(|item| item.paywalled_verified)
        );
    }

    #[test]
    fn discovery_scans_depth_three_and_skips_ignored_directories() {
        let root = tempfile::tempdir().expect("create tempdir");
        let ledger_json = serde_json::to_string_pretty(&sample_ledger(vec![])).unwrap();

        let paths_to_find = [
            root.path().join("claim_evidence.json"),
            root.path().join("paper_a/claim_evidence.json"),
            root.path().join("group/paper_b/claim_evidence.json"),
            root.path().join("a/b/c/claim_evidence.json"),
        ];
        let paths_to_ignore = [
            root.path().join("a/b/c/d/claim_evidence.json"),
            root.path().join(".git/claim_evidence.json"),
            root.path().join("target/debug/claim_evidence.json"),
            root.path().join("node_modules/pkg/claim_evidence.json"),
        ];

        for path in paths_to_find.iter().chain(paths_to_ignore.iter()) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, &ledger_json).unwrap();
        }

        let discovered = discover_ledgers(&[root.path().to_path_buf()]);
        for expected in &paths_to_find {
            assert!(
                discovered.contains(expected),
                "expected to discover {}",
                expected.display()
            );
        }
        for ignored in &paths_to_ignore {
            assert!(
                !discovered.contains(ignored),
                "should not discover {}",
                ignored.display()
            );
        }
    }

    #[test]
    fn sidecar_round_trip_persists_reviews_atomically_without_mutating_ledger() {
        let dir = tempfile::tempdir().expect("create tempdir");
        let ledger_path = dir.path().join("claim_evidence.json");
        let ledger = sample_ledger(vec![
            sample_claim(
                "paper:main.tex:10:smith2023",
                SourceAccess::FullText,
                Verdict::Incorrect,
                "The measured improvement was 8.2%, not 15%.",
                "Table 2, p. 7",
            ),
            sample_claim(
                "paper:main.tex:25:jones2024",
                SourceAccess::FullText,
                Verdict::Verified,
                "All trials converged within 100 iterations.",
                "Section 4.1, p. 9",
            ),
        ]);
        let original_ledger_text = serde_json::to_string_pretty(&ledger).unwrap() + "\n";
        fs::write(&ledger_path, &original_ledger_text).unwrap();

        let (saved_first, _) = save_review_decision(
            &ledger_path,
            &ledger.paper_id,
            "paper:main.tex:10:smith2023",
            HumanStatus::Approved,
            Some("Updated manuscript percentage to 8.2%."),
        )
        .expect("save first review");
        assert_eq!(saved_first.status, HumanStatus::Approved);
        assert_eq!(
            saved_first.note.as_deref(),
            Some("Updated manuscript percentage to 8.2%.")
        );
        assert!(saved_first.reviewed_at.is_some());

        let (saved_second, _) = save_review_decision(
            &ledger_path,
            &ledger.paper_id,
            "paper:main.tex:25:jones2024",
            HumanStatus::NeedsFollowup,
            Some("Double-check appendix figure."),
        )
        .expect("save second review");
        assert_eq!(saved_second.status, HumanStatus::NeedsFollowup);

        // Verify immutable ledger file was never touched.
        assert_eq!(
            fs::read_to_string(&ledger_path).unwrap(),
            original_ledger_text
        );

        // Verify sidecar file exists cleanly without leftover temp files.
        let sidecar_path = reviews_sidecar_path(&ledger_path);
        assert!(sidecar_path.is_file());
        for entry in fs::read_dir(dir.path()).unwrap().flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            assert!(!name.contains(".tmp."), "temp file left behind: {name}");
        }

        // Reload via store and verify both sidecar reviews are overlaid.
        let loaded = load_ledger(&ledger_path).expect("reload ledger");
        let first_review = loaded.effective_review(&loaded.ledger.claims[0]);
        let second_review = loaded.effective_review(&loaded.ledger.claims[1]);
        assert_eq!(first_review.status, HumanStatus::Approved);
        assert_eq!(
            first_review.note.as_deref(),
            Some("Updated manuscript percentage to 8.2%.")
        );
        assert_eq!(second_review.status, HumanStatus::NeedsFollowup);

        // Reset first review back to pending with no note and confirm reviewed_at clears.
        let (reset_review, _) = save_review_decision(
            &ledger_path,
            &ledger.paper_id,
            "paper:main.tex:10:smith2023",
            HumanStatus::Pending,
            None,
        )
        .expect("reset review");
        assert_eq!(reset_review.status, HumanStatus::Pending);
        assert_eq!(reset_review.note, None);
        assert_eq!(reset_review.reviewed_at, None);

        // Verify second review survived the update of the first review.
        let reloaded = load_ledger(&ledger_path).expect("reload ledger after reset");
        assert_eq!(
            reloaded.effective_review(&reloaded.ledger.claims[1]).status,
            HumanStatus::NeedsFollowup
        );
        assert_eq!(
            reloaded.resolve_manuscript_path("manuscript.tex"),
            Path::new(dir.path()).join("manuscript.tex")
        );
    }

    #[gpui::test]
    async fn toggle_focus_activates_evidence_review_panel_in_workspace(
        cx: &mut gpui::TestAppContext,
    ) {
        use gpui::Focusable as _;
        use workspace::{AppState, MultiWorkspace};

        let _state = cx.update(|cx| {
            cx.set_global(db::AppDatabase::test_new());
            let state = AppState::test(cx);
            editor::init(cx);
            init(cx);
            state
        });
        let project = project::Project::test(::fs::FakeFs::new(cx.executor()), [], cx).await;
        let (root, cx) =
            cx.add_window_view(|window, cx| MultiWorkspace::test_new(project, window, cx));
        let workspace = root.read_with(cx, |root, _| root.workspace().clone());
        workspace.update_in(cx, |workspace, window, cx| {
            window.focus(&workspace.focus_handle(cx), cx);
        });
        cx.run_until_parked();

        cx.dispatch_action(ToggleFocus);
        cx.run_until_parked();

        workspace.update_in(cx, |workspace, window, cx| {
            let panel = workspace
                .panel::<EvidenceReviewPanel>(cx)
                .expect("EvidenceReviewPanel should be registered");
            assert!(panel.focus_handle(cx).contains_focused(window, cx));

            let dir = tempfile::tempdir().expect("create tempdir");
            let ledger_path = dir.path().join("claim_evidence.json");
            let ledger = sample_ledger(vec![
                sample_claim(
                    "claim-01",
                    SourceAccess::FullText,
                    Verdict::Incorrect,
                    "Measured value was 12%.",
                    "Table 1",
                ),
                sample_claim(
                    "claim-02",
                    SourceAccess::FullText,
                    Verdict::Verified,
                    "Convergence reached in 50 steps.",
                    "Section 4",
                ),
            ]);
            fs::write(&ledger_path, serde_json::to_string_pretty(&ledger).unwrap()).unwrap();
            let loaded = load_ledger(&ledger_path).expect("load sample ledger");
            panel.update(cx, |panel, cx| {
                panel.load_ledgers_for_test(vec![loaded], window, cx);
                assert_eq!(panel.selected_claim_id(), Some("claim-01"));
            });
        });

        cx.dispatch_action(SelectNextClaim);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let panel = workspace
                .panel::<EvidenceReviewPanel>(cx)
                .expect("EvidenceReviewPanel should be registered");
            assert_eq!(panel.read(cx).selected_claim_id(), Some("claim-02"));
        });

        cx.dispatch_action(SelectPreviousClaim);
        cx.run_until_parked();
        workspace.read_with(cx, |workspace, cx| {
            let panel = workspace
                .panel::<EvidenceReviewPanel>(cx)
                .expect("EvidenceReviewPanel should be registered");
            assert_eq!(panel.read(cx).selected_claim_id(), Some("claim-01"));
        });
    }
}
