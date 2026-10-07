// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Fetch into private tracking refs. Git may prune, retry and update several
//! remotes before the workspace is reopened for publication.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::io::Seek as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use bstr::ByteSlice as _;

use super::GitFetch;
use super::GitFetchError;
use super::GitFetchImport;
use super::GitRefName;
use super::GitSubprocessContext;
use super::GitSubprocessError;
use super::GitSubprocessOptions;
use super::parse_git_ref;
use super::parse_remote_tag_ref;
use crate::backend::CommitId;
use crate::bundle::BundleError;
use crate::git_backend::GitBackend;
use crate::git_backend::read_bundle_commit;
use crate::git_subprocess::output;
use crate::object_id::ObjectId as _;
use crate::repo::ReadonlyRepo;
use crate::repo::Repo as _;
use crate::shallow::ShallowState;

/// Complete snapshots selected for transfer. Never install incidental pack objects.
#[derive(Default)]
pub(crate) struct FetchSnapshots {
    selected: BTreeSet<CommitId>,
    objects: BTreeSet<gix::ObjectId>,
    trees: BTreeSet<gix::ObjectId>,
    metadata: Vec<(CommitId, crate::backend::Commit)>,
}

impl FetchSnapshots {
    pub(crate) fn add(
        &mut self,
        staged: &gix::Repository,
        oid: gix::ObjectId,
    ) -> Result<bool, BundleError> {
        let id = CommitId::from_bytes(oid.as_bytes());
        if !self.selected.insert(id.clone()) {
            return Ok(false);
        }
        let commit = read_bundle_commit(staged, &id)?;
        let raw = staged.find_commit(oid).map_err(io::Error::other)?;
        self.trees
            .insert(raw.tree_id().map_err(io::Error::other)?.detach());
        for tree in &commit.root_tree {
            self.trees
                .insert(gix::ObjectId::try_from(tree.as_bytes()).map_err(io::Error::other)?);
        }
        self.objects.insert(oid);
        self.metadata.push((id, commit));
        Ok(true)
    }

    pub(crate) fn verify_trees(&mut self, staged: &gix::Repository) -> Result<(), BundleError> {
        self.objects.extend(crate::bundle::tree_objects(
            staged,
            std::mem::take(&mut self.trees),
        )?);
        Ok(())
    }

    pub(crate) fn install(
        self,
        staged: &gix::Repository,
        backend: &GitBackend,
    ) -> Result<BTreeSet<CommitId>, BundleError> {
        self.install_objects(staged, backend)?;
        backend.import_bundle_metadata(&self.metadata)?;
        Ok(self.selected)
    }

    fn install_objects(
        &self,
        staged: &gix::Repository,
        backend: &GitBackend,
    ) -> Result<(), BundleError> {
        use gix::objs::Write as _;
        let live = backend.git_repo();
        debug_assert!(self.trees.is_empty());
        for &oid in &self.objects {
            if live.has_object(oid) {
                continue;
            }
            let object = staged.find_object(oid).map_err(io::Error::other)?;
            let actual = live
                .objects
                .write_buf(object.kind, &object.data)
                .map_err(io::Error::other)?;
            if actual != oid {
                return Err(BundleError::Invalid(format!(
                    "Corrupt snapshot object {oid}"
                )));
            }
        }
        Ok(())
    }
}

type Refs = BTreeMap<String, gix::ObjectId>;

/// Private Git directory and the live state against which fetch negotiated.
pub struct FetchStaging {
    directory: PathBuf,
    source: GitSubprocessContext,
    before: Refs,
    shallow: Vec<u8>,
}

fn failure(err: impl std::fmt::Display) -> GitSubprocessError {
    GitSubprocessError::External(err.to_string())
}

