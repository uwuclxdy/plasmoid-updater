// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    fs::{self, File},
    io::{BufRead as _, Read, Write},
    os::unix::{
        fs::{MetadataExt as _, PermissionsExt as _},
        process::CommandExt as _,
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use nix::{
    sys::signal::{Signal, killpg},
    unistd::Pid,
};

use super::{
    ComponentFailure,
    install::{
        KILL_GRACE, REAP_BOUND, Route, join_readers_bounded, reap_within, run_with_timeout,
        spawn_reader,
    },
};
use crate::{AvailableUpdate, Event, FailureKind, Reporter};

const DOWNLOAD_TIMEOUT_SECS: u64 = 60;
const DOWNLOAD_BUFFER_SIZE: usize = 8192;
/// The cap on an unverified download whose entry advertises no known size: none
/// at all, or an advertised 0 counting as no size.
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
/// The most an archive may claim to unpack to before extraction is refused,
/// and the ceiling on the limit for any download.
const MAX_EXTRACTED_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// The most members an archive may hold before extraction is refused.
const MAX_EXTRACTED_MEMBERS: u64 = 100_000;
/// How far past twice its advertised size an unverified download may run, below
/// the [`MAX_EXTRACTED_BYTES`] ceiling: the store under-reports often enough (3
/// of 21 measurable no-MD5 entries served more than advertised plus a KiB) that
/// the limit carries a margin.
const ADVERTISED_SIZE_SLACK_BYTES: u64 = 1024 * 1024;
/// How long a `bsdtar` call (the listing or the extraction) may run before its
/// process group is killed. Extraction cost follows member count and directory
/// depth rather than archive size: a 99,000-member, 101 MB archive extracted in
/// 15-20 s, while a 12.8 MB archive of 3,000 nested directories took 65-77 s
/// (measured 2026-11-23 on an NVMe disk under heavy load). 120 s leaves the
/// measured slow shape room to finish; a slower disk or an archive of the
/// slowest per-member shape near the member cap can still overrun it. A hung
/// `bsdtar` costs the run the bound instead of the update lock.
const BSDTAR_TIMEOUT: Duration = Duration::from_secs(120);

fn bsdtar_timeout() -> Duration {
    // A unit test cannot wait out the production deadline, so it may shorten it.
    #[cfg(test)]
    {
        if let Some(millis) = std::env::var("PU_TEST_BSDTAR_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
        {
            return Duration::from_millis(millis);
        }
    }
    BSDTAR_TIMEOUT
}

/// The directory the run unpacks downloads into, read as bytes so a base that
/// is not valid Unicode survives; an empty `TMPDIR` counts as unset.
fn temp_base() -> PathBuf {
    std::env::var_os("TMPDIR")
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from("/tmp"), PathBuf::from)
}

/// Creates a temporary directory that is automatically cleaned up on drop.
pub(crate) fn create_temp_dir() -> Result<tempfile::TempDir, ComponentFailure> {
    let base = temp_base();
    tempfile::Builder::new()
        .prefix("plasmoid-updater-")
        .tempdir_in(&base)
        .map_err(|e| ComponentFailure::io(FailureKind::Install, &base, e))
}

/// Removes the download directories a killed run left in the temp dir.
///
/// Only a caller holding the run lock may call this: a directory with this
/// prefix is then necessarily dead, while a live run's own temp dir would be
/// exactly the same shape. Only directories this user owns are removed, so a
/// `--system` run under root leaves another user's directories alone: those
/// belong to a run whose lock this process does not hold.
pub(crate) fn remove_stale_temp_dirs() {
    sweep_stale_dirs(&temp_base(), nix::unistd::Uid::effective().as_raw());
}

#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the temp dir is quoted as data: Display prints a newline in it raw"
)]
fn sweep_stale_dirs(base: &Path, owner: u32) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let is_download_dir = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("plasmoid-updater-"));
        let owned = entry
            .metadata()
            .is_ok_and(|metadata| metadata.uid() == owner);
        if is_download_dir
            && owned
            && let Err(e) = remove_tree(&path)
        {
            log::warn!(target: "cleanup", "failed to remove stale temp dir {path:?}: {e}");
        }
    }
}

/// Removes a directory tree whose own modes may forbid deleting its entries.
///
/// Unlinking an entry needs write permission on the directory holding it, and
/// an archive keeps the modes it shipped, so a download extracted with a
/// read-only directory inside would otherwise outlive every sweep.
fn remove_tree(path: &Path) -> std::io::Result<()> {
    grant_owner_access(path);
    fs::remove_dir_all(path)
}

