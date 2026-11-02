// Copyright 2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

//! History retention and durable state for `kk shallow`.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::backend::BackendError;
use crate::backend::BackendResult;
use crate::backend::CommitId;
use crate::git_backend::GitBackend;
use crate::object_id::ObjectId as _;
use crate::op_store::OperationId;
use crate::repo::ReadonlyRepo;
use crate::repo::Repo as _;

/// A commit's inputs to the retention calculation.
#[derive(Clone, Debug)]
pub struct HistoryEntry {
    /// Parents after applying any existing shallow boundary.
    pub parents: Vec<CommitId>,
    /// Committer timestamp in milliseconds since the Unix epoch.
    pub timestamp: i64,
}

/// A complete retention decision. Retained snapshots must remain complete.
#[derive(Clone, Debug, Default)]
pub struct ShallowPlan {
    /// Commits whose objects may be removed.
    pub discarded: BTreeSet<CommitId>,
    /// Commits whose snapshots must survive collection.
    pub retained: BTreeSet<CommitId>,
    /// Retained commits whose parents are cut.
    pub boundaries: BTreeSet<CommitId>,
}

impl ShallowPlan {
    /// Computes retention without assuming timestamps are topologically ordered.
    pub fn calculate(
        history: &BTreeMap<CommitId, HistoryEntry>,
        immutable: &BTreeSet<CommitId>,
        remote_covered: &BTreeSet<CommitId>,
        pinned: &BTreeSet<CommitId>,
        cutoff: Option<i64>,
    ) -> Self {
        let mut immutable_heads = immutable.clone();
        for id in immutable {
            if let Some(entry) = history.get(id) {
                for parent in &entry.parents {
                    immutable_heads.remove(parent);
                }
            }
        }
        let candidates: BTreeSet<_> = history
            .iter()
            .filter(|(id, entry)| {
                cutoff.is_none_or(|cutoff| entry.timestamp < cutoff)
                    && immutable.contains(*id)
                    && remote_covered.contains(*id)
            })
            .map(|(id, _)| id.clone())
            .collect();
        let protected: BTreeSet<_> = history
            .keys()
            .filter(|id| {
                !candidates.contains(*id) || pinned.contains(*id) || immutable_heads.contains(*id)
            })
            .cloned()
            .collect();
        let mut retained = protected.clone();
        for id in &protected {
            if !immutable.contains(id) || !remote_covered.contains(id) {
                retained.extend(history[id].parents.iter().cloned());
            }
        }
        // A Git shallow boundary cuts every parent edge. Preserve the whole
        // parent group whenever one of its edges still connects retained commits.
        loop {
            let mut parents = BTreeSet::new();
            for id in &retained {
                let entry = &history[id];
                if entry.parents.iter().any(|parent| retained.contains(parent)) {
                    parents.extend(entry.parents.iter().cloned());
                }
            }
            let old_len = retained.len();
            retained.extend(parents);
            if retained.len() == old_len {
                break;
            }
        }
        let boundaries = retained
            .iter()
            .filter(|id| {
                history[*id]
                    .parents
                    .iter()
                    .any(|parent| !retained.contains(parent))
            })
            .cloned()
            .collect();
        let discarded = history
            .keys()
            .filter(|id| !retained.contains(*id))
            .cloned()
            .collect();
        Self {
            discarded,
            retained,
            boundaries,
        }
    }
}

/// Reads all indexed history, including hidden commits protected by old operations.
pub async fn collect_history(
    repo: &ReadonlyRepo,
) -> BackendResult<BTreeMap<CommitId, HistoryEntry>> {
    collect_history_with_pins(repo, &BTreeSet::new()).await
}

