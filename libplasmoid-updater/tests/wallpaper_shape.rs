// SPDX-License-Identifier: GPL-3.0-or-later

//! A wallpaper installed as a directory whose store entry now serves one
//! image: the directory keeps its path and its metadata and holds the new
//! image, and a wallpaper installed as one file keeps today's install. Each
//! test runs in its own sandboxed child process (see `common`).

#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "test helpers outside #[test] fns")]

mod common;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

use common::{NEW_VERSION, OLD_VERSION, Sandbox};
use libplasmoid_updater::{
    ComponentType, Config, FailureKind, Reporter, UpdateResult, check, get_installed, update,
};
use log::{LevelFilter, Log, Metadata, Record};

struct Quiet;

impl Reporter for Quiet {}

const WALLPAPER_ID: u64 = 999_301;
const WALLPAPER_NAME: &str = "Fake Forest";
const WALLPAPER_DIR: &str = "FakeForest";
/// `KDE Wallpaper (other)`.
const WALLPAPER_CATEGORY: u16 = 299;
const OLD_IMAGE: &str = "old-image";
const OLD_SCREENSHOT: &str = "old-screenshot";
/// A 2x1 RGB PNG (`magick identify`: `PNG 2x1`).
const PNG_2X1: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x02\x00\x00\x00\x01\x08\x02\x00\x00\x00\x7b\x40\xe8\xdd\x00\x00\x00\x0d\x49\x44\x41\x54\x78\x9c\x63\x68\x70\x50\x00\x22\x00\x06\xe7\x01\xc1\x53\x8c\x54\x83\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";
const RECORD_SUFFIX: &str = ".plasmoid-updater-backup";

fn config(api_url: &str) -> Config {
    Config::new()
        .with_api_url(api_url)
        .with_skip_plasma_detection(true)
        .with_inhibit_idle(false)
}

// --- log capture in the child ---

static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());

struct Capture;

impl Log for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        LINES
            .lock()
            .unwrap()
            .push(format!("{}: {}", record.target(), record.args()));
    }

    fn flush(&self) {}
}

static CAPTURE: Capture = Capture;

// --- the fake store ---

/// A store answering the wallpaper's per-id lookup with an entry at
/// [`NEW_VERSION`] whose one link serves `body` as `file`, with its MD5, and an
/// empty catalog page otherwise.
fn start_store(file: &'static str, body: Vec<u8>) -> String {
    start_store_at(NEW_VERSION, file, body)
}

/// [`start_store`] with the entry at `version`.
fn start_store_at(version: &'static str, file: &'static str, body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let host = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let entry = format!(
        "<?xml version=\"1.0\"?>\n<ocs><meta><status>ok</status><statuscode>100</statuscode>\
         <message></message><totalitems>1</totalitems><itemsperpage>100</itemsperpage></meta>\
         <data><content details=\"full\"><id>{WALLPAPER_ID}</id><name>{WALLPAPER_NAME}</name>\
         <version>{version}</version><typeid>{WALLPAPER_CATEGORY}</typeid>\
         <changed>2026-10-01T00:00:00+00:00</changed>\
         <downloadlink1>{host}/dl/{file}</downloadlink1>\
         <download_version1>{version}</download_version1>\
         <downloadmd5sum1>{md5:x}</downloadmd5sum1></content></data></ocs>",
        md5 = md5::compute(&body),
    );
    let empty = "<?xml version=\"1.0\"?>\n<ocs><meta><status>ok</status><statuscode>100</statuscode>\
                 <message></message><totalitems>0</totalitems><itemsperpage>100</itemsperpage></meta>\
                 <data></data></ocs>";
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            if reader.read_line(&mut request).is_err() {
                continue;
            }
            let mut header = String::new();
            while reader.read_line(&mut header).is_ok_and(|n| n > 2) {
                header.clear();
            }
            let target = request.split_whitespace().nth(1).unwrap_or("").to_string();
            let answer: &[u8] = if target == format!("/dl/{file}") {
                &body
            } else if target == format!("/ocs/v1/content/data/{WALLPAPER_ID}") {
                entry.as_bytes()
            } else {
                empty.as_bytes()
            };
            let mut response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                answer.len()
            )
            .into_bytes();
            response.extend_from_slice(answer);
            if let Err(e) = stream.write_all(&response) {
                eprintln!("fake store: answering {target}: {e}");
            }
        }
    });
    format!("{host}/ocs/v1")
}

