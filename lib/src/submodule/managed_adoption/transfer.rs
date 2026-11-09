// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Durable owner preparation for the native-transfer phase of adoption.

use std::fs;
use std::io;
use std::path::Component;
use std::path::Path;
use std::sync::Arc;

use jj_local_util::file_util::path_from_bytes;
use jj_local_util::lock::FileLock;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataSession;
use jj_local_util::metadata::ROOT;
use serde::Deserialize;
use serde::Serialize;

use super::HandoffIntent;
use super::SourceHandoff;
use super::alias_plan::AliasPlan;
use super::archived_export;
use super::cache_moves::CacheMoves;
use super::inventory;
use super::metadata;
use super::native_links::NativeLinks;
use super::native_moves::NativeMoves;
use super::retirement::MetadataRetirement;
use super::workspace_locks::WorkspaceLocks;
use crate::managed_workspace_store::ManagedWorkspaceStore;
use crate::settings::UserSettings;
use crate::submodule::managed::ManagedModules;
use crate::workspace_store::WorkspaceStore as _;

#[derive(Serialize, Deserialize)]
enum Kind {
    #[serde(rename = "module-owner-adoption")]
    Adoption,
}

#[derive(Serialize, Deserialize)]
enum Phase {
    NativeStores,
    NativeReady,
    Retiring,
    Retired,
    Aliasing,
    AliasesReady,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    kind: Kind,
    version: u32,
    handoff: HandoffIntent,
    source_token: Identity,
    workspace: Identity,
    primary: Identity,
    phase: Phase,
    native: NativeMoves,
    caches: CacheMoves,
    links: NativeLinks,
    retirement: MetadataRetirement,
    aliases: AliasPlan,
    owner_checkout: Option<super::owner_checkout::OwnerCheckout>,
}

/// The root transaction staged in the destination session before source handoff.
pub struct OwnerTarget<'a> {
    /// Destination root repository loader sharing the owner session.
    pub loader: &'a crate::repo::RepoLoader,
    /// Prepared root working-copy commit.
    pub commit: &'a crate::commit::Commit,
    /// Operation selecting that commit for the owner workspace.
    pub operation: &'a crate::op_store::OperationId,
    /// Direct module path in the owner working copy.
    pub path: &'a str,
}

/// Keeps both owners and all source workspaces excluded while native stores move.
/// This phase deliberately cannot publish: active aliases and caches must be
/// connected by the final adoption coordinator first.
pub struct NativeTransfer {
    owner: Arc<MetadataSession>,
    source: SourceHandoff,
    workspaces: Option<WorkspaceLocks>,
    _retired_locks: Vec<FileLock>,
    journal: Journal,
    _lock: Arc<FileLock>,
}

struct AbortPreparation {
    owner: Option<Arc<MetadataSession>>,
}

impl Drop for AbortPreparation {
    fn drop(&mut self) {
        if let Some(owner) = &self.owner {
            owner.abort();
        }
    }
}

impl NativeTransfer {
    /// The destination module is already registered in the owner's transaction.
    /// Failure before durable preparation aborts that transaction and cancels the
    /// source gate; a durable preparation is retained for recovery instead.
    pub async fn prepare(
        settings: &UserSettings,
        owner: Arc<MetadataSession>,
        source_repository: &Path,
        module: Identity,
        workspace: Identity,
        primary: Identity,
    ) -> io::Result<Self> {
        Self::prepare_inner(
            settings,
            owner,
            source_repository,
            module,
            workspace,
            primary,
            None,
        )
        .await
    }

    /// Prepare a complete adoption, including its root checkout, in one journal.
    pub async fn prepare_owner(
        settings: &UserSettings,
        owner: Arc<MetadataSession>,
        source_repository: &Path,
        module: Identity,
        workspace: Identity,
        primary: Identity,
        target: OwnerTarget<'_>,
    ) -> io::Result<Self> {
        Self::prepare_inner(
            settings,
            owner,
            source_repository,
            module,
            workspace,
            primary,
            Some(target),
        )
        .await
    }

