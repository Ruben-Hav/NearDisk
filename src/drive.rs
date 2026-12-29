//! The drive Windows sees. Names, sizes and dates come from the index, contents from [`Fetcher`],
//! and changes go through [`Writer`].

use crate::{
    config::Config,
    engine::{Engine, Following},
    fetch::{Fetcher, Reader},
    index::{Action, DIRECTORY, Entry, REPARSE},
    nas::{Access, SHARE_ALL},
    win,
    write::{Held, Writer},
};
use anyhow::{Context, Result, anyhow};
use std::{
    ffi::c_void,
    io,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{
        STATUS_ACCESS_DENIED, STATUS_BUFFER_TOO_SMALL, STATUS_END_OF_FILE,
        STATUS_FILE_IS_A_DIRECTORY, STATUS_NOT_SUPPORTED, STATUS_OBJECT_NAME_COLLISION,
    },
    Storage::FileSystem::{
        DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_ARCHIVE, FILE_ATTRIBUTE_NORMAL, FILE_EXECUTE,
        FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME,
        FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA,
        INVALID_FILE_ATTRIBUTES, SYNCHRONIZE,
    },
    System::{
        LibraryLoader::LoadLibraryW,
        Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY, RegGetValueW},
    },
};
use winfsp::{
    FspError, U16CStr,
    constants::FspCleanupFlags,
    filesystem::{
        DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, ModificationDescriptor,
        OpenFileInfo, VolumeInfo, WideNameInfo,
    },
    host::{FileSystemHost, FileSystemParams, VolumeParams},
    notify::{Notifier, NotifyInfo, NotifyingFileSystemContext},
};

const CLUSTER: u64 = 4096;
/// Attributes passed through as the NAS reports them.
const ATTRIBUTES: u32 = 0x1 | 0x2 | 0x4 | DIRECTORY | 0x20 | 0x100 | 0x2000;
/// Enough that programs waiting for the NAS don't hold up those that are not.
const THREADS: u32 = 32;
const NOTIFY_EVERY: u32 = 100;
/// What a program can ask for when it opens something.
const DIRECTORY_FILE: u32 = 0x1;
const WRITE_THROUGH: u32 = 0x2;
/// What to do if it already exists. This is in the highest byte of the options.
const FAIL: u32 = 2;
const OPEN: u32 = 3;
/// Whatever it is allowed to do, without knowing if it will.
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;
const WRITE: u32 = FILE_WRITE_DATA | FILE_APPEND_DATA;
/// Windows makes this folder on every local drive for its own bookkeeping, which has no use on a
/// NAS.
const BOOKKEEPING: &str = "system volume information";

type FspResult<T> = winfsp::Result<T>;

pub struct Drive {
    engine: Arc<Engine>,
    fetcher: Arc<Fetcher>,
    writer: Arc<Writer>,
    security: Vec<u8>,
    label: String,
    guard: Arc<Guard>,
}

/// WinFsp has everything on the drive wait while one file is being created, moved or deleted. On
/// a network, that takes a while, and copying many files at once would be one by one. All parts of
/// the drive can handle several things at once, so this turns that off before the drive starts.
#[derive(Default)]
struct Guard {
    /// Whether it is off. Unknown until WinFsp calls for the first time.
    off: Mutex<Option<bool>>,
    changed: Condvar,
}

impl Guard {
    fn turn_off(&self, notifier: &Notifier) {
        let mut off = self.off.lock().unwrap();
        // Changing it while the drive is in use could make something wait forever.
        if off.is_some() {
            return;
        }
        // The library has no way to do this, but its notifier is nothing but a pointer to what
        // WinFsp calls the file system.
        const { assert!(size_of::<Notifier>() == size_of::<*mut winfsp_sys::FSP_FILE_SYSTEM>()) };
        // SAFETY: the sizes are the same, so the pointer is all there is. WinFsp checks for a
        // missing guard, and the drive has not started yet.
        unsafe {
            let system = std::ptr::from_ref(notifier).cast::<*mut winfsp_sys::FSP_FILE_SYSTEM>();
            winfsp_sys::FspFileSystemSetOperationGuardF(*system, None, None);
        }
        *off = Some(true);
        self.changed.notify_all();
    }

