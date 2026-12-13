// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;

struct UnloadNode {
    parent: jj_lib::metadata::Identity,
    prefix: jj_lib::repo_path::RepoPathBuf,
    modules: Vec<jj_lib::submodule::Submodule>,
    store: Option<std::sync::Arc<jj_lib::store::Store>>,
    loaded: bool,
}

#[derive(Default)]
pub(super) struct RetainedPaths {
    pub loaded: Vec<(jj_lib::repo_path::RepoPathBuf, Identity)>,
    pub inactive: Vec<(jj_lib::repo_path::RepoPathBuf, CheckoutState)>,
}

pub(super) async fn select_retained_paths(
    parent: &WorkspaceCommandHelper,
    registry: &ManagedModules,
    paths: &[String],
) -> Result<RetainedPaths, CommandError> {
    let requested = paths
        .iter()
        .map(|path| parent.parse_file_path(path))
        .collect::<Result<std::collections::BTreeSet<_>, _>>()?;
    let mut found = std::collections::BTreeSet::new();
    let mut selected = RetainedPaths::default();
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
            let id = placements.get(&module.path).copied();
            let checkout = read_checkout(registry, id)?;
            if exact && node.loaded && !checkout.loaded() {
                selected.inactive.push((path.clone(), checkout.clone()));
            }
            let Some(id) = id else {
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
            let loaded = node.loaded && checkout.loaded();
            if exact && loaded {
                selected.loaded.push((path.clone(), id));
            }
            if requested
                .iter()
                .any(|target| target != &path && target.starts_with(&path))
            {
                if loaded {
                    let directory = jj_lib::submodule::child_path(parent.workspace_root(), &path)?;
                    ManagedModuleWorkingCopy::check_directory(&directory)?;
                }
                let Some(pin) = checkout.pin() else {
                    continue;
                };
                let store = registry
                    .load_store(id, parent.settings())
                    .map_err(|err| user_error_with_message("Failed to open module objects", err))?;
                let commit = store.get_commit_async(pin).await?;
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
        .loaded
        .iter()
        .map(|(path, _)| path.clone())
        .collect::<Vec<_>>();
    selected.loaded.retain(|(path, _)| {
        !selected_paths
            .iter()
            .any(|other| path != other && path.starts_with(other))
    });
    Ok(selected)
}
