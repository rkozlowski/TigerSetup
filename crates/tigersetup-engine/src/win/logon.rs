//! What an account needs before a service can run under it: the right to log
//! on as a service, which Windows' own tools grant when somebody picks an
//! account and the Service Control Manager's API does not, and a password
//! that is the account's.

use std::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_LOGON_TYPE_NOT_GRANTED, GetLastError, HANDLE,
};
use windows_sys::Win32::Security::Authentication::Identity::{
    LSA_HANDLE, LSA_OBJECT_ATTRIBUTES, LSA_UNICODE_STRING, LsaAddAccountRights, LsaClose,
    LsaEnumerateAccountRights, LsaFreeMemory, LsaNtStatusToWinError, LsaOpenPolicy,
    LsaRemoveAccountRights, POLICY_CREATE_ACCOUNT, POLICY_LOOKUP_NAMES,
};
use windows_sys::Win32::Security::{
    LOGON32_LOGON_NETWORK, LOGON32_PROVIDER_DEFAULT, LogonUserW, LookupAccountNameW, SID_NAME_USE,
};

use super::service::Password;
use crate::{Error, Result};

const SERVICE_LOGON: &str = "SeServiceLogonRight";

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn failed(what: &str, account: &str, code: u32) -> Error {
    Error::new(
        "service_account_error",
        format!(
            "cannot {what} {account}: {}",
            std::io::Error::from_raw_os_error(code as i32)
        ),
    )
}

/// The account as the lookup takes it: `.\name` is this computer's.
fn qualified(account: &str) -> String {
    match account.strip_prefix(r".\") {
        Some(name) => match std::env::var("COMPUTERNAME") {
            Ok(computer) => format!(r"{computer}\{name}"),
            Err(_) => name.to_string(),
        },
        None => account.to_string(),
    }
}

/// The account's security identifier; an account that does not exist is an
/// error.
fn sid(account: &str) -> Result<Vec<u64>> {
    let name = wide(&qualified(account));
    let (mut size, mut domain_length) = (0u32, 0u32);
    let mut kind: SID_NAME_USE = 0;
    // SAFETY: a NUL-terminated name, and lengths of zero, which ask for the
    // sizes the second call provides.
    unsafe {
        LookupAccountNameW(
            ptr::null(),
            name.as_ptr(),
            ptr::null_mut(),
            &mut size,
            ptr::null_mut(),
            &mut domain_length,
            &mut kind,
        );
    }
    let mut sid = vec![0u64; (size as usize).div_ceil(8).max(1)];
    let mut domain = vec![0u16; domain_length.max(1) as usize];
    // SAFETY: as above, with buffers of the sizes given.
    let found = unsafe {
        LookupAccountNameW(
            ptr::null(),
            name.as_ptr(),
            sid.as_mut_ptr().cast(),
            &mut size,
            domain.as_mut_ptr(),
            &mut domain_length,
            &mut kind,
        )
    };
    if found == 0 {
        // SAFETY: reads this thread's last error.
        return Err(failed("find the account", account, unsafe {
            GetLastError()
        }));
    }
    Ok(sid)
}

struct Policy(LSA_HANDLE);

impl Drop for Policy {
    fn drop(&mut self) {
        // SAFETY: a policy handle this value owns.
        unsafe { LsaClose(self.0) };
    }
}

fn policy(account: &str) -> Result<Policy> {
    let attributes = LSA_OBJECT_ATTRIBUTES {
        Length: std::mem::size_of::<LSA_OBJECT_ATTRIBUTES>() as u32,
        ..Default::default()
    };
    let mut handle: LSA_HANDLE = Default::default();
    // SAFETY: this computer's policy (null), an initialized structure and a
    // handle to fill, closed by `Policy`.
    let status = unsafe {
        LsaOpenPolicy(
            ptr::null(),
            &attributes,
            (POLICY_CREATE_ACCOUNT | POLICY_LOOKUP_NAMES) as u32,
            &mut handle,
        )
    };
    check("open the rights of", account, status)?;
    Ok(Policy(handle))
}

fn check(what: &str, account: &str, status: i32) -> Result<()> {
    if status >= 0 {
        return Ok(());
    }
    // SAFETY: translates a status code.
    Err(failed(what, account, unsafe {
        LsaNtStatusToWinError(status)
    }))
}

