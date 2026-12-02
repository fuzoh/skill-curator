//! `skill-curator status` on Collections that need no Source: local Skills,
//! hand-written `lock.toml` entries, and Destinations it cannot compare.
//! The home, configuration, state, and cache directories are temporary;
//! every run checks that `status` wrote nothing.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use assert_cmd::assert::Assert;
use assert_cmd::cargo::cargo_bin_cmd;
use predicates::prelude::*;
use skill_curator::collection::Collection;
use skill_curator::collection::lock::{Lock, LockedSkill, Provenance, Revision};
use skill_curator::safety::{Name, RelativePath};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// Every file and directory below a root, with the contents of files.
type Snapshot = BTreeMap<PathBuf, Option<Vec<u8>>>;

/// Exit code for failures, including items left needing attention.
const FAILURE: i32 = 1;

const MANIFEST: &str = r#"[skills.notes]
mode = "local"

[destinations.claude]
harness = "claude-code"
"#;

const NOTES: &str = "---\nname: notes\ndescription: Notes.\n---\n# Notes\n";

/// A digest no Skill directory hashes to.
const OTHER_DIGEST: &str =
    "sha256:0000000000000000000000000000000000000000000000000000000000000000";

/// A Revision no Source holds.
const REVISION: &str = "1111111111111111111111111111111111111111";

struct Fixture {
    dir: TempDir,
}

impl Fixture {
    /// A Collection with the local Skill `notes`, not recorded yet.
    fn new() -> Result<Self, Box<dyn Error>> {
        let fixture = Self {
            dir: TempDir::new()?,
        };
        fs::create_dir(fixture.home())?;
        fixture.write_collection("collection", "manifest.toml", MANIFEST)?;
        fixture.write_collection("collection", "skills/notes/SKILL.md", NOTES)?;
        Ok(fixture)
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn collection(&self) -> PathBuf {
        self.dir.path().join("collection")
    }

    fn write_collection(&self, collection: &str, relative: &str, contents: &str) -> TestResult {
        let path = self.dir.path().join(collection).join(relative);
        fs::create_dir_all(path.parent().ok_or("no parent")?)?;
        fs::write(path, contents)?;
        Ok(())
    }

    /// Runs the binary in `collection` with the isolated environment.
    fn run_in(&self, collection: &str, args: &[&str]) -> Assert {
        let mut command = cargo_bin_cmd!("skill-curator");
        command.env_clear();
        if let Some(path) = std::env::var_os("PATH") {
            command.env("PATH", path);
        }
        command
            .current_dir(self.dir.path().join(collection))
            .env("HOME", self.home())
            .env("XDG_CONFIG_HOME", self.dir.path().join("config"))
            .env("XDG_STATE_HOME", self.dir.path().join("state"))
            .env("XDG_CACHE_HOME", self.dir.path().join("cache"))
            .args(args)
            .assert()
    }

    fn run(&self, args: &[&str]) -> Assert {
        self.run_in("collection", args)
    }

    /// Runs `status` in `collection`, checking that it writes nothing, and
    /// returns its exit code and output.
    fn status_in(&self, collection: &str) -> Result<(Option<i32>, String), Box<dyn Error>> {
        let before = snapshot(self.dir.path())?;
        let assert = self.run_in(collection, &["status"]);
        let output = assert.get_output();
        let out = String::from_utf8(output.stdout.clone())?;
        assert_eq!(snapshot(self.dir.path())?, before, "status wrote:\n{out}");
        Ok((output.status.code(), out))
    }

    fn status(&self) -> Result<(Option<i32>, String), Box<dyn Error>> {
        self.status_in("collection")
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

fn assert_line_with(text: &str, start: &str, parts: &[&str]) {
    assert!(
        text.lines()
            .any(|line| line.starts_with(start) && parts.iter().all(|part| line.contains(part))),
        "no line starting with `{start}` and containing {parts:?} in:\n{text}"
    );
}

#[test]
fn a_local_skill_edited_after_it_was_recorded_is_a_change_to_record() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.run(&["materialize"]).success();
    fixture.run(&["install"]).success();
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("\n  notes: clean\n"), "{out}");
    assert!(out.ends_with("Clean: the Collection matches lock.toml, no fetched update is pending, and the Destinations are up to date\n"), "{out}");

    fs::write(
        fixture.collection().join("skills/notes/SKILL.md"),
        format!("{NOTES}Edited.\n"),
    )?;
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert_line_with(
        &out,
        "  notes: edited since it was recorded in lock.toml",
        &["`skill-curator materialize`"],
    );
    // Not recorded yet, so not installed again yet either.
    assert!(
        out.ends_with("1 change to apply, 0 items needing attention\n"),
        "{out}"
    );
    Ok(())
}

#[test]
fn unrecorded_and_missing_skill_directories_need_attention() -> TestResult {
    let fixture = Fixture::new()?;
    let manifest = format!(
        "{MANIFEST}\n[sources.upstream]\nurl = \"file:///nonexistent/upstream.git\"\n\n\
         [skills.stray]\nmode = \"copy\"\nsource = \"upstream\"\nupstream_path = \"skills/stray\"\n\n\
         [skills.gone]\nmode = \"copy\"\nsource = \"upstream\"\nupstream_path = \"skills/gone\"\n"
    );
    fixture.write_collection("collection", "manifest.toml", &manifest)?;
    // `stray` has files but no accepted state; `gone` has an accepted state
    // but no files.
    fixture.write_collection("collection", "skills/stray/SKILL.md", "Stray.\n")?;
    fixture.write_collection(
        "collection",
        "lock.toml",
        &format!(
            "format = 1\n\n[skills.gone]\noutput_hash = \"{OTHER_DIGEST}\"\ninputs_hash = \"{OTHER_DIGEST}\"\n\n\
             [[skills.gone.provenance]]\nsource = \"upstream\"\nurl = \"file:///nonexistent/upstream.git\"\n\
             upstream_path = \"skills/gone\"\nrevision = \"{REVISION}\"\n"
        ),
    )?;
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(FAILURE), "{out}");
    assert_line_with(
        &out,
        "  stray: skills/stray/ exists but is not recorded in lock.toml",
        &[],
    );
    // No command records a missing directory as manual edits: `--accept`
    // would refuse it.
    assert_line_with(
        &out,
        "  gone: skills/gone/ cannot be used as it is (the directory is missing)",
        &["--reset gone"],
    );
    assert!(!out.contains("--accept gone"), "{out}");
    // Its inputs were never recorded with their rules either, so
    // `materialize` cannot replay them.
    assert_line_with(
        &out,
        "  gone: inputs changed since it was accepted, but lock.toml does not record which rules produced it",
        &["`skill-curator materialize --reset gone`"],
    );
    // The Source was never fetched on this machine; nothing is contacted.
    assert_line_with(
        &out,
        "  gone: `skills/gone` from Source `upstream` at Revision 111111111111: not fetched",
        &["`skill-curator check`"],
    );
    // `notes` to record; a Source not fetched yet is no change.
    assert!(
        out.ends_with("1 change to apply, 3 items needing attention\n"),
        "{out}"
    );
    assert!(!fixture.dir.path().join("cache").exists());
    Ok(())
}

