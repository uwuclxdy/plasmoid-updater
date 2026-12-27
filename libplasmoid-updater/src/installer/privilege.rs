// SPDX-License-Identifier: GPL-3.0-or-later

use std::{
    ffi::{OsStr, OsString},
    os::unix::{fs::PermissionsExt as _, process::CommandExt as _},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

use super::ComponentFailure;
use crate::FailureKind;

/// Checks if the current process is running as root (UID 0).
pub(crate) fn is_root() -> bool {
    nix::unistd::Uid::effective().is_root()
}

/// Checks if a path is in a system directory (requires root to modify).
pub(crate) fn is_system_path(path: &Path) -> bool {
    path.starts_with("/usr") || path.starts_with("/lib") || path.starts_with("/etc")
}

/// Returns true if writing to `path` requires privilege escalation.
pub(crate) fn needs_sudo(path: &Path) -> bool {
    is_system_path(path) && !is_root()
}

// --- Privileged Command Execution ---

/// How long a privileged command may run, from its spawn to its exit.
///
/// Well above the pipe grace, so a `sudo` slow to start (a policy or PAM
/// lookup waiting on the network) still runs its command, and finite, so a
/// command stuck on a hung filesystem cannot hold the install slot and the
/// update lock for good. It equals the extraction bound; a command that needs
/// longer fails.
const PRIVILEGED_TIMEOUT: Duration = Duration::from_secs(120);

fn privileged_timeout() -> Duration {
    // A unit test cannot wait out the production bound, so it may shorten it.
    #[cfg(test)]
    {
        if let Some(millis) = std::env::var("PU_TEST_PRIVILEGED_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
        {
            return Duration::from_millis(millis);
        }
    }
    PRIVILEGED_TIMEOUT
}

/// A `sudo` that never prompts.
///
/// Each spawn runs in a process group of its own, out of the terminal's
/// foreground group, so a `sudo` that stopped to ask for a credential would
/// stop itself with SIGTTOU and never be reaped (measured under a pty
/// 2026-11-24). `-n` fails the call at once instead, with sudo's own words in
/// the failure. Every `sudo` in the crate is built here, so no spawn can miss
/// it.
fn sudo() -> Command {
    let mut command = Command::new("sudo");
    command.arg("-n");
    command
}

fn run_sudo(args: &[&str]) -> Result<(), ComponentFailure> {
    let os: Vec<&OsStr> = args.iter().copied().map(OsStr::new).collect();
    run_sudo_os(&os)
}

/// Runs `sudo` with every argument kept as an `OsStr`, so a non-UTF-8 path
/// crosses to the child unchanged.
fn run_sudo_os(args: &[&OsStr]) -> Result<(), ComponentFailure> {
    run_sudo_reading_os(args).map(|_| ())
}

/// Runs a command through sudo, reading its standard output, every argument
/// kept as an `OsStr` so a non-UTF-8 path survives the crossing.
///
/// Its run and its output pipes are bounded by [`run_reading_bounded`]: neither
/// a stuck command nor a process sudo left holding a pipe can keep the call
/// waiting.
pub(crate) fn run_sudo_reading_os(args: &[&OsStr]) -> Result<String, ComponentFailure> {
    let mut command = sudo();
    command.args(args);
    run_sudo_command(command)
}

/// Runs a `sudo` command built by the caller with its standard output read.
fn run_sudo_command(mut command: Command) -> Result<String, ComponentFailure> {
    let output = run_reading_bounded(&mut command, "sudo")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(ComponentFailure::new(
            FailureKind::Install,
            format!("sudo command failed: {}", stderr.trim()),
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// A command that runs `program` with `args` under umask 022 through `sh -c
/// 'umask 022; exec "$@"' sh <program> <args…>`, behind `sudo` when `elevate`
/// is set.
///
/// The umask is the shell's own, so it holds whatever the umask of this run
/// or of `sudo` is. `exec` replaces the shell with the program, leaving no
/// shell behind: the child's process group, a signal relayed to it and its
/// exit status are the program's own. Each argument crosses as a positional
/// parameter, never inside the script text.
pub(crate) fn umask_022_command(program: &str, args: &[&OsStr], elevate: bool) -> Command {
    let mut cmd = if elevate {
        sudo_command("sh")
    } else {
        Command::new("sh")
    };
    cmd.arg("-c")
        .arg("umask 022; exec \"$@\"")
        .arg("sh")
        .arg(program)
        .args(args);
    cmd
}

/// Runs `command` to its own exit within [`PRIVILEGED_TIMEOUT`] while draining
/// its output pipes, and gives a process it left holding one
/// [`super::install::KILL_GRACE`] to close it.
///
/// [`Command::output`] waits for the command and for both pipes to reach EOF
/// with no limit, so a command stuck on a hung filesystem, or a process it
/// started that holds a pipe without reading or closing it, stalls the call
/// for as long as it lives. The bound runs from the spawn: a command still
/// running at it is given up as [`give_up`] does. A pipe still held at the
/// grace past the exit ends the command's group through
/// [`super::install::end_leftover_group`], and the failure says the pipes
/// stayed open and marks `kept_pipes_open`, so the install line names the
/// process the command started rather than the command.
fn run_reading_bounded(
    command: &mut Command,
    tool: &str,
) -> Result<std::process::Output, ComponentFailure> {
    let bound = privileged_timeout();
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| {
            ComponentFailure::new(FailureKind::Install, format!("failed to run {tool}: {e}"))
        })?;
    let deadline = Instant::now() + bound;
    let group = nix::unistd::Pid::from_raw(child.id().cast_signed());
    let mut readers = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        readers.push(super::install::spawn_reader(stdout));
    }
    if let Some(stderr) = child.stderr.take() {
        readers.push(super::install::spawn_reader(stderr));
    }
    let status = match reap_by(&mut child, deadline) {
        Ok(Some(status)) => status,
        Ok(None) => return Err(give_up(&mut child, group, readers, tool, bound)),
        Err(e) => {
            return Err(wait_failed(
                &mut child,
                group,
                ComponentFailure::new(FailureKind::Install, format!("failed to run {tool}: {e}")),
            ));
        }
    };
    let (drained, readers_finished) =
        super::install::join_readers_bounded(readers, Instant::now() + super::install::KILL_GRACE);
    if !readers_finished {
        let _ = super::install::end_leftover_group(&mut child, group);
        let mut failure = ComponentFailure::new(
            FailureKind::Install,
            format!("{tool} exited but kept its output pipes open"),
        );
        failure.process_may_still_run = true;
        failure.kept_pipes_open = true;
        return Err(failure);
    }
    let mut drained = drained.into_iter();
    Ok(std::process::Output {
        status,
        stdout: drained.next().unwrap_or_default(),
        stderr: drained.next().unwrap_or_default(),
    })
}

/// Waits for `child` until `deadline`: its exit status, or `None` when it is
/// still running then.
fn reap_by(
    child: &mut std::process::Child,
    deadline: Instant,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    if super::install::reap_within(child, deadline.saturating_duration_since(Instant::now()))? {
        child.wait().map(Some)
    } else {
        Ok(None)
    }
}

/// The failure of a privileged command, or of the write into one, still
/// running at `bound`.
///
/// The line keeps the installer's existing `{tool} timed out after {} s` form.
/// It counts as possibly running: the give-up has no positive check that sudo
/// and what it started are gone. It is also the one failure marked as a
/// give-up at a bound, which a caller keys on to tell it from a step that
/// failed on its own while a process may still run.
fn timed_out(tool: &str, bound: Duration) -> ComponentFailure {
    let mut failure = ComponentFailure::new(
        FailureKind::Install,
        format!("{tool} timed out after {} s", bound.as_secs()),
    );
    failure.process_may_still_run = true;
    failure.gave_up_at_bound = true;
    failure
}

/// Ends sudo's group and gives up a command still running at `bound`.
///
/// The group gets `SIGTERM` first, because sudo relays it to the root command
/// it started, which may run in a session of its own that no signal to the
/// group reaches, and a `SIGKILL` of sudo relays nothing. A sudo that exits on
/// the relayed signal leaves behind any member that ignored it, so the group
/// still goes. A command in a session of its own that ignores the relayed
/// `SIGTERM` outlives the give-up, so the failure is flagged as possibly
/// running. The line names the bound alone, not sudo's partial words. The
/// abandoned pipe readers hold their buffers until their pipes close.
fn give_up(
    child: &mut std::process::Child,
    group: nix::unistd::Pid,
    readers: Vec<std::thread::JoinHandle<Vec<u8>>>,
    tool: &str,
    bound: Duration,
) -> ComponentFailure {
    use super::install::Reaped;
    if matches!(
        super::install::terminate_group(child, group),
        Reaped::BeforeKill | Reaped::WaitFailed
    ) {
        let _ = super::install::end_leftover_group(child, group);
    }
    drop(super::install::join_readers_bounded(
        readers,
        Instant::now() + super::install::KILL_GRACE,
    ));
    timed_out(tool, bound)
}

/// Ends sudo's group after waiting for it failed, and counts what it started
/// as possibly running: a failed wait shows nothing gone.
fn wait_failed(
    child: &mut std::process::Child,
    group: nix::unistd::Pid,
    mut failure: ComponentFailure,
) -> ComponentFailure {
    let _ = super::install::end_leftover_group(child, group);
    failure.process_may_still_run = true;
    failure
}

/// Creates a `Command` that is prefixed with sudo if not root.
pub(crate) fn sudo_command(program: &str) -> Command {
    if is_root() {
        Command::new(program)
    } else {
        let mut cmd = sudo();
        cmd.arg(program);
        cmd
    }
}

// --- Privileged File Operations ---

/// Copies a file, using sudo if the destination requires it.
///
/// The sudo copy runs under umask 022 through [`umask_022_command`]: it keeps
/// the source's read and execute bits, drops the special bits (setuid, setgid,
/// sticky) as `cp` does without `--preserve=mode`, and never gives group or
/// others write access.
pub(crate) fn copy_file(src: &Path, dest: &Path) -> Result<(), ComponentFailure> {
    if needs_sudo(dest) {
        let args = [OsStr::new("-f"), src.as_os_str(), dest.as_os_str()];
        run_sudo_command(umask_022_command("cp", &args, true)).map(|_| ())
    } else {
        std::fs::copy(src, dest)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, dest, e))?;
        Ok(())
    }
}

/// Recursively copies a directory's contents, using sudo if the destination requires it.
///
/// Uses `cp -rfT` for sudo to avoid creating a nested subdirectory when the
/// destination already exists, under umask 022 through [`umask_022_command`]
/// so group and others get no write access and the special bits are dropped.
pub(crate) fn copy_dir(src: &Path, dest: &Path) -> Result<(), ComponentFailure> {
    if needs_sudo(dest) {
        let args = [OsStr::new("-rfT"), src.as_os_str(), dest.as_os_str()];
        run_sudo_command(umask_022_command("cp", &args, true))?;
        copy_mode_as_root(src, dest)
    } else {
        super::backup::copy_dir_recursive(src, dest)
    }
}

/// Creates directories recursively, using sudo if the path requires it.
///
/// A sudo-created directory gets mode 0755 at every level it creates, so the
/// invoking user can search it whatever sudo's umask is.
pub(crate) fn create_dir_all(path: &Path) -> Result<(), ComponentFailure> {
    if needs_sudo(path) {
        create_dir_all_as_root(path, 0o755)
    } else {
        std::fs::create_dir_all(path)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))?;
        Ok(())
    }
}

