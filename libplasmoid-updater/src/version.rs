// SPDX-License-Identifier: GPL-3.0-or-later

use versions::Versioning;

/// Normalizes a version string for more robust parsing.
///
/// Mirrors apdatifier's `clearVer()` approach:
/// - Strips leading non-numeric/non-dot prefix (e.g., "v", "Version ")
/// - Replaces non-alphanumeric separators with dots
/// - Collapses consecutive dots
/// - Strips leading/trailing dots
pub(crate) fn normalize_version(version: &str) -> String {
    if version.is_empty() {
        return String::new();
    }

    // Find where the version number actually starts
    let start = version
        .find(|c: char| c.is_ascii_digit())
        .unwrap_or(version.len());

    let trimmed = &version[start..];
    if trimmed.is_empty() {
        return String::new();
    }

    let mut result = String::with_capacity(trimmed.len());
    let mut last_was_dot = false;

    for c in trimmed.chars() {
        if c.is_ascii_alphanumeric() {
            last_was_dot = false;
            result.push(c);
        } else {
            // Replace any non-alphanumeric with dot, but collapse consecutive dots
            if !last_was_dot && !result.is_empty() {
                result.push('.');
                last_was_dot = true;
            }
        }
    }

    // Strip trailing dot
    if result.ends_with('.') {
        result.pop();
    }

    result
}

/// Returns true when the store entry is newer than the installed component.
///
/// A leading version marker (`v8.2.0`, `V-1.2`) is ignored on both sides
/// before parsing, so it never decides which version is newer. Two parseable
/// versions then decide by ordering: a newer available version is an update
/// and an older one is not. Equal versions (the marker aside) fall to the
/// release dates, to catch "refresh" uploads where the author re-uploads the
/// same version with a newer date. An unparseable installed version against a
/// parseable available one is an update without consulting the dates; when
/// both are unparseable, or only the available one is, the dates decide.
pub(crate) fn is_update_available_with_date(
    installed_version: &str,
    available_version: &str,
    installed_date: &str,
    available_date: &str,
) -> bool {
    let installed_version = strip_version_marker(installed_version);
    let available_version = strip_version_marker(available_version);

    // Fast path: identical versions once the marker is ignored
    if !installed_version.is_empty()
        && !available_version.is_empty()
        && installed_version == available_version
    {
        return is_date_newer(installed_date, available_date);
    }

    // Parse before normalizing (preserves pre-release semantics)
    let inst_orig = Versioning::new(installed_version);
    let avail_orig = Versioning::new(available_version);

    if let (Some(inst), Some(avail)) = (&inst_orig, &avail_orig) {
        if inst < avail {
            return true;
        }
        if inst == avail {
            return is_date_newer(installed_date, available_date);
        }
        return false;
    }

    // Fall back to normalized comparison
    let inst_norm = normalize_version(installed_version);
    let avail_norm = normalize_version(available_version);

    if !inst_norm.is_empty() && !avail_norm.is_empty() && inst_norm == avail_norm {
        return is_date_newer(installed_date, available_date);
    }

    let inst_parsed = Versioning::new(&inst_norm);
    let avail_parsed = Versioning::new(&avail_norm);

    if let (Some(inst), Some(avail)) = (&inst_parsed, &avail_parsed) {
        if inst < avail {
            return true;
        }
        if inst == avail {
            return is_date_newer(installed_date, available_date);
        }
        return false;
    }

    if avail_parsed.is_some() && inst_parsed.is_none() {
        return true;
    }

    // Both unparseable and differ: we can't determine ordering,
    // so fall through to date comparison instead of assuming update.
    is_date_newer(installed_date, available_date)
}

/// Drops the marker a store version may carry before its number: `v` or `V`,
/// then any run of `.`, `-`, `_` or blanks, then a digit. Only that marker
/// goes: text of another shape (`x64`, `Aug-12-2023`) keeps its ordering.
fn strip_version_marker(version: &str) -> &str {
    let Some(rest) = version.strip_prefix(['v', 'V']) else {
        return version;
    };
    let rest = rest.trim_start_matches(|c: char| matches!(c, '.' | '-' | '_') || c.is_whitespace());
    match rest.chars().next() {
        Some(c) if c.is_ascii_digit() => rest,
        _ => version,
    }
}

