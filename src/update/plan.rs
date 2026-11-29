//! Classification of the selected Skills against the candidate Revisions of
//! their Sources: what `check` reports and `update` applies.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Write};

use crate::adaptation::files::{FileFilter, FilesError};
use crate::adaptation::{AdaptationError, Rules, SkillTree, det};
use crate::collection::lock::{AppliedInputs, LockedSkill, Provenance, Revision};
use crate::collection::manifest::{CompositionSkill, FileRules, FrontmatterRules, Skill, Source};
use crate::collection::{Collection, CollectionError, Entry as DirEntry, LOCK_FILE, SKILLS_DIR};
use crate::diff::{TreeDiff, escape_controls};
use crate::hash::Digest;
use crate::materialize::{identity_change, resettable};
use crate::rewrite::{InputRevisions, Inputs, Job};
use crate::safety::{Name, RelativePath};
use crate::source::{SourceCache, SourceError};

use super::{Selection, UpdateError};

/// Hexadecimal digits of a Revision shown in the summary table.
const SHORT_REVISION: usize = 12;

/// How a Skill relates to the candidate Revisions of its Sources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Status {
    /// The pinned Revisions are the candidates and the inputs did not change.
    Unchanged,
    /// Upstream changed, but `det(R_old) == det(R_new)`: only the pinned
    /// Revision advances, without touching the Skill or running an agent.
    NoOp,
    /// The Skill is replaced with `det(R_new)` without an agent: a Copy Skill
    /// or an Adapt Skill without written intent, still exactly `det(R_old)`,
    /// or not accepted yet.
    DeterministicOnly,
    /// The update needs an agent rewrite and a review.
    NeedsAgent,
    /// An `upstream_path` is not a Skill at the candidate Revision.
    MissingMoved,
    /// The Skill cannot be updated until the user acts: manual edits are not
    /// accepted into `lock.toml`, or `skills/<name>/` is not managed yet.
    Blocked,
    /// A Source or Revision could not be read.
    Failed,
}

impl Status {
    /// Label shown in the summary table.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Unchanged | Self::NoOp => "unchanged",
            Self::DeterministicOnly => "deterministic-only",
            Self::NeedsAgent => "needs-agent",
            Self::MissingMoved => "missing/moved",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
        }
    }

    /// Whether the Skill needs the user's attention before it can be updated.
    #[must_use]
    pub fn is_pending(self) -> bool {
        matches!(self, Self::MissingMoved | Self::Blocked | Self::Failed)
    }
}

/// What `update` writes for one Skill once its update is accepted.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Entry {
    /// The accepted output hash in `lock.toml` the update starts from;
    /// `None` for a Skill not accepted yet.
    pub(super) previous: Option<Digest>,
    /// Hash of the current inputs of the Skill.
    pub(super) inputs_hash: Option<Digest>,
    /// Provenance at the candidate Revisions, in declared order.
    pub(super) provenance: Vec<Provenance>,
    /// The current rules and written intent.
    pub(super) applied: Option<AppliedInputs>,
}

/// The change `update` proposes for one Skill.
#[derive(Debug)]
pub(super) enum Change {
    /// Advance the pinned Revisions only.
    Bump(Entry),
    /// Replace the Skill with `det(R_new)`.
    Replace {
        /// `det(R_new)`.
        tree: SkillTree,
        /// From the accepted Skill (or nothing) to `tree`.
        diff: TreeDiff,
        /// What is recorded.
        entry: Entry,
    },
    /// Hand the update to an agent, then review its proposal.
    Rewrite {
        /// The rewrite job.
        job: Box<Job>,
        /// What is recorded.
        entry: Entry,
    },
}

/// One selected Skill, classified.
#[derive(Debug)]
pub struct PlannedSkill {
    pub(super) name: Name,
    pub(super) mode: &'static str,
    pub(super) status: Status,
    pub(super) detail: String,
    pub(super) notes: Vec<String>,
    pub(super) change: Option<Change>,
}

impl PlannedSkill {
    /// The Skill.
    #[must_use]
    pub fn name(&self) -> &Name {
        &self.name
    }

