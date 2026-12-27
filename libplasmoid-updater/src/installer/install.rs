// SPDX-License-Identifier: GPL-3.0-or-later
//
// Installation logic based on Apdatifier (https://github.com/exequtic/apdatifier) - MIT License
// and KDE Discover (https://invent.kde.org/plasma/discover) -
// GPL-2.0-only OR GPL-3.0-only OR LicenseRef-KDE-Accepted-GPL

use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs,
    io::{ErrorKind, Read},
    os::unix::{
        fs::{MetadataExt as _, PermissionsExt as _},
        process::CommandExt as _,
    },
    path::{Path, PathBuf},
};

use nix::{
    fcntl::{AT_FDCWD, AtFlags, OFlag, openat},
    sys::{
        signal::{Signal, killpg},
        stat::{Mode, fstatat},
    },
    unistd::Pid,
};

use super::ComponentFailure;
use crate::installer::privilege;
use crate::{
    FailureKind,
    paths::Trust,
    types::{ComponentType, InstalledComponent},
    version::normalize_version,
};

const COLOR_SCHEME_EXTENSIONS: &[&str] = &[".colors", ".colorscheme"];
const IMAGE_EXTENSIONS: &[&str] = &[".jpg", ".jpeg", ".png", ".webp", ".svg"];

/// The reason a download in no enabled image format cannot be named: only a
/// crate that turns on more of `imagesize`'s formats can reach this.
const UNSUPPORTED_IMAGE: &str = "not a PNG, JPEG or WebP image";

/// Suffixes of the hidden sibling paths the installer writes beside a
/// component: the tree being built, and the tree being replaced.
const TEMP_NEW_SUFFIX: &str = ".plasmoid-updater-new";
const TEMP_OLD_SUFFIX: &str = ".plasmoid-updater-old";

// --- Generic Recursive Directory Search ---

/// The deepest directory level a package search descends into. No KDE Store
/// package nests its root this far down, and an unbounded walk over a hostile
/// archive could overflow the stack.
const MAX_SEARCH_DEPTH: usize = 8;

/// Searches a directory tree breadth-first for the first directory matching the
/// predicate, so a shallow root always beats a deeper one.
fn find_in_dir<F>(dir: &Path, predicate: F) -> Option<PathBuf>
where
    F: Fn(&Path) -> bool + Copy,
{
    let mut queue = std::collections::VecDeque::from([(dir.to_path_buf(), 0)]);
    while let Some((dir, depth)) = queue.pop_front() {
        if predicate(&dir) {
            return Some(dir);
        }
        if depth >= MAX_SEARCH_DEPTH {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                // A link is not followed: it may point anywhere, including outside
                // the extract directory this search must stay in.
                if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                    queue.push_back((entry.path(), depth + 1));
                }
            }
        }
    }

    None
}

/// Searches a directory tree breadth-first for every directory matching the
/// predicate. A matched directory is not descended into: its children are part
/// of the match, not further matches.
fn find_all_in_dir<F>(dir: &Path, predicate: F) -> Vec<PathBuf>
where
    F: Fn(&Path) -> bool + Copy,
{
    let mut found = Vec::new();
    let mut queue = std::collections::VecDeque::from([(dir.to_path_buf(), 0)]);
    while let Some((dir, depth)) = queue.pop_front() {
        if predicate(&dir) {
            found.push(dir);
            continue;
        }
        if depth >= MAX_SEARCH_DEPTH {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                // A link is not followed: it may point anywhere, including outside
                // the extract directory this search must stay in.
                if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                    queue.push_back((entry.path(), depth + 1));
                }
            }
        }
    }
    found
}

/// Searches breadth-first for a file (not a directory) matching the predicate.
fn find_file_in_dir<F>(dir: &Path, predicate: F) -> Option<PathBuf>
where
    F: Fn(&Path) -> bool + Copy,
{
    let mut queue = std::collections::VecDeque::from([(dir.to_path_buf(), 0)]);
    while let Some((dir, depth)) = queue.pop_front() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            // A link is never the file searched for and is never descended
            // into: the search stays inside the extract directory.
            if file_type.is_file() && predicate(&path) {
                return Some(path);
            } else if file_type.is_dir() && depth < MAX_SEARCH_DEPTH {
                queue.push_back((path, depth + 1));
            }
        }
    }
    None
}

/// Whether `path` is a regular file, checked without following the final path
/// component: a FIFO, socket or device must never be opened as data, and
/// opening a FIFO for reading waits for a writer that may never come.
pub(crate) fn is_regular_file(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_file())
}

/// Whether `path` is a directory, checked without following it.
fn is_directory(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.file_type().is_dir())
}

/// The largest metadata file the installer or discovery reads whole.
///
/// A sparse archive member can declare gigabytes while the archive itself
/// stays small, so the extraction cap does not bound what a metadata read
/// pulls into memory.
pub(crate) const MAX_METADATA_BYTES: u64 = 1024 * 1024;

/// Whether a metadata file is small enough to read whole; a file whose size
/// cannot be read is not, and the caller reports it.
pub(crate) fn metadata_size_ok(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|metadata| metadata.len() <= MAX_METADATA_BYTES)
}

/// Reads a metadata file the installer owns, refusing one past the cap.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the metadata path is store-controlled: Display prints a newline in it raw"
)]
fn read_metadata_text(path: &Path) -> Result<String, ComponentFailure> {
    let size = path
        .symlink_metadata()
        .map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))?
        .len();
    if size > MAX_METADATA_BYTES {
        return Err(install_failure(format!(
            "{path:?} is larger than the {MAX_METADATA_BYTES}-byte metadata cap"
        )));
    }
    fs::read_to_string(path).map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))
}

/// Reads a metadata file for a read-only answer, skipping one past the cap
/// with a warning: such a caller has no failure row to report it on.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the path is store-controlled: Display prints a newline in it raw"
)]
fn read_metadata_for_query(path: &Path, target: &str) -> Option<String> {
    if !metadata_size_ok(path) {
        log::warn!(
            target: target,
            "ignoring {:?}: larger than the {MAX_METADATA_BYTES}-byte metadata cap",
            path.as_os_str()
        );
        return None;
    }
    fs::read_to_string(path).ok()
}

/// The metadata file names a component type reads: an SDDM theme's
/// `metadata.desktop` alone, every other type's both files.
fn metadata_file_names(component_type: ComponentType) -> &'static [&'static str] {
    if component_type == ComponentType::SddmTheme {
        &["metadata.desktop"]
    } else {
        &["metadata.json", "metadata.desktop"]
    }
}

/// The first read failure among a package's regular metadata files, so a
/// refusal names the file this module could not read rather than claiming the
/// package records no id.
fn unreadable_metadata(
    package_dir: &Path,
    component_type: ComponentType,
) -> Option<ComponentFailure> {
    metadata_file_names(component_type)
        .iter()
        .map(|name| package_dir.join(name))
        .filter(|path| is_regular_file(path))
        .find_map(|path| read_metadata_text(&path).err())
}

/// Drops a leading UTF-8 byte-order mark, which Qt accepts and serde rejects.
fn strip_bom(content: &str) -> &str {
    content.strip_prefix('\u{feff}').unwrap_or(content)
}

// --- Utility Functions ---

fn temp_sibling(path: &Path, suffix: &str) -> PathBuf {
    let name = path.file_name().unwrap_or_default();
    let mut temp_name = OsString::from(".");
    temp_name.push(name);
    temp_name.push(suffix);
    path.with_file_name(temp_name)
}

/// The component a hidden sibling belongs to, or `None` when `name` is not one.
fn installer_sibling_component(name: &str) -> Option<&str> {
    let stripped = name.strip_prefix('.')?;
    stripped
        .strip_suffix(TEMP_NEW_SUFFIX)
        .or_else(|| stripped.strip_suffix(TEMP_OLD_SUFFIX))
}

/// Returns whether `name` is one of the hidden siblings the installer writes
/// beside a component (a tree in flight, or an install record), which a scan
/// must never read as a component.
pub(crate) fn is_installer_sibling(name: &str) -> bool {
    installer_sibling_component(name).is_some() || super::record::is_record_name(name)
}

/// Whether a killed install left something beside `component` that a scan
/// must keep listing it for: its `.plasmoid-updater-old` sibling, or its
/// install record. A lone `.plasmoid-updater-new` sibling is a half copy that
/// never held the component, and is no leftover. A sibling the stat cannot
/// tell about counts as one, since it may be there.
pub(crate) fn has_interrupted_leftover_beside(component: &Path) -> bool {
    [
        temp_sibling(component, TEMP_OLD_SUFFIX),
        super::record::record_path(component),
    ]
    .into_iter()
    .any(|path| match path.symlink_metadata() {
        Ok(_) => true,
        Err(e) => crate::paths::absence(&e).is_none(),
    })
}

/// Returns whether `path` exists, without folding a failed lookup into "no":
/// an unsearchable parent is an error, not an absence.
fn path_present(path: &Path) -> Result<bool, ComponentFailure> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(ComponentFailure::io(FailureKind::Install, path, e)),
    }
}

/// Removes a hidden sibling left by an interrupted run, whatever it holds.
fn remove_leftover(path: &Path) -> Result<(), ComponentFailure> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => privilege::remove_dir_all(path),
        Ok(_) => privilege::remove_file(path),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(ComponentFailure::io(FailureKind::Install, path, e)),
    }
}

/// Removes a dead copy a swap left behind, warning rather than failing: the
/// tree the caller wants is installed already, so a cleanup failure must not
/// turn a good install into a failed one, but it must not vanish either.
///
/// The caller names the log target, so a recovery cleanup reads as one.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the path is store-controlled: Display prints a newline in it raw"
)]
fn remove_dead_copy(path: &Path, target: &str) {
    if let Err(e) = remove_leftover(path) {
        log::warn!(target: target, "failed to remove {path:?}: {}", e.message);
    }
}

/// Removes the tree a swap moved aside to `temp_old`, under the
/// `.plasmoid-updater-new` name where that one is free: a removal killed
/// halfway then leaves its rest under the name [`settle_hidden_siblings`]
/// always drops, never under the one it puts back when the component's folder
/// is gone by then.
fn remove_replaced_tree(temp_old: &Path, temp_new: &Path, target: &str) {
    let renamed = matches!(path_present(temp_old), Ok(true))
        && matches!(path_present(temp_new), Ok(false))
        && privilege::rename(temp_old, temp_new).is_ok();
    remove_dead_copy(if renamed { temp_new } else { temp_old }, target);
}

/// Installs a single file to `dest` atomically.
///
/// Copies `src` to a hidden sibling path (`.{name}.plasmoid-updater-new`), then
/// renames it into place. On POSIX this rename is atomic and replaces any existing
/// `dest` without a window where `dest` is absent.
pub(super) fn atomic_install_file(src: &Path, dest: &Path) -> Result<(), ComponentFailure> {
    if let Some(parent) = dest.parent() {
        privilege::create_dir_all(parent)?;
    }
    let temp = temp_sibling(dest, TEMP_NEW_SUFFIX);
    // Clean up a leftover from a previous crash
    remove_leftover(&temp)?;
    privilege::copy_file(src, &temp)?;
    privilege::rename(&temp, dest)?;
    Ok(())
}

/// Installs a directory to `dest` without a moment where `dest` is absent
/// wherever the platform allows it.
///
/// The new tree is built in `.{name}.plasmoid-updater-new`, then exchanged with
/// an existing `dest` in one step — `renameat2(RENAME_EXCHANGE)`, or
/// `mv --exchange` under sudo for a system path, wherever the kernel, the
/// filesystem and coreutils offer it — so every reader sees the whole old tree
/// or the whole new one. Otherwise the two-rename fallback runs, which has a
/// window where `dest` is absent and puts the old tree back if its second
/// rename fails. All paths are siblings in one parent directory, so they are on
/// the same filesystem.
pub(super) fn atomic_install_dir(src: &Path, dest: &Path) -> Result<(), ComponentFailure> {
    if let Some(parent) = dest.parent() {
        privilege::create_dir_all(parent)?;
    }
    let temp_new = temp_sibling(dest, TEMP_NEW_SUFFIX);
    let temp_old = temp_sibling(dest, TEMP_OLD_SUFFIX);

    settle_hidden_siblings(dest, "install")?;
    // A leftover that resisted removal would mix into the tree this install is
    // about to build, so the install fails rather than copy over it.
    remove_leftover(&temp_new)?;

    privilege::create_dir_all(&temp_new)?;
    privilege::copy_dir(src, &temp_new)?;

    if path_present(dest)? {
        let exchanged = if !privilege::needs_sudo(dest) {
            privilege::exchange(&temp_new, dest)?
        } else if privilege::mv_supports_exchange() {
            privilege::sudo_exchange(&temp_new, dest)?
        } else {
            false
        };
        if exchanged {
            // The exchange left the replaced tree under the temp name, and a
            // file destination leaves a file there.
            remove_dead_copy(&temp_new, "install");
            return Ok(());
        }
        swap_by_renames(&temp_new, dest, &temp_old)?;
    } else {
        privilege::rename(&temp_new, dest)?;
    }

    remove_replaced_tree(&temp_old, &temp_new, "install");
    Ok(())
}

/// The swap for a filesystem that refuses the atomic exchange: move the old
/// tree aside, then move the new one in.
fn swap_by_renames(temp_new: &Path, dest: &Path, temp_old: &Path) -> Result<(), ComponentFailure> {
    // The first rename cannot land on a non-empty directory.
    remove_leftover(temp_old)?;
    privilege::rename(dest, temp_old)?;
    if let Err(e) = privilege::rename(temp_new, dest) {
        // Put the old tree back rather than report a failure that leaves the
        // component's path empty.
        put_back(temp_old, dest);
        return Err(e);
    }
    Ok(())
}

/// Moves the old tree back after a failed swap, logging a failure to do so:
/// the component's path is empty at that point, so the record is the only
/// trace of the tree left behind.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the paths are store-controlled: Display prints a newline in them raw"
)]
fn put_back(temp_old: &Path, dest: &Path) {
    if let Err(e) = privilege::rename(temp_old, dest) {
        log::error!(
            target: "install",
            "failed to move {temp_old:?} back to {dest:?}: {}",
            e.message
        );
    }
}

/// Puts back every component an interrupted run stranded in a hidden sibling,
/// and drops the copies that never landed.
///
/// The caller holds the run lock, so a hidden tree seen here belongs to a run
/// that died rather than to one still working beside this one.
pub(crate) fn recover_interrupted_installs(system: bool) {
    for dir in recover_dirs(system) {
        recover_in_dir(&dir);
    }
}

/// The directories a recovery scan covers, each once: global themes and splash
/// screens share one directory, and a second scan of it would only repeat every
/// decision over the same siblings.
///
/// Under `--system`, a type folder that does not pass the trust check is left
/// out with the check's own warning: in a folder others can change, the repair
/// moves, restores and deletes nothing.
pub(super) fn recover_dirs(system: bool) -> Vec<PathBuf> {
    let dirs = listed_type_dirs(system);
    if system {
        keep_trusted_dirs(dirs, crate::paths::system_path_trust)
    } else {
        dirs
    }
}

/// Every type folder a scan covers, each once, before the trust check.
pub(super) fn listed_type_dirs(system: bool) -> Vec<PathBuf> {
    let types = if system {
        ComponentType::all()
    } else {
        ComponentType::all_user()
    };

    let mut dirs: Vec<PathBuf> = Vec::new();
    for &component_type in types {
        let dir = if system {
            component_type.system_path()
        } else {
            component_type.user_path()
        };
        if dir.as_os_str().is_empty() || dirs.contains(&dir) {
            continue;
        }
        dirs.push(dir);
    }
    dirs
}

/// The directories of `dirs` that pass `trust`: a `--system` folder anything
/// but root can change is never a repair's target.
fn keep_trusted_dirs(dirs: Vec<PathBuf>, trust: fn(&Path) -> Trust) -> Vec<PathBuf> {
    dirs.into_iter()
        .filter(|dir| matches!(trust(dir), Trust::Trusted))
        .collect()
}

/// The components a directory's hidden siblings name, once each.
fn sibling_component_names(dir: &Path) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return names;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if let Some(component) = installer_sibling_component(name)
            && !component.is_empty()
        {
            names.insert(component.to_string());
        }
    }
    names
}

/// Returns whether [`recover_interrupted_installs`] would find a hidden sibling
/// to settle. It walks the same directories and names the repair walks, so the
/// two cannot disagree, and it only reads.
pub(crate) fn has_interrupted_installs(system: bool) -> bool {
    recover_dirs(system)
        .iter()
        .any(|dir| !sibling_component_names(dir).is_empty())
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the component path is store-controlled: Display prints a newline in it raw"
)]
fn recover_in_dir(dir: &Path) {
    for component in sibling_component_names(dir) {
        let dest = dir.join(component);
        if let Err(e) = settle_hidden_siblings(&dest, "recover") {
            log::warn!(
                target: "recover",
                "failed to restore {dest:?}: {}",
                e.message
            );
        }
    }
}

/// The display name and install path of each component a killed run stranded
/// in its `.plasmoid-updater-old` sibling with no visible component beside it.
/// The install path is where the repair puts the component back.
///
/// A `-new` sibling alone is a half-copy that never held the component, and one
/// beside its component is a dead copy: neither is a component a check names.
pub(crate) fn stranded_components(system: bool) -> Vec<(String, PathBuf)> {
    recover_dirs(system)
        .iter()
        .flat_map(|dir| stranded_in_dir(dir))
        .collect()
}

/// The stranded components of one directory, each with its display name and
/// install path.
fn stranded_in_dir(dir: &Path) -> Vec<(String, PathBuf)> {
    let component_type = component_type_for_dir(dir);
    let mut stranded = Vec::new();
    for component in sibling_component_names(dir) {
        let dest = dir.join(&component);
        // An unreadable path is not a proven absence: reporting it would also
        // need a write to repair it.
        if path_present(&dest).unwrap_or(true) {
            continue;
        }
        let old = temp_sibling(&dest, TEMP_OLD_SUFFIX);
        if path_present(&old).unwrap_or(false) {
            stranded.push((
                stranded_display_name(&old, &component, component_type),
                dest,
            ));
        }
    }
    stranded
}

/// The component type a type folder holds, whose metadata reader a stranded
/// tree's display name uses: only `[SddmGreeterTheme]`'s folder reads its
/// metadata differently.
pub(super) fn component_type_for_dir(dir: &Path) -> ComponentType {
    ComponentType::all()
        .iter()
        .copied()
        .find(|component_type| {
            component_type.system_path() == dir
                || (!component_type.user_path().as_os_str().is_empty()
                    && component_type.user_path() == dir)
        })
        .unwrap_or(ComponentType::PlasmaWidget)
}

/// A stranded tree's display name from its metadata, or its directory name when
/// the metadata is unreadable.
fn stranded_display_name(
    tree: &Path,
    directory_name: &str,
    component_type: ComponentType,
) -> String {
    if component_type == ComponentType::SddmTheme {
        return sddm_metadata_value(tree, "Name").unwrap_or_else(|| directory_name.to_string());
    }
    crate::checker::read_metadata(tree, component_type)
        .and_then(|metadata| metadata.name().map(str::to_string))
        .unwrap_or_else(|| directory_name.to_string())
}

/// The display name a check gives a component an install record holds at a
/// path no discovered component sits at. An SDDM theme reads its
/// `[SddmGreeterTheme]` `Name` from its folder or its hidden swap sibling
/// without a warning of its own; every other type keeps the directory name the
/// record carries.
pub(crate) fn interrupted_component_name(component: &Path) -> String {
    let parent = component.parent().unwrap_or(component);
    interrupted_component_name_for(component, component_type_for_dir(parent))
}

fn interrupted_component_name_for(component: &Path, component_type: ComponentType) -> String {
    let directory_name = component
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    if component_type != ComponentType::SddmTheme {
        return directory_name;
    }
    for tree in [
        component.to_path_buf(),
        temp_sibling(component, TEMP_OLD_SUFFIX),
        temp_sibling(component, TEMP_NEW_SUFFIX),
    ] {
        if let Some(name) = sddm_metadata_value(&tree, "Name") {
            return name;
        }
    }
    directory_name
}

/// Settles the hidden siblings beside `dest` from the evidence they carry.
///
/// A swap moves the replaced tree aside, then moves the new one in, so the
/// siblings say how far the last run got. Beside a present `dest`, both are
/// dead copies: whatever was meant to land did. With `dest` missing, both
/// present means the second rename never landed, a kill before it ran or a
/// failure whose put-back also failed: `-new` holds the whole tree that run
/// built — the new install, or the backup a restore had copied in — while
/// `-old` holds the tree it moved aside; finishing the swap from `-new` is the
/// recovery, where putting `-old` back would restore the failed install.
/// `-new` alone was killed mid-copy, never held the component, and goes.
/// `-old` alone, with no `dest`, is only reachable after the second rename had
/// already put the built tree in `dest` and its cleanup was killed or failed,
/// and then `dest` was removed, as an uninstall does. It goes back all the
/// same, since a tree can be the only record a run left and is never dropped
/// on a guess; the next check offers the component's update again.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the component path is store-controlled: Display prints a newline in it raw"
)]
fn settle_hidden_siblings(dest: &Path, target: &str) -> Result<(), ComponentFailure> {
    let temp_new = temp_sibling(dest, TEMP_NEW_SUFFIX);
    let temp_old = temp_sibling(dest, TEMP_OLD_SUFFIX);

    let (dest_present, new_present, old_present) = (
        path_present(dest)?,
        path_present(&temp_new)?,
        path_present(&temp_old)?,
    );

    if dest_present {
        remove_replaced_tree(&temp_old, &temp_new, target);
        remove_dead_copy(&temp_new, target);
        return Ok(());
    }
    if new_present && old_present {
        privilege::rename(&temp_new, dest)?;
        remove_replaced_tree(&temp_old, &temp_new, target);
        log::info!(target: target, "finished an interrupted swap at {dest:?}");
        return Ok(());
    }
    if old_present {
        privilege::rename(&temp_old, dest)?;
        log::info!(target: target, "restored {dest:?} after an interrupted update");
        return Ok(());
    }
    remove_dead_copy(&temp_new, target);
    Ok(())
}

// --- Metadata ---

/// The root of a package in an extract directory: its shallowest directory
/// holding either metadata file, so a root `metadata.desktop` beats a nested
/// `contents/config/metadata.json`.
pub(super) fn find_package_dir(extract_dir: &Path) -> Option<PathBuf> {
    find_in_dir(extract_dir, |dir| {
        is_regular_file(&dir.join("metadata.json"))
            || is_regular_file(&dir.join("metadata.desktop"))
    })
}

