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

use std::cmp::max;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fmt;
use std::fmt::Debug;
use std::io::Write as _;
use std::iter;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use blake2::Blake2b512;
use digest::Digest as _;
use itertools::Itertools as _;
use jj_core::backend::BackendError;
use jj_core::backend::BackendResult;
use jj_core::backend::ChangeId;
use jj_core::backend::CommitId;
use jj_core::commit::Commit;
use jj_core::index::ChangeIdIndex;
use jj_core::index::Index;
use jj_core::index::IndexError;
use jj_core::index::IndexResult;
use jj_core::index::MutableIndex;
use jj_core::index::ReadonlyIndex;
use jj_core::object_id::HexPrefix;
use jj_core::object_id::ObjectId;
use jj_core::object_id::PrefixResolution;
use jj_core::repo_path::RepoPathBuf;
use jj_core::revset_backend::ResolvedExpression;
use jj_core::revset_backend::Revset;
use jj_core::revset_backend::RevsetEvaluationError;
use jj_core::store::Store;
use jj_local_util::file_util::IoResultExt as _;
use jj_local_util::file_util::PathError;
use jj_local_util::file_util::new_temp_file_with_default_permissions;
use smallvec::SmallVec;
use smallvec::smallvec;

use super::cache_io;
use super::changed_path::CompositeChangedPathIndex;
use super::changed_path::collect_changed_paths;
use super::composite::AsCompositeIndex;
use super::composite::ChangeIdIndexImpl;
use super::composite::CommitIndexSegment;
use super::composite::CommitIndexSegmentId;
use super::composite::CompositeCommitIndex;
use super::composite::CompositeIndex;
use super::composite::DynCommitIndexSegment;
use super::entry::GlobalCommitPosition;
use super::entry::LocalCommitPosition;
use super::entry::SmallGlobalCommitPositionsVec;
use super::entry::SmallLocalCommitPositionsVec;
use super::readonly::COMMIT_INDEX_SEGMENT_FILE_FORMAT_VERSION;
use super::readonly::DefaultReadonlyIndex;
use super::readonly::FieldLengths;
use super::readonly::OVERFLOW_FLAG;
use super::readonly::ReadonlyCommitIndexSegment;

#[derive(Clone, Debug)]
struct MutableGraphEntry {
    commit_id: CommitId,
    change_id: ChangeId,
    generation_number: u32,
    parent_positions: SmallGlobalCommitPositionsVec,
}

#[derive(Clone)]
pub(super) struct MutableCommitIndexSegment {
    parent_file: Option<Arc<ReadonlyCommitIndexSegment>>,
    num_parent_commits: u32,
    field_lengths: FieldLengths,
    graph: Vec<MutableGraphEntry>,
    commit_lookup: BTreeMap<CommitId, LocalCommitPosition>,
    change_lookup: BTreeMap<ChangeId, SmallLocalCommitPositionsVec>,
}

impl Debug for MutableCommitIndexSegment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        f.debug_struct("MutableCommitIndexSegment")
            .field("parent_file", &self.parent_file)
            .finish_non_exhaustive()
    }
}

impl MutableCommitIndexSegment {
    pub(super) fn full(field_lengths: FieldLengths) -> Self {
        Self {
            parent_file: None,
            num_parent_commits: 0,
            field_lengths,
            graph: vec![],
            commit_lookup: BTreeMap::new(),
            change_lookup: BTreeMap::new(),
        }
    }

    pub(super) fn incremental(parent_file: Arc<ReadonlyCommitIndexSegment>) -> Self {
        let num_parent_commits = parent_file.as_composite().num_commits();
        let field_lengths = parent_file.field_lengths();
        Self {
            parent_file: Some(parent_file),
            num_parent_commits,
            field_lengths,
            graph: vec![],
            commit_lookup: BTreeMap::new(),
            change_lookup: BTreeMap::new(),
        }
    }

    pub(super) fn as_composite(&self) -> &CompositeCommitIndex {
        CompositeCommitIndex::new(self)
    }

