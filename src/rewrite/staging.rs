//! The temporary staging directory of one rewrite: the brief, read-only
//! reference views, and the writable `output/` directory.

use std::ffi::OsStr;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::brief::{self, Membership, Prefill, UpstreamChange};
use super::{InputRevisions, Inputs, Job, Proposal, RewriteError, output};
use crate::adaptation::SkillTree;
use crate::collection::manifest::FrontmatterRules;
use crate::diff::TreeDiff;
use crate::safety::{HomeDir, Name};
use crate::source::SourceCache;

/// Instructions for the agent.
pub const BRIEF_FILE: &str = "BRIEF.md";
/// `det(R_old)` of an Adaptation.
pub const BASE_DIR: &str = "base";
/// `det(R_new)` of an Adaptation.
pub const UPSTREAM_DIR: &str = "upstream";
/// `accepted_local`.
pub const CURRENT_DIR: &str = "current";
/// Post-D2 views of the Composition inputs at the new Revision.
pub const INPUTS_DIR: &str = "inputs";
/// `R_old -> R_new` diffs.
pub const DIFFS_DIR: &str = "diffs";
/// The writable directory receiving the proposed Skill.
pub const OUTPUT_DIR: &str = "output";

/// Prefix of staging directories.
const STAGING_PREFIX: &str = "skill-curator-rewrite-";
/// Directory of the staging directories, in skill-curator's cache
/// directory.
const STAGING_ROOT_NAME: &str = "rewrite";
/// Mode of a staging root created by [`Staging::create`]: private to the
/// user.
const STAGING_ROOT_MODE: u32 = 0o700;
/// Label of the old Revision of a Composition input in its diff.
const OLD_LABEL: &str = "old";
/// Label of the new Revision of a Composition input in its diff.
const NEW_LABEL: &str = "new";
/// Name of the diff of an Adaptation's upstream Skill, in `diffs/`.
const UPSTREAM_DIFF: &str = "upstream";
/// Mode of read-only files and directories that can be traversed or run.
const READ_ONLY_EXEC_MODE: u32 = 0o555;
/// Mode of read-only files.
const READ_ONLY_MODE: u32 = 0o444;
/// Mode given back to directories before removal.
const WRITABLE_DIR_MODE: u32 = 0o755;

/// A prepared staging directory, removed when dropped.
#[derive(Debug)]
pub struct Staging {
    dir: TempDir,
    skill: Name,
    current: Option<SkillTree>,
    frontmatter: Vec<FrontmatterRules>,
}

impl Staging {
    /// The default directory of staging directories: `rewrite/` in
    /// skill-curator's cache directory (see [`SourceCache::default_root`]).
    ///
    /// Agents load instruction files (`AGENTS.md`, `CLAUDE.md`) from their
    /// working directory and from every directory above it. A staging
    /// directory in the system temporary directory would let anyone who can
    /// write there, such as another user of a shared machine in `/tmp`,
    /// direct the agent. The cache directory and its parents belong to the
    /// user or to the system.
    #[must_use]
    pub fn default_root(xdg_cache_home: Option<&OsStr>, home: &HomeDir) -> PathBuf {
        SourceCache::default_root(xdg_cache_home, home).join(STAGING_ROOT_NAME)
    }

    /// Prepares a new staging directory for `job` in `root`, usually
    /// [`Staging::default_root`]: writes `BRIEF.md` and the reference
    /// views, makes them read-only, and pre-populates `output/` with
    /// `accepted_local`, else with `det(R_new)` for an Adaptation, else
    /// leaves it empty.
    ///
    /// `root` and its missing parents are created private to the user
    /// (`0700`). The agent reads instruction files from `root` and every
    /// directory above it, so none of them may be writable by other users.
    ///
    /// # Errors
    ///
    /// Returns [`RewriteError::Staging`] or [`RewriteError::View`] when a
    /// file or directory cannot be written.
    pub fn create(job: Job, root: &Path) -> Result<Self, RewriteError> {
        let staging = Self::empty(&job, root)?;
        staging.populate(&job)?;
        Ok(staging)
    }

