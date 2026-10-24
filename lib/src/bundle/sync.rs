// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Negotiation and incremental bundles for a fixed source revision selection.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;

use futures::TryStreamExt as _;
use itertools::Itertools as _;
use serde::Deserialize;
use serde::Serialize;

use super::BundleCommit;
use super::Manifest;
use super::Payload;
use super::PayloadSource;
use super::Result;
use super::SYNC_MAGIC;
use super::TreeSnapshot;
use super::invalid;
use super::parse_oid;
use super::payload_pointers;
use super::read_bundle_commit;
use super::tree_objects;
use super::write_bundle;
use crate::backend::CommitId;
use crate::commit::Commit;
use crate::git::GitSubprocessOptions;
use crate::git::get_git_backend;
use crate::lfs;
use crate::object_id::ObjectId as _;
use crate::repo::Repo;
use crate::revset::RevsetExpression;
use crate::rewrite::merge_commit_trees;

/// LFS content required by the selected history, independently of local cache state.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LfsObject {
    /// SHA-256 of the content.
    pub oid: String,
    /// Unencoded content size.
    pub size: u64,
}

impl LfsObject {
    fn pointer(&self) -> Result<lfs::Pointer> {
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

/// Commit and content identities offered by the sender.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    /// Git object hash algorithm.
    pub object_format: String,
    /// Selected commit IDs, excluding the virtual root.
    pub commits: Vec<String>,
    /// Unique LFS payloads from snapshots and merge baselines.
    pub lfs: Vec<LfsObject>,
}

/// Offered identities that the receiver needs.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Missing {
    /// Commit IDs not visible in the receiving repository.
    pub commits: Vec<String>,
    /// LFS object IDs not cached by the receiver.
    pub lfs: Vec<String>,
}

impl Missing {
    /// Returns whether no bundle needs to be transmitted.
    pub fn is_empty(&self) -> bool {
        self.commits.is_empty() && self.lfs.is_empty()
    }
}

/// Determines the missing subset without snapshotting or modifying the repository.
pub async fn missing(repo: &dyn Repo, inventory: &Inventory) -> Result<Missing> {
    let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
    if inventory.object_format != backend.git_repo().object_hash().to_string() {
        return Err(invalid(
            "Sync repositories use different object hash algorithms",
        ));
    }
    let visible: BTreeSet<_> = RevsetExpression::visible_heads()
        .ancestors()
        .evaluate(repo)
        .map_err(|err| invalid(err.to_string()))?
        .stream()
        .try_collect()
        .await
        .map_err(|err| invalid(err.to_string()))?;
    let mut commits = Vec::new();
    let mut seen = BTreeSet::new();
    for hex in &inventory.commits {
        parse_oid(hex, repo.store().commit_id_length())?;
        if !seen.insert(hex) {
            return Err(invalid("Duplicate sync commit"));
        }
        let id = CommitId::try_from_hex(hex).expect("validated sync ID");
        if visible.contains(&id) {
            repo.store().get_commit_async(&id).await?;
        } else {
            commits.push(hex.clone());
        }
    }
    let cache = lfs::Cache::from_backend(backend)?;
    let mut lfs = Vec::new();
    let mut seen = BTreeSet::new();
    for object in &inventory.lfs {
        if !seen.insert(&object.oid) {
            return Err(invalid("Duplicate sync LFS object"));
        }
        if cache.open(&object.pointer()?)?.is_none() {
            lfs.push(object.oid.clone());
        }
    }
    Ok(Missing { commits, lfs })
}

/// An immutable source selection used throughout one negotiation and transfer.
pub struct SyncPlan {
    manifest: Manifest,
    pointers: BTreeMap<String, PayloadSource>,
}

impl SyncPlan {
    /// Captures parents-first commit metadata and LFS attribute decisions.
    pub async fn prepare(
        repo: &dyn Repo,
        commits: &[Commit],
        workspace_root: &Path,
    ) -> Result<Self> {
        let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
        let mut records = Vec::new();
        for commit in commits {
            let parent_tree = merge_commit_trees(repo, &commit.parents().await?).await?;
            records.push(BundleCommit {
                id: commit.id().hex(),
                parents: commit.parent_ids().iter().map(|id| id.hex()).collect(),
                change_id: commit.change_id().hex(),
                tree: TreeSnapshot::from_tree(&commit.tree()),
                parent_tree: TreeSnapshot::from_tree(&parent_tree),
            });
        }
        let selected: BTreeSet<_> = records.iter().map(|c| &c.id).collect();
        let prerequisites = records
            .iter()
            .flat_map(|c| &c.parents)
            .filter(|id| !selected.contains(id))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let manifest = Manifest {
            object_format: backend.git_repo().object_hash().to_string(),
            parent: None,
            prerequisites,
            lfs_sources: Vec::new(),
            commits: records,
            payloads: Vec::new(),
        };
        manifest.validate(repo.store().commit_id_length(), 2)?;
        let pointers = payload_pointers(repo.store(), workspace_root, &manifest).await?;
        Ok(Self { manifest, pointers })
    }

