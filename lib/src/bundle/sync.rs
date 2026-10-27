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

/// Identities offered by the sender. Transport sends the lists in bounded chunks.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    /// Git object hash algorithm.
    pub object_format: String,
    /// Exact selected commits, including already visible ones.
    pub commits: Vec<String>,
    /// Commit/tree/blob closure, without following commit parents or gitlinks.
    pub objects: Vec<String>,
    /// Unique LFS payloads required by the selected snapshots.
    pub lfs: Vec<LfsObject>,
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
}

impl Missing {
    /// Whether importing a bundle can be skipped.
    pub fn is_empty(&self) -> bool {
        self.commits.is_empty() && self.objects.is_empty() && self.lfs.is_empty()
    }
}

/// Determines missing identities without snapshots or repository mutations.
pub async fn missing(repo: &dyn Repo, inventory: &Inventory) -> Result<Missing> {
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
    let mut seen = BTreeSet::new();
    for hex in &inventory.commits {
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
        }
    }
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
    Ok(result)
}

/// Captures source objects and attribute decisions once, before negotiation.
pub struct SyncPlan {
    manifest: Manifest,
    objects: BTreeSet<gix::ObjectId>,
    pointers: BTreeMap<String, PayloadSource>,
}

impl SyncPlan {
    /// Captures exactly these commits, including shallow source boundaries.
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
        )
        .await?;
        Ok(Self {
            manifest,
            objects,
            pointers,
        })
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
        Ok(())
    }

    /// Offers exact commit IDs plus the deduplicated snapshot object closure.
    pub fn inventory(&self) -> Inventory {
        Inventory {
            object_format: self.manifest.object_format.clone(),
            commits: self.manifest.commits.iter().map(|c| c.id.clone()).collect(),
            objects: self.objects.iter().map(ToString::to_string).collect(),
            lfs: self
                .pointers
                .iter()
                .map(|(oid, source)| LfsObject {
                    oid: oid.clone(),
                    size: source.pointer.size,
                })
                .collect(),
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
        write_bundle(
            backend,
            &manifest,
            objects,
            &pointers,
            output,
            options,
            snapshot::MAGIC,
        )
    }
}
