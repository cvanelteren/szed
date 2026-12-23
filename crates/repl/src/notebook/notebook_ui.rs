#![allow(unused, dead_code)]
use std::future::Future;
use std::{path::PathBuf, sync::Arc};

use anyhow::{Context as _, Result};
use client::proto::ViewId;
use collections::HashMap;
use editor::DisplayPoint;
use futures::FutureExt;
use futures::future::Shared;
use gpui::{
    AnyElement, App, Entity, EventEmitter, FocusHandle, Focusable, KeyContext, ListScrollEvent,
    ListState, Point, Task, TaskExt, actions, list, prelude::*,
};
use jupyter_protocol::JupyterKernelspec;
use language::{Language, LanguageRegistry};
use log;
use project::{DirectoryLister, Project, ProjectEntryId, ProjectPath};
use settings::Settings as _;
use ui::{
    CommonAnimationExt, ContextMenu, DropdownMenu, DropdownStyle, KeyBinding, PopoverMenu, Tooltip,
    prelude::*,
};
use util::ResultExt as _;
use util::rel_path::RelPath;
use workspace::item::{ItemEvent, SaveOptions, TabContentParams};
use workspace::searchable::SearchableItemHandle;
use workspace::{Item, ItemHandle, OpenOptions, Pane, ProjectItem, ToolbarItemLocation, Workspace};

use super::{
    Cell, CellEvent, CellPosition, MarkdownCellEvent, OutputLayout, RefreshVariables,
    RenderableCell, ToggleVariableExplorer, VariableDetailResponse, VariableExplorer,
    VariableExplorerEvent, VariableListPayload, inspector_for_language, parse_inspection_response,
};

use nbformat::v4::CellId;
use nbformat::v4::Metadata as NotebookMetadata;
use serde_json;
use uuid::Uuid;

use crate::components::{KernelPickerDelegate, KernelSelector};
use crate::kernels::{
    Kernel, KernelSession, KernelSpecification, KernelStatus, LocalKernelSpecification,
    NativeKernelSpecification, NativeRunningKernel, RemoteRunningKernel, SshRunningKernel,
    WslRunningKernel,
};
use crate::notebook::MovementDirection;
use crate::repl_store::ReplStore;

use jupyter_protocol::{
    ExecuteRequest, ExecutionState, InputReply, JupyterMessage, JupyterMessageContent, ReplyStatus,
};
use picker::Picker;
use ui::PopoverMenuHandle;
use zed_actions::editor::{MoveDown, MoveUp};
use zed_actions::notebook::{
    AddCodeBlock, AddCodeBlockAbove, AddMarkdownBlock, AddMarkdownBlockAbove, ClearCellOutput,
    ClearOutputs, ConvertToCode, ConvertToMarkdown, CopyCell, CutCell, DeleteCell,
    EnterCommandMode, EnterEditMode, InterruptKernel, MergeCellBelow, MoveCellDown, MoveCellUp,
    NewNotebook, NotebookMoveDown, NotebookMoveUp, OpenNotebook, PasteCellBelow, RestartKernel,
    Run, RunAll, RunAllAbove, RunAllBelow, RunAndAdvance,
};

actions!(
    notebook,
    [
        /// Place cell outputs below each code cell.
        SetOutputBelow,
        /// Place cell outputs to the right of each code cell.
        SetOutputRight,
        /// Place cell outputs to the left of each code cell.
        SetOutputLeft,
    ]
);

/// Whether the notebook is in command mode (navigating cells) or edit mode (editing a cell).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NotebookMode {
    Command,
    Edit,
}

#[derive(PartialEq, Eq)]
enum SelectionMode {
    SelectOnly,
    SelectAndMove,
}

pub(crate) const MEDIUM_SPACING_SIZE: f32 = 12.0;
pub(crate) const GUTTER_WIDTH: f32 = 19.0;
pub(crate) const CODE_BLOCK_INSET: f32 = MEDIUM_SPACING_SIZE;
pub(crate) const CONTROL_SIZE: f32 = 20.0;

const NOTEBOOK_EXTENSION: &str = "ipynb";

pub fn init(cx: &mut App) {
    workspace::register_project_item::<NotebookEditor>(cx);
    cx.observe_new(|workspace: &mut Workspace, _window, _cx| {
        workspace.register_action(new_jupyter_notebook);
    })
    .detach();
}

pub(crate) fn default_new_notebook_json() -> Result<String> {
    let cell_id = Uuid::new_v4().to_string();
    let notebook = serde_json::json!({
        "cells": [
            {
                "cell_type": "code",
                "execution_count": null,
                "id": cell_id,
                "metadata": {},
                "outputs": [],
                "source": []
            }
        ],
        "metadata": {
            "kernelspec": {
                "display_name": "Python 3",
                "language": "python",
                "name": "python3"
            },
            "language_info": {
                "name": "python"
            }
        },
        "nbformat": 4,
        "nbformat_minor": 5
    });
    serde_json::to_string_pretty(&notebook).context("Failed to serialize new notebook template")
}

fn next_available_notebook_path(
    project: &Entity<Project>,
    worktree_id: project::WorktreeId,
    cx: &App,
) -> ProjectPath {
    let project_ref = project.read(cx);
    for suffix in 0..10_000usize {
        let filename = if suffix == 0 {
            "untitled.ipynb".to_string()
        } else {
            format!("untitled-{suffix}.ipynb")
        };
        if let Ok(rel_path) = RelPath::from_unix_str(&filename) {
            let candidate = ProjectPath {
                worktree_id,
                path: rel_path.into(),
            };
            if project_ref.entry_for_path(&candidate, cx).is_none() {
                return candidate;
            }
        }
    }
    ProjectPath {
        worktree_id,
        path: RelPath::from_unix_str(&format!("untitled-{}.ipynb", Uuid::new_v4()))
            .expect("uuid notebook path should be valid")
            .into(),
    }
}

pub fn new_jupyter_notebook(
    workspace: &mut Workspace,
    _: &NewNotebook,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let project = workspace.project().clone();
    let target_worktree_id = project
        .read(cx)
        .visible_worktrees(cx)
        .find(|worktree| !worktree.read(cx).is_single_file())
        .map(|worktree| worktree.read(cx).id());

    if let Some(worktree_id) = target_worktree_id {
        let project_path = next_available_notebook_path(&project, worktree_id, cx);
        cx.spawn_in(window, async move |workspace, cx| {
            let content = default_new_notebook_json()?;
            let _created = project
                .update(cx, |project, cx| {
                    project.create_entry(project_path.clone(), false, cx)
                })
                .await?;
            let buffer = project
                .update(cx, |project, cx| {
                    project.open_buffer(project_path.clone(), cx)
                })
                .await?;
            buffer.update(cx, |buffer, cx| buffer.set_text(content, cx));
            project
                .update(cx, |project, cx| project.save_buffer(buffer, cx))
                .await?;
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_path(project_path, None, true, window, cx)
                })?
                .await?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    } else {
        let fs = project.read(cx).fs().clone();
        let lister = DirectoryLister::Local(project, fs.clone());
        let prompt =
            workspace.prompt_for_new_path(lister, Some("untitled.ipynb".to_string()), window, cx);
        cx.spawn_in(window, async move |workspace, cx| {
            let Ok(Some(mut paths)) = prompt.await else {
                return anyhow::Ok(());
            };
            let Some(mut abs_path) = paths.pop() else {
                return anyhow::Ok(());
            };
            if abs_path.extension().and_then(|ext| ext.to_str()) != Some(NOTEBOOK_EXTENSION) {
                abs_path.set_extension(NOTEBOOK_EXTENSION);
            }
            let content = default_new_notebook_json()?;
            fs.atomic_write(abs_path.clone(), content).await?;
            workspace
                .update_in(cx, |workspace, window, cx| {
                    workspace.open_abs_path(abs_path, OpenOptions::default(), window, cx)
                })?
                .await?;
            anyhow::Ok(())
        })
        .detach_and_log_err(cx);
    }
}

pub struct NotebookEditor {
    languages: Arc<LanguageRegistry>,
    project: Entity<Project>,
    worktree_id: project::WorktreeId,
    focus_handle: FocusHandle,
    notebook_item: Entity<NotebookItem>,
    notebook_language: Shared<Task<Option<Arc<Language>>>>,
    remote_id: Option<ViewId>,
    cell_list: ListState,
    notebook_mode: NotebookMode,
    output_layout: OutputLayout,
    selected_cell_index: usize,
    cell_order: Vec<CellId>,
    original_cell_order: Vec<CellId>,
    cell_map: HashMap<CellId, Cell>,
    clipboard_cell: Option<nbformat::v4::Cell>,
    has_unsaved_changes: bool,
    save_generation: u64,
    kernel: Kernel,
    kernel_specification: Option<KernelSpecification>,
    execution_requests: HashMap<String, CellId>,
    kernel_picker_handle: PopoverMenuHandle<Picker<KernelPickerDelegate>>,
    variable_explorer: Entity<VariableExplorer>,
    variable_inspection_requests: HashMap<String, PendingVariableInspection>,
    active_variable_list_request: Option<String>,
    variable_refresh_queued: bool,
}

enum PendingVariableInspection {
    List {
        stream_output: String,
    },
    Detail {
        variable_name: String,
        stream_output: String,
    },
}

enum SaveDestination {
    CurrentPath,
    NewPath(ProjectPath),
}

impl NotebookEditor {
    pub fn new(
        project: Entity<Project>,
        notebook_item: Entity<NotebookItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();

        let languages = project.read(cx).languages().clone();
        let language_name = notebook_item.read(cx).language_name();
        let worktree_id = notebook_item.read(cx).project_path.worktree_id;

        let notebook_language = notebook_item.read(cx).notebook_language();
        let notebook_language = cx
            .spawn_in(window, async move |_, _| notebook_language.await)
            .shared();

        let mut cell_order = vec![]; // Vec<CellId>
        let mut cell_map = HashMap::default(); // HashMap<CellId, Cell>

        let cell_count = notebook_item.read(cx).notebook.cells.len();
        for index in 0..cell_count {
            let cell = notebook_item.read(cx).notebook.cells[index].clone();
            let cell_id = cell.id();
            cell_order.push(cell_id.clone());
            let cell_entity = Cell::load(&cell, &languages, notebook_language.clone(), window, cx);
            Self::subscribe_cell(&cell_id, &cell_entity, window, cx);
            cell_map.insert(cell_id.clone(), cell_entity);
        }

        let notebook_handle = cx.entity().downgrade();
        let cell_count = cell_order.len();

        let this = cx.entity();
        let cell_list = ListState::new(cell_count, gpui::ListAlignment::Top, px(1000.));

        let variable_explorer = cx.new(|cx| VariableExplorer::new(window, cx));
        cx.subscribe(
            &variable_explorer,
            |this, _explorer, event, cx| match event {
                VariableExplorerEvent::RefreshRequested => {
                    this.refresh_variables(cx);
                }
                VariableExplorerEvent::InspectVariableRequested(variable_name) => {
                    this.inspect_variable(variable_name.clone(), cx);
                }
                VariableExplorerEvent::CloseRequested => {
                    this.set_variable_explorer_open(false, cx);
                }
            },
        )
        .detach();
        cx.observe(&variable_explorer, |_this, _explorer, cx| {
            cx.notify();
        })
        .detach();

        let mut editor = Self {
            project,
            languages: languages.clone(),
            worktree_id,
            focus_handle,
            notebook_item: notebook_item.clone(),
            notebook_language,
            remote_id: None,
            cell_list,
            notebook_mode: NotebookMode::Command,
            output_layout: OutputLayout::Below,
            selected_cell_index: 0,
            cell_order: cell_order.clone(),
            original_cell_order: cell_order.clone(),
            cell_map: cell_map.clone(),
            clipboard_cell: None,
            has_unsaved_changes: false,
            save_generation: 0,
            kernel: Kernel::Shutdown,
            kernel_specification: None,
            execution_requests: HashMap::default(),
            kernel_picker_handle: PopoverMenuHandle::default(),
            variable_explorer,
            variable_inspection_requests: HashMap::default(),
            active_variable_list_request: None,
            variable_refresh_queued: false,
        };
        editor.launch_kernel(window, cx);
        editor.refresh_language(cx);
        editor.refresh_kernelspecs(cx);
        editor.sync_variable_explorer_kernel_state(cx);

        cx.subscribe(&notebook_item, |this, _item, _event, cx| {
            this.refresh_language(cx);
        })
        .detach();

        editor
    }

    fn refresh_kernelspecs(&mut self, cx: &mut Context<Self>) {
        let store = ReplStore::global(cx);
        let project = self.project.clone();
        let worktree_id = self.worktree_id;

        let refresh_task = store.update(cx, |store, cx| {
            store.refresh_python_kernelspecs(worktree_id, &project, cx)
        });

        cx.background_spawn(refresh_task).detach_and_log_err(cx);
    }

    fn refresh_language(&mut self, cx: &mut Context<Self>) {
        let notebook_language = self.notebook_item.read(cx).notebook_language();
        let task = cx.spawn(async move |this, cx| {
            let language = notebook_language.await;
            if let Some(this) = this.upgrade() {
                this.update(cx, |this, cx| {
                    for cell in this.cell_map.values() {
                        if let Cell::Code(code_cell) = cell {
                            code_cell.update(cx, |cell, cx| {
                                cell.set_language(language.clone(), cx);
                            });
                        }
                    }
                });
            }
            language
        });
        self.notebook_language = task.shared();
    }

    fn has_structural_changes(&self) -> bool {
        self.cell_order != self.original_cell_order
    }

    fn has_content_changes(&self, cx: &App) -> bool {
        self.cell_map.values().any(|cell| cell.is_dirty(cx))
    }

    pub fn to_notebook(&self, cx: &App) -> nbformat::v4::Notebook {
        let cells: Vec<nbformat::v4::Cell> = self
            .cell_order
            .iter()
            .filter_map(|cell_id| {
                self.cell_map
                    .get(cell_id)
                    .map(|cell| cell.to_nbformat_cell(cx))
            })
            .collect();

        let metadata = self.notebook_item.read(cx).notebook.metadata.clone();

        nbformat::v4::Notebook {
            metadata,
            nbformat: 4,
            nbformat_minor: 5,
            cells,
        }
    }

    pub fn mark_as_saved(&mut self, cx: &mut Context<Self>) {
        self.original_cell_order = self.cell_order.clone();
        self.has_unsaved_changes = false;

        for cell in self.cell_map.values() {
            match cell {
                Cell::Code(code_cell) => {
                    code_cell.update(cx, |code_cell, cx| {
                        let editor = code_cell.editor();
                        editor.update(cx, |editor, cx| {
                            editor.buffer().update(cx, |buffer, cx| {
                                if let Some(buf) = buffer.as_singleton() {
                                    buf.update(cx, |b, cx| {
                                        let version = b.version();
                                        b.did_save(version, None, cx);
                                    });
                                }
                            });
                        });
                    });
                }
                Cell::Markdown(markdown_cell) => {
                    markdown_cell.update(cx, |markdown_cell, cx| {
                        let editor = markdown_cell.editor();
                        editor.update(cx, |editor, cx| {
                            editor.buffer().update(cx, |buffer, cx| {
                                if let Some(buf) = buffer.as_singleton() {
                                    buf.update(cx, |b, cx| {
                                        let version = b.version();
                                        b.did_save(version, None, cx);
                                    });
                                }
                            });
                        });
                    });
                }
                Cell::Raw(_) => {}
            }
        }
        cx.notify();
    }

