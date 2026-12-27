// SPDX-License-Identifier: GPL-3.0-or-later
//
// KNewStuff registry format based on KDE Discover (https://invent.kde.org/plasma/discover) -
// GPL-2.0-only OR GPL-3.0-only OR LicenseRef-KDE-Accepted-GPL

mod manager;
mod utils;
mod xml;

pub(crate) use manager::{RegistryEntry, RegistryManager};
pub(crate) use utils::{extract_date_from_iso, normalize_path};

use std::{
    collections::{HashMap, HashSet, hash_map},
    fmt, fs,
    io::Write as _,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

use crate::{
    Error, Result,
    installer::{ComponentFailure, privilege},
    paths::Trust,
    types::{AvailableUpdate, ComponentType, InstalledComponent},
};

/// Scans registry files to discover installed components.
/// Used for types that don't have metadata files.
///
/// With `system`, only the root-owned registries under the system data
/// directories are read, so a user-writable KNewStuff registry never names a
/// system install target.
pub(crate) fn scan_registry_components(
    component_type: ComponentType,
    system: bool,
) -> Result<Vec<InstalledComponent>> {
    if system {
        return scan_system_components(component_type, crate::paths::system_data_dirs(system));
    }

    let Some(manager) = RegistryManager::for_component_type(component_type) else {
        return Ok(Vec::new());
    };

    Ok(user_components(
        component_type,
        manager.read_entries()?,
        &crate::paths::user_data_roots(),
    ))
}

/// Turns user-registry entries into components.
///
/// The user's KNewStuff registry is writable by anything running as the user,
/// so an entry whose install path lies outside the user's data directories
/// (or dodges them with `..`) is dropped: it would otherwise name a write
/// target the user does not own. An entry whose path is no direct child of
/// one of the type's user install folders is dropped too. Two entries naming
/// one install are one component, the first entry's: the registry writer
/// rewrites that entry and drops the rest.
fn user_components(
    component_type: ComponentType,
    entries: Vec<RegistryEntry>,
    roots: &[PathBuf],
) -> Vec<InstalledComponent> {
    user_components_in(
        component_type,
        entries,
        &utils::InstallDirs::user(component_type, roots),
    )
}

/// [`user_components`] against the install folders `install_dirs` gives the
/// run's mode, so a test builds every directory it compares against from the
/// values it sets.
fn user_components_in(
    component_type: ComponentType,
    entries: Vec<RegistryEntry>,
    install_dirs: &utils::InstallDirs,
) -> Vec<InstalledComponent> {
    let mut seen = HashSet::new();
    entries
        .into_iter()
        .filter_map(|entry| {
            let (path, directory_name) = match admit(&entry.installed_path, install_dirs) {
                Ok(admitted) => admitted,
                #[expect(
                    clippy::unnecessary_debug_formatting,
                    reason = "the path is the registry's text, quoted as data"
                )]
                Err(Refused::Outside(path)) => {
                    log::warn!(
                        target: "registry",
                        "ignoring {component_type} entry {:?}: {path:?} is outside the user data directories",
                        entry.name,
                    );
                    return None;
                }
                #[expect(
                    clippy::unnecessary_debug_formatting,
                    reason = "the path is the registry's text, quoted as data"
                )]
                Err(Refused::TopLevel(path)) => {
                    log::warn!(
                        target: "registry",
                        "ignoring {component_type} entry {:?}: {path:?} names a top-level folder, not one component",
                        entry.name,
                    );
                    return None;
                }
                #[expect(
                    clippy::unnecessary_debug_formatting,
                    reason = "the path is the registry's text, quoted as data"
                )]
                Err(Refused::NotChild(path)) => {
                    log::warn!(
                        target: "registry",
                        "ignoring {component_type} entry {:?}: {path:?} is not directly inside any {component_type} install folder",
                        entry.name,
                    );
                    return None;
                }
                Err(Refused::Sibling) => {
                    log::warn!(
                        target: "registry",
                        "ignoring {component_type} entry {:?}: its path names an installer sibling",
                        entry.name,
                    );
                    return None;
                }
                Err(Refused::Nameless) => return None,
            };
            if !seen.insert(utils::normalize_path(&path)) {
                return None;
            }
            Some(InstalledComponent {
                name: entry.name,
                directory_name,
                version: entry.version,
                component_type,
                path,
                is_system: false,
                release_date: entry.release_date,
            })
        })
        .collect()
}

/// Why a registry entry's install path names no component a run may touch.
enum Refused {
    /// The path lies in none of the run's data directories and is no folder
    /// above one, a root or an install folder, or it dodges them with `..`.
    Outside(PathBuf),
    /// The path is a run root, a data directory, an install folder of any
    /// type or a folder above one, which holds components and is never one,
    /// so an update must not back it up or replace it.
    TopLevel(PathBuf),
    /// The path lies in a data directory but is no direct child of one of its
    /// type's install folders, so it names no component an update could
    /// replace.
    NotChild(PathBuf),
    /// The path names one of the installer's hidden siblings, which carry the
    /// component's own metadata and name.
    Sibling,
    /// The path has no file name to call the component by.
    Nameless,
}

/// The component path and directory name a registry entry's `installedfile`
/// names, resolved against its type's `install_dirs`, when it is one a run may
/// touch: under one of the run's roots, one component of the type (a direct
/// child of one of its install folders), and not an installer sibling.
fn admit(
    installed: &Path,
    install_dirs: &utils::InstallDirs,
) -> std::result::Result<(PathBuf, String), Refused> {
    let path = install_dirs.resolve(installed);
    if !(is_contained(&path, install_dirs.roots()) && install_dirs.holds(&path)) {
        return Err(if climbs(&path) || !path.is_absolute() {
            Refused::Outside(path)
        } else if install_dirs.is_top_level(&path) {
            Refused::TopLevel(path)
        } else if install_dirs.in_data(&path) {
            Refused::NotChild(path)
        } else {
            Refused::Outside(path)
        });
    }
    let directory_name = utils::extract_directory_name(&path).ok_or(Refused::Nameless)?;
    if crate::installer::is_installer_sibling(&directory_name) {
        return Err(Refused::Sibling);
    }
    Ok((path, directory_name))
}

/// What the KNewStuff registries a run reads say about where its components
/// sit.
pub(crate) struct Registered {
    /// The install path every entry of a registry that could be read names
    /// below one of the run's roots, a component's or not.
    pub(crate) paths: Vec<PathBuf>,
    /// The registry sources that are there but could not be read or looked
    /// at: the components they name are unknown.
    pub(crate) unread: Vec<UnreadRegistry>,
}

/// A KNewStuff registry source a run could not read or look at.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum UnreadRegistry {
    /// A `knewstuff3` directory whose registries a run could not all read or
    /// look at, however many types it holds.
    Directory {
        /// The directory.
        dir: PathBuf,
        /// Why it could not be read, as the line names it.
        why: String,
    },
    /// One registry file that could not be read or looked at.
    File {
        /// The file.
        path: PathBuf,
        /// Why it could not be read, as the line names it.
        error: String,
    },
}

/// The install every entry of the KNewStuff registries this run reads names,
/// resolved the way discovery resolves a registry-only component, kept
/// whether or not discovery reads it as a component: a user run reads the
/// user's registries and keeps paths below the user's roots, a `--system` run
/// reads the trusted system registries and keeps paths below the system data
/// directories trusted now, plus every registry that is there but could not
/// be read or looked at. It logs nothing of its own: discovery reports the
/// entries it refuses, the trust check reports a path it cannot decide, and
/// the caller decides what an unread registry means.
pub(crate) fn registered_paths(system: bool) -> Registered {
    let files: Vec<&'static str> = ComponentType::all()
        .iter()
        .filter_map(|component_type| component_type.registry_file())
        .collect();
    if system {
        return system_registered(
            crate::paths::system_data_candidates(system),
            &files,
            crate::paths::system_path_trust,
        );
    }
    user_registered(
        &crate::paths::knewstuff_dir(),
        &files,
        &crate::paths::user_data_roots(),
    )
}

/// Why a run cannot search `dir`, when it cannot: a run opens the registries
/// it knows by name, so a directory without the search bit hides every
/// registry in it, whoever can list it.
fn unsearchable(dir: &Path) -> Option<std::io::Error> {
    fs::symlink_metadata(dir.join("."))
        .err()
        .filter(|error| crate::paths::absence(error).is_none())
}

/// [`registered_paths`] for a user run: the registries under `knewstuff`, which
/// itself may not be searchable. The registries are opened by name, so what
/// decides is whether the directory lets a run reach a file in it, not whether
/// it can be listed: one that cannot be searched hides every registry in it and
/// is one unread source, reported once for the directory, never once per type;
/// under one that can, each registry answers for itself.
fn user_registered(knewstuff: &Path, files: &[&str], roots: &[PathBuf]) -> Registered {
    let registries: Vec<PathBuf> = files.iter().map(|file| knewstuff.join(file)).collect();
    let mut registered = registered_in(&registries, roots, utils::InstallDirs::user);
    if let Some(error) = unsearchable(knewstuff)
        && !registered.unread.is_empty()
    {
        registered.unread = vec![UnreadRegistry::Directory {
            dir: knewstuff.to_path_buf(),
            why: error.to_string(),
        }];
    }
    registered
}

/// Why a trust check could not decide a root, as the record scan's directory
/// line prints it inside that line's own parentheses: `cannot check
/// "<component>": <error>`.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the failing component is quoted as data, as the record-scan line prints it"
)]
fn unread_root_reason(component: &Path, error: &std::io::Error) -> String {
    format!("cannot check {component:?}: {error}")
}

/// [`registered_paths`] for a `--system` run, each candidate root judged by
/// `trust` at this call: a trusted root's registries are read, a refused or
/// absent root is no source, and a root whose trust cannot be decided is an
/// unread source, since a registry under it may name a component a record sits
/// beside.
pub(crate) fn system_registered(
    candidates: &[PathBuf],
    files: &[&str],
    trust: fn(&Path) -> Trust,
) -> Registered {
    let mut roots = Vec::new();
    let mut undecided = Vec::new();
    for root in candidates {
        match trust(root) {
            Trust::Trusted => roots.push(root.clone()),
            Trust::Refused => {}
            Trust::Unreadable { component, error } => {
                undecided.push(UnreadRegistry::Directory {
                    dir: root.join("knewstuff3"),
                    why: unread_root_reason(&component, &error),
                });
            }
        }
    }
    let (registries, mut unread) = system_registries(&roots, files, trust);
    let mut registered = registered_in(&registries, &roots, utils::InstallDirs::system);
    registered.unread.append(&mut undecided);
    registered.unread.append(&mut unread);
    registered
}

/// Splits the candidate system registries under `roots` into those the run may
/// read and those whose trust the check could not decide: a record may sit
/// beside a component a registry the run could not look at names, so such a
/// registry is reported as unread. A refused candidate is neither: the run
/// never reads an untrusted registry's components. An unreadable directory
/// hides every registry in it, so it draws one entry, not one per type, and so
/// does a trusted one the run cannot search: no registry in it is offered to
/// the trust check either.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the failing component is quoted as data, as the trust warning prints it"
)]
fn system_registries(
    roots: &[PathBuf],
    files: &[&str],
    trust: fn(&Path) -> Trust,
) -> (Vec<PathBuf>, Vec<UnreadRegistry>) {
    let mut registries = Vec::new();
    let mut unread = Vec::new();
    for root in roots {
        let dir = root.join("knewstuff3");
        match trust(&dir) {
            Trust::Refused => continue,
            Trust::Unreadable { component, error } => {
                unread.push(UnreadRegistry::Directory {
                    dir,
                    why: unread_root_reason(&component, &error),
                });
                continue;
            }
            Trust::Trusted => {}
        }
        if let Some(error) = unsearchable(&dir)
            && !files.is_empty()
        {
            unread.push(UnreadRegistry::Directory {
                dir,
                why: error.to_string(),
            });
            continue;
        }
        for file in files {
            let registry = dir.join(file);
            match trust(&registry) {
                Trust::Trusted => registries.push(registry),
                Trust::Refused => {}
                Trust::Unreadable { component, error } => {
                    unread.push(UnreadRegistry::File {
                        path: registry,
                        error: format!("{component:?}: {error}"),
                    });
                }
            }
        }
    }
    (registries, unread)
}

/// [`registered_paths`] over `registries`, keeping the install each entry
/// names below `roots`, judged against the install folders `install_dirs`
/// gives the run's mode. A registry [`crate::paths::absence`] proves absent
/// names nothing; any other failure to read or parse one leaves what it names
/// unknown.
fn registered_in(
    registries: &[PathBuf],
    roots: &[PathBuf],
    install_dirs: fn(ComponentType, &[PathBuf]) -> utils::InstallDirs,
) -> Registered {
    let mut paths = Vec::new();
    let mut unread = Vec::new();
    for registry in registries {
        let install_dirs = registry_type(registry)
            .map(|component_type| install_dirs(component_type, roots))
            .unwrap_or_default();
        match read_registry(registry) {
            Ok(entries) => {
                for entry in entries {
                    let Some(neighbour) = record_neighbour(&entry.installed_path, &install_dirs)
                    else {
                        continue;
                    };
                    paths.push(neighbour);
                }
            }
            Err(Error::Io { source, .. }) if crate::paths::absence(&source).is_some() => {}
            Err(error) => unread.push(UnreadRegistry::File {
                path: registry.clone(),
                error: unread_file_reason(registry, error),
            }),
        }
    }
    Registered { paths, unread }
}

/// Why `registry` could not be read, as the record scan's file line prints it
/// inside that line's own parentheses: the error's words, naming the file in
/// its debug form.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the registry path is quoted as data: Display prints a newline in it raw"
)]
fn unread_file_reason(registry: &Path, error: Error) -> String {
    name_parse_error(error, format_args!("{registry:?}")).quoted()
}

/// The component type whose registry `registry` is, by its file name.
fn registry_type(registry: &Path) -> Option<ComponentType> {
    let file = registry.file_name()?;
    ComponentType::all().iter().copied().find(|component_type| {
        component_type
            .registry_file()
            .is_some_and(|name| file == name)
    })
}

/// Returns whether `path` may be an install target: a plain absolute path
/// under one of `roots`, with no `..` component to escape it.
fn is_contained(path: &Path, roots: &[PathBuf]) -> bool {
    !climbs(path) && roots.iter().any(|root| path.starts_with(root))
}

/// Whether `path` holds a `..` step, which can lead out of any directory it
/// seems to sit in.
fn climbs(path: &Path) -> bool {
    path.components()
        .any(|component| matches!(component, std::path::Component::ParentDir))
}

/// The path a record of a registry entry's install would sit beside: the
/// install its `installedfile` names, when that lies below one of the run's
/// roots, component or not. A record an earlier run left beside an install
/// this run no longer reads as a component is still found and repaired.
///
/// A path that resolves to a run root keeps the path an earlier release read
/// as the component: that release dropped one metadata segment and read the
/// result as the component, so its record sits beside that result; for a bare
/// root entry or one metadata segment that result is the root itself, in the
/// root's parent directory.
fn record_neighbour(installed: &Path, install_dirs: &utils::InstallDirs) -> Option<PathBuf> {
    let path = install_dirs.named_install(installed);
    if climbs(&path) {
        return None;
    }
    let at_root = install_dirs
        .roots()
        .iter()
        .any(|root| utils::normalize_path(&path) == *root);
    let neighbour = if at_root {
        match installed.file_name() {
            Some(name) if utils::is_metadata_name(name) => {
                utils::normalize_path(installed.parent()?)
            }
            _ => path,
        }
    } else {
        path
    };
    (!climbs(&neighbour)
        && install_dirs
            .roots()
            .iter()
            .any(|root| neighbour.starts_with(root)))
    .then_some(neighbour)
}

/// Discovers system-wide components of a registry-only type.
///
/// The root-owned system KNewStuff registry is the source: each entry names the
/// install target and records the version and release date. An entry whose
/// `installedfile` leaves the system data directories is dropped, so no
/// registry entry can point a system write elsewhere. Walking the directories
/// instead would list distro packages the store never shipped, which no store
/// entry can update.
fn scan_system_components(
    component_type: ComponentType,
    roots: &[PathBuf],
) -> Result<Vec<InstalledComponent>> {
    scan_system_components_trusting(component_type, roots, crate::paths::is_trusted_system_path)
}

/// `trusted` decides which roots, `knewstuff3` directories and registry files
/// the scan may read: a root, its registry directory and the registry file must
/// each be trusted, so a registry anything running as the user can rewrite
/// never names a write target that needs root.
fn scan_system_components_trusting(
    component_type: ComponentType,
    roots: &[PathBuf],
    trusted: fn(&Path) -> bool,
) -> Result<Vec<InstalledComponent>> {
    let Some(registry_file) = component_type.registry_file() else {
        return Ok(Vec::new());
    };

    let trusted_roots: Vec<PathBuf> = roots
        .iter()
        .filter(|root| trusted(root))
        .map(|root| utils::normalize_path(root))
        .collect();
    let install_dirs = utils::InstallDirs::system(component_type, &trusted_roots);
    let mut components = Vec::new();
    let mut seen = HashSet::new();

    for registry in trusted_registries(&trusted_roots, registry_file, trusted) {
        for entry in read_registry_file(&registry)? {
            let (path, directory_name) = match admit(&entry.installed_path, &install_dirs) {
                Ok(admitted) => admitted,
                #[expect(
                    clippy::unnecessary_debug_formatting,
                    reason = "the path is the registry's text, quoted as data"
                )]
                Err(Refused::Outside(path)) => {
                    log::warn!(
                        target: "registry",
                        "ignoring {component_type} system entry {:?}: {path:?} is outside the system data directories",
                        entry.name,
                    );
                    continue;
                }
                #[expect(
                    clippy::unnecessary_debug_formatting,
                    reason = "the path is the registry's text, quoted as data"
                )]
                Err(Refused::TopLevel(path)) => {
                    log::warn!(
                        target: "registry",
                        "ignoring {component_type} system entry {:?}: {path:?} names a top-level folder, not one component",
                        entry.name,
                    );
                    continue;
                }
                #[expect(
                    clippy::unnecessary_debug_formatting,
                    reason = "the path is the registry's text, quoted as data"
                )]
                Err(Refused::NotChild(path)) => {
                    log::warn!(
                        target: "registry",
                        "ignoring {component_type} system entry {:?}: {path:?} is not directly inside any {component_type} install folder",
                        entry.name,
                    );
                    continue;
                }
                Err(Refused::Sibling) => {
                    log::warn!(
                        target: "registry",
                        "ignoring {component_type} system entry {:?}: its path names an installer sibling",
                        entry.name,
                    );
                    continue;
                }
                Err(Refused::Nameless) => continue,
            };
            if !seen.insert(directory_name.clone()) {
                continue;
            }
            components.push(InstalledComponent {
                name: entry.name,
                directory_name,
                version: entry.version,
                component_type,
                path,
                is_system: true,
                release_date: entry.release_date,
            });
        }
    }

    Ok(components)
}

/// Returns each trusted root's registry file for `registry_file`, in root
/// order, keeping only the ones whose `knewstuff3` directory is trusted and
/// searchable and whose file is trusted too. A path that fails the check is
/// named in a warning by `trusted` the first time it is refused; a directory
/// this run cannot search is skipped before its files are probed, so it draws
/// [`warn_left_out`]'s one line and nothing in it a per-file warning.
fn trusted_registries(
    roots: &[PathBuf],
    registry_file: &str,
    trusted: fn(&Path) -> bool,
) -> Vec<PathBuf> {
    roots
        .iter()
        .filter_map(|root| {
            let dir = root.join("knewstuff3");
            if !trusted(&dir) {
                return None;
            }
            if let Some(error) = unsearchable(&dir) {
                warn_left_out(&dir, &error.to_string(), MetBy::Discovery);
                return None;
            }
            let registry = dir.join(registry_file);
            trusted(&registry).then_some(registry)
        })
        .collect()
}

/// Which reader met a `--system` `knewstuff3` directory the run cannot read,
/// ordered by how much its line says: a record scan's line holds discovery's.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum MetBy {
    /// Discovery: the components only that directory's registries list are
    /// left out.
    Discovery,
    /// The install-record scan: the records beside those components may go
    /// unseen too.
    RecordScan,
}