    async fn prepare_inner(
        settings: &UserSettings,
        owner: Arc<MetadataSession>,
        source_repository: &Path,
        module: Identity,
        workspace: Identity,
        primary: Identity,
        target: Option<OwnerTarget<'_>>,
    ) -> io::Result<Self> {
        let mut abort = AbortPreparation {
            owner: Some(owner.clone()),
        };
        let lock = owner.lock_filesystem().map_err(io::Error::other)?;
        let database = owner
            .scope(ROOT, ROOT)
            .database_path()
            .map_err(io::Error::other)?;
        let destination = database
            .parent()
            .ok_or_else(|| invalid("Missing destination owner"))?;
        let source = SourceHandoff::prepare(source_repository, destination, module)?;
        let prepared = async {
            let inventory = inventory::workspaces(source.export(), source_repository)?;
            let workspaces = WorkspaceLocks::acquire(source_repository, &inventory)?;
            let registration =
                metadata::stage(settings, &owner, &source, workspace, primary).await?;
            for transfer in &registration.modules {
                create_store_parent(destination, Path::new(&transfer.destination.git_store))?;
            }
            let native =
                NativeMoves::prepare(source_repository, destination, &registration.modules)?;
            let primary_root = registration
                .workspaces
                .iter()
                .find(|entry| entry.id == primary)
                .and_then(|entry| entry.path.as_deref())
                .ok_or_else(|| invalid("Missing source primary workspace"))?;
            let names = ManagedWorkspaceStore::new(destination.to_owned(), owner.scope(ROOT, ROOT));
            let name = names.workspace_name(workspace).map_err(io::Error::other)?;
            let owner_root = names
                .get_workspace_path(&name)
                .map_err(io::Error::other)?
                .ok_or_else(|| invalid("Missing destination workspace path"))?;
            super::alias::validate_owner_root(&owner_root, destination, workspace)?;
            let owner_checkout = if let Some(target) = target {
                let path =
                    crate::submodule::validate_path(target.path).map_err(io::Error::other)?;
                let expected =
                    crate::submodule::child_path(&owner_root, &path).map_err(io::Error::other)?;
                if fs::canonicalize(primary_root)? != fs::canonicalize(expected)? {
                    return Err(invalid("Adoption source is not at its root target path"));
                }
                Some(
                    super::owner_checkout::OwnerCheckout::prepare(
                        &owner,
                        destination,
                        &owner_root,
                        workspace,
                        module,
                        target.path,
                        target.loader,
                        target.commit,
                        target.operation,
                    )
                    .await?,
                )
            } else {
                None
            };
            let caches = CacheMoves::prepare(primary_root, &owner_root, &registration.modules)?;
            let retirement = MetadataRetirement::prepare(
                source_repository,
                destination,
                source.token(),
                &workspaces,
            )?;
            let mut mappings = retirement.path_mappings()?;
            mappings.extend(caches.path_mappings()?);
            mappings.extend(registration.modules.iter().map(|transfer| {
                (
                    transfer.source_store.clone(),
                    destination.join(&transfer.destination.git_store),
                )
            }));
            let links = NativeLinks::prepare(&registration.modules, &mappings, destination)?;
            super::cache_registry::stage(
                &owner,
                source.export(),
                &registration,
                primary,
                source_repository,
                destination,
                &retirement,
            )?;
            let registry = ManagedModules::new(destination.to_owned(), workspace, owner.clone());
            let aliases = AliasPlan::prepare(
                source_repository,
                destination,
                workspace,
                source.export(),
                &registration,
                &registry,
            )?;
            workspaces.revalidate()?;
            let mut journal = Journal {
                kind: Kind::Adoption,
                version: 1,
                handoff: source.intent.clone(),
                source_token: source.token(),
                workspace,
                primary,
                phase: Phase::NativeStores,
                native,
                caches,
                links,
                retirement,
                aliases,
                owner_checkout,
            };
            let bytes = serde_json::to_vec(&journal)?;
            // From this point an I/O error may still leave a durable journal.
            // Earlier failures drop and clean unreferenced external mirrors.
            journal.links.retain_mirrors();
            owner.prepare_filesystem(&bytes).map_err(io::Error::other)?;
            Ok::<_, io::Error>((workspaces, journal))
        }
        .await;
        match prepared {
            Ok((workspaces, journal)) => {
                abort.owner = None;
                Ok(Self {
                    owner,
                    source,
                    workspaces: Some(workspaces),
                    _retired_locks: Vec::new(),
                    journal,
                    _lock: lock,
                })
            }
            Err(error) => {
                owner.abort();
                match source.cancel_unpublished(&owner) {
                    Ok(()) => Err(error),
                    Err(recovery) => Err(io::Error::other(format!(
                        "{error}; adoption remains pending: {recovery}"
                    ))),
                }
            }
        }
    }

