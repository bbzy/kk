// Copyright 2023 The Jujutsu Authors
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

use std::cell::OnceCell;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::collections::BinaryHeap;
use std::collections::HashSet;
use std::collections::hash_map::HashMap;
use std::convert::Infallible;
use std::fmt;
use std::future::ready;
use std::iter;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use async_trait::async_trait;
use bstr::BString;
use futures::StreamExt as _;
use futures::stream::LocalBoxStream;
use itertools::Itertools as _;
use jj_core::backend::BackendError;
use jj_core::backend::BackendResult;
use jj_core::backend::ChangeId;
use jj_core::backend::CommitId;
use jj_core::backend::MillisSinceEpoch;
use jj_core::commit::Commit;
use jj_core::commit::merge_commit_trees_no_resolve;
use jj_core::commit::require_complete_parents;
use jj_core::conflict_labels::ConflictLabels;
use jj_core::conflicts::MaterializedTreeValue;
use jj_core::conflicts::materialize_tree_value;
use jj_core::diff::ContentDiff;
use jj_core::diff::DiffHunkKind;
use jj_core::files;
use jj_core::files::MergeOptions;
use jj_core::fileset_backend::FilePattern;
use jj_core::fileset_backend::FilesetExpression;
use jj_core::graph::GraphNode;
use jj_core::matchers::EverythingMatcher;
use jj_core::matchers::FilesMatcher;
use jj_core::matchers::Matcher;
use jj_core::matchers::Visit;
use jj_core::merge::Merge;
use jj_core::object_id::HexPrefix;
use jj_core::object_id::PrefixResolution;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_core::revset_backend::DiffMatchSide;
use jj_core::revset_backend::GENERATION_RANGE_FULL;
use jj_core::revset_backend::PARENTS_RANGE_FULL;
use jj_core::revset_backend::ResolvedExpression;
use jj_core::revset_backend::ResolvedPredicateExpression;
use jj_core::revset_backend::Revset;
use jj_core::revset_backend::RevsetContainingFn;
use jj_core::revset_backend::RevsetEvaluationError;
use jj_core::revset_backend::RevsetFilterPredicate;
use jj_core::store::Store;
use jj_core::str_util::StringMatcher;
use jj_core::tree_merge::resolve_file_values;
use jj_core::union_find;
use pollster::FutureExt as _;

use super::composite::AsCompositeIndex;
use super::composite::CompositeIndex;
use super::compressed;
use super::entry::GlobalCommitPosition;
use super::rev_walk::EagerRevWalk;
use super::rev_walk::PeekableRevWalk;
use super::rev_walk::RevWalk;
use super::rev_walk::RevWalkBuilder;
use super::revset_graph_iterator::RevsetGraphWalk;
use crate::bit_set::AncestorsBitSet;

mod annotation_paths;
mod selected_file;

use self::annotation_paths::AnnotationPaths;
use self::selected_file::SelectedFile;

type BoxedPredicateFn<'a> = Box<
    dyn FnMut(&CompositeIndex, GlobalCommitPosition) -> Result<bool, RevsetEvaluationError> + 'a,
>;
pub(super) type BoxedRevWalk<'a> = Box<
    dyn RevWalk<CompositeIndex, Item = Result<GlobalCommitPosition, RevsetEvaluationError>> + 'a,
>;

trait ToPredicateFn: fmt::Debug {
    /// Creates function that tests if the given entry is included in the set.
    ///
    /// The predicate function is evaluated in order of `RevsetIterator`.
    fn to_predicate_fn<'a>(&self) -> BoxedPredicateFn<'a>
    where
        Self: 'a;
}

impl<T: ToPredicateFn + ?Sized> ToPredicateFn for Box<T> {
    fn to_predicate_fn<'a>(&self) -> BoxedPredicateFn<'a>
    where
        Self: 'a,
    {
        <T as ToPredicateFn>::to_predicate_fn(self)
    }
}

trait InternalRevset: fmt::Debug + ToPredicateFn {
    fn compressed_spec(&self) -> Option<CompressedRevset> {
        None
    }

    /// An optional predicate supporting repeated, unordered membership queries.
    fn membership(&self) -> Option<BoxedPredicateFn<'static>> {
        None
    }

    // All revsets currently iterate in order of descending index position
    fn positions<'a>(&self) -> BoxedRevWalk<'a>
    where
        Self: 'a;
}

impl<T: InternalRevset + ?Sized> InternalRevset for Box<T> {
    fn compressed_spec(&self) -> Option<CompressedRevset> {
        <T as InternalRevset>::compressed_spec(self)
    }

    fn membership(&self) -> Option<BoxedPredicateFn<'static>> {
        <T as InternalRevset>::membership(self)
    }

    fn positions<'a>(&self) -> BoxedRevWalk<'a>
    where
        Self: 'a,
    {
        <T as InternalRevset>::positions(self)
    }
}

pub(super) struct RevsetImpl<I> {
    inner: Box<dyn InternalRevset>,
    index: I,
    cached_positions: Option<Rc<RefCell<SharedPositions>>>,
}

/// All readers advance one underlying walk and replay its selected positions.
struct SharedPositions {
    walk: Option<BoxedRevWalk<'static>>,
    positions: Vec<GlobalCommitPosition>,
    error: Option<Arc<RevsetEvaluationError>>,
}

struct SharedPositionsWalk {
    shared: Rc<RefCell<SharedPositions>>,
    offset: usize,
    finished: bool,
}

impl RevWalk<CompositeIndex> for SharedPositionsWalk {
    type Item = Result<GlobalCommitPosition, RevsetEvaluationError>;

    fn next(&mut self, index: &CompositeIndex) -> Option<Self::Item> {
        if self.finished {
            return None;
        }

        let mut shared = self.shared.borrow_mut();
        if self.offset == shared.positions.len() {
            let next = shared.walk.as_mut().and_then(|walk| walk.next(index));
            match next {
                Some(Ok(position)) => shared.positions.push(position),
                Some(Err(error)) => {
                    shared.error = Some(Arc::new(error));
                    shared.walk = None;
                }
                None => shared.walk = None,
            }
        }

        if let Some(&position) = shared.positions.get(self.offset) {
            self.offset += 1;
            Some(Ok(position))
        } else {
            self.finished = true;
            shared
                .error
                .clone()
                .map(|error| Err(RevsetEvaluationError::Shared(error)))
        }
    }
}

impl<I: AsCompositeIndex + Clone> RevsetImpl<I> {
    fn new(inner: Box<dyn InternalRevset>, index: I) -> Self {
        Self {
            inner,
            index,
            cached_positions: None,
        }
    }

    fn position_walk(&self) -> BoxedRevWalk<'static> {
        match &self.cached_positions {
            Some(shared) => Box::new(SharedPositionsWalk {
                shared: shared.clone(),
                offset: 0,
                finished: false,
            }),
            None => self.inner.positions(),
        }
    }

    fn positions(
        &self,
    ) -> impl Iterator<Item = Result<GlobalCommitPosition, RevsetEvaluationError>> {
        self.position_walk().attach(self.index.as_composite())
    }

    pub fn iter_graph_impl(
        &self,
        skip_transitive_edges: bool,
    ) -> impl Iterator<Item = Result<GraphNode<CommitId>, RevsetEvaluationError>> + use<I> {
        let index = self.index.clone();
        let walk = self.position_walk();
        let mut graph_walk = RevsetGraphWalk::new(walk, skip_transitive_edges);
        iter::from_fn(move || graph_walk.next(index.as_composite()))
    }
}

impl<I> fmt::Debug for RevsetImpl<I> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RevsetImpl")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

#[async_trait(?Send)]
impl<I: AsCompositeIndex + Clone> Revset for RevsetImpl<I> {
    fn enable_result_cache(&mut self) {
        if self.cached_positions.is_none() {
            self.cached_positions = Some(Rc::new(RefCell::new(SharedPositions {
                walk: Some(self.inner.positions()),
                positions: Vec::new(),
                error: None,
            })));
        }
    }

    fn stream<'a>(&self) -> LocalBoxStream<'a, Result<CommitId, RevsetEvaluationError>>
    where
        Self: 'a,
    {
        let index = self.index.clone();
        let mut walk = self
            .position_walk()
            .map(|index, pos| Ok(index.commits().entry_by_pos(pos?).commit_id()));
        futures::stream::iter(iter::from_fn(move || walk.next(index.as_composite()))).boxed_local()
    }

    fn commit_change_ids<'a>(
        &self,
    ) -> LocalBoxStream<'a, Result<(CommitId, ChangeId), RevsetEvaluationError>>
    where
        Self: 'a,
    {
        let index = self.index.clone();
        let mut walk = self.position_walk().map(|index, pos| {
            let entry = index.commits().entry_by_pos(pos?);
            Ok((entry.commit_id(), entry.change_id()))
        });
        futures::stream::iter(iter::from_fn(move || walk.next(index.as_composite()))).boxed_local()
    }

    fn stream_graph<'a>(
        &self,
    ) -> LocalBoxStream<'a, Result<GraphNode<CommitId>, RevsetEvaluationError>>
    where
        Self: 'a,
    {
        let skip_transitive_edges = true;
        futures::stream::iter(self.iter_graph_impl(skip_transitive_edges)).boxed_local()
    }

    async fn is_empty(&self) -> Result<bool, RevsetEvaluationError> {
        Ok(self.positions().next().transpose()?.is_none())
    }

    async fn count_estimate(&self) -> Result<(usize, Option<usize>), RevsetEvaluationError> {
        if cfg!(feature = "testing") {
            // Exercise the estimation feature in tests. (If we ever have a Revset
            // implementation in production code that returns estimates, we can probably
            // remove this and rewrite the associated tests.)
            let count = self
                .positions()
                .take(10)
                .process_results(|iter| iter.count())?;
            if count < 10 {
                Ok((count, Some(count)))
            } else {
                Ok((10, None))
            }
        } else {
            let count = self.positions().process_results(|iter| iter.count())?;
            Ok((count, Some(count)))
        }
    }

    fn containing_fn<'a>(&self) -> Box<RevsetContainingFn<'a>>
    where
        Self: 'a,
    {
        if let Some(predicate) = self.inner.membership() {
            let predicate = RefCell::new(predicate);
            let index = self.index.clone();
            return Box::new(move |commit_id| {
                let index = index.as_composite();
                let result = match index.commits().try_commit_id_to_pos(commit_id) {
                    Some(pos) => predicate.borrow_mut()(index, pos),
                    None => Ok(false),
                };
                Box::pin(ready(result))
            });
        }
        let positions = PositionsAccumulator::new(self.index.clone(), self.position_walk());
        Box::new(move |commit_id| {
            let result = positions.contains(commit_id);
            Box::pin(ready(result))
        })
    }
}

/// Incrementally consumes `RevWalk` of the revset collecting positions.
struct PositionsAccumulator<'a, I> {
    index: I,
    inner: RefCell<PositionsAccumulatorInner<'a>>,
}

impl<'a, I: AsCompositeIndex> PositionsAccumulator<'a, I> {
    fn new(index: I, walk: BoxedRevWalk<'a>) -> Self {
        let inner = RefCell::new(PositionsAccumulatorInner {
            walk,
            consumed_positions: Vec::new(),
        });
        Self { index, inner }
    }

    /// Checks whether the commit is in the revset.
    fn contains(&self, commit_id: &CommitId) -> Result<bool, RevsetEvaluationError> {
        let index = self.index.as_composite();
        let Some(position) = index.commits().try_commit_id_to_pos(commit_id) else {
            return Ok(false);
        };

        self.contains_position(position)
    }

    fn contains_position(
        &self,
        position: GlobalCommitPosition,
    ) -> Result<bool, RevsetEvaluationError> {
        let index = self.index.as_composite();
        let mut inner = self.inner.borrow_mut();
        inner.consume_to(index, position)?;
        let found = inner
            .consumed_positions
            .binary_search_by(|p| p.cmp(&position).reverse())
            .is_ok();
        Ok(found)
    }

    #[cfg(test)]
    fn consumed_len(&self) -> usize {
        self.inner.borrow().consumed_positions.len()
    }
}

/// Helper struct for [`PositionsAccumulator`] to simplify interior mutability.
struct PositionsAccumulatorInner<'a> {
    walk: BoxedRevWalk<'a>,
    consumed_positions: Vec<GlobalCommitPosition>,
}

impl PositionsAccumulatorInner<'_> {
    /// Consumes `RevWalk` to a desired position but not deeper.
    fn consume_to(
        &mut self,
        index: &CompositeIndex,
        desired_position: GlobalCommitPosition,
    ) -> Result<(), RevsetEvaluationError> {
        let last_position = self.consumed_positions.last();
        if last_position.is_some_and(|&pos| pos <= desired_position) {
            return Ok(());
        }
        while let Some(position) = self.walk.next(index).transpose()? {
            self.consumed_positions.push(position);
            if position <= desired_position {
                return Ok(());
            }
        }
        Ok(())
    }
}

