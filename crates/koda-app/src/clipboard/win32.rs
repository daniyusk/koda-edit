//! Provedor nativo de clipboard para Windows (`windows-sys 0.61`) com janela
//! `HWND_MESSAGE` em thread dedicada (*lazy-spawned*), *Delayed Rendering* acima
//! de `256 KiB`, `GlobalAlloc` único via `utf16_units` e streaming de `64 KiB`
//! contornando o `LruPageCache`.

use koda_core::ClipboardPayload;

use super::{RENDER_ALL_FORMATS_MAX_BYTES, should_mark_private};

/// Especificação de formato de privacidade publicado junto ao clipboard no Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Win32PrivacyFormat {
    /// Nome registrado via `RegisterClipboardFormatW`.
    pub(crate) name: &'static str,
    /// Valor `DWORD` gravado no `HGLOBAL` de 4 bytes.
    pub(crate) dword_value: u32,
}

/// Formatos de privacidade anexados para payloads grandes (`> 4 MiB`) ou sensíveis.
pub(crate) const WIN32_PRIVACY_FORMATS: [Win32PrivacyFormat; 3] = [
    Win32PrivacyFormat {
        name: "ExcludeClipboardContentFromMonitorProcessing",
        dword_value: 1,
    },
    Win32PrivacyFormat {
        name: "CanIncludeInClipboardHistory",
        dword_value: 0,
    },
    Win32PrivacyFormat {
        name: "CanUploadToCloudClipboard",
        dword_value: 0,
    },
];

/// Retorna a lista de formatos de privacidade aplicável ao `payload`.
#[inline]
#[must_use]
pub(crate) fn privacy_formats_for_payload(
    payload: &ClipboardPayload,
) -> &'static [Win32PrivacyFormat] {
    if should_mark_private(payload) {
        &WIN32_PRIVACY_FORMATS
    } else {
        &[]
    }
}

/// Calcula o tamanho exato em bytes para `GlobalAlloc(GMEM_MOVEABLE, ...)` em
/// `CF_UNICODETEXT` (`(utf16_units + 1) * 2`), retornando `None` em overflow.
#[inline]
#[must_use]
pub(crate) const fn compute_utf16_global_alloc_bytes(utf16_units: usize) -> Option<usize> {
    match utf16_units.checked_add(1) {
        Some(with_nul) => with_nul.checked_mul(2),
        None => None,
    }
}

/// Avalia a guarda dupla de propriedade (`GetClipboardOwner() == hwnd_msg`) antes e
/// depois de `OpenClipboard`, restringindo materialização de saída a `<= 16 MiB`.
#[inline]
#[must_use]
pub(crate) const fn should_render_all_formats(
    total_bytes: u64,
    owner_before_open: bool,
    owner_after_open: bool,
) -> bool {
    total_bytes <= RENDER_ALL_FORMATS_MAX_BYTES && owner_before_open && owner_after_open
}

/// Interpreta o resultado de `SetClipboardData(uFormat, NULL)` (Delayed Rendering).
///
/// Segundo a especificação Win32, `SetClipboardData` devolve o próprio `hMem` em caso de
/// sucesso; logo, quando `hMem == NULL`, o retorno é `NULL` tanto em sucesso quanto em falha.
/// A distinção canônica exige chamar `SetLastError(0)` imediatamente antes e verificar
/// `GetLastError() == 0` logo após.
#[inline]
pub(crate) const fn check_delayed_set_clipboard_error(last_error: u32) -> Result<(), u32> {
    if last_error == 0 {
        Ok(())
    } else {
        Err(last_error)
    }
}

/// Codifica `payload` em unidades UTF-16LE em streaming de blocos de `64 KiB`
/// (bypass LRU), escrevendo diretamente no buffer `dst` pré-dimensionado e
/// adicionando o terminador NUL final.
pub(crate) fn encode_payload_utf16_into(
    payload: &ClipboardPayload,
    dst: &mut [u16],
) -> std::io::Result<usize> {
    if dst.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "buffer UTF-16 precisa de espaço para terminador NUL",
        ));
    }
    let max_units = dst.len() - 1;
    let mut written = 0usize;
    let mut chunk_buf = vec![0u8; super::STREAMING_CHUNK_BYTES];
    payload.for_each_chunk_bypass_lru(&mut chunk_buf, |chunk| {
        for unit in chunk.encode_utf16() {
            if written >= max_units {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "contagem real UTF-16 excedeu capacidade alocada",
                ));
            }
            dst[written] = unit;
            written += 1;
        }
        Ok(())
    })?;
    dst[written] = 0;
    Ok(written)
}