/// A `.tar.gz` holding `files`, each at its relative path, built with the
/// system `tar`.
fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("src");
    let mut roots = std::collections::BTreeSet::new();
    for (relative, content) in files {
        let path = src.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        roots.insert(relative.split('/').next().unwrap().to_string());
    }
    let archive = dir.path().join("served.tar.gz");
    let status = Command::new("tar")
        .args(["--create", "--gzip", "--file"])
        .arg(&archive)
        .arg("--directory")
        .arg(&src)
        .args(&roots)
        .status()
        .unwrap();
    assert!(status.success(), "tar failed building the fixture archive");
    std::fs::read(archive).unwrap()
}

// --- fixtures ---

fn wallpapers(sandbox: &Sandbox) -> PathBuf {
    sandbox.data_home().join("wallpapers")
}

fn wallpaper_dir(sandbox: &Sandbox) -> PathBuf {
    wallpapers(sandbox).join(WALLPAPER_DIR)
}

/// Registers the wallpaper at `installed_file`, as KNewStuff records it.
fn register(sandbox: &Sandbox, installed_file: &str) {
    common::write_registry(
        sandbox,
        "wallpaper.knsregistry",
        WALLPAPER_CATEGORY,
        WALLPAPER_NAME,
        OLD_VERSION,
        installed_file,
        Some(WALLPAPER_ID),
    );
}

/// A wallpaper package directory at 1.0: `metadata.json`, one image and a
/// screenshot, registered as KNewStuff records an unpacked archive (`<dir>/*`).
fn install_package(sandbox: &Sandbox) -> PathBuf {
    let dir = wallpaper_dir(sandbox);
    std::fs::create_dir_all(dir.join("contents/images")).unwrap();
    std::fs::write(
        dir.join("metadata.json"),
        format!(
            r#"{{"KPlugin":{{"Id":"{WALLPAPER_DIR}","Name":"{WALLPAPER_NAME}","Version":"{OLD_VERSION}"}}}}"#
        ),
    )
    .unwrap();
    std::fs::write(dir.join("contents/images/1920x1080.png"), OLD_IMAGE).unwrap();
    std::fs::write(dir.join("contents/screenshot.png"), OLD_SCREENSHOT).unwrap();
    register(sandbox, &format!("{}/*", dir.display()));
    dir
}

/// Every entry under `dir`, relative, a directory with a trailing `/`, sorted.
fn entries(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            let shown = path.strip_prefix(dir).unwrap().display().to_string();
            if std::fs::symlink_metadata(&path).unwrap().is_dir() {
                out.push(format!("{shown}/"));
                stack.push(path);
            } else {
                out.push(shown);
            }
        }
    }
    out.sort();
    out
}

/// Every file under `dir` with its bytes, keyed by its relative path.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    entries(dir)
        .into_iter()
        .filter(|entry| !entry.ends_with('/'))
        .map(|entry| {
            let bytes = std::fs::read(dir.join(&entry)).unwrap();
            (entry, bytes)
        })
        .collect()
}

fn registry(sandbox: &Sandbox) -> String {
    std::fs::read_to_string(sandbox.data_home().join("knewstuff3/wallpaper.knsregistry")).unwrap()
}

/// The text of every `<tag>` element in `xml`, in order.
fn elements(xml: &str, tag: &str) -> Vec<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    xml.split(open.as_str())
        .skip(1)
        .map(|rest| rest.split(close.as_str()).next().unwrap().to_string())
        .collect()
}

/// Every path under the run's backups dir named `name`.
fn backups_named(sandbox: &Sandbox, name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![sandbox.cache_dir().join("plasmoid-updater/backups")];
    while let Some(dir) = pending.pop() {
        let Ok(listing) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in listing {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .is_some_and(|entry_name| entry_name == name)
            {
                found.push(path.clone());
            }
            if path.is_dir() {
                pending.push(path);
            }
        }
    }
    found
}

fn record_beside(component: &Path) -> PathBuf {
    let mut name = std::ffi::OsString::from(".");
    name.push(component.file_name().unwrap());
    name.push(RECORD_SUFFIX);
    component.with_file_name(name)
}

/// The wallpaper path the child's sandbox holds, as discovery spells it.
fn child_wallpaper(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os("XDG_DATA_HOME").unwrap())
        .join("wallpapers")
        .join(name)
}

