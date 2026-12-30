//! Finished thumbnails, kept on this PC.
//!
//! Windows throws its own away now and then, for example when it cleans up the disk. With these,
//! nobody has to read the photos and videos from the NAS once more.
//!
//! A thumbnail belongs to one version of a file, so an outdated one is never used. They are not
//! part of the index, because making them again takes hours. After a new index, a file gets its
//! thumbnail back if it is still the same version in the same place.

use crate::nas::Version;
use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};
use xxhash_rust::xxh3::xxh3_64;

const NAME: &str = "thumbnails.db";
const SCHEMA: i64 = 1;

pub struct Kept {
    folder: PathBuf,
    db: Mutex<Connection>,
}

/// Recognizes a file in another index: where it is below the share, and what is known about it.
pub fn place(path: &str, version: Version) -> i64 {
    let mut bytes = crate::index::fold(path).into_bytes();
    for number in [version.size, version.written, version.changed] {
        bytes.extend(number.to_le_bytes());
    }
    xxh3_64(&bytes) as i64
}

fn files(folder: &Path) -> [PathBuf; 3] {
    ["", "-wal", "-shm"].map(|end| folder.join(format!("{NAME}{end}")))
}

impl Kept {
    /// Opens the thumbnails in `folder`. `index` tells which index the file numbers are from.
    pub fn open(folder: &Path, index: i64) -> Result<Self> {
        Self::try_open(folder, index).or_else(|_| {
            // Damaged. Everything in it can be made again.
            Self::remove(folder);
            Self::try_open(folder, index)
        })
    }

