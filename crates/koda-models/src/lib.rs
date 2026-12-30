//! Política local de modelos. Toda consulta de hardware, rede e disco pertence ao worker.
//! O núcleo do editor não depende deste crate.

mod hardware;
pub mod http;
mod registry;
mod storage;

pub use hardware::Hardware;
pub use registry::{Model, Profile, Registry};
pub use storage::{CachedModel, Download, Inventory, Storage};