    fn wait(&self) {
        let off = self.off.lock().unwrap();
        let limit = Duration::from_secs(3);
        let wait = self
            .changed
            .wait_timeout_while(off, limit, |off| off.is_none());
        // Without it, the drive works too.
        wait.unwrap().0.get_or_insert(false);
    }
}

/// An open file or folder.
pub struct Open {
    entry: Entry,
    /// Nothing is opened on the NAS until something is read: Windows opens many files only to
    /// look at them.
    reader: Reader,
    /// Whether every write has to be on the NAS before the program goes on.
    through: bool,
    /// Whether the program may write to it.
    writes: bool,
    /// Its own opening on the NAS. A program that asked to write has it from the start, so that
    /// the file is locked there as well.
    held: Mutex<Option<Held>>,
    /// For a folder, as long as it is open.
    following: Mutex<Option<Following>>,
}

fn fail(error: io::Error) -> FspError {
    error.raw_os_error().map_or(
        // STATUS_UNEXPECTED_IO_ERROR
        FspError::NTSTATUS(0xC000_00E9_u32 as i32),
        |code| FspError::WIN32(code as u32),
    )
}

/// What the program that is opening something allows others to do with it, and whether it asked
/// for as much access as it can get.
fn request() -> (u32, bool) {
    // SAFETY: WinFsp keeps the request of this thread alive while it is being answered. That is
    // always one to open or create something here.
    unsafe {
        let context = winfsp_sys::FspFileSystemGetOperationContext();
        let request = context
            .as_ref()
            .and_then(|context| context.Request.as_ref());
        request.map_or((SHARE_ALL, false), |request| {
            let create = request.Req.Create;
            (
                create.ShareAccess & SHARE_ALL,
                create.DesiredAccess & MAXIMUM_ALLOWED != 0,
            )
        })
    }
}

/// The access to ask the NAS for. Permissions are left out, because the drive has its own.
fn rights(granted: u32) -> u32 {
    let mut rights = granted & (DELETE | FILE_READ_DATA | FILE_WRITE_ATTRIBUTES)
        | FILE_READ_ATTRIBUTES
        | SYNCHRONIZE;
    if granted & WRITE != 0 {
        // Being allowed to only add something at the end doesn't combine with going past
        // Windows' cache.
        rights |= FILE_WRITE_DATA | FILE_WRITE_ATTRIBUTES;
    }
    if granted & FILE_EXECUTE != 0 {
        rights |= FILE_READ_DATA;
    }
    rights
}

fn attributes(entry: &Entry) -> u32 {
    match entry.item.attrs & ATTRIBUTES {
        0 => FILE_ATTRIBUTE_NORMAL,
        attributes => attributes,
    }
}

fn describe(entry: &Entry, info: &mut FileInfo) {
    let item = &entry.item;
    let size = if entry.is_dir() { 0 } else { item.size };
    info.file_attributes = attributes(entry);
    info.reparse_tag = 0;
    info.file_size = size;
    info.allocation_size = size.div_ceil(CLUSTER) * CLUSTER;
    info.creation_time = item.created;
    info.last_access_time = item.accessed;
    info.last_write_time = item.written;
    info.change_time = item.changed;
    info.index_number = entry.id as u64;
    info.hard_links = 0;
    info.ea_size = 0;
}

impl Drive {
    /// The current state of something, including what programs are changing about it right now.
    /// `None` if it was deleted.
    fn current(&self, entry: &Entry) -> Option<Entry> {
        // In this order, because the index knows more after a file was closed.
        let view = self.writer.view(entry.id);
        let mut current = self.engine.index.by_id(entry.id).ok().flatten()?;
        if let Some(item) = view {
            current.item = item;
        }
        Some(current)
    }

    /// The same for something that a program has open. It can still be changed after it was
    /// deleted.
    fn latest(&self, entry: &Entry) -> Entry {
        self.current(entry).unwrap_or_else(|| Entry {
            item: (self.writer.last(entry.id)).unwrap_or_else(|| entry.item.clone()),
            ..entry.clone()
        })
    }

    fn describe(&self, entry: &Entry, info: &mut FileInfo) {
        describe(entry, info);
        if let Some(item) = self.writer.view(entry.id) {
            let item = Entry {
                item,
                ..entry.clone()
            };
            describe(&item, info);
        }
    }

