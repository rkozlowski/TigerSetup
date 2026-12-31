//! The generated installer's command-line client. It reads its own tail
//! through the format crate and drives the engine through its public API; it
//! never touches the filesystem or the registry itself.
//!
//! ```text
//! Setup.exe                                  the root operation, interactive
//! Setup.exe install   [--quiet] [--scope user|machine] [--install-root <path>]
//!                     [--option <name> <value>]... [--no-dependency-install]
//!                     [--service <name> <setting> <value>]...
//!                     [--lang <tag>] [--log <path>] [--json] [--fault <spec>]...
//! Setup.exe uninstall [--quiet] [--scope user|machine] [--lang <tag>] [--log <path>] [--json]
//! Setup.exe repair    [--quiet] [--scope user|machine] [--lang <tag>] [--log <path>] [--json]
//! Setup.exe verify    [--scope user|machine] [--json]
//! Setup.exe inspect   [--scope user|machine] [--json]
//! Setup.exe notices
//! ```
//!
//! Commands express operations, positional arguments identify their
//! subjects, and options modify behaviour; an option takes its value as a
//! separate argument (`--log <path>`, never `--log=<path>`). A declared
//! installer option is set with `--option <name> <value>`: `on`/`off` (or
//! `true`/`false`, `yes`/`no`, `1`/`0`) for a boolean option, one of the
//! declared values for a choice option. Without `--quiet` an install,
//! uninstall or repair is interactive. The root operation is `install` for
//! an installer and `uninstall` for the uninstaller copy the engine keeps in
//! the state directory.
//!
//! A command that names no `--scope` is about the installation the machine
//! already holds, whichever scope it is in; a first install takes the
//! package's default scope. The engine decides that (`target`): two
//! installations are never chosen between, and a `--scope` that would put a
//! second installation beside an existing one is refused unless the package
//! allows it. The refusal is a structured outcome, `scope_conflict` or
//! `scope_ambiguous`, naming every installation found.
//!
//! Machine scope needs an administrator. When `install`, `uninstall` or
//! `repair` asks for it from a process that has none, this client runs
//! itself again through the elevation prompt, waits, and reports what the
//! elevated run reported: the same document on stdout and the same exit
//! code, so a caller cannot tell which side of the prompt produced them.
//! `verify` and `inspect` never elevate — they only read.
//!
//! Exit codes: 0 success · 1 failed and rolled back · 2 invalid arguments or
//! package · 3 dependency missing · 4 elevation required · 5 cancelled ·
//! 6 package in use · 7 an earlier transaction needs recovery and could not
//! be completed · 8 unsupported platform · 3010 success, reboot required.
//!
//! The executable is a GUI-subsystem program, so a double-click shows the
//! wizard and never a console window; a command-line run attaches to the
//! parent's console for its output (`console`).
//!
//! This executable is the engine, and it is started by the loader that
//! every generated `Setup.exe` begins with (`loader`): the loader
//! decompresses the engine into a temporary file and runs it with the
//! original command line plus a hidden `--package <path>` naming the
//! `Setup.exe` it came from. Everything the engine reads — the metadata,
//! the payload — and everything it relaunches — an elevated run, the
//! temporary uninstaller copy — is that package, never this temporary
//! file. Run without `--package`, the engine reads its own file, which is
//! what a raw engine with no package refuses.

#![windows_subsystem = "windows"]

mod console;
mod ui;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use clap::{Args, Parser, Subcommand};
use tigersetup_engine::elevation;
use tigersetup_engine::format::identity::Scope;
use tigersetup_engine::format::metadata::OptionValue;
use tigersetup_engine::report::{Event, EventSink, Outcome, exit};
use tigersetup_engine::target;
use tigersetup_engine::txn::FaultSpec;
use tigersetup_engine::{Package, RunOptions};

#[derive(Parser)]
#[command(
    name = "Setup",
    about = "TigerSetup installer",
    disable_version_flag = true,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Options accepted by the root operation.
    #[command(flatten)]
    root: MutatingArgs,
    /// Set by the loader: the `Setup.exe` this engine was extracted from,
    /// which carries the metadata and the payload. Not for people.
    #[arg(long, value_name = "path", hide = true, global = true)]
    package: Option<PathBuf>,
    /// Set by the loader with `--package`: the identity of the file it
    /// verified the engine from, which the package opened here must have.
    /// Not for people.
    #[arg(long, value_name = "identity", hide = true, global = true)]
    package_identity: Option<String>,
}

