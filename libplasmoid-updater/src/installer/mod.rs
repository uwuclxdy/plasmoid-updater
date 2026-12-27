// SPDX-License-Identifier: GPL-3.0-or-later
//
// Installation logic based on Apdatifier (https://github.com/exequtic/apdatifier) - MIT License
// and KDE Discover (https://invent.kde.org/plasma/discover) -
// GPL-2.0-only OR GPL-3.0-only OR LicenseRef-KDE-Accepted-GPL

mod backup;
mod download;
mod inhibit;
mod install;
mod lock;
mod plasmashell;
pub(crate) mod privilege;
mod record;

use std::{
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, PoisonError},
};

use crate::{
    Failure, FailureKind, Reporter,
    error::escaped_line,
    registry,
    types::{AvailableUpdate, ComponentType, InstalledComponent},
};
use backup::{backup_component, restore_component};

use crate::version::normalize_version;

pub(crate) use backup::{BackupLedger, prune_backups};
pub(crate) use download::remove_stale_temp_dirs;
pub(crate) use inhibit::InhibitGuard;
pub(crate) use install::{
    MAX_METADATA_BYTES, has_interrupted_installs, has_interrupted_leftover_beside,
    is_installer_sibling, is_regular_file, metadata_size_ok, recover_interrupted_installs,
    stranded_components,
};
pub(crate) use lock::{UpdateLock, run_lock_held};
pub(crate) use plasmashell::{requires_restart, restart_plasmashell};
pub(crate) use record::{
    RecordRows, RecordSites, record_rows, repair as repair_records,
    report_lost as report_lost_records, spared_backups,
};

/// A single component's failure: the [`FailureKind`] naming the failed stage
/// plus a human-readable message. The run-level [`crate::Error`] is never
/// used for a per-component problem.
#[derive(Debug)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each flag is a separate fact about a failed step's aftermath that a caller keys on alone"
)]
pub(crate) struct ComponentFailure {
    pub kind: FailureKind,
    pub message: String,
    /// A process the failed step started may still be writing the component's
    /// tree, so restoring the backup would race it.
    pub process_may_still_run: bool,
    /// The step's tool exited, but a process it started held its output pipes
    /// open past the grace, so the tool's own work ended while what it started
    /// may still run. The install failure names that process, not the tool.
    pub kept_pipes_open: bool,
    /// The step was given up at its time bound rather than failing on its own,
    /// so what it was doing when the run ended it is unknown: a write may have
    /// landed or may never land.
    pub gave_up_at_bound: bool,
    /// `bsdtar` refused the file as no archive it could read: libarchive bid no
    /// format on it, or the listing's last line names the mtree reader with no
    /// filter and every message is one of that reader's refusals; a single-file
    /// component's download can be the component file itself only when this
    /// answer holds and the file carries no archive signature.
    pub refused_as_no_archive: bool,
    /// The operating system's error, when the failure is one it named. A
    /// caller that must key on the error's kind reads it here instead of from
    /// the rendered message.
    source: Option<std::io::Error>,
}

impl ComponentFailure {
    pub(crate) fn new(kind: FailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            process_may_still_run: false,
            kept_pipes_open: false,
            gave_up_at_bound: false,
            refused_as_no_archive: false,
            source: None,
        }
    }

    #[expect(
        clippy::unnecessary_debug_formatting,
        reason = "the path is store-controlled: Display prints a newline in it raw"
    )]
    pub(crate) fn io(kind: FailureKind, path: &Path, source: std::io::Error) -> Self {
        Self {
            kind,
            message: format!("{path:?}: {source}"),
            process_may_still_run: false,
            kept_pipes_open: false,
            gave_up_at_bound: false,
            refused_as_no_archive: false,
            source: Some(source),
        }
    }

    /// The message for a log line that holds it whole: it quotes its own names
    /// and paths, so the line adds no quotes of its own, and what a tool
    /// printed on several lines stays on one.
    fn message_line(&self) -> String {
        escaped_line(&self.message)
    }

    pub(crate) fn into_failure(self, component: InstalledComponent) -> Failure {
        Failure {
            component,
            kind: self.kind,
            message: self.message,
        }
    }
}

/// Outcome of a single component update, including post-install verification.
pub(crate) struct InstallOutcome {
    /// `true` if the post-install version matches the expected version.
    pub verified: bool,
    /// The version we expected to install.
    pub expected_version: String,
    /// The version actually found on disk after install, if readable.
    pub actual_version: Option<String>,
}

/// The run's one install slot.
///
/// The install record, backup, install, metadata patch, registry write,
/// version check and restore steps take a reference to the guard
/// [`Self::acquire`] hands out, so calling one of them without a live guard
/// does not compile; the functions they delegate to take none.
pub(crate) struct InstallSlot {
    held: Mutex<()>,
}

impl InstallSlot {
    pub(crate) fn new() -> Self {
        Self {
            held: Mutex::new(()),
        }
    }

    /// Takes the slot for as long as the returned guard lives.
    ///
    /// The slot guards no data, only the order of installs, so a panic in
    /// another component's install leaves nothing for this one to distrust.
    ///
    /// No rayon call may run while the guard lives: the pool's worker that
    /// holds it would steal another component's job while it waits, and that
    /// job's `acquire` on the same thread never returns.
    pub(crate) fn acquire(&self) -> InstallSlotGuard<'_> {
        InstallSlotGuard {
            _held: self.held.lock().unwrap_or_else(PoisonError::into_inner),
        }
    }
}

/// Holds the run's install slot for as long as it lives.
///
/// The steps [`InstallSlot`] names take a reference to this guard, so calling
/// one of them after the guard is dropped does not compile.
pub(crate) struct InstallSlotGuard<'a> {
    _held: MutexGuard<'a, ()>,
}

