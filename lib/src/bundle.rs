// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Offline transfer of commit graphs, replay baselines, and LFS payloads.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use itertools::Itertools as _;
use serde::Deserialize;
use serde::Serialize;
use tempfile::NamedTempFile;
use tempfile::TempDir;

use self::sync::Cancellation;
use crate::backend;
use crate::backend::ChangeId;
use crate::backend::CommitId;
use crate::backend::TreeId;
use crate::backend::TreeValue;
use crate::commit::Commit;
use crate::conflict_labels::ConflictLabels;
use crate::git::GitSubprocessOptions;
use crate::git::get_git_backend;
use crate::git_backend::read_bundle_commit;
use crate::lfs;
use crate::merge::Merge;
use crate::merged_tree::MergedTree;
use crate::object_id::ObjectId as _;
use crate::repo::MutableRepo;
use crate::repo::Repo;
use crate::rewrite::merge_commit_trees;
use crate::store::Store;

mod modules;
pub mod snapshot;
pub mod sync;

const MAGIC: &[u8; 8] = b"KKBNDL\0\x01";
const SYNC_MAGIC: &[u8; 8] = b"KKBNDL\0\x02";
const MAX_MANIFEST_SIZE: u64 = 64 * 1024 * 1024;

/// An invalid bundle, unavailable dependency, or failed transfer.
#[derive(Debug, thiserror::Error)]
pub enum BundleError {
    /// Invalid input or inconsistent repository state.
    #[error("{0}")]
    Invalid(String),
    /// Local file I/O failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The manifest is invalid.
    #[error("Invalid bundle manifest: {0}")]
    Manifest(#[from] serde_json::Error),
    /// Repository object access failed.
    #[error(transparent)]
    Backend(#[from] backend::BackendError),
}

type Result<T> = std::result::Result<T, BundleError>;

fn invalid(message: impl Into<String>) -> BundleError {
    BundleError::Invalid(message.into())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct TreeSnapshot {
    trees: Vec<String>,
    labels: Vec<String>,
}

impl TreeSnapshot {
    fn from_tree(tree: &MergedTree) -> Self {
        Self {
            trees: tree.tree_ids().iter().map(|id| id.hex()).collect(),
            labels: tree.labels().as_slice().to_vec(),
        }
    }

    fn load(&self, store: &Arc<Store>) -> Result<MergedTree> {
        self.validate(store.commit_id_length())?;
        Ok(MergedTree::new(
            store.clone(),
            Merge::from_vec(
                self.trees
                    .iter()
                    .map(|id| TreeId::try_from_hex(id).expect("validated bundle ID"))
                    .collect_vec(),
            ),
            ConflictLabels::from_vec(self.labels.clone()),
        ))
    }

    fn validate(&self, hash_len: usize) -> Result<()> {
        if self.trees.is_empty() || self.trees.len().is_multiple_of(2) {
            return Err(invalid("Invalid bundle tree merge"));
        }
        if !self.labels.is_empty()
            && (self.trees.len() == 1 || self.labels.len() != self.trees.len())
        {
            return Err(invalid("Invalid bundle conflict labels"));
        }
        for id in &self.trees {
            parse_oid(id, hash_len)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BundleCommit {
    id: String,
    parents: Vec<String>,
    change_id: String,
    tree: TreeSnapshot,
    parent_tree: TreeSnapshot,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Payload {
    oid: String,
    size: u64,
    pointers: Vec<String>,
}

struct PayloadSource {
    pointer: lfs::Pointer,
    blobs: BTreeSet<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    object_format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parent: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    prerequisites: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    lfs_sources: Vec<String>,
    commits: Vec<BundleCommit>,
    payloads: Vec<Payload>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    modules: Vec<modules::Manifest>,
}

impl Manifest {
    fn validate(&self, hash_len: usize, version: u8) -> Result<Vec<CommitId>> {
        if version == 1 {
            if self.parent.is_none()
                || !self.prerequisites.is_empty()
                || !self.lfs_sources.is_empty()
            {
                return Err(invalid("Invalid V1 bundle dependencies"));
            }
        } else if self.parent.is_some() {
            return Err(invalid("Invalid V2 bundle dependencies"));
        }
        let mut external = BTreeSet::new();
        for id in self.parent.iter().chain(&self.prerequisites) {
            parse_oid(id, hash_len)?;
            if !external.insert(id) {
                return Err(invalid("Duplicate bundle dependency"));
            }
        }
        let mut lfs_sources = BTreeSet::new();
        for id in &self.lfs_sources {
            parse_oid(id, hash_len)?;
            if !lfs_sources.insert(id) {
                return Err(invalid("Duplicate bundle LFS source"));
            }
        }
        let root = "0".repeat(hash_len * 2);
        let mut seen = BTreeSet::new();
        let mut heads = BTreeSet::new();
        for commit in &self.commits {
            parse_oid(&commit.id, hash_len)?;
            if commit.id == root || external.contains(&commit.id) || seen.contains(&commit.id) {
                return Err(invalid(
                    "Bundle contains a duplicate, root, or boundary commit",
                ));
            }
            if commit.parents.is_empty() {
                return Err(invalid("Bundle commit has no parent"));
            }
            let mut parents = BTreeSet::new();
            for parent in &commit.parents {
                if !parents.insert(parent) {
                    return Err(invalid("Bundle commit has duplicate parents"));
                }
                if !external.contains(parent) && !seen.contains(parent) {
                    return Err(invalid(
                        "Bundle commits must be in topological order with declared dependencies",
                    ));
                }
                heads.remove(parent);
            }
            if ChangeId::try_from_hex(&commit.change_id).is_none_or(|id| id.as_bytes().len() != 16)
            {
                return Err(invalid("Invalid bundle change ID"));
            }
            commit.tree.validate(hash_len)?;
            commit.parent_tree.validate(hash_len)?;
            seen.insert(commit.id.clone());
            heads.insert(commit.id.clone());
        }
        if seen.is_empty() && (version == 1 || self.payloads.is_empty()) {
            return Err(invalid("Cannot bundle an empty commit set"));
        }
        let mut payloads = BTreeSet::new();
        for payload in &self.payloads {
            parse_oid(&payload.oid, 32)?;
            if !payloads.insert(&payload.oid) {
                return Err(invalid("Bundle contains duplicate LFS payloads"));
            }
            if payload.pointers.is_empty() {
                return Err(invalid("Bundle LFS payload has no source pointers"));
            }
            let mut pointers = BTreeSet::new();
            for id in &payload.pointers {
                parse_oid(id, hash_len)?;
                if !pointers.insert(id) {
                    return Err(invalid("Bundle contains duplicate LFS pointer references"));
                }
            }
        }
        Ok(heads
            .iter()
            .map(|id| CommitId::try_from_hex(id).expect("validated bundle ID"))
            .collect())
    }

    fn trees(&self) -> impl Iterator<Item = &TreeSnapshot> {
        self.commits.iter().flat_map(|c| [&c.tree, &c.parent_tree])
    }
}

fn parse_oid(hex: &str, hash_len: usize) -> Result<gix::ObjectId> {
    if hex.len() != hash_len * 2
        || !hex
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
    {
        return Err(invalid(format!("Invalid bundle object ID: {hex}")));
    }
    gix::ObjectId::from_hex(hex.as_bytes()).map_err(|err| invalid(err.to_string()))
}

fn temporary_directory() -> io::Result<TempDir> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("kk-bundle-");
    builder.tempdir()
}

fn write_pack(
    backend: &crate::git_backend::GitBackend,
    objects: &BTreeSet<gix::ObjectId>,
    path: &Path,
    cancel: Cancellation<'_>,
) -> Result<()> {
    use gix::error::ErrorExt as _;
    use gix_pack::data::output;

    let count = u32::try_from(objects.len()).map_err(|_| invalid("Too many pack objects"))?;
    let git = backend.git_repo();
    let entries = objects.iter().copied().map(|id| {
        cancel.check().map_err(|err| err.raise_erased())?;
        let object = git.find_object(id).map_err(|err| err.raise_erased())?;
        let count = output::Count {
            id,
            entry_pack_location: output::count::PackLocation::NotLookedUp,
        };
        let entry = output::Entry::from_data(
            &count,
            &gix::objs::Data {
                kind: object.kind,
                data: &object.data,
                object_hash: git.object_hash(),
            },
            output::entry::iter_from_counts::Options::default().compression,
        )?;
        Ok(vec![entry])
    });
    let mut file = File::create(path)?;
    for result in output::bytes::FromEntriesIter::new(
        entries,
        &mut file,
        count,
        gix_pack::data::Version::V2,
        git.object_hash(),
    ) {
        result.map_err(|err| invalid(format!("Pack objects: {err}")))?;
    }
    cancel.check()?;
    file.sync_all()?;
    Ok(())
}

fn initialize_pack_repository(path: &Path, hash: gix::hash::Kind) -> Result<()> {
    gix::ThreadSafeRepository::init_opts(
        path,
        gix::create::Kind::Bare,
        gix::create::Options {
            object_hash: Some(hash),
            ..Default::default()
        },
        gix::open::Options::isolated(),
    )
    .map_err(|err| invalid(format!("Initialize pack repository: {err}")))?;
    Ok(())
}

fn import_pack(
    path: &Path,
    repository: &Path,
    hash: gix::hash::Kind,
    cancel: Cancellation<'_>,
) -> Result<Option<PathBuf>> {
    cancel.check()?;
    let directory = repository.join("objects/pack");
    fs::create_dir_all(&directory)?;
    let outcome = gix_pack::Bundle::write_to_directory(
        &mut io::BufReader::new(File::open(path)?),
        Some(&directory),
        &mut gix::progress::Discard,
        cancel.flag_or(&std::sync::atomic::AtomicBool::new(false)),
        None::<gix::Repository>,
        hash,
        Default::default(),
    )
    .map_err(|err| invalid(format!("Import pack: {err:?}")))?;
    if let Some(keep) = outcome.keep_path {
        fs::remove_file(keep)?;
    }
    cancel.check()?;
    Ok(outcome.index_path)
}

fn verify_pack_objects(
    index_path: Option<&Path>,
    hash: gix::hash::Kind,
    allowed: &BTreeSet<gix::ObjectId>,
    requested: Option<&[String]>,
    cancel: Cancellation<'_>,
) -> Result<()> {
    let Some(index_path) = index_path else {
        if requested.is_some_and(|ids| !ids.is_empty()) {
            return Err(invalid("Missing requested pack objects"));
        }
        return Ok(());
    };
    let index =
        gix_pack::index::File::at(index_path, hash).map_err(|err| invalid(err.to_string()))?;
    if let Some(ids) = requested {
        if ids.len() != index.num_objects() as usize {
            return Err(invalid(
                "Pack object count differs from the negotiated request",
            ));
        }
        for id in ids {
            cancel.check()?;
            if index.lookup(parse_oid(id, hash.len_in_bytes())?).is_none() {
                return Err(invalid("Pack omits a negotiated object"));
            }
        }
    }
    for position in 0..index.num_objects() {
        cancel.check()?;
        if !allowed.contains(&index.oid_at_index(position).to_owned()) {
            return Err(invalid(
                "Pack contains an object outside the selected snapshots",
            ));
        }
    }
    Ok(())
}

fn hash_bytes(reader: &mut impl io::Read, count: u64) -> io::Result<gix::ObjectId> {
    let mut hash = gix::hash::hasher(gix::hash::Kind::Sha256);
    let mut remaining = count;
    let mut buffer = [0; 65536];
    while remaining > 0 {
        let limit = remaining.min(buffer.len() as u64) as usize;
        let read = reader.read(&mut buffer[..limit])?;
        if read == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
        }
        hash.update(&buffer[..read]);
        remaining -= read as u64;
    }
    hash.try_finalize().map_err(io::Error::other)
}

fn read_u64(reader: &mut impl io::Read) -> io::Result<u64> {
    let mut bytes = [0; 8];
    reader.read_exact(&mut bytes)?;
    Ok(u64::from_le_bytes(bytes))
}

fn copy_exact(
    reader: &mut impl io::Read,
    writer: &mut impl io::Write,
    size: u64,
    cancel: Cancellation<'_>,
) -> io::Result<()> {
    if cancel.copy(reader.take(size), writer)? != size {
        return Err(io::Error::from(io::ErrorKind::UnexpectedEof));
    }
    Ok(())
}

struct ChecksumWriter<W> {
    inner: W,
    hash: gix::hash::Hasher,
}

impl<W> ChecksumWriter<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hash: gix::hash::hasher(gix::hash::Kind::Sha256),
        }
    }

    fn finish(self) -> io::Result<gix::ObjectId> {
        self.hash.try_finalize().map_err(io::Error::other)
    }
}

impl<W: io::Write> io::Write for ChecksumWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(bytes)?;
        self.hash.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Collects complete tree/blob closures without following gitlinks or commit parents.
pub(crate) fn tree_objects(
    git_repo: &gix::Repository,
    roots: impl IntoIterator<Item = gix::ObjectId>,
) -> Result<BTreeSet<gix::ObjectId>> {
    jj_git_backend::git_backend::tree_objects(git_repo, roots)
        .map_err(|err| invalid(err.to_string()))
}

fn tree_objects_cancellable(
    git_repo: &gix::Repository,
    roots: impl IntoIterator<Item = gix::ObjectId>,
    cancel: Cancellation<'_>,
) -> Result<BTreeSet<gix::ObjectId>> {
    cancel.check()?;
    jj_git_backend::git_backend::tree_objects_with_progress(git_repo, roots, &mut |_| {
        cancel.check_backend()
    })
    .map_err(Into::into)
}

async fn payload_pointers(
    store: &Arc<Store>,
    workspace_root: &Path,
    manifest: &Manifest,
) -> Result<BTreeMap<String, PayloadSource>> {
    payload_pointers_from_trees(
        store,
        workspace_root,
        manifest.trees(),
        false,
        Cancellation::default(),
    )
    .await
}

async fn payload_pointers_from_trees<'a>(
    store: &Arc<Store>,
    workspace_root: &Path,
    snapshots: impl IntoIterator<Item = &'a TreeSnapshot>,
    optional: bool,
    cancel: Cancellation<'_>,
) -> Result<BTreeMap<String, PayloadSource>> {
    let mut seen = BTreeSet::new();
    let mut pointers = BTreeMap::new();
    let mut ambiguous_sizes = BTreeSet::new();
    // Inspect every resolved term, including conflict bases, with its own attributes.
    for snapshot in snapshots {
        for id in &snapshot.trees {
            cancel.check()?;
            if !seen.insert(id) {
                continue;
            }
            let tree = MergedTree::resolved(
                store.clone(),
                TreeId::try_from_hex(id).expect("validated bundle ID"),
            );
            let entries =
                match lfs::list_files_cancellable(store, workspace_root, &tree, || cancel.check())
                    .await
                {
                    Ok(entries) => entries,
                    Err(err) if optional && err.kind() == io::ErrorKind::InvalidData => continue,
                    Err(err) => return Err(err.into()),
                };
            for entry in entries {
                cancel.check()?;
                if !entry.pointer.can_materialize() {
                    if optional {
                        continue;
                    }
                    return Err(invalid("Bundle cannot carry LFS extension payloads"));
                }
                let key = entry.pointer.oid.to_string();
                let source = pointers
                    .entry(key.clone())
                    .or_insert_with(|| PayloadSource {
                        pointer: entry.pointer.clone(),
                        blobs: BTreeSet::new(),
                    });
                if source.pointer.size != entry.pointer.size {
                    if optional {
                        ambiguous_sizes.insert(key);
                        continue;
                    }
                    return Err(invalid(format!("Inconsistent LFS size for {key}")));
                }
                let value = tree.path_value(&entry.path).await?;
                let Some(TreeValue::File { id, .. }) = value.as_normal() else {
                    return Err(invalid("LFS pointer is not a resolved file"));
                };
                source.blobs.insert(id.hex());
            }
        }
    }
    for key in ambiguous_sizes {
        pointers.remove(&key);
    }
    Ok(pointers)
}

/// Exports a nonempty, parents-first commit set with exactly one external parent.
///
/// The file is published only after all objects and local LFS payloads have been
/// verified. Existing output files are never overwritten.
pub async fn pack(
    repo: &dyn Repo,
    commits: &[Commit],
    workspace_root: &Path,
    output: &Path,
    options: GitSubprocessOptions,
) -> Result<()> {
    if output.try_exists()? {
        return Err(invalid(format!(
            "Bundle output already exists: {}",
            output.display()
        )));
    }
    let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
    let git_repo = backend.git_repo();
    let selected: BTreeSet<_> = commits.iter().map(|c| c.id()).collect();
    let external: BTreeSet<_> = commits
        .iter()
        .flat_map(|c| c.parent_ids())
        .filter(|id| !selected.contains(id))
        .collect();
    let [parent] = external.into_iter().collect_vec()[..] else {
        return Err(invalid(
            "Bundle selection must have exactly one external parent",
        ));
    };
    let mut manifest = Manifest {
        object_format: git_repo.object_hash().to_string(),
        parent: Some(parent.hex()),
        prerequisites: Vec::new(),
        lfs_sources: Vec::new(),
        commits: Vec::new(),
        payloads: Vec::new(),
        modules: Vec::new(),
    };
    let mut roots = BTreeSet::new();
    for commit in commits {
        let raw = read_bundle_commit(&git_repo, commit.id())?;
        if raw.parents != commit.parent_ids() {
            return Err(invalid(
                "Cannot pack commits whose parents cross a shallow boundary",
            ));
        }
        let parents = commit.parents().await?;
        let parent_tree = merge_commit_trees(repo, &parents).await?;
        let record = BundleCommit {
            id: commit.id().hex(),
            parents: commit.parent_ids().iter().map(|id| id.hex()).collect(),
            change_id: commit.change_id().hex(),
            tree: TreeSnapshot::from_tree(&commit.tree()),
            parent_tree: TreeSnapshot::from_tree(&parent_tree),
        };
        // Include the raw Git wrapper tree as well as legacy side-table conflict trees.
        roots.extend(
            raw.root_tree
                .iter()
                .map(|id| gix::ObjectId::from_bytes_or_panic(id.as_bytes())),
        );
        manifest.commits.push(record);
    }
    manifest.validate(repo.store().commit_id_length(), 1)?;
    for snapshot in manifest.trees() {
        for id in &snapshot.trees {
            roots.insert(parse_oid(id, repo.store().commit_id_length())?);
        }
    }
    // The raw tree for a conflicted commit also contains its GC-protection wrapper.
    for commit in commits {
        let object = git_repo
            .find_object(parse_oid(
                &commit.id().hex(),
                repo.store().commit_id_length(),
            )?)
            .map_err(|err| invalid(err.to_string()))?;
        roots.insert(
            object
                .try_to_commit_ref()
                .map_err(|err| invalid(err.to_string()))?
                .tree(),
        );
    }
    let mut objects = tree_objects(&git_repo, roots)?;
    objects.extend(
        commits
            .iter()
            .map(|c| gix::ObjectId::from_bytes_or_panic(c.id().as_bytes())),
    );
    let pointers = payload_pointers(repo.store(), workspace_root, &manifest).await?;
    let cache = lfs::Cache::from_backend(backend)?;
    for (oid, source) in &pointers {
        let pointer = &source.pointer;
        if cache.open(pointer)?.is_none() {
            return Err(invalid(format!(
                "Missing LFS payload {oid}; fetch it before packing"
            )));
        }
        manifest.payloads.push(Payload {
            oid: oid.clone(),
            size: pointer.size,
            pointers: source.blobs.iter().cloned().collect(),
        });
    }
    write_bundle(
        backend,
        &manifest,
        objects,
        &pointers,
        output,
        options,
        MAGIC,
        None,
        Cancellation::default(),
    )
}

#[expect(clippy::too_many_arguments)]
fn write_bundle(
    backend: &crate::git_backend::GitBackend,
    manifest: &impl Serialize,
    objects: BTreeSet<gix::ObjectId>,
    pointers: &BTreeMap<String, PayloadSource>,
    output: &Path,
    _options: GitSubprocessOptions,
    magic: &[u8; 8],
    modules: Option<&modules::Exports>,
    cancel: Cancellation<'_>,
) -> Result<()> {
    cancel.check()?;
    let cache = lfs::Cache::from_backend(backend)?;
    let manifest_bytes = serde_json::to_vec(manifest)?;
    if manifest_bytes.len() as u64 > MAX_MANIFEST_SIZE {
        return Err(invalid("Bundle manifest exceeds the supported size"));
    }
    let temporary = temporary_directory()?;
    let pack_path = temporary.path().join("objects.pack");
    write_pack(backend, &objects, &pack_path, cancel)?;

    let output_parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut result = NamedTempFile::new_in(output_parent)?;
    let mut writer = ChecksumWriter::new(&mut result);
    writer.write_all(magic)?;
    writer.write_all(&(manifest_bytes.len() as u64).to_le_bytes())?;
    writer.write_all(&manifest_bytes)?;
    let mut packed = File::open(&pack_path)?;
    writer.write_all(&packed.metadata()?.len().to_le_bytes())?;
    cancel.copy(&mut packed, &mut writer)?;
    if let Some(modules) = modules {
        modules.write_packs(&mut writer, cancel)?;
    }
    for source in pointers.values() {
        let pointer = &source.pointer;
        let mut payload = cache
            .open_cancellable(pointer, || cancel.check())?
            .ok_or_else(|| invalid("LFS payload disappeared during packing"))?;
        copy_exact(&mut payload, &mut writer, pointer.size, cancel)?;
    }
    if let Some(modules) = modules {
        modules.write_payloads(&mut writer, cancel)?;
    }
    cancel.check()?;
    let hash = writer.finish()?;
    result.write_all(hash.as_bytes())?;
    result.as_file().sync_all()?;
    result.persist_noclobber(output).map_err(|err| err.error)?;
    Ok(())
}

fn install_payloads(
    backend: &crate::git_backend::GitBackend,
    pointers: &[lfs::Pointer],
    directory: &Path,
    cancel: Cancellation<'_>,
) -> Result<()> {
    let cache = lfs::Cache::from_backend(backend)?;
    for pointer in pointers {
        cancel.check()?;
        if cache
            .open_cancellable(pointer, || cancel.check())?
            .is_some()
        {
            continue;
        }
        let path = cache.object_path(pointer);
        let parent = path
            .parent()
            .ok_or_else(|| invalid("Invalid LFS cache path"))?;
        fs::create_dir_all(parent)?;
        let mut cached = NamedTempFile::new_in(parent)?;
        cancel.copy(
            File::open(directory.join(pointer.oid.to_string()))?,
            &mut cached,
        )?;
        cached.as_file().sync_all()?;
        match cached.persist_noclobber(&path) {
            Ok(_) => {}
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                cache.open_cancellable(pointer, || cancel.check())?;
            }
            Err(err) => return Err(err.error.into()),
        }
    }
    Ok(())
}

