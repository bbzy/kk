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

#![expect(missing_docs)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fmt::Debug;
use std::fmt::Error;
use std::fmt::Formatter;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Command;
use std::process::ExitStatus;
use std::str::Utf8Error;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::time::SystemTime;

use async_trait::async_trait;
use futures::AsyncRead;
use futures::AsyncReadExt as _;
use futures::StreamExt as _;
use futures::io::Cursor;
use futures::stream::BoxStream;
use gix::bstr::BString;
use gix::objs::CommitRefIter;
use gix::objs::Write as _;
use gix::objs::WriteTo as _;
use gix::objs::commit::signature_field_name;
use itertools::Itertools as _;
use jj_core::backend::Backend;
use jj_core::backend::BackendError;
use jj_core::backend::BackendInitError;
use jj_core::backend::BackendLoadError;
use jj_core::backend::BackendResult;
use jj_core::backend::ChangeId;
use jj_core::backend::Commit;
use jj_core::backend::CommitId;
use jj_core::backend::CopyHistory;
use jj_core::backend::CopyId;
use jj_core::backend::CopyRecord;
use jj_core::backend::FileId;
use jj_core::backend::MillisSinceEpoch;
use jj_core::backend::RelatedCopy;
use jj_core::backend::SecureSig;
use jj_core::backend::Signature;
use jj_core::backend::SigningFn;
use jj_core::backend::SymlinkId;
use jj_core::backend::Timestamp;
use jj_core::backend::Tree;
use jj_core::backend::TreeEntryReader;
use jj_core::backend::TreeId;
use jj_core::backend::TreeValue;
use jj_core::backend::make_root_commit;
use jj_core::index::Index;
use jj_core::merge::Merge;
use jj_core::merge::MergeBuilder;
use jj_core::object_id::ObjectId;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_core::repo_path::RepoPathComponent;
use jj_core::repo_path::RepoPathComponentBuf;
use jj_local_util::file_util;
use jj_local_util::file_util::BadPathEncoding;
use jj_local_util::file_util::IoResultExt as _;
use jj_local_util::file_util::PathError;
use jj_local_util::lock::FileLock;
use jj_local_util::metadata::MetadataScope;
use jj_local_util::stacked_table::MutableTable;
use jj_local_util::stacked_table::ReadonlyTable;
use jj_local_util::stacked_table::TableSegment as _;
use jj_local_util::stacked_table::TableStore;
use jj_local_util::stacked_table::TableStoreError;
use once_cell::sync::OnceCell as OnceLock;
use prost::Message as _;
use smallvec::SmallVec;
use thiserror::Error;

const CHANGE_ID_LENGTH: usize = 16;
/// Ref namespace used only for preventing GC.
const NO_GC_REF_NAMESPACE: &str = "refs/jj/keep/";

pub const KK_CONFLICT_README_FILE_NAME: &str = "KK-CONFLICT-README";

pub const KK_TREES_COMMIT_HEADER: &str = "jj:trees";
pub const KK_CONFLICT_LABELS_COMMIT_HEADER: &str = "jj:conflict-labels";
pub const CHANGE_ID_COMMIT_HEADER: &str = "change-id";

/// Settings needed by the Git backend.
#[derive(Clone, Debug)]
pub struct GitBackendSettings {
    /// Path to the `git` executable, used for operations that aren't
    /// implemented with `gix`.
    pub git_executable: PathBuf,
    /// Whether to record the change ID in a `change-id` commit header.
    pub write_change_id_header: bool,
    /// Name to use as author/committer when writing Git reflogs.
    pub user_name: String,
    /// Email to use as author/committer when writing Git reflogs.
    pub user_email: String,
}

#[derive(Debug, Error)]
pub enum GitBackendInitError {
    #[error("Failed to initialize history layout")]
    HistoryLayout(#[source] jj_local_util::metadata::MetadataError),
    #[error("Failed to initialize git repository")]
    InitRepository(#[source] gix::Error),
    #[error(transparent)]
    Path(PathError),
}

impl From<Box<GitBackendInitError>> for BackendInitError {
    fn from(err: Box<GitBackendInitError>) -> Self {
        Self(err)
    }
}

#[derive(Debug, Error)]
pub enum GitBackendLoadError {
    #[error(
        "kk only supports internal bare Git repositories; colocated and external Git backing are \
         unsupported"
    )]
    UnsupportedLayout,
    #[error("Failed to open git repository")]
    OpenRepository(#[source] gix::Error),
    #[error("Failed to decode git repository path")]
    DecodeRepositoryPath(#[source] BadPathEncoding),
    #[error(transparent)]
    Path(PathError),
}

impl From<Box<GitBackendLoadError>> for BackendLoadError {
    fn from(err: Box<GitBackendLoadError>) -> Self {
        Self(err)
    }
}

/// `GitBackend`-specific error that may occur after the backend is loaded.
#[derive(Debug, Error)]
pub enum GitBackendError {
    #[error("Failed to read non-git metadata")]
    ReadMetadata(#[source] TableStoreError),
    #[error("Failed to write non-git metadata")]
    WriteMetadata(#[source] TableStoreError),
}

impl From<GitBackendError> for BackendError {
    fn from(err: GitBackendError) -> Self {
        Self::Other(err.into())
    }
}

#[derive(Debug, Error)]
pub enum GitGcError {
    #[error("Failed to run git gc command")]
    GcCommand(#[source] std::io::Error),
    #[error("git gc command exited with an error: {0}")]
    GcCommandErrorStatus(ExitStatus),
}

pub struct GitBackend {
    // While gix::Repository can be created from gix::ThreadSafeRepository, it's
    // cheaper to cache the thread-local instance behind a mutex than creating
    // one for each backend method call. Our GitBackend is most likely to be
    // used in a single-threaded context.
    base_repo: gix::ThreadSafeRepository,
    repo: Mutex<gix::Repository>,
    snapshot_packs: crate::snapshot_pack::State,
    // Accessed only while holding repo, including on cancellation.
    rewrite: Mutex<Option<RewriteObjects>>,
    root_commit_id: CommitId,
    root_change_id: ChangeId,
    empty_tree_id: TreeId,
    shallow_root_ids: OnceLock<Vec<CommitId>>,
    history_state: OnceLock<crate::history::ShallowState>,
    extra_metadata_store: TableStore,
    owner_metadata: Option<MetadataScope>,
    prefetched_extra_metadata:
        OnceLock<Mutex<Option<Arc<jj_local_util::metadata::ObjectProjection>>>>,
    pub(crate) owner_lfs_cache: Option<Arc<jj_core::lfs_cache::LfsCache>>,
    cached_extra_metadata: Mutex<Option<Arc<ReadonlyTable>>>,
    pub(crate) lfs_state: once_cell::sync::OnceCell<Mutex<crate::lfs_state::State>>,
    git_executable: PathBuf,
    write_change_id_header: bool,
}

#[derive(Default)]
struct RewriteObjects {
    heads: HashSet<CommitId>,
    bytes: u64,
}

/// Scoped object memory for one large, command-private rewrite. The caller
/// must finish before publishing metadata or invoking an external Git reader.
#[must_use]
pub struct RewritePack<'a> {
    backend: &'a GitBackend,
    active: bool,
}

impl RewritePack<'_> {
    /// Install protected packs before making any of their roots visible.
    pub fn finish(mut self) -> BackendResult<()> {
        let mut repo = self.backend.lock_git_repo();
        let pending = self.backend.rewrite.lock().unwrap().take().unwrap();
        self.active = false;
        let objects = repo.objects.take_object_memory().unwrap();
        self.backend.publish_rewrite_objects(objects)?;
        if !pending.heads.is_empty() {
            repo.edit_references(pending.heads.iter().map(to_no_gc_ref_update))
                .map_err(|err| BackendError::Other(Box::new(err)))?;
        }
        Ok(())
    }
}

impl Drop for RewritePack<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut repo = self.backend.lock_git_repo();
        if self.backend.rewrite.lock().unwrap().take().is_some() {
            // Discard only uncommitted objects. Already published segments
            // remain protected until the command's backend is dropped.
            repo.objects.take_object_memory();
        }
    }
}

struct WorkerBlobReader {
    backend: usize,
    repo: gix::Repository,
}

thread_local! {
    static WORKER_BLOB_READER: RefCell<Option<WorkerBlobReader>> = const { RefCell::new(None) };
}

impl GitBackend {
    /// Namespace for tree-only patch data, separate from commit references.
    pub const PATCH_REF_NAMESPACE: &str = "refs/jj/patch/";

    /// Reads the metadata of a saved patch baseline.
    pub fn read_patch_baseline(&self, id: &CommitId) -> BackendResult<Option<Vec<u8>>> {
        let git = self.lock_git_repo();
        let name = format!("{}{id}", Self::PATCH_REF_NAMESPACE);
        let Some(reference) = git.try_find_reference(name.as_str()).map_err(patch_error)? else {
            return Ok(None);
        };
        let target = reference
            .try_id()
            .ok_or_else(|| patch_error("Symbolic patch reference"))?;
        let tree = git.find_tree(target).map_err(patch_error)?;
        let entry = tree
            .lookup_entry([b"metadata".as_slice()])
            .map_err(patch_error)?
            .ok_or_else(|| patch_error("Missing patch baseline metadata"))?;
        let blob = git.find_blob(entry.id()).map_err(patch_error)?;
        Ok(Some(blob.data.clone()))
    }

    /// Keeps deduplicated patch tree objects alive without keeping any parent commits.
    pub fn save_patch_baseline(
        &self,
        id: &CommitId,
        metadata: &[u8],
        roots: impl IntoIterator<Item = TreeId>,
    ) -> BackendResult<()> {
        if let Some(previous) = self.read_patch_baseline(id)? {
            if previous != metadata {
                return Err(patch_error(format!("Patch baseline differs for {id}")));
            }
            return Ok(());
        }

        let git = self.lock_git_repo();
        let roots = roots
            .into_iter()
            .map(|id| validate_git_object_id(&git, &id))
            .collect::<BackendResult<std::collections::BTreeSet<_>>>()?;
        for root in &roots {
            git.find_tree(*root).map_err(patch_error)?;
        }
        let metadata = git.write_blob(metadata).map_err(patch_error)?.detach();
        let mut entries = roots
            .into_iter()
            .filter(|id| *id != gix::ObjectId::empty_tree(git.object_hash()))
            .map(|oid| gix::objs::tree::Entry {
                mode: gix::object::tree::EntryKind::Tree.into(),
                filename: oid.to_string().into(),
                oid,
            })
            .collect_vec();
        entries.push(gix::objs::tree::Entry {
            mode: gix::object::tree::EntryKind::Blob.into(),
            filename: "metadata".into(),
            oid: metadata,
        });
        entries.sort_unstable();
        let target = git
            .write_object(gix::objs::Tree { entries })
            .map_err(patch_error)?;
        let new = gix::refs::Target::Object(target.detach());
        let name = format!("{}{id}", Self::PATCH_REF_NAMESPACE);
        git.edit_references([gix::refs::transaction::RefEdit {
            change: gix::refs::transaction::Change::Update {
                log: gix::refs::transaction::LogChange::default(),
                expected: gix::refs::transaction::PreviousValue::ExistingMustMatch(new.clone()),
                new,
            },
            name: name.try_into().map_err(patch_error)?,
            deref: false,
        }])
        .map_err(patch_error)?;
        Ok(())
    }

    /// Detects copy records using the original trees even if a parent was pruned.
    pub fn patch_copy_records(
        &self,
        paths: Option<&[RepoPathBuf]>,
        root_id: &CommitId,
        head_id: &CommitId,
        root_tree_id: &TreeId,
        head_tree_id: &TreeId,
    ) -> BackendResult<BoxStream<'_, BackendResult<CopyRecord>>> {
        // Validate input roots even on a hit. Never wait for a computation while
        // holding the repository lock: its owner may need the same repository.
        let object_hash = {
            let repo = self.lock_git_repo();
            Self::read_tree_object(&repo, root_tree_id)?;
            Self::read_tree_object(&repo, head_tree_id)?;
            repo.object_hash()
        };
        let cache =
            crate::copy_records::CopyRecordCache::new(self.repo_path().to_owned(), object_hash);
        let records = cache.get_or_compute(root_tree_id, head_tree_id, || {
            let repo = self.lock_git_repo();
            let root_tree = Self::read_tree_object(&repo, root_tree_id)?;
            let head_tree = Self::read_tree_object(&repo, head_tree_id)?;
            self.detect_copy_records(&root_tree, &head_tree)
        })?;
        let records = records
            .into_iter()
            .filter_map(|record| record.bind(paths, root_id, head_id).transpose())
            .collect_vec();
        Ok(futures::stream::iter(records).boxed())
    }

    fn remove_patch_baselines(
        &self,
        remove: impl Fn(&gix::Repository, &CommitId) -> BackendResult<bool>,
    ) -> BackendResult<()> {
        let git = self.lock_git_repo();
        let refs = git.references().map_err(patch_error)?;
        let mut edits = Vec::new();
        for reference in refs
            .prefixed(Self::PATCH_REF_NAMESPACE)
            .map_err(patch_error)?
        {
            let reference = reference.map_err(patch_error)?.detach();
            let name = &reference.name.as_bstr()[Self::PATCH_REF_NAMESPACE.len()..];
            let id = CommitId::try_from_hex(std::str::from_utf8(name).map_err(patch_error)?)
                .filter(|id| id.as_bytes().len() == git.object_hash().len_in_bytes())
                .ok_or_else(|| patch_error("Invalid patch reference name"))?;
            if remove(&git, &id)? {
                edits.push(to_ref_deletion(reference));
            }
        }
        git.edit_references(edits).map_err(patch_error)?;
        Ok(())
    }

    /// Verifies every retained snapshot before destructive shallow collection.
    pub fn validate_snapshots(
        &self,
        retained: &std::collections::BTreeSet<CommitId>,
    ) -> BackendResult<()> {
        self.validate_snapshots_cancellable(retained, || Ok(()))
    }

    /// Verifies retained snapshots with cancellation checks during object traversal.
    pub fn validate_snapshots_cancellable(
        &self,
        retained: &std::collections::BTreeSet<CommitId>,
        check: impl Fn() -> BackendResult<()>,
    ) -> BackendResult<()> {
        let git = self.git_repo();
        let mut roots = Vec::new();
        for id in retained {
            check()?;
            let commit = git
                .find_commit(validate_git_object_id(&git, id)?)
                .map_err(|err| to_read_object_err(err, id))?;
            roots.push(
                commit
                    .tree_id()
                    .map_err(|err| to_read_object_err(err, id))?
                    .detach(),
            );
            roots.extend(self.snapshot_tree_ids(&git, id)?);
        }
        tree_objects_with_progress(&git, roots, &mut |_| check())?;
        Ok(())
    }

    /// Includes legacy conflict trees recorded only in the extras table.
    pub fn snapshot_tree_ids(
        &self,
        git: &gix::Repository,
        id: &CommitId,
    ) -> BackendResult<Vec<gix::ObjectId>> {
        self.snapshot_metadata(git, id)?
            .root_tree
            .iter()
            .map(|tree| validate_git_object_id(git, tree))
            .collect()
    }

    /// Reads snapshot metadata, including legacy tree overrides, without importing ancestry.
    pub fn snapshot_metadata(&self, git: &gix::Repository, id: &CommitId) -> BackendResult<Commit> {
        let mut metadata = read_bundle_commit(git, id)?;
        if let Some(bytes) = self.extra_metadata(id.as_bytes())? {
            deserialize_extras(&mut metadata, &bytes);
        }
        Ok(metadata)
    }

    /// Expires references to discarded history and verifies physical collection.
    /// The caller must hold the exclusive repository maintenance lock.
    pub async fn gc_after_shallow(
        &self,
        index: &dyn Index,
        discarded: &std::collections::BTreeSet<CommitId>,
    ) -> BackendResult<()> {
        let heads = index
            .all_heads_for_gc()
            .map_err(|err| BackendError::Other(err.into()))?
            .collect_vec();
        self.gc_snapshots_after_shallow(&heads, discarded).await
    }

    /// Collects a native module without requiring an independent KK index.
    /// The caller must checkpoint history state and hold its owner's maintenance lock.
    pub async fn gc_snapshots_after_shallow(
        &self,
        retained: &[CommitId],
        discarded: &std::collections::BTreeSet<CommitId>,
    ) -> BackendResult<()> {
        self.remove_patch_baselines(|_, id| Ok(discarded.contains(id)))?;
        self.gc(retained, SystemTime::now()).await?;
        let repo =
            gix::open(self.git_repo_path()).map_err(|err| BackendError::Other(err.into()))?;
        for id in discarded {
            if repo
                .find_commit(gix::ObjectId::from_bytes_or_panic(id.as_bytes()))
                .is_ok()
            {
                return Err(BackendError::Other(
                    format!(
                        "Discarded commit {} is still retained by Git; remove its external \
                         retention and rerun kk shallow",
                        id.hex()
                    )
                    .into(),
                ));
            }
        }
        Ok(())
    }

    pub const NAME: &str = "git";
    /// Root-owned KK metadata with an internal bare Git object store.
    pub const MANAGED_NAME: &str = "git_owner_v1";

    fn new(
        base_repo: gix::ThreadSafeRepository,
        extra_metadata_store: TableStore,
        settings: &GitBackendSettings,
    ) -> Self {
        let mut repo = base_repo.to_thread_local();
        crate::tree_cache::configure(&mut repo);
        crate::pack_cache::configure(&mut repo);
        let root_commit_id = CommitId::from_bytes(repo.object_hash().null_ref().as_bytes());
        let root_change_id = ChangeId::from_bytes(&[0; CHANGE_ID_LENGTH]);
        let empty_tree_id =
            TreeId::from_bytes(gix::ObjectId::empty_tree(repo.object_hash()).as_bytes());
        Self {
            base_repo,
            repo: Mutex::new(repo),
            snapshot_packs: crate::snapshot_pack::State::default(),
            rewrite: Mutex::new(None),
            root_commit_id,
            root_change_id,
            empty_tree_id,
            shallow_root_ids: OnceLock::new(),
            history_state: OnceLock::new(),
            extra_metadata_store,
            owner_metadata: None,
            prefetched_extra_metadata: OnceLock::new(),
            owner_lfs_cache: None,
            cached_extra_metadata: Mutex::new(None),
            lfs_state: once_cell::sync::OnceCell::new(),
            git_executable: settings.git_executable.clone(),
            write_change_id_header: settings.write_change_id_header,
        }
    }

    pub fn init_internal(
        settings: &GitBackendSettings,
        store_path: &Path,
        object_hash: gix::hash::Kind,
    ) -> Result<Self, Box<GitBackendInitError>> {
        let git_repo_path = Path::new("git");
        let git_repo = gix::ThreadSafeRepository::init_opts(
            store_path.join(git_repo_path),
            gix::create::Kind::Bare,
            gix::create::Options {
                object_hash: Some(object_hash),
                ..Default::default()
            },
            gix_open_opts_from_settings(settings),
        )
        .map_err(GitBackendInitError::InitRepository)?;
        Self::init_with_repo(store_path, git_repo, settings)
    }

    pub fn init_with_repo(
        store_path: &Path,
        repo: gix::ThreadSafeRepository,
        settings: &GitBackendSettings,
    ) -> Result<Self, Box<GitBackendInitError>> {
        let extra_path = store_path.join("extra");
        fs::create_dir(&extra_path)
            .context(&extra_path)
            .map_err(GitBackendInitError::Path)?;
        let target_path = store_path.join("git_target");
        fs::write(&target_path, b"git")
            .context(&target_path)
            .map_err(GitBackendInitError::Path)?;
        let extra_metadata_store = TableStore::init(
            extra_path,
            repo.to_thread_local().object_hash().len_in_bytes(),
        );
        Ok(Self::new(repo, extra_metadata_store, settings))
    }

    pub fn load(
        settings: &GitBackendSettings,
        store_path: &Path,
    ) -> Result<Self, Box<GitBackendLoadError>> {
        let git_repo_path = {
            let target_path = store_path.join("git_target");
            let git_repo_path_bytes = fs::read(&target_path)
                .context(&target_path)
                .map_err(GitBackendLoadError::Path)?;
            let git_repo_path = file_util::path_from_bytes(&git_repo_path_bytes)
                .map_err(GitBackendLoadError::DecodeRepositoryPath)?;
            let git_repo_path = store_path.join(git_repo_path);
            fs::canonicalize(&git_repo_path)
                .context(&git_repo_path)
                .map_err(GitBackendLoadError::Path)?
        };
        let canonical_store_path = fs::canonicalize(store_path)
            .context(store_path)
            .map_err(GitBackendLoadError::Path)?;
        if git_repo_path != canonical_store_path.join("git") {
            return Err(Box::new(GitBackendLoadError::UnsupportedLayout));
        }

        let repo = gix::ThreadSafeRepository::open_opts(
            &git_repo_path,
            gix_open_opts_from_settings(settings),
        )
        .map_err(GitBackendLoadError::OpenRepository)?;
        if !repo.to_thread_local().is_bare() {
            return Err(Box::new(GitBackendLoadError::UnsupportedLayout));
        }

        let extra_metadata_store = TableStore::load(
            store_path.join("extra"),
            repo.to_thread_local().object_hash().len_in_bytes(),
        );
        Ok(Self::new(repo, extra_metadata_store, settings))
    }

    /// Loads Git objects while resolving extra metadata through the owner session.
    pub fn load_managed(
        settings: &GitBackendSettings,
        store_path: &Path,
        scope: MetadataScope,
    ) -> Result<Self, Box<GitBackendLoadError>> {
        let mut backend = Self::load(settings, store_path)?;
        backend.owner_metadata = Some(scope);
        Ok(backend)
    }

    /// Checks that a module consumer shares this backend's publication owner.
    pub fn is_managed_by(&self, scope: &MetadataScope) -> bool {
        self.owner_metadata.as_ref().is_some_and(|owner| {
            owner.module_id() == scope.module_id() && owner.shares_owner_with(scope)
        })
    }

