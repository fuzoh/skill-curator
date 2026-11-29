//! The interactive part of `update`: the batch of deterministic updates,
//! then the review of agent rewrites one Skill at a time.

use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use crate::adaptation::SkillTree;
use crate::collection::{Collection, LOCK_FILE, SKILLS_DIR};
use crate::diff::TreeDiff;
use crate::rewrite::{self, Editor, Job, Proposal, RewriteError, Runner};
use crate::safety::Name;

use super::UpdateError;
use super::persist::Persister;
use super::plan::{Change, Entry, Plan, PlannedSkill, clean};

/// Exit code of a process stopped by Ctrl-C, as shells report it.
pub const INTERRUPTED: i32 = 130;

/// Serialises Ctrl-C with persistence: an interrupt waits until the Skill
/// being persisted is fully written, so `skills/<name>/` and `lock.toml`
/// never disagree.
#[derive(Debug, Clone, Default)]
pub struct Gate(Arc<Mutex<()>>);

impl Gate {
    /// Runs `f` while holding the gate.
    pub fn hold<T>(&self, f: impl FnOnce() -> T) -> T {
        let _guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        f()
    }

    /// Makes Ctrl-C end the process with [`INTERRUPTED`] once the gate is
    /// free. Skills accepted before stay accepted; the one under review is
    /// left untouched. Can be installed once per process.
    ///
    /// While the agent or the user's editor runs, Ctrl-C belongs to it (see
    /// [`rewrite::program_running`]): it reaches the program too, which may
    /// use it without exiting. When it ends the program, the review returns
    /// [`UpdateError::Interrupted`] instead.
    ///
    /// # Errors
    ///
    /// Returns the error of [`ctrlc::set_handler`].
    pub fn exit_on_interrupt(&self) -> Result<(), ctrlc::Error> {
        let gate = self.clone();
        ctrlc::set_handler(move || {
            if !rewrite::program_running() {
                gate.hold(|| std::process::exit(INTERRUPTED));
            }
        })
    }
}

/// Performs one agent rewrite; a seam so that tests can script the agent.
pub trait Rewrite {
    /// Runs `job` and returns the validated proposal.
    ///
    /// # Errors
    ///
    /// Returns the [`RewriteError`] of the rewrite.
    fn rewrite(
        &mut self,
        job: Job,
        terminal_in: &mut dyn BufRead,
        terminal_out: &mut dyn Write,
    ) -> Result<Proposal, RewriteError>;
}

/// Rewrites through [`rewrite::rewrite`] with the user's agent.
#[derive(Debug)]
pub struct AgentRewrite<'a> {
    /// The agent.
    pub runner: &'a Runner,
    /// Where staging directories are created.
    pub staging_root: &'a Path,
}

impl Rewrite for AgentRewrite<'_> {
    fn rewrite(
        &mut self,
        job: Job,
        terminal_in: &mut dyn BufRead,
        terminal_out: &mut dyn Write,
    ) -> Result<Proposal, RewriteError> {
        rewrite::rewrite(
            job,
            self.runner,
            self.staging_root,
            terminal_in,
            terminal_out,
        )
    }
}

/// Everything the interactive review uses.
pub struct Session<'a> {
    /// Performs agent rewrites.
    pub rewriter: &'a mut dyn Rewrite,
    /// The user's editor, for the `edit` action; `None` when `VISUAL` and
    /// `EDITOR` name none.
    pub editor: Option<Editor>,
    /// Where staging directories for `edit` are created.
    pub staging_root: &'a Path,
    /// The user's answers.
    pub terminal_in: &'a mut dyn BufRead,
    /// Prompts, diffs, and progress.
    pub terminal_out: &'a mut dyn Write,
    /// Held while a Skill is persisted.
    pub gate: Gate,
}

/// What happened to one Skill during `update`.
#[derive(Debug)]
#[non_exhaustive]
pub enum Outcome {
    /// Replaced with its deterministic adaptation at the candidate Revision.
    Updated,
    /// The pinned Revision advanced; the Skill did not change.
    Bumped,
    /// The reviewed proposal was accepted.
    Accepted,
    /// The proposal was rejected; the Skill stays at its pinned Revision.
    Rejected,
    /// The Skill was skipped; it stays at its pinned Revision.
    Skipped,
    /// The batch of deterministic updates was declined.
    NotApplied,
    /// The session stopped before this Skill was decided.
    NotReached,
    /// The update could not be persisted; the Skill was left as it was
    /// unless the error says otherwise.
    Failed(UpdateError),
}

