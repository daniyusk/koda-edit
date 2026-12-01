# Investigação Empírica Nível 3 — Piso Base da GUI Windows (`koda-app` / `koda-render`)

- **Data da coleta:** 2026-12-01
- **Hardware / SO:** AMD Ryzen 7 5700G with Radeon Graphics (APU integrada, Driver `31.0.21925.1001`), Windows 11 (`10.0.26200`, 64-bit)
- **Perfil:** `--release` (`lto = "thin"`, `codegen-units = 1`, janela nativa `1280×800`)
- **Referência Headless (`koda-tui` com 30M linhas / `915,53 MiB` + terminal):** `PeakWorkingSetSize = 11,12 MiB`

---

## 1. Diagnóstico do Piso Base de `~135 MiB` no Windows DX12

A análise conjunta do código-fonte (`wgpu_backend.rs` + `wgpu-hal 30.0.2`) e das medições reais de processo (`WorkingSet64`, `PrivateMemorySize64`, `\GPU Process Memory`, `Process.Modules` e `wgpu::Device::generate_allocator_report()`) isolou com precisão os 3 responsáveis pelo piso de `~135 MiB`:

1. **Heap de `1.000.000` descritores no DX12 (`-61,0 MiB` GPU Dedicated / `-88,9 MiB` Private Bytes eliminados):**
   - `wgpu::Limits::downlevel_defaults()` fixava `max_non_sampler_bindings = 1_000_000`.
   - Em `wgpu-hal 30.0.2` (`dx12/device.rs:119,175`), esse limite era repassado diretamente para `ID3D12Device::CreateDescriptorHeap(CBV_SRV_UAV, 1_000_000, SHADER_VISIBLE)`, alocando ~61 MiB de GPU Dedicated e ~89 MiB de commit privado no driver AMD para um renderer de 2 draw calls que usa apenas **3 views**.
   - Limitar `max_non_sampler_bindings` para **`1_024`** reduziu o heap para ~32–64 KiB (mantendo > 250× de folga) e derrubou imediatamente o GPU Dedicated de **`67,30 MiB` → `6,30 MiB` (`-90,6%`)**.
2. **Sub-alocador `gpu-allocator` + pipeline subpixel:**
   - `wgpu-hal` impõe piso de `4 MiB` por bloco (`MemoryHints::Manual`), mantendo 3 blocos (`12 MiB` reservados) em DX12 e 2 blocos (`8 MiB` reservados) em Vulkan.
   - `glyph_subpixel_pipeline` passou a ser compilado sob demanda (evitando o 3º shader FXC em telas HiDPI `scale_factor != 1.0`).
3. **Piso estrutural dos drivers GPU Windows (`amdxc64.dll` / `amdvlk64.dll` + `d3dcompiler_47.dll` + `D3D12Core.dll`):**
   - Mesmo com o `wgpu` tunado, qualquer backend DX12/Vulkan carrega dezenas de MiB do driver UMD do fabricante (`amdxc64.dll`: `69,85 MiB`; `d3dcompiler_47.dll`: `4,50 MiB`; `D3D12Core.dll`: `3,32 MiB`; `GPU_Shared`: `27,40 MiB`), criando um piso irredutível de **`~80–105 MiB`** de Working Set (`~57–84 MiB` Private).
   - O novo backend 2D puro em CPU (`SoftwareCanvas` 100% safe em `koda-render` + `Win32SoftwareBackend` via `StretchDIBits` em `koda-app`, **zero novos crates**) elimina integralmente o carregamento das DLLs DX12/Vulkan/FXC, derrubando o processo para **`37,37 MiB` Working Set / `11,86 MiB` Private Bytes** e cold-start em **`61,5–68,9 ms`**.

---

## 2. Tabela Empírica Comparativa (`--release`, Janela `1280×800`)

### 2.1. Documento Vazio (`[untitled]`, `0 B`)