/// The child's run for the wallpaper at `path` that updates: the check offers
/// it, the update lands it verified at the scanned path, and a second check
/// offers nothing while discovery still lists it at the new version. `also`
/// runs on the child's own legs before it marks the body complete, so its
/// failure names a body that did not finish.
fn updates_at_checking(child: common::Child, path: &Path, also: impl FnOnce()) {
    let config = config(&child.store_url);
    let found = check(&config, &()).unwrap();
    assert_eq!(found.available_updates.len(), 1, "{found:?}");
    let scanned = &found.available_updates[0].installed;
    assert_eq!(scanned.component_type, ComponentType::Wallpaper);
    assert_eq!(scanned.path.as_path(), path, "{found:?}");

    let result = update(&config, &Quiet).unwrap();
    assert!(result.failed.is_empty(), "the update failed: {result:?}");
    assert_eq!(result.succeeded.len(), 1, "{result:?}");
    assert_eq!(result.succeeded[0].path, scanned.path, "{result:?}");
    assert_eq!(result.succeeded[0].version, NEW_VERSION, "{result:?}");

    let again = check(&config, &()).unwrap();
    assert!(
        again.available_updates.is_empty()
            && again.diagnostics.is_empty()
            && again.skipped.is_empty(),
        "the second check: {again:?}"
    );
    let installed = get_installed(&config).unwrap();
    assert_eq!(installed.len(), 1, "{installed:?}");
    assert_eq!(installed[0].path, scanned.path, "{installed:?}");
    assert_eq!(installed[0].version, NEW_VERSION, "{installed:?}");
    also();
    child.done();
}

/// The child's run for a wallpaper at `name` that updates in place.
fn updates_in_place_checking(child: common::Child, name: &str, also: impl FnOnce()) {
    updates_at_checking(child, &child_wallpaper(name), also);
}

/// The child's run for a wallpaper at `name` that updates in place.
fn updates_in_place(child: common::Child, name: &str) {
    updates_in_place_checking(child, name, || {});
}

/// The child's run for an update that fails the wallpaper: one failure of
/// `kind` with exactly `message`.
fn fails_with(child: common::Child, kind: FailureKind, message: &str) {
    let result: UpdateResult = update(&config(&child.store_url), &Quiet).unwrap();
    assert!(result.succeeded.is_empty(), "{result:?}");
    assert_eq!(result.failed.len(), 1, "{result:?}");
    assert_eq!(result.failed[0].kind, kind, "{result:?}");
    assert_eq!(result.failed[0].message, message, "{result:?}");
    child.done();
}

/// Runs `test`'s child for a package directory served `body` as `served`,
/// then checks the failure left it untouched: the directory keeps its inode
/// and its files, and nothing is backed up.
fn fails_untouched(test: &str, served: &'static str, body: &[u8]) {
    let sandbox = Sandbox::new();
    let dir = install_package(&sandbox);
    let before = snapshot(&dir);
    let inode = std::fs::metadata(&dir).unwrap().ino();
    sandbox.run_child(test, &start_store(served, body.to_vec()));
    assert_eq!(
        std::fs::metadata(&dir).unwrap().ino(),
        inode,
        "the directory was replaced"
    );
    assert_eq!(snapshot(&dir), before, "the directory changed");
    let backups = backups_named(&sandbox, WALLPAPER_DIR);
    assert!(
        backups.is_empty(),
        "the wallpaper was backed up: {backups:?}"
    );
}

/// The package directory after an update from `file`: exactly its patched
/// `metadata.json` plus `image`, holding `body`.
fn assert_rebuilt_package(sandbox: &Sandbox, image: &str, body: &[u8]) {
    let dir = wallpaper_dir(sandbox);
    assert_eq!(
        entries(&dir),
        [
            "contents/".to_string(),
            "contents/images/".to_string(),
            image.to_string(),
            "metadata.json".to_string(),
        ],
        "the rebuilt directory"
    );
    assert_eq!(
        std::fs::read(dir.join(image)).unwrap(),
        body,
        "the image is not the download"
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("metadata.json")).unwrap()).unwrap();
    assert_eq!(
        metadata,
        serde_json::json!({
            "KPlugin": {"Id": WALLPAPER_DIR, "Name": WALLPAPER_NAME, "Version": NEW_VERSION}
        }),
        "the kept metadata.json"
    );
}

