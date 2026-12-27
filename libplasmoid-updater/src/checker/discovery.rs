// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

use crate::{
    Error, Result,
    paths::Trust,
    registry,
    types::{ComponentType, InstalledComponent, PackageMetadata},
};

/// Discovers all installed Plasmoids.
///
/// When `system` is `true`, scans system-wide directories (`/usr/share/...`)
/// and trusts only components and type folders that pass the system trust
/// check; otherwise scans user directories (`~/.local/share/...`).
///
/// One registry file that does not parse is logged and skipped: it must not
/// hide the components of every other type. A listed type folder that cannot
/// be read, or whose trust the check cannot decide, fails with [`Error::Io`]
/// naming it; a folder `paths::absence` proves absent is skipped in silence.
pub(crate) fn find_installed(system: bool) -> Result<Vec<InstalledComponent>> {
    find_installed_trusting(system, crate::paths::system_path_trust)
}

/// [`find_installed`] with the system trust check as a parameter, so a test
/// can judge a fixture folder with a verdict the host's ownership never gives
/// it.
fn find_installed_trusting(
    system: bool,
    trust: fn(&Path) -> Trust,
) -> Result<Vec<InstalledComponent>> {
    let types = if system {
        ComponentType::all()
    } else {
        ComponentType::all_user()
    };

    let mut components = Vec::new();
    let mut scanned_dirs = HashSet::new();

    for &component_type in types {
        if component_type.registry_only() {
            match registry::scan_registry_components(component_type, system) {
                Ok(found) => components.extend(found),
                Err(e @ Error::Parse { .. }) => {
                    log::error!(target: "registry", "skipping {component_type}: {e}");
                }
                Err(e) => return Err(e),
            }
            continue;
        }

        let path = if system {
            component_type.system_path()
        } else {
            component_type.user_path()
        };
        if path.as_os_str().is_empty() || !scanned_dirs.insert(path.clone()) {
            continue;
        }
        let Some(entries) = type_folder_entries(&path, system, trust)? else {
            continue;
        };

        // For shared directories (e.g., plasma/look-and-feel), load registry
        // maps for all component types that use this path so we can assign the
        // correct type based on which registry file contains the entry. A
        // `--system` scan reads only the trusted system registries.
        let shared_types = component_type.shared_path_types();
        let registry_maps: Vec<_> = shared_types
            .iter()
            .map(|&ct| match registry::load_registry_map(ct, system) {
                Ok(map) => Ok((ct, map)),
                Err(e @ Error::Parse { .. }) => {
                    log::error!(target: "registry", "skipping {ct} entries: {e}");
                    Ok((ct, HashMap::new()))
                }
                Err(e) => Err(e),
            })
            .collect::<Result<_>>()?;

        components.extend(scan_directory(
            entries,
            &path,
            component_type,
            system,
            &registry_maps,
            trust,
        ));
    }

    Ok(components)
}

