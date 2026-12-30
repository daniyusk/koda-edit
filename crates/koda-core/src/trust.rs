//! Máquina de estados headless de *Workspace Trust* ([`TrustState`]) e guarda de
//! privilégios de comandos ([`CommandOrigin`]) no núcleo síncrono `koda-core`.
//!
//! Mantém `koda-core` 100% livre de `koda-plugin`, `sha2` ou I/O de disco: a persistência
//! SHA-256 em `$DATA_DIR/koda/workspace_trust/<sha256>.toml` ocorre no host (`koda-plugin`),
//! enquanto o núcleo impõe *fail-closed* por padrão (`TrustState::Restricted`), projeta o
//! indicador visual na barra de status e bloqueia incondicionalmente comandos privilegiados
//! originados por links clicáveis, respostas LSP ou plugins.

use core::fmt;

use crate::action::Action;

/// Estado de confiança criptograficamente verificável do workspace aberto (`ADR-005`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TrustState {
    /// Diretório desconhecido ou revogado: `.koda/`, binários locais e plugins `privileged` bloqueados.
    #[default]
    Restricted,
    /// Aprovado explicitamente pelo usuário com digest SHA-256 de `.koda/` verificado.
    Trusted,
    /// `.koda/` foi alterado em disco em relação ao digest pinado: execuções bloqueadas até reaprovação.
    StaleConfig,
}

impl TrustState {
    /// Indica se o workspace autoriza execução de configurações locais (`.koda/`) e comandos privilegiados.
    #[inline]
    #[must_use]
    pub const fn is_trusted(self) -> bool {
        matches!(self, Self::Trusted)
    }

    /// Etiqueta visual exibida na barra de status (`None` quando confiável).
    #[inline]
    #[must_use]
    pub const fn status_badge(self) -> Option<&'static str> {
        match self {
            Self::Restricted => Some("[⚠ Restricted]"),
            Self::StaleConfig => Some("[⚠ Stale Config]"),
            Self::Trusted => None,
        }
    }

    /// Rótulo curto sem colchetes nem emoji para backends que desenham o ícone
    /// de aviso separadamente (`Restricted` / `Stale Config`).
    #[must_use]
    pub const fn status_label(self) -> Option<&'static str> {
        match self {
            Self::Restricted => Some("Restricted"),
            Self::StaleConfig => Some("Stale Config"),
            Self::Trusted => None,
        }
    }
}

/// Origem de invocação de um comando no [`crate::EditorCore`].
///
/// Apenas [`CommandOrigin::UserDirect`] tem permissão para alterar [`TrustState`] ou
/// disparar instalação/remoção de extensões.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandOrigin {
    /// Ação interativa direta do usuário (teclado ou Command Palette).
    UserDirect,
    /// Link clicável em documentação (`Hover`, Markdown ou documento).
    ClickableLink,
    /// Resposta ou `CodeAction`/`Command` proveniente de servidor LSP.
    LspResponse,
    /// Invocação disparada por um plugin/extensão.
    Plugin,
}

/// Motivo estruturado para bloqueio de um comando no núcleo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommandBlockReason {
    /// Links clicáveis, respostas LSP e plugins jamais podem invocar comandos privilegiados.
    PrivilegedCommandFromUntrustedOrigin,
    /// Comando exige workspace confiável (`:workspace-trust`).
    WorkspaceNotTrusted,
}

impl fmt::Display for CommandBlockReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrivilegedCommandFromUntrustedOrigin => {
                f.write_str("Blocked privileged command from untrusted source")
            }
            Self::WorkspaceNotTrusted => {
                f.write_str("Command requires a trusted workspace (:workspace-trust)")
            }
        }
    }
}

/// Verifica se `command_id` corresponde a um comando privilegiado (alteração de
/// [`TrustState`] ou instalação/remoção de extensões).
#[must_use]
pub fn is_privileged_command_id(command_id: &str) -> bool {
    let norm = command_id.trim().to_ascii_lowercase();
    matches!(
        norm.as_str(),
        "workspace.trust"
            | "workspace.untrust"
            | ":workspace-trust"
            | ":workspace-untrust"
            | "extensions.install"
            | "extensions.uninstall"
            | "plugin.install"
            | "plugin.uninstall"
    ) || norm.starts_with("workspace.trust.")
        || norm.starts_with("workspace.untrust.")
        || norm.starts_with("extensions.install.")
        || norm.starts_with("plugin.install.")
        || norm.starts_with("git.")
        || norm.starts_with("run.")
        || norm.starts_with("extensions.manage.")
}

/// Verifica se uma [`Action`] altera [`TrustState`] ou invoca comando privilegiado.
#[must_use]
pub fn is_privileged_action(action: &Action) -> bool {
    match action {
        Action::TrustWorkspace
        | Action::UntrustWorkspace
        | Action::Scm(_)
        | Action::Execute(_)
        | Action::Diff(_)
        | Action::Extensions(
            crate::extensions_panel::ExtensionsCommand::Install
            | crate::extensions_panel::ExtensionsCommand::Toggle
            | crate::extensions_panel::ExtensionsCommand::Remove,
        ) => true,
        Action::Dynamic(name) => is_privileged_command_id(name),
        _ => false,
    }
}

/// Avalia autorização de um comando dado sua origem e o estado atual de *Workspace Trust*.
pub fn authorize_command(
    command_id: &str,
    origin: CommandOrigin,
    requires_trusted_workspace: bool,
    trust_state: TrustState,
) -> Result<(), CommandBlockReason> {
    if is_privileged_command_id(command_id) && origin != CommandOrigin::UserDirect {
        return Err(CommandBlockReason::PrivilegedCommandFromUntrustedOrigin);
    }
    if requires_trusted_workspace && !trust_state.is_trusted() {
        return Err(CommandBlockReason::WorkspaceNotTrusted);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_state_defaults_fail_closed_and_formats_status_badges() {
        assert_eq!(TrustState::default(), TrustState::Restricted);
        assert_eq!(
            TrustState::Restricted.status_badge(),
            Some("[⚠ Restricted]")
        );
        assert_eq!(
            TrustState::StaleConfig.status_badge(),
            Some("[⚠ Stale Config]")
        );
        assert_eq!(TrustState::Trusted.status_badge(), None);
    }

    #[test]
    fn privileged_commands_are_blocked_from_links_lsp_and_plugins() {
        for cmd in [
            "workspace.trust",
            ":workspace-trust",
            "workspace.untrust",
            ":workspace-untrust",
            "extensions.install",
            "plugin.install",
        ] {
            assert!(is_privileged_command_id(cmd), "should be privileged: {cmd}");
            assert!(
                authorize_command(
                    cmd,
                    CommandOrigin::UserDirect,
                    false,
                    TrustState::Restricted
                )
                .is_ok()
            );
            for untrusted in [
                CommandOrigin::ClickableLink,
                CommandOrigin::LspResponse,
                CommandOrigin::Plugin,
            ] {
                assert_eq!(
                    authorize_command(cmd, untrusted, false, TrustState::Trusted),
                    Err(CommandBlockReason::PrivilegedCommandFromUntrustedOrigin)
                );
            }
        }
    }
}
