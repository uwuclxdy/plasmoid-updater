// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fs,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
};

use super::{ComponentFailure, InstallSlotGuard, record::Spared};
use crate::{FailureKind, installer::privilege, types::InstalledComponent};

const MAX_BACKUPS_PER_TYPE: usize = 5;

/// The mode every root-owned system backup directory is created with: root
/// owns it and only root writes it, while the invoking user keeps search
/// permission so a restore can tell a file backup from a directory one.
const SYSTEM_BACKUP_DIR_MODE: u32 = 0o755;

/// One backup this run made, so retention can leave it alone and a second
/// backup of the same component name moves to its own timestamp even where a
/// stat cannot see the first.
struct BackupRecord {
    timestamp_dir: PathBuf,
    type_subdir: &'static str,
    directory_name: String,
    /// A `--system` backup: written and pruned through sudo, under the
    /// root-owned base.
    system: bool,
}

/// The timestamp directories one run's backups land in, so retention can leave
/// every one of them alone.
#[derive(Default)]
pub(crate) struct BackupLedger {
    created: std::sync::Mutex<Vec<BackupRecord>>,
}

impl BackupLedger {
    fn record(
        &self,
        timestamp_dir: &Path,
        type_subdir: &'static str,
        directory_name: &str,
        system: bool,
    ) {
        let mut created = self
            .created
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        created.push(BackupRecord {
            timestamp_dir: timestamp_dir.to_path_buf(),
            type_subdir,
            directory_name: directory_name.to_string(),
            system,
        });
    }

    /// Whether this run already put a backup at
    /// `<timestamp_dir>/<type_subdir>/<directory_name>`.
    fn used(&self, timestamp_dir: &Path, type_subdir: &str, directory_name: &str) -> bool {
        self.created
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .any(|record| {
                record.timestamp_dir == timestamp_dir
                    && record.type_subdir == type_subdir
                    && record.directory_name == directory_name
            })
    }
}

/// Keeps the newest [`MAX_BACKUPS_PER_TYPE`] backups of every component type
/// this run backed up, never taking away one this run made or one an open
/// install record may name (`spared`).
///
/// Called once the run's installs have all finished: pruning inside one
/// component's backup could take away a backup a still-running component of the
/// same type will need for its restore.
pub(crate) fn prune_backups(ledger: &BackupLedger, spared: &Spared) {
    let created = {
        let mut guard = ledger
            .created
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *guard)
    };
    if created.is_empty() {
        return;
    }
    // One run can write both bases; each one is listed and pruned the way its
    // backups were written.
    let mut by_base: BTreeMap<(PathBuf, bool), Vec<BackupRecord>> = BTreeMap::new();
    for record in created {
        if let Some(base) = record.timestamp_dir.parent() {
            by_base
                .entry((base.to_path_buf(), record.system))
                .or_default()
                .push(record);
        }
    }
    for ((base, system), records) in by_base {
        prune_backups_in(&base, &records, system, MAX_BACKUPS_PER_TYPE, spared);
    }
}

fn prune_backups_in(
    base: &Path,
    created: &[BackupRecord],
    system: bool,
    max_keep: usize,
    spared: &Spared,
) {
    let types: BTreeSet<&str> = created.iter().map(|record| record.type_subdir).collect();
    let skip: Vec<PathBuf> = created
        .iter()
        .map(|record| record.timestamp_dir.clone())
        .collect();
    for type_subdir in types {
        cleanup_old_backups_in(base, type_subdir, max_keep, &skip, system, spared);
    }
}

/// The base backup directory for user-mode backups.
pub(super) fn user_backup_base_dir() -> PathBuf {
    crate::paths::cache_home().join("plasmoid-updater/backups")
}

/// The base backup directory for `--system` backups: root-owned, reached only
/// through sudo.
pub(crate) fn system_backup_base_dir() -> PathBuf {
    PathBuf::from("/var/lib/plasmoid-updater/backups")
}

fn backup_base_dir_for(component: &InstalledComponent, system_base: &Path) -> PathBuf {
    if component.is_system {
        system_base.to_path_buf()
    } else {
        user_backup_base_dir()
    }
}

/// The backup directory name for a local wall time.
fn backup_name(at: jiff::civil::DateTime) -> String {
    at.strftime(BACKUP_TIMESTAMP_FORMAT).to_string()
}

/// The backup name for `base/<type>/<directory_name>` at `now`: `now` itself
/// when nothing is at that path and this run has not used it, else the next
/// whole second whose path is free. A place this run used counts as taken
/// whatever the stat says, so a `--system` backup the user cannot look at
/// still keeps two same-named backups apart. The name keeps the
/// [`BACKUP_TIMESTAMP_FORMAT`] spelling and the
/// `<base>/<timestamp>/<type>/<folder name>` layout retention and `record.rs`
/// `judge` read, so two components of one type and one folder name installed
/// within one second each keep a whole backup of their own.
fn free_backup_time(
    base: &Path,
    type_dir: &str,
    directory_name: &str,
    now: jiff::civil::DateTime,
    used: &BackupLedger,
) -> jiff::civil::DateTime {
    let mut at = now;
    loop {
        let timestamp_dir = base.join(backup_name(at));
        let candidate = timestamp_dir.join(type_dir).join(directory_name);
        let taken = used.used(&timestamp_dir, type_dir, directory_name)
            || fs::symlink_metadata(&candidate).is_ok();
        if !taken {
            return at;
        }
        at = match at.checked_add(std::time::Duration::from_secs(1)) {
            Ok(next) => next,
            Err(_) => return at,
        };
    }
}

/// The wall time a backup directory's name encodes, or `None` for a name the
/// program would not write for that wall time. A name is a backup's only when
/// it is the exact spelling [`backup_name`] gives it: a parseable variant of
/// the name a person or another tool made is never counted and never removed.
pub(super) fn backup_time(name: &str) -> Option<jiff::civil::DateTime> {
    let at = jiff::civil::DateTime::strptime(BACKUP_TIMESTAMP_FORMAT, name).ok()?;
    (backup_name(at) == name).then_some(at)
}

/// Creates a backup of the component before updating, recording the timestamp
/// directory it lands in so this run's retention leaves it alone.
/// Returns the path to the backup, or `None` if the component path
/// does not exist on disk (nothing to back up).
pub(crate) fn backup_component(
    component: &InstalledComponent,
    backups: &BackupLedger,
    _slot: &InstallSlotGuard<'_>,
) -> Result<Option<PathBuf>, ComponentFailure> {
    backup_component_at(
        component,
        &system_backup_base_dir(),
        backups,
        crate::paths::is_trusted_system_path,
    )
}

