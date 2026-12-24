use std::io;

use anyhow::Result;
use org_lsp::OrgLspServer;

fn main() -> Result<()> {
    let mut server = OrgLspServer::new();
    let stdin = io::stdin();
    let stdout = io::stdout();
    server.run_stdio(stdin.lock(), stdout.lock())
}
