//! `status`: a read-only overview of the Collection, the Source cache, and
//! the Destinations, without writing anything anywhere and without contacting
//! any Source.
//!
//! - **Collection drift**: for every Skill of the Manifest, `skills/<name>/`
//!   is hashed and compared with the accepted `output_hash` in `lock.toml`
//!   (output drift: manual edits), and the declaration, D1/D2 rules, and
//!   written intent are hashed and compared with `inputs_hash` (input
//!   drift: rules or intent changed since the Skill was accepted). An
//!   entry of `lock.toml` whose Skill is no longer declared is reported
//!   for `materialize` to prune.
//! - **Cached Source state**: for every pinned upstream Skill (each
//!   Composition input apart), the pinned Revision and what the last fetch
//!   of `check` or `update` brought, read from the Source cache only
//!   ([`SourceCache::cached_state`]).
//! - **Destination drift**: what `install` would do, planned as a dry run:
//!   Skills and instruction files not installed yet, outdated, pending
//!   removal, or edited by hand in a Destination, and unmanaged files in
//!   the way.
//!
//! Every finding is a change to apply with the command it names, or an
//! item that needs the user's decision ([`Level::Attention`]).

use std::path::{Path, PathBuf};

use crate::collection::lock::{LockedSkill, Revision};
use crate::collection::manifest::{Skill, Source};
use crate::collection::{Collection, CollectionError, Entry, LOCK_FILE, SKILLS_DIR, inspect};
use crate::diff::escape_controls;
use crate::hash::{Digest, HashError};
use crate::install::{self, Item, Outcome};
use crate::materialize::{identity_change, reset_rebuilds};
use crate::safety::{HomeDir, Name, RelativePath};
use crate::source::{CachedChange, CachedState, SourceCache};

/// Where `status` reads the machine-local files from.
#[derive(Debug, Clone, Copy)]
pub struct Context<'a> {
    /// The Source cache, read without fetching.
    pub cache: &'a SourceCache,
    /// `machine.toml`; a missing file means no machine-local settings.
    pub machine_config: &'a Path,
    /// The home directory, replacing a leading `~` in Destination paths.
    pub home: &'a HomeDir,
    /// The ownership state of `install`.
    pub install_state: &'a Path,
}

/// How much a finding asks of the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    /// Nothing to do.
    Clean,
    /// A change the named command applies on its own.
    Change,
    /// An item that needs the user's decision before any command can apply
    /// it, or that could not be read.
    Attention,
}

/// What changed in the inputs of a Skill since it was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum InputChange {
    /// The declared upstream Skill (Source or upstream path) differs from
    /// the pinned one.
    Upstream,
    /// The URL of a pinned Source in `manifest.toml` differs from the one
    /// its Revision was fetched from.
    SourceUrl,
    /// The written intent changed.
    Intent,
    /// The frontmatter rules (D1) changed.
    Frontmatter,
    /// The file rules (D2) changed.
    Files,
    /// The file rules (D2) of an agent-assisted Skill (an Adapt Skill with
    /// written intent, or a Composition) changed: files they now keep need
    /// an agent rewrite.
    AgentFiles,
    /// The file rules (D2) of a Composition input changed.
    CompositionFiles,
    /// The declaration changed in a way `lock.toml` does not detail.
    Declaration,
}

impl InputChange {
    fn describe(self) -> &'static str {
        match self {
            Self::Upstream => "the declared upstream Skill (Source or upstream path)",
            Self::SourceUrl => "the URL of its Source",
            Self::Intent => "the written intent",
            Self::Frontmatter => "the frontmatter rules (D1)",
            Self::Files => "the file rules (D2)",
            Self::AgentFiles => "the file rules (D2) of an agent-assisted Skill",
            Self::CompositionFiles => "the file rules (D2) of a Composition input",
            Self::Declaration => "the declaration",
        }
    }

    /// Whether applying the change needs `update` rather than `materialize`:
    /// another upstream Skill or Source URL, or an agent rewrite.
    fn needs_update(self) -> bool {
        matches!(
            self,
            Self::Upstream
                | Self::SourceUrl
                | Self::Intent
                | Self::AgentFiles
                | Self::CompositionFiles
        )
    }
}

