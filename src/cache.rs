//! File contents kept on this PC, so that reading them again doesn't need the network.
//!
//! Blocks are appended to files of 64 MB, called segments. When the cache is full, the oldest
//! segment goes. A block that is still being used by then is written again first, so what stays
//! is what was used last.

use crate::{
    index::{Entry, Index, Place},
    nas::{Buffer, space},
};
use anyhow::{Context, Result};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    os::windows::fs::FileExt,
    path::PathBuf,
    sync::{Arc, Mutex},
};
use xxhash_rust::xxh3::xxh3_64;

/// Files are read, cached and checked in blocks of this size.
pub const BLOCK: usize = 256 * 1024;
const SEGMENT: u64 = 64 << 20;
/// Always leave this much of the disk to other programs.
pub const KEEP_FREE: u64 = 10 << 30;

/// One block of one version of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Key {
    pub file: i64,
    pub tag: i64,
    pub block: u32,
}

/// Identifies a version of a file.
pub fn tag(entry: &Entry) -> i64 {
    let version = entry.item.version();
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&version.size.to_le_bytes());
    bytes[8..16].copy_from_slice(&version.written.to_le_bytes());
    bytes[16..24].copy_from_slice(&version.changed.to_le_bytes());
    bytes[24..].copy_from_slice(&entry.stamp.to_le_bytes());
    xxh3_64(&bytes) as i64
}

struct Segment {
    size: u64,
    file: Option<Arc<File>>,
}

struct Segments {
    /// By number, so the first one is the oldest.
    all: BTreeMap<u32, Segment>,
    /// The one that is being written, if any.
    current: Option<u32>,
    last: u32,
}

pub struct Cache {
    folder: PathBuf,
    limit: u64,
    segments: Mutex<Segments>,
}

impl Cache {
    /// Opens the cache in `folder` and removes what the index doesn't know.
    pub fn open(folder: PathBuf, limit: u64, index: &Index) -> Result<Self> {
        fs::create_dir_all(&folder).context("make the cache folder")?;
        let known = index.segments()?;
        let mut all = BTreeMap::new();
        for file in fs::read_dir(&folder)? {
            let file = file?;
            let path = file.path();
            if path.extension().is_none_or(|e| e != "cache") {
                continue;
            }
            let number = path.file_stem().and_then(|s| s.to_str()?.parse().ok());
            match number {
                Some(number) if known.contains(&number) => {
                    let size = file.metadata()?.len();
                    all.insert(number, Segment { size, file: None });
                }
                _ => fs::remove_file(path)?,
            }
        }
        for &number in &known {
            if !all.contains_key(&number) {
                index.drop_segment(number)?;
            }
        }
        let cache = Self {
            folder,
            limit,
            segments: Mutex::new(Segments {
                last: known.last().copied().unwrap_or(0),
                all,
                current: None,
            }),
        };
        cache.make_room(&mut cache.segments.lock().unwrap(), index, 0)?;
        Ok(cache)
    }

    pub fn used(&self) -> u64 {
        let segments = self.segments.lock().unwrap();
        segments.all.values().map(|s| s.size).sum()
    }

    /// The largest file worth keeping. A larger one would push out too much else.
    pub fn largest_file(&self) -> u64 {
        self.limit / 10
    }

    pub fn contains(&self, index: &Index, key: Key) -> bool {
        matches!(index.block(key.file, key.block), Ok(Some(place)) if place.tag == key.tag)
    }

    /// Returns a block, and whether it should be written again because its segment goes soon.
    pub fn get(&self, index: &Index, key: Key) -> Option<(Buffer, bool)> {
        let place = index.block(key.file, key.block).ok()??;
        if place.tag != key.tag || place.length as usize > BLOCK {
            return None;
        }
        let (file, old) = self.segment(place.segment)?;
        let mut buffer = Buffer::new(place.length as usize);
        let mut filled = 0;
        while filled < buffer.len() {
            let at = place.offset + filled as u64;
            match file.seek_read(&mut buffer[filled..], at) {
                Ok(0) | Err(_) => return None,
                Ok(read) => filled += read,
            }
        }
        // After a crash or a disk error, the contents may not be what was written.
        (xxh3_64(&buffer) as i64 == place.checksum).then_some((buffer, old))
    }

