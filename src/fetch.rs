//! Getting file contents: from memory, from the cache on this PC, or from the NAS.
//!
//! A program usually asks for one small piece and waits for it, which leaves a network
//! connection idle most of the time. So this looks at what is being read, and gets what comes
//! next early and in parallel: the rest of the file, or the next files in the folder.

use crate::{
    cache::{BLOCK, Cache, Key, tag},
    engine::Engine,
    index::{Entry, now},
    nas::{Buffer, NasFile, Version, is_offline},
};
use std::{
    collections::{HashMap, VecDeque},
    io,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicI64, Ordering::Relaxed},
        mpsc::{Receiver, SyncSender, sync_channel},
    },
    thread,
    time::{Duration, Instant},
};

/// Blocks to read ahead at once. In testing, about 4 MB on the way kept a connection full.
const THREADS: usize = 16;
/// More small files than this at once made a NAS slower, not faster.
const FILES_AT_ONCE: usize = 8;
/// How far to read ahead in one file.
const AHEAD: u64 = 8 << 20;
/// Files up to this size are read as a whole as soon as they are used.
const WHOLE: u64 = 1 << 20;
/// Files up to this size are read early when the rest of their folder is being read.
const EARLY: u64 = 8 << 20;
/// How much to read ahead in a folder.
const EARLY_FILES: usize = 32;
const EARLY_BYTES: u64 = 16 << 20;
/// Files read shortly after each other belong together.
const TOGETHER: Duration = Duration::from_secs(2);
/// Blocks to keep in memory while files are being read.
const MEMORY: usize = 64 << 20;
const FORGET_AFTER: Duration = Duration::from_secs(20);
/// The NAS is asked whether a file is still the same every time it is opened, and again after
/// this long (ms). For the next files in a folder, that is done early as well.
const TRUST: i64 = 2_000;
/// From this many files on, a program is going through a folder.
const WALK: usize = 3;
/// VeraCrypt puts the old date back after changing a container. That is noticed while NearDisk
/// runs, but not afterwards, so these are not kept.
const KEEPS_DATE: [&str; 2] = [".hc", ".tc"];

type Block = Arc<Buffer>;

#[derive(Clone, Copy, Debug)]
enum Failure {
    /// The file is not the version that the index describes.
    Changed,
    Os(i32),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        // ERROR_READ_FAULT, for the few errors that have no code.
        Self::Os(error.raw_os_error().unwrap_or(30))
    }
}

/// One version of a file that is being read.
struct Source {
    entry: Entry,
    tag: i64,
    /// Below the share, without a leading backslash.
    path: String,
    file: Mutex<Option<Arc<NasFile>>>,
    /// When this was last known to be the current version.
    checked: AtomicI64,
    closed: AtomicBool,
    /// Whether it was requested to be kept open.
    held: AtomicBool,
}

impl Source {
    fn new(entry: Entry, path: String) -> Arc<Self> {
        Arc::new(Self {
            tag: tag(&entry),
            entry,
            path,
            file: Mutex::default(),
            checked: AtomicI64::new(0),
            closed: AtomicBool::new(false),
            held: AtomicBool::new(false),
        })
    }

    fn key(&self, block: u32) -> Key {
        Key {
            file: self.entry.id,
            tag: self.tag,
            block,
        }
    }

    fn size(&self) -> u64 {
        self.entry.item.size
    }

    fn blocks(&self) -> u32 {
        u32::try_from(self.size().div_ceil(BLOCK as u64)).unwrap_or(u32::MAX)
    }
}

/// Follows how a program goes through a file.
#[derive(Default)]
struct Pattern {
    /// Where it would continue.
    next: u64,
    /// How much it read in order until now.
    run: u64,
    /// The first block that was not requested early yet.
    ahead: u32,
}

impl Pattern {
    /// Returns up to where to read ahead.
    fn advance(&mut self, start: u64, end: u64) -> u64 {
        // Programs with several reads at once don't always send them in order.
        let near = start.abs_diff(self.next) <= 4 * BLOCK as u64;
        if near {
            self.run += end - start;
            self.next = self.next.max(end);
        } else {
            self.run = 0;
            self.next = end;
            self.ahead = 0;
        }
        // Start small, because many programs only look at the beginning.
        self.next + (self.run * 2).min(AHEAD)
    }

    fn in_order(&self) -> bool {
        self.run > 0
    }
}

/// A file that a program has open.
pub struct Reader {
    entry: Entry,
    path: String,
    /// Whether it can be a running program.
    execute: bool,
    source: Mutex<Option<Arc<Source>>>,
    pattern: Mutex<Pattern>,
}

impl Reader {
    /// `path` is below the share, without a leading backslash.
    pub fn new(entry: Entry, path: String, execute: bool) -> Self {
        Self {
            entry,
            path,
            execute,
            source: Mutex::default(),
            pattern: Mutex::default(),
        }
    }
}

