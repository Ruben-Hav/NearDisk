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
    order::{Course, Listing},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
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
const READERS: usize = 16;
/// A program that jumps around in a file gets reads up to this size on their own. Whole blocks
/// would fill the connection if it does several at once.
const PIECE: usize = 64 << 10;
/// After this many pieces of one block, getting all of it is less work.
const PIECES: usize = 4;
/// The same for a program that has several reads on their way. The connection has little room left
/// for whole blocks then.
const PIECES_IN_PARALLEL: usize = 32;
const SECTOR: u64 = 4096;
/// Blocks to complete at once when no program is waiting for a piece of another one.
const FILLERS: usize = 4;
/// How many blocks to remember for that, and for how long after the program closed the file.
const MAX_FILLS: usize = 1024;
const FILL_FOR: Duration = Duration::from_secs(1);
/// A program that read a piece this recently probably needs the next one soon.
const PAUSE: Duration = Duration::from_millis(50);
/// A program that waited for a few pieces at once this recently needs the whole connection.
const PARALLEL_FOR: Duration = Duration::from_secs(1);
/// Files to open early at once. More than this made a NAS slower, not faster.
const OPENERS: usize = 8;
/// Files to ask about at once. That is so little work for a NAS that more is simply faster.
const CHECKERS: usize = 32;
/// How far to read ahead in one file.
const AHEAD: u64 = 8 << 20;
/// Files up to this size are read as a whole as soon as they are used.
const WHOLE: u64 = 1 << 20;
/// Files up to this size are read early as a whole when a program goes through their folder. Of
/// larger ones, only the parts that programs start with.
const EARLY: u64 = 8 << 20;
/// How much to read ahead in a folder.
const EARLY_FILES: usize = 64;
const EARLY_BYTES: u64 = 48 << 20;
/// How much of a large file to read early at most.
const EARLY_PART: u64 = 16 << 20;
/// How many of the last files to look at to find out in which order a program goes.
const RECENT: usize = 12;
/// Files of a kind that a program passed over before it's clear that it doesn't want those.
const PASSED: usize = 4;
/// How many of the next files to ask about, if they are cached already.
const CHECK_FILES: usize = 32;
/// After how many files to do that again.
const CHECK_AGAIN: usize = 4;
/// How many folders to remember whose thumbnails Windows got back.
const SHOWN: usize = 16;
/// How many files can be read at once to prepare thumbnails.
pub const HELPERS: usize = 2;
/// Files read shortly after each other belong together.
const TOGETHER: Duration = Duration::from_secs(2);
/// Blocks to keep in memory while files are being read.
const MEMORY: usize = 128 << 20;
const FORGET_AFTER: Duration = Duration::from_secs(20);
/// The same without a cache on disk, because then everything has to come from the NAS again.
const FORGET_AFTER_WITHOUT_CACHE: Duration = Duration::from_secs(300);
/// The NAS is asked whether a file is still the same every time it is opened, and again after
/// this long (ms). For the next files in a folder, that is done early as well.
const TRUST: i64 = 2_000;
/// From this many files on, a program is going through a folder.
const WALK: usize = 3;
/// VeraCrypt puts the old date back after changing a container. That is noticed while NearDisk
/// runs, but not afterwards, so these are not kept.
const KEEPS_DATE: [&str; 2] = [".hc", ".tc"];
/// Whoever opens one of these almost always reads all of it.
const PICTURES: [&str; 12] = [
    "jpg", "jpeg", "jfif", "png", "heic", "heif", "webp", "avif", "gif", "bmp", "tif", "tiff",
];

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
    /// Used instead of opening it.
    lent: Mutex<Option<Arc<NasFile>>>,
    /// When this was last known to be the current version.
    checked: AtomicI64,
    closed: AtomicBool,
    /// Whether it was requested to be kept open.
    held: AtomicBool,
    purpose: Purpose,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// A program is reading it.
    Program,
    /// Nobody opened it yet.
    Early,
    /// To prepare its thumbnail, which nobody is waiting for.
    Thumbnail,
}

impl Source {
    fn new(entry: Entry, path: String, purpose: Purpose) -> Arc<Self> {
        Arc::new(Self {
            purpose,
            tag: tag(&entry),
            entry,
            path,
            file: Mutex::default(),
            lent: Mutex::default(),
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

    /// The blocks to read before anyone opens the file: all of a small one, or the start and the
    /// end of a large one. `reach` is how much of others like it was read.
    fn first_parts(&self, reach: f64) -> Vec<u32> {
        let blocks = self.blocks();
        if self.size() <= EARLY {
            return (0..blocks).collect();
        }
        let start = (self.size() as f64 * reach).min(EARLY_PART as f64) as u64;
        let start = (start.div_ceil(BLOCK as u64) as u32).clamp(2, blocks - 2);
        // The first one is read while the file is opened, and the rest in this order.
        let mut parts = vec![0, blocks - 1, 1, blocks - 2];
        parts.extend(2..start);
        parts
    }
}

/// Follows how a program goes through a file.
#[derive(Default)]
struct Pattern {
    /// Where it started reading in order.
    start: u64,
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
            self.start = start;
            self.next = end;
            self.ahead = 0;
        }
        // Start small, because many programs only look at the beginning.
        self.next + (self.run * 2).min(AHEAD)
    }

    fn in_order(&self) -> bool {
        self.run > 0
    }

    /// Whether everything up to here was read, more or less.
    fn began_at_start(&self) -> bool {
        self.start <= 4 * BLOCK as u64
    }
}

/// A file that a program has open.
pub struct Reader {
    entry: Entry,
    /// Whether it can be a running program.
    execute: bool,
    /// The program's own opening on the NAS, if it has one. Others may not be able to open it.
    lent: Mutex<Option<Arc<NasFile>>>,
    source: Mutex<Option<Arc<Source>>>,
    pattern: Mutex<Pattern>,
    /// Whether Windows was asked to let go of its copy.
    uncached: AtomicBool,
}

impl Reader {
    pub fn new(entry: Entry, execute: bool) -> Self {
        Self {
            entry,
            execute,
            lent: Mutex::default(),
            source: Mutex::default(),
            pattern: Mutex::default(),
            uncached: AtomicBool::new(false),
        }
    }
}

impl Reader {
    /// Has everything read through this file on the NAS.
    pub fn lend(&self, file: Arc<NasFile>) {
        *self.lent.lock().unwrap() = Some(file);
    }