/// Removes a file, using sudo if the path requires it.
pub(crate) fn remove_file(path: &Path) -> Result<(), ComponentFailure> {
    if needs_sudo(path) {
        run_sudo(&["rm", "-f", &path.to_string_lossy()])
    } else {
        std::fs::remove_file(path)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))?;
        Ok(())
    }
}

/// Removes a directory recursively, using sudo if the path requires it.
pub(crate) fn remove_dir_all(path: &Path) -> Result<(), ComponentFailure> {
    if needs_sudo(path) {
        run_sudo(&["rm", "-rf", &path.to_string_lossy()])
    } else {
        std::fs::remove_dir_all(path)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))?;
        Ok(())
    }
}

/// Renames (moves) a file or directory atomically, using sudo mv if the destination requires it.
///
/// Both `src` and `dest` must be on the same filesystem for the rename to be atomic.
/// For user-local paths this is guaranteed when `src` is a sibling of `dest`.
pub(crate) fn rename(src: &Path, dest: &Path) -> Result<(), ComponentFailure> {
    if needs_sudo(dest) {
        // `--no-target-directory` refuses to nest `src` inside an existing
        // directory, the way `fs::rename` does.
        run_sudo(&[
            "mv",
            "--no-target-directory",
            &src.to_string_lossy(),
            &dest.to_string_lossy(),
        ])
    } else {
        std::fs::rename(src, dest)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, dest, e))?;
        Ok(())
    }
}

/// Exchanges two paths in one atomic step (`renameat2` with `RENAME_EXCHANGE`).
///
/// Returns `Ok(false)` where the exchange is unavailable — a filesystem that
/// refuses it, a kernel without the call, or a non-glibc target — so the
/// caller keeps its two-rename fallback.
pub(crate) fn exchange(a: &Path, b: &Path) -> Result<bool, ComponentFailure> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        use nix::errno::Errno;
        use nix::fcntl::{AT_FDCWD, RenameFlags, renameat2};

        match renameat2(AT_FDCWD, a, AT_FDCWD, b, RenameFlags::RENAME_EXCHANGE) {
            Ok(()) => Ok(true),
            Err(Errno::EINVAL | Errno::ENOSYS | Errno::EOPNOTSUPP) => Ok(false),
            Err(e) => Err(ComponentFailure::io(
                FailureKind::Install,
                b,
                std::io::Error::from_raw_os_error(e as i32),
            )),
        }
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    {
        let _ = (a, b);
        Ok(false)
    }
}

/// Whether the `mv` this process runs lists `--exchange` (GNU coreutils 9.5+).
///
/// Probed at most once per process: the answer cannot change mid-run, and a
/// per-component probe would spawn `mv` once per component.
pub(crate) fn mv_supports_exchange() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        Command::new("mv")
            .arg("--help")
            .output()
            .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("--exchange"))
    })
}

/// Exchanges two paths in one step through `sudo mv --exchange`, so a system
/// path has no moment where either is absent.
///
/// Returns `Ok(false)` where `mv` itself refused the exchange — a filesystem
/// without `RENAME_EXCHANGE`, a destination on another filesystem, or an `mv`
/// from `sudo`'s `secure_path` that does not know the flag — so the caller
/// keeps its two-rename fallback. Any other failure is sudo's own, such as an
/// authentication it did not get, and stays an error: falling back would only
/// prompt again for a privilege this run does not have.
#[expect(
    clippy::unnecessary_debug_formatting,
    reason = "the component path is store-controlled: Display prints a newline in it raw"
)]
pub(crate) fn sudo_exchange(a: &Path, b: &Path) -> Result<bool, ComponentFailure> {
    // The refusals below are matched by their English phrases, and `mv` prints
    // them in the locale it inherits. `LC_ALL` goes as an argument to `env`
    // rather than to sudo, whose environment policy would strip it.
    let output = run_reading_bounded(
        sudo().args([
            "env",
            "LC_ALL=C",
            "mv",
            "--exchange",
            "--no-target-directory",
            &a.to_string_lossy(),
            &b.to_string_lossy(),
        ]),
        "sudo mv",
    )?;

    if output.status.success() {
        return Ok(true);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.trim();
    if refused_exchange(detail) {
        log::debug!(
            target: "install",
            "sudo mv --exchange failed for {b:?} ({}): {detail}",
            output.status,
        );
        return Ok(false);
    }
    Err(ComponentFailure::new(
        FailureKind::Install,
        if detail.is_empty() {
            format!("sudo mv --exchange failed for {b:?} ({})", output.status)
        } else {
            format!(
                "sudo mv --exchange failed for {b:?} ({}): {detail}",
                output.status
            )
        },
    ))
}

/// The phrases a failing `mv --exchange` prints when the exchange itself is
/// what it cannot do, as opposed to sudo refusing to run it at all.
///
/// Measured 2026-11-02 with coreutils 9.12, by forcing `renameat2` to fail:
/// EINVAL, EOPNOTSUPP and ENOSYS all print `Operation not supported` (the
/// wrapper reports each of the three as ENOTSUP), a real cross-device pair
/// prints `Invalid cross-device link`, and EPERM, EACCES and ENOENT keep text
/// that matches none of these. `Invalid argument` and `Function not
/// implemented` are the raw texts of EINVAL and ENOSYS, for an `mv` that
/// reports them as they are. The option words are the `mv` from before
/// coreutils 9.5, which has no exchange and rejects it the way `mv --bogus`
/// rejects an unknown option.
const EXCHANGE_REFUSALS: &[&str] = &[
    "Operation not supported",
    "Invalid cross-device link",
    "Invalid argument",
    "Function not implemented",
    "--exchange",
    "unrecognized option",
    "invalid option",
];

/// Whether the failing `mv`'s own output says it does not accept the exchange,
/// as opposed to sudo refusing to run it at all.
fn refused_exchange(stderr: &str) -> bool {
    EXCHANGE_REFUSALS
        .iter()
        .any(|phrase| stderr.contains(phrase))
}

/// Writes content to a file, using sudo tee if the path requires it.
pub(crate) fn write_file(path: &Path, content: &[u8]) -> Result<(), ComponentFailure> {
    if needs_sudo(path) {
        write_via_sudo_tee(path, content)
    } else {
        std::fs::write(path, content)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))?;
        Ok(())
    }
}

