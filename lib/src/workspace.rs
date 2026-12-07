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

//! Workspaces, which combine a repo with a working copy.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use jj_config::settings::UserSettings;
use jj_core::backend::BackendError;
use jj_core::backend::BackendInitError;
use jj_core::commit::Commit;
use jj_core::merged_tree::MergedTree;
use jj_core::op_heads_store::OpHeadsStoreError;
use jj_core::op_store::OpStoreError;
use jj_core::op_store::OperationId;
use jj_core::op_walk;
use jj_core::operation::Operation;
use jj_core::ref_name::WorkspaceName;
use jj_core::ref_name::WorkspaceNameBuf;
use jj_core::signing::Signer;
use jj_core::workspace_store::WorkspaceStoreError;
#[cfg(feature = "git")]
use jj_git_backend::git_backend::GitBackend;
use jj_local_util::file_util;
use jj_local_util::file_util::BadPathEncoding;
use jj_local_util::file_util::IoResultExt as _;
use jj_local_util::file_util::PathError;
use jj_working_copy::working_copy::CheckoutError;
use jj_working_copy::working_copy::CheckoutStats;
use jj_working_copy::working_copy::LockedWorkingCopy;
use jj_working_copy::working_copy::ResetError;
use jj_working_copy::working_copy::WorkingCopy;
use jj_working_copy::working_copy::WorkingCopyFactory;
use jj_working_copy::working_copy::WorkingCopyStateError;
use thiserror::Error;
use tracing::instrument;

use crate::default_backend_factories::default_backend_initializer;
use crate::default_backend_factories::default_store_initializers;
use crate::default_backend_factories::default_working_copy_factory;
#[cfg(feature = "git")]
use crate::default_backend_factories::git_backend_initializer;
use crate::repo::CheckOutCommitError;
use crate::repo::ReadonlyRepo;
use crate::repo::Repo as _;
use crate::repo::RepoLoader;
use crate::repo::RepoLoaderError;
use crate::repo::RewriteRootCommit;
use crate::signing_factory::SignInitError;
use crate::signing_factory::signer_from_settings;
use crate::store_factories::BackendInitializer;
use crate::store_factories::RepoInitError;
use crate::store_factories::StoreFactories;
use crate::store_factories::StoreInitializers;
use crate::store_factories::StoreLoadError;
use crate::store_factories::read_store_type;
use crate::transaction::TransactionCommitError;

