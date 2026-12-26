//! Small safe wrappers around the Windows calls used in more than one place.

use std::{ffi::OsStr, io, os::windows::ffi::OsStrExt, ptr};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, LocalFree,
        WAIT_OBJECT_0,
    },
    Security::{
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        },
        GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    },
    System::Threading::{
        CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, GetCurrentProcess, OpenEventW, OpenMutexW,
        OpenProcessToken, SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
    },
};

pub fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}

/// An owned kernel handle.
pub struct Handle(pub HANDLE);
// SAFETY: kernel handles may be used from any thread.
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}
impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Returns `None` when another copy already holds the name.
pub fn single_instance(name: &str) -> io::Result<Option<Handle>> {
    let handle = unsafe { CreateMutexW(ptr::null(), 0, wide(name).as_ptr()) };
    if handle.is_null() {
        // A copy running as administrator owns it and we may not open it.
        return Ok(None);
    }
    let taken = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    let handle = Handle(handle);
    Ok((!taken).then_some(handle))
}

/// Whether a copy that called [`single_instance`] is still there.
pub fn is_running(name: &str) -> bool {
    let handle = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide(name).as_ptr()) };
    if handle.is_null() {
        // One that runs as administrator exists, but may not be opened.
        return unsafe { GetLastError() } == ERROR_ACCESS_DENIED;
    }
    drop(Handle(handle));
    true
}

pub fn create_event(name: Option<&str>) -> io::Result<Handle> {
    let name = name.map(wide);
    let name = name.as_ref().map_or(ptr::null(), |n| n.as_ptr());
    let handle = unsafe { CreateEventW(ptr::null(), 1, 0, name) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(Handle(handle))
}

pub fn signal_event(name: &str) -> io::Result<()> {
    let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE, 0, wide(name).as_ptr()) };
    if handle.is_null() {
        return Err(io::Error::last_os_error());
    }
    let handle = Handle(handle);
    if unsafe { SetEvent(handle.0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub fn wait(event: &Handle, millis: u32) -> bool {
    unsafe { WaitForSingleObject(event.0, millis) == WAIT_OBJECT_0 }
}

pub fn current_user_sid() -> io::Result<String> {
    unsafe {
        let mut token = ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Handle(token);
        // u64 keeps the buffer aligned for TOKEN_USER; 256 bytes fits any SID.
        let mut buffer = [0u64; 32];
        let mut length = 0;
        let ok = GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &mut length,
        );
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
        let mut text = ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(io::Error::last_os_error());
        }
        let length = (0..).take_while(|&i| *text.add(i) != 0).count();
        let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        Ok(sid)
    }
}

/// Parses SDDL into a self-relative security descriptor.
pub fn security_descriptor(sddl: &str) -> io::Result<Vec<u8>> {
    unsafe {
        let mut descriptor = ptr::null_mut();
        let mut length = 0;
        let ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide(sddl).as_ptr(),
            1,
            &mut descriptor,
            &mut length,
        );
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let bytes = std::slice::from_raw_parts(descriptor as *const u8, length as usize).to_vec();
        LocalFree(descriptor.cast());
        Ok(bytes)
    }
}
