//! Windows services through the whole lifecycle of a package that declares
//! them (`TigerSetup-Design.md` §5.16): installed, upgraded, repaired and
//! uninstalled; adopted from an installer that registered them by script;
//! and, whatever operation a run is interrupted at, converged on the old
//! version's services or the new one's — configuration, start type and
//! running state included — never on a mixture.
//!
//! The Service Control Manager is the engine's test store
//! (`TIGERSETUP_TEST_SERVICE_STORE`), so these run unelevated. What only the
//! real one shows — pending states, a boot in the middle, recovery actions,
//! a service marked for deletion — is proved in the lab.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::*;
use serde_json::{Value, json};
use tigersetup_engine::format::identity::Scope;

const SERVER: &str = "TigerSetupTestServer";
const WORKER: &str = "TigerSetupTestWorker";
const OLD: &str = "TigerSetupTestOld";

/// Version A has a third service, which B no longer has; B gives the server
/// another argument, a delayed start and another program.
fn manifest(version: &str, extra: &str) -> String {
    let b = version != "1.0.0";
    let (arguments, start) = if b {
        (r#"["run", "--data", "%INSTALLROOT%\\data dir"]"#, "delayed")
    } else {
        (r#"["run"]"#, "automatic")
    };
    let old = if b {
        String::new()
    } else {
        format!(
            r#"
[[services]]
name = "{OLD}"
program = "bin/server.exe"
arguments = ["old"]
start = "manual"
start_on_install = true
"#
        )
    };
    format!(
        r#"[package]
id = "{PRODUCT_ID}"
name = "{PRODUCT_NAME}"
version = "{version}"
publisher = "IT Tiger"

[install]
scopes = ["machine"]

[[files]]
source = "payload/**"

[[services]]
name = "{SERVER}"
display_name = "Test server"
description = "Serves {version}"
program = "bin/server.exe"
arguments = {arguments}
start = "{start}"
restart_after_seconds = [10, 60]
preshutdown_timeout_seconds = 180

[[services]]
name = "{WORKER}"
program = "bin/worker.exe"
account = "local-service"
depends_on = ["{SERVER}"]
{old}{extra}"#
    )
}

fn package(dir: &Path, version: &str, server: &str, extra: &str) -> PathBuf {
    build_package(
        dir,
        &manifest(version, extra),
        &[
            ("bin/server.exe", server.as_bytes()),
            ("bin/worker.exe", b"worker"),
            ("bin/app.txt", version.as_bytes()),
        ],
    )
}

struct Releases {
    a: PathBuf,
    b: PathBuf,
    /// Declares what A does.
    c: PathBuf,
}

fn releases() -> &'static Releases {
    static RELEASES: OnceLock<Releases> = OnceLock::new();
    RELEASES.get_or_init(|| {
        let dir = scratch("releases");
        Releases {
            a: package(&dir.join("a"), "1.0.0", "server one", ""),
            b: package(&dir.join("b"), "2.0.0", "server two", ""),
            c: build_package(
                &dir.join("c"),
                &manifest("1.0.0", "").replace("1.0.0", "3.0.0"),
                &[
                    ("bin/server.exe", b"server three"),
                    ("bin/worker.exe", b"worker"),
                ],
            ),
        }
    })
}

fn machine(name: &str) -> Machine {
    Machine::in_scope(name, Scope::Machine)
}

fn store(machine: &Machine) -> Value {
    fs::read_to_string(&machine.service_store)
        .map(|text| serde_json::from_str(&text).unwrap())
        .unwrap_or_else(|_| json!({ "services": [], "history": [] }))
}

/// Changes what the machine holds, as an administrator would, and forgets
/// the history up to here.
fn change(machine: &Machine, change: impl FnOnce(&mut Value)) {
    let mut value = store(machine);
    value["history"] = json!([]);
    change(&mut value);
    fs::create_dir_all(machine.service_store.parent().unwrap()).unwrap();
    fs::write(&machine.service_store, value.to_string()).unwrap();
}

/// The services, by name: registering one again moves it to the end.
fn services(machine: &Machine) -> Vec<Value> {
    let mut services = store(machine)["services"].as_array().unwrap().clone();
    services.sort_by_key(|s| s["config"]["name"].as_str().unwrap().to_string());
    services
}

fn service(machine: &Machine, name: &str) -> Value {
    services(machine)
        .into_iter()
        .find(|s| s["config"]["name"] == name)
        .unwrap_or_else(|| panic!("no service {name}"))
}

fn history(machine: &Machine) -> Vec<String> {
    store(machine)["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|line| line.as_str().unwrap().to_string())
        .collect()
}

fn run_ok(machine: &mut Machine, installer: &Path, args: &[&str]) -> Value {
    let run = machine.run(installer, args);
    assert_eq!(run.exit_code, Some(0), "{}\n{}", run.stdout, run.log_text());
    run.json()
}

const INSTALL: &[&str] = &["install", "--quiet"];

fn codes(document: &Value) -> Vec<String> {
    findings_of(document).into_iter().map(|(c, _)| c).collect()
}

#[test]
fn a_package_installs_upgrades_verifies_and_removes_its_services() {
    let releases = releases();
    let mut machine = machine("services-cycle");
    run_ok(&mut machine, &releases.a, INSTALL);
    let root = machine.install_root();
    let server = service(&machine, SERVER);
    let config = &server["config"];
    assert_eq!(
        config["command_line"],
        format!("\"{}\" run", root.join("bin\\server.exe").display())
    );
    assert_eq!(config["account"], format!("NT SERVICE\\{SERVER}"));
    assert_eq!(config["start"], "automatic");
    assert_eq!(config["display_name"], "Test server");
    assert_eq!(config["preshutdown_ms"], 180_000);
    assert_eq!(config["recovery"]["reset_seconds"], 86_400);
    assert_eq!(config["recovery"]["actions"].as_array().unwrap().len(), 3);
    for name in [SERVER, WORKER, OLD] {
        assert_eq!(service(&machine, name)["state"], "running", "{name}");
    }

    // Nothing to change: nothing is touched, and nothing stops.
    change(&machine, |_| {});
    run_ok(&mut machine, &releases.a, &["repair", "--quiet"]);
    assert!(history(&machine).is_empty(), "{:?}", history(&machine));

    run_ok(&mut machine, &releases.b, INSTALL);
    let server = service(&machine, SERVER);
    assert_eq!(
        server["config"]["command_line"],
        format!(
            "\"{}\" run --data \"{}\"",
            root.join("bin\\server.exe").display(),
            root.join("data dir").display()
        )
    );
    assert_eq!(server["config"]["start"], "delayed");
    assert_eq!(server["config"]["description"], "Serves 2.0.0");
    assert_eq!(server["state"], "running");
    assert_eq!(services(&machine).len(), 2);
    // What depends on a service stops before it and starts after it.
    let order: Vec<String> = history(&machine)
        .into_iter()
        .filter(|line| !line.starts_with("configure"))
        .collect();
    assert_eq!(
        order,
        [
            format!("stop {OLD}"),
            format!("stop {WORKER}"),
            format!("stop {SERVER}"),
            format!("start {SERVER}"),
            format!("start {WORKER}"),
            format!("delete {OLD}"),
        ]
    );

    let verified = run_ok(&mut machine, &releases.b, &["verify"]);
    assert_eq!(verified["counts"]["services_ok"], 2, "{verified}");
    let inspected = run_ok(&mut machine, &releases.b, &["inspect"]);
    assert_eq!(inspected["owned"]["services"][0]["name"], SERVER);
    assert_eq!(inspected["owned"]["services"][0]["state"], "running");
    assert_eq!(inspected["owned"]["services"][0]["start"], "delayed");

    run_ok(&mut machine, &releases.b, &["uninstall", "--quiet"]);
    assert!(services(&machine).is_empty());
    assert!(!root.exists());
}

#[test]
fn what_somebody_chose_for_a_service_survives_an_upgrade() {
    let releases = releases();
    let mut machine = machine("services-choices");
    run_ok(&mut machine, &releases.a, INSTALL);
    change(&machine, |store| {
        for service in store["services"].as_array_mut().unwrap() {
            match service["config"]["name"].as_str().unwrap() {
                SERVER => {
                    service["config"]["start"] = json!("manual");
                    service["config"]["account"] = json!(".\\operator");
                    service["config"]["description"] = json!("edited");
                }
                WORKER => {
                    service["config"]["start"] = json!("disabled");
                    service["state"] = json!("stopped");
                }
                _ => {}
            }
        }
    });
    let outcome = run_ok(&mut machine, &releases.b, INSTALL);
    let server = service(&machine, SERVER);
    assert_eq!(server["config"]["start"], "manual");
    assert_eq!(server["config"]["account"], ".\\operator");
    assert_eq!(server["config"]["description"], "edited");
    assert_eq!(server["state"], "running");
    let worker = service(&machine, WORKER);
    assert_eq!(worker["config"]["start"], "disabled");
    assert_eq!(worker["state"], "stopped");
    // Only the start type and the description are conflicts: B declares
    // others than A did.
    assert_eq!(
        codes(&outcome),
        ["service_setting_preserved", "service_setting_preserved"],
        "{outcome}"
    );
    let inspected = machine.run(&releases.b, &["inspect"]).json();
    let settings: Vec<&Value> = inspected["owned"]["services"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| &s["administrator_settings"])
        .collect();
    assert_eq!(
        settings,
        [
            &json!(["account", "start", "description"]),
            &json!(["start"])
        ],
        "{inspected}"
    );
}

/// The case nobody sees coming: a version happens to declare what somebody
/// had chosen, and the next one declares something else again.
#[test]
fn a_choice_a_version_happened_to_share_is_still_a_choice() {
    let releases = releases();
    let mut machine = machine("services-shared-choice");
    run_ok(&mut machine, &releases.a, INSTALL);
    let untouched = machine.run(&releases.a, &["inspect"]).json();
    for service in untouched["owned"]["services"].as_array().unwrap() {
        assert_eq!(service["administrator_settings"], json!([]), "{untouched}");
    }
    let vault = json!({
        "state": "running",
        "config": {
            "name": "Vault", "display_name": "Vault", "description": "",
            "command_line": "C:\\Vault\\vault.exe", "account": "LocalSystem",
            "start": "automatic", "depends_on": [], "preshutdown_ms": 0, "sid_type": 0,
            "recovery": { "reset_seconds": 0, "reboot_message": "", "command": "", "actions": [] },
        },
    });
    let recovery = json!({
        "reset_seconds": 60, "reboot_message": "", "command": "", "on_error_exit": true,
        "actions": [{ "kind": "restart", "delay_ms": 300_000 }],
    });
    let mut sample = json!(null);
    change(&machine, |store| {
        let services = store["services"].as_array_mut().unwrap();
        let server = services
            .iter_mut()
            .find(|s| s["config"]["name"] == SERVER)
            .unwrap();
        server["config"]["start"] = json!("delayed");
        server["config"]["depends_on"] = json!(["Vault"]);
        server["config"]["recovery"]["on_error_exit"] = recovery["on_error_exit"].clone();
        server["config"]["recovery"]["reset_seconds"] = recovery["reset_seconds"].clone();
        sample = server["config"]["recovery"].clone();
        services.push(vault);
    });
    for installer in [&releases.b, &releases.b, &releases.c] {
        run_ok(&mut machine, installer, INSTALL);
        let server = service(&machine, SERVER);
        assert_eq!(server["config"]["start"], "delayed");
        assert_eq!(server["config"]["depends_on"], json!(["Vault"]));
        assert_eq!(server["config"]["recovery"], sample);
        assert_eq!(server["state"], "running");
    }
}

/// An administrator chooses at installation and later, by the command line
/// alone; the password reaches Windows and nothing else.
#[test]
fn an_administrator_chooses_an_account_and_a_start_type_on_the_command_line() {
    const SECRET: &str = "Zażółć-9f3!x y";
    let releases = releases();
    let dir = scratch("choices");
    let file = dir.join("password.txt");
    fs::write(&file, format!("\u{feff}{SECRET}\r\n")).unwrap();
    let wrong = dir.join("wrong.txt");
    fs::write(&wrong, "not it").unwrap();
    let file = file.display().to_string();
    let wrong = wrong.display().to_string();
    let mut machine = machine("services-command-line");
    change(&machine, |store| {
        store["services"] = json!([]);
        store["passwords"] = json!({ "CONTOSO\\sql": SECRET, "CONTOSO\\new": SECRET });
    });
    let account = ["--service", SERVER, "account", "CONTOSO\\sql"];

    // Refused before anything exists.
    for (args, code) in [
        (
            vec!["--service", "Nobody", "start", "manual"],
            "service_unknown",
        ),
        (
            vec!["--service", SERVER, "colour", "red"],
            "service_setting_unknown",
        ),
        (
            vec!["--service", SERVER, "start", "soon"],
            "service_value_invalid",
        ),
        (
            vec!["--service", SERVER, "account", "sql"],
            "service_value_invalid",
        ),
        (account.to_vec(), "service_password_required"),
        (
            vec!["--service", SERVER, "password-file", &file],
            "service_value_invalid",
        ),
        (
            vec![
                "--service",
                SERVER,
                "password-file",
                "\\\\host\\share\\p.txt",
            ],
            "service_password_file_invalid",
        ),
        (
            [
                &account[..],
                &["--service", SERVER, "password-file", &wrong],
            ]
            .concat(),
            "service_account_refused",
        ),
    ] {
        let run = machine.run(&releases.a, &[INSTALL, &args].concat());
        assert_eq!(run.json()["code"], code, "{args:?} {}", run.stdout);
        assert!(services(&machine).is_empty(), "{args:?}");
        assert!(!machine.install_root().exists(), "{args:?}");
    }

    // Chosen at installation; a run that fails takes the right back.
    let chosen = [
        INSTALL,
        &account,
        &["--service", SERVER, "password-file", &file],
        &["--service", WORKER, "start", "disabled"],
    ]
    .concat();
    let failed = machine.run(
        &releases.a,
        &[&chosen[..], &["--fault", "before_commit:fail"]].concat(),
    );
    assert_eq!(failed.json()["outcome"], "rolled_back", "{}", failed.stdout);
    assert!(services(&machine).is_empty());
    assert_eq!(store(&machine)["logon_rights"], json!([]));
    run_ok(&mut machine, &releases.a, &chosen);
    assert_eq!(
        service(&machine, SERVER)["config"]["account"],
        "CONTOSO\\sql"
    );
    assert_eq!(service(&machine, SERVER)["state"], "running");
    assert_eq!(service(&machine, WORKER)["config"]["start"], "disabled");
    assert_eq!(service(&machine, WORKER)["state"], "stopped");
    assert_eq!(store(&machine)["logon_rights"], json!(["CONTOSO\\sql"]));

    // An upgrade that says nothing, as a package manager's does.
    run_ok(&mut machine, &releases.b, INSTALL);
    assert_eq!(
        service(&machine, SERVER)["config"]["account"],
        "CONTOSO\\sql"
    );
    assert_eq!(service(&machine, WORKER)["config"]["start"], "disabled");

    // Nobody can give the password of the old account back to a service, so
    // a run does not take it away; a new password of the same one is fine.
    for args in [
        ["--service", SERVER, "account", "default"],
        ["--service", SERVER, "account", "local-service"],
    ] {
        let run = machine.run(&releases.b, &[INSTALL, &args].concat());
        assert_eq!(
            run.json()["code"],
            "service_account_not_reversible",
            "{}",
            run.stdout
        );
        assert_eq!(service(&machine, SERVER)["state"], "running");
    }
    change(&machine, |_| {});
    run_ok(
        &mut machine,
        &releases.b,
        &[INSTALL, &["--service", SERVER, "password-file", &file]].concat(),
    );
    assert!(!history(&machine).is_empty(), "the password was written");
    assert_eq!(service(&machine, SERVER)["state"], "running");

    // The same version, and a setting given back.
    let outcome = run_ok(
        &mut machine,
        &releases.b,
        &["repair", "--quiet", "--service", WORKER, "start", "default"],
    );
    assert_eq!(service(&machine, WORKER)["config"]["start"], "automatic");
    assert_eq!(codes(&outcome), ["service_setting_reset"], "{outcome}");
    let inspected = machine.run(&releases.b, &["inspect"]).json();
    assert_eq!(
        inspected["owned"]["services"][0]["administrator_settings"],
        json!(["account"])
    );
    assert_eq!(
        inspected["owned"]["services"][1]["administrator_settings"],
        json!([])
    );

    // Not in the state database, the logs or anything else the run wrote.
    let mut folders = vec![machine.state_dir()];
    let needles = [
        SECRET.as_bytes().to_vec(),
        SECRET.encode_utf16().flat_map(u16::to_le_bytes).collect(),
    ];
    let mut read = 0;
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            let bytes = fs::read(&path).unwrap();
            read += 1;
            for needle in &needles {
                assert!(
                    !bytes.windows(needle.len()).any(|w| w == &needle[..]),
                    "{} holds the password",
                    path.display()
                );
            }
        }
    }
    assert!(read > 1);
}