/// Includes externally pinned commits even when they are not indexed heads.
pub async fn collect_history_with_pins(
    repo: &ReadonlyRepo,
    pins: &BTreeSet<CommitId>,
) -> BackendResult<BTreeMap<CommitId, HistoryEntry>> {
    let mut pending: Vec<_> = repo
        .index()
        .all_heads_for_gc()
        .map_err(|err| crate::backend::BackendError::Other(err.into()))?
        .collect();
    pending.extend(repo.view().all_referenced_commit_ids().cloned());
    pending.extend(pins.iter().cloned());
    let mut history = BTreeMap::new();
    while let Some(id) = pending.pop() {
        if id == *repo.store().root_commit_id() || history.contains_key(&id) {
            continue;
        }
        let commit = repo.store().get_commit(&id)?;
        let parents: Vec<_> = commit
            .parent_ids()
            .iter()
            .filter(|id| *id != repo.store().root_commit_id())
            .cloned()
            .collect();
        pending.extend(parents.iter().cloned());
        history.insert(
            id,
            HistoryEntry {
                parents,
                timestamp: commit.committer().timestamp.timestamp.0,
            },
        );
    }
    Ok(history)
}

/// Computes ancestors in the already available graph, respecting shallow roots.
pub fn ancestors(
    history: &BTreeMap<CommitId, HistoryEntry>,
    heads: impl IntoIterator<Item = CommitId>,
) -> BTreeSet<CommitId> {
    let mut pending: Vec<_> = heads.into_iter().collect();
    let mut seen = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if seen.insert(id.clone())
            && let Some(entry) = history.get(&id)
        {
            pending.extend(entry.parents.iter().cloned());
        }
    }
    seen
}

/// The available graph before a time-limited history fetch.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreBaseline {
    #[serde(with = "commit_ids")]
    heads: BTreeSet<CommitId>,
    #[serde(with = "commit_ids")]
    boundaries: BTreeSet<CommitId>,
}

impl RestoreBaseline {
    /// Captures visible and hidden indexed history before Git can shorten it.
    pub fn capture(repo: &ReadonlyRepo) -> BackendResult<Self> {
        let heads = repo
            .index()
            .all_heads_for_gc()
            .map_err(|err| BackendError::Other(err.into()))?
            .chain(repo.view().all_referenced_commit_ids().cloned())
            .filter(|id| id != repo.store().root_commit_id())
            .collect();
        let backend = crate::git::get_git_backend(repo.store())
            .map_err(|err| BackendError::Other(err.into()))?;
        let boundaries = read_boundary_ids(backend.git_repo_path())
            .map_err(|err| BackendError::Other(err.into()))?;
        Ok(Self { heads, boundaries })
    }

    /// Unions the original parent edges with Git's newly fetched graph.
    pub fn preserve(&self, backend: &GitBackend) -> BackendResult<()> {
        let wrap = |err| BackendError::Other(err);
        let mut boundaries =
            read_boundary_ids(backend.git_repo_path()).map_err(|err| wrap(err.into()))?;
        let mut introduced: BTreeSet<_> =
            boundaries.difference(&self.boundaries).cloned().collect();
        if introduced.is_empty() {
            return Ok(());
        }
        let repo = gix::open(backend.git_repo_path()).map_err(|err| wrap(err.into()))?;
        let mut pending: Vec<_> = self.heads.iter().cloned().collect();
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id.clone()) || self.boundaries.contains(&id) {
                continue;
            }
            boundaries.remove(&id);
            introduced.remove(&id);
            if introduced.is_empty() {
                break;
            }
            let commit = repo
                .find_commit(gix::ObjectId::from_bytes_or_panic(id.as_bytes()))
                .map_err(|err| wrap(err.into()))?;
            pending.extend(
                commit
                    .parent_ids()
                    .map(|id| CommitId::from_bytes(id.as_bytes())),
            );
        }
        // A newly fetched commit can attach to older snapshots we already had,
        // even though Git marked it shallow because of the requested date.
        for id in introduced {
            let commit = repo
                .find_commit(gix::ObjectId::from_bytes_or_panic(id.as_bytes()))
                .map_err(|err| wrap(err.into()))?;
            if commit
                .parent_ids()
                .all(|parent| seen.contains(&CommitId::from_bytes(parent.as_bytes())))
            {
                boundaries.remove(&id);
            }
        }
        let path = backend.git_repo_path().join("shallow");
        if boundaries.is_empty() {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(wrap(err.into())),
            }
        } else {
            let contents = boundaries
                .iter()
                .map(|id| id.hex() + "\n")
                .collect::<String>();
            atomic_write(&path, contents.as_bytes()).map_err(|err| wrap(err.into()))?;
        }
        Ok(())
    }

    /// Includes successful fetches in the baseline for the next remote or retry.
    pub fn advance(&mut self, backend: &GitBackend) -> BackendResult<()> {
        let wrap = |err| BackendError::Other(err);
        let repo = gix::open(backend.git_repo_path()).map_err(|err| wrap(err.into()))?;
        let refs = repo.references().map_err(|err| wrap(err.into()))?;
        for reference in refs.all().map_err(|err| wrap(err.into()))? {
            let mut reference = reference.map_err(|err| wrap(err.into()))?;
            if let Ok(commit) = reference.peel_to_commit() {
                self.heads
                    .insert(CommitId::from_bytes(commit.id.as_bytes()));
            }
        }
        self.boundaries =
            read_boundary_ids(backend.git_repo_path()).map_err(|err| wrap(err.into()))?;
        Ok(())
    }
}

