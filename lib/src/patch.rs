// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Saved comparison inputs for displaying patches without restoring history.

use std::sync::Arc;

use serde::Deserialize;
use serde::Serialize;

use crate::backend::BackendError;
use crate::backend::BackendResult;
use crate::backend::CommitId;
use crate::backend::TreeId;
use crate::commit::Commit;
use crate::conflict_labels::ConflictLabels;
use crate::default_index::DefaultMutableIndex;
use crate::git::get_git_backend;
use crate::git_backend::GitBackend;
use crate::index::Index;
use crate::index::MutableIndex as _;
use crate::merge::Merge;
use crate::merged_tree::MergedTree;
use crate::object_id::ObjectId as _;
use crate::store::Store;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TreeSnapshot {
    pub trees: Vec<String>,
    pub labels: Vec<String>,
}

impl TreeSnapshot {
    pub fn from_tree(tree: &MergedTree) -> Self {
        Self {
            trees: tree.tree_ids().iter().map(|id| id.hex()).collect(),
            labels: tree.labels().as_slice().to_vec(),
        }
    }

    pub fn load(&self, store: &Arc<Store>) -> BackendResult<MergedTree> {
        self.validate(store.commit_id_length())?;
        let trees = self
            .trees
            .iter()
            .map(|id| parse_tree(id, store.commit_id_length()))
            .collect::<BackendResult<Vec<_>>>()?;
        Ok(MergedTree::new(
            store.clone(),
            Merge::from_vec(trees),
            ConflictLabels::from_vec(self.labels.clone()),
        ))
    }

    pub fn validate(&self, hash_len: usize) -> BackendResult<()> {
        if self.trees.is_empty() || self.trees.len().is_multiple_of(2) {
            return Err(invalid("Invalid snapshot tree merge"));
        }
        if !self.labels.is_empty()
            && (self.trees.len() == 1 || self.labels.len() != self.trees.len())
        {
            return Err(invalid("Invalid snapshot conflict labels"));
        }
        for id in &self.trees {
            parse_tree(id, hash_len)?;
        }
        Ok(())
    }
}

fn invalid(message: impl Into<String>) -> BackendError {
    BackendError::Other(message.into().into())
}

fn parse_tree(hex: &str, hash_len: usize) -> BackendResult<TreeId> {
    TreeId::try_from_hex(hex)
        .filter(|id| id.as_bytes().len() == hash_len && id.hex() == hex)
        .ok_or_else(|| invalid("Invalid patch tree ID"))
}

/// Original comparison tree and ordered inputs used for rename detection.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PatchBaseline {
    version: u32,
    pub(crate) tree: TreeSnapshot,
    copy_trees: Vec<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredPatch {
    commit: String,
    baseline: PatchBaseline,
}

impl PatchBaseline {
    pub(crate) fn new(tree: TreeSnapshot, copy_trees: Vec<String>) -> Self {
        Self {
            version: 1,
            tree,
            copy_trees,
        }
    }

    pub(crate) fn validate(&self, hash_len: usize, parent_count: usize) -> BackendResult<()> {
        if self.version != 1 || self.copy_trees.len() != parent_count {
            return Err(invalid("Invalid patch baseline format or parent count"));
        }
        self.tree.validate(hash_len)?;
        if parent_count == 0
            && !matches!(self.tree.trees.as_slice(), [tree] if
                gix::ObjectId::from_hex(tree.as_bytes()).is_ok_and(|id| id.is_empty_tree()))
        {
            return Err(invalid("Root patch baseline must use the empty tree"));
        }
        if let [parent_tree] = self.copy_trees.as_slice()
            && parent_tree != &self.tree.trees[0]
        {
            return Err(invalid(
                "Linear patch baseline differs from its parent tree",
            ));
        }
        for id in &self.copy_trees {
            parse_tree(id, hash_len)?;
        }
        Ok(())
    }

    pub(crate) fn roots(&self) -> impl Iterator<Item = &str> {
        self.tree
            .trees
            .iter()
            .chain(&self.copy_trees)
            .map(String::as_str)
    }

    pub(crate) fn object_ids(&self, hash_len: usize) -> BackendResult<Vec<gix::ObjectId>> {
        self.roots()
            .map(|hex| {
                parse_tree(hex, hash_len)
                    .map(|id| gix::ObjectId::from_bytes_or_panic(id.as_bytes()))
            })
            .collect()
    }

    /// Loads the verified comparison tree and preserves its conflict labels.
    pub fn tree(&self, store: &Arc<Store>) -> BackendResult<MergedTree> {
        self.tree.load(store)
    }

    /// The ordered parent tree IDs used by Git copy detection.
    pub fn copy_trees(&self, hash_len: usize) -> BackendResult<Vec<TreeId>> {
        self.copy_trees
            .iter()
            .map(|hex| parse_tree(hex, hash_len))
            .collect()
    }

