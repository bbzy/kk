// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Collection of shared repositories after their last retained owner reference.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use super::RepositoryIdentity;
use super::SubmoduleBinding;
use super::SubmoduleError;
use super::validate_directory;
use super::validate_key;
use super::write_atomic;
use crate::git::get_git_backend;
use crate::lfs::RetainedObjects;
use crate::object_id::ObjectId as _;
use crate::repo::ReadonlyRepo;
use crate::repo::Repo as _;
use crate::workspace::workspace_metadata_dir;

/// A validated shared storage identity.
pub struct Candidate {
    directory: PathBuf,
    owner: PathBuf,
    key: String,
    name: String,
}

impl Candidate {
    /// Validates the shared layout without following symlinks.
    pub fn load(repository: &Path) -> Result<Self, SubmoduleError> {
        let directory = repository.parent().expect("shared repository has parent");
        let repositories = directory.parent().expect("shared storage has parent");
        let storage = repositories.parent().expect("shared storage has parent");
        for path in [storage, repositories, directory, repository] {
            if !validate_directory(path)? {
                return Err(SubmoduleError("Shared submodule storage is missing".into()));
            }
        }
        if fs::read_to_string(storage.join("format"))? != "shared-v1\n" {
            return Err(SubmoduleError(
                "Unsupported submodule storage layout".into(),
            ));
        }
        let key = directory
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| SubmoduleError("Invalid submodule repository key".into()))?;
        validate_key(key)?;
        let text = fs::read_to_string(directory.join("identity.toml"))?;
        let identity: RepositoryIdentity = toml_edit::de::from_str(&text)
            .map_err(|err| SubmoduleError(format!("Invalid submodule identity: {err}")))?;
        let encoded =
            toml_edit::ser::to_string(&identity).map_err(|err| SubmoduleError(err.to_string()))?;
        if crate::hex_util::encode_hex(&crate::content_hash::blake2b_hash(&encoded)) != key {
            return Err(SubmoduleError(
                "Submodule repository identity mismatch".into(),
            ));
        }
        Ok(Self {
            directory: directory.to_owned(),
            owner: storage.parent().expect("storage has owner").to_owned(),
            key: key.to_owned(),
            name: identity.name,
        })
    }

    /// Immediate owner repository; its retained objects must be scanned first.
    pub fn owner(&self) -> &Path {
        &self.owner
    }

    /// Whether retained owner history may still use this repository.
    pub fn is_referenced(
        &self,
        repo: &ReadonlyRepo,
        owner_objects: &RetainedObjects,
    ) -> Result<bool, SubmoduleError> {
        if owner_objects.unknown_submodule_references
            || owner_objects.submodule_names.contains(&self.name)
        {
            return Ok(true);
        }
        let git = get_git_backend(repo.store())
            .map_err(|err| SubmoduleError(err.to_string()))?
            .git_repo();
        for pin in &owner_objects.submodule_pins {
            if pin.as_bytes().len() == git.object_hash().len_in_bytes()
                && git
                    .try_find_object(gix::ObjectId::from_bytes_or_panic(pin.as_bytes()))
                    .map_err(|err| SubmoduleError(err.to_string()))?
                    .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Whether this repository contains no independently retained local work.
    /// Owner references are checked separately so a whole unreferenced
    /// subtree can be collected without its internal gitlinks retaining it forever.
    pub async fn can_discard(&self, repo: &ReadonlyRepo) -> Result<bool, SubmoduleError> {
        if !repo.view().wc_commit_ids().is_empty() {
            return Ok(false);
        }
        let git = get_git_backend(repo.store())
            .map_err(|err| SubmoduleError(err.to_string()))?
            .git_repo();
        for (_, root) in repo
            .loader()
            .workspace_store()
            .workspace_paths()
            .map_err(|err| SubmoduleError(err.to_string()))?
        {
            let root = self.directory.join("repo").join(root);
            match fs::symlink_metadata(workspace_metadata_dir(&root)) {
                Ok(_) => return Ok(false),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
        }
        // Check every indexed historical head, not just visible bookmarks.
        let remote_heads: Vec<_> = repo
            .view()
            .all_remote_bookmarks()
            .chain(repo.view().all_remote_tags())
            .filter(|(symbol, _)| symbol.remote.as_str() != "git")
            .flat_map(|(_, reference)| reference.target.adds().flatten().cloned())
            .collect();
        let mut pending: Vec<_> = repo
            .index()
            .all_heads_for_gc()
            .map_err(|err| SubmoduleError(err.to_string()))?
            .collect();
        let named: HashSet<_> = repo
            .view()
            .local_bookmarks()
            .chain(repo.view().local_tags())
            .flat_map(|(_, target)| target.adds().flatten().cloned())
            .collect();
        let references = git
            .references()
            .map_err(|err| SubmoduleError(err.to_string()))?;
        for reference in references
            .all()
            .map_err(|err| SubmoduleError(err.to_string()))?
        {
            let reference = reference.map_err(|err| SubmoduleError(err.to_string()))?;
            let target = reference.target();
            let Some(id) = target.try_id() else {
                return Ok(false);
            };
            let id = crate::backend::CommitId::from_bytes(id.as_bytes());
            // Unknown Git refs may contain content not imported into kk.
            if !repo
                .index()
                .has_id(&id)
                .await
                .map_err(|err| SubmoduleError(err.to_string()))?
            {
                return Ok(false);
            }
            pending.push(id);
        }
        let mut seen = HashSet::new();
        while let Some(id) = pending.pop() {
            if id == *repo.store().root_commit_id() || !seen.insert(id.clone()) {
                continue;
            }
            let mut published = false;
            for head in &remote_heads {
                if repo
                    .index()
                    .is_ancestor(&id, head)
                    .await
                    .map_err(|err| SubmoduleError(err.to_string()))?
                {
                    published = true;
                    break;
                }
            }
            if !published {
                let commit = repo
                    .store()
                    .get_commit(&id)
                    .map_err(|err| SubmoduleError(err.to_string()))?;
                if named.contains(&id)
                    || !commit.description().is_empty()
                    || !commit
                        .is_empty(repo.index())
                        .await
                        .map_err(|err| SubmoduleError(err.to_string()))?
                {
                    return Ok(false);
                }
                pending.extend(commit.parent_ids().iter().cloned());
            }
        }
        // Bindings whose owner was forgotten may still contain recoverable files.
        for directory in self.placements()? {
            if directory.join("working_copy").try_exists()? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Removes stale binding records before deleting their repository. A retry can
    /// finish after a filesystem failure; no working-copy content is removed here.
    pub fn collect(&self) -> Result<(), SubmoduleError> {
        let placements = self.placements()?;
        let mut updates = Vec::new();
        for directory in &placements {
            let file = directory
                .parent()
                .expect("placement has namespace")
                .join("bindings.toml");
            let text = match fs::read_to_string(&file) {
                Ok(text) => text,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            };
            let mut bindings: BTreeMap<String, SubmoduleBinding> =
                toml_edit::de::from_str(&text)
                    .map_err(|err| SubmoduleError(format!("Invalid submodule bindings: {err}")))?;
            bindings.retain(|_, binding| binding.key != self.key);
            let bytes = toml_edit::ser::to_string(&bindings)
                .map_err(|err| SubmoduleError(err.to_string()))?;
            updates.push((file, bytes));
        }
        for (file, bytes) in updates {
            write_atomic(&file, bytes.as_bytes())?;
        }
        for directory in placements {
            fs::remove_dir_all(directory)?;
        }
        // Publish the deletion decision atomically. If recursive deletion fails,
        // the next GC can finish without trying to load a half-deleted repository.
        let retired = self.owner.join("submodules/gc");
        validate_directory(&retired)?;
        fs::create_dir_all(&retired)?;
        let destination = retired.join(&self.key);
        if destination.try_exists()? {
            return Err(SubmoduleError(
                "Retired submodule storage already exists; retry GC".into(),
            ));
        }
        fs::rename(&self.directory, &destination)?;
        fs::remove_dir_all(destination)?;
        Ok(())
    }

    fn placements(&self) -> Result<Vec<PathBuf>, SubmoduleError> {
        let workspaces = self.owner.join("submodules/workspaces");
        let mut placements = Vec::new();
        if validate_directory(&workspaces)? {
            for entry in fs::read_dir(workspaces)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    return Err(SubmoduleError(
                        "Invalid submodule workspace namespace".into(),
                    ));
                }
                let placement = entry.path().join(&self.key);
                if validate_directory(&placement)? {
                    placements.push(placement);
                }
            }
        }
        Ok(placements)
    }
}

/// Finishes deleting storage already retired by a previous GC.
pub fn collect_retired(repository: &Path) -> Result<usize, SubmoduleError> {
    let storage = repository.join("submodules");
    if !validate_directory(&storage)? {
        return Ok(0);
    }
    let retired = storage.join("gc");
    if !validate_directory(&retired)? {
        return Ok(0);
    }
    if fs::read_to_string(storage.join("format"))? != "shared-v1\n" {
        return Err(SubmoduleError(
            "Unsupported submodule storage layout".into(),
        ));
    }
    let mut directories = Vec::new();
    for entry in fs::read_dir(retired)? {
        let entry = entry?;
        let name = entry.file_name();
        validate_key(
            name.to_str()
                .ok_or_else(|| SubmoduleError("Invalid retired submodule key".into()))?,
        )?;
        if !entry.file_type()?.is_dir() {
            return Err(SubmoduleError("Invalid retired submodule storage".into()));
        }
        directories.push(entry.path());
    }
    for path in &directories {
        fs::remove_dir_all(path)?;
    }
    Ok(directories.len())
}

/// Updates owner-pin protection before collecting the child Git object store.
/// Direct GC of a child leaves these refs alone because it has no owner inventory.
pub fn synchronize_pins(
    repo: &ReadonlyRepo,
    owner_objects: &RetainedObjects,
) -> Result<(), SubmoduleError> {
    let git = get_git_backend(repo.store())
        .map_err(|err| SubmoduleError(err.to_string()))?
        .git_repo();
    let references = git
        .references()
        .map_err(|err| SubmoduleError(err.to_string()))?;
    for reference in references
        .prefixed("refs/jj/submodules/")
        .map_err(|err| SubmoduleError(err.to_string()))?
    {
        let reference = reference.map_err(|err| SubmoduleError(err.to_string()))?;
        let target = reference.target();
        let Some(id) = target.try_id() else {
            return Err(SubmoduleError(
                "Symbolic submodule retention reference".into(),
            ));
        };
        if !owner_objects
            .submodule_pins
            .contains(&crate::backend::CommitId::from_bytes(id.as_bytes()))
        {
            reference
                .delete()
                .map_err(|err| SubmoduleError(err.to_string()))?;
        }
    }
    for pin in &owner_objects.submodule_pins {
        if pin.as_bytes().len() == git.object_hash().len_in_bytes()
            && git
                .try_find_object(gix::ObjectId::from_bytes_or_panic(pin.as_bytes()))
                .map_err(|err| SubmoduleError(err.to_string()))?
                .is_some()
        {
            super::retain_commit(repo, pin)?;
        }
    }
    Ok(())
}
