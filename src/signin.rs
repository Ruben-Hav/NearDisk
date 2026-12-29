//! Signing in to a NAS. Passwords go to Windows' own Credential Manager and nowhere else.

use crate::{names, win::wide};
use std::{io, ptr};
use windows_sys::Win32::{
    Foundation::{
        ERROR_LOGON_FAILURE, ERROR_SESSION_CREDENTIAL_CONFLICT, ERROR_SUCCESS,
        SEC_I_CONTINUE_NEEDED,
    },
    NetworkManagement::WNet::{NETRESOURCEW, RESOURCETYPE_DISK, WNetAddConnection2W},
    Security::{
        Authentication::Identity::{
            AcquireCredentialsHandleW, DeleteSecurityContext, FreeContextBuffer,
            FreeCredentialsHandle, ISC_REQ_ALLOCATE_MEMORY, ISC_REQ_INTEGRITY, ISC_REQ_MUTUAL_AUTH,
            ISC_REQ_REPLAY_DETECT, ISC_REQ_SEQUENCE_DETECT, InitializeSecurityContextW,
            QueryContextAttributesW, SECBUFFER_TOKEN, SECPKG_ATTR_SESSION_KEY,
            SECPKG_CRED_OUTBOUND, SecBuffer, SecBufferDesc, SecPkgContext_SessionKey,
        },
        Credentials::{
            CRED_PERSIST_ENTERPRISE, CRED_TYPE_DOMAIN_PASSWORD, CREDENTIALW, CredFree, CredReadW,
            CredWriteW, SecHandle,
        },
    },
};

/// The server part of `\\server\share`.
pub fn server(share: &str) -> &str {
    share
        .trim_start_matches('\\')
        .split('\\')
        .next()
        .unwrap_or("")
}

/// The user name that Windows remembers for a server. It never tells the password.
pub fn saved_user(server: &str) -> Option<String> {
    let mut found: *mut CREDENTIALW = ptr::null_mut();
    let target = wide(server);
    // SAFETY: Windows sets `found` to something that has to be freed only if this succeeds, and
    // the name in it is missing or ends with a zero.
    unsafe {
        if CredReadW(target.as_ptr(), CRED_TYPE_DOMAIN_PASSWORD, 0, &mut found) == 0 {
            return None;
        }
        let name = (*found).UserName;
        let length = (0..).take_while(|&i| !name.is_null() && *name.add(i) != 0);
        let length = length.count();
        let user = match length {
            0 => String::new(),
            _ => String::from_utf16_lossy(std::slice::from_raw_parts(name, length)),
        };
        CredFree(found.cast());
        Some(user)
    }
}

/// Signs in now, and has Windows remember it only if the NAS accepts it. That also happens for
/// another name of the NAS, so that NearDisk can have a connection of its own.
pub fn sign_in(share: &str, user: &str, password: &str) -> io::Result<()> {
    let is = |result: &io::Result<()>, code: u32| {
        let error = result.as_ref().err().and_then(io::Error::raw_os_error);
        error == Some(code as i32)
    };
    let first = sign_in_as_is(share, user, password);
    // Another program can be signed in already, with the user name written differently.
    let conflict = is(&first, ERROR_SESSION_CREDENTIAL_CONFLICT);
    if first.is_err() && !conflict {
        return first;
    }
    let server = server(share);
    let rest = share.trim_start_matches('\\');
    let rest = rest.get(server.len()..).unwrap_or("");
    for name in names::others(server) {
        let other = sign_in_as_is(&format!(r"\\{name}{rest}"), user, password);
        if other.is_ok() {
            return Ok(());
        }
        // A NAS can lock out someone who gets it wrong too often. If the password was right a
        // moment ago, only this name is the problem.
        if conflict && is(&other, ERROR_LOGON_FAILURE) {
            return other;
        }
    }
    first
}