/// With its password at hand, a service of an account that has one can be
/// carried over from another installer.
#[test]
fn an_account_with_a_password_is_carried_over_when_the_password_is_given() {
    let mut machine = machine("services-legacy-password");
    let dir = scratch("legacy-password");
    seed_legacy(&machine, &dir, |service| {
        service["config"]["account"] = json!("CONTOSO\\sql")
    });
    let file = dir.join("password.txt");
    fs::write(&file, "secret").unwrap();
    let file = file.display().to_string();
    let args = [
        INSTALL,
        &["--service", SERVER, "account", "CONTOSO\\sql"],
        &["--service", SERVER, "password-file", &file],
    ]
    .concat();
    run_ok(&mut machine, migrating(), &args);
    let server = service(&machine, SERVER);
    assert_eq!(server["config"]["account"], "CONTOSO\\sql");
    assert_eq!(server["config"]["start"], "manual");
    assert_eq!(server["state"], "running");
}

/// An account with a password is never taken from a service, wherever its
/// program goes, and a run that is finished without the password it was
/// given is undone.
#[test]
fn an_accounts_password_that_nobody_can_give_stops_the_run_or_undoes_it() {
    let releases = releases();
    let dir = scratch("password-gone");
    let moved = build_package(
        &dir.join("moved"),
        &manifest("2.0.0", "").replacen("bin/server.exe", "bin/new/server.exe", 1),
        &[
            ("bin/new/server.exe", b"server two"),
            ("bin/worker.exe", b"worker"),
        ],
    );
    let mut machine = machine("services-password-gone");
    run_ok(&mut machine, &releases.a, INSTALL);
    change(&machine, |store| {
        let services = store["services"].as_array_mut().unwrap();
        let server = services
            .iter_mut()
            .find(|s| s["config"]["name"] == SERVER)
            .unwrap();
        server["config"]["account"] = json!("CONTOSO\\sql");
    });
    let before = services(&machine);
    let run = machine.run(
        &moved,
        &[INSTALL, &["--service", SERVER, "account", "local-system"]].concat(),
    );
    assert_eq!(
        run.json()["code"],
        "service_account_not_reversible",
        "{}",
        run.stdout
    );
    assert_eq!(services(&machine), before);

    let file = dir.join("password.txt");
    fs::write(&file, "new secret").unwrap();
    let file = file.display().to_string();
    let run = machine.run(
        &moved,
        &[
            INSTALL,
            &["--service", SERVER, "password-file", &file],
            &["--fault", "after_applied@1:crash"],
        ]
        .concat(),
    );
    assert!(run.log_has("[fault_injected]"), "{}", run.log_text());
    let outcome = run_ok(&mut machine, &moved, INSTALL);
    assert_eq!(outcome["recovery"]["operations_reapplied"], 0, "{outcome}");
    let server = service(&machine, SERVER);
    assert_eq!(server["config"]["account"], "CONTOSO\\sql");
    assert_eq!(server["state"], "running");

    // Switched off by the run: not started once more first.
    change(&machine, |_| {});
    run_ok(
        &mut machine,
        &moved,
        &[INSTALL, &["--service", WORKER, "start", "disabled"]].concat(),
    );
    assert_eq!(service(&machine, WORKER)["state"], "stopped");
    assert!(!history(&machine).contains(&format!("start {WORKER}")));
}

