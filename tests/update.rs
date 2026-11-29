//! `check` and `update` against a Collection accepted from a local fixture
//! Git repository, with an isolated home, Source cache, staging root, and
//! Git configuration. Agent rewrites are performed by a mock agent script;
//! review answers are scripted.

use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Cursor, Read as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::*;
use skill_curator::collection::lock::Lock;
use skill_curator::collection::{Collection, CollectionError};
use skill_curator::materialize;
use skill_curator::rewrite::{self, Agent, Editor, Job, Proposal, RewriteError, Runner};
use skill_curator::safety::{HomeDir, Name};
use skill_curator::source::{Git, SourceCache};
use skill_curator::update::{
    self, Gate, Outcome, Plan, Report, Rewrite, Selection, Session, Status, UpdateError,
};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// Every file and directory below a root, with the contents of files.
type Snapshot = BTreeMap<PathBuf, Option<Vec<u8>>>;

/// Exit code for failures, including Skills left needing attention.
const FAILURE: i32 = 1;

const ALPHA_SKILL_MD: &str = "---
name: alpha
description: Alpha.
icon: flame
---
# Alpha

Ask one question at a time.
";

const BETA_SKILL_MD: &str = "---
name: beta
description: Beta.
---
# Beta

Be brief.
";

/// `alpha` is a Copy Skill, `trimmed` a deterministic Adapt Skill, `voiced`
/// an agent-assisted Adapt Skill, and `paired` a Composition of `alpha` and
/// `beta`; `notes` is local and never updated.
const MANIFEST: &str = r#"[sources.upstream]
url = "URL"

[skills.alpha]
mode = "copy"
source = "upstream"
upstream_path = "skills/alpha"

[skills.notes]
mode = "local"

[skills.paired]
mode = "composition"
intent = "intents/paired.md"
frontmatter = { set = { name = "paired" } }

[skills.paired.inputs.alpha]
source = "upstream"
upstream_path = "skills/alpha"
files = { exclude = ["evals"] }

[skills.paired.inputs.beta]
source = "upstream"
upstream_path = "skills/beta"

[skills.trimmed]
mode = "adapt"
source = "upstream"
upstream_path = "skills/alpha"
frontmatter = { remove = ["icon"] }
files = { exclude = ["evals"] }

[skills.voiced]
mode = "adapt"
source = "upstream"
upstream_path = "skills/alpha"
intent = "intents/voiced.md"
frontmatter = { remove = ["icon"] }
files = { exclude = ["evals"] }
"#;

/// Line the mock agent adds to every proposal.
const AGENT_LINE: &str = "Agent line.";

/// The mock agent, run in the staging directory. It counts its runs and
/// keeps a copy of each brief and the list of upstream diffs, then proposes
/// `det(R_new)` for an Adaptation, or the bodies of the inputs for a
/// Composition, followed by [`AGENT_LINE`].
const AGENT_SCRIPT: &str = r#"#!/bin/sh
set -e
record='RECORD'
runs=$(cat "$record/runs" 2>/dev/null || echo 0)
runs=$((runs + 1))
echo "$runs" > "$record/runs"
cat BRIEF.md > "$record/brief-$runs"
ls diffs > "$record/diffs-$runs" 2>/dev/null || true
if [ -d upstream ]; then
  cat upstream/SKILL.md > output/SKILL.md
