//! The service resource: a Windows service whose program the package
//! installs (`TigerSetup-Design.md` §5.16).
//!
//! **Whose a service is** is decided by its program: a service of the
//! declared name that runs the installed program is this installation's,
//! whoever registered it — an earlier installer's script included — and one
//! that runs anything else is a stranger's, which is never stopped, changed
//! or deleted.
//!
//! **Whose a setting is** has three answers. A *requirement* of the package
//! is written on every run: the program, the services it depends on, and
//! every setting it names as required. Anything else is a *default*: it is
//! given to a service that is created and follows the package for as long
//! as nobody chose otherwise. What somebody chose — on the machine, or by
//! the command line of a run — is the *administrator's* and stays, also
//! when a later version happens to declare the same value for a while: the
//! ownership row remembers it (`Spec::kept`).
//!
//! **A held service** belongs to the transaction from the operation that
//! stops it to the one that releases it. In between it starts only when an
//! action of the package starts it: not at boot, and not by the recovery
//! its own failure would trigger.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tigersetup_format::Metadata;
use tigersetup_format::metadata::{ServiceAccount, ServiceStart};

use crate::action::expand_for;
use crate::plan::{absolute, to_relative};
use crate::resource::predicate::{self, Options};
use crate::win::process::{join_arguments, split_arguments};
use crate::win::service::{
    self, Config, Extras, FailureAction, Password, Recovery, SID_UNRESTRICTED, StartType,
    arguments_of, program_of, same_program,
};
use crate::{Error, Result};

/// `value_kind` of every service operation.
pub const VALUE_KIND: &str = "service";

/// How long the program of a service that has stopped is waited for: its
/// process ends a moment after it reports that it stopped.
const PROGRAM_RELEASE_WAIT: Duration = Duration::from_secs(30);

/// A declared service, resolved for this installation: what the operations
/// carry and the ownership row records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spec {
    pub config: Config,
    /// The absolute path of the installed program.
    pub program: String,
    pub start_on_install: bool,
    pub start_timeout_seconds: u32,
    pub stop_timeout_seconds: u32,
    /// The arguments are a requirement.
    #[serde(default)]
    pub arguments_required: bool,
    /// The settings that are the administrator's, each with the value it
    /// had when the installation was last committed.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub kept: BTreeMap<Setting, String>,
    /// What the installer the product had before registered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<Replaced>,
    /// What this run alone knows about the service; never part of the
    /// ownership row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<ThisRun>,
}

/// A setting of a service that is a default until somebody chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Setting {
    Account,
    Start,
    Arguments,
    /// The failure actions, what counts as a failure, and when it is
    /// forgotten, together.
    Recovery,
    DisplayName,
    Description,
    Preshutdown,
    SidType,
}

impl Setting {
    pub const ALL: [Setting; 8] = [
        Setting::Account,
        Setting::Start,
        Setting::Arguments,
        Setting::Recovery,
        Setting::DisplayName,
        Setting::Description,
        Setting::Preshutdown,
        Setting::SidType,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Setting::Account => "account",
            Setting::Start => "start",
            Setting::Arguments => "arguments",
            Setting::Recovery => "recovery",
            Setting::DisplayName => "display_name",
            Setting::Description => "description",
            Setting::Preshutdown => "preshutdown",
            Setting::SidType => "sid_type",
        }
    }

    /// The setting's value in a configuration that runs `program`, as text
    /// to compare and record.
    fn value(self, config: &Config, program: &Path) -> String {
        match self {
            Setting::Account => config.account.clone(),
            Setting::Start => config.start.as_str().into(),
            Setting::Arguments => arguments_of(&config.command_line, program),
            Setting::Recovery => serde_json::to_string(&config.recovery).unwrap_or_default(),
            Setting::DisplayName => config.display_name.clone(),
            Setting::Description => config.description.clone(),
            Setting::Preshutdown => config.preshutdown_ms.to_string(),
            Setting::SidType => config.sid_type.to_string(),
        }
    }

    fn same(self, a: &str, b: &str) -> bool {
        match self {
            Setting::Account => service::same_account(a, b),
            // Another installer quotes what needs no quotes.
            Setting::Arguments => split_arguments(a) == split_arguments(b),
            _ => a == b,
        }
    }

    /// Gives `target`, which runs `program`, this setting of `source`.
    fn copy(self, target: &mut Config, program: &Path, source: &Config, arguments: &str) {
        match self {
            Setting::Account => target.account = source.account.clone(),
            Setting::Start => target.start = source.start,
            Setting::Arguments => target.command_line = command_line(program, arguments),
            Setting::Recovery => target.recovery = source.recovery.clone(),
            Setting::DisplayName => target.display_name = source.display_name.clone(),
            Setting::Description => target.description = source.description.clone(),
            Setting::Preshutdown => target.preshutdown_ms = source.preshutdown_ms,
            Setting::SidType => target.sid_type = source.sid_type,
        }
    }

    /// Whether a service somebody else registered shows a choice in this
    /// setting at all: its texts, and a value Windows gives every new
    /// service, are none.
    fn is_a_choice(self, config: &Config) -> bool {
        match self {
            Setting::DisplayName | Setting::Description => false,
            Setting::Recovery => !config.recovery.actions.is_empty(),
            Setting::SidType => config.sid_type != 0,
            Setting::Preshutdown => !matches!(config.preshutdown_ms, 0 | 10_000 | 180_000),
            Setting::Account | Setting::Start | Setting::Arguments => true,
        }
    }
}

