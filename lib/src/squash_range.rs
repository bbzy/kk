// Copyright 2026 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Move a range's selected final changes without changing its outside snapshots.

use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::hash_map::Entry;
use std::ops::Range;
use std::sync::Arc;

use futures::AsyncReadExt as _;
use futures::TryStreamExt as _;
use itertools::Itertools as _;
use thiserror::Error;

use crate::backend::BackendError;
use crate::backend::BackendResult;
use crate::backend::CommitId;
use crate::backend::CopyRecord;
use crate::backend::FileId;
use crate::backend::TreeValue;
use crate::commit::Commit;
use crate::merge::Merge;
use crate::merged_tree::MergedTree;
use crate::merged_tree_builder::MergedTreeBuilder;
use crate::repo::MutableRepo;
use crate::repo::Repo;
use crate::repo_path::RepoPath;
use crate::repo_path::RepoPathBuf;

mod selection;

/// Side of the aggregate range diff whose line numbers identify a selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionSide {
    /// The parent of the oldest source commit.
    Original,
    /// The newest source commit.
    Modified,
}

/// Zero-based, half-open changed-line selection in an aggregate diff.
#[derive(Clone, Debug)]
pub struct LineSelection {
    /// Side containing the selected lines.
    pub side: SelectionSide,
    /// Line interval, excluding any phantom line after a final newline.
    pub lines: Range<usize>,
}

/// One exact file and its aggregate-diff selections.
#[derive(Clone, Debug)]
pub struct FileSelection {
    /// Repository-relative file path.
    pub path: RepoPathBuf,
    /// `None` moves the whole file; otherwise the list must be nonempty.
    pub ranges: Option<Vec<LineSelection>>,
}

/// A failure preparing or checking a range squash, before publication.
#[derive(Debug, Error)]
pub enum SquashRangeError {
    /// A repository object could not be read or written.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// The range, selection, or projected result violates the command contract.
    #[error("{0}")]
    Invalid(String),
}

#[derive(Clone)]
struct FileSnapshot {
    value: Option<TreeValue>,
    bytes: Option<Arc<[u8]>>,
}

struct WrittenBlob<'a> {
    path: &'a RepoPath,
    bytes: Arc<[u8]>,
    id: FileId,
}

impl FileSnapshot {
    async fn read(
        tree: &MergedTree,
        path: &RepoPath,
        previous_at_path: Option<&Self>,
    ) -> Result<Self, SquashRangeError> {
        let value = tree.path_value(path).await?;
        // In a conflict-free tree, a present entry can only be reached through directories.
        // An absent entry can also mean that an ancestor is a file.
        if value.is_absent() {
            let mut parent = path.parent();
            while let Some(dir) = parent.filter(|dir| !dir.is_root()) {
                if !matches!(
                    tree.path_value(dir).await?.as_resolved(),
                    Some(None | Some(TreeValue::Tree(_)))
                ) {
                    return Err(SquashRangeError::Invalid(format!(
                        "A parent path is not a directory: {dir:?}"
                    )));
                }

                parent = dir.parent();
            }
        }

        let value = value.into_resolved().map_err(|_| {
            SquashRangeError::Invalid(format!("Unresolved file conflict at {path:?}"))
        })?;
        let bytes = match &value {
            None => None,
            Some(TreeValue::File { id, .. }) => {
                if let Some(previous) = previous_at_path
                    && let Some(TreeValue::File { id: old_id, .. }) = &previous.value
                    && old_id == id
                {
                    return Ok(Self {
                        value,
                        bytes: previous.bytes.clone(),
                    });
                }

                let mut bytes = Vec::new();
                tree.store()
                    .read_file(path, id)
                    .await?
                    .read_to_end(&mut bytes)
                    .await
                    .map_err(|err| BackendError::Other(err.into()))?;
                Some(Arc::from(bytes))
            }
            _ => {
                return Err(SquashRangeError::Invalid(format!(
                    "Range squash requires a regular file: {path:?}"
                )));
            }
        };
        Ok(Self { value, bytes })
    }

    fn executable(&self) -> bool {
        matches!(
            self.value,
            Some(TreeValue::File {
                executable: true,
                ..
            })
        )
    }

