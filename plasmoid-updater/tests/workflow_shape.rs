// SPDX-License-Identifier: GPL-3.0-or-later

//! Structural checks on the release and CI workflows' YAML: job wiring,
//! permissions, pins and flags that running a step's script cannot observe.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod workflow_text;

use std::collections::HashMap;
use std::fs;

use workflow_text::{CRATES_STEP, entry, repo_root, workflow};

const CRATES_JOB: &str = "crates";
const UPLOAD_STEP: &str = "Upload assets to the release";

/// The lines of the job named `job` in a workflow's text: from its `  <job>:`
/// header to the next two-space-indented key.
fn job_lines<'a>(yaml: &'a str, job: &str) -> Vec<&'a str> {
    let header = format!("  {job}:");
    let mut lines = yaml.lines().skip_while(|line| *line != header);
    assert!(lines.next().is_some(), "no job named {job:?}");
    lines
        .take_while(|line| {
            let key = line.starts_with("  ")
                && !line.starts_with("   ")
                && !line.trim_start().starts_with('#');
            !key
        })
        .collect()
}

/// The value of a job-level `key:` line.
fn job_key(job: &[&str], key: &str) -> Option<String> {
    let prefix = format!("    {key}: ");
    job.iter()
        .find_map(|line| line.strip_prefix(prefix.as_str()).map(str::to_string))
}

/// The name of every job under a workflow's `jobs:` key, up to the next
/// top-level key. A job key that is not a plain `name:` line (a trailing
/// comment, a flow mapping, an alias) panics.
fn job_names(yaml: &str) -> Vec<&str> {
    yaml.lines()
        .skip_while(|line| line.trim_end() != "jobs:")
        .skip(1)
        .take_while(|line| line.is_empty() || line.starts_with([' ', '#']))
        .filter(|line| {
            line.starts_with("  ")
                && !line.starts_with("   ")
                && !line.trim_start().starts_with('#')
        })
        .map(|line| {
            line.trim_start()
                .strip_suffix(':')
                .filter(|name| {
                    !name.is_empty()
                        && name
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                })
                .unwrap_or_else(|| panic!("a job key this reader cannot parse: {line:?}"))
        })
        .collect()
}

/// Whether a `permissions` key grants `id-token: write`: `block` holds the
/// lines nested under it, `inline` the value on the key's own line. An
/// inline value other than the empty `{}`, and a block line that is not a
/// plain `scope: read|write|none`, count as a grant: this reader parses
/// neither.
fn grants_oidc(inline: &str, block: &[&str]) -> bool {
    !matches!(inline, "" | "{}")
        || block.iter().filter(|grant| !grant.is_empty()).any(|grant| {
            match grant.split_once(": ") {
                Some((scope, level))
                    if scope.chars().all(|c| c.is_ascii_lowercase() || c == '-') =>
                {
                    !matches!(level, "read" | "write" | "none")
                        || (scope == "id-token" && level == "write")
                }
                _ => true,
            }
        })
}

/// The jobs of a workflow that can ask GitHub for an OIDC token: a job's own
/// `permissions` replaces the workflow's, and a job without one inherits it.
/// A block is read past its blank and comment lines; a job's `permissions`
/// key that carries a comment on its own line is read as an empty block, so
/// a caller that needs every spelling also counts the lines of the file
/// that name the scope.
fn oidc_jobs(yaml: &str) -> Vec<&str> {
    let top: Vec<&str> = yaml
        .lines()
        .skip_while(|line| !line.starts_with("permissions:"))
        .skip(1)
        .take_while(|line| line.starts_with(' ') || line.trim().is_empty() || line.starts_with('#'))
        .map(|line| line.split('#').next().unwrap().trim())
        .filter(|grant| !grant.is_empty())
        .collect();
    let top_inline = yaml
        .lines()
        .find_map(|line| line.strip_prefix("permissions:"))
        .map_or("", |value| value.split('#').next().unwrap().trim());
    let inherited = grants_oidc(top_inline, &top);
    job_names(yaml)
        .into_iter()
        .filter(|name| {
            let job = job_lines(yaml, name);
            match job
                .iter()
                .find_map(|line| line.strip_prefix("    permissions:"))
            {
                Some(inline) => grants_oidc(
                    inline.split('#').next().unwrap().trim(),
                    &job_permissions(&job),
                ),
                None => inherited,
            }
        })
        .collect()
}