/// Updates a single component using the provided HTTP client.
///
/// The download runs first, emitting
/// [`Event::Downloading`](crate::Event::Downloading) through `reporter` as it
/// progresses, then the download is unpacked and checked and what the
/// component's type installs by is resolved from it; all of that writes only
/// the component's own temp dir and needs nothing from the other components. A
/// failure there leaves the component untouched, so it takes no backup and has
/// nothing restored over it. The backup, the install, the registry write and
/// the version check then run while holding the [`InstallSlot`]'s guard, one
/// component at a time across the run: components of one type share a
/// `.knsregistry` file, and each install reads, edits and rewrites it. The
/// backup and the install also write into directories other components share:
/// the backup timestamp directory every type backed up in the same second
/// writes into, and the `/usr/share/icons` tree that system-wide icon and
/// cursor themes both install into.
///
/// Under the guard, before the backup, an install record an interrupted
/// install left beside the component is settled first (see
/// [`record::settle_prior`]); after the backup, the component's record names
/// it until the install settles, so a run killed mid-install is repaired from
/// it by the next run. The record goes once the files are in place, before the
/// registry write, and once a failed install is restored; it stays while a
/// process the failed step started may still run, or when the restore failed. A
/// record that cannot be removed once the files are in place fails the
/// component before the registry write, so a later repair cannot put the old
/// files back over a run it reported as landed.
///
/// When the install fails, the original component is restored from its backup,
/// still under the guard, unless the failed step left a process that may still
/// write that tree; if the restore itself fails, the returned
/// [`ComponentFailure`] carries kind [`FailureKind::RestoreFailed`] and both
/// messages. `backups` records the backup's directory for the run's retention,
/// which runs once the pool has finished every component.
pub(crate) fn update_component(
    update: &AvailableUpdate,
    client: &reqwest::blocking::Client,
    reporter: &dyn Reporter,
    backups: &BackupLedger,
    install_slot: &InstallSlot,
    sites: &RecordSites,
) -> Result<InstallOutcome, ComponentFailure> {
    validate_selected_update(update)?;
    let component = &update.installed;
    let temp = download::create_temp_dir()?;
    let downloaded = download::download_package(update, client, temp.path(), reporter)?;
    let served_name = download::served_file_name(&update.download_url);
    let served_name = served_name.as_deref().map_err(String::as_str);
    let unpacked = unpack_download(
        &downloaded,
        served_name,
        component,
        &update.latest_version,
        temp.path(),
    )?;

    let slot = install_slot.acquire();
    let prior = record::settle_prior(sites, component, &slot)?;
    if let Unpacked::Direct(source) = &unpacked {
        install::keep_login_settings(source, component)?;
    }
    let backup_path = backup_component(component, backups, &slot)?;
    let record = record::Open::write(sites, component, backup_path.as_deref(), prior, &slot);

    match execute_installation(&unpacked, component, &update.latest_version, &slot) {
        Ok(()) => {
            // A rebuilt wallpaper keeps its `metadata.desktop` as it was, so
            // only its `metadata.json` takes the new version, and only when the
            // rebuild kept one: any other `metadata.json` in the folder is the
            // image the store served.
            match &unpacked {
                Unpacked::RebuiltWallpaper {
                    kept_json: true, ..
                } => patch_rebuilt_metadata(component, &update.latest_version, &slot),
                Unpacked::RebuiltWallpaper { .. } => {}
                Unpacked::RawFile(_)
                | Unpacked::Direct(_)
                | Unpacked::Package(_)
                | Unpacked::Fallback { .. } => patch_installed_metadata(update, &slot),
            }
            record.landed(sites, &slot)?;
            write_registry_entry(update, &slot)?;
            Ok(verify_installed_version(update, &slot))
        }
        Err(e) => {
            if let Some(backup) = &backup_path {
                handle_installation_failure(backup, component, &e, &slot)?;
                record.restored(sites, &slot);
            }
            Err(e)
        }
    }
}

/// Refuses a selected update with no download URL before a backup or a
/// download starts, so the rest of the selection continues. An empty version
/// is a store value (`<version>` may be empty) and installs like any other.
fn validate_selected_update(update: &AvailableUpdate) -> Result<(), ComponentFailure> {
    if update.download_url.is_empty() {
        return Err(ComponentFailure::new(
            FailureKind::NoMatchingDownload,
            "the selected update has no download url",
        ));
    }
    Ok(())
}

/// What a download installs, resolved from the unpacked tree before the
/// install slot is taken, so a lookup that fails here takes no backup.
#[derive(Debug)]
enum Unpacked {
    /// A single-file component's download that is the component file itself.
    RawFile(PathBuf),
    /// The directory a wallpaper installed as one becomes around the single
    /// image its download holds, and whether it kept the installed
    /// `metadata.json`.
    RebuiltWallpaper {
        tree: PathBuf,
        /// Whether the installed `metadata.json` is in `tree`: one kept there
        /// is the component's metadata, and only it takes the new version.
        kept_json: bool,
    },
    /// The file or directory a direct install copies into the component's path.
    Direct(install::DirectSource),
    /// A package without a direct fallback, its metadata patched for the new
    /// version: `kpackagetool6` installs it, unless its plugin id names another
    /// directory, which the install copies into place instead.
    Package(PathBuf),
    /// The extracted tree of a type that falls back to a direct install when
    /// `kpackagetool6` fails. Its direct install source stays unresolved,
    /// because the tool may have written the component by the time the direct
    /// install runs.
    Fallback {
        tree: PathBuf,
        /// The prepared package root, or the refusal preparing it hit, in
        /// which case `kpackagetool6` never runs and the direct install
        /// decides.
        package: Result<PathBuf, ComponentFailure>,
    },
}

impl Unpacked {
    /// The file or tree a `--system` install's permissions rule covers: the
    /// download itself for a raw file or a rebuilt wallpaper, and the extract
    /// directory for every shape built inside it.
    fn permission_root<'a>(&'a self, extract_dir: &'a Path) -> &'a Path {
        match self {
            Self::RawFile(file) => file,
            Self::RebuiltWallpaper { tree, .. } => tree,
            Self::Direct(_) | Self::Package(_) | Self::Fallback { .. } => extract_dir,
        }
    }
}

/// Decides what the download installs, extracting and checking an archive and
/// resolving what the component's type installs by, writing only
/// `temp_path`. `served_name` is the file name the store served the download
/// under, or its spelling as served when its escapes do not decode to UTF-8.
/// A single-file component's zero-byte download fails here, naming what the
/// store served, before anything is extracted or backed up.
///
/// A wallpaper installed as a directory whose download is one image, raw or
/// the only thing its archive holds, is rebuilt here around that image (see
/// [`install::rebuild_wallpaper_dir`]): the installed shape decides, so the
/// update lands on the path the desktop config and the install record name.
///
/// A `--system` component's unpacked download gets the permissions every type
/// installs with here, before the backup or any privileged step takes it.
fn unpack_download(
    downloaded_path: &Path,
    served_name: Result<&str, &str>,
    component: &InstalledComponent,
    new_version: &str,
    temp_path: &Path,
) -> Result<Unpacked, ComponentFailure> {
    let extract_dir = temp_path.join(format!("extract-{}", component.directory_name));
    let unpacked = unpack_download_content(
        downloaded_path,
        served_name,
        component,
        new_version,
        temp_path,
        &extract_dir,
    )?;
    if component.is_system {
        install::normalize_unpacked_permissions(unpacked.permission_root(&extract_dir))?;
    }
    Ok(unpacked)
}

