// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Query-local cursors over the snapshot's shared degree-one path compression.
//! Ordinary query heads use their original parent prefix. Only parent edges of
//! nontrivial nodes enter compressed chains; no new ordinary-node index is needed.

use std::collections::BinaryHeap;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use super::bit_set::PositionsBitSet;
use super::composite::CompositeIndex;
use super::entry::GlobalCommitPosition as Pos;
use super::entry::SmallGlobalCommitPositionsVec;
use super::rev_walk::RevWalk;
use super::skeleton::SharedSkeleton;

/// Shared only by clones of the same immutable index snapshot.
#[derive(Debug, Default)]
pub(super) struct SweepParentCache {
    expanded: AtomicU64,
    table: OnceLock<Option<CompactParents>>,
}

impl SweepParentCache {
    pub(super) fn loaded(&self) -> Option<&CompactParents> {
        self.table.get()?.as_ref()
    }
}

#[derive(Debug)]
pub(super) struct CompactParents {
    offsets: Vec<u32>,
    parents: Vec<Pos>,
}

impl CompactParents {
    fn build(index: &CompositeIndex) -> Option<Self> {
        // Bound both arrays together, including octopus merges. Count before allocating.
        const MAX_POSITIONS: usize = 16 * 1024 * 1024 / size_of::<u32>();
        let commits = index.commits();
        let count = commits.num_commits();
        let offsets_len = usize::try_from(count).ok()?.checked_add(1)?;
        let max_edges = MAX_POSITIONS.checked_sub(offsets_len)?;
        let mut edges = 0usize;
        let segments = std::iter::once(index.readonly_commits()?)
            .chain(commits.ancestor_files_without_local());
        for segment in segments {
            edges = edges.checked_add(segment.checked_local_parent_count()?)?;
            if edges > max_edges {
                return None;
            }
        }
        let mut offsets = Vec::new();
        let mut parents = Vec::new();
        offsets.try_reserve_exact(offsets_len).ok()?;
        parents.try_reserve_exact(edges).ok()?;
        offsets.push(0);
        for pos in 0..count {
            parents.extend(commits.entry_by_pos(Pos(pos)).parent_positions());
            offsets.push(parents.len() as u32);
        }
        Some(Self { offsets, parents })
    }

    pub(super) fn at(&self, pos: Pos) -> &[Pos] {
        let i = pos.0 as usize;
        &self.parents[self.offsets[i] as usize..self.offsets[i + 1] as usize]
    }
}

pub(super) fn reader(index: &CompositeIndex) -> Option<SharedSkeleton> {
    index.readonly_commits()?;
    index
        .graph_cache()?
        .existing()
        .filter(|reader| reader.has_chains())
}

/// Lazily records whole reachable chains, rather than expanding their members.
/// The frontier and visited sets are private to this query, even with a shared reader.
#[derive(Clone, Debug)]
pub(super) struct Reachability {
    reader: Option<SharedSkeleton>,
    heads: Vec<Pos>,
    work: BinaryHeap<Pos>,
    positions: Option<PositionsBitSet>,
    #[cfg(test)]
    point_visits: usize,
    chains: HashMap<i64, Pos>,
    member_hints: HashMap<Pos, i64>,
}

impl Reachability {
    pub(super) fn new(reader: Option<SharedSkeleton>, heads: Vec<Pos>) -> Self {
        Self {
            reader,
            work: BinaryHeap::from(heads.clone()),
            heads,
            positions: None,
            #[cfg(test)]
            point_visits: 0,
            chains: HashMap::new(),
            member_hints: HashMap::new(),
        }
    }

    pub(super) fn add_head(&mut self, head: Pos) {
        self.heads.push(head);
        self.work.push(head);
    }

    pub(super) fn contains(&mut self, index: &CompositeIndex, target: Pos) -> bool {
        if self.heads.is_empty() {
            return false;
        }
        match self.try_contains(index, target) {
            Ok(result) => result,
            Err(_) => {
                // Restart on authoritative parent edges after any cache error.
                self.reader = None;
                self.positions = None;
                #[cfg(test)]
                {
                    self.point_visits = 0;
                }
                self.chains.clear();
                self.member_hints.clear();
                self.work = BinaryHeap::from(self.heads.clone());
                self.try_contains(index, target).unwrap()
            }
        }
    }