#[derive(Subcommand)]
enum Command {
    /// Install, or upgrade an installed version, with deterministic defaults.
    Install(MutatingArgs),
    /// Remove what the installation owns, planning from the state database.
    Uninstall(MutatingArgs),
    /// Reconcile the installation with the package: restore what is missing or changed.
    Repair(MutatingArgs),
    /// Compare the owned state with the disk without changing anything.
    Verify(ReadArgs),
    /// Describe the package and what the machine holds for it.
    Inspect(ReadArgs),
    /// Print the third-party notices of the installer technology this program is built with.
    Notices,
}

#[derive(Args, Clone, Default)]
struct MutatingArgs {
    /// Run unattended with deterministic defaults; no window is shown.
    #[arg(long)]
    quiet: bool,
    /// Installation scope; defaults to the scope the product is installed in,
    /// or the package's first declared scope for a first install.
    #[arg(long, value_name = "user|machine")]
    scope: Option<String>,
    /// Override the install root (install only).
    #[arg(long, value_name = "path")]
    install_root: Option<PathBuf>,
    /// Set a declared option: --option <name> <value>, where the value is
    /// on|off for a boolean option or one of its values for a choice. May repeat.
    #[arg(long, value_names = ["name", "value"], num_args = 2)]
    option: Vec<String>,
    /// Choose for a Windows service of the package: --service <name> <setting> <value>,
    /// where the setting is account (virtual|local-service|network-service|local-system|
    /// DOMAIN\user), password-file (an absolute path) or start (automatic|delayed|manual|
    /// disabled). The value default gives a setting back to the package; all default gives
    /// every setting back. May repeat.
    #[arg(long, value_names = ["name", "setting", "value"], num_args = 3)]
    service: Vec<String>,
    /// Fail with dependency_missing instead of acquiring a missing dependency.
    #[arg(long)]
    no_dependency_install: bool,
    /// Language for human-readable text (BCP 47 tag); defaults to the Windows UI language.
    #[arg(long, value_name = "tag")]
    lang: Option<String>,
    /// Write the log to this path instead of the state directory.
    #[arg(long, value_name = "path")]
    log: Option<PathBuf>,
    /// Print one machine-readable JSON document to stdout.
    #[arg(long)]
    json: bool,
    /// Inject a fault: <point>[@<sequence>]:<action>[:<seconds>][:skip_flush]. Testing only.
    #[arg(long, value_name = "spec")]
    fault: Vec<String>,
    /// File to create when an injected fault reaches its boundary, so that a
    /// harness can interrupt the run exactly there. Testing only.
    #[arg(long, value_name = "path")]
    fault_signal: Option<PathBuf>,
    /// Set by the uninstaller when it relaunches a temporary copy of itself:
    /// the path in the state directory the copy came from. Not for people.
    #[arg(long, value_name = "path", hide = true)]
    relaunched_from: Option<PathBuf>,
    /// Set on the elevated run this client starts for machine scope: where
    /// to leave the outcome document its unelevated parent reports. Not for
    /// people.
    #[arg(long, value_name = "path", hide = true)]
    elevated_result: Option<PathBuf>,
}

#[derive(Args, Clone, Default)]
struct ReadArgs {
    /// Installation scope; defaults to the scope the product is installed in,
    /// or the package's first declared scope when it is not installed.
    #[arg(long, value_name = "user|machine")]
    scope: Option<String>,
    /// Print one machine-readable JSON document to stdout.
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Install,
    Uninstall,
    Repair,
    Verify,
    Inspect,
}

/// The unattended client. It answers the engine's questions the way an
/// unattended run must: applications holding the product's files are
/// closed, because there is nobody to ask.
struct Quiet;

impl EventSink for Quiet {
    fn event(&mut self, _event: &Event) {}
}

fn invalid(json: bool, code: &'static str, message: &str) -> i32 {
    if json {
        let outcome = Outcome::new("failed", code, exit::INVALID, message);
        println!("{}", serde_json::to_string(&outcome).unwrap_or_default());
    } else {
        eprintln!("error: {message}");
    }
    exit::INVALID
}