/// Gives its owner write access to every directory below `path`, which is what
/// removing their entries takes.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the extracted path is store-controlled: Display prints a newline in it raw"
)]
fn grant_owner_access(path: &Path) {
    // A link is removed as its parent's entry and never walked: its target is
    // not this run's to change.
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    let mode = metadata.mode() & 0o7777;
    if mode & 0o700 != 0o700
        && let Err(e) = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700))
    {
        log::debug!(target: "cleanup", "failed to make {path:?} removable: {e}");
    }
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        grant_owner_access(&entry.path());
    }
}

/// The bytes a download may write before it is refused.
///
/// A verified download is bounded by the extraction cap: nothing past it could
/// be unpacked. An unverified one is bounded by twice the size its entry
/// advertised plus a margin for the store's under-reporting, never above
/// [`MAX_EXTRACTED_BYTES`], and falls back to [`MAX_DOWNLOAD_BYTES`] when no
/// size is advertised either, an advertised 0 counting as no size.
fn download_limit(checksum: Option<&str>, advertised: Option<u64>) -> u64 {
    match (checksum, advertised) {
        (Some(_), _) => MAX_EXTRACTED_BYTES,
        (None, Some(size)) if size > 0 => size
            .saturating_mul(2)
            .saturating_add(ADVERTISED_SIZE_SLACK_BYTES)
            .min(MAX_EXTRACTED_BYTES),
        (None, _) => MAX_DOWNLOAD_BYTES,
    }
}

/// The file name the store serves a download under: the last path segment of
/// its URL, its `?query` and `#fragment` dropped and its `%xx` escapes
/// decoded; a URL naming no path segment names nothing. `Err` carries the
/// segment as the store spelled it when its escapes do not decode to UTF-8: a
/// name the install refuses wherever it would put it in the tree. The name
/// need not be a file name; the install step refuses it where it would name
/// the component's own file.
pub(super) fn served_file_name(url: &str) -> Result<String, String> {
    let end = url.find(['?', '#']).unwrap_or(url.len());
    let path = match url[..end].split_once("://") {
        Some((_, rest)) => rest.find('/').map_or("", |slash| &rest[slash..]),
        None => &url[..end],
    };
    decode_percent(path.rsplit_once('/').map_or(path, |(_, name)| name))
}

/// The text after the last '/' in `url`, query included, as the store spelled
/// it, for a temp file whose name nothing else reads.
fn raw_served_name(url: &str) -> &str {
    url.rsplit_once('/').map_or(url, |(_, name)| name)
}

/// `name` with every `%xx` escape decoded; an escape that is not two hex
/// digits stays as it is. `Err` is `name` itself when the decoded bytes are
/// not UTF-8.
fn decode_percent(name: &str) -> Result<String, String> {
    fn hex(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
    let bytes = name.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let escaped = if bytes[index] == b'%' && index + 2 < bytes.len() {
            hex(bytes[index + 1])
                .zip(hex(bytes[index + 2]))
                .map(|(high, low)| high * 16 + low)
        } else {
            None
        };
        match escaped {
            Some(byte) => {
                decoded.push(byte);
                index += 3;
            }
            None => {
                decoded.push(bytes[index]);
                index += 1;
            }
        }
    }
    String::from_utf8(decoded).map_err(|_| name.to_string())
}

