use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, Context, Entity, EntityId, EventEmitter, Global, Subscription, Task, WeakEntity,
    prelude::*,
};
use language::BufferEvent;
use org_core::{NoteFormat, OrgDocument, VaultIndex};
use project::{Event as ProjectEvent, Project};
use workspace::Workspace;

const BUFFER_REINDEX_DEBOUNCE: Duration = Duration::from_millis(150);

#[derive(Debug, Clone)]
pub enum OrgVaultEvent {
    Updated,
    ActiveNoteChanged,
}

#[derive(Default)]
struct WorkspaceVaultRegistry {
    stores: HashMap<EntityId, Entity<OrgVaultStore>>,
}

impl Global for WorkspaceVaultRegistry {}

pub struct OrgVaultStore {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    index: Arc<VaultIndex>,
    vault_root: Option<PathBuf>,
    active_note_path: Option<PathBuf>,
    active_cursor_line: usize,
    is_scanning: bool,
    scan_task: Option<Task<()>>,
    debounce_task: Option<Task<()>>,
    _buffer_subscription: Option<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<OrgVaultEvent> for OrgVaultStore {}

impl OrgVaultStore {
    pub fn init_global(cx: &mut App) {
        if !cx.has_global::<WorkspaceVaultRegistry>() {
            cx.set_global(WorkspaceVaultRegistry::default());
        }
    }

    pub fn for_workspace(workspace_id: EntityId, cx: &App) -> Option<Entity<Self>> {
        cx.try_global::<WorkspaceVaultRegistry>()
            .and_then(|registry| registry.stores.get(&workspace_id).cloned())
    }

    pub fn register_for_workspace(
        workspace: &Workspace,
        workspace_entity: &Entity<Workspace>,
        cx: &mut App,
    ) -> Entity<Self> {
        Self::init_global(cx);
        let workspace_id = workspace_entity.entity_id();
        if let Some(existing) = Self::for_workspace(workspace_id, cx) {
            return existing;
        }
        let project = workspace.project().clone();
        let store = cx.new(|cx| Self::new(workspace_entity.downgrade(), project, cx));
        cx.update_global::<WorkspaceVaultRegistry, _>(|registry, _| {
            registry.stores.insert(workspace_id, store.clone());
        });
        store
    }

    pub fn unregister_workspace(workspace_id: EntityId, cx: &mut App) {
        if cx.has_global::<WorkspaceVaultRegistry>() {
            cx.update_global::<WorkspaceVaultRegistry, _>(|registry, _| {
                registry.stores.remove(&workspace_id);
            });
        }
    }

    fn new(
        workspace: WeakEntity<Workspace>,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Self {
        let vault_root = detect_vault_root(&project, cx);
        let project_sub = cx.subscribe(&project, |this, _, event: &ProjectEvent, cx| match event {
            ProjectEvent::WorktreeAdded(_)
            | ProjectEvent::WorktreeRemoved(_)
            | ProjectEvent::WorktreeUpdatedEntries(_, _) => {
                this.schedule_full_scan(cx);
            }
            _ => {}
        });

        let mut store = Self {
            workspace,
            project,
            index: Arc::new(VaultIndex::new(vault_root.clone().unwrap_or_default())),
            vault_root,
            active_note_path: None,
            active_cursor_line: 0,
            is_scanning: false,
            scan_task: None,
            debounce_task: None,
            _buffer_subscription: None,
            _subscriptions: vec![project_sub],
        };
        store.schedule_full_scan(cx);
        store
    }

    pub fn index(&self) -> &Arc<VaultIndex> {
        &self.index
    }

    pub fn vault_root(&self) -> Option<&Path> {
        self.vault_root.as_deref()
    }

    pub fn active_note_path(&self) -> Option<&Path> {
        self.active_note_path.as_deref()
    }

    pub fn active_cursor_line(&self) -> usize {
        self.active_cursor_line
    }

    pub fn active_document(&self) -> Option<&OrgDocument> {
        let path = self.active_note_path.as_deref()?;
        self.index.document(path)
    }

    pub fn is_scanning(&self) -> bool {
        self.is_scanning
    }

    pub fn workspace(&self) -> &WeakEntity<Workspace> {
        &self.workspace
    }

    pub fn set_active_editor_context(
        &mut self,
        path: Option<PathBuf>,
        cursor_line: usize,
        buffer: Option<Entity<language::Buffer>>,
        cx: &mut Context<Self>,
    ) {
        let path_changed = self.active_note_path != path;
        let line_changed = self.active_cursor_line != cursor_line;
        self.active_note_path = path.clone();
        self.active_cursor_line = cursor_line;

        if path_changed {
            self._buffer_subscription = buffer.and_then(|buf| {
                let note_path = path.clone()?;
                if NoteFormat::from_path(&note_path).is_none() {
                    return None;
                }
                Some(cx.subscribe(&buf, move |this, buf, event: &BufferEvent, cx| {
                    if matches!(event, BufferEvent::Edited { .. } | BufferEvent::Saved) {
                        let text = buf.read(cx).text();
                        this.schedule_buffer_upsert(note_path.clone(), text, cx);
                    }
                }))
            });
        }

        if path_changed || line_changed {
            cx.emit(OrgVaultEvent::ActiveNoteChanged);
            cx.notify();
        }
    }

    pub fn schedule_buffer_upsert(
        &mut self,
        path: PathBuf,
        content: String,
        cx: &mut Context<Self>,
    ) {
        if NoteFormat::from_path(&path).is_none() {
            return;
        }
        self.debounce_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(BUFFER_REINDEX_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| {
                let mut updated = (*this.index).clone();
                updated.upsert_document(path, &content);
                this.index = Arc::new(updated);
                cx.emit(OrgVaultEvent::Updated);
                cx.notify();
            });
        }));
    }

    pub fn upsert_immediate(&mut self, path: PathBuf, content: &str, cx: &mut Context<Self>) {
        if NoteFormat::from_path(&path).is_none() {
            return;
        }
        let mut updated = (*self.index).clone();
        updated.upsert_document(path, content);
        self.index = Arc::new(updated);
        cx.emit(OrgVaultEvent::Updated);
        cx.notify();
    }

    pub fn schedule_full_scan(&mut self, cx: &mut Context<Self>) {
        let roots = collect_worktree_roots(&self.project, cx);
        self.vault_root = roots.first().cloned();
        let primary_root = match self.vault_root.clone() {
            Some(root) => root,
            None => return,
        };

        self.is_scanning = true;
        cx.notify();

        self.scan_task = Some(cx.spawn(async move |this, cx| {
            let scanned = cx
                .background_spawn(async move {
                    let mut combined = VaultIndex::scan_directory(&primary_root);
                    for extra_root in roots.into_iter().skip(1) {
                        let extra = VaultIndex::scan_directory(&extra_root);
                        for doc in extra.documents() {
                            combined.upsert_document(doc.path.clone(), &doc.raw_text);
                        }
                    }
                    Arc::new(combined)
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                this.index = scanned;
                this.is_scanning = false;
                cx.emit(OrgVaultEvent::Updated);
                cx.notify();
            });
        }));
    }
}

fn collect_worktree_roots(project: &Entity<Project>, cx: &App) -> Vec<PathBuf> {
    project
        .read(cx)
        .visible_worktrees(cx)
        .map(|wt| wt.read(cx).abs_path().to_path_buf())
        .collect()
}

fn detect_vault_root(project: &Entity<Project>, cx: &App) -> Option<PathBuf> {
    collect_worktree_roots(project, cx).into_iter().next()
}
