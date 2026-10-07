// Copyright 2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

//! History retention and durable state for `kk shallow`.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;

use crate::backend::BackendError;
use crate::backend::BackendResult;
use crate::backend::CommitId;
use crate::git::GitRefKind;
use crate::git::tracking_ref_name;
use crate::git_backend::GitBackend;
use crate::object_id::ObjectId as _;
use crate::op_store::OperationId;
use crate::patch;
use crate::repo::ReadonlyRepo;
use crate::repo::Repo as _;
use crate::store::Store;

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
    pub to_prune: BTreeSet<CommitId>,
    /// Commits whose snapshots must survive collection.
    pub retained: BTreeSet<CommitId>,
    /// Retained commits whose parents are cut.
    pub boundaries: BTreeSet<CommitId>,
}

impl ShallowPlan {
    /// Finds patch inputs that can be affected by the planned edge cuts.
    pub fn patch_candidates(
        &self,
        history: &BTreeMap<CommitId, HistoryEntry>,
    ) -> BTreeSet<CommitId> {
        let mut children = BTreeMap::<_, Vec<_>>::new();
        for id in &self.retained {
            for parent in &history[id].parents {
                if self.retained.contains(parent) {
                    children.entry(parent).or_default().push(id);
                }
            }
        }
        let mut candidates = self.boundaries.clone();
        let mut pending: Vec<_> = self.boundaries.iter().collect();
        let mut seen = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id) {
                continue;
            }
            if history[id].parents.len() > 1 {
                candidates.insert(id.clone());
            }
            pending.extend(children.get(id).into_iter().flatten().copied());
        }
        candidates
    }

    /// Computes retention without assuming timestamps are topologically ordered.
    pub fn calculate(
        history: &BTreeMap<CommitId, HistoryEntry>,
        immutable: &BTreeSet<CommitId>,
        remote_covered: &BTreeSet<CommitId>,
        pinned: &BTreeSet<CommitId>,
        cutoff: Option<i64>,
    ) -> Self {
        Self::calculate_with_removals(
            history,
            immutable,
            remote_covered,
            pinned,
            cutoff,
            &BTreeSet::new(),
        )
    }

    fn calculate_with_removals(
        history: &BTreeMap<CommitId, HistoryEntry>,
        immutable: &BTreeSet<CommitId>,
        remote_covered: &BTreeSet<CommitId>,
        pinned: &BTreeSet<CommitId>,
        cutoff: Option<i64>,
        forgotten: &BTreeSet<CommitId>,
    ) -> Self {
        let mut immutable_heads = immutable.clone();
        immutable_heads.retain(|id| !forgotten.contains(id));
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
        let to_prune = history
            .keys()
            .filter(|id| !retained.contains(*id))
            .cloned()
            .collect();
        Self {
            to_prune,
            retained,
            boundaries,
        }
    }
}

/// The view, pins and cuts computed together for preview and publication.
pub struct RepositoryPlan {
    /// History to collect and preserve.
    pub history: ShallowPlan,
    /// Replacement view, without forgotten refs or their obsolete graph heads.
    pub view: crate::op_store::View,
    /// Native tracking refs and their expected values, for idempotent removal.
    pub forget: BTreeMap<String, Option<String>>,
}