/// [`unpack_download`]'s extraction and resolution, writing only `temp_path`.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the download path is store-controlled: Display prints a newline in it raw"
)]
fn unpack_download_content(
    downloaded_path: &Path,
    served_name: Result<&str, &str>,
    component: &InstalledComponent,
    new_version: &str,
    temp_path: &Path,
    extract_dir: &Path,
) -> Result<Unpacked, ComponentFailure> {
    let is_single_file_type = matches!(
        component.component_type,
        ComponentType::ColorScheme | ComponentType::Wallpaper,
    );
    // A zero-byte download is neither the component file nor an archive, yet
    // `bsdtar` lists it as an archive holding nothing (measured 2026-11-25 on
    // libarchive 3.8.11: exit 0, no output), so every later check would read
    // it as one.
    if is_single_file_type
        && fs::metadata(downloaded_path)
            .map_err(|e| ComponentFailure::io(FailureKind::Extract, downloaded_path, e))?
            .len()
            == 0
    {
        return Err(ComponentFailure::new(
            FailureKind::Install,
            "the store served an empty file",
        ));
    }
    if extract_dir.exists() {
        fs::remove_dir_all(extract_dir)
            .map_err(|e| ComponentFailure::io(FailureKind::Extract, extract_dir, e))?;
    }
    let extracted = download::extract_archive(downloaded_path, extract_dir);
    // A single-file component's download is the component file itself only
    // when `bsdtar` refused it as no archive it can read (libarchive bid no
    // format on it, or the listing's last line names the mtree reader with no
    // filter and every message is one of that reader's refusals) and the file
    // carries no archive signature: libarchive bids no format on a
    // truncated or header-damaged archive too, so its signature makes it
    // fail as an extract failure instead of being installed as the
    // component file.
    if is_single_file_type
        && let Err(failure) = &extracted
        && failure.refused_as_no_archive
        && !has_archive_magic(downloaded_path)
    {
        if install::is_directory_wallpaper(component) {
            return rebuilt_wallpaper(
                downloaded_path,
                install::ImageName::Served(served_name),
                component,
                temp_path,
            );
        }
        return Ok(Unpacked::RawFile(downloaded_path.to_path_buf()));
    }
    // The archive is spent either way; removing it now frees its space while
    // the extracted tree waits for the install slot.
    if let Err(e) = fs::remove_file(downloaded_path) {
        log::debug!(target: "cleanup", "failed to remove {downloaded_path:?}: {e}");
    }
    extracted?;
    // The steps below write into the tree, which an archive of read-only
    // entries would refuse; what they add gets its permissions at the end.
    if component.is_system {
        install::normalize_unpacked_permissions(extract_dir)?;
    }

    // The package must be a regular package of the component the store entry
    // claims before any install step touches the installed tree: kpackagetool6
    // follows every symlink in the package and blocks on a FIFO, and a copy
    // would read whatever a link points at. The package root's own metadata is
    // named first, so its refusal names the file rather than the link in it.
    install::verify_extracted_package(extract_dir)?;
    install::verify_package_tree(extract_dir, component.component_type)?;
    // A loose image carries no plugin id to compare; the rebuilt directory
    // keeps the installed metadata, and with it the installed id.
    if install::is_directory_wallpaper(component)
        && let Some(image) = install::loose_wallpaper_image(extract_dir)
        && let Some(image_name) = image.file_name()
    {
        return rebuilt_wallpaper(
            &image,
            install::ImageName::Member(image_name),
            component,
            temp_path,
        );
    }
    install::verify_package_plugin_id(extract_dir, component)?;
    match component.component_type.kpackage_type() {
        None => Ok(Unpacked::Direct(install::resolve_direct_source(
            extract_dir,
            component,
            new_version,
        )?)),
        Some(_) if component.component_type.has_direct_fallback() => {
            // `kpackagetool6` may write the component before the direct
            // fallback runs, so a package route that refuses on its own does
            // not fail the update. When no route can install, the pair
            // refuses here, before a backup exists.
            let package = install::prepare_package(extract_dir, component, new_version);
            if package.is_err() {
                install::resolve_direct_source(extract_dir, component, new_version)?;
            }
            Ok(Unpacked::Fallback {
                tree: extract_dir.to_path_buf(),
                package,
            })
        }
        Some(_) => Ok(Unpacked::Package(install::prepare_package(
            extract_dir,
            component,
            new_version,
        )?)),
    }
}

/// Builds the directory a wallpaper installed as one becomes around the image
/// its download holds, and hands it back as what the install swaps in.
fn rebuilt_wallpaper(
    image: &Path,
    image_name: install::ImageName<'_>,
    component: &InstalledComponent,
    temp_path: &Path,
) -> Result<Unpacked, ComponentFailure> {
    let tree = temp_path.join(format!("rebuilt-{}", component.directory_name));
    let kept_json = install::rebuild_wallpaper_dir(image, image_name, &component.path, &tree)?;
    Ok(Unpacked::RebuiltWallpaper { tree, kept_json })
}

/// Installs what [`unpack_download`] made ready. The run's temp dir, which
/// holds it, is removed when the update returns.
fn execute_installation(
    unpacked: &Unpacked,
    component: &InstalledComponent,
    new_version: &str,
    _slot: &InstallSlotGuard<'_>,
) -> Result<(), ComponentFailure> {
    match unpacked {
        Unpacked::RawFile(file) => install::install_raw_file(file, component),
        Unpacked::RebuiltWallpaper { tree, .. } => {
            install::install_wallpaper(tree, &component.path)
        }
        Unpacked::Direct(source) => install::install_direct(source, component),
        Unpacked::Package(package_dir) => install::install_prepared_package(package_dir, component),
        Unpacked::Fallback { tree, package } => {
            let installed = match package {
                Ok(package) => install::install_prepared_package(package, component),
                Err(refused) => {
                    log::warn!(
                        target: "install",
                        "{:?}: installing its files directly, the package could not be used: {}",
                        component.name,
                        refused.message_line(),
                    );
                    return install::install_direct(
                        &install::resolve_direct_source(tree, component, new_version)?,
                        component,
                    );
                }
            };
            match installed {
                Ok(()) => Ok(()),
                // A tool the timeout could not prove gone may still be writing
                // the tree, so nothing may be copied over it.
                Err(e) if e.process_may_still_run => Err(e),
                Err(e) => {
                    log::warn!(
                        target: "install",
                        "{:?}: falling back to a direct install: {}",
                        component.name,
                        e.message_line(),
                    );
                    install::install_direct(
                        &install::resolve_direct_source(tree, component, new_version)?,
                        component,
                    )
                }
            }
        }
    }
}

/// Checks the first bytes of a file for known archive format signatures.
///
/// A plain tar stores `ustar` 257 bytes in, so the probe reads a whole header
/// rather than only the leading magic.
fn has_archive_magic(path: &Path) -> bool {
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 263];
    let Ok(n) = file.read(&mut magic) else {
        return false;
    };
    if n < 2 {
        return false;
    }
    matches!(
        magic[..2],
        [0x1f, 0x8b]       // gzip
        | [b'P', b'K']     // zip
        | [b'B', b'Z']     // bzip2
    ) || (n >= 4 && magic[..4] == [0x28, 0xb5, 0x2f, 0xfd]) // zstd
        || (n >= 6 && magic[..6] == [0xfd, 0x37, 0x7a, 0x58, 0x5a, 0x00]) // xz
        || (n >= 262 && &magic[257..262] == b"ustar") // tar (ustar/gnu)
}

