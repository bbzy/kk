// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Native module objects and immutable metadata carried by an owner bundle.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use futures::AsyncReadExt as _;
use serde::Deserialize;
use serde::Serialize;

use super::Payload;
use super::PayloadSource;
use super::Result;
use super::TreeSnapshot;
use super::invalid;
use super::sync::Cancellation;
use crate::backend::BackendError;
use crate::backend::CommitId;
use crate::backend::TreeValue;
use crate::git::get_git_backend;
use crate::git_backend::read_bundle_commit;
use crate::lfs;
use crate::merged_tree::MergedTree;
use crate::metadata::Identity;
use crate::metadata::ROOT;
use crate::object_id::ObjectId as _;
use crate::patch;
use crate::repo::Repo;
use crate::repo_path::RepoPath;
use crate::store::Store;
use crate::submodule::ModulesFile;
use crate::submodule::managed::ManagedModules;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    parent: Option<usize>,
    name: String,
    path: String,
    url: String,
    pack_size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data_source: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    data: Option<super::snapshot::Manifest>,
}

impl Manifest {
    pub fn binding(&self) -> super::sync::ModuleInventory {
        super::sync::ModuleInventory {
            parent: self.parent,
            name: self.name.clone(),
            path: self.path.clone(),
            url: self.url.clone(),
            data_source: self.data_source,
            commits: Vec::new(),
            objects: Vec::new(),
            lfs: Vec::new(),
        }
    }
}

pub(super) struct Exports {
    pub manifests: Vec<Manifest>,
    entries: Vec<Export>,
    _directory: tempfile::TempDir,
}

struct Export {
    store: Arc<Store>,
    directory: PathBuf,
    id: Identity,
    pack: PathBuf,
    commits: BTreeMap<CommitId, super::snapshot::SnapshotCommit>,
    roots: BTreeSet<gix::ObjectId>,
    objects: BTreeSet<gix::ObjectId>,
    pointers: BTreeMap<String, PayloadSource>,
}

struct Work {
    parent: Option<usize>,
    store: Arc<Store>,
    directory: PathBuf,
    tree: MergedTree,
}

fn registry(repo: &dyn Repo) -> Result<Option<ManagedModules>> {
    let Some(owner) = repo.base_repo().loader().owner_metadata() else {
        return Ok(None);
    };
    let git = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
    let repository = git
        .git_repo_path()
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| invalid("Invalid owner repository path"))?;
    Ok(Some(ManagedModules::new(
        repository.to_owned(),
        ROOT,
        owner.clone(),
    )))
}

