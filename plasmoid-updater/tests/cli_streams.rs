// SPDX-License-Identifier: GPL-3.0-or-later

//! Black-box tests of the binary's stream split, logging, exit codes and store
//! access, run in sandboxed environments against the shared fake KDE Store.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../libplasmoid-updater/tests/common/mod.rs"]
mod common;

use std::process::Stdio;

use common::{ExtraEntry, FakeStore, Listing, OLD_VERSION, SCHEME_FILE, SCHEME_NAME, Sandbox};

const API_URL_VAR: &str = "PLASMOID_UPDATER_API_URL";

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

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_plasmoid-updater")
}

fn run(sandbox: &Sandbox, api_url: &str, args: &[&str]) -> Run {
    run_in_config_dir(sandbox, api_url, &sandbox.config_dir(), args)
}

fn run_in_config_dir(
    sandbox: &Sandbox,
    api_url: &str,
    config_dir: &std::path::Path,
    args: &[&str],
) -> Run {
    let output = sandbox
        .command(bin())
        .env(API_URL_VAR, api_url)
        .env("PLASMOID_UPDATER_CONFIG_DIR", config_dir)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Run {
        code: output.status.code().expect("killed by a signal"),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn pending_update() -> (Sandbox, FakeStore) {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    (sandbox, FakeStore::start(Listing::default()))
}

fn up_to_date() -> (Sandbox, FakeStore) {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing {
        version: OLD_VERSION,
        ..Listing::default()
    });
    (sandbox, store)
}

fn write_config(sandbox: &Sandbox, toml: &str) {
    std::fs::write(sandbox.config_dir().join("plasmoid-updater.toml"), toml).unwrap();
}

/// The file of the scheme `install_unresolvable_scheme` registers.
const SECOND_FILE: &str = "Second.colors";

/// Registers a second color scheme, displayed as `name`, whose store entry no
/// listing carries, so a per-id lookup is its only route and the store answers
/// `404`.
fn install_unresolvable_scheme(sandbox: &Sandbox, name: &str) {
    let path = sandbox.data_home().join("color-schemes").join(SECOND_FILE);
    std::fs::write(&path, format!("[General]\nName={name}\n")).unwrap();
    let registry = sandbox.registry_path();
    let content = std::fs::read_to_string(&registry).unwrap();
    let entry = format!(
        r#"  <stuff category="112">
    <name>{name}</name>
    <providerid>api.kde-look.org</providerid>
    <version>1.0</version>
    <installedfile>{installed}</installedfile>
    <id>999002</id>
    <status>installed</status>
  </stuff>
</hotnewstuffregistry>"#,
        installed = path.display(),
    );
    std::fs::write(&registry, content.replace("</hotnewstuffregistry>", &entry)).unwrap();
}

#[test]
fn check_exits_1_when_an_update_and_a_failed_check_coexist() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    install_unresolvable_scheme(&sandbox, "Second Scheme");
    let store = FakeStore::start(Listing::default());
    let run = run(&sandbox, store.url(), &["--skip-plasma-detection", "check"]);
    assert_eq!(run.code, 1, "{run}");
    assert!(run.stdout.contains(SCHEME_NAME), "{run}");
    assert!(run.stderr.contains("Second Scheme"), "{run}");
}

#[test]
fn a_failed_stderr_write_is_swallowed_and_keeps_the_exit_code() {
    let (sandbox, store) = up_to_date();
    write_config(&sandbox, "excluded_patterns = [\"ab(c\"]\n");
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = sandbox
        .command(bin())
        .env(API_URL_VAR, store.url())
        .args(["--skip-plasma-detection", "check"])
        .stdin(Stdio::null())
        .stderr(writer)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "stdout:\n{}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("no updates available"));
}

#[test]
fn a_failed_stdout_write_is_fatal() {
    let (sandbox, store) = up_to_date();
    let full = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .unwrap();
    let output = sandbox
        .command(bin())
        .env(API_URL_VAR, store.url())
        .args(["--skip-plasma-detection", "check"])
        .stdin(Stdio::null())
        .stdout(full)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(3));
}