fn tracking_refs(repo: &gix::Repository) -> Result<Refs, GitSubprocessError> {
    let mut refs = Refs::new();
    let platform = repo.references().map_err(failure)?;
    for prefix in [
        super::REMOTE_BOOKMARK_REF_NAMESPACE,
        super::REMOTE_TAG_REF_NAMESPACE,
    ] {
        for reference in platform.prefixed(prefix).map_err(failure)? {
            let reference = reference.map_err(failure)?;
            // Leave symbolic HEAD and non-UTF-8 names alone. The usual
            // import path reports unrepresentable refs after publication.
            if let Some(id) = reference.try_id()
                && let Ok(name) = reference.name().as_bstr().to_str()
            {
                refs.insert(name.to_owned(), id.detach());
            }
        }
    }
    Ok(refs)
}

fn boundaries(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path.join("shallow")) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result,
    }
}

impl GitFetch<'_> {
    /// Redirect both the Git subprocess and explicit missing-ref pruning.
    /// The caller holds shared maintenance while Git reads the live alternates.
    /// The caller owns the empty temporary directory through publication.
    pub fn stage(&mut self, directory: PathBuf) -> Result<FetchStaging, GitFetchError> {
        let git = &self.git_repo;
        if directory.parent() != Some(git.git_dir()) {
            return Err(failure(
                "Fetch staging requires a directory under the source Git directory",
            )
            .into());
        }
        let path = directory.as_path();
        crate::bundle::initialize_pack_repository(path, git.object_hash()).map_err(failure)?;
        let ctx = self.git_ctx.quarantine(path)?;
        // The relative alternate is resolved from the staged objects directory.
        fs::create_dir_all(path.join("objects/info")).map_err(failure)?;
        fs::write(path.join("objects/info/alternates"), b"../../objects\n").map_err(failure)?;
        let shallow = boundaries(git.git_dir()).map_err(failure)?;
        if !shallow.is_empty() {
            fs::write(path.join("shallow"), &shallow).map_err(failure)?;
        }
        let before = tracking_refs(git)?;
        let mut packed = Vec::new();
        for (name, id) in &before {
            writeln!(packed, "{id} {name}").unwrap();
        }
        fs::write(path.join("packed-refs"), packed).map_err(failure)?;
        *self.git_repo = gix::open_opts(path, gix::open::Options::isolated()).map_err(failure)?;
        Ok(FetchStaging {
            directory,
            source: std::mem::replace(&mut self.git_ctx, ctx),
            before,
            shallow,
        })
    }
}

impl FetchStaging {
    /// Check the selected namespace before installing any objects or refs.
    /// Unrelated refs and local operations may have changed during the download.
    fn checked_refs(
        &self,
        live: &gix::Repository,
        import: &GitFetchImport,
    ) -> Result<(Refs, Refs), GitFetchError> {
        let path = self.directory.as_path();
        self.source.check_config(path)?;
        if boundaries(live.git_dir()).map_err(failure)? != self.shallow
            || boundaries(path).map_err(failure)? != self.shallow
        {
            return Err(
                failure("Shallow boundaries changed during fetch. Retry the fetch.").into(),
            );
        }
        let selected = |name: &String, _: &mut gix::ObjectId| {
            let name = GitRefName::new(name);
            parse_git_ref(name)
                .or_else(|| parse_remote_tag_ref(name))
                .is_some_and(|(kind, symbol)| import.matches(kind, symbol))
        };
        let mut before = self.before.clone();
        before.retain(selected);
        let mut current = tracking_refs(live)?;
        current.retain(selected);
        if current != before {
            return Err(failure("Remote refs changed during fetch. Retry the fetch.").into());
        }
        let staged = gix::open_opts(path, gix::open::Options::isolated()).map_err(failure)?;
        let mut after = tracking_refs(&staged)?;
        after.retain(selected);
        Ok((before, after))
    }

    /// Complete histories can install the received packs directly.
    pub fn publish(
        self,
        live: &gix::Repository,
        import: &GitFetchImport,
    ) -> Result<(), GitFetchError> {
        let (before, after) = self.checked_refs(live, import)?;
        install_packs(&self.directory, live.git_dir()).map_err(failure)?;
        update_refs(&self.source, &before, &after)?;
        Ok(())
    }
}