    /// Does something with the program's own opening on the NAS, after opening it if needed.
    fn with_held<T>(
        &self,
        open: &Open,
        rights: u32,
        action: impl FnOnce(&Held) -> io::Result<T>,
    ) -> FspResult<T> {
        let mut held = open.held.lock().unwrap();
        if let Some(held) = held.as_ref().filter(|held| held.allows(rights)) {
            return action(held).map_err(fail);
        }
        let old = held.as_ref().map_or(0, |held| held.access.rights);
        let access = Access {
            rights: old | rights | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            share: SHARE_ALL,
        };
        let new = self.writer.hold(&open.entry, access).map_err(fail)?;
        let result = action(&new).map_err(fail);
        if rights & FILE_WRITE_DATA != 0 && !open.writes {
            // A program can empty a file by opening it without the right to write. After that, it
            // doesn't keep others from using the file.
            self.writer.release(new);
        } else if let Some(old) = held.replace(new) {
            self.writer.release(old);
        }
        result
    }

    /// Prepares everything for a program that opened or created something.
    fn opened(&self, entry: Entry, held: Option<Held>, options: u32, granted: u32) -> Open {
        let reader = Reader::new(entry.clone(), granted & FILE_EXECUTE != 0);
        if let Some(held) = held.as_ref().filter(|held| held.allows(FILE_READ_DATA)) {
            reader.lend(held.file.clone());
        }
        let follow = entry.is_dir() && granted & FILE_LIST_DIRECTORY != 0;
        let following = follow.then(|| self.engine.follow(entry.id));
        Open {
            entry,
            reader,
            through: options & WRITE_THROUGH != 0,
            writes: granted & WRITE != 0,
            held: Mutex::new(held),
            following: Mutex::new(following),
        }
    }

    /// Tells Windows the name as stored on the NAS, whatever case the program used.
    fn name(&self, entry: &Entry, info: &mut OpenFileInfo) -> FspResult<()> {
        let path = self.engine.index.path_of(entry.id).ok().flatten();
        let path = format!("\\{}", path.ok_or(FspError::WIN32(2))?);
        info.set_normalized_name(&path.encode_utf16().collect::<Vec<_>>(), None);
        Ok(())
    }

    /// Waits until the index knows something that did not exist a moment ago. Another program or
    /// device was first in creating it.
    fn wait_for(&self, name: &U16CStr) -> FspResult<()> {
        let end = Instant::now() + Duration::from_secs(5);
        while let Err(error) = self.find(name) {
            if Instant::now() >= end {
                return Err(error);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// Opens what another program or device just created.
    fn open_after_all(
        &self,
        name: &U16CStr,
        options: u32,
        granted: u32,
        info: &mut OpenFileInfo,
    ) -> FspResult<Open> {
        self.wait_for(name)?;
        let open = self.open(name, options, granted, info)?;
        if options >> 24 != OPEN && !open.entry.is_dir() {
            let emptied = self.overwrite(&open, 0, false, 0, None, info.as_mut());
            if emptied.is_err() {
                self.close_all(&open);
            }
            emptied?;
        }
        Ok(open)
    }

    fn close_all(&self, open: &Open) {
        open.reader.close();
        drop(open.following.lock().unwrap().take());
        let held = open.held.lock().unwrap().take();
        if let Some(held) = held {
            self.writer.release_soon(held);
        }
    }

    fn let_go(&self, entry: &Entry) {
        if let Ok(Some(path)) = self.engine.index.path_of(entry.id) {
            self.fetcher.let_go(&path);
        }
    }

    fn find(&self, name: &U16CStr) -> FspResult<(Entry, String)> {
        let path = name.to_string_lossy();
        let entry = self.engine.find(&path).map_err(fail)?;
        Ok((entry, path))
    }

    fn copy_security(&self, target: Option<&mut [c_void]>) -> FspResult<u64> {
        if let Some(target) = target {
            if target.len() < self.security.len() {
                // WinFsp asks again with more room when it is told the size.
                return Err(FspError::NTSTATUS(STATUS_BUFFER_TOO_SMALL));
            }
            // SAFETY: the target was just checked to be large enough, and cannot overlap.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.security.as_ptr(),
                    target.as_mut_ptr().cast(),
                    self.security.len(),
                );
            }
        }
        Ok(self.security.len() as u64)
    }
}

impl FileSystemContext for Drive {
    type FileContext = Open;

