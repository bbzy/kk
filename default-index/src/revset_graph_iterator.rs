// Copyright 2021 The Jujutsu Authors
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

use std::cmp::Ordering;
use std::cmp::min;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::num::NonZeroUsize;
use std::rc::Rc;

use clru::CLruCache;
use itertools::Itertools as _;
use jj_core::backend::CommitId;
use jj_core::graph::GraphEdge;
use jj_core::graph::GraphNode;
use jj_core::revset_backend::RevsetEvaluationError;
use smallvec::SmallVec;

use super::bit_set::PositionsBitSet;
use super::composite::CompositeIndex;
use super::entry::CommitIndexEntry;
use super::entry::GlobalCommitPosition;
use super::rev_walk::RevWalk;
use super::revset_engine::BoxedRevWalk;
use super::skeleton::QuerySkeleton;

// This can be cheaply allocated and hashed compared to `CommitId`-based type.
type CommitGraphEdge = GraphEdge<GlobalCommitPosition>;

/// Stable within one walk, assigned only when a target participates in
/// deduplication. Missing targets use the same namespace as reachable targets.
type TargetIds = HashMap<GlobalCommitPosition, usize>;

/// Deduplicates candidate edge targets without allocating for the distance
/// between their commit-index positions. The common small case stays inline.
#[derive(Default)]
struct EdgeTargetSet {
    words: SmallVec<[u64; 2]>,
}

impl EdgeTargetSet {
    fn get_set(&mut self, position: GlobalCommitPosition, ids: &mut TargetIds) -> bool {
        let next_id = ids.len();
        let id = *ids.entry(position).or_insert(next_id);
        let word = id / u64::BITS as usize;
        let bit = 1_u64 << (id % u64::BITS as usize);
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        let previous = self.words[word] & bit != 0;
        self.words[word] |= bit;
        previous
    }
}

/// Given a `RevWalk` over some set of revisions, yields the same revisions with
/// associated edge types.
///
/// If a revision's parent is in the input set, then the edge will be "direct".
/// Otherwise, there will be one "indirect" edge for each closest ancestor in
/// the set, and one "missing" edge for each edge leading outside the set.
///
/// Example (uppercase characters are in the input set):
///
/// A          A
/// |\         |\
/// B c        B :
/// |\|     => |\:
/// d E        ~ E
/// |/          ~
/// root
///
/// The implementation works by walking the input set one commit at a time. It
/// then considers all parents of the commit. It looks ahead in the input set
/// far enough that all the parents will have been consumed if they are in the
/// input (and puts them away so we can emit them later). If a parent of the
/// current commit is not in the input set (i.e. it was not in the look-ahead),
/// we walk these external commits until we end up back back in the input set.
/// That walk may result in consuming more elements from the input `RevWalk`.
/// In the example above, when we consider "A", we will initially look ahead to
/// "B" and "c". When we consider edges from the external commit "c", we will
/// further consume the input `RevWalk` to "E".
///
/// Missing edges are those that don't lead back into the input set. If all
/// edges from an external commit are missing, we consider the edge to that
/// commit to also be missing. In the example above, that means that "B" will
/// have a missing edge to "d" rather than to the root.
///
/// `RevsetGraphWalk` can be configured to skip transitive edges that it would
/// otherwise return. In this mode (which is the default), the edge from "A" to
/// "E" in the example above would be excluded because there's also a transitive
/// path from "A" to "E" via "B". The implementation of that mode
/// adds a filtering step just before yielding the edges for a commit. The
/// filtering works by doing a DFS in the simplified graph. That may require
/// even more look-ahead. Consider this example (uppercase characters are in the
/// input set):
///
///   J
///  /|
/// | i
/// | |\
/// | | H
/// G | |
/// | e f
/// |  \|\
/// |   D |
///  \ /  c
///   b  /
///   |/
///   A
///   |
///  root
///
/// When walking from "J", we'll find indirect edges to "H", "G", and "D". This
/// is our unfiltered set of edges, before removing transitive edges. In order
/// to know that "D" is an ancestor of "H", we need to also walk from "H". We
/// use the same search for finding edges from "H" as we used from "J". That
/// results in looking ahead all the way to "A". We could reduce the amount of
/// look-ahead by stopping at "c" since we're only interested in edges that
/// could lead to "D", but that would require extra book-keeping to remember for
/// later that the edges from "f" and "H" are only partially computed.
pub(super) struct RevsetGraphWalk<'a> {
    input_set_walk: BoxedRevWalk<'a>,
    /// Commits in the input set we had to take out of the `RevWalk` while
    /// walking external edges. Does not necessarily include the commit
    /// we're currently about to emit.
    look_ahead: VecDeque<GlobalCommitPosition>,
    /// The last consumed position. This is always the smallest key in the
    /// look_ahead set, but it's faster to keep a separate field for it.
    min_position: GlobalCommitPosition,
    /// Edges for commits not in the input set.
    edges: BTreeMap<GlobalCommitPosition, Rc<[CommitGraphEdge]>>,
    target_ids: TargetIds,
    // Target ancestry is fixed for this walk. Cache only positions to remove;
    // each caller supplies its own edge order, kinds, and missing edges.
    transitive_targets: CLruCache<Vec<GlobalCommitPosition>, SmallVec<[GlobalCommitPosition; 4]>>,
    // Per-walk, so position keys always refer to the same immutable commit graph.
    wide_heads: CLruCache<Box<[GlobalCommitPosition]>, Box<[GlobalCommitPosition]>>,
    skip_transitive_edges: bool,
    skeleton: Option<QuerySkeleton>,
    cache_attempted: bool,
}

