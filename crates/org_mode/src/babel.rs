use std::collections::HashMap;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use editor::Editor;
use gpui::{App, Entity, EntityId, Global, WeakEntity, Window, prelude::*};
use org_core::{
    BabelResultMode, SrcBlock, parse_note, tangle_document, upsert_babel_results,
};
use project::WorktreeId;
use repl::{KernelSpecification, ReplStore, Session};
use text::Point;
use workspace::Workspace;

use crate::editor_controller::cursor_line_and_offset;
use crate::{active_editor_and_text, apply_text_edits_to_editor, show_status_toast};

/// Session key enabling polyglot Org-Babel execution (`python` + `r` + `julia` + `bash`
/// in a single `.org` note) AND named `:session <name>` sessions shared across notes!
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum BabelSessionKey {
    Named {
        worktree_id: WorktreeId,
        language: String,
        session_name: String,
    },
    EditorLocal {
        editor_id: EntityId,
        language: String,
    },
}

#[derive(Default)]
struct BabelSessionRegistry {
    sessions: HashMap<BabelSessionKey, Entity<Session>>,
}

impl Global for BabelSessionRegistry {}

impl BabelSessionRegistry {
    fn ensure_global(cx: &mut App) {
        if !cx.has_global::<Self>() {
            cx.set_global(Self::default());
        }
    }
}

pub fn run_babel_block_at_cursor(
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let (line, _) = cursor_line_and_offset(&editor, cx);
    let doc = parse_note(&path, &text);
    let Some(block) = doc.src_block_at_line(line).cloned() else {
        show_status_toast(&workspace, "Place cursor inside a #+BEGIN_SRC block to run.", cx);
        return;
    };

    execute_babel_block(workspace, editor, path, block, window, cx);
}