    fn get_security_by_name(
        &self,
        name: &U16CStr,
        security: Option<&mut [c_void]>,
        _reparse: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> FspResult<FileSecurity> {
        let (entry, _) = self.find(name)?;
        // Always report the size, so WinFsp can retry with a larger buffer.
        if let Some(target) = security
            && target.len() >= self.security.len()
        {
            self.copy_security(Some(target))?;
        }
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: self.security.len() as u64,
            attributes: attributes(&entry),
        })
    }

    fn open(
        &self,
        name: &U16CStr,
        create_options: u32,
        granted_access: u32,
        info: &mut OpenFileInfo,
    ) -> FspResult<Open> {
        let (entry, _) = self.find(name)?;
        let (share, maximum) = request();
        let access = Access {
            rights: rights(granted_access),
            share,
        };
        if granted_access & (FILE_READ_DATA | FILE_EXECUTE) != 0 && !entry.is_dir() && !maximum {
            // Reading it would fail as well, but many programs explain this better.
            self.engine.reachable().map_err(fail)?;
        }
        let writes = granted_access & WRITE != 0 && !entry.is_dir() && !maximum;
        let held = if writes {
            Some(self.writer.hold(&entry, access).map_err(fail)?)
        } else {
            None
        };
        let entry = self.current(&entry).ok_or(FspError::WIN32(2))?;
        let open = self.opened(entry, held, create_options, granted_access);
        describe(&open.entry, info.as_mut());
        let named = self.name(&open.entry, info);
        if named.is_err() {
            self.close_all(&open);
        }
        named.map(|()| open)
    }

    fn cleanup(&self, open: &Open, _name: Option<&U16CStr>, flags: u32) {
        if flags & FspCleanupFlags::FspCleanupDelete as u32 == 0 {
            self.close_all(open);
            return;
        }
        open.reader.close();
        self.let_go(&open.entry);
        let held = open.held.lock().unwrap().take();
        // There is no way to tell the program if this fails. If it can be known in advance,
        // `set_delete` already did.
        let _ = self.writer.delete(&open.entry, held);
    }

    fn close(&self, open: Open) {
        // Windows can write what a program changed in memory after the program closed the file.
        self.close_all(&open);
    }

    fn get_file_info(&self, open: &Open, info: &mut FileInfo) -> FspResult<()> {
        describe(&self.latest(&open.entry), info);
        Ok(())
    }

    fn get_security(&self, _open: &Open, security: Option<&mut [c_void]>) -> FspResult<u64> {
        self.copy_security(security)
    }

    fn get_volume_info(&self, info: &mut VolumeInfo) -> FspResult<()> {
        (info.total_size, info.free_size) = self.engine.space();
        info.set_volume_label(&self.label);
        Ok(())
    }

    fn read(&self, open: &Open, buffer: &mut [u8], offset: u64) -> FspResult<u32> {
        if open.entry.is_dir() {
            return Err(FspError::NTSTATUS(STATUS_FILE_IS_A_DIRECTORY));
        }
        let read = if self.writer.is_changed(open.entry.id) {
            let held = open.held.lock().unwrap();
            self.writer
                .read(held.as_ref(), open.entry.id, buffer, offset)
        } else {
            self.fetcher.read(&open.reader, buffer, offset)
        };
        let read = read.map_err(fail)?;
        if read == 0 && !buffer.is_empty() {
            return Err(FspError::NTSTATUS(STATUS_END_OF_FILE));
        }
        Ok(read as u32)
    }

