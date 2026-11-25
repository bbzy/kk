// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Module lifecycle operations coordinated by the main repository.

use std::path::PathBuf;

use jj_lib::backend::BackendError;
use jj_lib::backend::CommitId;
use jj_lib::metadata::Identity;
use jj_lib::metadata::ROOT;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::submodule::managed::ManagedModules;
use jj_lib::submodule::managed_filesystem::ManagedFilesystem;
use jj_lib::submodule::managed_remote::ManagedModuleRemote;
use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;

use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::command_error::user_error;
use crate::command_error::user_error_with_message;
use crate::formatter::FormatterExt as _;
use crate::ui::Ui;

#[derive(Default)]
pub(super) struct ManagedCheckout {
    pub(super) targets: Vec<(jj_lib::metadata::Identity, jj_lib::backend::CommitId)>,
    pub(super) moves: Vec<(PathBuf, PathBuf)>,
    missing_pins: Vec<(PathBuf, CommitId)>,
    update: Option<jj_lib::submodule::managed_update::ManagedModuleUpdate>,
    temporary_directories: Vec<tempfile::TempDir>,
}

enum LoadLocation {
    Loaded,
    InPlace,
    Cached(PathBuf),
    Missing,
}

struct LoadSelection {
    parent: jj_lib::metadata::Identity,
    path: jj_lib::repo_path::RepoPathBuf,
    module: jj_lib::submodule::Submodule,
    url: String,
    existing: Option<jj_lib::submodule::managed::ManagedModule>,
    directory: PathBuf,
    pin: jj_lib::backend::CommitId,
    previous: Option<jj_lib::backend::CommitId>,
    location: LoadLocation,
    unloaded_in_place: bool,
}

struct UnloadNode {
    parent: jj_lib::metadata::Identity,
    prefix: jj_lib::repo_path::RepoPathBuf,
    modules: Vec<jj_lib::submodule::Submodule>,
    store: Option<std::sync::Arc<jj_lib::store::Store>>,
    loaded: bool,
}

struct ModulePathEntry {
    id: jj_lib::metadata::Identity,
    declaration: jj_lib::submodule::Submodule,
    path: jj_lib::repo_path::RepoPathBuf,
    commit: jj_lib::commit::Commit,
}

struct RemovalTree {
    id: jj_lib::metadata::Identity,
    parent: Option<(
        jj_lib::repo_path::RepoPathBuf,
        jj_lib::repo_path::RepoPathBuf,
    )>,
    commit: jj_lib::commit::Commit,
    declarations: jj_lib::submodule::ModulesFile,
    declarations_changed: bool,
    changes: std::collections::BTreeMap<
        jj_lib::repo_path::RepoPathBuf,
        Option<jj_lib::backend::CommitId>,
    >,
}

struct RemovalSelection {
    parent: jj_lib::repo_path::RepoPathBuf,
    module: jj_lib::submodule::Submodule,
    id: Option<jj_lib::metadata::Identity>,
}

impl ManagedCheckout {
    fn stage_missing_pin(
        &mut self,
        parent: &WorkspaceCommandHelper,
        registry: &ManagedModules,
        id: Identity,
        logical: &std::path::Path,
        loaded_directory: Option<&std::path::Path>,
        target: &CommitId,
    ) -> Result<(), CommandError> {
        let root = parent.workspace_root();
        let path = logical.strip_prefix(root).map_err(std::io::Error::other)?;
        if let Some(directory) = loaded_directory {
            let mut pending = vec![(id, directory.to_owned())];
            let mut clearing = Vec::new();
            while let Some((id, directory)) = pending.pop() {
                ManagedModuleWorkingCopy::check_directory(&directory)?;
                let store = registry
                    .load_store(id, parent.settings())
                    .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
                clearing.push((id, store.root_commit_id().clone()));
                for (path, child) in registry.placements(id)? {
                    if ManagedModuleWorkingCopy::loaded_commit(&registry.scope(child))
                        .map_err(|err| {
                            user_error_with_message("Failed to read module checkout", err)
                        })?
                        .is_some()
                    {
                        let directory = jj_lib::submodule::child_path(&directory, &path)?;
                        if directory.is_dir() {
                            pending.push((child, directory));
                        } else {
                            ManagedModuleWorkingCopy::set_loaded(&registry.scope(child), false)
                                .map_err(|err| {
                                    user_error_with_message("Failed to stage module unload", err)
                                })?;
                        }
                    }
                }
            }
            // Clear descendants before checkout removes their empty gitlink directories.
            self.targets.extend(clearing.into_iter().rev());
        }
        self.missing_pins.push((path.to_owned(), target.clone()));
        Ok(())
    }

    pub(super) async fn prepare(
        &mut self,
        parent: &WorkspaceCommandHelper,
    ) -> Result<(), CommandError> {
        let scope = super::owner_scope(parent)?.unwrap();
        let owner = parent
            .workspace()
            .repo_loader()
            .owner_metadata()
            .unwrap()
            .clone();
        let mut update = jj_lib::submodule::managed_update::ManagedModuleUpdate::lock(
            parent.workspace_root(),
            parent.repo_path().to_owned(),
            scope.workspace_id(),
            owner.clone(),
        )?;
        let commit = parent
            .repo()
            .store()
            .get_commit_async(
                parent
                    .get_wc_commit_id()
                    .ok_or_else(|| user_error("No working-copy revision"))?,
            )
            .await?;
        update.stage_moves(&self.moves)?;
        let prepared = update
            .prepare_owner(
                &self.targets,
                parent.settings(),
                parent.repo().loader(),
                &commit,
                parent.repo().op_id(),
            )
            .await;
        if prepared.is_ok()
            || owner
                .pending_preparation()
                .map(|pending| pending.is_some())
                .unwrap_or(true)
        {
            for temporary in self.temporary_directories.drain(..) {
                let _retained_path = temporary.keep();
            }
        }
        prepared?;
        update.move_directories()?;
        self.update = Some(update);
        Ok(())
    }

    pub(super) async fn finish(
        self,
        ui: &Ui,
        settings: &jj_lib::settings::UserSettings,
    ) -> Result<(), CommandError> {
        let mut update = self
            .update
            .ok_or_else(|| user_error("Owner checkout was not prepared"))?;
        let skipped = update.apply(settings).await?;
        update.publish()?;
        report_skipped_checkouts(ui, skipped)?;
        for (path, target) in self.missing_pins {
            let target = target.hex();
            writeln!(
                ui.warning_default(),
                "Left submodule {} unloaded because commit {target} is missing locally.",
                path.display(),
            )?;
            writeln!(
                ui.hint_default(),
                "From the workspace root, run kk submodule load --revision {target} -- {}",
                crate::cli_util::shell_quote(&path.to_string_lossy()),
            )?;
        }
        Ok(())
    }
}

pub(crate) fn registry(parent: &WorkspaceCommandHelper) -> Result<ManagedModules, CommandError> {
    let scope =
        super::owner_scope(parent)?.ok_or_else(|| user_error("Owner metadata is missing"))?;
    Ok(ManagedModules::new(
        parent.repo_path().to_owned(),
        scope.workspace_id(),
        parent
            .workspace()
            .repo_loader()
            .owner_metadata()
            .unwrap()
            .clone(),
    ))
}

fn report_skipped_checkouts(
    ui: &Ui,
    skipped: Vec<(PathBuf, jj_lib::working_copy::CheckoutStats)>,
) -> std::io::Result<()> {
    for (directory, stats) in skipped {
        writeln!(
            ui.warning_default(),
            "Skipped {} conflicting working-copy updates in submodule {}.",
            stats.skipped_files,
            directory.display(),
        )?;
    }
    Ok(())
}

fn unloaded_path(id: jj_lib::metadata::Identity) -> PathBuf {
    PathBuf::from(".kk/managed-cache/unloaded").join(jj_lib::hex_util::encode_hex(&id))
}

fn check_declaration(
    parent: &WorkspaceCommandHelper,
    registry: &ManagedModules,
    module: &jj_lib::submodule::Submodule,
    id: jj_lib::metadata::Identity,
) -> Result<(), CommandError> {
    let url = jj_lib::submodule::resolve_url(
        parent.workspace_root(),
        parent.repo().as_ref(),
        &module.url,
    )?;
    if registry
        .find(ROOT, &module.name, &url)?
        .is_none_or(|binding| binding.id != id)
    {
        return Err(user_error(format!(
            "Module source changed at {}",
            parent.format_file_path(&module.path)
        )));
    }
    Ok(())
}

async fn adopt_existing(
    parent: &mut WorkspaceCommandHelper,
    path: &jj_lib::repo_path::RepoPathBuf,
    disk: &std::path::Path,
    declarations: &jj_lib::submodule::ModulesFile,
    declared_url: &str,
) -> Result<(), CommandError> {
    use jj_lib::backend::{CopyId, TreeValue};
    use jj_lib::merged_tree_builder::MergedTreeBuilder;
    use jj_lib::metadata::MetadataStore;
    use jj_lib::repo_path::RepoPathBuf;
    use jj_lib::submodule::managed_adoption::{
        inventory,
        transfer::{NativeTransfer, OwnerTarget},
    };
    use jj_lib::workspace::{DefaultWorkspaceLoaderFactory, WorkspaceLoaderFactory as _};

    let source_loader = DefaultWorkspaceLoaderFactory
        .create(disk)
        .map_err(|err| user_error_with_message("Failed to locate source workspace", err))?;
    let source = std::fs::canonicalize(source_loader.repo_path())?;
    if source == std::fs::canonicalize(parent.repo_path())? {
        return Err(user_error("Cannot adopt a workspace of the current owner"));
    }
    let marker = std::fs::read_to_string(source.join("store/type"))?;
    if jj_lib::migration::owner::pending(&source)
        || jj_lib::migration::owner::is_legacy_backend(&marker)
    {
        let maintenance = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(source.join("maintenance.lock"))?;
        maintenance.try_lock().map_err(|err| {
            user_error_with_message("Cannot acquire source metadata migration lock", err)
        })?;
        jj_lib::migration::owner::migrate(parent.settings(), &source)
            .await
            .map_err(|err| {
                user_error_with_message("Cannot migrate adopted repository metadata", err)
            })?;
        // Handoff acquires its own locks after conversion; do not retain the
        // migration guard across source workspace exclusion.
        drop(maintenance);
    }

    jj_lib::submodule::managed_adoption::SourceHandoff::recover_unpublished(
        &source,
        parent.repo().loader().owner_metadata().unwrap(),
    )?;
    let database = MetadataStore::load(&source.join("metadata.db"), false)
        .map_err(|err| user_error_with_message("Failed to open source owner metadata", err))?;
    let export = database
        .snapshot()
        .and_then(|snapshot| snapshot.export())
        .map_err(|err| user_error_with_message("Failed to inspect source owner", err))?;
    let locator = std::fs::read(disk.join(".kk/working_copy/owner"))?;
    let primary: jj_lib::metadata::Identity = locator
        .as_slice()
        .try_into()
        .map_err(|_| user_error("Invalid source workspace identity"))?;
    let workspaces = inventory::workspaces(&export, &source)?;
    let pin = workspaces
        .iter()
        .find(|workspace| workspace.id == primary)
        .and_then(|workspace| workspace.checkout.as_ref())
        .ok_or_else(|| user_error("Source workspace has no saved checkout"))?
        .commit
        .clone();
    if pin.as_bytes().len() != parent.repo().store().commit_id_length() {
        return Err(user_error(
            "Parent and submodule Git object formats must match.",
        ));
    }
    let url = jj_lib::submodule::resolve_url(
        parent.workspace_root(),
        parent.repo().as_ref(),
        declared_url,
    )?;
    let registry = registry(parent)?;
    let module = registry.register(ROOT, path.as_internal_file_string(), &url)?;
    if registry.git_store_path(module.id)?.exists() {
        return Err(user_error("Submodule already has permanent object storage"));
    }
    registry.place(ROOT, path, module.id)?;
    let owner = parent.repo().loader().owner_metadata().unwrap().clone();
    let workspace = super::owner_scope(parent)?.unwrap().workspace_id();
    let current = parent
        .repo()
        .store()
        .get_commit_async(parent.get_wc_commit_id().unwrap())
        .await?;
    let modules_path = RepoPathBuf::from_internal_string(".gitmodules").expect("valid path");
    let bytes = declarations.to_bytes();
    let id = parent
        .repo()
        .store()
        .write_file(&modules_path, &mut bytes.as_slice())
        .await?;
    let mut tree = MergedTreeBuilder::new(current.tree());
    tree.set_or_remove(
        modules_path,
        Some(TreeValue::File {
            id,
            executable: false,
            copy_id: CopyId::new(vec![]),
        }),
    );
    tree.set_or_remove(path.clone(), Some(TreeValue::GitSubmodule(pin.clone())));
    let mut transaction = parent.start_transaction().into_inner();
    transaction
        .repo_mut()
        .rewrite_commit(&current).await
        .set_tree(tree.write_tree().await?)
        .write()
        .await?;
    transaction.repo_mut().rebase_descendants().await?;
    let staged = transaction.commit("adopt existing submodule").await?;
    let commit = staged
        .store()
        .get_commit_async(
            staged
                .view()
                .get_wc_commit_id(parent.workspace_name())
                .unwrap(),
        )
        .await?;
    let mut states = jj_lib::submodule::SubmoduleStates::load_managed(&registry.scope(ROOT))?;
    states.modules.insert(
        path.as_internal_file_string().to_owned(),
        jj_lib::submodule::SubmoduleState {
            url,
            checkout: Some(pin.hex()),
            recorded: Some(pin.hex()),
            observed_change: None,
        },
    );
    states.save_managed(&registry.scope(ROOT))?;
    let transfer = NativeTransfer::prepare_owner(
        parent.settings(),
        owner,
        &source,
        module.id,
        workspace,
        primary,
        OwnerTarget {
            loader: staged.loader(),
            commit: &commit,
            operation: staged.op_id(),
            path: path.as_internal_file_string(),
        },
    )
    .await?;
    transfer.finish(parent.settings(), staged.loader()).await?;
    Ok(())
}