/// `test`'s child, run under `strace` with `inject` applied to the first
/// `renameat2` naming `path`, or `None` on a host without `strace`.
fn under_strace(
    sandbox: &Sandbox,
    test: &str,
    store_url: &str,
    path: &Path,
    inject: &str,
) -> Option<std::process::Output> {
    let inject = format!("inject=renameat2:{inject}:when=1");
    under_strace_injecting(sandbox, test, store_url, &[path], &[inject.as_str()])
}

/// `test`'s child, run under `strace` with `injects` applied to the `rename`
/// and `renameat2` calls naming one of `paths`, or `None` on a host without
/// `strace`.
fn under_strace_injecting(
    sandbox: &Sandbox,
    test: &str,
    store_url: &str,
    paths: &[&Path],
    injects: &[&str],
) -> Option<std::process::Output> {
    if Command::new("strace").arg("-V").output().is_err() {
        eprintln!("skipped: no strace on this host to inject the fault with");
        return None;
    }
    let inner = sandbox.child_command(test, store_url);
    let mut command = sandbox.command("strace");
    command.args(["-f", "-o", "/dev/null"]);
    for path in paths {
        command.arg("-P").arg(path);
    }
    command.args(["-e", "trace=rename,renameat2"]);
    for inject in injects {
        command.args(["-e", inject]);
    }
    command.arg(inner.get_program());
    command.args(inner.get_args());
    for (key, value) in inner.get_envs() {
        if let Some(value) = value {
            command.env(key, value);
        }
    }
    Some(command.output().unwrap())
}

// --- the directory wallpaper served one image ---

#[test]
fn a_directory_wallpaper_updates_from_an_archive_holding_one_loose_image() {
    if let Some(child) = common::child() {
        updates_in_place(child, WALLPAPER_DIR);
        return;
    }
    let sandbox = Sandbox::new();
    install_package(&sandbox);
    sandbox.run_child(
        "a_directory_wallpaper_updates_from_an_archive_holding_one_loose_image",
        &start_store("forest.tar.gz", tar_gz(&[("forest.png", PNG_2X1)])),
    );
    assert_rebuilt_package(&sandbox, "contents/images/2x1.png", PNG_2X1);
}

/// The rebuilt-directory arm takes an archive holding one loose image and
/// nothing else: a second image in the same archive is refused by the
/// plugin-id check, the installed directory untouched.
#[test]
fn a_two_image_archive_is_refused_as_another_widget() {
    const MESSAGE: &str = "store entry is a different widget: installed \"FakeForest\", the package records no plugin id";
    if let Some(child) = common::child() {
        fails_with(child, FailureKind::Install, MESSAGE);
        return;
    }
    fails_untouched(
        "a_two_image_archive_is_refused_as_another_widget",
        "forest.tar.gz",
        &tar_gz(&[("forest.png", PNG_2X1), ("beach.png", PNG_2X1)]),
    );
}

/// The exchange that swaps the rebuilt directory in fails (`EIO` injected on
/// it): the backup is put back and the install record goes.
#[test]
fn a_failed_exchange_restores_the_directory_and_leaves_no_record() {
    const TEST: &str = "a_failed_exchange_restores_the_directory_and_leaves_no_record";
    if let Some(child) = common::child() {
        let dir = child_wallpaper(WALLPAPER_DIR);
        fails_with(
            child,
            FailureKind::Install,
            &format!("\"{}\": Input/output error (os error 5)", dir.display()),
        );
        return;
    }
    let sandbox = Sandbox::new();
    let dir = install_package(&sandbox);
    let before = snapshot(&dir);
    let store = start_store("forest.png", PNG_2X1.to_vec());
    let Some(output) = under_strace(&sandbox, TEST, &store, &dir, "error=EIO") else {
        return;
    };
    assert!(
        output.status.success() && sandbox.child_marker().exists(),
        "child failed ({})\n--- stderr\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr),
    );
    assert_eq!(entries(&dir), entries_of(&before), "the restored tree");
    assert_eq!(snapshot(&dir), before, "the restored bytes");
    assert!(
        !record_beside(&dir).exists(),
        "an install record stayed behind"
    );
    assert_eq!(
        backups_named(&sandbox, WALLPAPER_DIR).len(),
        1,
        "the exchange failed after the backup, so exactly one backup is expected"
    );
}

