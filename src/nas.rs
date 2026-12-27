//! Reading and writing on the share through Windows' own SMB client.

use crate::{
    index::Item,
    win::{Handle, create_event, wide},
};
use std::{
    alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error},
    ffi::OsString,
    io,
    net::{TcpStream, ToSocketAddrs},
    os::windows::ffi::OsStringExt,
    path::{Path, PathBuf},
    ptr,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::IO::{GetOverlappedResult, OVERLAPPED},
};

/// How long to wait for something else that has a file open. That can be NearDisk itself, which
/// may be reading ahead or closing it at that moment.
const PATIENCE: Duration = Duration::from_secs(1);
pub const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

/// What a program may do with a file, and what others may do with it in the meantime. The NAS
/// gets to know both, so a file that is locked here is locked for other devices as well.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    pub rights: u32,
    pub share: u32,
}

pub struct Nas {
    root: PathBuf,
    server: Option<String>,
    /// Whether the server only takes whole sectors past Windows' cache. Windows does, Samba
    /// doesn't.
    whole_sectors: Arc<AtomicBool>,
    /// Whether that was tried.
    tried: AtomicBool,
}

/// Whether an error means the NAS is unreachable, not that one file has a problem.
pub fn is_offline(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error().map(|e| e as u32),
        Some(
            ERROR_BAD_NETPATH
                | ERROR_NETWORK_BUSY
                | ERROR_DEV_NOT_EXIST
                | ERROR_UNEXP_NET_ERR
                | ERROR_NETNAME_DELETED
                | ERROR_SEM_TIMEOUT
                | ERROR_NO_NETWORK
                | ERROR_NETWORK_UNREACHABLE
                | ERROR_HOST_UNREACHABLE
                | ERROR_CONNECTION_ABORTED
                | ERROR_HOST_DOWN
                | ERROR_REM_NOT_LIST
                | ERROR_NO_NET_OR_BAD_PATH
        )
    )
}

/// Turns a connection error into something a person can act on.
pub fn explain(error: &io::Error) -> String {
    match error.raw_os_error().map(|e| e as u32) {
        Some(ERROR_LOGON_FAILURE | ERROR_ACCESS_DENIED | ERROR_INVALID_PASSWORD) => {
            "The NAS refused the sign-in. Check your user name and password.".into()
        }
        Some(ERROR_BAD_NET_NAME | ERROR_PATH_NOT_FOUND | ERROR_FILE_NOT_FOUND) => {
            "The NAS was found, but not that folder. Check the name after the server.".into()
        }
        Some(ERROR_SESSION_CREDENTIAL_CONFLICT) => {
            "Windows is already signed in to this NAS as another user. Disconnect that first."
                .into()
        }
        _ if is_offline(error) => {
            "The NAS can't be reached. Check that it's on and the name is right.".into()
        }
        _ => error.to_string(),
    }
}

/// What a file looked like at some moment. The change time gives away programs that put the old
/// date back, but not on every NAS: Samba only repeats the date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Version {
    pub size: u64,
    pub written: u64,
    pub changed: u64,
}

/// Memory for one block of a file, aligned the way unbuffered reads need it.
pub struct Buffer {
    data: *mut u8,
    layout: Layout,
    /// How much of it is filled.
    length: usize,
}
// SAFETY: it owns its memory, like a Vec.
unsafe impl Send for Buffer {}
unsafe impl Sync for Buffer {}

impl Buffer {
    const ALIGN: usize = 4096;

    pub fn new(length: usize) -> Self {
        let size = length.max(1).next_multiple_of(Self::ALIGN);
        let layout = Layout::from_size_align(size, Self::ALIGN).expect("a valid size");
        // SAFETY: the size is not zero.
        let data = unsafe { alloc_zeroed(layout) };
        if data.is_null() {
            handle_alloc_error(layout);
        }
        Self {
            data,
            layout,
            length,
        }
    }
}

impl std::ops::Deref for Buffer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: `length` never exceeds the initialized allocation.
        unsafe { std::slice::from_raw_parts(self.data, self.length) }
    }
}

