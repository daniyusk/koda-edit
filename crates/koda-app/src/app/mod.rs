//! Ciclo de vida da aplicação desktop e integração do loop `winit`.
//!
//! Opera estritamente sob `ControlFlow::Wait` / `WaitUntil`, coalescendo
//! atualizações em `about_to_wait()` e bloqueando redraws em `Occluded(true)`.
