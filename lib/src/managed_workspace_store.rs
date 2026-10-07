// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Workspace registration in the owning repository's metadata transaction.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use jj_core::ref_name::WorkspaceName;
use jj_core::ref_name::WorkspaceNameBuf;
use jj_core::workspace_store::WorkspaceStore;
use jj_core::workspace_store::WorkspaceStoreError;
use jj_local_util::file_util::normalize_path;
use jj_local_util::file_util::path_from_bytes;
use jj_local_util::file_util::path_to_bytes;
use jj_local_util::file_util::relative_path;
use jj_local_util::file_util::slash_path;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::MetadataScope;
use jj_local_util::metadata::ROOT;

/// Root-owned workspace paths and stable identities, without another store file.
#[derive(Debug)]
pub struct ManagedWorkspaceStore {
    repository: PathBuf,
    scope: MetadataScope,
}

impl ManagedWorkspaceStore {
    /// Storage-type marker understood only by owner-aware executables.
    pub const NAME: &str = "owner_workspace_store_v1";

    /// Attaches to an existing owner session without performing I/O.
    pub fn new(repository: PathBuf, scope: MetadataScope) -> Self {
        Self { repository, scope }
    }

    /// Looks up a stable workspace identity; never creates one during a read.
    pub fn workspace_id(
        &self,
        name: &WorkspaceName,
    ) -> Result<Option<Identity>, WorkspaceStoreError> {
        let id: Option<Identity> = self
            .scope
            .record("workspace-identities", name.as_str().as_bytes())
            .map_err(other)?
            .map(|bytes| {
                bytes.as_slice().try_into().map_err(|_| {
                    other(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Invalid owner workspace identity",
                    ))
                })
            })
            .transpose()?;
        if let Some(id) = id
            && (id == ROOT
                || self
                    .scope
                    .record("workspace-names", &id)
                    .map_err(other)?
                    .as_deref()
                    != Some(name.as_str().as_bytes()))
        {
            return Err(other(io::Error::new(
                io::ErrorKind::InvalidData,
                "Inconsistent owner workspace identity",
            )));
        }
        Ok(id)
    }

    /// Resolves the immutable workspace locator back to its current name.
    pub fn workspace_name(&self, id: Identity) -> Result<WorkspaceNameBuf, WorkspaceStoreError> {
        let bytes = self
            .scope
            .record("workspace-names", &id)
            .map_err(other)?
            .ok_or_else(|| {
                other(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Owner workspace is not registered",
                ))
            })?;
        let name: WorkspaceNameBuf = String::from_utf8(bytes).map_err(other)?.into();
        if self.workspace_id(&name)? != Some(id) {
            return Err(other(io::Error::new(
                io::ErrorKind::InvalidData,
                "Inconsistent owner workspace locator",
            )));
        }
        Ok(name)
    }

    /// Stages an identity during registration or migration, preserving existing IDs.
    pub fn ensure_workspace_id(
        &self,
        name: &WorkspaceName,
        preferred: Option<Identity>,
    ) -> Result<Identity, WorkspaceStoreError> {
        if let Some(id) = self.workspace_id(name)? {
            return Ok(id);
        }
        let id = preferred.unwrap_or_else(|| {
            loop {
                let id = rand::random();
                if id != ROOT {
                    break id;
                }
            }
        });
        if id == ROOT {
            return Err(other(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Root is not a workspace identity",
            )));
        }
        if self
            .scope
            .record("workspace-names", &id)
            .map_err(other)?
            .is_some()
        {
            return Err(other(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Workspace identity already registered",
            )));
        }
        self.scope
            .set_record(
                "workspace-identities",
                name.as_str().as_bytes(),
                Some(id.to_vec()),
            )
            .map_err(other)?;
        self.scope
            .set_record(
                "workspace-names",
                &id,
                Some(name.as_str().as_bytes().to_vec()),
            )
            .map_err(other)?;
        Ok(id)
    }
}

