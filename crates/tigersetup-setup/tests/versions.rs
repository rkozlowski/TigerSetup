//! A package version through its whole life: the text the package declares is
//! the text the machine records, and what a run does with an installation is
//! decided by what the two versions mean.

mod common;

use std::path::PathBuf;

use common::*;
use tigersetup_engine::win::registry::Data;

fn package(name: &str, version: &str) -> PathBuf {
    let dir = scratch(&format!("versions-{name}-{version}"));
    build_small_package(
        &dir,
        &format!(
            r#"[package]
id = "{PRODUCT_ID}"
name = "{PRODUCT_NAME}"
version = "{version}"
publisher = "IT Tiger"

[install]
scopes = ["user"]

[[files]]
source = "payload/**"
"#
        ),
    )
}

struct Life {
    machine: Machine,
    name: &'static str,
}

impl Life {
    fn new(name: &'static str) -> Life {
        Life {
            machine: Machine::new(name),
            name,
        }
    }

    /// Installs `version` over whatever is there and returns the outcome's
    /// code and the kind of transaction it ran, `None` for no transaction.
    fn install(&mut self, version: &str) -> (String, Option<String>) {
        let installer = package(self.name, version);
        assert!(
            installer.ends_with(format!("{PRODUCT_NAME}-{version}-Setup.exe")),
            "{}",
            installer.display()
        );
        let run = self
            .machine
            .run(&installer, &["install", "--quiet", "--scope", "user"]);
        assert_eq!(run.exit_code, Some(0), "{}\n{}", run.stdout, run.log_text());
        let outcome = run.json();
        assert_eq!(
            self.machine
                .read_value(&self.machine.registration_key(), "DisplayVersion"),
            Some(Data::String(version.to_string())),
            "Add/Remove Programs shows the version as the package wrote it"
        );
        assert_eq!(outcome["installation"]["version"], version, "{outcome}");
        (
            outcome["code"].as_str().unwrap().to_string(),
            outcome["transaction"]["kind"].as_str().map(str::to_string),
        )
    }
}

#[test]
fn a_pre_release_is_upgraded_to_its_release_and_to_a_four_part_version() {
    let mut life = Life::new("suffix");
    let kind = |(_, kind): (String, Option<String>)| kind.unwrap();
    assert_eq!(kind(life.install("1.2.3-beta.1")), "install");
    assert_eq!(kind(life.install("1.2.3-beta.2")), "upgrade");
    assert_eq!(kind(life.install("1.2.3")), "upgrade");
    assert_eq!(kind(life.install("1.2.3.4-rc.1")), "upgrade");
    assert_eq!(kind(life.install("1.2.3.4")), "upgrade");

    let key = life.machine.registration_key();
    assert_eq!(
        life.machine.read_value(&key, "VersionMajor"),
        Some(Data::Dword(1))
    );
    assert_eq!(
        life.machine.read_value(&key, "VersionMinor"),
        Some(Data::Dword(2))
    );
}

#[test]
fn the_same_version_written_another_way_is_a_reinstall_that_takes_the_new_text() {
    let mut life = Life::new("revision-zero");
    assert_eq!(life.install("1.2.3").1.as_deref(), Some("install"));
    assert_eq!(life.install("1.2.3").0, "already_installed");

    assert_eq!(life.install("1.2.3.0").1.as_deref(), Some("reinstall"));
    assert_eq!(life.install("1.2.3.0").0, "already_installed");

    let three_part = package("revision-zero", "1.2.3");
    let repair = life
        .machine
        .run(&three_part, &["repair", "--quiet", "--scope", "user"]);
    assert_eq!(repair.exit_code, Some(0), "{}", repair.stdout);
    assert_eq!(repair.json()["transaction"]["kind"], "repair");
    assert_eq!(repair.json()["installation"]["version"], "1.2.3");
}

/// A console window's own `cmd` hands the program it starts the redirected
/// file and nothing for standard error, so the program attaches to the
/// console — which must not cost it the file.
#[test]
fn output_redirected_in_a_console_window_reaches_its_file() {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let installer = package("redirected", "1.0.0");
    let dir = installer.parent().unwrap();
    let script = dir.join("redirected.cmd");
    std::fs::write(
        &script,
        format!(
            "@\"{}\" verify --scope user --json > \"%~dp0verify.json\" 2> CON\r\n",
            installer.display()
        ),
    )
    .unwrap();
    // The console is the script's own, hidden, not the test runner's.
    let status = std::process::Command::new("cmd.exe")
        .arg("/c")
        .arg(&script)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .unwrap();
    let written = std::fs::read_to_string(dir.join("verify.json")).unwrap();
    assert!(written.contains("\"status\""), "{status}: {written:?}");
}
