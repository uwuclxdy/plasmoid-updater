// SPDX-License-Identifier: GPL-3.0-or-later

//! An update that fails before any step writes the component (its checksum,
//! its extraction, a package check, a lookup of what the type installs from
//! the unpacked tree) leaves the component as it was: no backup is taken and
//! none is restored over it. One that fails while the install writes it still
//! puts the backup back. Each test runs in its own sandboxed child process
//! (see `common`).

#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "test helpers outside #[test] fns")]

mod common;

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use common::{CatalogWidget, FakeStore, Listing, Sandbox};
use libplasmoid_updater::{Config, FailureKind, Reporter, update};

struct Quiet;

impl Reporter for Quiet {}

const WIDGET_DIR: &str = "org.fake.widget";
/// A file the installed widget holds beside its metadata, which the store's
/// package does not carry.
const KEPT_FILE: &str = "kept-by-the-user";
const KEPT_CONTENT: &str = "added before the run\n";
/// gzip's magic followed by bytes no gzip reader accepts.
const CORRUPT_GZIP: &[u8] = &[0x1f, 0x8b, 0x08, 0x00, 0xde, 0xad, 0xbe, 0xef];

fn config(api_url: &str) -> Config {
    Config::new()
        .with_api_url(api_url)
        .with_skip_plasma_detection(true)
        .with_inhibit_idle(false)
}

fn store_widget() -> CatalogWidget {
    CatalogWidget {
        id: 424_242,
        name: "Fake Widget",
        type_id: 713,
        version: "2.0",
    }
}

fn widget_dir(sandbox: &Sandbox) -> PathBuf {
    sandbox
        .data_home()
        .join("plasma/plasmoids")
        .join(WIDGET_DIR)
}

/// Installs the widget at 1.0 with [`KEPT_FILE`] in it, and returns its
/// directory's inode.
fn install_widget(sandbox: &Sandbox) -> u64 {
    let dir = widget_dir(sandbox);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("metadata.json"),
        format!(
            r#"{{"KPlugin": {{"Name": "Fake Widget", "Id": "{WIDGET_DIR}", "Version": "1.0"}}}}"#
        ),
    )
    .unwrap();
    std::fs::write(dir.join(KEPT_FILE), KEPT_CONTENT).unwrap();
    std::fs::metadata(&dir).unwrap().ino()
}

/// A `kpackagetool6` that fails every call, so a test reaching the install
/// step never runs the host's real tool.
fn refuse_kpackagetool(sandbox: &Sandbox) {
    sandbox.fake_tool(
        "kpackagetool6",
        "echo \"kpackagetool6 ran: $*\" >&2\nexit 1\n",
    );
}

/// Every path under the run's backups dir named `name`.
fn backups_named(sandbox: &Sandbox, name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![sandbox.cache_dir().join("plasmoid-updater/backups")];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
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

fn assert_untouched(sandbox: &Sandbox, inode: u64) {
    let dir = widget_dir(sandbox);
    assert_eq!(
        std::fs::metadata(&dir).unwrap().ino(),
        inode,
        "the widget's directory was replaced"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(KEPT_FILE)).unwrap(),
        KEPT_CONTENT,
        "the file added before the run is gone"
    );
    let backups = backups_named(sandbox, WIDGET_DIR);
    assert!(backups.is_empty(), "the widget was backed up: {backups:?}");
}

/// The child's run: one update that fails the widget as `kind`, and its
/// message.
fn one_failure(child: &common::Child, kind: FailureKind) -> String {
    let mut result = update(&config(&child.store_url), &Quiet).unwrap();
    assert!(result.succeeded.is_empty(), "{result:?}");
    assert_eq!(result.failed.len(), 1, "{result:?}");
    assert_eq!(result.failed[0].kind, kind, "{result:?}");
    result.failed.remove(0).message
}

/// [`one_failure`], its message holding `message` when one is given.
fn assert_one_failure(child: common::Child, kind: FailureKind, message: Option<&str>) {
    let actual = one_failure(&child, kind);
    if let Some(message) = message {
        assert!(actual.contains(message), "{actual}");
    }
    child.done();
}

/// The host's `bsdtar`, which the sandbox's own `bsdtar` wraps.
fn real_bsdtar() -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("bsdtar"))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("no bsdtar on PATH"))
}

/// A `bsdtar` that writes `added` while the archive is listed, the first step
/// of extraction, then runs the real tool: a file the user writes while the
/// run extracts.
fn bsdtar_adding(sandbox: &Sandbox, added: &Path) {
    sandbox.fake_tool(
        "bsdtar",
        &format!(
            "if [ \"$1\" = \"-t\" ]; then printf 'written during extraction\\n' > '{}'; fi\nexec '{}' \"$@\"\n",
            added.display(),
            real_bsdtar().display()
        ),
    );
}