/// Reports an engine error that stopped a read-only command, with the exit
/// code the error itself carries.
fn failed(json: bool, err: &tigersetup_engine::Error) -> i32 {
    if json {
        let outcome = Outcome::new("failed", err.code, err.exit_code(), err.message.clone());
        println!(
            "{}",
            serde_json::to_string_pretty(&outcome).unwrap_or_default()
        );
    } else {
        eprintln!("error: {}", err.message);
    }
    err.exit_code()
}

fn print_outcome(outcome: &Outcome, json: bool) {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(outcome).unwrap_or_default()
        );
    } else {
        println!("{}", outcome.message);
        for finding in &outcome.findings {
            println!(
                "  {} {}",
                finding.code,
                finding
                    .path
                    .as_deref()
                    .or(finding.detail.as_deref())
                    .unwrap_or("")
            );
        }
        if let Some(log) = &outcome.log {
            println!("log: {log}");
        }
    }
}

/// Copies the package — the uninstaller in the state directory — into a
/// staging directory, runs the same command from the copy with the copy's
/// origin recorded, and returns the copy's exit code. Standard output is
/// inherited, so the caller sees exactly one document. The copy is a
/// complete `Setup.exe`: its loader extracts and runs its own engine.
///
/// The engine chooses the directory, because where it may be depends on
/// whether this process is elevated: an elevated run must not stage a binary
/// it is about to execute in a folder the invoking user can write.
fn relaunch_from_temporary(
    package: &Package,
    package_path: &Path,
) -> std::result::Result<i32, String> {
    let directory = tigersetup_engine::staging_directory().map_err(|err| err.message)?;
    let copy = directory.join(format!(
        "{}-uninstall-{}.exe",
        package.id(),
        std::process::id()
    ));
    std::fs::copy(package_path, &copy)
        .map_err(|err| format!("cannot copy {}: {err}", copy.display()))?;
    let status = std::process::Command::new(&copy)
        .args(own_arguments())
        .arg("--relaunched-from")
        .arg(package_path)
        .status()
        .map_err(|err| format!("cannot start {}: {err}", copy.display()))?;
    Ok(status.code().unwrap_or(exit::ROLLED_BACK))
}

/// The arguments that name the package this engine was extracted from and
/// the identity of that file.
const PACKAGE_ARGUMENT: &str = "--package";
const PACKAGE_IDENTITY_ARGUMENT: &str = "--package-identity";

/// This run's own arguments as a person or a caller gave them: without the
/// `--package` and `--package-identity` the loader appended, which a loader
/// adds again for whatever it starts.
fn own_arguments() -> Vec<std::ffi::OsString> {
    let mut arguments = Vec::new();
    let mut rest = std::env::args_os().skip(1);
    while let Some(argument) = rest.next() {
        if argument == PACKAGE_ARGUMENT || argument == PACKAGE_IDENTITY_ARGUMENT {
            rest.next();
            continue;
        }
        arguments.push(argument);
    }
    arguments
}

/// Runs this same command again through the elevation prompt and reports
/// what the elevated run reported. The child leaves its outcome document in
/// a file, because its standard output does not reach this process across
/// the elevation boundary; this process prints that document as its own so
/// that the caller sees exactly one.
fn relaunch_elevated(
    exe: &Path,
    intent: elevation::Intent,
    options: &RunOptions,
    json: bool,
) -> i32 {
    let elevated = match elevation::relaunch(exe, intent, options) {
        Ok(elevated) => elevated,
        Err(err) => return failed(json, &err),
    };
    match elevated.document {
        Some(document) if json => println!("{}", document.trim_end()),
        Some(document) => println!("{}", human_message(&document)),
        // The child never got far enough to write one: its exit code is
        // still the truth about what happened.
        None => {
            if json {
                let outcome = Outcome::new(
                    "failed",
                    "elevated_result_missing",
                    elevated.exit_code,
                    format!(
                        "the elevated run exited with {} without reporting an outcome",
                        elevated.exit_code
                    ),
                );
                println!(
                    "{}",
                    serde_json::to_string_pretty(&outcome).unwrap_or_default()
                );
            } else {
                eprintln!(
                    "error: the elevated run exited with {} without reporting an outcome",
                    elevated.exit_code
                );
            }
        }
    }
    elevated.exit_code
}