/// An uninstaller that forgets its service leaves one that would keep its
/// name for good.
#[test]
fn a_service_the_old_uninstaller_left_is_deleted_and_continued() {
    use tigersetup_engine::win::registry::{self, Data, KeyPath};
    for name in ["OldServer", SERVER] {
        let mut machine = machine("services-legacy-left");
        let dir = scratch("legacy-left");
        seed_legacy(&machine, &dir, |service| {
            service["config"]["name"] = json!(name);
        });
        let key = KeyPath::parse(LEGACY_KEY).unwrap();
        let left = fs::read_to_string(&machine.service_store)
            .unwrap()
            .replace("\"running\"", "\"stopped\"");
        fs::write(dir.join("empty.json"), left).unwrap();
        let Data::String(command) =
            registry::read_value(&machine.roots(), &key, "QuietUninstallString")
                .unwrap()
                .unwrap()
        else {
            panic!("no command");
        };
        let command = format!(
            "{command} & rmdir /s /q \"{}\"",
            dir.join("Old Server").display()
        );
        registry::write_value(
            &machine.roots(),
            &key,
            "QuietUninstallString",
            &Data::String(command),
        )
        .unwrap();
        let run = machine.run(migrating(), INSTALL);
        assert!(run.success, "{name}: {}\n{}", run.stdout, run.log_text());
        assert!(run.log_has("[legacy_service_deleted]"), "{name}");
        assert!(
            !store(&machine).to_string().contains("Old Server"),
            "{name}"
        );
        let server = service(&machine, SERVER);
        assert_eq!(server["config"]["start"], "manual", "{name}");
        assert_eq!(server["state"], "running", "{name}");
    }
}