impl Outcome {
    /// One-line description for Skill `name`.
    #[must_use]
    pub fn describe(&self, name: &Name) -> String {
        match self {
            Self::Updated => format!("{name}: updated {SKILLS_DIR}/{name}/ and {LOCK_FILE}"),
            Self::Bumped => format!("{name}: advanced the pinned Revision in {LOCK_FILE}"),
            Self::Accepted => {
                format!("{name}: accepted the proposal into {SKILLS_DIR}/{name}/ and {LOCK_FILE}")
            }
            Self::Rejected => {
                format!("{name}: rejected; left at its pinned Revision")
            }
            Self::Skipped => format!("{name}: skipped; left at its pinned Revision"),
            Self::NotApplied => {
                format!("{name}: not applied; left at its pinned Revision")
            }
            Self::NotReached => format!(
                "{name}: not reached before the update stopped; left at its pinned Revision"
            ),
            Self::Failed(err) => format!("{name}: failed: {err}"),
        }
    }
}

/// The outcome of every Skill `update` proposed a change for.
#[derive(Debug, Default)]
pub struct Report {
    /// Outcomes, deterministic updates first, then agent rewrites.
    pub skills: Vec<(Name, Outcome)>,
    /// Skills the plan reported as needing attention (missing/moved,
    /// blocked, or failed).
    pub pending: usize,
    /// Whether the user stopped the session before every Skill was
    /// decided.
    pub stopped: bool,
}

impl Report {
    /// Skills needing attention: those of the plan, and failures.
    #[must_use]
    pub fn unresolved(&self) -> usize {
        self.pending
            + self
                .skills
                .iter()
                .filter(|(_, outcome)| matches!(outcome, Outcome::Failed(_)))
                .count()
    }

    /// Skills not decided because the session stopped.
    #[must_use]
    pub fn not_reached(&self) -> usize {
        self.skills
            .iter()
            .filter(|(_, outcome)| matches!(outcome, Outcome::NotReached))
            .count()
    }
}

/// An update awaiting an agent rewrite.
struct AgentUpdate {
    name: Name,
    mode: &'static str,
    detail: String,
    notes: Vec<String>,
    job: Job,
    entry: Entry,
}

/// A deterministic update, or a Revision bump when `tree` is `None`.
struct BatchUpdate {
    name: Name,
    tree: Option<SkillTree>,
    diff: Option<TreeDiff>,
    entry: Entry,
}

/// Applies `plan` to `collection`: prints the summary, applies the batch of
/// deterministic updates and Revision bumps once the user confirms it, then
/// reviews each agent rewrite. Each accepted Skill is persisted at once;
/// the others are left untouched.
///
/// # Errors
///
/// Returns [`UpdateError::Terminal`] when the terminal cannot be used, and
/// [`UpdateError::Interrupted`] when Ctrl-C ends the agent or the user's
/// editor; Skills accepted before stay accepted. Failures to persist one
/// Skill are reported as [`Outcome::Failed`].
pub fn update(
    collection: &Collection,
    plan: Plan,
    session: &mut Session<'_>,
) -> Result<Report, UpdateError> {
    plan.write_table(session.terminal_out)
        .map_err(UpdateError::Terminal)?;
    let mut report = Report {
        pending: plan.pending(),
        ..Report::default()
    };
    let mut batch = Vec::new();
    let mut agent = Vec::new();
    for skill in plan.skills {
        let PlannedSkill {
            name,
            mode,
            detail,
            notes,
            change,
            ..
        } = skill;
        match change {
            None => {}
            Some(Change::Rewrite { job, entry }) => agent.push(AgentUpdate {
                name,
                mode,
                detail,
                notes,
                job: *job,
                entry,
            }),
            Some(Change::Bump(entry)) => batch.push(BatchUpdate {
                name,
                tree: None,
                diff: None,
                entry,
            }),
            Some(Change::Replace { tree, diff, entry }) => batch.push(BatchUpdate {
                name,
                tree: Some(tree),
                diff: Some(diff),
                entry,
            }),
        }
    }
    let mut persister = Persister::new(collection);
    if batch.is_empty() && agent.is_empty() {
        say(session, "Nothing to update.")?;
        return Ok(report);
    }
    if !batch.is_empty() {
        match session.confirm_batch(&batch)? {
            Some(true) => {
                for update in batch {
                    let outcome = session.gate.hold(|| apply(&mut persister, &update));
                    report.skills.push((update.name, outcome));
                }
            }
            Some(false) => report.skills.extend(
                batch
                    .into_iter()
                    .map(|update| (update.name, Outcome::NotApplied)),
            ),
            None => {
                report.stopped = true;
                report.skills.extend(
                    batch
                        .into_iter()
                        .map(|update| update.name)
                        .chain(agent.into_iter().map(|update| update.name))
                        .map(|name| (name, Outcome::NotReached)),
                );
                return Ok(report);
            }
        }
    }
    let total = agent.len();
    let mut pending = agent.into_iter().enumerate();
    while let Some((index, update)) = pending.next() {
        let name = update.name.clone();
        match session.review(index + 1, total, update, &mut persister)? {
            Some(outcome) => report.skills.push((name, outcome)),
            None => {
                report.stopped = true;
                report.skills.push((name, Outcome::NotReached));
                report
                    .skills
                    .extend(pending.map(|(_, update)| (update.name, Outcome::NotReached)));
                break;
            }
        }
    }
    Ok(report)
}