/// How a Skill of the Collection differs from its accepted state in
/// `lock.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SkillDrift {
    /// An upstream Skill with no accepted state yet.
    NotAccepted,
    /// A local Skill not recorded in `lock.toml` yet.
    NotRecorded,
    /// An upstream Skill without accepted state whose `skills/<name>/`
    /// exists anyway.
    Unrecorded,
    /// Output drift of an upstream Skill: `skills/<name>/` differs from the
    /// accepted output.
    ManualEdits {
        /// What differs.
        reason: String,
        /// Whether `materialize --reset` can discard the edits: a Copy or
        /// Adapt Skill whose declared upstream Skill is still the pinned
        /// one.
        resettable: bool,
    },
    /// Output drift of a local Skill: edited since it was last recorded.
    LocalEdits,
    /// `skills/<name>/` is missing, or holds a symbolic link, a special
    /// file, or a name that is not UTF-8: no command records it as it is.
    Unusable {
        /// What is wrong.
        reason: String,
        /// Whether `materialize --reset` can rebuild it: a Copy or Adapt
        /// Skill whose declared upstream Skill is still the pinned one.
        resettable: bool,
    },
    /// A Skill turned local while `lock.toml` still records the upstream
    /// provenance or inputs of its accepted state.
    TurnedLocal,
    /// Input drift: the inputs changed since the Skill was accepted.
    InputsChanged(Vec<InputChange>),
    /// The inputs changed, but `lock.toml` does not record which rules
    /// produced the accepted Skill, so the change cannot be replayed.
    RulesNotRecorded {
        /// Whether `materialize --reset` can rebuild it.
        resettable: bool,
    },
    /// `lock.toml` holds an entry for a Skill the Manifest no longer
    /// declares.
    Undeclared,
    /// The Skill could not be compared.
    Failed(String),
}

impl SkillDrift {
    /// How much the drift asks of the user.
    #[must_use]
    pub fn level(&self) -> Level {
        match self {
            Self::NotAccepted
            | Self::NotRecorded
            | Self::LocalEdits
            | Self::TurnedLocal
            | Self::Undeclared
            | Self::InputsChanged(_) => Level::Change,
            Self::Unrecorded
            | Self::ManualEdits { .. }
            | Self::Unusable { .. }
            | Self::RulesNotRecorded { .. }
            | Self::Failed(_) => Level::Attention,
        }
    }

    fn describe(&self, name: &Name) -> String {
        let dir = format!("{SKILLS_DIR}/{name}/");
        match self {
            Self::NotAccepted => {
                "not accepted yet; run `skill-curator update` to fetch and accept it".to_owned()
            }
            Self::NotRecorded => format!(
                "local Skill not recorded in {LOCK_FILE} yet; run `skill-curator materialize` to record it"
            ),
            Self::Unrecorded => format!(
                "{dir} exists but is not recorded in {LOCK_FILE}; move it away, then run `skill-curator update` to accept the upstream Skill"
            ),
            Self::ManualEdits {
                reason,
                resettable: true,
            } => format!(
                "manual edits in {dir} ({reason}); run `skill-curator materialize --accept {name}` to keep them or `skill-curator materialize --reset {name}` to discard them"
            ),
            Self::ManualEdits {
                reason,
                resettable: false,
            } => format!(
                "manual edits in {dir} ({reason}); run `skill-curator materialize --accept {name}` to keep them, or restore {dir} from the Collection's Git history to discard them"
            ),
            Self::LocalEdits => format!(
                "edited since it was recorded in {LOCK_FILE}; run `skill-curator materialize` to record the edits"
            ),
            Self::Unusable {
                reason,
                resettable: true,
            } => format!(
                "{dir} cannot be used as it is ({reason}); run `skill-curator materialize --reset {name}` to rebuild it, or repair it by hand"
            ),
            Self::Unusable {
                reason,
                resettable: false,
            } => format!(
                "{dir} cannot be used as it is ({reason}); repair it by hand, or restore it from the Collection's Git history"
            ),
            Self::TurnedLocal => format!(
                "turned local, but {LOCK_FILE} still records its upstream provenance; run `skill-curator materialize` to record it as a local Skill"
            ),
            Self::InputsChanged(changes) => {
                let what = changes
                    .iter()
                    .map(|change| change.describe())
                    .collect::<Vec<_>>()
                    .join(", ");
                let command = if changes.iter().any(|change| change.needs_update()) {
                    "skill-curator update"
                } else {
                    "skill-curator materialize"
                };
                format!(
                    "inputs changed since it was accepted: {what}; run `{command}` to apply them"
                )
            }
            Self::RulesNotRecorded { resettable: true } => format!(
                "inputs changed since it was accepted, but {LOCK_FILE} does not record which rules produced it; run `skill-curator materialize --reset {name}` to rebuild it"
            ),
            Self::RulesNotRecorded { resettable: false } => format!(
                "inputs changed since it was accepted, but {LOCK_FILE} does not record which rules produced it; run `skill-curator update` to accept it again"
            ),
            Self::Undeclared => format!(
                "recorded in {LOCK_FILE} but no longer declared in manifest.toml; run `skill-curator materialize` to remove its entry"
            ),
            Self::Failed(reason) => format!("cannot compare it: {reason}"),
        }
    }
}

