// SPDX-License-Identifier: GPL-3.0-or-later

//! The stderr log backend: `-q` keeps errors, the default keeps warnings,
//! `-v` adds info and `-vv` debug. A record written by another crate only
//! reaches stderr at warning level and above, whatever the verbosity allows.
//! `RUST_LOG` is deliberately not consulted.

use std::sync::OnceLock;

use libplasmoid_updater::cli::{Stream, print_above, styled};
use log::{Level, LevelFilter, Log, Metadata, Record};

static LOGGER: OnceLock<StderrLogger> = OnceLock::new();

/// The crates of this program: the library and this binary. A record's target
/// says nothing about its writer, since our own lines carry short targets
/// (`discovery`, `resolver`) and another crate's default target is its module
/// path.
const OUR_CRATES: [&str; 2] = ["libplasmoid_updater", "plasmoid_updater"];

/// Installs the logger, once per process.
pub fn init(quiet: bool, verbose: u8) {
    let logger = LOGGER.get_or_init(|| StderrLogger {
        max_level: level_filter(quiet, verbose),
        color: styled(Stream::Stderr),
    });
    if log::set_logger(logger).is_ok() {
        log::set_max_level(logger.max_level);
    }
}

fn level_filter(quiet: bool, verbose: u8) -> LevelFilter {
    if quiet {
        return LevelFilter::Error;
    }
    match verbose {
        0 => LevelFilter::Warn,
        1 => LevelFilter::Info,
        _ => LevelFilter::Debug,
    }
}

/// Whether `module_path` names one of this program's crates: a record without
/// a module path counts as another crate's.
fn is_our_module(module_path: Option<&str>) -> bool {
    module_path
        .and_then(|path| path.split("::").next())
        .is_some_and(|krate| OUR_CRATES.contains(&krate))
}

/// Whether a record at `level`, written by the crate `module_path` names,
/// passes `max_level`: our own lines follow the verbosity alone, another
/// crate's only at warning level and above and never past what the verbosity
/// allows.
fn allows(level: Level, module_path: Option<&str>, max_level: LevelFilter) -> bool {
    if level > max_level {
        return false;
    }
    level <= Level::Warn || is_our_module(module_path)
}

struct StderrLogger {
    max_level: LevelFilter,
    color: bool,
}

impl StderrLogger {
    /// The line `record` prints, or `None` when the filter drops it.
    fn render(&self, record: &Record<'_>) -> Option<String> {
        allows(record.level(), record.module_path(), self.max_level)
            .then(|| line(record.level(), &record.args().to_string(), self.color))
    }
}

impl Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= self.max_level
    }

    fn log(&self, record: &Record<'_>) {
        if let Some(line) = self.render(record) {
            print_above(&line);
        }
    }

    fn flush(&self) {}
}

/// One log line: `<level>: <message>`, the level lowercase and bold only on a
/// terminal that takes colour.
///
/// A message's own newlines keep their lines under the single entry, indented,
/// so a multi-line message never reads as several log entries.
fn line(level: Level, message: &str, color: bool) -> String {
    let level = level.as_str().to_ascii_lowercase();
    let message = message.trim_end_matches('\n').replace('\n', "\n  ");
    if color {
        format!("\u{1b}[1m{level}:\u{1b}[0m {message}")
    } else {
        format!("{level}: {message}")
    }
}