impl<'a> RevsetGraphWalk<'a> {
    pub fn new(input_set_walk: BoxedRevWalk<'a>, skip_transitive_edges: bool) -> Self {
        Self {
            input_set_walk,
            look_ahead: VecDeque::new(),
            min_position: GlobalCommitPosition::MAX,
            edges: Default::default(),
            target_ids: TargetIds::new(),
            transitive_targets: CLruCache::new(NonZeroUsize::new(128).unwrap()),
            wide_heads: CLruCache::new(NonZeroUsize::new(16).unwrap()),
            skip_transitive_edges,
            skeleton: None,
            cache_attempted: false,
        }
    }

    fn next_index_position(
        &mut self,
        index: &CompositeIndex,
    ) -> Result<Option<GlobalCommitPosition>, RevsetEvaluationError> {
        match self.look_ahead.pop_back() {
            Some(position) => Ok(Some(position)),
            None => self.input_set_walk.next(index).transpose(),
        }
    }

    fn pop_edges_from_internal_commit(
        &mut self,
        index: &CompositeIndex,
        index_entry: &CommitIndexEntry,
    ) -> Result<Rc<[CommitGraphEdge]>, RevsetEvaluationError> {
        let position = index_entry.position();
        while let Some(entry) = self.edges.last_entry() {
            match entry.key().cmp(&position) {
                Ordering::Less => break, // no cached edges found
                Ordering::Equal => return Ok(entry.remove()),
                Ordering::Greater => entry.remove(),
            };
        }
        self.new_edges_from_internal_commit(index, index_entry)
    }

    fn new_edges_from_internal_commit(
        &mut self,
        index: &CompositeIndex,
        index_entry: &CommitIndexEntry,
    ) -> Result<Rc<[CommitGraphEdge]>, RevsetEvaluationError> {
        let mut parent_entries = index_entry.parents();
        if parent_entries.len() == 1 {
            let parent = parent_entries.next().unwrap();
            let parent_position = parent.position();
            self.consume_to(index, parent_position)?;
            if self.look_ahead.binary_search(&parent_position).is_ok() {
                Ok([CommitGraphEdge::direct(parent_position)].into())
            } else {
                let parent_edges = self.edges_from_external_commit(index, parent)?;
                if parent_edges.iter().all(|edge| edge.is_missing()) {
                    Ok([CommitGraphEdge::missing(parent_position)].into())
                } else {
                    Ok(parent_edges.clone())
                }
            }
        } else {
            let mut edges = Vec::new();
            let mut known_ancestors = EdgeTargetSet::default();
            for parent in parent_entries {
                let parent_position = parent.position();
                self.consume_to(index, parent_position)?;
                if self.look_ahead.binary_search(&parent_position).is_ok() {
                    edges.push(CommitGraphEdge::direct(parent_position));
                } else {
                    let parent_edges = self.edges_from_external_commit(index, parent)?.clone();
                    if parent_edges.iter().all(|edge| edge.is_missing()) {
                        edges.push(CommitGraphEdge::missing(parent_position));
                    } else {
                        edges.extend(parent_edges.iter().filter(|edge| {
                            !known_ancestors.get_set(edge.target, &mut self.target_ids)
                        }));
                    }
                }
            }
            if self.skip_transitive_edges {
                self.remove_transitive_edges(index, &mut edges);
            }
            Ok(edges.into())
        }
    }

