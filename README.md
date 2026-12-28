> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

<p align="center">
  <img src="./assets/images/szed_logo.svg" alt="szed (Scientific Zed) logo" width="104" height="104" />
</p>

<h1 align="center">szed (Scientific Zed)</h1>

<p align="center">
  An experimental fork of <a href="https://zed.dev">Zed</a> prototyping a <strong>generic GPUI custom-view extension system</strong> and <strong>scientific computing / academic writing workflows</strong> — built with the explicit goal of becoming part of main Zed.
</p>

---

## Clear Intent: Built to Be Upstreamed Into Main Zed

> **`szed` is not intended to be a permanent competing fork of Zed.**
>
> This repository exists for two reasons:
> 1. **Let scientists and researchers test these workflows today** — native GPU-accelerated PDF viewing, bidirectional LaTeX SyncTeX, instant Typst live preview (`typst watch`), Org-mode and hybrid Obsidian vault workflows, and JupyterLab-grade notebook ergonomics inside Zed.
> 2. **Serve as a clean, modular reference implementation for upstream Zed** — demonstrating how Zed's extension system can support GPUI-native custom views, declarative themed chrome, language-agnostic sidecar workers (Rust, Python, Lua, Julia, Go, etc.), and WIT `v0.9.0` WASM callbacks, **with the goal that Zed's core team adopts, refines, or merges these capabilities into `zed-industries/zed`**.

To stay tightly synced with upstream Zed, core changes live in isolated new workspace crates (`extension_sidecar`, `extension_views`, `orca_panel`, `org_core`, `org_lsp`, `org_mode`), and automated CI ([sync-upstream-zed.yml](./.github/workflows/sync-upstream-zed.yml)) tests merging every new upstream Zed release into `main` and drafts updated `szed` builds.

---

## What's Inside

### 1. Generic Custom-View Extension Toolkit
Built so **anyone** can write native GPUI views and workspace commands for Zed in **Rust/WASM, Python, Lua, Julia, Node, or Go** without touching Zed core:
- **`crates/extension_sidecar`** — Reusable newline-delimited JSON-RPC 2.0 stdio transport, declarative GPUI-themed chrome (`UiNode`: toolbars, buttons, editable text inputs, badges, sidebars), tiled viewport canvas + interactive overlays (`HighlightRect`, `TextBox`, `LinkTarget`), bounded shared-memory tile transport (`ShmTileWriter` with strict path/size caps), and non-blocking off-thread process reaping.
- **`crates/extension_views`** — GPUI-native `ExtensionViewItem` (`workspace::Item` + `ProjectItem`), viewport-driven lazy tile loading & GPU texture eviction, off-main-thread tile decoding (`background_spawn`), `ExtensionViewRegistry`, `ExtensionMessageBus`, and generic manifest-driven command dispatch.
- **`crates/extension` / `extension_api` / `extension_host`** — Adds `[custom_views.*]`, `[commands.*]`, and `[sidecars.*]` to `extension.toml`, `ExtensionCustomViewProxy`, and backwards-compatible WIT `since_v0.9.0` bindings (leaving `since_v0.8.0` untouched).

### 2. Reference Science Extensions (Built on the Generic API)
- **PDF Viewer** (`extensions/pdf-viewer` + `crates/zed_pdf_sidecar`) — Native GPUI PDF viewer (`*.pdf`) with swappable `PdfBackend` trait (raw P6 PPM Poppler backend, 4-worker parallel rendering, HiDPI-aware rasterization), `Ctrl+=`/`-`/`0`/`Ctrl+Scroll` zoom, live search, debounced reload preserving zoom & scroll, and `pdf.scroll_to` / `pdf.highlight` / `pdf.clicked` bus messaging.
- **LaTeX SyncTeX** (`extensions/latex-sync` + `crates/zed_latex_sync_sidecar`) — Bidirectional forward search (`synctex` CLI + `texlab` fallback) and `Ctrl+Click` inverse search wired to `pdf-viewer`.
- **Typst Live Preview & Watch** (`extensions/typst-sync` + `crates/zed_typst_sync_sidecar`) — Persistent `typst watch` background compilation (~15–40ms incremental recompiles) + `typst-preview://` live view + `tinymist` LSP sync.

### 3. Jupyter Notebook Ergonomics (`crates/repl/src/notebook`)
- **Lossless save & clipboard** — Preserves full `nbformat` outputs (plots, tables, JSON, Markdown, stderr) and Markdown attachments across save and copy/cut/paste, marking clean only after write succeeds.
- **Notebook Variable Explorer** (`variable_explorer.rs`) — Toggleable `Variables` drawer in the notebook status bar that lists live kernel variables via silent inspection, filters by name/type/value, and inspects shape, dtype, memory usage, and full values.
- **Cell-type switcher dropdown** (`Code` / `Markdown` / `Raw`) right next to the Kernel Selector.
- **Standard Jupyter Command-Mode shortcuts** (`Escape`): `a`/`b` (insert above/below), `m`/`y` (convert to Markdown/Code), `j`/`k` (navigate), `c`/`x`/`v` (copy/cut/paste cell), `Shift+M` (merge below), `i i` (interrupt), `0 0` (restart), plus `Run All Above`, `Run All Below`, and `Clear Cell Output`.

