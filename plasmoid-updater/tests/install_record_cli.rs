//! How the binary reports a component an interrupted install's record holds,
//! run in a sandboxed environment against the local fake KDE Store.

#![cfg(target_os = "linux")]
#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test helpers outside #[test] fns"
)]

#[path = "../../libplasmoid-updater/tests/common/mod.rs"]
mod common;

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use common::{FakeStore, Listing, OLD_CONTENT, SCHEME_FILE, Sandbox, assert_content};

const API_URL_VAR: &str = "PLASMOID_UPDATER_API_URL";
const KEPT_LINE: &str =
    "error: failed to check \"Fake Scheme\": interrupted install, its install record \"/";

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

fn run(sandbox: &Sandbox, api_url: &str, data_home: Option<&Path>, args: &[&str]) -> Run {
    let env: Vec<(&str, &Path)> = data_home
        .map(|data_home| ("XDG_DATA_HOME", data_home))
        .into_iter()
        .collect();
    run_with_env(sandbox, api_url, &env, args)
}

/// [`run`] with `env` on top of the sandbox's environment.
fn run_with_env(sandbox: &Sandbox, api_url: &str, env: &[(&str, &Path)], args: &[&str]) -> Run {
    let mut command = sandbox.command(env!("CARGO_BIN_EXE_plasmoid-updater"));
    command
        .env(API_URL_VAR, api_url)
        .envs(env.iter().copied())
        .arg("--skip-plasma-detection")
        .args(args)
        .stdin(Stdio::null());
    let output = command.output().unwrap();
    Run {
        code: output.status.code().expect("killed by a signal"),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// The fake scheme with a record beside it that names a backup under another
/// cache home's backups, which every run keeps; the store offers an update.
fn kept_record() -> (Sandbox, FakeStore, PathBuf) {
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let other = sandbox
        .home_dir()
        .parent()
        .unwrap()
        .join("other-cache/plasmoid-updater/backups/2020-01-01T00-00-00/color-schemes");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join(SCHEME_FILE), "other\n").unwrap();
    let record = sandbox
        .scheme_path()
        .with_file_name(format!(".{SCHEME_FILE}.plasmoid-updater-backup"));
    std::fs::write(&record, format!("{}\n", other.join(SCHEME_FILE).display())).unwrap();
    (sandbox, FakeStore::start(Listing::default()), record)
}

fn kept_line(run: &Run) -> bool {
    run.stderr.lines().any(|line| {
        line.starts_with(KEPT_LINE)
            && line.contains("/.FakeScheme.colors.plasmoid-updater-backup\" is kept because ")
            && line.ends_with("; check the component, then delete that record to update it")
    })
}

#[test]
fn update_counts_a_component_its_kept_record_holds_once() {
    let (sandbox, store, record) = kept_record();

    let run = run(&sandbox, store.url(), None, &["update", "-y"]);

    assert_eq!(run.code, 1, "{run}");
    assert_eq!(run.stdout.trim_end(), "skipped 1", "{run}");
    assert!(kept_line(&run), "{run}");
    assert!(record.exists());
    assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

/// The bin repairs before its check and its install repairs again; a record
/// it keeps still draws its warning once in one run.
#[test]
fn update_warns_once_about_the_kept_record_it_holds() {
    let (sandbox, store, record) = kept_record();

    let run = run(&sandbox, store.url(), None, &["update", "-y"]);

    assert_eq!(run.code, 1, "{run}");
    let warned = run
        .stderr
        .lines()
        .filter(|line| line.contains("keeping the install record"))
        .count();
    assert_eq!(warned, 1, "{run}");
    assert!(record.exists());
}

#[test]
fn a_named_update_over_a_kept_record_fails_with_its_line_under_a_dotdot_data_home() {
    let (sandbox, store, record) = kept_record();
    let data = sandbox.data_home().join("../data");

    for args in [
        ["update", "Fake Scheme", "-y"],
        ["update", "Fake Scheme", "--dry-run"],
    ] {
        let run = run(&sandbox, store.url(), Some(&data), &args);
        assert_eq!(run.code, 1, "{args:?}: {run}");
        assert!(kept_line(&run), "{args:?}: {run}");
    }
    assert!(record.exists());
    assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

/// The directory every sandboxed `HOME` and `XDG_*` sits in.
fn root(sandbox: &Sandbox) -> PathBuf {
    sandbox.home_dir().parent().unwrap().to_path_buf()
}

/// The lines of `text` that name `marker`.
fn naming<'a>(text: &'a str, marker: &str) -> Vec<&'a str> {
    text.lines().filter(|line| line.contains(marker)).collect()
}

/// A newline in a component's file name splits neither the check's error line
/// nor the path of the record beside it.
#[test]
fn a_kept_record_beside_a_name_holding_a_newline_is_one_error_line() {
    let sandbox = Sandbox::new();
    let schemes = sandbox.data_home().join("color-schemes");
    let scheme = schemes.join("Forged\nerror: c-name.colors");
    std::fs::create_dir_all(&schemes).unwrap();
    std::fs::write(&scheme, OLD_CONTENT).unwrap();
    common::write_registry(
        &sandbox,
        "colorschemes.knsregistry",
        112,
        "Fake Scheme",
        "1.0",
        &scheme.display().to_string(),
        Some(common::SCHEME_ID),
    );
    // A record that is no regular file is kept, since it may name a backup.
    std::fs::create_dir_all(schemes.join(".Forged\nerror: c-name.colors.plasmoid-updater-backup"))
        .unwrap();
    let store = FakeStore::start(Listing::default());

    let run = run(&sandbox, store.url(), None, &["check"]);

    let expected = format!(
        "error: failed to check \"Fake Scheme\": interrupted install, its install record \"{}/.Forged\\nerror: c-name.colors.plasmoid-updater-backup\" is kept because it is not a regular file; check the component, then delete that record to update it",
        schemes.display()
    );
    assert_eq!(naming(&run.stderr, "c-name"), [expected.as_str()], "{run}");
    assert_eq!(run.code, 1, "{run}");
}

/// A newline in `$XDG_CACHE_HOME` splits neither the repair's warning about a
/// record naming a backup elsewhere nor the check's line about that record.
#[test]
fn a_cache_home_holding_a_newline_splits_no_line_about_a_kept_record() {
    let (sandbox, store, record) = kept_record();
    let root = root(&sandbox);
    let cache = root.join("forged\nerror: c-cache");
    std::fs::create_dir_all(&cache).unwrap();

    let run = run_with_env(
        &sandbox,
        store.url(),
        &[("XDG_CACHE_HOME", &cache)],
        &["update", "-y"],
    );

    let (record, root) = (record.display(), root.display());
    let why = format!(
        "its backup \"{root}/other-cache/plasmoid-updater/backups/2020-01-01T00-00-00/color-schemes/FakeScheme.colors\" lies outside \"{root}/forged\\nerror: c-cache/plasmoid-updater/backups\"; check the component, then delete that record to update it"
    );
    assert_eq!(
        naming(&run.stderr, "c-cache"),
        [
            format!("warn: keeping the install record \"{record}\" and restoring nothing: {why}"),
            format!(
                "error: failed to check \"Fake Scheme\": interrupted install, its install record \"{record}\" is kept because {why}"
            ),
        ],
        "{run}"
    );
}

/// An I/O failure on a path holding a newline is one row of the failure table
/// and one line of the reporter, and `--json` carries the same text.
#[test]
fn an_io_failure_on_a_path_holding_a_newline_is_one_failure_row() {
    if nix::unistd::Uid::effective().is_root() {
        eprintln!("skipped: root searches a mode-0644 directory");
        return;
    }
    let sandbox = Sandbox::new();
    let data = root(&sandbox).join("forged\nerror: c-io");
    let schemes = data.join("color-schemes");
    std::fs::create_dir_all(&schemes).unwrap();
    std::fs::write(schemes.join(SCHEME_FILE), OLD_CONTENT).unwrap();
    common::write_registry(
        &sandbox,
        "colorschemes.knsregistry",
        112,
        "Fake Scheme",
        "1.0",
        &schemes.join(SCHEME_FILE).display().to_string(),
        Some(common::SCHEME_ID),
    );
    std::fs::rename(
        sandbox.data_home().join("knewstuff3"),
        data.join("knewstuff3"),
    )
    .unwrap();
    let store = FakeStore::start(Listing::default());
    let env = [("XDG_DATA_HOME", data.as_path())];

    // Nothing in the directory can be looked at, so the backup fails on the
    // component's own path.
    std::fs::set_permissions(&schemes, std::fs::Permissions::from_mode(0o644)).unwrap();
    let table = run_with_env(&sandbox, store.url(), &env, &["update", "-y"]);
    let json = run_with_env(&sandbox, store.url(), &env, &["update", "-y", "--json"]);
    std::fs::set_permissions(&schemes, std::fs::Permissions::from_mode(0o755)).unwrap();

    let message = format!(
        "\"{}/forged\\nerror: c-io/color-schemes/FakeScheme.colors\": Permission denied (os error 13)",
        root(&sandbox).display()
    );
    assert_eq!(
        naming(&table.stderr, "c-io"),
        [
            format!("\u{2717} Fake Scheme [ failed ] {message}"),
            format!("Fake Scheme  [ install ]  {message}"),
        ],
        "{table}"
    );
    let document: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
    assert_eq!(
        document["failed"][0]["message"].as_str(),
        Some(message.as_str()),
        "{json}"
    );
}

#[test]
fn check_json_keeps_its_top_level_keys_beside_a_record_row() {
    let (sandbox, store, _record) = kept_record();

    let run = run(&sandbox, store.url(), None, &["check", "--json"]);

    let document: serde_json::Value = serde_json::from_str(&run.stdout).unwrap();
    let mut keys: Vec<&str> = document
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "available_updates",
            "diagnostics",
            "skipped",
            "unavailable",
            "unmatched"
        ],
        "{run}"
    );
    let reason = document["diagnostics"][0]["reason"].as_str().unwrap_or("");
    assert!(
        reason.starts_with("interrupted install, its install record "),
        "{run}"
    );
}

