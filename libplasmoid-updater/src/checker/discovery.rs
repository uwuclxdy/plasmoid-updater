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