/// One pinned upstream Skill, or one pinned Composition input, and what the
/// Source cache knows about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinned {
    /// The Skill.
    pub skill: Name,
    /// The Composition input; `None` for Copy and Adapt Skills.
    pub input: Option<Name>,
    /// The Source.
    pub source: Name,
    /// The Skill directory inside the Source.
    pub upstream_path: RelativePath,
    /// The pinned Revision.
    pub revision: Revision,
    /// What the cache knows, or why it could not be read.
    pub state: Result<CachedState, String>,
}

impl Pinned {
    /// How much the cached state asks of the user.
    #[must_use]
    pub fn level(&self) -> Level {
        match &self.state {
            Ok(
                CachedState::NotFetched
                | CachedState::UpToDate
                | CachedState::Fetched {
                    change: CachedChange::Unchanged,
                    ..
                },
            ) => Level::Clean,
            Ok(CachedState::Fetched {
                change: CachedChange::Changed | CachedChange::PinnedNotCached,
                ..
            }) => Level::Change,
            Ok(CachedState::Fetched {
                change: CachedChange::Missing,
                ..
            })
            | Err(_) => Level::Attention,
        }
    }

    fn describe(&self) -> String {
        let input = self
            .input
            .as_ref()
            .map(|input| format!(", input `{input}`"))
            .unwrap_or_default();
        let state = match &self.state {
            Ok(CachedState::NotFetched) => {
                "not fetched on this machine yet; run `skill-curator check` to look for updates"
                    .to_owned()
            }
            Ok(CachedState::UpToDate) => "no newer Revision fetched".to_owned(),
            Ok(CachedState::Fetched { candidate, change }) => {
                let candidate = candidate.short();
                match change {
                    CachedChange::Unchanged => {
                        format!("fetched Revision {candidate} leaves it unchanged")
                    }
                    CachedChange::Changed => format!(
                        "update fetched: Revision {candidate} changes it; run `skill-curator update` to review it"
                    ),
                    CachedChange::Missing => format!(
                        "missing at fetched Revision {candidate}; run `skill-curator check` to list nearby Skill directories"
                    ),
                    // `check` fetches the pinned Revision only while the
                    // Source still holds it; `update` compares two-way
                    // without it.
                    CachedChange::PinnedNotCached => format!(
                        "fetched Revision {candidate}, but the pinned Revision is not in the cache to compare with; run `skill-curator check` to fetch it, or `skill-curator update` to review Revision {candidate} without it if the Source no longer holds it"
                    ),
                }
            }
            Err(reason) => format!("cannot read the Source cache: {reason}"),
        };
        format!(
            "{}{input}: `{}` from Source `{}` at Revision {}: {state}",
            self.skill,
            self.upstream_path,
            self.source,
            self.revision.short()
        )
    }
}

/// One finding about the Destinations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DestinationDrift {
    /// What `install` would do at one location.
    Location(Item),
    /// The Destinations could not be compared.
    Failed(String),
}

impl DestinationDrift {
    /// How much the finding asks of the user.
    #[must_use]
    pub fn level(&self) -> Level {
        match self {
            Self::Location(item) => match item.outcome {
                Outcome::Unchanged => Level::Clean,
                Outcome::Added
                | Outcome::Updated { .. }
                | Outcome::Removed { .. }
                | Outcome::Forgotten => Level::Change,
                _ => Level::Attention,
            },
            Self::Failed(_) => Level::Attention,
        }
    }

    fn describe(&self) -> String {
        let item = match self {
            Self::Location(item) => item,
            Self::Failed(reason) => return format!("cannot compare the Destinations: {reason}"),
        };
        let location = &item.location;
        let prefix = item
            .destination
            .as_ref()
            .map(|destination| format!("{destination}: "))
            .unwrap_or_default();
        let text = match &item.outcome {
            Outcome::Added => {
                format!("{location}: not installed; run `skill-curator install`")
            }
            Outcome::Updated { .. } => {
                format!("{location}: outdated; run `skill-curator install`")
            }
            Outcome::Removed { .. } => format!(
                "{location}: no longer installed by skill-curator, pending removal; run `skill-curator install` to prune it"
            ),
            Outcome::Forgotten => format!(
                "{location}: already removed by hand; run `skill-curator install` to forget it"
            ),
            Outcome::ManualEdits {
                reason,
                removal: false,
            } => format!(
                "{location}: manual edits ({reason}); `skill-curator install` leaves it as it is; keep the edits in the Collection instead, or run `skill-curator install --force` to discard them"
            ),
            Outcome::ManualEdits {
                reason,
                removal: true,
            } => format!(
                "{location}: manual edits ({reason}) block its pending removal; run `skill-curator install --force` to delete it anyway"
            ),
            _ => return item.describe(true),
        };
        format!("{prefix}{text}")
    }
}