    pub(super) fn add_commit_data(
        &mut self,
        commit_id: CommitId,
        change_id: ChangeId,
        parent_ids: &[CommitId],
    ) {
        if self.as_composite().has_id(&commit_id) {
            return;
        }
        let mut entry = MutableGraphEntry {
            commit_id,
            change_id,
            generation_number: 0,
            parent_positions: SmallVec::new(),
        };
        for parent_id in parent_ids {
            let parent_entry = self
                .as_composite()
                .entry_by_id(parent_id)
                .expect("parent commit is not indexed");
            entry.generation_number = max(
                entry.generation_number,
                parent_entry.generation_number() + 1,
            );
            entry.parent_positions.push(parent_entry.position());
        }
        self.push_entry(entry);
    }

    fn push_entry(&mut self, entry: MutableGraphEntry) {
        let local_pos = LocalCommitPosition(u32::try_from(self.graph.len()).unwrap());
        self.commit_lookup
            .insert(entry.commit_id.clone(), local_pos);
        self.change_lookup
            .entry(entry.change_id.clone())
            // positions are inherently sorted
            .and_modify(|positions| positions.push(local_pos))
            .or_insert(smallvec![local_pos]);
        self.graph.push(entry);
    }

    pub(super) fn add_commits_from(&mut self, other_segment: &DynCommitIndexSegment) {
        let other = CompositeCommitIndex::new(other_segment);
        for pos in other_segment.num_parent_commits()..other.num_commits() {
            let entry = other.entry_by_pos(GlobalCommitPosition(pos));
            let parent_ids = entry.parents().map(|entry| entry.commit_id()).collect_vec();
            self.add_commit_data(entry.commit_id(), entry.change_id(), &parent_ids);
        }
    }

    // Only for squashing consecutive segments of the same index. Unlike merge_in(),
    // no commits are reordered or deduplicated, so global parent positions survive.
    fn append_contiguous_segment(&mut self, segment: &DynCommitIndexSegment) {
        debug_assert_eq!(
            self.as_composite().num_commits(),
            segment.num_parent_commits()
        );
        for pos in (0..segment.num_local_commits()).map(LocalCommitPosition) {
            let parent_positions = segment.parent_positions(pos);
            // As in add_commit_data(), derive generations from the rebuilt prefix.
            let generation_number = parent_positions
                .iter()
                .map(|&parent| self.as_composite().entry_by_pos(parent).generation_number() + 1)
                .max()
                .unwrap_or(0);
            self.push_entry(MutableGraphEntry {
                commit_id: segment.commit_id(pos),
                change_id: segment.change_id(pos),
                generation_number,
                parent_positions,
            });
        }
    }