/// Writes the new version into the installed metadata, warning when it cannot.
fn patch_installed_metadata(update: &AvailableUpdate, _slot: &InstallSlotGuard<'_>) {
    let component = &update.installed;

    let installed_json = component.path.join("metadata.json");
    let installed_desktop = component.path.join("metadata.desktop");

    if component.component_type == ComponentType::SddmTheme {
        // An SDDM theme's `Version` was written into its section before the
        // swap (`resolve_direct_source`), so nothing is written into the
        // installed folder after it.
        return;
    }

    if install::is_regular_file(&installed_json) {
        patch_json_metadata(
            &installed_json,
            component.component_type,
            &update.latest_version,
        );
    } else if install::is_regular_file(&installed_desktop)
        && let Err(e) = install::patch_metadata_desktop(&installed_desktop, &update.latest_version)
    {
        log::warn!(target: "patch", "failed to update installed metadata.desktop: {}", e.message);
    }
}

/// Writes the new version into a rebuilt wallpaper's installed `metadata.json`,
/// warning when it cannot. The directory keeps its `metadata.desktop`, where it
/// has one, byte for byte.
fn patch_rebuilt_metadata(
    component: &InstalledComponent,
    new_version: &str,
    _slot: &InstallSlotGuard<'_>,
) {
    patch_json_metadata(
        &component.path.join("metadata.json"),
        component.component_type,
        new_version,
    );
}

/// Writes the new version into a `metadata.json`, warning when it cannot.
fn patch_json_metadata(path: &Path, component_type: ComponentType, new_version: &str) {
    if let Err(e) = install::patch_metadata(path, component_type, new_version) {
        log::warn!(target: "patch", "failed to update installed metadata: {}", e.message);
    }
}

fn write_registry_entry(
    update: &AvailableUpdate,
    _slot: &InstallSlotGuard<'_>,
) -> Result<(), ComponentFailure> {
    registry::update_registry_after_install(update).map_err(|e| {
        ComponentFailure::new(
            FailureKind::Registry,
            format!(
                "installed, but the KNewStuff registry could not be updated: {}",
                e.quoted()
            ),
        )
    })
}

fn verify_installed_version(
    update: &AvailableUpdate,
    _slot: &InstallSlotGuard<'_>,
) -> InstallOutcome {
    verify_installed_version_trusting(
        update,
        crate::paths::system_data_dirs(update.installed.is_system),
        &crate::paths::knewstuff_dir(),
        crate::paths::is_trusted_system_path,
    )
}

/// `system_roots`, `user_knewstuff` and `trusted` decide which registry the
/// version read uses, so a test can point a `--system` read at a trusted
/// fixture a tempdir root could never make pass the real trust check.
fn verify_installed_version_trusting(
    update: &AvailableUpdate,
    system_roots: &[PathBuf],
    user_knewstuff: &Path,
    trusted: fn(&Path) -> bool,
) -> InstallOutcome {
    let component = &update.installed;
    let expected = &update.latest_version;

    let actual = read_installed_version_trusting(component, system_roots, user_knewstuff, trusted);

    let verified = match &actual {
        Some(v) => normalize_version(v) == normalize_version(expected),
        None => false,
    };

    if verified {
        log::debug!(
            target: "verify",
            "{:?}: version {expected:?} confirmed",
            component.name,
        );
    } else if let Some(found) = actual.as_deref() {
        log::warn!(
            target: "verify",
            "{:?}: expected version {expected:?}, found {found:?}",
            component.name,
        );
    } else {
        log::warn!(
            target: "verify",
            "{:?}: expected version {expected:?}, found (unreadable)",
            component.name,
        );
    }

    InstallOutcome {
        verified,
        expected_version: expected.clone(),
        actual_version: actual,
    }
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the metadata path is store-controlled: Display prints a newline in it raw"
)]
fn read_installed_version_trusting(
    component: &InstalledComponent,
    system_roots: &[PathBuf],
    user_knewstuff: &Path,
    trusted: fn(&Path) -> bool,
) -> Option<String> {
    // For registry-only types, read from the KNewStuff registry the update
    // wrote: the user registry for a user component, the trusted system
    // registry for a system one.
    if component.component_type.registry_only() {
        return crate::registry::read_component_version_trusting(
            component,
            system_roots,
            user_knewstuff,
            trusted,
        );
    }

    // An SDDM theme's version lives in its `metadata.desktop` section alone.
    if component.component_type == ComponentType::SddmTheme {
        return install::sddm_metadata_value(&component.path, "Version");
    }

    // Try metadata.json first
    let json_path = component.path.join("metadata.json");
    if install::is_regular_file(&json_path) {
        if !install::metadata_size_ok(&json_path) {
            log::warn!(
                target: "verify",
                "ignoring {:?}: larger than the {}-byte metadata cap",
                json_path.as_os_str(),
                install::MAX_METADATA_BYTES
            );
        } else if let Ok(content) = fs::read_to_string(&json_path)
            && let Ok(meta) = serde_json::from_str::<crate::types::PackageMetadata>(&content)
            && let Some(v) = meta.version()
        {
            return Some(v.to_string());
        }
    }

    // Fall back to metadata.desktop
    let desktop_path = component.path.join("metadata.desktop");
    if install::is_regular_file(&desktop_path)
        && install::metadata_size_ok(&desktop_path)
        && let Ok(content) = fs::read_to_string(&desktop_path)
    {
        for line in content.lines() {
            if let Some(version) = line.strip_prefix("X-KDE-PluginInfo-Version=") {
                return Some(version.to_string());
            }
        }
    }

    None
}

