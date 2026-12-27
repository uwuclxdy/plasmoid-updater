// SPDX-License-Identifier: GPL-3.0-or-later

//! Black-box tests of the `plasmoid-updater` binary: exit codes, the
//! stdout/stderr split and logging, run in a sandboxed environment against
//! the local fake KDE Store the library tests use.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../../libplasmoid-updater/tests/common/mod.rs"]
mod common;

use std::process::Stdio;

use common::{CatalogWidget, FakeStore, Listing, OLD_CONTENT, OLD_VERSION, SCHEME_NAME, Sandbox};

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

/// Runs the binary in `sandbox` against `api_url` with stdin closed, so every
/// run is non-interactive.
fn run(sandbox: &Sandbox, api_url: &str, args: &[&str]) -> Run {
    let output = sandbox
        .command(bin())
        .env(API_URL_VAR, api_url)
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

fn write_config(sandbox: &Sandbox, toml: &str) {
    std::fs::write(sandbox.config_dir().join("plasmoid-updater.toml"), toml).unwrap();
}

fn has_word(text: &str, word: &str) -> bool {
    text.split(|c: char| c.is_whitespace() || c == '\'' || c == '"' || c == '`')
        .any(|token| token == word)
}

#[test]
fn check_exits_0_when_everything_is_up_to_date() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing {
        version: OLD_VERSION,
        ..Listing::default()
    });
    let run = run(&sandbox, store.url(), &["--skip-plasma-detection", "check"]);
    assert_eq!(run.code, 0, "{run}");
}

#[test]
fn check_exits_100_when_an_update_is_available() {
    let (sandbox, store) = pending_update();
    let run = run(&sandbox, store.url(), &["--skip-plasma-detection", "check"]);
    assert_eq!(run.code, 100, "{run}");
    assert!(run.stdout.contains(SCHEME_NAME), "{run}");
}

#[test]
fn check_exits_1_and_names_the_component_when_its_lookup_fails() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing {
        in_catalog: false,
        per_id_fails: true,
        ..Listing::default()
    });
    let run = run(&sandbox, store.url(), &["--skip-plasma-detection", "check"]);
    assert_eq!(run.code, 1, "{run}");
    assert!(run.stderr.contains(SCHEME_NAME), "{run}");
}

#[test]
fn an_unreachable_store_exits_3() {
    let (sandbox, _store) = pending_update();
    let run = run(
        &sandbox,
        &common::dead_store_url(),
        &["--skip-plasma-detection", "check"],
    );
    assert_eq!(run.code, 3, "{run}");
}

#[test]
fn a_failed_update_exits_1_with_the_failure_on_stderr_only() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing {
        md5_override: Some("00000000000000000000000000000000"),
        ..Listing::default()
    });
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update", "-y"],
    );
    assert_eq!(run.code, 1, "{run}");
    let failure_lines = |text: &str| {
        text.lines()
            .filter(|line| line.to_ascii_lowercase().contains("checksum"))
            .count()
    };
    assert!(failure_lines(&run.stderr) > 0, "{run}");
    assert_eq!(failure_lines(&run.stdout), 0, "{run}");
    common::assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

#[test]
fn update_of_an_unknown_component_is_a_usage_error() {
    let (sandbox, store) = pending_update();
    let run = run(
        &sandbox,
        store.url(),
        &[
            "--skip-plasma-detection",
            "update",
            "-y",
            "no.such.component",
        ],
    );
    assert_eq!(run.code, 2, "{run}");
    assert!(run.stderr.contains("no.such.component"), "{run}");
    assert!(run.stdout.is_empty(), "{run}");
}

#[test]
fn update_of_a_component_excluded_by_name_says_so_when_asked_for_by_directory() {
    let (sandbox, store) = pending_update();
    write_config(
        &sandbox,
        &format!("excluded_packages = [\"{SCHEME_NAME}\"]\n"),
    );
    let run = run(
        &sandbox,
        store.url(),
        &[
            "--skip-plasma-detection",
            "update",
            "-y",
            common::SCHEME_FILE,
        ],
    );
    assert!(
        has_word(&run.stdout, "excluded") || has_word(&run.stderr, "excluded"),
        "{run}"
    );
    common::assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

#[test]
fn update_dry_run_lists_the_update_and_changes_nothing() {
    let (sandbox, store) = pending_update();
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update", "-y", "--dry-run"],
    );
    assert_eq!(run.code, 0, "{run}");
    assert!(run.stdout.contains(SCHEME_NAME), "{run}");
    assert!(has_word(&run.stdout, common::NEW_VERSION), "{run}");
    common::assert_content(&sandbox.scheme_path(), OLD_CONTENT);
    assert!(
        sandbox
            .registry_content()
            .contains(&format!("<version>{OLD_VERSION}</version>")),
        "the registry moved on a dry run"
    );
}

