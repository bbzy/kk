// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Exact snapshot imports with recoverable shallow-boundary and index updates.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::fs::File;
use std::io;
use std::io::Read as _;
use std::io::Seek as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use futures::TryStreamExt as _;
use itertools::Itertools as _;
use serde::Deserialize;
use serde::Serialize;
use tempfile::NamedTempFile;

use super::ApplyResult;
use super::MAX_MANIFEST_SIZE;
use super::Payload;
use super::Result;
use super::TreeSnapshot;
use super::copy_exact;
use super::hash_bytes;
use super::import_pack;
use super::initialize_pack_repository;
use super::invalid;
use super::parse_oid;
use super::read_u64;
use super::sync::Cancellation;
use super::temporary_directory;
use super::tree_objects;
use super::tree_objects_cancellable;
use crate::backend::ChangeId;
use crate::backend::CommitId;
use crate::default_index::DefaultIndexStore;
use crate::git::GitSubprocessOptions;
use crate::git::get_git_backend;
use crate::git_backend::read_bundle_commit;
use crate::lfs;
use crate::object_id::ObjectId as _;
use crate::patch;
use crate::patch::PatchBaseline;
use crate::repo::ReadonlyRepo;
use crate::repo::Repo as _;
use crate::repo::RepoLoader;
use crate::store_factories::StoreFactories;
use crate::revset::RevsetExpression;
use crate::settings::UserSettings;
use crate::shallow;
use crate::shallow::ShallowState;

pub(super) const MAGIC: &[u8; 8] = b"KKBNDL\0\x04";
/// Pending imports block ordinary commands until a bundle receiver resumes them.
pub const JOURNAL: &str = "bundle-import-journal";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SnapshotCommit {
    pub id: String,
    pub parents: Vec<String>,
    pub change_id: String,
    pub tree: TreeSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patch: Option<PatchBaseline>,
}

impl SnapshotCommit {
    pub(super) fn baseline(&self) -> Result<&PatchBaseline> {
        self.patch
            .as_ref()
            .ok_or_else(|| invalid("Snapshot is missing its original patch baseline"))
    }