/// Patches a `metadata.json` file to update the version and KPackageStructure fields.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the metadata path is store-controlled: Display prints a newline in it raw"
)]
pub(super) fn patch_metadata(
    metadata_path: &Path,
    component_type: ComponentType,
    new_version: &str,
) -> Result<(), ComponentFailure> {
    if !is_regular_file(metadata_path) {
        return Err(install_failure(format!(
            "{metadata_path:?} is not a regular file"
        )));
    }
    let content = read_metadata_text(metadata_path)?;
    let mut json: serde_json::Value = serde_json::from_str(strip_bom(&content))
        .map_err(|e| install_failure(format!("failed to parse {metadata_path:?}: {e}")))?;

    let Some(object) = json.as_object_mut() else {
        return Err(install_failure(format!(
            "{metadata_path:?} is not a JSON object"
        )));
    };

    if let Some(kpackage_type) = component_type.kpackage_type() {
        object.insert(
            "KPackageStructure".to_string(),
            serde_json::Value::String(kpackage_type.to_string()),
        );
    }

    // A KPlugin that is not an object is left alone rather than overwritten:
    // the file still installs, and the version check reports the mismatch.
    if let Some(kplugin) = object.get_mut("KPlugin") {
        match kplugin.as_object_mut() {
            Some(kplugin) => {
                kplugin.insert(
                    "Version".to_string(),
                    serde_json::Value::String(new_version.to_string()),
                );
            }
            None => log::warn!(target: "patch", "{metadata_path:?}: KPlugin is not an object"),
        }
    }

    let patched = serde_json::to_string_pretty(&json)
        .map_err(|e| install_failure(format!("failed to serialize {metadata_path:?}: {e}")))?;
    privilege::write_file(metadata_path, patched.as_bytes())?;

    Ok(())
}

/// Patches a `metadata.desktop` file to update the `X-KDE-PluginInfo-Version` field.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the metadata path is store-controlled: Display prints a newline in it raw"
)]
pub(super) fn patch_metadata_desktop(
    metadata_path: &Path,
    new_version: &str,
) -> Result<(), ComponentFailure> {
    if !is_regular_file(metadata_path) {
        return Err(install_failure(format!(
            "{metadata_path:?} is not a regular file"
        )));
    }
    let content = read_metadata_text(metadata_path)?;
    let line_ending = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut found = false;
    let patched: String = content
        .lines()
        .map(|line| {
            if line.starts_with("X-KDE-PluginInfo-Version=") {
                found = true;
                format!("X-KDE-PluginInfo-Version={new_version}")
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(line_ending);

    // Preserve trailing newline if original had one
    let patched = if content.ends_with('\n') && !patched.ends_with('\n') {
        patched + line_ending
    } else {
        patched
    };

    if !found {
        log::debug!(target: "patch", "no X-KDE-PluginInfo-Version field in {metadata_path:?}");
        return Ok(());
    }

    privilege::write_file(metadata_path, patched.as_bytes())?;
    Ok(())
}

/// The key and value a `metadata.desktop` line holds, ignoring the blanks
/// KConfig allows around the key and comment lines.
fn sddm_key_value(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim_matches(|c| matches!(c, ' ' | '\t' | '\r'));
    if trimmed.starts_with('#') || trimmed.starts_with(';') {
        return None;
    }
    let (key, value) = line.split_once('=')?;
    Some((key.trim_matches(|c| matches!(c, ' ' | '\t' | '\r')), value))
}

/// The section title a `metadata.desktop` line declares, found as the
/// freedesktop entry parser finds a section header: a `[` after a prefix
/// holding no `=` (a byte order mark included), a non-empty title up to `]`
/// holding no `[`, and only blanks or a comment after the closing bracket.
fn sddm_header_title(line: &str) -> Option<&str> {
    let trimmed = line.trim_start_matches([' ', '\t', '\r']);
    if trimmed.starts_with('#') || trimmed.starts_with(';') {
        return None;
    }
    let open = line.find('[')?;
    if line[..open].contains('=') {
        return None;
    }
    let rest = &line[open + 1..];
    let close = rest.find([']', '['])?;
    let (title, after) = rest.split_at(close);
    let after = after.strip_prefix(']')?;
    let after = after.trim_start_matches([' ', '\t', '\r']);
    (!title.is_empty() && (after.is_empty() || after.starts_with('#') || after.starts_with(';')))
        .then_some(title)
}

/// Replaces the `Version` line inside the `[SddmGreeterTheme]` section of a
/// `metadata.desktop` body with `Version=<new_version>`, or adds that line
/// inside the section where it has none. Every other byte of the body stays as
/// it was: line ends, comments and other sections' `Version` lines included.
fn patch_sddm_version_content(content: &str, new_version: &str) -> Option<String> {
    let mut lines: Vec<(&str, &str)> = Vec::new();
    let mut rest = content;
    while !rest.is_empty() {
        if let Some(at) = rest.find('\n') {
            let (through, tail) = rest.split_at(at + 1);
            let (body, ending) = match through.strip_suffix("\r\n") {
                Some(body) => (body, "\r\n"),
                None => (&through[..through.len() - 1], "\n"),
            };
            lines.push((body, ending));
            rest = tail;
        } else {
            lines.push((rest, ""));
            rest = "";
        }
    }
    let header = lines
        .iter()
        .position(|(body, _)| sddm_header_title(body) == Some(crate::checker::SDDM_SECTION))?;
    let is_header = |body: &str| sddm_header_title(body).is_some();
    let end = lines[header + 1..]
        .iter()
        .position(|(body, _)| is_header(body))
        .map_or(lines.len(), |offset| header + 1 + offset);
    let version_at = lines[header + 1..end]
        .iter()
        .position(|(body, _)| sddm_key_value(body).is_some_and(|(key, _)| key == "Version"))
        .map(|offset| header + 1 + offset);
    let eol = if lines.iter().any(|(_, ending)| *ending == "\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let insert_at = match version_at {
        Some(_) => None,
        None if end < lines.len() => Some(end),
        None => Some(lines.len()),
    };
    let mut out = String::with_capacity(content.len() + 32);
    for (index, (body, ending)) in lines.iter().enumerate() {
        if insert_at == Some(index) && end < lines.len() {
            out.push_str("Version=");
            out.push_str(new_version);
            out.push_str(eol);
        }
        if version_at == Some(index) {
            out.push_str("Version=");
            out.push_str(new_version);
        } else {
            out.push_str(body);
        }
        out.push_str(ending);
    }
    if insert_at == Some(lines.len()) {
        if lines.last().is_some_and(|(_, ending)| ending.is_empty()) {
            out.push_str(eol);
            out.push_str("Version=");
            out.push_str(new_version);
        } else {
            out.push_str("Version=");
            out.push_str(new_version);
            out.push_str(eol);
        }
    }
    Some(out)
}

/// Patches an SDDM theme's `metadata.desktop` `Version` line in its
/// `[SddmGreeterTheme]` section.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the metadata path is store-controlled: Display prints a newline in it raw"
)]
pub(super) fn patch_sddm_metadata_desktop(
    metadata_path: &Path,
    new_version: &str,
) -> Result<(), ComponentFailure> {
    if !is_regular_file(metadata_path) {
        return Err(install_failure(format!(
            "{metadata_path:?} is not a regular file"
        )));
    }
    let content = read_metadata_text(metadata_path)?;
    let Some(patched) = patch_sddm_version_content(&content, new_version) else {
        return Err(no_sddm_theme());
    };
    privilege::write_file(metadata_path, patched.as_bytes())?;
    Ok(())
}

/// Reads a value from an SDDM theme's `[SddmGreeterTheme]` section, trimmed of
/// the blanks, tabs and carriage returns around it. Only `metadata.desktop`
/// counts for this type: a `metadata.json` beside it changes nothing.
pub(super) fn sddm_metadata_value(package_dir: &Path, key: &str) -> Option<String> {
    let path = package_dir.join("metadata.desktop");
    if !is_regular_file(&path) || !metadata_size_ok(&path) {
        return None;
    }
    let content = fs::read_to_string(&path).ok()?;
    let entry = freedesktop_entry_parser::Entry::parse(content.as_bytes()).ok()?;
    let section = entry.section(crate::checker::SDDM_SECTION)?;
    section
        .attr(key)
        .first()
        .map(|value| crate::checker::trim_sddm_value(value).to_string())
        .filter(|value| !value.is_empty())
}

fn install_failure(message: impl Into<String>) -> ComponentFailure {
    ComponentFailure::new(FailureKind::Install, message)
}

// --- Plugin ID Resolution ---

/// The non-empty plugin id a package records, from `metadata.json`
/// `KPlugin.Id` when it carries one and from `metadata.desktop`
/// `X-KDE-PluginInfo-Name` otherwise. An SDDM theme reads `metadata.desktop`
/// alone: a `metadata.json` in its folder changes nothing.
///
/// Only a regular metadata file is read, and a `KPlugin` that is not an object
/// carries no id: either way the answer falls through to the next source.
pub(super) fn plugin_id(package_dir: &Path, component_type: ComponentType) -> Option<String> {
    if component_type == ComponentType::SddmTheme {
        desktop_plugin_id(package_dir)
    } else {
        json_plugin_id(package_dir).or_else(|| desktop_plugin_id(package_dir))
    }
}

/// The non-empty `KPlugin.Id` a package's `metadata.json` records.
fn json_plugin_id(package_dir: &Path) -> Option<String> {
    let metadata_path = package_dir.join("metadata.json");
    if !is_regular_file(&metadata_path) {
        return None;
    }
    let content = read_metadata_for_query(&metadata_path, "install")?;
    let json: serde_json::Value = serde_json::from_str(strip_bom(&content)).ok()?;
    json.get("KPlugin")?
        .get("Id")?
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// The non-empty `X-KDE-PluginInfo-Name` a package's `metadata.desktop`
/// records.
fn desktop_plugin_id(package_dir: &Path) -> Option<String> {
    let metadata_path = package_dir.join("metadata.desktop");
    if !is_regular_file(&metadata_path) {
        return None;
    }
    let content = read_metadata_for_query(&metadata_path, "install")?;
    desktop_entry_plugin_id(&content)
}

/// The id a `metadata.desktop` body records in its `[Desktop Entry]` group.
///
/// KConfig trims the key and the value and keeps the last duplicate, so a
/// raw prefix scan over every group reads a different id than KDE does.
fn desktop_entry_plugin_id(content: &str) -> Option<String> {
    let entry = freedesktop_entry_parser::Entry::parse(content.as_bytes()).ok()?;
    let section = entry.section("Desktop Entry")?;
    section
        .attr("X-KDE-PluginInfo-Name")
        .last()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .map(str::to_string)
}

/// The plugin id `kpackagetool6` addresses a package by: `metadata.json`'s
/// `KPlugin.Id` alone when the package holds a regular `metadata.json`
/// (`kpackagetool6` reads that file alone), `metadata.desktop`'s
/// `X-KDE-PluginInfo-Name` otherwise.
///
/// A `metadata.json` naming no id leaves the tool with the name `metadata`,
/// which is no component this module matched (measured 2026-11-29 on
/// `kpackagetool6` 2.0: `-u` of such a package exits 4 `Package plugin id not
/// specified` after deleting an installed `<type dir>/metadata` whose own
/// json names a `KPackageStructure`; one without it draws `Plugin metadata is
/// not installed.`, exit 2, and survives).
fn kpackagetool_plugin_id(package_dir: &Path) -> Option<String> {
    if is_regular_file(&package_dir.join("metadata.json")) {
        json_plugin_id(package_dir)
    } else {
        desktop_plugin_id(package_dir)
    }
}

/// Refuses a package root whose metadata entries are not regular files.
///
/// kpackagetool6 follows a symlinked `metadata.json` and installs whatever id
/// the link target names, and opening a FIFO waits for a writer that may never
/// come while the run holds the update lock. Both are refused before anything
/// reads or copies the package.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the metadata path is store-controlled: Display prints a newline in it raw"
)]
pub(super) fn verify_package_metadata(package_dir: &Path) -> Result<(), ComponentFailure> {
    for name in ["metadata.json", "metadata.desktop"] {
        let path = package_dir.join(name);
        match path.symlink_metadata() {
            Ok(metadata) if !metadata.file_type().is_file() => {
                return Err(install_failure(format!("{path:?} is not a regular file")));
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(ComponentFailure::io(FailureKind::Install, &path, e)),
        }
    }
    Ok(())
}

/// Refuses the package root `find_package_dir` returns when its metadata is
/// not a regular file; a tree with no package root is left to the install step.
pub(super) fn verify_extracted_package(extract_dir: &Path) -> Result<(), ComponentFailure> {
    match find_package_dir(extract_dir) {
        Some(package_dir) => verify_package_metadata(&package_dir),
        None => Ok(()),
    }
}

/// Refuses an extracted package holding an entry the installer would follow
/// out of its own tree.
///
/// kpackagetool6 dereferences every symlink in the package, so an absolute
/// link, or a relative one whose target leaves the package root, copies a file
/// the store never shipped; with `--system` that copy runs as root. A relative
/// link's text is not the path it resolves to: a link that walks through
/// another link cancels a component the real path does not, so the link is
/// resolved on the filesystem and must stay under the canonical root. A link
/// that cannot be resolved (dangling, looping) is refused the same way.
///
/// A kpackagetool package refuses a link that resolves to a directory as well:
/// the tool copies it recursively and follows it again on every level, so a
/// link to an ancestor multiplies the tree. A direct copy recreates a link
/// without following it, so it keeps a link to a directory inside the root; an
/// icon theme ships those.
///
/// The walk keeps its own stack, so a deep tree cannot overflow the stack, and
/// extraction has already bounded the number of entries.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the paths are store-controlled: Display prints a newline in them raw"
)]
pub(super) fn verify_package_tree(
    root: &Path,
    component_type: ComponentType,
) -> Result<(), ComponentFailure> {
    let canonical_root =
        fs::canonicalize(root).map_err(|e| ComponentFailure::io(FailureKind::Install, root, e))?;
    let refuses_directory_links = component_type.kpackage_type().is_some();
    // Reported once the whole tree is walked: a link that leaves the root is
    // the worse finding, and the chain that reaches outside runs through a
    // directory link, so its refusal must not hide the containment one.
    let mut directory_link: Option<(PathBuf, PathBuf)> = None;
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|e| ComponentFailure::io(FailureKind::Install, &dir, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| ComponentFailure::io(FailureKind::Install, &dir, e))?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|e| ComponentFailure::io(FailureKind::Install, &path, e))?;
            let file_type = metadata.file_type();
            if file_type.is_symlink() {
                let target = fs::read_link(&path)
                    .map_err(|e| ComponentFailure::io(FailureKind::Install, &path, e))?;
                if target.is_absolute() {
                    return Err(install_failure(format!(
                        "{path:?} is an absolute symlink, which the install would follow"
                    )));
                }
                if !link_target_stays_inside(&dir, &target, root) {
                    return Err(install_failure(format!(
                        "{path:?} points outside the package root: {target:?}"
                    )));
                }
                let resolved = fs::canonicalize(&path).map_err(|e| {
                    install_failure(format!(
                        "{path:?} points at a target that cannot be resolved: {e}"
                    ))
                })?;
                if !resolved.starts_with(&canonical_root) {
                    return Err(install_failure(format!(
                        "{path:?} points outside the package root: {target:?}"
                    )));
                }
                if refuses_directory_links && resolved.is_dir() && directory_link.is_none() {
                    directory_link = Some((path, resolved));
                }
            } else if file_type.is_dir() {
                pending.push(path);
            } else if !file_type.is_file() {
                return Err(install_failure(format!(
                    "{path:?} is not a regular file, directory or symlink"
                )));
            }
        }
    }
    if let Some((link, resolved)) = directory_link {
        return Err(install_failure(format!(
            "{link:?} resolves to the directory {resolved:?}, which kpackagetool6 copies recursively"
        )));
    }
    Ok(())
}

/// Whether `target`, resolved as text from `dir`, stays inside `root`.
///
/// This is the cheap first pass; a link whose text stays inside can still
/// resolve outside, which [`verify_package_tree`] then settles on disk.
fn link_target_stays_inside(dir: &Path, target: &Path, root: &Path) -> bool {
    let Ok(relative) = dir.strip_prefix(root) else {
        return false;
    };
    let mut resolved = PathBuf::new();
    for component in relative.components().chain(target.components()) {
        match component {
            std::path::Component::Normal(part) => resolved.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !resolved.pop() {
                    return false;
                }
            }
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return false,
        }
    }
    true
}

/// Refuses a store package whose plugin id names a different widget than the
/// installed component, before any install step runs.
///
/// A type whose installed side carries no id is not a widget and skips the
/// check. Once the installed side has one, a package whose metadata this
/// module cannot read, or whose readable metadata names no id, is refused as
/// well: skipping the comparison there is what lets a package install under
/// another id, which `kpackagetool6` reads from the package's own metadata.
pub(super) fn verify_package_plugin_id(
    extract_dir: &Path,
    component: &InstalledComponent,
) -> Result<(), ComponentFailure> {
    let Some(installed_id) = plugin_id(&component.path, component.component_type) else {
        return Ok(());
    };
    if component.component_type == ComponentType::SddmTheme {
        // The package side is the theme folder the archive installs; when the
        // archive has none, or several without its name, the install refuses
        // it with the theme-folder line once the install slot is near.
        let Ok(package_dir) = locate_sddm_theme_dir(extract_dir, &component.directory_name) else {
            return Ok(());
        };
        return plugin_id_refusal(&installed_id, Some(&package_dir), component.component_type);
    }
    let package_dir = find_package_dir(extract_dir);
    plugin_id_refusal(
        &installed_id,
        package_dir.as_deref(),
        component.component_type,
    )
}

/// Compares a package root's plugin id with the installed one, refusing a
/// different or missing id.
fn plugin_id_refusal(
    installed_id: &str,
    package_dir: Option<&Path>,
    component_type: ComponentType,
) -> Result<(), ComponentFailure> {
    match package_dir.and_then(|dir| plugin_id(dir, component_type)) {
        Some(package_id) if package_id == installed_id => Ok(()),
        Some(package_id) => Err(install_failure(format!(
            "store entry is a different widget: installed {installed_id:?}, package {package_id:?}"
        ))),
        None => Err(package_dir
            .and_then(|dir| unreadable_metadata(dir, component_type))
            .unwrap_or_else(|| {
                install_failure(format!(
                    "store entry is a different widget: installed {installed_id:?}, the package records no plugin id"
                ))
            })),
    }
}

// --- kpackagetool Installation ---

/// How long a `kpackagetool6` invocation may run before it is killed: a tool
/// that blocks would otherwise hold the update lock for as long as it waits.
const KPACKAGETOOL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// How long a killed child and its process group get to exit before they are
/// killed outright, and how long a pipe reader or the group probe may take to
/// answer: the bound the timeout path and the privileged command helpers give
/// every pipe they wait on.
pub(super) const KILL_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// How long the child gets to be reaped after the `SIGKILL`. A child the
/// signal cannot reach (a `sudo` the user may not signal) lives as long as its
/// command does, so waiting for it would hold the run and its lock until the
/// tool exits.
pub(super) const REAP_BOUND: std::time::Duration = std::time::Duration::from_secs(2);

fn kpackagetool_timeout() -> std::time::Duration {
    // A unit test cannot wait out the production deadline, so it may shorten it.
    #[cfg(test)]
    {
        if let Some(millis) = std::env::var("PU_TEST_KPACKAGETOOL_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
        {
            return std::time::Duration::from_millis(millis);
        }
    }
    KPACKAGETOOL_TIMEOUT
}

/// Builds a base `kpackagetool6` command with `-t <type>`, `sudo`, and
/// `--global` as needed, with the route it runs by.
///
/// The not-installed answer this module matches is English text and
/// kpackagetool prints it in the locale it inherits, so every call runs in the
/// C locale. `sudo` resets the environment, so there the locale goes through
/// `env`, which `sudo` passes on to the tool. A `--global` install runs under
/// umask 022 through [`privilege::umask_022_command`], on both the root route
/// and the `sudo` route, whatever the umask of the run or of `sudo` is.
fn kpackagetool_cmd(kpackage_type: &str, global: bool) -> (std::process::Command, Route) {
    let (mut cmd, route) = if global && !privilege::is_root() {
        let args = [
            OsStr::new("LC_ALL=C"),
            OsStr::new("LANGUAGE=C"),
            OsStr::new("kpackagetool6"),
        ];
        (
            privilege::umask_022_command("env", &args, true),
            Route::Elevated,
        )
    } else if global {
        let mut cmd = privilege::umask_022_command("kpackagetool6", &[], false);
        cmd.env("LC_ALL", "C").env("LANGUAGE", "C");
        (cmd, Route::Direct)
    } else {
        let mut cmd = std::process::Command::new("kpackagetool6");
        cmd.env("LC_ALL", "C").env("LANGUAGE", "C");
        (cmd, Route::Direct)
    };
    cmd.arg("-t").arg(kpackage_type);
    if global {
        cmd.arg("--global");
    }
    (cmd, route)
}

/// How a timed-out command's child relates to the tool it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Route {
    /// The child is the tool, running as this process's user.
    Direct,
    /// The child is the elevation command, which runs the tool as root and
    /// may put it in a session of its own, out of the child's process group.
    Elevated,
}

/// When the timed-out child was reaped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reaped {
    /// On its own or within the `SIGTERM` grace, before any `SIGKILL`.
    BeforeKill,
    /// Only after the `SIGKILL`.
    AfterKill,
    /// Not within [`REAP_BOUND`] after the `SIGKILL`.
    Never,
    /// Waiting for it failed.
    WaitFailed,
}

/// What signal 0 to the child's process group answered (kill(2)).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Probe {
    /// `ESRCH`: no process is left in the group.
    Empty,
    /// The signal could be sent: a process is left.
    Alive,
    /// `EPERM`: a process is left that this user may not signal.
    Denied,
    /// Any other error, which says nothing either way.
    Unknown,
}

impl Probe {
    fn from_answer(answer: nix::Result<()>) -> Self {
        match answer {
            Ok(()) => Self::Alive,
            Err(nix::errno::Errno::ESRCH) => Self::Empty,
            Err(nix::errno::Errno::EPERM) => Self::Denied,
            Err(_) => Self::Unknown,
        }
    }
}

/// What the timeout path saw of the child, its pipes and its group.
#[derive(Clone, Copy, Debug)]
struct Observed {
    route: Route,
    reaped: Reaped,
    /// Both pipe readers reached EOF within the bound.
    readers_finished: bool,
    probe: Probe,
}

/// Whether a timed-out tool is gone, judged from [`Observed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    /// Every observation a surviving tool cannot produce holds.
    Gone,
    /// Nothing shows a survivor, but nothing proves the tool gone either.
    MayRun,
    /// A process was seen after the kill: the group probe found one, or one
    /// still holds the pipes.
    Survivor,
}