/// The overview `status` prints.
#[derive(Debug)]
pub struct Report {
    /// The Collection root.
    pub root: PathBuf,
    /// Every Skill of the Manifest, in Manifest order, with its drift
    /// (clean when empty), followed by every entry of `lock.toml` whose
    /// Skill is no longer declared.
    pub skills: Vec<(Name, Vec<SkillDrift>)>,
    /// Every pinned upstream Skill and Composition input.
    pub pinned: Vec<Pinned>,
    /// Enabled Destinations on this machine.
    pub enabled_destinations: usize,
    /// Every location of the enabled Destinations and every managed
    /// location `install` would prune, or why they could not be compared.
    pub destinations: Vec<DestinationDrift>,
}

impl Report {
    fn levels(&self) -> impl Iterator<Item = Level> + '_ {
        let skills = self
            .skills
            .iter()
            .flat_map(|(_, drifts)| drifts.iter().map(SkillDrift::level));
        let pinned = self.pinned.iter().map(Pinned::level);
        let destinations = self.destinations.iter().map(DestinationDrift::level);
        skills.chain(pinned).chain(destinations)
    }

    /// Number of changes the commands named in the overview apply.
    #[must_use]
    pub fn changes(&self) -> usize {
        self.levels()
            .filter(|level| *level == Level::Change)
            .count()
    }

    /// Number of items needing the user's attention.
    #[must_use]
    pub fn pending(&self) -> usize {
        self.levels()
            .filter(|level| *level == Level::Attention)
            .count()
    }

    /// Whether nothing differs anywhere.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.levels().all(|level| level == Level::Clean)
    }

    /// The overview as text, one finding per line, with control characters
    /// escaped.
    #[must_use]
    pub fn render(&self) -> String {
        let mut lines = vec![format!("Collection {}", self.root.display())];
        let declared = self
            .skills
            .iter()
            .any(|(_, drifts)| drifts.first() != Some(&SkillDrift::Undeclared));
        if !declared {
            lines.push("  no Skill is declared in manifest.toml".to_owned());
        }
        for (name, drifts) in &self.skills {
            if drifts.is_empty() {
                lines.push(format!("  {name}: clean"));
            }
            for drift in drifts {
                lines.push(finding(&format!("{name}: {}", drift.describe(name))));
            }
        }

        lines.push("Sources (as last fetched; `skill-curator check` fetches)".to_owned());
        if self.pinned.is_empty() {
            lines.push("  no upstream Skill is pinned in lock.toml".to_owned());
        }
        for pinned in &self.pinned {
            lines.push(finding(&pinned.describe()));
        }

        lines.push("Destinations".to_owned());
        let up_to_date = self
            .destinations
            .iter()
            .filter(|drift| drift.level() == Level::Clean)
            .count();
        for drift in &self.destinations {
            if drift.level() != Level::Clean {
                lines.push(finding(&drift.describe()));
            }
        }
        // Nothing is summed up about Destinations that could not be compared.
        let compared = !self
            .destinations
            .iter()
            .any(|drift| matches!(drift, DestinationDrift::Failed(_)));
        if compared {
            lines.push(if self.enabled_destinations == 0 {
                "  no Destination is enabled on this machine".to_owned()
            } else {
                format!(
                    "  {up_to_date} installed {} up to date in {} enabled {}",
                    plural(up_to_date, "location", "locations"),
                    self.enabled_destinations,
                    plural(self.enabled_destinations, "Destination", "Destinations")
                )
            });
        }

        lines.push(if self.is_clean() {
            "Clean: the Collection matches lock.toml, no fetched update is pending, and the Destinations are up to date".to_owned()
        } else {
            let changes = self.changes();
            let pending = self.pending();
            format!(
                "{changes} {} to apply, {pending} {} needing attention",
                plural(changes, "change", "changes"),
                plural(pending, "item", "items")
            )
        });
        let mut text = escape_controls(&lines.join("\n")).0;
        text.push('\n');
        text
    }
}

/// One finding, indented under its section, with any continuation lines of
/// a multi-line reason indented under the finding.
fn finding(text: &str) -> String {
    format!("  {}", text.replace('\n', "\n    "))
}

fn plural<'a>(count: usize, one: &'a str, many: &'a str) -> &'a str {
    if count == 1 { one } else { many }
}