/// The directory entries of a listed type folder, or `None` when the folder is
/// skipped. A system folder is judged by the trust check before it is read: a
/// refusal draws the check's own one-line warning for the folder and lists
/// nothing below it, and a folder the check cannot decide is an unreadable
/// one. A folder `paths::absence` proves absent (a regular file in its place
/// included) skips in silence; any other failure to read it fails naming it.
fn type_folder_entries(
    dir: &Path,
    system: bool,
    trust: fn(&Path) -> Trust,
) -> Result<Option<fs::ReadDir>> {
    if system {
        match trust(dir) {
            Trust::Trusted => {}
            Trust::Refused => return Ok(None),
            Trust::Unreadable { error, .. } => {
                return Err(Error::Io {
                    path: dir.to_path_buf(),
                    source: error,
                });
            }
        }
    }
    match fs::read_dir(dir) {
        Ok(entries) => Ok(Some(entries)),
        Err(e) if crate::paths::absence(&e).is_some() => Ok(None),
        Err(e) => Err(Error::Io {
            path: dir.to_path_buf(),
            source: e,
        }),
    }
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the scanned path is store-controlled: Display prints a newline in it raw"
)]
fn scan_directory(
    entries: fs::ReadDir,
    dir: &Path,
    default_type: ComponentType,
    is_system: bool,
    registry_maps: &[(
        ComponentType,
        std::collections::HashMap<String, registry::RegistryEntry>,
    )],
    trust: fn(&Path) -> Trust,
) -> Vec<InstalledComponent> {
    let mut components = Vec::new();

    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                log::warn!(target: "discovery", "cannot read an entry under {dir:?}: {e}");
                continue;
            }
        };
        let path = entry.path();
        match fs::metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => continue,
            Err(e) => {
                log::warn!(target: "discovery", "cannot stat {path:?}: {e}");
                continue;
            }
        }
        let Some(directory_name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string)
        else {
            continue;
        };

        // The installer's in-progress siblings hold the same metadata as the
        // component they belong to; reading them lists one install twice.
        if crate::installer::is_installer_sibling(&directory_name) {
            continue;
        }

        // Every system component passes the trust check on the path it is
        // listed under, the last link itself included, before it is listed.
        if is_system && !matches!(trust(&path), Trust::Trusted) {
            continue;
        }

        // Determine the correct component type by checking which registry
        // file contains this directory name. Fall back to the default type.
        let (component_type, release_date) = registry_maps
            .iter()
            .find_map(|(ct, map)| {
                map.get(&directory_name)
                    .map(|e| (*ct, e.release_date.clone()))
            })
            .unwrap_or((default_type, String::new()));

        let Some(metadata) = read_metadata(&path, component_type) else {
            continue;
        };

        let name = metadata.name().unwrap_or(&directory_name).to_string();
        let version = metadata.version().unwrap_or("0.0.0").to_string();

        components.push(InstalledComponent {
            name,
            directory_name,
            version,
            component_type,
            path: path.clone(),
            is_system,
            release_date,
        });
    }

    components
}

/// Reads a component's metadata, preferring `metadata.json` over
/// `metadata.desktop`. An SDDM theme has only `metadata.desktop`, whose
/// `[SddmGreeterTheme]` section holds its values; a `metadata.json` beside it
/// changes nothing. A file that exists but cannot be read or parsed is
/// reported, so a present component is never dropped without a trace. Only a
/// regular file is opened: a FIFO, socket or device named `metadata.json` would
/// otherwise wait for a writer that never comes.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the metadata path is store-controlled: Display prints a newline in it raw"
)]
pub(crate) fn read_metadata(
    package_dir: &Path,
    component_type: ComponentType,
) -> Option<PackageMetadata> {
    if component_type == ComponentType::SddmTheme {
        return read_metadata_desktop(package_dir, component_type);
    }
    let json_path = package_dir.join("metadata.json");
    if !crate::installer::is_regular_file(&json_path) {
        match json_path.symlink_metadata() {
            Ok(_) => log::warn!(
                target: "discovery",
                "ignoring {json_path:?}: not a regular file"
            ),
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                log::warn!(target: "discovery", "cannot read {json_path:?}: {e}");
            }
            Err(_) => {}
        }
        return read_metadata_desktop(package_dir, component_type);
    }
    if !crate::installer::metadata_size_ok(&json_path) {
        log::warn!(
            target: "discovery",
            "ignoring {:?}: larger than the {}-byte metadata cap",
            json_path.as_os_str(),
            crate::installer::MAX_METADATA_BYTES
        );
        return read_metadata_desktop(package_dir, component_type);
    }
    match fs::read_to_string(&json_path) {
        Ok(content) => match serde_json::from_str(&content) {
            Ok(metadata) => return Some(metadata),
            Err(e) => log::warn!(target: "discovery", "invalid {json_path:?}: {e}"),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!(target: "discovery", "cannot read {json_path:?}: {e}"),
    }
    read_metadata_desktop(package_dir, component_type)
}

/// A value read from an SDDM theme's `[SddmGreeterTheme]` section, with the
/// blanks, tabs and carriage returns around it removed, as KConfig reads it.
pub(crate) fn trim_sddm_value(value: &str) -> &str {
    value.trim_matches(|c| matches!(c, ' ' | '\t' | '\r'))
}