fn read_boundary_ids(git_path: &Path) -> io::Result<BTreeSet<CommitId>> {
    let contents = match fs::read_to_string(git_path.join("shallow")) {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(err) => return Err(err),
    };
    contents
        .lines()
        .map(|line| {
            CommitId::try_from_hex(line)
                .filter(|id| matches!(id.as_bytes().len(), 20 | 32))
                .ok_or_else(|| io::Error::other("Invalid shallow boundary commit ID"))
        })
        .collect()
}

/// Repository-wide record of history deliberately removed by this command.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShallowState {
    /// The union of commits removed by completed or recovering shallow operations.
    #[serde(with = "commit_ids")]
    pub discarded: BTreeSet<CommitId>,
}

impl ShallowState {
    /// Reads the record. An absent record leaves ordinary shallow clones unaffected.
    pub fn load(repo_path: &Path) -> io::Result<Self> {
        match fs::read(repo_path.join("shallow-state")) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err),
        }
    }

    /// Atomically persists the record before any corresponding objects are deleted.
    pub fn save(&self, repo_path: &Path) -> io::Result<()> {
        atomic_write(&repo_path.join("shallow-state"), &serde_json::to_vec(self)?)
    }

    /// Stops protecting commits whose complete snapshots have been restored.
    pub fn reconcile_restored(&mut self, backend: &GitBackend) -> BackendResult<bool> {
        let git_repo = backend.git_repo();
        let mut restored = BTreeSet::new();
        for id in &self.discarded {
            let oid = gix::ObjectId::from_bytes_or_panic(id.as_bytes());
            if git_repo
                .try_find_object(oid)
                .map_err(|err| crate::backend::BackendError::Other(err.into()))?
                .is_some()
            {
                restored.insert(id.clone());
            }
        }
        if restored.is_empty() {
            return Ok(false);
        }
        backend.validate_snapshots(&restored)?;
        self.discarded.retain(|id| !restored.contains(id));
        Ok(true)
    }
}

/// A workspace whose operation baseline participates in maintenance.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ShallowWorkspace {
    /// Absolute workspace root.
    pub path: PathBuf,
    /// Workspace name as recorded in the repository view.
    pub name: String,
    /// Baseline before maintenance; no files are checked out by maintenance.
    #[serde(with = "operation_id")]
    pub old_operation: OperationId,
}

/// Durable, idempotent maintenance intent, written before publishing any changes.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ShallowJournal {
    /// Original operation head.
    #[serde(with = "operation_id")]
    pub old_operation: OperationId,
    /// Replacement operation with the same view and root operation as parent.
    #[serde(with = "operation_id")]
    pub new_operation: OperationId,
    /// Complete boundary set, including existing boundaries.
    #[serde(with = "commit_ids")]
    pub boundaries: BTreeSet<CommitId>,
    /// All protected snapshots, including hidden mutable commits.
    #[serde(with = "commit_ids")]
    pub retained: BTreeSet<CommitId>,
    /// Commits removed by this maintenance operation.
    #[serde(with = "commit_ids")]
    pub discarded: BTreeSet<CommitId>,
    /// All registered workspaces.
    pub workspaces: Vec<ShallowWorkspace>,
    /// Object storage bytes before collection.
    pub bytes_before: u64,
}

