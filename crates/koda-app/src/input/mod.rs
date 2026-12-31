//! Tradução de entrada de teclado, IME, *dead keys* (ABNT2 / US-Intl),
//! modificadores e rolagem suave ([`SmoothScroller`]).
//!
//! Regras fundamentais (Invariante 5 da Fase 2):
//! - Texto digitado provém exclusivamente de `KeyEvent::text` e `WindowEvent::Ime`,
//!   preservando integralmente composições de *dead keys* (`´ + Espaço -> "´"`,
//!   `' + s -> "'s"`, `~ + a -> "ã"`, `ç`) e combinações `AltGr` (que no Windows
//!   reportam `CTRL | ALT` simultaneamente).
//! - Atalhos de comando são traduzidos via `logical_key` + `physical_key` +
//!   `Modifiers` para resolução no [`koda_core::KeyTrie`].
//! - Rolagem suave aplica `MouseScrollDelta::PixelDelta` diretamente em subpixel
//!   e interpola `MouseScrollDelta::LineDelta` exponencialmente com *snap*
//!   (`< 0.25 px`), devolvendo o loop a `ControlFlow::Wait`.

use std::time::{Duration, Instant};

use compact_str::CompactString;
use koda_core::{
    Action, CoreKey, ImeEvent, InputEvent, KeyStroke, Modifiers, NamedKey, PhysicalCode,
};
use winit::event::{ElementState, Ime, KeyEvent, MouseScrollDelta};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey as WinitNamedKey, PhysicalKey};

/// Quantidade de linhas roladas por degrau (*notch*) da roda do mouse.
const LINES_PER_WHEEL_NOTCH: f32 = 3.0;

/// Quantidade de células horizontais roladas por degrau lateral da roda.
const COLS_PER_WHEEL_NOTCH: f32 = 4.0;

/// Taxa de decaimento exponencial (1/s) da animação de rolagem suave em `LineDelta`.
const SMOOTH_SCROLL_DECAY_RATE: f32 = 18.0;

/// Limiar de *snap* em pixels abaixo do qual a animação encerra imediatamente
/// e devolve o loop de eventos a `ControlFlow::Wait`.
pub const SMOOTH_SCROLL_SNAP_EPSILON_PX: f32 = 0.25;

/// Limite inferior de passo temporal `dt` para estabilidade numérica.
const MIN_STEP_DT_SECS: f32 = 0.001;

/// Limite superior de passo temporal `dt` para evitar saltos bruscos após pausas.
const MAX_STEP_DT_SECS: f32 = 0.050;

/// Progresso mínimo absoluto abaixo do qual um eixo é considerado bloqueado no limite.
const MIN_APPLIED_PROGRESS_EPSILON_PX: f64 = 1e-6;

/// Resíduo numérico descartado após convergência / passo de *snap* bem-sucedido.
const SNAP_RESIDUAL_EPSILON_PX: f64 = 1e-3;

/// Converte [`ModifiersState`] do `winit` para [`koda_core::Modifiers`].
#[inline]
pub fn translate_modifiers(state: ModifiersState) -> Modifiers {
    let mut mods = Modifiers::empty();
    if state.shift_key() {
        mods |= Modifiers::SHIFT;
    }
    if state.control_key() {
        mods |= Modifiers::CTRL;
    }
    if state.alt_key() {
        mods |= Modifiers::ALT;
    }
    if state.super_key() {
        mods |= Modifiers::SUPER;
    }
    mods
}

/// Traduz um [`winit::event::KeyEvent`] para [`koda_core::InputEvent`].
#[inline]
pub fn translate_keyboard_event(event: &KeyEvent, mods: Modifiers) -> Option<InputEvent> {
    translate_key_parts(
        event.state,
        &event.logical_key,
        event.physical_key,
        event.text.as_deref(),
        mods,
    )
}