/// Builds the overview of `collection`. Nothing is written, and no Source
/// is contacted; whatever cannot be read is reported in the overview.
#[must_use]
pub fn status(collection: &Collection, context: &Context<'_>) -> Report {
    let declared = &collection.manifest().skills;
    let undeclared = collection
        .lock()
        .skills
        .keys()
        .filter(|name| !declared.contains_key(*name))
        .map(|name| (name.clone(), vec![SkillDrift::Undeclared]));
    let skills = declared
        .iter()
        .map(|(name, skill)| (name.clone(), skill_drift(collection, name, skill)))
        .chain(undeclared)
        .collect();
    let (enabled_destinations, destinations) = destination_drift(collection, context);
    Report {
        root: collection.root().to_path_buf(),
        skills,
        pinned: pinned(collection, context.cache),
        enabled_destinations,
        destinations,
    }
}

fn skill_drift(collection: &Collection, name: &Name, skill: &Skill) -> Vec<SkillDrift> {
    let Some(locked) = collection.lock().skills.get(name) else {
        return vec![match skill {
            // `materialize` records a local Skill only when it can hash it.
            Skill::Local(_) => match output_digest(collection, name, false) {
                Ok(_) => SkillDrift::NotRecorded,
                Err(drift) => drift,
            },
            _ => match inspect(collection.root(), &[SKILLS_DIR, name.as_str()]) {
                Ok(Entry::Missing) => SkillDrift::NotAccepted,
                Ok(_) => SkillDrift::Unrecorded,
                Err(err) => SkillDrift::Failed(err.to_string()),
            },
        }];
    };
    let mut drifts = Vec::new();
    drifts.extend(output_drift(collection, name, skill, locked));
    if matches!(skill, Skill::Local(_)) {
        // The condition under which `materialize` rewrites the entry of a
        // local Skill whose files are unchanged.
        if locked.inputs_hash.is_some() || !locked.provenance.is_empty() {
            drifts.push(SkillDrift::TurnedLocal);
        }
    } else {
        drifts.extend(input_drift(collection, name, skill, locked));
    }
    drifts
}

/// The digest of `skills/<name>/`, or the drift to report when it cannot
/// be hashed. A missing directory, a symbolic link, a special file, or a
/// name that is not UTF-8 make it unusable: no command records it as it is.
/// `resettable` tells whether `materialize --reset` can rebuild it.
fn output_digest(
    collection: &Collection,
    name: &Name,
    resettable: bool,
) -> Result<Digest, SkillDrift> {
    let unusable = |reason: String| SkillDrift::Unusable { reason, resettable };
    match collection.output_digest(name) {
        Ok(digest) => Ok(digest),
        Err(CollectionError::Hash(HashError::Io { source, .. }))
            if source.kind() == std::io::ErrorKind::NotFound =>
        {
            Err(unusable("the directory is missing".to_owned()))
        }
        Err(CollectionError::Hash(
            err @ (HashError::Symlink { .. }
            | HashError::SpecialFile { .. }
            | HashError::NotADirectory { .. }
            | HashError::NonUtf8Name { .. }),
        )) => Err(unusable(err.to_string())),
        Err(err) => Err(SkillDrift::Failed(err.to_string())),
    }
}

/// Output drift: `skills/<name>/` against the accepted `output_hash`.
fn output_drift(
    collection: &Collection,
    name: &Name,
    skill: &Skill,
    locked: &LockedSkill,
) -> Option<SkillDrift> {
    let resettable = reset_rebuilds(skill, locked);
    match output_digest(collection, name, resettable) {
        Ok(digest) if digest == locked.output_hash => None,
        Ok(_) if matches!(skill, Skill::Local(_)) => Some(SkillDrift::LocalEdits),
        Ok(_) => Some(SkillDrift::ManualEdits {
            reason: format!("its files differ from the accepted output recorded in {LOCK_FILE}"),
            resettable,
        }),
        Err(drift) => Some(drift),
    }
}

