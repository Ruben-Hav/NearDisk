//! What the background app is doing, shared with the settings window as a file.

use crate::config::cache_dir;
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    /// No settings yet.
    #[default]
    Setup,
    /// Turned off by the user.
    Off,
    Connecting,
    Ready,
    /// The drive is there, but the NAS cannot be reached.
    Offline,
    Error,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    pub state: State,
    pub message: String,
    pub letter: Option<char>,
    pub files: u64,
    pub folders: u64,
    /// Folders the index has not read yet.
    pub remaining: u64,
    pub bytes: u64,
    /// Bytes of file contents kept on this PC.
    pub cached: u64,
    /// Files that the NAS didn't get all of, because of a lost connection for example.
    pub incomplete: Vec<String>,
    /// Files that still need a thumbnail.
    pub thumbnails: u64,
    /// Bytes of finished thumbnails on this PC.
    pub kept: u64,
    pub total_space: u64,
    pub free_space: u64,
    /// Signing in once more would give NearDisk its own connection to the NAS.
    pub needs_sign_in: bool,
    /// The name of the NAS that only NearDisk uses, if there is one.
    pub own_name: Option<String>,
    /// Whether renaming and deleting goes over a direct connection right now.
    pub direct: bool,
    /// Seconds since 1970. An old value means the background app is not running.
    pub updated: u64,
}

/// In the folder that backup programs skip, because this changes all the time.
fn path() -> PathBuf {
    cache_dir().join("status.json")
}

impl Status {
    pub fn load() -> Option<Self> {
        serde_json::from_slice(&fs::read(path()).ok()?).ok()
    }

    pub fn save(&self) -> anyhow::Result<()> {
        fs::create_dir_all(cache_dir())?;
        let temporary = path().with_extension("tmp");
        fs::write(&temporary, serde_json::to_vec(self)?)?;
        Ok(fs::rename(temporary, path())?)
    }
}

pub fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Sizes the way Explorer shows them.
pub fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "bytes";
    for next in ["KB", "MB", "GB", "TB", "PB"] {
        if value < 1000.0 {
            break;
        }
        value /= 1024.0;
        unit = next;
    }
    if value < 10.0 && unit != "bytes" {
        format!("{value:.1} {unit}")
    } else {
        format!("{value:.0} {unit}")
    }
}