    fn sorted_commits<'a>(
        &'a self,
        files: &'a [Arc<ReadonlyCommitIndexSegment>],
        base: u32,
    ) -> impl Iterator<Item = (&'a [u8], u32)> {
        let past = files.iter().map(move |file| {
            let offset = file.num_parent_commits() - base;
            file.sorted_commits()
                .map(move |(id, pos)| (id, offset + pos))
        });
        let offset = self.num_parent_commits - base;
        past.kmerge().merge(
            self.commit_lookup
                .iter()
                .map(move |(id, pos)| (id.as_bytes(), offset + pos.0)),
        )
    }

    fn sorted_changes<'a>(
        &'a self,
        files: &'a [Arc<ReadonlyCommitIndexSegment>],
        base: u32,
    ) -> impl Iterator<Item = (&'a [u8], u32)> {
        // Break ties by relocated position so a change's commits stay in
        // graph order regardless of which segment supplied them.
        let past = files.iter().map(move |file| {
            let offset = file.num_parent_commits() - base;
            file.sorted_changes()
                .map(move |(id, pos)| (id, offset + pos))
        });
        let offset = self.num_parent_commits - base;
        past.kmerge()
            .merge(self.change_lookup.iter().flat_map(move |(id, positions)| {
                positions
                    .iter()
                    .map(move |pos| (id.as_bytes(), offset + pos.0))
            }))
    }

    pub(super) fn merge_in(&mut self, other: &Arc<ReadonlyCommitIndexSegment>) {
        // Collect other segments down to the common ancestor segment
        let files_to_add = itertools::merge_join_by(
            self.as_composite().ancestor_files_without_local(),
            iter::once(other).chain(other.as_composite().ancestor_files_without_local()),
            |own, other| {
                let own_num_commits = own.as_composite().num_commits();
                let other_num_commits = other.as_composite().num_commits();
                own_num_commits.cmp(&other_num_commits).reverse()
            },
        )
        .take_while(|own_other| {
            own_other
                .as_ref()
                .both()
                .is_none_or(|(own, other)| own.id() != other.id())
        })
        .filter_map(|own_other| own_other.right())
        .collect_vec();

        for &file in files_to_add.iter().rev() {
            self.add_commits_from(file.as_ref());
        }
    }

    fn serialize_header(&self) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend(COMMIT_INDEX_SEGMENT_FILE_FORMAT_VERSION.to_le_bytes());
        if let Some(parent_file) = &self.parent_file {
            let hex = parent_file.id().hex();
            buf.extend(u32::try_from(hex.len()).unwrap().to_le_bytes());
            buf.extend_from_slice(hex.as_bytes());
        } else {
            buf.extend(0_u32.to_le_bytes());
        }
        buf
    }

    fn serialize_local_entries(&self, buf: &mut Vec<u8>) {
        assert_eq!(self.graph.len(), self.commit_lookup.len());
        debug_assert_eq!(
            self.graph.len(),
            self.change_lookup.values().flatten().count()
        );

        let num_commits = u32::try_from(self.graph.len()).unwrap();
        buf.extend(num_commits.to_le_bytes());
        let num_change_ids = u32::try_from(self.change_lookup.len()).unwrap();
        buf.extend(num_change_ids.to_le_bytes());
        // We'll write the actual values later
        let parent_overflow_offset = buf.len();
        buf.extend(0_u32.to_le_bytes());
        buf.extend(0_u32.to_le_bytes());

        // Positions of change ids in the sorted table
        let change_id_pos_map: HashMap<&ChangeId, u32> = self
            .change_lookup
            .keys()
            .enumerate()
            .map(|(i, change_id)| (change_id, u32::try_from(i).unwrap()))
            .collect();

        let mut parent_overflow = vec![];
        for entry in &self.graph {
            buf.extend(entry.generation_number.to_le_bytes());

            serialize_parents(buf, &entry.parent_positions, &mut parent_overflow);

            buf.extend(change_id_pos_map[&entry.change_id].to_le_bytes());

            assert_eq!(
                entry.commit_id.as_bytes().len(),
                self.field_lengths.commit_id
            );
            buf.extend_from_slice(entry.commit_id.as_bytes());
        }

        for LocalCommitPosition(pos) in self.commit_lookup.values() {
            buf.extend(pos.to_le_bytes());
        }

        for change_id in self.change_lookup.keys() {
            assert_eq!(change_id.as_bytes().len(), self.field_lengths.change_id);
            buf.extend_from_slice(change_id.as_bytes());
        }

        let mut change_overflow = vec![];
        for positions in self.change_lookup.values() {
            let pos = encode_change_positions(positions, &mut change_overflow);
            buf.extend(pos.to_le_bytes());
        }

        serialize_overflows(
            buf,
            parent_overflow_offset,
            parent_overflow,
            change_overflow,
        );
    }

    // A contiguous suffix retains every global graph position. Emit the graph
    // once in topological order. The two lookup orders can then be streamed
    // separately without rebuilding either ordered map.
    fn serialize_squashed(
        &self,
        files: &[Arc<ReadonlyCommitIndexSegment>],
        base: u32,
        count: u32,
        buf: &mut Vec<u8>,
    ) -> Option<()> {
        let header = buf.len();
        buf.extend(count.to_le_bytes());
        buf.extend([0; 12]);
        let mut parent_overflow = Vec::new();
        let mut generations = Vec::<u32>::with_capacity(count as usize);
        let stride = 16 + self.field_lengths.commit_id;
        let graph = buf.len();
        buf.reserve(count as usize * (stride + 8 + self.field_lengths.change_id));
        let mut write_row = |id: &[u8], parents: &[GlobalCommitPosition]| {
            // Recompute generations just like append_contiguous_segment, even
            // if a saved generation in the input was stale.
            let generation = parents
                .iter()
                .map(|&pos| {
                    if pos.0 < base {
                        self.as_composite().entry_by_pos(pos).generation_number() + 1
                    } else {
                        generations[(pos.0 - base) as usize] + 1
                    }
                })
                .max()
                .unwrap_or(0);
            generations.push(generation);
            buf.extend(generation.to_le_bytes());
            serialize_parents(buf, parents, &mut parent_overflow);
            buf.extend(0_u32.to_le_bytes()); // Filled in change ID order below.
            buf.extend_from_slice(id);
        };
        for file in files.iter().rev() {
            for pos in (0..file.num_local_commits()).map(LocalCommitPosition) {
                write_row(file.commit_id_bytes(pos), &file.parent_positions(pos));
            }
        }
        for entry in &self.graph {
            assert_eq!(
                entry.commit_id.as_bytes().len(),
                self.field_lengths.commit_id
            );
            write_row(entry.commit_id.as_bytes(), &entry.parent_positions);
        }
        drop(generations);

        let mut last_id = None;
        let mut commits = 0;
        for (id, pos) in self.sorted_commits(files, base) {
            if last_id.is_some_and(|prev| prev >= id) {
                return None;
            }
            last_id = Some(id);
            buf.extend(pos.to_le_bytes());
            commits += 1;
        }
        if commits != count {
            return None;
        }

        let mut change_positions = Vec::new();
        let mut change_overflow = Vec::new();
        let mut previous = None;
        let mut changes = 0;
        for (id, group) in &self.sorted_changes(files, base).chunk_by(|&(id, _)| id) {
            assert_eq!(id.len(), self.field_lengths.change_id);
            let ordinal = u32::try_from(change_positions.len()).unwrap();
            buf.extend_from_slice(id);
            let mut positions = SmallLocalCommitPositionsVec::new();
            for pair @ (_, pos) in group {
                if previous.is_some_and(|prev| prev >= pair) {
                    return None;
                }
                previous = Some(pair);
                let offset = graph + pos as usize * stride + 12;
                buf[offset..][..4].copy_from_slice(&ordinal.to_le_bytes());
                positions.push(LocalCommitPosition(pos));
                changes += 1;
            }
            change_positions.push(encode_change_positions(&positions, &mut change_overflow));
        }
        if changes != count {
            return None;
        }
        let num_changes = u32::try_from(change_positions.len()).unwrap();
        buf[header + 4..][..4].copy_from_slice(&num_changes.to_le_bytes());
        for pos in change_positions {
            buf.extend(pos.to_le_bytes());
        }
        serialize_overflows(buf, header + 8, parent_overflow, change_overflow);
        Some(())
    }

    /// If the mutable segment has at least half the commits of its parent
    /// segment, save both as one segment. Applying the same rule to each
    /// ancestor keeps the stack of segments at O(log n) files.
    pub(super) fn save_with_ancestors(
        self: Arc<Self>,
        dir: &Path,
    ) -> Result<Arc<ReadonlyCommitIndexSegment>, PathError> {
        let mut num_new_commits = self.num_local_commits();
        let mut files_to_squash = vec![];
        let mut base_parent_file = None;
        for parent_file in self.as_composite().ancestor_files_without_local() {
            // TODO: We should probably also squash if the parent file has less than N
            // commits, regardless of how many (few) are in `self`.
            if 2 * num_new_commits < parent_file.num_local_commits() {
                base_parent_file = Some(parent_file.clone());
                break;
            }
            num_new_commits += parent_file.num_local_commits();
            files_to_squash.push(parent_file.clone());
        }

        if files_to_squash.is_empty() {
            return self.save_in(dir);
        }

        let mut squashed = if let Some(parent_file) = base_parent_file {
            Self::incremental(parent_file)
        } else {
            Self::full(self.field_lengths)
        };
        if let Some(parent) = &squashed.parent_file {
            parent.ensure_published(dir)?;
        }
        let mut buf = squashed.serialize_header();
        let offset = buf.len();
        if self
            .serialize_squashed(
                &files_to_squash,
                squashed.num_parent_commits,
                num_new_commits,
                &mut buf,
            )
            .is_some()
        {
            return squashed.publish(dir, &buf, offset);
        }

        // Derived lookup data was incomplete or unordered. Rebuild from
        // the graph as before, never publishing a partial buffer.
        drop(buf);
        squashed.graph.reserve_exact(num_new_commits as usize);
        for parent_file in files_to_squash.iter().rev() {
            squashed.append_contiguous_segment(parent_file.as_ref());
        }
        squashed.append_contiguous_segment(self.as_ref());
        squashed.save_in(dir)
    }

    pub(super) fn freeze(&self) -> Arc<ReadonlyCommitIndexSegment> {
        if self.num_local_commits() == 0
            && let Some(parent) = &self.parent_file
        {
            return parent.clone();
        }
        let mut bytes = self.serialize_header();
        let offset = bytes.len();
        self.serialize_local_entries(&mut bytes);
        let id = CommitIndexSegmentId::from_bytes(&Blake2b512::digest(&bytes));
        let segment = ReadonlyCommitIndexSegment::load_with_parent_file(
            &mut &bytes[offset..],
            id,
            self.parent_file.clone(),
            self.field_lengths,
        )
        .expect("serialized index");
        segment.mark_unpublished();
        segment
    }

    pub(super) fn save_in(&self, dir: &Path) -> Result<Arc<ReadonlyCommitIndexSegment>, PathError> {
        if let Some(parent) = &self.parent_file {
            parent.ensure_published(dir)?;
        }
        if self.num_local_commits() == 0
            && let Some(parent_file) = &self.parent_file
        {
            return Ok(parent_file.clone());
        }

        let mut buf = self.serialize_header();
        let local_entries_offset = buf.len();
        self.serialize_local_entries(&mut buf);
        self.publish(dir, &buf, local_entries_offset)
    }

    fn publish(
        &self,
        dir: &Path,
        buf: &[u8],
        local_entries_offset: usize,
    ) -> Result<Arc<ReadonlyCommitIndexSegment>, PathError> {
        let index_file_id = CommitIndexSegmentId::from_bytes(&Blake2b512::digest(buf));
        let index_file_path = dir.join(index_file_id.hex());

        let mut temp_file = new_temp_file_with_default_permissions(dir).context(dir)?;
        let file = temp_file.as_file_mut();
        file.write_all(buf).context(temp_file.path())?;
        cache_io::publish(temp_file, &index_file_path).context(&index_file_path)?;

        Ok(ReadonlyCommitIndexSegment::load_with_parent_file(
            &mut &buf[local_entries_offset..],
            index_file_id,
            self.parent_file.clone(),
            self.field_lengths,
        )
        .expect("in-memory index data should be valid and readable"))
    }
}