#[cfg(target_os = "windows")]
mod os {
    use core::cell::{Cell, RefCell};
    use core::ffi::c_void;
    use core::ptr::null_mut;
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    use compact_str::CompactString;
    use koda_core::ClipboardPayload;
    use koda_runtime::{ClipboardPasteSender, ClipboardWriteOutcome};
    use koda_text::{TIER2_THRESHOLD_BYTES, TempFileGuard, TextBuffer};
    use windows_sys::Win32::Foundation::{
        GetLastError, GlobalFree, HGLOBAL, HWND, LPARAM, LRESULT, SetLastError, WPARAM,
    };
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, GetClipboardData, GetClipboardOwner,
        GetClipboardSequenceNumber, IsClipboardFormatAvailable, OpenClipboard,
        RegisterClipboardFormatW, SetClipboardData,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CREATESTRUCTW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
        GWLP_USERDATA, GetMessageW, GetWindowLongPtrW, HWND_MESSAGE, MSG, PostMessageW,
        PostQuitMessage, RegisterClassExW, SetWindowLongPtrW, TranslateMessage, UnregisterClassW,
        WM_APP, WM_CLOSE, WM_DESTROY, WM_DESTROYCLIPBOARD, WM_NCCREATE, WM_RENDERALLFORMATS,
        WM_RENDERFORMAT, WNDCLASSEXW,
    };

    use super::super::{
        ClipboardError, IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES, limit_exceeded_notice,
    };
    use super::{
        check_delayed_set_clipboard_error, compute_utf16_global_alloc_bytes,
        encode_payload_utf16_into, privacy_formats_for_payload, should_render_all_formats,
    };

    const WM_KODA_CMD: u32 = WM_APP + 1;
    const OPEN_CLIPBOARD_RETRIES: usize = 5;
    static TEMP_PASTE_SEQ: AtomicU64 = AtomicU64::new(1);

    enum Win32Cmd {
        Set {
            payload: ClipboardPayload,
            reply: mpsc::SyncSender<Result<u64, ClipboardError>>,
        },
        Paste {
            reply: ClipboardPasteSender,
        },
    }

    struct WindowState {
        rx: Receiver<Win32Cmd>,
        /// Protegido por `RefCell` (nunca mantido emprestado durante chamadas Win32) porque
        /// `EmptyClipboard` e `GetClipboardData` reentram `wnd_proc` sincronamente com
        /// `WM_DESTROYCLIPBOARD` e `WM_RENDERFORMAT` na mesma thread.
        pending_payload: RefCell<Option<ClipboardPayload>>,
        privacy_atom_cache: [Cell<u32>; 3],
    }

    impl WindowState {
        fn new(rx: Receiver<Win32Cmd>) -> Self {
            Self {
                rx,
                pending_payload: RefCell::new(None),
                privacy_atom_cache: [const { Cell::new(0) }; 3],
            }
        }

        fn ensure_privacy_format_id(&self, idx: usize, name: &str) -> u32 {
            let cached = self.privacy_atom_cache[idx].get();
            if cached != 0 {
                return cached;
            }
            let wide = to_wide_nul(name);
            // SAFETY: `wide` é uma string UTF-16 terminada em NUL válida durante a chamada.
            let id = unsafe { RegisterClipboardFormatW(wide.as_ptr()) };
            self.privacy_atom_cache[idx].set(id);
            id
        }
    }

    struct Win32Worker {
        hwnd_raw: isize,
        tx: Sender<Win32Cmd>,
        join: Option<JoinHandle<()>>,
    }

    impl Drop for Win32Worker {
        fn drop(&mut self) {
            if self.hwnd_raw != 0 {
                let hwnd = self.hwnd_raw as HWND;
                // SAFETY: `hwnd` pertence à thread do worker; `PostMessageW(WM_CLOSE)` é
                // thread-safe e aciona `DestroyWindow` na thread dona da janela.
                unsafe {
                    let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
                }
            }
            if let Some(handle) = self.join.take() {
                let _ = handle.join();
            }
        }
    }

    /// Provedor de clipboard nativo para Windows com thread dedicada preguiçosa.
    pub(crate) struct Win32Clipboard {
        worker: Option<Win32Worker>,
    }

    impl Win32Clipboard {
        #[inline]
        pub(crate) const fn new() -> Self {
            Self { worker: None }
        }

        #[inline]
        pub(crate) fn sequence_token(&self) -> u64 {
            // SAFETY: `GetClipboardSequenceNumber` é uma consulta atômica thread-safe da
            // sessão de janela que não exige `OpenClipboard`.
            u64::from(unsafe { GetClipboardSequenceNumber() })
        }

        fn ensure_worker(&mut self) -> Result<&Win32Worker, ClipboardError> {
            if self.worker.is_none() {
                self.worker = Some(spawn_win32_worker()?);
            }
            self.worker
                .as_ref()
                .ok_or_else(|| ClipboardError::new("worker Win32 ausente"))
        }

        pub(crate) fn set_payload(
            &mut self,
            payload: &ClipboardPayload,
            max_os_bytes: usize,
        ) -> Result<ClipboardWriteOutcome, ClipboardError> {
            let total = payload.total_bytes();
            if total > max_os_bytes as u64 {
                return Ok(ClipboardWriteOutcome {
                    seq_token: self.sequence_token(),
                    notice: Some(limit_exceeded_notice(total, max_os_bytes)),
                });
            }

            let worker = self.ensure_worker()?;
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            worker
                .tx
                .send(Win32Cmd::Set {
                    payload: payload.clone(),
                    reply: reply_tx,
                })
                .map_err(|_| ClipboardError::new("canal do clipboard Win32 encerrado"))?;
            let hwnd = worker.hwnd_raw as HWND;
            // SAFETY: `hwnd` é válido enquanto `Win32Worker` estiver vivo e `PostMessageW` é thread-safe.
            let posted = unsafe { PostMessageW(hwnd, WM_KODA_CMD, 0, 0) };
            if posted == 0 {
                return Err(ClipboardError::new(format!(
                    "PostMessageW falhou (err={})",
                    // SAFETY: `GetLastError` lê o código de erro da thread atual.
                    unsafe { GetLastError() }
                )));
            }
            let seq_token = reply_rx.recv().map_err(|_| {
                ClipboardError::new("worker Win32 encerrado antes da confirmação")
            })??;
            Ok(ClipboardWriteOutcome {
                seq_token,
                notice: None,
            })
        }

        pub(crate) fn request_paste(
            &mut self,
            reply: ClipboardPasteSender,
        ) -> Result<(), ClipboardError> {
            let worker = self.ensure_worker()?;
            worker
                .tx
                .send(Win32Cmd::Paste { reply })
                .map_err(|_| ClipboardError::new("canal do clipboard Win32 encerrado"))?;
            let hwnd = worker.hwnd_raw as HWND;
            // SAFETY: `hwnd` pertence ao worker vivo e `PostMessageW` acorda `GetMessageW`.
            let posted = unsafe { PostMessageW(hwnd, WM_KODA_CMD, 0, 0) };
            if posted == 0 {
                return Err(ClipboardError::new(format!(
                    "PostMessageW(Paste) falhou (err={})",
                    // SAFETY: `GetLastError` lê o código de erro da thread atual.
                    unsafe { GetLastError() }
                )));
            }
            Ok(())
        }
    }

    fn spawn_win32_worker() -> Result<Win32Worker, ClipboardError> {
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<isize, ClipboardError>>(1);

        let join = thread::Builder::new()
            .name("koda-clipboard-win32".to_owned())
            .spawn(move || run_message_loop(cmd_rx, init_tx))
            .map_err(|e| ClipboardError::new(format!("falha ao iniciar thread Win32: {e}")))?;

        let hwnd_raw = init_rx
            .recv()
            .map_err(|_| ClipboardError::new("thread Win32 encerrou durante inicialização"))??;

        Ok(Win32Worker {
            hwnd_raw,
            tx: cmd_tx,
            join: Some(join),
        })
    }

    fn run_message_loop(
        rx: Receiver<Win32Cmd>,
        init_tx: mpsc::SyncSender<Result<isize, ClipboardError>>,
    ) {
        let class_name = to_wide_nul("KodaEditClipboardMsgWindow");
        let title = to_wide_nul("koda-clipboard");
        // SAFETY: `GetModuleHandleW(null)` retorna o `HMODULE` do executável atual sem requisitos extras.
        let hinstance = unsafe { GetModuleHandleW(null_mut()) };

        // SAFETY: `WNDCLASSEXW` é uma struct POD C cujo zeroing inicializa ponteiros e flags opcionais.
        let mut wc: WNDCLASSEXW = unsafe { core::mem::zeroed() };
        wc.cbSize = core::mem::size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(wnd_proc);
        wc.hInstance = hinstance;
        wc.lpszClassName = class_name.as_ptr();

        // SAFETY: `wc` aponta para `class_name` válido durante `RegisterClassExW`.
        let atom = unsafe { RegisterClassExW(&wc) };
        if atom == 0 {
            let _ = init_tx.send(Err(ClipboardError::new(format!(
                "RegisterClassExW falhou (err={})",
                // SAFETY: leitura do último erro Win32 da thread atual.
                unsafe { GetLastError() }
            ))));
            return;
        }

        let state = Box::new(WindowState::new(rx));
        let state_ptr = Box::into_raw(state);

        // SAFETY: `class_name`, `title` e `hinstance` são válidos; `state_ptr` tem posse transferida
        // para `WM_NCCREATE`/`WM_DESTROY` e é liberado exatamente uma vez no encerramento.
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class_name.as_ptr(),
                title.as_ptr(),
                0,
                0,
                0,
                0,
                0,
                HWND_MESSAGE,
                null_mut(),
                hinstance,
                state_ptr as *const c_void,
            )
        };

        if hwnd.is_null() {
            // SAFETY: `CreateWindowExW` falhou antes ou sem reter `state_ptr` após `WM_NCCREATE`;
            // se `WM_NCCREATE` não ocorreu, recuperamos a posse para evitar vazamento.
            unsafe {
                drop(Box::from_raw(state_ptr));
                let _ = UnregisterClassW(class_name.as_ptr(), hinstance);
            }
            let _ = init_tx.send(Err(ClipboardError::new(format!(
                "CreateWindowExW(HWND_MESSAGE) falhou (err={})",
                // SAFETY: leitura do último erro Win32 da thread atual.
                unsafe { GetLastError() }
            ))));
            return;
        }

        let _ = init_tx.send(Ok(hwnd as isize));

        // SAFETY: `MSG` é struct POD C inicializada antes do loop `GetMessageW`.
        let mut msg: MSG = unsafe { core::mem::zeroed() };
        loop {
            // SAFETY: `GetMessageW` recebe ponteiro mutável válido para `msg` na thread dona de `hwnd`.
            let status = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
            if status <= 0 {
                break;
            }
            // SAFETY: `msg` foi preenchido com sucesso por `GetMessageW`.
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        // SAFETY: janela já destruída pelo loop antes de `PostQuitMessage(0)`; desregistra a classe.
        unsafe {
            let _ = UnregisterClassW(class_name.as_ptr(), hinstance);
        }
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_NCCREATE {
            let cs = lparam as *const CREATESTRUCTW;
            if !cs.is_null() {
                // SAFETY: em `WM_NCCREATE`, `lparam` aponta para um `CREATESTRUCTW` válido fornecido pelo USER32.
                let ptr = unsafe { (*cs).lpCreateParams as isize };
                // SAFETY: armazena o ponteiro de `WindowState` em `GWLP_USERDATA` da janela recém-criada.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr);
                }
            }
            // SAFETY: delega continuação de `WM_NCCREATE` ao manipulador padrão do Win32.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }

        // SAFETY: `GetWindowLongPtrW` consulta o ponteiro armazenado em `WM_NCCREATE`.
        let state_raw = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowState;
        if state_raw.is_null() {
            // SAFETY: sem `WindowState` associado, delega ao procedimento padrão.
            return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
        }

        match msg {
            WM_KODA_CMD => {
                // SAFETY: `state_raw` é válido nesta thread até `WM_DESTROY`; usamos referência
                // compartilhada `&WindowState` porque `EmptyClipboard`/`GetClipboardData` podem
                // reentrar `wnd_proc` sincronamente com `WM_DESTROYCLIPBOARD`/`WM_RENDERFORMAT`.
                let state = unsafe { &*state_raw };
                drain_commands(hwnd, state);
                0
            }
            WM_RENDERFORMAT => {
                if wparam as u16 == CF_UNICODETEXT {
                    // SAFETY: `state_raw` é válido nesta thread até `WM_DESTROY`; Win32 mantém o
                    // clipboard aberto durante `WM_RENDERFORMAT`, portanto não chamamos
                    // `OpenClipboard`/`CloseClipboard`.
                    let state = unsafe { &*state_raw };
                    handle_render_format(state);
                }
                0
            }
            WM_RENDERALLFORMATS => {
                // SAFETY: `state_raw` é válido nesta thread até `WM_DESTROY`.
                let state = unsafe { &*state_raw };
                handle_render_all_formats(hwnd, state);
                0
            }
            WM_DESTROYCLIPBOARD => {
                // SAFETY: `state_raw` é válido nesta thread até `WM_DESTROY`; libera o
                // `Arc<BufferSnapshot>` retido.
                let state = unsafe { &*state_raw };
                *state.pending_payload.borrow_mut() = None;
                0
            }
            WM_CLOSE => {
                // SAFETY: `DestroyWindow` está sendo chamado na mesma thread que criou `hwnd`.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                // SAFETY: zera `GWLP_USERDATA` antes de liberar o `Box<WindowState>` para impedir
                // acesso posterior após `WM_DESTROY`.
                unsafe {
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    drop(Box::from_raw(state_raw));
                    PostQuitMessage(0);
                }
                0
            }
            // SAFETY: mensagens não tratadas seguem para `DefWindowProcW`.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    fn drain_commands(hwnd: HWND, state: &WindowState) {
        while let Ok(cmd) = state.rx.try_recv() {
            match cmd {
                Win32Cmd::Set { payload, reply } => {
                    let res = apply_set_payload(hwnd, state, payload);
                    let _ = reply.send(res);
                }
                Win32Cmd::Paste { reply } => {
                    read_clipboard_and_send(hwnd, reply);
                }
            }
        }
    }

    fn apply_set_payload(
        hwnd: HWND,
        state: &WindowState,
        payload: ClipboardPayload,
    ) -> Result<u64, ClipboardError> {
        let total = payload.total_bytes();
        let immediate_hmem = if total <= IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES as u64 {
            Some(render_utf16_hglobal(&payload)?)
        } else {
            None
        };

        if let Err(err) = open_clipboard_with_retry(hwnd) {
            if let Some(hmem) = immediate_hmem {
                // SAFETY: `hmem` ainda pertence a este processo pois `SetClipboardData` não ocorreu.
                unsafe {
                    let _ = GlobalFree(hmem);
                }
            }
            return Err(err);
        }

        // SAFETY: o clipboard está aberto por `hwnd`; `EmptyClipboard` limpa entradas anteriores e
        // envia `WM_DESTROYCLIPBOARD` ao dono anterior antes de registrarmos o novo payload.
        if unsafe { EmptyClipboard() } == 0 {
            // SAFETY: leitura do código de erro Win32 da thread atual após falha de `EmptyClipboard`.
            let err = unsafe { GetLastError() };
            // SAFETY: fecha clipboard em caminho de erro e libera `immediate_hmem` não transferido.
            unsafe {
                let _ = CloseClipboard();
                if let Some(hmem) = immediate_hmem {
                    let _ = GlobalFree(hmem);
                }
            }
            return Err(ClipboardError::new(format!(
                "EmptyClipboard falhou (err={err})"
            )));
        }

        let set_res = if let Some(hmem) = immediate_hmem {
            // SAFETY: clipboard aberto por `hwnd`; `hmem` foi alocado com `GMEM_MOVEABLE`.
            let placed = unsafe { SetClipboardData(u32::from(CF_UNICODETEXT), hmem) };
            if placed.is_null() {
                // SAFETY: leitura do código de erro Win32 da thread atual após falha de `SetClipboardData`.
                let err = unsafe { GetLastError() };
                // SAFETY: `SetClipboardData` falhou, portanto a propriedade de `hmem` permanece conosco.
                unsafe {
                    let _ = GlobalFree(hmem);
                }
                Err(ClipboardError::new(format!(
                    "SetClipboardData(CF_UNICODETEXT) falhou (err={err})"
                )))
            } else {
                *state.pending_payload.borrow_mut() = None;
                Ok(())
            }
        } else {
            // SAFETY: em Delayed Rendering (`hMem == NULL`), `SetClipboardData` retorna `NULL`
            // tanto em sucesso quanto em falha; zerar o erro da thread via `SetLastError(0)` antes
            // da chamada permite distinguir sucesso (`GetLastError() == 0`) de falha real.
            unsafe {
                SetLastError(0);
                let _ = SetClipboardData(u32::from(CF_UNICODETEXT), null_mut());
            }
            // SAFETY: consulta o código de erro Win32 da thread atual imediatamente após `SetClipboardData`.
            let err = unsafe { GetLastError() };
            if let Err(code) = check_delayed_set_clipboard_error(err) {
                Err(ClipboardError::new(format!(
                    "SetClipboardData(Delayed) falhou (err={code})"
                )))
            } else {
                *state.pending_payload.borrow_mut() = Some(payload.clone());
                Ok(())
            }
        };

        if set_res.is_ok() {
            attach_privacy_formats(state, &payload);
        }

        // SAFETY: pareia `open_clipboard_with_retry` fechando o clipboard do sistema.
        unsafe {
            let _ = CloseClipboard();
        }
        set_res?;

        // SAFETY: lê o novo token de sequência após `CloseClipboard`.
        Ok(u64::from(unsafe { GetClipboardSequenceNumber() }))
    }

    fn attach_privacy_formats(state: &WindowState, payload: &ClipboardPayload) {
        for (idx, spec) in privacy_formats_for_payload(payload).iter().enumerate() {
            let fmt_id = state.ensure_privacy_format_id(idx, spec.name);
            if fmt_id == 0 {
                continue;
            }
            if let Ok(hmem) = alloc_dword_hglobal(spec.dword_value) {
                // SAFETY: clipboard aberto; em falha `SetClipboardData` retorna NULL e liberamos `hmem`.
                let placed = unsafe { SetClipboardData(fmt_id, hmem) };
                if placed.is_null() {
                    // SAFETY: propriedade não foi transferida ao sistema.
                    unsafe {
                        let _ = GlobalFree(hmem);
                    }
                }
            }
        }
    }

    fn handle_render_format(state: &WindowState) {
        // Clona o payload (custo O(1) em `Arc`/`CompactString`) e libera o borrow antes das
        // chamadas Win32.
        let Some(payload) = state.pending_payload.borrow().clone() else {
            return;
        };
        if let Ok(hmem) = render_utf16_hglobal(&payload) {
            // SAFETY: dentro de `WM_RENDERFORMAT`, o clipboard já está aberto para o solicitante.
            let placed = unsafe { SetClipboardData(u32::from(CF_UNICODETEXT), hmem) };
            if placed.is_null() {
                // SAFETY: `SetClipboardData` falhou; libera o bloco para evitar vazamento.
                unsafe {
                    let _ = GlobalFree(hmem);
                }
            }
        }
    }

    fn handle_render_all_formats(hwnd: HWND, state: &WindowState) {
        let Some(payload) = state.pending_payload.borrow_mut().take() else {
            return;
        };
        // SAFETY: primeira checagem da guarda dupla antes de `OpenClipboard`.
        let owner_before = unsafe { GetClipboardOwner() } == hwnd;
        if !should_render_all_formats(payload.total_bytes(), owner_before, true) {
            return;
        }
        // SAFETY: abre o clipboard especificamente para materializar `WM_RENDERALLFORMATS`.
        if unsafe { OpenClipboard(hwnd) } == 0 {
            return;
        }
        // SAFETY: segunda checagem da guarda dupla após `OpenClipboard` (previne corrida TOCTOU).
        let owner_after = unsafe { GetClipboardOwner() } == hwnd;
        if should_render_all_formats(payload.total_bytes(), owner_before, owner_after)
            && let Ok(hmem) = render_utf16_hglobal(&payload)
        {
            // SAFETY: clipboard aberto por `hwnd`; em falha libera `hmem`.
            let placed = unsafe { SetClipboardData(u32::from(CF_UNICODETEXT), hmem) };
            if placed.is_null() {
                // SAFETY: propriedade permanece nossa em caso de erro.
                unsafe {
                    let _ = GlobalFree(hmem);
                }
            }
        }
        // SAFETY: fecha o clipboard aberto em `WM_RENDERALLFORMATS`.
        unsafe {
            let _ = CloseClipboard();
        }
    }

    fn render_utf16_hglobal(payload: &ClipboardPayload) -> Result<HGLOBAL, ClipboardError> {
        let exact_units = payload
            .utf16_units_bypass_lru()
            .map_err(|e| ClipboardError::new(format!("erro ao contar UTF-16: {e}")))?;
        let alloc_bytes = compute_utf16_global_alloc_bytes(exact_units)
            .ok_or_else(|| ClipboardError::new("tamanho UTF-16 excede limite de alocação"))?;

        // SAFETY: `alloc_bytes >= 2` e `GMEM_MOVEABLE` é o modo exigido pelo clipboard Win32.
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, alloc_bytes) };
        if hmem.is_null() {
            return Err(ClipboardError::new("GlobalAlloc retornou NULL"));
        }

        // SAFETY: `hmem` é um bloco recém-alocado por `GlobalAlloc`; `GlobalLock` retorna ponteiro
        // válido até o `GlobalUnlock` correspondente.
        let raw_ptr = unsafe { GlobalLock(hmem) };
        if raw_ptr.is_null() {
            // SAFETY: `GlobalLock` falhou; libera `hmem`.
            unsafe {
                let _ = GlobalFree(hmem);
            }
            return Err(ClipboardError::new("GlobalLock retornou NULL"));
        }

        let ptr = raw_ptr.cast::<u16>();
        if !ptr.is_aligned() {
            // SAFETY: desfaz lock e libera bloco caso alinhamento falhe (defesa extra).
            unsafe {
                let _ = GlobalUnlock(hmem);
                let _ = GlobalFree(hmem);
            }
            return Err(ClipboardError::new(
                "ponteiro GlobalLock desalinhado para u16",
            ));
        }

        // SAFETY: `GlobalAlloc` reservou `(exact_units + 1) * 2` bytes; `ptr` está alinhado para `u16`
        // e é exclusivo enquanto bloqueado por `GlobalLock`.
        let dst = unsafe { core::slice::from_raw_parts_mut(ptr, exact_units + 1) };
        let res = encode_payload_utf16_into(payload, dst);

        // SAFETY: desbloqueia `hmem` antes de transferir ao clipboard ou liberar em caso de erro.
        unsafe {
            let _ = GlobalUnlock(hmem);
        }

        if let Err(err) = res {
            // SAFETY: propriedade ainda não foi transferida para `SetClipboardData`.
            unsafe {
                let _ = GlobalFree(hmem);
            }
            return Err(ClipboardError::new(format!(
                "falha na codificação UTF-16 em streaming: {err}"
            )));
        }

        Ok(hmem)
    }

    fn alloc_dword_hglobal(value: u32) -> Result<HGLOBAL, ClipboardError> {
        // SAFETY: aloca 4 bytes com `GMEM_MOVEABLE` para metadados DWORD do clipboard.
        let hmem = unsafe { GlobalAlloc(GMEM_MOVEABLE, 4) };
        if hmem.is_null() {
            return Err(ClipboardError::new("GlobalAlloc(DWORD) retornou NULL"));
        }
        // SAFETY: `hmem` válido com 4 bytes reservados.
        let raw = unsafe { GlobalLock(hmem) };
        if raw.is_null() {
            // SAFETY: libera `hmem` em falha de lock.
            unsafe {
                let _ = GlobalFree(hmem);
            }
            return Err(ClipboardError::new("GlobalLock(DWORD) retornou NULL"));
        }
        // SAFETY: bloco recém-alocado de 4 bytes é válido e exclusivo até `GlobalUnlock`.
        unsafe {
            core::ptr::copy_nonoverlapping(value.to_ne_bytes().as_ptr(), raw.cast::<u8>(), 4);
            let _ = GlobalUnlock(hmem);
        }
        Ok(hmem)
    }

    fn read_clipboard_and_send(hwnd: HWND, reply: ClipboardPasteSender) {
        // SAFETY: consulta rápida sem abrir o clipboard para evitar trabalho se não há texto.
        if unsafe { IsClipboardFormatAvailable(u32::from(CF_UNICODETEXT)) } == 0 {
            return;
        }
        if let Err(err) = open_clipboard_with_retry(hwnd) {
            reply.send_notice(CompactString::new(format!("Clipboard read failed: {err}")));
            return;
        }

        // SAFETY: clipboard aberto por `hwnd`; `hmem` pertence ao clipboard e não deve ser liberado.
        let hmem = unsafe { GetClipboardData(u32::from(CF_UNICODETEXT)) };
        if hmem.is_null() {
            // SAFETY: fecha o clipboard antes de sair.
            unsafe {
                let _ = CloseClipboard();
            }
            return;
        }

        // SAFETY: consulta tamanho máximo alocado pelo sistema para limitar leitura segura.
        let byte_size = unsafe { GlobalSize(hmem) };
        // SAFETY: bloqueia memória global somente-leitura até `GlobalUnlock` antes de `CloseClipboard`.
        let raw_ptr = unsafe { GlobalLock(hmem) };
        if raw_ptr.is_null() || byte_size < 2 {
            if !raw_ptr.is_null() {
                // SAFETY: desbloqueia handle obtido por `GlobalLock`.
                unsafe {
                    let _ = GlobalUnlock(hmem);
                }
            }
            // SAFETY: fecha o clipboard.
            unsafe {
                let _ = CloseClipboard();
            }
            return;
        }

        let max_units = byte_size / 2;
        let ptr = raw_ptr.cast::<u16>();
        let decoded = if ptr.is_aligned() {
            // SAFETY: `GlobalSize(hmem) >= max_units * 2`, ponteiro alinhado e válido enquanto
            // bloqueado e antes de `CloseClipboard`.
            let slice = unsafe { core::slice::from_raw_parts(ptr, max_units) };
            let nul_pos = slice.iter().position(|&u| u == 0).unwrap_or(slice.len());
            let units = &slice[..nul_pos];
            decode_utf16_units_streaming(units)
        } else {
            let mut copied = Vec::with_capacity(max_units);
            for i in 0..max_units {
                // SAFETY: lê `u16` desalinhado dentro dos limites verificados por `GlobalSize`.
                let unit = unsafe { ptr.add(i).read_unaligned() };
                if unit == 0 {
                    break;
                }
                copied.push(unit);
            }
            decode_utf16_units_streaming(&copied)
        };

        // SAFETY: desbloqueia e fecha o clipboard antes de notificar a thread principal.
        unsafe {
            let _ = GlobalUnlock(hmem);
            let _ = CloseClipboard();
        }

        match decoded {
            Ok(DecodedPaste::Text(s)) => reply.send_text(s),
            Ok(DecodedPaste::Buffer(buf)) => reply.send_buffer(buf),
            Err(err) => {
                reply.send_notice(CompactString::new(format!("Clipboard read failed: {err}")))
            }
        }
    }

    enum DecodedPaste {
        Text(String),
        Buffer(TextBuffer),
    }

    fn decode_utf16_units_streaming(units: &[u16]) -> std::io::Result<DecodedPaste> {
        if units.is_empty() {
            return Ok(DecodedPaste::Text(String::new()));
        }
        // Limite conservador em memória: se o pior caso UTF-8 (3 B / u16) couber em 64 MiB,
        // materializa direto como `String`; caso contrário escreve UTF-8 em chunks para Tier 2.
        if units.len().saturating_mul(3) <= TIER2_THRESHOLD_BYTES {
            return Ok(DecodedPaste::Text(String::from_utf16_lossy(units)));
        }

        let dir = std::env::temp_dir();
        let pid = std::process::id();
        let mut created = None;
        for _ in 0..128 {
            let seq = TEMP_PASTE_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!("koda_win_paste_{pid}_{seq}.tmp"));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    created = Some((file, TempFileGuard::new(path)));
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        let (mut file, guard) = created.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "não foi possível criar temporário de colagem",
            )
        })?;

        const CHUNK_U16: usize = 32 * 1024;
        let mut offset = 0usize;
        let mut utf8_buf = String::with_capacity(CHUNK_U16 * 3);
        while offset < units.len() {
            let mut end = (offset + CHUNK_U16).min(units.len());
            // Não divide um par substituto alto (0xD800..=0xDBFF) na fronteira do chunk.
            if end < units.len() && (0xD800..=0xDBFF).contains(&units[end - 1]) {
                end -= 1;
            }
            utf8_buf.clear();
            for ch in core::char::decode_utf16(units[offset..end].iter().copied()) {
                utf8_buf.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
            }
            file.write_all(utf8_buf.as_bytes())?;
            offset = end;
        }
        file.flush()?;
        drop(file);
        Ok(DecodedPaste::Buffer(TextBuffer::open_temp_file(guard)?))
    }

    fn open_clipboard_with_retry(hwnd: HWND) -> Result<(), ClipboardError> {
        for attempt in 0..OPEN_CLIPBOARD_RETRIES {
            // SAFETY: `hwnd` é uma janela `HWND_MESSAGE` válida nesta thread.
            if unsafe { OpenClipboard(hwnd) } != 0 {
                return Ok(());
            }
            if attempt + 1 < OPEN_CLIPBOARD_RETRIES {
                thread::sleep(Duration::from_millis(1));
            }
        }
        Err(ClipboardError::new(format!(
            "OpenClipboard falhou (err={})",
            // SAFETY: lê o último erro da thread atual.
            unsafe { GetLastError() }
        )))
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        let mut w: Vec<u16> = s.encode_utf16().collect();
        w.push(0);
        w
    }
}

