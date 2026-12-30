//! Has Windows make thumbnails before anyone needs them, and keeps a copy of each one.
//!
//! Windows keeps every thumbnail as well, so a folder that was prepared shows them right away.
//! But it also throws them away now and then. When a folder is opened, it gets back what it lost,
//! which is much less work than reading the files from the NAS again.

use crate::{
    cache::{KEEP_FREE, tag},
    engine::Engine,
    fetch::{Fetcher, HELPERS},
    helper::{Answer, Helper, Original},
    index::{Entry, ROOT, now},
    kept::{Kept, place},
    nas::space,
    order::natural,
};
use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet, VecDeque},
    iter,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc::{Receiver, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

/// Nobody may have read from the drive for this long.
const UNUSED: Duration = Duration::from_secs(10);
/// Windows gets this long to make one, and to take a finished one.
const PATIENCE: Duration = Duration::from_secs(60);
const PATIENCE_TO_GIVE: Duration = Duration::from_secs(5);
/// Look for new files this often.
const AGAIN: Duration = Duration::from_secs(300);
/// Sooner when the last ones are still being made, because that can fail.
const AGAIN_SOON: Duration = Duration::from_secs(5);
/// Forget files that are gone this often.
const CLEAN: Duration = Duration::from_secs(24 * 3600);
const BATCH: usize = 500;
/// How many thumbnails to give back at once.
const GIVERS: usize = 3;
/// How often to replace a helper that has nothing to give. Windows can start a new cache, and an
/// old helper doesn't notice that.
const REPLACE: Duration = Duration::from_secs(3600);
/// When a folder is opened again within this time, Windows still has what it got.
const REMEMBER: Duration = Duration::from_secs(300);
/// A program that goes through all folders doesn't look at them, so only the last ones count.
const FOLDERS: usize = 16;
const KINDS: [&str; 28] = [
    "jpg", "jpeg", "jfif", "png", "heic", "heif", "webp", "avif", "gif", "bmp", "tif", "tiff",
    "dng", "cr2", "cr3", "nef", "arw", "orf", "rw2", "raf", "mp4", "m4v", "mov", "mkv", "avi",
    "wmv", "webm", "mpg",
];

fn has_thumbnail(entry: &Entry) -> bool {
    let end = entry.item.name.rsplit_once('.').map_or("", |(_, end)| end);
    KINDS.iter().any(|kind| end.eq_ignore_ascii_case(kind))
}

#[derive(Default)]
struct Queue {
    files: VecDeque<i64>,
    refill: Option<Instant>,
    cleaned: Option<Instant>,
    /// What each thread is working on.
    busy: [Option<i64>; HELPERS],
}

/// The files in a folder whose thumbnail Windows may have lost.
struct ToGive {
    folder: i64,
    left: HashSet<i64>,
    /// Can have files that are not left anymore.
    order: VecDeque<i64>,
    /// What a program opened before its turn. Windows is probably making those itself, and giving
    /// them would have to wait for that.
    late: VecDeque<i64>,
}

/// Explorer usually shows a folder by name, or with the newest files first. Nobody knows which one
/// it is, so this goes through both at the same time.
fn both_orders(files: &mut [Entry]) -> VecDeque<i64> {
    files.sort_by_cached_key(|entry| natural(&entry.item.name));
    let by_name: Vec<i64> = files.iter().map(|entry| entry.id).collect();
    files.sort_by_key(|entry| Reverse(entry.item.written));
    let newest = files.iter().map(|entry| entry.id);
    let both = by_name.into_iter().zip(newest);
    both.flat_map(|(a, b)| [a, b]).collect()
}

pub struct Thumbnails {
    engine: Arc<Engine>,
    fetcher: Arc<Fetcher>,
    kept: Kept,
    folder: PathBuf,
    letter: char,
    program: PathBuf,
    queue: Mutex<Queue>,
    left: AtomicU64,
    /// Folders that are being looked at. The last one that was opened comes first.
    to_give: Mutex<VecDeque<ToGive>>,
    for_givers: Condvar,
    stop: AtomicBool,
}

impl Thumbnails {
    /// `folder` is where the thumbnails are kept.
    pub fn start(
        engine: Arc<Engine>,
        fetcher: Arc<Fetcher>,
        folder: &Path,
        letter: char,
    ) -> anyhow::Result<(Arc<Self>, Vec<thread::JoinHandle<()>>)> {
        let program = std::env::current_exe()?;
        // Find out now if this can't work here.
        drop(Helper::start(&program)?);
        let kept = Kept::open(folder, engine.index.born()?)?;
        let this = Arc::new(Self {
            engine,
            fetcher,
            kept,
            folder: folder.into(),
            letter,
            program,
            queue: Mutex::default(),
            left: AtomicU64::new(0),
            to_give: Mutex::default(),
            for_givers: Condvar::new(),
            stop: AtomicBool::new(false),
        });
        let (send, opened) = sync_channel(FOLDERS);
        this.engine.tell_about_folders(send);
        let mut threads = Vec::new();
        for number in 0..HELPERS {
            let this = this.clone();
            threads.push(thread::spawn(move || this.make(number)));
        }
        for _ in 0..GIVERS {
            let this = this.clone();
            threads.push(thread::spawn(move || this.give()));
        }
        let watching = this.clone();
        threads.push(thread::spawn(move || watching.watch(&opened)));
        Ok((this, threads))
    }

    pub fn stop(&self) {
        self.stop.store(true, Relaxed);
        drop(self.to_give.lock().unwrap());
        self.for_givers.notify_all();
    }

    /// How many files still have to be done.
    pub fn left(&self) -> u64 {
        self.left.load(Relaxed)
    }

    /// What the thumbnails take on the disk.
    pub fn size(&self) -> u64 {
        self.kept.size()
    }

    fn path(&self, entry: &Entry) -> Option<String> {
        self.engine.index.path_of(entry.id).ok().flatten()
    }

    fn make(&self, number: usize) {
        let mut helper = None;
        while !self.stop.load(Relaxed) {
            let may_work = self.engine.online()
                && self.fetcher.unused_for() >= UNUSED
                && self.to_give.lock().unwrap().is_empty();
            let Some(entry) = may_work.then(|| self.next(number)).flatten() else {
                helper = None;
                thread::sleep(Duration::from_millis(500));
                continue;
            };
            let Some(path) = self.path(&entry) else {
                continue;
            };
            let (version, place) = (tag(&entry), place(&path, entry.item.version()));
            if matches!(self.kept.take_over(entry.id, version, place), Ok(true)) {
                self.done();
                continue;
            }
            if helper.is_none() {
                helper = Helper::start(&self.program).ok();
            }
            let Some(running) = &mut helper else {
                thread::sleep(Duration::from_secs(5));
                continue;
            };
            self.fetcher.set_quiet(number, Some(entry.id));
            let path = format!("{}:\\{path}", self.letter);
            let answer = running.make(&path, PATIENCE, &self.stop);
            self.fetcher.set_quiet(number, None);
            let picture = match answer {
                Answer::Stopped => break,
                Answer::Made(picture) => Some(picture),
                Answer::Lost => {
                    helper = None;
                    None
                }
                _ => None,
            };
            // Something that Windows can't show or that breaks the helper is not tried again
            // until the file changes. A connection that was lost says nothing about the file,
            // and neither does one that changed in the meantime.
            let current = self.engine.index.by_id(entry.id).ok().flatten();
            let is_same = current.is_some_and(|current| tag(&current) == version);
            if is_same && (picture.is_some() || self.engine.online()) {
                let _ = self.kept.put(entry.id, version, place, picture.as_deref());
                self.done();
            }
        }
    }

    fn done(&self) {
        let _ = self
            .left
            .fetch_update(Relaxed, Relaxed, |left| left.checked_sub(1));
    }

    /// The next file without a thumbnail. The newest ones come first.
    fn next(&self, number: usize) -> Option<Entry> {
        let mut queue = self.queue.lock().unwrap();
        queue.busy[number] = None;
        if queue.files.is_empty() && queue.refill.is_none_or(|at| at <= Instant::now()) {
            let has_room = space(&self.folder).is_ok_and(|(_, free)| free > KEEP_FREE);
            let done = self.kept.done().ok().filter(|_| has_room);
            let found = done.and_then(|done| {
                let is_wanted = |entry: &Entry| {
                    has_thumbnail(entry)
                        && done.get(&entry.id) != Some(&tag(entry))
                        && !queue.busy.contains(&Some(entry.id))
                };
                self.engine.index.files(is_wanted).ok()
            });
            if found.as_ref().is_some_and(Vec::is_empty) {
                self.clean(&mut queue);
            }
            let mut found = found.unwrap_or_default();
            found.sort_unstable_by(|a, b| b.cmp(a));
            let busy = queue.busy.iter().flatten().count();
            self.left.store((found.len() + busy) as u64, Relaxed);
            let again = if busy == 0 { AGAIN } else { AGAIN_SOON };
            queue.refill = found.is_empty().then(|| Instant::now() + again);
            queue.files = found.iter().take(BATCH).map(|(_, id)| *id).collect();
        }
        while let Some(id) = queue.files.pop_front() {
            if let Ok(Some(entry)) = self.engine.index.by_id(id) {
                queue.busy[number] = Some(id);
                return Some(entry);
            }
        }
        None
    }

    fn clean(&self, queue: &mut Queue) {
        // Without the first folder, there is nothing to count yet.
        let root = self.engine.index.by_id(ROOT).ok().flatten();
        let has_started = root.is_some_and(|root| root.listed > 0);
        let is_complete = self.engine.index.totals().is_ok_and(|t| t.unlisted == 0);
        if has_started && is_complete && queue.cleaned.is_none_or(|at| at.elapsed() > CLEAN) {
            queue.cleaned = Some(Instant::now());
            // If it can't be read, that says nothing about the file.
            let exists = |id| !matches!(self.engine.index.by_id(id), Ok(None));
            let _ = self.kept.clean(exists);
        }
    }

    /// Lines up the thumbnails of every folder that is opened.
    fn watch(&self, opened: &Receiver<i64>) {
        let mut seen: HashMap<i64, i64> = HashMap::new();
        while !self.stop.load(Relaxed) {
            let Ok(folder) = opened.recv_timeout(Duration::from_millis(500)) else {
                continue;
            };
            let time = now();
            seen.retain(|_, at| time - *at < REMEMBER.as_millis() as i64);
            if seen.insert(folder, time).is_some() {
                continue;
            }
            let mut files = Vec::new();
            let _ = self.engine.index.children(folder, None, |entry| {
                if !entry.is_dir() && has_thumbnail(&entry) {
                    files.push(entry);
                }
                true
            });
            files.retain(|entry| self.is_kept(entry));
            if files.is_empty() {
                continue;
            }
            let left: HashSet<i64> = files.iter().map(|entry| entry.id).collect();
            self.fetcher.show(folder, left.clone());
            let order = both_orders(&mut files);
            let mut to_give = self.to_give.lock().unwrap();
            to_give.retain(|other| other.folder != folder);
            to_give.push_front(ToGive {
                folder,
                left,
                order,
                late: VecDeque::new(),
            });
            drop(to_give);
            self.for_givers.notify_all();
        }
    }

    fn is_kept(&self, entry: &Entry) -> bool {
        let version = tag(entry);
        self.kept.has(entry.id, version) || {
            // After a new index, it may not know yet which file this belongs to.
            let place = self
                .path(entry)
                .map(|path| place(&path, entry.item.version()));
            let taken = place.map(|place| self.kept.take_over(entry.id, version, place));
            matches!(taken, Some(Ok(true))) && self.kept.has(entry.id, version)
        }
    }

    /// The next file to give a thumbnail of.
    fn next_to_give(&self, to_give: &mut VecDeque<ToGive>) -> Option<i64> {
        while let Some(ToGive {
            folder,
            left,
            order,
            late,
        }) = to_give.front_mut()
        {
            let mut wanted = iter::from_fn(|| self.fetcher.wanted(*folder));
            let next = wanted.find(|file| left.contains(file));
            let next = next.or_else(|| {
                while let Some(file) = order.pop_front() {
                    if self.fetcher.was_opened(*folder, file) {
                        late.push_back(file);
                    } else if left.contains(&file) {
                        return Some(file);
                    }
                }
                iter::from_fn(|| late.pop_front()).find(|file| left.contains(file))
            });
            if let Some(file) = next {
                left.remove(&file);
                return next;
            }
            self.fetcher.shown(*folder);
            to_give.pop_front();
        }
        None
    }

    fn give(&self) {
        // Starting takes so long that Windows would read the first photos itself in the meantime.
        let mut helper = Helper::start(&self.program).ok();
        while !self.stop.load(Relaxed) {
            let mut to_give = self.to_give.lock().unwrap();
            let Some(file) = self.next_to_give(&mut to_give) else {
                let (to_give, wait) = self.for_givers.wait_timeout(to_give, REPLACE).unwrap();
                drop(to_give);
                if wait.timed_out() {
                    helper = Helper::start(&self.program).ok();
                }
                continue;
            };
            drop(to_give);
            // It may have waited here for a while.
            let Ok(Some(entry)) = self.engine.index.by_id(file) else {
                continue;
            };
            let picture = self.kept.get(file, tag(&entry));
            let Some((path, picture)) = self.path(&entry).zip(picture) else {
                continue;
            };
            if helper.is_none() {
                helper = Helper::start(&self.program).ok();
            }
            if let Some(running) = &mut helper {
                let path = format!("{}:\\{path}", self.letter);
                let original = Original {
                    size: entry.item.size,
                    written: entry.item.written,
                };
                let (patience, stop) = (PATIENCE_TO_GIVE, &self.stop);
                let answer = running.give(&path, original, &picture, patience, stop);
                if matches!(answer, Answer::Lost) {
                    helper = None;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{index::Index, nas::Nas};
    use std::fs;

    #[test]
    fn a_picture_is_made_by_one_helper_at_a_time() {
        let folder = std::env::temp_dir().join(format!("neardisk-queue-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(folder.join("share")).unwrap();
        fs::write(folder.join(r"share\photo.jpg"), "photo").unwrap();
        fs::write(folder.join(r"share\text.txt"), "text").unwrap();
        let share = folder.join("share").to_str().unwrap().to_string();
        let index = Index::open(&folder.join("index.db"), &share).unwrap();
        let engine = Engine::new(index, Nas::new(&share));
        let photo = engine.find("photo.jpg").unwrap();
        let thumbnails = Thumbnails {
            fetcher: Fetcher::new(engine.clone(), None),
            kept: Kept::open(&folder, 1).unwrap(),
            engine,
            folder: folder.clone(),
            letter: 'N',
            program: PathBuf::new(),
            queue: Mutex::default(),
            left: AtomicU64::new(0),
            to_give: Mutex::default(),
            for_givers: Condvar::new(),
            stop: AtomicBool::new(false),
        };
        let next = |number| thumbnails.next(number).map(|entry| entry.id);
        let look_again = || thumbnails.queue.lock().unwrap().refill = None;
        assert_eq!(next(0), Some(photo.id));
        assert_eq!(next(1), None);
        assert_eq!(thumbnails.left(), 1);
        // The first one gave up on it, for example because the NAS was gone.
        look_again();
        assert_eq!(next(1), None);
        assert_eq!(next(0), None);
        look_again();
        assert_eq!(next(0), Some(photo.id));
        thumbnails.kept.put(photo.id, tag(&photo), 1, None).unwrap();
        look_again();
        assert_eq!(next(0), None);
        assert_eq!(next(1), None);
        assert_eq!(thumbnails.left(), 0);
        drop(thumbnails);
        fs::remove_dir_all(folder).unwrap();
    }
}