/// Two installed schemes share one display name: the named one is up to date,
/// its sibling's store entry is gone. The sibling's failed check must not
/// answer for the named component, on the dry run or the real update.
#[test]
fn a_same_named_siblings_failed_check_does_not_answer_for_a_named_component() {
    let (sandbox, store) = up_to_date();
    install_unresolvable_scheme(&sandbox, SCHEME_NAME);
    let expected = format!("no update available for {SCHEME_FILE:?}\n");

    for args in [
        [
            "--skip-plasma-detection",
            "update",
            "--dry-run",
            SCHEME_FILE,
        ],
        ["--skip-plasma-detection", "update", "-y", SCHEME_FILE],
    ] {
        let run = run(&sandbox, store.url(), &args);
        assert_eq!(run.code, 0, "{args:?}\n{run}");
        assert_eq!(run.stdout, expected, "{args:?}\n{run}");
    }

    // The sibling itself still reports its own failed check.
    let sibling = run(
        &sandbox,
        store.url(),
        &[
            "--skip-plasma-detection",
            "update",
            "--dry-run",
            SECOND_FILE,
        ],
    );
    assert_eq!(sibling.code, 1, "{sibling}");
    // One match keeps the display name in its failed-check line.
    assert!(
        sibling.stderr.lines().any(|line| line
            == format!("error: failed to check {SCHEME_NAME:?}: failed to fetch store entry")),
        "{sibling}"
    );
}

/// A display name two installed schemes share covers both: each answers for
/// itself, named by its directory and kind since the shared name alone cannot
/// tell them apart, and the run exits with the worst outcome.
#[test]
fn a_name_shared_by_two_components_answers_for_each() {
    let (sandbox, store) = up_to_date();
    install_unresolvable_scheme(&sandbox, SCHEME_NAME);
    let run = run(
        &sandbox,
        store.url(),
        &[
            "--skip-plasma-detection",
            "update",
            "--dry-run",
            SCHEME_NAME,
        ],
    );
    assert_eq!(run.code, 1, "{run}");
    assert_eq!(
        run.stdout,
        format!("no update available for {SCHEME_FILE:?} (Color Scheme)\n"),
        "{run}"
    );
    assert!(
        run.stderr.lines().any(|line| line
            == format!(
                "error: failed to check {SECOND_FILE:?} (Color Scheme): failed to fetch store entry"
            )),
        "{run}"
    );
}

/// A display name two schemes share: the named scheme's store entry offers no
/// download link for its version, the same-named sibling is current. Each
/// answers for itself on the dry run and the real update; the no-download row
/// never answers for the sibling.
#[test]
fn a_same_named_siblings_missing_download_does_not_answer_for_a_component() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    // Registered as store id 999002 at 1.0; the extra entry below serves that
    // id at 1.0, so this scheme is current rather than a 404.
    install_unresolvable_scheme(&sandbox, SCHEME_NAME);
    let store = FakeStore::start(Listing {
        link_version: Some("1.5"),
        extras: vec![ExtraEntry {
            id: 999_002,
            name: SCHEME_NAME,
            type_id: 112,
            version: OLD_VERSION,
            files: &[(SECOND_FILE, "[General]\nName=Fake Scheme\n")],
        }],
        ..Listing::default()
    });
    let skip = "--skip-plasma-detection";

    let dry = run(
        &sandbox,
        store.url(),
        &[skip, "update", "--dry-run", SCHEME_NAME],
    );
    assert_eq!(dry.code, 1, "{dry}");
    assert_eq!(
        dry.stdout,
        format!("no update available for {SECOND_FILE:?} (Color Scheme)\n"),
        "{dry}"
    );

    let current = run(
        &sandbox,
        store.url(),
        &[skip, "update", "--dry-run", SECOND_FILE],
    );
    assert_eq!(current.code, 0, "{current}");
    assert_eq!(
        current.stdout,
        format!("no update available for {SECOND_FILE:?}\n"),
        "{current}"
    );

    let real = run(
        &sandbox,
        store.url(),
        &[skip, "update", "-y", "--no-restart-plasma", SCHEME_NAME],
    );
    assert_eq!(real.code, 1, "{real}");
    assert_eq!(
        real.stdout,
        format!("no update available for {SECOND_FILE:?} (Color Scheme)\nfailed 1\n"),
        "{real}"
    );
}

