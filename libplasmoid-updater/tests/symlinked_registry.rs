// SPDX-License-Identifier: GPL-3.0-or-later

//! An update writes its KNewStuff entry into the file a symlinked registry
//! leads to, leaving the link itself in place (see `common` for the sandboxed
//! child-process harness).

#![cfg(target_os = "linux")]
#![expect(
    clippy::unwrap_used,
    reason = "test harness outside #[test] fns: a panic fails the test"
)]

mod common;

use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use common::{FakeStore, Listing, NEW_CONTENT, Sandbox, assert_content};
use libplasmoid_updater::{Config, Reporter, update};

struct Quiet;

impl Reporter for Quiet {}

fn config() -> Config {
    Config::new()
        .with_skip_plasma_detection(true)
        .with_inhibit_idle(false)
}

#[test]
fn a_symlinked_registry_keeps_its_link_and_its_target_gets_the_entry() {
    if let Some(child) = common::child() {
        let result = update(&config().with_api_url(child.store_url.clone()), &Quiet).unwrap();
        assert_eq!(result.succeeded.len(), 1, "{result:?}");
        assert!(result.failed.is_empty(), "{result:?}");
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    // The link points at a sibling directory, so a temp beside the link and a
    // temp beside its target sit in different directories.
    let registry = sandbox.registry_path();
    let target_dir = sandbox.data_home().join("knewstuff3-target");
    std::fs::create_dir_all(&target_dir).unwrap();
    let target = target_dir.join("colorschemes.knsregistry");
    std::fs::rename(&registry, &target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
    let link = "../knewstuff3-target/colorschemes.knsregistry";
    std::os::unix::fs::symlink(link, &registry).unwrap();

    let store = FakeStore::start(Listing::default());
    sandbox.run_child(
        "a_symlinked_registry_keeps_its_link_and_its_target_gets_the_entry",
        store.url(),
    );

    assert_content(&sandbox.scheme_path(), NEW_CONTENT);
    assert!(
        std::fs::symlink_metadata(&registry)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the registry link was replaced by a regular file"
    );
    assert_eq!(std::fs::read_link(&registry).unwrap(), Path::new(link));
    let written = std::fs::read_to_string(&target).unwrap();
    assert!(written.contains("<version>2.0</version>"), "{written}");
    assert_eq!(
        sandbox.registry_content(),
        written,
        "reading the link does not reach the entry the update wrote"
    );
    assert_eq!(
        std::fs::metadata(&target).unwrap().mode() & 0o777,
        0o640,
        "the target's mode changed"
    );
    assert_eq!(
        entry_names(registry.parent().unwrap()),
        ["colorschemes.knsregistry"],
        "a temp file stayed beside the link"
    );
    assert_eq!(
        entry_names(&target_dir),
        ["colorschemes.knsregistry"],
        "a temp file stayed beside the target"
    );
}

fn entry_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}