impl Exports {
    /// Captures selected snapshots without creating packs or requiring LFS bytes.
    pub async fn prepare(
        repo: &dyn Repo,
        snapshots: &[TreeSnapshot],
        workspace: &Path,
        cancel: Cancellation<'_>,
    ) -> Result<Self> {
        let directory = super::temporary_directory()?;
        let mut exports = Self {
            manifests: Vec::new(),
            entries: Vec::new(),
            _directory: directory,
        };
        let Some(registry) = registry(repo)? else {
            return Ok(exports);
        };
        let mut pending = VecDeque::new();
        for snapshot in snapshots {
            cancel.check()?;
            for tree in &snapshot.trees {
                pending.push_back(Work {
                    parent: None,
                    store: repo.store().clone(),
                    directory: workspace.to_owned(),
                    tree: MergedTree::resolved(
                        repo.store().clone(),
                        crate::backend::TreeId::try_from_hex(tree)
                            .ok_or_else(|| invalid("Invalid module source tree"))?,
                    ),
                });
            }
        }
        let mut visited = HashSet::new();
        let mut identities = BTreeMap::new();
        let mut stores = BTreeMap::<Identity, Arc<Store>>::new();
        while let Some(work) = pending.pop_front() {
            cancel.check()?;
            if !visited.insert((work.parent, work.tree.tree_ids().clone())) {
                continue;
            }
            let path = RepoPath::from_internal_string(".gitmodules").unwrap();
            let value = work.tree.path_value(path).await?;
            let Some(TreeValue::File { id, .. }) = value.as_normal() else {
                continue;
            };
            let mut bytes = Vec::new();
            work.store
                .read_file(path, id)
                .await?
                .read_to_end(&mut bytes)
                .await?;
            let declarations = ModulesFile::discover(&bytes);
            for declaration in declarations {
                cancel.check()?;
                let value = work.tree.path_value(&declaration.path).await?;
                let Some(TreeValue::GitSubmodule(pin)) = value.as_normal() else {
                    continue;
                };
                let source = match crate::submodule::resolve_url_for_store(
                    &work.directory,
                    &work.store,
                    &declaration.url,
                ) {
                    Ok(source) => source,
                    Err(_) => continue,
                };
                let parent = work.parent.map_or(ROOT, |i| exports.entries[i].id);
                let Some(module) = registry.find(parent, &declaration.name, &source)? else {
                    continue;
                };
                let store = if let Some(store) = stores.get(&module.id) {
                    store.clone()
                } else {
                    if !registry.git_store_path(module.id)?.try_exists()? {
                        continue;
                    }
                    let store = registry
                        .load_store(module.id, repo.base_repo().settings())
                        .map_err(|err| invalid(err.to_string()))?;
                    stores.insert(module.id, store.clone());
                    store
                };
                let commit = match store.get_commit_async(pin).await {
                    Ok(commit) => commit,
                    Err(BackendError::ObjectNotFound { .. }) => continue,
                    Err(err) => return Err(err.into()),
                };
                let key = (
                    work.parent,
                    declaration.name.clone(),
                    declaration.url.clone(),
                    declaration.path.clone(),
                );
                let index = if let Some(index) = identities.get(&key) {
                    *index
                } else {
                    let hash = get_git_backend(&store)
                        .map_err(|err| invalid(err.to_string()))?
                        .git_repo()
                        .object_hash();
                    if hash.len_in_bytes() != repo.store().commit_id_length() {
                        return Err(invalid("Module and owner object hash algorithms differ"));
                    }
                    let index = exports.entries.len();
                    exports.manifests.push(Manifest {
                        parent: work.parent,
                        name: declaration.name,
                        path: declaration.path.as_internal_file_string().to_owned(),
                        url: declaration.url,
                        pack_size: 0,
                        data_source: None,
                        data: Some(super::snapshot::Manifest {
                            modules: Vec::new(),
                            object_format: hash.to_string(),
                            commits: Vec::new(),
                            payloads: Vec::new(),
                        }),
                    });
                    exports.entries.push(Export {
                        store,
                        directory: work
                            .directory
                            .join(declaration.path.as_internal_file_string()),
                        id: module.id,
                        pack: exports
                            ._directory
                            .path()
                            .join(format!("module-{index}.pack")),
                        commits: BTreeMap::new(),
                        roots: BTreeSet::new(),
                        objects: BTreeSet::new(),
                        pointers: BTreeMap::new(),
                    });
                    identities.insert(key, index);
                    index
                };
                let entry = &mut exports.entries[index];
                let id = pin.clone();
                if id == *entry.store.root_commit_id() || entry.commits.contains_key(&id) {
                    continue;
                }
                let backend =
                    get_git_backend(&entry.store).map_err(|err| invalid(err.to_string()))?;
                let git = backend.git_repo();
                let raw = read_bundle_commit(&git, &id)?;
                let object = git
                    .find_object(gix::ObjectId::from_bytes_or_panic(id.as_bytes()))
                    .map_err(|err| invalid(err.to_string()))?;
                entry.roots.insert(
                    object
                        .try_to_commit_ref()
                        .map_err(|err| invalid(err.to_string()))?
                        .tree(),
                );
                let snapshot = TreeSnapshot::from_tree(&commit.tree());
                for tree in &snapshot.trees {
                    entry
                        .roots
                        .insert(super::parse_oid(tree, entry.store.commit_id_length())?);
                    pending.push_back(Work {
                        parent: Some(index),
                        store: entry.store.clone(),
                        directory: entry.directory.clone(),
                        tree: MergedTree::resolved(
                            entry.store.clone(),
                            crate::backend::TreeId::try_from_hex(tree).unwrap(),
                        ),
                    });
                }
                if raw.parents.len() == 1 && raw.parents != commit.parent_ids() {
                    super::snapshot::repair_module_patch(backend, &id, None).map_err(|err| {
                        invalid(format!("Submodule {}: {err}", entry.directory.display()))
                    })?;
                }
                let baseline = patch::capture_from_store(&commit).await?;
                for tree in baseline.roots() {
                    entry
                        .roots
                        .insert(super::parse_oid(tree, entry.store.commit_id_length())?);
                }
                entry.commits.insert(
                    id.clone(),
                    super::snapshot::SnapshotCommit {
                        id: id.hex(),
                        parents: raw.parents.iter().map(|id| id.hex()).collect(),
                        change_id: commit.change_id().hex(),
                        tree: snapshot,
                        patch: Some(baseline),
                    },
                );
            }
        }
        // Placement contexts remain distinct, while each native source is packed once.
        let mut sources = BTreeMap::<Identity, usize>::new();
        for index in 0..exports.entries.len() {
            cancel.check()?;
            let entry = &exports.entries[index];
            if let Some(source) = sources.get(&entry.id).copied() {
                let commits = entry.commits.clone();
                let roots = entry.roots.clone();
                exports.entries[source].commits.extend(commits);
                exports.entries[source].roots.extend(roots);
                exports.manifests[index].data_source = Some(source);
                exports.manifests[index].data = None;
            } else {
                sources.insert(entry.id, index);
            }
        }
        for (manifest, entry) in exports.manifests.iter_mut().zip(&mut exports.entries) {
            cancel.check()?;
            let Some(data) = &mut manifest.data else {
                continue;
            };
            data.commits = entry.commits.values().cloned().collect();
            let backend = get_git_backend(&entry.store).map_err(|err| invalid(err.to_string()))?;
            entry.objects =
                super::tree_objects_cancellable(&backend.git_repo(), entry.roots.clone(), cancel)?;
            entry.objects.extend(
                entry
                    .commits
                    .keys()
                    .map(|id| gix::ObjectId::from_bytes_or_panic(id.as_bytes())),
            );
            entry.pointers = super::payload_pointers_from_trees(
                &entry.store,
                &entry.directory,
                data.commits
                    .iter()
                    .flat_map(|c| [&c.tree, &c.patch.as_ref().unwrap().tree]),
                true,
                cancel,
            )
            .await?;
        }
        Ok(exports)
    }

    fn pack_all(&mut self, cancel: Cancellation<'_>) -> Result<()> {
        for (manifest, entry) in self.manifests.iter_mut().zip(&self.entries) {
            let Some(data) = &mut manifest.data else {
                continue;
            };
            let backend = get_git_backend(&entry.store).map_err(|err| invalid(err.to_string()))?;
            super::write_pack(backend, &entry.objects, &entry.pack, cancel)?;
            manifest.pack_size = entry.pack.metadata()?.len();
            let cache = lfs::Cache::from_backend(backend)?;
            for (oid, source) in &entry.pointers {
                cancel.check()?;
                if cache
                    .open_cancellable(&source.pointer, || cancel.check())?
                    .is_none()
                {
                    return Err(invalid(format!(
                        "Missing module LFS payload {oid}; fetch it before packing"
                    )));
                }
                data.payloads.push(Payload {
                    oid: oid.clone(),
                    size: source.pointer.size,
                    pointers: source.blobs.iter().cloned().collect(),
                });
            }
        }
        Ok(())
    }

