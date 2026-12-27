//! Keeps the index in step with the NAS.
//!
//! Folders that someone opens come first. Behind that, a few threads read the rest of the
//! share, and later re-read it slowly to catch changes the NAS did not report.

use crate::{
    index::{Action, Entry, Index, ROOT, now},
    nas::{Nas, Version, is_offline},
    watch::{Event, watch},
};
use anyhow::Result;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicI64, Ordering::Relaxed},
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
const MAX_NOTES: usize = 10_000;
/// How long to remember which files programs on this PC changed (ms).
const REMEMBER: i64 = 10_000;

/// A change to pass on to Windows, so open Explorer windows update.
pub struct Note {
    /// Path on the drive, starting with a backslash.
    pub path: String,
    pub action: Action,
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

#[derive(Default)]
struct Queue {
    soon: HashMap<i64, Soon>,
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
}

enum Job {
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
        threads.push(thread::spawn(move || engine.monitor()));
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
                action: Action::Modified,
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
                    action: change.action,
                    directory: change.directory,
                });
            }
        }
        Ok(new_folders)
    }

    fn work(&self, number: usize) {
        while let Some(job) = self.next_job(number) {
            let (Job::Soon(folder, _) | Job::Crawl(folder) | Job::Rescan(folder)) = job;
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
            if self.online() {
                // Anything read before the watch started may have changed unseen since. A NAS
                // without notifications never gets here, and relies on the slow rescans.
                let _ = watch(&self.nas.path(""), &self.stop, |event| match event {
                    Event::Changed(path) => self.changed_on_nas(&path),
                    Event::Watching | Event::Missed => self.verify_from.store(now(), Relaxed),
                });
            }
            self.pause(Duration::from_secs(5));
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
                .any(|n| n.path == r"\a\new.txt" && n.action == Action::Added)
        });
        fs::remove_dir_all(share.join(r"a\b")).unwrap();
        fixture.wait_until("removed folder", || engine.find(r"\a\b").is_err());
        assert_eq!(engine.index.totals().unwrap().files, 1);
        drop(engine);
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