impl Reader {
    /// Lets go of an outdated version.
    fn start_over(&self, old: &Arc<Source>) {
        old.closed.store(true, Relaxed);
        let mut slot = self.source.lock().unwrap();
        // Another thread may have done this already.
        if slot.as_ref().is_some_and(|source| Arc::ptr_eq(source, old)) {
            *slot = None;
            *self.pattern.lock().unwrap() = Pattern::default();
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if let Some(source) = &*self.source.lock().unwrap() {
            source.closed.store(true, Relaxed);
        }
    }
}

/// A block that one thread is getting, and others may wait for.
#[derive(Default)]
struct Slot {
    result: Mutex<Option<Result<Block, Failure>>>,
    done: Condvar,
}

enum Cell {
    Loading(Arc<Slot>),
    Ready { data: Block, used: u64 },
}

/// The files of one folder being read one after another.
struct Stream {
    last: Instant,
    count: usize,
    /// The first name.
    from: String,
    /// Continue after this name.
    until: String,
    ended: bool,
}

enum Job {
    /// One block of an open file.
    Block(Arc<Source>, u32),
    /// A whole small file that is probably next.
    File(Arc<Source>),
    /// Keeps a program open on the NAS while it runs, so that nobody replaces it there. That
    /// would happen by itself without the cache.
    Hold(Arc<Source>),
}

#[derive(Default)]
struct State {
    memory: HashMap<Key, Cell>,
    bytes: usize,
    /// Counts uses, to know which blocks were used last.
    clock: u64,
    jobs: VecDeque<Job>,
    files: usize,
    streams: HashMap<i64, Stream>,
    /// When files that nobody opened yet were checked.
    early: HashMap<Key, i64>,
    last_use: Option<Instant>,
}

pub struct Fetcher {
    engine: Arc<Engine>,
    cache: Option<Cache>,
    state: Mutex<State>,
    work: Condvar,
    /// Blocks on their way to the cache.
    keep: SyncSender<(Key, Block)>,
    kept: Mutex<Option<Receiver<(Key, Block)>>>,
    stop: AtomicBool,
    trust: i64,
}

impl Fetcher {
    pub fn new(engine: Arc<Engine>, cache: Option<Cache>) -> Arc<Self> {
        let (keep, kept) = sync_channel(128);
        Arc::new(Self {
            engine,
            cache,
            state: Mutex::default(),
            work: Condvar::new(),
            keep,
            kept: Mutex::new(Some(kept)),
            stop: AtomicBool::new(false),
            trust: TRUST,
        })
    }

    pub fn start(self: &Arc<Self>) -> Vec<thread::JoinHandle<()>> {
        let mut threads: Vec<_> = (0..THREADS)
            .map(|_| {
                let fetcher = self.clone();
                thread::spawn(move || fetcher.work())
            })
            .collect();
        if let Some(kept) = self.kept.lock().unwrap().take() {
            let fetcher = self.clone();
            threads.push(thread::spawn(move || fetcher.store(&kept)));
        }
        threads
    }

    pub fn stop(&self) {
        self.stop.store(true, Relaxed);
        // Taking the lock makes sure that no thread misses this between checking and waiting.
        drop(self.state.lock().unwrap());
        self.work.notify_all();
    }

    /// Bytes in the cache on this PC.
    pub fn cached(&self) -> u64 {
        self.cache.as_ref().map_or(0, Cache::used)
    }

    /// Reads part of a file. Returns 0 at the end.
    pub fn read(&self, reader: &Reader, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        self.engine.used();
        let mut result = Err(Failure::Changed);
        for _ in 0..4 {
            let source = self.source(reader);
            result = self.read_version(&source, reader, buffer, offset);
            if !matches!(result, Err(Failure::Changed)) {
                break;
            }
            reader.start_over(&source);
        }
        match result {
            Ok(read) => Ok(read),
            // It changes faster than we can follow. Pass on whatever is there right now.
            Err(Failure::Changed) => self
                .engine
                .nas
                .open_buffered(&reader.path)?
                .read_at(buffer, offset),
            Err(Failure::Os(code)) => {
                let error = io::Error::from_raw_os_error(code);
                self.engine.report(&error);
                if is_offline(&error)
                    && let Some(source) = &*reader.source.lock().unwrap()
                {
                    // Try a fresh connection next time.
                    *source.file.lock().unwrap() = None;
                }
                Err(error)
            }
        }
    }

    /// The version that this program is reading. It stays the same until that one turns out to be
    /// outdated, so that a program doesn't get a mix of old and new.
    fn source(&self, reader: &Reader) -> Arc<Source> {
        let mut slot = reader.source.lock().unwrap();
        slot.get_or_insert_with(|| {
            let current = self.engine.index.by_id(reader.entry.id).ok().flatten();
            let entry = current.unwrap_or_else(|| reader.entry.clone());
            Source::new(entry, reader.path.clone())
        })
        .clone()
    }

