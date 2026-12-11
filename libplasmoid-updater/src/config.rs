// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;
use std::sync::LazyLock;

use crate::{InstalledComponent, utils::ExcludeMatcher};

/// Default embedded widgets-id mapping file provided by Apdatifier.
///
/// This file maps component directory names to KDE Store content IDs
/// and is used as a fallback when other resolution methods fail.
const DEFAULT_WIDGETS_ID: &str = include_str!("../widgets-id");

static DEFAULT_WIDGETS_TABLE: LazyLock<HashMap<String, u64>> =
    LazyLock::new(|| Config::parse_widgets_id(DEFAULT_WIDGETS_ID));

/// The OCS base URL every store request uses unless
/// [`Config::with_api_url`] overrides it.
pub(crate) const DEFAULT_BASE_URL: &str = "https://api.kde-look.org/ocs/v1";

/// Configuration for libplasmoid-updater operations.
///
/// This struct contains all configuration options used by the library.
/// Library consumers (like topgrade or other automation tools) build it with
/// [`Config::new`] and the `with_*` methods, without needing config file
/// parsing. The struct is `#[non_exhaustive]`: build it through those methods,
/// never a struct literal from outside this crate.
///
/// # Examples
///
/// ## Basic Configuration
///
/// ```rust
/// use libplasmoid_updater::Config;
///
/// let config = Config::new();
/// ```
///
/// ## With Custom Settings
///
/// ```rust
/// use libplasmoid_updater::Config;
/// use std::collections::HashMap;
///
/// let mut widgets_table = HashMap::new();
/// widgets_table.insert("com.example.widget".to_string(), 123456);
///
/// let config = Config::new()
///     .with_excluded_packages(vec!["problematic-widget".to_string()])
///     .with_widgets_id_table(widgets_table)
///     .with_api_url("https://mirror.example.org/ocs/v1");
/// ```
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
    /// If `true`, operate on system-wide components (in `/usr/share`).
    /// If `false` (default), operate on user components (in `~/.local/share`).
    /// System operations require root privileges.
    pub system: bool,

    /// Packages to exclude from updates.
    ///
    /// Can match either directory names (e.g., "org.kde.plasma.systemmonitor")
    /// or display names (e.g., "System Monitor"). [`check`](crate::check) and
    /// [`update`](crate::update) apply these rules to their own run: an
    /// excluded component leaves
    /// [`CheckResult::available_updates`](crate::CheckResult::available_updates)
    /// and is listed in [`CheckResult::skipped`](crate::CheckResult::skipped).
    /// [`install`](crate::install) applies no exclusions: it installs the
    /// selection it is given as-is.
    pub excluded_packages: Vec<String>,

    /// Regex patterns to exclude from updates.
    ///
    /// Each pattern is matched (unanchored) against both the directory name
    /// and the display name of every candidate. Complements
    /// [`excluded_packages`](Self::excluded_packages), which matches exactly.
    /// Invalid patterns are dropped with a warning rather than aborting the
    /// run. Applied like `excluded_packages`: by [`check`](crate::check) and
    /// [`update`](crate::update), never by [`install`](crate::install).
    pub excluded_patterns: Vec<String>,

    /// Widget ID fallback table mapping directory names to KDE Store content IDs.
    ///
    /// This table is used as a fallback when content ID resolution via KNewStuff
    /// registry or exact name matching fails. The library uses a three-tier
    /// resolution strategy:
    ///
    /// 1. KNewStuff registry lookup (most reliable)
    /// 2. Exact name match from KDE Store API
    /// 3. Fallback to this widgets_id_table
    ///
    /// # Format
    ///
    /// - Key: Component directory name (e.g., "org.kde.plasma.systemmonitor")
    /// - Value: KDE Store content ID (numeric)
    ///
    /// [`Config::new`] starts from the table embedded in the library at compile
    /// time (the `widgets-id` file); no file is read at runtime. Library
    /// consumers can replace it with [`Config::with_widgets_id_table`], an
    /// empty map included.
    pub widgets_id_table: HashMap<String, u64>,

    /// The OCS base URL every store request (listing and per-id lookup)
    /// targets.
    ///
    /// Defaults to `https://api.kde-look.org/ocs/v1`. Point it at a mirror or
    /// a local fake store with [`Config::with_api_url`].
    pub api_url: String,

    /// Maximum number of components in flight at once: downloading, waiting for
    /// the install slot, or installing.
    ///
    /// Installs run one at a time whatever this is: each component's backup,
    /// install, registry write and version check wait for the one before to
    /// finish, and a failed install's restore runs before the next install
    /// starts. A tool that outlives its timeout kill keeps running beside the
    /// next install.
    ///
    /// `None` (default) uses the number of logical CPU threads available.
    /// `Some(n)` pins the pool to exactly `n` threads.
    pub threads: Option<usize>,

    /// When `true`, skip KDE Plasma environment detection and proceed regardless.
    pub skip_plasma_detection: bool,

    /// When `true` (default), inhibit system idle/sleep/shutdown during installs.
    ///
    /// Uses a 3-tier fallback: logind DBus → `systemd-inhibit` subprocess → no-op.
    /// Set to `false` if the caller handles its own power management inhibition.
    pub inhibit_idle: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            system: false,
            excluded_packages: Vec::new(),
            excluded_patterns: Vec::new(),
            widgets_id_table: DEFAULT_WIDGETS_TABLE.clone(),
            api_url: DEFAULT_BASE_URL.to_string(),
            threads: None,
            skip_plasma_detection: false,
            inhibit_idle: true,
        }
    }
}