    /// Shares only the disposable cache connection, preserving FULL owner writes.
    pub fn use_owner_lfs_cache(
        &mut self,
        cache: &jj_core::lfs_cache::LfsCache,
    ) -> std::io::Result<()> {
        let scope = self.owner_metadata.as_ref().ok_or_else(|| {
            std::io::Error::other("A shared LFS cache requires an owner-managed backend")
        })?;
        let repository = self
            .git_repo_path()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .to_owned();
        let cache = cache.for_module(
            repository,
            &scope.database_path().map_err(std::io::Error::other)?,
            &jj_core::hex_util::encode_hex(&scope.module_id()),
        )?;
        if self.lfs_state.get().is_some() {
            return Err(std::io::Error::other("LFS cache is already in use"));
        }
        self.owner_lfs_cache = Some(Arc::new(cache));
        Ok(())
    }

    /// Creates only a Git object store; KK metadata is owned by the supplied session.
    pub fn init_managed(
        settings: &GitBackendSettings,
        store_path: &Path,
        object_hash: gix::hash::Kind,
        scope: MetadataScope,
    ) -> Result<Self, Box<GitBackendInitError>> {
        let repo = gix::ThreadSafeRepository::init_opts(
            store_path.join("git"),
            gix::create::Kind::Bare,
            gix::create::Options {
                object_hash: Some(object_hash),
                ..Default::default()
            },
            gix_open_opts_from_settings(settings),
        )
        .map_err(GitBackendInitError::InitRepository)?;
        let target_path = store_path.join("git_target");
        fs::write(&target_path, b"git")
            .context(&target_path)
            .map_err(GitBackendInitError::Path)?;
        // This legacy handle is never used in managed mode and creates no files.
        let table = TableStore::load(store_path.join("extra"), object_hash.len_in_bytes());
        if scope.module_id() == jj_local_util::metadata::ROOT {
            scope
                .set_record(
                    "history",
                    b"layout",
                    Some(crate::history::HISTORY_FORMAT.to_vec()),
                )
                .map_err(GitBackendInitError::HistoryLayout)?;
        }
        let mut backend = Self::new(repo, table, settings);
        backend.owner_metadata = Some(scope);
        Ok(backend)
    }

    fn lock_git_repo(&self) -> MutexGuard<'_, gix::Repository> {
        self.repo.lock().unwrap()
    }

    /// Stage the CLI's rewrite on the same handle as tree and commit reads.
    /// Do not share this backend with independent writers during the scope.
    pub fn start_rewrite_pack(&self) -> BackendResult<RewritePack<'_>> {
        let mut repo = self.lock_git_repo();
        let mut rewrite = self.rewrite.lock().unwrap();
        if rewrite.is_some() {
            return Err(BackendError::Other(
                "A rewrite pack is already active".into(),
            ));
        }
        repo.objects.enable_object_memory();
        *rewrite = Some(RewriteObjects::default());
        Ok(RewritePack {
            backend: self,
            active: true,
        })
    }

    fn publish_rewrite_objects(&self, objects: gix::odb::memory::Storage) -> BackendResult<()> {
        let mut entries = objects
            .iter()
            .map(|(&id, (kind, data))| (id, *kind, data.as_slice()))
            .collect_vec();
        entries.sort_unstable_by_key(|entry| entry.0);
        crate::snapshot_pack::publish(self, &self.snapshot_packs, entries.into_iter()).map_err(
            |err| BackendError::WriteObject {
                object_type: "pack",
                source: err.into(),
            },
        )
    }

    fn checkpoint_rewrite(
        &self,
        repo: &gix::Repository,
        pending: &mut RewriteObjects,
        bytes: u64,
    ) -> BackendResult<()> {
        pending.bytes = pending.bytes.saturating_add(bytes);
        if pending.bytes >= 16 * 1024 * 1024 || repo.objects.num_objects_in_memory() >= 4096 {
            self.publish_rewrite_objects(repo.objects.reset_object_memory().unwrap())?;
            pending.bytes = 0;
        }
        Ok(())
    }

    /// Returns a new thread-local handle for the underlying Git repository.
    ///
    pub fn git_repo(&self) -> gix::Repository {
        self.base_repo.to_thread_local()
    }

    /// Reuses one blob reader for the duration of an existing checkout worker.
    /// Other backends and operations continue to use their ordinary handles.
    pub fn with_checkout_blob_reader<T>(&self, checkout: impl FnOnce() -> T) -> T {
        struct RestoreReader(Option<WorkerBlobReader>);

        impl Drop for RestoreReader {
            fn drop(&mut self) {
                WORKER_BLOB_READER.replace(self.0.take());
            }
        }

        let mut repo = self.git_repo();
        // The main handle's object cache only stores trees. These readers only
        // read blobs, so don't inherit a general-purpose cache from Git config.
        repo.objects.unset_object_cache();
        crate::pack_cache::configure(&mut repo);
        let previous = WORKER_BLOB_READER.replace(Some(WorkerBlobReader {
            backend: std::ptr::from_ref(self).addr(),
            repo,
        }));
        let _restore = RestoreReader(previous);
        checkout()
    }

    /// Path to the `.git` directory or the repository itself if it's bare.
    pub fn git_repo_path(&self) -> &Path {
        self.base_repo.path()
    }

    /// Returns a file blob's uncompressed size without reading its contents.
    pub fn file_size(&self, id: &FileId) -> BackendResult<u64> {
        let repo = self.lock_git_repo();
        let oid = validate_git_object_id(&repo, id)?;
        let header = repo
            .try_find_header(oid)
            .map_err(|err| to_read_object_err(err, id))?
            .ok_or_else(|| not_found_err(id))?;
        if header.kind() != gix::objs::Kind::Blob {
            return Err(to_read_object_err(
                std::io::Error::new(std::io::ErrorKind::InvalidData, "Expected a file blob"),
                id,
            ));
        }

        Ok(header.size())
    }

    /// Records validated bundle metadata without walking ancestors or importing refs.
    pub fn import_bundle_metadata(&self, commits: &[(CommitId, Commit)]) -> BackendResult<()> {
        self.import_bundle_metadata_cancellable(commits, || Ok(()))
    }

    /// Checks cancellation before and during metadata preparation and before retaining refs.
    pub fn import_bundle_metadata_cancellable(
        &self,
        commits: &[(CommitId, Commit)],
        check: impl Fn() -> BackendResult<()>,
    ) -> BackendResult<()> {
        self.import_bundle_metadata_inner(commits, true, check)
    }

    /// Stages owner metadata before a durable import checkpoint, without live refs.
    pub fn stage_bundle_metadata(&self, commits: &[(CommitId, Commit)]) -> BackendResult<()> {
        if self.owner_metadata.is_none() {
            return Err(BackendError::Other(
                "Staged bundle metadata requires an owner".into(),
            ));
        }
        self.import_bundle_metadata_inner(commits, false, || Ok(()))
    }

    /// Retains journaled snapshots after installing their native shallow boundaries.
    pub fn retain_bundle_commits(&self, commits: &[CommitId]) -> BackendResult<()> {
        self.lock_git_repo()
            .edit_references(commits.iter().map(to_no_gc_ref_update))
            .map_err(|err| BackendError::Other(err.into()))?;
        Ok(())
    }

    fn import_bundle_metadata_inner(
        &self,
        commits: &[(CommitId, Commit)],
        retain: bool,
        check: impl Fn() -> BackendResult<()>,
    ) -> BackendResult<()> {
        let git_repo = self.lock_git_repo();
        let mut mut_table = self.extra_metadata_mutation()?;
        for (id, commit) in commits {
            check()?;
            if let Some(bytes) = mut_table.get(id.as_bytes())? {
                let mut existing = read_bundle_commit(&git_repo, id)?;
                deserialize_extras(&mut existing, &bytes);
                if existing.change_id != commit.change_id || existing.root_tree != commit.root_tree
                {
                    return Err(BackendError::Other(
                        format!("Bundle metadata differs from existing commit {}", id.hex()).into(),
                    ));
                }
                continue;
            }
            let mut proto = crate::protos::git_store::Commit {
                change_id: commit.change_id.to_bytes(),
                uses_tree_conflict_format: true,
                ..Default::default()
            };
            // Older conflicted commits keep their trees only in the extras table.
            if !commit.root_tree.is_resolved() {
                proto.root_tree = commit.root_tree.iter().map(ObjectId::to_bytes).collect();
            }
            mut_table.insert(id.to_bytes(), proto.encode_to_vec())?;
        }
        check()?;
        if retain {
            git_repo
                .edit_references(commits.iter().map(|(id, _)| to_no_gc_ref_update(id)))
                .map_err(|err| BackendError::Other(err.into()))?;
        }
        mut_table.finish(self)
    }

    pub fn shallow_boundary_ids(&self) -> BackendResult<Vec<CommitId>> {
        let repo = self.lock_git_repo();
        Ok(self.shallow_root_ids(&repo)?.to_vec())
    }

    /// True only for full cuts introduced by native Git.
    pub fn is_native_shallow_root(&self, id: &CommitId) -> BackendResult<bool> {
        if let Some(graph) = self.history_graph()?
            && graph.missing.contains_key(&id.hex())
        {
            return Ok(graph.native.contains(&id.hex())
                && self
                    .raw_parent_ids(id)?
                    .iter()
                    .all(|p| graph.missing[&id.hex()].contains(&p.hex())));
        }
        let git = self.lock_git_repo();
        Ok(self.shallow_root_ids(&git)?.binary_search(id).is_ok())
    }

    /// Returns this store's consistent view of independently missing edges.
    pub fn history_state(&self) -> BackendResult<&crate::history::ShallowState> {
        self.history_state
            .get_or_try_init(|| self.load_history_state())
    }

    /// Returns the parent projection without constructing maintenance-only IDs.
    pub fn history_graph(&self) -> BackendResult<Option<&crate::history::HistoryGraph>> {
        Ok(self.history_state()?.graph.as_ref())
    }

    /// Prepares history completeness in the owner transaction, retaining the
    /// native Git shallow file as a separate Git compatibility projection.
    pub fn save_history_state(&self, state: &crate::history::ShallowState) -> BackendResult<()> {
        if let Some(scope) = &self.owner_metadata {
            if let Some(graph) = &state.graph {
                graph
                    .validate()
                    .map_err(|err| BackendError::Other(err.into()))?;
                scope
                    .set_record("history", b"required", Some(Vec::new()))
                    .map_err(|err| BackendError::Other(err.into()))?;
            }
            let bytes = serde_json::to_vec(state).map_err(|err| BackendError::Other(err.into()))?;
            scope
                .set_record("history", b"state", Some(bytes))
                .map_err(|err| BackendError::Other(err.into()))
        } else {
            let repository = self.git_repo_path().parent().unwrap().parent().unwrap();
            state
                .save(repository)
                .map_err(|err| BackendError::Other(err.into()))
        }
    }

    fn load_history_state(&self) -> BackendResult<crate::history::ShallowState> {
        if let Some(scope) = &self.owner_metadata {
            let source = scope
                .record("history", b"state")
                .map_err(|err| BackendError::Other(err.into()))?;
            if source.is_none()
                && scope
                    .record("history", b"required")
                    .map_err(|err| BackendError::Other(err.into()))?
                    .is_some()
            {
                return Err(BackendError::Other(
                    "Partial history state is missing".into(),
                ));
            }
            return source
                .map(|bytes| {
                    serde_json::from_slice(&bytes).map_err(|err| BackendError::Other(err.into()))
                })
                .transpose()
                .map(Option::unwrap_or_default);
        }
        self.load_legacy_history_state()
    }

    fn load_legacy_history_state(&self) -> BackendResult<crate::history::ShallowState> {
        let path = self.git_repo_path().parent().unwrap().parent().unwrap();
        let state = crate::history::ShallowState::load(path)
            .map_err(|err| BackendError::Other(err.into()))?;
        if state.graph.is_none()
            && fs::read(path.join("store/type")).ok().as_deref()
                == Some(crate::history::HistoryGraph::STORE_TYPE.as_bytes())
            && !path.join("shallow-journal").exists()
            && !path.join("bundle-import-journal").exists()
        {
            return Err(BackendError::Other(
                "Partial history state is missing".into(),
            ));
        }
        Ok(state)
    }

    /// Original Git parents, unaffected by the local graph projection.
    pub fn raw_parent_ids(&self, id: &CommitId) -> BackendResult<Vec<CommitId>> {
        if id == &self.root_commit_id {
            return Ok(Vec::new());
        }
        let git = self.lock_git_repo();
        let raw = git
            .find_commit(validate_git_object_id(&git, id)?)
            .map_err(|err| to_read_object_err(err, id))?;
        Ok(raw
            .parent_ids()
            .map(|id| CommitId::from_bytes(id.as_bytes()))
            .collect())
    }

    /// Missing original parents in their original order.
    pub fn missing_parent_ids(&self, id: &CommitId) -> BackendResult<Vec<CommitId>> {
        if let Some(graph) = self.history_graph()? {
            let Some(missing) = graph.missing.get(&id.hex()) else {
                return Ok(Vec::new());
            };
            let parents = self.raw_parent_ids(id)?;
            return Ok(parents
                .into_iter()
                .filter(|id| missing.contains(&id.hex()))
                .collect());
        }
        let git = self.lock_git_repo();
        Ok(if self.shallow_root_ids(&git)?.binary_search(id).is_ok() {
            drop(git);
            self.raw_parent_ids(id)?
        } else {
            Vec::new()
        })
    }

    fn project_parents(&self, id: &CommitId, commit: &mut Commit) -> BackendResult<()> {
        if let Some(graph) = self.history_graph()?
            && let Some(missing) = graph.missing.get(&id.hex())
        {
            if missing
                .iter()
                .any(|hex| !commit.parents.iter().any(|id| id.hex() == *hex))
            {
                return Err(BackendError::Other(
                    "Partial history parents differ from original commit".into(),
                ));
            }
            commit
                .parents
                .retain(|parent| !missing.contains(&parent.hex()));
        }
        Ok(())
    }

    fn shallow_root_ids(&self, git_repo: &gix::Repository) -> BackendResult<&[CommitId]> {
        // The list of shallow roots is cached by gix, but it's still expensive
        // to stat file on every read_object() call. Refreshing shallow roots is
        // also bad for consistency reasons.
        self.shallow_root_ids
            .get_or_try_init(|| {
                let maybe_oids = git_repo
                    .shallow_commits()
                    .map_err(|err| BackendError::Other(err.into()))?;
                let mut commit_ids: Vec<_> = maybe_oids.map_or(vec![], |oids| {
                    oids.iter()
                        .map(|oid| CommitId::from_bytes(oid.as_bytes()))
                        .collect()
                });
                commit_ids.sort_unstable();
                Ok(commit_ids)
            })
            .map(AsRef::as_ref)
    }

    fn extra_metadata(&self, key: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        if let Some(scope) = &self.owner_metadata {
            let prefetched = self
                .prefetched_extra_metadata
                .get()
                .and_then(|cache| cache.lock().unwrap().clone());
            return match prefetched {
                Some(projected) => projected.object(scope, key),
                None => scope.object("git-extra", key),
            }
            .map_err(|err| BackendError::Other(err.into()));
        }
        Ok(self
            .cached_extra_metadata_table()?
            .get_value(key)
            .map(<[u8]>::to_vec))
    }

    pub(crate) fn owner_metadata(&self) -> Option<&MetadataScope> {
        self.owner_metadata.as_ref()
    }

    /// Reads imported module IDs without loading native trees or independent indexes.
    pub async fn managed_commit_change_ids(&self) -> BackendResult<Vec<(CommitId, ChangeId)>> {
        let scope = self
            .owner_metadata
            .as_ref()
            .ok_or_else(|| BackendError::Other("Expected an owner-managed Git backend".into()))?;
        let entries = scope
            .objects("git-extra", b"")
            .map_err(|error| BackendError::Other(error.into()))?;
        let mut ids = Vec::with_capacity(entries.len());
        for (key, bytes) in entries {
            if key.len() != self.commit_id_length() {
                return Err(BackendError::Other("Invalid imported commit ID".into()));
            }
            let commit = CommitId::new(key);
            let extra = crate::protos::git_store::Commit::decode(bytes.as_slice())
                .map_err(|error| BackendError::Other(error.into()))?;
            let change = if extra.change_id.is_empty() {
                match self.read_commit(&commit).await {
                    Ok(commit) => commit.change_id,
                    // Legacy extras outlive unreachable native objects after GC.
                    Err(BackendError::ObjectNotFound { .. }) => continue,
                    Err(error) => return Err(error),
                }
            } else {
                if extra.change_id.len() != CHANGE_ID_LENGTH {
                    return Err(BackendError::Other("Invalid imported change ID".into()));
                }
                ChangeId::new(extra.change_id)
            };
            ids.push((commit, change));
        }
        Ok(ids)
    }

    fn extra_metadata_mutation(&self) -> BackendResult<ExtraMetadataMutation<'_>> {
        if let Some(scope) = &self.owner_metadata {
            return Ok(ExtraMetadataMutation::Managed(scope));
        }
        let (table, lock) = self.read_extra_metadata_table_locked()?;
        Ok(ExtraMetadataMutation::Legacy {
            table: table.start_mutation(),
            lock,
        })
    }

    fn cached_extra_metadata_table(&self) -> BackendResult<Arc<ReadonlyTable>> {
        let mut locked_head = self.cached_extra_metadata.lock().unwrap();
        match locked_head.as_ref() {
            Some(head) => Ok(head.clone()),
            None => {
                let table = self
                    .extra_metadata_store
                    .get_head()
                    .map_err(GitBackendError::ReadMetadata)?;
                *locked_head = Some(table.clone());
                Ok(table)
            }
        }
    }

    fn read_extra_metadata_table_locked(&self) -> BackendResult<(Arc<ReadonlyTable>, FileLock)> {
        let table = self
            .extra_metadata_store
            .get_head_locked()
            .map_err(GitBackendError::ReadMetadata)?;
        Ok(table)
    }

    /// Stages legacy commit extras and history completeness in an owner's scope.
    ///
    /// The migration coordinator must open this backend under its maintenance
    /// lock, retain the returned extras lock through format publication, and
    /// discard the destination session on error. The destination is a fresh
    /// scope or an exact retry. Native Git objects and format markers are not
    /// changed. Reading the locked legacy table may consolidate its heads.
    pub fn stage_legacy_metadata(&self, scope: &MetadataScope) -> BackendResult<FileLock> {
        if self.owner_metadata.is_some() {
            return Err(BackendError::Other("Expected a legacy Git backend".into()));
        }
        let (table, lock) = self.read_extra_metadata_table_locked()?;
        let mut seen = HashSet::new();
        for segment in table.ancestor_segments() {
            for (key, value) in segment.segment_entries() {
                if seen.insert(key) {
                    // Reject malformed wire data before a managed reader can
                    // reach the legacy infallible extras decoder. Keep the raw
                    // bytes, including fields this executable does not know.
                    crate::protos::git_store::Commit::decode(value)
                        .map_err(|err| BackendError::Other(err.into()))?;
                    scope
                        .insert_object("git-extra", key, value.to_vec())
                        .map_err(|err| BackendError::Other(err.into()))?;
                }
            }
        }
        // Prior writes on this backend can leave the query cache describing an
        // older graph. Migration must read the current authority under the lock.
        if scope.module_id() == jj_local_util::metadata::ROOT {
            scope
                .set_record(
                    "history",
                    b"layout",
                    Some(crate::history::HISTORY_FORMAT.to_vec()),
                )
                .map_err(|err| BackendError::Other(err.into()))?;
        }
        let state = self.load_legacy_history_state()?;
        let bytes = serde_json::to_vec(&state).map_err(|err| BackendError::Other(err.into()))?;
        if state.graph.is_some() {
            scope
                .set_record("history", b"required", Some(Vec::new()))
                .map_err(|err| BackendError::Other(err.into()))?;
        }
        scope
            .set_record("history", b"state", Some(bytes))
            .map_err(|err| BackendError::Other(err.into()))?;
        Ok(lock)
    }

    /// Commit roots preserved for imported operation archives. These are native
    /// retention roots, not unconditional pins against explicit shallow pruning.
    pub fn legacy_history_roots(&self) -> BackendResult<std::collections::BTreeSet<CommitId>> {
        let Some(scope) = &self.owner_metadata else {
            return Ok(Default::default());
        };
        scope
            .record_keys("legacy-history-roots-v1", b"")
            .map_err(|err| BackendError::Other(err.into()))?
            .into_iter()
            .map(|key| {
                if key.len() != self.root_commit_id.as_bytes().len()
                    || key == self.root_commit_id.as_bytes()
                {
                    return Err(BackendError::Other("Invalid legacy history root".into()));
                }
                Ok(CommitId::new(key))
            })
            .collect()
    }

    /// Retains imported view roots and their predecessor metadata. The owner
    /// aborts the whole import if an active root is missing. Unavailable
    /// archive-only commits are not resurrected as GC roots.
    pub fn retain_legacy_history_roots(
        &self,
        roots: &std::collections::BTreeSet<CommitId>,
        required_roots: &std::collections::BTreeSet<CommitId>,
    ) -> BackendResult<()> {
        let scope = self.owner_metadata.as_ref().ok_or_else(|| {
            BackendError::Other("History import requires an owner backend".into())
        })?;
        let git = self.git_repo();
        let mut pending = roots
            .union(required_roots)
            .map(|id| (id.clone(), required_roots.contains(id)))
            .collect::<Vec<_>>();
        let mut seen = HashSet::new();
        while let Some((id, required)) = pending.pop() {
            if id == self.root_commit_id || seen.contains(&id) {
                continue;
            }
            let oid = validate_git_object_id(&git, &id)?;
            let present = git
                .try_find_object(oid)
                .map_err(|err| to_read_object_err(err, &id))?;
            // Rewritten commits can mention predecessors never transferred to
            // this repository. Preserve those that exist without requiring an
            // otherwise valid clone to manufacture unavailable objects.
            if present.is_none() && !required {
                continue;
            }
            let commit = self.read_commit_impl(&id)?;
            seen.insert(id.clone());
            pending.extend(
                commit
                    .predecessors
                    .into_iter()
                    .map(|id| (id.clone(), required_roots.contains(&id))),
            );
            scope
                .set_record("legacy-history-roots-v1", id.as_bytes(), Some(Vec::new()))
                .map_err(|err| BackendError::Other(err.into()))?;
        }
        Ok(())
    }

    /// Removes explicitly pruned archive roots in the same owner preparation as
    /// the new shallow graph, so later GC never attempts to retain deleted IDs.
    pub fn discard_legacy_history_roots(
        &self,
        discarded: &std::collections::BTreeSet<CommitId>,
    ) -> BackendResult<()> {
        let Some(scope) = &self.owner_metadata else {
            return Ok(());
        };
        for id in self.legacy_history_roots()?.intersection(discarded) {
            scope
                .set_record("legacy-history-roots-v1", id.as_bytes(), None)
                .map_err(|err| BackendError::Other(err.into()))?;
        }
        Ok(())
    }

    fn save_extra_metadata_table(
        &self,
        mut_table: MutableTable,
        _table_lock: &FileLock,
    ) -> BackendResult<()> {
        let table = self
            .extra_metadata_store
            .save_table(mut_table)
            .map_err(GitBackendError::WriteMetadata)?;
        // Since the parent table was the head, saved table are likely to be new head.
        // If it's not, cache will be reloaded when entry can't be found.
        *self.cached_extra_metadata.lock().unwrap() = Some(table);
        Ok(())
    }

    /// Imports the given commits and ancestors from the backing Git repo.
    ///
    /// The `head_ids` may contain commits that have already been imported, but
    /// the caller should filter them out to eliminate redundant I/O processing.
    pub fn import_head_commits<'a>(
        &self,
        head_ids: impl IntoIterator<Item = &'a CommitId>,
    ) -> BackendResult<()> {
        self.import_head_commits_inner(head_ids, None)
    }

    /// Imports Git metadata and retains a bounded set of freshly imported commits
    /// for immediate indexing. Shallow and projected histories use normal reads.
    pub fn import_head_commits_for_index<'a>(
        &self,
        head_ids: impl IntoIterator<Item = &'a CommitId>,
    ) -> BackendResult<HashMap<CommitId, Arc<Commit>>> {
        let mut commits = HashMap::new();
        self.import_head_commits_inner(head_ids, Some(&mut commits))?;
        Ok(commits)
    }

    #[tracing::instrument(name = "import_head_commits", skip_all)]
    fn import_head_commits_inner<'a>(
        &self,
        head_ids: impl IntoIterator<Item = &'a CommitId>,
        imported: Option<&mut HashMap<CommitId, Arc<Commit>>>,
    ) -> BackendResult<()> {
        let head_ids: HashSet<&CommitId> = head_ids
            .into_iter()
            .filter(|&id| *id != self.root_commit_id)
            .collect();
        if head_ids.is_empty() {
            return Ok(());
        }

        // Create no-gc ref even if known to the extras table. Concurrent GC
        // process might have deleted the no-gc ref.
        let locked_repo = self.lock_git_repo();
        locked_repo
            .edit_references(head_ids.iter().copied().map(to_no_gc_ref_update))
            .map_err(|err| BackendError::Other(Box::new(err)))?;

        // These commits are imported from Git. Make our change ids persist (otherwise
        // future write_commit() could reassign new change id.)
        tracing::debug!(
            heads_count = head_ids.len(),
            "import extra metadata entries"
        );
        let mut mut_table = self.extra_metadata_mutation()?;
        let shallow_roots = self.shallow_root_ids(&locked_repo)?;
        let graph = self.history_graph()?;
        let imported = imported.filter(|_| shallow_roots.is_empty() && graph.is_none());
        import_extra_metadata_entries_from_heads(
            &locked_repo,
            &mut mut_table,
            &head_ids,
            shallow_roots,
            graph,
            &self.root_commit_id,
            imported,
        )?;
        mut_table.finish(self)
    }

    fn read_file_sync(&self, id: &FileId) -> BackendResult<Vec<u8>> {
        let worker_result = WORKER_BLOB_READER.with_borrow(|reader| {
            reader
                .as_ref()
                .filter(|reader| reader.backend == std::ptr::from_ref(self).addr())
                .map(|reader| Self::read_blob(&reader.repo, id))
        });
        let bytes = if let Some(result) = worker_result {
            result?
        } else {
            let locked_repo = self.lock_git_repo();
            Self::read_blob(&locked_repo, id)?
        };
        crate::lfs_state::record_read_blob(self, id.as_bytes(), &bytes);
        Ok(bytes)
    }

    fn read_blob(repo: &gix::Repository, id: &FileId) -> BackendResult<Vec<u8>> {
        let git_blob_id = validate_git_object_id(repo, id)?;
        let mut blob = repo
            .try_find_object(git_blob_id)
            .map_err(|err| to_read_object_err(err, id))?
            .ok_or_else(|| not_found_err(id))?
            .try_into_blob()
            .map_err(|err| to_read_object_err(err, id))?;
        Ok(blob.take_data())
    }

    fn repo_path(&self) -> &Path {
        self.git_repo_path()
            .parent()
            .expect("internal Git repository is under store")
            .parent()
            .expect("store is under repository metadata")
    }

    fn detect_copy_records(
        &self,
        root_tree: &gix::Tree<'_>,
        head_tree: &gix::Tree<'_>,
    ) -> BackendResult<Vec<crate::copy_records::TreeCopyRecord>> {
        let mut platform = self.new_diff_platform()?;
        if let Some(records) = crate::copy_matcher::detect(root_tree, head_tree, &mut platform)
            .map_err(|err| BackendError::Other(err.into()))?
        {
            return Ok(records);
        }

        // Very large change sets use gix's per-pass iteration guard.
        Self::detect_copy_records_with_gix(root_tree, head_tree, &mut platform)
    }

    fn detect_copy_records_with_gix(
        root_tree: &gix::Tree<'_>,
        head_tree: &gix::Tree<'_>,
        platform: &mut gix::diff::blob::Platform,
    ) -> BackendResult<Vec<crate::copy_records::TreeCopyRecord>> {
        let mut records = Vec::new();
        root_tree
            .changes()
            .map_err(|err| BackendError::Other(err.into()))?
            .options(|opts| {
                opts.track_path()
                    .track_rewrites(Some(crate::copy_records::rewrites()));
            })
            .for_each_to_obtain_tree_with_cache(head_tree, platform, |change| {
                if let gix::object::tree::diff::Change::Rewrite {
                    source_location,
                    source_entry_mode,
                    source_id,
                    entry_mode,
                    location,
                    ..
                } = change
                {
                    // CopyRecord cannot represent symlink sources.
                    if source_entry_mode.is_blob() && entry_mode.is_blob() {
                        records.push(crate::copy_records::TreeCopyRecord {
                            source: source_location.to_vec(),
                            target: location.to_vec(),
                            source_file: source_id.as_bytes().to_vec(),
                        });
                    }
                }

                Ok(gix::object::tree::diff::Action::Continue(()))
            })
            .map_err(|err| BackendError::Other(err.into()))?;
        Ok(records)
    }

    fn new_diff_platform(&self) -> BackendResult<gix::diff::blob::Platform> {
        let attributes = gix::worktree::Stack::new(
            Path::new(""),
            gix::worktree::stack::State::AttributesStack(Default::default()),
            gix::worktree::glob::pattern::Case::Sensitive,
            Vec::new(),
            Vec::new(),
        );
        let filter = gix::diff::blob::Pipeline::new(
            Default::default(),
            gix::filter::plumbing::Pipeline::new(
                self.git_repo()
                    .command_context()
                    .map_err(|err| BackendError::Other(Box::new(err)))?,
                self.git_repo().object_hash(),
                Default::default(),
            ),
            Vec::new(),
            Default::default(),
        );
        Ok(gix::diff::blob::Platform::new(
            Default::default(),
            filter,
            gix::diff::blob::pipeline::Mode::ToGit,
            attributes,
        ))
    }

    fn read_tree_object<'repo>(
        repo: &'repo gix::Repository,
        tree_id: &TreeId,
    ) -> BackendResult<gix::Tree<'repo>> {
        let gix_id = validate_git_object_id(repo, tree_id)?;
        repo.try_find_object(gix_id)
            .map_err(|err| to_read_object_err(err, tree_id))?
            .ok_or_else(|| not_found_err(tree_id))?
            .try_into_tree()
            .map_err(|err| to_read_object_err(err, tree_id))
    }

    fn write_tree_data(
        &self,
        path: &RepoPath,
        contents: &Tree,
        base: Option<&TreeId>,
        changes: Option<&[jj_core::backend::TreeEntryChange]>,
        cache_scope: Option<&[u8]>,
    ) -> BackendResult<TreeId> {
        // Tree entries to be written must be sorted by Entry::filename(), which
        // is slightly different from the order of our backend::Tree.
        let entries = contents
            .entries()
            .map(|entry| {
                let filename = BString::from(entry.name().as_internal_str());
                match entry.value() {
                    TreeValue::File {
                        id,
                        executable: false,
                        copy_id: _, // TODO: Use the value
                    } => gix::objs::tree::Entry {
                        mode: gix::object::tree::EntryKind::Blob.into(),
                        filename,
                        oid: gix::ObjectId::from_bytes_or_panic(id.as_bytes()),
                    },
                    TreeValue::File {
                        id,
                        executable: true,
                        copy_id: _, // TODO: Use the value
                    } => gix::objs::tree::Entry {
                        mode: gix::object::tree::EntryKind::BlobExecutable.into(),
                        filename,
                        oid: gix::ObjectId::from_bytes_or_panic(id.as_bytes()),
                    },
                    TreeValue::Symlink(id) => gix::objs::tree::Entry {
                        mode: gix::object::tree::EntryKind::Link.into(),
                        filename,
                        oid: gix::ObjectId::from_bytes_or_panic(id.as_bytes()),
                    },
                    TreeValue::Tree(id) => gix::objs::tree::Entry {
                        mode: gix::object::tree::EntryKind::Tree.into(),
                        filename,
                        oid: gix::ObjectId::from_bytes_or_panic(id.as_bytes()),
                    },
                    TreeValue::GitSubmodule(id) => gix::objs::tree::Entry {
                        mode: gix::object::tree::EntryKind::Commit.into(),
                        filename,
                        oid: gix::ObjectId::from_bytes_or_panic(id.as_bytes()),
                    },
                }
            })
            .sorted_unstable()
            .collect();
        let locked_repo = self.lock_git_repo();
        let tree = gix::objs::Tree { entries };
        let oid = locked_repo
            .write_object(&tree)
            .map_err(|err| BackendError::WriteObject {
                object_type: "tree",
                source: Box::new(err),
            })?;
        let oid = oid.detach();
        if let Some(pending) = self.rewrite.lock().unwrap().as_mut() {
            self.checkpoint_rewrite(&locked_repo, pending, tree.size())?;
        }
        drop(locked_repo);
        crate::lfs_state::record_tree_at(self, oid, path, contents, base, changes, cache_scope);
        Ok(TreeId::from_bytes(oid.as_bytes()))
    }

    pub(crate) fn snapshot_blob_hash(&self) -> gix::hash::Kind {
        self.base_repo.objects.object_hash()
    }

    /// Collects ordinary blobs for one attempt at scanning a working copy.
    pub fn snapshot_blob_batch(&self) -> crate::snapshot_pack::Batch<'_> {
        crate::snapshot_pack::Batch::new(self, &self.snapshot_packs)
    }

    // Similar to gix's write_blob, but compute the hash outside our lock to
    // reduce contention.
    fn write_blob(
        &self,
        bytes: &[u8],
        object_type: &'static str,
    ) -> BackendResult<gix::hash::ObjectId> {
        let oid = gix::objs::compute_hash(
            self.base_repo.objects.object_hash(),
            gix::objs::Kind::Blob,
            bytes,
        )
        .map_err(|err| BackendError::WriteObject {
            object_type,
            source: err.into(),
        })?;

        self.write_blob_with_id(bytes, object_type, oid)?;
        Ok(oid)
    }

    #[tracing::instrument(skip_all, level = "trace")]
    pub(crate) fn write_blob_with_id(
        &self,
        bytes: &[u8],
        object_type: &'static str,
        oid: gix::hash::ObjectId,
    ) -> BackendResult<()> {
        let locked_repo = self.lock_git_repo();
        if !locked_repo.objects.exists_without_refresh(&oid) {
            // reuse the precomputed hash, since Gitoxide provides an API for it (otherwise
            // Gitoxide recomputes it).
            let write_oid = locked_repo
                .objects
                .write_buf_with_known_id(gix::objs::Kind::Blob, bytes, oid)
                .map_err(|err| BackendError::WriteObject {
                    object_type,
                    source: err.into(),
                })?;
            assert!(oid == write_oid);
            if let Some(pending) = self.rewrite.lock().unwrap().as_mut() {
                self.checkpoint_rewrite(&locked_repo, pending, bytes.len() as u64)?;
            }
        }
        drop(locked_repo);
        crate::lfs_state::record_blob(self, oid.as_bytes(), bytes);
        Ok(())
    }

    #[tracing::instrument(skip(self))]
    fn read_commit_impl(&self, id: &CommitId) -> BackendResult<Commit> {
        if *id == self.root_commit_id {
            return Ok(make_root_commit(
                self.root_change_id().clone(),
                self.empty_tree_id.clone(),
            ));
        }

        let mut commit = {
            let locked_repo = self.lock_git_repo();
            let git_commit_id = validate_git_object_id(&locked_repo, id)?;
            let git_object = locked_repo
                .try_find_object(git_commit_id)
                .map_err(|err| to_read_object_err(err, id))?
                .ok_or_else(|| not_found_err(id))?;
            let is_shallow = self.history_graph()?.is_none()
                && self.shallow_root_ids(&locked_repo)?.binary_search(id).is_ok();
            commit_from_git_without_root_parent(id, &git_object, is_shallow)?
        };
        self.project_parents(id, &mut commit)?;
        if commit.parents.is_empty() {
            commit.parents.push(self.root_commit_id.clone());
        }

        if let Some(extras) = self.extra_metadata(id.as_bytes())? {
            deserialize_extras(&mut commit, &extras);
        } else {
            // TODO: Remove this hack and map to ObjectNotFound error if we're sure that
            // there are no reachable ancestor commits without extras metadata. Git commits
            // imported by jj < 0.8.0 might not have extras (#924).
            // https://github.com/jj-vcs/jj/issues/2343
            tracing::info!("unimported Git commit found");
            self.import_head_commits([id])?;
            let extras = self
                .extra_metadata(id.as_bytes())?
                .ok_or_else(|| not_found_err(id))?;
            deserialize_extras(&mut commit, &extras);
        }
        Ok(commit)
    }
}

