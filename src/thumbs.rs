//! Has Windows make thumbnails before anyone needs them.
//!
//! Windows keeps every thumbnail it made, so a folder that was prepared shows them right away.
//! Separate helper processes do the asking, without administrator rights: all kinds of codecs
//! read these files, and a broken file should not be able to harm the drive.

use crate::{
    cache::tag,
    engine::Engine,
    fetch::{Fetcher, HELPERS},
    index::Entry,
    win::{self, Handle},
};
use std::{
    collections::VecDeque,
    ffi::c_void,
    fs::File,
    io::{self, BufRead, BufReader, Write},
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
        mpsc::{Receiver, RecvTimeoutError, channel},
    },
    thread,
    time::{Duration, Instant},
};
use windows_sys::{
    Win32::{
        System::{
            Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx},
            Diagnostics::Debug::{
                SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SEM_NOOPENFILEERRORBOX, SetErrorMode,
            },
            Threading::TerminateProcess,
        },
        UI::Shell::SHCreateItemFromParsingName,
    },
    core::{GUID, HRESULT},
};

/// The argument that starts a helper.
pub const HELPER: &str = "thumbnails";
/// Nobody may have read from the drive for this long.
const UNUSED: Duration = Duration::from_secs(10);
/// Windows gets this long for one file.
const PATIENCE: Duration = Duration::from_secs(60);
/// Look for new files this often.
const AGAIN: Duration = Duration::from_secs(300);
const BATCH: usize = 500;
/// Windows scales this one down for all smaller sizes.
const SIZE: u32 = 256;
const KINDS: [&str; 29] = [
    "jpg", "jpeg", "jfif", "png", "heic", "heif", "webp", "avif", "gif", "bmp", "tif", "tiff",
    "dng", "cr2", "cr3", "nef", "arw", "orf", "rw2", "raf", "mp4", "m4v", "mov", "mkv", "avi",
    "wmv", "webm", "mpg", "mts",
];

fn has_thumbnail(entry: &Entry) -> bool {
    let end = entry.item.name.rsplit_once('.').map_or("", |(_, end)| end);
    KINDS.iter().any(|kind| end.eq_ignore_ascii_case(kind))
}

#[derive(Default)]
struct Queue {
    files: VecDeque<i64>,
    refill: Option<Instant>,
}

pub struct Thumbnails {
    engine: Arc<Engine>,
    fetcher: Arc<Fetcher>,
    letter: char,
    program: PathBuf,
    queue: Mutex<Queue>,
    left: AtomicU64,
    stop: AtomicBool,
}

impl Thumbnails {
    pub fn start(
        engine: Arc<Engine>,
        fetcher: Arc<Fetcher>,
        letter: char,
    ) -> io::Result<(Arc<Self>, Vec<thread::JoinHandle<()>>)> {
        let program = std::env::current_exe()?;
        // Find out now if this can't work here.
        drop(Helper::start(&program)?);
        let this = Arc::new(Self {
            engine,
            fetcher,
            letter,
            program,
            queue: Mutex::default(),
            left: AtomicU64::new(0),
            stop: AtomicBool::new(false),
        });
        let threads = (0..HELPERS).map(|number| {
            let this = this.clone();
            thread::spawn(move || this.work(number))
        });
        let threads = threads.collect();
        Ok((this, threads))
    }

    pub fn stop(&self) {
        self.stop.store(true, Relaxed);
    }

    /// How many files still have to be done.
    pub fn left(&self) -> u64 {
        self.left.load(Relaxed)
    }

    fn work(&self, number: usize) {
        let mut helper = None;
        while !self.stop.load(Relaxed) {
            let may_work = self.engine.online() && self.fetcher.unused_for() >= UNUSED;
            let Some(entry) = may_work.then(|| self.next()).flatten() else {
                helper = None;
                thread::sleep(Duration::from_millis(500));
                continue;
            };
            let Ok(Some(path)) = self.engine.index.path_of(entry.id) else {
                continue;
            };
            if helper.is_none() {
                helper = Helper::start(&self.program).ok();
            }
            let Some(running) = &mut helper else {
                thread::sleep(Duration::from_secs(5));
                continue;
            };
            self.fetcher.set_quiet(number, Some(entry.id));
            let path = format!("{}:\\{path}", self.letter);
            let answer = running.ask(&path, PATIENCE, &self.stop);
            self.fetcher.set_quiet(number, None);
            match answer {
                Answer::Stopped => break,
                Answer::Lost => helper = None,
                Answer::Made | Answer::Impossible => {}
            }
            // Something that Windows can't show or that breaks the helper is not tried again
            // until the file changes. A connection that was lost says nothing about the file.
            if self.engine.online() {
                let _ = self.engine.index.set_thumbnail(entry.id, tag(&entry));
                let _ = self
                    .left
                    .fetch_update(Relaxed, Relaxed, |left| left.checked_sub(1));
            }
        }
    }