    fn read_directory(
        &self,
        open: &Open,
        _pattern: Option<&U16CStr>,
        marker: DirMarker,
        buffer: &mut [u8],
    ) -> FspResult<u32> {
        let mut cursor = 0;
        let mut add = |name: &str, entry: &Entry| {
            let mut info: DirInfo = DirInfo::new();
            self.describe(entry, info.file_info_mut());
            // A name too long for Windows is skipped, not treated as a full buffer.
            info.set_name(name).is_err() || info.append_to_buffer(buffer, &mut cursor)
        };
        let marker = marker.inner().map(String::from_utf16_lossy);
        let folder = &open.entry;
        let mut room = true;
        if marker.is_none() {
            self.engine.visit(folder).map_err(fail)?;
        }
        if folder.parent != 0 {
            if marker.is_none() {
                room = add(".", folder);
            }
            if room && matches!(marker.as_deref(), None | Some(".")) {
                let parent = self.engine.index.by_id(folder.parent).ok().flatten();
                room = add("..", parent.as_ref().unwrap_or(folder));
            }
        }
        let after = marker.as_deref().filter(|m| !matches!(*m, "." | ".."));
        let complete = room
            && self
                .engine
                .index
                .children(folder.id, after, |entry| add(&entry.item.name, &entry))
                .map_err(|error| fail(io::Error::other(error)))?;
        if complete {
            DirInfo::<255>::finalize_buffer(buffer, &mut cursor);
        }
        Ok(cursor)
    }

    fn get_dir_info_by_name(
        &self,
        open: &Open,
        name: &U16CStr,
        info: &mut DirInfo,
    ) -> FspResult<()> {
        let folder = self.engine.index.path_of(open.entry.id).ok().flatten();
        let folder = folder.ok_or(FspError::WIN32(2))?;
        let path = format!("{folder}\\{}", name.to_string_lossy());
        let entry = self.engine.find(&path).map_err(fail)?;
        self.describe(&entry, info.file_info_mut());
        info.set_name(&entry.item.name)
    }

    fn create(
        &self,
        name: &U16CStr,
        create_options: u32,
        granted_access: u32,
        attributes: u32,
        // Everything on the drive has the same permissions.
        _security: Option<&[c_void]>,
        _allocation_size: u64,
        _extra: Option<&[u8]>,
        _extra_is_reparse_point: bool,
        info: &mut OpenFileInfo,
    ) -> FspResult<Open> {
        let path = name.to_string_lossy();
        if path.trim_matches('\\').eq_ignore_ascii_case(BOOKKEEPING) {
            return Err(FspError::NTSTATUS(STATUS_ACCESS_DENIED));
        }
        let (share, _) = request();
        let access = Access {
            rights: rights(granted_access),
            share,
        };
        let directory = create_options & DIRECTORY_FILE != 0;
        self.fetcher.used();
        let created = self.writer.create(&path, access, attributes, directory);
        let (entry, held) = match created {
            Ok(created) => created,
            Err(error) if !matches!(error.raw_os_error(), Some(80 | 183)) => {
                return Err(fail(error));
            }
            Err(_) if create_options >> 24 == FAIL => {
                // Whoever is told that it exists also has to be able to see it.
                let _ = self.wait_for(name);
                return Err(FspError::NTSTATUS(STATUS_OBJECT_NAME_COLLISION));
            }
            Err(_) => return self.open_after_all(name, create_options, granted_access, info),
        };
        let open = self.opened(entry, held, create_options, granted_access);
        describe(&open.entry, info.as_mut());
        let _ = self.name(&open.entry, info);
        Ok(open)
    }

    fn overwrite(
        &self,
        open: &Open,
        attributes: u32,
        replace_attributes: bool,
        _allocation_size: u64,
        _extra: Option<&[u8]>,
        info: &mut FileInfo,
    ) -> FspResult<()> {
        self.with_held(open, FILE_WRITE_DATA, |held| self.writer.resize(held, 0))?;
        let old = self.current(&open.entry).ok_or(FspError::WIN32(2))?;
        let old = old.item.attrs;
        let new = if replace_attributes {
            attributes
        } else {
            attributes | old
        };
        // The NAS marks a changed file as such by itself.
        if (new ^ old) & (ATTRIBUTES & !DIRECTORY & !FILE_ATTRIBUTE_ARCHIVE) != 0 {
            self.with_held(open, FILE_WRITE_ATTRIBUTES, |held| {
                self.writer
                    .set_basic(held, Some(new | FILE_ATTRIBUTE_ARCHIVE), [0; 3])
            })?;
        }
        self.get_file_info(open, info)
    }

    fn write(
        &self,
        open: &Open,
        buffer: &[u8],
        offset: u64,
        to_end: bool,
        constrained: bool,
        info: &mut FileInfo,
    ) -> FspResult<u32> {
        self.fetcher.used();
        let offset = (!to_end).then_some(offset);
        let written = self.with_held(open, FILE_WRITE_DATA, |held| {
            self.writer
                .write(held, buffer, offset, constrained, open.through)
        })?;
        self.get_file_info(open, info)?;
        Ok(written as u32)
    }

