// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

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

struct ModulePathEntry {
    id: jj_lib::metadata::Identity,
    declaration: jj_lib::submodule::Submodule,
    path: jj_lib::repo_path::RepoPathBuf,
    commit: jj_lib::commit::Commit,
}

pub(in crate::commands::submodule) async fn load_revision(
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
    if !super::super::select(parent, &[])?
        .iter()
        .any(|module| module.path == requested)
    {
        return load_nested_revision(ui, parent, paths, &requested, revision, recursive).await;
    }
    let mut selected = super::super::select(parent, paths)?;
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
    super::super::rewrite_pin(ui, parent, &module.path, &target).await?;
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
    super::super::rewrite_pin(ui, parent, &entries[0].path, &target).await?;
    load_impl(ui, parent, paths, recursive, None, false).await
}

/// Loads previously uninitialized modules without creating child repositories.
/// All destinations are checked before fetching; files become visible only after
/// the complete metadata batch and directory moves have been checkpointed.
pub(in crate::commands::submodule) async fn load(
    ui: &Ui,
    parent: &WorkspaceCommandHelper,
    paths: &[String],
    recursive: bool,
) -> Result<(), CommandError> {
    load_impl(ui, parent, paths, recursive, None, true).await
}

pub(in crate::commands::submodule) async fn load_selected(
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
        super::super::select(parent, &[])?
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
            let source = parent.workspace_root().join(ManagedModules::unloaded_path(existing.id));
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
                        .join(ManagedModules::unloaded_path(existing.id))
                        .is_dir()
                {
                    let cached = parent.workspace_root().join(ManagedModules::unloaded_path(existing.id));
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

/// Restores an unchanged cached working directory without copying any files.
/// Returns false before changing anything when a requested module needs fetching.
pub(in crate::commands::submodule) async fn restore_cached(
    parent: &WorkspaceCommandHelper,
    paths: &[String],
) -> Result<bool, CommandError> {
    use jj_lib::matchers::Matcher as _;

    parent.check_working_copy_writable()?;
    let mut modules = super::super::select(parent, &[])?;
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
        let source = ManagedModules::unloaded_path(*id);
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