/// Adapter for precomputed `GlobalCommitPosition`s.
/// Keep construction and head evaluation lazy; opening the shared cache happens
/// on first consumption, so empty/limited consumers retain their old behaviour.
#[derive(Clone, Debug)]
enum CompressedHeads {
    Positions(Vec<GlobalCommitPosition>),
    Union(Box<Self>, Box<Self>),
    Common(Box<Self>, Box<Self>),
}

impl CompressedHeads {
    fn resolve(&self, index: &CompositeIndex) -> Vec<GlobalCommitPosition> {
        match self {
            Self::Positions(positions) => positions.clone(),
            Self::Union(left, right) => {
                let mut positions = left.resolve(index);
                positions.extend(right.resolve(index));
                positions
            }
            Self::Common(left, right) => {
                compressed::common_ancestors(index, left.resolve(index), right.resolve(index))
            }
        }
    }

    fn is_empty(&self) -> bool {
        matches!(self, Self::Positions(positions) if positions.is_empty())
    }

    fn union(self, other: Self) -> Self {
        Self::Union(Box::new(self), Box::new(other))
    }
}

#[derive(Clone, Debug)]
struct CompressedRevset {
    heads: CompressedHeads,
    roots: CompressedHeads,
}

struct CompressedWalk {
    spec: CompressedRevset,
    walk: Option<BoxedRevWalk<'static>>,
}

impl RevWalk<CompositeIndex> for CompressedWalk {
    type Item = Result<GlobalCommitPosition, RevsetEvaluationError>;

    fn next(&mut self, index: &CompositeIndex) -> Option<Self::Item> {
        let walk = self.walk.get_or_insert_with(|| {
            if let Some(reader) = compressed::reader(index) {
                Box::new(
                    compressed::Ancestors::new(
                        reader,
                        self.spec.heads.resolve(index),
                        self.spec.roots.resolve(index),
                    )
                    .map(|_index, pos| Ok(pos)),
                )
            } else {
                Box::new(
                    RevWalkBuilder::new(index)
                        .wanted_heads(self.spec.heads.resolve(index))
                        .unwanted_roots(self.spec.roots.resolve(index))
                        .ancestors()
                        .detach()
                        .map(|_index, pos| Ok(pos)),
                )
            }
        });
        walk.next(index)
    }
}

struct TopologyMembership {
    wanted: compressed::Reachability,
    excluded: compressed::Reachability,
}

enum CompressedMembership {
    Topology(Box<TopologyMembership>),
    Original(PositionsAccumulator<'static, CompositeIndex>),
}

impl InternalRevset for CompressedRevset {
    fn compressed_spec(&self) -> Option<CompressedRevset> {
        Some(self.clone())
    }

    fn membership(&self) -> Option<BoxedPredicateFn<'static>> {
        let spec = self.clone();
        let mut state = None;
        Some(Box::new(move |index, pos| {
            let state = state.get_or_insert_with(|| {
                if let Some(reader) = compressed::reader(index) {
                    CompressedMembership::Topology(Box::new(TopologyMembership {
                        wanted: compressed::Reachability::new(
                            Some(reader.clone()),
                            spec.heads.resolve(index),
                        ),
                        excluded: compressed::Reachability::new(
                            Some(reader),
                            spec.roots.resolve(index),
                        ),
                    }))
                } else {
                    CompressedMembership::Original(PositionsAccumulator::new(
                        index.clone(),
                        spec.positions(),
                    ))
                }
            });
            match state {
                CompressedMembership::Topology(state) => {
                    Ok(state.wanted.contains(index, pos) && !state.excluded.contains(index, pos))
                }
                CompressedMembership::Original(positions) => positions.contains_position(pos),
            }
        }))
    }

    fn positions<'a>(&self) -> BoxedRevWalk<'a>
    where
        Self: 'a,
    {
        Box::new(CompressedWalk {
            spec: self.clone(),
            walk: None,
        })
    }
}

impl ToPredicateFn for CompressedRevset {
    fn to_predicate_fn<'a>(&self) -> BoxedPredicateFn<'a>
    where
        Self: 'a,
    {
        self.membership().unwrap()
    }
}

#[derive(Debug)]
struct EagerRevset {
    positions: Vec<GlobalCommitPosition>,
}

impl EagerRevset {
    pub const fn empty() -> Self {
        Self {
            positions: Vec::new(),
        }
    }
}

impl InternalRevset for EagerRevset {
    fn membership(&self) -> Option<BoxedPredicateFn<'static>> {
        let positions: HashSet<_> = self.positions.iter().copied().collect();
        Some(Box::new(move |_index, pos| Ok(positions.contains(&pos))))
    }

    fn positions<'a>(&self) -> BoxedRevWalk<'a>
    where
        Self: 'a,
    {
        let walk = EagerRevWalk::new(self.positions.clone().into_iter());
        Box::new(walk.map(|_index, pos| Ok(pos)))
    }
}

impl ToPredicateFn for EagerRevset {
    fn to_predicate_fn<'a>(&self) -> BoxedPredicateFn<'a>
    where
        Self: 'a,
    {
        let walk = EagerRevWalk::new(self.positions.clone().into_iter());
        predicate_fn_from_rev_walk(walk)
    }
}

/// Adapter for infallible `RevWalk` of `GlobalCommitPosition`s.
struct RevWalkRevset<W> {
    walk: W,
}

impl<W> fmt::Debug for RevWalkRevset<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RevWalkRevset").finish_non_exhaustive()
    }
}

impl<W> InternalRevset for RevWalkRevset<W>
where
    W: RevWalk<CompositeIndex, Item = GlobalCommitPosition> + Clone,
{
    fn positions<'a>(&self) -> BoxedRevWalk<'a>
    where
        Self: 'a,
    {
        Box::new(self.walk.clone().map(|_index, pos| Ok(pos)))
    }
}

impl<W> ToPredicateFn for RevWalkRevset<W>
where
    W: RevWalk<CompositeIndex, Item = GlobalCommitPosition> + Clone,
{
    fn to_predicate_fn<'a>(&self) -> BoxedPredicateFn<'a>
    where
        Self: 'a,
    {
        predicate_fn_from_rev_walk(self.walk.clone())
    }
}

fn predicate_fn_from_rev_walk<'a, W>(walk: W) -> BoxedPredicateFn<'a>
where
    W: RevWalk<CompositeIndex, Item = GlobalCommitPosition> + 'a,
{
    let mut walk = walk.peekable();
    Box::new(move |index, entry_pos| {
        while walk.next_if(index, |&pos| pos > entry_pos).is_some() {
            continue;
        }
        Ok(walk.next_if(index, |&pos| pos == entry_pos).is_some())
    })
}

#[derive(Debug)]
struct FilterRevset<S, P> {
    candidates: S,
    predicate: P,
}

impl<S, P> InternalRevset for FilterRevset<S, P>
where
    S: InternalRevset,
    P: ToPredicateFn,
{
    fn positions<'a>(&self) -> BoxedRevWalk<'a>
    where
        Self: 'a,
    {
        let mut p = self.predicate.to_predicate_fn();
        Box::new(self.candidates.positions().filter_map(move |index, pos| {
            pos.and_then(|pos| Ok(p(index, pos)?.then_some(pos)))
                .transpose()
        }))
    }
}

impl<S, P> ToPredicateFn for FilterRevset<S, P>
where
    S: ToPredicateFn,
    P: ToPredicateFn,
{
    fn to_predicate_fn<'a>(&self) -> BoxedPredicateFn<'a>
    where
        Self: 'a,
    {
        let mut p1 = self.candidates.to_predicate_fn();
        let mut p2 = self.predicate.to_predicate_fn();
        Box::new(move |index, pos| Ok(p1(index, pos)? && p2(index, pos)?))
    }
}

#[derive(Debug)]
struct NotInPredicate<S>(S);

impl<S: ToPredicateFn> ToPredicateFn for NotInPredicate<S> {
    fn to_predicate_fn<'a>(&self) -> BoxedPredicateFn<'a>
    where
        Self: 'a,
    {
        let mut p = self.0.to_predicate_fn();
        Box::new(move |index, pos| Ok(!p(index, pos)?))
    }
}

#[derive(Debug)]
struct UnionRevset<S1, S2> {
    set1: S1,
    set2: S2,
}

impl<S1, S2> InternalRevset for UnionRevset<S1, S2>
where
    S1: InternalRevset,
    S2: InternalRevset,
{
    fn membership(&self) -> Option<BoxedPredicateFn<'static>> {
        let mut left = self.set1.membership()?;
        let mut right = self.set2.membership()?;
        Some(Box::new(move |index, pos| {
            Ok(left(index, pos)? || right(index, pos)?)
        }))
    }

    fn positions<'a>(&self) -> BoxedRevWalk<'a>
    where
        Self: 'a,
    {
        Box::new(union_by(
            self.set1.positions(),
            self.set2.positions(),
            |pos1, pos2| pos1.cmp(pos2).reverse(),
        ))
    }
}

impl<S1, S2> ToPredicateFn for UnionRevset<S1, S2>
where
    S1: ToPredicateFn,
    S2: ToPredicateFn,
{
    fn to_predicate_fn<'a>(&self) -> BoxedPredicateFn<'a>
    where
        Self: 'a,
    {
        let mut p1 = self.set1.to_predicate_fn();
        let mut p2 = self.set2.to_predicate_fn();
        Box::new(move |index, pos| Ok(p1(index, pos)? || p2(index, pos)?))
    }
}

/// `RevWalk` node that merges two sorted walk nodes.
///
/// The input items should be sorted in ascending order by the `cmp` function.
struct UnionRevWalk<I: ?Sized, W1: RevWalk<I>, W2: RevWalk<I>, C> {
    walk1: PeekableRevWalk<I, W1>,
    walk2: PeekableRevWalk<I, W2>,
    cmp: C,
}

impl<I, T, E, W1, W2, C> RevWalk<I> for UnionRevWalk<I, W1, W2, C>
where
    I: ?Sized,
    W1: RevWalk<I, Item = Result<T, E>>,
    W2: RevWalk<I, Item = Result<T, E>>,
    C: FnMut(&T, &T) -> Ordering,
{
    type Item = W1::Item;

    fn next(&mut self, index: &I) -> Option<Self::Item> {
        match (self.walk1.peek(index), self.walk2.peek(index)) {
            (None, _) => self.walk2.next(index),
            (_, None) => self.walk1.next(index),
            (Some(Ok(item1)), Some(Ok(item2))) => match (self.cmp)(item1, item2) {
                Ordering::Less => self.walk1.next(index),
                Ordering::Equal => {
                    self.walk2.next(index);
                    self.walk1.next(index)
                }
                Ordering::Greater => self.walk2.next(index),
            },
            (Some(Err(_)), _) => self.walk1.next(index),
            (_, Some(Err(_))) => self.walk2.next(index),
        }
    }
}

fn union_by<I, T, E, W1, W2, C>(walk1: W1, walk2: W2, cmp: C) -> UnionRevWalk<I, W1, W2, C>
where
    I: ?Sized,
    W1: RevWalk<I, Item = Result<T, E>>,
    W2: RevWalk<I, Item = Result<T, E>>,
    C: FnMut(&T, &T) -> Ordering,
{
    UnionRevWalk {
        walk1: walk1.peekable(),
        walk2: walk2.peekable(),
        cmp,
    }
}

#[derive(Debug)]
struct IntersectionRevset<S1, S2> {
    set1: S1,
    set2: S2,
}

impl<S1, S2> InternalRevset for IntersectionRevset<S1, S2>
where
    S1: InternalRevset,
    S2: InternalRevset,
{
    fn membership(&self) -> Option<BoxedPredicateFn<'static>> {
        let mut left = self.set1.membership()?;
        let mut right = self.set2.membership()?;
        Some(Box::new(move |index, pos| {
            Ok(left(index, pos)? && right(index, pos)?)
        }))
    }

    fn positions<'a>(&self) -> BoxedRevWalk<'a>
    where
        Self: 'a,
    {
        if let Some(mut predicate) = self
            .set2
            .membership()
            .filter(|_| self.set1.membership().is_some())
        {
            return Box::new(self.set1.positions().filter_map(move |index, pos| {
                pos.and_then(|pos| Ok(predicate(index, pos)?.then_some(pos)))
                    .transpose()
            }));
        }
        Box::new(intersection_by(
            self.set1.positions(),
            self.set2.positions(),
            |pos1, pos2| pos1.cmp(pos2).reverse(),
        ))
    }
}