/// Error from initializing a workspace.
#[derive(Error, Debug)]
pub enum WorkspaceInitError {
    #[error("Cannot initialize kk in a directory containing .git.")]
    GitWorkingDirectory,
    /// The `.jj/` directory already exists.
    #[error("The destination repo ({0}) already exists")]
    DestinationExists(PathBuf),
    /// The path to the repo could not be encoded.
    #[error("Repo path could not be encoded")]
    EncodeRepoPath(#[source] BadPathEncoding),
    /// Failed to check out the root commit in the new workspace.
    #[error(transparent)]
    CheckOutCommit(#[from] CheckOutCommitError),
    /// Error from the working copy state.
    #[error(transparent)]
    WorkingCopyState(#[from] WorkingCopyStateError),
    /// Error from a file system operation.
    #[error(transparent)]
    Path(#[from] PathError),
    /// Error from the operation heads store.
    #[error(transparent)]
    OpHeadsStore(OpHeadsStoreError),
    /// Error from the workspace store.
    #[error(transparent)]
    WorkspaceStore(#[from] WorkspaceStoreError),
    /// Error from initializing the commit backend.
    #[error(transparent)]
    Backend(#[from] BackendInitError),
    /// Error from initializing the signing backend.
    #[error(transparent)]
    SignInit(#[from] SignInitError),
    /// Failed to commit the transaction adding the workspace.
    #[error(transparent)]
    TransactionCommit(#[from] TransactionCommitError),
}

/// Error from loading a workspace.
#[derive(Error, Debug)]
pub enum WorkspaceLoadError {
    #[error("kk does not support sharing its internal Git store with a Git working directory")]
    GitWorkingDirectory,
    /// The repo the workspace points to does not exist.
    #[error("The repo appears to no longer be at {0}")]
    RepoDoesNotExist(PathBuf),
    /// There is no `.kk/` directory in the given path.
    #[error("There is no kk repo in {0}")]
    NoWorkspaceHere(PathBuf),
    /// Error from loading the repo's stores.
    #[error("Cannot read the repo")]
    StoreLoadError(#[from] StoreLoadError),
    /// The path to the repo could not be decoded.
    #[error("Repo path could not be decoded")]
    DecodeRepoPath(#[source] BadPathEncoding),
    /// Error from the working copy state.
    #[error(transparent)]
    WorkingCopyState(#[from] WorkingCopyStateError),
    /// Error from a file system operation.
    #[error(transparent)]
    Path(#[from] PathError),
}

pub const METADATA_DIR: &str = ".kk";

/// Whether a kk workspace marker exists, including invalid metadata.
pub fn has_workspace_metadata(root: &Path) -> bool {
    workspace_metadata_dir(root).symlink_metadata().is_ok()
}

/// Returns the metadata directory for a kk workspace.
pub fn workspace_metadata_dir(root: &Path) -> PathBuf {
    root.join(METADATA_DIR)
}

/// The combination of a repo and a working copy.
///
/// Represents the combination of a repo and working copy, i.e. what's typically
/// the .kk/ directory and its parent. See
/// <https://github.com/jj-vcs/jj/blob/main/docs/working-copy.md#workspaces>
/// for more information.
pub struct Workspace {
    // Path to the workspace root (typically the parent of a .kk/ directory), which is where
    // working copy files live.
    workspace_root: PathBuf,
    metadata_dir: PathBuf,
    repo_path: PathBuf,
    repo_loader: RepoLoader,
    working_copy: Box<dyn WorkingCopy>,
}

/// Whether Git metadata is a legacy KK compatibility view.
pub fn has_virtual_git(root: &Path) -> bool {
    is_virtual_git_metadata(&root.join(".git"))
}

/// Recognize legacy views without following symlinks.
pub fn is_virtual_git_metadata(metadata: &Path) -> bool {
    if !metadata.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return false;
    }
    let marker = metadata.join("kk-virtual.toml");
    marker.symlink_metadata().is_ok_and(|m| m.is_file())
}

/// Whether a workspace contains Git metadata.
pub fn has_git_repository(workspace_root: &Path) -> bool {
    let git_path = workspace_root.join(".git");
    if git_path.is_dir() {
        return git_path.join("HEAD").symlink_metadata().is_ok();
    }

    git_path.symlink_metadata().is_ok()
}

fn create_metadata_dir(workspace_root: &Path) -> Result<PathBuf, WorkspaceInitError> {
    // Preserve foreign Jujutsu metadata when initializing a destination.
    for name in [METADATA_DIR, ".jj"] {
        let path = workspace_root.join(name);
        match path.symlink_metadata().context(&path) {
            Ok(_) => return Err(WorkspaceInitError::DestinationExists(path)),
            Err(err) if err.source.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
    }

    let metadata_dir = workspace_metadata_dir(workspace_root);
    match std::fs::create_dir(&metadata_dir).context(&metadata_dir) {
        Ok(()) => Ok(metadata_dir),
        Err(e) if e.source.kind() == io::ErrorKind::AlreadyExists => {
            Err(WorkspaceInitError::DestinationExists(metadata_dir))
        }
        Err(e) => Err(e.into()),
    }
}

/// Adds the workspace to the repo view and initializes its working copy. The
/// operation is attributed to `operation_workspace_name` if given.
async fn init_working_copy(
    repo: &Arc<ReadonlyRepo>,
    workspace_root: &Path,
    metadata_dir: &Path,
    working_copy_factory: &dyn WorkingCopyFactory,
    workspace_name: WorkspaceNameBuf,
    operation_workspace_name: Option<&WorkspaceName>,
) -> Result<(Box<dyn WorkingCopy>, Arc<ReadonlyRepo>), WorkspaceInitError> {
    let working_copy_state_path = metadata_dir.join("working_copy");
    std::fs::create_dir(&working_copy_state_path).context(&working_copy_state_path)?;

    let mut tx = repo.start_transaction();
    if let Some(operation_workspace_name) = operation_workspace_name {
        tx.set_workspace_name(operation_workspace_name);
    }
    tx.repo_mut()
        .check_out(workspace_name.clone(), &repo.store().root_commit().await)
        .await?;
    let repo = tx
        .commit(format!("add workspace '{}'", workspace_name.as_symbol()))
        .await?;

    let working_copy: Box<dyn WorkingCopy> = if let Some(owner) = repo.loader().owner_metadata() {
        use jj_local_util::metadata::ROOT;
        let scope = owner.scope(ROOT, ROOT);
        let database = scope.database_path().map_err(|err| WorkingCopyStateError {
            message: "Failed to locate owner metadata".to_owned(),
            err: err.into(),
        })?;
        let names = crate::managed_workspace_store::ManagedWorkspaceStore::new(
            database.parent().expect("database has a parent").to_owned(),
            scope,
        );
        let id = names.ensure_workspace_id(&workspace_name, None)?;
        let working_copy = crate::local_working_copy::LocalWorkingCopy::init_managed(
            repo.store().clone(),
            workspace_root.to_owned(),
            working_copy_state_path.clone(),
            repo.op_id().clone(),
            workspace_name,
            repo.settings(),
            owner.scope(ROOT, id),
        )?;
        let locator = working_copy_state_path.join("owner");
        fs::write(&locator, id).context(&locator)?;
        Box::new(working_copy)
    } else {
        working_copy_factory.init_working_copy(
            repo.store().clone(),
            workspace_root.to_path_buf(),
            working_copy_state_path.clone(),
            repo.op_id().clone(),
            workspace_name,
            repo.settings(),
        )?
    };
    let working_copy_type_path = working_copy_state_path.join("type");
    fs::write(&working_copy_type_path, working_copy.name()).context(&working_copy_type_path)?;
    Ok((working_copy, repo))
}

impl Workspace {
    /// Bootstraps the complete owner format in one metadata publication. This
    /// explicit entry point is used before switching the default CLI format.
    #[cfg(feature = "git")]
    pub async fn init_owned_internal_git(
        settings: &UserSettings,
        workspace_root: &Path,
        workspace_name: &WorkspaceName,
        hash: gix::hash::Kind,
        factories: &StoreFactories,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        let metadata_dir = create_metadata_dir(workspace_root)?;
        async {
            let repository = metadata_dir.join("repo");
            fs::create_dir(&repository).context(&repository)?;
            let repo = ReadonlyRepo::init_owned_git(settings, &repository, hash, factories)
                .await
                .map_err(|err| match err {
                    RepoInitError::Backend(err) => WorkspaceInitError::Backend(err),
                    RepoInitError::OpHeadsStore(err) => WorkspaceInitError::OpHeadsStore(err),
                    RepoInitError::Path(err) => WorkspaceInitError::Path(err),
                })?;
            let (working_copy, repo) = init_working_copy(
                &repo,
                workspace_root,
                &metadata_dir,
                default_working_copy_factory().as_ref(),
                workspace_name.to_owned(),
                None,
            )
            .await?;
            let workspace = Self::new(
                workspace_root,
                metadata_dir.clone(),
                repository,
                working_copy,
                repo.loader().clone(),
            )?;
            repo.loader()
                .workspace_store()
                .add(workspace_name, workspace.workspace_root())?;
            let owner = repo.loader().owner_metadata().expect("owner initializer");
            owner.commit().map_err(BackendInitError::new)?;
            Ok((workspace, repo))
        }
        .await
        .inspect_err(|_| {
            fs::remove_dir_all(&metadata_dir).ok();
        })
    }

    /// Creates a workspace from its parts, canonicalizing `workspace_root`.
    pub fn new(
        workspace_root: &Path,
        metadata_dir: PathBuf,
        repo_path: PathBuf,
        working_copy: Box<dyn WorkingCopy>,
        repo_loader: RepoLoader,
    ) -> Result<Self, PathError> {
        let workspace_root = file_util::canonicalize(workspace_root).context(workspace_root)?;
        let metadata_dir = file_util::canonicalize(&metadata_dir).context(&metadata_dir)?;
        Ok(Self::new_no_canonicalize(
            workspace_root,
            metadata_dir,
            repo_path,
            working_copy,
            repo_loader,
        ))
    }

    /// Creates a workspace from its parts without canonicalizing
    /// `workspace_root`.
    pub fn new_no_canonicalize(
        workspace_root: PathBuf,
        metadata_dir: PathBuf,
        repo_path: PathBuf,
        working_copy: Box<dyn WorkingCopy>,
        repo_loader: RepoLoader,
    ) -> Self {
        Self {
            workspace_root,
            metadata_dir,
            repo_path,
            repo_loader,
            working_copy,
        }
    }

    /// Initializes a workspace with a new repo using the
    /// [`SimpleBackend`](jj_simple_stores::simple_backend::SimpleBackend).
    pub async fn init_simple(
        user_settings: &UserSettings,
        workspace_root: &Path,
        workspace_name: &WorkspaceName,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        let signer = signer_from_settings(user_settings)?;
        Self::init_with_backend(
            user_settings,
            workspace_root,
            workspace_name,
            default_backend_initializer(),
            signer,
        )
        .await
    }

    /// Initializes a workspace with a new Git backend and bare Git repo in
    /// `.kk/repo/store/git`.
    #[cfg(feature = "git")]
    pub async fn init_internal_git(
        user_settings: &UserSettings,
        workspace_root: &Path,
        workspace_name: &WorkspaceName,
        object_hash: gix::hash::Kind,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        let backend_initializer = git_backend_initializer(|git_settings, store_path| {
            GitBackend::init_internal(git_settings, store_path, object_hash)
        });
        let signer = signer_from_settings(user_settings)?;
        Self::init_with_backend(
            user_settings,
            workspace_root,
            workspace_name,
            &backend_initializer,
            signer,
        )
        .await
    }

    /// Initializes shared internal Git storage without registering a working copy.
    #[cfg(feature = "git")]
    pub async fn init_internal_git_repository(
        user_settings: &UserSettings,
        repository_path: &Path,
        object_hash: gix::hash::Kind,
    ) -> Result<Arc<ReadonlyRepo>, WorkspaceInitError> {
        let backend = git_backend_initializer(|settings, store_path| {
            GitBackend::init_internal(settings, store_path, object_hash)
        });
        fs::create_dir(repository_path).context(repository_path)?;
        StoreInitializers {
            backend: &backend,
            ..default_store_initializers()
        }
        .init_repo(user_settings, repository_path, signer_from_settings(user_settings)?)
        .await
        .map_err(|err| match err {
            RepoInitError::Backend(err) => WorkspaceInitError::Backend(err),
            RepoInitError::OpHeadsStore(err) => WorkspaceInitError::OpHeadsStore(err),
            RepoInitError::Path(err) => WorkspaceInitError::Path(err),
        })
    }

    pub async fn init_with_factories(
        user_settings: &UserSettings,
        workspace_root: &Path,
        workspace_name: &WorkspaceName,
        store_initializers: &StoreInitializers<'_>,
        signer: Signer,
        working_copy_factory: &dyn WorkingCopyFactory,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        Self::init_with_factories_at_repo(
            user_settings,
            workspace_root,
            None,
            workspace_name,
            store_initializers,
            signer,
            working_copy_factory,
        )
        .await
    }

    async fn init_with_factories_at_repo(
        user_settings: &UserSettings,
        workspace_root: &Path,
        repository_path: Option<&Path>,
        workspace_name: &WorkspaceName,
        store_initializers: &StoreInitializers<'_>,
        signer: Signer,
        working_copy_factory: &dyn WorkingCopyFactory,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        let metadata_dir = create_metadata_dir(workspace_root)?;
        let repo_dir = repository_path
            .map(Path::to_owned)
            .unwrap_or_else(|| metadata_dir.join("repo"));
        let mut repository_created = false;
        async {
            std::fs::create_dir(&repo_dir).context(&repo_dir)?;
            repository_created = true;
            let repo = store_initializers
                .init_repo(user_settings, &repo_dir, signer)
                .await
                .map_err(|repo_init_err| match repo_init_err {
                    RepoInitError::Backend(err) => WorkspaceInitError::Backend(err),
                    RepoInitError::OpHeadsStore(err) => WorkspaceInitError::OpHeadsStore(err),
                    RepoInitError::Path(err) => WorkspaceInitError::Path(err),
                })?;
            if repository_path.is_some() {
                let pointer = file_util::relative_path(&metadata_dir, &repo_dir);
                let pointer = file_util::slash_path(&pointer);
                fs::write(
                    metadata_dir.join("repo"),
                    file_util::path_to_bytes(&pointer)
                        .map_err(WorkspaceInitError::EncodeRepoPath)?,
                )
                .context(metadata_dir.join("repo"))?;
            }
            let (working_copy, repo) = init_working_copy(
                &repo,
                workspace_root,
                &metadata_dir,
                working_copy_factory,
                workspace_name.to_owned(),
                None,
            )
            .await?;
            let repo_loader = repo.loader().clone();
            let repo_dir = file_util::canonicalize(&repo_dir).context(&repo_dir)?;
            let workspace = Self::new(
                workspace_root,
                metadata_dir.clone(),
                repo_dir,
                working_copy,
                repo_loader,
            )?;
            repo.loader()
                .workspace_store()
                .add(workspace.workspace_name(), workspace.workspace_root())?;
            Ok((workspace, repo))
        }
        .await
        .inspect_err(|_err| {
            std::fs::remove_dir_all(metadata_dir).ok();
            if repository_path.is_some() && repository_created {
                std::fs::remove_dir_all(&repo_dir).ok();
            }
        })
    }

    /// Initializes a workspace with a new repo using the given backend and the
    /// default stores and working copy.
    pub async fn init_with_backend(
        user_settings: &UserSettings,
        workspace_root: &Path,
        workspace_name: &WorkspaceName,
        backend_initializer: &BackendInitializer<'_>,
        signer: Signer,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        Self::init_with_factories(
            user_settings,
            workspace_root,
            workspace_name,
            &StoreInitializers {
                backend: backend_initializer,
                ..default_store_initializers()
            },
            signer,
            &*default_working_copy_factory(),
        )
        .await
    }

    /// Initializes a new workspace at `workspace_root` that shares the existing
    /// repo at `repo_path`.
    pub async fn init_workspace_with_existing_repo(
        workspace_root: &Path,
        repo_path: &Path,
        repo: &Arc<ReadonlyRepo>,
        working_copy_factory: &dyn WorkingCopyFactory,
        workspace_name: WorkspaceNameBuf,
        operation_workspace_name: Option<&WorkspaceName>,
    ) -> Result<(Self, Arc<ReadonlyRepo>), WorkspaceInitError> {
        let metadata_dir = create_metadata_dir(workspace_root)?;

        let repo_dir = file_util::canonicalize(repo_path).context(repo_path)?;
        let metadata_dir_abs = file_util::canonicalize(&metadata_dir).context(&metadata_dir)?;
        let path_to_store = file_util::relative_path(&metadata_dir_abs, &repo_dir);
        let path_to_store = if path_to_store.is_relative() {
            file_util::slash_path(&path_to_store).into_owned()
        } else {
            path_to_store
        };
        let repo_dir_bytes =
            file_util::path_to_bytes(&path_to_store).map_err(WorkspaceInitError::EncodeRepoPath)?;
        let repo_file_path = metadata_dir.join("repo");
        fs::write(&repo_file_path, repo_dir_bytes).context(&repo_file_path)?;

        let workspace_store = repo.loader().workspace_store();
        let (working_copy, repo) = init_working_copy(
            repo,
            workspace_root,
            &metadata_dir,
            working_copy_factory,
            workspace_name,
            operation_workspace_name,
        )
        .await?;
        let workspace = Self::new(
            workspace_root,
            metadata_dir,
            repo_dir,
            working_copy,
            repo.loader().clone(),
        )?;
        workspace_store.add(workspace.workspace_name(), workspace.workspace_root())?;
        Ok((workspace, repo))
    }

    /// Recreates local metadata for a registered workspace without creating a revision or operation.
    ///
    /// The caller materializes its recorded working-copy commit with `check_out`.
    pub async fn init_recorded_workspace(
        workspace_root: &Path,
        repo_path: &Path,
        repo: &Arc<ReadonlyRepo>,
        working_copy_factory: &dyn WorkingCopyFactory,
        workspace_name: WorkspaceNameBuf,
    ) -> Result<Self, WorkspaceInitError> {
        let metadata_dir = create_metadata_dir(workspace_root)?;
        let repo_dir = file_util::canonicalize(repo_path).context(repo_path)?;
        let pointer = file_util::relative_path(&metadata_dir, &repo_dir);
        let pointer = file_util::slash_path(&pointer);
        fs::write(
            metadata_dir.join("repo"),
            file_util::path_to_bytes(&pointer).map_err(WorkspaceInitError::EncodeRepoPath)?,
        )
        .context(metadata_dir.join("repo"))?;
        let state_path = metadata_dir.join("working_copy");
        fs::create_dir(&state_path).context(&state_path)?;
        let working_copy = working_copy_factory.init_working_copy(
            repo.store().clone(),
            workspace_root.to_owned(),
            state_path.clone(),
            repo.op_id().clone(),
            workspace_name,
            repo.settings(),
        )?;
        fs::write(state_path.join("type"), working_copy.name()).context(state_path.join("type"))?;
        let workspace = Self::new(
            workspace_root,
            metadata_dir,
            repo_dir.clone(),
            working_copy,
            repo.loader().clone(),
        )?;
        repo.loader()
            .workspace_store()
            .add(workspace.workspace_name(), workspace_root)?;
        Ok(workspace)
    }

    /// Loads existing working-copy metadata against an explicitly selected repo.
    ///
    /// This bypasses `.kk/repo` so that a broken pointer can be repaired. The
    /// caller must verify the working copy's operation in the selected repo
    /// before updating either its registration or its pointer.
    pub fn load_for_repair(
        user_settings: &UserSettings,
        workspace_root: &Path,
        repo_path: &Path,
        store_factories: &StoreFactories,
        working_copy_factories: &WorkingCopyFactories,
    ) -> Result<Self, WorkspaceLoadError> {
        let workspace_root = dunce::canonicalize(workspace_root).context(workspace_root)?;
        let metadata_dir = workspace_metadata_dir(&workspace_root);
        let metadata = fs::symlink_metadata(&metadata_dir).context(&metadata_dir)?;
        if !metadata.is_dir() {
            return Err(WorkspaceLoadError::NoWorkspaceHere(workspace_root));
        }
        let repo_path = dunce::canonicalize(repo_path).context(repo_path)?;
        let loader = DefaultWorkspaceLoader {
            working_copy_state_path: metadata_dir.join("working_copy"),
            workspace_root,
            metadata_dir,
            repo_path,
        };
        loader.load(user_settings, store_factories, working_copy_factories)
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn metadata_dir(&self) -> &Path {
        &self.metadata_dir
    }


    /// Returns the name of this workspace.
    pub fn workspace_name(&self) -> &WorkspaceName {
        self.working_copy.workspace_name()
    }

    /// Returns the path to the repo directory (typically `.jj/repo/`).
    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    /// Returns the loader for the repo.
    pub fn repo_loader(&self) -> &RepoLoader {
        &self.repo_loader
    }

    /// Settings for this workspace.
    pub fn settings(&self) -> &UserSettings {
        self.repo_loader.settings()
    }

    /// Returns the working copy.
    pub fn working_copy(&self) -> &dyn WorkingCopy {
        self.working_copy.as_ref()
    }

    /// Loads the repo at the current operation head(s).
    pub async fn load_at_head(&self) -> Result<Arc<ReadonlyRepo>, RepoLoaderError> {
        self.repo_loader()
            .load_at_head(Some(self.workspace_name()))
            .await
    }

    /// Loads the repo at the given operation.
    pub async fn load_at(&self, op: &Operation) -> Result<Arc<ReadonlyRepo>, RepoLoaderError> {
        self.repo_loader().load_at(op).await
    }

    /// Locks the working copy and returns a [`LockedWorkspace`] for mutating it.
    pub async fn start_working_copy_mutation(
        &mut self,
    ) -> Result<LockedWorkspace<'_>, WorkingCopyStateError> {
        let locked_wc = self.working_copy.start_mutation().await?;
        Ok(LockedWorkspace::new(self, locked_wc))
    }

    /// Checks out `commit` in the working copy and records `operation_id` as
    /// the working copy's operation.
    ///
    /// If `old_tree` is given and doesn't match the tree currently recorded
    /// in the working copy, [`CheckoutError::ConcurrentCheckout`] is returned.
    pub async fn check_out(
        &mut self,
        operation_id: OperationId,
        old_tree: Option<&MergedTree>,
        commit: &Commit,
    ) -> Result<CheckoutStats, CheckoutError> {
        let mut locked_ws = self.start_working_copy_mutation().await?;
        // Check if the current working-copy commit has changed on disk compared to what
        // the caller expected. It's safe to check out another commit
        // regardless, but it's probably not what  the caller wanted, so we let
        // them know.
        if let Some(old_tree) = old_tree
            && old_tree.tree_ids_and_labels()
                != locked_ws.locked_wc().old_tree().tree_ids_and_labels()
        {
            return Err(CheckoutError::ConcurrentCheckout);
        }
        let stats = locked_ws.locked_wc().check_out(commit).await?;
        locked_ws
            .finish(operation_id)
            .await
            .map_err(|err| CheckoutError::Other {
                message: "Failed to save the working copy state".to_string(),
                err: err.into(),
            })?;
        Ok(stats)
    }
}

/// A [`Workspace`] whose working copy is locked for mutation.
pub struct LockedWorkspace<'a> {
    base: &'a mut Workspace,
    locked_wc: Box<dyn LockedWorkingCopy>,
}

impl<'a> LockedWorkspace<'a> {
    /// Wraps a mutation acquired from this workspace's working copy.
    pub fn new(base: &'a mut Workspace, locked_wc: Box<dyn LockedWorkingCopy>) -> Self {
        Self { base, locked_wc }
    }
}

impl LockedWorkspace<'_> {
    /// Returns the locked working copy.
    pub fn locked_wc(&mut self) -> &mut dyn LockedWorkingCopy {
        self.locked_wc.as_mut()
    }

    /// Saves the working copy state with `operation_id` and releases the lock.
    pub async fn finish(self, operation_id: OperationId) -> Result<(), WorkingCopyStateError> {
        let new_wc = self.locked_wc.finish(operation_id).await?;
        self.base.working_copy = new_wc;
        Ok(())
    }
}

/// Factory for building [`WorkspaceLoader`]s given the workspace root.
pub trait WorkspaceLoaderFactory {
    /// Creates a [`WorkspaceLoader`] for the workspace at `workspace_root`.
    fn create(&self, workspace_root: &Path)
    -> Result<Box<dyn WorkspaceLoader>, WorkspaceLoadError>;
}

/// Returns the factory for the working-copy type used by the workspace.
pub fn get_working_copy_factory<'a>(
    workspace_loader: &dyn WorkspaceLoader,
    working_copy_factories: &'a WorkingCopyFactories,
) -> Result<&'a dyn WorkingCopyFactory, StoreLoadError> {
    let working_copy_type = workspace_loader.get_working_copy_type()?;

    // Owner-managed workspace initialization binds the local implementation to
    // its owner scope in init_working_copy(). Existing copies load separately.
    let factory_type =
        if working_copy_type == crate::local_working_copy::LocalWorkingCopy::MANAGED_NAME {
            crate::local_working_copy::LocalWorkingCopy::NAME
        } else {
            &working_copy_type
        };
    get_working_copy_factory_by_type(factory_type, working_copy_factories)
}

fn get_working_copy_factory_by_type<'a>(
    working_copy_type: &str,
    working_copy_factories: &'a WorkingCopyFactories,
) -> Result<&'a dyn WorkingCopyFactory, StoreLoadError> {
    if let Some(factory) = working_copy_factories.get(working_copy_type) {
        Ok(factory.as_ref())
    } else {
        Err(StoreLoadError::UnsupportedType {
            store: "working copy",
            store_type: working_copy_type.to_owned(),
        })
    }
}

/// Loader assigned to a specific workspace root that knows how to load a
/// [`Workspace`] object for that path.
pub trait WorkspaceLoader {
    /// Returns the root of the workspace to be loaded.
    fn workspace_root(&self) -> &Path;

    fn metadata_dir(&self) -> &Path;

    // The path to the repo/ dir for this Workspace.

    /// Returns the path to the `repo/` directory for this workspace.
    fn repo_path(&self) -> &Path;

    /// Loads the workspace with the provided factories.
    fn load(
        &self,
        user_settings: &UserSettings,
        store_factories: &StoreFactories,
        working_copy_factories: &WorkingCopyFactories,
    ) -> Result<Workspace, WorkspaceLoadError>;

    /// Allows owner snapshot recovery while loading a receiver.
    /// The caller must hold the repository's exclusive maintenance lock.
    fn load_for_snapshot_import(
        &self,
        user_settings: &UserSettings,
        store_factories: &StoreFactories,
        working_copy_factories: &WorkingCopyFactories,
    ) -> Result<Workspace, WorkspaceLoadError> {
        self.load(user_settings, store_factories, working_copy_factories)
    }

    /// Allows an explicit shallow retry to restore its staged owner metadata.
    /// The caller must hold the exclusive maintenance lock. Preview must pass false.
    fn load_for_shallow(
        &self,
        user_settings: &UserSettings,
        store_factories: &StoreFactories,
        working_copy_factories: &WorkingCopyFactories,
        _resume: bool,
    ) -> Result<Workspace, WorkspaceLoadError> {
        self.load(user_settings, store_factories, working_copy_factories)
    }

    /// Returns the type identifier of the [`WorkingCopy`] in this workspace.
    fn get_working_copy_type(&self) -> Result<String, StoreLoadError>;
}

/// Creates loaders for workspaces stored in the default on-disk format.
pub struct DefaultWorkspaceLoaderFactory;

impl WorkspaceLoaderFactory for DefaultWorkspaceLoaderFactory {
    fn create(
        &self,
        workspace_root: &Path,
    ) -> Result<Box<dyn WorkspaceLoader>, WorkspaceLoadError> {
        Ok(Box::new(DefaultWorkspaceLoader::new(workspace_root)?))
    }
}

/// Helps create a `Workspace` instance by reading `.kk/repo/` and
/// `.kk/working_copy/` from the file system.
#[derive(Clone, Debug)]
struct DefaultWorkspaceLoader {
    workspace_root: PathBuf,
    metadata_dir: PathBuf,
    repo_path: PathBuf,
    working_copy_state_path: PathBuf,
}

/// Map from working-copy type names to their factories.
pub type WorkingCopyFactories = HashMap<String, Box<dyn WorkingCopyFactory>>;

impl DefaultWorkspaceLoader {
    pub fn new(workspace_root: &Path) -> Result<Self, WorkspaceLoadError> {
        let metadata_dir = workspace_metadata_dir(workspace_root);
        if !metadata_dir.is_dir() {
            return Err(WorkspaceLoadError::NoWorkspaceHere(
                workspace_root.to_owned(),
            ));
        }
        let mut repo_dir = metadata_dir.join("repo");
        // If .kk/repo is a file, then we interpret its contents as a relative path to
        // the actual repo directory (typically in another workspace).
        if repo_dir.is_file() {
            let buf = fs::read(&repo_dir).context(&repo_dir)?;
            let repo_path =
                file_util::path_from_bytes(&buf).map_err(WorkspaceLoadError::DecodeRepoPath)?;
            repo_dir = file_util::canonicalize(metadata_dir.join(repo_path)).context(repo_path)?;
            if !repo_dir.is_dir() {
                return Err(WorkspaceLoadError::RepoDoesNotExist(repo_dir));
            }
        }
        let working_copy_state_path = metadata_dir.join("working_copy");
        Ok(Self {
            workspace_root: workspace_root.to_owned(),
            metadata_dir,
            repo_path: repo_dir,
            working_copy_state_path,
        })
    }

    fn load_impl(
        &self,
        user_settings: &UserSettings,
        store_factories: &StoreFactories,
        working_copy_factories: &WorkingCopyFactories,
        _allow_snapshot_recovery: bool,
        _shallow_recovery: Option<bool>,
    ) -> Result<Workspace, WorkspaceLoadError> {
        #[cfg(feature = "git")]
        if crate::migration::is_incomplete(&self.repo_path) {
            return Err(WorkspaceLoadError::Path(crate::file_util::PathError {
                path: self.repo_path.join("migration"),
                source: std::io::Error::other(
                    "Repository migration is incomplete; run kk migrate to recover it.",
                ),
            }));
        }

        let repo_loader = store_factories.load_repo(user_settings, &self.repo_path)?;
        #[cfg(feature = "git")]
        if let Ok(backend) = crate::git::get_git_backend(repo_loader.store())
            && let Some(common) =
                jj_git_backend::metadata::common_dir(&self.workspace_root.join(".git"))
            && common == backend.git_repo_path()
        {
            return Err(WorkspaceLoadError::GitWorkingDirectory);
        }
        #[cfg(feature = "git")]
        if let Some(owner) = repo_loader.owner_metadata() {
            let recovery_error =
                |err: Box<dyn std::error::Error + Send + Sync>| WorkingCopyStateError {
                    message: "Failed to recover owner filesystem operation".to_owned(),
                    err,
                };
            let pending = owner
                .pending_preparation()
                .map_err(|err| recovery_error(err.into()))?;
            let snapshot_import = pending.is_some()
                && crate::bundle::snapshot::is_owner_import_pending(owner)
                    .map_err(|err| recovery_error(err.into()))?;
            let module_shallow = pending.is_some()
                && crate::submodule::managed_shallow::is_pending(owner)
                    .map_err(|err| recovery_error(err.into()))?;
            let shallow = module_shallow
                || (pending.is_some()
                    && crate::shallow::owner_journal(owner)
                        .map_err(|err| recovery_error(err.into()))?
                        .is_some());
            if pending.is_some() && !shallow && _shallow_recovery == Some(false) {
                return Err(recovery_error(
                    std::io::Error::other(
                        "Cannot preview shallow maintenance during a pending owner operation",
                    )
                    .into(),
                )
                .into());
            }
            if shallow && _shallow_recovery != Some(true) {
                let message = if _shallow_recovery == Some(false) {
                    "Cannot preview interrupted shallow maintenance; run `kk shallow` to resume"
                } else {
                    "Interrupted shallow maintenance; run `kk shallow` to resume"
                };
                return Err(recovery_error(std::io::Error::other(message).into()).into());
            }
            if shallow && !owner.has_pending_changes() {
                if module_shallow {
                    crate::submodule::managed_shallow::resume(owner)
                        .map_err(|err| recovery_error(err.into()))?;
                } else {
                    crate::shallow::resume_owner_shallow(&self.repo_path, owner)
                        .map_err(|err| recovery_error(err.into()))?;
                }
            }
            if snapshot_import && !_allow_snapshot_recovery {
                return Err(recovery_error(
                    std::io::Error::other(
                        "Interrupted snapshot import; retry bundle apply or bundle sync to resume",
                    )
                    .into(),
                )
                .into());
            }
            if pending.is_some() && !shallow && !(snapshot_import && owner.has_pending_changes()) {
                if snapshot_import {
                    pollster::block_on(crate::bundle::snapshot::recover_owner_import(
                        &self.repo_path,
                        &repo_loader,
                        user_settings,
                        store_factories,
                    ))
                    .map_err(|err| recovery_error(err.into()))?;
                } else if crate::submodule::managed_adoption::transfer::NativeTransfer::is_pending(
                    owner,
                )
                .map_err(|err| recovery_error(err.into()))?
                {
                    if let Some(transfer) =
                        crate::submodule::managed_adoption::transfer::NativeTransfer::resume(
                            owner.clone(),
                        )
                        .map_err(|err| recovery_error(err.into()))?
                    {
                        pollster::block_on(transfer.finish(user_settings, &repo_loader))
                            .map_err(|err| recovery_error(err.into()))?;
                    }
                } else if crate::submodule::managed_update::ManagedModuleUpdate::is_pending(owner)
                    .map_err(|err| recovery_error(err.into()))?
                {
                    let locator = std::fs::read(self.workspace_root.join(".kk/working_copy/owner"))
                        .map_err(|err| recovery_error(err.into()))?;
                    let workspace_id = locator.as_slice().try_into().map_err(|_| {
                        recovery_error(
                            std::io::Error::other("Invalid owner workspace identity").into(),
                        )
                    })?;
                    let mut operation =
                        crate::submodule::managed_update::ManagedModuleUpdate::lock(
                            &self.workspace_root,
                            self.repo_path.clone(),
                            workspace_id,
                            owner.clone(),
                        )
                        .map_err(|err| recovery_error(err.into()))?;
                    if operation
                        .resume()
                        .map_err(|err| recovery_error(err.into()))?
                    {
                        pollster::block_on(operation.recover_owner(user_settings, &repo_loader))
                            .map_err(|err| recovery_error(err.into()))?;
                        operation
                            .publish()
                            .map_err(|err| recovery_error(err.into()))?;
                    }
                } else {
                    let root = if crate::submodule::managed_filesystem::ManagedFilesystem::is_store_retirement_pending(owner)
                        .map_err(|err| recovery_error(err.into()))?
                    {
                        &self.repo_path
                    } else {
                        &self.workspace_root
                    };
                    let mut operation =
                        crate::submodule::managed_filesystem::ManagedFilesystem::lock(
                            root,
                            owner.clone(),
                        )
                        .map_err(|err| recovery_error(err.into()))?;
                    if operation
                        .resume()
                        .map_err(|err| recovery_error(err.into()))?
                    {
                        operation
                            .apply()
                            .map_err(|err| recovery_error(err.into()))?;
                        operation
                            .publish()
                            .map_err(|err| recovery_error(err.into()))?;
                    }
                }
                owner
                    .refresh_read_view()
                    .map_err(|err| recovery_error(err.into()))?;
            }
        }
        let working_copy_type = self.get_working_copy_type()?;
        let working_copy: Box<dyn WorkingCopy> = if working_copy_type
            == crate::local_working_copy::LocalWorkingCopy::MANAGED_NAME
        {
            use crate::local_working_copy::LocalWorkingCopy;
            use crate::managed_workspace_store::ManagedWorkspaceStore;
            use jj_local_util::metadata::Identity;
            use jj_local_util::metadata::ROOT;

            let invalid = |message: &str| WorkingCopyStateError {
                message: "Failed to load owner working copy".to_owned(),
                err: std::io::Error::new(std::io::ErrorKind::InvalidData, message).into(),
            };
            let owner = repo_loader
                .owner_metadata()
                .ok_or_else(|| invalid("Owner repository metadata is missing"))?;
            let locator = self.working_copy_state_path.join("owner");
            let bytes = fs::read(&locator).context(&locator)?;
            let id: Identity = bytes
                .as_slice()
                .try_into()
                .map_err(|_| invalid("Invalid owner workspace locator"))?;
            let names = ManagedWorkspaceStore::new(self.repo_path.clone(), owner.scope(ROOT, ROOT));
            let name = names
                .workspace_name(id)
                .map_err(|err| WorkingCopyStateError {
                    message: "Failed to resolve owner workspace".to_owned(),
                    err: err.into(),
                })?;
            let working_copy = LocalWorkingCopy::load_managed(
                repo_loader.store().clone(),
                self.workspace_root.clone(),
                self.working_copy_state_path.clone(),
                user_settings,
                owner.scope(ROOT, id),
            )?;
            if working_copy.workspace_name() != name {
                return Err(invalid("Owner checkout and workspace registry disagree").into());
            }
            Box::new(working_copy)
        } else {
            let working_copy_factory =
                get_working_copy_factory_by_type(&working_copy_type, working_copy_factories)?;
            working_copy_factory.load_working_copy(
                repo_loader.store().clone(),
                self.workspace_root.clone(),
                self.working_copy_state_path.clone(),
                user_settings,
            )?
        };
        let workspace = Workspace::new(
            &self.workspace_root,
            self.metadata_dir.clone(),
            self.repo_path.clone(),
            working_copy,
            repo_loader,
        )?;
        Ok(workspace)
    }
}

impl WorkspaceLoader for DefaultWorkspaceLoader {
    fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    fn metadata_dir(&self) -> &Path {
        &self.metadata_dir
    }

    fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    fn load(
        &self,
        user_settings: &UserSettings,
        store_factories: &StoreFactories,
        working_copy_factories: &WorkingCopyFactories,
    ) -> Result<Workspace, WorkspaceLoadError> {
        self.load_impl(
            user_settings,
            store_factories,
            working_copy_factories,
            false,
            None,
        )
    }

    fn load_for_snapshot_import(
        &self,
        user_settings: &UserSettings,
        store_factories: &StoreFactories,
        working_copy_factories: &WorkingCopyFactories,
    ) -> Result<Workspace, WorkspaceLoadError> {
        self.load_impl(
            user_settings,
            store_factories,
            working_copy_factories,
            true,
            None,
        )
    }

    fn load_for_shallow(
        &self,
        user_settings: &UserSettings,
        store_factories: &StoreFactories,
        working_copy_factories: &WorkingCopyFactories,
        resume: bool,
    ) -> Result<Workspace, WorkspaceLoadError> {
        self.load_impl(
            user_settings,
            store_factories,
            working_copy_factories,
            false,
            Some(resume),
        )
    }

    fn get_working_copy_type(&self) -> Result<String, StoreLoadError> {
        read_store_type("working copy", self.working_copy_state_path.join("type"))
    }
}

/// Whether the working copy is stale or not.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkingCopyFreshness {
    /// The working copy isn't stale, and no need to reload the repo.
    Fresh,
    /// The working copy was updated since we loaded the repo. The repo must be
    /// reloaded at the working copy's operation.
    Updated(Box<Operation>),
    /// The working copy is behind the latest operation.
    WorkingCopyStale,
    /// The working copy is a sibling of the latest operation.
    SiblingOperation,
}

impl WorkingCopyFreshness {
    /// Determine the freshness of the provided working copy relative to the
    /// target commit.
    #[instrument(skip_all)]
    pub async fn check_stale(
        locked_wc: &dyn LockedWorkingCopy,
        wc_commit: &Commit,
        repo: &ReadonlyRepo,
    ) -> Result<Self, OpStoreError> {
        // Check if the working copy's operation matches the repo's operation
        if locked_wc.old_operation_id() == repo.op_id() {
            // The working copy isn't stale, and no need to reload the repo.
            Ok(Self::Fresh)
        } else {
            let wc_operation = repo
                .loader()
                .load_operation(locked_wc.old_operation_id())
                .await?;
            let repo_operation = repo.operation();
            let ancestor_ops =
                op_walk::closest_common_ancestors([wc_operation.clone()], [repo_operation.clone()])
                    .await?;
            // TODO: test all operations instead of using only a single common operation
            let ancestor_op = ancestor_ops.into_iter().next().unwrap();
            if ancestor_op.id() == repo_operation.id() {
                // The working copy was updated since we loaded the repo. The repo must be
                // reloaded at the working copy's operation.
                Ok(Self::Updated(Box::new(wc_operation)))
            } else if ancestor_op.id() == wc_operation.id() {
                // The working copy was not updated when some repo operation committed,
                // meaning that it's stale compared to the repo view.
                if locked_wc.old_tree().tree_ids_and_labels()
                    == wc_commit.tree().tree_ids_and_labels()
                {
                    // The working copy doesn't require any changes
                    Ok(Self::Fresh)
                } else {
                    Ok(Self::WorkingCopyStale)
                }
            } else {
                Ok(Self::SiblingOperation)
            }
        }
    }
}

/// An error while recovering a stale working copy.
#[derive(Debug, Error)]
pub enum RecoverWorkspaceError {
    /// Backend error.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// Error during checkout.
    #[error(transparent)]
    Reset(#[from] ResetError),
    /// Checkout attempted to modify the root commit.
    #[error(transparent)]
    RewriteRootCommit(#[from] RewriteRootCommit),
    /// Error during transaction.
    #[error(transparent)]
    TransactionCommit(#[from] TransactionCommitError),
    /// Working copy commit is missing.
    #[error(r#""{}" doesn't have a working-copy commit"#, .0.as_symbol())]
    WorkspaceMissingWorkingCopy(WorkspaceNameBuf),
}

/// Recover this workspace to its last known checkout.
pub async fn create_and_check_out_recovery_commit(
    locked_wc: &mut dyn LockedWorkingCopy,
    repo: &Arc<ReadonlyRepo>,
    workspace_name: WorkspaceNameBuf,
    description: &str,
) -> Result<(Arc<ReadonlyRepo>, Commit), RecoverWorkspaceError> {
    let mut tx = repo.start_transaction();
    tx.set_workspace_name(&workspace_name);
    let repo_mut = tx.repo_mut();

    let commit_id = repo
        .view()
        .get_wc_commit_id(&workspace_name)
        .ok_or_else(|| {
            RecoverWorkspaceError::WorkspaceMissingWorkingCopy(workspace_name.clone())
        })?;
    let commit = repo.store().get_commit_async(commit_id).await?;
    let new_commit = repo_mut
        .new_commit(vec![commit_id.clone()], commit.tree())
        .set_description(description)
        .write()
        .await?;
    repo_mut.set_wc_commit(workspace_name, new_commit.id().clone())?;

    let repo = tx.commit("recovery commit").await?;
    locked_wc.recover(&new_commit).await?;

    Ok((repo, new_commit))
}