/// The section an SDDM theme's `metadata.desktop` holds its values in.
pub(crate) const SDDM_SECTION: &str = "SddmGreeterTheme";

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the metadata path is store-controlled: Display prints a newline in it raw"
)]
fn read_metadata_desktop(
    package_dir: &Path,
    component_type: ComponentType,
) -> Option<PackageMetadata> {
    let path = package_dir.join("metadata.desktop");
    match path.try_exists() {
        Ok(false) => return None,
        Ok(true) => {}
        Err(e) => {
            log::warn!(target: "discovery", "cannot access {path:?}: {e}");
            return None;
        }
    }
    if !crate::installer::is_regular_file(&path) {
        log::warn!(target: "discovery", "ignoring {path:?}: not a regular file");
        return None;
    }
    if !crate::installer::metadata_size_ok(&path) {
        log::warn!(
            target: "discovery",
            "ignoring {:?}: larger than the {}-byte metadata cap",
            path.as_os_str(),
            crate::installer::MAX_METADATA_BYTES
        );
        return None;
    }
    let entry = match freedesktop_entry_parser::parse_entry(&path) {
        Ok(entry) => entry,
        Err(e) => {
            log::warn!(target: "discovery", "invalid {path:?}: {e}");
            return None;
        }
    };
    let section_name = if component_type == ComponentType::SddmTheme {
        SDDM_SECTION
    } else {
        "Desktop Entry"
    };
    let Some(section) = entry.section(section_name) else {
        log::warn!(
            target: "discovery",
            "ignoring {path:?}: it has no [{section_name}] section"
        );
        return None;
    };

    if component_type == ComponentType::SddmTheme {
        let attr = |key: &str| {
            section
                .attr(key)
                .first()
                .map(|value| trim_sddm_value(value))
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        return Some(PackageMetadata {
            kplugin: Some(crate::types::KPluginInfo {
                name: attr("Name"),
                version: attr("Version"),
                icon: None,
                description: None,
                authors: attr("Author")
                    .map(|name| vec![crate::types::KPluginAuthor { name: Some(name) }])
                    .unwrap_or_default(),
            }),
        });
    }

    let attr = |key: &str| section.attr(key).first().map(|s| s.to_string());

    Some(PackageMetadata {
        kplugin: Some(crate::types::KPluginInfo {
            name: attr("Name"),
            version: attr("X-KDE-PluginInfo-Version"),
            icon: attr("Icon"),
            description: attr("Comment"),
            authors: attr("X-KDE-PluginInfo-Author")
                .map(|name| vec![crate::types::KPluginAuthor { name: Some(name) }])
                .unwrap_or_default(),
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::PathBuf;

    fn refused(_: &Path) -> Trust {
        Trust::Refused
    }

    fn trusted(_: &Path) -> Trust {
        Trust::Trusted
    }

    fn undecided(path: &Path) -> Trust {
        Trust::Unreadable {
            component: path.to_path_buf(),
            error: std::io::Error::from_raw_os_error(nix::libc::EACCES),
        }
    }

    /// A user run reads no trust verdict anywhere.
    fn never_trusted(_: &Path) -> Trust {
        panic!("a user scan judged a path's trust")
    }

    static TRUST_QUERIES: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

    fn trust_by_widget_name(path: &Path) -> Trust {
        TRUST_QUERIES.lock().unwrap().push(path.to_path_buf());
        if path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("Bad-"))
        {
            Trust::Refused
        } else {
            Trust::Trusted
        }
    }

    fn widget(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
        std::fs::write(
            dir.join(name).join("metadata.json"),
            format!(r#"{{"KPlugin":{{"Name":"{name}","Version":"1.0"}}}}"#),
        )
        .unwrap();
    }

    /// A type folder `paths::absence` proves absent (a regular file in its
    /// place included) lists nothing in silence; a system folder the trust
    /// check refuses lists nothing even when it cannot be read; one the check
    /// cannot decide, and one the run cannot read, fail with `Error::Io` naming
    /// the folder.
    #[test]
    fn a_type_folder_is_skipped_when_absent_or_refused_and_fails_when_unreadable_or_undecided() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let file = dir.path().join("a-regular-file");
        std::fs::write(&file, b"x").unwrap();
        for (path, system) in [(&missing, false), (&file, false), (&missing, true)] {
            let trust = if system { refused } else { never_trusted };
            assert!(
                type_folder_entries(path, system, trust).unwrap().is_none(),
                "{path:?} was listed"
            );
        }
        let folder = dir.path().join("type-folder");
        widget(&folder, "Child-a");
        assert!(
            type_folder_entries(&folder, true, refused)
                .unwrap()
                .is_none(),
            "a refused folder was listed"
        );
        if !nix::unistd::Uid::effective().is_root() {
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o000)).unwrap();
            let unreadable = type_folder_entries(&folder, false, never_trusted);
            let refused_unreadable = type_folder_entries(&folder, true, refused);
            std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o755)).unwrap();
            let Err(err) = unreadable else {
                panic!("a mode-000 folder read as absent");
            };
            assert!(
                matches!(&err, Error::Io { path, .. } if *path == folder),
                "{err}"
            );
            assert!(
                refused_unreadable.unwrap().is_none(),
                "a refused unreadable folder was listed"
            );
        }
        let Err(err) = type_folder_entries(&folder, true, undecided) else {
            panic!("an undecided folder did not fail");
        };
        match &err {
            Error::Io { path, source } => {
                assert_eq!(path, &folder);
                assert_eq!(source.raw_os_error(), Some(nix::libc::EACCES));
            }
            other => panic!("{other}"),
        }
        let entries = type_folder_entries(&folder, true, trusted)
            .unwrap()
            .expect("a trusted folder listed nothing");
        assert_eq!(entries.count(), 1);
    }

    /// Under `--system`, a folder component whose path fails the trust check is
    /// left out while a trusted sibling is listed, and an entry that is no
    /// folder is never judged at all; a user run reads the trust check nowhere.
    #[test]
    fn a_system_component_that_fails_trust_is_left_out_and_a_user_run_trusts_all() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("plasmoids");
        for name in ["Good-scan-a", "Bad-scan-a"] {
            widget(&folder, name);
        }
        let bad_file = folder.join("Bad-scan-a-file");
        std::fs::write(&bad_file, b"not a component").unwrap();
        let maps: Vec<(ComponentType, HashMap<String, registry::RegistryEntry>)> = Vec::new();
        TRUST_QUERIES.lock().unwrap().clear();
        let system = scan_directory(
            fs::read_dir(&folder).unwrap(),
            &folder,
            ComponentType::PlasmaWidget,
            true,
            &maps,
            trust_by_widget_name,
        );
        let names: Vec<&str> = system.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["Good-scan-a"]);
        let queried = TRUST_QUERIES.lock().unwrap().clone();
        assert!(
            !queried.contains(&bad_file),
            "a plain file was judged by the trust check: {queried:?}"
        );

        let user = scan_directory(
            fs::read_dir(&folder).unwrap(),
            &folder,
            ComponentType::PlasmaWidget,
            false,
            &maps,
            never_trusted,
        );
        assert_eq!(user.len(), 2, "a user scan read trust: {user:?}");
    }

    /// A widget folder's `metadata.desktop` without a `[Desktop Entry]`
    /// section warns, `[SddmGreeterTheme]` alone included; the section counts
    /// for SDDM themes alone.
    #[test]
    fn a_widgets_metadata_desktop_without_desktop_entry_section_warns() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("widgets");
        let other = folder.join("NoEntry-warn-a");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("metadata.desktop"), "[Other]\nName=No Entry\n").unwrap();
        let widget_with_sddm = folder.join("Widget-sddm-a");
        std::fs::create_dir_all(&widget_with_sddm).unwrap();
        std::fs::write(
            widget_with_sddm.join("metadata.desktop"),
            "[SddmGreeterTheme]\nName=Login\n",
        )
        .unwrap();
        let maps: Vec<(ComponentType, HashMap<String, registry::RegistryEntry>)> = Vec::new();
        let mut widgets = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            widgets = scan_directory(
                fs::read_dir(&folder).unwrap(),
                &folder,
                ComponentType::PlasmaWidget,
                false,
                &maps,
                never_trusted,
            );
        });

        assert!(widgets.is_empty(), "{widgets:?}");
        assert_eq!(
            crate::testutil::logs::naming(&lines, "NoEntry-warn-a").len(),
            1,
            "{lines:?}"
        );
        assert_eq!(
            crate::testutil::logs::naming(&lines, "Widget-sddm-a").len(),
            1,
            "{lines:?}"
        );
    }

    /// An SDDM theme lists its trimmed section values, falls back to its folder
    /// name and `0.0.0` when its section leaves them empty or missing, warns
    /// once when its `metadata.desktop` lacks the section, and ignores a
    /// `metadata.json` beside it.
    #[test]
    fn sddm_themes_list_trimmed_section_values_and_ignore_metadata_json() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("sddm");
        let trimmed = folder.join("Trimmed-theme-a");
        std::fs::create_dir_all(&trimmed).unwrap();
        std::fs::write(
            trimmed.join("metadata.desktop"),
            "[SddmGreeterTheme]\r\nName=QTStep \t\r\nVersion = 0.1 \r\nAuthor= l4k1 \r\n",
        )
        .unwrap();
        std::fs::write(
            trimmed.join("metadata.json"),
            r#"{"KPlugin":{"Name":"Json Name","Version":"9.9","Id":"other"}}"#,
        )
        .unwrap();
        let empty = folder.join("Empty-theme-a");
        std::fs::create_dir_all(&empty).unwrap();
        std::fs::write(
            empty.join("metadata.desktop"),
            "[SddmGreeterTheme]\nName=\nVersion= \t\nTheme-Id=Empty\n",
        )
        .unwrap();
        let missing = folder.join("Missing-theme-a");
        std::fs::create_dir_all(&missing).unwrap();
        std::fs::write(
            missing.join("metadata.desktop"),
            "[SddmGreeterTheme]\nAuthor=Someone\n",
        )
        .unwrap();
        let no_section = folder.join("NoSection-theme-a");
        std::fs::create_dir_all(&no_section).unwrap();
        std::fs::write(no_section.join("metadata.desktop"), "[Other]\nVersion=1\n").unwrap();
        let json_only = folder.join("JsonOnly-theme-a");
        std::fs::create_dir_all(&json_only).unwrap();
        std::fs::write(
            json_only.join("metadata.json"),
            r#"{"KPlugin":{"Name":"Json Only","Version":"9"}}"#,
        )
        .unwrap();
        let maps: Vec<(ComponentType, HashMap<String, registry::RegistryEntry>)> = Vec::new();
        let mut themes = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            themes = scan_directory(
                fs::read_dir(&folder).unwrap(),
                &folder,
                ComponentType::SddmTheme,
                false,
                &maps,
                never_trusted,
            );
        });

        themes.sort_by(|a, b| a.directory_name.cmp(&b.directory_name));
        let rows: Vec<(&str, &str, &str)> = themes
            .iter()
            .map(|c| {
                (
                    c.directory_name.as_str(),
                    c.name.as_str(),
                    c.version.as_str(),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("Empty-theme-a", "Empty-theme-a", "0.0.0"),
                ("Missing-theme-a", "Missing-theme-a", "0.0.0"),
                ("Trimmed-theme-a", "QTStep", "0.1"),
            ]
        );
        let warnings = crate::testutil::logs::naming(&lines, "NoSection-theme-a");
        assert_eq!(warnings.len(), 1, "{lines:?}");
        assert!(
            warnings[0].contains("it has no [SddmGreeterTheme] section"),
            "{warnings:?}"
        );
        assert!(
            crate::testutil::logs::naming(&lines, "JsonOnly-theme-a").is_empty(),
            "{lines:?}"
        );
        let metadata = read_metadata(&trimmed, ComponentType::SddmTheme).unwrap();
        assert_eq!(metadata.name(), Some("QTStep"));
        assert_eq!(metadata.version(), Some("0.1"));
        assert_eq!(metadata.author_names(), ["l4k1"]);
    }
}
