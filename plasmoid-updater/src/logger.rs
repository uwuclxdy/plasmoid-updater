// SPDX-License-Identifier: GPL-3.0-or-later

//! The stderr log backend: `-q` keeps errors, the default keeps warnings,
//! `-v` adds info and `-vv` debug. `RUST_LOG` is deliberately not consulted.

use std::sync::OnceLock;

use libplasmoid_updater::cli::{Stream, print_above, styled};
use log::{Level, LevelFilter, Log, Metadata, Record};

static LOGGER: OnceLock<StderrLogger> = OnceLock::new();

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

struct StderrLogger {
    max_level: LevelFilter,
    color: bool,
}

impl Log for StderrLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= self.max_level
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        print_above(&line(
            record.level(),
            &record.args().to_string(),
            self.color,
        ));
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
