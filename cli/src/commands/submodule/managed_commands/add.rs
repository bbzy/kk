// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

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
    let workspace = super::super::owner_scope(parent)?.unwrap().workspace_id();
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
        .rewrite_commit(&current)
        .await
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

pub(in crate::commands::submodule) async fn add(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    args: &super::super::AddArgs,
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
    let cached = parent
        .workspace_root()
        .join(ManagedModules::unloaded_path(id));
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
    let result = super::super::rewrite_modules_with_moves(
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