| Backend | Working Set | Private Bytes | GPU Dedicated | GPU Shared | `wgpu` Alloc / Reserved (`blocos`) | 1º Frame (`first_frame_ms`) | Módulos DLL Carregados |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **DX12 Baseline** *(antes, `1M` descritores)* | `135,32 MiB` | `173,20 MiB` | `67,30 MiB` | `27,40 MiB` | — | `387,8 ms` | `75` (`199,25 MiB`) |
| **DX12 Tunado** *(`1024` descritores + lazy)* | **`105,19 MiB`** (`−22,3%`) | **`84,28 MiB`** (`−51,3%`) | **`6,30 MiB`** (`−90,6%`) | `27,40 MiB` | `7,69 / 12,00 MiB` (`3`) | `388,8 ms` | `75` (`199,27 MiB`) |
| **`wgpu` Vulkan** *(`--features wgpu-vulkan`)* | **`94,43 MiB`** (`−30,2%`) | **`64,18 MiB`** (`−62,9%`) | `15,20 MiB` | `25,26 MiB` | `0,88 / 8,00 MiB` (`2`) | `407,6 ms` | `78` (`285,92 MiB`) |
| **Software 2D** *(`--backend software`, GDI)* | **`37,37 MiB`** (`−72,4%`) | **`11,86 MiB`** (`−93,2%`) | **`0,00 MiB`** | **`0,00 MiB`** | N/A (`3,91 MiB` FB + `256 KiB` atlas) | **`68,9 ms`** (`5,6×` mais rápido) | **`62`** (`119,11 MiB`) |

### 2.2. Arquivo Real (`crates/koda-core/src/editor.rs` com Syntax Highlighting Rust + Sidebar)

| Backend | Working Set | Private Bytes | GPU Dedicated | GPU Shared | `wgpu` Alloc / Reserved (`blocos`) | 1º Frame (`first_frame_ms`) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| **DX12 Tunado** (`--backend dx12`) | `105,46 MiB` | `82,09 MiB` | `6,30 MiB` | `27,40 MiB` | `7,38 / 12,00 MiB` (`3`) | `385,1 ms` |
| **`wgpu` Vulkan** (`--backend vulkan`) | `80,59 MiB` | `56,68 MiB` | `15,20 MiB` | `25,26 MiB` | `0,88 / 8,00 MiB` (`2`) | `265,4 ms` |
| **Software 2D** (`--backend software`) | **`37,48 MiB`** | **`11,95 MiB`** | **`0,00 MiB`** | **`0,00 MiB`** | N/A | **`61,5 ms`** |

---

## 3. Quebra das Principais DLLs por Backend (`Process.Modules`)

- **DX12 (`auto` / `--backend dx12`):** `amdxc64.dll` (`69,85 MiB`), `koda.exe` (`24,50 MiB`), `windows.storage.dll` (`8,75 MiB`), `shell32.dll` (`7,69 MiB`), `D3D10Warp.dll` (`5,69 MiB`), `d3dcompiler_47.dll` (`4,50 MiB`), `D3D12Core.dll` (`3,32 MiB`), `dwrite.dll` (`2,42 MiB`).
- **Vulkan (`--features wgpu-vulkan --backend vulkan`):** `amdvlk64.dll` (`91,95 MiB`), `atio6axx.dll` (`68,87 MiB`), `koda.exe` (`25,37 MiB`), sem `d3dcompiler_47.dll` nem `D3D12Core.dll` (menos páginas privadas sujas que DX12 apesar do tamanho virtual maior das imagens AMD).
- **Software 2D (`--backend software`):** `koda.exe` (`24,50 MiB`), DLLs padrão do shell Win32 (`windows.storage.dll`, `shell32.dll`, `dwrite.dll`). **Zero** `amdxc64.dll`, **zero** `amdvlk64.dll`, **zero** `D3D12Core.dll`, **zero** `d3dcompiler_47.dll`.

---

## 4. Reprodução

```powershell
# Build padrão (DX12 Tunado + Software 2D, sem ash/Vulkan)
cargo build --release -p koda-app

# DX12 Tunado (padrão)
.\target\release\koda.exe --metrics --backend dx12 crates\koda-core\src\editor.rs

# Software 2D ultra-leve (~37 MiB WS / ~12 MiB Private, 0 MiB GPU, ~62 ms cold-start)
.\target\release\koda.exe --metrics --backend software crates\koda-core\src\editor.rs

# Vulkan opt-in
cargo build --release -p koda-app --features wgpu-vulkan
.\target\release\koda.exe --metrics --backend vulkan crates\koda-core\src\editor.rs
```