impl Observed {
    /// The tool counts as gone only on a positive check. Both routes need EOF
    /// on both pipes and an empty group. On the direct route the child is the
    /// tool, so its reaped exit, after the `SIGKILL` too, means it ended. The
    /// elevation command exits only after its command does, but a `SIGKILL`
    /// ends it without the tool, so there only a reap before any `SIGKILL`
    /// counts.
    fn verdict(self) -> Verdict {
        if matches!(self.probe, Probe::Alive | Probe::Denied) || !self.readers_finished {
            return Verdict::Survivor;
        }
        let reaped = match self.route {
            Route::Direct => matches!(self.reaped, Reaped::BeforeKill | Reaped::AfterKill),
            Route::Elevated => self.reaped == Reaped::BeforeKill,
        };
        if reaped && self.probe == Probe::Empty {
            Verdict::Gone
        } else {
            Verdict::MayRun
        }
    }
}

/// Drains one of a child's pipes on its own thread.
pub(super) fn spawn_reader<R: Read + Send + 'static>(
    mut pipe: R,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = pipe.read_to_end(&mut buf);
        buf
    })
}

/// Joins `threads`, giving them until `deadline` to finish.
///
/// A thread still running at `deadline` is left detached and `false` is
/// returned: the caller decides what its absence means. A panicked thread
/// joins to its type's default, so the joined values keep their order.
///
/// The stdin writer in `privilege::write_via_sudo_tee` can outlive the command
/// it wrote to: a pipe holder this user may not signal keeps the read end open
/// without reading, so the writer waits for the holder's life, holding its copy
/// of the content. A pipe reader a give-up abandons is
/// left the same way, holding its buffer. Accepted: the call has already failed
/// at the bound, and both die with the process.
pub(super) fn join_bounded<T: Default + Send + 'static>(
    threads: Vec<std::thread::JoinHandle<T>>,
    deadline: std::time::Instant,
) -> (Vec<T>, bool) {
    loop {
        if threads.iter().all(std::thread::JoinHandle::is_finished) {
            break;
        }
        if std::time::Instant::now() >= deadline {
            return (Vec::new(), false);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let joined = threads
        .into_iter()
        .map(|thread| thread.join().unwrap_or_default())
        .collect();
    (joined, true)
}

/// Joins the pipe readers, giving them until `deadline` to finish.
///
/// A reader ends when every holder of its write end dies. A process that
/// outlived the kill keeps one open, so a plain join could hold the run; this
/// returns `false` instead.
pub(super) fn join_readers_bounded(
    readers: Vec<std::thread::JoinHandle<Vec<u8>>>,
    deadline: std::time::Instant,
) -> (Vec<Vec<u8>>, bool) {
    join_bounded(readers, deadline)
}

/// Probes `group` with signal 0 until it answers `ESRCH` or `deadline`
/// passes: a process the kill ended stays in the group until it is reaped.
fn probe_group(group: Pid, deadline: std::time::Instant) -> Probe {
    loop {
        let probe = Probe::from_answer(killpg(group, None));
        if probe == Probe::Empty || std::time::Instant::now() >= deadline {
            return probe;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// Polls `child` until it is reaped or `bound` passes; `Ok(false)` when it was
/// not.
pub(super) fn reap_within(
    child: &mut std::process::Child,
    bound: std::time::Duration,
) -> std::io::Result<bool> {
    let deadline = std::time::Instant::now() + bound;
    loop {
        if child.try_wait()?.is_some() {
            return Ok(true);
        }
        if std::time::Instant::now() >= deadline {
            return Ok(false);
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

/// Signals the child's process group, `SIGTERM` first and `SIGKILL` only when
/// the child is not reaped within [`KILL_GRACE`], and reports how the reaping
/// went.
///
/// A child reaped on the `SIGTERM` ends the function before the `SIGKILL`, so
/// a member that ignored the signal outlives it: a caller that needs the whole
/// group gone follows with [`end_leftover_group`]. A child still there
/// [`REAP_BOUND`] after the `SIGKILL` is left unreaped and the run goes on:
/// until it is reaped its pid, which is also the group's id, cannot be reused,
/// so the probe that follows never meets a stranger's group.
pub(super) fn terminate_group(child: &mut std::process::Child, group: Pid) -> Reaped {
    let _ = killpg(group, Signal::SIGTERM);
    match reap_within(child, KILL_GRACE) {
        Ok(true) => return Reaped::BeforeKill,
        Ok(false) => {}
        Err(_) => return Reaped::WaitFailed,
    }
    let _ = killpg(group, Signal::SIGKILL);
    match reap_within(child, REAP_BOUND) {
        Ok(true) => Reaped::AfterKill,
        Ok(false) => Reaped::Never,
        Err(_) => Reaped::WaitFailed,
    }
}

/// Ends what is left in `group` and answers the child's exit status when it
/// can be reaped within [`REAP_BOUND`].
///
/// A give-up leaves no member of the group running, except one this user may
/// not signal and one that left the group. The `SIGKILL` goes only when a
/// signal-0 probe answers that the group still holds a process: a child the
/// caller already reaped hands its pid — the group's id — back for reuse, and
/// a group that emptied in the meantime must not pass the signal to a stranger
/// that took the id. A group that still holds one is this child's; a group that
/// emptied and had its id taken by a new leader between the probe and the kill
/// is not detected. A member this user may not signal answers `EPERM` and
/// stays, as it does on the timeout path.
pub(super) fn end_leftover_group(
    child: &mut std::process::Child,
    group: Pid,
) -> Option<std::process::ExitStatus> {
    if Probe::from_answer(killpg(group, None)) == Probe::Alive {
        let _ = killpg(group, Signal::SIGKILL);
    }
    match reap_within(child, REAP_BOUND) {
        Ok(true) => child.wait().ok(),
        _ => None,
    }
}

/// Kills the timed-out child's group and gathers what [`Observed::verdict`]
/// judges. `wait_failed` marks a child whose wait already failed, which no
/// later reap makes a positive check.
fn observe_kill(
    child: &mut std::process::Child,
    group: Pid,
    readers: Vec<std::thread::JoinHandle<Vec<u8>>>,
    route: Route,
    wait_failed: bool,
) -> Observed {
    let reaped = terminate_group(child, group);
    let deadline = std::time::Instant::now() + KILL_GRACE;
    let (_, readers_finished) = join_readers_bounded(readers, deadline);
    Observed {
        route,
        reaped: if wait_failed {
            Reaped::WaitFailed
        } else {
            reaped
        },
        readers_finished,
        probe: probe_group(group, deadline),
    }
}

/// Runs `command` in its own process group, killing the whole group once
/// `timeout` has passed.
///
/// The child is given a null stdin whatever its caller set on the command, so
/// the tool never reads the caller's stdin. Stdout and stderr are drained while
/// the tool runs, so a child that fills a pipe cannot block the wait; a killed
/// group closes its pipes and both readers finish. The readers are joined with
/// a bound, because a descendant that survived the grace would otherwise keep
/// the run waiting. A killed run sets `process_may_still_run` unless
/// [`Observed::verdict`] finds the tool gone. A child that exits while a
/// descendant keeps the pipes open is the kept-pipes case: the tool is gone
/// but the descendant may not be, so the failure marks `kept_pipes_open` too.
pub(super) fn run_with_timeout(
    command: &mut std::process::Command,
    route: Route,
    timeout: std::time::Duration,
    tool: &str,
) -> Result<std::process::Output, ComponentFailure> {
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| install_failure(format!("failed to run {tool}: {e}")))?;
    let group = Pid::from_raw(child.id().cast_signed());
    let mut readers: Vec<std::thread::JoinHandle<Vec<u8>>> = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        readers.push(spawn_reader(stdout));
    }
    if let Some(stderr) = child.stderr.take() {
        readers.push(spawn_reader(stderr));
    }

    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let (drained, finished) =
                    join_readers_bounded(readers, std::time::Instant::now() + KILL_GRACE);
                if !finished {
                    let _ = end_leftover_group(&mut child, group);
                    let mut failure =
                        install_failure(format!("{tool} exited but kept its output pipes open"));
                    failure.process_may_still_run = true;
                    failure.kept_pipes_open = true;
                    return Err(failure);
                }
                let mut drained = drained.into_iter();
                let stdout = drained.next().unwrap_or_default();
                let stderr = drained.next().unwrap_or_default();
                return Ok(std::process::Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) if std::time::Instant::now() >= deadline => {
                let verdict = observe_kill(&mut child, group, readers, route, false).verdict();
                let message = if verdict == Verdict::Survivor {
                    format!(
                        "{tool} timed out after {} s and is still running",
                        timeout.as_secs()
                    )
                } else {
                    format!("{tool} timed out after {} s", timeout.as_secs())
                };
                let mut failure = install_failure(message);
                failure.process_may_still_run = verdict != Verdict::Gone;
                return Err(failure);
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(25)),
            Err(e) => {
                let verdict = observe_kill(&mut child, group, readers, route, true).verdict();
                let mut failure = install_failure(format!("failed to wait for {tool}: {e}"));
                failure.process_may_still_run = verdict != Verdict::Gone;
                return Err(failure);
            }
        }
    }
}

/// The message a failed `kpackagetool6` run reports.
///
/// Both streams carry answers the tool prints (the not-installed text is on
/// stdout), so the detail is built from stderr first and then stdout, and falls
/// back to the exit status rather than reporting nothing.
fn kpackagetool_failure(output: &std::process::Output) -> ComponentFailure {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = match (stderr.trim(), stdout.trim()) {
        ("", "") => crate::error::command_failure("kpackagetool6", &output.status),
        (stderr, "") => stderr.to_string(),
        ("", stdout) => stdout.to_string(),
        (stderr, stdout) => format!("{stderr}\n{stdout}"),
    };
    install_failure(format!("kpackagetool6 failed: {detail}"))
}

/// Installs or updates a component package using `kpackagetool6`.
///
/// `-u` alone is what a stale kpackage entry needs: kpackagetool answers a
/// package whose `KPlugin.Id` has no installed directory with exit status 2 and
/// `is not installed` on either stream. That answer on the component's own
/// directory means the tool does not recognise the installed tree, and `-i`
/// would refuse it, so the package is copied over the tree instead. Every
/// other failure is reported with the tool's own output, so a failed update is
/// never turned into a remove and reinstall. Nothing is removed with `-r`.
///
/// A package with no plugin id for the tool keeps the tool's failure on that
/// answer instead of being copied over the tree. [`prepare_package`] refuses
/// such a package before any install starts, so no update reaches that guard:
/// it is defence in depth for a caller that skips the preparation.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the component path is store-controlled: Display prints a newline in it raw"
)]
fn install_via_kpackagetool(
    package_dir: &Path,
    component: &InstalledComponent,
    global: bool,
) -> Result<(), ComponentFailure> {
    let kpackage_type = component.component_type.kpackage_type().ok_or_else(|| {
        install_failure(format!(
            "{} does not support kpackagetool6",
            component.component_type
        ))
    })?;
    let timeout = kpackagetool_timeout();

    let (mut command, route) = kpackagetool_cmd(kpackage_type, global);
    let output = run_with_timeout(
        command.arg("-u").arg(package_dir),
        route,
        timeout,
        "kpackagetool6",
    )?;
    if output.status.success() {
        return Ok(());
    }

    let not_installed = output.status.code() == Some(2)
        && (String::from_utf8_lossy(&output.stderr).contains("is not installed")
            || String::from_utf8_lossy(&output.stdout).contains("is not installed"));
    // An id-less package draws the same answer, but it is one kpackagetool
    // refuses to install at all, so it stays a failure.
    if !not_installed || kpackagetool_plugin_id(package_dir).is_none() {
        return Err(kpackagetool_failure(&output));
    }

    // A package with a plugin id reaches kpackagetool only when the component's
    // directory is named after that id, so that directory is the component's
    // own and is in place: the tool does not recognise it as installed, and
    // `-i` would answer "already exists". Copying the package over the tree
    // installs it.
    log::info!(
        target: "install",
        "{:?}: kpackagetool6 does not recognise {:?}, which is in place; copying the package there",
        component.name,
        component.path,
    );
    atomic_install_dir(package_dir, &component.path)
}

/// Finds a package's root in an extracted tree, patches its metadata for the
/// new version, and refuses a package `kpackagetool6` reads no plugin id for,
/// the id it addresses a package by.
///
/// The caller decides what a refusal means: a type without a direct fallback
/// fails the update there, before its install slot is taken; a type with one
/// keeps trying, since the fallback may install the package.
pub(super) fn prepare_package(
    extract_dir: &Path,
    component: &InstalledComponent,
    new_version: &str,
) -> Result<PathBuf, ComponentFailure> {
    let package_dir = find_package_dir(extract_dir)
        .ok_or_else(|| install_failure("no metadata.json or metadata.desktop found in package"))?;

    let metadata_json = package_dir.join("metadata.json");
    let metadata_desktop = package_dir.join("metadata.desktop");

    if is_regular_file(&metadata_json) {
        // A metadata.json kpackagetool cannot read as an object is what it
        // would install blind: refuse the package before the tool runs.
        patch_metadata(&metadata_json, component.component_type, new_version)?;
    }

    if is_regular_file(&metadata_desktop)
        && let Err(e) = patch_metadata_desktop(&metadata_desktop, new_version)
    {
        log::warn!(
            target: "patch",
            "failed to patch metadata.desktop for {:?}: {}",
            component.name,
            e.message_line()
        );
    }

    // kpackagetool6 addresses a package by the id it reads from the package's
    // own metadata, reading `metadata.json` alone when the package holds one,
    // and this module decides backup, registry and the version check for the
    // installed component it matched. A package with no id for the tool would
    // leave those two addresses apart, so it is refused here, where no step
    // has written the component.
    if kpackagetool_plugin_id(&package_dir).is_none() {
        return Err(unreadable_metadata(&package_dir, component.component_type).unwrap_or_else(|| {
            install_failure(if is_regular_file(&metadata_json) {
                "the package's metadata.json records no plugin id, which kpackagetool6 needs to install it"
            } else {
                "the package records no plugin id, which kpackagetool6 needs to install it"
            })
        }));
    }

    Ok(package_dir)
}

/// Installs the package root [`prepare_package`] patched.
///
/// A component whose directory is named differently from the package's plugin
/// id is installed at its own path instead: kpackagetool addresses an
/// installed package by its id, so `-u` would answer "not installed" and `-i`
/// would add a second tree under the id, leaving this one stale.
pub(super) fn install_prepared_package(
    package_dir: &Path,
    component: &InstalledComponent,
) -> Result<(), ComponentFailure> {
    if let Some(package_id) = kpackagetool_plugin_id(package_dir)
        && package_id != component.directory_name
    {
        log::info!(
            target: "install",
            "installing {:?} directly: its directory name differs from the plugin id {:?}",
            component.name,
            package_id,
        );
        return atomic_install_dir(package_dir, &component.path);
    }

    let is_global = privilege::is_system_path(&component.path);
    install_via_kpackagetool(package_dir, component, is_global)
}

// --- Component Locators ---

/// Locates a color scheme file in an archive directory.
///
/// First tries matching by file extension (`.colors`, `.colorscheme`).
/// Falls back to content inspection, looking for KDE color scheme section
/// markers (`[Colors:`) in the first 4 KiB of each file.
fn locate_color_scheme_file(dir: &Path) -> Option<PathBuf> {
    // Try by extension first (fast path)
    if let Some(path) = find_file_in_dir(dir, |path| {
        path.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| {
                COLOR_SCHEME_EXTENSIONS
                    .iter()
                    .any(|ext| name.ends_with(ext))
            })
    }) {
        return Some(path);
    }

    // Fallback: check file content for KDE color scheme markers
    find_file_in_dir(dir, |path| {
        if !is_regular_file(path) {
            return false;
        }
        let Ok(mut file) = fs::File::open(path) else {
            return false;
        };
        let mut buf = [0u8; 4096];
        let Ok(n) = file.read(&mut buf) else {
            return false;
        };
        std::str::from_utf8(&buf[..n]).is_ok_and(|text| text.contains("[Colors:"))
    })
}

/// Finds the root directory of a component within an extracted archive.
fn find_component_root_in_archive(
    extract_dir: &Path,
    component_type: ComponentType,
) -> Option<PathBuf> {
    if has_component_structure(extract_dir, component_type) {
        return Some(extract_dir.to_path_buf());
    }

    if let Ok(entries) = fs::read_dir(extract_dir) {
        for entry in entries.flatten() {
            // A link is never the component root: it may point outside the
            // extract directory.
            if entry.file_type().is_ok_and(|file_type| file_type.is_dir()) {
                let path = entry.path();
                if has_component_structure(&path, component_type) {
                    return Some(path);
                }
            }
        }
    }

    None
}

fn has_component_structure(dir: &Path, component_type: ComponentType) -> bool {
    match component_type {
        ComponentType::AuroraeDecoration => {
            is_regular_file(&dir.join("decoration.svg")) || is_directory(&dir.join("aurorae"))
        }
        ComponentType::GlobalTheme | ComponentType::SplashScreen => {
            is_regular_file(&dir.join("metadata.json"))
                || is_regular_file(&dir.join("metadata.desktop"))
        }
        ComponentType::PlasmaStyle => {
            is_directory(&dir.join("colors"))
                || is_directory(&dir.join("widgets"))
                || is_regular_file(&dir.join("metadata.desktop"))
        }
        ComponentType::KWinSwitcher => {
            is_regular_file(&dir.join("metadata.json")) || is_directory(&dir.join("contents"))
        }
        ComponentType::SddmTheme
        | ComponentType::PlasmaWidget
        | ComponentType::WallpaperPlugin
        | ComponentType::KWinEffect
        | ComponentType::KWinScript
        | ComponentType::IconTheme
        | ComponentType::Wallpaper
        | ComponentType::ColorScheme
        | ComponentType::CursorTheme
        | ComponentType::ComicPlugin => false,
    }
}

fn find_index_theme_dirs(extract_dir: &Path) -> Vec<PathBuf> {
    find_all_in_dir(extract_dir, |d| is_regular_file(&d.join("index.theme")))
}

/// Picks the one theme folder an archive installs: the variant named like the
/// installed folder when the archive holds several, a lone folder whatever its
/// name, and an error naming the variants when several hold none of that name.
fn pick_theme_dir(
    themes: &[PathBuf],
    directory_name: &str,
    none: impl FnOnce() -> ComponentFailure,
) -> Result<PathBuf, ComponentFailure> {
    if themes.is_empty() {
        return Err(none());
    }
    themes
        .iter()
        .map(PathBuf::as_path)
        .find(|dir| dir.file_name().is_some_and(|name| name == directory_name))
        .or_else(|| (themes.len() == 1).then(|| themes[0].as_path()))
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            // Sorted: directory iteration order is not stable, and the message
            // names the variants in a fixed order.
            let mut variants: Vec<String> = themes
                .iter()
                .filter_map(|dir| dir.file_name()?.to_str())
                .map(|name| format!("{name:?}"))
                .collect();
            variants.sort();
            install_failure(format!(
                "archive holds several themes ({}) and none is named {directory_name:?}",
                variants.join(", ")
            ))
        })
}

/// Locates the theme directory an icon or cursor theme's archive installs.
fn locate_index_theme_dir(
    extract_dir: &Path,
    directory_name: &str,
) -> Result<PathBuf, ComponentFailure> {
    pick_theme_dir(&find_index_theme_dirs(extract_dir), directory_name, || {
        install_failure("no theme (index.theme) found in archive")
    })
}

/// Whether `dir` is an SDDM theme folder: its `metadata.desktop` holds an
/// `[SddmGreeterTheme]` section the parser accepts.
fn is_sddm_theme_dir(dir: &Path) -> bool {
    let path = dir.join("metadata.desktop");
    if !is_regular_file(&path) || !metadata_size_ok(&path) {
        return false;
    }
    freedesktop_entry_parser::parse_entry(&path)
        .is_ok_and(|entry| entry.section(crate::checker::SDDM_SECTION).is_some())
}

fn find_sddm_theme_dirs(extract_dir: &Path) -> Vec<PathBuf> {
    find_all_in_dir(extract_dir, is_sddm_theme_dir)
}

/// Locates the theme directory an SDDM theme's archive installs, searching as
/// deep as an icon theme's archive does.
fn locate_sddm_theme_dir(
    extract_dir: &Path,
    directory_name: &str,
) -> Result<PathBuf, ComponentFailure> {
    pick_theme_dir(
        &find_sddm_theme_dirs(extract_dir),
        directory_name,
        no_sddm_theme,
    )
}

fn no_sddm_theme() -> ComponentFailure {
    install_failure(format!(
        "no valid {} structure found in archive",
        ComponentType::SddmTheme
    ))
}

fn find_wallpaper_source(extract_dir: &Path) -> Option<PathBuf> {
    // directory-based wallpaper (with contents/ or metadata.json)
    if let Some(dir) = find_in_dir(extract_dir, |d| {
        is_directory(&d.join("contents")) || is_regular_file(&d.join("metadata.json"))
    }) {
        return Some(dir);
    }

    // single-file wallpaper (image file)
    if let Ok(entries) = fs::read_dir(extract_dir) {
        for entry in entries.flatten() {
            // A link is never the wallpaper source: it may point outside the
            // extract directory.
            if !entry.file_type().is_ok_and(|file_type| file_type.is_file()) {
                continue;
            }
            let path = entry.path();
            if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                let lower = name.to_lowercase();
                if IMAGE_EXTENSIONS.iter().any(|ext| lower.ends_with(ext)) {
                    return Some(path);
                }
            }
        }
    }

    None
}

/// The one image an unpacked wallpaper download holds, when the extract root
/// holds nothing else. An archive holding a second entry takes the package
/// path instead, so no entry it holds beside the image is dropped unseen.
pub(super) fn loose_wallpaper_image(extract_dir: &Path) -> Option<PathBuf> {
    let mut entries = fs::read_dir(extract_dir).ok()?;
    entries.next()?.ok()?;
    if entries.next().is_some() {
        return None;
    }
    find_wallpaper_source(extract_dir).filter(|source| is_regular_file(source))
}

/// Whether the component is a wallpaper installed as a directory, the shape
/// that decides whether a download holding one image rebuilds that directory.
pub(super) fn is_directory_wallpaper(component: &InstalledComponent) -> bool {
    component.component_type == ComponentType::Wallpaper && is_directory(&component.path)
}