impl Config {
    /// Creates a configuration with the default values, the same as
    /// [`Config::default`].
    ///
    /// Default values:
    /// - `system`: false (user components)
    /// - `excluded_packages`: empty
    /// - `widgets_id_table`: loaded from embedded widgets-id file
    /// - `api_url`: `https://api.kde-look.org/ocs/v1`
    ///
    /// The embedded widgets-id table provides fallback content ID mappings
    /// for components that cannot be resolved via KNewStuff registry or
    /// exact name matching.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets whether to operate on system-wide components.
    ///
    /// When true, the library scans and updates components in `/usr/share`
    /// instead of `~/.local/share`. System operations require root privileges.
    ///
    /// # Example
    ///
    /// ```rust
    /// use libplasmoid_updater::Config;
    ///
    /// let config = Config::new().with_system(true);
    /// ```
    pub fn with_system(mut self, system: bool) -> Self {
        self.system = system;
        self
    }

    /// Sets the widgets ID fallback table.
    ///
    /// This table maps component directory names to KDE Store content IDs
    /// and is used as a fallback when other resolution methods fail.
    ///
    /// # Arguments
    ///
    /// * `table` - HashMap mapping directory names to content IDs
    ///
    /// # Example
    ///
    /// ```rust
    /// use libplasmoid_updater::Config;
    /// use std::collections::HashMap;
    ///
    /// let mut table = HashMap::new();
    /// table.insert("org.kde.plasma.systemmonitor".to_string(), 998890);
    ///
    /// let config = Config::new().with_widgets_id_table(table);
    /// ```
    pub fn with_widgets_id_table(mut self, table: HashMap<String, u64>) -> Self {
        self.widgets_id_table = table;
        self
    }

    /// Sets the list of Plasmoids to exclude from updates.
    ///
    /// [`check`](crate::check) and [`update`](crate::update) apply these rules
    /// to their own run: an excluded component leaves `available_updates` and
    /// is listed in `skipped`. [`install`](crate::install) ignores these rules
    /// and installs the selection it is given. The list can contain either
    /// directory names or display names.
    ///
    /// # Arguments
    ///
    /// * `packages` - Vector of package names to exclude
    ///
    /// # Example
    ///
    /// ```rust
    /// use libplasmoid_updater::Config;
    ///
    /// let config = Config::new()
    ///     .with_excluded_packages(vec![
    ///         "org.kde.plasma.systemmonitor".to_string(),
    ///         "Problematic Widget".to_string(),
    ///     ]);
    /// ```
    pub fn with_excluded_packages(mut self, packages: Vec<String>) -> Self {
        self.excluded_packages = packages;
        self
    }

