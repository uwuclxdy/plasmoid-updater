//! Drives the library's public entry points against a local fake KDE Store,
//! each test in its own sandboxed child process (see `common`).

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::sync::Mutex;

use common::{
    ExtraEntry, FakeStore, Listing, NEW_CONTENT, NEW_VERSION, OLD_CONTENT, OLD_VERSION, SCHEME_ID,
    SCHEME_NAME, Sandbox, assert_content, write_registry,
};
use libplasmoid_updater::{
    AvailableUpdate, ComponentType, Config, Error, Event, FailureKind, InstalledComponent,
    Reporter, check, install, update,
};

struct Quiet;

impl Reporter for Quiet {}

#[derive(Default)]
struct Recording(Mutex<Vec<String>>);

impl Reporter for Recording {
    fn event(&self, event: &Event) {
        self.0.lock().unwrap().push(format!("{event:?}"));
    }
}

fn config(api_url: &str) -> Config {
    Config::new()
        .with_api_url(api_url)
        .with_skip_plasma_detection(true)
        .with_inhibit_idle(false)
}

fn version_line(version: &str) -> String {
    format!("<version>{version}</version>")
}

#[cfg(feature = "cli")]
#[test]
fn select_of_nothing_is_empty_without_a_terminal() {
    if let Some(child) = common::child() {
        let picked = libplasmoid_updater::cli::select(&[]).unwrap();
        assert!(picked.is_empty());
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.run_child(
        "select_of_nothing_is_empty_without_a_terminal",
        &common::dead_store_url(),
    );
}

#[test]
fn check_reports_the_newer_store_version() {
    if let Some(child) = common::child() {
        let result = check(&config(&child.store_url), &()).unwrap();
        assert_eq!(result.available_updates.len(), 1, "{result:?}");
        let available = &result.available_updates[0];
        assert_eq!(available.installed.name, SCHEME_NAME);
        assert_eq!(available.latest_version, NEW_VERSION);
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing::default());
    sandbox.run_child("check_reports_the_newer_store_version", store.url());
    assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

#[test]
fn check_leaves_an_excluded_component_out_and_reports_it_skipped() {
    if let Some(child) = common::child() {
        let cfg = config(&child.store_url).with_excluded_patterns(vec!["(?i)^fake".to_string()]);
        let result = check(&cfg, &()).unwrap();
        assert!(result.available_updates.is_empty(), "{result:?}");
        assert_eq!(result.skipped, vec![SCHEME_NAME.to_string()]);
        assert!(
            !result.is_empty(),
            "a check that skipped a component is not empty"
        );
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing::default());
    sandbox.run_child(
        "check_leaves_an_excluded_component_out_and_reports_it_skipped",
        store.url(),
    );
}

#[test]
fn check_turns_a_failed_lookup_into_a_diagnostic() {
    if let Some(child) = common::child() {
        let result = check(&config(&child.store_url), &()).unwrap();
        assert!(result.available_updates.is_empty(), "{result:?}");
        assert_eq!(result.diagnostics.len(), 1, "{result:?}");
        assert_eq!(result.diagnostics[0].name, SCHEME_NAME);
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing {
        in_catalog: false,
        per_id_fails: true,
        ..Listing::default()
    });
    sandbox.run_child("check_turns_a_failed_lookup_into_a_diagnostic", store.url());
}

#[test]
fn check_against_an_unreachable_store_is_a_network_error() {
    if let Some(child) = common::child() {
        let err = check(&config(&child.store_url), &()).unwrap_err();
        assert!(matches!(err, Error::Network(_)), "{err:?}");
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    sandbox.run_child(
        "check_against_an_unreachable_store_is_a_network_error",
        &common::dead_store_url(),
    );
}

#[test]
fn check_against_an_unreachable_store_still_emits_checked() {
    if let Some(child) = common::child() {
        let reporter = Recording::default();
        let err = check(&config(&child.store_url), &reporter).unwrap_err();
        assert!(matches!(err, Error::Network(_)), "{err:?}");
        let events = reporter.0.into_inner().unwrap();
        assert_eq!(
            events,
            vec![
                "Checking { components: 1 }".to_string(),
                "Checked".to_string()
            ],
            "a failed check must still close the checking part"
        );
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    sandbox.run_child(
        "check_against_an_unreachable_store_still_emits_checked",
        &common::dead_store_url(),
    );
}

#[test]
fn update_installs_the_newer_version() {
    if let Some(child) = common::child() {
        let result = update(&config(&child.store_url), &Quiet).unwrap();
        assert_eq!(result.succeeded.len(), 1, "{result:?}");
        assert!(result.failed.is_empty(), "{result:?}");
        assert!(
            !result.needs_restart(),
            "a color scheme needs no plasmashell restart"
        );
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing::default());
    sandbox.run_child("update_installs_the_newer_version", store.url());
    assert_content(&sandbox.scheme_path(), NEW_CONTENT);
    let registry = sandbox.registry_content();
    assert!(
        registry.contains(&version_line(NEW_VERSION)),
        "registry not bumped to {NEW_VERSION}"
    );
    assert!(
        !registry.contains(&version_line(OLD_VERSION)),
        "registry still lists {OLD_VERSION}"
    );
}

#[test]
fn update_reports_a_checksum_failure_and_keeps_the_old_version() {
    if let Some(child) = common::child() {
        let result = update(&config(&child.store_url), &Quiet).unwrap();
        assert!(result.succeeded.is_empty(), "{result:?}");
        assert_eq!(result.failed.len(), 1, "{result:?}");
        assert_eq!(result.failed[0].component.name, SCHEME_NAME);
        assert_eq!(result.failed[0].kind, FailureKind::Checksum);
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing {
        md5_override: Some("00000000000000000000000000000000"),
        ..Listing::default()
    });
    sandbox.run_child(
        "update_reports_a_checksum_failure_and_keeps_the_old_version",
        store.url(),
    );
    assert_content(&sandbox.scheme_path(), OLD_CONTENT);
    assert!(
        sandbox
            .registry_content()
            .contains(&version_line(OLD_VERSION))
    );
}

/// The component the sandbox's fake color scheme is, as the child sees it.
fn sandbox_scheme_update() -> AvailableUpdate {
    let scheme = std::path::Path::new(&std::env::var("XDG_DATA_HOME").unwrap())
        .join("color-schemes")
        .join(common::SCHEME_FILE);
    let component = InstalledComponent::new(
        SCHEME_NAME,
        common::SCHEME_FILE,
        ComponentType::ColorScheme,
        scheme,
    )
    .with_version(OLD_VERSION);
    AvailableUpdate::builder(component, SCHEME_ID, NEW_VERSION).build()
}

/// Another run holding the update lock refuses `update()` and a non-empty
/// `install()` with `Error::AlreadyRunning`, while an empty `install()` still
/// answers `Ok` and defers the repair, as its doc says.
#[test]
fn update_and_install_refuse_while_another_run_holds_the_update_lock() {
    if let Some(child) = common::child() {
        let config = config(&child.store_url);
        let refused =
            update(&config, &Quiet).expect_err("update ran while another run held the update lock");
        assert!(matches!(refused, Error::AlreadyRunning), "{refused:?}");
        let refused = install(&[sandbox_scheme_update()], &config, &Quiet)
            .expect_err("install ran while another run held the update lock");
        assert!(matches!(refused, Error::AlreadyRunning), "{refused:?}");
        let empty = install(&[], &config, &Quiet)
            .expect("an empty install under a held lock must defer, not fail");
        assert!(
            empty.succeeded.is_empty() && empty.failed.is_empty(),
            "{empty:?}"
        );
        child.done();
        return;
    }

    let sandbox = Sandbox::new();
    let store = FakeStore::start(Listing::default());
    let lock = sandbox.cache_dir().join("plasmoid-updater.lock");
    let held = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock)
        .unwrap();
    held.try_lock()
        .expect("the test could not hold the update lock");
    sandbox.run_child(
        "update_and_install_refuse_while_another_run_holds_the_update_lock",
        store.url(),
    );
}

#[test]
fn an_update_with_no_download_url_is_a_failure_and_installs_nothing() {
    if let Some(child) = common::child() {
        let result = install(
            &[sandbox_scheme_update()],
            &config(&child.store_url),
            &Quiet,
        )
        .unwrap();
        assert!(result.succeeded.is_empty(), "{result:?}");
        assert_eq!(result.failed.len(), 1, "{result:?}");
        assert_eq!(result.failed[0].kind, FailureKind::NoMatchingDownload);
        assert_eq!(
            result.failed[0].message, "the selected update has no download url",
            "{:?}",
            result.failed[0]
        );
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing::default());
    sandbox.run_child(
        "an_update_with_no_download_url_is_a_failure_and_installs_nothing",
        store.url(),
    );
    assert_content(&sandbox.scheme_path(), OLD_CONTENT);
    assert!(
        sandbox
            .registry_content()
            .contains(&version_line(OLD_VERSION)),
        "the registry was rewritten: {}",
        sandbox.registry_content()
    );
}

/// A store entry with an empty `<version>` is a legitimate match: the checker
/// offers it when its change date is newer, and `update()` installs it.
#[test]
fn a_versionless_store_entry_updates_through_update() {
    if let Some(child) = common::child() {
        let result = update(&config(&child.store_url), &Quiet).unwrap();
        assert_eq!(result.succeeded.len(), 1, "{result:?}");
        assert!(result.failed.is_empty(), "{result:?}");
        assert_eq!(result.succeeded[0].version, "", "{result:?}");
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let registry = sandbox.registry_content().replace(
        "<status>installed</status>",
        "<releasedate>2026-01-01</releasedate>\n    <status>installed</status>",
    );
    std::fs::write(sandbox.registry_path(), registry).unwrap();
    let store = FakeStore::start(Listing {
        version: "",
        link_version: Some(""),
        ..Listing::default()
    });
    sandbox.run_child(
        "a_versionless_store_entry_updates_through_update",
        store.url(),
    );
    assert_content(&sandbox.scheme_path(), NEW_CONTENT);
    let registry = sandbox.registry_content();
    assert!(
        registry.contains(&version_line("")),
        "the registry was not rewritten with the empty version: {registry}"
    );
    assert!(
        !registry.contains(&version_line(OLD_VERSION)),
        "the registry still lists {OLD_VERSION}: {registry}"
    );
}

#[test]
fn a_refused_update_does_not_stop_the_rest_of_the_selection() {
    if let Some(child) = common::child() {
        let host = child
            .store_url
            .strip_suffix("/ocs/v1")
            .unwrap_or(&child.store_url);
        let mut good = sandbox_scheme_update();
        good.download_url = format!("{host}/dl/fake-scheme.tar.gz");
        let ghost = AvailableUpdate::builder(
            InstalledComponent::new(
                "Ghost Scheme",
                "GhostScheme.colors",
                ComponentType::ColorScheme,
                std::path::Path::new("/nonexistent/GhostScheme.colors"),
            ),
            SCHEME_ID + 1,
            NEW_VERSION,
        )
        .build();
        let result = install(&[ghost, good], &config(&child.store_url), &Quiet).unwrap();
        assert_eq!(result.succeeded.len(), 1, "{result:?}");
        assert_eq!(result.succeeded[0].name, SCHEME_NAME);
        assert_eq!(result.succeeded[0].version, NEW_VERSION);
        assert_eq!(result.failed.len(), 1, "{result:?}");
        assert_eq!(result.failed[0].component.name, "Ghost Scheme");
        assert_eq!(result.failed[0].kind, FailureKind::NoMatchingDownload);
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing::default());
    sandbox.run_child(
        "a_refused_update_does_not_stop_the_rest_of_the_selection",
        store.url(),
    );
    assert_content(&sandbox.scheme_path(), NEW_CONTENT);
    assert!(
        sandbox
            .registry_content()
            .contains(&version_line(NEW_VERSION)),
        "the registry was not bumped to {NEW_VERSION}: {}",
        sandbox.registry_content()
    );
}

#[test]
fn update_skips_an_excluded_component() {
    if let Some(child) = common::child() {
        let cfg = config(&child.store_url).with_excluded_packages(vec![SCHEME_NAME.to_string()]);
        let result = update(&cfg, &Quiet).unwrap();
        assert!(
            result.succeeded.is_empty() && result.failed.is_empty(),
            "{result:?}"
        );
        assert_eq!(result.skipped, vec![SCHEME_NAME.to_string()]);
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing::default());
    sandbox.run_child("update_skips_an_excluded_component", store.url());
    assert_content(&sandbox.scheme_path(), OLD_CONTENT);
}

#[test]
fn install_installs_exactly_the_given_selection() {
    if let Some(child) = common::child() {
        let available = check(&config(&child.store_url), &())
            .unwrap()
            .available_updates;
        let excluding =
            config(&child.store_url).with_excluded_packages(vec![SCHEME_NAME.to_string()]);
        let result = install(&available, &excluding, &Quiet).unwrap();
        assert_eq!(result.succeeded.len(), 1, "{result:?}");
        assert!(result.skipped.is_empty(), "{result:?}");
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    sandbox.install_old_scheme();
    let store = FakeStore::start(Listing::default());
    sandbox.run_child("install_installs_exactly_the_given_selection", store.url());
    assert_content(&sandbox.scheme_path(), NEW_CONTENT);
}

#[test]
fn every_component_type_serializes_to_its_spelled_out_snake_case_name() {
    let expected = [
        (ComponentType::PlasmaWidget, "plasma_widget"),
        (ComponentType::WallpaperPlugin, "wallpaper_plugin"),
        (ComponentType::KWinEffect, "kwin_effect"),
        (ComponentType::KWinScript, "kwin_script"),
        (ComponentType::KWinSwitcher, "kwin_switcher"),
        (ComponentType::GlobalTheme, "global_theme"),
        (ComponentType::PlasmaStyle, "plasma_style"),
        (ComponentType::AuroraeDecoration, "aurorae_decoration"),
        (ComponentType::ColorScheme, "color_scheme"),
        (ComponentType::SplashScreen, "splash_screen"),
        (ComponentType::SddmTheme, "sddm_theme"),
        (ComponentType::IconTheme, "icon_theme"),
        (ComponentType::Wallpaper, "wallpaper"),
        (ComponentType::CursorTheme, "cursor_theme"),
        (ComponentType::ComicPlugin, "comic_plugin"),
    ];
    for (component_type, name) in expected {
        assert_eq!(
            serde_json::to_value(component_type).unwrap(),
            serde_json::Value::String(name.to_string()),
            "{component_type:?}"
        );
        let back: ComponentType =
            serde_json::from_value(serde_json::Value::String(name.to_string())).unwrap();
        assert_eq!(back, component_type);
    }
}

// -- Cursor themes and comic plugins --

const CURSOR_ID: u64 = 999_011;
const CURSOR_NAME: &str = "Test Cursors";
const CURSOR_CATEGORY: u16 = 107;

/// A wallpaper registered from one of `wallpaper.knsrc`'s six categories. The
/// store's "KDE Wallpaper 1440x900" category is 298 (measured 2026-11-03).
const WALLPAPER_ID: u64 = 998_298;
const WALLPAPER_NAME: &str = "Nature";
const WALLPAPER_SIZE_CATEGORY: u16 = 298;

fn cursor_theme_path(sandbox: &Sandbox) -> std::path::PathBuf {
    sandbox.home_dir().join(".icons/Test-cursors")
}

/// Installs a metadata-less cursor theme where KNewStuff's `xcursor.knsrc`
/// puts it, registered the way the real `xcursor.knsregistry` records it:
/// category 107 and an `installedfile` ending in `/*`.
fn install_cursor_theme(sandbox: &Sandbox, version: &str) {
    let theme = cursor_theme_path(sandbox);
    std::fs::create_dir_all(theme.join("cursors")).unwrap();
    std::fs::write(
        theme.join("index.theme"),
        "[Icon Theme]\nName=Test Cursors\n",
    )
    .unwrap();
    std::fs::write(theme.join("cursors/left_ptr"), "old-cursor").unwrap();
    write_registry(
        sandbox,
        "xcursor.knsregistry",
        CURSOR_CATEGORY,
        CURSOR_NAME,
        version,
        &format!("{}/*", theme.display()),
        Some(CURSOR_ID),
    );
}

fn wallpaper_path(sandbox: &Sandbox) -> std::path::PathBuf {
    sandbox.data_home().join("wallpapers/Nature.jpg")
}

/// Installs a single-file wallpaper registered under one of `wallpaper.knsrc`'s
/// six categories (298), the way Discover records a store install.
fn install_old_wallpaper(sandbox: &Sandbox) {
    let wallpaper = wallpaper_path(sandbox);
    std::fs::create_dir_all(wallpaper.parent().unwrap()).unwrap();
    std::fs::write(&wallpaper, "old-wallpaper").unwrap();
    write_registry(
        sandbox,
        "wallpaper.knsregistry",
        WALLPAPER_SIZE_CATEGORY,
        WALLPAPER_NAME,
        "1.0",
        &wallpaper.display().to_string(),
        Some(WALLPAPER_ID),
    );
}

const CURSOR_ARCHIVE: &[(&str, &str)] = &[
    (
        "Test-cursors/index.theme",
        "[Icon Theme]\nName=Test Cursors\n",
    ),
    ("Test-cursors/cursors/left_ptr", "new-cursor"),
];

#[test]
fn an_empty_cursor_registry_version_counts_as_an_update_when_the_store_has_a_version() {
    if let Some(child) = common::child() {
        let result = check(&config(&child.store_url), &()).unwrap();
        assert_eq!(result.available_updates.len(), 1, "{result:?}");
        let available = &result.available_updates[0];
        assert_eq!(
            available.installed.component_type,
            ComponentType::CursorTheme
        );
        assert_eq!(available.latest_version, NEW_VERSION);
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    install_cursor_theme(&sandbox, "");
    let store = FakeStore::start(Listing {
        extras: vec![ExtraEntry {
            id: CURSOR_ID,
            name: CURSOR_NAME,
            type_id: CURSOR_CATEGORY,
            version: NEW_VERSION,
            files: CURSOR_ARCHIVE,
        }],
        ..Listing::default()
    });
    sandbox.run_child(
        "an_empty_cursor_registry_version_counts_as_an_update_when_the_store_has_a_version",
        store.url(),
    );
}

// -- One directory name under several component types --

const ICON_CATEGORY: u16 = 132;
const SHARED_ICON_ID: u64 = 999_021;
const SHARED_CURSOR_ID: u64 = 999_022;
const NEW_ICON_THEME: &str = "[Icon Theme]\nName=Shared Icon Theme\n# new\n";

#[test]
fn an_icon_theme_and_a_cursor_theme_with_one_directory_name_keep_their_own_ids() {
    if let Some(child) = common::child() {
        let result = check(&config(&child.store_url), &()).unwrap();
        assert_eq!(result.available_updates.len(), 2, "{result:?}");
        let resolved: Vec<(ComponentType, u64)> = result
            .available_updates
            .iter()
            .map(|available| (available.installed.component_type, available.content_id))
            .collect();
        assert!(
            resolved.contains(&(ComponentType::IconTheme, SHARED_ICON_ID)),
            "the icon theme did not resolve to its own id: {resolved:?}"
        );
        assert!(
            resolved.contains(&(ComponentType::CursorTheme, SHARED_CURSOR_ID)),
            "the cursor theme did not resolve to its own id: {resolved:?}"
        );
        let result = update(&config(&child.store_url), &Quiet).unwrap();
        assert_eq!(result.succeeded.len(), 2, "{result:?}");
        assert!(result.failed.is_empty(), "{result:?}");
        child.done();
        return;
    }

    let sandbox = Sandbox::new();
    let icons = sandbox.data_home().join("icons/Shared");
    std::fs::create_dir_all(&icons).unwrap();
    std::fs::write(
        icons.join("index.theme"),
        "[Icon Theme]\nName=Shared Icon Theme\n",
    )
    .unwrap();
    write_registry(
        &sandbox,
        "icons.knsregistry",
        ICON_CATEGORY,
        "Shared Icon Theme",
        "1.0",
        &icons.display().to_string(),
        Some(SHARED_ICON_ID),
    );

    let cursor = sandbox.home_dir().join(".icons/Shared");
    std::fs::create_dir_all(cursor.join("cursors")).unwrap();
    std::fs::write(
        cursor.join("index.theme"),
        "[Icon Theme]\nName=Shared Cursors\n",
    )
    .unwrap();
    std::fs::write(cursor.join("cursors/left_ptr"), "old-cursor").unwrap();
    write_registry(
        &sandbox,
        "xcursor.knsregistry",
        CURSOR_CATEGORY,
        "Shared Cursors",
        "1.0",
        &format!("{}/*", cursor.display()),
        Some(SHARED_CURSOR_ID),
    );

    let store = FakeStore::start(Listing {
        extras: vec![
            ExtraEntry {
                id: SHARED_ICON_ID,
                name: "Shared Icon Theme",
                type_id: ICON_CATEGORY,
                version: NEW_VERSION,
                files: &[("Shared/index.theme", NEW_ICON_THEME)],
            },
            ExtraEntry {
                id: SHARED_CURSOR_ID,
                name: "Shared Cursors",
                type_id: CURSOR_CATEGORY,
                version: NEW_VERSION,
                files: &[
                    ("Shared/index.theme", "[Icon Theme]\nName=Shared Cursors\n"),
                    ("Shared/cursors/left_ptr", "new-cursor"),
                ],
            },
        ],
        ..Listing::default()
    });
    sandbox.run_child(
        "an_icon_theme_and_a_cursor_theme_with_one_directory_name_keep_their_own_ids",
        store.url(),
    );
    assert_eq!(
        std::fs::read_to_string(icons.join("index.theme")).unwrap(),
        NEW_ICON_THEME,
        "the icon theme did not install its own archive"
    );
    assert!(
        !icons.join("cursors").exists(),
        "the cursor archive landed in the icon theme's directory"
    );
    assert_eq!(
        std::fs::read_to_string(cursor.join("cursors/left_ptr")).unwrap(),
        "new-cursor"
    );
}

// -- Direct and fallback installs --

// -- Wallpapers from every `wallpaper.knsrc` category --

#[test]
fn a_wallpaper_registered_from_a_size_category_updates() {
    if let Some(child) = common::child() {
        let result = check(&config(&child.store_url), &()).unwrap();
        assert_eq!(result.available_updates.len(), 1, "{result:?}");
        let available = &result.available_updates[0];
        assert_eq!(
            available.installed.component_type,
            ComponentType::Wallpaper,
            "{result:?}"
        );
        assert_eq!(available.content_id, WALLPAPER_ID);
        let result = update(&config(&child.store_url), &Quiet).unwrap();
        assert_eq!(result.succeeded.len(), 1, "{result:?}");
        assert!(result.failed.is_empty(), "{result:?}");
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    install_old_wallpaper(&sandbox);
    let store = FakeStore::start(Listing {
        extras: vec![ExtraEntry {
            id: WALLPAPER_ID,
            name: WALLPAPER_NAME,
            type_id: WALLPAPER_SIZE_CATEGORY,
            version: NEW_VERSION,
            files: &[("Nature.jpg", "new-wallpaper")],
        }],
        ..Listing::default()
    });
    sandbox.run_child(
        "a_wallpaper_registered_from_a_size_category_updates",
        store.url(),
    );
    assert_eq!(
        std::fs::read_to_string(wallpaper_path(&sandbox)).unwrap(),
        "new-wallpaper",
        "the wallpaper was not installed"
    );
    let registry =
        std::fs::read_to_string(sandbox.data_home().join("knewstuff3/wallpaper.knsregistry"))
            .unwrap();
    assert!(
        registry.contains(&version_line(NEW_VERSION)),
        "the wallpaper registry entry was not bumped: {registry}"
    );
}

#[test]
fn a_wallpaper_is_not_updated_from_a_store_entry_of_another_type() {
    if let Some(child) = common::child() {
        let result = check(&config(&child.store_url), &()).unwrap();
        assert!(result.available_updates.is_empty(), "{result:?}");
        assert!(
            result
                .diagnostics
                .iter()
                .any(|diagnostic| diagnostic.reason.contains("different component type")),
            "no type-mismatch diagnostic: {result:?}"
        );
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    install_old_wallpaper(&sandbox);
    let store = FakeStore::start(Listing {
        extras: vec![ExtraEntry {
            id: WALLPAPER_ID,
            name: WALLPAPER_NAME,
            type_id: CURSOR_CATEGORY,
            version: NEW_VERSION,
            files: &[("Nature.jpg", "new-wallpaper")],
        }],
        ..Listing::default()
    });
    sandbox.run_child(
        "a_wallpaper_is_not_updated_from_a_store_entry_of_another_type",
        store.url(),
    );
}

// -- A `..`-spelled XDG_DATA_HOME still resolves a widget by its registry id --

// -- A `..`-spelled registry path still answers for its own component --

// -- A `..`-spelled XDG_DATA_HOME still lists a registry-only component --

/// `Config::excludes` answers with the same rules `check` and `update` apply:
/// an exact rule matches the directory name or the display name, a pattern
/// matches either unanchored, and an invalid pattern matches nothing while the
/// valid ones beside it still apply.
#[test]
fn excludes_applies_the_exact_and_pattern_rules_to_a_component() {
    let widget = InstalledComponent::new(
        "Weather Widget",
        "org.example.weather",
        ComponentType::PlasmaWidget,
        "/tmp/plasmoids/org.example.weather",
    );
    let other = InstalledComponent::new(
        "Clock",
        "org.example.clock",
        ComponentType::PlasmaWidget,
        "/tmp/plasmoids/org.example.clock",
    );

    assert!(
        !Config::new().excludes(&widget),
        "a config with no exclusion rules excluded the component"
    );

    let by_dir = Config::new().with_excluded_packages(vec!["org.example.weather".to_string()]);
    assert!(by_dir.excludes(&widget));
    assert!(!by_dir.excludes(&other));

    let by_name = Config::new().with_excluded_packages(vec!["Weather Widget".to_string()]);
    assert!(by_name.excludes(&widget));
    assert!(!by_name.excludes(&other));

    // An exact rule is whole-name: a prefix of the name excludes nothing.
    let partial = Config::new().with_excluded_packages(vec!["Weather".to_string()]);
    assert!(!partial.excludes(&widget));

    let by_dir_pattern = Config::new().with_excluded_patterns(vec![r"\.weath".to_string()]);
    assert!(by_dir_pattern.excludes(&widget));
    assert!(!by_dir_pattern.excludes(&other));

    let by_name_pattern = Config::new().with_excluded_patterns(vec!["r Wid".to_string()]);
    assert!(by_name_pattern.excludes(&widget));
    assert!(!by_name_pattern.excludes(&other));

    let invalid_beside_valid =
        Config::new().with_excluded_patterns(vec!["(".to_string(), "^Clock$".to_string()]);
    assert!(!invalid_beside_valid.excludes(&widget));
    assert!(invalid_beside_valid.excludes(&other));
}

/// A diagnostic names its component by install path, so a caller can tell
/// it from a same-named sibling: the path is the component's own, here a user
/// widget no store entry matches.
#[test]
fn check_names_a_diagnostics_component_by_its_install_path() {
    if let Some(child) = common::child() {
        let result = check(&config(&child.store_url), &()).unwrap();
        assert_eq!(result.diagnostics.len(), 1, "{result:?}");
        let data = std::path::PathBuf::from(std::env::var("XDG_DATA_HOME").unwrap());
        let expected = data.join("plasma/plasmoids/org.example.unlisted");
        assert_eq!(
            result.diagnostics[0].path.canonicalize().unwrap(),
            expected.canonicalize().unwrap(),
            "{result:?}"
        );
        child.done();
        return;
    }
    let sandbox = Sandbox::new();
    let widget = sandbox
        .data_home()
        .join("plasma/plasmoids/org.example.unlisted");
    std::fs::create_dir_all(&widget).unwrap();
    std::fs::write(
        widget.join("metadata.json"),
        r#"{"KPlugin":{"Id":"org.example.unlisted","Name":"Unlisted Widget","Version":"1.0"}}"#,
    )
    .unwrap();
    let store = FakeStore::start(Listing::default());
    sandbox.run_child(
        "check_names_a_diagnostics_component_by_its_install_path",
        store.url(),
    );
}
