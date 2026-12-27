// SPDX-License-Identifier: GPL-3.0-or-later

//! A store version that carries a leading marker (`v8.2.0`) is compared by its
//! number through the public entry points, against a fake store, and the
//! store's own text stays the version every record and report carries.

#![cfg(target_os = "linux")]
#![expect(clippy::unwrap_used, reason = "test helpers outside #[test] fns")]

mod common;

use std::path::PathBuf;
use std::sync::Mutex;

use common::{CatalogWidget, FakeStore, Listing, Sandbox};
use libplasmoid_updater::{Config, Event, Reporter, check, update};

struct Quiet;

impl Reporter for Quiet {}

/// The version each finished install reports through [`Event::Installed`],
/// which is the text a run prints for it.
#[derive(Default)]
struct InstalledVersions(Mutex<Vec<String>>);

impl Reporter for InstalledVersions {
    fn event(&self, event: &Event) {
        if let Event::Installed { version, .. } = event {
            self.0.lock().unwrap().push(version.clone());
        }
    }
}

fn config(api_url: &str) -> Config {
    Config::new()
        .with_api_url(api_url)
        .with_skip_plasma_detection(true)
        .with_inhibit_idle(false)
}

const WIDGET_DIR: &str = "org.fake.markerwidget";
const WIDGET_STORE_ID: u64 = 424_243;
const WIDGET_NAME: &str = "Fake Marker Widget";
const WIDGET_TYPE_ID: u16 = 713;

fn widget_dir(sandbox: &Sandbox) -> std::path::PathBuf {
    sandbox
        .data_home()
        .join("plasma/plasmoids")
        .join(WIDGET_DIR)
}

fn write_widget(sandbox: &Sandbox, version: &str) {
    let dir = widget_dir(sandbox);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("metadata.json"),
        format!(
            r#"{{"KPlugin": {{"Name": "{WIDGET_NAME}", "Id": "{WIDGET_DIR}", "Version": "{version}"}}}}"#
        ),
    )
    .unwrap();
}

fn widget_metadata(sandbox: &Sandbox) -> String {
    std::fs::read_to_string(widget_dir(sandbox).join("metadata.json")).unwrap()
}

/// The sandbox a check runs against: a widget installed at `installed`, a
/// fake `kpackagetool6` that accepts the package, and a store offering the one
/// widget at `store_version`.
fn update_fixture(sandbox: &Sandbox, installed: &str, store_version: &'static str) -> FakeStore {
    write_widget(sandbox, installed);
    sandbox.fake_tool("kpackagetool6", "exit 0\n");
    FakeStore::start(Listing {
        widget: Some(CatalogWidget {
            id: WIDGET_STORE_ID,
            name: WIDGET_NAME,
            type_id: WIDGET_TYPE_ID,
            version: store_version,
        }),
        widget_package_id: Some(WIDGET_DIR),
        ..Listing::default()
    })
}