fn serialize_parents(
    buf: &mut Vec<u8>,
    positions: &[GlobalCommitPosition],
    overflow: &mut Vec<GlobalCommitPosition>,
) {
    match positions {
        [] => {
            buf.extend((!0_u32).to_le_bytes());
            buf.extend((!0_u32).to_le_bytes());
        }
        [GlobalCommitPosition(pos1)] => {
            assert!(*pos1 < OVERFLOW_FLAG);
            buf.extend(pos1.to_le_bytes());
            buf.extend((!0_u32).to_le_bytes());
        }
        [GlobalCommitPosition(pos1), GlobalCommitPosition(pos2)] => {
            assert!(*pos1 < OVERFLOW_FLAG);
            assert!(*pos2 < OVERFLOW_FLAG);
            buf.extend(pos1.to_le_bytes());
            buf.extend(pos2.to_le_bytes());
        }
        positions => {
            let overflow_pos = u32::try_from(overflow.len()).unwrap();
            let num_parents = u32::try_from(positions.len()).unwrap();
            assert!(overflow_pos < OVERFLOW_FLAG);
            assert!(num_parents < OVERFLOW_FLAG);
            buf.extend((!overflow_pos).to_le_bytes());
            buf.extend((!num_parents).to_le_bytes());
            overflow.extend_from_slice(positions);
        }
    }
}