pub(super) async fn add(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    args: &super::AddArgs,
) -> Result<(), CommandError> {
    parent.check_working_copy_writable()?;
    let path = parent.parse_file_path(&args.path)?;
    jj_lib::submodule::validate_path(path.as_internal_file_string())?;
    let mut declarations = jj_lib::submodule::ModulesFile::load(parent.workspace_root())?;
    declarations.add(&path, &args.url)?;
    let current = parent
        .repo()
        .store()
        .get_commit_async(
            parent
                .get_wc_commit_id()
                .ok_or_else(|| user_error("No working-copy revision"))?,
        )
        .await?;
    parent.check_rewritable([current.id()]).await?;
    if !current.tree().path_value(&path).await?.is_absent() {
        return Err(user_error("Submodule destination is already tracked."));
    }
    let disk = jj_lib::submodule::child_path(parent.workspace_root(), &path)?;
    if disk.exists() && std::fs::read_dir(&disk)?.next().is_some() {
        if disk.join(".kk").is_dir() {
            return adopt_existing(parent, &path, &disk, &declarations, &args.url).await;
        }
        return Err(user_error("Submodule destination is not empty"));
    }
    let url =
        jj_lib::submodule::resolve_url(parent.workspace_root(), parent.repo().as_ref(), &args.url)?;
    let registry = registry(parent)?;
    let descriptor = registry.register(ROOT, path.as_internal_file_string(), &url)?;
    let id = descriptor.id;
    let scope = registry.scope(id);
    if ManagedModuleWorkingCopy::loaded_commit(&scope)
        .map_err(|err| user_error_with_message("Failed to read module checkout", err))?
        .is_some()
    {
        return Err(user_error("Module already has a loaded working directory"));
    }
    let store = if registry.git_store_path(id)?.exists() {
        registry.load_store(id, parent.settings())
    } else {
        registry.initialize_store(
            id,
            parent.settings(),
            jj_lib::git::get_git_repo(parent.repo().store())?.object_hash(),
        )
    }
    .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
    let options = jj_lib::git::GitSubprocessOptions::from_settings(parent.settings())?;
    ManagedModuleRemote::new(store, registry.repository_scope(id), options.clone())
        .configure_origin(&url)?;
    let store = registry
        .load_store(id, parent.settings())
        .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
    let saved = ManagedModuleWorkingCopy::saved_commit(&scope)
        .map_err(|err| user_error_with_message("Failed to read saved module pin", err))?;
    let pin = if let Some(saved) = &saved {
        saved.clone()
    } else {
        ManagedModuleRemote::new(store.clone(), registry.repository_scope(id), options)
            .fetch(&mut crate::git_util::GitSubprocessUi::new(ui))
            .await?
            .ok_or_else(|| user_error("Submodule remote has no default branch commit."))?
    };
    if &pin == store.root_commit_id() {
        return Err(user_error("Submodule has no native Git commit"));
    }
    let commit = store.get_commit_async(&pin).await?;
    let cached = parent.workspace_root().join(unloaded_path(id));
    let (temporary, source) = if saved.is_some() && cached.is_dir() {
        ManagedModuleWorkingCopy::set_loaded(&scope, true)
            .map_err(|err| user_error_with_message("Failed to prepare cached module", err))?;
        (None, cached)
    } else {
        let cache_root = parent.workspace_root().join(".kk/managed-cache");
        let staging = cache_root.join("prepared");
        std::fs::create_dir_all(&staging)?;
        let temporary = tempfile::Builder::new()
            .prefix("module-")
            .tempdir_in(staging)?;
        let cache = cache_root.join(jj_lib::hex_util::encode_hex(&id));
        std::fs::create_dir_all(&cache)?;
        let settings = jj_lib::local_working_copy::TreeStateSettings::try_from_user_settings(
            parent.settings(),
        )?;
        let prepared = if saved.is_some() {
            ManagedModuleWorkingCopy::recreate_missing(
                store.clone(),
                temporary.path().to_owned(),
                cache,
                &settings,
                scope.clone(),
                &pin,
            )
            .await
        } else {
            ManagedModuleWorkingCopy::initialize(
                store.clone(),
                temporary.path().to_owned(),
                cache,
                &settings,
                scope.clone(),
                &pin,
            )
            .await
        };
        prepared.map_err(|err| user_error_with_message("Failed to prepare module files", err))?;
        let source = temporary.path().to_owned();
        (Some(temporary), source)
    };
    registry.place(ROOT, &path, id)?;
    let mut states = jj_lib::submodule::SubmoduleStates::load_managed(&registry.scope(ROOT))?;
    states.modules.insert(
        path.as_internal_file_string().to_owned(),
        jj_lib::submodule::SubmoduleState {
            url,
            checkout: Some(pin.hex()),
            recorded: Some(pin.hex()),
            observed_change: Some(commit.change_id().reverse_hex()),
        },
    );
    states.save_managed(&registry.scope(ROOT))?;
    if disk.is_dir() {
        std::fs::remove_dir(&disk)?;
    }
    std::fs::create_dir_all(disk.parent().unwrap())?;
    let moves = vec![(
        source
            .strip_prefix(parent.workspace_root())
            .unwrap()
            .to_owned(),
        PathBuf::from(path.as_internal_file_string()),
    )];
    let owner = parent
        .workspace()
        .repo_loader()
        .owner_metadata()
        .unwrap()
        .clone();
    let result = super::rewrite_modules_with_moves(
        ui,
        parent,
        &declarations,
        vec![(path, Some(pin))],
        moves,
    )
    .await;
    if owner
        .pending_preparation()
        .map(|pending| pending.is_some())
        .unwrap_or(true)
        && let Some(temporary) = temporary
    {
        let _retained_path = temporary.keep();
    }
    result
}

async fn check_clean_module_files(
    parent: &WorkspaceCommandHelper,
    registry: &ManagedModules,
    id: jj_lib::metadata::Identity,
    directory: &std::path::Path,
    commit: &jj_lib::commit::Commit,
) -> Result<(), CommandError> {
    let store = commit.store();
    let mut settings =
        jj_lib::local_working_copy::TreeStateSettings::try_from_user_settings(parent.settings())?;
    // Cached directories are outside the owner's watch. Compare actual file
    // state before any checkout can replace tracked content.
    settings.fsmonitor_settings = jj_lib::fsmonitor::FsmonitorSettings::None;
    ManagedModuleWorkingCopy::check_directory(directory)?;
    let mut tree = jj_lib::local_working_copy::TreeState::load_managed(
        store.clone(),
        directory.to_owned(),
        parent
            .workspace_root()
            .join(".kk/managed-cache")
            .join(jj_lib::hex_util::encode_hex(&id)),
        &settings,
        registry.scope(id),
    )
    .map_err(|err| user_error_with_message("Failed to read module file state", err))?;
    let none = jj_lib::matchers::NothingMatcher;
    let all = jj_lib::matchers::EverythingMatcher;
    let mut options = parent
        .env()
        .snapshot_options_with_start_tracking_matcher(store, &none)?;
    options.force_tracking_matcher = &all;
    options.base_ignores =
        crate::cli_util::base_ignores_for_workspace(parent.command_helper(), directory, store)?;
    let (_, stats) = tree.snapshot(&options).await?;
    if !stats.untracked_paths.is_empty() || !stats.invalid_utf8_paths.is_empty() {
        return Err(user_error("Submodule has untracked or ignored files"));
    }
    if tree.current_tree().tree_ids_and_labels() != commit.tree().tree_ids_and_labels() {
        return Err(user_error("Submodule has unpublished local changes"));
    }
    // Also checks independent repository directories and unresolved conflicts.
    jj_lib::submodule::check_files(directory, commit).await?;
    Ok(())
}

async fn check_removable(
    parent: &WorkspaceCommandHelper,
    registry: &ManagedModules,
    root_id: jj_lib::metadata::Identity,
    directory: Option<PathBuf>,
) -> Result<(Vec<jj_lib::metadata::Identity>, Vec<PathBuf>), CommandError> {
    let mut pending = vec![(root_id, directory)];
    let mut checked = std::collections::HashSet::new();
    let mut identities = Vec::new();
    let mut caches = Vec::new();
    while let Some((id, directory)) = pending.pop() {
        if !checked.insert(id) {
            return Err(user_error("Cyclic module placement"));
        }
        let scope = registry.scope(id);
        let cached = parent.workspace_root().join(unloaded_path(id));
        let directory = directory
            .filter(|path| path.is_dir())
            .or_else(|| cached.is_dir().then(|| cached.clone()));
        let saved = ManagedModuleWorkingCopy::saved_commit(&scope)
            .map_err(|err| user_error_with_message("Failed to read module checkout", err))?;
        if let Some(pin) = saved {
            let store = registry
                .load_store(id, parent.settings())
                .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
            let commit = store.get_commit_async(&pin).await?;
            let remote = ManagedModuleRemote::new(
                store.clone(),
                registry.repository_scope(id),
                jj_lib::git::GitSubprocessOptions::from_settings(parent.settings())?,
            );
            if !remote.is_published(&pin).await? {
                return Err(user_error("Submodule has unpublished commits"));
            }
            if let Some(directory) = &directory {
                check_clean_module_files(parent, registry, id, directory, &commit).await?;
            }
            identities.push(id);
        } else if let Some(directory) = &directory
            && std::fs::read_dir(directory)?.next().is_some()
        {
            return Err(user_error("Submodule directory is not empty"));
        }
        for (path, child) in registry.placements(id)? {
            pending.push((
                child,
                directory
                    .as_ref()
                    .map(|directory| directory.join(path.as_internal_file_string())),
            ));
        }
        if cached.is_dir() {
            caches.push(cached);
        }
    }
    Ok((identities, caches))
}

pub(super) async fn remove(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    paths: &[String],
) -> Result<(), CommandError> {
    parent.check_working_copy_writable()?;
    let direct = super::select(parent, &[])?;
    for path in paths {
        let requested = parent.parse_file_path(path)?;
        if !direct.iter().any(|module| module.path == requested) {
            return remove_nested(ui, parent, paths).await;
        }
    }
    let selected = super::select(parent, paths)?;
    let registry = registry(parent)?;
    let placements = registry
        .placements(ROOT)?
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut declarations = jj_lib::submodule::ModulesFile::load(parent.workspace_root())?;
    let mut states = jj_lib::submodule::SubmoduleStates::load_managed(&registry.scope(ROOT))?;
    let mut moves = Vec::new();
    let mut cleanup = Vec::new();
    let mut identities = Vec::new();
    for module in &selected {
        let disk = jj_lib::submodule::child_path(parent.workspace_root(), &module.path)?;
        if let Some(id) = placements.get(&module.path) {
            let loaded = ManagedModuleWorkingCopy::loaded_commit(&registry.scope(*id))
                .map_err(|err| user_error_with_message("Failed to read module checkout", err))?
                .is_some();
            if !loaded && disk.is_dir() && std::fs::read_dir(&disk)?.next().is_some() {
                return Err(user_error("Submodule directory contains unmanaged files"));
            }
            let (checked, caches) =
                check_removable(parent, &registry, *id, loaded.then(|| disk.clone())).await?;
            identities.extend(checked);
            cleanup.extend(caches);
            if loaded && disk.is_dir() {
                let destination = unloaded_path(*id);
                if parent.workspace_root().join(&destination).exists() {
                    return Err(user_error(
                        "Submodule already has a cached working directory",
                    ));
                }
                std::fs::create_dir_all(
                    parent.workspace_root().join(destination.parent().unwrap()),
                )?;
                cleanup.push(parent.workspace_root().join(&destination));
                moves.push((
                    PathBuf::from(module.path.as_internal_file_string()),
                    destination,
                ));
            }
        } else if disk.is_dir() && std::fs::read_dir(&disk)?.next().is_some() {
            return Err(user_error("Submodule directory is not empty"));
        }
    }
    for id in identities {
        ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), false)
            .map_err(|err| user_error_with_message("Failed to prepare module removal", err))?;
    }
    for module in &selected {
        registry.remove_placement(ROOT, &module.path)?;
        declarations.remove(&module.name);
        states.modules.remove(module.path.as_internal_file_string());
    }
    states.save_managed(&registry.scope(ROOT))?;
    super::rewrite_modules_with_moves(
        ui,
        parent,
        &declarations,
        selected
            .into_iter()
            .map(|module| (module.path, None))
            .collect(),
        moves,
    )
    .await?;
    for directory in cleanup {
        if directory.is_dir() {
            std::fs::remove_dir_all(directory)?;
        }
    }
    Ok(())
}