    fn try_contains(&mut self, index: &CompositeIndex, target: Pos) -> std::io::Result<bool> {
        while self.work.peek().is_some_and(|&pos| pos >= target) {
            let pos = self.work.pop().unwrap();
            if self
                .positions
                .get_or_insert_with(|| {
                    PositionsBitSet::with_capacity(index.commits().num_commits())
                })
                .get_set(pos)
            {
                continue;
            }
            #[cfg(test)]
            {
                self.point_visits += 1;
            }
            let entry = index.commits().entry_by_pos(pos);
            // hop() only succeeds for ordinary nodes. Query heads and their
            // ordinary prefixes stay on the original graph until a special node.
            if self
                .reader
                .as_ref()
                .is_some_and(|reader| reader.is_special(pos))
            {
                for parent in entry.parent_positions() {
                    if let Some((chain, tail)) =
                        self.reader.as_ref().and_then(|reader| reader.hop(parent))
                    {
                        self.chains.insert(chain, parent);
                        self.work.push(tail);
                    } else {
                        self.work.push(parent);
                    }
                }
            } else {
                self.work.extend(entry.parent_positions());
            }
        }
        if self
            .positions
            .as_ref()
            .is_some_and(|positions| positions.get(target))
        {
            return Ok(true);
        }
        if self.chains.is_empty() {
            return Ok(false);
        }
        let Some(reader) = self.reader.as_ref() else {
            return Ok(false);
        };
        let chain = if let Some(chain) = self.member_hints.remove(&target) {
            Some(chain)
        } else {
            reader.reached_chain(target, &self.chains)?
        };
        let Some(chain) = chain else {
            return Ok(false);
        };
        // Consecutive membership requests on the same ordinary path need no
        // further SQL boundary lookups. Fork/merge endpoints stop this hint.
        let entry = index.commits().entry_by_pos(target);
        if entry.num_parents() == 1 {
            let parent = entry.parent_positions()[0];
            if !reader.is_special(parent) {
                self.member_hints.insert(parent, chain);
            }
        }
        Ok(self
            .chains
            .get(&chain)
            .is_some_and(|&first| target <= first))
    }
}

/// A chain cursor expands only as far as the consumer requests. The active run
/// avoids re-inserting every ordinary node into the heap on a long path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Cursor {
    pos: Pos,
    tail: Option<Pos>,
}

#[derive(Clone, Debug)]
pub(super) struct Ancestors {
    reader: SharedSkeleton,
    queue: BinaryHeap<Cursor>,
    active: Option<Cursor>,
    last: Option<Pos>,
    excluded: Reachability,
}

impl Ancestors {
    pub(super) fn new(reader: SharedSkeleton, heads: Vec<Pos>, roots: Vec<Pos>) -> Self {
        Self {
            excluded: Reachability::new(Some(reader.clone()), roots),
            reader,
            queue: heads
                .into_iter()
                .map(|pos| Cursor { pos, tail: None })
                .collect(),
            active: None,
            last: None,
        }
    }

    pub(super) fn exclude_head(&mut self, pos: Pos) {
        self.excluded.add_head(pos);
    }

    fn pop(&mut self) -> Option<Cursor> {
        if let Some(active) = self.active.take() {
            if self.queue.peek().is_none_or(|next| active.pos >= next.pos) {
                return Some(active);
            }
            self.queue.push(active);
        }
        self.queue.pop()
    }
}

impl RevWalk<CompositeIndex> for Ancestors {
    type Item = Pos;

    fn next(&mut self, index: &CompositeIndex) -> Option<Pos> {
        while let Some(cursor) = self.pop() {
            let pos = cursor.pos;
            if self.last == Some(pos) || self.excluded.contains(index, pos) {
                // The entire remaining ancestry is already covered or excluded.
                continue;
            }
            let entry = index.commits().entry_by_pos(pos);
            let parents = entry.parent_positions();
            if let Some(tail) = cursor.tail {
                if parents.len() == 1 && parents[0] >= tail {
                    self.active = Some(Cursor {
                        pos: parents[0],
                        tail: (parents[0] != tail).then_some(tail),
                    });
                } else {
                    // Invalid disposable metadata: resume on the authoritative DAG.
                    self.queue
                        .extend(parents.into_iter().map(|pos| Cursor { pos, tail: None }));
                }
            } else {
                let special = self.reader.is_special(pos);
                for parent in parents {
                    let tail = special
                        .then(|| self.reader.hop(parent))
                        .flatten()
                        .map(|(_, tail)| tail);
                    self.queue.push(Cursor { pos: parent, tail });
                }
            }
            self.last = Some(pos);
            return Some(pos);
        }
        None
    }
}

