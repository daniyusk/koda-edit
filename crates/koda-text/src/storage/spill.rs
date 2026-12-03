//! Armazenamento efêmero de transbordo (*Spill-to-Disk*) comprimido com
//! `lz4_flex` e cifrado com `XChaCha20-Poly1305` sob chave efêmera em RAM.
//!
//! Cada frame de até [`SPILL_FRAME_SIZE_BYTES`] (64 KiB) é gravado de forma
//! independente com cabeçalho fixo de exatos [`SPILL_FRAME_HEADER_BYTES`] (36 B):
//! `magic_and_flags (4 B) + frame_id (8 B) + raw_len (4 B) + comp_len (4 B) + aead_tag (16 B)`.
//!
//! - Compressão `lz4_flex` com *early abort*: se `comp_len > (raw_len * 7) / 8`,
//!   grava o bloco sem compressão com flag `RAW`.
//! - Criptografia `XChaCha20-Poly1305` com chave de 256 bits e `session_salt`
//!   gerados via CSPRNG do SO e zerados no `Drop`, usando `(session_salt, frame_id)`
//!   como nonce único de 192 bits e autenticando os 20 bytes iniciais do cabeçalho via AAD.
//! - Criação segura do arquivo temporário diretamente pelo kernel (`O_TMPFILE` +
//!   checagem `statfs` anti-`tmpfs` no Linux, `O_CREAT|O_EXCL` + `unlink` no macOS/Unix,
//!   e `CreateFileW` com `FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE` e
//!   `dwShareMode = 0` no Windows).

use core::fmt;
use core::sync::atomic::{Ordering, compiler_fence};
use std::fs::File;
use std::io;
use std::path::Path;
#[cfg(any(target_os = "linux", target_os = "windows", test))]
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};

use chacha20poly1305::aead::array::Array;
use chacha20poly1305::aead::consts::U16;
use chacha20poly1305::aead::inout::InOutBuf;
use chacha20poly1305::aead::{AeadInOut, Generate, Key, KeyInit};
use chacha20poly1305::{Tag, XChaCha20Poly1305, XNonce};

use crate::storage::reader::PositionalReader;
use crate::tree::summary::PieceSummary;

/// Tamanho máximo de dados brutos por frame independente de spill (64 KiB).
pub const SPILL_FRAME_SIZE_BYTES: usize = 64 * 1024;

/// Tamanho fixo do cabeçalho binário de cada frame de spill (36 bytes).
pub const SPILL_FRAME_HEADER_BYTES: usize = 36;

const _: () = assert!(SPILL_FRAME_HEADER_BYTES == 36);

/// Comprimento em bytes dos campos autenticados do cabeçalho (AAD = 20 B).
const SPILL_HEADER_AAD_BYTES: usize = 20;

/// Prefixo mágico de 3 bytes nos frames de spill (`"KSP"`).
const SPILL_MAGIC: [u8; 3] = *b"KSP";

/// Flag indicando payload gravado sem compressão (`RAW`).
pub const SPILL_FLAG_RAW: u8 = 0;

/// Flag indicando payload comprimido com `lz4_flex` (`COMPRESSED_LZ4`).
pub const SPILL_FLAG_LZ4: u8 = 1;

/// Magic number de `tmpfs` no Linux (`<linux/magic.h>`).
#[cfg(target_os = "linux")]
const LINUX_TMPFS_MAGIC: u64 = 0x0102_1994;

/// Cabeçalho binário de 36 bytes de um frame independente no [`BackingStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpillFrameHeader {
    /// Prefixo mágico (`"KSP"`) + byte de flags (`SPILL_FLAG_RAW` | `SPILL_FLAG_LZ4`).
    pub magic_and_flags: [u8; 4],
    /// Identificador monotônico único do frame (entra no nonce e AAD).
    pub frame_id: u64,
    /// Comprimento original não comprimido em bytes (`1..=65_536`).
    pub raw_len: u32,
    /// Comprimento do payload cifrado gravado após o cabeçalho.
    pub comp_len: u32,
    /// Tag de autenticação Poly1305 de 128 bits.
    pub aead_tag: [u8; 16],
}

impl SpillFrameHeader {
    /// Codifica o cabeçalho na representação binária canônica de exatamente 36 bytes.
    #[must_use]
    pub fn encode(&self) -> [u8; SPILL_FRAME_HEADER_BYTES] {
        let mut out = [0u8; SPILL_FRAME_HEADER_BYTES];
        out[0..4].copy_from_slice(&self.magic_and_flags);
        out[4..12].copy_from_slice(&self.frame_id.to_le_bytes());
        out[12..16].copy_from_slice(&self.raw_len.to_le_bytes());
        out[16..20].copy_from_slice(&self.comp_len.to_le_bytes());
        out[20..36].copy_from_slice(&self.aead_tag);
        out
    }