impl<S1, S2> ToPredicateFn for IntersectionRevset<S1, S2>
where
    S1: ToPredicateFn,
    S2: ToPredicateFn,
{
    fn to_predicate_fn<'a>(&self) -> BoxedPredicateFn<'a>
    where
        Self: 'a,
    {
        let mut p1 = self.set1.to_predicate_fn();
        let mut p2 = self.set2.to_predicate_fn();
        Box::new(move |index, pos| Ok(p1(index, pos)? && p2(index, pos)?))
    }
}

/// `RevWalk` node that intersects two sorted walk nodes.
///
/// The input items should be sorted in ascending order by the `cmp` function.
struct IntersectionRevWalk<I: ?Sized, W1: RevWalk<I>, W2: RevWalk<I>, C> {
    walk1: PeekableRevWalk<I, W1>,
    walk2: PeekableRevWalk<I, W2>,
    cmp: C,
}

impl<I, T, E, W1, W2, C> RevWalk<I> for IntersectionRevWalk<I, W1, W2, C>
where
    I: ?Sized,
    W1: RevWalk<I, Item = Result<T, E>>,
    W2: RevWalk<I, Item = Result<T, E>>,
    C: FnMut(&T, &T) -> Ordering,
{
    type Item = W1::Item;

    fn next(&mut self, index: &I) -> Option<Self::Item> {
        loop {
            match (self.walk1.peek(index), self.walk2.peek(index)) {
                (None, _) => {
                    return None;
                }
                (_, None) => {
                    return None;
                }
                (Some(Ok(item1)), Some(Ok(item2))) => match (self.cmp)(item1, item2) {
                    Ordering::Less => {
                        self.walk1.next(index);
                    }
                    Ordering::Equal => {
                        self.walk2.next(index);
                        return self.walk1.next(index);
                    }
                    Ordering::Greater => {
                        self.walk2.next(index);
                    }
                },
                (Some(Err(_)), _) => {
                    return self.walk1.next(index);
                }
                (_, Some(Err(_))) => {
                    return self.walk2.next(index);
                }
            }
        }
    }
}

fn intersection_by<I, T, E, W1, W2, C>(
    walk1: W1,
    walk2: W2,
    cmp: C,
) -> IntersectionRevWalk<I, W1, W2, C>
where
    I: ?Sized,
    W1: RevWalk<I, Item = Result<T, E>>,
    W2: RevWalk<I, Item = Result<T, E>>,
    C: FnMut(&T, &T) -> Ordering,
{
    IntersectionRevWalk {
        walk1: walk1.peekable(),
        walk2: walk2.peekable(),
        cmp,
    }
}

#[derive(Debug)]
struct DifferenceRevset<S1, S2> {
    // The minuend (what to subtract from)
    set1: S1,
    // The subtrahend (what to subtract)
    set2: S2,
}

impl<S1, S2> InternalRevset for DifferenceRevset<S1, S2>
where
    S1: InternalRevset,
    S2: InternalRevset,
{
    fn membership(&self) -> Option<BoxedPredicateFn<'static>> {
        let mut left = self.set1.membership()?;
        let mut right = self.set2.membership()?;
        Some(Box::new(move |index, pos| {
            Ok(left(index, pos)? && !right(index, pos)?)
        }))
    }

    fn positions<'a>(&self) -> BoxedRevWalk<'a>
    where
        Self: 'a,
    {
        if let Some(mut predicate) = self
            .set2
            .membership()
            .filter(|_| self.set1.membership().is_some())
        {
            return Box::new(self.set1.positions().filter_map(move |index, pos| {
                pos.and_then(|pos| Ok((!predicate(index, pos)?).then_some(pos)))
                    .transpose()
            }));
        }
        Box::new(difference_by(
            self.set1.positions(),
            self.set2.positions(),
            |pos1, pos2| pos1.cmp(pos2).reverse(),
        ))
    }
}

impl<S1, S2> ToPredicateFn for DifferenceRevset<S1, S2>
where
    S1: ToPredicateFn,
    S2: ToPredicateFn,
{
    fn to_predicate_fn<'a>(&self) -> BoxedPredicateFn<'a>
    where
        Self: 'a,
    {
        let mut p1 = self.set1.to_predicate_fn();
        let mut p2 = self.set2.to_predicate_fn();
        Box::new(move |index, pos| Ok(p1(index, pos)? && !p2(index, pos)?))
    }
}

/// `RevWalk` node that subtracts `walk2` items from `walk1`.
///
/// The input items should be sorted in ascending order by the `cmp` function.
struct DifferenceRevWalk<I: ?Sized, W1: RevWalk<I>, W2: RevWalk<I>, C> {
    walk1: PeekableRevWalk<I, W1>,
    walk2: PeekableRevWalk<I, W2>,
    cmp: C,
}

impl<I, T, E, W1, W2, C> RevWalk<I> for DifferenceRevWalk<I, W1, W2, C>
where
    I: ?Sized,
    W1: RevWalk<I, Item = Result<T, E>>,
    W2: RevWalk<I, Item = Result<T, E>>,
    C: FnMut(&T, &T) -> Ordering,
{
    type Item = W1::Item;

    fn next(&mut self, index: &I) -> Option<Self::Item> {
        loop {
            match (self.walk1.peek(index), self.walk2.peek(index)) {
                (None, _) => {
                    return None;
                }
                (_, None) => {
                    return self.walk1.next(index);
                }
                (Some(Ok(item1)), Some(Ok(item2))) => match (self.cmp)(item1, item2) {
                    Ordering::Less => {
                        return self.walk1.next(index);
                    }
                    Ordering::Equal => {
                        self.walk2.next(index);
                        self.walk1.next(index);
                    }
                    Ordering::Greater => {
                        self.walk2.next(index);
                    }
                },
                (Some(Err(_)), _) => {
                    return self.walk1.next(index);
                }
                (_, Some(Err(_))) => {
                    return self.walk2.next(index);
                }
            }
        }
    }
}

fn difference_by<I, T, E, W1, W2, C>(
    walk1: W1,
    walk2: W2,
    cmp: C,
) -> DifferenceRevWalk<I, W1, W2, C>
where
    I: ?Sized,
    W1: RevWalk<I, Item = Result<T, E>>,
    W2: RevWalk<I, Item = Result<T, E>>,
    C: FnMut(&T, &T) -> Ordering,
{
    DifferenceRevWalk {
        walk1: walk1.peekable(),
        walk2: walk2.peekable(),
        cmp,
    }
}

pub(super) fn evaluate<I: AsCompositeIndex + Clone>(
    expression: &ResolvedExpression,
    store: &Arc<Store>,
    index: I,
) -> Result<RevsetImpl<I>, RevsetEvaluationError> {
    let context = EvaluationContext {
        store: store.clone(),
        index: index.as_composite(),
        explicit_positions: OnceCell::new(),
    };
    let internal_revset = context.evaluate(expression)?;
    Ok(RevsetImpl::new(internal_revset, index))
}

struct EvaluationContext<'index> {
    store: Arc<Store>,
    index: &'index CompositeIndex,
    explicit_positions: OnceCell<(&'index [CommitId], Vec<GlobalCommitPosition>)>,
}

fn to_u32_generation_range(range: &Range<u64>) -> Result<Range<u32>, RevsetEvaluationError> {
    let start = range.start.try_into().map_err(|_| {
        RevsetEvaluationError::Other(
            format!("Lower bound of generation ({}) is too large", range.start).into(),
        )
    })?;
    let end = range.end.try_into().unwrap_or(u32::MAX);
    Ok(start..end)
}

