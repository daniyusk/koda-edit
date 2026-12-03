//! Sondagem ativa isolada de capacidades do terminal no startup (`probe_capabilities`).
//!
//! Envia em uma única escrita:
//! `CSI ? u` + `CSI ? 2026 $ p` + `CSI ? 2027 $ p` + `CSI ? 5522 $ p` + `CSI > 0 q` + sentinela `CSI c` (DA1),
//! drenando respostas em um [`termina::Parser`] local descartável até o estado `ground`
//! sob deadline rígido (`150 ms` local; `400 ms` se `SSH_CONNECTION`/`SSH_TTY`/`SSH_CLIENT` presente),
//! e combina o resultado com `[tui]` de [`koda_core::EditorConfig`] e variáveis de ambiente.

use std::io;
use std::time::{Duration, Instant};

use koda_core::{Osc52TmuxPassthrough, TuiColorMode, TuiConfig, TuiUndercurlMode};
use termina::escape::csi::{
    Csi, DecModeSetting, DecPrivateMode, DecPrivateModeCode, Device, Keyboard, Mode,
};
use termina::{Event, Parser};

use crate::backend::{TtyBackend, WriteStatus};

/// Sequência única de sondagem enviada no startup:
/// Kitty flags (`CSI ? u`) + DECRQM 2026 + DECRQM 2027 + DECRQM 5522 + XTVERSION (`CSI > 0 q`) + sentinela DA1 (`CSI c`).
pub const PROBE_QUERY_SEQ: &[u8] = b"\x1b[?u\x1b[?2026$p\x1b[?2027$p\x1b[?5522$p\x1b[>0q\x1b[c";

/// Deadline rígido de sondagem para terminais locais.
pub const PROBE_LOCAL_DEADLINE: Duration = Duration::from_millis(150);

/// Deadline rígido de sondagem quando em sessão SSH (`SSH_CONNECTION` ou `SSH_TTY`).
pub const PROBE_SSH_DEADLINE: Duration = Duration::from_millis(400);

/// Profundidade de cor efetivamente resolvida para emissão SGR.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedColorMode {
    /// RGB de 24 bits.
    Truecolor,
    /// Paleta xterm de 256 cores.
    Color256,
    /// Paleta ANSI básica de 16 cores.
    Color16,
}

/// Variáveis de ambiente relevantes para heurísticas conservadoras de terminal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProbeEnv {
    /// `true` quando `SSH_CONNECTION`, `SSH_TTY` ou `SSH_CLIENT` está presente e não vazio.
    pub is_ssh: bool,
    /// Valor de `COLORTERM`.
    pub colorterm: Option<String>,
    /// Valor de `TERM`.
    pub term: Option<String>,
    /// Valor de `TERM_PROGRAM`.
    pub term_program: Option<String>,
    /// Valor de `WT_SESSION` (Windows Terminal).
    pub wt_session: Option<String>,
    /// Valor numérico de `VTE_VERSION` (ex.: `7600`).
    pub vte_version: Option<u32>,
    /// `true` quando `TMUX` está presente e não vazio.
    pub in_tmux: bool,
    /// `true` quando `tmux` está com `set-clipboard on` ativo (permite OSC 52 puro).
    pub tmux_set_clipboard_on: bool,
}

impl ProbeEnv {
    /// Captura as variáveis de ambiente relevantes do processo atual.
    #[must_use]
    pub fn from_process() -> Self {
        let non_empty = |name: &str| std::env::var(name).ok().filter(|v| !v.is_empty());
        let is_ssh = non_empty("SSH_CONNECTION").is_some()
            || non_empty("SSH_TTY").is_some()
            || non_empty("SSH_CLIENT").is_some();
        let vte_version = non_empty("VTE_VERSION").and_then(|v| v.parse::<u32>().ok());
        let in_tmux = non_empty("TMUX").is_some();
        let tmux_set_clipboard_on = if in_tmux {
            std::process::Command::new("tmux")
                .args(["show-options", "-gv", "set-clipboard"])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .is_some_and(|s| s.trim() == "on")
        } else {
            false
        };
        Self {
            is_ssh,
            colorterm: non_empty("COLORTERM"),
            term: non_empty("TERM"),
            term_program: non_empty("TERM_PROGRAM"),
            wt_session: non_empty("WT_SESSION"),
            vte_version,
            in_tmux,
            tmux_set_clipboard_on,
        }
    }

