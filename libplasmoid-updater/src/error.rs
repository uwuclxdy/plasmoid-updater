// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::PathBuf;

/// Errors that mean a run could not start or finish.
///
/// A problem with one component (a failed download, a checksum mismatch, a
/// failed install) is not an [`Error`]: it is a [`Failure`](crate::Failure)
/// row inside the returned [`UpdateResult`](crate::UpdateResult), and the rest
/// of the run continues.
///
/// The enum is `#[non_exhaustive]`: a new variant is not a breaking change, so
/// match with a wildcard arm. The struct-like variants that carry fields are
/// `#[non_exhaustive]` as well, so a field added to one later ships in a minor
/// release: an outside match names the fields it uses and ends with `..`. The
/// tuple variants ([`Error::Network`], [`Error::Config`], [`Error::Restart`])
/// stay exhaustive: their payload never grows, and a new payload shape arrives
/// as a new variant, which the enum's own `#[non_exhaustive]` already allows.
#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
pub enum Error {
    /// The host is not Linux, the only platform this library supports.
    #[error("unsupported operating system: linux only")]
    UnsupportedOs,

    /// No KDE Plasma installation was detected.
    #[error(
        "KDE Plasma desktop environment not detected: pass --skip-plasma-detection to run anyway"
    )]
    NotKde,

    /// Another instance of this library holds the update lock.
    #[error("another plasmoid-updater instance is already running")]
    AlreadyRunning,

    /// A required external tool is not installed or not on `PATH`.
    #[error("missing required tool: {tool}")]
    #[non_exhaustive]
    MissingTool {
        /// Name of the missing executable (e.g. `bsdtar`).
        tool: &'static str,
    },

    /// A command the library ran exited nonzero.
    #[error("{}", command_error_line(.command, .status, .stderr))]
    #[non_exhaustive]
    Command {
        /// The command that failed (e.g. `systemctl`).
        command: &'static str,
        /// The exit status the command reported.
        status: std::process::ExitStatus,
        /// What the command printed on stderr, decoded lossily as UTF-8.
        stderr: String,
    },

    /// A network request to the KDE Store or a download server failed.
    #[error("network request failed {}", network_failure(.0))]
    Network(#[from] reqwest::Error),

    /// The KDE Store asked the caller to slow down (HTTP 429 or an OCS
    /// `<statuscode>200</statuscode>` answer) and the request gave up: the
    /// `Retry-After` hint asked for a wait of more than 60 seconds, the last
    /// attempt was rate limited with no usable hint, or the one request sent
    /// after a hint's wait was rate limited again.
    #[error("api rate limited, retry after backoff")]
    RateLimited,

    /// The KDE Store returned a non-success status.
    #[error("kde store returned error status {status}")]
    #[non_exhaustive]
    Api {
        /// The HTTP or OCS status code.
        status: u16,
    },

    /// A payload could not be parsed.
    #[error("failed to parse {what}: {detail}")]
    #[non_exhaustive]
    Parse {
        /// What failed to parse (e.g. `"ocs response"`).
        what: &'static str,
        /// The underlying parse error.
        detail: String,
    },

    /// A filesystem operation failed. Both the path and the underlying
    /// `std::io::Error` (with its errno) are preserved.
    #[error("{path}: {source}")]
    #[non_exhaustive]
    Io {
        /// The path the operation touched.
        path: PathBuf,
        /// The underlying I/O error.
        source: std::io::Error,
    },

    /// A configuration or environment problem the caller can fix.
    #[error("configuration error: {0}")]
    Config(String),

    /// plasmashell could not be restarted safely, or no new plasmashell came up
    /// after the restart.
    #[error("{0}")]
    Restart(String),
}