    /// Lets go of everything on the NAS.
    pub fn close(&self) {
        *self.lent.lock().unwrap() = None;
        if let Some(source) = self.source.lock().unwrap().take() {
            source.closed.store(true, Relaxed);
            source.lent.lock().unwrap().take();
        }
    }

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
        self.close();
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

/// Files that programs treat the same way: the extension, and whether it is a large one.
#[derive(Clone, PartialEq, Eq, Hash)]
struct Kind(String, bool);

impl Kind {
    fn of(entry: &Entry) -> Self {
        let name = &entry.item.name;
        let extension = name.rsplit_once('.').map_or("", |(_, end)| end);
        Self(crate::index::fold(extension), entry.item.size > EARLY)
    }

    fn is_large(&self) -> bool {
        self.1
    }

    fn is_picture(&self) -> bool {
        PICTURES.contains(&self.0.as_str())
    }
}

/// How much was read from the start of the last few large files, as a part of the whole.
#[derive(Clone, Default)]
struct Reach(VecDeque<(i64, f64)>);

impl Reach {
    fn learn(&mut self, file: i64, part: f64) {
        if let Some((_, known)) = self.0.iter_mut().find(|(id, _)| *id == file) {
            *known = known.max(part);
            return;
        }
        self.0.push_back((file, part));
        if self.0.len() > 8 {
            self.0.pop_front();
        }
    }

    /// What to expect of another file.
    fn expect(&self, file: i64) -> Option<f64> {
        let others = self.0.iter().filter(|(id, _)| *id != file);
        others.map(|(_, part)| *part).reduce(f64::max)
    }
}

/// The files of one folder being read one after another.
struct Stream {
    last: Instant,
    count: usize,
    /// The path of the folder with a backslash at the end, or nothing for the share itself.
    prefix: String,
    /// What is being read. The rest of the folder is left alone.
    kinds: HashMap<Kind, Reach>,
    /// The last files that were opened. The newest is at the end.
    recent: VecDeque<i64>,
    opened: HashSet<i64>,
    /// Files that were read early.
    early: HashSet<i64>,
    /// When to ask about cached files again.
    next_checks: usize,
    /// The kind and size of every file.
    listing: Option<Arc<Listing<(Kind, u64)>>>,
    course: Course,
}

/// What to get before a program asks for it.
struct Plan {
    next: Vec<i64>,
    /// The very next files, which may be cached already.
    near: Vec<i64>,
    /// Whether the program went to another part of the folder.
    jumped: bool,
}

impl Stream {
    /// Everything except the files in `skip`.
    fn plan(&mut self, skip: &HashSet<i64>) -> Option<Plan> {
        let listing = self.listing.clone()?;
        let recent = &*self.recent.make_contiguous();
        self.course = listing.course(recent, self.course)?;
        let jumped = listing.is_elsewhere(recent, self.course);
        // Whoever looks at pictures usually looks at all kinds of them.
        let mut passed = HashMap::<&Kind, usize>::new();
        for file in listing.between(recent, self.course) {
            if let Some((kind, _)) = listing.about(*file).filter(|_| !self.opened.contains(file)) {
                *passed.entry(kind).or_default() += 1;
            }
        }
        let pictures = self.kinds.keys().any(Kind::is_picture);
        let wanted = |kind: &Kind| {
            let is_ignored = passed.get(kind).is_some_and(|&passed| passed > PASSED);
            self.kinds.contains_key(kind)
                || pictures && kind.is_picture() && !kind.is_large() && !is_ignored
        };

        let limit = (self.count * 4).min(EARLY_FILES);
        let (mut files, mut bytes, mut next) = (0, 0, Vec::new());
        for file in listing.onwards(recent, self.course, false) {
            let Some((kind, size)) = listing.about(file) else {
                continue;
            };
            if self.opened.contains(&file) || skip.contains(&file) || !wanted(kind) {
                continue;
            }
            files += 1;
            bytes += size.min(&EARLY_PART);
            if files > limit || bytes > EARLY_BYTES {
                break;
            }
            if self.early.insert(file) {
                next.push(file);
            }
        }
        let mut near = Vec::new();
        if self.count >= self.next_checks {
            self.next_checks = self.count + CHECK_AGAIN;
            let onwards = listing.onwards(recent, self.course, true).skip(1);
            let is_wanted = |file: &i64| {
                !skip.contains(file) && listing.about(*file).is_some_and(|(kind, _)| wanted(kind))
            };
            near.extend(onwards.filter(is_wanted).take(CHECK_FILES));
        }
        Some(Plan { next, near, jumped })
    }