    /// Decodifica e valida estruturalmente um cabeçalho de 36 bytes antes da decifração.
    pub fn decode(bytes: &[u8; SPILL_FRAME_HEADER_BYTES]) -> io::Result<Self> {
        if bytes[0..3] != SPILL_MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "cabeçalho de spill com assinatura mágica inválida",
            ));
        }
        let flags = bytes[3];
        if flags != SPILL_FLAG_RAW && flags != SPILL_FLAG_LZ4 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("flag desconhecida no cabeçalho de spill: {flags:#x}"),
            ));
        }

        let magic_and_flags = [bytes[0], bytes[1], bytes[2], flags];
        let frame_id = u64::from_le_bytes([
            bytes[4], bytes[5], bytes[6], bytes[7], bytes[8], bytes[9], bytes[10], bytes[11],
        ]);
        let raw_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        let comp_len = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let mut aead_tag = [0u8; 16];
        aead_tag.copy_from_slice(&bytes[20..36]);

        if raw_len == 0 || (raw_len as usize) > SPILL_FRAME_SIZE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("raw_len inválido no cabeçalho de spill: {raw_len}"),
            ));
        }
        if flags == SPILL_FLAG_RAW && comp_len != raw_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("comp_len ({comp_len}) != raw_len ({raw_len}) em frame RAW"),
            ));
        }
        if flags == SPILL_FLAG_LZ4 && (comp_len == 0 || comp_len > raw_len) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("comp_len inválido ({comp_len}) para raw_len ({raw_len}) em frame LZ4"),
            ));
        }

        Ok(Self {
            magic_and_flags,
            frame_id,
            raw_len,
            comp_len,
            aead_tag,
        })
    }

    /// Retorna o byte de flags (`SPILL_FLAG_RAW` ou `SPILL_FLAG_LZ4`).
    #[inline]
    #[must_use]
    pub const fn flags(&self) -> u8 {
        self.magic_and_flags[3]
    }

    /// Retorna os 20 bytes de dados associados (AAD) autenticados pela tag Poly1305.
    #[inline]
    #[must_use]
    pub fn aad(&self) -> [u8; SPILL_HEADER_AAD_BYTES] {
        let mut aad = [0u8; SPILL_HEADER_AAD_BYTES];
        aad[0..4].copy_from_slice(&self.magic_and_flags);
        aad[4..12].copy_from_slice(&self.frame_id.to_le_bytes());
        aad[12..16].copy_from_slice(&self.raw_len.to_le_bytes());
        aad[16..20].copy_from_slice(&self.comp_len.to_le_bytes());
        aad
    }
}

/// Referência compacta para um frame individual gravado no [`BackingStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpillFrameRef {
    /// Identificador único do frame dentro do [`BackingStore`].
    pub frame_id: u64,
    /// Comprimento original em bytes antes da compressão (`<= 65_536`).
    pub raw_len: u32,
}

#[derive(Debug, Clone, Copy)]
struct SpillFrameMeta {
    disk_offset: u64,
    raw_len: u32,
    comp_len: u32,
}

#[derive(Debug)]
struct SpillWriteCursor {
    next_disk_offset: u64,
    next_frame_id: u64,
    raw_bytes: u64,
}

/// Armazenamento efêmero em disco segmentado em frames de 64 KiB comprimidos
/// (`lz4_flex`) e cifrados (`XChaCha20-Poly1305`) com chave exclusivamente em RAM.
pub struct BackingStore {
    file: File,
    cipher: XChaCha20Poly1305,
    session_salt: [u8; 16],
    writer: Mutex<SpillWriteCursor>,
    index: RwLock<Vec<SpillFrameMeta>>,
}

impl fmt::Debug for BackingStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BackingStore")
            .field("frame_count", &self.frame_count())
            .field("disk_bytes", &self.disk_bytes())
            .field("raw_bytes", &self.raw_bytes())
            .finish_non_exhaustive()
    }
}

impl Drop for BackingStore {
    fn drop(&mut self) {
        zeroize_bytes(&mut self.session_salt);
    }
}

impl BackingStore {
    /// Cria um novo [`BackingStore`] com chave efêmera de 256 bits e `session_salt`
    /// gerados pelo CSPRNG do SO sobre um arquivo temporário protegido pelo kernel.
    pub fn new() -> io::Result<Self> {
        let file = open_secure_temp_file()?;
        Self::from_file(file)
    }

    /// Cria um [`BackingStore`] sobre um [`File`] já aberto com leitura e escrita.
    pub(crate) fn from_file(file: File) -> io::Result<Self> {
        let key = Key::<XChaCha20Poly1305>::generate();
        let salt = Array::<u8, U16>::generate();
        let mut session_salt = [0u8; 16];
        session_salt.copy_from_slice(salt.as_slice());
        let cipher = XChaCha20Poly1305::new(&key);

        Ok(Self {
            file,
            cipher,
            session_salt,
            writer: Mutex::new(SpillWriteCursor {
                next_disk_offset: 0,
                next_frame_id: 0,
                raw_bytes: 0,
            }),
            index: RwLock::new(Vec::new()),
        })
    }

