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

/// Records in `collection` the update of Skill `name` described by `entry`,
/// replacing `skills/<name>/` with `tree` when given, or keeping it when the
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
    collection: &Collection,
    name: &Name,
    tree: Option<&SkillTree>,
    entry: &Entry,
) -> Result<(), UpdateError> {
    let mut lock = load_lock(&collection.root().join(LOCK_FILE))?;
    check_unchanged(collection, &lock, name, entry)?;
    let swapped = tree
        .map(|tree| swap_skill(collection, name, tree))
        .transpose()
        .map_err(UpdateError::Write)?;
    let previous = match record(collection, &mut lock, name, swapped.is_some(), entry) {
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
        attribution::write(collection.root(), &lock).map_err(UpdateError::Attribution)?;
    }
    Ok(())
}

/// Fails unless `skills/<name>/` is still the accepted output the update
/// starts from, or still absent for a Skill not accepted yet.
fn check_unchanged(
    collection: &Collection,
    lock: &Lock,
    name: &Name,
    entry: &Entry,
) -> Result<(), UpdateError> {
    let unchanged = match &entry.previous {
        Some(previous) => collection
            .output_digest(name)
            .is_ok_and(|digest| digest == *previous),
        None => matches!(
            inspect(collection.root(), &[SKILLS_DIR, name.as_str()]),
            Ok(DirEntry::Missing)
        ),
    };
    let recorded = lock.skills.get(name).map(|locked| &locked.output_hash);
    if unchanged && recorded == entry.previous.as_ref() {
        Ok(())
    } else {
        Err(UpdateError::Changed { name: name.clone() })
    }
}

/// Writes the `lock.toml` entry of `name` into `lock`, hashing
/// `skills/<name>/` when it was `replaced`, and returns the previous entry.
fn record(
    collection: &Collection,
    lock: &mut Lock,
    name: &Name,
    replaced: bool,
    entry: &Entry,
) -> Result<Option<LockedSkill>, UpdateError> {
    let output_hash = if replaced {
        collection.output_digest(name)?
    } else {
        entry
            .previous
            .clone()
            .ok_or_else(|| UpdateError::Changed { name: name.clone() })?
    };
    let previous = lock.skills.insert(
        name.clone(),
        LockedSkill {
            output_hash,
            inputs_hash: entry.inputs_hash.clone(),
            provenance: entry.provenance.clone(),
            applied: entry.applied.clone(),
        },
    );
    lock.write(collection.root())?;
    Ok(previous)
}