#[test]
fn a_component_with_no_matching_download_is_a_failure_not_a_skip() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing {
        link_version: Some("1.5"),
        ..Listing::default()
    });
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update", "-y"],
    );
    assert_eq!(run.code, 1, "{run}");
    assert!(run.stdout.contains("failed 1"), "{run}");
    assert!(!run.stdout.contains("skipped"), "{run}");
    common::assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

#[test]
fn a_named_component_with_no_matching_download_fails_the_update() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing {
        link_version: Some("1.5"),
        ..Listing::default()
    });
    let run = run(
        &sandbox,
        store.url(),
        &[
            "--skip-plasma-detection",
            "update",
            "-y",
            common::SCHEME_FILE,
        ],
    );
    assert_eq!(run.code, 1, "{run}");
    assert!(run.stdout.contains("failed 1"), "{run}");
    assert!(run.stderr.contains(SCHEME_NAME), "{run}");
}

#[test]
fn a_named_component_with_no_matching_download_fails_the_dry_run() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing {
        link_version: Some("1.5"),
        ..Listing::default()
    });
    let run = run(
        &sandbox,
        store.url(),
        &[
            "--skip-plasma-detection",
            "update",
            "-y",
            "--dry-run",
            common::SCHEME_FILE,
        ],
    );
    assert_eq!(run.code, 1, "{run}");
    assert!(run.stderr.contains("no matching download"), "{run}");
    assert!(run.stderr.contains(SCHEME_NAME), "{run}");
}

/// A component a killed run stranded is repaired by the run that reports it:
/// the check must not still count it skipped or make the run fail.
#[test]
fn an_update_that_repairs_a_stranded_component_does_not_fail_the_run() {
    let sandbox = Sandbox::new();
    let plasmoids = sandbox.data_home().join("plasma/plasmoids");
    let stranded = plasmoids.join(".org.fake.widget.plasmoid-updater-old");
    std::fs::create_dir_all(&stranded).unwrap();
    std::fs::write(
        stranded.join("metadata.json"),
        r#"{"KPlugin": {"Name": "Fake Widget", "Id": "org.fake.widget", "Version": "1.0"}}"#,
    )
    .unwrap();
    let store = FakeStore::start(Listing {
        widget: Some(CatalogWidget {
            id: 424_242,
            name: "Fake Widget",
            type_id: 713,
            version: OLD_VERSION,
        }),
        ..Listing::default()
    });

    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update", "-y"],
    );

    assert_eq!(run.code, 0, "{run}");
    assert!(!run.stderr.contains("interrupted install"), "{run}");
    assert!(
        plasmoids.join("org.fake.widget/metadata.json").is_file(),
        "{run}"
    );
}

#[test]
fn a_named_update_restores_a_stranded_component() {
    let sandbox = Sandbox::new();
    let plasmoids = sandbox.data_home().join("plasma/plasmoids");
    let stranded = plasmoids.join(".org.fake.widget.plasmoid-updater-old");
    std::fs::create_dir_all(&stranded).unwrap();
    std::fs::write(
        stranded.join("metadata.json"),
        r#"{"KPlugin": {"Name": "Fake Widget", "Id": "org.fake.widget", "Version": "1.0"}}"#,
    )
    .unwrap();
    let store = FakeStore::start(Listing {
        widget: Some(CatalogWidget {
            id: 424_242,
            name: "Fake Widget",
            type_id: 713,
            version: OLD_VERSION,
        }),
        ..Listing::default()
    });

    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update", "-y", "Fake Widget"],
    );

    assert_eq!(run.code, 0, "{run}");
    assert!(
        plasmoids.join("org.fake.widget/metadata.json").is_file(),
        "the named update did not restore the stranded component: {run}"
    );
}

#[test]
fn an_invalid_exclude_pattern_warns_on_stderr() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing {
        version: OLD_VERSION,
        ..Listing::default()
    });
    write_config(&sandbox, "excluded_patterns = [\"ab(c\"]\n");
    let run = run(&sandbox, store.url(), &["--skip-plasma-detection", "check"]);
    assert_eq!(run.code, 0, "{run}");
    assert!(run.stderr.contains("ab(c"), "{run}");
}

#[test]
fn quiet_drops_warnings_from_stderr() {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing {
        version: OLD_VERSION,
        ..Listing::default()
    });
    write_config(&sandbox, "excluded_patterns = [\"ab(c\"]\n");
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "-q", "check"],
    );
    assert_eq!(run.code, 0, "{run}");
    assert!(!run.stderr.contains("ab(c"), "{run}");
}