/// `check --json` names each diagnostic's component by its install path, so
/// a caller can tell same-named components apart, and carries the `unmatched`
/// list, empty on a user run.
#[test]
fn check_json_diagnostics_carry_the_install_path() {
    let (sandbox, store) = up_to_date();
    install_unresolvable_scheme(&sandbox, SCHEME_NAME);
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "check", "--json"],
    );
    assert_eq!(run.code, 1, "{run}");
    let value: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();

    assert_eq!(value["unmatched"], serde_json::json!([]), "{run}");
    let diagnostics = value["diagnostics"].as_array().unwrap();
    assert_eq!(diagnostics.len(), 1, "{run}");
    let path = std::path::Path::new(diagnostics[0]["path"].as_str().unwrap());
    let expected = sandbox.data_home().join("color-schemes").join(SECOND_FILE);
    assert_eq!(
        path.canonicalize().unwrap(),
        expected.canonicalize().unwrap(),
        "{run}"
    );
}

fn store_that_cannot_check_the_scheme() -> FakeStore {
    FakeStore::start(Listing {
        in_catalog: false,
        per_id_fails: true,
        ..Listing::default()
    })
}

#[test]
fn a_named_update_whose_check_failed_is_a_failure() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = store_that_cannot_check_the_scheme();
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update", "-y", SCHEME_FILE],
    );
    assert_eq!(run.code, 1, "{run}");
    assert!(run.stderr.contains(SCHEME_NAME), "{run}");
    assert!(!run.stdout.contains("no update available"), "{run}");
}

#[test]
fn a_named_dry_run_predicts_the_named_run_when_another_check_failed() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    install_unresolvable_scheme(&sandbox, "Second Scheme");
    let store = FakeStore::start(Listing::default());
    let dry = run(
        &sandbox,
        store.url(),
        &[
            "--skip-plasma-detection",
            "update",
            "--dry-run",
            SCHEME_FILE,
        ],
    );
    let real = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update", "-y", SCHEME_FILE],
    );
    assert_eq!(real.code, 0, "{real}");
    assert_eq!(
        dry.code, real.code,
        "the named dry run does not predict the named run:\n{dry}\n{real}"
    );
}

/// A store advertising a checksum no download can match, so the install fails
/// at the checksum stage.
fn store_with_bad_checksum() -> FakeStore {
    FakeStore::start(Listing {
        md5_override: Some(UNMATCHABLE_MD5),
        ..Listing::default()
    })
}

const UNMATCHABLE_MD5: &str = "00000000000000000000000000000000";

#[test]
fn a_failed_install_reports_the_table_with_stdout_closed() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = store_with_bad_checksum();
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    let output = sandbox
        .command(bin())
        .env(API_URL_VAR, store.url())
        .args(["--skip-plasma-detection", "update", "-y"])
        .stdin(Stdio::null())
        .stdout(writer)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr:\n{stderr}");
    assert!(
        stderr.contains("ERROR"),
        "the failure table is missing:\n{stderr}"
    );
    assert!(stderr.contains("checksum mismatch"), "stderr:\n{stderr}");
}

#[test]
fn a_dry_run_exits_1_when_a_component_could_not_be_checked() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = store_that_cannot_check_the_scheme();
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update", "--dry-run"],
    );
    assert_eq!(run.code, 1, "{run}");
    assert!(run.stderr.contains(SCHEME_NAME), "{run}");
}

#[test]
fn a_check_diagnostic_reprs_the_component_name() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = store_that_cannot_check_the_scheme();
    let run = run(&sandbox, store.url(), &["--skip-plasma-detection", "check"]);
    assert_eq!(run.code, 1, "{run}");
    assert!(
        run.stderr.contains("failed to check \"Fake Scheme\":"),
        "{run}"
    );
}

