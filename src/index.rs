//! The local index: every known file and folder on the share, in SQLite.
//!
//! Folders are answered from here, so browsing does not wait for the network.
//! `listed` is when a folder was last read from the NAS; 0 means never.
//!
//! It also knows where cached file contents are. They share a database, so that starting over
//! with a new index can never leave contents behind that belong to another file.

use crate::nas::Version;
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const ROOT: i64 = 1;
pub const DIRECTORY: u32 = 0x10;
pub const REPARSE: u32 = 0x400;
/// Raise this when the table layout changes; the index is then rebuilt.
const SCHEMA: i64 = 2;
const COLUMNS: &str = "id,parent,name,attrs,size,created,accessed,written,changed,listed,stamp";

/// A file or folder as the NAS reported it. Times are Windows FILETIMEs.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    pub name: String,
    pub attrs: u32,
    pub size: u64,
    pub created: u64,
    pub accessed: u64,
    pub written: u64,
    /// When anything about the file last changed, kept by the NAS itself.
    pub changed: u64,
}

impl Item {
    pub fn version(&self) -> Version {
        Version {
            size: self.size,
            written: self.written,
            changed: self.changed,
        }
    }
}

/// Where a cached block is: in which file of the cache, and what it should look like.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    /// Identifies the version of the file it belongs to.
    pub tag: i64,
    pub segment: u32,
    pub offset: u64,
    pub length: u32,
    pub checksum: i64,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: i64,
    pub parent: i64,
    pub item: Item,
    pub listed: i64,
    /// Goes up with every change to this file, because its size and date may still be the same.
    /// 0 if it was never seen changing.
    pub stamp: i64,
}

impl Entry {
    pub fn is_dir(&self) -> bool {
        self.item.attrs & DIRECTORY != 0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Added,
    Removed,
    Modified,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Change {
    pub name: String,
    pub action: Action,
    pub directory: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Totals {
    pub files: u64,
    pub folders: u64,
    pub unlisted: u64,
    pub bytes: u64,
}

pub struct Index {
    path: PathBuf,
    writer: Mutex<Connection>,
    readers: Mutex<Vec<Connection>>,
    /// The last count, until something changes.
    totals: Mutex<Option<Totals>>,
}

/// Windows ignores case in names. Folding per character keeps this stable.
pub fn fold(name: &str) -> String {
    name.chars().flat_map(char::to_lowercase).collect()
}

/// Milliseconds since 1970.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn entry(row: &Row) -> rusqlite::Result<Entry> {
    Ok(Entry {
        id: row.get(0)?,
        parent: row.get(1)?,
        item: Item {
            name: row.get(2)?,
            attrs: row.get(3)?,
            size: row.get::<_, i64>(4)? as u64,
            created: row.get::<_, i64>(5)? as u64,
            accessed: row.get::<_, i64>(6)? as u64,
            written: row.get::<_, i64>(7)? as u64,
            changed: row.get::<_, i64>(8)? as u64,
        },
        listed: row.get(9)?,
        stamp: row.get(10)?,
    })
}

impl Index {
    /// Opens the index for `share`, starting over if it belongs to another one.
    pub fn open(path: &Path, share: &str) -> Result<Self> {
        if let Some(folder) = path.parent() {
            std::fs::create_dir_all(folder)?;
        }
        let mut db = Connection::open(path).context("open index")?;
        db.busy_timeout(Duration::from_secs(10))?;
        // SQLite only waits for a lock at the start. One that is needed halfway fails at once.
        db.set_transaction_behavior(TransactionBehavior::Immediate);
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA cache_size=-4096;
             PRAGMA journal_size_limit=8388608;
             CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;",
        )?;
        let key = format!("{SCHEMA}|{}", fold(share));
        let known: Option<String> = db
            .query_row("SELECT value FROM meta WHERE key='index'", [], |r| r.get(0))
            .optional()?;
        if known.as_deref() != Some(&key) {
            db.execute_batch(
                "DROP TABLE IF EXISTS entries; DROP TABLE IF EXISTS blocks;
                 DROP TABLE IF EXISTS thumbs; DELETE FROM meta;",
            )?;
        }
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS entries(
               id INTEGER PRIMARY KEY AUTOINCREMENT, parent INTEGER NOT NULL, fold TEXT NOT NULL, name TEXT NOT NULL,
               attrs INTEGER NOT NULL, size INTEGER NOT NULL, created INTEGER NOT NULL,
               accessed INTEGER NOT NULL, written INTEGER NOT NULL, changed INTEGER NOT NULL,
               listed INTEGER NOT NULL DEFAULT 0, stamp INTEGER NOT NULL DEFAULT 0);
             CREATE UNIQUE INDEX IF NOT EXISTS entries_lookup ON entries(parent, fold);
             CREATE INDEX IF NOT EXISTS entries_age ON entries(listed) WHERE attrs & 16;
             INSERT OR IGNORE INTO entries VALUES(1,0,'','',16,0,0,0,0,0,0,0);
             CREATE TABLE IF NOT EXISTS blocks(
               file INTEGER NOT NULL, block INTEGER NOT NULL, tag INTEGER NOT NULL,
               segment INTEGER NOT NULL, offset INTEGER NOT NULL, length INTEGER NOT NULL,
               checksum INTEGER NOT NULL, PRIMARY KEY(file, block)) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS blocks_segment ON blocks(segment);
             CREATE TABLE IF NOT EXISTS thumbs(file INTEGER PRIMARY KEY, tag INTEGER NOT NULL);",
        )?;
        db.execute("INSERT OR REPLACE INTO meta VALUES('index',?1)", [key])?;
        Ok(Self {
            path: path.into(),
            writer: Mutex::new(db),
            readers: Mutex::default(),
            totals: Mutex::default(),
        })
    }

