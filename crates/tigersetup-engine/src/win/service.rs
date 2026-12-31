//! Windows services through the Service Control Manager: reading a service's
//! whole configuration, writing only what differs, and starting and stopping
//! it by the progress it reports rather than by a guess at how long it takes.
//!
//! What a service *means* to an installation — whose it is, which of its
//! settings are the package's and which somebody chose — is decided in
//! `resource::service`; nothing here knows about packages.
//!
//! The Service Control Manager needs an administrator and a real service
//! program, so a test build (the `test-seams` feature) has a seam:
//! `TIGERSETUP_TEST_SERVICE_STORE=<path>` names a JSON file that stands in
//! for it. The file knows configurations and states and nothing of the
//! manager's timing; pending states, services marked for deletion, recovery
//! actions and the boot are proved in the lab on the real one.
//!
//! The manager keeps configurations in the `SYSTEM` hive, which Windows
//! writes back lazily, so every change of one ends with a flush of that
//! hive: it is durable before the journal records it.

use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Foundation::{
    ERROR_DEPENDENT_SERVICES_RUNNING, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA,
    ERROR_NOT_ALL_ASSIGNED, ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_CANNOT_ACCEPT_CTRL,
    ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_MARKED_FOR_DELETE, ERROR_SERVICE_NOT_ACTIVE,
    ERROR_SERVICE_REQUEST_TIMEOUT, ERROR_SERVICE_SPECIFIC_ERROR, ERROR_SUCCESS, GetLastError,
    HANDLE,
};
use windows_sys::Win32::Security::{
    AdjustTokenPrivileges, DACL_SECURITY_INFORMATION, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    SE_PRIVILEGE_ENABLED, SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, RRF_RT_REG_DWORD, RegCloseKey, RegFlushKey,
    RegGetValueW, RegOpenKeyExW,
};
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::win::registry::{self, Data, Hive, KeyPath, Roots};
use crate::{Error, Result};

/// The environment variable that redirects the store to a JSON file.
/// Compiled only into test builds (the `test-seams` feature).
#[cfg(any(test, feature = "test-seams"))]
pub const TEST_STORE_VARIABLE: &str = "TIGERSETUP_TEST_SERVICE_STORE";

/// How long a name that is still marked for deletion is waited for: until
/// whoever holds a handle to the old service — the Services console, a
/// monitoring agent — lets go of it.
const DELETE_PENDING_WAIT: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StartType {
    Automatic,
    /// Automatic, started after the services that are not delayed.
    Delayed,
    Manual,
    Disabled,
}

impl StartType {
    fn code(self) -> u32 {
        match self {
            StartType::Automatic | StartType::Delayed => SERVICE_AUTO_START,
            StartType::Manual => SERVICE_DEMAND_START,
            StartType::Disabled => SERVICE_DISABLED,
        }
    }

    /// Whether Windows starts the service at boot.
    pub fn is_automatic(self) -> bool {
        matches!(self, StartType::Automatic | StartType::Delayed)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            StartType::Automatic => "automatic",
            StartType::Delayed => "delayed",
            StartType::Manual => "manual",
            StartType::Disabled => "disabled",
        }
    }
}

/// One recovery action: `kind` as the manager numbers it (0 none, 1 restart
/// the service, 2 restart the computer, 3 run a command).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureAction {
    pub kind: i32,
    pub delay_ms: u32,
}

impl FailureAction {
    pub fn restart_after(seconds: u32) -> FailureAction {
        FailureAction {
            kind: SC_ACTION_RESTART,
            delay_ms: seconds.saturating_mul(1000),
        }
    }

    pub fn none() -> FailureAction {
        FailureAction {
            kind: SC_ACTION_NONE,
            delay_ms: 0,
        }
    }
}

/// What the manager does when the service's process ends without stopping.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recovery {
    pub reset_seconds: u32,
    #[serde(default)]
    pub reboot_message: String,
    #[serde(default)]
    pub command: String,
    pub actions: Vec<FailureAction>,
    /// Whether a service that stops by itself and reports an error counts
    /// as failed too, not only one whose process ends without a word.
    #[serde(default)]
    pub on_error_exit: bool,
}

impl Recovery {
    /// Nothing happens after a failure.
    pub fn none() -> Recovery {
        Recovery::default()
    }
}

/// A service's configuration, whole: what TigerSetup writes, compares and
/// puts back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Config {
    pub name: String,
    pub display_name: String,
    pub description: String,
    /// The program and its arguments, as the manager stores them.
    pub command_line: String,
    /// As the manager names it: `LocalSystem`, `NT AUTHORITY\LocalService`,
    /// `NT SERVICE\<name>`, `DOMAIN\user`.
    pub account: String,
    pub start: StartType,
    pub depends_on: Vec<String>,
    pub recovery: Recovery,
    pub preshutdown_ms: u32,
    /// `SERVICE_SID_TYPE_*`.
    pub sid_type: u32,
}

impl Config {
    pub fn serialize(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    /// Whether the account has a password, which Windows takes and never
    /// gives back: every one but the built-in, virtual and managed ones.
    pub fn has_password(&self) -> bool {
        needs_password(&self.account)
    }

    pub fn deserialize(text: &str) -> Result<Config> {
        serde_json::from_str(text).map_err(|err| {
            Error::new(
                "journal_inconsistent",
                format!("stored service configuration is not readable: {err}"),
            )
        })
    }
}

/// What a service has that no package declares and a change in place never
/// touches. It is lost only with the service, so it is read where one may
/// have to be registered again.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Extras {
    /// Who may query, start, stop and change it, as SDDL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<String>,
    /// The privileges its process keeps; empty means the account's own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub privileges: Vec<String>,
    /// The `Environment` value of its key, as the registry columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<(String, String)>,
}

/// A password, given to Windows once and never written anywhere else.
#[derive(Clone)]
pub struct Password(Vec<u16>);

impl Password {
    pub fn new(text: &str) -> Password {
        Password(wide(text))
    }
}

impl Password {
    pub(super) fn as_ptr(&self) -> *const u16 {
        self.0.as_ptr()
    }

    /// The password a file holds: its text, without the byte order mark and
    /// the one line end an editor puts there. Nothing of it is in an error.
    pub fn from_file(path: &Path) -> Result<Password> {
        let bad = |why: &str| {
            Error::new(
                "service_password_file_invalid",
                format!("the password file {} {why}", path.display()),
            )
        };
        // A file on another computer would be asked for with this
        // process's own credentials.
        if !path.is_absolute() || path.to_string_lossy().starts_with(r"\\") {
            return Err(bad("must be an absolute path on this computer"));
        }
        let size = std::fs::metadata(path)
            .map_err(|err| bad(&format!("cannot be read: {err}")))?
            .len();
        if size > 4096 {
            return Err(bad("is too long to hold a password"));
        }
        let mut bytes =
            std::fs::read(path).map_err(|err| bad(&format!("cannot be read: {err}")))?;
        let password = Password::from_bytes(&bytes).map_err(bad);
        wipe(&mut bytes);
        password
    }

    fn from_bytes(bytes: &[u8]) -> std::result::Result<Password, &'static str> {
        let text = std::str::from_utf8(bytes).map_err(|_| "is not UTF-8 text")?;
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let text = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(text);
        if text.is_empty() || text.contains(['\0', '\r', '\n']) {
            return Err("must hold the password alone, on one line");
        }
        Ok(Password::new(text))
    }
}