    fn read_version(
        &self,
        source: &Arc<Source>,
        reader: &Reader,
        buffer: &mut [u8],
        offset: u64,
    ) -> Result<usize, Failure> {
        let size = source.size();
        if offset >= size || buffer.is_empty() {
            // The index may not know yet that the file has grown.
            self.check(source, None)?;
            return Ok(0);
        }
        let end = size.min(offset + buffer.len() as u64);
        let block = |at: u64| (at / BLOCK as u64) as u32;
        let (first, last) = (block(offset), block(end - 1));
        self.check(source, Some(first))?;
        if reader.execute && !source.held.swap(true, Relaxed) {
            let mut state = self.state.lock().unwrap();
            state.jobs.push_back(Job::Hold(source.clone()));
            drop(state);
            self.wake(1);
        }

        let (until, keep) = {
            let mut pattern = reader.pattern.lock().unwrap();
            let mut until = pattern.advance(offset, end);
            if size <= WHOLE {
                until = size;
            }
            let until = block(until.min(size) - 1).max(last);
            let from = pattern.ahead.max(first + 1);
            pattern.ahead = pattern.ahead.max(until + 1);
            let keep = !pattern.in_order();
            if from <= until {
                self.request(source, from..=until, last);
            }
            (until, keep)
        };
        if offset == 0 && size <= EARLY {
            self.read_folder_ahead(source);
        }
        debug_assert!(until >= last);

        let mut copied = 0;
        for number in first..=last {
            let data = self.block(source, number, keep)?;
            let start = u64::from(number) * BLOCK as u64;
            let from = offset.max(start);
            let to = end.min(start + BLOCK as u64);
            let part = &data[(from - start) as usize..(to - start) as usize];
            buffer[copied..copied + part.len()].copy_from_slice(part);
            copied += part.len();
        }
        Ok(copied)
    }

    /// Makes sure that this is still the current version before anything cached is used. The NAS
    /// does not report every edit, so this has to ask.
    fn check(&self, source: &Source, block: Option<u32>) -> Result<(), Failure> {
        let checked = source.checked.load(Relaxed);
        if now() - checked <= self.trust || !self.engine.online() {
            // Without the NAS, the cache is the best there is.
            return Ok(());
        }
        let first = checked == 0;
        if first {
            let early = self.state.lock().unwrap().early.remove(&source.key(0));
            if let Some(early) = early.filter(|early| now() - early <= self.trust) {
                source.checked.store(early, Relaxed);
                return Ok(());
            }
            if block.is_some_and(|block| !self.has(source.key(block))) {
                // It has to be opened on the NAS anyway, and is compared then.
                return Ok(());
            }
        }
        match self.ask(source) {
            Err(Failure::Os(code)) => {
                let error = io::Error::from_raw_os_error(code);
                if is_offline(&error) {
                    self.engine.report(&error);
                    return Ok(());
                }
                self.engine.read_soon(source.entry.parent, Duration::ZERO);
                if first {
                    return Err(Failure::Os(code));
                }
                // Like on a local drive, a program that was already reading a file can finish
                // that when it is deleted.
                source.checked.store(now(), Relaxed);
                Ok(())
            }
            result => result,
        }
    }

    /// Asks the NAS whether this is still the current version.
    fn ask(&self, source: &Source) -> Result<(), Failure> {
        let time = now();
        let version = self.engine.nas.version(&source.path)?;
        self.compare(source, version)?;
        source.checked.store(time, Relaxed);
        Ok(())
    }

    fn compare(&self, source: &Source, version: Version) -> Result<(), Failure> {
        if version != source.entry.item.version() {
            self.engine.correct(&source.entry, version);
            return Err(Failure::Changed);
        }
        // Something else can have found out about a change that size and date don't show.
        match self.engine.index.by_id(source.entry.id) {
            Ok(Some(entry)) if tag(&entry) != source.tag => Err(Failure::Changed),
            _ => Ok(()),
        }
    }

    fn has(&self, key: Key) -> bool {
        self.state.lock().unwrap().memory.contains_key(&key)
            || self
                .cache
                .as_ref()
                .is_some_and(|cache| cache.contains(&self.engine.index, key))
    }

    /// Has blocks fetched in the background. Those up to `needed` are being waited for.
    fn request(&self, source: &Arc<Source>, blocks: std::ops::RangeInclusive<u32>, needed: u32) {
        let mut state = self.state.lock().unwrap();
        let (urgent, early): (Vec<u32>, Vec<u32>) = blocks
            .filter(|&block| !state.memory.contains_key(&source.key(block)))
            .partition(|&block| block <= needed);
        for block in urgent.into_iter().rev() {
            state.jobs.push_front(Job::Block(source.clone(), block));
        }
        for block in early {
            state.jobs.push_back(Job::Block(source.clone(), block));
        }
        let jobs = state.jobs.len();
        drop(state);
        self.wake(jobs);
    }

