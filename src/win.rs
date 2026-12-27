//! Small safe wrappers around the Windows calls used in more than one place.

use std::{
    ffi::{OsStr, c_void},
    fs::File,
    io,
    os::windows::{ffi::OsStrExt, io::FromRawHandle},
    path::Path,
    ptr,
    sync::Mutex,
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE,
        HANDLE_FLAG_INHERIT, LocalFree, SetHandleInformation, WAIT_OBJECT_0,
    },
    Security::{
        AppLocker::{
            SAFER_LEVEL_OPEN, SAFER_LEVELID_NORMALUSER, SAFER_SCOPEID_USER, SaferCloseLevel,
            SaferComputeTokenFromLevel, SaferCreateLevel,
        },
        Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, ConvertSidToStringSidW,
            ConvertStringSecurityDescriptorToSecurityDescriptorW, ConvertStringSidToSidW,
        },
        DACL_SECURITY_INFORMATION, GetTokenInformation, SID_AND_ATTRIBUTES, SetTokenInformation,
        TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TOKEN_USER, TokenIntegrityLevel, TokenUser,
    },
    System::Pipes::CreatePipe,
    System::SystemServices::SE_GROUP_INTEGRITY,
    System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, CREATE_NO_WINDOW, CreateEventW, CreateMutexW,
        CreateProcessAsUserW, EVENT_MODIFY_STATE, GetCurrentProcess, OpenEventW, OpenMutexW,
        OpenProcessToken, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
        SYNCHRONIZATION_SYNCHRONIZE, SetEvent, WaitForSingleObject,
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

/// Whether a descriptor allows the same people the same things as our own. Some programs only
/// want to put back what they found.
///
/// # Safety
/// `new` must point to a valid security descriptor.
pub unsafe fn same_permissions(new: *const c_void, own: &[u8]) -> bool {
    let rules = |descriptor: *const c_void| unsafe {
        let mut text = ptr::null_mut();
        let ok = ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor.cast_mut().cast(),
            1,
            DACL_SECURITY_INFORMATION,
            &mut text,
            ptr::null_mut(),
        );
        if ok == 0 {
            return None;
        }
        let length = (0..).take_while(|&i| *text.add(i) != 0).count();
        let all = String::from_utf16_lossy(std::slice::from_raw_parts(text, length));
        LocalFree(text.cast());
        // Whether the rules came from the folder above makes no difference.
        let mut rules: Vec<_> = all
            .split('(')
            .skip(1)
            .map(|rule| rule.replace("ID", "").replace("OICI", ""))
            .collect();
        rules.sort();
        Some(rules)
    };
    // Without any rules in it, it is about the owner or something else we don't have.
    rules(new).is_some_and(|new| !new.is_empty() && Some(new) == rules(own.as_ptr().cast()))
}

fn check(ok: i32) -> io::Result<()> {
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// The current user without administrator rights, also if this program has them.
fn limited_token() -> io::Result<Handle> {
    unsafe {
        let mut level = ptr::null_mut();
        check(SaferCreateLevel(
            SAFER_SCOPEID_USER,
            SAFER_LEVELID_NORMALUSER,
            SAFER_LEVEL_OPEN,
            &mut level,
            ptr::null(),
        ))?;
        let mut token = ptr::null_mut();
        let none = ptr::null_mut();
        let made = check(SaferComputeTokenFromLevel(level, none, &mut token, 0, none));
        SaferCloseLevel(level);
        made?;
        let token = Handle(token);
        // The groups are limited now, but not yet the integrity level. This one is "medium".
        let mut sid = ptr::null_mut();
        check(ConvertStringSidToSidW(
            wide("S-1-16-8192").as_ptr(),
            &mut sid,
        ))?;
        let label = TOKEN_MANDATORY_LABEL {
            Label: SID_AND_ATTRIBUTES {
                Sid: sid,
                Attributes: SE_GROUP_INTEGRITY as u32,
            },
        };
        let size = size_of_val(&label) as u32;
        let set = SetTokenInformation(
            token.0,
            TokenIntegrityLevel,
            (&raw const label).cast(),
            size,
        );
        let set = check(set);
        LocalFree(sid.cast());
        set.map(|()| token)
    }
}

/// Starts a program without administrator rights. Returns the process, and the other ends of its
/// input and output.
pub fn start_limited(program: &Path, argument: &str) -> io::Result<(Handle, File, File)> {
    // A process that is started at the same time would get these pipes too, and keep them open.
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _guard = ONE_AT_A_TIME.lock().unwrap();
    let token = limited_token()?;
    let pipe = || unsafe {
        let (mut read, mut write) = (ptr::null_mut(), ptr::null_mut());
        check(CreatePipe(&mut read, &mut write, ptr::null(), 0))?;
        io::Result::Ok((Handle(read), Handle(write)))
    };
    let (its_input, input) = pipe()?;
    let (output, its_output) = pipe()?;
    let mut command = wide(format!("\"{}\" {argument}", program.display()));
    unsafe {
        for handle in [&its_input, &its_output] {
            check(SetHandleInformation(
                handle.0,
                HANDLE_FLAG_INHERIT,
                HANDLE_FLAG_INHERIT,
            ))?;
        }
        let startup = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            hStdInput: its_input.0,
            hStdOutput: its_output.0,
            hStdError: its_output.0,
            ..Default::default()
        };
        let mut started = PROCESS_INFORMATION::default();
        check(CreateProcessAsUserW(
            token.0,
            wide(program).as_ptr(),
            command.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            1,
            CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS,
            ptr::null(),
            ptr::null(),
            &startup,
            &mut started,
        ))?;
        drop(Handle(started.hThread));
        let file = |handle: Handle| {
            let handle = std::mem::ManuallyDrop::new(handle);
            File::from_raw_handle(handle.0)
        };
        Ok((Handle(started.hProcess), file(input), file(output)))
    }
}

/// Opens a program for the user, without administrator rights.
pub fn open_limited(program: &Path, argument: &str) -> io::Result<()> {
    let token = limited_token()?;
    let mut command = wide(format!("\"{}\" {argument}", program.display()));
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut started = PROCESS_INFORMATION::default();
    check(unsafe {
        CreateProcessAsUserW(
            token.0,
            wide(program).as_ptr(),
            command.as_mut_ptr(),
            ptr::null(),
            ptr::null(),
            0,
            0,
            ptr::null(),
            ptr::null(),
            &startup,
            &mut started,
        )
    })?;
    drop((Handle(started.hThread), Handle(started.hProcess)));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn limited_programs_have_no_administrator_rights() {
        let whoami = Path::new(r"C:\Windows\System32\whoami.exe");
        let (_process, input, mut output) = start_limited(whoami, "/all").unwrap();
        drop(input);
        let mut text = Vec::new();
        output.read_to_end(&mut text).unwrap();
        let text = String::from_utf8_lossy(&text);
        assert!(text.contains(&current_user_sid().unwrap()), "{text}");
        assert!(text.contains("S-1-16-8192"), "{text}");
        for right in [
            "SeDebugPrivilege",
            "SeTakeOwnershipPrivilege",
            "SeBackupPrivilege",
        ] {
            assert!(!text.contains(right), "{text}");
        }
    }
}
