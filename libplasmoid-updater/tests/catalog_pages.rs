// SPDX-License-Identifier: GPL-3.0-or-later

//! Catalog paging through `check`, against the local fake KDE Store: the hard
//! page cap, a catalog that answered with no entries at all, a widget filed
//! only in the store's own 713 subcategory, and which requests count as the
//! store answering.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::{CatalogWidget, FakeStore, Listing, Sandbox};
use libplasmoid_updater::{Config, check};

fn config(api_url: &str) -> Config {
    Config::new()
        .with_api_url(api_url)
        .with_skip_plasma_detection(true)
        .with_inhibit_idle(false)
}

/// A widget with no registry entry, so the catalog has to be read for it.
fn add_widget(sandbox: &Sandbox) {
    let widget = sandbox.data_home().join("plasma/plasmoids/org.fake.widget");
    std::fs::create_dir_all(&widget).unwrap();
    std::fs::write(
        widget.join("metadata.json"),
        r#"{"KPlugin": {"Name": "Fake Widget", "Id": "org.fake.widget", "Version": "1.0"}}"#,
    )
    .unwrap();
}

/// A widget the store files only in its own 713 subcategory, which the 705
/// parent listing does not include.
#[test]
fn a_widget_in_the_713_subcategory_resolves_by_name() {
    if let Some(child) = common::child() {
        let result = check(&config(&child.store_url), &()).unwrap();
        assert_eq!(result.available_updates.len(), 1, "{result:?}");
        assert_eq!(result.available_updates[0].installed.name, "Fake Widget");
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    add_widget(&sandbox);
    let store = FakeStore::start(Listing {
        widget: Some(CatalogWidget {
            id: 424_242,
            name: "Fake Widget",
            type_id: 713,
            version: "2.0",
        }),
        ..Listing::default()
    });
    sandbox.run_child(
        "a_widget_in_the_713_subcategory_resolves_by_name",
        store.url(),
    );
}
