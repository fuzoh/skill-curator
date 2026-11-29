//! Interactive programs started in the foreground of the terminal: the agent
//! and the user's editor.
//!
//! They share the terminal, and its process group, with `skill-curator`, so
//! a Ctrl-C typed in one of them reaches `skill-curator` too. Agents and
//! editors use Ctrl-C themselves (to cancel input or leave a mode), so while
//! one runs Ctrl-C belongs to it, as Git does around the editor: the Ctrl-C
//! handler of `update` checks [`running`] and lets the program decide. When
//! the program is ended by that Ctrl-C, the rewrite fails with
//! [`RewriteError::Interrupted`] and `update` ends as on any Ctrl-C.
//!
//! [`RewriteError::Interrupted`]: super::RewriteError::Interrupted

use std::io;
use std::os::unix::process::ExitStatusExt as _;
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Number of the signal Ctrl-C sends (`SIGINT`), the same on every Unix.
const SIGINT: i32 = 2;

/// Number of interactive programs started by this process still running.
static RUNNING: AtomicUsize = AtomicUsize::new(0);

/// Whether an agent or editor started by this process is running in the
/// foreground of the terminal.
#[must_use]
pub fn running() -> bool {
    RUNNING.load(Ordering::SeqCst) > 0
}

/// Marks an interactive program as running until dropped, even when
/// waiting for it fails.
struct Running;

impl Running {
    fn start() -> Self {
        RUNNING.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        RUNNING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Runs `command`, which inherits the terminal, and waits for it to exit.
///
/// # Errors
///
/// Returns the error of [`Command::status`].
pub(super) fn status(command: &mut Command) -> io::Result<ExitStatus> {
    let _running = Running::start();
    command.status()
}

/// Whether `status` is that of a program ended by Ctrl-C.
pub(super) fn ended_by_ctrl_c(status: ExitStatus) -> bool {
    status.signal() == Some(SIGINT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_ended_by_ctrl_c_is_told_apart_from_a_failure() {
        let ended = status(Command::new("sh").args(["-c", "kill -INT $$"])).unwrap();
        assert!(ended_by_ctrl_c(ended));
        let failed = status(Command::new("sh").args(["-c", "exit 130"])).unwrap();
        assert!(!ended_by_ctrl_c(failed));
        let killed = status(Command::new("sh").args(["-c", "kill -TERM $$"])).unwrap();
        assert!(!ended_by_ctrl_c(killed));
    }
}