    /// Its mode, as written in the Manifest.
    #[must_use]
    pub fn mode(&self) -> &'static str {
        self.mode
    }

    /// Its classification.
    #[must_use]
    pub fn status(&self) -> Status {
        self.status
    }

    /// One-line explanation shown in the summary table.
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }

    /// Warnings and details shown after the summary table: license
    /// warnings, two-way comparisons, errors, nearby Skill directories.
    #[must_use]
    pub fn notes(&self) -> &[String] {
        &self.notes
    }
}

/// The classification of every selected Skill, in Manifest order.
#[derive(Debug, Default)]
pub struct Plan {
    pub(super) skills: Vec<PlannedSkill>,
}

impl Plan {
    /// The selected Skills.
    #[must_use]
    pub fn skills(&self) -> &[PlannedSkill] {
        &self.skills
    }

    /// Number of Skills needing the user's attention before they can be
    /// updated.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.skills
            .iter()
            .filter(|skill| skill.status.is_pending())
            .count()
    }

    /// Writes the summary table, then the notes of each Skill. Text from
    /// Sources and errors is printed with control characters escaped.
    ///
    /// # Errors
    ///
    /// Returns the error of `out`.
    pub fn write_table(&self, out: &mut dyn Write) -> io::Result<()> {
        if self.skills.is_empty() {
            return writeln!(out, "No upstream Skill is selected.");
        }
        let header = ["SKILL", "MODE", "STATUS", "DETAIL"].map(str::to_owned);
        let rows = std::iter::once(header)
            .chain(self.skills.iter().map(|skill| {
                [
                    skill.name.to_string(),
                    skill.mode.to_owned(),
                    skill.status.label().to_owned(),
                    clean(&skill.detail),
                ]
            }))
            .collect::<Vec<_>>();
        let width = |column: usize| {
            rows.iter()
                .map(|row| row[column].chars().count())
                .max()
                .unwrap_or_default()
        };
        let (name, mode, status) = (width(0), width(1), width(2));
        for [skill, skill_mode, skill_status, detail] in &rows {
            let line =
                format!("{skill:<name$}  {skill_mode:<mode$}  {skill_status:<status$}  {detail}");
            writeln!(out, "{}", line.trim_end())?;
        }
        for skill in &self.skills {
            for note in &skill.notes {
                let note = clean(note).replace('\n', "\n    ");
                writeln!(out, "{}: {note}", skill.name)?;
            }
        }
        Ok(())
    }
}

/// `text` with control characters escaped, safe to print on a terminal.
pub(super) fn clean(text: &str) -> String {
    escape_controls(text).0
}

/// Fetches the Sources of the Skills `selection` selects in `collection`
/// into `cache`, then classifies each Skill. The Collection is not
/// modified.
///
/// # Errors
///
/// Returns an [`UpdateError`] when `selection` names an undeclared Source
/// or Skill, or a local Skill. Failures of single Sources or Skills are
/// reported in the [`Plan`] instead, as [`Status::Failed`].
pub fn check(
    collection: &Collection,
    cache: &SourceCache,
    selection: &Selection,
) -> Result<Plan, UpdateError> {
    let selected = select(collection, selection)?;
    let mut candidates = BTreeMap::new();
    for (_, skill) in &selected {
        for declared in declared_inputs(collection, skill) {
            candidates.entry(declared.source).or_insert_with(|| {
                cache
                    .fetch(declared.source, declared.definition)
                    .map_err(|err| err.to_string())
            });
        }
    }
    let planner = Planner {
        collection,
        cache,
        candidates,
    };
    let skills = selected
        .into_iter()
        .map(|(name, skill)| planner.plan(name, skill))
        .collect();
    Ok(Plan { skills })
}

