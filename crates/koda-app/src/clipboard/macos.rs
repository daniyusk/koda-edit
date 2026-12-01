//! Provedor nativo de clipboard para macOS (`objc2-app-kit`):
//! - Entrega imediata `<= 256 KiB` via `NSPasteboardItem::setString_forType`.
//! - Entrega preguiçosa (*Promised Data*) acima de `256 KiB` até `clipboard_os_max_bytes`
//!   (padrão `128 MiB`) via `NSPasteboardItemDataProvider` com leitura em streaming
//!   de `64 KiB` contornando o `LruPageCache`.
//! - Aplica `NSPasteboardContentsCurrentHostOnly` e `org.nspasteboard.TransientType`
//!   para payloads grandes ou sensíveis (`> 4 MiB` ou `sensitive == true`).
//! - Expõe `NSPasteboard::changeCount` e invoca `clearContents()` antes de `terminate:`
//!   e no `Drop` para impedir o deadlock de 30 s em `CFPasteboardResolveAllPromisedData`.

use std::io;

use koda_core::ClipboardPayload;

use super::{IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES, STREAMING_CHUNK_BYTES, should_mark_private};

/// UTI padrão usada por gerenciadores de clipboard do macOS para ignorar itens transientes/sensíveis.
pub(crate) const MACOS_TRANSIENT_TYPE: &str = "org.nspasteboard.TransientType";

/// Política de publicação no `NSPasteboard` derivada de tamanho e sensibilidade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MacOsPublishPolicy {
    /// Usa `NSPasteboardItemDataProvider` preguiçoso (`> 256 KiB`) em vez de gravação imediata.
    pub(crate) use_data_provider: bool,
    /// Restringe conteúdo ao host local (`NSPasteboardContentsCurrentHostOnly`).
    pub(crate) current_host_only: bool,
    /// Anexa `org.nspasteboard.TransientType` para bloquear histórico de terceiros.
    pub(crate) transient_type: bool,
}

/// Determina a política de publicação macOS para `payload`.
#[inline]
#[must_use]
pub(crate) fn macos_publish_policy(payload: &ClipboardPayload) -> MacOsPublishPolicy {
    let private = should_mark_private(payload);
    MacOsPublishPolicy {
        use_data_provider: payload.total_bytes() > IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES as u64,
        current_host_only: private,
        transient_type: private,
    }
}

/// Indica se devemos chamar `NSPasteboard::clearContents()` no encerramento (`terminate:` / `Drop`)
/// para evitar bloqueio de 30 s no `CFPasteboardResolveAllPromisedData`.
#[inline]
#[must_use]
pub(crate) const fn should_clear_promised_on_exit(
    has_promised_payload: bool,
    promised_change_count: Option<isize>,
    current_change_count: isize,
) -> bool {
    match promised_change_count {
        Some(expected) => has_promised_payload && expected == current_change_count,
        None => false,
    }
}