    fn save_impl(
        &mut self,
        destination: SaveDestination,
        project: Entity<Project>,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let notebook = self.to_notebook(cx);
        let project_path = self.notebook_item.read(cx).project_path.clone();
        let save_generation = self.save_generation;

        cx.spawn(async move |this, cx| {
            let json = cx
                .background_spawn(async move {
                    serde_json::to_string_pretty(&notebook)
                        .context("Failed to serialize notebook")
                })
                .await?;
            let buffer = project
                .update(cx, |project, cx| project.open_buffer(project_path, cx))
                .await?;
            buffer.update(cx, |buffer, cx| buffer.set_text(json, cx));

            match destination {
                SaveDestination::CurrentPath => {
                    project
                        .update(cx, |project, cx| project.save_buffer(buffer, cx))
                        .await?;
                }
                SaveDestination::NewPath(new_path) => {
                    project
                        .update(cx, |project, cx| {
                            project.save_buffer_as(buffer, new_path.clone(), cx)
                        })
                        .await?;

                    // The buffer now lives at the new path, so the notebook has
                    // to follow it or the next save writes to the old file.
                    let entry_id = project.read_with(cx, |project, cx| {
                        project.entry_for_path(&new_path, cx).map(|entry| entry.id)
                    });
                    this.update(cx, |this, cx| {
                        this.notebook_item.update(cx, |notebook_item, _| {
                            notebook_item.project_path = new_path;
                            if let Some(entry_id) = entry_id {
                                notebook_item.id = entry_id;
                            }
                        })
                    })?;
                }
            }

            this.update(cx, |this, cx| {
                if this.save_generation == save_generation {
                    this.mark_as_saved(cx);
                }
            })?;

            Ok(())
        })
    }

    fn launch_kernel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let spec = self.kernel_specification.clone().or_else(|| {
            ReplStore::global(cx)
                .read(cx)
                .active_kernelspec(self.worktree_id, None, cx)
        });

        let spec = spec.unwrap_or_else(|| {
            KernelSpecification::Jupyter(LocalKernelSpecification {
                name: "python3".to_string(),
                path: PathBuf::from("python3"),
                kernelspec: JupyterKernelspec {
                    argv: vec![
                        "python3".to_string(),
                        "-m".to_string(),
                        "ipykernel_launcher".to_string(),
                        "-f".to_string(),
                        "{connection_file}".to_string(),
                    ],
                    display_name: "Python 3".to_string(),
                    language: "python".to_string(),
                    interrupt_mode: None,
                    metadata: None,
                    env: None,
                },
            })
        });