impl WorkspaceStore for ManagedWorkspaceStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn add(&self, name: &WorkspaceName, path: &Path) -> Result<(), WorkspaceStoreError> {
        let relative = relative_path(&self.repository, path);
        let relative = if relative.is_relative() {
            slash_path(&relative).into_owned()
        } else {
            relative
        };
        let bytes = path_to_bytes(&relative).map_err(other)?.to_vec();
        self.ensure_workspace_id(name, None)?;
        self.scope
            .set_record("workspace-paths", name.as_str().as_bytes(), Some(bytes))
            .map_err(other)
    }

    fn forget(&self, names: &[&WorkspaceName]) -> Result<(), WorkspaceStoreError> {
        self.forget_paths(names)?;
        for name in names {
            if let Some(id) = self.workspace_id(name)? {
                self.scope
                    .set_record("workspace-names", &id, None)
                    .map_err(other)?;
            }
            self.scope
                .set_record("workspace-identities", name.as_str().as_bytes(), None)
                .map_err(other)?;
        }
        Ok(())
    }

    fn forget_paths(&self, names: &[&WorkspaceName]) -> Result<(), WorkspaceStoreError> {
        for name in names {
            self.scope
                .set_record("workspace-paths", name.as_str().as_bytes(), None)
                .map_err(other)?;
        }
        Ok(())
    }

    fn workspace_paths(&self) -> Result<BTreeMap<WorkspaceNameBuf, PathBuf>, WorkspaceStoreError> {
        self.scope
            .records("workspace-paths", b"")
            .map_err(other)?
            .into_iter()
            .map(|(key, bytes)| {
                let name = String::from_utf8(key).map_err(other)?;
                let path = path_from_bytes(&bytes).map_err(other)?;
                Ok((name.into(), normalize_path(&self.repository.join(path))))
            })
            .collect()
    }

    fn rename(&self, old: &WorkspaceName, new: &WorkspaceName) -> Result<(), WorkspaceStoreError> {
        if old == new {
            return Ok(());
        }
        if self.workspace_id(new)?.is_some() || self.get_workspace_path(new)?.is_some() {
            return Err(other(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Workspace already registered",
            )));
        }
        let id = self.workspace_id(old)?;
        for kind in ["workspace-paths", "workspace-identities"] {
            if let Some(value) = self
                .scope
                .record(kind, old.as_str().as_bytes())
                .map_err(other)?
            {
                self.scope
                    .set_record(kind, new.as_str().as_bytes(), Some(value))
                    .map_err(other)?;
                self.scope
                    .set_record(kind, old.as_str().as_bytes(), None)
                    .map_err(other)?;
            }
        }
        if let Some(id) = id {
            self.scope
                .set_record(
                    "workspace-names",
                    &id,
                    Some(new.as_str().as_bytes().to_vec()),
                )
                .map_err(other)?;
        }
        Ok(())
    }

    fn get_workspace_path(
        &self,
        name: &WorkspaceName,
    ) -> Result<Option<PathBuf>, WorkspaceStoreError> {
        self.scope
            .record("workspace-paths", name.as_str().as_bytes())
            .map_err(other)?
            .map(|bytes| {
                let path = path_from_bytes(&bytes).map_err(other)?;
                Ok(normalize_path(&self.repository.join(path)))
            })
            .transpose()
    }
}

fn other(error: impl std::error::Error + Send + Sync + 'static) -> WorkspaceStoreError {
    WorkspaceStoreError::Other(Box::new(error))
}

#[cfg(test)]
mod tests {
    use jj_local_util::metadata::MetadataStore;

    use super::*;

    #[test]
    fn workspace_moves_preserve_identity_without_rekeying_module_state() -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let database = tempfile::NamedTempFile::new_in(directory.path())?;
        let metadata = MetadataStore::initialize(database.path())?;
        let owner = metadata.session()?;
        let store =
            ManagedWorkspaceStore::new(directory.path().to_owned(), owner.scope(ROOT, ROOT));
        let old = WorkspaceName::new("old");
        let new = WorkspaceName::new("new");
        owner.begin()?;
        store.add(old, &directory.path().join("workspace"))?;
        let id = store.workspace_id(old)?.unwrap();
        let module = owner.scope([1; 16], id);
        module.set_record("checkout", b"", Some(vec![1]))?;
        owner.commit()?;
        owner.begin()?;
        store.rename(old, new)?;
        owner.commit()?;
        assert_eq!(store.workspace_id(old)?, None);
        assert_eq!(store.workspace_id(new)?, Some(id));
        assert_eq!(store.workspace_name(id)?, new);
        assert_eq!(module.record("checkout", b"")?, Some(vec![1]));
        owner.begin()?;
        store.forget_paths(&[new])?;
        owner.commit()?;
        assert_eq!(store.get_workspace_path(new)?, None);
        assert_eq!(store.workspace_id(new)?, Some(id));
        owner.begin()?;
        store.forget(&[new])?;
        owner.commit()?;
        assert_eq!(store.workspace_id(new)?, None);
        Ok(())
    }
}
