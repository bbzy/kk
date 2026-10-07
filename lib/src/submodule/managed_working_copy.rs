// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Module snapshots prepared in the owning repository's metadata session.

use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use jj_local_util::metadata::MetadataScope;
use jj_local_util::metadata::ROOT;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::backend::BackendError;
use crate::backend::ChangeId;
use super::managed_state::CheckoutState;
use crate::backend::CommitId;
use crate::commit::Commit;
use crate::commit_builder::DetachedCommitBuilder;
use crate::local_working_copy::TreeState;
use crate::local_working_copy::TreeStateError;
use crate::local_working_copy::TreeStateSettings;
use crate::object_id::ObjectId as _;
use crate::settings::UserSettings;
use crate::store::Store;
use crate::working_copy::CheckoutError;
use crate::working_copy::CheckoutStats;
use crate::working_copy::SnapshotError;
use crate::working_copy::SnapshotOptions;
use crate::working_copy::SnapshotStats;

/// Failure while preparing one module; publication remains the owner's job.
#[derive(Debug, Error)]
pub enum ManagedModuleError {
    /// The module's native Git store could not be opened.
    #[error(transparent)]
    GitLoad(#[from] Box<crate::git_backend::GitBackendLoadError>),
    /// The module's native Git store could not be initialized.
    #[error(transparent)]
    GitInit(#[from] Box<crate::git_backend::GitBackendInitError>),
    /// Module conversion or signing configuration is invalid.
    #[error(transparent)]
    Config(#[from] crate::config::ConfigGetError),
    /// A configured signing backend could not be initialized.
    #[error(transparent)]
    Signing(#[from] crate::signing_factory::SignInitError),
    /// Invalid or inaccessible owner state.
    #[error(transparent)]
    Metadata(#[from] io::Error),
    /// Git object access or commit construction failed.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// Cached file state could not be loaded or prepared.
    #[error(transparent)]
    TreeState(#[from] TreeStateError),
    /// Worktree scanning failed.
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    /// Updating worktree files failed.
    #[error(transparent)]
    Checkout(#[from] CheckoutError),
    /// Restoring metadata after an interrupted update failed.
    #[error(transparent)]
    Recovery(#[from] crate::working_copy::ResetError),
}

#[derive(Eq, PartialEq, Serialize, Deserialize)]
struct ModuleCheckout {
    commit: Vec<u8>,
    owner_change: Option<Vec<u8>>,
    loaded: bool,
    #[serde(default)]
    unloaded_in_place: bool,
}

/// A Git object store and file-state cache, without a KK repo, index or operation.
pub struct ManagedModuleWorkingCopy {
    store: Arc<Store>,
    tree: TreeState,
    scope: MetadataScope,
    checkout: ModuleCheckout,
}

impl ManagedModuleWorkingCopy {
    /// Imports a legacy child's tree and checkout without touching worktree files.
    /// The caller holds the legacy workspace lock, has validated its checkout pin,
    /// and uses a fresh target scope or exact retry. Abort the owner on any error.
    /// Change ownership must be established by the coordinator, not inferred from
    /// the child's independent operation history.
    pub async fn stage_legacy(
        store: &Arc<Store>,
        state_path: &std::path::Path,
        scope: &MetadataScope,
        target: &CommitId,
        owner_change: Option<&ChangeId>,
        loaded: bool,
    ) -> Result<(), ManagedModuleError> {
        let checkout = imported_checkout(store, scope, target, owner_change, loaded).await?;

        TreeState::stage_legacy(state_path, scope)?;
        save_checkout(scope, &checkout)?;
        Ok(())
    }

    /// Converts already imported owner tree records into a module checkout.
    /// The caller has copied the complete workspace namespace into a fresh scope
    /// under the source handoff lock. This does not read or write worktree files.
    /// Abort the owner on failure; publication belongs to the adoption coordinator.
    pub async fn stage_managed(
        store: &Arc<Store>,
        scope: &MetadataScope,
        target: &CommitId,
        owner_change: Option<&ChangeId>,
        loaded: bool,
    ) -> Result<(), ManagedModuleError> {
        let checkout = imported_checkout(store, scope, target, owner_change, loaded).await?;
        crate::local_working_copy::validate_managed_tree_state(scope)?;
        // Preserve equivalent imported bytes, including unknown fields, so the
        // namespace preparation can be retried without an encoding conflict.
        if read_checkout(scope)?.is_none() {
            save_checkout(scope, &checkout)?;
        }
        Ok(())
    }

    /// Prepares a module checkout. The caller must durably record recovery intent
    /// before calling this method, because it writes worktree files.
    pub async fn initialize(
        store: Arc<Store>,
        working_copy: PathBuf,
        cache: PathBuf,
        settings: &TreeStateSettings,
        scope: MetadataScope,
        target: &CommitId,
    ) -> Result<(Self, CheckoutStats), ManagedModuleError> {
        validate_scope(&store, &scope)?;
        Self::check_directory(&working_copy)?;
        if scope
            .record("module-checkout", b"")
            .map_err(io::Error::other)?
            .is_some()
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Module checkout already exists",
            )
            .into());
        }
        let commit = store.get_commit_async(target).await?;
        let mut tree =
            TreeState::init_managed(store.clone(), working_copy, cache, settings, scope.clone())?;
        let stats = tree.check_out(&commit.tree()).await?;
        Self::check_directory(tree.working_copy_path())?;
        tree.save()?;
        let checkout = ModuleCheckout {
            commit: target.to_bytes(),
            owner_change: None,
            loaded: true,
            unloaded_in_place: false,
        };
        save_checkout(&scope, &checkout)?;

        Ok((
            Self {
                store,
                tree,
                scope,
                checkout,
            },
            stats,
        ))
    }

    /// Loads module state through the existing owner session, without a child repo.
    pub fn load(
        store: Arc<Store>,
        working_copy: PathBuf,
        cache: PathBuf,
        settings: &TreeStateSettings,
        scope: MetadataScope,
    ) -> Result<Self, ManagedModuleError> {
        validate_scope(&store, &scope)?;
        Self::check_directory(&working_copy)?;
        let bytes = scope
            .record("module-checkout", b"")
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Module checkout is missing"))?;
        let checkout: ModuleCheckout = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if checkout.commit.len() != store.backend().commit_id_length()
            || checkout
                .owner_change
                .as_ref()
                .is_some_and(|id| id.len() != store.change_id_length())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid module checkout identity",
            )
            .into());
        }
        let tree =
            TreeState::load_managed(store.clone(), working_copy, cache, settings, scope.clone())?;

        Ok(Self {
            store,
            tree,
            scope,
            checkout,
        })
    }

    /// Recreates an explicitly unloaded checkout in a new, empty directory.
    /// Existing cached file rows cannot describe the new files. Preserve change
    /// ownership when restoring the same pin, while rebuilding their stat data.
    pub async fn recreate_missing(
        store: Arc<Store>,
        working_copy: PathBuf,
        cache: PathBuf,
        settings: &TreeStateSettings,
        scope: MetadataScope,
        target: &CommitId,
    ) -> Result<(Self, CheckoutStats), ManagedModuleError> {
        if std::fs::read_dir(&working_copy)?.next().is_some() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Module destination is not empty",
            )
            .into());
        }
        let mut module = Self::load(store.clone(), working_copy, cache, settings, scope)?;
        if module.checkout.loaded {
            return Err(io::Error::other("Cannot recreate an already loaded module").into());
        }
        let owner_change = (module.commit_id() == *target)
            .then(|| module.checkout.owner_change.clone())
            .flatten();
        module.tree.recover(&store.empty_merged_tree()).await?;
        module
            .scope
            .set_record("snapshot-proof", b"", None)
            .map_err(io::Error::other)?;
        let stats = module.check_out(target).await?;
        module.checkout.owner_change = owner_change;
        save_checkout(&module.scope, &module.checkout)?;
        Ok((module, stats))
    }

    /// The currently prepared Git pin, including changes not yet published.
    pub fn commit_id(&self) -> CommitId {
        CommitId::new(self.checkout.commit.clone())
    }

    /// Refuses independent repository metadata in an owner-managed directory.
    /// This also prevents deletion checks from silently ignoring its history.
    pub fn check_directory(directory: &Path) -> io::Result<()> {
        for name in [".kk", ".jj", ".git"] {
            if name == ".git" && crate::workspace::has_virtual_git(directory) {
                continue;
            }
            match directory.join(name).symlink_metadata() {
                Ok(_) => {
                    return Err(io::Error::other(
                        "Module working directory contains independent repository metadata",
                    ));
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Read all checkout fields in one metadata lookup.
    pub fn checkout(scope: &MetadataScope) -> Result<CheckoutState, ManagedModuleError> {
        let Some(record) = read_checkout(scope)? else {
            return Ok(CheckoutState::Uninitialized);
        };
        let pin = CommitId::new(record.commit);
        Ok(if record.loaded {
            CheckoutState::Loaded(pin)
        } else if record.unloaded_in_place {
            CheckoutState::UnloadedInPlace(pin)
        } else {
            CheckoutState::Cached(pin)
        })
    }

    /// Reads the retained pin and load flag together, without file-state rows.
    pub fn checkout_state(
        scope: &MetadataScope,
    ) -> Result<Option<(CommitId, bool)>, ManagedModuleError> {
        Ok(match Self::checkout(scope)? {
            CheckoutState::Uninitialized => None,
            CheckoutState::Loaded(pin) => Some((pin, true)),
            CheckoutState::Cached(pin) | CheckoutState::UnloadedInPlace(pin) => Some((pin, false)),
        })
    }

    /// Reads the active pin without loading file-state rows or a native Git store.
    pub fn loaded_commit(scope: &MetadataScope) -> Result<Option<CommitId>, ManagedModuleError> {
        Ok(Self::checkout_state(scope)?.and_then(|(pin, loaded)| loaded.then_some(pin)))
    }

    /// Decodes a checkout already read in an owner's metadata projection.
    pub fn loaded_commit_from_record(bytes: &[u8]) -> Result<Option<CommitId>, ManagedModuleError> {
        let checkout = decode_checkout(bytes)?;
        Ok(checkout.loaded.then(|| CommitId::new(checkout.commit)))
    }

    /// Reads the retained Git pin even while its working directory is unloaded.
    pub fn saved_commit(scope: &MetadataScope) -> Result<Option<CommitId>, ManagedModuleError> {
        Ok(Self::checkout_state(scope)?.map(|(pin, _)| pin))
    }

    /// Whether the retained checkout has an empty baseline at its logical path.
    pub fn unloaded_in_place(scope: &MetadataScope) -> Result<bool, ManagedModuleError> {
        Ok(matches!(
            Self::checkout(scope)?,
            CheckoutState::UnloadedInPlace(_)
        ))
    }

    /// Stages load/unload state without discarding the saved tree or Git pin.
    pub fn set_loaded(scope: &MetadataScope, loaded: bool) -> Result<(), ManagedModuleError> {
        let bytes = scope
            .record("module-checkout", b"")
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "Module checkout is missing"))?;
        let mut checkout: ModuleCheckout =
            serde_json::from_slice(&bytes).map_err(io::Error::other)?;
        if checkout.loaded != loaded {
            scope
                .set_record("snapshot-proof", b"", None)
                .map_err(io::Error::other)?;
        }
        checkout.loaded = loaded;
        checkout.unloaded_in_place = false;
        save_checkout(scope, &checkout)?;
        Ok(())
    }

    /// Stages the intended pin while retaining the old file-state baseline for
    /// incremental checkout. The owner checkpoints recovery before writing files.
    pub fn prepare_pin(scope: &MetadataScope, target: &CommitId) -> Result<(), ManagedModuleError> {
        let mut checkout =
            read_checkout(scope)?.ok_or_else(|| io::Error::other("Module checkout is missing"))?;
        if target.as_bytes().len() != checkout.commit.len()
            || target.as_bytes().iter().all(|byte| *byte == 0)
        {
            return Err(io::Error::other("Invalid module checkout target").into());
        }
        scope
            .set_record("snapshot-proof", b"", None)
            .map_err(io::Error::other)?;
        checkout.commit = target.to_bytes();
        checkout.owner_change = None;
        save_checkout(scope, &checkout)?;
        Ok(())
    }

    /// Prepares another Git pin after the owner checkpoints filesystem recovery.
    pub async fn check_out(
        &mut self,
        target: &CommitId,
    ) -> Result<CheckoutStats, ManagedModuleError> {
        Ok(self.check_out_with_coverage(target, false).await?.0)
    }

    pub(super) async fn check_out_with_coverage(
        &mut self,
        target: &CommitId,
        preserve: bool,
    ) -> Result<(CheckoutStats, bool), ManagedModuleError> {
        let commit = self.store.get_commit_async(target).await?;
        let result = self
            .tree
            .check_out_with_coverage(&commit.tree(), preserve)
            .await?;
        self.tree.save()?;
        self.checkout.commit = target.to_bytes();
        self.checkout.owner_change = None;
        self.checkout.loaded = true;
        self.checkout.unloaded_in_place = false;
        save_checkout(&self.scope, &self.checkout)?;
        Ok(result)
    }

    /// Clears the tracked checkout while retaining the last native Git pin.
    pub(super) async fn check_out_empty(
        &mut self,
        recover: bool,
    ) -> Result<CheckoutStats, ManagedModuleError> {
        let empty = self.store.empty_merged_tree();
        let stats = if recover {
            self.tree.recover(&empty).await?;
            CheckoutStats::default()
        } else {
            self.tree.check_out(&empty).await?
        };
        self.tree.save()?;
        self.scope
            .set_record("snapshot-proof", b"", None)
            .map_err(io::Error::other)?;
        self.checkout.loaded = false;
        self.checkout.unloaded_in_place = true;
        save_checkout(&self.scope, &self.checkout)?;
        Ok(stats)
    }

    /// Materializes cached LFS contents without changing the module's pin.
    pub async fn checkout_cached_lfs(
        &mut self,
        matcher: &dyn crate::matchers::Matcher,
    ) -> Result<CheckoutStats, ManagedModuleError> {
        let (stats, changed) = self.tree.checkout_lfs(matcher, true).await?;
        if changed {
            self.tree.save()?;
        }

        Ok(stats)
    }

    /// Restores the intended baseline after an interrupted checkout, preserving
    /// every working file. A subsequent full snapshot records partial writes and
    /// user edits as local changes instead of replaying writes over them.
    pub async fn recover(&mut self, target: &CommitId) -> Result<(), ManagedModuleError> {
        let commit = self.store.get_commit_async(target).await?;
        self.tree.recover(&commit.tree()).await?;
        self.tree.save()?;
        self.scope
            .set_record("snapshot-proof", b"", None)
            .map_err(io::Error::other)?;
        self.checkout.commit = target.to_bytes();
        self.checkout.owner_change = None;
        self.checkout.loaded = true;
        self.checkout.unloaded_in_place = false;
        save_checkout(&self.scope, &self.checkout)?;
        Ok(())
    }

    /// Reuses one owner query, retaining the existing source and clock checks.
    #[cfg(feature = "watchman")]
    pub fn prepare_shared_watchman_query(
        &self,
        previous_clock: Option<jj_local_working_copy::protos::local_working_copy::WatchmanClock>,
        config: crate::fsmonitor::WatchmanConfig,
        result: (crate::fsmonitor::watchman::Clock, Option<Vec<PathBuf>>),
    ) {
        self.tree
            .prepare_shared_watchman_query(previous_clock, config, result);
    }

    /// Returns the latest filesystem-monitor cursor.
    #[cfg(feature = "watchman")]
    pub fn snapshot_coverage_clock(
        &self,
    ) -> Option<jj_local_working_copy::protos::local_working_copy::WatchmanClock> {
        self.tree.snapshot_coverage_clock()
    }

    /// Scans files and prepares a Git commit. Repeated edits in one owner change
    /// rewrite the module change; a new owner change starts a new module change.
    /// This method never writes an operation or commits the metadata database.
    pub async fn snapshot(
        &mut self,
        owner_change: &ChangeId,
        settings: &UserSettings,
        options: &SnapshotOptions<'_>,
    ) -> Result<(Commit, SnapshotStats), ManagedModuleError> {
        if !self.checkout.loaded {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Module working files are unloaded",
            )
            .into());
        }
        let previous = self.store.get_commit_async(&self.commit_id()).await?;
        let (dirty, stats) = self.tree.snapshot(options).await?;
        let tree = self.tree.current_tree();
        let changed = tree.tree_ids_and_labels() != previous.tree().tree_ids_and_labels();
        let commit = if changed {
            Self::write_tree_update(
                self.store.clone(),
                &self.scope,
                owner_change,
                settings,
                &previous,
                tree,
            )
            .await?
        } else {
            previous
        };
        if dirty {
            self.tree.save()?;
        }
        if changed {
            self.checkout.commit = commit.id().to_bytes();
            self.checkout.owner_change = Some(owner_change.to_bytes());
            save_checkout(&self.scope, &self.checkout)?;
        }

        Ok((commit, stats))
    }

    /// Writes a native tree edit as part of the current owner change, without
    /// changing checkout state or creating another operation. Lifecycle commands
    /// use this to propagate nested gitlinks before one coordinated checkout.
    pub async fn write_tree_update(
        store: Arc<Store>,
        scope: &MetadataScope,
        owner_change: &ChangeId,
        settings: &UserSettings,
        previous: &Commit,
        tree: &crate::merged_tree::MergedTree,
    ) -> Result<Commit, ManagedModuleError> {
        validate_scope(&store, scope)?;
        if !Arc::ptr_eq(&store, previous.store()) || !Arc::ptr_eq(&store, tree.store()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Module tree edit belongs to another native store",
            )
            .into());
        }
        if tree.tree_ids_and_labels() == previous.tree().tree_ids_and_labels() {
            return Ok(previous.clone());
        }
        let checkout = read_checkout(scope)?;
        let same_owner = if checkout.as_ref().is_some_and(|checkout| {
            checkout.commit == previous.id().as_bytes()
                && checkout.owner_change.as_deref() == Some(owner_change.as_bytes())
        }) {
            true
        } else if let Some(recorded) = scope
            .record("module-changes", owner_change.as_bytes())
            .map_err(io::Error::other)?
        {
            // Historical checkouts clear the hint, but retain this association.
            store
                .get_commit_async(&CommitId::new(recorded))
                .await?
                .change_id()
                == previous.change_id()
        } else {
            false
        };
        let mut builder = if same_owner {
            let discardable =
                if previous.description().is_empty() && previous.parent_ids().len() == 1 {
                    let parent = store.get_commit_async(&previous.parent_ids()[0]).await?;
                    previous.tree().tree_ids_and_labels() == parent.tree().tree_ids_and_labels()
                } else {
                    false
                };
            DetachedCommitBuilder::for_rewrite_in_store(store, settings, previous, || discardable)
        } else {
            DetachedCommitBuilder::for_new_commit_in_store(
                store,
                settings,
                vec![previous.id().clone()],
                tree.clone(),
            )
        };
        builder.set_tree(tree.clone());
        let commit = builder.write_hidden().await?;
        scope
            .set_record(
                "module-changes",
                owner_change.as_bytes(),
                Some(commit.id().to_bytes()),
            )
            .map_err(io::Error::other)?;
        Ok(commit)
    }
}