fn select<'a>(
    collection: &'a Collection,
    selection: &Selection,
) -> Result<Vec<(&'a Name, &'a Skill)>, UpdateError> {
    let manifest = collection.manifest();
    if let Some(name) = selection
        .sources
        .iter()
        .find(|name| !manifest.sources.contains_key(*name))
    {
        return Err(UpdateError::UnknownSource { name: name.clone() });
    }
    for name in &selection.skills {
        match manifest.skills.get(name) {
            None => return Err(UpdateError::UnknownSkill { name: name.clone() }),
            Some(Skill::Local(_)) => return Err(UpdateError::LocalSkill { name: name.clone() }),
            Some(_) => {}
        }
    }
    Ok(manifest
        .skills
        .iter()
        .filter(|(name, skill)| {
            !matches!(skill, Skill::Local(_))
                && (selection.skills.is_empty() || selection.skills.contains(name))
                && (selection.sources.is_empty()
                    || declared_inputs(collection, skill)
                        .iter()
                        .any(|declared| selection.sources.contains(declared.source)))
        })
        .collect())
}

/// One upstream Skill a Skill takes content from, as declared now.
struct Declared<'a> {
    /// Composition input name; `None` for Copy and Adapt Skills.
    input: Option<&'a Name>,
    source: &'a Name,
    definition: &'a Source,
    upstream_path: &'a RelativePath,
}

/// The upstream Skills `skill` declares, in order. A Source missing from
/// the Manifest is impossible in a loaded Collection; such an input is left
/// out.
fn declared_inputs<'a>(collection: &'a Collection, skill: &'a Skill) -> Vec<Declared<'a>> {
    let sources = &collection.manifest().sources;
    let declared = match skill {
        Skill::Copy(copy) => vec![(None, &copy.source, &copy.upstream_path)],
        Skill::Adapt(adapt) => vec![(None, &adapt.source, &adapt.upstream_path)],
        Skill::Composition(composition) => composition
            .inputs
            .iter()
            .map(|(input, declared)| (Some(input), &declared.source, &declared.upstream_path))
            .collect(),
        Skill::Local(_) => Vec::new(),
    };
    declared
        .into_iter()
        .filter_map(|(input, source, upstream_path)| {
            Some(Declared {
                input,
                source,
                definition: sources.get(source)?,
                upstream_path,
            })
        })
        .collect()
}

/// Why a Skill could not be classified.
#[derive(Debug)]
struct Failure(String);

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<SourceError> for Failure {
    fn from(err: SourceError) -> Self {
        Self(err.to_string())
    }
}

impl From<AdaptationError> for Failure {
    fn from(err: AdaptationError) -> Self {
        Self(err.to_string())
    }
}

impl From<FilesError> for Failure {
    fn from(err: FilesError) -> Self {
        Self(AdaptationError::from(err).to_string())
    }
}

impl From<CollectionError> for Failure {
    fn from(err: CollectionError) -> Self {
        Self(err.to_string())
    }
}

/// A classification: status, detail, and the change to apply.
struct Classified {
    status: Status,
    detail: String,
    change: Option<Change>,
}

impl Classified {
    fn new(status: Status, detail: impl Into<String>, change: Option<Change>) -> Self {
        Self {
            status,
            detail: detail.into(),
            change,
        }
    }
}

struct Planner<'a> {
    collection: &'a Collection,
    cache: &'a SourceCache,
    /// Candidate Revision of each fetched Source, or why it was not fetched.
    candidates: BTreeMap<&'a Name, Result<Revision, String>>,
}

