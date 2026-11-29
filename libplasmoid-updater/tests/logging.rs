//! What discovery writes to the log (see `common` for the sandboxed
//! child-process harness).

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use common::Sandbox;
use libplasmoid_updater::{Config, get_installed};
use log::{Level, LevelFilter, Log, Metadata, Record};

#[derive(Debug)]
struct Line {
    level: Level,
    message: String,
}

static LINES: Mutex<Vec<Line>> = Mutex::new(Vec::new());

struct Capture;

impl Log for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        if let Ok(mut lines) = LINES.lock() {
            lines.push(Line {
                level: record.level(),
                message: record.args().to_string(),
            });
        }
    }

    fn flush(&self) {}
}

static CAPTURE: Capture = Capture;

/// Runs discovery in the child and returns everything it logged.
fn discovery_log() -> Vec<Line> {
    let _ = log::set_logger(&CAPTURE);
    log::set_max_level(LevelFilter::Trace);
    let config = Config::new()
        .with_skip_plasma_detection(true)
        .with_inhibit_idle(false);
    get_installed(&config).unwrap();
    std::mem::take(&mut *LINES.lock().unwrap())
}

fn theme(sandbox: &Sandbox, dir: &str, name: &str) {
    let package = sandbox.data_home().join("plasma/look-and-feel").join(dir);
    std::fs::create_dir_all(&package).unwrap();
    std::fs::write(
        package.join("metadata.json"),
        format!(r#"{{"KPlugin":{{"Name":"{name}","Version":"1.0"}}}}"#),
    )
    .unwrap();
}

/// Writes `colorschemes.knsregistry` holding one entry named `Evil` whose
/// `installedfile` is `xml_path`.
fn scheme_registry(sandbox: &Sandbox, xml_path: &str) {
    let dir = sandbox.data_home().join("knewstuff3");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("colorschemes.knsregistry"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Evil</name>
    <version>9.9</version>
    <installedfile>{xml_path}</installedfile>
    <id>1</id>
  </stuff>
</hotnewstuffregistry>
"#
        ),
    )
    .unwrap();
}

fn truncated_registry(sandbox: &Sandbox, file: &str) {
    let dir = sandbox.data_home().join("knewstuff3");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join(file),
        r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Broken"
"#,
    )
    .unwrap();
}

#[test]
fn a_registry_entry_path_reaches_the_log_in_its_escaped_repr() {
    if let Some(child) = common::child() {
        let lines = discovery_log();
        let warnings: Vec<&Line> = lines
            .iter()
            .filter(|line| line.message.contains("outside the user data directories"))
            .collect();
        assert_eq!(warnings.len(), 1, "{lines:?}");
        assert_eq!(
            warnings[0].message,
            "ignoring Color Scheme entry \"Evil\": \
             \"/usr/share/color-schemes/evil\\nscheme.colors\" is outside the user data directories"
        );
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    scheme_registry(&sandbox, "/usr/share/color-schemes/evil\nscheme.colors");
    sandbox.run_child(
        "a_registry_entry_path_reaches_the_log_in_its_escaped_repr",
        &common::dead_store_url(),
    );
}

/// The sandbox root a child runs under: the parent of its `HOME`.
fn child_root() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap())
        .parent()
        .unwrap()
        .to_path_buf()
}

/// Runs `test`'s child with `blocked` at `mode` and `env` set, restoring
/// `blocked`'s mode before it asserts, so the sandbox can be removed.
fn run_blocked_child(sandbox: &Sandbox, test: &str, blocked: &Path, mode: u32, env: (&str, &Path)) {
    std::fs::set_permissions(blocked, std::fs::Permissions::from_mode(mode)).unwrap();
    let output = sandbox
        .child_command(test, &common::dead_store_url())
        .env(env.0, env.1)
        .output()
        .unwrap();
    std::fs::set_permissions(blocked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        output.status.success() && sandbox.child_marker().exists(),
        "child run failed ({})\n--- stderr\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn a_type_directory_discovery_cannot_reach_prints_its_path_escaped() {
    const TEST: &str = "a_type_directory_discovery_cannot_reach_prints_its_path_escaped";
    if let Some(child) = common::child() {
        let lines = discovery_log();
        let named: Vec<&str> = lines
            .iter()
            .map(|line| line.message.as_str())
            .filter(|message| message.contains("WARN l-access") && message.contains("plasmoids"))
            .collect();
        let expected = format!(
            "cannot access \"{}/forged\\nWARN l-access/plasma/plasmoids\": Permission denied (os error 13)",
            child_root().display()
        );
        assert_eq!(named, [expected.as_str()], "{lines:?}");
        child.done();
        return;
    }
    if nix::unistd::Uid::effective().is_root() {
        return; // root searches a directory whatever its mode
    }
    let sandbox = Sandbox::new();
    let data_home = sandbox
        .home_dir()
        .parent()
        .unwrap()
        .join("forged\nWARN l-access");
    let plasma = data_home.join("plasma");
    std::fs::create_dir_all(&plasma).unwrap();
    run_blocked_child(
        &sandbox,
        TEST,
        &plasma,
        0o000,
        ("XDG_DATA_HOME", &data_home),
    );
}

#[test]
fn a_backup_directory_the_lock_cannot_prepare_prints_its_path_escaped() {
    const TEST: &str = "a_backup_directory_the_lock_cannot_prepare_prints_its_path_escaped";
    if let Some(child) = common::child() {
        let _ = log::set_logger(&CAPTURE);
        log::set_max_level(LevelFilter::Trace);
        let config = Config::new()
            .with_skip_plasma_detection(true)
            .with_inhibit_idle(false);
        drop(libplasmoid_updater::update(&config, &()));
        let lines = std::mem::take(&mut *LINES.lock().unwrap());
        let named: Vec<&str> = lines
            .iter()
            .map(|line| line.message.as_str())
            .filter(|message| {
                message.contains("WARN l-backups") && message.contains("backup directory")
            })
            .collect();
        let expected = format!(
            "cannot prepare the backup directory \"{}/forged\\nWARN l-backups/plasmoid-updater/backups\"; backups will report their own failure",
            child_root().display()
        );
        assert_eq!(named, [expected.as_str()], "{lines:?}");
        child.done();
        return;
    }
    if nix::unistd::Uid::effective().is_root() {
        return; // root writes a directory whatever its mode
    }
    let sandbox = Sandbox::new();
    let cache_home = sandbox
        .home_dir()
        .parent()
        .unwrap()
        .join("forged\nWARN l-backups");
    let backups = cache_home.join("plasmoid-updater/backups");
    std::fs::create_dir_all(&backups).unwrap();
    run_blocked_child(
        &sandbox,
        TEST,
        &backups,
        0o555,
        ("XDG_CACHE_HOME", &cache_home),
    );
}

#[test]
fn a_broken_shared_path_registry_is_logged_once() {
    if let Some(child) = common::child() {
        let lines = discovery_log();
        let errors: Vec<&Line> = lines
            .iter()
            .filter(|line| {
                line.level == Level::Error && line.message.contains("lookandfeel.knsregistry")
            })
            .collect();
        assert_eq!(errors.len(), 1, "{lines:?}");
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    theme(&sandbox, "surviving-theme", "Surviving Theme");
    truncated_registry(&sandbox, "lookandfeel.knsregistry");
    sandbox.run_child(
        "a_broken_shared_path_registry_is_logged_once",
        &common::dead_store_url(),
    );
}