/// Materializa `payload` em bytes UTF-8 por streaming de blocos de `64 KiB` (bypass LRU)
/// respeitando o teto `max_bytes` (chamado sob demanda no callback do `NSPasteboardItemDataProvider`).
pub(crate) fn stream_payload_to_utf8_vec(
    payload: &ClipboardPayload,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    let target = (payload.total_bytes().min(max_bytes as u64)) as usize;
    let mut out = Vec::with_capacity(target);
    let mut chunk_buf = [0u8; STREAMING_CHUNK_BYTES];
    payload.for_each_chunk_bypass_lru(&mut chunk_buf, |chunk| {
        let rem = target.saturating_sub(out.len());
        if rem == 0 {
            return Ok(());
        }
        let take = chunk.len().min(rem);
        out.extend_from_slice(&chunk.as_bytes()[..take]);
        Ok(())
    })?;
    Ok(out)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod os {
    use core::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
    use std::sync::Mutex;

    use compact_str::CompactString;
    use koda_core::ClipboardPayload;
    use koda_runtime::{ClipboardPasteSender, ClipboardWriteOutcome};
    use koda_text::TIER2_THRESHOLD_BYTES;
    use objc2::rc::Retained;
    use objc2::runtime::{AnyObject, ProtocolObject};
    use objc2::{DefinedClass, MainThreadOnly, define_class, msg_send, sel};
    use objc2_app_kit::{
        NSApplicationWillTerminateNotification, NSPasteboard, NSPasteboardContentsOptions,
        NSPasteboardItem, NSPasteboardItemDataProvider, NSPasteboardType, NSPasteboardTypeString,
        NSPasteboardWriting,
    };
    use objc2_foundation::{
        NSArray, NSData, NSNotification, NSNotificationCenter, NSObject, NSObjectProtocol, NSString,
    };

    use super::super::{
        ClipboardError, IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES, limit_exceeded_notice,
    };
    use super::{
        MACOS_TRANSIENT_TYPE, macos_publish_policy, should_clear_promised_on_exit,
        stream_payload_to_utf8_vec,
    };

    struct ProviderIvars {
        payload: Mutex<Option<ClipboardPayload>>,
        max_bytes: usize,
        promised_change_count: AtomicIsize,
        has_promised: AtomicBool,
    }

    define_class!(
        #[unsafe(super(NSObject))]
        #[ivars = ProviderIvars]
        struct KodaPasteboardProvider;

        unsafe impl NSObjectProtocol for KodaPasteboardProvider {}

        unsafe impl NSPasteboardItemDataProvider for KodaPasteboardProvider {
            #[unsafe(method(pasteboard:item:provideDataForType:))]
            fn provide_data_for_type(
                &self,
                _pasteboard: Option<&NSPasteboard>,
                item: &NSPasteboardItem,
                r#type: &NSPasteboardType,
            ) {
                let payload_opt = self
                    .ivars()
                    .payload
                    .lock()
                    .ok()
                    .and_then(|guard| guard.clone());
                let Some(payload) = payload_opt else {
                    return;
                };
                if let Ok(bytes) = stream_payload_to_utf8_vec(&payload, self.ivars().max_bytes) {
                    let data = NSData::with_bytes(&bytes);
                    let _ = item.setData_forType(&data, r#type);
                }
            }

            #[unsafe(method(pasteboardFinishedWithDataProvider:))]
            fn finished_with_data_provider(&self, _pasteboard: &NSPasteboard) {
                self.clear_local_state();
            }
        }

        impl KodaPasteboardProvider {
            #[unsafe(method(handleWillTerminate:))]
            fn handle_will_terminate(&self, _notification: &NSNotification) {
                self.clear_pasteboard_if_still_promised();
            }
        }
    );

    impl KodaPasteboardProvider {
        fn new(payload: ClipboardPayload, max_bytes: usize) -> Retained<Self> {
            let this = Self::alloc().set_ivars(ProviderIvars {
                payload: Mutex::new(Some(payload)),
                max_bytes,
                promised_change_count: AtomicIsize::new(-1),
                has_promised: AtomicBool::new(true),
            });
            // SAFETY: inicialização padrão de subclasse direta de `NSObject`.
            unsafe { msg_send![super(this), init] }
        }

        fn set_promised_change_count(&self, count: isize) {
            self.ivars()
                .promised_change_count
                .store(count, Ordering::Release);
        }

        fn clear_local_state(&self) {
            self.ivars().has_promised.store(false, Ordering::Release);
            if let Ok(mut guard) = self.ivars().payload.lock() {
                *guard = None;
            }
        }

        fn clear_pasteboard_if_still_promised(&self) {
            let has_promised = self.ivars().has_promised.load(Ordering::Acquire);
            let expected = self.ivars().promised_change_count.load(Ordering::Acquire);
            let expected_opt = (expected >= 0).then_some(expected);
            let pb = NSPasteboard::generalPasteboard();
            let current = pb.changeCount();
            if should_clear_promised_on_exit(has_promised, expected_opt, current) {
                let _ = pb.clearContents();
            }
            self.clear_local_state();
        }
    }

    /// Provedor de clipboard nativo para macOS via `objc2-app-kit`.
    pub(crate) struct MacOsClipboard {
        active_provider: Option<Retained<KodaPasteboardProvider>>,
    }

    impl Drop for MacOsClipboard {
        fn drop(&mut self) {
            self.detach_and_clear_active_provider();
        }
    }

    impl MacOsClipboard {
        pub(crate) fn new() -> Result<Self, ClipboardError> {
            let _ = NSPasteboard::generalPasteboard();
            Ok(Self {
                active_provider: None,
            })
        }

        #[inline]
        pub(crate) fn sequence_token(&self) -> u64 {
            let count = NSPasteboard::generalPasteboard().changeCount();
            if count > 0 { count as u64 } else { 0 }
        }

        fn detach_and_clear_active_provider(&mut self) {
            if let Some(provider) = self.active_provider.take() {
                let center = NSNotificationCenter::defaultCenter();
                let observer: &AnyObject = provider.as_ref();
                // SAFETY: `provider` foi registrado como observer neste `NSNotificationCenter`.
                unsafe {
                    center.removeObserver(observer);
                }
                provider.clear_pasteboard_if_still_promised();
            }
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

            self.detach_and_clear_active_provider();

            let policy = macos_publish_policy(payload);
            let pb = NSPasteboard::generalPasteboard();
            let opts = if policy.current_host_only {
                NSPasteboardContentsOptions::CurrentHostOnly
            } else {
                NSPasteboardContentsOptions::empty()
            };
            let _ = pb.prepareForNewContentsWithOptions(opts);

            let item = NSPasteboardItem::new();
            // SAFETY: `NSPasteboardTypeString` é uma constante estática válida do AppKit.
            let string_type: &NSPasteboardType = unsafe { NSPasteboardTypeString };

            if policy.transient_type {
                let transient_type = NSString::from_str(MACOS_TRANSIENT_TYPE);
                let empty_marker = NSData::new();
                let _ = item.setData_forType(&empty_marker, &transient_type);
            }

            let new_provider = if policy.use_data_provider {
                let provider = KodaPasteboardProvider::new(payload.clone(), max_os_bytes);
                let types = NSArray::from_slice(&[string_type]);
                let ok =
                    item.setDataProvider_forTypes(ProtocolObject::from_ref(&*provider), &types);
                if !ok {
                    return Err(ClipboardError::new(
                        "NSPasteboardItem::setDataProvider_forTypes falhou",
                    ));
                }
                let center = NSNotificationCenter::defaultCenter();
                let observer: &AnyObject = provider.as_ref();
                // SAFETY: `provider` implementa `handleWillTerminate:` e é removido no `Drop`.
                unsafe {
                    center.addObserver_selector_name_object(
                        observer,
                        sel!(handleWillTerminate:),
                        Some(NSApplicationWillTerminateNotification),
                        None,
                    );
                }
                Some(provider)
            } else {
                let text = payload
                    .extract_text_within(IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES)
                    .map_err(|e| ClipboardError::new(e.to_string()))?
                    .unwrap_or_default();
                let ns_text = NSString::from_str(&text);
                if !item.setString_forType(&ns_text, string_type) {
                    return Err(ClipboardError::new(
                        "NSPasteboardItem::setString_forType falhou",
                    ));
                }
                None
            };

            let writing: &ProtocolObject<dyn NSPasteboardWriting> =
                ProtocolObject::from_ref(&*item);
            let objs = NSArray::from_slice(&[writing]);
            if !pb.writeObjects(&objs) {
                if let Some(ref provider) = new_provider {
                    let center = NSNotificationCenter::defaultCenter();
                    let observer: &AnyObject = provider.as_ref();
                    // SAFETY: remove observer caso `writeObjects` falhe antes de armazenar `provider`.
                    unsafe {
                        center.removeObserver(observer);
                    }
                    provider.clear_local_state();
                }
                return Err(ClipboardError::new("NSPasteboard::writeObjects falhou"));
            }

            let count = pb.changeCount();
            if let Some(provider) = new_provider {
                provider.set_promised_change_count(count);
                self.active_provider = Some(provider);
            }

            let seq_token = if count > 0 { count as u64 } else { 0 };
            Ok(ClipboardWriteOutcome {
                seq_token,
                notice: None,
            })
        }

        pub(crate) fn request_paste(
            &mut self,
            reply: ClipboardPasteSender,
        ) -> Result<(), ClipboardError> {
            let pb = NSPasteboard::generalPasteboard();
            // SAFETY: `NSPasteboardTypeString` é uma constante estática válida do AppKit.
            let string_type: &NSPasteboardType = unsafe { NSPasteboardTypeString };
            let Some(ns_str) = pb.stringForType(string_type) else {
                return Ok(());
            };
            let text = ns_str.to_string();
            if text.is_empty() {
                return Ok(());
            }
            if text.len() > TIER2_THRESHOLD_BYTES {
                std::thread::Builder::new()
                    .name("koda-clipboard-macos-spill".to_owned())
                    .spawn(move || reply.send_text(text))
                    .map_err(|e| ClipboardError::new(e.to_string()))?;
            } else {
                reply.send_text(text);
            }
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) use os::MacOsClipboard;

#[cfg(test)]
mod tests {
    use super::*;
    use koda_core::InlineRanges;
    use koda_text::{BufferSnapshot, TextBuffer};

    #[test]
    fn macos_policy_selects_data_provider_and_privacy_markers_at_thresholds() {
        let small = ClipboardPayload::Inline("hello".into());
        let p_small = macos_publish_policy(&small);
        assert!(!p_small.use_data_provider);
        assert!(!p_small.current_host_only);
        assert!(!p_small.transient_type);

        let buf = TextBuffer::from_str("abc");
        let snap = BufferSnapshot::from_buffer(&buf, 1);

        let mid_promised = ClipboardPayload::SnapshotSlice {
            snapshot: snap.clone(),
            ranges: InlineRanges::from_single(0..3),
            total_bytes: (IMMEDIATE_CLIPBOARD_THRESHOLD_BYTES as u64) + 1,
            os_seq_token: 0,
            sensitive: false,
        };
        let p_mid = macos_publish_policy(&mid_promised);
        assert!(p_mid.use_data_provider);
        assert!(!p_mid.current_host_only);

        let large_or_sensitive = ClipboardPayload::SnapshotSlice {
            snapshot: snap,
            ranges: InlineRanges::from_single(0..3),
            total_bytes: 4 * 1024 * 1024 + 1,
            os_seq_token: 0,
            sensitive: false,
        };
        let p_large = macos_publish_policy(&large_or_sensitive);
        assert!(p_large.use_data_provider);
        assert!(p_large.current_host_only);
        assert!(p_large.transient_type);
        assert_eq!(MACOS_TRANSIENT_TYPE, "org.nspasteboard.TransientType");
    }

    #[test]
    fn macos_exit_clear_policy_guards_against_30s_resolve_deadlock() {
        assert!(should_clear_promised_on_exit(true, Some(42), 42));
        assert!(!should_clear_promised_on_exit(true, Some(42), 43));
        assert!(!should_clear_promised_on_exit(false, Some(42), 42));
        assert!(!should_clear_promised_on_exit(true, None, 42));
    }

    #[test]
    fn macos_streaming_utf8_vec_respects_cap_across_chunks() {
        let text = "koda_macos_🦀_".repeat(8_000); // ~128 KiB
        let buf = TextBuffer::from_str(&text);
        let snap = BufferSnapshot::from_buffer(&buf, 1);
        let payload = ClipboardPayload::SnapshotSlice {
            snapshot: snap,
            ranges: InlineRanges::from_single(0..text.len()),
            total_bytes: text.len() as u64,
            os_seq_token: 0,
            sensitive: false,
        };
        let bytes = stream_payload_to_utf8_vec(&payload, 100_000).expect("stream");
        assert_eq!(bytes.len(), 100_000);
        assert_eq!(&bytes, &text.as_bytes()[..100_000]);
    }
}
