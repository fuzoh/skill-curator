//! End-to-end curation lifecycle of `examples/starter-collection/`, driven
//! through the `skill-curator` binary: `status`, `check`, `update` (a
//! deterministic batch, then a mock agent for the Composition),
//! `materialize`, `install --dry-run`, `install`, and `status` again, then
//! drift, coexistence with unmanaged files, and rejection on `update`.
//!
//! The Source is a local Git repository built from this repository's
//! `examples/starter-source/` and `LICENSE`; the home, configuration, state,
//! and cache directories are temporary, Git ignores the user's
//! configuration, and the agent is a shell script found first on `PATH`.
//! Nothing touches the network or the user's real files.

use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use assert_cmd::assert::Assert;
use assert_cmd::cargo::cargo_bin_cmd;
use skill_curator::collection::Collection;
use skill_curator::collection::lock::{Lock, LockedSkill};
use skill_curator::collection::manifest::Skill;
use skill_curator::safety::Name;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// Every file and directory below a root, with the contents and mode of
/// files.
type Snapshot = BTreeMap<PathBuf, Option<(Vec<u8>, u32)>>;

/// Exit code for failures, including items left needing attention.
const FAILURE: i32 = 1;

/// The Source URL committed in the starter Collection.
const STARTER_URL: &str = "https://github.com/fuzoh/skill-curator.git";

const HEADER: &str = "<!-- Managed by skill-curator -->";

/// Line the mock agent ends every proposal with.
const AGENT_LINE: &str = "Composed by the mock agent.";

