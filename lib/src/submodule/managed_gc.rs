// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Native object collection under the owning repository's maintenance lock.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::time::SystemTime;

use super::managed::ManagedModules;
use super::managed_working_copy::ManagedModuleWorkingCopy;
use crate::backend::Backend as _;
use crate::backend::CommitId;
use crate::git::get_git_backend;
use crate::lfs::RetainedObjects;
use crate::metadata::Identity;
use crate::metadata::ROOT;
use crate::object_id::ObjectId as _;
use crate::repo::ReadonlyRepo;
use crate::repo::Repo as _;
use crate::settings::UserSettings;

/// Collects native objects without creating independent module repositories.
/// The caller must hold the owner's exclusive maintenance lock.
pub async fn collect(
    repo: &ReadonlyRepo,
    repository: &Path,
    settings: &UserSettings,
) -> io::Result<usize> {
    let owner = repo
        .loader()
        .owner_metadata()
        .ok_or_else(|| io::Error::other("Module collection requires an owner"))?;
    let global = owner.scope(ROOT, ROOT);
    let registry = ManagedModules::new(repository.to_owned(), ROOT, owner.clone());
    let workspaces = global
        .record_keys("workspace-names", b"")
        .map_err(io::Error::other)?
        .into_iter()
        .map(|key| {
            Identity::try_from(key).map_err(|_| io::Error::other("Invalid workspace identity"))
        })
        .collect::<io::Result<Vec<_>>>()?;

    // Validate every store and cached checkout before deleting any objects.
    let mut pending = BTreeMap::new();
    let mut protected = BTreeSet::new();
    for key in global
        .object_keys("modules", b"")
        .map_err(io::Error::other)?
    {
        let id =
            Identity::try_from(key).map_err(|_| io::Error::other("Invalid module identity"))?;
        let module = registry.get(id)?;
        if Path::new(&module.git_store).starts_with("submodules/retired") {
            return Err(io::Error::other("Active module uses retired storage"));
        }
        let store = registry
            .load_store(id, settings)
            .map_err(io::Error::other)?;
        let backend = get_git_backend(&store).map_err(io::Error::other)?;
        let (mut pins, published) =
            unpublished_roots(backend, &registry.repository_scope(id)).await?;
        if !pins.is_empty()
            || !backend
                .legacy_history_roots()
                .map_err(io::Error::other)?
                .is_empty()
            || !native_refs_are_published(backend, &published)?
        {
            protected.insert(id);
        }
        for workspace in &workspaces {
            if let Some(pin) = ManagedModuleWorkingCopy::saved_commit(&owner.scope(id, *workspace))
                .map_err(io::Error::other)?
            {
                let oid = gix::ObjectId::try_from(pin.as_bytes()).map_err(io::Error::other)?;
                backend
                    .git_repo()
                    .find_commit(oid)
                    .map_err(io::Error::other)?;
                pins.insert(pin);
            }
        }
        pending.insert(id, (module, store, pins));
    }

    let mut ordered = Vec::new();
    let mut visited = BTreeSet::from([ROOT]);
    while !pending.is_empty() {
        let ready = pending
            .iter()
            .filter_map(|(id, (module, _, _))| visited.contains(&module.parent).then_some(*id))
            .collect::<Vec<_>>();
        if ready.is_empty() {
            return Err(io::Error::other("Invalid module parent graph"));
        }
        for id in ready {
            ordered.push(pending.remove(&id).unwrap());
            visited.insert(id);
        }
    }

    // A forgotten owner workspace can still contain recoverable module files.
    // Inspect registered paths and unloaded caches, not only current view WC IDs.
    for workspace in &workspaces {
        let name = global
            .record("workspace-names", workspace)
            .map_err(io::Error::other)?
            .ok_or_else(|| io::Error::other("Missing workspace name"))?;
        let Some(path) = global
            .record("workspace-paths", &name)
            .map_err(io::Error::other)?
        else {
            for (module, _, _) in &ordered {
                if ManagedModuleWorkingCopy::saved_commit(&owner.scope(module.id, *workspace))
                    .map_err(io::Error::other)?
                    .is_some()
                {
                    protected.insert(module.id);
                }
            }
            continue;
        };
        let root =
            repository.join(crate::file_util::path_from_bytes(&path).map_err(io::Error::other)?);
        let placements = ManagedModules::new(repository.to_owned(), *workspace, owner.clone());
        let mut directories = BTreeMap::from([(ROOT, root.clone())]);
        for (module, _, _) in &ordered {
            let parent = directories.get(&module.parent);
            if let (Some(parent), Some(path)) = (
                parent,
                placements
                    .scope(module.parent)
                    .record("module-paths", &module.id)
                    .map_err(io::Error::other)?,
            ) {
                let path = std::str::from_utf8(&path).map_err(io::Error::other)?;
                super::validate_path(path).map_err(io::Error::other)?;
                let directory = parent.join(path);
                match directory.symlink_metadata() {
                    Ok(_) => {
                        protected.insert(module.id);
                    }
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
                directories.insert(module.id, directory);
            }
            let cache = root.join(ManagedModules::unloaded_path(module.id));
            match cache.symlink_metadata() {
                Ok(_) => {
                    protected.insert(module.id);
                    directories.insert(module.id, cache);
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
    }
    let now = SystemTime::now();
    repo.op_store()
        .gc(std::slice::from_ref(repo.op_id()), now)
        .await
        .map_err(io::Error::other)?;
    let backend = get_git_backend(repo.store()).map_err(io::Error::other)?;
    let heads = repo
        .index()
        .all_heads_for_gc()
        .map_err(io::Error::other)?
        .collect::<Vec<_>>();
    backend.gc(&heads, now).await.map_err(io::Error::other)?;
    let mut retained = BTreeMap::from([(ROOT, RetainedObjects::scan(backend)?)]);
    let progress = repo.store().progress().start(
        "Collecting submodule objects",
        "submodules",
        Some(ordered.len() as u64),
    );
    for (module, store, pins) in &mut ordered {
        let backend = get_git_backend(store).map_err(io::Error::other)?;
        let git = backend.git_repo();
        for pin in &retained[&module.parent].submodule_pins {
            if pin.as_bytes().len() != git.object_hash().len_in_bytes() {
                continue;
            }
            let oid = gix::ObjectId::try_from(pin.as_bytes()).map_err(io::Error::other)?;
            if let Some(object) = git.try_find_object(oid).map_err(io::Error::other)? {
                if object.kind != gix::objs::Kind::Commit {
                    return Err(io::Error::other("Module pin does not reference a commit"));
                }
                pins.insert(CommitId::from_bytes(oid.as_bytes()));
            }
        }
        drop(git);
        backend
            .gc(&pins.iter().cloned().collect::<Vec<_>>(), now)
            .await
            .map_err(io::Error::other)?;
        let objects = RetainedObjects::scan(backend)?;
        retained.insert(module.id, objects);
        progress.advance(1);
    }

    drop(progress);
    // Configured storage can overlap between root and module stores. No payload
    // deletion is safe until every native store has been scanned successfully.
    let mut payloads_to_keep = RetainedObjects::default();
    for objects in retained.values() {
        payloads_to_keep.retain_payloads_from(objects);
    }
    // Legacy retirement decisions remain valid after ownership is migrated.
    // Finish their interrupted deletions, including those below nested stores.
    super::gc::collect_retired(repository).map_err(io::Error::other)?;
    for (module, _, _) in &ordered {
        let store = registry.git_store_path(module.id)?;
        let repository = store
            .parent()
            .ok_or_else(|| io::Error::other("Module store has no repository directory"))?;
        super::gc::collect_retired(repository).map_err(io::Error::other)?;
    }
    let mut payloads = payloads_to_keep.collect_payloads(backend)?;
    for (_, store, _) in &ordered {
        payloads += payloads_to_keep
            .collect_payloads(get_git_backend(&store).map_err(io::Error::other)?)?;
    }
    // Native stores and configured LFS storage can depend on another module's
    // physical directory, even when their logical module parents are unrelated.
    let mut directory_owners = BTreeMap::<PathBuf, Vec<Identity>>::new();
    for (module, _, _) in &ordered {
        let directory = repository
            .join(&module.git_store)
            .parent()
            .unwrap()
            .to_owned();
        directory_owners
            .entry(std::fs::canonicalize(directory)?)
            .or_default()
            .push(module.id);
    }
    let mut dependencies = BTreeMap::<Identity, BTreeSet<Identity>>::new();
    for (id, store) in std::iter::once((ROOT, repo.store()))
        .chain(ordered.iter().map(|(module, store, _)| (module.id, store)))
    {
        let backend = get_git_backend(store).map_err(io::Error::other)?;
        let cache = crate::lfs::Cache::from_backend(backend)?;
        for path in [backend.git_repo_path(), cache.storage_directory()] {
            let path = match std::fs::canonicalize(path) {
                Ok(path) => path,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            for ancestor in path.ancestors() {
                for owner in directory_owners.get(ancestor).into_iter().flatten() {
                    if *owner != id {
                        dependencies.entry(id).or_default().insert(*owner);
                    }
                }
            }
        }
    }
    let mut kept;
    let mut retired = Vec::new();
    loop {
        let previous = protected.len();
        // Independent work protects the containing subtree. Published internal
        // gitlinks alone must not retain an otherwise unreferenced subtree.
        for (module, _, _) in ordered.iter().rev() {
            if protected.contains(&module.id) {
                protected.insert(module.parent);
            }
        }
        kept = BTreeSet::from([ROOT]);
        retired.clear();
        for (module, store, _) in &ordered {
            let referenced = if kept.contains(&module.parent) {
                let objects = &retained[&module.parent];
                let git = get_git_backend(store).map_err(io::Error::other)?.git_repo();
                let mut found = objects.unknown_submodule_references
                    || objects.submodule_names.contains(&module.name);
                for pin in &objects.submodule_pins {
                    if pin.as_bytes().len() == git.object_hash().len_in_bytes()
                        && git
                            .try_find_object(
                                gix::ObjectId::try_from(pin.as_bytes())
                                    .map_err(io::Error::other)?,
                            )
                            .map_err(io::Error::other)?
                            .is_some()
                    {
                        found = true;
                    }
                }
                found
            } else {
                false
            };
            if protected.contains(&module.id) || referenced {
                kept.insert(module.id);
            } else {
                retired.push(module.clone());
            }
        }
        for id in &kept {
            protected.extend(dependencies.get(id).into_iter().flatten().copied());
        }
        if previous == protected.len() {
            break;
        }
    }
    for module in &retired {
        let directory = Path::new(&module.git_store).parent().unwrap();
        if ordered.iter().any(|(other, _, _)| {
            kept.contains(&other.id) && Path::new(&other.git_store).starts_with(directory)
        }) {
            return Err(io::Error::other(
                "Retired module contains retained native storage",
            ));
        }
    }
    drop(ordered);
    retire_modules(repository, owner, &workspaces, &retired)?;
    collect_retired_stores(repository)?;
    Ok(payloads)
}

fn collect_retired_stores(repository: &Path) -> io::Result<()> {
    let directory = repository.join("submodules/retired");
    if !super::validate_directory(&directory).map_err(io::Error::other)? {
        return Ok(());
    }
    let mut garbage = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name
            .to_str()
            .ok_or_else(|| io::Error::other("Invalid retired module name"))?;
        if name.len() != 32
            || !name.bytes().all(|byte| byte.is_ascii_hexdigit())
            || !entry.file_type()?.is_dir()
        {
            return Err(io::Error::other("Invalid retired module directory"));
        }
        garbage.push(entry.path());
    }
    for directory in garbage {
        std::fs::remove_dir_all(directory)?;
    }
    Ok(())
}

fn native_refs_are_published(
    backend: &crate::git_backend::GitBackend,
    published: &BTreeSet<CommitId>,
) -> io::Result<bool> {
    let git = backend.git_repo();
    for reference in git
        .references()
        .map_err(io::Error::other)?
        .all()
        .map_err(io::Error::other)?
    {
        let mut reference = reference.map_err(io::Error::other)?;
        let name = reference.name().as_bstr();
        if name.starts_with(b"refs/jj/keep/")
            || name.starts_with(crate::git_backend::GitBackend::PATCH_REF_NAMESPACE.as_bytes())
        {
            continue;
        }
        let Ok(commit) = reference.peel_to_commit() else {
            return Ok(false);
        };
        if !published.contains(&CommitId::from_bytes(commit.id.as_bytes())) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn retire_modules(
    repository: &Path,
    owner: &std::sync::Arc<crate::metadata::MetadataSession>,
    workspaces: &[Identity],
    modules: &[super::managed::ManagedModule],
) -> io::Result<()> {
    if modules.is_empty() {
        return Ok(());
    }
    let mut filesystem =
        super::managed_filesystem::ManagedFilesystem::lock(repository, owner.clone())?;
    let global = owner.scope(ROOT, ROOT);
    let mut sources = modules
        .iter()
        .map(|module| {
            PathBuf::from(&module.git_store)
                .parent()
                .unwrap()
                .to_owned()
        })
        .collect::<Vec<_>>();
    sources.sort();
    let mut roots = Vec::<PathBuf>::new();
    for source in sources {
        if !roots.iter().any(|root| source.starts_with(root)) {
            roots.push(source);
        }
    }
    let garbage = repository.join("submodules/retired");
    super::validate_directory(&garbage).map_err(io::Error::other)?;
    std::fs::create_dir_all(&garbage)?;
    let moves = roots
        .into_iter()
        .map(|source| {
            let destination = PathBuf::from("submodules/retired")
                .join(crate::hex_util::encode_hex(&rand::random::<Identity>()));
            (source, destination)
        })
        .collect::<Vec<_>>();
    for module in modules {
        for workspace in workspaces {
            let registry = ManagedModules::new(repository.to_owned(), *workspace, owner.clone());
            if let Some(path) = registry
                .scope(module.parent)
                .record("module-paths", &module.id)
                .map_err(io::Error::other)?
            {
                let path = std::str::from_utf8(&path).map_err(io::Error::other)?;
                registry.remove_placement(
                    module.parent,
                    crate::repo_path::RepoPath::from_internal_string(path)
                        .map_err(io::Error::other)?,
                )?;
            }
        }
        owner.remove_module(module.id).map_err(io::Error::other)?;
        global
            .remove_object("modules", &module.id)
            .map_err(io::Error::other)?;
        let key = serde_json::to_vec(&(module.parent, &module.name, &module.url))?;
        global
            .remove_object("module-sources", &key)
            .map_err(io::Error::other)?;
        global
            .set_record("module-sources", &key, None)
            .map_err(io::Error::other)?;
    }
    filesystem.prepare_store_retirement(&moves)?;
    filesystem.apply()?;
    filesystem.publish()?;
    for (_, destination) in moves {
        std::fs::remove_dir_all(repository.join(destination))?;
    }
    Ok(())
}

async fn unpublished_roots(
    backend: &crate::git_backend::GitBackend,
    scope: &crate::metadata::MetadataScope,
) -> io::Result<(BTreeSet<CommitId>, BTreeSet<CommitId>)> {
    let mut pending = scope
        .latest_records("remote-heads", b"")
        .map_err(io::Error::other)?
        .into_iter()
        .map(|(_, bytes)| CommitId::new(bytes))
        .collect::<Vec<_>>();
    let mut published = BTreeSet::new();
    while let Some(id) = pending.pop() {
        if &id == backend.root_commit_id() || !published.insert(id.clone()) {
            continue;
        }
        let commit = backend.read_commit(&id).await.map_err(io::Error::other)?;
        pending.extend(commit.parents);
    }

    // A saved checkout is only the latest module revision. Hidden local commits
    // must survive owner operation pruning. Successful shallow maintenance removes
    // pruned native objects; a later import can restore them as unpublished roots.
    let git = backend.git_repo();
    let mut roots = BTreeSet::new();
    for bytes in scope
        .object_keys("git-extra", b"")
        .map_err(io::Error::other)?
    {
        let id = CommitId::new(bytes);
        if published.contains(&id) || &id == backend.root_commit_id() {
            continue;
        }
        let oid = gix::ObjectId::try_from(id.as_bytes()).map_err(io::Error::other)?;
        let Some(object) = git.try_find_object(oid).map_err(io::Error::other)? else {
            continue;
        };
        if object.kind != gix::objs::Kind::Commit {
            return Err(io::Error::other("Imported module ID is not a commit"));
        }
        roots.insert(id);
    }
    Ok((roots, published))
}