    /// Retorna o deadline rígido de sondagem (`150 ms` local ou `400 ms` SSH).
    #[inline]
    #[must_use]
    pub const fn probe_deadline(&self) -> Duration {
        if self.is_ssh {
            PROBE_SSH_DEADLINE
        } else {
            PROBE_LOCAL_DEADLINE
        }
    }
}

/// Capacidades negociadas do terminal para a sessão TUI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalCapabilities {
    /// Bitmask de flags reportadas pelo protocolo Kitty (`CSI ? <flags> u`).
    pub kitty_flags: u8,
    /// Suporte a *Synchronized Output* (`DECRQM 2026`).
    pub synchronized_output: bool,
    /// Suporte a *Grapheme Clustering* (`DECRQM 2027`).
    pub grapheme_clustering: bool,
    /// Suporte ao protocolo estendido de clipboard (`DECRQM 5522` / OSC 5522).
    pub osc5522_supported: bool,
    /// Suporte efetivo a sublinhado ondulado colorido (`CSI 4:3 m` + `CSI 58:2::R:G:B m`).
    pub undercurl: bool,
    /// Profundidade de cor resolvida combinando `[tui].color_mode` e ambiente.
    pub color_mode: ResolvedColorMode,
    /// Indica se OSC 52 deve ser encapsulado em DCS `tmux` (`\x1bPtmux;...`).
    pub osc52_tmux_dcs: bool,
    /// Identificação `XTVERSION` (`DCS > | <nome> ST`), se reportada pelo terminal.
    pub xtversion: Option<String>,
    /// Indica se a sentinela DA1 (`CSI ? ... c`) foi recebida antes do deadline.
    pub da1_received: bool,
    /// Indica se a sessão foi classificada como remota via SSH.
    pub is_ssh: bool,
}

impl TerminalCapabilities {
    /// Retorna `true` se o protocolo Kitty Keyboard suporta pelo menos Flag 1 (`disambiguate`).
    #[inline]
    #[must_use]
    pub const fn kitty_disambiguate(&self) -> bool {
        (self.kitty_flags & 1) != 0
    }

    /// Retorna `true` se o protocolo Kitty Keyboard suporta Flag 4 (`alternate keys`).
    #[inline]
    #[must_use]
    pub const fn kitty_alternate_keys(&self) -> bool {
        (self.kitty_flags & 4) != 0
    }