    /// Gets the next files in a folder early when a program is going through it.
    fn read_folder_ahead(&self, source: &Source) {
        let time = Instant::now();
        let folder = source.entry.parent;
        let mut state = self.state.lock().unwrap();
        let recent = state.streams.values().filter(|s| time - s.last < TOGETHER);
        // Someone who copies a folder tree goes on in the next folder in the same way.
        let before = recent.map(|s| s.count).max().unwrap_or(0) / 2;
        state.streams.retain(|_, s| time - s.last < TOGETHER);
        let name = &source.entry.item.name;
        let stream = state.streams.entry(folder).or_insert_with(|| Stream {
            last: time,
            count: before,
            from: name.clone(),
            until: String::new(),
            ended: false,
        });
        if *name == stream.from {
            // Going through it once more.
            stream.until.clear();
            stream.ended = false;
        }
        stream.last = time;
        stream.count += 1;
        if stream.count < WALK || stream.ended {
            return;
        }
        if stream.until.is_empty() || crate::index::fold(name) > crate::index::fold(&stream.until) {
            stream.until.clone_from(name);
        }
        let (count, mut until) = (stream.count, stream.until.clone());
        let waiting = |state: &State| {
            let files = state.jobs.iter().filter_map(|job| match job {
                Job::File(source) => Some(source.size()),
                _ => None,
            });
            files.fold((0, 0), |(n, bytes), size| (n + 1, bytes + size))
        };
        let (mut files, mut bytes) = waiting(&state);
        let limit = (count * 2).min(EARLY_FILES);
        if files >= limit.div_ceil(2) {
            return;
        }
        drop(state);

        let prefix = source.path.rsplit_once('\\').map_or("", |(path, _)| path);
        let mut found = Vec::new();
        let mut looked = 0;
        let ended = self
            .engine
            .index
            .children(folder, Some(&until.clone()), |entry| {
                if files >= limit || bytes >= EARLY_BYTES || looked >= 256 {
                    return false;
                }
                looked += 1;
                until.clone_from(&entry.item.name);
                if !entry.is_dir() && (1..=EARLY).contains(&entry.item.size) {
                    files += 1;
                    bytes += entry.item.size;
                    let path = if prefix.is_empty() {
                        entry.item.name.clone()
                    } else {
                        format!("{prefix}\\{}", entry.item.name)
                    };
                    found.push(Source::new(entry, path));
                }
                true
            })
            .unwrap_or(true);

        let mut state = self.state.lock().unwrap();
        if let Some(stream) = state.streams.get_mut(&folder) {
            stream.until = until;
            stream.ended = ended;
        }
        state.jobs.extend(found.into_iter().map(Job::File));
        let jobs = state.jobs.len();
        drop(state);
        self.wake(jobs);
    }

    fn wake(&self, jobs: usize) {
        for _ in 0..jobs.min(THREADS) {
            self.work.notify_one();
        }
    }