    fn edges_from_external_commit(
        &mut self,
        index: &CompositeIndex,
        index_entry: CommitIndexEntry<'_>,
    ) -> Result<&Rc<[CommitGraphEdge]>, RevsetEvaluationError> {
        if !self.cache_attempted && index_entry.position() >= self.min_position {
            self.cache_attempted = true;
            if index.readonly_commits().is_some() {
                self.skeleton = index
                    .graph_cache()
                    .and_then(|source| source.shared(index.commits()))
                    .map(QuerySkeleton::new);
            }
        }
        let position = index_entry.position();
        let mut stack = vec![index_entry];
        while let Some(entry) = stack.last() {
            let position = entry.position();
            if self.edges.contains_key(&position) {
                stack.pop().unwrap();
                continue;
            }
            if let Some(target) = self.chain_target(index, entry)? {
                let result = if target < self.min_position {
                    Some([CommitGraphEdge::missing(entry.parent_positions()[0])].into())
                } else if self.look_ahead.binary_search(&target).is_ok() {
                    Some([CommitGraphEdge::indirect(target)].into())
                } else {
                    self.edges.get(&target).map(|edges| {
                        if edges.iter().all(|edge| edge.is_missing()) {
                            // Preserve the original missing-edge target rather
                            // than exposing the compressed endpoint in output.
                            [CommitGraphEdge::missing(entry.parent_positions()[0])].into()
                        } else {
                            edges.clone()
                        }
                    })
                };
                if let Some(edges) = result {
                    stack.pop();
                    self.edges.insert(position, edges);
                } else {
                    stack.push(index.commits().entry_by_pos(target));
                }
                continue;
            }
            let mut parent_entries = entry.parents();
            let complete_parent_edges = if parent_entries.len() == 1 {
                let parent = parent_entries.next().unwrap();
                let parent_position = parent.position();
                self.consume_to(index, parent_position)?;
                if self.look_ahead.binary_search(&parent_position).is_ok() {
                    // We have found a path back into the input set
                    Some([CommitGraphEdge::indirect(parent_position)].into())
                } else if let Some(parent_edges) = self.edges.get(&parent_position) {
                    if parent_edges.iter().all(|edge| edge.is_missing()) {
                        Some([CommitGraphEdge::missing(parent_position)].into())
                    } else {
                        Some(parent_edges.clone())
                    }
                } else if parent_position < self.min_position {
                    // The parent is not in the input set
                    Some([CommitGraphEdge::missing(parent_position)].into())
                } else {
                    // The parent is not in the input set but it's somewhere in the range
                    // where we have commits in the input set, so continue searching.
                    stack.push(parent);
                    None
                }
            } else {
                let mut edges = Vec::new();
                let mut known_ancestors = EdgeTargetSet::default();
                let mut parents_complete = true;
                for parent in parent_entries {
                    let parent_position = parent.position();
                    self.consume_to(index, parent_position)?;
                    if self.look_ahead.binary_search(&parent_position).is_ok() {
                        // We have found a path back into the input set. Another parent
                        // may have led to the same commit.
                        if !known_ancestors.get_set(parent_position, &mut self.target_ids) {
                            edges.push(CommitGraphEdge::indirect(parent_position));
                        }
                    } else if let Some(parent_edges) = self.edges.get(&parent_position) {
                        if parent_edges.iter().all(|edge| edge.is_missing()) {
                            edges.push(CommitGraphEdge::missing(parent_position));
                        } else {
                            edges.extend(parent_edges.iter().filter(|edge| {
                                !known_ancestors.get_set(edge.target, &mut self.target_ids)
                            }));
                        }
                    } else if parent_position < self.min_position {
                        // The parent is not in the input set
                        edges.push(CommitGraphEdge::missing(parent_position));
                    } else {
                        // The parent is not in the input set but it's somewhere in the range
                        // where we have commits in the input set, so continue searching.
                        stack.push(parent);
                        parents_complete = false;
                    }
                }
                parents_complete.then(|| {
                    if self.skip_transitive_edges {
                        self.remove_transitive_edges(index, &mut edges);
                    }
                    edges.into()
                })
            };
            if let Some(edges) = complete_parent_edges {
                stack.pop().unwrap();
                self.edges.insert(position, edges);
            }
        }
        Ok(self.edges.get(&position).unwrap())
    }