    pub fn inventory(&self, cancel: Cancellation<'_>) -> Result<Vec<super::sync::ModuleInventory>> {
        self.manifests
            .iter()
            .zip(&self.entries)
            .map(|(manifest, entry)| {
                cancel.check()?;
                let commits = if let Some(data) = &manifest.data {
                    data.commits
                        .iter()
                        .map(|record| {
                            cancel.check()?;
                            Ok(super::sync::ModuleCommit {
                                id: record.id.clone(),
                                metadata: commit_fingerprint(record)?,
                                patch: patch_fingerprint(record.baseline()?)?,
                            })
                        })
                        .collect::<Result<Vec<_>>>()?
                } else {
                    Vec::new()
                };
                Ok(super::sync::ModuleInventory {
                    parent: manifest.parent,
                    name: manifest.name.clone(),
                    path: manifest.path.clone(),
                    url: manifest.url.clone(),
                    data_source: manifest.data_source,
                    commits,
                    objects: entry.objects.iter().map(ToString::to_string).collect(),
                    lfs: entry
                        .pointers
                        .iter()
                        .map(|(oid, source)| super::sync::LfsObject {
                            oid: oid.clone(),
                            size: source.pointer.size,
                        })
                        .collect(),
                })
            })
            .collect()
    }

    pub fn retain_available_lfs(&mut self, cancel: Cancellation<'_>) -> Result<()> {
        for entry in &mut self.entries {
            cancel.check()?;
            let backend = get_git_backend(&entry.store).map_err(|err| invalid(err.to_string()))?;
            let cache = lfs::Cache::from_backend(backend)?;
            let mut absent = Vec::new();
            for (oid, source) in &entry.pointers {
                cancel.check()?;
                if cache
                    .open_cancellable(&source.pointer, || cancel.check())?
                    .is_none()
                {
                    absent.push(oid.clone());
                }
            }

            for oid in absent {
                entry.pointers.remove(&oid);
            }
        }

        Ok(())
    }

    pub fn pack_missing(
        &self,
        missing: &[super::sync::ModuleMissing],
        cancel: Cancellation<'_>,
    ) -> Result<Option<Self>> {
        if missing.len() != self.entries.len() {
            return Err(invalid("Module requests do not match the sync offer"));
        }

        let directory = super::temporary_directory()?;
        let mut packed = Self {
            manifests: self.manifests.clone(),
            entries: Vec::new(),
            _directory: directory,
        };
        for (index, (entry, missing)) in self.entries.iter().zip(missing).enumerate() {
            cancel.check()?;
            let commits: BTreeSet<_> = missing.commits.iter().collect();
            let offered: BTreeSet<_> = entry.commits.keys().map(|id| id.hex()).collect();
            let objects = missing
                .objects
                .iter()
                .map(|id| super::parse_oid(id, entry.store.commit_id_length()))
                .collect::<Result<BTreeSet<_>>>()?;
            let lfs: BTreeSet<_> = missing.lfs.iter().collect();
            if commits.len() != missing.commits.len()
                || commits.iter().any(|id| !offered.contains(*id))
                || objects.len() != missing.objects.len()
                || !objects.is_subset(&entry.objects)
                || lfs.len() != missing.lfs.len()
                || lfs.iter().any(|id| !entry.pointers.contains_key(*id))
                || (self.manifests[index].data_source.is_some() && !missing.is_empty())
            {
                return Err(invalid("Module request is outside the sync offer"));
            }

            let pointers = lfs
                .into_iter()
                .map(|oid| {
                    let source = &entry.pointers[oid];
                    (
                        oid.clone(),
                        PayloadSource {
                            pointer: source.pointer.clone(),
                            blobs: source.blobs.clone(),
                        },
                    )
                })
                .collect();
            packed.entries.push(Export {
                store: entry.store.clone(),
                directory: entry.directory.clone(),
                id: entry.id,
                pack: packed
                    ._directory
                    .path()
                    .join(format!("module-{index}.pack")),
                commits: entry.commits.clone(),
                roots: BTreeSet::new(),
                objects,
                pointers,
            });
        }

        if missing.iter().all(super::sync::ModuleMissing::is_empty) {
            return Ok(None);
        }

        packed.pack_all(cancel)?;
        Ok(Some(packed))
    }

    pub fn write_packs(&self, output: &mut impl io::Write, cancel: Cancellation<'_>) -> Result<()> {
        for (manifest, entry) in self.manifests.iter().zip(&self.entries) {
            if manifest.data.is_none() {
                continue;
            }
            let mut pack = File::open(&entry.pack)?;
            let size = pack.metadata()?.len();
            super::copy_exact(&mut pack, output, size, cancel)?;
        }
        Ok(())
    }

    pub fn write_payloads(
        &self,
        output: &mut impl io::Write,
        cancel: Cancellation<'_>,
    ) -> Result<()> {
        for entry in &self.entries {
            if entry.pointers.is_empty() {
                continue;
            }
            let backend = get_git_backend(&entry.store).map_err(|err| invalid(err.to_string()))?;
            let cache = lfs::Cache::from_backend(backend)?;
            for source in entry.pointers.values() {
                let mut file = cache
                    .open_cancellable(&source.pointer, || cancel.check())?
                    .ok_or_else(|| invalid("Module LFS payload disappeared during packing"))?;
                super::copy_exact(&mut file, output, source.pointer.size, cancel)?;
            }
        }
        Ok(())
    }
}

pub(super) fn commit_fingerprint(record: &super::snapshot::SnapshotCommit) -> Result<String> {
    let mut record = record.clone();
    record.patch = None;
    let bytes = serde_json::to_vec(&record)?;
    Ok(super::hash_bytes(&mut io::Cursor::new(&bytes), bytes.len() as u64)?.to_string())
}

pub(super) fn patch_fingerprint(baseline: &patch::PatchBaseline) -> Result<String> {
    let bytes = serde_json::to_vec(baseline)?;
    Ok(super::hash_bytes(&mut io::Cursor::new(&bytes), bytes.len() as u64)?.to_string())
}