/// The mock agent, started as `pi` in the staging directory of the
/// Composition. It counts its runs, then proposes the bodies of the inputs
/// followed by [`AGENT_LINE`], under a frontmatter the Composition's D1
/// rules rewrite.
const AGENT_SCRIPT: &str = r#"#!/bin/sh
set -e
record='RECORD'
runs=$(cat "$record/runs" 2>/dev/null || echo 0)
echo $((runs + 1)) > "$record/runs"
{
  printf -- '---\nname: proposal\ndescription: Proposed.\n---\n'
  for input in inputs/*; do sed -n '/^# /,$p' "$input/SKILL.md"; done
  printf 'Composed by the mock agent.\n'
} > output/SKILL.md
"#;

/// Root of this repository, holding `examples/`.
fn repository() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn starter_collection() -> PathBuf {
    repository().join("examples/starter-collection")
}

/// A sandbox holding the upstream repository, a copy of the starter
/// Collection, and the user's directories.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    /// The upstream repository, committed once, and a copy of the starter
    /// Collection fetching from it. Nothing is accepted yet.
    fn new() -> Result<Self, Box<dyn Error>> {
        let fixture = Self {
            dir: TempDir::new()?,
        };
        for dir in [fixture.home(), fixture.record(), fixture.upstream()] {
            fs::create_dir_all(dir)?;
        }
        copy_tree(
            &repository().join("examples/starter-source"),
            &fixture.upstream().join("examples/starter-source"),
        )?;
        fs::copy(
            repository().join("LICENSE"),
            fixture.upstream().join("LICENSE"),
        )?;
        fixture.git(&["init", "--quiet", "--initial-branch=main"])?;
        fixture.commit("initial")?;

        copy_tree(&starter_collection(), &fixture.collection())?;
        let manifest = fixture.collection().join("manifest.toml");
        let text = fs::read_to_string(&manifest)?;
        let url = format!("file://{}", fixture.upstream().display());
        assert!(text.contains(STARTER_URL), "{text}");
        fs::write(&manifest, text.replace(STARTER_URL, &url))?;

        // Written by `cp`, so that no process of this test binary holds
        // the script open for writing when another test thread starts a
        // program, which would make running it fail with "Text file busy".
        let script = fixture.dir.path().join("agent.sh");
        fs::write(
            &script,
            AGENT_SCRIPT.replace("RECORD", &fixture.record().display().to_string()),
        )?;
        fs::create_dir_all(fixture.bin())?;
        let pi = fixture.bin().join("pi");
        let status = Command::new("cp").arg(&script).arg(&pi).status()?;
        assert!(status.success());
        fs::set_permissions(&pi, fs::Permissions::from_mode(0o755))?;
        Ok(fixture)
    }

    /// A fixture whose Skills are accepted (`update`, `materialize`) and
    /// installed.
    fn installed() -> Result<Self, Box<dyn Error>> {
        let fixture = Self::new()?;
        fixture.update("y\na\n").success();
        fixture.run(&["materialize"]).success();
        fixture.run(&["install"]).success();
        Ok(fixture)
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    /// Where the mock agent records its runs.
    fn record(&self) -> PathBuf {
        self.dir.path().join("record")
    }

    fn upstream(&self) -> PathBuf {
        self.dir.path().join("upstream")
    }

    fn collection(&self) -> PathBuf {
        self.dir.path().join("collection")
    }

    fn config_home(&self) -> PathBuf {
        self.dir.path().join("config")
    }

    fn state_file(&self) -> PathBuf {
        self.dir.path().join("state/skill-curator/install.toml")
    }

    fn claude_skills(&self) -> PathBuf {
        self.home().join(".claude/skills")
    }

    fn pi_skills(&self) -> PathBuf {
        self.home().join(".pi/agent/skills")
    }

    fn codex_skills(&self) -> PathBuf {
        self.home().join(".agents/skills")
    }

    fn env(&self) -> Vec<(&'static str, OsString)> {
        let mut path = OsString::from(self.bin());
        if let Some(inherited) = std::env::var_os("PATH") {
            path.push(":");
            path.push(inherited);
        }
        vec![
            ("PATH", path),
            ("HOME", self.home().into_os_string()),
            ("XDG_CONFIG_HOME", self.config_home().into_os_string()),
            (
                "XDG_STATE_HOME",
                self.dir.path().join("state").into_os_string(),
            ),
            (
                "XDG_CACHE_HOME",
                self.dir.path().join("cache").into_os_string(),
            ),
            ("GIT_CONFIG_GLOBAL", OsString::from("/dev/null")),
            ("GIT_CONFIG_NOSYSTEM", OsString::from("1")),
        ]
    }

    /// Runs `git` in the upstream working tree.
    fn git(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let output = Command::new("git")
            .env_clear()
            .envs(self.env())
            .env("GIT_AUTHOR_NAME", "Upstream")
            .env("GIT_AUTHOR_EMAIL", "upstream@example.com")
            .env("GIT_COMMITTER_NAME", "Upstream")
            .env("GIT_COMMITTER_EMAIL", "upstream@example.com")
            .current_dir(self.upstream())
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    /// Commits every upstream change and returns the new Revision.
    fn commit(&self, message: &str) -> Result<String, Box<dyn Error>> {
        self.git(&["add", "--all"])?;
        self.git(&["commit", "--quiet", "--message", message])?;
        self.git(&["rev-parse", "HEAD"])
    }

    /// Appends `text` to an upstream file of `examples/starter-source/`.
    fn append_upstream(&self, relative: &str, text: &str) -> TestResult {
        append(
            &self
                .upstream()
                .join("examples/starter-source")
                .join(relative),
            text,
        )
    }

    /// Runs the binary in the Collection with the isolated environment and
    /// no input.
    fn run(&self, args: &[&str]) -> Assert {
        self.command(args).write_stdin("").assert()
    }

    /// Runs `update --agent pi`, answering with `answers`.
    fn update(&self, answers: &str) -> Assert {
        self.command(&["update", "--agent", "pi"])
            .write_stdin(answers)
            .assert()
    }

    fn command(&self, args: &[&str]) -> assert_cmd::Command {
        let mut command = cargo_bin_cmd!("skill-curator");
        command
            .env_clear()
            .envs(self.env())
            .current_dir(self.collection())
            .args(args);
        command
    }

    fn agent_runs(&self) -> Result<usize, Box<dyn Error>> {
        let path = self.record().join("runs");
        if !path.exists() {
            return Ok(0);
        }
        Ok(fs::read_to_string(path)?.trim().parse()?)
    }

    fn lock(&self) -> Result<Lock, Box<dyn Error>> {
        Ok(Lock::from_toml(&fs::read_to_string(
            self.collection().join("lock.toml"),
        )?)?)
    }

    fn locked(&self, name: &str) -> Result<LockedSkill, Box<dyn Error>> {
        self.lock()?
            .skills
            .get(&Name::new(name)?)
            .cloned()
            .ok_or_else(|| format!("`{name}` is not in lock.toml").into())
    }

    /// The pinned Revisions of Skill `name`, by input (`-` for none).
    fn pinned(&self, name: &str) -> Result<Vec<(String, String)>, Box<dyn Error>> {
        Ok(self
            .locked(name)?
            .provenance
            .iter()
            .map(|provenance| {
                (
                    provenance
                        .input
                        .as_ref()
                        .map_or_else(|| "-".to_owned(), ToString::to_string),
                    provenance.revision.to_string(),
                )
            })
            .collect())
    }

    fn read_collection(&self, relative: &str) -> Result<String, Box<dyn Error>> {
        Ok(fs::read_to_string(self.collection().join(relative))?)
    }

    /// Runs `status`, checking that it writes nothing anywhere, and returns
    /// what it printed.
    fn status(&self) -> Result<(Option<i32>, String), Box<dyn Error>> {
        let before = snapshot(self.dir.path())?;
        let assert = self.run(&["status"]);
        let output = assert.get_output();
        assert_eq!(
            snapshot(self.dir.path())?,
            before,
            "status changed a file:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
        Ok((
            output.status.code(),
            String::from_utf8(output.stdout.clone())?,
        ))
    }
}

/// Copies the regular files and directories below `from` to `to`.
fn copy_tree(from: &Path, to: &Path) -> TestResult {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else if file_type.is_file() {
            fs::copy(entry.path(), target)?;
        } else {
            return Err(format!("{} is not a regular file", entry.path().display()).into());
        }
    }
    Ok(())
}

fn append(path: &Path, text: &str) -> TestResult {
    let mut contents = fs::read_to_string(path)?;
    contents.push_str(text);
    fs::write(path, contents)?;
    Ok(())
}

fn snapshot(root: &Path) -> Result<Snapshot, Box<dyn Error>> {
    let mut entries = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let relative = path.strip_prefix(root)?.to_path_buf();
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.is_dir() {
                pending.push(path);
                entries.insert(relative, None);
            } else {
                let mode = metadata.permissions().mode();
                entries.insert(relative, Some((fs::read(&path)?, mode)));
            }
        }
    }
    Ok(entries)
}

/// Sorted names of the entries of `dir`.
fn names(dir: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let mut names = fs::read_dir(dir)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    names.sort();
    Ok(names)
}

/// Every file below `dir`, relative and sorted.
fn files(dir: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let mut found = snapshot(dir)?
        .into_iter()
        .filter(|(_, contents)| contents.is_some())
        .map(|(path, _)| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    found.sort();
    Ok(found)
}

fn stdout(assert: &Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

/// The words of the `check` table row of Skill `name`: Skill, mode, status.
fn check_row<'a>(table: &'a str, name: &str) -> Vec<&'a str> {
    table
        .lines()
        .find(|line| line.split_whitespace().next() == Some(name))
        .map(|line| line.split_whitespace().take(3).collect())
        .unwrap_or_default()
}

/// Asserts that `text` has a line equal to `line`.
fn assert_line(text: &str, line: &str) {
    assert!(
        text.lines().any(|candidate| candidate == line),
        "no line `{line}` in:\n{text}"
    );
}

/// Asserts that `text` has a line starting with `start` and containing
/// every part of `parts`.
fn assert_line_with(text: &str, start: &str, parts: &[&str]) {
    assert!(
        text.lines()
            .any(|line| line.starts_with(start) && parts.iter().all(|part| line.contains(part))),
        "no line starting with `{start}` and containing {parts:?} in:\n{text}"
    );
}

#[test]
fn the_full_lifecycle_ends_in_a_clean_status() -> TestResult {
    let fixture = Fixture::new()?;
    let initial = fixture.git(&["rev-parse", "HEAD"])?;

    // Nothing accepted yet: every Skill has a change to apply, and status
    // neither fetches nor writes.
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    for name in ["code-review", "commit-message", "review-and-commit"] {
        assert_line_with(&out, &format!("  {name}: not accepted yet"), &["update"]);
    }
    assert_line_with(
        &out,
        "  project-notes: local Skill not recorded",
        &["materialize"],
    );
    assert_line(&out, "  no upstream Skill is pinned in lock.toml");
    assert!(!fixture.dir.path().join("cache").exists());

    // `check` classifies without touching the Collection.
    let collection_before = snapshot(&fixture.collection())?;
    let checked = fixture.run(&["check"]).success();
    let table = stdout(&checked);
    assert_eq!(
        check_row(&table, "commit-message"),
        ["commit-message", "copy", "deterministic-only"],
        "{table}"
    );
    assert_eq!(
        check_row(&table, "code-review"),
        ["code-review", "adapt", "deterministic-only"],
        "{table}"
    );
    assert_eq!(
        check_row(&table, "review-and-commit"),
        ["review-and-commit", "composition", "needs-agent"],
        "{table}"
    );
    assert!(check_row(&table, "project-notes").is_empty(), "{table}");
    assert_eq!(snapshot(&fixture.collection())?, collection_before);

    // `update`: the deterministic batch, then the mock agent for the
    // Composition, both accepted.
    let updated = fixture.update("y\na\n").success();
    let printed = stdout(&updated);
    assert_eq!(fixture.agent_runs()?, 1, "{printed}");
    assert_line(
        &printed,
        "review-and-commit: accepted the proposal into skills/review-and-commit/ and lock.toml",
    );

    let source = "examples/starter-source/skills";
    for name in ["code-review", "commit-message"] {
        assert_eq!(fixture.pinned(name)?, [("-".to_owned(), initial.clone())]);
        let provenance = &fixture.locked(name)?.provenance[0];
        assert_eq!(
            provenance.upstream_path.as_str(),
            format!("{source}/{name}")
        );
        assert_eq!(
            provenance
                .licenses
                .iter()
                .map(|license| (license.path.as_str(), license.summary.as_deref()))
                .collect::<Vec<_>>(),
            [("LICENSE", Some("MIT"))]
        );
    }
    assert_eq!(
        fixture.pinned("review-and-commit")?,
        [
            ("commit".to_owned(), initial.clone()),
            ("review".to_owned(), initial.clone())
        ]
    );
    for name in ["code-review", "commit-message", "review-and-commit"] {
        let locked = fixture.locked(name)?;
        assert!(locked.inputs_hash.is_some(), "{name}");
        assert!(locked.applied.is_some(), "{name}");
    }
    assert!(
        !fixture
            .lock()?
            .skills
            .contains_key(&Name::new("project-notes")?)
    );

    // The Copy is upstream byte for byte; the Adaptation dropped `evals/`
    // (D2) and rewrote its frontmatter (D1); the Composition is the agent's
    // proposal with the D1 rules enforced again.
    let upstream_skill = |name: &str| {
        fs::read_to_string(
            repository()
                .join("examples/starter-source/skills")
                .join(name)
                .join("SKILL.md"),
        )
    };
    assert_eq!(
        fixture.read_collection("skills/commit-message/SKILL.md")?,
        upstream_skill("commit-message")?
    );
    assert_eq!(
        files(&fixture.collection().join("skills/code-review"))?,
        ["SKILL.md", "checklist.md"]
    );
    let adapted = fixture.read_collection("skills/code-review/SKILL.md")?;
    assert!(
        adapted.starts_with(
            "---\nname: code-review\ndescription: \"Review a change in three passes: correctness, tests, clarity.\"\n---\n# Code review\n"
        ),
        "{adapted}"
    );
    let composed = fixture.read_collection("skills/review-and-commit/SKILL.md")?;
    assert!(
        composed.starts_with(
            "---\nname: review-and-commit\ndescription: \"Review the staged change, then write its commit message.\"\n---\n"
        ),
        "{composed}"
    );
    assert!(composed.contains("# Code review\n"), "{composed}");
    assert!(composed.contains("# Commit message\n"), "{composed}");
    assert!(composed.ends_with(&format!("{AGENT_LINE}\n")), "{composed}");

    // ATTRIBUTION.md records every contributor of every upstream Skill.
    let attribution = fixture.read_collection("ATTRIBUTION.md")?;
    for line in [
        "## `code-review`".to_owned(),
        "## `commit-message`".to_owned(),
        "## `review-and-commit`".to_owned(),
        "Composition of 2 upstream Skills.".to_owned(),
        format!("- Input `commit`: `{source}/commit-message`"),
        format!("- Input `review`: `{source}/code-review`"),
        "  - License: `LICENSE` (`MIT`)".to_owned(),
    ] {
        assert!(
            attribution.contains(&line),
            "no `{line}` in:\n{attribution}"
        );
    }
    assert!(attribution.contains(&initial), "{attribution}");
    assert!(!attribution.contains("project-notes"), "{attribution}");

    // Accepted but neither recorded (local Skill) nor installed yet; the
    // Source cache knows no newer Revision.
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    for name in ["code-review", "commit-message", "review-and-commit"] {
        assert_line(&out, &format!("  {name}: clean"));
    }
    assert_line_with(&out, "  project-notes: local Skill not recorded", &[]);
    for (skill, path) in [
        ("code-review", "code-review"),
        ("commit-message", "commit-message"),
        ("review-and-commit, input `commit`", "commit-message"),
        ("review-and-commit, input `review`", "code-review"),
    ] {
        assert_line_with(
            &out,
            &format!(
                "  {skill}: `{source}/{path}` from Source `starter` at Revision {}: no newer Revision fetched",
                &initial[..12]
            ),
            &[],
        );
    }
    assert_line_with(
        &out,
        &format!(
            "  claude: Skill `code-review` at {}: not installed",
            fixture.claude_skills().join("code-review").display()
        ),
        &["`skill-curator install`"],
    );

    fixture.run(&["materialize"]).success();
    assert!(
        fixture
            .lock()?
            .skills
            .contains_key(&Name::new("project-notes")?)
    );

    // A dry run writes nothing, not even the ownership state.
    let preview = fixture.run(&["install", "--dry-run"]).success();
    let previewed = stdout(&preview);
    assert!(
        previewed.contains(&format!(
            "claude: would add Skill `review-and-commit` at {}",
            fixture.claude_skills().join("review-and-commit").display()
        )),
        "{previewed}"
    );
    assert!(
        previewed.ends_with(
            "10 added, 0 updated, 0 removed, 0 unchanged, 0 needing attention (dry run: nothing was written)\n"
        ),
        "{previewed}"
    );
    assert!(names(&fixture.home())?.is_empty());
    assert!(!fixture.state_file().exists());

    let installed = fixture.run(&["install"]).success();
    assert!(
        stdout(&installed)
            .ends_with("10 added, 0 updated, 0 removed, 0 unchanged, 0 needing attention\n"),
        "{}",
        stdout(&installed)
    );
    let skills = [
        "code-review",
        "commit-message",
        "project-notes",
        "review-and-commit",
    ];
    assert_eq!(names(&fixture.claude_skills())?, skills);
    assert_eq!(names(&fixture.pi_skills())?, skills);
    assert!(!fixture.codex_skills().exists(), "codex is disabled");
    for name in skills {
        assert_eq!(
            fs::read_to_string(fixture.claude_skills().join(name).join("SKILL.md"))?,
            fixture.read_collection(&format!("skills/{name}/SKILL.md"))?
        );
    }
    let general = fixture.read_collection("fragments/general.md")?;
    let git = fixture.read_collection("fragments/git.md")?;
    assert_eq!(
        fs::read_to_string(fixture.home().join(".claude/CLAUDE.md"))?,
        format!("{HEADER}\n\n{general}\n{git}")
    );
    assert_eq!(
        fs::read_to_string(fixture.home().join(".pi/agent/AGENTS.md"))?,
        format!("{HEADER}\n\n{general}")
    );
    // The ownership state lives in the state directory, never in a
    // Destination.
    let state = fs::read_to_string(fixture.state_file())?;
    assert!(state.contains("review-and-commit"), "{state}");

    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    for name in skills {
        assert_line(&out, &format!("  {name}: clean"));
    }
    assert_line(
        &out,
        "  10 installed locations up to date in 2 enabled Destinations",
    );
    assert!(
        out.ends_with("Clean: the Collection matches lock.toml, no fetched update is pending, and the Destinations are up to date\n"),
        "{out}"
    );
    Ok(())
}

#[test]
fn status_reports_collection_and_destination_drift_and_install_keeps_unmanaged_files() -> TestResult
{
    let fixture = Fixture::installed()?;

    // Collection output drift: a manual edit of an accepted Skill.
    append(
        &fixture.collection().join("skills/commit-message/SKILL.md"),
        "Edited by hand.\n",
    )?;
    // Collection input drift: a D1 rule and a written intent changed.
    let manifest = fixture.collection().join("manifest.toml");
    let text = fs::read_to_string(&manifest)?;
    fs::write(
        &manifest,
        text.replace(
            "Review a change in three passes: correctness, tests, clarity.",
            "Review a change.",
        )
        // Pending removal: the local Skill is no longer declared.
        .replace("[skills.project-notes]\nmode = \"local\"\n", ""),
    )?;
    append(
        &fixture.collection().join("intents/review-and-commit.md"),
        "Mention the checklist.\n",
    )?;
    // Outdated: a Fragment changed.
    append(
        &fixture.collection().join("fragments/git.md"),
        "- Sign every commit.\n",
    )?;
    // Destination drift: a manual edit of an installed copy.
    let edited = fixture.claude_skills().join("review-and-commit/SKILL.md");
    append(&edited, "Edited in the Destination.\n")?;
    // Not installed: the Codex Destination is enabled on this machine, where
    // another tool already installed a `code-review` Skill.
    let machine = fixture.config_home().join("skill-curator/machine.toml");
    fs::create_dir_all(machine.parent().ok_or("no parent")?)?;
    fs::write(&machine, "[destinations.codex]\nenabled = true\n")?;
    let foreign = fixture.codex_skills().join("code-review");
    fs::create_dir_all(&foreign)?;
    fs::write(foreign.join("SKILL.md"), "Installed by another tool.\n")?;
    // An unrelated unmanaged Skill is never mentioned nor touched.
    let unrelated = fixture.claude_skills().join("other-tool");
    fs::create_dir_all(&unrelated)?;
    fs::write(unrelated.join("SKILL.md"), "Not managed.\n")?;

    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(FAILURE), "{out}");
    assert_line_with(
        &out,
        "  commit-message: manual edits in skills/commit-message/",
        &[
            "`skill-curator materialize --accept commit-message`",
            "`skill-curator materialize --reset commit-message`",
        ],
    );
    assert_line(
        &out,
        "  code-review: inputs changed since it was accepted: the frontmatter rules (D1); run `skill-curator materialize` to apply them",
    );
    assert_line(
        &out,
        "  review-and-commit: inputs changed since it was accepted: the written intent; run `skill-curator update` to apply them",
    );
    // No longer declared: `materialize` prunes its entry from lock.toml.
    assert_line(
        &out,
        "  project-notes: recorded in lock.toml but no longer declared in manifest.toml; run `skill-curator materialize` to remove its entry",
    );
    let claude_skill = |name: &str| fixture.claude_skills().join(name).display().to_string();
    let pi_skill = |name: &str| fixture.pi_skills().join(name).display().to_string();
    assert_line_with(
        &out,
        &format!(
            "  claude: Skill `review-and-commit` at {}: manual edits",
            claude_skill("review-and-commit")
        ),
        &["`skill-curator install --force`"],
    );
    assert_line_with(
        &out,
        &format!(
            "  claude: the instruction file {}: outdated",
            fixture.home().join(".claude/CLAUDE.md").display()
        ),
        &[],
    );
    for (destination, location) in [
        ("claude", claude_skill("project-notes")),
        ("pi", pi_skill("project-notes")),
    ] {
        assert_line_with(
            &out,
            &format!(
                "  {destination}: Skill `project-notes` at {location}: no longer installed by skill-curator, pending removal"
            ),
            &[],
        );
    }
    assert_line_with(
        &out,
        &format!(
            "  codex: Skill `review-and-commit` at {}: not installed",
            fixture.codex_skills().join("review-and-commit").display()
        ),
        &[],
    );
    assert_line_with(
        &out,
        &format!(
            "  codex: Skill `code-review` at {} is not managed by skill-curator",
            foreign.display()
        ),
        &[],
    );
    assert!(!out.contains("other-tool"), "{out}");
    assert!(
        out.ends_with("7 changes to apply, 3 items needing attention\n"),
        "{out}"
    );

    // `install` applies what it can and keeps every file it does not own,
    // and every manual edit.
    let install = fixture.run(&["install"]).code(FAILURE);
    let printed = stdout(&install);
    assert!(
        printed.contains("Skill `commit-message` is not installed"),
        "{printed}"
    );
    assert_eq!(
        fs::read_to_string(foreign.join("SKILL.md"))?,
        "Installed by another tool.\n"
    );
    assert_eq!(
        fs::read_to_string(unrelated.join("SKILL.md"))?,
        "Not managed.\n"
    );
    assert!(fs::read_to_string(&edited)?.ends_with("Edited in the Destination.\n"));
    assert!(!fixture.claude_skills().join("project-notes").exists());
    assert!(!fixture.pi_skills().join("project-notes").exists());
    assert!(fixture.codex_skills().join("review-and-commit").exists());
    assert!(
        fs::read_to_string(fixture.home().join(".claude/CLAUDE.md"))?
            .ends_with("- Sign every commit.\n")
    );

    // What is left needs the user: the Collection's manual edit, the
    // Destination's manual edit, and the unmanaged Skill in the way.
    // `install` leaves lock.toml alone, so `project-notes` is still there.
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(FAILURE), "{out}");
    assert!(
        out.contains("\n  project-notes: recorded in lock.toml"),
        "{out}"
    );
    assert!(
        out.ends_with("3 changes to apply, 3 items needing attention\n"),
        "{out}"
    );
    Ok(())
}

#[test]
fn a_rejected_rewrite_stays_at_its_pinned_revision_and_status_shows_the_fetched_update()
-> TestResult {
    let fixture = Fixture::installed()?;
    let initial = fixture.git(&["rev-parse", "HEAD"])?;
    let composed_before = snapshot(&fixture.collection().join("skills/review-and-commit"))?;
    fixture.append_upstream("skills/code-review/SKILL.md", "\nReview the tests first.\n")?;
    fixture.append_upstream("skills/commit-message/SKILL.md", "\nMention the issue.\n")?;
    let changed = fixture.commit("change both Skills")?;

    // Status reads the cache only: the new upstream commit is unknown
    // until `check` fetches it.
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert!(!out.contains("update fetched"), "{out}");
    assert!(out.starts_with("Collection "), "{out}");

    let checked = fixture.run(&["check"]).success();
    let table = stdout(&checked);
    assert_eq!(
        check_row(&table, "code-review")[2],
        "deterministic-only",
        "{table}"
    );
    assert_eq!(
        check_row(&table, "commit-message")[2],
        "deterministic-only",
        "{table}"
    );
    assert_eq!(
        check_row(&table, "review-and-commit")[2],
        "needs-agent",
        "{table}"
    );

    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    for skill in [
        "code-review",
        "commit-message",
        "review-and-commit, input `commit`",
        "review-and-commit, input `review`",
    ] {
        assert_line_with(
            &out,
            &format!("  {skill}: "),
            &[&format!(
                "at Revision {}: update fetched: Revision {} changes it; run `skill-curator update`",
                &initial[..12],
                &changed[..12]
            )],
        );
    }
    assert!(
        out.ends_with("4 changes to apply, 0 items needing attention\n"),
        "{out}"
    );

    // Accept the deterministic batch, reject the agent's rewrite of the
    // Composition.
    let updated = fixture.update("y\nr\n").success();
    let printed = stdout(&updated);
    assert_eq!(fixture.agent_runs()?, 2, "{printed}");
    assert_line(
        &printed,
        "review-and-commit: rejected; left at its pinned Revision",
    );
    for name in ["code-review", "commit-message"] {
        assert_eq!(fixture.pinned(name)?, [("-".to_owned(), changed.clone())]);
    }
    assert!(
        fixture
            .read_collection("skills/code-review/SKILL.md")?
            .ends_with("Review the tests first.\n")
    );
    assert_eq!(
        fixture.pinned("review-and-commit")?,
        [
            ("commit".to_owned(), initial.clone()),
            ("review".to_owned(), initial.clone())
        ]
    );
    assert_eq!(
        snapshot(&fixture.collection().join("skills/review-and-commit"))?,
        composed_before
    );
    let attribution = fixture.read_collection("ATTRIBUTION.md")?;
    assert!(attribution.contains(&changed) && attribution.contains(&initial));

    // The accepted Skills are now outdated in both Destinations; the
    // Composition still has its fetched update.
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    for name in ["code-review", "commit-message", "review-and-commit"] {
        assert_line(&out, &format!("  {name}: clean"));
    }
    for name in ["code-review", "commit-message"] {
        assert_line_with(
            &out,
            &format!("  claude: Skill `{name}` at "),
            &[": outdated"],
        );
        assert_line_with(&out, &format!("  pi: Skill `{name}` at "), &[": outdated"]);
    }
    assert!(
        out.ends_with("6 changes to apply, 0 items needing attention\n"),
        "{out}"
    );

    fixture.run(&["install"]).success();
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert!(
        out.ends_with("2 changes to apply, 0 items needing attention\n"),
        "{out}"
    );
    Ok(())
}

#[test]
fn status_details_input_drift_and_upstream_skills_missing_from_a_fetched_revision() -> TestResult {
    let fixture = Fixture::installed()?;
    let initial = fixture.git(&["rev-parse", "HEAD"])?;

    // Input drift: drop the preset of the Adaptation, exclude one more file
    // from a Composition input, and point the Copy at another upstream
    // Skill.
    let manifest = fixture.read_collection("manifest.toml")?;
    let edited = manifest
        .replacen("presets = [\"no-evals\"]\n", "", 1)
        .replacen(
            "upstream_path = \"examples/starter-source/skills/code-review\"\nfiles = { exclude = [\"evals\"] }",
            "upstream_path = \"examples/starter-source/skills/code-review\"\nfiles = { exclude = [\"evals\", \"checklist.md\"] }",
            1,
        )
        .replacen(
            "mode = \"copy\"\nsource = \"starter\"\nupstream_path = \"examples/starter-source/skills/commit-message\"",
            "mode = \"copy\"\nsource = \"starter\"\nupstream_path = \"examples/starter-source/skills/code-review\"",
            1,
        );
    assert_eq!(
        edited
            .matches("examples/starter-source/skills/code-review")
            .count(),
        3,
        "{edited}"
    );
    assert!(!edited.contains("presets = "), "{edited}");
    fs::write(fixture.collection().join("manifest.toml"), edited)?;

    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert_line(
        &out,
        "  code-review: inputs changed since it was accepted: the file rules (D2); run `skill-curator materialize` to apply them",
    );
    assert_line(
        &out,
        "  review-and-commit: inputs changed since it was accepted: the file rules (D2) of a Composition input; run `skill-curator update` to apply them",
    );
    assert_line_with(
        &out,
        "  commit-message: inputs changed since it was accepted: the declared upstream Skill (Source or upstream path)",
        &["run `skill-curator update` to apply them"],
    );
    // The pins stay those of lock.toml until `update` accepts the change.
    assert_line_with(
        &out,
        "  commit-message: `examples/starter-source/skills/commit-message` from Source `starter` at Revision ",
        &[&initial[..12], "no newer Revision fetched"],
    );
    assert!(
        out.ends_with("3 changes to apply, 0 items needing attention\n"),
        "{out}"
    );

    // The upstream Source drops the Skill the Copy and one Composition
    // input are pinned to; `check` fetches that Revision.
    fixture.git(&[
        "rm",
        "--quiet",
        "-r",
        "examples/starter-source/skills/commit-message",
    ])?;
    let removed = fixture.commit("remove commit-message")?;
    // A Composition input missing upstream needs attention.
    let checked = fixture.run(&["check"]).code(FAILURE);
    let table = stdout(&checked);
    assert_eq!(
        check_row(&table, "review-and-commit"),
        ["review-and-commit", "composition", "missing/moved"],
        "{table}"
    );
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(FAILURE), "{out}");
    for skill in ["commit-message", "review-and-commit, input `commit`"] {
        assert_line_with(
            &out,
            &format!(
                "  {skill}: `examples/starter-source/skills/commit-message` from Source `starter` at Revision "
            ),
            &[&format!("missing at fetched Revision {}", &removed[..12])],
        );
    }
    assert_line_with(
        &out,
        "  review-and-commit, input `review`: ",
        &[&format!(
            "fetched Revision {} leaves it unchanged",
            &removed[..12]
        )],
    );
    assert!(
        out.ends_with("3 changes to apply, 2 items needing attention\n"),
        "{out}"
    );
    Ok(())
}

#[test]
fn status_names_commands_that_work_for_unusable_skills_and_follows_a_moved_source() -> TestResult {
    let fixture = Fixture::installed()?;
    let initial = fixture.git(&["rev-parse", "HEAD"])?;

    // A symbolic link in an accepted Copy Skill: `--accept` would refuse
    // it, so status names `--reset` only, and that works.
    let link = fixture.collection().join("skills/commit-message/link.md");
    std::os::unix::fs::symlink("/etc/passwd", &link)?;
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(FAILURE), "{out}");
    assert_line_with(
        &out,
        "  commit-message: skills/commit-message/ cannot be used as it is (",
        &[
            "link.md is a symbolic link",
            "run `skill-curator materialize --reset commit-message`",
        ],
    );
    assert!(!out.contains("--accept"), "{out}");
    fixture
        .run(&["materialize", "--reset", "commit-message"])
        .success();
    assert!(fs::symlink_metadata(&link).is_err(), "the link is gone");
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert_line(&out, "  commit-message: clean");

    // The Source moves to another repository, which has one more commit.
    let moved = fixture.dir.path().join("moved.git");
    let output = Command::new("git")
        .env_clear()
        .envs(fixture.env())
        .arg("clone")
        .arg("--quiet")
        .arg("--bare")
        .arg(fixture.upstream())
        .arg(&moved)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    fixture.append_upstream("skills/commit-message/SKILL.md", "\nMention the issue.\n")?;
    let changed = fixture.commit("change commit-message")?;
    fixture.git(&["push", "--quiet", &moved.display().to_string(), "main"])?;
    let manifest = fixture.read_collection("manifest.toml")?;
    let old_url = format!("file://{}", fixture.upstream().display());
    let new_url = format!("file://{}", moved.display());
    assert!(manifest.contains(&old_url), "{manifest}");
    fs::write(
        fixture.collection().join("manifest.toml"),
        manifest.replace(&old_url, &new_url),
    )?;

    // `update` records the new URL, which `inputs_hash` leaves out.
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    for skill in ["code-review", "commit-message", "review-and-commit"] {
        assert_line(
            &out,
            &format!(
                "  {skill}: inputs changed since it was accepted: the URL of its Source; run `skill-curator update` to apply them"
            ),
        );
    }
    // Nothing fetched from the new URL yet.
    assert_line_with(
        &out,
        "  commit-message: `examples/starter-source/skills/commit-message` from Source `starter` at Revision ",
        &[&initial[..12], "not fetched on this machine yet"],
    );

    // `check` fetches the new URL; status reads the same cache, and
    // compares with the pinned Revision fetched from the old one.
    let checked = fixture.run(&["check"]).success();
    let table = stdout(&checked);
    assert_eq!(
        check_row(&table, "commit-message"),
        ["commit-message", "copy", "deterministic-only"],
        "{table}"
    );
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert_line_with(
        &out,
        "  commit-message: `examples/starter-source/skills/commit-message` from Source `starter` at Revision ",
        &[
            &initial[..12],
            &format!("update fetched: Revision {} changes it", &changed[..12]),
        ],
    );
    assert_line_with(
        &out,
        "  code-review: `examples/starter-source/skills/code-review` from Source `starter` at Revision ",
        &[&format!(
            "fetched Revision {} leaves it unchanged",
            &changed[..12]
        )],
    );
    assert!(!out.starts_with("Clean"), "{out}");
    Ok(())
}

#[test]
fn status_and_update_name_no_reset_once_the_declared_upstream_skill_changed() -> TestResult {
    let fixture = Fixture::installed()?;
    // The Copy now declares another upstream Skill, which `--reset` refuses
    // to rebuild: it names `update`, and `update` refuses to overwrite
    // the manual edits.
    let manifest = fixture.read_collection("manifest.toml")?;
    let declared = "mode = \"copy\"\nsource = \"starter\"\nupstream_path = \"examples/starter-source/skills/commit-message\"";
    assert!(manifest.contains(declared), "{manifest}");
    fs::write(
        fixture.collection().join("manifest.toml"),
        manifest.replacen(
            declared,
            "mode = \"copy\"\nsource = \"starter\"\nupstream_path = \"examples/starter-source/skills/code-review\"",
            1,
        ),
    )?;
    let skill_md = fixture.collection().join("skills/commit-message/SKILL.md");
    let accepted = fs::read_to_string(&skill_md)?;

    // Unusable: only a repair by hand or the Collection's history helps.
    let link = fixture.collection().join("skills/commit-message/link.md");
    std::os::unix::fs::symlink("/etc/passwd", &link)?;
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(FAILURE), "{out}");
    assert_line_with(
        &out,
        "  commit-message: skills/commit-message/ cannot be used as it is (",
        &["repair it by hand, or restore it from the Collection's Git history"],
    );
    assert!(!out.contains("--reset commit-message"), "{out}");
    // `--reset` would refuse it, naming `update`.
    let reset = fixture
        .run(&["materialize", "--reset", "commit-message"])
        .code(FAILURE);
    assert_line(
        &stdout(&reset),
        "commit-message: the declared upstream Skill (Source or upstream path) differs from the one pinned in lock.toml; run `skill-curator update`",
    );
    fs::remove_file(&link)?;

    // Manual edits: `--accept`, or the Collection's history, then `update`.
    append(&skill_md, "Edited by hand.\n")?;
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(FAILURE), "{out}");
    assert_line_with(
        &out,
        "  commit-message: manual edits in skills/commit-message/",
        &[
            "`skill-curator materialize --accept commit-message` to keep them",
            "restore skills/commit-message/ from the Collection's Git history to discard them",
        ],
    );
    assert_line_with(
        &out,
        "  commit-message: inputs changed since it was accepted: the declared upstream Skill (Source or upstream path)",
        &["run `skill-curator update` to apply them"],
    );
    assert!(!out.contains("--reset commit-message"), "{out}");
    let blocked = fixture.update("").code(FAILURE);
    let printed = stdout(&blocked);
    assert_line_with(
        &printed,
        "commit-message: skills/commit-message/: ",
        &[
            "`skill-curator materialize --accept commit-message` to keep the manual edits",
            "restore skills/commit-message/ from the Collection's Git history to discard them, then update again",
        ],
    );
    assert!(!printed.contains("--reset commit-message"), "{printed}");

    // Discarding the edits, as restoring them from the Collection's
    // history does, leaves only the change `update` applies.
    fs::write(&skill_md, &accepted)?;
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert!(
        !out.lines()
            .any(|line| line.starts_with("  commit-message: manual edits")),
        "{out}"
    );
    assert!(
        out.ends_with("1 change to apply, 0 items needing attention\n"),
        "{out}"
    );
    fixture.update("y\n").success();
    let provenance = fixture.locked("commit-message")?.provenance;
    assert_eq!(
        provenance
            .iter()
            .map(|entry| entry.upstream_path.as_str())
            .collect::<Vec<_>>(),
        ["examples/starter-source/skills/code-review"]
    );
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert_line(&out, "  commit-message: clean");
    Ok(())
}

#[test]
fn status_names_update_when_the_pinned_revision_left_the_source_and_the_cache() -> TestResult {
    let fixture = Fixture::installed()?;
    let initial = fixture.git(&["rev-parse", "HEAD"])?;
    // Upstream rewrites its history: the pinned Revision is gone from the
    // Source, and from this machine once the cache is cleared.
    fixture.append_upstream("skills/commit-message/SKILL.md", "\nMention the issue.\n")?;
    fixture.git(&["add", "--all"])?;
    fixture.git(&["commit", "--quiet", "--amend", "--message", "rewritten"])?;
    let rewritten = fixture.git(&["rev-parse", "HEAD"])?;
    fixture.git(&["reflog", "expire", "--expire=now", "--all"])?;
    fixture.git(&["gc", "--quiet", "--prune=now"])?;
    assert!(
        fixture
            .git(&["cat-file", "-e", &format!("{initial}^{{commit}}")])
            .is_err()
    );
    fs::remove_dir_all(fixture.dir.path().join("cache"))?;

    // `check` fetches the candidate, but the pinned Revision is beyond
    // reach: it degrades to a two-way comparison and caches nothing more.
    let pinned_not_cached = |out: &str| {
        for skill in [
            "code-review",
            "commit-message",
            "review-and-commit, input `commit`",
            "review-and-commit, input `review`",
        ] {
            assert_line_with(
                out,
                &format!("  {skill}: "),
                &[&format!(
                    "at Revision {}: fetched Revision {}, but the pinned Revision is not in the cache to compare with; run `skill-curator check` to fetch it, or `skill-curator update` to review Revision {} without it if the Source no longer holds it",
                    &initial[..12],
                    &rewritten[..12],
                    &rewritten[..12]
                )],
            );
        }
        assert!(
            out.ends_with("4 changes to apply, 0 items needing attention\n"),
            "{out}"
        );
    };
    for _ in 0..2 {
        let checked = fixture.run(&["check"]).success();
        assert_line_with(
            &stdout(&checked),
            "code-review: warning: two-way comparison: the pinned Revision ",
            &[&initial],
        );
        let (code, out) = fixture.status()?;
        assert_eq!(code, Some(0), "{out}");
        pinned_not_cached(&out);
    }

    // `update` reviews the fetched Revision without the pinned one: the
    // Adaptation it leaves unchanged advances its pin. The mock agent
    // cannot rewrite a Copy, so the update stops there.
    fixture.update("y\nq\n").code(FAILURE);
    assert_eq!(
        fixture.pinned("code-review")?,
        [("-".to_owned(), rewritten.clone())]
    );
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert_line_with(
        &out,
        "  code-review: `examples/starter-source/skills/code-review` from Source `starter` at Revision ",
        &[&rewritten[..12], "no newer Revision fetched"],
    );
    assert!(
        out.ends_with("3 changes to apply, 0 items needing attention\n"),
        "{out}"
    );
    Ok(())
}

#[test]
fn the_starter_collection_validates_and_redistributes_no_third_party_skill() -> TestResult {
    // Loaded in place, read-only: the Manifest and every file it names are
    // valid.
    let collection = Collection::load(&starter_collection())?;
    let manifest = collection.manifest();
    assert!(collection.lock().skills.is_empty());

    // Every curation mode, and Fragments.
    let mut modes = manifest
        .skills
        .values()
        .map(Skill::mode)
        .collect::<Vec<_>>();
    modes.sort_unstable();
    modes.dedup();
    assert_eq!(modes, ["adapt", "composition", "copy", "local"]);
    assert!(manifest.destinations.values().any(|destination| {
        destination
            .instructions
            .as_ref()
            .is_some_and(|instructions| !instructions.fragments.is_empty())
    }));

    // Every upstream Skill comes from this repository's dummy Skills.
    assert!(!manifest.sources.is_empty());
    for source in manifest.sources.values() {
        assert_eq!(source.url, STARTER_URL);
    }
    let mut upstream_paths = Vec::new();
    for skill in manifest.skills.values() {
        match skill {
            Skill::Copy(copy) => upstream_paths.push(&copy.upstream_path),
            Skill::Adapt(adapt) => upstream_paths.push(&adapt.upstream_path),
            Skill::Composition(composition) => upstream_paths.extend(
                composition
                    .inputs
                    .values()
                    .map(|input| &input.upstream_path),
            ),
            Skill::Local(_) => {}
        }
    }
    for upstream_path in upstream_paths {
        assert!(
            upstream_path
                .as_str()
                .starts_with("examples/starter-source/skills/"),
            "{upstream_path}"
        );
        assert!(
            upstream_path
                .join_to(repository())
                .join("SKILL.md")
                .is_file(),
            "{upstream_path}"
        );
    }

    // Nothing fetched is committed: no lock, no attribution, and only the
    // local Skills under `skills/`.
    let root = starter_collection();
    assert!(!root.join("lock.toml").exists());
    assert!(!root.join("ATTRIBUTION.md").exists());
    let local = manifest
        .skills
        .iter()
        .filter(|(_, skill)| matches!(skill, Skill::Local(_)))
        .map(|(name, _)| name.to_string())
        .collect::<Vec<_>>();
    assert_eq!(names(&root.join("skills"))?, local);
    assert!(root.join("README.md").is_file());

    // A copy validates with the binary: nothing needs attention.
    let fixture = Fixture::new()?;
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert!(out.ends_with(", 0 items needing attention\n"), "{out}");
    Ok(())
}
