// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

use crate::{
    Error, Result, registry,
    types::{ComponentType, InstalledComponent, PackageMetadata},
};

/// Discovers all installed Plasmoids.
///
/// When `system` is `true`, scans system-wide directories (`/usr/share/...`);
/// otherwise scans user directories (`~/.local/share/...`).
///
/// One registry file that does not parse is logged and skipped: it must not
/// hide the components of every other type.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the data directory is quoted as data: Display prints a newline in it raw"
)]
pub(crate) fn find_installed(system: bool) -> Result<Vec<InstalledComponent>> {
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

        let exists = match path.try_exists() {
            Ok(exists) => exists,
            Err(e) => {
                log::warn!(target: "discovery", "cannot access {path:?}: {e}");
                false
            }
        };
        if path.as_os_str().is_empty() || !exists {
            continue;
        }

        if !scanned_dirs.insert(path.clone()) {
            continue;
        }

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

        let discovered = scan_directory(&path, component_type, system, &registry_maps)?;
        components.extend(discovered);
    }

    Ok(components)
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the scanned path is store-controlled: Display prints a newline in it raw"
)]
fn scan_directory(
    dir: &Path,
    default_type: ComponentType,
    is_system: bool,
    registry_maps: &[(
        ComponentType,
        std::collections::HashMap<String, registry::RegistryEntry>,
    )],
) -> Result<Vec<InstalledComponent>> {
    let mut components = Vec::new();

    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            log::warn!(target: "discovery", "cannot scan {dir:?}: {e}");
            return Ok(components);
        }
    };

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

        let Some(metadata) = read_metadata(&path) else {
            continue;
        };

        let name = metadata.name().unwrap_or(&directory_name).to_string();
        let version = metadata.version().unwrap_or("0.0.0").to_string();

        // Determine the correct component type by checking which registry
        // file contains this directory name. Fall back to the default type.
        let (component_type, release_date) = registry_maps
            .iter()
            .find_map(|(ct, map)| {
                map.get(&directory_name)
                    .map(|e| (*ct, e.release_date.clone()))
            })
            .unwrap_or((default_type, String::new()));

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

    Ok(components)
}