#[test]
fn destinations_that_cannot_be_compared_need_attention() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.run(&["materialize"]).success();

    // An invalid machine.toml: the Collection is still reported.
    let machine = fixture.dir.path().join("config/skill-curator/machine.toml");
    fs::create_dir_all(machine.parent().ok_or("no parent")?)?;
    fs::write(&machine, "[destinations.unknown]\nenabled = true\n")?;
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(FAILURE), "{out}");
    assert!(out.contains("\n  notes: clean\n"), "{out}");
    assert_line_with(
        &out,
        "  cannot compare the Destinations: invalid ",
        &["machine.toml"],
    );
    assert_line_with(
        &out,
        "      - destinations.unknown: ",
        &["not declared in manifest.toml"],
    );
    // The Destinations of the Manifest may well be enabled: nothing is
    // summed up about Destinations that could not be resolved.
    assert!(!out.contains("no Destination is enabled"), "{out}");
    assert!(!out.contains("up to date in"), "{out}");
    fs::remove_file(&machine)?;

    // The install state belongs to another Collection.
    fixture.write_collection("other", "manifest.toml", MANIFEST)?;
    fixture.write_collection("other", "skills/notes/SKILL.md", NOTES)?;
    fixture.run_in("other", &["materialize"]).success();
    fixture.run_in("other", &["install"]).success();
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(FAILURE), "{out}");
    assert_line_with(
        &out,
        "  cannot compare the Destinations: the install state ",
        &["--switch-collection"],
    );
    assert!(!out.contains("up to date in"), "{out}");
    assert!(
        out.ends_with("0 changes to apply, 1 item needing attention\n"),
        "{out}"
    );
    let (code, out) = fixture.status_in("other")?;
    assert_eq!(code, Some(0), "{out}");
    Ok(())
}