const LEGACY_KEY: &str = "HKLM\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\OldServer";

/// An installation another installer made: its service, elsewhere and under
/// another name, and an uninstaller that takes everything away.
fn seed_legacy(machine: &Machine, dir: &Path, change_service: impl FnOnce(&mut Value)) {
    use tigersetup_engine::win::registry::{self, Data, KeyPath};
    let root = dir.join("Old Server");
    fs::create_dir_all(&root).unwrap();
    let program = root.join("server.exe");
    fs::write(&program, b"old").unwrap();
    let mut service = json!({
        "state": "running",
        "config": {
            "name": "OldServer", "display_name": "Old", "description": "Old text",
            // As such installers write it: a space, and no quotes.
            "command_line": format!("{} run --root D:\\Data", program.display()),
            "account": "LocalSystem", "start": "manual",
            "depends_on": ["RemovedToo"], "preshutdown_ms": 180_000, "sid_type": 0,
            "recovery": { "reset_seconds": 0, "reboot_message": "", "command": "", "actions": [] },
        },
        "extras": { "access": "D:(A;;GA;;;BA)", "privileges": [], "environment": null },
    });
    change_service(&mut service);
    change(machine, |store| store["services"] = json!([service]));
    let empty = dir.join("empty.json");
    fs::write(&empty, r#"{"services":[],"history":[]}"#).unwrap();
    let key = KeyPath::parse(LEGACY_KEY).unwrap();
    let roots = machine.roots();
    registry::create_key(&roots, &key).unwrap();
    let command = format!(
        "\"{}\\System32\\cmd.exe\" /c copy /y {} {} & reg delete HKCU\\{}\\{}\\{} /f",
        std::env::var("SystemRoot").unwrap(),
        empty.display(),
        machine.service_store.display(),
        machine.registry_prefix,
        key.hive.as_str(),
        key.subkey
    );
    for (name, value) in [
        ("QuietUninstallString", command),
        ("InstallLocation", root.display().to_string()),
    ] {
        registry::write_value(&roots, &key, name, &Data::String(value)).unwrap();
    }
}

fn migrating() -> &'static PathBuf {
    static PACKAGE: OnceLock<PathBuf> = OnceLock::new();
    PACKAGE.get_or_init(|| {
        let replaces = format!(
            r#"replaces = {{ name = "OldServer", account = "local-system" }}

[[services]]
name = "{WORKER}""#
        );
        let text = manifest("1.0.0", "")
            .replace(&format!("\n[[services]]\nname = \"{WORKER}\""), &replaces);
        let text = format!(
            "{text}\n[legacy]\ninstaller_type = \"nsis\"\nregistration_key = \"OldServer\"\n"
        );
        build_package(
            &scratch("migrating"),
            &text,
            &[
                ("bin/server.exe", b"server one"),
                ("bin/worker.exe", b"worker"),
            ],
        )
    })
}