    /// Saves immutable display inputs before publishing a cut or import.
    pub fn save(&self, backend: &GitBackend, id: &CommitId) -> BackendResult<()> {
        let hash_len = id.as_bytes().len();
        self.validate(hash_len, backend.raw_parent_ids(id)?.len())?;
        let roots = self
            .roots()
            .map(|hex| parse_tree(hex, hash_len))
            .collect::<BackendResult<Vec<_>>>()?;
        let record = StoredPatch {
            commit: id.hex(),
            baseline: self.clone(),
        };
        let bytes = serde_json::to_vec(&record).map_err(|err| invalid(err.to_string()))?;
        backend.save_patch_baseline(id, &bytes, roots)
    }
}

/// Reads a saved baseline and checks that it matches the original commit shape.
pub fn saved(backend: &GitBackend, id: &CommitId) -> BackendResult<Option<PatchBaseline>> {
    let Some(bytes) = backend.read_patch_baseline(id)? else {
        return Ok(None);
    };
    let record: StoredPatch =
        serde_json::from_slice(&bytes).map_err(|err| invalid(err.to_string()))?;
    if record.commit != id.hex() {
        return Err(invalid(format!(
            "Patch baseline belongs to a different commit than {id}"
        )));
    }
    let baseline = record.baseline;
    baseline.validate(id.as_bytes().len(), backend.raw_parent_ids(id)?.len())?;
    Ok(Some(baseline))
}

/// Verifies all referenced baseline data before publishing recovered history.
pub fn verify_saved(
    backend: &GitBackend,
    ids: &std::collections::BTreeSet<CommitId>,
) -> BackendResult<()> {
    let git = backend.git_repo();
    let mut roots = Vec::new();
    for id in ids {
        let baseline = saved(backend, id)?
            .ok_or_else(|| invalid(format!("Missing original patch baseline for {id}")))?;
        roots.extend(baseline.object_ids(git.object_hash().len_in_bytes())?);
    }
    crate::git_backend::tree_objects(&git, roots)?;
    Ok(())
}

/// Captures comparison inputs from a commit without an operation index.
pub(crate) async fn capture_from_store(commit: &Commit) -> BackendResult<PatchBaseline> {
    let mut index = DefaultMutableIndex::for_store(commit.store());
    capture_with_store_index(commit, &mut index).await
}

pub(crate) async fn capture_with_store_index(
    commit: &Commit,
    index: &mut DefaultMutableIndex,
) -> BackendResult<PatchBaseline> {
    let backend = get_git_backend(commit.store()).map_err(|err| invalid(err.to_string()))?;
    if let Some(baseline) = saved(backend, commit.id())? {
        return Ok(baseline);
    }
    if commit.parent_ids().len() > 1 {
        let commits = crate::dag_walk_async::topo_order_forward(
            [Ok(commit.clone())],
            |commit| commit.id().clone(),
            async |commit| {
                match index.as_index().has_id(commit.id()).await {
                    Ok(true) => return vec![],
                    Err(err) => return vec![Err(invalid(err.to_string()))],
                    Ok(false) => {}
                }
                match commit.parents().await {
                Ok(parents) => parents.into_iter().map(Ok).collect(),
                Err(err) => vec![Err(err)],
                }
            },
            |commit| invalid(format!("Cycle in module history at {}", commit.id())),
        )
        .await?;
        for ancestor in &commits {
            index
                .add_commit(ancestor)
                .await
                .map_err(|err| invalid(err.to_string()))?;
        }
    }
    capture(commit, index.as_index()).await
}

fn unavailable(commit: &Commit) -> BackendError {
    invalid(format!(
        "Cannot preserve the original patch for {}. Deepen the source history first.",
        commit.id()
    ))
}

/// Computes the original comparison inputs using the full available graph.
pub async fn capture(commit: &Commit, index: &dyn Index) -> BackendResult<PatchBaseline> {
    let backend = get_git_backend(commit.store()).map_err(|err| invalid(err.to_string()))?;
    if let Some(baseline) = saved(backend, commit.id())? {
        return Ok(baseline);
    }

    let parent_ids = backend.raw_parent_ids(commit.id())?;
    if !parent_ids.is_empty() && parent_ids != commit.parent_ids() {
        return Err(unavailable(commit));
    }
    let parent_tree = match parent_ids.as_slice() {
        [] => Ok(commit.store().empty_merged_tree()),
        [parent] => Ok(commit.store().get_commit_async(parent).await?.tree()),
        _ if !backend.shallow_boundary_ids()?.is_empty() => {
            let parents = commit.parents().await?;
            crate::commit::merge_commit_trees_with_original_ancestry(
                commit.store(),
                index,
                &parents,
            )
            .await
        }
        _ => commit.parent_tree(index).await,
    };
    let tree = match parent_tree {
        Err(BackendError::MissingParentHistory { .. }) => return Err(unavailable(commit)),
        result => result?,
    };
    let mut copy_trees = Vec::new();
    for parent in parent_ids {
        let parent = commit.store().get_commit_async(&parent).await?;
        copy_trees.push(parent.tree_ids().first().hex());
    }
    Ok(PatchBaseline::new(
        TreeSnapshot::from_tree(&tree),
        copy_trees,
    ))
}
