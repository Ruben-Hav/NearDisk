//! Changing things on the NAS.
//!
//! What a program writes is combined into large pieces, several of which are on their way at
//! once. That is what makes writing fast. To keep it safe:
//!
//! - The first write to a file, and any write that a program wants to be sure of, is only
//!   reported as done when the NAS has it.
//! - Closing a file, flushing it, renaming it or setting its date waits for everything before it.
//! - When a program closes a file, the NAS has all of it. Asking the NAS for the final date happens
//!   right after that, and whoever uses the file on this PC in the meantime waits for the answer.
//! - Once anything goes wrong, everything after that fails as well, so programs notice.
//! - A file that is open for writing is also open on the NAS, with the same locks.

use crate::{
    direct::{Answer, Direct, Marked},
    engine::Engine,
    index::{DIRECTORY, Entry, Item},
    nas::{Access, Buffer, NasFile, SHARE_ALL},
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io,
    ops::Range,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{Foundation::*, Storage::FileSystem::*};

/// Pieces to send at once, for all files together.
const SENDERS: usize = 16;
/// Writes are combined into pieces up to this size. In testing, a NAS took a growing file faster
/// in a few large pieces than in many small ones.
const PIECE: usize = 4 << 20;
/// How many pieces of one file can be on their way.
const PIECES: usize = 4;
/// Files to finish closing at once. A program that is faster than this has to wait for it.
const CLOSERS: usize = 8;
const MAX_CLOSING: usize = 32;
/// A file that gets this much larger is given its new size first, which makes writing it faster.
/// For smaller ones, that isn't worth the time it takes.
const LARGE: u64 = 2 << 20;
/// How much can be on its way for all files together, as long as each file has something.
const MEMORY: usize = 64 << 20;
/// A changed file is read in parts of this size.
const PART: u64 = 64 << 10;
/// How long such a part is good for, because another device can change the file too.
const PART_LASTS: Duration = Duration::from_secs(1);

/// How often the NAS has to keep exactly what a program set before that is taken for granted,
/// and how often it is still checked after that.
const AGREES: u32 = 8;
const CHECK_EVERY: u32 = 32;

/// Attributes that a program can set.
const SETTABLE: u32 = FILE_ATTRIBUTE_READONLY
    | FILE_ATTRIBUTE_HIDDEN
    | FILE_ATTRIBUTE_SYSTEM
    | FILE_ATTRIBUTE_ARCHIVE
    | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED;

fn error(code: u32) -> io::Error {
    io::Error::from_raw_os_error(code as i32)
}

fn other(error: anyhow::Error) -> io::Error {
    io::Error::other(error)
}

/// The current time the way Windows writes it down.
fn time() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |d| d.as_nanos() as u64 / 100) + 116_444_736_000_000_000
}

/// Something that disappears when this is closed.
enum Deleting {
    Windows(Arc<NasFile>),
    Direct(Marked),
}

/// A file that at least one program has open for changing it.
pub struct Edit {
    id: i64,
    state: Mutex<State>,
    settled: Condvar,
    /// The part that was read last.
    part: Mutex<Option<Part>>,
}

struct State {
    /// The file as programs see it, with everything that is still on its way.
    item: Item,
    users: usize,
    /// How many of those are being closed in the background.
    closing: usize,
    /// Whether it was made by the program that has it open now.
    new: bool,
    /// Whether the index still has to hear about something.
    modified: bool,
    /// Counts the changes to the contents, and those to anything.
    changes: u64,
    edits: u64,
    /// The number of changes that the NAS has put on its disks.
    flushed: u64,
    /// Whether a write succeeded.
    began: bool,
    /// Whether a program chose the date. It then no longer changes by writing.
    dated: bool,
    /// The piece that is being put together.
    piece: Option<Piece>,
    /// The places that are being written.
    flying: Vec<Range<u64>>,
    /// How large the file on the NAS is, once everything on its way has arrived.
    reached: u64,
    /// Used to make it larger if nothing is written up to its new end.
    grow: Option<Arc<NasFile>>,
    failed: Option<i32>,
    /// Whether a program was told about that.
    told: bool,
}

struct Part {
    start: u64,
    changes: u64,
    read: Instant,
    data: Buffer,
}

struct Piece {
    file: Arc<NasFile>,
    start: u64,
    data: Vec<u8>,
}

impl Piece {
    fn range(&self) -> Range<u64> {
        self.start..self.start + self.data.len() as u64
    }
}

impl State {
    fn check(&mut self) -> io::Result<()> {
        let Some(code) = self.failed else {
            return Ok(());
        };
        self.told = true;
        Err(io::Error::from_raw_os_error(code))
    }

    fn fail(&mut self, error: &io::Error) {
        let code = error.raw_os_error().unwrap_or(ERROR_WRITE_FAULT as i32);
        self.failed.get_or_insert(code);
        self.piece = None;
        self.grow = None;
    }

    fn overlaps(&self, range: &Range<u64>) -> bool {
        let mut flying = self.flying.iter();
        flying.any(|other| other.start < range.end && range.start < other.end)
    }

    /// How many bytes the NAS doesn't have yet.
    fn waiting(&self) -> u64 {
        let piece = self.piece.iter().map(Piece::range);
        let all = self.flying.iter().cloned().chain(piece);
        all.map(|range| range.end - range.start).sum()
    }

    fn changed(&mut self) {
        self.modified = true;
        self.changes += 1;
        self.edits += 1;
        if !self.dated {
            self.item.written = time();
            self.item.changed = self.item.written;
        }
    }
}

/// What one program has open on the NAS.
pub struct Held {
    pub edit: Arc<Edit>,
    pub file: Arc<NasFile>,
    pub access: Access,
}

impl Held {
    pub fn allows(&self, rights: u32) -> bool {
        self.access.rights & rights == rights
    }
}

type Job = (Arc<Edit>, Piece);

pub struct Writer {
    engine: Arc<Engine>,
    edits: Mutex<HashMap<i64, Arc<Edit>>>,
    /// The number of edits, to know without waiting that there are none.
    count: AtomicUsize,
    jobs: Mutex<VecDeque<Job>>,
    for_senders: Condvar,
    /// Files that programs closed, and that the NAS already has completely.
    closing: Mutex<VecDeque<Held>>,
    for_closers: Condvar,
    /// Bytes on their way.
    bytes: AtomicUsize,
    /// Files that disappear when these are closed.
    deleting: Mutex<HashMap<i64, Deleting>>,
    /// How often in a row the NAS kept exactly what a program set.
    agreed: AtomicU32,
    /// Files that did not completely arrive on the NAS.
    damaged: Mutex<HashSet<i64>>,
    /// Their paths, until someone asks.
    lost: Mutex<Vec<String>>,
    stop: AtomicBool,
}

impl Writer {
    pub fn new(engine: Arc<Engine>) -> Arc<Self> {
        Arc::new(Self {
            engine,
            edits: Mutex::default(),
            count: AtomicUsize::new(0),
            jobs: Mutex::default(),
            for_senders: Condvar::new(),
            closing: Mutex::default(),
            for_closers: Condvar::new(),
            bytes: AtomicUsize::new(0),
            deleting: Mutex::default(),
            agreed: AtomicU32::new(0),
            damaged: Mutex::default(),
            lost: Mutex::default(),
            stop: AtomicBool::new(false),
        })
    }

    pub fn start(self: &Arc<Self>) -> Vec<thread::JoinHandle<()>> {
        let start = |work: fn(&Self)| {
            let writer = self.clone();
            thread::spawn(move || work(&writer))
        };
        let senders = (0..SENDERS).map(|_| start(Self::send_pieces));
        let closers = (0..CLOSERS).map(|_| start(Self::close_files));
        senders.chain(closers).collect()
    }

