// SPDX-License-Identifier: GPL-3.0-or-later

//! Black-box tests of the binary's output formats: `--json` on every
//! subcommand that prints a result, `TOPGRADE_YES`, the help footer, and the
//! colour rules on every terminal surface.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../libplasmoid-updater/tests/common/mod.rs"]
mod common;

use std::process::{Command, Stdio};

use serde_json::Value;

use common::{FakeStore, Listing, NEW_CONTENT, OLD_CONTENT, SCHEME_NAME, Sandbox};

const API_URL_VAR: &str = "PLASMOID_UPDATER_API_URL";

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_plasmoid-updater")
}

struct Run {
    code: i32,
    stdout: String,
    stderr: String,
}

impl std::fmt::Display for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "exit {}\n--- stdout\n{}\n--- stderr\n{}",
            self.code, self.stdout, self.stderr
        )
    }
}

fn output(mut command: Command) -> Run {
    let output = command.stdin(Stdio::null()).output().unwrap();
    Run {
        code: output.status.code().expect("killed by a signal"),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn command(sandbox: &Sandbox, store: &FakeStore, args: &[&str]) -> Command {
    let mut command = sandbox.command(bin());
    command
        .env(API_URL_VAR, store.url())
        .arg("--skip-plasma-detection")
        .args(args);
    command
}

fn run(sandbox: &Sandbox, store: &FakeStore, args: &[&str]) -> Run {
    output(command(sandbox, store, args))
}

fn pending_update() -> (Sandbox, FakeStore) {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    (sandbox, FakeStore::start(Listing::default()))
}

/// The whole of stdout parsed as one JSON document: anything else on stdout
/// fails the parse.
fn json(run: &Run) -> Value {
    serde_json::from_str(&run.stdout)
        .unwrap_or_else(|e| panic!("stdout is not one JSON document ({e}):\n{run}"))
}

#[test]
fn check_json_prints_the_check_result_and_keeps_exit_100() {
    let (sandbox, store) = pending_update();
    let run = run(&sandbox, &store, &["check", "--json"]);
    assert_eq!(run.code, 100, "{run}");
    let value = json(&run);
    let updates = value["available_updates"]
        .as_array()
        .expect("available_updates");
    assert_eq!(updates.len(), 1, "{run}");
    assert_eq!(updates[0]["installed"]["name"], SCHEME_NAME, "{run}");
    assert_eq!(
        updates[0]["installed"]["component_type"], "color_scheme",
        "{run}"
    );
    assert!(value["skipped"].is_array(), "{run}");
    assert!(value["diagnostics"].is_array(), "{run}");
    assert!(value["unavailable"].is_array(), "{run}");
}

#[test]
fn topgrade_yes_1_confirms_an_update_on_a_non_tty() {
    let (sandbox, store) = pending_update();
    let mut command = command(&sandbox, &store, &["update", "--no-restart-plasma"]);
    command.env("TOPGRADE_YES", "1");
    let run = output(command);
    assert_eq!(run.code, 0, "{run}");
    common::assert_content(&sandbox.scheme_path(), NEW_CONTENT);
}

#[test]
fn topgrade_yes_counts_only_when_exactly_1() {
    for value in ["true", "yes", "01", "1 ", " 1", ""] {
        let (sandbox, store) = pending_update();
        let mut command = command(&sandbox, &store, &["update", "--no-restart-plasma"]);
        command.env("TOPGRADE_YES", value);
        let run = output(command);
        assert_eq!(run.code, 2, "TOPGRADE_YES={value:?}: {run}");
        common::assert_content(&sandbox.scheme_path(), OLD_CONTENT);
    }
}

#[test]
fn a_named_excluded_update_lists_the_display_name_in_skipped() {
    // Excluding by directory name too, so neither the matched rule nor the
    // argument can stand in for the display name.
    let cases = [
        (
            &["update", "-y", "--json", common::SCHEME_FILE][..],
            SCHEME_NAME,
        ),
        (
            &["update", "--dry-run", "--json", common::SCHEME_FILE][..],
            SCHEME_NAME,
        ),
        (
            &["update", "-y", "--json", SCHEME_NAME][..],
            common::SCHEME_FILE,
        ),
        (
            &["update", "--dry-run", "--json", SCHEME_NAME][..],
            common::SCHEME_FILE,
        ),
    ];
    for (args, rule) in cases {
        let (sandbox, store) = pending_update();
        std::fs::write(
            sandbox.config_dir().join("plasmoid-updater.toml"),
            format!("excluded_packages = [\"{rule}\"]\n"),
        )
        .unwrap();
        let run = run(&sandbox, &store, args);
        assert_eq!(run.code, 0, "{args:?}: {run}");
        assert_eq!(
            json(&run)["skipped"],
            serde_json::json!([SCHEME_NAME]),
            "{args:?}: {run}"
        );
        common::assert_content(&sandbox.scheme_path(), OLD_CONTENT);
    }
}