impl<'index> EvaluationContext<'index> {
    fn ancestor_walk(
        &self,
        parents: &Range<u32>,
    ) -> Result<RevWalkBuilder<'_>, RevsetEvaluationError> {
        let builder = RevWalkBuilder::new(self.index).wanted_parents_range(parents.clone());
        if parents == &PARENTS_RANGE_FULL {
            return Ok(builder);
        }
        let mut boundaries = BTreeMap::new();
        let index = self.index.commits();
        for id in self.store.backend().incomplete_parent_commits()? {
            let Some(pos) = index.try_commit_id_to_pos(&id) else {
                continue;
            };
            let commit = self.store.get_commit(&id)?;
            let visible = commit.parent_ids();
            let selected = commit
                .raw_parent_ids()?
                .into_iter()
                .enumerate()
                .filter(|(slot, parent)| {
                    parents.contains(&(*slot as u32)) && visible.contains(parent)
                })
                .filter_map(|(_, parent)| index.try_commit_id_to_pos(&parent))
                .collect();
            boundaries.insert(pos, selected);
        }
        Ok(builder.boundary_parents(boundaries))
    }

    fn evaluate(
        &self,
        expression: &'index ResolvedExpression,
    ) -> Result<Box<dyn InternalRevset>, RevsetEvaluationError> {
        let index = self.index;
        match expression {
            ResolvedExpression::Commits(commit_ids) => {
                Ok(Box::new(self.revset_for_commit_ids(commit_ids)?))
            }
            ResolvedExpression::Ancestors {
                heads,
                generation,
                parents_range,
            } => {
                let head_set = self.evaluate(heads)?;
                let head_positions = head_set.positions().attach(index);
                let head_positions: Vec<_> = head_positions.try_collect()?;
                if generation == &GENERATION_RANGE_FULL
                    && parents_range == &PARENTS_RANGE_FULL
                    && index.graph_cache().is_some()
                    && index.readonly_commits().is_some()
                {
                    return Ok(Box::new(CompressedRevset {
                        heads: CompressedHeads::Positions(head_positions),
                        roots: CompressedHeads::Positions(Vec::new()),
                    }));
                }
                let builder = self
                    .ancestor_walk(parents_range)?
                    .wanted_heads(head_positions);
                if generation == &GENERATION_RANGE_FULL {
                    let walk = builder.ancestors().detach();
                    Ok(Box::new(RevWalkRevset { walk }))
                } else {
                    let generation = to_u32_generation_range(generation)?;
                    let walk = builder
                        .ancestors_filtered_by_generation(generation)
                        .detach();
                    Ok(Box::new(RevWalkRevset { walk }))
                }
            }
            ResolvedExpression::Range {
                roots,
                heads,
                generation,
                parents_range,
            } => {
                let root_set = self.evaluate(roots)?;
                let root_positions: Vec<_> = root_set.positions().attach(index).try_collect()?;
                // Pre-filter heads so queries like 'immutable_heads()..' can
                // terminate early. immutable_heads() usually includes some
                // visible heads, which can be trivially rejected.
                let head_set = self.evaluate(heads)?;
                let head_positions = difference_by(
                    head_set.positions(),
                    EagerRevWalk::new(root_positions.iter().copied().map(Ok)),
                    |pos1, pos2| pos1.cmp(pos2).reverse(),
                )
                .attach(index);
                let head_positions: Vec<_> = head_positions.try_collect()?;
                if generation == &GENERATION_RANGE_FULL
                    && parents_range == &PARENTS_RANGE_FULL
                    && index.graph_cache().is_some()
                    && index.readonly_commits().is_some()
                {
                    return Ok(Box::new(CompressedRevset {
                        heads: CompressedHeads::Positions(head_positions),
                        roots: CompressedHeads::Positions(root_positions),
                    }));
                }
                let builder = self
                    .ancestor_walk(parents_range)?
                    .wanted_heads(head_positions)
                    .unwanted_roots(root_positions);
                if generation == &GENERATION_RANGE_FULL {
                    let walk = builder.ancestors().detach();
                    Ok(Box::new(RevWalkRevset { walk }))
                } else {
                    let generation = to_u32_generation_range(generation)?;
                    let walk = builder
                        .ancestors_filtered_by_generation(generation)
                        .detach();
                    Ok(Box::new(RevWalkRevset { walk }))
                }
            }
            ResolvedExpression::DagRange {
                roots,
                heads,
                generation_from_roots,
            } => {
                let root_set = self.evaluate(roots)?;
                let root_positions = root_set.positions().attach(index);
                let head_set = self.evaluate(heads)?;
                let head_positions = head_set.positions().attach(index);
                let builder =
                    RevWalkBuilder::new(index).wanted_heads(head_positions.try_collect()?);
                if generation_from_roots == &(1..2) {
                    let root_positions: HashSet<_> = root_positions.try_collect()?;
                    let walk = builder
                        .ancestors_until_roots(root_positions.iter().copied())
                        .detach();
                    let candidates = RevWalkRevset { walk };
                    let predicate = as_pure_predicate_fn(move |index, pos| {
                        Ok(index
                            .commits()
                            .entry_by_pos(pos)
                            .parent_positions()
                            .iter()
                            .any(|parent_pos| root_positions.contains(parent_pos)))
                    });
                    // TODO: Suppose heads include all visible heads, ToPredicateFn version can be
                    // optimized to only test the predicate()
                    Ok(Box::new(FilterRevset {
                        candidates,
                        predicate,
                    }))
                } else if generation_from_roots == &GENERATION_RANGE_FULL {
                    let mut positions = builder
                        .descendants(root_positions.try_collect()?)
                        .collect_vec();
                    positions.reverse();
                    Ok(Box::new(EagerRevset { positions }))
                } else {
                    // For small generation range, it might be better to build a reachable map
                    // with generation bit set, which can be calculated incrementally from roots:
                    //   reachable[pos] = (reachable[parent_pos] | ...) << 1
                    let mut positions = builder
                        .descendants_filtered_by_generation(
                            root_positions.try_collect()?,
                            to_u32_generation_range(generation_from_roots)?,
                        )
                        .map(|Reverse(pos)| pos)
                        .collect_vec();
                    positions.reverse();
                    Ok(Box::new(EagerRevset { positions }))
                }
            }
            ResolvedExpression::Reachable { sources, domain } => {
                let mut sets = union_find::UnionFind::<GlobalCommitPosition>::new();

                // Compute all reachable subgraphs.
                let domain_revset = self.evaluate(domain)?;
                let domain_vec: Vec<_> = domain_revset.positions().attach(index).try_collect()?;
                let domain_set: HashSet<_> = domain_vec.iter().copied().collect();
                for pos in &domain_set {
                    for parent_pos in index.commits().entry_by_pos(*pos).parent_positions() {
                        if domain_set.contains(&parent_pos) {
                            sets.union(*pos, parent_pos);
                        }
                    }
                }
                // `UnionFind::find` is somewhat slow, so it's faster to only do this once and
                // then cache the result.
                let domain_reps = domain_vec.iter().map(|&pos| sets.find(pos)).collect_vec();

                // Identify disjoint sets reachable from sources. Using a predicate here can be
                // significantly faster for cases like `reachable(filter, X)`, since the filter
                // can be checked for only commits in `X` instead of for all visible commits,
                // and the difference is usually negligible for non-filter revsets.
                let sources_revset = self.evaluate(sources)?;
                let mut sources_predicate = sources_revset.to_predicate_fn();
                let mut set_reps = HashSet::new();
                for (&pos, &rep) in domain_vec.iter().zip(&domain_reps) {
                    // Skip evaluating predicate if `rep` has already been added.
                    if set_reps.contains(&rep) {
                        continue;
                    }
                    if sources_predicate(index, pos)? {
                        set_reps.insert(rep);
                    }
                }

                let positions = domain_vec
                    .into_iter()
                    .zip(domain_reps)
                    .filter_map(|(pos, rep)| set_reps.contains(&rep).then_some(pos))
                    .collect_vec();
                Ok(Box::new(EagerRevset { positions }))
            }
            ResolvedExpression::Heads(candidates) => {
                let candidate_set = self.evaluate(candidates)?;
                let positions = compressed::heads(
                    index,
                    candidate_set.positions().attach(index).try_collect()?,
                );
                Ok(Box::new(EagerRevset { positions }))
            }
            ResolvedExpression::HeadsRange {
                roots,
                heads,
                parents_range,
                filter,
            } => {
                let root_set = self.evaluate(roots)?;
                let root_positions: Vec<_> = root_set.positions().attach(index).try_collect()?;
                // Pre-filter heads so queries like 'immutable_heads()..' can
                // terminate early. immutable_heads() usually includes some
                // visible heads, which can be trivially rejected.
                let head_set = self.evaluate(heads)?;
                let head_positions = difference_by(
                    head_set.positions(),
                    EagerRevWalk::new(root_positions.iter().copied().map(Ok)),
                    |pos1, pos2| pos1.cmp(pos2).reverse(),
                )
                .attach(index)
                .try_collect()?;
                let positions = if let Some(filter) = filter {
                    let mut filter = self.evaluate_predicate(filter)?.to_predicate_fn();
                    compressed::heads_from_range_and_filter(
                        index,
                        root_positions,
                        head_positions,
                        parents_range,
                        |pos| filter(index, pos),
                    )?
                } else {
                    let Ok(positions) = compressed::heads_from_range_and_filter::<Infallible>(
                        index,
                        root_positions,
                        head_positions,
                        parents_range,
                        |_| Ok(true),
                    );
                    positions
                };
                Ok(Box::new(EagerRevset { positions }))
            }
            ResolvedExpression::Roots(candidates) => {
                let mut positions: Vec<_> = self
                    .evaluate(candidates)?
                    .positions()
                    .attach(index)
                    .try_collect()?;
                let filled = RevWalkBuilder::new(index)
                    .wanted_heads(positions.clone())
                    .descendants(positions.iter().copied().collect())
                    .collect_positions_set();
                positions.retain(|&pos| {
                    !index
                        .commits()
                        .entry_by_pos(pos)
                        .parent_positions()
                        .iter()
                        .any(|parent| filled.contains(parent))
                });
                Ok(Box::new(EagerRevset { positions }))
            }
            ResolvedExpression::Forks { heads } => {
                let head_positions = self
                    .evaluate(heads)?
                    .positions()
                    .attach(index)
                    .try_collect()?;
                let mut child_counts: HashMap<GlobalCommitPosition, u32> = HashMap::new();
                let walk = RevWalkBuilder::new(index)
                    .wanted_heads(head_positions)
                    .ancestors()
                    .detach()
                    .filter_map(move |index: &CompositeIndex, pos| {
                        let is_fork = child_counts.remove(&pos).unwrap_or(0) >= 2;
                        for parent in index.commits().entry_by_pos(pos).parent_positions() {
                            *child_counts.entry(parent).or_insert(0) += 1;
                        }
                        is_fork.then_some(pos)
                    });
                Ok(Box::new(RevWalkRevset { walk }))
            }
            ResolvedExpression::ForkPoint(expression) => {
                let expression_set = self.evaluate(expression)?;
                let mut expression_positions_iter = expression_set.positions().attach(index);
                let Some(position) = expression_positions_iter.next() else {
                    return Ok(Box::new(EagerRevset::empty()));
                };
                let mut positions = vec![position?];
                for position in expression_positions_iter {
                    positions = index
                        .commits()
                        .common_ancestors_pos(positions, vec![position?]);
                }
                Ok(Box::new(EagerRevset { positions }))
            }
            ResolvedExpression::MergePoint {
                roots,
                visible_heads,
            } => {
                let mut root_position_iter = self.evaluate(roots)?.positions().attach(index);
                let Some(position) = root_position_iter.next() else {
                    return Ok(Box::new(EagerRevset::empty()));
                };
                let visible_head_positions = self
                    .evaluate(visible_heads)?
                    .positions()
                    .attach(index)
                    .try_collect()?;
                let mut candidates = RevWalkBuilder::new(index)
                    .wanted_heads(visible_head_positions)
                    .descendants(maplit::hashset![position?])
                    .collect_vec();
                candidates.reverse();
                for position in root_position_iter {
                    let descendants = RevWalkBuilder::new(index)
                        .wanted_heads(candidates.clone())
                        .descendants(maplit::hashset![position?])
                        .collect_positions_set();
                    candidates.retain(|pos| descendants.contains(pos));
                    if candidates.is_empty() {
                        return Ok(Box::new(EagerRevset::empty()));
                    }
                }
                let candidate_set: HashSet<_> = candidates.iter().copied().collect();
                candidates.retain(|&pos| {
                    !index
                        .commits()
                        .entry_by_pos(pos)
                        .parent_positions()
                        .iter()
                        .any(|parent| candidate_set.contains(parent))
                });
                Ok(Box::new(EagerRevset {
                    positions: candidates,
                }))
            }
            ResolvedExpression::Bisect(candidates) => {
                let set = self.evaluate(candidates)?;
                // TODO: Make this more correct in non-linear history
                let candidate_positions: Vec<_> = set.positions().attach(index).try_collect()?;
                let positions = if candidate_positions.is_empty() {
                    candidate_positions
                } else {
                    vec![candidate_positions[candidate_positions.len() / 2]]
                };
                Ok(Box::new(EagerRevset { positions }))
            }
            ResolvedExpression::Latest { candidates, count } => {
                let candidate_set = self.evaluate(candidates)?;
                Ok(Box::new(self.take_latest_revset(&*candidate_set, *count)?))
            }
            ResolvedExpression::HasSize { candidates, count } => {
                let set = self.evaluate(candidates)?;
                let positions: Vec<_> = set
                    .positions()
                    .attach(index)
                    .take(count.saturating_add(1))
                    .try_collect()?;
                if positions.len() != *count {
                    let message = if positions.len() > *count {
                        // https://github.com/jj-vcs/jj/pull/7252#pullrequestreview-3236259998
                        // In the default engine we have to evaluate the entire
                        // revset (which may be very large) to get an exact
                        // count; we would need to remove .take() above. Instead
                        // just give a vague error message.
                        format!("The revset has more than the expected {count} revisions")
                    } else {
                        format!(
                            "The revset has fewer than the expected {count} revisions (got {})",
                            positions.len()
                        )
                    };
                    return Err(RevsetEvaluationError::Other(message.into()));
                }
                Ok(Box::new(EagerRevset { positions }))
            }
            ResolvedExpression::Coalesce(expression1, expression2) => {
                let set1 = self.evaluate(expression1)?;
                if set1.positions().attach(index).next().is_some() {
                    Ok(set1)
                } else {
                    self.evaluate(expression2)
                }
            }
            ResolvedExpression::Union(expression1, expression2) => {
                let set1 = self.evaluate(expression1)?;
                let set2 = self.evaluate(expression2)?;
                if let (Some(left), Some(right)) = (set1.compressed_spec(), set2.compressed_spec())
                    && left.roots.is_empty()
                    && right.roots.is_empty()
                {
                    return Ok(Box::new(CompressedRevset {
                        heads: left.heads.union(right.heads),
                        roots: left.roots,
                    }));
                }
                Ok(Box::new(UnionRevset { set1, set2 }))
            }
            ResolvedExpression::FilterWithin {
                candidates,
                predicate,
            } => Ok(Box::new(FilterRevset {
                candidates: self.evaluate(candidates)?,
                predicate: self.evaluate_predicate(predicate)?,
            })),
            ResolvedExpression::Intersection(expression1, expression2) => {
                let set1 = self.evaluate(expression1)?;
                let set2 = self.evaluate(expression2)?;
                if let (Some(left), Some(right)) = (set1.compressed_spec(), set2.compressed_spec())
                {
                    return Ok(Box::new(CompressedRevset {
                        heads: CompressedHeads::Common(Box::new(left.heads), Box::new(right.heads)),
                        roots: left.roots.union(right.roots),
                    }));
                }
                Ok(Box::new(IntersectionRevset { set1, set2 }))
            }
            ResolvedExpression::Difference(expression1, expression2) => {
                let set1 = self.evaluate(expression1)?;
                let set2 = self.evaluate(expression2)?;
                if let (Some(left), Some(right)) = (set1.compressed_spec(), set2.compressed_spec())
                    && right.roots.is_empty()
                {
                    return Ok(Box::new(CompressedRevset {
                        heads: left.heads,
                        roots: left.roots.union(right.heads),
                    }));
                }
                Ok(Box::new(DifferenceRevset { set1, set2 }))
            }
        }
    }

    fn evaluate_predicate(
        &self,
        expression: &'index ResolvedPredicateExpression,
    ) -> Result<Box<dyn ToPredicateFn>, RevsetEvaluationError> {
        match expression {
            ResolvedPredicateExpression::Filter(predicate) => {
                Ok(build_predicate_fn(self.store.clone(), predicate))
            }
            ResolvedPredicateExpression::Divergent { visible_heads } => {
                let composite = self.index.as_composite().commits();
                let mut reachable_set = AncestorsBitSet::with_capacity(composite.num_commits());
                for id in visible_heads {
                    reachable_set.add_head(composite.commit_id_to_pos(id)?);
                }
                let reachable_set = Rc::new(RefCell::new(reachable_set));
                Ok(box_pure_predicate_fn(
                    move |index: &CompositeIndex, pos: GlobalCommitPosition| {
                        let commits = index.commits();

                        match commits.resolve_change_id_prefix(&HexPrefix::from_id(
                            &commits.entry_by_pos(pos).change_id(),
                        )) {
                            PrefixResolution::NoMatch => {
                                panic!("the commit itself should be reachable")
                            }
                            PrefixResolution::SingleMatch((_change_id, positions)) => {
                                let mut reachable_set = reachable_set.borrow_mut();
                                let targets = commits.resolve_change_targets_for_positions(
                                    &positions,
                                    &mut reachable_set,
                                );
                                Ok(targets.is_divergent())
                            }
                            PrefixResolution::AmbiguousMatch => {
                                panic!("complete change_id should be unambiguous")
                            }
                        }
                    },
                ))
            }
            ResolvedPredicateExpression::Set(expression) => Ok(self.evaluate(expression)?),
            ResolvedPredicateExpression::NotIn(complement) => {
                let set = self.evaluate_predicate(complement)?;
                Ok(Box::new(NotInPredicate(set)))
            }
            ResolvedPredicateExpression::Union(expression1, expression2) => {
                let set1 = self.evaluate_predicate(expression1)?;
                let set2 = self.evaluate_predicate(expression2)?;
                Ok(Box::new(UnionRevset { set1, set2 }))
            }
            ResolvedPredicateExpression::Intersection(expression1, expression2) => {
                let set1 = self.evaluate_predicate(expression1)?;
                let set2 = self.evaluate_predicate(expression2)?;
                Ok(Box::new(IntersectionRevset { set1, set2 }))
            }
        }
    }

    fn revset_for_commit_ids(
        &self,
        commit_ids: &'index [CommitId],
    ) -> Result<EagerRevset, RevsetEvaluationError> {
        // A rewrite asks for descendants of the remapped commits minus those
        // same commits. Visibility resolution also prepends both lists to
        // the heads. Reuse only exact copies within this index evaluation.
        let mut rest = commit_ids;
        let mut positions = Vec::new();
        if let Some((ids, known)) = self.explicit_positions.get()
            && let Some(suffix) = rest.strip_prefix(*ids)
        {
            rest = suffix;
            while let Some(suffix) = rest.strip_prefix(*ids) {
                rest = suffix;
            }
            positions = known.clone();
            if rest.is_empty() {
                return Ok(EagerRevset { positions });
            }
        }
        // Resolving multiple heads probes unrelated graph pages in each
        // segment. Keep single-revision queries demand-paged.
        if rest.len() >= 4
            && let Some(segment) = self.index.readonly_commits()
        {
            segment.prefetch();
        }

        positions.reserve(rest.len());
        for id in rest {
            positions.push(self.index.commits().commit_id_to_pos(id)?);
        }
        positions.sort_unstable_by_key(|&pos| Reverse(pos));
        positions.dedup();
        // Keep at most one list of positions. The expression owns the IDs.
        if (64..=65_536).contains(&commit_ids.len()) {
            self.explicit_positions
                .get_or_init(|| (commit_ids, positions.clone()));
        }
        Ok(EagerRevset { positions })
    }

    fn take_latest_revset(
        &self,
        candidate_set: &dyn InternalRevset,
        count: usize,
    ) -> Result<EagerRevset, RevsetEvaluationError> {
        if count == 0 {
            return Ok(EagerRevset::empty());
        }

        #[derive(Clone, Eq, Ord, PartialEq, PartialOrd)]
        struct Item {
            timestamp: MillisSinceEpoch,
            pos: GlobalCommitPosition, // tie-breaker
        }

        let make_rev_item = |pos| -> Result<_, RevsetEvaluationError> {
            let entry = self.index.commits().entry_by_pos(pos?);
            let commit = self.store.get_commit(&entry.commit_id())?;
            Ok(Reverse(Item {
                timestamp: commit.committer().timestamp.timestamp,
                pos: entry.position(),
            }))
        };

        // Maintain min-heap containing the latest (greatest) count items. For small
        // count and large candidate set, this is probably cheaper than building vec
        // and applying selection algorithm.
        let mut candidate_iter = candidate_set
            .positions()
            .attach(self.index)
            .map(make_rev_item)
            .fuse();
        let mut latest_items: BinaryHeap<_> = candidate_iter.by_ref().take(count).try_collect()?;
        for item in candidate_iter {
            let item = item?;
            let mut earliest = latest_items.peek_mut().unwrap();
            if earliest.0 < item.0 {
                *earliest = item;
            }
        }

        assert!(latest_items.len() <= count);
        let mut positions = latest_items
            .into_iter()
            .map(|item| item.0.pos)
            .collect_vec();
        positions.sort_unstable_by_key(|&pos| Reverse(pos));
        Ok(EagerRevset { positions })
    }
}