impl ShallowJournal {
    /// Reads an interrupted maintenance intent, if present.
    pub fn load(repo_path: &Path) -> io::Result<Option<Self>> {
        match fs::read(repo_path.join("shallow-journal")) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(io::Error::other),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Records the complete intent before changing boundaries or operation heads.
    pub fn save(&self, repo_path: &Path) -> io::Result<()> {
        atomic_write(
            &repo_path.join("shallow-journal"),
            &serde_json::to_vec(self)?,
        )
    }
}

/// Writes and syncs a replacement file in its destination directory.
pub fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing parent directory"))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

/// Counts object storage bytes without following symbolic links.
pub fn storage_bytes(path: &Path) -> io::Result<u64> {
    let mut total = 0;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        let meta = entry.metadata()?;
        if entry.file_type()?.is_dir() {
            total += storage_bytes(&entry.path())?;
        } else if entry.file_type()?.is_file() {
            total += meta.len();
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> CommitId {
        CommitId::from_bytes(&[n; 20])
    }

    #[test]
    fn cuts_all_merge_parents_at_immutable_head() {
        let history = BTreeMap::from([
            (
                id(1),
                HistoryEntry {
                    parents: vec![],
                    timestamp: 1,
                },
            ),
            (
                id(2),
                HistoryEntry {
                    parents: vec![id(1)],
                    timestamp: 2,
                },
            ),
            (
                id(3),
                HistoryEntry {
                    parents: vec![id(1)],
                    timestamp: 3,
                },
            ),
            (
                id(4),
                HistoryEntry {
                    parents: vec![id(2), id(3)],
                    timestamp: 100,
                },
            ),
        ]);
        let all = history.keys().cloned().collect();
        let plan = ShallowPlan::calculate(&history, &all, &all, &BTreeSet::from([id(4)]), None);
        assert_eq!(plan.discarded, BTreeSet::from([id(1), id(2), id(3)]));
        assert_eq!(plan.boundaries, BTreeSet::from([id(4)]));
    }

    #[test]
    fn protects_unpublished_mutable_and_clock_skew() {
        let history = BTreeMap::from([
            (
                id(1),
                HistoryEntry {
                    parents: vec![],
                    timestamp: 100,
                },
            ),
            (
                id(2),
                HistoryEntry {
                    parents: vec![id(1)],
                    timestamp: 1,
                },
            ),
            (
                id(3),
                HistoryEntry {
                    parents: vec![id(2)],
                    timestamp: 2,
                },
            ),
            (
                id(4),
                HistoryEntry {
                    parents: vec![id(3)],
                    timestamp: 3,
                },
            ),
        ]);
        let immutable = BTreeSet::from([id(1), id(2), id(3)]);
        let covered = BTreeSet::from([id(1), id(2)]);
        let plan =
            ShallowPlan::calculate(&history, &immutable, &covered, &BTreeSet::new(), Some(100));
        assert!(plan.discarded.is_empty());
        assert_eq!(plan.retained.len(), 4);
    }

    #[test]
    fn preserves_retained_edges_under_clock_skew() {
        let history = BTreeMap::from([
            (
                id(1),
                HistoryEntry {
                    parents: vec![],
                    timestamp: 100,
                },
            ),
            (
                id(2),
                HistoryEntry {
                    parents: vec![id(1)],
                    timestamp: 1,
                },
            ),
            (
                id(3),
                HistoryEntry {
                    parents: vec![id(2)],
                    timestamp: 100,
                },
            ),
            (
                id(4),
                HistoryEntry {
                    parents: vec![],
                    timestamp: 1,
                },
            ),
            (
                id(5),
                HistoryEntry {
                    parents: vec![id(4)],
                    timestamp: 1,
                },
            ),
            (
                id(6),
                HistoryEntry {
                    parents: vec![id(5)],
                    timestamp: 100,
                },
            ),
        ]);
        let all = history.keys().cloned().collect();
        let plan = ShallowPlan::calculate(&history, &all, &all, &BTreeSet::new(), Some(100));
        assert_eq!(plan.discarded, BTreeSet::from([id(2), id(4), id(5)]));
        assert_eq!(plan.boundaries, BTreeSet::from([id(3), id(6)]));
        assert!(plan.retained.contains(&id(1)));
    }

    #[test]
    fn default_preserves_branch_heads_pins_and_mutable_bases() {
        let history: BTreeMap<_, _> = [
            (1, vec![]),
            (2, vec![id(1)]),
            (3, vec![id(2)]),
            (4, vec![id(3)]),
            (5, vec![id(2)]),
            (6, vec![id(3)]),
        ]
        .into_iter()
        .map(|(n, parents)| {
            (
                id(n),
                HistoryEntry {
                    parents,
                    timestamp: i64::MAX,
                },
            )
        })
        .collect();
        let immutable = (1..=5).map(id).collect();
        let pinned = BTreeSet::from([id(1)]);
        let plan = ShallowPlan::calculate(&history, &immutable, &immutable, &pinned, None);
        assert_eq!(plan.discarded, BTreeSet::from([id(2)]));
        assert_eq!(plan.boundaries, BTreeSet::from([id(3), id(5)]));
        assert!(plan.retained.contains(&id(4)));
        assert!(plan.retained.contains(&id(6)));
    }

    #[test]
    fn retains_whole_merge_parent_groups_until_stable() {
        let history: BTreeMap<_, _> = [
            (1, vec![]),
            (2, vec![id(1)]),
            (3, vec![id(1)]),
            (4, vec![id(2), id(3)]),
            (5, vec![id(4)]),
        ]
        .into_iter()
        .map(|(n, parents)| {
            (
                id(n),
                HistoryEntry {
                    parents,
                    timestamp: 1,
                },
            )
        })
        .collect();
        let all = history.keys().cloned().collect();
        let pinned = BTreeSet::from([id(2), id(4)]);
        let plan = ShallowPlan::calculate(&history, &all, &all, &pinned, None);
        assert!(plan.retained.contains(&id(3)));
        assert_eq!(plan.discarded, BTreeSet::from([id(1)]));
        assert_eq!(plan.boundaries, BTreeSet::from([id(2), id(3)]));
    }

    #[test]
    fn state_is_cumulative_and_malformed_state_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = ShallowState::load(dir.path()).unwrap();
        assert!(state.discarded.is_empty());
        state.discarded.insert(id(1));
        state.save(dir.path()).unwrap();
        let mut state = ShallowState::load(dir.path()).unwrap();
        state.discarded.insert(id(2));
        state.save(dir.path()).unwrap();
        assert_eq!(
            ShallowState::load(dir.path()).unwrap().discarded,
            BTreeSet::from([id(1), id(2)])
        );
        fs::write(
            dir.path().join("shallow-state"),
            br#"{"discarded":["invalid"]}"#,
        )
        .unwrap();
        assert!(ShallowState::load(dir.path()).is_err());
    }
}

mod commit_ids {
    use std::collections::BTreeSet;

    use serde::Deserialize as _;
    use serde::Serialize as _;

    use crate::backend::CommitId;
    use crate::object_id::ObjectId as _;
    pub fn serialize<S: serde::Serializer>(
        ids: &BTreeSet<CommitId>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        ids.iter()
            .map(|id| id.hex())
            .collect::<Vec<_>>()
            .serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<BTreeSet<CommitId>, D::Error> {
        Vec::<String>::deserialize(deserializer)?
            .into_iter()
            .map(|s| {
                CommitId::try_from_hex(&s)
                    .filter(|id| matches!(id.as_bytes().len(), 20 | 32))
                    .ok_or_else(|| serde::de::Error::custom("invalid shallow commit ID"))
            })
            .collect()
    }
}

mod operation_id {
    use serde::Deserialize as _;
    use serde::Serialize as _;

    use crate::object_id::ObjectId as _;
    use crate::op_store::OperationId;
    pub fn serialize<S: serde::Serializer>(
        id: &OperationId,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        id.hex().serialize(serializer)
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<OperationId, D::Error> {
        OperationId::try_from_hex(String::deserialize(deserializer)?)
            .ok_or_else(|| serde::de::Error::custom("invalid shallow operation ID"))
    }
}