/// Seam: `system_base` names the root system backups land under and `trusted`
/// the run's system-path check, so a test can inject a tempdir root and a
/// trust verdict the real check would never give it.
fn backup_component_at(
    component: &InstalledComponent,
    system_base: &Path,
    backups: &BackupLedger,
    trusted: impl Fn(&Path) -> bool,
) -> Result<Option<PathBuf>, ComponentFailure> {
    let base = backup_base_dir_for(component, system_base);
    if component.is_system {
        ensure_system_backup_base(&base, trusted)?;
    }
    backup_component_in(&base, component, backups)
}

/// Creates the root-owned system backups base with its own mode, then checks
/// the base this run is about to write into: a path that is not, or does not
/// sit under, a root-owned directory only root can write is refused by name,
/// so a swapped base can never receive a backup.
fn ensure_system_backup_base(
    base: &Path,
    trusted: impl Fn(&Path) -> bool,
) -> Result<(), ComponentFailure> {
    // Every level that already exists is checked before root creates anything
    // under it: search permission first, then trust. A base or ancestor the
    // invoking user cannot search (a root-owned 0700/0750 an older run or an
    // admin left) is refused by name with its fix, never created over and never
    // left to fail the restore later; a swapped or symlinked ancestor is
    // refused rather than followed.
    if let Some(level) = unsearchable_level(base) {
        return Err(unsearchable_failure(base, level));
    }
    if base.try_exists().unwrap_or(false) {
        if trusted(base) {
            return Ok(());
        }
        return Err(untrusted_base_failure(base));
    }
    // A missing base under an existing ancestor: the ancestor is checked before
    // root's mkdir, so a symlinked or foreign ancestor is refused rather than
    // followed.
    if let Some(level) = base.ancestors().find(|level| level.exists())
        && !trusted(level)
    {
        return Err(untrusted_base_failure(base));
    }
    privilege::create_dir_all_as_root(base, SYSTEM_BACKUP_DIR_MODE)?;
    if trusted(base) {
        return Ok(());
    }
    Err(untrusted_base_failure(base))
}

/// The shallowest existing directory on the chain up to `base` the invoking
/// user cannot search, if any. A root-owned 0700/0750 level passes the trust check
/// (which refuses group and other WRITE only) yet the invoking user still
/// cannot search it, and the user-side restore probe would read a file backup
/// as a directory. Walked shallowest first, so the first level found is the one
/// `sudo chmod 755` must fix. A level the user owns and can search (a 0700 one
/// they made themselves) is not refused: the search check answers for the
/// invoking user, not only the mode bits.
fn unsearchable_level(base: &Path) -> Option<&Path> {
    use nix::unistd::AccessFlags;

    let mut levels: Vec<&Path> = base
        .ancestors()
        .filter(|level| level.parent().is_some())
        .collect();
    levels.reverse();
    levels.into_iter().find(|&level| {
        nix::unistd::access(level, AccessFlags::X_OK) == Err(nix::errno::Errno::EACCES)
    })
}

/// The refusal for a system backup path level the invoking user cannot search,
/// naming the level and, when [`shell_quote`] can spell it, the fix to paste.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the backup base is quoted as data: Display prints a newline in it raw"
)]
fn unsearchable_failure(base: &Path, level: &Path) -> ComponentFailure {
    let refusal = format!(
        "refusing to write a system backup into {base:?}: {level:?} is not searchable by this user"
    );
    ComponentFailure::new(
        FailureKind::Install,
        match shell_quote(level) {
            Some(quoted) => format!("{refusal}: sudo chmod 755 {quoted}"),
            None => refusal,
        },
    )
}

/// The refusal for a system backups base the trust check did not accept.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the backup base is quoted as data: Display prints a newline in it raw"
)]
fn untrusted_base_failure(base: &Path) -> ComponentFailure {
    ComponentFailure::new(
        FailureKind::Install,
        format!(
            "refusing to write a system backup into {base:?}: it, or a directory above it, is a symlink, not owned by root, or writable by group or others"
        ),
    )
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the component path is store-controlled: Display prints a newline in it raw"
)]
fn backup_component_in(
    base: &Path,
    component: &InstalledComponent,
    backups: &BackupLedger,
) -> Result<Option<PathBuf>, ComponentFailure> {
    match component.path.try_exists() {
        Ok(true) => {}
        Ok(false) => {
            log::debug!(
                target: "backup",
                "nothing to back up for {:?}: {:?}",
                component.name,
                component.path,
            );
            return Ok(None);
        }
        // An unreadable path is not an absent one: backing up nothing here
        // would let the update overwrite a component no restore can bring back.
        Err(e) => {
            return Err(ComponentFailure::io(
                FailureKind::Install,
                &component.path,
                e,
            ));
        }
    }

    let system = component.is_system;
    let type_dir = component.component_type.backup_subdir();
    let now = jiff::ZonedDateTime::now().datetime();
    let timestamp = backup_name(free_backup_time(
        base,
        type_dir,
        &component.directory_name,
        now,
        backups,
    ));
    let timestamp_dir = base.join(&timestamp);

    // handle single files (e.g., color schemes, static wallpapers)
    if component.path.is_file() {
        let backup_dir = timestamp_dir.join(type_dir);
        create_backup_dir(&backup_dir, system)?;

        let backup_path = backup_dir.join(&component.directory_name);
        if let Err(e) = copy_backup_file(&component.path, &backup_path, system) {
            // A failed copy may leave a partial file; a removal that fails
            // leaves a file a restore could pick up, so it cannot be dropped.
            match remove_backup_file(&backup_path, system) {
                Ok(()) => {}
                Err(remove_error) if remove_error.kind() == std::io::ErrorKind::NotFound => {}
                Err(remove_error) => log::warn!(
                    target: "backup",
                    "failed to remove partial backup {backup_path:?}: {remove_error}"
                ),
            }
            remove_empty_backup_dirs(&backup_path, system);
            return Err(e);
        }
        backups.record(&timestamp_dir, type_dir, &component.directory_name, system);

        return Ok(Some(backup_path));
    }

    let backup_path = timestamp_dir.join(type_dir).join(&component.directory_name);

    create_backup_dir(&backup_path, system)?;

    if let Err(e) = copy_backup_dir(&component.path, &backup_path, system) {
        remove_partial_backup(&backup_path, system);
        return Err(e);
    }
    backups.record(&timestamp_dir, type_dir, &component.directory_name, system);

    Ok(Some(backup_path))
}

