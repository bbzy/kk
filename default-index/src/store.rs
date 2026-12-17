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

#![expect(missing_docs)]

use std::collections::HashMap;
use std::fs;
use std::future;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::pin::pin;
use std::slice;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt as _;
use futures::TryStreamExt as _;
use futures::stream;
use itertools::Itertools as _;
use jj_core::backend::BackendError;
use jj_core::backend::BackendInitError;
use jj_core::backend::CommitId;
use jj_core::commit::CommitByCommitterTimestamp;
use jj_core::dag_walk_async;
use jj_core::index::MutableIndex;
use jj_core::index::ReadonlyIndex;
use jj_core::index_store::IndexStore;
use jj_core::index_store::IndexStoreError;
use jj_core::index_store::IndexStoreResult;
use jj_core::object_id::ObjectId as _;
use jj_core::op_store::OpStoreError;
use jj_core::op_store::OperationId;
use jj_core::op_walk;
use jj_core::operation::Operation;
use jj_core::store::Store;
use jj_local_util::file_util;
use jj_local_util::file_util::IoResultExt as _;
use jj_local_util::file_util::PathError;
use jj_local_util::file_util::new_temp_file_with_default_permissions;
use prost::Message as _;
use thiserror::Error;

use super::cache_io;
use super::changed_path::ChangedPathIndexSegmentId;
use super::changed_path::CompositeChangedPathIndex;
use super::changed_path::collect_changed_paths;
use super::composite::AsCompositeIndex as _;
use super::composite::CommitIndexSegmentId;
use super::entry::GlobalCommitPosition;
use super::mutable::DefaultMutableIndex;
use super::readonly::DefaultReadonlyIndex;
use super::readonly::FieldLengths;
use super::readonly::ReadonlyCommitIndexSegment;
use super::readonly::ReadonlyIndexLoadError;
use super::skeleton::GraphCacheSource;

// BLAKE2b-512 hash length in hex string
const SEGMENT_FILE_NAME_LENGTH: usize = 64 * 2;

impl DefaultIndexStoreError {
    fn is_cache_miss(&self) -> bool {
        match self {
            Self::LoadAssociation(error) => matches!(
                error.source.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
            ),
            Self::LoadIndex(error) => error.is_corrupt_or_not_found(),
            _ => false,
        }
    }
}

