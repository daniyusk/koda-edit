//! Sinalizadores de invalidação (`DirtyFlags`), máquina de piscar do cursor
//! (`CursorBlinkState`) e guarda atômica de despertar (`WakeHandle`).
//!
//! Projetado para manter **0% de uso de CPU em repouso**:
//! - [`DirtyFlags`] acumula invalidações ao longo de um lote de eventos para
//!   emitir no máximo um `window.request_redraw()` em `about_to_wait()`.
//! - [`CursorBlinkState`] só solicita `ControlFlow::WaitUntil` quando a janela
//!   está focada, visível (`!occluded`), sem composição IME ativa e dentro da
//!   janela de atividade; após inatividade ou perda de foco/oclusão retorna `None`
//!   (devolvendo o loop a `ControlFlow::Wait`).
//! - [`WakeHandle`] coalesciona múltiplos envios dos workers em um único evento
//!   `WakeUp` no `EventLoopProxy` via `AtomicBool` com ordenação `SeqCst`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bitflags::bitflags;
use winit::event_loop::EventLoopProxy;

/// Semiperíodo padrão de piscar do cursor (alinhado ao padrão Windows ~530 ms).
pub const CURSOR_BLINK_HALF_PERIOD: Duration = Duration::from_millis(530);

/// Tempo máximo de inatividade após o último evento de usuário antes de fixar
/// o cursor visível e cancelar o timer para retornar a `ControlFlow::Wait`.
pub const CURSOR_BLINK_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(10);

bitflags! {
    /// Máscara de invalidação acumulada entre eventos antes de um único redraw.
    #[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct DirtyFlags: u8 {
        /// Conteúdo do documento ou metadados de status alterados.
        const CONTENT   = 1 << 0;
        /// Seleções de texto alteradas.
        const SELECTION = 1 << 1;
        /// Posição ou visibilidade (piscar) do cursor alterada.
        const CURSOR    = 1 << 2;
        /// Scroll, layout de painéis BSP ou escala tipográfica alterados.
        const LAYOUT    = 1 << 3;
        /// Superfície da swapchain redimensionada ou perdida.
        const RESIZE    = 1 << 4;
    }
}

impl DirtyFlags {
    /// Indica se alguma invalidação exige recalcular a área âncora do IME no SO.
    #[inline]
    pub const fn needs_ime_update(self) -> bool {
        self.intersects(
            Self::CONTENT
                .union(Self::SELECTION)
                .union(Self::CURSOR)
                .union(Self::LAYOUT)
                .union(Self::RESIZE),
        )
    }
}

/// Evento marcador zero-sized enviado pelo [`WakeHandle`] ao `EventLoopProxy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WakeUp;

#[derive(Clone)]
enum WakeTarget {
    Proxy(EventLoopProxy<WakeUp>),
    #[cfg(test)]
    TestCounter(Arc<std::sync::atomic::AtomicUsize>),
}

impl core::fmt::Debug for WakeTarget {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Proxy(_) => f.write_str("WakeTarget::Proxy"),
            #[cfg(test)]
            Self::TestCounter(c) => f
                .debug_tuple("WakeTarget::TestCounter")
                .field(&c.load(Ordering::Relaxed))
                .finish(),
        }
    }
}

/// Guarda atômica compartilhada entre threads workers para acordar a UI apenas
/// uma vez por lote de eventos produzidos em background.
#[derive(Debug, Clone)]
pub struct WakeHandle {
    target: WakeTarget,
    wake_pending: Arc<AtomicBool>,
}

