// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Native module history maintenance, checkpointed by the owning repository.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

use serde::Deserialize;
use serde::Serialize;

use super::managed::ManagedModules;
use super::managed_working_copy::ManagedModuleWorkingCopy;
use crate::backend::CommitId;
use crate::git::get_git_backend;
use crate::git_backend::GitBackend;
use crate::lfs::RetainedObjects;
use crate::metadata::Identity;
use crate::metadata::MetadataSession;
use crate::metadata::ROOT;
use crate::object_id::ObjectId as _;
use crate::repo::ReadonlyRepo;
use crate::repo::Repo as _;
use crate::settings::UserSettings;
use crate::shallow::HistoryEntry;
use crate::shallow::ShallowPlan;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    module: Identity,
    retained: Vec<String>,
    #[serde(alias = "discarded")]
    to_prune: Vec<String>,
    #[serde(default)]
    patch_commits: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    kind: String,
    version: u32,
    #[serde(default)]
    cutoff: Option<i64>,
    entries: Vec<Entry>,
}

fn pending(owner: &MetadataSession) -> io::Result<Option<Journal>> {
    let Some(preparation) = owner.pending_preparation().map_err(io::Error::other)? else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_slice(&preparation.intent)?;
    if value.get("kind").and_then(serde_json::Value::as_str) != Some("shallow-modules") {
        return Ok(None);
    }
    let journal: Journal = serde_json::from_value(value)?;
    if !matches!(journal.version, 1 | 2) {
        return Err(io::Error::other(
            "Unsupported module shallow checkpoint version",
        ));
    }
    Ok(Some(journal))
}

/// Recognizes maintenance without applying projections or publishing metadata.
pub fn is_pending(owner: &MetadataSession) -> io::Result<bool> {
    Ok(pending(owner)?.is_some())
}

/// Returns the original time limit for the root phase after module recovery.
/// Old checkpoints do not record the cutoff and can only finish their own phase.
pub fn resume_cutoff(owner: &MetadataSession) -> io::Result<Option<Option<i64>>> {
    Ok(pending(owner)?
        .filter(|journal| journal.version == 2)
        .map(|journal| journal.cutoff))
}

/// Restores staged history only for an explicit retry under the owner lock.
pub(crate) fn resume(owner: &MetadataSession) -> io::Result<()> {
    let _lock = owner.lock_filesystem().map_err(io::Error::other)?;
    pending(owner)?.ok_or_else(|| io::Error::other("Missing module shallow checkpoint"))?;
    let preparation = owner
        .pending_preparation()
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("Missing module shallow checkpoint"))?;
    owner
        .resume_preparation(preparation.token)
        .map(|_| ())
        .map_err(io::Error::other)
}