/// Durable publication of a filtered transfer. Store the exact tips, so a retry
/// never needs to contact a remote whose branches might already have moved.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct FilteredFetch {
    before: BTreeMap<String, String>,
    after: BTreeMap<String, String>,
    state: Option<ShallowState>,
}

impl FilteredFetch {
    /// Publish the same graph and references on the first attempt and on retry.
    pub fn apply(&self, backend: &GitBackend, options: GitSubprocessOptions) -> io::Result<bool> {
        let live = backend.git_repo();
        let mut current = tracking_refs(&live).map_err(io::Error::other)?;
        current.retain(|name, _| self.before.contains_key(name) || self.after.contains_key(name));
        let mut after = Refs::new();
        for name in self.before.keys().chain(self.after.keys()) {
            if !super::is_tracking_ref(name) {
                return Err(io::Error::other("Invalid shallow fetch tracking ref"));
            }
        }
        for (name, hex) in &self.after {
            after.insert(
                name.clone(),
                gix::ObjectId::from_hex(hex.as_bytes()).map_err(io::Error::other)?,
            );
        }
        for (name, oid) in &current {
            if after.get(name) != Some(oid) && self.before.get(name) != Some(&oid.to_string()) {
                return Err(io::Error::other(
                    "Remote refs changed during fetch publication",
                ));
            }
        }
        let ctx = GitSubprocessContext::from_git_backend(backend, options);
        update_refs(&ctx, &current, &after).map_err(io::Error::other)?;
        backend.set_shallow_mode(true).map_err(io::Error::other)?;
        if let Some(state) = &self.state {
            backend
                .save_history_state(state)
                .map_err(io::Error::other)?;
            state.write_git_boundaries(backend.git_repo_path())?;
        }
        Ok(self.state.is_some())
    }

    /// Only replay the originally selected changes, including deleted references.
    pub fn matches(
        &self,
        kind: super::GitRefKind,
        symbol: crate::ref_name::RemoteRefSymbol<'_>,
    ) -> bool {
        let name = super::tracking_ref_name(kind, symbol);
        self.before.contains_key(name.as_str()) || self.after.contains_key(name.as_str())
    }
}

impl FetchStaging {
    /// Follow incoming parent edges up to the pre-fetch index. Walking the
    /// reverse edges from those anchors finds every connecting path, including
    /// both sides of a merge. Detached tips never seed this walk.
    pub async fn filter(
        self,
        repo: &ReadonlyRepo,
        import: &GitFetchImport,
    ) -> Result<FilteredFetch, BundleError> {
        let backend = super::get_git_backend(repo.store()).map_err(io::Error::other)?;
        let (mut before, mut after) = self
            .checked_refs(&backend.git_repo(), import)
            .map_err(io::Error::other)?;
        let staged = gix::open_opts(&self.directory, gix::open::Options::isolated())
            .map_err(io::Error::other)?;
        let mut snapshots = FetchSnapshots::default();
        let unchanged = before
            .iter()
            .filter(|(name, oid)| after.get(*name) == Some(*oid))
            .map(|(name, _)| name.clone())
            .collect::<Vec<_>>();
        for name in unchanged {
            before.remove(&name);
            after.remove(&name);
        }
        let targets = snapshot_targets(&staged, &mut after, &mut snapshots)?;
        let state = select_history(repo, backend, &staged, targets, &mut snapshots).await?;
        let encode = |refs: Refs| {
            refs.into_iter()
                .map(|(name, oid)| (name, oid.to_string()))
                .collect()
        };
        Ok(FilteredFetch {
            before: encode(before),
            after: encode(after),
            state,
        })
    }
}

// KK imports only commit refs. Keep annotated tags, including nested tags,
// only when they ultimately name a commit.
fn snapshot_targets(
    staged: &gix::Repository,
    after: &mut Refs,
    snapshots: &mut FetchSnapshots,
) -> Result<BTreeSet<gix::ObjectId>, BundleError> {
    let mut targets = BTreeSet::new();
    let mut ignored = Vec::new();
    for (name, &tip) in after.iter() {
        let mut oid = tip;
        let mut tags = Vec::new();
        loop {
            let object = staged.find_object(oid).map_err(io::Error::other)?;
            if object.kind.is_commit() {
                targets.insert(oid);
                snapshots.objects.extend(tags);
                break;
            }
            let Ok(tag) = object.try_into_tag() else {
                ignored.push(name.clone());
                break;
            };
            tags.push(oid);
            oid = tag.target_id().map_err(io::Error::other)?.detach();
        }
    }
    for name in ignored {
        after.remove(&name);
    }
    Ok(targets)
}