pub(super) async fn has_offered_patch(
    backend: &crate::git_backend::GitBackend,
    commit: &crate::commit::Commit,
    offered: &str,
) -> Result<bool> {
    let id = commit.id();
    let baseline = if let Some(saved) = patch::saved(backend, id)? {
        saved
    } else {
        let parents = backend.raw_parent_ids(id)?;
        if !parents.is_empty() && (parents.len() > 1 || parents != commit.parent_ids()) {
            return Ok(false);
        }
        patch::capture_from_store(commit).await?
    };
    if patch_fingerprint(&baseline)? != offered {
        return Err(invalid(format!("Original patch baseline differs for {id}")));
    }
    Ok(true)
}

/// Resolves existing receiver bindings without registering modules or creating stores.
async fn existing_stores(
    repo: &dyn Repo,
    inventory: &[super::sync::ModuleInventory],
    workspace: &Path,
    cancel: Cancellation<'_>,
) -> Result<Vec<Option<(Identity, Arc<Store>, PathBuf)>>> {
    let registry = registry(repo)?;
    let mut stores: Vec<Option<(Identity, Arc<Store>, PathBuf)>> = Vec::new();
    for (index, binding) in inventory.iter().enumerate() {
        cancel.check()?;
        if binding.parent.is_some_and(|parent| parent >= index)
            || binding.name.is_empty()
            || binding.url.is_empty()
        {
            return Err(invalid("Invalid module sync identity"));
        }

        crate::submodule::validate_path(&binding.path).map_err(|err| invalid(err.to_string()))?;
        let Some(registry) = &registry else {
            stores.push(None);
            continue;
        };
        let (parent, store, directory) = match binding.parent {
            Some(parent) => match &stores[parent] {
                Some((id, store, directory)) => (*id, store.clone(), directory.clone()),
                None => {
                    stores.push(None);
                    continue;
                }
            },
            None => (ROOT, repo.store().clone(), workspace.to_owned()),
        };
        let url = crate::submodule::resolve_url_for_store(&directory, &store, &binding.url)
            .map_err(|err| invalid(err.to_string()))?;
        let Some(module) = registry.find(parent, &binding.name, &url)? else {
            stores.push(None);
            continue;
        };
        if !registry.git_store_path(module.id)?.try_exists()? {
            stores.push(None);
            continue;
        }

        let store = registry
            .load_store(module.id, repo.base_repo().settings())
            .map_err(|err| invalid(err.to_string()))?;
        stores.push(Some((module.id, store, directory.join(&binding.path))));
    }

    Ok(stores)
}

pub(super) async fn missing(
    repo: &dyn Repo,
    inventory: &[super::sync::ModuleInventory],
    workspace: &Path,
    cancel: Cancellation<'_>,
) -> Result<Vec<super::sync::ModuleMissing>> {
    if inventory.is_empty() {
        return Ok(Vec::new());
    }

    let stores = existing_stores(repo, inventory, workspace, cancel).await?;
    let registry = registry(repo)?;
    let hash_len = repo.store().commit_id_length();
    let mut result: Vec<_> = inventory
        .iter()
        .map(|_| super::sync::ModuleMissing::default())
        .collect();
    let mut checked = BTreeSet::new();
    for (index, binding) in inventory.iter().enumerate() {
        cancel.check()?;
        let source = binding.data_source.unwrap_or(index);
        if binding
            .data_source
            .is_some_and(|source| source >= index || inventory[source].data_source.is_some())
            || (binding.data_source.is_some()
                && (!binding.commits.is_empty()
                    || !binding.objects.is_empty()
                    || !binding.lfs.is_empty()))
        {
            return Err(invalid("Invalid shared module sync source"));
        }

        let offered = &inventory[source];
        let mut commits = BTreeSet::new();
        let mut objects = BTreeSet::new();
        let mut payloads = BTreeSet::new();
        let target = stores[index].as_ref();
        if !checked.insert((source, target.map(|(id, _, _)| *id))) {
            continue;
        }
        let backend = target
            .map(|(_, store, _)| get_git_backend(store))
            .transpose()
            .map_err(|err| invalid(err.to_string()))?;
        let git = backend.map(|backend| backend.git_repo());
        if git
            .as_ref()
            .is_some_and(|git| git.object_hash().len_in_bytes() != hash_len)
        {
            return Err(invalid("Module and owner object hash algorithms differ"));
        }
        for object in &offered.objects {
            cancel.check()?;
            let oid = super::parse_oid(object, hash_len)?;
            if !objects.insert(object) {
                return Err(invalid("Duplicate module sync object"));
            }

            if registry.is_some()
                && !git
                    .as_ref()
                    .map(|git| super::snapshot::verified_object(git, oid))
                    .transpose()?
                    .unwrap_or(false)
            {
                result[source].objects.push(object.clone());
            }
        }

        for record in &offered.commits {
            cancel.check()?;
            let oid = super::parse_oid(&record.id, hash_len)?;
            super::parse_oid(&record.metadata, 32)?;
            super::parse_oid(&record.patch, 32)?;
            if oid.is_null() || !commits.insert(&record.id) || !objects.contains(&record.id) {
                return Err(invalid("Invalid module sync commit"));
            }

            let mut present = false;
            if let (Some(registry), Some((module_id, store, _))) = (&registry, target) {
                let id = CommitId::from_bytes(oid.as_bytes());
                if registry
                    .repository_scope(*module_id)
                    .object("git-extra", id.as_bytes())
                    .map_err(io::Error::other)?
                    .is_some()
                    && super::snapshot::verified_object(git.as_ref().unwrap(), oid)?
                {
                    let commit = store.get_commit_async(&id).await?;
                    let raw = read_bundle_commit(git.as_ref().unwrap(), &id)?;
                    let metadata = super::snapshot::SnapshotCommit {
                        id: id.hex(),
                        parents: raw.parents.iter().map(|id| id.hex()).collect(),
                        change_id: commit.change_id().hex(),
                        tree: TreeSnapshot::from_tree(&commit.tree()),
                        patch: None,
                    };
                    if commit_fingerprint(&metadata)? != record.metadata {
                        return Err(invalid(
                            "Existing module commit metadata differs from the sync offer",
                        ));
                    }
                    let backend = get_git_backend(store).map_err(|err| invalid(err.to_string()))?;
                    present = has_offered_patch(backend, &commit, &record.patch).await?;
                }
            }

            if registry.is_some() && !present {
                result[source].commits.push(record.id.clone());
            }
        }

        if commits.is_empty() {
            return Err(invalid("Module sync has no selected commits"));
        }

        let cache = backend.map(lfs::Cache::from_backend).transpose()?;
        for object in &offered.lfs {
            cancel.check()?;
            if !payloads.insert(&object.oid) {
                return Err(invalid("Duplicate module sync LFS object"));
            }

            let pointer = object.pointer()?;
            if registry.is_some()
                && cache
                    .as_ref()
                    .map(|cache| cache.open(&pointer))
                    .transpose()?
                    .flatten()
                    .is_none()
            {
                result[source].lfs.push(object.oid.clone());
            }
        }
    }

    for missing in &mut result {
        missing.commits.sort();
        missing.commits.dedup();
        missing.objects.sort();
        missing.objects.dedup();
        missing.lfs.sort();
        missing.lfs.dedup();
    }

    Ok(result)
}

