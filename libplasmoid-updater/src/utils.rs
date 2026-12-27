// SPDX-License-Identifier: GPL-3.0-or-later

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::{
    Config, Error, Event, Failure, FailureKind, Reporter, UpdateResult,
    api::ApiClient,
    checker::{check_with_components, find_installed},
    installer::{self, ComponentFailure, InstallOutcome},
    types::{AvailableUpdate, InstalledComponent, UpdateCheckResult},
};
use rayon::iter::{IntoParallelRefIterator, ParallelIterator};

pub(crate) fn validate_environment(skip_plasma_detection: bool) -> crate::Result<()> {
    if cfg!(not(target_os = "linux")) {
        return Err(Error::UnsupportedOs);
    }
    let plasma_found = skip_plasma_detection || crate::paths::is_kde();
    if !plasma_found {
        return Err(Error::NotKde);
    }
    Ok(())
}

/// Fails when `PATH` resolves no program named `bsdtar`. Only installs extract
/// archives, so only [`update`](crate::update) and [`install`](crate::install)
/// need it.
pub(crate) fn require_extractor() -> crate::Result<()> {
    match find_program("bsdtar") {
        Some(_) => Ok(()),
        None => Err(Error::MissingTool { tool: "bsdtar" }),
    }
}

/// The search path `execvp` falls back to when `PATH` is unset: glibc's
/// `confstr(_CS_PATH)` (measured 2026-12-10).
const DEFAULT_PATH: &str = "/bin:/usr/bin";

/// Returns the first candidate, in `PATH` order, that names a regular file the
/// caller may execute. An empty entry names the current directory; an empty
/// `PATH` names nothing.
fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from(DEFAULT_PATH));
    if path.is_empty() {
        return None;
    }
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable_file(candidate))
}

/// Whether `file`, after symlinks, is a regular file the caller may execute.
fn is_executable_file(file: &Path) -> bool {
    file.is_file() && nix::unistd::access(file, nix::unistd::AccessFlags::X_OK).is_ok()
}

pub(crate) fn fetch_updates(
    api_client: &ApiClient,
    config: &Config,
    reporter: &dyn Reporter,
    records: Option<&installer::RecordSites>,
) -> crate::Result<UpdateCheckResult> {
    let components = find_installed(config.system)?;
    reporter.event(&Event::Checking {
        components: components.len(),
    });
    // Closes the check part on every path out of this function, a panic
    // unwinding out of the store check included.
    let _checked = CheckedOnDrop(reporter);
    check_with_components(config, api_client, components, records)
}

/// Emits [`Event::Checked`] once when dropped, so a check that sent
/// [`Event::Checking`] always sends its closing event, a panic included.
struct CheckedOnDrop<'a>(&'a dyn Reporter);

impl Drop for CheckedOnDrop<'_> {
    fn drop(&mut self) {
        self.0.event(&Event::Checked);
    }
}

/// Decides whether a candidate update is excluded from selection.
///
/// Combines an exact-match list (matched against directory and display name)
/// with a set of regex patterns compiled once up front. Mirrors Apdatifier's
/// two rule types: `name` (exact) and `regex`.
pub(crate) struct ExcludeMatcher<'a> {
    exact: &'a [String],
    patterns: Option<regex::RegexSet>,
}

impl<'a> ExcludeMatcher<'a> {
    /// Builds a matcher, compiling `patterns` once. Invalid patterns are
    /// dropped with a warning rather than aborting the run.
    pub(crate) fn new(exact: &'a [String], patterns: &'a [String]) -> ExcludeMatcher<'a> {
        Self {
            exact,
            patterns: compile_exclude_patterns(patterns, InvalidPattern::Warn),
        }
    }

    /// Builds a matcher like [`new`](Self::new) but drops invalid patterns
    /// silently: a run's own matcher already warned about them, and a caller
    /// asking about one component after that run must not warn again.
    pub(crate) fn quiet(exact: &'a [String], patterns: &'a [String]) -> ExcludeMatcher<'a> {
        Self {
            exact,
            patterns: compile_exclude_patterns(patterns, InvalidPattern::Ignore),
        }
    }

    pub(crate) fn is_excluded(&self, update: &AvailableUpdate) -> bool {
        self.is_excluded_component(&update.installed)
    }

    /// The same rules against a bare component, for a check result that
    /// carries no [`AvailableUpdate`] for it.
    pub(crate) fn is_excluded_component(&self, component: &InstalledComponent) -> bool {
        let dir = &component.directory_name;
        let name = &component.name;

        if self.exact.iter().any(|e| e == dir || e == name) {
            return true;
        }

        match &self.patterns {
            Some(set) => set.is_match(dir) || set.is_match(name),
            None => false,
        }
    }
}

