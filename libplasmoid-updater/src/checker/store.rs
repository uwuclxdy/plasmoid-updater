// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashSet;

use crate::{
    Result,
    api::ApiClient,
    error::unavailable_line,
    types::{ComponentType, InstalledComponent, StoreEntry},
};

use super::IdLookup;

/// The store entries a check could read, and whether the store answered any
/// request at all.
pub(crate) struct StoreFetch {
    pub(crate) entries: Vec<StoreEntry>,
    pub(crate) answered: bool,
}

pub(crate) fn partition_components(
    components: Vec<InstalledComponent>,
) -> (Vec<InstalledComponent>, Vec<InstalledComponent>) {
    components
        .into_iter()
        .partition(|c| c.component_type.registry_only())
}

/// Fetches the minimum set of store entries needed to evaluate `regular_components`,
/// ensuring each entry is retrieved at most once.
///
/// Strategy:
/// 1. Resolve content IDs from local data (registry cache + widgets-id table) — no network.
/// 2. Fetch catalog pages for every distinct component type present, regardless of
///    whether IDs are already known. A single catalog page covers ≤100 entries,
///    converting O(n) targeted fetches into O(distinct_types) catalog requests.
/// 3. For known IDs genuinely absent from the catalog, issue one targeted request per ID.
pub(crate) fn fetch_store_entries(
    client: &ApiClient,
    regular_components: &[InstalledComponent],
    lookup: &IdLookup,
) -> Result<StoreFetch> {
    if regular_components.is_empty() {
        return Ok(StoreFetch {
            entries: Vec::new(),
            answered: false,
        });
    }

    let known_ids: HashSet<u64> = regular_components
        .iter()
        .filter_map(|c| resolve_id_locally(c, lookup))
        .collect();

    // Always fetch catalog for all distinct component types — not just unresolved ones.
    // When all IDs are locally known, skipping this forces one targeted request per ID.
    let types = distinct_types(regular_components);
    let catalog = client.fetch_all(&types);
    let mut answered = catalog.answered;

    // Targeted fetch only for known IDs genuinely absent from the catalog
    // (e.g. old/unlisted components that no longer appear in recent pages).
    let listed_ids: HashSet<u64> = catalog.entries.iter().map(|e| e.id).collect();
    let missing_ids: Vec<u64> = known_ids
        .iter()
        .copied()
        .filter(|id| !listed_ids.contains(id))
        .collect();

    let mut entries = catalog.entries;
    for (id, detail) in missing_ids.iter().zip(client.fetch_details(&missing_ids)) {
        answered |= detail.answered;
        match detail.result {
            Ok(entry) => entries.push(entry),
            Err(error) => {
                log::warn!(
                    target: "api",
                    "{}",
                    unavailable_line(&format!("store entry {id}"), &error)
                );
            }
        }
    }

    if !answered && let Some(error) = catalog.error {
        return Err(error);
    }

    Ok(StoreFetch { entries, answered })
}

fn resolve_id_locally(component: &InstalledComponent, lookup: &IdLookup) -> Option<u64> {
    lookup.registry_id(component).or_else(|| {
        lookup
            .widgets_id_table
            .get(&component.directory_name)
            .copied()
    })
}

fn distinct_types(components: &[InstalledComponent]) -> Vec<ComponentType> {
    let mut seen = HashSet::new();
    components
        .iter()
        .map(|c| c.component_type)
        .filter(|t| seen.insert(*t))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::path::PathBuf;

    use super::*;
    use crate::api::ApiClient;
    use crate::config::Config;

    use crate::testutil::{ok, serve};

    fn component(
        name: &str,
        directory_name: &str,
        component_type: ComponentType,
        version: &str,
    ) -> InstalledComponent {
        InstalledComponent {
            name: name.to_string(),
            directory_name: directory_name.to_string(),
            version: version.to_string(),
            component_type,
            path: PathBuf::from("/usr/share/plasma/plasmoids").join(directory_name),
            is_system: false,
            release_date: String::new(),
        }
    }

    fn client(base: &str) -> ApiClient {
        ApiClient::new(&Config::new().with_api_url(base)).unwrap()
    }

    fn entry_xml(id: u64) -> String {
        format!(
            "<content><id>{id}</id><name>Item {id}</name><version>2.0</version>\
             <typeid>705</typeid><changed>2026-10-01</changed></content>"
        )
    }

    fn ocs(total: u32, content: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?>\n<ocs><meta><status>ok</status><statuscode>100</statuscode>\
             <message></message><totalitems>{total}</totalitems><itemsperpage>100</itemsperpage>\
             </meta><data>{content}</data></ocs>"
        )
    }

    fn is_catalog(target: &str) -> bool {
        target.starts_with("/ocs/v1/content/data?")
    }

    #[test]
    fn a_known_id_missing_from_the_catalog_is_fetched_by_id() {
        let (base, _requests) = serve(|target| {
            if is_catalog(target) {
                ok(ocs(0, ""))
            } else {
                ok(ocs(1, &entry_xml(9)))
            }
        });
        let mut widgets = HashMap::new();
        widgets.insert("org.test.widget".to_string(), 9);
        let registry = HashMap::new();
        let lookup = IdLookup {
            widgets_id_table: &widgets,
            registry_id_cache: &registry,
        };
        let component = component(
            "Widget",
            "org.test.widget",
            ComponentType::PlasmaWidget,
            "1.0",
        );

        let fetch =
            fetch_store_entries(&client(&base), std::slice::from_ref(&component), &lookup).unwrap();

        let ids: Vec<u64> = fetch.entries.iter().map(|entry| entry.id).collect();
        assert_eq!(ids, vec![9]);
        assert!(fetch.answered);
    }
}
