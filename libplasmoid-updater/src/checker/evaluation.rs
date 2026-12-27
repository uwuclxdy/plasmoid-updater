// SPDX-License-Identifier: GPL-3.0-or-later

use crate::{
    types::{AvailableUpdate, ComponentType, Diagnostic, InstalledComponent, StoreEntry},
    version,
};

use super::{
    IdLookup,
    resolution::{self, IdSource, ResolvedId},
};

pub(crate) enum ComponentCheckResult {
    Update(Box<AvailableUpdate>),
    /// No store entry matches the component: resolution found no id, so the
    /// component cannot be checked. A `--system` check skips it; a user check
    /// reports it unresolved.
    Unmatched(Diagnostic),
    /// The resolved store entry is another component type, so the component
    /// has no store entry of its type: a `--system` check skips it; a user
    /// check keeps today's routing.
    TypeMismatch(Diagnostic),
    Unresolved(Diagnostic),
    /// The store entry offers no download link this component may take. The
    /// check reports the diagnostic; `update` turns the carried component into
    /// a failure, since a component it cannot download for is not skipped.
    NoMatchingDownload {
        component: InstalledComponent,
        diagnostic: Diagnostic,
    },
    UpToDate,
}

/// A version as a `-vv` outcome line prints it: its debug form, or bare
/// `unknown` when empty.
fn version_on_line(version: &str) -> String {
    if version.is_empty() {
        "unknown".to_string()
    } else {
        format!("{version:?}")
    }
}

/// The part of a `-vv` outcome line naming the store id that answered and
/// where it came from.
fn source_on_line(component: &InstalledComponent, resolved: ResolvedId) -> String {
    format!(
        "{:?}: store id {} {}",
        component.name,
        resolved.id,
        resolved.source.words()
    )
}

/// Logs the `-vv` outcome line for a component no store id resolved.
pub(crate) fn log_no_store_entry(component: &InstalledComponent) {
    log::debug!(target: "resolver", "{:?}: no store entry", component.name);
}

/// Logs the `-vv` outcome line for a component whose resolved store entry
/// could not be had.
pub(crate) fn log_store_entry_unavailable(component: &InstalledComponent, resolved: ResolvedId) {
    log::debug!(
        target: "resolver",
        "{}: store entry unavailable",
        source_on_line(component, resolved)
    );
}

/// Evaluates a store entry against a component to determine if an update is available based on version and release date.
pub(crate) fn check_component(
    component: &InstalledComponent,
    store_entries: &[StoreEntry],
    lookup: &IdLookup<'_>,
) -> ComponentCheckResult {
    let Some(resolved) = resolution::resolve_content_id(component, store_entries, lookup) else {
        log_no_store_entry(component);
        let installed_version = (!component.version.is_empty()).then(|| component.version.clone());
        let diagnostic = Diagnostic::new(
            component.name.clone(),
            component.path.clone(),
            "could not match to kde store entry".to_string(),
        )
        .with_versions(installed_version, None);
        return ComponentCheckResult::Unmatched(diagnostic);
    };

    // Try to find the entry by resolved ID; if not found, retry with name match.
    // This handles stale registry entries pointing to delisted/re-uploaded content.
    let found = resolution::find_store_entry(store_entries, resolved.id)
        .map(|entry| (entry, resolved))
        .or_else(|| {
            log::debug!(
                target: "resolver",
                "registry id {} not in catalog for {:?}, retrying name match",
                resolved.id,
                component.name
            );
            let fallback = resolution::resolve_by_name_only(component, store_entries)?;
            resolution::find_store_entry(store_entries, fallback.id).map(|entry| (entry, fallback))
        });

    let Some((entry, resolved)) = found else {
        log_store_entry_unavailable(component, resolved);
        let diagnostic = Diagnostic::new(
            component.name.clone(),
            component.path.clone(),
            format!("could not fetch store entry {}", resolved.id),
        )
        .with_content_id(resolved.id);
        return ComponentCheckResult::Unresolved(diagnostic);
    };

    evaluate_store_entry(component, entry, resolved)
}

/// Logs a `-vv` outcome line for a store entry about to be refused for its
/// type, and builds the diagnostic the refusal returns.
fn type_mismatch(
    component: &InstalledComponent,
    entry: &StoreEntry,
    resolved: ResolvedId,
) -> ComponentCheckResult {
    log::warn!(
        target: "resolver",
        "store entry {} is type {}, not {}: refusing it for {:?}",
        entry.id,
        entry.type_id,
        component.component_type,
        component.name,
    );
    log::debug!(
        target: "resolver",
        "{}: store entry is a different component type",
        source_on_line(component, resolved)
    );
    let diagnostic = Diagnostic::new(
        component.name.clone(),
        component.path.clone(),
        format!("store entry {} is a different component type", entry.id),
    )
    .with_content_id(resolved.id);
    ComponentCheckResult::TypeMismatch(diagnostic)
}

