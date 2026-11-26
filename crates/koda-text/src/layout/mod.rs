//! Virtualização estritamente 2D e projeção de coordenadas visuais.
//!
//! Compõe `DisplayMap`, `TabMap`, `WrapMap` e `Viewport2D` sob o contrato de
//! medição injetável `TextMeasurer`, garantindo complexidade
//! `O(log N + W_viewport)` sem materialização horizontal ilimitada.