impl Error {
    /// This error's text for a message the crate builds around it: its
    /// `Display` words, with a path in its debug form and a parse detail, which
    /// can quote the text that did not parse, escaped by [`escaped_line`].
    #[expect(
        clippy::unnecessary_debug_formatting,
        reason = "the path is quoted as data: Display prints a newline in it raw"
    )]
    pub(crate) fn quoted(&self) -> String {
        match self {
            Self::Io { path, source } => format!("{path:?}: {source}"),
            Self::Parse { what, detail } => Self::Parse {
                what,
                detail: escaped_line(detail),
            }
            .to_string(),
            Self::UnsupportedOs
            | Self::NotKde
            | Self::AlreadyRunning
            | Self::MissingTool { .. }
            | Self::Command { .. }
            | Self::Network(_)
            | Self::RateLimited
            | Self::Api { .. }
            | Self::Config(_)
            | Self::Restart(_) => self.to_string(),
        }
    }
}

/// `text` on one line: every character the debug form of a string escapes is
/// escaped the same way, except quotes and backslashes, because the text quotes
/// its own values and a second escape would garble them.
pub(crate) fn escaped_line(text: &str) -> String {
    let mut line = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '"' | '\'' | '\\' => line.push(character),
            _ => line.extend(character.escape_debug()),
        }
    }
    line
}

/// `error`'s text as `reqwest` words it, its URL last. A body that broke off
/// while it was read in pieces reads the way one read whole does: `reqwest`
/// words the two differently.
pub(crate) fn request_error_line(error: &reqwest::Error) -> String {
    match error.url() {
        Some(url) if error.is_body() => {
            format!("error decoding response body for url ({url})")
        }
        _ => error.to_string(),
    }
}

/// Why a request failed, as a line about its subject ends: `(<cause>): <url>`,
/// or the cause alone when the error names no URL.
fn network_failure(error: &reqwest::Error) -> String {
    let line = request_error_line(error);
    match error.url() {
        Some(url) => {
            let cause = line
                .strip_suffix(&format!(" for url ({url})"))
                .unwrap_or(&line);
            format!("({cause}): {url}")
        }
        None => format!("({line})"),
    }
}

/// The warning that `subject` could not be fetched from the store, and why.
pub(crate) fn unavailable_line(subject: &str, error: &Error) -> String {
    match error {
        Error::Network(cause) => format!("{subject} is unavailable {}", network_failure(cause)),
        _ => format!("{subject} is unavailable: {error}"),
    }
}

/// Renders a failed command's exit status the way an error line names it: the
/// code it exited with, or the signal that killed it. Shared with the
/// installers that spawn external commands, so every site reads the same.
pub(crate) fn command_failure(command: &str, status: &std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt as _;

    match (status.code(), status.signal()) {
        (Some(code), _) => format!("{command} exited with status {code}"),
        (None, Some(signal)) => match nix::sys::signal::Signal::try_from(signal) {
            Ok(name) => format!("{command} was killed by signal {signal} ({name:?})"),
            Err(_) => format!("{command} was killed by signal {signal}"),
        },
        (None, None) => format!("{command} exited without a status code"),
    }
}