/// Shared logic for evaluating a store entry against an installed component.
///
/// Performs version/date comparison and download URL selection, returning
/// the appropriate check result. Used by both regular and registry-based
/// component processing paths.
pub(crate) fn evaluate_store_entry(
    component: &InstalledComponent,
    entry: &StoreEntry,
    resolved: ResolvedId,
) -> ComponentCheckResult {
    // Resolution returns a content id, not an entry type: the widgets-id table
    // is keyed by directory name alone, so the entry that id now names may
    // belong to another component type. Installing that archive would
    // overwrite the component with a different kind of package. A wallpaper
    // whose id its own registry entry recorded takes the entry whatever type
    // the store files it under; a name or table match keeps the type check.
    let wallpaper_from_registry = component.component_type == ComponentType::Wallpaper
        && resolved.source == IdSource::RegistryEntry;
    if !wallpaper_from_registry && !component.component_type.matches_type_id(entry.type_id) {
        return type_mismatch(component, entry, resolved);
    }

    let source = source_on_line(component, resolved);
    let installed = version_on_line(&component.version);
    let store = version_on_line(&entry.version);

    if !version::is_update_available_with_date(
        &component.version,
        &entry.version,
        &component.release_date,
        &entry.changed_date,
    ) {
        log::debug!(
            target: "resolver",
            "{source}, installed {installed}, store {store}: up to date"
        );
        return ComponentCheckResult::UpToDate;
    }

    let Some(download_info) = resolution::select_download_with_info(entry, &entry.version) else {
        log::warn!(
            target: "resolver",
            "no download url for {:?} (id: {})",
            component.name,
            resolved.id
        );
        log::debug!(
            target: "resolver",
            "{source}, installed {installed}, store {store}: no download for that version"
        );
        let installed_version = (!component.version.is_empty()).then(|| component.version.clone());
        let available_version = (!entry.version.is_empty()).then(|| entry.version.clone());
        let diagnostic = Diagnostic::new(
            component.name.clone(),
            component.path.clone(),
            crate::types::NO_DOWNLOAD_URL_REASON.to_string(),
        )
        .with_versions(installed_version, available_version)
        .with_content_id(resolved.id);
        return ComponentCheckResult::NoMatchingDownload {
            component: component.clone(),
            diagnostic,
        };
    };

    log::debug!(
        target: "resolver",
        "{source}, installed {installed}, store {store}: update available"
    );
    let update = AvailableUpdate::builder(component.clone(), resolved.id, entry.version.clone())
        .download_url(download_info.url)
        .release_date(entry.changed_date.clone())
        .checksum(download_info.checksum)
        .download_size(download_info.size_kb.and_then(|kb| kb.checked_mul(1024)))
        .build();

    ComponentCheckResult::Update(Box::new(update))
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::{
        registry::RegistryInstall,
        types::{ComponentType, DownloadLink},
    };
    use std::{collections::HashMap, path::PathBuf};

    fn component(
        name: &str,
        dir_name: &str,
        component_type: ComponentType,
        version: &str,
    ) -> InstalledComponent {
        InstalledComponent {
            name: name.to_string(),
            directory_name: dir_name.to_string(),
            version: version.to_string(),
            component_type,
            path: PathBuf::from("/tmp/test"),
            is_system: false,
            release_date: "2024-01-01".to_string(),
        }
    }

    fn make_component(name: &str, dir_name: &str) -> InstalledComponent {
        component(name, dir_name, ComponentType::PlasmaWidget, "1.0.0")
    }

    fn make_entry(id: u64, name: &str, version: &str, type_id: u16) -> StoreEntry {
        StoreEntry {
            id,
            name: name.to_string(),
            author: String::new(),
            version: version.to_string(),
            type_id,
            download_links: vec![DownloadLink {
                url: "https://example.com/download.tar.gz".to_string(),
                version: version.to_string(),
                checksum: None,
                size_kb: None,
            }],
            changed_date: "2025-06-01".to_string(),
        }
    }

    fn resolved(id: u64, source: IdSource) -> ResolvedId {
        ResolvedId { id, source }
    }

    #[test]
    fn stale_registry_id_falls_back_to_name_match() {
        let component = make_component("Cool Widget", "org.example.cool");
        let store_entries = vec![make_entry(222, "Cool Widget", "2.0.0", 705)];

        let mut reg = HashMap::new();
        reg.insert(
            RegistryInstall {
                component_type: ComponentType::PlasmaWidget,
                path: PathBuf::from("/tmp/test"),
            },
            111_u64,
        );
        let wid = HashMap::new();
        let lookup = IdLookup {
            widgets_id_table: &wid,
            registry_id_cache: &reg,
        };

        let result = check_component(&component, &store_entries, &lookup);
        assert!(matches!(result, ComponentCheckResult::Update(_)));
    }

    #[test]
    fn a_store_entry_of_another_type_is_never_evaluated_for_a_component() {
        let mut component = make_component("Shared", "Shared");
        component.component_type = ComponentType::IconTheme;
        let foreign = make_entry(500, "Shared", "2.0.0", 107);

        assert!(
            !matches!(
                evaluate_store_entry(&component, &foreign, resolved(500, IdSource::RegistryEntry)),
                ComponentCheckResult::Update(_)
            ),
            "a cursor theme entry was evaluated as an icon theme update"
        );

        let own = make_entry(501, "Shared", "2.0.0", 132);
        assert!(
            matches!(
                evaluate_store_entry(&component, &own, resolved(501, IdSource::RegistryEntry)),
                ComponentCheckResult::Update(_)
            ),
            "an icon theme entry was refused for an icon theme"
        );
    }

    #[test]
    fn a_wallpaper_whose_registry_entry_names_the_id_takes_any_entry_type() {
        let mut component = component(
            "ScanB Wallpaper",
            "ScanBWallpaper",
            ComponentType::Wallpaper,
            "1.0",
        );
        component.path = PathBuf::from("/tmp/ScanBWallpaper");
        let mut reg = HashMap::new();
        reg.insert(
            RegistryInstall {
                component_type: ComponentType::Wallpaper,
                path: crate::registry::normalize_path(&component.path),
            },
            900_289_u64,
        );
        let wid = HashMap::new();
        let lookup = IdLookup {
            widgets_id_table: &wid,
            registry_id_cache: &reg,
        };
        for type_id in [289_u16, 107] {
            let entry = make_entry(900_289, "Store Wallpaper", "2.0", type_id);
            match check_component(&component, std::slice::from_ref(&entry), &lookup) {
                ComponentCheckResult::Update(update) => {
                    assert_eq!(update.content_id, 900_289, "type {type_id}");
                }
                _ => panic!("a registry-named wallpaper refused a type-{type_id} entry"),
            }
        }
    }

    #[test]
    fn the_wallpaper_exemption_covers_no_other_type_or_source() {
        let refused =
            |component: &InstalledComponent, entries: &[StoreEntry], lookup: &IdLookup<'_>| {
                matches!(
                    check_component(component, entries, lookup),
                    ComponentCheckResult::TypeMismatch(_)
                )
            };
        let empty_table = HashMap::new();
        let empty_reg = HashMap::new();
        let no_lookup = IdLookup {
            widgets_id_table: &empty_table,
            registry_id_cache: &empty_reg,
        };

        let mut scheme = component(
            "ScanB Guard",
            "ScanBGuard.colors",
            ComponentType::ColorScheme,
            "1.0",
        );
        scheme.path = PathBuf::from("/tmp/ScanBGuard.colors");
        let mut reg = HashMap::new();
        reg.insert(
            RegistryInstall {
                component_type: ComponentType::ColorScheme,
                path: crate::registry::normalize_path(&scheme.path),
            },
            778_u64,
        );
        let lookup = IdLookup {
            widgets_id_table: &empty_table,
            registry_id_cache: &reg,
        };
        assert!(
            refused(
                &scheme,
                &[make_entry(778, "Store Other", "2.0", 289)],
                &lookup
            ),
            "another type with a wallpaper registry id took the entry"
        );

        let mut wall_table = HashMap::new();
        wall_table.insert("scanb_table_wp".to_string(), 779_u64);
        let lookup = IdLookup {
            widgets_id_table: &wall_table,
            registry_id_cache: &empty_reg,
        };
        let table_wp = component(
            "ScanB Table Wp",
            "scanb_table_wp",
            ComponentType::Wallpaper,
            "1.0",
        );
        assert!(
            refused(
                &table_wp,
                &[make_entry(779, "Store Other", "2.0", 289)],
                &lookup
            ),
            "a wallpaper resolved from the widgets-id table took a type-289 entry"
        );

        let name_wp = component(
            "ScanB By Name",
            "scanb_by_name",
            ComponentType::Wallpaper,
            "1.0",
        );
        assert!(
            matches!(
                evaluate_store_entry(
                    &name_wp,
                    &make_entry(780, "ScanB By Name", "2.0", 289),
                    resolved(780, IdSource::ByName)
                ),
                ComponentCheckResult::TypeMismatch(_)
            ),
            "a wallpaper with an id by name took a type-289 entry"
        );
        assert!(
            matches!(
                check_component(
                    &name_wp,
                    &[make_entry(780, "ScanB By Name", "2.0", 289)],
                    &no_lookup
                ),
                ComponentCheckResult::Unmatched(_)
            ),
            "a name match selected another type's entry"
        );
    }
}