/// Input drift: the declaration, D1/D2 rules, and written intent against
/// the accepted `inputs_hash`, detailed with the rules recorded in
/// `applied`, and the declared Source URLs against the pinned ones.
fn input_drift(
    collection: &Collection,
    name: &Name,
    skill: &Skill,
    locked: &LockedSkill,
) -> Option<SkillDrift> {
    let mut changes = Vec::new();
    // `update` records the current URL of a Source that moved; the URL is
    // not part of `inputs_hash`.
    let sources = &collection.manifest().sources;
    if locked.provenance.iter().any(|entry| {
        sources
            .get(&entry.source)
            .is_some_and(|source| source.url != entry.url)
    }) {
        changes.push(InputChange::SourceUrl);
    }
    let inputs_hash = match collection.inputs_digest(name) {
        Ok(digest) => digest,
        Err(err) => return Some(SkillDrift::Failed(err.to_string())),
    };
    if inputs_hash != locked.inputs_hash {
        let identity = identity_change(skill, &locked.provenance).is_some();
        if identity {
            changes.push(InputChange::Upstream);
        }
        let current = match collection.applied_inputs(name) {
            Ok(applied) => applied.unwrap_or_default(),
            Err(err) => return Some(SkillDrift::Failed(err.to_string())),
        };
        let detailed = changes.len();
        match &locked.applied {
            Some(old) => {
                let agent = matches!(skill, Skill::Composition(_)) || skill.intent().is_some();
                if old.intent_hash != current.intent_hash {
                    changes.push(InputChange::Intent);
                }
                if old.frontmatter != current.frontmatter {
                    changes.push(InputChange::Frontmatter);
                }
                if old.files != current.files {
                    // `materialize` does not run agents: files the new
                    // rules keep would reach the Skill unrewritten.
                    changes.push(if agent {
                        InputChange::AgentFiles
                    } else {
                        InputChange::Files
                    });
                }
                if old.inputs != current.inputs {
                    changes.push(InputChange::CompositionFiles);
                }
            }
            // `materialize` cannot replay rules it does not know; another
            // upstream Skill is accepted afresh by `update` instead.
            None if !identity => {
                return Some(SkillDrift::RulesNotRecorded {
                    resettable: reset_rebuilds(skill, locked),
                });
            }
            None => {}
        }
        if changes.len() == detailed && !identity {
            changes.push(InputChange::Declaration);
        }
    }
    (!changes.is_empty()).then_some(SkillDrift::InputsChanged(changes))
}

/// Every pinned upstream Skill of a declared Skill, with its cached state.
fn pinned(collection: &Collection, cache: &SourceCache) -> Vec<Pinned> {
    let manifest = collection.manifest();
    let mut pinned = Vec::new();
    for (name, skill) in &manifest.skills {
        if matches!(skill, Skill::Local(_)) {
            continue;
        }
        let Some(locked) = collection.lock().skills.get(name) else {
            continue;
        };
        for provenance in &locked.provenance {
            // The candidate is read from the cache of the Source as declared
            // now, like `check` fetches it; the pinned Revision may still be
            // in the cache of the URL it was fetched from.
            let source = manifest
                .sources
                .get(&provenance.source)
                .cloned()
                .unwrap_or_else(|| Source {
                    url: provenance.url.clone(),
                    branch: None,
                });
            let state = cache
                .cached_state(
                    &provenance.source,
                    &source,
                    &provenance.revision,
                    &provenance.url,
                    &provenance.upstream_path,
                )
                .map_err(|err| err.to_string());
            pinned.push(Pinned {
                skill: name.clone(),
                input: provenance.input.clone(),
                source: provenance.source.clone(),
                upstream_path: provenance.upstream_path.clone(),
                revision: provenance.revision.clone(),
                state,
            });
        }
    }
    pinned
}

