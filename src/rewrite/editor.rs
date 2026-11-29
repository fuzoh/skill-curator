//! The user's text editor, started on a proposed Skill when the user edits
//! it by hand during review.

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

use super::{RewriteError, foreground};

/// The user's text editor: a program, looked up on `PATH` unless it is a
/// path, and the arguments given before the file to edit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Editor {
    program: OsString,
    args: Vec<OsString>,
}

impl Editor {
    /// An editor running `program` with `args` before the file to edit.
    #[must_use]
    pub fn new<I>(program: impl Into<OsString>, args: I) -> Self
    where
        I: IntoIterator,
        I::Item: Into<OsString>,
    {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }

    /// The editor named by `$VISUAL`, else by `$EDITOR`, as Git chooses it:
    /// a program followed by optional arguments separated by spaces, such as
    /// `code --wait`. No shell is involved, so quotes are not interpreted.
    /// Returns `None` when neither variable names a program.
    #[must_use]
    pub fn from_env(visual: Option<&OsStr>, editor: Option<&OsStr>) -> Option<Self> {
        [visual, editor].into_iter().flatten().find_map(|value| {
            let Some(text) = value.to_str() else {
                // Not UTF-8: the whole value names the program.
                return Some(Self::new(value, Vec::<OsString>::new()));
            };
            let mut words = text.split_whitespace();
            let program = words.next()?;
            Some(Self::new(program, words))
        })
    }

    /// The program started.
    #[must_use]
    pub fn program(&self) -> &OsStr {
        &self.program
    }

    /// Edits `file`, with `dir` as working directory, and returns once the
    /// editor exited successfully. A relative `file` is made absolute first,
    /// against the current working directory, so it names the same file in
    /// `dir`. `dir` must hold nothing the user did not choose to trust: a
    /// relative program, or an empty or `.` entry in `PATH`, is resolved in
    /// it.
    pub(super) fn open(&self, file: &Path, dir: &Path) -> Result<(), RewriteError> {
        let file = std::path::absolute(file).map_err(|source| RewriteError::EditorSpawn {
            program: self.program.clone(),
            source,
        })?;
        let status = foreground::status(
            Command::new(&self.program)
                .args(&self.args)
                .arg(file)
                .current_dir(dir),
        )
        .map_err(|source| RewriteError::EditorSpawn {
            program: self.program.clone(),
            source,
        })?;
        if foreground::ended_by_ctrl_c(status) {
            Err(RewriteError::Interrupted {
                program: self.program.clone(),
            })
        } else if status.success() {
            Ok(())
        } else {
            Err(RewriteError::EditorFailed { status })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor(visual: Option<&str>, editor: Option<&str>) -> Option<Editor> {
        Editor::from_env(visual.map(OsStr::new), editor.map(OsStr::new))
    }

    #[test]
    fn visual_takes_precedence_over_editor() {
        assert_eq!(
            editor(Some("nvim"), Some("nano")),
            Some(Editor::new("nvim", Vec::<OsString>::new()))
        );
        assert_eq!(
            editor(None, Some("code --wait")),
            Some(Editor::new("code", ["--wait"]))
        );
        assert_eq!(
            editor(Some("  "), Some("nano")),
            Some(Editor::new("nano", Vec::<OsString>::new()))
        );
        assert_eq!(editor(None, None), None);
        assert_eq!(editor(Some(""), Some("")), None);
    }

    #[test]
    fn a_failing_or_missing_editor_is_reported() {
        let dir = tempfile::TempDir::new().unwrap();
        let file = dir.path().join("SKILL.md");
        assert!(matches!(
            Editor::new("false", Vec::<OsString>::new()).open(&file, dir.path()),
            Err(RewriteError::EditorFailed { .. })
        ));
        assert!(matches!(
            Editor::new(dir.path().join("missing"), Vec::<OsString>::new()).open(&file, dir.path()),
            Err(RewriteError::EditorSpawn { .. })
        ));
        Editor::new("true", Vec::<OsString>::new())
            .open(&file, dir.path())
            .unwrap();
        // Ended by Ctrl-C: the user stops, which is not a failed edit.
        assert!(matches!(
            Editor::new("sh", ["-c", "kill -INT $$", "editor"]).open(&file, dir.path()),
            Err(RewriteError::Interrupted { program }) if program == "sh"
        ));
    }
}