    async fn with_content<'a>(
        &self,
        repo: &dyn Repo,
        path: &'a RepoPath,
        bytes: Option<Arc<[u8]>>,
        executable: bool,
        creation: &Self,
        last_write: &mut Option<WrittenBlob<'a>>,
    ) -> BackendResult<Option<TreeValue>> {
        let Some(bytes) = bytes else {
            return Ok(None);
        };
        let template = if self.value.is_some() { self } else { creation };
        let Some(TreeValue::File { id, copy_id, .. }) = &template.value else {
            return Err(BackendError::Other("Missing file creation metadata".into()));
        };
        let id = if template.bytes.as_ref() == Some(&bytes) {
            id.clone()
        } else if let Some(blob) = last_write.as_ref()
            && blob.path == path
            && blob.bytes == bytes
        {
            blob.id.clone()
        } else {
            let id = repo.store().write_file(path, &mut bytes.as_ref()).await?;
            *last_write = Some(WrittenBlob {
                path,
                bytes,
                id: id.clone(),
            });
            id
        };
        Ok(Some(TreeValue::File {
            id,
            executable,
            copy_id: copy_id.clone(),
        }))
    }
}

fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0)
        && std::str::from_utf8(bytes).is_ok()
        && jj_core::lfs_pointer::Pointer::parse(bytes).is_none()
}

async fn linear_path(lower: &Commit, upper: &Commit) -> Result<Vec<Commit>, SquashRangeError> {
    let mut path = vec![upper.clone()];
    while path.last().unwrap().id() != lower.id() {
        let parents = path.last().unwrap().parents().await?;
        let [parent] = parents.as_slice() else {
            return Err(SquashRangeError::Invalid(
                "The range and destination must be connected by linear history".into(),
            ));
        };
        path.push(parent.clone());
    }

    path.reverse();
    Ok(path)
}

async fn include_rename_origins(
    paths: &mut Vec<RepoPathBuf>,
    records: &[CopyRecord],
    head: &Commit,
) -> Result<(), SquashRangeError> {
    let mut origins = Vec::new();
    for path in paths.iter() {
        let mut matches = records
            .iter()
            .filter(|record| record.target == *path && record.source != *path);
        let Some(record) = matches.next() else {
            continue;
        };
        if matches.any(|other| other.source != record.source) {
            return Err(SquashRangeError::Invalid(
                "Renames and copies require an unambiguous whole-file selection".into(),
            ));
        }

        // A surviving donor belongs to a copy, and must keep its own history.
        if head.tree().path_value(&record.source).await?.is_absent() {
            origins.push(record.source.clone());
        }
    }

    paths.extend(origins);
    paths.sort();
    paths.dedup();
    Ok(())
}

/// Unfiltered copy records shared by all selections in one range squash.
struct RangeCopyRecords<'a> {
    repo: &'a dyn Repo,
    chain: &'a [Commit],
    records: HashMap<(usize, usize), Vec<CopyRecord>>,
}

impl RangeCopyRecords<'_> {
    async fn between(&mut self, from: usize, to: usize) -> BackendResult<&[CopyRecord]> {
        Ok(match self.records.entry((from, to)) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let records = self
                    .repo
                    .store()
                    .get_copy_records(None, self.chain[from].id(), self.chain[to].id())?
                    .try_collect()
                    .await?;
                entry.insert(records)
            }
        })
    }
}

/// Resolves each snapshot path without moving the rename itself.
async fn trace_partial_paths(
    copies: &mut RangeCopyRecords<'_>,
    chain: &[Commit],
    path: &RepoPath,
) -> Result<Vec<RepoPathBuf>, SquashRangeError> {
    let mut paths = vec![path.to_owned(); chain.len()];
    for index in (1..chain.len()).rev() {
        let before = &chain[index - 1];
        let after = &chain[index];
        let records = copies.between(index - 1, index).await?;
        let mut matches = records
            .iter()
            .filter(|record| record.target == paths[index] && record.source != record.target);
        let previous = if let Some(record) = matches.next() {
            if matches.any(|other| other.source != record.source) {
                return Err(SquashRangeError::Invalid(
                    "The selected file has ambiguous rename origins".into(),
                ));
            }

            if !after.tree().path_value(&record.source).await?.is_absent() {
                return Err(SquashRangeError::Invalid(
                    "Copies require a whole-file selection; partial selection cannot modify the \
                     donor"
                        .into(),
                ));
            }

            if !before.tree().path_value(&record.target).await?.is_absent() {
                return Err(SquashRangeError::Invalid(
                    "Partial selection cannot follow a rename that replaces an existing path"
                        .into(),
                ));
            }

            record.source.clone()
        } else {
            paths[index].clone()
        };
        paths[index - 1] = previous;
    }

    Ok(paths)
}

