// Copyright 2026 The Jujutsu Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Contains the implementation of a simple file-based `WorkspaceStore`.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;

use jj_core::backend::BackendInitError;
use jj_core::backend::BackendLoadError;
use jj_core::ref_name::WorkspaceName;
use jj_core::workspace_store::WorkspaceStore;
use jj_core::workspace_store::WorkspaceStoreError;
use jj_local_util::file_util::BadPathEncoding;
use jj_local_util::file_util::IoResultExt as _;
use jj_local_util::file_util::PathError;
use jj_local_util::file_util::new_temp_file_with_default_permissions;
use jj_local_util::file_util::normalize_path;
use jj_local_util::file_util::path_from_bytes;
use jj_local_util::file_util::path_to_bytes;
use jj_local_util::file_util::persist_temp_file;
use jj_local_util::file_util::relative_path;
use jj_local_util::file_util::slash_path;
use jj_local_util::lock::FileLock;
use jj_local_util::lock::FileLockError;
use prost::Message as _;
use thiserror::Error;

use crate::protos::simple_workspace_store;
use jj_core::ref_name::WorkspaceNameBuf;

/// Errors specific to the `SimpleWorkspaceStore` implementation.
#[derive(Error, Debug)]
pub enum SimpleWorkspaceStoreError {
    /// An I/O error related to a file path.
    #[error(transparent)]
    Path(#[from] PathError),
    /// An error occurred while trying to lock the workspace store.
    #[error("Failed to lock workspace store")]
    Lock(#[from] FileLockError),
    /// An error occurred while decoding Protobuf data.
    #[error(transparent)]
    ProstDecode(#[from] prost::DecodeError),
    /// An error occurred due to bad path encoding.
    #[error(transparent)]
    BadPathEncoding(#[from] BadPathEncoding),
}

impl From<SimpleWorkspaceStoreError> for WorkspaceStoreError {
    fn from(err: SimpleWorkspaceStoreError) -> Self {
        Self::Other(Box::new(err))
    }
}

/// A simple file-based implementation of `WorkspaceStore`.
#[derive(Debug)]
pub struct SimpleWorkspaceStore {
    store_dir: PathBuf,
    store_file: PathBuf,
    lock_file: PathBuf,
}

impl SimpleWorkspaceStore {
    /// The name of this WorkspaceStore implementation.
    pub const NAME: &str = "simple_workspace_store";

    fn new(store_dir: &Path) -> Self {
        let store_dir = store_dir.to_path_buf();
        let store_file = store_dir.join("index");
        let lock_file = store_file.with_extension("lock");
        Self {
            store_dir,
            store_file,
            lock_file,
        }
    }

    fn submodule_namespace_path(&self, name: &WorkspaceName) -> PathBuf {
        let key = crate::content_hash::blake2b_hash(name.as_str());
        self.repo_path()
            .join("workspace_store/submodule_namespaces")
            .join(crate::hex_util::encode_hex(&key))
    }

    /// Gets or creates the stable submodule namespace for a registered workspace.
    pub fn submodule_namespace(
        &self,
        name: &WorkspaceName,
        preferred: Option<&str>,
    ) -> Result<String, WorkspaceStoreError> {
        let _lock = self.lock().map_err(SimpleWorkspaceStoreError::Lock)?;
        let path = self.submodule_namespace_path(name);
        match fs::read_to_string(&path) {
            Ok(id) => return Ok(id),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(
                    SimpleWorkspaceStoreError::Path(PathError { path, source: err }).into(),
                );
            }
        }
        let id = preferred
            .map(str::to_owned)
            .unwrap_or_else(|| crate::hex_util::encode_hex(&rand::random::<[u8; 16]>()));
        let directory = path.parent().expect("namespace has parent");
        fs::create_dir_all(directory)
            .context(directory)
            .map_err(SimpleWorkspaceStoreError::Path)?;
        fs::write(&path, &id)
            .context(&path)
            .map_err(SimpleWorkspaceStoreError::Path)?;
        Ok(id)
    }

    /// Lists registered workspace names and repository-relative paths.
    pub fn entries(&self) -> Result<Vec<(WorkspaceNameBuf, PathBuf)>, WorkspaceStoreError> {
        self.read_store()?
            .workspaces
            .into_iter()
            .map(|workspace| {
                let path = path_from_bytes(&workspace.path)
                    .map_err(SimpleWorkspaceStoreError::BadPathEncoding)?;
                Ok((workspace.name.into(), path.to_owned()))
            })
            .collect()
    }

    /// Loads the workspace store from the given store path and repo.
    pub fn load(store_dir: &Path) -> Result<Self, BackendLoadError> {
        let store = Self::new(store_dir);
        if !store.store_file.exists() {
            // TODO: Remove this in jj 0.57+: older repos do not have a workspace store index so we initialize it here.
            store.initialize().map_err(BackendLoadError::new)?;
        }
        Ok(store)
    }

    /// Initializes this SimpleWorkspaceStore with an empty index.
    pub fn init(store_dir: &Path) -> Result<Self, BackendInitError> {
        let store = Self::new(store_dir);
        store.initialize()?;
        Ok(store)
    }

    fn initialize(&self) -> Result<(), BackendInitError> {
        let _lock = self.lock().map_err(BackendInitError::new)?;
        self.write_store(simple_workspace_store::Workspaces::default())
            .map_err(BackendInitError::new)?;
        Ok(())
    }

    fn repo_path(&self) -> &Path {
        self.store_dir
            .parent()
            .expect("store_dir must be under the repo_path")
    }

    fn lock(&self) -> Result<FileLock, FileLockError> {
        FileLock::lock(self.lock_file.clone())
    }

    fn read_store(&self) -> Result<simple_workspace_store::Workspaces, SimpleWorkspaceStoreError> {
        let workspace_data = fs::read(&self.store_file).context(&self.store_file)?;

        let workspaces_proto = simple_workspace_store::Workspaces::decode(&*workspace_data)?;

        Ok(workspaces_proto)
    }

    fn write_store(
        &self,
        workspaces_proto: simple_workspace_store::Workspaces,
    ) -> Result<(), SimpleWorkspaceStoreError> {
        // We had created the store dir in load(), so parent() must exist.
        let store_file_parent = self.store_file.parent().unwrap();
        let temp_file =
            new_temp_file_with_default_permissions(store_file_parent).context(store_file_parent)?;

        temp_file
            .as_file()
            .write_all(&workspaces_proto.encode_to_vec())
            .context(temp_file.path())?;

        persist_temp_file(temp_file, &self.store_file).context(&self.store_file)?;

        Ok(())
    }
}

impl WorkspaceStore for SimpleWorkspaceStore {
    fn name(&self) -> &str {
        Self::NAME
    }

    fn add(&self, workspace_name: &WorkspaceName, path: &Path) -> Result<(), WorkspaceStoreError> {
        let _lock = self.lock().map_err(SimpleWorkspaceStoreError::Lock)?;

        let mut workspaces_proto = self.read_store()?;

        // Delete any existing entry with the same name
        workspaces_proto
            .workspaces
            .retain(|w| w.name.as_str() != workspace_name.as_str());

        let path_to_store = relative_path(self.repo_path(), path);
        let path_to_store = if path_to_store.is_relative() {
            slash_path(&path_to_store).into_owned()
        } else {
            path_to_store
        };
        workspaces_proto
            .workspaces
            .push(simple_workspace_store::Workspace {
                name: workspace_name.as_str().to_string(),
                path: path_to_bytes(&path_to_store)
                    .map_err(SimpleWorkspaceStoreError::BadPathEncoding)?
                    .to_owned(),
            });

        self.write_store(workspaces_proto)?;

        Ok(())
    }

    fn forget(&self, workspace_names: &[&WorkspaceName]) -> Result<(), WorkspaceStoreError> {
        let _lock = self.lock().map_err(SimpleWorkspaceStoreError::Lock)?;

        let mut workspaces_proto = self.read_store()?;

        workspaces_proto.workspaces.retain(|w| {
            !workspace_names
                .iter()
                .any(|name| w.name.as_str() == name.as_str())
        });

        self.write_store(workspaces_proto)?;
        for name in workspace_names {
            let path = self.submodule_namespace_path(name);
            match fs::remove_file(&path) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(
                        SimpleWorkspaceStoreError::Path(PathError { path, source: err }).into(),
                    );
                }
            }
        }

        Ok(())
    }

    fn workspace_paths(&self) -> Result<BTreeMap<WorkspaceNameBuf, PathBuf>, WorkspaceStoreError> {
        Ok(self
            .entries()?
            .into_iter()
            .map(|(name, path)| (name, normalize_path(&self.repo_path().join(path))))
            .collect())
    }

    fn forget_paths(&self, workspace_names: &[&WorkspaceName]) -> Result<(), WorkspaceStoreError> {
        let _lock = self.lock().map_err(SimpleWorkspaceStoreError::Lock)?;
        let mut workspaces = self.read_store()?;
        workspaces.workspaces.retain(|workspace| {
            !workspace_names
                .iter()
                .any(|name| name.as_str() == workspace.name)
        });
        self.write_store(workspaces)?;
        Ok(())
    }

    fn rename(
        &self,
        old_name: &WorkspaceName,
        new_name: &WorkspaceName,
    ) -> Result<(), WorkspaceStoreError> {
        let _lock = self.lock().map_err(SimpleWorkspaceStoreError::Lock)?;

        let mut workspaces_proto = self.read_store()?;

        for workspace in &mut workspaces_proto.workspaces {
            if workspace.name.as_str() == old_name.as_str() {
                workspace.name = new_name.as_str().to_string();
            }
        }

        self.write_store(workspaces_proto)?;

        let old_namespace = self.submodule_namespace_path(old_name);
        if old_namespace.exists() {
            fs::rename(&old_namespace, self.submodule_namespace_path(new_name))
                .context(&old_namespace)
                .map_err(SimpleWorkspaceStoreError::Path)?;
        }

        Ok(())
    }

    fn get_workspace_path(
        &self,
        workspace_name: &WorkspaceName,
    ) -> Result<Option<PathBuf>, WorkspaceStoreError> {
        let workspaces = self.read_store()?.workspaces;
        let Some(w) = workspaces
            .iter()
            .find(|w| w.name.as_str() == workspace_name.as_str())
        else {
            return Ok(None);
        };

        let path = path_from_bytes(&w.path).map_err(SimpleWorkspaceStoreError::BadPathEncoding)?;
        // Resolve ".." components literally and convert to native separators
        Ok(Some(normalize_path(&self.repo_path().join(path))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_forget_paths_preserves_namespaces_and_other_paths() {
        let temp = tempfile::tempdir().unwrap();
        let store_dir = temp.path().join("workspace_store");
        fs::create_dir(&store_dir).unwrap();
        let store = SimpleWorkspaceStore::init(&store_dir).unwrap();
        let removed = WorkspaceNameBuf::from("removed");
        let retained = WorkspaceNameBuf::from("retained");
        let path = temp.path().join("retained");
        store.add(&removed, &temp.path().join("removed")).unwrap();
        store.add(&retained, &path).unwrap();
        let namespace = store.submodule_namespace(&removed, None).unwrap();
        store.forget_paths(&[&removed]).unwrap();
        assert_eq!(
            store.workspace_paths().unwrap(),
            BTreeMap::from([(retained, path)])
        );
        assert_eq!(
            store.submodule_namespace(&removed, None).unwrap(),
            namespace
        );
        store.forget_paths(&[&removed]).unwrap();
        assert!(store.get_workspace_path(&removed).unwrap().is_none());
    }

    #[test]
    fn test_forget_paths_failed_write_can_retry() {
        let temp = tempfile::tempdir().unwrap();
        let store_dir = temp.path().join("workspace_store");
        fs::create_dir(&store_dir).unwrap();
        let store = SimpleWorkspaceStore::init(&store_dir).unwrap();
        let name = WorkspaceNameBuf::from("missing");
        store.add(&name, &temp.path().join("missing")).unwrap();
        // Atomic replacement must fail without losing the saved table when
        // the destination has unexpectedly become a directory.
        let workspaces = store.read_store().unwrap();
        let original = fs::read(&store.store_file).unwrap();
        fs::remove_file(&store.store_file).unwrap();
        fs::create_dir(&store.store_file).unwrap();
        assert!(store.write_store(workspaces).is_err());
        fs::remove_dir(&store.store_file).unwrap();
        fs::write(&store.store_file, original).unwrap();
        assert!(store.get_workspace_path(&name).unwrap().is_some());
        store.forget_paths(&[&name]).unwrap();
        assert!(store.get_workspace_path(&name).unwrap().is_none());
    }
}