fn sign_in_as_is(share: &str, user: &str, password: &str) -> io::Result<()> {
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

/// Has Windows sign in to a server the way it does for every program: with the account it
/// remembers for it, or else the one of the user. NearDisk never sees the password.
pub struct WindowsSignIn {
    credentials: SecHandle,
    /// Exists from the first step on.
    context: Option<SecHandle>,
    target: Vec<u16>,
}

fn refused(what: &str, code: i32) -> smb2::Error {
    smb2::Error::Auth {
        message: format!("{what}: {}", io::Error::from_raw_os_error(code)),
    }
}

impl WindowsSignIn {
    pub fn new(server: &str) -> smb2::Result<Self> {
        let mut credentials = SecHandle::default();
        let mut expires = 0;
        // SAFETY: the texts end with a zero, and the rest may be missing.
        let code = unsafe {
            AcquireCredentialsHandleW(
                ptr::null(),
                wide("Negotiate").as_ptr(),
                SECPKG_CRED_OUTBOUND,
                ptr::null(),
                ptr::null(),
                None,
                ptr::null(),
                &mut credentials,
                &mut expires,
            )
        };
        if code != 0 {
            return Err(refused("prepare the sign-in", code));
        }
        Ok(Self {
            credentials,
            context: None,
            target: wide(format!("cifs/{server}")),
        })
    }
}

impl smb2::client::SignIn for WindowsSignIn {
    fn step(&mut self, answer: &[u8]) -> smb2::Result<Vec<u8>> {
        // Windows only reads this one.
        let mut incoming = SecBuffer {
            cbBuffer: answer.len() as u32,
            BufferType: SECBUFFER_TOKEN,
            pvBuffer: answer.as_ptr().cast_mut().cast(),
        };
        let mut outgoing = SecBuffer {
            cbBuffer: 0,
            BufferType: SECBUFFER_TOKEN,
            pvBuffer: ptr::null_mut(),
        };
        let list = |buffer: &mut SecBuffer| SecBufferDesc {
            ulVersion: 0,
            cBuffers: 1,
            pBuffers: buffer,
        };
        let input = list(&mut incoming);
        let mut output = list(&mut outgoing);
        let known = self.context.as_ref().map_or(ptr::null(), ptr::from_ref);
        let mut context = self.context.unwrap_or_default();
        let (mut granted, mut expires) = (0, 0);
        // SAFETY: all of it stays alive during the call. Windows allocates the token, which is
        // copied and then freed.
        let (code, token) = unsafe {
            let code = InitializeSecurityContextW(
                &self.credentials,
                known,
                self.target.as_ptr(),
                ISC_REQ_ALLOCATE_MEMORY
                    | ISC_REQ_INTEGRITY
                    | ISC_REQ_MUTUAL_AUTH
                    | ISC_REQ_REPLAY_DETECT
                    | ISC_REQ_SEQUENCE_DETECT,
                0,
                0,
                if answer.is_empty() {
                    ptr::null()
                } else {
                    &input
                },
                0,
                &mut context,
                &mut output,
                &mut granted,
                &mut expires,
            );
            let mut token = Vec::new();
            if !outgoing.pvBuffer.is_null() {
                let data = outgoing.pvBuffer.cast::<u8>();
                token.extend(std::slice::from_raw_parts(data, outgoing.cbBuffer as usize));
                FreeContextBuffer(outgoing.pvBuffer);
            }
            (code, token)
        };
        if code != 0 && code != SEC_I_CONTINUE_NEEDED {
            return Err(refused("sign in", code));
        }
        self.context = Some(context);
        Ok(token)
    }

    fn session_key(&mut self) -> smb2::Result<Vec<u8>> {
        let mut key = SecPkgContext_SessionKey::default();
        let context = self.context.as_ref().map_or(ptr::null(), ptr::from_ref);
        // SAFETY: Windows allocates the key, which is copied and then freed.
        unsafe {
            let code =
                QueryContextAttributesW(context, SECPKG_ATTR_SESSION_KEY, (&raw mut key).cast());
            if code != 0 || key.SessionKey.is_null() {
                return Err(refused("get the key", code));
            }
            let length = key.SessionKeyLength as usize;
            let copy = std::slice::from_raw_parts(key.SessionKey, length).to_vec();
            FreeContextBuffer(key.SessionKey.cast());
            Ok(copy)
        }
    }
}

impl Drop for WindowsSignIn {
    fn drop(&mut self) {
        // SAFETY: both came from Windows and are not used after this.
        unsafe {
            if let Some(context) = &self.context {
                DeleteSecurityContext(context);
            }
            FreeCredentialsHandle(&self.credentials);
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn finds_the_server_name() {
        assert_eq!(super::server(r"\\nas\share\folder"), "nas");
        assert_eq!(super::server(""), "");
        assert_eq!(super::saved_user("no-such-server.invalid"), None);
    }
}