async fn imported_checkout(
    store: &Arc<Store>,
    scope: &MetadataScope,
    target: &CommitId,
    owner_change: Option<&ChangeId>,
    loaded: bool,
) -> Result<ModuleCheckout, ManagedModuleError> {
    validate_scope(store, scope)?;
    if target.as_bytes().len() != store.backend().commit_id_length()
        || owner_change.is_some_and(|id| id.as_bytes().len() != store.change_id_length())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid imported module checkout identity",
        )
        .into());
    }
    store.get_commit_async(target).await?;
    let checkout = ModuleCheckout {
        commit: target.to_bytes(),
        owner_change: owner_change.map(|id| id.to_bytes()),
        loaded,
        unloaded_in_place: false,
    };
    if read_checkout(scope)?.is_some_and(|existing| existing != checkout) {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Imported module checkout conflicts with existing state",
        )
        .into());
    }
    Ok(checkout)
}

fn validate_scope(store: &Store, scope: &MetadataScope) -> io::Result<()> {
    if scope.module_id() == ROOT || scope.workspace_id() == ROOT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "A module requires a module and workspace identity",
        ));
    }
    if !store
        .backend_impl::<crate::git_backend::GitBackend>()
        .is_some_and(|backend| backend.is_managed_by(scope))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Module Git objects and checkout must share one owner session",
        ));
    }
    Ok(())
}

fn save_checkout(scope: &MetadataScope, checkout: &ModuleCheckout) -> io::Result<()> {
    scope
        .set_record(
            "module-checkout",
            b"",
            Some(serde_json::to_vec(checkout).map_err(io::Error::other)?),
        )
        .map_err(io::Error::other)
}

fn read_checkout(scope: &MetadataScope) -> io::Result<Option<ModuleCheckout>> {
    let Some(bytes) = scope
        .record("module-checkout", b"")
        .map_err(io::Error::other)?
    else {
        return Ok(None);
    };
    Ok(Some(decode_checkout(&bytes)?))
}

fn decode_checkout(bytes: &[u8]) -> io::Result<ModuleCheckout> {
    let checkout: ModuleCheckout = serde_json::from_slice(bytes).map_err(io::Error::other)?;
    if !matches!(checkout.commit.len(), 20 | 32) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid module Git pin",
        ));
    }
    Ok(checkout)
}