    /// Prepares a new staging directory in `root` holding only `output/`,
    /// pre-populated with `proposal`, so the user can edit a proposed Skill
    /// of `job` by hand. [`Staging::collect`] then validates and diffs it
    /// against the `accepted_local` of `job`, with the D1 rules of `job`.
    ///
    /// # Errors
    ///
    /// Returns [`RewriteError::Staging`] or [`RewriteError::View`] when a
    /// file or directory cannot be written.
    pub fn for_edit(job: &Job, proposal: &SkillTree, root: &Path) -> Result<Self, RewriteError> {
        let staging = Self::empty(job, root)?;
        proposal.write_new(&staging.output_dir())?;
        Ok(staging)
    }

    /// A new, empty staging directory for `job` in `root`, created private
    /// to the user with its missing parents.
    fn empty(job: &Job, root: &Path) -> Result<Self, RewriteError> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(STAGING_ROOT_MODE)
            .create(root)
            .map_err(staging_error(root))?;
        let dir = tempfile::Builder::new()
            .prefix(STAGING_PREFIX)
            .tempdir_in(root)
            .map_err(staging_error(root))?;
        Ok(Self {
            dir,
            skill: job.skill.clone(),
            current: job.current.clone(),
            frontmatter: job.frontmatter.clone(),
        })
    }

    fn populate(&self, job: &Job) -> Result<(), RewriteError> {
        let root = self.path();
        let mut sealed = Vec::new();
        let mut changes = Vec::new();
        match &job.inputs {
            Inputs::Adaptation { base, upstream } => {
                upstream.write_new(&root.join(UPSTREAM_DIR))?;
                sealed.push(root.join(UPSTREAM_DIR));
                if let Some(base) = base {
                    base.write_new(&root.join(BASE_DIR))?;
                    sealed.push(root.join(BASE_DIR));
                }
                changes.push(UpstreamChange {
                    input: None,
                    membership: Membership::Retained,
                    diff: base
                        .as_ref()
                        .map(|base| TreeDiff::new(base, upstream, BASE_DIR, UPSTREAM_DIR)),
                });
            }
            Inputs::Composition(inputs) => {
                let inputs_dir = root.join(INPUTS_DIR);
                fs::create_dir(&inputs_dir).map_err(staging_error(&inputs_dir))?;
                sealed.push(inputs_dir.clone());
                for (name, revisions) in inputs {
                    let (membership, diff) = match revisions {
                        InputRevisions::Retained { old, new } => {
                            new.write_new(&inputs_dir.join(name.as_str()))?;
                            let diff = old
                                .as_ref()
                                .map(|old| TreeDiff::new(old, new, OLD_LABEL, NEW_LABEL));
                            (Membership::Retained, diff)
                        }
                        InputRevisions::Added { new } => {
                            new.write_new(&inputs_dir.join(name.as_str()))?;
                            (Membership::Added, None)
                        }
                        // A removed input has no view: its diff shows every
                        // file it had as removed.
                        InputRevisions::Removed { old } => {
                            let diff = old.as_ref().map(|old| {
                                TreeDiff::new(old, &SkillTree::default(), OLD_LABEL, NEW_LABEL)
                            });
                            (Membership::Removed, diff)
                        }
                    };
                    changes.push(UpstreamChange {
                        input: Some(name.clone()),
                        membership,
                        diff,
                    });
                }
            }
        }
        let diffs = changes
            .iter()
            .filter(|change| change.has_diff())
            .filter_map(|change| Some((diff_path(change.input.as_ref()), change.diff.as_ref()?)))
            .collect::<Vec<_>>();
        if !diffs.is_empty() {
            let diffs_dir = root.join(DIFFS_DIR);
            fs::create_dir(&diffs_dir).map_err(staging_error(&diffs_dir))?;
            for (path, diff) in diffs {
                write_file(&root.join(path), &diff.to_string())?;
            }
            sealed.push(diffs_dir);
        }
        if let Some(current) = &job.current {
            current.write_new(&root.join(CURRENT_DIR))?;
            sealed.push(root.join(CURRENT_DIR));
        }
        let output_dir = self.output_dir();
        let prefill = match (&job.current, &job.inputs) {
            (Some(current), _) => {
                current.write_new(&output_dir)?;
                Prefill::Current
            }
            (None, Inputs::Adaptation { upstream, .. }) => {
                upstream.write_new(&output_dir)?;
                Prefill::Upstream
            }
            (None, Inputs::Composition(_)) => {
                fs::create_dir(&output_dir).map_err(staging_error(&output_dir))?;
                Prefill::Empty
            }
        };
        let brief_path = root.join(BRIEF_FILE);
        write_file(&brief_path, &brief::render(job, &changes, prefill))?;
        sealed.push(brief_path);
        for path in &sealed {
            seal(path)?;
        }
        Ok(())
    }

    /// The staging directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// The writable directory receiving the proposed Skill.
    #[must_use]
    pub fn output_dir(&self) -> PathBuf {
        self.path().join(OUTPUT_DIR)
    }

    /// The Skill being rewritten.
    #[must_use]
    pub fn skill(&self) -> &Name {
        &self.skill
    }

    /// Validates the proposed Skill in `output/`, enforces the D1 rules
    /// again on its `SKILL.md`, and diffs it against `accepted_local`.
    ///
    /// # Errors
    ///
    /// Returns [`RewriteError::Output`] when `output/` is rejected (see
    /// [`OutputError`](super::OutputError)), or when the staging directory
    /// itself was replaced by a symbolic link or another kind of file.
    pub fn collect(&self) -> Result<Proposal, RewriteError> {
        if !is_real_dir(self.path()) {
            return Err(output::OutputError::StagingReplaced.into());
        }
        let (skill, frontmatter_enforced) =
            output::validate(&self.output_dir(), &self.frontmatter)?;
        let empty = SkillTree::default();
        let current = self.current.as_ref().unwrap_or(&empty);
        let diff = TreeDiff::new(current, &skill, CURRENT_DIR, OUTPUT_DIR);
        Ok(Proposal {
            skill,
            diff,
            frontmatter_enforced,
        })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // Removing entries needs write permission on their directory: the
        // read-only views, and anything the agent made read-only. A staging
        // directory replaced by a symbolic link is left alone: `TempDir`
        // then removes the link only.
        if is_real_dir(self.dir.path()) {
            make_writable(self.dir.path());
        }
    }
}