### 4. Native Orca Chats Dock Panel (`crates/orca_panel`)
- **Direct local Orca connection** — Native GPUI dock panel (`Orca Chats`, View menu or dock icon) connecting directly to the local Orca CLI/runtime (`orca-ide status`, `agent list/read/send/installed/launch --json`).
- **Workspace & state filtering** — Browse active and recent Orca sessions, toggle workspace-scoped filtering, and filter by status (`Chats` / `Working` / `All`) or text search.
- **Live Markdown transcripts & composer** — Read live Markdown transcripts with grouped tool calls, attach active editor file/line references, launch new Orca chats from the inline launcher bar, and send replies or `--now`-steer running turns directly from `szed`.

### 5. Org-mode & Hybrid Obsidian Vault (`crates/org_core`, `crates/org_lsp`, `crates/org_mode`, `extensions/org`)
- **Outliner, TODOs & Agenda** — Three-state Emacs-style heading folding (`Tab` / `Shift+Tab`), TODO cycling (`Ctrl+C Ctrl+T`), checkbox toggling (`Ctrl+C Ctrl+C`), tag editing, active/inactive timestamps, Org table alignment, Daily Notes with open-task carry-over (`Ctrl+Alt+D`), and Quick Capture (`Ctrl+Alt+C`).
- **Hybrid `.org` + `.md` Vault & Backlinks** — Indexes both Org and Markdown notes by `:ID:`, titles, and `[[wikilinks]]`. Open the **Org Vault Panel** (`Ctrl+Alt+V` on Linux/Windows, `Cmd+Ctrl+V` on macOS) to inspect live Backlinks, convert Unlinked Mentions into links in one click, filter cross-vault Agenda items, and browse Tags.
- **Interactive Knowledge Graph** — Open the native GPUI **Knowledge Graph** (`Ctrl+Alt+G` on Linux/Windows, `Cmd+Ctrl+G` on macOS) with local and global modes, force-directed layout, pan/zoom, and click-to-open note navigation.
- **Live Side Preview, Org-Babel & Export** — Open a live rendered **Org Preview** beside the editor (`Ctrl+Shift+V` on Linux/Windows, `Cmd+Shift+V` on macOS) with math, tables, images, SVGs, and PDF embeds. Run `#+BEGIN_SRC` Babel blocks against Jupyter kernels (`Ctrl+Alt+Enter` / `Cmd+Alt+Enter`) with `#+RESULTS:` writeback, or export directly to Typst and PDF.
- **Bundled Org Grammar & Vault LSP (`extensions/org` + `org-lsp`)** — Ships tree-sitter Org syntax highlighting, outline, code-block injections, and `org-lsp` for link navigation, `[[` / `:tag:` completions, hover note previews, link-safe rename, and broken-link diagnostics.

---

## Screenshots

### Science Extensions & Notebooks
| Native GPUI PDF Viewer | Typst Live Preview (`typst watch`) |
| :---: | :---: |
| ![PDF viewer](./assets/szed/pdf-viewer.png) | ![Typst live preview](./assets/szed/typst-watch.png) |

| Jupyter Notebook Editor | Notebook Variable Explorer |
| :---: | :---: |
| ![Jupyter notebook](./assets/szed/notebook.png) | ![Notebook Variable Explorer](./assets/szed/notebook-variable-explorer.png) |

### Orca Chats Dock Panel
![Orca Chats dock panel alongside LaTeX and Typst files in szed](./assets/szed/orca-panel.png)

<details>
<summary>Inline New Orca Chat launcher</summary>

![Inline New Orca Chat launcher in szed](./assets/szed/orca-panel-new-chat.png)

</details>

---

## Quick Start

### Building from Source
```bash
cargo build --release --locked \
  -p zed -p org_lsp -p zed_pdf_sidecar -p zed_latex_sync_sidecar -p zed_typst_sync_sidecar \
  --bin zed --bin org-lsp --bin zed-pdf-sidecar --bin zed-latex-sync-sidecar --bin zed-typst-sync-sidecar
```

### Installing the Reference Science Extensions (Linux)
```bash
EXT_DIR="${XDG_DATA_HOME:-$HOME/.local/share}/zed/extensions/installed"
mkdir -p "$EXT_DIR"
ln -sfn "$PWD/extensions/pdf-viewer" "$EXT_DIR/pdf-viewer"
ln -sfn "$PWD/extensions/latex-sync" "$EXT_DIR/latex-sync"
ln -sfn "$PWD/extensions/typst-sync" "$EXT_DIR/typst-sync"
```
To enable Org syntax highlighting and `org-lsp`, install `extensions/org` as a Dev Extension (`zed: install dev extension`) and ensure `org-lsp` is on your `PATH`.

### Runtime Dependencies
- **PDF Viewer**: `poppler-utils` (`pdftoppm`, `pdfinfo`, `pdftotext`)
- **LaTeX SyncTeX**: `synctex` (from TeX Live) and/or `texlab`
- **Typst**: `typst` and optionally `tinymist`
- **Org Vault LSP**: `org-lsp` binary on `PATH` (bundled in release packages)
- **Experimental Jupyter Notebook Editor** (in release builds): launch with `LOCAL_NOTEBOOK_DEV=1`

### Running Tests
```bash
cargo test --locked \
  -p extension_sidecar -p zed_pdf_sidecar -p zed_latex_sync_sidecar -p zed_typst_sync_sidecar \
  -p extension -p extension_host -p repl -p orca_panel -p org_core -p org_lsp -p org_mode --lib
```

---

## Licensing & Upstream Attribution

`szed` is derived from [Zed](https://github.com/zed-industries/zed) and retains Zed's GPL-3.0-or-later / Apache-2.0 licensing. All credit for Zed and GPUI belongs to Zed Industries and the Zed community. See [SZED.md](./SZED.md) for architecture notes and [CONTRIBUTING.md](./CONTRIBUTING.md) for upstream contribution guidelines.