/// Builds at `tree` the directory the wallpaper installed at `installed`
/// becomes when its store entry serves the one image at `image`, named
/// `image_name`. `image` is moved into `tree`; the installed directory is only
/// read.
///
/// A package directory (one holding `metadata.json`, `metadata.desktop` or
/// `contents/`) keeps its metadata files byte for byte and holds the image at
/// `contents/images/<W>x<H>.<ext>`, the name Plasma's own wallpaper packages
/// give their images; an SVG has no pixel size and keeps its own name there.
/// Any other directory ends holding only the image under its own name. Every
/// other file the directory held goes, as with any directory update.
///
/// Returns whether the tree kept the installed `metadata.json`: only a kept one
/// is the component's metadata, so only a kept one takes the new version.
pub(super) fn rebuild_wallpaper_dir(
    image: &Path,
    image_name: ImageName<'_>,
    installed: &Path,
    tree: &Path,
) -> Result<bool, ComponentFailure> {
    let metadata: Vec<&str> = ["metadata.json", "metadata.desktop"]
        .into_iter()
        .filter(|name| is_regular_file(&installed.join(name)))
        .collect();
    let target = if metadata.is_empty() && !is_directory(&installed.join("contents")) {
        tree.join(
            image_name
                .file_name()
                .ok_or_else(|| image_name.no_file_name())?,
        )
    } else {
        tree.join("contents/images")
            .join(package_image_name(image, image_name)?)
    };
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, parent, e))?;
    }
    fs::rename(image, &target)
        .map_err(|e| ComponentFailure::io(FailureKind::Install, &target, e))?;
    let kept_json = metadata.contains(&"metadata.json");
    for name in metadata {
        let source = installed.join(name);
        let kept = tree.join(name);
        // A fresh file rather than `fs::copy`, which would carry over a
        // read-only mode the version patch cannot write through.
        let mut reader = fs::File::open(&source)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, &source, e))?;
        let mut writer = fs::File::create(&kept)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, &kept, e))?;
        std::io::copy(&mut reader, &mut writer)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, &kept, e))?;
    }
    Ok(kept_json)
}

/// The name a rebuilt wallpaper's image lands under: an archive member's own
/// name, or the name the store served the download under.
///
/// A served name whose `%xx` escapes do not decode to UTF-8 names no file, and
/// `Served` carries it as the store spelled it, which is how a failure line
/// names it.
#[derive(Clone, Copy)]
pub(super) enum ImageName<'a> {
    /// The store's served file name, decoded, or its spelling when its escapes
    /// do not decode to UTF-8.
    Served(Result<&'a str, &'a str>),
    /// An archive member's own name.
    Member(&'a OsStr),
}

impl<'a> ImageName<'a> {
    /// The name as a file name of its own, when it is one.
    fn file_name(&self) -> Option<&'a OsStr> {
        match self {
            Self::Served(Ok(name)) => own_file_name(OsStr::new(*name)),
            Self::Served(Err(_)) => None,
            Self::Member(name) => own_file_name(name),
        }
    }

    /// The no-file-name failure, naming the image the way the store served it.
    fn no_file_name(&self) -> ComponentFailure {
        install_failure(format!(
            "downloaded image has no file name to put in the wallpaper folder ({:?})",
            self.shown()
        ))
    }

    /// The failure of a pixel size that cannot name the image.
    fn size_failure(&self, why: &str) -> ComponentFailure {
        install_failure(format!(
            "cannot read the pixel size of downloaded image {:?} to name it in the wallpaper folder ({why})",
            self.shown()
        ))
    }

    /// The image's name for a line that prints it.
    fn shown(&self) -> String {
        match self {
            Self::Served(Ok(name)) => (*name).to_string(),
            Self::Served(Err(raw)) => (*raw).to_string(),
            Self::Member(name) => name.to_string_lossy().into_owned(),
        }
    }
}

/// The name a package directory gives the image: `<W>x<H>.<ext>` read from its
/// header, or an SVG's own name, the one image format whose name a package
/// keeps. A name that cannot be a file name is refused only when the image's
/// bytes open with no signature the size reader matches: a header it matches,
/// even one too short to read, decides the failure itself.
fn package_image_name(
    image: &Path,
    image_name: ImageName<'_>,
) -> Result<OsString, ComponentFailure> {
    let name = image_name.file_name();
    if let Some(name) = name
        && has_svg_extension(name)
    {
        return Ok(name.to_os_string());
    }
    match pixel_size(image) {
        Ok((size, extension)) => Ok(format!("{}x{}.{extension}", size.width, size.height).into()),
        Err(SizeFailure::NoFormat(_)) if name.is_none() => Err(image_name.no_file_name()),
        Err(failure) => Err(image_name.size_failure(&failure.why())),
    }
}

/// `name` as a file name of its own, when it is one: a name that is empty,
/// `.` or `..`, or that holds a path separator or a NUL, names no file.
fn own_file_name(name: &OsStr) -> Option<&OsStr> {
    Path::new(name)
        .file_name()
        .filter(|file_name| *file_name == name && !file_name.as_encoded_bytes().contains(&0))
}

/// Whether `name` ends in `.svg`, case-insensitive, the one image format a
/// wallpaper package keeps under its own name.
fn has_svg_extension(name: &OsStr) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("svg"))
}

/// Why an image's pixel size could not be read.
enum SizeFailure {
    /// The header matches no supported format, or is too short to read and opens
    /// with no signature the size reader matches, leaving the image's name as
    /// the only thing that could still say what it is.
    NoFormat(String),
    /// The image itself decides: a header too short to read that opens with a
    /// signature the size reader matches, one naming a format whose size cannot
    /// be read, one naming a format this build cannot name an image by, or a
    /// file that cannot be opened or read.
    Unreadable(String),
}

impl SizeFailure {
    /// The reader's own account of the failure.
    fn why(self) -> String {
        match self {
            Self::NoFormat(why) | Self::Unreadable(why) => why,
        }
    }
}

/// An image's pixel size and the extension its format takes, read from its
/// header alone.
fn pixel_size(image: &Path) -> Result<(imagesize::ImageSize, &'static str), SizeFailure> {
    let mut reader = std::io::BufReader::new(
        fs::File::open(image).map_err(|e| SizeFailure::Unreadable(e.to_string()))?,
    );
    let kind = match imagesize::reader_type(&mut reader) {
        Ok(kind) => kind,
        Err(error @ imagesize::ImageError::NotSupported) => {
            return Err(SizeFailure::NoFormat(error.to_string()));
        }
        Err(imagesize::ImageError::IoError(error)) if error.kind() == ErrorKind::UnexpectedEof => {
            // imagesize 0.15.0 (Cargo.lock) fills a 12-byte header before it
            // tries any format, so a shorter body's own signature has to decide:
            // one opening with a signature the size reader matches is a raster
            // whose size is missing, and anything else leaves the name as the
            // only thing that could say what it is.
            let mut bytes = Vec::with_capacity(12);
            fs::File::open(image)
                .and_then(|file| file.take(12).read_to_end(&mut bytes))
                .map_err(|e| SizeFailure::Unreadable(e.to_string()))?;
            let mut header = [0; 12];
            for (slot, byte) in header.iter_mut().zip(bytes) {
                *slot = byte;
            }
            return Err(match imagesize::image_type(&header) {
                Ok(_) => SizeFailure::Unreadable(error.to_string()),
                Err(_) => SizeFailure::NoFormat(error.to_string()),
            });
        }
        Err(error) => return Err(SizeFailure::Unreadable(error.to_string())),
    };
    let extension = match kind {
        imagesize::ImageType::Png => "png",
        imagesize::ImageType::Jpeg => "jpg",
        imagesize::ImageType::Webp => "webp",
        // Another crate in the build can turn on more of imagesize's formats.
        _ => return Err(SizeFailure::Unreadable(UNSUPPORTED_IMAGE.to_string())),
    };
    let size = kind
        .reader_size(&mut reader)
        .map_err(|e| SizeFailure::Unreadable(e.to_string()))?;
    Ok((size, extension))
}

// --- SDDM Theme Settings and Qt Version ---

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the path is store-controlled: Display prints a newline in it raw"
)]
fn settings_not_regular(path: &Path) -> ComponentFailure {
    install_failure(format!(
        "could not keep the login screen settings: {path:?} is not a regular file"
    ))
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the path is store-controlled: Display prints a newline in it raw"
)]
fn settings_io_error(path: &Path, error: &std::io::Error) -> ComponentFailure {
    install_failure(format!(
        "could not keep the login screen settings: {path:?}: {error}"
    ))
}

/// Whether a stat mode names a regular file.
fn mode_is_regular(mode: u32) -> bool {
    mode & nix::libc::S_IFMT == nix::libc::S_IFREG
}

/// Reads the installed theme's `theme.conf.user`, refusing a path that is a
/// symlink or no regular file and any read failure but absence. Absence means
/// the theme has no settings file to keep.
fn read_installed_theme_conf(installed_dir: &Path) -> Result<Option<Vec<u8>>, ComponentFailure> {
    let path = installed_dir.join("theme.conf.user");
    match fstatat(AT_FDCWD, &path, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) if !mode_is_regular(stat.st_mode) => return Err(settings_not_regular(&path)),
        Ok(_) => {}
        Err(e) => {
            let error = std::io::Error::from(e);
            if crate::paths::absence(&error).is_some() {
                return Ok(None);
            }
            return Err(settings_io_error(&path, &error));
        }
    }
    let fd = match openat(
        AT_FDCWD,
        &path,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(e) => {
            let error = std::io::Error::from(e);
            if error.raw_os_error() == Some(nix::libc::ELOOP) {
                return Err(settings_not_regular(&path));
            }
            if crate::paths::absence(&error).is_some() {
                return Ok(None);
            }
            return Err(settings_io_error(&path, &error));
        }
    };
    let mut file = std::fs::File::from(fd);
    let metadata = file.metadata().map_err(|e| settings_io_error(&path, &e))?;
    if !metadata.is_file() {
        return Err(settings_not_regular(&path));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| settings_io_error(&path, &e))?;
    Ok(Some(bytes))
}

/// The raw `background` value of a `theme.conf.user`'s `[General]` section.
fn sddm_background_value(conf: &[u8]) -> Option<String> {
    let content = String::from_utf8_lossy(conf);
    let mut in_general = true;
    let mut background = None;
    for line in content.lines() {
        // KDE takes a line for a header only where it opens with the bracket,
        // so a stray `foo [x]` ends no section here.
        let opens_with_bracket = line
            .trim_start_matches([' ', '\t', '\u{feff}'])
            .starts_with('[');
        if opens_with_bracket && let Some(title) = sddm_header_title(line) {
            in_general = title == "General";
        } else if in_general && let Some(("background", value)) = sddm_key_value(line) {
            background = Some(value.replace("\\\\", "\\"));
        }
    }
    background
}

/// The relative path a `background` value names inside the theme folder, or
/// `None` when the value names nothing to keep: after its blanks and double
/// quotes are gone it is empty, absolute, a `file:` address or holds a `..`
/// step.
fn keepable_background_path(raw: &str) -> Option<PathBuf> {
    let value = raw.trim_matches(|c| matches!(c, ' ' | '\t' | '\r' | '"'));
    if value.is_empty()
        || value.as_bytes().contains(&0)
        || value
            .get(..5)
            .is_some_and(|head| head.eq_ignore_ascii_case("file:"))
    {
        return None;
    }
    let path = Path::new(value);
    if path.is_absolute() {
        return None;
    }
    let mut relative = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::Normal(part) => relative.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir
            | std::path::Component::RootDir
            | std::path::Component::Prefix(_) => return None,
        }
    }
    (!relative.as_os_str().is_empty()).then_some(relative)
}

/// Reads the picture a `background` value names inside the installed theme
/// folder without following a symlink at any step. `None` when nothing there
/// names a regular file: absent, a symlink, or anything but a regular file.
fn read_installed_picture(
    installed_dir: &Path,
    relative: &Path,
) -> Result<Option<Vec<u8>>, ComponentFailure> {
    let shown = installed_dir.join(relative);
    let components: Vec<&OsStr> = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    let Some((last, parents)) = components.split_last() else {
        return Ok(None);
    };
    let mut dir_fd = match openat(
        AT_FDCWD,
        installed_dir,
        OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(e) => {
            let error = std::io::Error::from(e);
            if crate::paths::absence(&error).is_some() {
                return Ok(None);
            }
            return Err(settings_io_error(&shown, &error));
        }
    };
    for parent in parents {
        match openat(
            &dir_fd,
            *parent,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => dir_fd = fd,
            Err(e) => {
                let error = std::io::Error::from(e);
                if error.raw_os_error() == Some(nix::libc::ELOOP)
                    || crate::paths::absence(&error).is_some()
                {
                    return Ok(None);
                }
                return Err(settings_io_error(&shown, &error));
            }
        }
    }
    match fstatat(&dir_fd, *last, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(stat) if !mode_is_regular(stat.st_mode) => return Ok(None),
        Ok(_) => {}
        Err(e) => {
            let error = std::io::Error::from(e);
            if crate::paths::absence(&error).is_some() {
                return Ok(None);
            }
            return Err(settings_io_error(&shown, &error));
        }
    }
    let fd = match openat(
        &dir_fd,
        *last,
        OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(e) => {
            let error = std::io::Error::from(e);
            if error.raw_os_error() == Some(nix::libc::ELOOP)
                || crate::paths::absence(&error).is_some()
            {
                return Ok(None);
            }
            return Err(settings_io_error(&shown, &error));
        }
    };
    let mut file = std::fs::File::from(fd);
    let metadata = file.metadata().map_err(|e| settings_io_error(&shown, &e))?;
    let shared_and_private = metadata.nlink() > 1 && metadata.permissions().mode() & 0o004 == 0;
    if !metadata.is_file() || shared_and_private {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)
        .map_err(|e| settings_io_error(&shown, &e))?;
    Ok(Some(bytes))
}

/// Copies the kept picture into the new theme folder at `relative`, unless
/// the package itself ships anything at that path or at one of its parents.
fn copy_installed_picture(
    new_theme_dir: &Path,
    relative: &Path,
    bytes: &[u8],
) -> Result<(), ComponentFailure> {
    let components: Vec<&OsStr> = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part),
            _ => None,
        })
        .collect();
    let Some((last, parents)) = components.split_last() else {
        return Ok(());
    };
    let mut dir = new_theme_dir.to_path_buf();
    for parent in parents {
        let path = dir.join(*parent);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_dir() => dir = path,
            Ok(_) => return Ok(()),
            Err(e) if crate::paths::absence(&e).is_some() => {
                fs::create_dir_all(&path)
                    .map_err(|e| ComponentFailure::io(FailureKind::Install, &path, e))?;
                dir = path;
            }
            Err(e) => return Err(ComponentFailure::io(FailureKind::Install, &path, e)),
        }
    }
    let dest = dir.join(*last);
    match fs::symlink_metadata(&dest) {
        Ok(_) => return Ok(()),
        Err(e) if crate::paths::absence(&e).is_some() => {}
        Err(e) => return Err(ComponentFailure::io(FailureKind::Install, &dest, e)),
    }
    fs::write(&dest, bytes).map_err(|e| ComponentFailure::io(FailureKind::Install, &dest, e))?;
    Ok(())
}

/// Puts the installed `theme.conf.user` bytes in the new theme folder in
/// place of any the package ships.
fn write_installed_theme_conf(new_theme_dir: &Path, bytes: &[u8]) -> Result<(), ComponentFailure> {
    let dest = new_theme_dir.join("theme.conf.user");
    match fs::symlink_metadata(&dest) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            fs::remove_dir_all(&dest)
                .map_err(|e| ComponentFailure::io(FailureKind::Install, &dest, e))?;
        }
        Ok(_) => {
            fs::remove_file(&dest)
                .map_err(|e| ComponentFailure::io(FailureKind::Install, &dest, e))?;
        }
        Err(e) if crate::paths::absence(&e).is_some() => {}
        Err(e) => return Err(ComponentFailure::io(FailureKind::Install, &dest, e)),
    }
    fs::write(&dest, bytes).map_err(|e| ComponentFailure::io(FailureKind::Install, &dest, e))?;
    Ok(())
}

/// Keeps the installed login screen settings in the new theme folder before
/// it takes the installed theme's place: its `theme.conf.user` byte for byte,
/// and the `background` picture it names inside the theme folder when the
/// package has nothing at that path.
fn keep_sddm_settings(new_theme_dir: &Path, installed_dir: &Path) -> Result<(), ComponentFailure> {
    let Some(conf) = read_installed_theme_conf(installed_dir)? else {
        return Ok(());
    };
    if let Some(background) = sddm_background_value(&conf)
        && let Some(relative) = keepable_background_path(&background)
        && let Some(bytes) = read_installed_picture(installed_dir, &relative)?
    {
        copy_installed_picture(new_theme_dir, &relative, &bytes)?;
    }
    write_installed_theme_conf(new_theme_dir, &conf)
}

/// The Qt major version a theme's `metadata.desktop` reads as: a missing or
/// non-numeric `QtVersion` counts as 5.
fn sddm_qt_version(theme_dir: &Path) -> u32 {
    sddm_metadata_value(theme_dir, "QtVersion")
        .and_then(|value| value.parse().ok())
        .unwrap_or(5)
}

/// Refuses a package made for an older Qt version than the installed theme.
fn refuse_older_sddm_qt_version(
    package_dir: &Path,
    installed_dir: &Path,
) -> Result<(), ComponentFailure> {
    let package_qt = sddm_qt_version(package_dir);
    let installed_qt = sddm_qt_version(installed_dir);
    if package_qt < installed_qt {
        return Err(install_failure(format!(
            "package is made for Qt {package_qt}, the installed theme for Qt {installed_qt}"
        )));
    }
    Ok(())
}

// --- Direct Installation Methods ---

/// The file or directory a direct install copies into the component's path,
/// resolved from the unpacked tree.
#[derive(Debug)]
pub(super) enum DirectSource {
    /// A component whose installed form is one file.
    File(PathBuf),
    /// A component whose installed form is one directory.
    Dir(PathBuf),
    /// A wallpaper: one image file, or a directory of them.
    Wallpaper(PathBuf),
    /// A theme directory installed as a whole, under the name its type gives
    /// it in the log.
    ThemeDir {
        source: PathBuf,
        component_type: ComponentType,
    },
}

/// Resolves what the component's type installs by from the unpacked tree.
///
/// A lookup that finds nothing fails here, before the install slot is taken,
/// so its failure takes no backup and restores nothing. The one caller that
/// can fail here after a slot is taken is the fallback of a type whose
/// `kpackagetool6` install failed: the tool may have written the component by
/// then, so a package its fallback installs is never refused up front. An
/// SDDM theme's folder gets its section's new `Version` line here and its kept
/// settings from [`keep_login_settings`], so the installed tree takes no write
/// after the swap.
pub(super) fn resolve_direct_source(
    extract_dir: &Path,
    component: &InstalledComponent,
    new_version: &str,
) -> Result<DirectSource, ComponentFailure> {
    match component.component_type {
        ComponentType::ColorScheme => locate_color_scheme_file(extract_dir)
            .map(DirectSource::File)
            .ok_or_else(|| install_failure("no color scheme file found in archive")),
        ComponentType::IconTheme | ComponentType::CursorTheme => {
            locate_index_theme_dir(extract_dir, &component.directory_name).map(DirectSource::Dir)
        }
        ComponentType::Wallpaper => find_wallpaper_source(extract_dir)
            .map(DirectSource::Wallpaper)
            .ok_or_else(|| install_failure("no wallpaper found in archive")),
        ComponentType::AuroraeDecoration
        | ComponentType::GlobalTheme
        | ComponentType::PlasmaStyle
        | ComponentType::SplashScreen => {
            find_component_root_in_archive(extract_dir, component.component_type)
                .map(|source| DirectSource::ThemeDir {
                    source,
                    component_type: component.component_type,
                })
                .ok_or_else(|| {
                    install_failure(format!(
                        "no valid {} structure found in archive",
                        component.component_type
                    ))
                })
        }
        ComponentType::SddmTheme => {
            let source = locate_sddm_theme_dir(extract_dir, &component.directory_name)?;
            refuse_older_sddm_qt_version(&source, &component.path)?;
            patch_sddm_metadata_desktop(&source.join("metadata.desktop"), new_version)?;
            // The verification after the swap would read this same value: a
            // version that does not read back (one holding a line break, a
            // file it pushes over the metadata cap) is refused while the
            // installed theme is still in place.
            let read_back = sddm_metadata_value(&source, "Version").unwrap_or_default();
            if normalize_version(&read_back) != normalize_version(new_version) {
                return Err(no_sddm_theme());
            }
            Ok(DirectSource::ThemeDir {
                source,
                component_type: component.component_type,
            })
        }
        ComponentType::PlasmaWidget
        | ComponentType::WallpaperPlugin
        | ComponentType::KWinEffect
        | ComponentType::KWinScript
        | ComponentType::KWinSwitcher
        | ComponentType::ComicPlugin => Err(install_failure(format!(
            "{} should use kpackagetool",
            component.component_type
        ))),
    }
}

/// Puts the installed login screen settings into an SDDM theme's new folder.
/// Read under the install slot, so a change made while the theme waited for
/// its turn is kept; any other source is left as it is.
pub(super) fn keep_login_settings(
    source: &DirectSource,
    component: &InstalledComponent,
) -> Result<(), ComponentFailure> {
    let DirectSource::ThemeDir {
        source,
        component_type: ComponentType::SddmTheme,
    } = source
    else {
        return Ok(());
    };
    keep_sddm_settings(source, &component.path)?;
    if component.is_system {
        normalize_unpacked_permissions(source)?;
    }
    Ok(())
}

/// Whether a component of `component_type` at `component` is an SDDM theme
/// whose folder is whole. One swap replaces it, so a killed install leaves the
/// old theme or the new one there, each with the settings, and a restore would
/// only undo later changes.
pub(super) fn is_whole_sddm_theme(component: &Path, component_type: ComponentType) -> bool {
    component_type == ComponentType::SddmTheme && is_sddm_theme_dir(component)
}

/// Installs what [`resolve_direct_source`] resolved, using direct file
/// operations (not kpackagetool).
pub(super) fn install_direct(
    source: &DirectSource,
    component: &InstalledComponent,
) -> Result<(), ComponentFailure> {
    match source {
        DirectSource::File(file) => install_color_scheme(file, &component.path),
        DirectSource::Dir(dir) => install_index_theme(dir, &component.path),
        DirectSource::Wallpaper(source) => install_wallpaper(source, &component.path),
        DirectSource::ThemeDir {
            source,
            component_type,
        } => install_theme_dir(source, &component.path, *component_type),
    }
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the component path is store-controlled: Display prints a newline in it raw"
)]
fn install_color_scheme(color_file: &Path, dest_path: &Path) -> Result<(), ComponentFailure> {
    atomic_install_file(color_file, dest_path)?;
    log::debug!(target: "install", "copied color scheme to {dest_path:?}");
    Ok(())
}

/// Installs the directory holding `index.theme` (an icon or cursor theme).
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the component path is store-controlled: Display prints a newline in it raw"
)]
fn install_index_theme(source_dir: &Path, dest_dir: &Path) -> Result<(), ComponentFailure> {
    atomic_install_dir(source_dir, dest_dir)?;
    log::debug!(target: "install", "copied theme to {dest_dir:?}");
    Ok(())
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the component path is store-controlled: Display prints a newline in it raw"
)]
pub(super) fn install_wallpaper(source: &Path, dest: &Path) -> Result<(), ComponentFailure> {
    if source.is_file() {
        atomic_install_file(source, dest)?;
        log::debug!(target: "install", "copied wallpaper to {dest:?}");
    } else {
        atomic_install_dir(source, dest)?;
        log::debug!(target: "install", "copied wallpaper dir to {dest:?}");
    }
    Ok(())
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the component path is store-controlled: Display prints a newline in it raw"
)]
fn install_theme_dir(
    source_dir: &Path,
    dest_dir: &Path,
    component_type: ComponentType,
) -> Result<(), ComponentFailure> {
    atomic_install_dir(source_dir, dest_dir)?;
    log::debug!(target: "install", "copied {component_type} to {dest_dir:?}");
    Ok(())
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the component path is store-controlled: Display prints a newline in it raw"
)]
pub(super) fn install_raw_file(
    downloaded: &Path,
    component: &InstalledComponent,
) -> Result<(), ComponentFailure> {
    let dest = &component.path;
    atomic_install_file(downloaded, dest)?;
    log::debug!(target: "install", "copied raw file to {dest:?}");
    Ok(())
}