/// The human-readable message of an outcome document, for a caller that did
/// not ask for JSON.
fn human_message(document: &str) -> String {
    serde_json::from_str::<serde_json::Value>(document)
        .ok()
        .and_then(|value| value["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| document.trim_end().to_string())
}

/// The script [`schedule_self_deletion`] gives `cmd.exe`: delete `files`
/// until none is left — each try fails while a process still runs the file,
/// so it waits a second and tries again, for up to half a minute — then
/// remove each of `directories` that is empty. `rd` without `/s` never
/// removes a directory that still holds anything.
fn self_deletion_script(files: &[PathBuf], directories: &[PathBuf]) -> String {
    let quoted = |path: &PathBuf| format!("\"{}\"", path.display());
    let names: Vec<String> = files.iter().map(quoted).collect();
    let waits: String = names
        .iter()
        .map(|name| format!(" & (if exist {name} ping -n 2 127.0.0.1 >nul)"))
        .collect();
    let removals: String = directories
        .iter()
        .map(|directory| format!(" & rd {} >nul 2>&1", quoted(directory)))
        .collect();
    // `cmd.exe` does not understand the backslash-escaped quotes Rust would
    // write for an ordinary argument, so the command line is built verbatim:
    // `/c "<script>"`, which cmd unwraps by dropping the outer pair.
    // One `del` per file: a single `del` given a path whose directory is
    // gone deletes none of the others.
    let deletions: Vec<String> = names
        .iter()
        .map(|name| format!("del /f /q {name} >nul 2>&1"))
        .collect();
    format!(
        "/c \"for /l %i in (1,1,30) do @({}{waits}){removals}\"",
        deletions.join(" & ")
    )
}

/// Asks a detached, windowless `cmd.exe` to wait for this process — and the
/// processes running the same files — to exit, and then delete the temporary
/// copy it runs from, the executable that copy moved out of the state
/// directory and the staging directory they were in. After a committed
/// uninstall it also deletes the state directory's executable where the
/// move could not take it, and the state directories that leaves empty.
///
/// The helper is started with none of this process's handles: a caller
/// reading this run's output through a pipe would otherwise wait for the
/// helper's delay as well, because the pipe stays open while any process
/// holds it.
fn schedule_self_deletion(exe: &Path, origin: &Path, uninstalled: bool) {
    let aside = tigersetup_engine::origin_aside_path(exe);
    let mut files = vec![aside, exe.to_path_buf()];
    let mut directories = Vec::new();
    // Only when it is still there: a moment later the same path may be the
    // uninstaller of a new installation.
    if uninstalled && origin.exists() {
        files.push(origin.to_path_buf());
        // The state directory, then the `TigerSetup` directory above it.
        directories.extend(origin.ancestors().skip(1).take(2).map(Path::to_path_buf));
    }
    directories.extend(exe.parent().map(Path::to_path_buf));
    directories.push(tigersetup_engine::temp_directory());
    let raw = self_deletion_script(&files, &directories);
    let system32 = tigersetup_engine::win::env::windows_directory()
        .unwrap_or_else(|| PathBuf::from("C:\\Windows"))
        .join("System32");
    let launch = tigersetup_engine::win::process::Launch {
        program: system32.join("cmd.exe"),
        arguments: Vec::new(),
        raw_tail: Some(raw),
        working_directory: None,
        environment: Vec::new(),
        timeout: std::time::Duration::ZERO,
    };
    let _ = tigersetup_engine::win::process::start_detached(
        &launch,
        tigersetup_engine::win::process::Show::Hidden,
    );
}

/// The arguments an elevated relaunch of this command should repeat: this
/// run's own, without the scope and the language, which the wizard sets,
/// and without the package the loader named.
fn relaunch_arguments() -> Vec<String> {
    let mut arguments = Vec::new();
    let mut rest = std::env::args().skip(1);
    while let Some(argument) = rest.next() {
        if argument == "--scope"
            || argument == "--lang"
            || argument == PACKAGE_ARGUMENT
            || argument == PACKAGE_IDENTITY_ARGUMENT
        {
            rest.next();
            continue;
        }
        arguments.push(argument);
    }
    arguments
}

fn run() -> i32 {
    console::attach_to_parent();
    let cli = Cli::parse();
    let (operation, mutating, read) = match cli.command {
        // The notices are this executable's own and need no package.
        Some(Command::Notices) => {
            print!("{}", tigersetup_engine::format::THIRD_PARTY_NOTICES);
            return exit::OK;
        }
        None => (None, cli.root, ReadArgs::default()),
        Some(Command::Install(args)) => (Some(Operation::Install), args, ReadArgs::default()),
        Some(Command::Uninstall(args)) => (Some(Operation::Uninstall), args, ReadArgs::default()),
        Some(Command::Repair(args)) => (Some(Operation::Repair), args, ReadArgs::default()),
        Some(Command::Verify(args)) => (Some(Operation::Verify), MutatingArgs::default(), args),
        Some(Command::Inspect(args)) => (Some(Operation::Inspect), MutatingArgs::default(), args),
    };
    let json = mutating.json || read.json;

    // The package is the file the loader named, or — for an engine started
    // on its own — this executable.
    let exe = match cli.package {
        Some(path) => path,
        None => match std::env::current_exe() {
            Ok(path) => path,
            Err(err) => {
                return invalid(
                    json,
                    "package_unreadable",
                    &format!("cannot locate this executable: {err}"),
                );
            }
        },
    };
    let package = match Package::open(&exe) {
        Ok(package) => package,
        Err(err) => {
            return invalid(
                json,
                err.code,
                &format!("this executable carries no valid package: {}", err.message),
            );
        }
    };
    // The loader verified and ran the engine from one file; the package is
    // read from the file at the path it named, which must still be that
    // file. Everything after this reads through the handle just checked.
    if let Some(expected) = &cli.package_identity
        && tigersetup_engine::win::fs::file_identity(package.installer().file()).as_ref()
            != Some(expected)
    {
        return invalid(
            json,
            "package_changed",
            &format!(
                "{} is no longer the file this installer was started from",
                exe.display()
            ),
        );
    }

    // The root operation depends on what this executable is.
    let operation = operation.unwrap_or(if package.metadata().is_uninstaller() {
        Operation::Uninstall
    } else {
        Operation::Install
    });

    let lang = mutating
        .lang
        .clone()
        .unwrap_or_else(tigersetup_engine::i18n::detect_ui_language);
    let mutates = matches!(
        operation,
        Operation::Install | Operation::Uninstall | Operation::Repair
    );
    let interactive = mutates && !mutating.quiet;

    // Which installation this run is about. A named scope is taken as
    // named; the uninstaller copy serves the scope it was written for; and
    // otherwise the engine finds the installation the machine holds. A
    // refusal ends an unattended run here, as a structured outcome; the
    // wizard asks the engine again and shows the refusal, or the choice,
    // itself.
    let scope_text = mutating.scope.clone().or(read.scope.clone());
    let scope_given = scope_text.is_some();
    let requested = match scope_text {
        Some(text) => match Scope::parse(&text) {
            Some(scope) => Some(scope),
            None => return invalid(json, "invalid_arguments", "--scope must be user or machine"),
        },
        None => package.metadata().served_scope(),
    };
    let intent = match operation {
        Operation::Install => Some(elevation::Intent::Install),
        Operation::Uninstall => Some(elevation::Intent::Uninstall),
        Operation::Repair => Some(elevation::Intent::Repair),
        Operation::Verify | Operation::Inspect => None,
    };
    let resolution = match target::resolve(&package, requested, intent) {
        Ok(resolution) => resolution,
        Err(err) => return failed(json, &err),
    };
    let scope = match resolution.scope() {
        Some(scope) => scope,
        None if interactive => package.default_scope(),
        None => {
            let options = RunOptions {
                lang,
                ..RunOptions::default()
            };
            let outcome = resolution
                .outcome(&package, &options)
                .expect("a resolution without a scope is a refusal");
            print_outcome(&outcome, json);
            return outcome.exit_code;
        }
    };

    let mut options = BTreeMap::new();
    for pair in mutating.option.chunks(2) {
        let (name, value) = (&pair[0], &pair[1]);
        let Some(declared) = package.metadata().option(name) else {
            return invalid(
                json,
                "option_unknown",
                &format!("{} declares no option {name:?}", package.name()),
            );
        };
        let Some(value) = OptionValue::from_text(declared, value) else {
            return invalid(
                json,
                "option_value_invalid",
                &format!(
                    "--option {name} takes {}, not {value:?}",
                    declared.accepted_values().join(", ")
                ),
            );
        };
        options.insert(name.to_ascii_lowercase(), value);
    }

    let services = mutating.service.as_chunks::<3>().0.to_vec();
    // The words alone: a password file may be one that only the elevated run
    // can read.
    if let Err(err) =
        tigersetup_engine::resource::service::check_choices(package.metadata(), &services)
    {
        return invalid(json, err.code, &err.message);
    }

    let mut faults = Vec::with_capacity(mutating.fault.len());
    for spec in &mutating.fault {
        match FaultSpec::parse(spec) {
            Ok(fault) => faults.push(fault),
            Err(err) => return invalid(json, err.code, &err.message),
        }
    }

    let run_options = RunOptions {
        scope,
        install_root: mutating.install_root.clone(),
        log_path: mutating.log.clone(),
        faults,
        fault_signal: mutating.fault_signal.clone(),
        lang,
        options,
        services,
        install_dependencies: !mutating.no_dependency_install,
        quiet: mutating.quiet,
        // Only the wizard's licence page can say a person accepted the
        // text; the command line has no switch for it, so an unattended run
        // never records an acceptance.
        license_accepted: false,
        cancel: None,
        relaunched_from: mutating.relaunched_from.clone(),
    };

    // The wizard puts the elevation shield on the page that decides the
    // scope: the choice of a first install, the installation an ordinary
    // rerun continues with, or the one of two installations this run is
    // about. Where that page will be shown, the prompt is the wizard's to
    // raise from it; everywhere else a machine-scope run is elevated before
    // anything else, so that everything after this point — the temporary
    // uninstaller copy included — runs on the side of the prompt that may
    // actually change the machine.
    let wizard_decides_scope = interactive
        && !scope_given
        && !package.is_uninstaller()
        && (resolution.scope().is_none()
            || (operation == Operation::Install && package.metadata().scopes().len() > 1));
    if mutates
        && !wizard_decides_scope
        && mutating.elevated_result.is_none()
        && elevation::requirement(&package, &run_options)
            .is_ok_and(elevation::Requirement::needs_elevation)
    {
        let intent = match operation {
            Operation::Uninstall => elevation::Intent::Uninstall,
            Operation::Repair => elevation::Intent::Repair,
            _ => elevation::Intent::Install,
        };
        return relaunch_elevated(&exe, intent, &run_options, json);
    }

    // An uninstaller that lives in the state directory it is about to remove
    // cannot delete itself: it runs the uninstall from a temporary copy and
    // reports whatever that copy reports.
    if operation == Operation::Uninstall
        && run_options.relaunched_from.is_none()
        && let Ok(roots) = tigersetup_engine::resolve_roots(&package, &run_options)
        && exe.starts_with(&roots.state_dir)
    {
        return match relaunch_from_temporary(&package, &exe) {
            Ok(code) => code,
            Err(message) => invalid(json, "relaunch_failed", &message),
        };
    }

    match operation {
        Operation::Inspect => match tigersetup_engine::inspect(&package, &run_options) {
            Ok(report) => {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                } else {
                    println!(
                        "{} {} ({})",
                        report.package.name, report.package.version, report.package.id
                    );
                    match &report.installation {
                        Some(installation) => println!(
                            "installed: {} at {}",
                            installation.version, installation.install_root
                        ),
                        None => println!("not installed"),
                    }
                    if let Some(txn) = &report.transaction {
                        println!(
                            "open transaction: {} {} ({})",
                            txn.kind,
                            txn.state,
                            txn.recovery_direction.unwrap_or("-")
                        );
                    }
                    for dependency in &report.dependencies {
                        println!(
                            "dependency {}: {} {}",
                            dependency.name,
                            dependency.status,
                            dependency.version.as_deref().unwrap_or("")
                        );
                    }
                    for action in &report.package.actions {
                        println!(
                            "action {}: {} {} {} on {}",
                            action.name,
                            action.phase,
                            action.kind,
                            action.program,
                            action.run_on.join(", ")
                        );
                    }
                }
                exit::OK
            }
            Err(err) => failed(json, &err),
        },
        Operation::Verify => match tigersetup_engine::verify(&package, &run_options) {
            Ok(report) => {
                if json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                } else {
                    println!("{}", report.status);
                    for finding in &report.findings {
                        println!(
                            "  {} {}",
                            finding.code,
                            finding
                                .path
                                .as_deref()
                                .or(finding.detail.as_deref())
                                .unwrap_or("")
                        );
                    }
                }
                report.exit_code()
            }
            Err(err) => failed(json, &err),
        },
        Operation::Install | Operation::Uninstall | Operation::Repair => {
            let (exit_code, outcome) = if mutating.quiet {
                let mut sink = Quiet;
                let outcome = match operation {
                    Operation::Install => {
                        tigersetup_engine::install(&package, &run_options, &mut sink)
                    }
                    Operation::Uninstall => {
                        tigersetup_engine::uninstall(&package, &run_options, &mut sink)
                    }
                    _ => tigersetup_engine::repair(&package, &run_options, &mut sink),
                };
                print_outcome(&outcome, json);
                (outcome.exit_code, Some(outcome))
            } else {
                let completed = ui::run(ui::Request {
                    exe: exe.clone(),
                    package: &package,
                    operation,
                    options: run_options.clone(),
                    scope_given,
                    relaunch_arguments: relaunch_arguments(),
                });
                if json {
                    // An elevated child reported its own run; that document
                    // is passed through exactly as it was written.
                    if let Some(document) = &completed.elevated_document {
                        println!("{document}");
                    } else if let Some(outcome) = &completed.outcome {
                        print_outcome(outcome, true);
                    }
                }
                (completed.exit_code, completed.outcome)
            };
            // An elevated run hands its document back to the unelevated
            // process that started it, which reports it as its own. This is
            // the same whether the elevated child ran quietly or showed the
            // wizard.
            if let (Some(path), Some(outcome)) = (&mutating.elevated_result, &outcome) {
                let document = serde_json::to_string_pretty(outcome).unwrap_or_default();
                let _ = elevation::write_result(path, &document);
            }
            if let Some(origin) = &run_options.relaunched_from {
                let uninstalled = outcome
                    .as_ref()
                    .is_some_and(|o| matches!(o.outcome, "uninstalled" | "not_installed"));
                schedule_self_deletion(&exe, origin, uninstalled);
            }
            exit_code
        }
    }
}