/// The directories a snapshot's files imply, plus the files, sorted the way
/// [`entries`] lists them.
fn entries_of(files: &BTreeMap<String, Vec<u8>>) -> Vec<String> {
    let mut out: Vec<String> = files.keys().cloned().collect();
    for file in files.keys() {
        let mut parent = Path::new(file).parent();
        while let Some(dir) = parent.filter(|dir| !dir.as_os_str().is_empty()) {
            out.push(format!("{}/", dir.display()));
            parent = dir.parent();
        }
    }
    out.sort();
    out.dedup();
    out
}

/// A run killed at the exchange (after its backup and its install record) is
/// repaired by the next `update` before that run installs, and the next run
/// then updates the wallpaper in place.
#[test]
fn a_run_killed_before_the_swap_is_repaired_before_the_next_install() {
    const TEST: &str = "a_run_killed_before_the_swap_is_repaired_before_the_next_install";
    if let Some(child) = common::child() {
        log::set_logger(&CAPTURE).unwrap();
        log::set_max_level(LevelFilter::Trace);
        let dir = child_wallpaper(WALLPAPER_DIR);
        let result = update(&config(&child.store_url), &Quiet).unwrap();
        assert!(result.failed.is_empty(), "the update failed: {result:?}");
        assert_eq!(result.succeeded.len(), 1, "{result:?}");
        let lines = LINES.lock().unwrap().clone();
        let restored = format!("restore: restored {dir:?} from ");
        let copied = format!("install: copied wallpaper dir to {dir:?}");
        let restored_at = lines.iter().position(|line| line.starts_with(&restored));
        let copied_at = lines.iter().position(|line| *line == copied);
        assert!(
            matches!((restored_at, copied_at), (Some(r), Some(c)) if r < c),
            "no repair before the install: {lines:#?}"
        );
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    let dir = install_package(&sandbox);
    let before = snapshot(&dir);
    let store = start_store("forest.png", PNG_2X1.to_vec());
    let Some(killed) = under_strace(&sandbox, TEST, &store, &dir, "signal=SIGKILL") else {
        return;
    };
    assert!(
        !sandbox.child_marker().exists(),
        "the run was not killed\n--- stderr\n{}",
        String::from_utf8_lossy(&killed.stderr),
    );
    assert!(
        record_beside(&dir).exists(),
        "the killed run left no install record"
    );
    assert_eq!(
        snapshot(&dir),
        before,
        "the killed run changed the directory"
    );
    sandbox.run_child(TEST, &store);
    assert_rebuilt_package(&sandbox, "contents/images/2x1.png", PNG_2X1);
    assert!(
        !record_beside(&dir).exists(),
        "an install record stayed behind"
    );
}

/// A download name that decodes to a path is no file name: the update fails
/// the wallpaper before any backup, with the no-file-name text.
#[test]
fn a_download_name_that_decodes_to_a_path_fails_before_any_backup() {
    if let Some(child) = common::child() {
        fails_with(
            child,
            FailureKind::Install,
            "downloaded image has no file name to put in the wallpaper folder (\"a/b.png\")",
        );
        return;
    }
    let sandbox = Sandbox::new();
    let dir = wallpapers(&sandbox).join("Sweet");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.jpg"), "old-a").unwrap();
    register(&sandbox, &format!("{}/*", dir.display()));
    let inode = std::fs::metadata(&dir).unwrap().ino();
    sandbox.run_child(
        "a_download_name_that_decodes_to_a_path_fails_before_any_backup",
        &start_store("a%2Fb.png", PNG_2X1.to_vec()),
    );
    assert_eq!(std::fs::metadata(&dir).unwrap().ino(), inode);
    assert_eq!(
        snapshot(&dir),
        BTreeMap::from([("a.jpg".to_string(), b"old-a".to_vec())])
    );
    let backups = backups_named(&sandbox, "Sweet");
    assert!(
        backups.is_empty(),
        "the wallpaper was backed up: {backups:?}"
    );
}

/// A download name whose `%xx` escapes do not decode to UTF-8 names no file:
/// a plain folder fails before any backup, naming it the way the store served
/// it.
#[test]
fn a_download_name_that_does_not_decode_to_utf8_fails_before_any_backup() {
    if let Some(child) = common::child() {
        fails_with(
            child,
            FailureKind::Install,
            "downloaded image has no file name to put in the wallpaper folder (\"%FF.png\")",
        );
        return;
    }
    let sandbox = Sandbox::new();
    let dir = wallpapers(&sandbox).join("Sweet");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.jpg"), "old-a").unwrap();
    register(&sandbox, &format!("{}/*", dir.display()));
    let inode = std::fs::metadata(&dir).unwrap().ino();
    sandbox.run_child(
        "a_download_name_that_does_not_decode_to_utf8_fails_before_any_backup",
        &start_store("%FF.png", PNG_2X1.to_vec()),
    );
    assert_eq!(std::fs::metadata(&dir).unwrap().ino(), inode);
    assert_eq!(
        snapshot(&dir),
        BTreeMap::from([("a.jpg".to_string(), b"old-a".to_vec())])
    );
    let backups = backups_named(&sandbox, "Sweet");
    assert!(
        backups.is_empty(),
        "the wallpaper was backed up: {backups:?}"
    );
}

// --- the wallpaper installed as one file ---

// --- the registry line the writer records for a directory ---

/// A directory wallpaper's update records KNewStuff's own `<dir>/*` spelling,
/// and the child's next check and `get_installed` still resolve that entry to
/// the same component.
#[test]
fn a_directory_wallpaper_update_records_knewstuffs_wildcard() {
    if let Some(child) = common::child() {
        updates_in_place(child, WALLPAPER_DIR);
        return;
    }
    let sandbox = Sandbox::new();
    let dir = install_package(&sandbox);
    sandbox.run_child(
        "a_directory_wallpaper_update_records_knewstuffs_wildcard",
        &start_store("forest.png", PNG_2X1.to_vec()),
    );
    assert_eq!(
        registry_entries(&sandbox),
        [Entry {
            id: WALLPAPER_ID.to_string(),
            version: NEW_VERSION.to_string(),
            files: vec![format!("{}/*", dir.display())],
        }],
        "the registry: {}",
        registry(&sandbox)
    );
}

/// An entry an earlier release wrote for a directory wallpaper as
/// `<dir>/metadata.json` still resolves to the wallpaper, and its next update
/// rewrites that one entry in place to KNewStuff's `<dir>/*`: no second entry
/// appears, the entry takes the store's fields, and a foreign entry stays byte
/// for byte.
#[test]
fn an_earlier_releases_metadata_json_entry_is_rewritten_to_the_wildcard() {
    if let Some(child) = common::child() {
        updates_once(child);
        return;
    }
    let sandbox = Sandbox::new();
    let dir = install_package(&sandbox);
    let gone = format!("{}/gone.png", dir.display());
    register_entries(
        &sandbox,
        &[
            (999_302, "Gone", vec![gone.clone()]),
            (
                WALLPAPER_ID,
                WALLPAPER_NAME,
                vec![format!("{}/metadata.json", dir.display())],
            ),
        ],
    );
    let before = registry(&sandbox);
    let foreign = format!("{}</stuff>", before.split("</stuff>").next().unwrap());
    sandbox.run_child(
        "an_earlier_releases_metadata_json_entry_is_rewritten_to_the_wildcard",
        &start_store("forest.png", PNG_2X1.to_vec()),
    );
    assert!(
        registry(&sandbox).starts_with(&foreign),
        "the foreign entry changed: {}",
        registry(&sandbox)
    );
    assert_eq!(
        registry_entries(&sandbox),
        [
            Entry {
                id: "999302".to_string(),
                version: OLD_VERSION.to_string(),
                files: vec![gone],
            },
            Entry {
                id: WALLPAPER_ID.to_string(),
                version: NEW_VERSION.to_string(),
                files: vec![format!("{}/*", dir.display())],
            },
        ],
        "the registry: {}",
        registry(&sandbox)
    );
}

// --- a wallpaper nested into its own metadata.json ---

/// The `metadata.json` package archive the store serves at `version`.
fn json_archive(version: &str) -> Vec<u8> {
    let metadata = format!(
        r#"{{"KPlugin":{{"Id":"{WALLPAPER_DIR}","Name":"{WALLPAPER_NAME}","Version":"{version}"}}}}"#
    );
    let image = format!("new-image-{version}");
    tar_gz(&[
        ("FakeForest/metadata.json", metadata.as_bytes()),
        ("FakeForest/contents/images/1920x1080.png", image.as_bytes()),
    ])
}

/// Writes the wallpaper registry holding one entry at `OLD_VERSION` per
/// `(id, name, installedfiles)`, each `installedfile` on its own line.
fn register_entries(sandbox: &Sandbox, entries: &[(u64, &str, Vec<String>)]) {
    let stuff: String = entries
        .iter()
        .map(|(id, name, files)| {
            let lines: String = files
                .iter()
                .map(|file| format!("    <installedfile>{file}</installedfile>\n"))
                .collect();
            format!(
                "  <stuff category=\"{WALLPAPER_CATEGORY}\">\n    <name>{name}</name>\n    <providerid>api.kde-look.org</providerid>\n    <version>{OLD_VERSION}</version>\n{lines}    <id>{id}</id>\n    <status>installed</status>\n  </stuff>\n"
            )
        })
        .collect();
    let registry = sandbox.data_home().join("knewstuff3/wallpaper.knsregistry");
    std::fs::create_dir_all(registry.parent().unwrap()).unwrap();
    std::fs::write(
        registry,
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE khotnewstuff3>\n<hotnewstuffregistry>\n{stuff}</hotnewstuffregistry>\n"
        ),
    )
    .unwrap();
}