fn encode_change_positions(
    positions: &[LocalCommitPosition],
    overflow: &mut Vec<LocalCommitPosition>,
) -> u32 {
    match positions {
        [] => panic!("change id lookup entry must not be empty"),
        // Optimize for imported commits
        [LocalCommitPosition(pos1)] => {
            assert!(*pos1 < OVERFLOW_FLAG);
            *pos1
        }
        positions => {
            let overflow_pos = u32::try_from(overflow.len()).unwrap();
            assert!(overflow_pos < OVERFLOW_FLAG);
            overflow.extend_from_slice(positions);
            !overflow_pos
        }
    }
}

fn serialize_overflows(
    buf: &mut Vec<u8>,
    parent_overflow_offset: usize,
    parent_overflow: Vec<GlobalCommitPosition>,
    change_overflow: Vec<LocalCommitPosition>,
) {
    let change_overflow_offset = parent_overflow_offset + 4;
    let num_parent_overflow = u32::try_from(parent_overflow.len()).unwrap();
    buf[parent_overflow_offset..][..4].copy_from_slice(&num_parent_overflow.to_le_bytes());
    for GlobalCommitPosition(pos) in parent_overflow {
        buf.extend(pos.to_le_bytes());
    }

    let num_change_overflow = u32::try_from(change_overflow.len()).unwrap();
    buf[change_overflow_offset..][..4].copy_from_slice(&num_change_overflow.to_le_bytes());
    for LocalCommitPosition(pos) in change_overflow {
        buf.extend(pos.to_le_bytes());
    }
}

