// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Object negotiation for an exact, immutable selection of source snapshots.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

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
use super::tree_objects_cancellable;
use super::write_bundle;
use crate::backend::CommitId;
use crate::commit::Commit;
use crate::git::GitSubprocessOptions;
use crate::git::get_git_backend;
use crate::git_backend::read_bundle_commit;
use crate::lfs;
use crate::object_id::ObjectId as _;
use crate::patch;
use crate::repo::Repo;
use crate::revset::RevsetExpression;

/// A cooperative cancellation flag set when the SSH peer disconnects.
#[derive(Clone, Copy, Default)]
pub struct Cancellation<'a>(Option<&'a AtomicBool>);

impl<'a> Cancellation<'a> {
    /// Observes the flag for the lifetime of the synchronization.
    pub fn new(flag: &'a AtomicBool) -> Self {
        Self(Some(flag))
    }

    /// Stops at a point where the work can still be safely abandoned.
    pub fn check(self) -> io::Result<()> {
        if self.0.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "SSH synchronization cancelled because the peer disconnected",
            ));
        }

        Ok(())
    }

    pub(super) fn check_backend(self) -> crate::backend::BackendResult<()> {
        self.check()
            .map_err(|err| crate::backend::BackendError::Other(err.into()))
    }

    pub(super) fn flag_or(self, fallback: &'a AtomicBool) -> &'a AtomicBool {
        self.0.unwrap_or(fallback)
    }

    pub(super) fn copy(
        self,
        mut input: impl io::Read,
        output: &mut impl io::Write,
    ) -> io::Result<u64> {
        if self.0.is_some() {
            io::copy(&mut self.reader(input), output)
        } else {
            io::copy(&mut input, output)
        }
    }

    pub(super) fn reader(self, input: impl io::Read) -> impl io::Read {
        CancellableReader {
            input,
            cancel: self,
        }
    }
}

struct CancellableReader<'a, R> {
    input: R,
    cancel: Cancellation<'a>,
}

impl<R: io::Read> io::Read for CancellableReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.cancel.check()?;
        let len = buffer.len().min(64 * 1024);
        self.input.read(&mut buffer[..len])
    }
}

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
    /// SHA-256 of the original patch baseline.
    pub patch: String,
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
    /// Selected commits missing locally or lacking a verifiable original patch.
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
    missing_in_workspace_cancellable(repo, inventory, workspace, Cancellation::default()).await
}

