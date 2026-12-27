// SPDX-License-Identifier: GPL-3.0-or-later

//! Runs the release workflow's bash steps the way the Actions runner runs
//! them, against a sandbox workspace shaped like this one, a fake `gh`, and a
//! `cargo` whose `publish` is a fake (every other subcommand is the real
//! cargo, offline). No network, no real remote and no real registry is
//! reached.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod workflow_text;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use workflow_text::{CRATES_STEP, entry, workflow};

const LIB: &str = "libplasmoid-updater";
const BIN: &str = "plasmoid-updater";

/// The `run:` script (a `|` block or an inline command) of the step named
/// `step_name` in a workflow's text.
fn step_script(yaml: &str, step_name: &str) -> String {
    let marker = format!("- name: {step_name}");
    let mut lines = yaml.lines();
    lines
        .find(|line| line.trim() == marker)
        .unwrap_or_else(|| panic!("no step named {step_name:?}"));
    let run = lines
        .by_ref()
        .find(|line| {
            assert!(
                entry(line.trim_start()).is_none(),
                "step {step_name:?} has no run"
            );
            line.trim_start().starts_with("run:")
        })
        .unwrap_or_else(|| panic!("step {step_name:?} has no run"));
    let inline = run.trim_start().trim_start_matches("run:").trim();
    if inline != "|" {
        return format!("{inline}\n");
    }
    let body_indent = run.len() - run.trim_start().len() + 2;
    let mut script = String::new();
    for line in lines {
        if line.trim().is_empty() {
            script.push('\n');
        } else if line.len() - line.trim_start().len() >= body_indent {
            script.push_str(&line[body_indent..]);
            script.push('\n');
        } else {
            break;
        }
    }
    script
}

fn host_program(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").expect("PATH is set"))
        .map(|dir| dir.join(name))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("{name} not found on PATH"))
}