/// The keys of each step of a job, in order: what follows the step's `-`
/// on its own line (nothing when the dash stands alone or before a
/// comment), then its own eight-space keys, comments left out.
fn step_keys<'a>(job: &[&'a str]) -> Vec<Vec<&'a str>> {
    let mut steps: Vec<Vec<&'a str>> = Vec::new();
    for line in job {
        if let Some(first) = line.strip_prefix("      ").and_then(entry) {
            steps.push(if first.is_empty() || first.starts_with('#') {
                Vec::new()
            } else {
                vec![first]
            });
        } else if let (Some(step), Some(key)) = (steps.last_mut(), line.strip_prefix("        "))
            && !key.starts_with([' ', '#'])
        {
            step.push(key);
        }
    }
    steps
}

/// The job's own four-space keys, in order.
fn job_keys<'a>(job: &[&'a str]) -> Vec<&'a str> {
    job.iter()
        .filter_map(|line| line.strip_prefix("    "))
        .filter(|key| !key.starts_with([' ', '#']))
        .map(|key| key.split(':').next().unwrap())
        .collect()
}

/// A job's steps in order: the action a `uses:` step runs (its `@ref` cut),
/// or the name of a step that runs a script.
fn job_steps<'a>(job: &[&'a str]) -> Vec<&'a str> {
    step_keys(job)
        .iter()
        .map(|keys| {
            let value = |prefix: &str| keys.iter().find_map(|key| key.strip_prefix(prefix));
            if let Some(action) = value("uses: ") {
                action.split('@').next().unwrap()
            } else if let Some(name) = value("name: ") {
                name.split("  #").next().unwrap().trim()
            } else {
                "<unnamed step>"
            }
        })
        .collect()
}

/// A line or a whole text in lower case, each run of blanks one space, its
/// ends cut, and no blank left beside a `.`, `[` or `(` or before a `)`: the
/// places an expression may hold one, a line break included, inside the name
/// it reads.
fn expression_text(text: &str) -> String {
    let opens = |c: char| matches!(c, '.' | '[' | '(');
    let joins = |c: char| opens(c) || c == ')';
    let mut joined = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !(joined.is_empty() || joined.ends_with(opens) || word.starts_with(joins)) {
            joined.push(' ');
        }
        joined.push_str(word);
    }
    joined.make_ascii_lowercase();
    joined
}

/// The text inside each `${{ … }}` of a workflow, as expression text: one
/// folded across lines and one on a `#` line count, since an expression is
/// expanded in a script's comment too; prose outside one does not. A `}}`
/// inside a `'…'` string literal ends none, and one that never closes runs
/// to the end of the text.
fn expressions(yaml: &str) -> Vec<String> {
    let text = expression_text(yaml);
    let mut spans = Vec::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find("${{") {
        let body = &rest[start + 3..];
        let mut quoted = false;
        let end = body
            .char_indices()
            .find(|&(at, c)| {
                quoted ^= c == '\'';
                !quoted && body[at..].starts_with("}}")
            })
            .map_or(body.len(), |(at, _)| at);
        spans.push(body[..end].to_string());
        rest = &body[end..];
    }
    spans
}

/// The expressions of a workflow that name a repository secret, or the
/// `github` context other than by exactly its `token` or `ref` field, and
/// those this reader cannot place: one holding another `${{` (opened in a
/// comment) or a doubled quote (a single-quoted YAML scalar, or an
/// expression's own `''`).
fn stray_expressions(yaml: &str) -> Vec<String> {
    let field_ends =
        |rest: &str| !rest.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
    expressions(yaml)
        .into_iter()
        .filter(|span| {
            span.contains("secrets")
                || span.contains("${{")
                || span.contains("''")
                || !span.split("github").skip(1).all(|after| {
                    [".token", ".ref"]
                        .iter()
                        .any(|field| after.strip_prefix(field).is_some_and(field_ends))
                })
        })
        .collect()
}

/// How often a workflow's text holds `context` (given in lower case, without
/// blanks) once it is one expression text, prose and comments included: the
/// net under `stray_expressions`, which reads no span and so misplaces none.
fn reads(yaml: &str, context: &str) -> usize {
    expression_text(yaml).matches(context).count()
}