async fn removal_tree(
    id: jj_lib::metadata::Identity,
    parent: Option<(
        jj_lib::repo_path::RepoPathBuf,
        jj_lib::repo_path::RepoPathBuf,
    )>,
    commit: jj_lib::commit::Commit,
) -> Result<RemovalTree, CommandError> {
    use futures::AsyncReadExt as _;
    let path = jj_lib::repo_path::RepoPath::from_internal_string(".gitmodules").unwrap();
    let value = commit.tree().path_value(path).await?;
    let mut bytes = Vec::new();
    if let Some(jj_lib::backend::TreeValue::File { id, .. }) = value.as_normal() {
        commit
            .store()
            .read_file(path, id)
            .await?
            .read_to_end(&mut bytes)
            .await?;
    } else if !value.is_absent() {
        return Err(user_error(
            "Cannot remove modules from an unresolved .gitmodules file",
        ));
    }
    Ok(RemovalTree {
        id,
        parent,
        commit,
        declarations: jj_lib::submodule::ModulesFile::parse(&bytes)?,
        declarations_changed: false,
        changes: Default::default(),
    })
}

/// Groups edits by native tree, then publishes all ancestor pins and physical
/// updates through one owner transaction, including unloaded ancestor caches.
async fn remove_nested(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    paths: &[String],
) -> Result<(), CommandError> {
    use jj_lib::backend::{CopyId, TreeValue};
    use jj_lib::matchers::Matcher as _;
    use jj_lib::repo_path::RepoPathBuf;

    let root = parent
        .repo()
        .store()
        .get_commit_async(
            parent
                .get_wc_commit_id()
                .ok_or_else(|| user_error("No working-copy revision"))?,
        )
        .await?;
    parent.check_rewritable([root.id()]).await?;
    let registry = registry(parent)?;
    let requested = paths
        .iter()
        .map(|path| parent.parse_file_path(path))
        .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
    for path in &requested {
        jj_lib::submodule::validate_path(path.as_internal_file_string())?;
        if requested
            .iter()
            .any(|other| other != path && path.starts_with(other))
        {
            return Err(user_error(
                "Cannot remove overlapping module paths in one request",
            ));
        }
    }
    let sparse = jj_lib::matchers::PrefixMatcher::new(parent.working_copy().sparse_patterns()?);
    let mut trees = std::collections::BTreeMap::new();
    trees.insert(
        RepoPathBuf::root(),
        removal_tree(ROOT, None, root.clone()).await?,
    );
    let mut selected = Vec::new();
    for requested in requested {
        let mut prefix = RepoPathBuf::root();
        loop {
            let node = &trees[&prefix];
            let module = node
                .declarations
                .modules()?
                .into_iter()
                .find(|module| {
                    let path = module
                        .path
                        .components()
                        .fold(prefix.clone(), |path, part| path.join(part));
                    requested.starts_with(&path)
                })
                .ok_or_else(|| {
                    user_error(format!(
                        "No submodule at {}",
                        parent.format_file_path(&requested)
                    ))
                })?;
            let full_path = module
                .path
                .components()
                .fold(prefix.clone(), |path, part| path.join(part));
            if prefix.is_root() && !sparse.matches(&full_path) {
                return Err(user_error("Cannot remove a sparse-excluded submodule"));
            }
            let logical = parent
                .workspace_root()
                .join(prefix.as_internal_file_string());
            let url = jj_lib::submodule::resolve_url_for_store(
                &logical,
                node.commit.store(),
                &module.url,
            )?;
            let existing = registry.find(node.id, &module.name, &url)?;
            if registry.placements(node.id)?.iter().any(|(path, placed)| {
                path == &module.path && existing.as_ref().is_none_or(|module| module.id != *placed)
            }) {
                return Err(user_error(
                    "Module destination is bound to a different source",
                ));
            }
            if requested == full_path {
                selected.push(RemovalSelection {
                    parent: prefix,
                    module,
                    id: existing.map(|module| module.id),
                });
                break;
            }
            if !trees.contains_key(&full_path) {
                let descriptor = registry.register(node.id, &module.name, &url)?;
                registry.place(node.id, &module.path, descriptor.id)?;
                let value = node.commit.tree().path_value(&module.path).await?;
                let Some(TreeValue::GitSubmodule(pin)) = value.as_normal() else {
                    return Err(user_error(
                        "Missing or conflicted ancestor submodule gitlink",
                    ));
                };
                let store = if registry.git_store_path(descriptor.id)?.exists() {
                    registry.load_store(descriptor.id, parent.settings())
                } else {
                    registry.initialize_store(
                        descriptor.id,
                        parent.settings(),
                        jj_lib::git::get_git_repo(parent.repo().store())?.object_hash(),
                    )
                }
                .map_err(|err| user_error_with_message("Failed to open ancestor module", err))?;
                let options = jj_lib::git::GitSubprocessOptions::from_settings(parent.settings())?;
                ManagedModuleRemote::new(
                    store,
                    registry.repository_scope(descriptor.id),
                    options.clone(),
                )
                .configure_origin(&url)?;
                let store = registry
                    .load_store(descriptor.id, parent.settings())
                    .map_err(|err| {
                        user_error_with_message("Failed to open ancestor module", err)
                    })?;
                ManagedModuleRemote::new(
                    store.clone(),
                    registry.repository_scope(descriptor.id),
                    options,
                )
                .resolve_revision(&pin.hex(), &mut crate::git_util::GitSubprocessUi::new(ui))
                .await?;
                let commit = store.get_commit_async(pin).await?;
                trees.insert(
                    full_path.clone(),
                    removal_tree(descriptor.id, Some((prefix, module.path)), commit).await?,
                );
            }
            prefix = full_path;
        }
    }

    // Validate every retained ancestor and every removal before staging any pin
    // or directory change. Hidden cached files are checked against their bytes.
    let mut physical = std::collections::HashMap::new();
    for node in trees.values().filter(|node| node.id != ROOT) {
        if let Some(saved) = ManagedModuleWorkingCopy::saved_commit(&registry.scope(node.id))
            .map_err(|err| user_error_with_message("Failed to read ancestor checkout", err))?
        {
            let directory = registry.working_directory(parent.workspace_root(), node.id)?;
            if directory.is_dir() {
                if saved != *node.commit.id() {
                    return Err(user_error(
                        "Ancestor checkout differs from its recorded pin; load it before removal",
                    ));
                }
                check_clean_module_files(parent, &registry, node.id, &directory, &node.commit)
                    .await?;
                physical.insert(node.id, directory);
            }
        }
    }
    let mut identities = std::collections::HashSet::new();
    let mut cleanup = std::collections::BTreeSet::new();
    let mut moves = Vec::new();
    for selection in &selected {
        let ancestor = &trees[&selection.parent];
        let directory = registry.working_directory(parent.workspace_root(), ancestor.id)?;
        let disk = jj_lib::submodule::child_path(&directory, &selection.module.path)?;
        if let Some(id) = selection.id {
            let loaded = ManagedModuleWorkingCopy::loaded_commit(&registry.scope(id))
                .map_err(|err| user_error_with_message("Failed to read module checkout", err))?
                .is_some();
            if !loaded && disk.is_dir() && std::fs::read_dir(&disk)?.next().is_some() {
                return Err(user_error("Submodule directory contains unmanaged files"));
            }
            let (checked, caches) =
                check_removable(parent, &registry, id, loaded.then(|| disk.clone())).await?;
            identities.extend(checked);
            cleanup.extend(caches);
            if loaded && disk.is_dir() {
                let destination = unloaded_path(id);
                if parent.workspace_root().join(&destination).exists() {
                    return Err(user_error(
                        "Submodule already has a cached working directory",
                    ));
                }
                std::fs::create_dir_all(
                    parent.workspace_root().join(destination.parent().unwrap()),
                )?;
                cleanup.insert(parent.workspace_root().join(&destination));
                moves.push((
                    disk.strip_prefix(parent.workspace_root())
                        .map_err(internal_path_error)?
                        .to_owned(),
                    destination,
                ));
            }
        } else if disk.is_dir() && std::fs::read_dir(&disk)?.next().is_some() {
            return Err(user_error("Submodule directory is not empty"));
        }
    }
    for id in identities {
        ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), false)
            .map_err(|err| user_error_with_message("Failed to prepare module removal", err))?;
    }
    for selection in selected {
        let node = trees.get_mut(&selection.parent).unwrap();
        registry.remove_placement(node.id, &selection.module.path)?;
        node.declarations.remove(&selection.module.name);
        node.declarations_changed = true;
        node.changes.insert(selection.module.path.clone(), None);
        let mut states =
            jj_lib::submodule::SubmoduleStates::load_managed(&registry.scope(node.id))?;
        states
            .modules
            .remove(selection.module.path.as_internal_file_string());
        states.save_managed(&registry.scope(node.id))?;
    }
    let mut order = trees.keys().cloned().collect::<Vec<_>>();
    order.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    let mut targets = Vec::new();
    let mut root_tree = None;
    for path in order {
        let node = trees.remove(&path).unwrap();
        let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(node.commit.tree());
        if node.declarations_changed {
            let path = RepoPathBuf::from_internal_string(".gitmodules").unwrap();
            let bytes = node.declarations.to_bytes();
            let id = node
                .commit
                .store()
                .write_file(&path, &mut bytes.as_slice())
                .await?;
            tree.set_or_remove(
                path,
                Some(TreeValue::File {
                    id,
                    executable: false,
                    copy_id: CopyId::new(vec![]),
                }),
            );
        }
        for (path, pin) in node.changes {
            tree.set_or_remove(path, pin.map(TreeValue::GitSubmodule));
        }
        let tree = tree.write_tree().await?;
        if node.id == ROOT {
            root_tree = Some(tree);
            continue;
        }
        let updated = ManagedModuleWorkingCopy::write_tree_update(
            node.commit.store().clone(),
            &registry.scope(node.id),
            root.change_id(),
            parent.settings(),
            &node.commit,
            &tree,
        )
        .await
        .map_err(|err| user_error_with_message("Failed to update ancestor module", err))?;
        let has_checkout = ManagedModuleWorkingCopy::saved_commit(&registry.scope(node.id))
            .map_err(|err| user_error_with_message("Failed to read ancestor checkout", err))?
            .is_some();
        if has_checkout {
            ManagedModuleWorkingCopy::prepare_pin(&registry.scope(node.id), updated.id())
                .map_err(|err| user_error_with_message("Failed to stage ancestor checkout", err))?;
            if physical.contains_key(&node.id) {
                targets.push((node.id, updated.id().clone()));
            } else {
                ManagedModuleWorkingCopy::set_loaded(&registry.scope(node.id), false).map_err(
                    |err| user_error_with_message("Failed to stage missing ancestor", err),
                )?;
            }
        }
        let (ancestor, relative) = node.parent.unwrap();
        let ancestor = trees.get_mut(&ancestor).unwrap();
        ancestor
            .changes
            .insert(relative.clone(), Some(updated.id().clone()));
        let mut states =
            jj_lib::submodule::SubmoduleStates::load_managed(&registry.scope(ancestor.id))?;
        if let Some(mut state) = states.modules.get_mut(relative.as_internal_file_string()) {
            state.recorded = Some(updated.id().hex());
            if has_checkout {
                state.checkout = Some(updated.id().hex());
                state.observed_change = Some(updated.change_id().reverse_hex());
            }
        }
        states.save_managed(&registry.scope(ancestor.id))?;
    }
    let mut tx = parent.start_transaction();
    for (source, destination) in moves {
        tx.add_owner_module_move(source, destination);
    }
    for (id, pin) in targets.into_iter().rev() {
        tx.add_owner_module_target(id, pin);
    }
    tx.repo_mut()
        .rewrite_commit(&root).await
        .set_tree(root_tree.unwrap())
        .write()
        .await?;
    tx.finish(ui, "remove nested submodules").await?;
    for directory in cleanup {
        if directory.is_dir() {
            std::fs::remove_dir_all(directory)?;
        }
    }
    Ok(())
}

fn internal_path_error(err: std::path::StripPrefixError) -> CommandError {
    user_error_with_message("Module directory is outside its owner workspace", err)
}