impl WakeHandle {
    /// Cria um [`WakeHandle`] associado ao `EventLoopProxy` da janela principal.
    pub fn new(proxy: EventLoopProxy<WakeUp>) -> Self {
        Self {
            target: WakeTarget::Proxy(proxy),
            wake_pending: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(counter: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        Self {
            target: WakeTarget::TestCounter(counter),
            wake_pending: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Acorda a thread principal caso nenhum despertar já esteja pendente.
    ///
    /// Deve ser chamado **após** publicar o evento no canal de saída do worker.
    pub fn wake(&self) {
        if !self.wake_pending.swap(true, Ordering::SeqCst) {
            match &self.target {
                WakeTarget::Proxy(proxy) => {
                    let _ = proxy.send_event(WakeUp);
                }
                #[cfg(test)]
                WakeTarget::TestCounter(counter) => {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
            }
        }
    }

    /// Limpa o sinalizador pendente **antes** de drenar a fila de eventos na UI.
    ///
    /// A ordenação `SeqCst` garante que qualquer worker que publique após este
    /// ponto observará `false` e emitirá um novo despertar, eliminando *lost wakeups*.
    #[inline]
    pub fn acknowledge(&self) {
        self.wake_pending.store(false, Ordering::SeqCst);
    }

    /// Retorna se existe um despertar pendente (útil para diagnósticos e testes).
    #[cfg(test)]
    #[inline]
    pub(crate) fn is_pending(&self) -> bool {
        self.wake_pending.load(Ordering::SeqCst)
    }
}

/// Máquina de estados do piscar do cursor orientada a `ControlFlow::WaitUntil` / `Wait`.
#[derive(Debug, Clone)]
pub struct CursorBlinkState {
    focused: bool,
    occluded: bool,
    ime_composing: bool,
    visible: bool,
    last_activity: Instant,
    next_toggle: Option<Instant>,
    half_period: Duration,
    inactivity_timeout: Duration,
}

impl CursorBlinkState {
    /// Cria uma máquina de piscar com os intervalos padrão do editor.
    pub fn new(now: Instant) -> Self {
        Self::with_timings(now, CURSOR_BLINK_HALF_PERIOD, CURSOR_BLINK_INACTIVITY_TIMEOUT)
    }

    /// Cria uma máquina de piscar com semiperíodo e timeout configuráveis.
    pub fn with_timings(now: Instant, half_period: Duration, inactivity_timeout: Duration) -> Self {
        Self {
            focused: true,
            occluded: false,
            ime_composing: false,
            visible: true,
            last_activity: now,
            next_toggle: Some(now + half_period),
            half_period,
            inactivity_timeout,
        }
    }

    /// Indica se o cursor deve ser desenhado no frame atual.
    #[inline]
    pub const fn is_visible(&self) -> bool {
        self.visible
    }

    /// Registra interação do usuário (teclado, clique ou scroll), mantendo o cursor
    /// imediatamente visível e renovando a janela de piscar.
    ///
    /// Retorna `true` se a visibilidade mudou (`false -> true`).
    pub fn on_activity(&mut self, now: Instant) -> bool {
        let changed = !self.visible;
        self.visible = true;
        self.last_activity = now;
        self.refresh_timer(now);
        changed
    }

    /// Atualiza o estado de foco da janela.
    ///
    /// Ao perder o foco, cancela o timer imediatamente (`ControlFlow::Wait`).
    pub fn set_focused(&mut self, focused: bool, now: Instant) -> bool {
        if self.focused == focused {
            return false;
        }
        self.focused = focused;
        let prev = self.visible;
        if focused {
            self.visible = true;
            self.last_activity = now;
        } else {
            self.visible = false;
        }
        self.refresh_timer(now);
        self.visible != prev
    }

    /// Atualiza o estado de oclusão (`WindowEvent::Occluded`).
    ///
    /// Enquanto ocluída, nenhum timer de blink é mantido ativo.
    pub fn set_occluded(&mut self, occluded: bool, now: Instant) {
        if self.occluded == occluded {
            return;
        }
        self.occluded = occluded;
        if !occluded && self.focused {
            self.visible = true;
            self.last_activity = now;
        }
        self.refresh_timer(now);
    }

    /// Atualiza se existe composição IME em andamento (mantém cursor sólido).
    pub fn set_ime_composing(&mut self, composing: bool, now: Instant) -> bool {
        if self.ime_composing == composing {
            return false;
        }
        self.ime_composing = composing;
        let prev = self.visible;
        if composing {
            self.visible = true;
        } else if self.focused {
            self.last_activity = now;
        }
        self.refresh_timer(now);
        self.visible != prev
    }

    /// Avança a máquina de estados para `now`, retornando `true` se a visibilidade
    /// do cursor mudou e requer `DirtyFlags::CURSOR`.
    pub fn advance(&mut self, now: Instant) -> bool {
        let Some(due) = self.next_toggle else {
            return false;
        };

        if !self.focused || self.occluded || self.ime_composing {
            self.next_toggle = None;
            return false;
        }

        // Timeout de inatividade atingido: fixa o cursor visível e desliga o timer
        // para que o event loop descanse em `ControlFlow::Wait` com 0% de CPU.
        if now.saturating_duration_since(self.last_activity) >= self.inactivity_timeout {
            self.next_toggle = None;
            let changed = !self.visible;
            self.visible = true;
            return changed;
        }

        if now < due {
            return false;
        }

        self.visible = !self.visible;
        let next = now + self.half_period;
        let deadline_limit = self.last_activity + self.inactivity_timeout;
        self.next_toggle = Some(next.min(deadline_limit));
        true
    }

    /// Próximo instante de despertar para `ControlFlow::WaitUntil`, ou `None`
    /// quando o loop deve permanecer em `ControlFlow::Wait`.
    #[inline]
    pub fn next_deadline(&self) -> Option<Instant> {
        if self.focused && !self.occluded && !self.ime_composing {
            self.next_toggle
        } else {
            None
        }
    }

    fn refresh_timer(&mut self, now: Instant) {
        if self.focused && !self.occluded && !self.ime_composing {
            let elapsed = now.saturating_duration_since(self.last_activity);
            if elapsed < self.inactivity_timeout {
                let limit = self.last_activity + self.inactivity_timeout;
                self.next_toggle = Some((now + self.half_period).min(limit));
            } else {
                self.next_toggle = None;
            }
        } else {
            self.next_toggle = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn dirty_flags_accumulate_and_report_ime_updates() {
        let mut flags = DirtyFlags::empty();
        assert!(!flags.needs_ime_update());

        flags |= DirtyFlags::CURSOR | DirtyFlags::SELECTION;
        assert!(flags.contains(DirtyFlags::CURSOR));
        assert!(flags.contains(DirtyFlags::SELECTION));
        assert!(flags.needs_ime_update());

        flags = DirtyFlags::empty();
        assert!(flags.is_empty());
    }

    #[test]
    fn wake_handle_coalesces_bursts_and_resets_cleanly() {
        let count = Arc::new(AtomicUsize::new(0));
        let handle = WakeHandle::for_test(Arc::clone(&count));

        handle.wake();
        handle.wake();
        handle.wake();
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(handle.is_pending());

        handle.acknowledge();
        assert!(!handle.is_pending());

        handle.wake();
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn cursor_blink_stops_timer_on_inactivity_unfocus_and_occlusion() {
        let t0 = Instant::now();
        let half = Duration::from_millis(500);
        let timeout = Duration::from_secs(2);
        let mut blink = CursorBlinkState::with_timings(t0, half, timeout);

        assert!(blink.is_visible());
        assert_eq!(blink.next_deadline(), Some(t0 + half));

        // 1º tick em 500 ms alterna para invisível.
        assert!(blink.advance(t0 + half));
        assert!(!blink.is_visible());

        // Perder foco cancela o timer imediatamente (`None` -> `ControlFlow::Wait`).
        assert!(!blink.set_focused(false, t0 + half));
        assert_eq!(blink.next_deadline(), None);

        // Recuperar foco reativa timer e visibilidade.
        assert!(blink.set_focused(true, t0 + Duration::from_secs(1)));
        assert!(blink.is_visible());
        assert!(blink.next_deadline().is_some());

        // Oclusão suprime o timer completamente.
        blink.set_occluded(true, t0 + Duration::from_secs(1));
        assert_eq!(blink.next_deadline(), None);

        blink.set_occluded(false, t0 + Duration::from_secs(1));
        assert!(blink.next_deadline().is_some());

        // Após atingir timeout de inatividade (1s + 2s = 3s), cursor fica sólido e timer volta a None.
        let _ = blink.advance(t0 + Duration::from_millis(1500));
        assert!(!blink.is_visible());
        assert!(blink.advance(t0 + Duration::from_secs(3)));
        assert!(blink.is_visible());
        assert_eq!(blink.next_deadline(), None);
    }
}