impl CommitIndexSegment for MutableCommitIndexSegment {
    fn num_parent_commits(&self) -> u32 {
        self.num_parent_commits
    }

    fn num_local_commits(&self) -> u32 {
        self.graph.len().try_into().unwrap()
    }

    fn parent_file(&self) -> Option<&Arc<ReadonlyCommitIndexSegment>> {
        self.parent_file.as_ref()
    }

    fn commit_id_to_pos(&self, commit_id: &CommitId) -> Option<LocalCommitPosition> {
        self.commit_lookup.get(commit_id).copied()
    }

    fn resolve_neighbor_commit_ids(
        &self,
        commit_id: &CommitId,
    ) -> (Option<CommitId>, Option<CommitId>) {
        let (prev_id, next_id) = resolve_neighbor_ids(&self.commit_lookup, commit_id);
        (prev_id.cloned(), next_id.cloned())
    }

    fn resolve_commit_id_prefix(&self, prefix: &HexPrefix) -> PrefixResolution<CommitId> {
        let min_bytes_prefix = CommitId::from_bytes(prefix.lower_bound_bytes());
        resolve_id_prefix(&self.commit_lookup, prefix, &min_bytes_prefix).map(|(id, _)| id.clone())
    }

    fn resolve_neighbor_change_ids(
        &self,
        change_id: &ChangeId,
    ) -> (Option<ChangeId>, Option<ChangeId>) {
        let (prev_id, next_id) = resolve_neighbor_ids(&self.change_lookup, change_id);
        (prev_id.cloned(), next_id.cloned())
    }

    fn resolve_change_id_prefix(
        &self,
        prefix: &HexPrefix,
    ) -> PrefixResolution<(ChangeId, SmallLocalCommitPositionsVec)> {
        let min_bytes_prefix = ChangeId::from_bytes(prefix.lower_bound_bytes());
        resolve_id_prefix(&self.change_lookup, prefix, &min_bytes_prefix)
            .map(|(id, positions)| (id.clone(), positions.clone()))
    }

    fn generation_number(&self, local_pos: LocalCommitPosition) -> u32 {
        self.graph[local_pos.0 as usize].generation_number
    }

    fn commit_id(&self, local_pos: LocalCommitPosition) -> CommitId {
        self.graph[local_pos.0 as usize].commit_id.clone()
    }

    fn change_id(&self, local_pos: LocalCommitPosition) -> ChangeId {
        self.graph[local_pos.0 as usize].change_id.clone()
    }

    fn num_parents(&self, local_pos: LocalCommitPosition) -> u32 {
        self.graph[local_pos.0 as usize]
            .parent_positions
            .len()
            .try_into()
            .unwrap()
    }

    fn parent_positions(&self, local_pos: LocalCommitPosition) -> SmallGlobalCommitPositionsVec {
        self.graph[local_pos.0 as usize].parent_positions.clone()
    }
}

/// In-memory mutable records for the on-disk commit index backend.
pub struct DefaultMutableIndex(CompositeIndex);

