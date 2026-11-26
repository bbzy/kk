// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Object negotiation for an exact, immutable selection of source snapshots.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;

use serde::Deserialize;
use serde::Serialize;

use super::Payload;
use super::PayloadSource;
use super::Result;
use super::TreeSnapshot;
use super::invalid;
use super::parse_oid;
use super::payload_pointers_from_trees;
use super::snapshot;
use super::snapshot::Manifest;
use super::snapshot::SnapshotCommit;
use super::tree_objects;
use super::write_bundle;
use crate::backend::CommitId;
use crate::commit::Commit;
use crate::git::GitSubprocessOptions;
use crate::git::get_git_backend;
use crate::git_backend::read_bundle_commit;
use crate::lfs;
use crate::object_id::ObjectId as _;
use crate::repo::Repo;
use crate::revset::RevsetExpression;

/// LFS content referenced by the selected snapshots, without ancestor baselines.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LfsObject {
    /// SHA-256 of the content.
    pub oid: String,
    /// Unencoded content size.
    pub size: u64,
}

impl LfsObject {
    pub(super) fn pointer(&self) -> Result<lfs::Pointer> {
        parse_oid(&self.oid, 32)?;
        lfs::Pointer::parse(
            format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
                self.oid, self.size
            )
            .as_bytes(),
        )
        .ok_or_else(|| invalid("Invalid sync LFS pointer"))
    }
}

/// Immutable module identity, including metadata omitted by native Git headers.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleCommit {
    /// Native commit identity in the module store.
    pub id: String,
    /// SHA-256 of the canonical snapshot metadata.
    pub metadata: String,
}

/// A logical placement and its canonical native snapshot inventory.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleInventory {
    /// Earlier logical parent binding, or the main repository.
    pub parent: Option<usize>,
    /// Declaration identity within its parent.
    pub name: String,
    /// Path relative to the logical parent directory.
    pub path: String,
    /// Literal declaration URL, resolved by the receiving workspace.
    pub url: String,
    /// Earlier canonical source when this binding shares native data.
    pub data_source: Option<usize>,
    /// Selected snapshots; aliases carry no data lists.
    pub commits: Vec<ModuleCommit>,
    /// Native commit, tree, and blob closure without following gitlinks.
    pub objects: Vec<String>,
    /// Available contents referenced by the selected LFS pointers.
    pub lfs: Vec<LfsObject>,
}

/// Missing data for one canonical source, unioned across its receiving stores.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ModuleMissing {
    /// Selected commits with missing or different immutable metadata.
    pub commits: Vec<String>,
    /// Native objects absent from at least one receiving store.
    pub objects: Vec<String>,
    /// LFS contents absent from at least one receiving cache.
    pub lfs: Vec<String>,
}

impl ModuleMissing {
    /// Whether this canonical source needs no transfer.
    pub fn is_empty(&self) -> bool {
        self.commits.is_empty() && self.objects.is_empty() && self.lfs.is_empty()
    }
}

/// Identities offered by the sender. Transport sends the lists in bounded chunks.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    /// Git object hash algorithm.
    pub object_format: String,
    /// Selected commits and immutable metadata, including already visible commits.
    pub commits: Vec<ModuleCommit>,
    /// Commit/tree/blob closure, without following commit parents or gitlinks.
    pub objects: Vec<String>,
    /// Unique LFS payloads required by the selected snapshots.
    pub lfs: Vec<LfsObject>,
    /// Logical module bindings and their canonical inventories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modules: Vec<ModuleInventory>,
}

/// Missing graph entries and immutable content are negotiated independently.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Missing {
    /// Selected commit IDs not visible in the receiving repository.
    pub commits: Vec<String>,
    /// Object IDs not already available at the receiver.
    pub objects: Vec<String>,
    /// LFS object IDs not cached by the receiver.
    pub lfs: Vec<String>,
    /// Missing data indexed by the offered module bindings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modules: Vec<ModuleMissing>,
}

impl Missing {
    /// Requested commit, native object, and LFS counts, including canonical modules.
    pub fn counts(&self) -> (usize, usize, usize) {
        self.modules.iter().fold(
            (self.commits.len(), self.objects.len(), self.lfs.len()),
            |(commits, objects, lfs), module| {
                (
                    commits + module.commits.len(),
                    objects + module.objects.len(),
                    lfs + module.lfs.len(),
                )
            },
        )
    }

    /// Whether importing a bundle can be skipped.
    pub fn is_empty(&self) -> bool {
        self.commits.is_empty()
            && self.objects.is_empty()
            && self.lfs.is_empty()
            && self.modules.iter().all(ModuleMissing::is_empty)
    }
}

/// Determines missing identities without snapshots or repository mutations.
pub async fn missing(repo: &dyn Repo, inventory: &Inventory) -> Result<Missing> {
    if !inventory.modules.is_empty() {
        return Err(invalid("Module sync requires the receiving workspace path"));
    }
    missing_in_workspace(repo, inventory, Path::new("")).await
}

