// SPDX-License-Identifier: GPL-3.0-or-later
//
// ID resolution approach based on Apdatifier (https://github.com/exequtic/apdatifier) - MIT License

use std::collections::HashMap;

use crate::types::{InstalledComponent, StoreEntry};
use crate::version::normalize_version;

use super::IdLookup;

pub(crate) struct DownloadInfo {
    pub(crate) url: String,
    pub(crate) checksum: Option<String>,
    pub(crate) size_kb: Option<u64>,
}

/// Where a resolved store id came from: what answered the component's lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IdSource {
    /// The KNewStuff registry entry for the component's own install.
    RegistryEntry,
    /// A store entry matching the component's name and type.
    ByName,
    /// The widgets-id table, keyed by the component's directory name.
    WidgetsIdTable,
}

impl IdSource {
    /// The words a `-vv` outcome line names this source by.
    pub(crate) const fn words(self) -> &'static str {
        match self {
            Self::RegistryEntry => "from its registry entry",
            Self::ByName => "by name",
            Self::WidgetsIdTable => "from the widgets-id table",
        }
    }
}

/// A store content id and the source that answered it. The wallpaper
/// exemption and the `-vv` outcome line both read this one answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedId {
    pub(crate) id: u64,
    pub(crate) source: IdSource,
}

/// Resolves the KDE Store content ID for an installed component, with the
/// source that answered it.
///
/// Uses a three-tier resolution strategy:
/// 1. KNewStuff registry lookup via pre-built cache (most reliable)
/// 2. Exact name match from store API results, only against entries of the
///    component's own type
/// 3. Fallback widgets-id table
///
/// `None` when no tier matches.
pub(crate) fn resolve_content_id(
    component: &InstalledComponent,
    store_entries: &[StoreEntry],
    lookup: &IdLookup<'_>,
) -> Option<ResolvedId> {
    if let Some(id) = lookup.registry_id(component) {
        return Some(ResolvedId {
            id,
            source: IdSource::RegistryEntry,
        });
    }

    resolve_by_name(component, store_entries)
        .map(|id| ResolvedId {
            id,
            source: IdSource::ByName,
        })
        .or_else(|| {
            resolve_by_table(component, lookup.widgets_id_table).map(|id| ResolvedId {
                id,
                source: IdSource::WidgetsIdTable,
            })
        })
}

fn resolve_by_name(component: &InstalledComponent, store_entries: &[StoreEntry]) -> Option<u64> {
    let matching: Vec<&StoreEntry> = store_entries
        .iter()
        .filter(|entry| {
            entry.name.eq_ignore_ascii_case(&component.name)
                && component.component_type.matches_type_id(entry.type_id)
        })
        .collect();

    match matching.as_slice() {
        [] => None,
        [entry] => Some(entry.id),
        several => Some(newest_entry(component, several).id),
    }
}

/// Picks the entry to treat as the installed one when several store entries
/// share the component's name and type. Entries uploaded by the component's
/// own author win; otherwise, and when that still leaves several, the latest
/// `<changed>` instant wins, an undated (or unparseable) entry ranks below
/// every dated one, and an equal instant falls to the higher content id.
fn newest_entry<'a>(
    component: &InstalledComponent,
    candidates: &[&'a StoreEntry],
) -> &'a StoreEntry {
    let by_author = entries_by_the_author(component, candidates);
    let pool = if by_author.is_empty() {
        candidates
    } else {
        by_author.as_slice()
    };
    let mut newest = pool[0];
    for &entry in &pool[1..] {
        if outranks(entry, newest) {
            newest = entry;
        }
    }
    newest
}

/// The `<changed>` value as an instant: `None` when it is empty or not a
/// timestamp with an offset.
fn changed_instant(entry: &StoreEntry) -> Option<jiff::Timestamp> {
    entry.changed_date.trim().parse().ok()
}

/// Whether `candidate` supersedes `incumbent` for the installed slot: a later
/// `<changed>` instant, any dated entry over an undated or unparseable one, and
/// a higher content id on equal instants (or when both are undated).
fn outranks(candidate: &StoreEntry, incumbent: &StoreEntry) -> bool {
    match (changed_instant(candidate), changed_instant(incumbent)) {
        (Some(candidate_at), Some(incumbent_at)) => {
            candidate_at > incumbent_at
                || (candidate_at == incumbent_at && candidate.id > incumbent.id)
        }
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => candidate.id > incumbent.id,
    }
}