fn apply(persister: &mut Persister<'_>, update: &BatchUpdate) -> Outcome {
    match persister.persist(&update.name, update.tree.as_ref(), &update.entry) {
        Ok(()) if update.tree.is_some() => Outcome::Updated,
        Ok(()) => Outcome::Bumped,
        Err(err) => Outcome::Failed(err),
    }
}

fn say(session: &mut Session<'_>, text: &str) -> Result<(), UpdateError> {
    writeln!(session.terminal_out, "{text}").map_err(UpdateError::Terminal)
}

/// A review action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Accept,
    Reject,
    ReRun,
    Edit,
    Skip,
    Quit,
}

impl Action {
    fn parse(answer: &str) -> Option<Self> {
        Some(match answer {
            "a" | "accept" => Self::Accept,
            "r" | "reject" => Self::Reject,
            "re-run" | "rerun" => Self::ReRun,
            "e" | "edit" => Self::Edit,
            "s" | "skip" => Self::Skip,
            "q" | "quit" => Self::Quit,
            _ => return None,
        })
    }
}

const REVIEW_PROMPT: &str =
    "accept (a), reject (r), re-run with guidance (re-run), edit (e), skip (s), or quit (q)? ";
const FAILED_PROMPT: &str = "re-run with guidance (re-run), skip (s), or quit (q)? ";

