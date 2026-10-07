// Copyright 2020 The Jujutsu Authors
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

//! A wrapper around the [`Backend`] that provides convenient types and caching.

use std::any::Any;
use std::any::TypeId;
use std::collections::HashMap;
use std::fmt::Debug;
use std::fmt::Formatter;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::Weak;

use futures::AsyncRead;
use futures::stream::BoxStream;
use pollster::FutureExt as _;

use crate::backend;
use crate::backend::Backend;
use crate::backend::BackendResult;
use crate::backend::ChangeId;
use crate::backend::CommitId;
use crate::backend::CopyRecord;
use crate::backend::FileId;
use crate::backend::SigningFn;
use crate::backend::SymlinkId;
use crate::backend::TreeId;
use crate::cached_loader::CachedLoader;
use crate::commit::Commit;
use crate::files::MergeOptions;
use crate::merge::Merge;
use crate::merged_tree::MergedTree;
use crate::repo_path::RepoPath;
use crate::repo_path::RepoPathBuf;
use crate::signing::Signer;
use crate::tree::Tree;
use crate::tree_merge::TreeMergeCache;

// There are more tree objects than commits, and trees are often shared across
// commits.
const COMMIT_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(256).unwrap();
const EXPANDED_COMMIT_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(4 * 1024).unwrap();
const MAX_REWRITE_OBSERVATIONS: usize = 256 * 1024;
const TREE_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(1000).unwrap();
const EXPANDED_TREE_CACHE_CAPACITY: NonZeroUsize = NonZeroUsize::new(2048).unwrap();

/// Wraps the low-level backend and makes it return more convenient types. Also
/// adds caching.
pub struct Store {
    progress: crate::progress::Progress,
    backend: Box<dyn Backend>,
    signer: Signer,
    // Concurrent cache misses for the same object share a single backend read.
    commit_cache: CachedLoader<CommitId, Arc<backend::Commit>>,
    commit_cache_expansion: OnceLock<Mutex<CommitCacheState>>,
    tree_cache: CachedLoader<(RepoPathBuf, TreeId), Arc<backend::Tree>>,
    tree_cache_expansions: Mutex<usize>,
    // At most one completed diff, shared by checkout and directory indexing.
    pub(crate) checkout_diff: Mutex<Option<Arc<crate::merged_tree::CheckoutDiff>>>,
    merge_options: MergeOptions,
    tree_merge_cache: OnceLock<TreeMergeCache>,
    extension_caches: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
    empty_cache: OnceLock<Option<crate::commit_empty_cache::CommitEmptyCache>>,
}

#[derive(Default)]
struct CommitCacheState {
    users: usize,
    observations: HashMap<CommitId, RewriteObservation>,
}

struct RewriteObservation {
    has_conflict: bool,
    // A move plan already owns the old commits. Reuse them while they
    // live, without keeping their messages and signatures alive ourselves.
    source: Weak<backend::Commit>,
}

/// Keeps decoded commits available during a history rewrite.
#[must_use = "the commit cache returns to its normal capacity when the last guard is dropped"]
pub struct CommitCacheExpansion {
    store: Arc<Store>,
}

impl Drop for CommitCacheExpansion {
    fn drop(&mut self) {
        let state = self.store.commit_cache_expansion.get().unwrap();
        let mut state = state.lock().unwrap();
        state.users -= 1;
        if state.users == 0 {
            state.observations = HashMap::new();
            self.store.commit_cache.resize(COMMIT_CACHE_CAPACITY);
        }
    }
}

/// Keeps an expanded tree cache on a store until the last guard is dropped.
#[must_use = "the tree cache returns to its normal capacity when the last guard is dropped"]
pub struct TreeCacheExpansion {
    store: Arc<Store>,
}

impl Drop for TreeCacheExpansion {
    fn drop(&mut self) {
        let mut expansions = self.store.tree_cache_expansions.lock().unwrap();
        *expansions -= 1;
        if *expansions == 0 {
            self.store.tree_cache.resize(TREE_CACHE_CAPACITY);
        }
    }
}

impl Debug for Store {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), std::fmt::Error> {
        f.debug_struct("Store")
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

impl Store {
    /// Creates a store wrapping `backend`.
    pub fn new(
        backend: Box<dyn Backend>,
        signer: Signer,
        merge_options: MergeOptions,
    ) -> Arc<Self> {
        Self::new_with_progress(backend, signer, merge_options, Default::default())
    }