    /// Restores provisional destination metadata without re-reading moved native
    /// stores from the source paths. Both source gate and immutable archive must
    /// still identify the exact original preparation.
    pub fn resume(owner: Arc<MetadataSession>) -> io::Result<Option<Self>> {
        let lock = owner.lock_filesystem().map_err(io::Error::other)?;
        let Some(pending) = owner.pending_preparation().map_err(io::Error::other)? else {
            return Ok(None);
        };
        let value: serde_json::Value = serde_json::from_slice(&pending.intent)?;
        if value.get("kind").and_then(serde_json::Value::as_str) != Some("module-owner-adoption") {
            return Ok(None);
        }
        let journal: Journal = serde_json::from_value(value)?;
        let database = owner
            .scope(ROOT, ROOT)
            .database_path()
            .map_err(io::Error::other)?;
        let destination = database
            .parent()
            .ok_or_else(|| invalid("Missing destination owner"))?;
        let source_repository =
            path_from_bytes(&journal.handoff.source.path).map_err(io::Error::other)?;
        if journal.version != 1
            || journal.workspace == ROOT
            || journal.primary == ROOT
            || super::repository_identity(destination)? != journal.handoff.destination
        {
            return Err(invalid(
                "Adoption journal belongs to a different repository",
            ));
        }
        let retiring = matches!(
            journal.phase,
            Phase::Retiring | Phase::Retired | Phase::Aliasing | Phase::AliasesReady
        );
        super::alias::validate_owner_root(
            journal.caches.owner_root()?,
            destination,
            journal.workspace,
        )?;
        journal.retirement.validate()?;
        let current_source = if retiring {
            journal.retirement.current_repository()?
        } else {
            source_repository.to_owned()
        };
        let source = SourceHandoff::resume_at(&current_source, journal.handoff.clone())?;
        if source.token() != journal.source_token {
            return Err(invalid("Adoption source token changed"));
        }
        let (workspaces, retired_locks) = if retiring {
            (None, journal.retirement.lock_workspaces()?)
        } else {
            let inventory = inventory::workspaces(source.export(), source_repository)?;
            journal.native.validate()?;
            (
                Some(WorkspaceLocks::acquire(source_repository, &inventory)?),
                Vec::new(),
            )
        };
        owner
            .resume_preparation(pending.token)
            .map_err(io::Error::other)?;
        let mut abort = AbortPreparation {
            owner: Some(owner.clone()),
        };
        if archived_export(&owner, journal.source_token)?.as_ref() != Some(source.export()) {
            return Err(invalid("Adoption source archive changed"));
        }
        abort.owner = None;
        Ok(Some(Self {
            owner,
            source,
            workspaces,
            _retired_locks: retired_locks,
            journal,
            _lock: lock,
        }))
    }

    /// Moves native stores and durably checkpoints completion. Neither owner's
    /// published state changes, and the source gate remains closed.
    pub fn apply_native(&mut self) -> io::Result<()> {
        self.validate_destination_workspace()?;
        if !matches!(self.journal.phase, Phase::NativeStores | Phase::NativeReady) {
            return Err(invalid("Source metadata retirement has already started"));
        }
        self.workspaces
            .as_ref()
            .ok_or_else(|| invalid("Missing source workspace locks"))?
            .revalidate()?;
        if self.source.token() != self.journal.source_token {
            return Err(invalid("Adoption source token changed"));
        }
        self.journal.native.apply()?;
        self.journal.caches.apply()?;
        self.journal.phase = Phase::NativeReady;
        self.owner
            .prepare_filesystem(&serde_json::to_vec(&self.journal)?)
            .map_err(io::Error::other)?;
        Ok(())
    }