pub(super) async fn load_revision(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    paths: &[String],
    revision: &str,
    recursive: bool,
) -> Result<(), CommandError> {
    use jj_lib::matchers::Matcher as _;
    if paths.len() != 1 {
        return Err(user_error("--revision requires exactly one submodule path"));
    }
    parent.check_working_copy_writable()?;
    parent
        .check_rewritable([parent
            .get_wc_commit_id()
            .ok_or_else(|| user_error("No working-copy revision"))?])
        .await?;
    let requested = parent.parse_file_path(&paths[0])?;
    if !super::select(parent, &[])?
        .iter()
        .any(|module| module.path == requested)
    {
        return load_nested_revision(ui, parent, paths, &requested, revision, recursive).await;
    }
    let mut selected = super::select(parent, paths)?;
    let module = selected.pop().unwrap();
    let recorded = jj_lib::submodule::gitlink(
        parent.repo().as_ref(),
        parent.workspace_name(),
        &module.path,
    )
    .await?
    .ok_or_else(|| user_error("Missing submodule gitlink"))?;
    if !jj_lib::matchers::PrefixMatcher::new(parent.working_copy().sparse_patterns()?)
        .matches(&module.path)
    {
        return Err(user_error(
            "Cannot load --revision for a sparse-excluded submodule",
        ));
    }
    let registry = registry(parent)?;
    let url = jj_lib::submodule::resolve_url(
        parent.workspace_root(),
        parent.repo().as_ref(),
        &module.url,
    )?;
    let descriptor = match registry.find(ROOT, &module.name, &url)? {
        Some(existing) => existing,
        None => registry.register(ROOT, &module.name, &url)?,
    };
    let id = descriptor.id;
    if let Some((_, placed)) = registry
        .placements(ROOT)?
        .into_iter()
        .find(|(path, _)| path == &module.path)
        && placed != id
    {
        return Err(user_error(
            "Module destination is bound to a different source",
        ));
    }
    let directory = jj_lib::submodule::child_path(parent.workspace_root(), &module.path)?;
    let checkout = ManagedModuleWorkingCopy::checkout_state(&registry.scope(id))
        .map_err(|err| user_error_with_message("Failed to read module checkout", err))?;
    let loaded = checkout.as_ref().is_some_and(|(_, loaded)| *loaded) && directory.is_dir();
    let unloaded_in_place = ManagedModuleWorkingCopy::unloaded_in_place(&registry.scope(id))
        .map_err(|err| user_error_with_message("Failed to read module checkout", err))?;
    if loaded || unloaded_in_place {
        ManagedModuleWorkingCopy::check_directory(&directory)?;
    } else if directory.exists() && std::fs::read_dir(&directory)?.next().is_some() {
        return Err(user_error(format!(
            "Module destination is not empty: {}",
            directory.display()
        )));
    }
    let store = if registry.git_store_path(id)?.exists() {
        registry.load_store(id, parent.settings())
    } else {
        let hash = jj_lib::git::get_git_repo(parent.repo().store())?.object_hash();
        registry.initialize_store(id, parent.settings(), hash)
    }
    .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
    ManagedModuleRemote::new(
        store,
        registry.repository_scope(id),
        jj_lib::git::GitSubprocessOptions::from_settings(parent.settings())?,
    )
    .configure_origin(&url)?;
    let store = registry
        .load_store(id, parent.settings())
        .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
    let remote = ManagedModuleRemote::new(
        store.clone(),
        registry.repository_scope(id),
        jj_lib::git::GitSubprocessOptions::from_settings(parent.settings())?,
    );
    let target = remote
        .resolve_revision(revision, &mut crate::git_util::GitSubprocessUi::new(ui))
        .await?;
    if loaded
        && checkout
            .as_ref()
            .is_some_and(|(current, _)| current == &target)
        && target == recorded
        && !recursive
    {
        return Ok(());
    }

    // A missing directory cannot participate in the parent's checkout planner.
    // Keep the root pin rewrite staged until load checkpoints all module files.
    if !loaded && checkout.as_ref().is_some_and(|(_, loaded)| *loaded) {
        ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), false)
            .map_err(|err| user_error_with_message("Failed to prepare missing module", err))?;
    }
    registry.place(ROOT, &module.path, id)?;
    super::rewrite_pin(ui, parent, &module.path, &target).await?;
    load_impl(ui, parent, paths, recursive, None, false).await
}

/// Resolves declarations through native trees, including unloaded ancestors.
/// It fetches objects as needed but never creates or changes working files.
async fn module_path(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    registry: &ManagedModules,
    requested: &jj_lib::repo_path::RepoPath,
    revision: &str,
) -> Result<Vec<ModulePathEntry>, CommandError> {
    use jj_lib::backend::TreeValue;
    use jj_lib::matchers::Matcher as _;
    use jj_lib::repo_path::RepoPathBuf;

    let root = parent
        .repo()
        .store()
        .get_commit_async(
            parent
                .get_wc_commit_id()
                .ok_or_else(|| user_error("No working-copy revision"))?,
        )
        .await?;
    let mut commit = root;
    let mut id = ROOT;
    let mut prefix = RepoPathBuf::root();
    let mut entries = Vec::new();
    let sparse = jj_lib::matchers::PrefixMatcher::new(parent.working_copy().sparse_patterns()?);
    loop {
        let mut selected = None;
        for module in modules_in_commit(&commit).await? {
            let path = if prefix.is_root() {
                module.path.clone()
            } else {
                RepoPathBuf::from_internal_string(format!(
                    "{}/{}",
                    prefix.as_internal_file_string(),
                    module.path.as_internal_file_string()
                ))
                .map_err(user_error)?
            };
            if requested.starts_with(&path) {
                if selected.is_some() {
                    return Err(user_error("Overlapping module declarations"));
                }
                selected = Some((module, path));
            }
        }
        let (module, path) = selected.ok_or_else(|| {
            user_error(format!(
                "No submodule at {}",
                parent.format_file_path(requested),
            ))
        })?;
        if id == ROOT && !sparse.matches(&path) {
            return Err(user_error(
                "Cannot load --revision for a sparse-excluded submodule",
            ));
        }
        let pin = commit.tree().path_value(&module.path).await?;
        let Some(TreeValue::GitSubmodule(pin)) = pin.as_normal() else {
            return Err(user_error("Missing or conflicted submodule gitlink"));
        };
        let logical = parent
            .workspace_root()
            .join(prefix.as_internal_file_string());
        let url = jj_lib::submodule::resolve_url_for_store(&logical, commit.store(), &module.url)?;
        let descriptor = registry.register(id, &module.name, &url)?;
        if registry
            .placements(id)?
            .iter()
            .any(|(existing, placed)| existing == &module.path && *placed != descriptor.id)
        {
            return Err(user_error(
                "Module destination is bound to a different source",
            ));
        }
        let store = if registry.git_store_path(descriptor.id)?.exists() {
            registry.load_store(descriptor.id, parent.settings())
        } else {
            registry.initialize_store(
                descriptor.id,
                parent.settings(),
                jj_lib::git::get_git_repo(parent.repo().store())?.object_hash(),
            )
        }
        .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
        let options = jj_lib::git::GitSubprocessOptions::from_settings(parent.settings())?;
        ManagedModuleRemote::new(
            store,
            registry.repository_scope(descriptor.id),
            options.clone(),
        )
        .configure_origin(&url)?;
        let store = registry
            .load_store(descriptor.id, parent.settings())
            .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
        // Intermediate trees are needed to resolve declarations. At the leaf,
        // only the requested target is needed; the old pin may be unavailable.
        let recorded = pin.hex();
        let selected_revision = if requested == path.as_ref() {
            revision
        } else {
            &recorded
        };
        let resolved = ManagedModuleRemote::new(
            store.clone(),
            registry.repository_scope(descriptor.id),
            options,
        )
        .resolve_revision(
            selected_revision,
            &mut crate::git_util::GitSubprocessUi::new(ui),
        )
        .await?;
        commit = store.get_commit_async(&resolved).await?;
        id = descriptor.id;
        prefix = path.clone();
        entries.push(ModulePathEntry {
            id,
            declaration: module,
            path,
            commit: commit.clone(),
        });
        if requested == prefix.as_ref() {
            return Ok(entries);
        }
    }
}

async fn load_nested_revision(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    paths: &[String],
    requested: &jj_lib::repo_path::RepoPath,
    revision: &str,
    recursive: bool,
) -> Result<(), CommandError> {
    use jj_lib::backend::TreeValue;

    let registry = registry(parent)?;
    let entries = module_path(ui, parent, &registry, requested, revision).await?;
    let leaf = entries.last().unwrap();
    let mut target = leaf.commit.id().clone();
    let owner = parent
        .repo()
        .store()
        .get_commit_async(parent.get_wc_commit_id().unwrap())
        .await?;
    for pair in entries.windows(2).rev() {
        let ancestor = &pair[0];
        let child = &pair[1];
        let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(ancestor.commit.tree());
        tree.set_or_remove(
            child.declaration.path.clone(),
            Some(TreeValue::GitSubmodule(target)),
        );
        let tree = tree.write_tree().await?;
        target = ManagedModuleWorkingCopy::write_tree_update(
            ancestor.commit.store().clone(),
            &registry.scope(ancestor.id),
            owner.change_id(),
            parent.settings(),
            &ancestor.commit,
            &tree,
        )
        .await
        .map_err(|err| user_error_with_message("Failed to update ancestor module", err))?
        .id()
        .clone();
    }
    super::rewrite_pin(ui, parent, &entries[0].path, &target).await?;
    load_impl(ui, parent, paths, recursive, None, false).await
}

async fn prepare_nested_checkout(
    parent: &WorkspaceCommandHelper,
    registry: &ManagedModules,
    id: jj_lib::metadata::Identity,
    directory: &std::path::Path,
    logical_directory: &std::path::Path,
    old: &jj_lib::commit::Commit,
    new: &jj_lib::commit::Commit,
    restore_cached: bool,
    mut owner_checkout: Option<&mut ManagedCheckout>,
) -> Result<Vec<(Identity, CommitId)>, CommandError> {
    use jj_lib::backend::TreeValue;

    let mut pending = vec![(
        id,
        directory.to_owned(),
        logical_directory.to_owned(),
        old.clone(),
        new.clone(),
    )];
    let mut targets = Vec::new();
    while let Some((id, directory, logical_directory, old, new)) = pending.pop() {
        let modules = if parent.command_helper().is_bundle_sync() {
            discover_in_commit(&new, &logical_directory).await?
        } else {
            modules_in_commit(&new).await?
        };
        let declarations = modules
            .into_iter()
            .map(|module| (module.path.clone(), module))
            .collect::<std::collections::BTreeMap<_, _>>();
        let mut states = jj_lib::submodule::SubmoduleStates::load_managed(&registry.scope(id))?;
        let mut changed = false;
        for (path, descendant) in registry.placements(id)? {
            let Some((actual, loaded)) = ManagedModuleWorkingCopy::checkout_state(
                &registry.scope(descendant),
            )
            .map_err(|err| user_error_with_message("Failed to read nested module checkout", err))?
            else {
                continue;
            };
            let disk = if loaded {
                jj_lib::submodule::child_path(&directory, &path)?
            } else if restore_cached
                && !ManagedModuleWorkingCopy::unloaded_in_place(&registry.scope(descendant))
                    .map_err(|err| {
                        user_error_with_message("Failed to read nested module checkout", err)
                    })?
                && old.tree().path_value(&path).await?.as_normal()
                    == Some(&TreeValue::GitSubmodule(actual.clone()))
            {
                registry.working_directory(parent.workspace_root(), descendant)?
            } else {
                continue;
            };
            let missing = match disk.symlink_metadata() {
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => true,
                Err(err) => return Err(err.into()),
                Ok(metadata) if !metadata.is_dir() => {
                    return Err(user_error("Nested module directory is not a directory"));
                }
                Ok(_) => false,
            };
            if missing
                && (!restore_cached
                    || old.tree().path_value(&path).await?.as_normal()
                        != Some(&TreeValue::GitSubmodule(actual.clone())))
            {
                continue;
            }
            let descriptor = registry.get(descendant)?;
            let source_matches = if let Some(module) = declarations.get(&path) {
                descriptor.name == module.name
                    && descriptor.url
                        == jj_lib::submodule::resolve_url_for_store(
                            &logical_directory,
                            new.store(),
                            &module.url,
                        )?
            } else {
                false
            };
            let value = new.tree().path_value(&path).await?;
            let Some(TreeValue::GitSubmodule(target)) = value.as_normal() else {
                return Err(user_error(
                    "Nested module removal requires a recoverable directory move",
                ));
            };
            if !source_matches {
                return Err(user_error(
                    "Nested module source changes require a recoverable placement transition",
                ));
            }
            if target != &actual {
                let store = registry
                    .load_store(descendant, parent.settings())
                    .map_err(|err| {
                        user_error_with_message("Failed to open nested module objects", err)
                    })?;
                let before = store.get_commit_async(&actual).await?;
                let logical = logical_directory.join(path.as_internal_file_string());
                let after = match store.get_commit_async(target).await {
                    Ok(commit) => commit,
                    Err(BackendError::ObjectNotFound { .. })
                        if let Some(checkout) = owner_checkout.as_deref_mut() =>
                    {
                        checkout.stage_missing_pin(
                            parent,
                            registry,
                            descendant,
                            &logical,
                            (loaded && !missing).then_some(disk.as_path()),
                            target,
                        )?;
                        if let Some(mut state) =
                            states.modules.get_mut(path.as_internal_file_string())
                        {
                            state.recorded = Some(target.hex());
                            changed = true;
                        }
                        continue;
                    }
                    Err(err) => {
                        return Err(user_error_with_message(
                            format!(
                                "Cannot check out submodule {} at {}",
                                logical.display(),
                                target.hex()
                            ),
                            err,
                        ));
                    }
                };
                if !missing {
                    ManagedModuleWorkingCopy::check_directory(&disk)?;
                    if !loaded {
                        check_clean_module_files(parent, registry, descendant, &disk, &before)
                            .await?;
                    } else if owner_checkout.is_none() {
                        jj_lib::submodule::check_files(&disk, &before).await?;
                    }
                }
                ManagedModuleWorkingCopy::prepare_pin(&registry.scope(descendant), target)
                    .map_err(|err| {
                        user_error_with_message("Failed to prepare nested module checkout", err)
                    })?;
                if missing {
                    ManagedModuleWorkingCopy::set_loaded(&registry.scope(descendant), false)
                        .map_err(|err| {
                            user_error_with_message("Failed to restore missing module pin", err)
                        })?;
                } else {
                    targets.push((descendant, target.clone()));
                }
                if let Some(mut state) = states.modules.get_mut(path.as_internal_file_string()) {
                    state.checkout = Some(target.hex());
                    state.recorded = Some(target.hex());
                    state.observed_change = Some(after.change_id().reverse_hex());
                    changed = true;
                }
                pending.push((descendant, disk, logical, before, after));
            }
        }
        if changed {
            states.save_managed(&registry.scope(id))?;
        }
    }
    Ok(targets)
}

