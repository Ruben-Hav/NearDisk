//! NearDisk: use a network share as a fast local drive.

pub mod config;
pub mod drive;
pub mod engine;
pub mod index;
pub mod nas;
pub mod signin;
pub mod status;
pub mod watch;
pub mod win;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Names shared between the background app and the settings window.
pub const INSTANCE: &str = r"Local\NearDisk";
pub const STOP: &str = r"Local\NearDisk-Stop";