/// The old installer deletes its service; what somebody made of it is
/// carried to the new one, what the old installer had given it is not, and
/// a run that fails in between loses nothing.
#[test]
fn a_service_of_another_installer_is_carried_over() {
    let mut machine = machine("services-legacy");
    seed_legacy(&machine, &scratch("legacy-old"), |_| {});
    let failed = machine.run(
        migrating(),
        &["install", "--quiet", "--fault", "before_commit:fail"],
    );
    assert_eq!(failed.json()["outcome"], "rolled_back", "{}", failed.stdout);
    assert!(services(&machine).is_empty(), "the old installer's is gone");
    assert!(!machine.key_exists(LEGACY_KEY));

    let outcome = run_ok(&mut machine, migrating(), INSTALL);
    let server = service(&machine, SERVER);
    let program = machine.install_root().join("bin\\server.exe");
    assert_eq!(
        server["config"]["command_line"],
        format!("\"{}\" run --root D:\\Data", program.display())
    );
    assert_eq!(server["config"]["start"], "manual");
    assert_eq!(server["config"]["account"], format!("NT SERVICE\\{SERVER}"));
    assert_eq!(server["config"]["display_name"], "Test server");
    assert_eq!(server["config"]["depends_on"], json!([]));
    assert_ne!(server["config"]["recovery"]["actions"], json!([]));
    assert_eq!(server["extras"]["access"], "D:(A;;GA;;;BA)");
    assert_eq!(server["state"], "running");
    assert_eq!(
        codes(&outcome),
        ["service_setting_preserved", "service_setting_preserved"],
        "{outcome}"
    );
    // Taken over once: a service somebody deletes later is a new one.
    change(&machine, |store| {
        store["services"]
            .as_array_mut()
            .unwrap()
            .retain(|s| s["config"]["name"] != SERVER);
    });
    run_ok(&mut machine, migrating(), &["repair", "--quiet"]);
    assert_eq!(service(&machine, SERVER)["config"]["start"], "automatic");
}