#[test]
fn a_skill_directory_that_cannot_be_hashed_needs_attention() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.run(&["materialize"]).success();
    // A local Skill not recorded yet, and an accepted Copy Skill recorded
    // by hand.
    let manifest = format!(
        "{MANIFEST}\n[skills.fresh]\nmode = \"local\"\n\n[sources.upstream]\nurl = \"file:///nonexistent/upstream.git\"\n\n\
         [skills.copied]\nmode = \"copy\"\nsource = \"upstream\"\nupstream_path = \"skills/copied\"\n"
    );
    fixture.write_collection("collection", "manifest.toml", &manifest)?;
    fixture.write_collection("collection", "skills/fresh/SKILL.md", NOTES)?;
    fixture.write_collection("collection", "skills/copied/SKILL.md", NOTES)?;
    let lock = fs::read_to_string(fixture.collection().join("lock.toml"))?;
    fixture.write_collection(
        "collection",
        "lock.toml",
        &format!(
            "{lock}\n[skills.copied]\noutput_hash = \"{OTHER_DIGEST}\"\n\n\
             [[skills.copied.provenance]]\nsource = \"upstream\"\nurl = \"file:///nonexistent/upstream.git\"\n\
             upstream_path = \"skills/copied\"\nrevision = \"{REVISION}\"\n"
        ),
    )?;
    // A symbolic link in a recorded local Skill, in a local Skill not
    // recorded yet, and in an accepted Copy Skill.
    for skill in ["notes", "fresh", "copied"] {
        std::os::unix::fs::symlink(
            "SKILL.md",
            fixture.collection().join(format!("skills/{skill}/link.md")),
        )?;
    }
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(FAILURE), "{out}");
    for skill in ["notes", "fresh"] {
        assert_line_with(
            &out,
            &format!("  {skill}: skills/{skill}/ cannot be used as it is ("),
            &["link.md", "symbolic link", "repair it by hand"],
        );
    }
    assert_line_with(
        &out,
        "  copied: skills/copied/ cannot be used as it is (",
        &["link.md", "symbolic link", "--reset copied"],
    );
    // No command named here would refuse the directory again.
    assert!(!out.contains("--accept"), "{out}");
    assert!(
        !out.contains("`skill-curator materialize` to record"),
        "{out}"
    );
    // The hand-written entry of `copied` records no inputs either.
    assert_line_with(
        &out,
        "  copied: inputs changed since it was accepted, but lock.toml does not record which rules produced it",
        &[],
    );
    assert!(
        out.ends_with("0 changes to apply, 4 items needing attention\n"),
        "{out}"
    );
    // `materialize` indeed refuses the local Skills.
    let assert = fixture.run(&["materialize"]).failure();
    let stdout = String::from_utf8(assert.get_output().stdout.clone())?;
    for skill in ["notes", "fresh"] {
        assert_line_with(&stdout, &format!("{skill}: "), &["symbolic link"]);
    }
    Ok(())
}

#[test]
fn a_skill_turned_local_is_a_change_to_record() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.run(&["materialize"]).success();
    fixture.run(&["install"]).success();
    // `notes` was a Copy Skill before the user took it over: `lock.toml`
    // still holds its upstream inputs and provenance.
    let lock = fs::read_to_string(fixture.collection().join("lock.toml"))?;
    fixture.write_collection(
        "collection",
        "lock.toml",
        &format!(
            "{lock}inputs_hash = \"{OTHER_DIGEST}\"\n\n\
             [[skills.notes.provenance]]\nsource = \"upstream\"\nurl = \"file:///nonexistent/upstream.git\"\n\
             upstream_path = \"skills/notes\"\nrevision = \"{REVISION}\"\n"
        ),
    )?;
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert_line_with(
        &out,
        "  notes: turned local, but lock.toml still records its upstream provenance",
        &["`skill-curator materialize`"],
    );
    assert!(!out.contains("notes: clean"), "{out}");
    // A local Skill lists no pinned upstream Skill.
    assert!(
        out.contains("\n  no upstream Skill is pinned in lock.toml\n"),
        "{out}"
    );
    assert!(
        out.ends_with("1 change to apply, 0 items needing attention\n"),
        "{out}"
    );

    // The named command records it, and the Collection is clean again.
    fixture.run(&["materialize"]).success();
    let lock = fs::read_to_string(fixture.collection().join("lock.toml"))?;
    assert!(!lock.contains("provenance"), "{lock}");
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("\n  notes: clean\n"), "{out}");
    Ok(())
}