    /// Sets the list of regex patterns to exclude from updates.
    ///
    /// Each pattern is matched (unanchored) against both the directory name
    /// and the display name of every candidate. Invalid patterns are dropped
    /// with a warning when the update run starts. Like
    /// [`with_excluded_packages`](Self::with_excluded_packages), these apply in
    /// [`check`](crate::check) and [`update`](crate::update), never in
    /// [`install`](crate::install).
    ///
    /// # Example
    ///
    /// ```rust
    /// use libplasmoid_updater::Config;
    ///
    /// let config = Config::new()
    ///     .with_excluded_patterns(vec![
    ///         r"^org\.kde\.".to_string(),
    ///         "weather".to_string(),
    ///     ]);
    /// ```
    pub fn with_excluded_patterns(mut self, patterns: Vec<String>) -> Self {
        self.excluded_patterns = patterns;
        self
    }

    /// Tells whether this configuration's exclusion rules exclude `component`,
    /// by the same rules [`check`](crate::check) and [`update`](crate::update)
    /// apply: an [`excluded_packages`](Self::excluded_packages) entry equal to
    /// its directory name or display name, or an
    /// [`excluded_patterns`](Self::excluded_patterns) regex matching either,
    /// unanchored.
    ///
    /// An invalid pattern matches nothing. Unlike a run, this logs no warning
    /// for it, so asking after a run on the same configuration repeats none.
    ///
    /// # Example
    ///
    /// ```rust
    /// use libplasmoid_updater::{ComponentType, Config, InstalledComponent};
    ///
    /// let widget = InstalledComponent::new(
    ///     "Weather Widget",
    ///     "org.example.weather",
    ///     ComponentType::PlasmaWidget,
    ///     "/home/me/.local/share/plasma/plasmoids/org.example.weather",
    /// );
    ///
    /// let config = Config::new().with_excluded_patterns(vec![r"\.weather$".to_string()]);
    /// assert!(config.excludes(&widget));
    /// assert!(!Config::new().excludes(&widget));
    /// ```
    pub fn excludes(&self, component: &InstalledComponent) -> bool {
        ExcludeMatcher::quiet(&self.excluded_packages, &self.excluded_patterns)
            .is_excluded_component(component)
    }

    /// Sets the OCS base URL every store request (listing and per-id lookup)
    /// targets. Defaults to `https://api.kde-look.org/ocs/v1`.
    ///
    /// Useful against a mirror or a local fake store in tests.
    ///
    /// # Example
    ///
    /// ```rust
    /// use libplasmoid_updater::Config;
    ///
    /// let config = Config::new().with_api_url("https://mirror.example.org/ocs/v1");
    /// ```
    pub fn with_api_url(mut self, url: impl Into<String>) -> Self {
        self.api_url = url.into();
        self
    }

    /// Parses a widgets-id table from a string.
    ///
    /// The format is one entry per line: `content_id directory_name`, and a
    /// `#` anywhere on a line starts a comment that runs to its end.
    pub fn parse_widgets_id(content: &str) -> HashMap<String, u64> {
        let mut table = HashMap::with_capacity(content.lines().count());
        for line in content.lines() {
            if let Some((id, name)) = parse_widgets_id_line(line) {
                table.insert(name, id);
            }
        }
        table
    }

    /// Sets the maximum number of components in flight at once.
    ///
    /// Installs run one at a time whatever this is; see
    /// [`threads`](Self::threads). By default (`None`), the library uses the
    /// number of logical CPUs. Setting this to a specific value pins the
    /// thread pool to exactly that many threads.
    ///
    /// # Example
    ///
    /// ```rust
    /// use libplasmoid_updater::Config;
    ///
    /// let config = Config::new().with_threads(4);
    /// ```
    pub fn with_threads(mut self, threads: usize) -> Self {
        self.threads = Some(threads);
        self
    }

    /// Sets whether to skip KDE Plasma environment detection.
    ///
    /// When `true`, the library proceeds without checking for the KNewStuff3
    /// registry directory. Useful for CI, testing, or non-standard KDE setups.
    ///
    /// # Example
    ///
    /// ```rust
    /// use libplasmoid_updater::Config;
    ///
    /// let config = Config::new().with_skip_plasma_detection(true);
    /// ```
    pub fn with_skip_plasma_detection(mut self, skip: bool) -> Self {
        self.skip_plasma_detection = skip;
        self
    }