#[test]
fn a_bare_run_prints_help_and_installs_nothing() {
    let (sandbox, store) = pending_update();
    let run = run(&sandbox, store.url(), &[]);
    assert_eq!(run.code, 0, "{run}");
    assert!(run.stdout.contains("Usage:"), "{run}");
    common::assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

/// The refusal comes before the run touches anything: no repair of a stranded
/// component and no store request.
#[test]
fn a_refused_update_repairs_and_checks_nothing() {
    let sandbox = Sandbox::new();
    let plasmoids = sandbox.data_home().join("plasma/plasmoids");
    let stranded = plasmoids.join(".org.fake.widget.plasmoid-updater-old");
    std::fs::create_dir_all(&stranded).unwrap();
    std::fs::write(
        stranded.join("metadata.json"),
        r#"{"KPlugin": {"Name": "Fake Widget", "Id": "org.fake.widget", "Version": "1.0"}}"#,
    )
    .unwrap();
    let store = FakeStore::start(Listing::default());
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update"],
    );
    assert_eq!(run.code, 2, "{run}");
    assert!(
        !plasmoids.join("org.fake.widget").exists(),
        "refused only after the repair: {run}"
    );
    assert_eq!(
        store.catalog_requests(),
        0,
        "refused only after the check: {run}"
    );
}

/// A refused `--system` update never asks for credentials. Whether sudo runs
/// before a real update's repair has no sandboxed seam: a system repair
/// touches the real system data directories.
#[test]
fn a_refused_system_update_never_authenticates() {
    let (sandbox, store) = pending_update();
    let (run, calls) = run_with_fake_sudo(
        &sandbox,
        store.url(),
        &["--system", "--skip-plasma-detection", "update"],
    );
    assert_eq!(run.code, 2, "{run}");
    assert!(
        calls.is_empty(),
        "a refused update ran sudo {calls:?}: {run}"
    );
}

#[test]
fn update_without_yes_on_a_non_tty_stdin_is_refused_naming_yes() {
    let (sandbox, store) = pending_update();
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update"],
    );
    assert_eq!(run.code, 2, "{run}");
    assert!(run.stderr.contains("-y"), "{run}");
    common::assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

#[test]
fn update_of_a_named_component_on_a_non_tty_stdin_needs_no_yes() {
    let (sandbox, store) = pending_update();
    let run = run(
        &sandbox,
        store.url(),
        &["--skip-plasma-detection", "update", common::SCHEME_FILE],
    );
    assert_eq!(run.code, 0, "{run}");
    common::assert_content(&sandbox.scheme_path(), common::NEW_CONTENT);
}