    /// The next of these files, except those that are open already.
    fn onwards(&mut self, files: &HashSet<i64>) -> VecDeque<i64> {
        let Some(listing) = &self.listing else {
            return VecDeque::new();
        };
        let onwards = listing.onwards(self.recent.make_contiguous(), self.course, false);
        let next = onwards.filter(|file| files.contains(file) && !self.opened.contains(file));
        next.take(EARLY_FILES).collect()
    }
}

enum Job {
    /// One block of an open file.
    Block(Arc<Source>, u32),
    /// Keeps a program open on the NAS while it runs, so that nobody replaces it there. That
    /// would happen by itself without the cache.
    Hold(Arc<Source>),
}

/// A block that a program read pieces of.
struct Fill {
    source: Arc<Source>,
    block: u32,
    pieces: usize,
    last: Instant,
}

impl Fill {
    /// A file should not stay open on the NAS for long after a program closed it.
    fn is_wanted(&self) -> bool {
        !self.source.closed.load(Relaxed) || self.last.elapsed() < FILL_FOR
    }
}

/// A folder whose thumbnails Windows got back, so programs that show them don't need the files.
struct Shown {
    folder: i64,
    files: Arc<HashSet<i64>>,
    /// What a program probably looks at next.
    wanted: VecDeque<i64>,
    /// When Windows had all of them.
    done: Option<Instant>,
}

impl Shown {
    /// Whether programs can still be waiting for thumbnails here.
    fn is_busy(&self) -> bool {
        self.done.is_none_or(|done| done.elapsed() < TOGETHER)
    }
}

#[derive(Default)]
struct State {
    memory: HashMap<Key, Cell>,
    bytes: usize,
    /// Counts uses, to know which blocks were used last.
    clock: u64,
    /// For open files. Someone is waiting for these, or almost.
    jobs: VecDeque<Job>,
    /// Files that are probably next, with the blocks to read.
    files: VecDeque<(Arc<Source>, Vec<u32>)>,
    /// The other blocks of those files, once they are open.
    later: VecDeque<(Arc<Source>, u32)>,
    /// Blocks that a program read pieces of, to complete when there is time. The last one is
    /// probably the most useful.
    fills: VecDeque<Fill>,
    /// How many are being completed.
    filling: usize,
    /// How many pieces programs are waiting for, and when they last did.
    pieces: usize,
    last_piece: Option<Instant>,
    /// When there was last more than one.
    last_parallel: Option<Instant>,
    /// Cached files that are probably next.
    checks: VecDeque<Arc<Source>>,
    asking: HashSet<Key>,
    streams: HashMap<i64, Stream>,
    /// Folders to look ahead in.
    plans: VecDeque<i64>,
    /// The last folders whose thumbnails Windows got back.
    shown: VecDeque<Shown>,
    /// Goes up when plans have to be forgotten.
    forgotten: u64,
    /// When files that nobody opened yet were checked.
    early: HashMap<Key, i64>,
    last_use: Option<Instant>,
}

pub struct Fetcher {
    engine: Arc<Engine>,
    cache: Option<Cache>,
    state: Mutex<State>,
    for_readers: Condvar,
    for_fillers: Condvar,
    for_openers: Condvar,
    for_checkers: Condvar,
    for_planner: Condvar,
    /// Blocks on their way to the cache.
    keep: SyncSender<(Key, Block)>,
    kept: Mutex<Option<Receiver<(Key, Block)>>>,
    /// Files that are only read to prepare their thumbnail.
    quiet: [AtomicI64; HELPERS],
    last_read: AtomicI64,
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
            for_readers: Condvar::new(),
            for_fillers: Condvar::new(),
            for_openers: Condvar::new(),
            for_checkers: Condvar::new(),
            for_planner: Condvar::new(),
            keep,
            kept: Mutex::new(Some(kept)),
            quiet: Default::default(),
            last_read: AtomicI64::new(now()),
            stop: AtomicBool::new(false),
            trust: TRUST,
        })
    }

    pub fn start(self: &Arc<Self>) -> Vec<thread::JoinHandle<()>> {
        let run = |count: usize, work: fn(&Self)| {
            (0..count).map(move |_| {
                let fetcher = self.clone();
                thread::spawn(move || work(&fetcher))
            })
        };
        let mut threads: Vec<_> = run(READERS, Self::read_blocks)
            .chain(run(FILLERS, Self::fill_blocks))
            .chain(run(OPENERS, Self::open_files))
            .chain(run(CHECKERS, Self::check_files))
            .chain(run(1, Self::plan_ahead))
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
        self.for_readers.notify_all();
        self.for_fillers.notify_all();
        self.for_openers.notify_all();
        self.for_checkers.notify_all();
        self.for_planner.notify_all();
    }

    /// While a helper prepares the thumbnail of this file, reading it doesn't count as using the
    /// drive, and doesn't push anything out of the cache.
    pub fn set_quiet(&self, helper: usize, file: Option<i64>) {
        self.quiet[helper].store(file.unwrap_or(0), Relaxed);
    }

    /// Windows is getting the thumbnails of these files, so they don't have to be read early.
    pub fn show(&self, folder: i64, files: HashSet<i64>) {
        let mut state = self.state.lock().unwrap();
        state.shown.retain(|shown| shown.folder != folder);
        if state.shown.len() >= SHOWN {
            state.shown.pop_front();
        }
        state.shown.push_back(Shown {
            folder,
            files: Arc::new(files),
            wanted: VecDeque::new(),
            done: None,
        });
    }

    /// Which of those files a program probably looks at next. Gives another one every time.
    pub fn wanted(&self, folder: i64) -> Option<i64> {
        let mut state = self.state.lock().unwrap();
        let shown = state.shown.iter_mut().find(|s| s.folder == folder)?;
        shown.wanted.pop_front()
    }

    /// Whether a program going through this folder has opened the file.
    pub fn was_opened(&self, folder: i64, file: i64) -> bool {
        let state = self.state.lock().unwrap();
        let stream = state.streams.get(&folder);
        stream.is_some_and(|stream| stream.opened.contains(&file))
    }

    /// Windows has all of them now.
    pub fn shown(&self, folder: i64) {
        let mut state = self.state.lock().unwrap();
        if let Some(shown) = state.shown.iter_mut().find(|s| s.folder == folder) {
            shown.done = Some(Instant::now());
        }
    }

    fn is_quiet(&self, file: i64) -> bool {
        self.quiet.iter().any(|quiet| quiet.load(Relaxed) == file)
    }

    /// A program is using the drive, so anything that isn't urgent should wait.
    pub fn used(&self) {
        self.engine.used();
        self.last_read.store(now(), Relaxed);
    }

    /// How long ago a program used the drive.
    pub fn unused_for(&self) -> Duration {
        let time = now() - self.last_read.load(Relaxed);
        Duration::from_millis(time.max(0) as u64)
    }

    /// Bytes in the cache on this PC.
    pub fn cached(&self) -> u64 {
        self.cache.as_ref().map_or(0, Cache::used)
    }

    /// Reads part of a file. Returns 0 at the end.
    pub fn read(&self, reader: &Reader, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        if !self.is_quiet(reader.entry.id) {
            self.used();
        }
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
            Err(Failure::Changed) => {
                let lent = reader.lent.lock().unwrap().clone();
                if let Some(file) = lent {
                    return file.read_at(buffer, offset);
                }
                let path = self.path(reader);
                self.engine.nas.open(&path)?.read_at(buffer, offset)
            }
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

    /// Where the file is now, below the share.
    fn path(&self, reader: &Reader) -> String {
        let path = self.engine.index.path_of(reader.entry.id);
        path.ok().flatten().unwrap_or_default()
    }

    /// Forgets plans to read this file, or anything in this folder, because it is about to be
    /// moved or deleted. A file that is open on the NAS can get in the way of that.
    pub fn let_go(&self, path: &str) {
        let is_outside = |other: &str| {
            let start = other.get(..path.len());
            !(start.is_some_and(|start| start.eq_ignore_ascii_case(path))
                && matches!(other.as_bytes().get(path.len()), None | Some(b'\\')))
        };
        let is_other = |source: &Source| is_outside(&source.path);
        let mut state = self.state.lock().unwrap();
        state.streams.retain(|_, stream| is_outside(&stream.prefix));
        state.plans.clear();
        state.forgotten += 1;
        state.files.retain(|(source, _)| is_other(source));
        state.later.retain(|(source, _)| is_other(source));
        state
            .fills
            .retain(|fill| !fill.source.closed.load(Relaxed) || is_other(&fill.source));
        state.checks.retain(|source| {
            // Otherwise it would never be asked again.
            is_other(source)
        });
        state.jobs.retain(|job| match job {
            Job::Block(source, _) | Job::Hold(source) => {
                !source.closed.load(Relaxed) || is_other(source)
            }
        });
        let left: HashSet<Key> = state.checks.iter().map(|source| source.key(0)).collect();
        state.asking.retain(|key| left.contains(key));
    }

    /// The version that this program is reading. It stays the same until that one turns out to be
    /// outdated, so that a program doesn't get a mix of old and new.
    fn source(&self, reader: &Reader) -> Arc<Source> {
        let mut slot = reader.source.lock().unwrap();
        slot.get_or_insert_with(|| {
            let current = self.engine.index.by_id(reader.entry.id).ok().flatten();
            let entry = current.unwrap_or_else(|| reader.entry.clone());
            let purpose = if self.is_quiet(entry.id) {
                Purpose::Thumbnail
            } else {
                Purpose::Program
            };
            let source = Source::new(entry, self.path(reader), purpose);
            source
                .lent
                .lock()
                .unwrap()
                .clone_from(&reader.lent.lock().unwrap());
            source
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
            self.for_readers.notify_one();
        }

        let (until, keep) = {
            let mut pattern = reader.pattern.lock().unwrap();
            let mut until = pattern.advance(offset, end);
            let first_look = offset == 0 && pattern.ahead == 0;
            if size <= WHOLE || size <= EARLY && Kind::of(&source.entry).is_picture() {
                until = size;
            } else if first_look && last + 1 < source.blocks() {
                // Virus scanners and many other programs look at the end right after the start.
                let end = source.blocks() - 1;
                self.request(source, end..=end, last);
            }
            if size > EARLY
                && pattern.began_at_start()
                && let Some(stop) = self.learn(source, end)
            {
                // It probably stops there. If it goes on after all, start small again.
                until = until.min(stop.max(end + 2 * end.saturating_sub(stop)));
            }
            if source.purpose == Purpose::Thumbnail && size > EARLY {
                until = until.min(end + WHOLE);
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
        if offset == 0 && source.purpose == Purpose::Program {
            self.read_folder_ahead(source);
        }
        debug_assert!(until >= last);

        // `keep` means that it jumped here.
        if keep
            && offset != 0
            && size > WHOLE
            && buffer.len() <= PIECE
            && source.purpose == Purpose::Program
            && (first..=last).any(|block| !self.has(source.key(block)))
            && self.wants_piece(source, first..=last)
        {
            if !reader.uncached.swap(true, Relaxed) {
                self.engine.uncache(source.entry.id);
            }
            let result = self.read_piece(source, buffer, offset..end);
            let mut state = self.state.lock().unwrap();
            state.pieces -= 1;
            state.last_piece = Some(Instant::now());
            drop(state);
            self.for_fillers.notify_one();
            return result;
        }

        let mut copied = 0;
        for number in first..=last {
            let data = self.block(source, number, keep)?;
            if source.checked.load(Relaxed) == 0 {
                // It was kept on disk right after `check` looked, so nobody compared it.
                self.check(source, None)?;
            }
            let start = u64::from(number) * BLOCK as u64;
            let from = offset.max(start);
            let to = end.min(start + BLOCK as u64);
            let part = &data[(from - start) as usize..(to - start) as usize];
            buffer[copied..copied + part.len()].copy_from_slice(part);
            copied += part.len();
        }
        Ok(copied)
    }

    /// Whether to get only a piece of these blocks now. If so, they are completed later.
    fn wants_piece(&self, source: &Arc<Source>, blocks: std::ops::RangeInclusive<u32>) -> bool {
        let mut state = self.state.lock().unwrap();
        let mut most = 0;
        for block in blocks {
            let key = source.key(block);
            let is_this = |fill: &Fill| fill.block == block && fill.source.key(block) == key;
            let known = state.fills.iter().rposition(is_this);
            let known = known.and_then(|at| state.fills.remove(at));
            let pieces = known.map_or(0, |fill| fill.pieces);
            most = most.max(pieces);
            state.fills.push_back(Fill {
                source: source.clone(),
                block,
                pieces: pieces + 1,
                last: Instant::now(),
            });
        }
        state.fills.retain(Fill::is_wanted);
        while state.fills.len() > MAX_FILLS {
            state.fills.pop_front();
        }
        let limit = if state.in_parallel() {
            PIECES_IN_PARALLEL
        } else {
            PIECES
        };
        let wants = most < limit;
        state.pieces += usize::from(wants);
        if state.pieces > 1 {
            state.last_parallel = Some(Instant::now());
        }
        wants
    }

    /// Gets only what a program asks for.
    fn read_piece(
        &self,
        source: &Source,
        buffer: &mut [u8],
        range: std::ops::Range<u64>,
    ) -> Result<usize, Failure> {
        let start = range.start / SECTOR * SECTOR;
        let length = (range.end - start) as usize;
        let data = self.open(source)?.read_block(start, length)?;
        if data.len() != length {
            return Err(Failure::Changed);
        }
        let part = &data[(range.start - start) as usize..];
        buffer[..part.len()].copy_from_slice(part);
        Ok(part.len())
    }

    /// Makes sure that this is still the current version before anything cached is used. The NAS
    /// does not report every edit, so this has to ask.
    fn check(&self, source: &Source, block: Option<u32>) -> Result<(), Failure> {
        let checked = source.checked.load(Relaxed);
        let trusted =
            now() - checked <= self.trust && !self.engine.wrote_since(source.entry.id, checked);
        if trusted {
            return Ok(());
        }
        // An error is better than something that may not be on the NAS any more.
        self.engine.reachable()?;
        let first = checked == 0;
        if first {
            if let Some(block) = block
                && self.is_loading(source.key(block))
            {
                // That includes checking it.
                let _ = self.block(source, block, false);
            }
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
                self.engine.report(&error);
                let offline = is_offline(&error);
                if !offline {
                    self.engine.read_soon(source.entry.parent, Duration::ZERO);
                }
                if first || offline {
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

    fn is_loading(&self, key: Key) -> bool {
        let state = self.state.lock().unwrap();
        matches!(state.memory.get(&key), Some(Cell::Loading(_)))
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
        drop(state);
        self.for_readers.notify_all();
    }

    /// Remembers how far a large file is read from its start. Returns where programs stopped in
    /// others like it.
    fn learn(&self, source: &Source, end: u64) -> Option<u64> {
        let mut state = self.state.lock().unwrap();
        let stream = state.streams.get_mut(&source.entry.parent)?;
        let reach = stream.kinds.get_mut(&Kind::of(&source.entry))?;
        let (id, size) = (source.entry.id, source.size() as f64);
        reach.learn(id, end as f64 / size);
        reach.expect(id).map(|part| (part * size) as u64)
    }

    /// Gets the next files in a folder early when a program is going through it.
    fn read_folder_ahead(&self, source: &Source) {
        let time = Instant::now();
        let (id, folder) = (source.entry.id, source.entry.parent);
        let mut state = self.state.lock().unwrap();
        let recent = state.streams.values().filter(|s| time - s.last < TOGETHER);
        // Someone who copies a folder tree goes on in the next folder in the same way.
        let before = recent.max_by_key(|s| s.count);
        let (count, kinds, course) = before.map_or_else(Default::default, |s| {
            (s.count / 2, s.kinds.clone(), s.course)
        });
        state.streams.retain(|_, s| time - s.last < TOGETHER);
        let stream = state.streams.entry(folder).or_insert_with(|| Stream {
            last: time,
            count,
            prefix: String::new(),
            kinds,
            recent: VecDeque::new(),
            opened: HashSet::new(),
            early: HashSet::new(),
            next_checks: 0,
            listing: None,
            course,
        });
        stream.last = time;
        if stream.recent.back() != Some(&id) {
            stream.count += 1;
            if let Some(place) = stream.recent.iter().position(|&other| other == id) {
                stream.recent.remove(place);
            } else if stream.opened.contains(&id) {
                // It is going through the folder once more.
                stream.next_checks = 0;
                stream.recent.clear();
                stream.opened.clear();
                stream.early.clear();
            }
            stream.recent.push_back(id);
            if stream.recent.len() > RECENT {
                stream.recent.pop_front();
            }
        }
        stream.opened.insert(id);
        let name = source.path.rfind('\\').map_or(0, |at| at + 1);
        source.path[..name].clone_into(&mut stream.prefix);
        stream.kinds.entry(Kind::of(&source.entry)).or_default();
        let is_ready = stream.count >= WALK;
        if !is_ready || state.plans.contains(&folder) {
            return;
        }
        state.plans.push_back(folder);
        drop(state);
        self.for_planner.notify_one();
    }

    /// Looks for the files that are probably next. Programs don't have to wait for this.
    fn plan_ahead(&self) {
        let mut state = self.state.lock().unwrap();
        while !self.stop.load(Relaxed) {
            let Some(folder) = state.plans.pop_front() else {
                state = self.for_planner.wait(state).unwrap();
                continue;
            };
            let Some(stream) = state.streams.get(&folder) else {
                continue;
            };
            let newest = stream.recent.back().copied().unwrap_or_default();
            let known = stream.listing.clone();
            if known.is_none_or(|listing| listing.about(newest).is_none()) {
                drop(state);
                let mut files = Vec::new();
                let _ = self.engine.index.children(folder, None, |entry| {
                    if !entry.is_dir() && entry.item.size > 0 {
                        files.push(entry);
                    }
                    true
                });
                let listing = Arc::new(Listing::new(&files, |entry| {
                    (Kind::of(entry), entry.item.size)
                }));
                state = self.state.lock().unwrap();
                if let Some(stream) = state.streams.get_mut(&folder) {
                    stream.listing = Some(listing);
                }
            }
            let State { streams, shown, .. } = &mut *state;
            let Some(stream) = streams.get_mut(&folder) else {
                continue;
            };
            // A program that opens files whose thumbnail Windows has, wants more than that. But not
            // if it was just faster than Windows.
            let shown = shown.iter_mut().find(|shown| shown.folder == folder);
            let shown = shown.filter(|s| s.is_busy() || !s.files.contains(&newest));
            let skip = shown.as_ref().map(|shown| shown.files.clone());
            let Some(Plan { next, near, jumped }) = stream.plan(&skip.unwrap_or_default()) else {
                continue;
            };
            if let Some(shown) = shown {
                shown.wanted = stream.onwards(&shown.files);
            }
            let (prefix, kinds) = (stream.prefix.clone(), stream.kinds.clone());
            let forgotten = state.forgotten;
            if jumped {
                // What was planned for the place before can wait.
                let State { files, streams, .. } = &mut *state;
                let early = streams.get_mut(&folder).map(|stream| &mut stream.early);
                if let Some(early) = early {
                    files.retain(|(source, _)| {
                        let stays = source.entry.parent != folder;
                        stays || !early.remove(&source.entry.id)
                    });
                }
            }
            drop(state);

            // These can have changed since the folder was listed.
            let current = |id: i64| {
                let entry = self.engine.index.by_id(id).ok().flatten()?;
                (entry.parent == folder && !entry.is_dir() && entry.item.size > 0).then(|| {
                    let path = format!("{prefix}{}", entry.item.name);
                    Source::new(entry, path, Purpose::Early)
                })
            };
            let next: Vec<_> = next
                .into_iter()
                .filter_map(|id| {
                    let source = current(id)?;
                    let reach = kinds.get(&Kind::of(&source.entry));
                    let reach = reach.and_then(|reach| reach.expect(id));
                    let blocks = source.first_parts(reach.unwrap_or(0.0));
                    Some((source, blocks))
                })
                .collect();
            // Checks are only good for a short time, so these stay closer to where the program is.
            let cached = near.into_iter().filter_map(current);
            let cached: Vec<_> = cached.filter(|source| self.has(source.key(0))).collect();

            state = self.state.lock().unwrap();
            if state.forgotten != forgotten {
                // Something is about to happen to one of these. Look again with the next read.
                if let Some(stream) = state.streams.get_mut(&folder) {
                    for (source, _) in &next {
                        stream.early.remove(&source.entry.id);
                    }
                }
                continue;
            }
            state.files.extend(next);
            for source in cached {
                let key = source.key(0);
                let recent = state.early.get(&key);
                if recent.is_none_or(|time| now() - time > self.trust / 3)
                    && state.asking.insert(key)
                {
                    state.checks.push_back(source);
                }
            }
            self.for_openers.notify_all();
            self.for_checkers.notify_all();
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
            if old && source.purpose != Purpose::Thumbnail {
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
        if source.purpose == Purpose::Thumbnail {
            return Ok(data);
        }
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
        let lent = source.lent.lock().unwrap().clone();
        if let Some(file) = lent {
            self.compare(source, file.version()?)?;
            source.checked.store(time, Relaxed);
            return Ok(file);
        }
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
        if source.purpose == Purpose::Early {
            self.checked_early(source);
        }
        Ok(file)
    }

    fn read_blocks(&self) {
        let mut state = self.state.lock().unwrap();
        while !self.stop.load(Relaxed) {
            let job = state.jobs.pop_front().or_else(|| {
                let (source, number) = state.later.pop_front()?;
                Some(Job::Block(source, number))
            });
            let Some(job) = job else {
                state = self.for_readers.wait(state).unwrap();
                continue;
            };
            drop(state);
            match job {
                Job::Block(source, number) => {
                    if !source.closed.load(Relaxed) && !self.has(source.key(number)) {
                        let _ = self.block(&source, number, false);
                    }
                }
                Job::Hold(source) => {
                    if !source.closed.load(Relaxed) && self.open(&source).is_err() {
                        // Try again with the next read.
                        source.held.store(false, Relaxed);
                    }
                }
            }
            state = self.state.lock().unwrap();
        }
    }

    /// Completes blocks that a program read pieces of, because it often comes back to them.
    fn fill_blocks(&self) {
        let mut state = self.state.lock().unwrap();
        while !self.stop.load(Relaxed) {
            state.fills.retain(Fill::is_wanted);
            if state.fills.is_empty() {
                state = self.for_fillers.wait(state).unwrap();
                continue;
            }
            let pausing = state.last_piece.is_none_or(|last| last.elapsed() > PAUSE);
            let limit = match state.pieces {
                0 if pausing => FILLERS,
                // One of these at a time hardly slows down a program that waits for each piece.
                0 | 1 if !state.in_parallel() => 1,
                _ => 0,
            };
            if state.filling >= limit {
                state = self.for_fillers.wait_timeout(state, PAUSE).unwrap().0;
                continue;
            }
            let Some(fill) = state.fills.pop_back() else {
                continue;
            };
            state.filling += 1;
            drop(state);
            // It can have been waiting for a while.
            if !self.has(fill.source.key(fill.block)) && self.check(&fill.source, None).is_ok() {
                let _ = self.block(&fill.source, fill.block, true);
            }
            drop(fill);
            state = self.state.lock().unwrap();
            state.filling -= 1;
        }
    }

    /// Opens files that are probably next, and gets their first block.
    fn open_files(&self) {
        let mut state = self.state.lock().unwrap();
        while !self.stop.load(Relaxed) {
            let Some((source, mut blocks)) = state.files.pop_front() else {
                state = self.for_openers.wait(state).unwrap();
                continue;
            };
            drop(state);
            blocks.retain(|&number| !self.has(source.key(number)));
            let first = blocks.first().copied();
            let opened = first.is_some_and(|first| self.block(&source, first, false).is_ok());
            state = self.state.lock().unwrap();
            if opened {
                let rest = blocks.into_iter().skip(1);
                state
                    .later
                    .extend(rest.map(|number| (source.clone(), number)));
                self.for_readers.notify_all();
            }
        }
    }

    /// Asks about cached files that are probably next.
    fn check_files(&self) {
        let mut state = self.state.lock().unwrap();
        while !self.stop.load(Relaxed) {
            let Some(source) = state.checks.pop_front() else {
                state = self.for_checkers.wait(state).unwrap();
                continue;
            };
            drop(state);
            if self.engine.online() && self.ask(&source).is_ok() {
                self.checked_early(&source);
            }
            state = self.state.lock().unwrap();
            state.asking.remove(&source.key(0));
        }
    }

    fn checked_early(&self, source: &Source) {
        let mut state = self.state.lock().unwrap();
        if state.early.len() > 4 * EARLY_FILES {
            state.early.retain(|_, time| now() - *time <= self.trust);
        }
        let checked = source.checked.load(Relaxed);
        state.early.insert(source.key(0), checked);
    }

    /// Writes blocks to the cache, a few at a time.
    fn store(&self, kept: &Receiver<(Key, Block)>) {
        let forget_after = match self.cache {
            Some(_) => FORGET_AFTER,
            None => FORGET_AFTER_WITHOUT_CACHE,
        };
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
            state
                .streams
                .retain(|_, stream| stream.last.elapsed() < TOGETHER);
            if state.last_use.is_some_and(|t| t.elapsed() > forget_after) {
                state.forget(0);
                state.memory.shrink_to_fit();
                state.last_use = None;
            }
        }
    }
}

impl State {
    /// Whether a program was waiting for a few pieces at once a moment ago.
    fn in_parallel(&self) -> bool {
        self.last_parallel
            .is_some_and(|last| last.elapsed() < PARALLEL_FOR)
    }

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
            Reader::new(self.engine.find(path).unwrap(), false)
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
            let source = Source::new(
                self.engine.find(path).unwrap(),
                path.into(),
                Purpose::Program,
            );
            self.fetcher.has(source.key(block))
        }

        fn on_disk(&self, path: &str, block: u32) -> bool {
            let source = Source::new(
                self.engine.find(path).unwrap(),
                path.into(),
                Purpose::Program,
            );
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
        // First from the share, then from memory and disk, then from disk.
        for round in 0..3 {
            if round == 2 {
                fixture.wait_until("everything on disk", || {
                    let blocks = |i: usize| 0..sizes[i].div_ceil(BLOCK) as u32;
                    (0..sizes.len()).all(|i| blocks(i).all(|b| fixture.on_disk(&names[i], b)))
                });
                fixture.forget_memory();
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
        for seed in 100..120 {
            // Also with the old contents only on disk, or in memory as well.
            if seed % 2 == 0 {
                fixture.forget_memory();
            }
            let new = contents(seed, 3 * BLOCK);
            // Edits within the same millisecond can get the same time, so wait for another one.
            let version = || fixture.engine.nas.version("a").unwrap();
            let before = version();
            while version() == before {
                fs::write(&path, &new).unwrap();
                let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
                file.set_modified(date).unwrap();
            }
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
        let program = Reader::new(entry, true);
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
            let entry = fixture.engine.find(&names[i]).unwrap();
            let source = Source::new(entry, names[i].clone(), Purpose::Program);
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
    fn gets_the_parts_of_large_files_that_programs_start_with() {
        let names: Vec<String> = (10..30).map(|i| format!("raw\\{i}.dng")).collect();
        let mut files: Vec<_> = names.iter().map(|n| (n.as_str(), 40 * BLOCK)).collect();
        files.push(("raw\\15.txt", 3000));
        let fixture = Fixture::new("parts", TRUST, &files);
        let mut buffer = vec![0; BLOCK];
        for name in &names[..4] {
            // The start, the end, and then a preview in the first quarter.
            let reader = fixture.open(name);
            for block in [0, 39].into_iter().chain(1..10) {
                let offset = block * BLOCK as u64;
                fixture.fetcher.read(&reader, &mut buffer, offset).unwrap();
            }
        }
        let parts = [0, 1, 5, 9, 38, 39];
        fixture.wait_until("the same parts of the next files", || {
            parts.iter().all(|&block| fixture.has(&names[5], block))
        });
        assert!(!fixture.has(&names[5], 20), "nobody reads this");
        assert!(
            !fixture.has(&names[3], 15),
            "nor this, as the ones before showed"
        );
        assert!(!fixture.has("raw\\15.txt", 0), "nor this kind of file");
        for (i, name) in names.iter().enumerate() {
            assert!(fixture.read(name, 0, 40 * BLOCK) == contents(i as u64, 40 * BLOCK));
        }
        fixture.finish();
    }

    #[test]
    fn follows_a_folder_from_last_to_first_as_well() {
        let names: Vec<String> = (10..60).map(|i| format!("{i}.jpg")).collect();
        let files: Vec<_> = names.iter().map(|n| (n.as_str(), 3000)).collect();
        let fixture = Fixture::new("backwards", TRUST, &files);
        for name in names.iter().rev().take(6) {
            fixture.read(name, 0, 3000);
        }
        fixture.wait_until("the one before", || fixture.has(&names[40], 0));
        for (i, name) in names.iter().enumerate().rev() {
            assert!(fixture.read(name, 0, 3000) == contents(i as u64, 3000));
        }
        fixture.finish();
    }

    #[test]
    fn follows_pictures_by_date_and_goes_along_to_another_place() {
        let ends = ["jpg", "png", "txt"];
        let name = |i: usize| format!("photos\\{i}.{}", ends[i % 3]);
        let names: Vec<String> = (0..600).map(name).collect();
        let files: Vec<_> = names.iter().map(|n| (n.as_str(), 3000)).collect();
        let fixture = Fixture::new("dates", TRUST, &files);
        // The dates go through the names in steps of 7.
        let at = |date: usize| &names[date * 343 % 600];
        for date in 0..600 {
            let file = fs::OpenOptions::new()
                .write(true)
                .open(fixture.share(at(date)));
            let time = Duration::from_secs(1_700_000_000 + date as u64);
            let time = std::time::UNIX_EPOCH + time;
            file.unwrap().set_modified(time).unwrap();
        }
        let pictures: Vec<usize> = (0..600)
            .filter(|&date| !at(date).ends_with("txt"))
            .collect();
        let jpgs = |date: &&usize| at(**date).ends_with("jpg");
        for date in pictures[300..].iter().filter(jpgs).take(4) {
            fixture.read(at(*date), 0, 3000);
        }
        let last = *pictures[300..].iter().filter(jpgs).nth(3).unwrap();
        let after = |date: usize, count: usize| {
            let next = pictures.iter().filter(move |&&next| next > date);
            next.take(count).all(|&next| fixture.has(at(next), 0))
        };
        fixture.wait_until("the next dates, also of another kind", || after(last, 10));
        let texts = (0..600).filter(|&date| at(date).ends_with("txt"));
        assert!(texts.clone().all(|date| !fixture.has(at(date), 0)));

        assert!(!after(20, 1));
        for &date in pictures.iter().filter(|&&date| date > 20).take(3) {
            fixture.read(at(date), 0, 3000);
        }
        fixture.wait_until("what comes after that", || after(40, 10));
        let before = pictures.iter().filter(|&&date| date < 20);
        assert!(before.clone().all(|&date| !fixture.has(at(date), 0)));
        for (i, name) in names.iter().enumerate() {
            assert!(fixture.read(name, 0, 3000) == contents(i as u64, 3000));
        }
        fixture.finish();
    }

    #[test]
    fn passes_over_files_that_windows_can_already_show() {
        let names: Vec<String> = (100..160).map(|i| format!("photos\\{i}.jpg")).collect();
        let files: Vec<_> = names.iter().map(|n| (n.as_str(), 3000)).collect();
        let fixture = Fixture::new("shown", TRUST, &files);
        let id = |name: &String| fixture.engine.find(name).unwrap().id;
        let folder = fixture.engine.find("photos").unwrap().id;
        // Windows gets all but every tenth.
        let is_new = |at: usize| at.is_multiple_of(10);
        let old = (0..60).filter(|&at| !is_new(at)).map(|at| id(&names[at]));
        fixture.fetcher.show(folder, old.collect());
        // A program that is faster than that decides which ones are next.
        for name in &names[41..45] {
            fixture.read(name, 0, 3000);
        }
        fixture.wait_until("what is next", || {
            let mut next = std::iter::from_fn(|| fixture.fetcher.wanted(folder));
            next.any(|file| file == id(&names[46]))
        });
        assert!(!fixture.has(&names[46], 0));

        fixture.fetcher.shown(folder);
        fixture.read(&names[10], 0, 3000);
        fixture.wait_until("the next new ones", || {
            fixture.has(&names[20], 0) && fixture.has(&names[30], 0)
        });
        assert!((11..20).all(|at| !fixture.has(&names[at], 0)));

        // Someone who opens the others later wants to see all of them.
        thread::sleep(TOGETHER);
        for name in &names[11..14] {
            fixture.read(name, 0, 3000);
        }
        fixture.wait_until("the ones after that", || fixture.has(&names[14], 0));
        fixture.finish();
    }

    #[test]
    fn does_not_look_ahead_at_a_file_that_is_about_to_go() {
        let names: Vec<String> = (10..30).map(|i| format!("photos\\{i}.jpg")).collect();
        let files: Vec<_> = names.iter().map(|n| (n.as_str(), 3000)).collect();
        let mut fixture = Fixture::new("letting-go", TRUST, &files);
        // Without the threads, everything stays planned.
        fixture.fetcher.stop();
        join(
            std::mem::take(&mut fixture.threads),
            Duration::from_secs(10),
        )
        .unwrap();
        for name in &names[..3] {
            fixture.read(name, 0, 3000);
        }
        let plans = |fixture: &Fixture| fixture.fetcher.state.lock().unwrap().plans.len();
        assert_eq!(plans(&fixture), 1);
        fixture.fetcher.let_go(&names[3]);
        assert_eq!(plans(&fixture), 0);
        fixture.read(&names[4], 0, 3000);
        assert_eq!(plans(&fixture), 1);
        fixture.finish();
    }

    #[test]
    fn preparing_a_thumbnail_leaves_the_cache_alone() {
        let files = [("a.jpg", 3 * BLOCK), ("b.jpg", 3 * BLOCK), ("c.jpg", 3000)];
        let fixture = Fixture::new("quiet", TRUST, &files);
        let id = fixture.engine.find("a.jpg").unwrap().id;
        fixture.fetcher.last_read.store(0, Relaxed);
        fixture.fetcher.set_quiet(1, Some(id));
        assert!(fixture.read("a.jpg", 0, 3 * BLOCK) == contents(0, 3 * BLOCK));
        assert!(fixture.fetcher.unused_for() > FORGET_AFTER);
        fixture.fetcher.set_quiet(1, None);

        assert!(fixture.read("b.jpg", 0, 3 * BLOCK) == contents(1, 3 * BLOCK));
        assert!(fixture.fetcher.unused_for() < FORGET_AFTER);
        fixture.wait_until("cached", || (0..3).all(|b| fixture.on_disk("b.jpg", b)));
        assert!((0..3).all(|block| !fixture.on_disk("a.jpg", block)));
        fixture.finish();
    }

    #[test]
    fn jumping_around_gets_small_pieces_and_completes_them_later() {
        let fixture = Fixture::new("jump", -1, &[("db", 40 * BLOCK + 99)]);
        let mut all = contents(0, 40 * BLOCK + 99);
        let reader = fixture.open("db");
        let read = |at: usize, length: usize| {
            let mut buffer = vec![0; length];
            let read = fixture.fetcher.read(&reader, &mut buffer, at as u64);
            buffer.truncate(read.unwrap());
            buffer
        };
        // Within a block, across two of them, and at the end.
        let places = [
            (30 * BLOCK + 5000, 4096),
            (12 * BLOCK - 10, 20),
            (20 * BLOCK + 1, PIECE),
            (40 * BLOCK + 90, 4096),
            (3 * BLOCK + 4096, 4096),
        ];
        for (at, length) in places {
            assert!(
                read(at, length) == all[at..all.len().min(at + length)],
                "{at}"
            );
        }
        for block in [30, 11, 12, 20, 40, 3] {
            fixture.wait_until("completed", || fixture.has("db", block));
        }
        assert!(!fixture.has("db", 25));

        // Nothing old comes back, whether that part was kept or not.
        all = contents(77, all.len());
        fs::write(fixture.share("db"), &all).unwrap();
        for (at, length) in [(30 * BLOCK + 9000, 4096), (25 * BLOCK + 4096, 512)] {
            assert!(
                read(at, length) == all[at..at + length],
                "{at} after an edit"
            );
        }

        // Once closed, it doesn't stay in use.
        reader.close();
        fixture.wait_until("not in use", || {
            let mut options = fs::OpenOptions::new();
            let file = options.read(true).share_mode(0).open(fixture.share("db"));
            file.is_ok()
        });
        assert_eq!(fixture.fetcher.state.lock().unwrap().pieces, 0);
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
    fn nothing_kept_is_used_when_the_nas_is_gone() {
        let fixture = Fixture::new("gone", 100, &[("a", 3 * BLOCK)]);
        assert!(fixture.read("a", 0, 3 * BLOCK) == contents(0, 3 * BLOCK));
        fixture.wait_until("everything on disk", || {
            (0..3).all(|block| fixture.on_disk("a", block))
        });
        let open = fixture.open("a");
        let read = |reader: &Reader| fixture.fetcher.read(reader, &mut vec![0; BLOCK], 0);
        read(&open).unwrap();
        fixture.engine.set_online(false);
        thread::sleep(Duration::from_millis(150));
        // The same for a program that was already reading it.
        for reader in [&open, &fixture.open("a")] {
            assert!(is_offline(&read(reader).unwrap_err()));
        }
        fixture.engine.set_online(true);
        assert_eq!(read(&open).unwrap(), BLOCK);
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