async fn select_history(
    repo: &ReadonlyRepo,
    backend: &GitBackend,
    staged: &gix::Repository,
    targets: BTreeSet<gix::ObjectId>,
    snapshots: &mut FetchSnapshots,
) -> Result<Option<ShallowState>, BundleError> {
    let mut children = BTreeMap::<_, Vec<_>>::new();
    let mut seen = BTreeSet::new();
    let mut pending = targets.iter().copied().collect::<Vec<_>>();
    let mut anchors = Vec::new();
    let mut incoming = BTreeMap::new();
    while let Some(oid) = pending.pop() {
        if !seen.insert(oid) {
            continue;
        }
        let id = CommitId::from_bytes(oid.as_bytes());
        if repo.index().has_id(&id).await.map_err(io::Error::other)? {
            anchors.push(oid);
            continue;
        }
        let commit = staged.find_commit(oid).map_err(io::Error::other)?;
        let parents = commit.parent_ids().map(|p| p.detach()).collect::<Vec<_>>();
        for &parent in &parents {
            children.entry(parent).or_default().push(oid);
            pending.push(parent);
        }
        incoming.insert(oid, parents);
    }
    let mut connected = BTreeSet::new();
    while let Some(parent) = anchors.pop() {
        if connected.insert(parent) {
            anchors.extend(children.remove(&parent).unwrap_or_default());
        }
    }
    connected.extend(targets);
    let mut added = BTreeMap::new();
    let mut missing = BTreeMap::new();
    for (oid, parents) in incoming {
        if !connected.contains(&oid) {
            continue;
        }
        snapshots.add(staged, oid)?;
        let id = CommitId::from_bytes(oid.as_bytes());
        let mut base = None;
        for parent in parents {
            if connected.contains(&parent) {
                base.get_or_insert_with(|| CommitId::from_bytes(parent.as_bytes()));
            } else {
                missing
                    .entry(id.hex())
                    .or_insert_with(BTreeSet::new)
                    .insert(parent.to_string());
            }
        }
        added.insert(id, base);
    }
    let state = updated_history(backend, &snapshots.selected, missing)?;
    snapshots.verify_trees(staged)?;
    snapshots.install_objects(staged, backend)?;
    backend.validate_fetch_snapshots(&added)?;
    Ok(state)
}

// Only snapshots selected for publication can close gaps. A staged pack may
// contain every missing ancestor even when we only want the tip.
fn updated_history(
    backend: &GitBackend,
    selected: &BTreeSet<CommitId>,
    mut missing: BTreeMap<String, BTreeSet<String>>,
) -> Result<Option<ShallowState>, BundleError> {
    let mut changed = !missing.is_empty();
    let boundaries = backend.shallow_boundary_ids()?;
    let selected: BTreeSet<_> = selected.iter().map(|id| id.hex()).collect();
    let mut state = backend.history_state()?.clone();
    if let Some(graph) = &state.graph {
        if boundaries
            .iter()
            .map(|id| id.hex())
            .ne(graph.missing.keys().cloned())
        {
            return Err(BundleError::Invalid(
                "Git shallow boundaries differ from the recorded history.".to_owned(),
            ));
        }
        for (child, parents) in &graph.missing {
            let remaining = parents
                .difference(&selected)
                .cloned()
                .collect::<BTreeSet<_>>();
            changed |= remaining.len() != parents.len();
            if !remaining.is_empty() {
                missing.insert(child.clone(), remaining);
            }
        }
    } else {
        // Native depth clones have only full cuts and no edge table yet.
        for id in boundaries {
            for parent in backend.raw_parent_ids(&id)? {
                let parent = parent.hex();
                if selected.contains(&parent) {
                    changed = true;
                } else {
                    missing.entry(id.hex()).or_default().insert(parent);
                }
            }
        }
    }
    if !changed {
        return Ok(None);
    }
    state.replace_missing(&backend.git_repo(), missing)?;
    Ok(Some(state))
}