/// The candidates uploaded by the component's own author, as named in its
/// metadata: empty when the metadata names no author or none matches.
fn entries_by_the_author<'a>(
    component: &InstalledComponent,
    candidates: &[&'a StoreEntry],
) -> Vec<&'a StoreEntry> {
    let Some(metadata) = super::discovery::read_metadata(&component.path, component.component_type)
    else {
        return Vec::new();
    };
    let authors = metadata.author_names();
    candidates
        .iter()
        .copied()
        .filter(|entry| {
            let uploader = entry.author.trim().to_lowercase();
            !uploader.is_empty() && authors.iter().any(|name| name.to_lowercase() == uploader)
        })
        .collect()
}

fn resolve_by_table(
    component: &InstalledComponent,
    widgets_id_table: &HashMap<String, u64>,
) -> Option<u64> {
    widgets_id_table.get(&component.directory_name).copied()
}

/// Returns true if the URL points to a detached signature file rather than an archive.
fn is_signature_file(url: &str) -> bool {
    url.ends_with(".asc") || url.ends_with(".sig")
}

/// The one download link this entry offers for `target_version`.
///
/// A link whose version matches exactly wins, then one whose version matches
/// once normalized. With no match, the store's only link is taken when it
/// carries no version at all; a lone link naming another version, and several
/// links none of which match, are no match — an older or unrelated archive is
/// never installed as the requested version.
pub(crate) fn select_download_with_info(
    entry: &StoreEntry,
    target_version: &str,
) -> Option<DownloadInfo> {
    let candidates: Vec<_> = entry
        .download_links
        .iter()
        .filter(|l| !is_signature_file(&l.url))
        .collect();

    let normalized_target = normalize_version(target_version);
    let link = candidates
        .iter()
        .copied()
        .find(|l| l.version == target_version)
        .or_else(|| {
            candidates
                .iter()
                .copied()
                .find(|l| normalize_version(&l.version) == normalized_target)
        })
        .or(match candidates.as_slice() {
            [only] if only.version.is_empty() => Some(*only),
            _ => None,
        })?;

    Some(DownloadInfo {
        url: link.url.clone(),
        checksum: link.checksum.clone(),
        size_kb: link.size_kb,
    })
}

pub(crate) fn find_store_entry(entries: &[StoreEntry], content_id: u64) -> Option<&StoreEntry> {
    entries.iter().find(|e| e.id == content_id)
}