    /// Creates a store reporting work to the current invocation.
    pub fn new_with_progress(
        backend: Box<dyn Backend>,
        signer: Signer,
        merge_options: MergeOptions,
        progress: crate::progress::Progress,
    ) -> Arc<Self> {
        Arc::new(Self {
            progress,
            backend,
            signer,
            commit_cache: CachedLoader::new(COMMIT_CACHE_CAPACITY),
            commit_cache_expansion: OnceLock::new(),
            tree_cache: CachedLoader::new(TREE_CACHE_CAPACITY),
            tree_cache_expansions: Mutex::new(0),
            checkout_diff: Mutex::default(),
            merge_options,
            tree_merge_cache: OnceLock::new(),
            extension_caches: Mutex::new(HashMap::new()),
            empty_cache: OnceLock::new(),
        })
    }

    /// Progress observer inherited by work on this store.
    pub fn progress(&self) -> &crate::progress::Progress {
        &self.progress
    }

    /// The underlying backend.
    pub fn backend(&self) -> &dyn Backend {
        self.backend.as_ref()
    }

    /// Returns backend as the implementation type.
    pub fn backend_impl<T: Backend>(&self) -> Option<&T> {
        self.backend.downcast_ref()
    }

    /// The signer used for signing and verifying commits.
    pub fn signer(&self) -> &Signer {
        &self.signer
    }

    /// Default merge options to be used when resolving parent trees.
    pub fn merge_options(&self) -> &MergeOptions {
        &self.merge_options
    }

    pub(crate) fn tree_merge_cache(&self) -> &TreeMergeCache {
        self.tree_merge_cache
            .get_or_init(|| TreeMergeCache::new(self))
    }

    /// Groups persistent merge results by shard during a bulk rewrite.
    /// Overlapping batches share a bounded buffer until the last guard drops.
    #[must_use]
    pub fn batch_tree_merge_cache_writes(&self) -> impl Drop + '_ {
        self.tree_merge_cache().batch()
    }