    /// Quantidade total de frames gravados neste [`BackingStore`].
    #[must_use]
    pub fn frame_count(&self) -> usize {
        self.index.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    /// Total de bytes gravados no arquivo temporário em disco (cabeçalhos + payloads).
    #[must_use]
    pub fn disk_bytes(&self) -> u64 {
        self.writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .next_disk_offset
    }

    /// Total de bytes brutos (antes da compressão) armazenados nos frames.
    #[must_use]
    pub fn raw_bytes(&self) -> u64 {
        self.writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .raw_bytes
    }

    /// Comprime (`lz4_flex` com *early abort* acima de 87,5%), cifra com
    /// `XChaCha20-Poly1305` e grava um frame independente de até 64 KiB.
    pub fn append_frame(&self, raw: &[u8]) -> io::Result<SpillFrameRef> {
        if raw.is_empty() || raw.len() > SPILL_FRAME_SIZE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "tamanho de frame de spill inválido: {} (esperado 1..={SPILL_FRAME_SIZE_BYTES})",
                    raw.len()
                ),
            ));
        }

        let raw_len = raw.len() as u32;
        let max_comp_len = (raw.len() * 7) / 8;
        let lz4_cap = lz4_flex::block::get_maximum_output_size(raw.len());

        // Tenta comprimir com `lz4_flex` e aplica *early abort* acima de 87,5% (`RAW`).
        let mut payload_buf = Vec::with_capacity(lz4_cap.max(raw.len()));
        let (flags, comp_len) = if max_comp_len > 0 {
            payload_buf.resize(lz4_cap, 0);
            match lz4_flex::block::compress_into(raw, &mut payload_buf) {
                Ok(n) if n > 0 && n <= max_comp_len => {
                    payload_buf.truncate(n);
                    (SPILL_FLAG_LZ4, n as u32)
                }
                _ => {
                    payload_buf.clear();
                    payload_buf.extend_from_slice(raw);
                    (SPILL_FLAG_RAW, raw_len)
                }
            }
        } else {
            payload_buf.extend_from_slice(raw);
            (SPILL_FLAG_RAW, raw_len)
        };

        let mut writer = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let frame_id = writer.next_frame_id;
        let disk_offset = writer.next_disk_offset;

        let mut header = SpillFrameHeader {
            magic_and_flags: [SPILL_MAGIC[0], SPILL_MAGIC[1], SPILL_MAGIC[2], flags],
            frame_id,
            raw_len,
            comp_len,
            aead_tag: [0u8; 16],
        };
        let aad = header.aad();
        let nonce = self.frame_nonce(frame_id);
        let tag = self
            .cipher
            .encrypt_inout_detached(&nonce, &aad, InOutBuf::from(payload_buf.as_mut_slice()))
            .map_err(|_| {
                io::Error::other("falha ao cifrar frame de spill com XChaCha20-Poly1305")
            })?;
        header.aead_tag.copy_from_slice(tag.as_slice());

        let header_bytes = header.encode();
        let mut frame_wire = Vec::with_capacity(SPILL_FRAME_HEADER_BYTES + payload_buf.len());
        frame_wire.extend_from_slice(&header_bytes);
        frame_wire.extend_from_slice(&payload_buf);

        write_all_at(&self.file, disk_offset, &frame_wire)?;

        let total_frame_bytes = frame_wire.len() as u64;
        writer.next_frame_id = frame_id.checked_add(1).ok_or_else(|| {
            io::Error::new(io::ErrorKind::FileTooLarge, "overflow de frame_id no spill")
        })?;
        writer.next_disk_offset = disk_offset.checked_add(total_frame_bytes).ok_or_else(|| {
            io::Error::new(io::ErrorKind::FileTooLarge, "overflow de offset no spill")
        })?;
        writer.raw_bytes = writer.raw_bytes.saturating_add(u64::from(raw_len));

        {
            let mut idx = self.index.write().unwrap_or_else(|e| e.into_inner());
            debug_assert_eq!(idx.len() as u64, frame_id);
            idx.push(SpillFrameMeta {
                disk_offset,
                raw_len,
                comp_len,
            });
        }

        // Limpa buffers temporários antes de liberar memória.
        zeroize_bytes(&mut payload_buf);
        drop(writer);

        Ok(SpillFrameRef { frame_id, raw_len })
    }

    /// Lê, autentica (`AEAD` + AAD) e decodifica o frame `frame_id` para dentro de `dst`.
    /// Retorna a quantidade de bytes brutos gravados em `dst`.
    pub fn read_frame_into(&self, frame_id: u64, dst: &mut Vec<u8>) -> io::Result<usize> {
        let meta = {
            let idx = self.index.read().unwrap_or_else(|e| e.into_inner());
            let slot = usize::try_from(frame_id)
                .ok()
                .and_then(|i| idx.get(i).copied());
            slot.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("frame_id {frame_id} inexistente no BackingStore"),
                )
            })?
        };

        let wire_len = SPILL_FRAME_HEADER_BYTES + meta.comp_len as usize;
        let mut wire = vec![0u8; wire_len];
        read_exact_at(&self.file, meta.disk_offset, &mut wire)?;

        let hdr_bytes: &[u8; SPILL_FRAME_HEADER_BYTES] = wire[..SPILL_FRAME_HEADER_BYTES]
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "cabeçalho truncado"))?;
        let header = SpillFrameHeader::decode(hdr_bytes)?;
        if header.frame_id != frame_id {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "frame_id divergente no cabeçalho: esperado {frame_id}, encontrado {}",
                    header.frame_id
                ),
            ));
        }
        if header.raw_len != meta.raw_len || header.comp_len != meta.comp_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "metadados de comprimento do cabeçalho divergentes do índice do spill",
            ));
        }

        let aad = header.aad();
        let nonce = self.frame_nonce(frame_id);
        let mut tag = Tag::default();
        tag.copy_from_slice(&header.aead_tag);

        let ciphertext = &mut wire[SPILL_FRAME_HEADER_BYTES..];
        self.cipher
            .decrypt_inout_detached(&nonce, &aad, InOutBuf::from(&mut *ciphertext), &tag)
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "falha de autenticação AEAD (XChaCha20-Poly1305) ao decifrar frame de spill",
                )
            })?;

        let raw_len = header.raw_len as usize;
        dst.clear();
        dst.resize(raw_len, 0);

        if header.flags() == SPILL_FLAG_RAW {
            dst.copy_from_slice(ciphertext);
        } else {
            let decompressed = lz4_flex::block::decompress_into(ciphertext, dst).map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("falha ao descomprimir frame LZ4 de spill: {e}"),
                )
            })?;
            if decompressed != raw_len {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "tamanho descomprimido divergente no spill: esperado {raw_len}, obtido {decompressed}"
                    ),
                ));
            }
        }

        zeroize_bytes(&mut wire);
        Ok(raw_len)
    }

    /// Lê, autentica e decodifica o frame `frame_id` diretamente em uma única
    /// alocação contígua `Arc<[u8]>`, pronta para inserção no `LruPageCache`.
    pub fn read_frame_arc(&self, frame_id: u64) -> io::Result<Arc<[u8]>> {
        let mut decoded = Vec::new();
        let _ = self.read_frame_into(frame_id, &mut decoded)?;
        Ok(Arc::from(decoded.into_boxed_slice()))
    }

    /// Lê apenas o cabeçalho (36 B) do frame `frame_id` em disco (útil para inspeção/testes).
    #[cfg(test)]
    pub(crate) fn read_raw_header(&self, frame_id: u64) -> io::Result<SpillFrameHeader> {
        let meta = {
            let idx = self.index.read().unwrap_or_else(|e| e.into_inner());
            idx.get(frame_id as usize)
                .copied()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "frame_id ausente"))?
        };
        let mut hdr = [0u8; SPILL_FRAME_HEADER_BYTES];
        read_exact_at(&self.file, meta.disk_offset, &mut hdr)?;
        SpillFrameHeader::decode(&hdr)
    }

    /// Adultera 1 byte diretamente no arquivo em disco para testar detecção AEAD.
    #[cfg(test)]
    pub(crate) fn tamper_disk_byte(
        &self,
        frame_id: u64,
        rel_offset: usize,
        mask: u8,
    ) -> io::Result<()> {
        let meta = {
            let idx = self.index.read().unwrap_or_else(|e| e.into_inner());
            idx.get(frame_id as usize)
                .copied()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "frame_id ausente"))?
        };
        let target_off = meta.disk_offset + rel_offset as u64;
        let mut b = [0u8; 1];
        read_exact_at(&self.file, target_off, &mut b)?;
        b[0] ^= mask;
        write_all_at(&self.file, target_off, &b)
    }

    #[inline]
    fn frame_nonce(&self, frame_id: u64) -> XNonce {
        let mut nonce = XNonce::default();
        nonce[0..16].copy_from_slice(&self.session_salt);
        nonce[16..24].copy_from_slice(&frame_id.to_le_bytes());
        nonce
    }
}