        self.launch_kernel_with_spec(spec, window, cx);
    }

    fn launch_kernel_with_spec(
        &mut self,
        spec: KernelSpecification,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let entity_id = cx.entity_id();
        let working_directory = self
            .project
            .read(cx)
            .worktree_for_id(self.worktree_id, cx)
            .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
            .unwrap_or_else(std::env::temp_dir);
        let fs = self.project.read(cx).fs().clone();
        let view = cx.entity();

        self.kernel_specification = Some(spec.clone());

        self.notebook_item.update(cx, |item, cx| {
            let kernel_name = spec.name().to_string();
            let language = spec.language().to_string();

            let display_name = match &spec {
                KernelSpecification::Jupyter(s) => s.kernelspec.display_name.clone(),
                KernelSpecification::PythonEnv(s) => s.kernelspec.display_name.clone(),
                KernelSpecification::JupyterServer(s) => s.kernelspec.display_name.clone(),
                KernelSpecification::SshRemote(s) => s.kernelspec.display_name.clone(),
                KernelSpecification::WslRemote(s) => s.kernelspec.display_name.clone(),
            };

            let kernelspec_json = serde_json::json!({
                "display_name": display_name,
                "name": kernel_name,
                "language": language
            });

            if let Ok(k) = serde_json::from_value(kernelspec_json) {
                item.notebook.metadata.kernelspec = Some(k);
                cx.emit(());
            }
        });

        let kernel_task = match spec {
            KernelSpecification::Jupyter(local_spec) => NativeRunningKernel::new(
                NativeKernelSpecification::Jupyter(local_spec),
                entity_id,
                working_directory,
                fs,
                view,
                window,
                cx,
            ),
            KernelSpecification::PythonEnv(env_spec) => NativeRunningKernel::new(
                NativeKernelSpecification::PythonEnv(env_spec),
                entity_id,
                working_directory,
                fs,
                view,
                window,
                cx,
            ),
            KernelSpecification::JupyterServer(remote_spec) => {
                RemoteRunningKernel::new(remote_spec, working_directory, view, window, cx)
            }

            KernelSpecification::SshRemote(spec) => {
                let project = self.project.clone();
                SshRunningKernel::new(spec, working_directory, project, view, window, cx)
            }
            KernelSpecification::WslRemote(spec) => {
                WslRunningKernel::new(spec, entity_id, working_directory, fs, view, window, cx)
            }
        };

        let pending_kernel = cx
            .spawn(async move |this, cx| {
                let kernel = kernel_task.await;

                match kernel {
                    Ok(kernel) => {
                        this.update(cx, |editor, cx| {
                            editor.kernel = Kernel::RunningKernel(kernel);
                            editor.sync_variable_explorer_kernel_state(cx);
                            cx.notify();
                        })
                        .ok();
                    }
                    Err(err) => {
                        log::error!("Kernel failed to start: {:?}", err);
                        this.update(cx, |editor, cx| {
                            editor.kernel = Kernel::ErroredLaunch(err.to_string());
                            editor.sync_variable_explorer_kernel_state(cx);
                            cx.notify();
                        })
                        .ok();
                    }
                }
            })
            .shared();

        self.kernel = Kernel::StartingKernel(pending_kernel);
        self.sync_variable_explorer_kernel_state(cx);
        cx.notify();
    }

    // Note: Python environments are only detected as kernels if ipykernel is installed.
    // Users need to run `pip install ipykernel` (or `uv pip install ipykernel`) in their
    // virtual environment for it to appear in the kernel selector.
    // This happens because we have an ipykernel check inside the function python_env_kernel_specification in mod.rs L:121

    fn change_kernel(
        &mut self,
        spec: KernelSpecification,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Kernel::RunningKernel(kernel) = &mut self.kernel {
            kernel.force_shutdown(window, cx).detach();
        }

        self.execution_requests.clear();
        self.clear_all_pending_inputs(cx);
        self.reset_variable_explorer(cx);

        self.launch_kernel_with_spec(spec, window, cx);
    }

    fn restart_kernel(&mut self, _: &RestartKernel, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(spec) = self.kernel_specification.clone() {
            if let Kernel::RunningKernel(kernel) = &mut self.kernel {
                kernel.force_shutdown(window, cx).detach();
            }

            self.execution_requests.clear();
            self.clear_all_pending_inputs(cx);
            self.reset_variable_explorer(cx);
            self.kernel = Kernel::Restarting;
            self.sync_variable_explorer_kernel_state(cx);
            cx.notify();

            self.launch_kernel_with_spec(spec, window, cx);
        }
    }

    fn clear_all_pending_inputs(&self, cx: &mut Context<Self>) {
        for cell in self.cell_map.values() {
            if let Cell::Code(code_cell) = cell {
                code_cell.update(cx, |cell, cx| {
                    if cell.has_pending_input() {
                        cell.clear_pending_input();
                        cx.notify();
                    }
                });
            }
        }
    }

    fn send_stdin_reply(
        &mut self,
        value: String,
        parent_message: &JupyterMessage,
        _cx: &mut Context<Self>,
    ) {
        if let Kernel::RunningKernel(kernel) = &mut self.kernel {
            let reply = InputReply {
                value,
                status: ReplyStatus::Ok,
                error: None,
            };
            let message = reply.as_child_of(parent_message);
            kernel.stdin_tx().try_send(message).log_err();
        }
    }

    fn active_kernel_language(&self, cx: &App) -> Option<String> {
        if let Kernel::RunningKernel(kernel) = &self.kernel
            && let Some(info) = kernel.kernel_info()
            && !info.language_info.name.is_empty()
        {
            return Some(info.language_info.name.clone());
        }

        if let Some(spec) = &self.kernel_specification {
            let language = spec.language().to_string();
            if !language.is_empty() {
                return Some(language);
            }
        }

        self.notebook_item.read(cx).language_name()
    }

    fn sync_variable_explorer_kernel_state(&self, cx: &mut Context<Self>) {
        let status = self.kernel.status();
        let language = self.active_kernel_language(cx);
        self.variable_explorer.update(cx, |explorer, cx| {
            explorer.set_kernel_state(status, language, cx);
        });
    }

    fn reset_variable_explorer(&mut self, cx: &mut Context<Self>) {
        self.variable_inspection_requests.clear();
        self.active_variable_list_request = None;
        self.variable_refresh_queued = false;
        self.variable_explorer.update(cx, |explorer, cx| {
            explorer.reset(cx);
        });
    }

    fn toggle_variable_explorer(
        &mut self,
        _: &ToggleVariableExplorer,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let is_now_open = self
            .variable_explorer
            .update(cx, |explorer, cx| explorer.toggle(cx));
        if is_now_open && !self.variable_explorer.read(cx).has_fetched() {
            self.refresh_variables(cx);
        }
        cx.notify();
    }

    fn set_variable_explorer_open(&mut self, open: bool, cx: &mut Context<Self>) {
        self.variable_explorer
            .update(cx, |explorer, cx| explorer.set_open(open, cx));
        if open && !self.variable_explorer.read(cx).has_fetched() {
            self.refresh_variables(cx);
        }
        cx.notify();
    }

    fn handle_refresh_variables(
        &mut self,
        _: &RefreshVariables,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.refresh_variables(cx);
    }

    fn refresh_variables(&mut self, cx: &mut Context<Self>) {
        self.sync_variable_explorer_kernel_state(cx);

        if self.active_variable_list_request.is_some() {
            self.variable_refresh_queued = true;
            return;
        }

        let language = self
            .active_kernel_language(cx)
            .unwrap_or_else(|| "python".to_string());
        let Some(adapter) = inspector_for_language(&language) else {
            self.variable_explorer.update(cx, |explorer, cx| {
                explorer.set_unsupported_language(language, cx);
            });
            return;
        };

        let request = adapter.list_variables_request();
        let message: JupyterMessage = request.into();
        let msg_id = message.header.msg_id.clone();

        let send_result = match &mut self.kernel {
            Kernel::RunningKernel(kernel) => kernel
                .request_tx()
                .try_send(message)
                .map_err(|err| format!("Failed to send variable inspection request: {err}")),
            _ => return,
        };

        match send_result {
            Ok(()) => {
                self.variable_inspection_requests.insert(
                    msg_id.clone(),
                    PendingVariableInspection::List {
                        stream_output: String::new(),
                    },
                );
                self.active_variable_list_request = Some(msg_id);
                self.variable_explorer.update(cx, |explorer, cx| {
                    explorer.set_loading(true, cx);
                });
            }
            Err(error) => {
                log::warn!("notebook variable explorer: {error}");
                self.variable_explorer.update(cx, |explorer, cx| {
                    explorer.set_error(error, cx);
                });
            }
        }
    }

    fn inspect_variable(&mut self, variable_name: String, cx: &mut Context<Self>) {
        let language = self
            .active_kernel_language(cx)
            .unwrap_or_else(|| "python".to_string());
        let Some(adapter) = inspector_for_language(&language) else {
            self.variable_explorer.update(cx, |explorer, cx| {
                explorer.set_detail_error(
                    &variable_name,
                    format!("Detailed inspection is not supported for {language} kernels."),
                    cx,
                );
            });
            return;
        };

        let Some(request) = adapter.inspect_variable_request(&variable_name) else {
            return;
        };

        let message: JupyterMessage = request.into();
        let msg_id = message.header.msg_id.clone();

        let send_result = match &mut self.kernel {
            Kernel::RunningKernel(kernel) => kernel
                .request_tx()
                .try_send(message)
                .map_err(|err| format!("Failed to inspect variable `{variable_name}`: {err}")),
            _ => Err("Kernel is not running.".to_string()),
        };

        match send_result {
            Ok(()) => {
                self.variable_inspection_requests.insert(
                    msg_id,
                    PendingVariableInspection::Detail {
                        variable_name: variable_name.clone(),
                        stream_output: String::new(),
                    },
                );
                self.variable_explorer.update(cx, |explorer, cx| {
                    explorer.set_detail_loading(&variable_name, cx);
                });
            }
            Err(error) => {
                log::warn!("notebook variable explorer: {error}");
                self.variable_explorer.update(cx, |explorer, cx| {
                    explorer.set_detail_error(&variable_name, error, cx);
                });
            }
        }
    }

    fn interrupt_kernel(
        &mut self,
        _: &InterruptKernel,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Kernel::RunningKernel(kernel) = &self.kernel {
            let interrupt_request = jupyter_protocol::InterruptRequest {};
            let message: JupyterMessage = interrupt_request.into();
            kernel.request_tx().try_send(message).ok();
            self.clear_all_pending_inputs(cx);
            cx.notify();
        }
    }

    fn execute_cell(&mut self, cell_id: CellId, window: &mut Window, cx: &mut Context<Self>) {
        let code = if let Some(Cell::Code(cell)) = self.cell_map.get(&cell_id) {
            let editor = cell.read(cx).editor().clone();
            let buffer = editor.read(cx).buffer().read(cx);
            buffer
                .as_singleton()
                .map(|b| b.read(cx).text())
                .unwrap_or_default()
        } else {
            return;
        };

        let request = ExecuteRequest {
            code,
            allow_stdin: true,
            ..Default::default()
        };
        let message: JupyterMessage = request.into();
        let msg_id = message.header.msg_id.clone();

        let send_result = match &mut self.kernel {
            Kernel::RunningKernel(kernel) => kernel
                .request_tx()
                .try_send(message)
                .map_err(|err| format!("failed to send execute request to kernel (the kernel process may have died): {err}")),
            Kernel::StartingKernel(_) => Err("the kernel is still starting".to_string()),
            Kernel::ErroredLaunch(error) => Err(format!("the kernel failed to launch: {error}")),
            Kernel::ShuttingDown | Kernel::Shutdown => Err("the kernel is shut down".to_string()),
            Kernel::Restarting => Err("the kernel is restarting".to_string()),
        };

        if let Some(Cell::Code(cell)) = self.cell_map.get(&cell_id) {
            let mut modified = false;
            cell.update(cx, |cell, cx| {
                if cell.has_outputs() {
                    cell.clear_outputs();
                    modified = true;
                }
                if let Err(error) = &send_result {
                    cell.show_kernel_error(error, window, cx);
                    modified = true;
                } else {
                    cell.start_execution();
                }
                cx.notify();
            });
            if modified {
                self.save_generation = self.save_generation.wrapping_add(1);
            }
        }

        if let Err(error) = send_result {
            log::error!("notebook: cannot execute cell: {error}");
        } else {
            self.execution_requests.insert(msg_id, cell_id.clone());
        }
    }

    fn set_output_layout(&mut self, layout: OutputLayout, cx: &mut Context<Self>) {
        if self.output_layout == layout {
            return;
        }
        self.output_layout = layout;
        for cell in self.cell_map.values() {
            if let Cell::Code(code_cell) = cell {
                code_cell.update(cx, |cell, cx| {
                    cell.set_output_layout(layout);
                    cx.notify();
                });
            }
        }
        let count = self.cell_order.len();
        self.cell_list.reset(count);
        if count > 0 {
            self.cell_list
                .scroll_to_reveal_item(self.selected_cell_index.min(count - 1));
        }
        cx.notify();
    }

    fn get_selected_cell(&self) -> Option<&Cell> {
        self.cell_order
            .get(self.selected_cell_index)
            .and_then(|cell_id| self.cell_map.get(cell_id))
    }

    fn has_outputs(&self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.cell_map.values().any(|cell| {
            if let Cell::Code(code_cell) = cell {
                code_cell.read(cx).has_outputs()
            } else {
                false
            }
        })
    }

    fn clear_outputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut cleared_any = false;
        for cell in self.cell_map.values() {
            if let Cell::Code(code_cell) = cell {
                code_cell.update(cx, |cell, cx| {
                    if cell.has_outputs() {
                        cleared_any = true;
                    }
                    cell.clear_outputs();
                    cx.notify();
                });
            }
        }
        if cleared_any {
            self.save_generation = self.save_generation.wrapping_add(1);
        }
        cx.notify();
    }

    fn clear_cell_output(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell_id) = self.cell_order.get(self.selected_cell_index) else {
            return;
        };
        if let Some(Cell::Code(code_cell)) = self.cell_map.get(cell_id) {
            let cleared = code_cell.update(cx, |cell, cx| {
                if cell.has_outputs() || cell.has_execution_count() {
                    cell.clear_outputs();
                    cell.clear_execution_count();
                    cx.notify();
                    true
                } else {
                    false
                }
            });
            if cleared {
                self.has_unsaved_changes = true;
                self.save_generation = self.save_generation.wrapping_add(1);
                cx.notify();
            }
        }
    }

    fn run_cells(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for cell_id in self.cell_order.clone() {
            self.execute_cell(cell_id, window, cx);
        }
    }

    fn run_all_above(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_cell_index == 0 || self.cell_order.is_empty() {
            return;
        }
        let end = self.selected_cell_index.min(self.cell_order.len());
        let cell_ids: Vec<CellId> = self.cell_order[..end].to_vec();
        for cell_id in cell_ids {
            self.execute_cell(cell_id, window, cx);
        }
    }

    fn run_all_below(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cell_order.is_empty() || self.selected_cell_index >= self.cell_order.len() {
            return;
        }
        let cell_ids: Vec<CellId> = self.cell_order[self.selected_cell_index..].to_vec();
        for cell_id in cell_ids {
            self.execute_cell(cell_id, window, cx);
        }
    }

    fn run_current_cell(&mut self, _: &Run, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell_id) = self.cell_order.get(self.selected_cell_index).cloned() else {
            return;
        };
        let Some(cell) = self.cell_map.get(&cell_id) else {
            return;
        };
        match cell {
            Cell::Code(_) => {
                self.execute_cell(cell_id, window, cx);
            }
            Cell::Markdown(markdown_cell) => {
                // for markdown, finish editing and move to next cell
                let is_editing = markdown_cell.read(cx).is_editing();
                if is_editing {
                    markdown_cell.update(cx, |cell, cx| {
                        cell.run(cx);
                    });
                    self.enter_command_mode(window, cx);
                }
            }
            Cell::Raw(_) => {}
        }
    }

    fn run_and_advance(&mut self, _: &RunAndAdvance, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(cell_id) = self.cell_order.get(self.selected_cell_index).cloned() {
            if let Some(cell) = self.cell_map.get(&cell_id) {
                match cell {
                    Cell::Code(_) => {
                        self.execute_cell(cell_id, window, cx);
                    }
                    Cell::Markdown(markdown_cell) => {
                        if markdown_cell.read(cx).is_editing() {
                            markdown_cell.update(cx, |cell, cx| {
                                cell.run(cx);
                            });
                        }
                    }
                    Cell::Raw(_) => {}
                }
            }
        }

        let is_last_cell = self.selected_cell_index == self.cell_count().saturating_sub(1);
        if is_last_cell {
            self.add_code_block(window, cx);
            self.enter_command_mode(window, cx);
        } else {
            self.advance_in_command_mode(window, cx);
        }
    }

    fn enter_edit_mode(&mut self, _: &EnterEditMode, window: &mut Window, cx: &mut Context<Self>) {
        self.notebook_mode = NotebookMode::Edit;
        if let Some(cell_id) = self.cell_order.get(self.selected_cell_index) {
            if let Some(cell) = self.cell_map.get(cell_id) {
                match cell {
                    Cell::Code(code_cell) => {
                        let editor = code_cell.read(cx).editor().clone();
                        window.focus(&editor.focus_handle(cx), cx);
                    }
                    Cell::Markdown(markdown_cell) => {
                        markdown_cell.update(cx, |cell, cx| {
                            cell.set_editing(true);
                            cx.notify();
                        });
                        let editor = markdown_cell.read(cx).editor().clone();
                        window.focus(&editor.focus_handle(cx), cx);
                    }
                    Cell::Raw(_) => {}
                }
            }
        }
        cx.notify();
    }

    fn enter_command_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.notebook_mode = NotebookMode::Command;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn handle_enter_command_mode(
        &mut self,
        _: &EnterCommandMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.enter_command_mode(window, cx);
    }

    /// Advances to the next cell while staying in command mode (used by RunAndAdvance and shift-enter).
    fn advance_in_command_mode(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let count = self.cell_count();
        if count == 0 {
            return;
        }
        if self.selected_cell_index < count - 1 {
            self.selected_cell_index += 1;
            self.cell_list
                .scroll_to_reveal_item(self.selected_cell_index);
        }
        self.notebook_mode = NotebookMode::Command;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    // Discussion can be done on this default implementation
    /// Moves focus to the next cell editor (used when already in edit mode).
    fn move_to_next_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.cell_order.is_empty() && self.selected_cell_index < self.cell_order.len() - 1 {
            self.selected_cell_index += 1;
            // focus the new cell's editor
            if let Some(cell_id) = self.cell_order.get(self.selected_cell_index) {
                if let Some(cell) = self.cell_map.get(cell_id) {
                    match cell {
                        Cell::Code(code_cell) => {
                            let editor = code_cell.read(cx).editor();
                            window.focus(&editor.focus_handle(cx), cx);
                        }
                        Cell::Markdown(markdown_cell) => {
                            // Don't auto-enter edit mode for next markdown cell
                            // Just select it
                        }
                        Cell::Raw(_) => {}
                    }
                }
            }
            cx.notify();
        } else {
            // in the end, could optionally create a new cell
            // For now, just stay on the current cell
        }
    }

    fn open_notebook(&mut self, _: &OpenNotebook, _window: &mut Window, _cx: &mut Context<Self>) {}

    fn move_cell_up(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_cell_index > 0 {
            self.cell_order
                .swap(self.selected_cell_index, self.selected_cell_index - 1);
            self.selected_cell_index -= 1;
            self.save_generation = self.save_generation.wrapping_add(1);
            cx.notify();
        }
    }

    fn move_cell_down(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.cell_order.is_empty() && self.selected_cell_index < self.cell_order.len() - 1 {
            self.cell_order
                .swap(self.selected_cell_index, self.selected_cell_index + 1);
            self.selected_cell_index += 1;
            self.save_generation = self.save_generation.wrapping_add(1);
            cx.notify();
        }
    }

    fn delete_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.cell_order.is_empty() {
            return;
        }
        let index = self.selected_cell_index.min(self.cell_order.len() - 1);
        let cell_id = self.cell_order.remove(index);
        self.cell_map.remove(&cell_id);
        self.cell_list.splice(index..index + 1, 0);
        self.save_generation = self.save_generation.wrapping_add(1);

        if self.cell_order.is_empty() {
            self.selected_cell_index = 0;
        } else {
            self.selected_cell_index = index.min(self.cell_order.len() - 1);
            self.cell_list
                .scroll_to_reveal_item(self.selected_cell_index);
        }
        self.notebook_mode = NotebookMode::Command;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn subscribe_cell(cell_id: &CellId, cell: &Cell, window: &mut Window, cx: &mut Context<Self>) {
        match cell {
            Cell::Code(code_cell) => {
                let cell_id_for_focus = cell_id.clone();
                cx.subscribe_in(
                    code_cell,
                    window,
                    move |this, _cell, event, window, cx| match event {
                        CellEvent::Run(cell_id) => this.execute_cell(cell_id.clone(), window, cx),
                        CellEvent::FocusedIn(_) => this.select_cell_by_id(&cell_id_for_focus, cx),
                        CellEvent::InputReply {
                            value,
                            parent_message,
                        } => this.send_stdin_reply(value.clone(), parent_message, cx),
                    },
                )
                .detach();

                let cell_id_for_editor = cell_id.clone();
                let editor = code_cell.read(cx).editor().clone();
                cx.subscribe(&editor, move |this, _editor, event, cx| match event {
                    editor::EditorEvent::Focused => {
                        this.select_cell_by_id(&cell_id_for_editor, cx);
                    }
                    editor::EditorEvent::BufferEdited => {
                        this.save_generation = this.save_generation.wrapping_add(1);
                    }
                    _ => {}
                })
                .detach();
            }
            Cell::Markdown(markdown_cell) => {
                cx.subscribe(
                    markdown_cell,
                    move |_this, cell, event: &MarkdownCellEvent, cx| match event {
                        MarkdownCellEvent::FinishedEditing | MarkdownCellEvent::Run(_) => {
                            cell.update(cx, |cell, cx| {
                                cell.reparse_markdown(cx);
                            });
                        }
                    },
                )
                .detach();

                let cell_id_for_editor = cell_id.clone();
                let editor = markdown_cell.read(cx).editor().clone();
                cx.subscribe(&editor, move |this, _editor, event, cx| match event {
                    editor::EditorEvent::Focused => {
                        this.select_cell_by_id(&cell_id_for_editor, cx);
                    }
                    editor::EditorEvent::BufferEdited => {
                        this.save_generation = this.save_generation.wrapping_add(1);
                    }
                    _ => {}
                })
                .detach();
            }
            Cell::Raw(_) => {}
        }
    }

    fn insert_cell_at(&mut self, insert_index: usize, cell_id: CellId, cell: Cell) {
        let insert_index = insert_index.min(self.cell_order.len());
        self.cell_order.insert(insert_index, cell_id.clone());
        self.cell_map.insert(cell_id, cell);
        self.selected_cell_index = insert_index;
        self.save_generation = self.save_generation.wrapping_add(1);
        self.cell_list.splice(insert_index..insert_index, 1);
        self.cell_list.scroll_to_reveal_item(insert_index);
    }

    fn insert_cell_at_current_position(&mut self, cell_id: CellId, cell: Cell) {
        let insert_index = if self.cell_order.is_empty() {
            0
        } else {
            self.selected_cell_index + 1
        };
        self.insert_cell_at(insert_index, cell_id, cell);
    }

    fn insert_cell_above_current_position(&mut self, cell_id: CellId, cell: Cell) {
        let insert_index = if self.cell_order.is_empty() {
            0
        } else {
            self.selected_cell_index.min(self.cell_order.len())
        };
        self.insert_cell_at(insert_index, cell_id, cell);
    }

    fn add_markdown_block_at(
        &mut self,
        insert_above: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_cell_id: CellId = Uuid::new_v4().into();
        let languages = self.languages.clone();
        let metadata: nbformat::v4::CellMetadata =
            serde_json::from_str("{}").expect("empty object should parse");

        let markdown_cell = cx.new(|cx| {
            super::MarkdownCell::new(
                new_cell_id.clone(),
                metadata,
                String::new(),
                None,
                languages,
                window,
                cx,
            )
        });

        let cell = Cell::Markdown(markdown_cell.clone());
        Self::subscribe_cell(&new_cell_id, &cell, window, cx);

        if insert_above {
            self.insert_cell_above_current_position(new_cell_id, cell);
        } else {
            self.insert_cell_at_current_position(new_cell_id, cell);
        }
        match self.notebook_mode {
            NotebookMode::Command => {
                window.focus(&self.focus_handle, cx);
            }
            NotebookMode::Edit => {
                markdown_cell.update(cx, |cell, cx| {
                    cell.set_editing(true);
                    cx.notify();
                });
                let editor = markdown_cell.read(cx).editor().clone();
                window.focus(&editor.focus_handle(cx), cx);
            }
        }
        cx.notify();
    }

    fn add_markdown_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_markdown_block_at(false, window, cx);
    }

    fn add_markdown_block_above(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_markdown_block_at(true, window, cx);
    }

    fn add_code_block_at(
        &mut self,
        insert_above: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_cell_id: CellId = Uuid::new_v4().into();
        let languages = self.languages.clone();
        let notebook_language = self.notebook_language.clone();
        let metadata: nbformat::v4::CellMetadata =
            serde_json::from_str("{}").expect("empty object should parse");

        let code_cell = cx.new(|cx| {
            super::CodeCell::new(
                super::CellSource::None,
                new_cell_id.clone(),
                metadata,
                String::new(),
                languages,
                notebook_language,
                window,
                cx,
            )
        });

        let cell = Cell::Code(code_cell.clone());
        Self::subscribe_cell(&new_cell_id, &cell, window, cx);

        if insert_above {
            self.insert_cell_above_current_position(new_cell_id, cell);
        } else {
            self.insert_cell_at_current_position(new_cell_id, cell);
        }
        match self.notebook_mode {
            NotebookMode::Command => {
                window.focus(&self.focus_handle, cx);
            }
            NotebookMode::Edit => {
                let editor = code_cell.read(cx).editor().clone();
                window.focus(&editor.focus_handle(cx), cx);
            }
        }
        cx.notify();
    }

    fn add_code_block(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_code_block_at(false, window, cx);
    }

    fn add_code_block_above(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.add_code_block_at(true, window, cx);
    }

    fn convert_to_markdown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell_id) = self.cell_order.get(self.selected_cell_index).cloned() else {
            return;
        };
        let (source, metadata) = match self.cell_map.get(&cell_id) {
            Some(Cell::Code(code_cell)) => (
                code_cell.read(cx).current_source(cx),
                code_cell.read(cx).metadata().clone(),
            ),
            Some(Cell::Raw(raw_cell)) => (
                raw_cell.read(cx).current_source(),
                raw_cell.read(cx).metadata().clone(),
            ),
            _ => return,
        };

        let languages = self.languages.clone();

        let markdown_cell = cx.new(|cx| {
            super::MarkdownCell::new(
                cell_id.clone(),
                metadata,
                source,
                None,
                languages,
                window,
                cx,
            )
        });
        let new_cell = Cell::Markdown(markdown_cell);
        Self::subscribe_cell(&cell_id, &new_cell, window, cx);

        self.cell_map.insert(cell_id, new_cell);
        let index = self.selected_cell_index;
        self.cell_list.splice(index..index + 1, 1);
        self.has_unsaved_changes = true;
        self.save_generation = self.save_generation.wrapping_add(1);
        cx.notify();
    }

    fn convert_to_code(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(cell_id) = self.cell_order.get(self.selected_cell_index).cloned() else {
            return;
        };
        let (source, metadata) = match self.cell_map.get(&cell_id) {
            Some(Cell::Markdown(markdown_cell)) => (
                markdown_cell.read(cx).current_source(cx),
                markdown_cell.read(cx).metadata().clone(),
            ),
            Some(Cell::Raw(raw_cell)) => (
                raw_cell.read(cx).current_source(),
                raw_cell.read(cx).metadata().clone(),
            ),
            _ => return,
        };

        let languages = self.languages.clone();
        let notebook_language = self.notebook_language.clone();

        let code_cell = cx.new(|cx| {
            super::CodeCell::new(
                super::CellSource::None,
                cell_id.clone(),
                metadata,
                source,
                languages,
                notebook_language,
                window,
                cx,
            )
        });
        let new_cell = Cell::Code(code_cell);
        Self::subscribe_cell(&cell_id, &new_cell, window, cx);

        self.cell_map.insert(cell_id, new_cell);
        let index = self.selected_cell_index;
        self.cell_list.splice(index..index + 1, 1);
        self.has_unsaved_changes = true;
        self.save_generation = self.save_generation.wrapping_add(1);
        cx.notify();
    }

    fn convert_to_raw(&mut self, cx: &mut Context<Self>) {
        let Some(cell_id) = self.cell_order.get(self.selected_cell_index).cloned() else {
            return;
        };
        let (source, metadata) = match self.cell_map.get(&cell_id) {
            Some(Cell::Code(code_cell)) => (
                code_cell.read(cx).current_source(cx),
                code_cell.read(cx).metadata().clone(),
            ),
            Some(Cell::Markdown(markdown_cell)) => (
                markdown_cell.read(cx).current_source(cx),
                markdown_cell.read(cx).metadata().clone(),
            ),
            _ => return,
        };

        let raw_cell = cx.new(|_cx| super::RawCell::new(cell_id.clone(), metadata, source));
        self.cell_map.insert(cell_id, Cell::Raw(raw_cell));
        let index = self.selected_cell_index;
        self.cell_list.splice(index..index + 1, 1);
        self.has_unsaved_changes = true;
        self.save_generation = self.save_generation.wrapping_add(1);
        cx.notify();
    }

    fn copy_cell(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(cell) = self.get_selected_cell() {
            self.clipboard_cell = Some(cell.to_nbformat_cell(cx));
        }
    }

    fn cut_cell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(cell) = self.get_selected_cell() {
            self.clipboard_cell = Some(cell.to_nbformat_cell(cx));
            self.delete_cell(window, cx);
        }
    }

    fn paste_cell_below(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mut cell_data) = self.clipboard_cell.clone() else {
            return;
        };

        let new_cell_id: CellId = Uuid::new_v4().into();
        match &mut cell_data {
            nbformat::v4::Cell::Code { id, .. }
            | nbformat::v4::Cell::Markdown { id, .. }
            | nbformat::v4::Cell::Raw { id, .. } => {
                *id = new_cell_id.clone();
            }
        }

        let cell_entity = Cell::load(
            &cell_data,
            &self.languages,
            self.notebook_language.clone(),
            window,
            cx,
        );
        Self::subscribe_cell(&new_cell_id, &cell_entity, window, cx);
        self.insert_cell_at_current_position(new_cell_id, cell_entity);
        self.has_unsaved_changes = true;
        self.notebook_mode = NotebookMode::Command;
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn merge_cell_below(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next_index = self.selected_cell_index + 1;
        if next_index >= self.cell_order.len() {
            return;
        }

        let current_id = self.cell_order[self.selected_cell_index].clone();
        let next_id = self.cell_order[next_index].clone();

        let Some(current_cell) = self.cell_map.get(&current_id).cloned() else {
            return;
        };
        let Some(next_source) = self.cell_map.get(&next_id).map(|cell| cell.current_source(cx))
        else {
            return;
        };

        let current_source = current_cell.current_source(cx);
        let merged_source = if current_source.is_empty() {
            next_source
        } else if next_source.is_empty() {
            current_source
        } else {
            format!("{current_source}\n{next_source}")
        };

        match current_cell {
            Cell::Code(code_cell) => {
                let editor = code_cell.read(cx).editor().clone();
                editor.update(cx, |editor, cx| {
                    editor.set_text(merged_source, window, cx);
                });
            }
            Cell::Markdown(markdown_cell) => {
                let editor = markdown_cell.read(cx).editor().clone();
                editor.update(cx, |editor, cx| {
                    editor.set_text(merged_source, window, cx);
                });
                markdown_cell.update(cx, |cell, cx| {
                    cell.reparse_markdown(cx);
                    cx.notify();
                });
            }
            Cell::Raw(raw_cell) => {
                raw_cell.update(cx, |cell, cx| {
                    cell.set_source(merged_source);
                    cx.notify();
                });
            }
        }

        self.cell_order.remove(next_index);
        self.cell_map.remove(&next_id);
        self.cell_list.splice(next_index..next_index + 1, 0);
        let index = self.selected_cell_index;
        self.cell_list.splice(index..index + 1, 1);
        self.has_unsaved_changes = true;
        self.save_generation = self.save_generation.wrapping_add(1);
        cx.notify();
    }

    fn cell_count(&self) -> usize {
        self.cell_map.len()
    }

    fn selected_index(&self) -> usize {
        self.selected_cell_index
    }

    fn select_cell_by_id(&mut self, cell_id: &CellId, cx: &mut Context<Self>) {
        if let Some(index) = self.cell_order.iter().position(|id| id == cell_id) {
            self.selected_cell_index = index;
            self.notebook_mode = NotebookMode::Edit;
            cx.notify();
        }
    }

    pub fn set_selected_index(
        &mut self,
        index: usize,
        jump_to_index: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // let previous_index = self.selected_cell_index;
        self.selected_cell_index = index;
        let current_index = self.selected_cell_index;

        // in the future we may have some `on_cell_change` event that we want to fire here

        if jump_to_index {
            self.jump_to_cell(current_index, window, cx);
        }
    }

    fn select_next(
        &mut self,
        _: &menu::SelectNext,
        selection_mode: SelectionMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.cell_count();
        if count > 0 {
            let index = self.selected_index();
            let ix = if index == count - 1 {
                count - 1
            } else {
                index + 1
            };
            self.set_selected_index(ix, true, window, cx);

            if selection_mode == SelectionMode::SelectAndMove
                && let Some(cell) = self.get_selected_cell()
            {
                cell.move_to(MovementDirection::Start, window, cx);
            }

            cx.notify();
        }
    }

    fn select_previous(
        &mut self,
        _: &menu::SelectPrevious,
        selection_mode: SelectionMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.cell_count();
        if count > 0 {
            let index = self.selected_index();
            let ix = if index == 0 { 0 } else { index - 1 };
            self.set_selected_index(ix, true, window, cx);

            if selection_mode == SelectionMode::SelectAndMove
                && let Some(cell) = self.get_selected_cell()
            {
                cell.move_to(MovementDirection::End, window, cx);
            }

            cx.notify();
        }
    }

    pub fn select_first(
        &mut self,
        _: &menu::SelectFirst,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.cell_count();
        if count > 0 {
            self.set_selected_index(0, true, window, cx);
            cx.notify();
        }
    }

    pub fn select_last(
        &mut self,
        _: &menu::SelectLast,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let count = self.cell_count();
        if count > 0 {
            self.set_selected_index(count - 1, true, window, cx);
            cx.notify();
        }
    }

    fn jump_to_cell(&mut self, index: usize, _window: &mut Window, _cx: &mut Context<Self>) {
        self.cell_list.scroll_to_reveal_item(index);
    }

    fn button_group(window: &mut Window, cx: &mut Context<Self>) -> Div {
        v_flex()
            .gap(DynamicSpacing::Base04.rems(cx))
            .items_center()
            .w(px(CONTROL_SIZE + 4.0))
            .overflow_hidden()
            .rounded(px(5.))
            .bg(cx.theme().colors().title_bar_background)
            .p_px()
            .border_1()
            .border_color(cx.theme().colors().border)
    }

    fn render_notebook_control(
        id: impl Into<SharedString>,
        icon: IconName,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> IconButton {
        let id: ElementId = ElementId::Name(id.into());
        IconButton::new(id, icon).width(px(CONTROL_SIZE))
    }

    fn render_notebook_controls(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let has_outputs = self.has_outputs(window, cx);

        v_flex()
            .max_w(px(CONTROL_SIZE + 4.0))
            .items_center()
            .gap(DynamicSpacing::Base16.rems(cx))
            .justify_between()
            .flex_none()
            .h_full()
            .py(DynamicSpacing::Base12.px(cx))
            .child(
                v_flex()
                    .gap(DynamicSpacing::Base08.rems(cx))
                    .child(
                        Self::button_group(window, cx)
                            .child(
                                Self::render_notebook_control(
                                    "run-all-cells",
                                    IconName::PlayFilled,
                                    window,
                                    cx,
                                )
                                .tooltip(move |window, cx| {
                                    Tooltip::for_action("Execute all cells", &RunAll, cx)
                                })
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(RunAll), cx);
                                }),
                            )
                            .child(
                                Self::render_notebook_control(
                                    "clear-all-outputs",
                                    IconName::ListX,
                                    window,
                                    cx,
                                )
                                .disabled(!has_outputs)
                                .tooltip(move |window, cx| {
                                    Tooltip::for_action("Clear all outputs", &ClearOutputs, cx)
                                })
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(ClearOutputs), cx);
                                }),
                            ),
                    )
                    .child(
                        Self::button_group(window, cx)
                            .child(
                                Self::render_notebook_control(
                                    "move-cell-up",
                                    IconName::ArrowUp,
                                    window,
                                    cx,
                                )
                                .tooltip(move |window, cx| {
                                    Tooltip::for_action("Move cell up", &MoveCellUp, cx)
                                })
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(MoveCellUp), cx);
                                }),
                            )
                            .child(
                                Self::render_notebook_control(
                                    "move-cell-down",
                                    IconName::ArrowDown,
                                    window,
                                    cx,
                                )
                                .tooltip(move |window, cx| {
                                    Tooltip::for_action("Move cell down", &MoveCellDown, cx)
                                })
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(MoveCellDown), cx);
                                }),
                            ),
                    )
                    .child(
                        Self::button_group(window, cx)
                            .child(
                                Self::render_notebook_control(
                                    "new-markdown-cell",
                                    IconName::Plus,
                                    window,
                                    cx,
                                )
                                .tooltip(move |window, cx| {
                                    Tooltip::for_action("Add markdown block", &AddMarkdownBlock, cx)
                                })
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(AddMarkdownBlock), cx);
                                }),
                            )
                            .child(
                                Self::render_notebook_control(
                                    "new-code-cell",
                                    IconName::Code,
                                    window,
                                    cx,
                                )
                                .tooltip(move |window, cx| {
                                    Tooltip::for_action("Add code block", &AddCodeBlock, cx)
                                })
                                .on_click(|_, window, cx| {
                                    window.dispatch_action(Box::new(AddCodeBlock), cx);
                                }),
                            ),
                    )
                    .child(
                        Self::button_group(window, cx).child(
                            Self::render_notebook_control(
                                "delete-cell",
                                IconName::Trash,
                                window,
                                cx,
                            )
                            .disabled(self.cell_order.is_empty())
                            .tooltip(move |window, cx| {
                                Tooltip::for_action("Delete cell", &DeleteCell, cx)
                            })
                            .on_click(|_, window, cx| {
                                window.dispatch_action(Box::new(DeleteCell), cx);
                            }),
                        ),
                    ),
            )
            .child(
                v_flex()
                    .gap(DynamicSpacing::Base08.rems(cx))
                    .items_center()
                    .child({
                        let current_layout = self.output_layout;
                        let view_for_menu = cx.entity().downgrade();
                        let focus_handle = self.focus_handle.clone();
                        PopoverMenu::new("notebook-more-menu")
                            .trigger_with_tooltip(
                                Self::render_notebook_control(
                                    "more-menu",
                                    IconName::Ellipsis,
                                    window,
                                    cx,
                                ),
                                Tooltip::text("More options"),
                            )
                            .menu(move |window, cx| {
                                let view_below = view_for_menu.clone();
                                let view_right = view_for_menu.clone();
                                let view_left = view_for_menu.clone();
                                let view_kernel = view_for_menu.clone();
                                let menu_focus_handle = focus_handle.clone();
                                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                                    menu.context(menu_focus_handle.clone())
                                        .header("Output Position")
                                        .toggleable_entry(
                                            "Output Below Cell",
                                            current_layout == OutputLayout::Below,
                                            IconPosition::Start,
                                            Some(Box::new(SetOutputBelow)),
                                            move |_window, cx| {
                                                if let Some(view) = view_below.upgrade() {
                                                    view.update(cx, |this, cx| {
                                                        this.set_output_layout(
                                                            OutputLayout::Below,
                                                            cx,
                                                        );
                                                    });
                                                }
                                            },
                                        )
                                        .toggleable_entry(
                                            "Output to the Right",
                                            current_layout == OutputLayout::Right,
                                            IconPosition::Start,
                                            Some(Box::new(SetOutputRight)),
                                            move |_window, cx| {
                                                if let Some(view) = view_right.upgrade() {
                                                    view.update(cx, |this, cx| {
                                                        this.set_output_layout(
                                                            OutputLayout::Right,
                                                            cx,
                                                        );
                                                    });
                                                }
                                            },
                                        )
                                        .toggleable_entry(
                                            "Output to the Left",
                                            current_layout == OutputLayout::Left,
                                            IconPosition::Start,
                                            Some(Box::new(SetOutputLeft)),
                                            move |_window, cx| {
                                                if let Some(view) = view_left.upgrade() {
                                                    view.update(cx, |this, cx| {
                                                        this.set_output_layout(
                                                            OutputLayout::Left,
                                                            cx,
                                                        );
                                                    });
                                                }
                                            },
                                        )
                                        .separator()
                                        .action("Run Cell", Box::new(Run))
                                        .action("Run and Advance", Box::new(RunAndAdvance))
                                        .action("Run All Cells", Box::new(RunAll))
                                        .action("Run All Above", Box::new(RunAllAbove))
                                        .action("Run All Below", Box::new(RunAllBelow))
                                        .separator()
                                        .action("Clear Cell Output", Box::new(ClearCellOutput))
                                        .action("Clear All Outputs", Box::new(ClearOutputs))
                                        .action(
                                            "Toggle Variable Explorer",
                                            Box::new(ToggleVariableExplorer),
                                        )
                                        .separator()
                                        .entry("Select Kernel…", None, move |window, cx| {
                                            if let Some(view) = view_kernel.upgrade() {
                                                view.update(cx, |this, cx| {
                                                    this.kernel_picker_handle.toggle(window, cx);
                                                });
                                            }
                                        })
                                        .action("Restart Kernel", Box::new(RestartKernel))
                                        .action("Interrupt Kernel", Box::new(InterruptKernel))
                                }))
                            })
                    })
                    .child(Self::button_group(window, cx).child({
                        let kernel_status = self.kernel.status();
                        let (icon, icon_color) = match &kernel_status {
                            KernelStatus::Idle => (IconName::ReplNeutral, Color::Success),
                            KernelStatus::Busy => (IconName::ReplNeutral, Color::Warning),
                            KernelStatus::Starting => (IconName::ReplNeutral, Color::Muted),
                            KernelStatus::Error => (IconName::ReplNeutral, Color::Error),
                            KernelStatus::ShuttingDown => (IconName::ReplNeutral, Color::Muted),
                            KernelStatus::Shutdown => (IconName::ReplNeutral, Color::Disabled),
                            KernelStatus::Restarting => (IconName::ReplNeutral, Color::Warning),
                        };
                        let kernel_name = self
                            .kernel_specification
                            .as_ref()
                            .map(|spec| spec.name().to_string())
                            .unwrap_or_else(|| "Select Kernel".to_string());
                        IconButton::new("repl", icon)
                            .icon_color(icon_color)
                            .tooltip(move |window, cx| {
                                Tooltip::text(format!(
                                    "{} ({}). Click to change kernel.",
                                    kernel_name,
                                    kernel_status.to_string()
                                ))(window, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.kernel_picker_handle.toggle(window, cx);
                            }))
                    })),
            )
    }

    fn render_kernel_status_bar(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let kernel_status = self.kernel.status();
        let kernel_name = self
            .kernel_specification
            .as_ref()
            .map(|spec| spec.name().to_string())
            .unwrap_or_else(|| "Select Kernel".to_string());

        let (status_icon, status_color) = match &kernel_status {
            KernelStatus::Idle => (IconName::Circle, Color::Success),
            KernelStatus::Busy => (IconName::ArrowCircle, Color::Warning),
            KernelStatus::Starting => (IconName::ArrowCircle, Color::Muted),
            KernelStatus::Error => (IconName::XCircle, Color::Error),
            KernelStatus::ShuttingDown => (IconName::ArrowCircle, Color::Muted),
            KernelStatus::Shutdown => (IconName::Circle, Color::Muted),
            KernelStatus::Restarting => (IconName::ArrowCircle, Color::Warning),
        };

        let is_spinning = matches!(
            kernel_status,
            KernelStatus::Busy
                | KernelStatus::Starting
                | KernelStatus::ShuttingDown
                | KernelStatus::Restarting
        );

        let status_icon_element = if is_spinning {
            Icon::new(status_icon)
                .size(IconSize::Small)
                .color(status_color)
                .with_rotate_animation(2)
                .into_any_element()
        } else {
            Icon::new(status_icon)
                .size(IconSize::Small)
                .color(status_color)
                .into_any_element()
        };

        let worktree_id = self.worktree_id;
        let kernel_picker_handle = self.kernel_picker_handle.clone();
        let view = cx.entity().downgrade();
        let view_for_cell_type = cx.entity().downgrade();

        let current_cell_kind = self
            .cell_order
            .get(self.selected_cell_index)
            .and_then(|id| self.cell_map.get(id))
            .map(|cell| match cell {
                Cell::Code(_) => "Code",
                Cell::Markdown(_) => "Markdown",
                Cell::Raw(_) => "Raw",
            });

        let cell_type_dropdown = current_cell_kind.map(|kind_label| {
            let menu = ContextMenu::build(window, cx, move |menu, _, _| {
                let view_code = view_for_cell_type.clone();
                let view_md = view_for_cell_type.clone();
                let view_raw = view_for_cell_type.clone();
                menu.toggleable_entry(
                    "Code",
                    kind_label == "Code",
                    IconPosition::Start,
                    Some(Box::new(ConvertToCode)),
                    move |window, cx| {
                        if let Some(view) = view_code.upgrade() {
                            view.update(cx, |this, cx| this.convert_to_code(window, cx));
                        }
                    },
                )
                .toggleable_entry(
                    "Markdown",
                    kind_label == "Markdown",
                    IconPosition::Start,
                    Some(Box::new(ConvertToMarkdown)),
                    move |window, cx| {
                        if let Some(view) = view_md.upgrade() {
                            view.update(cx, |this, cx| this.convert_to_markdown(window, cx));
                        }
                    },
                )
                .toggleable_entry(
                    "Raw",
                    kind_label == "Raw",
                    IconPosition::Start,
                    None,
                    move |_window, cx| {
                        if let Some(view) = view_raw.upgrade() {
                            view.update(cx, |this, cx| this.convert_to_raw(cx));
                        }
                    },
                )
            });

            DropdownMenu::new("notebook-cell-type-dropdown", kind_label, menu)
                .style(DropdownStyle::Ghost)
                .trigger_tooltip(Tooltip::text("Change selected cell type (y: Code, m: Markdown)"))
        });

        let (is_variable_explorer_open, variable_count) = {
            let explorer = self.variable_explorer.read(cx);
            (explorer.is_open(), explorer.variable_count())
        };
        let variables_button_label = if variable_count > 0 {
            format!("Variables ({variable_count})")
        } else {
            "Variables".to_string()
        };

        h_flex()
            .w_full()
            .px_3()
            .py_1()
            .gap_2()
            .items_center()
            .justify_between()
            .bg(cx.theme().colors().status_bar_background)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        KernelSelector::new(
                            Box::new(move |spec: KernelSpecification, window, cx| {
                                if let Some(view) = view.upgrade() {
                                    view.update(cx, |this, cx| {
                                        this.change_kernel(spec, window, cx);
                                    });
                                }
                            }),
                            worktree_id,
                            Button::new("kernel-selector", kernel_name.clone())
                                .label_size(LabelSize::Small)
                                .start_icon(
                                    Icon::new(status_icon)
                                        .size(IconSize::Small)
                                        .color(status_color),
                                ),
                            Tooltip::text(format!(
                                "Kernel: {} ({}). Click to change.",
                                kernel_name,
                                kernel_status.to_string()
                            )),
                        )
                        .with_handle(kernel_picker_handle),
                    )
                    .children(cell_type_dropdown),
            )
            .child(
                h_flex()
                    .gap_1()
                    .items_center()
                    .child(
                        Button::new("toggle-variable-explorer", variables_button_label)
                            .label_size(LabelSize::Small)
                            .style(if is_variable_explorer_open {
                                ButtonStyle::Tinted(ui::TintColor::Accent)
                            } else {
                                ButtonStyle::Subtle
                            })
                            .start_icon(Icon::new(IconName::Table).size(IconSize::Small).color(
                                if is_variable_explorer_open {
                                    Color::Accent
                                } else {
                                    Color::Muted
                                },
                            ))
                            .tooltip(|_window, cx| {
                                Tooltip::for_action(
                                    "Toggle Variable Explorer",
                                    &ToggleVariableExplorer,
                                    cx,
                                )
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.toggle_variable_explorer(&ToggleVariableExplorer, window, cx);
                            })),
                    )
                    .child(
                        IconButton::new("restart-kernel", IconName::RotateCw)
                            .icon_size(IconSize::Small)
                            .tooltip(|window, cx| {
                                Tooltip::for_action("Restart Kernel", &RestartKernel, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.restart_kernel(&RestartKernel, window, cx);
                            })),
                    )
                    .child(
                        IconButton::new("interrupt-kernel", IconName::Stop)
                            .icon_size(IconSize::Small)
                            .disabled(!matches!(kernel_status, KernelStatus::Busy))
                            .tooltip(|window, cx| {
                                Tooltip::for_action("Interrupt Kernel", &InterruptKernel, cx)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.interrupt_kernel(&InterruptKernel, window, cx);
                            })),
                    ),
            )
    }

    fn cell_list(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        list(self.cell_list.clone(), move |index, window, cx| {
            view.update(cx, |this, cx| {
                let cell_id = &this.cell_order[index];
                let cell = this.cell_map.get(cell_id).unwrap();
                this.render_cell(index, cell, window, cx).into_any_element()
            })
        })
        .size_full()
    }

    fn render_empty_state(&self, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .gap_3()
            .child(Label::new("This notebook is empty.").color(Color::Muted))
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("empty-state-add-code", "Add code cell")
                            .start_icon(Icon::new(IconName::Code))
                            .key_binding(KeyBinding::for_action_in(
                                &AddCodeBlock,
                                &self.focus_handle,
                                cx,
                            ))
                            .on_click(
                                cx.listener(|this, _, window, cx| this.add_code_block(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("empty-state-add-markdown", "Add markdown cell")
                            .style(ButtonStyle::Subtle)
                            .start_icon(Icon::new(IconName::FileMarkdown))
                            .key_binding(KeyBinding::for_action_in(
                                &AddMarkdownBlock,
                                &self.focus_handle,
                                cx,
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.add_markdown_block(window, cx)
                            })),
                    ),
            )
    }

    fn cell_position(&self, index: usize) -> CellPosition {
        match index {
            0 => CellPosition::First,
            index if index == self.cell_count() - 1 => CellPosition::Last,
            _ => CellPosition::Middle,
        }
    }

    fn render_cell(
        &self,
        index: usize,
        cell: &Cell,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let cell_position = self.cell_position(index);

        let is_selected = index == self.selected_cell_index;

        match cell {
            Cell::Code(cell) => {
                let output_layout = self.output_layout;
                cell.update(cx, |cell, _cx| {
                    cell.set_selected(is_selected)
                        .set_cell_position(cell_position)
                        .set_output_layout(output_layout);
                });
                cell.clone().into_any_element()
            }
            Cell::Markdown(cell) => {
                cell.update(cx, |cell, _cx| {
                    cell.set_selected(is_selected)
                        .set_cell_position(cell_position);
                });
                cell.clone().into_any_element()
            }
            Cell::Raw(cell) => {
                cell.update(cx, |cell, _cx| {
                    cell.set_selected(is_selected)
                        .set_cell_position(cell_position);
                });
                cell.clone().into_any_element()
            }
        }
    }
}