/// Reads a component's metadata, preferring `metadata.json` over
/// `metadata.desktop`. A file that exists but cannot be read or parsed is
/// reported, so a present component is never dropped without a trace. Only a
/// regular file is opened: a FIFO, socket or device named `metadata.json` would
/// otherwise wait for a writer that never comes.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the metadata path is store-controlled: Display prints a newline in it raw"
)]
pub(crate) fn read_metadata(package_dir: &Path) -> Option<PackageMetadata> {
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
        return read_metadata_desktop(package_dir);
    }
    if !crate::installer::metadata_size_ok(&json_path) {
        log::warn!(
            target: "discovery",
            "ignoring {:?}: larger than the {}-byte metadata cap",
            json_path.as_os_str(),
            crate::installer::MAX_METADATA_BYTES
        );
        return read_metadata_desktop(package_dir);
    }
    match fs::read_to_string(&json_path) {
        Ok(content) => match serde_json::from_str(&content) {
            Ok(metadata) => return Some(metadata),
            Err(e) => log::warn!(target: "discovery", "invalid {json_path:?}: {e}"),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => log::warn!(target: "discovery", "cannot read {json_path:?}: {e}"),
    }
    read_metadata_desktop(package_dir)
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the metadata path is store-controlled: Display prints a newline in it raw"
)]
fn read_metadata_desktop(package_dir: &Path) -> Option<PackageMetadata> {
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
    let section = entry.section("Desktop Entry")?;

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

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    use crate::testutil::logs::{capture_logs, captured_logs_while, captured_warnings_for, naming};

    #[test]
    fn an_unstattable_entry_is_reported_and_the_scan_continues() {
        capture_logs();
        let dir = tempfile::tempdir().unwrap();
        let dangling = dir.path().join("org.example.dangling");
        std::os::unix::fs::symlink(dir.path().join("missing-target"), &dangling).unwrap();
        let good = dir.path().join("org.example.good");
        std::fs::create_dir_all(&good).unwrap();
        std::fs::write(
            good.join("metadata.json"),
            r#"{"KPlugin": {"Name": "Good", "Version": "1.0"}}"#,
        )
        .unwrap();

        let components =
            scan_directory(dir.path(), ComponentType::PlasmaWidget, false, &[]).unwrap();

        assert_eq!(components.len(), 1);
        assert_eq!(components[0].directory_name, "org.example.good");
        let warnings = captured_warnings_for("discovery");
        assert!(
            warnings
                .iter()
                .any(|line| line.contains(&dangling.display().to_string())),
            "no warning named {}: {warnings:?}",
            dangling.display()
        );
    }

    /// An unsearchable directory stops `metadata.json` from being statted at
    /// all; the scan has to name the path it could not reach.
    #[test]
    fn read_metadata_warns_when_metadata_json_cannot_be_statted() {
        use std::os::unix::fs::PermissionsExt as _;

        if crate::installer::privilege::is_root() {
            return; // root searches a directory whatever its mode
        }
        capture_logs();
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join("blocked");
        std::fs::create_dir(&blocked).unwrap();
        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o000)).unwrap();

        let metadata = read_metadata(&blocked);

        std::fs::set_permissions(&blocked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            metadata.is_none(),
            "an unreadable package reported metadata"
        );
        let warnings = captured_warnings_for("discovery");
        let json = blocked.join("metadata.json");
        assert!(
            warnings
                .iter()
                .any(|line| line.contains(&json.display().to_string())
                    && line.contains("cannot read")),
            "no warning named {}: {warnings:?}",
            json.display()
        );
    }

    #[test]
    fn read_metadata_skips_a_metadata_json_past_the_cap() {
        capture_logs();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("metadata.json");
        std::fs::write(
            &path,
            format!(
                r#"{{"KPlugin": {{"Name": "Huge"}}, "Pad": "{}"}}"#,
                "x".repeat(2 * 1024 * 1024)
            ),
        )
        .unwrap();

        let metadata = read_metadata(dir.path());

        assert!(metadata.is_none(), "a capped metadata.json was read");
        let warnings = captured_warnings_for("discovery");
        assert!(
            warnings
                .iter()
                .any(|line| line.contains(&path.display().to_string()) && line.contains("cap")),
            "no warning named the capped file: {warnings:?}"
        );
    }

    /// An over-cap `metadata.json` is skipped with a warning naming the path,
    /// repr'd, so a store-controlled package directory name cannot forge a
    /// log line.
    #[test]
    fn an_over_cap_metadata_json_warn_reprs_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("forged\nWARN discovery-json");
        std::fs::create_dir_all(&package).unwrap();
        let json = package.join("metadata.json");
        std::fs::write(
            &json,
            format!(
                r#"{{"KPlugin": {{"Name": "Huge"}}}}{}"#,
                " ".repeat(2 * 1024 * 1024)
            ),
        )
        .unwrap();
        let expected = format!(
            "discovery: ignoring {:?}: larger than the {}-byte metadata cap",
            json.as_os_str(),
            crate::installer::MAX_METADATA_BYTES
        );

        let lines = captured_logs_while(|| {
            drop(read_metadata(&package));
        });

        assert!(
            lines.iter().any(|line| line.contains(&expected)),
            "the cap warning did not repr the store path: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("forged\nWARN discovery-json")),
            "a raw store path reached a log line: {lines:?}"
        );
    }

    /// An over-cap `metadata.desktop` is skipped with the same warning, repr'd
    /// the same way.
    #[test]
    fn an_over_cap_metadata_desktop_warn_reprs_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("forged\nWARN discovery-desktop");
        std::fs::create_dir_all(&package).unwrap();
        let desktop = package.join("metadata.desktop");
        std::fs::write(
            &desktop,
            format!(
                "[Desktop Entry]\nName=Huge\n#{}",
                "p".repeat(2 * 1024 * 1024)
            ),
        )
        .unwrap();
        let expected = format!(
            "discovery: ignoring {:?}: larger than the {}-byte metadata cap",
            desktop.as_os_str(),
            crate::installer::MAX_METADATA_BYTES
        );

        let lines = captured_logs_while(|| {
            drop(read_metadata(&package));
        });

        assert!(
            lines.iter().any(|line| line.contains(&expected)),
            "the cap warning did not repr the store path: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("forged\nWARN discovery-desktop")),
            "a raw store path reached a log line: {lines:?}"
        );
    }

    #[test]
    fn an_unscannable_directory_line_escapes_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("forged\nWARN d-scan");

        let lines = captured_logs_while(|| {
            scan_directory(&missing, ComponentType::PlasmaWidget, false, &[]).unwrap();
        });

        let expected = format!(
            "discovery: cannot scan \"{}/forged\\nWARN d-scan\": No such file or directory (os error 2)",
            dir.path().display()
        );
        assert_eq!(naming(&lines, "WARN d-scan"), [&expected]);
    }

    #[test]
    fn an_unstattable_entry_line_escapes_its_path() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("missing-target"),
            dir.path().join("forged\nWARN d-stat"),
        )
        .unwrap();

        let lines = captured_logs_while(|| {
            scan_directory(dir.path(), ComponentType::PlasmaWidget, false, &[]).unwrap();
        });

        let expected = format!(
            "discovery: cannot stat \"{}/forged\\nWARN d-stat\": No such file or directory (os error 2)",
            dir.path().display()
        );
        assert_eq!(naming(&lines, "WARN d-stat"), [&expected]);
    }

    #[test]
    fn a_metadata_json_that_is_no_regular_file_line_escapes_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("forged\nWARN d-json-dir");
        std::fs::create_dir_all(package.join("metadata.json")).unwrap();

        let lines = captured_logs_while(|| drop(read_metadata(&package)));

        let expected = format!(
            "discovery: ignoring \"{}/forged\\nWARN d-json-dir/metadata.json\": not a regular file",
            dir.path().display()
        );
        assert_eq!(naming(&lines, "WARN d-json-dir"), [&expected]);
    }

    #[test]
    fn an_unsearchable_package_lines_escape_both_metadata_paths() {
        use std::os::unix::fs::PermissionsExt as _;

        if crate::installer::privilege::is_root() {
            return; // root searches a directory whatever its mode
        }
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("forged\nWARN d-blocked");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::set_permissions(&package, std::fs::Permissions::from_mode(0o000)).unwrap();

        let lines = captured_logs_while(|| drop(read_metadata(&package)));

        std::fs::set_permissions(&package, std::fs::Permissions::from_mode(0o755)).unwrap();
        let root = dir.path().display();
        let json = format!(
            "discovery: cannot read \"{root}/forged\\nWARN d-blocked/metadata.json\": Permission denied (os error 13)"
        );
        let desktop = format!(
            "discovery: cannot access \"{root}/forged\\nWARN d-blocked/metadata.desktop\": Permission denied (os error 13)"
        );
        assert_eq!(naming(&lines, "WARN d-blocked"), [&json, &desktop]);
    }

    #[test]
    fn an_invalid_metadata_json_line_escapes_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("forged\nWARN d-json-invalid");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(package.join("metadata.json"), "{").unwrap();

        let lines = captured_logs_while(|| drop(read_metadata(&package)));

        let expected = format!(
            "discovery: invalid \"{}/forged\\nWARN d-json-invalid/metadata.json\": EOF while parsing an object at line 1 column 1",
            dir.path().display()
        );
        assert_eq!(naming(&lines, "WARN d-json-invalid"), [&expected]);
    }

    #[test]
    fn an_unreadable_metadata_json_line_escapes_its_path() {
        use std::os::unix::fs::PermissionsExt as _;

        if crate::installer::privilege::is_root() {
            return; // root reads a file whatever its mode
        }
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("forged\nWARN d-json-unread");
        std::fs::create_dir_all(&package).unwrap();
        let json = package.join("metadata.json");
        std::fs::write(&json, "{}").unwrap();
        std::fs::set_permissions(&json, std::fs::Permissions::from_mode(0o000)).unwrap();

        let lines = captured_logs_while(|| drop(read_metadata(&package)));

        let expected = format!(
            "discovery: cannot read \"{}/forged\\nWARN d-json-unread/metadata.json\": Permission denied (os error 13)",
            dir.path().display()
        );
        assert_eq!(naming(&lines, "WARN d-json-unread"), [&expected]);
    }

    #[test]
    fn a_metadata_desktop_that_is_no_regular_file_line_escapes_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("forged\nWARN d-desktop-dir");
        std::fs::create_dir_all(package.join("metadata.desktop")).unwrap();

        let lines = captured_logs_while(|| drop(read_metadata(&package)));

        let expected = format!(
            "discovery: ignoring \"{}/forged\\nWARN d-desktop-dir/metadata.desktop\": not a regular file",
            dir.path().display()
        );
        assert_eq!(naming(&lines, "WARN d-desktop-dir"), [&expected]);
    }

    #[test]
    fn an_unparsable_metadata_desktop_line_escapes_its_path() {
        use std::os::unix::fs::PermissionsExt as _;

        if crate::installer::privilege::is_root() {
            return; // root reads a file whatever its mode
        }
        let dir = tempfile::tempdir().unwrap();
        let package = dir.path().join("forged\nWARN d-desktop-invalid");
        std::fs::create_dir_all(&package).unwrap();
        let desktop = package.join("metadata.desktop");
        std::fs::write(&desktop, "[Desktop Entry]\n").unwrap();
        std::fs::set_permissions(&desktop, std::fs::Permissions::from_mode(0o000)).unwrap();

        let lines = captured_logs_while(|| drop(read_metadata(&package)));

        let expected = format!(
            "discovery: invalid \"{}/forged\\nWARN d-desktop-invalid/metadata.desktop\": Permission denied (os error 13)",
            dir.path().display()
        );
        assert_eq!(naming(&lines, "WARN d-desktop-invalid"), [&expected]);
    }

    #[test]
    fn read_metadata_does_not_block_on_a_fifo() {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("mkfifo")
            .arg(dir.path().join("metadata.json"))
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        let package = dir.path().to_path_buf();

        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(read_metadata(&package));
        });
        let metadata = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("read_metadata blocked on a FIFO for five seconds");

        assert!(metadata.is_none(), "a FIFO was read as metadata");
    }
}
