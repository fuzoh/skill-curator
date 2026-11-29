//! Agent-assisted rewrites: hands an Adaptation or Composition rewrite to the
//! user's agent and validates the Skill it proposes.
//!
//! The tool never calls a model API. It prepares a temporary staging
//! directory ([`Staging`], in skill-curator's cache directory, never in the
//! shared system temporary directory), lets an agent (`pi` by default, or
//! `claude`) or the user ([`Agent::Manual`]) write the proposed Skill into
//! its `output/` directory, then validates that directory, enforces the D1 frontmatter
//! rules again, and diffs the result against the accepted Skill
//! (`accepted_local`) for review. Nothing is written to the Collection here;
//! persisting an accepted [`Proposal`] is the caller's decision.
//!
//! ```text
//! <staging>/
//! ├── BRIEF.md              instructions: intent, D1 rules, upstream changes
//! ├── base/                 det(R_old) of an Adaptation, when reachable
//! ├── upstream/             det(R_new) of an Adaptation
//! ├── inputs/<input>/       post-D2 view of each declared Composition input at R_new
//! ├── diffs/<name>.diff     R_old -> R_new diff (Adaptation: upstream.diff)
//! ├── current/              accepted_local, when the Skill was accepted before
//! └── output/               writable; pre-populated, receives the proposed Skill
//! ```
//!
//! Everything but `output/` is read-only. Files downloaded from a Source are
//! data for the agent to read; the brief tells it never to run them.
//!
//! During review, the user may also edit a proposal by hand ([`edit`]): it is
//! written into the `output/` directory of a new staging directory, opened
//! in the user's [`Editor`], then validated and diffed the same way.

mod brief;
mod editor;
mod foreground;
mod output;
mod runner;
mod staging;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::process::ExitStatus;

use crate::adaptation::{AdaptationError, SkillTree};
use crate::collection::manifest::FrontmatterRules;
use crate::diff::TreeDiff;
use crate::safety::Name;

pub use editor::Editor;
pub use foreground::running as program_running;
pub use output::OutputError;
pub use runner::{AGENT_PROMPT, Agent, Runner};
pub use staging::{
    BASE_DIR, BRIEF_FILE, CURRENT_DIR, DIFFS_DIR, INPUTS_DIR, OUTPUT_DIR, Staging, UPSTREAM_DIR,
};

/// What an agent rewrite starts from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inputs {
    /// A single-Source Adaptation.
    Adaptation {
        /// `det(R_old)`: the deterministic adaptation at the Revision the
        /// accepted Skill was produced from. `None` when that Revision is
        /// unreachable or the Skill was never accepted, which degrades the
        /// rewrite to a two-way comparison.
        base: Option<SkillTree>,
        /// `det(R_new)`: the deterministic adaptation at the new Revision.
        upstream: SkillTree,
    },
    /// A Composition, by input name. Holds the inputs the Composition
    /// declares now and, when it was accepted before, the inputs it no
    /// longer declares.
    Composition(BTreeMap<Name, InputRevisions>),
}

/// One Composition input at the old and the new Revision, after its D2
/// rules, and whether the Composition gained or lost it since the Skill
/// was accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputRevisions {
    /// An input of the accepted Skill that the Composition still declares.
    Retained {
        /// The input at the Revision the accepted Skill was produced from;
        /// `None` when that Revision is unreachable.
        old: Option<SkillTree>,
        /// The input at the new Revision.
        new: SkillTree,
    },
    /// An input the accepted Skill was not produced from: added to the
    /// Composition since, or any input of a Composition never accepted.
    Added {
        /// The input at the new Revision.
        new: SkillTree,
    },
    /// An input of the accepted Skill that the Composition no longer
    /// declares: what it contributed should go.
    Removed {
        /// The input at the Revision the accepted Skill was produced from;
        /// `None` when that Revision is unreachable.
        old: Option<SkillTree>,
    },
}

/// One rewrite job for the Skill `skill`.
#[derive(Debug, Clone, PartialEq)]
pub struct Job {
    /// The Skill being rewritten.
    pub skill: Name,
    /// The upstream views the rewrite starts from.
    pub inputs: Inputs,
    /// `accepted_local`: the accepted Skill in `skills/<name>/`, if any.
    pub current: Option<SkillTree>,
    /// Text of the written intent (`intents/<skill>.md`).
    pub intent: Option<String>,
    /// D1 frontmatter rule sets, in application order, enforced again on
    /// the proposed Skill.
    pub frontmatter: Vec<FrontmatterRules>,
    /// Extra guidance from the user when a rewrite is run again.
    pub guidance: Option<String>,
}

