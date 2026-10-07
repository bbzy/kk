// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

pub(super) async fn prepare_nested_checkout(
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
        check_removed_links(registry, id, &directory, &old, &new, &[]).await?;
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
            let checkout = read_checkout(registry, Some(descendant))?;
            let Some(actual) = checkout.pin().cloned() else {
                continue;
            };
            let loaded = checkout.loaded();
            let disk = if loaded {
                jj_lib::submodule::child_path(&directory, &path)?
            } else if restore_cached
                && matches!(checkout, CheckoutState::Cached(_))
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
                #[cfg(feature = "watchman")]
                if loaded
                    && !missing
                    && disk == logical
                    && let Some(plan) = owner_checkout.as_deref_mut()
                {
                    plan.coverage
                        .capture(parent, registry.scope(descendant), &disk, &store);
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
    checkout: &mut super::super::SubmoduleCheckout,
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
        let cached = ManagedModules::unloaded_path(old_id);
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
    let cached = parent
        .workspace_root()
        .join(ManagedModules::unloaded_path(id));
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
pub(in crate::commands::submodule) async fn prepare_checkout(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    old: Option<&jj_lib::commit::Commit>,
    new: &jj_lib::commit::Commit,
    force: bool,
    restore_cached: bool,
) -> Result<super::super::SubmoduleCheckout, CommandError> {
    use jj_lib::backend::TreeValue;
    use jj_lib::matchers::Matcher as _;
    let registry = registry(parent)?;
    let mut checkout = super::super::SubmoduleCheckout {
        owner: old
            .is_none_or(|old| old.tree().tree_ids_and_labels() != new.tree().tree_ids_and_labels())
            .then(ManagedCheckout::default),
        states: super::super::load_states(parent)?,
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
        let retained = read_checkout(&registry, Some(id))?;
        let mut actual = match &retained {
            CheckoutState::Loaded(pin) => Some(pin.clone()),
            _ => None,
        };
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
            && !matches!(retained, CheckoutState::UnloadedInPlace(_))
        {
            if let Some(saved) = retained.pin().cloned()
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
            #[cfg(feature = "watchman")]
            if cached_directory.is_none() && !missing && disk == logical {
                plan.coverage
                    .capture(parent, registry.scope(id), &disk, &store);
            }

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

/// Check before publishing, including syncs that reconcile placements only
/// after publication. Explicit removals have already validated their moves.
pub(crate) async fn protect_gitlinks(
    parent: &WorkspaceCommandHelper,
    old: &jj_lib::commit::Commit,
    new: &jj_lib::commit::Commit,
    moves: &[(PathBuf, PathBuf)],
) -> Result<(), CommandError> {
    if old.tree().tree_ids_and_labels() == new.tree().tree_ids_and_labels()
        || parent.workspace().repo_loader().owner_metadata().is_none()
    {
        return Ok(());
    }
    check_removed_links(
        &registry(parent)?,
        ROOT,
        parent.workspace_root(),
        old,
        new,
        moves,
    )
    .await
}

/// Use the actual tree diff. Neither declarations nor registered placements
/// alone cover an uninitialized gitlink, including one without .gitmodules.
async fn check_removed_links(
    registry: &ManagedModules,
    owner: Identity,
    directory: &std::path::Path,
    old: &jj_lib::commit::Commit,
    new: &jj_lib::commit::Commit,
    moves: &[(PathBuf, PathBuf)],
) -> Result<(), CommandError> {
    use futures::StreamExt as _;
    use jj_lib::backend::TreeValue;
    // Check every removed gitlink, including ones without a registration.
    // The checkout can reuse this exact file-level diff if we reach its end.
    let mut diff = old
        .tree()
        .diff_for_file_system(&new.tree(), &jj_lib::matchers::EverythingMatcher);
    let mut placements = None;
    while let Some(entry) = diff.next().await {
        let values = entry.values?;
        if !matches!(values.before.as_normal(), Some(TreeValue::GitSubmodule(_)))
            || matches!(values.after.as_normal(), Some(TreeValue::GitSubmodule(_)))
            || moves
                .iter()
                .any(|(from, _)| from == std::path::Path::new(entry.path.as_internal_file_string()))
        {
            continue;
        }
        let bindings = match &placements {
            Some(bindings) => bindings,
            None => placements.insert(registry.placements(owner)?),
        };
        let id = bindings
            .iter()
            .find(|(path, _)| *path == entry.path)
            .map(|(_, id)| *id);
        if read_checkout(registry, id)?.loaded() {
            continue;
        }
        let disk = jj_lib::submodule::child_path(directory, &entry.path)?;
        if DirectoryState::read(&disk)? == DirectoryState::NonEmpty {
            return Err(user_error(format!(
                "Cannot remove gitlink at {} while its directory contains unmanaged files.",
                disk.display()
            )).hinted("Move the files to a safe location before switching revisions. Otherwise the parent may track them."));
        }
    }
    Ok(())
}