    /// Reaplica configurações `[tui]` após *hot-reload* preservando as flags sondadas no startup.
    #[must_use]
    pub fn apply_tui_config(&self, tui: TuiConfig, env: &ProbeEnv) -> Self {
        let mut next = self.clone();
        next.color_mode = resolve_color_mode(tui.color_mode, env, self.xtversion.as_deref());
        next.undercurl = resolve_undercurl(tui.undercurl, env, self.xtversion.as_deref());
        next.osc52_tmux_dcs = match tui.osc52_tmux_passthrough {
            Osc52TmuxPassthrough::Auto => env.in_tmux && !env.tmux_set_clipboard_on,
            Osc52TmuxPassthrough::Raw => false,
            Osc52TmuxPassthrough::Dcs => true,
        };
        next
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VtState {
    Ground,
    Escape,
    Csi,
    Dcs,
    DcsEsc,
    Osc,
    OscEsc,
}

/// Scanner isolado para respostas de sondagem com [`termina::Parser`] local descartável.
#[derive(Debug)]
pub struct ProbeScanner {
    parser: Parser,
    vt_state: VtState,
    seq_buf: Vec<u8>,
    kitty_flags: Option<u8>,
    synchronized_output: bool,
    grapheme_clustering: bool,
    osc5522_supported: bool,
    xtversion: Option<String>,
    da1_received: bool,
}

impl Default for ProbeScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl ProbeScanner {
    /// Cria um scanner limpo com [`termina::Parser`] local descartável.
    #[must_use]
    pub fn new() -> Self {
        Self {
            parser: Parser::default(),
            vt_state: VtState::Ground,
            seq_buf: Vec::with_capacity(128),
            kitty_flags: None,
            synchronized_output: false,
            grapheme_clustering: false,
            osc5522_supported: false,
            xtversion: None,
            da1_received: false,
        }
    }

    /// Indica se a sentinela DA1 foi recebida e o parser voltou ao estado `ground`.
    #[inline]
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.da1_received && self.vt_state == VtState::Ground
    }

    /// Indica se o autômato VT encontra-se em `ground` (sem sequência pendente).
    #[inline]
    #[must_use]
    pub fn is_ground(&self) -> bool {
        self.vt_state == VtState::Ground
    }

    /// Alimenta uma fatia de bytes recebida do terminal durante a sondagem.
    pub fn feed_bytes(&mut self, bytes: &[u8], maybe_more: bool) {
        for &b in bytes {
            self.step_vt(b);
        }
        self.parser.parse(bytes, maybe_more);
        while let Some(ev) = self.parser.pop() {
            self.feed_event(ev);
        }
    }

    /// Processa um [`termina::Event`] já decodificado (usado no caminho Windows).
    pub fn feed_event(&mut self, event: Event) {
        if let Event::Csi(csi) = event {
            match csi {
                Csi::Keyboard(Keyboard::ReportFlags(flags)) => {
                    if self.kitty_flags.is_none() {
                        self.kitty_flags = Some(flags.bits());
                    }
                }
                Csi::Mode(Mode::ReportDecPrivateMode { mode, setting }) => {
                    let supported = matches!(
                        setting,
                        DecModeSetting::Set | DecModeSetting::PermanentlySet
                    );
                    let recognized_unset = matches!(setting, DecModeSetting::Reset);
                    match mode {
                        DecPrivateMode::Code(DecPrivateModeCode::SynchronizedOutput) => {
                            self.synchronized_output = supported || recognized_unset;
                        }
                        DecPrivateMode::Code(DecPrivateModeCode::GraphemeClustering) => {
                            self.grapheme_clustering = supported || recognized_unset;
                        }
                        DecPrivateMode::Unspecified(5522) => {
                            self.osc5522_supported = supported || recognized_unset;
                        }
                        _ => {}
                    }
                }
                Csi::Device(Device::DeviceAttributes(())) => {
                    self.da1_received = true;
                }
                _ => {}
            }
        }
    }

    fn step_vt(&mut self, b: u8) {
        match self.vt_state {
            VtState::Ground => {
                if b == b'\x1b' {
                    self.vt_state = VtState::Escape;
                }
            }
            VtState::Escape => match b {
                b'[' => {
                    self.seq_buf.clear();
                    self.vt_state = VtState::Csi;
                }
                b'P' => {
                    self.seq_buf.clear();
                    self.vt_state = VtState::Dcs;
                }
                b']' => {
                    self.seq_buf.clear();
                    self.vt_state = VtState::Osc;
                }
                b'\x1b' => self.vt_state = VtState::Escape,
                _ => self.vt_state = VtState::Ground,
            },
            VtState::Csi => {
                if self.seq_buf.len() < 128 {
                    self.seq_buf.push(b);
                }
                if (0x40..=0x7E).contains(&b) {
                    self.inspect_completed_csi();
                    self.seq_buf.clear();
                    self.vt_state = VtState::Ground;
                } else if b == b'\x1b' {
                    self.seq_buf.clear();
                    self.vt_state = VtState::Escape;
                }
            }
            VtState::Dcs => {
                if b == b'\x1b' {
                    self.vt_state = VtState::DcsEsc;
                } else if self.seq_buf.len() < 512 {
                    self.seq_buf.push(b);
                }
            }
            VtState::DcsEsc => {
                if b == b'\\' {
                    self.inspect_completed_dcs();
                    self.seq_buf.clear();
                    self.vt_state = VtState::Ground;
                } else if b == b'\x1b' {
                    self.vt_state = VtState::DcsEsc;
                } else {
                    self.vt_state = VtState::Dcs;
                }
            }
            VtState::Osc => {
                if b == b'\x07' {
                    self.seq_buf.clear();
                    self.vt_state = VtState::Ground;
                } else if b == b'\x1b' {
                    self.vt_state = VtState::OscEsc;
                }
            }
            VtState::OscEsc => {
                if b == b'\\' {
                    self.seq_buf.clear();
                    self.vt_state = VtState::Ground;
                } else if b == b'\x1b' {
                    self.vt_state = VtState::OscEsc;
                } else {
                    self.vt_state = VtState::Osc;
                }
            }
        }
    }

    fn inspect_completed_csi(&mut self) {
        // Parseia `CSI ? <digits> u` com precisão integral para flags multi-dígito (ex.: `15`, `31`).
        if let Some(rest) = self.seq_buf.strip_prefix(b"?") {
            if let Some(digits) = rest.strip_suffix(b"u")
                && !digits.is_empty()
                && digits.iter().all(u8::is_ascii_digit)
                && let Ok(s) = core::str::from_utf8(digits)
                && let Ok(val) = s.parse::<u8>()
            {
                self.kitty_flags = Some(val);
            } else if let Some(setting_bytes) = rest
                .strip_prefix(b"5522;")
                .and_then(|s| s.strip_suffix(b"$y"))
                && let Ok(setting_str) = core::str::from_utf8(setting_bytes)
                && let Ok(ps) = setting_str.parse::<u16>()
            {
                self.osc5522_supported = matches!(ps, 1..=3);
            }
        }
    }

    fn inspect_completed_dcs(&mut self) {
        // XTVERSION responde com `DCS > | <identidade> ST`.
        if let Some(payload) = self.seq_buf.strip_prefix(b">|")
            && let Ok(text) = core::str::from_utf8(payload)
        {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                self.xtversion = Some(trimmed.to_owned());
            }
        }
    }