/// Whether `path` is a directory itself, not a symbolic link to one.
fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
}

/// Makes the real directory `dir` and every real directory below it
/// writable. Entries are inspected without following symbolic links, so
/// nothing outside `dir` is touched; `dir` itself must not be a link.
fn make_writable(dir: &Path) {
    if fs::set_permissions(dir, fs::Permissions::from_mode(WRITABLE_DIR_MODE)).is_err() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            make_writable(&entry.path());
        }
    }
}

/// Path of the diff of Composition input `input`, or of an Adaptation's
/// upstream Skill, relative to the staging directory.
pub(super) fn diff_path(input: Option<&Name>) -> String {
    let name = input.map_or(UPSTREAM_DIFF, Name::as_str);
    format!("{DIFFS_DIR}/{name}.diff")
}

fn staging_error(path: &Path) -> impl FnOnce(std::io::Error) -> RewriteError {
    let path = path.to_path_buf();
    move |source| RewriteError::Staging { path, source }
}

/// Creates a new file holding `text`; never opens an existing path.
fn write_file(path: &Path, text: &str) -> Result<(), RewriteError> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(path)
        .map_err(staging_error(path))?;
    file.write_all(text.as_bytes()).map_err(staging_error(path))
}

/// Makes the file or directory tree at `path` read-only, files first, then
/// each directory after its contents. Executable files stay executable.
/// Symbolic links are never followed (the views hold none).
fn seal(path: &Path) -> Result<(), RewriteError> {
    let metadata = fs::symlink_metadata(path).map_err(staging_error(path))?;
    let kind = metadata.file_type();
    let mode = if kind.is_dir() {
        for entry in fs::read_dir(path).map_err(staging_error(path))? {
            seal(&entry.map_err(staging_error(path))?.path())?;
        }
        READ_ONLY_EXEC_MODE
    } else if kind.is_file() {
        if metadata.permissions().mode() & 0o111 == 0 {
            READ_ONLY_MODE
        } else {
            READ_ONLY_EXEC_MODE
        }
    } else {
        return Ok(());
    };
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).map_err(staging_error(path))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::adaptation::SkillFile;
    use crate::rewrite::InputRevisions;
    use crate::safety::RelativePath;

    fn tree(files: &[(&str, &str)]) -> SkillTree {
        let mut tree = SkillTree::default();
        for (path, contents) in files {
            tree.insert(
                RelativePath::exact(path).unwrap(),
                SkillFile {
                    contents: contents.as_bytes().to_vec(),
                    executable: path.ends_with(".sh"),
                },
            );
        }
        tree
    }

    fn job(inputs: Inputs, current: Option<SkillTree>) -> Job {
        Job {
            skill: Name::new("grill").unwrap(),
            inputs,
            current,
            intent: Some("Keep it short.\n".to_owned()),
            frontmatter: Vec::new(),
            guidance: None,
        }
    }

    /// A staging root for one test, removed when dropped.
    fn staging_root() -> TempDir {
        TempDir::new().unwrap()
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn the_default_root_is_in_the_cache_directory_not_the_temporary_one() {
        let home = HomeDir::new("/home/user").unwrap();
        let cases = [
            (None, "/home/user/.cache/skill-curator/rewrite"),
            (Some("relative"), "/home/user/.cache/skill-curator/rewrite"),
            (Some("/var/cache/me"), "/var/cache/me/skill-curator/rewrite"),
        ];
        for (xdg, expected) in cases {
            let root = Staging::default_root(xdg.map(OsStr::new), &home);
            assert_eq!(root, Path::new(expected), "{xdg:?}");
            assert!(
                !root.starts_with(std::env::temp_dir()),
                "{}",
                root.display()
            );
        }
    }

    #[test]
    fn staging_directories_are_created_in_a_private_root() {
        let parent = staging_root();
        let root = parent.path().join("cache/skill-curator/rewrite");
        let job = job(
            Inputs::Adaptation {
                base: None,
                upstream: tree(&[("SKILL.md", "---\nname: grill\n---\nBody\n")]),
            },
            None,
        );
        let staging = Staging::create(job.clone(), &root).unwrap();
        assert_eq!(staging.path().parent(), Some(root.as_path()));
        let name = staging.path().file_name().unwrap().to_string_lossy();
        assert!(name.starts_with(STAGING_PREFIX), "{name}");
        for dir in [
            "cache",
            "cache/skill-curator",
            "cache/skill-curator/rewrite",
        ] {
            assert_eq!(mode(&parent.path().join(dir)), STAGING_ROOT_MODE, "{dir}");
        }
        let path = staging.path().to_path_buf();
        // A second rewrite reuses the root; the root outlives each staging
        // directory.
        let second = Staging::create(job, &root).unwrap();
        assert_ne!(second.path(), path);
        drop(staging);
        drop(second);
        assert!(!path.exists());
        assert!(root.is_dir());
    }

    #[test]
    fn edit_staging_holds_only_the_proposal_and_diffs_against_the_accepted_skill() {
        let current = tree(&[("SKILL.md", "---\nname: grill\n---\nOld\n")]);
        let proposal = tree(&[
            ("SKILL.md", "---\nname: grill\n---\nNew\n"),
            ("notes.md", "n\n"),
        ]);
        let job = job(
            Inputs::Adaptation {
                base: None,
                upstream: current.clone(),
            },
            Some(current),
        );
        let root = staging_root();
        let staging = Staging::for_edit(&job, &proposal, root.path()).unwrap();
        let entries = fs::read_dir(staging.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(entries, [OUTPUT_DIR]);
        assert_eq!(SkillTree::read(&staging.output_dir()).unwrap(), proposal);
        fs::write(staging.output_dir().join("notes.md"), "edited\n").unwrap();
        let collected = staging.collect().unwrap();
        assert_eq!(
            collected
                .diff
                .changes()
                .map(|(path, change)| format!("{}: {path}", change.as_str()))
                .collect::<Vec<_>>(),
            ["modified: SKILL.md", "added: notes.md"]
        );
        let path = staging.path().to_path_buf();
        drop(staging);
        assert!(!path.exists());
    }

    #[test]
    fn views_are_read_only_and_output_is_writable() {
        let upstream = tree(&[("SKILL.md", "---\nname: a\n---\nNew\n"), ("run.sh", "x")]);
        let base = tree(&[("SKILL.md", "---\nname: a\n---\nOld\n")]);
        let root_dir = staging_root();
        let staging = Staging::create(
            job(
                Inputs::Adaptation {
                    base: Some(base),
                    upstream,
                },
                None,
            ),
            root_dir.path(),
        )
        .unwrap();
        let root = staging.path().to_path_buf();
        assert_eq!(mode(&root.join(BRIEF_FILE)), READ_ONLY_MODE);
        assert_eq!(mode(&root.join(UPSTREAM_DIR)), READ_ONLY_EXEC_MODE);
        assert_eq!(mode(&root.join("upstream/SKILL.md")), READ_ONLY_MODE);
        assert_eq!(mode(&root.join("upstream/run.sh")), READ_ONLY_EXEC_MODE);
        assert_eq!(mode(&root.join(BASE_DIR)), READ_ONLY_EXEC_MODE);
        assert_eq!(mode(&root.join(DIFFS_DIR)), READ_ONLY_EXEC_MODE);
        assert_eq!(mode(&root.join("diffs/upstream.diff")), READ_ONLY_MODE);
        assert!(fs::write(root.join("upstream/new.md"), "x").is_err());
        assert_eq!(mode(&root.join("output/SKILL.md")) & 0o200, 0o200);
        fs::write(root.join("output/new.md"), "x").unwrap();

        // Read-only directories, including ones the agent locked, are
        // removed with the staging directory.
        fs::create_dir(root.join("output/locked")).unwrap();
        fs::write(root.join("output/locked/file"), "x").unwrap();
        fs::set_permissions(
            root.join("output/locked"),
            fs::Permissions::from_mode(0o500),
        )
        .unwrap();
        drop(staging);
        assert!(!root.exists());
    }

    #[test]
    fn drop_does_not_follow_symbolic_links_out_of_the_staging_directory() {
        let outside = tempfile::TempDir::new().unwrap();
        let locked = outside.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        let root_dir = staging_root();
        let staging = Staging::create(
            job(
                Inputs::Composition(BTreeMap::from([(
                    Name::new("a").unwrap(),
                    InputRevisions::Added {
                        new: tree(&[("SKILL.md", "x")]),
                    },
                )])),
                None,
            ),
            root_dir.path(),
        )
        .unwrap();
        std::os::unix::fs::symlink(&locked, staging.output_dir().join("link")).unwrap();
        drop(staging);
        assert_eq!(mode(&locked), 0o500);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn a_staging_directory_replaced_by_a_link_is_neither_followed_nor_read() {
        let outside = tempfile::TempDir::new().unwrap();
        let locked = outside.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::create_dir(locked.join("output")).unwrap();
        fs::write(
            locked.join("output/SKILL.md"),
            "---\nname: grill\n---\nBody\n",
        )
        .unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        let root_dir = staging_root();
        let staging = Staging::create(
            job(
                Inputs::Adaptation {
                    base: None,
                    upstream: tree(&[("SKILL.md", "---\nname: grill\n---\nBody\n")]),
                },
                None,
            ),
            root_dir.path(),
        )
        .unwrap();
        let root = staging.path().to_path_buf();
        let moved = outside.path().join("moved");
        fs::rename(&root, &moved).unwrap();
        std::os::unix::fs::symlink(&locked, &root).unwrap();

        let err = staging.collect().unwrap_err();
        assert!(
            matches!(
                err,
                RewriteError::Output(output::OutputError::StagingReplaced)
            ),
            "{err}"
        );
        drop(staging);
        assert_eq!(mode(&locked), 0o500);
        assert!(fs::symlink_metadata(&root).is_err(), "the link is removed");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        make_writable(&moved);
    }
}