/// A complete collection of tree replacements, computed before rewriting refs.
pub struct RangeSquashPlan {
    destination: Commit,
    root: CommitId,
    trees: HashMap<CommitId, MergedTree>,
}

/// The destination and rewritten commits resulting from applying a plan.
pub struct RangeSquashResult {
    /// Rewritten destination, or the original if no changes were needed.
    pub destination: Commit,
    /// Original and replacement commits, including content-preserving descendants.
    pub rewritten: Vec<(Commit, Commit)>,
}

impl RangeSquashPlan {
    /// Plan one file's changes from a continuous oldest-first source range.
    /// `None` selects the complete file, including temporary historical edits.
    pub async fn prepare(
        repo: &dyn Repo,
        sources: &[Commit],
        destination: &Commit,
        path: &RepoPath,
        selection: Option<&LineSelection>,
    ) -> Result<Self, SquashRangeError> {
        Self::prepare_many(
            repo,
            sources,
            destination,
            &[FileSelection {
                path: path.to_owned(),
                ranges: selection.map(|selection| vec![selection.clone()]),
            }],
        )
        .await
    }

    /// Plan all selections against the same history, for one atomic rewrite.
    pub async fn prepare_many(
        repo: &dyn Repo,
        sources: &[Commit],
        destination: &Commit,
        files: &[FileSelection],
    ) -> Result<Self, SquashRangeError> {
        if files.is_empty() {
            return Err(SquashRangeError::Invalid("Select at least one file".into()));
        }

        let mut requested = HashSet::new();
        for file in files {
            if file.path.is_root() || !requested.insert(&file.path) {
                return Err(SquashRangeError::Invalid(format!(
                    "Select each regular file only once: {:?}",
                    file.path
                )));
            }

            if file.ranges.as_ref().is_some_and(Vec::is_empty) {
                return Err(SquashRangeError::Invalid(format!(
                    "Empty ranges for {:?}; omit ranges to select the whole file",
                    file.path
                )));
            }
        }

        let Some(first) = sources.first() else {
            return Err(SquashRangeError::Invalid(
                "The source range is empty".into(),
            ));
        };
        let parents = first.parents().await?;
        let [base] = parents.as_slice() else {
            return Err(SquashRangeError::Invalid(
                "The source range must have a single base".into(),
            ));
        };
        let mut parent = base.id();
        for source in sources {
            if source.parent_ids() != [parent.clone()] || source.has_conflict() {
                return Err(SquashRangeError::Invalid(
                    "The source range must be continuous, linear, and conflict-free".into(),
                ));
            }

            if source.id() == destination.id() {
                return Err(SquashRangeError::Invalid(
                    "The destination must be outside the source range".into(),
                ));
            }

            parent = source.id();
        }

        let head = sources.last().unwrap();
        let backward = repo
            .index()
            .is_ancestor(destination.id(), base.id())
            .await
            .map_err(|err| BackendError::Other(err.into()))?;
        let forward = repo
            .index()
            .is_ancestor(head.id(), destination.id())
            .await
            .map_err(|err| BackendError::Other(err.into()))?;
        if !backward && !forward {
            return Err(SquashRangeError::Invalid(
                "The destination must be an ancestor or descendant of the source range".into(),
            ));
        }

        let chain = if backward {
            linear_path(destination, head).await?
        } else {
            linear_path(base, destination).await?
        };
        if chain.iter().any(|commit| commit.parent_ids().len() > 1) {
            return Err(SquashRangeError::Invalid(
                "The range and destination must be connected by linear history".into(),
            ));
        }

        if chain.iter().any(Commit::has_conflict) {
            return Err(SquashRangeError::Invalid(
                "Resolve conflicts on the path to the destination first".into(),
            ));
        }

        let base_index = chain
            .iter()
            .position(|commit| commit.id() == base.id())
            .unwrap();
        let head_index = chain
            .iter()
            .position(|commit| commit.id() == head.id())
            .unwrap();
        let root = if backward {
            destination.id()
        } else {
            first.id()
        }
        .clone();
        let mut builders: Vec<_> = chain.iter().map(|_| None).collect();
        let mut copies = RangeCopyRecords {
            repo,
            chain: &chain,
            records: HashMap::new(),
        };
        let mut processed_by_commit = vec![HashMap::new(); head_index + 1];
        for file in files {
            let path = file.path.as_ref();
            let selection = file.ranges.as_deref();
            let result: Result<(), SquashRangeError> = async {
                let mut paths = vec![path.to_owned()];
                let records = copies.between(base_index, head_index).await?;
                if head.tree().path_value(path).await?.is_absent()
                    && let Some(record) =
                        records.iter().find(|record| record.source.as_ref() == path)
                {
                    return Err(SquashRangeError::Invalid(format!(
                        "Select the rename destination path: {:?}",
                        record.target
                    )));
                }

                if selection.is_none() {
                    include_rename_origins(&mut paths, records, head).await?;
                    // Endpoint records can hide temporary names and rename-then-restore edits.
                    for index in (base_index + 1..=head_index).rev() {
                        let records = copies.between(index - 1, index).await?;
                        include_rename_origins(&mut paths, records, &chain[index]).await?;
                    }

                    for index in 1..=base_index {
                        let records = copies.between(index - 1, index).await?;
                        if records.iter().any(|record| {
                            paths.contains(&record.target) && record.source != record.target
                        }) {
                            return Err(SquashRangeError::Invalid(
                                "Cannot move the selection across an earlier rename or copy".into(),
                            ));
                        }
                    }
                }

                let mut found_file = false;
                for path in &paths {
                    let historical_paths = if selection.is_some() {
                        trace_partial_paths(&mut copies, &chain[..=head_index], path).await?
                    } else {
                        vec![path.clone(); head_index + 1]
                    };
                    let mut snapshots = Vec::new();
                    let mut previous_path = None;
                    let mut overlapping = false;
                    for (index, (commit, historical_path)) in
                        chain.iter().zip(&historical_paths).enumerate()
                    {
                        if historical_path
                            .as_internal_file_string()
                            .split('/')
                            .any(|component| matches!(component, ".kk" | ".jj" | ".git"))
                        {
                            return Err(SquashRangeError::Invalid(
                                "Repository metadata cannot be selected".into(),
                            ));
                        }

                        if let Some(partial) = processed_by_commit[index]
                            .insert(historical_path.clone(), selection.is_some())
                        {
                            if partial || selection.is_some() {
                                return Err(SquashRangeError::Invalid(format!(
                                    "Overlapping rename paths require whole-file selections: \
                                     {historical_path:?}"
                                )));
                            }

                            overlapping = true;
                        }

                        let previous = snapshots
                            .last()
                            .filter(|_| previous_path == Some(historical_path));
                        let snapshot =
                            FileSnapshot::read(&commit.tree(), historical_path, previous).await?;
                        snapshots.push(snapshot);
                        previous_path = Some(historical_path);
                    }

                    found_file |= snapshots[base_index..]
                        .iter()
                        .any(|snapshot| snapshot.value.is_some());
                    if overlapping {
                        continue;
                    }

                    let Some(creation) = snapshots.iter().find(|snapshot| snapshot.value.is_some())
                    else {
                        continue;
                    };
                    let text = snapshots
                        .iter()
                        .filter_map(|snapshot| snapshot.bytes.as_deref())
                        .dedup_by(|left, right| std::ptr::eq(*left, *right))
                        .all(is_text);
                    if !text && selection.is_some() {
                        return Err(SquashRangeError::Invalid(
                            "Line selection requires UTF-8 text; select binary and LFS files as \
                             whole files"
                                .into(),
                        ));
                    }

                    let contents: Vec<_> = snapshots
                        .iter()
                        .map(|snapshot| snapshot.bytes.clone())
                        .collect();
                    let projected = if text {
                        selection::project(&contents, base_index, selection, forward)?
                    } else {
                        if backward
                            && contents[base_index] != contents[head_index]
                            && snapshots[..base_index].iter().any(|snapshot| {
                                snapshot.bytes != contents[base_index]
                                    && snapshot.bytes != contents[head_index]
                            })
                        {
                            return Err(SquashRangeError::Invalid(
                                "Cannot move a binary file across different earlier file contents"
                                    .into(),
                            ));
                        }

                        contents
                            .iter()
                            .enumerate()
                            .map(|(index, bytes)| {
                                if backward
                                    && index < base_index
                                    && contents[base_index] == contents[head_index]
                                {
                                    bytes.clone()
                                } else {
                                    contents[if forward { base_index } else { head_index }].clone()
                                }
                            })
                            .collect()
                    };
                    let target = &snapshots[if forward { base_index } else { head_index }];
                    let mut last_write = None;
                    for (index, bytes) in projected.into_iter().enumerate() {
                        if forward && index == base_index {
                            continue;
                        }

                        let old = &snapshots[index];
                        let path = &historical_paths[index];
                        let executable = if selection.is_none()
                            && (forward
                                || index >= base_index
                                || snapshots[base_index].executable() != target.executable())
                        {
                            target.executable()
                        } else if old.value.is_some() {
                            old.executable()
                        } else {
                            creation.executable()
                        };
                        let value = old
                            .with_content(repo, path, bytes, executable, creation, &mut last_write)
                            .await?;
                        if value == old.value {
                            continue;
                        }

                        let builder = builders[index]
                            .get_or_insert_with(|| MergedTreeBuilder::new(chain[index].tree()));
                        builder.set_or_remove(path.clone(), value);
                    }
                }

                if !found_file {
                    return Err(SquashRangeError::Invalid(format!(
                        "No such file in the source range: {path:?}"
                    )));
                }

                Ok(())
            }
            .await;
            result.map_err(|error| match error {
                SquashRangeError::Invalid(message) => {
                    SquashRangeError::Invalid(format!("{:?}: {message}", file.path))
                }
                error => error,
            })?;
        }

        let mut trees = HashMap::new();
        for (commit, builder) in chain.iter().zip(builders) {
            if let Some(builder) = builder {
                trees.insert(commit.id().clone(), builder.write_tree().await?);
            }
        }

        if forward && let Some(remaining) = trees.get(head.id()).cloned() {
            // Apply the removed contribution through later commits, but keep the
            // destination's complete endpoint (including later cancellations).
            for commit in &chain[head_index + 1..chain.len() - 1] {
                let tree = MergedTree::merge(Merge::from_vec(vec![
                    (commit.tree(), "later changes".into()),
                    (head.tree(), "range head".into()),
                    (remaining.clone(), "remaining range changes".into()),
                ]))
                .await?;
                if tree.has_conflict() {
                    return Err(SquashRangeError::Invalid(
                        "Moving the selection would conflict with later changes".into(),
                    ));
                }

                if tree.tree_ids() != commit.tree_ids() {
                    trees.insert(commit.id().clone(), tree);
                }
            }
        }

        let protected = if forward { destination } else { head };
        if trees
            .get(protected.id())
            .is_some_and(|tree| tree.tree_ids() != protected.tree_ids())
        {
            return Err(SquashRangeError::Invalid(
                "Range squash would change the final endpoint".into(),
            ));
        }

        Ok(Self {
            destination: destination.clone(),
            root,
            trees,
        })
    }