    /// The next file without a thumbnail. The newest ones come first.
    fn next(&self) -> Option<Entry> {
        let mut queue = self.queue.lock().unwrap();
        if queue.files.is_empty() && queue.refill.is_none_or(|at| at <= Instant::now()) {
            let found = self.engine.index.without_thumbnail(has_thumbnail, tag);
            let mut found = found.unwrap_or_default();
            found.sort_unstable_by(|a, b| b.cmp(a));
            self.left.store(found.len() as u64, Relaxed);
            queue.refill = found.is_empty().then(|| Instant::now() + AGAIN);
            queue.files = found.iter().take(BATCH).map(|(_, id)| *id).collect();
        }
        while let Some(id) = queue.files.pop_front() {
            if let Ok(Some(entry)) = self.engine.index.by_id(id) {
                return Some(entry);
            }
        }
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Answer {
    /// Windows has it now.
    Made,
    /// There is no thumbnail for this file.
    Impossible,
    /// The helper crashed or hung.
    Lost,
    Stopped,
}

/// A process that asks Windows for one thumbnail at a time.
pub struct Helper {
    process: Handle,
    input: File,
    answers: Receiver<bool>,
}

impl Helper {
    pub fn start(program: &Path) -> io::Result<Self> {
        let (process, input, output) = win::start_limited(program, HELPER)?;
        let (send, answers) = channel();
        thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                if send.send(line == "made").is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            process,
            input,
            answers,
        })
    }

    pub fn ask(&mut self, path: &str, patience: Duration, stop: &AtomicBool) -> Answer {
        if writeln!(self.input, "{path}").is_err() {
            return Answer::Lost;
        }
        let end = Instant::now() + patience;
        loop {
            match self.answers.recv_timeout(Duration::from_millis(200)) {
                Ok(true) => return Answer::Made,
                Ok(false) => return Answer::Impossible,
                Err(RecvTimeoutError::Disconnected) => return Answer::Lost,
                Err(RecvTimeoutError::Timeout) if stop.load(Relaxed) => return Answer::Stopped,
                Err(RecvTimeoutError::Timeout) if Instant::now() >= end => return Answer::Lost,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        // It may be stuck in a codec, so asking nicely is not enough.
        unsafe { TerminateProcess(self.process.0, 0) };
    }
}

/// What a helper process does: reads paths, and answers each one. Ends when nobody asks anymore.
pub fn help() {
    unsafe {
        // No windows when a codec crashes.
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
        CoInitializeEx(ptr::null(), COINIT_MULTITHREADED as u32);
    }
    let Some(maker) = Maker::new() else { return };
    let mut output = io::stdout();
    for path in io::stdin().lines().map_while(Result::ok) {
        let answer = if maker.make(&path) { "made" } else { "none" };
        if writeln!(output, "{answer}")
            .and_then(|()| output.flush())
            .is_err()
        {
            break;
        }
    }
}

const LOCAL_THUMBNAIL_CACHE: GUID = GUID::from_u128(0x50EF4544_AC9F_4A8E_B21B_8A26180DB13F);
const THUMBNAIL_CACHE: GUID = GUID::from_u128(0xF676C15D_596A_4CE2_8234_33996F445DB1);
const SHELL_ITEM: GUID = GUID::from_u128(0x43826D1E_E718_42EE_BC55_A1E261C37BFE);

/// The start of every COM interface.
#[repr(C)]
struct Unknown {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
}

/// `IThumbnailCache`.
#[repr(C)]
struct ThumbnailCache {
    unknown: Unknown,
    get_thumbnail: unsafe extern "system" fn(
        this: *mut c_void,
        item: *mut c_void,
        size: u32,
        flags: u32,
        bitmap: *mut *mut c_void,
        out_flags: *mut u32,
        id: *mut c_void,
    ) -> HRESULT,
}

/// An owned COM object.
struct Object(*mut c_void);

impl Object {
    /// # Safety
    /// `T` has to be the interface that this object was made with.
    unsafe fn table<T>(&self) -> &T {
        unsafe { &**self.0.cast::<*const T>() }
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { (self.table::<Unknown>().release)(self.0) };
        }
    }
}

struct Maker(Object);

impl Maker {
    fn new() -> Option<Self> {
        let mut cache = ptr::null_mut();
        let result = unsafe {
            CoCreateInstance(
                &LOCAL_THUMBNAIL_CACHE,
                ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &THUMBNAIL_CACHE,
                &mut cache,
            )
        };
        (result >= 0 && !cache.is_null()).then(|| Self(Object(cache)))
    }

    /// Has Windows make and keep a thumbnail, unless it already has it.
    fn make(&self, path: &str) -> bool {
        let mut item = Object(ptr::null_mut());
        let mut bitmap = Object(ptr::null_mut());
        unsafe {
            let name = win::wide(path);
            let found = SHCreateItemFromParsingName(
                name.as_ptr(),
                ptr::null_mut(),
                &SHELL_ITEM,
                &mut item.0,
            );
            found >= 0
                && (self.0.table::<ThumbnailCache>().get_thumbnail)(
                    self.0.0,
                    item.0,
                    SIZE,
                    0,
                    &mut bitmap.0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ) >= 0
        }
    }
}