    /// Consolida as respostas coletadas com a configuração `[tui]` e o ambiente.
    #[must_use]
    pub fn resolve(self, env: &ProbeEnv, tui: TuiConfig) -> TerminalCapabilities {
        let color_mode = resolve_color_mode(tui.color_mode, env, self.xtversion.as_deref());
        let undercurl = resolve_undercurl(tui.undercurl, env, self.xtversion.as_deref());
        let osc52_tmux_dcs = match tui.osc52_tmux_passthrough {
            Osc52TmuxPassthrough::Auto => env.in_tmux && !env.tmux_set_clipboard_on,
            Osc52TmuxPassthrough::Raw => false,
            Osc52TmuxPassthrough::Dcs => true,
        };

        TerminalCapabilities {
            kitty_flags: self.kitty_flags.unwrap_or(0),
            synchronized_output: self.synchronized_output,
            grapheme_clustering: self.grapheme_clustering,
            osc5522_supported: self.osc5522_supported,
            undercurl,
            color_mode,
            osc52_tmux_dcs,
            xtversion: self.xtversion,
            da1_received: self.da1_received,
            is_ssh: env.is_ssh,
        }
    }
}

/// Executa sondagem ativa isolada sobre `backend` usando um [`termina::Parser`]
/// local descartável com deadline de `150 ms` (local) ou `400 ms` (SSH).
pub fn probe_capabilities(
    backend: &mut dyn TtyBackend,
    tui: TuiConfig,
) -> io::Result<TerminalCapabilities> {
    let env = ProbeEnv::from_process();
    if backend.write_resilient(PROBE_QUERY_SEQ)? == WriteStatus::BrokenPipe
        || backend.flush_resilient()? == WriteStatus::BrokenPipe
    {
        return Ok(ProbeScanner::new().resolve(&env, tui));
    }

    let deadline = Instant::now() + env.probe_deadline();
    let mut scanner = ProbeScanner::new();

    #[cfg(unix)]
    {
        crate::backend::termina_io::probe_read_raw_unix(deadline, |chunk| {
            scanner.feed_bytes(chunk, true);
            scanner.is_complete()
        })?;
        // Garante drenagem final até `ground` caso haja bytes completos sem sentinela.
        scanner.feed_bytes(&[], false);
    }

    #[cfg(not(unix))]
    {
        crate::backend::termina_io::probe_read_with_backend(backend, deadline, |ev| {
            scanner.feed_event(ev);
            scanner.da1_received
        })?;
    }

    Ok(scanner.resolve(&env, tui))
}

