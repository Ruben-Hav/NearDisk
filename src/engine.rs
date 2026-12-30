//! Keeps the index in step with the NAS.
//!
//! Folders that someone opens come first. Behind that, a few threads read the rest of the
//! share, and later re-read it slowly to catch changes the NAS did not report.

use crate::{
    index::{Action, DIRECTORY, Entry, Index, Item, ROOT, now},
    nas::{Connection, Nas, Version, is_offline},
    watch::{Event, watch},
};
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicI64, Ordering::Relaxed},
        mpsc::SyncSender,
    },
    thread,
    time::{Duration, Instant},
};

/// More than about eight requests at once made a NAS slower in testing, not faster.
const WORKERS: usize = 8;
/// Threads that may read ahead through the share, leaving room for what the user opens.
const CRAWLERS: usize = 6;
const CRAWLERS_WHILE_BUSY: usize = 1;
/// Opened folders are checked by two threads, and only the last few of them. Otherwise a program
/// that walks the whole drive would make the NAS list everything again.
const CHECKERS: usize = 2;
const MAX_CHECKS: usize = 32;
/// A folder that is opened again within this time is not checked again (ms).
const RECHECK_AFTER: i64 = 10_000;
/// A folder that stays open is checked again and again, but reading it may take at most this part
/// of the time.
const FOLLOW_PART: u32 = 20;
/// Every folder is re-read at least this often (ms).
const RESCAN_AFTER: i64 = 6 * 3600 * 1000;
/// Windows may answer from its own SMB cache for 10 seconds, and the NAS can't clear that. After
/// a reported change, a folder is read once more when that time has passed.
const CONFIRM_AFTER: Duration = Duration::from_secs(11);
const RETRY_AFTER: Duration = Duration::from_secs(600);
/// The NAS is asked about a changed file itself before its folder is read again, because that is
/// quicker and never answered by Windows. In a large burst, only the first ones are.
const MAX_ASKS: usize = 64;
const ASKERS: usize = 2;
const ASK_AFTER: Duration = Duration::from_millis(30);
/// A NAS can report only that a file was made, and not that it was finished later. So it is asked
/// again until nothing changes anymore, after this time at first and up to the longest one later.
const ASK_AGAIN_AFTER: Duration = Duration::from_millis(300);
const ASK_AT_LEAST_EVERY: Duration = Duration::from_secs(3);
/// The NAS also reports what programs on this PC did, and the index knows about that already (ms).
/// But another device can have changed the same file, so the NAS is still asked after this time.
const OWN_LASTS: i64 = 2000;
/// How many of those can wait. While many files are copied, the listing has to do for the rest.
const MAX_OWN_ASKS: usize = 64;
const MAX_NOTES: usize = 10_000;
/// How long to remember which files programs on this PC changed (ms).
const REMEMBER: i64 = 10_000;

/// A change to pass on to Windows, so open Explorer windows update.
pub struct Note {
    /// Path on the drive, starting with a backslash.
    pub path: String,
    /// `None` only has Windows forget what it remembers of the file.
    pub action: Option<Action>,
    pub directory: bool,
}

/// Why and when to read a folder soon.
struct Soon {
    due: Instant,
    /// Someone opened it. If not, the NAS reported a change.
    visit: bool,
    /// Read it again after [`CONFIRM_AFTER`].
    confirm: bool,
}

/// A file that the NAS reported a change of, as a folder and a name.
type File = (i64, String);

/// When to ask the NAS about a file.
struct Ask {
    due: Instant,
    /// How long to wait after that if it is still changing.
    wait: Duration,
    /// What the last answer was.
    seen: Option<Version>,
    /// Whether a program on this PC just wrote to the file.
    own: bool,
}

#[derive(Default)]
struct Queue {
    soon: HashMap<i64, Soon>,
    asks: HashMap<File, Ask>,
    /// Files that the NAS is being asked about right now.
    asking: HashSet<File>,
    /// Folders to read when there is nothing better to do.
    later: VecDeque<i64>,
    /// `later` holds folders that were read before, so there is no hurry.
    rescanning: bool,
    /// Folders being read right now.
    busy: HashSet<i64>,
    failed: HashMap<i64, Instant>,
    /// When to look for more background work.
    refill: Option<Instant>,
}

impl Queue {
    /// How many files the NAS will be asked about.
    fn asks(&self, own: bool) -> usize {
        self.asks.values().filter(|ask| ask.own == own).count()
    }

    fn ready(&self, visit: bool, time: Instant) -> impl Iterator<Item = (&i64, &Soon)> {
        self.soon.iter().filter(move |(id, soon)| {
            soon.visit == visit && soon.due <= time && !self.busy.contains(id)
        })
    }
}

/// What programs on this PC are changing, so that nothing else puts back how it was before.
#[derive(Default)]
struct Own {
    /// How many changes are going on in a folder, and when the last one ended.
    folders: HashMap<i64, (usize, Instant)>,
}

/// A folder that programs have open, such as one that an Explorer window shows.
#[derive(Default)]
struct Followed {
    users: usize,
    /// How long reading it took the last time.
    took: Duration,
}

/// While this exists, the folder is checked again and again: a NAS does not report every edit.
pub struct Following {
    engine: Arc<Engine>,
    folder: i64,
}

impl Drop for Following {
    fn drop(&mut self) {
        let mut followed = self.engine.followed.lock().unwrap();
        if let Some(open) = followed.get_mut(&self.folder) {
            open.users -= 1;
            if open.users == 0 {
                followed.remove(&self.folder);
            }
        }
    }
}

/// While this exists, listings of these folders are not used: they could be from before.
pub struct Changing<'a> {
    engine: &'a Engine,
    folders: Vec<i64>,
}