/// The `--system` `knewstuff3` directories this process has named as left out,
/// each with the reader whose line named it.
static LEFT_OUT: LazyLock<Mutex<HashMap<PathBuf, MetBy>>> = LazyLock::new(Mutex::default);

/// Warns that the registries in the `--system` `knewstuff3` directory `dir`
/// cannot be read for the reason `why`, once per process for the directory:
/// every component type and several library calls of one run ask about it. A
/// record scan runs before its call's discovery, so its longer line is the one
/// such a run prints; one that follows a call without a scan still warns,
/// because nothing has said yet that old backups stay.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the registry directory is quoted as data: Display prints a newline in it raw"
)]
pub(crate) fn warn_left_out(dir: &Path, why: &str, met_by: MetBy) {
    {
        let mut left_out = LEFT_OUT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let dir = utils::normalize_path(dir);
        if left_out.get(&dir).is_some_and(|named| *named >= met_by) {
            return;
        }
        left_out.insert(dir, met_by);
    }
    let (target, records) = match met_by {
        MetBy::Discovery => ("registry", ""),
        MetBy::RecordScan => (
            "record",
            ", and install records beside them may be skipped, so this run deletes no old backup",
        ),
    };
    log::warn!(
        target: target,
        "cannot read the KNewStuff registries in {dir:?} ({why}); components only they list are left out of this run{records}"
    );
}

/// Reads a registry file's entries, naming the file when its XML does not parse.
fn read_registry_file(path: &Path) -> Result<Vec<RegistryEntry>> {
    read_registry(path).map_err(|error| name_parse_error(error, format_args!("{}", path.display())))
}

/// Reads a registry file's entries; a parse error names no file, so the caller
/// that reports it does.
fn read_registry(path: &Path) -> Result<Vec<RegistryEntry>> {
    let content = fs::read_to_string(path).map_err(|e| Error::Io {
        path: path.to_path_buf(),
        source: e,
    })?;
    xml::parse_registry_entries(&content)
}

/// `error`, its detail opening with `file` when it is a parse error; any other
/// error names its file already.
fn name_parse_error(error: Error, file: fmt::Arguments<'_>) -> Error {
    match error {
        Error::Parse { what, detail } => Error::Parse {
            what,
            detail: format!("{file}: {detail}"),
        },
        other => other,
    }
}

/// Loads registry entries into a map keyed by directory name.
/// Used to look up the type and release date of installed components.
///
/// A `--system` run reads only the trusted system registries: the user's
/// registry is writable by anything running as the user, so an entry in it must
/// not decide the type or release date of a system component either.
///
/// Of the entries answering to one name, the first naming a component in the
/// folder discovery scans for this type wins; any other, such as the old path
/// of a moved data directory or a same-named component under another system
/// root, answers only where none does. The updater records its update in the
/// scanned component's own entry, so another entry's old date would otherwise
/// offer the installed version again on every run.
pub(crate) fn load_registry_map(
    component_type: ComponentType,
    system: bool,
) -> Result<HashMap<String, RegistryEntry>> {
    load_registry_map_trusting(
        component_type,
        system,
        &crate::paths::knewstuff_dir(),
        crate::paths::system_data_dirs(system),
        crate::paths::is_trusted_system_path,
    )
}

/// `user_knewstuff`, `system_roots` and `trusted` decide the source: the user's
/// KNewStuff directory on a user run, a trusted registry under a trusted root
/// (its `knewstuff3` directory and file passing too) on a `--system` run.
fn load_registry_map_trusting(
    component_type: ComponentType,
    system: bool,
    user_knewstuff: &Path,
    system_roots: &[PathBuf],
    trusted: fn(&Path) -> bool,
) -> Result<HashMap<String, RegistryEntry>> {
    let Some(registry_file) = component_type.registry_file() else {
        return Ok(HashMap::new());
    };

    let (registries, install_dirs) = if system {
        let trusted_roots: Vec<PathBuf> = system_roots
            .iter()
            .filter(|root| trusted(root))
            .cloned()
            .collect();
        (
            trusted_registries(&trusted_roots, registry_file, trusted),
            utils::InstallDirs::system(component_type, &trusted_roots),
        )
    } else {
        (
            vec![user_knewstuff.join(registry_file)],
            mode_install_dirs(component_type, false, system_roots),
        )
    };

    let scanned = utils::normalize_path(&if system {
        component_type.system_path()
    } else {
        component_type.user_path()
    });
    let mut map: HashMap<String, (bool, RegistryEntry)> = HashMap::new();
    for path in registries {
        let exists = path.try_exists().map_err(|e| Error::Io {
            path: path.clone(),
            source: e,
        })?;
        if !exists {
            continue;
        }
        for entry in read_registry_file(&path)? {
            let Some(directory_name) = utils::lookup_name(&entry.installed_path, &install_dirs)
            else {
                continue;
            };
            let own = !climbs(&entry.installed_path)
                && install_key(component_type, &entry.installed_path, &install_dirs)
                    .path
                    .parent()
                    == Some(scanned.as_path());
            match map.entry(directory_name) {
                hash_map::Entry::Vacant(slot) => {
                    slot.insert((own, entry));
                }
                hash_map::Entry::Occupied(mut slot) if own && !slot.get().0 => {
                    slot.insert((own, entry));
                }
                hash_map::Entry::Occupied(_) => {}
            }
        }
    }
    Ok(map
        .into_iter()
        .map(|(name, (_, entry))| (name, entry))
        .collect())
}

/// Where `component_type`'s components sit for a run of this mode: under the
/// user's data directories for a user run, under `system_roots` for a
/// `--system` one.
fn mode_install_dirs(
    component_type: ComponentType,
    system: bool,
    system_roots: &[PathBuf],
) -> utils::InstallDirs {
    if system {
        utils::InstallDirs::system(component_type, system_roots)
    } else {
        utils::InstallDirs::user(component_type, &crate::paths::user_data_roots())
    }
}

/// Returns the filesystem path to the KNewStuff registry file for a component type.
pub(crate) fn registry_path(component_type: ComponentType) -> Option<PathBuf> {
    component_type
        .registry_file()
        .map(|f| crate::paths::knewstuff_dir().join(f))
}

/// The install a KNewStuff registry recorded a store id for.
///
/// A directory name does not identify a component: one theme family ships
/// `Breeze` as an icon theme, a cursor theme and a Plasma style at once, each
/// with its own registry entry and store id, and one type can name two installs
/// with the same directory name under different roots. The component type and
/// the component's own root directory together do.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct RegistryInstall {
    pub(crate) component_type: ComponentType,
    pub(crate) path: PathBuf,
}

/// Maps each install a registry names to the store id it recorded for it.
pub(crate) type RegistryIdCache = HashMap<RegistryInstall, u64>;

/// The install identity an installed path names for `component_type`: its type
/// and the normalized install root it resolves to against the type's
/// `install_dirs`, the key the id cache indexes an install by.
fn install_key(
    component_type: ComponentType,
    installed_path: &Path,
    install_dirs: &utils::InstallDirs,
) -> RegistryInstall {
    RegistryInstall {
        component_type,
        path: utils::normalize_path(&install_dirs.resolve(installed_path)),
    }
}

/// The registry files this process's record scan has warned about: the
/// store-id cache reads the same files and would print the same failure again.
static RECORD_SCAN_WARNED: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

/// Records that a record scan in this process has warned about `registry`.
pub(crate) fn note_record_scan_warning(registry: &Path) {
    RECORD_SCAN_WARNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(registry.to_path_buf());
}

/// Whether a record scan in this process has warned about `registry`.
fn record_scan_warned_about(registry: &Path) -> bool {
    RECORD_SCAN_WARNED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(registry)
}

/// Warns that the store-id cache could not read `registry`, unless a record
/// scan in this process already named that file: one failure draws one line,
/// and a registry no record scan read keeps its own.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the registry path is quoted as data: Display prints a newline in it raw"
)]
fn warn_unread_registry(registry: &Path, error: &dyn std::fmt::Display) {
    if !record_scan_warned_about(registry) {
        log::warn!(target: "registry", "{registry:?}: {error}");
    }
}

/// Builds an install -> content_id lookup cache from the registry files that
/// may name this mode's components.
///
/// Reads each registry file once and maps each install to the store id recorded
/// for it, eliminating the need for per-component file I/O during resolution. A
/// user run reads the user's KNewStuff directory. A `--system` run reads only
/// the trusted system registries: the user's registry is writable by anything
/// running as the user, so an entry in it must never choose the store content a
/// privileged update installs.
pub(crate) fn build_id_cache(system: bool) -> RegistryIdCache {
    build_id_cache_trusting(
        system,
        &crate::paths::knewstuff_dir(),
        crate::paths::system_data_dirs(system),
        crate::paths::is_trusted_system_path,
    )
}

/// `system_roots` and `trusted` decide the system source: a trusted registry
/// under a trusted root, its `knewstuff3` directory and file all passing.
fn build_id_cache_trusting(
    system: bool,
    user_knewstuff: &Path,
    system_roots: &[PathBuf],
    trusted: fn(&Path) -> bool,
) -> RegistryIdCache {
    let mut cache = HashMap::new();

    for &ct in ComponentType::all() {
        let Some(file) = ct.registry_file() else {
            continue;
        };
        let registries = if system {
            trusted_registries(system_roots, file, trusted)
        } else {
            vec![user_knewstuff.join(file)]
        };
        let install_dirs = mode_install_dirs(ct, system, system_roots);

        for path in registries {
            let content = match fs::read_to_string(&path) {
                Ok(content) => content,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    warn_unread_registry(&path, &e);
                    continue;
                }
            };

            // The ID cache is a lookup table, not a discovery source: a registry
            // file that does not parse still reports itself on the read path.
            let entries = match xml::parse_raw_entries(&content) {
                Ok(entries) => entries,
                Err(e) => {
                    warn_unread_registry(&path, &e);
                    continue;
                }
            };

            for raw in entries {
                let Some(id) = raw.content_id() else {
                    continue;
                };
                let Some(installed_path) = raw.first_installed_path() else {
                    continue;
                };
                let install = install_key(ct, &installed_path, &install_dirs);
                let Some(dir_name) = utils::extract_directory_name(&install.path) else {
                    continue;
                };
                // An installer sibling is not a component and must not answer
                // for the component whose name it carries.
                if crate::installer::is_installer_sibling(&dir_name) {
                    continue;
                }
                // A trusted system registry records the system installs; a user
                // registry records only what the user's own run may update. Of
                // two entries naming one install, the first answers, as it does
                // for discovery and the registry writer.
                if system || ct.registry_only() || !privilege::is_system_path(&install.path) {
                    cache.entry(install).or_insert(id);
                }
            }
        }
    }

    cache
}

/// Updates the KNewStuff registry after a successful component update, so
/// Discover sees the correct installed version.
///
/// A user component's entry goes to the user registry. A system component's
/// entry goes to the trusted system registry that names it, and nowhere when no
/// trusted system registry does: the user registry must never become a record
/// of a root-owned write target, and the next `--system` run reads only the
/// system registries.
pub(crate) fn update_registry_after_install(update: &AvailableUpdate) -> Result<()> {
    let component = &update.installed;
    let system_roots = crate::paths::system_data_dirs(component.is_system);

    let Some((registry, system)) = registry_target(component, system_roots) else {
        if component.is_system {
            log::warn!(
                target: "registry",
                "no trusted system registry records {:?}; its version is not recorded",
                component.directory_name,
            );
        } else {
            log::debug!(
                target: "registry",
                "no registry file for {}",
                component.component_type
            );
        }
        return Ok(());
    };

    let install_dirs = mode_install_dirs(component.component_type, system, system_roots);
    update_registry_file(&registry, update, system, &install_dirs)
}

/// Returns the registry file an update belongs to, and whether it is a system
/// one.
fn registry_target(
    component: &InstalledComponent,
    system_roots: &[PathBuf],
) -> Option<(PathBuf, bool)> {
    registry_target_trusting(
        component,
        system_roots,
        &crate::paths::knewstuff_dir(),
        crate::paths::is_trusted_system_path,
    )
}

/// `user_knewstuff` and `trusted` decide the source, so a test can point a
/// system read at a trusted fixture a tempdir root could never make pass the
/// real trust check.
pub(crate) fn registry_target_trusting(
    component: &InstalledComponent,
    system_roots: &[PathBuf],
    user_knewstuff: &Path,
    trusted: fn(&Path) -> bool,
) -> Option<(PathBuf, bool)> {
    if !component.is_system {
        return component
            .component_type
            .registry_file()
            .map(|file| (user_knewstuff.join(file), false));
    }
    system_registry_target(component, system_roots, trusted).map(|registry| (registry, true))
}

/// Reads the version the registry an update belongs to records for a
/// component: the user registry for a user component, the trusted system
/// registry that names a system component (the one the update wrote) for a
/// `--system` one.
pub(crate) fn read_component_version_trusting(
    component: &InstalledComponent,
    system_roots: &[PathBuf],
    user_knewstuff: &Path,
    trusted: fn(&Path) -> bool,
) -> Option<String> {
    let (registry, _system) =
        registry_target_trusting(component, system_roots, user_knewstuff, trusted)?;
    if !registry.try_exists().ok()? {
        return None;
    }
    let entries = read_registry_file(&registry).ok()?;
    let install_dirs =
        mode_install_dirs(component.component_type, component.is_system, system_roots);
    let wanted = install_key(component.component_type, &component.path, &install_dirs);
    entries
        .iter()
        .find(|entry| {
            !climbs(&entry.installed_path)
                && install_key(
                    component.component_type,
                    &entry.installed_path,
                    &install_dirs,
                ) == wanted
        })
        .map(|entry| entry.version.clone())
}

/// Returns the trusted system registry under `roots` that records
/// `component`'s install: the registry whose entry names this type and install
/// path, keyed the way the id cache keys an install.
fn system_registry_target(
    component: &InstalledComponent,
    roots: &[PathBuf],
    trusted: fn(&Path) -> bool,
) -> Option<PathBuf> {
    let registry_file = component.component_type.registry_file()?;
    let trusted_roots: Vec<PathBuf> = roots.iter().filter(|root| trusted(root)).cloned().collect();
    let install_dirs = utils::InstallDirs::system(component.component_type, &trusted_roots);
    let wanted = install_key(component.component_type, &component.path, &install_dirs);
    trusted_registries(&trusted_roots, registry_file, trusted)
        .into_iter()
        .find(|registry| {
            read_registry_file(registry).is_ok_and(|entries| {
                entries.iter().any(|entry| {
                    install_key(
                        component.component_type,
                        &entry.installed_path,
                        &install_dirs,
                    ) == wanted
                })
            })
        })
}

/// Writes `update`'s version into `registry`: the entry whose first
/// `installedfile` names the install is rewritten, a line recording the
/// install inside an entry naming another install is dropped, and an entry is
/// appended when no entry belongs to the install.
///
/// `system` selects the write path: a system registry sits in a root-owned
/// directory, so its rewrite runs through sudo. `install_dirs` say where the
/// component's type sits, which every `installedfile` is resolved against.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the registry path is quoted as data: Display prints a newline in it raw"
)]
fn update_registry_file(
    registry: &Path,
    update: &AvailableUpdate,
    system: bool,
    install_dirs: &utils::InstallDirs,
) -> Result<()> {
    let component = &update.installed;
    let release_date = utils::extract_date_from_iso(&update.release_date);

    if let Some(parent) = registry.parent() {
        fs::create_dir_all(parent).map_err(|e| Error::Io {
            path: parent.to_path_buf(),
            source: e,
        })?;
    }

    let original = if registry.try_exists().map_err(|e| Error::Io {
        path: registry.to_path_buf(),
        source: e,
    })? {
        Some(fs::read_to_string(registry).map_err(|e| Error::Io {
            path: registry.to_path_buf(),
            source: e,
        })?)
    } else {
        None
    };
    let content = match &original {
        Some(original) => std::borrow::Cow::Borrowed(original.as_str()),
        None => std::borrow::Cow::Owned(xml::create_empty_registry()),
    };

    let fields = xml::UpdateFields {
        component_type: component.component_type,
        content_id: update.content_id,
        new_version: &update.latest_version,
        download_url: &update.download_url,
        installed_path: &component.path,
        release_date: &release_date,
        install_dirs,
    };

    if let Some(updated) = xml::update_entry(&content, &fields)? {
        write_registry(registry, &updated, original.as_deref(), system)?;
        log::debug!(
            target: "registry",
            "updated {registry:?} for {:?}",
            component.name
        );
        return Ok(());
    }

    let cleaned = xml::drop_stale_lines(&content, &fields)?;
    let content = match cleaned {
        Some(cleaned) => std::borrow::Cow::Owned(cleaned),
        None => content,
    };

    let entry = xml::NewEntry {
        name: &component.name,
        component_type: component.component_type,
        content_id: update.content_id,
        version: &update.latest_version,
        download_url: &update.download_url,
        installed_path: &component.path,
        release_date: &release_date,
    };
    let new_content = xml::add_entry(&content, &entry)?;
    write_registry(registry, &new_content, original.as_deref(), system)?;
    log::debug!(
        target: "registry",
        "added {:?} to {registry:?}",
        component.name
    );
    Ok(())
}

/// Replaces `registry`'s content atomically, through sudo when it is a system
/// registry and the run is not root itself.
fn write_registry(
    registry: &Path,
    content: &str,
    expected: Option<&str>,
    system: bool,
) -> Result<()> {
    if system {
        write_system_registry(registry, content, expected)
    } else {
        write_registry_atomically(registry, content, expected)
    }
}

/// Replaces a system registry, which is a regular file: the trust check
/// refused a link, and one appearing since is left alone with the error a
/// registry another program changed draws. Only a link made between the last
/// re-read and the rename is replaced, the file it leads to untouched. A
/// device, a directory, a FIFO or a socket is no registry a write replaces
/// either, and neither is a registry whose directory is reached through a
/// link: the trust check judged the directory's own path, and a write there
/// would rename into the directory the link leads to, over the registry file
/// it holds.
fn write_system_registry(registry: &Path, content: &str, expected: Option<&str>) -> Result<()> {
    let keep_mode = match fs::symlink_metadata(registry) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(changed_during_the_update(registry));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(Error::Io {
                path: registry.to_path_buf(),
                source: std::io::Error::from(std::io::ErrorKind::InvalidInput),
            });
        }
        Ok(metadata) => Some(metadata.mode() & 0o7777),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(Error::Io {
                path: registry.to_path_buf(),
                source: e,
            });
        }
    };
    let linked_dir = registry.parent().is_some_and(|dir| {
        fs::canonicalize(dir).is_ok_and(|real| real != utils::normalize_path(dir))
    });
    if linked_dir {
        return Err(changed_during_the_update(registry));
    }
    if privilege::is_root() {
        replace_registry(registry, registry, content, expected)
    } else {
        write_registry_elevated(registry, content, expected, keep_mode)
    }
}

/// Replaces a root-owned registry through a temp file in its own directory, an
/// owner, group and permission copy, an fsync and a rename.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the temp path is quoted as data: Display prints a newline in it raw"
)]
fn write_registry_elevated(
    registry: &Path,
    content: &str,
    expected: Option<&str>,
    keep_mode: Option<u32>,
) -> Result<()> {
    let invalid_input = || Error::Io {
        path: registry.to_path_buf(),
        source: std::io::Error::from(std::io::ErrorKind::InvalidInput),
    };
    let dir = registry
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(invalid_input)?;
    let name = registry
        .file_name()
        .ok_or_else(invalid_input)?
        .to_string_lossy();
    let temp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    if fs::symlink_metadata(&temp).is_ok() {
        // `tee` would write through a link of that name.
        return Err(Error::Io {
            path: temp,
            source: std::io::Error::from(std::io::ErrorKind::AlreadyExists),
        });
    }

    let written = write_elevated_temp(registry, dir, &temp, content, keep_mode, expected);

    if written.is_err()
        && let Err(e) = privilege::remove_file_as_root(&temp)
    {
        log::warn!(target: "registry", "failed to remove {temp:?}: {}", e.message);
    }
    written
}