/// Downloads a package with optional checksum verification, emitting
/// [`Event::Downloading`] through `reporter` as chunks arrive: the event's
/// `name` is the component's display name and its `id` the installed path.
///
/// A download without an advertised MD5 is logged as unverified and capped at
/// twice its advertised size plus a margin, never above [`MAX_EXTRACTED_BYTES`],
/// or at [`MAX_DOWNLOAD_BYTES`] when no size is given, an advertised 0 counting
/// as none; a verified one is capped at [`MAX_EXTRACTED_BYTES`]. Reading past
/// the cap is a download failure.
///
/// The component's directory name namespaces the download file, preventing
/// filename collisions when multiple components download in parallel.
pub(crate) fn download_package(
    update: &AvailableUpdate,
    client: &reqwest::blocking::Client,
    temp_path: &Path,
    reporter: &dyn Reporter,
) -> Result<PathBuf, ComponentFailure> {
    let component = &update.installed;
    let url = &update.download_url;
    // The temp file only needs a name no parallel download shares; the
    // component's own name is decoded where it is used.
    let file_name = raw_served_name(url);

    let dest = temp_path.join(format!("{}_{file_name}", component.directory_name));
    let limit = download_limit(update.checksum.as_deref(), update.download_size);

    if update.checksum.is_none() {
        log::warn!(
            target: "download",
            "{:?}: the store advertises no checksum, so the download is unverified and capped at {limit} bytes",
            component.name,
        );
    }

    let response = client
        .get(url)
        .timeout(Duration::from_secs(DOWNLOAD_TIMEOUT_SECS))
        .send()
        .map_err(|e| {
            ComponentFailure::new(FailureKind::Download, format!("request failed: {e}"))
        })?;

    if !response.status().is_success() {
        return Err(ComponentFailure::new(
            FailureKind::Download,
            format!("http status {}", response.status()),
        ));
    }

    let total = response.content_length();
    if let Some(length) = total
        && length > limit
    {
        return Err(ComponentFailure::new(
            FailureKind::Download,
            format!("the download advertises {length} bytes, over the {limit}-byte limit"),
        ));
    }

    let mut file =
        File::create(&dest).map_err(|e| ComponentFailure::io(FailureKind::Download, &dest, e))?;
    let mut hasher = md5::Context::new();

    let mut reader = response;
    let mut buffer = [0u8; DOWNLOAD_BUFFER_SIZE];
    let mut received: u64 = 0;
    let id = component.event_id();

    loop {
        let bytes_read = reader.read(&mut buffer).map_err(|e| {
            ComponentFailure::new(FailureKind::Download, format!("read error: {e}"))
        })?;

        if bytes_read == 0 {
            break;
        }

        let chunk = &buffer[..bytes_read];
        hasher.consume(chunk);
        file.write_all(chunk)
            .map_err(|e| ComponentFailure::io(FailureKind::Download, &dest, e))?;

        received += bytes_read as u64;
        if received > limit {
            fs::remove_file(&dest).ok();
            return Err(ComponentFailure::new(
                FailureKind::Download,
                format!("the download exceeded the {limit}-byte limit"),
            ));
        }
        reporter.event(&Event::Downloading {
            name: component.name.clone(),
            id: id.clone(),
            bytes: received,
            total,
        });
    }

    // verify checksum if provided
    if let Some(expected) = update.checksum.as_deref() {
        let actual = format!("{:x}", hasher.finalize());
        if actual != expected.to_lowercase() {
            fs::remove_file(&dest).ok();
            return Err(ComponentFailure::new(
                FailureKind::Checksum,
                format!("checksum mismatch: expected {expected:?}, got {actual}"),
            ));
        }
        log::debug!(target: "checksum", "verified md5 for {file_name:?}");
    }

    Ok(dest)
}

/// Caps an extraction listing as its lines arrive.
struct ListingBudget {
    bytes: u64,
    members: u64,
}

impl ListingBudget {
    fn new() -> Self {
        Self {
            bytes: 0,
            members: 0,
        }
    }

    /// Counts one listed member, refusing as soon as either cap is crossed.
    fn add(&mut self, line: &str) -> Result<(), ComponentFailure> {
        self.members += 1;
        if let Some(size) = member_size(line) {
            self.bytes = self.bytes.saturating_add(size);
        }
        if self.bytes > MAX_EXTRACTED_BYTES {
            return Err(ComponentFailure::new(
                FailureKind::Extract,
                format!("the archive unpacks to over the {MAX_EXTRACTED_BYTES}-byte cap"),
            ));
        }
        if self.members > MAX_EXTRACTED_MEMBERS {
            return Err(ComponentFailure::new(
                FailureKind::Extract,
                format!("the archive holds more than the {MAX_EXTRACTED_MEMBERS}-member cap"),
            ));
        }
        Ok(())
    }
}

/// The size column of one `bsdtar -tvf` line.
fn member_size(line: &str) -> Option<u64> {
    line.split_whitespace().nth(4)?.parse().ok()
}

/// Ends a listing that is not to finish on its own: kills the whole process
/// group, reaps the child within [`REAP_BOUND`] and drains its stderr within
/// [`KILL_GRACE`]; a reader still holding the pipe when the grace runs out is
/// left detached.
fn end_listing(
    child: &mut std::process::Child,
    group: Pid,
    stderr_reader: Option<std::thread::JoinHandle<Vec<u8>>>,
) {
    let _ = killpg(group, Signal::SIGKILL);
    drop(reap_within(child, REAP_BOUND));
    if let Some(reader) = stderr_reader {
        drop(join_readers_bounded(
            vec![reader],
            Instant::now() + KILL_GRACE,
        ));
    }
}