impl Planner<'_> {
    fn plan(&self, name: &Name, skill: &Skill) -> PlannedSkill {
        let mut notes = Vec::new();
        let classified = self
            .classify(name, skill, &mut notes)
            .unwrap_or_else(|failure| {
                notes.push(failure.0);
                Classified::new(Status::Failed, "see the note below", None)
            });
        PlannedSkill {
            name: name.clone(),
            mode: skill.mode(),
            status: classified.status,
            detail: classified.detail,
            notes,
            change: classified.change,
        }
    }

    fn classify(
        &self,
        name: &Name,
        skill: &Skill,
        notes: &mut Vec<String>,
    ) -> Result<Classified, Failure> {
        let declared = declared_inputs(self.collection, skill);
        let mut revisions = Vec::with_capacity(declared.len());
        for input in &declared {
            match self.candidates.get(input.source) {
                Some(Ok(revision)) => revisions.push(revision),
                Some(Err(message)) => {
                    return Err(Failure(format!(
                        "cannot fetch Source `{}`: {message}",
                        input.source
                    )));
                }
                None => {
                    return Err(Failure(format!(
                        "Source `{}` was not fetched",
                        input.source
                    )));
                }
            }
        }

        let locked = self.collection.lock().skills.get(name);
        if let Some(locked) = locked {
            if self.unchanged(name, &declared, &revisions, locked)? {
                let detail = match revisions.as_slice() {
                    [revision] => format!("at {}", short(revision)),
                    _ => "every input at its pinned Revision".to_owned(),
                };
                return Ok(Classified::new(Status::Unchanged, detail, None));
            }
            if let Some(reason) = self.output_drift(name, locked) {
                notes.push(drift_hint(name, skill, locked, &reason));
                return Ok(Classified::new(
                    Status::Blocked,
                    format!("manual edits in {SKILLS_DIR}/{name}/ are not accepted"),
                    None,
                ));
            }
        } else if !matches!(
            crate::collection::inspect(self.collection.root(), &[SKILLS_DIR, name.as_str()])?,
            DirEntry::Missing
        ) {
            notes.push(format!(
                "{SKILLS_DIR}/{name}/ exists but {LOCK_FILE} records no accepted state for it; move it away, or declare it as a local Skill, so that `update` does not overwrite it"
            ));
            return Ok(Classified::new(
                Status::Blocked,
                format!("{SKILLS_DIR}/{name}/ exists but is not recorded"),
                None,
            ));
        }

        let manifest = self.collection.manifest();
        let mut views = Vec::with_capacity(declared.len());
        let mut provenance = Vec::with_capacity(declared.len());
        for (input, revision) in declared.iter().zip(&revisions) {
            let extracted = match self.cache.extract(
                input.source,
                input.definition,
                revision,
                input.upstream_path,
            ) {
                Ok(extracted) => extracted,
                Err(err @ SourceError::SkillNotFound { .. }) => {
                    notes.push(err.to_string());
                    return Ok(Classified::new(
                        Status::MissingMoved,
                        format!(
                            "`{}` of Source `{}` is not a Skill at {}",
                            input.upstream_path,
                            input.source,
                            short(revision)
                        ),
                        None,
                    ));
                }
                Err(err) => return Err(err.into()),
            };
            if let Some(warning) = extracted.license_warning() {
                notes.push(format!("warning: {warning}"));
            }
            let upstream = SkillTree::read(extracted.path())?;
            views.push(match (skill, input.input) {
                (Skill::Composition(composition), Some(input_name)) => {
                    let rules = composition
                        .inputs
                        .get(input_name)
                        .map(|declared| &declared.files);
                    filtered(&upstream, rules)?
                }
                _ => det(&upstream, &Rules::of(manifest, skill))?,
            });
            provenance.push(extracted.provenance(input.input.cloned()));
        }
        let entry = Entry {
            previous: locked.map(|locked| locked.output_hash.clone()),
            inputs_hash: self.collection.inputs_digest(name)?,
            provenance,
            applied: self.collection.applied_inputs(name)?,
        };
        match skill {
            Skill::Composition(composition) => {
                self.composition(name, composition, locked, views, entry, notes)
            }
            _ => {
                let new = views
                    .pop()
                    .ok_or_else(|| Failure(format!("Skill `{name}` declares no upstream Skill")))?;
                self.single(name, skill, locked, new, entry, notes)
            }
        }
    }

    /// Whether the pinned upstream Skills are the declared ones at their
    /// candidate Revisions, and the inputs did not change.
    fn unchanged(
        &self,
        name: &Name,
        declared: &[Declared<'_>],
        revisions: &[&Revision],
        locked: &LockedSkill,
    ) -> Result<bool, Failure> {
        let pinned = locked
            .provenance
            .iter()
            .map(|entry| {
                (
                    entry.input.as_ref(),
                    &entry.source,
                    entry.url.as_str(),
                    &entry.upstream_path,
                    &entry.revision,
                )
            })
            .collect::<BTreeSet<_>>();
        let candidates = declared
            .iter()
            .zip(revisions)
            .map(|(input, revision)| {
                (
                    input.input,
                    input.source,
                    input.definition.url.as_str(),
                    input.upstream_path,
                    *revision,
                )
            })
            .collect::<BTreeSet<_>>();
        Ok(pinned == candidates
            && locked.provenance.len() == declared.len()
            && self.collection.inputs_digest(name)? == locked.inputs_hash)
    }

    /// Why `skills/<name>/` no longer holds the accepted output, if it does
    /// not.
    fn output_drift(&self, name: &Name, locked: &LockedSkill) -> Option<String> {
        match self.collection.output_digest(name) {
            Ok(digest) if digest == locked.output_hash => None,
            Ok(_) => Some(format!(
                "its files differ from the accepted output recorded in {LOCK_FILE}"
            )),
            Err(err) => Some(err.to_string()),
        }
    }

    /// The upstream Skill of `provenance` at its pinned Revision, through
    /// `view`; `None`, with a warning in `notes`, when the Revision can no
    /// longer be read, which degrades the comparison to two-way.
    fn pinned_view(
        &self,
        provenance: &Provenance,
        notes: &mut Vec<String>,
        view: impl FnOnce(&SkillTree) -> Result<SkillTree, Failure>,
    ) -> Result<Option<SkillTree>, Failure> {
        let source = Source {
            url: provenance.url.clone(),
            branch: None,
        };
        match self.cache.extract(
            &provenance.source,
            &source,
            &provenance.revision,
            &provenance.upstream_path,
        ) {
            Ok(extracted) => Ok(Some(view(&SkillTree::read(extracted.path())?)?)),
            Err(err @ (SourceError::RevisionUnreachable { .. } | SourceError::Git { .. })) => {
                notes.push(format!(
                    "warning: two-way comparison: the pinned Revision {} of `{}` cannot be read ({err}); the accepted Skill is compared with the candidate Revision and the written intent only, so upstream changes cannot be told from local ones",
                    provenance.revision, provenance.upstream_path
                ));
                Ok(None)
            }
            Err(err) => Err(err.into()),
        }
    }

    fn accepted(&self, name: &Name) -> Result<SkillTree, Failure> {
        Ok(SkillTree::read(&self.collection.skill_dir(name))?)
    }

    fn job(
        &self,
        name: &Name,
        skill: &Skill,
        inputs: Inputs,
        current: Option<SkillTree>,
    ) -> Result<Job, Failure> {
        Ok(Job {
            skill: name.clone(),
            inputs,
            current,
            intent: self.collection.intent_text(name)?,
            frontmatter: Rules::of(self.collection.manifest(), skill)
                .frontmatter
                .into_iter()
                .cloned()
                .collect(),
            guidance: None,
        })
    }

    /// Classifies a Copy or Adapt Skill whose candidate is `new`
    /// (`det(R_new)`).
    fn single(
        &self,
        name: &Name,
        skill: &Skill,
        locked: Option<&LockedSkill>,
        new: SkillTree,
        entry: Entry,
        notes: &mut Vec<String>,
    ) -> Result<Classified, Failure> {
        let agent = skill.intent().is_some();
        let new_revision = entry
            .provenance
            .first()
            .map(|provenance| provenance.revision.clone());
        let Some(locked) = locked else {
            let detail = new_revision.as_ref().map_or_else(String::new, |revision| {
                format!("new at {}", short(revision))
            });
            if agent {
                let job = self.job(
                    name,
                    skill,
                    Inputs::Adaptation {
                        base: None,
                        upstream: new,
                    },
                    None,
                )?;
                return Ok(Classified::new(
                    Status::NeedsAgent,
                    format!("{detail}; the written intent needs an agent rewrite"),
                    Some(Change::Rewrite {
                        job: Box::new(job),
                        entry,
                    }),
                ));
            }
            let diff = TreeDiff::new(&SkillTree::default(), &new, "accepted", "upstream");
            return Ok(Classified::new(
                Status::DeterministicOnly,
                detail,
                Some(Change::Replace {
                    tree: new,
                    diff,
                    entry,
                }),
            ));
        };

        let pinned = match locked.provenance.as_slice() {
            [provenance] if provenance.input.is_none() => Some(provenance),
            _ => None,
        };
        let revisions = describe_revisions(
            pinned.map(|provenance| &provenance.revision),
            new_revision.as_ref(),
        );
        let base = match pinned {
            Some(provenance) => self.pinned_view(provenance, notes, |upstream| {
                let rules = match &locked.applied {
                    Some(applied) => applied_rules(applied),
                    None => Rules::of(self.collection.manifest(), skill),
                };
                Ok(det(upstream, &rules)?)
            })?,
            None => {
                notes.push(format!(
                    "warning: two-way comparison: {LOCK_FILE} does not record one pinned upstream Skill for `{name}`"
                ));
                None
            }
        };
        let intent_changed = intent_changed(locked, &entry, agent);
        let rules_changed = rules_changed(locked, &entry);
        let accepted = self.accepted(name)?;
        // `base == new` proves that upstream changes nothing once adapted,
        // but not that the accepted Skill follows rules changed since it was
        // accepted: a rule can leave upstream as it is and still change what
        // an agent rewrite or an accepted manual edit wrote. Recording the
        // current rules is then only true when the accepted Skill is exactly
        // `det(R_new)`.
        let adapted = !rules_changed || accepted == new;
        if !intent_changed
            && ((adapted && base.as_ref() == Some(&new)) || (!agent && accepted == new))
        {
            return Ok(Classified::new(
                Status::NoOp,
                format!(
                    "no-op: {revisions} changes nothing once adapted; only the pinned Revision advances"
                ),
                Some(Change::Bump(entry)),
            ));
        }
        if !agent && base.as_ref() == Some(&accepted) {
            let diff = TreeDiff::new(&accepted, &new, "accepted", "upstream");
            return Ok(Classified::new(
                Status::DeterministicOnly,
                revisions,
                Some(Change::Replace {
                    tree: new,
                    diff,
                    entry,
                }),
            ));
        }
        let reason = if intent_changed {
            "the written intent changed"
        } else if !adapted && base.as_ref() == Some(&new) {
            "the frontmatter or file rules (D1/D2) changed since the Skill was accepted"
        } else if agent {
            "the upstream change must be merged into the agent-assisted Adaptation"
        } else if base.is_none() {
            "the accepted Skill cannot be compared with its pinned Revision"
        } else {
            "accepted manual edits must be carried over"
        };
        let job = self.job(
            name,
            skill,
            Inputs::Adaptation {
                base,
                upstream: new,
            },
            Some(accepted),
        )?;
        Ok(Classified::new(
            Status::NeedsAgent,
            format!("{revisions}; {reason}"),
            Some(Change::Rewrite {
                job: Box::new(job),
                entry,
            }),
        ))
    }

    /// Classifies a Composition whose declared inputs, post-D2 at their
    /// candidate Revisions, are `views` in declared order.
    fn composition(
        &self,
        name: &Name,
        composition: &CompositionSkill,
        locked: Option<&LockedSkill>,
        views: Vec<SkillTree>,
        entry: Entry,
        notes: &mut Vec<String>,
    ) -> Result<Classified, Failure> {
        let skill_rules = |input: &Name, declared: &FileRules| match locked
            .and_then(|locked| locked.applied.as_ref())
        {
            Some(applied) => applied.inputs.get(input).cloned().unwrap_or_default(),
            None => declared.clone(),
        };
        let pinned = |input: &Name| {
            locked.and_then(|locked| {
                locked
                    .provenance
                    .iter()
                    .find(|provenance| provenance.input.as_ref() == Some(input))
            })
        };
        let mut inputs = BTreeMap::new();
        let mut changes = Vec::new();
        for ((input, declared), new) in composition.inputs.iter().zip(views) {
            let new_revision = entry
                .provenance
                .iter()
                .find(|provenance| provenance.input.as_ref() == Some(input))
                .map(|provenance| &provenance.revision);
            let Some(provenance) = pinned(input) else {
                changes.push(format!("`{input}` added"));
                inputs.insert(input.clone(), InputRevisions::Added { new });
                continue;
            };
            let rules = skill_rules(input, &declared.files);
            let old = self.pinned_view(provenance, notes, |upstream| {
                filtered(upstream, Some(&rules))
            })?;
            if old.as_ref() != Some(&new) {
                changes.push(format!(
                    "`{input}` {}",
                    describe_revisions(Some(&provenance.revision), new_revision)
                ));
            }
            inputs.insert(input.clone(), InputRevisions::Retained { old, new });
        }
        for provenance in locked.iter().flat_map(|locked| &locked.provenance) {
            let Some(input) = provenance
                .input
                .as_ref()
                .filter(|input| !composition.inputs.contains_key(*input))
            else {
                continue;
            };
            let rules = skill_rules(input, &FileRules::default());
            let old = self.pinned_view(provenance, notes, |upstream| {
                filtered(upstream, Some(&rules))
            })?;
            changes.push(format!("`{input}` removed"));
            inputs.insert(input.clone(), InputRevisions::Removed { old });
        }

        let current = match locked {
            Some(locked) => {
                let intent_changed = intent_changed(locked, &entry, true);
                let frontmatter_changed =
                    locked.applied.as_ref().map(|applied| &applied.frontmatter)
                        != entry.applied.as_ref().map(|applied| &applied.frontmatter);
                if changes.is_empty() && !intent_changed && !frontmatter_changed {
                    return Ok(Classified::new(
                        Status::NoOp,
                        "no-op: no input changes once filtered; only the pinned Revisions advance",
                        Some(Change::Bump(entry)),
                    ));
                }
                if intent_changed {
                    changes.push("the written intent changed".to_owned());
                }
                if frontmatter_changed {
                    changes.push("the frontmatter rules (D1) changed".to_owned());
                }
                Some(self.accepted(name)?)
            }
            None => {
                changes = vec!["new: every input needs an agent rewrite".to_owned()];
                None
            }
        };
        let skill = self
            .collection
            .manifest()
            .skills
            .get(name)
            .ok_or_else(|| Failure(format!("Skill `{name}` is not declared")))?;
        let job = self.job(name, skill, Inputs::Composition(inputs), current)?;
        Ok(Classified::new(
            Status::NeedsAgent,
            changes.join(", "),
            Some(Change::Rewrite {
                job: Box::new(job),
                entry,
            }),
        ))
    }
}