/// Whatever would keep the product from taking the service over is found
/// while the old installation is still whole.
#[test]
fn a_service_that_cannot_be_carried_over_stops_the_run_before_the_old_uninstaller() {
    for (name, code, seed) in [
        (
            "account",
            "service_credentials_required",
            (|service| service["config"]["account"] = json!("CONTOSO\\sql")) as fn(&mut Value),
        ),
        ("stranger", "service_name_in_use", |service| {
            service["config"]["command_line"] = json!("C:\\Other\\server.exe run")
        }),
    ] {
        let mut machine = machine(&format!("services-legacy-{name}"));
        seed_legacy(&machine, &scratch(&format!("legacy-{name}")), seed);
        let before = services(&machine);
        let run = machine.run(migrating(), INSTALL);
        assert_ne!(run.exit_code, Some(0), "{}", run.stdout);
        assert_eq!(run.json()["code"], code, "{}", run.stdout);
        assert_eq!(services(&machine), before);
        assert!(machine.key_exists(LEGACY_KEY), "nothing was uninstalled");
        assert!(!machine.install_root().exists());
    }
}

/// An installer that registered the service by a script left no record of
/// it; the service is known by the program it runs.
#[test]
fn a_service_a_script_registered_is_adopted_with_its_settings() {
    let releases = releases();
    let plain = scratch("plain");
    let without = manifest("0.9.0", "");
    let without = &without[..without.find("[[services]]").unwrap()];
    let plain = build_package(
        &plain,
        without,
        &[("bin/server.exe", b"server zero"), ("bin/app.txt", b"0")],
    );
    let mut machine = machine("services-adopt");
    run_ok(&mut machine, &plain, INSTALL);
    let program = machine.install_root().join("bin\\server.exe");
    change(&machine, |store| {
        store["services"] = json!([{
            "state": "running",
            "config": {
                "name": SERVER, "display_name": "By script", "description": "",
                "command_line": format!("\"{}\" run --root D:\\Data", program.display()),
                "account": "NT AUTHORITY\\LocalService", "start": "automatic",
                "depends_on": [], "preshutdown_ms": 10000, "sid_type": 0,
                "recovery": {
        "reset_seconds": 0, "reboot_message": "", "command": "", "actions": [],
                    "on_error_exit": false },
            },
        }]);
    });
    let before = services(&machine);

    // A run that fails gives it back as the script left it.
    let failed = machine.run(
        &releases.a,
        &["install", "--quiet", "--fault", "before_commit:fail"],
    );
    assert_eq!(failed.json()["outcome"], "rolled_back", "{}", failed.stdout);
    assert_eq!(services(&machine), before);

    run_ok(&mut machine, &releases.a, INSTALL);
    let server = service(&machine, SERVER);
    assert_eq!(server["state"], "running");
    assert_eq!(server["config"]["display_name"], "Test server");
    assert_eq!(server["config"]["account"], "NT AUTHORITY\\LocalService");
    assert_eq!(
        server["config"]["command_line"],
        format!("\"{}\" run --root D:\\Data", program.display())
    );
    run_ok(&mut machine, &releases.a, &["uninstall", "--quiet"]);
    assert!(services(&machine).is_empty());
}

#[test]
fn a_strangers_service_is_never_touched() {
    let releases = releases();
    let mut machine = machine("services-stranger");
    let stranger = json!({
        "state": "running",
        "config": {
            "name": SERVER, "display_name": "Other", "description": "",
            "command_line": "C:\\Other\\server.exe run",
            "account": "LocalSystem", "start": "automatic",
            "depends_on": [], "preshutdown_ms": 10000, "sid_type": 0,
            "recovery": {
    "reset_seconds": 0, "reboot_message": "", "command": "", "actions": [],
                    "on_error_exit": false },
        },
    });
    change(&machine, |store| {
        store["services"] = json!([stranger.clone()]);
    });
    let refused = machine.run(&releases.a, INSTALL);
    assert_eq!(refused.json()["code"], "service_name_in_use");
    assert!(!machine.install_root().exists());
    assert!(history(&machine).is_empty());

    // One that took the name after the installation is left by an uninstall.
    change(&machine, |store| store["services"] = json!([]));
    run_ok(&mut machine, &releases.a, INSTALL);
    change(&machine, |store| {
        let services = store["services"].as_array_mut().unwrap();
        services.retain(|s| s["config"]["name"] != SERVER);
        services.push(stranger.clone());
    });
    let verified = machine.run(&releases.a, &["verify"]).json();
    assert!(codes(&verified).contains(&"service_program_changed".to_string()));
    let outcome = run_ok(&mut machine, &releases.a, &["uninstall", "--quiet"]);
    assert!(codes(&outcome).contains(&"service_changed_preserved".to_string()));
    assert_eq!(services(&machine), [stranger]);
}