/// Creates a backup directory. A refusal on a user-mode directory names the
/// chown fix; a `--system` directory is created through sudo.
fn create_backup_dir(path: &Path, system: bool) -> Result<(), ComponentFailure> {
    if system {
        privilege::create_dir_all_as_root(path, SYSTEM_BACKUP_DIR_MODE)
    } else {
        std::fs::create_dir_all(path).map_err(|e| backup_io_failure(path, e))
    }
}

/// The failure a user-mode backup step reports. Only a permission refusal of
/// the backups directory names the chown fix; every other failure (a full
/// disk, a bad path) keeps the operating system's own message.
fn backup_io_failure(path: &Path, source: std::io::Error) -> ComponentFailure {
    if source.kind() == std::io::ErrorKind::PermissionDenied {
        not_writable_failure(path, Some(&source))
    } else {
        ComponentFailure::io(FailureKind::Install, path, source)
    }
}

fn copy_backup_file(src: &Path, dst: &Path, system: bool) -> Result<(), ComponentFailure> {
    if system {
        privilege::copy_file_as_root(src, dst)
    } else {
        std::fs::copy(src, dst).map_err(|e| match dst.parent() {
            // A same-second retry writes into a directory an earlier run left
            // root-owned: the directory names the fix, the bare OS error would
            // not distinguish it from an unreadable component.
            Some(dir)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    && !super::lock::writable_by_current_ids(dir) =>
            {
                not_writable_failure(dir, Some(&e))
            }
            _ => ComponentFailure::io(FailureKind::Install, src, e),
        })?;
        Ok(())
    }
}

fn copy_backup_dir(src: &Path, dst: &Path, system: bool) -> Result<(), ComponentFailure> {
    if system {
        privilege::copy_dir_as_root(src, dst)
    } else {
        copy_dir_recursive(src, dst).map_err(|failure| {
            // The hint fires only on a permission refusal of the destination
            // directory, and keeps the operating system's error, the way the
            // single-file copy does. A disk-full or unreadable source refusal
            // keeps its own message.
            match &failure.source {
                Some(e)
                    if e.kind() == std::io::ErrorKind::PermissionDenied
                        && !super::lock::writable_by_current_ids(dst) =>
                {
                    not_writable_failure(dst, failure.source.as_ref())
                }
                _ => failure,
            }
        })
    }
}

/// The chown fix a user-mode backup step reports when the backups directory
/// itself refused the write, with the operating system's own error when one
/// names a different cause.
fn not_writable_failure(dir: &Path, source: Option<&std::io::Error>) -> ComponentFailure {
    let cache_dir = crate::paths::cache_home().join("plasmoid-updater");
    ComponentFailure::new(FailureKind::Install, chown_hint(dir, source, &cache_dir))
}

/// The full chown-hint message: the directory that refused the write, the
/// operating system's own error when one names a different cause, and, when
/// [`shell_quote`] can spell the path, the command to paste.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the cache path is quoted as data: Display prints a newline in it raw"
)]
fn chown_hint(dir: &Path, source: Option<&std::io::Error>, cache_dir: &Path) -> String {
    let reason = source.map_or_else(String::new, |e| format!(": {e}"));
    let hint = format!("{dir:?}{reason}; {cache_dir:?} is not writable by this user");
    match shell_quote(cache_dir) {
        Some(quoted) => format!("{hint}: sudo chown -R \"$USER\": {quoted}"),
        None => hint,
    }
}

/// Single-quotes `path` for the shell command a hint asks the user to paste: a
/// `'` becomes `'\''`, so a path holding a space or a quote survives.
///
/// `None` for a path the command cannot carry: one that is not UTF-8, which no
/// `String` holds unaltered, so the command would run against a different
/// directory, and one holding a control character, which a one-line command
/// cannot show: a newline would split the message's line.
fn shell_quote(path: &Path) -> Option<String> {
    let path = path.to_str()?;
    (!path.contains(char::is_control)).then(|| format!("'{}'", path.replace('\'', "'\\''")))
}

fn remove_backup_file(path: &Path, system: bool) -> std::io::Result<()> {
    if system {
        privilege::remove_file_as_root(path)
            .map_err(|failure| std::io::Error::other(failure.message))
    } else {
        std::fs::remove_file(path)
    }
}

/// Removes a backup left half-written by a failed copy, so a later restore
/// cannot pick it up as a whole tree.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the backup path is store-controlled: Display prints a newline in it raw"
)]
fn remove_partial_backup(backup_path: &Path, system: bool) {
    let removal = if system {
        privilege::remove_dir_all_as_root(backup_path)
    } else {
        std::fs::remove_dir_all(backup_path)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, backup_path, e))
    };
    if let Err(e) = removal {
        log::warn!(
            target: "backup",
            "failed to remove partial backup {backup_path:?}: {}",
            e.message
        );
        return;
    }
    remove_empty_backup_dirs(backup_path, system);
}

/// Removes the timestamp and type directories a failed backup left empty, so no
/// empty directory counts as a backup of the component's type.
fn remove_empty_backup_dirs(backup_path: &Path, system: bool) {
    if let Some(type_dir) = backup_path.parent() {
        let _ = remove_dir_or_sudo(type_dir, system);
        if let Some(timestamp_dir) = type_dir.parent() {
            let _ = remove_dir_or_sudo(timestamp_dir, system);
        }
    }
}

fn remove_dir_or_sudo(path: &Path, system: bool) -> Result<(), ComponentFailure> {
    if system {
        privilege::remove_dir_as_root(path)
    } else {
        std::fs::remove_dir(path).map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))
    }
}

/// Restores a component from its backup.
///
/// A directory is swapped in with one atomic exchange where the platform offers
/// it — `renameat2(RENAME_EXCHANGE)` on a filesystem that supports it, or
/// `mv --exchange` under sudo for a system path — so the original path holds
/// either the backup tree or the tree it replaces at every moment. Otherwise the
/// two-rename fallback runs, which has a brief window where the original path is
/// absent and puts the old tree back if its second rename fails. A file is
/// replaced by an atomic rename. A failed copy leaves the original path
/// untouched.
pub(crate) fn restore_component(
    backup_path: &Path,
    original_path: &Path,
) -> Result<(), ComponentFailure> {
    use super::install::{atomic_install_dir, atomic_install_file};

    if backup_path.is_file() {
        atomic_install_file(backup_path, original_path).map_err(|e| {
            ComponentFailure::new(
                FailureKind::RestoreFailed,
                format!("restore file: {}", e.message),
            )
        })?;
    } else {
        atomic_install_dir(backup_path, original_path).map_err(|e| {
            ComponentFailure::new(
                FailureKind::RestoreFailed,
                format!("restore dir: {}", e.message),
            )
        })?;
    }

    Ok(())
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the source path is store-controlled: Display prints a newline in it raw"
)]
pub(super) fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), ComponentFailure> {
    if !src.is_dir() {
        return Err(ComponentFailure::new(
            FailureKind::Install,
            format!("source is not a directory: {src:?}"),
        ));
    }

    copy_tree(src, dst)
}