/// Writes content to a file as root, whatever the path looks like.
pub(crate) fn write_file_as_root(path: &Path, content: &[u8]) -> Result<(), ComponentFailure> {
    if is_root() {
        std::fs::write(path, content)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))?;
        Ok(())
    } else {
        write_via_sudo_tee(path, content)
    }
}

/// Writes content through `sudo tee`, keeping it off the command line.
///
/// stderr is captured rather than inherited, so sudo's own words (a refusal, a
/// missing tty) land in the failure message instead of over the progress rows;
/// stdout is discarded because `tee` echoes the content back. The stderr pipe
/// is drained while the content is written: sudo or a child of it may fill the
/// pipe before it reads its stdin, and each side would then wait for a reader
/// that never comes. The run is bounded by [`PRIVILEGED_TIMEOUT`] from the
/// spawn, a `tee` stuck after taking the content included, and is given up as
/// [`give_up`] does. After sudo's exit, the content's thread and the stderr
/// reader each get [`super::install::KILL_GRACE`], because a process sudo left
/// running can hold either pipe open; a write still blocked then fails with
/// sudo's failed exit or, after an exit of 0, as timed out after that grace,
/// both counted as possibly running: sudo's exit proves its `tee` gone only
/// when sudo waited for it, which a sudo ended by a signal did not, and a
/// `tee` that outlived it holds stdin until it ends. A give-up on either pipe
/// ends sudo's group through [`super::install::end_leftover_group`], which
/// names the members it cannot reach.
fn write_via_sudo_tee(path: &Path, content: &[u8]) -> Result<(), ComponentFailure> {
    use std::io::Write as _;
    let bound = privileged_timeout();
    let mut child = sudo()
        .arg("tee")
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| {
            ComponentFailure::new(FailureKind::Install, format!("failed to run sudo tee: {e}"))
        })?;
    let deadline = Instant::now() + bound;
    let group = nix::unistd::Pid::from_raw(child.id().cast_signed());

    let stderr_reader = child.stderr.take().map(super::install::spawn_reader);

    // Taking the handle closes stdin when it drops, so `tee` sees EOF even when
    // the write fails. The thread answers the write's error, if any.
    #[expect(
        clippy::expect_used,
        reason = "stdin was spawned with Stdio::piped(), so the pipe handle always exists"
    )]
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let content = content.to_vec();
    let writer = std::thread::spawn(move || stdin.write_all(&content).err());

    // Reaping the child even when the write failed keeps a nonzero exit (e.g.
    // a refused sudo) a better error than the broken pipe the write sees.
    let status = match reap_by(&mut child, deadline) {
        Ok(Some(status)) => status,
        Ok(None) => {
            return Err(give_up(
                &mut child,
                group,
                stderr_reader.into_iter().collect(),
                "sudo tee",
                bound,
            ));
        }
        Err(e) => {
            return Err(wait_failed(
                &mut child,
                group,
                ComponentFailure::io(FailureKind::Install, path, e),
            ));
        }
    };
    let (written, write_finished) =
        super::install::join_bounded(vec![writer], Instant::now() + super::install::KILL_GRACE);
    if !write_finished {
        // sudo ended, but a process it left holds stdin without reading, so
        // the group goes; a failed exit still says more than the grace does.
        let _ = super::install::end_leftover_group(&mut child, group);
    }
    let (drained, stderr_finished) = super::install::join_readers_bounded(
        stderr_reader.into_iter().collect(),
        Instant::now() + super::install::KILL_GRACE,
    );
    if !stderr_finished {
        // The drain gave up with the holder still on the pipe, so what sudo
        // wrote is lost with it and the failure names the exit alone.
        let _ = super::install::end_leftover_group(&mut child, group);
    }
    let captured = drained.into_iter().next().unwrap_or_default();
    if !status.success() {
        let stderr = String::from_utf8_lossy(&captured);
        let detail = stderr.trim();
        let message = if detail.is_empty() {
            "sudo tee failed".to_string()
        } else {
            format!("sudo tee failed: {detail}")
        };
        let mut failure = ComponentFailure::new(FailureKind::Install, message);
        failure.process_may_still_run = !write_finished;
        return Err(failure);
    }
    if !write_finished {
        return Err(timed_out("sudo tee", super::install::KILL_GRACE));
    }
    written
        .into_iter()
        .next()
        .flatten()
        .map_or(Ok(()), Err)
        .map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))?;
    Ok(())
}

/// Gives `path` the owner and group of `reference_path` as root, whatever
/// either path looks like.
pub(crate) fn copy_owner_as_root(
    reference_path: &Path,
    path: &Path,
) -> Result<(), ComponentFailure> {
    let mut reference = OsString::from("--reference=");
    reference.push(reference_path.as_os_str());
    run_sudo_os(&[
        OsStr::new("chown"),
        &reference,
        OsStr::new("--"),
        path.as_os_str(),
    ])
}

/// Sets a file's permission bits as root, whatever the path looks like.
pub(crate) fn set_mode_as_root(path: &Path, mode: u32) -> Result<(), ComponentFailure> {
    if is_root() {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
            .map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))?;
        Ok(())
    } else {
        run_sudo(&["chmod", &format!("{mode:o}"), &path.to_string_lossy()])
    }
}

/// Replaces `dest` with `src` through a rename as root, whatever the path looks
/// like.
///
/// `--no-target-directory` makes `mv` replace the file at `dest` instead of
/// moving `src` inside a directory there, which is what a rename must do.
pub(crate) fn replace_file_as_root(src: &Path, dest: &Path) -> Result<(), ComponentFailure> {
    if is_root() {
        std::fs::rename(src, dest)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, dest, e))?;
        Ok(())
    } else {
        run_sudo(&[
            "mv",
            "--no-target-directory",
            "--",
            &src.to_string_lossy(),
            &dest.to_string_lossy(),
        ])
    }
}

/// Creates directories recursively as root with `mode`, whatever the path
/// looks like. Every level this call creates gets `mode` set on it: `mkdir -p
/// -m` gives the mode only to the directory it names last, and a level left to
/// the umask (027, 077) is unsearchable for the invoking user, whose trust
/// check and restore read through it. A directory that already exists keeps
/// its own mode.
pub(crate) fn create_dir_all_as_root(path: &Path, mode: u32) -> Result<(), ComponentFailure> {
    let levels: Vec<&Path> = path
        .ancestors()
        .filter(|level| level.parent().is_some())
        .collect();
    if is_root() {
        for level in levels.into_iter().rev() {
            match std::fs::create_dir(level) {
                Ok(()) => std::fs::set_permissions(level, std::fs::Permissions::from_mode(mode))
                    .map_err(|e| ComponentFailure::io(FailureKind::Install, level, e))?,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(ComponentFailure::io(FailureKind::Install, level, e)),
            }
        }
        Ok(())
    } else {
        let mode = format!("{mode:o}");
        let mut args: Vec<&OsStr> = vec![
            OsStr::new("mkdir"),
            OsStr::new("-p"),
            OsStr::new("-m"),
            OsStr::new(&mode),
        ];
        for level in levels.into_iter().rev() {
            args.push(level.as_os_str());
        }
        run_sudo_os(&args)
    }
}

