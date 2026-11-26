//! Concorrência síncrona de disco e monitoramento de arquivos.
//!
//! Executa leitura/salvamento em segundo plano via `std::thread`, canais e
//! `BufferSnapshot` (`Arc`), além de vigiar o diretório pai via `notify` com
//! *debounce* explícito para resiliência a *atomic saves*.