/// `SeServiceLogonRight` in the form the policy calls take, and the buffer
/// it points into.
fn right() -> (Vec<u16>, LSA_UNICODE_STRING) {
    let mut text = wide(SERVICE_LOGON);
    let bytes = ((text.len() - 1) * 2) as u16;
    let string = LSA_UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes + 2,
        Buffer: text.as_mut_ptr(),
    };
    (text, string)
}

/// Whether the account itself holds the right to log on as a service. One
/// that has it only through a group counts as not having it: granting it
/// once more does no harm.
pub fn has_right(account: &str) -> Result<bool> {
    let (mut sid, policy) = (sid(account)?, policy(account)?);
    let mut rights: *mut LSA_UNICODE_STRING = ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: an open policy, a valid SID, and the two results to fill;
    // the array is freed below.
    let status = unsafe {
        LsaEnumerateAccountRights(policy.0, sid.as_mut_ptr().cast(), &mut rights, &mut count)
    };
    // SAFETY: translates a status code.
    if status < 0 && unsafe { LsaNtStatusToWinError(status) } == ERROR_FILE_NOT_FOUND {
        return Ok(false);
    }
    check("read the rights of", account, status)?;
    let mut held = false;
    for index in 0..count as usize {
        // SAFETY: `count` strings, each of `Length` bytes, that live until
        // the array is freed.
        let text = unsafe {
            let string = &*rights.add(index);
            std::slice::from_raw_parts(string.Buffer, string.Length as usize / 2)
        };
        held |= String::from_utf16_lossy(text) == SERVICE_LOGON;
    }
    // SAFETY: the array the enumeration allocated.
    unsafe { LsaFreeMemory(rights.cast()) };
    Ok(held)
}

pub fn grant_right(account: &str) -> Result<()> {
    let (mut sid, policy) = (sid(account)?, policy(account)?);
    let (_text, right) = right();
    // SAFETY: an open policy, a valid SID and one initialized string.
    let status = unsafe { LsaAddAccountRights(policy.0, sid.as_mut_ptr().cast(), &right, 1) };
    check("let services log on as", account, status)
}

/// Takes the right away again; one the account does not have is no error.
pub fn revoke_right(account: &str) -> Result<()> {
    let (mut sid, policy) = (sid(account)?, policy(account)?);
    let (_text, right) = right();
    // SAFETY: as in `grant_right`; `false` takes this right alone.
    let status =
        unsafe { LsaRemoveAccountRights(policy.0, sid.as_mut_ptr().cast(), false, &right, 1) };
    // SAFETY: translates a status code.
    if status < 0 && unsafe { LsaNtStatusToWinError(status) } == ERROR_FILE_NOT_FOUND {
        return Ok(());
    }
    check("take back the right of", account, status)
}

/// Refuses a password that is not the account's, an account that cannot be
/// used, and one nobody can be asked about: a wrong password could not be
/// taken back. An account that is known, but may not log on this way, over
/// the network, passes.
pub fn check_password(account: &str, password: &Password) -> Result<()> {
    sid(account)?;
    let (name, domain) = match account.split_once('\\') {
        Some((domain, name)) => (wide(name), Some(wide(domain))),
        None => (wide(account), None),
    };
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: NUL-terminated strings, or null for the domain of a user
    // principal name, and a handle to fill, closed below.
    let (ok, code) = unsafe {
        let ok = LogonUserW(
            name.as_ptr(),
            domain.as_ref().map_or(ptr::null(), |d| d.as_ptr()),
            password.as_ptr(),
            LOGON32_LOGON_NETWORK,
            LOGON32_PROVIDER_DEFAULT,
            &mut token,
        );
        let code = GetLastError();
        if ok != 0 {
            CloseHandle(token);
        }
        (ok != 0, code)
    };
    if !ok && code != ERROR_LOGON_TYPE_NOT_GRANTED {
        return Err(Error::new(
            "service_account_refused",
            format!(
                "Windows refuses the account {account}: {}",
                std::io::Error::from_raw_os_error(code as i32)
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_that_does_not_exist_is_named() {
        let err = check_password(r".\tigersetup-no-such-user", &Password::new("x")).unwrap_err();
        assert_eq!(err.code, "service_account_error");
        assert!(err.message.contains("tigersetup-no-such-user"), "{err}");
        assert!(sid(r"NT AUTHORITY\LocalService").is_ok());
    }
}
