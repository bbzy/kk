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

use std::collections::HashMap;
use std::collections::HashSet;
use std::ops::Range;
use std::sync::Arc;

use futures::StreamExt as _;
use futures::TryStreamExt as _;
use jj_core::backend::BackendError;
use jj_core::backend::BackendResult;
use jj_core::backend::CommitId;
use jj_core::backend::TreeValue;
use jj_core::commit::Commit;
use jj_core::conflicts::MaterializedTreeValue;
use jj_core::conflicts::materialize_tree_value;
use jj_core::diff::ContentDiff;
use jj_core::diff::DiffHunkKind;
use jj_core::diff::DiffHunkRange;
use jj_core::lfs_pointer;
use jj_core::matchers::Matcher;
use jj_core::merged_tree::MergedTree;
use jj_core::merged_tree_builder::MergedTreeBuilder;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;

use super::AbsorbError;
use super::AbsorbSource;
use super::AbsorbStats;
use super::SelectedRange;
use super::combine_texts;
use super::to_file_value;
use crate::repo::MutableRepo;
use crate::repo::Repo;
use crate::revset::ResolvedRevsetExpression;
use crate::revset::RevsetExpression;

/// A linear path from the source through the last candidate destination.
pub struct ForwardAbsorbPath {
    commits: Vec<Commit>,
    destinations: HashSet<CommitId>,
}

impl ForwardAbsorbPath {
    /// Selects forward absorption only for an explicit, descendant-only destination set.
    pub async fn resolve(
        repo: &dyn Repo,
        source: &Commit,
        destinations: &Arc<ResolvedRevsetExpression>,
    ) -> Result<Option<Self>, AbsorbError> {
        let mut candidates = destinations.clone().evaluate(repo)?.stream();
        let mut ids = Vec::new();
        while let Some(id) = candidates.try_next().await? {
            if &id == source.id()
                || !repo
                    .index()
                    .is_ancestor(source.id(), &id)
                    .await
                    .map_err(|err| BackendError::Other(err.into()))?
            {
                return Ok(None);
            }
            ids.push(id);
        }
        if ids.is_empty() {
            return Ok(None);
        }

        let mut commits = Vec::new();
        let mut current = repo.store().get_commit_async(&ids[0]).await?;
        while current.id() != source.id() {
            let parents = current.parents().await?;
            let [parent] = parents.as_slice() else {
                return Err(AbsorbError::Invalid(
                    "Forward absorb requires a linear path to the destinations".into(),
                ));
            };
            commits.push(current);
            current = parent.clone();
        }
        commits.push(source.clone());
        commits.reverse();

        let destinations: HashSet<_> = ids.into_iter().collect();
        if commits
            .iter()
            .filter(|commit| destinations.contains(commit.id()))
            .count()
            != destinations.len()
        {
            return Err(AbsorbError::Invalid(
                "Forward absorb destinations must lie on one linear path".into(),
            ));
        }
        if source.parent_ids().len() != 1 || commits.iter().any(Commit::has_conflict) {
            return Err(AbsorbError::Invalid(
                "Forward absorb requires a single-parent source and conflict-free history".into(),
            ));
        }

        Ok(Some(Self {
            commits,
            destinations,
        }))
    }