/// What compiling an exclusion set does with a pattern that does not parse.
#[derive(Clone, Copy)]
enum InvalidPattern {
    Warn,
    Ignore,
}

/// Compiles exclusion patterns into a single [`regex::RegexSet`].
///
/// Each pattern is validated individually so a single bad pattern only drops
/// itself (with a warning under [`InvalidPattern::Warn`]) instead of discarding
/// the whole set. Returns `None` when no usable pattern remains, letting the
/// matcher skip regex work entirely.
fn compile_exclude_patterns(
    patterns: &[String],
    invalid: InvalidPattern,
) -> Option<regex::RegexSet> {
    let valid: Vec<&str> = patterns
        .iter()
        .filter(|p| match regex::Regex::new(p) {
            Ok(_) => true,
            Err(e) => {
                match invalid {
                    InvalidPattern::Warn => {
                        log::warn!(target: "config", "ignoring invalid exclude pattern {p:?}: {e}");
                    }
                    InvalidPattern::Ignore => {}
                }
                false
            }
        })
        .map(String::as_str)
        .collect();

    if valid.is_empty() {
        return None;
    }

    regex::RegexSet::new(&valid).ok()
}

/// Applies `config`'s exclusion rules to a check result: excluded components
/// leave `updates` and `unmatched`, and their names land in `skipped`.
///
/// [`check`](crate::check) and [`update`](crate::update) each call it on their
/// own result, and every later stage works on the filtered list;
/// [`install`](crate::install) applies no exclusions.
///
/// A component with no matching download is filtered here too: an excluded
/// component the store could not serve stays a skip, never a failure row.
pub(crate) fn apply_exclusions(
    mut result: UpdateCheckResult,
    config: &Config,
) -> UpdateCheckResult {
    let matcher = ExcludeMatcher::new(&config.excluded_packages, &config.excluded_patterns);
    let mut selected = Vec::new();
    for update in result.updates.drain(..) {
        if matcher.is_excluded(&update) {
            result.skipped.push(update.installed.name);
        } else {
            selected.push(update);
        }
    }
    result.updates = selected;

    let mut unavailable = Vec::new();
    for entry in result.no_matching_download.drain(..) {
        if matcher.is_excluded_component(&entry.component) {
            result.skipped.push(entry.component.name);
        } else {
            unavailable.push(entry);
        }
    }
    result.no_matching_download = unavailable;

    // An excluded component is skipped for its exclusion, whatever the store
    // holds; its name is already in `skipped` from the unmatched skip.
    result
        .unmatched
        .retain(|component| !matcher.is_excluded_component(component));
    result
}