/// The listing's failure when the deadline killed it.
fn listing_timeout(timeout: Duration) -> ComponentFailure {
    ComponentFailure::new(
        FailureKind::Extract,
        format!("bsdtar timed out after {} s", timeout.as_secs()),
    )
}

/// The exact refusal `bsdtar -t` prints for a file libarchive bids no format
/// on.
const UNRECOGNIZED_FORMAT: &str = "bsdtar: Error opening archive: Unrecognized archive format";

/// The line `bsdtar` adds once a listing that printed warnings has ended:
/// libarchive 3.8.7 dropped the dot 3.8.6 and the earlier releases end it with
/// (`tar/bsdtar.c` at the release tags).
const ERROR_EXIT_DELAYED: [&str; 2] = [
    "bsdtar: Error exit delayed from previous errors",
    "bsdtar: Error exit delayed from previous errors.",
];

/// The closing line `bsdtar -tvv` prints for the mtree reader refusing the
/// download it bid on, with no filter decoding it: the one answer the raw route
/// takes as an mtree refusal.
const MTREE_TRAILER: &str = "Archive Format: mtree,  Compression: none";

/// Whether `line` is the closing line `bsdtar -tvv` prints after a listing whose
/// open succeeded: the archive format libarchive's bid chose and the filter it
/// opened. It is printed after every member line, so it is the listing's last
/// line, and a newline inside one member's own name cannot stand in for it.
fn is_listing_trailer(line: &str) -> bool {
    let line = line.strip_suffix('\n').unwrap_or(line);
    line.starts_with("Archive Format: ") && line.contains(",  Compression: ")
}

/// Every message the mtree reader prints for a download it read as an mtree
/// specification and refused, as the fixed head and tail of the line around the
/// value the message interpolates: the `archive_set_error` strings of
/// `archive_read_support_format_mtree.c` and `archive_pack_dev.c` in the tagged
/// sources of libarchive 3.6.2, 3.7.2, 3.7.4, 3.7.7, 3.8.1, 3.8.5, 3.8.8 and
/// 3.8.11, the releases read. The tar reader prints `Line too long` too
/// (`archive_read_support_format_tar.c`), so the messages alone decide nothing:
/// [`refused_as_mtree`] reads the listing's closing line beside them.
/// Left out: the allocation and programmer-error messages, which are the
/// parser failing rather than the specification refused, and the "Can't open",
/// "Could not fstat", "different type" and "Can't read" ones only a file the
/// reader's `checkfs` option opens reaches, which `bsdtar` never turns on.
/// Also left out: `Non-printable character 0x%02X`, which 3.8.11's reader sets
/// and then replaces with `Can't parse line <n>` before returning, so `bsdtar`
/// never prints it (measured 2026-12-10 on libarchive 3.8.11).
const MTREE_REFUSALS: &[(&str, &str)] = &[
    ("Missing type keyword in mtree specification", ""),
    ("Can't parse line ", ""),
    ("Line too long", ""),
    ("/unset shall not contain `='", ""),
    ("Malformed attribute \"", ")"),
    ("Symbolic or non-octal mode \"", " unsupported"),
    ("Unrecognized file type \"", "\"; assuming \"file\""),
    ("Unrecognized key ", ""),
    ("incorrect digest length, ignoring", ""),
    ("invalid digest data, ignoring", ""),
    ("Unknown format `", "'"),
    ("Missing number", ""),
    ("Too many arguments", ""),
    ("Not enough arguments", ""),
    ("invalid major number", ""),
    ("invalid minor number", ""),
    ("too many fields for format", ""),
    ("invalid unit number", ""),
    ("invalid subunit number", ""),
];

/// Whether a listing failure is the mtree reader refusing the download it bid
/// on: the listing's last line names the mtree reader with no filter, and every
/// stderr line is one of [`MTREE_REFUSALS`], after dropping
/// [`ERROR_EXIT_DELAYED`] when it ends them, in either spelling. The tar reader
/// prints `Line too long` too, and a compressed stream of mtree text prints the
/// same message through its filter, so a reader or filter of its own in that
/// line keeps the extract failure. A line-level refusal (`Can't parse line`,
/// `Line too long`, `/unset`) closes `Archive Format: (null)`, so it keeps the
/// extract failure too.
fn refused_as_mtree(detail: &str, trailer: Option<&str>) -> bool {
    if trailer != Some(MTREE_TRAILER) {
        return false;
    }
    let mut lines: Vec<&str> = detail.lines().collect();
    if lines
        .last()
        .is_some_and(|line| ERROR_EXIT_DELAYED.contains(line))
    {
        lines.pop();
    }
    !lines.is_empty()
        && lines.into_iter().all(|line| {
            line.strip_prefix("bsdtar: ").is_some_and(|message| {
                MTREE_REFUSALS.iter().any(|&(head, tail)| {
                    message.len() >= head.len() + tail.len()
                        && message.starts_with(head)
                        && message.ends_with(tail)
                })
            })
        })
}