/// Error that may occur during `DefaultIndexStore` initialization.
#[derive(Debug, Error)]
#[error("Failed to initialize index store")]
pub struct DefaultIndexStoreInitError(#[from] pub PathError);

impl From<DefaultIndexStoreInitError> for BackendInitError {
    fn from(err: DefaultIndexStoreInitError) -> Self {
        Self::new(err)
    }
}

#[derive(Debug, Error)]
pub enum DefaultIndexStoreError {
    #[error("Failed to associate index files with an operation {op_id}")]
    AssociateIndex {
        op_id: OperationId,
        source: PathError,
    },
    #[error("Failed to load associated index file names")]
    LoadAssociation(#[source] PathError),
    #[error(transparent)]
    LoadIndex(ReadonlyIndexLoadError),
    #[error("Failed to write index file")]
    SaveIndex(#[source] PathError),
    #[error("Failed to index commits at operation {op_id}")]
    IndexCommits {
        op_id: OperationId,
        source: BackendError,
    },
    #[error(transparent)]
    OpStore(#[from] OpStoreError),
}

#[derive(Debug)]
pub struct DefaultIndexStore {
    dir: PathBuf,
}

impl DefaultIndexStore {
    pub const NAME: &str = "default";

    pub fn init(dir: &Path) -> Result<Self, DefaultIndexStoreInitError> {
        let store = Self {
            dir: dir.to_owned(),
        };
        store.ensure_base_dirs()?;
        Ok(store)
    }

    pub fn load(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
        }
    }

    pub fn reinit(&self) -> Result<(), DefaultIndexStoreInitError> {
        // Create base directories in case the store was initialized by old jj.
        self.ensure_base_dirs()?;
        // Remove all operation links to trigger rebuilding.
        file_util::remove_dir_contents(&self.op_links_dir())?;
        let legacy_operations_dir = self.dir.join("operations"); // jj < 0.33
        if legacy_operations_dir.exists() {
            file_util::remove_dir_contents(&legacy_operations_dir)?;
            fs::remove_dir(&legacy_operations_dir).context(&legacy_operations_dir)?;
        }
        // Remove index segments to save disk space. If raced, new segment file
        // will be created by the other process.
        file_util::remove_dir_contents(&self.commit_segments_dir())?;
        file_util::remove_dir_contents(&self.changed_path_segments_dir())?;
        // jj <= 0.14 created segment files in the top directory
        for entry in self.dir.read_dir().context(&self.dir)? {
            let entry = entry.context(&self.dir)?;
            let path = entry.path();
            if path.file_name().unwrap().len() != SEGMENT_FILE_NAME_LENGTH {
                // Skip "type" file, "operations" directory, etc.
                continue;
            }
            fs::remove_file(&path).context(&path)?;
        }
        Ok(())
    }

    fn ensure_base_dirs(&self) -> Result<(), PathError> {
        for dir in [
            self.op_links_dir(),
            self.commit_segments_dir(),
            self.changed_path_segments_dir(),
        ] {
            file_util::create_or_reuse_dir(&dir).context(&dir)?;
        }
        Ok(())
    }

    /// Capture the small operation-to-segment association across a read pause.
    /// A read-only index built entirely in memory may have no on-disk link.
    pub fn operation_link(&self, id: &OperationId) -> io::Result<Option<Vec<u8>>> {
        let dir = self.op_links_dir();
        for name in [format!("{}.v2", id.hex()), id.hex()] {
            match fs::read(dir.join(name)) {
                Ok(bytes) => return Ok(Some(bytes)),
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            }
        }

        Ok(None)
    }

    /// Directory for mapping from operations to segments. (jj >= 0.33)
    fn op_links_dir(&self) -> PathBuf {
        self.dir.join("op_links")
    }

    /// Directory for commit segment files.
    fn commit_segments_dir(&self) -> PathBuf {
        self.dir.join("segments")
    }

    /// Directory for changed-path segment files.
    fn changed_path_segments_dir(&self) -> PathBuf {
        self.dir.join("changed_paths")
    }

    fn load_index_at_operation(
        &self,
        op_id: &OperationId,
        lengths: FieldLengths,
    ) -> Result<DefaultReadonlyIndex, DefaultIndexStoreError> {
        let modern = self.op_links_dir().join(format!("{}.v2", op_id.hex()));
        let load = |path: &Path,
                    checked: bool|
         -> Result<
            crate::protos::default_index::SegmentControl,
            DefaultIndexStoreError,
        > {
            let data = fs::read(path)
                .context(path)
                .map_err(DefaultIndexStoreError::LoadAssociation)?;
            let payload = if checked {
                cache_io::decode_link(op_id.as_bytes(), &data)
                    .context(path)
                    .map_err(DefaultIndexStoreError::LoadAssociation)?
            } else {
                &data
            };
            let proto = crate::protos::default_index::SegmentControl::decode(payload)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
                .context(path)
                .map_err(DefaultIndexStoreError::LoadAssociation)?;
            if proto.commit_segment_id.len() != 64
                || proto
                    .changed_path_segment_ids
                    .iter()
                    .any(|id| id.len() != 64)
                || (proto.changed_path_start_commit_pos.is_none()
                    && !proto.changed_path_segment_ids.is_empty())
            {
                return Err(DefaultIndexStoreError::LoadAssociation(PathError {
                    path: path.to_owned(),
                    source: io::Error::new(io::ErrorKind::InvalidData, "invalid index link IDs"),
                }));
            }
            Ok(proto)
        };
        let proto = match load(&modern, true) {
            Ok(proto) => proto,
            Err(err) if err.is_cache_miss() => load(&self.op_links_dir().join(op_id.hex()), false)?,
            Err(err) => return Err(err),
        };
        let commit_segment_id = CommitIndexSegmentId::new(proto.commit_segment_id);
        let changed_path_start_commit_pos = proto
            .changed_path_start_commit_pos
            .map(GlobalCommitPosition);
        let changed_path_segment_ids = proto
            .changed_path_segment_ids
            .into_iter()
            .map(ChangedPathIndexSegmentId::new)
            .collect_vec();

        let commits = ReadonlyCommitIndexSegment::load(
            &self.commit_segments_dir(),
            commit_segment_id,
            lengths,
        )
        .map_err(DefaultIndexStoreError::LoadIndex)?;
        // TODO: lazy load or mmap?
        let changed_paths = if let Some(start_commit_pos) = changed_path_start_commit_pos {
            CompositeChangedPathIndex::load(
                &self.changed_path_segments_dir(),
                start_commit_pos,
                &changed_path_segment_ids,
            )
            .map_err(DefaultIndexStoreError::LoadIndex)?
        } else {
            CompositeChangedPathIndex::null()
        };
        if changed_paths.start_commit_pos().is_some_and(|start| {
            start
                .0
                .checked_add(changed_paths.num_commits())
                .is_none_or(|end| end > commits.as_composite().num_commits())
        }) {
            return Err(DefaultIndexStoreError::LoadIndex(
                ReadonlyIndexLoadError::invalid_data(
                    "changed-path",
                    op_id.hex(),
                    "invalid commit range",
                ),
            ));
        }
        let source = GraphCacheSource::for_index(
            &self.dir,
            &commits,
            commits.as_composite().num_commits(),
            true,
        );
        let mut index = DefaultReadonlyIndex::from_segment(commits, Arc::new(changed_paths));
        index.set_graph_cache(source);
        Ok(index)
    }

    /// Rebuilds index for the given `operation`.
    ///
    /// The index to be built will be calculated from one of the ancestor
    /// operations if exists. Use `reinit()` to rebuild index from scratch.
    #[tracing::instrument(skip(self, store))]
    pub async fn build_index_at_operation(
        &self,
        operation: &Operation,
        store: &Arc<Store>,
    ) -> Result<DefaultReadonlyIndex, DefaultIndexStoreError> {
        let mutable = self
            .build_mutable_index_at_operation(operation, store)
            .await?;
        self.save_mutable_index(mutable, operation.id())
    }

    async fn build_mutable_index_at_operation(
        &self,
        operation: &Operation,
        store: &Arc<Store>,
    ) -> Result<DefaultMutableIndex, DefaultIndexStoreError> {
        tracing::info!("scanning operations to index");
        let field_lengths = FieldLengths {
            commit_id: store.commit_id_length(),
            change_id: store.change_id_length(),
        };
        // Pick the latest existing ancestor operation as the parent segment.
        let mut unindexed_ops = Vec::new();
        let mut parent_op = None;
        let mut maybe_parent_index = None;
        let mut ancestors = pin!(op_walk::walk_ancestors(slice::from_ref(operation)));
        let scan = store
            .progress()
            .start("Scanning operations to index", "operations", None);
        while let Some(op) = ancestors.next().await {
            scan.advance(1);
            let op = op?;
            match self.load_index_at_operation(op.id(), field_lengths) {
                Ok(index) => {
                    parent_op = Some(op);
                    maybe_parent_index = Some(index);
                    break;
                }
                Err(err) if err.is_cache_miss() => unindexed_ops.push(op),
                Err(err) => return Err(err),
            }
        }
        let ops_to_visit = if let Some(op) = &parent_op {
            // There may be concurrent ops, so revisit from the head. The parent
            // op is usually shallow if existed.
            op_walk::walk_ancestors_range(slice::from_ref(operation), slice::from_ref(op))
                .try_collect()
                .await?
        } else {
            unindexed_ops
        };
        drop(scan);
        let finding = store.progress().stage("Finding commits to index");
        tracing::info!(
            ops_count = ops_to_visit.len(),
            "collecting head commits to index"
        );
        let mut historical_heads: HashMap<CommitId, OperationId> = HashMap::new();
        for op in &ops_to_visit {
            for commit_id in itertools::chain(
                op.all_referenced_commit_ids(),
                op.view().await?.all_referenced_commit_ids(),
            ) {
                if !historical_heads.contains_key(commit_id) {
                    historical_heads.insert(commit_id.clone(), op.id().clone());
                }
            }
        }
        let mut mutable_index = match &maybe_parent_index {
            Some(index) => index.start_modification(),
            None => DefaultMutableIndex::full(field_lengths),
        };

        tracing::info!(
            ?maybe_parent_index,
            heads_count = historical_heads.len(),
            "indexing commits reachable from historical heads"
        );
        // Build a list of ancestors of heads where parents come after the
        // commit itself.
        let parent_index_has_id = |id: &CommitId| {
            maybe_parent_index
                .as_ref()
                .is_some_and(|index| index.has_id_impl(id))
        };
        let get_commit_with_op = async |commit_id: &CommitId, op_id: &OperationId| {
            let op_id = op_id.clone();
            match store.get_commit_async(commit_id).await {
                // Propagate head's op_id to report possible source of an error.
                // The op_id doesn't have to be included in the sort key, but
                // that wouldn't matter since the commit should be unique.
                Ok(commit) => Ok((CommitByCommitterTimestamp(commit), op_id)),
                Err(source) => Err(DefaultIndexStoreError::IndexCommits { op_id, source }),
            }
        };
        let commits = dag_walk_async::topo_order_reverse_ord(
            stream::iter(&historical_heads)
                .filter(|&(commit_id, _)| future::ready(!parent_index_has_id(commit_id)))
                .map(|(commit_id, op_id)| get_commit_with_op(commit_id, op_id))
                .buffered(store.concurrency())
                .collect::<Vec<_>>()
                .await,
            |(CommitByCommitterTimestamp(commit), _)| commit.id().clone(),
            async |(CommitByCommitterTimestamp(commit), op_id)| {
                stream::iter(commit.parent_ids())
                    .filter(|&id| future::ready(!parent_index_has_id(id)))
                    .map(|commit_id| get_commit_with_op(commit_id, op_id))
                    .buffered(store.concurrency())
                    .collect::<Vec<_>>()
                    .await
            },
            |_| panic!("graph has cycle"),
        )
        .await?;
        drop(finding);
        let progress =
            store
                .progress()
                .start("Indexing history", "commits", Some(commits.len() as u64));
        for (CommitByCommitterTimestamp(commit), op_id) in commits.iter().rev() {
            mutable_index.add_commit(commit).await.map_err(|source| {
                DefaultIndexStoreError::IndexCommits {
                    op_id: op_id.clone(),
                    source,
                }
            })?;
            progress.advance(1);
        }

        Ok(mutable_index)
    }

    /// Builds changed-path index for the specified operation.
    ///
    /// At most `max_commits` number of commits will be scanned from the latest
    /// unindexed commit.
    #[tracing::instrument(skip(self, store, progress_callback))]
    pub async fn build_changed_path_index_at_operation(
        &self,
        op_id: &OperationId,
        store: &Arc<Store>,
        max_commits: u32,
        mut progress_callback: impl FnMut(&DefaultChangedPathIndexProgress),
    ) -> Result<DefaultReadonlyIndex, DefaultIndexStoreError> {
        // Create directories in case the store was initialized by jj < 0.33.
        self.ensure_base_dirs()
            .map_err(DefaultIndexStoreError::SaveIndex)?;
        let field_lengths = FieldLengths {
            commit_id: store.commit_id_length(),
            change_id: store.change_id_length(),
        };
        let index = self.load_index_at_operation(op_id, field_lengths)?;
        let old_changed_paths = index.changed_paths();

        // Distribute max_commits to contiguous pre/post ranges:
        //   ..|pre|old_changed_paths|post|
        //   (where pre.len() + post.len() <= max_commits)
        let pre_start;
        let pre_end;
        let post_start;
        let post_end;
        if let Some(GlobalCommitPosition(pos)) = old_changed_paths.start_commit_pos() {
            post_start = pos + old_changed_paths.num_commits();
            assert!(post_start <= index.num_commits());
            post_end = u32::saturating_add(post_start, max_commits).min(index.num_commits());
            pre_start = u32::saturating_sub(pos, max_commits - (post_end - post_start));
            pre_end = pos;
        } else {
            pre_start = u32::saturating_sub(index.num_commits(), max_commits);
            pre_end = index.num_commits();
            post_start = pre_end;
            post_end = pre_end;
        }

        let mut progress = DefaultChangedPathIndexProgress {
            current: 0,
            total: (pre_end - pre_start) + (post_end - post_start),
        };
        let mut emit_progress = || {
            progress_callback(&progress);
            progress.current += 1;
        };

        let to_index_err = |source| DefaultIndexStoreError::IndexCommits {
            op_id: op_id.clone(),
            source,
        };
        let index_commit = async |changed_paths: &mut CompositeChangedPathIndex,
                                  pos: GlobalCommitPosition| {
            assert_eq!(changed_paths.next_mutable_commit_pos(), Some(pos));
            let commit_id = index.as_composite().commits().entry_by_pos(pos).commit_id();
            let commit = store.get_commit_async(&commit_id).await?;
            let paths = collect_changed_paths(&index, &commit).await?;
            changed_paths.add_changed_paths(paths);
            Ok(())
        };

        // Index pre range
        let mut new_changed_paths =
            CompositeChangedPathIndex::empty(GlobalCommitPosition(pre_start));
        new_changed_paths.make_mutable();
        tracing::info!(?pre_start, ?pre_end, "indexing changed paths in commits");
        for pos in (pre_start..pre_end).map(GlobalCommitPosition) {
            emit_progress();
            index_commit(&mut new_changed_paths, pos)
                .await
                .map_err(to_index_err)?;
        }
        new_changed_paths
            .save_in(&self.changed_path_segments_dir())
            .map_err(DefaultIndexStoreError::SaveIndex)?;

        // Copy previously-indexed segments
        new_changed_paths.append_segments(old_changed_paths);

        // Index post range, which is usually empty
        new_changed_paths.make_mutable();
        tracing::info!(?post_start, ?post_end, "indexing changed paths in commits");
        for pos in (post_start..post_end).map(GlobalCommitPosition) {
            emit_progress();
            index_commit(&mut new_changed_paths, pos)
                .await
                .map_err(to_index_err)?;
        }
        new_changed_paths.maybe_squash_with_ancestors();
        new_changed_paths
            .save_in(&self.changed_path_segments_dir())
            .map_err(DefaultIndexStoreError::SaveIndex)?;

        // Update the operation link to point to the new segments
        let commits = index.readonly_commits().clone();
        let index = DefaultReadonlyIndex::from_segment(commits, Arc::new(new_changed_paths));
        self.associate_index_with_operation(&index, op_id)
            .map_err(|source| DefaultIndexStoreError::AssociateIndex {
                op_id: op_id.to_owned(),
                source,
            })?;
        emit_progress();
        Ok(index)
    }

    fn save_mutable_index(
        &self,
        index: DefaultMutableIndex,
        op_id: &OperationId,
    ) -> Result<DefaultReadonlyIndex, DefaultIndexStoreError> {
        // Create directories in case the store was initialized by jj < 0.33.
        self.ensure_base_dirs()
            .map_err(DefaultIndexStoreError::SaveIndex)?;
        let graph_base = index.as_composite().graph_cache().cloned();
        let (commits, mut changed_paths) = index.into_segment();
        let commits = commits
            .maybe_squash_with_ancestors()
            .save_in(&self.commit_segments_dir())
            .map_err(DefaultIndexStoreError::SaveIndex)?;
        let changed_paths_mut = Arc::make_mut(&mut changed_paths);
        changed_paths_mut.maybe_squash_with_ancestors();
        changed_paths_mut
            .save_in(&self.changed_path_segments_dir())
            .map_err(DefaultIndexStoreError::SaveIndex)?;
        let source = GraphCacheSource::for_index(
            &self.dir,
            &commits,
            commits.as_composite().num_commits(),
            true,
        );
        if let Some(base) = graph_base {
            base.update(&source, commits.as_composite());
        }
        let mut index = DefaultReadonlyIndex::from_segment(commits, changed_paths);
        index.set_graph_cache(source);
        self.associate_index_with_operation(&index, op_id)
            .map_err(|source| DefaultIndexStoreError::AssociateIndex {
                op_id: op_id.to_owned(),
                source,
            })?;
        Ok(index)
    }

    /// Records a link from the given operation to the this index version.
    fn associate_index_with_operation(
        &self,
        index: &DefaultReadonlyIndex,
        op_id: &OperationId,
    ) -> Result<(), PathError> {
        let proto = crate::protos::default_index::SegmentControl {
            commit_segment_id: index.readonly_commits().id().to_bytes(),
            changed_path_start_commit_pos: index
                .changed_paths()
                .start_commit_pos()
                .map(|GlobalCommitPosition(start)| start),
            changed_path_segment_ids: index
                .changed_paths()
                .readonly_segments()
                .iter()
                .map(|segment| segment.id().to_bytes())
                .collect(),
        };
        let dir = self.op_links_dir();
        let mut temp_file = new_temp_file_with_default_permissions(&dir).context(&dir)?;
        let bytes = cache_io::encode_link(op_id.as_bytes(), &proto.encode_to_vec());
        temp_file
            .as_file_mut()
            .write_all(&bytes)
            .context(temp_file.path())?;
        let path = dir.join(format!("{}.v2", op_id.hex()));
        cache_io::publish(temp_file, &path).context(&path)?;
        Ok(())
    }
}

#[async_trait(?Send)]
impl IndexStore for DefaultIndexStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    async fn get_index_at_op(
        &self,
        op: &Operation,
        store: &Arc<Store>,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        let field_lengths = FieldLengths {
            commit_id: store.commit_id_length(),
            change_id: store.change_id_length(),
        };
        let index = match self.load_index_at_operation(op.id(), field_lengths) {
            Ok(index) => index,
            Err(err) if err.is_cache_miss() => self
                .build_index_at_operation(op, store)
                .await
                .map_err(|err| IndexStoreError::Read(err.into()))?,
            Err(err) => return Err(IndexStoreError::Read(err.into())),
        };
        Ok(Box::new(index))
    }

    async fn get_index_at_op_readonly(
        &self,
        op: &Operation,
        store: &Arc<Store>,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        let field_lengths = FieldLengths {
            commit_id: store.commit_id_length(),
            change_id: store.change_id_length(),
        };
        let mut index = match self.load_index_at_operation(op.id(), field_lengths) {
            Ok(index) => index,
            Err(err) if err.is_cache_miss() => {
                let mutable = self
                    .build_mutable_index_at_operation(op, store)
                    .await
                    .map_err(|err| IndexStoreError::Read(err.into()))?;
                let (commits, mut paths) = mutable.into_segment();
                Arc::make_mut(&mut paths).freeze();
                DefaultReadonlyIndex::from_segment(commits.freeze(), paths)
            }
            Err(err) => return Err(IndexStoreError::Read(err.into())),
        };
        if let Some(source) = index.as_composite().graph_cache().cloned() {
            index.set_graph_cache(source.readonly());
        }
        Ok(Box::new(index))
    }

    fn write_index(
        &self,
        index: Box<dyn MutableIndex>,
        op: &Operation,
    ) -> IndexStoreResult<Box<dyn ReadonlyIndex>> {
        let index: Box<DefaultMutableIndex> = index
            .downcast()
            .expect("index to merge in must be a DefaultMutableIndex");
        let index = self
            .save_mutable_index(*index, op.id())
            .map_err(|err| IndexStoreError::Write(err.into()))?;
        Ok(Box::new(index))
    }
}

/// Progress of [`DefaultIndexStore::build_changed_path_index_at_operation()`].
#[derive(Clone, Debug)]
pub struct DefaultChangedPathIndexProgress {
    pub current: u32,
    pub total: u32,
}