impl Session<'_> {
    /// Reads one trimmed answer after `prompt`; `None` at end of input.
    fn ask(&mut self, prompt: &str) -> Result<Option<String>, UpdateError> {
        write!(self.terminal_out, "{prompt}")
            .and_then(|()| self.terminal_out.flush())
            .map_err(UpdateError::Terminal)?;
        let mut answer = String::new();
        let read = self
            .terminal_in
            .read_line(&mut answer)
            .map_err(UpdateError::Terminal)?;
        Ok((read > 0).then(|| answer.trim().to_owned()))
    }

    /// Asks for one of `allowed` until the answer is one; `None` at end of
    /// input.
    fn action(&mut self, prompt: &str, allowed: &[Action]) -> Result<Option<Action>, UpdateError> {
        loop {
            let Some(answer) = self.ask(prompt)? else {
                return Ok(None);
            };
            match Action::parse(&answer).filter(|action| allowed.contains(action)) {
                Some(action) => return Ok(Some(action)),
                None => say(self, &format!("Unknown answer `{}`.", clean(&answer)))?,
            }
        }
    }

    /// Previews the batch and asks to apply it: `Some(true)` to apply,
    /// `Some(false)` to leave it, `None` to stop the session.
    fn confirm_batch(&mut self, batch: &[BatchUpdate]) -> Result<Option<bool>, UpdateError> {
        let mut preview = format!(
            "\nDeterministic updates and Revision bumps ({}), applied without an agent:\n",
            batch.len()
        );
        for update in batch {
            let line = match update.diff.as_ref().map(|diff| (diff, diff.summary())) {
                None => "advance the pinned Revision only".to_owned(),
                Some((_, Some(summary))) => format!(
                    "replace {SKILLS_DIR}/{}/:\n{}",
                    update.name,
                    indent(&summary)
                ),
                Some((_, None)) => {
                    format!("replace {SKILLS_DIR}/{}/ (no file changes)", update.name)
                }
            };
            preview.push_str(&format!("  {}: {line}\n", update.name));
        }
        say(self, preview.trim_end())?;
        loop {
            let Some(answer) = self.ask("Apply them? yes (y), no (n), diff (d), or quit (q)? ")?
            else {
                return Ok(None);
            };
            match answer.as_str() {
                "y" | "yes" => return Ok(Some(true)),
                "n" | "no" => return Ok(Some(false)),
                "q" | "quit" => return Ok(None),
                "d" | "diff" => {
                    for diff in batch.iter().filter_map(|update| update.diff.as_ref()) {
                        say(self, &format!("{diff}"))?;
                    }
                }
                other => say(self, &format!("Unknown answer `{}`.", clean(other)))?,
            }
        }
    }

    /// Reads extra guidance for the agent, ending with an empty line or
    /// the end of input.
    fn guidance(&mut self) -> Result<String, UpdateError> {
        say(
            self,
            "Extra guidance for the agent, ending with an empty line:",
        )?;
        let mut lines = Vec::new();
        loop {
            let mut line = String::new();
            let read = self
                .terminal_in
                .read_line(&mut line)
                .map_err(UpdateError::Terminal)?;
            let line = line.trim_end();
            if read == 0 || line.is_empty() {
                return Ok(lines.join("\n"));
            }
            lines.push(line.to_owned());
        }
    }

    /// Adds guidance read from the user to `job`.
    fn add_guidance(&mut self, job: &mut Job) -> Result<(), UpdateError> {
        let guidance = self.guidance()?;
        if !guidance.is_empty() {
            job.guidance = Some(match job.guidance.take() {
                Some(previous) => format!("{previous}\n\n{guidance}"),
                None => guidance,
            });
        }
        Ok(())
    }

    /// Reviews the agent rewrite of one Skill. Returns `None` when the user
    /// stops the session.
    fn review(
        &mut self,
        index: usize,
        total: usize,
        update: AgentUpdate,
        persister: &mut Persister<'_>,
    ) -> Result<Option<Outcome>, UpdateError> {
        let AgentUpdate {
            name,
            mode,
            detail,
            notes,
            mut job,
            entry,
        } = update;
        say(
            self,
            &format!(
                "\n[{index}/{total}] Skill `{name}` ({mode}): {}",
                clean(&detail)
            ),
        )?;
        for note in &notes {
            say(self, &format!("  {}", clean(note).replace('\n', "\n    ")))?;
        }
        let mut proposal: Option<Proposal> = None;
        loop {
            let current = match proposal.take() {
                Some(current) => current,
                None => match self.rewriter.rewrite(
                    job.clone(),
                    &mut *self.terminal_in,
                    &mut *self.terminal_out,
                ) {
                    Ok(current) => current,
                    Err(RewriteError::Interrupted { .. }) => {
                        return Err(UpdateError::Interrupted);
                    }
                    Err(err) => {
                        say(
                            self,
                            &format!(
                                "The rewrite of `{name}` failed: {}",
                                clean(&err.to_string())
                            ),
                        )?;
                        match self
                            .action(FAILED_PROMPT, &[Action::ReRun, Action::Skip, Action::Quit])?
                        {
                            Some(Action::ReRun) => {
                                self.add_guidance(&mut job)?;
                                continue;
                            }
                            Some(Action::Skip) => return Ok(Some(Outcome::Skipped)),
                            _ => return Ok(None),
                        }
                    }
                },
            };
            self.show(&name, &current)?;
            loop {
                let Some(action) = self.action(
                    REVIEW_PROMPT,
                    &[
                        Action::Accept,
                        Action::Reject,
                        Action::ReRun,
                        Action::Edit,
                        Action::Skip,
                        Action::Quit,
                    ],
                )?
                else {
                    return Ok(None);
                };
                match action {
                    Action::Accept => {
                        let result = self
                            .gate
                            .hold(|| persister.persist(&name, Some(&current.skill), &entry));
                        return Ok(Some(match result {
                            Ok(()) => Outcome::Accepted,
                            Err(err) => Outcome::Failed(err),
                        }));
                    }
                    Action::Reject => return Ok(Some(Outcome::Rejected)),
                    Action::Skip => return Ok(Some(Outcome::Skipped)),
                    Action::Quit => return Ok(None),
                    Action::ReRun => {
                        self.add_guidance(&mut job)?;
                        break;
                    }
                    Action::Edit => {
                        let Some(editor) = &self.editor else {
                            say(
                                self,
                                "No editor is set: set `VISUAL` or `EDITOR` to edit the proposal.",
                            )?;
                            continue;
                        };
                        match rewrite::edit(
                            &job,
                            &current.skill,
                            editor,
                            self.staging_root,
                            &mut *self.terminal_in,
                            &mut *self.terminal_out,
                        ) {
                            Ok(edited) => {
                                proposal = Some(edited);
                                break;
                            }
                            Err(RewriteError::Interrupted { .. }) => {
                                return Err(UpdateError::Interrupted);
                            }
                            Err(err) => say(
                                self,
                                &format!(
                                    "{}; the previous proposal is kept",
                                    clean(&err.to_string())
                                ),
                            )?,
                        }
                    }
                }
            }
        }
    }

    /// Prints the proposal for Skill `name`: its diff from the accepted
    /// Skill.
    fn show(&mut self, name: &Name, proposal: &Proposal) -> Result<(), UpdateError> {
        if proposal.diff.is_empty() {
            say(
                self,
                &format!("The proposal for `{name}` is identical to the accepted Skill."),
            )?;
        } else {
            say(
                self,
                &format!("Proposed changes to `{name}`:\n{}", proposal.diff),
            )?;
        }
        if proposal.frontmatter_enforced {
            say(
                self,
                "Note: the frontmatter rules (D1) were enforced again on the proposed SKILL.md.",
            )?;
        }
        Ok(())
    }
}