/// Copies the contents of `src` into `dst`, reporting the path that failed and
/// the operating system's own error for it.
///
/// A symlink is recreated as a link rather than followed, so a link inside a
/// package cannot pull in content from outside it. An entry that is neither a
/// file, a directory nor a link (a FIFO, a socket, a device node) is refused
/// before it is opened: opening a FIFO for reading waits for a writer that may
/// never come. A directory's permission bits are applied after its contents are
/// copied, so a directory the copy may not write into does not stop its own
/// copy, and the owner keeps write access whatever the package shipped:
/// unlinking an entry needs write permission on the directory holding it, so a
/// copied 0555 directory would make the install's own replaced tree, and every
/// later temp copy of it, undeletable. The top-level `src` may itself be a link
/// to the directory (a component's path can be one): its mode is read through
/// the link, the way `cp -r` copies the target.
fn copy_tree(src: &Path, dst: &Path) -> Result<(), ComponentFailure> {
    let metadata =
        fs::metadata(src).map_err(|e| ComponentFailure::io(FailureKind::Install, src, e))?;
    fs::create_dir_all(dst).map_err(|e| ComponentFailure::io(FailureKind::Install, dst, e))?;

    let entries =
        fs::read_dir(src).map_err(|e| ComponentFailure::io(FailureKind::Install, src, e))?;
    for entry in entries {
        let entry = entry.map_err(|e| ComponentFailure::io(FailureKind::Install, src, e))?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let file_type = entry
            .file_type()
            .map_err(|e| ComponentFailure::io(FailureKind::Install, &from, e))?;
        if file_type.is_symlink() {
            let target = fs::read_link(&from)
                .map_err(|e| ComponentFailure::io(FailureKind::Install, &from, e))?;
            std::os::unix::fs::symlink(&target, &to)
                .map_err(|e| ComponentFailure::io(FailureKind::Install, &to, e))?;
        } else if file_type.is_dir() {
            copy_tree(&from, &to)?;
        } else if file_type.is_file() {
            fs::copy(&from, &to)
                .map_err(|e| ComponentFailure::io(FailureKind::Install, &from, e))?;
        } else {
            return Err(ComponentFailure::io(
                FailureKind::Install,
                &from,
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "not a regular file or directory",
                ),
            ));
        }
    }

    let mut permissions = metadata.permissions();
    permissions.set_mode(permissions.mode() | 0o200);
    fs::set_permissions(dst, permissions)
        .map_err(|e| ComponentFailure::io(FailureKind::Install, dst, e))?;
    Ok(())
}

/// The wall time [`backup_name`] encodes in a backup directory's name.
const BACKUP_TIMESTAMP_FORMAT: &str = "%Y-%m-%dT%H-%M-%S";

/// Orders backups oldest first: by the wall time the name encodes, and a
/// shared wall time by name, so the order never follows the order the
/// directory was listed in.
fn oldest_first(backups: &mut [(jiff::civil::DateTime, PathBuf)]) {
    backups.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
}

/// The timestamp directories under a user backups base that hold a backup of
/// `type_subdir`.
fn user_backup_dirs(base: &Path, type_subdir: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(base) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path.join(type_subdir).is_dir())
        .collect()
}

/// The timestamp directories under a system backups base that hold a backup
/// of `type_subdir`, listed as root: the base is root-owned, and a `0700` one
/// is not listable by the user the run acts as.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the backup base is quoted as data: Display prints a newline in it raw"
)]
fn system_backup_dirs(base: &Path, type_subdir: &str) -> Vec<PathBuf> {
    if privilege::is_root() {
        return user_backup_dirs(base, type_subdir);
    }
    let listed = privilege::run_sudo_reading_os(&[
        OsStr::new("find"),
        base.as_os_str(),
        OsStr::new("-mindepth"),
        OsStr::new("2"),
        OsStr::new("-maxdepth"),
        OsStr::new("2"),
        OsStr::new("-type"),
        OsStr::new("d"),
        OsStr::new("-name"),
        OsStr::new(type_subdir),
        OsStr::new("-print"),
    ]);
    match listed {
        Ok(output) => output
            .lines()
            .filter_map(|line| Path::new(line).parent().map(Path::to_path_buf))
            .collect(),
        Err(e) => {
            log::warn!(
                target: "backup",
                "could not list the system backups under {base:?}: {}",
                e.message
            );
            Vec::new()
        }
    }
}

/// Removes old backup directories, keeping the most recent `max_keep` and
/// never one of `skip`, the directories the current run created, nor one
/// `spared` keeps for an open install record.
///
/// Only a directory named as the program names a backup is a backup, and only a
/// backup is ever pruned: a stray directory is neither counted toward the limit
/// nor removed in a real backup's place. The encoded timestamp orders the
/// backups, since a cache restored from a tarball or written on another clock
/// carries mtimes that say nothing about when the backups were taken.
fn cleanup_old_backups_in(
    base: &Path,
    type_subdir: &str,
    max_keep: usize,
    skip: &[PathBuf],
    system: bool,
    spared: &Spared,
) {
    let candidates = if system {
        system_backup_dirs(base, type_subdir)
    } else {
        user_backup_dirs(base, type_subdir)
    };

    let mut backups: Vec<(jiff::civil::DateTime, PathBuf)> = candidates
        .into_iter()
        .filter_map(|path| {
            let created = backup_time(path.file_name()?.to_str()?)?;
            Some((created, path))
        })
        .collect();

    let mut to_remove = backups.len().saturating_sub(max_keep);
    if to_remove == 0 {
        return;
    }

    oldest_first(&mut backups);

    for (_, path) in backups {
        if to_remove == 0 {
            return;
        }
        // This run's own backups are chosen by identity: clock skew can sort
        // one oldest, and restoring an update's own backup is the one thing
        // retention must never take away.
        if skip.contains(&path) || spared.spares(&path, type_subdir) {
            continue;
        }
        remove_backup(&path, type_subdir, system);
        to_remove -= 1;
    }
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the backup path is quoted as data: Display prints a newline in it raw"
)]
fn remove_backup(path: &Path, type_subdir: &str, system: bool) {
    let type_path = path.join(type_subdir);
    let removal = if system {
        privilege::remove_dir_all_as_root(&type_path)
    } else {
        std::fs::remove_dir_all(&type_path)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, &type_path, e))
    };
    if let Err(e) = removal {
        log::warn!(
            target: "backup",
            "failed to remove old backup {type_path:?}: {}",
            e.message
        );
    }
    // Remove the timestamp dir too if it's now empty. Through sudo, `rmdir`
    // itself refuses a directory another type's backup still fills.
    if system {
        let _ = remove_dir_or_sudo(path, true);
    } else if path.read_dir().map_or(true, |mut d| d.next().is_none()) {
        let _ = remove_dir_or_sudo(path, false);
    }
}