#[test]
fn an_archive_that_fails_extraction_takes_no_backup_and_restores_nothing() {
    if let Some(child) = common::child() {
        assert_one_failure(child, FailureKind::Extract, None);
        return;
    }
    let sandbox = Sandbox::new();
    let inode = install_widget(&sandbox);
    let added = widget_dir(&sandbox).join("added-during-extraction");
    bsdtar_adding(&sandbox, &added);
    refuse_kpackagetool(&sandbox);
    let store = FakeStore::start(Listing {
        widget: Some(store_widget()),
        widget_download: Some(CORRUPT_GZIP),
        ..Listing::default()
    });
    sandbox.run_child(
        "an_archive_that_fails_extraction_takes_no_backup_and_restores_nothing",
        store.url(),
    );
    assert_untouched(&sandbox, inode);
    assert_eq!(
        std::fs::read_to_string(&added).unwrap(),
        "written during extraction\n",
        "the file written while the run extracted is gone"
    );
}

#[test]
fn a_package_with_a_link_leaving_it_takes_no_backup_and_restores_nothing() {
    if let Some(child) = common::child() {
        assert_one_failure(
            child,
            FailureKind::Install,
            Some("outside the package root"),
        );
        return;
    }
    let sandbox = Sandbox::new();
    let inode = install_widget(&sandbox);
    refuse_kpackagetool(&sandbox);
    let store = FakeStore::start(Listing {
        widget: Some(store_widget()),
        widget_package_id: Some(WIDGET_DIR),
        widget_package_link: true,
        ..Listing::default()
    });
    sandbox.run_child(
        "a_package_with_a_link_leaving_it_takes_no_backup_and_restores_nothing",
        store.url(),
    );
    assert_untouched(&sandbox, inode);
}

#[test]
fn a_download_failing_its_md5_takes_no_backup_and_restores_nothing() {
    if let Some(child) = common::child() {
        assert_one_failure(child, FailureKind::Checksum, Some("checksum mismatch"));
        return;
    }
    let sandbox = Sandbox::new();
    let inode = install_widget(&sandbox);
    refuse_kpackagetool(&sandbox);
    let store = FakeStore::start(Listing {
        widget: Some(store_widget()),
        widget_package_id: Some(WIDGET_DIR),
        widget_md5: Some("00000000000000000000000000000000"),
        ..Listing::default()
    });
    sandbox.run_child(
        "a_download_failing_its_md5_takes_no_backup_and_restores_nothing",
        store.url(),
    );
    assert_untouched(&sandbox, inode);
}

#[test]
fn an_install_that_writes_the_widget_then_fails_restores_its_backup() {
    if let Some(child) = common::child() {
        assert_one_failure(
            child,
            FailureKind::Install,
            Some("Could not install package"),
        );
        return;
    }
    let sandbox = Sandbox::new();
    install_widget(&sandbox);
    let dir = widget_dir(&sandbox);
    sandbox.fake_tool(
        "kpackagetool6",
        &format!(
            "printf 'half\\n' > '{}'\necho 'Error: Could not install package' >&2\nexit 7\n",
            dir.join("partial").display()
        ),
    );
    let store = FakeStore::start(Listing {
        widget: Some(store_widget()),
        widget_package_id: Some(WIDGET_DIR),
        ..Listing::default()
    });
    sandbox.run_child(
        "an_install_that_writes_the_widget_then_fails_restores_its_backup",
        store.url(),
    );
    assert!(
        !dir.join("partial").exists(),
        "the failed install's write was not rolled back"
    );
    assert_eq!(
        std::fs::read_to_string(dir.join(KEPT_FILE)).unwrap(),
        KEPT_CONTENT,
        "the restored widget lost the file its backup held"
    );
    assert_eq!(
        backups_named(&sandbox, WIDGET_DIR).len(),
        1,
        "no backup was taken"
    );
}

/// A color scheme whose store serves a zero-byte download: the component
/// fails naming what the store served, before any write.
#[test]
fn an_empty_scheme_download_takes_no_backup_and_restores_nothing() {
    if let Some(child) = common::child() {
        assert_one_failure(
            child,
            FailureKind::Install,
            Some("the store served an empty file"),
        );
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let scheme = sandbox.scheme_path();
    let inode = std::fs::metadata(&scheme).unwrap().ino();
    let store = FakeStore::start(Listing {
        scheme_download: Some(b""),
        ..Listing::default()
    });
    sandbox.run_child(
        "an_empty_scheme_download_takes_no_backup_and_restores_nothing",
        store.url(),
    );
    assert_eq!(
        std::fs::metadata(&scheme).unwrap().ino(),
        inode,
        "the color scheme file was replaced"
    );
    assert_eq!(
        std::fs::read_to_string(&scheme).unwrap(),
        common::OLD_CONTENT,
        "the installed color scheme changed"
    );
    let backups = backups_named(&sandbox, common::SCHEME_FILE);
    assert!(
        backups.is_empty(),
        "the color scheme was backed up: {backups:?}"
    );
}