/// Installs `updates` (already exclusion-filtered) on a rayon pool of
/// [`Config::threads`] workers, emitting progress through `reporter` and
/// collecting per-component outcomes into an [`UpdateResult`].
///
/// The workers download in parallel; each install, with its backup, registry
/// write, version check and the restore a failure needs, waits for the run's
/// one install slot, so installs run one at a time, each starting once its
/// download has finished and the slot is free.
pub(crate) fn install_updates(
    updates: &[AvailableUpdate],
    api_client: &ApiClient,
    config: &Config,
    reporter: &dyn Reporter,
    skipped: Vec<String>,
    records: &installer::RecordSites,
) -> crate::Result<UpdateResult> {
    let _inhibit = if config.inhibit_idle {
        installer::InhibitGuard::acquire()
    } else {
        installer::InhibitGuard::None
    };

    let pool = config
        .threads
        .map_or_else(rayon::ThreadPoolBuilder::new, |thread_count| {
            rayon::ThreadPoolBuilder::new().num_threads(thread_count)
        })
        .build()
        .map_err(|e| Error::Config(format!("failed to build install thread pool: {e}")))?;

    let backups = installer::BackupLedger::default();
    let install_slot = installer::InstallSlot::new();
    let outcomes: Vec<(&AvailableUpdate, Result<InstallOutcome, ComponentFailure>)> =
        pool.install(|| {
            updates
                .par_iter()
                .map(|update| {
                    let outcome = installer::update_component(
                        update,
                        api_client.http_client(),
                        reporter,
                        &backups,
                        &install_slot,
                        records,
                    );
                    report_outcome(&update.installed, &outcome, reporter);
                    (update, outcome)
                })
                .collect()
        });
    // Retention runs once every install has finished, so no component's backup
    // can be pruned by a later component of its own type while it is still
    // being installed, and every record this run's installs left open is on
    // disk for it to spare.
    installer::prune_backups(&backups, &installer::spared_backups(records));

    let mut succeeded = Vec::new();
    let mut failed = Vec::new();

    for (update, outcome) in outcomes {
        let component = update.installed.clone();
        match outcome {
            // Verified means the version on disk is the expected one; the
            // release date is the store's for that version, in the registry's
            // date-only form.
            Ok(outcome) if outcome.verified => succeeded.push(InstalledComponent {
                version: outcome.expected_version,
                release_date: crate::registry::extract_date_from_iso(&update.release_date),
                ..component
            }),
            Ok(outcome) => failed.push(Failure {
                component,
                kind: FailureKind::Unverified,
                message: unverified_message(&outcome),
            }),
            Err(e) => failed.push(e.into_failure(component)),
        }
    }

    Ok(UpdateResult {
        succeeded,
        failed,
        skipped,
    })
}

/// Emits the per-component [`Event::Installed`] / [`Event::Failed`] for a
/// finished component. Called on the update pool's worker, as each component
/// finishes, so progress is not held back by slower siblings.
fn report_outcome(
    component: &InstalledComponent,
    outcome: &Result<InstallOutcome, ComponentFailure>,
    reporter: &dyn Reporter,
) {
    let id = component.event_id();
    match outcome {
        Ok(outcome) if outcome.verified => {
            reporter.event(&Event::Installed {
                name: component.name.clone(),
                id,
                version: outcome.expected_version.clone(),
            });
        }
        Ok(outcome) => {
            reporter.event(&Event::Failed {
                name: component.name.clone(),
                id,
                message: unverified_message(outcome),
            });
        }
        Err(e) => {
            log::debug!(target: "update", "failed for {:?}: {}", component.name, e.message);
            reporter.event(&Event::Failed {
                name: component.name.clone(),
                id,
                message: e.message.clone(),
            });
        }
    }
}

fn unverified_message(outcome: &InstallOutcome) -> String {
    let expected = &outcome.expected_version;
    match &outcome.actual_version {
        Some(actual) => format!("installed, but expected version {expected:?}, found {actual:?}"),
        None => format!("installed, but expected version {expected:?}, found (unreadable)"),
    }
}

#[cfg(test)]
mod tests {

    use super::{InstallOutcome, InvalidPattern, compile_exclude_patterns, unverified_message};

    /// Both versions are text the store or the package supplies; the stand-in
    /// for a version that could not be read stays bare.
    #[test]
    fn an_unverified_message_prints_its_versions_in_debug_form() {
        let messages = [Some("1.0\nERROR u-found"), Some(""), None].map(|actual| {
            unverified_message(&InstallOutcome {
                verified: false,
                expected_version: "2.0\nERROR u-expected".to_string(),
                actual_version: actual.map(str::to_string),
            })
        });

        assert_eq!(
            messages,
            [
                "installed, but expected version \"2.0\\nERROR u-expected\", found \"1.0\\nERROR u-found\"",
                "installed, but expected version \"2.0\\nERROR u-expected\", found \"\"",
                "installed, but expected version \"2.0\\nERROR u-expected\", found (unreadable)",
            ]
        );
    }

    #[test]
    fn compile_drops_only_the_invalid_pattern() {
        let set = compile_exclude_patterns(
            &[
                "valid".to_string(),
                "(".to_string(), // unbalanced group — invalid
            ],
            InvalidPattern::Warn,
        )
        .expect("the one valid pattern should survive");

        assert_eq!(set.len(), 1);
        assert!(set.is_match("a valid name"));
    }
}