/// Função determinística pura para testar o parsing de sondagem sobre fatias de bytes.
#[must_use]
pub fn probe_from_byte_chunks(
    chunks: &[&[u8]],
    env: &ProbeEnv,
    tui: TuiConfig,
) -> TerminalCapabilities {
    let mut scanner = ProbeScanner::new();
    for (idx, chunk) in chunks.iter().enumerate() {
        let maybe_more = idx + 1 < chunks.len();
        scanner.feed_bytes(chunk, maybe_more);
        if scanner.is_complete() {
            break;
        }
    }
    scanner.feed_bytes(&[], false);
    scanner.resolve(env, tui)
}

fn resolve_color_mode(
    configured: TuiColorMode,
    env: &ProbeEnv,
    xtversion: Option<&str>,
) -> ResolvedColorMode {
    match configured {
        TuiColorMode::Truecolor => return ResolvedColorMode::Truecolor,
        TuiColorMode::Color256 => return ResolvedColorMode::Color256,
        TuiColorMode::Color16 => return ResolvedColorMode::Color16,
        TuiColorMode::Auto => {}
    }

    if env
        .colorterm
        .as_deref()
        .is_some_and(|v| v.eq_ignore_ascii_case("truecolor") || v.eq_ignore_ascii_case("24bit"))
    {
        return ResolvedColorMode::Truecolor;
    }

    if env.wt_session.is_some() || env.vte_version.is_some_and(|v| v >= 3600) {
        return ResolvedColorMode::Truecolor;
    }

    if matches_modern_terminal(env.term_program.as_deref(), xtversion) {
        return ResolvedColorMode::Truecolor;
    }

    if env
        .term
        .as_deref()
        .is_some_and(|t| t.contains("256color") || t.contains("direct"))
    {
        return ResolvedColorMode::Color256;
    }

    ResolvedColorMode::Color16
}

fn resolve_undercurl(
    configured: TuiUndercurlMode,
    env: &ProbeEnv,
    xtversion: Option<&str>,
) -> bool {
    match configured {
        TuiUndercurlMode::Force => true,
        TuiUndercurlMode::Off => false,
        TuiUndercurlMode::Auto => {
            env.wt_session.is_some()
                || env.vte_version.is_some_and(|v| v >= 5200)
                || matches_modern_terminal(env.term_program.as_deref(), xtversion)
                || xtversion.is_some_and(|x| x.to_ascii_lowercase().contains("tmux"))
        }
    }
}