/// Returns true if `available_date` is strictly newer than `installed_date`.
fn is_date_newer(installed_date: &str, available_date: &str) -> bool {
    if installed_date.is_empty() || available_date.is_empty() {
        return false;
    }
    // Compare just the date part (YYYY-MM-DD), cutting at a char boundary so
    // a multi-byte date never falls back to the whole string.
    let local_date = &installed_date[..installed_date.floor_char_boundary(10)];
    let store_date = &available_date[..available_date.floor_char_boundary(10)];
    store_date > local_date
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_strips_v_prefix() {
        assert_eq!(normalize_version("v1.2.3"), "1.2.3");
    }

    #[test]
    fn normalize_strips_non_numeric_prefix() {
        assert_eq!(normalize_version("Version 2.0"), "2.0");
    }

    #[test]
    fn normalize_preserves_semver() {
        assert_eq!(normalize_version("1.2.3"), "1.2.3");
    }

    #[test]
    fn normalize_handles_date_format() {
        assert_eq!(normalize_version("2024.01.15"), "2024.01.15");
    }

    #[test]
    fn normalize_collapses_dots() {
        assert_eq!(normalize_version("1..2...3"), "1.2.3");
    }

    #[test]
    fn normalize_replaces_non_numeric_separators() {
        assert_eq!(normalize_version("1.2.3-beta1"), "1.2.3.beta1");
    }

    #[test]
    fn normalize_empty() {
        assert_eq!(normalize_version(""), "");
    }

    #[test]
    fn equal_marked_versions_are_no_update() {
        assert!(!is_update_available_with_date("v1.0.0", "v1.0.0", "", ""));
    }

    #[test]
    fn date_comparison_does_not_panic_on_non_ascii() {
        // Multi-byte chars before byte 10 — must not panic.
        // "2024-é1-01" has é (2 bytes) making it 11 bytes; get(..10) truncates
        // to "2024-é1-0" which is still lexicographically < "2025-01-01"
        assert!(is_date_newer("2024-é1-01", "2025-01-01"));
        // "2025-ñ1-01" similarly truncates; year 2025 > 2024 so still newer
        assert!(is_date_newer("2024-01-01", "2025-ñ1-01"));
        // All multi-byte: ë (0xc3..) > '2' (0x32) so local_date > store_date
        assert!(!is_date_newer("ëëëëëëëëëë", "2025-01-01"));
    }

    #[test]
    fn date_truncation_cuts_at_a_char_boundary() {
        // Byte 10 lands inside the final "é", so the old whole-string fallback
        // compared "2024-01-0é" (whose next byte is 0xC3) and read the store's
        // "2024-01-05" as older; the floored cut compares "2024-01-0" and the
        // store date wins.
        assert!(is_date_newer("2024-01-0é", "2024-01-05T00:00:00"));
    }

    #[test]
    fn unparseable_versions_fall_back_to_date_comparison() {
        // Use strings that Versioning truly cannot parse (contain spaces)
        // and normalize to empty (no digits), so both paths yield None.
        // Both unparseable, differ, installed date newer → no update
        assert!(!is_update_available_with_date(
            "!@#",
            "***",
            "2025-06-01",
            "2024-01-01"
        ));
        // Both unparseable, differ, available date newer → update
        assert!(is_update_available_with_date(
            "!@#",
            "***",
            "2024-01-01",
            "2025-06-01"
        ));
        // Both unparseable, differ, no dates → no update (conservative)
        assert!(!is_update_available_with_date("!@#", "***", "", ""));
    }

    #[test]
    fn prerelease_detected_as_update_to_release() {
        // 1.2.3-beta1 < 1.2.3 (pre-release is older than release)
        assert!(is_update_available_with_date(
            "1.2.3-beta1",
            "1.2.3",
            "",
            ""
        ));
    }

    #[test]
    fn release_not_downgraded_to_prerelease() {
        // 1.2.3 > 1.2.3-beta1 (release is newer than pre-release)
        assert!(!is_update_available_with_date(
            "1.2.3",
            "1.2.3-beta1",
            "",
            ""
        ));
    }

    #[test]
    fn two_marked_versions_compare_by_their_numbers() {
        assert!(is_update_available_with_date("v1.0", "v2.0", "", ""));
        assert!(!is_update_available_with_date("v2.0", "v1.0", "", ""));
    }

    /// The marker a store version may carry is `v` or `V`, then any run of
    /// `.`, `-`, `_` or blanks, then a digit. It must never decide which
    /// version is newer, on either side, and no other leading text may be
    /// dropped: text of another shape is compared whole.
    #[test]
    fn a_leading_version_marker_never_decides_which_version_is_newer() {
        // (installed, available, installed date, available date, expected)
        let cases = [
            // Shapes of version the live store served on 2026-12-10.
            ("8.1.0", "v8.2.0", "", "", true),
            ("0.0.1", "v0.9.0", "", "", true),
            ("1", "v2", "", "", true),
            ("1.0", "v.1.1", "", "", true),
            ("v8.3.0", "8.2.0", "", "", false),
            // Equal once the marker is ignored: the dates decide.
            ("8.2.0", "v8.2.0", "", "", false),
            ("8.2.0", "v8.2.0", "2024-01-01", "2025-06-01", true),
            ("8.2.0", "v8.2.0", "2025-06-01", "2024-01-01", false),
            ("v8.1.0", "v8.2.0", "", "", true),
            // Adding or removing the marker on either side changes nothing.
            ("1.0", "2.0", "", "", true),
            ("v1.0", "2.0", "", "", true),
            ("1.0", "v2.0", "", "", true),
            ("V1.0", "v2.0", "", "", true),
            ("2.0", "v1.0", "", "", false),
            ("v2.0", "1.0", "", "", false),
            ("v1.0", "1.0", "", "", false),
            ("v1.0", "1.0", "2024-01-01", "2025-06-01", true),
            ("v1.0", "1.0", "2025-06-01", "2024-01-01", false),
            // Every separator between the marker and the digit is skipped.
            ("8.1.0", "v.8.2.0", "", "", true),
            ("8.1.0", "v-8.2.0", "", "", true),
            ("8.1.0", "v_8.2.0", "", "", true),
            ("9.0", "v_8.2.0", "", "", false),
            ("8.1.0", "v 8.2.0", "", "", true),
            ("8.1.0", "V-8.2.0", "", "", true),
            ("8.2.0", "v.-_ 8.2.0", "2024-01-01", "2025-06-01", true),
            // A blank is a separator like the rest, and the number behind it
            // still parses raw: a `-1` revision stays older than its release.
            ("1.2.3-1", "V 1.2.3", "", "", true),
            // The raw parse behind the marker keeps the pre-release order.
            ("v1.0.0-beta1", "1.0.0", "", "", true),
            ("1.0.0", "v1.0.0-beta1", "", "", false),
            ("v1.0.0-beta1", "v0.9.0", "", "", false),
            ("v1.0.0-beta1", "v1.0.0-beta1", "", "", false),
            (
                "v1.0.0-beta1",
                "v1.0.0-beta1",
                "2024-01-01",
                "2025-06-01",
                true,
            ),
            // A `v` with no digit behind it is no marker: it is compared as a
            // word, older than any number whatever the dates say.
            ("v2.0", "v", "", "", false),
            ("v2.0", "v", "2024-01-01", "2025-06-01", false),
            ("1.0", "v.x", "", "", false),
            ("1.0", "v.", "", "", false),
            // Text other than the marker is not stripped, so a word never
            // gains a number it never had.
            ("2.0", "x64", "", "", false),
            ("2.0", "Aug-12-2023", "", "", false),
            ("2.0", "r2", "", "", false),
            ("2.0", "latest", "", "", false),
            // A word and a blank before the number parse only once normalized.
            ("1.0", "Version 1.1", "", "", true),
            ("1.1", "Version 1.0", "", "", false),
            ("Beta 0.7", "0.6", "", "", false),
            ("1.0", "Version 1.0", "2024-01-01", "2025-06-01", true),
            // Equal versions wait for the dates, whatever the spelling.
            ("1.0", "1.0", "", "", false),
            ("1.0", "1.0", "2024-01-01", "2025-06-01", true),
            // An empty installed version takes any parseable store version; an
            // empty store version leaves the dates to decide.
            ("", "1.0", "", "", true),
            ("1.0", "", "", "", false),
            ("", "v8.2.0", "", "", true),
            ("1.0", "", "2024-01-01", "2025-06-01", true),
            ("", "", "", "", false),
            ("", "", "2024-01-01", "2025-06-01", true),
        ];
        for (installed, available, installed_date, available_date, expected) in cases {
            assert_eq!(
                is_update_available_with_date(installed, available, installed_date, available_date),
                expected,
                "installed {installed:?}, available {available:?}, dates {installed_date:?} and {available_date:?}"
            );
        }
    }

    #[test]
    fn strip_version_marker_removes_only_a_marker_before_a_digit() {
        assert_eq!(strip_version_marker("v8.2.0"), "8.2.0");
        assert_eq!(strip_version_marker("V8.2.0"), "8.2.0");
        assert_eq!(strip_version_marker("v.8.2.0"), "8.2.0");
        assert_eq!(strip_version_marker("v-8.2.0"), "8.2.0");
        assert_eq!(strip_version_marker("v_8.2.0"), "8.2.0");
        assert_eq!(strip_version_marker("v 8.2.0"), "8.2.0");
        assert_eq!(strip_version_marker("v.-_ 8.2.0"), "8.2.0");
        assert_eq!(strip_version_marker("v1.0.0-beta1"), "1.0.0-beta1");
        assert_eq!(strip_version_marker("v"), "v");
        assert_eq!(strip_version_marker("v."), "v.");
        assert_eq!(strip_version_marker("v.x"), "v.x");
        assert_eq!(strip_version_marker("Version 1.0"), "Version 1.0");
        assert_eq!(strip_version_marker("x64"), "x64");
        assert_eq!(strip_version_marker("1.0"), "1.0");
        assert_eq!(strip_version_marker(""), "");
    }
}
