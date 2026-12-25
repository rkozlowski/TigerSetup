//! Known folders and the environment-change broadcast, with the seams the
//! test suite uses so that it never touches the machine's real folders or
//! hives.
//!
//! Every root the engine resolves goes through [`known_folder`], and every
//! shell known folder resolves the same way, in this order:
//!
//! 1. In a test build only (the `test-seams` feature),
//!    `TIGERSETUP_TEST_FOLDER_<NAME>` (for example
//!    `TIGERSETUP_TEST_FOLDER_PROGRAMDATA`): an isolated machine sets one per
//!    folder and nothing it runs can reach a real one. A release engine does
//!    not contain this step.
//! 2. `SHGetKnownFolderPath`, which is what production uses. The shell API
//!    comes before the environment on purpose: `%ProgramFiles%` and
//!    `%ProgramData%` are ordinary, writable environment variables, and a
//!    machine-scope run that trusts them would install wherever the calling
//!    environment pointed.
//! 3. The standard environment variable, so that an unelevated session whose
//!    shell service is unavailable still resolves the folder. An elevated
//!    process never takes this step.
//!
//! `%TEMP%` is not a shell known folder: it is the environment's, and is
//! read from `TEMP` then `TMP`.
//!
//! In a test build, registry roots are relocated by
//! `TIGERSETUP_TEST_REGISTRY_ROOT`
//! (`crate::win::registry::TEST_ROOT_VARIABLE`): every `HKCU\...` and
//! `HKLM\...` the engine touches lives under `HKCU\<value>\HKCU\...` and
//! `HKCU\<value>\HKLM\...` while it is set. The `WM_SETTINGCHANGE`
//! broadcast is skipped then, because the real environment did not change.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr;

use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::SystemInformation::GetWindowsDirectoryW;
use windows_sys::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_CommonStartup, FOLDERID_Desktop, FOLDERID_Documents,
    FOLDERID_LocalAppData, FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86,
    FOLDERID_Programs, FOLDERID_PublicDesktop, FOLDERID_SendTo, FOLDERID_Startup,
    SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, SHGetKnownFolderPath,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    HWND_BROADCAST, SMTO_ABORTIFHUNG, SMTO_NOTIMEOUTIFNOTHUNG, SendMessageTimeoutW,
    WM_SETTINGCHANGE,
};
use windows_sys::core::GUID;

/// Prefix of the environment variable that overrides one known folder.
/// Compiled only into test builds (the `test-seams` feature): a release
/// engine resolves every folder through Windows.
#[cfg(any(test, feature = "test-seams"))]
pub const TEST_FOLDER_PREFIX: &str = "TIGERSETUP_TEST_FOLDER_";

/// The shell known folders the engine resolves: the placeholder name, the
/// folder id, and the environment variable that stands in for it when the
/// shell cannot answer.
const KNOWN_FOLDERS: &[(&str, &GUID, &str)] = &[
    ("LOCALAPPDATA", &FOLDERID_LocalAppData, "LOCALAPPDATA"),
    ("PROGRAMDATA", &FOLDERID_ProgramData, "PROGRAMDATA"),
    ("PROGRAMFILES", &FOLDERID_ProgramFiles, "PROGRAMFILES"),
    (
        "PROGRAMFILESX86",
        &FOLDERID_ProgramFilesX86,
        "PROGRAMFILES(X86)",
    ),
    ("DESKTOP", &FOLDERID_Desktop, ""),
    ("PROGRAMS", &FOLDERID_Programs, ""),
    ("COMMONDESKTOP", &FOLDERID_PublicDesktop, ""),
    ("COMMONPROGRAMS", &FOLDERID_CommonPrograms, ""),
    ("STARTUP", &FOLDERID_Startup, ""),
    ("COMMONSTARTUP", &FOLDERID_CommonStartup, ""),
    ("SENDTO", &FOLDERID_SendTo, ""),
    // The user's Documents, where both PowerShell editions keep their
    // profiles; often redirected (OneDrive's Known Folder Move) and named in
    // the user's language, so never derived from `%USERPROFILE%`.
    ("DOCUMENTS", &FOLDERID_Documents, ""),
];