/// Descritor de uma peça UTF-8 já indexada em um fluxo gravado no [`BackingStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpillPieceTemplate {
    /// Deslocamento virtual contíguo dentro do [`SpillStreamReader`].
    pub virtual_offset: u64,
    /// Comprimento em bytes UTF-8 válidos (`<= SPILL_FRAME_SIZE_BYTES`).
    pub byte_len: u32,
    /// Sumário monoidal exato pré-calculado na gravação.
    pub summary: PieceSummary,
}

/// Leitor posicional imutável sobre uma sequência contígua de frames no [`BackingStore`].
///
/// Todos os frames exceto possivelmente o último possuem exatamente
/// [`SPILL_FRAME_SIZE_BYTES`] (64 KiB) bytes brutos, permitindo mapeamento em $O(1)$
/// entre deslocamento virtual da página no `LruPageCache` e `frame_id`.
#[derive(Debug)]
pub struct SpillStreamReader {
    store: Arc<BackingStore>,
    frames: Arc<[SpillFrameRef]>,
    total_bytes: u64,
}

impl SpillStreamReader {
    /// Cria um [`SpillStreamReader`] validando que todos os frames não finais têm 64 KiB.
    pub fn new(store: Arc<BackingStore>, frames: Arc<[SpillFrameRef]>) -> io::Result<Self> {
        let mut total_bytes = 0u64;
        for (i, f) in frames.iter().enumerate() {
            let is_last = i + 1 == frames.len();
            if f.raw_len == 0 || (f.raw_len as usize) > SPILL_FRAME_SIZE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("frame de spill com comprimento inválido: {}", f.raw_len),
                ));
            }
            if !is_last && (f.raw_len as usize) != SPILL_FRAME_SIZE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "apenas o último frame de um fluxo contínuo de spill pode ser menor que 64 KiB",
                ));
            }
            total_bytes = total_bytes.saturating_add(u64::from(f.raw_len));
        }

        Ok(Self {
            store,
            frames,
            total_bytes,
        })
    }

    /// Retorna referência ao [`BackingStore`] subjacente.
    #[inline]
    #[must_use]
    pub fn store(&self) -> &Arc<BackingStore> {
        &self.store
    }

    /// Retorna os descritores de frames pertencentes a este fluxo.
    #[inline]
    #[must_use]
    pub fn frames(&self) -> &[SpillFrameRef] {
        &self.frames
    }
}

impl PositionalReader for SpillStreamReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset >= self.total_bytes || buf.is_empty() {
            return Ok(0);
        }
        let frame_idx = (offset / SPILL_FRAME_SIZE_BYTES as u64) as usize;
        let in_frame = (offset % SPILL_FRAME_SIZE_BYTES as u64) as usize;
        let frame_ref = self.frames.get(frame_idx).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "frame de spill fora dos limites",
            )
        })?;

        let mut decoded = Vec::with_capacity(frame_ref.raw_len as usize);
        let raw_len = self
            .store
            .read_frame_into(frame_ref.frame_id, &mut decoded)?;
        if in_frame >= raw_len {
            return Ok(0);
        }
        let avail = (raw_len - in_frame).min(buf.len());
        buf[..avail].copy_from_slice(&decoded[in_frame..in_frame + avail]);
        Ok(avail)
    }

    fn byte_len(&self) -> io::Result<u64> {
        Ok(self.total_bytes)
    }

    fn spill_frame_at(&self, block_offset: u64) -> Option<(&BackingStore, u64)> {
        if !block_offset.is_multiple_of(SPILL_FRAME_SIZE_BYTES as u64) {
            return None;
        }
        let frame_idx = (block_offset / SPILL_FRAME_SIZE_BYTES as u64) as usize;
        self.frames
            .get(frame_idx)
            .map(|f| (self.store.as_ref(), f.frame_id))
    }

    fn is_spill_backed(&self) -> bool {
        true
    }
}