/// Determines missing data, stopping if the sync peer disconnects.
pub async fn missing_in_workspace_cancellable(
    repo: &dyn Repo,
    inventory: &Inventory,
    workspace: &Path,
    cancel: Cancellation<'_>,
) -> Result<Missing> {
    cancel.check()?;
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
    let progress = repo.store().progress().start(
        "Comparing sync inventories",
        "entries",
        Some((inventory.objects.len() + inventory.commits.len() + inventory.lfs.len()) as u64),
    );
    for hex in &inventory.objects {
        cancel.check()?;
        let oid = parse_oid(hex, repo.store().commit_id_length())?;
        if !objects.insert(hex) {
            return Err(invalid("Duplicate sync object"));
        }
        if !snapshot::verified_object(&git, oid)? {
            result.objects.push(hex.clone());
        }
        progress.advance(1);
    }
    let absent: BTreeSet<_> = result.objects.iter().collect();
    let mut seen = BTreeSet::new();
    for record in &inventory.commits {
        cancel.check()?;
        let hex = &record.id;
        parse_oid(&record.metadata, 32)?;
        parse_oid(&record.patch, 32)?;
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
                patch: None,
            };
            if super::modules::commit_fingerprint(&snapshot)? != record.metadata {
                return Err(invalid(
                    "Existing commit metadata differs from the sync offer",
                ));
            }
            if !super::modules::has_offered_patch(backend, &commit, &record.patch).await? {
                result.commits.push(hex.clone());
            }
        }
        progress.advance(1);
    }
    if !seen.is_subset(&objects) {
        return Err(invalid("Sync inventory omits selected commit objects"));
    }
    let cache = lfs::Cache::from_backend(backend)?;
    let mut seen = BTreeSet::new();
    for object in &inventory.lfs {
        cancel.check()?;
        if !seen.insert(&object.oid) {
            return Err(invalid("Duplicate sync LFS object"));
        }
        if cache
            .open_cancellable(&object.pointer()?, || cancel.check())?
            .is_none()
        {
            result.lfs.push(object.oid.clone());
        }
        progress.advance(1);
    }
    drop(progress);
    result.modules = super::modules::missing(repo, &inventory.modules, workspace, cancel).await?;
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
        Self::prepare_cancellable(repo, commits, workspace_root, Cancellation::default()).await
    }

    /// Captures the source selection, stopping if the sync peer disconnects.
    pub async fn prepare_cancellable(
        repo: &dyn Repo,
        commits: &[Commit],
        workspace_root: &Path,
        cancel: Cancellation<'_>,
    ) -> Result<Self> {
        cancel.check()?;
        let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
        let git = backend.git_repo();
        let mut records = Vec::new();
        let mut roots = Vec::new();
        let progress = repo.store().progress().start(
            "Preparing sync inventory",
            "commits",
            Some(commits.len() as u64),
        );
        for commit in commits {
            cancel.check()?;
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
            let baseline = if commit.parent_ids().len() > 1
                && !repo
                    .index()
                    .has_id(commit.id())
                    .await
                    .map_err(|err| invalid(err.to_string()))?
            {
                patch::capture_from_store(commit).await?
            } else {
                patch::capture(commit, repo.index()).await?
            };
            roots.extend(
                baseline
                    .roots()
                    .map(|id| parse_oid(id, repo.store().commit_id_length()))
                    .collect::<Result<Vec<_>>>()?,
            );
            records.push(SnapshotCommit {
                id: commit.id().hex(),
                parents: raw.parents.iter().map(|id| id.hex()).collect(),
                change_id: commit.change_id().hex(),
                tree,
                patch: Some(baseline),
            });
            progress.advance(1);
        }
        drop(progress);
        let manifest = Manifest {
            object_format: git.object_hash().to_string(),
            commits: records,
            payloads: Vec::new(),
            modules: Vec::new(),
        };
        manifest.validate(repo.store().commit_id_length())?;
        let _progress = repo.store().progress().stage("Scanning sync objects");
        let mut objects = tree_objects_cancellable(&git, roots, cancel)?;
        for record in &manifest.commits {
            cancel.check()?;
            objects.insert(parse_oid(&record.id, repo.store().commit_id_length())?);
        }
        let pointers = payload_pointers_from_trees(
            repo.store(),
            workspace_root,
            manifest
                .commits
                .iter()
                .flat_map(|c| [&c.tree, &c.patch.as_ref().unwrap().tree]),
            true,
            cancel,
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
            cancel,
        )
        .await?;
        let module_inventory = modules.inventory(cancel)?;
        let commit_inventory = manifest
            .commits
            .iter()
            .map(|record| {
                cancel.check()?;
                Ok(ModuleCommit {
                    id: record.id.clone(),
                    metadata: super::modules::commit_fingerprint(record)?,
                    patch: super::modules::patch_fingerprint(record.baseline()?)?,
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
        self.retain_available_lfs_cancellable(repo, Cancellation::default())
    }

    /// Filters unavailable payloads, stopping if the sync peer disconnects.
    pub fn retain_available_lfs_cancellable(
        &mut self,
        repo: &dyn Repo,
        cancel: Cancellation<'_>,
    ) -> Result<()> {
        let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
        let cache = lfs::Cache::from_backend(backend)?;
        let mut unavailable = Vec::new();
        for (oid, source) in &self.pointers {
            cancel.check()?;
            if cache
                .open_cancellable(&source.pointer, || cancel.check())?
                .is_none()
            {
                unavailable.push(oid.clone());
            }
        }
        for oid in unavailable {
            self.pointers.remove(&oid);
        }
        self.modules.retain_available_lfs(cancel)?;
        self.module_inventory = self.modules.inventory(cancel)?;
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

    /// Creates one V4 pack containing only the negotiated missing objects and LFS.
    pub fn pack(
        &self,
        repo: &dyn Repo,
        missing: &Missing,
        output: &Path,
        options: GitSubprocessOptions,
    ) -> Result<()> {
        self.pack_cancellable(repo, missing, output, options, Cancellation::default())
    }

    /// Writes the negotiated pack, stopping if the sync peer disconnects.
    pub fn pack_cancellable(
        &self,
        repo: &dyn Repo,
        missing: &Missing,
        output: &Path,
        options: GitSubprocessOptions,
        cancel: Cancellation<'_>,
    ) -> Result<()> {
        cancel.check()?;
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
            cancel.check()?;
            let source = &self.pointers[oid];
            if cache
                .open_cancellable(&source.pointer, || cancel.check())?
                .is_none()
            {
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
        let modules = self.modules.pack_missing(&missing.modules, cancel)?;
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
            cancel,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;

    use super::Cancellation;

    #[test]
    fn disconnect_stops_copy_after_the_current_chunk() {
        let disconnected = AtomicBool::new(false);
        let cancel = Cancellation::new(&disconnected);
        let input = io::Cursor::new(vec![42; 128 * 1024]);
        let mut output = Vec::new();

        struct DisconnectAfterWrite<'a> {
            output: &'a mut Vec<u8>,
            disconnected: &'a AtomicBool,
        }

        impl io::Write for DisconnectAfterWrite<'_> {
            fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
                self.output.extend_from_slice(chunk);
                self.disconnected.store(true, Ordering::Relaxed);
                Ok(chunk.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut writer = DisconnectAfterWrite {
            output: &mut output,
            disconnected: &disconnected,
        };
        let error = cancel.copy(input, &mut writer).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::ConnectionAborted);
        assert!(!output.is_empty());
        assert!(output.len() <= 64 * 1024);
    }
}