    fn rename(&self, open: &Open, _from: &U16CStr, to: &U16CStr, replace: bool) -> FspResult<()> {
        self.let_go(&open.entry);
        let to = to.to_string_lossy();
        self.fetcher.let_go(to.trim_start_matches('\\'));
        let held = open.held.lock().unwrap();
        self.writer
            .rename(&open.entry, held.as_ref(), &to, replace)
            .map_err(|error| match error.raw_os_error() {
                Some(80 | 183) => FspError::NTSTATUS(STATUS_OBJECT_NAME_COLLISION),
                _ => fail(error),
            })
    }

    fn set_basic_info(
        &self,
        open: &Open,
        attributes: u32,
        created: u64,
        accessed: u64,
        written: u64,
        _changed: u64,
        info: &mut FileInfo,
    ) -> FspResult<()> {
        let attributes = (attributes != INVALID_FILE_ATTRIBUTES).then_some(attributes);
        // Programs use this to say that a date should not change by itself.
        let dates =
            [created, accessed, written].map(|date| if (date as i64) < 0 { 0 } else { date });
        if attributes.is_some() || dates != [0; 3] {
            self.with_held(open, FILE_WRITE_ATTRIBUTES, |held| {
                self.writer.set_basic(held, attributes, dates)
            })?;
        }
        self.get_file_info(open, info)
    }

    fn set_delete(&self, open: &Open, _name: &U16CStr, delete: bool) -> FspResult<()> {
        self.let_go(&open.entry);
        let held = open.held.lock().unwrap();
        self.writer
            .set_delete(&open.entry, held.as_ref(), delete)
            .map_err(fail)
    }

    fn set_file_size(
        &self,
        open: &Open,
        size: u64,
        allocation: bool,
        info: &mut FileInfo,
    ) -> FspResult<()> {
        // Reserving room for later is up to the NAS.
        if !allocation || size < self.latest(&open.entry).item.size {
            self.with_held(open, FILE_WRITE_DATA, |held| self.writer.resize(held, size))?;
        }
        self.get_file_info(open, info)
    }

    fn set_security(&self, _: &Open, _: u32, new: ModificationDescriptor) -> FspResult<()> {
        // Some programs put back the permissions that a file already had. Anything else can't be
        // done, and saying otherwise could make someone think that a file is private.
        // SAFETY: WinFsp passes a valid descriptor.
        let same = unsafe { win::same_permissions(new.as_mut_ptr().cast(), &self.security) };
        if same {
            return Ok(());
        }
        Err(FspError::NTSTATUS(STATUS_NOT_SUPPORTED))
    }

    fn flush(&self, open: Option<&Open>, info: &mut FileInfo) -> FspResult<()> {
        let Some(open) = open else {
            return self.writer.flush_all().map_err(fail);
        };
        if let Some(held) = &*open.held.lock().unwrap() {
            self.writer.flush(held).map_err(fail)?;
        }
        self.get_file_info(open, info)
    }
}

impl NotifyingFileSystemContext<()> for Drive {
    fn should_notify(&self) -> Option<()> {
        let first = self.guard.off.lock().unwrap().is_none();
        (first || self.engine.has_notes()).then_some(())
    }

    fn notify(&self, _: (), notifier: &Notifier) {
        self.guard.turn_off(notifier);
        for note in self.engine.take_notes() {
            let mut info: NotifyInfo<4096> = NotifyInfo::new();
            if info.set_name(&note.path).is_err() {
                continue;
            }
            let name = if note.directory {
                FILE_NOTIFY_CHANGE_DIR_NAME
            } else {
                FILE_NOTIFY_CHANGE_FILE_NAME
            };
            (info.action, info.filter) = match note.action {
                None => (0, 0),
                Some(Action::Added) => (1, name),
                Some(Action::Removed) => (2, name),
                Some(Action::Modified) => (
                    3,
                    FILE_NOTIFY_CHANGE_ATTRIBUTES
                        | FILE_NOTIFY_CHANGE_SIZE
                        | FILE_NOTIFY_CHANGE_LAST_WRITE,
                ),
            };
            notifier.notify(&info);
        }
    }
}