    pub(super) fn patch_roots(&self, hash_len: usize) -> Result<Vec<gix::ObjectId>> {
        self.baseline()?
            .roots()
            .map(|id| parse_oid(id, hash_len))
            .collect()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Manifest {
    pub object_format: String,
    pub commits: Vec<SnapshotCommit>,
    pub payloads: Vec<Payload>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub modules: Vec<super::modules::Manifest>,
}

impl Manifest {
    pub(super) fn validate(&self, hash_len: usize) -> Result<Vec<CommitId>> {
        if self.commits.is_empty() {
            return Err(invalid("Snapshot bundle has no selected commits"));
        }
        let mut ids = BTreeSet::new();
        let mut result = Vec::new();
        for commit in &self.commits {
            let id = parse_oid(&commit.id, hash_len)?;
            if id.is_null() || !ids.insert(id) || commit.parents.is_empty() {
                return Err(invalid("Invalid or duplicate snapshot commit"));
            }
            let mut parents = BTreeSet::new();
            for parent in &commit.parents {
                let parent = parse_oid(parent, hash_len)?;
                if parent == id || !parents.insert(parent) {
                    return Err(invalid("Invalid snapshot parent"));
                }
            }
            if ChangeId::try_from_hex(&commit.change_id).is_none_or(|id| id.as_bytes().len() != 16)
            {
                return Err(invalid("Invalid snapshot change ID"));
            }
            commit.tree.validate(hash_len)?;
            let parent_count = parents.iter().filter(|parent| !parent.is_null()).count();
            commit.baseline()?.validate(hash_len, parent_count)?;
            result.push(CommitId::from_bytes(id.as_bytes()));
        }
        let mut payloads = BTreeSet::new();
        for payload in &self.payloads {
            parse_oid(&payload.oid, 32)?;
            if !payloads.insert(&payload.oid) || payload.pointers.is_empty() {
                return Err(invalid("Invalid snapshot LFS payload"));
            }
            for pointer in &payload.pointers {
                parse_oid(pointer, hash_len)?;
            }
        }
        Ok(result)
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    commits: Vec<String>,
    boundaries: Vec<String>,
    payloads: usize,
    reindex: bool,
    #[serde(default)]
    state: Option<ShallowState>,
    #[serde(default)]
    remote_ref: Option<(String, String)>,
    #[serde(default)]
    fetch_request: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    modules: Vec<super::modules::Projection>,
    #[serde(default)]
    patches: BTreeMap<String, PatchBaseline>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    patch_view_before: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct OwnerImport {
    kind: OwnerImportKind,
    version: u32,
    journal: Journal,
}

#[derive(Deserialize, Serialize)]
enum OwnerImportKind {
    #[serde(rename = "snapshot-import")]
    SnapshotImport,
}

fn save_journal(
    repo: &ReadonlyRepo,
    repo_path: &Path,
    journal: Journal,
    cancel: Cancellation<'_>,
) -> Result<()> {
    let bytes = serde_json::to_vec(&journal)?;
    if let Some(owner) = repo.loader().owner_metadata() {
        let intent = serde_json::to_vec(&OwnerImport {
            kind: OwnerImportKind::SnapshotImport,
            version: 1,
            journal,
        })?;
        let _lock = owner.lock_filesystem().map_err(io::Error::other)?;
        cancel.check()?;
        owner
            .prepare_filesystem(&intent)
            .map_err(io::Error::other)?;
        shallow::atomic_write(&repo_path.join(JOURNAL), &bytes)?;
    } else {
        cancel.check()?;
        shallow::atomic_write(&repo_path.join(JOURNAL), &bytes)?;
    }

    Ok(())
}

/// Identifies an interrupted owner import without interpreting other intents.
pub(crate) fn is_owner_import_pending(owner: &crate::metadata::MetadataSession) -> Result<bool> {
    let Some(pending) = owner.pending_preparation().map_err(io::Error::other)? else {
        return Ok(false);
    };
    let value: serde_json::Value = serde_json::from_slice(&pending.intent)?;
    Ok(value.get("kind").and_then(serde_json::Value::as_str) == Some("snapshot-import"))
}

/// Restores the owner's durable shadow metadata before rebuilding graph views.
/// The workspace loader calls this only for a new session, before ordinary reads.
pub(crate) async fn recover_owner_import(
    repo_path: &Path,
    loader: &RepoLoader,
    settings: &UserSettings,
    factories: &StoreFactories,
) -> Result<()> {
    let owner = loader
        .owner_metadata()
        .ok_or_else(|| invalid("Missing import owner"))?;
    let _lock = owner.lock_filesystem().map_err(io::Error::other)?;
    let Some(pending) = owner.pending_preparation().map_err(io::Error::other)? else {
        // A different workspace may have completed recovery while we waited.
        return Ok(());
    };
    let intent: OwnerImport = serde_json::from_slice(&pending.intent)?;
    if intent.version != 1 {
        return Err(invalid("Unsupported owner snapshot import version"));
    }
    owner
        .resume_preparation(pending.token)
        .map_err(io::Error::other)?;
    // The checkpoint precedes the file journal, so either crash boundary resumes.
    shallow::atomic_write(
        &repo_path.join(JOURNAL),
        &serde_json::to_vec(&intent.journal)?,
    )?;
    let fresh = factories.load_repo(settings, repo_path)
        .map_err(io::Error::other)?;
    recover_boundaries(repo_path, &fresh)?;
    let fresh = factories.load_repo(settings, repo_path)
        .map_err(io::Error::other)?;
    let repo = fresh.load_at_head(None).await.map_err(io::Error::other)?;
    publish(repo_path, &repo).await?;
    // Until this succeeds the durable intent remains recoverable, even if publish
    // has already removed its compatibility file journal.
    owner.commit().map_err(io::Error::other)?;
    Ok(())
}

/// Identifies V4 without importing, snapshotting, or changing repository state.
pub fn is_snapshot(input: &Path) -> io::Result<bool> {
    let mut magic = [0; 8];
    let mut file = File::open(input)?;
    Ok(file.read(&mut magic)? == magic.len() && &magic == MAGIC)
}

/// Checks an existing content-addressed object, including its hash.
pub(super) fn verified_object(repo: &gix::Repository, id: gix::ObjectId) -> Result<bool> {
    let Some(object) = repo
        .try_find_object(id)
        .map_err(|err| invalid(err.to_string()))?
    else {
        return Ok(false);
    };
    let actual = gix::objs::compute_hash(repo.object_hash(), object.kind, &object.data)
        .map_err(|err| invalid(err.to_string()))?;
    if actual != id {
        return Err(invalid(format!("Corrupt repository object {id}")));
    }
    Ok(true)
}

pub(super) fn check_patch_for_import(
    backend: &crate::git_backend::GitBackend,
    record: &SnapshotCommit,
    id: &CommitId,
) -> Result<()> {
    if let Some(saved) = patch::saved(backend, id)?
        && &saved != record.baseline()?
    {
        return Err(invalid(format!("Original patch baseline differs for {id}")));
    }
    Ok(())
}

/// Validates and installs immutable objects, then durably records graph publication.
/// The caller must hold the exclusive repository maintenance lock. No boundary,
/// index, operation, ref, or working-copy change occurs before validation succeeds.
pub async fn stage(
    repo: &ReadonlyRepo,
    input: &Path,
    _options: GitSubprocessOptions,
    expected: Option<(&super::sync::Inventory, &super::sync::Missing)>,
) -> Result<()> {
    stage_impl(repo, input, expected, None, Cancellation::default()).await
}

/// Stages root and module snapshots in the owner's shared metadata transaction.
pub async fn stage_in_workspace(
    repo: &ReadonlyRepo,
    input: &Path,
    _options: GitSubprocessOptions,
    expected: Option<(&super::sync::Inventory, &super::sync::Missing)>,
    workspace: &Path,
) -> Result<()> {
    stage_impl(
        repo,
        input,
        expected,
        Some(workspace),
        Cancellation::default(),
    )
    .await
}

/// Validates and stages a sync bundle until the durable publication checkpoint.
pub async fn stage_in_workspace_cancellable(
    repo: &ReadonlyRepo,
    input: &Path,
    expected: (&super::sync::Inventory, &super::sync::Missing),
    workspace: &Path,
    cancel: Cancellation<'_>,
) -> Result<()> {
    stage_impl(repo, input, Some(expected), Some(workspace), cancel).await
}

async fn stage_impl(
    repo: &ReadonlyRepo,
    input: &Path,
    expected: Option<(&super::sync::Inventory, &super::sync::Missing)>,
    workspace: Option<&Path>,
    cancel: Cancellation<'_>,
) -> Result<()> {
    cancel.check()?;
    let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
    let repo_path = backend
        .git_repo_path()
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| invalid("Invalid internal repository path"))?;
    if repo_path.join(JOURNAL).exists() {
        return Err(invalid(
            "Resume the pending snapshot import before staging another",
        ));
    }
    if repo
        .index_store()
        .downcast_ref::<DefaultIndexStore>()
        .is_none()
    {
        return Err(invalid("Snapshot imports require the default index store"));
    }
    let mut file = File::open(input)?;
    let length = file.metadata()?.len();
    if length < 56 {
        return Err(invalid("Truncated snapshot bundle"));
    }
    let hash = hash_bytes(&mut cancel.reader(&mut file), length - 32)?;
    let mut checksum = [0; 32];
    file.read_exact(&mut checksum)?;
    if hash.as_bytes() != checksum {
        return Err(invalid("Bundle checksum mismatch"));
    }
    file.rewind()?;
    let mut magic = [0; 8];
    file.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("Unsupported snapshot bundle version"));
    }
    let size = read_u64(&mut file)?;
    if size > MAX_MANIFEST_SIZE || size > length - 56 {
        return Err(invalid("Invalid snapshot manifest length"));
    }
    let mut bytes = vec![0; size as usize];
    io::Read::read_exact(&mut cancel.reader(&mut file), &mut bytes)?;
    let manifest: Manifest = serde_json::from_slice(&bytes)?;
    let git = backend.git_repo();
    let hash_len = repo.store().commit_id_length();
    if manifest.object_format != git.object_hash().to_string() {
        return Err(invalid(
            "Snapshot and repository object hash algorithms differ",
        ));
    }
    let ids = manifest.validate(hash_len)?;
    super::modules::validate(&manifest.modules, hash_len)?;
    if !manifest.modules.is_empty() && workspace.is_none() {
        return Err(invalid("Module snapshot import requires a workspace path"));
    }
    if let Some((inventory, missing)) = expected {
        super::modules::verify_offer(&manifest.modules, &inventory.modules, &missing.modules)?;
    }
    if let Some((inventory, missing)) = expected
        && (manifest.commits.iter().map(|c| &c.id).collect_vec()
            != inventory.commits.iter().map(|c| &c.id).collect_vec()
            || manifest
                .payloads
                .iter()
                .map(|p| &p.oid)
                .collect::<BTreeSet<_>>()
                != missing.lfs.iter().collect())
    {
        return Err(invalid(
            "Snapshot bundle does not match the negotiated selection",
        ));
    }
    if let Some((inventory, _)) = expected {
        for (record, offered) in manifest.commits.iter().zip(&inventory.commits) {
            cancel.check()?;
            if super::modules::commit_fingerprint(record)? != offered.metadata
                || super::modules::patch_fingerprint(record.baseline()?)? != offered.patch
            {
                return Err(invalid("Snapshot metadata differs from the sync offer"));
            }
        }
    }
    let pack_size = read_u64(&mut file)?;
    let payload_size = manifest
        .payloads
        .iter()
        .chain(super::modules::payloads(&manifest.modules))
        .try_fold(0u64, |sum, payload| sum.checked_add(payload.size))
        .ok_or_else(|| invalid("Invalid LFS payload lengths"))?;
    if pack_size
        .checked_add(super::modules::section_size(&manifest.modules)?)
        .and_then(|size| size.checked_add(payload_size))
        != Some(length - 32 - file.stream_position()?)
    {
        return Err(invalid("Bundle section lengths do not match the file"));
    }
    let temporary = temporary_directory()?;
    let pack_path = temporary.path().join("objects.pack");
    copy_exact(&mut file, &mut File::create(&pack_path)?, pack_size, cancel)?;
    super::modules::read_packs(&manifest.modules, &mut file, temporary.path(), cancel)?;
    for payload in manifest
        .payloads
        .iter()
        .chain(super::modules::payloads(&manifest.modules))
    {
        let path = temporary.path().join(&payload.oid);
        copy_exact(&mut file, &mut File::create(&path)?, payload.size, cancel)?;
        if hash_bytes(&mut cancel.reader(File::open(path)?), payload.size)?
            != parse_oid(&payload.oid, 32)?
        {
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
        cancel,
    )?;
    // Existing objects are read-only dependencies of the quarantined pack.
    fs::write(
        staging.join("objects/info/alternates"),
        format!("{}\n", backend.git_repo_path().join("objects").display()),
    )?;
    let staged = gix::open(&staging).map_err(|err| invalid(err.to_string()))?;
    let mut metadata = Vec::new();
    let mut roots = Vec::new();
    for record in &manifest.commits {
        cancel.check()?;
        let id = CommitId::try_from_hex(&record.id).expect("validated snapshot ID");
        let mut commit = read_bundle_commit(&staged, &id)?;
        if commit.parents.iter().map(|id| id.hex()).collect_vec() != record.parents {
            return Err(invalid("Snapshot parents differ from the original commit"));
        }
        let object = staged
            .find_object(parse_oid(&record.id, hash_len)?)
            .map_err(|err| invalid(err.to_string()))?;
        let raw = object
            .try_to_commit_ref()
            .map_err(|err| invalid(err.to_string()))?;
        roots.push(raw.tree());
        roots.extend(record.patch_roots(hash_len)?);
        check_patch_for_import(backend, record, &id)?;
        let tree = record.tree.load(repo.store())?;
        if commit.root_tree != *tree.tree_ids()
            && (!commit.root_tree.is_resolved() || tree.tree_ids().is_resolved())
        {
            return Err(invalid("Snapshot tree differs from original commit"));
        }
        let change_id = ChangeId::try_from_hex(&record.change_id).expect("validated change ID");
        if crate::git_backend::extract_change_id_from_commit(&raw).is_some_and(|id| id != change_id)
            || commit.conflict_labels != *tree.labels().as_merge()
        {
            return Err(invalid("Snapshot metadata differs from original commit"));
        }
        commit.change_id = change_id;
        commit.root_tree = tree.tree_ids().clone();
        roots.extend(
            record
                .tree
                .trees
                .iter()
                .map(|id| parse_oid(id, hash_len))
                .collect::<Result<Vec<_>>>()?,
        );
        metadata.push((id, commit));
    }
    let mut objects = tree_objects_cancellable(&staged, roots, cancel)?;
    objects.extend(
        ids.iter()
            .map(|id| parse_oid(&id.hex(), hash_len))
            .collect::<Result<Vec<_>>>()?,
    );
    if let Some((inventory, _)) = expected {
        let offered = inventory
            .objects
            .iter()
            .map(|id| parse_oid(id, hash_len))
            .collect::<Result<BTreeSet<_>>>()?;
        if objects != offered {
            return Err(invalid(
                "Snapshot closure does not match the negotiated objects",
            ));
        }
    }
    super::verify_pack_objects(
        pack_index.as_deref(),
        git.object_hash(),
        &objects,
        expected.map(|(_, missing)| missing.objects.as_slice()),
        cancel,
    )?;
    for id in &objects {
        cancel.check()?;
        if !verified_object(&staged, *id)? {
            return Err(invalid(format!("Missing snapshot object {id}")));
        }
    }
    let mut pointers = Vec::new();
    for payload in &manifest.payloads {
        cancel.check()?;
        let mut pointer = None;
        for id in &payload.pointers {
            let id = parse_oid(id, hash_len)?;
            if !objects.contains(&id) {
                return Err(invalid(
                    "LFS pointer is not referenced by the selected snapshots",
                ));
            }
            let object = staged
                .find_object(id)
                .map_err(|err| invalid(err.to_string()))?;
            let parsed = lfs::Pointer::parse(&object.data)
                .filter(|p| object.kind == gix::objs::Kind::Blob && p.can_materialize())
                .ok_or_else(|| invalid("Invalid snapshot LFS pointer"))?;
            if parsed.oid != parse_oid(&payload.oid, 32)? || parsed.size != payload.size {
                return Err(invalid("Snapshot LFS payload differs from pointer"));
            }
            pointer = Some(parsed);
        }
        pointers.push(pointer.expect("validated nonempty pointer list"));
    }
    let cache = lfs::Cache::from_backend(backend)?;
    if let Some((inventory, _)) = expected {
        for object in &inventory.lfs {
            cancel.check()?;
            if let Some(payload) = manifest
                .payloads
                .iter()
                .find(|payload| payload.oid == object.oid)
            {
                if payload.size != object.size {
                    return Err(invalid(
                        "Snapshot LFS size differs from the negotiated offer",
                    ));
                }
            } else if cache
                .open_cancellable(&object.pointer()?, || cancel.check())?
                .is_none()
            {
                return Err(invalid("Snapshot bundle omits a required LFS payload"));
            }
        }
    }

    let module_projections = if !manifest.modules.is_empty() {
        let workspace = workspace.expect("validated workspace context");
        let existing = if let Some((inventory, _)) = expected {
            super::modules::existing_paths(repo, &inventory.modules, workspace, cancel).await?
        } else {
            let bindings = manifest
                .modules
                .iter()
                .map(super::modules::Manifest::binding)
                .collect::<Vec<_>>();
            super::modules::existing_paths(repo, &bindings, workspace, cancel).await?
        };
        super::modules::install_with_existing(
            repo,
            &manifest.modules,
            temporary.path(),
            workspace,
            &existing,
            &staged,
            manifest.commits.iter().map(|record| &record.tree),
            expected.map(|(inventory, missing)| {
                (inventory.modules.as_slice(), missing.modules.as_slice())
            }),
            cancel,
        )?
    } else {
        Vec::new()
    };

    // Only verified immutable content is installed before the durable journal.
    import_pack(
        &pack_path,
        backend.git_repo_path(),
        backend.git_repo().object_hash(),
        cancel,
    )?;
    for pointer in &pointers {
        cancel.check()?;
        if cache
            .open_cancellable(pointer, || cancel.check())?
            .is_none()
        {
            let path = cache.object_path(pointer);
            let parent = path
                .parent()
                .ok_or_else(|| invalid("Invalid LFS cache path"))?;
            fs::create_dir_all(parent)?;
            let mut cached = NamedTempFile::new_in(parent)?;
            cancel.copy(
                File::open(temporary.path().join(pointer.oid.to_string()))?,
                &mut cached,
            )?;
            cached.as_file().sync_all()?;
            cached.persist(&path).map_err(|err| err.error)?;
        }
    }
    let mut patch_view_before = None;
    for id in &ids {
        cancel.check()?;
        if backend.is_native_shallow_root(id)? && patch::saved(backend, id)?.is_none() {
            patch_view_before = Some(repo.op_id().hex());
            break;
        }
    }
    cancel.check()?;
    backend.import_bundle_metadata_cancellable(&metadata, || cancel.check_backend())?;
    let mut state = if repo.loader().owner_metadata().is_some() {
        backend.history_state()?.clone()
    } else {
        ShallowState::load(repo_path)?
    };
    let mut retained: BTreeSet<_> =
        shallow::collect_history_cancellable(repo, &BTreeSet::new(), || cancel.check_backend())
            .await?
            .into_keys()
            .collect();
    retained.extend(ids.iter().cloned());
    backend.validate_snapshots_cancellable(&ids.iter().cloned().collect(), || {
        cancel.check_backend()
    })?;
    state.set_retained_cancellable(&backend.git_repo(), &retained, || cancel.check_backend())?;
    let boundaries = state
        .graph
        .as_ref()
        .expect("calculated graph")
        .missing
        .keys()
        .cloned()
        .collect();
    save_journal(
        repo,
        repo_path,
        Journal {
            commits: manifest
                .commits
                .iter()
                .map(|record| record.id.clone())
                .collect(),
            reindex: true,
            boundaries,
            payloads: manifest.payloads.len() + super::modules::payloads(&manifest.modules).count(),
            state: Some(state),
            remote_ref: None,
            fetch_request: None,
            modules: module_projections,
            patches: manifest
                .commits
                .iter()
                .map(|record| Ok((record.id.clone(), record.baseline()?.clone())))
                .collect::<Result<_>>()?,
            patch_view_before,
        },
        cancel,
    )?;
    Ok(())
}

fn prepare_quarantine(
    ctx: &crate::git_subprocess::GitSubprocessContext,
    hash: gix::hash::Kind,
    staging: &Path,
) -> Result<crate::git_subprocess::GitSubprocessContext> {
    initialize_pack_repository(staging, hash)?;
    // Keep the effective transport configuration, but isolate shallow negotiation
    // and object writes from the live repository.
    ctx.quarantine(staging)
        .map_err(|err| invalid(err.to_string()))
}

fn fetch_quarantined(
    staging: &Path,
    ctx: &crate::git_subprocess::GitSubprocessContext,
    remote: &crate::ref_name::RemoteName,
    targets: &BTreeSet<gix::ObjectId>,
    depth: u32,
    progress: &jj_core::progress::Progress,
) -> Result<gix::Repository> {
    let _transfer = progress.stage("Fetching snapshot objects");
    let mut command = ctx.create_command();
    command
        .args([
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--no-recurse-submodules",
        ])
        .arg(format!("--depth={depth}"));
    if progress.is_enabled() {
        crate::git_subprocess::request_progress(&mut command);
    }
    command
        .args(["--", remote.as_str()])
        .args(targets.iter().map(ToString::to_string));
    crate::git_subprocess::fetch_with_progress(command, progress)
        .map_err(|err| invalid(err.to_string()))?;
    gix::open_opts(staging, gix::open::Options::isolated()).map_err(|err| invalid(err.to_string()))
}

/// Repair a linear module boundary without admitting the parent into history.
/// Only an explicit module revision request may contact the origin.
pub(crate) fn repair_module_patch(
    backend: &crate::git_backend::GitBackend,
    pin: &CommitId,
    fetch: Option<(
        &crate::git_subprocess::GitSubprocessContext,
        &jj_core::progress::Progress,
    )>,
) -> Result<()> {
    if backend.missing_parent_ids(pin)?.is_empty() || patch::saved(backend, pin)?.is_some() {
        return Ok(());
    }
    let parents = backend.raw_parent_ids(pin)?;
    let [parent] = parents.as_slice() else {
        // A merge requires its original merge bases, not just parent snapshots.
        return Ok(());
    };
    let live = backend.git_repo();
    let oid = parse_oid(&parent.hex(), pin.as_bytes().len())?;
    let quarantine = if verified_object(&live, oid)? {
        None
    } else {
        let Some((ctx, progress)) = fetch else {
            return Err(invalid(format!(
                "Cannot preserve the original patch for {pin}. Run kk submodule load --revision \
                 {pin} <path> to recover its parent snapshot."
            )));
        };
        let temporary = temporary_directory()?;
        let staging = temporary.path().join("git");
        let ctx = prepare_quarantine(ctx, live.object_hash(), &staging)?;
        let fetched = fetch_quarantined(
            &staging,
            &ctx,
            crate::ref_name::RemoteName::new("origin"),
            &BTreeSet::from([oid]),
            1,
            progress,
        )?;
        if !verified_object(&fetched, oid)? {
            return Err(invalid(format!("Missing original module parent {parent}")));
        }
        Some((temporary, fetched))
    };
    let source = quarantine.as_ref().map_or(&live, |(_, git)| git);
    let metadata = backend.snapshot_metadata(source, parent)?;
    let labels = crate::conflict_labels::ConflictLabels::from_merge(metadata.conflict_labels);
    let tree = TreeSnapshot {
        trees: metadata.root_tree.iter().map(|id| id.hex()).collect(),
        labels: labels.as_slice().to_vec(),
    };
    let baseline = PatchBaseline::new(tree, vec![metadata.root_tree.first().hex()]);
    let objects = tree_objects(source, baseline.object_ids(pin.as_bytes().len())?)?;
    for id in objects {
        if quarantine.is_none() {
            if !verified_object(&live, id)? {
                return Err(invalid(format!("Missing module patch object {id}")));
            }
            continue;
        }
        use gix::objs::Write as _;
        let object = source
            .find_object(id)
            .map_err(|err| invalid(err.to_string()))?;
        let actual = live
            .objects
            .write_buf(object.kind, &object.data)
            .map_err(|err| invalid(err.to_string()))?;
        if actual != id {
            return Err(invalid(format!("Corrupt module patch object {id}")));
        }
    }
    baseline.save(backend, pin)?;
    Ok(())
}

/// All inputs needed for a finite transfer, detached from the live workspace.
pub struct PreparedFetch {
    progress: jj_core::progress::Progress,
    staging: PathBuf,
    source: crate::git_subprocess::GitSubprocessContext,
    ctx: crate::git_subprocess::GitSubprocessContext,
    hash_len: usize,
    remote: crate::ref_name::RemoteNameBuf,
    branch: Option<String>,
    previous: Option<gix::ObjectId>,
}

/// A verified finite selection, still invisible to the repository.
pub struct DownloadedFetch {
    staged: gix::Repository,
    source: crate::git_subprocess::GitSubprocessContext,
    previous: Option<gix::ObjectId>,
    remote_ref: Option<(String, String)>,
    selected: BTreeSet<CommitId>,
    objects: BTreeSet<gix::ObjectId>,
    metadata: Vec<(CommitId, crate::backend::Commit)>,
}

fn branch_ref(remote: &crate::ref_name::RemoteName, branch: &str) -> String {
    format!("refs/remotes/{}/{branch}", remote.as_str())
}

fn ref_target(git: &gix::Repository, name: &str) -> Result<Option<gix::ObjectId>> {
    git.try_find_reference(name)
        .map_err(|err| invalid(err.to_string()))?
        .map(|reference| {
            reference
                .try_id()
                .map(|id| id.detach())
                .ok_or_else(|| invalid("Expected a direct remote reference"))
        })
        .transpose()
}

/// Snapshot transport settings and the destination under the repository lock.
pub fn prepare_fetch(
    repo: &ReadonlyRepo,
    remote: &crate::ref_name::RemoteName,
    branch: Option<&str>,
    options: GitSubprocessOptions,
    staging: PathBuf,
) -> Result<PreparedFetch> {
    crate::git::validate_remote_name(remote).map_err(|err| invalid(err.to_string()))?;
    let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
    let source = crate::git_subprocess::GitSubprocessContext::from_git_backend(backend, options);
    let git = backend.git_repo();
    let previous = branch
        .map(|name| ref_target(&git, &branch_ref(remote, name)))
        .transpose()?
        .flatten();
    let ctx = prepare_quarantine(&source, git.object_hash(), &staging)?;
    Ok(PreparedFetch {
        progress: repo.store().progress().clone(),
        staging,
        source,
        ctx,
        hash_len: repo.store().commit_id_length(),
        remote: remote.to_owned(),
        branch: branch.map(str::to_owned),
        previous,
    })
}

/// Resolve the remote target and verify the snapshot closure without live locks.
pub fn download_fetch(
    prepared: PreparedFetch,
    commits: &[String],
    depth: u32,
) -> Result<DownloadedFetch> {
    use crate::git_subprocess::output;

    let PreparedFetch {
        progress,
        staging,
        source,
        ctx,
        hash_len,
        remote,
        branch,
        previous,
    } = prepared;
    let mut targets = BTreeSet::new();
    let mut remote_ref = None;
    if let Some(branch) = branch {
        let mut command = ctx.create_command();
        command.args([
            "ls-remote",
            "--refs",
            "--",
            remote.as_str(),
            &format!("refs/heads/{branch}"),
        ]);
        let _prompt = progress.suspend_terminal();
        let _lookup = progress.stage("Resolving remote snapshot");
        let listing = output(command).map_err(|err| invalid(err.to_string()))?;
        let name = format!("refs/heads/{branch}");
        let text = std::str::from_utf8(&listing).map_err(|err| invalid(err.to_string()))?;
        let oid = text
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .find_map(|(id, reference)| (reference == name).then_some(id))
            .ok_or_else(|| invalid(format!("Remote branch {branch} does not exist")))?;
        targets.insert(parse_oid(oid, hash_len)?);
        remote_ref = Some((branch_ref(&remote, &branch), oid.to_owned()));
    } else {
        for hex in commits {
            targets.insert(parse_oid(hex, hash_len)?);
        }
    }
    if targets.is_empty() || depth == 0 {
        return Err(invalid(
            "Finite fetch requires a target and a positive depth",
        ));
    }
    let staged = fetch_quarantined(&staging, &ctx, &remote, &targets, depth, &progress)?;
    let verify = progress.start("Verifying snapshots", "commits", None);
    let mut selected = BTreeSet::new();
    let mut pending: std::collections::VecDeque<_> = targets.iter().map(|id| (*id, 0)).collect();
    let boundaries = staged
        .shallow_commits()
        .map_err(|err| invalid(err.to_string()))?;
    let mut metadata = Vec::new();
    let mut objects = BTreeSet::new();
    while let Some((oid, distance)) = pending.pop_front() {
        if !selected.insert(CommitId::from_bytes(oid.as_bytes())) {
            continue;
        }
        let raw = staged
            .find_commit(oid)
            .map_err(|err| invalid(err.to_string()))?;
        if distance + 1 < depth {
            for parent in raw.parent_ids() {
                if staged.find_commit(parent.detach()).is_ok() {
                    pending.push_back((parent.detach(), distance + 1));
                } else if !boundaries.as_ref().is_some_and(|ids| ids.contains(&oid)) {
                    return Err(invalid(format!(
                        "Missing commit {parent} inside selected depth"
                    )));
                }
            }
        }
        let id = CommitId::from_bytes(oid.as_bytes());
        let commit = read_bundle_commit(&staged, &id)?;
        let mut roots = commit
            .root_tree
            .iter()
            .map(|id| parse_oid(&id.hex(), hash_len))
            .collect::<Result<Vec<_>>>()?;
        roots.push(
            raw.tree_id()
                .map_err(|err| invalid(err.to_string()))?
                .detach(),
        );
        objects.extend(tree_objects(&staged, roots)?);
        objects.insert(oid);
        metadata.push((id, commit));
        verify.advance(1);
    }
    Ok(DownloadedFetch {
        staged,
        source,
        previous,
        remote_ref,
        selected,
        objects,
        metadata,
    })
}

/// Install a verified selection under exclusive maintenance, then use the
/// existing journal and recovery path for boundary and index publication.
pub async fn stage_fetch(
    repo: &ReadonlyRepo,
    download: DownloadedFetch,
    request: serde_json::Value,
) -> Result<()> {
    let DownloadedFetch {
        staged,
        source,
        previous,
        remote_ref,
        selected,
        objects,
        metadata,
    } = download;
    let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
    source
        .check_config(staged.git_dir())
        .map_err(|err| invalid(err.to_string()))?;
    if let Some((name, _)) = &remote_ref
        && ref_target(&backend.git_repo(), name)? != previous
    {
        return Err(invalid(
            "Remote refs changed during fetch. Retry the fetch.",
        ));
    }
    // Install only the verified selection and its snapshot closure. Incidental
    // downloaded commits never become local history or gain restoration rights.
    let live = backend.git_repo();
    for oid in objects {
        let object = staged
            .find_object(oid)
            .map_err(|err| invalid(err.to_string()))?;
        use gix::objs::Write as _;
        live.objects
            .write_buf(object.kind, &object.data)
            .map_err(|err| invalid(err.to_string()))?;
    }
    backend.import_bundle_metadata(&metadata)?;
    stage_selected(repo, &selected, remote_ref, Some(request)).await
}

pub(super) async fn stage_selected(
    repo: &ReadonlyRepo,
    selected: &BTreeSet<CommitId>,
    remote_ref: Option<(String, String)>,
    request: Option<serde_json::Value>,
) -> Result<()> {
    let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
    let repo_path = backend.git_repo_path().parent().unwrap().parent().unwrap();
    let mut state = if repo.loader().owner_metadata().is_some() {
        backend.history_state()?.clone()
    } else {
        ShallowState::load(repo_path)?
    };
    let mut retained: BTreeSet<_> = shallow::collect_history(repo).await?.into_keys().collect();
    retained.extend(selected.iter().cloned());
    backend.validate_snapshots(selected)?;
    state.set_retained(&backend.git_repo(), &retained)?;
    let boundaries = state
        .graph
        .as_ref()
        .expect("calculated graph")
        .missing
        .keys()
        .cloned()
        .collect();
    save_journal(
        repo,
        repo_path,
        Journal {
            commits: selected.iter().map(|id| id.hex()).collect(),
            boundaries,
            payloads: 0,
            reindex: true,
            state: Some(state),
            remote_ref,
            fetch_request: request,
            modules: Vec::new(),
            patches: BTreeMap::new(),
            patch_view_before: None,
        },
        Cancellation::default(),
    )?;
    Ok(())
}

/// Stages exact local Git snapshots without fetching or following parent edges.
pub async fn stage_local_git(
    repo: &ReadonlyRepo,
    staged: &gix::Repository,
    commits: &[String],
    progress: &mut crate::git_sync::Progress<'_>,
) -> Result<()> {
    let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
    if staged.object_hash() != backend.git_repo().object_hash() {
        return Err(invalid("Git and kk use different object hash algorithms"));
    }
    let targets = commits
        .iter()
        .map(|id| parse_oid(id, repo.store().commit_id_length()))
        .collect::<Result<BTreeSet<_>>>()?;
    let mut selected = BTreeSet::new();
    let mut metadata = Vec::new();
    progress(crate::git_sync::ProgressEvent::Stage(
        "Validating Git commits",
    ))
    .map_err(invalid)?;
    let total = targets.len();
    for (index, oid) in targets.into_iter().enumerate() {
        if !selected.insert(CommitId::from_bytes(oid.as_bytes())) {
            continue;
        }
        let id = CommitId::from_bytes(oid.as_bytes());
        let commit = read_bundle_commit(staged, &id)?;
        if !commit.root_tree.is_resolved() {
            return Err(invalid("Cannot synchronize a conflicted Git commit"));
        }
        metadata.push((id, commit));
        progress(crate::git_sync::ProgressEvent::Progress {
            phase: "Validating Git commits",
            completed: index + 1,
            total: Some(total),
        })
        .map_err(invalid)?;
    }
    let live = backend.git_repo();
    crate::git_sync::copy_objects(staged, &live, commits, progress).map_err(invalid)?;
    progress(crate::git_sync::ProgressEvent::Stage(
        "Importing commit metadata",
    ))
    .map_err(invalid)?;
    backend.import_bundle_metadata(&metadata)?;
    progress(crate::git_sync::ProgressEvent::Stage(
        "Updating kk shallow history",
    ))
    .map_err(invalid)?;
    progress(crate::git_sync::ProgressEvent::Stage(
        "Verifying imported snapshots",
    ))
    .map_err(invalid)?;
    stage_selected(repo, &selected, None, None).await
}

/// Checks the selection without resuming an interrupted finite fetch.
pub fn verify_fetch_request(repo_path: &Path, request: &serde_json::Value) -> Result<()> {
    verify_import_request(repo_path, Some(request)).map(|_| ())
}

/// Refuses to resume a different publication through a partial fetch request.
pub fn verify_import_request(
    repo_path: &Path,
    request: Option<&serde_json::Value>,
) -> Result<bool> {
    let metadata_path = repo_path.join("metadata.db");
    if metadata_path.try_exists()? {
        if let Some(pending) = crate::metadata::MetadataStore::inspect_preparation(&metadata_path)
            .map_err(io::Error::other)?
        {
            let value: serde_json::Value = serde_json::from_slice(&pending.intent)?;
            if value.get("kind").and_then(serde_json::Value::as_str) == Some("snapshot-import") {
                let intent: OwnerImport = serde_json::from_value(value)?;
                if intent.version != 1 {
                    return Err(invalid("Unsupported owner snapshot import version"));
                }
                return verify_journal_request(&intent.journal, request);
            }
        }
    }
    let bytes = match fs::read(repo_path.join(JOURNAL)) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let journal: Journal = serde_json::from_slice(&bytes)?;
    verify_journal_request(&journal, request)
}

fn verify_journal_request(journal: &Journal, request: Option<&serde_json::Value>) -> Result<bool> {
    if journal.fetch_request.as_ref() != request {
        return Err(invalid(
            "Interrupted history import; repeat the original command and selection",
        ));
    }
    Ok(true)
}

/// Installs journaled boundaries and invalidates cached graph indices. The caller
/// must reopen its loader afterwards, before reading any commits or operations.
pub fn recover_boundaries(repo_path: &Path, loader: &RepoLoader) -> Result<bool> {
    let path = repo_path.join(JOURNAL);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let journal: Journal = serde_json::from_slice(&bytes)?;
    let backend = get_git_backend(loader.store()).map_err(|err| invalid(err.to_string()))?;
    let mut patches = BTreeSet::new();
    for (hex, baseline) in &journal.patches {
        let oid = parse_oid(hex, loader.store().commit_id_length())?;
        let id = CommitId::from_bytes(oid.as_bytes());
        baseline.save(backend, &id)?;
        patches.insert(id);
    }
    patch::verify_saved(backend, &patches)?;
    super::modules::project(repo_path, loader, &journal.modules)?;
    let index = loader
        .index_store()
        .downcast_ref::<DefaultIndexStore>()
        .ok_or_else(|| invalid("Snapshot imports require the default index store"))?;
    for id in journal.commits.iter().chain(&journal.boundaries) {
        parse_oid(id, loader.store().commit_id_length())?;
    }
    let mut bytes = journal.boundaries.join("\n").into_bytes();
    if !bytes.is_empty() {
        bytes.push(b'\n');
    }
    if journal.reindex {
        if let Some(state) = &journal.state {
            backend.save_history_state(state)?;
            state.write_git_boundaries(backend.git_repo_path())?;
        } else {
            shallow::atomic_write(&backend.git_repo_path().join("shallow"), &bytes)?;
        }
        index.reinit().map_err(|err| invalid(err.to_string()))?;
    }
    Ok(true)
}

/// Publishes validated snapshots using a freshly reopened store and index.
/// Retrying after publication preserves the operation and all working copies.
pub async fn publish(repo_path: &Path, repo: &Arc<ReadonlyRepo>) -> Result<ApplyResult> {
    let journal: Journal = serde_json::from_slice(&fs::read(repo_path.join(JOURNAL))?)?;
    let mut commits = Vec::new();
    for hex in &journal.commits {
        let id = CommitId::try_from_hex(hex).ok_or_else(|| invalid("Invalid journal commit"))?;
        commits.push(repo.store().get_commit_async(&id).await?);
    }
    let mut tx = repo.start_transaction();
    let ids = commits.iter().map(|commit| commit.id().clone()).collect();
    let selection = RevsetExpression::commits(ids);
    let visible = RevsetExpression::visible_heads()
        .ancestors()
        .evaluate(repo.as_ref())
        .map_err(|err| invalid(err.to_string()))?;
    let contains = visible.containing_fn();
    let mut new_heads = Vec::new();
    for commit in &commits {
        if !contains(commit.id())
            .await
            .map_err(|err| invalid(err.to_string()))?
        {
            new_heads.push(commit.clone());
        }
    }
    tx.repo_mut().add_heads(&new_heads).await?;
    if let Some((name, hex)) = &journal.remote_ref {
        let backend = get_git_backend(repo.store()).map_err(|err| invalid(err.to_string()))?;
        let git = backend.git_repo();
        git.reference(
            name.as_str(),
            parse_oid(hex, repo.store().commit_id_length())?,
            gix::refs::transaction::PreviousValue::Any,
            "partial fetch",
        )
        .map_err(|err| invalid(err.to_string()))?;
        let selected_ref = crate::git::parse_git_ref(jj_core::ref_name::GitRefName::new(name))
            .ok_or_else(|| invalid("Invalid partial fetch reference"))?;
        crate::git::import_some_refs(
            tx.repo_mut(),
            &crate::git::GitImportOptions {
                abandon_unreachable_commits: false,
                record_synthetic_predecessors: false,
                remote_auto_track_bookmarks: Default::default(),
            },
            |kind, symbol| (kind, symbol) == selected_ref,
        )
        .await
        .map_err(|err| invalid(err.to_string()))?;
    }
    let heads = selection
        .heads()
        .evaluate(tx.repo())
        .map_err(|err| invalid(err.to_string()))?
        .stream()
        .try_collect::<Vec<_>>()
        .await
        .map_err(|err| invalid(err.to_string()))?;
    let heads = heads
        .iter()
        .map(|id| repo.store().get_commit(id))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if tx.repo().has_changes()
        || journal.patch_view_before.as_deref() == Some(repo.op_id().hex().as_str())
    {
        tx.commit("import snapshot bundle")
            .await
            .map_err(|err| invalid(err.to_string()))?;
    }
    fs::remove_file(repo_path.join(JOURNAL))?;
    #[cfg(unix)]
    File::open(repo_path)?.sync_all()?;
    Ok(ApplyResult {
        conflicts: commits
            .iter()
            .filter(|commit| commit.has_conflict())
            .map(|commit| commit.id().clone())
            .collect(),
        commits: commits.len(),
        payloads: journal.payloads,
        heads,
    })
}