/// The Skill an agent proposed, validated and with D1 enforced again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    /// The proposed Skill.
    pub skill: SkillTree,
    /// Changes from `accepted_local` (or from nothing) to the proposed Skill.
    pub diff: TreeDiff,
    /// Whether enforcing the D1 rules changed the agent's `SKILL.md`, for
    /// example because it edited a key the rules set or remove.
    pub frontmatter_enforced: bool,
}

/// Failure to prepare, run, or collect an agent rewrite.
#[derive(Debug)]
#[non_exhaustive]
pub enum RewriteError {
    /// The staging directory could not be prepared.
    Staging {
        /// Path involved.
        path: PathBuf,
        /// Underlying error.
        source: io::Error,
    },
    /// A view of a Skill could not be written into the staging directory.
    View(AdaptationError),
    /// The agent program could not be started.
    Spawn {
        /// The agent.
        agent: Agent,
        /// Program that was run.
        program: OsString,
        /// Underlying error.
        source: io::Error,
    },
    /// The agent exited with a failure status; its output is discarded.
    AgentFailed {
        /// The agent.
        agent: Agent,
        /// How it exited.
        status: ExitStatus,
    },
    /// The user's editor could not be started.
    EditorSpawn {
        /// Program that was run.
        program: OsString,
        /// Underlying error.
        source: io::Error,
    },
    /// The user's editor exited with a failure status; the edits are
    /// discarded.
    EditorFailed {
        /// How it exited.
        status: ExitStatus,
    },
    /// Ctrl-C ended the agent or the user's editor: the user stops the
    /// rewrite, and `update` with it.
    Interrupted {
        /// Program that was ended.
        program: OsString,
    },
    /// The user stopped a manual rewrite instead of confirming it.
    Aborted,
    /// The terminal could not be read or written.
    Terminal(io::Error),
    /// The proposed Skill in `output/` was rejected, and the user did not
    /// fix it; it is discarded with the staging directory.
    Output(OutputError),
}

impl fmt::Display for RewriteError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Staging { path, source } => write!(
                f,
                "cannot prepare the staging directory {}: {source}",
                path.display()
            ),
            Self::View(err) => write!(f, "cannot prepare the staging directory: {err}"),
            Self::Spawn {
                agent,
                program,
                source,
            } => write!(
                f,
                "cannot start {agent} (`{}`): {source}; install it, choose another agent, or use `--manual`",
                program.to_string_lossy()
            ),
            Self::AgentFailed { agent, status } => write!(
                f,
                "{agent} failed ({status}); its proposed Skill was discarded"
            ),
            Self::EditorSpawn { program, source } => write!(
                f,
                "cannot start the editor `{}`: {source}; set `VISUAL` or `EDITOR` to an installed editor",
                program.to_string_lossy()
            ),
            Self::EditorFailed { status } => {
                write!(f, "the editor failed ({status}); the edits were discarded")
            }
            Self::Interrupted { program } => write!(
                f,
                "Ctrl-C ended `{}`; nothing was accepted",
                program.to_string_lossy()
            ),
            Self::Aborted => f.write_str("the rewrite was stopped; nothing was accepted"),
            Self::Terminal(err) => write!(f, "cannot use the terminal: {err}"),
            Self::Output(err) => {
                write!(f, "the proposed Skill was rejected and discarded: {err}")
            }
        }
    }
}

impl std::error::Error for RewriteError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Staging { source, .. }
            | Self::Spawn { source, .. }
            | Self::EditorSpawn { source, .. } => Some(source),
            Self::Terminal(err) => Some(err),
            Self::View(err) => Some(err),
            Self::Output(err) => Some(err),
            Self::AgentFailed { .. }
            | Self::EditorFailed { .. }
            | Self::Interrupted { .. }
            | Self::Aborted => None,
        }
    }
}

impl From<OutputError> for RewriteError {
    fn from(err: OutputError) -> Self {
        Self::Output(err)
    }
}