    /// Stop at the nearest selected member, without eagerly consuming the
    /// revset past it. In particular, `log -n` and fallible revsets retain their
    /// streaming behaviour. The chain's members are never enumerated here.
    fn chain_target(
        &mut self,
        index: &CompositeIndex,
        entry: &CommitIndexEntry,
    ) -> Result<Option<GlobalCommitPosition>, RevsetEvaluationError> {
        if entry.num_parents() != 1 {
            return Ok(None);
        }
        let Some((chain, tail)) = self
            .skeleton
            .as_mut()
            .and_then(|cache| cache.hop(entry.position()))
        else {
            return Ok(None);
        };
        let begin = self.look_ahead.partition_point(|&pos| pos < tail);
        let end = self
            .look_ahead
            .partition_point(|&pos| pos < entry.position());
        for &selected in self.look_ahead.range(begin..end).rev() {
            let found = self.skeleton.as_mut().unwrap().in_chain(selected, chain);
            match found {
                Ok(true) => return Ok(Some(selected)),
                Ok(false) if selected == tail => return Ok(Some(tail)),
                Ok(false) => {}
                Err(_) => {
                    self.skeleton = None;
                    return Ok(None);
                }
            }
        }
        while tail < self.min_position {
            let Some(selected) = self.input_set_walk.next(index).transpose()? else {
                break;
            };
            self.look_ahead.push_front(selected);
            self.min_position = selected;
            if selected < tail {
                break;
            }
            if selected >= entry.position() {
                continue;
            }
            match self.skeleton.as_mut().unwrap().in_chain(selected, chain) {
                Ok(true) => return Ok(Some(selected)),
                Ok(false) if selected == tail => return Ok(Some(tail)),
                Ok(false) => {}
                Err(_) => {
                    self.skeleton = None;
                    return Ok(None);
                }
            }
        }
        Ok(Some(tail))
    }