/// The permission bits a `--system` install gives an unpacked entry:
/// directories and files with an execute bit 0755, other regular files 0644,
/// and nothing for a link or any other entry.
fn install_entry_mode(metadata: &fs::Metadata) -> Option<u32> {
    if metadata.is_dir() {
        Some(0o755)
    } else if metadata.is_file() {
        Some(if metadata.permissions().mode() & 0o111 != 0 {
            0o755
        } else {
            0o644
        })
    } else {
        None
    }
}

/// Gives everything a `--system` download unpacked the permissions a system
/// component installs with, whatever the archive or the run's umask left:
/// directories and executable files 0755, other regular files 0644, links
/// untouched and no setuid, setgid or sticky bit. A directory's mode is set
/// before its entries are read, so one that arrived with no permissions is
/// still walked.
pub(super) fn normalize_unpacked_permissions(root: &Path) -> Result<(), ComponentFailure> {
    let metadata = fs::symlink_metadata(root)
        .map_err(|e| ComponentFailure::io(FailureKind::Install, root, e))?;
    let Some(mode) = install_entry_mode(&metadata) else {
        return Ok(());
    };
    set_install_mode(root, mode)?;
    if !metadata.file_type().is_dir() {
        return Ok(());
    }
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries =
            fs::read_dir(&dir).map_err(|e| ComponentFailure::io(FailureKind::Install, &dir, e))?;
        for entry in entries {
            let entry = entry.map_err(|e| ComponentFailure::io(FailureKind::Install, &dir, e))?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|e| ComponentFailure::io(FailureKind::Install, &path, e))?;
            let Some(mode) = install_entry_mode(&metadata) else {
                continue;
            };
            set_install_mode(&path, mode)?;
            if metadata.file_type().is_dir() {
                pending.push(path);
            }
        }
    }
    Ok(())
}

fn set_install_mode(path: &Path, mode: u32) -> Result<(), ComponentFailure> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))
}

#[cfg(test)]
pub(in crate::installer) mod tests {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::testutil::logs::{capture_logs, captured_logs};