    /// Returns a block from memory, or gets it. Waits if another thread is already doing that.
    fn block(&self, source: &Source, number: u32, keep: bool) -> Result<Block, Failure> {
        let key = source.key(number);
        let mut state = self.state.lock().unwrap();
        state.clock += 1;
        state.last_use = Some(Instant::now());
        let clock = state.clock;
        match state.memory.get_mut(&key) {
            Some(Cell::Ready { data, used }) => {
                *used = clock;
                return Ok(data.clone());
            }
            Some(Cell::Loading(slot)) => {
                let slot = slot.clone();
                drop(state);
                let mut result = slot.result.lock().unwrap();
                loop {
                    if let Some(result) = &*result {
                        return result.clone();
                    }
                    result = slot.done.wait(result).unwrap();
                }
            }
            None => {}
        }
        let slot = Arc::new(Slot::default());
        state.memory.insert(key, Cell::Loading(slot.clone()));
        drop(state);

        /// Tells the others how it went, also if something panics.
        struct Finish<'a>(&'a Fetcher, Key, Arc<Slot>, Result<Block, Failure>);
        impl Drop for Finish<'_> {
            fn drop(&mut self) {
                self.0.finish(self.1, self.3.clone());
                *self.2.result.lock().unwrap() = Some(self.3.clone());
                self.2.done.notify_all();
            }
        }
        let mut finish = Finish(self, key, slot, Err(Failure::Os(30)));
        finish.3 = self.load(source, number, keep);
        finish.3.clone()
    }

    fn finish(&self, key: Key, result: Result<Block, Failure>) {
        let mut state = self.state.lock().unwrap();
        let Ok(data) = result else {
            state.memory.remove(&key);
            return;
        };
        state.bytes += data.len();
        let used = state.clock;
        state.memory.insert(key, Cell::Ready { data, used });
        if state.bytes > MEMORY {
            state.forget(MEMORY * 3 / 4);
        }
    }

    fn load(&self, source: &Source, number: u32, keep: bool) -> Result<Block, Failure> {
        let key = source.key(number);
        if let Some(cache) = &self.cache
            && let Some((data, old)) = cache.get(&self.engine.index, key)
        {
            let data = Arc::new(data);
            if old {
                let _ = self.keep.try_send((key, data.clone()));
            }
            return Ok(data);
        }
        let start = u64::from(number) * BLOCK as u64;
        let length = (source.size() - start).min(BLOCK as u64) as usize;
        let data = self.open(source)?.read_block(start, length)?;
        if data.len() != length {
            return Err(Failure::Changed);
        }
        let data = Arc::new(data);
        // Streaming one huge file should not push everything else out of the cache.
        let largest = self.cache.as_ref().map(Cache::largest_file);
        let name = source.entry.item.name.to_lowercase();
        if largest.is_some_and(|largest| keep || source.size() <= largest)
            && !KEEPS_DATE.iter().any(|end| name.ends_with(end))
        {
            // If the disk can't keep up, the program should not have to wait for it.
            let _ = self.keep.try_send((key, data.clone()));
        }
        Ok(data)
    }

    /// Opens the file on the NAS, if that wasn't done yet, and checks that it is this version.
    fn open(&self, source: &Source) -> Result<Arc<NasFile>, Failure> {
        let mut slot = source.file.lock().unwrap();
        if let Some(file) = &*slot {
            return Ok(file.clone());
        }
        if !self.engine.online() {
            return Err(Failure::Os(1232)); // host unreachable
        }
        let time = now();
        let file = if source.entry.stamp == 0 {
            // A virus scanner often reads the whole file first. This way, Windows remembers what
            // it read, and it doesn't have to come from the NAS twice.
            self.engine.nas.open_buffered(&source.path)
        } else {
            // What Windows remembers could be from before the change.
            self.engine.nas.open(&source.path)
        }
        .inspect_err(|_| {
            self.engine.read_soon(source.entry.parent, Duration::ZERO);
        })?;
        self.compare(source, file.version()?)?;
        let file = Arc::new(file);
        *slot = Some(file.clone());
        source.checked.store(time, Relaxed);
        Ok(file)
    }

    fn work(&self) {
        let mut state = self.state.lock().unwrap();
        while !self.stop.load(Relaxed) {
            // Blocks of open files come first. Someone is waiting for those, or almost.
            let next = state
                .jobs
                .iter()
                .position(|job| !matches!(job, Job::File(_)))
                .or_else(|| (state.files < FILES_AT_ONCE && !state.jobs.is_empty()).then_some(0));
            let Some(job) = next.and_then(|at| state.jobs.remove(at)) else {
                state = self.work.wait(state).unwrap();
                continue;
            };
            let is_file = matches!(job, Job::File(_));
            state.files += usize::from(is_file);
            drop(state);
            match job {
                Job::Block(source, number) => {
                    if !source.closed.load(Relaxed) && !self.has(source.key(number)) {
                        let _ = self.block(&source, number, false);
                    }
                }
                Job::File(source) => {
                    let _ = self.read_early(&source);
                }
                Job::Hold(source) => {
                    if !source.closed.load(Relaxed) && self.open(&source).is_err() {
                        // Try again with the next read.
                        source.held.store(false, Relaxed);
                    }
                }
            }
            state = self.state.lock().unwrap();
            if is_file {
                state.files -= 1;
                self.work.notify_one();
            }
        }
    }

    /// Gets a whole file that nobody opened yet, and checks what was already cached.
    fn read_early(&self, source: &Source) -> Result<(), Failure> {
        for number in 0..source.blocks() {
            if self.stop.load(Relaxed) {
                return Ok(());
            }
            if !self.has(source.key(number)) {
                self.block(source, number, false)?;
            }
        }
        if source.checked.load(Relaxed) == 0 {
            self.ask(source)?;
        }
        let checked = source.checked.load(Relaxed);
        let mut state = self.state.lock().unwrap();
        if state.early.len() > 4 * EARLY_FILES {
            state.early.retain(|_, time| now() - *time <= self.trust);
        }
        state.early.insert(source.key(0), checked);
        Ok(())
    }

    /// Writes blocks to the cache, a few at a time.
    fn store(&self, kept: &Receiver<(Key, Block)>) {
        while !self.stop.load(Relaxed) {
            if let Ok(first) = kept.recv_timeout(Duration::from_millis(500)) {
                let mut batch = vec![first];
                batch.extend(kept.try_iter().take(63));
                if let Some(cache) = &self.cache {
                    // A full disk only means that nothing new is kept.
                    let _ = cache.put(&self.engine.index, &batch);
                }
                continue;
            }
            let mut state = self.state.lock().unwrap();
            if state.last_use.is_some_and(|t| t.elapsed() > FORGET_AFTER) {
                state.forget(0);
                state.memory.shrink_to_fit();
                state.last_use = None;
            }
        }
    }
}