/// Determines missing data using the receiver's logical module locations.
pub async fn missing_in_workspace(
    repo: &dyn Repo,
    inventory: &Inventory,
    workspace: &Path,
) -> Result<Missing> {
    let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
    let git = backend.git_repo();
    if inventory.object_format != git.object_hash().to_string() {
        return Err(invalid(
            "Sync repositories use different object hash algorithms",
        ));
    }
    let visible = RevsetExpression::visible_heads()
        .ancestors()
        .evaluate(repo)
        .map_err(|err| invalid(err.to_string()))?;
    let contains = visible.containing_fn();
    let mut result = Missing::default();
    let mut objects = BTreeSet::new();
    for hex in &inventory.objects {
        let oid = parse_oid(hex, repo.store().commit_id_length())?;
        if !objects.insert(hex) {
            return Err(invalid("Duplicate sync object"));
        }
        if !snapshot::verified_object(&git, oid)? {
            result.objects.push(hex.clone());
        }
    }
    let absent: BTreeSet<_> = result.objects.iter().collect();
    let mut seen = BTreeSet::new();
    for record in &inventory.commits {
        let hex = &record.id;
        parse_oid(&record.metadata, 32)?;
        let oid = parse_oid(hex, repo.store().commit_id_length())?;
        if oid.is_null() || !seen.insert(hex) {
            return Err(invalid("Invalid or duplicate sync commit"));
        }
        let id = CommitId::from_bytes(oid.as_bytes());
        if !contains(&id)
            .await
            .map_err(|err| invalid(err.to_string()))?
        {
            result.commits.push(hex.clone());
        } else if !absent.contains(hex) {
            let commit = repo.store().get_commit_async(&id).await?;
            let raw = read_bundle_commit(&git, &id)?;
            let snapshot = SnapshotCommit {
                id: hex.clone(),
                parents: raw.parents.iter().map(|id| id.hex()).collect(),
                change_id: commit.change_id().hex(),
                tree: TreeSnapshot::from_tree(&commit.tree()),
            };
            if super::modules::commit_fingerprint(&snapshot)? != record.metadata {
                return Err(invalid(
                    "Existing commit metadata differs from the sync offer",
                ));
            }
        }
    }
    if !seen.is_subset(&objects) {
        return Err(invalid("Sync inventory omits selected commit objects"));
    }
    let cache = lfs::Cache::from_backend(backend)?;
    let mut seen = BTreeSet::new();
    for object in &inventory.lfs {
        if !seen.insert(&object.oid) {
            return Err(invalid("Duplicate sync LFS object"));
        }
        if cache.open(&object.pointer()?)?.is_none() {
            result.lfs.push(object.oid.clone());
        }
    }
    result.modules = super::modules::missing(repo, &inventory.modules, workspace).await?;
    Ok(result)
}

/// Captures source objects and attribute decisions once, before negotiation.
pub struct SyncPlan {
    manifest: Manifest,
    objects: BTreeSet<gix::ObjectId>,
    pointers: BTreeMap<String, PayloadSource>,
    modules: super::modules::Exports,
    module_inventory: Vec<ModuleInventory>,
    commit_inventory: Vec<ModuleCommit>,
}