impl DefaultMutableIndex {
    /// Creates a transient graph index for a store without an operation log.
    pub fn for_store(store: &jj_core::store::Store) -> Self {
        Self::full(FieldLengths {
            commit_id: store.commit_id_length(),
            change_id: store.change_id_length(),
        })
    }

    pub(super) fn full(lengths: FieldLengths) -> Self {
        let commits = Arc::new(MutableCommitIndexSegment::full(lengths));
        // Changed-path index isn't enabled by default.
        let mut changed_paths = CompositeChangedPathIndex::null();
        changed_paths.make_mutable();
        Self(CompositeIndex::from_mutable(
            commits,
            Arc::new(changed_paths),
        ))
    }

    pub(super) fn incremental(parent_index: &DefaultReadonlyIndex) -> Self {
        let commits = Arc::new(MutableCommitIndexSegment::incremental(
            parent_index.readonly_commits().clone(),
        ));
        let mut changed_paths = parent_index.changed_paths().clone();
        changed_paths.make_mutable();
        let mut composite = CompositeIndex::from_mutable(commits, Arc::new(changed_paths));
        composite.set_graph_cache(parent_index.as_composite().graph_cache().cloned());
        Self(composite)
    }

    pub(super) fn into_segment(
        self,
    ) -> (
        Arc<MutableCommitIndexSegment>,
        Arc<CompositeChangedPathIndex>,
    ) {
        self.0.into_mutable().expect("must have mutable")
    }

    fn mutable_commits(&mut self) -> &mut MutableCommitIndexSegment {
        self.0.mutable_commits().expect("must have mutable")
    }

    /// Returns the number of all indexed commits.
    pub fn num_commits(&self) -> u32 {
        self.0.commits().num_commits()
    }

    #[tracing::instrument(skip(self))]
    pub(super) async fn add_commit(&mut self, commit: &Commit) -> BackendResult<()> {
        let new_commit_pos = GlobalCommitPosition(self.num_commits());
        self.add_commit_data(
            commit.id().clone(),
            commit.change_id().clone(),
            commit.parent_ids(),
        );
        if new_commit_pos == GlobalCommitPosition(self.num_commits()) {
            return Ok(()); // commit already indexed
        }
        if self.0.changed_paths().next_mutable_commit_pos() == Some(new_commit_pos) {
            self.add_commit_changed_paths(commit).await?;
        }
        Ok(())
    }

    pub(super) fn add_commit_data(
        &mut self,
        commit_id: CommitId,
        change_id: ChangeId,
        parent_ids: &[CommitId],
    ) {
        self.mutable_commits()
            .add_commit_data(commit_id, change_id, parent_ids);
    }

    // CompositeChangedPathIndex::add_commit() isn't implemented because we need
    // a commit index to merge parent trees, which means we need to borrow self.
    async fn add_commit_changed_paths(&mut self, commit: &Commit) -> BackendResult<()> {
        match collect_changed_paths(self, commit).await {
            Ok(paths) => self.0.changed_paths_mut().add_changed_paths(paths),
            // Path entries are contiguous. Leaving the cursor here lets the
            // commit graph advance without claiming an unknown diff is empty.
            Err(BackendError::MissingParentHistory { .. }) => {}
            Err(err) => return Err(err),
        }
        Ok(())
    }

    pub(super) fn merge_in(&mut self, other: &DefaultReadonlyIndex) {
        let start_commit_pos = GlobalCommitPosition(self.num_commits());
        self.mutable_commits().merge_in(other.readonly_commits());
        if self.0.changed_paths().next_mutable_commit_pos() == Some(start_commit_pos) {
            let other_commits = other.as_composite().commits();
            for self_pos in (start_commit_pos.0..self.num_commits()).map(GlobalCommitPosition) {
                let entry = self.0.commits().entry_by_pos(self_pos);
                let other_pos = other_commits
                    .commit_id_to_pos(&entry.commit_id())
                    .expect("other commits should be merged above");
                let Some(paths) = other.changed_paths().changed_paths(other_pos) else {
                    break; // no more indexed paths in other index
                };
                let paths = paths.map(|path| path.to_owned()).collect();
                self.0.changed_paths_mut().add_changed_paths(paths);
            }
        }
    }
}

impl AsCompositeIndex for DefaultMutableIndex {
    fn as_composite(&self) -> &CompositeIndex {
        &self.0
    }
}