/// Fills `temp` with `content` through sudo, gives it the registry's owner,
/// group and mode (the shared 0644 when `keep_mode` is `None`), and renames it
/// over `registry` once the registry is still what the caller read.
///
/// The owner, group and mode are set before the fsync: sudo's `tee` makes the
/// temp root's, and under a umask of 027 or 077 it is unreadable by the
/// invoking user, who runs the fsync. That user read the registry through the
/// same owner, group and mode.
fn write_elevated_temp(
    registry: &Path,
    dir: &Path,
    temp: &Path,
    content: &str,
    keep_mode: Option<u32>,
    expected: Option<&str>,
) -> Result<()> {
    privilege::write_file_as_root(temp, content.as_bytes()).map_err(|e| elevated_error(temp, e))?;
    match keep_mode {
        Some(mode) => {
            privilege::copy_owner_as_root(registry, temp).map_err(|e| elevated_error(temp, e))?;
            privilege::set_mode_as_root(temp, mode).map_err(|e| elevated_error(temp, e))?;
        }
        None => {
            // A registry already gone when the caller read it is created
            // readable by the user whose next run reads it, as a shared system
            // file is; one that vanished since is refused before the rename.
            privilege::set_mode_as_root(temp, 0o644).map_err(|e| elevated_error(temp, e))?;
        }
    }
    sync_file(temp)?;
    ensure_unchanged(registry, registry, expected)?;
    privilege::replace_file_as_root(temp, registry).map_err(|e| elevated_error(registry, e))?;
    sync_file(dir)
}

/// Converts a failed privileged command into a registry error naming its path.
fn elevated_error(path: &Path, failure: ComponentFailure) -> Error {
    Error::Io {
        path: path.to_path_buf(),
        source: std::io::Error::other(failure.message),
    }
}

/// Flushes `path` to disk: a registry's content before the rename, its
/// directory after it.
fn sync_file(path: &Path) -> Result<()> {
    fs::File::open(path)
        .and_then(|handle| handle.sync_all())
        .map_err(|e| Error::Io {
            path: path.to_path_buf(),
            source: e,
        })
}

/// How many links a write follows before it gives up, the kernel's own bound.
const MAX_SYMLINK_HOPS: usize = 40;

/// The file a write to `path` reaches: the link chain on `path`'s final
/// component is resolved, as the kernel resolves it for the operations a write
/// makes, so a registry that is a symlink keeps its link and its target
/// receives the entry.
///
/// A path that is no link is returned as it is, and so is an absent one; a
/// final link whose target is missing resolves to where the create lands. A
/// path that is no regular file (a device, a directory, a FIFO, a socket) is
/// refused, and so is any other lookup failure (a permission error, a loop):
/// the write must not silently land somewhere the caller did not name.
fn write_target(path: &Path) -> Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..=MAX_SYMLINK_HOPS {
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                let target = fs::read_link(&current).map_err(|e| Error::Io {
                    path: current.clone(),
                    source: e,
                })?;
                current = match (target.is_absolute(), current.parent()) {
                    (true, _) | (false, None) => target,
                    (false, Some(parent)) => parent.join(target),
                };
            }
            Ok(metadata) if metadata.is_file() => return Ok(current),
            Ok(_) => {
                return Err(Error::Io {
                    path: current,
                    source: std::io::Error::from(std::io::ErrorKind::InvalidInput),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(current),
            Err(e) => {
                return Err(Error::Io {
                    path: current,
                    source: e,
                });
            }
        }
    }
    Err(Error::Io {
        path: path.to_path_buf(),
        source: std::io::Error::from_raw_os_error(nix::libc::ELOOP),
    })
}

/// The error a write leaves when the registry is no longer what the caller
/// read: another program rewrote it, or it now leads somewhere else.
fn changed_during_the_update(path: &Path) -> Error {
    Error::Io {
        path: path.to_path_buf(),
        source: std::io::Error::other("changed by another program during the update"),
    }
}

/// Errors unless `path` still holds `expected` (`None`: does not exist) and
/// still leads to `target`, the file the write replaces.
///
/// Discover shares no lock with this library, so a registry rewritten since the
/// caller read it, or a link retargeted since the write resolved it, is left
/// alone instead of overwritten.
fn ensure_unchanged(path: &Path, target: &Path, expected: Option<&str>) -> Result<()> {
    let current = match fs::read_to_string(path) {
        Ok(current) => Some(current),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(Error::Io {
                path: path.to_path_buf(),
                source: e,
            });
        }
    };
    if current.as_deref() != expected || write_target(path)? != target {
        return Err(changed_during_the_update(path));
    }
    Ok(())
}

/// Replaces the file `path` leads to through a temp file beside it, an fsync
/// and a rename, so a registry that is a symlink keeps its link and its target
/// receives the entry.
///
/// `expected` is what the caller read before building `content`; a registry
/// that no longer holds it, or a link that no longer leads to the file the
/// write resolved, was changed by another program (Discover shares no lock with
/// this library) and is left alone. Only the window between this re-read and
/// the rename stays open.
fn write_registry_atomically(path: &Path, content: &str, expected: Option<&str>) -> Result<()> {
    replace_registry(path, &write_target(path)?, content, expected)
}