impl Drop for Changing<'_> {
    fn drop(&mut self) {
        let mut own = self.engine.own.lock().unwrap();
        for folder in &self.folders {
            if let Some((active, ended)) = own.folders.get_mut(folder) {
                *active -= 1;
                *ended = Instant::now();
            }
        }
    }
}

pub struct Engine {
    pub index: Index,
    pub nas: Nas,
    queue: Mutex<Queue>,
    /// Signals new work and finished folders.
    changed: Condvar,
    notes: Mutex<Vec<Note>>,
    own: Mutex<Own>,
    followed: Mutex<HashMap<i64, Followed>>,
    /// When programs on this PC last changed a file.
    written: Mutex<HashMap<i64, i64>>,
    online: AtomicBool,
    /// A request failed as if the NAS is gone, so check that now.
    doubt: AtomicBool,
    stop: AtomicBool,
    last_use: AtomicI64,
    /// Folders read before this moment may have missed changes.
    verify_from: AtomicI64,
    /// Who wants to know which folders programs look at.
    looked_at: Mutex<Option<SyncSender<i64>>>,
}

/// What asking the NAS about a file resulted in.
enum Answer {
    Is(Version),
    /// A program on this PC changed something in the folder in the meantime.
    Unsure,
    /// There was nothing to ask.
    Known,
    /// A program on this PC just wrote this version, so ask again after this time.
    Own(Version, Duration),
}

enum Job {
    Ask(File, Ask),
    Soon(i64, bool),
    Crawl(i64),
    Rescan(i64),
}

impl Engine {
    pub fn new(index: Index, nas: Nas) -> Arc<Self> {
        Arc::new(Self {
            index,
            nas,
            queue: Mutex::default(),
            changed: Condvar::new(),
            notes: Mutex::default(),
            own: Mutex::default(),
            followed: Mutex::default(),
            written: Mutex::default(),
            online: AtomicBool::new(true),
            doubt: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            last_use: AtomicI64::new(0),
            verify_from: AtomicI64::new(now()),
            looked_at: Mutex::default(),
        })
    }

    pub fn start(self: &Arc<Self>) -> Vec<thread::JoinHandle<()>> {
        let mut threads: Vec<_> = (0..WORKERS)
            .map(|number| {
                let engine = self.clone();
                thread::spawn(move || engine.work(number))
            })
            .collect();
        let engine = self.clone();
        threads.push(thread::spawn(move || engine.watch()));
        let engine = self.clone();
        threads.push(thread::spawn(move || engine.watch_for_others()));
        let engine = self.clone();
        threads.push(thread::spawn(move || engine.tend()));
        let engine = self.clone();
        threads.push(thread::spawn(move || engine.monitor()));
        let engine = self.clone();
        threads.push(thread::spawn(move || engine.find_own_connection()));
        let engine = self.clone();
        threads.push(thread::spawn(move || engine.check_followed()));
        threads
    }

    pub fn stop(&self) {
        self.stop.store(true, Relaxed);
        self.changed.notify_all();
    }

    pub fn online(&self) -> bool {
        self.online.load(Relaxed)
    }

    #[cfg(test)]
    pub fn set_online(&self, online: bool) {
        self.online.store(online, Relaxed);
    }

    pub fn has_notes(&self) -> bool {
        !self.notes.lock().unwrap().is_empty()
    }

    pub fn take_notes(&self) -> Vec<Note> {
        std::mem::take(&mut self.notes.lock().unwrap())
    }

    /// Finds an entry by its path on the drive, reading folders that are not indexed yet.
    pub fn find(&self, path: &str) -> io::Result<Entry> {
        self.used();
        let mut current = self.entry(ROOT)?;
        let mut parts = path.split('\\').filter(|p| !p.is_empty()).peekable();
        while let Some(part) = parts.next() {
            let missing = if parts.peek().is_some() {
                io::Error::from_raw_os_error(3) // path not found
            } else {
                io::Error::from_raw_os_error(2) // file not found
            };
            if !current.is_dir() {
                return Err(io::Error::from_raw_os_error(3));
            }
            let mut child = self.index.child(current.id, part).map_err(other)?;
            if child.is_none() && current.listed == 0 {
                self.read_folder(current.id)?;
                child = self.index.child(current.id, part).map_err(other)?;
            }
            let Some(child) = child else {
                self.recheck(&current);
                return Err(missing);
            };
            current = child;
        }
        Ok(current)
    }

    /// The folder that something is in or will be in, and its name.
    pub fn parent_of(&self, path: &str) -> io::Result<(Entry, String)> {
        let (parent, name) = path.rsplit_once('\\').unwrap_or(("", path));
        let invalid = || io::Error::from_raw_os_error(123); // invalid name
        if name.is_empty() {
            return Err(invalid());
        }
        let missing = |error: io::Error| match error.raw_os_error() {
            Some(2) => io::Error::from_raw_os_error(3), // path not found
            _ => error,
        };
        let folder = self.find(parent).map_err(missing)?;
        folder
            .is_dir()
            .then(|| (folder, name.to_string()))
            .ok_or_else(|| io::Error::from_raw_os_error(3))
    }