/// The lines of a workflow that grant a scope `write` on the key's own line,
/// however the grant is spaced or quoted, comments left out.
fn write_grant_lines(yaml: &str) -> usize {
    yaml.lines()
        .filter(|line| !line.trim_start().starts_with('#'))
        .filter(|line| {
            let comment_at = [" #", "\t#"]
                .iter()
                .filter_map(|mark| line.find(mark))
                .min();
            line[..comment_at.unwrap_or(line.len())]
                .chars()
                .filter(|c| !c.is_whitespace() && !matches!(c, '"' | '\''))
                .collect::<String>()
                .contains(":write")
        })
        .count()
}

/// The `uses:` value a workflow line opens, a trailing comment cut, and the
/// line that carries it: a step's own `- uses: …` line with any blanks after
/// its dash, or a named step's `uses:` key. A bare `uses:` takes its value
/// from the next line.
fn uses_ref<'a>(line: &'a str, next: Option<&'a str>) -> Option<(&'a str, &'a str)> {
    let rest = line.trim_start();
    let value = entry(rest).unwrap_or(rest).strip_prefix("uses:")?;
    let value = value.split(" #").next().unwrap_or(value).trim();
    if !value.is_empty() {
        return Some((value, line));
    }
    Some(match next {
        Some(next) => (next.split(" #").next().unwrap_or(next).trim(), next),
        None => (value, line),
    })
}

/// Whether a line spells a `uses` key `uses_ref` does not read: quoted,
/// inside a flow mapping or with a blank before its colon. Comments are left
/// out.
fn hides_uses_key(line: &str) -> bool {
    uses_ref(line, None).is_none()
        && !line.trim_start().starts_with('#')
        && line
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '"' | '\''))
            .collect::<String>()
            .contains("uses:")
}

/// Whether a `uses:` value pins its action to a full commit: exactly 40
/// hexadecimal digits after the `@`. A tag, a branch, a short commit and a
/// quoted spelling are no pin.
fn pinned_to_commit(value: &str) -> bool {
    value
        .rsplit_once('@')
        .is_some_and(|(_, rev)| rev.len() == 40 && rev.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The lines of a job that run `cargo`, comments left out.
fn cargo_lines<'a>(job: &[&'a str]) -> Vec<&'a str> {
    job.iter()
        .map(|line| line.trim())
        .filter(|line| !line.starts_with('#'))
        .filter(|line| {
            line.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
                .any(|word| word == "cargo")
        })
        .collect()
}

/// Every action of every workflow names a full commit and the ref it came
/// from, and one commit serves an action wherever the workflows use it, so no
/// action can change under a released commit without a diff here.
#[test]
fn every_workflow_pins_each_action_to_a_commit_with_the_ref_it_came_from() {
    for refused in [
        "      - uses: actions/checkout@v7\n",
        "      - uses: actions/checkout@main\n",
        "      - uses: actions/checkout@3d3c42e5aac5\n",
        "      - uses: \"actions/checkout@v7\"\n",
        "      - uses: actions/checkout@\n",
        "      - uses: ./local/action\n",
        "        uses: actions/download-artifact@v8\n",
        "      -  uses: actions/checkout@v7\n",
        "      - uses:\n",
    ] {
        let (value, _) =
            uses_ref(refused, None).unwrap_or_else(|| panic!("no uses value: {refused:?}"));
        assert!(
            !pinned_to_commit(value),
            "a tag, a branch, a short commit and a quoted ref are no pin: {refused:?}"
        );
    }
    let accepted = "      - uses: actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1 # v7\n";
    assert_eq!(
        uses_ref(accepted, None).map(|(value, _)| value),
        Some("actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"),
        "a commit pin's value is read with its comment cut"
    );
    assert_eq!(
        uses_ref("      - uses:\n", Some("          actions/checkout@v7\n"))
            .map(|(value, _)| value),
        Some("actions/checkout@v7"),
        "a value on the next line is read"
    );
    for hidden in [
        "      - {uses: actions/checkout@v7}\n",
        "      - \"uses\": actions/checkout@v7\n",
        "      - 'uses': actions/checkout@v7\n",
        "      - uses : actions/checkout@v7\n",
    ] {
        assert!(
            hides_uses_key(hidden),
            "a `uses` key this reader cannot parse must fail, not pass: {hidden:?}"
        );
    }
    assert!(
        !hides_uses_key("      # uses: actions/checkout@v7\n"),
        "a comment naming the key is not a step"
    );
    let dir = repo_root().join(".github/workflows");
    let mut names = Vec::new();
    let mut pins: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for path in fs::read_dir(&dir)
        .unwrap()
        .map(|file| file.unwrap().path())
        .filter(|path| path.is_file())
    {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        let text = fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        for (at, line) in lines.iter().enumerate() {
            let Some((value, carrier)) = uses_ref(line, lines.get(at + 1).copied()) else {
                assert!(
                    !hides_uses_key(line),
                    "{name} spells a `uses` key this reader cannot parse: {line:?}"
                );
                continue;
            };
            assert!(
                pinned_to_commit(value),
                "{name} names an action by no full commit: {line:?}"
            );
            assert!(
                carrier
                    .split_once(" # ")
                    .is_some_and(|(_, origin)| !origin.trim().is_empty()),
                "{name} names no tag or branch for its pin: {line:?}"
            );
            let (action, rev) = value.rsplit_once('@').unwrap();
            pins.entry(action.to_string())
                .or_default()
                .push((name.clone(), rev.to_string()));
        }
        names.push(name);
    }
    for (action, found) in &pins {
        let first = &found[0].1;
        for (file, rev) in found {
            assert_eq!(
                rev, first,
                "{action} is pinned to one commit across the workflows, and {file} disagrees"
            );
        }
    }
    for pinned in ["ci.yml", "release.yml"] {
        assert!(
            names.iter().any(|name| name == pinned),
            "the workflows directory holds {pinned}: {names:?}"
        );
    }
}

