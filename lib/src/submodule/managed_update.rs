// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Recoverable incremental updates of module files, published by the root owner.

use std::collections::HashSet;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use jj_local_util::file_util::FileIdentity;
use jj_local_util::file_util::path_from_bytes;
use jj_local_util::file_util::path_to_bytes;
use jj_local_util::lock::FileLock;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataSession;
use jj_local_util::metadata::ROOT;
use prost::Message as _;
use serde::Deserialize;
use serde::Serialize;

use super::managed::ManagedModules;
use super::managed_filesystem;
use super::managed_filesystem::DirectoryMove;
use super::managed_working_copy::ManagedModuleWorkingCopy;
use crate::backend::CommitId;
use crate::commit::Commit;
use crate::local_working_copy::LocalWorkingCopy;
use crate::local_working_copy::TreeStateSettings;
use crate::object_id::ObjectId as _;
use crate::op_store::OperationId;
use crate::repo::RepoLoader;
use crate::settings::UserSettings;
use crate::working_copy::CheckoutStats;
use crate::working_copy::WorkingCopy as _;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UpdateIntent {
    kind: UpdateKind,
    version: u32,
    root: Vec<u8>,
    workspace: Identity,
    targets: Vec<UpdateTarget>,
    #[serde(default)]
    root_checkout: Option<RootUpdate>,
    #[serde(default)]
    moves: Vec<DirectoryMove>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RootUpdate {
    commit: Vec<u8>,
    operation: Vec<u8>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct UpdateTarget {
    module: Identity,
    pin: Vec<u8>,
    directory: Identity,
    #[serde(default)]
    cached: bool,
    #[serde(default)]
    unload: bool,
}

#[derive(Deserialize, Serialize)]
enum UpdateKind {
    #[serde(rename = "module-checkouts")]
    ModuleCheckouts,
}

/// Holds the main repository's filesystem lock until one final publication.
/// Parent ordinary-file writes require `prepare_owner()` so recovery includes
/// their intended commit and operation as well as module pins.
pub struct ManagedModuleUpdate {
    root: PathBuf,
    repository: PathBuf,
    registry: ManagedModules,
    workspace: Identity,
    owner: Arc<MetadataSession>,
    intent: Option<UpdateIntent>,
    planned_moves: Vec<DirectoryMove>,
    moves_applied: bool,
    applied: bool,
    preserved_coverage: HashSet<Identity>,
    _lock: Arc<FileLock>,
}

impl ManagedModuleUpdate {
    /// Acquires the same lock used by directory moves and their recovery.
    pub fn lock(
        root: &Path,
        repository: PathBuf,
        workspace: Identity,
        owner: Arc<MetadataSession>,
    ) -> io::Result<Self> {
        let root = std::fs::canonicalize(root)?;
        let lock = owner.lock_filesystem().map_err(io::Error::other)?;
        Ok(Self {
            root,
            registry: ManagedModules::new(repository.clone(), workspace, owner.clone()),
            repository,
            workspace,
            owner,
            intent: None,
            planned_moves: Vec::new(),
            moves_applied: false,
            applied: false,
            preserved_coverage: HashSet::new(),
            _lock: lock,
        })
    }

    /// Identifies this journal without interpreting unrelated filesystem formats.
    pub fn is_pending(owner: &MetadataSession) -> io::Result<bool> {
        let Some(pending) = owner.pending_preparation().map_err(io::Error::other)? else {
            return Ok(false);
        };
        let value: serde_json::Value =
            serde_json::from_slice(&pending.intent).map_err(io::Error::other)?;
        Ok(value.get("kind").and_then(serde_json::Value::as_str) == Some("module-checkouts"))
    }

    /// Adds ordered directory moves to the same preparation and publication.
    /// Moves are applied before parent checkout, so newly loaded directories do
    /// not collide with empty gitlink placeholders created by native checkout.
    pub fn stage_moves(&mut self, moves: &[(PathBuf, PathBuf)]) -> io::Result<()> {
        if self.intent.is_some() || !self.planned_moves.is_empty() {
            return Err(invalid("Directory moves are already prepared"));
        }
        self.planned_moves = managed_filesystem::prepare_directory_moves(&self.root, moves)?;
        Ok(())
    }

    /// Applies the checkpointed moves once in this process. A recovering process
    /// revalidates and syncs every move before its final metadata publication.
    pub fn move_directories(&mut self) -> io::Result<()> {
        if self.moves_applied {
            return Ok(());
        }
        let intent = self
            .intent
            .as_ref()
            .ok_or_else(|| invalid("Module update is not prepared"))?;
        managed_filesystem::apply_directory_moves(&self.root, &intent.moves)?;
        self.moves_applied = true;
        Ok(())
    }

    /// Checkpoints all parent/module metadata before modifying module files.
    /// Targets must already exist in their native stores; no network access runs
    /// while a durable preparation blocks other metadata publications.
    pub async fn prepare(
        &mut self,
        targets: &[(Identity, CommitId)],
        settings: &UserSettings,
    ) -> io::Result<()> {
        self.prepare_inner(targets, settings, None).await
    }

    /// Checkpoints a complete owner checkout before parent or module files are
    /// modified. The prepared operation must select this workspace's target.
    pub async fn prepare_owner(
        &mut self,
        targets: &[(Identity, CommitId)],
        settings: &UserSettings,
        loader: &RepoLoader,
        commit: &Commit,
        operation: &OperationId,
    ) -> io::Result<()> {
        self.validate_root_target(loader, commit, operation).await?;
        self.prepare_inner(
            targets,
            settings,
            Some(RootUpdate {
                commit: commit.id().to_bytes(),
                operation: operation.to_bytes(),
            }),
        )
        .await
    }

    async fn prepare_inner(
        &mut self,
        targets: &[(Identity, CommitId)],
        settings: &UserSettings,
        root_checkout: Option<RootUpdate>,
    ) -> io::Result<()> {
        if self.intent.is_some() {
            return Err(invalid("Module update already prepared"));
        }
        let mut seen = HashSet::new();
        let mut prepared = Vec::new();
        let moved_sources =
            managed_filesystem::directory_move_sources(&self.root, &self.planned_moves)?;
        for (id, pin) in targets {
            if !seen.insert(*id) {
                return Err(invalid("Duplicate module update"));
            }
            let destination = self.module_path(*id)?;
            let path = managed_filesystem::directory_move_source(&destination, &moved_sources);
            let checkout = ManagedModuleWorkingCopy::checkout_state(&self.registry.scope(*id))
                .map_err(io::Error::other)?;
            let Some((saved, loaded)) = checkout else {
                return Err(invalid("Module update requires an existing checkout"));
            };
            if !path.is_dir() {
                return Err(invalid(
                    "Module update requires an existing working directory",
                ));
            }
            let store = self
                .registry
                .load_store(*id, settings)
                .map_err(io::Error::other)?;
            let unload = pin == store.root_commit_id();
            if unload && (root_checkout.is_none() || !loaded) {
                return Err(invalid("Only an owner checkout can clear a loaded module"));
            }
            let pin = if unload { &saved } else { pin };
            store
                .get_commit_async(pin)
                .await
                .map_err(io::Error::other)?;
            prepared.push(UpdateTarget {
                module: *id,
                pin: pin.to_bytes(),
                directory: FileIdentity::from_symlink_path(&path)?.persistent_id()?,
                cached: !loaded,
                unload,
            });
        }
        let intent = UpdateIntent {
            kind: UpdateKind::ModuleCheckouts,
            version: 1,
            root: path_to_bytes(&self.root)
                .map_err(io::Error::other)?
                .to_vec(),
            workspace: self.workspace,
            targets: prepared,
            root_checkout,
            moves: std::mem::take(&mut self.planned_moves),
        };
        self.owner
            .prepare_filesystem(&serde_json::to_vec(&intent).map_err(io::Error::other)?)
            .map_err(io::Error::other)?;
        self.intent = Some(intent);
        Ok(())
    }

    /// Restores an unpublished preparation after the previous process exited.
    pub fn resume(&mut self) -> io::Result<bool> {
        if self.intent.is_some() {
            return Err(invalid("Module update already prepared"));
        }
        let Some(pending) = self.owner.pending_preparation().map_err(io::Error::other)? else {
            return Ok(false);
        };
        let intent: UpdateIntent =
            serde_json::from_slice(&pending.intent).map_err(io::Error::other)?;
        if intent.version != 1
            || intent.workspace != self.workspace
            || path_from_bytes(&intent.root).map_err(io::Error::other)? != self.root
        {
            return Err(invalid(
                "Module update belongs to a different workspace or format",
            ));
        }
        let mut seen = HashSet::new();
        for target in &intent.targets {
            if target.module == ROOT
                || !seen.insert(target.module)
                || !matches!(target.pin.len(), 20 | 32)
                || target.pin.iter().all(|byte| *byte == 0)
            {
                return Err(invalid("Invalid module update target"));
            }
        }
        if let Some(root) = &intent.root_checkout
            && (!matches!(root.commit.len(), 20 | 32)
                || root.commit.iter().all(|byte| *byte == 0)
                || root.operation.len() != 64
                || root.operation.iter().all(|byte| *byte == 0))
        {
            return Err(invalid("Invalid owner checkout target"));
        }
        managed_filesystem::validate_directory_moves(&self.root, &intent.moves)?;
        self.owner
            .resume_preparation(pending.token)
            .map_err(io::Error::other)?;
        self.intent = Some(intent);
        Ok(true)
    }

    /// Applies native incremental diffs. Recovery deliberately does not replay
    /// these writes, because users may edit files after an interrupted checkout.
    pub async fn apply(
        &mut self,
        settings: &UserSettings,
    ) -> io::Result<Vec<(PathBuf, CheckoutStats)>> {
        self.move_directories()?;
        self.update(settings, false).await
    }

    /// Whether an in-place module checkout preserved the scan boundaries.
    /// This is valid only between successful application and publication.
    pub fn preserved_snapshot_coverage(&self, id: Identity) -> bool {
        self.applied && self.preserved_coverage.contains(&id)
    }

    /// Reconciles metadata only, preserving partial writes and subsequent edits.
    pub async fn recover(&mut self, settings: &UserSettings) -> io::Result<()> {
        if self
            .intent
            .as_ref()
            .is_some_and(|intent| intent.root_checkout.is_some())
        {
            return Err(invalid(
                "Owner checkout recovery requires its repository loader",
            ));
        }
        self.move_directories()?;
        self.update(settings, true).await.map(|_| ())
    }

    /// Restores the intended parent and module baselines without replaying any
    /// filesystem writes; the next snapshot captures partial writes as changes.
    pub async fn recover_owner(
        &mut self,
        settings: &UserSettings,
        loader: &RepoLoader,
    ) -> io::Result<()> {
        self.applied = false;
        let intent = self
            .intent
            .as_ref()
            .ok_or_else(|| invalid("Module update is not prepared"))?;
        let root_target = if let Some(root) = &intent.root_checkout {
            let commit = loader
                .store()
                .get_commit_async(&CommitId::new(root.commit.clone()))
                .await
                .map_err(io::Error::other)?;
            let operation = OperationId::new(root.operation.clone());
            self.validate_root_target(loader, &commit, &operation)
                .await?;
            let names = crate::managed_workspace_store::ManagedWorkspaceStore::new(
                self.repository.clone(),
                self.owner.scope(ROOT, ROOT),
            );
            let name = names
                .workspace_name(self.workspace)
                .map_err(io::Error::other)?;
            Some((commit, operation, name))
        } else {
            None
        };
        self.move_directories()?;
        if let Some((commit, operation, name)) = root_target {
            let scope = self.owner.scope(ROOT, self.workspace);
            let wc = LocalWorkingCopy::load_managed(
                loader.store().clone(),
                self.root.clone(),
                self.root.join(".kk/working_copy"),
                settings,
                scope,
            )
            .map_err(io::Error::other)?;
            let mut locked = wc.start_mutation().await.map_err(io::Error::other)?;
            locked.rename_workspace(name);
            locked.recover(&commit).await.map_err(io::Error::other)?;
            locked.finish(operation).await.map_err(io::Error::other)?;
        }
        self.update(settings, true).await.map(|_| ())
    }

    /// Publishes the complete owner batch once, while retaining the root lock.
    pub fn publish(self) -> io::Result<i64> {
        if !self.applied {
            return Err(invalid("Module update has not completed"));
        }
        if let Some(root) = self
            .intent
            .as_ref()
            .and_then(|intent| intent.root_checkout.as_ref())
        {
            let bytes = self
                .owner
                .scope(ROOT, self.workspace)
                .record("checkout", b"")
                .map_err(io::Error::other)?
                .ok_or_else(|| invalid("Owner checkout metadata is missing"))?;
            let checkout = jj_local_working_copy::protos::local_working_copy::Checkout::decode(bytes.as_slice())
                .map_err(io::Error::other)?;
            if checkout.operation_id != root.operation {
                return Err(invalid(
                    "Owner working copy has not completed its prepared checkout",
                ));
            }
        }
        self.owner.commit().map_err(io::Error::other)
    }

    async fn validate_root_target(
        &self,
        loader: &RepoLoader,
        commit: &Commit,
        operation: &OperationId,
    ) -> io::Result<()> {
        if !loader
            .owner_metadata()
            .is_some_and(|owner| Arc::ptr_eq(owner, &self.owner))
            || !commit
                .store()
                .backend_impl::<crate::git_backend::GitBackend>()
                .is_some_and(|backend| backend.is_managed_by(&self.owner.scope(ROOT, ROOT)))
        {
            return Err(invalid(
                "Owner checkout must use one repository metadata session",
            ));
        }
        let names = crate::managed_workspace_store::ManagedWorkspaceStore::new(
            self.repository.clone(),
            self.owner.scope(ROOT, ROOT),
        );
        let name = names
            .workspace_name(self.workspace)
            .map_err(io::Error::other)?;
        let operation = loader
            .op_store()
            .read_operation(operation)
            .await
            .map_err(io::Error::other)?;
        let view = loader
            .op_store()
            .read_view(&operation.view_id)
            .await
            .map_err(io::Error::other)?;
        if view.wc_commit_ids.get(&name) != Some(commit.id()) {
            return Err(invalid(
                "Prepared owner operation does not select its checkout target",
            ));
        }
        Ok(())
    }

    async fn update(
        &mut self,
        settings: &UserSettings,
        recover: bool,
    ) -> io::Result<Vec<(PathBuf, CheckoutStats)>> {
        self.applied = false;
        self.preserved_coverage.clear();
        let intent = self
            .intent
            .as_ref()
            .ok_or_else(|| invalid("Module update is not prepared"))?;
        let tree_settings =
            TreeStateSettings::try_from_user_settings(settings).map_err(io::Error::other)?;
        let preserve = intent.moves.is_empty()
            && intent.root_checkout.is_some()
            && matches!(
                tree_settings.fsmonitor_settings,
                crate::fsmonitor::FsmonitorSettings::Watchman(_)
            );
        let mut skipped = Vec::new();
        for target in &intent.targets {
            let id = target.module;
            let directory = self.module_path(id)?;
            match FileIdentity::from_symlink_path(&directory) {
                Ok(identity) if identity.persistent_id()? == target.directory => {}
                Err(err) if recover && target.unload && err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
                Ok(_) => {
                    return Err(invalid(
                        "Module directory was replaced during an interrupted checkout; contents \
                         were preserved",
                    ));
                }
            }
            let store = self
                .registry
                .load_store(id, settings)
                .map_err(io::Error::other)?;
            let mut module = ManagedModuleWorkingCopy::load(
                store,
                directory.clone(),
                self.root
                    .join(".kk/managed-cache")
                    .join(crate::hex_util::encode_hex(&id)),
                &tree_settings,
                self.registry.scope(id),
            )
            .map_err(io::Error::other)?;
            let pin = CommitId::new(target.pin.clone());
            let stats = if target.unload {
                module
                    .check_out_empty(recover)
                    .await
                    .map_err(io::Error::other)?
            } else if recover {
                module.recover(&pin).await.map_err(io::Error::other)?;
                CheckoutStats::default()
            } else {
                let (stats, preserved) = module
                    .check_out_with_coverage(&pin, preserve && !target.cached)
                    .await
                    .map_err(io::Error::other)?;
                if preserved && stats.added_files == 0 && stats.removed_files == 0 {
                    self.preserved_coverage.insert(id);
                }

                stats
            };
            if stats.skipped_files != 0 {
                skipped.push((directory, stats));
            }
            if target.cached {
                ManagedModuleWorkingCopy::set_loaded(&self.registry.scope(id), false)
                    .map_err(io::Error::other)?;
            }
        }
        self.applied = true;
        Ok(skipped)
    }

    fn module_path(&self, id: Identity) -> io::Result<PathBuf> {
        self.registry.working_directory(&self.root, id)
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