struct PurePredicateFn<F>(F);

impl<F> fmt::Debug for PurePredicateFn<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PurePredicateFn").finish_non_exhaustive()
    }
}

impl<F> ToPredicateFn for PurePredicateFn<F>
where
    F: Fn(&CompositeIndex, GlobalCommitPosition) -> Result<bool, RevsetEvaluationError> + Clone,
{
    fn to_predicate_fn<'a>(&self) -> BoxedPredicateFn<'a>
    where
        Self: 'a,
    {
        Box::new(self.0.clone())
    }
}

fn as_pure_predicate_fn<F>(f: F) -> PurePredicateFn<F>
where
    F: Fn(&CompositeIndex, GlobalCommitPosition) -> Result<bool, RevsetEvaluationError> + Clone,
{
    PurePredicateFn(f)
}

fn box_pure_predicate_fn<'a, F>(f: F) -> Box<dyn ToPredicateFn + 'a>
where
    F: Fn(&CompositeIndex, GlobalCommitPosition) -> Result<bool, RevsetEvaluationError>
        + Clone
        + 'a,
{
    Box::new(PurePredicateFn(f))
}

fn build_predicate_fn(
    store: Arc<Store>,
    predicate: &RevsetFilterPredicate,
) -> Box<dyn ToPredicateFn> {
    match predicate {
        RevsetFilterPredicate::ParentCount(parent_count_range) => {
            let parent_count_range = parent_count_range.clone();
            box_pure_predicate_fn(move |index, pos| {
                let entry = index.commits().entry_by_pos(pos);
                let id = entry.commit_id();
                let count = if store.backend().missing_parent_ids(&id)?.is_empty() {
                    entry.num_parents()
                } else {
                    store.get_commit(&id)?.raw_parent_ids()?.len() as u32
                };
                Ok(parent_count_range.contains(&count))
            })
        }
        RevsetFilterPredicate::Description(expression) => {
            let matcher = Rc::new(expression.to_matcher());
            box_pure_predicate_fn(move |index, pos| {
                let entry = index.commits().entry_by_pos(pos);
                let commit = store.get_commit(&entry.commit_id())?;
                Ok(matcher.is_match(commit.description()))
            })
        }
        RevsetFilterPredicate::Subject(expression) => {
            let matcher = Rc::new(expression.to_matcher());
            box_pure_predicate_fn(move |index, pos| {
                let entry = index.commits().entry_by_pos(pos);
                let commit = store.get_commit(&entry.commit_id())?;
                Ok(matcher.is_match(commit.description().lines().next().unwrap_or_default()))
            })
        }
        RevsetFilterPredicate::AuthorName(expression) => {
            let matcher = Rc::new(expression.to_matcher());
            box_pure_predicate_fn(move |index, pos| {
                let entry = index.commits().entry_by_pos(pos);
                let commit = store.get_commit(&entry.commit_id())?;
                Ok(matcher.is_match(&commit.author().name))
            })
        }
        RevsetFilterPredicate::AuthorEmail(expression) => {
            let matcher = Rc::new(expression.to_matcher());
            box_pure_predicate_fn(move |index, pos| {
                let entry = index.commits().entry_by_pos(pos);
                let commit = store.get_commit(&entry.commit_id())?;
                Ok(matcher.is_match(&commit.author().email))
            })
        }
        RevsetFilterPredicate::AuthorDate(expression) => {
            let expression = *expression;
            box_pure_predicate_fn(move |index, pos| {
                let entry = index.commits().entry_by_pos(pos);
                let commit = store.get_commit(&entry.commit_id())?;
                let author_date = &commit.author().timestamp;
                Ok(expression.matches(author_date))
            })
        }
        RevsetFilterPredicate::CommitterName(expression) => {
            let matcher = Rc::new(expression.to_matcher());
            box_pure_predicate_fn(move |index, pos| {
                let entry = index.commits().entry_by_pos(pos);
                let commit = store.get_commit(&entry.commit_id())?;
                Ok(matcher.is_match(&commit.committer().name))
            })
        }
        RevsetFilterPredicate::CommitterEmail(expression) => {
            let matcher = Rc::new(expression.to_matcher());
            box_pure_predicate_fn(move |index, pos| {
                let entry = index.commits().entry_by_pos(pos);
                let commit = store.get_commit(&entry.commit_id())?;
                Ok(matcher.is_match(&commit.committer().email))
            })
        }
        RevsetFilterPredicate::CommitterDate(expression) => {
            let expression = *expression;
            box_pure_predicate_fn(move |index, pos| {
                let entry = index.commits().entry_by_pos(pos);
                let commit = store.get_commit(&entry.commit_id())?;
                let committer_date = &commit.committer().timestamp;
                Ok(expression.matches(committer_date))
            })
        }
        RevsetFilterPredicate::File(expr)
        | RevsetFilterPredicate::FileOrUnknown(expr)
        | RevsetFilterPredicate::RepeatedFileOrUnknown(expr) => {
            let cached_path = match predicate {
                RevsetFilterPredicate::RepeatedFileOrUnknown(FilesetExpression::Pattern(
                    FilePattern::FilePath(path),
                )) => Some((store.extension_cache::<AnnotationPaths>(), path.clone())),
                _ => None,
            };
            let selected_file = match predicate {
                RevsetFilterPredicate::FileOrUnknown(FilesetExpression::Pattern(
                    FilePattern::FilePath(path),
                )) if !path.is_root() && store.backend().tree_entry_reader().is_some() => {
                    Some(Rc::new(SelectedFile::new(path)))
                }
                _ => None,
            };
            let matcher: Rc<dyn Matcher> = expr.to_matcher().into();
            let include_unknown = !matches!(predicate, RevsetFilterPredicate::File(_));
            box_pure_predicate_fn(move |index, pos| {
                let result = has_changed_paths(
                    &store,
                    index,
                    pos,
                    &*matcher,
                    cached_path.as_ref(),
                    selected_file.as_deref(),
                );
                Ok(match_known_diff(result, true, include_unknown)?)
            })
        }
        RevsetFilterPredicate::Empty => box_pure_predicate_fn(move |index, pos| {
            let result = has_changed_paths(&store, index, pos, &EverythingMatcher, None, None);
            Ok(match_known_diff(result, false, false)?)
        }),
        RevsetFilterPredicate::DiffLines { text, files, side } => {
            let text_matcher = Rc::new(text.to_matcher());
            let files_matcher: Rc<dyn Matcher> = files.to_matcher().into();
            let side = *side;
            box_pure_predicate_fn(move |index, pos| {
                let narrowed_files_matcher;
                let files_matcher = if let Some(paths) = index.changed_paths().changed_paths(pos) {
                    let matched_paths = paths
                        .filter(|path| files_matcher.matches(path))
                        .collect_vec();
                    if matched_paths.is_empty() {
                        return Ok(false);
                    }
                    narrowed_files_matcher = FilesMatcher::new(matched_paths);
                    &narrowed_files_matcher
                } else {
                    &*files_matcher
                };
                let entry = index.commits().entry_by_pos(pos);
                let commit = store.get_commit(&entry.commit_id())?;
                let result = matches_diff_from_parent(
                    &store,
                    index,
                    &commit,
                    &text_matcher,
                    files_matcher,
                    side,
                )
                .block_on();
                Ok(match_known_diff(result, true, false)?)
            })
        }
        RevsetFilterPredicate::HasConflict => box_pure_predicate_fn(move |index, pos| {
            let entry = index.commits().entry_by_pos(pos);
            Ok(store.commit_has_conflict(&entry.commit_id())?)
        }),
        RevsetFilterPredicate::Signed => box_pure_predicate_fn(move |index, pos| {
            let entry = index.commits().entry_by_pos(pos);
            let commit = store.get_commit(&entry.commit_id())?;
            Ok(commit.is_signed())
        }),
        RevsetFilterPredicate::Extension(ext) => {
            let ext = ext.clone();
            box_pure_predicate_fn(move |index, pos| {
                let entry = index.commits().entry_by_pos(pos);
                let commit = store.get_commit(&entry.commit_id())?;
                Ok(ext.matches_commit(&commit))
            })
        }
    }
}

fn match_known_diff(
    result: BackendResult<bool>,
    expected: bool,
    include_unknown: bool,
) -> BackendResult<bool> {
    match result {
        Ok(matched) => Ok(matched == expected),
        Err(BackendError::MissingParentHistory { .. }) => Ok(include_unknown),
        Err(err) => Err(err),
    }
}