fn main() {
    std::process::exit(run());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The helper's script, run as the helper runs it: it deletes the files
    /// it names once nothing holds them — retrying while one is still open —
    /// and then removes each named directory only if it is empty.
    #[test]
    fn the_self_deletion_script_waits_for_its_files_then_removes_empty_directories() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        let kept = root.path().join("kept");
        std::fs::create_dir_all(&staging).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(kept.join("other.txt"), b"not ours").unwrap();
        let copy = staging.join("Product-uninstall-1.exe");
        let aside = staging.join("Product-uninstall-1-origin.exe");
        std::fs::write(&copy, b"copy").unwrap();
        std::fs::write(&aside, b"aside").unwrap();
        // The executable already moved out of a directory already removed.
        let missing = root.path().join("gone").join("uninstall.exe");

        // Held without delete sharing for a moment, as a running image is.
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .share_mode(1) // FILE_SHARE_READ: no delete while it is open
                .open(&copy)
                .unwrap()
        };
        let script = self_deletion_script(
            &[aside.clone(), copy.clone(), missing],
            &[staging.clone(), kept.clone()],
        );
        let system32 = tigersetup_engine::win::env::windows_directory()
            .unwrap()
            .join("System32");
        // Started the way the client starts it: detached, hidden, with none
        // of this process's handles.
        let launch = tigersetup_engine::win::process::Launch {
            program: system32.join("cmd.exe"),
            arguments: Vec::new(),
            raw_tail: Some(script.clone()),
            working_directory: None,
            environment: Vec::new(),
            timeout: std::time::Duration::ZERO,
        };
        tigersetup_engine::win::process::start_detached(
            &launch,
            tigersetup_engine::win::process::Show::Hidden,
        )
        .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1500));
        assert!(copy.exists(), "a file still held is not deleted yet");
        drop(held);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while staging.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(!copy.exists() && !aside.exists(), "{script}");
        assert!(
            !staging.exists(),
            "the emptied staging directory is removed"
        );
        assert!(
            kept.join("other.txt").is_file(),
            "a directory that holds anything else stays, with what it holds"
        );
    }
}