#[cfg(test)]
pub(in crate::installer) mod tests {
    use super::*;

    use crate::types::ComponentType;

    #[test]
    fn restore_component_dir_replaces_partial_install() {
        let dir = tempfile::tempdir().unwrap();
        let backup_dir = dir.path().join("backup_pkg");
        let original_dir = dir.path().join("original_pkg");
        std::fs::create_dir_all(&backup_dir).unwrap();
        std::fs::write(backup_dir.join("metadata.json"), b"{}").unwrap();
        // Simulate a partial (broken) install at original
        std::fs::create_dir_all(&original_dir).unwrap();
        std::fs::write(original_dir.join("broken.txt"), b"partial").unwrap();

        restore_component(&backup_dir, &original_dir).unwrap();

        assert!(original_dir.join("metadata.json").exists());
        assert!(
            !original_dir.join("broken.txt").exists(),
            "partial install content must be replaced"
        );
        // Backup untouched
        assert!(backup_dir.join("metadata.json").exists());
    }

    fn make_backup(base: &Path, name: &str, subdir: &str) -> PathBuf {
        let type_dir = base.join(name).join(subdir);
        fs::create_dir_all(&type_dir).unwrap();
        type_dir
    }

    fn component_at(path: PathBuf) -> InstalledComponent {
        widget_at(path, "org.test.widget")
    }

    fn widget_at(path: PathBuf, directory_name: &str) -> InstalledComponent {
        InstalledComponent {
            name: "Test Widget".to_string(),
            directory_name: directory_name.to_string(),
            version: "1.0".to_string(),
            component_type: ComponentType::PlasmaWidget,
            path,
            is_system: false,
            release_date: String::new(),
        }
    }

    #[test]
    fn cleanup_orders_backups_by_their_encoded_time() {
        let base = tempfile::tempdir().unwrap();
        let subdir = ComponentType::PlasmaWidget.backup_subdir();
        make_backup(base.path(), "2099-01-01T00-00-00", subdir);
        let older = base.path().join("2020-01-01T00-00-00");
        make_backup(base.path(), "2020-01-01T00-00-00", subdir);
        // A restored cache dir gets fresh mtimes: the backup whose name says
        // it is oldest must still be the one pruned.
        let touched = std::process::Command::new("touch")
            .args(["-d", "2030-01-01T00:00:00"])
            .arg(&older)
            .status()
            .unwrap();
        assert!(touched.success());

        cleanup_old_backups_in(base.path(), subdir, 1, &[], false, &Spared::default());

        assert!(
            base.path()
                .join("2099-01-01T00-00-00")
                .join(subdir)
                .is_dir()
        );
        assert!(!older.join(subdir).exists());
    }

    /// Names that are not a backup's: retention neither counts nor removes a
    /// directory under any of them. A name outside the format is not one, and
    /// neither is a name the format parses to a wall time it spells
    /// differently.
    #[test]
    fn a_name_outside_the_backup_format_is_never_a_backup() {
        for name in [
            "",
            "not-a-date",
            "2024-01-01",
            "2024-01-01T00-00",
            "2024-01-01T00:00:00",
            "2024-01-01T00-00-00.5",
            "2024-01-01T000-00-00",
            "2024-001-01T00-00-00",
            "2024-01-01T00-00-000",
            "2024-01-01T24-00-00",
            "2024-01-01T00-60-00",
            "2023-02-29T00-00-00",
            "2024-04-31T00-00-00",
            "2024-13-01T00-00-00",
            "2024-00-01T00-00-00",
            "2024-01-00T00-00-00",
            "2024-01-01t00-00-00",
            "2024-01-01T00-00-00x",
            "2024-01-01T00-00-00\n",
            "2024-01-01T00-00-00 ",
            "2024-01-01T00-00-00\0",
            "20240-01-01T00-00-00",
            "02024-01-01T00-00-00",
            "\u{ff12}\u{ff10}\u{ff12}\u{ff14}-01-01T00-00-00",
            "+ 2023-01-01T00-00-00",
            "+\t2023-01-01T00-00-00",
            "- 2024-01-01T00-00-00",
            "+ 99-01-01T00-00-00",
            "2024-1-1T0-0-0",
            "+2024-01-01T00-00-00",
            "2024-01-01T 0-00-00",
        ] {
            assert_eq!(backup_time(name), None, "{name:?} parsed as a backup");
        }
    }

    #[test]
    fn a_failed_backup_leaves_no_partial_backup() {
        use std::os::unix::fs::PermissionsExt;

        if crate::installer::privilege::is_root() {
            return; // root reads a 000 directory, so no failure can be injected
        }
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("backups");
        let src = dir.path().join("pkg");
        let locked = src.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(src.join("metadata.json"), b"{}").unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let component = component_at(src.clone());

        let error = backup_component_in(&base, &component, &BackupLedger::default()).unwrap_err();

        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(error.message.contains("Permission denied"), "{error:?}");
        let leftovers: Vec<PathBuf> = fs::read_dir(&base)
            .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
            .unwrap_or_default();
        assert!(
            leftovers.is_empty(),
            "a partial backup survived: {leftovers:?}"
        );
    }

