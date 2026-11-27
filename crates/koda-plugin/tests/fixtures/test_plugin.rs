//! Módulo WebAssembly real (`wasm32-unknown-unknown`, `#![no_std]`) utilizado
//! pela suíte de testes de integração e contenção da Etapa 5.3 (`wasm_integration.rs`).

#![no_std]

use core::arch::wasm32;
use core::panic::PanicInfo;
use core::ptr::addr_of_mut;

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    wasm32::unreachable()
}

#[link(wasm_import_module = "koda_env")]
unsafe extern "C" {
    fn doc_summary(out_ptr: i32) -> i32;
    fn read_range(start_byte: i64, max_bytes: i32, dst_ptr: i32) -> i32;
    fn read_selections(dst_ptr: i32, dst_cap_bytes: i32) -> i32;
    fn push_edit(start_byte: i64, end_byte: i64, text_ptr: i32, text_len: i32) -> i32;
    fn push_mark(
        start_byte: i64,
        end_byte: i64,
        kind: i32,
        color_rgba: i32,
        bias_flags: i32,
        msg_ptr: i32,
        msg_len: i32,
    ) -> i32;
    fn fs_read(path_ptr: i32, path_len: i32, dst_ptr: i32, dst_cap: i32) -> i32;
    fn exec_cmd(
        cmd_ptr: i32,
        cmd_len: i32,
        args_ptr: i32,
        args_len: i32,
        out_ptr: i32,
        out_cap: i32,
    ) -> i32;
    fn set_response(msg_ptr: i32, msg_len: i32) -> i32;
}

/// Buffer reutilizável de 64 KiB em memória linear para leituras paginadas.
static mut IO_BUF: [u8; 65_536] = [0u8; 65_536];

fn read_u64_le(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
        bytes[offset + 4],
        bytes[offset + 5],
        bytes[offset + 6],
        bytes[offset + 7],
    ])
}

/// Comando benigno: lê o documento em fatias paginadas de 16 bytes, verifica seleções,
/// insere um cabeçalho via `push_edit`, anota ocorrências de `TODO` na `MarkTree` via
/// `push_mark` e define resposta via `set_response`.
#[unsafe(no_mangle)]
pub extern "C" fn cmd_paginated_edit_and_mark() -> i32 {
    let mut summary = [0u8; 32];
    let rc = unsafe { doc_summary(summary.as_mut_ptr() as i32) };
    if rc < 0 {
        return rc;
    }
    let doc_bytes = read_u64_le(&summary, 0);

    let mut sel_buf = [0u8; 64];
    let sel_count = unsafe { read_selections(sel_buf.as_mut_ptr() as i32, sel_buf.len() as i32) };
    if sel_count < 0 {
        return sel_count;
    }

    // Leitura paginada estrita (fatias de 16 bytes) para testar alinhamento UTF-8 e iteração.
    let mut offset: u64 = 0;
    let mut chunk = [0u8; 32];
    let mark_msg = b"found TODO";

    while offset < doc_bytes {
        let n = unsafe { read_range(offset as i64, 16, chunk.as_mut_ptr() as i32) };
        if n < 0 {
            return n;
        }
        if n == 0 {
            break;
        }
        let n_usize = n as usize;
        // Procura "TODO" dentro da fatia atual.
        if n_usize >= 4 {
            let mut i = 0usize;
            while i + 4 <= n_usize {
                if chunk[i] == b'T'
                    && chunk[i + 1] == b'O'
                    && chunk[i + 2] == b'D'
                    && chunk[i + 3] == b'O'
                {
                    let start = (offset + i as u64) as i64;
                    let end = start + 4;
                    let mrc = unsafe {
                        push_mark(
                            start,
                            end,
                            1,
                            0xFFAA_00FF_u32 as i32,
                            0b01, // start_bias = Right, end_bias = Left
                            mark_msg.as_ptr() as i32,
                            mark_msg.len() as i32,
                        )
                    };
                    if mrc < 0 {
                        return mrc;
                    }
                    i += 4;
                } else {
                    i += 1;
                }
            }
        }
        offset += n as u64;
    }

    let header = b"// plugin-checked\n";
    let erc = unsafe { push_edit(0, 0, header.as_ptr() as i32, header.len() as i32) };
    if erc < 0 {
        return erc;
    }

    let resp = b"paginated ok";
    unsafe { set_response(resp.as_ptr() as i32, resp.len() as i32) }
}

/// Plugin hostil 1: loop infinito (deve ser interrompido por `TrapCode::OutOfFuel`).
#[unsafe(no_mangle)]
pub extern "C" fn cmd_infinite_loop() -> i32 {
    let mut x: u64 = 0;
    loop {
        x = x.wrapping_add(1);
        core::hint::black_box(x);
    }
}

/// Plugin hostil 2: tenta crescer memória linear acima de `16 MiB` (`300 * 64 KiB = 19.2 MiB`),
/// barrado por `StoreLimits`.
#[unsafe(no_mangle)]
pub extern "C" fn cmd_oom_grow() -> i32 {
    let prev = wasm32::memory_grow(0, 300);
    if prev == usize::MAX { -1 } else { 0 }
}

/// Plugin hostil 3: tenta varrer 520 MiB em blocos de 64 KiB via `read_range`,
/// barrado por `ReadBudgetExceeded` em 4 MiB.
#[unsafe(no_mangle)]
pub extern "C" fn cmd_read_520mib() -> i32 {
    let mut summary = [0u8; 32];
    let rc = unsafe { doc_summary(summary.as_mut_ptr() as i32) };
    if rc < 0 {
        return rc;
    }
    let total = read_u64_le(&summary, 0);
    let buf_ptr = addr_of_mut!(IO_BUF) as *mut u8 as i32;
    let mut offset: u64 = 0;

    while offset < total {
        let n = unsafe { read_range(offset as i64, 65_536, buf_ptr) };
        if n < 0 {
            return n;
        }
        if n == 0 {
            break;
        }
        offset += n as u64;
    }
    0
}

/// Plugin hostil 4: tenta ler `.git/config` via `fs_read`, barrado pelo `CapabilityGuard`.
#[unsafe(no_mangle)]
pub extern "C" fn cmd_access_git_config() -> i32 {
    let path = b".git/config";
    let mut dst = [0u8; 256];
    unsafe {
        fs_read(
            path.as_ptr() as i32,
            path.len() as i32,
            dst.as_mut_ptr() as i32,
            dst.len() as i32,
        )
    }
}

/// Plugin hostil 5: tenta executar shell `cmd.exe` via `exec_cmd`, barrado pelo `CapabilityGuard`.
#[unsafe(no_mangle)]
pub extern "C" fn cmd_exec_shell() -> i32 {
    let cmd = b"cmd.exe";
    let args = b"/C\0echo\0pwned";
    let mut out = [0u8; 64];
    unsafe {
        exec_cmd(
            cmd.as_ptr() as i32,
            cmd.len() as i32,
            args.as_ptr() as i32,
            args.len() as i32,
            out.as_mut_ptr() as i32,
            out.len() as i32,
        )
    }
}

/// Plugin com pico legítimo de memória linear (> 4 MiB, <= 16 MiB) para verificar
/// reciclagem automática de `wasmi::Store` após o retorno.
#[unsafe(no_mangle)]
pub extern "C" fn cmd_memory_spike_recycle() -> i32 {
    // 80 páginas = 5 MiB (> limiar de 4 MiB de reciclagem, <= teto de 16 MiB).
    let prev = wasm32::memory_grow(0, 80);
    if prev == usize::MAX { -1 } else { 0 }
}