/// Whether the written intent differs from the one the accepted Skill was
/// produced with. Without a record, an agent-assisted Skill is assumed to
/// need its intent applied again.
fn intent_changed(locked: &LockedSkill, entry: &Entry, agent: bool) -> bool {
    let current = entry
        .applied
        .as_ref()
        .and_then(|applied| applied.intent_hash.as_ref());
    match &locked.applied {
        Some(applied) => applied.intent_hash.as_ref() != current,
        None => agent,
    }
}

/// Whether the frontmatter (D1) or file (D2) rules differ from the ones the
/// accepted Skill was produced with. Without a record, they are assumed to.
fn rules_changed(locked: &LockedSkill, entry: &Entry) -> bool {
    fn rules(applied: Option<&AppliedInputs>) -> Option<(&[FileRules], &[FrontmatterRules])> {
        applied.map(|applied| (applied.files.as_slice(), applied.frontmatter.as_slice()))
    }
    rules(locked.applied.as_ref()) != rules(entry.applied.as_ref())
}

/// The rules recorded in `applied`.
fn applied_rules(applied: &AppliedInputs) -> Rules<'_> {
    Rules {
        files: applied.files.iter().collect(),
        frontmatter: applied.frontmatter.iter().collect(),
    }
}

/// The post-D2 view of a Composition input.
fn filtered(upstream: &SkillTree, rules: Option<&FileRules>) -> Result<SkillTree, Failure> {
    let rules = rules.into_iter().collect::<Vec<_>>();
    Ok(upstream.filtered(&FileFilter::new(&rules)?)?)
}

