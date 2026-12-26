//! Signing in to a NAS. Passwords go to Windows' own Credential Manager and nowhere else.

use crate::win::wide;
use std::{io, ptr};
use windows_sys::Win32::{
    Foundation::ERROR_SUCCESS,
    NetworkManagement::WNet::{NETRESOURCEW, RESOURCETYPE_DISK, WNetAddConnection2W},
    Security::Credentials::{
        CRED_PERSIST_ENTERPRISE, CRED_TYPE_DOMAIN_PASSWORD, CREDENTIALW, CredWriteW,
    },
};

/// The server part of `\\server\share`.
fn server(share: &str) -> &str {
    share
        .trim_start_matches('\\')
        .split('\\')
        .next()
        .unwrap_or("")
}

/// Signs in now, and has Windows remember it only if the NAS accepts it.
pub fn sign_in(share: &str, user: &str, password: &str) -> io::Result<()> {
    // Windows signs in to a share, not to a folder inside it.
    let root: Vec<&str> = share.trim_start_matches('\\').split('\\').take(2).collect();
    let mut remote = wide(format!(r"\\{}", root.join("\\")));
    let mut user = wide(user);
    let mut password = wide(password);
    let resource = NETRESOURCEW {
        dwType: RESOURCETYPE_DISK,
        lpRemoteName: remote.as_mut_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    let result = unsafe { WNetAddConnection2W(&resource, password.as_ptr(), user.as_ptr(), 0) };
    let outcome = if result == ERROR_SUCCESS {
        let mut target = wide(server(share));
        let length = (password.len() - 1) * 2;
        let credential = CREDENTIALW {
            Type: CRED_TYPE_DOMAIN_PASSWORD,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: length as u32,
            CredentialBlob: password.as_mut_ptr().cast(),
            Persist: CRED_PERSIST_ENTERPRISE,
            UserName: user.as_mut_ptr(),
            ..unsafe { std::mem::zeroed() }
        };
        if unsafe { CredWriteW(&credential, 0) } == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    } else {
        Err(io::Error::from_raw_os_error(result as i32))
    };
    for unit in &mut password {
        // SAFETY: a plain write to memory we own; volatile so that it isn't optimized away.
        unsafe { ptr::write_volatile(unit, 0) };
    }
    outcome
}

#[cfg(test)]
mod tests {
    #[test]
    fn finds_the_server_name() {
        assert_eq!(super::server(r"\\nas\share\folder"), "nas");
        assert_eq!(super::server(""), "");
    }
}
