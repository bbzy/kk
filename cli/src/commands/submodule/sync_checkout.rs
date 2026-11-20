// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Checkout of exact module pins from a repository owner's local stores.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::ensure;
use jj_lib::backend::BackendError;
use jj_lib::backend::TreeValue;
use jj_lib::commit::Commit;
use jj_lib::git;
use jj_lib::lfs;
use jj_lib::metadata::Identity;
use jj_lib::metadata::ROOT;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::submodule;
use jj_lib::submodule::SubmoduleStates;
use jj_lib::submodule::managed::ManagedModules;
use jj_lib::submodule::managed_filesystem::ManagedFilesystem;
use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;

use crate::cli_util::WorkspaceCommandHelper;
use crate::command_error::CommandError;
use crate::ui::Ui;

pub(in crate::commands) struct Input {
    pub path: PathBuf,
    pub commit: Commit,
}

/// Resolves actual placement through live or cached ancestors, independently of
/// the next revision's paths. All components are validated again by the move journal.
fn physical_path(registry: &ManagedModules, mut module: Identity) -> Result<PathBuf> {
    let mut parts = Vec::new();
    let mut seen = BTreeSet::new();
    let mut base = PathBuf::new();
    while module != ROOT {
        ensure!(seen.insert(module), "cyclic managed module ancestry");
        if ManagedModuleWorkingCopy::loaded_commit(&registry.scope(module))?.is_none() {
            base = PathBuf::from(".kk/managed-cache/unloaded")
                .join(jj_lib::hex_util::encode_hex(&module));
            break;
        }
        let parent = registry.get(module)?.parent;
        let path = registry
            .scope(parent)
            .record("module-paths", &module)?
            .context("loaded module has no placement")?;
        let path = RepoPathBuf::from_internal_string(std::str::from_utf8(&path)?)?;
        ensure!(!path.is_root(), "module placement cannot be root");
        parts.push(path);
        module = parent;
    }
    for part in parts.into_iter().rev() {
        base.push(part.as_internal_file_string());
    }
    Ok(base)
}

pub(in crate::commands) async fn inputs(workspace: &WorkspaceCommandHelper) -> Result<Vec<Input>> {
    let registry = super::managed_registry(workspace).map_err(CommandError::into_anyhow)?;
    let root = workspace
        .get_wc_commit()
        .await
        .map_err(CommandError::into_anyhow)?
        .context("build workspace has no revision")?;
    let mut pending = vec![(ROOT, PathBuf::new(), root)];
    let mut seen = BTreeSet::new();
    let mut inputs = Vec::new();
    while let Some((parent, prefix, commit)) = pending.pop() {
        for (path, module) in registry.placements(parent)? {
            let value = commit.tree().path_value(&path).await?;
            let Some(TreeValue::GitSubmodule(pin)) = value.as_normal() else {
                continue;
            };
            if ManagedModuleWorkingCopy::loaded_commit(&registry.scope(module))?.is_none() {
                continue;
            }
            ensure!(seen.insert(module), "duplicate managed build placement");
            let path = prefix.join(path.as_internal_file_string());
            let mut directory = workspace.workspace_root().to_owned();
            for component in path.components() {
                directory.push(component.as_os_str());
                if let Ok(metadata) = directory.symlink_metadata() {
                    ensure!(
                        metadata.is_dir(),
                        "repository path is not a directory: {}",
                        directory.display()
                    );
                }
            }
            ensure!(
                directory.is_dir(),
                "loaded build module is missing: {}",
                directory.display()
            );
            let store = registry.load_store(module, workspace.settings())?;
            let commit = store.get_commit_async(pin).await?;
            pending.push((module, path.clone(), commit.clone()));
            inputs.push(Input { path, commit });
        }
    }
    inputs.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(inputs)
}

