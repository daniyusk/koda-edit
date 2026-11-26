//! Tradução de entrada de teclado, mouse e composição IME.
//!
//! Extrai texto digitado exclusivamente de `KeyEvent::text` em conjunto com
//! `WindowEvent::Ime`, garantindo suporte integral a *dead keys* (ABNT2 /
//! US-Intl) e métodos de entrada do sistema operacional.
