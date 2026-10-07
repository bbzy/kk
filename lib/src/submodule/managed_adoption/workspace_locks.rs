// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Physical exclusion for the registered workspaces of a frozen source owner.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use jj_local_util::file_util::FileIdentity;
use jj_local_util::file_util::path_from_bytes;
use jj_local_util::lock::FileLock;
use jj_local_util::metadata::Identity;

use super::inventory::SourceWorkspace;
use crate::local_working_copy::LocalWorkingCopy;

/// Original directory identities, retained until the coordinator journals moves.
pub struct WorkspaceDirectory {
    /// Source namespace, before translation to the destination owner.
    pub workspace: Identity,
    /// Canonical original worktree location.
    pub root: PathBuf,
    metadata: Identity,
    state: Identity,
}

/// Guards both CLI work and direct working-copy mutations without waiting on
/// a writer that might itself be waiting for the frozen source owner.
pub struct WorkspaceLocks {
    repository: PathBuf,
    directories: Vec<WorkspaceDirectory>,
    _locks: Vec<FileLock>,
}

impl WorkspaceLocks {
    /// The source handoff must already exclude metadata publication. Busy aliases
    /// fail without waiting, so the coordinator can cancel the unpublished gate.
    /// Inherited module aliases have separate locators and are handled separately;
    /// this inventories registered root workspaces with physical paths.
    pub fn acquire(repository: &Path, workspaces: &[SourceWorkspace]) -> io::Result<Self> {
        if fs::canonicalize(repository)? != repository {
            return Err(invalid("Source repository path is not canonical"));
        }
        let mut paths = BTreeSet::new();
        let mut directories = Vec::new();
        for workspace in workspaces {
            let Some(root) = &workspace.path else {
                continue;
            };
            if workspace.checkout.is_none() || !paths.insert(root.clone()) {
                return Err(invalid(
                    "Source workspace path is duplicate or has no checkout",
                ));
            }
            directories.push(inspect(repository, workspace.id, root)?);
        }
        directories.sort_by(|a, b| a.root.cmp(&b.root));
        let mut locks = Vec::new();
        for directory in &directories {
            for name in ["owner-command.lock", "working_copy.lock"] {
                let path = directory.root.join(".kk/working_copy").join(name);
                if fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.is_file()) {
                    return Err(invalid("Source workspace lock is not a regular file"));
                }
                locks.push(
                    FileLock::try_lock(path)
                        .map_err(io::Error::other)?
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::WouldBlock, "Source workspace is busy")
                        })?,
                );
            }
        }
        let result = Self {
            repository: repository.to_owned(),
            directories,
            _locks: locks,
        };
        result.revalidate()?;
        Ok(result)
    }

    /// Physical metadata directories to preserve or retire in the durable plan.
    pub fn directories(&self) -> &[WorkspaceDirectory] {
        &self.directories
    }

    /// Detects replacement or locator changes before preparing physical moves.
    pub fn revalidate(&self) -> io::Result<()> {
        for directory in &self.directories {
            let current = inspect(&self.repository, directory.workspace, &directory.root)?;
            if current.metadata != directory.metadata || current.state != directory.state {
                return Err(invalid("Source workspace metadata was replaced"));
            }
        }
        Ok(())
    }
}

fn inspect(repository: &Path, workspace: Identity, root: &Path) -> io::Result<WorkspaceDirectory> {
    if fs::canonicalize(root)? != root {
        return Err(invalid("Source workspace path is not canonical"));
    }
    let metadata = root.join(".kk");
    let state = metadata.join("working_copy");
    let metadata_id = directory_identity(&metadata)?;
    let state_id = directory_identity(&state)?;
    let pointer = metadata.join("repo");
    let kind = fs::symlink_metadata(&pointer)?.file_type();
    let target = if kind.is_dir() {
        pointer
    } else if kind.is_file() {
        metadata.join(path_from_bytes(&fs::read(&pointer)?).map_err(io::Error::other)?)
    } else {
        return Err(invalid(
            "Source repository locator is not a regular file or directory",
        ));
    };
    if fs::canonicalize(target)? != repository {
        return Err(invalid("Source workspace points to another repository"));
    }
    for name in ["type", "owner"] {
        if !fs::symlink_metadata(state.join(name))?.is_file() {
            return Err(invalid("Source workspace locator is not a regular file"));
        }
    }
    if fs::read_to_string(state.join("type"))?.trim() != LocalWorkingCopy::MANAGED_NAME
        || fs::read(state.join("owner"))? != workspace
    {
        return Err(invalid(
            "Source workspace type or identity disagrees with registry",
        ));
    }
    Ok(WorkspaceDirectory {
        workspace,
        root: root.to_owned(),
        metadata: metadata_id,
        state: state_id,
    })
}