/// The `with:` options of the job's `actions/checkout` step.
fn checkout_options<'a>(job: &[&'a str]) -> Vec<&'a str> {
    let Some(checkout) = job
        .iter()
        .position(|line| line.trim().starts_with("- uses: actions/checkout@"))
    else {
        return Vec::new();
    };
    job[checkout + 1..]
        .iter()
        .take_while(|line| entry(line.trim_start()).is_none())
        .map(|line| line.trim())
        .collect()
}

/// The lines nested under the job's own `permissions:` key, blank and
/// comment lines left out, trailing comments cut.
fn job_permissions<'a>(job: &[&'a str]) -> Vec<&'a str> {
    job.iter()
        .skip_while(|line| line.trim_end() != "    permissions:")
        .skip(1)
        .take_while(|line| {
            line.starts_with("     ")
                || line.trim().is_empty()
                || line.trim_start().starts_with('#')
        })
        .map(|line| line.split('#').next().unwrap().trim())
        .filter(|grant| !grant.is_empty())
        .collect()
}

#[test]
fn the_job_that_builds_the_assets_holds_no_oidc_token() {
    let nested = "jobs:\n  a:\n    steps:\n      - uses: x\n        with:\n          permissions: none\n  b:\n    permissions:\n      contents: read  # tree\n      id-token: write\n    steps: []\n";
    assert!(
        job_permissions(&job_lines(nested, "a")).is_empty(),
        "a step's own `permissions` option is not the job's block"
    );
    assert_eq!(
        job_permissions(&job_lines(nested, "b")),
        ["contents: read", "id-token: write"]
    );
    let spread = "jobs:\n  b:\n    permissions:\n      contents: read\n\n      # why\n      packages:\n        write\n    steps: []\n";
    assert_eq!(
        job_permissions(&job_lines(spread, "b")),
        ["contents: read", "packages:", "write"],
        "a grant past a blank or comment line is read, its level on the next line too"
    );
    let yaml = workflow("release.yml");
    let build = job_lines(&yaml, "build");
    assert_eq!(
        job_permissions(&build),
        ["contents: read"],
        "crates.io's trusted publisher cannot tell one job of this workflow from another, so a job that runs every dependency's build script must not be able to ask for an OIDC token"
    );
    assert!(
        !build
            .iter()
            .any(|line| line.contains("actions/attest-build-provenance@")),
        "the attestation needs `id-token: write`, so it cannot run in the build job"
    );
    let publish = job_lines(&yaml, "publish");
    assert_eq!(
        job_permissions(&publish),
        ["contents: write", "id-token: write", "attestations: write"]
    );
    let at = |needle: &str| {
        publish
            .iter()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("the publish job has no {needle:?}"))
    };
    let download = at("actions/download-artifact@");
    let attest = at("actions/attest-build-provenance@");
    let upload = at("- name: Upload assets to the release");
    assert!(
        download < attest && attest < upload,
        "the assets are attested once downloaded and before they reach the release"
    );
    let subjects: Vec<&str> = publish[attest..upload]
        .iter()
        .filter_map(|line| line.trim().strip_prefix("subject-path: "))
        .collect();
    assert_eq!(subjects, ["artifacts/plasmoid-updater-*"]);
}