/// One registry entry as the assertions compare it: its id, its version and
/// its `installedfile` lines, in order.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    id: String,
    version: String,
    files: Vec<String>,
}

/// Every `<stuff>` entry of the wallpaper registry, in order.
fn registry_entries(sandbox: &Sandbox) -> Vec<Entry> {
    registry(sandbox)
        .split("<stuff ")
        .skip(1)
        .map(|rest| {
            let block = rest.split("</stuff>").next().unwrap();
            Entry {
                id: elements(block, "id").concat(),
                version: elements(block, "version").concat(),
                files: elements(block, "installedfile"),
            }
        })
        .collect()
}

/// The child's run for one update that lands one component, whichever
/// version the store offers.
fn updates_once(child: common::Child) {
    let result = update(&config(&child.store_url), &Quiet).unwrap();
    assert!(result.failed.is_empty(), "the update failed: {result:?}");
    assert_eq!(result.succeeded.len(), 1, "{result:?}");
    assert_eq!(
        result.succeeded[0].path,
        child_wallpaper(WALLPAPER_DIR),
        "{result:?}"
    );
    child.done();
}

/// The child's run for a registry entry naming a run root: the entry is no
/// component, so nothing is offered, updated or listed.
fn nothing_updates(child: common::Child) {
    let config = config(&child.store_url);
    let found = check(&config, &()).unwrap();
    assert!(found.available_updates.is_empty(), "{found:?}");
    let result = update(&config, &Quiet).unwrap();
    assert!(
        result.succeeded.is_empty() && result.failed.is_empty(),
        "{result:?}"
    );
    assert!(get_installed(&config).unwrap().is_empty());
    child.done();
}