impl Render for NotebookEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut key_context = KeyContext::new_with_defaults(cx.platform_info().os);
        key_context.add("NotebookEditor");
        key_context.set(
            "notebook_mode",
            match self.notebook_mode {
                NotebookMode::Command => "command",
                NotebookMode::Edit => "edit",
            },
        );

        v_flex()
            .size_full()
            .key_context(key_context)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &OpenNotebook, window, cx| {
                this.open_notebook(&OpenNotebook, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ClearOutputs, window, cx| this.clear_outputs(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ClearCellOutput, window, cx| {
                this.clear_cell_output(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &Run, window, cx| this.run_current_cell(&Run, window, cx)),
            )
            .on_action(
                cx.listener(|this, action, window, cx| this.run_and_advance(action, window, cx)),
            )
            .on_action(cx.listener(|this, _: &RunAll, window, cx| this.run_cells(window, cx)))
            .on_action(
                cx.listener(|this, _: &RunAllAbove, window, cx| this.run_all_above(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &RunAllBelow, window, cx| this.run_all_below(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &MoveCellUp, window, cx| this.move_cell_up(window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &MoveCellDown, window, cx| this.move_cell_down(window, cx)),
            )
            .on_action(cx.listener(|this, _: &AddMarkdownBlock, window, cx| {
                this.add_markdown_block(window, cx)
            }))
            .on_action(cx.listener(|this, _: &AddMarkdownBlockAbove, window, cx| {
                this.add_markdown_block_above(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &AddCodeBlock, window, cx| this.add_code_block(window, cx)),
            )
            .on_action(cx.listener(|this, _: &AddCodeBlockAbove, window, cx| {
                this.add_code_block_above(window, cx)
            }))
            .on_action(cx.listener(|this, _: &ConvertToMarkdown, window, cx| {
                this.convert_to_markdown(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &ConvertToCode, window, cx| this.convert_to_code(window, cx)),
            )
            .on_action(cx.listener(|this, _: &CopyCell, window, cx| this.copy_cell(window, cx)))
            .on_action(cx.listener(|this, _: &CutCell, window, cx| this.cut_cell(window, cx)))
            .on_action(cx.listener(|this, _: &PasteCellBelow, window, cx| {
                this.paste_cell_below(window, cx)
            }))
            .on_action(cx.listener(|this, _: &MergeCellBelow, window, cx| {
                this.merge_cell_below(window, cx)
            }))
            .on_action(cx.listener(|this, _: &DeleteCell, window, cx| this.delete_cell(window, cx)))
            .on_action(
                cx.listener(|this, action, window, cx| this.enter_edit_mode(action, window, cx)),
            )
            .on_action(cx.listener(|this, action, window, cx| {
                this.handle_enter_command_mode(action, window, cx)
            }))
            .on_action(cx.listener(|this, action, window, cx| {
                this.select_next(action, SelectionMode::SelectOnly, window, cx)
            }))
            .on_action(cx.listener(|this, action, window, cx| {
                this.select_previous(action, SelectionMode::SelectOnly, window, cx)
            }))
            .on_action(cx.listener(Self::select_first))
            .on_action(cx.listener(Self::select_last))
            .on_action(cx.listener(|this, _: &MoveDown, window, cx| {
                this.select_next(
                    &Default::default(),
                    SelectionMode::SelectAndMove,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &MoveUp, window, cx| {
                this.select_previous(
                    &Default::default(),
                    SelectionMode::SelectAndMove,
                    window,
                    cx,
                );
            }))
            .on_action(cx.listener(|this, _: &NotebookMoveDown, window, cx| {
                let Some(cell) = this.get_selected_cell() else {
                    return;
                };

                let Some(editor) = cell.editor(cx).cloned() else {
                    return;
                };

                let is_at_last_line = editor.update(cx, |editor, cx| {
                    let display_snapshot = editor.display_snapshot(cx);
                    let selections = editor.selections.all_display(&display_snapshot);
                    if let Some(selection) = selections.last() {
                        let head = selection.head();
                        let cursor_row = head.row();
                        let max_row = display_snapshot.max_point().row();

                        cursor_row >= max_row
                    } else {
                        false
                    }
                });

                if is_at_last_line {
                    this.select_next(
                        &Default::default(),
                        SelectionMode::SelectAndMove,
                        window,
                        cx,
                    );
                } else {
                    editor.update(cx, |editor, cx| {
                        editor.move_down(&Default::default(), window, cx);
                    });
                }
            }))
            .on_action(cx.listener(|this, _: &NotebookMoveUp, window, cx| {
                let Some(cell) = this.get_selected_cell() else {
                    return;
                };

                let Some(editor) = cell.editor(cx).cloned() else {
                    return;
                };

                let is_at_first_line = editor.update(cx, |editor, cx| {
                    let display_snapshot = editor.display_snapshot(cx);
                    let selections = editor.selections.all_display(&display_snapshot);
                    if let Some(selection) = selections.first() {
                        let head = selection.head();
                        let cursor_row = head.row();

                        cursor_row.0 == 0
                    } else {
                        false
                    }
                });

                if is_at_first_line {
                    this.select_previous(
                        &Default::default(),
                        SelectionMode::SelectAndMove,
                        window,
                        cx,
                    );
                } else {
                    editor.update(cx, |editor, cx| {
                        editor.move_up(&Default::default(), window, cx);
                    });
                }
            }))
            .on_action(
                cx.listener(|this, action, window, cx| this.restart_kernel(action, window, cx)),
            )
            .on_action(
                cx.listener(|this, action, window, cx| this.interrupt_kernel(action, window, cx)),
            )
            .on_action(cx.listener(|this, action, window, cx| {
                this.toggle_variable_explorer(action, window, cx)
            }))
            .on_action(cx.listener(|this, action, window, cx| {
                this.handle_refresh_variables(action, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SetOutputBelow, _window, cx| {
                this.set_output_layout(OutputLayout::Below, cx);
            }))
            .on_action(cx.listener(|this, _: &SetOutputRight, _window, cx| {
                this.set_output_layout(OutputLayout::Right, cx);
            }))
            .on_action(cx.listener(|this, _: &SetOutputLeft, _window, cx| {
                this.set_output_layout(OutputLayout::Left, cx);
            }))
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .child(if self.cell_order.is_empty() {
                                self.render_empty_state(cx).into_any_element()
                            } else {
                                self.cell_list(window, cx).into_any_element()
                            }),
                    )
                    .child(self.render_notebook_controls(window, cx)),
            )
            .child(self.variable_explorer.clone())
            .child(self.render_kernel_status_bar(window, cx))
    }
}

impl Focusable for NotebookEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

// Intended to be a NotebookBuffer
pub struct NotebookItem {
    project_path: ProjectPath,
    languages: Arc<LanguageRegistry>,
    // Raw notebook data
    notebook: nbformat::v4::Notebook,
    // Store our version of the notebook in memory (cell_order, cell_map)
    id: ProjectEntryId,
}

impl project::ProjectItem for NotebookItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<anyhow::Result<Entity<Self>>>> {
        let path = path.clone();
        let project = project.clone();
        let languages = project.read(cx).languages().clone();

        // For single-file worktrees the relative path is empty, so fall back
        // to the absolute path to detect notebooks opened directly.
        let abs_path = project.read(cx).absolute_path(&path, cx);
        let is_notebook = path.path.extension().unwrap_or_default() == NOTEBOOK_EXTENSION
            || abs_path
                .as_ref()
                .and_then(|abs_path| abs_path.extension())
                .is_some_and(|extension| extension == NOTEBOOK_EXTENSION);

        if is_notebook {
            Some(cx.spawn(async move |cx| {
                // todo: watch for changes to the file
                let buffer = project
                    .update(cx, |project, cx| project.open_buffer(path.clone(), cx))
                    .await?;
                let file_content = buffer.read_with(cx, |buffer, _| buffer.text());

                let notebook = cx
                    .background_spawn(async move { parse_and_upgrade_notebook(&file_content) })
                    .await?;

                let id = project
                    .update(cx, |project, cx| {
                        project.entry_for_path(&path, cx).map(|entry| entry.id)
                    })
                    .context("Entry not found")?;

                Ok(cx.new(|_| NotebookItem {
                    project_path: path,
                    languages,
                    notebook,
                    id,
                }))
            }))
        } else {
            None
        }
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        Some(self.id)
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.project_path.clone())
    }

    fn is_dirty(&self) -> bool {
        // TODO: Track if notebook metadata or structure has changed
        false
    }
}

impl NotebookItem {
    pub fn language_name(&self) -> Option<String> {
        self.notebook
            .metadata
            .language_info
            .as_ref()
            .map(|l| l.name.clone())
            .or(self
                .notebook
                .metadata
                .kernelspec
                .as_ref()
                .and_then(|spec| spec.language.clone()))
    }

    pub fn notebook_language(&self) -> impl Future<Output = Option<Arc<Language>>> + use<> {
        let language_name = self.language_name();
        let languages = self.languages.clone();

        async move {
            if let Some(language_name) = language_name {
                languages.language_for_name(&language_name).await.ok()
            } else {
                None
            }
        }
    }
}

impl EventEmitter<()> for NotebookItem {}

impl EventEmitter<()> for NotebookEditor {}

// pub struct NotebookControls {
//     pane_focused: bool,
//     active_item: Option<Box<dyn ItemHandle>>,
//     // subscription: Option<Subscription>,
// }

// impl NotebookControls {
//     pub fn new() -> Self {
//         Self {
//             pane_focused: false,
//             active_item: Default::default(),
//             // subscription: Default::default(),
//         }
//     }
// }

// impl EventEmitter<ToolbarItemEvent> for NotebookControls {}

// impl Render for NotebookControls {
//     fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
//         div().child("notebook controls")
//     }
// }

// impl ToolbarItemView for NotebookControls {
//     fn set_active_pane_item(
//         &mut self,
//         active_pane_item: Option<&dyn workspace::ItemHandle>,
//         window: &mut Window, cx: &mut Context<Self>,
//     ) -> workspace::ToolbarItemLocation {
//         cx.notify();
//         self.active_item = None;

//         let Some(item) = active_pane_item else {
//             return ToolbarItemLocation::Hidden;
//         };

//         ToolbarItemLocation::PrimaryLeft
//     }

//     fn pane_focus_update(&mut self, pane_focused: bool, _window: &mut Window, _cx: &mut Context<Self>) {
//         self.pane_focused = pane_focused;
//     }
// }

impl Item for NotebookEditor {
    type Event = ();

    fn can_split(&self) -> bool {
        true
    }

    fn clone_on_split(
        &self,
        _workspace_id: Option<workspace::WorkspaceId>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Option<Entity<Self>>>
    where
        Self: Sized,
    {
        Task::ready(Some(cx.new(|cx| {
            Self::new(self.project.clone(), self.notebook_item.clone(), window, cx)
        })))
    }

    fn buffer_kind(&self, _: &App) -> workspace::item::ItemBufferKind {
        workspace::item::ItemBufferKind::Singleton
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        f: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        f(self.notebook_item.entity_id(), self.notebook_item.read(cx))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.notebook_item
            .read(cx)
            .project_path
            .path
            .file_name()
            .map(|s| s.to_string())
            .unwrap_or_default()
            .into()
    }

    fn tab_content(&self, params: TabContentParams, window: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(params.detail.unwrap_or(0), cx))
            .single_line()
            .color(params.text_color())
            .when(params.preview, |this| this.italic())
            .into_any_element()
    }

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(IconName::Book.into())
    }

    fn show_toolbar(&self) -> bool {
        false
    }

    // TODO
    fn pixel_position_of_cursor(&self, _: &App) -> Option<Point<Pixels>> {
        None
    }

    // TODO
    fn as_searchable(&self, _: &Entity<Self>, _: &App) -> Option<Box<dyn SearchableItemHandle>> {
        None
    }

    fn set_nav_history(
        &mut self,
        _: workspace::ItemNavHistory,
        _window: &mut Window,
        _: &mut Context<Self>,
    ) {
        // TODO
    }

    fn can_save(&self, _cx: &App) -> bool {
        true
    }

    fn save(
        &mut self,
        _options: SaveOptions,
        project: Entity<Project>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.save_impl(SaveDestination::CurrentPath, project, cx)
    }

    fn save_as(
        &mut self,
        project: Entity<Project>,
        path: ProjectPath,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        self.save_impl(SaveDestination::NewPath(path), project, cx)
    }

    fn reload(
        &mut self,
        project: Entity<Project>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let project_path = self.notebook_item.read(cx).project_path.clone();
        let languages = self.languages.clone();
        let notebook_language = self.notebook_language.clone();

        cx.spawn_in(window, async move |this, cx| {
            let buffer = this
                .update(cx, |this, cx| {
                    this.project
                        .update(cx, |project, cx| project.open_buffer(project_path, cx))
                })?
                .await?;

            let file_content = buffer.read_with(cx, |buffer, _| buffer.text());
            let notebook = cx
                .background_spawn(async move { parse_and_upgrade_notebook(&file_content) })
                .await?;

            this.update_in(cx, |this, window, cx| {
                let mut cell_order = vec![];
                let mut cell_map = HashMap::default();

                for cell in notebook.cells.iter() {
                    let cell_id = cell.id();
                    cell_order.push(cell_id.clone());
                    let cell_entity =
                        Cell::load(cell, &languages, notebook_language.clone(), window, cx);
                    Self::subscribe_cell(&cell_id, &cell_entity, window, cx);
                    cell_map.insert(cell_id.clone(), cell_entity);
                }

                this.cell_order = cell_order.clone();
                this.original_cell_order = cell_order;
                this.cell_map = cell_map;
                this.has_unsaved_changes = false;
                this.save_generation = this.save_generation.wrapping_add(1);
                this.cell_list =
                    ListState::new(this.cell_order.len(), gpui::ListAlignment::Top, px(1000.));
                cx.notify();
            })?;

            Ok(())
        })
    }

    fn is_dirty(&self, cx: &App) -> bool {
        self.has_unsaved_changes || self.has_structural_changes() || self.has_content_changes(cx)
    }
}

impl ProjectItem for NotebookEditor {
    type Item = NotebookItem;

    fn for_project_item(
        project: Entity<Project>,
        _pane: Option<&Pane>,
        item: Entity<Self::Item>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new(project, item, window, cx)
    }
}

impl KernelSession for NotebookEditor {
    fn route(&mut self, message: &JupyterMessage, window: &mut Window, cx: &mut Context<Self>) {
        // Intercept silent variable explorer inspection requests before cell routing
        // so they never pollute cell outputs or trigger recursive refreshes.
        if let Some(parent_header) = &message.parent_header
            && self
                .variable_inspection_requests
                .contains_key(&parent_header.msg_id)
        {
            match &message.content {
                JupyterMessageContent::Status(status) => {
                    if status.execution_state != ExecutionState::Busy {
                        self.kernel.set_execution_state(&status.execution_state);
                        self.sync_variable_explorer_kernel_state(cx);
                        cx.notify();
                    }
                }
                JupyterMessageContent::StreamContent(stream) => {
                    if let Some(pending) = self
                        .variable_inspection_requests
                        .get_mut(&parent_header.msg_id)
                    {
                        match pending {
                            PendingVariableInspection::List { stream_output }
                            | PendingVariableInspection::Detail { stream_output, .. } => {
                                stream_output.push_str(&stream.text);
                            }
                        }
                    }
                }
                JupyterMessageContent::ExecuteReply(reply) => {
                    if let Some(pending) = self
                        .variable_inspection_requests
                        .remove(&parent_header.msg_id)
                    {
                        match pending {
                            PendingVariableInspection::List { stream_output } => {
                                if self.active_variable_list_request.as_deref()
                                    == Some(parent_header.msg_id.as_str())
                                {
                                    self.active_variable_list_request = None;
                                }

                                match parse_inspection_response::<VariableListPayload>(
                                    reply,
                                    &stream_output,
                                ) {
                                    Ok(payload) => {
                                        self.variable_explorer.update(cx, |explorer, cx| {
                                            explorer.set_variables(payload, cx);
                                        });

                                        let selected_to_refresh = {
                                            let explorer = self.variable_explorer.read(cx);
                                            if explorer.is_open() {
                                                explorer
                                                    .selected_variable_name()
                                                    .map(|name| name.to_string())
                                            } else {
                                                None
                                            }
                                        };
                                        if let Some(variable_name) = selected_to_refresh {
                                            self.inspect_variable(variable_name, cx);
                                        }
                                    }
                                    Err(error) => {
                                        log::warn!(
                                            "notebook variable explorer: failed to parse variable list: {error}"
                                        );
                                        self.variable_explorer.update(cx, |explorer, cx| {
                                            explorer.set_error(error.to_string(), cx);
                                        });
                                    }
                                }

                                if self.variable_refresh_queued {
                                    self.variable_refresh_queued = false;
                                    self.refresh_variables(cx);
                                }
                            }
                            PendingVariableInspection::Detail {
                                variable_name,
                                stream_output,
                            } => match parse_inspection_response::<VariableDetailResponse>(
                                reply,
                                &stream_output,
                            ) {
                                Ok(response) => {
                                    self.variable_explorer.update(cx, |explorer, cx| {
                                        explorer.set_detail(&variable_name, response, cx);
                                    });
                                }
                                Err(error) => {
                                    log::warn!(
                                        "notebook variable explorer: failed to parse variable detail for `{variable_name}`: {error}"
                                    );
                                    self.variable_explorer.update(cx, |explorer, cx| {
                                        explorer.set_detail_error(
                                            &variable_name,
                                            error.to_string(),
                                            cx,
                                        );
                                    });
                                }
                            },
                        }
                    }
                    cx.notify();
                }
                _ => {}
            }
            return;
        }

        // Handle kernel status updates (these are broadcast to all)
        if let JupyterMessageContent::Status(status) = &message.content {
            self.kernel.set_execution_state(&status.execution_state);
            if matches!(
                status.execution_state,
                ExecutionState::Idle | ExecutionState::Dead
            ) {
                self.clear_all_pending_inputs(cx);
            }
            self.sync_variable_explorer_kernel_state(cx);
            cx.notify();
        }

        if let JupyterMessageContent::UpdateDisplayData(update) = &message.content {
            if let Some(display_id) = update.transient.display_id.as_deref() {
                for cell in self.cell_map.values() {
                    if let Cell::Code(code_cell) = cell {
                        code_cell.update(cx, |cell, cx| {
                            cell.update_display_data(
                                &update.data,
                                &update.metadata,
                                display_id,
                                window,
                                cx,
                            );
                        });
                    }
                }
                self.save_generation = self.save_generation.wrapping_add(1);
            }
            return;
        }

        if let JupyterMessageContent::KernelInfoReply(reply) = &message.content {
            self.kernel.set_kernel_info(reply);

            if let Ok(language_info) = serde_json::from_value::<nbformat::v4::LanguageInfo>(
                serde_json::to_value(&reply.language_info).unwrap(),
            ) {
                self.notebook_item.update(cx, |item, cx| {
                    item.notebook.metadata.language_info = Some(language_info);
                    cx.emit(());
                });
            }
            self.sync_variable_explorer_kernel_state(cx);
            cx.notify();
        }

        // Handle cell-specific messages
        let routed_cell_id = message
            .parent_header
            .as_ref()
            .and_then(|parent_header| self.execution_requests.get(&parent_header.msg_id))
            .cloned()
            .or_else(|| {
                // Fallback for kernels that emit InputRequest without a matching parent msg_id
                if matches!(&message.content, JupyterMessageContent::InputRequest(_)) {
                    self.cell_order.iter().find_map(|cell_id| {
                        let Cell::Code(cell) = self.cell_map.get(cell_id)? else {
                            return None;
                        };
                        cell.read(cx).is_executing().then(|| cell_id.clone())
                    })
                } else {
                    None
                }
            });

        if let Some(cell_id) = routed_cell_id {
            if let Some(Cell::Code(cell)) = self.cell_map.get(&cell_id) {
                cell.update(cx, |cell, cx| {
                    cell.handle_message(message, window, cx);
                });
                self.save_generation = self.save_generation.wrapping_add(1);
            }

            if matches!(&message.content, JupyterMessageContent::ExecuteReply(_))
                && self.variable_explorer.read(cx).auto_refresh()
            {
                self.refresh_variables(cx);
            }
        }
    }

    fn kernel_errored(&mut self, error_message: String, cx: &mut Context<Self>) {
        self.kernel = Kernel::ErroredLaunch(error_message);
        self.sync_variable_explorer_kernel_state(cx);
        cx.notify();
    }
}

fn parse_and_upgrade_notebook(file_content: &str) -> anyhow::Result<nbformat::v4::Notebook> {
    if file_content.trim().is_empty() {
        return Ok(nbformat::v4::Notebook {
            nbformat: 4,
            nbformat_minor: 5,
            cells: vec![],
            metadata: serde_json::from_str("{}").context("Failed to create empty metadata")?,
        });
    }

    let notebook = match nbformat::parse_notebook(file_content) {
        Ok(nb) => nb,
        Err(_) => {
            let mut json: serde_json::Value = serde_json::from_str(file_content)?;
            if let Some(cells) = json.get_mut("cells").and_then(|c| c.as_array_mut()) {
                for cell in cells {
                    if cell.get("id").is_none() {
                        cell["id"] = serde_json::Value::String(Uuid::new_v4().to_string());
                    }
                }
            }
            let repaired_content = serde_json::to_string(&json)?;
            nbformat::parse_notebook(&repaired_content)?
        }
    };

    upgrade_notebook(notebook)
}

fn upgrade_notebook(notebook: nbformat::Notebook) -> anyhow::Result<nbformat::v4::Notebook> {
    match notebook {
        nbformat::Notebook::V4(notebook) => Ok(notebook),
        nbformat::Notebook::V4QuirksMode(notebook) => {
            log::warn!("Repairing notebook cell IDs: {:?}", notebook.quirks());
            Ok(notebook.repair())
        }
        nbformat::Notebook::Legacy(notebook) => nbformat::upgrade_legacy_notebook(notebook),
        nbformat::Notebook::V3(notebook) => nbformat::upgrade_v3_notebook(notebook),
        _ => anyhow::bail!("Unsupported notebook format"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use project::{FakeFs, Project, ProjectItem as _};
    use serde_json::json;
    use settings::SettingsStore;
    use util::path;
    use util::rel_path::rel_path;

    const NOTEBOOK_WITH_ONE_CODE_CELL: &str = r#"{
        "metadata": {
            "kernelspec": {
                "display_name": "Python 3",
                "language": "python",
                "name": "python3"
            },
            "language_info": {
                "name": "python"
            }
        },
        "nbformat": 4,
        "nbformat_minor": 5,
        "cells": [
            {
                "cell_type": "code",
                "id": "cell-one",
                "metadata": {},
                "execution_count": null,
                "outputs": [],
                "source": ["print('hello')"]
            }
        ]
    }"#;

    #[test]
    fn test_upgrade_notebook_repairs_missing_cell_ids() -> anyhow::Result<()> {
        let mut value: serde_json::Value = serde_json::from_str(NOTEBOOK_WITH_ONE_CODE_CELL)?;
        value["cells"][0]
            .as_object_mut()
            .context("cell is not an object")?
            .remove("id");
        let notebook = nbformat::parse_notebook(&serde_json::to_string(&value)?)?;
        assert!(matches!(notebook, nbformat::Notebook::V4QuirksMode(_)));
        let repaired = upgrade_notebook(notebook)?;
        let serialized = nbformat::serialize_notebook(&nbformat::Notebook::V4(repaired))?;
        assert!(matches!(
            nbformat::parse_notebook(&serialized)?,
            nbformat::Notebook::V4(_)
        ));
        let saved: serde_json::Value = serde_json::from_str(&serialized)?;
        assert_eq!(saved["cells"][0]["source"], value["cells"][0]["source"]);
        assert!(
            saved["cells"][0]["id"]
                .as_str()
                .is_some_and(|id| !id.is_empty())
        );
        Ok(())
    }

    #[test]
    fn test_upgrade_notebook_preserves_cell_ids() -> anyhow::Result<()> {
        let notebook = upgrade_notebook(nbformat::parse_notebook(NOTEBOOK_WITH_ONE_CODE_CELL)?)?;
        let value = serde_json::to_value(notebook)?;
        assert_eq!(value["cells"][0]["id"], "cell-one");
        Ok(())
    }

    /// When the configured interpreter doesn't exist (e.g. Python isn't installed),
    /// running a cell must not leave it stuck in the executing state. It should
    /// instead surface the kernel launch error as an error output on the cell.
    #[gpui::test]
    async fn test_run_cell_with_missing_interpreter_shows_error(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/notebooks"),
            json!({ "test.ipynb": NOTEBOOK_WITH_ONE_CODE_CELL }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/notebooks").as_ref()], cx).await;
        cx.update(|cx| ReplStore::init(fs.clone(), cx));

        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        // Select a kernel whose interpreter doesn't exist, simulating a machine
        // where Python isn't installed properly. This is the same path the
        // kernel picker uses.
        let missing_interpreter = path!("/nonexistent/python3");
        let broken_spec = KernelSpecification::Jupyter(LocalKernelSpecification {
            name: "python3".to_string(),
            path: PathBuf::from(missing_interpreter),
            kernelspec: JupyterKernelspec {
                argv: vec![
                    missing_interpreter.to_string(),
                    "-m".to_string(),
                    "ipykernel_launcher".to_string(),
                    "-f".to_string(),
                    "{connection_file}".to_string(),
                ],
                display_name: "Python 3".to_string(),
                language: "python".to_string(),
                interrupt_mode: None,
                metadata: None,
                env: None,
            },
        });
        cx.update(|cx| {
            ReplStore::global(cx).update(cx, |store, cx| {
                store.set_active_kernelspec(worktree_id, broken_spec, cx);
            })
        });

        let notebook_item = cx
            .update(|cx| {
                NotebookItem::try_open(
                    &project,
                    &ProjectPath {
                        worktree_id,
                        path: rel_path("test.ipynb").into(),
                    },
                    cx,
                )
                .expect("ipynb files should be openable as notebooks")
            })
            .await
            .expect("notebook should parse");

        // Don't render the notebook UI itself: its animated kernel status icon
        // schedules a new frame on every render, which makes `run_until_parked`
        // spin forever in tests. The editor entity is created inside an empty
        // window instead; we are testing execution behavior, not rendering.
        let cx = cx.add_empty_window();

        // Launching a kernel probes real TCP ports on localhost, which the
        // deterministic test scheduler cannot drive.
        cx.executor().allow_parking();

        let editor = cx.update(|window, cx| {
            cx.new(|cx| NotebookEditor::new(project.clone(), notebook_item, window, cx))
        });

        // Creating the editor launches the kernel. Wait for the actual launch
        // task, which fails because the interpreter cannot be spawned.
        let pending_kernel = editor.read_with(cx, |editor, _| match &editor.kernel {
            Kernel::StartingKernel(task) => task.clone(),
            _ => panic!("kernel should be starting right after the editor is created"),
        });
        pending_kernel.await;

        editor.read_with(cx, |editor, _| {
            assert!(
                matches!(editor.kernel, Kernel::ErroredLaunch(_)),
                "kernel launch should fail, instead status is: {}",
                editor.kernel.status().to_string()
            );
        });

        // Run the (only) cell via the production action handler.
        editor.update_in(cx, |editor, window, cx| {
            editor.run_current_cell(&Run, window, cx);
        });

        editor.read_with(cx, |editor, cx| {
            let cell_id = editor.cell_order.first().expect("notebook has one cell");
            let Some(Cell::Code(cell)) = editor.cell_map.get(cell_id) else {
                panic!("expected a code cell");
            };
            let cell = cell.read(cx);

            assert!(
                !cell.is_executing(),
                "cell must not be stuck in the executing state when the kernel is not running"
            );

            let nbformat::v4::Cell::Code { outputs, .. } = cell.to_nbformat_cell(cx) else {
                panic!("expected a code cell");
            };
            match outputs.as_slice() {
                [nbformat::v4::Output::Error(error)] => {
                    assert_eq!(error.ename, "Kernel Error");
                    let traceback = error.traceback.join("\n");
                    assert!(
                        traceback.contains("the kernel failed to launch"),
                        "error output should explain why the cell could not run, got: {traceback}"
                    );
                }
                other => panic!("expected a single error output, got: {other:?}"),
            }
        });
    }

    /// Opening a notebook as a single file (its own worktree) leaves the
    /// worktree-relative path empty, so only the absolute path carries the
    /// `.ipynb` extension. `try_open` must still recognize it as a notebook.
    #[gpui::test]
    async fn test_open_single_file_notebook(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/notebooks"),
            json!({ "single.ipynb": NOTEBOOK_WITH_ONE_CODE_CELL }),
        )
        .await;

        let project =
            Project::test(fs.clone(), [path!("/notebooks/single.ipynb").as_ref()], cx).await;
        cx.update(|cx| ReplStore::init(fs.clone(), cx));

        let project_path = project.read_with(cx, |project, cx| {
            let worktree = project.worktrees(cx).next().unwrap();
            let worktree = worktree.read(cx);
            assert!(
                worktree.is_single_file(),
                "opening a bare .ipynb should create a single-file worktree"
            );
            ProjectPath {
                worktree_id: worktree.id(),
                path: worktree.root_entry().unwrap().path.clone(),
            }
        });

        assert!(
            project_path.path.extension().is_none(),
            "single-file worktree relative path should have no extension"
        );

        let notebook_item = cx
            .update(|cx| {
                NotebookItem::try_open(&project, &project_path, cx)
                    .expect("single-file .ipynb should open as a notebook")
            })
            .await
            .expect("notebook should parse");

        notebook_item.read_with(cx, |item, _| {
            assert_eq!(item.notebook.cells.len(), 1);
        });
    }

    /// Notebooks must be saved through the project rather than through the
    /// client's own filesystem, otherwise a remote notebook's path is resolved
    /// against the local machine and the save fails.
    #[gpui::test]
    async fn test_save_goes_through_the_project(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/notebooks"),
            json!({ "test.ipynb": NOTEBOOK_WITH_ONE_CODE_CELL }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/notebooks").as_ref()], cx).await;
        cx.update(|cx| ReplStore::init(fs.clone(), cx));

        let project_path = project.read_with(cx, |project, cx| ProjectPath {
            worktree_id: project.worktrees(cx).next().unwrap().read(cx).id(),
            path: rel_path("test.ipynb").into(),
        });

        let notebook_item = cx
            .update(|cx| {
                NotebookItem::try_open(&project, &project_path, cx)
                    .expect("ipynb files should be openable as notebooks")
            })
            .await
            .expect("notebook should parse");

        // Held across the save: a save that bypasses the project writes the file
        // behind this buffer's back, leaving it stale.
        let buffer = project
            .update(cx, |project, cx| {
                project.open_buffer(project_path.clone(), cx)
            })
            .await
            .expect("notebook buffer should open");

        // Rendering the notebook animates the kernel status icon, which makes
        // `run_until_parked` spin forever; only the editor entity is needed here.
        let cx = cx.add_empty_window();
        let notebook_editor = cx.update(|window, cx| {
            cx.new(|cx| NotebookEditor::new(project.clone(), notebook_item, window, cx))
        });

        let cell_editor = notebook_editor.read_with(cx, |notebook_editor, cx| {
            let cell_id = notebook_editor
                .cell_order
                .first()
                .expect("notebook has one cell");
            let Some(Cell::Code(cell)) = notebook_editor.cell_map.get(cell_id) else {
                panic!("expected a code cell");
            };
            cell.read(cx).editor().clone()
        });
        cell_editor.update_in(cx, |cell_editor, window, cx| {
            cell_editor.set_text("print('goodbye')", window, cx);
        });

        notebook_editor
            .update_in(cx, |notebook_editor, window, cx| {
                notebook_editor.save(SaveOptions::default(), project.clone(), window, cx)
            })
            .await
            .expect("saving the notebook should succeed");

        let saved = String::from_utf8(
            fs.read_file_sync(path!("/notebooks/test.ipynb"))
                .expect("notebook should still exist"),
        )
        .expect("notebook should be valid UTF-8");
        assert!(
            saved.contains("print('goodbye')"),
            "the edited cell should be written to the notebook, got: {saved}"
        );

        buffer.read_with(cx, |buffer, _| {
            assert_eq!(
                buffer.text(),
                saved,
                "the project's buffer should hold the saved notebook"
            );
            assert!(!buffer.is_dirty(), "saving should leave the buffer clean");
        });
    }

    #[derive(Debug)]
    struct FakeRunningKernel {
        request_tx: futures::channel::mpsc::Sender<JupyterMessage>,
        stdin_tx: futures::channel::mpsc::Sender<JupyterMessage>,
        working_directory: PathBuf,
        execution_state: ExecutionState,
        kernel_info: Option<jupyter_protocol::KernelInfoReply>,
    }

    impl crate::kernels::RunningKernel for FakeRunningKernel {
        fn request_tx(&self) -> futures::channel::mpsc::Sender<JupyterMessage> {
            self.request_tx.clone()
        }

        fn stdin_tx(&self) -> futures::channel::mpsc::Sender<JupyterMessage> {
            self.stdin_tx.clone()
        }

        fn working_directory(&self) -> &PathBuf {
            &self.working_directory
        }

        fn execution_state(&self) -> &ExecutionState {
            &self.execution_state
        }

        fn set_execution_state(&mut self, state: ExecutionState) {
            self.execution_state = state;
        }

        fn kernel_info(&self) -> Option<&jupyter_protocol::KernelInfoReply> {
            self.kernel_info.as_ref()
        }

        fn set_kernel_info(&mut self, info: jupyter_protocol::KernelInfoReply) {
            self.kernel_info = Some(info);
        }

        fn force_shutdown(
            &mut self,
            _window: &mut Window,
            _cx: &mut App,
        ) -> Task<anyhow::Result<()>> {
            Task::ready(Ok(()))
        }

        fn kill(&mut self) {}
    }

    #[gpui::test]
    async fn test_variable_explorer_auto_refresh_manual_refresh_and_inspect(
        cx: &mut TestAppContext,
    ) {
        use crate::notebook::INSPECTION_EXPRESSION_KEY;
        use jupyter_protocol::{
            ExecuteReply, ExecutionCount, ExpressionResult, Media, MediaType, ReplyStatus,
        };
        use std::collections::HashMap as StdHashMap;

        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/notebooks"),
            json!({ "test.ipynb": NOTEBOOK_WITH_ONE_CODE_CELL }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/notebooks").as_ref()], cx).await;
        cx.update(|cx| ReplStore::init(fs.clone(), cx));

        let project_path = project.read_with(cx, |project, cx| ProjectPath {
            worktree_id: project.worktrees(cx).next().unwrap().read(cx).id(),
            path: rel_path("test.ipynb").into(),
        });

        let notebook_item = cx
            .update(|cx| {
                NotebookItem::try_open(&project, &project_path, cx)
                    .expect("ipynb files should open")
            })
            .await
            .expect("notebook should parse");

        let cx = cx.add_empty_window();
        let editor = cx.update(|window, cx| {
            cx.new(|cx| NotebookEditor::new(project.clone(), notebook_item, window, cx))
        });

        let (request_tx, mut request_rx) = futures::channel::mpsc::channel(16);
        let (stdin_tx, _stdin_rx) = futures::channel::mpsc::channel(16);

        editor.update(cx, |editor, cx| {
            editor.kernel = Kernel::RunningKernel(Box::new(FakeRunningKernel {
                request_tx,
                stdin_tx,
                working_directory: PathBuf::from("/notebooks"),
                execution_state: ExecutionState::Idle,
                kernel_info: None,
            }));
            editor.sync_variable_explorer_kernel_state(cx);
        });

        // Execute cell 0.
        editor.update_in(cx, |editor, window, cx| {
            editor.run_current_cell(&Run, window, cx);
        });

        let cell_request = request_rx
            .try_recv()
            .expect("cell execute request should be sent");
        assert!(matches!(
            &cell_request.content,
            JupyterMessageContent::ExecuteRequest(req) if !req.silent && req.store_history
        ));

        // Deliver cell ExecuteReply -> triggers silent auto-refresh.
        let cell_reply = JupyterMessage::new(
            ExecuteReply {
                status: ReplyStatus::Ok,
                execution_count: ExecutionCount::new(1),
                payload: Vec::new(),
                user_expressions: None,
                error: None,
            },
            Some(&cell_request),
        );

        editor.update_in(cx, |editor, window, cx| {
            editor.route(&cell_reply, window, cx);
        });

        let inspect_request = request_rx
            .try_recv()
            .expect("auto-refresh should send silent execute_request");
        match &inspect_request.content {
            JupyterMessageContent::ExecuteRequest(req) => {
                assert!(req.silent, "variable inspection must be silent");
                assert!(
                    !req.store_history,
                    "variable inspection must not store history"
                );
                assert!(
                    req.user_expressions
                        .as_ref()
                        .is_some_and(|map| map.contains_key(INSPECTION_EXPRESSION_KEY))
                );
            }
            other => panic!("expected ExecuteRequest, got {other:?}"),
        }

        // Deliver silent variable list reply.
        let mut list_expressions = StdHashMap::new();
        list_expressions.insert(
            INSPECTION_EXPRESSION_KEY.to_string(),
            ExpressionResult::Ok {
                data: Media::new(vec![MediaType::Plain(
                    json!({
                        "variables": [
                            { "name": "weights", "type": "ndarray", "shape": "(4, 4)", "value": "array([[1.0]])" }
                        ],
                        "total_count": 1,
                        "truncated": false
                    })
                    .to_string(),
                )]),
                metadata: serde_json::Map::new(),
            },
        );
        let list_reply = JupyterMessage::new(
            ExecuteReply {
                status: ReplyStatus::Ok,
                execution_count: ExecutionCount::new(1),
                payload: Vec::new(),
                user_expressions: Some(list_expressions),
                error: None,
            },
            Some(&inspect_request),
        );

        editor.update_in(cx, |editor, window, cx| {
            editor.route(&list_reply, window, cx);
        });

        // Verify variables updated without polluting cell outputs.
        editor.read_with(cx, |editor, cx| {
            let explorer = editor.variable_explorer.read(cx);
            assert_eq!(explorer.variables().len(), 1);
            assert_eq!(explorer.variables()[0].name, "weights");
            assert_eq!(explorer.variables()[0].shape.as_deref(), Some("(4, 4)"));

            let cell_id = editor.cell_order.first().expect("cell exists");
            let Some(Cell::Code(cell)) = editor.cell_map.get(cell_id) else {
                panic!("expected code cell");
            };
            assert!(
                !cell.read(cx).has_outputs(),
                "silent inspection reply must not leak into cell outputs"
            );
        });

        // Click variable to inspect -> triggers silent detail request.
        editor.update_in(cx, |editor, window, cx| {
            editor.toggle_variable_explorer(&ToggleVariableExplorer, window, cx);
            editor.variable_explorer.update(cx, |explorer, cx| {
                explorer.select_variable("weights".to_string(), cx);
            });
        });

        let detail_request = request_rx
            .try_recv()
            .expect("selecting a variable should send detail inspection request");
        assert!(matches!(
            &detail_request.content,
            JupyterMessageContent::ExecuteRequest(req) if req.silent && !req.store_history
        ));

        let mut detail_expressions = StdHashMap::new();
        detail_expressions.insert(
            INSPECTION_EXPRESSION_KEY.to_string(),
            ExpressionResult::Ok {
                data: Media::new(vec![MediaType::Plain(
                    json!({
                        "found": true,
                        "variable": {
                            "name": "weights",
                            "type": "numpy.ndarray",
                            "shape": "(4, 4)",
                            "dtype": "float64",
                            "memory_bytes": 128,
                            "value": "array([[1.0, 0.0]])",
                            "truncated": false
                        }
                    })
                    .to_string(),
                )]),
                metadata: serde_json::Map::new(),
            },
        );
        let detail_reply = JupyterMessage::new(
            ExecuteReply {
                status: ReplyStatus::Ok,
                execution_count: ExecutionCount::new(1),
                payload: Vec::new(),
                user_expressions: Some(detail_expressions),
                error: None,
            },
            Some(&detail_request),
        );

        editor.update_in(cx, |editor, window, cx| {
            editor.route(&detail_reply, window, cx);
        });

        editor.read_with(cx, |editor, cx| {
            let detail = editor
                .variable_explorer
                .read(cx)
                .selected_variable_detail()
                .expect("detail should be populated");
            assert_eq!(detail.type_name, "numpy.ndarray");
            assert_eq!(detail.memory_bytes, Some(128));
        });

        // Disabling auto-refresh suppresses automatic refresh on cell completion,
        // while manual RefreshVariables still triggers inspection.
        editor.update(cx, |editor, cx| {
            editor.variable_explorer.update(cx, |explorer, cx| {
                explorer.set_auto_refresh(false, cx);
            });
        });
        editor.update_in(cx, |editor, window, cx| {
            editor.run_current_cell(&Run, window, cx);
        });
        let second_cell_request = request_rx
            .try_recv()
            .expect("second cell request should be sent");
        let second_cell_reply = JupyterMessage::new(
            ExecuteReply {
                status: ReplyStatus::Ok,
                execution_count: ExecutionCount::new(2),
                payload: Vec::new(),
                user_expressions: None,
                error: None,
            },
            Some(&second_cell_request),
        );
        editor.update_in(cx, |editor, window, cx| {
            editor.route(&second_cell_reply, window, cx);
        });
        assert!(
            request_rx.try_recv().is_err(),
            "auto-refresh off should not send automatic inspection request"
        );

        editor.update_in(cx, |editor, window, cx| {
            editor.handle_refresh_variables(&RefreshVariables, window, cx);
        });
        let manual_request = request_rx
            .try_recv()
            .expect("manual refresh should send silent inspection request");
        assert!(matches!(
            &manual_request.content,
            JupyterMessageContent::ExecuteRequest(req) if req.silent && !req.store_history
        ));
    }

    #[test]
    fn test_default_new_notebook_json_parses_as_valid_v4() -> anyhow::Result<()> {
        let json = default_new_notebook_json()?;
        let parsed = parse_and_upgrade_notebook(&json)?;
        assert_eq!(parsed.nbformat, 4);
        assert_eq!(parsed.cells.len(), 1);
        assert!(matches!(parsed.cells[0], nbformat::v4::Cell::Code { .. }));
        Ok(())
    }

    #[gpui::test]
    async fn test_new_jupyter_notebook_creates_unique_files(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
            init(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(path!("/project"), json!({ "untitled.ipynb": "" }))
            .await;

        let project = Project::test(fs.clone(), [path!("/project").as_ref()], cx).await;
        let worktree_id = project.read_with(cx, |project, cx| {
            project.worktrees(cx).next().unwrap().read(cx).id()
        });

        let next_path =
            cx.read(|cx| next_available_notebook_path(&project, worktree_id, cx));
        assert_eq!(next_path.path.as_unix_str(), "untitled-1.ipynb");
    }

    /// Regression test for interactive stdin (zed#67983):
    /// 1. Cell execution sends `allow_stdin: true`.
    /// 2. `InputRequest` routed to the notebook creates a pending prompt on the cell.
    /// 3. Submitting the prompt emits `InputReply` on `kernel.stdin_tx()` and echoes input
    ///    (masking password prompts).
    #[gpui::test]
    async fn test_notebook_interactive_stdin_end_to_end(cx: &mut TestAppContext) {
        use jupyter_protocol::{InputRequest, Status};

        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/notebooks"),
            json!({ "stdin.ipynb": NOTEBOOK_WITH_ONE_CODE_CELL }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/notebooks").as_ref()], cx).await;
        cx.update(|cx| ReplStore::init(fs.clone(), cx));

        let project_path = project.read_with(cx, |project, cx| ProjectPath {
            worktree_id: project.worktrees(cx).next().unwrap().read(cx).id(),
            path: rel_path("stdin.ipynb").into(),
        });

        let notebook_item = cx
            .update(|cx| {
                NotebookItem::try_open(&project, &project_path, cx)
                    .expect("ipynb files should open")
            })
            .await
            .expect("notebook should parse");

        let cx = cx.add_empty_window();
        let editor = cx.update(|window, cx| {
            cx.new(|cx| NotebookEditor::new(project.clone(), notebook_item, window, cx))
        });

        let (request_tx, mut request_rx) = futures::channel::mpsc::channel(16);
        let (stdin_tx, mut stdin_rx) = futures::channel::mpsc::channel(16);

        editor.update(cx, |editor, cx| {
            editor.kernel = Kernel::RunningKernel(Box::new(FakeRunningKernel {
                request_tx,
                stdin_tx,
                working_directory: PathBuf::from("/notebooks"),
                execution_state: ExecutionState::Idle,
                kernel_info: None,
            }));
            editor.sync_variable_explorer_kernel_state(cx);
        });

        // Execute cell and verify allow_stdin: true.
        editor.update_in(cx, |editor, window, cx| {
            editor.run_current_cell(&Run, window, cx);
        });

        let cell_request = request_rx
            .try_recv()
            .expect("cell execute request should be sent");
        match &cell_request.content {
            JupyterMessageContent::ExecuteRequest(req) => {
                assert!(
                    req.allow_stdin,
                    "notebook ExecuteRequest must set allow_stdin: true"
                );
            }
            other => panic!("expected ExecuteRequest, got {other:?}"),
        }

        // Kernel sends password InputRequest for the cell execution.
        let input_req = JupyterMessage::new(
            InputRequest {
                prompt: "Token: ".to_string(),
                password: true,
            },
            Some(&cell_request),
        );
        editor.update_in(cx, |editor, window, cx| {
            editor.route(&input_req, window, cx);
        });

        let cell_entity = editor.read_with(cx, |editor, _| {
            let cell_id = editor.cell_order.first().expect("cell exists");
            match editor.cell_map.get(cell_id) {
                Some(Cell::Code(cell)) => cell.clone(),
                _ => panic!("expected code cell"),
            }
        });

        cell_entity.read_with(cx, |cell, _| {
            assert_eq!(cell.pending_input_details(), Some(("Token: ", true)));
        });

        // User enters secret and submits.
        cell_entity.update_in(cx, |cell, window, cx| {
            cell.set_pending_input_text_for_test("s3cr3t", window, cx);
            cell.submit_input(window, cx);
        });

        let stdin_reply = stdin_rx
            .try_recv()
            .expect("submitting cell stdin should send InputReply on stdin_tx");
        match &stdin_reply.content {
            JupyterMessageContent::InputReply(reply) => {
                assert_eq!(reply.value, "s3cr3t");
            }
            other => panic!("expected InputReply, got {other:?}"),
        }
        assert_eq!(
            stdin_reply.parent_header.as_ref().map(|h| &h.msg_id),
            Some(&input_req.header.msg_id)
        );

        // Verify password was masked in echoed output and prompt cleared.
        cell_entity.read_with(cx, |cell, cx| {
            assert!(!cell.has_pending_input());
            let nbformat::v4::Cell::Code { outputs, .. } = cell.to_nbformat_cell(cx) else {
                panic!("expected code cell");
            };
            let echoed = match outputs.first() {
                Some(nbformat::v4::Output::Stream { text, .. }) => &text.0,
                other => panic!("expected echoed stream output, got {other:?}"),
            };
            assert!(echoed.contains("Token: ******"), "got echoed: {echoed:?}");
            assert!(!echoed.contains("s3cr3t"), "password must not be echoed");
        });

        // Another InputRequest cleared when kernel goes idle (e.g. interrupted).
        let second_req = JupyterMessage::new(
            InputRequest {
                prompt: "Name: ".to_string(),
                password: false,
            },
            Some(&cell_request),
        );
        editor.update_in(cx, |editor, window, cx| {
            editor.route(&second_req, window, cx);
        });
        assert!(cell_entity.read_with(cx, |cell, _| cell.has_pending_input()));

        let idle_msg = JupyterMessage::new(
            Status {
                execution_state: ExecutionState::Idle,
            },
            Some(&cell_request),
        );
        editor.update_in(cx, |editor, window, cx| {
            editor.route(&idle_msg, window, cx);
        });
        assert!(
            !cell_entity.read_with(cx, |cell, _| cell.has_pending_input()),
            "pending stdin prompt must clear when kernel transitions to idle"
        );
    }

    /// Heavy-notebook performance & streaming behavior:
    /// 1. Saved outputs stay lazily unhydrated until render/access while remaining serializable.
    /// 2. Rapid stream bursts merge into a single bounded stream output and truncate cleanly.
    /// 3. ClearOutput (immediate & deferred wait) and UpdateDisplayData work on code cells.
    #[gpui::test]
    async fn test_heavy_notebook_lazy_hydration_and_stream_merging(cx: &mut TestAppContext) {
        use jupyter_protocol::{
            ClearOutput, DisplayData, ExecuteReply, ExecutionCount, Media, MediaType, ReplyStatus,
            Stdio, StreamContent, Transient, UpdateDisplayData,
        };

        cx.update(|cx| {
            let settings_store = SettingsStore::test(cx);
            cx.set_global(settings_store);
            theme_settings::init(theme::LoadThemes::JustBase, cx);
            editor::init(cx);
        });

        let notebook_with_saved_output = json!({
            "metadata": { "language_info": { "name": "python" } },
            "nbformat": 4,
            "nbformat_minor": 5,
            "cells": [
                {
                    "cell_type": "code",
                    "id": "heavy-cell",
                    "metadata": {},
                    "execution_count": 1,
                    "source": ["print('hi')"],
                    "outputs": [
                        {
                            "output_type": "stream",
                            "name": "stdout",
                            "text": ["saved output line\n"]
                        }
                    ]
                }
            ]
        })
        .to_string();

        let fs = FakeFs::new(cx.executor());
        fs.insert_tree(
            path!("/notebooks"),
            json!({ "heavy.ipynb": notebook_with_saved_output }),
        )
        .await;

        let project = Project::test(fs.clone(), [path!("/notebooks").as_ref()], cx).await;
        cx.update(|cx| ReplStore::init(fs.clone(), cx));

        let project_path = project.read_with(cx, |project, cx| ProjectPath {
            worktree_id: project.worktrees(cx).next().unwrap().read(cx).id(),
            path: rel_path("heavy.ipynb").into(),
        });

        let notebook_item = cx
            .update(|cx| {
                NotebookItem::try_open(&project, &project_path, cx)
                    .expect("ipynb files should open")
            })
            .await
            .expect("notebook should parse");

        let cx = cx.add_empty_window();
        let editor = cx.update(|window, cx| {
            cx.new(|cx| NotebookEditor::new(project.clone(), notebook_item, window, cx))
        });

        let cell_entity = editor.read_with(cx, |editor, _| {
            let cell_id = editor.cell_order.first().expect("cell exists");
            match editor.cell_map.get(cell_id) {
                Some(Cell::Code(cell)) => cell.clone(),
                _ => panic!("expected code cell"),
            }
        });

        // Saved outputs are NOT eagerly hydrated on open, yet has_outputs() and save stay intact.
        cell_entity.read_with(cx, |cell, cx| {
            assert!(!cell.is_outputs_hydrated());
            assert!(cell.has_outputs());
            let nbformat::v4::Cell::Code { outputs, .. } = cell.to_nbformat_cell(cx) else {
                panic!("expected code cell");
            };
            assert_eq!(outputs.len(), 1);
        });

        // Clear and stream a large burst of 600 lines.
        let (request_tx, mut request_rx) = futures::channel::mpsc::channel(16);
        let (stdin_tx, _stdin_rx) = futures::channel::mpsc::channel(16);
        editor.update(cx, |editor, cx| {
            editor.kernel = Kernel::RunningKernel(Box::new(FakeRunningKernel {
                request_tx,
                stdin_tx,
                working_directory: PathBuf::from("/notebooks"),
                execution_state: ExecutionState::Idle,
                kernel_info: None,
            }));
        });

        editor.update_in(cx, |editor, window, cx| {
            editor.run_current_cell(&Run, window, cx);
        });
        let exec_req = request_rx.try_recv().expect("execute request sent");

        editor.update_in(cx, |editor, window, cx| {
            for i in 0..600 {
                let msg = JupyterMessage::new(
                    StreamContent {
                        name: Stdio::Stdout,
                        text: format!("line-{i:04}\n"),
                    },
                    Some(&exec_req),
                );
                editor.route(&msg, window, cx);
            }
            let reply = JupyterMessage::new(
                ExecuteReply {
                    status: ReplyStatus::Ok,
                    execution_count: ExecutionCount::new(2),
                    payload: Vec::new(),
                    user_expressions: None,
                    error: None,
                },
                Some(&exec_req),
            );
            editor.route(&reply, window, cx);
        });

        // All 600 chunks must merge into ONE stream output (not 600 entities!).
        cell_entity.read_with(cx, |cell, cx| {
            assert_eq!(cell.rendered_outputs_len(), 1);
            let nbformat::v4::Cell::Code { outputs, .. } = cell.to_nbformat_cell(cx) else {
                panic!("expected code cell");
            };
            assert_eq!(outputs.len(), 1);
            if let nbformat::v4::Output::Stream { text, .. } = &outputs[0] {
                assert!(text.0.contains("line-0000"));
                assert!(text.0.contains("line-0599"));
            } else {
                panic!("expected merged stream output");
            }
        });

        // Verify ClearOutput(wait: true) clears on next output, and UpdateDisplayData updates in place.
        editor.update_in(cx, |editor, window, cx| {
            let clear_wait =
                JupyterMessage::new(ClearOutput { wait: true }, Some(&exec_req));
            editor.route(&clear_wait, window, cx);

            let display = JupyterMessage::new(
                DisplayData {
                    data: Media::new(vec![MediaType::Plain("initial".to_string())]),
                    metadata: serde_json::Map::new(),
                    transient: Some(Transient {
                        display_id: Some("plot-1".to_string()),
                    }),
                },
                Some(&exec_req),
            );
            editor.route(&display, window, cx);

            let update = JupyterMessage::new(
                UpdateDisplayData {
                    data: Media::new(vec![MediaType::Latex(r"$$E = mc^2$$".to_string())]),
                    metadata: serde_json::Map::new(),
                    transient: Transient {
                        display_id: Some("plot-1".to_string()),
                    },
                },
                None,
            );
            editor.route(&update, window, cx);
        });

        cell_entity.read_with(cx, |cell, _| {
            assert_eq!(cell.rendered_outputs_len(), 1);
        });
    }
}
