// SPDX-License-Identifier: GPL-3.0-or-later

//! The workflow-text readers both workflow test crates share.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::fs;
use std::path::{Path, PathBuf};

pub const CRATES_STEP: &str = "Publish the crates to crates.io";

pub fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .to_path_buf()
}

pub fn workflow(name: &str) -> String {
    fs::read_to_string(repo_root().join(".github/workflows").join(name)).unwrap()
}

/// What follows the `-` of a line that opens a sequence entry, the line's
/// indentation already cut: the dash stands alone or before a blank, so a
/// script's `--flag` opens none.
pub fn entry(line: &str) -> Option<&str> {
    line.strip_prefix('-')
        .filter(|rest| rest.is_empty() || rest.starts_with(char::is_whitespace))
        .map(str::trim_start)
}