fn has_changed_paths(
    store: &Arc<Store>,
    index: &CompositeIndex,
    pos: GlobalCommitPosition,
    matcher: &dyn Matcher,
    cached_path: Option<&(Arc<AnnotationPaths>, RepoPathBuf)>,
    selected_file: Option<&SelectedFile>,
) -> BackendResult<bool> {
    let entry = index.commits().entry_by_pos(pos);
    let id = entry.commit_id();
    let matched = if let Some(mut paths) = index.changed_paths().changed_paths(pos) {
        Some(paths.any(|path| matcher.matches(path)))
    } else if entry.num_parents() == 1
        && let Some((cache, path)) = cached_path
    {
        cache.matches(store, &id, path)
    } else {
        None
    };
    if let Some(matched) = matched {
        // Older indexes may contain a comparison against projected parents.
        require_complete_parents(store, &id)?;
        return Ok(matched);
    }
    let commit = store.get_commit(&id)?;
    has_diff_from_parent(store, index, &commit, matcher, selected_file).block_on()
}

async fn has_diff_from_parent(
    store: &Arc<Store>,
    index: &CompositeIndex,
    commit: &Commit,
    matcher: &dyn Matcher,
    selected_file: Option<&SelectedFile>,
) -> BackendResult<bool> {
    let parents = commit.complete_parents().await?;
    if let [parent] = parents.as_slice() {
        // Fast path: no need to load the root tree
        let unchanged = commit.tree_ids() == parent.tree_ids();
        if matcher.visit(RepoPath::root()) == Visit::AllRecursively {
            return Ok(!unchanged);
        } else if unchanged {
            return Ok(false);
        }
    }

    // Conflict resolution is expensive, try that only for matched files.
    let from_tree = merge_commit_trees_no_resolve(store, index, &parents).await?;
    let to_tree = commit.tree();
    if let Some(file) = selected_file
        && let Some(reader) = store.backend().tree_entry_reader()
        && let Some(before) = from_tree.tree_ids().as_resolved()
        && let Some(after) = to_tree.tree_ids().as_resolved()
    {
        return file.changed(reader, before, after);
    }
    // TODO: handle copy tracking
    let mut tree_diff = from_tree.diff(&to_tree, matcher);
    // TODO: Resolve values concurrently
    while let Some(entry) = tree_diff.next().await {
        let mut values = entry.values?;
        values.before = resolve_file_values(store, &entry.path, values.before).await?;
        if !values.is_changed() {
            continue;
        }
        return Ok(true);
    }
    Ok(false)
}

async fn matches_diff_from_parent(
    store: &Arc<Store>,
    index: &CompositeIndex,
    commit: &Commit,
    text_matcher: &StringMatcher,
    files_matcher: &dyn Matcher,
    side: DiffMatchSide,
) -> BackendResult<bool> {
    let parents = commit.complete_parents().await?;
    // Conflict resolution is expensive, try that only for matched files.
    let from_tree = merge_commit_trees_no_resolve(store, index, &parents).await?;
    let to_tree = commit.tree();
    // TODO: handle copy tracking
    let mut tree_diff = from_tree.diff(&to_tree, files_matcher);
    // TODO: Resolve values concurrently
    while let Some(entry) = tree_diff.next().await {
        let mut values = entry.values?;
        values.before = resolve_file_values(store, &entry.path, values.before).await?;
        if !values.is_changed() {
            continue;
        }
        let conflict_labels = ConflictLabels::unlabeled();
        let left_future =
            materialize_tree_value(store, &entry.path, values.before, &conflict_labels);
        let right_future =
            materialize_tree_value(store, &entry.path, values.after, &conflict_labels);
        let (left_value, right_value) = futures::try_join!(left_future, right_future)?;
        let left_contents = to_file_content(&entry.path, left_value).await?;
        let right_contents = to_file_content(&entry.path, right_value).await?;
        let merge_options = store.merge_options();
        if diff_match_lines(
            &left_contents,
            &right_contents,
            text_matcher,
            merge_options,
            side,
        )? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn diff_match_lines(
    lefts: &Merge<BString>,
    rights: &Merge<BString>,
    matcher: &StringMatcher,
    merge_options: &MergeOptions,
    side: DiffMatchSide,
) -> BackendResult<bool> {
    // Filter lines prior to comparison. This might produce inferior hunks due
    // to lack of contexts, but is way faster than full diff.
    if side == DiffMatchSide::Either
        && let (Some(left), Some(right)) = (lefts.as_resolved(), rights.as_resolved())
    {
        let left_lines = matcher.match_lines(left);
        let right_lines = matcher.match_lines(right);
        Ok(left_lines.ne(right_lines))
    } else {
        let lefts: Merge<BString> = lefts.map(|text| matcher.match_lines(text).collect());
        let rights: Merge<BString> = rights.map(|text| matcher.match_lines(text).collect());
        let lefts = files::merge(&lefts, merge_options);
        let rights = files::merge(&rights, merge_options);
        let diff = ContentDiff::by_line(itertools::chain(&lefts, &rights));
        let mut hunks = files::conflict_diff_hunks(diff.hunks(), lefts.as_slice().len());
        let different = hunks.any(|hunk| {
            hunk.kind == DiffHunkKind::Different
                && match side {
                    DiffMatchSide::Either => true,
                    DiffMatchSide::Left => hunk.lefts.iter().any(|lines| !lines.is_empty()),
                    DiffMatchSide::Right => hunk.rights.iter().any(|lines| !lines.is_empty()),
                }
        });
        Ok(different)
    }
}

async fn to_file_content(
    path: &RepoPath,
    value: MaterializedTreeValue,
) -> BackendResult<Merge<BString>> {
    let empty = || Merge::resolved(BString::default());
    match value {
        MaterializedTreeValue::Absent => Ok(empty()),
        MaterializedTreeValue::AccessDenied(_) => Ok(empty()),
        MaterializedTreeValue::File(mut file) => {
            Ok(Merge::resolved(file.read_all(path).await?.into()))
        }
        MaterializedTreeValue::Symlink { id: _, target } => Ok(Merge::resolved(target.into())),
        MaterializedTreeValue::GitSubmodule(_) => Ok(empty()),
        MaterializedTreeValue::FileConflict(file) => Ok(file.contents),
        MaterializedTreeValue::OtherConflict { .. } => Ok(empty()),
        MaterializedTreeValue::Tree(id) => {
            panic!("Unexpected tree with id {id:?} in diff at path {path:?}");
        }
    }
}

#[cfg(test)]
pub(super) fn ancestor_query_for_test(
    index: CompositeIndex,
    heads: Vec<GlobalCommitPosition>,
    compressed: bool,
) -> RevsetImpl<CompositeIndex> {
    let inner: Box<dyn InternalRevset> = if compressed {
        Box::new(CompressedRevset {
            heads: CompressedHeads::Positions(heads),
            roots: CompressedHeads::Positions(Vec::new()),
        })
    } else {
        Box::new(RevWalkRevset {
            walk: RevWalkBuilder::new(&index)
                .wanted_heads(heads)
                .ancestors()
                .detach(),
        })
    };
    RevsetImpl::new(inner, index)
}

#[cfg(test)]
#[rustversion::attr(
    since(1.89),
    expect(clippy::cloned_ref_to_slice_refs, reason = "makes tests more readable")
)]
mod tests {
    use futures::TryStreamExt as _;
    use indoc::indoc;
    use jj_core::files::FileMergeHunkLevel;
    use jj_core::merge::SameChange;
    use jj_core::str_util::StringPattern;

    use super::*;
    use crate::DefaultMutableIndex;
    use crate::readonly::FieldLengths;
    use crate::test_util::TestResult;

    #[test]
    fn compressed_sets_match_full_sets_and_membership_order() {
        use tempfile::TempDir;

        use crate::skeleton::tests::cached_index;
        let parents = [
            vec![],
            vec![0],
            vec![1],
            vec![0],
            vec![3],
            vec![2, 4],
            vec![5],
            vec![6],
            vec![4],
            vec![8],
        ];
        for readonly_missing in [false, true] {
            let dir = TempDir::new().unwrap();
            let mut cached = cached_index(dir.path(), &parents);
            if readonly_missing {
                let source = cached
                    .as_composite()
                    .graph_cache()
                    .unwrap()
                    .clone()
                    .readonly();
                cached.set_graph_cache(source);
            } else {
                cached
                    .as_composite()
                    .graph_cache()
                    .unwrap()
                    .shared(cached.as_composite().commits())
                    .unwrap();
            }
            let index = cached.as_composite();
            let base = |heads: Vec<GlobalCommitPosition>, roots: Vec<GlobalCommitPosition>| {
                RevWalkBuilder::new(index)
                    .wanted_heads(heads)
                    .unwanted_roots(roots)
                    .ancestors()
                    .collect::<HashSet<_>>()
            };
            let left = base(vec![GlobalCommitPosition(7)], vec![GlobalCommitPosition(1)]);
            let right = base(vec![GlobalCommitPosition(9)], vec![]);
            let intersection: HashSet<_> = left.intersection(&right).copied().collect();
            let difference: HashSet<_> = left.difference(&right).copied().collect();
            for (spec, expected) in [
                (
                    CompressedRevset {
                        heads: CompressedHeads::Common(
                            Box::new(CompressedHeads::Positions(vec![GlobalCommitPosition(7)])),
                            Box::new(CompressedHeads::Positions(vec![GlobalCommitPosition(9)])),
                        ),
                        roots: CompressedHeads::Positions(vec![GlobalCommitPosition(1)]),
                    },
                    intersection,
                ),
                (
                    CompressedRevset {
                        heads: CompressedHeads::Positions(vec![GlobalCommitPosition(7)]),
                        roots: CompressedHeads::Positions(vec![
                            GlobalCommitPosition(1),
                            GlobalCommitPosition(9),
                        ]),
                    },
                    difference,
                ),
            ] {
                let mut expected_order: Vec<_> = expected.iter().copied().collect();
                expected_order.sort_unstable_by(|a, b| b.cmp(a));
                let mut revset = RevsetImpl::new(Box::new(spec), index.clone());
                revset.enable_result_cache();
                assert_eq!(
                    revset.positions().collect::<Result<Vec<_>, _>>().unwrap(),
                    expected_order
                );
                let contains = revset.containing_fn();
                for pos in [0, 7, 4, 2, 9, 1, 6, 3, 8, 5, 0] {
                    let pos = GlobalCommitPosition(pos);
                    let id = index.commits().entry_by_pos(pos).commit_id();
                    assert_eq!(contains(&id).block_on().unwrap(), expected.contains(&pos));
                }
                assert!(!contains(&CommitId::new(vec![255; 4])).block_on().unwrap());
            }
        }
    }

    const TEST_FIELD_LENGTHS: FieldLengths = FieldLengths {
        commit_id: 3,
        change_id: 16,
    };

    /// Generator of unique 16-byte ChangeId excluding root id
    fn change_id_generator() -> impl FnMut() -> ChangeId {
        let mut iter = (1_u128..).map(|n| ChangeId::new(n.to_le_bytes().into()));
        move || iter.next().unwrap()
    }

    fn counted_query(
        fail: bool,
    ) -> (
        RevsetImpl<CompositeIndex>,
        Rc<std::cell::Cell<usize>>,
        Vec<CommitId>,
    ) {
        let mut index = DefaultMutableIndex::full(TEST_FIELD_LENGTHS);
        let mut change_id = change_id_generator();
        let ids = ["000000", "111111", "222222"]
            .map(CommitId::from_hex)
            .to_vec();
        for (i, id) in ids.iter().enumerate() {
            index.add_commit_data(id.clone(), change_id(), &ids[i.saturating_sub(1)..i]);
        }

        let calls = Rc::new(std::cell::Cell::new(0));
        let counter = calls.clone();
        let candidates = EagerRevset {
            positions: [2, 1, 0].map(GlobalCommitPosition).to_vec(),
        };
        let predicate = as_pure_predicate_fn(move |_, pos| {
            counter.set(counter.get() + 1);
            if fail && pos == GlobalCommitPosition(1) {
                Err(RevsetEvaluationError::Other(
                    "deferred query failure".into(),
                ))
            } else {
                Ok(true)
            }
        });
        let query = RevsetImpl::new(
            Box::new(FilterRevset {
                candidates,
                predicate,
            }),
            index.as_composite().clone(),
        );
        (query, calls, ids)
    }