fn gix_open_opts_from_settings(settings: &GitBackendSettings) -> gix::open::Options {
    let user_name = &settings.user_name;
    let user_email = &settings.user_email;
    gix::open::Options::default()
        .config_overrides([
            "core.logAllRefUpdates=false".to_owned(),
            format!("author.name={user_name}"),
            format!("author.email={user_email}"),
            format!("committer.name={user_name}"),
            format!("committer.email={user_email}"),
        ])
        // The git_target path should point the repository, not the working directory.
        .open_path_as_is(true)
        // Gitoxide recommends this when correctness is preferred
        .strict_config(true)
}

/// Parses the `jj:conflict-labels` header value if present.
fn extract_conflict_labels_from_commit(commit: &gix::objs::CommitRef) -> Merge<String> {
    let Some(value) = commit
        .extra_headers()
        .find(KK_CONFLICT_LABELS_COMMIT_HEADER)
    else {
        return Merge::resolved(String::new());
    };

    str::from_utf8(value)
        .expect("labels should be valid utf8")
        .split_terminator('\n')
        .map(str::to_owned)
        .collect::<MergeBuilder<_>>()
        .build()
}

/// Parses the `jj:trees` header value if present, otherwise returns the
/// resolved tree ID from Git.
fn extract_root_tree_from_commit(commit: &gix::objs::CommitRef) -> Result<Merge<TreeId>, ()> {
    let Some(value) = commit.extra_headers().find(KK_TREES_COMMIT_HEADER) else {
        let tree_id = TreeId::from_bytes(commit.tree().as_bytes());
        return Ok(Merge::resolved(tree_id));
    };

    let hash_len = commit.tree().kind().len_in_bytes();
    let mut tree_ids = SmallVec::new();
    for hex in value.split(|b| *b == b' ') {
        let tree_id = TreeId::try_from_hex(hex).ok_or(())?;
        if tree_id.as_bytes().len() != hash_len {
            return Err(());
        }
        tree_ids.push(tree_id);
    }
    // It is invalid to use `jj:trees` with a non-conflicted tree. If this were
    // allowed, it would be possible to construct a commit which appears to have
    // different contents depending on whether it is viewed using `kk` or `git`.
    if tree_ids.len() == 1 || tree_ids.len() % 2 == 0 {
        return Err(());
    }
    Ok(Merge::from_vec(tree_ids))
}

/// Decodes a bundle commit without consulting local extras or shallow boundaries.
pub fn read_bundle_commit(repo: &gix::Repository, id: &CommitId) -> BackendResult<Commit> {
    let object = repo
        .find_object(validate_git_object_id(repo, id)?)
        .map_err(|err| to_read_object_err(err, id))?;
    // Bundle objects are untrusted. Validate labels before the legacy parser,
    // which assumes commits written by kk and can panic on invalid UTF-8.
    let raw = object
        .try_to_commit_ref()
        .map_err(|err| to_read_object_err(err, id))?;
    if let Some(labels) = raw.extra_headers().find(KK_CONFLICT_LABELS_COMMIT_HEADER) {
        let labels = str::from_utf8(labels).map_err(|err| to_read_object_err(err, id))?;
        let count = labels.split_terminator('\n').count();
        let trees = extract_root_tree_from_commit(&raw)
            .map_err(|()| to_read_object_err("Invalid jj:trees header", id))?;
        if count < 3 || count % 2 == 0 || count != trees.iter().count() {
            return Err(to_read_object_err("Invalid bundle conflict labels", id));
        }
    }
    let mut commit = commit_from_git_without_root_parent(id, &object, false)?;
    if commit.parents.is_empty() {
        commit
            .parents
            .push(CommitId::new(vec![0; id.as_bytes().len()]));
    }
    Ok(commit)
}

fn commit_from_git_without_root_parent(
    id: &CommitId,
    git_object: &gix::Object,
    is_shallow: bool,
) -> BackendResult<Commit> {
    let decode_err = |err: gix::Error| to_read_object_err(err, id);
    let commit = git_object
        .try_to_commit_ref()
        .map_err(|err| to_read_object_err(err, id))?;

    // If the git header has a `change-id` field, we attempt to convert that to
    // a valid jj change ID.
    let change_id = extract_change_id_from_commit(&commit)
        .unwrap_or_else(|| synthetic_change_id_from_git_commit_id(id));

    // Shallow commits have unavailable parents. Callers changing the shallow
    // boundaries must reopen the store and rebuild indices with the new graph.
    let parents = if is_shallow {
        vec![]
    } else {
        commit
            .parents()
            .map(|oid| CommitId::from_bytes(oid.as_bytes()))
            .collect_vec()
    };
    // If the commit is a conflict, the conflict labels are stored in a commit
    // header separately from the trees.
    let conflict_labels = extract_conflict_labels_from_commit(&commit);
    // Conflicted commits written before we started using the `jj:trees` header
    // (~March 2024) may have the root trees stored in the extra metadata table
    // instead. For such commits, we'll update the root tree later when we read the
    // extra metadata.
    let root_tree = extract_root_tree_from_commit(&commit)
        .map_err(|()| to_read_object_err("Invalid jj:trees header", id))?;
    // Use lossy conversion as commit message with "mojibake" is still better than
    // nothing.
    // TODO: what should we do with commit.encoding?
    let description = String::from_utf8_lossy(commit.message).into_owned();
    let author = signature_from_git(commit.author().map_err(decode_err)?);
    let committer = signature_from_git(commit.committer().map_err(decode_err)?);

    // If the commit is signed, extract both the signature and the signed data
    // (which is the commit buffer with the gpgsig header omitted).
    // We have to re-parse the raw commit data because gix CommitRef does not give
    // us the sogned data, only the signature.
    // Ideally, we could use try_to_commit_ref_iter at the beginning of this
    // function and extract everything from that. For now, this works
    let secure_sig = commit
        .extra_headers
        .iter()
        .any(|(k, _)| *k == signature_field_name(git_object.id.kind()))
        .then(|| CommitRefIter::signature(&git_object.data, git_object.id.kind()))
        .transpose()
        .map_err(decode_err)?
        .flatten()
        .map(|(sig, data)| SecureSig {
            data: data.to_bstring().into(),
            sig: sig.into_owned().into(),
        });

    Ok(Commit {
        parents,
        predecessors: vec![],
        // If this commit has associated extra metadata, we may reset this later.
        root_tree,
        conflict_labels,
        change_id,
        description,
        author,
        committer,
        secure_sig,
    })
}

/// Extracts change id from commit headers.
pub fn extract_change_id_from_commit(commit: &gix::objs::CommitRef) -> Option<ChangeId> {
    commit
        .extra_headers()
        .find(CHANGE_ID_COMMIT_HEADER)
        .and_then(ChangeId::try_from_reverse_hex)
        .filter(|val| val.as_bytes().len() == CHANGE_ID_LENGTH)
}

/// Deterministically creates a change id based on the commit id
///
/// Used when we get a commit without a change id. The exact algorithm for the
/// computation should not be relied upon.
pub fn synthetic_change_id_from_git_commit_id(id: &CommitId) -> ChangeId {
    // We reverse the bits of the commit id to create the change id. We don't
    // want to use the first bytes unmodified because then it would be ambiguous
    // if a given hash prefix refers to the commit id or the change id. It would
    // have been enough to pick the last 16 bytes instead of the leading 16
    // bytes to address that. We also reverse the bits to make it less likely
    // that users depend on any relationship between the two ids.
    let bytes = id.as_bytes()[id.as_bytes().len() - CHANGE_ID_LENGTH..]
        .iter()
        .rev()
        .map(|b| b.reverse_bits())
        .collect();
    ChangeId::new(bytes)
}

const EMPTY_STRING_PLACEHOLDER: &str = "KK_EMPTY_STRING";
// Existing kk and upstream commits may still contain the old encoding.
const LEGACY_EMPTY_STRING_PLACEHOLDER: &str = "JJ_EMPTY_STRING";