#[test]
fn a_missing_service_is_found_and_repaired() {
    let releases = releases();
    let mut machine = machine("services-repair");
    run_ok(&mut machine, &releases.a, INSTALL);
    let before = services(&machine);
    change(&machine, |store| {
        let services = store["services"].as_array_mut().unwrap();
        services.retain(|s| s["config"]["name"] != WORKER);
    });
    let verified = machine.run(&releases.a, &["verify"]).json();
    assert_eq!(codes(&verified), ["service_missing"], "{verified}");
    let outcome = run_ok(&mut machine, &releases.a, &["repair", "--quiet"]);
    assert_eq!(codes(&outcome), ["service_repaired"], "{outcome}");
    assert_eq!(services(&machine), before);
}

#[test]
fn a_running_service_of_somebody_else_that_depends_on_ours_stops_the_run_first() {
    let releases = releases();
    let mut machine = machine("services-dependent");
    run_ok(&mut machine, &releases.a, INSTALL);
    change(&machine, |store| {
        let mut other = store["services"][0].clone();
        other["config"]["name"] = json!("Other");
        other["config"]["command_line"] = json!("C:\\Other\\other.exe");
        other["config"]["depends_on"] = json!([SERVER]);
        store["services"].as_array_mut().unwrap().push(other);
    });
    let refused = machine.run(&releases.b, INSTALL);
    assert_eq!(refused.json()["code"], "service_dependents_running");
    assert!(history(&machine).is_empty(), "{:?}", history(&machine));
}

/// A new version whose service does not start is not an installation: the
/// old one comes back, and runs.
#[test]
fn a_service_that_does_not_start_rolls_the_upgrade_back() {
    let releases = releases();
    let mut machine = machine("services-broken");
    run_ok(&mut machine, &releases.a, INSTALL);
    let before = services(&machine);
    change(&machine, |store| store["start_fails_for"] = json!("two"));
    let failed = machine.run(&releases.b, INSTALL);
    let outcome = failed.json();
    assert_eq!(outcome["outcome"], "rolled_back", "{outcome}");
    assert_eq!(outcome["code"], "service_start_failed", "{outcome}");
    assert_eq!(services(&machine), before);

    // One that cannot start any more is reported, and the version that
    // replaces it is started although the old one no longer ran.
    change(&machine, |store| store["start_fails_for"] = json!("one"));
    let crashed = machine.run(
        &releases.b,
        &["install", "--quiet", "--fault", "after_applied@6:crash"],
    );
    assert!(!crashed.success);
    let c = package(&scratch("c"), "3.0.0", "server three", "");
    let outcome = run_ok(&mut machine, &c, INSTALL);
    assert_eq!(outcome["recovery"]["direction"], "rollback", "{outcome}");
    assert!(codes(&outcome).contains(&"service_not_restarted".to_string()));
    assert_eq!(service(&machine, SERVER)["state"], "running");
    assert_eq!(service(&machine, SERVER)["config"]["start"], "delayed");
}

/// A recovery that brings the installed version back without its service is
/// followed by a run that has nothing else to do: it starts the service, and
/// says so when it cannot.
#[test]
fn a_run_with_nothing_else_to_do_starts_what_a_recovery_could_not() {
    let releases = releases();
    let mut machine = machine("services-wanted");
    run_ok(&mut machine, &releases.a, INSTALL);
    change(&machine, |store| store["start_fails_for"] = json!("one"));
    for command in ["repair", "install"] {
        change(&machine, |store| {
            for service in store["services"].as_array_mut().unwrap() {
                service["state"] = json!("running");
            }
        });
        let crashed = machine.run(
            &releases.b,
            &["install", "--quiet", "--fault", "after_applied@6:crash"],
        );
        assert!(!crashed.success);
        change(&machine, |_| {});
        let outcome = machine.run(&releases.a, &[command, "--quiet"]).json();
        assert_eq!(outcome["recovery"]["direction"], "rollback", "{outcome}");
        assert_eq!(outcome["code"], "service_start_failed", "{outcome}");
    }
}

/// An action may start a held service — to talk to it, say. It is stopped
/// again before the files it runs from are touched.
#[test]
fn a_service_an_action_started_is_stopped_before_the_files_change() {
    let releases = releases();
    let dir = scratch("fence");
    fs::create_dir_all(dir.join("b")).unwrap();
    fs::write(
        dir.join("b").join("start.ps1"),
        format!(
            r#"$path = $env:TIGERSETUP_TEST_SERVICE_STORE
$store = Get-Content -Raw -LiteralPath $path | ConvertFrom-Json
($store.services | Where-Object {{ $_.config.name -eq '{SERVER}' }}).state = 'running'
$store.history += 'action'
[IO.File]::WriteAllText($path, ($store | ConvertTo-Json -Depth 9))
"#
        ),
    )
    .unwrap();
    let b = package(
        &dir.join("b"),
        "2.0.0",
        "server two",
        r#"
[[actions]]
name = "talk"
phase = "pre-install"
kind = "powershell"
source = "start.ps1"
"#,
    );
    let mut machine = machine("services-fence");
    run_ok(&mut machine, &releases.a, INSTALL);
    change(&machine, |_| {});
    run_ok(&mut machine, &b, INSTALL);
    let lines: Vec<String> = history(&machine)
        .into_iter()
        .filter(|line| line == "action" || line.ends_with(&format!(" {SERVER}")))
        .collect();
    assert_eq!(
        lines,
        [
            format!("stop {SERVER}"),
            "action".to_string(),
            format!("stop {SERVER}"),
            format!("start {SERVER}")
        ]
    );
}