    /// Attributes source hunks and computes the snapshots before their destinations.
    pub async fn prepare(
        &self,
        repo: &dyn Repo,
        source: &AbsorbSource,
        matcher: &dyn Matcher,
    ) -> Result<ForwardAbsorbPlan, AbsorbError> {
        let snapshots: Vec<_> = self.commits.iter().map(Commit::tree).collect();
        let mut builders: HashMap<usize, MergedTreeBuilder> = HashMap::new();
        let mut assigned = HashSet::new();
        let mut skipped_paths = Vec::new();

        let mut renamed_paths = HashSet::new();
        for (before, after) in source
            .parents
            .iter()
            .chain(&self.commits)
            .zip(&self.commits)
        {
            let mut records = repo
                .store()
                .get_copy_records(None, before.id(), after.id())?;
            while let Some(record) = records.try_next().await? {
                if record.source != record.target {
                    renamed_paths.extend([record.source, record.target]);
                }
            }
        }

        let mut diff = source.parent_tree.diff(&source.source_tree, matcher);
        while let Some(entry) = diff.next().await {
            entry.values?;
            let path = entry.path;
            if renamed_paths.contains(&path) {
                skipped_paths.push((path, "Rename or copy on the forward path".into()));
                continue;
            }

            let mut files = Vec::with_capacity(self.commits.len());
            let (base, selected) = match (
                FileSnapshot::read(&source.parent_tree, &path).await?,
                FileSnapshot::read(&source.source_tree, &path).await?,
            ) {
                (Some(base), Some(selected)) if selected.value.is_some() => (base, selected),
                _ => {
                    skipped_paths.push((path, "Requires traceable text changes".into()));
                    continue;
                }
            };
            for snapshot in &snapshots {
                let Some(file) = FileSnapshot::read(snapshot, &path).await? else {
                    break;
                };
                files.push(file);
            }
            if files.len() != snapshots.len() {
                skipped_paths.push((path, "Non-text content on the forward path".into()));
                continue;
            }
            if base.executable() != selected.executable() && base.value.is_some() {
                skipped_paths.push((
                    path.clone(),
                    "Executable-bit change stays in the source".into(),
                ));
            }

            let changes = selected_changes(&base.bytes, &files[0].bytes, &selected.bytes);
            let projection = project_file(&changes, &files, |index| {
                self.destinations.contains(self.commits[index].id())
            });
            for (index, edits) in projection.edits.into_iter().enumerate() {
                if edits.is_empty() {
                    continue;
                }

                let file = &files[index];
                let bytes = combine_texts(&file.bytes, &base.bytes, &edits);
                // File existence and modes have no line attribution of their own.
                let value = file.with_content(repo, &path, &bytes).await?;
                builders
                    .entry(index)
                    .or_insert_with(|| MergedTreeBuilder::new(snapshots[index].clone()))
                    .set_or_remove(path.clone(), Some(value));
            }
            assigned.extend(projection.destinations);
        }

        let mut trees = HashMap::new();
        let mut changed_parents = Vec::new();
        for (index, builder) in builders {
            let tree = builder.write_tree().await?;
            if tree.tree_ids() != snapshots[index].tree_ids() {
                let id = self.commits[index].id().clone();
                changed_parents.push(id.clone());
                trees.insert(id, tree);
            }
        }

        if !changed_parents.is_empty() {
            let chain: HashSet<_> = self.commits.iter().map(Commit::id).collect();
            let children = RevsetExpression::commits(changed_parents).children();
            let mut children = children.evaluate(repo)?.stream();
            while let Some(child) = children.try_next().await? {
                if !chain.contains(&child) {
                    return Err(AbsorbError::Invalid(
                        "Forward absorb would change a side branch's diff".into(),
                    ));
                }
            }
        }

        Ok(ForwardAbsorbPlan {
            source: source.commit.id().clone(),
            destinations: assigned
                .into_iter()
                .map(|index| self.commits[index].id().clone())
                .collect(),
            trees,
            skipped_paths,
        })
    }
}

/// Snapshot updates for a single forward absorb operation.
pub struct ForwardAbsorbPlan {
    source: CommitId,
    destinations: HashSet<CommitId>,
    trees: HashMap<CommitId, MergedTree>,
    /// Files or metadata that could not be traced.
    pub skipped_paths: Vec<(RepoPathBuf, String)>,
}

impl ForwardAbsorbPlan {
    /// Whether there is a snapshot to rewrite.
    pub fn is_empty(&self) -> bool {
        self.trees.is_empty()
    }

    /// Rewrites the planned snapshots and updates the parent IDs of their descendants.
    pub async fn apply(mut self, repo: &mut MutableRepo) -> BackendResult<AbsorbStats> {
        let mut stats = AbsorbStats {
            rewritten_source: None,
            rewritten_destinations: Vec::new(),
            num_rebased: 0,
        };
        repo.transform_descendants(vec![self.source.clone()], async |rewriter| {
            let id = rewriter.old_commit().id().clone();
            let mut builder = rewriter.reparent().await;
            if let Some(tree) = self.trees.remove(&id) {
                builder = builder.set_tree(tree);
            }

            if id == self.source && builder.is_discardable().await? {
                builder.abandon();
            } else if self.destinations.contains(&id) {
                let mut predecessors = builder.predecessors().to_vec();
                predecessors.push(self.source.clone());
                stats
                    .rewritten_destinations
                    .push(builder.set_predecessors(predecessors).write().await?);
            } else {
                let commit = builder.write().await?;
                if id == self.source {
                    stats.rewritten_source = Some(commit);
                } else {
                    stats.num_rebased += 1;
                }
            }
            Ok(())
        })
        .await?;
        repo.reparent_descendants().await?;
        Ok(stats)
    }
}

struct FileSnapshot {
    value: Option<TreeValue>,
    bytes: Vec<u8>,
}