    fn segment(&self, number: u32) -> Option<(Arc<File>, bool)> {
        let mut segments = self.segments.lock().unwrap();
        let used: u64 = segments.all.values().map(|s| s.size).sum();
        let newer = segments.all.range(number + 1..).count();
        let old = used > self.limit / 2 && newer >= segments.all.len() * 3 / 4;
        let segment = segments.all.get_mut(&number)?;
        if segment.file.is_none() {
            segment.file = Some(Arc::new(File::open(self.path(number)).ok()?));
        }
        Some((segment.file.clone()?, old))
    }

    fn path(&self, segment: u32) -> PathBuf {
        self.folder.join(format!("{segment}.cache"))
    }

    /// Adds blocks. Only one thread may do this.
    pub fn put(&self, index: &Index, blocks: &[(Key, Arc<Buffer>)]) -> Result<()> {
        let mut places = Vec::with_capacity(blocks.len());
        for (key, data) in blocks {
            let (segment, offset, file) = self.reserve(index, data.len() as u64)?;
            let mut written = 0;
            while written < data.len() {
                written += file.seek_write(&data[written..], offset + written as u64)?;
            }
            let place = Place {
                tag: key.tag,
                segment,
                offset,
                length: data.len() as u32,
                checksum: xxh3_64(data) as i64,
            };
            places.push((key.file, key.block, place));
        }
        index.add_blocks(&places)
    }

    fn reserve(&self, index: &Index, length: u64) -> Result<(u32, u64, Arc<File>)> {
        let mut segments = self.segments.lock().unwrap();
        let full = |s: &Segment| s.size + length > SEGMENT;
        let current = segments.current.filter(|n| !full(&segments.all[n]));
        let number = match current {
            Some(number) => number,
            None => {
                self.make_room(&mut segments, index, SEGMENT)?;
                let number = segments.last + 1;
                let file = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(self.path(number))?;
                let file = Some(Arc::new(file));
                segments.all.insert(number, Segment { size: 0, file });
                segments.last = number;
                segments.current = Some(number);
                number
            }
        };
        let segment = segments.all.get_mut(&number).context("current segment")?;
        let offset = segment.size;
        segment.size += length;
        let file = segment.file.clone().context("current segment")?;
        Ok((number, offset, file))
    }

