//! The drive Windows sees. Names, sizes and dates come from the index; contents from the NAS.

use crate::{
    config::Config,
    engine::Engine,
    index::{Action, DIRECTORY, Entry, REPARSE},
    nas::{NasFile, is_offline},
    win,
};
use anyhow::{Context, Result, anyhow};
use std::{
    ffi::c_void,
    io,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{
        STATUS_BUFFER_TOO_SMALL, STATUS_END_OF_FILE, STATUS_FILE_IS_A_DIRECTORY,
        STATUS_MEDIA_WRITE_PROTECTED,
    },
    Storage::FileSystem::{
        FILE_ATTRIBUTE_NORMAL, FILE_NOTIFY_CHANGE_ATTRIBUTES, FILE_NOTIFY_CHANGE_DIR_NAME,
        FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
    },
    System::{
        LibraryLoader::LoadLibraryW,
        Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6432KEY, RegGetValueW},
    },
};
use winfsp::{
    FspError, U16CStr,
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
const THREADS: u32 = 16;
const NOTIFY_EVERY: u32 = 250;

type FspResult<T> = winfsp::Result<T>;

pub struct Drive {
    engine: Arc<Engine>,
    security: Vec<u8>,
    label: String,
}

/// An open file or folder.
pub struct Open {
    entry: Entry,
    path: String,
    /// Opened on the NAS when something is first read, not before: Windows opens many files
    /// only to look at them.
    file: Mutex<Option<Arc<NasFile>>>,
}

/// The answer to every kind of write.
const READ_ONLY: FspError = FspError::NTSTATUS(STATUS_MEDIA_WRITE_PROTECTED);

fn fail(error: io::Error) -> FspError {
    error.raw_os_error().map_or(
        // STATUS_UNEXPECTED_IO_ERROR
        FspError::NTSTATUS(0xC000_00E9_u32 as i32),
        |code| FspError::WIN32(code as u32),
    )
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
    info.change_time = item.written;
    info.index_number = entry.id as u64;
    info.hard_links = 0;
    info.ea_size = 0;
}

impl Drive {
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

    fn contents(&self, open: &Open) -> io::Result<Arc<NasFile>> {
        let mut slot = open.file.lock().unwrap();
        if let Some(file) = &*slot {
            return Ok(file.clone());
        }
        if !self.engine.online() {
            return Err(io::Error::from_raw_os_error(1232)); // host unreachable
        }
        let relative = open.path.trim_start_matches('\\');
        let file = Arc::new(self.engine.nas.open(relative).inspect_err(|_| {
            self.engine.read_soon(open.entry.parent, Duration::ZERO);
        })?);
        if file.version()? != (open.entry.item.size, open.entry.item.written) {
            // The file changed since it was indexed. Correct what Windows shows.
            self.engine.read_soon(open.entry.parent, Duration::ZERO);
        }
        *slot = Some(file.clone());
        Ok(file)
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
        _create_options: u32,
        _granted_access: u32,
        info: &mut OpenFileInfo,
    ) -> FspResult<Open> {
        let (entry, _) = self.find(name)?;
        let path = self
            .engine
            .index
            .path_of(entry.id)
            .ok()
            .flatten()
            .ok_or(FspError::WIN32(2))?;
        let path = format!("\\{path}");
        describe(&entry, info.as_mut());
        // The name as stored on the NAS, whatever case the program used.
        info.set_normalized_name(&path.encode_utf16().collect::<Vec<_>>(), None);
        Ok(Open {
            entry,
            path,
            file: Mutex::default(),
        })
    }

    fn close(&self, _open: Open) {}

    fn get_file_info(&self, open: &Open, info: &mut FileInfo) -> FspResult<()> {
        let current = self.engine.index.by_id(open.entry.id).ok().flatten();
        describe(current.as_ref().unwrap_or(&open.entry), info);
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
        let read = self
            .contents(open)
            .and_then(|file| file.read_at(buffer, offset))
            .inspect_err(|error| {
                self.engine.report(error);
                if is_offline(error) {
                    // Try a fresh connection next time.
                    *open.file.lock().unwrap() = None;
                }
            })
            .map_err(fail)?;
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
            describe(entry, info.file_info_mut());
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
        let path = format!(
            "{}\\{}",
            open.path.trim_end_matches('\\'),
            name.to_string_lossy()
        );
        let entry = self.engine.find(&path).map_err(fail)?;
        describe(&entry, info.file_info_mut());
        info.set_name(&entry.item.name)
    }

    fn create(
        &self,
        _name: &U16CStr,
        _create_options: u32,
        _granted_access: u32,
        _attributes: u32,
        _security: Option<&[c_void]>,
        _allocation_size: u64,
        _extra: Option<&[u8]>,
        _extra_is_reparse_point: bool,
        _info: &mut OpenFileInfo,
    ) -> FspResult<Open> {
        Err(READ_ONLY)
    }

    fn overwrite(
        &self,
        _open: &Open,
        _attributes: u32,
        _replace_attributes: bool,
        _allocation_size: u64,
        _extra: Option<&[u8]>,
        _info: &mut FileInfo,
    ) -> FspResult<()> {
        Err(READ_ONLY)
    }

    fn write(
        &self,
        _open: &Open,
        _buffer: &[u8],
        _offset: u64,
        _to_end: bool,
        _constrained: bool,
        _info: &mut FileInfo,
    ) -> FspResult<u32> {
        Err(READ_ONLY)
    }

    fn rename(&self, _: &Open, _from: &U16CStr, _to: &U16CStr, _replace: bool) -> FspResult<()> {
        Err(READ_ONLY)
    }

    fn set_basic_info(
        &self,
        _open: &Open,
        _attributes: u32,
        _created: u64,
        _accessed: u64,
        _written: u64,
        _changed: u64,
        _info: &mut FileInfo,
    ) -> FspResult<()> {
        Err(READ_ONLY)
    }

    fn set_delete(&self, _: &Open, _name: &U16CStr, _delete: bool) -> FspResult<()> {
        Err(READ_ONLY)
    }

    fn set_file_size(
        &self,
        _open: &Open,
        _size: u64,
        _allocation: bool,
        _info: &mut FileInfo,
    ) -> FspResult<()> {
        Err(READ_ONLY)
    }

    fn set_security(&self, _: &Open, _: u32, _: ModificationDescriptor) -> FspResult<()> {
        Err(READ_ONLY)
    }

    fn flush(&self, _open: Option<&Open>, _info: &mut FileInfo) -> FspResult<()> {
        Ok(())
    }
}

impl NotifyingFileSystemContext<()> for Drive {
    fn should_notify(&self) -> Option<()> {
        self.engine.has_notes().then_some(())
    }

    fn notify(&self, _: (), notifier: &Notifier) {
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
                Action::Added => (1, name),
                Action::Removed => (2, name),
                Action::Modified => (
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
    pub fn new(config: &Config, engine: Arc<Engine>) -> Result<Self> {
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
            .read_only_volume(true)
            .post_cleanup_when_modified_only(true)
            .pass_query_directory_filename(true);
        let options = FileSystemParams {
            use_dir_info_by_name: true,
            ..FileSystemParams::default_params(volume)
        };
        let drive = Drive {
            engine,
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