/// Tradução pura sobre os componentes de um evento de teclado (100% testável sem janela).
pub fn translate_key_parts(
    state: ElementState,
    logical_key: &Key,
    physical_key: PhysicalKey,
    raw_text: Option<&str>,
    mods: Modifiers,
) -> Option<InputEvent> {
    if state != ElementState::Pressed {
        return None;
    }

    // Suprime `text` apenas para atalhos puros com Ctrl (sem Alt) ou Super.
    // IMPORTANTE: no Windows, `AltGr` ativa `CTRL | ALT` simultaneamente, portanto
    // `CTRL | ALT` NÃO pode suprimir `text` para preservar `/`, `?`, `°`, `º`, etc.
    let is_pure_command_mod = (mods.contains(Modifiers::CTRL) && !mods.contains(Modifiers::ALT))
        || mods.contains(Modifiers::SUPER);

    let insertable_text = if is_pure_command_mod {
        None
    } else {
        raw_text
            .filter(|t| !t.is_empty() && !t.chars().all(char::is_control))
            .map(CompactString::new)
    };

    // Primeira tecla de uma dead key (ex.: `´` ou `~` antes da vogal) chega com
    // `Key::Dead(_)` e `text == None`: deve ser ignorada silenciosamente até o SO
    // entregar o caractere composto no próximo evento.
    if matches!(logical_key, Key::Dead(_)) {
        return insertable_text.map(|t| InputEvent::Action(Action::InsertText(t)));
    }

    let physical = map_physical_key(physical_key);
    if let Some(core_key) = map_logical_key(logical_key) {
        let mut stroke = KeyStroke {
            key: core_key,
            physical,
            mods,
        };
        if let Some(phys) = physical {
            stroke = stroke.with_physical(phys);
        }
        return Some(InputEvent::Key {
            stroke,
            text: insertable_text,
        });
    }

    // Fallback seguro: se o SO entregou texto válido (ex.: composição multi-char
    // `' + s -> "'s"` em Key::Unidentified), jamais descartamos o texto digitado.
    insertable_text.map(|t| InputEvent::Action(Action::InsertText(t)))
}

/// Traduz [`winit::event::Ime`] para [`koda_core::ImeEvent`].
pub fn translate_ime_event(event: Ime) -> ImeEvent {
    match event {
        Ime::Enabled => ImeEvent::Enabled,
        Ime::Preedit(text, cursor) => ImeEvent::Preedit {
            text: CompactString::new(&text),
            cursor,
        },
        Ime::Commit(text) => ImeEvent::Commit(CompactString::new(&text)),
        Ime::Disabled => ImeEvent::Disabled,
    }
}

/// Controlador de rolagem suave com suporte a `PixelDelta` direto e interpolação
/// exponencial em `LineDelta` com *snap* abaixo de `0.25 px` e feedback real de consumo.
#[derive(Debug, Clone)]
pub struct SmoothScroller {
    pending_dx: f32,
    pending_dy: f64,
    last_step: Option<Instant>,
    frame_interval: Duration,
}

impl Default for SmoothScroller {
    fn default() -> Self {
        Self::new(Duration::from_nanos(16_666_667))
    }
}

impl SmoothScroller {
    /// Cria um [`SmoothScroller`] calibrado para o intervalo de frame do monitor.
    pub const fn new(frame_interval: Duration) -> Self {
        Self {
            pending_dx: 0.0,
            pending_dy: 0.0,
            last_step: None,
            frame_interval,
        }
    }

    /// Atualiza o intervalo alvo entre quadros (ex.: 60 Hz, 120 Hz, 144 Hz).
    #[inline]
    pub fn set_frame_interval(&mut self, interval: Duration) {
        let min_iv = Duration::from_millis(4);
        let max_iv = Duration::from_millis(33);
        self.frame_interval = interval.clamp(min_iv, max_iv);
    }

    /// Indica se existe deslocamento residual em animação.
    #[inline]
    pub fn is_active(&self) -> bool {
        self.pending_dx != 0.0 || self.pending_dy != 0.0
    }

    /// Cancela qualquer animação pendente (ex.: quando a janela fica ocluída).
    #[inline]
    pub fn cancel(&mut self) {
        self.pending_dx = 0.0;
        self.pending_dy = 0.0;
        self.last_step = None;
    }