/// Find maximal candidates, sharing one incremental ancestor search.
pub(super) fn heads(index: &CompositeIndex, candidates: Vec<Pos>) -> Vec<Pos> {
    if candidates.len() < 2 {
        return candidates;
    }
    let Some(reader) = reader(index) else {
        return index.commits().heads_pos(candidates);
    };
    let min_generation = candidates
        .iter()
        .map(|&pos| index.commits().entry_by_pos(pos).generation_number())
        .min()
        .unwrap();
    let mut parents = BinaryHeap::new();
    let mut result = Vec::new();
    'candidate: for candidate in candidates {
        while let Some(&parent) = parents.peek().filter(|&&parent| parent >= candidate) {
            while parents.peek() == Some(&parent) {
                parents.pop();
            }
            let entry = index.commits().entry_by_pos(parent);
            if entry.generation_number() > min_generation {
                if parent == candidate {
                    parents.extend(entry.parent_positions());
                } else {
                    parents.extend(parents_toward(index, &reader, parent, candidate));
                }
            }
            if parent == candidate {
                continue 'candidate;
            }
        }
        result.push(candidate);
        parents.extend(index.commits().entry_by_pos(candidate).parent_positions());
    }
    result
}

pub(super) fn heads_from_range_and_filter<E>(
    index: &CompositeIndex,
    roots: Vec<Pos>,
    heads: Vec<Pos>,
    parents_range: &std::ops::Range<u32>,
    mut filter: impl FnMut(Pos) -> Result<bool, E>,
) -> Result<Vec<Pos>, E> {
    if heads.is_empty() {
        return Ok(Vec::new());
    }
    let reader = (parents_range == &jj_core::revset_backend::PARENTS_RANGE_FULL)
        .then(|| reader(index))
        .flatten();
    let Some(reader) = reader else {
        return index
            .commits()
            .heads_from_range_and_filter(roots, heads, parents_range, filter);
    };
    let mut walk = Ancestors::new(reader, heads, roots);
    let mut result = Vec::new();
    while let Some(pos) = walk.next(index) {
        if filter(pos)? {
            result.push(pos);
            walk.exclude_head(pos);
        }
    }
    Ok(result)
}

/// Jump only up to the other search frontier. A common ancestor may be an
/// ordinary chain member, so jumping straight to its special endpoint is wrong.
fn parents_toward(
    index: &CompositeIndex,
    reader: &SharedSkeleton,
    pos: Pos,
    limit: Pos,
) -> SmallGlobalCommitPositionsVec {
    index
        .commits()
        .entry_by_pos(pos)
        .parent_positions()
        .into_iter()
        .map(|parent| {
            if parent <= limit {
                return parent;
            }
            let Some((chain, tail)) = reader.hop(parent) else {
                return parent;
            };
            if tail >= limit {
                tail
            } else {
                reader.floor(chain, limit, tail).unwrap_or(parent)
            }
        })
        .collect()
}

const LEFT: u8 = 1;
const RIGHT: u8 = 2;
const DOMINATED: u8 = 4;

struct MergeBaseFrontier {
    marks: Vec<u8>,
    occupied: Vec<u64>,
    live_left: usize,
    live_right: usize,
}

fn live_on(mark: u8, side: u8) -> usize {
    usize::from(mark & (side | DOMINATED) == side)
}

impl MergeBaseFrontier {
    fn mark(&mut self, pos: Pos, mark: u8) {
        let slot = pos.0 as usize;
        let old = self.marks[slot];
        let new = old | mark;
        if old == new {
            return;
        }
        self.marks[slot] = new;
        if old == 0 {
            self.occupied[slot / 64] |= 1 << (slot % 64);
        }
        self.live_left = self.live_left - live_on(old, LEFT) + live_on(new, LEFT);
        self.live_right = self.live_right - live_on(old, RIGHT) + live_on(new, RIGHT);
    }
}