fn directory_identity(path: &Path) -> io::Result<Identity> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(invalid("Source metadata path is not a directory"));
    }
    FileIdentity::from_symlink_path(path)?.persistent_id()
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::CommitId;
    use crate::op_store::OperationId;
    use crate::submodule::managed_adoption::inventory::SourceCheckout;

    fn fixture(root: &Path) -> io::Result<(PathBuf, Vec<SourceWorkspace>)> {
        let repository = root.join("primary/.kk/repo");
        fs::create_dir_all(&repository)?;
        let mut workspaces = Vec::new();
        for (name, id) in [("primary", [1; 16]), ("alias", [2; 16])] {
            let disk = root.join(name);
            let state = disk.join(".kk/working_copy");
            fs::create_dir_all(&state)?;
            if name == "alias" {
                fs::write(disk.join(".kk/repo"), b"../../primary/.kk/repo")?;
            }
            fs::write(state.join("type"), LocalWorkingCopy::MANAGED_NAME)?;
            fs::write(state.join("owner"), id)?;
            fs::write(disk.join("dirty"), b"not snapshotted")?;
            fs::write(disk.join(".kk/config.toml"), b"test.value = 123\n")?;
            workspaces.push(SourceWorkspace {
                id,
                name: name.into(),
                path: Some(disk),
                checkout: Some(SourceCheckout {
                    operation: OperationId::new(vec![3; 64]),
                    commit: CommitId::new(vec![4; 20]),
                }),
            });
        }
        Ok((repository, workspaces))
    }

    #[test]
    fn locks_aliases_without_touching_dirty_files_and_detects_replacement() -> testutils::TestResult
    {
        let directory = testutils::new_temp_dir();
        let (repository, workspaces) = fixture(directory.path())?;
        let locks = WorkspaceLocks::acquire(&repository, &workspaces)?;
        assert_eq!(locks.directories().len(), 2);
        for entry in locks.directories() {
            assert_eq!(fs::read(entry.root.join("dirty"))?, b"not snapshotted");
            assert_eq!(
                fs::read(entry.root.join(".kk/config.toml"))?,
                b"test.value = 123\n"
            );
            assert!(
                FileLock::try_lock(entry.root.join(".kk/working_copy/working_copy.lock"))?
                    .is_none()
            );
        }
        locks.revalidate()?;
        let state = directory.path().join("alias/.kk/working_copy");
        fs::rename(&state, directory.path().join("old-state"))?;
        fs::create_dir(&state)?;
        fs::write(state.join("type"), LocalWorkingCopy::MANAGED_NAME)?;
        fs::write(state.join("owner"), [2; 16])?;
        assert!(locks.revalidate().is_err());
        Ok(())
    }

    #[test]
    fn busy_alias_and_inconsistent_locator_reject_without_waiting() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let (repository, workspaces) = fixture(directory.path())?;
        let busy = FileLock::lock(
            directory
                .path()
                .join("primary/.kk/working_copy/working_copy.lock"),
        )?;
        let error = WorkspaceLocks::acquire(&repository, &workspaces)
            .err()
            .unwrap();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        // The earlier alias lock must be released when the later primary is busy.
        assert!(
            FileLock::try_lock(
                directory
                    .path()
                    .join("alias/.kk/working_copy/owner-command.lock")
            )?
            .is_some()
        );
        drop(busy);
        let locks = WorkspaceLocks::acquire(&repository, &workspaces)?;
        drop(locks);
        fs::write(
            directory.path().join("alias/.kk/working_copy/owner"),
            [9; 16],
        )?;
        assert!(WorkspaceLocks::acquire(&repository, &workspaces).is_err());
        Ok(())
    }
}