impl From<AdaptationError> for RewriteError {
    fn from(err: AdaptationError) -> Self {
        Self::View(err)
    }
}

/// Runs one rewrite: prepares the staging directory for `job` in
/// `staging_root` (usually [`Staging::default_root`]; see
/// [`Staging::create`]), hands it to `runner`, then validates and diffs the
/// proposed Skill. The staging directory is removed when this returns,
/// whatever the outcome.
///
/// A rejected proposal is not dropped at once: the reason is printed and
/// the user may fix `output/` by hand and confirm again, so the work of an
/// agent session or a manual rewrite survives a single invalid detail.
///
/// `terminal_in` and `terminal_out` carry the exchange with the user:
/// progress messages, the confirmation awaited in manual mode, and the
/// confirmation after a rejected proposal.
///
/// # Errors
///
/// Returns a [`RewriteError`] when the staging directory cannot be
/// prepared, the agent cannot be started or fails, the user stops a manual
/// rewrite, or the proposed Skill is rejected and the user stops instead of
/// fixing it.
pub fn rewrite(
    job: Job,
    runner: &Runner,
    staging_root: &Path,
    terminal_in: &mut dyn BufRead,
    terminal_out: &mut dyn Write,
) -> Result<Proposal, RewriteError> {
    let staging = Staging::create(job, staging_root)?;
    runner.run(&staging, terminal_in, terminal_out)?;
    collect_valid(&staging, terminal_in, terminal_out)
}

/// Lets the user edit the proposed Skill `proposal` of `job` by hand: writes
/// it into the `output/` directory of a new staging directory in
/// `staging_root`, opens its `SKILL.md` in `editor`, then validates and
/// diffs the result against the `accepted_local` of `job` as
/// [`rewrite`] does, enforcing the D1 rules of `job` again. The staging
/// directory is removed when this returns, whatever the outcome.
///
/// # Errors
///
/// Returns a [`RewriteError`] when the staging directory cannot be
/// prepared, the editor cannot be started or fails, or the edited Skill is
/// rejected and the user stops instead of fixing it. `proposal` itself is
/// never changed.
pub fn edit(
    job: &Job,
    proposal: &SkillTree,
    editor: &Editor,
    staging_root: &Path,
    terminal_in: &mut dyn BufRead,
    terminal_out: &mut dyn Write,
) -> Result<Proposal, RewriteError> {
    let staging = Staging::for_edit(job, proposal, staging_root)?;
    let output = staging.output_dir();
    writeln!(
        terminal_out,
        "Editing the proposed Skill `{}` in {}/ (its other files are there too)",
        staging.skill(),
        output.display()
    )
    .and_then(|()| terminal_out.flush())
    .map_err(RewriteError::Terminal)?;
    // The editor runs in the staging directory, whose only entry is
    // `output/`, never in `output/` itself: that holds the proposal's files,
    // from upstream through the agent, and a program looked up there (a
    // relative `$EDITOR`, or an empty or `.` entry in `PATH`) or a
    // project-local editor configuration would come from a third-party
    // Skill.
    editor.open(&output.join(crate::collection::SKILL_FILE), staging.path())?;
    collect_valid(&staging, terminal_in, terminal_out)
}

/// Validates and diffs the proposed Skill of `staging`. A rejected proposal
/// is not dropped at once: the reason is printed and the user may fix
/// `output/` by hand and confirm again, or stop.
fn collect_valid(
    staging: &Staging,
    terminal_in: &mut dyn BufRead,
    terminal_out: &mut dyn Write,
) -> Result<Proposal, RewriteError> {
    loop {
        match staging.collect() {
            Err(RewriteError::Output(err)) => {
                writeln!(
                    terminal_out,
                    "The proposed Skill was rejected: {err}\n\
                     Fix it in {}/ to keep the work done so far.",
                    staging.output_dir().display()
                )
                .map_err(RewriteError::Terminal)?;
                let again = runner::confirm(
                    terminal_in,
                    terminal_out,
                    &format!(
                        "Press Enter to validate it again, or type `{}` to discard it: ",
                        runner::ABORT
                    ),
                )?;
                if !again {
                    return Err(RewriteError::Output(err));
                }
            }
            result => return result,
        }
    }
}