/// Process children before their parents. A common node is maximal exactly
/// when no previously emitted common descendant has marked it as dominated.
fn sweep_merge_bases(
    index: &CompositeIndex,
    max: Pos,
    left: BinaryHeap<Pos>,
    right: BinaryHeap<Pos>,
    common: Vec<Pos>,
) -> Vec<Pos> {
    let len = max.0 as usize + 1;
    let mut frontier = MergeBaseFrontier {
        marks: vec![0; len],
        occupied: vec![0; len.div_ceil(64)],
        live_left: 0,
        live_right: 0,
    };
    for pos in left {
        frontier.mark(pos, LEFT);
    }
    for pos in right {
        frontier.mark(pos, RIGHT);
    }
    // Equality in the heap walk removes the node from both queues without
    // expanding its parents. Seed it on both sides to cover its ancestry.
    for pos in common {
        frontier.mark(pos, LEFT | RIGHT);
    }
    let mut bases = Vec::new();
    let cache = index.sweep_parents.as_deref();
    let compact = cache.and_then(|cache| {
        // Building takes two passes over the index. Amortize them across queries.
        if cache.expanded.load(Ordering::Relaxed) < 2 * u64::from(index.commits().num_commits()) {
            return None;
        }
        cache
            .table
            .get_or_init(|| CompactParents::build(index))
            .as_ref()
    });
    let mut expanded = 0u64;
    'scan: for word in (0..frontier.occupied.len()).rev() {
        while frontier.occupied[word] != 0 {
            if frontier.live_left == 0 || frontier.live_right == 0 {
                break 'scan;
            }
            let bit = 63 - frontier.occupied[word].leading_zeros();
            frontier.occupied[word] &= !(1_u64 << bit);
            let slot = word * 64 + bit as usize;
            let pos = Pos(slot as u32);
            let mark = frontier.marks[slot];
            frontier.live_left -= live_on(mark, LEFT);
            frontier.live_right -= live_on(mark, RIGHT);
            let inherited = if mark == LEFT | RIGHT {
                bases.push(pos);
                DOMINATED
            } else {
                mark
            };
            if let Some(table) = compact {
                for &parent in table.at(pos) {
                    frontier.mark(parent, inherited);
                }
            } else {
                expanded += 1;
                for parent in index.commits().entry_by_pos(pos).parent_positions() {
                    frontier.mark(parent, inherited);
                }
            }
        }
    }
    if let Some(cache) = cache
        && expanded != 0
        && cache.table.get().is_none()
    {
        cache.expanded.fetch_add(expanded, Ordering::Relaxed);
    }
    bases
}

pub(super) fn common_ancestors(index: &CompositeIndex, set1: Vec<Pos>, set2: Vec<Pos>) -> Vec<Pos> {
    common_ancestors_with_heap_limit::<512>(index, set1, set2)
}

fn common_ancestors_with_heap_limit<const LIMIT: usize>(
    index: &CompositeIndex,
    set1: Vec<Pos>,
    set2: Vec<Pos>,
) -> Vec<Pos> {
    if set1.is_empty() || set2.is_empty() {
        return Vec::new();
    }
    if set1.len() == 1 && set1 == set2 {
        return set1;
    }
    let Some(reader) = reader(index) else {
        return index.commits().common_ancestors_pos(set1, set2);
    };
    let mut left = BinaryHeap::from(set1);
    let mut right = BinaryHeap::from(set2);
    let mut result = Vec::new();
    let mut steps = 0;
    while let (Some(&a), Some(&b)) = (left.peek(), right.peek()) {
        if steps == LIMIT {
            let max = result.first().copied().unwrap_or(a.max(b)).max(a).max(b);
            // One byte and one bit per position. Keep the heap walk when a
            // dense frontier would require more than 9 MiB of scratch space.
            if max.0 < 8 * 1024 * 1024 {
                return sweep_merge_bases(index, max, left, right, result);
            }
        }
        steps += 1;
        if a == b {
            result.push(a);
            while left.peek() == Some(&a) {
                left.pop();
            }
            while right.peek() == Some(&b) {
                right.pop();
            }
        } else {
            let (queue, pos, limit) = if a > b {
                (&mut left, a, b)
            } else {
                (&mut right, b, a)
            };
            while queue.peek() == Some(&pos) {
                queue.pop();
            }
            queue.extend(parents_toward(index, &reader, pos, limit));
        }
    }
    heads(index, result)
}

#[cfg(test)]
mod tests;
