//! Ativação e realce dos controles do chrome (barra superior, tela inicial, botão
//! `Open Folder` da barra lateral, cabeçalho do Explorador).

use std::path::PathBuf;

use koda_text::TextMeasurer;

use crate::chrome_ids::ChromeButtonId;
use crate::effect::CoreEffect;
use crate::hit_test::HitTarget;

use super::EditorCore;
use super::actions::command_id_to_action;

impl EditorCore {
    /// Executa o controle `id` (mesmo comando de menus, paleta e atalhos).
    pub(crate) fn activate_chrome_button(
        &mut self,
        id: ChromeButtonId,
        measurer: &dyn TextMeasurer,
        effects: &mut Vec<CoreEffect>,
    ) {
        match id {
            ChromeButtonId::Menu(menu) => {
                if self.is_bar_menu_open(menu) {
                    self.close_menu();
                } else {
                    self.open_menu_at(menu, (0.0, 0.0), false, false);
                }
            }
            ChromeButtonId::OpenSettingsMenu => {
                self.open_or_focus_settings_tab();
            }
            ChromeButtonId::WelcomeRecent(n) => {
                if let Some(path) = self.welcome_recent_path(usize::from(n)) {
                    self.handle_open_workspace_folder(path, effects);
                }
            }
            other => {
                if self.overlays.menu().is_some() {
                    self.close_menu();
                }
                if let Some(action) = other.command_id().and_then(command_id_to_action) {
                    self.execute_action(action, measurer, effects);
                }
            }
        }
    }

    /// Atualiza realces do chrome e do menu aberto conforme o alvo sob o ponteiro.
    pub(crate) fn update_chrome_hover(&mut self, hit: Option<HitTarget>) {
        let chrome = match hit {
            Some(HitTarget::Chrome(id)) => Some(id),
            _ => None,
        };
        self.input.set_hovered_chrome(chrome);
        match hit {
            Some(HitTarget::MenuItem(idx)) => {
                self.hover_menu_item(idx);
            }
            // Com um menu da barra aberto, passar sobre outro título troca de menu.
            Some(HitTarget::Chrome(ChromeButtonId::Menu(menu)))
                if self.overlays.menu().is_some_and(|m| {
                    !m.is_context && m.menu != menu && m.menu.bar_index().is_some()
                }) =>
            {
                self.open_menu_at(menu, (0.0, 0.0), false, false);
            }
            _ => {
                self.clear_menu_hover();
            }
        }
    }

    /// Workspaces recentes exibidos na tela inicial (exclui o workspace atual).
    pub(crate) fn welcome_recent_paths(&self) -> impl Iterator<Item = &str> {
        let current = self.session.workspace_root();
        self.session
            .session_state()
            .recent_picker_items
            .iter()
            .map(|it| it.id.as_str())
            .filter(move |p| {
                current
                    .is_none_or(|cur| !crate::workspace::paths_match(cur, std::path::Path::new(p)))
            })
    }

    fn welcome_recent_path(&self, n: usize) -> Option<PathBuf> {
        self.welcome_recent_paths().nth(n).map(PathBuf::from)
    }
}