fn matches_modern_terminal(term_program: Option<&str>, xtversion: Option<&str>) -> bool {
    const MODERN_IDENTIFIERS: &[&str] = &[
        "kitty",
        "wezterm",
        "ghostty",
        "foot",
        "alacritty",
        "iterm",
        "vscode",
        "rio",
    ];
    let matches_any = |s: &str| {
        let lower = s.to_ascii_lowercase();
        MODERN_IDENTIFIERS.iter().any(|id| lower.contains(id))
    };
    term_program.is_some_and(matches_any) || xtversion.is_some_and(matches_any)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_parses_fragmented_kitty_decrqm_xtversion_and_da1_sentinel() {
        let env = ProbeEnv {
            is_ssh: false,
            in_tmux: false,
            ..Default::default()
        };
        assert_eq!(env.probe_deadline(), PROBE_LOCAL_DEADLINE);

        let chunks: &[&[u8]] = &[
            b"\x1b[?5",
            b"u\x1b[?2026;2$y\x1b[?2027;",
            b"1$y\x1b[?5522;2$y\x1bP>|WezTerm 2024",
            b"0203\x1b\\\x1b[?65;1;",
            b"9c",
        ];
        let caps = probe_from_byte_chunks(chunks, &env, TuiConfig::default());
        assert_eq!(caps.kitty_flags, 5);
        assert!(caps.kitty_disambiguate());
        assert!(caps.kitty_alternate_keys());
        assert!(caps.synchronized_output);
        assert!(caps.grapheme_clustering);
        assert!(caps.osc5522_supported);
        assert_eq!(caps.xtversion.as_deref(), Some("WezTerm 20240203"));
        assert!(caps.da1_received);
        assert!(caps.undercurl);
        assert_eq!(caps.color_mode, ResolvedColorMode::Truecolor);
        assert!(!caps.osc52_tmux_dcs);
    }

    #[test]
    fn probe_respects_ssh_deadline_env_fallbacks_and_tui_config_overrides() {
        let env = ProbeEnv {
            is_ssh: true,
            colorterm: Some("truecolor".to_owned()),
            wt_session: Some("1".to_owned()),
            vte_version: Some(7600),
            in_tmux: true,
            tmux_set_clipboard_on: false,
            ..Default::default()
        };
        assert_eq!(env.probe_deadline(), PROBE_SSH_DEADLINE);

        // Terminal legado sem Kitty nem DECRQM 2026/2027/5522, respondendo apenas DA1.
        let caps = probe_from_byte_chunks(&[b"\x1b[?1;2c"], &env, TuiConfig::default());
        assert_eq!(caps.kitty_flags, 0);
        assert!(!caps.synchronized_output);
        assert!(!caps.grapheme_clustering);
        assert!(!caps.osc5522_supported);
        assert!(caps.da1_received);
        assert!(caps.undercurl);
        // tmux sem `set-clipboard on` usa fallback DCS sob `Auto`.
        assert!(caps.osc52_tmux_dcs);
        assert_eq!(caps.color_mode, ResolvedColorMode::Truecolor);

        // tmux com `set-clipboard on` ativo emite OSC 52 puro sob `Auto`.
        let env_tmux_on = ProbeEnv {
            tmux_set_clipboard_on: true,
            ..env.clone()
        };
        let caps_tmux_on = probe_from_byte_chunks(
            &[b"\x1b[?5522;0$y\x1b[?1;2c"],
            &env_tmux_on,
            TuiConfig::default(),
        );
        assert!(!caps_tmux_on.osc5522_supported);
        assert!(!caps_tmux_on.osc52_tmux_dcs);

        // Overrides explícitos em `[tui]` prevalecem sobre detecção automática.
        let forced = TuiConfig {
            undercurl: TuiUndercurlMode::Off,
            color_mode: TuiColorMode::Color256,
            osc52_tmux_passthrough: Osc52TmuxPassthrough::Raw,
            ..TuiConfig::default()
        };
        let caps_forced = probe_from_byte_chunks(&[b"\x1b[?1;2c"], &env, forced);
        assert!(!caps_forced.undercurl);
        assert_eq!(caps_forced.color_mode, ResolvedColorMode::Color256);
        assert!(!caps_forced.osc52_tmux_dcs);
    }

    #[test]
    fn probe_stops_at_da1_and_does_not_hang_on_trailing_incomplete_bytes() {
        let env = ProbeEnv::default();
        let caps = probe_from_byte_chunks(
            &[b"\x1b[?1u\x1b[?62;22c\x1b[incomplete_after_da1"],
            &env,
            TuiConfig::default(),
        );
        assert_eq!(caps.kitty_flags, 1);
        assert!(caps.da1_received);
    }
}
