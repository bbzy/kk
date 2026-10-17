// Copyright 2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

//! Validates and repairs an existing workspace without reading working files.

use std::fs;
use std::io;
use std::io::Write as _;
use std::path::PathBuf;

use tempfile::NamedTempFile;
use thiserror::Error;

use crate::backend::BackendError;
use crate::commit::Commit;
use crate::file_util;
use crate::file_util::BadPathEncoding;
use crate::file_util::IoResultExt as _;
use crate::file_util::PathError;
use crate::op_store::OpStoreError;
use crate::op_store::OperationId;
use crate::ref_name::WorkspaceNameBuf;
use crate::repo::ReadonlyRepo;
use crate::repo::Repo as _;
use crate::working_copy::LockedWorkingCopy;
use crate::working_copy::WorkingCopyStateError;
use crate::workspace::Workspace;

/// An error while validating or repairing workspace metadata.
#[derive(Debug, Error)]
pub enum WorkspaceRepairError {
    /// The recorded operation cannot establish membership in the selected repo.
    #[error("Cannot read the working copy's recorded operation in the selected repository")]
    Operation(#[from] OpStoreError),
    /// The recorded operation does not contain this workspace.
    #[error("The recorded operation does not contain workspace '{}'", .0.as_symbol())]
    MissingWorkspace(WorkspaceNameBuf),
    /// The checkout baseline does not match its recorded commit.
    #[error("The working-copy tree does not match its recorded commit")]
    TreeMismatch,
    /// The working copy changed while acquiring its lock.
    #[error("The working-copy state changed; retry workspace repair")]
    ConcurrentChange,
    /// Repository directories and symbolic links cannot be replaced by pointers.
    #[error("Cannot replace repository metadata at '{0}' with a pointer")]
    ProtectedRepoPath(PathBuf),
    /// The relative pointer cannot be encoded on this platform.
    #[error("Repository pointer cannot be encoded")]
    EncodeRepoPath(#[from] BadPathEncoding),
    /// A filesystem error.
    #[error(transparent)]
    Path(#[from] PathError),
    /// A working-copy metadata error.
    #[error(transparent)]
    WorkingCopy(#[from] WorkingCopyStateError),
    /// A commit could not be read.
    #[error(transparent)]
    Backend(#[from] BackendError),
}

/// A validated repair holding the working-copy lock until completion.
pub struct WorkspaceRepair {
    workspace: Workspace,
    locked_wc: Box<dyn LockedWorkingCopy>,
    recorded_commit: Commit,
    pointer_contents: Option<Vec<u8>>,
}

impl WorkspaceRepair {
    /// Validates identity and the checkout baseline before preparing any writes.
    ///
    /// The caller must hold the repository's exclusive maintenance lock and
    /// check for conflicting workspace registrations before applying repairs.
    pub async fn prepare(
        workspace: Workspace,
        repo: &ReadonlyRepo,
    ) -> Result<Self, WorkspaceRepairError> {
        let locked_wc = workspace.working_copy().start_mutation().await?;
        if locked_wc.old_operation_id() != workspace.working_copy().operation_id() {
            return Err(WorkspaceRepairError::ConcurrentChange);
        }
        let operation = repo
            .loader()
            .load_operation(locked_wc.old_operation_id())
            .await?;
        let view = operation.view().await?;
        let name = workspace.workspace_name();
        let commit_id = view
            .get_wc_commit_id(name)
            .ok_or_else(|| WorkspaceRepairError::MissingWorkspace(name.to_owned()))?;
        let recorded_commit = repo.store().get_commit_async(commit_id).await?;
        if recorded_commit.tree().tree_ids_and_labels()
            != locked_wc.old_tree().tree_ids_and_labels()
        {
            return Err(WorkspaceRepairError::TreeMismatch);
        }

        let pointer = workspace.metadata_dir().join("repo");
        let pointer_contents = match fs::symlink_metadata(&pointer) {
            Ok(metadata) if metadata.is_dir() => {
                if dunce::canonicalize(&pointer).context(&pointer)? != workspace.repo_path() {
                    return Err(WorkspaceRepairError::ProtectedRepoPath(pointer));
                }
                None
            }
            Ok(metadata) if metadata.is_file() => {
                let contents = fs::read(&pointer).context(&pointer)?;
                let resolved = file_util::path_from_bytes(&contents)
                    .ok()
                    .map(|path| dunce::canonicalize(workspace.metadata_dir().join(path)))
                    .transpose();
                match resolved {
                    Ok(Some(path)) if path == workspace.repo_path() => None,
                    Err(err)
                        if !matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        return Err(PathError {
                            path: pointer,
                            source: err,
                        }
                        .into());
                    }
                    _ => Some(Self::relative_pointer(&workspace)?),
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                Some(Self::relative_pointer(&workspace)?)
            }
            Err(source) => {
                return Err(PathError {
                    path: pointer,
                    source,
                }
                .into());
            }
            Ok(_) => return Err(WorkspaceRepairError::ProtectedRepoPath(pointer)),
        };

        Ok(Self {
            workspace,
            locked_wc,
            recorded_commit,
            pointer_contents,
        })
    }

    fn relative_pointer(workspace: &Workspace) -> Result<Vec<u8>, BadPathEncoding> {
        let path = file_util::relative_path(workspace.metadata_dir(), workspace.repo_path());
        let path = if path.is_relative() {
            file_util::slash_path(&path).into_owned()
        } else {
            path
        };
        Ok(file_util::path_to_bytes(&path)?.to_owned())
    }

    /// Returns the workspace whose metadata is being repaired.
    pub fn workspace(&self) -> &Workspace {
        &self.workspace
    }

    /// Returns the original working-copy commit, including abandoned commits.
    pub fn recorded_commit(&self) -> &Commit {
        &self.recorded_commit
    }

    /// Whether the repository pointer needs to be replaced.
    pub fn needs_pointer_update(&self) -> bool {
        self.pointer_contents.is_some()
    }

    /// Atomically replaces a broken pointer after registration has succeeded.
    pub fn update_repo_pointer(&self) -> Result<(), WorkspaceRepairError> {
        if let Some(contents) = &self.pointer_contents {
            let path = self.workspace.metadata_dir().join("repo");
            let mut temp = NamedTempFile::new_in(self.workspace.metadata_dir())
                .context(self.workspace.metadata_dir())?;
            temp.write_all(contents).context(temp.path())?;
            file_util::persist_temp_file(temp, &path).context(&path)?;
        }
        Ok(())
    }

    /// Records a restored registration's operation without changing tree state.
    pub async fn finish(self, operation_id: OperationId) -> Result<(), WorkingCopyStateError> {
        self.locked_wc.finish(operation_id).await?;
        Ok(())
    }
}