    #[test]
    fn swap_by_renames_replaces_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("dest_dir");
        let temp_new = dir.path().join("new_dir");
        let temp_old = dir.path().join("old_dir");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("old.txt"), b"old").unwrap();
        std::fs::create_dir_all(&temp_new).unwrap();
        std::fs::write(temp_new.join("new.txt"), b"new").unwrap();

        swap_by_renames(&temp_new, &dest, &temp_old).unwrap();

        assert!(dest.join("new.txt").is_file());
        assert!(!dest.join("old.txt").exists());
        assert!(!temp_new.exists());
        assert!(temp_old.join("old.txt").is_file());
    }

    #[test]
    fn recover_restores_a_component_stranded_in_its_old_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("org.test.widget");
        let stranded = temp_sibling(&dest, TEMP_OLD_SUFFIX);
        std::fs::create_dir_all(&stranded).unwrap();
        std::fs::write(stranded.join("metadata.json"), b"{}").unwrap();

        recover_in_dir(dir.path());

        assert!(dest.join("metadata.json").is_file());
        assert!(!stranded.exists());
    }

    #[test]
    fn recover_drops_a_new_copy_that_never_landed() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("org.test.widget");
        let partial = temp_sibling(&dest, TEMP_NEW_SUFFIX);
        std::fs::create_dir_all(&partial).unwrap();
        std::fs::write(partial.join("half-copied.txt"), b"half").unwrap();

        recover_in_dir(dir.path());

        assert!(!partial.exists(), "a half-copied tree became the component");
        assert!(!dest.exists());
    }

    #[test]
    fn recover_prefers_the_new_tree_when_both_siblings_remain() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("org.test.theme");
        // What a restore killed between its two renames leaves: the backup the
        // restore had copied in, and the failed install it moved aside.
        let restored = temp_sibling(&dest, TEMP_NEW_SUFFIX);
        std::fs::create_dir_all(&restored).unwrap();
        std::fs::write(restored.join("metadata.json"), b"{}").unwrap();
        let failed = temp_sibling(&dest, TEMP_OLD_SUFFIX);
        std::fs::create_dir_all(&failed).unwrap();
        std::fs::write(failed.join("broken.txt"), b"partial").unwrap();

        recover_in_dir(dir.path());

        assert!(
            dest.join("metadata.json").is_file(),
            "the backup copy was not put in place"
        );
        assert!(
            !dest.join("broken.txt").exists(),
            "the failed install was put back"
        );
        assert!(!restored.exists());
        assert!(!failed.exists());
    }

    #[test]
    fn recover_removes_an_old_sibling_when_the_component_is_back() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("org.test.widget");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("metadata.json"), b"{}").unwrap();
        let stale_old = dir.path().join(".org.test.widget.plasmoid-updater-old");
        std::fs::create_dir_all(&stale_old).unwrap();
        std::fs::write(stale_old.join("stale.txt"), b"stale").unwrap();

        recover_in_dir(dir.path());

        assert!(
            !stale_old.exists(),
            "a dead old copy beside a present component survived"
        );
        assert!(dest.join("metadata.json").is_file());
    }

    /// The recovery scan takes only `--system` folders that pass the trust
    /// check: one the check refuses or cannot decide is no repair target, while
    /// a folder that passes is kept.
    #[test]
    fn a_system_folder_that_fails_trust_is_never_a_repair_target() {
        fn verdict_trusted(_: &Path) -> Trust {
            Trust::Trusted
        }
        fn verdict_refused(_: &Path) -> Trust {
            Trust::Refused
        }
        fn verdict_undecided(path: &Path) -> Trust {
            Trust::Unreadable {
                component: path.to_path_buf(),
                error: std::io::Error::from_raw_os_error(nix::libc::EACCES),
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good");
        let bad = dir.path().join("bad");
        let undecided = dir.path().join("undecided");
        for path in [&good, &bad, &undecided] {
            std::fs::create_dir_all(path).unwrap();
        }

        assert_eq!(
            keep_trusted_dirs(vec![good.clone()], verdict_trusted),
            std::slice::from_ref(&good)
        );
        assert_eq!(
            keep_trusted_dirs(vec![bad], verdict_refused),
            Vec::<PathBuf>::new()
        );
        assert_eq!(
            keep_trusted_dirs(vec![undecided], verdict_undecided),
            Vec::<PathBuf>::new()
        );
    }

    pub(in crate::installer) fn write_script(path: &Path, body: &str) {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn resolved(program: &str) -> String {
        let output = std::process::Command::new("sh")
            .args(["-c", &format!("command -v {program}")])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// Asserts that `sudo` resolves to the fake `PU_TEST_FAKE_SUDO` names and
    /// that the kernel runs it: a spawn of a fake on a `noexec` mount is
    /// refused and runs the next `sudo` on `PATH`, while dash's `command -v`
    /// still names the fake.
    fn assert_fake_sudo_runs(hazard: &str) {
        let fake = std::env::var("PU_TEST_FAKE_SUDO").unwrap();
        assert_eq!(resolved("sudo"), fake, "a real sudo would run {hazard}");
        let ran = std::process::Command::new(&fake)
            .args(["-n", "true"])
            .status();
        assert!(
            ran.as_ref().is_ok_and(std::process::ExitStatus::success),
            "the fake sudo at {fake} does not run, so a real sudo would run {hazard}: {ran:?}"
        );
    }

    /// Runs this test binary with only `test_name` in it, under an environment
    /// cleared down to `PATH` (led by `bin`) and the fixture's own variables.
    pub(in crate::installer) fn run_child(
        test_name: &str,
        bin: &Path,
        envs: &[(&str, &str)],
    ) -> std::process::Output {
        child_command(test_name, bin, envs).output().unwrap()
    }

    /// The command [`run_child`] runs, for a caller that sets more on it.
    pub(in crate::installer) fn child_command(
        test_name: &str,
        bin: &Path,
        envs: &[(&str, &str)],
    ) -> std::process::Command {
        let path = OsString::from(format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ));
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
            .env_clear()
            .env("PATH", path);
        for (key, value) in envs {
            command.env(key, value);
        }
        command
    }

    /// The fake `sudo`'s argv blocks, one `Vec` per invocation.
    fn invocations(log: &str) -> Vec<Vec<String>> {
        log.split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| block.lines().map(str::to_string).collect())
            .collect()
    }

    /// The logged `mv` invocations: either a plain `sudo mv …` or the
    /// `sudo env LC_ALL=C mv …` the exchange runs.
    fn mv_invocations(log: &str) -> Vec<Vec<String>> {
        invocations(log)
            .into_iter()
            .filter(|args| {
                args.first().is_some_and(|program| program == "mv")
                    || args.get(2).is_some_and(|program| program == "mv")
            })
            .collect()
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    /// The fake `mv` advertises `--exchange` whatever the host's `mv` does, so
    /// the child reliably takes the exchange branch.
    const EXCHANGE_MV: &str = r#"#!/bin/sh
case "$1" in --help) printf '  --exchange  exchange source and destination\n';; esac
exit 0
"#;

    /// The fake `sudo` logs every argv and refuses only `mv --exchange`, with
    /// the `mv` stderr the test wrote to `PU_TEST_MV_STDERR`.
    const REFUSED_EXCHANGE_SUDO: &str = r#"#!/bin/sh
if [ "$1" = -n ]; then shift; fi
for arg in "$@"; do printf '%s\n' "$arg" >> "$PU_TEST_REFUSED_LOG"; done
printf '\n' >> "$PU_TEST_REFUSED_LOG"
if [ "$1" = env ] && [ "$3" = mv ] && [ "$4" = --exchange ]; then
  cat "$PU_TEST_MV_STDERR" >&2
  exit 1
fi
exit 0
"#;

    /// The child half of [`refused_exchange_falls_back_to_two_renames`]: the
    /// install itself, run where the fake `sudo` is first on `PATH`.
    fn refused_exchange_child() {
        capture_logs();
        let src = PathBuf::from(std::env::var("PU_TEST_SRC").unwrap());
        let dest = PathBuf::from(std::env::var("PU_TEST_DEST").unwrap());
        assert_eq!(
            resolved("sudo"),
            std::env::var("PU_TEST_FAKE_SUDO").unwrap(),
            "a real sudo would run against a system path"
        );

        atomic_install_dir(&src, &dest).unwrap();

        std::fs::write(
            std::env::var_os("PU_TEST_CRATE_LOG").unwrap(),
            captured_logs().join("\n"),
        )
        .unwrap();
        std::fs::write(std::env::var_os("PU_TEST_CHILD_DONE").unwrap(), b"ok").unwrap();
    }

    /// Runs [`atomic_install_dir`] onto a system path whose `sudo mv --exchange`
    /// refuses with `mv_stderr`, a line measured off this box's `mv`, and
    /// asserts the swap fell back to the two renames.
    fn refused_exchange_falls_back_to_two_renames(test_name: &str, mv_stderr: &str) {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        write_script(&fake_sudo, REFUSED_EXCHANGE_SUDO);
        write_script(&bin.join("mv"), EXCHANGE_MV);

        let src = dir.path().join("src_dir");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("new.txt"), b"new").unwrap();
        let stderr = dir.path().join("mv-stderr.txt");
        std::fs::write(&stderr, mv_stderr).unwrap();
        // Never written to: the fake `sudo` runs no command, so only the
        // destination's existence is needed.
        let dest = Path::new("/usr/share");
        let new = temp_sibling(dest, TEMP_NEW_SUFFIX)
            .to_string_lossy()
            .to_string();
        let old = temp_sibling(dest, TEMP_OLD_SUFFIX)
            .to_string_lossy()
            .to_string();
        let sudo_log = dir.path().join("sudo-args.log");
        let crate_log = dir.path().join("crate.log");
        let done = dir.path().join("child-done");

        let output = run_child(
            test_name,
            &bin,
            &[
                ("PU_TEST_REFUSED_LOG", sudo_log.to_str().unwrap()),
                ("PU_TEST_MV_STDERR", stderr.to_str().unwrap()),
                ("PU_TEST_CRATE_LOG", crate_log.to_str().unwrap()),
                ("PU_TEST_CHILD_DONE", done.to_str().unwrap()),
                ("PU_TEST_SRC", src.to_str().unwrap()),
                ("PU_TEST_DEST", dest.to_str().unwrap()),
                ("PU_TEST_FAKE_SUDO", fake_sudo.to_str().unwrap()),
            ],
        );
        assert!(
            output.status.success() && done.exists(),
            "child run failed: {}\n--- stderr\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );

        let mv_calls: Vec<Vec<String>> =
            mv_invocations(&std::fs::read_to_string(&sudo_log).unwrap());
        assert_eq!(
            mv_calls,
            vec![
                argv(&[
                    "env",
                    "LC_ALL=C",
                    "mv",
                    "--exchange",
                    "--no-target-directory",
                    new.as_str(),
                    "/usr/share"
                ]),
                argv(&["mv", "--no-target-directory", "/usr/share", old.as_str()]),
                argv(&["mv", "--no-target-directory", new.as_str(), "/usr/share"]),
            ],
            "the refused exchange did not fall back to the two-rename swap"
        );

        let crate_logs = std::fs::read_to_string(&crate_log).unwrap();
        assert!(
            crate_logs.lines().any(|line| line.starts_with("install: ")
                && line.contains("sudo mv --exchange failed")
                && line.contains(mv_stderr.trim())),
            "the fallback was not logged with its reason: {crate_logs}"
        );
    }

    /// coreutils 9.12 prints `Operation not supported` for every errno behind
    /// a filesystem that cannot exchange: EINVAL, EOPNOTSUPP and ENOSYS alike.
    #[test]
    fn a_filesystem_that_cannot_exchange_falls_back_to_two_renames() {
        const CHILD: &str = "installer::install::tests::a_filesystem_that_cannot_exchange_falls_back_to_two_renames";
        if privilege::is_root() {
            return; // root takes the plain exchange branch
        }
        if std::env::var_os("PU_TEST_REFUSED_LOG").is_some() {
            refused_exchange_child();
            return;
        }
        refused_exchange_falls_back_to_two_renames(
            CHILD,
            "mv: cannot exchange '.p-new' and 'dest-dir': Operation not supported\n",
        );
    }

    const SYSTEM_SWAP_SUDO: &str = r#"#!/bin/sh
if [ "$1" = -n ]; then shift; fi
for arg in "$@"; do printf '%s\n' "$arg" >> "$PU_TEST_SWAP_LOG"; done
printf '\n' >> "$PU_TEST_SWAP_LOG"
exit 0
"#;

    const SYSTEM_SWAP_CHILD: &str =
        "installer::install::tests::a_system_path_swap_uses_sudo_exchange";

    #[test]
    fn a_system_path_swap_uses_sudo_exchange() {
        if privilege::is_root() {
            return; // root takes the plain exchange branch
        }

        if std::env::var_os("PU_TEST_SWAP_LOG").is_some() {
            let src = PathBuf::from(std::env::var("PU_TEST_SRC").unwrap());
            let dest = PathBuf::from(std::env::var("PU_TEST_DEST").unwrap());
            assert_eq!(
                resolved("sudo"),
                std::env::var("PU_TEST_FAKE_SUDO").unwrap(),
                "a real sudo would run against a system path"
            );

            atomic_install_dir(&src, &dest).unwrap();

            std::fs::write(std::env::var_os("PU_TEST_CHILD_DONE").unwrap(), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        write_script(&fake_sudo, SYSTEM_SWAP_SUDO);
        write_script(&bin.join("mv"), EXCHANGE_MV);

        let src = dir.path().join("src_dir");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("new.txt"), b"new").unwrap();
        let dest = Path::new("/usr/share");
        let new = temp_sibling(dest, TEMP_NEW_SUFFIX)
            .to_string_lossy()
            .to_string();
        let sudo_log = dir.path().join("sudo-args.log");
        let done = dir.path().join("child-done");

        let output = run_child(
            SYSTEM_SWAP_CHILD,
            &bin,
            &[
                ("PU_TEST_SWAP_LOG", sudo_log.to_str().unwrap()),
                ("PU_TEST_CHILD_DONE", done.to_str().unwrap()),
                ("PU_TEST_SRC", src.to_str().unwrap()),
                ("PU_TEST_DEST", dest.to_str().unwrap()),
                ("PU_TEST_FAKE_SUDO", fake_sudo.to_str().unwrap()),
            ],
        );
        assert!(
            output.status.success() && done.exists(),
            "child run failed: {}\n--- stderr\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );

        let mv_calls: Vec<Vec<String>> =
            mv_invocations(&std::fs::read_to_string(&sudo_log).unwrap());
        assert_eq!(
            mv_calls,
            vec![argv(&[
                "env",
                "LC_ALL=C",
                "mv",
                "--exchange",
                "--no-target-directory",
                new.as_str(),
                "/usr/share"
            ])],
            "the system path swap did not use sudo mv --exchange"
        );
    }

    #[test]
    fn package_locators_do_not_follow_a_link_out_of_the_extract_dir() {
        let dir = tempfile::tempdir().unwrap();
        let extract = dir.path().join("extract");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&extract).unwrap();
        std::fs::create_dir_all(outside.join("contents")).unwrap();
        std::fs::write(outside.join("metadata.json"), b"{}").unwrap();
        std::fs::write(outside.join("index.theme"), b"[Icon Theme]").unwrap();
        std::os::unix::fs::symlink(&outside, extract.join("linked")).unwrap();

        assert!(
            find_package_dir(&extract).is_none(),
            "a link to an outside component root became the package root"
        );
        assert!(
            find_index_theme_dirs(&extract).is_empty(),
            "a link to an outside icon theme became the source"
        );
        assert!(
            find_wallpaper_source(&extract).is_none(),
            "a link to an outside wallpaper became the source"
        );
        assert!(
            find_component_root_in_archive(&extract, ComponentType::GlobalTheme).is_none(),
            "a link to an outside component root became the archive root"
        );
    }

    #[test]
    fn the_color_scheme_locator_does_not_follow_a_link_out_of_the_extract_dir() {
        let dir = tempfile::tempdir().unwrap();
        let extract = dir.path().join("extract");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(extract.join("real")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("Window.colors"), b"[Colors:Window]").unwrap();
        std::os::unix::fs::symlink(&outside, extract.join("real").join("linked")).unwrap();

        assert!(
            locate_color_scheme_file(&extract).is_none(),
            "a link to an outside directory became the color scheme source"
        );
    }

    fn mkfifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo {} failed", path.display());
    }

    #[test]
    fn a_symlinked_package_metadata_json_is_refused() {
        let package = tempfile::tempdir().unwrap();
        std::fs::write(package.path().join("metadata.desktop"), "[Desktop Entry]\n").unwrap();
        let real = package.path().join("real.json");
        std::fs::write(&real, r#"{"KPlugin": {"Id": "org.other.widget"}}"#).unwrap();
        std::os::unix::fs::symlink(&real, package.path().join("metadata.json")).unwrap();

        let refusal = verify_package_metadata(package.path()).unwrap_err();

        assert_eq!(refusal.kind, FailureKind::Install);
        assert!(
            refusal.message.contains("metadata.json"),
            "{}",
            refusal.message
        );
    }

    #[test]
    fn a_fifo_package_metadata_json_is_refused() {
        let package = tempfile::tempdir().unwrap();
        std::fs::write(package.path().join("metadata.desktop"), "[Desktop Entry]\n").unwrap();
        mkfifo(&package.path().join("metadata.json"));

        let refusal = verify_package_metadata(package.path()).unwrap_err();

        assert_eq!(refusal.kind, FailureKind::Install);
        assert!(
            refusal.message.contains("metadata.json"),
            "{}",
            refusal.message
        );
    }

    /// A component whose installed tree is `path`, for the plugin-id checks.
    fn widget_at(path: &Path, directory_name: &str) -> InstalledComponent {
        InstalledComponent {
            name: "Installed Widget".to_string(),
            directory_name: directory_name.to_string(),
            version: "1.0".to_string(),
            component_type: ComponentType::PlasmaWidget,
            path: path.to_path_buf(),
            is_system: false,
            release_date: String::new(),
        }
    }

    /// An installed widget whose `metadata.json` names `id`, and an extract
    /// directory holding a package at `package_name`.
    fn plugin_id_fixture(
        installed_id: &str,
        package_name: &str,
    ) -> (
        tempfile::TempDir,
        tempfile::TempDir,
        InstalledComponent,
        PathBuf,
    ) {
        let installed = tempfile::tempdir().unwrap();
        std::fs::write(
            installed.path().join("metadata.json"),
            format!(r#"{{"KPlugin": {{"Id": "{installed_id}"}}}}"#),
        )
        .unwrap();
        let component = widget_at(installed.path(), installed_id);
        let extract = tempfile::tempdir().unwrap();
        let package = extract.path().join(package_name);
        std::fs::create_dir(&package).unwrap();
        (installed, extract, component, package)
    }

    fn assert_different_widget(refusal: &ComponentFailure) {
        assert_eq!(refusal.kind, FailureKind::Install);
        assert!(
            refusal
                .message
                .contains("store entry is a different widget"),
            "{}",
            refusal.message
        );
    }

    #[test]
    fn a_package_with_no_plugin_id_is_refused_when_the_installed_side_has_one() {
        let (_installed, extract, component, package) =
            plugin_id_fixture("org.installed.widget", "org.installed.widget");
        std::fs::write(
            package.join("metadata.desktop"),
            "[Desktop Entry]\nName=Nameless\n",
        )
        .unwrap();

        let refusal = verify_package_plugin_id(extract.path(), &component).unwrap_err();

        assert_different_widget(&refusal);
    }

    #[test]
    fn a_chain_of_package_links_leaving_the_root_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("package");
        std::fs::create_dir_all(package.join("a/b")).unwrap();
        std::os::unix::fs::symlink("../..", package.join("a/b/s")).unwrap();
        std::os::unix::fs::symlink("s/../../..", package.join("a/b/l")).unwrap();

        let refusal = verify_package_tree(&package, ComponentType::PlasmaWidget).unwrap_err();

        assert_eq!(refusal.kind, FailureKind::Install);
        assert!(
            refusal.message.contains("outside the package root"),
            "{}",
            refusal.message
        );
    }

    #[test]
    fn a_package_directory_link_is_refused_for_kpackagetool() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("package");
        std::fs::create_dir_all(package.join("contents/ui")).unwrap();
        std::fs::write(package.join("contents/ui/main.qml"), "Item {}").unwrap();
        std::os::unix::fs::symlink("..", package.join("contents/ui/loop")).unwrap();

        let refusal = verify_package_tree(&package, ComponentType::PlasmaWidget).unwrap_err();

        assert_eq!(refusal.kind, FailureKind::Install);
        assert!(refusal.message.contains("directory"), "{}", refusal.message);
    }

    #[test]
    fn a_package_link_staying_inside_its_root_is_allowed() {
        let root = tempfile::tempdir().unwrap();
        let package = root.path().join("package");
        std::fs::create_dir_all(package.join("sub")).unwrap();
        std::fs::write(package.join("target.txt"), b"inside").unwrap();
        std::os::unix::fs::symlink("../target.txt", package.join("sub").join("link")).unwrap();

        verify_package_tree(&package, ComponentType::IconTheme).unwrap();
    }

    fn theme_component(
        path: &Path,
        directory_name: &str,
        component_type: ComponentType,
    ) -> InstalledComponent {
        InstalledComponent {
            name: directory_name.to_string(),
            directory_name: directory_name.to_string(),
            version: "1.0".to_string(),
            component_type,
            path: path.to_path_buf(),
            is_system: false,
            release_date: String::new(),
        }
    }

    const HUNG_CHILD: &str =
        "installer::install::tests::a_hung_kpackagetool_is_killed_at_the_timeout";

    /// A fake named `kpackagetool6` that forks a helper which keeps the pipes
    /// open, then sleeps: killing only the direct child leaves the run blocked.
    const FORKING_KPACKAGETOOL: &str = "#!/bin/sh\nsh -c 'sleep 30' &\nsleep 30\n";

    #[test]
    fn a_hung_kpackagetool_is_killed_at_the_timeout() {
        if std::env::var_os("PU_TEST_HUNG_KPACKAGETOOL").is_some() {
            let extract = PathBuf::from(std::env::var("PU_TEST_EXTRACT").unwrap());
            let component = widget_at(
                Path::new(&std::env::var("PU_TEST_COMPONENT").unwrap()),
                "org.test.widget",
            );
            let started = std::time::Instant::now();

            let package_dir = prepare_package(&extract, &component, "2.0").unwrap();
            let refusal = install_prepared_package(&package_dir, &component).unwrap_err();

            assert_eq!(refusal.kind, FailureKind::Install);
            assert!(refusal.message.contains("timed out"), "{}", refusal.message);
            assert!(
                started.elapsed() < std::time::Duration::from_secs(3),
                "a forked kpackagetool kept the run: {:?}",
                started.elapsed()
            );
            std::fs::write(std::env::var_os("PU_TEST_CHILD_DONE").unwrap(), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_script(&bin.join("kpackagetool6"), FORKING_KPACKAGETOOL);
        let extract = dir.path().join("extract");
        std::fs::create_dir_all(extract.join("org.test.widget")).unwrap();
        std::fs::write(
            extract.join("org.test.widget").join("metadata.json"),
            r#"{"KPlugin": {"Id": "org.test.widget"}}"#,
        )
        .unwrap();
        let component = dir.path().join("component");
        let done = dir.path().join("child-done");

        let output = run_child(
            HUNG_CHILD,
            &bin,
            &[
                ("PU_TEST_HUNG_KPACKAGETOOL", "1"),
                ("PU_TEST_KPACKAGETOOL_TIMEOUT_MS", "100"),
                ("PU_TEST_CHILD_DONE", done.to_str().unwrap()),
                ("PU_TEST_EXTRACT", extract.to_str().unwrap()),
                ("PU_TEST_COMPONENT", component.to_str().unwrap()),
            ],
        );

        assert!(
            output.status.success() && done.exists(),
            "child run failed ({}; body completed: {})\n--- stderr\n{}",
            output.status,
            done.exists(),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// A fake `kpackagetool6` that records its pid and outlives the timeout.
    const RECORDED_SLEEPING_KPACKAGETOOL: &str =
        "#!/bin/sh\necho $$ > \"$PU_TEST_TOOL_PID\"\nexec sleep 30\n";

    /// Whether `pid` names a process that has not exited; a zombie has.
    pub(in crate::installer) fn process_running(pid: i32) -> bool {
        std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
            stat.rsplit_once(") ")
                .is_some_and(|(_, rest)| !rest.starts_with('Z'))
        })
    }

    /// The pid a fake recorded at `pid_file`, waiting up to five seconds for
    /// it to write one.
    fn recorded_pid(pid_file: &Path) -> i32 {
        let written_by = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let problem = match std::fs::read_to_string(pid_file) {
                Ok(recorded) => match recorded.trim().parse() {
                    Ok(pid) => return pid,
                    Err(e) => format!("{}: {e}", pid_file.display()),
                },
                Err(e) => format!("{}: {e}", pid_file.display()),
            };
            assert!(
                std::time::Instant::now() < written_by,
                "the fake never recorded a usable pid at {problem}"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    /// Kills the process whose pid `pid_file` holds, waits for it to go, and
    /// returns whether it was still running. A fake writes that file when it
    /// starts, so a file that is not there yet is waited for up to five seconds
    /// rather than read at once.
    pub(in crate::installer) fn stop_recorded(pid_file: &Path) -> bool {
        let pid = recorded_pid(pid_file);
        let running = process_running(pid);
        let _ = nix::sys::signal::kill(Pid::from_raw(pid), Signal::SIGKILL);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while process_running(pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(!process_running(pid), "the stub {pid} outlived the test");
        running
    }

    fn assert_child_done(output: &std::process::Output, done: &Path) {
        assert!(
            output.status.success() && done.exists(),
            "child run failed ({}; body completed: {})\n--- stderr\n{}",
            output.status,
            done.exists(),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    const WAITING_SUDO_CHILD: &str =
        "installer::install::tests::a_sudo_reaped_only_after_the_sigkill_keeps_the_backup";

    /// A fake `sudo` that outlives `SIGTERM` and becomes its command, so only
    /// the `SIGKILL` ends it, and the group is empty once it is reaped.
    const KILLED_SUDO: &str =
        "#!/bin/sh\nif [ \"$1\" = -n ]; then shift; fi\ntrap '' TERM\nexec \"$@\"\n";

    /// A `sudo` that needed the `SIGKILL` proves nothing about its command, even
    /// when the group probe then finds the group empty and both pipes closed.
    #[test]
    fn a_sudo_reaped_only_after_the_sigkill_keeps_the_backup() {
        if std::env::var_os("PU_TEST_WAITING_SUDO").is_some() {
            let root = PathBuf::from(std::env::var("PU_TEST_ROOT").unwrap());
            let backup = root.join("backup");
            let component = widget_at(&root.join("component"), "org.test.widget");
            let slot = super::super::InstallSlot::new();

            assert_fake_sudo_runs("kpackagetool6 --global");
            let failure =
                install_via_kpackagetool(&root.join("package"), &component, true).unwrap_err();
            assert_eq!(failure.message, "kpackagetool6 timed out after 0 s");
            assert!(
                failure.process_may_still_run,
                "a sudo that needed the SIGKILL was read as proof its tool is gone"
            );
            let refusal = super::super::handle_installation_failure(
                &backup,
                &component,
                &failure,
                &slot.acquire(),
            )
            .unwrap_err();
            assert_eq!(
                refusal.message,
                format!(
                    "install failed (kpackagetool6 timed out after 0 s), and the tool that failed it may still be running; the backup was kept at \"{}\"",
                    backup.display()
                )
            );
            assert_eq!(
                std::fs::read_to_string(component.path.join("marker")).unwrap(),
                "being written"
            );
            std::fs::write(std::env::var_os("PU_TEST_CHILD_DONE").unwrap(), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        write_script(&fake_sudo, KILLED_SUDO);
        write_script(&bin.join("kpackagetool6"), RECORDED_SLEEPING_KPACKAGETOOL);
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("package")).unwrap();
        std::fs::write(
            root.join("package").join("metadata.json"),
            r#"{"KPlugin": {"Id": "org.test.widget"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("component")).unwrap();
        std::fs::write(root.join("component").join("marker"), b"being written").unwrap();
        std::fs::create_dir_all(root.join("backup")).unwrap();
        std::fs::write(root.join("backup").join("marker"), b"old").unwrap();
        let tool_pid = dir.path().join("tool-pid");
        let done = dir.path().join("child-done");

        let output = run_child(
            WAITING_SUDO_CHILD,
            &bin,
            &[
                ("PU_TEST_WAITING_SUDO", "1"),
                ("PU_TEST_KPACKAGETOOL_TIMEOUT_MS", "500"),
                ("PU_TEST_CHILD_DONE", done.to_str().unwrap()),
                ("PU_TEST_ROOT", root.to_str().unwrap()),
                ("PU_TEST_TOOL_PID", tool_pid.to_str().unwrap()),
                ("PU_TEST_FAKE_SUDO", fake_sudo.to_str().unwrap()),
            ],
        );

        assert_child_done(&output, &done);
        let survived = stop_recorded(&tool_pid);
        assert!(
            !survived,
            "the fake tool outlived the SIGKILL, so the group probe was not empty"
        );
    }

    const TERM_EXIT_CHILD: &str =
        "installer::install::tests::a_timed_out_tool_that_exits_on_sigterm_is_restored";

    /// A tool that ends on `SIGTERM` within the grace, with its group and its
    /// pipes, is gone, and its backup goes back as before.
    #[test]
    fn a_timed_out_tool_that_exits_on_sigterm_is_restored() {
        if std::env::var_os("PU_TEST_TERM_EXIT").is_some() {
            let root = PathBuf::from(std::env::var("PU_TEST_ROOT").unwrap());
            let backup = root.join("backup");
            let component = widget_at(&root.join("component"), "org.test.widget");
            let slot = super::super::InstallSlot::new();

            let failure =
                install_via_kpackagetool(&root.join("package"), &component, false).unwrap_err();
            assert_eq!(failure.message, "kpackagetool6 timed out after 0 s");
            assert!(
                !failure.process_may_still_run,
                "a tool that exited on SIGTERM was read as possibly running"
            );
            super::super::handle_installation_failure(
                &backup,
                &component,
                &failure,
                &slot.acquire(),
            )
            .unwrap();
            assert_eq!(
                std::fs::read_to_string(component.path.join("marker")).unwrap(),
                "old"
            );
            std::fs::write(std::env::var_os("PU_TEST_CHILD_DONE").unwrap(), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_script(&bin.join("kpackagetool6"), RECORDED_SLEEPING_KPACKAGETOOL);
        let root = dir.path().join("root");
        std::fs::create_dir_all(root.join("package")).unwrap();
        std::fs::write(
            root.join("package").join("metadata.json"),
            r#"{"KPlugin": {"Id": "org.test.widget"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("component")).unwrap();
        std::fs::write(root.join("component").join("marker"), b"being written").unwrap();
        std::fs::create_dir_all(root.join("backup")).unwrap();
        std::fs::write(root.join("backup").join("marker"), b"old").unwrap();
        let tool_pid = dir.path().join("tool-pid");
        let done = dir.path().join("child-done");

        let output = run_child(
            TERM_EXIT_CHILD,
            &bin,
            &[
                ("PU_TEST_TERM_EXIT", "1"),
                ("PU_TEST_KPACKAGETOOL_TIMEOUT_MS", "500"),
                ("PU_TEST_CHILD_DONE", done.to_str().unwrap()),
                ("PU_TEST_ROOT", root.to_str().unwrap()),
                ("PU_TEST_TOOL_PID", tool_pid.to_str().unwrap()),
            ],
        );

        let survived = stop_recorded(&tool_pid);
        assert_child_done(&output, &done);
        assert!(!survived, "the fake tool outlived the SIGTERM");
    }

    const KEPT_BACKUP_CHILD: &str =
        "installer::install::tests::a_kept_backup_is_repaired_once_the_timed_out_tool_is_gone";

    /// A fake `kpackagetool6` that starts writing the component, then leaves a
    /// writer in a session of its own holding the pipes, and ends on
    /// `SIGTERM`.
    const SESSION_LEAVING_KPACKAGETOOL: &str = r#"#!/bin/sh
printf half > "$PU_TEST_COMPONENT/marker"
setsid sh -c 'echo $$ > "$PU_TEST_TOOL_PID"; exec sleep 30' &
exec sleep 30
"#;

    /// The first run's timed-out tool leaves a writer behind, so the backup
    /// and its install record stay; once that writer is gone, the next run's
    /// repair puts the component back from the kept backup.
    #[test]
    fn a_kept_backup_is_repaired_once_the_timed_out_tool_is_gone() {
        if let Some(run) = std::env::var_os("PU_TEST_KEPT_BACKUP_RUN") {
            let sites = super::super::RecordSites::scan(false);
            if run == "repair" {
                super::super::repair_records(&sites);
            } else {
                let component = widget_at(
                    Path::new(&std::env::var("PU_TEST_COMPONENT").unwrap()),
                    "org.test.widget",
                );
                let update = crate::types::AvailableUpdate::builder(component, 1, "2.0")
                    .download_url(std::env::var("PU_TEST_DOWNLOAD").unwrap())
                    .build();
                let slot = super::super::InstallSlot::new();
                let refusal = super::super::update_component(
                    &update,
                    &reqwest::blocking::Client::new(),
                    &(),
                    &super::super::BackupLedger::default(),
                    &slot,
                    &sites,
                )
                .err()
                .expect("the timed-out install was reported as landed");
                assert_eq!(refusal.kind, FailureKind::Install);
                assert!(
                    refusal.message.starts_with(
                        "install failed (kpackagetool6 timed out after 1 s and is still running), and the tool that failed it may still be running; the backup was kept at "
                    ),
                    "{}",
                    refusal.message
                );
            }
            std::fs::write(std::env::var_os("PU_TEST_CHILD_DONE").unwrap(), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_script(&bin.join("kpackagetool6"), SESSION_LEAVING_KPACKAGETOOL);
        let component = root.join("data/plasma/plasmoids/org.test.widget");
        std::fs::create_dir_all(&component).unwrap();
        std::fs::write(
            component.join("metadata.json"),
            r#"{"KPlugin": {"Id": "org.test.widget", "Version": "1.0"}}"#,
        )
        .unwrap();
        std::fs::write(component.join("marker"), b"old").unwrap();
        let package = root.join("src/org.test.widget");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("metadata.json"),
            r#"{"KPlugin": {"Id": "org.test.widget", "Version": "2.0"}}"#,
        )
        .unwrap();
        let archive = root.join("package.tar");
        let status = std::process::Command::new("tar")
            .arg("--create")
            .arg("--format=ustar")
            .arg("--file")
            .arg(&archive)
            .arg("--directory")
            .arg(root.join("src"))
            .arg("org.test.widget")
            .status()
            .unwrap();
        assert!(status.success(), "tar failed building the fixture");
        let body = String::from_utf8(std::fs::read(&archive).unwrap()).unwrap();
        let (base, _) = crate::testutil::serve(move |_| crate::testutil::ok(body.clone()));
        for sub in ["home", "config", "cache", "share", "tmp"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        let tool_pid = root.join("tool-pid");
        let done = root.join("child-done");
        let path = |sub: &str| root.join(sub).to_str().unwrap().to_string();
        let download = format!("{base}/package.tar");
        let mut envs = vec![
            ("PU_TEST_KPACKAGETOOL_TIMEOUT_MS", "1000".to_string()),
            ("PU_TEST_CHILD_DONE", done.to_str().unwrap().to_string()),
            ("PU_TEST_COMPONENT", component.to_str().unwrap().to_string()),
            ("PU_TEST_DOWNLOAD", download),
            ("PU_TEST_TOOL_PID", tool_pid.to_str().unwrap().to_string()),
            ("HOME", path("home")),
            ("XDG_DATA_HOME", path("data")),
            ("XDG_CONFIG_HOME", path("config")),
            ("XDG_CACHE_HOME", path("cache")),
            ("XDG_DATA_DIRS", path("share")),
            ("TMPDIR", path("tmp")),
        ];
        let run = |envs: &[(&str, String)]| {
            let envs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
            run_child(KEPT_BACKUP_CHILD, &bin, &envs)
        };

        envs.push(("PU_TEST_KEPT_BACKUP_RUN", "update".to_string()));
        let timed_out = run(&envs);
        let survived = stop_recorded(&tool_pid);
        assert_child_done(&timed_out, &done);
        assert!(
            survived,
            "the writer did not outlive the run, so the fixture tests nothing"
        );
        assert_eq!(
            std::fs::read_to_string(component.join("marker")).unwrap(),
            "half",
            "the backup was restored over a tree the tool's writer may still be writing"
        );
        let record = super::super::record::record_path(&component);
        let named = std::fs::read_to_string(&record).unwrap();
        let backup = PathBuf::from(named.strip_suffix('\n').unwrap());
        assert_eq!(
            std::fs::read_to_string(backup.join("marker")).unwrap(),
            "old"
        );

        std::fs::remove_file(&done).unwrap();
        envs.pop();
        envs.push(("PU_TEST_KEPT_BACKUP_RUN", "repair".to_string()));
        let repaired = run(&envs);
        assert_child_done(&repaired, &done);
        assert_eq!(
            std::fs::read_to_string(component.join("marker")).unwrap(),
            "old",
            "the next run did not restore the component from the kept backup"
        );
        assert!(
            !record.exists(),
            "the repaired component's install record stayed"
        );
    }

    const FALLBACK_CHILD: &str =
        "installer::install::tests::a_timed_out_fallback_install_does_not_copy_over_the_tool";

    /// A global theme's `kpackagetool6` times out with a writer still holding
    /// the pipes, so the tool may still run: the type's direct fallback must
    /// not copy the package over it, and the backup and its record stay for
    /// the next run.
    #[test]
    fn a_timed_out_fallback_install_does_not_copy_over_the_tool() {
        if std::env::var_os("PU_TEST_FALLBACK_RUN").is_some() {
            let root = PathBuf::from(std::env::var("PU_TEST_ROOT").unwrap());
            let component = InstalledComponent::new(
                "Test Global Theme",
                "org.test.globaltheme",
                ComponentType::GlobalTheme,
                root.join("data/plasma/look-and-feel/org.test.globaltheme"),
            )
            .with_version("1.0");
            let update = crate::types::AvailableUpdate::builder(component, 1, "2.0")
                .download_url(std::env::var("PU_TEST_DOWNLOAD").unwrap())
                .build();
            let slot = super::super::InstallSlot::new();
            let sites = super::super::RecordSites::scan(false);

            let refusal = super::super::update_component(
                &update,
                &reqwest::blocking::Client::new(),
                &(),
                &super::super::BackupLedger::default(),
                &slot,
                &sites,
            )
            .err()
            .expect("a timed-out fallback install was reported as landed");
            assert_eq!(refusal.kind, FailureKind::Install);
            assert!(
                refusal.message.starts_with(
                    "install failed (kpackagetool6 timed out after 1 s and is still running), and the tool that failed it may still be running; the backup was kept at "
                ),
                "{}",
                refusal.message
            );
            std::fs::write(std::env::var_os("PU_TEST_CHILD_DONE").unwrap(), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_script(&bin.join("kpackagetool6"), SESSION_LEAVING_KPACKAGETOOL);
        let component_path = root.join("data/plasma/look-and-feel/org.test.globaltheme");
        std::fs::create_dir_all(&component_path).unwrap();
        std::fs::write(
            component_path.join("metadata.json"),
            r#"{"KPlugin": {"Id": "org.test.globaltheme", "Version": "1.0"}}"#,
        )
        .unwrap();
        std::fs::write(component_path.join("marker"), b"old").unwrap();
        let package = root.join("src/org.test.globaltheme");
        std::fs::create_dir_all(package.join("contents")).unwrap();
        std::fs::write(
            package.join("metadata.json"),
            r#"{"KPlugin": {"Id": "org.test.globaltheme", "Version": "2.0"}}"#,
        )
        .unwrap();
        std::fs::write(package.join("contents").join("copied"), b"new").unwrap();
        let archive = root.join("package.tar");
        let status = std::process::Command::new("tar")
            .arg("--create")
            .arg("--format=ustar")
            .arg("--file")
            .arg(&archive)
            .arg("--directory")
            .arg(root.join("src"))
            .arg("org.test.globaltheme")
            .status()
            .unwrap();
        assert!(status.success(), "tar failed building the fixture");
        let body = String::from_utf8(std::fs::read(&archive).unwrap()).unwrap();
        let (base, _) = crate::testutil::serve(move |_| crate::testutil::ok(body.clone()));
        for sub in ["home", "config", "cache", "share", "tmp"] {
            std::fs::create_dir_all(root.join(sub)).unwrap();
        }
        let tool_pid = root.join("tool-pid");
        let done = root.join("child-done");
        let path = |sub: &str| root.join(sub).to_str().unwrap().to_string();
        let envs = vec![
            ("PU_TEST_FALLBACK_RUN", "1".to_string()),
            ("PU_TEST_KPACKAGETOOL_TIMEOUT_MS", "1000".to_string()),
            ("PU_TEST_CHILD_DONE", done.to_str().unwrap().to_string()),
            ("PU_TEST_ROOT", root.to_str().unwrap().to_string()),
            ("PU_TEST_DOWNLOAD", format!("{base}/package.tar")),
            ("PU_TEST_TOOL_PID", tool_pid.to_str().unwrap().to_string()),
            (
                "PU_TEST_COMPONENT",
                component_path.to_str().unwrap().to_string(),
            ),
            ("HOME", path("home")),
            ("XDG_DATA_HOME", path("data")),
            ("XDG_CONFIG_HOME", path("config")),
            ("XDG_CACHE_HOME", path("cache")),
            ("XDG_DATA_DIRS", path("share")),
            ("TMPDIR", path("tmp")),
        ];
        let envs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();

        let output = run_child(FALLBACK_CHILD, &bin, &envs);

        let survived = stop_recorded(&tool_pid);
        assert_child_done(&output, &done);
        assert!(
            survived,
            "the tool did not outlive the run, so the fixture tests nothing"
        );
        assert_eq!(
            std::fs::read_to_string(component_path.join("marker")).unwrap(),
            "half",
            "the direct fallback copied over a tool that may still be running"
        );
        assert!(
            !component_path.join("contents").exists(),
            "the direct fallback ran: the package's contents landed in the component"
        );
        let record = super::super::record::record_path(&component_path);
        let named = std::fs::read_to_string(&record).unwrap();
        let backup = PathBuf::from(named.strip_suffix('\n').unwrap());
        assert_eq!(
            std::fs::read_to_string(backup.join("marker")).unwrap(),
            "old",
            "the kept backup changed"
        );
    }

    const ID_LESS_CHILD: &str =
        "installer::install::tests::an_id_less_package_answered_not_installed_is_not_copied";

    /// kpackagetool answers an id-less package "not installed" too (measured:
    /// `Error: Plugin metadata is not installed.`, exit 2), but such a package
    /// is one it refuses to install, so the answer must not lead to a copy.
    #[test]
    fn an_id_less_package_answered_not_installed_is_not_copied() {
        if std::env::var_os("PU_TEST_ID_LESS").is_some() {
            let extract = PathBuf::from(std::env::var("PU_TEST_EXTRACT").unwrap());
            let component_dir = PathBuf::from(std::env::var("PU_TEST_COMPONENT").unwrap());
            // The tool's answer is judged on its own here: an update refuses
            // an id-less package before the slot, so this guard is reached
            // only through the tool route itself.
            let component = theme_component(
                &component_dir,
                "org.test.widget",
                ComponentType::GlobalTheme,
            );

            let package_dir = extract.join("org.test.widget");
            let refusal = install_via_kpackagetool(&package_dir, &component, false).unwrap_err();

            assert_eq!(refusal.kind, FailureKind::Install);
            assert!(
                !component_dir.join("contents/ui/main.qml").exists(),
                "an id-less package was copied over the component"
            );
            std::fs::write(std::env::var_os("PU_TEST_CHILD_DONE").unwrap(), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        write_script(
            &bin.join("kpackagetool6"),
            "#!/bin/sh\necho 'Error: Plugin metadata is not installed.'\nexit 2\n",
        );
        let package = dir.path().join("extract/org.test.widget");
        std::fs::create_dir_all(package.join("contents/ui")).unwrap();
        std::fs::write(
            package.join("metadata.json"),
            r#"{"KPlugin": {"Name": "Installed Widget", "Version": "2.0"}}"#,
        )
        .unwrap();
        std::fs::write(package.join("contents/ui/main.qml"), "Item {}\n").unwrap();
        let component = dir.path().join("component/org.test.widget");
        std::fs::create_dir_all(&component).unwrap();
        std::fs::write(
            component.join("metadata.json"),
            r#"{"KPlugin": {"Name": "Installed Widget", "Version": "1.0"}}"#,
        )
        .unwrap();
        let done = dir.path().join("child-done");
        let extract = dir.path().join("extract");

        let output = run_child(
            ID_LESS_CHILD,
            &bin,
            &[
                ("PU_TEST_ID_LESS", "1"),
                ("PU_TEST_CHILD_DONE", done.to_str().unwrap()),
                ("PU_TEST_EXTRACT", extract.to_str().unwrap()),
                ("PU_TEST_COMPONENT", component.to_str().unwrap()),
            ],
        );

        assert!(
            output.status.success() && done.exists(),
            "child run failed ({}; body completed: {})\n--- stderr\n{}",
            output.status,
            done.exists(),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    const NON_OBJECT_CHILD: &str = "installer::install::tests::a_package_metadata_json_that_is_not_an_object_fails_before_kpackagetool";

    #[test]
    fn a_package_metadata_json_that_is_not_an_object_fails_before_kpackagetool() {
        if std::env::var_os("PU_TEST_NON_OBJECT").is_some() {
            let extract = PathBuf::from(std::env::var("PU_TEST_EXTRACT").unwrap());
            let component = widget_at(
                Path::new(&std::env::var("PU_TEST_COMPONENT").unwrap()),
                "org.test.widget",
            );

            let refusal = prepare_package(&extract, &component, "2.0").unwrap_err();

            assert_eq!(refusal.kind, FailureKind::Install);
            assert!(
                !Path::new(&std::env::var("PU_TEST_KPACKAGETOOL_LOG").unwrap()).exists(),
                "kpackagetool6 ran on a metadata.json that is not an object"
            );
            std::fs::write(std::env::var_os("PU_TEST_CHILD_DONE").unwrap(), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = dir.path().join("kpackagetool.log");
        write_script(
            &bin.join("kpackagetool6"),
            &format!("#!/bin/sh\necho \"$*\" >> '{}'\nexit 0\n", log.display()),
        );
        let extract = dir.path().join("extract");
        std::fs::create_dir_all(extract.join("org.test.widget")).unwrap();
        std::fs::write(
            extract.join("org.test.widget").join("metadata.json"),
            "[1, 2, 3]",
        )
        .unwrap();
        let component = dir.path().join("component");
        let done = dir.path().join("child-done");

        let output = run_child(
            NON_OBJECT_CHILD,
            &bin,
            &[
                ("PU_TEST_NON_OBJECT", "1"),
                ("PU_TEST_CHILD_DONE", done.to_str().unwrap()),
                ("PU_TEST_KPACKAGETOOL_LOG", log.to_str().unwrap()),
                ("PU_TEST_EXTRACT", extract.to_str().unwrap()),
                ("PU_TEST_COMPONENT", component.to_str().unwrap()),
            ],
        );

        assert!(
            output.status.success() && done.exists(),
            "child run failed ({}; body completed: {})\n--- stderr\n{}",
            output.status,
            done.exists(),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// A readable `metadata.json` naming no `KPlugin.Id` beside a
    /// `metadata.desktop` naming the installed id: `kpackagetool6` reads the
    /// json alone and addresses such a package as `metadata` (measured
    /// 2026-11-29 on 2.0: `-u` exits 4 `Package plugin id not specified`
    /// after deleting an installed `<type dir>/metadata` whose json names a
    /// `KPackageStructure`), so the package is refused as id-less however the
    /// desktop reads.
    #[test]
    fn a_readable_id_less_json_beside_a_desktop_id_is_refused_as_id_less() {
        for body in [
            r#"{"KPlugin": {"Name": "No Id"}}"#,
            r#"{"KPlugin": {"Id": ""}}"#,
            r#"{"KPlugin": "not an object"}"#,
        ] {
            let dir = tempfile::tempdir().unwrap();
            let extract = dir.path().join("extract");
            let package = extract.join("org.test.style");
            std::fs::create_dir_all(&package).unwrap();
            std::fs::write(package.join("metadata.json"), body).unwrap();
            std::fs::write(
                package.join("metadata.desktop"),
                "[Desktop Entry]\nX-KDE-PluginInfo-Name=org.test.style\n",
            )
            .unwrap();
            let installed = dir.path().join("installed");
            std::fs::create_dir_all(&installed).unwrap();
            let component =
                theme_component(&installed, "org.test.style", ComponentType::PlasmaStyle);

            let refusal = prepare_package(&extract, &component, "2.0").unwrap_err();

            assert_eq!(refusal.kind, FailureKind::Install, "{body}");
            assert_eq!(
                refusal.message,
                "the package's metadata.json records no plugin id, which kpackagetool6 needs to install it",
                "{body}"
            );
        }
    }

    /// An over-cap `metadata.json` is refused naming the cap, before the
    /// `metadata.desktop` beside it is read.
    #[test]
    fn a_metadata_json_over_the_cap_is_refused_naming_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let extract = dir.path().join("extract");
        let package = extract.join("org.test.widget");
        std::fs::create_dir_all(&package).unwrap();
        std::fs::write(
            package.join("metadata.json"),
            format!(
                r#"{{"KPlugin": {{"Id": "org.test.widget"}}}}{}"#,
                " ".repeat(MAX_METADATA_BYTES as usize)
            ),
        )
        .unwrap();
        std::fs::write(
            package.join("metadata.desktop"),
            "[Desktop Entry]\nX-KDE-PluginInfo-Name=org.test.widget\n",
        )
        .unwrap();
        let installed = dir.path().join("installed");
        std::fs::create_dir_all(&installed).unwrap();
        let component = widget_at(&installed, "org.test.widget");

        let refusal = prepare_package(&extract, &component, "2.0").unwrap_err();

        assert_eq!(refusal.kind, FailureKind::Install);
        assert_eq!(
            refusal.message,
            format!(
                "\"{}/extract/org.test.widget/metadata.json\" is larger than the 1048576-byte metadata cap",
                dir.path().display()
            )
        );
    }

    /// A package whose `metadata.json` is over the read cap against an
    /// installed id: the installed-id guard cannot read the package's id, so
    /// it refuses the package before any install step, and no direct install
    /// can replace the component.
    #[test]
    fn an_over_cap_metadata_json_keeps_the_installed_id_check() {
        let (_installed, extract, component, package) =
            plugin_id_fixture("org.test.widget", "org.test.widget");
        std::fs::write(
            package.join("metadata.json"),
            format!(
                r#"{{"KPlugin": {{"Id": "org.test.widget"}}}}{}"#,
                " ".repeat(MAX_METADATA_BYTES as usize)
            ),
        )
        .unwrap();

        let refusal = verify_package_plugin_id(extract.path(), &component).unwrap_err();

        assert_eq!(refusal.kind, FailureKind::Install);
        assert_eq!(
            refusal.message,
            format!(
                "\"{}\" is larger than the {MAX_METADATA_BYTES}-byte metadata cap",
                package.join("metadata.json").display()
            )
        );
    }

    fn relative_files(root: &Path) -> Vec<String> {
        fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                let relative = path
                    .strip_prefix(base)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                if entry.file_type().unwrap().is_dir() {
                    walk(&path, base, out);
                } else {
                    out.push(relative);
                }
            }
        }
        let mut files = Vec::new();
        walk(root, root, &mut files);
        files.sort();
        files
    }

    fn write_sddm_desktop(dir: &Path, body: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("metadata.desktop"), body).unwrap();
    }

    /// Patching an SDDM theme's `metadata.desktop` changes only the `Version`
    /// line inside `[SddmGreeterTheme]`, keeps every other byte (CRLF, comments
    /// and other sections' `Version` lines included) and adds the line inside
    /// the section where it has none.
    #[test]
    fn patching_an_sddm_metadata_desktop_changes_only_the_section_version_line() {
        let cases: [(&str, &str, &str); 8] = [
            (
                "spaced key and CRLF",
                "[SddmGreeterTheme]\r\nName=X\r\nVersion = 0.1 \r\nAuthor=Y\r\n",
                "[SddmGreeterTheme]\r\nName=X\r\nVersion=2.0\r\nAuthor=Y\r\n",
            ),
            (
                "other sections keep their version",
                "[Other]\nVersion=9\n[SddmGreeterTheme]\nName=X\nVersion=0.1\n[Second]\nVersion=8\n",
                "[Other]\nVersion=9\n[SddmGreeterTheme]\nName=X\nVersion=2.0\n[Second]\nVersion=8\n",
            ),
            (
                "section without version before another section",
                "[SddmGreeterTheme]\nName=X\n[Other]\nVersion=9\n",
                "[SddmGreeterTheme]\nName=X\nVersion=2.0\n[Other]\nVersion=9\n",
            ),
            (
                "section without version at CRLF EOF",
                "[SddmGreeterTheme]\r\nName=X\r\n",
                "[SddmGreeterTheme]\r\nName=X\r\nVersion=2.0\r\n",
            ),
            (
                "comment inside the section",
                "# header comment\n[SddmGreeterTheme]\n; Version=7\nName=X\n",
                "# header comment\n[SddmGreeterTheme]\n; Version=7\nName=X\nVersion=2.0\n",
            ),
            (
                "byte order mark before the header",
                "\u{feff}[SddmGreeterTheme]\nName=X\nVersion=0.1\n",
                "\u{feff}[SddmGreeterTheme]\nName=X\nVersion=2.0\n",
            ),
            (
                "comment after the header",
                "[SddmGreeterTheme] # login theme\nName=X\nVersion=0.1\n",
                "[SddmGreeterTheme] # login theme\nName=X\nVersion=2.0\n",
            ),
            (
                "no trailing newline",
                "[SddmGreeterTheme]\nName=X",
                "[SddmGreeterTheme]\nName=X\nVersion=2.0",
            ),
        ];

        for (name, content, expected) in cases {
            assert_eq!(
                patch_sddm_version_content(content, "2.0").as_deref(),
                Some(expected),
                "{name}"
            );
        }
    }

    /// A theme folder is recognized by its `[SddmGreeterTheme]` section, as
    /// deep as an icon theme's folder; several folders install the one named
    /// like the installed folder, and an archive without one draws today's
    /// refusal.
    #[test]
    fn locate_sddm_theme_dir_recognizes_theme_folders_by_section() {
        let dir = tempfile::tempdir().unwrap();
        let dawn = dir.path().join("dawn");
        write_sddm_desktop(&dawn, "[SddmGreeterTheme]\nName=Dawn\nVersion=4\n");
        assert_eq!(locate_sddm_theme_dir(dir.path(), "dawn").unwrap(), dawn);

        let diamond_root = tempfile::tempdir().unwrap();
        let diamond = diamond_root.path().join("sddm/Diamond5.SDDM");
        write_sddm_desktop(&diamond, "[SddmGreeterTheme]\nName=Diamond5\n");
        assert_eq!(
            locate_sddm_theme_dir(diamond_root.path(), "Diamond5.SDDM").unwrap(),
            diamond
        );

        let willow_root = tempfile::tempdir().unwrap();
        let willow = willow_root.path().join("WillowLightSDDM");
        write_sddm_desktop(&willow, "[SddmGreeterTheme]\nName=Willow Light\n");
        let nested = willow.join("Nested");
        write_sddm_desktop(&nested, "[Desktop Entry]\nName=Nested\n");
        assert_eq!(
            locate_sddm_theme_dir(willow_root.path(), "WillowLightSDDM").unwrap(),
            willow
        );

        let ocean_root = tempfile::tempdir().unwrap();
        let ocean = ocean_root.path().join("Ocean");
        write_sddm_desktop(&ocean, "[SddmGreeterTheme]\nName=Ocean\n");
        let ocean_p6 = ocean_root.path().join("Ocean-P6");
        write_sddm_desktop(&ocean_p6, "[SddmGreeterTheme]\nName=Ocean-P6\n");
        assert_eq!(
            locate_sddm_theme_dir(ocean_root.path(), "Ocean-P6").unwrap(),
            ocean_p6
        );
        let refusal = locate_sddm_theme_dir(ocean_root.path(), "Mine").unwrap_err();
        assert_eq!(
            refusal.message,
            "archive holds several themes (\"Ocean\", \"Ocean-P6\") and none is named \"Mine\""
        );

        let none_root = tempfile::tempdir().unwrap();
        let plain = none_root.path().join("Plain");
        std::fs::create_dir_all(&plain).unwrap();
        std::fs::write(
            plain.join("metadata.desktop"),
            "[Desktop Entry]\nName=Not A Theme\n",
        )
        .unwrap();
        let json_only = none_root.path().join("JsonOnly");
        std::fs::create_dir_all(&json_only).unwrap();
        std::fs::write(
            json_only.join("metadata.json"),
            r#"{"KPlugin":{"Name":"No"}}"#,
        )
        .unwrap();
        let no_key = none_root.path().join("NoKey");
        std::fs::create_dir_all(&no_key).unwrap();
        std::fs::write(no_key.join("metadata.desktop"), "[SddmGreeterTheme]\n").unwrap();
        let refusal = locate_sddm_theme_dir(none_root.path(), "Plain").unwrap_err();
        assert_eq!(
            refusal.message,
            "no valid SDDM Theme structure found in archive"
        );
    }

    /// The Qt refusal compares the package's `QtVersion` with the installed
    /// theme's, reading both from `metadata.desktop` alone, trimming values
    /// and counting a missing or non-numeric one as 5.
    #[test]
    fn refuse_older_sddm_qt_version_compares_trims_and_defaults_to_5() {
        let cases: [(&str, Option<&str>, Option<&str>, bool); 7] = [
            ("lower", Some("6"), Some("5"), true),
            ("missing counts as 5", Some("6"), None, true),
            ("abc counts as 5", Some("6"), Some("abc"), true),
            ("trimmed values", Some(" 6 "), Some("5\r"), true),
            ("both marked 6", Some("6"), Some("6"), false),
            ("unmarked installed to 6", None, Some("6"), false),
            ("5 to 6", Some("5"), Some("6"), false),
        ];

        for (name, installed, package, refused) in cases {
            let dir = tempfile::tempdir().unwrap();
            let installed_dir = dir.path().join("installed");
            let package_dir = dir.path().join("package");
            let body = |value: Option<&str>| match value {
                Some(value) => format!("[SddmGreeterTheme]\nQtVersion={value}\n"),
                None => "[SddmGreeterTheme]\nName=Theme\n".to_string(),
            };
            write_sddm_desktop(&installed_dir, &body(installed));
            write_sddm_desktop(&package_dir, &body(package));
            std::fs::write(
                package_dir.join("metadata.json"),
                r#"{"KPlugin":{"Version":"9","QtVersion":"9"}}"#,
            )
            .unwrap();

            match refuse_older_sddm_qt_version(&package_dir, &installed_dir) {
                Err(refusal) => {
                    assert!(refused, "{name} was refused: {}", refusal.message);
                    assert_eq!(refusal.kind, FailureKind::Install, "{name}");
                    assert_eq!(
                        refusal.message, "package is made for Qt 5, the installed theme for Qt 6",
                        "{name}"
                    );
                }
                Ok(()) => assert!(!refused, "{name} was accepted"),
            }
        }
    }

    /// The installed `theme.conf.user` and the picture its `background` names
    /// inside the theme folder land in the new tree byte for byte; a package
    /// file at the same path, or at a parent of it, wins.
    #[test]
    fn keep_sddm_settings_copies_conf_and_picture_and_package_files_win() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("installed");
        std::fs::create_dir_all(installed.join("art")).unwrap();
        let conf = b"[General]\r\nbackground=\"art/mine.png\"\r\nshowClock=true\r\n";
        std::fs::write(installed.join("theme.conf.user"), conf).unwrap();
        std::fs::write(installed.join("art/mine.png"), b"mine-png").unwrap();
        let new = dir.path().join("new");
        std::fs::create_dir_all(new.join("art")).unwrap();
        std::fs::write(
            new.join("theme.conf.user"),
            b"[General]\nbackground=default.jpg\n",
        )
        .unwrap();
        std::fs::write(new.join("default.jpg"), b"default-jpg").unwrap();
        std::fs::write(new.join("art/mine.png"), b"package-png").unwrap();

        keep_sddm_settings(&new, &installed).unwrap();

        assert_eq!(std::fs::read(new.join("theme.conf.user")).unwrap(), conf);
        assert_eq!(
            std::fs::read(new.join("art/mine.png")).unwrap(),
            b"package-png"
        );
        assert_eq!(
            std::fs::read(new.join("default.jpg")).unwrap(),
            b"default-jpg"
        );

        // A package file where the picture's folder would go blocks the copy
        // without failing the update.
        let blocked_root = tempfile::tempdir().unwrap();
        let blocked_installed = blocked_root.path().join("installed");
        std::fs::create_dir_all(blocked_installed.join("art")).unwrap();
        let conf_bytes = b"[General]\nbackground=art/mine.png\n";
        std::fs::write(blocked_installed.join("theme.conf.user"), conf_bytes).unwrap();
        std::fs::write(blocked_installed.join("art/mine.png"), b"mine-png").unwrap();
        let blocked_new = blocked_root.path().join("new");
        std::fs::create_dir_all(&blocked_new).unwrap();
        std::fs::write(blocked_new.join("art"), b"package-file").unwrap();

        keep_sddm_settings(&blocked_new, &blocked_installed).unwrap();

        assert_eq!(
            std::fs::read(blocked_new.join("theme.conf.user")).unwrap(),
            conf_bytes
        );
        assert_eq!(
            std::fs::read(blocked_new.join("art")).unwrap(),
            b"package-file"
        );
        assert!(!blocked_new.join("art/mine.png").exists());

        // A package with no theme.conf.user and no copy of the picture gets
        // the installed settings and picture whole.
        let copy_root = tempfile::tempdir().unwrap();
        let copy_installed = copy_root.path().join("installed");
        std::fs::create_dir_all(&copy_installed).unwrap();
        let copy_conf = b"[General]\nbackground=mine.png\n";
        std::fs::write(copy_installed.join("theme.conf.user"), copy_conf).unwrap();
        std::fs::write(copy_installed.join("mine.png"), b"mine-png").unwrap();
        let copy_new = copy_root.path().join("new");
        std::fs::create_dir_all(&copy_new).unwrap();
        std::fs::write(copy_new.join("default.jpg"), b"default-jpg").unwrap();

        keep_sddm_settings(&copy_new, &copy_installed).unwrap();

        assert_eq!(
            std::fs::read(copy_new.join("theme.conf.user")).unwrap(),
            copy_conf
        );
        assert_eq!(
            std::fs::read(copy_new.join("mine.png")).unwrap(),
            b"mine-png"
        );
        assert_eq!(
            std::fs::read(copy_new.join("default.jpg")).unwrap(),
            b"default-jpg"
        );

        // A theme without theme.conf.user keeps the package's.
        let none_root = tempfile::tempdir().unwrap();
        let none_installed = none_root.path().join("installed");
        std::fs::create_dir_all(&none_installed).unwrap();
        let none_new = none_root.path().join("new");
        std::fs::create_dir_all(&none_new).unwrap();
        std::fs::write(none_new.join("theme.conf.user"), b"package-conf").unwrap();

        keep_sddm_settings(&none_new, &none_installed).unwrap();

        assert_eq!(
            std::fs::read(none_new.join("theme.conf.user")).unwrap(),
            b"package-conf"
        );

        // A package whose theme.conf.user is a link to its own theme.conf
        // gets its theme.conf.user unlinked before the installed bytes land,
        // so the linked theme.conf keeps its bytes.
        let link_root = tempfile::tempdir().unwrap();
        let link_installed = link_root.path().join("installed");
        std::fs::create_dir_all(&link_installed).unwrap();
        let link_conf = b"[General]\nbackground=mine.png\n";
        std::fs::write(link_installed.join("theme.conf.user"), link_conf).unwrap();
        let link_new = link_root.path().join("new");
        std::fs::create_dir_all(&link_new).unwrap();
        std::fs::write(link_new.join("theme.conf"), b"[General]\n").unwrap();
        std::os::unix::fs::symlink("theme.conf", link_new.join("theme.conf.user")).unwrap();

        keep_sddm_settings(&link_new, &link_installed).unwrap();

        assert_eq!(
            std::fs::read(link_new.join("theme.conf.user")).unwrap(),
            link_conf
        );
        assert_eq!(
            std::fs::read(link_new.join("theme.conf")).unwrap(),
            b"[General]\n"
        );
    }

    /// A `background` value is read from raw `theme.conf.user` bytes the way
    /// KDE and hand edits write them: a line without `=`, a file with no
    /// `[General]` header, an empty section at the end, a Latin-1 byte and a
    /// doubled backslash still name the picture; nothing outside `[General]`
    /// names one.
    #[test]
    fn sddm_background_value_reads_what_kde_and_hand_edits_write() {
        let cases: [(&[u8], Option<&str>); 7] = [
            (b"[General]\nshowClock\nbackground=a.png\n", Some("a.png")),
            (b"[General]\nfoo [x]\nbackground=a.png\n", Some("a.png")),
            (b"background=a.png\n", Some("a.png")),
            (b"[General]\nbackground=a.png\n\n[Empty]\n", Some("a.png")),
            (
                b"[General]\nauthor=J\xf6rg\nbackground=a.png\n",
                Some("a.png"),
            ),
            (
                b"[General]\nbackground=back\\\\slash.png\n",
                Some("back\\slash.png"),
            ),
            (b"[Other]\nbackground=x.png\n", None),
        ];
        for (conf, expected) in cases {
            assert_eq!(
                sddm_background_value(conf).as_deref(),
                expected,
                "{:?}",
                String::from_utf8_lossy(conf)
            );
        }
    }

    /// A `background` value that names nothing inside the installed theme
    /// folder copies nothing and lets the update go on, without reading a
    /// file outside the folder and without hanging on a FIFO.
    #[test]
    fn keep_sddm_settings_skips_outside_or_irregular_backgrounds() {
        let base = tempfile::tempdir().unwrap();
        let outside_secret = base.path().join("secret-outside.txt");
        std::fs::write(&outside_secret, b"SECRET-BYTES").unwrap();
        let values = [
            outside_secret.to_string_lossy().into_owned(),
            format!("\"{}\"", outside_secret.display()),
            "../secret-outside.txt".to_string(),
            format!("file://{}", outside_secret.display()),
            "link.png".to_string(),
            "linkdir/secret.png".to_string(),
            "\"linkdir/secret.png\"".to_string(),
            String::new(),
            "missing.png".to_string(),
            "folder".to_string(),
            "fifo".to_string(),
        ];

        for (index, value) in values.iter().enumerate() {
            let case_root = base.path().join(format!("case-{index}"));
            std::fs::create_dir_all(case_root.join("outside-dir")).unwrap();
            std::fs::write(case_root.join("secret-outside.txt"), b"SECRET-BYTES").unwrap();
            std::fs::write(case_root.join("outside-dir/secret.png"), b"SECRET-BYTES").unwrap();
            let installed = case_root.join("installed");
            std::fs::create_dir_all(&installed).unwrap();
            let conf = format!("[General]\nbackground={value}\n");
            std::fs::write(installed.join("theme.conf.user"), &conf).unwrap();
            std::os::unix::fs::symlink("../secret-outside.txt", installed.join("link.png"))
                .unwrap();
            std::os::unix::fs::symlink("../outside-dir", installed.join("linkdir")).unwrap();
            std::fs::create_dir_all(installed.join("folder")).unwrap();
            mkfifo(&installed.join("fifo"));
            let new = case_root.join("new");
            std::fs::create_dir_all(&new).unwrap();
            std::fs::write(new.join("pkg.txt"), b"package").unwrap();

            keep_sddm_settings(&new, &installed).unwrap();

            assert_eq!(
                std::fs::read(new.join("theme.conf.user")).unwrap(),
                conf.as_bytes(),
                "{value:?}"
            );
            assert_eq!(
                relative_files(&new),
                ["pkg.txt", "theme.conf.user"],
                "{value:?}"
            );
            for file in relative_files(&new) {
                let bytes = std::fs::read(new.join(&file)).unwrap();
                assert!(
                    !bytes
                        .windows(b"SECRET-BYTES".len())
                        .any(|w| w == b"SECRET-BYTES"),
                    "the secret's bytes reached {file} for {value:?}"
                );
            }
        }
    }

    /// Settings that are there and cannot be kept fail with the settings line
    /// before the new tree is written.
    #[test]
    fn keep_sddm_settings_refuses_settings_it_cannot_keep() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("installed");
        let new = dir.path().join("new");
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        let conf_path = installed.join("theme.conf.user");

        std::fs::write(dir.path().join("real-conf"), b"[General]\n").unwrap();
        std::os::unix::fs::symlink("../real-conf", &conf_path).unwrap();
        let refusal = keep_sddm_settings(&new, &installed).unwrap_err();
        assert_eq!(refusal.kind, FailureKind::Install);
        assert_eq!(
            refusal.message,
            format!(
                "could not keep the login screen settings: {conf_path:?} is not a regular file"
            )
        );
        assert_eq!(relative_files(&new), Vec::<String>::new());
        std::fs::remove_file(&conf_path).unwrap();

        mkfifo(&conf_path);
        let refusal = keep_sddm_settings(&new, &installed).unwrap_err();
        assert_eq!(
            refusal.message,
            format!(
                "could not keep the login screen settings: {conf_path:?} is not a regular file"
            )
        );
        std::fs::remove_file(&conf_path).unwrap();
        assert_eq!(relative_files(&new), Vec::<String>::new());

        if !nix::unistd::Uid::effective().is_root() {
            use std::os::unix::fs::PermissionsExt as _;

            std::fs::write(&conf_path, b"[General]\n").unwrap();
            std::fs::set_permissions(&conf_path, std::fs::Permissions::from_mode(0o000)).unwrap();
            let refusal = keep_sddm_settings(&new, &installed).unwrap_err();
            assert!(
                refusal.message.starts_with(&format!(
                    "could not keep the login screen settings: {conf_path:?}: "
                )),
                "{}",
                refusal.message
            );
            assert!(
                refusal.message.contains("Permission denied"),
                "{}",
                refusal.message
            );
            std::fs::set_permissions(&conf_path, std::fs::Permissions::from_mode(0o644)).unwrap();

            std::fs::write(&conf_path, b"[General]\nbackground=mine.png\n").unwrap();
            let picture = installed.join("mine.png");
            std::fs::write(&picture, b"picture").unwrap();
            std::fs::set_permissions(&picture, std::fs::Permissions::from_mode(0o000)).unwrap();
            let refusal = keep_sddm_settings(&new, &installed).unwrap_err();
            assert!(
                refusal.message.starts_with(&format!(
                    "could not keep the login screen settings: {picture:?}: "
                )),
                "{}",
                refusal.message
            );
            assert!(
                refusal.message.contains("Permission denied"),
                "{}",
                refusal.message
            );
            assert_eq!(relative_files(&new), Vec::<String>::new());
        }
    }

    /// Resolving an SDDM archive builds the new theme tree with its kept
    /// settings and its section's new `Version` already in it, leaves a
    /// `metadata.json` beside it untouched, and a settings refusal leaves that
    /// tree as the package shipped it.
    #[test]
    fn resolve_direct_source_keeps_sddm_settings_and_version_in_the_returned_tree() {
        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("installed");
        std::fs::create_dir_all(&installed).unwrap();
        let conf = b"[General]\nbackground=mine.png\n";
        std::fs::write(installed.join("theme.conf.user"), conf).unwrap();
        std::fs::write(installed.join("mine.png"), b"mine-png").unwrap();
        let extract = dir.path().join("extract");
        let package = extract.join("ThemeA");
        write_sddm_desktop(&package, "[SddmGreeterTheme]\nName=ThemeA\nVersion=0.1\n");
        std::fs::write(package.join("theme.conf.user"), b"package-conf").unwrap();
        std::fs::write(package.join("default.jpg"), b"default-jpg").unwrap();
        let package_json = r#"{"KPlugin":{"Name":"Json","Version":"0.1"}}"#;
        std::fs::write(package.join("metadata.json"), package_json).unwrap();
        let component = theme_component(&installed, "ThemeA", ComponentType::SddmTheme);

        let resolved = resolve_direct_source(&extract, &component, "2.0").unwrap();
        keep_login_settings(&resolved, &component).unwrap();
        let DirectSource::ThemeDir { source, .. } = resolved else {
            panic!("an SDDM theme did not resolve to a theme directory");
        };

        assert_eq!(source, package);
        assert_eq!(std::fs::read(source.join("theme.conf.user")).unwrap(), conf);
        assert_eq!(std::fs::read(source.join("mine.png")).unwrap(), b"mine-png");
        assert_eq!(
            std::fs::read(source.join("default.jpg")).unwrap(),
            b"default-jpg"
        );
        assert_eq!(
            std::fs::read_to_string(source.join("metadata.desktop")).unwrap(),
            "[SddmGreeterTheme]\nName=ThemeA\nVersion=2.0\n"
        );
        assert_eq!(
            std::fs::read_to_string(source.join("metadata.json")).unwrap(),
            package_json
        );

        let bad_installed = dir.path().join("bad-installed");
        std::fs::create_dir_all(&bad_installed).unwrap();
        write_sddm_desktop(
            &bad_installed,
            "[SddmGreeterTheme]\nName=ThemeA\nVersion=0.1\n",
        );
        std::os::unix::fs::symlink("../real-conf", bad_installed.join("theme.conf.user")).unwrap();
        let extract_bad = dir.path().join("extract-bad");
        let package_bad = extract_bad.join("ThemeA");
        write_sddm_desktop(
            &package_bad,
            "[SddmGreeterTheme]\nName=ThemeA\nVersion=0.1\n",
        );
        std::fs::write(package_bad.join("theme.conf.user"), b"package-conf").unwrap();
        let bad_component = theme_component(&bad_installed, "ThemeA", ComponentType::SddmTheme);

        let resolved = resolve_direct_source(&extract_bad, &bad_component, "2.0").unwrap();
        let refusal = keep_login_settings(&resolved, &bad_component).unwrap_err();

        assert!(
            refusal
                .message
                .starts_with("could not keep the login screen settings: "),
            "{}",
            refusal.message
        );
        assert_eq!(
            std::fs::read(package_bad.join("theme.conf.user")).unwrap(),
            b"package-conf"
        );
        assert_eq!(
            std::fs::read_to_string(package_bad.join("metadata.desktop")).unwrap(),
            "[SddmGreeterTheme]\nName=ThemeA\nVersion=2.0\n"
        );
    }

    /// Kept login settings in a `--system` theme folder get the system
    /// permissions like the rest of the unpacked tree, so a theme folder and
    /// the settings written into it under a strict umask are readable by
    /// everybody and writable by root alone.
    #[test]
    fn keep_login_settings_gives_a_system_theme_folder_install_permissions() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let installed = dir.path().join("installed");
        std::fs::create_dir_all(&installed).unwrap();
        let conf = b"[General]\nbackground=mine.png\n";
        std::fs::write(installed.join("theme.conf.user"), conf).unwrap();
        std::fs::write(installed.join("mine.png"), b"mine-png").unwrap();
        let new = dir.path().join("new");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("pkg.txt"), b"pkg").unwrap();
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(new.join("pkg.txt"), std::fs::Permissions::from_mode(0o600))
            .unwrap();
        let mut component = theme_component(&installed, "ThemeA", ComponentType::SddmTheme);
        component.is_system = true;
        let source = DirectSource::ThemeDir {
            source: new.clone(),
            component_type: ComponentType::SddmTheme,
        };

        keep_login_settings(&source, &component).unwrap();

        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        assert_eq!(mode(&new), 0o755);
        assert_eq!(mode(&new.join("pkg.txt")), 0o644);
        assert_eq!(mode(&new.join("theme.conf.user")), 0o644);
        assert_eq!(mode(&new.join("mine.png")), 0o644);
    }

    /// An interrupted SDDM theme whose folder is missing or holds no section
    /// is named by its swapped-out tree's section `Name` without a warning of
    /// its own; every other component type keeps the folder name the record
    /// carries, and a theme with no metadata falls back to its folder name.
    #[test]
    fn an_interrupted_sddm_theme_is_named_from_its_section_name() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("FolderX");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("metadata.desktop"), "").unwrap();
        let old = dir.path().join(".FolderX.plasmoid-updater-old");
        write_sddm_desktop(
            &old,
            "[SddmGreeterTheme]\nName=Section Name \r\nVersion=0.1\n",
        );
        std::fs::write(
            old.join("metadata.json"),
            r#"{"KPlugin":{"Name":"Json Name"}}"#,
        )
        .unwrap();
        let mut name = String::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            name = interrupted_component_name_for(&dest, ComponentType::SddmTheme);
        });
        assert_eq!(name, "Section Name");
        assert!(lines.is_empty(), "{lines:?}");
        assert_eq!(
            stranded_display_name(&old, "folder", ComponentType::SddmTheme),
            "Section Name"
        );
        assert_eq!(
            component_type_for_dir(&ComponentType::SddmTheme.system_path()),
            ComponentType::SddmTheme
        );

        let no_metadata = dir.path().join("FolderZ");
        let bare_old = dir.path().join(".FolderZ.plasmoid-updater-old");
        std::fs::create_dir_all(&bare_old).unwrap();
        assert_eq!(
            interrupted_component_name_for(&no_metadata, ComponentType::SddmTheme),
            "FolderZ"
        );
        assert_eq!(
            stranded_display_name(&bare_old, "FolderZ", ComponentType::SddmTheme),
            "FolderZ"
        );
        let broken = dir.path().join("Broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("metadata.desktop"), "[SddmGreeterTheme]\n").unwrap();
        let mut stranded = String::new();
        let lines = crate::testutil::logs::captured_logs_while(|| {
            stranded = stranded_display_name(&broken, "Broken", ComponentType::SddmTheme);
        });
        assert_eq!(stranded, "Broken");
        assert!(lines.is_empty(), "{lines:?}");

        let widget_missing = dir.path().join("FolderY");
        let widget_old = dir.path().join(".FolderY.plasmoid-updater-old");
        write_sddm_desktop(&widget_old, "[Desktop Entry]\nName=Widget Name\n");
        assert_eq!(
            interrupted_component_name_for(&widget_missing, ComponentType::PlasmaWidget),
            "FolderY"
        );
    }

    /// A hard-linked picture that others cannot read is not kept, while a
    /// hard-linked one they can read is; a plain private file is kept as the
    /// installed picture the user chose.
    #[test]
    fn a_hard_linked_private_picture_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (installed, new) = (dir.path().join("installed"), dir.path().join("new"));
        std::fs::create_dir_all(&installed).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(
            installed.join("theme.conf.user"),
            "[General]\nbackground=mine.png\n",
        )
        .unwrap();
        let secret = dir.path().join("secret");
        std::fs::write(&secret, b"SECRET").unwrap();
        std::fs::hard_link(&secret, installed.join("mine.png")).unwrap();
        keep_sddm_settings(&new, &installed).unwrap();
        assert!(new.join("mine.png").exists(), "a readable one is kept");
        std::fs::remove_file(new.join("mine.png")).unwrap();
        std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        keep_sddm_settings(&new, &installed).unwrap();
        assert!(!new.join("mine.png").exists());
        std::fs::remove_file(&secret).unwrap();
        keep_sddm_settings(&new, &installed).unwrap();
        assert!(
            new.join("mine.png").exists(),
            "a private one with one link is kept"
        );
    }

    /// A store version that does not read back from the new folder's section
    /// (one with a line break, a file it pushes over the metadata cap) is
    /// refused while the installed theme is still in place; a plain one passes.
    #[test]
    fn a_version_that_does_not_read_back_is_refused_before_the_swap() {
        let head = "[SddmGreeterTheme]\nName=T\n#";
        let cap = usize::try_from(MAX_METADATA_BYTES).unwrap();
        let full = format!("{head}{}\n", "x".repeat(cap - head.len() - 1));
        for (body, version, refused) in [
            ("[SddmGreeterTheme]\nName=T\n", "2.0", false),
            ("[SddmGreeterTheme]\nName=T\n", "2.0\nName=Injected", true),
            (full.as_str(), "2.0", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let installed = dir.path().join("installed");
            write_sddm_desktop(&installed, "[SddmGreeterTheme]\nName=T\nVersion=0.1\n");
            write_sddm_desktop(&dir.path().join("extract/T"), body);
            let component = theme_component(&installed, "T", ComponentType::SddmTheme);
            let resolved = resolve_direct_source(&dir.path().join("extract"), &component, version);
            assert_eq!(
                resolved.err().map(|refusal| refusal.message),
                refused.then(|| "no valid SDDM Theme structure found in archive".to_string()),
                "{version:?}"
            );
        }
    }

    /// A global `kpackagetool6` runs under umask 022 on both the direct route
    /// and the sudo route, whatever the umask of the run or of sudo is, with
    /// every argument crossed as its own positional parameter, and the shell
    /// leaves no process behind: the child is the tool in its own process
    /// group, and a timeout kills it through that group.
    #[test]
    fn a_global_kpackagetool_runs_under_umask_022_and_leaves_no_shell_behind() {
        use std::os::unix::fs::PermissionsExt as _;
        use std::os::unix::process::CommandExt as _;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = bin.join("kpackagetool6");
        write_script(
            &fake,
            "#!/bin/sh\n\
             if [ -n \"$PU_TEST_KPACKAGETOOL_SLEEP\" ]; then echo $$ > \"$PU_TEST_TOOL_PID\"; exec sleep 30; fi\n\
             umask > \"$PU_TEST_TOOL_UMASK\"\n\
             echo $$ > \"$PU_TEST_TOOL_PID\"\n\
             awk '{print $5}' \"/proc/$$/stat\" > \"$PU_TEST_TOOL_PGID\"\n\
             printf '%s\\n' \"$@\" > \"$PU_TEST_TOOL_ARGS\"\n\
             mkdir -p \"$PU_TEST_TOOL_OUT/dir\"\n\
             printf x > \"$PU_TEST_TOOL_OUT/src\"\n\
             chmod 666 \"$PU_TEST_TOOL_OUT/src\"\n\
             cp \"$PU_TEST_TOOL_OUT/src\" \"$PU_TEST_TOOL_OUT/file\"\n\
             exit 7\n",
        );
        let fake_sudo = bin.join("sudo");
        write_script(
            &fake_sudo,
            "#!/bin/sh\numask 077\nif [ \"$1\" = -n ]; then shift; fi\n\
             printf '%s\\n' \"$*\" >> \"$PU_TEST_SUDO_LOG\"\nexec \"$@\"\n",
        );
        let path = OsString::from(format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ));
        let package = "dir with space;echo pwned";
        let out = root.join("out");
        let umask_file = root.join("umask");
        let pid_file = root.join("pid");
        let pgid_file = root.join("pgid");
        let args_file = root.join("args");
        let sudo_log = root.join("sudo.log");
        let with_env = |cmd: &mut std::process::Command| {
            cmd.env("PATH", &path)
                .env("PU_TEST_TOOL_OUT", &out)
                .env("PU_TEST_TOOL_UMASK", &umask_file)
                .env("PU_TEST_TOOL_PID", &pid_file)
                .env("PU_TEST_TOOL_PGID", &pgid_file)
                .env("PU_TEST_TOOL_ARGS", &args_file)
                .env("PU_TEST_SUDO_LOG", &sudo_log);
        };
        let mode = |path: &Path| {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        };
        let expected_args: Vec<&str> = vec!["-t", "Plasma/Theme", "--global", "-u", package];

        let direct = privilege::umask_022_command(
            "kpackagetool6",
            &[
                OsStr::new("-t"),
                OsStr::new("Plasma/Theme"),
                OsStr::new("--global"),
                OsStr::new("-u"),
                OsStr::new(package),
            ],
            false,
        );
        let mut outer = std::process::Command::new("sh");
        outer
            .args(["-c", "umask 077; exec \"$@\"", "sh"])
            .arg(direct.get_program())
            .args(direct.get_args());
        with_env(&mut outer);
        let mut child = outer.process_group(0).spawn().unwrap();
        let direct_pid = child.id().to_string();
        let status = child.wait().unwrap();
        assert_eq!(status.code(), Some(7), "the direct tool's exit status");
        assert_eq!(std::fs::read_to_string(&umask_file).unwrap().trim(), "0022");
        assert_eq!(
            std::fs::read_to_string(&pid_file).unwrap().trim(),
            direct_pid,
            "the shell stayed between the child and the tool"
        );
        assert_eq!(
            std::fs::read_to_string(&pgid_file).unwrap().trim(),
            direct_pid
        );
        assert_eq!(
            std::fs::read_to_string(&args_file)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            expected_args
        );
        assert_eq!(mode(&out.join("dir")), 0o755);
        assert_eq!(mode(&out.join("file")), 0o644);

        if !privilege::is_root() {
            let (mut cmd, route) = kpackagetool_cmd("Plasma/Theme", true);
            assert_eq!(route, Route::Elevated);
            cmd.arg("-u").arg(package);
            with_env(&mut cmd);
            let mut child = cmd.process_group(0).spawn().unwrap();
            let sudo_pid = child.id().to_string();
            let status = child.wait().unwrap();
            assert_eq!(status.code(), Some(7), "the elevated tool's exit status");
            assert_eq!(std::fs::read_to_string(&umask_file).unwrap().trim(), "0022");
            assert_eq!(
                std::fs::read_to_string(&pid_file).unwrap().trim(),
                sudo_pid,
                "the elevated shell stayed between sudo and the tool"
            );
            assert_eq!(
                std::fs::read_to_string(&pgid_file).unwrap().trim(),
                sudo_pid
            );
            assert_eq!(
                std::fs::read_to_string(&args_file)
                    .unwrap()
                    .lines()
                    .collect::<Vec<_>>(),
                expected_args
            );
            assert_eq!(mode(&out.join("dir")), 0o755);
            assert_eq!(mode(&out.join("file")), 0o644);
            let log = std::fs::read_to_string(&sudo_log).unwrap();
            assert!(
                log.lines().any(|line| line.starts_with("sh -c umask 022;")
                    && line.contains(" env LC_ALL=C LANGUAGE=C kpackagetool6 ")),
                "the elevated call did not run the tool under umask 022: {log}"
            );
        }

        // A timeout kills the exec'd tool through the child's process group
        // on both routes, so the Route verdict reads it as gone.
        let mut direct_timeout = privilege::umask_022_command(
            "kpackagetool6",
            &[
                OsStr::new("-t"),
                OsStr::new("Plasma/Theme"),
                OsStr::new("--global"),
            ],
            false,
        );
        with_env(&mut direct_timeout);
        direct_timeout.env("PU_TEST_KPACKAGETOOL_SLEEP", "1");
        let failure = run_with_timeout(
            &mut direct_timeout,
            Route::Direct,
            Duration::from_millis(100),
            "kpackagetool6",
        )
        .unwrap_err();
        assert_eq!(failure.message, "kpackagetool6 timed out after 0 s");
        assert!(
            !failure.process_may_still_run,
            "a direct tool that exited on the group's SIGTERM was not read as gone"
        );
        assert!(
            !process_running(recorded_pid(&pid_file)),
            "the timed-out direct tool outlived the kill"
        );
        if !privilege::is_root() {
            let (mut elevated_timeout, route) = kpackagetool_cmd("Plasma/Theme", true);
            with_env(&mut elevated_timeout);
            elevated_timeout.env("PU_TEST_KPACKAGETOOL_SLEEP", "1");
            let failure = run_with_timeout(
                &mut elevated_timeout,
                route,
                Duration::from_millis(100),
                "kpackagetool6",
            )
            .unwrap_err();
            assert_eq!(failure.message, "kpackagetool6 timed out after 0 s");
            assert!(
                !failure.process_may_still_run,
                "an elevated tool that exited on the relayed SIGTERM was not read as gone"
            );
            assert!(
                !process_running(recorded_pid(&pid_file)),
                "the timed-out elevated tool outlived the kill"
            );
        }
    }
}