impl SyncPlan {
    /// Captures the selected commits with their shallow boundaries and cached module pins.
    pub async fn prepare(
        repo: &dyn Repo,
        commits: &[Commit],
        workspace_root: &Path,
    ) -> Result<Self> {
        let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
        let git = backend.git_repo();
        let mut records = Vec::new();
        let mut roots = Vec::new();
        for commit in commits {
            // Read raw parents: the source backend hides them at shallow boundaries.
            let raw = read_bundle_commit(&git, commit.id())?;
            let object = git
                .find_object(parse_oid(
                    &commit.id().hex(),
                    repo.store().commit_id_length(),
                )?)
                .map_err(|err| invalid(err.to_string()))?;
            roots.push(
                object
                    .try_to_commit_ref()
                    .map_err(|err| invalid(err.to_string()))?
                    .tree(),
            );
            let tree = TreeSnapshot::from_tree(&commit.tree());
            roots.extend(
                tree.trees
                    .iter()
                    .map(|id| parse_oid(id, repo.store().commit_id_length()))
                    .collect::<Result<Vec<_>>>()?,
            );
            records.push(SnapshotCommit {
                id: commit.id().hex(),
                parents: raw.parents.iter().map(|id| id.hex()).collect(),
                change_id: commit.change_id().hex(),
                tree,
            });
        }
        let manifest = Manifest {
            object_format: git.object_hash().to_string(),
            commits: records,
            payloads: Vec::new(),
            modules: Vec::new(),
        };
        manifest.validate(repo.store().commit_id_length())?;
        let mut objects = tree_objects(&git, roots)?;
        for record in &manifest.commits {
            objects.insert(parse_oid(&record.id, repo.store().commit_id_length())?);
        }
        let pointers = payload_pointers_from_trees(
            repo.store(),
            workspace_root,
            manifest.commits.iter().map(|c| &c.tree),
            true,
        )
        .await?;
        let modules = super::modules::Exports::prepare(
            repo,
            &manifest
                .commits
                .iter()
                .map(|record| record.tree.clone())
                .collect::<Vec<_>>(),
            workspace_root,
        )
        .await?;
        let module_inventory = modules.inventory()?;
        let commit_inventory = manifest
            .commits
            .iter()
            .map(|record| {
                Ok(ModuleCommit {
                    id: record.id.clone(),
                    metadata: super::modules::commit_fingerprint(record)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            manifest,
            objects,
            pointers,
            modules,
            module_inventory,
            commit_inventory,
        })
    }

    /// Offers a current snapshot, including cached module pins and LFS contents.
    pub async fn prepare_current(
        repo: &dyn Repo,
        commit: &Commit,
        workspace_root: &Path,
    ) -> Result<Self> {
        let mut plan = Self::prepare(repo, std::slice::from_ref(commit), workspace_root).await?;
        plan.retain_available_lfs(repo)?;
        Ok(plan)
    }

    /// Offers only locally available LFS contents, leaving other pointers intact.
    /// Corrupt or unreadable cache entries still fail synchronization.
    pub fn retain_available_lfs(&mut self, repo: &dyn Repo) -> Result<()> {
        let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
        let cache = lfs::Cache::from_backend(backend)?;
        let mut unavailable = Vec::new();
        for (oid, source) in &self.pointers {
            if cache.open(&source.pointer)?.is_none() {
                unavailable.push(oid.clone());
            }
        }
        for oid in unavailable {
            self.pointers.remove(&oid);
        }
        self.modules.retain_available_lfs()?;
        self.module_inventory = self.modules.inventory()?;
        Ok(())
    }

    /// Offers exact commit IDs plus the deduplicated snapshot object closure.
    pub fn inventory(&self) -> Inventory {
        Inventory {
            object_format: self.manifest.object_format.clone(),
            commits: self.commit_inventory.clone(),
            objects: self.objects.iter().map(ToString::to_string).collect(),
            lfs: self
                .pointers
                .iter()
                .map(|(oid, source)| LfsObject {
                    oid: oid.clone(),
                    size: source.pointer.size,
                })
                .collect(),
            modules: self.module_inventory.clone(),
        }
    }

    /// Creates one V3 pack containing only the negotiated missing objects and LFS.
    pub fn pack(
        &self,
        repo: &dyn Repo,
        missing: &Missing,
        output: &Path,
        options: GitSubprocessOptions,
    ) -> Result<()> {
        if output.try_exists()? {
            return Err(invalid("Sync bundle output already exists"));
        }
        let commits: BTreeSet<_> = missing.commits.iter().collect();
        let offered: BTreeSet<_> = self.manifest.commits.iter().map(|c| &c.id).collect();
        let objects = missing
            .objects
            .iter()
            .map(|id| parse_oid(id, repo.store().commit_id_length()))
            .collect::<Result<BTreeSet<_>>>()?;
        let lfs: BTreeSet<_> = missing.lfs.iter().collect();
        if commits.len() != missing.commits.len()
            || !commits.is_subset(&offered)
            || objects.len() != missing.objects.len()
            || !objects.is_subset(&self.objects)
            || lfs.len() != missing.lfs.len()
            || lfs.iter().any(|oid| !self.pointers.contains_key(*oid))
        {
            return Err(invalid(
                "Receiver requested identities outside the sync offer",
            ));
        }
        let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
        let cache = lfs::Cache::from_backend(backend)?;
        let mut manifest = self.manifest.clone();
        let mut pointers = BTreeMap::new();
        for oid in lfs {
            let source = &self.pointers[oid];
            if cache.open(&source.pointer)?.is_none() {
                return Err(invalid(format!(
                    "Missing LFS payload {oid}; fetch it before syncing"
                )));
            }
            manifest.payloads.push(Payload {
                oid: oid.clone(),
                size: source.pointer.size,
                pointers: source.blobs.iter().cloned().collect(),
            });
            pointers.insert(
                oid.clone(),
                PayloadSource {
                    pointer: source.pointer.clone(),
                    blobs: source.blobs.clone(),
                },
            );
        }
        let modules = self.modules.pack_missing(&missing.modules)?;
        manifest.modules = modules
            .as_ref()
            .map(|modules| modules.manifests.clone())
            .unwrap_or_default();
        write_bundle(
            backend,
            &manifest,
            objects,
            &pointers,
            output,
            options,
            snapshot::MAGIC,
            modules.as_ref(),
        )
    }
}