/// An unreadable `knewstuff3` directory hides every type's registry in it, so
/// the record scan names the directory once; one line per type would say the
/// same thing fifteen times.
#[test]
fn an_unreadable_registry_dir_is_one_record_scan_line_naming_it() {
    if nix::unistd::Uid::effective().is_root() {
        eprintln!("skipped: root reads a mode-000 directory");
        return;
    }
    let sandbox = Sandbox::new();
    let knewstuff = sandbox.data_home().join("knewstuff3");
    std::fs::create_dir_all(&knewstuff).unwrap();
    std::fs::set_permissions(&knewstuff, std::fs::Permissions::from_mode(0o000)).unwrap();
    let store = FakeStore::start(Listing::default());

    let run = run(&sandbox, store.url(), None, &["update", "-y"]);
    std::fs::set_permissions(&knewstuff, std::fs::Permissions::from_mode(0o755)).unwrap();

    let expected = format!(
        "warn: cannot read the KNewStuff registries in {knewstuff:?} (Permission denied (os error 13)); install records beside the components they list may be skipped, so this run deletes no old backup"
    );
    let lines: Vec<&str> = run
        .stderr
        .lines()
        .filter(|line| line.contains("KNewStuff registr"))
        .collect();
    assert_eq!(lines, [expected.as_str()], "{run}");
    assert_eq!(run.code, 3, "{run}");
}