/// Loads WinFsp from where its installer put it.
fn load_winfsp() -> Result<()> {
    let mut folder = [0u16; 260];
    let mut size = size_of_val(&folder) as u32;
    let found = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            win::wide(r"SOFTWARE\WinFsp").as_ptr(),
            win::wide("InstallDir").as_ptr(),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6432KEY,
            std::ptr::null_mut(),
            folder.as_mut_ptr().cast(),
            &mut size,
        )
    };
    let length = folder.iter().position(|&c| c == 0).unwrap_or(0);
    let missing = || anyhow!("WinFsp is not installed. Run the NearDisk installer again.");
    if found != 0 || length == 0 {
        return Err(missing());
    }
    let library = if cfg!(target_arch = "aarch64") {
        "winfsp-a64.dll"
    } else {
        "winfsp-x64.dll"
    };
    let path = PathBuf::from(String::from_utf16_lossy(&folder[..length]))
        .join("bin")
        .join(library);
    if unsafe { LoadLibraryW(win::wide(&path).as_ptr()) }.is_null() {
        return Err(missing());
    }
    winfsp::winfsp_init().map_err(|_| missing())?;
    Ok(())
}

/// The mounted drive. It disappears when this is dropped.
pub struct Mount {
    host: FileSystemHost<Drive>,
    /// Whether every program can see the drive, or only those in this session.
    pub everywhere: bool,
}

impl Mount {
    pub fn new(
        config: &Config,
        engine: Arc<Engine>,
        fetcher: Arc<Fetcher>,
        writer: Arc<Writer>,
    ) -> Result<Self> {
        load_winfsp()?;
        let user = win::current_user_sid().context("look up the current user")?;
        // Only this user, administrators and Windows itself may use the drive, because
        // everything on it is read with this user's NAS account.
        let security = win::security_descriptor(&format!(
            "O:{user}G:{user}D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{user})"
        ))
        .context("prepare permissions")?;
        let serial = config.share.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
            (hash ^ u32::from(byte.to_ascii_lowercase())).wrapping_mul(0x0100_0193)
        });

        let mut volume = VolumeParams::new();
        volume
            // Some programs, and anything run as administrator, refuse unknown types.
            .filesystem_name("NTFS")
            .sector_size(512)
            .sectors_per_allocation_unit((CLUSTER / 512) as u16)
            .max_component_length(255)
            .volume_serial_number(serial)
            .file_info_timeout(1000)
            .dir_info_timeout(1000)
            .volume_info_timeout(10_000)
            .security_timeout(60_000)
            .case_sensitive_search(false)
            .case_preserved_names(true)
            .unicode_on_disk(true)
            .persistent_acls(true)
            // Closing a file on the NAS should not have to wait until Windows is done with it.
            .post_cleanup_when_modified_only(false)
            // Windows holds on to a file after the last program closed it. Until it lets go, the
            // file stays open on the NAS, and nobody can replace or delete it there.
            .flush_and_purge_on_cleanup(true)
            .pass_query_directory_filename(true);
        let options = FileSystemParams {
            use_dir_info_by_name: true,
            ..FileSystemParams::default_params(volume)
        };
        let guard = Arc::<Guard>::default();
        let drive = Drive {
            guard: guard.clone(),
            engine,
            fetcher,
            writer,
            security,
            label: config.label.clone(),
        };
        let mut host = FileSystemHost::<Drive>::new_with_timer::<(), NOTIFY_EVERY>(options, drive)
            .map_err(|e| anyhow!("create the drive: {e:?}"))?;
        // Registering with the mount manager makes it visible to every program, but only
        // administrators may do that. Without those rights, fall back to this session only.
        let letter = format!("{}:", config.letter);
        let everywhere = host.mount(&format!(r"\\.\{letter}")).is_ok();
        if !everywhere {
            host.mount(&letter)
                .map_err(|_| anyhow!("Drive {letter} is already in use. Pick another letter."))?;
        }
        guard.wait();
        host.start_with_threads(THREADS)
            .map_err(|e| anyhow!("start the drive: {e:?}"))?;
        Ok(Self { host, everywhere })
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        self.host.stop();
        self.host.unmount();
    }
}

// Links on the NAS are followed there, so the drive never shows them as links.
const _: () = assert!(ATTRIBUTES & REPARSE == 0);