    /// Retires old metadata only after recording that native stores are ready.
    /// The root preparation remains unpublished until aliases and caches are
    /// connected to their new owner. Retrying preserves all original files.
    pub fn retire_metadata(&mut self) -> io::Result<()> {
        self.validate_destination_workspace()?;
        if matches!(self.journal.phase, Phase::Aliasing | Phase::AliasesReady) {
            return Ok(());
        }
        if matches!(self.journal.phase, Phase::NativeStores) {
            return Err(invalid("Native stores must move before source retirement"));
        }
        if matches!(self.journal.phase, Phase::NativeReady) {
            self.workspaces
                .as_ref()
                .ok_or_else(|| invalid("Missing source workspace locks"))?
                .revalidate()?;
            self.journal.native.apply()?;
            self.journal.caches.apply()?;
        }
        // Checkpoint even on retry: an earlier checkpoint may have failed after
        // the in-memory phase changed but before the durable journal changed.
        self.journal.phase = Phase::Retiring;
        self.owner
            .prepare_filesystem(&serde_json::to_vec(&self.journal)?)
            .map_err(io::Error::other)?;
        self.journal.retirement.apply()?;
        self.journal.phase = Phase::Retired;
        self.owner
            .prepare_filesystem(&serde_json::to_vec(&self.journal)?)
            .map_err(io::Error::other)?;
        Ok(())
    }

    /// Install aliases only after all old workspace metadata has been retired.
    /// Checkpoint first so recovery never replays retirement over new locators.
    pub fn install_aliases(&mut self) -> io::Result<()> {
        self.validate_destination_workspace()?;
        if !matches!(
            self.journal.phase,
            Phase::Retired | Phase::Aliasing | Phase::AliasesReady
        ) {
            return Err(invalid(
                "Source metadata must retire before alias installation",
            ));
        }
        self.journal.phase = Phase::Aliasing;
        self.owner
            .prepare_filesystem(&serde_json::to_vec(&self.journal)?)
            .map_err(io::Error::other)?;
        self.journal.links.apply(
            path_from_bytes(&self.journal.handoff.destination.path).map_err(io::Error::other)?,
        )?;
        self.journal.aliases.apply()?;
        self.journal.phase = Phase::AliasesReady;
        self.owner
            .prepare_filesystem(&serde_json::to_vec(&self.journal)?)
            .map_err(io::Error::other)?;
        Ok(())
    }

    /// Identifies this coordinator's durable recovery record.
    pub fn is_pending(owner: &MetadataSession) -> io::Result<bool> {
        let Some(pending) = owner.pending_preparation().map_err(io::Error::other)? else {
            return Ok(false);
        };
        let value: serde_json::Value = serde_json::from_slice(&pending.intent)?;
        Ok(value.get("kind").and_then(serde_json::Value::as_str) == Some("module-owner-adoption"))
    }

    /// Finish or resume every physical phase, then publish the owner once.
    pub async fn finish(
        mut self,
        settings: &UserSettings,
        loader: &crate::repo::RepoLoader,
    ) -> io::Result<i64> {
        if self.journal.owner_checkout.is_none() {
            return Err(invalid("Adoption has no prepared root checkout"));
        }
        if matches!(self.journal.phase, Phase::NativeStores | Phase::NativeReady) {
            self.apply_native()?;
        }
        self.retire_metadata()?;
        self.install_aliases()?;
        let checkout = self.journal.owner_checkout.as_ref().unwrap();
        let repository =
            path_from_bytes(&self.journal.handoff.destination.path).map_err(io::Error::other)?;
        let root = self.journal.caches.owner_root()?;
        checkout
            .recover(
                &self.owner,
                repository,
                root,
                self.journal.workspace,
                settings,
                loader,
            )
            .await?;
        checkout.check_completed(&self.owner, root, self.journal.workspace)?;
        self.owner.commit().map_err(io::Error::other)
    }

    fn validate_destination_workspace(&self) -> io::Result<()> {
        super::alias::validate_owner_root(
            self.journal.caches.owner_root()?,
            path_from_bytes(&self.journal.handoff.destination.path).map_err(io::Error::other)?,
            self.journal.workspace,
        )
    }
}