    fn read<T>(&self, query: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        let pooled = self.readers.lock().unwrap().pop();
        let db = match pooled {
            Some(db) => db,
            None => {
                let db = Connection::open_with_flags(
                    &self.path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                db.busy_timeout(Duration::from_secs(10))?;
                db.execute_batch("PRAGMA cache_size=-1024; PRAGMA mmap_size=67108864;")?;
                db
            }
        };
        let result = query(&db);
        self.readers.lock().unwrap().push(db);
        Ok(result?)
    }

    pub fn by_id(&self, id: i64) -> Result<Option<Entry>> {
        self.read(|db| {
            db.prepare_cached(&format!("SELECT {COLUMNS} FROM entries WHERE id=?1"))?
                .query_row([id], entry)
                .optional()
        })
    }

    pub fn child(&self, parent: i64, name: &str) -> Result<Option<Entry>> {
        self.read(|db| {
            db.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM entries WHERE parent=?1 AND fold=?2"
            ))?
            .query_row(params![parent, fold(name)], entry)
            .optional()
        })
    }

    /// Visits children in a stable order, after `marker` if given, until `visit` returns false.
    /// Returns whether the end was reached.
    pub fn children(
        &self,
        parent: i64,
        marker: Option<&str>,
        mut visit: impl FnMut(Entry) -> bool,
    ) -> Result<bool> {
        // No name is empty, so an empty marker starts at the first one.
        self.neighbors(parent, marker.unwrap_or_default(), true, &mut visit)
    }

    /// Visits the children that come after `name`, or those before it from last to first.
    pub fn neighbors(
        &self,
        parent: i64,
        name: &str,
        after: bool,
        mut visit: impl FnMut(Entry) -> bool,
    ) -> Result<bool> {
        let marker = fold(name);
        let condition = if after {
            "fold>?2 ORDER BY fold"
        } else {
            "fold<?2 ORDER BY fold DESC"
        };
        self.read(|db| {
            let mut query = db.prepare_cached(&format!(
                "SELECT {COLUMNS} FROM entries WHERE parent=?1 AND {condition}"
            ))?;
            let mut rows = query.query(params![parent, marker])?;
            while let Some(row) = rows.next()? {
                if !visit(entry(row)?) {
                    return Ok(false);
                }
            }
            Ok(true)
        })
    }

    /// The path below the share, without a leading backslash. `None` if it is gone.
    pub fn path_of(&self, id: i64) -> Result<Option<String>> {
        self.read(|db| {
            let mut query = db.prepare_cached("SELECT parent,name FROM entries WHERE id=?1")?;
            let (mut id, mut parts) = (id, Vec::new());
            while id != ROOT {
                let row: Option<(i64, String)> = query
                    .query_row([id], |r| Ok((r.get(0)?, r.get(1)?)))
                    .optional()?;
                let Some((parent, name)) = row else {
                    return Ok(None);
                };
                parts.push(name);
                id = parent;
            }
            parts.reverse();
            Ok(Some(parts.join("\\")))
        })
    }

    /// Files whose current version has no thumbnail yet: when they were written, and their id.
    pub fn without_thumbnail(
        &self,
        wanted: impl Fn(&Entry) -> bool,
        tag: impl Fn(&Entry) -> i64,
    ) -> Result<Vec<(u64, i64)>> {
        self.read(|db| {
            let mut query = db.prepare_cached(&format!(
                "SELECT {COLUMNS},tag FROM entries LEFT JOIN thumbs ON file=id
                 WHERE NOT attrs & 16 AND size>0"
            ))?;
            let mut rows = query.query([])?;
            let mut found = Vec::new();
            while let Some(row) = rows.next()? {
                let entry = entry(row)?;
                let known: Option<i64> = row.get("tag")?;
                if wanted(&entry) && known != Some(tag(&entry)) {
                    found.push((entry.item.written, entry.id));
                }
            }
            Ok(found)
        })
    }

    /// Remembers that Windows was asked for a thumbnail of this version.
    pub fn set_thumbnail(&self, file: i64, tag: i64) -> Result<()> {
        let db = self.writer.lock().unwrap();
        db.prepare_cached("INSERT OR REPLACE INTO thumbs VALUES(?1,?2)")?
            .execute([file, tag])?;
        Ok(())
    }

    /// Starts over with thumbnails.
    pub fn forget_thumbnails(&self) -> Result<()> {
        self.writer
            .lock()
            .unwrap()
            .execute("DELETE FROM thumbs", [])?;
        Ok(())
    }

    /// Folders last read before `before`, oldest first. Links are only read when visited.
    pub fn folders_older_than(&self, before: i64, limit: usize) -> Result<Vec<(i64, i64)>> {
        self.read(|db| {
            db.prepare_cached(
                "SELECT id,listed FROM entries INDEXED BY entries_age
                 WHERE attrs & 16 AND listed<?1 AND NOT attrs & 1024 ORDER BY listed LIMIT ?2",
            )?
            .query_map(params![before, limit as i64], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?
            .collect()
        })
    }

    pub fn totals(&self) -> Result<Totals> {
        if let Some(totals) = *self.totals.lock().unwrap() {
            return Ok(totals);
        }
        let totals = self.count()?;
        // A change during the count is picked up by the next one.
        *self.totals.lock().unwrap() = Some(totals);
        Ok(totals)
    }

    fn count(&self) -> Result<Totals> {
        self.read(|db| {
            db.prepare_cached(
                "SELECT count(*), total(attrs&16!=0), total(attrs&16 AND NOT attrs&1024 AND listed=0), total(size)
                 FROM entries WHERE id<>1",
            )?
            .query_row([], |r| {
                let all: i64 = r.get(0)?;
                let folders = r.get::<_, f64>(1)? as u64;
                Ok(Totals {
                    files: all as u64 - folders,
                    folders,
                    unlisted: r.get::<_, f64>(2)? as u64,
                    bytes: r.get::<_, f64>(3)? as u64,
                })
            })
        })
    }

    /// Replaces a folder's contents with a complete listing and returns what changed.
    /// Never call this with a partial listing: anything missing from it is forgotten.
    pub fn apply_listing(&self, folder: i64, items: Vec<Item>, at: i64) -> Result<Vec<Change>> {
        let mut db = self.writer.lock().unwrap();
        let tx = db.transaction()?;
        let mut known: HashMap<String, Entry> = {
            let mut query =
                tx.prepare_cached(&format!("SELECT {COLUMNS} FROM entries WHERE parent=?1"))?;
            query
                .query_map([folder], entry)?
                .map(|row| row.map(|e| (fold(&e.item.name), e)))
                .collect::<rusqlite::Result<_>>()?
        };
        let first: Option<bool> = tx
            .prepare_cached("SELECT listed=0 FROM entries WHERE id=?1")?
            .query_row([folder], |r| r.get(0))
            .optional()?;
        let Some(first) = first else {
            // The folder disappeared while it was being read.
            return Ok(vec![]);
        };
        let mut changes = Vec::new();
        let mut changed = |name: String, action, attrs: u32| {
            changes.push(Change {
                name,
                action,
                directory: attrs & DIRECTORY != 0,
            });
        };
        tx.prepare_cached("UPDATE entries SET listed=?2 WHERE id=?1")?
            .execute(params![folder, at])?;
        {
            let mut insert = tx.prepare_cached(
                "INSERT OR IGNORE INTO entries(parent,fold,name,attrs,size,created,accessed,written,changed)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            )?;
            let mut update = tx.prepare_cached(
                "UPDATE entries SET name=?2,attrs=?3,size=?4,created=?5,accessed=?6,written=?7,changed=?8,
                 stamp=CASE WHEN size=?4 AND written=?7 AND changed=?8 THEN stamp ELSE max(stamp+1,?9) END
                 WHERE id=?1",
            )?;
            for item in items {
                let key = fold(&item.name);
                if let Some(old) = known.remove(&key) {
                    if old.is_dir() == (item.attrs & DIRECTORY != 0) {
                        let same = Item {
                            accessed: old.item.accessed,
                            ..item.clone()
                        } == old.item;
                        if !same {
                            update.execute(params![
                                old.id,
                                item.name,
                                item.attrs,
                                item.size as i64,
                                item.created as i64,
                                item.accessed as i64,
                                item.written as i64,
                                item.changed as i64,
                                at
                            ])?;
                            changed(item.name, Action::Modified, item.attrs);
                        }
                        continue;
                    }
                    forget(&tx, old.id)?;
                    changed(old.item.name, Action::Removed, old.item.attrs);
                }
                // Two names that differ only in case cannot both exist on Windows: first wins.
                let added = insert.execute(params![
                    folder,
                    key,
                    item.name,
                    item.attrs,
                    item.size as i64,
                    item.created as i64,
                    item.accessed as i64,
                    item.written as i64,
                    item.changed as i64
                ])?;
                if added == 1 {
                    changed(item.name, Action::Added, item.attrs);
                }
            }
            for old in known.into_values() {
                forget(&tx, old.id)?;
                changed(old.item.name, Action::Removed, old.item.attrs);
            }
        }
        tx.commit()?;
        if first || !changes.is_empty() {
            *self.totals.lock().unwrap() = None;
        }
        Ok(changes)
    }

    /// Corrects one file, after opening it showed that the listing was outdated.
    pub fn set_version(&self, id: i64, version: Version) -> Result<()> {
        self.writer
            .lock()
            .unwrap()
            .prepare_cached("UPDATE entries SET size=?2,written=?3,changed=?4,stamp=max(stamp+1,?5) WHERE id=?1")?
            .execute(params![
                id,
                version.size as i64,
                version.written as i64,
                version.changed as i64,
                now()
            ])?;
        *self.totals.lock().unwrap() = None;
        Ok(())
    }

    /// Adds a file or folder that was just created. A new folder is known to be empty.
    pub fn add(&self, parent: i64, item: &Item) -> Result<Entry> {
        let mut db = self.writer.lock().unwrap();
        let tx = db.transaction()?;
        let key = fold(&item.name);
        // It can't have existed, so anything the index still has is outdated.
        forget_child(&tx, parent, &key, None)?;
        let listed = if item.attrs & DIRECTORY != 0 {
            now()
        } else {
            0
        };
        tx.prepare_cached(
            "INSERT INTO entries(parent,fold,name,attrs,size,created,accessed,written,changed,listed,stamp)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
        )?
        .execute(params![
            parent,
            key,
            item.name,
            item.attrs,
            item.size as i64,
            item.created as i64,
            item.accessed as i64,
            item.written as i64,
            item.changed as i64,
            listed,
            now()
        ])?;
        let id = tx.last_insert_rowid();
        tx.commit()?;
        *self.totals.lock().unwrap() = None;
        self.by_id(id)?.context("the new entry is gone")
    }

    /// Updates everything but the name, after a program changed the file.
    pub fn set_item(&self, id: i64, item: &Item) -> Result<()> {
        self.writer
            .lock()
            .unwrap()
            .prepare_cached(
                "UPDATE entries SET attrs=?2,size=?3,created=?4,accessed=?5,written=?6,changed=?7,
                 stamp=max(stamp+1,?8) WHERE id=?1",
            )?
            .execute(params![
                id,
                item.attrs,
                item.size as i64,
                item.created as i64,
                item.accessed as i64,
                item.written as i64,
                item.changed as i64,
                now()
            ])?;
        *self.totals.lock().unwrap() = None;
        Ok(())
    }

    /// Moves an entry with everything below it, in place of what already had that name.
    pub fn rename(&self, id: i64, parent: i64, name: &str) -> Result<()> {
        let mut db = self.writer.lock().unwrap();
        let tx = db.transaction()?;
        let key = fold(name);
        forget_child(&tx, parent, &key, Some(id))?;
        tx.prepare_cached("UPDATE entries SET parent=?2,fold=?3,name=?4 WHERE id=?1")?
            .execute(params![id, parent, key, name])?;
        tx.commit()?;
        *self.totals.lock().unwrap() = None;
        Ok(())
    }

    pub fn remove(&self, id: i64) -> Result<()> {
        forget(&self.writer.lock().unwrap(), id)?;
        *self.totals.lock().unwrap() = None;
        Ok(())
    }

    /// Makes everything cached of a file outdated.
    pub fn stamp(&self, id: i64) -> Result<()> {
        self.writer
            .lock()
            .unwrap()
            .prepare_cached("UPDATE entries SET stamp=max(stamp+1,?2) WHERE id=?1")?
            .execute([id, now()])?;
        Ok(())
    }

    pub fn block(&self, file: i64, block: u32) -> Result<Option<Place>> {
        self.read(|db| {
            db.prepare_cached(
                "SELECT tag,segment,offset,length,checksum FROM blocks WHERE file=?1 AND block=?2",
            )?
            .query_row(params![file, block], |r| {
                Ok(Place {
                    tag: r.get(0)?,
                    segment: r.get(1)?,
                    offset: r.get::<_, i64>(2)? as u64,
                    length: r.get(3)?,
                    checksum: r.get(4)?,
                })
            })
            .optional()
        })
    }

    pub fn add_blocks(&self, blocks: &[(i64, u32, Place)]) -> Result<()> {
        let mut db = self.writer.lock().unwrap();
        let tx = db.transaction()?;
        {
            let mut insert =
                tx.prepare_cached("INSERT OR REPLACE INTO blocks VALUES(?1,?2,?3,?4,?5,?6,?7)")?;
            for (file, block, place) in blocks {
                insert.execute(params![
                    file,
                    block,
                    place.tag,
                    place.segment,
                    place.offset as i64,
                    place.length,
                    place.checksum
                ])?;
            }
        }
        Ok(tx.commit()?)
    }

    pub fn drop_segment(&self, segment: u32) -> Result<()> {
        let db = self.writer.lock().unwrap();
        db.execute("DELETE FROM blocks WHERE segment=?1", [segment])?;
        Ok(())
    }

    /// The segments that hold at least one block.
    pub fn segments(&self) -> Result<Vec<u32>> {
        self.read(|db| {
            db.prepare("SELECT DISTINCT segment FROM blocks ORDER BY segment")?
                .query_map([], |r| r.get(0))?
                .collect()
        })
    }

    pub fn meta(&self, key: &str) -> Option<String> {
        self.read(|db| {
            db.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
                .optional()
        })
        .ok()
        .flatten()
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.writer
            .lock()
            .unwrap()
            .execute("INSERT OR REPLACE INTO meta VALUES(?1,?2)", [key, value])?;
        Ok(())
    }
}

/// Removes what has this name in a folder, unless that is `except`.
fn forget_child(
    db: &Connection,
    parent: i64,
    key: &str,
    except: Option<i64>,
) -> rusqlite::Result<()> {
    let old: Option<i64> = db
        .prepare_cached("SELECT id FROM entries WHERE parent=?1 AND fold=?2")?
        .query_row(params![parent, key], |r| r.get(0))
        .optional()?;
    match old {
        Some(old) if Some(old) != except => forget(db, old),
        _ => Ok(()),
    }
}

/// Removes an entry and everything below it from the index.
fn forget(db: &Connection, id: i64) -> rusqlite::Result<()> {
    db.prepare_cached(
        "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION ALL
           SELECT e.id FROM entries e JOIN tree t ON e.parent=t.id)
         DELETE FROM entries WHERE id IN tree",
    )?
    .execute([id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(name: &str, attrs: u32, size: u64) -> Item {
        Item {
            name: name.into(),
            attrs,
            size,
            created: 1,
            accessed: 1,
            written: 1,
            changed: 1,
        }
    }

    fn index(name: &str) -> (PathBuf, Index) {
        let folder = std::env::temp_dir().join(format!("neardisk-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        let index = Index::open(&folder.join("index.db"), r"\\nas\share").unwrap();
        (folder, index)
    }

    fn names(index: &Index, folder: i64, marker: Option<&str>) -> Vec<String> {
        let mut names = vec![];
        index
            .children(folder, marker, |e| {
                names.push(e.item.name);
                true
            })
            .unwrap();
        names
    }

    #[test]
    fn changes_wait_for_a_locked_database() {
        let (folder, index) = index("locked");
        let file = index.add(ROOT, &item("a.txt", 0, 5)).unwrap();
        let other = Connection::open(folder.join("index.db")).unwrap();
        let locked = |change: &(dyn Fn() -> Result<()> + Sync)| {
            // A connection that only reads can also need this lock for a moment.
            other.execute_batch("BEGIN IMMEDIATE").unwrap();
            std::thread::scope(|scope| {
                let unlock = scope.spawn(|| std::thread::sleep(Duration::from_millis(100)));
                let changed = scope.spawn(change);
                unlock.join().unwrap();
                other.execute_batch("COMMIT").unwrap();
                changed.join().unwrap().unwrap();
            });
        };
        locked(&|| index.rename(file.id, ROOT, "b.txt"));
        locked(&|| index.add(ROOT, &item("c.txt", 0, 5)).map(|_| ()));
        locked(&|| index.apply_listing(ROOT, vec![], 10).map(|_| ()));
        assert!(names(&index, ROOT, None).is_empty());
        drop((index, other));
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn listings_report_only_real_changes() {
        let (folder, index) = index("changes");
        let first = vec![item("Photos", DIRECTORY, 0), item("a.txt", 0, 5)];
        assert_eq!(
            index.apply_listing(ROOT, first.clone(), 10).unwrap().len(),
            2
        );
        assert!(index.apply_listing(ROOT, first, 20).unwrap().is_empty());

        // A new access time alone is not a change.
        let mut touched = item("a.txt", 0, 5);
        touched.accessed = 99;
        let photos = item("Photos", DIRECTORY, 0);
        let changes = index.apply_listing(ROOT, vec![touched, photos.clone()], 30);
        assert!(changes.unwrap().is_empty());

        let changes = index
            .apply_listing(ROOT, vec![item("A.txt", 0, 6), photos], 40)
            .unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(
            (changes[0].name.as_str(), changes[0].action),
            ("A.txt", Action::Modified)
        );
        assert_eq!(index.by_id(ROOT).unwrap().unwrap().listed, 40);
        drop(index);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn removing_a_folder_forgets_everything_below_it() {
        let (folder, index) = index("tree");
        index
            .apply_listing(ROOT, vec![item("One", DIRECTORY, 0)], 1)
            .unwrap();
        let one = index.child(ROOT, "ONE").unwrap().unwrap();
        index
            .apply_listing(one.id, vec![item("Two", DIRECTORY, 0)], 1)
            .unwrap();
        let two = index.child(one.id, "two").unwrap().unwrap();
        index
            .apply_listing(two.id, vec![item("deep.txt", 0, 7)], 1)
            .unwrap();
        let deep = index.child(two.id, "deep.txt").unwrap().unwrap();
        assert_eq!(
            index.path_of(deep.id).unwrap().unwrap(),
            r"One\Two\deep.txt"
        );
        assert_eq!(
            index.totals().unwrap(),
            Totals {
                files: 1,
                folders: 2,
                unlisted: 0,
                bytes: 7
            }
        );

        index.apply_listing(ROOT, vec![], 2).unwrap();
        assert!(index.path_of(deep.id).unwrap().is_none());
        assert_eq!(index.totals().unwrap(), Totals::default());
        // A late listing of a folder that is gone must not bring it back.
        assert!(
            index
                .apply_listing(two.id, vec![item("x", 0, 1)], 3)
                .unwrap()
                .is_empty()
        );
        assert_eq!(index.totals().unwrap(), Totals::default());
        drop(index);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn enumeration_resumes_after_a_marker_and_ignores_case() {
        let (folder, index) = index("order");
        let items = ["b", "A", "c", "Émile", "ümlaut"]
            .map(|n| item(n, 0, 0))
            .to_vec();
        index.apply_listing(ROOT, items, 1).unwrap();
        let all = names(&index, ROOT, None);
        assert_eq!(all, ["A", "b", "c", "Émile", "ümlaut"]);
        for (i, name) in all.iter().enumerate() {
            assert_eq!(
                names(&index, ROOT, Some(&name.to_uppercase())),
                all[i + 1..]
            );
        }
        assert!(index.child(ROOT, "éMILE").unwrap().is_some());
        // Names that differ only in case: the first one is kept.
        let changes = index
            .apply_listing(ROOT, vec![item("Same", 0, 1), item("same", 0, 2)], 2)
            .unwrap();
        assert_eq!(
            changes.iter().filter(|c| c.action == Action::Added).count(),
            1
        );
        assert_eq!(names(&index, ROOT, None), ["Same"]);
        drop(index);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn thumbnails_are_made_once_for_every_version() {
        let (folder, index) = index("thumbs");
        let mut picture = item("a.jpg", 0, 5);
        let items = vec![
            picture.clone(),
            item("b.jpg", 0, 0),
            item("c.jpg", DIRECTORY, 0),
            item("d.txt", 0, 5),
        ];
        index.apply_listing(ROOT, items.clone(), 1).unwrap();
        let id = index.child(ROOT, "a.jpg").unwrap().unwrap().id;
        let tag = |entry: &Entry| entry.item.written as i64;
        let left = || {
            index
                .without_thumbnail(|e| e.item.name.ends_with("jpg"), tag)
                .unwrap()
        };
        assert_eq!(left(), [(1, id)]);
        index.set_thumbnail(id, 1).unwrap();
        assert!(left().is_empty());

        picture.written = 2;
        let mut items = items;
        items[0] = picture;
        index.apply_listing(ROOT, items, 2).unwrap();
        assert_eq!(left(), [(2, id)]);
        index.set_thumbnail(id, 2).unwrap();
        index.forget_thumbnails().unwrap();
        assert_eq!(left(), [(2, id)]);
        drop(index);
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn another_share_starts_with_an_empty_index() {
        let (folder, index) = index("share");
        index.apply_listing(ROOT, vec![item("a", 0, 1)], 1).unwrap();
        drop(index);
        let path = folder.join("index.db");
        let same = Index::open(&path, r"\\NAS\Share").unwrap();
        assert_eq!(same.totals().unwrap().files, 1);
        drop(same);
        let other = Index::open(&path, r"\\nas\other").unwrap();
        assert_eq!(other.totals().unwrap(), Totals::default());
        assert_eq!(other.folders_older_than(1, 10).unwrap(), [(ROOT, 0)]);
        drop(other);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
