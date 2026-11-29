use std::fmt;
use std::process::ExitCode;

use crate::collection::CollectionError;
use crate::install::InstallError;
use crate::materialize::MaterializeError;
use crate::update::UpdateError;

/// Failure of a `skill-curator` command after its arguments were accepted.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// The process environment does not provide what the command needs,
    /// such as an absolute `HOME`.
    Environment {
        /// What is missing or wrong.
        message: String,
    },
    /// The Collection could not be loaded.
    Collection(CollectionError),
    /// `materialize` could not run.
    Materialize(MaterializeError),
    /// `install` could not run.
    Install(InstallError),
    /// `check` or `update` could not run.
    Update(UpdateError),
    /// The user stopped `update` before every Skill was decided; the Skills
    /// accepted before stay accepted.
    Stopped {
        /// Number of Skills left at their pinned Revision undecided.
        left: usize,
    },
    /// Ctrl-C cannot be handled, so an interrupted `update` could leave a
    /// Skill half-persisted; `update` does not start.
    Interrupt(String),
    /// The command finished, but Skills still need the user's attention; each
    /// was reported on standard output.
    Unresolved {
        /// Number of Skill outcomes still needing attention.
        count: usize,
    },
    /// `install` finished, but paths in Destinations still need the user's
    /// attention; each was reported on standard output and left untouched.
    InstallUnresolved {
        /// Number of paths still needing attention.
        count: usize,
    },
    /// `status` printed the overview, and items in it need the user's
    /// attention.
    StatusUnresolved {
        /// Number of items needing attention.
        count: usize,
    },
}

impl Error {
    /// Process exit code reported for this error.
    ///
    /// Exit codes: `0` success, `1` command failure, Skills, paths, or
    /// overview items left needing attention, or `update` stopped by the
    /// user, `2` usage error reported
    /// by the argument parser, and `130` ([`crate::update::INTERRUPTED`]) when Ctrl-C ends
    /// `update`, directly or by ending its agent or editor.
    pub fn exit_code(&self) -> ExitCode {
        match self {
            Self::Update(UpdateError::Interrupted) => {
                u8::try_from(crate::update::INTERRUPTED).map_or(ExitCode::FAILURE, ExitCode::from)
            }
            Self::Environment { .. }
            | Self::Collection(_)
            | Self::Materialize(_)
            | Self::Install(_)
            | Self::Update(_)
            | Self::Stopped { .. }
            | Self::Interrupt(_)
            | Self::Unresolved { .. }
            | Self::InstallUnresolved { .. }
            | Self::StatusUnresolved { .. } => ExitCode::FAILURE,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Environment { message } => f.write_str(message),
            Self::Collection(err) => err.fmt(f),
            Self::Materialize(err) => err.fmt(f),
            Self::Install(err) => err.fmt(f),
            Self::Update(err) => err.fmt(f),
            Self::Stopped { left } => write!(
                f,
                "the update was stopped; {left} Skill(s) left at their pinned Revision"
            ),
            Self::Interrupt(err) => write!(
                f,
                "cannot handle Ctrl-C ({err}); `update` needs it to persist Skills atomically"
            ),
            Self::Unresolved { count: 1 } => f.write_str("1 Skill outcome needs attention"),
            Self::Unresolved { count } => write!(f, "{count} Skill outcomes need attention"),
            Self::InstallUnresolved { count: 1 } => {
                f.write_str("1 path in a Destination needs attention; it was left untouched")
            }
            Self::InstallUnresolved { count } => write!(
                f,
                "{count} paths in Destinations need attention; they were left untouched"
            ),
            Self::StatusUnresolved { count: 1 } => {
                f.write_str("1 item in the overview needs attention")
            }
            Self::StatusUnresolved { count } => {
                write!(f, "{count} items in the overview need attention")
            }
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Collection(err) => Some(err),
            Self::Materialize(err) => Some(err),
            Self::Install(err) => Some(err),
            Self::Update(err) => Some(err),
            _ => None,
        }
    }
}

impl From<CollectionError> for Error {
    fn from(err: CollectionError) -> Self {
        Self::Collection(err)
    }
}

impl From<InstallError> for Error {
    fn from(err: InstallError) -> Self {
        Self::Install(err)
    }
}

impl From<UpdateError> for Error {
    fn from(err: UpdateError) -> Self {
        Self::Update(err)
    }
}

impl From<MaterializeError> for Error {
    fn from(err: MaterializeError) -> Self {
        Self::Materialize(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_unresolved_counts_the_items_and_fails() {
        assert_eq!(
            Error::StatusUnresolved { count: 1 }.to_string(),
            "1 item in the overview needs attention"
        );
        let err = Error::StatusUnresolved { count: 4 };
        assert_eq!(err.to_string(), "4 items in the overview need attention");
        assert_eq!(err.exit_code(), ExitCode::FAILURE);
    }

    #[test]
    fn unresolved_counts_the_outcomes_and_fails() {
        assert_eq!(
            Error::Unresolved { count: 1 }.to_string(),
            "1 Skill outcome needs attention"
        );
        let err = Error::Unresolved { count: 3 };
        assert_eq!(err.to_string(), "3 Skill outcomes need attention");
        assert_eq!(err.exit_code(), ExitCode::FAILURE);
    }

    #[test]
    fn install_unresolved_counts_the_locations_and_fails() {
        assert_eq!(
            Error::InstallUnresolved { count: 1 }.to_string(),
            "1 path in a Destination needs attention; it was left untouched"
        );
        let err = Error::InstallUnresolved { count: 2 };
        assert_eq!(
            err.to_string(),
            "2 paths in Destinations need attention; they were left untouched"
        );
        assert_eq!(err.exit_code(), ExitCode::FAILURE);
    }

    #[test]
    fn an_update_interrupted_by_ctrl_c_exits_like_ctrl_c() {
        let err = Error::Update(UpdateError::Interrupted);
        assert_eq!(err.exit_code(), ExitCode::from(130));
        assert_eq!(
            Error::Update(UpdateError::Terminal(std::io::Error::other("closed"))).exit_code(),
            ExitCode::FAILURE
        );
    }
}