impl RepositoryPlan {
    /// Publication evidence and immutable configuration refer to the old view.
    /// Only surviving references may pin the resulting projection.
    pub fn calculate(
        repo: &ReadonlyRepo,
        history: &BTreeMap<CommitId, HistoryEntry>,
        immutable: &BTreeSet<CommitId>,
        extra_pins: &BTreeSet<CommitId>,
        cutoff: Option<i64>,
    ) -> io::Result<Self> {
        let git = crate::git::get_git_backend(repo.store())
            .map_err(io::Error::other)?
            .git_repo();
        let mut view = repo.view().clone();
        let mut remote_heads = BTreeSet::new();
        let mut forgotten = BTreeSet::new();
        let mut forget = BTreeMap::new();
        for (remote, refs) in &repo.view().store_view().remote_views {
            if remote.as_str() == crate::git::LEGACY_LOCAL_GIT_REMOTE_NAME.as_str() {
                continue;
            }
            for (kind, targets) in [
                (GitRefKind::Bookmark, &refs.bookmarks),
                (GitRefKind::Tag, &refs.tags),
            ] {
                for (name, target) in targets {
                    remote_heads.extend(target.target.present_adds().cloned());
                    if target.is_tracked() {
                        continue;
                    }
                    forgotten.extend(target.target.present_adds().cloned());
                    let symbol = name.to_remote_symbol(remote);
                    let key = tracking_ref_name(kind, symbol);
                    let expected = tracking_target(&git, key.as_str(), target)?;
                    forget.insert(key.as_str().to_owned(), expected);
                    let absent = crate::op_store::RemoteRef::absent();
                    match kind {
                        GitRefKind::Bookmark => view.set_remote_bookmark(symbol, absent),
                        GitRefKind::Tag => view.set_remote_tag(symbol, absent),
                    }
                    view.store_view_mut().git_refs.remove(&key);
                }
            }
        }
        let covered = ancestors(history, remote_heads);
        for id in &forgotten {
            view.remove_head(id);
        }
        let pinned = view
            .all_referenced_commit_ids()
            .chain(extra_pins)
            .cloned()
            .collect();
        let plan = ShallowPlan::calculate_with_removals(
            history, immutable, &covered, &pinned, cutoff, &forgotten,
        );
        let mut next = view.store_view().clone();
        if !forgotten.is_empty() {
            // Recompute visible tips, including retained bases below removed tips.
            // Hidden local versions are protected by the journal, never made visible.
            let visible = ancestors(history, repo.view().heads().iter().cloned());
            next.head_ids = visible.intersection(&plan.retained).cloned().collect();
            for id in visible.intersection(&plan.retained) {
                for parent in &history[id].parents {
                    next.head_ids.remove(parent);
                }
            }
            if next.head_ids.is_empty() {
                next.head_ids.insert(repo.store().root_commit_id().clone());
            }
        }
        Ok(Self {
            history: plan,
            view: next,
            forget,
        })
    }
}

fn tracking_target(
    git: &gix::Repository,
    name: &str,
    target: &crate::op_store::RemoteRef,
) -> io::Result<Option<String>> {
    let Some(reference) = git.try_find_reference(name).map_err(io::Error::other)? else {
        return Ok(None);
    };
    let oid = reference
        .try_id()
        .ok_or_else(|| io::Error::other("Symbolic tracking ref"))?;
    let commit = crate::git::resolve_git_ref_to_commit_id(&reference, None);
    if !target
        .target
        .present_adds()
        .any(|id| commit.is_some_and(|oid| id.as_bytes() == oid.as_bytes()))
    {
        return Err(io::Error::other(format!(
            "Tracking ref {name} differs from the recorded target. Fetch it before shallow."
        )));
    }
    Ok(Some(oid.to_string()))
}

/// Saves patch inputs before a maintenance journal publishes shallow edges.
pub async fn preserve_patches(
    store: &Arc<Store>,
    index: Option<&dyn crate::index::Index>,
    backend: &GitBackend,
    candidates: &BTreeSet<CommitId>,
) -> BackendResult<()> {
    let mut temporary_index = index
        .is_none()
        .then(|| crate::default_index::DefaultMutableIndex::for_store(store));
    let mut patches = Vec::new();
    let mut roots = Vec::new();
    let progress = store.progress().start(
        "Preserving boundary patches",
        "commits",
        Some(candidates.len() as u64),
    );
    for id in candidates {
        let commit = store.get_commit_async(id).await?;
        let baseline = match index {
            Some(index) => patch::capture(&commit, index).await?,
            None => {
                patch::capture_with_store_index(&commit, temporary_index.as_mut().unwrap()).await?
            }
        };
        roots.extend(baseline.object_ids(store.commit_id_length())?);
        patches.push((id, baseline));
        progress.advance(1);
    }
    drop(progress);
    crate::git_backend::tree_objects(&backend.git_repo(), roots)?;
    for (id, baseline) in patches {
        baseline.save(backend, id)?;
    }
    Ok(())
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
    collect_history_cancellable(repo, pins, || Ok(())).await
}