/// A fake `sudo` that records each call in `sudo-calls` beside it and fails,
/// so a read-only command that authenticates is caught either way.
fn fake_sudo_dir(sandbox: &Sandbox) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = sandbox.tmp_dir().join("fake-bin");
    std::fs::create_dir_all(&bin).unwrap();
    let sudo = bin.join("sudo");
    std::fs::write(
        &sudo,
        format!(
            "#!/bin/sh\nif [ \"$1\" = -n ]; then shift; fi\necho \"$*\" >> '{}'\nexit 1\n",
            bin.join("sudo-calls").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

fn run_with_fake_sudo(sandbox: &Sandbox, api_url: &str, args: &[&str]) -> (Run, Vec<String>) {
    let bin = fake_sudo_dir(sandbox);
    let mut path = std::ffi::OsString::from(&bin);
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let output = sandbox
        .command(self::bin())
        .env("PATH", path)
        .env(API_URL_VAR, api_url)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let run = Run {
        code: output.status.code().expect("killed by a signal"),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    };
    let calls = std::fs::read_to_string(bin.join("sudo-calls"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    (run, calls)
}

#[test]
fn system_check_does_not_authenticate() {
    let (sandbox, store) = pending_update();
    let (run, calls) = run_with_fake_sudo(
        &sandbox,
        store.url(),
        &["--system", "--skip-plasma-detection", "check"],
    );
    assert!(calls.is_empty(), "check ran sudo {calls:?}: {run}");
    assert!(!run.stderr.contains("sudo authentication failed"), "{run}");
}

#[test]
fn system_update_dry_run_does_not_authenticate() {
    let (sandbox, store) = pending_update();
    let (run, calls) = run_with_fake_sudo(
        &sandbox,
        store.url(),
        &[
            "--system",
            "--skip-plasma-detection",
            "update",
            "-y",
            "--dry-run",
        ],
    );
    assert!(
        calls.is_empty(),
        "update --dry-run ran sudo {calls:?}: {run}"
    );
    common::assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

/// The fake color scheme is a user component, so under `--system` its name
/// matches nothing: the run has nothing to install and asks for no password.
#[test]
fn a_system_update_naming_no_system_component_never_authenticates() {
    let (sandbox, store) = pending_update();
    let (run, calls) = run_with_fake_sudo(
        &sandbox,
        store.url(),
        &[
            "--system",
            "--skip-plasma-detection",
            "update",
            common::SCHEME_FILE,
        ],
    );
    assert_eq!(run.code, 2, "{run}");
    assert!(
        calls.is_empty(),
        "a named system update with nothing to install ran sudo {calls:?}: {run}"
    );
    common::assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

/// A confirmed `--system` update whose check offers nothing to install asks
/// for no password: the store serves only a user component, and no killed run
/// left anything to repair.
#[test]
fn a_system_update_with_nothing_to_install_never_authenticates() {
    let (sandbox, store) = pending_update();
    let (run, calls) = run_with_fake_sudo(
        &sandbox,
        store.url(),
        &["--system", "--skip-plasma-detection", "update", "-y"],
    );
    assert!(
        calls.is_empty(),
        "a system update with nothing to install ran sudo {calls:?}: {run}"
    );
    assert_ne!(run.code, 3, "{run}");
    assert!(!run.stderr.contains("sudo"), "{run}");
    common::assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

/// Runs `check` with the config directory pointed at `config_dir`.
fn check_with_config_dir(sandbox: &Sandbox, api_url: &str, config_dir: &std::path::Path) -> Run {
    let output = sandbox
        .command(bin())
        .env(API_URL_VAR, api_url)
        .env("PLASMOID_UPDATER_CONFIG_DIR", config_dir)
        .args(["--skip-plasma-detection", "check"])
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
fn a_dangling_config_dir_symlink_is_a_usage_error_naming_it() {
    let (sandbox, store) = pending_update();
    let link = sandbox.tmp_dir().join("dangling-config");
    std::os::unix::fs::symlink(sandbox.tmp_dir().join("missing"), &link).unwrap();
    let run = check_with_config_dir(&sandbox, store.url(), &link);
    assert_eq!(run.code, 2, "{run}");
    assert!(run.stderr.contains(&link.display().to_string()), "{run}");
}

#[test]
fn the_config_dir_usage_error_quotes_a_path_that_needs_escaping() {
    let (sandbox, store) = pending_update();
    let not_a_dir = sandbox.tmp_dir().join("not-a-dir\nname");
    std::fs::write(&not_a_dir, "").unwrap();
    let run = check_with_config_dir(&sandbox, store.url(), &not_a_dir);
    assert_eq!(run.code, 2, "{run}");
    assert!(
        run.stderr.contains(r"not-a-dir\nname"),
        "the path is not quoted in stderr: {run}"
    );
    assert!(
        !run.stderr.contains("not-a-dir\nname"),
        "the raw newline reached stderr: {run}"
    );
}

#[test]
fn a_config_dir_that_is_a_regular_file_is_a_usage_error_naming_it() {
    let (sandbox, store) = pending_update();
    let not_a_dir = sandbox.tmp_dir().join("not-a-dir");
    std::fs::write(&not_a_dir, "").unwrap();
    let output = sandbox
        .command(bin())
        .env(API_URL_VAR, store.url())
        .env("PLASMOID_UPDATER_CONFIG_DIR", &not_a_dir)
        .args(["--skip-plasma-detection", "check"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(2), "stderr:\n{stderr}");
    assert!(
        stderr.contains(&not_a_dir.display().to_string()),
        "stderr:\n{stderr}"
    );
}

/// A config file that cannot be read names the path, quoted, and the OS
/// error, and ends the run fatally.
#[test]
fn an_unreadable_config_file_exits_3_naming_the_path_and_cause() {
    let sandbox = Sandbox::new();
    let config_file = sandbox.config_dir().join("plasmoid-updater.toml");
    std::fs::create_dir_all(&config_file).unwrap();
    let run = run(
        &sandbox,
        &common::dead_store_url(),
        &["--skip-plasma-detection", "check"],
    );
    assert_eq!(run.code, 3, "{run}");
    assert_eq!(
        run.stderr.trim_end(),
        format!("error: {config_file:?}: Is a directory (os error 21)"),
        "{run}"
    );
}

/// Runs `--edit-config` with `EDITOR` set to `editor`.
fn edit_config(sandbox: &Sandbox, editor: &str) -> Run {
    let output = sandbox
        .command(bin())
        .env("EDITOR", editor)
        .arg("--edit-config")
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
fn edit_config_fails_when_the_editor_fails() {
    let sandbox = Sandbox::new();
    let run = edit_config(&sandbox, "false");
    assert_ne!(run.code, 0, "{run}");
    assert!(
        has_word(&run.stderr, "false") || run.stderr.contains("\"false\""),
        "{run}"
    );
}