async fn prepare_source_transition(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    registry: &ManagedModules,
    checkout: &mut super::SubmoduleCheckout,
    previous_placement: (
        &jj_lib::repo_path::RepoPathBuf,
        jj_lib::metadata::Identity,
        bool,
    ),
    declaration: Option<&jj_lib::submodule::Submodule>,
    new: &jj_lib::commit::Commit,
) -> Result<(), CommandError> {
    let (old_path, old_id, loaded) = previous_placement;
    if loaded {
        let disk = jj_lib::submodule::child_path(parent.workspace_root(), old_path)?;
        ManagedModuleWorkingCopy::check_directory(&disk)?;
        let cached = unloaded_path(old_id);
        std::fs::create_dir_all(parent.workspace_root().join(cached.parent().unwrap()))?;
        checkout
            .owner
            .get_or_insert_with(ManagedCheckout::default)
            .moves
            .push((PathBuf::from(old_path.as_internal_file_string()), cached));
    }
    if ManagedModuleWorkingCopy::loaded_commit(&registry.scope(old_id))
        .map_err(|err| user_error_with_message("Failed to read previous module checkout", err))?
        .is_some()
    {
        ManagedModuleWorkingCopy::set_loaded(&registry.scope(old_id), false).map_err(|err| {
            user_error_with_message("Failed to stage previous module unload", err)
        })?;
    }
    registry.remove_placement(ROOT, old_path)?;
    checkout
        .states
        .modules
        .remove(old_path.as_internal_file_string());
    checkout.states_changed = true;
    let Some(declaration) = declaration.filter(|_| loaded) else {
        return Ok(());
    };
    use jj_lib::matchers::Matcher as _;
    if !jj_lib::matchers::PrefixMatcher::new(parent.working_copy().sparse_patterns()?)
        .matches(&declaration.path)
    {
        return Ok(());
    }
    let value = new.tree().path_value(&declaration.path).await?;
    let Some(jj_lib::backend::TreeValue::GitSubmodule(pin)) = value.as_normal() else {
        return Err(user_error("Missing replacement module gitlink"));
    };
    let url = jj_lib::submodule::resolve_url(
        parent.workspace_root(),
        parent.repo().as_ref(),
        &declaration.url,
    )?;
    let descriptor = registry.register(ROOT, &declaration.name, &url)?;
    let id = descriptor.id;
    let store = if registry.git_store_path(id)?.exists() {
        registry.load_store(id, parent.settings())
    } else {
        registry.initialize_store(
            id,
            parent.settings(),
            jj_lib::git::get_git_repo(parent.repo().store())?.object_hash(),
        )
    }
    .map_err(|err| user_error_with_message("Failed to open replacement module objects", err))?;
    let options = jj_lib::git::GitSubprocessOptions::from_settings(parent.settings())?;
    ManagedModuleRemote::new(store, registry.repository_scope(id), options.clone())
        .configure_origin(&url)?;
    let store = registry
        .load_store(id, parent.settings())
        .map_err(|err| user_error_with_message("Failed to open replacement module objects", err))?;
    let previous =
        ManagedModuleWorkingCopy::checkout_state(&registry.scope(id)).map_err(|err| {
            user_error_with_message("Failed to read replacement module checkout", err)
        })?;
    if previous.as_ref().is_some_and(|(_, loaded)| *loaded) {
        return Err(user_error(
            "Replacement module is already loaded at another placement",
        ));
    }
    let cached = parent.workspace_root().join(unloaded_path(id));
    let restored = if let Some((saved, _)) = &previous
        && cached.is_dir()
        && !ManagedModuleRemote::new(
            store.clone(),
            registry.repository_scope(id),
            options.clone(),
        )
        .is_published(saved)
        .await?
    {
        saved
    } else {
        pin
    };
    match store.get_commit_async(restored).await {
        Ok(_) => {
            ManagedModuleRemote::new(
                store.clone(),
                registry.repository_scope(id),
                options.clone(),
            )
            .recover_local_refs()
            .await?;
        }
        Err(jj_lib::backend::BackendError::ObjectNotFound { .. }) => {
            let remote =
                ManagedModuleRemote::new(store.clone(), registry.repository_scope(id), options);
            remote
                .fetch(&mut crate::git_util::GitSubprocessUi::new(ui))
                .await?;
            remote
                .resolve_revision(
                    &restored.hex(),
                    &mut crate::git_util::GitSubprocessUi::new(ui),
                )
                .await?;
        }
        Err(err) => return Err(err.into()),
    }
    let commit = store.get_commit_async(restored).await?;
    let owner_checkout = checkout.owner.get_or_insert_with(ManagedCheckout::default);
    let source = if previous.is_some() && cached.is_dir() {
        ManagedModuleWorkingCopy::check_directory(&cached)?;
        ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), true).map_err(|err| {
            user_error_with_message("Failed to stage replacement module restore", err)
        })?;
        if let Some((old, _)) = &previous
            && old != restored
        {
            let before = store.get_commit_async(old).await?;
            check_clean_module_files(parent, registry, id, &cached, &before).await?;
            let logical = parent
                .workspace_root()
                .join(declaration.path.as_internal_file_string());
            let nested = prepare_nested_checkout(
                parent, registry, id, &cached, &logical, &before, &commit, false, None,
            )
            .await?;
            ManagedModuleWorkingCopy::prepare_pin(&registry.scope(id), restored).map_err(
                |err| user_error_with_message("Failed to stage replacement module pin", err),
            )?;
            owner_checkout.targets.push((id, restored.clone()));
            owner_checkout.targets.extend(nested);
        }
        cached
    } else {
        let staging = parent.workspace_root().join(".kk/managed-cache/prepared");
        std::fs::create_dir_all(&staging)?;
        let temporary = tempfile::Builder::new()
            .prefix("module-")
            .tempdir_in(&staging)?;
        let derived = parent
            .workspace_root()
            .join(".kk/managed-cache")
            .join(jj_lib::hex_util::encode_hex(&id));
        std::fs::create_dir_all(&derived)?;
        let tree_settings = jj_lib::local_working_copy::TreeStateSettings::try_from_user_settings(
            parent.settings(),
        )?;
        if previous.is_some() {
            let mut descendants = vec![id];
            while let Some(ancestor) = descendants.pop() {
                for (_, child) in registry.placements(ancestor)? {
                    if ManagedModuleWorkingCopy::loaded_commit(&registry.scope(child))
                        .map_err(|err| {
                            user_error_with_message("Failed to read missing descendant", err)
                        })?
                        .is_some()
                    {
                        ManagedModuleWorkingCopy::set_loaded(&registry.scope(child), false)
                            .map_err(|err| {
                                user_error_with_message("Failed to stage missing descendant", err)
                            })?;
                    }
                    descendants.push(child);
                }
            }
            ManagedModuleWorkingCopy::recreate_missing(
                store.clone(),
                temporary.path().to_owned(),
                derived,
                &tree_settings,
                registry.scope(id),
                pin,
            )
            .await
            .map_err(|err| {
                user_error_with_message("Failed to prepare replacement module files", err)
            })?;
        } else {
            ManagedModuleWorkingCopy::initialize(
                store.clone(),
                temporary.path().to_owned(),
                derived,
                &tree_settings,
                registry.scope(id),
                pin,
            )
            .await
            .map_err(|err| {
                user_error_with_message("Failed to prepare replacement module files", err)
            })?;
        }
        let source = temporary.path().to_owned();
        owner_checkout.temporary_directories.push(temporary);
        source
    };
    let destination = jj_lib::submodule::child_path(parent.workspace_root(), &declaration.path)?;
    if &declaration.path != old_path && destination.exists() {
        std::fs::remove_dir(&destination)?;
    }
    std::fs::create_dir_all(destination.parent().unwrap())?;
    registry.place(ROOT, &declaration.path, id)?;
    registry
        .scope(id)
        .set_record("snapshot-proof", b"", None)
        .map_err(|err| {
            user_error_with_message("Failed to invalidate replacement module proof", err)
        })?;
    owner_checkout.moves.push((
        source
            .strip_prefix(parent.workspace_root())
            .unwrap()
            .to_owned(),
        PathBuf::from(declaration.path.as_internal_file_string()),
    ));
    checkout.states.modules.insert(
        declaration.path.as_internal_file_string().to_owned(),
        jj_lib::submodule::SubmoduleState {
            url,
            checkout: Some(restored.hex()),
            recorded: Some(pin.hex()),
            observed_change: Some(commit.change_id().reverse_hex()),
        },
    );
    Ok(())
}