// --- a package under the home directory ---

// --- a run root or a type's install directory is never a component ---

// --- the entry discovery lists, by its first line that holds a path ---

// --- a record an earlier release left beside a type folder ---

/// The same record, with no registry entry naming the folder it sits beside:
/// only the recover directories' parent site can find it, so a narrowed site
/// set leaves the half-written folder unrepaired.
#[test]
fn a_record_left_beside_the_wallpapers_folder_is_found_without_a_registry_entry() {
    const TEST: &str =
        "a_record_left_beside_the_wallpapers_folder_is_found_without_a_registry_entry";
    if let Some(child) = common::child() {
        nothing_updates(child);
        return;
    }
    let sandbox = Sandbox::new();
    let folder = wallpapers(&sandbox);
    install_package(&sandbox);
    std::fs::remove_file(sandbox.data_home().join("knewstuff3/wallpaper.knsregistry")).unwrap();
    std::fs::write(folder.join("keep.png"), OLD_IMAGE).unwrap();
    let before = snapshot(&folder);
    let backup = sandbox
        .cache_dir()
        .join("plasmoid-updater/backups/2020-01-01T00-00-00/wallpapers/wallpapers");
    for (relative, bytes) in &before {
        let path = backup.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("half.png"), "half").unwrap();
    let record = record_beside(&folder);
    let mut line = backup.as_os_str().as_encoded_bytes().to_vec();
    line.push(b'\n');
    std::fs::write(&record, line).unwrap();
    sandbox.run_child(
        TEST,
        &start_store("forest.tar.gz", json_archive(NEW_VERSION)),
    );
    assert_eq!(
        snapshot(&folder),
        before,
        "the wallpapers folder after the run"
    );
    assert!(!record.exists(), "the record survived the repair");
}