else
  {
    printf -- '---\nname: paired\ndescription: Paired.\n---\n'
    for input in inputs/*; do sed -n '/^# /,$p' "$input/SKILL.md"; done
  } > output/SKILL.md
fi
printf 'Agent line.\n' >> output/SKILL.md
"#;

/// Attempts at starting a mock agent that is busy (see [`is_busy`]).
const BUSY_ATTEMPTS: u32 = 100;
/// Pause before starting a busy mock agent again.
const BUSY_PAUSE: Duration = Duration::from_millis(10);

/// Whether `result` failed only because the mock agent was busy: a process
/// started by another test thread briefly inherits the script while it is
/// still open for writing ("Text file busy"). Nothing was run, so the
/// rewrite can be attempted again.
fn is_busy<T>(result: &Result<T, RewriteError>) -> bool {
    matches!(
        result,
        Err(RewriteError::Spawn { source, .. })
            if source.kind() == io::ErrorKind::ExecutableFileBusy
    )
}

/// Rewrites with the mock agent script through the real agent handoff.
struct MockAgent {
    runner: Runner,
    staging_root: PathBuf,
}

impl Rewrite for MockAgent {
    fn rewrite(
        &mut self,
        job: Job,
        terminal_in: &mut dyn io::BufRead,
        terminal_out: &mut dyn io::Write,
    ) -> Result<Proposal, RewriteError> {
        let mut attempt = 1;
        loop {
            let result = rewrite::rewrite(
                job.clone(),
                &self.runner,
                &self.staging_root,
                terminal_in,
                terminal_out,
            );
            if !is_busy(&result) || attempt == BUSY_ATTEMPTS {
                return result;
            }
            attempt += 1;
            thread::sleep(BUSY_PAUSE);
        }
    }
}

/// A rewriter that must not be used: deterministic updates never run an
/// agent.
struct NoAgent;

impl Rewrite for NoAgent {
    fn rewrite(
        &mut self,
        job: Job,
        _: &mut dyn io::BufRead,
        _: &mut dyn io::Write,
    ) -> Result<Proposal, RewriteError> {
        panic!("an agent was run for Skill `{}`", job.skill);
    }
}

/// A Collection accepted from an upstream fixture repository.
struct Fixture {
    dir: TempDir,
}

impl Fixture {
    /// Creates the upstream repository and the Collection, then accepts every
    /// upstream Skill with `update`.
    fn new() -> Result<Self, Box<dyn Error>> {
        let fixture = Self::unaccepted()?;
        let (report, printed) = fixture.update(Selection::default(), "y\na\na\n")?;
        let outcomes = outcomes(&report);
        assert_eq!(
            outcomes,
            [
                ("alpha", "Updated"),
                ("trimmed", "Updated"),
                ("paired", "Accepted"),
                ("voiced", "Accepted"),
            ],
            "{printed}"
        );
        Ok(fixture)
    }

    /// The upstream repository and a Collection with no accepted Skill.
    fn unaccepted() -> Result<Self, Box<dyn Error>> {
        let fixture = Self {
            dir: TempDir::new()?,
        };
        fs::create_dir(fixture.home())?;
        fs::create_dir(fixture.record())?;
        fs::create_dir(fixture.upstream())?;
        fixture.git(&["init", "--quiet", "--initial-branch=main"])?;
        fixture.write_upstream("skills/alpha/SKILL.md", ALPHA_SKILL_MD)?;
        fixture.write_upstream("skills/alpha/README.md", "Readme.\n")?;
        fixture.write_upstream("skills/alpha/evals/basic.md", "Eval.\n")?;
        fixture.write_upstream("skills/beta/SKILL.md", BETA_SKILL_MD)?;
        fixture.commit("initial")?;

        let collection = fixture.collection();
        fs::create_dir_all(collection.join("intents"))?;
        fs::create_dir_all(collection.join("skills/notes"))?;
        fs::write(
            collection.join("intents/voiced.md"),
            "Answer in the user's voice.\n",
        )?;
        fs::write(
            collection.join("intents/paired.md"),
            "Combine alpha and beta.\n",
        )?;
        fs::write(
            collection.join("skills/notes/SKILL.md"),
            "---\nname: notes\ndescription: Notes.\n---\nNotes.\n",
        )?;
        let url = format!("file://{}", fixture.upstream().display());
        fs::write(
            collection.join("manifest.toml"),
            MANIFEST.replace("URL", &url),
        )?;
        let script = fixture.dir.path().join("agent.sh");
        fs::write(
            &script,
            AGENT_SCRIPT.replace("RECORD", &fixture.record().display().to_string()),
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        Ok(fixture)
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn cache_home(&self) -> PathBuf {
        self.dir.path().join("cache-home")
    }

    fn staging_root(&self) -> PathBuf {
        self.dir.path().join("staging")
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

    fn skill(&self, name: &str) -> PathBuf {
        self.collection().join("skills").join(name)
    }

    fn env(&self) -> Vec<(&'static str, OsString)> {
        vec![
            ("HOME", self.home().into_os_string()),
            ("XDG_CACHE_HOME", self.cache_home().into_os_string()),
            ("GIT_CONFIG_GLOBAL", OsString::from("/dev/null")),
            ("GIT_CONFIG_NOSYSTEM", OsString::from("1")),
        ]
    }

    /// Runs `git` in the upstream repository.
    fn git(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let output = Command::new("git")
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .envs(self.env())
            .env("GIT_AUTHOR_NAME", "Upstream")
            .env("GIT_AUTHOR_EMAIL", "upstream@example.com")
            .env("GIT_COMMITTER_NAME", "Upstream")
            .env("GIT_COMMITTER_EMAIL", "upstream@example.com")
            .current_dir(self.upstream())
            .args(args)
            .output()?;
        finish(&output, args)
    }

    fn write_upstream(&self, relative: &str, contents: &str) -> TestResult {
        let path = self.upstream().join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, contents)?;
        Ok(())
    }

    /// Commits every upstream change and returns the new Revision.
    fn commit(&self, message: &str) -> Result<String, Box<dyn Error>> {
        self.git(&["add", "--all"])?;
        self.git(&["commit", "--quiet", "--message", message])?;
        self.git(&["rev-parse", "HEAD"])
    }

    /// Changes the body of upstream `alpha` and commits it.
    fn change_alpha(&self) -> Result<String, Box<dyn Error>> {
        self.write_upstream(
            "skills/alpha/SKILL.md",
            &ALPHA_SKILL_MD.replace("one question", "two questions"),
        )?;
        self.commit("change alpha")
    }

    fn cache(&self) -> Result<SourceCache, Box<dyn Error>> {
        let home = HomeDir::new(self.home())?;
        let root = SourceCache::default_root(Some(self.cache_home().as_os_str()), &home);
        let git = self
            .env()
            .into_iter()
            .fold(Git::system(), |git, (key, value)| git.env(key, value));
        Ok(SourceCache::new(root, git))
    }

    fn load(&self) -> Result<Collection, Box<dyn Error>> {
        Ok(Collection::load(&self.collection())?)
    }

    fn check(&self, selection: &Selection) -> Result<Plan, Box<dyn Error>> {
        Ok(update::check(&self.load()?, &self.cache()?, selection)?)
    }

    fn mock_agent(&self) -> MockAgent {
        MockAgent {
            runner: Runner::new(Agent::Pi).with_program(self.dir.path().join("agent.sh")),
            staging_root: self.staging_root(),
        }
    }

    /// Plans and runs `update` on `selection` with the mock agent, answering
    /// with `answers`. Returns the report and everything printed.
    fn update(
        &self,
        selection: Selection,
        answers: &str,
    ) -> Result<(Report, String), Box<dyn Error>> {
        let collection = self.load()?;
        let plan = update::check(&collection, &self.cache()?, &selection)?;
        self.apply(&collection, plan, answers, &mut self.mock_agent(), None)
    }

    fn apply(
        &self,
        collection: &Collection,
        plan: Plan,
        answers: &str,
        rewriter: &mut dyn Rewrite,
        editor: Option<Editor>,
    ) -> Result<(Report, String), Box<dyn Error>> {
        let staging_root = self.staging_root();
        let mut terminal_in = Cursor::new(answers.as_bytes().to_vec());
        let mut terminal_out = Vec::new();
        let mut session = Session {
            rewriter,
            editor,
            staging_root: &staging_root,
            terminal_in: &mut terminal_in,
            terminal_out: &mut terminal_out,
            gate: Gate::default(),
        };
        let report = update::update(collection, plan, &mut session)?;
        Ok((report, String::from_utf8(terminal_out)?))
    }

    fn lock(&self) -> Result<Lock, Box<dyn Error>> {
        Ok(Lock::from_toml(&fs::read_to_string(
            self.collection().join("lock.toml"),
        )?)?)
    }

    /// The pinned Revisions of Skill `name`, by input (`-` for none).
    fn pinned(&self, name: &str) -> Result<Vec<(String, String)>, Box<dyn Error>> {
        let lock = self.lock()?;
        let locked = lock
            .skills
            .get(&Name::new(name)?)
            .ok_or_else(|| format!("{name} is not locked"))?;
        Ok(locked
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

    /// Every file and directory of the Collection, with file contents.
    fn snapshot(&self) -> Result<Snapshot, Box<dyn Error>> {
        snapshot(&self.collection())
    }

    fn runs(&self) -> Result<usize, Box<dyn Error>> {
        let path = self.record().join("runs");
        if !path.exists() {
            return Ok(0);
        }
        Ok(fs::read_to_string(path)?.trim().parse()?)
    }

    fn recorded(&self, file: &str) -> Result<String, Box<dyn Error>> {
        Ok(fs::read_to_string(self.record().join(file))?)
    }

    fn read_skill(&self, name: &str) -> Result<String, Box<dyn Error>> {
        Ok(fs::read_to_string(self.skill(name).join("SKILL.md"))?)
    }

    /// The `skill-curator` binary, isolated like the library calls.
    fn command(&self) -> assert_cmd::Command {
        let mut command = cargo_bin_cmd!("skill-curator");
        command.env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command
            .envs(self.env())
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .current_dir(self.collection());
        command
    }

    /// Asserts that no staging directory of a Skill swap or a rewrite was
    /// left behind.
    fn assert_no_leftovers(&self) -> TestResult {
        for entry in fs::read_dir(self.collection().join("skills"))? {
            let name = entry?.file_name();
            assert!(
                !name.to_string_lossy().starts_with('.'),
                "leftover {name:?} in skills/"
            );
        }
        if self.staging_root().exists() {
            assert_eq!(fs::read_dir(self.staging_root())?.count(), 0);
        }
        Ok(())
    }
}

fn snapshot(root: &Path) -> Result<Snapshot, Box<dyn Error>> {
    let mut entries = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let relative = path.strip_prefix(root)?.to_path_buf();
            if fs::symlink_metadata(&path)?.is_dir() {
                pending.push(path);
                entries.insert(relative, None);
            } else {
                entries.insert(relative, Some(fs::read(&path)?));
            }
        }
    }
    Ok(entries)
}

/// The trimmed standard output of a successful command.
fn finish(output: &Output, args: &[&str]) -> Result<String, Box<dyn Error>> {
    if !output.status.success() {
        return Err(format!(
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout.clone())?.trim().to_owned())
}

fn name(raw: &str) -> Result<Name, Box<dyn Error>> {
    Ok(Name::new(raw)?)
}

fn skills(names: &[&str]) -> Result<Selection, Box<dyn Error>> {
    Ok(Selection {
        sources: Vec::new(),
        skills: names
            .iter()
            .map(|raw| name(raw))
            .collect::<Result<_, _>>()?,
    })
}

/// Each Skill's outcome, by the name of its variant.
fn outcomes(report: &Report) -> Vec<(&str, &'static str)> {
    report
        .skills
        .iter()
        .map(|(name, outcome)| {
            let label = match outcome {
                Outcome::Updated => "Updated",
                Outcome::Bumped => "Bumped",
                Outcome::Accepted => "Accepted",
                Outcome::Rejected => "Rejected",
                Outcome::Skipped => "Skipped",
                Outcome::NotApplied => "NotApplied",
                Outcome::NotReached => "NotReached",
                Outcome::Failed(_) => "Failed",
                _ => "unknown",
            };
            (name.as_str(), label)
        })
        .collect()
}

/// Each Skill's status in `plan`.
fn statuses(plan: &Plan) -> Vec<(&str, Status)> {
    plan.skills()
        .iter()
        .map(|skill| (skill.name().as_str(), skill.status()))
        .collect()
}

fn planned<'a>(plan: &'a Plan, skill: &str) -> Result<&'a update::PlannedSkill, Box<dyn Error>> {
    Ok(plan
        .skills()
        .iter()
        .find(|planned| planned.name().as_str() == skill)
        .ok_or_else(|| format!("{skill} is not planned"))?)
}

#[test]
fn a_new_collection_is_accepted_through_update() -> TestResult {
    let fixture = Fixture::new()?;
    let head = fixture.git(&["rev-parse", "HEAD"])?;
    assert_eq!(fixture.read_skill("alpha")?, ALPHA_SKILL_MD);
    assert!(!fixture.read_skill("trimmed")?.contains("icon"));
    assert!(!fixture.skill("trimmed").join("evals").exists());
    assert!(fixture.read_skill("voiced")?.ends_with("Agent line.\n"));
    let paired = fixture.read_skill("paired")?;
    assert!(paired.contains("Ask one question") && paired.contains("Be brief."));
    assert_eq!(
        fixture.pinned("paired")?,
        [
            ("alpha".to_owned(), head.clone()),
            ("beta".to_owned(), head)
        ]
    );
    let attribution = fs::read_to_string(fixture.collection().join("ATTRIBUTION.md"))?;
    for skill in ["alpha", "paired", "trimmed", "voiced"] {
        assert!(
            attribution.contains(&format!("## `{skill}`")),
            "{attribution}"
        );
    }
    assert!(!fixture.lock()?.skills.contains_key(&name("notes")?));
    fixture.assert_no_leftovers()?;

    // Accepted and unchanged upstream: nothing to do.
    let plan = fixture.check(&Selection::default())?;
    assert!(
        statuses(&plan)
            .iter()
            .all(|(_, status)| *status == Status::Unchanged),
        "{:?}",
        statuses(&plan)
    );
    Ok(())
}

#[test]
fn check_classifies_upstream_changes_without_modifying_the_collection() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let before = fixture.snapshot()?;
    let plan = fixture.check(&Selection::default())?;
    assert_eq!(
        statuses(&plan),
        [
            ("alpha", Status::DeterministicOnly),
            ("paired", Status::NeedsAgent),
            ("trimmed", Status::DeterministicOnly),
            ("voiced", Status::NeedsAgent),
        ]
    );
    assert!(planned(&plan, "paired")?.detail().contains("`alpha`"));
    assert!(!planned(&plan, "paired")?.detail().contains("`beta`"));
    assert_eq!(plan.pending(), 0);
    // License warnings are shown: the fixture Source has no license file.
    assert!(
        planned(&plan, "alpha")?
            .notes()
            .iter()
            .any(|note| note.starts_with("warning: no license file found"))
    );
    assert_eq!(fixture.snapshot()?, before);

    // Selections: by Skill, and by Source.
    let plan = fixture.check(&skills(&["voiced"])?)?;
    assert_eq!(statuses(&plan), [("voiced", Status::NeedsAgent)]);
    let plan = fixture.check(&Selection {
        sources: vec![name("upstream")?],
        skills: Vec::new(),
    })?;
    assert_eq!(plan.skills().len(), 4);
    for (selection, expected) in [
        (
            Selection {
                sources: vec![name("missing")?],
                skills: Vec::new(),
            },
            "Source `missing` is not declared",
        ),
        (skills(&["missing"])?, "Skill `missing` is not declared"),
        (skills(&["notes"])?, "Skill `notes` is a local Skill"),
    ] {
        let err = update::check(&fixture.load()?, &fixture.cache()?, &selection)
            .err()
            .ok_or("an invalid selection was accepted")?;
        assert!(err.to_string().starts_with(expected), "{err}");
    }

    // The binary: `check` and `update --dry-run` print the same table and
    // change nothing.
    let table = fixture.command().arg("check").assert().success();
    let printed = String::from_utf8(table.get_output().stdout.clone())?;
    assert!(
        printed.starts_with("SKILL    MODE         STATUS"),
        "{printed}"
    );
    assert!(printed.contains("\nalpha    copy         deterministic-only  "));
    assert!(printed.contains("\nvoiced   adapt        needs-agent  "));
    fixture
        .command()
        .args(["update", "--dry-run"])
        .assert()
        .success()
        .stdout(printed);
    assert_eq!(fixture.snapshot()?, before);
    fixture
        .command()
        .args(["check", "--source", "missing"])
        .assert()
        .code(FAILURE)
        .stderr(predicate::str::contains("Source `missing` is not declared"));
    Ok(())
}

#[test]
fn deterministic_updates_are_applied_as_one_batch_without_an_agent() -> TestResult {
    let fixture = Fixture::new()?;
    let voiced = fixture.read_skill("voiced")?;
    let head = fixture.change_alpha()?;
    let collection = fixture.load()?;
    let plan = update::check(
        &collection,
        &fixture.cache()?,
        &skills(&["alpha", "trimmed"])?,
    )?;
    let (report, printed) = fixture.apply(&collection, plan, "d\ny\n", &mut NoAgent, None)?;
    assert_eq!(
        outcomes(&report),
        [("alpha", "Updated"), ("trimmed", "Updated")]
    );
    assert!(printed.contains("Deterministic updates and Revision bumps (2)"));
    assert!(printed.contains("  alpha: replace skills/alpha/:\n    - modified: `SKILL.md`"));
    // `diff` shows the full changes before the answer.
    assert!(
        printed.contains("+Ask two questions at a time."),
        "{printed}"
    );
    assert!(fixture.read_skill("alpha")?.contains("two questions"));
    assert!(fixture.read_skill("trimmed")?.contains("two questions"));
    assert!(!fixture.read_skill("trimmed")?.contains("icon"));
    assert_eq!(fixture.pinned("alpha")?, [("-".to_owned(), head.clone())]);
    assert_eq!(fixture.pinned("trimmed")?, [("-".to_owned(), head.clone())]);
    // Skills outside the batch are untouched.
    assert_eq!(fixture.read_skill("voiced")?, voiced);
    assert_ne!(fixture.pinned("voiced")?, [("-".to_owned(), head.clone())]);
    let attribution = fs::read_to_string(fixture.collection().join("ATTRIBUTION.md"))?;
    assert!(attribution.contains(&format!("at Revision `{head}`")));
    fixture.assert_no_leftovers()?;
    // The accepted state is recorded: nothing is left to do.
    assert_eq!(
        statuses(&fixture.check(&skills(&["alpha", "trimmed"])?)?),
        [("alpha", Status::Unchanged), ("trimmed", Status::Unchanged)]
    );
    Ok(())
}

#[test]
fn declining_the_batch_leaves_every_skill_at_its_pinned_revision() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let before = fixture.snapshot()?;
    let collection = fixture.load()?;
    let plan = update::check(
        &collection,
        &fixture.cache()?,
        &skills(&["alpha", "trimmed"])?,
    )?;
    let (report, _) = fixture.apply(&collection, plan, "n\n", &mut NoAgent, None)?;
    assert_eq!(
        outcomes(&report),
        [("alpha", "NotApplied"), ("trimmed", "NotApplied")]
    );
    assert!(!report.stopped);
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}

#[test]
fn a_no_op_upstream_change_advances_the_revision_without_an_agent() -> TestResult {
    let fixture = Fixture::new()?;
    // Only a file every Adaptation and the Composition input exclude.
    fixture.write_upstream("skills/alpha/evals/basic.md", "Another eval.\n")?;
    let head = fixture.commit("change evals")?;
    let before = fixture.snapshot()?;
    let collection = fixture.load()?;
    let plan = update::check(&collection, &fixture.cache()?, &Selection::default())?;
    assert_eq!(
        statuses(&plan),
        [
            ("alpha", Status::DeterministicOnly),
            ("paired", Status::NoOp),
            ("trimmed", Status::NoOp),
            ("voiced", Status::NoOp),
        ]
    );
    assert!(planned(&plan, "voiced")?.detail().starts_with("no-op: "));
    let mut table = Vec::new();
    plan.write_table(&mut table)?;
    assert!(String::from_utf8(table)?.contains("\nvoiced   adapt        unchanged  "));

    let (report, printed) = fixture.apply(&collection, plan, "y\n", &mut NoAgent, None)?;
    assert_eq!(
        outcomes(&report),
        [
            ("alpha", "Updated"),
            ("paired", "Bumped"),
            ("trimmed", "Bumped"),
            ("voiced", "Bumped"),
        ]
    );
    assert!(printed.contains("  voiced: advance the pinned Revision only"));
    for skill in ["paired", "trimmed", "voiced"] {
        let skill_md = PathBuf::from("skills").join(skill).join("SKILL.md");
        assert_eq!(
            fixture.snapshot()?.get(&skill_md),
            before.get(&skill_md),
            "{skill}"
        );
    }
    assert_eq!(fixture.pinned("voiced")?, [("-".to_owned(), head.clone())]);
    assert_eq!(
        fixture.pinned("paired")?,
        [
            ("alpha".to_owned(), head.clone()),
            ("beta".to_owned(), head)
        ]
    );
    assert_eq!(
        statuses(&fixture.check(&Selection::default())?)
            .iter()
            .filter(|(_, status)| *status != Status::Unchanged)
            .count(),
        0
    );
    Ok(())
}

#[test]
fn a_rule_change_is_never_recorded_as_applied_to_a_skill_that_does_not_follow_it() -> TestResult {
    let fixture = Fixture::new()?;
    // An accepted manual edit of the agent-assisted `voiced`.
    let edited = fixture
        .read_skill("voiced")?
        .replace("name: alpha", "name: custom");
    fs::write(fixture.skill("voiced").join("SKILL.md"), &edited)?;
    let report = materialize::materialize(
        &fixture.load()?,
        &fixture.cache()?,
        &materialize::Options {
            accept: vec![name("voiced")?],
            reset: Vec::new(),
        },
    )?;
    assert_eq!(report.pending(), 0);
    // A D1 rule that leaves upstream as it is (it is already `alpha`), for
    // `voiced` and for `trimmed`, still exactly its deterministic adaptation.
    let manifest = fixture.collection().join("manifest.toml");
    let declared = fs::read_to_string(&manifest)?;
    let changed = declared
        .replace(
            "intent = \"intents/voiced.md\"\nfrontmatter = { remove = [\"icon\"] }",
            "intent = \"intents/voiced.md\"\nfrontmatter = { remove = [\"icon\"], set = { name = \"alpha\" } }",
        )
        .replace(
            "upstream_path = \"skills/alpha\"\nfrontmatter = { remove = [\"icon\"] }",
            "upstream_path = \"skills/alpha\"\nfrontmatter = { remove = [\"icon\"], set = { name = \"alpha\" } }",
        );
    assert_eq!(changed.matches("set = { name = \"alpha\" }").count(), 2);
    fs::write(&manifest, changed)?;

    let plan = fixture.check(&skills(&["trimmed", "voiced"])?)?;
    assert_eq!(
        statuses(&plan),
        [("trimmed", Status::NoOp), ("voiced", Status::NeedsAgent)]
    );
    let detail = planned(&plan, "voiced")?.detail();
    assert!(detail.contains("rules (D1/D2) changed"), "{detail}");

    let (report, printed) = fixture.update(skills(&["trimmed", "voiced"])?, "y\na\n")?;
    assert_eq!(
        outcomes(&report),
        [("trimmed", "Bumped"), ("voiced", "Accepted")],
        "{printed}"
    );
    assert!(
        fixture
            .read_skill("voiced")?
            .starts_with("---\nname: alpha\n")
    );
    assert_eq!(
        statuses(&fixture.check(&skills(&["trimmed", "voiced"])?)?),
        [
            ("trimmed", Status::Unchanged),
            ("voiced", Status::Unchanged)
        ]
    );
    // `lock.toml` tells the truth: `materialize` has nothing left to replay.
    let report = materialize::materialize(
        &fixture.load()?,
        &fixture.cache()?,
        &materialize::Options::default(),
    )?;
    for (skill, outcome) in &report.skills {
        if ["trimmed", "voiced"].contains(&skill.as_str()) {
            assert!(
                matches!(outcome, materialize::Outcome::Unchanged),
                "{skill}: {}",
                outcome.describe(skill)
            );
        }
    }
    Ok(())
}

#[test]
fn an_unreachable_pinned_revision_degrades_to_a_two_way_comparison() -> TestResult {
    let fixture = Fixture::new()?;
    let runs = fixture.runs()?;
    let old = fixture.pinned("voiced")?;
    // Rewrite upstream history: the pinned Revision disappears from the
    // Source, and the Source cache is gone too.
    fixture.write_upstream(
        "skills/alpha/SKILL.md",
        &ALPHA_SKILL_MD.replace("one question", "two questions"),
    )?;
    fixture.git(&["add", "--all"])?;
    fixture.git(&["commit", "--quiet", "--amend", "--message", "rewritten"])?;
    fixture.git(&["reflog", "expire", "--expire=now", "--all"])?;
    fixture.git(&["gc", "--quiet", "--prune=now"])?;
    fs::remove_dir_all(fixture.cache_home())?;
    let head = fixture.git(&["rev-parse", "HEAD"])?;
    assert_ne!(old, [("-".to_owned(), head.clone())]);

    let collection = fixture.load()?;
    let plan = update::check(
        &collection,
        &fixture.cache()?,
        &skills(&["paired", "voiced"])?,
    )?;
    // Both the Adaptation and every Composition input degrade to two-way,
    // and need an agent even for `beta`, whose content did not change.
    for skill in ["paired", "voiced"] {
        let planned = planned(&plan, skill)?;
        assert_eq!(planned.status(), Status::NeedsAgent, "{skill}");
        assert!(
            planned
                .notes()
                .iter()
                .any(|note| note.starts_with("warning: two-way comparison")),
            "{skill}: {:?}",
            planned.notes()
        );
    }
    let detail = planned(&plan, "paired")?.detail();
    assert!(
        detail.contains("`alpha`") && detail.contains("`beta`"),
        "{detail}"
    );
    let (report, printed) =
        fixture.apply(&collection, plan, "a\na\n", &mut fixture.mock_agent(), None)?;
    assert!(printed.contains("warning: two-way comparison"), "{printed}");
    assert_eq!(
        outcomes(&report),
        [("paired", "Accepted"), ("voiced", "Accepted")]
    );
    // Without the pinned Revisions there is no upstream diff to show.
    assert_eq!(fixture.recorded(&format!("diffs-{}", runs + 1))?, "");
    assert!(
        fixture
            .recorded(&format!("brief-{}", runs + 2))?
            .contains("two-way comparison")
    );
    assert!(fixture.read_skill("voiced")?.contains("two questions"));
    assert!(fixture.read_skill("paired")?.contains("two questions"));
    assert_eq!(fixture.pinned("voiced")?, [("-".to_owned(), head.clone())]);
    assert_eq!(
        fixture.pinned("paired")?,
        [
            ("alpha".to_owned(), head.clone()),
            ("beta".to_owned(), head)
        ]
    );
    Ok(())
}

#[test]
fn a_composition_is_regenerated_when_one_of_its_inputs_changes() -> TestResult {
    let fixture = Fixture::new()?;
    let runs = fixture.runs()?;
    fixture.write_upstream(
        "skills/beta/SKILL.md",
        &BETA_SKILL_MD.replace("Be brief.", "Be brief and kind."),
    )?;
    let head = fixture.commit("change beta")?;
    let plan = fixture.check(&Selection::default())?;
    assert_eq!(
        statuses(&plan),
        [
            ("alpha", Status::NoOp),
            ("paired", Status::NeedsAgent),
            ("trimmed", Status::NoOp),
            ("voiced", Status::NoOp),
        ]
    );
    let detail = planned(&plan, "paired")?.detail();
    assert!(detail.starts_with("`beta` "), "{detail}");
    assert!(!detail.contains("`alpha`"), "{detail}");

    let (report, printed) = fixture.update(skills(&["paired"])?, "a\n")?;
    assert_eq!(outcomes(&report), [("paired", "Accepted")]);
    assert!(printed.contains("+Be brief and kind."), "{printed}");
    let run = runs + 1;
    assert_eq!(fixture.runs()?, run);
    // Only the changed input has an upstream diff in the staging directory.
    assert_eq!(fixture.recorded(&format!("diffs-{run}"))?, "beta.diff\n");
    let paired = fixture.read_skill("paired")?;
    assert!(paired.contains("Be brief and kind.") && paired.contains("Ask one question"));
    assert_eq!(
        fixture.pinned("paired")?,
        [
            ("alpha".to_owned(), head.clone()),
            ("beta".to_owned(), head)
        ]
    );
    fixture.assert_no_leftovers()?;
    Ok(())
}

#[test]
fn review_accepts_the_proposal() -> TestResult {
    let fixture = Fixture::new()?;
    let head = fixture.change_alpha()?;
    let (report, printed) = fixture.update(skills(&["voiced"])?, "a\n")?;
    assert_eq!(outcomes(&report), [("voiced", "Accepted")]);
    assert!(
        printed.contains("[1/1] Skill `voiced` (adapt): "),
        "{printed}"
    );
    assert!(printed.contains("Proposed changes to `voiced`:"));
    assert_eq!(
        fixture.read_skill("voiced")?,
        "---\nname: alpha\ndescription: Alpha.\n---\n# Alpha\n\nAsk two questions at a time.\nAgent line.\n"
    );
    assert_eq!(fixture.pinned("voiced")?, [("-".to_owned(), head)]);
    assert_eq!(
        statuses(&fixture.check(&skills(&["voiced"])?)?),
        [("voiced", Status::Unchanged)]
    );
    fixture.assert_no_leftovers()?;
    Ok(())
}

#[test]
fn review_rejects_or_skips_without_changing_anything() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let before = fixture.snapshot()?;
    for (answers, outcome) in [("r\n", "Rejected"), ("skip\n", "Skipped")] {
        let (report, _) = fixture.update(skills(&["voiced"])?, answers)?;
        assert_eq!(outcomes(&report), [("voiced", outcome)]);
        assert!(!report.stopped);
        assert_eq!(report.unresolved(), 0);
        assert_eq!(fixture.snapshot()?, before, "{answers}");
        fixture.assert_no_leftovers()?;
    }
    // Still pending upstream.
    assert_eq!(
        statuses(&fixture.check(&skills(&["voiced"])?)?),
        [("voiced", Status::NeedsAgent)]
    );
    Ok(())
}

#[test]
fn review_re_runs_the_agent_with_extra_guidance() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let runs = fixture.runs()?;
    let (report, printed) = fixture.update(
        skills(&["voiced"])?,
        "what\nre-run\nKeep it short.\nUse lists.\n\nrerun\nMention examples.\n\na\n",
    )?;
    assert_eq!(outcomes(&report), [("voiced", "Accepted")]);
    assert!(printed.contains("Unknown answer `what`."));
    assert!(printed.contains("Extra guidance for the agent"));
    assert_eq!(fixture.runs()?, runs + 3);
    let first = fixture.recorded(&format!("brief-{}", runs + 1))?;
    let second = fixture.recorded(&format!("brief-{}", runs + 2))?;
    let third = fixture.recorded(&format!("brief-{}", runs + 3))?;
    assert!(!first.contains("Extra guidance"));
    assert!(second.contains("Keep it short.\nUse lists."), "{second}");
    assert!(!second.contains("Mention examples."));
    // Guidance accumulates over re-runs.
    assert!(third.contains("Keep it short.\nUse lists.") && third.contains("Mention examples."));
    assert!(
        fixture
            .read_skill("voiced")?
            .ends_with(&format!("{AGENT_LINE}\n"))
    );
    Ok(())
}

#[test]
fn review_edits_the_proposal_in_the_users_editor() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let collection = fixture.load()?;
    let plan = update::check(&collection, &fixture.cache()?, &skills(&["voiced"])?)?;
    let mut agent = fixture.mock_agent();
    // The editor appends a line to the file it is given; `sh -c` runs no
    // script file, which another test thread could still hold open.
    let editor = Editor::new(
        "sh",
        ["-c", "printf 'Edited by hand.\\n' >> \"$1\"", "editor"],
    );
    let (report, printed) = fixture.apply(&collection, plan, "e\na\n", &mut agent, Some(editor))?;
    assert_eq!(outcomes(&report), [("voiced", "Accepted")], "{printed}");
    assert!(printed.contains("Editing the proposed Skill `voiced`"));
    assert!(
        fixture
            .read_skill("voiced")?
            .ends_with("Agent line.\nEdited by hand.\n")
    );

    // Without an editor, `edit` is refused and the review goes on.
    fixture.change_alpha_again()?;
    let (report, printed) = fixture.update(skills(&["voiced"])?, "e\ns\n")?;
    assert_eq!(outcomes(&report), [("voiced", "Skipped")]);
    assert!(printed.contains("No editor is set"));
    Ok(())
}

impl Fixture {
    fn change_alpha_again(&self) -> Result<String, Box<dyn Error>> {
        self.write_upstream(
            "skills/alpha/SKILL.md",
            &ALPHA_SKILL_MD.replace("one question", "three questions"),
        )?;
        self.commit("change alpha again")
    }
}

#[test]
fn stopping_the_review_keeps_accepted_skills_and_leaves_the_others_at_their_pinned_revision()
-> TestResult {
    for answers in ["y\na\n", "y\na\nq\n"] {
        let fixture = Fixture::new()?;
        let voiced = fixture.pinned("voiced")?;
        let head = fixture.change_alpha()?;
        let before = fixture.snapshot()?;
        let (report, _) = fixture.update(Selection::default(), answers)?;
        assert_eq!(
            outcomes(&report),
            [
                ("alpha", "Updated"),
                ("trimmed", "Updated"),
                ("paired", "Accepted"),
                ("voiced", "NotReached"),
            ],
            "{answers:?}"
        );
        assert!(report.stopped);
        assert_eq!(report.not_reached(), 1);
        for skill in ["alpha", "trimmed", "paired"] {
            assert_eq!(
                fixture.pinned(skill)?.first().map(|(_, revision)| revision),
                Some(&head),
                "{skill}"
            );
        }
        // `voiced` is exactly as it was: files and lock entry.
        let after = fixture.snapshot()?;
        for (path, contents) in &before {
            if path.starts_with("skills/voiced") {
                assert_eq!(after.get(path), Some(contents), "{}", path.display());
            }
        }
        assert_eq!(fixture.pinned("voiced")?, voiced);
        fixture.assert_no_leftovers()?;
    }

    // Stopping at the batch decides nothing.
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let before = fixture.snapshot()?;
    let (report, _) = fixture.update(Selection::default(), "q\n")?;
    assert!(report.stopped);
    assert_eq!(report.not_reached(), 4);
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}

#[test]
fn a_failed_rewrite_can_be_skipped() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let before = fixture.snapshot()?;
    let collection = fixture.load()?;
    let plan = update::check(&collection, &fixture.cache()?, &skills(&["voiced"])?)?;
    let mut failing = MockAgent {
        runner: Runner::new(Agent::Pi).with_program(fixture.dir.path().join("missing-agent")),
        staging_root: fixture.staging_root(),
    };
    let (report, printed) = fixture.apply(&collection, plan, "s\n", &mut failing, None)?;
    assert_eq!(outcomes(&report), [("voiced", "Skipped")]);
    assert!(printed.contains("The rewrite of `voiced` failed: cannot start pi"));
    assert_eq!(fixture.snapshot()?, before);
    fixture.assert_no_leftovers()?;
    Ok(())
}

#[test]
fn manual_edits_block_the_update_and_are_never_overwritten() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let readme = fixture.skill("trimmed").join("README.md");
    fs::write(&readme, "Edited by hand.\n")?;
    let plan = fixture.check(&skills(&["trimmed"])?)?;
    let trimmed = planned(&plan, "trimmed")?;
    assert_eq!(trimmed.status(), Status::Blocked);
    assert!(
        trimmed.notes()[0].contains("`skill-curator materialize --accept trimmed`"),
        "{:?}",
        trimmed.notes()
    );
    assert_eq!(plan.pending(), 1);
    fixture
        .command()
        .args(["check", "--skill", "trimmed"])
        .assert()
        .code(FAILURE)
        .stdout(predicate::str::contains("blocked"));

    // Edited after `check` planned the update: the edit wins.
    let collection = fixture.load()?;
    let plan = update::check(&collection, &fixture.cache()?, &skills(&["alpha"])?)?;
    let alpha = fixture.skill("alpha").join("SKILL.md");
    fs::write(&alpha, "---\nname: alpha\ndescription: Mine.\n---\nMine.\n")?;
    let before = fixture.snapshot()?;
    let (report, _) = fixture.apply(&collection, plan, "y\n", &mut NoAgent, None)?;
    assert!(matches!(
        report.skills.as_slice(),
        [(_, Outcome::Failed(UpdateError::Changed { .. }))]
    ));
    assert_eq!(report.unresolved(), 1);
    assert_eq!(fixture.snapshot()?, before);
    fixture.assert_no_leftovers()?;
    Ok(())
}

#[test]
fn what_another_command_records_during_the_update_is_kept() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let collection = fixture.load()?;
    let plan = update::check(&collection, &fixture.cache()?, &skills(&["alpha"])?)?;
    // While `update` waits, the user accepts a manual edit of `voiced` in
    // another terminal.
    fs::write(fixture.skill("voiced").join("README.md"), "Mine.\n")?;
    let report = materialize::materialize(
        &fixture.load()?,
        &fixture.cache()?,
        &materialize::Options {
            accept: vec![name("voiced")?],
            reset: Vec::new(),
        },
    )?;
    assert_eq!(report.pending(), 0);
    let voiced = fixture
        .lock()?
        .skills
        .get(&name("voiced")?)
        .cloned()
        .ok_or("voiced is not locked")?;

    let (report, _) = fixture.apply(&collection, plan, "y\n", &mut NoAgent, None)?;
    assert_eq!(outcomes(&report), [("alpha", "Updated")]);
    assert_eq!(
        fixture.lock()?.skills.get(&name("voiced")?),
        Some(&voiced),
        "the acceptance of `voiced` was undone"
    );
    let report = materialize::materialize(
        &fixture.load()?,
        &fixture.cache()?,
        &materialize::Options::default(),
    )?;
    assert_eq!(report.pending(), 0);
    Ok(())
}

#[test]
fn a_skill_whose_lock_cannot_be_written_is_put_back() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let collection = fixture.load()?;
    let plan = update::check(&collection, &fixture.cache()?, &skills(&["alpha"])?)?;
    let lock = fixture.collection().join("lock.toml");
    let lock_text = fs::read(&lock)?;
    // `lock.toml` can still be read, and `skills/` written, but no file can
    // be created next to `lock.toml` to replace it.
    fs::set_permissions(fixture.collection(), fs::Permissions::from_mode(0o555))?;
    let alpha = fixture.read_skill("alpha")?;
    let applied = fixture.apply(&collection, plan, "y\n", &mut NoAgent, None);
    fs::set_permissions(fixture.collection(), fs::Permissions::from_mode(0o755))?;
    let (report, _) = applied?;
    assert!(
        matches!(
            report.skills.as_slice(),
            [(
                _,
                Outcome::Failed(UpdateError::Collection(CollectionError::Write { .. }))
            )]
        ),
        "{:?}",
        report.skills
    );
    assert_eq!(fixture.read_skill("alpha")?, alpha);
    assert_eq!(fs::read(&lock)?, lock_text);
    fixture.assert_no_leftovers()?;
    assert_eq!(
        statuses(&fixture.check(&skills(&["alpha"])?)?),
        [("alpha", Status::DeterministicOnly)]
    );
    Ok(())
}

#[test]
fn a_moved_upstream_skill_is_reported_with_nearby_skills() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.git(&["mv", "skills/beta", "skills/gamma"])?;
    fixture.commit("move beta")?;
    let before = fixture.snapshot()?;
    let plan = fixture.check(&skills(&["paired"])?)?;
    let paired = planned(&plan, "paired")?;
    assert_eq!(paired.status(), Status::MissingMoved);
    assert!(
        paired
            .detail()
            .contains("`skills/beta` of Source `upstream` is not a Skill")
    );
    assert!(
        paired
            .notes()
            .iter()
            .any(|note| note.contains("skills/gamma"))
    );
    let (report, _) = fixture.apply(&fixture.load()?, plan, "", &mut NoAgent, None)?;
    assert!(report.skills.is_empty());
    assert_eq!(report.unresolved(), 1);
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}

#[test]
fn the_binary_applies_deterministic_updates() -> TestResult {
    let fixture = Fixture::new()?;
    let head = fixture.change_alpha()?;
    fixture
        .command()
        .args(["update", "--skill", "alpha", "--source", "upstream"])
        .write_stdin("y\n")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "alpha: updated skills/alpha/ and lock.toml",
        ));
    assert_eq!(fixture.pinned("alpha")?, [("-".to_owned(), head)]);
    // Stopping before deciding exits with a failure.
    fixture
        .command()
        .args(["update", "--skill", "trimmed"])
        .write_stdin("")
        .assert()
        .code(FAILURE)
        .stderr(predicate::str::contains("the update was stopped"));
    Ok(())
}

#[test]
fn ctrl_c_during_a_review_ends_update_without_changing_the_skill() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let before = fixture.snapshot()?;
    let mut command = Command::new(assert_cmd::cargo::cargo_bin!("skill-curator"));
    command.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        command.env("PATH", path);
    }
    let mut child = command
        .envs(fixture.env())
        .env("XDG_CONFIG_HOME", fixture.dir.path().join("config"))
        .current_dir(fixture.collection())
        .args(["update", "--manual", "--skill", "voiced"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut printed = Vec::new();
        let mut byte = [0; 1];
        while stdout.read(&mut byte).is_ok_and(|read| read == 1) {
            printed.push(byte[0]);
            if String::from_utf8_lossy(&printed).contains("Press Enter when the proposed Skill") {
                let _ = sender.send(());
                return;
            }
        }
    });
    if receiver.recv_timeout(Duration::from_secs(60)).is_err() {
        child.kill()?;
        return Err("update never waited for the manual rewrite".into());
    }
    let status = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()?;
    assert!(status.success());
    let status = child.wait()?;
    assert_eq!(status.code(), Some(update::INTERRUPTED));
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}

#[test]
fn an_unrecorded_skill_directory_blocks_the_update_and_is_never_overwritten() -> TestResult {
    let fixture = Fixture::unaccepted()?;
    // The user wrote `skills/alpha/` before declaring `alpha` upstream.
    let mine = "---\nname: alpha\ndescription: Mine.\n---\nMine.\n";
    fs::create_dir_all(fixture.skill("alpha"))?;
    fs::write(fixture.skill("alpha").join("SKILL.md"), mine)?;
    let before = fixture.snapshot()?;
    let collection = fixture.load()?;
    let plan = update::check(&collection, &fixture.cache()?, &skills(&["alpha"])?)?;
    let alpha = planned(&plan, "alpha")?;
    assert_eq!(alpha.status(), Status::Blocked);
    assert_eq!(alpha.detail(), "skills/alpha/ exists but is not recorded");
    assert!(
        alpha
            .notes()
            .iter()
            .any(|note| note.contains("lock.toml records no accepted state for it")),
        "{:?}",
        alpha.notes()
    );
    assert_eq!(plan.pending(), 1);
    fixture
        .command()
        .args(["check", "--skill", "alpha"])
        .assert()
        .code(FAILURE)
        .stdout(predicate::str::contains("blocked"));
    let (report, _) = fixture.apply(&collection, plan, "y\n", &mut NoAgent, None)?;
    assert!(report.skills.is_empty());
    assert_eq!(report.unresolved(), 1);
    assert_eq!(fixture.snapshot()?, before);

    // Written after `check` planned the first acceptance: the directory wins.
    let plan = update::check(&collection, &fixture.cache()?, &skills(&["trimmed"])?)?;
    assert_eq!(statuses(&plan), [("trimmed", Status::DeterministicOnly)]);
    fs::create_dir_all(fixture.skill("trimmed"))?;
    fs::write(fixture.skill("trimmed").join("SKILL.md"), mine)?;
    let before = fixture.snapshot()?;
    let (report, _) = fixture.apply(&collection, plan, "y\n", &mut NoAgent, None)?;
    assert!(
        matches!(
            report.skills.as_slice(),
            [(_, Outcome::Failed(UpdateError::Changed { .. }))]
        ),
        "{:?}",
        report.skills
    );
    assert_eq!(fixture.snapshot()?, before);
    fixture.assert_no_leftovers()?;
    Ok(())
}

#[test]
fn an_upstream_change_the_frontmatter_rules_remove_is_a_no_op() -> TestResult {
    let fixture = Fixture::new()?;
    // `trimmed` and `voiced` remove `icon` (D1); nothing else changes.
    fixture.write_upstream(
        "skills/alpha/SKILL.md",
        &ALPHA_SKILL_MD.replace("icon: flame", "icon: fire"),
    )?;
    let head = fixture.commit("change icon")?;
    let before = fixture.snapshot()?;
    let collection = fixture.load()?;
    let plan = update::check(&collection, &fixture.cache()?, &Selection::default())?;
    assert_eq!(
        statuses(&plan),
        [
            ("alpha", Status::DeterministicOnly),
            ("paired", Status::NeedsAgent),
            ("trimmed", Status::NoOp),
            ("voiced", Status::NoOp),
        ]
    );
    let plan = update::check(
        &collection,
        &fixture.cache()?,
        &skills(&["trimmed", "voiced"])?,
    )?;
    let (report, _) = fixture.apply(&collection, plan, "y\n", &mut NoAgent, None)?;
    assert_eq!(
        outcomes(&report),
        [("trimmed", "Bumped"), ("voiced", "Bumped")]
    );
    let after = fixture.snapshot()?;
    for (path, contents) in &before {
        if path.starts_with("skills") {
            assert_eq!(after.get(path), Some(contents), "{}", path.display());
        }
    }
    for skill in ["trimmed", "voiced"] {
        assert_eq!(fixture.pinned(skill)?, [("-".to_owned(), head.clone())]);
    }
    Ok(())
}

#[test]
fn accepted_manual_edits_of_a_deterministic_skill_are_carried_over_by_an_agent() -> TestResult {
    let fixture = Fixture::new()?;
    fs::write(fixture.skill("trimmed").join("README.md"), "Mine.\n")?;
    let report = materialize::materialize(
        &fixture.load()?,
        &fixture.cache()?,
        &materialize::Options {
            accept: vec![name("trimmed")?],
            reset: Vec::new(),
        },
    )?;
    assert_eq!(report.pending(), 0);
    let head = fixture.change_alpha()?;
    let plan = fixture.check(&skills(&["trimmed"])?)?;
    let trimmed = planned(&plan, "trimmed")?;
    assert_eq!(trimmed.status(), Status::NeedsAgent);
    assert!(
        trimmed
            .detail()
            .ends_with("; accepted manual edits must be carried over"),
        "{}",
        trimmed.detail()
    );
    let (report, printed) = fixture.update(skills(&["trimmed"])?, "a\n")?;
    assert_eq!(outcomes(&report), [("trimmed", "Accepted")], "{printed}");
    assert_eq!(
        fs::read_to_string(fixture.skill("trimmed").join("README.md"))?,
        "Mine.\n"
    );
    assert!(fixture.read_skill("trimmed")?.contains("two questions"));
    assert_eq!(fixture.pinned("trimmed")?, [("-".to_owned(), head)]);
    Ok(())
}

#[test]
fn a_source_that_cannot_be_fetched_fails_every_skill_of_it() -> TestResult {
    let fixture = Fixture::new()?;
    let manifest = fixture.collection().join("manifest.toml");
    let url = format!("file://{}", fixture.upstream().display());
    let missing = format!("file://{}", fixture.dir.path().join("missing").display());
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)?.replace(&url, &missing),
    )?;
    let before = fixture.snapshot()?;
    let collection = fixture.load()?;
    let plan = update::check(&collection, &fixture.cache()?, &Selection::default())?;
    assert!(
        statuses(&plan)
            .iter()
            .all(|(_, status)| *status == Status::Failed),
        "{:?}",
        statuses(&plan)
    );
    assert!(
        planned(&plan, "alpha")?
            .notes()
            .iter()
            .any(|note| note.starts_with("cannot fetch Source `upstream`")),
        "{:?}",
        planned(&plan, "alpha")?.notes()
    );
    assert_eq!(plan.pending(), 4);
    fixture
        .command()
        .arg("check")
        .assert()
        .code(FAILURE)
        .stdout(predicate::str::contains("failed"));
    let (report, _) = fixture.apply(&collection, plan, "", &mut NoAgent, None)?;
    assert!(report.skills.is_empty());
    assert_eq!(report.unresolved(), 4);
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}

#[test]
fn an_invalid_edit_keeps_the_previous_proposal() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.change_alpha()?;
    let collection = fixture.load()?;
    let plan = update::check(&collection, &fixture.cache()?, &skills(&["voiced"])?)?;
    let mut agent = fixture.mock_agent();
    // The editor replaces `SKILL.md` with one that has no frontmatter.
    let editor = Editor::new(
        "sh",
        ["-c", "printf 'No frontmatter.\\n' > \"$1\"", "editor"],
    );
    let (report, printed) =
        fixture.apply(&collection, plan, "e\nabort\na\n", &mut agent, Some(editor))?;
    assert_eq!(outcomes(&report), [("voiced", "Accepted")], "{printed}");
    assert!(
        printed.contains("The proposed Skill was rejected"),
        "{printed}"
    );
    assert!(
        printed.contains("the previous proposal is kept"),
        "{printed}"
    );
    let voiced = fixture.read_skill("voiced")?;
    assert!(
        voiced.starts_with("---\nname: alpha\n") && voiced.ends_with("Agent line.\n"),
        "{voiced}"
    );
    fixture.assert_no_leftovers()?;
    Ok(())
}

impl Fixture {
    /// Replaces `from` with `to` in `manifest.toml`; `from` must occur once.
    fn edit_manifest(&self, from: &str, to: &str) -> TestResult {
        let manifest = self.collection().join("manifest.toml");
        let declared = fs::read_to_string(&manifest)?;
        assert_eq!(declared.matches(from).count(), 1, "{from}");
        fs::write(&manifest, declared.replacen(from, to, 1))?;
        Ok(())
    }

    /// Adds the upstream Skill `gamma` as a third input of `paired`, and
    /// returns the new Revision.
    fn add_gamma(&self) -> Result<String, Box<dyn Error>> {
        self.write_upstream(
            "skills/gamma/SKILL.md",
            "---\nname: gamma\ndescription: Gamma.\n---\n# Gamma\n\nBe kind.\n",
        )?;
        let head = self.commit("add gamma")?;
        self.edit_manifest(
            "upstream_path = \"skills/beta\"\n",
            "upstream_path = \"skills/beta\"\n\n[skills.paired.inputs.gamma]\nsource = \"upstream\"\nupstream_path = \"skills/gamma\"\n",
        )?;
        Ok(head)
    }

    /// The section of `ATTRIBUTION.md` for Skill `name`.
    fn attribution(&self, name: &str) -> Result<String, Box<dyn Error>> {
        let text = fs::read_to_string(self.collection().join("ATTRIBUTION.md"))?;
        let heading = format!("\n## `{name}`\n");
        let start = text
            .find(&heading)
            .ok_or_else(|| format!("no section for `{name}`:\n{text}"))?
            + heading.len();
        let section = &text[start..];
        let end = section.find("\n## ").unwrap_or(section.len());
        Ok(section[..end].to_owned())
    }
}

#[test]
fn a_changed_written_intent_needs_an_agent_without_an_upstream_change() -> TestResult {
    let fixture = Fixture::new()?;
    let runs = fixture.runs()?;
    let pinned = (fixture.pinned("paired")?, fixture.pinned("voiced")?);
    fs::write(
        fixture.collection().join("intents/voiced.md"),
        "Answer in the user's voice, in one paragraph.\n",
    )?;
    fs::write(
        fixture.collection().join("intents/paired.md"),
        "Combine alpha and beta, beta first.\n",
    )?;
    let plan = fixture.check(&Selection::default())?;
    assert_eq!(
        statuses(&plan),
        [
            ("alpha", Status::Unchanged),
            ("paired", Status::NeedsAgent),
            ("trimmed", Status::Unchanged),
            ("voiced", Status::NeedsAgent),
        ]
    );
    let detail = planned(&plan, "voiced")?.detail();
    assert!(detail.ends_with("; the written intent changed"), "{detail}");
    assert_eq!(
        planned(&plan, "paired")?.detail(),
        "the written intent changed"
    );

    let (report, printed) = fixture.update(skills(&["paired", "voiced"])?, "a\na\n")?;
    assert_eq!(
        outcomes(&report),
        [("paired", "Accepted"), ("voiced", "Accepted")],
        "{printed}"
    );
    assert_eq!(fixture.runs()?, runs + 2);
    assert!(
        fixture
            .recorded(&format!("brief-{}", runs + 1))?
            .contains("beta first")
    );
    assert!(
        fixture
            .recorded(&format!("brief-{}", runs + 2))?
            .contains("in one paragraph")
    );
    // No upstream change: the pinned Revisions stay as they were.
    assert_eq!(
        (fixture.pinned("paired")?, fixture.pinned("voiced")?),
        pinned
    );
    // The new intent is recorded as applied: nothing is left to do.
    assert_eq!(
        statuses(&fixture.check(&skills(&["paired", "voiced"])?)?),
        [("paired", Status::Unchanged), ("voiced", Status::Unchanged)]
    );
    fixture.assert_no_leftovers()?;
    Ok(())
}

#[test]
fn changed_frontmatter_rules_of_a_composition_need_an_agent() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.edit_manifest(
        "frontmatter = { set = { name = \"paired\" } }",
        "frontmatter = { set = { name = \"paired\", description = \"Both.\" } }",
    )?;
    let plan = fixture.check(&skills(&["paired"])?)?;
    assert_eq!(statuses(&plan), [("paired", Status::NeedsAgent)]);
    assert_eq!(
        planned(&plan, "paired")?.detail(),
        "the frontmatter rules (D1) changed"
    );
    let (report, printed) = fixture.update(skills(&["paired"])?, "a\n")?;
    assert_eq!(outcomes(&report), [("paired", "Accepted")], "{printed}");
    assert!(
        fixture
            .read_skill("paired")?
            .starts_with("---\nname: paired\ndescription: Both.\n---\n"),
        "{}",
        fixture.read_skill("paired")?
    );
    assert_eq!(
        statuses(&fixture.check(&skills(&["paired"])?)?),
        [("paired", Status::Unchanged)]
    );
    Ok(())
}

#[test]
fn an_input_added_to_a_composition_needs_an_agent_and_is_attributed() -> TestResult {
    let fixture = Fixture::new()?;
    let runs = fixture.runs()?;
    let head = fixture.add_gamma()?;
    let plan = fixture.check(&skills(&["paired"])?)?;
    assert_eq!(statuses(&plan), [("paired", Status::NeedsAgent)]);
    assert_eq!(planned(&plan, "paired")?.detail(), "`gamma` added");

    let (report, printed) = fixture.update(skills(&["paired"])?, "a\n")?;
    assert_eq!(outcomes(&report), [("paired", "Accepted")], "{printed}");
    let brief = fixture.recorded(&format!("brief-{}", runs + 1))?;
    assert!(brief.contains("inputs/gamma/"), "{brief}");
    let paired = fixture.read_skill("paired")?;
    assert!(
        paired.contains("Ask one question")
            && paired.contains("Be brief.")
            && paired.contains("Be kind."),
        "{paired}"
    );
    assert_eq!(
        fixture.pinned("paired")?,
        [
            ("alpha".to_owned(), head.clone()),
            ("beta".to_owned(), head.clone()),
            ("gamma".to_owned(), head)
        ]
    );
    let attribution = fixture.attribution("paired")?;
    assert!(
        attribution.contains("Composition of 3 upstream Skills."),
        "{attribution}"
    );
    for input in ["alpha", "beta", "gamma"] {
        assert!(
            attribution.contains(&format!("- Input `{input}`: `skills/{input}`")),
            "{attribution}"
        );
    }
    assert_eq!(
        statuses(&fixture.check(&skills(&["paired"])?)?),
        [("paired", Status::Unchanged)]
    );
    fixture.assert_no_leftovers()?;
    Ok(())
}

#[test]
fn an_input_removed_from_a_composition_needs_an_agent_and_loses_its_attribution() -> TestResult {
    let fixture = Fixture::new()?;
    // A Composition keeps at least two inputs: `gamma` replaces `beta`.
    let head = fixture.add_gamma()?;
    let (report, printed) = fixture.update(skills(&["paired"])?, "a\n")?;
    assert_eq!(outcomes(&report), [("paired", "Accepted")], "{printed}");
    let runs = fixture.runs()?;
    fixture.edit_manifest(
        "\n[skills.paired.inputs.beta]\nsource = \"upstream\"\nupstream_path = \"skills/beta\"\n",
        "",
    )?;
    let plan = fixture.check(&skills(&["paired"])?)?;
    assert_eq!(statuses(&plan), [("paired", Status::NeedsAgent)]);
    assert_eq!(planned(&plan, "paired")?.detail(), "`beta` removed");

    let (report, printed) = fixture.update(skills(&["paired"])?, "a\n")?;
    assert_eq!(outcomes(&report), [("paired", "Accepted")], "{printed}");
    // The agent is shown what the removed input contributed.
    let run = runs + 1;
    assert_eq!(fixture.recorded(&format!("diffs-{run}"))?, "beta.diff\n");
    let brief = fixture.recorded(&format!("brief-{run}"))?;
    assert!(brief.contains("`beta`"), "{brief}");
    let paired = fixture.read_skill("paired")?;
    assert!(
        paired.contains("Ask one question")
            && paired.contains("Be kind.")
            && !paired.contains("Be brief."),
        "{paired}"
    );
    assert_eq!(
        fixture.pinned("paired")?,
        [
            ("alpha".to_owned(), head.clone()),
            ("gamma".to_owned(), head)
        ]
    );
    let attribution = fixture.attribution("paired")?;
    assert!(
        attribution.contains("Composition of 2 upstream Skills."),
        "{attribution}"
    );
    for input in ["alpha", "gamma"] {
        assert!(
            attribution.contains(&format!("- Input `{input}`: `skills/{input}`")),
            "{attribution}"
        );
    }
    assert!(!attribution.contains("beta"), "{attribution}");
    assert_eq!(
        statuses(&fixture.check(&skills(&["paired"])?)?),
        [("paired", Status::Unchanged)]
    );
    fixture.assert_no_leftovers()?;
    Ok(())
}

impl Fixture {
    /// Directory of the programs the binary finds first on `PATH`.
    fn bin(&self) -> PathBuf {
        self.dir.path().join("bin")
    }

    /// Writes the executable `bin/<name>`.
    fn write_program(&self, name: &str, script: &str) -> TestResult {
        fs::create_dir_all(self.bin())?;
        let path = self.bin().join(name);
        fs::write(&path, script)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    /// Runs `skill-curator update --agent pi` on `voiced`, with `bin/` first
    /// on `PATH` and `bin/editor` as `VISUAL`, answering with `answers`. The
    /// binary leads a process group of its own, as a shell runs a command
    /// in the foreground, so that a program it starts can send Ctrl-C to
    /// the whole group, as the terminal does, without reaching the tests.
    fn update_in_own_process_group(&self, answers: &str) -> Result<Output, Box<dyn Error>> {
        use std::io::Write as _;
        use std::os::unix::process::CommandExt as _;

        let mut path = OsString::from(self.bin());
        if let Some(inherited) = std::env::var_os("PATH") {
            path.push(":");
            path.push(inherited);
        }
        let mut child = Command::new(assert_cmd::cargo::cargo_bin!("skill-curator"))
            .env_clear()
            .env("PATH", path)
            .env("VISUAL", self.bin().join("editor"))
            .envs(self.env())
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .current_dir(self.collection())
            .args(["update", "--agent", "pi", "--skill", "voiced"])
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("no stdin")?
            .write_all(answers.as_bytes())?;
        let id = child.id();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let _ = sender.send(child.wait_with_output());
        });
        match receiver.recv_timeout(Duration::from_secs(60)) {
            Ok(output) => Ok(output?),
            Err(_) => {
                Command::new("kill")
                    .args(["-KILL", &format!("-{id}")])
                    .status()?;
                Err("update did not finish".into())
            }
        }
    }

    /// Staging directories of the binary's rewrites still present.
    fn binary_staging_leftovers(&self) -> Result<usize, Box<dyn Error>> {
        let root = self.cache_home().join("skill-curator").join("rewrite");
        if !root.exists() {
            return Ok(0);
        }
        Ok(fs::read_dir(root)?.count())
    }
}

/// Sends Ctrl-C to the whole process group, as the terminal does when the
/// user types it, and records it in `RECORD/<name>` when the program
/// handles it without exiting.
fn ctrl_c_to_the_group(name: &str, handled: bool) -> String {
    let trap = if handled {
        format!("trap 'echo handled >> \"RECORD/{name}\"' INT\n")
    } else {
        String::new()
    };
    // The pause lets `skill-curator` receive the signal while the program
    // still runs.
    format!("{trap}kill -INT 0\nsleep 1\n")
}

#[test]
fn ctrl_c_typed_in_the_agent_or_the_editor_is_left_to_it() -> TestResult {
    let fixture = Fixture::new()?;
    let record = fixture.record().display().to_string();
    fixture.write_program(
        "pi",
        &AGENT_SCRIPT
            .replacen(
                "set -e\n",
                &format!("set -e\n{}", ctrl_c_to_the_group("agent", true)),
                1,
            )
            .replace("RECORD", &record),
    )?;
    fixture.write_program(
        "editor",
        &format!(
            "#!/bin/sh\n{}printf 'Edited by hand.\\n' >> \"$1\"\n",
            ctrl_c_to_the_group("editor", true).replace("RECORD", &record)
        ),
    )?;
    let head = fixture.change_alpha()?;
    let output = fixture.update_in_own_process_group("e\na\n")?;
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{:?}\n{printed}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    // Both programs got Ctrl-C, kept running, and the review went on.
    assert_eq!(fixture.recorded("agent")?, "handled\n");
    assert_eq!(fixture.recorded("editor")?, "handled\n");
    assert!(
        printed.contains("Editing the proposed Skill `voiced`"),
        "{printed}"
    );
    assert!(printed.contains("voiced: accepted"), "{printed}");
    assert!(
        fixture
            .read_skill("voiced")?
            .ends_with("Agent line.\nEdited by hand.\n")
    );
    assert_eq!(fixture.pinned("voiced")?, [("-".to_owned(), head)]);
    assert_eq!(fixture.binary_staging_leftovers()?, 0);
    Ok(())
}

#[test]
fn ctrl_c_that_ends_the_agent_ends_update_without_changing_the_skill() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.write_program(
        "pi",
        &format!("#!/bin/sh\n{}", ctrl_c_to_the_group("agent", false)),
    )?;
    fixture.change_alpha()?;
    let before = fixture.snapshot()?;
    let output = fixture.update_in_own_process_group("a\n")?;
    assert_eq!(
        output.status.code(),
        Some(update::INTERRUPTED),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(fixture.snapshot()?, before);
    Ok(())
}
