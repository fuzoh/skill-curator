//! Atomic persistence of one accepted Skill: `skills/<name>/`, then
//! `lock.toml`, then `ATTRIBUTION.md`.

use crate::adaptation::SkillTree;
use crate::collection::lock::{Lock, LockedSkill};
use crate::collection::{
    Collection, Entry as DirEntry, LOCK_FILE, SKILLS_DIR, attribution, inspect, load_lock,
};
use crate::materialize::swap_skill;
use crate::safety::Name;

use super::UpdateError;
use super::plan::Entry;

/// Writes accepted updates into a Collection, one Skill at a time.
#[derive(Debug)]
pub(super) struct Persister<'a> {
    collection: &'a Collection,
    lock: Lock,
}

impl<'a> Persister<'a> {
    pub(super) fn new(collection: &'a Collection) -> Self {
        // Read again from disk before each Skill is persisted.
        Self {
            collection,
            lock: Lock::default(),
        }
    }

    /// Records the update of Skill `name` described by `entry`, replacing
    /// `skills/<name>/` with `tree` when given, or keeping it when the
    /// update only advances the pinned Revisions.
    ///
    /// `lock.toml` is read again first, and only the entry of `name` is
    /// changed in it, so what another command recorded during a long review
    /// (such as `materialize --accept` of another Skill) is kept.
    ///
    /// Either the Skill directory and its `lock.toml` entry are both
    /// written, or neither is: when `lock.toml` cannot be written, the
    /// previous Skill directory is put back. `ATTRIBUTION.md` is
    /// regenerated last when the provenance changed.
    ///
    /// # Errors
    ///
    /// Returns [`UpdateError::Changed`] when `skills/<name>/` no longer holds
    /// the state the update was planned from (manual edits are never
    /// overwritten), [`UpdateError::Write`] or [`UpdateError::Collection`]
    /// when the Skill cannot be written (it is then left as it was, unless
    /// [`crate::adaptation::AdaptationError::Restore`] says otherwise),
    /// and [`UpdateError::Attribution`] when only `ATTRIBUTION.md` failed.
    pub(super) fn persist(
        &mut self,
        name: &Name,
        tree: Option<&SkillTree>,
        entry: &Entry,
    ) -> Result<(), UpdateError> {
        self.lock = load_lock(&self.collection.root().join(LOCK_FILE))?;
        self.check_unchanged(name, entry)?;
        let swapped = tree
            .map(|tree| swap_skill(self.collection, name, tree))
            .transpose()
            .map_err(UpdateError::Write)?;
        let previous = match self.record(name, swapped.is_some(), entry) {
            Ok(previous) => previous,
            Err(err) => {
                if let Some(swapped) = swapped {
                    swapped
                        .rollback()
                        .map_err(|err| UpdateError::Write(err.into()))?;
                }
                return Err(err);
            }
        };
        if let Some(swapped) = swapped {
            swapped.commit();
        }
        if previous.is_none_or(|previous| previous.provenance != entry.provenance) {
            attribution::write(self.collection.root(), &self.lock)
                .map_err(UpdateError::Attribution)?;
        }
        Ok(())
    }

    /// Fails unless `skills/<name>/` is still the accepted output the update
    /// starts from, or still absent for a Skill not accepted yet.
    fn check_unchanged(&self, name: &Name, entry: &Entry) -> Result<(), UpdateError> {
        let unchanged = match &entry.previous {
            Some(previous) => self
                .collection
                .output_digest(name)
                .is_ok_and(|digest| digest == *previous),
            None => matches!(
                inspect(self.collection.root(), &[SKILLS_DIR, name.as_str()]),
                Ok(DirEntry::Missing)
            ),
        };
        let recorded = self.lock.skills.get(name).map(|locked| &locked.output_hash);
        if unchanged && recorded == entry.previous.as_ref() {
            Ok(())
        } else {
            Err(UpdateError::Changed { name: name.clone() })
        }
    }

    /// Writes the `lock.toml` entry of `name`, hashing `skills/<name>/` when
    /// it was `replaced`. Returns the previous entry; on failure, the lock
    /// is left as it was.
    fn record(
        &mut self,
        name: &Name,
        replaced: bool,
        entry: &Entry,
    ) -> Result<Option<LockedSkill>, UpdateError> {
        let output_hash = if replaced {
            self.collection.output_digest(name)?
        } else {
            entry
                .previous
                .clone()
                .ok_or_else(|| UpdateError::Changed { name: name.clone() })?
        };
        let previous = self.lock.skills.insert(
            name.clone(),
            LockedSkill {
                output_hash,
                inputs_hash: entry.inputs_hash.clone(),
                provenance: entry.provenance.clone(),
                applied: entry.applied.clone(),
            },
        );
        if let Err(err) = self.lock.write(self.collection.root()) {
            match &previous {
                Some(previous) => self.lock.skills.insert(name.clone(), previous.clone()),
                None => self.lock.skills.remove(name),
            };
            return Err(err.into());
        }
        Ok(previous)
    }
}
