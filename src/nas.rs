//! Reading from the share through Windows' own SMB client.

use crate::{
    index::Item,
    win::{Handle, create_event, wide},
};
use std::{
    io,
    net::{TcpStream, ToSocketAddrs},
    path::PathBuf,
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

fn time(value: FILETIME) -> u64 {
    u64::from(value.dwHighDateTime) << 32 | u64::from(value.dwLowDateTime)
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
        struct Search(HANDLE);
        impl Drop for Search {
            fn drop(&mut self) {
                unsafe { FindClose(self.0) };
            }
        }
        let pattern = wide(self.path(relative).join("*"));
        let mut data: WIN32_FIND_DATAW = unsafe { std::mem::zeroed() };
        let search = unsafe {
            FindFirstFileExW(
                pattern.as_ptr(),
                FindExInfoBasic,
                (&raw mut data).cast(),
                FindExSearchNameMatch,
                ptr::null(),
                FIND_FIRST_EX_LARGE_FETCH,
            )
        };
        if search == INVALID_HANDLE_VALUE {
            let error = io::Error::last_os_error();
            // An empty drive root has no "." entry and reports "not found" instead.
            if relative.is_empty() && error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32) {
                return Ok(vec![]);
            }
            return Err(error);
        }
        let search = Search(search);
        let mut items = Vec::new();
        loop {
            let length = data.cFileName.iter().position(|&c| c == 0);
            let name = &data.cFileName[..length.unwrap_or(data.cFileName.len())];
            // Names that are not valid Unicode cannot be stored, and are left out.
            if let Ok(name) = String::from_utf16(name)
                && name != "."
                && name != ".."
            {
                items.push(Item {
                    name,
                    attrs: data.dwFileAttributes,
                    size: u64::from(data.nFileSizeHigh) << 32 | u64::from(data.nFileSizeLow),
                    created: time(data.ftCreationTime),
                    accessed: time(data.ftLastAccessTime),
                    written: time(data.ftLastWriteTime),
                });
            }
            if unsafe { FindNextFileW(search.0, &mut data) } == 0 {
                let error = io::Error::last_os_error();
                return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    Ok(items)
                } else {
                    Err(error)
                };
            }
        }
    }

    /// Total and free bytes.
    pub fn space(&self) -> io::Result<(u64, u64)> {
        let path = wide(self.path(""));
        let (mut free, mut total) = (0, 0);
        let ok =
            unsafe { GetDiskFreeSpaceExW(path.as_ptr(), &mut free, &mut total, ptr::null_mut()) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((total, free))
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

    pub fn open(&self, relative: &str) -> io::Result<NasFile> {
        let handle = unsafe {
            CreateFileW(
                wide(self.path(relative)).as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(NasFile(Handle(handle)))
    }
}

/// An open file on the NAS. Reads can overlap, so one slow read doesn't hold up the rest.
pub struct NasFile(Handle);

impl NasFile {
    /// Size and last write time.
    pub fn version(&self) -> io::Result<(u64, u64)> {
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        if unsafe { GetFileInformationByHandle(self.0.0, &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let size = u64::from(info.nFileSizeHigh) << 32 | u64::from(info.nFileSizeLow);
        Ok((size, time(info.ftLastWriteTime)))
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

        let file = nas.open("data.bin").unwrap();
        assert_eq!(file.version().unwrap(), (256, items[0].written));
        let mut buffer = [0; 100];
        assert_eq!(file.read_at(&mut buffer, 200).unwrap(), 56);
        assert_eq!(buffer[..3], [200, 201, 202]);
        assert_eq!(file.read_at(&mut buffer, 256).unwrap(), 0);
        assert_eq!(file.read_at(&mut buffer, 9999).unwrap(), 0);
        drop(file);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
