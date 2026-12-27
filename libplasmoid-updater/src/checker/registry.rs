// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::{HashMap, HashSet};

use crate::{
    Error,
    api::ApiClient,
    error::unavailable_line,
    types::{Diagnostic, InstalledComponent, StoreEntry, UpdateCheckResult},
};

use super::{IdLookup, evaluation, resolution};

/// Checks if any of the components from the widget-id registry table have updates available.
pub(crate) fn check_components(
    registry_components: &[InstalledComponent],
    client: &ApiClient,
    store_entries: &[StoreEntry],
    store_answered: bool,
    lookup: &IdLookup<'_>,
    system: bool,
    result: &mut UpdateCheckResult,
) -> crate::Result<()> {
    let resolutions: Vec<(&InstalledComponent, Option<resolution::ResolvedId>)> =
        registry_components
            .iter()
            .map(|c| (c, resolution::resolve_content_id(c, store_entries, lookup)))
            .collect();

    let resolved: Vec<(&InstalledComponent, resolution::ResolvedId)> = resolutions
        .iter()
        .filter_map(|(component, resolved)| (*resolved).map(|resolved| (*component, resolved)))
        .collect();

    // Reuse any entries already present in store_entries; fetch only the rest.
    let missing_ids: Vec<u64> = {
        let mut seen = HashSet::new();
        resolved
            .iter()
            .filter(|(_, resolved)| {
                resolution::find_store_entry(store_entries, resolved.id).is_none()
            })
            .filter(|(_, resolved)| seen.insert(resolved.id))
            .map(|(_, resolved)| resolved.id)
            .collect()
    };

    // A per-id lookup failure (a gone entry, a bad status, a timeout, a
    // dropped connection) degrades that component to a diagnostic below.
    // Only a lookup that could not connect to the store at all proves the
    // store unreachable, and only when the store answered no request (catalog
    // or per-id) and no store entry is available from anywhere else — then
    // the run fails. An empty catalog page is an answer, so a store that
    // reported zero entries has been reached and its lookups stay diagnostics.
    let mut fetched: HashMap<u64, StoreEntry> = HashMap::new();
    let mut connect_failures = 0usize;
    let mut last_connect_error: Option<Error> = None;
    for (id, detail) in missing_ids.iter().zip(client.fetch_details(&missing_ids)) {
        match detail.result {
            Ok(entry) => {
                fetched.insert(*id, entry);
            }
            Err(e) => {
                log::warn!(
                    target: "resolver",
                    "{}",
                    unavailable_line(&format!("store entry {id}"), &e)
                );
                if matches!(&e, Error::Network(err) if err.is_connect()) {
                    connect_failures += 1;
                    last_connect_error = Some(e);
                }
            }
        }
    }

    if let Some(err) = last_connect_error
        && connect_failures == missing_ids.len()
        && fetched.is_empty()
        && !store_answered
    {
        return Err(err);
    }

    for (component, resolved) in &resolved {
        let entry = resolution::find_store_entry(store_entries, resolved.id)
            .or_else(|| fetched.get(&resolved.id));

        match entry {
            Some(entry) => match evaluation::evaluate_store_entry(component, entry, *resolved) {
                evaluation::ComponentCheckResult::Update(update) => {
                    result.add_update(*update);
                }
                evaluation::ComponentCheckResult::NoMatchingDownload {
                    component,
                    diagnostic,
                } => {
                    result.add_no_matching_download(component, diagnostic);
                }
                evaluation::ComponentCheckResult::UpToDate => result.mark_current(component),
                evaluation::ComponentCheckResult::Unmatched(diagnostic) => {
                    if system {
                        result.skip_unmatched(component);
                    } else {
                        result.add_unresolved(diagnostic);
                    }
                }
                evaluation::ComponentCheckResult::TypeMismatch(diagnostic) => {
                    if system {
                        result.skip_unmatched(component);
                    } else {
                        result.add_check_failure(diagnostic);
                    }
                }
                evaluation::ComponentCheckResult::Unresolved(diagnostic) => {
                    result.add_check_failure(diagnostic);
                }
            },
            None => {
                evaluation::log_store_entry_unavailable(component, *resolved);
                let diagnostic = Diagnostic::new(
                    component.name.clone(),
                    component.path.clone(),
                    "failed to fetch store entry".to_string(),
                )
                .with_content_id(resolved.id);
                result.add_check_failure(diagnostic);
            }
        }
    }

    for (component, resolved) in &resolutions {
        if resolved.is_some() {
            continue;
        }
        evaluation::log_no_store_entry(component);
        // A system component no store entry matches is skipped, not failed: a
        // distro package the store never shipped must not fail `--system check`.
        if system {
            result.skip_unmatched(component);
            continue;
        }
        let diagnostic = Diagnostic::new(
            component.name.clone(),
            component.path.clone(),
            "could not match to kde store entry".to_string(),
        );
        result.add_unresolved(diagnostic);
    }

    Ok(())
}