/// Prepares parent and module updates under one root recovery checkpoint.
pub(super) async fn prepare_checkout(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    old: Option<&jj_lib::commit::Commit>,
    new: &jj_lib::commit::Commit,
    force: bool,
    restore_cached: bool,
) -> Result<super::SubmoduleCheckout, CommandError> {
    use jj_lib::backend::TreeValue;
    use jj_lib::matchers::Matcher as _;
    let registry = registry(parent)?;
    let mut checkout = super::SubmoduleCheckout {
        owner: old
            .is_none_or(|old| old.tree().tree_ids_and_labels() != new.tree().tree_ids_and_labels())
            .then(ManagedCheckout::default),
        states: super::load_states(parent)?,
        loaded: Vec::new(),
        unload: Vec::new(),
        states_changed: false,
    };
    if checkout.states.modules.is_empty() {
        return Ok(checkout);
    }
    let modules = if parent.command_helper().is_bundle_sync() {
        discover_in_commit(new, parent.workspace_root()).await?
    } else {
        modules_in_commit(new).await?
    };
    let declarations = modules
        .into_iter()
        .map(|module| (module.name.clone(), module))
        .collect::<std::collections::BTreeMap<_, _>>();
    let declarations_by_path = declarations
        .values()
        .map(|module| (module.path.clone(), module))
        .collect::<std::collections::BTreeMap<_, _>>();
    let sparse = jj_lib::matchers::PrefixMatcher::new(parent.working_copy().sparse_patterns()?);
    for (old_path, id) in registry.placements(ROOT)? {
        if !sparse.matches(&old_path) {
            continue;
        }
        let mut actual = ManagedModuleWorkingCopy::loaded_commit(&registry.scope(id))
            .map_err(|err| user_error_with_message("Failed to read module checkout", err))?;
        if actual.is_some()
            && !jj_lib::submodule::child_path(parent.workspace_root(), &old_path)?.is_dir()
        {
            // A staged add can already have checkout metadata before its
            // directory move. Only skip physical alignment; preserve that state.
            actual = None;
        }
        let descriptor = registry.get(id)?;
        let module = declarations
            .get(&descriptor.name)
            .or_else(|| declarations_by_path.get(&old_path).copied());
        let source_matches = if let Some(module) = module {
            descriptor.name == module.name
                && descriptor.url
                    == jj_lib::submodule::resolve_url(
                        parent.workspace_root(),
                        parent.repo().as_ref(),
                        &module.url,
                    )?
        } else {
            false
        };
        if !source_matches {
            prepare_source_transition(
                ui,
                parent,
                &registry,
                &mut checkout,
                (&old_path, id, actual.is_some()),
                module,
                new,
            )
            .await?;
            continue;
        }
        let path = module.unwrap().path.clone();
        let value = new.tree().path_value(&path).await?;
        if value.is_resolved() && !matches!(value.as_normal(), Some(TreeValue::GitSubmodule(_))) {
            prepare_source_transition(
                ui,
                parent,
                &registry,
                &mut checkout,
                (&old_path, id, actual.is_some()),
                None,
                new,
            )
            .await?;
            continue;
        }
        if path != old_path {
            if !sparse.matches(&path) {
                return Err(user_error(
                    "Module rename into an excluded sparse path requires unloading first",
                ));
            }
            if actual.is_some() {
                let destination = jj_lib::submodule::child_path(parent.workspace_root(), &path)?;
                if destination.exists() {
                    std::fs::remove_dir(&destination)?;
                }
                std::fs::create_dir_all(destination.parent().unwrap())?;
                checkout
                    .owner
                    .get_or_insert_with(ManagedCheckout::default)
                    .moves
                    .push((
                        PathBuf::from(old_path.as_internal_file_string()),
                        PathBuf::from(path.as_internal_file_string()),
                    ));
            }
            registry.remove_placement(ROOT, &old_path)?;
            registry.place(ROOT, &path, id)?;
            if let Some(mut state) = checkout
                .states
                .modules
                .remove(old_path.as_internal_file_string())
            {
                if let Some(TreeValue::GitSubmodule(target)) = value.as_normal() {
                    state.recorded = Some(target.hex());
                }
                checkout
                    .states
                    .modules
                    .insert(path.as_internal_file_string().to_owned(), state);
                checkout.states_changed = true;
            }
            if let (Some(saved), Some(TreeValue::GitSubmodule(target))) =
                (&actual, value.as_normal())
            {
                let store = registry.load_store(id, parent.settings()).map_err(|err| {
                    user_error_with_message("Failed to open renamed module objects", err)
                })?;
                if saved == target
                    || !ManagedModuleRemote::new(
                        store,
                        registry.repository_scope(id),
                        jj_lib::git::GitSubprocessOptions::from_settings(parent.settings())?,
                    )
                    .is_published(saved)
                    .await?
                {
                    // Carry local work with its renamed placement. Published
                    // checkouts can still advance to the selected owner pin.
                    continue;
                }
            }
        }
        // An explicit owner checkout also aligns a cached module when its saved
        // pin still matches the previous owner tree. Divergent cached work is
        // retained for a later load instead of being silently replaced.
        let mut cached_directory = None;
        if actual.is_none()
            && restore_cached
            && path == old_path
            && !ManagedModuleWorkingCopy::unloaded_in_place(&registry.scope(id))
                .map_err(|err| user_error_with_message("Failed to read module checkout", err))?
        {
            if let Some(saved) = ManagedModuleWorkingCopy::saved_commit(&registry.scope(id))
                .map_err(|err| user_error_with_message("Failed to read cached module", err))?
                && let Some(old) = old
                && old.tree().path_value(&old_path).await?.as_normal()
                    == Some(&TreeValue::GitSubmodule(saved.clone()))
            {
                let directory = registry.working_directory(parent.workspace_root(), id)?;
                cached_directory = Some(directory);
                actual = Some(saved);
            }
        }
        let Some(actual) = actual else {
            continue;
        };
        if !force
            && let Some(old) = old
            && old.tree().path_value(&old_path).await? == value
            && path == old_path
        {
            continue;
        }
        let Some(TreeValue::GitSubmodule(target)) = value.as_normal() else {
            return Err(user_error(
                "Managed module removal requires a recoverable directory move",
            ));
        };
        if target != &actual {
            let store = registry
                .load_store(id, parent.settings())
                .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
            let before = store.get_commit_async(&actual).await?;
            let disk = match &cached_directory {
                Some(directory) => directory.clone(),
                None => jj_lib::submodule::child_path(parent.workspace_root(), &old_path)?,
            };
            let missing = !disk.is_dir();
            let logical = parent.workspace_root().join(path.as_internal_file_string());
            let plan = checkout.owner.get_or_insert_with(ManagedCheckout::default);
            let after = match store.get_commit_async(target).await {
                Ok(commit) => commit,
                Err(BackendError::ObjectNotFound { .. }) => {
                    plan.stage_missing_pin(
                        parent,
                        &registry,
                        id,
                        &logical,
                        (cached_directory.is_none() && !missing).then_some(disk.as_path()),
                        target,
                    )?;
                    if let Some(mut state) = checkout
                        .states
                        .modules
                        .get_mut(path.as_internal_file_string())
                    {
                        state.recorded = Some(target.hex());
                        checkout.states_changed = true;
                    }
                    continue;
                }
                Err(err) => {
                    return Err(user_error_with_message(
                        format!(
                            "Cannot check out submodule {} at {}",
                            path.as_internal_file_string(),
                            target.hex()
                        ),
                        err,
                    ));
                }
            };
            if !missing {
                if cached_directory.is_some() {
                    check_clean_module_files(parent, &registry, id, &disk, &before).await?;
                } else {
                    ManagedModuleWorkingCopy::check_directory(&disk)?;
                }
            }
            let nested = prepare_nested_checkout(
                parent,
                &registry,
                id,
                &disk,
                &logical,
                &before,
                &after,
                restore_cached,
                Some(plan),
            )
            .await?;
            ManagedModuleWorkingCopy::prepare_pin(&registry.scope(id), target)
                .map_err(|err| user_error_with_message("Failed to prepare module checkout", err))?;
            if missing {
                ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), false).map_err(
                    |err| user_error_with_message("Failed to restore missing module pin", err),
                )?;
            } else {
                plan.targets.push((id, target.clone()));
            }
            plan.targets.extend(nested);
            if let Some(mut state) = checkout
                .states
                .modules
                .get_mut(path.as_internal_file_string())
            {
                state.observed_change = Some(after.change_id().reverse_hex());
                checkout.states_changed = true;
            }
        }
        if let Some(mut state) = checkout
            .states
            .modules
            .get_mut(path.as_internal_file_string())
        {
            let pin = target.hex();
            if state.checkout.as_ref() != Some(&pin) || state.recorded.as_ref() != Some(&pin) {
                state.checkout = Some(pin.clone());
                state.recorded = Some(pin);
                checkout.states_changed = true;
            }
        }
    }
    Ok(checkout)
}

/// Loads previously uninitialized modules without creating child repositories.
/// All destinations are checked before fetching; files become visible only after
/// the complete metadata batch and directory moves have been checkpointed.
pub(super) async fn load(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    paths: &[String],
    recursive: bool,
) -> Result<(), CommandError> {
    load_impl(ui, parent, paths, recursive, None, true).await
}

pub(super) async fn load_selected(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    paths: &std::collections::BTreeSet<jj_lib::repo_path::RepoPathBuf>,
) -> Result<(), CommandError> {
    load_impl(ui, parent, &[], true, Some(paths), false).await
}