/// Plans all registered modules before projecting boundaries or deleting objects.
/// Callers hold the owner's exclusive maintenance lock; publication remains with
/// the root command. Preview reads raw Git history without importing KK extras.
pub async fn collect(
    repo: &ReadonlyRepo,
    repository: &Path,
    settings: &UserSettings,
    cutoff: Option<i64>,
    dry_run: bool,
) -> io::Result<(usize, usize)> {
    let owner = repo
        .loader()
        .owner_metadata()
        .ok_or_else(|| io::Error::other("Module shallow requires an owner"))?;
    let registry = ManagedModules::new(repository.to_owned(), ROOT, owner.clone());
    let journal = if let Some(journal) = pending(owner)? {
        if dry_run {
            return Err(io::Error::other(
                "Cannot preview interrupted shallow maintenance",
            ));
        }
        journal
    } else {
        let global = owner.scope(ROOT, ROOT);
        let workspaces = global
            .record_keys("workspace-names", b"")
            .map_err(io::Error::other)?
            .into_iter()
            .map(|key| {
                Identity::try_from(key).map_err(|_| io::Error::other("Invalid workspace identity"))
            })
            .collect::<io::Result<Vec<_>>>()?;
        let mut modules = BTreeMap::new();
        for key in global
            .object_keys("modules", b"")
            .map_err(io::Error::other)?
        {
            let id =
                Identity::try_from(key).map_err(|_| io::Error::other("Invalid module identity"))?;
            modules.insert(id, registry.get(id)?);
        }
        if modules.is_empty() {
            return Ok((0, 0));
        }
        let root_backend = get_git_backend(repo.store()).map_err(io::Error::other)?;
        let mut objects = BTreeMap::from([(ROOT, RetainedObjects::scan(root_backend)?)]);
        let parents: BTreeSet<_> = modules.values().map(|module| module.parent).collect();
        let mut plans = Vec::new();
        while !modules.is_empty() {
            let ready = modules
                .iter()
                .filter_map(|(id, module)| objects.contains_key(&module.parent).then_some(*id))
                .collect::<Vec<_>>();
            if ready.is_empty() {
                return Err(io::Error::other("Invalid module parent graph"));
            }
            for id in ready {
                let module = modules.remove(&id).unwrap();
                let store = registry
                    .load_store(id, settings)
                    .map_err(io::Error::other)?;
                let backend = get_git_backend(&store).map_err(io::Error::other)?;
                let git = backend.git_repo();
                let mut pins = BTreeSet::new();
                for workspace in &workspaces {
                    if let Some(pin) =
                        ManagedModuleWorkingCopy::saved_commit(&owner.scope(id, *workspace))
                            .map_err(io::Error::other)?
                    {
                        pins.insert(pin);
                    }
                }
                for pin in &objects[&module.parent].submodule_pins {
                    if pin.as_bytes().len() == git.object_hash().len_in_bytes()
                        && git
                            .try_find_object(
                                gix::ObjectId::try_from(pin.as_bytes())
                                    .map_err(io::Error::other)?,
                            )
                            .map_err(io::Error::other)?
                            .is_some()
                    {
                        pins.insert(pin.clone());
                    }
                }
                let remote = registry
                    .repository_scope(id)
                    .records("remote-heads", b"")
                    .map_err(io::Error::other)?
                    .into_iter()
                    .map(|(_, bytes)| CommitId::new(bytes))
                    .collect::<BTreeSet<_>>();
                pins.extend(remote.iter().cloned());
                let mut seeds = pins.clone();
                seeds.extend(backend.legacy_history_roots().map_err(io::Error::other)?);
                for reference in git
                    .references()
                    .map_err(io::Error::other)?
                    .all()
                    .map_err(io::Error::other)?
                {
                    let mut reference = reference.map_err(io::Error::other)?;
                    let name = reference.name().as_bstr().to_vec();
                    if name.starts_with(GitBackend::PATCH_REF_NAMESPACE.as_bytes()) {
                        continue;
                    }
                    let commit = match reference.peel_to_commit() {
                        Ok(commit) => CommitId::from_bytes(commit.id.as_bytes()),
                        Err(_) if name.starts_with(b"refs/tags/") => continue,
                        Err(err) => return Err(io::Error::other(err)),
                    };
                    seeds.insert(commit.clone());
                    if !name.starts_with(b"refs/jj/") {
                        pins.insert(commit);
                    }
                }
                let history = history(backend, seeds)?;
                let covered = crate::shallow::ancestors(&history, remote);
                let plan = ShallowPlan::calculate(&history, &covered, &covered, &pins, cutoff);
                backend
                    .validate_snapshots(&plan.retained)
                    .map_err(io::Error::other)?;
                if parents.contains(&id) {
                    objects.insert(id, RetainedObjects::scan(backend)?);
                }
                if !plan.to_prune.is_empty() {
                    let mut state = backend.history_state().map_err(io::Error::other)?.clone();

                    state
                        .set_retained(&git, &plan.retained)
                        .map_err(io::Error::other)?;
                    let patch_commits = plan.patch_candidates(&history);
                    if !dry_run {
                        crate::shallow::preserve_patches(&store, None, backend, &patch_commits)
                            .await
                            .map_err(io::Error::other)?;
                    }
                    let entry = Entry {
                        module: id,
                        retained: plan.retained.iter().map(|id| id.hex()).collect(),
                        to_prune: plan.to_prune.iter().map(|id| id.hex()).collect(),
                        patch_commits: patch_commits.iter().map(|id| id.hex()).collect(),
                    };
                    plans.push((store.clone(), state, plan.to_prune, entry));
                }
            }
        }
        let mut entries = Vec::new();
        for (store, state, to_prune, entry) in plans {
            if !dry_run {
                get_git_backend(&store)
                    .map_err(io::Error::other)?
                    .save_history_state(&state)
                    .map_err(io::Error::other)?;
                get_git_backend(&store)
                    .map_err(io::Error::other)?
                    .discard_legacy_history_roots(&to_prune)
                    .map_err(io::Error::other)?;
            }
            entries.push(entry);
        }
        let journal = Journal {
            kind: "shallow-modules".to_owned(),
            version: 2,
            cutoff,
            entries,
        };
        if !dry_run && !journal.entries.is_empty() {
            let _lock = owner.lock_filesystem().map_err(io::Error::other)?;
            owner
                .prepare_filesystem(&serde_json::to_vec(&journal)?)
                .map_err(io::Error::other)?;
        }
        journal
    };
    let removed = journal
        .entries
        .iter()
        .map(|entry| entry.to_prune.len())
        .sum();
    if !dry_run {
        for entry in &journal.entries {
            let store = registry
                .load_store(entry.module, settings)
                .map_err(io::Error::other)?;
            let backend = get_git_backend(&store).map_err(io::Error::other)?;
            let parse = |ids: &[String]| {
                ids.iter()
                    .map(|id| {
                        CommitId::try_from_hex(id)
                            .filter(|id| id.as_bytes().len() == store.commit_id_length())
                            .ok_or_else(|| io::Error::other("Invalid module shallow commit"))
                    })
                    .collect::<io::Result<BTreeSet<_>>>()
            };
            crate::patch::verify_saved(backend, &parse(&entry.patch_commits)?)
                .map_err(io::Error::other)?;
            let retained = parse(&entry.retained)?;
            let to_prune = parse(&entry.to_prune)?;
            backend
                .validate_snapshots(&retained)
                .map_err(io::Error::other)?;
            backend
                .history_state()
                .map_err(io::Error::other)?
                .write_git_boundaries(backend.git_repo_path())?;
            // Exact-fetch refs are derived retention projections, not user refs.
            let git = backend.git_repo();
            for reference in git
                .references()
                .map_err(io::Error::other)?
                .prefixed("refs/jj/submodules/")
                .map_err(io::Error::other)?
            {
                let mut reference = reference.map_err(io::Error::other)?;
                let commit = reference.peel_to_commit().map_err(io::Error::other)?;
                if to_prune.contains(&CommitId::from_bytes(commit.id.as_bytes())) {
                    reference.delete().map_err(io::Error::other)?;
                }
            }
            drop(git);
            // Reopen after changing the native shallow projection.
            let fresh = registry
                .load_store(entry.module, settings)
                .map_err(io::Error::other)?;
            get_git_backend(&fresh)
                .map_err(io::Error::other)?
                .gc_snapshots_after_shallow(&retained.into_iter().collect::<Vec<_>>(), &to_prune)
                .await
                .map_err(io::Error::other)?;
        }
    }
    Ok((journal.entries.len(), removed))
}