    /// Call this before changing something in these folders, and keep the result until the index
    /// knows about it.
    pub fn changing(&self, folders: &[i64]) -> Changing<'_> {
        let mut own = self.own.lock().unwrap();
        if own.folders.len() > 1000 {
            // No listing takes this long.
            own.folders
                .retain(|_, (active, ended)| *active > 0 || ended.elapsed() < RETRY_AFTER);
        }
        for folder in folders {
            own.folders.entry(*folder).or_insert((0, Instant::now())).0 += 1;
        }
        Changing {
            engine: self,
            folders: folders.to_vec(),
        }
    }

    fn is_changing(&self, folder: i64) -> bool {
        let own = self.own.lock().unwrap();
        own.folders
            .get(&folder)
            .is_some_and(|(active, _)| *active > 0)
    }

    /// Call this when the index knows the result of writing to a file.
    pub fn wrote(&self, file: i64) {
        let mut written = self.written.lock().unwrap();
        if written.len() > 1000 {
            written.retain(|_, time| now() - *time < REMEMBER);
        }
        written.insert(file, now());
    }

    /// Whether a program on this PC changed the file at this time or later. Only knows about the
    /// last few seconds.
    pub fn wrote_since(&self, file: i64, time: i64) -> bool {
        let written = self.written.lock().unwrap();
        written.get(&file).is_some_and(|written| *written >= time)
    }

    /// An error if the NAS can't be reached, so that nobody has to wait for Windows to notice.
    pub fn reachable(&self) -> io::Result<()> {
        if self.online() {
            return Ok(());
        }
        Err(io::Error::from_raw_os_error(1232)) // host unreachable
    }

    fn entry(&self, id: i64) -> io::Result<Entry> {
        self.index
            .by_id(id)
            .map_err(other)?
            .ok_or_else(|| io::Error::from_raw_os_error(2))
    }

    /// Called when a folder is opened: answer from the index now, and check it in the background.
    pub fn visit(&self, folder: &Entry) -> io::Result<()> {
        self.used();
        let result = self.list(folder);
        if let Some(looked_at) = &*self.looked_at.lock().unwrap() {
            // Nobody waits for this, so when there are too many, some can be missed.
            let _ = looked_at.try_send(folder.id);
        }
        result
    }

    /// Passes on every folder that a program looks at from now on.
    pub fn tell_about_folders(&self, looked_at: SyncSender<i64>) {
        *self.looked_at.lock().unwrap() = Some(looked_at);
    }

    fn list(&self, folder: &Entry) -> io::Result<()> {
        // The caller's copy may be from before the folder was read.
        if folder.listed == 0 && self.entry(folder.id)?.listed == 0 {
            return self.read_folder(folder.id);
        }
        self.recheck(folder);
        Ok(())
    }

    fn recheck(&self, folder: &Entry) {
        if now() - folder.listed > RECHECK_AFTER {
            self.queue_read(folder.id, Duration::ZERO, true, false);
        }
    }

    /// Call this when a program opens a folder, and keep the result until it closes that.
    pub fn follow(self: &Arc<Self>, folder: i64) -> Following {
        let mut followed = self.followed.lock().unwrap();
        followed.entry(folder).or_default().users += 1;
        Following {
            engine: self.clone(),
            folder,
        }
    }

    fn check_followed(&self) {
        while !self.stop.load(Relaxed) {
            if self.online() {
                for folder in self.outdated() {
                    self.queue_read(folder, Duration::ZERO, true, false);
                }
            }
            self.pause(Duration::from_secs(1));
        }
    }

    /// The open folders that it is time to check.
    fn outdated(&self) -> Vec<i64> {
        let followed = self.followed.lock().unwrap();
        let mut folders: Vec<_> = followed.iter().map(|(id, open)| (*id, open.took)).collect();
        drop(followed);
        {
            let queue = self.queue.lock().unwrap();
            folders.retain(|(id, _)| {
                let failed = queue.failed.get(id);
                !queue.busy.contains(id) && failed.is_none_or(|at| at.elapsed() > CONFIRM_AFTER)
            });
        }
        folders.retain(|(id, took)| {
            let wait = RECHECK_AFTER.max((*took * FOLLOW_PART).as_millis() as i64);
            let listed = self.entry(*id).map_or(0, |folder| folder.listed);
            listed != 0 && now() - listed > wait
        });
        folders.into_iter().map(|(id, _)| id).collect()
    }

    /// The user is busy, so background work should hold back.
    pub fn used(&self) {
        self.last_use.store(now(), Relaxed);
    }

    /// Opening a file showed that it is another version than the index says.
    pub fn correct(&self, entry: &Entry, version: Version) {
        let _ = self.index.set_version(entry.id, version);
        if let Ok(Some(path)) = self.index.path_of(entry.id) {
            self.note(Note {
                path: format!("\\{path}"),
                action: Some(Action::Modified),
                directory: false,
            });
        }
    }

    /// Has Windows let go of its own copy of a file, such as the one a virus scanner leaves behind.
    /// As long as there is one, WinFsp handles all reads of the file one by one.
    pub fn uncache(&self, file: i64) {
        if let Ok(Some(path)) = self.index.path_of(file) {
            self.note(Note {
                path: format!("\\{path}"),
                action: None,
                directory: false,
            });
        }
    }

    fn note(&self, note: Note) {
        let mut notes = self.notes.lock().unwrap();
        if notes.len() < MAX_NOTES {
            notes.push(note);
        }
    }

    /// Reads a folder again because the index turned out to be wrong about it.
    pub fn read_soon(&self, folder: i64, delay: Duration) {
        self.queue_read(folder, delay, false, false);
    }

    fn queue_read(&self, folder: i64, delay: Duration, visit: bool, confirm: bool) {
        let due = Instant::now() + delay;
        let mut queue = self.queue.lock().unwrap();
        let soon = queue.soon.entry(folder).or_insert(Soon {
            due,
            visit,
            confirm,
        });
        soon.due = soon.due.min(due);
        soon.visit &= visit;
        soon.confirm |= confirm;
        if visit {
            let visits = || queue.soon.iter().filter(|(_, s)| s.visit);
            if visits().count() > MAX_CHECKS {
                let oldest = visits().min_by_key(|(_, s)| s.due).map(|(id, _)| *id);
                oldest.and_then(|id| queue.soon.remove(&id));
            }
        }
        drop(queue);
        self.changed.notify_all();
    }

    /// Reads one folder from the NAS into the index. Waits if another thread is already on it.
    fn read_folder(&self, folder: i64) -> io::Result<()> {
        let mut queue = self.queue.lock().unwrap();
        while queue.busy.contains(&folder) {
            while queue.busy.contains(&folder) {
                queue = self.changed.wait(queue).unwrap();
            }
            drop(queue);
            if self.entry(folder)?.listed != 0 {
                return Ok(());
            }
            queue = self.queue.lock().unwrap();
        }
        queue.busy.insert(folder);
        drop(queue);
        let result = self.read_now(folder);
        let mut queue = self.queue.lock().unwrap();
        queue.busy.remove(&folder);
        match &result {
            Ok(new_folders) => {
                queue.failed.remove(&folder);
                if *new_folders {
                    queue.refill = None;
                }
            }
            Err(error) if is_offline(error) => self.report(error),
            Err(_) => {
                queue.failed.insert(folder, Instant::now());
            }
        }
        drop(queue);
        self.changed.notify_all();
        result.map(|_| ())
    }

    /// Returns whether new folders were found.
    fn read_now(&self, folder: i64) -> io::Result<bool> {
        let time = Instant::now();
        self.reachable()?;
        let gone = || io::Error::from_raw_os_error(3);
        let path = self
            .index
            .path_of(folder)
            .map_err(other)?
            .ok_or_else(gone)?;
        let before = self.entry(folder)?;
        if before.listed != 0 && self.is_changing(folder) {
            // The answer could not be used, so don't bother the NAS with it.
            self.queue_read(folder, Duration::from_secs(1), false, true);
            return Ok(false);
        }
        let mut tries = 0;
        let changes = loop {
            let (started, clock) = (now(), Instant::now());
            let items = match self.nas.list(&path) {
                Ok(items) => items,
                Err(error) => {
                    // Deleted on the NAS: reading the parent folder cleans it up here.
                    if matches!(error.raw_os_error(), Some(2 | 3)) && folder != ROOT {
                        self.read_soon(before.parent, Duration::ZERO);
                    }
                    return Err(error);
                }
            };
            // Nothing in this folder can change through the drive while this is held.
            let own = self.own.lock().unwrap();
            let changed = own.folders.get(&folder);
            if changed.is_some_and(|(active, ended)| *active > 0 || *ended >= clock) {
                drop(own);
                tries += 1;
                if before.listed != 0 || tries > 20 {
                    // Busy. Look again later.
                    self.queue_read(folder, Duration::from_secs(1), false, true);
                    return Ok(false);
                }
                // Someone is waiting to see this folder for the first time.
                thread::sleep(Duration::from_millis(50));
                continue;
            }
            break self
                .index
                .apply_listing(folder, items, started)
                .map_err(other)?;
        };
        if let Some(open) = self.followed.lock().unwrap().get_mut(&folder) {
            open.took = time.elapsed();
        }
        let new_folders = changes
            .iter()
            .any(|c| c.directory && c.action == Action::Added);
        // The first time, nobody can have an outdated view of this folder yet.
        if before.listed != 0 && !changes.is_empty() {
            let prefix = if path.is_empty() {
                String::from("\\")
            } else {
                format!("\\{path}\\")
            };
            for change in changes {
                self.note(Note {
                    path: format!("{prefix}{}", change.name),
                    action: Some(change.action),
                    directory: change.directory,
                });
            }
        }
        Ok(new_folders)
    }

    /// Has the NAS asked about a file soon.
    fn queue_ask(&self, folder: i64, name: &str) {
        // Short names and streams are not files of their own.
        if name.contains(['~', ':']) {
            return;
        }
        let file = (folder, name.to_string());
        let mut queue = self.queue.lock().unwrap();
        if queue.asks(false) < MAX_ASKS && !queue.asks.contains_key(&file) {
            let ask = Ask {
                due: Instant::now() + ASK_AFTER,
                wait: ASK_AGAIN_AFTER,
                seen: None,
                own: false,
            };
            queue.asks.insert(file, ask);
            drop(queue);
            self.changed.notify_all();
        }
    }

    fn ask_now(&self, file: File, ask: Ask) {
        // If this fails, the listing that follows has the answer.
        let answer = self.ask(file.0, &file.1);
        let mut queue = self.queue.lock().unwrap();
        queue.asking.remove(&file);
        let again = match answer {
            Ok(Answer::Is(version)) if ask.seen != Some(version) => Some(Some(version)),
            Ok(Answer::Unsure) => Some(ask.seen),
            Ok(Answer::Own(version, wait)) => {
                if queue.asks(true) < MAX_OWN_ASKS {
                    let ask = Ask {
                        due: Instant::now() + wait,
                        wait: ASK_AGAIN_AFTER,
                        seen: Some(version),
                        own: true,
                    };
                    queue.asks.insert(file.clone(), ask);
                }
                None
            }
            _ => None,
        };
        if let Some(seen) = again {
            // Even if it was reported again in the meantime, once in a while is enough.
            let ask = Ask {
                due: Instant::now() + ask.wait,
                wait: (ask.wait * 2).min(ASK_AT_LEAST_EVERY),
                seen,
                own: false,
            };
            queue.asks.insert(file, ask);
        }
        drop(queue);
        self.changed.notify_all();
    }

    /// Asks the NAS about one file. Only new and changed files are handled here.
    fn ask(&self, folder: i64, name: &str) -> io::Result<Answer> {
        self.reachable()?;
        let known = self.index.child(folder, name).map_err(other)?;
        if let Some(known) = known {
            if known.is_dir() {
                return Ok(Answer::Known);
            }
            let written = self.written.lock().unwrap().get(&known.id).copied();
            let left = written.map_or(0, |written| written + OWN_LASTS - now());
            if left > 0 {
                // Not longer than that, even if the clock was changed.
                let wait = Duration::from_millis(left.min(OWN_LASTS) as u64);
                return Ok(Answer::Own(known.item.version(), wait));
            }
        }
        let Some(path) = self.index.path_of(folder).map_err(other)? else {
            return Ok(Answer::Known);
        };
        let path = if path.is_empty() {
            name.to_string()
        } else {
            format!("{path}\\{name}")
        };
        let clock = Instant::now();
        let item = self.nas.item(&path, name)?;
        // Nothing in this folder can change through the drive while this is held.
        let own = self.own.lock().unwrap();
        let changed = own.folders.get(&folder);
        if changed.is_some_and(|(active, ended)| *active > 0 || *ended >= clock) {
            return Ok(Answer::Unsure);
        }
        let action = match self.index.child(folder, name).map_err(other)? {
            Some(known) => {
                let same = Item {
                    accessed: known.item.accessed,
                    name: known.item.name.clone(),
                    ..item.clone()
                } == known.item;
                if same || known.is_dir() || item.attrs & DIRECTORY != 0 {
                    return Ok(Answer::Is(item.version()));
                }
                self.index.set_item(known.id, &item).map_err(other)?;
                Action::Modified
            }
            None if item.attrs & DIRECTORY != 0 => return Ok(Answer::Known),
            None => {
                self.index.add(folder, &item).map_err(other)?;
                Action::Added
            }
        };
        drop(own);
        self.note(Note {
            path: format!("\\{path}"),
            action: Some(action),
            directory: false,
        });
        Ok(Answer::Is(item.version()))
    }

    fn work(&self, number: usize) {
        while let Some(job) = self.next_job(number) {
            let folder = match job {
                Job::Soon(folder, _) | Job::Crawl(folder) | Job::Rescan(folder) => folder,
                Job::Ask(file, ask) => {
                    self.ask_now(file, ask);
                    continue;
                }
            };
            let failed = self.read_folder(folder).is_err();
            if matches!(job, Job::Soon(_, true)) {
                self.read_soon(folder, CONFIRM_AFTER);
            }
            // Rescans are not urgent, and a failing NAS should not be hammered.
            if failed || matches!(job, Job::Rescan(_)) {
                self.pause(Duration::from_millis(200));
            }
        }
    }

    fn next_job(&self, number: usize) -> Option<Job> {
        let mut queue = self.queue.lock().unwrap();
        loop {
            if self.stop.load(Relaxed) {
                return None;
            }
            let mut sleep = Duration::from_secs(1);
            if self.online() {
                let time = Instant::now();
                let asks = queue
                    .asks
                    .iter()
                    .filter(|(f, _)| !queue.asking.contains(*f));
                if queue.asking.len() < ASKERS
                    && let Some((file, ask)) = asks.min_by_key(|(_, ask)| ask.due)
                {
                    if ask.due <= time {
                        let file = file.clone();
                        let ask = queue.asks.remove(&file).unwrap();
                        queue.asking.insert(file.clone());
                        return Some(Job::Ask(file, ask));
                    }
                    sleep = sleep.min(ask.due.saturating_duration_since(time));
                }
                // The folder on screen now matters more than the ones opened before it.
                let next = (number < CHECKERS)
                    .then(|| queue.ready(true, time).max_by_key(|(_, soon)| soon.due))
                    .flatten()
                    .or_else(|| queue.ready(false, time).min_by_key(|(_, soon)| soon.due));
                if let Some((&folder, soon)) = next {
                    let confirm = soon.confirm;
                    queue.soon.remove(&folder);
                    return Some(Job::Soon(folder, confirm));
                }
                // What is already due but not for this thread is left to the others.
                let later = queue.soon.values().map(|s| s.due).filter(|due| *due > time);
                if let Some(due) = later.min() {
                    sleep = sleep.min(due.saturating_duration_since(time));
                }
                if let Some(folder) = self.next_background(number, &mut queue) {
                    return Some(if queue.rescanning {
                        Job::Rescan(folder)
                    } else {
                        Job::Crawl(folder)
                    });
                }
            }
            sleep = sleep.max(Duration::from_millis(10));
            queue = self.changed.wait_timeout(queue, sleep).unwrap().0;
        }
    }

    fn next_background(&self, number: usize, queue: &mut Queue) -> Option<i64> {
        let busy = now() - self.last_use.load(Relaxed) < 1500;
        let limit = match (busy, queue.rescanning) {
            (true, _) => CRAWLERS_WHILE_BUSY,
            (false, true) => 2,
            (false, false) => CRAWLERS,
        };
        if number >= limit {
            return None;
        }
        if queue.later.is_empty() && queue.refill.is_none_or(|at| at <= Instant::now()) {
            queue.failed.retain(|_, at| at.elapsed() < RETRY_AFTER);
            let stale = (now() - RESCAN_AFTER).max(self.verify_from.load(Relaxed));
            let limit = 256 + queue.failed.len() + queue.busy.len();
            let mut found = self
                .index
                .folders_older_than(stale, limit)
                .unwrap_or_default();
            found.retain(|(id, _)| !queue.failed.contains_key(id) && !queue.busy.contains(id));
            // Finish the folders that were never read before going back to the others.
            queue.rescanning = found.first().is_some_and(|(_, listed)| *listed != 0);
            if !queue.rescanning {
                found.retain(|(_, listed)| *listed == 0);
            }
            if found.is_empty() {
                queue.refill = Some(Instant::now() + Duration::from_secs(5));
            }
            queue.later.extend(found.into_iter().map(|(id, _)| id));
        }
        while let Some(folder) = queue.later.pop_front() {
            if !queue.busy.contains(&folder) {
                return Some(folder);
            }
        }
        None
    }

    fn pause(&self, time: Duration) {
        let end = Instant::now() + time;
        while !self.stop.load(Relaxed) && Instant::now() < end {
            thread::sleep(Duration::from_millis(100).min(time));
        }
    }

    /// Listens for changes made by other devices.
    fn watch(&self) {
        while !self.stop.load(Relaxed) {
            if self.online() && self.nas.connection() != Connection::Undecided {
                let root = self.nas.root();
                // It has to go on over the own connection once there is one.
                let stop = || self.stop.load(Relaxed) || self.nas.root() != root;
                // Anything read before the watch started may have changed unseen since. A NAS
                // without notifications never gets here, and relies on the slow rescans.
                let _ = watch(&root, stop, |event| match event {
                    Event::Changed(path) => self.changed_on_nas(&path),
                    Event::Watching | Event::Missed => self.verify_from.store(now(), Relaxed),
                });
                if self.nas.root() != root {
                    continue;
                }
            }
            self.pause(match self.nas.connection() {
                Connection::Undecided => Duration::from_millis(250),
                _ => Duration::from_secs(5),
            });
        }
    }

    /// Keeps the direct connection to the NAS going.
    fn tend(&self) {
        while !self.stop.load(Relaxed) {
            if self.online() {
                self.nas.tend();
            }
            self.pause(Duration::from_secs(1));
        }
    }

    /// Windows remembers for 10 seconds what is in a folder, separately for each connection. It only
    /// forgets that sooner if the NAS reports a change there. Without this, a file that was just
    /// made on the drive would be missing for other programs that use the NAS directly.
    fn watch_for_others(&self) {
        while !self.stop.load(Relaxed) {
            let mut wait = Duration::from_secs(2);
            if self.online()
                && let Some(root) = self.nas.shared_root()
            {
                let stop = || self.stop.load(Relaxed) || self.nas.shared_root().is_none();
                let mut allowed = false;
                let result = watch(&root, stop, |event| allowed |= event == Event::Watching);
                if let Err(error) = result
                    && !allowed
                    && !is_offline(&error)
                {
                    // Then other programs can't use it either, and a NAS can lock out a PC that
                    // keeps trying.
                    wait = Duration::from_secs(600);
                }
            }
            self.pause(wait);
        }
    }

    /// Finding out can take a while, so nothing waits for it except the notifications.
    fn find_own_connection(&self) {
        while !self.stop.load(Relaxed) {
            if self.online() && self.nas.connection() == Connection::Undecided {
                self.nas.find_own_connection(Duration::from_secs(4));
            }
            self.pause(Duration::from_millis(500));
        }
    }

    pub fn changed_on_nas(&self, path: &str) {
        let parent = path.rsplit_once('\\').map_or("", |(parent, _)| parent);
        let mut folder = ROOT;
        for part in parent.split('\\').filter(|p| !p.is_empty()) {
            match self.index.child(folder, part) {
                Ok(Some(entry)) => folder = entry.id,
                // Not indexed yet, so there is nothing to correct.
                _ => return,
            }
        }
        let Ok(entry) = self.entry(folder) else {
            return;
        };
        let name = path.rsplit('\\').next().unwrap_or(path);
        if let Ok(Some(file)) = self.index.child(folder, name)
            && !file.is_dir()
        {
            // Its size and date can still be the same, so the listing may not show it. The NAS
            // also reports what this PC changed, and there is no telling the difference.
            let _ = self.index.stamp(file.id);
        }
        if entry.listed != 0 {
            self.queue_ask(folder, name);
        }
        // Changes come in bursts; read a folder once for many of them. One that was never read can
        // be on its way right now, without this change.
        let recent = now() - entry.listed < 2000;
        let delay = Duration::from_millis(if recent { 1000 } else { 250 });
        self.queue_read(folder, delay, false, true);
    }

    /// Called when a request failed, so that a lost connection is noticed right away.
    pub fn report(&self, error: &io::Error) {
        if is_offline(error) {
            self.doubt.store(true, Relaxed);
        }
    }

    /// Notices a lost or restored connection, and keeps the free space up to date.
    fn monitor(&self) {
        let mut missed = false;
        let mut space_due = Instant::now();
        while !self.stop.load(Relaxed) {
            let doubt = self.doubt.swap(false, Relaxed);
            if self.nas.reachable(Duration::from_secs(4)) {
                missed = false;
                if !self.online.swap(true, Relaxed) {
                    space_due = Instant::now();
                    self.changed.notify_all();
                }
                if space_due <= Instant::now() {
                    space_due = Instant::now() + Duration::from_secs(60);
                    if let Ok((total, free)) = self.nas.space() {
                        let _ = self.index.set_meta("space", &format!("{total} {free}"));
                    }
                }
            } else {
                // One lost packet is not an outage, unless a request failed as well.
                if missed || doubt {
                    self.online.store(false, Relaxed);
                }
                missed = true;
            }
            // While the NAS answers, look again after 15 seconds or as soon as a request fails.
            let seconds = if missed { 3 } else { 15 };
            let next = Instant::now() + Duration::from_secs(seconds);
            self.pause(Duration::from_secs(1));
            while Instant::now() < next && !self.stop.load(Relaxed) && !self.doubt.load(Relaxed) {
                self.pause(Duration::from_millis(250));
            }
        }
    }

    /// Total and free bytes, as last reported by the NAS.
    pub fn space(&self) -> (u64, u64) {
        let text = self.index.meta("space").unwrap_or_default();
        let mut numbers = text.split(' ').map(|n| n.parse().unwrap_or(0));
        (numbers.next().unwrap_or(0), numbers.next().unwrap_or(0))
    }
}