    #[test]
    fn test_shared_query_interleaved_consumers() -> TestResult {
        let (mut query, calls, ids) = counted_query(false);
        let expected_graph = query.iter_graph_impl(true).collect::<Result<Vec<_>, _>>()?;
        calls.set(0);
        query.enable_result_cache();
        query.enable_result_cache();
        assert_eq!(calls.get(), 0);
        let mut first = query.stream();
        let mut pairs = query.commit_change_ids();
        assert_eq!(first.next().block_on().transpose()?, Some(ids[2].clone()));
        assert_eq!(calls.get(), 1);
        assert_eq!(pairs.next().block_on().transpose()?.unwrap().0, ids[2]);
        assert_eq!(calls.get(), 1);
        let contains = query.containing_fn();
        assert!(contains(&ids[0]).block_on()?);
        assert_eq!(calls.get(), 3);
        assert_eq!(
            first.try_collect::<Vec<_>>().block_on()?,
            vec![ids[1].clone(), ids[0].clone()]
        );
        assert_eq!(pairs.try_collect::<Vec<_>>().block_on()?.len(), 2);
        assert_eq!(
            query.stream_graph().try_collect::<Vec<_>>().block_on()?,
            expected_graph
        );
        assert_eq!(query.count_estimate().block_on()?, (3, Some(3)));
        assert!(!query.is_empty().block_on()?);
        assert_eq!(calls.get(), 3);
        Ok(())
    }

    #[test]
    fn test_shared_query_deferred_error_replay() -> TestResult {
        let (mut query, calls, ids) = counted_query(true);
        query.enable_result_cache();
        let mut first = query.stream();
        assert_eq!(first.next().block_on().transpose()?, Some(ids[2].clone()));
        assert_eq!(calls.get(), 1);
        let mut second = query.stream();
        assert_eq!(second.next().block_on().transpose()?, Some(ids[2].clone()));
        let error = second.next().block_on().unwrap().unwrap_err();
        assert_eq!(error.to_string(), "deferred query failure");
        assert_eq!(calls.get(), 2);
        assert_eq!(
            first.next().block_on().unwrap().unwrap_err().to_string(),
            error.to_string()
        );
        assert!(first.next().block_on().is_none());
        assert!(second.next().block_on().is_none());
        assert_eq!(calls.get(), 2);
        Ok(())
    }

    #[test]
    fn test_shared_query_empty_and_disabled() -> TestResult {
        let (query, calls, _) = counted_query(false);
        query.stream().try_collect::<Vec<_>>().block_on()?;
        query.stream().try_collect::<Vec<_>>().block_on()?;
        assert_eq!(calls.get(), 6);
        let mut empty = RevsetImpl::new(Box::new(EagerRevset::empty()), query.index.clone());
        empty.enable_result_cache();
        assert!(empty.is_empty().block_on()?);
        assert!(
            empty
                .stream_graph()
                .try_collect::<Vec<_>>()
                .block_on()?
                .is_empty()
        );
        assert_eq!(empty.count_estimate().block_on()?, (0, Some(0)));
        Ok(())
    }

    fn try_collect_vec<T, E>(iter: impl IntoIterator<Item = Result<T, E>>) -> Result<Vec<T>, E> {
        iter.into_iter().collect()
    }

    #[test]
    fn test_revset_combinator() -> TestResult {
        let mut new_change_id = change_id_generator();
        let mut index = DefaultMutableIndex::full(TEST_FIELD_LENGTHS);
        let id_0 = CommitId::from_hex("000000");
        let id_1 = CommitId::from_hex("111111");
        let id_2 = CommitId::from_hex("222222");
        let id_3 = CommitId::from_hex("333333");
        let id_4 = CommitId::from_hex("444444");
        index.add_commit_data(id_0.clone(), new_change_id(), &[]);
        index.add_commit_data(id_1.clone(), new_change_id(), &[id_0.clone()]);
        index.add_commit_data(id_2.clone(), new_change_id(), &[id_1.clone()]);
        index.add_commit_data(id_3.clone(), new_change_id(), &[id_2.clone()]);
        index.add_commit_data(id_4.clone(), new_change_id(), &[id_3.clone()]);

        let index = index.as_composite();
        let get_pos = |id: &CommitId| index.commits().commit_id_to_pos(id).unwrap();
        let make_positions = |ids: &[&CommitId]| ids.iter().copied().map(get_pos).collect_vec();
        let make_set = |ids: &[&CommitId]| -> Box<dyn InternalRevset> {
            let positions = make_positions(ids);
            Box::new(EagerRevset { positions })
        };

        let set = make_set(&[&id_4, &id_3, &id_2, &id_0]);
        let mut p = set.to_predicate_fn();
        assert!(p(index, get_pos(&id_4))?);
        assert!(p(index, get_pos(&id_3))?);
        assert!(p(index, get_pos(&id_2))?);
        assert!(!p(index, get_pos(&id_1))?);
        assert!(p(index, get_pos(&id_0))?);
        // Uninteresting entries can be skipped
        let mut p = set.to_predicate_fn();
        assert!(p(index, get_pos(&id_3))?);
        assert!(!p(index, get_pos(&id_1))?);
        assert!(p(index, get_pos(&id_0))?);

        let set = FilterRevset {
            candidates: make_set(&[&id_4, &id_2, &id_0]),
            predicate: as_pure_predicate_fn(|index, pos| {
                Ok(index.commits().entry_by_pos(pos).commit_id() != id_4)
            }),
        };
        assert_eq!(
            try_collect_vec(set.positions().attach(index))?,
            make_positions(&[&id_2, &id_0])
        );
        let mut p = set.to_predicate_fn();
        assert!(!p(index, get_pos(&id_4))?);
        assert!(!p(index, get_pos(&id_3))?);
        assert!(p(index, get_pos(&id_2))?);
        assert!(!p(index, get_pos(&id_1))?);
        assert!(p(index, get_pos(&id_0))?);

        // Intersection by FilterRevset
        let set = FilterRevset {
            candidates: make_set(&[&id_4, &id_2, &id_0]),
            predicate: make_set(&[&id_3, &id_2, &id_1]),
        };
        assert_eq!(
            try_collect_vec(set.positions().attach(index))?,
            make_positions(&[&id_2])
        );
        let mut p = set.to_predicate_fn();
        assert!(!p(index, get_pos(&id_4))?);
        assert!(!p(index, get_pos(&id_3))?);
        assert!(p(index, get_pos(&id_2))?);
        assert!(!p(index, get_pos(&id_1))?);
        assert!(!p(index, get_pos(&id_0))?);

        let set = UnionRevset {
            set1: make_set(&[&id_4, &id_2]),
            set2: make_set(&[&id_3, &id_2, &id_1]),
        };
        assert_eq!(
            try_collect_vec(set.positions().attach(index))?,
            make_positions(&[&id_4, &id_3, &id_2, &id_1])
        );
        let mut p = set.to_predicate_fn();
        assert!(p(index, get_pos(&id_4))?);
        assert!(p(index, get_pos(&id_3))?);
        assert!(p(index, get_pos(&id_2))?);
        assert!(p(index, get_pos(&id_1))?);
        assert!(!p(index, get_pos(&id_0))?);

        let set = IntersectionRevset {
            set1: make_set(&[&id_4, &id_2, &id_0]),
            set2: make_set(&[&id_3, &id_2, &id_1]),
        };
        assert_eq!(
            try_collect_vec(set.positions().attach(index))?,
            make_positions(&[&id_2])
        );
        let mut p = set.to_predicate_fn();
        assert!(!p(index, get_pos(&id_4))?);
        assert!(!p(index, get_pos(&id_3))?);
        assert!(p(index, get_pos(&id_2))?);
        assert!(!p(index, get_pos(&id_1))?);
        assert!(!p(index, get_pos(&id_0))?);

        let set = DifferenceRevset {
            set1: make_set(&[&id_4, &id_2, &id_0]),
            set2: make_set(&[&id_3, &id_2, &id_1]),
        };
        assert_eq!(
            try_collect_vec(set.positions().attach(index))?,
            make_positions(&[&id_4, &id_0])
        );
        let mut p = set.to_predicate_fn();
        assert!(p(index, get_pos(&id_4))?);
        assert!(!p(index, get_pos(&id_3))?);
        assert!(!p(index, get_pos(&id_2))?);
        assert!(!p(index, get_pos(&id_1))?);
        assert!(p(index, get_pos(&id_0))?);
        Ok(())
    }

    #[test]
    fn test_revset_combinator_error_propagation() -> TestResult {
        let mut new_change_id = change_id_generator();
        let mut index = DefaultMutableIndex::full(TEST_FIELD_LENGTHS);
        let id_0 = CommitId::from_hex("000000");
        let id_1 = CommitId::from_hex("111111");
        let id_2 = CommitId::from_hex("222222");
        index.add_commit_data(id_0.clone(), new_change_id(), &[]);
        index.add_commit_data(id_1.clone(), new_change_id(), &[id_0.clone()]);
        index.add_commit_data(id_2.clone(), new_change_id(), &[id_1.clone()]);

        let index = index.as_composite();
        let get_pos = |id: &CommitId| index.commits().commit_id_to_pos(id).unwrap();
        let make_positions = |ids: &[&CommitId]| ids.iter().copied().map(get_pos).collect_vec();
        let make_good_set = |ids: &[&CommitId]| -> Box<dyn InternalRevset> {
            let positions = make_positions(ids);
            Box::new(EagerRevset { positions })
        };
        let make_bad_set = |ids: &[&CommitId], bad_id: &CommitId| -> Box<dyn InternalRevset> {
            let positions = make_positions(ids);
            let bad_id = bad_id.clone();
            Box::new(FilterRevset {
                candidates: EagerRevset { positions },
                predicate: as_pure_predicate_fn(move |index, pos| {
                    if index.commits().entry_by_pos(pos).commit_id() == bad_id {
                        Err(RevsetEvaluationError::Other("bad".into()))
                    } else {
                        Ok(true)
                    }
                }),
            })
        };

        // Error from filter predicate
        let set = make_bad_set(&[&id_2, &id_1, &id_0], &id_1);
        assert_eq!(
            try_collect_vec(set.positions().attach(index).take(1))?,
            make_positions(&[&id_2])
        );
        assert!(try_collect_vec(set.positions().attach(index).take(2)).is_err());
        let mut p = set.to_predicate_fn();
        assert!(p(index, get_pos(&id_2))?);
        assert!(p(index, get_pos(&id_1)).is_err());

        // Error from filter candidates
        let set = FilterRevset {
            candidates: make_bad_set(&[&id_2, &id_1, &id_0], &id_1),
            predicate: as_pure_predicate_fn(|_, _| Ok(true)),
        };
        assert_eq!(
            try_collect_vec(set.positions().attach(index).take(1))?,
            make_positions(&[&id_2])
        );
        assert!(try_collect_vec(set.positions().attach(index).take(2)).is_err());
        let mut p = set.to_predicate_fn();
        assert!(p(index, get_pos(&id_2))?);
        assert!(p(index, get_pos(&id_1)).is_err());

        // Error from left side of union, immediately
        let set = UnionRevset {
            set1: make_bad_set(&[&id_1], &id_1),
            set2: make_good_set(&[&id_2, &id_1]),
        };
        assert!(try_collect_vec(set.positions().attach(index).take(1)).is_err());
        let mut p = set.to_predicate_fn();
        assert!(p(index, get_pos(&id_2))?); // works because bad id isn't visited
        assert!(p(index, get_pos(&id_1)).is_err());

        // Error from right side of union, lazily
        let set = UnionRevset {
            set1: make_good_set(&[&id_2, &id_1]),
            set2: make_bad_set(&[&id_1, &id_0], &id_0),
        };
        assert_eq!(
            try_collect_vec(set.positions().attach(index).take(2))?,
            make_positions(&[&id_2, &id_1])
        );
        assert!(try_collect_vec(set.positions().attach(index).take(3)).is_err());
        let mut p = set.to_predicate_fn();
        assert!(p(index, get_pos(&id_2))?);
        assert!(p(index, get_pos(&id_1))?);
        assert!(p(index, get_pos(&id_0)).is_err());

        // Error from left side of intersection, immediately
        let set = IntersectionRevset {
            set1: make_bad_set(&[&id_1], &id_1),
            set2: make_good_set(&[&id_2, &id_1]),
        };
        assert!(try_collect_vec(set.positions().attach(index).take(1)).is_err());
        let mut p = set.to_predicate_fn();
        assert!(!p(index, get_pos(&id_2))?);
        assert!(p(index, get_pos(&id_1)).is_err());

        // Error from right side of intersection, lazily
        let set = IntersectionRevset {
            set1: make_good_set(&[&id_2, &id_1, &id_0]),
            set2: make_bad_set(&[&id_1, &id_0], &id_0),
        };
        assert_eq!(
            try_collect_vec(set.positions().attach(index).take(1))?,
            make_positions(&[&id_1])
        );
        assert!(try_collect_vec(set.positions().attach(index).take(2)).is_err());
        let mut p = set.to_predicate_fn();
        assert!(!p(index, get_pos(&id_2))?);
        assert!(p(index, get_pos(&id_1))?);
        assert!(p(index, get_pos(&id_0)).is_err());

        // Error from left side of difference, immediately
        let set = DifferenceRevset {
            set1: make_bad_set(&[&id_1], &id_1),
            set2: make_good_set(&[&id_2, &id_1]),
        };
        assert!(try_collect_vec(set.positions().attach(index).take(1)).is_err());
        let mut p = set.to_predicate_fn();
        assert!(!p(index, get_pos(&id_2))?);
        assert!(p(index, get_pos(&id_1)).is_err());

        // Error from right side of difference, lazily
        let set = DifferenceRevset {
            set1: make_good_set(&[&id_2, &id_1, &id_0]),
            set2: make_bad_set(&[&id_1, &id_0], &id_0),
        };
        assert_eq!(
            try_collect_vec(set.positions().attach(index).take(1))?,
            make_positions(&[&id_2])
        );
        assert!(try_collect_vec(set.positions().attach(index).take(2)).is_err());
        let mut p = set.to_predicate_fn();
        assert!(p(index, get_pos(&id_2))?);
        assert!(!p(index, get_pos(&id_1))?);
        assert!(p(index, get_pos(&id_0)).is_err());
        Ok(())
    }