#[test]
fn quiet_leaves_stderr_empty_on_a_successful_update() {
    let (sandbox, store) = pending_update();
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "-q", "update", "-y"],
    );
    assert_eq!(run.code, 0, "{run}");
    assert_eq!(run.stderr, "", "{run}");
}

/// A typo'd config key must not be silently ignored: the run fails on the
/// config the way a malformed file does, naming the key and the file.
#[test]
fn an_unknown_config_key_fails_the_run_naming_the_key_and_the_file() {
    let (sandbox, store) = pending_update();
    write_config(&sandbox, "asume_yes = true\n");
    let run = run(&sandbox, store.url(), &["--skip-plasma-detection", "check"]);
    assert_eq!(run.code, 3, "{run}");
    assert!(run.stderr.contains("configuration error:"), "{run}");
    assert!(run.stderr.contains("asume_yes"), "{run}");
    assert!(run.stderr.contains("unknown field `asume_yes`"), "{run}");
    assert!(
        run.stderr.contains(
            &sandbox
                .config_dir()
                .join("plasmoid-updater.toml")
                .display()
                .to_string()
        ),
        "{run}"
    );
    let quoted = format!("{:?}", sandbox.config_dir().join("plasmoid-updater.toml"));
    assert!(run.stderr.contains(&quoted), "{run}");
}

/// Writes an executable `sudo` that appends its arguments to `log`, and
/// returns the directory holding it.
fn logging_sudo(sandbox: &Sandbox, log: &std::path::Path, status: i32) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = sandbox.config_dir().join("fakebin");
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("sudo");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = -n ]; then shift; fi\nprintf '%s\\n' \"$*\" >> '{}'\nexit {status}\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

/// Runs the binary with `sudo_dir` first on `PATH`.
fn run_with_sudo(
    sandbox: &Sandbox,
    api_url: &str,
    sudo_dir: &std::path::Path,
    args: &[&str],
) -> Run {
    let path = std::env::var("PATH").unwrap_or_default();
    let output = sandbox
        .command(bin())
        .env(API_URL_VAR, api_url)
        .env("PATH", format!("{}:{path}", sudo_dir.display()))
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    Run {
        code: output.status.code().expect("killed by a signal"),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

#[test]
fn the_system_pre_flight_runs_sudo_from_path() {
    // An effective root user skips the pre-flight by design, so it cannot be
    // observed from there.
    let root = std::process::Command::new("id")
        .arg("-u")
        .output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).trim() == "0");
    if root {
        return;
    }

    // Only a run with something to install authenticates.
    let sandbox = Sandbox::new();
    let Some((store, _)) = common::store_updating_a_host_system_component(&sandbox, bin()) else {
        return;
    };
    let log = sandbox.config_dir().join("sudo.log");
    let sudo = logging_sudo(&sandbox, &log, 1);
    let run = run_with_sudo(
        &sandbox,
        store.url(),
        &sudo,
        &["--skip-plasma-detection", "--system", "update", "-y"],
    );
    assert_eq!(run.code, 3, "{run}");
    assert!(run.stderr.contains("sudo authentication failed"), "{run}");
    assert!(
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("-v"),
        "the fake sudo on PATH never ran"
    );
}

#[test]
fn an_unnamed_update_reports_a_component_whose_check_failed() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = store_that_cannot_check_the_scheme();
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update", "-y"],
    );
    assert_eq!(run.code, 1, "{run}");
    assert!(
        run.stderr.contains("failed to check \"Fake Scheme\""),
        "{run}"
    );
}

#[test]
fn a_named_update_does_not_report_another_components_failed_check() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    install_unresolvable_scheme(&sandbox, "Second Scheme");
    let store = FakeStore::start(Listing {
        version: OLD_VERSION,
        ..Listing::default()
    });
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update", "-y", SCHEME_FILE],
    );
    assert_eq!(run.code, 0, "{run}");
    assert!(!run.stderr.contains("Second Scheme"), "{run}");
}