    /// Sends what is left, and stops.
    pub fn stop(&self) {
        let edits: Vec<_> = self.edits.lock().unwrap().values().cloned().collect();
        for edit in edits {
            drop(self.settle_last(&edit));
        }
        self.stop.store(true, Relaxed);
        drop(self.jobs.lock().unwrap());
        self.for_senders.notify_all();
        drop(self.closing.lock().unwrap());
        self.for_closers.notify_all();
    }

    /// Files that were closed before the NAS had all of it, since the last time this was asked.
    pub fn lost(&self) -> Vec<String> {
        std::mem::take(&mut self.lost.lock().unwrap())
    }

    /// Files that are still incomplete on the NAS. Saving one again or deleting it solves that.
    pub fn incomplete(&self) -> Vec<String> {
        let damaged: Vec<_> = self.damaged.lock().unwrap().iter().copied().collect();
        damaged
            .into_iter()
            .filter_map(|id| self.path(id).ok())
            .collect()
    }

    /// Files that are on their way to the NAS, and how many bytes of them are left.
    pub fn saving(&self) -> (Vec<String>, u64) {
        let edits: Vec<_> = self.edits.lock().unwrap().values().cloned().collect();
        let (mut files, mut left) = (Vec::new(), 0);
        for edit in edits {
            // Someone who holds this for longer is waiting for the NAS.
            if let Ok(state) = edit.state.try_lock() {
                let bytes = state.waiting();
                let grows = state.grow.is_some() && state.reached < state.item.size;
                if bytes == 0 && !grows {
                    continue;
                }
                left += bytes;
            }
            files.extend(self.path(edit.id));
        }
        files.sort();
        (files, left)
    }