impl Drop for NativeTransfer {
    fn drop(&mut self) {
        self.owner.abort();
    }
}

fn create_store_parent(repository: &Path, store: &Path) -> io::Result<()> {
    if !store.starts_with("submodules") || store.file_name() != Some(std::ffi::OsStr::new("store"))
    {
        return Err(invalid("Invalid native destination store"));
    }
    let mut parent = repository.to_owned();
    for part in store
        .parent()
        .ok_or_else(|| invalid("Missing store parent"))?
        .components()
    {
        if !matches!(part, Component::Normal(_)) {
            return Err(invalid("Invalid native destination parent"));
        }
        parent.push(part);
        match fs::create_dir(&parent) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if !fs::symlink_metadata(&parent)?.is_dir() {
            return Err(invalid("Native destination parent is not a real directory"));
        }
        #[cfg(unix)]
        fs::File::open(parent.parent().unwrap())?.sync_all()?;
    }
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::default_backend_factories::default_backend_factories;
    use crate::metadata::MetadataStore;
    use crate::ref_name::WorkspaceName;
    use crate::workspace::Workspace;
    use pollster::FutureExt as _;

    #[test_case::test_case(false; "direct recovery")]
    #[test_case::test_case(true; "workspace startup recovery")]
    fn complete_adoption_publishes_root_and_modules_together_after_resume(
        startup: bool,
    ) -> testutils::TestResult {
        use crate::backend::{CopyId, TreeValue};
        use crate::merged_tree_builder::MergedTreeBuilder;
        use crate::repo::Repo as _;
        use crate::repo_path::RepoPathBuf;

        let directory = testutils::new_temp_dir();
        let root = directory.path().join("owner");
        fs::create_dir(&root)?;
        let mut config = crate::config::StackedConfig::with_defaults();
        config.add_layer(crate::config::ConfigLayer::parse(
            crate::config::ConfigSource::User,
            "user.name='Test User'\nuser.email='test@example.invalid'\n",
        )?);
        let settings = UserSettings::from_config_and_home_dir(config, None)?;
        let factories = default_backend_factories();
        let (_, repo) = Workspace::init_owned_internal_git(
            &settings,
            &root,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
            &factories,
        )
        .block_on()?;
        let child = root.join("child");
        fs::create_dir(&child)?;
        let (_, source_repo) = Workspace::init_owned_internal_git(
            &settings,
            &child,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
            &factories,
        )
        .block_on()?;
        fs::write(child.join("dirty"), b"unsnapshotted child edits")?;
        let source = child.join(".kk/repo");
        let source_owner = source_repo.loader().owner_metadata().unwrap();
        let primary = ManagedWorkspaceStore::new(source.clone(), source_owner.scope(ROOT, ROOT))
            .workspace_id(WorkspaceName::DEFAULT)?
            .unwrap();
        let pin = source_repo
            .view()
            .get_wc_commit_id(WorkspaceName::DEFAULT)
            .unwrap()
            .clone();
        let repository = root.join(".kk/repo");
        let owner = repo.loader().owner_metadata().unwrap().clone();
        let workspace = ManagedWorkspaceStore::new(repository.clone(), owner.scope(ROOT, ROOT))
            .workspace_id(WorkspaceName::DEFAULT)?
            .unwrap();
        let database = MetadataStore::load(&repository.join("metadata.db"), true)?;
        let generation = database.snapshot()?.generation();
        owner.begin()?;
        let registry = ManagedModules::new(repository.clone(), workspace, owner.clone());
        let module = registry.register(ROOT, "child", "source")?;
        let path = crate::submodule::validate_path("child")?;
        registry.place(ROOT, &path, module.id)?;
        let current = repo.store().get_commit(
            repo.view()
                .get_wc_commit_id(WorkspaceName::DEFAULT)
                .unwrap(),
        )?;
        let mut declarations = crate::submodule::ModulesFile::parse(b"")?;
        declarations.add(&path, "source")?;
        let bytes = declarations.to_bytes();
        let modules = RepoPathBuf::from_internal_string(".gitmodules")?;
        let id = repo
            .store()
            .write_file(&modules, &mut bytes.as_slice())
            .block_on()?;
        let mut tree = MergedTreeBuilder::new(current.tree());
        tree.set_or_remove(
            modules,
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::new(vec![]),
            }),
        );
        tree.set_or_remove(path, Some(TreeValue::GitSubmodule(pin.clone())));
        let mut tx = repo.start_transaction();
        let commit = tx
            .repo_mut()
            .new_commit(vec![current.id().clone()], tree.write_tree().block_on()?)
            .write()
            .block_on()?;
        tx.repo_mut()
            .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), commit.id().clone())?;
        let staged = tx.commit("adopt child").block_on()?;
        let transfer = NativeTransfer::prepare_owner(
            &settings,
            owner.clone(),
            &source,
            module.id,
            workspace,
            primary,
            OwnerTarget {
                loader: staged.loader(),
                commit: &commit,
                operation: staged.op_id(),
                path: "child",
            },
        )
        .block_on()?;
        assert_eq!(database.snapshot()?.generation(), generation);
        drop(transfer);
        let recovered_factories = default_backend_factories();
        let owner = recovered_factories.owner_session(&repository)?;
        if startup {
            use crate::workspace::{DefaultWorkspaceLoaderFactory, WorkspaceLoaderFactory as _};
            let workspace = DefaultWorkspaceLoaderFactory.create(&root)?.load(
                &settings,
                &recovered_factories,
                &crate::default_backend_factories::default_working_copy_factories(),
            )?;
            assert_eq!(workspace.working_copy().operation_id(), staged.op_id());
        } else {
            let transfer = NativeTransfer::resume(owner.clone())?.unwrap();
            let loader = recovered_factories.load_repo(&settings, &repository)?;
            transfer.finish(&settings, &loader).block_on()?;
        }
        let registry = ManagedModules::new(repository.clone(), workspace, owner.clone());
        assert_eq!(database.snapshot()?.generation(), generation + 1);
        assert!(database.pending_preparation()?.is_none());
        assert!(!child.join(".kk").exists());
        assert_eq!(fs::read(child.join("dirty"))?, b"unsnapshotted child edits");
        assert_eq!(fs::read(root.join(".gitmodules"))?, bytes);
        assert_eq!(
            crate::submodule::managed_working_copy::ManagedModuleWorkingCopy::saved_commit(
                &registry.scope(module.id)
            )?,
            Some(pin)
        );
        assert!(NativeTransfer::resume(owner)?.is_none());
        Ok(())
    }

    #[test]
    fn durable_transfer_resumes_with_unpublished_owner_and_frozen_source() -> testutils::TestResult
    {
        let directory = testutils::new_temp_dir();
        let mut config = crate::config::StackedConfig::with_defaults();
        config.add_layer(crate::config::ConfigLayer::parse(
            crate::config::ConfigSource::User,
            "user.name='Test User'\nuser.email='test@example.invalid'\n",
        )?);
        let settings = UserSettings::from_config_and_home_dir(config, None)?;
        let factories = default_backend_factories();
        let source_root = directory.path().join("source");
        let destination_root = directory.path().join("destination");
        let alias_root = directory.path().join("source-alias");
        for root in [&source_root, &destination_root] {
            fs::create_dir(root)?;
            let (_, repo) = Workspace::init_owned_internal_git(
                &settings,
                root,
                WorkspaceName::DEFAULT,
                gix::hash::Kind::Sha1,
                &factories,
            )
            .block_on()?;
            if root == &source_root {
                fs::create_dir(&alias_root)?;
                let (alias, _) = Workspace::init_workspace_with_existing_repo(
                    &alias_root,
                    &source_root.join(".kk/repo"),
                    &repo,
                    &*crate::default_backend_factories::default_working_copy_factory(),
                    "alias".into(),
                    None,
                )
                .block_on()?;
                alias.repo_loader().owner_metadata().unwrap().commit()?;
                fs::write(alias_root.join("dirty"), "alias modifications")?;
            }
        }
        fs::write(source_root.join("dirty"), "keep unsnapshotted")?;
        fs::write(
            source_root.join(".kk/config.toml"),
            "test.custom='retained'\n",
        )?;
        let source = source_root.join(".kk/repo");
        let destination = destination_root.join(".kk/repo");
        let source_database = MetadataStore::load(&source.join("metadata.db"), true)?;
        let source_session = source_database.session()?;
        let primary = ManagedWorkspaceStore::new(source.clone(), source_session.scope(ROOT, ROOT))
            .workspace_id(WorkspaceName::DEFAULT)?
            .unwrap();
        let database = MetadataStore::load(&destination.join("metadata.db"), true)?;
        let before = database.snapshot()?.export()?;
        let owner = Arc::new(database.session()?);
        let workspace = ManagedWorkspaceStore::new(destination.clone(), owner.scope(ROOT, ROOT))
            .workspace_id(WorkspaceName::DEFAULT)?
            .unwrap();
        let registry = ManagedModules::new(destination.clone(), workspace, owner.clone());
        owner.begin()?;
        let module = registry.register(ROOT, "adopted", "source")?;
        assert!(
            NativeTransfer::prepare(
                &settings,
                owner.clone(),
                &directory.path().join("absent"),
                module.id,
                workspace,
                primary
            )
            .block_on()
            .is_err()
        );
        assert!(owner.commit().is_err());
        assert_eq!(database.snapshot()?.export()?, before);
        owner.begin()?;
        let module = registry.register(ROOT, "adopted", "source")?;
        // A stale destination registry may name a real directory belonging to
        // another repository. Reject it before a durable plan or any moves.
        ManagedWorkspaceStore::new(destination.clone(), owner.scope(ROOT, ROOT))
            .add(WorkspaceName::DEFAULT, &source_root)?;
        assert!(
            NativeTransfer::prepare(
                &settings,
                owner.clone(),
                &source,
                module.id,
                workspace,
                primary,
            )
            .block_on()
            .is_err()
        );
        assert!(owner.commit().is_err());
        assert!(source_database.pending_preparation()?.is_none());
        assert_eq!(database.snapshot()?.export()?, before);
        owner.begin()?;
        let module = registry.register(ROOT, "adopted", "source")?;
        let source_busy = source_session.lock_filesystem()?;
        assert!(
            NativeTransfer::prepare(
                &settings,
                owner.clone(),
                &source,
                module.id,
                workspace,
                primary
            )
            .block_on()
            .is_err()
        );
        assert!(owner.commit().is_err());
        drop(source_busy);
        assert!(source_database.pending_preparation()?.is_none());
        owner.begin()?;
        let module = registry.register(ROOT, "adopted", "source")?;
        // Failure before destination checkpoint must reopen the untouched source.
        let busy = FileLock::lock(source_root.join(".kk/working_copy/working_copy.lock"))?;
        assert!(
            NativeTransfer::prepare(
                &settings,
                owner.clone(),
                &source,
                module.id,
                workspace,
                primary
            )
            .block_on()
            .is_err()
        );
        drop(busy);
        assert!(source_database.pending_preparation()?.is_none());
        assert_eq!(database.snapshot()?.export()?, before);
        owner.begin()?;
        let module = registry.register(ROOT, "adopted", "source")?;
        let mut transfer = NativeTransfer::prepare(
            &settings,
            owner.clone(),
            &source,
            module.id,
            workspace,
            primary,
        )
        .block_on()?;
        assert!(transfer.install_aliases().is_err());
        assert!(database.pending_preparation()?.is_some());
        assert!(source_database.pending_preparation()?.is_some());
        assert!(source.join("store/git").exists());
        drop(transfer);
        let owner_marker = destination_root.join(".kk/working_copy/owner");
        fs::write(&owner_marker, [99; 16])?;
        assert!(NativeTransfer::resume(Arc::new(database.session()?)).is_err());
        assert!(source.join("store/git").exists());
        fs::write(&owner_marker, workspace)?;
        let source_busy = source_session.lock_filesystem()?;
        assert!(NativeTransfer::resume(Arc::new(database.session()?)).is_err());
        drop(source_busy);
        for _ in 0..2 {
            let recovered = Arc::new(database.session()?);
            let mut transfer = NativeTransfer::resume(recovered)?.unwrap();
            fs::write(&owner_marker, [99; 16])?;
            assert!(transfer.apply_native().is_err());
            fs::write(&owner_marker, workspace)?;
            transfer.apply_native()?;
            let moved = destination.join(&module.git_store);
            drop(crate::git_backend::GitBackend::load(
                &crate::default_backend_factories::git_backend_settings(&settings)?,
                &moved,
            )?);
            assert!(!source.join("store").exists());
            assert_eq!(
                fs::read_to_string(source_root.join("dirty"))?,
                "keep unsnapshotted"
            );
            assert_eq!(database.snapshot()?.generation(), before.generation);
            assert!(database.pending_preparation()?.is_some());
            assert!(source_database.pending_preparation()?.is_some());
        }
        let retired_repository;
        {
            let recovered = Arc::new(database.session()?);
            let mut transfer = NativeTransfer::resume(recovered)?.unwrap();
            transfer.retire_metadata()?;
            // Restore the durable phase corresponding to a crash after physical
            // retirement but before checkpointing Retired.
            transfer.journal.phase = Phase::Retiring;
            transfer
                .owner
                .prepare_filesystem(&serde_json::to_vec(&transfer.journal)?)?;
            transfer.journal.retirement.apply()?;
            retired_repository = transfer.journal.retirement.retired_repository()?.to_owned();
        }
        for _ in 0..2 {
            let recovered = Arc::new(database.session()?);
            let mut transfer = NativeTransfer::resume(recovered)?.unwrap();
            assert!(transfer.apply_native().is_err());
            transfer.retire_metadata()?;
            assert!(!source_root.join(".kk").exists());
            assert_eq!(
                fs::read_to_string(retired_repository.parent().unwrap().join("config.toml"))?,
                "test.custom='retained'\n"
            );
            assert_eq!(
                fs::read_to_string(source_root.join("dirty"))?,
                "keep unsnapshotted"
            );
            assert_eq!(database.snapshot()?.generation(), before.generation);
            assert!(
                MetadataStore::load(&retired_repository.join("metadata.db"), false)?
                    .pending_preparation()?
                    .is_some()
            );
        }
        for _ in 0..2 {
            let recovered = Arc::new(database.session()?);
            let mut transfer = NativeTransfer::resume(recovered)?.unwrap();
            transfer.install_aliases()?;
            let locator = super::super::alias::ModuleAlias::read(&alias_root)?.unwrap();
            assert!(locator.owner_root(&alias_root).is_err());
            assert!(!alias_root.join(".kk/repo").exists());
            assert!(!alias_root.join(".kk/working_copy").exists());
            assert_eq!(
                fs::read_to_string(alias_root.join("dirty"))?,
                "alias modifications"
            );
            assert!(!source_root.join(".kk").exists());
            assert_eq!(database.snapshot()?.generation(), before.generation);
            // Simulate interruption after installing markers but before the
            // completion checkpoint, including a retry of the retirement API.
            transfer.journal.phase = Phase::Aliasing;
            transfer
                .owner
                .prepare_filesystem(&serde_json::to_vec(&transfer.journal)?)?;
            transfer.retire_metadata()?;
        }
        let corrupt = Arc::new(database.session()?);
        let lock = corrupt.lock_filesystem()?;
        let pending = corrupt.pending_preparation()?.unwrap();
        corrupt.resume_preparation(pending.token)?;
        let scope = corrupt.scope(ROOT, ROOT);
        let records = scope.objects(super::super::ARCHIVE_RECORDS, b"")?;
        scope.remove_object(super::super::ARCHIVE_RECORDS, &records[0].0)?;
        corrupt.prepare_filesystem(&pending.intent)?;
        corrupt.abort();
        drop(lock);
        let recovered = Arc::new(database.session()?);
        assert!(NativeTransfer::resume(recovered.clone()).is_err());
        assert!(recovered.commit().is_err());
        assert!(database.pending_preparation()?.is_some());
        assert!(
            MetadataStore::load(&retired_repository.join("metadata.db"), false)?
                .pending_preparation()?
                .is_some()
        );
        Ok(())
    }
}