impl std::fmt::Debug for Password {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Password")
    }
}

impl Drop for Password {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

fn wipe<T: Copy + Default>(units: &mut [T]) {
    for unit in units {
        // SAFETY: a valid, exclusive reference; volatile so that the write
        // is not optimized away.
        unsafe { ptr::write_volatile(unit, T::default()) };
    }
}

/// `LocalSystem` by any of the names Windows and people give it.
fn is_local_system(account: &str) -> bool {
    [
        "localsystem",
        r".\localsystem",
        r"nt authority\system",
        r"nt authority\localsystem",
    ]
    .contains(&account.to_ascii_lowercase().as_str())
}

fn is_builtin(account: &str) -> bool {
    is_local_system(account) || has_prefix(account, r"NT AUTHORITY\")
}

fn has_prefix(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

/// Whether an account logs on with a password somebody has to know: not a
/// built-in one, not a virtual one, and not a managed one, whose name ends
/// with a dollar sign and whose password the domain keeps.
pub fn needs_password(account: &str) -> bool {
    !(is_builtin(account) || has_prefix(account, r"NT SERVICE\") || account.ends_with('$'))
}

/// Whether an account has to be allowed to log on as a service: Windows
/// lets its own accounts and the services' virtual ones do it anyway.
pub fn needs_logon_right(account: &str) -> bool {
    !(is_builtin(account) || has_prefix(account, r"NT SERVICE\"))
}

fn require_password(config: &Config, password: Option<&Password>) -> Result<()> {
    if config.has_password() && password.is_none() {
        return Err(Error::new(
            "service_password_required",
            format!(
                "service {} is to log on as {}, whose password this run was not given",
                config.name, config.account
            ),
        ));
    }
    Ok(())
}

/// Whether two names are one account, as far as the names tell.
pub fn same_account(a: &str, b: &str) -> bool {
    let plain = |text: &str| {
        let mut text = text.to_ascii_lowercase();
        // Windows itself writes these with a space and without one.
        if is_builtin(&text) {
            text = text.replace(' ', "");
        }
        let computer = std::env::var("COMPUTERNAME").unwrap_or_default();
        match text.split_once('\\') {
            Some((domain, name))
                if !computer.is_empty() && domain.eq_ignore_ascii_case(&computer) =>
            {
                format!(r".\{name}")
            }
            _ => text,
        }
    };
    (is_local_system(a) && is_local_system(b)) || plain(a) == plain(b)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Stopped,
    StartPending,
    StopPending,
    Running,
    ContinuePending,
    PausePending,
    Paused,
}

impl State {
    fn of(code: u32) -> State {
        match code {
            SERVICE_START_PENDING => State::StartPending,
            SERVICE_STOP_PENDING => State::StopPending,
            SERVICE_RUNNING => State::Running,
            SERVICE_CONTINUE_PENDING => State::ContinuePending,
            SERVICE_PAUSE_PENDING => State::PausePending,
            SERVICE_PAUSED => State::Paused,
            _ => State::Stopped,
        }
    }

    fn is_pending(self) -> bool {
        matches!(
            self,
            State::StartPending | State::StopPending | State::ContinuePending | State::PausePending
        )
    }

    pub fn as_str(self) -> &'static str {
        match self {
            State::Stopped => "stopped",
            State::StartPending => "start_pending",
            State::StopPending => "stop_pending",
            State::Running => "running",
            State::ContinuePending => "continue_pending",
            State::PausePending => "pause_pending",
            State::Paused => "paused",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    pub state: State,
    pub process_id: u32,
    checkpoint: u32,
    exit_code: u32,
    service_exit_code: u32,
}

impl Status {
    /// How a service that did not stay up ended, for a person.
    fn failure(&self) -> String {
        match self.exit_code {
            ERROR_SUCCESS => "it stopped without reporting an error".into(),
            ERROR_SERVICE_SPECIFIC_ERROR => {
                format!(
                    "it stopped with its own exit code {}",
                    self.service_exit_code
                )
            }
            code => format!(
                "it stopped with error {code}: {}",
                std::io::Error::from_raw_os_error(code as i32)
            ),
        }
    }
}

/// Where services are: the Service Control Manager, or the test seam's file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Store {
    Manager,
    File(PathBuf),
}

impl Store {
    pub fn from_env() -> Store {
        #[cfg(any(test, feature = "test-seams"))]
        if let Some(path) = std::env::var_os(TEST_STORE_VARIABLE)
            && !path.is_empty()
        {
            return Store::File(PathBuf::from(path));
        }
        Store::Manager
    }

    /// The service's configuration; `None` when there is no such service.
    /// One that is only marked for deletion is not there any more: it takes
    /// no configuration and no start, and creating one of its name waits
    /// until it is gone.
    pub fn config(&self, name: &str) -> Result<Option<Config>> {
        match self {
            Store::Manager => match open(name, SERVICE_QUERY_CONFIG)? {
                Some(_) if is_marked_for_deletion(name) => Ok(None),
                Some(service) => service.config(name).map(Some),
                None => Ok(None),
            },
            Store::File(path) => Ok(fake::read(path)?.find(name).map(|s| s.config.clone())),
        }
    }

    /// What the service has beyond its configuration.
    pub fn extras(&self, name: &str) -> Result<Extras> {
        match self {
            Store::Manager => {
                let access = SERVICE_QUERY_CONFIG | READ_CONTROL;
                match open(name, access)? {
                    Some(service) => service.extras(name),
                    None => Ok(Extras::default()),
                }
            }
            Store::File(path) => Ok(fake::read(path)?
                .find(name)
                .map(|s| s.extras.clone())
                .unwrap_or_default()),
        }
    }

    /// Gives a service that was registered again what it had beyond its
    /// configuration.
    pub fn restore_extras(&self, name: &str, extras: &Extras) -> Result<()> {
        if *extras == Extras::default() {
            return Ok(());
        }
        match self {
            Store::Manager => {
                let access = SERVICE_CHANGE_CONFIG | WRITE_DAC;
                let Some(service) = open(name, access)? else {
                    return Err(failed("service_missing", name, "does not exist"));
                };
                service.restore_extras(name, extras)?;
                flush()
            }
            Store::File(path) => fake::change(path, |machine| {
                if let Some(service) = machine.find_mut(name) {
                    service.extras = extras.clone();
                }
                Ok(())
            }),
        }
    }

    /// Whether the account is allowed to log on as a service.
    pub fn has_logon_right(&self, account: &str) -> Result<bool> {
        match self {
            Store::Manager => super::logon::has_right(account),
            Store::File(path) => Ok(fake::read(path)?
                .logon_rights
                .iter()
                .any(|a| same_account(a, account))),
        }
    }

    pub fn set_logon_right(&self, account: &str, granted: bool) -> Result<()> {
        match self {
            Store::Manager if granted => super::logon::grant_right(account),
            Store::Manager => super::logon::revoke_right(account),
            Store::File(path) => fake::change(path, |machine| {
                machine.logon_rights.retain(|a| !same_account(a, account));
                if granted {
                    machine.logon_rights.push(account.to_string());
                }
                Ok(())
            }),
        }
    }

    /// Refuses a password Windows does not take for the account.
    pub fn check_password(&self, account: &str, password: &Password) -> Result<()> {
        match self {
            Store::Manager => super::logon::check_password(account, password),
            Store::File(path) => fake::check_password(&fake::read(path)?, account, password),
        }
    }

    /// Whether a service another depends on is not there. A name that
    /// starts with `+` is a load-order group, and one Windows will not tell
    /// about is taken to exist.
    pub fn is_missing(&self, name: &str) -> bool {
        !name.starts_with('+') && matches!(self.config(name), Ok(None))
    }

    pub fn status(&self, name: &str) -> Result<Option<Status>> {
        match self {
            Store::Manager => match open(name, SERVICE_QUERY_STATUS)? {
                Some(service) => service.status(name).map(Some),
                None => Ok(None),
            },
            Store::File(path) => Ok(fake::read(path)?.find(name).map(|s| Status {
                state: s.state,
                process_id: 0,
                checkpoint: 0,
                exit_code: 0,
                service_exit_code: 0,
            })),
        }
    }

    /// The names of the services that depend on this one and are not
    /// stopped.
    pub fn running_dependents(&self, name: &str) -> Result<Vec<String>> {
        match self {
            Store::Manager => match open(name, SERVICE_ENUMERATE_DEPENDENTS)? {
                Some(service) => service.running_dependents(name),
                None => Ok(Vec::new()),
            },
            Store::File(path) => Ok(fake::read(path)?
                .services
                .iter()
                .filter(|s| {
                    s.state != State::Stopped
                        && s.config
                            .depends_on
                            .iter()
                            .any(|d| d.eq_ignore_ascii_case(name))
                })
                .map(|s| s.config.name.clone())
                .collect()),
        }
    }

    /// Whether a service of this name was deleted and is not gone yet.
    pub fn is_going(&self, name: &str) -> bool {
        matches!(self, Store::Manager) && is_marked_for_deletion(name)
    }

    /// Registers a service. A name that is still marked for deletion is
    /// waited for; a failure after the registration takes it back.
    pub fn create(&self, config: &Config, password: Option<&Password>) -> Result<()> {
        require_password(config, password)?;
        match self {
            Store::Manager => {
                let service = create(config, password)?;
                let configured = service.write_extras(None, config);
                if let Err(err) = configured {
                    // SAFETY: the service just created, by its open handle.
                    unsafe { DeleteService(service.0) };
                    return Err(err);
                }
                flush()
            }
            Store::File(path) => fake::change(path, |machine| {
                if machine.find(&config.name).is_some() {
                    return Err(failed("service_error", &config.name, "already exists"));
                }
                machine.history.push(format!("create {}", config.name));
                machine.services.push(fake::Service {
                    config: config.clone(),
                    state: State::Stopped,
                    extras: Extras::default(),
                });
                Ok(())
            }),
        }
    }

    /// Writes `target` over what the service holds now, touching only what
    /// differs: an account somebody gave the service keeps its password as
    /// long as the account stays. `password` is the one of an account the
    /// service does not have yet, or a new one of the account it has.
    pub fn update(&self, target: &Config, password: Option<&Password>) -> Result<()> {
        let Some(current) = self.config(&target.name)? else {
            return Err(failed("service_missing", &target.name, "does not exist"));
        };
        if current == *target && password.is_none() {
            return Ok(());
        }
        if !same_account(&current.account, &target.account) {
            require_password(target, password)?;
        }
        match self {
            Store::Manager => {
                let access = SERVICE_CHANGE_CONFIG | SERVICE_QUERY_CONFIG | SERVICE_START;
                let Some(service) = open(&target.name, access)? else {
                    return Err(failed("service_missing", &target.name, "does not exist"));
                };
                service.write(&current, target, password)?;
                service.write_extras(Some(&current), target)?;
                flush()
            }
            Store::File(path) => fake::change(path, |machine| {
                if let Some(service) = machine.find_mut(&target.name) {
                    service.config = target.clone();
                }
                machine.history.push(format!(
                    "configure {} {}",
                    target.name,
                    target.start.as_str()
                ));
                Ok(())
            }),
        }
    }

    /// Deletes the service. `false` when Windows only marked it: something
    /// still holds a handle to it, and it goes when that is closed.
    pub fn delete(&self, name: &str) -> Result<bool> {
        match self {
            Store::Manager => {
                let Some(service) = open(name, SERVICE_DELETE)? else {
                    return Ok(true);
                };
                // SAFETY: an open service handle.
                if unsafe { DeleteService(service.0) } == 0 {
                    let code = unsafe { GetLastError() };
                    if code != ERROR_SERVICE_MARKED_FOR_DELETE {
                        return Err(windows("delete", name, code));
                    }
                }
                drop(service);
                flush()?;
                let deadline = Instant::now() + Duration::from_secs(5);
                while open(name, SERVICE_QUERY_STATUS)?.is_some() {
                    if Instant::now() >= deadline {
                        return Ok(false);
                    }
                    std::thread::sleep(POLL);
                }
                Ok(true)
            }
            Store::File(path) => fake::change(path, |machine| {
                let before = machine.services.len();
                machine
                    .services
                    .retain(|s| !s.config.name.eq_ignore_ascii_case(name));
                if machine.services.len() != before {
                    machine.history.push(format!("delete {name}"));
                }
                Ok(true)
            }),
        }
    }

    /// Stops the service and waits until it has stopped, for as long as it
    /// reports progress and `timeout` beyond its last. A service that is
    /// starting is let finish first: it accepts no stop before that. The
    /// request is made once; a service that takes longer to acknowledge it
    /// than the manager waits is stopping all the same.
    pub fn stop(&self, name: &str, timeout: Duration) -> Result<()> {
        if let Store::File(path) = self {
            return fake::change(path, |machine| {
                if let Some(service) = machine.find_mut(name)
                    && service.state != State::Stopped
                {
                    service.state = State::Stopped;
                    machine.history.push(format!("stop {name}"));
                }
                Ok(())
            });
        }
        let access = SERVICE_STOP | SERVICE_QUERY_STATUS;
        let Some(service) = open(name, access)? else {
            return Ok(());
        };
        let mut progress = Progress::new(timeout);
        let mut asked = false;
        loop {
            let status = service.status(name)?;
            if status.state == State::Stopped {
                return Ok(());
            }
            if !asked && !status.state.is_pending() {
                match service.request_stop() {
                    ERROR_SUCCESS | ERROR_SERVICE_REQUEST_TIMEOUT => asked = true,
                    ERROR_SERVICE_CANNOT_ACCEPT_CTRL => {}
                    ERROR_SERVICE_NOT_ACTIVE => return Ok(()),
                    ERROR_DEPENDENT_SERVICES_RUNNING => {
                        return Err(failed(
                            "service_dependents_running",
                            name,
                            &format!(
                                "cannot stop while services that depend on it run: {}",
                                self.running_dependents(name)?.join(", ")
                            ),
                        ));
                    }
                    code => return Err(windows("stop", name, code)),
                }
            }
            if progress.is_over(&status) {
                return Err(failed(
                    "service_stop_timeout",
                    name,
                    &format!(
                        "did not stop within {} seconds (it is {})",
                        timeout.as_secs(),
                        status.state.as_str()
                    ),
                ));
            }
            std::thread::sleep(POLL);
        }
    }

    /// Starts the service and waits until it runs, for as long as it reports
    /// progress and `timeout` beyond its last. `cancelled` is asked between
    /// polls.
    pub fn start(&self, name: &str, timeout: Duration, cancelled: &dyn Fn() -> bool) -> Result<()> {
        if let Store::File(path) = self {
            return fake::start(path, name);
        }
        let access = SERVICE_START | SERVICE_QUERY_STATUS;
        let Some(service) = open(name, access)? else {
            return Err(failed("service_missing", name, "does not exist"));
        };
        let mut progress = Progress::new(timeout);
        let mut requested = false;
        loop {
            let status = service.status(name)?;
            match status.state {
                State::Running | State::Paused => return Ok(()),
                State::Stopped if requested => {
                    return Err(failed(
                        "service_start_failed",
                        name,
                        &format!("did not start: {}", status.failure()),
                    ));
                }
                State::Stopped => {
                    // SAFETY: an open service handle and no arguments.
                    if unsafe { StartServiceW(service.0, 0, ptr::null()) } == 0 {
                        let code = unsafe { GetLastError() };
                        if code != ERROR_SERVICE_ALREADY_RUNNING {
                            return Err(Error::new(
                                "service_start_failed",
                                windows("start", name, code).message,
                            ));
                        }
                    }
                    requested = true;
                    continue;
                }
                _ => {}
            }
            if cancelled() {
                return Err(Error::new(
                    "cancelled",
                    format!("the run was cancelled while service {name} was starting"),
                ));
            }
            if progress.is_over(&status) {
                return Err(failed(
                    "service_start_failed",
                    name,
                    &format!(
                        "did not start within {} seconds (it is {})",
                        timeout.as_secs(),
                        status.state.as_str()
                    ),
                ));
            }
            std::thread::sleep(POLL);
        }
    }

    /// Waits for a pending state to end, and returns the state then.
    pub fn settle(&self, name: &str, timeout: Duration) -> Result<Option<State>> {
        let mut progress = Progress::new(timeout);
        loop {
            let Some(status) = self.status(name)? else {
                return Ok(None);
            };
            if !status.state.is_pending() || progress.is_over(&status) {
                return Ok(Some(status.state));
            }
            std::thread::sleep(POLL);
        }
    }
}

/// A deadline that moves whenever the service reports that it got further.
struct Progress {
    timeout: Duration,
    deadline: Instant,
    last: Option<(State, u32)>,
}

impl Progress {
    fn new(timeout: Duration) -> Progress {
        Progress {
            timeout,
            deadline: Instant::now() + timeout,
            last: None,
        }
    }

    fn is_over(&mut self, status: &Status) -> bool {
        let seen = Some((status.state, status.checkpoint));
        if self.last != seen {
            self.last = seen;
            self.deadline = Instant::now() + self.timeout;
        }
        Instant::now() >= self.deadline
    }
}

/// The service's own SID is in its process's token, enabled: files can be
/// granted to `NT SERVICE\\<name>` whatever account it runs as.
pub const SID_UNRESTRICTED: u32 = SERVICE_SID_TYPE_UNRESTRICTED;

const SERVICE_DELETE: u32 = 0x0001_0000;
const READ_CONTROL: u32 = 0x0002_0000;
const WRITE_DAC: u32 = 0x0004_0000;

fn failed(code: &'static str, name: &str, what: &str) -> Error {
    Error::new(code, format!("service {name} {what}"))
}

fn windows(what: &str, name: &str, code: u32) -> Error {
    Error::new(
        "service_error",
        format!(
            "cannot {what} service {name}: {}",
            std::io::Error::from_raw_os_error(code as i32)
        ),
    )
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// # Safety
/// `text` is null or points at a NUL-terminated string.
unsafe fn read_wide(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut length = 0;
    unsafe {
        while *text.add(length) != 0 {
            length += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
    }
}

/// # Safety
/// `list` is null or points at a list of NUL-terminated strings that an
/// empty one ends.
unsafe fn read_wide_list(mut list: *const u16) -> Vec<String> {
    let mut out = Vec::new();
    if list.is_null() {
        return out;
    }
    loop {
        let item = unsafe { read_wide(list) };
        if item.is_empty() {
            return out;
        }
        list = unsafe { list.add(item.encode_utf16().count() + 1) };
        out.push(item);
    }
}

/// The dependency list as the manager takes it.
fn wide_list(items: &[String]) -> Vec<u16> {
    let mut out: Vec<u16> = items.iter().flat_map(|item| wide(item)).collect();
    if items.is_empty() {
        out.push(0);
    }
    out.push(0);
    out
}

struct Handle(SC_HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle this value owns.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn manager(access: u32) -> Result<Handle> {
    // SAFETY: the local machine's active database.
    let handle = unsafe { OpenSCManagerW(ptr::null(), ptr::null(), access) };
    if handle.is_null() {
        return Err(Error::new(
            "service_error",
            format!(
                "the Service Control Manager cannot be opened: {}",
                std::io::Error::last_os_error()
            ),
        ));
    }
    Ok(Handle(handle))
}

/// The service, or `None` when there is none of that name.
fn open(name: &str, access: u32) -> Result<Option<Handle>> {
    let manager = manager(SC_MANAGER_CONNECT)?;
    // SAFETY: an open manager handle and a NUL-terminated name.
    let handle = unsafe { OpenServiceW(manager.0, wide(name).as_ptr(), access) };
    if handle.is_null() {
        return match unsafe { GetLastError() } {
            ERROR_SERVICE_DOES_NOT_EXIST => Ok(None),
            code => Err(windows("open", name, code)),
        };
    }
    Ok(Some(Handle(handle)))
}

/// Whether the service was deleted and only a handle somebody still has
/// keeps it: the manager writes that into the service's key.
fn is_marked_for_deletion(name: &str) -> bool {
    let subkey = wide(&format!(r"SYSTEM\CurrentControlSet\Services\{name}"));
    let mut flag = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: NUL-terminated names and a DWORD to fill, whose size is given.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            wide("DeleteFlag").as_ptr(),
            RRF_RT_REG_DWORD,
            ptr::null_mut(),
            (&raw mut flag).cast(),
            &mut size,
        )
    };
    status == ERROR_SUCCESS && flag != 0
}

/// Lets this process write a recovery that restarts the computer, which an
/// administrator may have given the service: the manager takes one only from
/// a caller with that privilege in effect.
fn enable_shutdown_privilege(name: &str) -> Result<()> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: the current process's pseudo-handle, a token handle to fill and
    // close, and a privilege set of one.
    let code = unsafe {
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token) == 0 {
            GetLastError()
        } else {
            let mut privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: std::mem::zeroed(),
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let found = LookupPrivilegeValueW(
                ptr::null(),
                SE_SHUTDOWN_NAME,
                &mut privileges.Privileges[0].Luid,
            );
            let adjusted = found != 0
                && AdjustTokenPrivileges(
                    token,
                    0,
                    &privileges,
                    0,
                    ptr::null_mut(),
                    ptr::null_mut(),
                ) != 0;
            // An adjustment that did nothing is a success that says so.
            let code = GetLastError();
            windows_sys::Win32::Foundation::CloseHandle(token);
            if adjusted && code != ERROR_NOT_ALL_ASSIGNED {
                ERROR_SUCCESS
            } else {
                code
            }
        }
    };
    if code != ERROR_SUCCESS {
        return Err(windows("configure the recovery of", name, code));
    }
    Ok(())
}

fn create(config: &Config, password: Option<&Password>) -> Result<Handle> {
    let manager = manager(SC_MANAGER_CONNECT | SC_MANAGER_CREATE_SERVICE)?;
    let name = wide(&config.name);
    let display = wide(&config.display_name);
    let command = wide(&config.command_line);
    let dependencies = wide_list(&config.depends_on);
    let account = wide(&config.account);
    let deadline = Instant::now() + DELETE_PENDING_WAIT;
    loop {
        // SAFETY: an open manager handle; every string NUL-terminated and
        // alive for the call.
        let handle = unsafe {
            CreateServiceW(
                manager.0,
                name.as_ptr(),
                display.as_ptr(),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                config.start.code(),
                SERVICE_ERROR_NORMAL,
                command.as_ptr(),
                ptr::null(),
                ptr::null_mut(),
                dependencies.as_ptr(),
                account.as_ptr(),
                password.map_or(ptr::null(), |p| p.0.as_ptr()),
            )
        };
        if !handle.is_null() {
            return Ok(Handle(handle));
        }
        match unsafe { GetLastError() } {
            ERROR_SERVICE_MARKED_FOR_DELETE if Instant::now() < deadline => {
                std::thread::sleep(POLL * 5);
            }
            ERROR_SERVICE_MARKED_FOR_DELETE => {
                return Err(failed(
                    "service_delete_pending",
                    &config.name,
                    "was deleted, and a program still holds it open; close the Services \
                     console and any other tool that shows services, and run again",
                ));
            }
            code => return Err(windows("create", &config.name, code)),
        }
    }
}

impl Handle {
    fn status(&self, name: &str) -> Result<Status> {
        let mut info: SERVICE_STATUS_PROCESS = unsafe { std::mem::zeroed() };
        let mut needed = 0;
        // SAFETY: the buffer is the structure the level fills.
        let ok = unsafe {
            QueryServiceStatusEx(
                self.0,
                SC_STATUS_PROCESS_INFO,
                (&raw mut info).cast(),
                size_of::<SERVICE_STATUS_PROCESS>() as u32,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(windows("read the state of", name, unsafe {
                GetLastError()
            }));
        }
        Ok(Status {
            state: State::of(info.dwCurrentState),
            process_id: info.dwProcessId,
            checkpoint: info.dwCheckPoint,
            exit_code: info.dwWin32ExitCode,
            service_exit_code: info.dwServiceSpecificExitCode,
        })
    }

    fn request_stop(&self) -> u32 {
        let mut status: SERVICE_STATUS = unsafe { std::mem::zeroed() };
        // SAFETY: an open service handle and a status to fill.
        if unsafe { ControlService(self.0, SERVICE_CONTROL_STOP, &mut status) } != 0 {
            ERROR_SUCCESS
        } else {
            unsafe { GetLastError() }
        }
    }

    /// A buffer, aligned for the structures in it, that a query fills after
    /// saying how large it must be.
    fn query(&self, name: &str, call: impl Fn(*mut u8, u32, *mut u32) -> i32) -> Result<Vec<u64>> {
        let mut needed = 0u32;
        let mut buffer: Vec<u64> = Vec::new();
        for _ in 0..4 {
            let size = (buffer.len() * 8) as u32;
            if call(buffer.as_mut_ptr().cast(), size, &mut needed) != 0 {
                return Ok(buffer);
            }
            let code = unsafe { GetLastError() };
            if code != ERROR_INSUFFICIENT_BUFFER {
                return Err(windows("read the configuration of", name, code));
            }
            buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
        }
        Err(windows(
            "read the configuration of",
            name,
            ERROR_INSUFFICIENT_BUFFER,
        ))
    }

    fn level(&self, name: &str, level: SERVICE_CONFIG) -> Result<Vec<u64>> {
        // SAFETY: the buffer is as large as it says.
        self.query(name, |buffer, size, needed| unsafe {
            QueryServiceConfig2W(self.0, level, buffer, size, needed)
        })
    }

    fn config(&self, name: &str) -> Result<Config> {
        // SAFETY: each buffer below is aligned, was filled by the manager
        // with the structure read from it, and holds the strings that
        // structure points at for as long as it lives.
        let main = self.query(name, |buffer, size, needed| unsafe {
            QueryServiceConfigW(self.0, buffer.cast(), size, needed)
        })?;
        let main_info = unsafe { &*main.as_ptr().cast::<QUERY_SERVICE_CONFIGW>() };
        let description = self.level(name, SERVICE_CONFIG_DESCRIPTION)?;
        let description = unsafe { &*description.as_ptr().cast::<SERVICE_DESCRIPTIONW>() }
            .lpDescription
            .cast_const();
        let failure = self.level(name, SERVICE_CONFIG_FAILURE_ACTIONS)?;
        let failure_info = unsafe { &*failure.as_ptr().cast::<SERVICE_FAILURE_ACTIONSW>() };
        let actions = if failure_info.lpsaActions.is_null() {
            &[]
        } else {
            unsafe {
                std::slice::from_raw_parts(failure_info.lpsaActions, failure_info.cActions as usize)
            }
        };
        let flag = self.level(name, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG)?;
        let flag = unsafe { &*flag.as_ptr().cast::<SERVICE_FAILURE_ACTIONS_FLAG>() };
        let delayed = self.level(name, SERVICE_CONFIG_DELAYED_AUTO_START_INFO)?;
        let delayed = unsafe { &*delayed.as_ptr().cast::<SERVICE_DELAYED_AUTO_START_INFO>() };
        let sid = self.level(name, SERVICE_CONFIG_SERVICE_SID_INFO)?;
        let sid = unsafe { &*sid.as_ptr().cast::<SERVICE_SID_INFO>() };
        let preshutdown = self.level(name, SERVICE_CONFIG_PRESHUTDOWN_INFO)?;
        let preshutdown = unsafe { &*preshutdown.as_ptr().cast::<SERVICE_PRESHUTDOWN_INFO>() };
        Ok(Config {
            name: name.to_string(),
            display_name: unsafe { read_wide(main_info.lpDisplayName) },
            description: unsafe { read_wide(description) },
            command_line: unsafe { read_wide(main_info.lpBinaryPathName) },
            account: unsafe { read_wide(main_info.lpServiceStartName) },
            start: match main_info.dwStartType {
                SERVICE_DEMAND_START => StartType::Manual,
                SERVICE_DISABLED => StartType::Disabled,
                _ if delayed.fDelayedAutostart != 0 => StartType::Delayed,
                _ => StartType::Automatic,
            },
            depends_on: unsafe { read_wide_list(main_info.lpDependencies) },
            recovery: Recovery {
                reset_seconds: failure_info.dwResetPeriod,
                reboot_message: unsafe { read_wide(failure_info.lpRebootMsg) },
                command: unsafe { read_wide(failure_info.lpCommand) },
                actions: actions
                    .iter()
                    .map(|action| FailureAction {
                        kind: action.Type,
                        delay_ms: action.Delay,
                    })
                    .collect(),
                on_error_exit: flag.fFailureActionsOnNonCrashFailures != 0,
            },
            preshutdown_ms: preshutdown.dwPreshutdownTimeout,
            sid_type: sid.dwServiceSidType,
        })
    }

    fn extras(&self, name: &str) -> Result<Extras> {
        let descriptor = self.query(name, |buffer, size, needed| unsafe {
            QueryServiceObjectSecurity(
                self.0,
                DACL_SECURITY_INFORMATION,
                buffer.cast(),
                size,
                needed,
            )
        })?;
        let access = super::acl::dacl_text(descriptor.as_ptr().cast_mut().cast())
            .map_err(|code| windows("read the access list of", name, code))?;
        let privileges = self.level(name, SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO)?;
        // SAFETY: filled by the manager with this structure and the list it
        // points at.
        let privileges = unsafe {
            read_wide_list(
                (*privileges
                    .as_ptr()
                    .cast::<SERVICE_REQUIRED_PRIVILEGES_INFOW>())
                .pmszRequiredPrivileges,
            )
        };
        let environment = registry::read_value(&Roots::real(), &service_key(name), "Environment")?
            .map(|data| (data.kind_name(), data.text()));
        Ok(Extras {
            access: Some(access),
            privileges,
            environment,
        })
    }

    fn restore_extras(&self, name: &str, extras: &Extras) -> Result<()> {
        if !extras.privileges.is_empty() {
            let mut list = wide_list(&extras.privileges);
            let info = SERVICE_REQUIRED_PRIVILEGES_INFOW {
                pmszRequiredPrivileges: list.as_mut_ptr(),
            };
            self.set_level(name, SERVICE_CONFIG_REQUIRED_PRIVILEGES_INFO, &info)?;
        }
        if let Some((kind, text)) = &extras.environment {
            let data = Data::from_columns(kind, text)?;
            registry::write_value(&Roots::real(), &service_key(name), "Environment", &data)?;
        }
        if let Some(access) = &extras.access {
            let set = super::acl::with_descriptor(access, |descriptor| {
                // SAFETY: an open service handle and a descriptor that lives
                // for the call.
                match unsafe {
                    SetServiceObjectSecurity(self.0, DACL_SECURITY_INFORMATION, descriptor)
                } {
                    0 => unsafe { GetLastError() },
                    _ => ERROR_SUCCESS,
                }
            });
            if set != ERROR_SUCCESS {
                return Err(windows("restore the access list of", name, set));
            }
        }
        Ok(())
    }

    fn running_dependents(&self, name: &str) -> Result<Vec<String>> {
        let mut needed = 0u32;
        let mut count = 0u32;
        let mut buffer: Vec<u64> = Vec::new();
        for _ in 0..4 {
            // SAFETY: the buffer is as large as it says, and aligned.
            let ok = unsafe {
                EnumDependentServicesW(
                    self.0,
                    SERVICE_ACTIVE,
                    buffer.as_mut_ptr().cast(),
                    (buffer.len() * 8) as u32,
                    &mut needed,
                    &mut count,
                )
            };
            if ok != 0 {
                if count == 0 {
                    return Ok(Vec::new());
                }
                // SAFETY: the manager filled `count` entries, whose strings
                // are in the same buffer.
                let entries = unsafe {
                    std::slice::from_raw_parts(
                        buffer.as_ptr().cast::<ENUM_SERVICE_STATUSW>(),
                        count as usize,
                    )
                };
                return Ok(entries
                    .iter()
                    .map(|entry| unsafe { read_wide(entry.lpServiceName) })
                    .collect());
            }
            let code = unsafe { GetLastError() };
            if code != ERROR_MORE_DATA {
                return Err(windows("list the dependents of", name, code));
            }
            buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
        }
        Err(windows("list the dependents of", name, ERROR_MORE_DATA))
    }

    /// The part of a configuration `ChangeServiceConfigW` writes. The
    /// delayed flag belongs to an automatic service only, so it is cleared
    /// before the start type leaves automatic.
    fn write(&self, current: &Config, target: &Config, password: Option<&Password>) -> Result<()> {
        if current.start == StartType::Delayed && target.start != StartType::Delayed {
            self.set_delayed(&target.name, false)?;
        }
        let changed = |differs: bool, text: &str| differs.then(|| wide(text));
        let command = changed(
            current.command_line != target.command_line,
            &target.command_line,
        );
        let display = changed(
            current.display_name != target.display_name,
            &target.display_name,
        );
        // A password is written only together with its account.
        let account_differs =
            password.is_some() || !same_account(&current.account, &target.account);
        let account = changed(account_differs, &target.account);
        // An account that has no password of its own is given an empty one,
        // which a virtual or managed account does not take.
        let empty = (account_differs && is_builtin(&target.account)).then(|| wide(""));
        let dependencies =
            (current.depends_on != target.depends_on).then(|| wide_list(&target.depends_on));
        let start = if current.start.code() == target.start.code() {
            SERVICE_NO_CHANGE
        } else {
            target.start.code()
        };
        let pointer = |text: &Option<Vec<u16>>| text.as_ref().map_or(ptr::null(), |t| t.as_ptr());
        // SAFETY: an open service handle; every string NUL-terminated, or
        // null for no change.
        let ok = unsafe {
            ChangeServiceConfigW(
                self.0,
                SERVICE_NO_CHANGE,
                start,
                SERVICE_NO_CHANGE,
                pointer(&command),
                ptr::null(),
                ptr::null_mut(),
                pointer(&dependencies),
                pointer(&account),
                password.map_or(pointer(&empty), |p| p.0.as_ptr()),
                pointer(&display),
            )
        };
        if ok == 0 {
            return Err(windows("configure", &target.name, unsafe {
                GetLastError()
            }));
        }
        Ok(())
    }

    /// The rest of a configuration, each part only where it differs from
    /// `current`; `None` is a service just created.
    fn write_extras(&self, current: Option<&Config>, target: &Config) -> Result<()> {
        let name = &target.name;
        if current.is_none_or(|c| c.description != target.description) {
            let mut text = wide(&target.description);
            let info = SERVICE_DESCRIPTIONW {
                lpDescription: text.as_mut_ptr(),
            };
            self.set_level(name, SERVICE_CONFIG_DESCRIPTION, &info)?;
        }
        if current.is_none_or(|c| c.recovery != target.recovery) {
            let restarts = |action: &FailureAction| action.kind == SC_ACTION_REBOOT;
            if target.recovery.actions.iter().any(restarts) {
                enable_shutdown_privilege(name)?;
            }
            let mut message = wide(&target.recovery.reboot_message);
            let mut command = wide(&target.recovery.command);
            let mut actions: Vec<SC_ACTION> = target
                .recovery
                .actions
                .iter()
                .map(|action| SC_ACTION {
                    Type: action.kind,
                    Delay: action.delay_ms,
                })
                .collect();
            // No actions with a null array means "no change"; none with an
            // array means "remove them".
            let count = actions.len() as u32;
            if actions.is_empty() {
                actions.push(SC_ACTION {
                    Type: SC_ACTION_NONE,
                    Delay: 0,
                });
            }
            let info = SERVICE_FAILURE_ACTIONSW {
                dwResetPeriod: target.recovery.reset_seconds,
                lpRebootMsg: message.as_mut_ptr(),
                lpCommand: command.as_mut_ptr(),
                cActions: count,
                lpsaActions: actions.as_mut_ptr(),
            };
            self.set_level(name, SERVICE_CONFIG_FAILURE_ACTIONS, &info)?;
            let flag = SERVICE_FAILURE_ACTIONS_FLAG {
                fFailureActionsOnNonCrashFailures: target.recovery.on_error_exit as i32,
            };
            self.set_level(name, SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, &flag)?;
        }
        if current.is_none_or(|c| c.sid_type != target.sid_type) {
            let info = SERVICE_SID_INFO {
                dwServiceSidType: target.sid_type,
            };
            self.set_level(name, SERVICE_CONFIG_SERVICE_SID_INFO, &info)?;
        }
        // None said is Windows's own, which a new service has already.
        if target.preshutdown_ms != 0
            && current.is_none_or(|c| c.preshutdown_ms != target.preshutdown_ms)
        {
            let info = SERVICE_PRESHUTDOWN_INFO {
                dwPreshutdownTimeout: target.preshutdown_ms,
            };
            self.set_level(name, SERVICE_CONFIG_PRESHUTDOWN_INFO, &info)?;
        }
        if target.start == StartType::Delayed
            && current.is_none_or(|c| c.start != StartType::Delayed)
        {
            self.set_delayed(name, true)?;
        }
        Ok(())
    }

    fn set_delayed(&self, name: &str, delayed: bool) -> Result<()> {
        let info = SERVICE_DELAYED_AUTO_START_INFO {
            fDelayedAutostart: delayed as i32,
        };
        self.set_level(name, SERVICE_CONFIG_DELAYED_AUTO_START_INFO, &info)
    }

    fn set_level<T>(&self, name: &str, level: SERVICE_CONFIG, info: &T) -> Result<()> {
        // SAFETY: an open service handle and the structure the level takes.
        if unsafe { ChangeServiceConfig2W(self.0, level, ptr::from_ref(info).cast()) } == 0 {
            return Err(windows("configure", name, unsafe { GetLastError() }));
        }
        Ok(())
    }
}

/// The key the manager keeps the service in.
fn service_key(name: &str) -> KeyPath {
    KeyPath::new(
        Hive::LocalMachine,
        format!(r"SYSTEM\CurrentControlSet\Services\{name}"),
    )
}

/// Writes the `SYSTEM` hive to the disk (see the module's head).
fn flush() -> Result<()> {
    let mut key: HKEY = ptr::null_mut();
    let subkey = wide(r"SYSTEM\CurrentControlSet\Services");
    // SAFETY: a predefined key, a NUL-terminated name and a handle to fill,
    // closed below.
    let status = unsafe {
        let opened = RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            subkey.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut key,
        );
        if opened == ERROR_SUCCESS {
            let flushed = RegFlushKey(key);
            RegCloseKey(key);
            flushed
        } else {
            opened
        }
    };
    if status != ERROR_SUCCESS {
        return Err(Error::new(
            "service_error",
            format!(
                "cannot flush the services' configuration: {}",
                std::io::Error::from_raw_os_error(status as i32)
            ),
        ));
    }
    Ok(())
}

/// A service's command line as its program — variables expanded, the
/// object manager's prefix gone — and the text after it, as it stands. The
/// program is the quoted first token, or — for a line without quotes —
/// `expected` when the line starts with it, else everything up to the first
/// space.
fn split_command_line<'a>(command_line: &'a str, expected: &Path) -> (PathBuf, &'a str) {
    let program = |text: &str| {
        let text = super::env::expand(text);
        PathBuf::from(text.strip_prefix(r"\??\").unwrap_or(&text))
    };
    let line = command_line.trim_start();
    if let Some(rest) = line.strip_prefix('"') {
        let (first, rest) = rest.split_once('"').unwrap_or((rest, ""));
        return (program(first), rest.trim());
    }
    let ends = || line.match_indices(' ').map(|(at, _)| at);
    let end = ends()
        .chain([line.len()])
        .find(|end| {
            program(&line[..*end])
                .as_os_str()
                .eq_ignore_ascii_case(expected)
        })
        .or_else(|| ends().next())
        .unwrap_or(line.len());
    (program(&line[..end]), line[end..].trim())
}

/// The program a service's command line runs.
pub fn program_of(command_line: &str, expected: &Path) -> PathBuf {
    split_command_line(command_line, expected).0
}

/// The program of a command line nobody quoted, told the way Windows tells
/// it: the shortest beginning of the line that is a file.
pub fn program_on_disk(command_line: &str) -> Option<PathBuf> {
    let line = command_line.trim();
    line.match_indices(' ')
        .map(|(at, _)| at)
        .chain([line.len()])
        .map(|end| PathBuf::from(super::env::expand(&line[..end])))
        .find(|path| path.is_file())
}

/// The part of a command line after its program.
pub fn arguments_of(command_line: &str, expected: &Path) -> String {
    split_command_line(command_line, expected).1.to_string()
}

/// Whether two paths name one file: the same path once Windows has resolved
/// short names and links, or — where either is not there to resolve — the
/// same text but for case.
pub fn same_program(a: &Path, b: &Path) -> bool {
    if a.as_os_str().eq_ignore_ascii_case(b) {
        return true;
    }
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// The seam's stand-in for the Service Control Manager.
mod fake {
    use super::*;

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    pub struct Machine {
        pub services: Vec<Service>,
        /// A service whose program holds this text stops as it starts, as a
        /// broken version of it would.
        #[serde(default)]
        pub start_fails_for: Option<String>,
        /// The accounts that may log on as a service, and the passwords of
        /// those that have one.
        #[serde(default)]
        pub logon_rights: Vec<String>,
        #[serde(default)]
        pub passwords: std::collections::BTreeMap<String, String>,
        /// What was done, in order.
        #[serde(default)]
        pub history: Vec<String>,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct Service {
        pub config: Config,
        pub state: State,
        #[serde(default, skip_serializing_if = "is_default")]
        pub extras: Extras,
    }

    fn is_default(extras: &Extras) -> bool {
        *extras == Extras::default()
    }

    /// Refuses the password a test gave the account another one of.
    pub fn check_password(machine: &Machine, account: &str, password: &Password) -> Result<()> {
        match machine.passwords.get(account) {
            Some(expected) if wide(expected) != password.0 => Err(Error::new(
                "service_account_refused",
                format!("the account {account} has another password"),
            )),
            _ => Ok(()),
        }
    }

    impl Machine {
        pub fn find(&self, name: &str) -> Option<&Service> {
            self.services
                .iter()
                .find(|s| s.config.name.eq_ignore_ascii_case(name))
        }

        pub fn find_mut(&mut self, name: &str) -> Option<&mut Service> {
            self.services
                .iter_mut()
                .find(|s| s.config.name.eq_ignore_ascii_case(name))
        }
    }

    pub fn read(path: &Path) -> Result<Machine> {
        if !path.exists() {
            return Ok(Machine::default());
        }
        serde_json::from_str(&std::fs::read_to_string(path)?).map_err(|err| {
            Error::new(
                "service_error",
                format!(
                    "the service test store {} is not readable: {err}",
                    path.display()
                ),
            )
        })
    }

    pub fn change<T>(path: &Path, change: impl FnOnce(&mut Machine) -> Result<T>) -> Result<T> {
        let mut machine = read(path)?;
        let out = change(&mut machine)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(
            path,
            serde_json::to_string_pretty(&machine).unwrap_or_default(),
        )?;
        Ok(out)
    }

    pub fn start(path: &Path, name: &str) -> Result<()> {
        let started = change(path, |machine| {
            let broken = machine.start_fails_for.clone();
            let Some(service) = machine.find_mut(name) else {
                return Err(failed("service_missing", name, "does not exist"));
            };
            if service.state == State::Running {
                return Ok(true);
            }
            let program = program_of(&service.config.command_line, Path::new(""));
            let bytes = std::fs::read(&program).unwrap_or_default();
            let fails = service.config.start == StartType::Disabled
                || bytes.is_empty()
                || broken
                    .is_some_and(|text| bytes.windows(text.len()).any(|w| w == text.as_bytes()));
            if !fails {
                service.state = State::Running;
            }
            machine.history.push(format!(
                "{} {name}",
                if fails { "start-failed" } else { "start" }
            ));
            Ok(!fails)
        })?;
        if started {
            Ok(())
        } else {
            Err(failed("service_start_failed", name, "did not start"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn sample(name: &str, program: &Path) -> Config {
        Config {
            name: name.into(),
            display_name: "Sample".into(),
            description: "A sample".into(),
            command_line: format!("\"{}\" run", program.display()),
            account: format!(r"NT SERVICE\{name}"),
            start: StartType::Automatic,
            depends_on: vec!["Tcpip".into()],
            recovery: Recovery {
                reset_seconds: 86400,
                actions: vec![FailureAction {
                    kind: SC_ACTION_RESTART,
                    delay_ms: 10_000,
                }],
                ..Recovery::none()
            },
            preshutdown_ms: 180_000,
            sid_type: SERVICE_SID_TYPE_UNRESTRICTED,
        }
    }

    #[test]
    fn a_command_line_gives_its_program_and_arguments() {
        let program = Path::new(r"C:\Program Files\App\app.exe");
        for (line, arguments) in [
            (
                r#""C:\Program Files\App\app.exe" start "C:\Data dir""#,
                r#"start "C:\Data dir""#,
            ),
            (r"c:\program files\app\APP.EXE start x", "start x"),
            (r"C:\Program Files\App\app.exe", ""),
            (r"\??\C:\Program Files\App\app.exe run", "run"),
            (
                r#""%ProgramFiles%\App\app.exe" --data %ProgramData%\App"#,
                r"--data %ProgramData%\App",
            ),
            (r"%ProgramFiles%\App\app.exe run", "run"),
        ] {
            assert!(same_program(&program_of(line, program), program), "{line}");
            assert_eq!(arguments_of(line, program), arguments, "{line}");
        }
        for line in [
            r"C:\Program Files\App\app.exe2 start",
            r#""C:\Other\app.exe" start"#,
            "",
        ] {
            assert!(!same_program(&program_of(line, program), program), "{line}");
        }
    }

    #[test]
    fn accounts_are_told_apart_by_what_they_log_on_with() {
        for account in [
            "LocalSystem",
            r"NT AUTHORITY\LocalService",
            r"nt authority\networkservice",
            r"NT SERVICE\App",
            r"CONTOSO\svc-app$",
        ] {
            assert!(!needs_password(account), "{account}");
        }
        for account in [r".\operator", r"CONTOSO\svc", "svc@contoso.com"] {
            assert!(needs_password(account), "{account}");
        }
        assert!(same_account("localsystem", r"NT AUTHORITY\SYSTEM"));
        assert!(same_account(
            r"NT AUTHORITY\Local Service",
            r"nt authority\localservice"
        ));
        assert!(!same_account(r".\operator", r"CONTOSO\operator"));
        let computer = std::env::var("COMPUTERNAME").unwrap();
        assert!(same_account(
            r".\operator",
            &format!(r"{computer}\Operator")
        ));
        assert_eq!(format!("{:?}", Password::new("secret")), "Password");
    }

    #[test]
    fn a_password_file_holds_one_line_and_its_errors_none_of_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.txt");
        for (content, password) in [
            (&b"pass word\r\n"[..], "pass word"),
            (b"\xEF\xBB\xBFpass\n", "pass"),
            (b" pass ", " pass "),
        ] {
            std::fs::write(&path, content).unwrap();
            assert_eq!(Password::from_file(&path).unwrap().0, wide(password));
        }
        for content in [&b""[..], b"\n", b"secret\nsecond\n", b"secret\xFF"] {
            std::fs::write(&path, content).unwrap();
            let err = Password::from_file(&path).unwrap_err();
            assert_eq!(err.code, "service_password_file_invalid");
            assert!(!err.message.contains("secret"), "{err}");
        }
        assert!(Password::from_file(Path::new("p.txt")).is_err());
        assert_eq!(format!("{:?}", Password::new("secret")), "Password");
    }

    #[test]
    fn a_program_is_the_same_file_by_whatever_name() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("app.exe");
        std::fs::write(&file, "x").unwrap();
        let dotted = dir.path().join("sub").join("..").join("APP.exe");
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        assert!(same_program(&file, &dotted));
        let device = format!(r"\??\{} run", file.display());
        assert!(same_program(&program_of(&device, &file), &file));
    }

    /// Reading needs no administrator, and every Windows has this service.
    #[test]
    fn the_manager_answers_a_read() {
        let store = Store::Manager;
        let config = store.config("EventLog").unwrap().unwrap();
        assert!(config.command_line.to_ascii_lowercase().contains("svchost"));
        assert!(!config.display_name.is_empty() && !config.account.is_empty());
        assert_eq!(config.start, StartType::Automatic);
        assert!(!config.recovery.actions.is_empty(), "{config:?}");
        assert_eq!(
            store.status("EventLog").unwrap().unwrap().state,
            State::Running
        );
        let extras = store.extras("EventLog").unwrap();
        assert!(extras.access.unwrap().starts_with("D:"));
        assert!(!extras.privileges.is_empty());
        assert_eq!(store.config("TigerSetup-no-such-service").unwrap(), None);
        assert_eq!(Config::deserialize(&config.serialize()).unwrap(), config);
    }

    #[test]
    fn the_file_store_keeps_services_and_what_was_done() {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("app.exe");
        std::fs::write(&program, "works").unwrap();
        let path = dir.path().join("services.json");
        let store = Store::File(path.clone());
        let mut config = sample("App", &program);
        store.create(&config, None).unwrap();
        let never = || false;
        store.start("app", Duration::ZERO, &never).unwrap();
        assert_eq!(store.status("App").unwrap().unwrap().state, State::Running);
        assert_eq!(store.running_dependents("tcpip").unwrap(), ["App"]);
        store.stop("App", Duration::ZERO).unwrap();
        config.start = StartType::Disabled;
        store.update(&config, None).unwrap();
        assert_eq!(
            store.start("App", Duration::ZERO, &never).unwrap_err().code,
            "service_start_failed"
        );
        assert!(store.delete("App").unwrap());
        assert_eq!(store.config("App").unwrap(), None);
        assert_eq!(
            fake::read(&path).unwrap().history,
            [
                "create App",
                "start app",
                "stop App",
                "configure App disabled",
                "start-failed App",
                "delete App"
            ]
        );
    }
}
