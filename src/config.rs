//! User settings, stored in `%LOCALAPPDATA%\NearDisk\config.toml`.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fs, path::PathBuf};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// The network folder, such as `\\nas\share`.
    pub share: String,
    /// The drive letter, such as `N`.
    pub letter: char,
    /// The drive's name in Explorer.
    pub label: String,
    /// How much file contents to keep on this PC, in GB. 0 keeps nothing.
    pub cache: u32,
    /// Makes thumbnails for the whole drive in the background, and keeps them on this PC.
    pub thumbnails: bool,
    /// Renames and deletes files over a connection of its own instead of through Windows.
    pub direct: bool,
    pub enabled: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            share: String::new(),
            letter: 'N',
            label: "NAS".into(),
            cache: 20,
            thumbnails: false,
            direct: true,
            enabled: true,
        }
    }
}

/// `NEARDISK_DATA` overrides the location, for development.
pub fn data_dir() -> PathBuf {
    std::env::var_os("NEARDISK_DATA").map_or_else(
        || PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("NearDisk"),
        PathBuf::from,
    )
}

/// Holds everything that can be fetched again. The name is easy to recognize for a backup
/// program that should skip it.
pub fn cache_dir() -> PathBuf {
    data_dir().join("NearDiskCache")
}

pub fn path() -> PathBuf {
    data_dir().join("config.toml")
}

impl Config {
    pub fn load() -> Result<Self> {
        let text = fs::read_to_string(path()).context("read settings")?;
        toml::from_str::<Self>(&text)
            .context("settings file is not valid")?
            .checked()
    }

    pub fn save(&self) -> Result<()> {
        fs::create_dir_all(data_dir())?;
        let temporary = path().with_extension("tmp");
        fs::write(&temporary, toml::to_string_pretty(self)?)?;
        fs::rename(&temporary, path()).context("save settings")
    }

    /// Normalizes the settings, or says in plain words what is wrong.
    pub fn checked(mut self) -> Result<Self> {
        self.share = self.share.trim().trim_end_matches('\\').replace('/', "\\");
        let parts: Vec<&str> = self
            .share
            .strip_prefix(r"\\")
            .map_or(vec![], |rest| rest.split('\\').collect());
        ensure!(
            parts.len() >= 2
                && parts
                    .iter()
                    .all(|p| !p.is_empty() && !matches!(*p, "." | ".." | "?")),
            r"Enter the network folder like \\nas\share"
        );
        self.letter = self.letter.to_ascii_uppercase();
        ensure!(
            ('D'..='Z').contains(&self.letter),
            "Pick a drive letter from D to Z"
        );
        self.label = self.label.trim().to_string();
        ensure!(!self.label.is_empty(), "Give the drive a name");
        ensure!(
            self.label.encode_utf16().count() <= 32,
            "The drive name can be at most 32 characters"
        );
        ensure!(
            !self
                .label
                .contains(|c: char| c.is_control() || r#"*?/\|,;:+=<>[]""#.contains(c)),
            "The drive name contains a character Windows doesn't allow"
        );
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(share: &str, letter: char, label: &str) -> Result<Config> {
        Config {
            share: share.into(),
            letter,
            label: label.into(),
            ..Config::default()
        }
        .checked()
    }

    #[test]
    fn normalizes_what_people_type() {
        let config = with(r" //nas/media/films\ ", 'n', " Films ").unwrap();
        assert_eq!(config.share, r"\\nas\media\films");
        assert_eq!((config.letter, config.label.as_str()), ('N', "Films"));
    }

    #[test]
    fn rejects_what_cannot_work() {
        for share in [
            "",
            "nas",
            r"\\nas",
            r"\\nas\",
            r"C:\folder",
            r"\\nas\..\x",
            r"\\?\UNC\a",
        ] {
            assert!(with(share, 'N', "NAS").is_err(), "{share}");
        }
        assert!(with(r"\\nas\x", 'C', "NAS").is_err());
        assert!(with(r"\\nas\x", 'N', "a:b").is_err());
        assert!(with(r"\\nas\x", 'N', "").is_err());
    }
}