/// A service an earlier installer registered: how it is told, and what that
/// installer gave it where the package says so.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Replaced {
    pub name: String,
    /// By setting, the value it was registered with.
    #[serde(default)]
    pub registered: BTreeMap<Setting, String>,
}

/// What the command line of one run says about a service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThisRun {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<StartType>,
    /// A password comes with it, for the account named here or the one the
    /// service has; the password itself is nowhere but in the run's memory.
    #[serde(default)]
    pub password: bool,
    /// The settings that are the package's again.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub defaults: Vec<Setting>,
}

/// A service as a run resolved it: what it is given and whose its settings
/// then are.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    pub config: Config,
    #[serde(default)]
    pub kept: BTreeMap<Setting, String>,
    /// This run lets the account log on as a service, and a rollback takes
    /// that back.
    #[serde(default)]
    pub grants_logon: bool,
}

impl Resolved {
    pub fn serialize(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn deserialize(text: &str) -> Result<Resolved> {
        serde_json::from_str(text).map_err(|err| {
            Error::new(
                "journal_inconsistent",
                format!("stored service configuration is not readable: {err}"),
            )
        })
    }
}

/// The ownership row of a service whose operation carries `declared` and,
/// where it was set in this transaction, `resolved`.
pub fn ownership_row(declared: &str, resolved: Option<&str>) -> String {
    let Ok(mut spec) = Spec::deserialize(declared) else {
        return declared.to_string();
    };
    if let Some(resolved) = resolved.and_then(|text| Resolved::deserialize(text).ok()) {
        spec.kept = resolved.kept;
    }
    spec.run = None;
    spec.serialize()
}

impl Spec {
    pub fn serialize(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn deserialize(text: &str) -> Result<Spec> {
        serde_json::from_str(text).map_err(|err| {
            Error::new(
                "journal_inconsistent",
                format!("stored service is not readable: {err}"),
            )
        })
    }

    pub fn program(&self) -> &Path {
        Path::new(&self.program)
    }

    pub fn start_timeout(&self) -> Duration {
        Duration::from_secs(self.start_timeout_seconds.into())
    }

    pub fn stop_timeout(&self) -> Duration {
        Duration::from_secs(self.stop_timeout_seconds.into())
    }

    /// Refuses a service whose program is not one of the installation's
    /// own, as only a row the engine did not write can name.
    pub fn confine(&self, install_root: &Path) -> Result<()> {
        let root = format!("{}\\", install_root.display()).to_ascii_lowercase();
        let program = self.program.to_ascii_lowercase();
        if program.starts_with(&root) && !program.contains("..") {
            return Ok(());
        }
        Err(Error::new(
            "path_outside_root",
            format!(
                "service {} runs {}, which is not under {}",
                self.config.name,
                self.program,
                install_root.display()
            ),
        ))
    }

    /// A service of a declared name that is not this installation's.
    pub fn name_in_use(current: &Config) -> Error {
        Error::new(
            "service_name_in_use",
            format!(
                "a service named {} already exists and runs another program: {}",
                current.name, current.command_line
            ),
        )
    }

    /// Whether the service the machine holds under this name is this
    /// installation's.
    pub fn is_ours(&self, current: &Config) -> bool {
        same_program(
            &program_of(&current.command_line, self.program()),
            self.program(),
        )
    }

    /// Waits until nothing runs the program any more. One that something
    /// still runs is left to the operation that needs the file.
    pub fn wait_for_program(&self) {
        let deadline = Instant::now() + PROGRAM_RELEASE_WAIT;
        while crate::win::fs::is_held(self.program()) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// What a held service was before the transaction: the undo record of the
/// operation that holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Before {
    pub config: Config,
    pub running: bool,
    /// What only registering the service again would lose.
    #[serde(default)]
    pub extras: Extras,
}

impl Before {
    pub fn serialize(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn deserialize(text: &str) -> Result<Before> {
        serde_json::from_str(text).map_err(|err| {
            Error::new(
                "journal_inconsistent",
                format!("stored service state is not readable: {err}"),
            )
        })
    }
}

/// The services the effective options enable, in declaration order.
pub fn desired(metadata: &Metadata, options: &Options, install_root: &Path) -> Result<Vec<Spec>> {
    let version = &metadata.package().version;
    metadata
        .services
        .iter()
        .filter(|s| predicate::enabled(s.when.as_ref(), "", options))
        .map(|s| {
            let program = absolute(install_root, &to_relative(&s.program))?;
            let arguments: Vec<String> = s
                .arguments
                .iter()
                .map(|a| expand_for(a, install_root, version))
                .collect();
            let mut actions: Vec<FailureAction> = s
                .restart_after_seconds
                .iter()
                .map(|seconds| FailureAction::restart_after(*seconds))
                .collect();
            // The manager repeats the last action for ever, so the list
            // ends with one that does nothing unless that is what is meant.
            if !actions.is_empty() && !s.keep_restarting {
                actions.push(FailureAction::none());
            }
            Ok(Spec {
                config: Config {
                    name: s.name.clone(),
                    display_name: s.display_name.clone(),
                    description: s.description.clone(),
                    command_line: command_line(&program, &join_arguments(&arguments)),
                    account: account_name(s.account(), &s.name),
                    start: start_type(s.start()),
                    depends_on: s.depends_on.clone(),
                    recovery: Recovery {
                        reset_seconds: if actions.is_empty() {
                            0
                        } else {
                            s.reset_failures_after_seconds
                        },
                        actions,
                        on_error_exit: s.restart_on_error_exit,
                        ..Recovery::none()
                    },
                    preshutdown_ms: s.preshutdown_timeout_seconds.saturating_mul(1000),
                    sid_type: SID_UNRESTRICTED,
                },
                program: program.display().to_string(),
                start_on_install: s.start_on_install,
                start_timeout_seconds: s.start_timeout_seconds,
                stop_timeout_seconds: s.stop_timeout_seconds,
                arguments_required: s.arguments_required,
                kept: BTreeMap::new(),
                replaces: s.replaces.as_ref().map(|r| {
                    let mut registered = BTreeMap::new();
                    if r.account() != ServiceAccount::Unspecified {
                        registered.insert(Setting::Account, account_name(r.account(), &r.name));
                    }
                    if r.start() != ServiceStart::Unspecified {
                        let start = start_type(r.start()).as_str().to_string();
                        registered.insert(Setting::Start, start);
                    }
                    if let Some(arguments) = &r.arguments {
                        let values: Vec<String> = arguments
                            .values
                            .iter()
                            .map(|a| expand_for(a, install_root, version))
                            .collect();
                        registered.insert(Setting::Arguments, join_arguments(&values));
                    }
                    Replaced {
                        name: if r.name.is_empty() { &s.name } else { &r.name }.clone(),
                        registered,
                    }
                }),
                run: None,
            })
        })
        .collect()
}

/// The account a package names, as the manager does.
pub fn account_name(account: ServiceAccount, service: &str) -> String {
    match account {
        ServiceAccount::LocalService => r"NT AUTHORITY\LocalService".into(),
        ServiceAccount::NetworkService => r"NT AUTHORITY\NetworkService".into(),
        ServiceAccount::LocalSystem => "LocalSystem".into(),
        _ => virtual_account(service),
    }
}

fn virtual_account(service: &str) -> String {
    format!(r"NT SERVICE\{service}")
}

fn same_file_name(a: &Path, b: &Path) -> bool {
    match (a.file_name(), b.file_name()) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

pub fn start_type(start: ServiceStart) -> StartType {
    match start {
        ServiceStart::Delayed => StartType::Delayed,
        ServiceStart::Manual => StartType::Manual,
        ServiceStart::Disabled => StartType::Disabled,
        _ => StartType::Automatic,
    }
}

/// The program always quoted: an unquoted path with a space in it lets
/// Windows run another program than the one that was meant.
fn command_line(program: &Path, arguments: &str) -> String {
    format!("\"{}\" {arguments}", program.display())
        .trim_end()
        .to_string()
}

/// What a run does to a service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merge {
    pub resolved: Resolved,
    /// The administrator's settings kept although the package now declares
    /// something else than it did.
    pub preserved: Vec<Setting>,
    /// The administrator's settings that were written over: requirements of
    /// the package, or given up on the command line.
    pub reset: Vec<Setting>,
}

/// What the command line says about one service.
#[derive(Debug, Clone, Default)]
pub struct Choice {
    pub run: ThisRun,
    pub password: Option<Password>,
}

/// By the service's name in lower case.
pub type Choices = BTreeMap<String, Choice>;

/// Refuses a `--service <name> <setting> <value>` that says nothing the
/// package has. A password file is not read.
pub fn check_choices(metadata: &Metadata, words: &[[String; 3]]) -> Result<()> {
    parse_choices(metadata, words, |_| Ok(Password::new(""))).map(|_| ())
}

/// What the command line says about the package's services, the password
/// files read.
pub fn choices(metadata: &Metadata, words: &[[String; 3]]) -> Result<Choices> {
    parse_choices(metadata, words, Password::from_file)
}

fn parse_choices(
    metadata: &Metadata,
    words: &[[String; 3]],
    password: impl Fn(&Path) -> Result<Password>,
) -> Result<Choices> {
    let mut choices = Choices::new();
    for [name, setting, value] in words {
        let Some(service) = metadata
            .services
            .iter()
            .find(|s| s.name.eq_ignore_ascii_case(name))
        else {
            return Err(Error::new(
                "service_unknown",
                format!("the package declares no service {name:?}"),
            ));
        };
        let choice = choices
            .entry(service.name.to_ascii_lowercase())
            .or_default();
        let bad = |takes: &str| {
            Error::new(
                "service_value_invalid",
                format!("--service {name} {setting} takes {takes}, not {value:?}"),
            )
        };
        if value == "default" {
            match Setting::ALL.into_iter().find(|s| s.as_str() == setting) {
                Some(setting) => choice.run.defaults.push(setting),
                None if setting == "all" => choice.run.defaults = Setting::ALL.to_vec(),
                None => {
                    return Err(Error::new(
                        "service_setting_unknown",
                        format!(
                            "a service has no setting {setting:?}; it has all, {}",
                            Setting::ALL.map(Setting::as_str).join(", ")
                        ),
                    ));
                }
            }
            continue;
        }
        match setting.as_str() {
            "account" => {
                choice.run.account = Some(match value.as_str() {
                    "virtual" => virtual_account(&service.name),
                    "local-service" => account_name(ServiceAccount::LocalService, ""),
                    "network-service" => account_name(ServiceAccount::NetworkService, ""),
                    "local-system" => account_name(ServiceAccount::LocalSystem, ""),
                    named
                        if named.contains(['\\', '@'])
                            && !named.contains(|c: char| c.is_control() || c == '"')
                            && !named.starts_with('\\')
                            && !named.ends_with('\\') =>
                    {
                        named.to_string()
                    }
                    _ => {
                        return Err(bad(
                            r"default, virtual, local-service, network-service, local-system, DOMAIN\user, .\user or DOMAIN\managed$",
                        ));
                    }
                });
            }
            "start" => {
                choice.run.start = Some(match value.as_str() {
                    "automatic" => StartType::Automatic,
                    "delayed" => StartType::Delayed,
                    "manual" => StartType::Manual,
                    "disabled" => StartType::Disabled,
                    _ => return Err(bad("default, automatic, delayed, manual or disabled")),
                });
            }
            "password-file" => {
                choice.password = Some(password(Path::new(value))?);
                choice.run.password = true;
            }
            other => {
                return Err(Error::new(
                    "service_setting_unknown",
                    format!(
                        "--service {name} sets account, password-file or start, and puts any setting back with default; not {other:?}"
                    ),
                ));
            }
        }
    }
    for (name, choice) in &choices {
        if let (Some(account), Some(_)) = (&choice.run.account, &choice.password)
            && !service::needs_password(account)
        {
            return Err(Error::new(
                "service_value_invalid",
                format!("service {name}: {account} is an account without a password"),
            ));
        }
    }
    Ok(choices)
}

/// Gives each service what the command line says about it, and refuses
/// before anything is changed what could not be done or undone later:
/// `services` is what the machine holds.
pub fn apply_choices(
    services: &service::Store,
    desired: &mut [Spec],
    choices: &Choices,
) -> Result<()> {
    for (name, choice) in choices {
        let Some(spec) = desired
            .iter_mut()
            .find(|s| s.config.name.eq_ignore_ascii_case(name))
        else {
            return Err(Error::new(
                "service_unknown",
                format!("service {name} is not installed with the options of this run"),
            ));
        };
        spec.run = Some(choice.run.clone());
        let current = services.config(name)?;
        let has = current.as_ref().map(|current| current.account.as_str());
        let wants = match &choice.run.account {
            Some(account) => Some(account.as_str()),
            None if choice.run.defaults.contains(&Setting::Account) => {
                Some(spec.config.account.as_str())
            }
            None => has,
        };
        // One this version's program does not run is judged by the plan, or is
        // an earlier installer's.
        if let (Some(current), Some(wants)) = (
            current.as_ref().filter(|current| spec.is_ours(current)),
            wants,
        ) {
            let then = Config {
                account: wants.to_string(),
                ..current.clone()
            };
            check_account(spec, current, &then)?;
        }
        match (wants, &choice.password) {
            (Some(account), Some(password)) if service::needs_password(account) => {
                services.check_password(account, password)?;
            }
            (_, Some(_)) => {
                return Err(Error::new(
                    "service_value_invalid",
                    format!("service {name} has a password file, and no account that takes one"),
                ));
            }
            (Some(account), None) if has.is_none() && service::needs_password(account) => {
                return Err(password_required(name, account));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Refuses to stop `held` while a running service that is not among them
/// depends on one of them.
pub fn check_dependents<'a>(
    services: &service::Store,
    held: impl Iterator<Item = &'a str> + Clone,
) -> Result<()> {
    for name in held.clone() {
        let others: Vec<String> = services
            .running_dependents(name)?
            .into_iter()
            .filter(|other| !held.clone().any(|name| name.eq_ignore_ascii_case(other)))
            .collect();
        if !others.is_empty() {
            return Err(Error::new(
                "service_dependents_running",
                format!(
                    "service {name} has to be stopped, and these running services depend on it: {}",
                    others.join(", ")
                ),
            ));
        }
    }
    Ok(())
}

/// Deletes what an earlier installer's uninstaller left of `recorded`: a
/// service that is still registered as it was recorded, stopped, and names
/// a program that is gone. Answers the names.
pub fn finish_legacy(services: &service::Store, recorded: &[Before]) -> Result<Vec<String>> {
    let plain = |command: &str| command.replace('"', "").to_lowercase();
    let mut deleted = Vec::new();
    for before in recorded {
        let config = &before.config;
        // Recorded with its program in quotes.
        let program = config.command_line.split('"').nth(1).unwrap_or_default();
        let stopped = services
            .status(&config.name)?
            .is_some_and(|status| status.state == service::State::Stopped);
        if stopped
            && !program.is_empty()
            && !Path::new(program).exists()
            && services
                .config(&config.name)?
                .is_some_and(|now| plain(&now.command_line) == plain(&config.command_line))
        {
            services.delete(&config.name)?;
            deleted.push(config.name.clone());
        }
    }
    Ok(deleted)
}

/// Refuses a change of account that needs a password nobody can give: to an
/// account whose password the run was not given, or away from one, which a
/// rollback could not put back.
pub fn check_account(spec: &Spec, now: &Config, then: &Config) -> Result<()> {
    if service::same_account(&now.account, &then.account) {
        return Ok(());
    }
    let name = &now.name;
    if service::needs_password(&now.account) {
        return Err(Error::new(
            "service_account_not_reversible",
            format!(
                "service {name} logs on as {}, and Windows does not give its password out, so a run that failed could not put the account back; change the account with the Services console, and it is kept from then on",
                now.account
            ),
        ));
    }
    if service::needs_password(&then.account) && !spec.run.as_ref().is_some_and(|run| run.password)
    {
        return Err(password_required(name, &then.account));
    }
    Ok(())
}

fn password_required(name: &str, account: &str) -> Error {
    Error::new(
        "service_password_required",
        format!(
            "service {name} is to log on as {account}: give its password with --service {name} password-file <path>"
        ),
    )
}

/// The services an earlier installer's uninstaller is about to take away,
/// as the machine holds them: each under the name this package gives it.
/// Everything that would stop the installation later stops it here, while
/// the earlier installation is still whole.
pub fn before_legacy(
    services: &service::Store,
    desired: &[Spec],
    location: Option<&Path>,
) -> Result<Vec<(String, Before)>> {
    let mut found = Vec::new();
    for spec in desired {
        let earlier = spec.replaces.as_ref().map(|r| r.name.as_str());
        let mut names = vec![spec.config.name.as_str()];
        names.extend(earlier.filter(|name| !name.eq_ignore_ascii_case(&spec.config.name)));
        for name in names {
            let Some(mut config) = services.config(name)? else {
                continue;
            };
            let program = program_of(&config.command_line, spec.program());
            let program = if program.is_file() {
                program
            } else {
                service::program_on_disk(&config.command_line).unwrap_or(program)
            };
            // A location that is a whole drive says nothing.
            let theirs = location
                .filter(|location| location.parent().is_some())
                .is_some_and(|location| {
                    crate::scope::is_inside(&program, &[location.to_path_buf()])
                });
            if !spec.is_ours(&config) && !theirs {
                return Err(Spec::name_in_use(&config));
            }
            // The account has to be named: once the service is gone,
            // nothing else says which one it was.
            let run = spec.run.as_ref();
            let wants = match run {
                Some(run) if run.account.is_some() => run.account.as_deref(),
                Some(run) if run.defaults.contains(&Setting::Account) => {
                    Some(spec.config.account.as_str())
                }
                _ => None,
            };
            let named = wants.is_some_and(|account| {
                !service::needs_password(account) || run.is_some_and(|run| run.password)
            });
            if service::needs_password(wants.unwrap_or(&config.account)) && !named {
                return Err(Error::new(
                    "service_credentials_required",
                    format!(
                        "service {name} logs on as {}; the earlier installation's uninstaller deletes the service, and Windows does not give its password out: name the account and its password, or change the service to an account without one first",
                        config.account
                    ),
                ));
            }
            // Quoted while the program is still there to tell where its
            // path ends.
            let arguments = arguments_of(&config.command_line, &program);
            config.command_line = command_line(&program, &arguments);
            let state = services.settle(name, spec.stop_timeout())?;
            found.push((
                spec.config.name.clone(),
                Before {
                    running: state.is_some_and(counts_as_running),
                    extras: services.extras(name)?,
                    config,
                },
            ));
            break;
        }
    }
    check_dependents(services, found.iter().map(|(_, b)| b.config.name.as_str()))?;
    Ok(found)
}

/// The configuration a run gives a service, and whose its settings are.
/// `last` is what the installation recorded, `None` for a service it
/// adopts; `current` is what the machine holds, `None` for a service that
/// is to be created. `gone` tells a service that will not be there for this
/// one to depend on.
pub fn merged(
    declared: &Spec,
    last: Option<&Spec>,
    current: Option<&Config>,
    gone: &dyn Fn(&str) -> bool,
) -> Merge {
    let run = declared.run.clone().unwrap_or_default();
    let mut target = declared.config.clone();
    let mut kept = BTreeMap::new();
    let (mut preserved, mut reset) = (Vec::new(), Vec::new());
    if let Some(current) = current {
        // The program it runs is the one that separates its arguments; an
        // earlier installer's may have been elsewhere, and only the same
        // program is known to understand them.
        let runs = program_of(&current.command_line, declared.program());
        let (program, understood) = match last {
            Some(last) if last.is_ours(current) => (last.program().to_path_buf(), true),
            _ => {
                let understood = same_file_name(&runs, declared.program());
                (runs, understood)
            }
        };
        let program = program.as_path();
        // A virtual account is named after its service.
        let mut current = current.clone();
        if service::same_account(&current.account, &virtual_account(&current.name)) {
            current.account = virtual_account(&declared.config.name);
        }
        let current = &current;
        for setting in Setting::ALL {
            // Not declared, so there is nothing of the package's to write:
            // what the machine has stays.
            let left_open = |spec: &Spec| match setting {
                Setting::Preshutdown => spec.config.preshutdown_ms == 0,
                Setting::Description => spec.config.description.is_empty(),
                _ => false,
            };
            let wanted = setting.value(&declared.config, declared.program());
            let now = setting.value(current, program);
            let recorded = last
                .filter(|last| !left_open(last))
                .map(|last| setting.value(&last.config, last.program()));
            let chosen = match (last, &recorded) {
                (Some(last), recorded) => {
                    last.kept
                        .get(&setting)
                        .is_some_and(|k| setting.same(k, &now))
                        || match recorded {
                            Some(recorded) => !setting.same(recorded, &now),
                            None => setting.is_a_choice(current),
                        }
                }
                (None, _) => {
                    setting.is_a_choice(current)
                        && !setting.same(&wanted, &now)
                        && (understood || setting != Setting::Arguments)
                        && !declared
                            .replaces
                            .as_ref()
                            .and_then(|earlier| earlier.registered.get(&setting))
                            .is_some_and(|given| setting.same(given, &now))
                }
            };
            let same = setting.same(&wanted, &now);
            let given_up = run.defaults.contains(&setting)
                || (setting == Setting::Arguments && declared.arguments_required);
            // A description the package had and gave up goes with it.
            let withdrawn = setting == Setting::Description
                && recorded.as_ref().is_some_and(|recorded| *recorded == now);
            if (left_open(declared) && !withdrawn) || same || (chosen && !given_up) {
                setting.copy(&mut target, declared.program(), current, &now);
            }
            if chosen && !given_up {
                if !same && recorded.is_none_or(|recorded| !setting.same(&recorded, &wanted)) {
                    preserved.push(setting);
                }
                kept.insert(setting, now);
            } else if chosen && !same && !left_open(declared) {
                reset.push(setting);
            }
        }
        // What the package needs is there; what somebody added stays.
        let listed =
            |list: &[String], name: &str| list.iter().any(|d| d.eq_ignore_ascii_case(name));
        for dependency in &current.depends_on {
            let ours = listed(&target.depends_on, dependency)
                || last.is_some_and(|last| listed(&last.config.depends_on, dependency));
            if !ours && !gone(dependency) {
                target.depends_on.push(dependency.clone());
            }
        }
    }
    // The command line of the run is the administrator speaking now.
    if let Some(account) = run.account {
        kept.insert(Setting::Account, account.clone());
        target.account = account;
    }
    if let Some(start) = run.start {
        kept.insert(Setting::Start, start.as_str().into());
        target.start = start;
    }
    Merge {
        resolved: Resolved {
            config: target,
            kept,
            grants_logon: false,
        },
        preserved,
        reset,
    }
}

/// The configuration of a service while a transaction holds it: Windows
/// starts it neither at boot nor after a failure. A disabled one stays
/// disabled, unless it has to run again: it could not be started then.
pub fn held(config: &Config, has_to_run: bool) -> Config {
    Config {
        start: if config.start == StartType::Disabled && !has_to_run {
            StartType::Disabled
        } else {
            StartType::Manual
        },
        recovery: Recovery::none(),
        ..config.clone()
    }
}

/// Whether a service in this state is one somebody wants running.
pub fn counts_as_running(state: service::State) -> bool {
    !matches!(state, service::State::Stopped | service::State::StopPending)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tigersetup_format::metadata::{Package, Service};

    fn spec(arguments: &[&str], start: ServiceStart) -> Spec {
        let metadata = Metadata {
            package: Some(Package {
                name: "App".into(),
                version: "1.2.3".into(),
                ..Default::default()
            }),
            services: vec![Service {
                name: "App".into(),
                display_name: "App service".into(),
                program: "bin/app.exe".into(),
                arguments: arguments.iter().map(|a| a.to_string()).collect(),
                account: ServiceAccount::Virtual as i32,
                start: start as i32,
                restart_after_seconds: vec![10, 60],
                reset_failures_after_seconds: 86_400,
                start_timeout_seconds: 30,
                stop_timeout_seconds: 30,
                ..Default::default()
            }],
            ..Default::default()
        };
        desired(&metadata, &Options::new(), Path::new(r"C:\Program Files\P"))
            .unwrap()
            .remove(0)
    }

    fn merge(
        declared: &Spec,
        last: Option<&Spec>,
        current: Option<&Config>,
    ) -> (Config, Vec<&'static str>) {
        let merge = merged(declared, last, current, &|name| name == "Gone");
        (
            merge.resolved.config,
            merge.preserved.iter().map(|s| s.as_str()).collect(),
        )
    }

    /// The row a commit of `declared` against `current` leaves behind.
    fn committed(declared: &Spec, last: Option<&Spec>, current: Option<&Config>) -> Spec {
        let merge = merged(declared, last, current, &|_| false);
        let row = ownership_row(&declared.serialize(), Some(&merge.resolved.serialize()));
        Spec::deserialize(&row).unwrap()
    }

    #[test]
    fn a_choice_outlives_a_version_that_declares_the_same() {
        let first = spec(&["run"], ServiceStart::Automatic);
        let mut current = merge(&first, None, None).0;
        current.start = StartType::Manual;
        let second = spec(&["run"], ServiceStart::Manual);
        let row = committed(&second, Some(&first), Some(&current));
        assert_eq!(row.kept[&Setting::Start], "manual");
        let third = spec(&["run"], ServiceStart::Automatic);
        let (target, preserved) = merge(&third, Some(&row), Some(&current));
        assert_eq!(target.start, StartType::Manual);
        assert_eq!(preserved, ["start"]);
        // Somebody who puts back what the package declares gives the choice up.
        let row = committed(&third, Some(&row), Some(&current));
        assert_eq!(row.kept[&Setting::Start], "manual");
        current.start = StartType::Automatic;
        let row = committed(&third, Some(&row), Some(&current));
        assert!(row.kept.is_empty());
    }

    #[test]
    fn recovery_and_added_dependencies_are_the_administrators() {
        let mut old = spec(&["run"], ServiceStart::Automatic);
        old.config.depends_on = vec!["Tcpip".into()];
        let mut current = merge(&old, None, None).0;
        current.recovery.actions = vec![FailureAction::restart_after(300)];
        current.depends_on = vec!["tcpip".into(), "Vault".into(), "Gone".into()];
        let mut new = old.clone();
        new.config.depends_on = vec!["RpcSs".into()];
        let (target, _) = merge(&new, Some(&old), Some(&current));
        assert_eq!(target.recovery, current.recovery);
        assert_eq!(target.depends_on, ["RpcSs", "Vault"]);
        // Until the administrator gives it back.
        new.run = Some(ThisRun {
            defaults: vec![Setting::Recovery],
            ..ThisRun::default()
        });
        let merge = merged(&new, Some(&old), Some(&current), &|_| false);
        assert_eq!(merge.resolved.config.recovery, new.config.recovery);
        assert_eq!(merge.reset, [Setting::Recovery]);
        assert!(merge.resolved.kept.is_empty());
    }

    #[test]
    fn a_run_can_choose_or_give_a_choice_up() {
        let mut declared = spec(&["run"], ServiceStart::Automatic);
        let mut current = merge(&declared, None, None).0;
        current.start = StartType::Manual;
        let last = declared.clone();
        declared.run = Some(ThisRun {
            defaults: vec![Setting::Start],
            ..ThisRun::default()
        });
        let merge = merged(&declared, Some(&last), Some(&current), &|_| false);
        assert_eq!(merge.resolved.config.start, StartType::Automatic);
        assert_eq!(merge.reset, [Setting::Start]);
        declared.run = Some(ThisRun {
            account: Some(r"NT AUTHORITY\LocalService".into()),
            ..ThisRun::default()
        });
        let row = committed(&declared, None, None);
        assert_eq!(row.kept[&Setting::Account], r"NT AUTHORITY\LocalService");
        assert_eq!(row.run, None);
    }

    #[test]
    fn what_the_earlier_installer_gave_is_nobodys_choice() {
        let mut declared = spec(&["run"], ServiceStart::Automatic);
        let old_program = r"C:\Program Files (x86)\Old\app.exe";
        declared.config.description = "New text".into();
        declared.replaces = Some(Replaced {
            name: "OldApp".into(),
            registered: BTreeMap::from([(Setting::Account, "LocalSystem".to_string())]),
        });
        let mut current = declared.config.clone();
        current.command_line = format!("\"{old_program}\" run D:\\Data");
        current.account = "LocalSystem".into();
        current.description = "old text".into();
        let (target, preserved) = merge(&declared, None, Some(&current));
        assert_eq!(target.account, r"NT SERVICE\App");
        assert_eq!(
            target.command_line,
            r#""C:\Program Files\P\bin\app.exe" run D:\Data"#
        );
        assert_eq!(target.description, declared.config.description);
        assert_eq!(preserved, ["arguments"]);
        // The old installer's own arguments, quoted its way, are not.
        declared.replaces.as_mut().unwrap().registered.insert(
            Setting::Arguments,
            join_arguments(&["run".into(), r"D:\Data".into()]),
        );
        current.command_line = format!("\"{old_program}\" \"run\" \"D:\\Data\"");
        let (target, preserved) = merge(&declared, None, Some(&current));
        assert_eq!(target.command_line, declared.config.command_line);
        assert!(preserved.is_empty());
        // Another program's arguments mean nothing to this one, and the
        // old service's own account is the new one's own.
        current.name = "OldApp".into();
        current.command_line = r#""C:\Old\wrapper.exe" //RS//App"#.into();
        current.account = r"NT SERVICE\OldApp".into();
        declared.arguments_required = true;
        let (target, preserved) = merge(&declared, None, Some(&current));
        assert_eq!(target, declared.config);
        assert!(preserved.is_empty());
    }

    #[test]
    fn nothing_of_a_new_service_is_anybodys_choice() {
        let mut declared = spec(&["run"], ServiceStart::Automatic);
        // What Windows says of a service it was told nothing about.
        let mut current = merge(&declared, None, None).0;
        current.preshutdown_ms = 180_000;
        assert!(
            committed(&declared, Some(&declared), Some(&current))
                .kept
                .is_empty()
        );
        // Arguments the product requires are written, and that is said.
        declared.arguments_required = true;
        current.command_line.push_str(" --mine");
        let merge = merged(&declared, Some(&declared), Some(&current), &|_| false);
        assert_eq!(
            merge.resolved.config.command_line,
            declared.config.command_line
        );
        assert_eq!(merge.reset, [Setting::Arguments]);
    }

    #[test]
    fn a_declaration_resolves_for_the_installation() {
        let spec = spec(
            &["run", r"%INSTALLROOT%\data", "%VERSION%"],
            ServiceStart::Automatic,
        );
        assert_eq!(
            spec.config.command_line,
            r#""C:\Program Files\P\bin\app.exe" run "C:\Program Files\P\data" 1.2.3"#
        );
        assert_eq!(spec.config.account, r"NT SERVICE\App");
        assert_eq!(
            spec.config.recovery.actions,
            [
                FailureAction::restart_after(10),
                FailureAction::restart_after(60),
                FailureAction::none()
            ]
        );
        assert_eq!(Spec::deserialize(&spec.serialize()).unwrap(), spec);
        let (created, preserved) = merge(&spec, None, None);
        assert!(preserved.is_empty());
        assert_eq!(created.preshutdown_ms, 0, "left to Windows");
    }

    #[test]
    fn a_setting_follows_the_package_until_somebody_chooses() {
        let old = spec(&["run"], ServiceStart::Automatic);
        let new = spec(&["run", "--fast"], ServiceStart::Delayed);
        let mut current = merge(&old, None, None).0;
        // Untouched: the new declaration is written.
        let (target, preserved) = merge(&new, Some(&old), Some(&current));
        assert_eq!(target.command_line, new.config.command_line);
        assert_eq!(target.start, StartType::Delayed);
        assert!(preserved.is_empty());
        // Chosen by somebody: kept, and said, because the package wants
        // something else now.
        current.start = StartType::Manual;
        current.account = r".\operator".into();
        current.command_line = r#""c:\program files\p\bin\APP.exe" run D:\Data"#.into();
        current.description = "edited".into();
        let (target, preserved) = merge(&new, Some(&old), Some(&current));
        assert_eq!(target.start, StartType::Manual);
        assert_eq!(target.account, r".\operator");
        assert_eq!(
            target.command_line,
            r#""C:\Program Files\P\bin\app.exe" run D:\Data"#
        );
        assert_eq!(target.description, "edited");
        assert_eq!(preserved, ["start", "arguments"]);
        // The same choice against an unchanged declaration is no news.
        let (_, preserved) = merge(&old, Some(&old), Some(&current));
        assert!(preserved.is_empty());
        // Adopted: there is no last declaration, so every difference stays
        // but the texts.
        let (target, preserved) = merge(&old, None, Some(&current));
        assert_eq!(target.start, StartType::Manual);
        assert_eq!(preserved, ["account", "start", "arguments"]);
    }

    #[test]
    fn a_held_service_starts_only_by_hand() {
        let config = spec(&[], ServiceStart::Automatic).config;
        let holding = held(&config, false);
        assert_eq!(holding.start, StartType::Manual);
        assert_eq!(holding.recovery, Recovery::none());
        assert_eq!(holding.command_line, config.command_line);
        let disabled = spec(&[], ServiceStart::Disabled).config;
        assert_eq!(held(&disabled, false).start, StartType::Disabled);
        assert_eq!(held(&disabled, true).start, StartType::Manual);
    }

    #[test]
    fn a_service_is_told_by_its_program() {
        let spec = spec(&["run"], ServiceStart::Automatic);
        let mut other = spec.config.clone();
        other.command_line = r"C:\Program Files\P\bin\app.exe serve".into();
        assert!(spec.is_ours(&other));
        other.command_line = r#""C:\Elsewhere\app.exe" run"#.into();
        assert!(!spec.is_ours(&other));
    }
}