    /// Returns the identities needed by the receiver to negotiate one bundle.
    pub fn inventory(&self) -> Inventory {
        Inventory {
            object_format: self.manifest.object_format.clone(),
            commits: self.manifest.commits.iter().map(|c| c.id.clone()).collect(),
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

    /// Writes exactly one V2 bundle for a verified subset of the offer.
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
        let wanted: BTreeSet<_> = missing.commits.iter().collect();
        let wanted_lfs: BTreeSet<_> = missing.lfs.iter().collect();
        let offered: BTreeSet<_> = self.manifest.commits.iter().map(|c| &c.id).collect();
        if wanted.len() != missing.commits.len()
            || wanted_lfs.len() != missing.lfs.len()
            || !wanted.is_subset(&offered)
            || wanted_lfs
                .iter()
                .any(|oid| !self.pointers.contains_key(*oid))
        {
            return Err(invalid(
                "Receiver requested identities outside the sync offer",
            ));
        }
        let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
        let git = backend.git_repo();
        let hash_len = repo.store().commit_id_length();
        let mut manifest = self.manifest.clone();
        manifest.commits.retain(|c| wanted.contains(&c.id));
        manifest.prerequisites = manifest
            .commits
            .iter()
            .flat_map(|c| &c.parents)
            .filter(|id| !wanted.contains(id))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let mut roots = Vec::new();
        for record in &manifest.commits {
            let id = CommitId::try_from_hex(&record.id).expect("validated sync ID");
            let raw = read_bundle_commit(&git, &id)?;
            if raw.parents.iter().map(|id| id.hex()).collect_vec() != record.parents {
                return Err(invalid(
                    "Cannot sync commits whose parents cross a shallow boundary",
                ));
            }
            let object = git
                .find_object(parse_oid(&record.id, hash_len)?)
                .map_err(|err| invalid(err.to_string()))?;
            roots.push(
                object
                    .try_to_commit_ref()
                    .map_err(|err| invalid(err.to_string()))?
                    .tree(),
            );
        }
        for snapshot in manifest.trees() {
            for id in &snapshot.trees {
                roots.push(parse_oid(id, hash_len)?);
            }
        }
        let mut objects = tree_objects(&git, roots)?;
        let mut pointers = BTreeMap::new();
        let cache = lfs::Cache::from_backend(backend)?;
        for oid in wanted_lfs {
            let source = &self.pointers[oid];
            if cache.open(&source.pointer)?.is_none() {
                return Err(invalid(format!(
                    "Missing LFS payload {oid}; fetch it before syncing"
                )));
            }
            manifest.payloads.push(Payload {
                oid: oid.clone(),
                size: source.pointer.size,
                pointers: source
                    .blobs
                    .iter()
                    .filter(|id| {
                        objects.contains(&parse_oid(id, hash_len).expect("source blob ID"))
                    })
                    .take(1)
                    .cloned()
                    .collect(),
            });
            pointers.insert(
                oid.clone(),
                PayloadSource {
                    pointer: source.pointer.clone(),
                    blobs: source.blobs.clone(),
                },
            );
        }
        // Existing commits can prove an LFS pointer without retransmitting their trees.
        for record in self
            .manifest
            .commits
            .iter()
            .rev()
            .filter(|c| !wanted.contains(&c.id))
        {
            if manifest.payloads.iter().all(|p| !p.pointers.is_empty()) {
                break;
            }
            let roots = record
                .tree
                .trees
                .iter()
                .map(|id| parse_oid(id, hash_len))
                .collect::<Result<Vec<_>>>()?;
            let known = tree_objects(&git, roots)?;
            let mut used = false;
            for payload in manifest
                .payloads
                .iter_mut()
                .filter(|p| p.pointers.is_empty())
            {
                if let Some(id) = self.pointers[&payload.oid]
                    .blobs
                    .iter()
                    .find(|id| known.contains(&parse_oid(id, hash_len).expect("source blob ID")))
                {
                    payload.pointers.push(id.clone());
                    used = true;
                }
            }
            if used {
                manifest.lfs_sources.push(record.id.clone());
            }
        }
        manifest.validate(hash_len, 2)?;
        for record in &manifest.commits {
            objects.insert(parse_oid(&record.id, hash_len)?);
        }
        write_bundle(
            backend, &manifest, objects, &pointers, output, options, SYNC_MAGIC,
        )
    }
}
