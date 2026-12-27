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
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
};

use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};

use super::ComponentFailure;
use crate::installer::privilege;
use crate::{
    FailureKind,
    paths::Trust,
    types::{ComponentType, InstalledComponent},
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

/// The first read failure among a package's regular metadata files, so a
/// refusal names the file this module could not read rather than claiming the
/// package records no id.
fn unreadable_metadata(package_dir: &Path) -> Option<ComponentFailure> {
    ["metadata.json", "metadata.desktop"]
        .into_iter()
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

    remove_dead_copy(&temp_old, "install");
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
            stranded.push((stranded_display_name(&old, &component), dest));
        }
    }
    stranded
}

/// A stranded tree's display name from its metadata, or its directory name when
/// the metadata is unreadable.
fn stranded_display_name(tree: &Path, directory_name: &str) -> String {
    crate::checker::read_metadata(tree)
        .and_then(|metadata| metadata.name().map(str::to_string))
        .unwrap_or_else(|| directory_name.to_string())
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
        remove_dead_copy(&temp_old, target);
        remove_dead_copy(&temp_new, target);
        return Ok(());
    }
    if new_present && old_present {
        privilege::rename(&temp_new, dest)?;
        remove_dead_copy(&temp_old, target);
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

fn install_failure(message: impl Into<String>) -> ComponentFailure {
    ComponentFailure::new(FailureKind::Install, message)
}

// --- Plugin ID Resolution ---

/// The non-empty plugin id a package records, from `metadata.json`
/// `KPlugin.Id` when it carries one and from `metadata.desktop`
/// `X-KDE-PluginInfo-Name` otherwise.
///
/// Only a regular metadata file is read, and a `KPlugin` that is not an object
/// carries no id: either way the answer falls through to the next source.
pub(super) fn plugin_id(package_dir: &Path) -> Option<String> {
    json_plugin_id(package_dir).or_else(|| desktop_plugin_id(package_dir))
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
    let Some(installed_id) = plugin_id(&component.path) else {
        return Ok(());
    };
    let package_dir = find_package_dir(extract_dir);
    match package_dir.as_deref().and_then(plugin_id) {
        Some(package_id) if package_id == installed_id => Ok(()),
        Some(package_id) => Err(install_failure(format!(
            "store entry is a different widget: installed {installed_id:?}, package {package_id:?}"
        ))),
        None => Err(package_dir
            .as_deref()
            .and_then(unreadable_metadata)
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
/// `env`, which `sudo` passes on to the tool.
fn kpackagetool_cmd(kpackage_type: &str, global: bool) -> (std::process::Command, Route) {
    let (mut cmd, route) = if global && !privilege::is_root() {
        let mut cmd = privilege::sudo_command("env");
        cmd.args(["LC_ALL=C", "LANGUAGE=C", "kpackagetool6"]);
        (cmd, Route::Elevated)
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
        return Err(unreadable_metadata(&package_dir).unwrap_or_else(|| {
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
        ComponentType::SddmTheme => {
            is_regular_file(&dir.join("theme.conf")) || is_regular_file(&dir.join("Main.qml"))
        }
        ComponentType::KWinSwitcher => {
            is_regular_file(&dir.join("metadata.json")) || is_directory(&dir.join("contents"))
        }
        ComponentType::PlasmaWidget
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

/// Locates the theme directory an icon or cursor theme's archive installs.
///
/// A multi-variant pack ships several theme dirs in one archive; the variant
/// named like the component is the one it owns. With no same-named variant, a
/// single-theme archive still installs as before, and several variants none of
/// which match is an error rather than a guess.
fn locate_index_theme_dir(
    extract_dir: &Path,
    directory_name: &str,
) -> Result<PathBuf, ComponentFailure> {
    let themes = find_index_theme_dirs(extract_dir);
    if themes.is_empty() {
        return Err(install_failure("no theme (index.theme) found in archive"));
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
/// then, so a package its fallback installs is never refused up front.
pub(super) fn resolve_direct_source(
    extract_dir: &Path,
    component: &InstalledComponent,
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
        | ComponentType::SplashScreen
        | ComponentType::SddmTheme => {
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
}