    /// Sets whether to inhibit system idle/sleep/shutdown during installs.
    ///
    /// Defaults to `true`. Set to `false` if the calling application handles
    /// its own power management inhibition (e.g., a GUI app using DBus directly).
    ///
    /// # Example
    ///
    /// ```rust
    /// use libplasmoid_updater::Config;
    ///
    /// let config = Config::new().with_inhibit_idle(false);
    /// assert!(!config.inhibit_idle);
    /// ```
    pub fn with_inhibit_idle(mut self, inhibit: bool) -> Self {
        self.inhibit_idle = inhibit;
        self
    }
}

pub(crate) fn parse_widgets_id_line(line: &str) -> Option<(u64, String)> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }

    let mut parts = line.splitn(2, ' ');
    let id = parts.next()?.parse::<u64>().ok()?;
    let name = parts.next()?.split('#').next()?.trim();
    if name.is_empty() {
        return None;
    }
    Some((id, name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_widgets_id_line_valid() {
        let line = "998890 com.bxabi.bumblebee-indicator";
        let result = parse_widgets_id_line(line);
        assert_eq!(
            result,
            Some((998890, "com.bxabi.bumblebee-indicator".to_string()))
        );
    }

    #[test]
    fn test_parse_widgets_id_line_comment() {
        let line = "#2182964 adhe.menu.11 #Ignored, not a unique ID";
        let result = parse_widgets_id_line(line);
        assert_eq!(result, None);
    }

    #[test]
    fn test_parse_widgets_id_line_strips_inline_comment() {
        let line = "2182964 adhe.menu.11 #Ignored, not a unique ID";
        assert_eq!(
            parse_widgets_id_line(line),
            Some((2182964, "adhe.menu.11".to_string()))
        );
    }

    #[test]
    fn test_parse_widgets_id_line_empty() {
        let line = "";
        let result = parse_widgets_id_line(line);
        assert_eq!(result, None);
    }

    #[test]
    fn test_parse_widgets_id_table() {
        let content = "998890 com.bxabi.bumblebee-indicator\n\
                       998913 org.kde.plasma.awesomewidget\n\
                       # Comment line\n\
                       1155946 com.dschopf.plasma.qalculate\n";
        let table = Config::parse_widgets_id(content);
        assert_eq!(table.len(), 3);
        assert_eq!(table.get("com.bxabi.bumblebee-indicator"), Some(&998890));
        assert_eq!(table.get("org.kde.plasma.awesomewidget"), Some(&998913));
        assert_eq!(table.get("com.dschopf.plasma.qalculate"), Some(&1155946));
    }

    #[test]
    fn default_loads_the_embedded_widgets_id_table() {
        let default = Config::default();
        assert_eq!(default.widgets_id_table.get("adhe.menu.11"), Some(&2171750));
    }

    #[test]
    fn test_default_widgets_id_table_loads() {
        let config = Config::new();
        // Verify the embedded file is loaded and contains expected entries
        assert!(
            !config.widgets_id_table.is_empty(),
            "Default widgets_id_table should not be empty"
        );
        // Check for a few known entries from the widgets-id file
        assert_eq!(
            config.widgets_id_table.get("com.bxabi.bumblebee-indicator"),
            Some(&998890)
        );
        assert_eq!(
            config.widgets_id_table.get("org.kde.plasma.awesomewidget"),
            Some(&998913)
        );
        assert_eq!(
            config.widgets_id_table.get("adhe.menu.11"),
            Some(&2171750),
            "store id 2171750 is \"Menu 11 - plasma 6\" by the uploader adhe"
        );
    }

    /// The first component name the table lists twice, with its two lines.
    fn duplicate_name_line(content: &str) -> Option<(String, usize, usize)> {
        let mut first_line: HashMap<String, usize> = HashMap::new();
        for (index, line) in content.lines().enumerate() {
            let Some((_, name)) = parse_widgets_id_line(line) else {
                continue;
            };
            if let Some(&earlier) = first_line.get(&name) {
                return Some((name, earlier, index + 1));
            }
            first_line.insert(name, index + 1);
        }
        None
    }

    #[test]
    fn shipped_widgets_id_table_lists_every_name_once() {
        assert_eq!(
            duplicate_name_line("1 alpha\n2 alpha\n"),
            Some(("alpha".to_string(), 1, 2))
        );
        assert_eq!(duplicate_name_line("1 alpha\n2 beta\n"), None);
        assert_eq!(
            duplicate_name_line(DEFAULT_WIDGETS_ID),
            None,
            "a duplicated name silently overrides the earlier store id"
        );
    }

    /// The `#` comment lines above the table's first entry, their marks and
    /// outer blanks cut: the notice the embedded text carries.
    fn notice_text(content: &str) -> String {
        content
            .lines()
            .take_while(|line| line.is_empty() || line.trim_start().starts_with('#'))
            .filter(|line| line.trim_start().starts_with('#'))
            .map(|line| line.trim_start().trim_start_matches('#').trim())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Apdatifier's permission and warranty text, its markdown marks dropped
    /// and its words whole.
    const MIT_PERMISSION_AND_WARRANTY: &str = concat!(
        "Permission is hereby granted, free of charge, to any person obtaining a copy\n",
        "of this software and associated documentation files (the \"Software\"), to deal\n",
        "in the Software without restriction, including without limitation the rights\n",
        "to use, copy, modify, merge, publish, distribute, sublicense, and/or sell\n",
        "copies of the Software, and to permit persons to whom the Software is\n",
        "furnished to do so, subject to the following conditions:\n",
        "\n",
        "The above copyright notice and this permission notice shall be included in all\n",
        "copies or substantial portions of the Software.\n",
        "\n",
        "THE SOFTWARE IS PROVIDED \"AS IS\", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR\n",
        "IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,\n",
        "FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE\n",
        "AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER\n",
        "LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,\n",
        "OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE\n",
        "SOFTWARE.",
    );

    #[test]
    fn the_shipped_widgets_table_carries_its_notice_and_keeps_its_entries() {
        assert_eq!(notice_text("# a notice\n1 name\n"), "a notice");
        assert_eq!(
            notice_text("# a notice\n\n1 name\n"),
            "a notice",
            "the blank line between the notice and the table is no notice line"
        );
        assert_eq!(
            notice_text("1 name\n"),
            "",
            "an entry line is no notice line"
        );
        assert_eq!(
            notice_text("1 name\n# a notice\n"),
            "",
            "a comment below an entry is no notice"
        );
        let notice = notice_text(DEFAULT_WIDGETS_ID);
        assert!(
            notice.contains("Copyright (c) 2023 exequtic"),
            "the notice carries Apdatifier's copyright line:\n{notice}"
        );
        assert!(
            notice.contains(MIT_PERMISSION_AND_WARRANTY),
            "the notice carries the whole permission and warranty text, word for word:\n{notice}"
        );
        assert!(
            notice.lines().any(|line| line.contains("Apdatifier")
                && line.contains("https://github.com/exequtic/apdatifier")),
            "the notice names Apdatifier and its repository as the source:\n{notice}"
        );
        let table = Config::parse_widgets_id(DEFAULT_WIDGETS_ID);
        assert_eq!(table.len(), 191, "the notice lines carry no entry away");
        let mut entries: Vec<String> = table
            .iter()
            .map(|(name, id)| format!("{name} {id}"))
            .collect();
        entries.sort();
        assert_eq!(
            format!("{:x}", md5::compute(entries.join("\n"))),
            "bf3c7a630086888dd7e23137b5fa1e12",
            "the notice leaves every entry of the parsed table as it shipped"
        );
    }

    #[test]
    fn test_config_with_custom_widgets_id_table() {
        let mut custom_table = HashMap::new();
        custom_table.insert("custom.widget".to_string(), 123456);

        let config = Config::new().with_widgets_id_table(custom_table.clone());

        // Should use custom table, not default
        assert_eq!(config.widgets_id_table, custom_table);
        assert_eq!(config.widgets_id_table.get("custom.widget"), Some(&123456));
        // Default entry should not be present
        assert_eq!(
            config.widgets_id_table.get("com.bxabi.bumblebee-indicator"),
            None
        );
    }

    #[test]
    fn default_widgets_table_is_cached() {
        // Creating multiple configs should all have the same table
        let config1 = Config::new();
        let config2 = Config::new();
        assert_eq!(config1.widgets_id_table, config2.widgets_id_table);
        assert!(!config1.widgets_id_table.is_empty());
    }

    #[test]
    fn cached_table_matches_fresh_parse() {
        let cached = &*DEFAULT_WIDGETS_TABLE;
        let fresh = Config::parse_widgets_id(DEFAULT_WIDGETS_ID);
        assert_eq!(cached, &fresh);
    }
}