pub(super) fn validate(manifests: &[Manifest], hash_len: usize) -> Result<()> {
    let hash = match hash_len {
        20 => gix::hash::Kind::Sha1,
        32 => gix::hash::Kind::Sha256,
        _ => return Err(invalid("Unsupported module object hash")),
    };
    for (index, manifest) in manifests.iter().enumerate() {
        if manifest.parent.is_some_and(|parent| parent >= index)
            || manifest.name.is_empty()
            || manifest.url.is_empty()
        {
            return Err(invalid("Invalid module bundle identity"));
        }
        crate::submodule::validate_path(&manifest.path).map_err(|err| invalid(err.to_string()))?;
        if let Some(source) = manifest.data_source {
            if source >= index
                || manifests[source].data.is_none()
                || manifest.data.is_some()
                || manifest.pack_size != 0
            {
                return Err(invalid("Invalid shared module data source"));
            }
            continue;
        }
        let data = manifest
            .data
            .as_ref()
            .ok_or_else(|| invalid("Missing module snapshot data"))?;
        if !data.modules.is_empty() {
            return Err(invalid(
                "Nested module sections must use flat parent bindings",
            ));
        }
        if data.object_format != hash.to_string() {
            return Err(invalid("Module and owner object hash algorithms differ"));
        }
        data.validate(hash_len)?;
    }
    Ok(())
}

pub(super) fn section_size(manifests: &[Manifest]) -> Result<u64> {
    manifests.iter().try_fold(0u64, |total, manifest| {
        total
            .checked_add(manifest.pack_size)
            .ok_or_else(|| invalid("Invalid module section lengths"))
    })
}

pub(super) fn payloads(manifests: &[Manifest]) -> impl Iterator<Item = &Payload> {
    manifests
        .iter()
        .filter_map(|manifest| manifest.data.as_ref())
        .flat_map(|data| &data.payloads)
}

pub(super) fn read_packs(
    manifests: &[Manifest],
    input: &mut impl io::Read,
    directory: &Path,
    cancel: Cancellation<'_>,
) -> Result<()> {
    for (index, manifest) in manifests.iter().enumerate() {
        if manifest.data.is_none() {
            continue;
        }
        super::copy_exact(
            input,
            &mut File::create(directory.join(format!("module-{index}.pack")))?,
            manifest.pack_size,
            cancel,
        )?;
    }
    Ok(())
}

pub(super) fn install<'a>(
    repo: &dyn Repo,
    manifests: &[Manifest],
    directory: &Path,
    workspace: &Path,
    owner: &gix::Repository,
    trees: impl Iterator<Item = &'a TreeSnapshot>,
) -> Result<()> {
    install_impl(
        repo,
        manifests,
        directory,
        workspace,
        &[],
        None,
        false,
        owner,
        trees,
        Cancellation::default(),
    )
    .map(|_| ())
}

#[expect(clippy::too_many_arguments)]
pub(super) fn install_with_existing<'a>(
    repo: &dyn Repo,
    manifests: &[Manifest],
    directory: &Path,
    workspace: &Path,
    existing: &[Option<PathBuf>],
    owner: &gix::Repository,
    trees: impl Iterator<Item = &'a TreeSnapshot>,
    expected: Option<(
        &[super::sync::ModuleInventory],
        &[super::sync::ModuleMissing],
    )>,
    cancel: Cancellation<'_>,
) -> Result<Vec<Projection>> {
    install_impl(
        repo, manifests, directory, workspace, existing, expected, true, owner, trees, cancel,
    )
}

type BindingPins = BTreeMap<(String, String, String), BTreeSet<String>>;

fn declared_pins<'a>(
    git: &gix::Repository,
    trees: impl Iterator<Item = &'a TreeSnapshot>,
    cancel: Cancellation<'_>,
) -> Result<BindingPins> {
    let mut pins = BindingPins::new();
    let mut seen = BTreeSet::new();
    for id in trees.flat_map(|snapshot| &snapshot.trees) {
        cancel.check()?;
        if !seen.insert(id) {
            continue;
        }
        let tree = git
            .find_tree(super::parse_oid(id, git.object_hash().len_in_bytes())?)
            .map_err(|err| invalid(err.to_string()))?;
        let Some(config) = tree
            .lookup_entry_by_path(".gitmodules")
            .map_err(|err| invalid(err.to_string()))?
        else {
            continue;
        };
        if !config.mode().is_blob() {
            continue;
        }
        let blob = config.object().map_err(|err| invalid(err.to_string()))?;
        for module in ModulesFile::discover(&blob.data) {
            let path = module.path.as_internal_file_string();
            if let Some(entry) = tree
                .lookup_entry_by_path(path)
                .map_err(|err| invalid(err.to_string()))?
                && entry.mode().is_commit()
            {
                pins.entry((module.name, path.to_owned(), module.url))
                    .or_default()
                    .insert(entry.object_id().to_string());
            }
        }
    }
    Ok(pins)
}