fn signature_from_git(signature: gix::actor::SignatureRef) -> Signature {
    let name = signature.name;
    let name = if name != EMPTY_STRING_PLACEHOLDER && name != LEGACY_EMPTY_STRING_PLACEHOLDER {
        String::from_utf8_lossy(name).into_owned()
    } else {
        "".to_string()
    };
    let email = signature.email;
    let email = if email != EMPTY_STRING_PLACEHOLDER && email != LEGACY_EMPTY_STRING_PLACEHOLDER {
        String::from_utf8_lossy(email).into_owned()
    } else {
        "".to_string()
    };
    let time = signature.time().unwrap_or_default();
    let timestamp = MillisSinceEpoch(time.seconds * 1000);
    let tz_offset = time.offset.div_euclid(60); // in minutes
    Signature {
        name,
        email,
        timestamp: Timestamp {
            timestamp,
            tz_offset,
        },
    }
}

fn signature_to_git(signature: &Signature) -> gix::actor::Signature {
    // git does not support empty names or emails
    let name = if !signature.name.is_empty() {
        &signature.name
    } else {
        EMPTY_STRING_PLACEHOLDER
    };
    let email = if !signature.email.is_empty() {
        &signature.email
    } else {
        EMPTY_STRING_PLACEHOLDER
    };
    let time = gix::date::Time::new(
        signature.timestamp.timestamp.0.div_euclid(1000),
        signature.timestamp.tz_offset * 60, // in seconds
    );
    gix::actor::Signature {
        name: name.into(),
        email: email.into(),
        time,
    }
}

fn serialize_extras(commit: &Commit) -> Vec<u8> {
    let mut proto = crate::protos::git_store::Commit {
        change_id: commit.change_id.to_bytes(),
        ..Default::default()
    };
    proto.uses_tree_conflict_format = true;
    for predecessor in &commit.predecessors {
        proto.predecessors.push(predecessor.to_bytes());
    }
    proto.encode_to_vec()
}

fn deserialize_extras(commit: &mut Commit, bytes: &[u8]) {
    let proto = crate::protos::git_store::Commit::decode(bytes).unwrap();
    if !proto.change_id.is_empty() {
        commit.change_id = ChangeId::new(proto.change_id);
    }
    if commit.root_tree.is_resolved()
        && proto.uses_tree_conflict_format
        && !proto.root_tree.is_empty()
    {
        let merge_builder: MergeBuilder<_> = proto
            .root_tree
            .iter()
            .map(|id_bytes| TreeId::from_bytes(id_bytes))
            .collect();
        commit.root_tree = merge_builder.build();
    }
    for predecessor in &proto.predecessors {
        commit.predecessors.push(CommitId::from_bytes(predecessor));
    }
}

/// Returns `RefEdit` that will create a ref in `refs/jj/keep` if not exist.
/// Used for preventing GC of commits we create.
fn to_no_gc_ref_update(id: &CommitId) -> gix::refs::transaction::RefEdit {
    let name = format!("{NO_GC_REF_NAMESPACE}{id}");
    let new = gix::refs::Target::Object(gix::ObjectId::from_bytes_or_panic(id.as_bytes()));
    let expected = gix::refs::transaction::PreviousValue::ExistingMustMatch(new.clone());
    gix::refs::transaction::RefEdit {
        change: gix::refs::transaction::Change::Update {
            log: gix::refs::transaction::LogChange {
                message: "used by kk".into(),
                ..Default::default()
            },
            expected,
            new,
        },
        name: name.try_into().unwrap(),
        deref: false,
    }
}

fn patch_error(err: impl std::fmt::Display) -> BackendError {
    BackendError::Other(err.to_string().into())
}

fn to_ref_deletion(git_ref: gix::refs::Reference) -> gix::refs::transaction::RefEdit {
    let expected = gix::refs::transaction::PreviousValue::ExistingMustMatch(git_ref.target);
    gix::refs::transaction::RefEdit {
        change: gix::refs::transaction::Change::Delete {
            expected,
            log: gix::refs::transaction::RefLog::AndReference,
        },
        name: git_ref.name,
        deref: false,
    }
}

/// Recreates `refs/jj/keep` refs for the `new_heads`, and removes the other
/// unreachable and non-head refs.
fn recreate_no_gc_refs(
    git_repo: &gix::Repository,
    new_heads: &HashSet<&CommitId>,
    keep_newer: SystemTime,
) -> BackendResult<()> {
    // Calculate diff between existing no-gc refs and new heads.
    let mut no_gc_refs_to_keep_count: usize = 0;
    let mut no_gc_refs_to_delete: Vec<gix::refs::Reference> = Vec::new();
    let git_references = git_repo
        .references()
        .map_err(|err| BackendError::Other(err.into()))?;
    let no_gc_refs_iter = git_references
        .prefixed(NO_GC_REF_NAMESPACE)
        .map_err(|err| BackendError::Other(err.into()))?;
    for git_ref in no_gc_refs_iter {
        let git_ref = git_ref
            .map_err(|err| BackendError::Other(err.into()))?
            .detach();
        let oid = git_ref.target.try_id().ok_or_else(|| {
            let name = git_ref.name.as_bstr();
            BackendError::Other(format!("Symbolic no-gc ref found: {name}").into())
        })?;
        let id = CommitId::from_bytes(oid.as_bytes());
        let name_good = git_ref.name.as_bstr()[NO_GC_REF_NAMESPACE.len()..] == id.hex();
        if new_heads.contains(&id) && name_good {
            no_gc_refs_to_keep_count += 1;
            continue;
        }
        // Check timestamp of loose ref, but this is still racy on re-import
        // because:
        // - existing packed ref won't be demoted to loose ref
        // - existing loose ref won't be touched
        //
        // TODO: might be better to switch to a dummy merge, where new no-gc ref
        // will always have a unique name. Doing that with the current
        // ref-per-head strategy would increase the number of the no-gc refs.
        // https://github.com/jj-vcs/jj/pull/2659#issuecomment-1837057782
        let loose_ref_path = git_repo.path().join(
            git_ref
                .name
                .to_path()
                .map_err(|err| BackendError::Other(err.into()))?,
        );
        if let Ok(metadata) = loose_ref_path.metadata() {
            let mtime = metadata.modified().expect("unsupported platform?");
            if mtime > keep_newer {
                tracing::trace!(?git_ref, "not deleting new");
                no_gc_refs_to_keep_count += 1;
                continue;
            }
        }
        // Also deletes no-gc ref of random name created by old jj.
        tracing::trace!(?git_ref, ?name_good, "will delete");
        no_gc_refs_to_delete.push(git_ref);
    }
    tracing::info!(
        new_heads_count = new_heads.len(),
        no_gc_refs_to_keep_count,
        no_gc_refs_to_delete_count = no_gc_refs_to_delete.len(),
        "collected reachable refs"
    );

    // It's slow to delete packed refs one by one, so update refs all at once.
    let ref_edits = itertools::chain(
        no_gc_refs_to_delete.into_iter().map(to_ref_deletion),
        new_heads.iter().copied().map(to_no_gc_ref_update),
    );
    git_repo
        .edit_references(ref_edits)
        .map_err(|err| BackendError::Other(err.into()))?;

    Ok(())
}

fn run_git_gc(program: &OsStr, git_dir: &Path, keep_newer: SystemTime) -> Result<(), GitGcError> {
    let keep_newer = keep_newer
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default(); // underflow
    let mut git = Command::new(program);
    git.arg("--git-dir=.") // turn off discovery
        .arg("gc")
        .arg(format!("--prune=@{} +0000", keep_newer.as_secs()));
    // Don't specify it by GIT_DIR/--git-dir. On Windows, the path could be
    // canonicalized as UNC path, which wouldn't be supported by git.
    git.current_dir(git_dir);
    // TODO: pass output to UI layer instead of printing directly here
    tracing::info!(?git, "running git gc");
    let output = git.output().map_err(GitGcError::GcCommand)?;
    let status = output.status;
    tracing::info!(?status, "git gc exited");
    if !status.success() {
        return Err(GitGcError::GcCommandErrorStatus(status));
    }
    Ok(())
}

fn validate_git_object_id(
    repo: &gix::Repository,
    id: &impl ObjectId,
) -> BackendResult<gix::ObjectId> {
    let expected_kind = repo.object_hash();
    match gix::ObjectId::try_from(id.as_bytes()) {
        Ok(id) if id.kind() == expected_kind => Ok(id),
        _ => Err(BackendError::InvalidHashLength {
            expected: expected_kind.len_in_bytes(),
            actual: id.as_bytes().len(),
            object_type: id.object_type(),
            hash: id.hex(),
        }),
    }
}

fn not_found_err(id: &impl ObjectId) -> BackendError {
    BackendError::ObjectNotFound {
        object_type: id.object_type(),
        hash: id.hex(),
        source: None,
    }
}

fn to_read_object_err(
    err: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    id: &impl ObjectId,
) -> BackendError {
    BackendError::ReadObject {
        object_type: id.object_type(),
        hash: id.hex(),
        source: err.into(),
    }
}

fn to_invalid_utf8_err(source: Utf8Error, id: &impl ObjectId) -> BackendError {
    BackendError::InvalidUtf8 {
        object_type: id.object_type(),
        hash: id.hex(),
        source,
    }
}

enum ExtraMetadataMutation<'scope> {
    Legacy { table: MutableTable, lock: FileLock },
    Managed(&'scope MetadataScope),
}

impl ExtraMetadataMutation<'_> {
    fn get(&self, key: &[u8]) -> BackendResult<Option<Vec<u8>>> {
        match self {
            Self::Legacy { table, .. } => Ok(table.get_value(key).map(<[u8]>::to_vec)),
            Self::Managed(scope) => scope
                .object("git-extra", key)
                .map_err(|err| BackendError::Other(err.into())),
        }
    }

    fn insert(&mut self, key: Vec<u8>, value: Vec<u8>) -> BackendResult<()> {
        match self {
            Self::Legacy { table, .. } => {
                table.add_entry(key, value);
                Ok(())
            }
            Self::Managed(scope) => scope
                .insert_object("git-extra", &key, value)
                .map_err(|err| BackendError::Other(err.into())),
        }
    }

    fn finish(self, backend: &GitBackend) -> BackendResult<()> {
        match self {
            Self::Legacy { table, lock } => backend.save_extra_metadata_table(table, &lock),
            Self::Managed(_) => Ok(()),
        }
    }
}

fn import_extra_metadata_entries_from_heads(
    git_repo: &gix::Repository,
    mut_table: &mut ExtraMetadataMutation<'_>,
    head_ids: &HashSet<&CommitId>,
    shallow_roots: &[CommitId],
    graph: Option<&crate::history::HistoryGraph>,
    root_commit_id: &CommitId,
    mut imported: Option<&mut HashMap<CommitId, Arc<Commit>>>,
) -> BackendResult<()> {
    // Charge a conservative expansion of the decoded bytes, plus the commit,
    // Arc and map entry. Commits outside the one-shot budget use normal reads.
    const RETAINED_COMMIT_BUDGET: usize = 16 * 1024 * 1024;
    let mut remaining = RETAINED_COMMIT_BUDGET;
    let mut work_ids = Vec::new();
    for &id in head_ids {
        if mut_table.get(id.as_bytes())?.is_none() {
            work_ids.push(id.clone());
        }
    }
    while let Some(id) = work_ids.pop() {
        let git_object = git_repo
            .try_find_object(validate_git_object_id(git_repo, &id)?)
            .map_err(|err| to_read_object_err(err, &id))?
            .ok_or_else(|| not_found_err(&id))?;
        let is_shallow = graph.is_none() && shallow_roots.binary_search(&id).is_ok();
        // TODO(#1624): Should we read the root tree here and check if it has a
        // `.jjconflict-...` entries? That could happen if the user used `git` to e.g.
        // change the description of a commit with tree-level conflicts.
        let mut commit = commit_from_git_without_root_parent(&id, &git_object, is_shallow)?;
        if let Some(missing) = graph.and_then(|graph| graph.missing.get(&id.hex())) {
            commit
                .parents
                .retain(|parent| !missing.contains(&parent.hex()));
        }
        mut_table.insert(id.to_bytes(), serialize_extras(&commit))?;
        let parents = if let Some(imported) = imported.as_deref_mut() {
            let cost =
                git_object.data.len().saturating_mul(4).saturating_add(
                    size_of::<Commit>() + size_of::<(CommitId, Arc<Commit>)>() + 64,
                );
            if cost <= remaining {
                remaining -= cost;
                let parents = commit.parents.clone();
                if commit.parents.is_empty() {
                    commit.parents.push(root_commit_id.clone());
                }
                imported.insert(id, Arc::new(commit));
                parents
            } else {
                commit.parents
            }
        } else {
            commit.parents
        };
        for id in parents {
            if mut_table.get(id.as_bytes())?.is_none() {
                work_ids.push(id);
            }
        }
    }
    if let Some(imported) = imported {
        tracing::debug!(
            retained_commits = imported.len(),
            estimated_bytes = RETAINED_COMMIT_BUDGET - remaining,
            "retained imported Git commits"
        );
    }
    Ok(())
}

impl Debug for GitBackend {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), Error> {
        f.debug_struct("GitBackend")
            .field("path", &self.git_repo_path())
            .finish()
    }
}

fn tree_entry_name<'a>(bytes: &'a [u8], id: &TreeId) -> BackendResult<&'a RepoPathComponent> {
    let text = str::from_utf8(bytes).map_err(|err| to_invalid_utf8_err(err, id))?;
    RepoPathComponent::new(text).map_err(|err| to_read_object_err(err, id))
}

fn tree_entry_value(kind: gix::object::tree::EntryKind, bytes: &[u8]) -> TreeValue {
    use gix::object::tree::EntryKind;

    match kind {
        EntryKind::Tree => TreeValue::Tree(TreeId::from_bytes(bytes)),
        EntryKind::Blob | EntryKind::BlobExecutable => TreeValue::File {
            id: FileId::from_bytes(bytes),
            executable: kind == EntryKind::BlobExecutable,
            copy_id: CopyId::placeholder(),
        },
        EntryKind::Link => TreeValue::Symlink(SymlinkId::from_bytes(bytes)),
        EntryKind::Commit => TreeValue::GitSubmodule(CommitId::from_bytes(bytes)),
    }
}

fn parse_git_tree(git_tree: &gix::Tree<'_>, id: &TreeId) -> BackendResult<Tree> {
    let mut entries: Vec<(RepoPathComponentBuf, TreeValue)> = Vec::new();
    let mut sorted = true;
    for entry in git_tree.iter() {
        let entry = entry.map_err(|err| to_read_object_err(err, id))?;
        let name = tree_entry_name(entry.filename(), id)?;
        if sorted
            && let Some((previous, _)) = entries.last()
            && previous.as_ref() > name
        {
            sorted = false;
        }
        let value = tree_entry_value(entry.mode().kind(), entry.oid().as_bytes());
        entries.push((name.to_owned(), value));
    }
    // While Git tree entries are sorted, the rule is slightly different.
    // Directory names are sorted as if they had trailing "/".
    if !sorted {
        entries.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));
    }
    Ok(Tree::from_sorted_entries(entries))
}

impl TreeEntryReader for GitBackend {
    fn read_tree_entry(
        &self,
        _dir: &RepoPath,
        id: &TreeId,
        name: &RepoPathComponent,
    ) -> BackendResult<Option<TreeValue>> {
        if id == &self.empty_tree_id {
            return Ok(None);
        }
        let repo = self.lock_git_repo();
        let tree = Self::read_tree_object(&repo, id)?;
        let mut matched = None;
        #[cfg(debug_assertions)]
        let mut seen = std::collections::HashSet::new();
        for entry in tree.iter() {
            let entry = entry.map_err(|err| to_read_object_err(err, id))?;
            let entry_name = tree_entry_name(entry.filename(), id)?;
            #[cfg(debug_assertions)]
            if !seen.insert(entry_name.to_owned()) {
                return Ok(parse_git_tree(&tree, id)?.value(name).cloned());
            }
            if entry_name == name {
                // For malformed trees with duplicate entries preserve the
                // selection made by sorting and binary-searching the full tree.
                if matched.is_some() {
                    return Ok(parse_git_tree(&tree, id)?.value(name).cloned());
                }
                matched = Some(tree_entry_value(
                    entry.mode().kind(),
                    entry.oid().as_bytes(),
                ));
            }
        }
        Ok(matched)
    }
}

#[async_trait]
impl Backend for GitBackend {
    fn tree_entry_reader(&self) -> Option<&dyn TreeEntryReader> {
        Some(self)
    }

    fn name(&self) -> &str {
        if self.owner_metadata.is_some() {
            Self::MANAGED_NAME
        } else {
            Self::NAME
        }
    }

    fn merge_cache_context(&self) -> BackendResult<Option<jj_core::backend::MergeCacheContext>> {
        Ok(Some(jj_core::backend::MergeCacheContext {
            repo_path: self.repo_path().to_owned(),
            shallow_boundary_ids: self.shallow_boundary_ids()?,
            history_graph: serde_json::to_vec(
                &serde_json::to_value(self.history_graph()?)
                    .map_err(|err| BackendError::Other(err.into()))?,
            )
            .map_err(|err| BackendError::Other(err.into()))?,
        }))
    }

    fn current_merge_cache_context(
        &self,
    ) -> BackendResult<Option<jj_core::backend::MergeCacheContext>> {
        let state = if let Some(scope) = &self.owner_metadata {
            let path = scope.database_path().map_err(patch_error)?;
            let database =
                jj_local_util::metadata::MetadataStore::load(&path, false).map_err(patch_error)?;
            let bytes = database
                .snapshot()
                .map_err(patch_error)?
                .record(scope.module_id(), scope.workspace_id(), "history", b"state")
                .map_err(patch_error)?;
            bytes
                .map(|b| serde_json::from_slice::<crate::history::ShallowState>(&b))
                .transpose()
                .map_err(patch_error)?
                .unwrap_or_default()
        } else {
            crate::history::ShallowState::load(self.repo_path()).map_err(patch_error)?
        };
        let git = self.git_repo();
        Ok(Some(jj_core::backend::MergeCacheContext {
            repo_path: self.repo_path().to_owned(),
            shallow_boundary_ids: git
                .shallow_commits()
                .map_err(patch_error)?
                .into_iter()
                .flat_map(|ids| {
                    ids.iter()
                        .map(|id| CommitId::from_bytes(id.as_bytes()))
                        .collect::<Vec<_>>()
                })
                .collect(),
            history_graph: serde_json::to_vec(
                &serde_json::to_value(state.graph).map_err(patch_error)?,
            )
            .map_err(patch_error)?,
        }))
    }

    fn raw_parent_ids(&self, id: &CommitId) -> BackendResult<Option<Vec<CommitId>>> {
        Self::raw_parent_ids(self, id).map(Some)
    }

    fn incomplete_parent_commits(&self) -> BackendResult<Vec<CommitId>> {
        Ok(self
            .history_graph()?
            .into_iter()
            .flat_map(|graph| graph.missing.keys())
            .map(|hex| CommitId::try_from_hex(hex).expect("validated history graph"))
            .collect())
    }

    fn missing_parent_ids(&self, id: &CommitId) -> BackendResult<Vec<CommitId>> {
        if self.history_graph()?.is_some() {
            Self::missing_parent_ids(self, id)
        } else {
            Ok(Vec::new())
        }
    }

    fn has_incomplete_history(&self) -> BackendResult<bool> {
        Ok(self
            .history_graph()?
            .is_some_and(|graph| !graph.missing.is_empty()))
    }

    fn tree_is_available(&self, id: &TreeId) -> bool {
        let git = self.lock_git_repo();
        git.find_header(gix::ObjectId::from_bytes_or_panic(id.as_bytes()))
            .is_ok_and(|header| header.kind() == gix::objs::Kind::Tree)
    }

    fn commit_id_length(&self) -> usize {
        self.base_repo.objects.object_hash().len_in_bytes()
    }

    fn change_id_length(&self) -> usize {
        CHANGE_ID_LENGTH
    }

    fn root_commit_id(&self) -> &CommitId {
        &self.root_commit_id
    }

    fn root_change_id(&self) -> &ChangeId {
        &self.root_change_id
    }

    fn empty_tree_id(&self) -> &TreeId {
        &self.empty_tree_id
    }

    fn concurrency(&self) -> usize {
        1
    }

    async fn read_file(
        &self,
        _path: &RepoPath,
        id: &FileId,
    ) -> BackendResult<Pin<Box<dyn AsyncRead + Send>>> {
        let data = self.read_file_sync(id)?;
        Ok(Box::pin(Cursor::new(data)))
    }

