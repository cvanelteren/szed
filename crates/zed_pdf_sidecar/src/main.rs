//! Standalone `zed-pdf-sidecar` binary speaking newline-delimited JSON-RPC 2.0 over stdio.

use anyhow::Result;
use std::io;
use std::sync::Arc;
use zed_pdf_sidecar::backend::{AutoPdfBackend, PdfBackend as _};
use zed_pdf_sidecar::{PdfSidecarSession, run_stdio_loop_async};

fn main() -> Result<()> {
    let backend = Arc::new(AutoPdfBackend::detect());
    log::info!(
        "zed-pdf-sidecar initialized with `{}` backend",
        backend.backend_name()
    );
    let session = PdfSidecarSession::new(backend)?;

    let stdin = io::stdin();
    let stdout = io::stdout();
    run_stdio_loop_async(session, stdin.lock(), stdout)
}