/// Renders what a command printed on stderr as one line: each line trimmed,
/// blank lines dropped, the rest joined by one space. All-blank output renders
/// empty.
pub(crate) fn stderr_line(stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// [`command_failure`], followed by the reason the command printed on stderr
/// rendered by [`stderr_line`]. A command that printed no reason keeps the
/// bare line.
fn command_error_line(command: &str, status: &std::process::ExitStatus, stderr: &str) -> String {
    let failure = command_failure(command, status);
    let reason = stderr_line(stderr);

    if reason.is_empty() {
        failure
    } else {
        format!("{failure}: {reason}")
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    use super::{Error, escaped_line, stderr_line, unavailable_line};

    /// The message form quotes the path; the error printed as the run's own
    /// keeps its `Display`.
    #[test]
    fn a_quoted_io_error_names_its_path_in_debug_form() {
        let error = Error::Io {
            path: "/r/forged\nERROR e-io".into(),
            source: std::io::Error::from_raw_os_error(13),
        };

        assert_eq!(
            error.quoted(),
            "\"/r/forged\\nERROR e-io\": Permission denied (os error 13)"
        );
        assert_eq!(
            error.to_string(),
            "/r/forged\nERROR e-io: Permission denied (os error 13)"
        );
    }

    /// A parse detail can quote the text that did not parse, so its line
    /// breaks are escaped while the quotes it holds stay single.
    #[test]
    fn a_quoted_parse_error_keeps_its_detail_on_one_line() {
        let error = Error::Parse {
            what: "knewstuff registry",
            detail: "\"/r/a\\nb\": unresolved entity reference &x\ny;".to_owned(),
        };

        assert_eq!(
            error.quoted(),
            "failed to parse knewstuff registry: \"/r/a\\nb\": unresolved entity reference &x\\ny;"
        );
    }

    #[test]
    fn a_quoted_error_with_no_path_reads_as_its_display() {
        assert_eq!(
            Error::Config("bad value".to_owned()).quoted(),
            "configuration error: bad value"
        );
    }

    #[test]
    fn an_escaped_line_keeps_quotes_and_backslashes_and_escapes_the_rest() {
        assert_eq!(
            escaped_line("\"/a\\nb\" isn't é\r\n\t\u{1b}[31m\u{202e}"),
            "\"/a\\nb\" isn't é\\r\\n\\t\\u{1b}[31m\\u{202e}"
        );
        assert_eq!(escaped_line(""), "");
    }

    #[test]
    fn stderr_renders_as_one_line_of_its_trimmed_non_blank_lines() {
        assert_eq!(
            stderr_line("  Job failed.  \n\n\t See the journal.\n \nfor details\n"),
            "Job failed. See the journal. for details"
        );
    }

    #[test]
    fn all_blank_stderr_renders_empty() {
        assert_eq!(stderr_line(" \n\t\n  \n"), "");
    }

    /// A request that could not be built has no URL to name, so its line ends
    /// at the cause.
    #[test]
    fn a_network_error_without_a_url_ends_at_its_cause() {
        let error = reqwest::blocking::Client::new()
            .get("no url at all")
            .build()
            .expect_err("a request to no URL must not build");
        assert!(error.url().is_none(), "the fixture must carry no URL");

        let error = Error::from(error);

        assert_eq!(error.to_string(), "network request failed (builder error)");
        assert_eq!(
            unavailable_line("catalog page 0", &error),
            "catalog page 0 is unavailable (builder error)"
        );
    }

    #[test]
    fn a_command_error_names_an_exit_status_code() {
        let error = Error::Command {
            command: "systemctl",
            status: ExitStatus::from_raw(1 << 8),
            stderr: String::new(),
        };

        assert_eq!(error.to_string(), "systemctl exited with status 1");
    }

    #[test]
    fn a_command_error_names_a_signal_death() {
        let error = Error::Command {
            command: "systemctl",
            status: ExitStatus::from_raw(9),
            stderr: String::new(),
        };

        assert_eq!(
            error.to_string(),
            "systemctl was killed by signal 9 (SIGKILL)"
        );
    }

    #[test]
    fn a_command_error_ends_with_the_reason_the_command_printed() {
        let error = Error::Command {
            command: "busctl",
            status: ExitStatus::from_raw(1 << 8),
            stderr: "Call failed: Access denied\n".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "busctl exited with status 1: Call failed: Access denied"
        );
    }

    #[test]
    fn a_command_error_names_a_signal_death_and_its_reason() {
        let error = Error::Command {
            command: "systemctl",
            status: ExitStatus::from_raw(9),
            stderr: "Terminated by the watchdog.\n".to_owned(),
        };

        assert_eq!(
            error.to_string(),
            "systemctl was killed by signal 9 (SIGKILL): Terminated by the watchdog."
        );
    }

    #[test]
    fn a_command_error_with_blank_stderr_keeps_the_bare_status_line() {
        let error = Error::Command {
            command: "systemctl",
            status: ExitStatus::from_raw(1 << 8),
            stderr: " \n\t\n  ".to_owned(),
        };

        assert_eq!(error.to_string(), "systemctl exited with status 1");
    }

    #[test]
    fn a_restart_error_renders_its_message() {
        let error = Error::Restart("no new plasmashell came up".to_owned());

        assert_eq!(error.to_string(), "no new plasmashell came up");
    }

    #[test]
    fn a_command_error_names_a_missing_status() {
        let error = Error::Command {
            command: "systemctl",
            status: ExitStatus::from_raw(0x7f),
            stderr: String::new(),
        };

        assert_eq!(error.to_string(), "systemctl exited without a status code");
    }
}