fn verify_bindings<'a>(
    manifests: &[Manifest],
    directory: &Path,
    owner: &gix::Repository,
    trees: impl Iterator<Item = &'a TreeSnapshot>,
    cancel: Cancellation<'_>,
) -> Result<()> {
    let root = declared_pins(owner, trees, cancel)?;
    let mut children: Vec<BindingPins> = Vec::new();
    let mut referenced = vec![BTreeSet::new(); manifests.len()];
    for (index, binding) in manifests.iter().enumerate() {
        cancel.check()?;
        let parent = binding.parent.map_or(&root, |parent| &children[parent]);
        let key = (
            binding.name.clone(),
            binding.path.clone(),
            binding.url.clone(),
        );
        let pins = parent.get(&key).ok_or_else(|| {
            invalid("Module binding is not declared by the selected parent snapshots")
        })?;
        let source = binding.data_source.unwrap_or(index);
        let data = manifests[source]
            .data
            .as_ref()
            .expect("validated module source");
        let selected: Vec<_> = data
            .commits
            .iter()
            .filter(|record| pins.contains(&record.id))
            .collect();
        if selected.is_empty() {
            return Err(invalid("Module snapshots do not match a declared pin"));
        }
        referenced[source].extend(selected.iter().map(|record| &record.id));
        let git = gix::open(directory.join(format!("module-{source}.git")))
            .map_err(|err| invalid(err.to_string()))?;
        children.push(declared_pins(
            &git,
            selected.iter().map(|record| &record.tree),
            cancel,
        )?);
    }
    for (binding, pins) in manifests.iter().zip(referenced) {
        if let Some(data) = &binding.data
            && data.commits.len() != pins.len()
        {
            return Err(invalid("Module bundle includes an unreferenced snapshot"));
        }
    }
    Ok(())
}