/// Lists `archive_path`, capping what its lines add up to.
///
/// The tool runs in a process group of its own, and the whole group is killed
/// at `timeout`. The listing's pipe can still stay open past that kill: a
/// `bsdtar` hanging before its first line holds its own write end, and a
/// descendant that left the group holds a copy of it. So the lines are read on
/// a thread of their own, and the caller waits for each only until the
/// deadline.
///
/// A file `bsdtar` refuses as no archive it can read is returned with
/// [`ComponentFailure::refused_as_no_archive`] set: libarchive bid no format on
/// it ([`UNRECOGNIZED_FORMAT`]), or the listing's closing line is
/// [`MTREE_TRAILER`] and every message is one of [`MTREE_REFUSALS`]. The listing
/// runs with `-vv` for that closing line; being the listing's last line, it is
/// held out of the member budget.
fn list_archive(archive_path: &Path, timeout: Duration) -> Result<(), ComponentFailure> {
    let mut budget = ListingBudget::new();
    let mut child = Command::new("bsdtar")
        // Numeric owners keep the size in the same column whatever user and
        // group names the archive itself carries; `-vv` adds the closing line
        // naming the reader and filter the listing used.
        .args(["-t", "-vv", "--numeric-owner", "-f"])
        .arg(archive_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| {
            ComponentFailure::new(FailureKind::Extract, format!("failed to run bsdtar: {e}"))
        })?;
    let group = Pid::from_raw(child.id().cast_signed());

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(ComponentFailure::new(
            FailureKind::Extract,
            "bsdtar produced no listing stream",
        ));
    };
    let stderr_reader = child.stderr.take().map(spawn_reader);

    // A listing line carries an untrusted member path, and a pax path of 1 MiB
    // lists as one line, so the reader may hold only three lines (two queued,
    // one waiting to be sent) beyond the line the budget is judging and the
    // held closing line, which carries no member path.
    let (sender, lines) = mpsc::sync_channel(2);
    std::thread::spawn(move || {
        let mut listing = std::io::BufReader::new(stdout);
        loop {
            let mut line = Vec::new();
            let sent = match listing.read_until(b'\n', &mut line) {
                Ok(0) => return,
                Ok(_) => sender.send(Ok(line)),
                Err(e) => sender.send(Err(e)),
            };
            if sent.is_err() {
                return;
            }
        }
    });

    let deadline = Instant::now() + timeout;
    // A member line starts with its mode column, so only `bsdtar`'s closing
    // report is trailer-shaped: that line alone is held back from the budget,
    // and counted if another line follows it.
    let mut held: Option<String> = None;
    let mut trailer: Option<String> = None;
    let refusal = loop {
        match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(line)) => {
                let line = String::from_utf8_lossy(&line);
                if let Some(previous) = held.take()
                    && let Err(e) = budget.add(&previous)
                {
                    break Some(e);
                }
                if is_listing_trailer(&line) {
                    held = Some(line.into_owned());
                } else if let Err(e) = budget.add(&line) {
                    break Some(e);
                }
            }
            Ok(Err(e)) => {
                break Some(ComponentFailure::new(
                    FailureKind::Extract,
                    format!("failed to read the archive listing: {e}"),
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                if let Some(last) = held.take() {
                    trailer = Some(last.trim_end_matches('\n').to_string());
                }
                break None;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                end_listing(&mut child, group, stderr_reader);
                return Err(listing_timeout(timeout));
            }
        }
    };
    drop(lines);

    if let Some(failure) = refusal {
        end_listing(&mut child, group, stderr_reader);
        return Err(failure);
    }

    // A listing can end its stdout and still hold on, so the child keeps the
    // same deadline: one that outlives it is a hung call like any other.
    let reaped = match reap_within(
        &mut child,
        deadline.saturating_duration_since(Instant::now()),
    ) {
        Ok(reaped) => reaped,
        Err(e) => {
            end_listing(&mut child, group, stderr_reader);
            return Err(ComponentFailure::new(
                FailureKind::Extract,
                format!("failed to wait for bsdtar: {e}"),
            ));
        }
    };
    if !reaped {
        end_listing(&mut child, group, stderr_reader);
        return Err(listing_timeout(timeout));
    }
    let status = child.wait().map_err(|e| {
        ComponentFailure::new(
            FailureKind::Extract,
            format!("failed to wait for bsdtar: {e}"),
        )
    })?;
    // A descendant of a tool that already exited can still hold the pipe open,
    // so the drain is bounded like the readers of a killed group.
    let stderr = stderr_reader.map_or_else(Vec::new, |reader| {
        let (mut drained, _) = join_readers_bounded(vec![reader], Instant::now() + KILL_GRACE);
        drained.pop().unwrap_or_default()
    });
    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        let detail = stderr.trim();
        let mut failure = ComponentFailure::new(
            FailureKind::Extract,
            if detail.is_empty() {
                crate::error::command_failure("bsdtar", &status)
            } else {
                detail.to_string()
            },
        );
        // The download can be the component file itself when the listing
        // refused it as no archive it can read: libarchive bid no format on
        // it, or the listing's last line names the mtree reader with no filter
        // and every message is one of its refusals.
        failure.refused_as_no_archive =
            detail == UNRECOGNIZED_FORMAT || refused_as_mtree(detail, trailer.as_deref());
        return Err(failure);
    }
    Ok(())
}