impl FileSnapshot {
    async fn read(tree: &MergedTree, path: &RepoPath) -> BackendResult<Option<Self>> {
        let value = tree.path_value(path).await?;
        let file = materialize_tree_value(tree.store(), path, value.clone(), tree.labels()).await?;
        if matches!(file, MaterializedTreeValue::Absent) {
            return Ok(Some(Self {
                value: None,
                bytes: Vec::new(),
            }));
        }

        let Ok(Some(mut file)) = to_file_value(file) else {
            return Ok(None);
        };
        let bytes = file.read_all(path).await?;
        if bytes.contains(&0)
            || std::str::from_utf8(&bytes).is_err()
            || lfs_pointer::Pointer::parse(&bytes).is_some()
        {
            return Ok(None);
        }

        Ok(Some(Self {
            value: value.into_resolved().ok().flatten(),
            bytes,
        }))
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

    async fn with_content(
        &self,
        repo: &dyn Repo,
        path: &RepoPath,
        bytes: &[u8],
    ) -> BackendResult<TreeValue> {
        let Some(TreeValue::File {
            executable,
            copy_id,
            ..
        }) = &self.value
        else {
            return Err(BackendError::Other(
                "Projected text is missing its file".into(),
            ));
        };
        let mut reader = bytes;
        let id = repo.store().write_file(path, &mut reader).await?;
        Ok(TreeValue::File {
            id,
            executable: *executable,
            copy_id: copy_id.clone(),
        })
    }
}

fn selected_changes(base: &[u8], source: &[u8], selection: &[u8]) -> Vec<SelectedRange> {
    let selected = ContentDiff::by_line([base, selection]);
    let mut selected = selected
        .hunk_ranges()
        .filter(|hunk| hunk.kind == DiffHunkKind::Different)
        .peekable();
    let original = ContentDiff::by_line([base, source]);
    let mut result = Vec::new();
    for hunk in original
        .hunk_ranges()
        .filter(|hunk| hunk.kind == DiffHunkKind::Different)
    {
        let before = &hunk.ranges[0];
        let after = &hunk.ranges[1];
        if ambiguous_alignment(base, source, &hunk).is_some() {
            continue;
        }
        while selected
            .peek()
            .is_some_and(|picked| picked.ranges[0].start < before.start)
        {
            selected.next();
        }
        let Some(picked) = selected.next_if(|picked| picked.ranges[0] == *before) else {
            continue;
        };
        let picked = &selection[picked.ranges[1].clone()];
        if before.is_empty() {
            let added = &source[after.clone()];
            for range in selected_additions(added, picked) {
                result.push((
                    after.start + range.start..after.start + range.end,
                    before.clone(),
                ));
            }
        } else if &source[after.clone()] == picked {
            result.push((after.clone(), before.clone()));
        }
    }
    result
}

// A partial selection can contain identical lines. It identifies actual source
// lines only when the earliest and latest subsequence matches agree.
fn selected_additions(added: &[u8], picked: &[u8]) -> Vec<Range<usize>> {
    let added: Vec<_> = added.split_inclusive(|byte| *byte == b'\n').collect();
    let picked: Vec<_> = picked.split_inclusive(|byte| *byte == b'\n').collect();
    let mut remaining = picked.iter().copied();
    let mut offset = 0;
    let mut ranges = Vec::new();
    let mut selected_indices = Vec::new();
    let mut next = remaining.next();
    for (index, line) in added.iter().copied().enumerate() {
        if Some(line) == next {
            selected_indices.push(index);
            ranges.push(offset..offset + line.len());
            next = remaining.next();
        }
        offset += line.len();
    }
    if next.is_some() {
        return Vec::new();
    }

    let mut candidates = added.iter().enumerate().rev();
    for (&line, &index) in picked.iter().rev().zip(selected_indices.iter().rev()) {
        if candidates
            .find(|&(_, candidate)| *candidate == line)
            .map(|(i, _)| i)
            != Some(index)
        {
            return Vec::new();
        }
    }
    ranges
}

struct FileProjection {
    edits: Vec<Vec<SelectedRange>>,
    destinations: HashSet<usize>,
}

fn project_file(
    changes: &[SelectedRange],
    files: &[FileSnapshot],
    candidate: impl Fn(usize) -> bool,
) -> FileProjection {
    let diffs: Vec<_> = files
        .windows(2)
        .map(|pair| {
            let before = &pair[0].bytes;
            let after = &pair[1].bytes;
            let hunks: Vec<_> = ContentDiff::by_line([before, after])
                .hunk_ranges()
                .collect();
            let ambiguities: Vec<_> = hunks
                .iter()
                .filter_map(|hunk| ambiguous_alignment(before, after, hunk))
                .collect();
            (hunks, ambiguities)
        })
        .collect();
    let mut edits = vec![Vec::new(); files.len()];
    let mut destinations = HashSet::new();
    for (original, restore) in changes {
        let mut positions = vec![original.clone()];
        for (step, (hunks, ambiguities)) in diffs.iter().enumerate() {
            let range = positions.last().unwrap();
            if files[step].value.is_none() || (range.is_empty() && files[step + 1].value.is_none())
            {
                break;
            }
            if ambiguities.iter().any(|ambiguous| {
                if range.is_empty() {
                    ambiguous.start <= range.start && range.start <= ambiguous.end
                } else {
                    ambiguous.start < range.end && range.start < ambiguous.end
                }
            }) {
                break;
            }
            match trace_range(hunks, range, files[step].bytes.len()) {
                LineTrace::Unchanged(position) => positions.push(position),
                LineTrace::Modified if candidate(step + 1) => {
                    destinations.insert(step + 1);
                    for (index, position) in positions.into_iter().enumerate() {
                        edits[index].push((position, restore.clone()));
                    }
                    break;
                }
                LineTrace::Modified | LineTrace::Ambiguous => break,
            }
        }
    }
    FileProjection {
        edits,
        destinations,
    }
}

enum LineTrace {
    Unchanged(Range<usize>),
    Modified,
    Ambiguous,
}

fn trace_range(hunks: &[DiffHunkRange], range: &Range<usize>, len: usize) -> LineTrace {
    if hunks.is_empty() {
        return LineTrace::Unchanged(range.clone());
    }

    let index = hunks.partition_point(|hunk| hunk.ranges[0].end < range.start);
    let nearby = hunks[index..]
        .iter()
        .take_while(|hunk| hunk.ranges[0].start <= range.end);
    let mut matching = None;
    for hunk in nearby {
        let before = &hunk.ranges[0];
        if hunk.kind == DiffHunkKind::Different {
            if range.is_empty() {
                if before.is_empty() && before.start == range.start {
                    return LineTrace::Modified;
                }
            } else if !before.is_empty() && before.start < range.end && range.start < before.end {
                return if before.start <= range.start && range.end <= before.end {
                    LineTrace::Modified
                } else {
                    LineTrace::Ambiguous
                };
            }
        } else if before.start <= range.start
            && range.end <= before.end
            // For a gap, both anchors must survive, except at file boundaries.
            && (!range.is_empty()
                || ((before.start < range.start || before.start == 0)
                    && (range.end < before.end || before.end == len)))
        {
            let start = hunk.ranges[1].start + range.start - before.start;
            matching = Some(start..start + range.len());
        }
    }

    matching.map_or(LineTrace::Ambiguous, LineTrace::Unchanged)
}

// An insertion or deletion can have equivalent alignments next to repeated
// lines. Affected source lines cannot be assigned to a unique descendant.
fn ambiguous_alignment(before: &[u8], after: &[u8], hunk: &DiffHunkRange) -> Option<Range<usize>> {
    if hunk.kind != DiffHunkKind::Different {
        return None;
    }
    let old = &hunk.ranges[0];
    let new = &hunk.ranges[1];
    if old.is_empty() {
        let window = equivalent_alignment(after, new);
        if window != *new {
            let left = old.start.saturating_sub(new.start - window.start);
            let right = (old.end + window.end - new.end).min(before.len());
            return Some(left..right);
        }
    } else if new.is_empty() {
        let window = equivalent_alignment(before, old);
        if window != *old {
            return Some(window);
        }
    }
    None
}

fn equivalent_alignment(bytes: &[u8], span: &Range<usize>) -> Range<usize> {
    fn first_line(bytes: &[u8]) -> &[u8] {
        bytes.split_inclusive(|byte| *byte == b'\n').next().unwrap()
    }
    let last_line = |bytes: &[u8]| {
        let start = bytes[..bytes.len() - 1]
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |index| index + 1);
        start..bytes.len()
    };

    debug_assert!(!span.is_empty());
    let mut left = span.clone();
    while left.start != 0 {
        let previous = last_line(&bytes[..left.start]);
        let last = last_line(&bytes[..left.end]);
        if bytes[previous.clone()] != bytes[last] {
            break;
        }
        left.end -= previous.len();
        left.start = previous.start;
    }

    let mut right = span.clone();
    while right.end < bytes.len() {
        let next = first_line(&bytes[right.end..]);
        if next != first_line(&bytes[right.start..]) {
            break;
        }
        right.start += next.len();
        right.end += next.len();
    }
    left.start..right.end
}