/// Resolution by name alone, without registry or table lookups.
/// Used as a fallback when the primary resolved ID is absent from fetched data.
pub(crate) fn resolve_by_name_only(
    component: &InstalledComponent,
    store_entries: &[StoreEntry],
) -> Option<ResolvedId> {
    resolve_by_name(component, store_entries).map(|id| ResolvedId {
        id,
        source: IdSource::ByName,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ComponentType, InstalledComponent};
    use std::path::PathBuf;

    fn make_component(name: &str, dir_name: &str, ct: ComponentType) -> InstalledComponent {
        InstalledComponent {
            name: name.to_string(),
            directory_name: dir_name.to_string(),
            version: "1.0.0".to_string(),
            component_type: ct,
            path: PathBuf::from("/tmp/test"),
            is_system: false,
            release_date: String::new(),
        }
    }

    fn make_entry(id: u64, name: &str, type_id: u16) -> StoreEntry {
        make_entry_by(id, name, type_id, "", "")
    }

    fn make_entry_by(
        id: u64,
        name: &str,
        type_id: u16,
        changed_date: &str,
        author: &str,
    ) -> StoreEntry {
        StoreEntry {
            id,
            name: name.to_string(),
            author: author.to_string(),
            version: "2.0.0".to_string(),
            type_id,
            download_links: vec![],
            changed_date: changed_date.to_string(),
        }
    }

    fn empty_lookup() -> (HashMap<String, u64>, crate::registry::RegistryIdCache) {
        (HashMap::new(), HashMap::new())
    }

    #[test]
    fn name_match_requires_a_matching_type() {
        let component = make_component(
            "My Widget",
            "org.example.widget",
            ComponentType::PlasmaWidget,
        );
        let entries = vec![
            make_entry(999, "My Widget", 716),
            make_entry(998, "My Widget", 722),
            make_entry(997, "My Widget", 714),
        ];
        let (wid, reg) = empty_lookup();
        let lookup = IdLookup {
            widgets_id_table: &wid,
            registry_id_cache: &reg,
        };

        let result = resolve_content_id(&component, &entries, &lookup);
        assert_eq!(result, None);
    }

    fn component_with_metadata(authors: &str) -> (tempfile::TempDir, InstalledComponent) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("metadata.json"),
            format!("{{\"KPlugin\": {{\"Name\": \"Clock\", \"Authors\": [{authors}]}}}}"),
        )
        .unwrap();
        let mut component =
            make_component("Clock", "org.example.clock", ComponentType::PlasmaWidget);
        component.path = dir.path().to_path_buf();
        (dir, component)
    }

    fn resolve_with(component: &InstalledComponent, entries: &[StoreEntry]) -> Option<ResolvedId> {
        let (wid, reg) = empty_lookup();
        let lookup = IdLookup {
            widgets_id_table: &wid,
            registry_id_cache: &reg,
        };
        resolve_content_id(component, entries, &lookup)
    }

    fn by_name(id: u64) -> ResolvedId {
        ResolvedId {
            id,
            source: IdSource::ByName,
        }
    }

    #[test]
    fn same_named_entries_resolve_to_the_latest_changed() {
        let component = make_component("Clock", "org.example.clock", ComponentType::PlasmaWidget);
        let newest = make_entry_by(100, "Clock", 708, "2026-10-01T00:00:00+00:00", "");
        let older = make_entry_by(200, "Clock", 709, "2026-09-01T00:00:00+00:00", "");

        assert_eq!(
            resolve_with(&component, &[older.clone(), newest.clone()]),
            Some(by_name(100))
        );
        assert_eq!(
            resolve_with(&component, &[newest, older]),
            Some(by_name(100))
        );
    }

    #[test]
    fn the_installed_author_narrows_same_named_entries() {
        let (_dir, component) = component_with_metadata(
            "{\"Email\": \"oursbleu18@gmail.com\", \"Name\": \" Elwynn18 \"}",
        );
        let own_uploader =
            make_entry_by(100, "Clock", 709, "2026-09-01T00:00:00+00:00", "elwynn18");
        let other_uploader =
            make_entry_by(300, "Clock", 708, "2026-10-01T00:00:00+00:00", "someone");

        assert_eq!(
            resolve_with(&component, &[other_uploader.clone(), own_uploader.clone()]),
            Some(by_name(100))
        );
        assert_eq!(
            resolve_with(&component, &[own_uploader, other_uploader]),
            Some(by_name(100))
        );
    }

    /// An SDDM theme's author comes from its trimmed `[SddmGreeterTheme]`
    /// `Author` value, never from a `metadata.json` beside it, and narrows
    /// several same-named type-101 store entries.
    #[test]
    fn an_sddm_theme_author_from_its_section_narrows_same_named_store_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("metadata.desktop"),
            "[SddmGreeterTheme]\nName=QTStep \nVersion=0.1\nAuthor= l4k1 \r\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("metadata.json"),
            r#"{"KPlugin": {"Name": "QTStep", "Authors": [{"Name": "json-author"}]}}"#,
        )
        .unwrap();
        let mut component = make_component("QTStep", "QTStep", ComponentType::SddmTheme);
        component.path = dir.path().to_path_buf();
        let own_uploader = make_entry_by(100, "QTStep", 101, "2026-09-01T00:00:00+00:00", "l4k1");
        let other_uploader =
            make_entry_by(300, "QTStep", 101, "2026-10-01T00:00:00+00:00", "someone");

        assert_eq!(
            resolve_with(&component, &[other_uploader.clone(), own_uploader.clone()]),
            Some(by_name(100))
        );
        assert_eq!(
            resolve_with(&component, &[own_uploader, other_uploader]),
            Some(by_name(100))
        );
    }

    fn entry_with_links(version: &str, links: &[(&str, &str)]) -> StoreEntry {
        StoreEntry {
            id: 1,
            name: "Test".to_string(),
            author: String::new(),
            version: version.to_string(),
            type_id: 705,
            download_links: links
                .iter()
                .map(|(url, version)| crate::types::DownloadLink {
                    url: (*url).to_string(),
                    version: (*version).to_string(),
                    checksum: None,
                    size_kb: None,
                })
                .collect(),
            changed_date: String::new(),
        }
    }

    #[test]
    fn a_lone_link_carrying_an_older_version_is_no_match() {
        let entry = entry_with_links("1.1.3", &[("https://example.com/a.tar.gz", "1.1.2")]);

        assert!(select_download_with_info(&entry, "1.1.3").is_none());
    }

    #[test]
    fn a_lone_unversioned_link_beside_a_signature_is_installed() {
        let entry = entry_with_links(
            "1.1.3",
            &[
                ("https://example.com/a.tar.gz", ""),
                ("https://example.com/a.tar.gz.sig", ""),
            ],
        );

        let info = select_download_with_info(&entry, "1.1.3").unwrap();
        assert_eq!(info.url, "https://example.com/a.tar.gz");
    }

    #[test]
    fn download_link_exact_match_preferred() {
        use crate::types::DownloadLink;

        let entry = StoreEntry {
            id: 1,
            name: "Test".to_string(),
            author: String::new(),
            version: "2.0.0".to_string(),
            type_id: 705,
            download_links: vec![
                DownloadLink {
                    url: "https://example.com/a.tar.gz".to_string(),
                    version: "2.0.0".to_string(),
                    checksum: None,
                    size_kb: None,
                },
                DownloadLink {
                    url: "https://example.com/b.tar.gz".to_string(),
                    version: "2.0.0".to_string(),
                    checksum: None,
                    size_kb: None,
                },
            ],
            changed_date: String::new(),
        };

        let result = select_download_with_info(&entry, "2.0.0");
        assert!(result.is_some());
        assert_eq!(result.unwrap().url, "https://example.com/a.tar.gz");
    }

    #[test]
    fn registry_cache_takes_priority_over_name() {
        let component = make_component(
            "My Widget",
            "org.example.widget",
            ComponentType::PlasmaWidget,
        );
        let entries = vec![make_entry(200, "My Widget", 705)];
        let wid = HashMap::new();
        let mut reg = HashMap::new();
        reg.insert(
            crate::registry::RegistryInstall {
                component_type: ComponentType::PlasmaWidget,
                path: component.path.clone(),
            },
            100,
        );
        let lookup = IdLookup {
            widgets_id_table: &wid,
            registry_id_cache: &reg,
        };

        let result = resolve_content_id(&component, &entries, &lookup);
        assert_eq!(
            result,
            Some(ResolvedId {
                id: 100,
                source: IdSource::RegistryEntry,
            })
        );
    }

    #[test]
    fn a_registry_id_answers_only_for_its_own_type_and_install_root() {
        let mut component = make_component("Breeze", "Breeze", ComponentType::IconTheme);
        component.path = PathBuf::from("/home/u/.local/share/icons/Breeze");
        let mut reg = HashMap::new();
        reg.insert(
            crate::registry::RegistryInstall {
                component_type: ComponentType::CursorTheme,
                path: PathBuf::from("/home/u/.icons/Breeze"),
            },
            107,
        );
        reg.insert(
            crate::registry::RegistryInstall {
                component_type: ComponentType::IconTheme,
                path: PathBuf::from("/home/u/.icons/Breeze"),
            },
            108,
        );
        let wid = HashMap::new();
        {
            let lookup = IdLookup {
                widgets_id_table: &wid,
                registry_id_cache: &reg,
            };
            assert_eq!(
                resolve_content_id(&component, &[], &lookup),
                None,
                "an id for another type or another install root answered"
            );
        }

        reg.insert(
            crate::registry::RegistryInstall {
                component_type: ComponentType::IconTheme,
                path: component.path.clone(),
            },
            132,
        );
        let lookup = IdLookup {
            widgets_id_table: &wid,
            registry_id_cache: &reg,
        };
        assert_eq!(
            resolve_content_id(&component, &[], &lookup),
            Some(ResolvedId {
                id: 132,
                source: IdSource::RegistryEntry,
            })
        );
    }

    #[test]
    fn download_link_returns_none_if_only_signature() {
        use crate::types::DownloadLink;
        let entry = StoreEntry {
            id: 1,
            name: "Test".to_string(),
            author: String::new(),
            version: "1.0.0".to_string(),
            type_id: 705,
            download_links: vec![DownloadLink {
                url: "https://example.com/pkg.tar.gz.asc".to_string(),
                version: "1.0.0".to_string(),
                checksum: None,
                size_kb: None,
            }],
            changed_date: String::new(),
        };
        let result = select_download_with_info(&entry, "1.0.0");
        assert!(result.is_none());
    }
}