/// Puts the backup back after a failed install, unless a process the failure
/// left behind may still be writing the component's tree.
///
/// A tool that survived the kill keeps the tree open; restoring over it would
/// mix the old and new trees under a writer, so the failure stands, names the
/// backup to restore from, and leaves it for the next run. The line names the
/// suspect the failure carries: the process a tool left holding its pipes,
/// where the wait saw the tool exit, and the tool itself otherwise.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the backup path is store-controlled: Display prints a newline in it raw"
)]
fn handle_installation_failure(
    backup_path: &Path,
    component: &InstalledComponent,
    original_error: &ComponentFailure,
    _slot: &InstallSlotGuard<'_>,
) -> Result<(), ComponentFailure> {
    if original_error.process_may_still_run {
        log::error!(
            target: "restore",
            "not restoring {:?}: a process the failed install started may still be writing it; the backup is at {backup_path:?}",
            component.name
        );
        let suspect = if original_error.kept_pipes_open {
            "a process it started"
        } else {
            "the tool that failed it"
        };
        return Err(ComponentFailure::new(
            FailureKind::Install,
            format!(
                "install failed ({}), and {suspect} may still be running; the backup was kept at {backup_path:?}",
                original_error.message
            ),
        ));
    }
    if let Err(restore_err) = restore_component(backup_path, &component.path) {
        log::error!(
            target: "restore",
            "failed to restore {:?} from its backup: {}",
            component.name,
            restore_err.message
        );
        Err(ComponentFailure::new(
            FailureKind::RestoreFailed,
            format!(
                "install failed ({}) and backup restore also failed ({})",
                original_error.message, restore_err.message
            ),
        ))
    } else {
        log::info!(target: "restore", "restored component from backup");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::install::tests::{run_child, write_script};
    use super::*;

    use crate::types::ComponentType;

    fn color_scheme(path: &Path) -> InstalledComponent {
        InstalledComponent {
            name: "Fake Scheme".to_string(),
            directory_name: "FakeScheme.colors".to_string(),
            version: "1.0".to_string(),
            component_type: ComponentType::ColorScheme,
            path: path.to_path_buf(),
            is_system: false,
            release_date: String::new(),
        }
    }

    /// Builds a tar of `format` at `dir/package` holding `file`.
    fn tar_holding(dir: &Path, format: &str, file: &str, content: &str) -> PathBuf {
        tar_holding_files(dir, format, &[(file, content)])
    }

    /// Builds a tar of `format` at `dir/package` holding `files`, each at its
    /// relative path.
    fn tar_holding_files(dir: &Path, format: &str, files: &[(&str, &str)]) -> PathBuf {
        let src = dir.join("src");
        let mut roots = std::collections::BTreeSet::new();
        for (relative, content) in files {
            let path = src.join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, content).unwrap();
            if let Some(root) = relative.split('/').next() {
                roots.insert(root.to_string());
            }
        }
        let archive = dir.join("package");
        let mut command = std::process::Command::new("tar");
        command
            .args(["--create", "--format", format, "--file"])
            .arg(&archive)
            .arg("--directory")
            .arg(&src);
        for root in &roots {
            command.arg(root);
        }
        let status = command.status().unwrap();
        assert!(status.success(), "tar failed building the fixture");
        archive
    }

    /// Installs `download` as the `component`, expecting `bsdtar`'s refusal to
    /// make it the component file itself.
    fn install_raw_download(download: &Path, component: &InstalledComponent, temp: &Path) {
        let unpacked = unpack_download(download, Ok("download"), component, "2.0", temp).unwrap();
        assert!(
            matches!(unpacked, Unpacked::RawFile(_)),
            "the download was not taken as the component file itself"
        );
        let slot = InstallSlot::new();
        execute_installation(&unpacked, component, "2.0", &slot.acquire()).unwrap();
    }

    #[test]
    fn a_plain_tar_color_scheme_installs_its_member_not_the_tar() {
        let root = tempfile::tempdir().unwrap();
        let archive = tar_holding(
            root.path(),
            "ustar",
            "Scheme.colors",
            "[Colors:View]\n# new\n",
        );
        let dest = root.path().join("installed/FakeScheme.colors");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        std::fs::write(&dest, "[Colors:View]\n# old\n").unwrap();
        let temp = root.path().join("work");
        std::fs::create_dir_all(&temp).unwrap();

        let component = color_scheme(&dest);
        let unpacked = unpack_download(&archive, Ok("download"), &component, "2.0", &temp).unwrap();
        let slot = InstallSlot::new();
        execute_installation(&unpacked, &component, "2.0", &slot.acquire()).unwrap();

        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "[Colors:View]\n# new\n"
        );
    }

    #[test]
    fn a_raw_color_scheme_installs_as_the_component_file() {
        let root = tempfile::tempdir().unwrap();
        let download = root.path().join("download");
        std::fs::write(&download, "[General]\nName=Raw\n").unwrap();
        let dest = root.path().join("installed/FakeScheme.colors");
        std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
        let temp = root.path().join("work");
        std::fs::create_dir_all(&temp).unwrap();

        install_raw_download(&download, &color_scheme(&dest), &temp);

        assert_eq!(
            std::fs::read_to_string(&dest).unwrap(),
            "[General]\nName=Raw\n"
        );
    }

    const MTREE_REFUSAL_CHILD: &str =
        "installer::tests::an_mtree_refusal_with_either_closing_line_installs_raw";

    /// A fake `bsdtar` whose listing answers with the mtree reader's refusal and
    /// closes its stderr with `bsdtar`'s delayed-error line, `delayed` being the
    /// dot an earlier release prints.
    fn mtree_refusal_bsdtar(delayed: &str) -> String {
        format!(
            "#!/bin/sh\nif [ \"$1\" = \"-t\" ]; then\n  printf 'Archive Format: mtree,  Compression: none\\n'\n  printf 'bsdtar: Missing type keyword in mtree specification\\nbsdtar: Error exit delayed from previous errors{delayed}\\n' >&2\n  exit 1\nfi\nexit 1\n"
        )
    }

    /// A download the mtree reader refuses installs as the color scheme file
    /// whichever spelling of `bsdtar`'s closing line the release prints.
    #[test]
    fn an_mtree_refusal_with_either_closing_line_installs_raw() {
        if std::env::var_os("PU_TEST_MTREE_REFUSAL").is_some() {
            let root = PathBuf::from(std::env::var("PU_TEST_ROOT").unwrap());
            let component = color_scheme(&root.join("installed/FakeScheme.colors"));
            std::fs::create_dir_all(component.path.parent().unwrap()).unwrap();
            let temp = root.join("work");
            std::fs::create_dir_all(&temp).unwrap();

            install_raw_download(&root.join("download"), &component, &temp);

            assert_eq!(
                std::fs::read_to_string(&component.path).unwrap(),
                "[General]\n"
            );
            std::fs::write(std::env::var_os("PU_TEST_CHILD_DONE").unwrap(), b"ok").unwrap();
            return;
        }

        for dot in ["", "."] {
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap();
            let bin = root.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            write_script(&bin.join("bsdtar"), &mtree_refusal_bsdtar(dot));
            std::fs::write(root.join("download"), "[General]\n").unwrap();
            let done = root.join("child-done");

            let output = run_child(
                MTREE_REFUSAL_CHILD,
                &bin,
                &[
                    ("PU_TEST_MTREE_REFUSAL", "1"),
                    ("PU_TEST_ROOT", root.to_str().unwrap()),
                    ("PU_TEST_CHILD_DONE", done.to_str().unwrap()),
                ],
            );
            assert!(
                output.status.success() && done.exists(),
                "the {dot:?} spelling failed ({}; body completed: {})\n--- stderr\n{}",
                output.status,
                done.exists(),
                String::from_utf8_lossy(&output.stderr),
            );
        }
    }

    /// A gzip cut short after its header: `bsdtar` bids gzip on it and refuses
    /// it as truncated, which is not its unrecognized-format answer.
    fn truncated_gzip(dir: &Path) -> PathBuf {
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("Scheme.colors"), "[Colors:View]\n# new\n").unwrap();
        let full = dir.join("package.tar.gz");
        let status = std::process::Command::new("tar")
            .args(["--create", "--gzip", "--file"])
            .arg(&full)
            .arg("--directory")
            .arg(&src)
            .arg("Scheme.colors")
            .status()
            .unwrap();
        assert!(status.success(), "tar failed building the gzip fixture");
        let bytes = std::fs::read(&full).unwrap();
        assert!(
            bytes.len() > 20,
            "the gzip fixture is only {} bytes",
            bytes.len()
        );
        let archive = dir.join("truncated.tar.gz");
        std::fs::write(&archive, &bytes[..20]).unwrap();
        archive
    }

    #[test]
    fn a_corrupt_archive_fails_extraction_instead_of_installing_its_bytes() {
        let root = tempfile::tempdir().unwrap();
        let archive = truncated_gzip(root.path());
        let dest = root.path().join("installed/FakeScheme.colors");
        let temp = root.path().join("work");
        std::fs::create_dir_all(&temp).unwrap();

        let result = unpack_download(&archive, Ok("download"), &color_scheme(&dest), "2.0", &temp);

        let failure = result.expect_err("a corrupt archive installed");
        assert_eq!(failure.kind, FailureKind::Extract, "{}", failure.message);
    }

    /// Builds a gzip stream of `content` at `dir/text.gz`.
    fn gzip_of(dir: &Path, content: &str) -> PathBuf {
        let src = dir.join("text");
        std::fs::write(&src, content).unwrap();
        let archive = dir.join("text.gz");
        let out = std::fs::File::create(&archive).unwrap();
        let status = std::process::Command::new("gzip")
            .arg("-c")
            .arg(&src)
            .stdout(out)
            .status()
            .unwrap();
        assert!(status.success(), "gzip failed building the fixture");
        archive
    }

    /// A gzip of a text `bsdtar` reads as an mtree specification both carries
    /// an archive signature and names the gzip filter in the listing's last
    /// line, so either keeps it an archive: it fails the component instead of
    /// installing its decompressed bytes as the component file.
    #[test]
    fn a_gzip_of_a_one_line_section_header_fails_the_extract() {
        let root = tempfile::tempdir().unwrap();
        let archive = gzip_of(root.path(), "[General]\n");
        let dest = root.path().join("installed/FakeScheme.colors");
        let temp = root.path().join("work");
        std::fs::create_dir_all(&temp).unwrap();

        let failure = unpack_download(&archive, Ok("download"), &color_scheme(&dest), "2.0", &temp)
            .expect_err("a gzip of a one-line section header installed as the component file");

        assert_eq!(failure.kind, FailureKind::Extract, "{}", failure.message);
    }

    /// One header block of a tar whose magic fields stay empty (a v7 header),
    /// its checksum computed over the block with the checksum field blanked.
    fn v7_header(name: &str, mode: u32, size: u64, kind: u8) -> [u8; 512] {
        let mut header = [0u8; 512];
        header[..name.len()].copy_from_slice(name.as_bytes());
        header[100..107].copy_from_slice(format!("{mode:07o}").as_bytes());
        header[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        header[136..147].copy_from_slice(b"00000000000");
        header[148..156].fill(b' ');
        header[156] = kind;
        let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
        header[148..154].copy_from_slice(format!("{sum:06o}").as_bytes());
        header[154] = 0;
        header[155] = b' ';
        header
    }

    fn push_padded(tar: &mut Vec<u8>, body: &[u8]) {
        tar.extend_from_slice(body);
        tar.resize(tar.len().div_ceil(512) * 512, 0);
    }

    /// A v7-shaped tar (its headers carry no `ustar` mark, only their checksums)
    /// holding one pax header that declares a GNU sparse 1.0 map and a 300-digit
    /// map line: the tar reader's sparse-map reader refuses that line with the
    /// `Line too long` the mtree reader prints too. `first` names a member ahead
    /// of the pax header, when the caller wants one.
    fn v7_sparse_tar(dir: &Path, first: Option<&str>) -> PathBuf {
        const PAX: &[u8] = b"22 GNU.sparse.major=1\n22 GNU.sparse.minor=0\n\
            28 GNU.sparse.name=a.colors\n26 GNU.sparse.realsize=10\n";
        let mut body = vec![b'1'; 300];
        body.push(b'\n');

        let mut tar = Vec::new();
        if let Some(name) = first {
            tar.extend_from_slice(&v7_header(name, 0o644, 0, b'0'));
        }
        tar.extend_from_slice(&v7_header("././@PaxHeader", 0, PAX.len() as u64, b'x'));
        push_padded(&mut tar, PAX);
        tar.extend_from_slice(&v7_header("a.colors", 0o644, body.len() as u64, b'0'));
        push_padded(&mut tar, &body);
        tar.extend_from_slice(&[0u8; 1024]);
        let archive = dir.join("v7sparse.tar");
        std::fs::write(&archive, &tar).unwrap();
        archive
    }

    /// The whole stderr a refused listing prints, in either spelling of
    /// `bsdtar`'s closing line: the releases before 3.8.7 end it with a dot.
    fn refused_listing(refusals: &str) -> [String; 2] {
        ["", "."]
            .map(|dot| format!("{refusals}\nbsdtar: Error exit delayed from previous errors{dot}"))
    }

    /// A refused tar whose answer is one of the mtree reader's messages fails
    /// as an extract: the listing names the tar reader, so the raw route does
    /// not take it.
    #[test]
    fn a_refused_tar_answering_like_the_mtree_reader_fails_the_extract() {
        let root = tempfile::tempdir().unwrap();
        let archive = v7_sparse_tar(root.path(), None);
        let dest = root.path().join("installed/FakeScheme.colors");
        let temp = root.path().join("work");
        std::fs::create_dir_all(&temp).unwrap();

        let failure = unpack_download(&archive, Ok("download"), &color_scheme(&dest), "2.0", &temp)
            .expect_err("a refused tar answering like the mtree reader installed as the component");

        assert_eq!(failure.kind, FailureKind::Extract, "{}", failure.message);
        let expected = refused_listing("bsdtar: Line too long");
        assert!(
            expected.contains(&failure.message),
            "the fixture is not the tar reader's refusal: {:?}",
            failure.message
        );
    }

    /// `bsdtar`'s unrecognized-format answer makes a download the component
    /// file only for a single-file type: every other type fails the extract.
    #[test]
    fn an_unrecognized_download_fails_the_extract_for_every_other_type() {
        for &component_type in ComponentType::all() {
            if matches!(
                component_type,
                ComponentType::ColorScheme | ComponentType::Wallpaper
            ) {
                continue;
            }
            let root = tempfile::tempdir().unwrap();
            let download = root.path().join("download");
            std::fs::write(&download, "[General]\nName=Raw\n").unwrap();
            let temp = root.path().join("work");
            std::fs::create_dir_all(&temp).unwrap();
            let component = InstalledComponent {
                name: "Fake".to_string(),
                directory_name: "Fake".to_string(),
                version: "1.0".to_string(),
                component_type,
                path: root.path().join("installed/Fake"),
                is_system: false,
                release_date: String::new(),
            };

            let failure = unpack_download(&download, Ok("download"), &component, "2.0", &temp)
                .expect_err("an unrecognized download was taken as the component itself");

            assert_eq!(
                failure.kind,
                FailureKind::Extract,
                "{component_type:?}: {}",
                failure.message
            );
            assert_eq!(
                failure.message, "bsdtar: Error opening archive: Unrecognized archive format",
                "{component_type:?}"
            );
        }
    }

    fn system_scheme_update(path: PathBuf, latest: &str, content_id: u64) -> AvailableUpdate {
        AvailableUpdate::builder(
            InstalledComponent::new(
                "Fake Scheme".to_string(),
                "FakeScheme.colors".to_string(),
                ComponentType::ColorScheme,
                path,
            )
            .with_version("1.0")
            .with_system(true),
            content_id,
            latest,
        )
        .download_url("https://example.test/dl")
        .release_date("2026-02-02")
        .build()
    }

    fn write_scheme_registry(registry_dir: &Path, version: &str, installed: &Path) {
        std::fs::create_dir_all(registry_dir).unwrap();
        std::fs::write(
            registry_dir.join("colorschemes.knsregistry"),
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<hotnewstuffregistry>
  <stuff category="112">
    <name>Fake Scheme</name>
    <version>{version}</version>
    <installedfile>{installed}</installedfile>
    <id>42</id>
  </stuff>
</hotnewstuffregistry>
"#,
                installed = installed.display(),
            ),
        )
        .unwrap();
    }

    /// The post-install version read for a `--system` registry-only component
    /// reads the trusted system registry the update wrote; a planted user
    /// registry entry naming the same component must not decide the outcome.
    #[test]
    fn a_system_registry_version_read_reports_the_update_verified() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let installed = PathBuf::from("/usr/share/color-schemes/FakeScheme.colors");
        let update = system_scheme_update(installed.clone(), "2.0", 42);

        let system = root.join("system");
        write_scheme_registry(&system.join("knewstuff3"), "2.0", &installed);
        let user = root.join("user-knewstuff3");
        write_scheme_registry(&user, "9.9", &installed);

        let outcome = verify_installed_version_trusting(
            &update,
            std::slice::from_ref(&system),
            &user,
            |_| true,
        );

        assert!(outcome.verified, "the update read as unverified");
        assert_eq!(outcome.actual_version.as_deref(), Some("2.0"));
    }

    fn user_scheme_update(path: PathBuf, latest: &str, content_id: u64) -> AvailableUpdate {
        AvailableUpdate::builder(
            InstalledComponent::new(
                "Fake Scheme".to_string(),
                "FakeScheme.colors".to_string(),
                ComponentType::ColorScheme,
                path,
            )
            .with_version("1.0"),
            content_id,
            latest,
        )
        .download_url("https://example.test/dl")
        .release_date("2026-02-02")
        .build()
    }

    /// The production version read supplies the run's own registry inputs: the
    /// user registry from `XDG_DATA_HOME` and the system roots from
    /// `XDG_DATA_DIRS`, whose user-owned entries the real trust check drops.
    #[test]
    fn the_production_version_read_takes_its_inputs_from_the_environment() {
        const CHILD: &str = "PU_TEST_VERSION_READ_CHILD";
        const ROOT: &str = "PU_TEST_VERSION_READ_ROOT";

        if std::env::var_os(CHILD).is_some() {
            crate::testutil::logs::capture_logs();
            let root = PathBuf::from(std::env::var(ROOT).unwrap());
            let share = root.join("share");
            let data = root.join("data");

            let user_path = root.join("installed/FakeScheme.colors");
            std::fs::create_dir_all(user_path.parent().unwrap()).unwrap();
            write_scheme_registry(&data.join("knewstuff3"), "2.0", &user_path);
            let slot = InstallSlot::new();
            let outcome = verify_installed_version(
                &user_scheme_update(user_path, "2.0", 42),
                &slot.acquire(),
            );
            assert!(
                outcome.verified,
                "the user registry under XDG_DATA_HOME was not read: {:?}",
                outcome.actual_version
            );

            let system_path = PathBuf::from("/usr/share/color-schemes/FakeScheme.colors");
            let outcome = verify_installed_version(
                &system_scheme_update(system_path, "2.0", 42),
                &slot.acquire(),
            );
            assert!(!outcome.verified);
            let logs = crate::testutil::logs::captured_logs();
            assert!(
                logs.iter().any(|line| line.starts_with("paths: ")
                    && line.contains(&share.display().to_string())),
                "the system roots did not come from XDG_DATA_DIRS: {logs:?}"
            );

            std::fs::write(root.join("done"), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("share")).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "installer::tests::the_production_version_read_takes_its_inputs_from_the_environment",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_DATA_DIRS", root.join("share"))
            .env(CHILD, "1")
            .env(ROOT, &root)
            .output()
            .unwrap();
        assert!(
            output.status.success() && root.join("done").exists(),
            "child failed ({}; body completed: {})\n--- stdout\n{}\n--- stderr\n{}",
            output.status,
            root.join("done").exists(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    /// A `--system` unpacked download gets the permissions every component
    /// type installs with: directories and executable files 0755, other
    /// regular files 0644, links untouched, no setuid, setgid or sticky bit; a
    /// user download keeps the modes extraction gave it.
    #[test]
    fn a_system_unpacked_download_gets_install_permissions_and_a_user_one_keeps_its_own() {
        use std::os::unix::fs::PermissionsExt as _;

        fn mode(path: &Path) -> u32 {
            std::fs::symlink_metadata(path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777
        }
        fn set_mode(path: &Path, bits: u32) {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).unwrap();
        }
        fn theme_component(path: &Path, is_system: bool) -> InstalledComponent {
            InstalledComponent {
                name: "IconTheme".to_string(),
                directory_name: "IconTheme".to_string(),
                version: "1.0".to_string(),
                component_type: ComponentType::IconTheme,
                path: path.to_path_buf(),
                is_system,
                release_date: String::new(),
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let theme = src.join("IconTheme");
        std::fs::create_dir_all(theme.join("sub")).unwrap();
        std::fs::write(theme.join("index.theme"), "[Icon Theme]\n").unwrap();
        std::fs::write(theme.join("sub/plain"), b"x").unwrap();
        std::fs::write(theme.join("sub/script.sh"), b"#!/bin/sh\n").unwrap();
        std::os::unix::fs::symlink("sub/plain", theme.join("link")).unwrap();
        set_mode(&theme, 0o0700);
        set_mode(&theme.join("sub"), 0o2777);
        set_mode(&theme.join("sub/plain"), 0o0600);
        set_mode(&theme.join("sub/script.sh"), 0o0700);
        let archive = dir.path().join("package");
        let status = std::process::Command::new("tar")
            .args(["--create", "--format", "ustar", "--file"])
            .arg(&archive)
            .arg("--directory")
            .arg(&src)
            .arg("IconTheme")
            .status()
            .unwrap();
        assert!(status.success(), "tar failed building the fixture");
        let system_archive = dir.path().join("package-system");
        std::fs::copy(&archive, &system_archive).unwrap();

        let user_dir = dir.path().join("user");
        std::fs::create_dir_all(&user_dir).unwrap();
        let user = theme_component(&dir.path().join("installed/IconTheme"), false);
        let unpacked = unpack_download(&archive, Ok("download"), &user, "2.0", &user_dir).unwrap();
        let Unpacked::Direct(super::install::DirectSource::Dir(user_source)) = unpacked else {
            panic!("an icon theme did not resolve to a directory");
        };
        assert_eq!(mode(&user_source), 0o700);
        assert_eq!(mode(&user_source.join("sub/plain")), 0o600);

        let system_dir = dir.path().join("system");
        std::fs::create_dir_all(&system_dir).unwrap();
        let system = theme_component(&dir.path().join("installed/IconTheme"), true);
        let unpacked =
            unpack_download(&system_archive, Ok("download"), &system, "2.0", &system_dir).unwrap();
        let Unpacked::Direct(super::install::DirectSource::Dir(source)) = unpacked else {
            panic!("an icon theme did not resolve to a directory");
        };
        for (path, bits) in [
            (source.clone(), 0o755),
            (source.join("sub"), 0o755),
            (source.join("sub/plain"), 0o644),
            (source.join("sub/script.sh"), 0o755),
        ] {
            assert_eq!(mode(&path), bits, "{path:?}");
        }
        assert!(
            std::fs::symlink_metadata(source.join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        let download = dir.path().join("download");
        std::fs::write(&download, "[Colors:View]\n").unwrap();
        set_mode(&download, 0o0600);
        let color = InstalledComponent {
            name: "Scheme".to_string(),
            directory_name: "Scheme.colors".to_string(),
            version: "1.0".to_string(),
            component_type: ComponentType::ColorScheme,
            path: dir.path().join("installed/Scheme.colors"),
            is_system: true,
            release_date: String::new(),
        };
        let unpacked =
            unpack_download(&download, Ok("download"), &color, "2.0", &system_dir).unwrap();
        let Unpacked::RawFile(file) = unpacked else {
            panic!("a raw color scheme was not a raw file");
        };
        assert_eq!(mode(&file), 0o644);

        let tree = dir.path().join("modes");
        std::fs::create_dir_all(tree.join("sticky")).unwrap();
        std::fs::write(tree.join("setuid"), b"x").unwrap();
        set_mode(&tree.join("sticky"), 0o1777);
        set_mode(&tree.join("setuid"), 0o6755);
        super::install::normalize_unpacked_permissions(&tree).unwrap();
        assert_eq!(mode(&tree.join("sticky")), 0o755);
        assert_eq!(mode(&tree.join("setuid")), 0o755);
    }

    const LATE_SETTINGS_CHILD: &str =
        "installer::tests::login_settings_changed_while_a_theme_waits_for_its_turn_are_kept";

    /// The settings a user picks while the theme waits for another component's
    /// install are in the updated folder.
    #[test]
    fn login_settings_changed_while_a_theme_waits_for_its_turn_are_kept() {
        let Some(root) = std::env::var_os("PU_TEST_ROOT").map(PathBuf::from) else {
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap();
            let done = root.join("done");
            let at = |name: &str| root.join(name).to_str().unwrap().to_string();
            std::fs::create_dir_all(root.join("tmp")).unwrap();
            let output = run_child(
                LATE_SETTINGS_CHILD,
                &root,
                &[
                    ("PU_TEST_ROOT", root.to_str().unwrap()),
                    ("HOME", &at("home")),
                    ("XDG_DATA_HOME", &at("data")),
                    ("XDG_CACHE_HOME", &at("cache")),
                    ("XDG_CONFIG_HOME", &at("config")),
                    ("TMPDIR", &at("tmp")),
                ],
            );
            assert!(
                output.status.success() && done.exists(),
                "child run failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };

        let theme = root.join("themes/t");
        std::fs::create_dir_all(&theme).unwrap();
        std::fs::write(
            theme.join("metadata.desktop"),
            "[SddmGreeterTheme]\nName=T\nVersion=0.1\n",
        )
        .unwrap();
        std::fs::write(
            theme.join("theme.conf.user"),
            "[General]\nbackground=a.png\n",
        )
        .unwrap();
        std::fs::write(theme.join("a.png"), b"FIRST").unwrap();
        let archive = tar_holding(
            &root,
            "ustar",
            "t/metadata.desktop",
            "[SddmGreeterTheme]\nName=T\nVersion=1\n",
        );
        let url = super::download::tests::serve_once(std::fs::read(archive).unwrap());
        let component = InstalledComponent::new("T", "t", ComponentType::SddmTheme, &theme);
        let update = AvailableUpdate::builder(component, 1, "2.0")
            .download_url(url)
            .build();
        let slot = InstallSlot::new();
        let sites = RecordSites::scan(false);
        let ledger = BackupLedger::default();
        let client = reqwest::blocking::Client::new();

        std::thread::scope(|scope| {
            let turn = slot.acquire();
            let updating = scope
                .spawn(|| update_component(&update, &client, &(), &ledger, &slot, &sites).is_ok());
            // The version is written into the unpacked theme as the last step
            // before the wait, so once it is there the theme is waiting.
            let unpacked = |entry: std::fs::DirEntry| {
                std::fs::read_to_string(entry.path().join("extract-t/t/metadata.desktop"))
                    .is_ok_and(|text| text.contains("Version=2.0"))
            };
            while !updating.is_finished()
                && !std::fs::read_dir(root.join("tmp"))
                    .unwrap()
                    .flatten()
                    .any(unpacked)
            {
                std::thread::yield_now();
            }
            std::fs::write(
                theme.join("theme.conf.user"),
                "[General]\nbackground=b.png\n",
            )
            .unwrap();
            std::fs::write(theme.join("b.png"), b"SECOND").unwrap();
            drop(turn);
            assert!(updating.join().unwrap(), "the update failed");
        });

        assert_eq!(
            std::fs::read_to_string(theme.join("metadata.desktop")).unwrap(),
            "[SddmGreeterTheme]\nName=T\nVersion=2.0\n"
        );
        assert_eq!(
            std::fs::read_to_string(theme.join("theme.conf.user")).unwrap(),
            "[General]\nbackground=b.png\n"
        );
        assert_eq!(std::fs::read(theme.join("b.png")).unwrap(), b"SECOND");
        std::fs::write(root.join("done"), b"ok").unwrap();
    }
}