#[cfg(target_os = "windows")]
pub(crate) use os::Win32Clipboard;

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::InlineRanges;
    use koda_text::{BufferSnapshot, TextBuffer};

    #[test]
    fn win32_global_alloc_utf16_bytes_computes_exact_size_and_guards_overflow() {
        assert_eq!(compute_utf16_global_alloc_bytes(0), Some(2));
        assert_eq!(compute_utf16_global_alloc_bytes(5), Some(12));
        assert_eq!(
            compute_utf16_global_alloc_bytes(128 * 1024 * 1024),
            Some((128 * 1024 * 1024 + 1) * 2)
        );
        assert_eq!(compute_utf16_global_alloc_bytes(usize::MAX), None);
        assert_eq!(compute_utf16_global_alloc_bytes(usize::MAX / 2), None);
    }

    #[test]
    fn win32_streaming_utf8_to_utf16_matches_exact_summary_across_surrogates_and_chunks() {
        // Constrói payload > 64 KiB com caracteres BMP (2-3 B) e pares substitutos (🦀 = 4 B UTF-8 / 2 UTF-16).
        let unit_str = "abcé🦀\n";
        let repeated = unit_str.repeat(12_000); // ~132 KiB (> STREAMING_CHUNK_BYTES)
        let buf = TextBuffer::from_str(&repeated);
        let snap = BufferSnapshot::from_buffer(&buf, 1);
        let payload = ClipboardPayload::SnapshotSlice {
            snapshot: snap,
            ranges: InlineRanges::from_single(0..repeated.len()),
            total_bytes: repeated.len() as u64,
            os_seq_token: 0,
            sensitive: false,
        };

        let exact_units = payload.utf16_units_bypass_lru().expect("utf16_units");
        let alloc_bytes = compute_utf16_global_alloc_bytes(exact_units).expect("alloc bytes");
        assert_eq!(alloc_bytes, (exact_units + 1) * 2);

        let mut dst = vec![0xFFFFu16; exact_units + 1];
        let written = encode_payload_utf16_into(&payload, &mut dst).expect("encode");
        assert_eq!(written, exact_units);
        assert_eq!(dst[exact_units], 0);

        let expected: Vec<u16> = repeated.encode_utf16().collect();
        assert_eq!(&dst[..written], expected.as_slice());
    }

    #[test]
    fn win32_privacy_flags_apply_to_large_or_sensitive_payloads() {
        let small = ClipboardPayload::Inline("secret_small".into());
        assert!(privacy_formats_for_payload(&small).is_empty());

        let buf = TextBuffer::from_str("password_token");
        let snap = BufferSnapshot::from_buffer(&buf, 1);
        let sensitive = ClipboardPayload::SnapshotSlice {
            snapshot: snap.clone(),
            ranges: InlineRanges::from_single(0..14),
            total_bytes: 14,
            os_seq_token: 0,
            sensitive: true,
        };
        let fmts = privacy_formats_for_payload(&sensitive);
        assert_eq!(fmts.len(), 3);
        assert_eq!(fmts[0].name, "ExcludeClipboardContentFromMonitorProcessing");
        assert_eq!(fmts[0].dword_value, 1);
        assert_eq!(fmts[1].name, "CanIncludeInClipboardHistory");
        assert_eq!(fmts[1].dword_value, 0);
        assert_eq!(fmts[2].name, "CanUploadToCloudClipboard");
        assert_eq!(fmts[2].dword_value, 0);

        let large = ClipboardPayload::SnapshotSlice {
            snapshot: snap,
            ranges: InlineRanges::from_single(0..14),
            total_bytes: super::super::SENSITIVE_CLIPBOARD_THRESHOLD_BYTES + 1,
            os_seq_token: 0,
            sensitive: false,
        };
        assert_eq!(privacy_formats_for_payload(&large).len(), 3);
    }

    #[test]
    fn win32_render_all_formats_enforces_double_owner_guard_and_16_mib_cap() {
        assert!(should_render_all_formats(16 * 1024 * 1024, true, true));
        assert!(!should_render_all_formats(16 * 1024 * 1024 + 1, true, true));
        assert!(!should_render_all_formats(1024, false, true));
        assert!(!should_render_all_formats(1024, true, false));
        assert!(!should_render_all_formats(1024, false, false));
    }

    #[test]
    fn win32_delayed_set_clipboard_error_treats_zero_as_success() {
        assert_eq!(check_delayed_set_clipboard_error(0), Ok(()));
        assert_eq!(check_delayed_set_clipboard_error(5), Err(5));
        assert_eq!(check_delayed_set_clipboard_error(1418), Err(1418));
    }
}
