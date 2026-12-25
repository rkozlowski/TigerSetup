//! The service resource: a Windows service whose program the package
//! installs (`TigerSetup-Design.md` §5.16).
//!
//! **Whose a service is** is decided by its program: a service of the
//! declared name that runs the installed program is this installation's,
//! whoever registered it — an earlier installer's script included — and one
//! that runs anything else is a stranger's, which is never stopped, changed
//! or deleted.
//!
//! **Whose a setting is** is decided by what kind it is. The program, the
//! names, the dependencies, the recovery and the shutdown time are facts of
//! the package and are written as it declares them. The account, the start
//! type and the arguments are choices a person — or the product itself —
//! may have made since: they follow the package only while they still are
//! what it declared last.
//!
//! **A held service** belongs to the transaction from the operation that
//! stops it to the one that releases it. In between it starts only when an
//! action of the package starts it: not at boot, and not by the recovery
//! its own failure would trigger.

use std::path::Path;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tigersetup_format::Metadata;
use tigersetup_format::metadata::{ServiceAccount, ServiceStart};

use crate::action::expand_for;
use crate::plan::{absolute, to_relative};
use crate::resource::predicate::{self, Options};
use crate::win::process::join_arguments;
use crate::win::service::{
    self, Config, FailureAction, Recovery, SID_UNRESTRICTED, StartType, arguments_of, program_of,
    same_program,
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
            // ends with one that does nothing.
            if !actions.is_empty() {
                actions.push(FailureAction::none());
            }
            Ok(Spec {
                config: Config {
                    name: s.name.clone(),
                    display_name: s.display_name.clone(),
                    description: s.description.clone(),
                    command_line: command_line(&program, &join_arguments(&arguments)),
                    account: match s.account() {
                        ServiceAccount::LocalService => r"NT AUTHORITY\LocalService".into(),
                        ServiceAccount::NetworkService => r"NT AUTHORITY\NetworkService".into(),
                        ServiceAccount::LocalSystem => "LocalSystem".into(),
                        _ => format!(r"NT SERVICE\{}", s.name),
                    },
                    start: match s.start() {
                        ServiceStart::Delayed => StartType::Delayed,
                        ServiceStart::Manual => StartType::Manual,
                        ServiceStart::Disabled => StartType::Disabled,
                        _ => StartType::Automatic,
                    },
                    depends_on: s.depends_on.clone(),
                    recovery: Recovery {
                        reset_seconds: if actions.is_empty() {
                            0
                        } else {
                            s.reset_failures_after_seconds
                        },
                        actions,
                        ..Recovery::none()
                    },
                    preshutdown_ms: s.preshutdown_timeout_seconds.saturating_mul(1000),
                    sid_type: SID_UNRESTRICTED,
                },
                program: program.display().to_string(),
                start_on_install: s.start_on_install,
                start_timeout_seconds: s.start_timeout_seconds,
                stop_timeout_seconds: s.stop_timeout_seconds,
            })
        })
        .collect()
}

/// The program always quoted: an unquoted path with a space in it lets
/// Windows run another program than the one that was meant.
fn command_line(program: &Path, arguments: &str) -> String {
    format!("\"{}\" {arguments}", program.display())
        .trim_end()
        .to_string()
}

fn same_account(a: &str, b: &str) -> bool {
    let plain = |text: &str| text.replace(' ', "").to_ascii_lowercase();
    plain(a) == plain(b)
}

/// The configuration a run gives a service, and the settings it kept
/// against what the package declares now. `last` is what the installation
/// recorded, `None` for a service it adopts; `current` is what the machine
/// holds, `None` for a service that is to be created.
pub fn merged(
    declared: &Spec,
    last: Option<&Spec>,
    current: Option<&Config>,
) -> (Config, Vec<&'static str>) {
    let mut target = declared.config.clone();
    let Some(current) = current else {
        return (target, Vec::new());
    };
    if target.preshutdown_ms == 0 {
        target.preshutdown_ms = current.preshutdown_ms;
    }
    let mut preserved = Vec::new();
    // Kept when it is not what the package declared last; worth saying only
    // when the package now wants something else than it did.
    let mut keep = |setting, follows: bool, wanted: bool, redeclared: bool| {
        let keep = !follows && !wanted;
        if keep && redeclared {
            preserved.push(setting);
        }
        keep
    };
    if keep(
        "account",
        last.is_some_and(|l| same_account(&l.config.account, &current.account)),
        same_account(&declared.config.account, &current.account),
        last.is_none_or(|l| !same_account(&l.config.account, &declared.config.account)),
    ) || same_account(&declared.config.account, &current.account)
    {
        target.account = current.account.clone();
    }
    if keep(
        "start",
        last.is_some_and(|l| l.config.start == current.start),
        declared.config.start == current.start,
        last.is_none_or(|l| l.config.start != declared.config.start),
    ) {
        target.start = current.start;
    }
    let arguments = |config: &Config| {
        let program = match last {
            Some(last) if last.is_ours(config) => last.program(),
            _ => declared.program(),
        };
        arguments_of(&config.command_line, program)
    };
    let now = arguments(current);
    if keep(
        "arguments",
        last.is_some_and(|l| arguments(&l.config) == now),
        arguments(&declared.config) == now,
        last.is_none_or(|l| arguments(&l.config) != arguments(&declared.config)),
    ) {
        target.command_line = command_line(declared.program(), &now);
    }
    (target, preserved)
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
        let (created, preserved) = merged(&spec, None, None);
        assert!(preserved.is_empty());
        assert_eq!(created.preshutdown_ms, 0, "left to Windows");
    }

    #[test]
    fn a_setting_follows_the_package_until_somebody_chooses() {
        let old = spec(&["run"], ServiceStart::Automatic);
        let new = spec(&["run", "--fast"], ServiceStart::Delayed);
        let mut current = merged(&old, None, None).0;
        // Untouched: the new declaration is written.
        let (target, preserved) = merged(&new, Some(&old), Some(&current));
        assert_eq!(target.command_line, new.config.command_line);
        assert_eq!(target.start, StartType::Delayed);
        assert!(preserved.is_empty());
        // Chosen by somebody: kept, and said, because the package wants
        // something else now. A fact of the package is written regardless.
        current.start = StartType::Manual;
        current.account = r".\operator".into();
        current.command_line = r#""c:\program files\p\bin\APP.exe" run D:\Data"#.into();
        current.description = "edited".into();
        let (target, preserved) = merged(&new, Some(&old), Some(&current));
        assert_eq!(target.start, StartType::Manual);
        assert_eq!(target.account, r".\operator");
        assert_eq!(
            target.command_line,
            r#""C:\Program Files\P\bin\app.exe" run D:\Data"#
        );
        assert_eq!(target.description, "");
        assert_eq!(preserved, ["start", "arguments"]);
        // The same choice against an unchanged declaration is no news.
        let (_, preserved) = merged(&old, Some(&old), Some(&current));
        assert!(preserved.is_empty());
        // Adopted: there is no last declaration, so every difference stays.
        let (target, preserved) = merged(&old, None, Some(&current));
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