    /// Returns a typed cache shared by higher-layer operations using this Store.
    pub fn extension_cache<T: Default + Send + Sync + 'static>(&self) -> Arc<T> {
        let value = self
            .extension_caches
            .lock()
            .unwrap()
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Arc::new(T::default()))
            .clone();
        value
            .downcast::<T>()
            .unwrap_or_else(|_| unreachable!("cache keys identify their value type"))
    }

    /// Rebuildable merge-empty results for this Store's immutable context.
    pub fn empty_cache(&self) -> Option<&crate::commit_empty_cache::CommitEmptyCache> {
        self.empty_cache
            .get_or_init(|| {
                crate::commit_empty_cache::CommitEmptyCache::new(self)
                    .ok()
                    .flatten()
            })
            .as_ref()
    }

    /// Returns copy records between `root` and `head`. See [`Backend::get_copy_records()`].
    pub fn get_copy_records(
        &self,
        paths: Option<&[RepoPathBuf]>,
        root: &CommitId,
        head: &CommitId,
    ) -> BackendResult<BoxStream<'_, BackendResult<CopyRecord>>> {
        self.backend.get_copy_records(paths, root, head)
    }

    /// The length of commit IDs in bytes.
    pub fn commit_id_length(&self) -> usize {
        self.backend.commit_id_length()
    }

    /// The length of change IDs in bytes.
    pub fn change_id_length(&self) -> usize {
        self.backend.change_id_length()
    }

    /// The root commit's ID.
    pub fn root_commit_id(&self) -> &CommitId {
        self.backend.root_commit_id()
    }

    /// The root commit's change ID.
    pub fn root_change_id(&self) -> &ChangeId {
        self.backend.root_change_id()
    }

    /// The empty tree's ID.
    pub fn empty_tree_id(&self) -> &TreeId {
        self.backend.empty_tree_id()
    }

    /// The number of concurrent requests the backend can handle well. See
    /// [`Backend::concurrency()`].
    pub fn concurrency(&self) -> usize {
        self.backend.concurrency()
    }

    /// Returns a resolved empty tree.
    pub fn empty_merged_tree(self: &Arc<Self>) -> MergedTree {
        let empty_tree_id = self.backend.empty_tree_id().clone();
        MergedTree::resolved(self.clone(), empty_tree_id)
    }

    /// Returns the ID of a resolved empty tree.
    pub fn empty_merged_tree_id(&self) -> Merge<TreeId> {
        Merge::resolved(self.backend.empty_tree_id().clone())
    }

    /// Returns the root commit.
    pub async fn root_commit(self: &Arc<Self>) -> Commit {
        self.get_commit_async(self.backend.root_commit_id())
            .await
            .unwrap()
    }

    /// Reads a commit, blocking until it's loaded. Prefer
    /// [`Self::get_commit_async()`] in new code.
    pub fn get_commit(self: &Arc<Self>, id: &CommitId) -> BackendResult<Commit> {
        self.get_commit_async(id).block_on()
    }

    /// Reads a commit, using the cache if possible.
    pub async fn get_commit_async(self: &Arc<Self>, id: &CommitId) -> BackendResult<Commit> {
        self.get_commit_with_preloaded(id, None).await
    }

    /// Loads a commit through the normal cache, optionally reusing data already
    /// read from the same backend with the same history projection and metadata.
    pub async fn get_commit_with_preloaded(
        self: &Arc<Self>,
        id: &CommitId,
        preloaded: Option<&Arc<backend::Commit>>,
    ) -> BackendResult<Commit> {
        let data = self
            .commit_cache
            .get_or_load(id, || {
                let store = self.clone();
                let id = id.clone();
                let preloaded = preloaded.cloned();
                async move {
                    let commit = match preloaded {
                        Some(commit) => commit,
                        None => {
                            if let Some(commit) = store.rewrite_source(&id) {
                                return Ok(commit);
                            }
                            Arc::new(store.backend.read_commit(&id).await?)
                        }
                    };
                    store.observe_commit(&id, &commit, || Arc::downgrade(&commit));
                    Ok::<_, backend::BackendError>(commit)
                }
            })
            .await?;
        Ok(Commit::new(self.clone(), id.clone(), data))
    }

    /// Prefetches backend metadata only for commits not already in this cache.
    /// Commit loads still go through the normal concurrent-load coalescing.
    pub fn prefetch_commit_metadata(&self, ids: &[CommitId]) {
        let ids = self.commit_cache.unloaded_keys(ids);
        if !ids.is_empty() {
            self.backend.prefetch_commit_metadata(&ids);
        }
    }

    /// Writes a commit to the backend, optionally signing it. The commit must
    /// have at least one parent.
    pub async fn write_commit(
        self: &Arc<Self>,
        commit: backend::Commit,
        sign_with: Option<&mut SigningFn<'_>>,
    ) -> BackendResult<Commit> {
        assert!(!commit.parents.is_empty());

        let (commit_id, commit) = self.backend.write_commit(commit, sign_with).await?;
        // The CLI discards each result. Avoid pinning its allocation.
        self.observe_commit(&commit_id, &commit, Weak::new);
        let data = Arc::new(commit);
        self.commit_cache.insert(commit_id.clone(), data.clone());

        Ok(Commit::new(self.clone(), commit_id, data))
    }

    fn rewrite_source(&self, id: &CommitId) -> Option<Arc<backend::Commit>> {
        let state = self.commit_cache_expansion.get()?.lock().unwrap();
        state.observations.get(id)?.source.upgrade()
    }

    // Key by the full ID within this store. Only the conflict bit needs
    // to survive the last owner of the decoded commit.
    fn observe_commit(
        &self,
        id: &CommitId,
        commit: &backend::Commit,
        source: impl FnOnce() -> Weak<backend::Commit>,
    ) {
        let Some(state) = self.commit_cache_expansion.get() else {
            return;
        };
        let mut state = state.lock().unwrap();
        if state.users > 0 && state.observations.len() < MAX_REWRITE_OBSERVATIONS {
            state.observations.insert(
                id.clone(),
                RewriteObservation {
                    has_conflict: !commit.root_tree.is_resolved(),
                    source: source(),
                },
            );
        }
    }

    /// Returns whether this commit's root tree has conflicts, reusing
    /// observations from this rewrite even after the decoded commit expired.
    pub fn commit_has_conflict(self: &Arc<Self>, id: &CommitId) -> BackendResult<bool> {
        if let Some(state) = self.commit_cache_expansion.get()
            && let Some(entry) = state.lock().unwrap().observations.get(id)
        {
            return Ok(entry.has_conflict);
        }
        Ok(self.get_commit(id)?.has_conflict())
    }

    /// Temporarily keeps more decoded commits and their root conflict flags
    /// while a rewrite visits old and new revisions.
    pub fn expand_commit_cache(self: &Arc<Self>) -> CommitCacheExpansion {
        let state = self.commit_cache_expansion.get_or_init(Mutex::default);
        let mut state = state.lock().unwrap();
        if state.users == 0 {
            self.commit_cache.resize(EXPANDED_COMMIT_CACHE_CAPACITY);
        }
        state.users += 1;
        CommitCacheExpansion {
            store: self.clone(),
        }
    }

    /// Temporarily increases the capacity of this store's decoded tree cache.
    ///
    /// Use before operations that read or write trees and soon revisit them.
    /// Other users of the same store share the cache and its expanded capacity.
    pub fn expand_tree_cache(self: &Arc<Self>) -> TreeCacheExpansion {
        let mut expansions = self.tree_cache_expansions.lock().unwrap();
        if *expansions == 0 {
            self.tree_cache.resize(EXPANDED_TREE_CACHE_CAPACITY);
        }
        *expansions += 1;
        TreeCacheExpansion {
            store: self.clone(),
        }
    }

    /// Reads the tree at directory `dir`, using the cache if possible.
    pub async fn get_tree(self: &Arc<Self>, dir: RepoPathBuf, id: &TreeId) -> BackendResult<Tree> {
        let data = self.get_backend_tree(&dir, id).await?;
        Ok(Tree::new(self.clone(), dir, id.clone(), data))
    }

    async fn get_backend_tree(
        self: &Arc<Self>,
        dir: &RepoPath,
        id: &TreeId,
    ) -> BackendResult<Arc<backend::Tree>> {
        let key = (dir.to_owned(), id.clone());
        self.tree_cache
            .get_or_load(&key, || {
                let store = self.clone();
                let key = key.clone();
                async move {
                    let (dir, id) = &key;
                    let data = store.backend.read_tree(dir, id).await?;
                    Ok(Arc::new(data))
                }
            })
            .await
    }

    /// Writes a tree for the directory at `path` to the backend.
    pub async fn write_tree(
        self: &Arc<Self>,
        path: &RepoPath,
        tree: backend::Tree,
    ) -> BackendResult<Tree> {
        self.write_tree_with_base(path, tree, None).await
    }

    /// Writes a rewritten tree, allowing the backend to reuse derived base data.
    pub async fn write_tree_with_changes(
        self: &Arc<Self>,
        path: &RepoPath,
        tree: backend::Tree,
        base: &TreeId,
        changes: &[backend::TreeEntryChange],
        cache_scope: Option<&[u8]>,
    ) -> BackendResult<Tree> {
        let tree_id = self
            .backend
            .write_tree_with_changes(path, &tree, base, changes, cache_scope)
            .await?;
        let data = Arc::new(tree);
        self.tree_cache
            .insert((path.to_owned(), tree_id.clone()), data.clone());
        Ok(Tree::new(self.clone(), path.to_owned(), tree_id, data))
    }

    /// Writes a rewritten tree, allowing the backend to reuse derived base data.
    pub async fn write_tree_with_base(
        self: &Arc<Self>,
        path: &RepoPath,
        tree: backend::Tree,
        base: Option<&TreeId>,
    ) -> BackendResult<Tree> {
        let tree_id = self.backend.write_tree_with_base(path, &tree, base).await?;
        let data = Arc::new(tree);
        self.tree_cache
            .insert((path.to_owned(), tree_id.clone()), data.clone());

        Ok(Tree::new(self.clone(), path.to_owned(), tree_id, data))
    }

    /// Returns a reader for the contents of a file.
    pub async fn read_file(
        &self,
        path: &RepoPath,
        id: &FileId,
    ) -> BackendResult<Pin<Box<dyn AsyncRead + Send>>> {
        self.backend.read_file(path, id).await
    }

    /// Writes the contents of a file to the backend.
    pub async fn write_file(
        &self,
        path: &RepoPath,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> BackendResult<FileId> {
        self.backend.write_file(path, contents).await
    }

    /// Reads the target of a symlink.
    pub async fn read_symlink(&self, path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        self.backend.read_symlink(path, id).await
    }

    /// Writes a symlink with the given target to the backend.
    pub async fn write_symlink(&self, path: &RepoPath, contents: &str) -> BackendResult<SymlinkId> {
        self.backend.write_symlink(path, contents).await
    }

    /// Clear cached objects. Mainly intended for testing.
    pub fn clear_caches(&self) {
        if let Some(state) = self.commit_cache_expansion.get() {
            state.lock().unwrap().observations.clear();
        }
        self.commit_cache.clear();
        self.tree_cache.clear();
        *self.checkout_diff.lock().unwrap() = None;
        if let Some(cache) = self.tree_merge_cache.get() {
            cache.clear();
        }
    }
}