    /// Processa um [`MouseScrollDelta`] do `winit`.
    ///
    /// - `PixelDelta`: retorna `Some((dx, dy))` em `f64` vertical para aplicação direta subpixel.
    /// - `LineDelta`: acumula no alvo exponencial e retorna `None` (o avanço ocorre
    ///   em [`Self::next_step`] + [`Self::commit_applied`] durante `about_to_wait()`).
    pub fn on_wheel(
        &mut self,
        delta: MouseScrollDelta,
        line_height_px: f32,
        cell_width_px: f32,
        shift_held: bool,
        now: Instant,
    ) -> Option<(f32, f64)> {
        match delta {
            MouseScrollDelta::PixelDelta(pos) => {
                let raw_x = if pos.x.is_finite() {
                    -pos.x as f32
                } else {
                    0.0
                };
                let raw_y = if pos.y.is_finite() { -pos.y } else { 0.0 };
                let (dx, dy) = if shift_held && raw_x == 0.0 {
                    (raw_y as f32, 0.0)
                } else {
                    (raw_x, raw_y)
                };
                if dx != 0.0 {
                    self.pending_dx = 0.0;
                }
                if dy != 0.0 {
                    self.pending_dy = 0.0;
                }
                if !self.is_active() {
                    self.last_step = None;
                }
                if dx == 0.0 && dy == 0.0 {
                    None
                } else {
                    Some((dx, dy))
                }
            }
            MouseScrollDelta::LineDelta(lx, ly) => {
                let lh = if line_height_px.is_finite() && line_height_px > 0.0 {
                    line_height_px
                } else {
                    20.0
                };
                let cw = if cell_width_px.is_finite() && cell_width_px > 0.0 {
                    cell_width_px
                } else {
                    8.0
                };
                let raw_x = if lx.is_finite() { -lx } else { 0.0 };
                let raw_y = if ly.is_finite() { -ly } else { 0.0 };
                let (add_dx, add_dy) = if shift_held && raw_x == 0.0 {
                    (raw_y * COLS_PER_WHEEL_NOTCH * cw, 0.0)
                } else {
                    (
                        raw_x * COLS_PER_WHEEL_NOTCH * cw,
                        f64::from(raw_y) * f64::from(LINES_PER_WHEEL_NOTCH) * f64::from(lh),
                    )
                };
                if !self.is_active() {
                    // Inicia `last_step` um pouco antes para que o 1º quadro já dê um passo suave.
                    self.last_step = now.checked_sub(self.frame_interval).or(Some(now));
                }
                self.pending_dx += add_dx;
                self.pending_dy += add_dy;
                None
            }
        }
    }

    /// Calcula o próximo incremento `(dx, dy)` em pixels para `now` **sem descartar**
    /// o saldo pendente até a confirmação do deslocamento efetivamente aplicado via
    /// [`Self::commit_applied`].
    pub fn next_step(&mut self, now: Instant) -> Option<(f32, f64)> {
        if !self.is_active() {
            self.last_step = None;
            return None;
        }

        let prev = self.last_step.unwrap_or(now);
        let dt_secs = now
            .saturating_duration_since(prev)
            .as_secs_f32()
            .clamp(MIN_STEP_DT_SECS, MAX_STEP_DT_SECS);
        self.last_step = Some(now);

        let alpha = 1.0 - (-SMOOTH_SCROLL_DECAY_RATE * dt_secs).exp();
        let dx = propose_axis_f32(self.pending_dx, alpha);
        let dy = propose_axis_f64(self.pending_dy, f64::from(alpha));

        if dx == 0.0 && dy == 0.0 {
            self.cancel();
            None
        } else {
            Some((dx, dy))
        }
    }

    /// Confirma o deslocamento `(applied_dx, applied_dy)` efetivamente aplicado pelo
    /// viewport em resposta ao passo `requested` retornado por [`Self::next_step`].
    ///
    /// - Desconta apenas o deslocamento realmente aplicado (não descarta impulsos em
    ///   arredondamentos subpixel ou passos parciais).
    /// - Se um eixo não conseguiu avançar (atingiu limite `0` / `max_row` ou modo wrapped),
    ///   zera imediatamente o saldo pendente daquele eixo para não ficar preso.
    pub fn commit_applied(&mut self, requested: (f32, f64), applied: (f32, f64)) {
        reconcile_axis_f32(&mut self.pending_dx, requested.0, applied.0);
        reconcile_axis_f64(&mut self.pending_dy, requested.1, applied.1);
        if !self.is_active() {
            self.last_step = None;
        }
    }

    /// Executa um passo completo de interpolação delegando a aplicação a `apply`,
    /// que retorna o deslocamento `(applied_dx, applied_dy)` efetivamente aplicado.
    pub fn step_with<F>(&mut self, now: Instant, apply: F) -> Option<(f32, f64)>
    where
        F: FnOnce(f32, f64) -> (f32, f64),
    {
        let requested = self.next_step(now)?;
        let applied = apply(requested.0, requested.1);
        self.commit_applied(requested, applied);
        Some(applied)
    }

