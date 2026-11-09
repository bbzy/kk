// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Build inputs owned by one repository, without independent child KK stores.

use jj_lib::metadata::Identity;
use jj_lib::metadata::ROOT;
use jj_lib::submodule::managed::ManagedModules;
use jj_lib::submodule::managed_filesystem::ManagedFilesystem;
use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;

use super::*;

struct Input {
    path: PathBuf,
    commit: Commit,
}

fn registry(workspace: &WorkspaceCommandHelper) -> Result<ManagedModules> {
    let scope = super::super::submodule::owner_scope(workspace)
        .map_err(failure)?
        .context("managed build requires owner metadata")?;
    Ok(ManagedModules::new(
        workspace.repo_path().to_owned(),
        scope.workspace_id(),
        workspace
            .workspace()
            .repo_loader()
            .owner_metadata()
            .unwrap()
            .clone(),
    ))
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

async fn inputs(workspace: &WorkspaceCommandHelper) -> Result<Vec<Input>> {
    let registry = registry(workspace)?;
    let root = workspace
        .get_wc_commit()
        .await
        .map_err(failure)?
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
            let directory = contained(workspace.workspace_root(), &path)?;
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

impl KkSource<'_> {
    /// Retires obsolete workspace bindings before ordinary checkout can encounter
    /// them. Native objects, permanent identities and cached user files survive.
    pub(super) async fn reconcile_managed(
        &self,
        workspace: &WorkspaceCommandHelper,
        target: &Commit,
        selected: &[PathBuf],
    ) -> Result<()> {
        let registry = registry(workspace)?;
        let selected: BTreeSet<_> = selected.iter().cloned().collect();
        let mut found = BTreeSet::new();
        let mut contexts = Vec::new();
        let mut pending = vec![(ROOT, PathBuf::new(), target.clone())];
        let mut seen = BTreeSet::new();
        while let Some((parent, prefix, commit)) = pending.pop() {
            ensure!(seen.insert(parent), "duplicate desired module identity");
            let mut bindings = BTreeMap::new();
            for declaration in super::super::submodule::modules_in_commit(&commit)
                .await
                .map_err(failure)?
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
            let mut filesystem =
                ManagedFilesystem::lock(workspace.workspace_root(), owner.clone())?;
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

    pub(super) async fn managed_paths(
        &self,
        workspace: &WorkspaceCommandHelper,
    ) -> Result<Vec<PathBuf>> {
        Ok(inputs(workspace)
            .await?
            .into_iter()
            .map(|input| input.path)
            .collect())
    }

    pub(super) async fn prune_managed(
        &self,
        workspace: &WorkspaceCommandHelper,
        selected: &[PathBuf],
    ) -> Result<()> {
        let registry = registry(workspace)?;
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

    pub(super) async fn checkout_managed(
        &self,
        workspace: &WorkspaceCommandHelper,
        selected: &[PathBuf],
        warnings: &mut Vec<String>,
    ) -> Result<()> {
        let paths = selected
            .iter()
            .map(|path| RepoPathBuf::from_relative_path(path))
            .collect::<std::result::Result<BTreeSet<_>, _>>()?;
        self.prune_managed(workspace, selected).await?;
        super::super::submodule::load_managed_paths(self.ui, workspace, &paths)
            .await
            .map_err(failure)?;
        // Restoring an ancestor from cache may also restore unselected descendants.
        self.prune_managed(workspace, selected).await?;
        let loaded = inputs(workspace).await?;
        ensure!(
            loaded
                .iter()
                .map(|input| input.path.clone())
                .collect::<BTreeSet<_>>()
                == selected.iter().cloned().collect(),
            "managed build selection was not fully loaded"
        );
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
                warnings.push(format!("{} LFS files in {} remain pointers because their contents are unavailable: {}. Continuing the build.",
                    missing.len(), workspace.workspace_root().join(&input.path).display(), missing.join(", ")));
            }
        }
        Ok(())
    }

    pub(super) async fn protected_managed_files(
        &self,
        workspace: &WorkspaceCommandHelper,
    ) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for input in inputs(workspace).await? {
            files.extend(
                tree_entries(&input.commit)?
                    .into_iter()
                    .filter(|(_, value)| !matches!(value, TreeValue::GitSubmodule(_)))
                    .map(|(path, _)| workspace.workspace_root().join(&input.path).join(path)),
            );
        }
        Ok(files)
    }
}