#[expect(clippy::too_many_arguments)]
fn install_impl<'a>(
    repo: &dyn Repo,
    manifests: &[Manifest],
    directory: &Path,
    workspace: &Path,
    existing: &[Option<PathBuf>],
    expected: Option<(
        &[super::sync::ModuleInventory],
        &[super::sync::ModuleMissing],
    )>,
    defer: bool,
    owner: &gix::Repository,
    trees: impl Iterator<Item = &'a TreeSnapshot>,
    cancel: Cancellation<'_>,
) -> Result<Vec<Projection>> {
    if manifests.is_empty() {
        return Ok(Vec::new());
    }
    let registry =
        registry(repo)?.ok_or_else(|| invalid("Module bundles require owner metadata"))?;
    let mut validated = Vec::new();
    // Validate every module before staging any registry or commit metadata.
    for (index, manifest) in manifests.iter().enumerate() {
        cancel.check()?;
        let Some(data) = &manifest.data else {
            validated.push(None);
            continue;
        };
        let staging = directory.join(format!("module-{index}.git"));
        let hash = get_git_backend(repo.store())
            .map_err(|err| invalid(err.to_string()))?
            .git_repo()
            .object_hash();
        super::initialize_pack_repository(&staging, hash)?;
        if let Some(Some(path)) = existing.get(index) {
            std::fs::write(
                staging.join("objects/info/alternates"),
                format!("{}\n", path.join("objects").display()),
            )?;
        }
        let pack_index = super::import_pack(
            &directory.join(format!("module-{index}.pack")),
            &staging,
            hash,
            cancel,
        )?;
        let git = gix::open(&staging).map_err(|err| invalid(err.to_string()))?;
        let mut commits = Vec::new();
        let mut roots = BTreeSet::new();
        for record in &data.commits {
            cancel.check()?;
            let id = CommitId::try_from_hex(&record.id).unwrap();
            let mut commit = read_bundle_commit(&git, &id)?;
            if commit.parents.iter().map(|id| id.hex()).collect::<Vec<_>>() != record.parents {
                return Err(invalid("Module bundle parents differ from commit objects"));
            }
            let object = git
                .find_object(super::parse_oid(
                    &record.id,
                    repo.store().commit_id_length(),
                )?)
                .map_err(|err| invalid(err.to_string()))?;
            let raw = object
                .try_to_commit_ref()
                .map_err(|err| invalid(err.to_string()))?;
            roots.insert(raw.tree());
            roots.extend(record.patch_roots(repo.store().commit_id_length())?);
            let tree = record.tree.load(repo.store())?;
            if commit.root_tree != *tree.tree_ids()
                && (!commit.root_tree.is_resolved() || tree.tree_ids().is_resolved())
            {
                return Err(invalid("Module tree metadata differs from commit objects"));
            }
            let change = crate::backend::ChangeId::try_from_hex(&record.change_id).unwrap();
            if crate::git_backend::extract_change_id_from_commit(&raw)
                .is_some_and(|id| id != change)
                || commit.conflict_labels != *tree.labels().as_merge()
            {
                return Err(invalid("Module metadata differs from commit objects"));
            }
            commit.change_id = change;
            commit.root_tree = tree.tree_ids().clone();
            for tree in &record.tree.trees {
                roots.insert(super::parse_oid(tree, repo.store().commit_id_length())?);
            }
            commits.push((id, commit));
        }
        let objects = super::tree_objects_cancellable(&git, roots, cancel)?;
        let mut closure = objects.clone();
        closure.extend(
            data.commits
                .iter()
                .map(|record| super::parse_oid(&record.id, repo.store().commit_id_length()))
                .collect::<Result<Vec<_>>>()?,
        );
        super::verify_pack_objects(
            pack_index.as_deref(),
            hash,
            &closure,
            expected.map(|(_, missing)| missing[index].objects.as_slice()),
            cancel,
        )?;
        if let Some((expected, _)) = expected {
            let offered = expected[index]
                .objects
                .iter()
                .map(|id| super::parse_oid(id, repo.store().commit_id_length()))
                .collect::<Result<BTreeSet<_>>>()?;
            if closure != offered {
                return Err(invalid("Module closure differs from the sync offer"));
            }
            for object in &expected[index].lfs {
                if let Some(payload) = data
                    .payloads
                    .iter()
                    .find(|payload| payload.oid == object.oid)
                    && payload.size != object.size
                {
                    return Err(invalid("Module LFS size differs from the sync offer"));
                }
            }
        }
        let mut pointers = Vec::new();
        for payload in &data.payloads {
            cancel.check()?;
            for id in &payload.pointers {
                let id = super::parse_oid(id, repo.store().commit_id_length())?;
                if !objects.contains(&id) {
                    return Err(invalid(
                        "Module LFS pointer is not referenced by bundle snapshots",
                    ));
                }
                let object = git
                    .find_object(id)
                    .map_err(|err| invalid(err.to_string()))?;
                let pointer = lfs::Pointer::parse(&object.data)
                    .filter(|pointer| {
                        object.kind == gix::objs::Kind::Blob
                            && pointer.oid.to_string() == payload.oid
                            && pointer.size == payload.size
                            && pointer.can_materialize()
                    })
                    .ok_or_else(|| invalid("Module LFS pointer differs from bundle payload"))?;
                pointers.push(pointer);
            }
        }
        validated.push(Some((commits, pointers)));
    }
    verify_bindings(manifests, directory, owner, trees, cancel)?;
    let mut installed: Vec<(Identity, Arc<Store>, PathBuf)> = Vec::new();
    for manifest in manifests {
        cancel.check()?;
        let (parent, parent_store, parent_directory) = if let Some(parent) = manifest.parent {
            let (id, store, path) = &installed[parent];
            (*id, store.clone(), path.clone())
        } else {
            (ROOT, repo.store().clone(), workspace.to_owned())
        };
        let url = crate::submodule::resolve_url_for_store(
            &parent_directory,
            &parent_store,
            &manifest.url,
        )
        .map_err(|err| invalid(err.to_string()))?;
        if let Some(source) = manifest.data_source {
            let (id, store, _) = &installed[source];
            if registry
                .find(parent, &manifest.name, &url)?
                .is_none_or(|binding| binding.id != *id)
            {
                return Err(invalid(
                    "Shared module data resolves to different receiving repositories",
                ));
            }
            installed.push((*id, store.clone(), parent_directory.join(&manifest.path)));
            continue;
        }
        let module = registry.register(parent, &manifest.name, &url)?;
        let store = registry
            .initialize_store(
                module.id,
                repo.base_repo().settings(),
                get_git_backend(repo.store())
                    .map_err(|err| invalid(err.to_string()))?
                    .git_repo()
                    .object_hash(),
            )
            .map_err(|err| invalid(err.to_string()))?;
        installed.push((module.id, store, parent_directory.join(&manifest.path)));
    }

    let mut projections = Vec::new();
    for (index, ((id, store, _), records)) in installed.iter().zip(&validated).enumerate() {
        cancel.check()?;
        let Some((commits, pointers)) = records else {
            continue;
        };
        let backend = get_git_backend(store).map_err(|err| invalid(err.to_string()))?;
        let retained = retained_parents(&registry.repository_scope(*id), backend, commits, cancel)?;
        super::import_pack(
            &directory.join(format!("module-{index}.pack")),
            backend.git_repo_path(),
            backend.git_repo().object_hash(),
            cancel,
        )?;
        super::install_payloads(backend, pointers, directory, cancel)?;
        let data = manifests[index]
            .data
            .as_ref()
            .expect("validated module manifest");
        for (record, (id, _)) in data.commits.iter().zip(commits) {
            cancel.check()?;
            record.baseline()?.save(backend, id)?;
        }

        install_history(backend, commits, &retained, defer, cancel)?;
        if defer {
            backend.stage_bundle_metadata(commits)?;
            projections.push(Projection {
                module: *id,
                commits: commits.iter().map(|(id, _)| id.hex()).collect(),
                patches: true,
            });
        } else {
            backend.import_bundle_metadata(commits)?;
        }
    }
    Ok(projections)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Projection {
    module: Identity,
    commits: Vec<String>,
    #[serde(default)]
    patches: bool,
}

pub(super) fn project(
    repo_path: &Path,
    loader: &crate::repo::RepoLoader,
    projections: &[Projection],
) -> Result<()> {
    if projections.is_empty() {
        return Ok(());
    }
    let owner = loader
        .owner_metadata()
        .ok_or_else(|| invalid("Module projections require owner metadata"))?;
    let registry = ManagedModules::new(repo_path.to_owned(), ROOT, owner.clone());
    for projection in projections {
        let store = registry
            .load_store(projection.module, loader.settings())
            .map_err(|err| invalid(err.to_string()))?;
        let backend = get_git_backend(&store).map_err(|err| invalid(err.to_string()))?;
        let ids = projection
            .commits
            .iter()
            .map(|id| {
                super::parse_oid(id, store.commit_id_length())
                    .map(|oid| CommitId::from_bytes(oid.as_bytes()))
            })
            .collect::<Result<Vec<_>>>()?;
        if projection.patches {
            patch::verify_saved(backend, &ids.iter().cloned().collect())?;
        }
        backend
            .history_state()?
            .write_git_boundaries(backend.git_repo_path())?;
        backend.retain_bundle_commits(&ids)?;
    }
    Ok(())
}

pub(super) async fn existing_paths(
    repo: &dyn Repo,
    inventory: &[super::sync::ModuleInventory],
    workspace: &Path,
    cancel: Cancellation<'_>,
) -> Result<Vec<Option<PathBuf>>> {
    let stores = existing_stores(repo, inventory, workspace, cancel).await?;
    let mut paths = vec![None; inventory.len()];
    for (index, store) in stores.iter().enumerate() {
        cancel.check()?;
        if let Some((_, store, _)) = store {
            let source = inventory[index].data_source.unwrap_or(index);
            paths[source] = Some(
                get_git_backend(store)
                    .map_err(|err| invalid(err.to_string()))?
                    .git_repo_path()
                    .to_owned(),
            );
        }
    }

    Ok(paths)
}

pub(super) fn verify_offer(
    manifests: &[Manifest],
    inventory: &[super::sync::ModuleInventory],
    missing: &[super::sync::ModuleMissing],
) -> Result<()> {
    if missing.len() != inventory.len() {
        return Err(invalid("Invalid module request count"));
    }

    if missing.iter().all(super::sync::ModuleMissing::is_empty) {
        if !manifests.is_empty() {
            return Err(invalid("Unrequested module snapshot sections"));
        }
        return Ok(());
    }

    if manifests.len() != inventory.len() {
        return Err(invalid("Module bundle does not match the sync offer"));
    }

    for ((manifest, offered), requested) in manifests.iter().zip(inventory).zip(missing) {
        if manifest.parent != offered.parent
            || manifest.name != offered.name
            || manifest.path != offered.path
            || manifest.url != offered.url
            || manifest.data_source != offered.data_source
        {
            return Err(invalid("Module binding differs from the sync offer"));
        }

        if let Some(data) = &manifest.data {
            if data.commits.len() != offered.commits.len()
                || data
                    .payloads
                    .iter()
                    .map(|p| &p.oid)
                    .collect::<BTreeSet<_>>()
                    != requested.lfs.iter().collect()
            {
                return Err(invalid("Module snapshot differs from the sync offer"));
            }

            for (record, identity) in data.commits.iter().zip(&offered.commits) {
                if record.id != identity.id
                    || commit_fingerprint(record)? != identity.metadata
                    || patch_fingerprint(record.baseline()?)? != identity.patch
                {
                    return Err(invalid("Module metadata differs from the sync offer"));
                }
            }
        }
    }

    Ok(())
}

fn retained_parents(
    scope: &crate::metadata::MetadataScope,
    backend: &crate::git_backend::GitBackend,
    commits: &[(CommitId, crate::backend::Commit)],
    cancel: Cancellation<'_>,
) -> Result<BTreeSet<CommitId>> {
    let selected: BTreeSet<_> = commits.iter().map(|(id, _)| id).collect();
    let git = backend.git_repo();
    let mut retained = BTreeSet::new();
    for (_, commit) in commits {
        cancel.check()?;
        for parent in &commit.parents {
            if selected.contains(parent)
                || retained.contains(parent)
                || parent.as_bytes().iter().all(|byte| *byte == 0)
                || scope
                    .object("git-extra", parent.as_bytes())
                    .map_err(io::Error::other)?
                    .is_none()
            {
                continue;
            }
            let object = git
                .try_find_object(gix::ObjectId::from_bytes_or_panic(parent.as_bytes()))
                .map_err(|err| invalid(err.to_string()))?;
            if object.is_some() {
                // A retained snapshot needs both its commit and its complete tree.
                // Check before importing this pack, so incidental objects cannot
                // acquire restoration rights merely by appearing in its cache.
                backend
                    .validate_snapshots_cancellable(&BTreeSet::from([parent.clone()]), || {
                        cancel.check_backend()
                    })?;
                retained.insert(parent.clone());
            }
        }
    }
    Ok(retained)
}

fn install_history(
    backend: &crate::git_backend::GitBackend,
    commits: &[(CommitId, crate::backend::Commit)],
    retained: &BTreeSet<CommitId>,
    defer: bool,
    cancel: Cancellation<'_>,
) -> Result<()> {
    let mut state = backend.history_state()?.clone();
    if state.graph.is_none() {
        let mut missing = BTreeMap::new();
        for id in backend.shallow_boundary_ids()? {
            let parents: BTreeSet<_> = backend
                .raw_parent_ids(&id)?
                .iter()
                .map(|id| id.hex())
                .collect();
            if !parents.is_empty() {
                missing.insert(id.hex(), parents);
            }
        }
        state.graph = Some(crate::shallow::HistoryGraph {
            version: 2,
            native: missing.keys().cloned().collect(),
            generation: 0,
            missing,
        });
    }
    let graph = state.graph.as_mut().unwrap();
    let previous = graph.missing.clone();
    let selected: BTreeSet<_> = commits.iter().map(|(id, _)| id.hex()).collect();
    for (id, commit) in commits {
        cancel.check()?;
        let mut missing = BTreeSet::new();
        for parent in &commit.parents {
            if parent.as_bytes().iter().all(|byte| *byte == 0) {
                continue;
            }
            let parent_hex = parent.hex();
            if !selected.contains(&parent_hex)
                && (!retained.contains(parent)
                    || previous
                        .get(&id.hex())
                        .is_some_and(|parents| parents.contains(&parent_hex)))
            {
                missing.insert(parent_hex);
            }
        }
        if missing.is_empty() {
            graph.missing.remove(&id.hex());
        } else {
            graph.missing.insert(id.hex(), missing);
        }
    }
    // Only explicitly validated snapshots can restore previously missing edges.
    for parents in graph.missing.values_mut() {
        parents.retain(|parent| !selected.contains(parent));
    }
    graph.missing.retain(|_, parents| !parents.is_empty());
    graph.native.retain(|id| graph.missing.contains_key(id));
    if graph.missing != previous {
        graph.generation = graph
            .generation
            .checked_add(1)
            .ok_or_else(|| invalid("Module history generation overflow"))?;
    }
    if !defer {
        state.write_git_boundaries(backend.git_repo_path())?;
    }
    backend.save_history_state(&state)?;
    Ok(())
}