/// [`write_registry_atomically`] onto `target`: a temp file beside it, an
/// fsync and a rename, refused when `path` leads anywhere else by then.
///
/// A failed or interrupted write therefore leaves the previous registry
/// intact, and a rename cannot land across filesystems. The target file's
/// permissions are preserved, and by a root run its owner and group too. A
/// system registry is its own target, so one that became a link is left alone
/// instead of followed.
fn replace_registry(
    path: &Path,
    target: &Path,
    content: &str,
    expected: Option<&str>,
) -> Result<()> {
    let invalid_input = || Error::Io {
        path: path.to_path_buf(),
        source: std::io::Error::from(std::io::ErrorKind::InvalidInput),
    };
    let dir = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(invalid_input)?;

    let kept = match fs::metadata(target) {
        Ok(metadata) => Some(metadata),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => {
            return Err(Error::Io {
                path: target.to_path_buf(),
                source: e,
            });
        }
    };

    let mut tmp = tempfile::NamedTempFile::new_in(dir).map_err(|e| Error::Io {
        path: dir.to_path_buf(),
        source: e,
    })?;
    tmp.write_all(content.as_bytes()).map_err(|e| Error::Io {
        path: tmp.path().to_path_buf(),
        source: e,
    })?;
    tmp.as_file().sync_all().map_err(|e| Error::Io {
        path: tmp.path().to_path_buf(),
        source: e,
    })?;
    if let Some(kept) = kept {
        // The temp is this process's own file; a root run replaces one whose
        // owner and group may be another's, and only root may give a file
        // away, so it must copy them before the rename.
        let owned = if privilege::is_root() {
            std::os::unix::fs::fchown(tmp.as_file(), Some(kept.uid()), Some(kept.gid()))
        } else {
            Ok(())
        };
        owned
            .and_then(|()| tmp.as_file().set_permissions(kept.permissions()))
            .map_err(|e| Error::Io {
                path: tmp.path().to_path_buf(),
                source: e,
            })?;
    }

    ensure_unchanged(path, target, expected)?;

    tmp.persist(target).map_err(|e| Error::Io {
        path: target.to_path_buf(),
        source: e.error,
    })?;

    sync_file(dir)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};

    use super::*;
    use crate::testutil::logs::naming;

    /// [`user_components`] with the run's home, config and data directories
    /// given, so no test reads the host's.
    fn user_components_at(
        component_type: ComponentType,
        entries: Vec<RegistryEntry>,
        roots: &[PathBuf],
        home: &str,
        config: &str,
        data: &str,
    ) -> Vec<InstalledComponent> {
        user_components_in(
            component_type,
            entries,
            &utils::InstallDirs::user_between(
                component_type,
                roots,
                Path::new(home),
                Path::new(config),
                Path::new(data),
            ),
        )
    }

    #[test]
    fn a_registry_rewrite_replaces_the_file_through_a_rename_and_keeps_its_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("colorschemes.knsregistry");
        fs::write(&path, "old").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        let inode_before = fs::metadata(&path).unwrap().ino();

        write_registry_atomically(&path, "new", Some("old")).unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "new");
        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o640, "permissions changed");
        assert_ne!(
            metadata.ino(),
            inode_before,
            "the file was rewritten in place, so a crash can truncate it"
        );
        let entries: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(entries.len(), 1, "leftover temp file: {entries:?}");
    }

    /// An update for a color scheme at `path`, as a user write records it.
    fn scheme_update(path: &Path) -> AvailableUpdate {
        AvailableUpdate::builder(
            InstalledComponent::new("Fake", "Fake.colors", ComponentType::ColorScheme, path),
            42,
            "2.0",
        )
        .download_url("https://example.test/dl")
        .build()
    }

    /// `dir`'s entry names, sorted.
    fn entry_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn a_registry_write_follows_a_link_chain_to_the_file_it_leads_to() {
        let dir = tempfile::tempdir().unwrap();
        let registry_dir = dir.path().join("knewstuff3");
        let target_dir = dir.path().join("registries");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let target = target_dir.join("colorschemes.knsregistry");
        fs::write(&target, "").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
        // A relative link to an absolute link to the file the run read.
        let second = registry_dir.join("window-decorations.knsregistry");
        std::os::unix::fs::symlink(&target, &second).unwrap();
        let first = registry_dir.join("aurorae.knsregistry");
        std::os::unix::fs::symlink("window-decorations.knsregistry", &first).unwrap();

        update_registry_file(
            &first,
            &scheme_update(&dir.path().join("color-schemes/Fake.colors")),
            false,
            &utils::InstallDirs::default(),
        )
        .unwrap();

        assert!(
            fs::symlink_metadata(&first)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the first link was replaced by a regular file"
        );
        assert_eq!(
            fs::read_link(&first).unwrap(),
            Path::new("window-decorations.knsregistry"),
            "the first link's own target changed"
        );
        assert!(
            fs::symlink_metadata(&second)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the second link was replaced by a regular file"
        );
        assert_eq!(fs::read_link(&second).unwrap(), target);
        let written = fs::read_to_string(&target).unwrap();
        assert!(written.contains("<version>2.0</version>"), "{written}");
        assert_eq!(
            fs::metadata(&target).unwrap().mode() & 0o777,
            0o640,
            "the target's mode changed"
        );
        assert_eq!(
            entry_names(&registry_dir),
            ["aurorae.knsregistry", "window-decorations.knsregistry"],
            "a temp file stayed beside the links"
        );
        assert_eq!(
            entry_names(&target_dir),
            ["colorschemes.knsregistry"],
            "a temp file stayed beside the target"
        );
    }

    #[test]
    fn a_registry_write_makes_its_temp_file_beside_the_file_the_link_leads_to() {
        let dir = tempfile::tempdir().unwrap();
        let link_dir = dir.path().join("linked");
        let target_dir = dir.path().join("targets");
        fs::create_dir_all(&link_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let target = target_dir.join("colorschemes.knsregistry");
        fs::write(&target, "old").unwrap();
        let link = link_dir.join("colorschemes.knsregistry");
        std::os::unix::fs::symlink("../targets/colorschemes.knsregistry", &link).unwrap();
        // The link's own directory refuses the write; only a temp beside the
        // target lets it land.
        fs::set_permissions(&link_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let result = write_registry_atomically(&link, "new", Some("old"));

        fs::set_permissions(&link_dir, fs::Permissions::from_mode(0o755)).unwrap();
        result.unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "new");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link was replaced by a regular file"
        );
        assert_eq!(entry_names(&link_dir), ["colorschemes.knsregistry"]);
        assert_eq!(entry_names(&target_dir), ["colorschemes.knsregistry"]);
    }

    #[test]
    fn a_registry_link_whose_target_is_missing_keeps_the_link_and_creates_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let registry_dir = dir.path().join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        let target = registry_dir.join("window-decorations.knsregistry");
        let link = registry_dir.join("aurorae.knsregistry");
        std::os::unix::fs::symlink("window-decorations.knsregistry", &link).unwrap();

        update_registry_file(
            &link,
            &scheme_update(&dir.path().join("color-schemes/Fake.colors")),
            false,
            &utils::InstallDirs::default(),
        )
        .unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link was replaced by a regular file"
        );
        assert_eq!(
            fs::read_link(&link).unwrap(),
            Path::new("window-decorations.knsregistry")
        );
        let written = fs::read_to_string(&target).unwrap();
        assert!(written.contains("<version>2.0</version>"), "{written}");
        assert_eq!(
            entry_names(&registry_dir),
            ["aurorae.knsregistry", "window-decorations.knsregistry"]
        );
    }

    #[test]
    fn a_registry_link_whose_target_directory_is_missing_fails_and_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("colorschemes.knsregistry");
        std::os::unix::fs::symlink("missing/colorschemes.knsregistry", &link).unwrap();

        let result = write_registry_atomically(&link, "new", None);

        assert!(
            result.is_err(),
            "a write whose target directory is missing reported success"
        );
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link was replaced by a regular file"
        );
        assert!(
            !dir.path().join("missing").exists(),
            "a directory was created"
        );
    }

    #[test]
    fn a_registry_link_whose_target_directory_refuses_the_temp_fails_and_keeps_the_link() {
        let dir = tempfile::tempdir().unwrap();
        let registry_dir = dir.path().join("knewstuff3");
        let target_dir = dir.path().join("registries");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::create_dir_all(&target_dir).unwrap();
        let target = target_dir.join("colorschemes.knsregistry");
        fs::write(&target, "old").unwrap();
        let link = registry_dir.join("colorschemes.knsregistry");
        std::os::unix::fs::symlink("../registries/colorschemes.knsregistry", &link).unwrap();
        fs::set_permissions(&target_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let result = write_registry_atomically(&link, "new", Some("old"));

        fs::set_permissions(&target_dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            result.is_err(),
            "a write beside a target in an unwritable directory reported success"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link was replaced by a regular file"
        );
        assert_eq!(entry_names(&target_dir), ["colorschemes.knsregistry"]);
        assert_eq!(entry_names(&registry_dir), ["colorschemes.knsregistry"]);
    }

    #[test]
    fn a_link_retargeted_before_the_rename_is_not_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("first.knsregistry");
        let second = dir.path().join("second.knsregistry");
        fs::write(&first, "same").unwrap();
        fs::write(&second, "same").unwrap();
        let link = dir.path().join("colorschemes.knsregistry");
        std::os::unix::fs::symlink(&first, &link).unwrap();
        // The write resolved `first` before another program moved the link.
        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&second, &link).unwrap();

        let result = ensure_unchanged(&link, &first, Some("same"));

        assert!(
            result.is_err(),
            "a link retargeted after the resolve was written through"
        );
        assert_eq!(fs::read_to_string(&second).unwrap(), "same");
    }

    #[test]
    fn a_registry_a_link_leads_to_that_changed_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("colorschemes.knsregistry");
        fs::write(&target, "what another writer saved\n").unwrap();
        let link = dir.path().join("linked.knsregistry");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let result = write_registry_atomically(
            &link,
            "what we are saving",
            Some("what we read before the update"),
        );

        assert!(
            result.is_err(),
            "the write overwrote a concurrent change through the link: {}",
            fs::read_to_string(&target).unwrap()
        );
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "what another writer saved\n"
        );
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link was replaced by a regular file"
        );
    }

    #[test]
    fn a_registry_link_that_leads_to_itself_is_not_written_and_keeps_its_link() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("colorschemes.knsregistry");
        std::os::unix::fs::symlink("colorschemes.knsregistry", &link).unwrap();

        let result = write_registry_atomically(&link, "new", None);

        assert!(result.is_err(), "a looping link was written through");
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link was replaced by a regular file"
        );
    }

    #[test]
    fn a_registry_write_follows_as_many_links_as_the_kernel() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("link-0");
        fs::write(&target, "old").unwrap();
        for link in 1..=41 {
            let next = format!("link-{}", link - 1);
            std::os::unix::fs::symlink(next, dir.path().join(format!("link-{link}"))).unwrap();
        }

        assert_eq!(write_target(&dir.path().join("link-40")).unwrap(), target);
        assert!(
            write_target(&dir.path().join("link-41")).is_err(),
            "a chain the kernel refuses to read was resolved"
        );
    }

    /// A path that leads to no regular file is refused, never replaced: a
    /// device, a directory, a FIFO or a socket.
    #[test]
    fn a_registry_write_refuses_a_path_that_is_no_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("folder.knsregistry");
        fs::create_dir_all(&folder).unwrap();
        let into_folder = dir.path().join("linked.knsregistry");
        std::os::unix::fs::symlink(&folder, &into_folder).unwrap();
        let fifo = dir.path().join("fifo.knsregistry");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();
        let socket = dir.path().join("socket.knsregistry");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        for path in [
            folder.as_path(),
            into_folder.as_path(),
            fifo.as_path(),
            socket.as_path(),
            Path::new("/dev/null"),
        ] {
            assert!(
                write_target(path).is_err(),
                "a write would reach {}",
                path.display()
            );
        }
        for path in [folder.as_path(), into_folder.as_path(), socket.as_path()] {
            let result = write_registry_atomically(path, "new", None);
            assert!(result.is_err(), "a write replaced {}", path.display());
        }

        assert!(folder.is_dir(), "the directory was replaced");
        assert!(into_folder.is_symlink(), "the link was replaced");
        assert!(
            fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo(),
            "the FIFO was replaced"
        );
        assert!(
            fs::symlink_metadata(&socket)
                .unwrap()
                .file_type()
                .is_socket(),
            "the socket was replaced"
        );
        assert_eq!(
            entry_names(dir.path()),
            [
                "fifo.knsregistry",
                "folder.knsregistry",
                "linked.knsregistry",
                "socket.knsregistry"
            ],
            "a temp file stayed beside a path no write may replace"
        );
        drop(listener);
    }

    #[test]
    fn an_unread_registry_line_escapes_its_path() {
        let registry = Path::new("/r/forged\nWARN g-unread/colorschemes.knsregistry");

        let lines = crate::testutil::logs::captured_logs_while(|| {
            warn_unread_registry(registry, &"Permission denied (os error 13)");
        });

        assert_eq!(
            naming(&lines, "WARN g-unread"),
            [
                "registry: \"/r/forged\\nWARN g-unread/colorschemes.knsregistry\": Permission denied (os error 13)"
            ]
        );
    }

    #[test]
    fn the_registry_write_lines_escape_the_component_name() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("colorschemes.knsregistry");
        fs::write(dir.path().join("S.colors"), "old").unwrap();
        let update = AvailableUpdate::builder(
            InstalledComponent::new(
                "Forged\nDEBUG g-written",
                "S.colors",
                ComponentType::ColorScheme,
                dir.path().join("S.colors"),
            ),
            5,
            "2.0",
        )
        .download_url("https://example.test/dl")
        .build();

        let lines = crate::testutil::logs::captured_logs_while(|| {
            let none = utils::InstallDirs::default();
            update_registry_file(&registry, &update, false, &none).unwrap();
            update_registry_file(&registry, &update, false, &none).unwrap();
        });

        let registry = registry.display();
        assert_eq!(
            naming(&lines, "DEBUG g-written"),
            [
                &format!("registry: added \"Forged\\nDEBUG g-written\" to \"{registry}\""),
                &format!("registry: updated \"{registry}\" for \"Forged\\nDEBUG g-written\""),
            ]
        );
    }

    /// The `<stuff>` entry block holding `needle`.
    fn entry_of<'a>(registry: &'a str, needle: &str) -> &'a str {
        registry
            .split("<stuff")
            .find(|entry| entry.contains(needle))
            .unwrap_or_else(|| panic!("no entry holds {needle}: {registry}"))
    }

    /// An entry whose first `installedfile` names another install is no
    /// update's target for this one: the update drops the line naming this
    /// install from it, keeps the other install's record and fields, and
    /// appends this install's own entry; the next update rewrites the
    /// appended entry in place, through the user write.
    #[test]
    fn a_user_write_appends_beside_an_entry_naming_another_install_first() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("plasma-widgets.knsregistry");
        fs::write(
            &registry,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="285">
    <name>Other</name>
    <version>1.0</version>
    <installedfile>/d/plasma/plasmoids/A/metadata.json</installedfile>
    <installedfile>/d/plasma/plasmoids/B/metadata.json</installedfile>
    <id>111</id>
  </stuff>
</hotnewstuffregistry>
"#,
        )
        .unwrap();
        let dirs = utils::InstallDirs::system(ComponentType::PlasmaWidget, &[PathBuf::from("/d")]);
        let update = |version| {
            AvailableUpdate::builder(
                InstalledComponent::new(
                    "B",
                    "B",
                    ComponentType::PlasmaWidget,
                    PathBuf::from("/d/plasma/plasmoids/B"),
                ),
                777,
                version,
            )
            .download_url("https://example.test/dl")
            .build()
        };

        update_registry_file(&registry, &update("2.0"), false, &dirs).unwrap();
        let first = fs::read_to_string(&registry).unwrap();
        assert_eq!(first.matches("<stuff ").count(), 2, "{first}");
        let other = entry_of(&first, "/d/plasma/plasmoids/A/metadata.json");
        assert!(other.contains("<id>111</id>"), "{other}");
        assert!(other.contains("<version>1.0</version>"), "{other}");
        assert!(
            !other.contains("/d/plasma/plasmoids/B"),
            "the other install's entry kept this install's line: {other}"
        );
        let own = entry_of(&first, "/d/plasma/plasmoids/B/metadata.json");
        assert!(own.contains("<id>777</id>"), "{own}");
        assert!(own.contains("<version>2.0</version>"), "{own}");

        update_registry_file(&registry, &update("3.0"), false, &dirs).unwrap();
        let second = fs::read_to_string(&registry).unwrap();
        assert_eq!(second.matches("<stuff ").count(), 2, "{second}");
        let other = entry_of(&second, "/d/plasma/plasmoids/A/metadata.json");
        assert!(other.contains("<id>111</id>"), "{other}");
        assert!(other.contains("<version>1.0</version>"), "{other}");
        let own = entry_of(&second, "/d/plasma/plasmoids/B/metadata.json");
        assert!(own.contains("<id>777</id>"), "{own}");
        assert!(own.contains("<version>3.0</version>"), "{own}");
    }

    /// A line naming the old path of a moved data directory does not resolve
    /// to the install, so an entry another install opens keeps it: the update
    /// changes neither entry and appends this install's own record.
    #[test]
    fn a_user_write_keeps_a_moved_spellings_line_in_another_install_entry() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("plasma-widgets.knsregistry");
        fs::write(
            &registry,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="285">
    <name>Other</name>
    <version>1.0</version>
    <installedfile>/d/plasma/plasmoids/A/metadata.json</installedfile>
    <installedfile>/moved/plasma/plasmoids/B/metadata.json</installedfile>
    <id>111</id>
  </stuff>
</hotnewstuffregistry>
"#,
        )
        .unwrap();
        let dirs = utils::InstallDirs::system(ComponentType::PlasmaWidget, &[PathBuf::from("/d")]);
        let update = AvailableUpdate::builder(
            InstalledComponent::new(
                "B",
                "B",
                ComponentType::PlasmaWidget,
                PathBuf::from("/d/plasma/plasmoids/B"),
            ),
            777,
            "2.0",
        )
        .download_url("https://example.test/dl")
        .build();

        update_registry_file(&registry, &update, false, &dirs).unwrap();

        let written = fs::read_to_string(&registry).unwrap();
        assert_eq!(written.matches("<stuff ").count(), 2, "{written}");
        let other = entry_of(&written, "/d/plasma/plasmoids/A/metadata.json");
        assert!(other.contains("<id>111</id>"), "{other}");
        assert!(other.contains("<version>1.0</version>"), "{other}");
        assert!(
            other.contains("/moved/plasma/plasmoids/B"),
            "the other install's entry lost this install's moved line: {other}"
        );
        let own = entry_of(&written, "/d/plasma/plasmoids/B");
        assert!(own.contains("<id>777</id>"), "{own}");
        assert!(own.contains("<version>2.0</version>"), "{own}");
    }

    /// An entry whose first line names another install loses only the line
    /// naming this one: its first file, its fields and its `uninstalledfile`
    /// stay, and the update appends its own entry.
    #[test]
    fn a_user_write_loses_only_the_other_lines_record_of_this_install() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir.path().join("colorschemes.knsregistry");
        let other = dir.path().join("Target.png");
        let ours = dir.path().join("Target.colors");
        fs::write(&other, "png").unwrap();
        fs::write(&ours, "old").unwrap();
        fs::write(
            &registry,
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Target</name>
    <version>1.0</version>
    <installedfile>{}</installedfile>
    <installedfile>{}</installedfile>
    <uninstalledfile>/home/u/gone/Old.colors</uninstalledfile>
    <id>222</id>
  </stuff>
</hotnewstuffregistry>
"#,
                other.display(),
                ours.display()
            ),
        )
        .unwrap();
        let none = utils::InstallDirs::default();
        let update = AvailableUpdate::builder(
            InstalledComponent::new("Target", "Target.colors", ComponentType::ColorScheme, &ours),
            777,
            "2.0",
        )
        .download_url("https://example.test/dl")
        .build();

        update_registry_file(&registry, &update, false, &none).unwrap();

        let written = fs::read_to_string(&registry).unwrap();
        assert_eq!(written.matches("<stuff ").count(), 2, "{written}");
        let entry = entry_of(&written, &other.display().to_string());
        assert!(entry.contains("<id>222</id>"), "{entry}");
        assert!(entry.contains("<version>1.0</version>"), "{entry}");
        assert!(
            entry.contains("<uninstalledfile>/home/u/gone/Old.colors</uninstalledfile>"),
            "{entry}"
        );
        assert!(
            !entry.contains(&ours.display().to_string()),
            "the other entry kept this install's line: {entry}"
        );
        let own = entry_of(
            &written,
            &format!("<installedfile>{}</installedfile>", ours.display()),
        );
        assert!(own.contains("<id>777</id>"), "{own}");
        assert!(own.contains("<version>2.0</version>"), "{own}");
    }

    #[test]
    fn a_user_registry_entry_outside_the_user_data_directories_is_not_a_component() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let inside = root.join("color-schemes/Good.colors");
        fs::create_dir_all(inside.parent().unwrap()).unwrap();
        fs::write(&inside, "[General]\n").unwrap();
        let entries = vec![
            RegistryEntry {
                name: "Good".to_string(),
                version: "1.0".to_string(),
                installed_path: inside.clone(),
                release_date: "2026-01-01".to_string(),
            },
            RegistryEntry {
                name: "Root".to_string(),
                version: "6.6".to_string(),
                installed_path: PathBuf::from("/usr/share/color-schemes/Root.colors"),
                release_date: String::new(),
            },
            RegistryEntry {
                name: "Traversal".to_string(),
                version: "6.6".to_string(),
                installed_path: root.join("color-schemes/../../../etc/passwd"),
                release_date: String::new(),
            },
        ];

        let components = user_components_at(
            ComponentType::ColorScheme,
            entries,
            &[root],
            "/h",
            "/c",
            "/d",
        );

        assert_eq!(components.len(), 1, "{components:?}");
        assert_eq!(components[0].name, "Good");
        assert_eq!(components[0].path, inside);
        assert!(!components[0].is_system);
    }

    #[test]
    fn a_user_registry_entry_naming_an_installer_sibling_is_not_a_component() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let schemes = root.join("color-schemes");
        fs::create_dir_all(&schemes).unwrap();
        let entries = ["old", "new"]
            .into_iter()
            .map(|suffix| {
                let path = schemes.join(format!(".Good.colors.plasmoid-updater-{suffix}"));
                fs::write(&path, "[General]\n").unwrap();
                RegistryEntry {
                    name: format!("Good {suffix}"),
                    version: "1.0".to_string(),
                    installed_path: path,
                    release_date: String::new(),
                }
            })
            .collect();

        let components = user_components_at(
            ComponentType::ColorScheme,
            entries,
            &[root],
            "/h",
            "/c",
            "/d",
        );

        assert!(components.is_empty(), "{components:?}");
    }

    /// A run root holds components; a registry entry naming one is no
    /// component, so no update backs a root up or replaces it.
    #[test]
    fn a_user_registry_entry_naming_a_run_root_is_not_a_component() {
        let root = PathBuf::from("/r");
        let entries = ["Bare g-root", "Star g-root"]
            .into_iter()
            .map(|name| RegistryEntry {
                name: name.to_string(),
                version: "1.0".to_string(),
                installed_path: root.clone(),
                release_date: String::new(),
            })
            .collect();
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = user_components_at(
                ComponentType::Wallpaper,
                entries,
                std::slice::from_ref(&root),
                "/h",
                "/c",
                "/d",
            );
        });

        assert!(components.is_empty(), "{components:?}");
        let expected = [
            "registry: ignoring Wallpaper entry \"Bare g-root\": \"/r\" names a top-level folder, not one component",
            "registry: ignoring Wallpaper entry \"Star g-root\": \"/r\" names a top-level folder, not one component",
        ];
        assert_eq!(
            naming(&lines, "g-root")
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            expected
        );
    }

    /// A type's install directory holds the type's components: a registry
    /// entry naming it is no component, so no update backs it up or replaces
    /// what it holds. The root is a tempdir, so no host directory can be
    /// mistaken for it in `install_dirs`.
    #[test]
    fn a_user_registry_entry_naming_an_install_directory_is_not_a_component() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let wallpapers = root.join("wallpapers");
        let dot = root.join("./wallpapers");
        let entries = [
            ("Bare g-type", wallpapers.clone()),
            ("Dot g-type", dot.clone()),
        ]
        .into_iter()
        .map(|(name, installed_path)| RegistryEntry {
            name: name.to_string(),
            version: "1.0".to_string(),
            installed_path,
            release_date: String::new(),
        })
        .collect();
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = user_components_at(
                ComponentType::Wallpaper,
                entries,
                std::slice::from_ref(&root),
                "/h",
                "/c",
                "/d",
            );
        });

        assert!(components.is_empty(), "{components:?}");
        let expected = [
            format!(
                "registry: ignoring Wallpaper entry \"Bare g-type\": {wallpapers:?} names a top-level folder, not one component"
            ),
            format!(
                "registry: ignoring Wallpaper entry \"Dot g-type\": {dot:?} names a top-level folder, not one component"
            ),
        ];
        assert_eq!(
            naming(&lines, "g-type\"")
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            expected
        );
    }

    /// A directory above a type's install directory is no component either:
    /// the canonical system directory below a root that holds it is where the
    /// type installs, so the root's `/usr/share` is not a component.
    #[test]
    fn a_user_registry_entry_naming_a_directory_above_an_install_directory_is_not_a_component() {
        let root = PathBuf::from("/usr");
        let entries = vec![RegistryEntry {
            name: "Above g-above".to_string(),
            version: "1.0".to_string(),
            installed_path: PathBuf::from("/usr/share"),
            release_date: String::new(),
        }];
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = user_components_at(
                ComponentType::Wallpaper,
                entries,
                std::slice::from_ref(&root),
                "/h",
                "/c",
                "/d",
            );
        });

        assert!(components.is_empty(), "{components:?}");
        assert_eq!(
            naming(&lines, "g-above")
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [
                "registry: ignoring Wallpaper entry \"Above g-above\": \"/usr/share\" names a top-level folder, not one component"
            ]
        );
    }

    /// Another type's install folder that is a direct child of this type's
    /// folder is no component: with the data home at the home directory's
    /// legacy `.icons`, every type's folder under it is a direct child of this
    /// type's folder, and none may be read as a component.
    #[test]
    fn another_types_install_folder_inside_this_types_folder_is_not_a_component() {
        let roots = [
            PathBuf::from("/x/h/.icons"),
            PathBuf::from("/x/c"),
            PathBuf::from("/x/h"),
        ];
        let entry = |name: &str, path: &str| RegistryEntry {
            name: name.to_string(),
            version: "1.0".to_string(),
            installed_path: PathBuf::from(path),
            release_date: String::new(),
        };
        let mut cursor = Vec::new();
        let mut icons = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            cursor = user_components_at(
                ComponentType::CursorTheme,
                vec![
                    entry("Wallpapers g-nesteduser", "/x/h/.icons/wallpapers"),
                    entry("Own folder g-nesteduser", "/x/h/.icons/icons"),
                    entry("True g-nesteduser", "/x/h/.icons/C"),
                ],
                &roots,
                "/x/h",
                "/x/c",
                "/x/h/.icons",
            );
            icons = user_components_at(
                ComponentType::IconTheme,
                vec![
                    entry("Wallpapers (icon) g-nesteduser", "/x/h/.icons/wallpapers"),
                    entry("Own folder (icon) g-nesteduser", "/x/h/.icons/icons"),
                ],
                &roots,
                "/x/h",
                "/x/c",
                "/x/h/.icons",
            );
        });

        assert_eq!(
            cursor
                .iter()
                .map(|component| component.path.clone())
                .collect::<Vec<_>>(),
            [PathBuf::from("/x/h/.icons/C")],
            "the true component was refused"
        );
        assert!(icons.is_empty(), "{icons:?}");
        let expected = [
            "registry: ignoring Cursor Theme entry \"Wallpapers g-nesteduser\": \"/x/h/.icons/wallpapers\" names a top-level folder, not one component",
            "registry: ignoring Cursor Theme entry \"Own folder g-nesteduser\": \"/x/h/.icons/icons\" names a top-level folder, not one component",
            "registry: ignoring Icon Theme entry \"Wallpapers (icon) g-nesteduser\": \"/x/h/.icons/wallpapers\" names a top-level folder, not one component",
            "registry: ignoring Icon Theme entry \"Own folder (icon) g-nesteduser\": \"/x/h/.icons/icons\" names a top-level folder, not one component",
        ];
        assert_eq!(
            naming(&lines, "g-nesteduser")
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            expected
        );
    }

    /// The system arm's member: a trusted root that is itself one root's type
    /// folder holds its own type folders, and another type's folder inside this
    /// type's folder is no component even as a direct child of it.
    #[test]
    fn another_types_install_folder_inside_this_types_folder_is_not_a_component_on_the_system_arm()
    {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let folder = root.join("wallpapers");
        let stuff = |name: &str, path: &Path| {
            format!(
                "  <stuff category=\"299\">\n    <name>{name}</name>\n    <version>1.0</version>\n    <installedfile>{}</installedfile>\n  </stuff>\n",
                path.display()
            )
        };
        fs::create_dir_all(root.join("knewstuff3")).unwrap();
        fs::write(
            root.join("knewstuff3/wallpaper.knsregistry"),
            "<hotnewstuffregistry></hotnewstuffregistry>",
        )
        .unwrap();
        let registry_dir = folder.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(
            registry_dir.join("wallpaper.knsregistry"),
            format!(
                "<hotnewstuffregistry>\n{}{}{}</hotnewstuffregistry>\n",
                stuff("Icons g-nestedsystem", &folder.join("icons")),
                stuff("Schemes g-nestedsystem", &folder.join("color-schemes")),
                stuff("True g-nestedsystem", &folder.join("F")),
            ),
        )
        .unwrap();
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = scan_system_components_trusting(
                ComponentType::Wallpaper,
                &[root.clone(), folder.clone()],
                |_| true,
            )
            .unwrap();
        });

        assert_eq!(
            components
                .iter()
                .map(|component| component.path.clone())
                .collect::<Vec<_>>(),
            [folder.join("F")],
            "the true component was refused"
        );
        assert_eq!(
            naming(&lines, "g-nestedsystem")
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [
                &format!(
                    "registry: ignoring Wallpaper system entry \"Icons g-nestedsystem\": {:?} names a top-level folder, not one component",
                    folder.join("icons")
                ),
                &format!(
                    "registry: ignoring Wallpaper system entry \"Schemes g-nestedsystem\": {:?} names a top-level folder, not one component",
                    folder.join("color-schemes")
                ),
            ]
        );
    }

    /// A user data directory at or above the type's canonical system folder
    /// (`XDG_DATA_HOME=/usr`) makes that folder an install folder of the run:
    /// its direct child is a component, never a path inside a data directory
    /// that misses an install folder.
    #[test]
    fn a_user_data_root_above_the_system_folder_holds_the_canonical_install_folder() {
        let root = PathBuf::from("/usr");
        let folder = PathBuf::from("/usr/share/wallpapers/F");
        let entries = vec![RegistryEntry {
            name: "Canonical g-data-usr".to_string(),
            version: "1.0".to_string(),
            installed_path: folder.clone(),
            release_date: String::new(),
        }];
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = user_components_at(
                ComponentType::Wallpaper,
                entries,
                &[root],
                "/h",
                "/c",
                "/usr",
            );
        });

        assert_eq!(components.len(), 1, "{components:?} {lines:?}");
        assert_eq!(components[0].path, folder);
        assert!(naming(&lines, "g-data-usr").is_empty(), "{lines:?}");
    }

    /// The same with the home directory itself as the data root
    /// (`HOME=XDG_DATA_HOME=/usr`).
    #[test]
    fn a_home_that_is_the_data_root_above_the_system_folder_holds_the_canonical_install_folder() {
        let root = PathBuf::from("/usr");
        let folder = PathBuf::from("/usr/share/wallpapers/F");
        let entries = vec![RegistryEntry {
            name: "Canonical g-home-usr".to_string(),
            version: "1.0".to_string(),
            installed_path: folder.clone(),
            release_date: String::new(),
        }];
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = user_components_at(
                ComponentType::Wallpaper,
                entries,
                &[root],
                "/usr",
                "/usr/.config",
                "/usr",
            );
        });

        assert_eq!(components.len(), 1, "{components:?} {lines:?}");
        assert_eq!(components[0].path, folder);
        assert!(naming(&lines, "g-home-usr").is_empty(), "{lines:?}");
    }

    /// A path inside a data directory that is no direct child of one of the
    /// type's install folders is no component: a metadata file inside a
    /// package, and a child of another type's folder, each name no component
    /// and draw the line saying so, never the top-level line, whose words are
    /// false for them.
    #[test]
    fn a_user_registry_entry_not_directly_inside_a_type_install_folder_is_not_a_component() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let package = root.join("wallpapers/F/contents/metadata.json");
        let icon = root.join("icons/X");
        fs::create_dir_all(package.parent().unwrap()).unwrap();
        fs::write(&package, "{}").unwrap();
        fs::create_dir_all(&icon).unwrap();
        let entries = [
            ("Package g-inside-user", package.clone()),
            ("Icon g-inside-user", icon.clone()),
        ]
        .into_iter()
        .map(|(name, installed_path)| RegistryEntry {
            name: name.to_string(),
            version: "1.0".to_string(),
            installed_path,
            release_date: String::new(),
        })
        .collect();
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = user_components_at(
                ComponentType::Wallpaper,
                entries,
                std::slice::from_ref(&root),
                "/h",
                "/c",
                "/d",
            );
        });

        assert!(components.is_empty(), "{components:?}");
        let expected = [
            format!(
                "registry: ignoring Wallpaper entry \"Package g-inside-user\": {package:?} is not directly inside any Wallpaper install folder"
            ),
            format!(
                "registry: ignoring Wallpaper entry \"Icon g-inside-user\": {icon:?} is not directly inside any Wallpaper install folder"
            ),
        ];
        assert_eq!(
            naming(&lines, "g-inside-user")
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            expected
        );
    }

    /// A user run whose data, config and home directories are `/x/d`, `/x/c`
    /// and `/x/h` reads each registry path one way: a root, a data directory,
    /// an install folder of any type or a folder above one names a top-level
    /// folder; a direct child of one of the type's install folders is a
    /// component; a path in none of the data directories (the data home and
    /// the home directory's `.icons`) is outside them; any other path in one
    /// is not directly inside an install folder. A path holding a `..` step is
    /// outside whatever it folds to, since it can lead out of any directory it
    /// seems to sit in, and a path that is not absolute is outside too.
    #[test]
    fn each_user_registry_path_is_a_component_top_level_or_outside() {
        let roots = [
            PathBuf::from("/x/d"),
            PathBuf::from("/x/c"),
            PathBuf::from("/x/h"),
        ];
        let verdict = |component_type: ComponentType, path: &str| {
            let dirs = utils::InstallDirs::user_between(
                component_type,
                &roots,
                Path::new("/x/h"),
                Path::new("/x/c"),
                Path::new("/x/d"),
            );
            match admit(Path::new(path), &dirs) {
                Ok(_) => "component",
                Err(Refused::Outside(_)) => "outside",
                Err(Refused::TopLevel(_)) => "top-level",
                Err(Refused::NotChild(_)) => "not-child",
                Err(Refused::Sibling) => "sibling",
                Err(Refused::Nameless) => "nameless",
            }
        };
        let (wallpaper, cursor, scheme) = (
            ComponentType::Wallpaper,
            ComponentType::CursorTheme,
            ComponentType::ColorScheme,
        );
        let cases = [
            (wallpaper, "/x/h", "top-level"),
            (wallpaper, "/x/c", "top-level"),
            (wallpaper, "/x/d", "top-level"),
            (wallpaper, "/x", "top-level"),
            (wallpaper, "/", "top-level"),
            (wallpaper, "/x/d/wallpapers", "top-level"),
            (wallpaper, "/x/h/.icons", "top-level"),
            (cursor, "/x/h/.icons", "top-level"),
            (wallpaper, "/x/d/wallpapers/F", "component"),
            (wallpaper, "/x/d/wallpapers/F/metadata.json", "component"),
            (cursor, "/x/h/.icons/C", "component"),
            (scheme, "/x/h/dataA/color-schemes/S.colors", "outside"),
            (wallpaper, "/x/h/wallpapers/metadata.json", "outside"),
            (wallpaper, "/x/h/wallpapers", "outside"),
            (scheme, "/x/c/kdeglobals", "outside"),
            (scheme, "/y/S.colors", "outside"),
            (scheme, "/x/d/color-schemes/../../h/S.colors", "outside"),
            (wallpaper, ".", "outside"),
            (wallpaper, "./", "outside"),
            (wallpaper, "./*", "outside"),
            (wallpaper, "/x/d/wallpapers/..", "outside"),
            (wallpaper, "/x/d/wallpapers/x/..", "outside"),
            (wallpaper, "/x/d/icons/../wallpapers/F/contents", "outside"),
            (scheme, "/x/d/icons/../color-schemes/S.colors", "outside"),
            (
                wallpaper,
                "/x/d/wallpapers/F/contents/metadata.json",
                "not-child",
            ),
            (wallpaper, "/x/d/icons/X", "not-child"),
            (wallpaper, "/x/h/.icons/X", "not-child"),
        ];
        let wrong: Vec<(ComponentType, &str, &str, &str)> = cases
            .into_iter()
            .map(|(component_type, path, expected)| {
                (
                    component_type,
                    path,
                    expected,
                    verdict(component_type, path),
                )
            })
            .filter(|(.., expected, got)| expected != got)
            .collect();
        assert_eq!(wrong, Vec::new(), "(type, path, expected, got)");
    }

    /// A registry path that is not absolute names no component and is never a
    /// top-level folder: `.` folds to the empty path, which every directory
    /// "starts with", so the top-level arm would print for it while its words
    /// are false.
    #[test]
    fn a_relative_registry_entry_is_outside_not_a_top_level_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let entry = |name: &str, path: &str| RegistryEntry {
            name: name.to_string(),
            version: "1.0".to_string(),
            installed_path: PathBuf::from(path),
            release_date: String::new(),
        };
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = user_components_at(
                ComponentType::Wallpaper,
                vec![
                    entry("Dot g-relativeuser", "."),
                    entry("Dot slash g-relativeuser", "./"),
                    entry("Dot star g-relativeuser", "./*"),
                ],
                std::slice::from_ref(&root),
                "/h",
                "/c",
                "/d",
            );
        });

        assert!(components.is_empty(), "{components:?}");
        assert_eq!(
            naming(&lines, "g-relativeuser")
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [
                "registry: ignoring Wallpaper entry \"Dot g-relativeuser\": \".\" is outside the user data directories",
                "registry: ignoring Wallpaper entry \"Dot slash g-relativeuser\": \"./\" is outside the user data directories",
                "registry: ignoring Wallpaper entry \"Dot star g-relativeuser\": \"./*\" is outside the user data directories",
            ]
        );
    }

    /// The system arm of the relative-path class: same verdicts, the system
    /// arm's wording. `./*` reaches the scan as `.`: the reader drops a
    /// trailing `/*`.
    #[test]
    fn a_relative_system_registry_entry_is_outside_not_a_top_level_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("system");
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        let stuff = |name: &str, path: &str| {
            format!(
                "  <stuff category=\"299\">\n    <name>{name}</name>\n    <version>1.0</version>\n    <installedfile>{path}</installedfile>\n  </stuff>\n"
            )
        };
        fs::write(
            registry_dir.join("wallpaper.knsregistry"),
            format!(
                "<hotnewstuffregistry>\n{}{}{}</hotnewstuffregistry>\n",
                stuff("Dot g-relativesystem", "."),
                stuff("Dot slash g-relativesystem", "./"),
                stuff("Dot star g-relativesystem", "./*"),
            ),
        )
        .unwrap();
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = scan_system_components_trusting(
                ComponentType::Wallpaper,
                std::slice::from_ref(&root),
                |_| true,
            )
            .unwrap();
        });

        assert!(components.is_empty(), "{components:?}");
        assert_eq!(
            naming(&lines, "g-relativesystem")
                .into_iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            [
                "registry: ignoring Wallpaper system entry \"Dot g-relativesystem\": \".\" is outside the system data directories",
                "registry: ignoring Wallpaper system entry \"Dot slash g-relativesystem\": \"./\" is outside the system data directories",
                "registry: ignoring Wallpaper system entry \"Dot star g-relativesystem\": \".\" is outside the system data directories",
            ]
        );
    }

    /// A system registry entry naming a folder above the run's root, outside
    /// every root, names a top-level folder; one in no root and above none is
    /// outside the system data directories; one that folds onto a component
    /// through a `..` step is outside whatever it folds to.
    #[test]
    fn a_system_registry_entry_above_a_root_names_a_top_level_folder() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("system");
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        let elsewhere = dir.path().join("elsewhere/wallpapers/W");
        let dodger = root.join("wallpapers/../wallpapers/F");
        let stuff = |name: &str, path: &Path| {
            format!(
                "  <stuff category=\"299\">\n    <name>{name}</name>\n    <version>1.0</version>\n    <installedfile>{}</installedfile>\n  </stuff>\n",
                path.display()
            )
        };
        fs::write(
            registry_dir.join("wallpaper.knsregistry"),
            format!(
                "<hotnewstuffregistry>\n{}{}{}</hotnewstuffregistry>\n",
                stuff("Above g-sysclass", dir.path()),
                stuff("Away g-sysclass", &elsewhere),
                stuff("Dodger g-sysclass", &dodger),
            ),
        )
        .unwrap();
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = scan_system_components_trusting(
                ComponentType::Wallpaper,
                std::slice::from_ref(&root),
                |_| true,
            )
            .unwrap();
        });

        assert!(components.is_empty(), "{components:?}");
        assert_eq!(
            naming(&lines, "g-sysclass"),
            [
                &format!(
                    "registry: ignoring Wallpaper system entry \"Above g-sysclass\": {:?} names a top-level folder, not one component",
                    dir.path()
                ),
                &format!(
                    "registry: ignoring Wallpaper system entry \"Away g-sysclass\": {elsewhere:?} is outside the system data directories"
                ),
                &format!(
                    "registry: ignoring Wallpaper system entry \"Dodger g-sysclass\": {dodger:?} is outside the system data directories"
                ),
            ]
        );
    }

    /// Every folder below `root` that some type installs its components
    /// straight into, and each folder above one: each `.knsrc` `TargetDir`, the
    /// KPackage roots, and the SDDM and system icon directories.
    fn every_type_folder(root: &Path) -> Vec<PathBuf> {
        [
            "plasma",
            "plasma/plasmoids",
            "plasma/wallpapers",
            "plasma/look-and-feel",
            "plasma/desktoptheme",
            "plasma/comics",
            "kwin",
            "kwin/effects",
            "kwin/scripts",
            "kwin/tabbox",
            "aurorae",
            "aurorae/themes",
            "color-schemes",
            "sddm",
            "sddm/themes",
            "icons",
            "wallpapers",
        ]
        .into_iter()
        .map(|folder| root.join(folder))
        .collect()
    }

    /// The warning a registry entry naming `folder` draws.
    fn top_level_line(arm: &str, name: &str, folder: &Path) -> String {
        format!(
            "registry: ignoring {arm} {name:?}: {folder:?} names a top-level folder, not one component"
        )
    }

    /// No type's install folder, nor a folder above one, is a component of
    /// any type, its own or another's: only a direct child of one of the
    /// entry's own type's install folders is. Each type's user registry names
    /// every type's folder.
    #[test]
    fn no_install_folder_of_any_type_is_a_component_in_a_user_registry() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let folders = every_type_folder(&root);
        for &component_type in ComponentType::all() {
            let name = format!("{component_type} g-every-user");
            let entries = folders
                .iter()
                .map(|folder| RegistryEntry {
                    name: name.clone(),
                    version: "1.0".to_string(),
                    installed_path: folder.clone(),
                    release_date: String::new(),
                })
                .collect();
            let mut components = Vec::new();
            let lines = crate::testutil::logs::captured_logs_while(|| {
                components = user_components_at(
                    component_type,
                    entries,
                    std::slice::from_ref(&root),
                    "/h",
                    "/c",
                    "/d",
                );
            });

            assert!(components.is_empty(), "{component_type}: {components:?}");
            let arm = format!("{component_type} entry");
            let expected: Vec<String> = folders
                .iter()
                .map(|folder| top_level_line(&arm, &name, folder))
                .collect();
            assert_eq!(
                naming(&lines, &format!("{name:?}")),
                expected.iter().collect::<Vec<_>>(),
                "{component_type}"
            );
        }
    }

    /// The same for each type's trusted system registry.
    #[test]
    fn no_install_folder_of_any_type_is_a_component_in_a_system_registry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("system");
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        let folders = every_type_folder(&root);
        for &component_type in ComponentType::all() {
            let name = format!("{component_type} g-every-system");
            let stuff: String = folders
                .iter()
                .map(|folder| {
                    format!(
                        "  <stuff category=\"1\">\n    <name>{name}</name>\n    <version>1.0</version>\n    <installedfile>{}</installedfile>\n  </stuff>\n",
                        folder.display()
                    )
                })
                .collect();
            let file = component_type.registry_file().unwrap();
            fs::write(
                registry_dir.join(file),
                format!("<hotnewstuffregistry>\n{stuff}</hotnewstuffregistry>\n"),
            )
            .unwrap();
            let mut components = Vec::new();
            let lines = crate::testutil::logs::captured_logs_while(|| {
                components = scan_system_components_trusting(
                    component_type,
                    std::slice::from_ref(&root),
                    |_| true,
                )
                .unwrap();
            });

            assert!(components.is_empty(), "{component_type}: {components:?}");
            let arm = format!("{component_type} system entry");
            let expected: Vec<String> = folders
                .iter()
                .map(|folder| top_level_line(&arm, &name, folder))
                .collect();
            assert_eq!(
                naming(&lines, &format!("{name:?}")),
                expected.iter().collect::<Vec<_>>(),
                "{component_type}"
            );
        }
    }

    /// Two user entries naming one wallpaper folder, in two spellings, are one
    /// component: the first entry's.
    #[test]
    fn two_user_entries_for_one_install_are_one_component_the_first() {
        let root = PathBuf::from("/d");
        let folder = root.join("wallpapers/F");
        let entry = |name: &str, version: &str, installed_path: PathBuf| RegistryEntry {
            name: name.to_string(),
            version: version.to_string(),
            installed_path,
            release_date: String::new(),
        };
        let entries = vec![
            entry("First", "1.0", folder.join("metadata.json")),
            entry("Second", "0.9", folder.clone()),
            entry("Third", "0.8", folder.join("metadata.json/metadata.json")),
        ];

        let components =
            user_components_at(ComponentType::Wallpaper, entries, &[root], "/h", "/c", "/d");

        assert_eq!(
            components
                .iter()
                .map(|c| (c.name.as_str(), c.version.as_str(), c.path.as_path()))
                .collect::<Vec<_>>(),
            [("First", "1.0", folder.as_path())]
        );
    }

    /// A `--system` wallpaper entry resolves as a user one does: a deep
    /// metadata spelling to its folder, a lone file named `metadata.json` in
    /// the wallpapers directory to that file.
    #[test]
    fn a_system_wallpaper_entry_resolves_against_the_system_wallpapers_directory() {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("system");
        let wallpapers = system.join("wallpapers");
        let folder = wallpapers.join("F");
        let lone = wallpapers.join("metadata.json");
        fs::create_dir_all(&folder).unwrap();
        fs::write(&lone, "png").unwrap();
        let registry_dir = system.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(
            registry_dir.join("wallpaper.knsregistry"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>Folder</name>
    <version>1.0</version>
    <installedfile>{folder}/metadata.json/metadata.json/metadata.json</installedfile>
    <id>51</id>
  </stuff>
  <stuff category="299">
    <name>Lone</name>
    <version>1.0</version>
    <installedfile>{lone}</installedfile>
    <id>52</id>
  </stuff>
</hotnewstuffregistry>
"#,
                folder = folder.display(),
                lone = lone.display(),
            ),
        )
        .unwrap();

        let components = scan_system_components_trusting(
            ComponentType::Wallpaper,
            std::slice::from_ref(&system),
            |_| true,
        )
        .unwrap();

        assert_eq!(
            components
                .iter()
                .map(|c| (c.name.as_str(), c.directory_name.as_str(), c.path.as_path()))
                .collect::<Vec<_>>(),
            [
                ("Folder", "F", folder.as_path()),
                ("Lone", "metadata.json", lone.as_path()),
            ]
        );
    }

    /// A system registry entry naming the run's root is no component: a root
    /// holds components and is never one, so no update backs it up or replaces
    /// it.
    #[test]
    fn a_system_registry_entry_naming_a_run_root_is_not_a_component() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("system");
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(
            registry_dir.join("wallpaper.knsregistry"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>Root g-system</name>
    <version>1.0</version>
    <installedfile>{}</installedfile>
    <id>61</id>
  </stuff>
</hotnewstuffregistry>
"#,
                root.display()
            ),
        )
        .unwrap();
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = scan_system_components_trusting(
                ComponentType::Wallpaper,
                std::slice::from_ref(&root),
                |_| true,
            )
            .unwrap();
        });

        assert!(components.is_empty(), "{components:?}");
        assert_eq!(
            naming(&lines, "g-system"),
            [&format!(
                "registry: ignoring Wallpaper system entry \"Root g-system\": \"{}\" names a top-level folder, not one component",
                root.display()
            )]
        );
    }

    /// A system registry entry naming the type's install directory is no
    /// component either: an update would back up and replace every wallpaper
    /// in it.
    #[test]
    fn a_system_registry_entry_naming_an_install_directory_is_not_a_component() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("system");
        let wallpapers = root.join("wallpapers");
        fs::create_dir_all(&wallpapers).unwrap();
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(
            registry_dir.join("wallpaper.knsregistry"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>Root g-type-system</name>
    <version>1.0</version>
    <installedfile>{}</installedfile>
    <id>62</id>
  </stuff>
</hotnewstuffregistry>
"#,
                wallpapers.display()
            ),
        )
        .unwrap();
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = scan_system_components_trusting(
                ComponentType::Wallpaper,
                std::slice::from_ref(&root),
                |_| true,
            )
            .unwrap();
        });

        assert!(components.is_empty(), "{components:?}");
        assert_eq!(
            naming(&lines, "g-type-system"),
            [&format!(
                "registry: ignoring Wallpaper system entry \"Root g-type-system\": \"{}\" names a top-level folder, not one component",
                wallpapers.display()
            )]
        );
    }

    /// The system arm's version: an entry inside a data directory that is no
    /// direct child of one of the type's install folders is no component and
    /// draws the same line with the system wording.
    #[test]
    fn a_system_registry_entry_not_directly_inside_a_type_install_folder_is_not_a_component() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("system");
        let package = root.join("wallpapers/F/contents/metadata.json");
        let icon = root.join("icons/X");
        fs::create_dir_all(package.parent().unwrap()).unwrap();
        fs::write(&package, "{}").unwrap();
        fs::create_dir_all(&icon).unwrap();
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        let stuff = |name: &str, path: &Path| {
            format!(
                "  <stuff category=\"299\">\n    <name>{name}</name>\n    <version>1.0</version>\n    <installedfile>{}</installedfile>\n  </stuff>\n",
                path.display()
            )
        };
        fs::write(
            registry_dir.join("wallpaper.knsregistry"),
            format!(
                "<hotnewstuffregistry>\n{}{}</hotnewstuffregistry>\n",
                stuff("Package g-inside-system", &package),
                stuff("Icon g-inside-system", &icon),
            ),
        )
        .unwrap();
        let mut components = Vec::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            components = scan_system_components_trusting(
                ComponentType::Wallpaper,
                std::slice::from_ref(&root),
                |_| true,
            )
            .unwrap();
        });

        assert!(components.is_empty(), "{components:?}");
        assert_eq!(
            naming(&lines, "g-inside-system"),
            [
                &format!(
                    "registry: ignoring Wallpaper system entry \"Package g-inside-system\": {package:?} is not directly inside any Wallpaper install folder"
                ),
                &format!(
                    "registry: ignoring Wallpaper system entry \"Icon g-inside-system\": {icon:?} is not directly inside any Wallpaper install folder"
                ),
            ]
        );
    }

    /// A system root spelled with a parent segment finds its components as the
    /// normalized spelling does: containment is judged on normalized roots.
    #[test]
    fn a_system_root_spelled_with_a_parent_segment_finds_its_components() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("system");
        fs::create_dir_all(root.join("sub")).unwrap();
        let spelled = root.join("sub/..");
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        let folder = root.join("wallpapers/F");
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            registry_dir.join("wallpaper.knsregistry"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>F</name>
    <version>1.0</version>
    <installedfile>{}/metadata.json</installedfile>
    <id>51</id>
  </stuff>
</hotnewstuffregistry>
"#,
                folder.display()
            ),
        )
        .unwrap();

        let components = scan_system_components_trusting(
            ComponentType::Wallpaper,
            std::slice::from_ref(&spelled),
            |_| true,
        )
        .unwrap();

        assert_eq!(
            components
                .iter()
                .map(|c| c.path.clone())
                .collect::<Vec<_>>(),
            [folder]
        );
    }

    /// Of two entries naming one install, the store id cache keeps the first
    /// entry's id, the entry discovery lists and the writer rewrites.
    #[test]
    fn of_two_entries_for_one_install_the_store_id_cache_keeps_the_first() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("system");
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(
            registry_dir.join("wallpaper.knsregistry"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="299">
    <name>F</name>
    <installedfile>/usr/share/wallpapers/F/*</installedfile>
    <id>111</id>
  </stuff>
  <stuff category="299">
    <name>F</name>
    <installedfile>/usr/share/wallpapers/F/metadata.json</installedfile>
    <id>222</id>
  </stuff>
</hotnewstuffregistry>
"#,
        )
        .unwrap();

        let cache = build_id_cache_trusting(
            true,
            &dir.path().join("user"),
            std::slice::from_ref(&root),
            |_| true,
        );

        assert_eq!(
            cache,
            HashMap::from([(
                RegistryInstall {
                    component_type: ComponentType::Wallpaper,
                    path: PathBuf::from("/usr/share/wallpapers/F"),
                },
                111
            )])
        );
    }

    /// A registry that is not there, or whose path runs through a regular
    /// file, names nothing; one that is there but does not parse or cannot be
    /// read leaves what it names unknown, so it is listed as unread.
    #[test]
    fn a_registry_that_is_there_but_cannot_be_read_is_listed_as_unread() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let component = root.join("color-schemes/S.colors");
        let valid = root.join("colorschemes.knsregistry");
        fs::write(
            &valid,
            format!(
                "<hotnewstuffregistry><stuff category=\"112\"><name>S</name><installedfile>{}</installedfile></stuff></hotnewstuffregistry>",
                component.display()
            ),
        )
        .unwrap();
        let file = root.join("file");
        fs::write(&file, b"").unwrap();
        let torn = root.join("torn.knsregistry");
        fs::write(&torn, "<hotnewstuffregistry><stuff category=\"112\">").unwrap();
        let closed = root.join("closed.knsregistry");
        fs::write(&closed, "<hotnewstuffregistry></hotnewstuffregistry>").unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        let registries = [
            valid,
            root.join("absent.knsregistry"),
            file.join("under-a-file.knsregistry"),
            torn.clone(),
            closed.clone(),
        ];

        let registered =
            registered_in(&registries, &[root.to_path_buf()], utils::InstallDirs::user);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o644)).unwrap();

        assert_eq!(registered.paths, [component]);
        let unread: Vec<&Path> = registered
            .unread
            .iter()
            .map(|unread| match unread {
                UnreadRegistry::File { path, .. } => path.as_path(),
                UnreadRegistry::Directory { dir, .. } => {
                    panic!("a readable directory was unread: {dir:?}")
                }
            })
            .collect();
        let expected: &[&Path] = if privilege::is_root() {
            &[&torn]
        } else {
            &[&torn, &closed]
        };
        assert_eq!(unread, expected);
    }

    /// A `knewstuff3` directory that cannot be listed but opens every registry
    /// a run names holds no unread source: what the run reads there is known,
    /// and the registry still places its component.
    #[test]
    fn an_unlistable_directory_whose_registries_read_names_no_unread_source() {
        if privilege::is_root() {
            eprintln!("skipped: root lists a mode-0311 directory");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let knewstuff = dir.path().join("knewstuff3");
        fs::create_dir_all(&knewstuff).unwrap();
        let component = dir.path().join("color-schemes/S.colors");
        fs::create_dir_all(component.parent().unwrap()).unwrap();
        fs::write(&component, "[General]\n").unwrap();
        fs::write(
            knewstuff.join("colorschemes.knsregistry"),
            format!(
                "<hotnewstuffregistry><stuff category=\"112\"><name>S</name><installedfile>{}</installedfile></stuff></hotnewstuffregistry>",
                component.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&knewstuff, fs::Permissions::from_mode(0o311)).unwrap();

        let registered = user_registered(
            &knewstuff,
            &["colorschemes.knsregistry"],
            &[dir.path().to_path_buf()],
        );
        fs::set_permissions(&knewstuff, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            registered.paths,
            [component],
            "a registry in a directory without the read bit was not read"
        );
        assert_eq!(registered.unread, Vec::<UnreadRegistry>::new());
    }

    /// A registry that cannot be read under a directory that cannot be listed
    /// but can be searched keeps its own entry: the directory hid nothing.
    #[test]
    fn an_unread_registry_under_an_unlistable_directory_keeps_its_own_entry() {
        if privilege::is_root() {
            eprintln!("skipped: root lists a mode-0311 directory");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let knewstuff = dir.path().join("knewstuff3");
        fs::create_dir_all(&knewstuff).unwrap();
        fs::write(knewstuff.join("comic.knsregistry"), "not a registry\n").unwrap();
        fs::set_permissions(&knewstuff, fs::Permissions::from_mode(0o311)).unwrap();

        let registered = user_registered(
            &knewstuff,
            &["comic.knsregistry"],
            &[dir.path().to_path_buf()],
        );
        fs::set_permissions(&knewstuff, fs::Permissions::from_mode(0o755)).unwrap();

        let registry = knewstuff.join("comic.knsregistry");
        assert_eq!(
            registered.unread,
            [UnreadRegistry::File {
                error: format!(
                    "failed to parse knewstuff registry: \"{}\": missing <hotnewstuffregistry> root element",
                    registry.display()
                ),
                path: registry,
            }]
        );
    }

    /// Each way a registry file cannot be read names it in debug form, and text
    /// the file holds that did not parse keeps to the reason's one line.
    #[test]
    fn an_unread_registrys_reason_is_one_line_quoting_the_file() {
        if privilege::is_root() {
            eprintln!("skipped: root reads a mode-0000 file");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let knewstuff = dir.path().join("forged\nWARN g-unread");
        fs::create_dir_all(&knewstuff).unwrap();
        let closed = knewstuff.join("comic.knsregistry");
        fs::write(&closed, "").unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        fs::write(
            knewstuff.join("wallpaper.knsregistry"),
            "<hotnewstuffregistry><stuff><name>&forged\nWARN g-entity;</name></stuff></hotnewstuffregistry>\n",
        )
        .unwrap();

        let registered = user_registered(
            &knewstuff,
            &["comic.knsregistry", "wallpaper.knsregistry"],
            &[dir.path().to_path_buf()],
        );

        let reasons: Vec<String> = registered
            .unread
            .into_iter()
            .map(|unread| match unread {
                UnreadRegistry::File { error, .. } => error,
                UnreadRegistry::Directory { why, .. } => why,
            })
            .collect();
        let shown = format!("{}/forged\\nWARN g-unread", dir.path().display());
        assert_eq!(
            reasons,
            [
                format!("\"{shown}/comic.knsregistry\": Permission denied (os error 13)"),
                format!(
                    "failed to parse knewstuff registry: \"{shown}/wallpaper.knsregistry\": unresolved entity reference &forged\\nWARN g-entity;"
                ),
            ]
        );
    }

    /// A directory that can be listed but not searched hides every registry
    /// in it, so it is one source, named with its own failed search.
    #[test]
    fn an_unsearchable_directory_is_one_unread_source() {
        if privilege::is_root() {
            eprintln!("skipped: root searches a mode-0644 directory");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let knewstuff = dir.path().join("knewstuff3");
        fs::create_dir_all(&knewstuff).unwrap();
        fs::set_permissions(&knewstuff, fs::Permissions::from_mode(0o644)).unwrap();

        let registered = user_registered(
            &knewstuff,
            &["colorschemes.knsregistry", "comic.knsregistry"],
            &[dir.path().to_path_buf()],
        );
        fs::set_permissions(&knewstuff, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            registered.unread,
            [UnreadRegistry::Directory {
                dir: knewstuff,
                why: "Permission denied (os error 13)".to_string(),
            }]
        );
    }

    /// A candidate registry whose trust the check could not decide is unread,
    /// so a record beside a component it names is not pruned as unseen; a
    /// refused candidate is reported nowhere.
    #[test]
    fn a_registry_the_trust_check_cannot_look_at_is_unread() {
        let root = Path::new("/r");
        let files = ["comic.knsregistry", "colorschemes.knsregistry"];
        let (registries, unread) = system_registries(&[root.to_path_buf()], &files, |path| {
            match path.file_name().and_then(std::ffi::OsStr::to_str) {
                Some("knewstuff3" | "colorschemes.knsregistry") => Trust::Trusted,
                Some("comic.knsregistry") => Trust::Unreadable {
                    component: path.to_path_buf(),
                    error: std::io::Error::from_raw_os_error(nix::libc::EACCES),
                },
                _ => Trust::Refused,
            }
        });
        assert_eq!(
            registries,
            [root.join("knewstuff3/colorschemes.knsregistry")]
        );
        assert_eq!(unread.len(), 1, "{unread:?}");
        let UnreadRegistry::File { path, error } = &unread[0] else {
            panic!("a registry file was reported as a directory: {unread:?}");
        };
        assert_eq!(path, &root.join("knewstuff3/comic.knsregistry"));
        assert!(error.contains("Permission denied"), "{error:?}");

        // An unreadable directory hides every registry in it, with one entry.
        let (registries, unread) = system_registries(&[root.to_path_buf()], &files, |path| {
            if path.ends_with("knewstuff3") {
                Trust::Unreadable {
                    component: path.to_path_buf(),
                    error: std::io::Error::from_raw_os_error(nix::libc::EACCES),
                }
            } else {
                Trust::Refused
            }
        });
        assert!(registries.is_empty(), "{registries:?}");
        assert_eq!(unread.len(), 1, "{unread:?}");
        let UnreadRegistry::Directory { dir, why } = &unread[0] else {
            panic!("an unreadable directory was reported as a file: {unread:?}");
        };
        assert_eq!(dir, &root.join("knewstuff3"));
        assert_eq!(
            why,
            &format!(
                "cannot check {:?}: Permission denied (os error 13)",
                root.join("knewstuff3")
            )
        );

        let (registries, unread) =
            system_registries(&[root.to_path_buf()], &files, |_| Trust::Refused);
        assert!(
            registries.is_empty() && unread.is_empty(),
            "{registries:?} {unread:?}"
        );
    }

    /// A trusted system `knewstuff3` the run cannot search hides every
    /// registry in it from discovery too: no registry file under it is
    /// offered to the trust check, so no per-file line names one.
    #[test]
    fn an_unsearchable_system_directory_offers_no_registry_file() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static ASKED: AtomicUsize = AtomicUsize::new(0);
        if privilege::is_root() {
            eprintln!("skipped: root searches a mode-0644 directory");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let knewstuff = root.join("knewstuff3");
        fs::create_dir_all(&knewstuff).unwrap();
        fs::write(knewstuff.join("comic.knsregistry"), "not a registry\n").unwrap();
        fs::set_permissions(&knewstuff, fs::Permissions::from_mode(0o644)).unwrap();

        let registries = trusted_registries(&[root.to_path_buf()], "comic.knsregistry", |path| {
            if path.extension() == Some(std::ffi::OsStr::new("knsregistry")) {
                ASKED.fetch_add(1, Ordering::Relaxed);
            }
            true
        });
        let (no_files, no_unread) =
            system_registries(&[root.to_path_buf()], &[], |_| Trust::Trusted);
        fs::set_permissions(&knewstuff, fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(
            registries,
            Vec::<PathBuf>::new(),
            "an unsearchable directory offered a registry file"
        );
        assert_eq!(
            ASKED.load(Ordering::Relaxed),
            0,
            "the trust check was asked about a registry file"
        );
        assert!(
            no_files.is_empty() && no_unread.is_empty(),
            "a directory with no registry to hide drew a line: {no_files:?} {no_unread:?}"
        );
    }

    /// A run with no record scan has discovery alone to say why the components
    /// only an unsearchable trusted `knewstuff3` lists are missing: one line
    /// for the directory, whichever of its readers asks, for however many
    /// types and under whatever spelling of its root, and none for a registry
    /// file in it.
    #[test]
    fn a_system_directory_discovery_cannot_search_is_one_line() {
        // Stands in for the real trust check, which names each registry file
        // it cannot look at.
        fn trusted(path: &Path) -> bool {
            let registry = path.extension() == Some(std::ffi::OsStr::new("knsregistry"));
            if registry {
                log::warn!(target: "paths", "ignoring {path:?}");
            }
            !registry
        }

        if privilege::is_root() {
            eprintln!("skipped: root searches a mode-0644 directory");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("forged\nWARN g-left-out");
        let knewstuff = root.join("knewstuff3");
        fs::create_dir_all(&knewstuff).unwrap();
        fs::set_permissions(&knewstuff, fs::Permissions::from_mode(0o644)).unwrap();
        let roots = [root.clone(), root.join("../forged\nWARN g-left-out")];
        let user_knewstuff = dir.path().join("user");

        let lines = crate::testutil::logs::captured_logs_while(|| {
            for &component_type in ComponentType::all() {
                let map = load_registry_map_trusting(
                    component_type,
                    true,
                    &user_knewstuff,
                    &roots,
                    trusted,
                )
                .unwrap();
                assert!(map.is_empty(), "{map:?}");
                let components =
                    scan_system_components_trusting(component_type, &roots, trusted).unwrap();
                assert!(components.is_empty(), "{components:?}");
                let component =
                    InstalledComponent::new("S", "S", component_type, root.join("themes/S"))
                        .with_system(true);
                let target = registry_target_trusting(&component, &roots, &user_knewstuff, trusted);
                assert_eq!(target, None);
            }
            let cache = build_id_cache_trusting(true, &user_knewstuff, &roots, trusted);
            assert!(cache.is_empty(), "{cache:?}");
        });
        fs::set_permissions(&knewstuff, fs::Permissions::from_mode(0o755)).unwrap();

        let expected = format!(
            "registry: cannot read the KNewStuff registries in \"{}/forged\\nWARN g-left-out/knewstuff3\" (Permission denied (os error 13)); components only they list are left out of this run",
            dir.path().display()
        );
        assert_eq!(
            crate::testutil::logs::naming(&lines, "WARN g-left-out"),
            [&expected]
        );
    }

    /// Each scan asks the trust check about every system root: a root it
    /// cannot decide is an unread source at that scan, whatever an earlier
    /// scan in the process read there, and a refused one is no source at all.
    #[test]
    fn a_system_root_undecided_at_the_scan_is_an_unread_source() {
        let undecided = PathBuf::from("/r/secret/share");
        let candidates = [
            PathBuf::from("/r/user"),
            undecided.clone(),
            PathBuf::from("/r/srv"),
        ];
        let files = ["colorschemes.knsregistry"];
        let all_trusted = system_registered(&candidates, &files, |path| {
            if path.starts_with("/r/user") {
                Trust::Refused
            } else {
                Trust::Trusted
            }
        });
        assert_eq!(all_trusted.unread, Vec::<UnreadRegistry>::new());

        let registered = system_registered(&candidates, &files, |path| {
            if path.starts_with("/r/user") {
                Trust::Refused
            } else if path == Path::new("/r/secret/share") {
                Trust::Unreadable {
                    component: PathBuf::from("/r/secret"),
                    error: std::io::Error::from_raw_os_error(nix::libc::EACCES),
                }
            } else {
                Trust::Trusted
            }
        });

        let error = std::io::Error::from_raw_os_error(nix::libc::EACCES);
        assert_eq!(
            registered.unread,
            [UnreadRegistry::Directory {
                dir: undecided.join("knewstuff3"),
                why: format!("cannot check \"/r/secret\": {error}"),
            }]
        );
    }

    /// The record scan's directory line names an undecided root's reason after
    /// its component, inside that line's own parentheses.
    #[test]
    fn an_undecided_roots_reason_names_its_component_before_the_error() {
        let error = std::io::Error::from_raw_os_error(nix::libc::EACCES);
        assert_eq!(
            unread_root_reason(Path::new("/r/secret/share"), &error),
            "cannot check \"/r/secret/share\": Permission denied (os error 13)"
        );
    }

    /// A registry whose path holds a component too long to name cannot be
    /// there, so it names nothing and is not unread.
    #[test]
    fn a_registry_too_long_to_name_names_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let registry = dir
            .path()
            .join("n".repeat(300))
            .join("colorschemes.knsregistry");

        let registered = registered_in(
            &[registry],
            &[dir.path().to_path_buf()],
            utils::InstallDirs::user,
        );

        assert_eq!(registered.paths, Vec::<PathBuf>::new());
        assert_eq!(registered.unread, Vec::<UnreadRegistry>::new());
    }

    /// Writes `installed` as the `installedfile` of one registry entry each
    /// into `dir/knewstuff3/file`.
    fn write_registry_entries(dir: &Path, file: &str, installed: &[&Path]) {
        let registry_dir = dir.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        let stuff: String = installed
            .iter()
            .enumerate()
            .map(|(index, path)| {
                format!(
                    "  <stuff category=\"112\">\n    <name>E{index}</name>\n    <version>1.0</version>\n    <installedfile>{}</installedfile>\n    <id>{}</id>\n    <status>installed</status>\n  </stuff>\n",
                    path.display(),
                    index + 1,
                )
            })
            .collect();
        fs::write(
            registry_dir.join(file),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<hotnewstuffregistry>\n{stuff}</hotnewstuffregistry>\n"
            ),
        )
        .unwrap();
    }

    /// A registry entry spelled with a `..` step gets no record site: the scan
    /// refuses the spelling before it trusts the path's parent, though the
    /// folded path is one component.
    #[test]
    fn an_install_spelled_with_a_parent_step_gets_no_record_site() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let folded = data.join("wallpapers/F");
        let climbing = data.join("wallpapers/../wallpapers/F");
        write_registry_entries(&data, "wallpaper.knsregistry", &[&climbing]);
        let install_dirs =
            utils::InstallDirs::user(ComponentType::Wallpaper, std::slice::from_ref(&data));
        assert!(
            install_dirs.holds(&folded),
            "the folded path is no component"
        );

        let registered = registered_in(
            &[data.join("knewstuff3/wallpaper.knsregistry")],
            std::slice::from_ref(&data),
            utils::InstallDirs::user,
        );

        assert_eq!(
            registered.paths,
            Vec::<PathBuf>::new(),
            "a parent-step spelling got a record site"
        );
        assert_eq!(registered.unread, Vec::<UnreadRegistry>::new());
    }

    #[test]
    fn system_registry_components_come_from_the_system_roots_only() {
        let dir = tempfile::tempdir().unwrap();
        let system = dir.path().join("system");
        let scheme_dir = system.join("color-schemes");
        fs::create_dir_all(&scheme_dir).unwrap();
        let registered = scheme_dir.join("Nightfeed.colors");
        fs::write(&registered, "[General]\n").unwrap();
        // a distro package the store never shipped: on disk, in no system registry
        fs::write(scheme_dir.join("Unregistered.colors"), "[General]\n").unwrap();
        let registry_dir = system.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(
            registry_dir.join("colorschemes.knsregistry"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Nightfeed</name>
    <version>3.1</version>
    <installedfile>{registered}</installedfile>
    <id>42</id>
    <releasedate>2026-03-04</releasedate>
  </stuff>
  <stuff category="112">
    <name>Ghost</name>
    <version>9.9</version>
    <installedfile>/usr/share/color-schemes/Ghost.colors</installedfile>
    <id>43</id>
  </stuff>
  <stuff category="112">
    <name>Traversal</name>
    <version>9.9</version>
    <installedfile>{system}/color-schemes/../../../etc/passwd</installedfile>
    <id>44</id>
  </stuff>
</hotnewstuffregistry>
"#,
                registered = registered.display(),
                system = system.display(),
            ),
        )
        .unwrap();

        let components = scan_system_components_trusting(
            ComponentType::ColorScheme,
            std::slice::from_ref(&system),
            |_| true,
        )
        .unwrap();

        let mut names: Vec<&str> = components.iter().map(|c| c.name.as_str()).collect();
        names.sort_unstable();
        assert_eq!(names, vec!["Nightfeed"]);
        let nightfeed = components.iter().find(|c| c.name == "Nightfeed").unwrap();
        assert_eq!(nightfeed.path, registered);
        assert_eq!(nightfeed.version, "3.1");
        assert_eq!(nightfeed.release_date, "2026-03-04");
        assert!(nightfeed.is_system);
    }

    #[test]
    fn a_system_root_owned_by_the_user_is_not_a_registry_source() {
        if nix::unistd::Uid::effective().is_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let scheme = root.join("color-schemes/Evil.colors");
        fs::create_dir_all(scheme.parent().unwrap()).unwrap();
        fs::write(&scheme, "[General]\n").unwrap();
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(
            registry_dir.join("colorschemes.knsregistry"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Evil</name>
    <version>9.9</version>
    <installedfile>{}</installedfile>
    <id>1</id>
  </stuff>
</hotnewstuffregistry>
"#,
                scheme.display()
            ),
        )
        .unwrap();

        let components =
            scan_system_components(ComponentType::ColorScheme, std::slice::from_ref(&root))
                .unwrap();

        assert!(components.is_empty(), "{components:?}");
    }

    #[test]
    fn a_registry_file_without_the_root_element_is_an_error_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("colorschemes.knsregistry");
        fs::write(&path, "not a registry\n").unwrap();

        let err = read_registry_file(&path).unwrap_err();

        assert!(matches!(&err, Error::Parse { .. }), "{err}");
        assert!(
            err.to_string().contains(&path.display().to_string()),
            "{err}"
        );
    }

    /// A registry no record scan in this process warned about keeps the
    /// store-id cache's own line: the record scan's word covers the files it
    /// read, and nothing else.
    #[test]
    fn the_store_id_cache_names_a_registry_the_record_scan_did_not() {
        let dir = tempfile::tempdir().unwrap();
        let knewstuff = dir.path().join("knewstuff3");
        fs::create_dir_all(&knewstuff).unwrap();
        let registry = knewstuff.join("comic.knsregistry");
        fs::write(&registry, "not a registry\n").unwrap();

        let lines = crate::testutil::logs::captured_logs_while(|| {
            let cache = build_id_cache_trusting(
                false,
                &knewstuff,
                &[],
                crate::paths::is_trusted_system_path,
            );
            assert!(cache.is_empty(), "{cache:?}");
        });
        let expected = format!(
            "registry: {registry:?}: failed to parse knewstuff registry: missing <hotnewstuffregistry> root element"
        );
        assert!(lines.iter().any(|line| line == &expected), "{lines:?}");
    }

    #[test]
    fn a_trusted_system_registry_names_a_system_components_store_id() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("system");
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(
            registry_dir.join("plasmoids.knsregistry"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="705">
    <name>System Widget</name>
    <version>1.0</version>
    <installedfile>/usr/share/plasma/plasmoids/system-widget/metadata.json</installedfile>
    <id>5150</id>
  </stuff>
</hotnewstuffregistry>
"#,
        )
        .unwrap();

        let cache = build_id_cache_trusting(
            true,
            &dir.path().join("user"),
            std::slice::from_ref(&root),
            |_| true,
        );

        assert_eq!(
            cache.get(&RegistryInstall {
                component_type: ComponentType::PlasmaWidget,
                path: PathBuf::from("/usr/share/plasma/plasmoids/system-widget"),
            }),
            Some(&5150)
        );
    }

    #[test]
    fn a_system_entry_map_reads_the_trusted_system_registries_only() {
        let dir = tempfile::tempdir().unwrap();
        let user_knewstuff = dir.path().join("user-knewstuff3");
        fs::create_dir_all(&user_knewstuff).unwrap();
        fs::write(
            user_knewstuff.join("ksplash.knsregistry"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="708">
    <name>Example</name>
    <version>1.0</version>
    <installedfile>/usr/share/plasma/look-and-feel/org.example.theme</installedfile>
    <id>1</id>
  </stuff>
</hotnewstuffregistry>
"#,
        )
        .unwrap();
        let root = dir.path().join("system");
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(
            registry_dir.join("lookandfeel.knsregistry"),
            r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="722">
    <name>Example</name>
    <version>2.0</version>
    <installedfile>/usr/share/plasma/look-and-feel/org.example.theme</installedfile>
    <id>2</id>
    <releasedate>2026-05-06</releasedate>
  </stuff>
</hotnewstuffregistry>
"#,
        )
        .unwrap();

        let system_map = load_registry_map_trusting(
            ComponentType::GlobalTheme,
            true,
            &user_knewstuff,
            std::slice::from_ref(&root),
            |_| true,
        )
        .unwrap();

        assert_eq!(system_map.len(), 1, "{system_map:?}");
        let entry = system_map.get("org.example.theme").unwrap();
        assert_eq!(entry.version, "2.0");
        assert_eq!(entry.release_date, "2026-05-06");

        let user_map = load_registry_map_trusting(
            ComponentType::SplashScreen,
            false,
            &user_knewstuff,
            &[],
            |_| true,
        )
        .unwrap();

        assert_eq!(user_map.len(), 1, "{user_map:?}");
        assert_eq!(user_map.get("org.example.theme").unwrap().version, "1.0");
    }

    /// A `--system` run scans `/usr/share` alone, so a same-named widget under
    /// another system root, which no update touches, lends it no release date.
    #[test]
    fn a_system_widgets_date_is_never_another_roots() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        let entry = |data_dir: &str, date: &str| {
            format!(
                r#"<stuff category="705"><name>X</name><version>2.0</version><installedfile>{data_dir}/plasma/plasmoids/X/metadata.json</installedfile><id>1</id><releasedate>{date}</releasedate></stuff>"#
            )
        };
        fs::write(
            registry_dir.join("plasmoids.knsregistry"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?><hotnewstuffregistry>{}{}{}</hotnewstuffregistry>"#,
                entry("/gone", "2026-10-01"),
                entry(&root.display().to_string(), "2020-01-01"),
                entry("/usr/share", "2026-10-02"),
            ),
        )
        .unwrap();

        let map = load_registry_map_trusting(
            ComponentType::PlasmaWidget,
            true,
            &root.join("user-knewstuff3"),
            std::slice::from_ref(&root),
            |_| true,
        )
        .unwrap();

        assert_eq!(map["X"].release_date, "2026-10-02");
    }

    /// Two trusted system roots each holding a same-type, same-dir entry at a
    /// different version: the component's own root's entry answers the version
    /// read and its own root's registry is the write target.
    #[test]
    fn a_system_component_reads_and_targets_its_own_roots_entry() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let roots = [root.join("local"), root.join("share")];
        let installed = roots[1].join("color-schemes/Fake.colors");

        for (root, version) in roots.iter().zip(["1.0", "2.0"]) {
            let registry_dir = root.join("knewstuff3");
            fs::create_dir_all(&registry_dir).unwrap();
            fs::write(
                registry_dir.join("colorschemes.knsregistry"),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Fake</name>
    <version>{version}</version>
    <installedfile>{installed}</installedfile>
    <id>42</id>
  </stuff>
</hotnewstuffregistry>
"#,
                    installed = root.join("color-schemes/Fake.colors").display(),
                ),
            )
            .unwrap();
        }

        let component = InstalledComponent {
            name: "Fake".to_string(),
            directory_name: "Fake.colors".to_string(),
            version: "1.0".to_string(),
            component_type: ComponentType::ColorScheme,
            path: installed,
            is_system: true,
            release_date: String::new(),
        };
        let user_knewstuff = root.join("user-knewstuff3");

        let read = read_component_version_trusting(&component, &roots, &user_knewstuff, |_| true);
        assert_eq!(read.as_deref(), Some("2.0"));

        let target = registry_target_trusting(&component, &roots, &user_knewstuff, |_| true);
        assert_eq!(
            target,
            Some((roots[1].join("knewstuff3/colorschemes.knsregistry"), true))
        );
    }

    const SUDO_CHILD: &str = "PLASMOID_UPDATER_SUDO_TEST_CHILD";
    const SUDO_ROOT: &str = "PLASMOID_UPDATER_SUDO_TEST_ROOT";

    /// The system registry the sudo test writes: a foreign entry and one whose
    /// first line names another install and whose second names the one this
    /// run updates.
    fn system_registry(root: &Path) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE khotnewstuff3>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Foreign</name>
    <version>5.5</version>
    <installedfile>/usr/share/color-schemes/Foreign.colors</installedfile>
    <id>1</id>
  </stuff>
  <stuff category="112">
    <name>Fake</name>
    <version>1.0</version>
    <installedfile>/usr/share/color-schemes/Fake.colors</installedfile>
    <installedfile>{own}</installedfile>
    <id>42</id>
  </stuff>
</hotnewstuffregistry>
"#,
            own = root.join("color-schemes/Fake.colors").display(),
        )
    }

    fn system_scheme_update(root: &Path) -> AvailableUpdate {
        AvailableUpdate {
            installed: InstalledComponent {
                name: "Fake".to_string(),
                directory_name: "Fake.colors".to_string(),
                version: "1.0".to_string(),
                component_type: ComponentType::ColorScheme,
                path: root.join("color-schemes/Fake.colors"),
                is_system: true,
                release_date: String::new(),
            },
            content_id: 42,
            latest_version: "2.0".to_string(),
            download_url: "https://example.test/dl".to_string(),
            store_url: "https://store.kde.org/p/42".to_string(),
            release_date: "2026-02-02".to_string(),
            checksum: None,
            download_size: None,
        }
    }

    #[test]
    fn a_system_registry_update_writes_through_sudo_and_keeps_its_mode() {
        if std::env::var_os(SUDO_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(SUDO_ROOT).unwrap());
            let registry = root.join("knewstuff3/colorschemes.knsregistry");
            let done = root.join("child-done");

            let none = utils::InstallDirs::default();
            update_registry_file(&registry, &system_scheme_update(&root), true, &none).unwrap();

            let log = fs::read_to_string(root.join("sudo.log")).unwrap();
            let lines: Vec<&str> = log.lines().collect();
            assert_eq!(lines.len(), 4, "{log}");
            let temp = lines[0].strip_prefix("tee ").unwrap();
            assert_eq!(
                Path::new(temp).parent(),
                registry.parent(),
                "the temp file is not in the registry's own directory: {log}"
            );
            assert_eq!(
                lines[1],
                format!("chown --reference={} -- {temp}", registry.display()),
                "{log}"
            );
            assert_eq!(lines[2], format!("chmod 640 {temp}"), "{log}");
            assert_eq!(
                lines[3],
                format!("mv --no-target-directory -- {temp} {}", registry.display()),
                "{log}"
            );
            let written = fs::read_to_string(&registry).unwrap();
            assert_eq!(written.matches("<stuff ").count(), 3, "{written}");
            assert!(
                written.contains("<name>Foreign</name>"),
                "a foreign entry was lost: {written}"
            );
            // The `Fake` entry names another install (`/usr/share/...`) first
            // and this install second: a system write never rewrites it, drops
            // only this install's line, and appends this install's own entry.
            let other_install = written
                .split("<stuff")
                .find(|entry| entry.contains("/usr/share/color-schemes/Fake.colors"))
                .unwrap_or_else(|| panic!("the other install's entry was lost: {written}"));
            assert!(
                other_install.contains("<version>1.0</version>"),
                "a system write rewrote an entry naming another install first: {written}"
            );
            let own_component = root.join("color-schemes/Fake.colors").display().to_string();
            assert!(
                !other_install.contains(&own_component),
                "the other install's entry kept this install's line: {written}"
            );
            let own = written
                .split("<stuff")
                .find(|entry| entry.contains(&format!("<installedfile>{own_component}")))
                .unwrap_or_else(|| panic!("this install's entry was not appended: {written}"));
            assert!(own.contains("<version>2.0</version>"), "{written}");
            assert_eq!(
                fs::metadata(&registry).unwrap().mode() & 0o777,
                0o640,
                "the original mode was not kept"
            );
            fs::write(done, b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        let registry = registry_dir.join("colorschemes.knsregistry");
        fs::write(&registry, system_registry(&root)).unwrap();
        fs::set_permissions(&registry, fs::Permissions::from_mode(0o640)).unwrap();

        let fake_bin = root.join("bin");
        fs::create_dir_all(&fake_bin).unwrap();
        let sudo = fake_bin.join("sudo");
        fs::write(
            &sudo,
            format!(
                "#!/bin/sh\nif [ \"$1\" = -n ]; then shift; fi\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 case \"$1\" in tee) shift; exec tee \"$@\";; esac\nexec \"$@\"\n",
                log = root.join("sudo.log").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&sudo, fs::Permissions::from_mode(0o755)).unwrap();

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "registry::tests::a_system_registry_update_writes_through_sudo_and_keeps_its_mode",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    fake_bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env(SUDO_CHILD, "1")
            .env(SUDO_ROOT, &root)
            .output()
            .unwrap();

        assert!(
            output.status.success() && root.join("child-done").exists(),
            "child failed ({}; body completed: {})\n--- stdout\n{}\n--- stderr\n{}",
            output.status,
            root.join("child-done").exists(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// A sandbox whose `sudo` logs its argv to `sudo.log` and whose `tee`
    /// leaves the file write-only, as root's umask can leave a temp the run
    /// cannot read; its `knewstuff3` directory exists. The guard keeps the
    /// sandbox alive.
    fn sudo_sandbox() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(root.join("knewstuff3")).unwrap();
        let fake_bin = root.join("bin");
        fs::create_dir_all(&fake_bin).unwrap();
        let sudo = fake_bin.join("sudo");
        fs::write(
            &sudo,
            format!(
                "#!/bin/sh\nif [ \"$1\" = -n ]; then shift; fi\n\
                 printf '%s\\n' \"$*\" >> '{log}'\n\
                 case \"$1\" in tee) shift; exec tee \"$@\";; esac\nexec \"$@\"\n",
                log = root.join("sudo.log").display()
            ),
        )
        .unwrap();
        fs::set_permissions(&sudo, fs::Permissions::from_mode(0o755)).unwrap();
        let tee = fake_bin.join("tee");
        fs::write(
            &tee,
            "#!/bin/sh\ncat > \"$1\" || exit 1\nchmod 200 \"$1\" || exit 1\n",
        )
        .unwrap();
        fs::set_permissions(&tee, fs::Permissions::from_mode(0o755)).unwrap();
        (dir, root)
    }

    /// Runs `test` in a child inside `root`'s sandbox, and panics unless its
    /// body ran to the end. The child's `PATH` resolves `sudo` to the sandbox's
    /// fake, so no run of it can reach a real one.
    fn run_sudo_child(test: &str, root: &Path) {
        let fake_bin = root.join("bin");
        assert!(
            fake_bin.join("sudo").is_file(),
            "no fake sudo in {}",
            fake_bin.display()
        );
        let search = format!(
            "{}:{}",
            fake_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let resolved = std::process::Command::new("sh")
            .args(["-c", "command -v sudo"])
            .env_clear()
            .env("PATH", &search)
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&resolved.stdout).trim_end(),
            fake_bin.join("sudo").display().to_string(),
            "the child's PATH does not resolve sudo to the fake: {search}"
        );
        let filter = format!("registry::tests::{test}");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                filter.as_str(),
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", &search)
            .env("HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env(SUDO_CHILD, "1")
            .env(SUDO_ROOT, root)
            .output()
            .unwrap();
        assert!(
            output.status.success() && root.join("child-done").exists(),
            "child failed ({}; body completed: {})\n--- stdout\n{}\n--- stderr\n{}",
            output.status,
            root.join("child-done").exists(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[test]
    fn a_system_registry_write_flushes_a_temp_the_run_cannot_read() {
        if std::env::var_os(SUDO_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(SUDO_ROOT).unwrap());
            let registry = root.join("knewstuff3/colorschemes.knsregistry");
            let done = root.join("child-done");

            let none = utils::InstallDirs::default();
            if let Err(e) =
                update_registry_file(&registry, &system_scheme_update(&root), true, &none)
            {
                let log = fs::read_to_string(root.join("sudo.log")).unwrap_or_default();
                panic!("the write failed: {}\n--- sudo log\n{log}", e.quoted());
            }

            let log = fs::read_to_string(root.join("sudo.log")).unwrap();
            let lines: Vec<&str> = log.lines().collect();
            assert_eq!(lines.len(), 4, "{log}");
            let temp = lines[0].strip_prefix("tee ").unwrap();
            assert_eq!(
                Path::new(temp).parent(),
                registry.parent(),
                "the temp file is not in the registry's own directory: {log}"
            );
            assert_eq!(
                lines[1],
                format!("chown --reference={} -- {temp}", registry.display()),
                "the temp's owner was not set before its mode: {log}"
            );
            assert_eq!(
                lines[2],
                format!("chmod 640 {temp}"),
                "the temp's mode was not set before its content was flushed: {log}"
            );
            assert_eq!(
                lines[3],
                format!("mv --no-target-directory -- {temp} {}", registry.display()),
                "{log}"
            );
            let written = fs::read_to_string(&registry).unwrap();
            assert!(written.contains("<version>2.0</version>"), "{written}");
            assert_eq!(
                fs::metadata(&registry).unwrap().mode() & 0o777,
                0o640,
                "the original mode was not kept"
            );
            fs::write(done, b"ok").unwrap();
            return;
        }

        let (_dir, root) = sudo_sandbox();
        let registry = root.join("knewstuff3/colorschemes.knsregistry");
        fs::write(&registry, system_registry(&root)).unwrap();
        fs::set_permissions(&registry, fs::Permissions::from_mode(0o640)).unwrap();

        run_sudo_child(
            "a_system_registry_write_flushes_a_temp_the_run_cannot_read",
            &root,
        );
    }

    #[test]
    fn a_system_registry_that_vanished_is_created_readable() {
        if std::env::var_os(SUDO_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(SUDO_ROOT).unwrap());
            let registry = root.join("knewstuff3/colorschemes.knsregistry");
            let done = root.join("child-done");

            let none = utils::InstallDirs::default();
            if let Err(e) =
                update_registry_file(&registry, &system_scheme_update(&root), true, &none)
            {
                let log = fs::read_to_string(root.join("sudo.log")).unwrap_or_default();
                panic!("the write failed: {}\n--- sudo log\n{log}", e.quoted());
            }

            let log = fs::read_to_string(root.join("sudo.log")).unwrap();
            let lines: Vec<&str> = log.lines().collect();
            assert_eq!(lines.len(), 3, "{log}");
            let temp = lines[0].strip_prefix("tee ").unwrap();
            assert_eq!(
                lines[1],
                format!("chmod 644 {temp}"),
                "a registry created from nothing was not given the shared mode: {log}"
            );
            assert_eq!(
                fs::metadata(&registry).unwrap().mode() & 0o777,
                0o644,
                "a created registry is not readable to the user"
            );
            let written = fs::read_to_string(&registry).unwrap();
            assert!(written.contains("<version>2.0</version>"), "{written}");
            fs::write(done, b"ok").unwrap();
            return;
        }

        let (_dir, root) = sudo_sandbox();
        run_sudo_child("a_system_registry_that_vanished_is_created_readable", &root);
    }

    /// A system registry that became a link after the trust check is left
    /// alone through sudo: no privileged command runs, the link and the file
    /// it leads to keep their bytes, and the refusal is the changed line. A
    /// directory in a registry's place is refused before any command too.
    #[test]
    fn a_system_registry_that_became_a_link_is_not_replaced_through_sudo() {
        if std::env::var_os(SUDO_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(SUDO_ROOT).unwrap());
            let registry_dir = root.join("knewstuff3");
            let registry = registry_dir.join("colorschemes.knsregistry");
            let done = root.join("child-done");
            let before = fs::read_to_string(&registry).unwrap();

            let none = utils::InstallDirs::default();
            let result = update_registry_file(&registry, &system_scheme_update(&root), true, &none);
            let folder = root.join("folder.knsregistry");
            fs::create_dir_all(&folder).unwrap();
            let folder_result = write_registry(&folder, "new", None, true);

            let log = fs::read_to_string(root.join("sudo.log")).unwrap_or_default();
            let error = result.expect_err("a linked system registry was written");
            assert!(
                error
                    .to_string()
                    .contains("changed by another program during the update"),
                "the refusal draws no changed line: {error}"
            );
            assert!(folder_result.is_err(), "a directory was written over");
            assert!(
                log.is_empty(),
                "a privileged command ran for a linked registry or a directory: {log}"
            );
            assert_eq!(fs::read_to_string(root.join("elsewhere")).unwrap(), before);
            assert!(
                fs::symlink_metadata(&registry)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the link was replaced"
            );
            assert_eq!(entry_names(&registry_dir), ["colorschemes.knsregistry"]);
            fs::write(done, b"ok").unwrap();
            return;
        }

        let (_dir, root) = sudo_sandbox();
        fs::write(root.join("elsewhere"), system_registry(&root)).unwrap();
        std::os::unix::fs::symlink(
            root.join("elsewhere"),
            root.join("knewstuff3/colorschemes.knsregistry"),
        )
        .unwrap();

        run_sudo_child(
            "a_system_registry_that_became_a_link_is_not_replaced_through_sudo",
            &root,
        );
    }

    /// The root arm of [`write_registry`] leaves a linked system registry alone
    /// too. A user namespace gives the child an effective uid 0 without root,
    /// so a normal user runs this test.
    #[test]
    fn a_root_run_does_not_write_a_system_registry_through_a_link() {
        const ROOT_CHILD: &str = "PLASMOID_UPDATER_ROOT_TEST_CHILD";
        const ROOT_DIR: &str = "PLASMOID_UPDATER_ROOT_TEST_DIR";

        if std::env::var_os(ROOT_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(ROOT_DIR).unwrap());
            let registry_dir = root.join("knewstuff3");
            let registry = registry_dir.join("colorschemes.knsregistry");
            let done = root.join("child-done");

            assert!(
                privilege::is_root(),
                "the user namespace did not map the run to root"
            );
            assert!(
                std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path)
                    .next()
                    .is_some_and(|first| first.join("sudo").is_file())),
                "the sandbox's fake sudo is not first on PATH"
            );

            let result = write_registry(&registry, "new", Some("old"), true);

            assert!(
                result.is_err(),
                "a root run wrote through a linked system registry"
            );
            assert_eq!(fs::read_to_string(root.join("elsewhere")).unwrap(), "old");
            assert!(
                fs::symlink_metadata(&registry)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the link was replaced"
            );
            assert_eq!(entry_names(&registry_dir), ["colorschemes.knsregistry"]);
            fs::write(done, b"ok").unwrap();
            return;
        }

        let probe = std::process::Command::new("unshare")
            .args(["-Ur", "true"])
            .output();
        let Ok(probe) = probe else {
            eprintln!("skipped: no unshare to give the run an effective uid 0");
            return;
        };
        if !probe.status.success() {
            eprintln!("skipped: this host refuses unprivileged user namespaces");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(root.join("elsewhere"), "old").unwrap();
        std::os::unix::fs::symlink(
            root.join("elsewhere"),
            registry_dir.join("colorschemes.knsregistry"),
        )
        .unwrap();
        let fake_bin = root.join("bin");
        fs::create_dir_all(&fake_bin).unwrap();
        let sudo = fake_bin.join("sudo");
        fs::write(&sudo, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&sudo, fs::Permissions::from_mode(0o755)).unwrap();

        let output = std::process::Command::new("unshare")
            .arg("-Ur")
            .arg(std::env::current_exe().unwrap())
            .args([
                "registry::tests::a_root_run_does_not_write_a_system_registry_through_a_link",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    fake_bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env(ROOT_CHILD, "1")
            .env(ROOT_DIR, &root)
            .output()
            .unwrap();
        assert!(
            output.status.success() && root.join("child-done").exists(),
            "child failed ({}; body completed: {})\n--- stdout\n{}\n--- stderr\n{}",
            output.status,
            root.join("child-done").exists(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// A `--system` temp that cannot be flushed is never renamed: the write
    /// fails with the registry untouched, after the owner and mode steps.
    #[test]
    fn a_system_registry_temp_that_cannot_be_flushed_is_not_renamed() {
        if std::env::var_os(SUDO_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(SUDO_ROOT).unwrap());
            let registry_dir = root.join("knewstuff3");
            let registry = registry_dir.join("colorschemes.knsregistry");
            let done = root.join("child-done");

            let result = write_registry(&registry, "new", Some("old"), true);

            let log = fs::read_to_string(root.join("sudo.log")).unwrap_or_default();
            let steps: Vec<&str> = log
                .lines()
                .filter_map(|line| line.split(' ').next())
                .collect();
            assert!(
                result.is_err(),
                "a temp the run cannot flush was renamed: {log}"
            );
            assert_eq!(
                steps,
                ["tee", "chown", "chmod", "rm"],
                "the write ran past the failed flush: {log}"
            );
            assert_eq!(fs::read_to_string(&registry).unwrap(), "old");
            assert_eq!(
                entry_names(&registry_dir),
                ["colorschemes.knsregistry"],
                "a temp file stayed: {log}"
            );
            fs::write(done, b"ok").unwrap();
            return;
        }

        let (_dir, root) = sudo_sandbox();
        // The temp stays unreadable, so the open the fsync needs fails.
        let chmod = root.join("bin/chmod");
        fs::write(&chmod, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&chmod, fs::Permissions::from_mode(0o755)).unwrap();
        let tee = root.join("bin/tee");
        fs::write(&tee, "#!/bin/sh\numask 577\ncat > \"$1\"\n").unwrap();
        fs::write(root.join("knewstuff3/colorschemes.knsregistry"), "old").unwrap();

        run_sudo_child(
            "a_system_registry_temp_that_cannot_be_flushed_is_not_renamed",
            &root,
        );
    }

    /// A failed owner copy fails the write with the registry untouched: the
    /// temp never reaches the rename.
    #[test]
    fn a_system_registry_write_whose_owner_copy_fails_is_not_renamed() {
        if std::env::var_os(SUDO_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(SUDO_ROOT).unwrap());
            let registry_dir = root.join("knewstuff3");
            let registry = registry_dir.join("colorschemes.knsregistry");
            let done = root.join("child-done");
            let before = fs::read_to_string(&registry).unwrap();

            let none = utils::InstallDirs::default();
            let result = update_registry_file(&registry, &system_scheme_update(&root), true, &none);

            let log = fs::read_to_string(root.join("sudo.log")).unwrap_or_default();
            let steps: Vec<&str> = log
                .lines()
                .filter_map(|line| line.split(' ').next())
                .collect();
            assert!(
                result.is_err(),
                "a write whose owner copy failed reported success: {log}"
            );
            assert_eq!(
                steps,
                ["tee", "chown", "rm"],
                "the write ran past the failed owner copy: {log}"
            );
            assert_eq!(fs::read_to_string(&registry).unwrap(), before);
            assert_eq!(
                entry_names(&registry_dir),
                ["colorschemes.knsregistry"],
                "a temp file stayed: {log}"
            );
            fs::write(done, b"ok").unwrap();
            return;
        }

        let (_dir, root) = sudo_sandbox();
        let registry = root.join("knewstuff3/colorschemes.knsregistry");
        fs::write(&registry, system_registry(&root)).unwrap();
        fs::set_permissions(&registry, fs::Permissions::from_mode(0o640)).unwrap();
        let chown = root.join("bin/chown");
        fs::write(&chown, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&chown, fs::Permissions::from_mode(0o755)).unwrap();

        run_sudo_child(
            "a_system_registry_write_whose_owner_copy_fails_is_not_renamed",
            &root,
        );
    }

    /// A write that targets the registry path itself never replaces a link
    /// there: the arm's target is the registry, not whatever it leads to.
    #[test]
    fn a_system_registry_that_became_a_link_is_not_written_through() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        fs::write(&target, "old").unwrap();
        let registry = dir.path().join("colorschemes.knsregistry");
        std::os::unix::fs::symlink(&target, &registry).unwrap();

        let result = replace_registry(&registry, &registry, "new", Some("old"));

        assert!(result.is_err(), "a system write followed a link");
        assert_eq!(fs::read_to_string(&target).unwrap(), "old");
        assert_eq!(fs::read_link(&registry).unwrap(), target);
    }

    /// A registry swapped for a link while the write runs is left alone too:
    /// the fake `tee` moves it aside and links it to another file mid-write.
    #[test]
    fn a_system_registry_swapped_for_a_link_during_the_write_is_not_replaced() {
        if std::env::var_os(SUDO_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(SUDO_ROOT).unwrap());
            let registry_dir = root.join("knewstuff3");
            let registry = registry_dir.join("colorschemes.knsregistry");
            let done = root.join("child-done");
            let before = fs::read_to_string(&registry).unwrap();

            let result = write_registry(&registry, "new", Some(&before), true);

            assert!(
                result.is_err(),
                "a registry swapped for a link was written through"
            );
            assert_eq!(fs::read_to_string(root.join("aside")).unwrap(), before);
            assert!(
                fs::symlink_metadata(&registry)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the link was replaced"
            );
            assert_eq!(entry_names(&registry_dir), ["colorschemes.knsregistry"]);
            fs::write(done, b"ok").unwrap();
            return;
        }

        let (_dir, root) = sudo_sandbox();
        let registry = root.join("knewstuff3/colorschemes.knsregistry");
        fs::write(&registry, system_registry(&root)).unwrap();
        fs::set_permissions(&registry, fs::Permissions::from_mode(0o640)).unwrap();
        let tee = root.join("bin/tee");
        fs::write(
            &tee,
            format!(
                "#!/bin/sh\nmv '{registry}' '{aside}' && ln -s '{aside}' '{registry}' \
                 && cat > \"$1\"\n",
                registry = registry.display(),
                aside = root.join("aside").display()
            ),
        )
        .unwrap();

        run_sudo_child(
            "a_system_registry_swapped_for_a_link_during_the_write_is_not_replaced",
            &root,
        );
    }

    #[test]
    fn a_system_registry_that_is_a_link_is_not_an_update_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        let target = root.join("window-decorations.knsregistry");
        fs::write(&target, system_registry(&root)).unwrap();
        let registry = registry_dir.join("colorschemes.knsregistry");
        std::os::unix::fs::symlink(&target, &registry).unwrap();
        let component = system_scheme_update(&root).installed;

        // The real trust check refuses a symlink (paths::system_path_trust); a
        // tempdir root cannot pass its ownership check, so the seam's stand-in
        // carries the symlink rule.
        let trusted = |path: &Path| !path.is_symlink();
        let user_knewstuff = root.join("user-knewstuff3");
        assert_eq!(
            registry_target_trusting(
                &component,
                std::slice::from_ref(&root),
                &user_knewstuff,
                trusted
            ),
            None,
            "a linked system registry named an update target"
        );
        let map = load_registry_map_trusting(
            ComponentType::ColorScheme,
            true,
            &user_knewstuff,
            std::slice::from_ref(&root),
            trusted,
        )
        .unwrap();
        assert!(map.is_empty(), "a linked system registry was read: {map:?}");
    }

    #[test]
    fn the_system_registry_that_names_the_component_is_its_update_target() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let roots = [root.join("first"), root.join("second")];
        for (root, name) in roots.iter().zip(["Other.colors", "Target.colors"]) {
            let registry_dir = root.join("knewstuff3");
            fs::create_dir_all(&registry_dir).unwrap();
            fs::write(
                registry_dir.join("colorschemes.knsregistry"),
                format!(
                    r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>{name}</name>
    <installedfile>/usr/share/color-schemes/{name}</installedfile>
    <id>1</id>
  </stuff>
</hotnewstuffregistry>
"#
                ),
            )
            .unwrap();
        }

        let component = InstalledComponent {
            name: "Target".to_string(),
            directory_name: "Target.colors".to_string(),
            version: "1.0".to_string(),
            component_type: ComponentType::ColorScheme,
            path: PathBuf::from("/usr/share/color-schemes/Target.colors"),
            is_system: true,
            release_date: String::new(),
        };
        let target = system_registry_target(&component, &roots, |_| true);

        assert_eq!(
            target,
            Some(roots[1].join("knewstuff3/colorschemes.knsregistry")),
            "the second root's registry names the component"
        );
    }

    #[test]
    fn a_system_registry_under_a_root_the_user_owns_is_not_an_update_target() {
        if nix::unistd::Uid::effective().is_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let registry_dir = root.join("knewstuff3");
        fs::create_dir_all(&registry_dir).unwrap();
        fs::write(
            registry_dir.join("colorschemes.knsregistry"),
            system_registry(&root),
        )
        .unwrap();

        let component = InstalledComponent {
            name: "Fake".to_string(),
            directory_name: "Fake.colors".to_string(),
            version: "1.0".to_string(),
            component_type: ComponentType::ColorScheme,
            path: PathBuf::from("/usr/share/color-schemes/Fake.colors"),
            is_system: true,
            release_date: String::new(),
        };
        let target = system_registry_target(
            &component,
            std::slice::from_ref(&root),
            crate::paths::is_trusted_system_path,
        );

        assert_eq!(target, None);
    }

    #[test]
    fn a_registry_changed_during_the_update_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("colorschemes.knsregistry");
        fs::write(&path, "what another writer saved\n").unwrap();

        let result = write_registry_atomically(
            &path,
            "what we are saving",
            Some("what we read before the update"),
        );

        assert!(
            result.is_err(),
            "the write overwrote a concurrent change: {}",
            fs::read_to_string(&path).unwrap()
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "what another writer saved\n"
        );
    }

    /// No link beside the registry is written through either: one at the
    /// temp's own name, which `tee` would follow, or the registry's directory
    /// itself, which the rename would land outside. Neither runs a privileged
    /// command, and the registry and the link's target keep their bytes.
    #[test]
    fn a_system_write_follows_no_link_at_its_temp_or_its_directory() {
        if std::env::var_os(SUDO_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(SUDO_ROOT).unwrap());
            let registry_dir = root.join("knewstuff3");
            let registry = registry_dir.join("colorschemes.knsregistry");
            let temp = registry_dir.join(format!(
                ".colorschemes.knsregistry.tmp-{}",
                std::process::id()
            ));
            std::os::unix::fs::symlink(root.join("victim"), &temp).unwrap();
            let linked_dir = root.join("linked");
            std::os::unix::fs::symlink(&registry_dir, &linked_dir).unwrap();

            let at_temp = write_registry(&registry, "new", Some("old"), true);
            if fs::symlink_metadata(&temp).is_ok() {
                fs::remove_file(&temp).unwrap();
            }
            // A link to nothing: `tee` would create the file it names.
            std::os::unix::fs::symlink(root.join("nowhere"), &temp).unwrap();
            let at_dangling_temp = write_registry(&registry, "new", Some("old"), true);
            if fs::symlink_metadata(&temp).is_ok() {
                fs::remove_file(&temp).unwrap();
            }
            let in_linked_dir = write_registry(
                &linked_dir.join("colorschemes.knsregistry"),
                "new",
                Some("old"),
                true,
            );

            let log = fs::read_to_string(root.join("sudo.log")).unwrap_or_default();
            assert!(
                at_temp.is_err(),
                "a write went through a link at its temp: {log}"
            );
            assert!(
                at_dangling_temp.is_err() && !root.join("nowhere").exists(),
                "a write went through a dangling link at its temp: {log}"
            );
            assert!(
                in_linked_dir.is_err(),
                "a write followed its directory: {log}"
            );
            assert!(
                log.is_empty(),
                "a privileged command ran for a refused write: {log}"
            );
            assert_eq!(fs::read_to_string(root.join("victim")).unwrap(), "precious");
            assert_eq!(fs::read_to_string(&registry).unwrap(), "old");
            fs::write(root.join("child-done"), b"ok").unwrap();
            return;
        }

        let (_dir, root) = sudo_sandbox();
        fs::write(root.join("victim"), "precious").unwrap();
        fs::write(root.join("knewstuff3/colorschemes.knsregistry"), "old").unwrap();
        run_sudo_child(
            "a_system_write_follows_no_link_at_its_temp_or_its_directory",
            &root,
        );
    }

    /// A failed system write removes its temp as root: the run that made it
    /// through sudo may not write the registry's directory itself.
    #[test]
    fn a_failed_system_write_removes_its_temp_through_sudo() {
        if std::env::var_os(SUDO_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(SUDO_ROOT).unwrap());
            let registry_dir = root.join("knewstuff3");
            let registry = registry_dir.join("colorschemes.knsregistry");

            let result = write_registry(&registry, "new", Some("read before"), true);

            let log = fs::read_to_string(root.join("sudo.log")).unwrap();
            assert!(result.is_err(), "a changed registry was replaced: {log}");
            assert_eq!(
                log.lines().last().and_then(|line| line.split(' ').next()),
                Some("rm"),
                "the temp was not removed through sudo: {log}"
            );
            assert_eq!(fs::read_to_string(&registry).unwrap(), "old");
            assert_eq!(entry_names(&registry_dir), ["colorschemes.knsregistry"]);
            fs::write(root.join("child-done"), b"ok").unwrap();
            return;
        }

        let (_dir, root) = sudo_sandbox();
        fs::write(root.join("knewstuff3/colorschemes.knsregistry"), "old").unwrap();
        run_sudo_child("a_failed_system_write_removes_its_temp_through_sudo", &root);
    }

    /// A failed system write whose temp removal fails too names the temp it
    /// could not remove in one warning, and the caller still gets the write's
    /// own error.
    #[test]
    fn a_failed_system_write_whose_temp_removal_fails_names_the_temp() {
        if std::env::var_os(SUDO_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(SUDO_ROOT).unwrap());
            let registry_dir = root.join("knewstuff3");
            let registry = registry_dir.join("colorschemes.knsregistry");
            let temp = registry_dir.join(format!(
                ".colorschemes.knsregistry.tmp-{}",
                std::process::id()
            ));

            let mut outcome = None;
            let lines = crate::testutil::logs::captured_logs_while(|| {
                outcome = Some(write_registry(&registry, "new", Some("read before"), true));
            });
            let error = outcome
                .expect("the write did not run")
                .expect_err("a changed registry was replaced")
                .to_string();
            assert_eq!(
                error,
                format!(
                    "{}: changed by another program during the update",
                    registry.display()
                ),
                "the caller did not get the write's own error"
            );
            let expected =
                format!("registry: failed to remove {temp:?}: sudo command failed: rm refused");
            assert_eq!(
                naming(&lines, &format!("{temp:?}")),
                [&expected],
                "the failed temp removal drew no warning naming the temp"
            );
            fs::write(root.join("child-done"), b"ok").unwrap();
            return;
        }

        let (_dir, root) = sudo_sandbox();
        fs::write(root.join("knewstuff3/colorschemes.knsregistry"), "old").unwrap();
        let rm = root.join("bin/rm");
        fs::write(&rm, "#!/bin/sh\nprintf '%s\\n' 'rm refused' >&2\nexit 1\n").unwrap();
        fs::set_permissions(&rm, fs::Permissions::from_mode(0o755)).unwrap();
        run_sudo_child(
            "a_failed_system_write_whose_temp_removal_fails_names_the_temp",
            &root,
        );
    }

    /// The root arm puts the registry's owner and group on the temp before the
    /// rename. One mapped uid and gid cannot show the copied ownership, so the
    /// syscall trace does: an `fchown` on the temp before its `fchmod`.
    #[test]
    fn a_root_run_copies_the_registrys_owner_before_the_mode() {
        const ROOT_CHILD: &str = "PLASMOID_UPDATER_ROOT_TEST_CHILD";
        const ROOT_DIR: &str = "PLASMOID_UPDATER_ROOT_TEST_DIR";

        if std::env::var_os(ROOT_CHILD).is_some() {
            let root = PathBuf::from(std::env::var(ROOT_DIR).unwrap());
            let registry = root.join("knewstuff3/colorschemes.knsregistry");
            let done = root.join("child-done");

            assert!(
                privilege::is_root(),
                "the user namespace did not map the run to root"
            );
            write_registry(&registry, "new", Some("old"), true).unwrap();
            assert_eq!(fs::read_to_string(&registry).unwrap(), "new");
            fs::write(done, b"ok").unwrap();
            return;
        }

        let probe = std::process::Command::new("unshare")
            .args(["-Ur", "true"])
            .output();
        let Ok(probe) = probe else {
            eprintln!("skipped: no unshare to give the run an effective uid 0");
            return;
        };
        if !probe.status.success() {
            eprintln!("skipped: this host refuses unprivileged user namespaces");
            return;
        }
        let probe = std::process::Command::new("strace")
            .args(["-o", "/dev/null", "true"])
            .output();
        let Ok(probe) = probe else {
            eprintln!("skipped: no strace to trace the root arm's syscalls");
            return;
        };
        if !probe.status.success() {
            eprintln!("skipped: this host refuses strace");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir_all(root.join("knewstuff3")).unwrap();
        fs::write(root.join("knewstuff3/colorschemes.knsregistry"), "old").unwrap();
        let fake_bin = root.join("bin");
        fs::create_dir_all(&fake_bin).unwrap();
        let sudo = fake_bin.join("sudo");
        fs::write(&sudo, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&sudo, fs::Permissions::from_mode(0o755)).unwrap();
        let trace = root.join("trace.log");

        let output = std::process::Command::new("strace")
            .args(["-f", "-e", "trace=fchown,fchmod", "-o"])
            .arg(&trace)
            .arg("unshare")
            .arg("-Ur")
            .arg(std::env::current_exe().unwrap())
            .args([
                "registry::tests::a_root_run_copies_the_registrys_owner_before_the_mode",
                "--exact",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    fake_bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env(ROOT_CHILD, "1")
            .env(ROOT_DIR, &root)
            .output()
            .unwrap();
        assert!(
            output.status.success() && root.join("child-done").exists(),
            "child failed ({}; body completed: {})\n--- stdout\n{}\n--- stderr\n{}",
            output.status,
            root.join("child-done").exists(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );

        let log = fs::read_to_string(&trace).unwrap();
        let copied = log
            .lines()
            .position(|line| line.contains("fchown(") && line.contains(", 0, 0)"))
            .unwrap_or_else(|| panic!("the temp's owner was not copied: {log}"));
        let mode = log
            .lines()
            .position(|line| line.contains("fchmod("))
            .unwrap_or_else(|| panic!("the temp's mode was not set: {log}"));
        assert!(copied < mode, "the owner was copied after the mode: {log}");
    }
}