    /// Removes the oldest segments until `extra` more bytes fit.
    fn make_room(&self, segments: &mut Segments, index: &Index, extra: u64) -> Result<()> {
        loop {
            let used: u64 = segments.all.values().map(|s| s.size).sum();
            let free = space(&self.folder).map_or(u64::MAX, |(_, free)| free);
            let allowed = self
                .limit
                .min(used.saturating_add(free).saturating_sub(KEEP_FREE));
            if used + extra <= allowed {
                return Ok(());
            }
            let Some((&oldest, _)) = segments.all.first_key_value() else {
                anyhow::ensure!(extra == 0, "no room for the cache");
                return Ok(());
            };
            // In this order, a crash in between leaves nothing that points to a missing file.
            index.drop_segment(oldest)?;
            segments.all.remove(&oldest);
            if segments.current == Some(oldest) {
                segments.current = None;
            }
            let _ = fs::remove_file(self.path(oldest));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(name: &str) -> PathBuf {
        let folder =
            std::env::temp_dir().join(format!("neardisk-cache-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        folder
    }

    fn block(fill: u8, length: usize) -> Arc<Buffer> {
        let mut buffer = Buffer::new(length);
        buffer.fill(fill);
        Arc::new(buffer)
    }

    fn key(file: i64, tag: i64) -> Key {
        Key {
            file,
            tag,
            block: 0,
        }
    }

    #[test]
    fn every_kind_of_change_is_another_version() {
        let version = |size, written, changed, stamp| {
            tag(&Entry {
                id: 5,
                parent: 1,
                item: crate::index::Item {
                    name: "a".into(),
                    attrs: 0,
                    size,
                    created: 0,
                    accessed: 0,
                    written,
                    changed,
                },
                listed: 0,
                stamp,
            })
        };
        let all = [
            version(1, 2, 3, 4),
            version(2, 2, 3, 4),
            version(1, 3, 3, 4),
            version(1, 2, 4, 4),
            version(1, 2, 3, 5),
            version(4, 3, 2, 1),
        ];
        for (i, a) in all.iter().enumerate() {
            assert!(all[i + 1..].iter().all(|b| a != b));
        }
    }

    #[test]
    fn keeps_blocks_and_refuses_damaged_or_outdated_ones() {
        let folder = folder("keep");
        let index = Index::open(&folder.join("index.db"), r"\\nas\share").unwrap();
        let open = || Cache::open(folder.clone(), 1 << 30, &index).unwrap();
        let cache = open();
        cache
            .put(
                &index,
                &[(key(5, 1), block(7, 1000)), (key(6, 1), block(8, 10))],
            )
            .unwrap();
        assert_eq!(cache.get(&index, key(5, 1)).unwrap().0[..], [7; 1000]);
        assert!(cache.contains(&index, key(6, 1)));
        // Another version, block or file is never mistaken for this one.
        assert!(cache.get(&index, key(5, 2)).is_none());
        assert!(cache.get(&index, key(7, 1)).is_none());
        // A new version replaces the old one.
        cache.put(&index, &[(key(5, 2), block(9, 1000))]).unwrap();
        assert!(cache.get(&index, key(5, 1)).is_none());
        assert_eq!(cache.get(&index, key(5, 2)).unwrap().0[0], 9);

        // It survives a restart, and new blocks don't overwrite old ones.
        drop(cache);
        let cache = open();
        cache.put(&index, &[(key(8, 1), block(1, 500))]).unwrap();
        assert_eq!(cache.get(&index, key(5, 2)).unwrap().0[..], [9; 1000]);
        assert_eq!(cache.used(), 2510);

        // One wrong byte is noticed.
        let place = index.block(5, 0).unwrap().unwrap();
        let file = OpenOptions::new()
            .write(true)
            .open(cache.path(place.segment))
            .unwrap();
        file.seek_write(&[0], place.offset + 77).unwrap();
        assert!(cache.get(&index, key(5, 2)).is_none());
        assert!(cache.get(&index, key(6, 1)).is_some());

        // Losing the files is not a problem either.
        drop((file, cache));
        for file in fs::read_dir(&folder).unwrap().flatten() {
            if file.path().extension().is_some_and(|e| e == "cache") {
                fs::remove_file(file.path()).unwrap();
            }
        }
        let cache = open();
        assert!(!cache.contains(&index, key(6, 1)));
        assert_eq!(cache.used(), 0);
        drop((cache, index));
        fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn stays_within_its_limit_and_drops_the_oldest_first() {
        let folder = folder("limit");
        let index = Index::open(&folder.join("index.db"), r"\\nas\share").unwrap();
        let cache = Cache::open(folder.clone(), 4 * SEGMENT, &index).unwrap();
        let data = block(3, BLOCK);
        let per_segment = SEGMENT as i64 / BLOCK as i64;
        for start in (0..6 * per_segment).step_by(64) {
            let batch: Vec<_> = (start..start + 64)
                .map(|i| (key(i, 1), data.clone()))
                .collect();
            cache.put(&index, &batch).unwrap();
            assert!(cache.used() <= 4 * SEGMENT);
        }
        assert!(!cache.contains(&index, key(0, 1)));
        let first = 2 * per_segment;
        assert!(!cache.contains(&index, key(first - 1, 1)));
        // The oldest that is left should be saved when used, the newest not.
        assert!(cache.get(&index, key(first, 1)).unwrap().1);
        assert!(!cache.get(&index, key(6 * per_segment - 1, 1)).unwrap().1);
        let files = fs::read_dir(&folder).unwrap().flatten();
        let files = files.filter(|f| f.path().extension().is_some_and(|e| e == "cache"));
        assert_eq!(files.count(), 4);

        // A smaller limit applies right away.
        drop(cache);
        let cache = Cache::open(folder.clone(), SEGMENT, &index).unwrap();
        assert_eq!(cache.used(), SEGMENT);
        drop((cache, index));
        fs::remove_dir_all(folder).unwrap();
    }
}
