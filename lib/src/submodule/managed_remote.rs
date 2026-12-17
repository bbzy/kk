// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Native Git fetches with module bookkeeping owned by the main repository.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Arc;

use jj_local_util::metadata::MetadataScope;
use jj_local_util::metadata::ROOT;

use super::SubmoduleError;
use crate::backend::BackendError;
use crate::backend::CommitId;
use crate::git;
use crate::git_subprocess::GitFetchStatus;
use crate::git_subprocess::GitSubprocessContext;
use crate::object_id::ObjectId as _;
use crate::ref_name::RemoteName;
use crate::store::Store;

/// Fetches module objects without an independent KK repo, index or operation.
pub struct ManagedModuleRemote {
    store: Arc<Store>,
    scope: MetadataScope,
    options: git::GitSubprocessOptions,
}

impl ManagedModuleRemote {
    /// Attaches to an existing native object store and the root publication owner.
    pub fn new(
        store: Arc<Store>,
        scope: MetadataScope,
        options: git::GitSubprocessOptions,
    ) -> Self {
        Self {
            store,
            scope,
            options,
        }
    }

    /// Sets the native origin for a newly registered source. Callers reopen their
    /// store after configuration when they need a fresh Git configuration view.
    pub fn configure_origin(&self, url: &str) -> Result<(), SubmoduleError> {
        let backend = self.backend()?;
        let repository = backend.git_repo();
        if let Ok(remote) = repository.find_remote("origin") {
            if remote
                .url(gix::remote::Direction::Fetch)
                .is_some_and(|existing| existing.to_bstring().as_slice() == url.as_bytes())
            {
                return Ok(());
            }
            return Err(error("Module origin does not match its registered source"));
        }
        git::add_remote_to_store(&self.store, RemoteName::new("origin"), url, None).map_err(error)
    }

    /// Fetches branches and tags, staging their peeled commits in the root DB.
    /// Native Git refs remain compatibility projections in the module's Git store.
    pub async fn fetch(
        &self,
        callback: &mut dyn git::GitSubprocessCallback,
    ) -> Result<Option<CommitId>, SubmoduleError> {
        let waiting = self
            .store
            .progress()
            .stage("Waiting for submodule fetch lock");
        let _fetch = jj_local_util::lock::FileLock::lock(
            self.backend()?.git_repo_path().join("kk-fetch.lock"),
        )
        .map_err(error)?;
        drop(waiting);
        let _fetching = self.store.progress().stage("Fetching submodule");
        let context = self.context()?;
        let references = [
            git::RefSpec::forced("refs/heads/*", "refs/remotes/origin/*"),
            git::RefSpec::forced("refs/tags/*", "refs/tags/*"),
        ];
        match context
            .spawn_fetch(RemoteName::new("origin"), &references, &[], callback, None)
            .map_err(error)?
        {
            GitFetchStatus::Updates(updates) if updates.rejected.is_empty() => {}
            GitFetchStatus::Updates(_) => return Err(error("Module remote rejected fetched refs")),
            GitFetchStatus::NoRemoteRef(reference) => {
                return Err(error(format!("Module remote has no ref {reference}")));
            }
        }
        let fetched = self.stage_native_refs().await?;
        let _prompt = self.store.progress().suspend_terminal();
        let branch = context
            .spawn_remote_show(RemoteName::new("origin"))
            .map_err(error)?;
        Ok(branch
            .and_then(|branch| {
                fetched
                    .get(format!("refs/heads/{}", branch.as_str()).as_bytes())
                    .cloned()
            })
            .map(CommitId::new))
    }

    /// Restores a projection lost with an aborted first registration, reusing
    /// already fetched native objects without contacting the remote again.
    pub async fn recover_local_refs(&self) -> Result<(), SubmoduleError> {
        if !self
            .scope
            .has_latest_records("remote-heads")
            .map_err(error)?
        {
            self.stage_native_refs().await?;
        }
        Ok(())
    }

    async fn stage_native_refs(&self) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, SubmoduleError> {
        let repository = self.backend()?.git_repo();
        let mut fetched = BTreeMap::new();
        for (prefix, source) in [
            ("refs/remotes/origin/", "refs/heads/"),
            ("refs/tags/", "refs/tags/"),
        ] {
            for reference in repository
                .references()
                .map_err(error)?
                .prefixed(prefix)
                .map_err(error)?
            {
                let mut reference = reference.map_err(error)?;
                let suffix = reference
                    .name()
                    .as_bstr()
                    .strip_prefix(prefix.as_bytes())
                    .ok_or_else(|| error("Invalid module remote reference"))?
                    .to_vec();
                let commit = match reference.peel_to_commit() {
                    Ok(commit) => CommitId::from_bytes(commit.id.as_bytes()),
                    Err(_) if prefix == "refs/tags/" => continue,
                    Err(err) => return Err(error(err)),
                };
                self.store.get_commit_async(&commit).await.map_err(error)?;
                let mut key = source.as_bytes().to_vec();
                key.extend(suffix);
                fetched.insert(key, commit.to_bytes());
            }
        }
        let mut previous = self
            .scope
            .latest_records("remote-heads", b"")
            .map_err(error)?
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        for (key, value) in &fetched {
            if previous.remove(key).as_ref() != Some(value) {
                self.scope
                    .set_record("remote-heads", key, Some(value.clone()))
                    .map_err(error)?;
            }
        }
        for key in previous.keys() {
            self.scope
                .set_record("remote-heads", key, None)
                .map_err(error)?;
        }
        Ok(fetched)
    }