/// Fluxo UTF-8 gravado em frames cifrados no [`BackingStore`] com peças já indexadas.
#[derive(Debug)]
pub struct SpilledTextStream {
    /// Leitor posicional sobre os frames gravados.
    pub reader: Arc<SpillStreamReader>,
    /// Peças UTF-8/CRLF-seguras com [`PieceSummary`] pré-computado.
    pub pieces: Vec<SpillPieceTemplate>,
}

/// Grava um fluxo de fatias UTF-8 (`AsRef<str>`) no [`BackingStore`] em frames de
/// 64 KiB, particionando peças em fronteiras UTF-8 / não-`\r\n` e pré-calculando
/// [`PieceSummary`] em passagem única sem alocação contígua do texto inteiro.
pub fn write_str_chunks_to_spill<I, S>(
    store: &Arc<BackingStore>,
    chunks: I,
) -> io::Result<SpilledTextStream>
where
    I: IntoIterator<Item = io::Result<S>>,
    S: AsRef<str>,
{
    let mut frame_buf = Vec::with_capacity(SPILL_FRAME_SIZE_BYTES);
    let mut frames = Vec::new();
    let mut pieces = Vec::new();

    let mut virtual_offset = 0u64;
    let mut piece_buf = Vec::with_capacity(SPILL_FRAME_SIZE_BYTES);

    for chunk_res in chunks {
        let chunk = chunk_res?;
        let s = chunk.as_ref();
        if s.is_empty() {
            continue;
        }
        let mut bytes = s.as_bytes();
        while !bytes.is_empty() {
            // 1. Alimenta `frame_buf` até 64 KiB e despeja frames completos no BackingStore.
            let frame_space = SPILL_FRAME_SIZE_BYTES - frame_buf.len();
            let take_frame = bytes.len().min(frame_space);
            frame_buf.extend_from_slice(&bytes[..take_frame]);

            if frame_buf.len() == SPILL_FRAME_SIZE_BYTES {
                frames.push(store.append_frame(&frame_buf)?);
                frame_buf.clear();
            }

            // 2. Alimenta `piece_buf` em peças <= 64 KiB respeitando UTF-8 e não dividindo `\r\n`.
            let mut piece_slice = &bytes[..take_frame];
            while !piece_slice.is_empty() {
                let piece_space = SPILL_FRAME_SIZE_BYTES - piece_buf.len();
                let take_piece = piece_slice.len().min(piece_space);
                piece_buf.extend_from_slice(&piece_slice[..take_piece]);
                piece_slice = &piece_slice[take_piece..];

                if piece_buf.len() == SPILL_FRAME_SIZE_BYTES {
                    let cut = find_safe_piece_cut(&piece_buf);
                    let emitted_str = core::str::from_utf8(&piece_buf[..cut]).map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("UTF-8 inválido no spill: {e}"),
                        )
                    })?;
                    let summary = PieceSummary::from_str_slice(emitted_str);
                    pieces.push(SpillPieceTemplate {
                        virtual_offset,
                        byte_len: cut as u32,
                        summary,
                    });
                    virtual_offset += cut as u64;
                    piece_buf.drain(..cut);
                }
            }

            bytes = &bytes[take_frame..];
        }
    }

    if !frame_buf.is_empty() {
        frames.push(store.append_frame(&frame_buf)?);
    }
    if !piece_buf.is_empty() {
        let tail_str = core::str::from_utf8(&piece_buf).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("UTF-8 inválido no spill: {e}"),
            )
        })?;
        let summary = PieceSummary::from_str_slice(tail_str);
        pieces.push(SpillPieceTemplate {
            virtual_offset,
            byte_len: piece_buf.len() as u32,
            summary,
        });
    }

    let reader = Arc::new(SpillStreamReader::new(
        Arc::clone(store),
        Arc::from(frames),
    )?);
    Ok(SpilledTextStream { reader, pieces })
}

fn find_safe_piece_cut(buf: &[u8]) -> usize {
    let mut cut = buf.len();
    while cut > 0 && (buf[cut - 1] & 0xC0) == 0x80 {
        cut -= 1;
    }
    // Se `buf[cut - 1]` é líder multibyte, recua para antes dele se `buf` terminou
    // antes do fim do caractere; como `buf` foi cortado em tamanho arbitrário,
    // verifica se `buf[..cut]` é UTF-8 válido ou recua até o último início de char.
    while cut > 0 && core::str::from_utf8(&buf[..cut]).is_err() {
        cut -= 1;
    }
    if cut > 1 && buf[cut - 1] == b'\r' {
        cut -= 1;
    }
    if cut == 0 {
        // Caso extremo (ex.: buffer menor que 4 bytes com char incompleto)
        buf.len()
    } else {
        cut
    }
}

/// Seleciona o diretório de spill garantindo que `is_tmpfs` retorne `false`.
///
/// Rejeita diretórios primários montados em `tmpfs` (RAM) e recorre ao fallback
/// persistente em disco, falhando fechado se nenhum diretório em disco estiver disponível.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn select_spill_dir_with<F>(
    primary: Option<PathBuf>,
    fallback: Option<PathBuf>,
    mut is_tmpfs: F,
) -> io::Result<PathBuf>
where
    F: FnMut(&Path) -> io::Result<bool>,
{
    if let Some(dir) = primary
        && matches!(is_tmpfs(&dir), Ok(false))
    {
        return Ok(dir);
    }

    if let Some(dir) = fallback {
        if !dir.exists() {
            std::fs::create_dir_all(&dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
            }
        }
        if matches!(is_tmpfs(&dir), Ok(false)) {
            return Ok(dir);
        }
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "diretório de spill {} está em tmpfs (RAM); gravação recusada",
                dir.display()
            ),
        ));
    }

    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "nenhum diretório em disco (não-tmpfs) disponível para spill",
    ))
}

