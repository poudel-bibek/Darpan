//! OS-agnostic Darpan v1 client core (`PROTOCOL.md`).
//!
//! Zero Win32 dependencies: compiles and tests natively on Linux, macOS, and Windows.

pub mod annexb;
pub mod audio;
pub mod auth;
pub mod client;
pub mod clock;
pub mod display;
pub mod files;
pub mod input;
pub mod protocol;
pub mod update;

pub const DARPAN_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PROTO_VERSION: u32 = 1;