#[async_trait]
impl Index for DefaultMutableIndex {
    async fn shortest_unique_commit_id_prefix_len(
        &self,
        commit_id: &CommitId,
    ) -> IndexResult<usize> {
        self.0.shortest_unique_commit_id_prefix_len(commit_id).await
    }

    async fn resolve_commit_id_prefix(
        &self,
        prefix: &HexPrefix,
    ) -> IndexResult<PrefixResolution<CommitId>> {
        self.0.resolve_commit_id_prefix(prefix).await
    }

    async fn has_id(&self, commit_id: &CommitId) -> IndexResult<bool> {
        self.0.has_id(commit_id).await
    }

    async fn is_ancestor(
        &self,
        ancestor_id: &CommitId,
        descendant_id: &CommitId,
    ) -> IndexResult<bool> {
        self.0.is_ancestor(ancestor_id, descendant_id).await
    }

    async fn common_ancestors(
        &self,
        set1: &[CommitId],
        set2: &[CommitId],
    ) -> IndexResult<Vec<CommitId>> {
        self.0.common_ancestors(set1, set2).await
    }

    fn all_heads_for_gc(&self) -> IndexResult<Box<dyn Iterator<Item = CommitId> + '_>> {
        self.0.all_heads_for_gc()
    }

    async fn heads(
        &self,
        candidates: &mut (dyn Iterator<Item = &CommitId> + Send),
    ) -> IndexResult<Vec<CommitId>> {
        self.0.heads(candidates).await
    }

    async fn changed_paths_in_commit(
        &self,
        commit_id: &CommitId,
    ) -> IndexResult<Option<Box<dyn Iterator<Item = RepoPathBuf> + '_>>> {
        self.0.changed_paths_in_commit(commit_id).await
    }

    fn evaluate_revset(
        &self,
        expression: &ResolvedExpression,
        store: &Arc<Store>,
    ) -> Result<Box<dyn Revset>, RevsetEvaluationError> {
        self.0.evaluate_revset(expression, store)
    }
}

#[async_trait]
impl MutableIndex for DefaultMutableIndex {
    fn as_index(&self) -> &dyn Index {
        self
    }

    fn change_id_index(
        &self,
        heads: &mut dyn Iterator<Item = &CommitId>,
    ) -> IndexResult<Box<dyn ChangeIdIndex + '_>> {
        Ok(Box::new(ChangeIdIndexImpl::new(self, heads)?))
    }

    async fn add_commit(&mut self, commit: &Commit) -> IndexResult<()> {
        Self::add_commit(self, commit)
            .await
            .map_err(|err| IndexError::Other(err.into()))
    }

    fn merge_in(&mut self, other: &dyn ReadonlyIndex) -> IndexResult<()> {
        let other: &DefaultReadonlyIndex = other
            .downcast_ref()
            .expect("index to merge in must be a DefaultReadonlyIndex");
        Self::merge_in(self, other);
        Ok(())
    }
}

fn resolve_neighbor_ids<'a, K: Ord, V>(
    lookup_table: &'a BTreeMap<K, V>,
    id: &K,
) -> (Option<&'a K>, Option<&'a K>) {
    let prev_id = lookup_table
        .range((Bound::Unbounded, Bound::Excluded(id)))
        .next_back()
        .map(|(id, _)| id);
    let next_id = lookup_table
        .range((Bound::Excluded(id), Bound::Unbounded))
        .next()
        .map(|(id, _)| id);
    (prev_id, next_id)
}

fn resolve_id_prefix<'a, K: ObjectId + Ord, V>(
    lookup_table: &'a BTreeMap<K, V>,
    prefix: &HexPrefix,
    min_bytes_prefix: &K,
) -> PrefixResolution<(&'a K, &'a V)> {
    let mut matches = lookup_table
        .range((Bound::Included(min_bytes_prefix), Bound::Unbounded))
        .take_while(|&(id, _)| prefix.matches(id))
        .fuse();
    match (matches.next(), matches.next()) {
        (Some(entry), None) => PrefixResolution::SingleMatch(entry),
        (Some(_), Some(_)) => PrefixResolution::AmbiguousMatch,
        (None, _) => PrefixResolution::NoMatch,
    }
}