/// Resolves a `%NAME%` placeholder used by the identity and resource
/// templates.
pub fn known_folder(name: &str) -> Option<String> {
    let upper = name.to_ascii_uppercase();
    let value = match upper.as_str() {
        "TEMP" => std::env::var_os("TEMP").or_else(|| std::env::var_os("TMP")),
        _ => {
            let (_, id, variable) = KNOWN_FOLDERS.iter().find(|(n, _, _)| *n == upper)?;
            // An elevated process may carry its caller's environment, so it
            // takes a folder from Windows or not at all.
            shell_folder(&upper, id).or_else(|| {
                (!variable.is_empty() && !crate::elevation::is_elevated())
                    .then(|| std::env::var_os(variable))
                    .flatten()
            })
        }
    }?;
    let value = value.to_str()?.trim_end_matches('\\').to_string();
    (!value.is_empty()).then_some(value)
}

/// The Windows directory, `%SystemRoot%`, as Windows names it
/// (`GetWindowsDirectoryW`) rather than as the environment says: an
/// elevated process inherits its environment from whoever started it.
/// The loader resolves its elevated root the same way.
pub fn windows_directory() -> Option<PathBuf> {
    let mut buffer = vec![0u16; 32_768];
    let length = unsafe { GetWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    (length > 0 && length < buffer.len())
        .then(|| PathBuf::from(OsString::from_wide(&buffer[..length])))
}

/// A shell known folder, or — in a test build — its test override.
fn shell_folder(name: &str, id: &GUID) -> Option<OsString> {
    #[cfg(any(test, feature = "test-seams"))]
    if let Some(value) = std::env::var_os(format!("{TEST_FOLDER_PREFIX}{name}")) {
        return Some(value);
    }
    #[cfg(not(any(test, feature = "test-seams")))]
    let _ = name;
    let mut path: *mut u16 = ptr::null_mut();
    let result = unsafe { SHGetKnownFolderPath(id, 0, ptr::null_mut(), &mut path) };
    if result < 0 || path.is_null() {
        return None;
    }
    let mut length = 0;
    while unsafe { *path.add(length) } != 0 {
        length += 1;
    }
    let value = OsString::from_wide(unsafe { std::slice::from_raw_parts(path, length) });
    unsafe { CoTaskMemFree(path as *const _) };
    Some(value)
}

/// Tells running applications that the environment changed, so a new
/// console picks up the PATH. Best effort with a short timeout; skipped
/// while the registry seam relocates the environment key.
pub fn broadcast_environment_change() -> bool {
    if crate::win::registry::Roots::from_env().is_relocated() {
        return false;
    }
    let section: Vec<u16> = "Environment\0".encode_utf16().collect();
    let mut result = 0usize;
    unsafe {
        SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            0,
            section.as_ptr() as isize,
            SMTO_ABORTIFHUNG | SMTO_NOTIMEOUTIFNOTHUNG,
            1000,
            &mut result,
        )
    };
    true
}

/// Tells the shell that file associations changed — a ProgID, an
/// `OpenWithProgids` entry, a URL scheme, a context-menu verb or a
/// capability registration — so that Explorer re-reads them. Best effort;
/// skipped while the registry seam relocates the hives, because the real
/// associations did not change.
pub fn notify_association_change() -> bool {
    if crate::win::registry::Roots::from_env().is_relocated() {
        return false;
    }
    unsafe {
        SHChangeNotify(
            SHCNE_ASSOCCHANGED as i32,
            SHCNF_IDLIST,
            ptr::null(),
            ptr::null(),
        )
    };
    true
}

/// Expands `%VAR%` for comparison only, and deliberately not the way
/// `identity::expand_template` does: that one resolves a package's own
/// placeholders and refuses a name it does not know, because a bad template is
/// a broken package. This one reads `PATH` entries and service
/// command lines other software wrote, where
/// an unknown or unset variable is ordinary — so it leaves the text as it
/// stands rather than failing, and two spellings of one path still compare
/// equal.
pub fn expand(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(end) if end > 0 => {
                let name = &after[..end];
                match std::env::var(name) {
                    Ok(value) => out.push_str(&value),
                    Err(_) => {
                        out.push('%');
                        out.push_str(name);
                        out.push('%');
                    }
                }
                rest = &after[end + 1..];
            }
            _ => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_folder_resolves_and_the_seam_overrides_it() {
        for (name, _, _) in KNOWN_FOLDERS {
            if std::env::var_os(format!("{TEST_FOLDER_PREFIX}{name}")).is_none() {
                let folder = known_folder(name).unwrap_or_default();
                assert!(folder.len() > 3, "{name} resolves to {folder:?}");
            }
        }
        assert!(known_folder("NOPE").is_none());
        assert!(known_folder("TEMP").is_some());
        // The placeholder is case-insensitive, and no value keeps a
        // trailing separator.
        let data = known_folder("programdata").unwrap();
        assert!(!data.ends_with('\\'), "{data:?}");
    }
}