    fn try_open(folder: &Path, index: i64) -> Result<Self> {
        fs::create_dir_all(folder)?;
        let mut db = Connection::open(folder.join(NAME)).context("open the thumbnails")?;
        db.busy_timeout(Duration::from_secs(10))?;
        db.set_transaction_behavior(TransactionBehavior::Immediate);
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-1024;
             PRAGMA journal_size_limit=8388608;
             CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value INTEGER NOT NULL) WITHOUT ROWID;",
        )?;
        let known = |key: &str| {
            let query = "SELECT value FROM meta WHERE key=?1";
            db.query_row(query, [key], |r| r.get::<_, i64>(0))
                .optional()
        };
        let (schema, last_index) = (known("schema")?, known("index")?);
        if schema != Some(SCHEMA) {
            db.execute_batch("DROP TABLE IF EXISTS pictures;")?;
        }
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS pictures(
               id INTEGER PRIMARY KEY, file INTEGER, tag INTEGER NOT NULL, place INTEGER NOT NULL,
               checksum INTEGER NOT NULL, data BLOB);
             CREATE UNIQUE INDEX IF NOT EXISTS pictures_file ON pictures(file);
             CREATE INDEX IF NOT EXISTS pictures_place ON pictures(place) WHERE file IS NULL;",
        )?;
        if last_index != Some(index) {
            // The numbers mean something else now.
            db.execute("UPDATE pictures SET file=NULL", [])?;
        }
        let set = "INSERT OR REPLACE INTO meta VALUES('schema',?1),('index',?2)";
        db.execute(set, [SCHEMA, index])?;
        Ok(Self {
            folder: folder.into(),
            db: Mutex::new(db),
        })
    }

    /// Gives back the room on the disk.
    pub fn remove(folder: &Path) {
        for file in files(folder) {
            let _ = fs::remove_file(file);
        }
    }

    /// What it takes on the disk.
    pub fn size(&self) -> u64 {
        let sizes = files(&self.folder).map(|file| fs::metadata(file).map_or(0, |f| f.len()));
        sizes.iter().sum()
    }

    /// The files that are done, with their version.
    pub fn done(&self) -> Result<HashMap<i64, i64>> {
        let db = self.db.lock().unwrap();
        let mut query =
            db.prepare_cached("SELECT file,tag FROM pictures WHERE file IS NOT NULL")?;
        let rows = query.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Whether there is a thumbnail of this version of a file.
    pub fn has(&self, file: i64, tag: i64) -> bool {
        let db = self.db.lock().unwrap();
        let query = "SELECT 1 FROM pictures WHERE file=?1 AND tag=?2 AND data IS NOT NULL";
        let found = db.prepare_cached(query);
        found.is_ok_and(|mut query| query.exists([file, tag]).unwrap_or(false))
    }

    /// The thumbnail of this version, if there is one.
    pub fn get(&self, file: i64, tag: i64) -> Option<Vec<u8>> {
        let db = self.db.lock().unwrap();
        let mut query = db
            .prepare_cached(
                "SELECT data,checksum FROM pictures WHERE file=?1 AND tag=?2 AND data IS NOT NULL",
            )
            .ok()?;
        let found: rusqlite::Result<(Vec<u8>, i64)> =
            query.query_row([file, tag], |r| Ok((r.get(0)?, r.get(1)?)));
        let (picture, checksum) = found.ok()?;
        (xxh3_64(&picture) as i64 == checksum).then_some(picture)
    }

    /// Keeps the thumbnail of a file, or remembers that this version has none.
    pub fn put(&self, file: i64, tag: i64, place: i64, picture: Option<&[u8]>) -> Result<()> {
        let checksum = xxh3_64(picture.unwrap_or_default()) as i64;
        let db = self.db.lock().unwrap();
        db.prepare_cached(
            "INSERT OR REPLACE INTO pictures(file,tag,place,checksum,data) VALUES(?1,?2,?3,?4,?5)",
        )?
        .execute(params![file, tag, place, checksum, picture])?;
        Ok(())
    }

    /// Whether this file already had a thumbnail before there was a new index.
    pub fn take_over(&self, file: i64, tag: i64, place: i64) -> Result<bool> {
        let db = self.db.lock().unwrap();
        let mut query = db.prepare_cached(
            "UPDATE OR REPLACE pictures SET file=?1,tag=?2 WHERE id=
               (SELECT id FROM pictures INDEXED BY pictures_place
                WHERE file IS NULL AND place=?3 LIMIT 1)",
        )?;
        Ok(query.execute([file, tag, place])? > 0)
    }

    /// Forgets files that are gone. Only call this when the index is complete and everything has
    /// been taken over.
    pub fn clean(&self, exists: impl Fn(i64) -> bool) -> Result<()> {
        let gone: Vec<i64> = self
            .done()?
            .into_keys()
            .filter(|file| !exists(*file))
            .collect();
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction()?;
        tx.execute("DELETE FROM pictures WHERE file IS NULL", [])?;
        for file in gone {
            tx.prepare_cached("DELETE FROM pictures WHERE file=?1")?
                .execute([file])?;
        }
        Ok(tx.commit()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let name = format!("neardisk-kept-{name}-{}", std::process::id());
        let folder = std::env::temp_dir().join(name);
        let _ = fs::remove_dir_all(&folder);
        folder
    }

    #[test]
    fn only_gives_back_the_same_version() {
        let folder = folder("version");
        let kept = Kept::open(&folder, 1).unwrap();
        kept.put(5, 10, 1, Some(b"old")).unwrap();
        kept.put(6, 10, 2, None).unwrap();
        assert_eq!(kept.get(5, 10).unwrap(), b"old");
        assert_eq!((kept.get(5, 11), kept.get(6, 10)), (None, None));
        assert_eq!(kept.done().unwrap(), HashMap::from([(5, 10), (6, 10)]));

        kept.put(5, 11, 1, Some(b"new")).unwrap();
        assert_eq!(kept.get(5, 10), None);
        assert_eq!(kept.get(5, 11).unwrap(), b"new");

        // A disk error never becomes a picture.
        let change = "UPDATE pictures SET data=x'6E6578' WHERE file=5";
        kept.db.lock().unwrap().execute(change, []).unwrap();
        assert_eq!(kept.get(5, 11), None);

        kept.clean(|file| file == 6).unwrap();
        assert_eq!(kept.done().unwrap(), HashMap::from([(6, 10)]));
        drop(kept);
        Kept::remove(&folder);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn survives_a_new_index_and_damage() {
        let folder = folder("index");
        let at = |path, size| {
            let (written, changed) = (3, 4);
            let version = Version {
                size,
                written,
                changed,
            };
            place(path, version)
        };
        let kept = Kept::open(&folder, 1).unwrap();
        kept.put(5, 10, at(r"Foto\A.jpg", 7), Some(b"a")).unwrap();
        kept.put(6, 20, at(r"Foto\B.jpg", 8), Some(b"b")).unwrap();
        drop(kept);
        let kept = Kept::open(&folder, 1).unwrap();
        assert_eq!(kept.get(5, 10).unwrap(), b"a");
        drop(kept);

        // In the new index, the numbers are the other way around.
        let kept = Kept::open(&folder, 2).unwrap();
        assert_eq!((kept.get(5, 10), kept.done().unwrap().len()), (None, 0));
        assert!(kept.take_over(6, 11, at(r"foto\a.jpg", 7)).unwrap());
        assert!(!kept.take_over(5, 21, at(r"foto\b.jpg", 9)).unwrap());
        assert!(!kept.take_over(5, 21, at(r"foto\c.jpg", 8)).unwrap());
        assert!(kept.take_over(5, 21, at(r"foto\b.jpg", 8)).unwrap());
        assert_eq!(kept.get(6, 11).unwrap(), b"a");
        assert_eq!(kept.get(5, 21).unwrap(), b"b");
        drop(kept);

        Kept::remove(&folder);
        fs::write(folder.join(NAME), [7; 5000]).unwrap();
        let kept = Kept::open(&folder, 2).unwrap();
        assert!(kept.done().unwrap().is_empty());
        kept.put(5, 10, 0, Some(b"a")).unwrap();
        assert!(kept.size() > 0);
        drop(kept);
        fs::remove_dir_all(folder).unwrap();
    }
}