impl State {
    /// Drops the blocks from memory that were used longest ago, until `bytes` are left.
    fn forget(&mut self, bytes: usize) {
        let mut all: Vec<_> = self
            .memory
            .iter()
            .filter_map(|(key, cell)| match cell {
                Cell::Ready { data, used } => Some((*used, *key, data.len())),
                Cell::Loading(_) => None,
            })
            .collect();
        all.sort_unstable_by_key(|(used, ..)| *used);
        for (_, key, length) in all {
            if self.bytes <= bytes {
                break;
            }
            self.memory.remove(&key);
            self.bytes -= length;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{engine::join, index::Index, nas::Nas};
    use std::{fs, os::windows::fs::OpenOptionsExt, path::PathBuf};

    struct Fixture {
        folder: PathBuf,
        engine: Arc<Engine>,
        fetcher: Arc<Fetcher>,
        threads: Vec<thread::JoinHandle<()>>,
    }

    /// Bytes that differ from place to place and from file to file.
    fn contents(seed: u64, length: usize) -> Vec<u8> {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut data = Vec::with_capacity(length + 8);
        while data.len() < length {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            data.extend(state.to_le_bytes());
        }
        data.truncate(length);
        data
    }

    impl Fixture {
        /// With `trust` below zero, everything cached is checked again on every open.
        fn new(name: &str, trust: i64, files: &[(&str, usize)]) -> Self {
            let folder =
                std::env::temp_dir().join(format!("neardisk-fetch-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&folder);
            fs::create_dir_all(folder.join("share")).unwrap();
            for (i, (name, length)) in files.iter().enumerate() {
                let path = folder.join("share").join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, contents(i as u64, *length)).unwrap();
            }
            let share = folder.join("share").to_str().unwrap().to_string();
            let index = Index::open(&folder.join("cache/index.db"), &share).unwrap();
            let cache = Cache::open(folder.join("cache"), 4 << 30, &index).unwrap();
            let engine = Engine::new(index, Nas::new(&share));
            let mut fetcher = Fetcher::new(engine.clone(), Some(cache));
            Arc::get_mut(&mut fetcher).unwrap().trust = trust;
            Self {
                threads: fetcher.start(),
                folder,
                engine,
                fetcher,
            }
        }

        fn open(&self, path: &str) -> Reader {
            Reader::new(self.engine.find(path).unwrap(), path.into(), false)
        }

        fn read(&self, path: &str, offset: u64, length: usize) -> Vec<u8> {
            let mut buffer = vec![0; length];
            let read = self.fetcher.read(&self.open(path), &mut buffer, offset);
            buffer.truncate(read.unwrap());
            buffer
        }

        fn share(&self, path: &str) -> PathBuf {
            self.folder.join("share").join(path)
        }

        fn has(&self, path: &str, block: u32) -> bool {
            let source = Source::new(self.engine.find(path).unwrap(), path.into());
            self.fetcher.has(source.key(block))
        }

        fn on_disk(&self, path: &str, block: u32) -> bool {
            let source = Source::new(self.engine.find(path).unwrap(), path.into());
            let cache = self.fetcher.cache.as_ref().unwrap();
            cache.contains(&self.engine.index, source.key(block))
        }

        fn wait_until(&self, what: &str, mut done: impl FnMut() -> bool) {
            let end = Instant::now() + Duration::from_secs(15);
            while !done() {
                assert!(Instant::now() < end, "timed out: {what}");
                thread::sleep(Duration::from_millis(10));
            }
        }

        fn forget_memory(&self) {
            self.fetcher.state.lock().unwrap().forget(0);
        }

        fn finish(self) {
            self.fetcher.stop();
            join(self.threads, Duration::from_secs(10)).unwrap();
            drop((self.fetcher, self.engine));
            fs::remove_dir_all(self.folder).unwrap();
        }
    }

    #[test]
    fn many_readers_always_get_the_right_bytes() {
        let sizes = [
            0,
            1,
            4095,
            4096,
            BLOCK - 1,
            BLOCK,
            BLOCK + 1,
            5 * BLOCK + 77,
            20 * BLOCK,
        ];
        let names: Vec<String> = (0..sizes.len()).map(|i| format!("f{i}")).collect();
        let files: Vec<_> = names.iter().map(String::as_str).zip(sizes).collect();
        let fixture = Fixture::new("random", TRUST, &files);
        let expected: Vec<_> = (0..sizes.len())
            .map(|i| contents(i as u64, sizes[i]))
            .collect();
        // First from the share, then from memory and disk, then from disk without the share.
        for round in 0..3 {
            if round == 2 {
                fixture.wait_until("everything on disk", || {
                    let blocks = |i: usize| 0..sizes[i].div_ceil(BLOCK) as u32;
                    (0..sizes.len()).all(|i| blocks(i).all(|b| fixture.on_disk(&names[i], b)))
                });
                fixture.forget_memory();
                fixture.engine.set_online(false);
            }
            thread::scope(|scope| {
                for thread in 0..8 {
                    let (fixture, names, expected) = (&fixture, &names, &expected);
                    scope.spawn(move || {
                        let seed = (round * 8 + thread + 1) as u64;
                        let mut state = seed.wrapping_mul(0x2545_F491_4F6C_DD1D);
                        let mut random = |below: usize| {
                            state ^= state << 13;
                            state ^= state >> 7;
                            state ^= state << 17;
                            state as usize % below
                        };
                        for _ in 0..60 {
                            let file = random(names.len());
                            let all = &expected[file];
                            let reader = fixture.open(&names[file]);
                            let mut at = random(all.len() + 1);
                            // Either jump around, or go on where the last read ended.
                            for _ in 0..random(12) {
                                let mut buffer = vec![0; random(3 * BLOCK)];
                                let read = fixture.fetcher.read(&reader, &mut buffer, at as u64);
                                let end = all.len().min(at + buffer.len());
                                assert_eq!(read.unwrap(), end - at);
                                assert!(buffer[..end - at] == all[at..end], "{file} at {at}");
                                at = if random(3) == 0 {
                                    random(all.len() + 1)
                                } else {
                                    end
                                };
                            }
                        }
                    });
                }
            });
            // Read every file once from start to end, so that the next round finds it all.
            for (name, all) in names.iter().zip(&expected) {
                assert!(fixture.read(name, 0, all.len() + 10) == *all);
            }
        }
        fixture.finish();
    }

    #[test]
    fn an_edit_is_noticed_even_if_size_and_date_stay_the_same() {
        let fixture = Fixture::new("edit", -1, &[("a", 3 * BLOCK), ("b", 10)]);
        let path = fixture.share("a");
        assert!(fixture.read("a", 0, 3 * BLOCK) == contents(0, 3 * BLOCK));
        fixture.wait_until("cached", || fixture.on_disk("a", 0));

        let reader = fixture.open("a");
        let date = fs::metadata(&path).unwrap().modified().unwrap();
        for seed in 100..104 {
            // Also with the old contents only on disk, or in memory as well.
            if seed % 2 == 0 {
                fixture.forget_memory();
            }
            let new = contents(seed, 3 * BLOCK);
            fs::write(&path, &new).unwrap();
            let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(date).unwrap();
            drop(file);
            assert!(fixture.read("a", 0, 3 * BLOCK) == new);
            // A program that has it open all the time gets the new contents too.
            let mut buffer = vec![0; 100];
            fixture.fetcher.read(&reader, &mut buffer, 0).unwrap();
            assert!(buffer == new[..100]);
        }
        // Longer, shorter, empty and gone.
        for length in [4 * BLOCK + 5, 7, 0] {
            fs::write(&path, contents(9, length)).unwrap();
            assert!(fixture.read("a", 0, 9 * BLOCK) == contents(9, length));
        }
        fs::write(&path, "back").unwrap();
        assert_eq!(fixture.read("a", 0, 9), b"back");
        let reader = fixture.open("a");
        fs::remove_file(&path).unwrap();
        assert!(fixture.fetcher.read(&reader, &mut [0; 4], 0).is_err());
        fixture.finish();
    }

    #[test]
    fn cached_files_are_not_opened_for_reading() {
        let fixture = Fixture::new("scan", -1, &[("a", 3 * BLOCK)]);
        fixture.read("a", 0, 3 * BLOCK);
        fixture.wait_until("cached", || (0..3).all(|block| fixture.on_disk("a", block)));
        fixture.forget_memory();
        // Nobody can open it for reading like this, but its date can still be looked up.
        let mut lock = None;
        fixture.wait_until("closed by the threads that read ahead", || {
            let mut options = fs::OpenOptions::new();
            let file = options.read(true).share_mode(0).open(fixture.share("a"));
            lock = file.ok();
            lock.is_some()
        });
        assert!(fixture.read("a", 0, 3 * BLOCK) == contents(0, 3 * BLOCK));
        drop(lock);
        fixture.finish();
    }

    #[test]
    fn a_cached_program_is_still_kept_open_while_it_runs() {
        let fixture = Fixture::new("program", TRUST, &[("a.exe", 9000)]);
        fixture.read("a.exe", 0, 9000);
        let entry = fixture.engine.find("a.exe").unwrap();
        let program = Reader::new(entry, "a.exe".into(), true);
        let is_free = || {
            let mut options = fs::OpenOptions::new();
            let file = options.read(true).share_mode(0);
            file.open(fixture.share("a.exe")).is_ok()
        };
        fixture.wait_until("closed", is_free);
        // Looking whether it's free can get in the way of opening it, so it may take a few reads.
        fixture.wait_until("kept open", || {
            fixture.fetcher.read(&program, &mut [0; 100], 0).unwrap();
            thread::sleep(Duration::from_millis(20));
            !is_free()
        });
        drop(program);
        fixture.wait_until("closed again", is_free);
        fixture.finish();
    }

    #[test]
    fn a_reported_change_is_enough_to_read_a_file_again() {
        let fixture = Fixture::new("stamp", TRUST, &[("a", 9000), ("b", 9000), ("x.HC", 9000)]);
        for name in ["a", "b", "x.HC"] {
            fixture.read(name, 0, 9000);
        }
        fixture.wait_until("cached", || {
            fixture.on_disk("a", 0) && fixture.on_disk("b", 0)
        });
        fixture.engine.changed_on_nas("A");
        assert!(!fixture.has("a", 0) && fixture.has("b", 0));
        assert!(fixture.read("a", 0, 9000) == contents(0, 9000));
        fixture.wait_until("cached again", || fixture.on_disk("a", 0));
        // A container that hides its changes is only kept in memory.
        assert!(fixture.has("x.hc", 0) && !fixture.on_disk("x.hc", 0));
        fixture.finish();
    }

    #[test]
    fn going_through_a_cached_folder_notices_edits_too() {
        let names: Vec<String> = (10..40).map(|i| format!("{i}")).collect();
        let files: Vec<_> = names.iter().map(|n| (n.as_str(), 5000)).collect();
        let fixture = Fixture::new("walk", 50, &files);
        for name in &names {
            fixture.read(name, 0, 5000);
        }
        thread::sleep(Duration::from_millis(100));
        for (i, name) in names.iter().enumerate().skip(20) {
            fs::write(fixture.share(name), contents(i as u64 + 500, 5000)).unwrap();
        }
        thread::sleep(Duration::from_millis(100));
        for (i, name) in names.iter().enumerate() {
            let seed = if i < 20 { i } else { i + 500 } as u64;
            assert!(
                fixture.read(name, 0, 5000) == contents(seed, 5000),
                "{name}"
            );
        }
        fixture.finish();
    }

    #[test]
    fn reads_the_rest_of_a_file_early_but_not_after_a_glance() {
        let files = [
            ("film", 60 * BLOCK),
            ("glance", 60 * BLOCK),
            ("jump", 60 * BLOCK),
        ];
        let fixture = Fixture::new("ahead", TRUST, &files);
        let reader = fixture.open("film");
        let mut buffer = vec![0; BLOCK];
        for block in 0..8 {
            let offset = block * BLOCK as u64;
            fixture.fetcher.read(&reader, &mut buffer, offset).unwrap();
        }
        fixture.wait_until("blocks that were not asked for", || fixture.has("film", 16));

        let reader = fixture.open("glance");
        fixture
            .fetcher
            .read(&reader, &mut buffer[..4096], 0)
            .unwrap();
        let reader = fixture.open("jump");
        let offset = 30 * BLOCK as u64;
        fixture
            .fetcher
            .read(&reader, &mut buffer[..4096], offset)
            .unwrap();
        thread::sleep(Duration::from_millis(200));
        assert!(!fixture.has("glance", 2));
        assert!(fixture.has("jump", 30) && !fixture.has("jump", 31));
        fixture.finish();
    }

    #[test]
    fn reads_the_rest_of_a_folder_early_once_it_is_clear_that_helps() {
        let names: Vec<String> = (10..60).map(|i| format!("photos\\{i}.jpg")).collect();
        let files: Vec<_> = names.iter().map(|n| (n.as_str(), 3000)).collect();
        let fixture = Fixture::new("folder", TRUST, &files);
        fixture.read(&names[0], 0, 3000);
        fixture.read(&names[1], 0, 3000);
        thread::sleep(Duration::from_millis(200));
        assert!(!fixture.has(&names[2], 0), "two files can be a coincidence");
        for (i, name) in names.iter().enumerate().take(12).skip(2) {
            assert!(fixture.read(name, 0, 3000) == contents(i as u64, 3000));
        }
        fixture.wait_until("files that were not asked for", || {
            fixture.has(&names[20], 0)
        });
        for (i, name) in names.iter().enumerate() {
            assert!(fixture.read(name, 0, 3000) == contents(i as u64, 3000));
        }
        // When all of it is cached, it is checked early.
        let checked = |i: usize| {
            let source = Source::new(fixture.engine.find(&names[i]).unwrap(), names[i].clone());
            let state = fixture.fetcher.state.lock().unwrap();
            state.early.contains_key(&source.key(0))
        };
        fixture.fetcher.state.lock().unwrap().early.clear();
        for name in &names[..12] {
            fixture.read(name, 0, 3000);
        }
        fixture.wait_until("early checks", || checked(20));
        fixture.finish();
    }

    #[test]
    fn a_file_that_keeps_changing_can_still_be_read() {
        let fixture = Fixture::new("busy", -1, &[("log", 3 * BLOCK)]);
        let path = fixture.share("log");
        let stop = AtomicBool::new(false);
        thread::scope(|scope| {
            scope.spawn(|| {
                let mut seed = 0;
                while !stop.load(Relaxed) {
                    seed += 1;
                    let length = (seed as usize * 7919) % (4 * BLOCK);
                    let _ = fs::OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .share_mode(7)
                        .open(&path)
                        .and_then(|mut f| io::Write::write_all(&mut f, &contents(seed, length)));
                }
            });
            for _ in 0..200 {
                fixture.read("log", 0, 4 * BLOCK);
            }
            stop.store(true, Relaxed);
        });
        let last = contents(5, 3 * BLOCK + 1);
        fs::write(&path, &last).unwrap();
        assert!(fixture.read("log", 0, 4 * BLOCK) == last);
        fixture.finish();
    }

    #[test]
    fn errors_reach_everyone_and_do_not_stick() {
        let fixture = Fixture::new("errors", TRUST, &[("a", 5 * BLOCK)]);
        let reader = fixture.open("a");
        fixture.engine.set_online(false);
        thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    let error = fixture.fetcher.read(&reader, &mut vec![0; 5 * BLOCK], 0);
                    assert!(is_offline(&error.unwrap_err()));
                });
            }
        });
        fixture.engine.set_online(true);
        let mut all = vec![0; 5 * BLOCK];
        fixture.fetcher.read(&reader, &mut all, 0).unwrap();
        assert!(all == contents(0, 5 * BLOCK));
        fixture.finish();
    }
}