/// The permission bits a root copy keeps: every read and execute bit, owner
/// write, and no setuid, setgid, sticky, group-write or other-write bit.
fn root_copy_mode(mode: u32) -> u32 {
    mode & 0o755
}

/// Gives `root` and every entry below it [`root_copy_mode`] of its mode; a
/// link is left as it is.
fn strip_root_copy_bits(root: &Path) -> Result<(), ComponentFailure> {
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let metadata = std::fs::symlink_metadata(&path)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, &path, e))?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            continue;
        }
        let mode = metadata.permissions().mode();
        let kept = root_copy_mode(mode);
        if kept != mode & 0o7777 {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(kept))
                .map_err(|e| ComponentFailure::io(FailureKind::Install, &path, e))?;
        }
        if file_type.is_dir() {
            let entries = std::fs::read_dir(&path)
                .map_err(|e| ComponentFailure::io(FailureKind::Install, &path, e))?;
            for entry in entries {
                let entry =
                    entry.map_err(|e| ComponentFailure::io(FailureKind::Install, &path, e))?;
                pending.push(entry.path());
            }
        }
    }
    Ok(())
}

/// Clears the special bits and group and other write from a sudo copy at
/// `dest`, through [`umask_022_command`]: `cp` under umask 022 already drops
/// them from files, while a copied directory keeps the sticky bit.
fn strip_root_copy_bits_as_root(dest: &Path) -> Result<(), ComponentFailure> {
    let args = [
        OsStr::new("-R"),
        OsStr::new("ug-s,-t,go-w"),
        OsStr::new("--"),
        dest.as_os_str(),
    ];
    run_sudo_command(umask_022_command("chmod", &args, true)).map(|_| ())
}

/// Copies a file as root, whatever the path looks like. The sudo copy runs
/// under umask 022 through [`umask_022_command`], dropping the special bits as
/// `cp` does without `--preserve=mode` and giving group and others no write
/// access; a root copy gets the same bits stripped below [`is_root`].
pub(crate) fn copy_file_as_root(src: &Path, dest: &Path) -> Result<(), ComponentFailure> {
    if is_root() {
        std::fs::copy(src, dest)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, dest, e))?;
        strip_root_copy_bits(dest)
    } else {
        let args = [OsStr::new("-f"), src.as_os_str(), dest.as_os_str()];
        run_sudo_command(umask_022_command("cp", &args, true))?;
        strip_root_copy_bits_as_root(dest)
    }
}

/// Recursively copies a directory's contents as root, whatever the paths look
/// like, into an existing destination without nesting it. `-H` dereferences
/// only the command-line source, the way the user-mode copy reads a component's
/// own path through a link while a link inside the package stays a link. The
/// sudo copy runs under umask 022 through [`umask_022_command`], dropping the
/// special bits and giving group and others no write access; a root copy gets
/// the same bits stripped below [`is_root`].
pub(crate) fn copy_dir_as_root(src: &Path, dest: &Path) -> Result<(), ComponentFailure> {
    if is_root() {
        super::backup::copy_dir_recursive(src, dest)?;
        strip_root_copy_bits(dest)
    } else {
        let args = [
            OsStr::new("-rfT"),
            OsStr::new("-H"),
            src.as_os_str(),
            dest.as_os_str(),
        ];
        run_sudo_command(umask_022_command("cp", &args, true))?;
        copy_mode_as_root(src, dest)?;
        strip_root_copy_bits_as_root(dest)
    }
}

/// Gives `path` the permission bits of `reference_path` as root: `cp` leaves a
/// folder that was there before it the mode it had.
fn copy_mode_as_root(reference_path: &Path, path: &Path) -> Result<(), ComponentFailure> {
    let mut reference = OsString::from("--reference=");
    reference.push(reference_path.as_os_str());
    run_sudo_os(&[
        OsStr::new("chmod"),
        &reference,
        OsStr::new("--"),
        path.as_os_str(),
    ])
}

/// Removes a file as root, whatever the path looks like; a file already gone
/// is gone, as the non-root arm's `rm -f` has it.
pub(crate) fn remove_file_as_root(path: &Path) -> Result<(), ComponentFailure> {
    if is_root() {
        remove_file_direct(path)
    } else {
        run_sudo_os(&[OsStr::new("rm"), OsStr::new("-f"), path.as_os_str()])
    }
}

/// [`remove_file_as_root`]'s root arm, split out so a test runs it as the
/// user it is: a file already gone is gone.
fn remove_file_direct(path: &Path) -> Result<(), ComponentFailure> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(ComponentFailure::io(FailureKind::Install, path, e)),
    }
}

/// Removes a directory tree as root, whatever the path looks like.
pub(crate) fn remove_dir_all_as_root(path: &Path) -> Result<(), ComponentFailure> {
    if is_root() {
        std::fs::remove_dir_all(path)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))?;
        Ok(())
    } else {
        run_sudo_os(&[OsStr::new("rm"), OsStr::new("-rf"), path.as_os_str()])
    }
}