/// Imported heads and the commits that contain conflicts.
pub struct ApplyResult {
    /// Number of selected commits, including already present commits.
    pub commits: usize,
    /// Number of LFS payloads carried by the bundle.
    pub payloads: usize,
    /// Resulting graph heads, in stable source-ID order.
    pub heads: Vec<Commit>,
    /// Resulting conflicted commits.
    pub conflicts: Vec<CommitId>,
}

/// Restores original commits or replays their graph onto a single new parent.
///
/// The caller must hold the maintenance lock and publish the transaction only on
/// success. No remote, bookmark, checkout, or global rewrite mapping is created.
pub async fn apply(
    repo: &mut MutableRepo,
    input: &Path,
    onto: Option<&Commit>,
    options: GitSubprocessOptions,
) -> Result<ApplyResult> {
    apply_inner(repo, input, onto, options, None).await
}

/// Imports a bundle with the receiving workspace's module source resolution.
pub async fn apply_in_workspace(
    repo: &mut MutableRepo,
    input: &Path,
    onto: Option<&Commit>,
    options: GitSubprocessOptions,
    workspace: &Path,
) -> Result<ApplyResult> {
    apply_inner(repo, input, onto, options, Some(workspace)).await
}

async fn apply_inner(
    repo: &mut MutableRepo,
    input: &Path,
    onto: Option<&Commit>,
    _options: GitSubprocessOptions,
    workspace: Option<&Path>,
) -> Result<ApplyResult> {
    let store = repo.store().clone();
    let backend = get_git_backend(&store).map_err(|err| invalid(err.to_string()))?;
    let hash_len = store.commit_id_length();
    let mut file = File::open(input)?;
    let length = file.metadata()?.len();
    if length < 8 + 8 + 8 + 32 {
        return Err(invalid("Truncated bundle"));
    }
    let hash = hash_bytes(&mut file, length - 32)?;
    let mut expected = [0; 32];
    file.read_exact(&mut expected)?;
    if hash.as_bytes() != expected {
        return Err(invalid("Bundle checksum mismatch"));
    }
    file.rewind()?;
    let mut magic = [0; 8];
    file.read_exact(&mut magic)?;
    let version = match &magic {
        MAGIC => 1,
        SYNC_MAGIC => 2,
        _ => return Err(invalid("Unsupported bundle format or version")),
    };
    let manifest_size = read_u64(&mut file)?;
    if manifest_size > MAX_MANIFEST_SIZE || manifest_size > length - 56 {
        return Err(invalid("Invalid bundle manifest length"));
    }
    let mut bytes = vec![0; manifest_size as usize];
    file.read_exact(&mut bytes)?;
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    if manifest.object_format != backend.git_repo().object_hash().to_string() {
        return Err(invalid(
            "Bundle and repository object hash algorithms differ",
        ));
    }
    let head_ids = manifest.validate(hash_len, version)?;
    modules::validate(&manifest.modules, hash_len)?;
    if !manifest.modules.is_empty()
        && (workspace.is_none() || repo.base_repo().loader().owner_metadata().is_none())
    {
        return Err(invalid(
            "Module bundles require an owner-managed receiving workspace",
        ));
    }
    if version == 2 && onto.is_some() {
        return Err(invalid("Sync bundles cannot be replayed with --onto"));
    }
    let parent_id = manifest
        .parent
        .as_ref()
        .map(|id| CommitId::try_from_hex(id).expect("validated bundle ID"));
    let destination = if let Some(commit) = onto {
        Some(commit.clone())
    } else if let Some(parent_id) = &parent_id {
        if !repo
            .index()
            .has_id(parent_id)
            .await
            .map_err(|err| invalid(err.to_string()))?
        {
            return Err(invalid(format!(
                "Original parent {} is missing; specify --onto to replay elsewhere",
                parent_id.hex()
            )));
        }
        Some(store.get_commit_async(parent_id).await?)
    } else {
        None
    };
    let restore = version == 2 || destination.as_ref().map(Commit::id) == parent_id.as_ref();
    for id in manifest.prerequisites.iter().chain(&manifest.lfs_sources) {
        let id = CommitId::try_from_hex(id).expect("validated bundle ID");
        if !repo
            .index()
            .has_id(&id)
            .await
            .map_err(|err| invalid(err.to_string()))?
        {
            return Err(invalid(format!("Missing bundle dependency {}", id.hex())));
        }
        store.get_commit_async(&id).await?;
    }
    if restore
        && let Some(boundaries) = backend
            .git_repo()
            .shallow_commits()
            .map_err(|err| invalid(err.to_string()))?
        && manifest.commits.iter().any(|c| {
            boundaries.iter().any(|id| {
                id.as_bytes()
                    == CommitId::try_from_hex(&c.id)
                        .expect("validated bundle ID")
                        .as_bytes()
            })
        })
    {
        return Err(invalid("Bundle cannot replace existing shallow boundaries"));
    }
    let pack_size = read_u64(&mut file)?;
    let payload_size = manifest
        .payloads
        .iter()
        .chain(modules::payloads(&manifest.modules))
        .try_fold(0u64, |total, p| total.checked_add(p.size))
        .ok_or_else(|| invalid("Invalid LFS payload lengths"))?;
    let remaining = length - 32 - file.stream_position()?;
    if pack_size
        .checked_add(payload_size)
        .and_then(|size| size.checked_add(modules::section_size(&manifest.modules).ok()?))
        != Some(remaining)
    {
        return Err(invalid("Bundle section lengths do not match the file"));
    }
    let temporary = temporary_directory()?;
    let pack_path = temporary.path().join("objects.pack");
    copy_exact(
        &mut file,
        &mut File::create(&pack_path)?,
        pack_size,
        Cancellation::default(),
    )?;
    modules::read_packs(
        &manifest.modules,
        &mut file,
        temporary.path(),
        Cancellation::default(),
    )?;
    for payload in manifest
        .payloads
        .iter()
        .chain(modules::payloads(&manifest.modules))
    {
        let mut staged = File::create(temporary.path().join(&payload.oid))?;
        copy_exact(
            &mut file,
            &mut staged,
            payload.size,
            Cancellation::default(),
        )?;
        let mut staged = File::open(temporary.path().join(&payload.oid))?;
        if hash_bytes(&mut staged, payload.size)? != parse_oid(&payload.oid, 32)? {
            return Err(invalid(format!(
                "LFS payload checksum mismatch: {}",
                payload.oid
            )));
        }
    }
    let staging = temporary.path().join("git");
    initialize_pack_repository(&staging, backend.git_repo().object_hash())?;
    let pack_index = import_pack(
        &pack_path,
        &staging,
        backend.git_repo().object_hash(),
        Cancellation::default(),
    )?;
    let staged_repo = gix::open(&staging).map_err(|err| invalid(err.to_string()))?;
    let mut commits = Vec::new();
    let mut roots = BTreeSet::new();
    for record in &manifest.commits {
        let id = CommitId::try_from_hex(&record.id).expect("validated bundle ID");
        let mut commit = read_bundle_commit(&staged_repo, &id)?;
        if commit.parents.iter().map(|id| id.hex()).collect_vec() != record.parents {
            return Err(invalid(
                "Bundle manifest parents differ from commit objects",
            ));
        }
        let object = staged_repo
            .find_object(parse_oid(&record.id, hash_len)?)
            .map_err(|err| invalid(err.to_string()))?;
        let raw = object
            .try_to_commit_ref()
            .map_err(|err| invalid(err.to_string()))?;
        roots.insert(raw.tree());
        let tree = record.tree.load(&store)?;
        if commit.root_tree != *tree.tree_ids()
            && (!commit.root_tree.is_resolved() || tree.tree_ids().is_resolved())
        {
            return Err(invalid("Bundle tree metadata differs from commit objects"));
        }
        let change_id = ChangeId::try_from_hex(&record.change_id).expect("validated bundle ID");
        if crate::git_backend::extract_change_id_from_commit(&raw).is_some_and(|id| id != change_id)
        {
            return Err(invalid("Bundle change ID differs from commit header"));
        }
        commit.change_id = change_id;
        commit.root_tree = tree.tree_ids().clone();
        if commit.conflict_labels != *tree.labels().as_merge() {
            return Err(invalid("Bundle conflict labels differ from commit objects"));
        }
        commits.push((id, commit));
    }
    for snapshot in manifest.trees() {
        for id in &snapshot.trees {
            roots.insert(parse_oid(id, hash_len)?);
        }
    }
    let mut objects = tree_objects(&staged_repo, roots)?;
    let mut allowed = objects.clone();
    allowed.extend(
        commits
            .iter()
            .map(|(id, _)| gix::ObjectId::from_bytes_or_panic(id.as_bytes())),
    );
    verify_pack_objects(
        pack_index.as_deref(),
        backend.git_repo().object_hash(),
        &allowed,
        None,
        Cancellation::default(),
    )?;
    if version == 1 {
        let mut source_trees = BTreeMap::new();
        if let Some(id) = &parent_id
            && repo
                .index()
                .has_id(id)
                .await
                .map_err(|err| invalid(err.to_string()))?
        {
            let parent = store.get_commit_async(id).await?;
            source_trees.insert(id.hex(), TreeSnapshot::from_tree(&parent.tree()));
        }
        for record in &manifest.commits {
            if let [parent] = record.parents.as_slice() {
                // When the external parent is absent, every use must still agree
                // on the one external baseline recorded for this bundle.
                let base = source_trees
                    .entry(parent.clone())
                    .or_insert_with(|| record.parent_tree.clone());
                if *base != record.parent_tree {
                    return Err(invalid(
                        "Bundle replay baseline differs from its source parent",
                    ));
                }
            } else {
                let mut parents = Vec::new();
                for hex in &record.parents {
                    let id = CommitId::try_from_hex(hex).expect("validated parent");
                    if !repo
                        .index()
                        .has_id(&id)
                        .await
                        .map_err(|err| invalid(err.to_string()))?
                    {
                        break;
                    }
                    parents.push(store.get_commit_async(&id).await?);
                }
                if parents.len() == record.parents.len() {
                    match merge_commit_trees(repo, &parents).await {
                        Ok(tree) if TreeSnapshot::from_tree(&tree) != record.parent_tree => {
                            return Err(invalid(
                                "Bundle replay baseline differs from its source parents",
                            ));
                        }
                        Ok(_) | Err(backend::BackendError::MissingParentHistory { .. }) => {}
                        Err(err) => return Err(err.into()),
                    }
                }
            }
            source_trees.insert(record.id.clone(), record.tree.clone());
        }
    }
    let git_repo = backend.git_repo();
    let mut known_roots = Vec::new();
    for id in &manifest.lfs_sources {
        let commit = store
            .get_commit_async(&CommitId::try_from_hex(id).expect("validated bundle ID"))
            .await?;
        known_roots.extend(
            commit
                .tree_ids()
                .iter()
                .map(|id| gix::ObjectId::from_bytes_or_panic(id.as_bytes())),
        );
    }
    let known_objects = tree_objects(&git_repo, known_roots)?;
    objects.extend(&known_objects);
    let mut pointers = Vec::new();
    // Attribute decisions belong to the sender; the receiver may have different
    // global/info attributes. Verify their declared source blobs, not local rules.
    for payload in &manifest.payloads {
        let mut pointer = None;
        for id in &payload.pointers {
            let oid = parse_oid(id, hash_len)?;
            if !objects.contains(&oid) {
                return Err(invalid("LFS pointer is not referenced by bundle snapshots"));
            }
            let pointer_repo = if known_objects.contains(&oid) {
                &git_repo
            } else {
                &staged_repo
            };
            let object = pointer_repo
                .find_object(oid)
                .map_err(|err| invalid(err.to_string()))?;
            let parsed = lfs::Pointer::parse(&object.data)
                .filter(|p| object.kind == gix::objs::Kind::Blob && p.can_materialize())
                .ok_or_else(|| invalid("Invalid bundle LFS pointer"))?;
            if parsed.oid != parse_oid(&payload.oid, 32)? || parsed.size != payload.size {
                return Err(invalid(
                    "Bundle LFS payload differs from its source pointers",
                ));
            }
            pointer = Some(parsed);
        }
        pointers.push(pointer.expect("validated nonempty pointer list"));
    }

    // Only content-addressed objects/caches are installed before the transaction.
    // Failed or interrupted imports therefore cannot expose a partial commit graph.
    import_pack(
        &pack_path,
        backend.git_repo_path(),
        backend.git_repo().object_hash(),
        Cancellation::default(),
    )?;
    install_payloads(
        backend,
        &pointers,
        temporary.path(),
        Cancellation::default(),
    )?;
    if let Some(workspace) = workspace {
        modules::install(
            repo,
            &manifest.modules,
            temporary.path(),
            workspace,
            &staged_repo,
            manifest.trees(),
        )?;
    }
    let mut mapped = BTreeMap::new();
    let mut conflicts = Vec::new();
    if restore {
        if !commits.is_empty() {
            backend.import_bundle_metadata(&commits)?;
        }
        for (id, _) in &commits {
            let commit = store.get_commit_async(id).await?;
            if commit.has_conflict() {
                conflicts.push(id.clone());
            }
            mapped.insert(id.clone(), commit);
        }
    } else {
        for ((id, original), record) in commits.iter().zip(&manifest.commits) {
            let mut parents = Vec::new();
            for parent in &original.parents {
                parents.push(if Some(parent) == parent_id.as_ref() {
                    destination.as_ref().expect("replay destination").clone()
                } else {
                    mapped
                        .get(parent)
                        .cloned()
                        .ok_or_else(|| invalid("Missing replay parent"))?
                });
            }
            let old_tree = record.tree.load(&store)?;
            let old_base = record.parent_tree.load(&store)?;
            let new_base = merge_commit_trees(repo, &parents).await?;
            let tree = if old_base.tree_ids() == new_base.tree_ids() {
                old_tree
            } else {
                MergedTree::merge(Merge::from_vec(vec![
                    (new_base, "bundle destination".to_owned()),
                    (old_base, format!("parents of {}", record.id)),
                    (old_tree, record.id.clone()),
                ]))
                .await?
            };
            let commit = repo
                .new_commit(parents.iter().map(|c| c.id().clone()).collect(), tree)
                .set_change_id(original.change_id.clone())
                .set_author(original.author.clone())
                .set_description(original.description.clone())
                .write()
                .await?;
            if commit.has_conflict() {
                conflicts.push(commit.id().clone());
            }
            mapped.insert(id.clone(), commit);
        }
    }
    let heads: Vec<_> = head_ids.iter().map(|id| mapped[id].clone()).collect();
    repo.add_heads(&heads).await?;
    Ok(ApplyResult {
        commits: commits.len(),
        payloads: manifest.payloads.len() + modules::payloads(&manifest.modules).count(),
        heads,
        conflicts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct ShortWriter {
        bytes: Vec<u8>,
        fail: bool,
    }

    impl io::Write for ShortWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.fail {
                return Err(io::Error::other("write failed"));
            }
            let written = bytes.len().min(2);
            self.bytes.extend_from_slice(&bytes[..written]);
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail {
                return Err(io::Error::other("flush failed"));
            }
            Ok(())
        }
    }

    #[test]
    fn checksum_writer_handles_short_writes_and_errors() -> io::Result<()> {
        let mut writer = ChecksumWriter::new(ShortWriter::default());
        writer.write_all(b"hello")?;
        writer.flush()?;
        assert_eq!(writer.inner.bytes, b"hello");
        writer.inner.fail = true;
        assert!(writer.write_all(b"not written").is_err());
        assert!(writer.flush().is_err());
        assert_eq!(
            writer.finish()?.to_string(),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
        Ok(())
    }

    #[test]
    fn tree_objects_preserves_type_checks_after_deduplication() -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let git = gix::init_bare(directory.path())?;
        let blob = git.write_blob(b"shared contents")?.detach();
        let entry = |name: &str, kind: gix::object::tree::EntryKind| gix::objs::tree::Entry {
            mode: kind.into(),
            filename: name.into(),
            oid: blob,
        };
        let tree = git
            .write_object(gix::objs::Tree {
                entries: vec![
                    entry("a", gix::object::tree::EntryKind::Blob),
                    entry("b", gix::object::tree::EntryKind::Blob),
                ],
            })?
            .detach();
        assert_eq!(
            tree_objects(&git, [tree, tree])?,
            BTreeSet::from([tree, blob])
        );

        let invalid_tree = git
            .write_object(gix::objs::Tree {
                entries: vec![
                    entry("a", gix::object::tree::EntryKind::Tree),
                    entry("b", gix::object::tree::EntryKind::Blob),
                ],
            })?
            .detach();
        // The stack visits b first, so a must still be rejected after the blob is known.
        let error = tree_objects(&git, [invalid_tree]).unwrap_err();
        assert!(error.to_string().contains("Unexpected object type"));
        Ok(())
    }
}