pub fn run_all_babel_blocks(
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((editor, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let doc = parse_note(&path, &text);
    if doc.src_blocks.is_empty() {
        show_status_toast(&workspace, "No #+BEGIN_SRC blocks found in buffer.", cx);
        return;
    }
    let count = doc.src_blocks.len();
    for block in doc.src_blocks {
        execute_babel_block(workspace.clone(), editor.clone(), path.clone(), block, window, cx);
    }
    show_status_toast(&workspace, format!("Executed {count} Org-Babel block(s)."), cx);
}

pub fn clear_babel_outputs(workspace: WeakEntity<Workspace>, cx: &mut App) {
    let Some((editor, _, _)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let editor_id = editor.entity_id();
    BabelSessionRegistry::ensure_global(cx);
    let sessions: Vec<Entity<Session>> = cx
        .global::<BabelSessionRegistry>()
        .sessions
        .iter()
        .filter_map(|(key, session)| match key {
            BabelSessionKey::EditorLocal { editor_id: id, .. } if *id == editor_id => {
                Some(session.clone())
            }
            BabelSessionKey::Named { .. } => Some(session.clone()),
            _ => None,
        })
        .collect();
    for session in sessions {
        session.update(cx, |session, cx| {
            session.clear_outputs(cx);
            cx.notify();
        });
    }
    repl::clear_outputs(editor.downgrade(), cx);
}

pub fn tangle_active_document(workspace: WeakEntity<Workspace>, cx: &mut App) {
    let Some((_, path, text)) = active_editor_and_text(&workspace, cx) else {
        return;
    };
    let doc = parse_note(&path, &text);
    let files = tangle_document(&doc);
    if files.is_empty() {
        show_status_toast(&workspace, "No :tangle blocks found in this Org note.", cx);
        return;
    }
    let base_dir = path.parent().unwrap_or(Path::new("."));
    let mut written = Vec::new();
    for (rel_target, content) in files {
        let target_path = if Path::new(&rel_target).is_absolute() {
            PathBuf::from(&rel_target)
        } else {
            base_dir.join(&rel_target)
        };
        if let Some(parent) = target_path.parent()
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            show_status_toast(
                &workspace,
                format!("Tangle mkdir failed for {}: {err:#}", parent.display()),
                cx,
            );
            return;
        }
        if let Err(err) = std::fs::write(&target_path, content) {
            show_status_toast(
                &workspace,
                format!("Tangle write failed for {}: {err:#}", target_path.display()),
                cx,
            );
            return;
        }
        written.push(rel_target);
    }
    show_status_toast(
        &workspace,
        format!("Tangled {} file(s): {}", written.len(), written.join(", ")),
        cx,
    );
}

fn execute_babel_block(
    workspace: WeakEntity<Workspace>,
    editor: Entity<Editor>,
    note_path: PathBuf,
    block: SrcBlock,
    window: &mut Window,
    cx: &mut App,
) {
    let prepared_code = prepend_var_bindings(&block);
    let canonical_lang = normalize_babel_language(&block.language);

    // 1. Try executing via szed's Jupyter/REPL kernel session for live inline EditorBlock outputs.
    let ran_in_jupyter = try_run_in_jupyter_session(
        &editor,
        &block,
        &canonical_lang,
        &prepared_code,
        window,
        cx,
    );

    // 2. If `:results` writeback or `:file` is requested (or no Jupyter kernel exists for e.g. sh/bash),
    // also capture output cleanly and write back the canonical `#+RESULTS:` block!
    let result_mode = BabelResultMode::from_header_args(
        &block.header_args.results,
        block.header_args.file.is_some(),
    );
    let wants_results_writeback = result_mode != BabelResultMode::Silent
        && (!block.header_args.results.is_empty()
            || block.header_args.file.is_some()
            || !ran_in_jupyter);

    if !wants_results_writeback {
        if ran_in_jupyter {
            show_status_toast(
                &workspace,
                format!(
                    "Running Org-Babel `{}` block in Jupyter kernel…",
                    block.language
                ),
                cx,
            );
        }
        return;
    }

    let working_dir = block
        .header_args
        .dir
        .as_ref()
        .map(PathBuf::from)
        .or_else(|| note_path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."));
    let file_target = block.header_args.file.clone();
    let lang_for_exec = canonical_lang.clone();
    let code_for_exec = prepared_code;

    let exec_task = cx.background_spawn(async move {
        run_subprocess_babel(&lang_for_exec, &code_for_exec, &working_dir).await
    });

    let weak_editor = editor.downgrade();
    window
        .spawn(cx, async move |cx| {
            match exec_task.await {
                Ok(output_text) => {
                    let _ = cx.update(|_, cx| {
                        if let Some(editor) = weak_editor.upgrade() {
                            // Re-parse so results_byte_range is fresh if buffer moved.
                            let fresh_text = editor.read(cx).text(cx);
                            let fresh_doc = parse_note(&note_path, &fresh_text);
                            let target_block = fresh_doc
                                .src_block_at_line(block.header_line)
                                .cloned()
                                .unwrap_or(block);
                            if let Some(edit) = upsert_babel_results(
                                &target_block,
                                &output_text,
                                result_mode,
                                file_target.as_deref(),
                            ) {
                                apply_text_edits_to_editor(&editor, vec![edit], cx);
                            }
                        }
                    });
                }
                Err(err) => {
                    if !ran_in_jupyter {
                        let _ = cx.update(|_, cx| {
                            show_status_toast(
                                &workspace,
                                format!("Org-Babel error ({}): {err:#}", block.language),
                                cx,
                            );
                        });
                    }
                }
            }
        })
        .detach();
}

fn try_run_in_jupyter_session(
    editor: &Entity<Editor>,
    block: &SrcBlock,
    canonical_lang: &str,
    code: &str,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let store = ReplStore::global(cx);
    if !store.read(cx).is_enabled() {
        return false;
    }
    store.update(cx, |store, cx| store.ensure_kernelspecs(cx));

    let Some(worktree_id) = repl::worktree_id_for_editor(editor.downgrade(), cx) else {
        return false;
    };

    let kernelspec = find_kernelspec_for_language(&store, worktree_id, canonical_lang, cx);
    let Some(kernelspec) = kernelspec else {
        return false;
    };

    BabelSessionRegistry::ensure_global(cx);
    let key = match &block.header_args.session {
        Some(session_name) if !session_name.eq_ignore_ascii_case("none") => {
            BabelSessionKey::Named {
                worktree_id,
                language: canonical_lang.to_string(),
                session_name: session_name.clone(),
            }
        }
        _ => BabelSessionKey::EditorLocal {
            editor_id: editor.entity_id(),
            language: canonical_lang.to_string(),
        },
    };

    let fs = store.read(cx).fs().clone();
    let existing = cx
        .global::<BabelSessionRegistry>()
        .sessions
        .get(&key)
        .cloned();

    let session = if let Some(session) = existing {
        session
    } else {
        let session =
            cx.new(|cx| Session::new(editor.downgrade(), fs, kernelspec, window, cx));
        cx.update_global::<BabelSessionRegistry, _>(|registry, _| {
            registry.sessions.insert(key, session.clone());
        });
        session
    };

    let anchor_range = {
        let snapshot = editor.read(cx).buffer().read(cx).snapshot(cx);
        let max_row = snapshot.max_point().row;
        let start_row = (block.code_start_line as u32).min(max_row);
        let end_row = (block.end_line as u32).min(max_row);
        let end_col = snapshot.line_len(multi_buffer::MultiBufferRow(end_row));
        snapshot.anchor_before(Point::new(start_row, 0))
            ..snapshot.anchor_after(Point::new(end_row, end_col))
    };

    session.update(cx, |session, cx| {
        session.execute(code.to_string(), anchor_range, None, false, window, cx);
    });
    true
}

fn find_kernelspec_for_language(
    store: &Entity<ReplStore>,
    worktree_id: WorktreeId,
    canonical_lang: &str,
    cx: &App,
) -> Option<KernelSpecification> {
    let store_read = store.read(cx);
    store_read
        .kernel_specifications_for_worktree(worktree_id)
        .find(|spec| {
            spec.has_ipykernel()
                && spec
                    .language()
                    .as_ref()
                    .eq_ignore_ascii_case(canonical_lang)
        })
        .cloned()
}

fn normalize_babel_language(lang: &str) -> String {
    match lang.to_ascii_lowercase().as_str() {
        "py" | "python" | "python3" | "jupyter-python" => "python".to_string(),
        "sh" | "bash" | "shell" | "zsh" => "bash".to_string(),
        "jl" | "julia" | "jupyter-julia" => "julia".to_string(),
        "r" | "jupyter-r" => "r".to_string(),
        "js" | "javascript" | "node" => "javascript".to_string(),
        other => other.to_string(),
    }
}

fn prepend_var_bindings(block: &SrcBlock) -> String {
    if block.header_args.vars.is_empty() {
        return block.code.clone();
    }
    let lang = normalize_babel_language(&block.language);
    let mut preamble = String::new();
    for (name, value) in &block.header_args.vars {
        let formatted_val = if value.parse::<f64>().is_ok()
            || matches!(value.as_str(), "True" | "False" | "true" | "false")
        {
            value.clone()
        } else {
            format!("\"{}\"", value.replace('"', "\\\""))
        };
        match lang.as_str() {
            "python" | "julia" => preamble.push_str(&format!("{name} = {formatted_val}\n")),
            "r" => preamble.push_str(&format!("{name} <- {formatted_val}\n")),
            "bash" => preamble.push_str(&format!("{name}={formatted_val}\n")),
            "javascript" => preamble.push_str(&format!("const {name} = {formatted_val};\n")),
            _ => {}
        }
    }
    format!("{preamble}{}", block.code)
}

async fn run_subprocess_babel(language: &str, code: &str, cwd: &Path) -> Result<String> {
    let (program, args): (&str, Vec<&str>) = match language {
        "python" => ("python3", vec!["-c", code]),
        "bash" => ("bash", vec!["-lc", code]),
        "julia" => ("julia", vec!["-e", code]),
        "r" => ("Rscript", vec!["-e", code]),
        "javascript" => ("node", vec!["-e", code]),
        other => anyhow::bail!("no local Org-Babel runner configured for `{other}`"),
    };

    let output = util::command::new_command(program)
        .args(args)
        .current_dir(cwd)
        .output()
        .await
        .with_context(|| format!("failed to invoke `{program}`"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        anyhow::bail!("{}", stderr.trim());
    }
    if stdout.is_empty() && !stderr.is_empty() {
        Ok(stderr.into_owned())
    } else {
        Ok(stdout.into_owned())
    }
}