pub(crate) async fn collect_history_cancellable(
    repo: &ReadonlyRepo,
    pins: &BTreeSet<CommitId>,
    check: impl Fn() -> BackendResult<()>,
) -> BackendResult<BTreeMap<CommitId, HistoryEntry>> {
    check()?;
    let mut pending: Vec<_> = repo
        .index()
        .all_heads_for_gc()
        .map_err(|err| crate::backend::BackendError::Other(err.into()))?
        .collect();
    pending.extend(repo.view().all_referenced_commit_ids().cloned());
    pending.extend(pins.iter().cloned());
    if let Some(backend) = repo.store().backend().downcast_ref::<GitBackend>() {
        pending.extend(backend.legacy_history_roots()?);
    }
    let mut history = BTreeMap::new();
    let progress = repo
        .store()
        .progress()
        .start("Scanning history", "commits", None);
    while let Some(id) = pending.pop() {
        check()?;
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
        progress.advance(1);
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
    /// Indexed heads whose pre-fetch ancestry must remain reachable.
    pub fn heads(&self) -> &BTreeSet<CommitId> {
        &self.heads
    }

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
        write_boundary_ids(backend.git_repo_path(), &boundaries).map_err(|err| wrap(err.into()))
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

fn write_boundary_ids(path: &Path, boundaries: &BTreeSet<CommitId>) -> io::Result<()> {
    let path = path.join("shallow");
    if boundaries.is_empty() {
        return match fs::remove_file(path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        };
    }
    let contents: String = boundaries.iter().map(|id| id.hex() + "\n").collect();
    atomic_write(&path, contents.as_bytes())
}

/// Reconnects boundaries whose complete raw ancestry is available locally.
/// The caller holds the maintenance lock and an active unshallow journal.
pub fn reconnect_complete_boundaries(backend: &GitBackend) -> BackendResult<()> {
    let wrap = |err| BackendError::Other(err);
    let path = backend.git_repo_path();
    let mut boundaries = read_boundary_ids(path).map_err(|err| wrap(err.into()))?;
    if boundaries.is_empty() {
        return Ok(());
    }
    let git = gix::open(path).map_err(|err| wrap(err.into()))?;
    let mut complete = HashMap::new();
    let mut restored = Vec::new();
    for id in &boundaries {
        let oid = gix::ObjectId::from_bytes_or_panic(id.as_bytes());
        if oid.kind() != git.object_hash() {
            return Err(wrap(format!("Invalid shallow boundary {oid}").into()));
        }
        if complete_history(backend, &git, oid, &mut complete)? {
            restored.push(id.clone());
        }
    }
    if !restored.is_empty() {
        for id in restored {
            boundaries.remove(&id);
        }
        write_boundary_ids(path, &boundaries).map_err(|err| wrap(err.into()))?;
    }
    Ok(())
}

type TypedObject = (gix::ObjectId, gix::objs::Kind);

fn complete_history(
    backend: &GitBackend,
    git: &gix::Repository,
    boundary: gix::ObjectId,
    complete: &mut HashMap<TypedObject, bool>,
) -> BackendResult<bool> {
    use gix::objs::Kind;
    use gix::objs::tree::EntryKind;

    let wrap = |err| BackendError::Other(err);
    let root = (boundary, Kind::Commit);
    // Finish a node only after its dependencies. Avoid recursion on long histories.
    let mut pending = vec![(root, None::<Vec<TypedObject>>)];
    while let Some((node @ (id, kind), children)) = pending.pop() {
        if complete.contains_key(&node) {
            continue;
        }
        if let Some(children) = children {
            complete.insert(node, children.iter().all(|child| complete[child]));
            continue;
        }
        let Some(object) = git.try_find_object(id).map_err(|err| wrap(err.into()))? else {
            complete.insert(node, false);
            continue;
        };
        if object.kind != kind
            || gix::objs::compute_hash(id.kind(), kind, &object.data)
                .map_err(|err| wrap(err.into()))?
                != id
        {
            return Err(wrap(format!("Invalid {kind} object {id}").into()));
        }
        let mut children = Vec::new();
        match kind {
            Kind::Commit => {
                let commit = object.try_to_commit_ref().map_err(|err| wrap(err.into()))?;
                children.extend(commit.parents().map(|id| (id, Kind::Commit)));
                children.push((commit.tree(), Kind::Tree));
                let id = CommitId::from_bytes(id.as_bytes());
                children.extend(
                    backend
                        .snapshot_tree_ids(git, &id)?
                        .into_iter()
                        .map(|id| (id, Kind::Tree)),
                );
            }
            Kind::Tree => {
                let tree = object.into_tree();
                for entry in tree.decode().map_err(|err| wrap(err.into()))?.entries {
                    let kind = match entry.mode.kind() {
                        EntryKind::Commit => continue, // Submodule objects belong to another repository.
                        EntryKind::Tree => Kind::Tree,
                        _ => Kind::Blob,
                    };
                    children.push((entry.oid.to_owned(), kind));
                }
            }
            Kind::Blob => {}
            Kind::Tag => unreachable!(),
        }
        if children.is_empty() {
            complete.insert(node, true);
        } else {
            let next = pending.len();
            pending.extend(children.iter().map(|child| (*child, None)));
            pending.insert(next, (node, Some(children)));
        }
    }
    Ok(complete[&root])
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

pub use jj_git_backend::history::HistoryGraph;
pub use jj_git_backend::history::ShallowState;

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
    /// Tracking refs to forget locally. Older journals never removed refs.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub forget: BTreeMap<String, Option<String>>,
    /// Replacement operation with the projected view and root operation as parent.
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
    #[serde(alias = "discarded")]
    pub to_prune: BTreeSet<CommitId>,
    /// Saved original patch baselines required to publish or resume this cut.
    #[serde(default, with = "commit_ids")]
    pub patch_commits: BTreeSet<CommitId>,
    /// All registered workspaces.
    pub workspaces: Vec<ShallowWorkspace>,
    /// Object storage bytes before collection.
    pub bytes_before: u64,
}

impl ShallowJournal {
    /// A retry may find some or all of the refs already deleted.
    pub fn remove_tracking_refs(&self, backend: &GitBackend) -> io::Result<()> {
        let git = backend.git_repo();
        for (name, expected) in &self.forget {
            if !crate::git::is_tracking_ref(name) {
                return Err(io::Error::other("Invalid shallow tracking ref"));
            }
            if let Some(reference) = git
                .try_find_reference(name.as_str())
                .map_err(io::Error::other)?
            {
                if expected.is_none() || &reference.try_id().map(|id| id.to_string()) != expected {
                    return Err(io::Error::other(format!(
                        "Tracking ref changed during shallow: {name}"
                    )));
                }
                reference.delete().map_err(io::Error::other)?;
            }
        }
        Ok(())
    }

    /// Checkpoints staged owner metadata before publishing native projections.
    pub fn save_with_owner(
        &self,
        repo_path: &Path,
        owner: Option<&crate::metadata::MetadataSession>,
    ) -> io::Result<()> {
        if let Some(owner) = owner {
            let _lock = owner.lock_filesystem().map_err(io::Error::other)?;
            owner
                .prepare_filesystem(&serde_json::to_vec(&OwnerShallow {
                    kind: "shallow-history".to_owned(),
                    version: 1,
                    journal: self.clone(),
                })?)
                .map_err(io::Error::other)?;
            self.save(repo_path)
        } else {
            self.save(repo_path)
        }
    }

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

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OwnerShallow {
    kind: String,
    version: u32,
    journal: ShallowJournal,
}

/// Reads the authoritative pending journal without resuming or publishing it.
pub(crate) fn owner_journal(
    owner: &crate::metadata::MetadataSession,
) -> io::Result<Option<ShallowJournal>> {
    let Some(pending) = owner.pending_preparation().map_err(io::Error::other)? else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_slice(&pending.intent)?;
    if value.get("kind").and_then(serde_json::Value::as_str) != Some("shallow-history") {
        return Ok(None);
    }
    let intent: OwnerShallow = serde_json::from_value(value)?;
    if intent.version != 1 {
        return Err(io::Error::other(
            "Unsupported owner shallow checkpoint version",
        ));
    }
    Ok(Some(intent.journal))
}

/// Restores shadow metadata only for an explicit shallow retry under the owner's
/// exclusive maintenance lock. The CLI then replays the normal journal sequence.
pub(crate) fn resume_owner_shallow(
    repo_path: &Path,
    owner: &crate::metadata::MetadataSession,
) -> io::Result<()> {
    let _lock = owner.lock_filesystem().map_err(io::Error::other)?;
    let journal = owner_journal(owner)?
        .ok_or_else(|| io::Error::other("Missing owner shallow checkpoint"))?;
    let pending = owner
        .pending_preparation()
        .map_err(io::Error::other)?
        .ok_or_else(|| io::Error::other("Missing owner shallow checkpoint"))?;
    owner
        .resume_preparation(pending.token)
        .map_err(io::Error::other)?;
    journal.save(repo_path)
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
        assert_eq!(plan.to_prune, BTreeSet::from([id(1), id(2), id(3)]));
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
        assert!(plan.to_prune.is_empty());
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
        assert_eq!(plan.to_prune, BTreeSet::from([id(2), id(4), id(5)]));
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
        assert_eq!(plan.to_prune, BTreeSet::from([id(2)]));
        assert_eq!(plan.boundaries, BTreeSet::from([id(3), id(5)]));
        assert!(plan.retained.contains(&id(4)));
        assert!(plan.retained.contains(&id(6)));
    }

    #[test]
    fn retains_merge_parent_edges_independently() {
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
        assert!(!plan.retained.contains(&id(3)));
        assert_eq!(plan.to_prune, BTreeSet::from([id(1), id(3)]));
        assert_eq!(plan.boundaries, BTreeSet::from([id(2), id(4)]));
    }

    #[test]
    fn graph_restores_one_merge_edge_without_rewriting_objects() {
        use testutils::git;
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("store")).unwrap();
        let git = git::init_bare(dir.path().join("store/git"));
        let p = git::add_commit(&git, "refs/heads/p", "p", b"p", "p", &[]);
        let q = git::add_commit(&git, "refs/heads/q", "q", b"q", "q", &[]);
        let m = git::add_commit(
            &git,
            "refs/heads/m",
            "m",
            b"m",
            "m",
            &[p.commit_id, q.commit_id],
        );
        let p_id = CommitId::from_bytes(p.commit_id.as_bytes());
        let q_id = CommitId::from_bytes(q.commit_id.as_bytes());
        let m_id = CommitId::from_bytes(m.commit_id.as_bytes());
        let mut state = ShallowState::default();
        let mut retained = BTreeSet::from([p_id, m_id.clone()]);
        state.set_retained(&git, &retained).unwrap();
        assert_eq!(
            state.graph.as_ref().unwrap().missing[&m_id.hex()],
            BTreeSet::from([q_id.hex()])
        );
        state.save(dir.path()).unwrap();
        state.write_git_boundaries(git.path()).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("store/type")).unwrap(),
            HistoryGraph::STORE_TYPE
        );
        let mut state = ShallowState::load(dir.path()).unwrap();
        let generation = state.graph.as_ref().unwrap().generation;
        state.set_retained(&git, &retained).unwrap();
        assert_eq!(state.graph.as_ref().unwrap().generation, generation);
        retained.insert(q_id);
        state.set_retained(&git, &retained).unwrap();
        assert!(state.graph.as_ref().unwrap().missing.is_empty());
        assert_eq!(state.graph.as_ref().unwrap().generation, generation + 1);
        state.write_git_boundaries(git.path()).unwrap();
        assert!(!git.path().join("shallow").exists());
        assert_eq!(
            git.find_commit(m.commit_id)
                .unwrap()
                .parent_ids()
                .map(|id| id.detach())
                .collect::<Vec<_>>(),
            vec![p.commit_id, q.commit_id]
        );
    }

    #[test]
    fn native_reconciliation_preserves_partial_merge_and_ignores_incidental_parent() {
        use testutils::git;
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        fs::create_dir(&store).unwrap();
        let settings = crate::git_backend::GitBackendSettings {
            git_executable: "git".into(),
            write_change_id_header: false,
            user_name: "Test".into(),
            user_email: "test@example.com".into(),
        };
        drop(GitBackend::init_internal(&settings, &store, gix::hash::Kind::Sha1).unwrap());
        let git = git::open(store.join("git"));
        let p = git::add_commit(&git, "refs/heads/p", "p", b"p", "p", &[]);
        let q = git::add_commit(&git, "refs/heads/q", "q", b"q", "q", &[]);
        let m = git::add_commit(
            &git,
            "refs/heads/m",
            "m",
            b"m",
            "m",
            &[p.commit_id, q.commit_id],
        );
        git.find_reference("refs/heads/p")
            .unwrap()
            .delete()
            .unwrap();
        git.find_reference("refs/heads/q")
            .unwrap()
            .delete()
            .unwrap();
        let retained = BTreeSet::from([
            CommitId::from_bytes(p.commit_id.as_bytes()),
            CommitId::from_bytes(m.commit_id.as_bytes()),
        ]);
        let mut state = ShallowState::default();
        state.set_retained(&git, &retained).unwrap();
        state.save(dir.path()).unwrap();
        state.write_git_boundaries(git.path()).unwrap();
        let original = state.graph.as_ref().unwrap().missing.clone();

        // The object is available, but no ref reaches it independently.
        let backend = GitBackend::load(&settings, &store).unwrap();
        assert!(!state.reconcile_native_history(&backend).unwrap());
        assert_eq!(state.graph.as_ref().unwrap().missing, original);

        // A successful native unshallow removes the boundary. Only then may the
        // formerly missing parent join the independently validated graph.
        fs::remove_file(git.path().join("shallow")).unwrap();
        let fresh = GitBackend::load(&settings, &store).unwrap();
        assert!(state.reconcile_native_history(&fresh).unwrap());
        assert!(state.graph.as_ref().unwrap().missing.is_empty());
    }

    #[test]
    fn graph_rejects_unknown_versions_and_invalid_edges() {
        let mut graph = HistoryGraph {
            version: 3,
            generation: 0,
            native: BTreeSet::new(),
            missing: BTreeMap::new(),
        };
        assert!(graph.validate().is_err());
        graph.version = 2;
        graph
            .missing
            .insert(id(1).hex(), BTreeSet::from([id(1).hex()]));
        assert!(graph.validate().is_err());
        graph
            .missing
            .insert(id(1).hex(), BTreeSet::from(["invalid".to_owned()]));
        assert!(graph.validate().is_err());
    }

    #[test]
    fn old_prune_journal_remains_recoverable() {
        let value = serde_json::json!({
            "old_operation": "01".repeat(64),
            "new_operation": "02".repeat(64),
            "boundaries": ["03".repeat(20)],
            "retained": ["03".repeat(20)],
            "discarded": ["04".repeat(20)],
            "workspaces": [],
            "bytes_before": 4096
        });
        let journal: ShallowJournal = serde_json::from_value(value).unwrap();
        assert_eq!(
            journal.to_prune,
            BTreeSet::from([CommitId::from_bytes(&[4; 20])])
        );
        let output = serde_json::to_value(&journal).unwrap();
        assert!(output.get("discarded").is_none());
        assert_eq!(output["to_prune"], serde_json::json!(["04".repeat(20)]));
    }

    #[test]
    fn old_discard_records_are_not_preserved() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("shallow-state"),
            br#"{"discarded":["obsolete"],"graph":null}"#,
        )
        .unwrap();
        let state = ShallowState::load(dir.path()).unwrap();
        assert!(state.graph.is_none());
        state.save(dir.path()).unwrap();
        assert_eq!(
            fs::read_to_string(dir.path().join("shallow-state")).unwrap(),
            "{}"
        );
        fs::write(
            dir.path().join("shallow-state"),
            br#"{"graph":{"version":99,"generation":0,"missing":{}}}"#,
        )
        .unwrap();
        assert!(ShallowState::load(dir.path()).is_err());
    }
}

use jj_git_backend::history::commit_ids;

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
