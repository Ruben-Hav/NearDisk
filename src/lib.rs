//! NearDisk: use a network share as a fast local drive.

pub mod cache;
pub mod config;
pub mod direct;
pub mod drive;
pub mod engine;
pub mod fetch;
pub mod helper;
pub mod index;
pub mod kept;
pub mod names;
pub mod nas;
pub mod order;
pub mod signin;
pub mod status;
pub mod thumbs;
pub mod tray;
pub mod watch;
pub mod win;
pub mod write;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Names shared between the background app and the settings window. A copy with its own data
/// folder gets its own names, so that it can run next to the installed one.
pub fn instance_name() -> String {
    std::env::var("NEARDISK_DATA").map_or(r"Local\NearDisk".into(), |folder| {
        let hash = xxhash_rust::xxh3::xxh3_64(folder.to_lowercase().as_bytes());
        format!(r"Local\NearDisk-{hash:x}")
    })
}

pub fn stop_name() -> String {
    instance_name() + "-Stop"
}