/// The extract stage's kind for a failure the shared timeout helper reports as
/// an install failure.
fn extraction_failure(failure: ComponentFailure) -> ComponentFailure {
    let mut extract = ComponentFailure::new(FailureKind::Extract, failure.message);
    extract.process_may_still_run = failure.process_may_still_run;
    extract
}

/// Extracts a package archive to the destination directory using `bsdtar`.
///
/// The archive is listed first, one line at a time: as soon as the members add
/// up past [`MAX_EXTRACTED_BYTES`] or the archive holds more than
/// [`MAX_EXTRACTED_MEMBERS`], the listing child is killed and nothing is
/// written, so a hostile archive cannot fill the disk or hold its whole
/// listing in memory.
///
/// Both `bsdtar` calls run under [`BSDTAR_TIMEOUT`], each in a process group of
/// its own, so a hung tool fails the component as an extract failure naming the
/// bound instead of holding the update lock, and the call waits on its pipes no
/// longer than the kill grace.
pub(crate) fn extract_archive(archive_path: &Path, dest: &Path) -> Result<(), ComponentFailure> {
    let timeout = bsdtar_timeout();
    list_archive(archive_path, timeout)?;

    fs::create_dir_all(dest).map_err(|e| ComponentFailure::io(FailureKind::Extract, dest, e))?;

    let mut command = Command::new("bsdtar");
    command.arg("-xf").arg(archive_path).arg("-C").arg(dest);
    let output = run_with_timeout(&mut command, Route::Direct, timeout, "bsdtar")
        .map_err(extraction_failure)?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = if stderr.trim().is_empty() {
            crate::error::command_failure("bsdtar", &output.status)
        } else {
            stderr.trim().to_string()
        };
        return Err(ComponentFailure::new(FailureKind::Extract, detail));
    }

    Ok(())
}

#[cfg(test)]
pub(in crate::installer) mod tests {

    use super::*;
    use crate::types::{ComponentType, InstalledComponent};

    /// Builds a plain `ustar` archive at `archive` holding `files`.
    fn write_archive(archive: &Path, files: &[(&str, &str)]) {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(&src).unwrap();
        let mut command = Command::new("tar");
        command
            .args(["--create", "--format=ustar", "--file"])
            .arg(archive)
            .arg("--directory")
            .arg(&src);
        for (name, content) in files {
            std::fs::write(src.join(name), content).unwrap();
            command.arg(name);
        }
        let status = command.status().unwrap();
        assert!(status.success(), "tar failed building the fixture archive");
    }

    fn update_fixture(url: &str, checksum: Option<&str>, size: Option<u64>) -> AvailableUpdate {
        AvailableUpdate {
            installed: InstalledComponent {
                name: "Fake Scheme".to_string(),
                directory_name: "FakeScheme.colors".to_string(),
                version: "1.0".to_string(),
                component_type: ComponentType::ColorScheme,
                path: PathBuf::from("/nonexistent/FakeScheme.colors"),
                is_system: false,
                release_date: String::new(),
            },
            content_id: 1,
            latest_version: "2.0".to_string(),
            download_url: url.to_string(),
            store_url: String::new(),
            release_date: String::new(),
            checksum: checksum.map(str::to_string),
            download_size: size,
        }
    }

    /// Serves `body` once over HTTP on a loopback port and returns its URL.
    pub(in crate::installer) fn serve_once(body: Vec<u8>) -> String {
        serve_with_length(body, true)
    }