fn install_packs(staging: &Path, git: &Path) -> io::Result<()> {
    let objects = staging.join("objects");
    let mut files = Vec::new();
    for entry in fs::read_dir(&objects)? {
        let entry = entry?;
        if entry.file_name() != "pack" && entry.file_name() != "info" {
            return Err(io::Error::other("Unexpected loose objects in packed fetch"));
        }
    }
    for entry in fs::read_dir(objects.join("pack"))? {
        let file = entry?;
        if !file.file_type()?.is_file()
            || !matches!(
                file.path().extension().and_then(|v| v.to_str()),
                Some("pack" | "idx" | "rev" | "promisor")
            )
        {
            return Err(io::Error::other(
                "Unexpected file in fetched pack directory",
            ));
        }
        files.push(file.path());
    }
    // Readers discover packs through the index. Publish it last.
    files.sort_by_key(|p| p.extension().is_some_and(|v| v == "idx"));
    if files.is_empty() {
        return Ok(());
    }

    let destination = git.join("objects/pack");
    fs::create_dir_all(&destination)?;
    for file in files {
        let target = destination.join(file.file_name().unwrap());
        // The private directory lives on the same filesystem. Avoid copying
        // the pack or depending on hard-link support.
        if !target.try_exists()? {
            #[cfg(unix)]
            fs::File::open(&file)?.sync_all()?;
            fs::rename(&file, &target)?;
        }
    }
    #[cfg(unix)]
    fs::File::open(destination)?.sync_all()?;
    Ok(())
}

fn update_refs(
    ctx: &GitSubprocessContext,
    before: &Refs,
    after: &Refs,
) -> Result<(), GitSubprocessError> {
    // Use expected old values even after validation: a native Git writer
    // doesn't participate in kk's publication lock. Git cannot delete "a" and
    // create "a/b" in one files-backend transaction, so prune blockers first.
    let mut blockers = Vec::new();
    let mut undo_prune = Vec::new();
    let mut updates = Vec::new();
    for (name, old) in before {
        if !after.contains_key(name) {
            let prefix = format!("{name}/");
            let conflict = after
                .range(prefix.clone()..)
                .next()
                .is_some_and(|(key, _)| key.starts_with(&prefix))
                || name
                    .match_indices('/')
                    .any(|(i, _)| after.contains_key(&name[..i]));
            if conflict {
                writeln!(blockers, "delete {name} {old}").unwrap();
                writeln!(undo_prune, "create {name} {old}").unwrap();
            } else {
                writeln!(updates, "delete {name} {old}").unwrap();
            }
        }
    }
    for (name, new) in after {
        match before.get(name) {
            Some(old) if old == new => {}
            Some(old) => writeln!(updates, "update {name} {new} {old}").unwrap(),
            None => writeln!(updates, "create {name} {new}").unwrap(),
        }
    }
    let apply = |batch: &[u8]| -> Result<(), GitSubprocessError> {
        if batch.is_empty() {
            return Ok(());
        }

        let mut input = tempfile::tempfile().map_err(failure)?;
        input.write_all(batch).map_err(failure)?;
        input.rewind().map_err(failure)?;
        let mut command = ctx.create_command();
        command
            .args(["update-ref", "--no-deref", "--stdin"])
            .stdin(input);
        output(command)?;
        Ok(())
    };

    apply(&blockers)?;
    if let Err(err) = apply(&updates) {
        // Restore only now-absent refs. Never overwrite a concurrent writer.
        apply(&undo_prune)
            .map_err(|undo| failure(format!("{err}. Cannot restore pruned refs: {undo}")))?;
        return Err(err);
    }
    Ok(())
}