fn indent(text: &str) -> String {
    text.trim_end()
        .lines()
        .map(|line| format!("    {line}"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_answers_have_long_and_short_forms() {
        for (answers, action) in [
            (&["a", "accept"][..], Action::Accept),
            (&["r", "reject"], Action::Reject),
            (&["re-run", "rerun"], Action::ReRun),
            (&["e", "edit"], Action::Edit),
            (&["s", "skip"], Action::Skip),
            (&["q", "quit"], Action::Quit),
        ] {
            for answer in answers {
                assert_eq!(Action::parse(answer), Some(action), "{answer}");
            }
        }
        for answer in ["", "y", "accept it", "R"] {
            assert_eq!(Action::parse(answer), None, "{answer}");
        }
    }

    #[test]
    fn only_failures_and_planned_problems_are_unresolved() {
        let name = |raw| Name::new(raw).unwrap();
        let report = Report {
            skills: vec![
                (name("a"), Outcome::Accepted),
                (name("b"), Outcome::Rejected),
                (name("c"), Outcome::Skipped),
                (
                    name("d"),
                    Outcome::Failed(UpdateError::Changed { name: name("d") }),
                ),
                (name("e"), Outcome::NotReached),
            ],
            pending: 2,
            stopped: true,
        };
        assert_eq!(report.unresolved(), 3);
        assert_eq!(report.not_reached(), 1);
        assert_eq!(
            Outcome::Failed(UpdateError::Changed { name: name("d") }).describe(&name("d")),
            "d: failed: `skills/d/` changed during the update; it was left as it is so that no manual edit is overwritten; run `skill-curator update` again"
        );
        assert_eq!(
            Outcome::Skipped.describe(&name("c")),
            "c: skipped; left at its pinned Revision"
        );
    }

    #[test]
    fn the_gate_runs_the_closure() {
        let gate = Gate::default();
        assert_eq!(gate.hold(|| 7), 7);
        assert_eq!(gate.clone().hold(|| 8), 8);
    }
}