#[cfg(any(target_os = "linux", test))]
#[allow(dead_code)]
fn xdg_cache_spill_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("koda").join("spill"));
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".cache").join("koda").join("spill"))
}

/// Cria um arquivo temporário anônimo/protegido pelo kernel sem expor texto em claro:
/// - **Linux:** valida `statfs` (`f_type != TMPFS_MAGIC`) e abre via `O_TMPFILE | O_RDWR` (`0o600`),
///   com fallback `O_CREAT | O_EXCL | O_RDWR` (`0o600`) + `unlink()`.
/// - **macOS / Unix:** `O_CREAT | O_EXCL | O_RDWR` (`0o600`) + `unlink()`.
/// - **Windows:** `CreateFileW` com `FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE` e `dwShareMode = 0`.
pub fn open_secure_temp_file() -> io::Result<File> {
    #[cfg(target_os = "linux")]
    {
        let dir = select_spill_dir_with(
            Some(std::env::temp_dir()),
            xdg_cache_spill_dir(),
            linux_is_tmpfs,
        )?;
        open_linux_temp_file(&dir)
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let dir = std::env::temp_dir();
        open_unix_unlinked_temp_file(&dir)
    }

    #[cfg(target_os = "windows")]
    {
        let dir = std::env::temp_dir();
        open_windows_delete_on_close_file(&dir).map(|(file, _)| file)
    }
}

#[cfg(target_os = "linux")]
fn linux_is_tmpfs(dir: &Path) -> io::Result<bool> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "caminho contém byte NUL interior",
        )
    })?;
    let mut stat = core::mem::MaybeUninit::<libc::statfs>::zeroed();
    // SAFETY: `c_path` é uma string C terminada em NUL válida e `stat` aponta
    // para uma struct `libc::statfs` zerada gravável na pilha.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `statfs` retornou `0`, portanto toda a struct `stat` foi inicializada pelo kernel.
    let stat = unsafe { stat.assume_init() };
    Ok((stat.f_type as u64) == LINUX_TMPFS_MAGIC)
}

#[cfg(target_os = "linux")]
fn open_linux_temp_file(dir: &Path) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    let c_dir = CString::new(dir.as_os_str().as_bytes()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "caminho contém byte NUL interior",
        )
    })?;
    // SAFETY: `c_dir` é uma string C válida terminada em NUL; `O_TMPFILE | O_RDWR | O_CLOEXEC`
    // cria um inode anônimo sem entrada no diretório e com modo estrito `0o600`.
    let fd = unsafe {
        libc::open(
            c_dir.as_ptr(),
            libc::O_TMPFILE | libc::O_RDWR | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    if fd >= 0 {
        // SAFETY: `fd >= 0` é um descritor recém-aberto exclusivo retornado por `open`.
        return Ok(unsafe { File::from_raw_fd(fd) });
    }

    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EOPNOTSUPP | libc::EISDIR | libc::EINVAL | libc::ENOENT) => {
            open_unix_unlinked_temp_file(dir)
        }
        _ => Err(err),
    }
}

#[cfg(unix)]
fn open_unix_unlinked_temp_file(dir: &Path) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::FromRawFd;

    let pid = std::process::id();
    for _ in 0..32 {
        let rand_suffix = Array::<u8, U16>::generate();
        let hex = encode_hex(rand_suffix.as_slice());
        let candidate = dir.join(format!("koda-spill-{pid}-{hex}.tmp"));
        let c_path = CString::new(candidate.as_os_str().as_bytes()).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "caminho contém byte NUL interior",
            )
        })?;
        // SAFETY: `c_path` é string C válida; `O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC`
        // garante criação atômica exclusiva com permissões `0o600`.
        let fd = unsafe {
            libc::open(
                c_path.as_ptr(),
                libc::O_CREAT | libc::O_EXCL | libc::O_RDWR | libc::O_CLOEXEC,
                0o600 as libc::c_uint,
            )
        };
        if fd >= 0 {
            // SAFETY: `c_path` acabou de ser criado por este processo e é imediatamente
            // desvinculado; o kernel mantém o inode vivo apenas enquanto `fd` permanecer aberto.
            let _ = unsafe { libc::unlink(c_path.as_ptr()) };
            // SAFETY: `fd >= 0` é um descritor recém-aberto de propriedade exclusiva.
            return Ok(unsafe { File::from_raw_fd(fd) });
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(err);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "falha ao criar arquivo temporário exclusivo para spill",
    ))
}

#[cfg(target_os = "windows")]
fn open_windows_delete_on_close_file(dir: &Path) -> io::Result<(File, PathBuf)> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{
        ERROR_FILE_EXISTS, GENERIC_READ, GENERIC_WRITE, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_TEMPORARY, FILE_FLAG_DELETE_ON_CLOSE,
    };

    let pid = std::process::id();
    for _ in 0..32 {
        let rand_suffix = Array::<u8, U16>::generate();
        let hex = encode_hex(rand_suffix.as_slice());
        let candidate = dir.join(format!("koda-spill-{pid}-{hex}.tmp"));
        let mut wide: Vec<u16> = candidate.as_os_str().encode_wide().collect();
        wide.push(0);

        // SAFETY: `wide` é um caminho UTF-16 terminado em NUL válido; `CreateFileW`
        // cria arquivo exclusivo (`dwShareMode = 0`, `CREATE_NEW`) marcado com
        // `FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE` para eliminação pelo kernel.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                core::ptr::null(),
                CREATE_NEW,
                FILE_ATTRIBUTE_TEMPORARY | FILE_FLAG_DELETE_ON_CLOSE,
                core::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            // SAFETY: `handle` é um `HANDLE` válido recém-criado por `CreateFileW`
            // cuja posse é transferida integralmente para `std::fs::File`.
            let file = unsafe { File::from_raw_handle(handle as RawHandle) };
            return Ok((file, candidate));
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(ERROR_FILE_EXISTS as i32) {
            return Err(err);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "falha ao criar arquivo temporário exclusivo para spill no Windows",
    ))
}