/// `publish` logs its argv to `$FAKE_LOG` and answers per the `FAKE_*`
/// switches; everything else runs the real cargo. The two "already exists"
/// shapes: cargo's own index check (`index`; cargo 1.99.1 prints this text as a
/// warning on a dry run, measured 2026-11-10) and the registry's refusal for a
/// version the index did not list yet (`api`; the text is read from
/// crates.io's source, never measured against a real publish).
const FAKE_CARGO: &str = r#"#!/usr/bin/env bash
args=("$@")
case "${args[0]:-}" in
  publish)
    printf '%s\n' "${args[*]}" >>"$FAKE_LOG"
    pkg=""
    for ((i = 0; i < ${#args[@]}; i++)); do
      if [ "${args[i]}" = -p ]; then pkg="${args[i + 1]}"; fi
    done
    case " ${FAKE_PUBLISH_EXISTS:-} " in
      *" ${pkg} "*)
        if [ "${FAKE_EXISTS_SHAPE:-index}" = index ]; then
          echo "error: crate ${pkg}@${FAKE_VERSION} already exists on crates.io index" >&2
        else
          echo "error: failed to publish ${pkg} v${FAKE_VERSION} to registry at https://crates.io" >&2
          echo >&2
          echo "Caused by:" >&2
          echo "  the remote server responded with an error (status 400 Bad Request): crate version \`${FAKE_VERSION}\` is already uploaded" >&2
        fi
        exit 101
        ;;
    esac
    case " ${FAKE_PUBLISH_FAIL:-} " in
      *" ${pkg} "*)
        echo "error: failed to publish ${pkg} v${FAKE_VERSION} to registry at https://crates.io" >&2
        exit 101
        ;;
    esac
    exit 0
    ;;
esac
# a `cargo` wrapper earlier on the host's PATH resolves `cargo` on PATH
# again, so this fake's own dir leaves PATH first or the wrapper finds it
PATH="${PATH#"$(dirname "$0")":}"
exec "$WORKFLOW_TEST_CARGO" "${args[@]}"
"#;

/// `release view` answers like gh 2.103.3 for a missing release (exit 1,
/// stderr exactly `release not found`) unless `FAKE_GH_RELEASE_EXISTS` is
/// set. `FAKE_GH_VIEW_ERROR` makes it fail another way: exit 1 with that
/// text on stderr (`\n` starts a new line), the shape gh 2.103.3 gave for an
/// unreachable host and for a rejected token (measured 2026-11-09). Every
/// call is logged.
const FAKE_GH: &str = r#"#!/usr/bin/env bash
printf '%s\n' "$*" >>"$FAKE_LOG"
if [ "${1:-} ${2:-}" = "release view" ]; then
  if [ -n "${FAKE_GH_VIEW_ERROR:-}" ]; then
    printf '%b\n' "$FAKE_GH_VIEW_ERROR" >&2
    exit 1
  fi
  if [ -z "${FAKE_GH_RELEASE_EXISTS:-}" ]; then
    echo "release not found" >&2
    exit 1
  fi
fi
exit 0
"#;

/// A workspace shaped like this repo's (a library and a binary member
/// inheriting `[workspace.package] version`), with the fakes first on PATH.
struct Sandbox {
    _root: tempfile::TempDir,
    repo: PathBuf,
    bin: PathBuf,
    log: PathBuf,
}

impl Sandbox {
    fn new(version: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        let bin = root.path().join("bin");
        for dir in [&repo, &bin, &repo.join("lib/src"), &repo.join("bin/src")] {
            fs::create_dir_all(dir).unwrap();
        }
        for (name, body) in [("cargo", FAKE_CARGO), ("gh", FAKE_GH)] {
            let path = bin.join(name);
            fs::write(&path, body).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let sandbox = Self {
            log: root.path().join("calls.log"),
            _root: root,
            repo,
            bin,
        };
        fs::write(
            sandbox.repo.join("Cargo.toml"),
            format!("[workspace]\nresolver = \"3\"\nmembers = [\"lib\", \"bin\"]\n\n[workspace.package]\nversion = \"{version}\"\nedition = \"2024\"\n\n[workspace.dependencies]\n{LIB} = {{ path = \"lib\", version = \"{version}\" }}\n"),
        )
        .unwrap();
        fs::write(
            sandbox.repo.join("lib/Cargo.toml"),
            format!("[package]\nname = \"{LIB}\"\nversion.workspace = true\nedition.workspace = true\npublish = true\n"),
        )
        .unwrap();
        fs::write(sandbox.repo.join("lib/src/lib.rs"), "pub fn f() {}\n").unwrap();
        fs::write(
            sandbox.repo.join("bin/Cargo.toml"),
            format!("[package]\nname = \"{BIN}\"\nversion.workspace = true\nedition.workspace = true\npublish = true\n\n[dependencies]\n{LIB} = {{ workspace = true }}\n"),
        )
        .unwrap();
        fs::write(sandbox.repo.join("bin/src/main.rs"), "fn main() {}\n").unwrap();
        sandbox
    }

    /// A workflow step's script run the way the Actions runner runs a step
    /// whose job names no shell (`bash -e {0}`: no pipefail unless the script
    /// sets it), from the repo root, with `GITHUB_REF_NAME` set to `tag`.
    fn run_step(&self, script: &str, tag: &str, envs: &[(&str, &str)]) -> Output {
        let path = format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap());
        let mut command = Command::new(host_program("bash"));
        command
            .args(["-e", "-c", script])
            .current_dir(&self.repo)
            .env("PATH", path)
            .env("WORKFLOW_TEST_CARGO", host_program("cargo"))
            .env("CARGO_NET_OFFLINE", "true")
            .env("FAKE_LOG", &self.log)
            .env("FAKE_VERSION", tag.trim_start_matches('v'))
            .env("GITHUB_REF_NAME", tag)
            .env("GITHUB_REPOSITORY", "uwuclxdy/plasmoid-updater")
            .env("GITHUB_RUN_ID", "42")
            .stdin(Stdio::null());
        for (key, value) in envs {
            command.env(key, value);
        }
        command.output().unwrap()
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The crate each logged `cargo publish` named, in call order.
    fn published(&self) -> Vec<String> {
        self.calls()
            .iter()
            .filter(|line| line.starts_with("publish"))
            .filter_map(|line| {
                let words: Vec<&str> = line.split_whitespace().collect();
                let at = words.iter().position(|word| *word == "-p")?;
                words.get(at + 1).map(|name| (*name).to_string())
            })
            .collect()
    }
}

fn stdout_lines(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect()
}

fn log(out: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

const TAG_FORMAT_STEP: &str = "Validate tag is semver";
const TAG_MANIFEST_STEP: &str = "Refuse a tag the workspace version does not match";

#[test]
fn the_tag_format_step_takes_a_prerelease_and_refuses_a_malformed_version() {
    let sandbox = Sandbox::new("0.2.1");
    let script = step_script(&workflow("release.yml"), TAG_FORMAT_STEP);
    for tag in ["v1.0.0", "v1.0.0-rc.1", "v0.1.0-alpha.2.x"] {
        let out = sandbox.run_step(&script, tag, &[]);
        assert_eq!(out.status.code(), Some(0), "{tag}:\n{}", log(&out));
    }
    for tag in [
        "v1.0",
        "v1.0.0-",
        "v01.0.0",
        "v1.0.0+build",
        "v1.0.0-01",
        "v1.0.0-rc.01",
    ] {
        let out = sandbox.run_step(&script, tag, &[]);
        assert_eq!(out.status.code(), Some(1), "{tag}:\n{}", log(&out));
        assert_eq!(
            stdout_lines(&out),
            [format!(
                "::error::tag '{tag}' is not vX.Y.Z or vX.Y.Z-PRERELEASE"
            )],
            "{tag}"
        );
    }
}

#[test]
fn validate_refuses_every_tag_when_the_members_disagree_on_the_version() {
    let script = step_script(&workflow("release.yml"), TAG_MANIFEST_STEP);
    let sandbox = Sandbox::new("0.2.1");
    fs::write(
        sandbox.repo.join("bin/Cargo.toml"),
        format!("[package]\nname = \"{BIN}\"\nversion = \"0.2.2\"\nedition.workspace = true\npublish = true\n\n[dependencies]\n{LIB} = {{ workspace = true }}\n"),
    )
    .unwrap();
    for tag in ["v0.2.1", "v0.2.2"] {
        let out = sandbox.run_step(&script, tag, &[]);
        assert_eq!(out.status.code(), Some(1), "{tag}:\n{}", log(&out));
        assert_eq!(
            stdout_lines(&out),
            [format!(
                "::error::tag {tag} does not match the workspace version '0.2.1 0.2.2'; a release bumps the version and tags it together, so a hand-pushed tag must not skip the bump"
            )],
            "{tag}:\n{}",
            log(&out)
        );
    }
}

#[test]
fn validate_refuses_a_tag_that_differs_only_in_its_prerelease_part() {
    let script = step_script(&workflow("release.yml"), TAG_MANIFEST_STEP);
    for (version, tag) in [
        ("1.0.0-rc.1", "v1.0.0-rc.2"),
        ("1.0.0-rc.1", "v1.0.0"),
        ("1.0.0", "v1.0.0-rc.1"),
    ] {
        let sandbox = Sandbox::new(version);
        let out = sandbox.run_step(&script, tag, &[]);
        assert_eq!(
            out.status.code(),
            Some(1),
            "{tag} on {version}:\n{}",
            log(&out)
        );
        assert_eq!(
            stdout_lines(&out),
            [format!(
                "::error::tag {tag} does not match the workspace version '{version}'; a release bumps the version and tags it together, so a hand-pushed tag must not skip the bump"
            )],
            "{tag} on {version}:\n{}",
            log(&out)
        );
    }
}

/// The step holds the registry token, so cargo must not build the packaged
/// crates there: that build runs every dependency's build script.
#[test]
fn the_crates_step_publishes_each_package_without_building_it() {
    let sandbox = Sandbox::new("0.2.1");
    let out = sandbox.run_step(
        &step_script(&workflow("release.yml"), CRATES_STEP),
        "v0.2.1",
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", log(&out));
    let publishes: Vec<String> = sandbox
        .calls()
        .into_iter()
        .filter(|line| line.starts_with("publish"))
        .collect();
    assert_eq!(publishes.len(), 2, "{publishes:?}");
    for call in &publishes {
        let words: Vec<&str> = call.split_whitespace().collect();
        assert!(
            words.contains(&"--locked") && words.contains(&"--no-verify"),
            "cargo publish got {call:?}"
        );
    }
}

#[test]
fn the_crates_step_stops_when_the_library_publish_fails() {
    let sandbox = Sandbox::new("0.2.1");
    let out = sandbox.run_step(
        &step_script(&workflow("release.yml"), CRATES_STEP),
        "v0.2.1",
        &[("FAKE_PUBLISH_FAIL", LIB)],
    );
    assert_ne!(out.status.code(), Some(0), "{}", log(&out));
    assert_eq!(sandbox.published(), [LIB], "{}", log(&out));
}

#[test]
fn the_crates_step_fails_a_binary_publish_after_counting_the_library() {
    let sandbox = Sandbox::new("0.2.1");
    let out = sandbox.run_step(
        &step_script(&workflow("release.yml"), CRATES_STEP),
        "v0.2.1",
        &[("FAKE_PUBLISH_EXISTS", LIB), ("FAKE_PUBLISH_FAIL", BIN)],
    );
    assert_ne!(out.status.code(), Some(0), "{}", log(&out));
    assert_eq!(sandbox.published(), [LIB, BIN], "{}", log(&out));
    let counted: Vec<String> = stdout_lines(&out)
        .into_iter()
        .filter(|line| line.ends_with("counting it as published"))
        .collect();
    assert_eq!(
        counted,
        [format!(
            "{LIB} 0.2.1 is already on crates.io; counting it as published"
        )],
        "{}",
        log(&out)
    );
}