#[test]
fn a_marker_on_the_store_version_offers_and_installs_the_update() {
    if let Some(child) = common::child() {
        let found = check(&config(&child.store_url), &()).unwrap();
        assert_eq!(found.available_updates.len(), 1, "{found:?}");
        let available = &found.available_updates[0];
        assert_eq!(available.content_id, WIDGET_STORE_ID);
        assert_eq!(available.installed.version, "8.1.0");
        assert_eq!(available.latest_version, "v8.2.0");

        let reported = InstalledVersions::default();
        let installed = update(&config(&child.store_url), &reported).unwrap();
        assert_eq!(installed.succeeded.len(), 1, "{installed:?}");
        assert!(installed.failed.is_empty(), "{installed:?}");
        assert_eq!(installed.succeeded[0].version, "v8.2.0");
        assert_eq!(*reported.0.lock().unwrap(), ["v8.2.0"]);

        let again = check(&config(&child.store_url), &()).unwrap();
        assert!(again.available_updates.is_empty(), "{again:?}");
        child.done();
        return;
    }

    let sandbox = Sandbox::new();
    let store = update_fixture(&sandbox, "8.1.0", "v8.2.0");
    sandbox.run_child(
        "a_marker_on_the_store_version_offers_and_installs_the_update",
        store.url(),
    );
    let metadata = widget_metadata(&sandbox);
    assert!(
        metadata.contains(r#""Version": "v8.2.0""#),
        "the installed metadata lost the store's version text: {metadata}"
    );
    let registry =
        std::fs::read_to_string(sandbox.data_home().join("knewstuff3/plasmoids.knsregistry"))
            .unwrap();
    assert!(
        registry.contains("<version>v8.2.0</version>"),
        "the registry lost the store's version text: {registry}"
    );
}

#[test]
fn an_installed_marker_never_offers_the_older_store_version() {
    if let Some(child) = common::child() {
        let found = check(&config(&child.store_url), &()).unwrap();
        assert!(found.available_updates.is_empty(), "{found:?}");
        assert!(found.diagnostics.is_empty(), "{found:?}");
        assert!(found.unmatched.is_empty(), "{found:?}");
        let installed = update(&config(&child.store_url), &Quiet).unwrap();
        assert!(installed.succeeded.is_empty(), "{installed:?}");
        child.done();
        return;
    }

    let sandbox = Sandbox::new();
    let store = update_fixture(&sandbox, "v8.3.0", "8.2.0");
    sandbox.run_child(
        "an_installed_marker_never_offers_the_older_store_version",
        store.url(),
    );
    let metadata = widget_metadata(&sandbox);
    assert!(
        metadata.contains(r#""Version": "v8.3.0""#),
        "the refused downgrade rewrote the installed version: {metadata}"
    );
}

/// The `plasma/plasmoids` path a case's registry entry names.
type PlasmoidsPath = fn(&Sandbox) -> String;
/// The `XDG_DATA_HOME` a case runs its child with, when it is not the default.
type DataHomePath = fn(&Sandbox) -> PathBuf;

/// A registry entry that reaches a widget by the path its data directory had
/// before a move, or through a `..` step, stays beside the update's own with
/// its old date: the installed version is not offered again, or every run
/// would download and reinstall it. The same holds when a `..`-spelled
/// `XDG_DATA_HOME` keeps the update's own entry beside them.
#[test]
fn an_update_beside_an_entry_naming_no_component_is_offered_once() {
    if let Some(child) = common::child() {
        let installed = update(&config(&child.store_url), &Quiet).unwrap();
        assert_eq!(installed.succeeded.len(), 1, "{installed:?}");

        let again = check(&config(&child.store_url), &()).unwrap();
        assert!(again.available_updates.is_empty(), "{again:?}");
        child.done();
        return;
    }

    let cases: [(PlasmoidsPath, Option<DataHomePath>); 3] = [
        (
            |_| "/home/gone/.local/share/plasma/plasmoids".to_string(),
            None,
        ),
        (
            |sandbox| format!("{}/plasma/plasmoids/x/..", sandbox.data_home().display()),
            None,
        ),
        (
            |sandbox| {
                format!(
                    "{}/plasma/plasmoids",
                    sandbox.data_home().join("../data").display()
                )
            },
            Some(|sandbox| sandbox.data_home().join("../data")),
        ),
    ];
    for (plasmoids, data_home) in cases {
        let sandbox = Sandbox::new();
        let store = update_fixture(&sandbox, "1.0", "2.0");
        let registry = sandbox.data_home().join("knewstuff3/plasmoids.knsregistry");
        std::fs::create_dir_all(registry.parent().unwrap()).unwrap();
        std::fs::write(
            &registry,
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="{WIDGET_TYPE_ID}">
    <name>{WIDGET_NAME}</name>
    <version>1.0</version>
    <installedfile>{}/{WIDGET_DIR}/metadata.json</installedfile>
    <id>{WIDGET_STORE_ID}</id>
    <releasedate>2024-05-01</releasedate>
  </stuff>
</hotnewstuffregistry>
"#,
                plasmoids(&sandbox)
            ),
        )
        .unwrap();
        let mut command = sandbox.child_command(
            "an_update_beside_an_entry_naming_no_component_is_offered_once",
            store.url(),
        );
        if let Some(data_home) = data_home {
            command.env("XDG_DATA_HOME", data_home(&sandbox));
        }
        let output = command.output().unwrap();
        let marker = sandbox.child_marker();
        assert!(
            output.status.success() && marker.exists(),
            "child run failed ({}; body completed: {})\n--- stdout\n{}\n--- stderr\n{}",
            output.status,
            marker.exists(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
}