/// Retires obsolete workspace bindings before ordinary checkout can encounter
/// them. Native objects, permanent identities and cached user files survive.
pub(in crate::commands) async fn reconcile_managed(
    workspace: &WorkspaceCommandHelper,
    target: &Commit,
    selected: &[PathBuf],
) -> Result<()> {
    let registry = super::managed_registry(workspace).map_err(CommandError::into_anyhow)?;
    let selected: BTreeSet<_> = selected.iter().cloned().collect();
    let mut found = BTreeSet::new();
    let mut contexts = Vec::new();
    let mut pending = vec![(ROOT, PathBuf::new(), target.clone())];
    let mut seen = BTreeSet::new();
    while let Some((parent, prefix, commit)) = pending.pop() {
        ensure!(seen.insert(parent), "duplicate desired module identity");
        let mut bindings = BTreeMap::new();
        for declaration in super::modules_in_commit(&commit)
            .await
            .map_err(CommandError::into_anyhow)?
        {
            let path = prefix.join(declaration.path.as_internal_file_string());
            if !selected.contains(&path) {
                continue;
            }
            let url = submodule::resolve_url_for_store(
                &workspace.workspace_root().join(&prefix),
                commit.store(),
                &declaration.url,
            )?;
            let descriptor = registry
                .find(parent, &declaration.name, &url)?
                .context("build bundle is missing a selected module binding")?;
            let value = commit.tree().path_value(&declaration.path).await?;
            let Some(TreeValue::GitSubmodule(pin)) = value.as_normal() else {
                return Err(anyhow!("selected build module has no gitlink"));
            };
            let child = registry
                .load_store(descriptor.id, workspace.settings())?
                .get_commit_async(pin)
                .await?;
            ensure!(found.insert(path.clone()), "duplicate desired module path");
            bindings.insert(declaration.path, descriptor.id);
            pending.push((descriptor.id, path, child));
        }
        contexts.push((parent, bindings));
    }
    ensure!(
        found == selected,
        "build module selection does not match target declarations"
    );

    let mut retired = Vec::new();
    for (parent, bindings) in contexts {
        for (path, module) in registry.placements(parent)? {
            if bindings.get(&path) == Some(&module) {
                continue;
            }
            let mut movement = None;
            if ManagedModuleWorkingCopy::loaded_commit(&registry.scope(module))?.is_some() {
                let physical = physical_path(&registry, module)?;
                match fs::symlink_metadata(workspace.workspace_root().join(&physical)) {
                    Ok(_) => {
                        let cache = PathBuf::from(".kk/managed-cache/unloaded")
                            .join(jj_lib::hex_util::encode_hex(&module));
                        fs::create_dir_all(
                            workspace.workspace_root().join(cache.parent().unwrap()),
                        )?;
                        movement = Some((physical, cache));
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
            retired.push((parent, path, module, movement));
        }
    }
    if retired.is_empty() {
        return Ok(());
    }
    // The move journal requires disjoint sources. Retire descendants before
    // ancestors in separate durable phases, publishing only each phase's
    // corresponding metadata so interruption always remains recoverable.
    retired.sort_by_key(|(_, _, _, movement)| {
        std::cmp::Reverse(
            movement
                .as_ref()
                .map_or(0, |(source, _)| source.components().count()),
        )
    });
    let owner = workspace
        .workspace()
        .repo_loader()
        .owner_metadata()
        .unwrap()
        .clone();
    while !retired.is_empty() {
        let mut deferred = Vec::new();
        let mut batch = Vec::new();
        let mut moves: Vec<(PathBuf, PathBuf)> = Vec::new();
        for (parent, path, module, movement) in retired {
            if movement.as_ref().is_some_and(|(source, _)| {
                moves
                    .iter()
                    .any(|(other, _)| source.starts_with(other) || other.starts_with(source))
            }) {
                deferred.push((parent, path, module, movement));
                continue;
            }
            if let Some(movement) = movement {
                moves.push(movement);
            }
            batch.push((parent, path, module));
        }
        let mut filesystem = ManagedFilesystem::lock(workspace.workspace_root(), owner.clone())?;
        let mut states = BTreeMap::new();
        for (parent, path, module) in batch {
            if ManagedModuleWorkingCopy::checkout_state(&registry.scope(module))?.is_some() {
                ManagedModuleWorkingCopy::set_loaded(&registry.scope(module), false)?;
            }
            registry.remove_placement(parent, &path)?;
            if let std::collections::btree_map::Entry::Vacant(entry) = states.entry(parent) {
                entry.insert(SubmoduleStates::load_managed(&registry.scope(parent))?);
            }
            states
                .get_mut(&parent)
                .unwrap()
                .modules
                .remove(path.as_internal_file_string());
        }
        for (parent, state) in states {
            state.save_managed(&registry.scope(parent))?;
        }
        if moves.is_empty() {
            owner.commit()?;
        } else {
            filesystem.prepare_moves(&moves)?;
            filesystem.apply()?;
            filesystem.publish()?;
        }
        retired = deferred;
    }
    Ok(())
}

pub(in crate::commands) async fn prune_managed(
    workspace: &WorkspaceCommandHelper,
    selected: &[PathBuf],
) -> Result<()> {
    let registry = super::managed_registry(workspace).map_err(CommandError::into_anyhow)?;
    let selected: BTreeSet<_> = selected.iter().collect();
    let mut moves = Vec::new();
    let mut unloaded = Vec::new();
    let mut pending = vec![(ROOT, PathBuf::new(), PathBuf::new())];
    let mut seen = BTreeSet::new();
    while let Some((parent, logical, physical)) = pending.pop() {
        for (path, module) in registry.placements(parent)? {
            ensure!(seen.insert(module), "duplicate managed build placement");
            let logical = logical.join(path.as_internal_file_string());
            let physical = physical.join(path.as_internal_file_string());
            let cache = PathBuf::from(".kk/managed-cache/unloaded")
                .join(jj_lib::hex_util::encode_hex(&module));
            let loaded =
                ManagedModuleWorkingCopy::loaded_commit(&registry.scope(module))?.is_some();
            if selected.contains(&logical) {
                // An unloaded ancestor can retain loaded descendants in its
                // cached directory. Prune them before updating its old pin.
                let physical = if loaded { physical } else { cache };
                if workspace.workspace_root().join(&physical).is_dir() {
                    pending.push((module, logical, physical));
                }
            } else if loaded {
                fs::create_dir_all(workspace.workspace_root().join(cache.parent().unwrap()))?;
                unloaded.push(module);
                match fs::symlink_metadata(workspace.workspace_root().join(&physical)) {
                    Ok(_) => moves.push((physical, cache)),
                    // Recreating a missing ancestor cache does not recreate
                    // excluded descendants. Preserve their identity/history,
                    // but do not retain a loaded flag for an absent directory.
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
        }
    }
    if unloaded.is_empty() {
        return Ok(());
    }
    let owner = workspace
        .workspace()
        .repo_loader()
        .owner_metadata()
        .unwrap()
        .clone();
    let mut filesystem = ManagedFilesystem::lock(workspace.workspace_root(), owner.clone())?;
    for module in unloaded {
        ManagedModuleWorkingCopy::set_loaded(&registry.scope(module), false)?;
    }
    if moves.is_empty() {
        owner.commit()?;
        return Ok(());
    }
    filesystem.prepare_moves(&moves)?;
    filesystem.apply()?;
    filesystem.publish()?;
    Ok(())
}

pub(in crate::commands) async fn checkout_managed(
    ui: &Ui,
    workspace: &WorkspaceCommandHelper,
    selected: &[PathBuf],
    warnings: &mut Vec<String>,
) -> Result<()> {
    let loaded = materialize_managed(ui, workspace, selected).await?;
    warn_missing_lfs(workspace, loaded, warnings).await
}

pub(in crate::commands) async fn materialize_managed(
    ui: &Ui,
    workspace: &WorkspaceCommandHelper,
    selected: &[PathBuf],
) -> Result<Vec<Input>> {
    let paths = selected
        .iter()
        .map(|path| RepoPathBuf::from_relative_path(path))
        .collect::<std::result::Result<BTreeSet<_>, _>>()?;
    prune_managed(workspace, selected).await?;
    super::load_managed_paths(ui, workspace, &paths)
        .await
        .map_err(CommandError::into_anyhow)?;
    // Restoring an ancestor from cache may also restore unselected descendants.
    prune_managed(workspace, selected).await?;
    let loaded = inputs(workspace).await?;
    ensure!(
        loaded
            .iter()
            .map(|input| input.path.clone())
            .collect::<BTreeSet<_>>()
            == selected.iter().cloned().collect(),
        "managed build selection was not fully loaded"
    );
    Ok(loaded)
}

async fn warn_missing_lfs(
    workspace: &WorkspaceCommandHelper,
    loaded: Vec<Input>,
    warnings: &mut Vec<String>,
) -> Result<()> {
    for input in loaded {
        let cache = lfs::Cache::from_backend(git::get_git_backend(input.commit.store())?)?;
        let mut missing = Vec::new();
        for entry in lfs::list_files(
            input.commit.store(),
            &workspace.workspace_root().join(&input.path),
            &input.commit.tree(),
        )
        .await?
        {
            if cache.open(&entry.pointer)?.is_none() {
                missing.push(entry.path.as_internal_file_string().to_owned());
            }
        }
        if !missing.is_empty() {
            warnings.push(format!(
                "{} LFS files in {} remain pointers because their contents are unavailable: {}. \
                 Continuing the build.",
                missing.len(),
                workspace.workspace_root().join(&input.path).display(),
                missing.join(", ")
            ));
        }
    }
    Ok(())
}

/// Resolve the available pins using the captured tree even when a module is unloaded.
pub(in crate::commands) async fn available_paths(
    workspace: &WorkspaceCommandHelper,
    root: &Commit,
    warnings: &mut Vec<String>,
) -> Result<Vec<PathBuf>> {
    let registry = super::managed_registry(workspace).map_err(CommandError::into_anyhow)?;
    let mut pending = vec![(ROOT, PathBuf::new(), root.clone())];
    let mut paths = Vec::new();
    while let Some((parent, prefix, commit)) = pending.pop() {
        for module in super::modules_in_commit(&commit)
            .await
            .map_err(CommandError::into_anyhow)?
        {
            let value = commit.tree().path_value(&module.path).await?;
            let Some(TreeValue::GitSubmodule(pin)) = value.as_normal() else {
                continue;
            };
            let path = prefix.join(module.path.as_internal_file_string());
            let url = submodule::resolve_url_for_store(
                &workspace.workspace_root().join(&prefix),
                commit.store(),
                &module.url,
            )?;
            if let Some(descriptor) = registry.find(parent, &module.name, &url)?
                && registry.git_store_path(descriptor.id)?.try_exists()?
            {
                let store = registry.load_store(descriptor.id, workspace.settings())?;
                match store.get_commit_async(pin).await {
                    Ok(child) => {
                        pending.push((descriptor.id, path.clone(), child));
                        paths.push(path);
                        continue;
                    }
                    Err(BackendError::ObjectNotFound { .. }) => {}
                    Err(err) => return Err(err.into()),
                }
            }
            warnings.push(format!(
                "Submodule {} remains unloaded because pin {} is unavailable.",
                path.display(),
                pin.hex()
            ));
        }
    }
    paths.sort();
    Ok(paths)
}