async fn load_impl(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    paths: &[String],
    recursive: bool,
    selected_paths: Option<&std::collections::BTreeSet<jj_lib::repo_path::RepoPathBuf>>,
    preserve_checkout: bool,
) -> Result<(), CommandError> {
    use jj_lib::matchers::Matcher as _;

    parent.check_working_copy_writable()?;
    let registry = registry(parent)?;
    let sparse = jj_lib::matchers::PrefixMatcher::new(parent.working_copy().sparse_patterns()?);
    let placements = registry
        .placements(ROOT)?
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut selected = std::collections::VecDeque::new();
    let requested = paths
        .iter()
        .map(|path| parent.parse_file_path(path))
        .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
    let mut found = std::collections::BTreeSet::new();
    let validate_selection =
        |found: &std::collections::BTreeSet<jj_lib::repo_path::RepoPathBuf>| {
            if let Some(path) = requested.difference(found).next() {
                return Err(user_error(format!(
                    "No submodule at {}",
                    parent.format_file_path(path)
                )));
            }
            Ok(())
        };
    let modules = if selected_paths.is_some() {
        jj_lib::submodule::ModulesFile::discover_in(parent.workspace_root())?
    } else {
        super::select(parent, &[])?
    };
    for module in modules {
        if !requested.is_empty() && !requested.iter().any(|path| path.starts_with(&module.path)) {
            continue;
        }
        if selected_paths.is_some_and(|paths| !paths.contains(&module.path)) {
            continue;
        }
        if requested.contains(&module.path) {
            found.insert(module.path.clone());
        }
        if !sparse.matches(&module.path) {
            let excluded = requested
                .iter()
                .filter(|path| path.starts_with(&module.path))
                .cloned()
                .collect::<Vec<_>>();
            let paths = excluded
                .iter()
                .map(|path| parent.format_file_path(path))
                .collect::<Vec<_>>();
            if excluded.iter().any(|path| path != &module.path) {
                select_retained_paths(parent, &registry, &paths).await?;
            }
            found.extend(excluded);
            writeln!(
                ui.status(),
                "Skipping sparse-excluded submodule {}.",
                parent.format_file_path(&module.path)
            )?;
            continue;
        }
        let url = jj_lib::submodule::resolve_url(
            parent.workspace_root(),
            parent.repo().as_ref(),
            &module.url,
        )?;
        let existing = registry.find(ROOT, &module.name, &url)?;
        let disk = jj_lib::submodule::child_path(parent.workspace_root(), &module.path)?;
        let pin = jj_lib::submodule::gitlink(
            parent.repo().as_ref(),
            parent.workspace_name(),
            &module.path,
        )
        .await?
        .ok_or_else(|| user_error("Missing submodule gitlink"))?;
        if placements
            .get(&module.path)
            .is_some_and(|id| existing.as_ref().is_none_or(|module| module.id != *id))
        {
            return Err(user_error(
                "Module destination is bound to a different source",
            ));
        }
        let checkout = if let Some(existing) = &existing {
            let scope = registry.scope(existing.id);
            ManagedModuleWorkingCopy::checkout_state(&scope)
                .map_err(|err| user_error_with_message("Failed to read module checkout", err))?
        } else {
            None
        };
        let unloaded_in_place = existing
            .as_ref()
            .map(|existing| {
                ManagedModuleWorkingCopy::unloaded_in_place(&registry.scope(existing.id))
            })
            .transpose()
            .map_err(|err| user_error_with_message("Failed to read module checkout", err))?
            .unwrap_or_default();
        let location = if let Some((current, true)) = &checkout
            && disk.is_dir()
        {
            if placements.get(&module.path) != existing.as_ref().map(|module| &module.id) {
                return Err(user_error(
                    "Loaded module placement does not match its working directory",
                ));
            }
            if current == &pin
                && !recursive
                && !requested
                    .iter()
                    .any(|path| path != &module.path && path.starts_with(&module.path))
            {
                continue;
            }
            ManagedModuleWorkingCopy::check_directory(&disk)?;
            LoadLocation::Loaded
        } else if unloaded_in_place && disk.is_dir() {
            ManagedModuleWorkingCopy::check_directory(&disk)?;
            LoadLocation::InPlace
        } else if let Some(existing) = &existing
            && checkout.is_some()
        {
            let source = parent.workspace_root().join(unloaded_path(existing.id));
            if source.is_dir() {
                ManagedModuleWorkingCopy::check_directory(&source)?;
                LoadLocation::Cached(source)
            } else {
                LoadLocation::Missing
            }
        } else {
            LoadLocation::Missing
        };
        if !matches!(&location, LoadLocation::Loaded | LoadLocation::InPlace)
            && disk.exists()
            && std::fs::read_dir(&disk)?.next().is_some()
        {
            return Err(user_error(format!(
                "Module destination is not empty: {}",
                disk.display()
            )));
        }
        selected.push_back(LoadSelection {
            parent: ROOT,
            path: module.path.clone(),
            module,
            url,
            existing,
            directory: disk,
            pin,
            previous: checkout.map(|(pin, _)| pin),
            location,
            unloaded_in_place,
        });
    }
    if selected.is_empty() {
        validate_selection(&found)?;
        return Ok(());
    }

    let hash = jj_lib::git::get_git_repo(parent.repo().store())?.object_hash();
    let options = jj_lib::git::GitSubprocessOptions::from_settings(parent.settings())?;
    let tree_settings =
        jj_lib::local_working_copy::TreeStateSettings::try_from_user_settings(parent.settings())?;
    let cache_root = parent.workspace_root().join(".kk/managed-cache");
    let staging_root = cache_root.join("prepared");
    std::fs::create_dir_all(&staging_root)?;
    let mut staged = Vec::new();
    let mut targets = Vec::new();
    let mut states = std::collections::HashMap::new();
    while let Some(selection) = selected.pop_front() {
        let LoadSelection {
            parent: declaring_parent,
            path: full_path,
            module,
            url,
            existing,
            directory: disk,
            pin,
            previous,
            location,
            unloaded_in_place,
        } = selection;
        let recorded = pin;
        let in_place = matches!(&location, LoadLocation::InPlace);
        let pin = if preserve_checkout && !unloaded_in_place {
            previous.clone().unwrap_or_else(|| recorded.clone())
        } else {
            recorded.clone()
        };
        let logical = parent
            .workspace_root()
            .join(full_path.as_internal_file_string());
        let descriptor = if let Some(existing) = existing {
            existing
        } else {
            registry.register(declaring_parent, &module.name, &url)?
        };
        let id = descriptor.id;
        let store = if registry.git_store_path(id)?.exists() {
            registry.load_store(id, parent.settings())
        } else {
            registry.initialize_store(id, parent.settings(), hash)
        }
        .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
        ManagedModuleRemote::new(store, registry.repository_scope(id), options.clone())
            .configure_origin(&url)?;
        let store = registry
            .load_store(id, parent.settings())
            .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
        let remote = ManagedModuleRemote::new(
            store.clone(),
            registry.repository_scope(id),
            options.clone(),
        );
        match store.get_commit_async(&pin).await {
            Ok(_) => remote.recover_local_refs().await?,
            Err(jj_lib::backend::BackendError::ObjectNotFound { .. })
                if selected_paths.is_none() =>
            {
                remote
                    .fetch(&mut crate::git_util::GitSubprocessUi::new(ui))
                    .await?;
                remote
                    .resolve_revision(&pin.hex(), &mut crate::git_util::GitSubprocessUi::new(ui))
                    .await?;
            }
            Err(err) => return Err(err.into()),
        }
        let commit = store.get_commit_async(&pin).await?;
        let unchanged =
            matches!(&location, LoadLocation::Loaded) && previous.as_ref() == Some(&pin);
        let recreated = matches!(&location, LoadLocation::Missing);
        let (temporary, source) = if unchanged {
            (None, None)
        } else if in_place {
            ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), true)
                .map_err(|err| user_error_with_message("Failed to prepare module load", err))?;
            ManagedModuleWorkingCopy::prepare_pin(&registry.scope(id), &pin)
                .map_err(|err| user_error_with_message("Failed to prepare module checkout", err))?;
            targets.push((id, pin.clone()));
            (None, None)
        } else if recreated {
            let temporary = tempfile::Builder::new()
                .prefix("module-")
                .tempdir_in(&staging_root)?;
            let cache = cache_root.join(jj_lib::hex_util::encode_hex(&id));
            std::fs::create_dir_all(&cache)?;
            let prepared = if previous.is_some() {
                ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), false).map_err(
                    |err| user_error_with_message("Failed to prepare missing module", err),
                )?;
                ManagedModuleWorkingCopy::recreate_missing(
                    store.clone(),
                    temporary.path().to_owned(),
                    cache,
                    &tree_settings,
                    registry.scope(id),
                    &pin,
                )
                .await
            } else {
                ManagedModuleWorkingCopy::initialize(
                    store.clone(),
                    temporary.path().to_owned(),
                    cache,
                    &tree_settings,
                    registry.scope(id),
                    &pin,
                )
                .await
            };
            prepared
                .map_err(|err| user_error_with_message("Failed to prepare module files", err))?;
            let source = temporary.path().to_owned();
            (Some(temporary), Some(source))
        } else {
            let source = match location {
                LoadLocation::Cached(source) => Some(source),
                LoadLocation::Loaded => None,
                LoadLocation::Missing | LoadLocation::InPlace => unreachable!(),
            };
            if let Some(previous) = &previous
                && previous != &pin
            {
                let old = store.get_commit_async(previous).await?;
                let directory = source.as_ref().unwrap_or(&disk);
                if source.is_some() {
                    check_clean_module_files(parent, &registry, id, directory, &old).await?;
                } else {
                    jj_lib::submodule::check_files(directory, &old).await?;
                }
                let nested = prepare_nested_checkout(
                    parent,
                    &registry,
                    id,
                    directory,
                    &logical,
                    &old,
                    &commit,
                    !preserve_checkout,
                    None,
                )
                .await?;
                ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), true).map_err(|err| {
                    user_error_with_message("Failed to prepare module restore", err)
                })?;
                ManagedModuleWorkingCopy::prepare_pin(&registry.scope(id), &pin).map_err(
                    |err| user_error_with_message("Failed to prepare module checkout", err),
                )?;
                targets.push((id, pin.clone()));
                targets.extend(nested);
            } else {
                ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), true).map_err(|err| {
                    user_error_with_message("Failed to prepare module restore", err)
                })?;
            }
            if source.is_some() {
                registry
                    .scope(id)
                    .set_record("snapshot-proof", b"", None)
                    .map_err(|err| {
                        user_error_with_message("Failed to invalidate module snapshot proof", err)
                    })?;
            }
            (None, source)
        };
        if recursive
            || requested
                .iter()
                .any(|path| path != &full_path && path.starts_with(&full_path))
        {
            let physical = source.as_ref().unwrap_or(&disk);
            let placements = registry
                .placements(id)?
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>();
            let modules = if selected_paths.is_some() {
                discover_in_commit(&commit, &logical).await?
            } else {
                modules_in_commit(&commit).await?
            };
            for nested in modules {
                let path = nested
                    .path
                    .components()
                    .fold(full_path.clone(), |path, part| path.join(part));
                if selected_paths.is_some_and(|paths| !paths.contains(&path)) {
                    continue;
                }
                if !requested.is_empty()
                    && !requested.iter().any(|target| {
                        target.starts_with(&path) || (recursive && path.starts_with(target))
                    })
                {
                    continue;
                }
                if requested.contains(&path) {
                    found.insert(path.clone());
                }
                let nested_url =
                    jj_lib::submodule::resolve_url_for_store(&logical, &store, &nested.url)?;
                let existing = registry.find(id, &nested.name, &nested_url)?;
                if placements.get(&nested.path).is_some_and(|placed| {
                    existing.as_ref().is_none_or(|module| module.id != *placed)
                }) {
                    return Err(user_error(
                        "Nested module destination is bound to a different source",
                    ));
                }
                let checkout = existing
                    .as_ref()
                    .map(|module| {
                        ManagedModuleWorkingCopy::checkout_state(&registry.scope(module.id))
                    })
                    .transpose()
                    .map_err(|err| {
                        user_error_with_message("Failed to read nested module checkout", err)
                    })?
                    .flatten();
                let value = commit.tree().path_value(&nested.path).await?;
                let Some(jj_lib::backend::TreeValue::GitSubmodule(nested_pin)) = value.as_normal()
                else {
                    return Err(user_error("Missing nested submodule gitlink"));
                };
                let directory = jj_lib::submodule::child_path(physical, &nested.path)?;
                let unloaded_in_place = existing
                    .as_ref()
                    .map(|existing| {
                        ManagedModuleWorkingCopy::unloaded_in_place(&registry.scope(existing.id))
                    })
                    .transpose()
                    .map_err(|err| {
                        user_error_with_message("Failed to read nested module checkout", err)
                    })?
                    .unwrap_or_default();
                let location = if !recreated
                    && checkout.as_ref().is_some_and(|(_, loaded)| *loaded)
                    && directory.is_dir()
                {
                    ManagedModuleWorkingCopy::check_directory(&directory)?;
                    LoadLocation::Loaded
                } else if !recreated && unloaded_in_place && directory.is_dir() {
                    ManagedModuleWorkingCopy::check_directory(&directory)?;
                    LoadLocation::InPlace
                } else if let Some(existing) = &existing
                    && checkout.is_some()
                    && parent
                        .workspace_root()
                        .join(unloaded_path(existing.id))
                        .is_dir()
                {
                    let cached = parent.workspace_root().join(unloaded_path(existing.id));
                    ManagedModuleWorkingCopy::check_directory(&cached)?;
                    LoadLocation::Cached(cached)
                } else {
                    LoadLocation::Missing
                };
                if !matches!(&location, LoadLocation::Loaded | LoadLocation::InPlace)
                    && directory.exists()
                    && std::fs::read_dir(&directory)?.next().is_some()
                {
                    return Err(user_error(format!(
                        "Module destination is not empty: {}",
                        directory.display()
                    )));
                }
                selected.push_back(LoadSelection {
                    parent: id,
                    path,
                    module: nested,
                    url: nested_url,
                    existing,
                    directory,
                    pin: nested_pin.clone(),
                    previous: checkout.map(|(pin, _)| pin),
                    location,
                    unloaded_in_place,
                });
            }
        }
        if unchanged {
            continue;
        }
        registry.place(declaring_parent, &module.path, id)?;
        if let std::collections::hash_map::Entry::Vacant(entry) = states.entry(declaring_parent) {
            entry.insert(jj_lib::submodule::SubmoduleStates::load_managed(
                &registry.scope(declaring_parent),
            )?);
        }
        states.get_mut(&declaring_parent).unwrap().modules.insert(
            module.path.as_internal_file_string().to_owned(),
            jj_lib::submodule::SubmoduleState {
                url,
                checkout: Some(pin.hex()),
                recorded: Some(recorded.hex()),
                observed_change: Some(commit.change_id().reverse_hex()),
            },
        );
        if let Some(source) = source {
            staged.push((temporary, source, disk, full_path));
        }
    }
    validate_selection(&found)?;
    for (id, state) in states {
        state.save_managed(&registry.scope(id))?;
    }
    if staged.is_empty() && targets.is_empty() {
        return Ok(());
    }
    let owner = parent
        .workspace()
        .repo_loader()
        .owner_metadata()
        .unwrap()
        .clone();
    let mut filesystem = jj_lib::submodule::managed_update::ManagedModuleUpdate::lock(
        parent.workspace_root(),
        parent.repo_path().to_owned(),
        registry.scope(ROOT).workspace_id(),
        owner.clone(),
    )?;
    let mut moves = Vec::new();
    let mut temporary_directories = Vec::new();
    for (temporary, source, disk, path) in staged {
        if disk.exists() {
            // A concurrent user-created file makes remove_dir fail without
            // removing it. The subsequent move also refuses to replace anything.
            std::fs::remove_dir(&disk)?;
        }
        std::fs::create_dir_all(disk.parent().unwrap())?;
        if let Some(temporary) = temporary {
            temporary_directories.push(temporary);
        }
        moves.push((
            source
                .strip_prefix(parent.workspace_root())
                .unwrap()
                .to_owned(),
            PathBuf::from(path.as_internal_file_string()),
        ));
    }
    filesystem.stage_moves(&moves)?;
    let prepared = filesystem.prepare(&targets, parent.settings()).await;
    // Once checkpointed, recovery owns the private sources. Before that point,
    // failed preparation should release temporary working files automatically.
    if prepared.is_ok()
        || owner
            .pending_preparation()
            .map(|pending| pending.is_some())
            .unwrap_or(true)
    {
        for temporary in temporary_directories {
            let _retained_path = temporary.keep();
        }
    }
    prepared?;
    let skipped = filesystem.apply(parent.settings()).await?;
    filesystem.publish()?;
    report_skipped_checkouts(ui, skipped)?;
    Ok(())
}

async fn select_retained_paths(
    parent: &WorkspaceCommandHelper,
    registry: &ManagedModules,
    paths: &[String],
) -> Result<Vec<(jj_lib::repo_path::RepoPathBuf, jj_lib::metadata::Identity)>, CommandError> {
    let requested = paths
        .iter()
        .map(|path| parent.parse_file_path(path))
        .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
    let mut found = std::collections::BTreeSet::new();
    let mut selected = Vec::new();
    let mut pending = vec![UnloadNode {
        parent: ROOT,
        prefix: jj_lib::repo_path::RepoPathBuf::root(),
        modules: jj_lib::submodule::ModulesFile::load(parent.workspace_root())?.modules()?,
        store: None,
        loaded: true,
    }];
    while let Some(node) = pending.pop() {
        let placements = registry
            .placements(node.parent)?
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>();
        for module in node.modules {
            let path = if node.prefix.is_root() {
                module.path.clone()
            } else {
                jj_lib::repo_path::RepoPathBuf::from_internal_string(format!(
                    "{}/{}",
                    node.prefix.as_internal_file_string(),
                    module.path.as_internal_file_string(),
                ))
                .map_err(user_error)?
            };
            if !requested.is_empty() && !requested.iter().any(|target| target.starts_with(&path)) {
                continue;
            }
            let exact = requested.is_empty() || requested.contains(&path);
            if exact {
                found.insert(path.clone());
            }
            let Some(id) = placements.get(&module.path).copied() else {
                continue;
            };
            let logical_parent = parent
                .workspace_root()
                .join(node.prefix.as_internal_file_string());
            let url = if let Some(store) = &node.store {
                jj_lib::submodule::resolve_url_for_store(&logical_parent, store, &module.url)?
            } else {
                jj_lib::submodule::resolve_url(
                    parent.workspace_root(),
                    parent.repo().as_ref(),
                    &module.url,
                )?
            };
            if registry
                .find(node.parent, &module.name, &url)?
                .is_none_or(|module| module.id != id)
            {
                return Err(user_error(format!(
                    "Module source changed at {}",
                    parent.format_file_path(&path)
                )));
            }
            let checkout = ManagedModuleWorkingCopy::checkout_state(&registry.scope(id))
                .map_err(|err| user_error_with_message("Failed to read module checkout", err))?;
            let loaded = node.loaded && checkout.as_ref().is_some_and(|(_, loaded)| *loaded);
            if exact && loaded {
                selected.push((path.clone(), id));
            }
            if requested
                .iter()
                .any(|target| target != &path && target.starts_with(&path))
            {
                if loaded {
                    let directory = jj_lib::submodule::child_path(parent.workspace_root(), &path)?;
                    ManagedModuleWorkingCopy::check_directory(&directory)?;
                }
                let Some((pin, _)) = checkout else {
                    continue;
                };
                let store = registry
                    .load_store(id, parent.settings())
                    .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
                let commit = store.get_commit_async(&pin).await?;
                pending.push(UnloadNode {
                    parent: id,
                    prefix: path,
                    modules: modules_in_commit(&commit).await?,
                    store: Some(store),
                    loaded,
                });
            }
        }
    }
    if let Some(path) = requested.difference(&found).next() {
        return Err(user_error(format!(
            "No submodule at {}",
            parent.format_file_path(path)
        )));
    }
    // Moving an ancestor already carries its descendants. Keep their loaded
    // flags relative to that ancestor, as with ordinary top-level unload.
    let selected_paths = selected
        .iter()
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    selected.retain(|(path, _)| {
        !selected_paths
            .iter()
            .any(|other| path != other && path.starts_with(other))
    });
    Ok(selected)
}

pub(super) async fn unload(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    paths: &[String],
) -> Result<(), CommandError> {
    parent.check_working_copy_writable()?;
    let registry = registry(parent)?;
    let owner = parent
        .workspace()
        .repo_loader()
        .owner_metadata()
        .unwrap()
        .clone();
    let mut filesystem = ManagedFilesystem::lock(parent.workspace_root(), owner)?;
    let selected = select_retained_paths(parent, &registry, paths).await?;
    let mut moves = Vec::new();
    let mut labels = Vec::new();
    for (path, id) in selected {
        let scope = registry.scope(id);
        let source = PathBuf::from(path.as_internal_file_string());
        let disk = jj_lib::submodule::child_path(parent.workspace_root(), &path)?;
        if !disk.is_dir() {
            return Err(user_error(format!(
                "Module working directory is missing: {}",
                disk.display()
            )));
        }
        ManagedModuleWorkingCopy::check_directory(&disk)?;
        let destination = unloaded_path(id);
        std::fs::create_dir_all(parent.workspace_root().join(destination.parent().unwrap()))?;
        ManagedModuleWorkingCopy::set_loaded(&scope, false)
            .map_err(|err| user_error_with_message("Failed to prepare module unload", err))?;
        moves.push((source, destination));
        labels.push(path);
    }
    if moves.is_empty() {
        return Ok(());
    }
    filesystem.prepare_moves(&moves)?;
    filesystem.apply()?;
    filesystem.publish()?;
    for path in labels {
        writeln!(
            ui.status(),
            "Unloaded submodule {}.",
            parent.format_file_path(&path)
        )?;
    }
    Ok(())
}