impl std::ops::DerefMut for Buffer {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in `deref`.
        unsafe { std::slice::from_raw_parts_mut(self.data, self.length) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with this layout.
        unsafe { dealloc(self.data, self.layout) };
    }
}

impl Nas {
    /// `share` is `\\server\share\...`; a local folder also works, for tests.
    pub fn new(share: &str) -> Self {
        match share.strip_prefix(r"\\") {
            Some(rest) if !rest.starts_with('?') => Self {
                root: format!(r"\\?\UNC\{rest}").into(),
                server: rest.split('\\').next().map(str::to_string),
                whole_sectors: Arc::default(),
                tried: AtomicBool::default(),
            },
            _ => Self {
                root: share.into(),
                server: None,
                whole_sectors: Arc::default(),
                tried: AtomicBool::default(),
            },
        }
    }

    pub fn path(&self, relative: &str) -> PathBuf {
        if relative.is_empty() {
            self.root.clone()
        } else {
            self.root.join(relative)
        }
    }

    /// Reads a whole folder with names, sizes and dates in as few round trips as possible.
    /// Any error means the listing is incomplete and must not be used.
    pub fn list(&self, relative: &str) -> io::Result<Vec<Item>> {
        let folder = open(
            &self.path(relative),
            FILE_LIST_DIRECTORY,
            FILE_FLAG_BACKUP_SEMANTICS,
        )?;
        // u64 because the records must be aligned.
        let mut buffer = vec![0u64; 128 * 1024 / 8];
        let mut items = Vec::new();
        loop {
            // SAFETY: the buffer has the size that is passed along.
            let ok = unsafe {
                GetFileInformationByHandleEx(
                    folder.0,
                    FileFullDirectoryInfo,
                    buffer.as_mut_ptr().cast(),
                    size_of_val(&buffer[..]) as u32,
                )
            };
            if ok == 0 {
                let error = io::Error::last_os_error();
                return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    Ok(items)
                } else {
                    Err(error)
                };
            }
            let mut at = 0;
            loop {
                const HEADER: usize = std::mem::offset_of!(FILE_FULL_DIR_INFO, FileName);
                let left = size_of_val(&buffer[..]) - at;
                if left < size_of::<FILE_FULL_DIR_INFO>() {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                // SAFETY: Windows filled in a chain of aligned records, and both the header and
                // the name are checked to lie inside the buffer.
                let (info, name) = unsafe {
                    let start = buffer.as_ptr().cast::<u8>().add(at);
                    let info = start.cast::<FILE_FULL_DIR_INFO>().read_unaligned();
                    if info.FileNameLength as usize > left - HEADER {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    let name = std::slice::from_raw_parts(
                        start.add(HEADER).cast::<u16>(),
                        info.FileNameLength as usize / 2,
                    );
                    (info, String::from_utf16(name))
                };
                // Names that are not valid Unicode cannot be stored, and are left out.
                if let Ok(name) = name
                    && name != "."
                    && name != ".."
                {
                    items.push(Item {
                        name,
                        attrs: info.FileAttributes,
                        size: info.EndOfFile as u64,
                        created: info.CreationTime as u64,
                        accessed: info.LastAccessTime as u64,
                        written: info.LastWriteTime as u64,
                        changed: info.ChangeTime as u64,
                    });
                }
                if info.NextEntryOffset == 0 {
                    break;
                }
                at += info.NextEntryOffset as usize;
            }
        }
    }

    /// Total and free bytes.
    pub fn space(&self) -> io::Result<(u64, u64)> {
        space(&self.path(""))
    }

    /// A quick check that does not wait for SMB's own long timeouts.
    pub fn reachable(&self, timeout: Duration) -> bool {
        let Some(server) = &self.server else {
            return self.root.exists();
        };
        (server.as_str(), 445)
            .to_socket_addrs()
            .is_ok_and(|mut all| all.any(|a| TcpStream::connect_timeout(&a, timeout).is_ok()))
    }

    /// Opens a file for [`NasFile::read_block`], past Windows' own cache: NearDisk has one.
    pub fn open(&self, relative: &str) -> io::Result<NasFile> {
        let flags = FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING;
        let access = Access {
            rights: GENERIC_READ,
            share: SHARE_ALL,
        };
        let handle = open_with(&self.path(relative), access, OPEN_EXISTING, flags)?;
        Ok(NasFile::new(handle, Some(self.again(access))))
    }

    /// Opens a file or folder the way a program did.
    pub fn open_as(&self, relative: &str, access: Access) -> io::Result<NasFile> {
        let flags = self.direct() | FILE_FLAG_BACKUP_SEMANTICS;
        let path = self.path(relative);
        patiently(&[ERROR_SHARING_VIOLATION], || {
            self.opened(open_with(&path, access, OPEN_EXISTING, flags)?, access)
        })
    }

    /// Creates a file. Fails if there already is something with that name.
    pub fn create(&self, relative: &str, access: Access, attributes: u32) -> io::Result<NasFile> {
        let flags = self.direct() | attributes;
        let path = self.path(relative);
        // A file with this name that was just deleted can still be on its way out.
        patiently(&[ERROR_SHARING_VIOLATION, ERROR_ACCESS_DENIED], || {
            self.opened(open_with(&path, access, CREATE_NEW, flags)?, access)
        })
    }

    pub fn create_folder(&self, relative: &str) -> io::Result<()> {
        let path = wide(self.path(relative));
        patiently(&[ERROR_SHARING_VIOLATION, ERROR_ACCESS_DENIED], || {
            check(unsafe { CreateDirectoryW(path.as_ptr(), ptr::null()) })
        })
    }

    /// Past Windows' own cache. What was written is then really on the NAS, and a problem is
    /// reported right away. A local folder, for tests, would only take whole sectors like that.
    fn direct(&self) -> u32 {
        match self.server {
            Some(_) if self.whole_sectors.load(Relaxed) => ANY_SIZE,
            Some(_) => FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING,
            None => FILE_FLAG_OVERLAPPED,
        }
    }

    fn again(&self, access: Access) -> Again {
        Again {
            access,
            whole_sectors: self.whole_sectors.clone(),
        }
    }

    fn opened(&self, handle: Handle, access: Access) -> io::Result<NasFile> {
        let direct = self.direct() & FILE_FLAG_NO_BUFFERING != 0;
        let file = NasFile::new(handle, direct.then(|| self.again(access)));
        if direct && access.rights & FILE_READ_DATA != 0 && !self.tried.swap(true, Relaxed) {
            // Find out now, because opening it again later would give up its locks for a moment.
            let _ = file.read_at(&mut [0], 0);
        }
        Ok(file)
    }

    /// Asks which version of a file the NAS has. Much faster than opening it for reading,
    /// because a virus scanner then goes through the whole file first.
    pub fn version(&self, relative: &str) -> io::Result<Version> {
        Ok(self.item(relative, "")?.version())
    }

    /// Asks for everything the index keeps about a file.
    pub fn item(&self, relative: &str, name: &str) -> io::Result<Item> {
        // Without the second one, Windows gives an answer that can be 10 seconds old.
        let access = FILE_READ_ATTRIBUTES | FILE_READ_EA;
        open(&self.path(relative), access, 0)
            .map(|handle| NasFile::new(handle, None))?
            .item(name)
    }

    /// Opens a file for reading any part of it with [`NasFile::read_at`].
    pub fn open_buffered(&self, relative: &str) -> io::Result<NasFile> {
        // Without the second one, Windows reads ahead as well, and gets much more than is needed.
        let flags = FILE_FLAG_OVERLAPPED | FILE_FLAG_RANDOM_ACCESS;
        let handle = open(&self.path(relative), GENERIC_READ, flags)?;
        Ok(NasFile::new(handle, None))
    }
}

/// Tries something again for a moment if it fails with one of these errors.
fn patiently<T>(errors: &[u32], mut action: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    let end = Instant::now() + PATIENCE;
    loop {
        let result = action();
        let code = result.as_ref().err().and_then(io::Error::raw_os_error);
        if !code.is_some_and(|code| errors.contains(&(code as u32))) || Instant::now() >= end {
            return result;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn open(path: &Path, rights: u32, flags: u32) -> io::Result<Handle> {
    let share = SHARE_ALL;
    open_with(path, Access { rights, share }, OPEN_EXISTING, flags)
}

fn open_with(path: &Path, access: Access, disposition: u32, flags: u32) -> io::Result<Handle> {
    let handle = unsafe {
        CreateFileW(
            wide(path).as_ptr(),
            access.rights,
            access.share,
            ptr::null(),
            disposition,
            flags,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(Handle(handle))
}

/// Total and free bytes of the disk or share that holds a folder.
pub fn space(folder: &Path) -> io::Result<(u64, u64)> {
    let (mut free, mut total) = (0, 0);
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide(folder).as_ptr(),
            &mut free,
            &mut total,
            ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((total, free))
}

/// An open file on the NAS. Reads can overlap, so one slow read doesn't hold up the rest.
pub struct NasFile {
    handle: RwLock<Handle>,
    /// How to open it again if the server only takes whole sectors.
    again: Mutex<Option<Again>>,
}

struct Again {
    access: Access,
    whole_sectors: Arc<AtomicBool>,
}

/// Takes any size and place. Windows can keep a copy of what it writes, but doesn't wait with it.
const ANY_SIZE: u32 = FILE_FLAG_OVERLAPPED | FILE_FLAG_WRITE_THROUGH;

impl NasFile {
    fn new(handle: Handle, again: Option<Again>) -> Self {
        Self {
            handle: RwLock::new(handle),
            again: Mutex::new(again),
        }
    }

    fn with<T>(&self, action: impl FnOnce(HANDLE) -> T) -> T {
        action(self.handle.read().unwrap().0)
    }

    /// Reads or writes a size that the server may not accept. If so, opens the file differently.
    fn any_size<T>(&self, action: impl Fn(HANDLE) -> io::Result<T>) -> io::Result<T> {
        let result = self.with(&action);
        let code = result.as_ref().err().and_then(io::Error::raw_os_error);
        if code != Some(ERROR_INVALID_PARAMETER as i32) {
            return result;
        }
        // This waits until nobody else uses it.
        let mut handle = self.handle.write().unwrap();
        if let Some(again) = self.again.lock().unwrap().take() {
            let path = full_path(&handle)?;
            // It can be locked for everyone else, and that would include this.
            *handle = Handle(INVALID_HANDLE_VALUE);
            *handle = patiently(&[ERROR_SHARING_VIOLATION], || {
                open_with(&path, again.access, OPEN_EXISTING, ANY_SIZE)
            })?;
            again.whole_sectors.store(true, Relaxed);
        }
        drop(handle);
        self.with(action)
    }

    pub fn version(&self) -> io::Result<Version> {
        Ok(self.item("")?.version())
    }

    /// Everything the index keeps about a file or folder.
    pub fn item(&self, name: &str) -> io::Result<Item> {
        let mut basic: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        let mut standard: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: both structures match the kind of information asked for.
        let ok = self.with(|handle| unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&raw mut basic).cast(),
                size_of_val(&basic) as u32,
            ) != 0
                && GetFileInformationByHandleEx(
                    handle,
                    FileStandardInfo,
                    (&raw mut standard).cast(),
                    size_of_val(&standard) as u32,
                ) != 0
        });
        if !ok {
            return Err(io::Error::last_os_error());
        }
        Ok(Item {
            name: name.into(),
            attrs: basic.FileAttributes,
            size: standard.EndOfFile as u64,
            created: basic.CreationTime as u64,
            accessed: basic.LastAccessTime as u64,
            written: basic.LastWriteTime as u64,
            changed: basic.ChangeTime as u64,
        })
    }

    fn set<T>(&self, kind: FILE_INFO_BY_HANDLE_CLASS, value: &T, size: usize) -> io::Result<()> {
        // SAFETY: every caller passes a structure that matches `kind`, and its size.
        self.with(|handle| {
            check(unsafe {
                SetFileInformationByHandle(handle, kind, ptr::from_ref(value).cast(), size as u32)
            })
        })
    }

    pub fn set_size(&self, size: u64) -> io::Result<()> {
        let value = FILE_END_OF_FILE_INFO {
            EndOfFile: size as i64,
        };
        self.set(FileEndOfFileInfo, &value, size_of_val(&value))
    }

    /// Changes attributes and dates. Zero leaves one as it is.
    pub fn set_basic(&self, attributes: u32, dates: [u64; 3]) -> io::Result<()> {
        let value = FILE_BASIC_INFO {
            CreationTime: dates[0] as i64,
            LastAccessTime: dates[1] as i64,
            LastWriteTime: dates[2] as i64,
            ChangeTime: 0,
            FileAttributes: attributes,
        };
        self.set(FileBasicInfo, &value, size_of_val(&value))
    }

    /// Has the NAS delete this once it is closed, or changes that back.
    pub fn set_delete(&self, delete: bool) -> io::Result<()> {
        let value = FILE_DISPOSITION_INFO {
            DeleteFile: u8::from(delete),
        };
        patiently(&[ERROR_SHARING_VIOLATION], || {
            self.set(FileDispositionInfo, &value, size_of_val(&value))
        })
    }

    /// Gives it another full path on the same share.
    pub fn rename(&self, path: &Path, replace: bool) -> io::Result<()> {
        const NAME: usize = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
        let name = wide(path);
        let size = NAME + size_of_val(&name[..]);
        // u64 because the structure has to be aligned.
        let mut buffer = vec![0u64; size.div_ceil(8).max(size_of::<FILE_RENAME_INFO>() / 8 + 1)];
        let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: the buffer is large enough for the structure with the name behind it.
        unsafe {
            (*info).Anonymous.ReplaceIfExists = u8::from(replace);
            (*info).FileNameLength = size_of_val(&name[..name.len() - 1]) as u32;
            let target = (&raw mut (*info).FileName).cast::<u16>();
            ptr::copy_nonoverlapping(name.as_ptr(), target, name.len());
        }
        patiently(&[ERROR_SHARING_VIOLATION, ERROR_ACCESS_DENIED], || {
            self.set(FileRenameInfo, &buffer[0], size)
        })
    }

    /// Has the NAS give the file its new date now, instead of seconds after it is closed. `size`
    /// has to be its real size, because a larger file would be cut off there.
    pub fn update_date(&self, size: u64) -> io::Result<()> {
        // Samba does that whenever space is reserved, even if the file already has it.
        let value = FILE_ALLOCATION_INFO {
            AllocationSize: size as i64,
        };
        self.set(FileAllocationInfo, &value, size_of_val(&value))
    }

    /// Has the NAS put what it received on its disks.
    pub fn flush(&self) -> io::Result<()> {
        self.with(|handle| check(unsafe { FlushFileBuffers(handle) }))
    }

    /// Writes all of it, and returns when the NAS has it.
    pub fn write_at(&self, data: &[u8], offset: u64) -> io::Result<()> {
        let mut done = 0;
        while done < data.len() {
            let left = &data[done..];
            let length = u32::try_from(left.len()).unwrap_or(u32::MAX);
            // SAFETY: `left` outlives the write.
            let written = self.transfer(offset + done as u64, |handle, overlapped| unsafe {
                WriteFile(handle, left.as_ptr(), length, ptr::null_mut(), overlapped)
            })?;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            done += written;
        }
        Ok(())
    }

    /// Reads `length` bytes at an offset that is a multiple of 4096. Returns fewer at the end.
    pub fn read_block(&self, offset: u64, length: usize) -> io::Result<Buffer> {
        let mut buffer = Buffer::new(length);
        // Whole sectors only, so this may read a little more than was asked for.
        buffer.length = buffer.layout.size();
        let read = self.read_at(&mut buffer, offset)?;
        buffer.length = read.min(length);
        Ok(buffer)
    }

    /// Returns 0 at the end of the file.
    pub fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        let length = u32::try_from(buffer.len()).unwrap_or(u32::MAX);
        let start = buffer.as_mut_ptr();
        // SAFETY: the buffer outlives the read.
        let result = self.transfer(offset, |handle, overlapped| unsafe {
            ReadFile(handle, start, length, ptr::null_mut(), overlapped)
        });
        match result {
            Err(e) if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) => Ok(0),
            result => result,
        }
    }

    /// Starts a read or a write, and waits for it.
    fn transfer(
        &self,
        offset: u64,
        start: impl Fn(HANDLE, *mut OVERLAPPED) -> i32,
    ) -> io::Result<usize> {
        thread_local! {
            static EVENT: io::Result<Handle> = create_event(None);
        }
        EVENT.with(|event| {
            let event = event
                .as_ref()
                .map_err(|e| io::Error::new(e.kind(), "no event for the NAS"))?;
            self.any_size(|handle| {
                let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
                overlapped.Anonymous.Anonymous.Offset = offset as u32;
                overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
                overlapped.hEvent = event.0;
                let mut done = 0;
                let ok = start(handle, &mut overlapped);
                // SAFETY: `overlapped` outlives the request, because this waits for its
                // completion if it was started.
                unsafe {
                    if (ok != 0 || GetLastError() == ERROR_IO_PENDING)
                        && GetOverlappedResult(handle, &overlapped, &mut done, 1) != 0
                    {
                        return Ok(done as usize);
                    }
                }
                Err(io::Error::last_os_error())
            })
        })
    }
}

/// Where an open file is now.
fn full_path(file: &Handle) -> io::Result<PathBuf> {
    let mut name = vec![0; 32 * 1024];
    let size = name.len() as u32;
    let length = unsafe { GetFinalPathNameByHandleW(file.0, name.as_mut_ptr(), size, 0) };
    match name.get(..length as usize) {
        Some(name) if length > 0 => Ok(OsString::from_wide(name).into()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn share_paths_support_long_names() {
        let nas = Nas::new(r"\\nas\share\sub");
        assert_eq!(nas.path("").to_str().unwrap(), r"\\?\UNC\nas\share\sub");
        assert_eq!(
            nas.path(r"a\b").to_str().unwrap(),
            r"\\?\UNC\nas\share\sub\a\b"
        );
        assert_eq!(nas.server.as_deref(), Some("nas"));
    }

    #[test]
    fn lists_and_reads_files() {
        let folder = std::env::temp_dir().join(format!("neardisk-nas-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        std::fs::write(folder.join("data.bin"), (0..=255u8).collect::<Vec<_>>()).unwrap();
        let nas = Nas::new(folder.to_str().unwrap());

        let mut items = nas.list("").unwrap();
        items.sort_by(|a, b| a.name.cmp(&b.name));
        assert_eq!(items.len(), 2);
        assert_eq!((items[0].name.as_str(), items[0].size), ("data.bin", 256));
        assert!(items[1].attrs & crate::index::DIRECTORY != 0);
        assert!(nas.list("sub").unwrap().is_empty());
        assert!(nas.list("missing").is_err());

        // The folder and the open file must agree, or nothing would ever be cached.
        let file = nas.open("data.bin").unwrap();
        assert_eq!(file.version().unwrap(), items[0].version());
        assert_eq!(file.read_block(0, 100).unwrap().len(), 100);
        assert_eq!(file.read_block(0, 9999).unwrap()[..3], [0, 1, 2]);
        assert_eq!(file.read_block(0, 9999).unwrap().len(), 256);
        assert_eq!(file.read_block(4096, 10).unwrap().len(), 0);

        let file = nas.open_buffered("data.bin").unwrap();
        let mut buffer = [0; 100];
        assert_eq!(file.read_at(&mut buffer, 200).unwrap(), 56);
        assert_eq!(buffer[..3], [200, 201, 202]);
        assert_eq!(file.read_at(&mut buffer, 9999).unwrap(), 0);
        drop(file);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