    fn projected_ref(&self, key: &[u8]) -> Result<Option<Vec<u8>>, SubmoduleError> {
        Ok(self
            .scope
            .latest_records("remote-heads", key)
            .map_err(error)?
            .into_iter()
            .find_map(|(candidate, value)| (candidate == key).then_some(value)))
    }

    /// Recovers a missing linear patch baseline for an explicitly requested pin.
    pub fn repair_patch(&self, pin: &CommitId) -> Result<(), SubmoduleError> {
        let _repair = self
            .store
            .progress()
            .stage("Repairing submodule parent patch");
        crate::bundle::snapshot::repair_module_patch(
            self.backend()?,
            pin,
            Some((&self.context()?, self.store.progress())),
        )
        .map_err(error)
    }

    /// Resolves a full Git ID or an origin branch/tag using the existing command's
    /// disambiguation rules. Missing unadvertised commits are fetched by exact ID.
    pub async fn resolve_revision(
        &self,
        revision: &str,
        callback: &mut dyn git::GitSubprocessCallback,
    ) -> Result<CommitId, SubmoduleError> {
        self.backend()?;
        if let Some(id) = CommitId::try_from_hex(revision)
            .filter(|id| id.as_bytes().len() == self.store.commit_id_length())
        {
            if &id == self.store.root_commit_id() {
                return Err(error("A submodule pin must be a non-root Git commit"));
            }
            match self.store.get_commit_async(&id).await {
                Ok(_) => {
                    self.recover_local_refs().await?;
                    return Ok(id);
                }
                Err(BackendError::ObjectNotFound { .. }) => {}
                Err(err) => return Err(error(err)),
            }
            let waiting = self
                .store
                .progress()
                .stage("Waiting for submodule fetch lock");
            let _fetch = jj_local_util::lock::FileLock::lock(
                self.backend()?.git_repo_path().join("kk-fetch.lock"),
            )
            .map_err(error)?;
            drop(waiting);
            let _fetching = self.store.progress().stage("Fetching submodule");
            let reference =
                git::RefSpec::forced(id.hex(), format!("refs/jj/submodules/{}", id.hex()));
            match self
                .context()?
                .spawn_fetch(RemoteName::new("origin"), &[reference], &[], callback, None)
                .map_err(error)?
            {
                GitFetchStatus::Updates(updates) if updates.rejected.is_empty() => {}
                _ => {
                    return Err(error(format!(
                        "Module remote does not provide commit {}",
                        id.hex()
                    )));
                }
            }
            self.store.get_commit_async(&id).await.map_err(error)?;
            return Ok(id);
        }
        self.fetch(callback).await?;
        let branch = if revision.starts_with("refs/tags/") {
            None
        } else {
            self.projected_ref(
                format!(
                    "refs/heads/{}",
                    revision.strip_prefix("refs/heads/").unwrap_or(revision)
                )
                .as_bytes(),
            )
            .map_err(error)?
        };
        let tag = if revision.starts_with("refs/heads/") {
            None
        } else {
            self.projected_ref(
                format!(
                    "refs/tags/{}",
                    revision.strip_prefix("refs/tags/").unwrap_or(revision)
                )
                .as_bytes(),
            )
            .map_err(error)?
        };
        match (branch, tag) {
            (Some(_), Some(_)) => Err(error(format!(
                "Ambiguous submodule revision {revision}; use refs/heads/{revision} or refs/tags/{revision}"
            ))),
            (Some(id), None) | (None, Some(id)) => self.commit_id(id),
            _ => Err(error(format!(
                "No origin branch or tag named {revision}; alternatively specify a full Git commit ID"
            ))),
        }
    }

    /// Conservatively checks publication without creating a module index.
    pub async fn is_published(&self, id: &CommitId) -> Result<bool, SubmoduleError> {
        self.backend()?;
        if id == self.store.root_commit_id() {
            return Ok(true);
        }
        if id.as_bytes().len() != self.store.commit_id_length() {
            return Err(error("Invalid module commit ID"));
        }
        let mut pending = self
            .scope
            .latest_records("remote-heads", b"")
            .map_err(error)?
            .into_iter()
            .map(|(_, bytes)| self.commit_id(bytes))
            .collect::<Result<Vec<_>, _>>()?;
        let mut visited = HashSet::new();
        while let Some(current) = pending.pop() {
            if &current == id {
                return Ok(true);
            }
            if !visited.insert(current.clone()) {
                continue;
            }
            let commit = self.store.get_commit_async(&current).await.map_err(error)?;
            pending.extend(commit.parent_ids().iter().cloned());
        }
        Ok(false)
    }

    fn backend(&self) -> Result<&crate::git_backend::GitBackend, SubmoduleError> {
        let backend = git::get_git_backend(&self.store).map_err(error)?;
        if self.scope.workspace_id() != ROOT || !backend.is_managed_by(&self.scope) {
            return Err(error(
                "Module remote metadata must share its repository publication owner",
            ));
        }
        Ok(backend)
    }

    fn commit_id(&self, bytes: Vec<u8>) -> Result<CommitId, SubmoduleError> {
        if bytes.len() != self.store.commit_id_length() || bytes.iter().all(|byte| *byte == 0) {
            return Err(error("Invalid module remote commit ID"));
        }
        Ok(CommitId::new(bytes))
    }

    fn context(&self) -> Result<GitSubprocessContext, SubmoduleError> {
        Ok(GitSubprocessContext::from_git_backend(
            self.backend()?,
            self.options.clone(),
        ))
    }
}

fn error(err: impl std::fmt::Display) -> SubmoduleError {
    SubmoduleError(format!("Managed module remote: {err}"))
}
