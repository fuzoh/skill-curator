//! `check` and `update`: move upstream Skills from their pinned Revisions to
//! the candidate Revisions of their Sources.
//!
//! [`check`] fetches the selected Sources into the Source cache and
//! classifies every selected Skill, without writing to the Collection
//! ([`Status`]). The comparison is post-deterministic: `det(R_old)` (the
//! pinned Revision under the rules the accepted Skill was produced with),
//! `accepted_local` (the accepted Skill in `skills/<name>/`), and
//! `det(R_new)` (the candidate Revision under the current rules).
//!
//! - **unchanged**: the pinned Revisions are the candidates and the inputs
//!   did not change; or a no-op, where `det(R_old) == det(R_new)` (upstream
//!   only changed files or frontmatter keys the rules drop), so the pinned
//!   Revision advances without touching the Skill or running an agent.
//! - **deterministic-only**: a Copy Skill or an Adapt Skill without written
//!   intent that is still exactly `det(R_old)`: it is replaced with
//!   `det(R_new)`.
//! - **needs-agent**: an agent-assisted Adapt Skill or Composition with a
//!   changed post-D2 input or written intent, or a deterministic Skill whose
//!   accepted state holds accepted manual edits an agent must carry over.
//!   When `R_old` is no longer reachable, the rewrite degrades to a two-way
//!   comparison (`accepted_local` against `det(R_new)` and the intent) with
//!   an explicit warning.
//! - **missing/moved**: an `upstream_path` is not a Skill at the candidate
//!   Revision; nearby Skill directories are listed and nothing is guessed.
//! - **blocked** or **failed**: manual edits not accepted into `lock.toml`,
//!   an unmanaged `skills/<name>/`, or a Source or Revision that cannot be
//!   read.
//!
//! [`update`] applies a [`Plan`]: deterministic-only updates and no-op
//! Revision bumps as one batch after a preview and a confirmation, then
//! agent-assisted Skills one at a time through the agent handoff
//! ([`crate::rewrite`]) with the review actions `accept`, `reject`,
//! `re-run` (with extra guidance for the agent), `edit` (in the user's
//! editor), `skip`, and `quit`.
//!
//! Persistence is atomic per Skill: `skills/<name>/` is swapped for the
//! accepted Skill, then `lock.toml` is written, the swap being rolled back
//! when it cannot be, then `ATTRIBUTION.md` is regenerated when the
//! provenance changed. A Skill that is rejected, skipped, or not reached
//! because the session stopped is left exactly at its pinned Revision and
//! accepted state; no pending state is recorded anywhere.

mod persist;
mod plan;
mod review;

use std::fmt;
use std::io;

pub use plan::{Plan, PlannedSkill, Status, check};
pub use review::{AgentRewrite, Gate, INTERRUPTED, Outcome, Report, Rewrite, Session, update};

use crate::collection::{CollectionError, LOCK_FILE, SKILLS_DIR};
use crate::materialize::MaterializeError;
use crate::safety::Name;

/// The Skills `check` and `update` work on. Empty lists select every
/// upstream Skill; a Skill is selected when it matches each non-empty list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selection {
    /// Only Skills taking content from one of these Sources.
    pub sources: Vec<Name>,
    /// Only these Skills.
    pub skills: Vec<Name>,
}

/// Failure of `check` or `update` as a whole, or of the persistence of one
/// Skill.
#[derive(Debug)]
#[non_exhaustive]
pub enum UpdateError {
    /// `--source` names a Source the Manifest does not declare.
    UnknownSource {
        /// The name given.
        name: Name,
    },
    /// `--skill` names a Skill the Manifest does not declare.
    UnknownSkill {
        /// The name given.
        name: Name,
    },
    /// `--skill` names a local Skill, which has no upstream.
    LocalSkill {
        /// The name given.
        name: Name,
    },
    /// `skills/<name>/` changed since the update was planned, so accepting
    /// the update would overwrite manual edits.
    Changed {
        /// The Skill.
        name: Name,
    },
    /// The Skill directory could not be replaced or put back.
    Write(MaterializeError),
    /// The Collection could not be read or `lock.toml` written; the Skill
    /// was left as it was.
    Collection(CollectionError),
    /// The Skill was accepted and recorded in `lock.toml`, but
    /// `ATTRIBUTION.md` could not be regenerated.
    Attribution(CollectionError),
    /// The terminal could not be read or written.
    Terminal(io::Error),
    /// Ctrl-C ended the agent or the user's editor during a review: the
    /// update ends there. Skills accepted before stay accepted; the others
    /// are left at their pinned Revision.
    Interrupted,
}

impl fmt::Display for UpdateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownSource { name } => {
                write!(f, "Source `{name}` is not declared in manifest.toml")
            }
            Self::UnknownSkill { name } => {
                write!(f, "Skill `{name}` is not declared in manifest.toml")
            }
            Self::LocalSkill { name } => write!(
                f,
                "Skill `{name}` is a local Skill: it has no upstream Source to update from"
            ),
            Self::Changed { name } => write!(
                f,
                "`{SKILLS_DIR}/{name}/` changed during the update; it was left as it is so that no manual edit is overwritten; run `skill-curator update` again"
            ),
            Self::Write(err) => err.fmt(f),
            Self::Collection(err) => write!(f, "{err}; the Skill was left as it was"),
            Self::Attribution(err) => write!(
                f,
                "the Skill was accepted into {LOCK_FILE}, but ATTRIBUTION.md could not be regenerated: {err}"
            ),
            Self::Terminal(err) => write!(f, "cannot use the terminal: {err}"),
            Self::Interrupted => f.write_str(
                "interrupted by Ctrl-C; the Skills not accepted yet were left at their pinned Revision",
            ),
        }
    }
}

impl std::error::Error for UpdateError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Write(err) => Some(err),
            Self::Collection(err) | Self::Attribution(err) => Some(err),
            Self::Terminal(err) => Some(err),
            Self::UnknownSource { .. }
            | Self::UnknownSkill { .. }
            | Self::LocalSkill { .. }
            | Self::Changed { .. }
            | Self::Interrupted => None,
        }
    }
}

impl From<CollectionError> for UpdateError {
    fn from(err: CollectionError) -> Self {
        Self::Collection(err)
    }
}
