//! Change notifications from the NAS. They are hints: anything missed is found by rescans.

use crate::win::{Handle, create_event, wait, wide};
use std::{io, path::Path, ptr, sync::atomic::AtomicBool, sync::atomic::Ordering::Relaxed};
use windows_sys::Win32::{
    Foundation::{ERROR_IO_PENDING, GetLastError, INVALID_HANDLE_VALUE},
    Storage::FileSystem::*,
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Threading::ResetEvent,
    },
};

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// Notifications are active.
    Watching,
    /// Something changed at this path, relative to the share.
    Changed(String),
    /// Changes came in faster than Windows could report them.
    Missed,
}

/// SMB allows at most 64 KiB per notification.
const BUFFER: usize = 65536;

/// Reports changes until `stop` is set or the connection breaks.
pub fn watch(root: &Path, stop: &AtomicBool, mut report: impl FnMut(Event)) -> io::Result<()> {
    let folder = unsafe {
        CreateFileW(
            wide(root).as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            ptr::null_mut(),
        )
    };
    if folder == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let folder = Handle(folder);
    let event = create_event(None)?;
    // u32 because the records must be aligned.
    let mut buffer = vec![0u32; BUFFER / 4];
    let mut started = false;
    while !stop.load(Relaxed) {
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.hEvent = event.0;
        let filter = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_ATTRIBUTES
            | FILE_NOTIFY_CHANGE_SIZE
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            | FILE_NOTIFY_CHANGE_CREATION;
        let ok = unsafe {
            ResetEvent(event.0);
            ReadDirectoryChangesW(
                folder.0,
                buffer.as_mut_ptr().cast(),
                BUFFER as u32,
                1,
                filter,
                ptr::null_mut(),
                &mut overlapped,
                None,
            )
        };
        if ok == 0 && unsafe { GetLastError() } != ERROR_IO_PENDING {
            return Err(io::Error::last_os_error());
        }
        if !started {
            started = true;
            report(Event::Watching);
        }
        while !wait(&event, 500) {
            if stop.load(Relaxed) {
                let mut ignored = 0;
                // Windows must let go of the buffer before it is freed.
                unsafe {
                    CancelIoEx(folder.0, &overlapped);
                    GetOverlappedResult(folder.0, &overlapped, &mut ignored, 1);
                }
                return Ok(());
            }
        }
        let mut length = 0;
        if unsafe { GetOverlappedResult(folder.0, &overlapped, &mut length, 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        let length = (length as usize).min(BUFFER);
        // SAFETY: `length` bytes of the buffer were just filled in and the read has completed.
        let bytes = unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), length) };
        parse(bytes, &mut report);
    }
    Ok(())
}

fn parse(data: &[u8], report: &mut impl FnMut(Event)) {
    let number = |at: usize| {
        data.get(at..at + 4)
            .map(|b| u32::from_le_bytes(b.try_into().unwrap()) as usize)
    };
    let mut at = 0;
    loop {
        let record = (|| {
            let (next, size) = (number(at)?, number(at + 8)?);
            let name = data.get(at + 12..at + 12 + size)?;
            let name: Vec<u16> = name
                .chunks_exact(2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]))
                .collect();
            Some((next, String::from_utf16(&name).ok()?))
        })();
        // An empty packet means Windows ran out of room; a damaged one is treated the same.
        let Some((next, name)) = record else {
            return report(Event::Missed);
        };
        if name
            .split('\\')
            .all(|part| !matches!(part, "" | "." | ".."))
        {
            report(Event::Changed(name));
        }
        if next == 0 {
            return;
        }
        at += next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn record(name: &str, next: u32) -> Vec<u8> {
        let name: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
        let mut bytes = next.to_le_bytes().to_vec();
        bytes.extend(3u32.to_le_bytes());
        bytes.extend((name.len() as u32).to_le_bytes());
        bytes.extend(name);
        bytes
    }

    fn events(data: &[u8]) -> Vec<Event> {
        let mut all = vec![];
        parse(data, &mut |e| all.push(e));
        all
    }

    #[test]
    fn reads_every_record_and_survives_bad_ones() {
        let mut data = record(r"a\b.txt", 28);
        data.resize(28, 0);
        data.extend(record("c", 0));
        assert_eq!(
            events(&data),
            [
                Event::Changed(r"a\b.txt".into()),
                Event::Changed("c".into())
            ]
        );
        assert_eq!(events(&[]), [Event::Missed]);
        assert_eq!(events(&data[..20]), [Event::Missed]);
        assert_eq!(events(&record(r"..\outside", 0)), []);
    }

    #[test]
    fn reports_a_real_change_and_stops() {
        let folder = std::env::temp_dir().join(format!("neardisk-watch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        let stop = AtomicBool::new(false);
        let start = Instant::now();
        watch(&folder, &stop, |event| match event {
            Event::Watching => std::fs::write(folder.join(r"sub\new.txt"), "x").unwrap(),
            Event::Changed(path) if path == r"sub\new.txt" => stop.store(true, Relaxed),
            _ => assert!(start.elapsed() < Duration::from_secs(10)),
        })
        .unwrap();
        std::fs::remove_dir_all(folder).unwrap();
    }
}