    /// Serves `body` once, declaring its `Content-Length` or sending it
    /// close-delimited (no length header) as a chunked or streaming store would.
    fn serve_with_length(body: Vec<u8>, declare_length: bool) -> String {
        use std::io::{Read as _, Write as _};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || {
            let Ok((mut stream, _)) = listener.accept() else {
                return;
            };
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request);
            let head = if declare_length {
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
            } else {
                "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_string()
            };
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&body);
        });
        format!("http://127.0.0.1:{port}/package.tar.gz")
    }

    #[test]
    fn an_unverified_download_is_capped_at_its_advertised_size_and_warns() {
        use crate::testutil::logs::{capture_logs, captured_logs};

        capture_logs();
        let client = reqwest::blocking::Client::new();
        let dir = tempfile::tempdir().unwrap();

        // Control: the same body under a limit that covers it is accepted, so
        // the failure below is the limit and not the fixture.
        let accepted_url = serve_once(vec![0u8; 4096]);
        let accepted = download_package(
            &update_fixture(&accepted_url, None, Some(4096)),
            &client,
            dir.path(),
            &(),
        );
        assert!(accepted.is_ok(), "{accepted:?}");

        let capped_url = serve_once(vec![0u8; 2 * 1024 * 1024]);
        let refusal = download_package(
            &update_fixture(&capped_url, None, Some(1024)),
            &client,
            dir.path(),
            &(),
        )
        .expect_err("an unverified download ran past its advertised size");
        assert_eq!(refusal.kind, FailureKind::Download);
        assert!(refusal.message.contains("limit"), "{}", refusal.message);

        let lines = captured_logs();
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("download: ") && line.contains("unverified")),
            "an unverified download was not reported: {lines:?}"
        );
    }

    /// A store entry sizing its download at 0 is capped as one with no size at
    /// all: the 2 MiB body unpacks under the no-size cap and the warning names
    /// that cap, where a twice-zero cap would have refused it at 1 MiB.
    #[test]
    fn an_unverified_download_sized_at_zero_is_capped_at_the_no_size_limit() {
        use crate::testutil::logs::{capture_logs, captured_logs};

        let dir = tempfile::tempdir().unwrap();
        let payload = "c".repeat(2 * 1024 * 1024);
        let archive = dir.path().join("FakeScheme.colors.tar");
        write_archive(&archive, &[("FakeScheme.colors", payload.as_str())]);
        let body = std::fs::read(&archive).unwrap();
        assert!(
            body.len() > 1024 * 1024,
            "the fixture is {} bytes, not past the 1 MiB cap a 0 would give it",
            body.len()
        );
        let url = serve_once(body);

        capture_logs();
        let client = reqwest::blocking::Client::new();
        let downloaded = download_package(
            &update_fixture(&url, None, Some(0)),
            &client,
            dir.path(),
            &(),
        )
        .expect("an unverified download whose entry sizes it at 0 was refused");

        let dest = dir.path().join("out");
        extract_archive(&downloaded, &dest).expect("the downloaded archive did not extract");
        assert_eq!(
            std::fs::read_to_string(dest.join("FakeScheme.colors")).unwrap(),
            payload,
            "the downloaded package did not unpack as the scheme"
        );

        let lines = captured_logs();
        let warning = format!(
            "the store advertises no checksum, so the download is unverified and capped at \
             {MAX_DOWNLOAD_BYTES} bytes"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("download: ") && line.ends_with(&warning)),
            "the unverified warning did not name the no-size cap ({MAX_DOWNLOAD_BYTES} bytes): \
             {lines:?}"
        );
    }

    #[test]
    fn an_archive_unpacking_past_the_cap_is_refused() {
        let mut budget = ListingBudget::new();
        let refusal = budget
            .add("-rw-r--r--  0 0 0 3000000000 Nov  2 10:00 big")
            .unwrap_err();
        assert_eq!(refusal.kind, FailureKind::Extract);
        assert!(refusal.message.contains("cap"), "{}", refusal.message);

        // Control: a listing under the cap passes.
        let mut control = ListingBudget::new();
        control
            .add("-rw-r--r--  0 0 0 1024 Nov  2 10:00 small")
            .unwrap();
    }

    /// The streaming branch bounds a body that advertises no length: the
    /// `Content-Length` refusal never runs for it.
    #[test]
    fn a_download_past_its_limit_without_a_length_header_is_refused() {
        let client = reqwest::blocking::Client::new();
        let dir = tempfile::tempdir().unwrap();

        // Control: a close-delimited body under the limit is accepted, so the
        // refusal below is the limit and not the missing header.
        let accepted_url = serve_with_length(vec![0u8; 1024], false);
        let accepted = download_package(
            &update_fixture(&accepted_url, None, Some(4096)),
            &client,
            dir.path(),
            &(),
        );
        assert!(accepted.is_ok(), "{accepted:?}");

        let capped_url = serve_with_length(vec![0u8; 2 * 1024 * 1024], false);
        let refusal = download_package(
            &update_fixture(&capped_url, None, Some(1024)),
            &client,
            dir.path(),
            &(),
        )
        .expect_err("a close-delimited download ran past its advertised size");
        assert_eq!(refusal.kind, FailureKind::Download);
    }

    /// Builds a `tar.gz` at `dir/many.tar.gz` holding `count` empty members
    /// named `f`.
    fn archive_holding_members(dir: &Path, count: usize) -> PathBuf {
        let src = dir.join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("f"), b"").unwrap();
        let names = dir.join("names");
        std::fs::write(&names, "f\n".repeat(count)).unwrap();
        let archive = dir.join("many.tar.gz");
        let status = std::process::Command::new("tar")
            .args(["--create", "--gzip", "--file"])
            .arg(&archive)
            .arg("--directory")
            .arg(&src)
            .arg("--files-from")
            .arg(&names)
            .status()
            .unwrap();
        assert!(status.success(), "tar failed building the fixture archive");
        archive
    }

    #[test]
    fn an_archive_with_more_members_than_the_cap_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive_holding_members(dir.path(), MAX_EXTRACTED_MEMBERS as usize + 1);

        let dest = dir.path().join("out");
        let refusal = extract_archive(&archive, &dest).unwrap_err();

        assert_eq!(refusal.kind, FailureKind::Extract);
        assert!(refusal.message.contains("cap"), "{}", refusal.message);
        assert!(
            !dest.join("f").exists(),
            "the over-cap archive was extracted"
        );
    }

    /// The listing's closing line is not a member: an archive holding exactly
    /// the cap's members still lists.
    #[test]
    fn an_archive_at_the_member_cap_still_lists() {
        let dir = tempfile::tempdir().unwrap();
        let archive = archive_holding_members(dir.path(), MAX_EXTRACTED_MEMBERS as usize);

        list_archive(&archive, bsdtar_timeout())
            .expect("an archive at the member cap did not list");
    }

    /// A sparse member declares a size the archive does not hold, so the cap
    /// has to be decided from the real listing rather than from the file size.
    #[test]
    fn an_archive_claiming_more_than_the_cap_is_refused_through_extraction() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::File::create(src.join("big"))
            .unwrap()
            .set_len(3 * 1024 * 1024 * 1024)
            .unwrap();
        let archive = dir.path().join("sparse.tar");
        let status = std::process::Command::new("tar")
            .args(["--create", "--sparse", "--file"])
            .arg(&archive)
            .arg("--directory")
            .arg(&src)
            .arg("big")
            .status()
            .unwrap();
        assert!(status.success(), "tar failed building the sparse fixture");
        let stored = std::fs::metadata(&archive).unwrap().len();
        assert!(
            stored < 1024 * 1024,
            "the sparse fixture holds {stored} bytes, so it is not sparse"
        );

        let dest = dir.path().join("out");
        let refusal = extract_archive(&archive, &dest).unwrap_err();

        assert_eq!(refusal.kind, FailureKind::Extract);
        assert!(refusal.message.contains("cap"), "{}", refusal.message);
        assert!(!dest.exists(), "an over-cap archive was extracted");
    }

    #[test]
    fn a_verified_download_is_capped_at_the_extraction_cap() {
        assert_eq!(
            download_limit(Some("d41d8cd98f00b204e9800998ecf8427e"), Some(4096)),
            MAX_EXTRACTED_BYTES
        );
        assert_eq!(
            download_limit(Some("d41d8cd98f00b204e9800998ecf8427e"), None),
            MAX_EXTRACTED_BYTES
        );
    }

    #[test]
    fn an_unverified_download_advertising_one_and_a_half_gib_is_capped_at_the_extraction_cap() {
        assert_eq!(
            download_limit(None, Some(1536 * 1024 * 1024)),
            MAX_EXTRACTED_BYTES
        );
        // Control: just under the ceiling, twice the advertised size plus the slack still rules.
        assert_eq!(
            download_limit(None, Some(1_073_217_535)),
            2 * 1_073_217_535 + 1024 * 1024
        );
    }
}