    /// Waits until the NAS has everything. If that goes wrong now, no program will hear it.
    fn settle_last<'a>(&self, edit: &'a Arc<Edit>) -> MutexGuard<'a, State> {
        let state = edit.state.lock().unwrap();
        let told = state.told;
        if let Ok(state) = self.settle(edit, state) {
            return state;
        }
        self.damaged.lock().unwrap().insert(edit.id);
        if !told && let Ok(path) = self.path(edit.id) {
            self.lost.lock().unwrap().push(path);
        }
        edit.state.lock().unwrap()
    }

    fn path(&self, id: i64) -> io::Result<String> {
        let path = self.engine.index.path_of(id).map_err(other)?;
        path.ok_or_else(|| error(ERROR_FILE_NOT_FOUND))
    }

    /// A file that programs have open for changing it. Waits if it is being closed, because it is
    /// still in use on the NAS then.
    fn edit(&self, id: i64) -> Option<Arc<Edit>> {
        loop {
            let edit = self.any_edit(id)?;
            let state = edit.state.lock().unwrap();
            if state.closing == 0 {
                drop(state);
                return Some(edit);
            }
            drop(edit.settled.wait(state).unwrap());
        }
    }

    fn any_edit(&self, id: i64) -> Option<Arc<Edit>> {
        if self.count.load(Relaxed) == 0 {
            return None;
        }
        self.edits.lock().unwrap().get(&id).cloned()
    }

    /// Waits for everything that is being closed now.
    fn wait_for_closing(&self) {
        let edits: Vec<_> = self.edits.lock().unwrap().values().cloned().collect();
        for edit in edits {
            let state = edit.state.lock().unwrap();
            drop(edit.settled.wait_while(state, |state| state.closing > 0));
        }
    }

    /// How a file looks to programs, if that is not what the index says. If it is being closed,
    /// this waits for what the NAS makes of it. The index can have that later than the caller
    /// looked.
    pub fn view(&self, id: i64) -> Option<Item> {
        let edit = self.any_edit(id)?;
        let state = edit.state.lock().unwrap();
        let closing = state.closing > 0;
        let state = edit
            .settled
            .wait_while(state, |state| state.closing > 0)
            .unwrap();
        (closing || state.modified).then(|| state.item.clone())
    }

    /// The last thing known about a file that programs still have open.
    pub fn last(&self, id: i64) -> Option<Item> {
        let item = self.edit(id)?.state.lock().unwrap().item.clone();
        (!item.name.is_empty()).then_some(item)
    }

    /// Whether the contents of a file were changed by a program that still has it open.
    pub fn is_changed(&self, id: i64) -> bool {
        self.edit(id)
            .is_some_and(|edit| edit.state.lock().unwrap().changes > 0)
    }

    /// Registers that a program has a file open. Returns it with its state still unknown.
    fn join(&self, id: i64) -> Arc<Edit> {
        let mut edits = self.edits.lock().unwrap();
        let edit = edits.entry(id).or_insert_with(|| {
            Arc::new(Edit {
                id,
                state: Mutex::new(State {
                    item: Item::default(),
                    users: 0,
                    closing: 0,
                    new: false,
                    modified: false,
                    changes: 0,
                    edits: 0,
                    flushed: 0,
                    began: false,
                    dated: false,
                    piece: None,
                    flying: Vec::new(),
                    reached: 0,
                    grow: None,
                    failed: None,
                    told: false,
                }),
                settled: Condvar::new(),
                part: Mutex::default(),
            })
        });
        edit.state.lock().unwrap().users += 1;
        self.count.store(edits.len(), Relaxed);
        edits[&id].clone()
    }

    fn leave(&self, edit: &Edit, closing: bool) {
        let mut edits = self.edits.lock().unwrap();
        let mut state = edit.state.lock().unwrap();
        state.users -= 1;
        state.closing -= usize::from(closing);
        if state.users == 0 {
            edits.remove(&edit.id);
            self.count.store(edits.len(), Relaxed);
        }
    }

    /// Opens a file on the NAS for a program that may change it.
    pub fn hold(&self, entry: &Entry, access: Access) -> io::Result<Held> {
        self.engine.reachable()?;
        // On the NAS, it can still be locked by the program that just closed it.
        drop(self.edit(entry.id));
        let edit = self.join(entry.id);
        let open = || {
            let file = self
                .engine
                .nas
                .open_as(&self.path(entry.id)?, access)
                .inspect_err(|error| {
                    self.engine.report(error);
                    if matches!(error.raw_os_error(), Some(2 | 3)) {
                        self.engine.read_soon(entry.parent, Duration::ZERO);
                    }
                })?;
            // The index can be behind, and adding something to the end of a file has to happen at
            // its real end.
            let mut state = self.settle(&edit, edit.state.lock().unwrap())?;
            let item = file.item(&entry.item.name)?;
            if !state.modified && !entry.is_dir() && item.version() != entry.item.version() {
                self.engine.correct(entry, item.version());
            }
            state.reached = item.size;
            state.new = false;
            if !state.modified {
                state.item = item;
            }
            Ok(Arc::new(file))
        };
        match open() {
            Ok(file) => Ok(Held { edit, file, access }),
            Err(error) => {
                self.leave(&edit, false);
                Err(error)
            }
        }
    }

    /// Creates a file or folder. A folder doesn't have to be held.
    pub fn create(
        &self,
        path: &str,
        access: Access,
        attributes: u32,
        directory: bool,
    ) -> io::Result<(Entry, Option<Held>)> {
        self.engine.reachable()?;
        let (parent, name) = self.engine.parent_of(path)?;
        let folder = self.path(parent.id)?;
        let path = if folder.is_empty() {
            name.clone()
        } else {
            format!("{folder}\\{name}")
        };
        let attributes = attributes & SETTABLE;
        let _changing = self.engine.changing(&[parent.id]);
        let nas = &self.engine.nas;
        let create = || {
            if !directory {
                let attributes = if attributes == 0 {
                    FILE_ATTRIBUTE_NORMAL
                } else {
                    attributes
                };
                return nas.create(&path, access, attributes);
            }
            nas.create_folder(&path)?;
            let rights = FILE_READ_ATTRIBUTES | FILE_WRITE_ATTRIBUTES;
            let share = SHARE_ALL;
            let folder = nas.open_as(&path, Access { rights, share })?;
            if attributes != 0 {
                folder.set_basic(attributes | DIRECTORY, [0; 3])?;
            }
            Ok(folder)
        };
        let file = create().inspect_err(|error| {
            self.engine.report(error);
            if matches!(error.raw_os_error(), Some(2 | 3 | 80 | 183)) {
                // The index is behind.
                self.engine.read_soon(parent.id, Duration::ZERO);
            }
        })?;
        let item = file.item(&name)?;
        let entry = self.engine.index.add(parent.id, &item).map_err(other)?;
        if directory {
            return Ok((entry, None));
        }
        let edit = self.join(entry.id);
        {
            let mut state = edit.state.lock().unwrap();
            state.reached = item.size;
            state.new = true;
            state.item = item;
        }
        let file = Arc::new(file);
        Ok((entry, Some(Held { edit, file, access })))
    }

    /// Writes at `offset`, or at the end of the file. With `within`, the file doesn't get any
    /// larger. With `through`, it is on the NAS when this returns.
    pub fn write(
        &self,
        held: &Held,
        data: &[u8],
        offset: Option<u64>,
        within: bool,
        through: bool,
    ) -> io::Result<usize> {
        let edit = &held.edit;
        let mut state = edit.state.lock().unwrap();
        let (start, data, direct) = loop {
            state.check()?;
            let start = offset.unwrap_or(state.item.size);
            let left = state.item.size.saturating_sub(start);
            let length = match usize::try_from(left) {
                Ok(left) if within => data.len().min(left),
                _ => data.len(),
            };
            let data = &data[..length];
            if data.is_empty() {
                return Ok(0);
            }
            let range = start..start + data.len() as u64;
            let direct = through || !state.began;
            let fits = state.piece.as_ref().is_none_or(|piece| {
                !direct
                    && Arc::ptr_eq(&piece.file, &held.file)
                    && piece.range().end == start
                    && piece.data.len() + data.len() <= PIECE
            });
            let full = state.flying.len() >= PIECES
                || !state.flying.is_empty() && self.bytes.load(Relaxed) >= MEMORY;
            // Two writes to the same place have to arrive in order.
            if state.overlaps(&range) || full {
                state = edit.settled.wait(state).unwrap();
            } else if !fits {
                self.send(edit, &mut state);
            } else {
                break (start, data, direct);
            }
        };
        let range = start..start + data.len() as u64;
        if direct {
            state.flying.push(range.clone());
            drop(state);
            let result = held.file.write_at(data, start);
            state = edit.state.lock().unwrap();
            state.flying.retain(|other| *other != range);
            edit.settled.notify_all();
            if let Err(error) = result {
                self.engine.report(&error);
                // Part of it can have arrived.
                state.new = false;
                state.changed();
                return Err(error);
            }
            state.began = true;
            state.reached = state.reached.max(range.end);
        } else {
            let piece = state.piece.get_or_insert_with(|| Piece {
                file: held.file.clone(),
                start,
                data: Vec::new(),
            });
            piece.data.extend_from_slice(data);
            if piece.data.len() >= PIECE || state.flying.is_empty() {
                self.send(edit, &mut state);
            }
        }
        state.item.size = state.item.size.max(range.end);
        state.changed();
        Ok(data.len())
    }

    /// Sends the piece that is being put together.
    fn send(&self, edit: &Arc<Edit>, state: &mut State) {
        let Some(piece) = state.piece.take() else {
            return;
        };
        state.flying.push(piece.range());
        state.reached = state.reached.max(piece.range().end);
        self.bytes.fetch_add(piece.data.len(), Relaxed);
        self.jobs.lock().unwrap().push_back((edit.clone(), piece));
        self.for_senders.notify_one();
    }

    fn send_pieces(&self) {
        let mut jobs = self.jobs.lock().unwrap();
        loop {
            let Some((edit, piece)) = jobs.pop_front() else {
                if self.stop.load(Relaxed) {
                    return;
                }
                jobs = self.for_senders.wait(jobs).unwrap();
                continue;
            };
            drop(jobs);
            let given_up = edit.state.lock().unwrap().failed.is_some();
            let result = if given_up {
                Ok(())
            } else {
                piece.file.write_at(&piece.data, piece.start)
            };
            let (range, length) = (piece.range(), piece.data.len());
            // Whoever waits for this may want to close the file right away.
            drop(piece);
            self.bytes.fetch_sub(length, Relaxed);
            let mut state = edit.state.lock().unwrap();
            state.flying.retain(|other| *other != range);
            if let Err(error) = result {
                self.engine.report(&error);
                state.fail(&error);
            }
            if state.failed.is_none() && state.flying.is_empty() {
                // Nothing waits here for a program that may take its time.
                self.send(&edit, &mut state);
            }
            drop(state);
            edit.settled.notify_all();
            jobs = self.jobs.lock().unwrap();
        }
    }

    /// Waits until the NAS has everything.
    fn settle<'a>(
        &self,
        edit: &'a Arc<Edit>,
        mut state: MutexGuard<'a, State>,
    ) -> io::Result<MutexGuard<'a, State>> {
        loop {
            self.send(edit, &mut state);
            if state.flying.is_empty() {
                break;
            }
            state = edit.settled.wait(state).unwrap();
        }
        state.check()?;
        if let Some(file) = state.grow.take()
            && state.reached < state.item.size
        {
            if let Err(error) = file.set_size(state.item.size) {
                self.engine.report(&error);
                state.fail(&error);
                return Err(error);
            }
            state.reached = state.item.size;
        }
        Ok(state)
    }

    /// Waits until the NAS has everything, and puts it on its disks if a program asks for that.
    pub fn flush(&self, held: &Held) -> io::Result<()> {
        let state = self.settle(&held.edit, held.edit.state.lock().unwrap())?;
        let changes = state.changes;
        drop(state);
        held.file.flush()?;
        let mut state = held.edit.state.lock().unwrap();
        state.flushed = state.flushed.max(changes);
        Ok(())
    }

    /// The same for all files.
    pub fn flush_all(&self) -> io::Result<()> {
        let edits: Vec<_> = self.edits.lock().unwrap().values().cloned().collect();
        for edit in edits {
            drop(self.settle(&edit, edit.state.lock().unwrap())?);
        }
        Ok(())
    }

    pub fn resize(&self, held: &Held, size: u64) -> io::Result<()> {
        let mut state = held.edit.state.lock().unwrap();
        state.check()?;
        if size > state.item.size {
            // Copying starts with this.
            state.grow = Some(held.file.clone());
            if size - state.item.size >= LARGE {
                state.item.size = size;
                state.changed();
                drop(self.settle(&held.edit, state)?);
                return Ok(());
            }
        } else {
            state = self.settle(&held.edit, state)?;
            if size < state.item.size {
                held.file.set_size(size)?;
                state.reached = size;
            }
        }
        if size == 0 {
            // Everything in it is new from here.
            self.damaged.lock().unwrap().remove(&held.edit.id);
        }
        if size != state.item.size {
            state.item.size = size;
            state.changed();
        }
        Ok(())
    }

    /// Sets attributes and dates. `None` or zero leaves one as it is.
    pub fn set_basic(
        &self,
        held: &Held,
        attributes: Option<u32>,
        dates: [u64; 3],
    ) -> io::Result<()> {
        let mut state = self.settle(&held.edit, held.edit.state.lock().unwrap())?;
        let folder = state.item.attrs & DIRECTORY;
        let normal = if folder == 0 {
            FILE_ATTRIBUTE_NORMAL
        } else {
            0
        };
        let attributes = attributes
            .map(|attributes| attributes & SETTABLE | folder)
            .map(|attributes| if attributes == 0 { normal } else { attributes });
        held.file.set_basic(attributes.unwrap_or(0), dates)?;
        let item = &mut state.item;
        if let Some(attributes) = attributes {
            item.attrs = item.attrs & !SETTABLE & !FILE_ATTRIBUTE_NORMAL | attributes;
        }
        for (date, new) in [&mut item.created, &mut item.accessed, &mut item.written]
            .into_iter()
            .zip(dates)
        {
            if new != 0 {
                *date = new;
            }
        }
        state.dated |= dates[2] != 0;
        state.modified = true;
        state.edits += 1;
        Ok(())
    }

    /// Reads from a file that was changed while it is open.
    pub fn read(&self, held: Option<&Held>, id: i64, to: &mut [u8], at: u64) -> io::Result<usize> {
        let Some(edit) = self.edit(id) else {
            // It was closed a moment ago.
            return self.open_for(FILE_READ_DATA, id, None)?.read_at(to, at);
        };
        let state = self.settle(&edit, edit.state.lock().unwrap())?;
        let (size, changes) = (state.item.size, state.changes);
        drop(state);
        if at >= size || to.is_empty() {
            return Ok(0);
        }
        let end = size.min(at + to.len() as u64);
        let to = &mut to[..(end - at) as usize];
        let file = self.open_for(FILE_READ_DATA, id, held)?;
        let start = at / PART * PART;
        if end > start + PART {
            return file.read_at(to, at);
        }
        let mut part = edit.part.lock().unwrap();
        let fresh = part.as_ref().is_some_and(|part| {
            part.start == start && part.changes == changes && part.read.elapsed() < PART_LASTS
        });
        if !fresh {
            let read = Instant::now();
            let length = (size - start).min(PART) as usize;
            *part = Some(Part {
                start,
                changes,
                read,
                data: file.read_block(start, length)?,
            });
        }
        let data = part.as_ref().map_or(&[][..], |part| &part.data);
        let from = (at - start) as usize;
        let length = to.len().min(data.len().saturating_sub(from));
        to[..length].copy_from_slice(&data[from..from + length]);
        Ok(length)
    }

    /// Marks something to be deleted when the last program closes it, or takes that back.
    pub fn set_delete(&self, entry: &Entry, held: Option<&Held>, delete: bool) -> io::Result<()> {
        if !delete {
            let marked = self.deleting.lock().unwrap().remove(&entry.id);
            return match (marked, &self.engine.nas.direct) {
                (Some(Deleting::Windows(file)), _) => file.set_delete(false),
                (Some(Deleting::Direct(marked)), Some(direct)) => direct
                    .keep(marked, &self.path(entry.id)?)
                    .inspect_err(|error| self.unclear(error, &[entry.parent])),
                _ => Ok(()),
            };
        }
        if let Some((direct, entry)) = self.direct(entry.id, held)? {
            match direct.mark(&self.path(entry.id)?, &entry.item) {
                Answer::Done(marked) => {
                    let marked = Deleting::Direct(marked);
                    self.deleting.lock().unwrap().insert(entry.id, marked);
                    return Ok(());
                }
                Answer::Not => {}
                Answer::Unclear(error) => {
                    self.unclear(&error, &[entry.parent]);
                    return Err(error);
                }
            }
        }
        let file = self.open_for(DELETE, entry.id, held)?;
        file.set_delete(true)?;
        let marked = Deleting::Windows(file);
        self.deleting.lock().unwrap().insert(entry.id, marked);
        Ok(())
    }

    /// The direct connection and how the file looks now, if that is the way to rename or delete
    /// it. A file that is open for writing already has a way.
    fn direct(&self, id: i64, held: Option<&Held>) -> io::Result<Option<(&Direct, Entry)>> {
        let direct = self.engine.nas.direct.as_ref();
        let Some(direct) = direct.filter(|direct| held.is_none() && direct.is_connected()) else {
            return Ok(None);
        };
        self.engine.reachable()?;
        // This waits until it is closed on the NAS.
        if self.edit(id).is_some() {
            return Ok(None);
        }
        let entry = self.engine.index.by_id(id).map_err(other)?;
        Ok(entry
            .filter(|entry| entry.item.attrs & (DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) == 0)
            .map(|entry| (direct, entry)))
    }

    /// Has these folders read again, because nobody knows what the NAS did.
    fn unclear(&self, error: &io::Error, folders: &[i64]) {
        self.engine.report(error);
        for folder in folders {
            self.engine.read_soon(*folder, Duration::ZERO);
        }
    }

    /// The program's own opening if that can be used for this, or a new one.
    fn open_for(&self, rights: u32, id: i64, held: Option<&Held>) -> io::Result<Arc<NasFile>> {
        if let Some(held) = held.filter(|held| held.allows(rights)) {
            return Ok(held.file.clone());
        }
        self.engine.reachable()?;
        drop(self.edit(id));
        let access = Access {
            rights: rights | FILE_READ_ATTRIBUTES,
            share: SHARE_ALL,
        };
        let file = self.engine.nas.open_as(&self.path(id)?, access);
        file.map(Arc::new)
            .inspect_err(|error| self.engine.report(error))
    }

    pub fn rename(
        &self,
        entry: &Entry,
        held: Option<&Held>,
        to: &str,
        replace: bool,
    ) -> io::Result<()> {
        let index = &self.engine.index;
        let gone = || error(ERROR_FILE_NOT_FOUND);
        let entry = index.by_id(entry.id).map_err(other)?.ok_or_else(gone)?;
        let (parent, name) = self.engine.parent_of(to)?;
        if let Some(edit) = self.edit(entry.id) {
            drop(self.settle(&edit, edit.state.lock().unwrap())?);
        }
        let target = index.child(parent.id, &name).map_err(other)?;
        let target = target.filter(|target| target.id != entry.id);
        if entry.is_dir() || target.as_ref().is_some_and(Entry::is_dir) {
            // Anything in it can be in the way.
            self.wait_for_closing();
        } else if let Some(target) = &target {
            drop(self.edit(target.id));
        }
        if target.is_some() && !replace {
            return Err(error(ERROR_ALREADY_EXISTS));
        }
        if target.is_some() && self.damaged.lock().unwrap().contains(&entry.id) {
            // Programs save to a new file and then put that in place of the old one. The new one
            // isn't complete, so keep the old one.
            return Err(error(ERROR_WRITE_FAULT));
        }
        let folder = self.path(parent.id)?;
        let inside = format!("{folder}\\").starts_with(&format!("{}\\", self.path(entry.id)?));
        if entry.is_dir() && inside {
            return Err(error(ERROR_INVALID_PARAMETER));
        }
        let path = if folder.is_empty() {
            name.clone()
        } else {
            format!("{folder}\\{name}")
        };
        if let Some((direct, entry)) = self.direct(entry.id, held)? {
            let from = self.path(entry.id)?;
            let _changing = self.engine.changing(&[entry.parent, parent.id]);
            match direct.rename(&from, &path, replace, &entry.item) {
                Answer::Done(()) => {
                    return index.rename(entry.id, parent.id, &name).map_err(other);
                }
                Answer::Not => {}
                Answer::Unclear(error) => {
                    self.unclear(&error, &[entry.parent, parent.id]);
                    return Err(error);
                }
            }
        }
        let file = self.open_for(DELETE, entry.id, held)?;
        let _changing = self.engine.changing(&[entry.parent, parent.id]);
        file.rename(&path, replace).inspect_err(|error| {
            self.engine.report(error);
            self.engine.read_soon(parent.id, Duration::ZERO);
        })?;
        index.rename(entry.id, parent.id, &name).map_err(other)
    }

    /// Call this when a program closes a file. Returns when the NAS has everything in it.
    pub fn release_soon(&self, held: Held) {
        let edit = held.edit.clone();
        let mut state = self.settle_last(&edit);
        if state.modified {
            let mut closing = self.closing.lock().unwrap();
            if closing.len() < MAX_CLOSING && !self.stop.load(Relaxed) {
                state.closing += 1;
                drop(state);
                closing.push_back(held);
                drop(closing);
                self.for_closers.notify_one();
                return;
            }
        }
        drop(state);
        self.release(held);
    }

    fn close_files(&self) {
        let mut closing = self.closing.lock().unwrap();
        loop {
            if let Some(held) = closing.pop_front() {
                drop(closing);
                self.finish(held, true);
                closing = self.closing.lock().unwrap();
            } else if self.stop.load(Relaxed) {
                return;
            } else {
                closing = self.for_closers.wait(closing).unwrap();
            }
        }
    }

    /// The same, but returns when the file is closed on the NAS as well.
    pub fn release(&self, held: Held) {
        self.finish(held, false);
    }

    fn finish(&self, held: Held, closing: bool) {
        let edit = held.edit.clone();
        let state = self.settle_last(&edit);
        if state.modified {
            let edits = state.edits;
            let entry = self.engine.index.by_id(edit.id).ok().flatten();
            let parent = entry.as_ref().map_or(0, |entry| entry.parent);
            let _changing = self.engine.changing(&[parent]);
            let name = entry.map_or(String::new(), |entry| entry.item.name);
            match self.close(held, state, &name) {
                Ok(item) => {
                    let _ = self.engine.index.set_item(edit.id, &item);
                    let mut state = edit.state.lock().unwrap();
                    // Another program can be changing it at the same time.
                    if state.edits == edits {
                        state.modified = false;
                        state.item = item;
                    }
                }
                // Then it is unknown, and will be compared the next time it is opened.
                Err(error) => {
                    self.engine.report(&error);
                    let _ = self.engine.index.stamp(edit.id);
                    self.engine.read_soon(parent, Duration::ZERO);
                }
            }
            self.engine.wrote(edit.id);
        } else {
            drop(state);
            drop(held);
        }
        self.leave(&edit, closing);
        edit.settled.notify_all();
    }

    /// Closes a changed file that the NAS has completely. Returns how the NAS has it now.
    ///
    /// A NAS can take seconds to give a changed file its new date, which looks like another change.
    /// Setting that date here is no solution: Samba then keeps it, whatever others change in the
    /// next seconds.
    fn close(&self, held: Held, state: MutexGuard<State>, name: &str) -> io::Result<Item> {
        let Held { edit, file, access } = held;
        let shared = access.share & FILE_SHARE_WRITE != 0;
        // Nobody else could write to it.
        let certain =
            state.new && !shared && state.failed.is_none() && state.reached == state.item.size;
        if state.dated && certain {
            let expected = Item {
                name: name.into(),
                // Samba only repeats the date here. Others are asked every time.
                changed: state.item.written,
                ..state.item.clone()
            };
            drop(state);
            return self.close_dated(&file, expected);
        }
        if state.dated || state.failed.is_some() || state.changes == state.flushed {
            drop(state);
            return file.item(name);
        }
        if !shared {
            // The state stays locked, so nothing can be added in the meantime.
            let size = if certain {
                state.reached
            } else {
                file.item("")?.size
            };
            if let Err(error) = file.update_date(size) {
                self.engine.report(&error);
            }
            drop(state);
            return file.item(name);
        }
        // Another device can be making the file larger at this moment, so that is not possible.
        let new = state.new;
        drop(state);
        let mut file = file;
        if new {
            // Closing it has the same effect. For other files, Windows only does that seconds later.
            match Arc::try_unwrap(file) {
                Ok(closed) => {
                    drop(closed);
                    return self.engine.nas.item(&self.path(edit.id)?, name);
                }
                Err(in_use) => file = in_use,
            }
        }
        // This works too, but takes the NAS much longer.
        if let Err(error) = file.flush() {
            self.engine.report(&error);
        }
        file.item(name)
    }

    /// The same for a new file with a date that was chosen by a program. Such files often come in
    /// large numbers, so a NAS that always keeps exactly what was set isn't asked every time.
    fn close_dated(&self, file: &NasFile, expected: Item) -> io::Result<Item> {
        let agreed = self.agreed.fetch_add(1, Relaxed);
        if agreed >= AGREES && !agreed.is_multiple_of(CHECK_EVERY) {
            return Ok(expected);
        }
        let item = file.item(&expected.name)?;
        let accessed = item.accessed;
        if item
            != (Item {
                accessed,
                ..expected
            })
        {
            self.agreed.store(0, Relaxed);
        }
        Ok(item)
    }

    /// Call this when the last program closes something that has to be deleted.
    pub fn delete(&self, entry: &Entry, held: Option<Held>) -> io::Result<()> {
        if let Some(held) = &held {
            // Nobody will ever read what is still on its way.
            let mut state = held.edit.state.lock().unwrap();
            state.fail(&error(ERROR_DELETE_PENDING));
            while !state.flying.is_empty() {
                state = held.edit.settled.wait(state).unwrap();
            }
        }
        let current = self.engine.index.by_id(entry.id).map_err(other)?;
        let Entry { parent, item, .. } = current.unwrap_or_else(|| entry.clone());
        let _changing = self.engine.changing(&[parent]);
        let marked = self.deleting.lock().unwrap().remove(&entry.id);
        let through_windows = || {
            let file = self.open_for(DELETE, entry.id, held.as_ref())?;
            file.set_delete(true)
        };
        let result = match (marked, &self.engine.nas.direct) {
            (Some(Deleting::Direct(marked)), Some(direct)) => {
                self.path(entry.id)
                    .and_then(|path| match direct.delete(marked, &path, &item) {
                        Answer::Done(()) => Ok(()),
                        Answer::Not => through_windows(),
                        Answer::Unclear(error) => {
                            self.engine.report(&error);
                            Err(error)
                        }
                    })
            }
            (Some(marked), _) => {
                drop(marked);
                Ok(())
            }
            // Some programs open a file with the request to delete it afterwards.
            (None, _) => through_windows(),
        };
        if let Some(held) = held {
            let edit = held.edit.clone();
            drop(held);
            self.leave(&edit, false);
        }
        if let Err(error) = result {
            self.engine.read_soon(parent, Duration::ZERO);
            return Err(error);
        }
        self.damaged.lock().unwrap().remove(&entry.id);
        self.engine.index.remove(entry.id).map_err(other)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        engine::join,
        index::{Index, ROOT},
        nas::Nas,
    };
    use std::{fs, os::windows::io::AsRawHandle, path::PathBuf};

    const READ_WRITE: Access = Access {
        rights: FILE_READ_DATA
            | FILE_WRITE_DATA
            | FILE_APPEND_DATA
            | FILE_READ_ATTRIBUTES
            | FILE_WRITE_ATTRIBUTES
            | DELETE
            | SYNCHRONIZE,
        share: SHARE_ALL,
    };

    struct Fixture {
        folder: PathBuf,
        engine: Arc<Engine>,
        writer: Arc<Writer>,
        threads: Vec<thread::JoinHandle<()>>,
    }

    /// Numbers that look random but are the same every time.
    struct Dice(u64);

    impl Dice {
        fn roll(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % limit
        }

        fn bytes(&mut self, length: usize) -> Vec<u8> {
            (0..length).map(|_| self.roll(256) as u8).collect()
        }
    }

    impl Fixture {
        /// `watched` has the engine follow the folder in the background, like for a real NAS.
        fn new(name: &str, watched: bool) -> Self {
            let folder =
                std::env::temp_dir().join(format!("neardisk-write-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&folder);
            fs::create_dir_all(folder.join("share")).unwrap();
            let share = folder.join("share").to_str().unwrap().to_string();
            let index = Index::open(&folder.join("index.db"), &share).unwrap();
            let engine = Engine::new(index, Nas::new(&share));
            let writer = Writer::new(engine.clone());
            let mut threads = writer.start();
            if watched {
                threads.extend(engine.start());
            }
            engine.visit(&engine.find("").unwrap()).unwrap();
            Self {
                folder,
                engine,
                writer,
                threads,
            }
        }

        fn create(&self, path: &str) -> (Entry, Held) {
            let created = self.writer.create(path, READ_WRITE, 0, false);
            let (entry, held) = created.unwrap();
            (entry, held.unwrap())
        }

        fn create_folder(&self, path: &str) -> Entry {
            let created = self.writer.create(path, READ_WRITE, 0, true);
            created.unwrap().0
        }

        fn write(&self, held: &Held, data: &[u8], offset: u64) {
            let written = self.writer.write(held, data, Some(offset), false, false);
            assert_eq!(written.unwrap(), data.len());
        }

        fn save(&self, path: &str, data: &[u8]) -> Entry {
            let (entry, held) = self.create(path);
            self.write(&held, data, 0);
            self.writer.release(held);
            entry
        }

        fn delete(&self, entry: &Entry) -> io::Result<()> {
            self.writer.set_delete(entry, None, true)?;
            self.writer.delete(entry, None)
        }

        fn disk(&self, path: &str) -> Vec<u8> {
            fs::read(self.folder.join("share").join(path)).unwrap()
        }

        fn exists(&self, path: &str) -> bool {
            self.folder.join("share").join(path).exists()
        }

        /// Whether the index knows exactly what is on the NAS.
        fn assert_known(&self, path: &str) {
            let entry = self.engine.find(path).unwrap();
            let version = self.engine.nas.version(path).unwrap();
            assert_eq!(entry.item.version(), version, "{path}");
        }

        fn finish(self) {
            self.writer.stop();
            self.engine.stop();
            join(self.threads, Duration::from_secs(20)).unwrap();
            assert_eq!(self.writer.bytes.load(Relaxed), 0);
            assert!(self.writer.edits.lock().unwrap().is_empty());
            // They keep the index open.
            drop(self.writer);
            drop(self.engine);
            fs::remove_dir_all(self.folder).unwrap();
        }
    }

    fn code<T>(result: io::Result<T>) -> Option<u32> {
        Some(result.err()?.raw_os_error()? as u32)
    }

    #[test]
    fn saves_files_of_every_size() {
        let fixture = Fixture::new("sizes", false);
        let mut dice = Dice(1);
        for (i, size) in [0, 1, 4095, 4096, 1 << 20, 5_000_001]
            .into_iter()
            .enumerate()
        {
            for step in [777_777, 65_536, 3_000_000] {
                let data = dice.bytes(size);
                let path = format!("{i} {step}.bin");
                let (entry, held) = fixture.create(&path);
                // Copying a file starts with its final size.
                fixture.writer.resize(&held, size as u64).unwrap();
                for (n, part) in data.chunks(step).enumerate() {
                    fixture.write(&held, part, (n * step) as u64);
                }
                let view = fixture.writer.view(entry.id);
                assert!(view.is_none_or(|item| item.size == size as u64));
                fixture.writer.release(held);
                assert!(fixture.disk(&path) == data, "{path}");
                fixture.assert_known(&path);
            }
        }
        fixture.finish();
    }

    #[test]
    fn many_small_writes_become_a_few_large_ones() {
        let fixture = Fixture::new("small", false);
        let data = Dice(2).bytes(300_000);
        let (_, held) = fixture.create("log.txt");
        for part in data.chunks(100) {
            // Always at the end, wherever that is.
            let written = fixture.writer.write(&held, part, None, false, false);
            assert_eq!(written.unwrap(), part.len());
        }
        fixture.writer.flush(&held).unwrap();
        assert!(fixture.disk("log.txt") == data);
        fixture.writer.release(held);
        fixture.assert_known("log.txt");
        fixture.finish();
    }

    #[test]
    fn behaves_like_a_local_file() {
        let fixture = Fixture::new("model", false);
        for seed in 1..=12 {
            let mut dice = Dice(seed * 7919);
            let path = format!("{seed}.bin");
            let (entry, first) = fixture.create(&path);
            let second = fixture.writer.hold(&entry, READ_WRITE).unwrap();
            let mut model: Vec<u8> = Vec::new();
            let mut at = 0;
            for _ in 0..150 {
                let held = if dice.roll(3) == 0 { &second } else { &first };
                match dice.roll(20) {
                    0 => {
                        let size = dice.roll(400_000);
                        fixture.writer.resize(held, size as u64).unwrap();
                        model.resize(size, 0);
                    }
                    1 => fixture.writer.flush(held).unwrap(),
                    2..=7 => {
                        let from = dice.roll(model.len() + 1);
                        let mut buffer = vec![0; 1 + dice.roll(100_000)];
                        let own = (dice.roll(2) == 0).then_some(held);
                        let writer = &fixture.writer;
                        let read = writer.read(own, entry.id, &mut buffer, from as u64);
                        let read = read.unwrap();
                        let expected = &model[from..model.len().min(from + buffer.len())];
                        assert!(&buffer[..read] == expected, "seed {seed}, at {from}");
                    }
                    kind => {
                        let largest = if kind == 8 { 1_500_000 } else { 30_000 };
                        let length = 1 + dice.roll(largest);
                        let data = dice.bytes(length);
                        // Mostly one after another.
                        if dice.roll(4) == 0 {
                            at = dice.roll(model.len() + 50_000);
                        }
                        let within = dice.roll(10) == 0;
                        let result = fixture.writer.write(
                            held,
                            &data,
                            Some(at as u64),
                            within,
                            dice.roll(8) == 0,
                        );
                        let mut end = at + length;
                        if within {
                            end = end.min(model.len()).max(at);
                        }
                        assert_eq!(result.unwrap(), end - at);
                        if end > at {
                            model.resize(model.len().max(end), 0);
                            model[at..end].copy_from_slice(&data[..end - at]);
                            at = end;
                        }
                    }
                }
                let size = fixture.writer.view(entry.id).map_or(0, |item| item.size);
                assert_eq!(size, model.len() as u64);
            }
            fixture.writer.release(first);
            assert!(fixture.disk(&path) == model, "seed {seed}");
            fixture.writer.release(second);
            assert!(fixture.disk(&path) == model, "seed {seed}");
            fixture.assert_known(&path);
        }
        fixture.finish();
    }

    /// Has Windows refuse writes to a part of a file, like a failing NAS would.
    fn block(file: &fs::File, start: u32, length: u32) {
        use windows_sys::Win32::System::IO::OVERLAPPED;
        let mut place = OVERLAPPED::default();
        place.Anonymous.Anonymous.Offset = start;
        let flags = LOCKFILE_EXCLUSIVE_LOCK;
        let handle = file.as_raw_handle();
        assert_ne!(0, unsafe {
            LockFileEx(handle, flags, 0, length, 0, &mut place)
        });
    }

    #[test]
    fn a_failure_is_reported_and_never_replaces_a_good_file() {
        let fixture = Fixture::new("failure", false);
        fixture.save("report.txt", b"the good version");
        let data = Dice(3).bytes(1 << 20);
        for tell in [true, false] {
            let (entry, held) = fixture.create("report.tmp");
            let path = fixture.folder.join("share").join("report.tmp");
            let other = fs::OpenOptions::new().write(true).open(path).unwrap();
            block(&other, 4 << 20, 100);
            for i in 0..4 {
                fixture.write(&held, &data, i << 20);
            }
            // This one can't arrive, but that isn't known yet.
            fixture.write(&held, &data, 4 << 20);
            if tell {
                let expected = Some(ERROR_LOCK_VIOLATION);
                assert_eq!(code(fixture.writer.flush(&held)), expected);
                let again = fixture.writer.write(&held, b"x", Some(0), false, false);
                assert_eq!(code(again), expected);
                let date = fixture.writer.set_basic(&held, None, [0, 0, 1 << 56]);
                assert_eq!(code(date), expected);
            }
            fixture.writer.release(held);
            let lost = fixture.writer.lost();
            assert_eq!(lost.len(), usize::from(!tell), "{lost:?}");
            assert_eq!(fixture.writer.incomplete(), ["report.tmp"]);
            drop(other);

            let writer = &fixture.writer;
            let replace = || writer.rename(&entry, None, "report.txt", true);
            assert_eq!(code(replace()), Some(ERROR_WRITE_FAULT));
            assert_eq!(fixture.disk("report.txt"), b"the good version");
            if tell {
                fixture.delete(&entry).unwrap();
                continue;
            }
            // Saving it once more makes it good.
            let held = writer.hold(&entry, READ_WRITE).unwrap();
            writer.resize(&held, 0).unwrap();
            fixture.write(&held, b"the new version", 0);
            writer.release(held);
            replace().unwrap();
            assert_eq!(fixture.disk("report.txt"), b"the new version");
            assert!(!fixture.exists("report.tmp"));
        }
        assert!(fixture.writer.incomplete().is_empty());
        fixture.finish();
    }

    #[test]
    fn shows_what_is_still_on_its_way() {
        let fixture = Fixture::new("saving", false);
        let nothing = (vec![], 0);
        let (_, held) = fixture.create("a");
        fixture.write(&held, b"1234", 0);
        fixture.writer.flush(&held).unwrap();
        assert_eq!(fixture.writer.saving(), nothing);
        held.edit.state.lock().unwrap().flying.push(10..110);
        assert_eq!(fixture.writer.saving(), (vec!["a".into()], 100));
        {
            // Waiting for the NAS to do something else with it.
            let _busy = held.edit.state.lock().unwrap();
            assert_eq!(fixture.writer.saving(), (vec!["a".into()], 0));
        }
        held.edit.state.lock().unwrap().flying.clear();
        fixture.writer.release(held);
        assert_eq!(fixture.writer.saving(), nothing);
        fixture.finish();
    }

    #[test]
    fn locks_are_real() {
        let fixture = Fixture::new("locks", false);
        let entry = fixture.save("a.txt", b"hello");
        let path = fixture.folder.join("share").join("a.txt");
        let access = Access {
            share: FILE_SHARE_READ,
            ..READ_WRITE
        };
        let held = fixture.writer.hold(&entry, access).unwrap();
        // Someone who reads it has to allow the writing that is already going on.
        assert_eq!(fs::read(&path).unwrap(), b"hello");
        let write = || fs::OpenOptions::new().write(true).open(&path);
        assert_eq!(code(write()), Some(ERROR_SHARING_VIOLATION));
        fixture.writer.release(held);
        // Not a moment later.
        let other = write().unwrap();
        let access = Access {
            share: 0,
            ..READ_WRITE
        };
        let result = fixture.writer.hold(&entry, access);
        assert_eq!(code(result), Some(ERROR_SHARING_VIOLATION));
        // Short locks are waited for.
        let waiting = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            drop(other);
        });
        fixture
            .writer
            .release(fixture.writer.hold(&entry, access).unwrap());
        waiting.join().unwrap();
        fixture.finish();
    }

    #[test]
    fn dates_and_attributes_stay_as_set() {
        let fixture = Fixture::new("dates", false);
        let writer = &fixture.writer;
        let (entry, held) = fixture.create("a.txt");
        fixture.write(&held, b"one", 0);
        let date = 131_000_000_000_000_000;
        let hidden = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_ARCHIVE;
        let set = |attributes, dates| fixture.writer.set_basic(&held, attributes, dates);
        set(Some(hidden), [date - 1000, 0, date]).unwrap();
        let view = fixture.writer.view(entry.id).unwrap();
        assert_eq!((view.attrs, view.written), (hidden, date));
        fixture.writer.release(held);
        let item = fixture.engine.find("a.txt").unwrap().item;
        assert_eq!((item.attrs, item.written), (hidden, date));
        assert_eq!(item.created, date - 1000);
        fixture.assert_known("a.txt");

        // Without that, the NAS decides, and the index knows the result right away.
        for share in [SHARE_ALL, FILE_SHARE_READ] {
            let access = Access {
                share,
                ..READ_WRITE
            };
            let (entry, held) = fixture.create("b.txt");
            writer.release(held);
            let before = time();
            thread::sleep(Duration::from_millis(50));
            let held = writer.hold(&entry, access).unwrap();
            fixture.write(&held, &[7; 100_001], 0);
            fixture.write(&held, b"end", 200_000);
            writer.release(held);
            let item = fixture.engine.find("b.txt").unwrap().item;
            assert!(item.written > before && item.written <= time());
            assert_eq!(item.size, 200_003);
            thread::sleep(Duration::from_millis(50));
            fixture.assert_known("b.txt");
            let data = fixture.disk("b.txt");
            assert_eq!(data.len(), 200_003);
            assert!(data[..100_001].iter().all(|byte| *byte == 7) && data.ends_with(b"\0end"));
            fixture.delete(&entry).unwrap();
        }

        let folder = fixture.create_folder("folder");
        let held = fixture.writer.hold(&folder, READ_WRITE).unwrap();
        let system = FILE_ATTRIBUTE_SYSTEM;
        writer.set_basic(&held, Some(system), [0; 3]).unwrap();
        writer.release(held);
        let folder = fixture.engine.find("folder").unwrap();
        assert_eq!(folder.item.attrs, system | DIRECTORY);
        assert!(folder.is_dir());
        fixture.finish();
    }

    #[test]
    fn a_new_file_is_known_without_asking_too_much() {
        let fixture = Fixture::new("asking", false);
        let writer = &fixture.writer;
        let date = 131_000_000_000_000_000;
        let save = |name: &str, share, dated| {
            let access = Access {
                share,
                ..READ_WRITE
            };
            let (entry, held) = writer.create(name, access, 0, false).unwrap();
            let held = held.unwrap();
            writer.resize(&held, 5000).unwrap();
            fixture.write(&held, &[1; 3000], 0);
            fixture.write(&held, &[2; 2000], 3000);
            if dated {
                writer.set_basic(&held, None, [0, 0, date]).unwrap();
            }
            writer.release(held);
            assert_eq!(fixture.disk(name).len(), 5000);
            fixture.engine.index.by_id(entry.id).unwrap().unwrap().item
        };
        for (i, share) in [SHARE_ALL, FILE_SHARE_READ, 0].into_iter().enumerate() {
            for dated in [false, true] {
                let name = format!("{i}-{dated}");
                let item = save(&name, share, dated);
                assert_eq!((item.size, item.written == date), (5000, dated));
                fixture.assert_known(&name);
            }
        }
        // Windows does more than repeat the date, so it is asked every time.
        assert_eq!(writer.agreed.load(Relaxed), 0);
        writer.agreed.store(CHECK_EVERY - 1, Relaxed);
        let item = save("trusted", 0, true);
        assert_eq!((item.size, item.written, item.changed), (5000, date, date));
        // But not forever.
        save("checked", 0, true);
        fixture.assert_known("checked");
        assert_eq!(writer.agreed.load(Relaxed), 0);
        fixture.finish();
    }

    #[test]
    fn a_file_that_is_being_closed_is_never_seen_halfway() {
        let fixture = Fixture::new("closing", true);
        let writer = &fixture.writer;
        let mut dice = Dice(9);
        for i in 0..150 {
            let name = format!("{i}.txt");
            let share = [SHARE_ALL, FILE_SHARE_READ, 0][i % 3];
            let access = Access {
                share,
                ..READ_WRITE
            };
            let (entry, held) = writer.create(&name, access, 0, false).unwrap();
            let held = held.unwrap();
            let length = 1 + dice.roll(9000);
            let data = dice.bytes(length);
            fixture.write(&held, &data, 0);
            writer.release_soon(held);
            match i % 5 {
                // Whatever is seen first has to be what the NAS says from then on.
                0 => {
                    let view = writer.view(entry.id);
                    let known = fixture.engine.index.by_id(entry.id).unwrap().unwrap().item;
                    let seen = view.unwrap_or_else(|| known.clone());
                    assert_eq!(seen.version(), known.version());
                    assert_eq!(seen.version(), fixture.engine.nas.version(&name).unwrap());
                }
                1 => {
                    let mut read = vec![0; data.len()];
                    let length = writer.read(None, entry.id, &mut read, 0).unwrap();
                    assert!(read[..length] == data);
                }
                // Even if it was opened without sharing it.
                2 => {
                    let held = writer.hold(&entry, READ_WRITE).unwrap();
                    fixture.write(&held, b"!", data.len() as u64);
                    writer.release_soon(held);
                    writer.view(entry.id);
                    assert_eq!(fixture.disk(&name).len(), data.len() + 1);
                }
                3 => {
                    writer
                        .rename(&entry, None, &format!("moved {i}"), false)
                        .unwrap();
                    assert!(fixture.disk(&format!("moved {i}")) == data);
                }
                _ => {
                    fixture.delete(&entry).unwrap();
                    assert!(!fixture.exists(&name));
                }
            }
        }
        // Closing many at once, and stopping before that is finished.
        for i in 0..100 {
            let (_, held) = fixture.create(&format!("last {i}"));
            fixture.write(&held, &[7; 500], 0);
            writer.release_soon(held);
        }
        writer.stop();
        writer.wait_for_closing();
        for i in 0..100 {
            fixture.assert_known(&format!("last {i}"));
        }
        fixture.finish();
    }

    #[test]
    fn moving_and_deleting() {
        let fixture = Fixture::new("moving", false);
        let writer = &fixture.writer;
        let find = |path: &str| fixture.engine.find(path);
        let one = fixture.create_folder("one");
        let two = fixture.create_folder("two");
        fixture.create_folder("one\\inside");
        let file = fixture.save("one\\inside\\a.txt", b"a");
        let other = fixture.save("b.txt", b"b");

        let again = writer.create("B.TXT", READ_WRITE, 0, false).map(|_| ());
        assert!(matches!(code(again), Some(80 | 183)));
        let again = writer.create("ONE", READ_WRITE, 0, true).map(|_| ());
        assert!(matches!(code(again), Some(80 | 183)));
        let nowhere = writer.create("three\\a", READ_WRITE, 0, false);
        assert_eq!(code(nowhere), Some(3));

        // A whole folder.
        writer.rename(&one, None, "two\\Eins", false).unwrap();
        assert!(fixture.exists("two\\Eins\\inside\\a.txt"));
        assert_eq!(find("TWO\\eins\\inside\\a.txt").unwrap().id, file.id);
        assert_eq!(code(find("one")), Some(2));
        // Not into itself.
        for to in ["two\\Eins\\Eins", "two\\Eins\\inside\\x"] {
            let result = writer.rename(&one, None, to, false);
            assert_eq!(code(result), Some(ERROR_INVALID_PARAMETER));
        }
        // Only the case.
        writer.rename(&other, None, "B.txt", false).unwrap();
        assert_eq!(find("b.txt").unwrap().item.name, "B.txt");
        let names = fs::read_dir(fixture.folder.join("share")).unwrap();
        assert!(names.flatten().any(|name| name.file_name() == "B.txt"));
        // Over another file, only if that was asked for.
        let to = "two\\Eins\\inside\\a.txt";
        let result = writer.rename(&other, None, to, false);
        assert_eq!(code(result), Some(ERROR_ALREADY_EXISTS));
        writer.rename(&other, None, to, true).unwrap();
        assert_eq!(fixture.disk(to), b"b");
        assert_eq!(find(to).unwrap().id, other.id);
        assert_eq!(code(find("B.txt")), Some(2));
        assert!(fixture.engine.index.by_id(file.id).unwrap().is_none());

        // Only empty folders can be deleted.
        let result = fixture.delete(&two);
        assert_eq!(code(result), Some(ERROR_DIR_NOT_EMPTY));
        // It can be taken back until it is closed.
        writer.set_delete(&other, None, true).unwrap();
        writer.set_delete(&other, None, false).unwrap();
        assert_eq!(fixture.disk(to), b"b");
        // While it is being written.
        let held = writer.hold(&other, READ_WRITE).unwrap();
        for i in 0..20 {
            fixture.write(&held, &[1; 1 << 20], i << 20);
        }
        writer.set_delete(&other, Some(&held), true).unwrap();
        writer.delete(&other, Some(held)).unwrap();
        assert!(!fixture.exists(to));
        for path in ["two\\Eins\\inside", "two\\Eins", "two"] {
            fixture.delete(&find(path).unwrap()).unwrap();
            assert!(!fixture.exists(path) && find(path).is_err());
        }
        assert!(fixture.writer.lost().is_empty());
        fixture.finish();
    }

    /// The NAS reports what this PC changes as well, and folders are read again all the time.
    /// None of that may bring back something old.
    #[test]
    fn own_changes_are_never_undone() {
        let fixture = Fixture::new("own", true);
        fixture.create_folder("folder 0");
        fixture.create_folder("folder 1");
        let end = Instant::now() + Duration::from_secs(4);
        thread::scope(|scope| {
            for thread in 0..4 {
                let fixture = &fixture;
                scope.spawn(move || {
                    let find = |path: &str| fixture.engine.find(path);
                    let folder = format!("folder {}", thread % 2);
                    let mut i = 0;
                    // A busy computer needs longer to do enough.
                    while Instant::now() < end || i < 20 {
                        i += 1;
                        let (a, b) = (
                            format!("{folder}\\{thread} {i} a"),
                            format!("{folder}\\{thread} {i} b"),
                        );
                        let entry = fixture.save(&a, &vec![7; i]);
                        fixture.engine.read_soon(entry.parent, Duration::ZERO);
                        assert_eq!(find(&a).unwrap().item.size, i as u64);
                        fixture.writer.rename(&entry, None, &b, false).unwrap();
                        assert!(find(&a).is_err());
                        thread::sleep(Duration::from_millis(i as u64 % 7));
                        let found = find(&b).unwrap();
                        assert_eq!((found.id, found.item.size), (entry.id, i as u64));
                        if i % 2 == 0 {
                            fixture.delete(&entry).unwrap();
                            assert!(find(&b).is_err());
                        }
                    }
                });
            }
        });
        fixture.engine.used();
        for folder in ["folder 0", "folder 1"] {
            let entry = fixture.engine.find(folder).unwrap();
            assert_ne!(entry.parent, 0);
            let mut known = Vec::new();
            let add = |entry: Entry| {
                known.push(entry.item.name);
                true
            };
            fixture.engine.index.children(entry.id, None, add).unwrap();
            let real = fs::read_dir(fixture.folder.join("share").join(folder)).unwrap();
            let real: HashSet<_> = real
                .flatten()
                .map(|file| file.file_name().into_string().unwrap())
                .collect();
            assert!(real.len() > 10);
            assert_eq!(known.into_iter().collect::<HashSet<_>>(), real);
        }
        assert!(fixture.engine.find("").unwrap().id == ROOT);
        fixture.finish();
    }
}