    #[test]
    fn a_present_component_with_an_unreadable_parent_is_an_error() {
        use std::os::unix::fs::PermissionsExt;

        if crate::installer::privilege::is_root() {
            return; // root reads a 000 directory, so no failure can be injected
        }
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("backups");
        let parent = dir.path().join("parent");
        let component_path = parent.join("org.test.widget");
        fs::create_dir_all(&component_path).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o000)).unwrap();
        let component = component_at(component_path);

        let error = backup_component_in(&base, &component, &BackupLedger::default()).unwrap_err();

        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(error.message.contains("Permission denied"), "{error:?}");
    }

    #[test]
    fn copy_tree_refuses_a_fifo_before_opening_it() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("kept.txt"), b"kept").unwrap();
        let fifo = src.join("pipe");
        nix::unistd::mkfifo(&fifo, nix::sys::stat::Mode::S_IRWXU).unwrap();

        // Opening a FIFO waits for a writer, so the copy runs on its own
        // thread: a block then reads as a failed check, not a hung suite.
        let (sender, receiver) = std::sync::mpsc::channel();
        let (src_owned, dst_owned) = (src.clone(), dst.clone());
        std::thread::spawn(move || {
            let outcome = copy_dir_recursive(&src_owned, &dst_owned).map_err(|e| e.message);
            let _ = sender.send(outcome);
        });
        let outcome = receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the copy opened the FIFO and blocked");

        let message = outcome.expect_err("a FIFO must be refused");
        assert!(message.contains(&fifo.display().to_string()), "{message}");
        assert!(message.contains("not a regular file"), "{message}");
    }

    #[test]
    fn copy_tree_copies_a_symlink_as_a_link() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        fs::create_dir_all(&src).unwrap();
        let outside = dir.path().join("outside.txt");
        fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, src.join("link")).unwrap();

        copy_dir_recursive(&src, &dst).unwrap();

        let copied = dst.join("link");
        assert!(
            fs::symlink_metadata(&copied)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link was followed and its target copied in"
        );
        assert_eq!(fs::read_link(&copied).unwrap(), outside);
    }

    #[test]
    fn copy_tree_preserves_directory_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        let sub = src.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("file.txt"), b"x").unwrap();
        // Neither the 0o755 nor the 0o700 a fresh directory gets under a
        // common umask.
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o750)).unwrap();

        copy_dir_recursive(&src, &dst).unwrap();

        let mode = fs::metadata(dst.join("sub")).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o750);
    }

    fn system_scheme(dir: &Path, name: &str) -> InstalledComponent {
        InstalledComponent {
            name: name.to_string(),
            directory_name: format!("{name}.colors"),
            version: "1.0".to_string(),
            component_type: ComponentType::ColorScheme,
            path: dir.join(format!("{name}.colors")),
            is_system: true,
            release_date: String::new(),
        }
    }

    pub(in crate::installer) struct SudoChild {
        _dir: tempfile::TempDir,
        pub(in crate::installer) root: PathBuf,
        pub(in crate::installer) output: std::process::Output,
        pub(in crate::installer) log: String,
    }

    /// The fixture root when this process is `test`'s child run.
    pub(in crate::installer) fn backup_child_root(test: &str) -> Option<PathBuf> {
        let child = std::env::var("PU_BACKUP_CHILD_TEST").ok()?;
        (child == test).then(|| PathBuf::from(std::env::var("PU_BACKUP_ROOT").unwrap()))
    }

    /// Fails unless `sudo` on `PATH` is the fixture's, never the real one.
    pub(in crate::installer) fn assert_fake_sudo(root: &Path) {
        let resolved = std::process::Command::new("sh")
            .args(["-c", "command -v sudo"])
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&resolved.stdout).trim(),
            root.join("bin/sudo").to_string_lossy(),
            "a real sudo would run against a system path"
        );
    }

    /// Re-runs `test` in a child process with a logging fake `sudo` first on
    /// `PATH` that runs the command it is handed, and a fresh fixture root in
    /// `PU_BACKUP_ROOT`.
    fn run_backup_child(test: &str) -> SudoChild {
        run_backup_child_with(test, "exec \"$@\"\n")
    }

    /// Re-runs `test` with a fake `sudo` that logs and exits 1, never running
    /// the command: the production test names `/var/lib/...`, and a fake sudo
    /// that executes would really write there as the test user.
    fn run_backup_child_refusing(test: &str) -> SudoChild {
        run_backup_child_with(test, "exit 1\n")
    }

    fn run_backup_child_with(test: &str, tail: &str) -> SudoChild {
        run_sudo_child("installer::backup::tests", test, tail)
    }

    /// Re-runs `module`'s `test` in a child process with a fake `sudo` first on
    /// `PATH` that logs its arguments, then runs `tail`, and a fresh fixture
    /// root in `PU_BACKUP_ROOT`.
    pub(in crate::installer) fn run_sudo_child(module: &str, test: &str, tail: &str) -> SudoChild {
        run_sudo_child_with_env(module, test, tail, &[])
    }

    /// [`run_sudo_child`], with `env` set in the child as well.
    pub(in crate::installer) fn run_sudo_child_with_env(
        module: &str,
        test: &str,
        tail: &str,
        env: &[(&str, &str)],
    ) -> SudoChild {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let sudo = bin.join("sudo");
        std::fs::write(
            &sudo,
            format!(
                "#!/bin/sh\nif [ \"$1\" = -n ]; then shift; fi\n\
                 printf '%s\\n' \"$*\" >> \"$PU_TEST_SUDO_LOG\"\n{tail}"
            ),
        )
        .unwrap();
        std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log_path = root.join("sudo.log");

        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(format!("{module}::{test}"))
            .args(["--exact", "--nocapture", "--test-threads=1"])
            .env_clear()
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    bin.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .env("TMPDIR", root.join("tmp"))
            .env("PU_TEST_SUDO_LOG", &log_path)
            .env("PU_BACKUP_CHILD_TEST", test)
            .env("PU_BACKUP_ROOT", &root)
            .envs(env.iter().copied())
            .output()
            .unwrap();
        let log = std::fs::read_to_string(&log_path).unwrap_or_default();
        SudoChild {
            _dir: dir,
            root,
            output,
            log,
        }
    }

    /// The production system base is the root-owned
    /// `/var/lib/plasmoid-updater/backups` root: a system backup through the
    /// seam with that base and an injected trust verdict makes the fake sudo
    /// log a `mkdir` for it.
    #[test]
    fn a_system_backup_goes_through_the_root_owned_system_base() {
        const TEST: &str = "a_system_backup_goes_through_the_root_owned_system_base";
        if crate::installer::privilege::is_root() {
            return;
        }

        if let Some(root) = backup_child_root(TEST) {
            assert_fake_sudo(&root);
            let scheme_dir = root.join("color-schemes");
            std::fs::create_dir_all(&scheme_dir).unwrap();
            let component = system_scheme(&scheme_dir, "Fake");
            std::fs::write(&component.path, "[Colors:Window]\n").unwrap();
            let ledger = BackupLedger::default();

            // The trust verdict is injected instead of read from the host. The
            // fake sudo refuses to run, so the production base is only ever
            // logged, never created.
            let _ = backup_component_at(&component, &system_backup_base_dir(), &ledger, |_| true);
            std::fs::write(root.join("done"), b"ok").unwrap();
            return;
        }

        let child = run_backup_child_refusing(TEST);
        assert!(
            child.output.status.success() && child.root.join("done").exists(),
            "child failed ({})\n--- stderr\n{}",
            child.output.status,
            String::from_utf8_lossy(&child.output.stderr),
        );
        assert!(
            child
                .log
                .lines()
                .any(|line| line.contains("/var/lib/plasmoid-updater/backups")),
            "the production base was not used: {}",
            child.log
        );
    }

    /// A system copy that fails removes its half-written tree through sudo and
    /// leaves no empty backup directory behind.
    #[test]
    fn a_failed_system_copy_removes_its_directories_through_sudo() {
        const TEST: &str = "a_failed_system_copy_removes_its_directories_through_sudo";
        if crate::installer::privilege::is_root() {
            return;
        }

        if let Some(root) = backup_child_root(TEST) {
            assert_fake_sudo(&root);
            let scheme_dir = root.join("color-schemes");
            std::fs::create_dir_all(&scheme_dir).unwrap();
            let component = system_scheme(&scheme_dir, "Fake");
            std::fs::write(&component.path, "[Colors:Window]\n").unwrap();
            std::fs::set_permissions(&component.path, std::fs::Permissions::from_mode(0o000))
                .unwrap();
            let system_base = root.join("system-backups");
            let ledger = BackupLedger::default();

            let failed = backup_component_at(&component, &system_base, &ledger, |_| true);
            let _ =
                std::fs::set_permissions(&component.path, std::fs::Permissions::from_mode(0o644));
            assert!(
                failed.is_err(),
                "a copy that could not read its source succeeded"
            );

            let leftovers: Vec<PathBuf> = std::fs::read_dir(&system_base)
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .collect();
            assert!(
                leftovers.is_empty(),
                "an empty backup directory survived: {leftovers:?}"
            );
            std::fs::write(root.join("done"), b"ok").unwrap();
            return;
        }

        let child = run_backup_child(TEST);
        assert!(
            child.output.status.success() && child.root.join("done").exists(),
            "child failed ({})\n--- stderr\n{}",
            child.output.status,
            String::from_utf8_lossy(&child.output.stderr),
        );
        assert!(
            child.log.lines().any(|line| line.starts_with("rm -f")),
            "the partial backup was not removed through sudo: {}",
            child.log
        );
        assert!(
            child.log.lines().any(|line| line.starts_with("rmdir")),
            "the empty backup directories were not removed through sudo: {}",
            child.log
        );
    }

    /// Retention on a system base lists and removes through sudo, so it runs
    /// even when the root-owned base is not listable by this user.
    #[test]
    fn a_system_prune_lists_and_removes_through_sudo() {
        const TEST: &str = "a_system_prune_lists_and_removes_through_sudo";
        if crate::installer::privilege::is_root() {
            return;
        }

        if let Some(root) = backup_child_root(TEST) {
            assert_fake_sudo(&root);
            let base = root.join("system-backups");
            let subdir = ComponentType::PlasmaWidget.backup_subdir();
            for day in 1..=6 {
                std::fs::create_dir_all(base.join(format!("2024-01-0{day}T00-00-00")).join(subdir))
                    .unwrap();
            }
            let ledger = BackupLedger::default();
            // The newest is this run's own and must survive.
            ledger.record(&base.join("2024-01-06T00-00-00"), subdir, "any-name", true);

            prune_backups(&ledger, &Spared::default());

            assert!(
                !base.join("2024-01-01T00-00-00").join(subdir).exists(),
                "the oldest system backup must go"
            );
            for day in 2..=6 {
                assert!(
                    base.join(format!("2024-01-0{day}T00-00-00"))
                        .join(subdir)
                        .is_dir(),
                    "backup {day} was pruned"
                );
            }
            std::fs::write(root.join("done"), b"ok").unwrap();
            return;
        }

        let child = run_backup_child(TEST);
        assert!(
            child.output.status.success() && child.root.join("done").exists(),
            "child failed ({})\n--- stderr\n{}",
            child.output.status,
            String::from_utf8_lossy(&child.output.stderr),
        );
        assert!(
            child.log.lines().any(|line| line.starts_with("find ")),
            "the system backups were not listed through sudo: {}",
            child.log
        );
        assert!(
            child.log.lines().any(|line| line.starts_with("rm -rf")),
            "the pruned system backup was not removed through sudo: {}",
            child.log
        );
    }

    /// The system base is created with its own mode, and a base the trust
    /// check refuses is never written into.
    #[test]
    fn a_system_backup_base_is_created_root_private_and_refused_when_untrusted() {
        const TEST: &str =
            "a_system_backup_base_is_created_root_private_and_refused_when_untrusted";
        if crate::installer::privilege::is_root() {
            return;
        }

        if let Some(root) = backup_child_root(TEST) {
            assert_fake_sudo(&root);
            let scheme_dir = root.join("color-schemes");
            std::fs::create_dir_all(&scheme_dir).unwrap();
            let component = system_scheme(&scheme_dir, "Fake");
            std::fs::write(&component.path, "[Colors:Window]\n").unwrap();
            let system_base = root.join("system-backups");
            let ledger = BackupLedger::default();

            let refusal = backup_component_at(&component, &system_base, &ledger, |path| {
                path != system_base
            })
            .expect_err("a base the trust check refuses received a backup");
            assert_eq!(
                refusal.message,
                format!(
                    "refusing to write a system backup into \"{}\": it, or a directory above it, is a symlink, not owned by root, or writable by group or others",
                    system_base.display()
                ),
            );
            let written: Vec<PathBuf> = std::fs::read_dir(&system_base)
                .unwrap()
                .flatten()
                .map(|entry| entry.path())
                .collect();
            assert!(
                written.is_empty(),
                "a refused base was written into: {written:?}"
            );
            let mode = std::fs::metadata(&system_base)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777;
            assert_eq!(mode, 0o755, "the base took the process umask for its mode");

            let backup = backup_component_at(&component, &system_base, &ledger, |_| true)
                .unwrap()
                .unwrap();
            assert!(backup.starts_with(&system_base), "{}", backup.display());
            std::fs::write(root.join("done"), b"ok").unwrap();
            return;
        }

        let child = run_backup_child(TEST);
        assert!(
            child.output.status.success() && child.root.join("done").exists(),
            "child failed ({})\n--- stderr\n{}",
            child.output.status,
            String::from_utf8_lossy(&child.output.stderr),
        );
        assert!(
            child
                .log
                .lines()
                .any(|line| line.starts_with("mkdir") && line.contains("-m 755")),
            "the base was not created with its own mode: {}",
            child.log
        );
    }

    /// A file backup under a base the invoking user cannot search (a root-owned
    /// 0700 one, stood in for by a mode with no execute bit) is refused at
    /// backup time, naming the level and its fix, before the restore can
    /// misroute the file to the directory branch and fail with `RestoreFailed`.
    #[test]
    fn a_file_backup_under_an_unsearchable_base_is_refused_before_the_restore_misroutes() {
        use std::os::unix::fs::PermissionsExt as _;

        if crate::installer::privilege::is_root() {
            return; // root searches a directory whatever its mode
        }
        let dir = tempfile::tempdir().unwrap();
        let system_base = dir.path().join("backups");
        std::fs::create_dir_all(&system_base).unwrap();
        std::fs::set_permissions(&system_base, std::fs::Permissions::from_mode(0o000)).unwrap();

        let scheme_dir = dir.path().join("color-schemes");
        std::fs::create_dir_all(&scheme_dir).unwrap();
        let component = system_scheme(&scheme_dir, "Fake");
        std::fs::write(&component.path, "[Colors:Window]\n").unwrap();
        let ledger = BackupLedger::default();

        let refusal = backup_component_at(&component, &system_base, &ledger, |_| true).unwrap_err();

        std::fs::set_permissions(&system_base, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(
            refusal.kind,
            FailureKind::Install,
            "the refusal must not read as a failed restore"
        );
        assert_eq!(
            refusal.message,
            format!(
                "refusing to write a system backup into \"{}\": \"{}\" is not searchable by this user: sudo chmod 755 '{}'",
                system_base.display(),
                system_base.display(),
                system_base.display(),
            ),
        );
        assert!(
            std::fs::read_dir(&system_base).unwrap().next().is_none(),
            "a refused base was written into"
        );
    }

    /// A missing base under a symlinked ancestor is refused before root's
    /// `mkdir` can follow the link, so the backup never lands where it points.
    #[test]
    fn a_missing_base_under_a_symlinked_ancestor_is_refused_before_root_follows_it() {
        if crate::installer::privilege::is_root() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("link")).unwrap();
        let base = dir.path().join("link").join("backups");

        let refusal = ensure_system_backup_base(&base, |path| !path.is_symlink()).unwrap_err();

        assert_eq!(refusal.kind, FailureKind::Install);
        assert_eq!(
            refusal.message,
            format!(
                "refusing to write a system backup into \"{}\": it, or a directory above it, is a symlink, not owned by root, or writable by group or others",
                base.display()
            ),
        );
        assert!(
            !target.join("backups").exists(),
            "root's mkdir followed the symlinked ancestor"
        );
    }

    /// A backup path `base/<timestamp>/<type>/<name>` that a stat finds or
    /// this run already used at `now` moves to the next whole second, keeping
    /// the name format `backup_time` reads and the layout retention and `judge`
    /// use; a free path (a sibling type's or name's backup in the same second
    /// included) keeps `now`.
    #[test]
    fn a_taken_or_used_backup_place_moves_to_the_next_second_in_the_same_name_format() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let now = jiff::civil::DateTime::strptime(BACKUP_TIMESTAMP_FORMAT, "2026-01-02T03-04-05")
            .unwrap();
        let name = backup_name(now);
        let empty = BackupLedger::default();

        assert_eq!(
            free_backup_time(base, "color-schemes", "Same.colors", now, &empty),
            now
        );

        let taken = base.join(&name).join("color-schemes").join("Same.colors");
        std::fs::create_dir_all(taken.parent().unwrap()).unwrap();
        std::fs::write(&taken, b"first").unwrap();
        std::fs::create_dir_all(base.join(&name).join("icons").join("Other-sibling")).unwrap();

        let next = free_backup_time(base, "color-schemes", "Same.colors", now, &empty);
        assert_eq!(
            backup_name(next),
            "2026-01-02T03-04-06",
            "the taken second was not left alone"
        );
        assert_eq!(backup_time(&backup_name(next)), Some(next));
        assert_eq!(
            free_backup_time(base, "icons", "Other", now, &empty),
            now,
            "a sibling type's backup in the same second blocked the path"
        );
        assert_eq!(
            backup_name(free_backup_time(
                base,
                "icons",
                "Other-sibling",
                now,
                &empty
            )),
            "2026-01-02T03-04-06",
            "the sibling type's taken path did not move"
        );

        let second_taken = base
            .join(backup_name(next))
            .join("color-schemes")
            .join("Same.colors");
        std::fs::create_dir_all(second_taken.parent().unwrap()).unwrap();
        std::fs::write(&second_taken, b"second").unwrap();
        assert_eq!(
            backup_name(free_backup_time(
                base,
                "color-schemes",
                "Same.colors",
                now,
                &empty
            )),
            "2026-01-02T03-04-07"
        );

        let used = BackupLedger::default();
        used.record(&base.join(&name), "color-schemes", "Used.colors", false);
        assert_eq!(
            backup_name(free_backup_time(
                base,
                "color-schemes",
                "Used.colors",
                now,
                &used
            )),
            "2026-01-02T03-04-06",
            "a place this run used counted free"
        );
    }

    /// Two components of one type and one folder name each keep a whole backup
    /// of their own holding only their own bytes, each under a timestamp
    /// directory `backup_time` reads, even when both backups run in one
    /// second.
    #[test]
    fn two_backups_of_one_name_keep_only_their_own_files() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("backups");
        let first_dir = dir.path().join("first/color-schemes");
        let second_dir = dir.path().join("second/color-schemes");
        std::fs::create_dir_all(&first_dir).unwrap();
        std::fs::create_dir_all(&second_dir).unwrap();
        let first = first_dir.join("Same.colors");
        let second = second_dir.join("Same.colors");
        std::fs::write(&first, "[General]\nfirst\n").unwrap();
        std::fs::write(&second, "[General]\nsecond\n").unwrap();
        let component = |path: &Path| InstalledComponent {
            name: "Same".to_string(),
            directory_name: "Same.colors".to_string(),
            version: "1.0".to_string(),
            component_type: ComponentType::ColorScheme,
            path: path.to_path_buf(),
            is_system: false,
            release_date: String::new(),
        };
        let ledger = BackupLedger::default();

        let first_backup = backup_component_in(&base, &component(&first), &ledger)
            .unwrap()
            .unwrap();
        let second_backup = backup_component_in(&base, &component(&second), &ledger)
            .unwrap()
            .unwrap();

        assert_ne!(
            first_backup, second_backup,
            "the second backup shared the first's path"
        );
        assert_eq!(std::fs::read(&first_backup).unwrap(), b"[General]\nfirst\n");
        assert_eq!(
            std::fs::read(&second_backup).unwrap(),
            b"[General]\nsecond\n"
        );
        for backup in [&first_backup, &second_backup] {
            let stamp = backup
                .parent()
                .and_then(Path::parent)
                .and_then(Path::file_name)
                .and_then(|name| name.to_str())
                .unwrap();
            assert!(
                backup_time(stamp).is_some(),
                "{stamp:?} is not a backup timestamp"
            );
        }
    }
}