/// Removes an empty directory as root, whatever the path looks like.
pub(crate) fn remove_dir_as_root(path: &Path) -> Result<(), ComponentFailure> {
    if is_root() {
        std::fs::remove_dir(path)
            .map_err(|e| ComponentFailure::io(FailureKind::Install, path, e))?;
        Ok(())
    } else {
        run_sudo_os(&[OsStr::new("rmdir"), path.as_os_str()])
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::io::Read as _;

    use std::path::PathBuf;

    use super::*;

    /// Whether `pid` is gone within `bound`, asked with signal 0 until it is.
    fn gone_within(pid: i32, bound: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + bound;
        loop {
            if nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
                == Err(nix::errno::Errno::ESRCH)
            {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    /// The pid `pid_file` records, when the fixture wrote one.
    fn recorded_pid(pid_file: &Path) -> Option<i32> {
        std::fs::read_to_string(pid_file).ok()?.trim().parse().ok()
    }

    /// Kills the process the pid file records, when it still runs.
    ///
    /// A fake records the pid of a background holder, whose process group is
    /// the fake's, so cleanup reaches it by pid and never by `killpg`.
    fn kill_recorded_pid(pid_file: &Path) {
        let Some(pid) = recorded_pid(pid_file) else {
            return;
        };
        let _ = nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(pid),
            nix::sys::signal::Signal::SIGKILL,
        );
    }

    /// Every `sudo` the library spawns passes `-n` first, so a missing or
    /// expired credential fails the component at once instead of leaving a
    /// `sudo` stopped in a process group no terminal can answer.
    #[test]
    fn every_sudo_spawn_passes_non_interactive() {
        if is_root() {
            return; // root runs the command directly and never runs sudo
        }

        if std::env::var_os("PU_TEST_SUDO_ARGV_CHILD").is_some() {
            let a = std::env::var("PU_TEST_SUDO_ARGV_A").unwrap();
            let b = std::env::var("PU_TEST_SUDO_ARGV_B").unwrap();
            let target = std::env::var("PU_TEST_SUDO_ARGV_TARGET").unwrap();
            // The fake refuses each call; the argv it recorded is the point.
            run_sudo_reading_os(&[OsStr::new("true")]).expect_err("the fake sudo refuses the read");
            sudo_exchange(Path::new(&a), Path::new(&b))
                .expect_err("the fake sudo refuses the exchange");
            write_file_as_root(Path::new(&target), b"payload")
                .expect_err("the fake sudo refuses the write");
            std::fs::write(std::env::var_os("PU_TEST_SUDO_ARGV_DONE").unwrap(), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        // One block per invocation: its whole argv, one argument per line.
        std::fs::write(
            &fake_sudo,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$PU_TEST_SUDO_ARGV_LOG\"\n\
             printf '\\n' >> \"$PU_TEST_SUDO_ARGV_LOG\"\n\
             printf 'sudo: a password is required\\n' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let log = dir.path().join("sudo-argv.log");
        let done = dir.path().join("child-done");
        let a = dir.path().join("new tree");
        let b = "/usr/share/plasma/plasmoids/tree";
        let target = dir.path().join("tee-target");
        let path = OsString::from(format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ));

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "installer::privilege::tests::every_sudo_spawn_passes_non_interactive",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", path)
            .env("PU_TEST_SUDO_ARGV_CHILD", "1")
            .env("PU_TEST_SUDO_ARGV_LOG", &log)
            .env("PU_TEST_SUDO_ARGV_DONE", &done)
            .env("PU_TEST_SUDO_ARGV_A", &a)
            .env("PU_TEST_SUDO_ARGV_B", b)
            .env("PU_TEST_SUDO_ARGV_TARGET", &target)
            .output()
            .unwrap();
        assert!(
            output.status.success() && done.exists(),
            "child run failed: {}\n--- stderr\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );

        let log = std::fs::read_to_string(&log).unwrap();
        let blocks: Vec<Vec<String>> = log
            .split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| block.lines().map(str::to_string).collect())
            .collect();
        assert_eq!(
            blocks,
            vec![
                argv(&["-n", "true"]),
                argv(&[
                    "-n",
                    "env",
                    "LC_ALL=C",
                    "mv",
                    "--exchange",
                    "--no-target-directory",
                    &a.to_string_lossy(),
                    b,
                ]),
                argv(&["-n", "tee", &target.to_string_lossy()]),
            ],
            "a sudo spawn can prompt"
        );

        let kpackagetool = sudo_command("kpackagetool6");
        assert_eq!(
            kpackagetool
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<String>>(),
            argv(&["-n", "kpackagetool6"]),
            "the elevated kpackagetool6 route can prompt"
        );
    }

    /// A `sudo` that stops itself the way sudo does when a prompt is due in a
    /// background process group — its `tgetpass.c` sends itself SIGTTOU after
    /// the terminal refuses the write (measured under a pty 2026-11-24) — must
    /// not hold the write: `-n` refuses at once and the call returns.
    #[test]
    fn a_sudo_that_would_stop_itself_fails_the_write_at_once() {
        if is_root() {
            return; // root writes with fs::write and never runs sudo
        }

        if std::env::var_os("PU_TEST_SUDO_STOP_CHILD").is_some() {
            let target = PathBuf::from(std::env::var("PU_TEST_SUDO_STOP_TARGET").unwrap());
            let started = std::time::Instant::now();
            let failed = write_file_as_root(&target, b"payload")
                .expect_err("the fake sudo refuses the write");
            let elapsed = started.elapsed();
            std::fs::write(
                std::env::var_os("PU_TEST_SUDO_STOP_ELAPSED").unwrap(),
                elapsed.as_secs_f64().to_string(),
            )
            .unwrap();
            std::fs::write(
                std::env::var_os("PU_TEST_SUDO_STOP_RESULT").unwrap(),
                format!("{}|{}", failed.message, failed.process_may_still_run),
            )
            .unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        // Without `-n` the fake stops itself and never exits, as sudo does
        // instead of prompting where it cannot reach a terminal; with `-n` it
        // refuses at once.
        std::fs::write(
            &fake_sudo,
            "#!/bin/sh\necho $$ > \"$PU_TEST_SUDO_STOP_PID\"\n\
             if [ \"$1\" = -n ]; then printf 'sudo: a password is required\\n' >&2; exit 1; fi\n\
             kill -TTOU $$\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let target = dir.path().join("tee-target");
        let pid_path = dir.path().join("sudo.pid");
        let elapsed_path = dir.path().join("elapsed");
        let result = dir.path().join("result");
        let path = OsString::from(format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ));

        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "installer::privilege::tests::a_sudo_that_would_stop_itself_fails_the_write_at_once",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", path)
            .env("PU_TEST_SUDO_STOP_CHILD", "1")
            .env("PU_TEST_SUDO_STOP_TARGET", &target)
            .env("PU_TEST_SUDO_STOP_PID", &pid_path)
            .env("PU_TEST_SUDO_STOP_ELAPSED", &elapsed_path)
            .env("PU_TEST_SUDO_STOP_RESULT", &result)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .process_group(0);
        let mut child = command.spawn().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let finished = loop {
            if child.try_wait().unwrap().is_some() {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        let stopped = recorded_pid(&pid_path);
        let stopped_gone =
            stopped.is_none_or(|pid| gone_within(pid, std::time::Duration::from_secs(3)));
        if !finished {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(child.id().cast_signed()),
                nix::sys::signal::Signal::SIGKILL,
            );
            kill_recorded_pid(&pid_path);
        }
        let status = child.wait().unwrap();
        let mut child_stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            drop(pipe.read_to_string(&mut child_stderr));
        }
        // Clean up whatever the stopped sudo left, so a red assertion below
        // leaves no process behind.
        kill_recorded_pid(&pid_path);
        assert!(
            finished,
            "the write waited for a sudo that stopped itself\n--- child stderr\n{child_stderr}"
        );
        assert!(
            status.success(),
            "child run failed ({status})\n--- child stderr\n{child_stderr}"
        );
        let elapsed: f64 = std::fs::read_to_string(&elapsed_path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let bound = crate::installer::install::KILL_GRACE + std::time::Duration::from_secs(2);
        assert!(
            elapsed < bound.as_secs_f64(),
            "the write waited for a sudo that would prompt: {elapsed:.3} s"
        );
        assert_eq!(
            std::fs::read_to_string(&result).unwrap(),
            "sudo tee failed: sudo: a password is required|false",
            "the refusal did not fail the write with sudo's own words"
        );
        assert!(
            stopped_gone,
            "the fake sudo is still running after the write returned"
        );
    }

    /// What a privileged call returned, as one line a parent can compare.
    fn outcome(result: Result<String, ComponentFailure>) -> String {
        match result {
            Ok(text) => format!("ok: {text}"),
            Err(failure) => format!(
                "error: {}|{}",
                failure.message, failure.process_may_still_run
            ),
        }
    }

    /// Polls `child` for `bound`, killing its group when it is still running
    /// then; whether it finished, and its exit status.
    fn wait_child(
        child: &mut std::process::Child,
        bound: std::time::Duration,
    ) -> (bool, std::process::ExitStatus) {
        let deadline = std::time::Instant::now() + bound;
        let finished = loop {
            if child.try_wait().unwrap().is_some() {
                break true;
            }
            if std::time::Instant::now() >= deadline {
                break false;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        };
        if !finished {
            let _ = nix::sys::signal::killpg(
                nix::unistd::Pid::from_raw(child.id().cast_signed()),
                nix::sys::signal::Signal::SIGKILL,
            );
        }
        (finished, child.wait().unwrap())
    }

    /// A privileged command still running at the run bound is ended with its
    /// group and fails as timed out, counted as possibly running: an elevated
    /// read, an exchange and a write alike.
    #[test]
    fn a_privileged_command_past_the_run_bound_is_ended() {
        if is_root() {
            return; // root runs the command directly and never runs sudo
        }

        if std::env::var_os("PU_TEST_RUN_BOUND_CHILD").is_some() {
            let dir = PathBuf::from(std::env::var("PU_TEST_RUN_BOUND_DIR").unwrap());
            let mut lines = Vec::new();
            let mut elapsed = Vec::new();
            let started = std::time::Instant::now();
            lines.push(outcome(run_sudo_reading_os(&[OsStr::new("true")])));
            elapsed.push(started.elapsed());
            let started = std::time::Instant::now();
            lines.push(outcome(
                sudo_exchange(&dir.join("a"), &dir.join("b")).map(|done| done.to_string()),
            ));
            elapsed.push(started.elapsed());
            let started = std::time::Instant::now();
            lines.push(outcome(
                write_file_as_root(&dir.join("tee-target"), b"payload").map(|()| String::new()),
            ));
            elapsed.push(started.elapsed());
            std::fs::write(dir.join("result"), lines.join("\n")).unwrap();
            std::fs::write(
                dir.join("elapsed"),
                elapsed
                    .iter()
                    .map(|took| took.as_secs_f64().to_string())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
            .unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        // Never runs the command and never exits on its own.
        std::fs::write(
            &fake_sudo,
            "#!/bin/sh\nif [ \"$1\" = -n ]; then shift; fi\n\
             echo $$ > \"$PU_TEST_RUN_BOUND_DIR/sudo-$1.pid\"\nexec sleep 30\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = OsString::from(format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ));

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "installer::privilege::tests::a_privileged_command_past_the_run_bound_is_ended",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", path)
            .env("PU_TEST_PRIVILEGED_TIMEOUT_MS", "1000")
            .env("PU_TEST_RUN_BOUND_CHILD", "1")
            .env("PU_TEST_RUN_BOUND_DIR", dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let (finished, status) = wait_child(&mut child, std::time::Duration::from_secs(25));
        let mut child_stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            drop(pipe.read_to_string(&mut child_stderr));
        }
        // `true` is the read's command, `env` the exchange's, `tee` the write's.
        let pid_files: Vec<PathBuf> = ["true", "env", "tee"]
            .iter()
            .map(|name| dir.path().join(format!("sudo-{name}.pid")))
            .collect();
        let recorded: Vec<Option<i32>> = pid_files
            .iter()
            .map(|pid_file| recorded_pid(pid_file))
            .collect();
        let left: Vec<i32> = recorded
            .iter()
            .flatten()
            .copied()
            .filter(|pid| !gone_within(*pid, std::time::Duration::from_secs(3)))
            .collect();
        for pid_file in &pid_files {
            kill_recorded_pid(pid_file);
        }
        assert!(
            finished && status.success(),
            "child run failed ({status}, finished: {finished})\n--- child stderr\n{child_stderr}"
        );
        assert!(
            recorded.iter().all(Option::is_some),
            "a fake sudo never recorded its pid: {recorded:?}"
        );
        assert_eq!(left, Vec::<i32>::new(), "a fake sudo outlived the give-up");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("result")).unwrap(),
            "error: sudo timed out after 1 s|true\n\
             error: sudo mv timed out after 1 s|true\n\
             error: sudo tee timed out after 1 s|true",
            "a command past the run bound was not reported as the bound"
        );
        let limit = std::time::Duration::from_secs(2) + crate::installer::install::REAP_BOUND;
        for took in std::fs::read_to_string(dir.path().join("elapsed"))
            .unwrap()
            .lines()
        {
            let took: f64 = took.parse().unwrap();
            assert!(
                took < limit.as_secs_f64(),
                "a give-up took {took:.3} s past a 1 s bound"
            );
        }
    }

    /// A give-up sends sudo's group `SIGTERM` before any `SIGKILL`, so sudo
    /// relays it to its command. A command in a session of its own, as sudo
    /// runs it on a pty, is reached only through that relay and is gone after
    /// the give-up, and a group member that ignored the `SIGTERM` still goes
    /// once sudo exits on it. A command in sudo's group that ignores the
    /// `SIGTERM` is killed with the group once [`KILL_GRACE`] passes. Both
    /// fail as the run bound, possibly running.
    ///
    /// [`KILL_GRACE`]: crate::installer::install::KILL_GRACE
    #[test]
    fn a_give_up_lets_sudo_relay_term_before_the_kill() {
        if is_root() {
            return; // root runs the command directly and never runs sudo
        }

        if std::env::var_os("PU_TEST_RELAY_CHILD").is_some() {
            let dir = PathBuf::from(std::env::var("PU_TEST_RELAY_DIR").unwrap());
            let mut lines = Vec::new();
            let mut elapsed = Vec::new();
            for command in ["relayed", "ignoring"] {
                let started = std::time::Instant::now();
                lines.push(outcome(run_sudo_reading_os(&[OsStr::new(command)])));
                elapsed.push(started.elapsed().as_secs_f64().to_string());
            }
            std::fs::write(dir.join("result"), lines.join("\n")).unwrap();
            std::fs::write(dir.join("elapsed"), elapsed.join("\n")).unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        // Waits for its command and relays a SIGTERM to it, as sudo does.
        // `relayed` runs the command in a session of its own beside a group
        // member that ignores SIGTERM; `ignoring` runs a command in the group
        // that ignores it. The trap is set after the fork, so a command never
        // runs with it and cannot lose the relayed signal to it on dash.
        std::fs::write(
            &fake_sudo,
            "#!/bin/sh\nif [ \"$1\" = -n ]; then shift; fi\n\
             echo $$ > \"$PU_TEST_RELAY_DIR/sudo-$1.pid\"\n\
             case \"$1\" in\n\
             relayed)\n\
             env --ignore-signal=TERM sleep 30 </dev/null >/dev/null 2>&1 &\n\
             echo $! > \"$PU_TEST_RELAY_DIR/member-$1.pid\"\n\
             setsid sleep 30 </dev/null >/dev/null 2>&1 &\n\
             ;;\n\
             *)\n\
             env --ignore-signal=TERM sleep 30 </dev/null >/dev/null 2>&1 &\n\
             ;;\n\
             esac\n\
             command=$!\n\
             echo $command > \"$PU_TEST_RELAY_DIR/command-$1.pid\"\n\
             trap 'kill -TERM \"$command\" 2>/dev/null' TERM\n\
             while kill -0 \"$command\" 2>/dev/null; do wait \"$command\"; done\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = OsString::from(format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ));

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "installer::privilege::tests::a_give_up_lets_sudo_relay_term_before_the_kill",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", path)
            .env("PU_TEST_PRIVILEGED_TIMEOUT_MS", "1000")
            .env("PU_TEST_RELAY_CHILD", "1")
            .env("PU_TEST_RELAY_DIR", dir.path())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .process_group(0)
            .spawn()
            .unwrap();
        let (finished, status) = wait_child(&mut child, std::time::Duration::from_secs(30));
        let mut child_stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            drop(pipe.read_to_string(&mut child_stderr));
        }
        let pid_files = [
            "sudo-relayed",
            "command-relayed",
            "member-relayed",
            "sudo-ignoring",
            "command-ignoring",
        ]
        .map(|name| (name, dir.path().join(format!("{name}.pid"))));
        let recorded: Vec<(&str, Option<i32>)> = pid_files
            .iter()
            .map(|(name, pid_file)| (*name, recorded_pid(pid_file)))
            .collect();
        let left: Vec<&str> = recorded
            .iter()
            .filter(|(_, pid)| {
                pid.is_some_and(|pid| !gone_within(pid, std::time::Duration::from_secs(3)))
            })
            .map(|(name, _)| *name)
            .collect();
        for (_, pid_file) in &pid_files {
            kill_recorded_pid(pid_file);
        }
        assert!(
            finished && status.success(),
            "child run failed ({status}, finished: {finished})\n--- child stderr\n{child_stderr}"
        );
        assert!(
            recorded.iter().all(|(_, pid)| pid.is_some()),
            "the fake never recorded a pid: {recorded:?}"
        );
        let elapsed: Vec<f64> = std::fs::read_to_string(dir.path().join("elapsed"))
            .unwrap()
            .lines()
            .map(|took| took.parse().unwrap())
            .collect();
        let bound = 1.0;
        let grace = crate::installer::install::KILL_GRACE.as_secs_f64();
        let [relayed, ignoring] = elapsed[..] else {
            panic!("the child timed {elapsed:?}, not two give-ups");
        };
        // One comparison, so a red names every leg that failed.
        assert_eq!(
            (
                left,
                relayed < bound + grace,
                (bound + grace..bound + grace + grace).contains(&ignoring)
            ),
            (Vec::<&str>::new(), true, true),
            "(processes that outlived the give-up, a sudo that exited on the relayed \
             SIGTERM returned within the kill grace, a command that ignores SIGTERM was \
             killed once the grace passed and within the pipe grace after it); the \
             give-ups took {elapsed:?} s"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("result")).unwrap(),
            "error: sudo timed out after 1 s|true\n\
             error: sudo timed out after 1 s|true",
            "a command past the run bound was not reported as the bound"
        );
    }

    /// Runs [`sudo_exchange`] against a recording fake `sudo` first on `PATH`,
    /// in a child process because the environment change needs a spawn. The
    /// fake refuses the way a filesystem without the exchange does.
    #[test]
    fn sudo_mv_exchange_is_one_step() {
        if std::env::var_os("PU_TEST_EXCHANGE_LOG").is_some() {
            let a = std::env::var("PU_TEST_EXCHANGE_A").unwrap();
            let b = std::env::var("PU_TEST_EXCHANGE_B").unwrap();
            let fake = std::env::var("PU_TEST_FAKE_SUDO").unwrap();
            let resolved = Command::new("sh")
                .args(["-c", "command -v sudo"])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&resolved.stdout).trim(),
                fake,
                "a real sudo would run against a system path"
            );

            let refused = sudo_exchange(Path::new(&a), Path::new(&b));
            assert!(
                matches!(refused, Ok(false)),
                "a refused mv --exchange must not read as an exchange: {refused:?}"
            );
            std::fs::write(std::env::var_os("PU_TEST_EXCHANGE_DONE").unwrap(), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        std::fs::write(
            &fake_sudo,
            "#!/bin/sh\nif [ \"$1\" = -n ]; then shift; fi\n\
             printf '%s\\n' \"$@\" > \"$PU_TEST_EXCHANGE_LOG\"\n\
             printf \"mv: cannot exchange '.p-new' and 'dest-dir': Operation not supported\\n\" >&2\nexit 1\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let log = dir.path().join("sudo-args.log");
        let done = dir.path().join("child-done");
        let a = dir.path().join("new tree");
        // Only ever passed to the fake sudo, which exits 1.
        let b = Path::new("/usr/share/plasma/plasmoids/tree");
        let path = OsString::from(format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ));

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "installer::privilege::tests::sudo_mv_exchange_is_one_step",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", path)
            .env("PU_TEST_EXCHANGE_LOG", &log)
            .env("PU_TEST_EXCHANGE_DONE", &done)
            .env("PU_TEST_EXCHANGE_A", &a)
            .env("PU_TEST_EXCHANGE_B", b)
            .env("PU_TEST_FAKE_SUDO", &fake_sudo)
            .output()
            .unwrap();
        assert!(
            output.status.success() && done.exists(),
            "child run failed: {}\n--- stderr\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );

        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            format!(
                "env\nLC_ALL=C\nmv\n--exchange\n--no-target-directory\n{}\n{}\n",
                a.display(),
                b.display()
            )
        );
    }

    /// A `--system` directory copy dereferences only the top-level link, the
    /// way the user-mode copy does: a component's own path may be a link,
    /// while a link inside the package must stay a link.
    #[test]
    fn copy_dir_as_root_follows_only_the_top_level_link() {
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;

        if is_root() {
            return; // root takes the direct `copy_dir_recursive` branch
        }

        if std::env::var_os("PU_TEST_COPY_DIR_CHILD").is_some() {
            let root = PathBuf::from(std::env::var("PU_TEST_COPY_DIR_ROOT").unwrap());
            let fake = std::env::var("PU_TEST_FAKE_SUDO").unwrap();
            let resolved = Command::new("sh")
                .args(["-c", "command -v sudo"])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&resolved.stdout).trim(),
                fake,
                "a real sudo would run against a system path"
            );

            let dest = root.join("backup");
            copy_dir_as_root(&root.join("linked"), &dest).unwrap();

            assert!(
                !std::fs::symlink_metadata(&dest)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "the top-level link was recreated as a link"
            );
            assert_eq!(
                std::fs::read_to_string(dest.join("file.txt")).unwrap(),
                "kept"
            );
            assert!(
                std::fs::symlink_metadata(dest.join("inner"))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "a link inside the package was followed"
            );
            std::fs::write(root.join("done"), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        std::fs::write(
            &fake_sudo,
            "#!/bin/sh\nif [ \"$1\" = -n ]; then shift; fi\n\
             printf '%s\\n' \"$*\" >> \"$PU_TEST_SUDO_LOG\"\nexec \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();

        let real = root.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::fs::write(real.join("file.txt"), b"kept").unwrap();
        let outside = root.join("outside.txt");
        std::fs::write(&outside, b"outside").unwrap();
        std::os::unix::fs::symlink(&outside, real.join("inner")).unwrap();
        std::os::unix::fs::symlink(&real, root.join("linked")).unwrap();

        let sudo_log = root.join("sudo.log");
        let path = OsString::from(format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ));
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "installer::privilege::tests::copy_dir_as_root_follows_only_the_top_level_link",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", path)
            .env("PU_TEST_SUDO_LOG", &sudo_log)
            .env("PU_TEST_COPY_DIR_CHILD", "1")
            .env("PU_TEST_COPY_DIR_ROOT", &root)
            .env("PU_TEST_FAKE_SUDO", &fake_sudo)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child run failed: {}\n--- stdout\n{}\n--- stderr\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );

        let log = std::fs::read_to_string(&sudo_log).unwrap();
        assert!(
            log.lines()
                .any(|line| line.starts_with("sh -c umask 022;") && line.contains(" cp -rfT -H ")),
            "the copy did not run through sudo: {log}"
        );
        assert!(
            log.lines()
                .any(|line| line.contains(" chmod -R ug-s,-t,go-w -- ")),
            "the root copy did not clear the privileged bits: {log}"
        );
    }

    /// The copies a root run makes run under umask 022 whatever the run's or
    /// sudo's umask is, and leave no setuid, setgid, sticky, group-write or
    /// other-write bit on a file or a folder; a link stays a link.
    #[test]
    fn root_copies_run_under_umask_022_and_keep_no_privileged_bits() {
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;

        if is_root() {
            return; // root takes the direct copy branch
        }

        if std::env::var_os("PU_TEST_ROOT_COPY_CHILD").is_some() {
            fn mode(path: &Path) -> u32 {
                std::fs::symlink_metadata(path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o7777
            }
            fn set(path: &Path, bits: u32) {
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(bits)).unwrap();
            }

            let root = PathBuf::from(std::env::var("PU_TEST_ROOT_COPY_ROOT").unwrap());
            let fake = std::env::var("PU_TEST_FAKE_SUDO").unwrap();
            let resolved = Command::new("sh")
                .args(["-c", "command -v sudo"])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&resolved.stdout).trim(),
                fake,
                "a real sudo would run against a system path"
            );

            let outside = root.join("outside");
            std::fs::write(&outside, b"SECRET").unwrap();
            set(&outside, 0o600);
            let src = root.join("src");
            std::fs::create_dir_all(src.join("sub")).unwrap();
            std::fs::write(src.join("setuid.sh"), b"#!/bin/sh\n").unwrap();
            std::fs::write(src.join("plain"), b"x").unwrap();
            std::fs::write(src.join("sgid"), b"x").unwrap();
            std::fs::write(src.join("sticky-file"), b"x").unwrap();
            std::fs::write(src.join("sub/inside"), b"x").unwrap();
            std::os::unix::fs::symlink(&outside, src.join("link")).unwrap();
            set(&src, 0o711);
            set(&src.join("setuid.sh"), 0o4755);
            set(&src.join("plain"), 0o666);
            set(&src.join("sgid"), 0o2755);
            set(&src.join("sticky-file"), 0o1777);
            set(&src.join("sub"), 0o1777);
            set(&src.join("sub/inside"), 0o644);
            let dest = root.join("dest");
            std::fs::create_dir_all(&dest).unwrap();
            set(&dest, 0o755);

            copy_dir_as_root(&src, &dest).unwrap();

            for (path, expected) in [
                (&dest, 0o711),
                (&dest.join("setuid.sh"), 0o755),
                (&dest.join("plain"), 0o644),
                (&dest.join("sgid"), 0o755),
                (&dest.join("sticky-file"), 0o755),
                (&dest.join("sub"), 0o755),
                (&dest.join("sub/inside"), 0o644),
            ] {
                assert_eq!(mode(path), expected, "{path:?}");
            }
            assert!(
                std::fs::symlink_metadata(dest.join("link"))
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "a link inside the copy was dereferenced"
            );
            assert_eq!(mode(&outside), 0o600, "the link's target was touched");

            let file_src = root.join("file-src");
            std::fs::write(&file_src, b"x").unwrap();
            set(&file_src, 0o4755);
            let file_dest = root.join("file-dest");
            copy_file_as_root(&file_src, &file_dest).unwrap();
            assert_eq!(mode(&file_dest), 0o755);
            assert_eq!(mode(&file_dest) & 0o7022, 0);
            assert_eq!(mode(&file_dest) & 0o444, 0o444);

            let stripped = root.join("stripped");
            std::fs::create_dir_all(stripped.join("sticky")).unwrap();
            std::fs::write(stripped.join("setuid"), b"x").unwrap();
            set(&stripped.join("sticky"), 0o1777);
            set(&stripped.join("setuid"), 0o4755);
            set(&outside, 0o666);
            std::os::unix::fs::symlink(&outside, stripped.join("link")).unwrap();
            strip_root_copy_bits(&stripped).unwrap();
            assert_eq!(mode(&outside), 0o666, "the link's target was touched");
            assert_eq!(mode(&stripped), 0o755);
            assert_eq!(mode(&stripped.join("sticky")), 0o755);
            assert_eq!(mode(&stripped.join("setuid")), 0o755);

            std::fs::write(root.join("done"), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        // A sudo that runs its command under a strict umask, as a sudoers
        // umask setting does.
        std::fs::write(
            &fake_sudo,
            "#!/bin/sh\numask 077\nif [ \"$1\" = -n ]; then shift; fi\n\
             printf '%s\\n' \"$*\" >> \"$PU_TEST_SUDO_LOG\"\nexec \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sudo_log = root.join("sudo.log");
        let path = OsString::from(format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ));
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "installer::privilege::tests::root_copies_run_under_umask_022_and_keep_no_privileged_bits",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", path)
            .env("PU_TEST_SUDO_LOG", &sudo_log)
            .env("PU_TEST_ROOT_COPY_CHILD", "1")
            .env("PU_TEST_ROOT_COPY_ROOT", &root)
            .env("PU_TEST_FAKE_SUDO", &fake_sudo)
            .output()
            .unwrap();
        assert!(
            output.status.success() && root.join("done").exists(),
            "child run failed: {}\n--- stdout\n{}\n--- stderr\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );

        let log = std::fs::read_to_string(&sudo_log).unwrap();
        for line in log.lines().filter(|line| line.contains(" cp ")) {
            assert!(
                line.starts_with("sh -c umask 022;") && !line.contains("--preserve=mode"),
                "a root copy did not run under umask 022 without --preserve=mode: {line}"
            );
        }
    }

    const SUDO_REFUSAL_CHILD: &str =
        "installer::privilege::tests::a_sudo_refusal_is_an_error_not_an_exchange_refusal";

    /// Runs [`sudo_exchange`] against a fake `sudo` that refuses to run
    /// anything, the way an unanswered authentication prompt does.
    #[test]
    fn a_sudo_refusal_is_an_error_not_an_exchange_refusal() {
        if std::env::var_os("PU_TEST_REFUSAL_RESULT").is_some() {
            let a = std::env::var("PU_TEST_EXCHANGE_A").unwrap();
            let b = std::env::var("PU_TEST_EXCHANGE_B").unwrap();
            let resolved = Command::new("sh")
                .args(["-c", "command -v sudo"])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&resolved.stdout).trim(),
                std::env::var("PU_TEST_FAKE_SUDO").unwrap(),
                "a real sudo would run against a system path"
            );
            let outcome = match sudo_exchange(Path::new(&a), Path::new(&b)) {
                Ok(true) => "exchanged".to_string(),
                Ok(false) => "fallback".to_string(),
                Err(e) => format!("error: {}", e.message),
            };
            std::fs::write(std::env::var_os("PU_TEST_REFUSAL_RESULT").unwrap(), outcome).unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        std::fs::write(
            &fake_sudo,
            "#!/bin/sh\nprintf 'sudo: a password is required\\n' >&2\nexit 1\n",
        )
        .unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let result = dir.path().join("result");
        let a = dir.path().join("new tree");
        // Only ever passed to the fake sudo, which runs no command.
        let b = Path::new("/usr/share/plasma/plasmoids/tree");
        let path = OsString::from(format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ));

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                SUDO_REFUSAL_CHILD,
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", path)
            .env("PU_TEST_REFUSAL_RESULT", &result)
            .env("PU_TEST_EXCHANGE_A", &a)
            .env("PU_TEST_EXCHANGE_B", b)
            .env("PU_TEST_FAKE_SUDO", &fake_sudo)
            .output()
            .unwrap();
        assert!(
            output.status.success() && result.exists(),
            "child run failed: {}\n--- stderr\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );

        let outcome = std::fs::read_to_string(&result).unwrap();
        assert!(
            outcome.starts_with("error: "),
            "a sudo refusal read as a filesystem refusal: {outcome}"
        );
        assert!(outcome.contains("a password is required"), "{outcome}");
    }

    #[test]
    fn test_is_system_path() {
        assert!(is_system_path(Path::new(
            "/usr/share/plasma/plasmoids/test"
        )));
        assert!(is_system_path(Path::new("/usr/local/share/kwin/effects")));
        assert!(is_system_path(Path::new("/lib/kde/plasma")));
        assert!(is_system_path(Path::new("/etc/xdg/plasma")));
        assert!(!is_system_path(Path::new("/home/user/.local/share/plasma")));
        assert!(!is_system_path(Path::new("/tmp/test")));
    }

    #[test]
    fn system_paths_need_sudo_when_not_root() {
        if is_root() {
            return;
        }
        assert!(needs_sudo(Path::new("/usr/share/plasma/test")));
        assert!(needs_sudo(Path::new("/usr/share/plasma/plasmoids/test")));
        assert!(needs_sudo(Path::new("/usr/local/share/kwin/effects")));
        assert!(needs_sudo(Path::new("/lib/kde/plasma")));
        assert!(needs_sudo(Path::new("/etc/xdg/something")));
    }

    #[test]
    fn no_sudo_for_user_paths() {
        assert!(!needs_sudo(Path::new("/home/user/.local/share/plasma")));
        assert!(!needs_sudo(Path::new("/tmp/test")));
    }

    /// A non-UTF-8 path survives the sudo crossing: `to_string_lossy` would
    /// turn the name into U+FFFD, so the copy would read or write a different
    /// name than the `PathBuf` the caller handed in.
    #[test]
    fn a_non_utf8_path_survives_the_sudo_crossing() {
        use std::os::unix::ffi::OsStringExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::PathBuf;

        if is_root() {
            return; // root takes the direct `fs::copy` branch
        }

        if std::env::var_os("PU_TEST_NONUTF8_CHILD").is_some() {
            let root = PathBuf::from(std::env::var("PU_TEST_NONUTF8_ROOT").unwrap());
            let fake = std::env::var("PU_TEST_FAKE_SUDO").unwrap();
            let resolved = Command::new("sh")
                .args(["-c", "command -v sudo"])
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&resolved.stdout).trim(),
                fake,
                "a real sudo would run against a system path"
            );

            let mut src_name = b"bad-".to_vec();
            src_name.push(0xFF);
            src_name.extend_from_slice(b"-name");
            let mut dest_name = b"dest-".to_vec();
            dest_name.push(0xFE);
            let src = root.join(std::ffi::OsString::from_vec(src_name.clone()));
            let dest = root.join(std::ffi::OsString::from_vec(dest_name.clone()));
            std::fs::write(&src, b"kept").unwrap();

            copy_file_as_root(&src, &dest).unwrap();

            assert_eq!(
                std::fs::read(&dest).unwrap(),
                b"kept",
                "the copy did not land under the non-UTF-8 destination name"
            );
            let log = std::fs::read(root.join("sudo.log")).unwrap();
            assert!(
                log.contains(&0xFF),
                "the sudo argv lost the non-UTF-8 byte: {:?}",
                String::from_utf8_lossy(&log)
            );
            std::fs::write(root.join("done"), b"ok").unwrap();
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake_sudo = bin.join("sudo");
        std::fs::write(
            &fake_sudo,
            "#!/bin/sh\nif [ \"$1\" = -n ]; then shift; fi\n\
             printf '%s\\n' \"$*\" >> \"$PU_TEST_SUDO_LOG\"\nexec \"$@\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_sudo, std::fs::Permissions::from_mode(0o755)).unwrap();

        let log = root.join("sudo.log");
        let path = OsString::from(format!(
            "{}:{}",
            bin.display(),
            std::env::var("PATH").unwrap_or_default()
        ));
        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "installer::privilege::tests::a_non_utf8_path_survives_the_sudo_crossing",
                "--nocapture",
                "--test-threads=1",
            ])
            .env_clear()
            .env("PATH", path)
            .env("PU_TEST_SUDO_LOG", &log)
            .env("PU_TEST_NONUTF8_CHILD", "1")
            .env("PU_TEST_NONUTF8_ROOT", &root)
            .env("PU_TEST_FAKE_SUDO", &fake_sudo)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "child failed: {}\n--- stdout\n{}\n--- stderr\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
}