    async fn write_file(
        &self,
        _path: &RepoPath,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> BackendResult<FileId> {
        let mut bytes = Vec::with_capacity(1024);
        contents.read_to_end(&mut bytes).await.unwrap();

        let oid = self.write_blob(&bytes, "file")?;
        Ok(FileId::new(oid.as_bytes().to_vec()))
    }

    async fn read_symlink(&self, _path: &RepoPath, id: &SymlinkId) -> BackendResult<String> {
        let locked_repo = self.lock_git_repo();
        let git_blob_id = validate_git_object_id(&locked_repo, id)?;
        let mut blob = locked_repo
            .try_find_object(git_blob_id)
            .map_err(|err| to_read_object_err(err, id))?
            .ok_or_else(|| not_found_err(id))?
            .try_into_blob()
            .map_err(|err| to_read_object_err(err, id))?;
        let target = String::from_utf8(blob.take_data())
            .map_err(|err| to_invalid_utf8_err(err.utf8_error(), id))?;
        Ok(target)
    }

    async fn write_symlink(&self, _path: &RepoPath, target: &str) -> BackendResult<SymlinkId> {
        let oid = self.write_blob(target.as_bytes(), "symlink")?;
        Ok(SymlinkId::new(oid.as_bytes().to_vec()))
    }

    async fn read_copy(&self, _id: &CopyId) -> BackendResult<CopyHistory> {
        Err(BackendError::Unsupported(
            "The Git backend doesn't support tracked copies yet".to_string(),
        ))
    }

    async fn write_copy(&self, _contents: &CopyHistory) -> BackendResult<CopyId> {
        Err(BackendError::Unsupported(
            "The Git backend doesn't support tracked copies yet".to_string(),
        ))
    }

    async fn get_related_copies(&self, _copy_id: &CopyId) -> BackendResult<Vec<RelatedCopy>> {
        Err(BackendError::Unsupported(
            "The Git backend doesn't support tracked copies yet".to_string(),
        ))
    }

    async fn read_tree(&self, _path: &RepoPath, id: &TreeId) -> BackendResult<Tree> {
        if id == &self.empty_tree_id {
            return Ok(Tree::default());
        }

        let repo = self.lock_git_repo();
        let tree = Self::read_tree_object(&repo, id)?;
        parse_git_tree(&tree, id)
    }

    async fn write_tree(&self, path: &RepoPath, contents: &Tree) -> BackendResult<TreeId> {
        self.write_tree_with_base(path, contents, None).await
    }

    async fn write_tree_with_base(
        &self,
        path: &RepoPath,
        contents: &Tree,
        base: Option<&TreeId>,
    ) -> BackendResult<TreeId> {
        self.write_tree_data(path, contents, base, None, None)
    }

    async fn write_tree_with_changes(
        &self,
        path: &RepoPath,
        contents: &Tree,
        base: &TreeId,
        changes: &[jj_core::backend::TreeEntryChange],
        cache_scope: Option<&[u8]>,
    ) -> BackendResult<TreeId> {
        self.write_tree_data(path, contents, Some(base), Some(changes), cache_scope)
    }

    async fn read_commit(&self, id: &CommitId) -> BackendResult<Commit> {
        self.read_commit_impl(id)
    }

    fn supports_commit_metadata_prefetch(&self) -> bool {
        self.owner_metadata.is_some()
    }

    fn prefetch_commit_metadata(&self, ids: &[CommitId]) {
        let Some(scope) = &self.owner_metadata else {
            return;
        };
        let keys = ids
            .iter()
            .filter(|id| **id != self.root_commit_id)
            .take(jj_core::backend::COMMIT_METADATA_PREFETCH_BATCH_SIZE)
            .map(|id| id.as_bytes())
            .collect::<Vec<_>>();
        let projected = scope.project_objects("git-extra", &keys).ok().map(Arc::new);
        *self
            .prefetched_extra_metadata
            .get_or_init(|| Mutex::new(None))
            .lock()
            .unwrap() = projected;
    }

    async fn write_commit(
        &self,
        mut contents: Commit,
        mut sign_with: Option<&mut SigningFn>,
    ) -> BackendResult<(CommitId, Commit)> {
        assert!(contents.secure_sig.is_none(), "commit.secure_sig was set");

        let locked_repo = self.lock_git_repo();
        let tree_ids = &contents.root_tree;
        let git_tree_id = match tree_ids.as_resolved() {
            Some(tree_id) => validate_git_object_id(&locked_repo, tree_id)?,
            None => write_tree_conflict(&locked_repo, tree_ids)?,
        };
        let author = signature_to_git(&contents.author);
        let mut committer = signature_to_git(&contents.committer);
        let message = &contents.description;
        if contents.parents.is_empty() {
            return Err(BackendError::Other(
                "Cannot write a commit with no parents".into(),
            ));
        }
        // Git doesn't have a root commit, so we don't write it as a parent in the Git
        // commit. Since the root commit is an ancestor of every commit, we also leave
        // it out of the parents of a merge commit.
        contents.parents.retain(|id| *id != self.root_commit_id);
        let mut parents = SmallVec::new();
        for parent_id in &contents.parents {
            parents.push(validate_git_object_id(&locked_repo, parent_id)?);
        }
        // Match what read_commit() returns for a Git commit without parents.
        if contents.parents.is_empty() {
            contents.parents.push(self.root_commit_id.clone());
        }
        let mut extra_headers: Vec<(BString, BString)> = vec![];
        if !contents.conflict_labels.is_resolved() {
            // Labels cannot contain '\n' since we use it as a separator in the header.
            assert!(
                contents
                    .conflict_labels
                    .iter()
                    .all(|label| !label.contains('\n'))
            );
            let mut joined_with_newlines = contents.conflict_labels.iter().join("\n");
            joined_with_newlines.push('\n');
            extra_headers.push((
                KK_CONFLICT_LABELS_COMMIT_HEADER.into(),
                joined_with_newlines.into(),
            ));
        }
        if !tree_ids.is_resolved() {
            let value = tree_ids.iter().map(|id| id.hex()).join(" ");
            extra_headers.push((KK_TREES_COMMIT_HEADER.into(), value.into()));
        }
        if self.write_change_id_header {
            extra_headers.push((
                CHANGE_ID_COMMIT_HEADER.into(),
                contents.change_id.reverse_hex().into(),
            ));
        }

        if tree_ids.iter().any(|id| id == &self.empty_tree_id) {
            let tree = gix::objs::Tree::empty();
            let tree_id =
                locked_repo
                    .write_object(&tree)
                    .map_err(|err| BackendError::WriteObject {
                        object_type: "tree",
                        source: Box::new(err),
                    })?;
            assert!(tree_id.is_empty_tree());
        }

        let extras = serialize_extras(&contents);

        // If two writers write commits of the same id with different metadata, they
        // will both succeed and the metadata entries will be "merged" later. Since
        // metadata entry is keyed by the commit id, one of the entries would be lost.
        // To prevent such race condition locally, we extend the scope covered by the
        // table lock. This is still racy if multiple machines are involved and the
        // repository is rsync-ed.
        let mut metadata = self.extra_metadata_mutation()?;
        let id = loop {
            let mut commit = gix::objs::Commit {
                message: message.to_owned().into(),
                tree: git_tree_id,
                author: author.clone(),
                committer: committer.clone(),
                encoding: None,
                parents: parents.clone(),
                extra_headers: extra_headers.clone(),
            };

            if let Some(sign) = &mut sign_with {
                // we don't use gix pool, but at least use their heuristic
                let mut data = Vec::with_capacity(512);
                commit.write_to(&mut data).unwrap();

                let sig = sign(&data).map_err(|err| BackendError::WriteObject {
                    object_type: "commit",
                    source: Box::new(err),
                })?;
                let field = signature_field_name(git_tree_id.kind());
                commit
                    .extra_headers
                    .push((field.into(), sig.clone().into()));
                contents.secure_sig = Some(SecureSig { data, sig });
            }

            let git_id =
                locked_repo
                    .write_object(&commit)
                    .map_err(|err| BackendError::WriteObject {
                        object_type: "commit",
                        source: Box::new(err),
                    })?;

            match metadata.get(git_id.as_bytes())? {
                Some(existing_extras) if existing_extras != extras => {
                    // It's possible a commit already exists with the same
                    // commit id but different change id. Adjust the timestamp
                    // until this is no longer the case.
                    //
                    // For example, this can happen when rebasing duplicate
                    // commits, https://github.com/jj-vcs/jj/issues/694.
                    //
                    // `kk` resets the committer timestamp to the current
                    // timestamp whenever it rewrites a commit. So, it's
                    // unlikely for the timestamp to be 0 even if the original
                    // commit had its timestamp set to 0. Moreover, we test that
                    // a commit with a negative timestamp can still be written
                    // and read back by `kk`.
                    committer.time.seconds -= 1;
                }
                _ => break CommitId::from_bytes(git_id.as_bytes()),
            }
        };

        // Everything up to this point had no permanent effect on the repo except
        // GC-able objects
        if let Some(pending) = self.rewrite.lock().unwrap().as_mut() {
            // The raw Git commit links every parent, including both sides of
            // an empty merge. Retain all independent tips, not just the last.
            for parent in &contents.parents {
                pending.heads.remove(parent);
            }
            pending.heads.insert(id.clone());
            self.checkpoint_rewrite(&locked_repo, pending, message.len() as u64 + 512)?;
        } else {
            locked_repo
                .edit_reference(to_no_gc_ref_update(&id))
                .map_err(|err| BackendError::Other(Box::new(err)))?;
        }

        // Update the signature to match the one that was actually written to the object
        // store
        contents.committer.timestamp.timestamp = MillisSinceEpoch(committer.time.seconds * 1000);
        metadata.insert(id.to_bytes(), extras)?;
        metadata.finish(self)?;
        drop(locked_repo);
        crate::lfs_state::record_commit(self, id.as_bytes(), &contents);
        Ok((id, contents))
    }

    fn get_copy_records(
        &self,
        paths: Option<&[RepoPathBuf]>,
        root_id: &CommitId,
        head_id: &CommitId,
    ) -> BackendResult<BoxStream<'_, BackendResult<CopyRecord>>> {
        // Commit reads take the same repository lock, so resolve them first.
        let root_tree_id = self
            .read_commit_impl(root_id)?
            .root_tree
            .first()
            .clone();
        let head_tree_id = self
            .read_commit_impl(head_id)?
            .root_tree
            .first()
            .clone();
        self.patch_copy_records(paths, root_id, head_id, &root_tree_id, &head_tree_id)
    }

    /// Perform garbage collection.
    ///
    /// All commits found in the `index` won't be removed. In addition to that,
    /// objects created after `keep_newer` will be preserved. This mitigates a
    /// risk of deleting new commits created concurrently by another process.
    #[tracing::instrument(skip(self, new_heads))]
    async fn gc(&self, new_heads: &[CommitId], keep_newer: SystemTime) -> BackendResult<()> {
        let git_repo = self.lock_git_repo();
        let mut retained_roots = new_heads
            .iter()
            .filter(|id| *id != &self.root_commit_id)
            .cloned()
            .collect_vec();
        retained_roots.extend(self.legacy_history_roots()?);
        if let Some(graph) = self.history_graph()? {
            for (child, missing) in &graph.missing {
                let id = CommitId::try_from_hex(child).expect("validated graph ID");
                let oid = validate_git_object_id(&git_repo, &id)?;
                let Some(object) = git_repo.try_find_object(oid).map_err(patch_error)? else {
                    continue;
                };
                let raw = object.try_into_commit().map_err(patch_error)?;
                retained_roots.extend(
                    raw.parent_ids()
                        .filter(|parent| !missing.contains(&parent.to_string()))
                        .map(|id| CommitId::from_bytes(id.as_bytes())),
                );
            }
        }

        let retained_heads = retained_roots.iter().collect();
        recreate_no_gc_refs(&git_repo, &retained_heads, keep_newer)?;
        fs::create_dir_all(git_repo.path().join("refs"))
            .map_err(|err| BackendError::Other(err.into()))?;

        // No locking is needed since we aren't going to add new "commits".
        // TODO: remove unreachable entries from extras table if segment file
        // mtime <= keep_newer? (it won't be consistent with no-gc refs
        // preserved by the keep_newer timestamp though)
        if self.owner_metadata.is_none() {
            let table = self.cached_extra_metadata_table()?;
            self.extra_metadata_store
                .gc(&table, keep_newer)
                .map_err(|err| BackendError::Other(err.into()))?;
        }

        crate::snapshot_pack::reap_abandoned_keeps(self.git_repo_path());
        run_git_gc(
            self.git_executable.as_ref(),
            self.git_repo_path(),
            keep_newer,
        )
        .map_err(|err| BackendError::Other(err.into()))?;
        // Since "git gc" will move loose refs into packed refs, in-memory
        // packed-refs cache should be invalidated without relying on mtime.
        git_repo.refs.force_refresh_packed_buffer().ok();
        drop(git_repo);
        if let Some(graph) = self.history_graph()? {
            let git = self.git_repo();
            let mut state = self.history_state()?.clone();
            let updated = state.graph.as_mut().expect("loaded graph");
            for child in graph.missing.keys() {
                let oid = gix::ObjectId::from_hex(child.as_bytes()).map_err(patch_error)?;
                if git.try_find_object(oid).map_err(patch_error)?.is_none() {
                    updated.missing.remove(child);
                    updated.native.remove(child);
                }
            }
            if updated.missing.len() != graph.missing.len() {
                updated.generation += 1;
                self.save_history_state(&state)?;
                state
                    .write_git_boundaries(self.git_repo_path())
                    .map_err(patch_error)?;
            }
        }
        self.remove_patch_baselines(|git, id| {
            let oid = validate_git_object_id(git, id)?;
            Ok(git.try_find_object(oid).map_err(patch_error)?.is_none())
        })?;
        Ok(())
    }
}

/// Write a tree conflict as a special tree with `.jjconflict-base-N` and
/// `.jjconflict-side-N` subtrees. This ensure that the parts are not GC'd.
/// Also includes a `KK-CONFLICT-README` file explaining why these trees are
/// present. The rest of the tree is copied from the first term of the conflict,
/// which prevents editors with Git support from highlighting all files as new.
fn write_tree_conflict(
    repo: &gix::Repository,
    conflict: &Merge<TreeId>,
) -> BackendResult<gix::ObjectId> {
    // Tree entries to be written must be sorted by Entry::filename().
    let mut entries = itertools::chain(
        conflict
            .removes()
            .enumerate()
            .map(|(i, tree_id)| (format!(".jjconflict-base-{i}"), tree_id)),
        conflict
            .adds()
            .enumerate()
            .map(|(i, tree_id)| (format!(".jjconflict-side-{i}"), tree_id)),
    )
    .map(|(name, tree_id)| gix::objs::tree::Entry {
        mode: gix::object::tree::EntryKind::Tree.into(),
        filename: name.into(),
        oid: gix::ObjectId::from_bytes_or_panic(tree_id.as_bytes()),
    })
    .collect_vec();
    let readme_id = repo
        .write_blob(
            r#"This commit was made by kk, a fork of Jujutsu (https://jj-vcs.dev/).
The commit contains file conflicts, and therefore looks wrong when used with
plain Git or other tools that are unfamiliar with kk.

The .jjconflict-* directories represent the different inputs to the conflict.
For details, see
https://docs.jj-vcs.dev/latest/git-compatibility/#format-mapping-details

If you see this file in your working copy, it probably means that you used a
regular `git` command to check out a conflicted commit. Use `kk abandon` to
recover.
"#,
        )
        .map_err(|err| {
            BackendError::Other(format!("Failed to write README for conflict tree: {err}").into())
        })?
        .detach();
    entries.push(gix::objs::tree::Entry {
        mode: gix::object::tree::EntryKind::Blob.into(),
        filename: KK_CONFLICT_README_FILE_NAME.into(),
        oid: readme_id,
    });
    let first_tree_id = conflict.first();
    let first_tree = repo
        .find_tree(gix::ObjectId::from_bytes_or_panic(first_tree_id.as_bytes()))
        .map_err(|err| to_read_object_err(err, first_tree_id))?;
    for entry in first_tree.iter() {
        let entry = entry.map_err(|err| to_read_object_err(err, first_tree_id))?;
        if !entry.filename().starts_with(b".jjconflict")
            && entry.filename() != KK_CONFLICT_README_FILE_NAME
        {
            entries.push(entry.detach().into());
        }
    }
    entries.sort_unstable();
    let id = repo
        .write_object(gix::objs::Tree { entries })
        .map_err(|err| BackendError::WriteObject {
            object_type: "tree",
            source: Box::new(err),
        })?;
    Ok(id.detach())
}

/// Collects complete tree/blob closures without following gitlinks or commit parents.
pub fn tree_objects(
    git_repo: &gix::Repository,
    roots: impl IntoIterator<Item = gix::ObjectId>,
) -> BackendResult<std::collections::BTreeSet<gix::ObjectId>> {
    tree_objects_with_progress(git_repo, roots, &mut |_| Ok(()))
}

/// Collects snapshot objects, reporting the number discovered after each object.
pub fn tree_objects_with_progress(
    git_repo: &gix::Repository,
    roots: impl IntoIterator<Item = gix::ObjectId>,
    progress: &mut dyn FnMut(usize) -> BackendResult<()>,
) -> BackendResult<std::collections::BTreeSet<gix::ObjectId>> {
    fn invalid(message: impl Into<String>) -> BackendError {
        BackendError::Other(message.into().into())
    }

    let mut objects = std::collections::BTreeMap::new();
    let mut pending: Vec<_> = roots
        .into_iter()
        .map(|id| (id, gix::objs::Kind::Tree))
        .collect();
    while let Some((id, kind)) = pending.pop() {
        if let Some(previous_kind) = objects.get(&id) {
            if *previous_kind != kind {
                return Err(invalid(format!("Unexpected object type for {id}")));
            }
            continue;
        }
        let object = git_repo
            .find_object(id)
            .map_err(|err| invalid(err.to_string()))?;
        if object.kind != kind {
            return Err(invalid(format!("Unexpected object type for {id}")));
        }
        objects.insert(id, kind);
        progress(objects.len())?;
        if kind != gix::objs::Kind::Tree {
            continue;
        }
        let tree = gix::objs::TreeRef::from_bytes(&object.data, git_repo.object_hash())
            .map_err(|err| invalid(err.to_string()))?;
        let mut names = std::collections::BTreeSet::new();
        for entry in tree.entries {
            let name =
                std::str::from_utf8(entry.filename).map_err(|err| invalid(err.to_string()))?;
            jj_core::repo_path::RepoPathComponent::new(name)
                .map_err(|err| invalid(err.to_string()))?;
            if !names.insert(name) {
                return Err(invalid("Bundle tree contains duplicate names"));
            }
            if entry.mode.is_commit() {
                continue;
            }
            let child_kind = if entry.mode.is_tree() {
                gix::objs::Kind::Tree
            } else {
                gix::objs::Kind::Blob
            };
            pending.push((entry.oid.to_owned(), child_kind));
        }
    }
    Ok(objects.into_keys().collect())
}