/// Every job of the release workflow is listed, so a new one fails here
/// until it is added with what its token may do, and a listed job that can
/// ask for an OIDC token fails once it gains a step. The readers take the
/// plain spellings only, so the whole file is read too: the OIDC scope's
/// name and a `write` level on its key's own line are counted on every line
/// that is not a comment, and every `${{ … }}` expression, a script's `#`
/// line included, may name the `github` context by exactly its `token` or
/// `ref` field and no repository secret; under that, the text as a whole,
/// prose included, spells no secret and no read of the whole context.
/// What this cannot see: a listed script step edited to compile through
/// something other than `cargo` (a `make`, a script file), an expression
/// whose braces, quotes or context name are written with a YAML escape (a
/// secret so spelled still reds the text-wide count), and a credential an
/// action reads through its own input default.
#[test]
fn no_job_that_can_ask_for_an_oidc_token_runs_dependency_code() {
    let yaml = workflow("release.yml");
    assert_eq!(
        job_names(&yaml),
        ["validate", "build", "package", "publish", CRATES_JOB],
        "a new job is read for what its token may do beside the code it runs before it is listed here"
    );
    assert_eq!(
        oidc_jobs(&yaml),
        ["publish", CRATES_JOB],
        "crates.io's trusted publisher cannot tell one job of this workflow from another, so every job holding `id-token: write` can buy a registry token"
    );
    let publish = job_lines(&yaml, "publish");
    assert_eq!(
        job_steps(&publish),
        [
            "actions/download-artifact",
            "actions/attest-build-provenance",
            "Generate sha256sums.txt",
            UPLOAD_STEP
        ],
        "a step added to a job holding an OIDC token is checked for dependency code before it is listed here"
    );
    assert_eq!(
        cargo_lines(&publish),
        Vec::<&str>::new(),
        "the publish job handles built files only"
    );
    let crates = job_lines(&yaml, CRATES_JOB);
    assert_eq!(
        job_steps(&crates),
        [
            "actions/checkout",
            "dtolnay/rust-toolchain",
            "rust-lang/crates-io-auth-action",
            CRATES_STEP
        ],
        "a step added to a job holding an OIDC token is checked for dependency code before it is listed here"
    );
    assert_eq!(
        cargo_lines(&crates),
        [r#"if cargo publish --locked --no-verify -p "$crate" 2>&1 | tee "$log"; then"#],
        "the only cargo call beside the registry token is a publish that builds nothing"
    );
    let lines_holding = |needle: &str| {
        yaml.lines()
            .filter(|line| !line.trim_start().starts_with('#') && line.contains(needle))
            .count()
    };
    assert_eq!(
        lines_holding("id-token"),
        2,
        "only the publish and crates jobs name the OIDC scope, so a grant spelled past the readers above still fails here"
    );
    assert_eq!(
        lines_holding("write-all"),
        0,
        "`write-all` grants `id-token: write` too"
    );
    assert_eq!(
        write_grant_lines(&yaml),
        4,
        "the publish job's three write scopes and the crates job's one are the file's only write grants on a key's own line"
    );
    for expression in ["secrets", "github[", "toJSON("] {
        assert_eq!(
            lines_holding(expression),
            0,
            "the workflow reads no repository secret, and the repo token by one spelling only: {expression}"
        );
    }
    assert_eq!(
        stray_expressions(&yaml),
        Vec::<String>::new(),
        "an expression names the github context by exactly its `token` or `ref` field, and no repository secret"
    );
    for context in ["secrets", "github[", "github.*", "github)", "tojson("] {
        assert_eq!(
            reads(&yaml, context),
            0,
            "the file's text, prose and comments included, spells no repository secret and the whole github context nowhere: {context}"
        );
    }
    assert_eq!(
        lines_holding("github.token"),
        1,
        "the repo token is read on one line that is not a comment"
    );
    assert_eq!(
        expressions(&yaml)
            .iter()
            .map(|span| span.matches("github.token").count())
            .sum::<usize>(),
        1,
        "the repo token is read by one expression in the whole file"
    );
    let upload_at = publish
        .iter()
        .position(|line| line.trim() == format!("- name: {UPLOAD_STEP}"))
        .expect("the publish job has its upload step");
    assert!(
        publish[upload_at..]
            .iter()
            .take_while(|line| !line.trim_start().starts_with("run:"))
            .any(|line| line.trim() == "GH_TOKEN: ${{ github.token }}"),
        "gh in the upload step reads the repo token from the step's own env"
    );
    assert_eq!(
        lines_holding("CARGO_REGISTRY_TOKEN"),
        1,
        "the registry token is named once in the whole file"
    );
    assert!(
        !yaml.lines().any(|line| line.starts_with("env:")),
        "a workflow-level env reaches the jobs that run dependency code"
    );
    for name in job_names(&yaml) {
        let token_lines = job_lines(&yaml, name)
            .iter()
            .filter(|line| line.contains("CARGO_REGISTRY_TOKEN"))
            .count();
        assert_eq!(
            token_lines,
            usize::from(name == CRATES_JOB),
            "the registry token reaches one step of the crates job and no other job: {name}"
        );
    }
}

/// The build the publish skips runs here, in a job that holds neither the
/// registry token nor an OIDC token to buy one with.
#[test]
fn a_job_without_a_token_builds_both_packages_before_the_crates_publish() {
    let yaml = workflow("release.yml");
    let package = job_lines(&yaml, "package");
    assert_eq!(job_permissions(&package), ["contents: read"]);
    assert_eq!(job_key(&package, "needs").as_deref(), Some("validate"));
    assert_eq!(
        job_key(&package, "if").as_deref(),
        Some("startsWith(github.ref, 'refs/tags/')")
    );
    for secret in ["secrets.", "github.token", "GITHUB_TOKEN"] {
        assert!(
            !package.iter().any(|line| line.contains(secret)),
            "the job that runs every dependency's build script reads no credential: {secret}"
        );
    }
    let options = checkout_options(&package);
    assert!(
        options.contains(&"persist-credentials: false"),
        "the checkout keeps no token for a build script to read: {options:?}"
    );
    for net in [
        "CARGO_NET_RETRY: \"10\"",
        "CARGO_HTTP_MULTIPLEXING: \"false\"",
    ] {
        assert!(
            package.iter().any(|line| line.trim() == net),
            "the package build downloads dependencies the way ci.yml does: {net}"
        );
    }
    assert_eq!(
        job_keys(&package),
        [
            "name",
            "needs",
            "permissions",
            "if",
            "runs-on",
            "env",
            "steps"
        ],
        "a key that lets the job pass without building (`continue-on-error`) is not among them"
    );
    assert_eq!(
        job_steps(&package),
        [
            "actions/checkout",
            "dtolnay/rust-toolchain",
            "Build both crates from their packages"
        ]
    );
    assert_eq!(
        step_keys(&package)[2],
        [
            "name: Build both crates from their packages",
            "run: cargo package --locked --workspace"
        ],
        "one call packages every member against the committed Cargo.lock and builds each package, so the binary's package builds against the library's package before crates.io has it; the step carries no key that skips it or forgives its failure"
    );
    assert_eq!(
        cargo_lines(&package),
        ["run: cargo package --locked --workspace"],
        "the job runs cargo nowhere else"
    );
    let build_at = package
        .iter()
        .position(|line| line.trim() == "- name: Build both crates from their packages")
        .expect("the package job has its build step");
    assert_eq!(
        package[build_at..]
            .iter()
            .map(|line| line.trim())
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect::<Vec<_>>(),
        [
            "- name: Build both crates from their packages",
            "run: cargo package --locked --workspace"
        ],
        "the step ends the job, and no line continues its command"
    );
    assert_eq!(
        job_key(&job_lines(&yaml, CRATES_JOB), "needs").as_deref(),
        Some("[validate, build, publish, package]"),
        "nothing is published from a package that did not build"
    );
}