    /// Earliest affected commit; its descendants must be checked for mutability.
    pub fn root(&self) -> &CommitId {
        &self.root
    }

    /// Whether the plan changes any recorded tree.
    pub fn is_empty(&self) -> bool {
        self.trees.is_empty()
    }

    /// Rewrite the planned trees and reparent all other descendants unchanged.
    /// The caller owns the transaction and decides whether to publish it.
    pub async fn apply(mut self, repo: &mut MutableRepo) -> BackendResult<RangeSquashResult> {
        let mut result = RangeSquashResult {
            destination: self.destination.clone(),
            rewritten: Vec::new(),
        };
        if self.trees.is_empty() {
            return Ok(result);
        }

        repo.transform_descendants(vec![self.root], async |rewriter| {
            let old = rewriter.old_commit().clone();
            let tree = self.trees.remove(old.id());
            if tree.is_none() && !rewriter.parents_changed() {
                return Ok(());
            }

            let mut builder = rewriter.reparent().await;
            if let Some(tree) = tree {
                builder = builder.set_tree(tree);
            }

            let new = builder.write().await?;
            if old.id() == self.destination.id() {
                result.destination = new.clone();
            }

            result.rewritten.push((old, new));
            Ok(())
        })
        .await?;
        repo.reparent_descendants().await?;
        Ok(result)
    }
}
