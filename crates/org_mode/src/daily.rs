use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use chrono::{Duration, Local, NaiveDate};
use gpui::{App, WeakEntity, Window};
use org_core::parse_org_note;
use uuid::Uuid;
use workspace::Workspace;

use crate::{open_note_location, show_status_toast, vault_store::OrgVaultStore};

pub fn daily_note_path(vault_root: &Path, date: NaiveDate) -> PathBuf {
    vault_root
        .join("daily")
        .join(format!("{}.org", date.format("%Y-%m-%d")))
}

pub fn parse_daily_note_date(path: &Path) -> Option<NaiveDate> {
    let stem = path.file_stem()?.to_str()?;
    NaiveDate::parse_from_str(stem, "%Y-%m-%d").ok()
}

pub fn build_daily_note_template(vault_root: &Path, date: NaiveDate) -> String {
    let id = Uuid::new_v4();
    let title = date.format("%Y-%m-%d %A").to_string();
    let prev_date = date - Duration::days(1);
    let next_date = date + Duration::days(1);

    // Carry over unfinished TODOs from yesterday's daily note if present.
    let mut carried_tasks = Vec::new();
    let yesterday_path = daily_note_path(vault_root, prev_date);
    if let Ok(yesterday_content) = std::fs::read_to_string(&yesterday_path) {
        let yesterday_doc = parse_org_note(&yesterday_path, &yesterday_content);
        for heading in &yesterday_doc.headings {
            if let Some(todo_state) = &heading.todo_state
                && !heading.todo_is_done
            {
                let prio = heading
                    .priority
                    .map(|p| format!("[#{p}] "))
                    .unwrap_or_default();
                let tags = if heading.tags.is_empty() {
                    String::new()
                } else {
                    format!(" :{}:", heading.tags.join(":"))
                };
                carried_tasks.push(format!(
                    "** {todo_state} {prio}{}{tags}",
                    heading.title
                ));
            }
        }
    }

    let carried_section = if carried_tasks.is_empty() {
        "** TODO ".to_string()
    } else {
        carried_tasks.join("\n")
    };

    format!(
        ":PROPERTIES:\n:ID: {id}\n:END:\n#+TITLE: {title}\n#+FILETAGS: :daily:\n#+DATE: <{}>\n\n[[{}][← Previous]] · [[{}][Next →]]\n\n* Focus & Tasks\n{carried_section}\n\n* Notes\n\n* Log\n",
        date.format("%Y-%m-%d %a"),
        prev_date.format("%Y-%m-%d"),
        next_date.format("%Y-%m-%d"),
    )
}

pub fn ensure_daily_note(vault_root: &Path, date: NaiveDate) -> Result<PathBuf> {
    let path = daily_note_path(vault_root, date);
    if !path.exists() {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create {}", parent.display()))?;
        }
        let template = build_daily_note_template(vault_root, date);
        std::fs::write(&path, template)
            .with_context(|| format!("failed to write {}", path.display()))?;
    }
    Ok(path)
}

pub fn open_daily_note_for_date(
    workspace: WeakEntity<Workspace>,
    date: NaiveDate,
    window: &mut Window,
    cx: &mut App,
) {
    let Some(workspace_entity) = workspace.upgrade() else {
        return;
    };
    let workspace_id = workspace_entity.entity_id();
    let Some(store) = OrgVaultStore::for_workspace(workspace_id, cx) else {
        return;
    };
    let Some(vault_root) = store.read(cx).vault_root().map(Path::to_path_buf) else {
        show_status_toast(&workspace, "Open a folder to use Org Daily Notes.", cx);
        return;
    };

    match ensure_daily_note(&vault_root, date) {
        Ok(path) => {
            if let Ok(content) = std::fs::read_to_string(&path) {
                store.update(cx, |store, cx| {
                    store.upsert_immediate(path.clone(), &content, cx);
                });
            }
            open_note_location(workspace, path, None, false, window, cx);
        }
        Err(err) => {
            show_status_toast(&workspace, format!("Daily note error: {err:#}"), cx);
        }
    }
}

pub fn open_today_daily_note(
    workspace: WeakEntity<Workspace>,
    window: &mut Window,
    cx: &mut App,
) {
    open_daily_note_for_date(workspace, Local::now().date_naive(), window, cx);
}

pub fn open_adjacent_daily_note(
    workspace: WeakEntity<Workspace>,
    day_delta: i64,
    window: &mut Window,
    cx: &mut App,
) {
    let base_date = workspace
        .upgrade()
        .and_then(|ws| OrgVaultStore::for_workspace(ws.entity_id(), cx))
        .and_then(|store| {
            store
                .read(cx)
                .active_note_path()
                .and_then(parse_daily_note_date)
        })
        .unwrap_or_else(|| Local::now().date_naive());
    let target_date = base_date + Duration::days(day_delta);
    open_daily_note_for_date(workspace, target_date, window, cx);
}