/// What `install` would do, planned as a dry run. Skills of the Collection
/// that are not accepted are left to the Collection drift.
fn destination_drift(
    collection: &Collection,
    context: &Context<'_>,
) -> (usize, Vec<DestinationDrift>) {
    let destinations = match collection.destinations(context.machine_config, context.home) {
        Ok(destinations) => destinations,
        Err(err) => return (0, vec![DestinationDrift::Failed(err.to_string())]),
    };
    let enabled = destinations
        .iter()
        .filter(|destination| destination.enabled)
        .count();
    let options = install::Options {
        dry_run: true,
        force: false,
        switch_collection: false,
    };
    let drift = match install::install(collection, &destinations, context.install_state, options) {
        Ok(report) => report
            .items
            .into_iter()
            .filter(|item| item.destination.is_some())
            .map(DestinationDrift::Location)
            .collect(),
        Err(err) => vec![DestinationDrift::Failed(err.to_string())],
    };
    (enabled, drift)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::install::Location;

    fn name(raw: &str) -> Name {
        Name::new(raw).unwrap()
    }

    fn revision(digit: char) -> Revision {
        Revision::new(&digit.to_string().repeat(40)).unwrap()
    }

    fn pinned(state: Result<CachedState, String>) -> Pinned {
        Pinned {
            skill: name("review"),
            input: Some(name("base")),
            source: name("upstream"),
            upstream_path: RelativePath::new("skills/review").unwrap(),
            revision: revision('a'),
            state,
        }
    }

    fn location(outcome: Outcome) -> DestinationDrift {
        DestinationDrift::Location(Item {
            destination: Some(name("claude")),
            location: Location::Skill {
                name: name("review"),
                dir: PathBuf::from("/home/user/.claude/skills"),
            },
            outcome,
        })
    }

    fn report(
        skills: Vec<(Name, Vec<SkillDrift>)>,
        pinned: Vec<Pinned>,
        destinations: Vec<DestinationDrift>,
    ) -> Report {
        Report {
            root: PathBuf::from("/collection"),
            skills,
            pinned,
            enabled_destinations: 1,
            destinations,
        }
    }

    #[test]
    fn skill_drift_levels_separate_changes_from_decisions() {
        for drift in [
            SkillDrift::NotAccepted,
            SkillDrift::NotRecorded,
            SkillDrift::LocalEdits,
            SkillDrift::TurnedLocal,
            SkillDrift::InputsChanged(vec![InputChange::Intent]),
        ] {
            assert_eq!(drift.level(), Level::Change, "{drift:?}");
        }
        for drift in [
            SkillDrift::Unrecorded,
            SkillDrift::ManualEdits {
                reason: "x".to_owned(),
                resettable: true,
            },
            SkillDrift::Unusable {
                reason: "x".to_owned(),
                resettable: false,
            },
            SkillDrift::RulesNotRecorded { resettable: true },
            SkillDrift::Failed("x".to_owned()),
        ] {
            assert_eq!(drift.level(), Level::Attention, "{drift:?}");
        }
    }

    #[test]
    fn input_changes_name_the_command_that_applies_them() {
        let review = name("review");
        let rules = SkillDrift::InputsChanged(vec![InputChange::Frontmatter, InputChange::Files])
            .describe(&review);
        assert_eq!(
            rules,
            "inputs changed since it was accepted: the frontmatter rules (D1), the file rules (D2); run `skill-curator materialize` to apply them"
        );
        for change in [
            InputChange::Upstream,
            InputChange::SourceUrl,
            InputChange::Intent,
            InputChange::AgentFiles,
            InputChange::CompositionFiles,
        ] {
            let text =
                SkillDrift::InputsChanged(vec![InputChange::Files, change]).describe(&review);
            assert!(
                text.ends_with("run `skill-curator update` to apply them"),
                "{text}"
            );
        }
        let manual = SkillDrift::ManualEdits {
            reason: "why".to_owned(),
            resettable: false,
        }
        .describe(&review);
        assert!(manual.contains("--accept review"), "{manual}");
        assert!(!manual.contains("--reset"), "{manual}");

        // No command records a directory it cannot hash: neither `--accept`
        // nor a plain `materialize` is suggested.
        for resettable in [true, false] {
            let text = SkillDrift::Unusable {
                reason: "why".to_owned(),
                resettable,
            }
            .describe(&review);
            assert!(
                text.starts_with("skills/review/ cannot be used as it is (why)"),
                "{text}"
            );
            assert!(!text.contains("--accept"), "{text}");
            assert!(!text.contains("`skill-curator materialize`"), "{text}");
            assert_eq!(text.contains("--reset review"), resettable, "{text}");
        }
        let text = SkillDrift::RulesNotRecorded { resettable: true }.describe(&review);
        assert!(
            text.ends_with("run `skill-curator materialize --reset review` to rebuild it"),
            "{text}"
        );
        let text = SkillDrift::RulesNotRecorded { resettable: false }.describe(&review);
        assert!(
            text.ends_with("run `skill-curator update` to accept it again"),
            "{text}"
        );
        let text = SkillDrift::TurnedLocal.describe(&review);
        assert!(
            text.ends_with("run `skill-curator materialize` to record it as a local Skill"),
            "{text}"
        );
    }

    #[test]
    fn cached_states_are_levelled_and_described() {
        let fetched = |change| {
            pinned(Ok(CachedState::Fetched {
                candidate: revision('b'),
                change,
            }))
        };
        let cases = [
            (
                pinned(Ok(CachedState::NotFetched)),
                Level::Clean,
                "not fetched",
            ),
            (
                pinned(Ok(CachedState::UpToDate)),
                Level::Clean,
                "no newer Revision",
            ),
            (
                fetched(CachedChange::Unchanged),
                Level::Clean,
                "leaves it unchanged",
            ),
            (
                fetched(CachedChange::Changed),
                Level::Change,
                "update fetched",
            ),
            (
                fetched(CachedChange::PinnedNotCached),
                Level::Change,
                // `check` cannot fetch a Revision the Source no longer
                // holds; `update` compares without it.
                "not in the cache to compare with; run `skill-curator check` to fetch it, or `skill-curator update` to review Revision bbbbbbbbbbbb without it",
            ),
            (fetched(CachedChange::Missing), Level::Attention, "missing"),
            (pinned(Err("boom".to_owned())), Level::Attention, "boom"),
        ];
        for (entry, level, text) in cases {
            assert_eq!(entry.level(), level, "{entry:?}");
            let described = entry.describe();
            assert!(described.contains(text), "{described}");
            assert!(
                described.starts_with(
                    "review, input `base`: `skills/review` from Source `upstream` at Revision aaaaaaaaaaaa: "
                ),
                "{described}"
            );
        }
        assert!(
            fetched(CachedChange::Changed)
                .describe()
                .contains("bbbbbbbbbbbb")
        );
    }

    #[test]
    fn destination_outcomes_are_levelled() {
        assert_eq!(location(Outcome::Unchanged).level(), Level::Clean);
        for outcome in [
            Outcome::Added,
            Outcome::Updated { forced: false },
            Outcome::Removed { forced: false },
            Outcome::Forgotten,
        ] {
            assert_eq!(
                location(outcome.clone()).level(),
                Level::Change,
                "{outcome:?}"
            );
        }
        for outcome in [
            Outcome::ManualEdits {
                reason: "x".to_owned(),
                removal: false,
            },
            Outcome::Unmanaged {
                reason: "x".to_owned(),
            },
            Outcome::Unreachable {
                reason: "x".to_owned(),
            },
            Outcome::Failed {
                reason: "x".to_owned(),
            },
        ] {
            assert_eq!(
                location(outcome.clone()).level(),
                Level::Attention,
                "{outcome:?}"
            );
        }
        assert_eq!(
            DestinationDrift::Failed("x".to_owned()).level(),
            Level::Attention
        );
        assert_eq!(
            location(Outcome::Added).describe(),
            "claude: Skill `review` at /home/user/.claude/skills/review: not installed; run `skill-curator install`"
        );
    }

    #[test]
    fn a_clean_report_says_so() {
        let clean = report(
            vec![(name("review"), Vec::new())],
            vec![pinned(Ok(CachedState::UpToDate))],
            vec![location(Outcome::Unchanged)],
        );
        assert!(clean.is_clean());
        assert_eq!((clean.changes(), clean.pending()), (0, 0));
        let text = clean.render();
        assert!(text.contains("  review: clean\n"), "{text}");
        assert!(
            text.contains("  1 installed location up to date in 1 enabled Destination\n"),
            "{text}"
        );
        assert!(text.ends_with("Clean: the Collection matches lock.toml, no fetched update is pending, and the Destinations are up to date\n"), "{text}");
    }

    #[test]
    fn a_report_counts_changes_and_items_needing_attention() {
        let drifted = report(
            vec![(
                name("review"),
                vec![
                    SkillDrift::ManualEdits {
                        reason: "x".to_owned(),
                        resettable: true,
                    },
                    SkillDrift::InputsChanged(vec![InputChange::Intent]),
                ],
            )],
            vec![pinned(Ok(CachedState::Fetched {
                candidate: revision('b'),
                change: CachedChange::Changed,
            }))],
            vec![location(Outcome::Updated { forced: false })],
        );
        assert!(!drifted.is_clean());
        assert_eq!((drifted.changes(), drifted.pending()), (3, 1));
        let text = drifted.render();
        assert!(
            text.ends_with("3 changes to apply, 1 item needing attention\n"),
            "{text}"
        );
        assert!(
            text.contains("  0 installed locations up to date"),
            "{text}"
        );
    }

    #[test]
    fn continuation_lines_of_a_finding_are_indented_under_it() {
        let text = report(
            vec![(
                name("review"),
                vec![SkillDrift::Failed("one\ntwo".to_owned())],
            )],
            Vec::new(),
            vec![DestinationDrift::Failed(
                "invalid:\n- first\n- second".to_owned(),
            )],
        )
        .render();
        assert!(
            text.contains("\n  review: cannot compare it: one\n    two\n"),
            "{text}"
        );
        assert!(
            text.contains(
                "\n  cannot compare the Destinations: invalid:\n    - first\n    - second\n"
            ),
            "{text}"
        );
        // Destinations that could not be compared are not summed up.
        assert!(!text.contains("enabled"), "{text}");
    }

    #[test]
    fn control_characters_from_sources_are_escaped() {
        let text = report(
            Vec::new(),
            vec![pinned(Err("bad\u{1b}[31m".to_owned()))],
            Vec::new(),
        )
        .render();
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(text.contains("bad\\u{1b}[31m"), "{text}");
    }
}