/// Duplica um descritor de arquivo do Windows via `DuplicateHandle` (útil quando
/// `dwShareMode = 0` exige compartilhar o mesmo handle aberto entre workers).
#[cfg(target_os = "windows")]
pub fn duplicate_windows_file_handle(file: &File) -> io::Result<File> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use windows_sys::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;

    let mut dup_handle: HANDLE = core::ptr::null_mut();
    // SAFETY: `GetCurrentProcess()` retorna pseudo-handle válido do processo atual;
    // `file.as_raw_handle()` é um handle de arquivo vivo emprestado durante a chamada;
    // `dup_handle` aponta para variável gravável válida na pilha.
    let ok = unsafe {
        let cur_proc = GetCurrentProcess();
        DuplicateHandle(
            cur_proc,
            file.as_raw_handle() as HANDLE,
            cur_proc,
            &mut dup_handle,
            0,
            0,
            DUPLICATE_SAME_ACCESS,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `DuplicateHandle` retornou não-zero e gravou um novo `HANDLE` válido em `dup_handle`.
    Ok(unsafe { File::from_raw_handle(dup_handle as RawHandle) })
}

#[cfg(any(unix, target_os = "windows"))]
fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0F) as usize] as char);
    }
    out
}

fn write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let res = {
            use std::os::unix::fs::FileExt;
            file.write_at(buf, offset)
        };
        #[cfg(windows)]
        let res = {
            use std::os::windows::fs::FileExt;
            file.seek_write(buf, offset)
        };

        match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "falha ao gravar bytes no arquivo de spill",
                ));
            }
            Ok(n) => {
                offset = offset.saturating_add(n as u64);
                buf = &buf[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_exact_at(file: &File, mut offset: u64, mut buf: &mut [u8]) -> io::Result<()> {
    while !buf.is_empty() {
        #[cfg(unix)]
        let res = {
            use std::os::unix::fs::FileExt;
            file.read_at(buf, offset)
        };
        #[cfg(windows)]
        let res = {
            use std::os::windows::fs::FileExt;
            file.seek_read(buf, offset)
        };

        match res {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "arquivo de spill truncado externamente",
                ));
            }
            Ok(n) => {
                offset = offset.saturating_add(n as u64);
                buf = &mut buf[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Zera memória sensível em RAM evitando otimização morta (*dead store elimination*).
#[inline]
fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` é uma referência mutável válida e alinhada para um `u8` vivo.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pseudo_random_bytes(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..len {
            // SplitMix64 passo por passo para gerar alta entropia incompressível.
            x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = x;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^= z >> 31;
            out.push((z >> 24) as u8);
        }
        out
    }

    #[test]
    fn roundtrip_lz4_compressible_and_raw_early_abort() {
        let store = BackingStore::new().expect("BackingStore::new");

        // 1. Payload altamente compressível (64 KiB) -> deve usar LZ4 e comprimir bem.
        let compressible = "linha repetida para compressao lz4 no spill 🦀\n".repeat(2000);
        let comp_slice = &compressible.as_bytes()[..SPILL_FRAME_SIZE_BYTES];
        let f_lz4 = store.append_frame(comp_slice).expect("append lz4");
        assert_eq!(f_lz4.raw_len as usize, SPILL_FRAME_SIZE_BYTES);

        let hdr_lz4 = store.read_raw_header(f_lz4.frame_id).expect("hdr lz4");
        assert_eq!(hdr_lz4.flags(), SPILL_FLAG_LZ4);
        assert!(
            (hdr_lz4.comp_len as usize) <= (SPILL_FRAME_SIZE_BYTES * 7) / 8,
            "LZ4 excedeu 87.5%: {}",
            hdr_lz4.comp_len
        );

        let mut decoded = Vec::new();
        let n = store
            .read_frame_into(f_lz4.frame_id, &mut decoded)
            .expect("decode lz4");
        assert_eq!(n, SPILL_FRAME_SIZE_BYTES);
        assert_eq!(decoded.as_slice(), comp_slice);

        // 2. Payload incompressível (alta entropia) -> deve disparar early abort para RAW.
        let incompressible = pseudo_random_bytes(32 * 1024);
        let f_raw = store.append_frame(&incompressible).expect("append raw");
        assert_eq!(f_raw.raw_len as usize, incompressible.len());

        let hdr_raw = store.read_raw_header(f_raw.frame_id).expect("hdr raw");
        assert_eq!(hdr_raw.flags(), SPILL_FLAG_RAW);
        assert_eq!(hdr_raw.comp_len, hdr_raw.raw_len);

        let n2 = store
            .read_frame_into(f_raw.frame_id, &mut decoded)
            .expect("decode raw");
        assert_eq!(n2, incompressible.len());
        assert_eq!(decoded.as_slice(), incompressible.as_slice());
    }

    #[test]
    fn aead_rejects_tampered_header_tag_and_payload() {
        let store = BackingStore::new().expect("BackingStore::new");
        let data = b"segredo criptografado em memoria efemera para o spill AEAD!".repeat(100);
        let f0 = store.append_frame(&data).expect("append f0");
        let f1 = store.append_frame(&data).expect("append f1");
        assert_eq!(f0.frame_id, 0);
        assert_eq!(f1.frame_id, 1);

        let mut out = Vec::new();
        // 1. Adulteração no payload cifrado (após cabeçalho de 36 B) -> falha AEAD.
        store
            .tamper_disk_byte(0, SPILL_FRAME_HEADER_BYTES + 5, 0x01)
            .expect("tamper payload");
        let err_payload = store.read_frame_into(0, &mut out).unwrap_err();
        assert_eq!(err_payload.kind(), io::ErrorKind::InvalidData);

        // Reverte e confirma que volta a funcionar.
        store
            .tamper_disk_byte(0, SPILL_FRAME_HEADER_BYTES + 5, 0x01)
            .expect("revert payload");
        store
            .read_frame_into(0, &mut out)
            .expect("valid after revert");
        assert_eq!(out.as_slice(), data.as_slice());

        // 2. Adulteração na tag AEAD (bytes 20..36) -> falha AEAD.
        store.tamper_disk_byte(0, 24, 0x80).expect("tamper tag");
        let err_tag = store.read_frame_into(0, &mut out).unwrap_err();
        assert_eq!(err_tag.kind(), io::ErrorKind::InvalidData);
        store.tamper_disk_byte(0, 24, 0x80).expect("revert tag");

        // 3. Adulteração no frame_id do cabeçalho (AAD) -> falha validação/AEAD.
        store.tamper_disk_byte(1, 4, 0x01).expect("tamper frame_id");
        let err_hdr = store.read_frame_into(1, &mut out).unwrap_err();
        assert_eq!(err_hdr.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn anti_tmpfs_selector_rejects_tmpfs_and_fails_closed() {
        let tmp = PathBuf::from("/tmp");
        let cache = std::env::temp_dir().join("koda_anti_tmpfs_test_fallback");

        // Primário em tmpfs -> seleciona fallback em disco real.
        let chosen = select_spill_dir_with(Some(tmp.clone()), Some(cache.clone()), |p| {
            Ok(p == tmp.as_path())
        })
        .expect("deve selecionar fallback fora de tmpfs");
        assert_eq!(chosen, cache);
        let _ = std::fs::remove_dir_all(&cache);

        // Todos os diretórios em tmpfs -> falha fechado (nunca despeja em RAM).
        let err = select_spill_dir_with(Some(tmp), Some(cache), |_| Ok(true)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);

        #[cfg(target_os = "linux")]
        {
            let shm = Path::new("/dev/shm");
            if shm.exists() {
                assert!(
                    linux_is_tmpfs(shm).expect("statfs /dev/shm"),
                    "/dev/shm deve ser detectado como tmpfs via statfs"
                );
            }
        }
    }

    #[test]
    fn kernel_deletes_secure_temp_file_on_drop_and_enforces_isolation() {
        #[cfg(target_os = "windows")]
        {
            let dir = std::env::temp_dir();
            let (file, path) = open_windows_delete_on_close_file(&dir).expect("CreateFileW");
            assert!(
                path.exists(),
                "arquivo DELETE_ON_CLOSE existe enquanto handle aberto"
            );
            // `dwShareMode = 0` bloqueia abertura externa concorrente.
            assert!(
                File::open(&path).is_err(),
                "dwShareMode = 0 deve impedir acesso concorrente externo"
            );
            // `DuplicateHandle` funciona sobre o mesmo handle exclusivo.
            let dup = duplicate_windows_file_handle(&file).expect("DuplicateHandle");
            let store = BackingStore::from_file(file).expect("BackingStore::from_file");
            let f = store
                .append_frame(b"teste kernel delete on close")
                .expect("append");
            let decoded = store.read_frame_arc(f.frame_id).expect("read");
            assert_eq!(&*decoded, b"teste kernel delete on close");

            drop(store);
            assert!(path.exists(), "handle duplicado ainda mantém arquivo vivo");
            drop(dup);
            assert!(
                !path.exists(),
                "arquivo deve desaparecer imediatamente após último CloseHandle"
            );
        }

        #[cfg(unix)]
        {
            let store = BackingStore::new().expect("BackingStore::new");
            let f = store
                .append_frame(b"unix O_TMPFILE / unlinked fd")
                .expect("append");
            let decoded = store.read_frame_arc(f.frame_id).expect("read");
            assert_eq!(&*decoded, b"unix O_TMPFILE / unlinked fd");
        }
    }

    #[test]
    fn write_str_chunks_to_spill_preserves_utf8_and_crlf_across_64k_boundaries() {
        let store = Arc::new(BackingStore::new().expect("BackingStore::new"));
        let mut s = String::with_capacity(200_000);
        s.push_str(&"a".repeat(65_534));
        s.push('😀');
        let rem1 = 131_071 - s.len();
        s.push_str(&"b".repeat(rem1));
        s.push_str("\r\n");
        s.push_str(&"olá 🦀 mundo\r\n".repeat(4_500));

        let mut utf8_chunks = Vec::new();
        let mut off = 0usize;
        while off < s.len() {
            let mut end = (off + 4096).min(s.len());
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            utf8_chunks.push(Ok(&s[off..end]));
            off = end;
        }
        let stream = write_str_chunks_to_spill(&store, utf8_chunks).expect("write spill stream");
        assert_eq!(stream.reader.byte_len().unwrap(), s.len() as u64);

        let mut reconstructed = Vec::new();
        let mut prev_ended_cr = false;
        let mut expected_off = 0u64;
        for p in &stream.pieces {
            assert_eq!(p.virtual_offset, expected_off);
            let mut buf = vec![0u8; p.byte_len as usize];
            stream
                .reader
                .read_exact_at(p.virtual_offset, &mut buf)
                .expect("read piece");
            let piece_str = core::str::from_utf8(&buf).expect("valid utf8 piece");
            assert!(!(prev_ended_cr && piece_str.starts_with('\n')));
            assert_eq!(PieceSummary::from_str_slice(piece_str), p.summary);
            prev_ended_cr = piece_str.ends_with('\r');
            reconstructed.extend_from_slice(&buf);
            expected_off += u64::from(p.byte_len);
        }
        assert_eq!(reconstructed, s.as_bytes());
    }
}
