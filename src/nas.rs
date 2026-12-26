//! Reading from the share through Windows' own SMB client.

use crate::{
    index::Item,
    win::{Handle, create_event, wide},
};
use std::{
    alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error},
    io,
    net::{TcpStream, ToSocketAddrs},
    path::{Path, PathBuf},
    ptr,
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::*,
    Storage::FileSystem::*,
    System::IO::{GetOverlappedResult, OVERLAPPED},
};

pub struct Nas {
    root: PathBuf,
    server: Option<String>,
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

/// What a file looked like at some moment. Any edit changes at least one of these. The change
/// time is kept by the NAS itself, so it also gives away programs that put the old date back.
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
            },
            _ => Self {
                root: share.into(),
                server: None,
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
        open(&self.path(relative), GENERIC_READ, flags).map(NasFile)
    }

    /// Asks which version of a file the NAS has. Much faster than opening it for reading,
    /// because a virus scanner then goes through the whole file first.
    pub fn version(&self, relative: &str) -> io::Result<Version> {
        // Without the second one, Windows gives an answer that can be 10 seconds old.
        let access = FILE_READ_ATTRIBUTES | FILE_READ_EA;
        open(&self.path(relative), access, 0)
            .map(NasFile)?
            .version()
    }

    /// Opens a file for reading any part of it with [`NasFile::read_at`].
    pub fn open_buffered(&self, relative: &str) -> io::Result<NasFile> {
        // Without the second one, Windows reads ahead as well, and gets much more than is needed.
        let flags = FILE_FLAG_OVERLAPPED | FILE_FLAG_RANDOM_ACCESS;
        open(&self.path(relative), GENERIC_READ, flags).map(NasFile)
    }
}

fn open(path: &Path, access: u32, flags: u32) -> io::Result<Handle> {
    let handle = unsafe {
        CreateFileW(
            wide(path).as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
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
pub struct NasFile(Handle);

impl NasFile {
    pub fn version(&self) -> io::Result<Version> {
        let mut basic: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        let mut standard: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: both structures match the kind of information asked for.
        let ok = unsafe {
            GetFileInformationByHandleEx(
                self.0.0,
                FileBasicInfo,
                (&raw mut basic).cast(),
                size_of_val(&basic) as u32,
            ) != 0
                && GetFileInformationByHandleEx(
                    self.0.0,
                    FileStandardInfo,
                    (&raw mut standard).cast(),
                    size_of_val(&standard) as u32,
                ) != 0
        };
        if !ok {
            return Err(io::Error::last_os_error());
        }
        Ok(Version {
            size: standard.EndOfFile as u64,
            written: basic.LastWriteTime as u64,
            changed: basic.ChangeTime as u64,
        })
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
        thread_local! {
            static EVENT: io::Result<Handle> = create_event(None);
        }
        EVENT.with(|event| {
            let event = event
                .as_ref()
                .map_err(|e| io::Error::new(e.kind(), "no event for reading"))?;
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.Anonymous.Anonymous.Offset = offset as u32;
            overlapped.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
            overlapped.hEvent = event.0;
            let mut read = 0;
            // SAFETY: the buffer and `overlapped` outlive the read, because every path that
            // leaves it pending waits for completion below.
            unsafe {
                let ok = ReadFile(
                    self.0.0,
                    buffer.as_mut_ptr(),
                    u32::try_from(buffer.len()).unwrap_or(u32::MAX),
                    ptr::null_mut(),
                    &mut overlapped,
                );
                if (ok != 0 || GetLastError() == ERROR_IO_PENDING)
                    && GetOverlappedResult(self.0.0, &overlapped, &mut read, 1) != 0
                {
                    return Ok(read as usize);
                }
            }
            match io::Error::last_os_error() {
                e if e.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) => Ok(0),
                e => Err(e),
            }
        })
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