/// Runs `check` for every scenario, a few machines at a time.
fn in_parallel<T: Sync>(scenarios: &[T], check: impl Fn(&T) + Sync) {
    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(scenario) = scenarios.get(next.fetch_add(1, Ordering::Relaxed)) {
                    check(scenario);
                }
            });
        }
    });
}

/// How many operations a completed run applied.
fn operations(run: &Run) -> i64 {
    let count = run
        .log_text()
        .lines()
        .filter(|line| line.contains("[operation_applied]"))
        .count();
    assert!(count > 0, "{}", run.log_text());
    count as i64
}

/// An upgrade interrupted at any operation ends as A or as B: the run fails
/// and rolls back, the process dies and the same package finishes the work,
/// or it dies and another package undoes it, dying once more on the way.
#[test]
fn an_upgrade_interrupted_anywhere_ends_as_one_version_or_the_other() {
    let releases = releases();
    let mut reference = machine("services-reference");
    run_ok(&mut reference, &releases.a, INSTALL);
    let b = reference.run(&releases.b, INSTALL);
    assert!(b.success, "{}", b.stdout);
    let last = b
        .log_text()
        .lines()
        .filter(|line| line.contains("[operation_applied]"))
        .filter_map(|line| {
            line.split(" sequence=")
                .nth(1)?
                .split(' ')
                .next()?
                .parse()
                .ok()
        })
        .max()
        .unwrap_or(operations(&b));

    let mut scenarios = Vec::new();
    for sequence in 1..=last {
        // A keep is never walked, so no fault reaches it.
        if !b.log_text().contains(&format!(" sequence={sequence} ")) {
            continue;
        }
        for point in ["after_applying", "after_applied"] {
            for how in ["fail", "forward", "rollback"] {
                scenarios.push((format!("{point}@{sequence}"), how));
            }
        }
    }
    in_parallel(&scenarios, |(point, how)| {
        let label = format!("{point} {how}");
        let mut machine = machine("services-fault");
        run_ok(&mut machine, &releases.a, INSTALL);
        let before = services(&machine);
        let action = if *how == "fail" { "fail" } else { "crash" };
        let fault = format!("{point}:{action}");
        let run = machine.run(&releases.b, &["install", "--quiet", "--fault", &fault]);
        assert!(run.log_has("[fault_injected]"), "{label}: {}", run.stdout);
        let expect_a = *how != "forward";
        match *how {
            "fail" => assert_eq!(run.json()["outcome"], "rolled_back", "{label}"),
            "forward" => {
                let outcome = run_ok(&mut machine, &releases.b, INSTALL);
                assert_eq!(outcome["recovery"]["direction"], "forward", "{label}");
            }
            _ => {
                let again = machine.run(
                    &releases.a,
                    &["install", "--quiet", "--fault", "after_rollback_undo:crash"],
                );
                assert!(again.log_has("[fault_injected]"), "{label}");
                let outcome = run_ok(&mut machine, &releases.a, INSTALL);
                assert_eq!(outcome["recovery"]["direction"], "rollback", "{label}");
            }
        }
        let server = fs::read(machine.install_root().join("bin\\server.exe")).unwrap();
        if expect_a {
            assert_eq!(services(&machine), before, "{label}\n{}", run.log_text());
            assert_eq!(server, b"server one", "{label}");
        } else {
            assert_eq!(services(&machine).len(), 2, "{label}");
            for name in [SERVER, WORKER] {
                let service = service(&machine, name);
                assert_eq!(service["state"], "running", "{label} {name}");
                assert_ne!(service["config"]["start"], "manual", "{label} {name}");
            }
            assert_eq!(server, b"server two", "{label}");
        }
        let owner = if expect_a { &releases.a } else { &releases.b };
        run_ok(&mut machine, owner, &["verify"]);
    });
}

/// A first installation interrupted anywhere leaves no service behind, and
/// an uninstall interrupted anywhere leaves the product whole or absent.
#[test]
fn an_installation_or_uninstall_interrupted_anywhere_is_whole_or_absent() {
    let releases = releases();
    let mut reference = machine("services-reference-2");
    let install = reference.run(&releases.a, INSTALL);
    let uninstall = reference.run(&releases.a, &["uninstall", "--quiet"]);
    let mut scenarios = Vec::new();
    for (command, run) in [("install", &install), ("uninstall", &uninstall)] {
        for sequence in 1..=operations(run) {
            for point in ["after_applying", "after_applied"] {
                for action in ["fail", "crash"] {
                    scenarios.push((command, format!("{point}@{sequence}:{action}")));
                }
            }
        }
    }
    in_parallel(&scenarios, |(command, fault)| {
        let label = format!("{command} {fault}");
        let mut machine = machine("services-fault-2");
        if *command == "uninstall" {
            run_ok(&mut machine, &releases.a, INSTALL);
        }
        let before = services(&machine);
        let run = machine.run(&releases.a, &[command, "--quiet", "--fault", fault]);
        assert!(run.log_has("[fault_injected]"), "{label}: {}", run.stdout);
        if fault.ends_with("fail") {
            assert_eq!(run.json()["outcome"], "rolled_back", "{label}");
            assert_eq!(services(&machine), before, "{label}\n{}", run.log_text());
            return;
        }
        run_ok(&mut machine, &releases.a, &[command, "--quiet"]);
        let expected = if *command == "install" { 3 } else { 0 };
        let now = services(&machine);
        assert_eq!(now.len(), expected, "{label}");
        for service in now {
            assert_eq!(service["state"], "running", "{label} {service}");
        }
    });
}
