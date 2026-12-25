//! Subimago's guest filesystem: a layered, content-addressed VFS and the 9P2000.L
//! server that exposes it to the guest. See docs/STORAGE.md.

pub mod check;
pub mod layer;
pub mod sha256;
pub mod template;
pub mod tree;

pub use layer::{hex, parse_hex, Digest, DirStore, Limits, Manifest, MemStore, Store};
pub use template::Params;
pub use tree::{Quota, TemplateFile, Vfs};
pub mod p9;
pub use p9::P9Server;