    #[test]
    fn test_positions_accumulator() -> TestResult {
        let mut new_change_id = change_id_generator();
        let mut index = DefaultMutableIndex::full(TEST_FIELD_LENGTHS);
        let id_0 = CommitId::from_hex("000000");
        let id_1 = CommitId::from_hex("111111");
        let id_2 = CommitId::from_hex("222222");
        let id_3 = CommitId::from_hex("333333");
        let id_4 = CommitId::from_hex("444444");
        index.add_commit_data(id_0.clone(), new_change_id(), &[]);
        index.add_commit_data(id_1.clone(), new_change_id(), &[id_0.clone()]);
        index.add_commit_data(id_2.clone(), new_change_id(), &[id_1.clone()]);
        index.add_commit_data(id_3.clone(), new_change_id(), &[id_2.clone()]);
        index.add_commit_data(id_4.clone(), new_change_id(), &[id_3.clone()]);

        let index = index.as_composite();
        let get_pos = |id: &CommitId| index.commits().commit_id_to_pos(id).unwrap();
        let make_positions = |ids: &[&CommitId]| ids.iter().copied().map(get_pos).collect_vec();
        let make_set = |ids: &[&CommitId]| -> Box<dyn InternalRevset> {
            let positions = make_positions(ids);
            Box::new(EagerRevset { positions })
        };

        let full_set = make_set(&[&id_4, &id_3, &id_2, &id_1, &id_0]);

        // Consumes entries incrementally
        let positions_accum = PositionsAccumulator::new(index, full_set.positions());

        assert!(positions_accum.contains(&id_3)?);
        assert_eq!(positions_accum.consumed_len(), 2);

        assert!(positions_accum.contains(&id_0)?);
        assert_eq!(positions_accum.consumed_len(), 5);

        assert!(positions_accum.contains(&id_3)?);
        assert_eq!(positions_accum.consumed_len(), 5);

        // Does not consume positions for unknown commits
        let positions_accum = PositionsAccumulator::new(index, full_set.positions());

        assert!(!positions_accum.contains(&CommitId::from_hex("999999"))?);
        assert_eq!(positions_accum.consumed_len(), 0);

        // Does not consume without necessity
        let set = make_set(&[&id_3, &id_2, &id_1]);
        let positions_accum = PositionsAccumulator::new(index, set.positions());

        assert!(!positions_accum.contains(&id_4)?);
        assert_eq!(positions_accum.consumed_len(), 1);

        assert!(positions_accum.contains(&id_3)?);
        assert_eq!(positions_accum.consumed_len(), 1);

        assert!(!positions_accum.contains(&id_0)?);
        assert_eq!(positions_accum.consumed_len(), 3);

        assert!(positions_accum.contains(&id_1)?);
        Ok(())
    }

    fn diff_match_lines_samples() -> (Merge<BString>, Merge<BString>) {
        // left2      left1      base       right1      right2
        // ---------- ---------- ---------- ----------- -----------
        // "left 1.1" "line 1"   "line 1"   "line 1"    "line 1"
        // "line 2"   "line 2"   "line 2"   "line 2"    "line 2"
        // "left 3.1" "left 3.1" "line 3"   "right 3.1" "right 3.1"
        // "left 3.2" "left 3.2"
        // "left 3.3"
        // "line 4"   "line 4"   "line 4"   "line 4"    "line 4"
        // "line 5"   "line 5"              "line 5"
        let base = indoc! {"
            line 1
            line 2
            line 3
            line 4
        "};
        let left1 = indoc! {"
            line 1
            line 2
            left 3.1
            left 3.2
            line 4
            line 5
        "};
        let left2 = indoc! {"
            left 1.1
            line 2
            left 3.1
            left 3.2
            left 3.3
            line 4
            line 5
        "};
        let right1 = indoc! {"
            line 1
            line 2
            right 3.1
            line 4
            line 5
        "};
        let right2 = indoc! {"
            line 1
            line 2
            right 3.1
            line 4
        "};

        let conflict1 = Merge::from_vec([left1, base, right1].map(BString::from).to_vec());
        let conflict2 = Merge::from_vec([left2, base, right2].map(BString::from).to_vec());
        (conflict1, conflict2)
    }

    #[test]
    fn test_diff_match_lines_between_resolved() {
        let (conflict1, conflict2) = diff_match_lines_samples();
        let left1 = Merge::resolved(conflict1.first().clone());
        let left2 = Merge::resolved(conflict2.first().clone());
        let options = MergeOptions {
            hunk_level: FileMergeHunkLevel::Line,
            same_change: SameChange::Accept,
        };
        let diff = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(&left1, &left2, &matcher, &options, DiffMatchSide::Either).unwrap()
        };
        let diff_left1 = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(&left1, &left2, &matcher, &options, DiffMatchSide::Left).unwrap()
        };
        let diff_left2 = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(&left1, &left2, &matcher, &options, DiffMatchSide::Right).unwrap()
        };

        assert!(diff(""));
        assert!(diff_left1(""));
        assert!(diff_left2(""));

        assert!(!diff("no match"));
        assert!(!diff_left1("no_match"));
        assert!(!diff_left2("no_match"));

        assert!(diff("line "));
        assert!(diff_left1("line "));
        assert!(!diff_left2("line "));

        assert!(diff(" 1"));
        assert!(diff_left1(" 1"));
        assert!(diff_left2(" 1"));

        assert!(!diff(" 2"));
        assert!(!diff_left1(" 2"));
        assert!(!diff_left2(" 2"));

        assert!(diff(" 3"));
        assert!(!diff_left1(" 3"));
        assert!(diff_left2(" 3"));

        assert!(!diff(" 3.1"));
        assert!(!diff_left1(" 3.1"));
        assert!(!diff_left2(" 3.1"));

        assert!(!diff(" 3.2"));
        assert!(!diff_left1(" 3.2"));
        assert!(!diff_left2(" 3.2"));

        assert!(diff(" 3.3"));
        assert!(!diff_left1(" 3.3"));
        assert!(diff_left2(" 3.3"));

        assert!(!diff(" 4"));
        assert!(!diff_left1(" 4"));
        assert!(!diff_left2(" 4"));

        assert!(!diff(" 5"));
        assert!(!diff_left1(" 5"));
        assert!(!diff_left2(" 5"));
    }

    #[test]
    fn test_diff_match_lines_between_conflicts() {
        let (conflict1, conflict2) = diff_match_lines_samples();
        let options = MergeOptions {
            hunk_level: FileMergeHunkLevel::Line,
            same_change: SameChange::Accept,
        };
        let diff = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(
                &conflict1,
                &conflict2,
                &matcher,
                &options,
                DiffMatchSide::Either,
            )
            .unwrap()
        };
        let diff_c1 = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(
                &conflict1,
                &conflict2,
                &matcher,
                &options,
                DiffMatchSide::Left,
            )
            .unwrap()
        };
        let diff_c2 = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(
                &conflict1,
                &conflict2,
                &matcher,
                &options,
                DiffMatchSide::Right,
            )
            .unwrap()
        };

        assert!(diff(""));
        assert!(diff_c1(""));
        assert!(diff_c2(""));

        assert!(!diff("no match"));
        assert!(!diff_c1("no_match"));
        assert!(!diff_c2("no_match"));

        assert!(diff("line "));
        assert!(diff_c1("line "));
        assert!(!diff_c2("line "));

        assert!(diff(" 1"));
        assert!(diff_c1(" 1"));
        assert!(diff_c2(" 1"));

        assert!(!diff(" 2"));
        assert!(!diff_c1(" 2"));
        assert!(!diff_c2(" 2"));

        assert!(diff(" 3"));
        assert!(diff_c1(" 3"));
        assert!(diff_c2(" 3"));

        // " 3.1" and " 3.2" could be considered different because the hunk
        // includes a changed line " 3.3". However, we filters out unmatched
        // lines first, therefore the changed line is omitted from the hunk.
        assert!(!diff(" 3.1"));
        assert!(!diff_c1(" 3.1"));
        assert!(!diff_c2(" 3.1"));

        assert!(!diff(" 3.2"));
        assert!(!diff_c1(" 3.2"));
        assert!(!diff_c2(" 3.2"));

        assert!(diff(" 3.3"));
        assert!(!diff_c1(" 3.3"));
        assert!(diff_c2(" 3.3"));

        assert!(!diff(" 4"));
        assert!(!diff_c1(" 4"));
        assert!(!diff_c2(" 4"));

        assert!(!diff(" 5")); // per A-B+A=A rule
        assert!(!diff_c1(" 5"));
        assert!(!diff_c2(" 5"));
    }

    #[test]
    fn test_diff_match_lines_between_resolved_and_conflict() {
        let (_conflict1, conflict2) = diff_match_lines_samples();
        let base = Merge::resolved(conflict2.get_remove(0).unwrap().clone());
        let options = MergeOptions {
            hunk_level: FileMergeHunkLevel::Line,
            same_change: SameChange::Accept,
        };
        let diff = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(&base, &conflict2, &matcher, &options, DiffMatchSide::Either).unwrap()
        };
        let diff_base = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(&base, &conflict2, &matcher, &options, DiffMatchSide::Left).unwrap()
        };
        let diff_c2 = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(&base, &conflict2, &matcher, &options, DiffMatchSide::Right).unwrap()
        };

        assert!(diff(""));
        assert!(diff_base(""));
        assert!(diff_c2(""));

        assert!(!diff("no match"));
        assert!(!diff_base("no match"));
        assert!(!diff_c2("no match"));

        assert!(diff("line "));
        assert!(diff_base("line "));
        assert!(diff_c2("line "));

        assert!(diff(" 1"));
        assert!(diff_base(" 1"));
        assert!(diff_c2(" 1"));

        assert!(!diff(" 2"));
        assert!(!diff_base(" 2"));
        assert!(!diff_c2(" 2"));

        assert!(diff(" 3"));
        assert!(diff_base(" 3"));
        assert!(diff_c2(" 3"));

        assert!(diff(" 3.1"));
        assert!(!diff_base(" 3.1"));
        assert!(diff_c2(" 3.1"));

        assert!(diff(" 3.2"));
        assert!(!diff_base(" 3.2"));
        assert!(diff_c2(" 3.2"));

        assert!(!diff(" 4"));
        assert!(!diff_base(" 4"));
        assert!(!diff_c2(" 4"));

        assert!(diff(" 5"));
        assert!(!diff_base(" 5"));
        assert!(diff_c2(" 5"));
    }

    #[test]
    fn test_diff_match_lines_with_repeated_lines() {
        let left = Merge::resolved(BString::from(indoc! {"
            twice_left
            twice_left
            twice_both
            twice_both
            twice_right
        "}));
        let right = Merge::resolved(BString::from(indoc! {"
            twice_left
            twice_both
            twice_both
            twice_right
            twice_right
        "}));
        let options = MergeOptions {
            hunk_level: FileMergeHunkLevel::Line,
            same_change: SameChange::Accept,
        };
        let diff = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(&left, &right, &matcher, &options, DiffMatchSide::Either).unwrap()
        };
        let diff_left = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(&left, &right, &matcher, &options, DiffMatchSide::Left).unwrap()
        };
        let diff_right = |needle: &str| {
            let matcher = StringPattern::substring(needle).to_matcher();
            diff_match_lines(&left, &right, &matcher, &options, DiffMatchSide::Right).unwrap()
        };

        assert!(diff("twice_left"));
        assert!(diff_left("twice_left"));
        assert!(!diff_right("twice_left"));

        assert!(!diff("twice_both"));
        assert!(!diff_left("twice_both"));
        assert!(!diff_right("twice_both"));

        assert!(diff("twice_right"));
        assert!(!diff_left("twice_right"));
        assert!(diff_right("twice_right"));
    }
}
