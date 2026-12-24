use zed::settings::LspSettings;
use zed_extension_api::{self as zed, LanguageServerId, Result, serde_json};

struct OrgExtension;

impl OrgExtension {
    fn language_server_binary_path(
        &self,
        worktree: &zed::Worktree,
    ) -> Result<(String, Vec<String>)> {
        let binary_settings = LspSettings::for_worktree("org-lsp", worktree)
            .ok()
            .and_then(|lsp_settings| lsp_settings.binary);

        let args = binary_settings
            .as_ref()
            .and_then(|binary| binary.arguments.clone())
            .unwrap_or_default();

        if let Some(path) = binary_settings.and_then(|binary| binary.path) {
            return Ok((path, args));
        }

        if let Some(path) = worktree.which("org-lsp") {
            return Ok((path, args));
        }

        Err(
            "org-lsp binary not found on PATH; install org-lsp or set lsp.org-lsp.binary.path"
                .to_string(),
        )
    }
}

impl zed::Extension for OrgExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let (command, args) = self.language_server_binary_path(worktree)?;
        Ok(zed::Command {
            command,
            args,
            env: Default::default(),
        })
    }

    fn language_server_workspace_configuration(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<Option<serde_json::Value>> {
        let settings = LspSettings::for_worktree("org-lsp", worktree)
            .ok()
            .and_then(|lsp_settings| lsp_settings.settings)
            .unwrap_or_default();

        Ok(Some(serde_json::json!({
            "org-lsp": settings
        })))
    }
}

zed::register_extension!(OrgExtension);
