//! Sinalizadores de invalidação (`DirtyFlags`) para coalescência de quadros.
//!
//! Acumula invalidações de layout, cena, superfície e cursor ao longo de uma
//! rajada de eventos para emitir no máximo um redraw em `about_to_wait()`.