/// How to resolve manual edits that block `update`. `materialize --reset`
/// rebuilds only a Copy or Adapt Skill whose declared upstream Skill is
/// still the pinned one: it refuses another upstream Skill and names
/// `update`, which this note answers.
fn drift_hint(name: &Name, skill: &Skill, locked: &LockedSkill, reason: &str) -> String {
    let discard = if resettable(skill) && identity_change(skill, &locked.provenance).is_none() {
        format!("`skill-curator materialize --reset {name}` to discard them")
    } else {
        format!("restore {SKILLS_DIR}/{name}/ from the Collection's Git history to discard them")
    };
    format!(
        "{SKILLS_DIR}/{name}/: {reason}; run `skill-curator materialize --accept {name}` to keep the manual edits, or {discard}, then update again"
    )
}

/// The first hexadecimal digits of `revision`.
fn short(revision: &Revision) -> &str {
    let text = revision.as_str();
    text.get(..SHORT_REVISION).unwrap_or(text)
}

/// `old -> new`, or `at new` when they are the same Revision.
fn describe_revisions(old: Option<&Revision>, new: Option<&Revision>) -> String {
    match (old, new) {
        (Some(old), Some(new)) if old == new => format!("at {}", short(new)),
        (Some(old), Some(new)) => format!("{} -> {}", short(old), short(new)),
        (None, Some(new)) => format!("-> {}", short(new)),
        (Some(old), None) => format!("{} ->", short(old)),
        (None, None) => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn revision(digit: char) -> Revision {
        Revision::new(&digit.to_string().repeat(40)).unwrap()
    }

    #[test]
    fn only_skills_needing_attention_are_pending() {
        for status in [Status::MissingMoved, Status::Blocked, Status::Failed] {
            assert!(status.is_pending(), "{status:?}");
        }
        for status in [
            Status::Unchanged,
            Status::NoOp,
            Status::DeterministicOnly,
            Status::NeedsAgent,
        ] {
            assert!(!status.is_pending(), "{status:?}");
        }
        assert_eq!(Status::NoOp.label(), "unchanged");
        assert_eq!(Status::MissingMoved.label(), "missing/moved");
    }

    #[test]
    fn revisions_are_abbreviated() {
        let (a, b) = (revision('a'), revision('b'));
        assert_eq!(
            describe_revisions(Some(&a), Some(&b)),
            "aaaaaaaaaaaa -> bbbbbbbbbbbb"
        );
        assert_eq!(describe_revisions(Some(&a), Some(&a)), "at aaaaaaaaaaaa");
        assert_eq!(describe_revisions(None, Some(&b)), "-> bbbbbbbbbbbb");
    }

    #[test]
    fn the_table_aligns_columns_and_escapes_control_characters() {
        let skill = |name: &str, status, detail: &str, notes: Vec<String>| PlannedSkill {
            name: Name::new(name).unwrap(),
            mode: "copy",
            status,
            detail: detail.to_owned(),
            notes,
            change: None,
        };
        let plan = Plan {
            skills: vec![
                skill("a", Status::Unchanged, "at aaaaaaaaaaaa", Vec::new()),
                skill(
                    "long-name",
                    Status::Failed,
                    "see the note below",
                    vec!["bad\u{1b}[2J\nsecond line".to_owned()],
                ),
            ],
        };
        let mut out = Vec::new();
        plan.write_table(&mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "SKILL      MODE  STATUS     DETAIL\n\
             a          copy  unchanged  at aaaaaaaaaaaa\n\
             long-name  copy  failed     see the note below\n\
             long-name: bad\\u{1b}[2J\n    second line\n"
        );
        assert_eq!(plan.pending(), 1);
        let mut out = Vec::new();
        Plan::default().write_table(&mut out).unwrap();
        assert_eq!(out, b"No upstream Skill is selected.\n");
    }
}