    fn remove_transitive_edges(
        &mut self,
        composite: &CompositeIndex,
        edges: &mut Vec<CommitGraphEdge>,
    ) {
        let index = composite.commits();
        if !edges.iter().any(|edge| edge.is_indirect()) {
            return;
        }
        let Some((min_pos, max_pos)) = reachable_positions(edges).minmax().into_option() else {
            return;
        };

        if min_pos == max_pos {
            return;
        }
        let mut targets: Vec<_> = reachable_positions(edges).collect();
        if targets.len() > 8 {
            // A reachable edge survives precisely when no other target descends
            // from it. For wide merges, find all heads in one ordered walk.
            targets.sort_unstable_by(|a, b| b.cmp(a));
            targets.dedup();
            // A previous merge-base query may already have built this snapshot's table.
            let compact = composite
                .sweep_parents
                .as_ref()
                .and_then(|cache| cache.loaded());
            let uncached;
            // With 16 entries, keys and results together hold at most 32 KiB
            // of positions. Larger sets still use the same heads computation.
            let heads: &[GlobalCommitPosition] = if targets.len() <= 256 {
                self.wide_heads.put_or_modify(
                    targets.into_boxed_slice(),
                    |key, ()| {
                        index
                            .wide_merge_heads(key.to_vec(), compact)
                            .into_boxed_slice()
                    },
                    |_, _, ()| {},
                    (),
                )
            } else {
                uncached = index.wide_merge_heads(targets, compact);
                &uncached
            };
            edges.retain(|edge| {
                edge.is_missing() || heads.binary_search_by(|pos| edge.target.cmp(pos)).is_ok()
            });
            return;
        }
        if let Some(unwanted) = self.transitive_targets.get(&targets) {
            edges.retain(|edge| edge.is_missing() || !unwanted.contains(&edge.target));
            return;
        }
        let cached_edges = &self.edges;
        let skeleton = &mut self.skeleton;
        let mut enqueue_parents = |work: &mut Vec<GlobalCommitPosition>,
                                   entry: &CommitIndexEntry| {
            if let Some(edges) = cached_edges.get(&entry.position()) {
                // Edges to internal commits are known. Skip external commits
                // which should never be in the input edges.
                work.extend(reachable_positions(edges).filter(|&pos| pos >= min_pos));
            } else {
                for parent in entry.parent_positions() {
                    if parent < min_pos {
                        continue;
                    }
                    let next = match skeleton.as_mut() {
                        Some(cache) => cache.next_on_chain(parent, &targets),
                        None => Ok(parent),
                    };
                    let next = next.unwrap_or_else(|_| {
                        *skeleton = None;
                        parent
                    });
                    if next >= min_pos {
                        work.push(next);
                    }
                }
            }
        };

        let mut min_generation = u32::MAX;
        let mut initial_targets = PositionsBitSet::with_max_pos(max_pos);
        let mut work = vec![];
        // To start with, add the edges one step after the input edges.
        for pos in reachable_positions(edges) {
            initial_targets.set(pos);
            let entry = index.entry_by_pos(pos);
            min_generation = min(min_generation, entry.generation_number());
            enqueue_parents(&mut work, &entry);
        }
        // Find commits reachable transitively and add them to the `unwanted` set.
        let mut unwanted = PositionsBitSet::with_max_pos(max_pos);
        while let Some(pos) = work.pop() {
            if unwanted.get_set(pos) {
                // Already visited
                continue;
            }
            if initial_targets.get(pos) {
                // Already visited
                continue;
            }
            let entry = index.entry_by_pos(pos);
            if entry.generation_number() < min_generation {
                continue;
            }
            enqueue_parents(&mut work, &entry);
        }

        edges.retain(|edge| edge.is_missing() || !unwanted.get(edge.target));
        let removed = targets
            .iter()
            .copied()
            .filter(|&pos| unwanted.get(pos))
            .collect();
        self.transitive_targets.put(targets, removed);
    }

    fn consume_to(
        &mut self,
        index: &CompositeIndex,
        pos: GlobalCommitPosition,
    ) -> Result<(), RevsetEvaluationError> {
        while pos < self.min_position {
            if let Some(next_position) = self.input_set_walk.next(index).transpose()? {
                self.look_ahead.push_front(next_position);
                self.min_position = next_position;
            } else {
                break;
            }
        }
        Ok(())
    }

    fn try_next(
        &mut self,
        index: &CompositeIndex,
    ) -> Result<Option<GraphNode<CommitId>>, RevsetEvaluationError> {
        let Some(position) = self.next_index_position(index)? else {
            return Ok(None);
        };
        let entry = index.commits().entry_by_pos(position);
        let edges = self.pop_edges_from_internal_commit(index, &entry)?;
        let edges = edges
            .iter()
            .map(|edge| edge.map(|pos| index.commits().entry_by_pos(pos).commit_id()))
            .collect();
        Ok(Some((entry.commit_id(), edges)))
    }
}

impl RevWalk<CompositeIndex> for RevsetGraphWalk<'_> {
    type Item = Result<GraphNode<CommitId>, RevsetEvaluationError>;

    fn next(&mut self, index: &CompositeIndex) -> Option<Self::Item> {
        self.try_next(index).transpose()
    }
}

fn reachable_positions(
    edges: &[CommitGraphEdge],
) -> impl DoubleEndedIterator<Item = GlobalCommitPosition> {
    edges
        .iter()
        .filter(|edge| !edge.is_missing())
        .map(|edge| edge.target)
}

#[cfg(test)]
mod tests;
