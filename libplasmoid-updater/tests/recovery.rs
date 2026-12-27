// SPDX-License-Identifier: GPL-3.0-or-later

//! What an interrupted earlier run leaves behind, and how the next run treats
//! it, each test in its own sandboxed child process (see `common`).

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::Sandbox;
use libplasmoid_updater::{Config, Reporter, get_installed, install, needs_repair};

struct Quiet;

impl Reporter for Quiet {}

fn config(api_url: &str) -> Config {
    Config::new()
        .with_api_url(api_url)
        .with_skip_plasma_detection(true)
        .with_inhibit_idle(false)
}

fn write_widget(dir: &std::path::Path, id: &str) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("metadata.json"),
        format!(r#"{{"KPlugin": {{"Name": "Fake Widget", "Id": "{id}", "Version": "1.0"}}}}"#),
    )
    .unwrap();
}

#[test]
fn get_installed_ignores_an_interrupted_installs_hidden_siblings() {
    if let Some(child) = common::child() {
        let installed = get_installed(&config(&child.store_url)).unwrap();
        let names: Vec<&str> = installed
            .iter()
            .map(|c| c.directory_name.as_str())
            .collect();
        assert_eq!(names, ["org.fake.widget"], "{installed:?}");
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    let plasmoids = sandbox.data_home().join("plasma/plasmoids");
    write_widget(&plasmoids.join("org.fake.widget"), "org.fake.widget");
    write_widget(
        &plasmoids.join(".org.fake.widget.plasmoid-updater-old"),
        "org.fake.widget",
    );
    write_widget(
        &plasmoids.join(".org.fake.widget.plasmoid-updater-new"),
        "org.fake.widget",
    );
    sandbox.run_child(
        "get_installed_ignores_an_interrupted_installs_hidden_siblings",
        &common::dead_store_url(),
    );
}

#[test]
fn needs_repair_reports_a_stranded_component_until_install_puts_it_back() {
    if let Some(child) = common::child() {
        let cfg = config(&child.store_url);
        assert!(needs_repair(&cfg).unwrap(), "a stranded component waits");
        install(&[], &cfg, &Quiet).unwrap();
        assert!(!needs_repair(&cfg).unwrap(), "the repair left a sibling");
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    let plasmoids = sandbox.data_home().join("plasma/plasmoids");
    write_widget(
        &plasmoids.join(".org.fake.widget.plasmoid-updater-old"),
        "org.fake.widget",
    );
    sandbox.run_child(
        "needs_repair_reports_a_stranded_component_until_install_puts_it_back",
        &common::dead_store_url(),
    );
    assert!(
        plasmoids.join("org.fake.widget/metadata.json").is_file(),
        "the stranded widget was not put back"
    );
}

/// While another run holds the lock, its siblings are a live swap that
/// `install` leaves alone, so there is nothing to repair.
#[test]
fn needs_repair_is_false_while_another_run_holds_the_lock() {
    if let Some(child) = common::child() {
        assert!(
            !needs_repair(&config(&child.store_url)).unwrap(),
            "a live run's swap read as a killed run's leftovers"
        );
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    let plasmoids = sandbox.data_home().join("plasma/plasmoids");
    write_widget(
        &plasmoids.join(".org.fake.widget.plasmoid-updater-old"),
        "org.fake.widget",
    );
    std::fs::create_dir_all(sandbox.cache_dir()).unwrap();
    let lock = std::fs::File::create(sandbox.cache_dir().join("plasmoid-updater.lock")).unwrap();
    lock.lock().unwrap();
    sandbox.run_child(
        "needs_repair_is_false_while_another_run_holds_the_lock",
        &common::dead_store_url(),
    );
    drop(lock);
}