    /// Próximo instante de animação para `ControlFlow::WaitUntil`, ou `None`
    /// quando a rolagem convergiu completamente (devolvendo a `ControlFlow::Wait`).
    #[inline]
    pub fn next_deadline(&self, now: Instant) -> Option<Instant> {
        if self.is_active() {
            let base = self.last_step.unwrap_or(now);
            Some((base + self.frame_interval).max(now))
        } else {
            None
        }
    }
}

#[inline]
fn propose_axis_f32(pending: f32, alpha: f32) -> f32 {
    if pending == 0.0 {
        return 0.0;
    }
    let step = pending * alpha;
    let remaining = pending - step;
    if remaining.abs() < SMOOTH_SCROLL_SNAP_EPSILON_PX {
        pending
    } else {
        step
    }
}

#[inline]
fn propose_axis_f64(pending: f64, alpha: f64) -> f64 {
    if pending == 0.0 {
        return 0.0;
    }
    let step = pending * alpha;
    let remaining = pending - step;
    if remaining.abs() < f64::from(SMOOTH_SCROLL_SNAP_EPSILON_PX) {
        pending
    } else {
        step
    }
}

#[inline]
fn reconcile_axis_f32(pending: &mut f32, requested: f32, applied: f32) {
    let mut p = f64::from(*pending);
    reconcile_axis_f64(&mut p, f64::from(requested), f64::from(applied));
    *pending = p as f32;
}

#[inline]
fn reconcile_axis_f64(pending: &mut f64, requested: f64, applied: f64) {
    if requested == 0.0 || *pending == 0.0 {
        return;
    }
    if !applied.is_finite()
        || applied.abs() <= MIN_APPLIED_PROGRESS_EPSILON_PX
        || (applied * requested) < 0.0
    {
        // Atingiu limite (topo/fundo/wrap) — interrompe imediatamente para voltar a Wait.
        *pending = 0.0;
        return;
    }
    let was_final_snap = (*pending - requested).abs() <= SNAP_RESIDUAL_EPSILON_PX;
    if was_final_snap && (requested - applied).abs() <= SNAP_RESIDUAL_EPSILON_PX {
        *pending = 0.0;
        return;
    }
    let next = *pending - applied;
    if next * *pending <= 0.0 || next.abs() <= SNAP_RESIDUAL_EPSILON_PX {
        *pending = 0.0;
    } else {
        *pending = next;
    }
}

fn map_logical_key(key: &Key) -> Option<CoreKey> {
    match key {
        Key::Character(s) => s.chars().next().map(CoreKey::Character),
        Key::Named(named) => map_named_key(*named).map(CoreKey::Named),
        Key::Dead(_) | Key::Unidentified(_) => None,
    }
}

fn map_named_key(named: WinitNamedKey) -> Option<NamedKey> {
    Some(match named {
        WinitNamedKey::Enter => NamedKey::Enter,
        WinitNamedKey::Tab => NamedKey::Tab,
        WinitNamedKey::Backspace => NamedKey::Backspace,
        WinitNamedKey::Delete => NamedKey::Delete,
        WinitNamedKey::Escape => NamedKey::Escape,
        WinitNamedKey::Space => NamedKey::Space,
        WinitNamedKey::ArrowLeft => NamedKey::ArrowLeft,
        WinitNamedKey::ArrowRight => NamedKey::ArrowRight,
        WinitNamedKey::ArrowUp => NamedKey::ArrowUp,
        WinitNamedKey::ArrowDown => NamedKey::ArrowDown,
        WinitNamedKey::Home => NamedKey::Home,
        WinitNamedKey::End => NamedKey::End,
        WinitNamedKey::PageUp => NamedKey::PageUp,
        WinitNamedKey::PageDown => NamedKey::PageDown,
        WinitNamedKey::Insert => NamedKey::Insert,
        WinitNamedKey::F1 => NamedKey::F(1),
        WinitNamedKey::F2 => NamedKey::F(2),
        WinitNamedKey::F3 => NamedKey::F(3),
        WinitNamedKey::F4 => NamedKey::F(4),
        WinitNamedKey::F5 => NamedKey::F(5),
        WinitNamedKey::F6 => NamedKey::F(6),
        WinitNamedKey::F7 => NamedKey::F(7),
        WinitNamedKey::F8 => NamedKey::F(8),
        WinitNamedKey::F9 => NamedKey::F(9),
        WinitNamedKey::F10 => NamedKey::F(10),
        WinitNamedKey::F11 => NamedKey::F(11),
        WinitNamedKey::F12 => NamedKey::F(12),
        WinitNamedKey::F13 => NamedKey::F(13),
        WinitNamedKey::F14 => NamedKey::F(14),
        WinitNamedKey::F15 => NamedKey::F(15),
        WinitNamedKey::F16 => NamedKey::F(16),
        WinitNamedKey::F17 => NamedKey::F(17),
        WinitNamedKey::F18 => NamedKey::F(18),
        WinitNamedKey::F19 => NamedKey::F(19),
        WinitNamedKey::F20 => NamedKey::F(20),
        WinitNamedKey::F21 => NamedKey::F(21),
        WinitNamedKey::F22 => NamedKey::F(22),
        WinitNamedKey::F23 => NamedKey::F(23),
        WinitNamedKey::F24 => NamedKey::F(24),
        _ => return None,
    })
}

