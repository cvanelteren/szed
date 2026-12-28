use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use gpui::{App, AppContext as _, WeakEntity, Window};
use org_core::{TypstExportOptions, export_org_to_typst, parse_note};
use workspace::Workspace;

use crate::{active_editor_and_text, show_status_toast};

fn typst_scratch_path(org_path: &Path) -> Result<PathBuf> {
    let parent = org_path
        .parent()
        .context("active org file has no parent directory")?;
    let cache_dir = parent.join(".szed-typst-cache");
    std::fs::create_dir_all(&cache_dir)
        .with_context(|| format!("failed to create {}", cache_dir.display()))?;
    let stem = org_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("document");
    Ok(cache_dir.join(format!("{stem}.typ")))
}

pub fn transpile_org_file_to_typst(org_path: &Path, content: &str) -> Result<PathBuf> {
    let doc = parse_note(org_path, content);
    let typst_source = export_org_to_typst(&doc, &TypstExportOptions::default());
    let typ_path = typst_scratch_path(org_path)?;
    std::fs::write(&typ_path, typst_source)
        .with_context(|| format!("failed to write {}", typ_path.display()))?;
    Ok(typ_path)
}

/// Transpiles the active `.org` document to `.typ` and opens it in `szed`'s existing
/// `extensions/typst-sync` live Typst preview pane (`typst-preview://...`).
pub fn open_typst_live_preview(
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((_, org_path, content)) = active_editor_and_text(&workspace, cx) else {
        show_status_toast(&workspace, "Open an Org note to preview with Typst.", cx);
        return;
    };

    match transpile_org_file_to_typst(&org_path, &content) {
        Ok(typ_path) => {
            let uri = format!("typst-preview://{}", typ_path.display());
            extension_views::open_custom_view_in_workspace(
                workspace.clone(),
                "typst-preview".to_string(),
                uri,
                true,
                window,
                cx,
            );
            show_status_toast(
                &workspace,
                format!("Opened Typst live preview ({})", typ_path.display()),
                cx,
            );
        }
        Err(err) => {
            show_status_toast(&workspace, format!("Typst export failed: {err:#}"), cx);
        }
    }
}

/// Transpiles the active `.org` document to `.typ`, compiles a `.pdf` next to the note
/// using `typst compile`, and opens the PDF in `szed`'s native `pdf-viewer` pane.
pub fn export_org_to_pdf(
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    let Some((_, org_path, content)) = active_editor_and_text(&workspace, cx) else {
        show_status_toast(&workspace, "Open an Org note to export to PDF.", cx);
        return;
    };

    let typ_path = match transpile_org_file_to_typst(&org_path, &content) {
        Ok(path) => path,
        Err(err) => {
            show_status_toast(&workspace, format!("Typst transpile failed: {err:#}"), cx);
            return;
        }
    };

    let pdf_path = org_path.with_extension("pdf");
    let root_dir = org_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));

    show_status_toast(&workspace, "Compiling Org document via Typst...", cx);

    let compile_task = cx.background_spawn(async move {
            let output = util::command::new_command("typst")
                .args([
                    "compile",
                    "--root",
                    &root_dir.to_string_lossy(),
                    &typ_path.to_string_lossy(),
                    &pdf_path.to_string_lossy(),
                ])
                .output()
                .await
                .context("failed to invoke `typst compile` (is `typst` installed on PATH?)")?;

            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                anyhow::bail!("typst compile failed: {}", stderr.trim());
            }
            anyhow::Ok(pdf_path)
    });

    window
        .spawn(cx, async move |cx| {
            match compile_task.await {
                Ok(pdf_path) => {
                    let _ = cx.update(|window, cx| {
                        let uri = format!("pdf://{}", pdf_path.display());
                        extension_views::open_custom_view_in_workspace(
                            workspace.clone(),
                            "pdf".to_string(),
                            uri,
                            true,
                            window,
                            cx,
                        );
                        show_status_toast(
                            &workspace,
                            format!("Exported PDF: {}", pdf_path.display()),
                            cx,
                        );
                    });
                }
                Err(err) => {
                    let _ = cx.update(|_, cx| {
                        show_status_toast(&workspace, format!("PDF export error: {err:#}"), cx);
                    });
                }
            }
        })
        .detach();
}