fn history(
    backend: &GitBackend,
    seeds: BTreeSet<CommitId>,
) -> io::Result<BTreeMap<CommitId, HistoryEntry>> {
    let git = backend.git_repo();
    let state = backend.history_state().map_err(io::Error::other)?;
    let boundaries = git.shallow_commits().map_err(io::Error::other)?;
    let mut pending = seeds.into_iter().collect::<Vec<_>>();
    let mut history = BTreeMap::new();
    while let Some(id) = pending.pop() {
        // A later fetch can restore a previously pruned commit and a checkout
        // can pin it again. Only missing edges, not historical discard records,
        // determine which available parents participate in this plan.
        if history.contains_key(&id) {
            continue;
        }
        let oid = gix::ObjectId::try_from(id.as_bytes()).map_err(io::Error::other)?;
        let commit = git.find_commit(oid).map_err(io::Error::other)?;
        let mut parents = commit
            .parent_ids()
            .map(|id| CommitId::from_bytes(id.as_bytes()))
            .collect::<Vec<_>>();
        if let Some(graph) = &state.graph {
            if let Some(missing) = graph.missing.get(&id.hex()) {
                parents.retain(|parent| !missing.contains(&parent.hex()));
            }
        } else if boundaries.as_ref().is_some_and(|ids| ids.contains(&oid)) {
            parents.clear();
        }
        let timestamp = commit
            .time()
            .map_err(io::Error::other)?
            .seconds
            .saturating_mul(1000);
        pending.extend(parents.iter().cloned());
        history.insert(id, HistoryEntry { parents, timestamp });
    }
    Ok(history)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_module_prune_journal_remains_recoverable() {
        let value = serde_json::json!({
            "kind": "shallow-modules", "version": 1,
            "entries": [{
                "module": [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1],
                "retained": ["03".repeat(20)],
                "discarded": ["04".repeat(20)]
            }]
        });
        let journal: Journal = serde_json::from_value(value).unwrap();
        assert_eq!(journal.entries[0].to_prune, vec!["04".repeat(20)]);
        let output = serde_json::to_value(&journal).unwrap();
        assert!(output["entries"][0].get("discarded").is_none());
        assert_eq!(
            output["entries"][0]["to_prune"],
            serde_json::json!(["04".repeat(20)])
        );
    }
}