fn map_physical_key(key: PhysicalKey) -> Option<PhysicalCode> {
    let PhysicalKey::Code(code) = key else {
        return None;
    };
    Some(match code {
        KeyCode::KeyA => PhysicalCode::KeyA,
        KeyCode::KeyB => PhysicalCode::KeyB,
        KeyCode::KeyC => PhysicalCode::KeyC,
        KeyCode::KeyD => PhysicalCode::KeyD,
        KeyCode::KeyE => PhysicalCode::KeyE,
        KeyCode::KeyF => PhysicalCode::KeyF,
        KeyCode::KeyG => PhysicalCode::KeyG,
        KeyCode::KeyH => PhysicalCode::KeyH,
        KeyCode::KeyI => PhysicalCode::KeyI,
        KeyCode::KeyJ => PhysicalCode::KeyJ,
        KeyCode::KeyK => PhysicalCode::KeyK,
        KeyCode::KeyL => PhysicalCode::KeyL,
        KeyCode::KeyM => PhysicalCode::KeyM,
        KeyCode::KeyN => PhysicalCode::KeyN,
        KeyCode::KeyO => PhysicalCode::KeyO,
        KeyCode::KeyP => PhysicalCode::KeyP,
        KeyCode::KeyQ => PhysicalCode::KeyQ,
        KeyCode::KeyR => PhysicalCode::KeyR,
        KeyCode::KeyS => PhysicalCode::KeyS,
        KeyCode::KeyT => PhysicalCode::KeyT,
        KeyCode::KeyU => PhysicalCode::KeyU,
        KeyCode::KeyV => PhysicalCode::KeyV,
        KeyCode::KeyW => PhysicalCode::KeyW,
        KeyCode::KeyX => PhysicalCode::KeyX,
        KeyCode::KeyY => PhysicalCode::KeyY,
        KeyCode::KeyZ => PhysicalCode::KeyZ,
        KeyCode::Digit0 => PhysicalCode::Digit0,
        KeyCode::Digit1 => PhysicalCode::Digit1,
        KeyCode::Digit2 => PhysicalCode::Digit2,
        KeyCode::Digit3 => PhysicalCode::Digit3,
        KeyCode::Digit4 => PhysicalCode::Digit4,
        KeyCode::Digit5 => PhysicalCode::Digit5,
        KeyCode::Digit6 => PhysicalCode::Digit6,
        KeyCode::Digit7 => PhysicalCode::Digit7,
        KeyCode::Digit8 => PhysicalCode::Digit8,
        KeyCode::Digit9 => PhysicalCode::Digit9,
        KeyCode::Minus => PhysicalCode::Minus,
        KeyCode::Equal => PhysicalCode::Equal,
        KeyCode::BracketLeft => PhysicalCode::BracketLeft,
        KeyCode::BracketRight => PhysicalCode::BracketRight,
        KeyCode::Backslash => PhysicalCode::Backslash,
        KeyCode::Semicolon => PhysicalCode::Semicolon,
        KeyCode::Quote => PhysicalCode::Quote,
        KeyCode::Backquote => PhysicalCode::Backquote,
        KeyCode::Comma => PhysicalCode::Comma,
        KeyCode::Period => PhysicalCode::Period,
        KeyCode::Slash => PhysicalCode::Slash,
        KeyCode::Space => PhysicalCode::Space,
        KeyCode::Enter | KeyCode::NumpadEnter => PhysicalCode::Enter,
        KeyCode::Tab => PhysicalCode::Tab,
        KeyCode::Backspace => PhysicalCode::Backspace,
        KeyCode::Delete => PhysicalCode::Delete,
        KeyCode::Escape => PhysicalCode::Escape,
        KeyCode::ArrowLeft => PhysicalCode::ArrowLeft,
        KeyCode::ArrowRight => PhysicalCode::ArrowRight,
        KeyCode::ArrowUp => PhysicalCode::ArrowUp,
        KeyCode::ArrowDown => PhysicalCode::ArrowDown,
        KeyCode::Home => PhysicalCode::Home,
        KeyCode::End => PhysicalCode::End,
        KeyCode::PageUp => PhysicalCode::PageUp,
        KeyCode::PageDown => PhysicalCode::PageDown,
        KeyCode::Insert => PhysicalCode::Insert,
        KeyCode::F1 => PhysicalCode::F(1),
        KeyCode::F2 => PhysicalCode::F(2),
        KeyCode::F3 => PhysicalCode::F(3),
        KeyCode::F4 => PhysicalCode::F(4),
        KeyCode::F5 => PhysicalCode::F(5),
        KeyCode::F6 => PhysicalCode::F(6),
        KeyCode::F7 => PhysicalCode::F(7),
        KeyCode::F8 => PhysicalCode::F(8),
        KeyCode::F9 => PhysicalCode::F(9),
        KeyCode::F10 => PhysicalCode::F(10),
        KeyCode::F11 => PhysicalCode::F(11),
        KeyCode::F12 => PhysicalCode::F(12),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::{EditorCore, KeyContext, KeyResolution, KeyResolver};
    use koda_text::MonospaceMeasurer;
    use winit::dpi::PhysicalPosition;

    #[test]
    fn editing_shortcuts_reach_their_commands() {
        use koda_core::edit_ops::EditCommand as E;
        use winit::keyboard::NamedKey as W;
        let mut resolver = KeyResolver::with_defaults();
        let ctx = KeyContext::default();
        let cases = [
            (
                Key::Character("/".into()),
                KeyCode::Slash,
                Modifiers::CTRL,
                E::ToggleComment,
            ),
            (
                Key::Character("d".into()),
                KeyCode::KeyD,
                Modifiers::CTRL,
                E::SelectNextOccurrence,
            ),
            (
                Key::Named(W::ArrowUp),
                KeyCode::ArrowUp,
                Modifiers::ALT,
                E::MoveLinesUp,
            ),
            (
                Key::Named(W::ArrowDown),
                KeyCode::ArrowDown,
                Modifiers::SHIFT | Modifiers::ALT,
                E::CopyLinesDown,
            ),
            (
                Key::Named(W::Tab),
                KeyCode::Tab,
                Modifiers::SHIFT,
                E::Outdent,
            ),
        ];
        for (key, code, mods, cmd) in cases {
            let ev = translate_key_parts(
                ElementState::Pressed,
                &key,
                PhysicalKey::Code(code),
                None,
                mods,
            );
            let Some(InputEvent::Key { stroke, text }) = ev else {
                panic!("expected a key for {cmd:?}");
            };
            assert_eq!(
                resolver.resolve(stroke, text.as_deref(), ctx),
                KeyResolution::Action(Action::Edit(cmd)),
                "{cmd:?}"
            );
        }
    }

    #[test]
    fn preserves_abnt2_us_intl_dead_keys_and_altgr_while_resolving_shortcuts() {
        let mut resolver = KeyResolver::with_defaults();
        let ctx = KeyContext::default();

        // 1. Primeira tecla de dead key (`´`) sem texto -> ignorada.
        let dead_first = translate_key_parts(
            ElementState::Pressed,
            &Key::Dead(Some('´')),
            PhysicalKey::Code(KeyCode::BracketLeft),
            None,
            Modifiers::empty(),
        );
        assert!(dead_first.is_none());

        // 2. `´ + Espaço` -> texto `"´"` preservado (Space não tem binding no KeyTrie).
        let acute_space = translate_key_parts(
            ElementState::Pressed,
            &Key::Named(WinitNamedKey::Space),
            PhysicalKey::Code(KeyCode::Space),
            Some("´"),
            Modifiers::empty(),
        )
        .expect("acute space event");
        let InputEvent::Key { stroke, text } = acute_space else {
            panic!("expected InputEvent::Key");
        };
        assert_eq!(
            resolver.resolve(stroke, text.as_deref(), ctx),
            KeyResolution::Action(Action::InsertText(CompactString::const_new("´")))
        );

        // 3. `' + s` (composição falha de 2 chars em US-Intl -> `"'s"`).
        let failed_dead = translate_key_parts(
            ElementState::Pressed,
            &Key::Character("s".into()),
            PhysicalKey::Code(KeyCode::KeyS),
            Some("'s"),
            Modifiers::empty(),
        )
        .expect("failed dead key");
        let InputEvent::Key { stroke, text } = failed_dead else {
            panic!("expected InputEvent::Key");
        };
        assert_eq!(
            resolver.resolve(stroke, text.as_deref(), ctx),
            KeyResolution::Action(Action::InsertText(CompactString::const_new("'s")))
        );

        // 4. `~ + a` -> `"ã"`, `ç` -> `"ç"`.
        for ch in ["á", "ã", "ç"] {
            let ev = translate_key_parts(
                ElementState::Pressed,
                &Key::Character(ch.into()),
                PhysicalKey::Code(KeyCode::KeyA),
                Some(ch),
                Modifiers::empty(),
            )
            .expect("accented char");
            let InputEvent::Key { stroke, text } = ev else {
                panic!("expected InputEvent::Key");
            };
            assert_eq!(
                resolver.resolve(stroke, text.as_deref(), ctx),
                KeyResolution::Action(Action::InsertText(CompactString::new(ch)))
            );
        }

        // 5. AltGr no Windows reporta `CTRL | ALT` + texto `"/"` -> DEVE inserir `"/"`!
        let altgr_slash = translate_key_parts(
            ElementState::Pressed,
            &Key::Character("/".into()),
            PhysicalKey::Code(KeyCode::KeyQ),
            Some("/"),
            Modifiers::CTRL | Modifiers::ALT,
        )
        .expect("altgr slash");
        let InputEvent::Key { stroke, text } = altgr_slash else {
            panic!("expected InputEvent::Key");
        };
        assert_eq!(
            resolver.resolve(stroke, text.as_deref(), ctx),
            KeyResolution::Action(Action::InsertText(CompactString::const_new("/")))
        );

        // 6. Ctrl+S puro -> Action::Save (texto de controle `\x13` suprimido).
        let ctrl_s = translate_key_parts(
            ElementState::Pressed,
            &Key::Character("s".into()),
            PhysicalKey::Code(KeyCode::KeyS),
            Some("\x13"),
            Modifiers::CTRL,
        )
        .expect("ctrl+s");
        let InputEvent::Key { stroke, text } = ctrl_s else {
            panic!("expected InputEvent::Key");
        };
        assert!(text.is_none());
        assert_eq!(
            resolver.resolve(stroke, text.as_deref(), ctx),
            KeyResolution::Action(Action::Save)
        );
    }

    #[test]
    fn ime_translation_integrates_with_editor_core() {
        let measurer = MonospaceMeasurer::new(10.0, 4);
        let mut core = EditorCore::new();

        let _ = core.dispatch(
            InputEvent::Ime(translate_ime_event(Ime::Enabled)),
            &measurer,
        );
        let preedit_effects = core.dispatch(
            InputEvent::Ime(translate_ime_event(Ime::Preedit(
                "ção".to_owned(),
                Some((0, 4)),
            ))),
            &measurer,
        );
        assert!(!preedit_effects.is_empty());

        let _ = core.dispatch(
            InputEvent::Ime(translate_ime_event(Ime::Commit("ação".to_owned()))),
            &measurer,
        );
        let doc_id = core.workspace().active_document_id().expect("doc");
        assert_eq!(
            core.workspace()
                .document(doc_id)
                .expect("doc")
                .buffer()
                .to_string(),
            "ação"
        );
    }

    #[test]
    fn smooth_scroller_applies_pixel_delta_directly_and_snaps_line_delta_below_quarter_pixel() {
        let t0 = Instant::now();
        let frame = Duration::from_millis(16);
        let mut scroller = SmoothScroller::new(frame);

        // PixelDelta aplica imediatamente sem ativar animação.
        let direct = scroller.on_wheel(
            MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -12.5)),
            20.0,
            8.0,
            false,
            t0,
        );
        assert_eq!(direct, Some((0.0, 12.5)));
        assert!(!scroller.is_active());
        assert!(scroller.next_deadline(t0).is_none());

        // LineDelta (-1.0 = desce 3 linhas = +60 px) converge exponencialmente e faz snap < 0.25 px.
        let queued =
            scroller.on_wheel(MouseScrollDelta::LineDelta(0.0, -1.0), 20.0, 8.0, false, t0);
        assert!(queued.is_none());
        assert!(scroller.is_active());

        let mut total_dy = 0.0f64;
        let mut now = t0;
        let mut steps = 0usize;
        while scroller.is_active() && steps < 120 {
            if let Some((dx, dy)) = scroller.step_with(now, |dx, dy| (dx, dy)) {
                assert_eq!(dx, 0.0);
                assert!(dy > 0.0);
                total_dy += dy;
            }
            now += frame;
            steps += 1;
        }

        assert!(
            !scroller.is_active(),
            "smooth scroll must snap and return to idle"
        );
        assert!(scroller.next_deadline(now).is_none());
        assert!(
            (total_dy - 60.0).abs() < 1e-3,
            "total scrolled pixels must equal target (got {total_dy})"
        );
    }

    #[test]
    fn smooth_scroller_feedback_advances_at_30m_lines_stops_at_limits_and_preserves_subpixels() {
        use koda_core::VerticalScroll;

        // 1. Integração real com `VerticalScroll` na linha 30_000_000 em 60/120/144 Hz e 1x/2x HiDPI.
        let t0 = Instant::now();
        for lh in [20.0_f32, 40.0_f32] {
            for frame_ns in [16_666_667_u64, 8_333_333_u64, 6_944_444_u64] {
                let frame = Duration::from_nanos(frame_ns);
                let mut scroller = SmoothScroller::new(frame);
                let mut scroll = VerticalScroll::at_row(30_000_000);
                scroller.on_wheel(MouseScrollDelta::LineDelta(0.0, -1.0), lh, 8.0, false, t0);

                let mut now = t0;
                let mut steps = 0usize;
                while scroller.is_active() && steps < 300 {
                    let _ = scroller.step_with(now, |dx, dy| {
                        let applied_dy = scroll.scroll_by_pixels(dy, lh, 40_000_000, true);
                        (dx, applied_dy)
                    });
                    now += frame;
                    steps += 1;
                }
                assert!(
                    !scroller.is_active(),
                    "scroller must converge (lh={lh}, frame_ns={frame_ns})"
                );
                let moved_px = ((scroll.anchor_row - 30_000_000) as f64) * f64::from(lh)
                    + f64::from(scroll.subpixel_offset_px);
                let target_px = 3.0 * f64::from(lh);
                assert!(
                    (moved_px - target_px).abs() < 1e-2,
                    "expected {target_px} px at row 30M (lh={lh}, frame_ns={frame_ns}), moved {moved_px}"
                );
            }
        }

        // 2. Ao atingir limite (`max_row`), cancela imediatamente em vez de ficar preso animando.
        let frame = Duration::from_millis(16);
        let mut clamped_scroller = SmoothScroller::new(frame);
        let mut at_end = VerticalScroll::at_row(99);
        clamped_scroller.on_wheel(MouseScrollDelta::LineDelta(0.0, -1.0), 20.0, 8.0, false, t0);
        let applied = clamped_scroller.step_with(t0, |dx, dy| {
            let applied_dy = at_end.scroll_by_pixels(dy, 20.0, 100, true);
            (dx, applied_dy)
        });
        assert_eq!(applied, Some((0.0, 0.0)));
        assert!(
            !clamped_scroller.is_active(),
            "scroller must stop immediately on boundary clamp"
        );
        assert!(clamped_scroller.next_deadline(t0).is_none());

        // 3. Feedback de consumo parcial (ex.: truncamento inteiro) não descarta impulsos.
        let mut quant_scroller = SmoothScroller::new(frame);
        quant_scroller.on_wheel(MouseScrollDelta::LineDelta(0.0, -1.0), 20.0, 8.0, false, t0);
        let mut total_quant = 0.0f64;
        let mut now = t0;
        let mut steps = 0usize;
        while quant_scroller.is_active() && steps < 200 {
            if let Some((_, dy)) = quant_scroller.step_with(now, |dx, dy| {
                // Simula consumidor que só aplica pixels inteiros (pelo menos 1 px quando >= 0.25).
                let applied_dy = if dy >= 1.0 { dy.floor() } else { dy };
                (dx, applied_dy)
            }) {
                total_quant += dy;
            }
            now += frame;
            steps += 1;
        }
        assert!(!quant_scroller.is_active());
        assert!(
            (total_quant - 60.0).abs() < 1e-2,
            "partial consumption must preserve impulses (got {total_quant})"
        );
    }
}