/// Restores an unchanged cached working directory without copying any files.
/// Returns false before changing anything when a requested module needs fetching.
pub(super) async fn restore_cached(
    parent: &WorkspaceCommandHelper,
    paths: &[String],
) -> Result<bool, CommandError> {
    use jj_lib::matchers::Matcher as _;

    parent.check_working_copy_writable()?;
    let mut modules = super::select(parent, &[])?;
    if !paths.is_empty() {
        let requested = paths
            .iter()
            .map(|path| parent.parse_file_path(path))
            .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
        if requested
            .iter()
            .any(|path| !modules.iter().any(|module| &module.path == path))
        {
            return Ok(false);
        }
        modules.retain(|module| requested.contains(&module.path));
    }
    let sparse = jj_lib::matchers::PrefixMatcher::new(parent.working_copy().sparse_patterns()?);
    if modules.iter().any(|module| !sparse.matches(&module.path)) {
        // Let the normal loader report excluded modules and load only the rest.
        return Ok(false);
    }

    let registry = registry(parent)?;
    let owner = parent
        .workspace()
        .repo_loader()
        .owner_metadata()
        .unwrap()
        .clone();
    let mut filesystem = ManagedFilesystem::lock(parent.workspace_root(), owner)?;
    let placements = registry
        .placements(ROOT)?
        .into_iter()
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut selected = Vec::new();
    for module in modules {
        let Some(id) = placements.get(&module.path) else {
            return Ok(false);
        };
        check_declaration(parent, &registry, &module, *id)?;
        if !registry.git_store_path(*id)?.is_dir() {
            return Ok(false);
        }
        let scope = registry.scope(*id);
        let expected = jj_lib::submodule::gitlink(
            parent.repo().as_ref(),
            parent.workspace_name(),
            &module.path,
        )
        .await?;
        let checkout = ManagedModuleWorkingCopy::checkout_state(&scope)
            .map_err(|err| user_error_with_message("Failed to read cached module pin", err))?;
        let Some((saved, loaded)) = checkout else {
            return Ok(false);
        };
        let expected = expected.ok_or_else(|| user_error("Missing submodule gitlink"))?;
        if loaded {
            let directory = jj_lib::submodule::child_path(parent.workspace_root(), &module.path)?;
            if !directory.is_dir() {
                return Ok(false);
            }
            ManagedModuleWorkingCopy::check_directory(&directory)?;
            continue;
        }
        let source = unloaded_path(*id);
        if !parent.workspace_root().join(&source).is_dir() {
            return Ok(false);
        }
        ManagedModuleWorkingCopy::check_directory(&parent.workspace_root().join(&source))?;
        let destination = jj_lib::submodule::child_path(parent.workspace_root(), &module.path)?;
        if destination.exists() && std::fs::read_dir(&destination)?.next().is_some() {
            return Err(user_error(format!(
                "Module destination is not empty: {}",
                destination.display()
            )));
        }
        selected.push((*id, source, module.path, saved, expected));
    }
    let mut moves = Vec::new();
    let mut states = jj_lib::submodule::SubmoduleStates::load_managed(&registry.scope(ROOT))?;
    for (id, source, path, pin, recorded) in selected {
        let destination = PathBuf::from(path.as_internal_file_string());
        let disk = parent.workspace_root().join(&destination);
        if disk.is_dir() {
            std::fs::remove_dir(&disk)?;
        }
        std::fs::create_dir_all(disk.parent().unwrap())?;
        ManagedModuleWorkingCopy::set_loaded(&registry.scope(id), true)
            .map_err(|err| user_error_with_message("Failed to prepare module restore", err))?;
        if let Some(mut state) = states.modules.get_mut(path.as_internal_file_string()) {
            state.checkout = Some(pin.hex());
            state.recorded = Some(recorded.hex());
        }
        moves.push((source, destination));
    }
    if !moves.is_empty() {
        states.save_managed(&registry.scope(ROOT))?;
        filesystem.prepare_moves(&moves)?;
        filesystem.apply()?;
        filesystem.publish()?;
    }
    Ok(true)
}

struct ListNode {
    id: jj_lib::metadata::Identity,
    commit: jj_lib::commit::Commit,
    modules: Vec<jj_lib::submodule::Submodule>,
    directory: PathBuf,
    prefix: String,
    loaded: bool,
}

struct Listing<'a> {
    ui: &'a Ui,
    parent: &'a WorkspaceCommandHelper,
    registry: &'a ManagedModules,
    recursive: bool,
}

pub(super) async fn list(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    args: &super::PathsArgs,
) -> Result<(), CommandError> {
    let registry = registry(parent)?;
    let commit = parent
        .repo()
        .store()
        .get_commit_async(
            parent
                .get_wc_commit_id()
                .ok_or_else(|| user_error("No owner working-copy revision"))?,
        )
        .await?;
    let listing = Listing {
        ui,
        parent,
        registry: &registry,
        recursive: args.recursive,
    };
    listing
        .print(ListNode {
            id: ROOT,
            commit,
            modules: super::select(parent, &args.paths)?,
            directory: parent.workspace_root().to_owned(),
            prefix: String::new(),
            loaded: true,
        })
        .await
}

impl Listing<'_> {
    fn print(
        &self,
        node: ListNode,
    ) -> futures::future::LocalBoxFuture<'_, Result<(), CommandError>> {
        Box::pin(async move {
            let states =
                jj_lib::submodule::SubmoduleStates::load_managed(&self.registry.scope(node.id))?;
            let placements = self
                .registry
                .placements(node.id)?
                .into_iter()
                .collect::<std::collections::BTreeMap<_, _>>();
            for module in node.modules {
                let display = format!("{}{}", node.prefix, module.path.as_internal_file_string());
                let value = node.commit.tree().path_value(&module.path).await?;
                let expected = match value.as_normal() {
                    Some(jj_lib::backend::TreeValue::GitSubmodule(pin)) => Some(pin.clone()),
                    _ => None,
                };
                let state = states.modules.get(module.path.as_internal_file_string());
                let mut store = None;
                let mut actual = None;
                let mut saved = None;
                let mut unloaded_in_place = false;
                let mut source_matches = true;
                let id = placements.get(&module.path).copied();
                if let Some(id) = id {
                    let descriptor = self.registry.get(id)?;
                    source_matches = descriptor.name == module.name
                        && descriptor.url
                            == jj_lib::submodule::resolve_url_for_store(
                                &node.directory,
                                node.commit.store(),
                                &module.url,
                            )?;
                    store = Some(
                        self.registry
                            .load_store(id, self.parent.settings())
                            .map_err(|err| {
                                user_error_with_message("Failed to open managed module", err)
                            })?,
                    );
                    let scope = self.registry.scope(id);
                    unloaded_in_place = ManagedModuleWorkingCopy::unloaded_in_place(&scope)
                        .map_err(|err| {
                            user_error_with_message("Failed to read managed module checkout", err)
                        })?;
                    saved = ManagedModuleWorkingCopy::saved_commit(&scope)
                        .map_err(|err| {
                            user_error_with_message("Failed to read managed module checkout", err)
                        })?;
                    if node.loaded
                        && node
                            .directory
                            .join(module.path.as_internal_file_string())
                            .is_dir()
                    {
                        actual = ManagedModuleWorkingCopy::loaded_commit(&scope)
                            .map_err(|err| {
                                user_error_with_message(
                                    "Failed to read managed module checkout",
                                    err,
                                )
                            })?;
                    }
                }
                let expected_commit = if let (Some(store), Some(pin)) = (&store, &expected) {
                    store.get_commit_async(pin).await.ok()
                } else {
                    None
                };
                let actual_commit = if let (Some(store), Some(pin)) = (&store, &actual) {
                    Some(store.get_commit_async(pin).await?)
                } else {
                    None
                };
                let cached = id.is_some_and(|id| {
                    !node.loaded
                        || self
                            .parent
                            .workspace_root()
                            .join(unloaded_path(id))
                            .is_dir()
                });
                let expected_hex = expected
                    .as_ref()
                    .map(|pin| pin.hex())
                    .unwrap_or_else(|| "-".into());
                let label = if value.as_resolved().is_none()
                    || actual_commit
                        .as_ref()
                        .is_some_and(|commit| commit.has_conflict())
                {
                    "conflicted"
                } else if actual.is_none() && (cached || unloaded_in_place) {
                    "unloaded"
                } else if state.is_none() {
                    "uninitialized"
                } else if actual.is_none() {
                    "not-checked-out"
                } else if !source_matches
                    || state.and_then(|state| state.recorded.as_ref()) != Some(&expected_hex)
                {
                    "different"
                } else if expected != actual
                    || state.and_then(|state| state.checkout.as_ref())
                        != actual.as_ref().map(|pin| pin.hex()).as_ref()
                {
                    "local-work"
                } else {
                    "synced"
                };
                {
                    let store = store.clone();
                    let prefixes =
                        jj_lib::id_prefix::IdPrefixContext::from_commit_change_ids_loader(
                            move || {
                                let Some(store) = &store else {
                                    return Ok(Vec::new());
                                };
                                let backend =
                                    jj_lib::git::get_git_backend(store).map_err(|error| {
                                        jj_lib::backend::BackendError::Other(error.into())
                                    })?;
                                pollster::block_on(backend.managed_commit_change_ids())
                            },
                        );
                    let language = self
                        .parent
                        .env()
                        .commit_template_language(self.parent.repo().as_ref(), &prefixes);
                    let template = if expected_commit.is_some() || actual_commit.is_some() {
                        Some(self.parent.parse_template(
                        self.ui,
                        &language,
                        "format_short_change_id(change_id) ++ \" \" ++ format_short_commit_id(commit_id)",
                        )?)
                    } else {
                        None
                    };
                    let mut output = self.ui.stdout_formatter().into_labeled("submodule");
                    write!(output.labeled("status").labeled(label), "{label}")?;
                    write!(output, " ")?;
                    write!(output.labeled("path"), "{display}")?;
                    write!(output, " ")?;
                    if let Some(commit) = &expected_commit {
                        template.as_ref().unwrap().format(commit, &mut **output)?;
                    } else {
                        write!(output, "- {expected_hex}")?;
                    }
                    write!(output, " ")?;
                    if let Some(commit) = &actual_commit {
                        template
                            .as_ref()
                            .unwrap()
                            .format(commit, *output.labeled("working_copy"))?;
                    } else {
                        write!(output, "- -")?;
                    }
                    writeln!(output)?;
                }
                if self.recursive
                    && let (Some(id), Some(store)) = (id, store)
                {
                    let current = if let Some(commit) = actual_commit.or(expected_commit) {
                        Some(commit)
                    } else if let Some(pin) = saved {
                        store.get_commit_async(&pin).await.ok()
                    } else {
                        None
                    };
                    if let Some(commit) = current {
                        let modules = modules_in_commit(&commit).await?;
                        self.print(ListNode {
                            id,
                            commit,
                            modules,
                            directory: node.directory.join(module.path.as_internal_file_string()),
                            prefix: format!("{display}/"),
                            loaded: node.loaded && actual.is_some(),
                        })
                        .await?;
                    }
                }
            }
            Ok(())
        })
    }
}

pub(crate) async fn modules_in_commit(
    commit: &jj_lib::commit::Commit,
) -> Result<Vec<jj_lib::submodule::Submodule>, CommandError> {
    let bytes = module_declarations(commit).await?;
    Ok(jj_lib::submodule::ModulesFile::parse(&bytes)?.modules()?)
}

/// Automatic checkout considers only unambiguous bindings to actual gitlinks.
pub(crate) async fn discover_in_commit(
    commit: &jj_lib::commit::Commit,
    directory: &std::path::Path,
) -> Result<Vec<jj_lib::submodule::Submodule>, CommandError> {
    let bytes = module_declarations(commit).await?;
    let mut modules = Vec::new();
    for module in jj_lib::submodule::ModulesFile::discover(&bytes) {
        if matches!(
            commit.tree().path_value(&module.path).await?.as_normal(),
            Some(jj_lib::backend::TreeValue::GitSubmodule(_))
        ) && jj_lib::submodule::resolve_url_for_store(directory, commit.store(), &module.url)
            .is_ok()
        {
            modules.push(module);
        }
    }
    Ok(modules)
}

async fn module_declarations(commit: &jj_lib::commit::Commit) -> Result<Vec<u8>, CommandError> {
    use futures::AsyncReadExt as _;
    let path =
        jj_lib::repo_path::RepoPath::from_internal_string(".gitmodules").expect("valid path");
    let value = commit.tree().path_value(path).await?;
    let Some(jj_lib::backend::TreeValue::File { id, .. }) = value.as_normal() else {
        return Ok(Vec::new());
    };
    let mut bytes = Vec::new();
    commit
        .store()
        .read_file(path, id)
        .await?
        .read_to_end(&mut bytes)
        .await?;
    Ok(bytes)
}