impl crate::copy_records::TreeCopyRecord {
    fn bind(
        self,
        paths: Option<&[RepoPathBuf]>,
        root_id: &CommitId,
        head_id: &CommitId,
    ) -> BackendResult<Option<CopyRecord>> {
        // Preserve the historical conversion order, including errors for UTF-8
        // before filtering and source path errors only for selected targets.
        let source =
            str::from_utf8(&self.source).map_err(|err| to_invalid_utf8_err(err, root_id))?;
        let dest = str::from_utf8(&self.target).map_err(|err| to_invalid_utf8_err(err, head_id))?;
        let target = RepoPathBuf::from_internal_string(dest)
            .map_err(|err| to_read_object_err(err, head_id))?;
        if !paths.is_none_or(|paths| paths.contains(&target)) {
            return Ok(None);
        }

        Ok(Some(CopyRecord {
            target,
            target_commit: head_id.clone(),
            source: RepoPathBuf::from_internal_string(source)
                .map_err(|err| to_read_object_err(err, root_id))?,
            source_file: FileId::from_bytes(&self.source_file),
            source_commit: root_id.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use futures::TryStreamExt as _;
    use gix::date::parse::TimeBuf;
    use gix::objs::CommitRef;
    use indoc::indoc;
    use jj_core::content_hash::blake2b_hash;
    use jj_core::hex_util;
    use pollster::FutureExt as _;
    use test_case::test_case;

    use super::*;
    use crate::tests::TestResult;
    use crate::tests::new_temp_dir;

    const GIT_USER: &str = "Someone";
    const GIT_EMAIL: &str = "someone@example.com";

    #[test_case(gix::hash::Kind::Sha1; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn rewrite_packs_keep_only_reachable_tips_and_support_readback(
        hash: gix::hash::Kind,
    ) -> TestResult {
        let directory = new_temp_dir();
        let backend = GitBackend::init_internal(&backend_settings(), directory.path(), hash)?;
        let pack = backend.start_rewrite_pack()?;
        assert!(backend.start_rewrite_pack().is_err());
        let file = backend
            .write_file(RepoPath::root(), &mut b"changed".as_slice())
            .block_on()?;
        assert_eq!(backend.file_size(&file)?, 7);
        let tree = Tree::from_sorted_entries(vec![(
            RepoPathComponent::new("file")?.to_owned(),
            TreeValue::File {
                id: file,
                executable: false,
                copy_id: jj_core::backend::CopyId::placeholder(),
            },
        )]);
        let id = backend.write_tree(RepoPath::root(), &tree).block_on()?;
        assert!(backend.tree_is_available(&id));
        assert_eq!(backend.read_tree(RepoPath::root(), &id).block_on()?, tree);
        let write = |parents: Vec<CommitId>, message: &str| -> TestResult<CommitId> {
            let mut commit = backend.read_commit(backend.root_commit_id()).block_on()?;
            commit.parents = parents;
            commit.description = message.to_owned();
            commit.root_tree = Merge::resolved(id.clone());
            Ok(backend.write_commit(commit, None).block_on()?.0)
        };
        let first = write(vec![backend.root_commit_id().clone()], "first")?;
        let left = write(vec![first.clone()], "left")?;
        let right = write(vec![first.clone()], "right")?;
        let merge = write(vec![left.clone(), right.clone()], "merge")?;
        let side = write(vec![first.clone()], "side")?;
        assert_eq!(
            backend.read_commit(&merge).block_on()?.parents,
            vec![left.clone(), right.clone()]
        );
        let git = backend.git_repo();
        let protected = |id: &CommitId| -> TestResult<bool> {
            Ok(git
                .try_find_reference(format!("{NO_GC_REF_NAMESPACE}{id}").as_str())?
                .is_some())
        };
        assert!(!protected(&merge)?);
        pack.finish()?;
        for commit in [&first, &left, &right] {
            assert!(!protected(commit)?);
        }
        assert!(protected(&merge)? && protected(&side)?);
        drop(backend);
        let reopened = GitBackend::load(&backend_settings(), directory.path())?;
        reopened
            .gc(&[merge.clone(), side], SystemTime::now())
            .block_on()?;
        assert_eq!(
            reopened.read_commit(&merge).block_on()?.parents,
            vec![left, right]
        );
        assert_eq!(
            reopened.read_commit(&first).block_on()?.description,
            "first"
        );
        assert_eq!(reopened.read_tree(RepoPath::root(), &id).block_on()?, tree);
        Ok(())
    }

    #[test]
    fn cancelling_a_rewrite_discards_staging_and_restores_writes() -> TestResult {
        let directory = new_temp_dir();
        let backend = GitBackend::init_internal(
            &backend_settings(),
            directory.path(),
            gix::hash::Kind::Sha1,
        )?;
        let staged = {
            let _pack = backend.start_rewrite_pack()?;
            backend
                .write_file(RepoPath::root(), &mut b"staged".as_slice())
                .block_on()?
        };
        assert!(backend.file_size(&staged).is_err());
        let saved = backend
            .write_file(RepoPath::root(), &mut b"saved".as_slice())
            .block_on()?;
        assert_eq!(backend.file_size(&saved)?, 5);
        Ok(())
    }

    #[test]
    fn checkout_blob_reader_sees_pack_published_after_a_miss() -> TestResult {
        let directory = new_temp_dir();
        let backend = GitBackend::init_internal(
            &backend_settings(),
            directory.path(),
            gix::hash::Kind::Sha1,
        )?;
        let batch = backend.snapshot_blob_batch();
        let contents = b"published while a checkout reader is active";
        let packed = batch.stage(contents.as_slice()).block_on()?;
        for index in 1..crate::snapshot_pack::MIN_BLOBS {
            batch.stage(index.to_le_bytes().as_slice()).block_on()?;
        }
        let loose = backend.write_blob(b"loose", "file")?;
        let repo = backend.git_repo();
        let tree = repo.write_object(gix::objs::Tree {
            entries: vec![gix::objs::tree::Entry {
                mode: gix::objs::tree::EntryKind::Blob.into(),
                filename: "file".into(),
                oid: loose,
            }],
        })?;
        let invalid = FileId::from_bytes(&[0]);

        backend.with_checkout_blob_reader(|| {
            assert_matches!(
                backend.read_file_sync(&packed),
                Err(BackendError::ObjectNotFound { .. })
            );
            batch.finish()?;
            assert!(
                backend
                    .git_repo_path()
                    .join("objects/pack")
                    .read_dir()?
                    .any(|entry| {
                        entry
                            .is_ok_and(|entry| entry.path().extension() == Some(OsStr::new("pack")))
                    })
            );
            assert_eq!(backend.read_file_sync(&packed)?, contents);
            assert_eq!(
                backend.read_file_sync(&FileId::from_bytes(loose.as_bytes()))?,
                b"loose"
            );
            assert_matches!(
                backend.read_file_sync(&invalid),
                Err(BackendError::InvalidHashLength { .. })
            );
            assert_matches!(
                backend.read_file_sync(&FileId::from_bytes(tree.as_bytes())),
                Err(BackendError::ReadObject { .. })
            );
            Ok(())
        })
    }

    #[test_case(gix::hash::Kind::Sha1; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn file_snapshot_avoids_tiny_reads(object_hash: gix::hash::Kind) -> TestResult {
        struct CountedFile {
            file: fs::File,
            reads: usize,
        }

        impl AsyncRead for CountedFile {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _context: &mut std::task::Context<'_>,
                buffer: &mut [u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                self.reads += 1;
                std::task::Poll::Ready(std::io::Read::read(&mut self.file, buffer))
            }
        }

        let directory = new_temp_dir();
        let store_path = directory.path().join("store");
        fs::create_dir(&store_path)?;
        let backend = GitBackend::init_internal(&backend_settings(), &store_path, object_hash)?;
        let input = directory.path().join("input");
        let expected = vec![b'x'; 4117];
        fs::write(&input, &expected)?;
        let mut reader = CountedFile {
            file: fs::File::open(input)?,
            reads: 0,
        };
        let path = RepoPath::from_internal_string("file")?;
        let id = backend.write_file(path, &mut reader).block_on()?;
        assert!(reader.reads <= 6, "too many reads: {}", reader.reads);
        let mut restored = Vec::new();
        backend
            .read_file(path, &id)
            .block_on()?
            .read_to_end(&mut restored)
            .block_on()?;
        assert_eq!(restored, expected);
        Ok(())
    }

    #[test_case(gix::hash::Kind::Sha1; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn legacy_metadata_import_preserves_identity_and_wire_bytes(
        object_hash: gix::hash::Kind,
    ) -> TestResult {
        use jj_local_util::metadata::{MetadataStore, ROOT};

        let directory = new_temp_dir();
        let database = tempfile::NamedTempFile::new_in(directory.path())?;
        let metadata = MetadataStore::initialize(database.path())?;
        let owner = metadata.session()?;
        let store_path = directory.path().join("store");
        fs::create_dir(&store_path)?;
        let mut settings = backend_settings();
        settings.write_change_id_header = false;
        let legacy = GitBackend::init_internal(&settings, &store_path, object_hash)?;
        let mut contents = make_root_commit(
            ChangeId::from_bytes(&[42; 16]),
            legacy.empty_tree_id.clone(),
        );
        contents.parents.push(legacy.root_commit_id.clone());
        contents.author.name = GIT_USER.to_owned();
        contents.author.email = GIT_EMAIL.to_owned();
        contents.committer = contents.author.clone();
        contents.description = "legacy identity".to_owned();
        contents.predecessors = vec![CommitId::from_bytes(&vec![6; object_hash.len_in_bytes()])];
        let (id, written) = legacy.write_commit(contents, None).block_on()?;
        let mut original = serialize_extras(&written);
        original.extend_from_slice(&[0xc0, 0x3e, 0x01]);
        {
            let (table, lock) = legacy.read_extra_metadata_table_locked()?;
            let mut update = table.start_mutation();
            update.add_entry(id.to_bytes(), original.clone());
            legacy.save_extra_metadata_table(update, &lock)?;
        }
        let state = crate::history::ShallowState {
            graph: Some(crate::history::HistoryGraph {
                version: 2,
                native: Default::default(),
                generation: 7,
                missing: Default::default(),
            }),
        };
        legacy.save_history_state(&state)?;
        let marker = fs::read(store_path.join("type"))?;
        owner.begin()?;
        let scope = owner.scope([1; 16], ROOT);
        let lock = legacy.stage_legacy_metadata(&scope)?;
        assert_eq!(
            scope.object("git-extra", id.as_bytes())?,
            Some(original.clone())
        );
        assert!(
            metadata
                .snapshot()?
                .object([1; 16], "git-extra", id.as_bytes())?
                .is_none()
        );
        owner.abort();
        drop(lock);
        assert!(
            metadata
                .snapshot()?
                .object([1; 16], "git-extra", id.as_bytes())?
                .is_none()
        );
        owner.begin()?;
        let lock = legacy.stage_legacy_metadata(&scope)?;
        owner.commit()?;
        drop(lock);

        let managed = GitBackend::load_managed(&settings, &store_path, scope.clone())?;
        assert_eq!(managed.read_commit(&id).block_on()?, written);
        assert_eq!(scope.object("git-extra", id.as_bytes())?, Some(original));
        assert_eq!(
            serde_json::to_value(managed.history_state()?)?,
            serde_json::to_value(&state)?
        );
        assert_eq!(
            managed.history_state()?.graph.as_ref().unwrap().generation,
            7
        );
        assert_eq!(fs::read(store_path.join("type"))?, marker);
        assert!(managed.stage_legacy_metadata(&scope).is_err());

        owner.begin()?;
        let mut roots = std::collections::BTreeSet::from([CommitId::from_bytes(&vec![
            3;
            object_hash
                .len_in_bytes(
                )
        ])]);
        roots.insert(id.clone());
        roots.insert(managed.root_commit_id.clone());
        managed
            .retain_legacy_history_roots(&roots, &std::collections::BTreeSet::from([id.clone()]))?;
        owner.commit()?;
        assert_eq!(
            managed.legacy_history_roots()?,
            [id.clone()].into_iter().collect()
        );
        owner.begin()?;
        let missing = CommitId::from_bytes(&vec![4; object_hash.len_in_bytes()]);
        assert!(
            managed
                .retain_legacy_history_roots(
                    &[missing.clone()].into_iter().collect(),
                    &[missing].into_iter().collect()
                )
                .is_err()
        );
        owner.abort();
        assert_eq!(
            managed.legacy_history_roots()?,
            [id.clone()].into_iter().collect()
        );
        owner.begin()?;
        managed.discard_legacy_history_roots(&[id.clone()].into_iter().collect())?;
        owner.commit()?;
        assert!(managed.legacy_history_roots()?.is_empty());

        // A malformed legacy value must fail before the infallible reader sees it.
        {
            let (table, lock) = legacy.read_extra_metadata_table_locked()?;
            let mut update = table.start_mutation();
            update.add_entry(id.to_bytes(), vec![0xff]);
            legacy.save_extra_metadata_table(update, &lock)?;
        }
        owner.begin()?;
        assert!(
            legacy
                .stage_legacy_metadata(&owner.scope([2; 16], ROOT))
                .is_err()
        );
        owner.abort();
        assert!(
            metadata
                .snapshot()?
                .object([2; 16], "git-extra", id.as_bytes())?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn prefetched_commit_stream_keeps_order_errors_and_ready_prefixes() -> TestResult {
        use futures::StreamExt as _;
        use futures::stream;
        use jj_core::files::FileMergeHunkLevel;
        use jj_core::files::MergeOptions;
        use jj_core::merge::SameChange;
        use jj_core::revset_backend::RevsetEvaluationError;
        use jj_core::revset_backend::RevsetStreamExt as _;
        use jj_core::signing::Signer;
        use jj_core::store::Store;
        use jj_local_util::metadata::{MetadataStore, ROOT};

        let directory = new_temp_dir();
        let database = tempfile::NamedTempFile::new_in(directory.path())?;
        let metadata = MetadataStore::initialize(database.path())?;
        let owner = metadata.session()?;
        let store_path = directory.path().join("store");
        fs::create_dir(&store_path)?;
        let backend = GitBackend::init_managed(
            &backend_settings(),
            &store_path,
            gix::hash::Kind::Sha1,
            owner.scope([1; 16], ROOT),
        )?;
        let mut ids = Vec::new();
        owner.begin()?;
        for index in 0_u8..130 {
            let mut commit = make_root_commit(
                ChangeId::from_bytes(&[index + 1; 16]),
                backend.empty_tree_id.clone(),
            );
            commit.parents.push(backend.root_commit_id.clone());
            commit.author.name = GIT_USER.to_owned();
            commit.author.email = GIT_EMAIL.to_owned();
            commit.committer = commit.author.clone();
            commit.description = format!("stream commit {index}");
            ids.push(backend.write_commit(commit, None).block_on()?.0);
        }
        owner.commit()?;
        let store = Store::new(
            Box::new(backend),
            Signer::new(None, Vec::new()),
            MergeOptions {
                hunk_level: FileMergeHunkLevel::Line,
                same_change: SameChange::Accept,
            },
        );
        store.prefetch_commit_metadata(
            &ids[..jj_core::backend::COMMIT_METADATA_PREFETCH_BATCH_SIZE],
        );
        let mut input = ids
            .iter()
            .cloned()
            .map(Ok::<_, RevsetEvaluationError>)
            .collect::<Vec<_>>();
        input.insert(
            70,
            Err(RevsetEvaluationError::Other(
                std::io::Error::other("stream boundary").into(),
            )),
        );
        let output = stream::iter(input)
            .commits(&store)
            .collect::<Vec<_>>()
            .block_on();
        assert_eq!(output.len(), ids.len() + 1);
        let mut expected = ids.iter();
        for (index, result) in output.into_iter().enumerate() {
            if index == 70 {
                assert!(matches!(result, Err(RevsetEvaluationError::Other(_))));
            } else {
                assert_eq!(result?.id(), expected.next().unwrap());
            }
        }
        let mut pending = Box::pin(
            stream::iter([Ok::<_, RevsetEvaluationError>(ids.last().unwrap().clone())])
                .chain(stream::pending())
                .commits(&store),
        );
        async {
            let std::task::Poll::Ready(Some(result)) = futures::poll!(pending.next()) else {
                panic!("A ready prefix must not wait for a full metadata batch");
            };
            assert_eq!(result.unwrap().id(), ids.last().unwrap());
        }
        .block_on();

        // Single-revision resolution limits this generic stream after loading.
        // A synchronous filter must not scan its rejected tail ahead of that limit.
        let inspected = std::sync::atomic::AtomicUsize::new(0);
        let filtered = stream::iter(0..1000).filter_map(|index| {
            inspected.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            std::future::ready(
                (index < 6)
                    .then(|| Ok::<_, RevsetEvaluationError>(ids[ids.len() - 6 + index].clone())),
            )
        });
        let selected = filtered
            .commits(&store)
            .take(6)
            .collect::<Vec<_>>()
            .block_on();
        assert_eq!(selected.len(), 6);
        assert!(selected.iter().all(Result::is_ok));
        assert_eq!(inspected.load(std::sync::atomic::Ordering::Relaxed), 6);
        Ok(())
    }

    #[test_case(gix::hash::Kind::Sha1; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn prefetched_git_extras_follow_pending_changes_and_publication(
        object_hash: gix::hash::Kind,
    ) -> TestResult {
        use jj_local_util::metadata::{MetadataStore, ROOT};

        let directory = new_temp_dir();
        let database = tempfile::NamedTempFile::new_in(directory.path())?;
        let metadata = MetadataStore::initialize(database.path())?;
        let owner = metadata.session()?;
        let scope = owner.scope([1; 16], ROOT);
        let store_path = directory.path().join("store");
        fs::create_dir(&store_path)?;
        let mut settings = backend_settings();
        settings.write_change_id_header = false;
        let backend = GitBackend::init_managed(&settings, &store_path, object_hash, scope.clone())?;
        let mut contents = make_root_commit(
            ChangeId::from_bytes(&[42; 16]),
            backend.empty_tree_id.clone(),
        );
        contents.parents.push(backend.root_commit_id.clone());
        contents.author.name = GIT_USER.to_owned();
        contents.author.email = GIT_EMAIL.to_owned();
        contents.committer = contents.author.clone();
        owner.begin()?;
        let (id, written) = backend.write_commit(contents, None).block_on()?;
        owner.commit()?;
        assert!(backend.supports_commit_metadata_prefetch());
        backend.prefetch_commit_metadata(&[id.clone(), backend.root_commit_id.clone()]);
        assert!(!owner.has_pending_changes());
        assert_eq!(backend.read_commit(&id).block_on()?, written);

        let mut changed = written.clone();
        changed.change_id = ChangeId::from_bytes(&[43; 16]);
        owner.begin()?;
        scope.remove_object("git-extra", id.as_bytes())?;
        assert_eq!(backend.extra_metadata(id.as_bytes())?, None);
        scope.insert_object("git-extra", id.as_bytes(), serialize_extras(&changed))?;
        backend.prefetch_commit_metadata(std::slice::from_ref(&id));
        assert_eq!(backend.read_commit(&id).block_on()?, changed);
        owner.abort();
        assert_eq!(backend.read_commit(&id).block_on()?, written);

        backend.prefetch_commit_metadata(std::slice::from_ref(&id));
        owner.begin()?;
        scope.remove_object("git-extra", id.as_bytes())?;
        owner.commit()?;
        assert_eq!(backend.extra_metadata(id.as_bytes())?, None);
        owner.begin()?;
        scope.insert_object("git-extra", id.as_bytes(), serialize_extras(&changed))?;
        owner.commit()?;
        assert_eq!(backend.read_commit(&id).block_on()?, changed);
        backend.prefetch_commit_metadata(std::slice::from_ref(&id));
        owner.begin()?;
        owner.prepare_filesystem(b"close prefetched metadata")?;
        owner.abort();
        assert!(backend.read_commit(&id).block_on().is_err());
        backend.prefetch_commit_metadata(std::slice::from_ref(&id));
        assert!(backend.read_commit(&id).block_on().is_err());
        assert!(
            backend
                .read_commit(&backend.root_commit_id)
                .block_on()
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn managed_git_extras_share_publication_and_preserve_module_identity() -> TestResult {
        use jj_local_util::metadata::{MetadataStore, ROOT};

        let directory = new_temp_dir();
        let database = tempfile::NamedTempFile::new_in(directory.path())?;
        let metadata = MetadataStore::initialize(database.path())?;
        let owner = metadata.session()?;
        let mut settings = backend_settings();
        settings.write_change_id_header = false;
        let first_path = directory.path().join("first");
        let second_path = directory.path().join("second");
        fs::create_dir(&first_path)?;
        fs::create_dir(&second_path)?;
        let first = GitBackend::init_managed(
            &settings,
            &first_path,
            gix::hash::Kind::Sha1,
            owner.scope([1; 16], ROOT),
        )?;
        let second = GitBackend::init_managed(
            &settings,
            &second_path,
            gix::hash::Kind::Sha1,
            owner.scope([2; 16], ROOT),
        )?;
        let contents = |backend: &GitBackend, change| {
            let mut commit = make_root_commit(
                ChangeId::from_bytes(&[change; 16]),
                backend.empty_tree_id.clone(),
            );
            commit.parents.push(backend.root_commit_id.clone());
            commit.author.name = GIT_USER.to_owned();
            commit.author.email = GIT_EMAIL.to_owned();
            commit.committer = commit.author.clone();
            commit.description = "managed commit".to_owned();
            commit
        };
        owner.begin()?;
        let (first_id, first_commit) = first.write_commit(contents(&first, 1), None).block_on()?;
        let (second_id, second_commit) =
            second.write_commit(contents(&second, 2), None).block_on()?;
        assert_eq!(first_id, second_id);
        assert_ne!(first_commit.change_id, second_commit.change_id);
        let (collision_id, collision_commit) =
            first.write_commit(contents(&first, 3), None).block_on()?;
        assert_ne!(collision_id, first_id);
        assert_eq!(first.read_commit(&first_id).block_on()?, first_commit);
        assert_eq!(
            first.read_commit(&collision_id).block_on()?,
            collision_commit
        );
        assert_eq!(
            metadata
                .snapshot()?
                .object([1; 16], "git-extra", first_id.as_bytes())?,
            None
        );
        assert_eq!(owner.commit()?, 1);
        first.prefetch_commit_metadata(&[first_id.clone(), collision_id.clone()]);
        second.prefetch_commit_metadata(std::slice::from_ref(&second_id));
        assert_eq!(first.read_commit(&first_id).block_on()?, first_commit);
        assert_eq!(second.read_commit(&second_id).block_on()?, second_commit);
        assert!(!first_path.join("extra").exists());
        assert!(!second_path.join("extra").exists());
        let reopened =
            GitBackend::load_managed(&settings, &second_path, owner.scope([2; 16], ROOT))?;
        assert_eq!(reopened.read_commit(&second_id).block_on()?, second_commit);
        assert_eq!(
            first.read_commit(&collision_id).block_on()?,
            collision_commit
        );
        Ok(())
    }

    #[test]
    fn managed_history_is_published_and_rolled_back_with_owner() -> TestResult {
        use jj_local_util::metadata::{MetadataStore, ROOT};

        let directory = new_temp_dir();
        let database = tempfile::NamedTempFile::new_in(directory.path())?;
        let metadata = MetadataStore::initialize(database.path())?;
        let owner = metadata.session()?;
        let path = directory.path().join("module");
        fs::create_dir(&path)?;
        let backend = GitBackend::init_managed(
            &backend_settings(),
            &path,
            gix::hash::Kind::Sha1,
            owner.scope([1; 16], ROOT),
        )?;
        let state = crate::history::ShallowState {
            graph: Some(crate::history::HistoryGraph {
                version: 2,
                native: Default::default(),
                generation: 1,
                missing: Default::default(),
            }),
        };
        owner.begin()?;
        backend.save_history_state(&state)?;
        let staged =
            GitBackend::load_managed(&backend_settings(), &path, owner.scope([1; 16], ROOT))?;
        assert_eq!(staged.history_graph()?.unwrap().generation, 1);
        assert!(
            metadata
                .snapshot()?
                .record([1; 16], ROOT, "history", b"state")?
                .is_none()
        );
        owner.abort();
        let aborted =
            GitBackend::load_managed(&backend_settings(), &path, owner.scope([1; 16], ROOT))?;
        assert!(aborted.history_graph()?.is_none());
        owner.begin()?;
        backend.save_history_state(&state)?;
        owner.commit()?;
        let committed =
            GitBackend::load_managed(&backend_settings(), &path, owner.scope([1; 16], ROOT))?;
        assert_eq!(committed.history_graph()?.unwrap().generation, 1);
        assert!(!path.join("shallow-state").exists());
        assert!(!directory.path().join("shallow-state").exists());
        owner.begin()?;
        owner
            .scope([1; 16], ROOT)
            .set_record("history", b"state", None)?;
        owner.commit()?;
        let damaged =
            GitBackend::load_managed(&backend_settings(), &path, owner.scope([1; 16], ROOT))?;
        assert!(
            damaged
                .history_state()
                .unwrap_err()
                .to_string()
                .contains("Partial history state is missing")
        );
        Ok(())
    }

    #[test]
    fn managed_prefix_ids_skip_collected_legacy_empty_extras() -> TestResult {
        use jj_local_util::metadata::{MetadataStore, ROOT};

        let directory = new_temp_dir();
        let database = tempfile::NamedTempFile::new_in(directory.path())?;
        let metadata = MetadataStore::initialize(database.path())?;
        let owner = metadata.session()?;
        let path = directory.path().join("module");
        fs::create_dir(&path)?;
        let settings = backend_settings();
        let scope = owner.scope([1; 16], ROOT);
        let backend =
            GitBackend::init_managed(&settings, &path, gix::hash::Kind::Sha1, scope.clone())?;
        let mut contents = make_root_commit(
            ChangeId::from_bytes(&[1; 16]),
            backend.empty_tree_id.clone(),
        );
        contents.parents.push(backend.root_commit_id.clone());
        contents.author.name = GIT_USER.to_owned();
        contents.author.email = GIT_EMAIL.to_owned();
        contents.committer = contents.author.clone();
        contents.description = "Unreachable legacy commit".to_owned();
        owner.begin()?;
        let (id, _) = backend.write_commit(contents, None).block_on()?;
        owner.commit()?;
        owner.begin()?;
        scope.remove_object("git-extra", id.as_bytes())?;
        owner.commit()?;
        owner.begin()?;
        scope.insert_object("git-extra", id.as_bytes(), Vec::new())?;
        owner.commit()?;
        assert_eq!(backend.managed_commit_change_ids().block_on()?.len(), 1);
        backend
            .gc(&[], SystemTime::now() + std::time::Duration::from_secs(1))
            .block_on()?;
        let reopened = GitBackend::load_managed(&settings, &path, scope.clone())?;
        assert!(matches!(
            reopened.read_commit(&id).block_on(),
            Err(BackendError::ObjectNotFound { .. })
        ));
        assert_eq!(scope.object("git-extra", id.as_bytes())?, Some(Vec::new()));
        assert!(reopened.managed_commit_change_ids().block_on()?.is_empty());
        owner.begin()?;
        scope.insert_object("git-extra", &[2; 20], vec![255])?;
        owner.commit()?;
        assert!(reopened.managed_commit_change_ids().block_on().is_err());
        Ok(())
    }

    #[test_case(gix::hash::Kind::Sha1 ; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn read_plain_git_commit(object_hash: gix::hash::Kind) -> TestResult {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();
        let store_path = temp_dir.path();
        let backend = GitBackend::init_internal(&settings, store_path, object_hash)?;
        let git_repo = backend.git_repo();

        // Add a commit with some files in
        let blob1 = git_repo.write_blob(b"content1")?.detach();
        let blob2 = git_repo.write_blob(b"normal")?.detach();
        let mut dir_tree_editor = git_repo.empty_tree().edit()?;
        dir_tree_editor.upsert("normal", gix::object::tree::EntryKind::Blob, blob1)?;
        dir_tree_editor.upsert("symlink", gix::object::tree::EntryKind::Link, blob2)?;
        let dir_tree_id = dir_tree_editor.write()?.detach();
        let mut root_tree_builder = git_repo.empty_tree().edit()?;
        root_tree_builder.upsert("dir", gix::object::tree::EntryKind::Tree, dir_tree_id)?;
        let root_tree_id = root_tree_builder.write()?.detach();
        let git_author = gix::actor::Signature {
            name: "git author".into(),
            email: "git.author@example.com".into(),
            time: gix::date::Time::new(1000, 60 * 60),
        };
        let git_committer = gix::actor::Signature {
            name: "git committer".into(),
            email: "git.committer@example.com".into(),
            time: gix::date::Time::new(2000, -480 * 60),
        };
        let git_commit_id = git_repo
            .commit_as(
                git_committer.to_ref(&mut TimeBuf::default()),
                git_author.to_ref(&mut TimeBuf::default()),
                "refs/heads/dummy",
                "git commit message",
                root_tree_id,
                [] as [gix::ObjectId; 0],
            )?
            .detach();
        git_repo.find_reference("refs/heads/dummy")?.delete()?;
        // The change id is the leading reverse bits of the commit id
        let (commit_id, change_id) = match object_hash {
            gix::hash::Kind::Sha1 => (
                CommitId::from_hex("efdcea5ca4b3658149f899ca7feee6876d077263"),
                ChangeId::from_hex("c64ee0b6e16777fe53991f9281a6cd25"),
            ),
            gix::hash::Kind::Sha256 => (
                CommitId::from_hex(
                    "64366022e4938d697015b775945be93aea6d3fc221feeaf7c516420262e3fa54",
                ),
                ChangeId::from_hex("2a5fc746404268a3ef577f8443fcb657"),
            ),
            _ => unreachable!(),
        };
        // Check that the git commit above got the hash we expect
        assert_eq!(
            git_commit_id.as_bytes(),
            commit_id.as_bytes(),
            "{git_commit_id:?} vs {commit_id:?}"
        );

        // Add an empty commit on top
        let git_commit_id2 = git_repo
            .commit_as(
                git_committer.to_ref(&mut TimeBuf::default()),
                git_author.to_ref(&mut TimeBuf::default()),
                "refs/heads/dummy2",
                "git commit message 2",
                root_tree_id,
                [git_commit_id],
            )?
            .detach();
        git_repo.find_reference("refs/heads/dummy2")?.delete()?;
        let commit_id2 = CommitId::from_bytes(git_commit_id2.as_bytes());

        // Import the head commit and its ancestors
        backend.import_head_commits([&commit_id2])?;
        // Ref should be created only for the head commit
        let git_refs = backend
            .git_repo()
            .references()?
            .prefixed("refs/jj/keep/")?
            .map(|git_ref| git_ref.unwrap().id().detach())
            .collect_vec();
        assert_eq!(git_refs, vec![git_commit_id2]);

        let commit = backend.read_commit(&commit_id).block_on()?;
        assert_eq!(&commit.change_id, &change_id);
        assert_eq!(
            commit.parents,
            vec![CommitId::from_bytes(object_hash.null_ref().as_bytes())]
        );
        assert_eq!(commit.predecessors, vec![]);
        assert_eq!(
            commit.root_tree,
            Merge::resolved(TreeId::from_bytes(root_tree_id.as_bytes()))
        );
        assert_eq!(commit.description, "git commit message");
        assert_eq!(commit.author.name, "git author");
        assert_eq!(commit.author.email, "git.author@example.com");
        assert_eq!(
            commit.author.timestamp.timestamp,
            MillisSinceEpoch(1000 * 1000)
        );
        assert_eq!(commit.author.timestamp.tz_offset, 60);
        assert_eq!(commit.committer.name, "git committer");
        assert_eq!(commit.committer.email, "git.committer@example.com");
        assert_eq!(
            commit.committer.timestamp.timestamp,
            MillisSinceEpoch(2000 * 1000)
        );
        assert_eq!(commit.committer.timestamp.tz_offset, -480);

        let root_tree = backend
            .read_tree(
                RepoPath::root(),
                &TreeId::from_bytes(root_tree_id.as_bytes()),
            )
            .block_on()?;
        let mut root_entries = root_tree.entries();
        let dir = root_entries.next().unwrap();
        assert_eq!(root_entries.next(), None);
        assert_eq!(dir.name().as_internal_str(), "dir");
        assert_eq!(
            dir.value(),
            &TreeValue::Tree(TreeId::from_bytes(dir_tree_id.as_bytes()))
        );

        let dir_tree = backend
            .read_tree(
                RepoPath::from_internal_string("dir")?,
                &TreeId::from_bytes(dir_tree_id.as_bytes()),
            )
            .block_on()?;
        let mut entries = dir_tree.entries();
        let file = entries.next().unwrap();
        let symlink = entries.next().unwrap();
        assert_eq!(entries.next(), None);
        assert_eq!(file.name().as_internal_str(), "normal");
        assert_eq!(
            file.value(),
            &TreeValue::File {
                id: FileId::from_bytes(blob1.as_bytes()),
                executable: false,
                copy_id: CopyId::placeholder(),
            }
        );
        assert_eq!(symlink.name().as_internal_str(), "symlink");
        assert_eq!(
            symlink.value(),
            &TreeValue::Symlink(SymlinkId::from_bytes(blob2.as_bytes()))
        );

        let commit2 = backend.read_commit(&commit_id2).block_on()?;
        assert_eq!(commit2.parents, vec![commit_id.clone()]);
        assert_eq!(commit.predecessors, vec![]);
        assert_eq!(
            commit.root_tree,
            Merge::resolved(TreeId::from_bytes(root_tree_id.as_bytes()))
        );
        Ok(())
    }

    #[test_case(gix::hash::Kind::Sha1 ; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn read_git_commit_without_importing(object_hash: gix::hash::Kind) -> TestResult {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();
        let store_path = temp_dir.path();
        let backend = GitBackend::init_internal(&settings, store_path, object_hash)?;
        let git_repo = backend.git_repo();

        let signature = gix::actor::Signature {
            name: GIT_USER.into(),
            email: GIT_EMAIL.into(),
            time: gix::date::Time::now_utc(),
        };
        let empty_tree_id = gix::ObjectId::empty_tree(git_repo.object_hash());
        let git_commit_id = git_repo.commit_as(
            signature.to_ref(&mut TimeBuf::default()),
            signature.to_ref(&mut TimeBuf::default()),
            "refs/heads/main",
            "git commit message",
            empty_tree_id,
            [] as [gix::ObjectId; 0],
        )?;

        // read_commit() without import_head_commits() works as of now. This might be
        // changed later.
        assert!(
            backend
                .read_commit(&CommitId::from_bytes(git_commit_id.as_bytes()))
                .block_on()
                .is_ok()
        );
        assert!(
            backend
                .cached_extra_metadata_table()?
                .get_value(git_commit_id.as_bytes())
                .is_some(),
            "extra metadata should have been be created"
        );
        Ok(())
    }

    #[test_case(gix::hash::Kind::Sha1 ; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn read_signed_git_commit(object_hash: gix::hash::Kind) -> TestResult {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();
        let store_path = temp_dir.path();
        let backend = GitBackend::init_internal(&settings, store_path, object_hash)?;
        let git_repo = backend.git_repo();

        let signature = gix::actor::Signature {
            name: GIT_USER.into(),
            email: GIT_EMAIL.into(),
            time: gix::date::Time::now_utc(),
        };
        let empty_tree_id = gix::ObjectId::empty_tree(git_repo.object_hash());

        let secure_sig =
            "here are some ASCII bytes to be used as a test signature\n\ndefinitely not PGP\n";

        let mut commit = gix::objs::Commit {
            tree: empty_tree_id,
            parents: smallvec::SmallVec::new(),
            author: signature.clone(),
            committer: signature.clone(),
            encoding: None,
            message: "git commit message".into(),
            extra_headers: Vec::new(),
        };

        let mut commit_buf = Vec::new();
        commit.write_to(&mut commit_buf)?;
        let commit_str = str::from_utf8(&commit_buf)?;

        let field = signature_field_name(object_hash);
        commit.extra_headers.push((field.into(), secure_sig.into()));

        let git_commit_id = git_repo.write_object(&commit)?;

        let commit = backend
            .read_commit(&CommitId::from_bytes(git_commit_id.as_bytes()))
            .block_on()?;

        let sig = commit.secure_sig.expect("failed to read the signature");

        // converting to string for nicer assert diff
        assert_eq!(str::from_utf8(&sig.sig)?, secure_sig);
        assert_eq!(str::from_utf8(&sig.data)?, commit_str);
        Ok(())
    }

    #[test]
    fn change_id_parsing() {
        let id = |commit_object_bytes: &[u8]| {
            extract_change_id_from_commit(
                &CommitRef::from_bytes(commit_object_bytes, gix::hash::Kind::Sha1).unwrap(),
            )
        };

        let commit_with_id = indoc! {b"
            tree 126799bf8058d1b5c531e93079f4fe79733920dd
            parent bd50783bdf38406dd6143475cd1a3c27938db2ee
            author JJ Fan <jjfan@example.com> 1757112665 -0700
            committer JJ Fan <jjfan@example.com> 1757359886 -0700
            extra-header blah
            change-id lkonztmnvsxytrwkxpvuutrmompwylqq

            test-commit
        "};
        insta::assert_compact_debug_snapshot!(
            id(commit_with_id),
            @r#"Some(ChangeId("efbc06dc4721683f2a45568dbda31e99"))"#
        );

        let commit_without_id = indoc! {b"
            tree 126799bf8058d1b5c531e93079f4fe79733920dd
            parent bd50783bdf38406dd6143475cd1a3c27938db2ee
            author JJ Fan <jjfan@example.com> 1757112665 -0700
            committer JJ Fan <jjfan@example.com> 1757359886 -0700
            extra-header blah

            no id in header
        "};
        insta::assert_compact_debug_snapshot!(
            id(commit_without_id),
            @"None"
        );

        let commit = indoc! {b"
            tree 126799bf8058d1b5c531e93079f4fe79733920dd
            parent bd50783bdf38406dd6143475cd1a3c27938db2ee
            author JJ Fan <jjfan@example.com> 1757112665 -0700
            committer JJ Fan <jjfan@example.com> 1757359886 -0700
            change-id lkonztmnvsxytrwkxpvuutrmompwylqq
            extra-header blah
            change-id abcabcabcabcabcabcabcabcabcabcab

            valid change id first
        "};
        insta::assert_compact_debug_snapshot!(
            id(commit),
            @r#"Some(ChangeId("efbc06dc4721683f2a45568dbda31e99"))"#
        );

        // We only look at the first change id if multiple are present, so this should
        // error
        let commit = indoc! {b"
            tree 126799bf8058d1b5c531e93079f4fe79733920dd
            parent bd50783bdf38406dd6143475cd1a3c27938db2ee
            author JJ Fan <jjfan@example.com> 1757112665 -0700
            committer JJ Fan <jjfan@example.com> 1757359886 -0700
            change-id abcabcabcabcabcabcabcabcabcabcab
            extra-header blah
            change-id lkonztmnvsxytrwkxpvuutrmompwylqq

            valid change id first
        "};
        insta::assert_compact_debug_snapshot!(
            id(commit),
            @"None"
        );
    }

    #[test_case(gix::hash::Kind::Sha1 ; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn round_trip_change_id_via_git_header(object_hash: gix::hash::Kind) -> TestResult {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();

        let store_path = temp_dir.path().join("store");
        fs::create_dir(&store_path)?;
        let empty_store_path = temp_dir.path().join("empty_store");
        fs::create_dir(&empty_store_path)?;
        let backend = GitBackend::init_internal(&settings, &store_path, object_hash)?;

        let original_change_id = ChangeId::from_hex("1111eeee1111eeee1111eeee1111eeee");
        let commit = Commit {
            parents: vec![backend.root_commit_id().clone()],
            predecessors: vec![],
            root_tree: Merge::resolved(backend.empty_tree_id().clone()),
            conflict_labels: Merge::resolved(String::new()),
            change_id: original_change_id.clone(),
            description: "initial".to_string(),
            author: create_signature(),
            committer: create_signature(),
            secure_sig: None,
        };

        let (initial_commit_id, _init_commit) = backend.write_commit(commit, None).block_on()?;
        let commit = backend.read_commit(&initial_commit_id).block_on()?;
        assert_eq!(
            commit.change_id, original_change_id,
            "The change-id header did not roundtrip"
        );

        // Because of how change ids are also persisted in extra proto files,
        // initialize a new store without those files, but reuse the same git
        // storage. This change-id must be derived from the git commit header.
        let no_extra_backend =
            GitBackend::init_internal(&settings, &empty_store_path, object_hash)?;
        let output = Command::new("git")
            .arg("-C")
            .arg(no_extra_backend.git_repo_path())
            .args(["fetch", "--quiet", "--no-tags"])
            .arg(backend.git_repo_path())
            .arg("+refs/*:refs/*")
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let no_extra_commit = no_extra_backend
            .read_commit(&initial_commit_id)
            .block_on()?;

        assert_eq!(
            no_extra_commit.change_id, original_change_id,
            "The change-id header did not roundtrip"
        );
        Ok(())
    }

    #[test]
    fn read_tree_with_invalid_entry_name() -> TestResult {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();
        let store_path = temp_dir.path();
        let backend = GitBackend::init_internal(&settings, store_path, gix::hash::Kind::default())?;
        let git_repo = backend.git_repo();

        // Git doesn't create such a tree, but one can be written by hand.
        let blob_id = git_repo.write_blob(b"content")?.detach();
        let tree = gix::objs::Tree {
            entries: vec![gix::objs::tree::Entry {
                mode: gix::object::tree::EntryKind::Blob.into(),
                filename: "a/b".into(),
                oid: blob_id,
            }],
        };
        let tree_id = git_repo.write_object(&tree)?.detach();

        let result = backend
            .read_tree(RepoPath::root(), &TreeId::from_bytes(tree_id.as_bytes()))
            .block_on();
        assert_matches!(result, Err(BackendError::ReadObject { .. }));
        Ok(())
    }

    #[test]
    fn copy_matcher_agrees_with_gix_on_generated_tree_pairs() -> TestResult {
        use gix::object::tree::EntryKind;

        let dir = new_temp_dir();
        let backend =
            GitBackend::init_internal(&backend_settings(), dir.path(), gix::hash::Kind::Sha1)?;
        let git = backend.git_repo();
        let contents = [
            b"first line\nshared long line\nlast line\n".as_slice(),
            b"other line\nshared long line\nlast line\n",
            b"other line\nshared long line\nlast line",
            b"shared long line\r\nlast line\n",
            b"first line\nshared long line\nlast line\nlast line\n",
            b"",
            b"\0binary",
            b"link-target",
        ];
        let blobs = contents
            .into_iter()
            .map(|data| git.write_blob(data).map(|id| id.detach()))
            .try_collect::<_, Vec<_>, _>()?;
        let mut seed = 0x4350_5952_u32;
        let mut draw = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 16) as usize
        };
        let mut previous = git.empty_tree();
        for _ in 0..64 {
            let mut editor = git.empty_tree().edit()?;
            for prefix in ["old", "new", "nested/x", "nested/y", ""] {
                for name in ["a", "b", "c", "d"] {
                    if draw() % 3 == 0 {
                        continue;
                    }
                    let path = if prefix.is_empty() {
                        name.to_owned()
                    } else {
                        format!("{prefix}/{name}")
                    };
                    let mode = match draw() % 8 {
                        0 => EntryKind::Link,
                        1 => EntryKind::BlobExecutable,
                        _ => EntryKind::Blob,
                    };
                    editor.upsert(path.as_str(), mode, blobs[draw() % blobs.len()])?;
                }
            }
            let current = git.find_tree(editor.write()?)?;
            let expected = GitBackend::detect_copy_records_with_gix(
                &previous,
                &current,
                &mut backend.new_diff_platform()?,
            )?;
            let actual = crate::copy_matcher::detect(
                &previous,
                &current,
                &mut backend.new_diff_platform()?,
            )?
            .unwrap();
            assert_eq!(actual, expected, "{} -> {}", previous.id, current.id);
            previous = current;
        }
        Ok(())
    }

    #[test]
    fn copy_matcher_retains_exact_rename_without_copy_destinations() -> TestResult {
        use gix::object::tree::EntryKind;

        let dir = new_temp_dir();
        let backend =
            GitBackend::init_internal(&backend_settings(), dir.path(), gix::hash::Kind::Sha1)?;
        let git = backend.git_repo();
        let renamed = git.write_blob(b"renamed")?.detach();
        let old_content = git.write_blob(b"old content")?.detach();
        let new_content = git.write_blob(b"new content")?.detach();
        let write_tree = |name: &str, content| -> TestResult<gix::Tree<'_>> {
            let mut editor = git.empty_tree().edit()?;
            editor.upsert(name, EntryKind::Blob, renamed)?;
            editor.upsert("modified", EntryKind::Blob, content)?;
            Ok(git.find_tree(editor.write()?)?)
        };
        let before = write_tree("old", old_content)?;
        let after = write_tree("new", new_content)?;
        let records =
            crate::copy_matcher::detect(&before, &after, &mut backend.new_diff_platform()?)?
                .unwrap();
        assert_eq!(
            records,
            [crate::copy_records::TreeCopyRecord {
                source: b"old".to_vec(),
                target: b"new".to_vec(),
                source_file: renamed.as_bytes().to_vec(),
            }]
        );
        Ok(())
    }

    #[test_case(gix::hash::Kind::Sha1; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn copy_records_cache_filters_and_rebinds_commits(kind: gix::hash::Kind) -> TestResult {
        let directory = new_temp_dir();
        let store = directory.path().join("store");
        fs::create_dir(&store)?;
        let backend = GitBackend::init_internal(&backend_settings(), &store, kind)?;
        let git = backend.git_repo();
        let blob = git.write_blob(b"original content\n")?.detach();
        let other = git.write_blob(b"independent file\n")?.detach();
        let tree = |names: [&str; 2]| -> TestResult<gix::ObjectId> {
            Ok(git
                .write_object(&gix::objs::Tree {
                    entries: names
                        .into_iter()
                        .zip([blob, other])
                        .map(|(name, oid)| gix::objs::tree::Entry {
                            mode: gix::object::tree::EntryKind::Blob.into(),
                            filename: name.into(),
                            oid,
                        })
                        .collect_vec(),
                })?
                .detach())
        };
        let before = tree(["a", "b"])?;
        let after = tree(["c", "d"])?;
        let signature = gix::actor::Signature {
            name: GIT_USER.into(),
            email: GIT_EMAIL.into(),
            time: gix::date::Time::now_utc(),
        };
        let commit = |name: &str, tree| -> TestResult<CommitId> {
            Ok(CommitId::from_bytes(
                git.commit_as(
                    signature.to_ref(&mut TimeBuf::default()),
                    signature.to_ref(&mut TimeBuf::default()),
                    format!("refs/heads/{name}"),
                    name,
                    tree,
                    [] as [gix::ObjectId; 0],
                )?
                .as_bytes(),
            ))
        };
        let root = commit("before", before)?;
        let head = commit("after", after)?;
        let paths = [RepoPathBuf::from_internal_string("c")?];
        let selected: Vec<_> = backend
            .get_copy_records(Some(&paths), &root, &head)?
            .try_collect()
            .block_on()?;
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].source.as_internal_file_string(), "a");
        let rewritten_root = commit("before-edited-description", before)?;
        let rewritten_head = commit("after-edited-description", after)?;
        let reopened = GitBackend::load(&backend_settings(), &store)?;
        let all: Vec<_> = reopened
            .get_copy_records(None, &rewritten_root, &rewritten_head)?
            .try_collect()
            .block_on()?;
        assert_eq!(all.len(), 2);
        for record in &all {
            assert_eq!(record.source_commit, rewritten_root);
            assert_eq!(record.target_commit, rewritten_head);
        }

        let second = all
            .iter()
            .find(|record| record.target.as_internal_file_string() == "d")
            .unwrap();
        assert_eq!(second.source.as_internal_file_string(), "b");
        assert_eq!(second.source_file.as_bytes(), other.as_bytes());
        assert!(directory.path().join("copy-record-cache").is_dir());
        let tree_hex = before.to_hex().to_string();
        fs::remove_file(
            backend
                .git_repo_path()
                .join("objects")
                .join(&tree_hex[..2])
                .join(&tree_hex[2..]),
        )?;
        let reopened = GitBackend::load(&backend_settings(), &store)?;
        assert!(
            reopened
                .get_copy_records(None, &rewritten_root, &rewritten_head)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn copy_record_binding_preserves_filtered_path_errors() {
        let root = CommitId::from_bytes(&[1; 20]);
        let head = CommitId::from_bytes(&[2; 20]);
        let record = |source: &[u8], target: &[u8]| crate::copy_records::TreeCopyRecord {
            source: source.to_vec(),
            target: target.to_vec(),
            source_file: vec![3; 20],
        };
        assert!(
            record(b"invalid/", b"valid")
                .bind(Some(&[]), &root, &head)
                .unwrap()
                .is_none()
        );
        assert_matches!(
            record(b"invalid/", b"valid").bind(None, &root, &head),
            Err(BackendError::ReadObject { .. })
        );
        assert!(
            record(&[255], b"valid")
                .bind(Some(&[]), &root, &head)
                .is_err()
        );
        assert_matches!(
            record(b"valid", b"invalid/").bind(Some(&[]), &root, &head),
            Err(BackendError::ReadObject { .. })
        );
    }

    #[test]
    fn copy_records_with_invalid_path() -> TestResult {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();
        let store_path = temp_dir.path().join("store");
        fs::create_dir(&store_path)?;
        let backend =
            GitBackend::init_internal(&settings, &store_path, gix::hash::Kind::default())?;
        let git_repo = backend.git_repo();

        // A file renamed to a name ending in "/", which git doesn't create but
        // can be written by hand. The new path, "file/", is not a valid repo
        // path.
        let blob_id = git_repo.write_blob(b"content\n")?.detach();
        let write_tree = |filename: &str| -> TestResult<gix::ObjectId> {
            let tree = gix::objs::Tree {
                entries: vec![gix::objs::tree::Entry {
                    mode: gix::object::tree::EntryKind::Blob.into(),
                    filename: filename.into(),
                    oid: blob_id,
                }],
            };
            Ok(git_repo.write_object(&tree)?.detach())
        };
        let before_tree = write_tree("file")?;
        let after_tree = write_tree("file/")?;
        let signature = gix::actor::Signature {
            name: GIT_USER.into(),
            email: GIT_EMAIL.into(),
            time: gix::date::Time::now_utc(),
        };
        let commit = |reference: &str, tree| {
            git_repo.commit_as(
                signature.to_ref(&mut TimeBuf::default()),
                signature.to_ref(&mut TimeBuf::default()),
                reference,
                "commit",
                tree,
                [] as [gix::ObjectId; 0],
            )
        };
        let before = commit("refs/heads/before", before_tree)?.detach();
        let after = commit("refs/heads/after", after_tree)?.detach();

        let copy_records = |root: gix::ObjectId, head: gix::ObjectId| -> TestResult<Vec<_>> {
            Ok(backend
                .get_copy_records(
                    None,
                    &CommitId::from_bytes(root.as_bytes()),
                    &CommitId::from_bytes(head.as_bytes()),
                )?
                .collect()
                .block_on())
        };
        // The invalid path as the target, then as the source.
        assert_matches!(
            copy_records(before, after)?.as_slice(),
            [Err(BackendError::ReadObject { .. })]
        );
        assert_matches!(
            copy_records(after, before)?.as_slice(),
            [Err(BackendError::ReadObject { .. })]
        );
        Ok(())
    }

    #[test_case("KK_EMPTY_STRING"; "kk")]
    #[test_case("JJ_EMPTY_STRING"; "legacy")]
    fn read_empty_string_placeholder(placeholder: &str) {
        let git_signature1 = gix::actor::Signature {
            name: placeholder.into(),
            email: "git.author@example.com".into(),
            time: gix::date::Time::new(1000, 60 * 60),
        };
        let signature1 = signature_from_git(git_signature1.to_ref(&mut TimeBuf::default()));
        assert!(signature1.name.is_empty());
        assert_eq!(signature1.email, "git.author@example.com");
        let git_signature2 = gix::actor::Signature {
            name: "git committer".into(),
            email: placeholder.into(),
            time: gix::date::Time::new(2000, -480 * 60),
        };
        let signature2 = signature_from_git(git_signature2.to_ref(&mut TimeBuf::default()));
        assert_eq!(signature2.name, "git committer");
        assert!(signature2.email.is_empty());
    }

    #[test]
    fn write_empty_string_placeholder() {
        let signature1 = Signature {
            name: "".to_string(),
            email: "someone@example.com".to_string(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(0),
                tz_offset: 0,
            },
        };
        let git_signature1 = signature_to_git(&signature1);
        assert_eq!(git_signature1.name, "KK_EMPTY_STRING");
        assert_eq!(git_signature1.email, "someone@example.com");
        let signature2 = Signature {
            name: "Someone".to_string(),
            email: "".to_string(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(0),
                tz_offset: 0,
            },
        };
        let git_signature2 = signature_to_git(&signature2);
        assert_eq!(git_signature2.name, "Someone");
        assert_eq!(git_signature2.email, "KK_EMPTY_STRING");
    }

    /// Test that parents get written correctly
    #[test_case(gix::hash::Kind::Sha1 ; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn git_commit_parents(object_hash: gix::hash::Kind) -> TestResult {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();
        let store_path = temp_dir.path();
        let backend = GitBackend::init_internal(&settings, store_path, object_hash)?;
        let git_repo = backend.git_repo();

        let mut commit = Commit {
            parents: vec![],
            predecessors: vec![],
            root_tree: Merge::resolved(backend.empty_tree_id().clone()),
            conflict_labels: Merge::resolved(String::new()),
            change_id: ChangeId::from_hex("abc123"),
            description: "".to_string(),
            author: create_signature(),
            committer: create_signature(),
            secure_sig: None,
        };

        let write_commit = |commit: Commit| -> BackendResult<(CommitId, Commit)> {
            backend.write_commit(commit, None).block_on()
        };

        // No parents
        commit.parents = vec![];
        assert_matches!(
            write_commit(commit.clone()),
            Err(BackendError::Other(err)) if err.to_string().contains("no parents")
        );

        // Only root commit as parent
        commit.parents = vec![backend.root_commit_id().clone()];
        let first_id = write_commit(commit.clone())?.0;
        let first_commit = backend.read_commit(&first_id).block_on()?;
        assert_eq!(first_commit, commit);
        let first_git_commit = git_repo.find_commit(git_id(&first_id))?;
        assert!(first_git_commit.parent_ids().collect_vec().is_empty());

        // Only non-root commit as parent
        commit.parents = vec![first_id.clone()];
        let second_id = write_commit(commit.clone())?.0;
        let second_commit = backend.read_commit(&second_id).block_on()?;
        assert_eq!(second_commit, commit);
        let second_git_commit = git_repo.find_commit(git_id(&second_id))?;
        assert_eq!(
            second_git_commit.parent_ids().collect_vec(),
            vec![git_id(&first_id)]
        );

        // Merge commit
        commit.parents = vec![first_id.clone(), second_id.clone()];
        let merge_id = write_commit(commit.clone())?.0;
        let merge_commit = backend.read_commit(&merge_id).block_on()?;
        assert_eq!(merge_commit, commit);
        let merge_git_commit = git_repo.find_commit(git_id(&merge_id))?;
        assert_eq!(
            merge_git_commit.parent_ids().collect_vec(),
            vec![git_id(&first_id), git_id(&second_id)]
        );

        // Root commit as parent twice
        commit.parents = vec![
            backend.root_commit_id().clone(),
            backend.root_commit_id().clone(),
        ];
        let (root_twice_id, root_twice_commit) = write_commit(commit.clone())?;
        assert_eq!(
            root_twice_commit.parents,
            vec![backend.root_commit_id().clone()]
        );
        assert_eq!(
            backend.read_commit(&root_twice_id).block_on()?,
            root_twice_commit
        );
        let root_twice_git_commit = git_repo.find_commit(git_id(&root_twice_id))?;
        assert!(root_twice_git_commit.parent_ids().collect_vec().is_empty());

        // Merge commit with root as one parent
        commit.parents = vec![first_id.clone(), backend.root_commit_id().clone()];
        let (root_merge_id, root_merge_commit) = write_commit(commit)?;
        assert_eq!(root_merge_commit.parents, vec![first_id.clone()]);
        assert_eq!(
            backend.read_commit(&root_merge_id).block_on()?,
            root_merge_commit
        );
        let root_merge_git_commit = git_repo.find_commit(git_id(&root_merge_id))?;
        assert_eq!(
            root_merge_git_commit.parent_ids().collect_vec(),
            vec![git_id(&first_id)]
        );
        Ok(())
    }

    #[test_case(gix::hash::Kind::Sha1 ; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn write_tree_conflicts(object_hash: gix::hash::Kind) -> TestResult {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();
        let store_path = temp_dir.path();
        let backend = GitBackend::init_internal(&settings, store_path, object_hash)?;
        let git_repo = backend.git_repo();

        let create_tree = |i| {
            let blob_id = git_repo.write_blob(format!("content {i}")).unwrap();
            let mut tree_builder = git_repo.empty_tree().edit().unwrap();
            tree_builder
                .upsert(
                    format!("file{i}"),
                    gix::object::tree::EntryKind::Blob,
                    blob_id,
                )
                .unwrap();
            TreeId::from_bytes(tree_builder.write().unwrap().as_bytes())
        };

        let root_tree = Merge::from_removes_adds(
            vec![create_tree(0), create_tree(1)],
            vec![create_tree(2), create_tree(3), create_tree(4)],
        );
        let mut commit = Commit {
            parents: vec![backend.root_commit_id().clone()],
            predecessors: vec![],
            root_tree: root_tree.clone(),
            conflict_labels: Merge::resolved(String::new()),
            change_id: ChangeId::from_hex("abc123"),
            description: "".to_string(),
            author: create_signature(),
            committer: create_signature(),
            secure_sig: None,
        };

        let write_commit = |commit: Commit| -> BackendResult<(CommitId, Commit)> {
            backend.write_commit(commit, None).block_on()
        };

        // When writing a tree-level conflict, the root tree on the git side has the
        // individual trees as subtrees.
        let read_commit_id = write_commit(commit.clone())?.0;
        let read_commit = backend.read_commit(&read_commit_id).block_on()?;
        assert_eq!(read_commit, commit);
        let git_commit = git_repo.find_commit(gix::ObjectId::from_bytes_or_panic(
            read_commit_id.as_bytes(),
        ))?;
        let git_tree = git_repo.find_tree(git_commit.tree_id().unwrap())?;
        let jj_conflict_entries = git_tree
            .iter()
            .map(Result::unwrap)
            .filter(|entry| {
                entry.filename().starts_with(b".jjconflict")
                    || entry.filename() == KK_CONFLICT_README_FILE_NAME
            })
            .collect_vec();
        assert!(
            jj_conflict_entries
                .iter()
                .filter(|entry| entry.filename() != KK_CONFLICT_README_FILE_NAME)
                .all(|entry| entry.mode().value() == 0o040000)
        );
        let mut iter = jj_conflict_entries.iter();
        let entry = iter.next().unwrap();
        assert_eq!(entry.filename(), b".jjconflict-base-0");
        assert_eq!(
            entry.id().as_bytes(),
            root_tree.get_remove(0).unwrap().as_bytes()
        );
        let entry = iter.next().unwrap();
        assert_eq!(entry.filename(), b".jjconflict-base-1");
        assert_eq!(
            entry.id().as_bytes(),
            root_tree.get_remove(1).unwrap().as_bytes()
        );
        let entry = iter.next().unwrap();
        assert_eq!(entry.filename(), b".jjconflict-side-0");
        assert_eq!(
            entry.id().as_bytes(),
            root_tree.get_add(0).unwrap().as_bytes()
        );
        let entry = iter.next().unwrap();
        assert_eq!(entry.filename(), b".jjconflict-side-1");
        assert_eq!(
            entry.id().as_bytes(),
            root_tree.get_add(1).unwrap().as_bytes()
        );
        let entry = iter.next().unwrap();
        assert_eq!(entry.filename(), b".jjconflict-side-2");
        assert_eq!(
            entry.id().as_bytes(),
            root_tree.get_add(2).unwrap().as_bytes()
        );
        let entry = iter.next().unwrap();
        assert_eq!(entry.filename(), b"KK-CONFLICT-README");
        assert_eq!(entry.mode().value(), 0o100644);
        assert!(iter.next().is_none());

        // When writing a single tree using the new format, it's represented by a
        // regular git tree.
        commit.root_tree = Merge::resolved(create_tree(5));
        let read_commit_id = write_commit(commit.clone())?.0;
        let read_commit = backend.read_commit(&read_commit_id).block_on()?;
        assert_eq!(read_commit, commit);
        let git_commit = git_repo.find_commit(gix::ObjectId::from_bytes_or_panic(
            read_commit_id.as_bytes(),
        ))?;
        assert_eq!(
            Merge::resolved(TreeId::from_bytes(git_commit.tree_id().unwrap().as_bytes())),
            commit.root_tree
        );
        Ok(())
    }

    #[test_case(gix::hash::Kind::Sha1 ; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn commit_has_ref(object_hash: gix::hash::Kind) -> TestResult {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();
        let backend = GitBackend::init_internal(&settings, temp_dir.path(), object_hash)?;
        let git_repo = backend.git_repo();
        let signature = Signature {
            name: "Someone".to_string(),
            email: "someone@example.com".to_string(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(0),
                tz_offset: 0,
            },
        };
        let commit = Commit {
            parents: vec![backend.root_commit_id().clone()],
            predecessors: vec![],
            root_tree: Merge::resolved(backend.empty_tree_id().clone()),
            conflict_labels: Merge::resolved(String::new()),
            change_id: ChangeId::new(vec![42; 16]),
            description: "initial".to_string(),
            author: signature.clone(),
            committer: signature,
            secure_sig: None,
        };
        let commit_id = backend.write_commit(commit, None).block_on()?.0;
        let git_refs = git_repo.references()?;
        let git_ref_ids: Vec<_> = git_refs
            .prefixed("refs/jj/keep/")?
            .map(|x| x.unwrap().id().detach())
            .collect();
        assert!(git_ref_ids.iter().any(|id| *id == git_id(&commit_id)));

        // Concurrently-running GC deletes the ref, leaving the extra metadata.
        for git_ref in git_refs.prefixed("refs/jj/keep/")? {
            git_ref.unwrap().delete().unwrap();
        }
        // Re-imported commit should have new ref.
        backend.import_head_commits([&commit_id])?;
        let git_refs = git_repo.references()?;
        let git_ref_ids: Vec<_> = git_refs
            .prefixed("refs/jj/keep/")?
            .map(|x| x.unwrap().id().detach())
            .collect();
        assert!(git_ref_ids.iter().any(|id| *id == git_id(&commit_id)));
        Ok(())
    }

    #[test_case(gix::hash::Kind::Sha1 ; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn import_head_commits_duplicates(object_hash: gix::hash::Kind) -> TestResult {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();
        let backend = GitBackend::init_internal(&settings, temp_dir.path(), object_hash)?;
        let git_repo = backend.git_repo();

        let signature = gix::actor::Signature {
            name: GIT_USER.into(),
            email: GIT_EMAIL.into(),
            time: gix::date::Time::now_utc(),
        };
        let empty_tree_id = gix::ObjectId::empty_tree(git_repo.object_hash());
        let git_commit_id = git_repo
            .commit_as(
                signature.to_ref(&mut TimeBuf::default()),
                signature.to_ref(&mut TimeBuf::default()),
                "refs/heads/main",
                "git commit message",
                empty_tree_id,
                [] as [gix::ObjectId; 0],
            )?
            .detach();
        let commit_id = CommitId::from_bytes(git_commit_id.as_bytes());

        // Ref creation shouldn't fail because of duplicated head ids.
        let imported = backend.import_head_commits_for_index([&commit_id, &commit_id])?;
        assert_eq!(imported.len(), 1);
        assert_eq!(
            imported[&commit_id].as_ref(),
            &backend.read_commit(&commit_id).block_on()?
        );
        assert!(
            backend
                .import_head_commits_for_index([&commit_id])?
                .is_empty()
        );
        assert!(
            git_repo
                .references()?
                .prefixed("refs/jj/keep/")?
                .any(|git_ref| git_ref.unwrap().id().detach() == git_commit_id)
        );
        Ok(())
    }

    #[test_case(gix::hash::Kind::Sha1 ; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn overlapping_git_commit_id(object_hash: gix::hash::Kind) -> TestResult {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();
        let backend = GitBackend::init_internal(&settings, temp_dir.path(), object_hash)?;
        let commit1 = Commit {
            parents: vec![backend.root_commit_id().clone()],
            predecessors: vec![],
            root_tree: Merge::resolved(backend.empty_tree_id().clone()),
            conflict_labels: Merge::resolved(String::new()),
            change_id: ChangeId::from_hex("7f0a7ce70354b22efcccf7bf144017c4"),
            description: "initial".to_string(),
            author: create_signature(),
            committer: create_signature(),
            secure_sig: None,
        };

        let write_commit = |commit: Commit| -> BackendResult<(CommitId, Commit)> {
            backend.write_commit(commit, None).block_on()
        };

        let (commit_id1, mut commit2) = write_commit(commit1)?;
        commit2.predecessors.push(commit_id1.clone());
        // `write_commit` should prevent the ids from being the same by changing the
        // committer timestamp of the commit it actually writes.
        let (commit_id2, mut actual_commit2) = write_commit(commit2.clone())?;
        // The returned matches the ID
        assert_eq!(backend.read_commit(&commit_id2).block_on()?, actual_commit2);
        assert_ne!(commit_id2, commit_id1);
        // The committer timestamp should differ
        assert_ne!(
            actual_commit2.committer.timestamp.timestamp,
            commit2.committer.timestamp.timestamp
        );
        // The rest of the commit should be the same
        actual_commit2.committer.timestamp.timestamp = commit2.committer.timestamp.timestamp;
        assert_eq!(actual_commit2, commit2);
        Ok(())
    }

    #[test]
    fn write_signed_commit_sha1() -> TestResult {
        let (obj, sig) = write_signed_commit(gix::hash::Kind::Sha1)?;
        insta::assert_snapshot!(&obj, @"
        tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904
        author Someone <someone@example.com> 0 +0000
        committer Someone <someone@example.com> 0 +0000
        change-id xpxpxpxpxpxpxpxpxpxpxpxpxpxpxpxp
        gpgsig test sig
         hash=03feb0caccbacce2e7b7bca67f4c82292dd487e669ed8a813120c9f82d3fd0801420a1f5d05e1393abfe4e9fc662399ec4a9a1898c5f1e547e0044a52bd4bd29

        initial
        ");
        insta::assert_snapshot!(str::from_utf8(&sig.sig)?, @"
        test sig
        hash=03feb0caccbacce2e7b7bca67f4c82292dd487e669ed8a813120c9f82d3fd0801420a1f5d05e1393abfe4e9fc662399ec4a9a1898c5f1e547e0044a52bd4bd29
        ");
        insta::assert_snapshot!(str::from_utf8(&sig.data)?, @"
        tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904
        author Someone <someone@example.com> 0 +0000
        committer Someone <someone@example.com> 0 +0000
        change-id xpxpxpxpxpxpxpxpxpxpxpxpxpxpxpxp

        initial
        ");
        Ok(())
    }

    #[test]
    fn write_signed_commit_sha256() -> TestResult {
        let (obj, sig) = write_signed_commit(gix::hash::Kind::Sha256)?;
        insta::assert_snapshot!(&obj, @"
        tree 6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321
        author Someone <someone@example.com> 0 +0000
        committer Someone <someone@example.com> 0 +0000
        change-id xpxpxpxpxpxpxpxpxpxpxpxpxpxpxpxp
        gpgsig-sha256 test sig
         hash=d6219e8e5169d409d115848dea4556b3accc76f3cd8dc9b128cc3fe9f71adae275f0e6ce9f98c581a89b960863b61c61b6479cdc20806009d63aecaaa82f4590

        initial
        ");
        insta::assert_snapshot!(str::from_utf8(&sig.sig)?, @"
        test sig
        hash=d6219e8e5169d409d115848dea4556b3accc76f3cd8dc9b128cc3fe9f71adae275f0e6ce9f98c581a89b960863b61c61b6479cdc20806009d63aecaaa82f4590
        ");
        insta::assert_snapshot!(str::from_utf8(&sig.data)?, @"
        tree 6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321
        author Someone <someone@example.com> 0 +0000
        committer Someone <someone@example.com> 0 +0000
        change-id xpxpxpxpxpxpxpxpxpxpxpxpxpxpxpxp

        initial
        ");
        Ok(())
    }

    fn write_signed_commit(object_hash: gix::hash::Kind) -> TestResult<(String, SecureSig)> {
        let settings = backend_settings();
        let temp_dir = new_temp_dir();
        let backend = GitBackend::init_internal(&settings, temp_dir.path(), object_hash)?;

        let commit = Commit {
            parents: vec![backend.root_commit_id().clone()],
            predecessors: vec![],
            root_tree: Merge::resolved(backend.empty_tree_id().clone()),
            conflict_labels: Merge::resolved(String::new()),
            change_id: ChangeId::new(vec![42; 16]),
            description: "initial".to_string(),
            author: create_signature(),
            committer: create_signature(),
            secure_sig: None,
        };

        let mut signer = |data: &_| {
            let hash: String = hex_util::encode_hex(&blake2b_hash(data));
            Ok(format!("test sig\nhash={hash}\n").into_bytes())
        };

        let (id, commit) = backend
            .write_commit(commit, Some(&mut signer as &mut SigningFn))
            .block_on()?;
        let returned_sig = commit.secure_sig.expect("failed to return the signature");

        let commit = backend.read_commit(&id).block_on()?;
        let sig = commit.secure_sig.expect("failed to read the signature");
        assert_eq!(&sig, &returned_sig);

        let git_repo = backend.git_repo();
        let obj = git_repo.find_object(gix::ObjectId::from_bytes_or_panic(id.as_bytes()))?;
        Ok((String::from_utf8(obj.data.clone())?, sig))
    }

    fn git_id(commit_id: &CommitId) -> gix::ObjectId {
        gix::ObjectId::from_bytes_or_panic(commit_id.as_bytes())
    }

    fn create_signature() -> Signature {
        Signature {
            name: GIT_USER.to_string(),
            email: GIT_EMAIL.to_string(),
            timestamp: Timestamp {
                timestamp: MillisSinceEpoch(0),
                tz_offset: 0,
            },
        }
    }

    fn backend_settings() -> GitBackendSettings {
        GitBackendSettings {
            git_executable: "git".into(),
            write_change_id_header: true,
            user_name: GIT_USER.to_owned(),
            user_email: GIT_EMAIL.to_owned(),
        }
    }
}