fn other(error: anyhow::Error) -> io::Error {
    io::Error::other(error)
}

/// Waits for the threads started by [`Engine::start`], but not forever: a request to a NAS
/// that has just gone away can take Windows a minute to give up on.
pub fn join(threads: Vec<thread::JoinHandle<()>>, limit: Duration) -> Result<()> {
    let end = Instant::now() + limit;
    for thread in threads {
        while !thread.is_finished() {
            anyhow::ensure!(Instant::now() < end, "the NAS is not responding");
            thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    struct Fixture {
        folder: PathBuf,
        engine: Arc<Engine>,
        threads: Vec<thread::JoinHandle<()>>,
    }

    impl Fixture {
        fn new(name: &str) -> Self {
            let folder =
                std::env::temp_dir().join(format!("neardisk-engine-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&folder);
            fs::create_dir_all(folder.join(r"share\a\b\c")).unwrap();
            fs::write(folder.join(r"share\a\b\c\deep.txt"), "deep").unwrap();
            let share = folder.join("share").to_str().unwrap().to_string();
            let index = Index::open(&folder.join("index.db"), &share).unwrap();
            Self {
                engine: Engine::new(index, Nas::new(&share)),
                folder,
                threads: vec![],
            }
        }

        fn wait_until(&self, what: &str, mut done: impl FnMut() -> bool) {
            let end = Instant::now() + Duration::from_secs(15);
            while !done() {
                assert!(Instant::now() < end, "timed out: {what}");
                thread::sleep(Duration::from_millis(20));
            }
        }

        fn finish(self) {
            self.engine.stop();
            join(self.threads, Duration::from_secs(10)).unwrap();
            drop(self.engine);
            fs::remove_dir_all(self.folder).unwrap();
        }
    }

    #[test]
    fn finds_deep_paths_before_anything_is_indexed() {
        let fixture = Fixture::new("find");
        let engine = &fixture.engine;
        let found = engine.find(r"\A\b\C\DEEP.txt").unwrap();
        assert_eq!((found.item.name.as_str(), found.item.size), ("deep.txt", 4));
        assert_eq!(engine.find(r"\").unwrap().id, ROOT);
        let code = |path| engine.find(path).unwrap_err().raw_os_error();
        assert_eq!(code(r"\a\nope.txt"), Some(2));
        assert_eq!(code(r"\nope\file.txt"), Some(3));
        // A file can't contain anything. Windows says the same for C:.
        assert_eq!(code(r"\a\b\c\deep.txt\x"), Some(3));
        fixture.finish();
    }

    #[test]
    fn a_report_about_a_folder_that_is_new_is_not_ignored() {
        let fixture = Fixture::new("new");
        let engine = &fixture.engine;
        let folder = engine.find("a").unwrap();
        assert_eq!(folder.listed, 0);
        // Another thread can be reading the folder at this moment, from before the change.
        engine.changed_on_nas(r"a\new.txt");
        assert!(engine.queue.lock().unwrap().soon[&folder.id].confirm);
        fixture.finish();
    }

    #[test]
    fn indexes_everything_and_follows_changes() {
        let mut fixture = Fixture::new("follow");
        fixture.threads = fixture.engine.start();
        let engine = fixture.engine.clone();
        fixture.wait_until("first index", || {
            let totals = engine.index.totals().unwrap();
            totals.files == 1 && totals.folders == 3 && totals.unlisted == 0
        });
        let share = fixture.folder.join("share");
        // Give the notification time to become active, so this tests notifications, not rescans.
        thread::sleep(Duration::from_millis(500));
        fs::write(share.join(r"a\new.txt"), "hello").unwrap();
        fixture.wait_until("new file", || engine.find(r"\a\new.txt").is_ok());
        fixture.wait_until("note", || {
            engine
                .take_notes()
                .iter()
                .any(|n| n.path == r"\a\new.txt" && n.action == Some(Action::Added))
        });
        fs::remove_dir_all(share.join(r"a\b")).unwrap();
        fixture.wait_until("removed folder", || engine.find(r"\a\b").is_err());
        assert_eq!(engine.index.totals().unwrap().files, 1);
        drop(engine);
        fixture.finish();
    }

    #[test]
    fn a_reported_file_is_asked_about_by_itself() {
        let fixture = Fixture::new("ask");
        let engine = &fixture.engine;
        let folder = engine.find("a").unwrap().id;
        engine.read_folder(folder).unwrap();
        let path = fixture.folder.join(r"share\a\new.txt");
        let known = || engine.index.child(folder, "new.txt").unwrap();
        let next = || match engine.next_job(CHECKERS) {
            Some(Job::Ask(file, ask)) => engine.ask_now(file, ask),
            _ => panic!("the file should come before its folder"),
        };
        let start = Instant::now();
        fs::write(&path, "hello").unwrap();
        engine.changed_on_nas(r"a\new.txt");
        engine.changed_on_nas(r"a\new.txt");
        assert_eq!(engine.queue.lock().unwrap().asks.len(), 1);
        next();
        let first = known().unwrap();
        assert_eq!(first.item.size, 5);
        // The NAS doesn't always report the rest, so it is asked again until nothing changes.
        fs::write(&path, "hello again").unwrap();
        engine.queue.lock().unwrap().soon.clear();
        next();
        assert!(start.elapsed() > ASK_AGAIN_AFTER);
        next();
        assert!(start.elapsed() > ASK_AGAIN_AFTER * 3);
        assert!(engine.queue.lock().unwrap().asks.is_empty());
        let second = known().unwrap();
        assert_eq!((second.id, second.item.size), (first.id, 11));
        let actions: Vec<_> = engine.take_notes().iter().map(|n| n.action).collect();
        assert_eq!(actions, [Some(Action::Added), Some(Action::Modified)]);

        // What this PC is changing is only known when that is done.
        fs::write(&path, "changed here").unwrap();
        let changing = engine.changing(&[folder]);
        let ask = || engine.ask(folder, "new.txt").unwrap();
        assert!(matches!(ask(), Answer::Unsure));
        drop(changing);
        engine.wrote(first.id);
        assert!(matches!(ask(), Answer::Own(..)));
        assert_eq!(known().unwrap().item.size, 11);
        engine.written.lock().unwrap().clear();
        // Removed files and new folders are left to the listing.
        fs::remove_file(&path).unwrap();
        assert!(engine.ask(folder, "new.txt").is_err());
        assert!(known().is_some());
        fs::create_dir(path.with_file_name("folder")).unwrap();
        let _ = engine.ask(folder, "folder");
        assert!(engine.index.child(folder, "folder").unwrap().is_none());
        fixture.finish();
    }

    #[test]
    fn a_change_elsewhere_right_after_writing_is_not_missed() {
        let fixture = Fixture::new("own");
        let engine = &fixture.engine;
        let folder = engine.find("a").unwrap().id;
        let path = fixture.folder.join(r"share\a\new.txt");
        fs::write(&path, "from here").unwrap();
        engine.read_folder(folder).unwrap();
        let known = || engine.index.child(folder, "new.txt").unwrap().unwrap();
        let next = || {
            // While it waits, there can be folders to index.
            while let Some(job) = engine.next_job(CHECKERS) {
                if let Job::Ask(file, ask) = job {
                    return engine.ask_now(file, ask);
                }
            }
        };
        let left = || engine.queue.lock().unwrap().asks.len();
        let report = || {
            engine.changed_on_nas(r"a\new.txt");
            // This is about the question alone, so without the listing.
            engine.queue.lock().unwrap().soon.clear();
        };

        // One question is enough if nobody else did anything.
        engine.wrote(known().id);
        report();
        next();
        assert_eq!(left(), 1);
        next();
        assert_eq!(left(), 0);

        let start = Instant::now();
        engine.wrote(known().id);
        report();
        next();
        fs::write(&path, "from another device").unwrap();
        report();
        assert_eq!((left(), known().item.size), (1, 9));
        next();
        assert_eq!(known().item.size, 19);
        assert!(start.elapsed() < Duration::from_millis(OWN_LASTS as u64 + 1000));

        // However many of those there are, a change elsewhere gets its turn.
        let mut queue = engine.queue.lock().unwrap();
        queue.asks.clear();
        for number in 0..MAX_OWN_ASKS {
            let ask = Ask {
                due: Instant::now(),
                wait: ASK_AGAIN_AFTER,
                seen: None,
                own: true,
            };
            queue.asks.insert((folder, number.to_string()), ask);
        }
        drop(queue);
        engine.queue_ask(folder, "other.txt");
        assert_eq!(left(), MAX_OWN_ASKS + 1);
        fixture.finish();
    }

    #[test]
    fn urgent_reads_move_up_and_changes_are_confirmed() {
        let fixture = Fixture::new("queue");
        let engine = &fixture.engine;
        engine.queue_read(ROOT, Duration::from_secs(60), false, true);
        engine.read_soon(ROOT, Duration::ZERO);
        assert!(matches!(engine.next_job(0), Some(Job::Soon(ROOT, true))));
        assert!(engine.queue.lock().unwrap().soon.is_empty());

        // Walking the drive keeps only the last few visits, but every reported change.
        engine.queue_read(5, Duration::ZERO, false, true);
        for folder in 10..1000 {
            engine.queue_read(folder, Duration::ZERO, true, false);
            thread::sleep(Duration::from_micros(1));
        }
        assert_eq!(engine.queue.lock().unwrap().soon.len(), MAX_CHECKS + 1);
        let next = |number| match engine.next_job(number) {
            Some(Job::Soon(folder, _)) => folder,
            _ => 0,
        };
        assert_eq!(next(0), 999);
        assert_eq!(next(CHECKERS), 5);
        fixture.finish();
    }

    #[test]
    fn a_folder_is_checked_for_as_long_as_it_is_open() {
        let fixture = Fixture::new("open");
        let engine = &fixture.engine;
        let folder = engine.find(r"\a\b").unwrap().id;
        engine.find(r"\a\b\c").unwrap();
        let old = |ms| {
            let items = engine.nas.list(r"a\b").unwrap();
            engine
                .index
                .apply_listing(folder, items, now() - ms)
                .unwrap();
        };
        old(RECHECK_AFTER + 1000);
        assert!(engine.outdated().is_empty());
        let first = engine.follow(folder);
        let second = engine.follow(folder);
        assert_eq!(engine.outdated(), [folder]);
        drop(first);
        assert_eq!(engine.outdated(), [folder]);
        // A folder that takes long to read is checked less often.
        let slow = Duration::from_secs(5);
        engine
            .followed
            .lock()
            .unwrap()
            .get_mut(&folder)
            .unwrap()
            .took = slow;
        assert!(engine.outdated().is_empty());
        old((slow * FOLLOW_PART).as_millis() as i64 + 1000);
        assert_eq!(engine.outdated(), [folder]);
        drop(second);
        assert!(engine.outdated().is_empty());
        assert!(engine.followed.lock().unwrap().is_empty());
        fixture.finish();
    }

    #[test]
    fn known_folders_stay_available_offline() {
        let fixture = Fixture::new("offline");
        let engine = &fixture.engine;
        engine.find(r"\a\b").unwrap();
        engine.online.store(false, Relaxed);
        assert!(engine.find(r"\a\b").is_ok());
        let error = engine.find(r"\a\b\c\deep.txt").unwrap_err();
        assert!(is_offline(&error));
        fixture.finish();
    }
}