#[test]
fn a_lock_entry_of_a_skill_no_longer_declared_is_a_change_to_prune() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.run(&["materialize"]).success();
    fixture.run(&["install"]).success();
    // `old` was a Copy Skill, since removed from the Manifest; renaming a
    // Skill leaves the same entry behind.
    let lock = fs::read_to_string(fixture.collection().join("lock.toml"))?;
    fixture.write_collection(
        "collection",
        "lock.toml",
        &format!(
            "{lock}\n[skills.old]\noutput_hash = \"{OTHER_DIGEST}\"\ninputs_hash = \"{OTHER_DIGEST}\"\n\n\
             [[skills.old.provenance]]\nsource = \"upstream\"\nurl = \"file:///nonexistent/upstream.git\"\n\
             upstream_path = \"skills/old\"\nrevision = \"{REVISION}\"\n"
        ),
    )?;
    fixture.write_collection("collection", "ATTRIBUTION.md", "skills/old\n")?;
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert!(out.contains("\n  notes: clean\n"), "{out}");
    assert_line_with(
        &out,
        "  old: recorded in lock.toml but no longer declared in manifest.toml",
        &["`skill-curator materialize`"],
    );
    // An undeclared Skill lists no pinned upstream Skill.
    assert!(
        out.contains("\n  no upstream Skill is pinned in lock.toml\n"),
        "{out}"
    );
    assert!(
        out.ends_with("1 change to apply, 0 items needing attention\n"),
        "{out}"
    );

    // The named command prunes the entry and regenerates ATTRIBUTION.md.
    fixture
        .run(&["materialize"])
        .success()
        .stdout(predicate::str::contains(
            "old: no longer declared in manifest.toml; removed its entry from lock.toml",
        ));
    let pruned = fs::read_to_string(fixture.collection().join("lock.toml"))?;
    assert!(!pruned.contains("old"), "{pruned}");
    assert!(pruned.contains("[skills.notes]"), "{pruned}");
    let attribution = fs::read_to_string(fixture.collection().join("ATTRIBUTION.md"))?;
    assert!(!attribution.contains("skills/old"), "{attribution}");
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert!(out.ends_with("Clean: the Collection matches lock.toml, no fetched update is pending, and the Destinations are up to date\n"), "{out}");
    Ok(())
}

#[test]
fn a_renamed_local_skill_leaves_no_entry_behind() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.run(&["materialize"]).success();
    fs::rename(
        fixture.collection().join("skills/notes"),
        fixture.collection().join("skills/memo"),
    )?;
    fixture.write_collection(
        "collection",
        "manifest.toml",
        &MANIFEST.replace("[skills.notes]", "[skills.memo]"),
    )?;
    fixture
        .run(&["materialize"])
        .success()
        .stdout(predicate::str::contains("memo: recorded the local Skill"))
        .stdout(predicate::str::contains(
            "notes: no longer declared in manifest.toml",
        ));
    let lock = fs::read_to_string(fixture.collection().join("lock.toml"))?;
    assert!(lock.contains("[skills.memo]"), "{lock}");
    assert!(!lock.contains("notes"), "{lock}");
    // Nothing recorded provenance, so no ATTRIBUTION.md is written.
    assert!(!fixture.collection().join("ATTRIBUTION.md").exists());
    // A second run has nothing left to prune.
    fixture
        .run(&["materialize"])
        .success()
        .stdout(predicate::str::contains("notes").not());
    Ok(())
}

#[test]
fn changed_file_rules_of_an_agent_assisted_skill_need_update() -> TestResult {
    let fixture = Fixture::new()?;
    let manifest = |exclude: &str| {
        format!(
            "{MANIFEST}\n[sources.upstream]\nurl = \"file:///nonexistent/upstream.git\"\n\n\
             [skills.tuned]\nmode = \"adapt\"\nsource = \"upstream\"\nupstream_path = \"skills/tuned\"\n\
             intent = \"intents/tuned.md\"\nfiles = {{ exclude = [\"{exclude}\"] }}\n"
        )
    };
    fixture.write_collection("collection", "manifest.toml", &manifest("evals"))?;
    fixture.write_collection("collection", "skills/tuned/SKILL.md", NOTES)?;
    fixture.write_collection("collection", "intents/tuned.md", "Shorter.\n")?;

    // `tuned` accepted with its current rules after an agent rewrite.
    let collection = Collection::load(&fixture.collection())?;
    let tuned = Name::new("tuned")?;
    let mut lock = collection.lock().clone();
    lock.skills.insert(
        tuned.clone(),
        LockedSkill {
            output_hash: collection.output_digest(&tuned)?,
            inputs_hash: collection.inputs_digest(&tuned)?,
            provenance: vec![Provenance {
                input: None,
                source: Name::new("upstream")?,
                url: "file:///nonexistent/upstream.git".to_owned(),
                upstream_path: RelativePath::new("skills/tuned")?,
                revision: Revision::new(REVISION)?,
                licenses: Vec::new(),
            }],
            applied: collection.applied_inputs(&tuned)?,
        },
    );
    Lock::write(&lock, &fixture.collection())?;
    let (_, out) = fixture.status()?;
    assert!(out.contains("\n  tuned: clean\n"), "{out}");

    // New D2 rules may keep files the agent rewrite has not seen, which
    // `materialize` leaves to `update`.
    fixture.write_collection("collection", "manifest.toml", &manifest("tests"))?;
    let (code, out) = fixture.status()?;
    assert_eq!(code, Some(0), "{out}");
    assert_line_with(
        &out,
        "  tuned: inputs changed since it was accepted: the file rules (D2) of an agent-assisted Skill",
        &["run `skill-curator update` to apply them"],
    );
    Ok(())
}
