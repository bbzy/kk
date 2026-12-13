// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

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

pub(super) async fn check_clean_module_files(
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
        let cached = parent.workspace_root().join(ManagedModules::unloaded_path(id));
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

pub(in crate::commands::submodule) async fn remove(
    ui: &Ui,
    parent: &mut WorkspaceCommandHelper,
    paths: &[String],
) -> Result<(), CommandError> {
    parent.check_working_copy_writable()?;
    let direct = super::super::select(parent, &[])?;
    for path in paths {
        let requested = parent.parse_file_path(path)?;
        if !direct.iter().any(|module| module.path == requested) {
            return remove_nested(ui, parent, paths).await;
        }
    }
    let selected = super::super::select(parent, paths)?;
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
                let destination = ManagedModules::unloaded_path(*id);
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
    super::super::rewrite_modules_with_moves(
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
                let destination = ManagedModules::unloaded_path(id);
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
