// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Lossless retirement of old workspace metadata after native-store transfer.

use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use jj_local_util::file_util::FileIdentity;
use jj_local_util::file_util::path_from_bytes;
use jj_local_util::file_util::path_to_bytes;
use jj_local_util::lock::FileLock;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::ROOT;
use serde::Deserialize;
use serde::Serialize;

use super::workspace_locks::WorkspaceLocks;
use crate::submodule::managed_filesystem;
use crate::submodule::managed_filesystem::DirectoryMove;

/// Old files remain under the destination owner for recovery and later cleanup.
/// They are never loaded as independent active KK repositories after publication.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetadataRetirement {
    root: Vec<u8>,
    destination: Vec<u8>,
    destination_identity: Identity,
    token: Identity,
    source_repository: Vec<u8>,
    retired_repository: Vec<u8>,
    moves: Vec<DirectoryMove>,
}

impl MetadataRetirement {
    /// Inventory must remain locked through durable journal preparation and moves.
    /// This creates only empty destination parent directories. Whole .kk trees
    /// preserve unknown configuration, caches and locks without rewriting files.
    pub fn prepare(
        source: &Path,
        destination: &Path,
        token: Identity,
        workspaces: &WorkspaceLocks,
    ) -> io::Result<Self> {
        if token == ROOT
            || fs::canonicalize(source)? != source
            || fs::canonicalize(destination)? != destination
            || source == destination
        {
            return Err(invalid("Invalid source retirement identity or path"));
        }
        workspaces.revalidate()?;
        let root = source
            .ancestors()
            .last()
            .ok_or_else(|| invalid("Missing filesystem root"))?;
        if destination.ancestors().last() != Some(root) {
            return Err(invalid("Retirement requires one filesystem root"));
        }
        let archive = archive_path(destination, token);
        create_parents(destination, &archive)?;
        let mut pairs = Vec::new();
        let mut retired_repository = None;
        for workspace in workspaces.directories() {
            let from = workspace.root.join(".kk");
            let to = archive.join(crate::hex_util::encode_hex(&workspace.workspace));
            if let Ok(suffix) = source.strip_prefix(&from) {
                retired_repository = Some(to.join(suffix));
            }
            pairs.push((from, to));
        }
        // A forgotten physical owner workspace can still hold the repository
        // used by a registered alias; retain that repository independently.
        let retired_repository = retired_repository.unwrap_or_else(|| {
            let to = archive.join("repository");
            pairs.push((source.to_owned(), to.clone()));
            to
        });
        let mut relative = Vec::new();
        for (from, to) in pairs {
            if destination.starts_with(&from) {
                return Err(invalid("Cannot retire the destination owner itself"));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                if fs::metadata(&from)?.dev() != fs::metadata(&archive)?.dev() {
                    return Err(invalid(
                        "Metadata retirement cannot rename across filesystems",
                    ));
                }
            }
            relative.push((
                from.strip_prefix(root)
                    .map_err(io::Error::other)?
                    .to_owned(),
                to.strip_prefix(root).map_err(io::Error::other)?.to_owned(),
            ));
        }
        let moves = managed_filesystem::prepare_directory_moves(root, &relative)?;
        Ok(Self {
            root: path_to_bytes(root).map_err(io::Error::other)?.to_vec(),
            destination: path_to_bytes(destination)
                .map_err(io::Error::other)?
                .to_vec(),
            destination_identity: FileIdentity::from_symlink_path(destination)?.persistent_id()?,
            token,
            source_repository: path_to_bytes(source).map_err(io::Error::other)?.to_vec(),
            retired_repository: path_to_bytes(&retired_repository)
                .map_err(io::Error::other)?
                .to_vec(),
            moves,
        })
    }

    /// Validates journal bounds and the old-to-retired repository mapping.
    pub fn validate(&self) -> io::Result<()> {
        let root = path_from_bytes(&self.root).map_err(io::Error::other)?;
        let destination = path_from_bytes(&self.destination).map_err(io::Error::other)?;
        let source = path_from_bytes(&self.source_repository).map_err(io::Error::other)?;
        let retired = self.retired_repository()?;
        if self.token == ROOT
            || self.moves.is_empty()
            || source == destination
            || destination.ancestors().last() != Some(root)
            || !fs::symlink_metadata(destination)?.is_dir()
            || FileIdentity::from_symlink_path(destination)?.persistent_id()?
                != self.destination_identity
        {
            return Err(invalid("Retirement destination changed"));
        }
        managed_filesystem::validate_directory_moves(root, &self.moves)?;
        let archive = archive_path(destination, self.token);
        let mut mapped = None;
        for (to, from) in managed_filesystem::directory_move_sources(root, &self.moves)? {
            if to.parent() != Some(archive.as_path())
                || destination.starts_with(&from)
                || (from.file_name() != Some(std::ffi::OsStr::new(".kk")) && from != source)
            {
                return Err(invalid("Invalid metadata retirement move"));
            }
            if let Ok(suffix) = source.strip_prefix(&from) {
                mapped = Some(to.join(suffix));
            }
        }
        if mapped.as_deref() != Some(retired) {
            return Err(invalid("Retired source repository mapping changed"));
        }
        Ok(())
    }

    /// The source's frozen database survives here, solely for recovery/retention.
    pub fn retired_repository(&self) -> io::Result<&Path> {
        path_from_bytes(&self.retired_repository).map_err(io::Error::other)
    }

    /// Resolves retained files to their planned archive location before any
    /// moves occur, so the owner can checkpoint references atomically.
    pub fn relocated_path(&self, path: &Path) -> io::Result<PathBuf> {
        self.validate()?;
        let root = path_from_bytes(&self.root).map_err(io::Error::other)?;
        for (target, original) in managed_filesystem::directory_move_sources(root, &self.moves)? {
            if let Ok(suffix) = path.strip_prefix(original) {
                if suffix
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
                {
                    return Err(invalid("Invalid retained archive path"));
                }
                return Ok(target.join(suffix));
            }
        }
        Err(invalid("Retained path is outside retired metadata"))
    }

    pub(super) fn path_mappings(&self) -> io::Result<Vec<(PathBuf, PathBuf)>> {
        self.validate()?;
        Ok(managed_filesystem::directory_move_sources(
            path_from_bytes(&self.root).map_err(io::Error::other)?,
            &self.moves,
        )?
        .into_iter()
        .map(|(target, original)| (original, target))
        .collect())
    }

    /// Finds the frozen database even if retirement stopped between moves.
    pub fn current_repository(&self) -> io::Result<PathBuf> {
        self.validate()?;
        let source = path_from_bytes(&self.source_repository).map_err(io::Error::other)?;
        for (original, current) in self.locations()? {
            if let Ok(suffix) = source.strip_prefix(original) {
                return Ok(current.join(suffix));
            }
        }
        Err(invalid("Retirement has no source repository move"))
    }

    /// Reacquires source workspace guards at their current physical locations.
    /// Repository pointers still contain their original paths and are not loaded.
    pub fn lock_workspaces(&self) -> io::Result<Vec<FileLock>> {
        self.validate()?;
        let locations = self.locations()?;
        let mut locks = Vec::new();
        for (original, current) in &locations {
            if original.file_name() != Some(std::ffi::OsStr::new(".kk")) {
                continue;
            }
            let state = current.join("working_copy");
            if !fs::symlink_metadata(&state)?.is_dir() {
                return Err(invalid("Retired working-copy state is not a directory"));
            }
            for name in ["owner-command.lock", "working_copy.lock"] {
                let path = state.join(name);
                if fs::symlink_metadata(&path).is_ok_and(|metadata| !metadata.is_file()) {
                    return Err(invalid("Retired workspace lock is not a regular file"));
                }
                locks.push(
                    FileLock::try_lock(path)
                        .map_err(io::Error::other)?
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::WouldBlock, "Retired workspace is busy")
                        })?,
                );
            }
        }
        if self.locations()? != locations {
            return Err(invalid(
                "Retirement directories moved during lock acquisition",
            ));
        }
        Ok(locks)
    }

    fn locations(&self) -> io::Result<Vec<(PathBuf, PathBuf)>> {
        managed_filesystem::current_directory_moves(
            path_from_bytes(&self.root).map_err(io::Error::other)?,
            &self.moves,
        )
    }

    /// Caller must checkpoint this plan and complete native moves first.
    pub fn apply(&self) -> io::Result<()> {
        self.validate()?;
        managed_filesystem::apply_directory_moves(
            path_from_bytes(&self.root).map_err(io::Error::other)?,
            &self.moves,
        )
    }
}

fn archive_path(destination: &Path, token: Identity) -> PathBuf {
    destination
        .join("submodules/adopted-metadata")
        .join(crate::hex_util::encode_hex(&token))
}

fn create_parents(repository: &Path, destination: &Path) -> io::Result<()> {
    let relative = destination
        .strip_prefix(repository)
        .map_err(io::Error::other)?;
    let mut path = repository.to_owned();
    for part in relative.components() {
        if !matches!(part, std::path::Component::Normal(_)) {
            return Err(invalid("Invalid retirement directory"));
        }
        path.push(part);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if !fs::symlink_metadata(&path)?.is_dir() {
            return Err(invalid("Retirement parent is not a real directory"));
        }
        #[cfg(unix)]
        fs::File::open(path.parent().unwrap())?.sync_all()?;
    }
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::CommitId;
    use crate::local_working_copy::LocalWorkingCopy;
    use crate::op_store::OperationId;
    use crate::submodule::managed_adoption::inventory::SourceCheckout;
    use crate::submodule::managed_adoption::inventory::SourceWorkspace;

    #[test]
    fn retirement_preserves_configuration_caches_and_forgotten_owner_storage()
    -> testutils::TestResult {
        for forgotten in [false, true] {
            let directory = testutils::new_temp_dir();
            let source = directory.path().join("primary/.kk/repo");
            let destination = directory.path().join("destination");
            fs::create_dir_all(&source)?;
            fs::create_dir(&destination)?;
            fs::write(source.join("metadata.db"), b"frozen original database")?;
            fs::write(source.join("config.toml"), b"user.custom = 'retained'\n")?;
            let mut entries = Vec::new();
            for (name, id) in [("primary", [1; 16]), ("alias", [2; 16])] {
                let root = directory.path().join(name);
                let state = root.join(".kk/working_copy");
                let cached = root.join(".kk/managed-cache/unloaded/opaque");
                fs::create_dir_all(&state)?;
                fs::create_dir_all(&cached)?;
                fs::write(cached.join("dirty"), b"cached modifications")?;
                fs::write(root.join("dirty"), b"working modifications")?;
                fs::write(state.join("type"), LocalWorkingCopy::MANAGED_NAME)?;
                fs::write(state.join("owner"), id)?;
                if name == "alias" {
                    fs::write(root.join(".kk/repo"), b"../../primary/.kk/repo")?;
                }
                if name != "primary" || !forgotten {
                    entries.push(SourceWorkspace {
                        id,
                        name: name.into(),
                        path: Some(root),
                        checkout: Some(SourceCheckout {
                            operation: OperationId::new(vec![3; 64]),
                            commit: CommitId::new(vec![4; 20]),
                        }),
                    });
                }
            }
            let locks = WorkspaceLocks::acquire(&source, &entries)?;
            let token = [9; 16];
            let plan = MetadataRetirement::prepare(&source, &destination, token, &locks)?;
            let bytes = serde_json::to_vec(&plan)?;
            let alias_target =
                archive_path(&destination, token).join(crate::hex_util::encode_hex(&[2; 16]));
            fs::rename(directory.path().join("alias/.kk"), &alias_target)?;
            let plan: MetadataRetirement = serde_json::from_slice(&bytes)?;
            plan.apply()?;
            plan.apply()?;
            assert_eq!(
                fs::read(plan.retired_repository()?.join("metadata.db"))?,
                b"frozen original database"
            );
            assert_eq!(
                fs::read(plan.retired_repository()?.join("config.toml"))?,
                b"user.custom = 'retained'\n"
            );
            assert_eq!(
                fs::read(alias_target.join("managed-cache/unloaded/opaque/dirty"))?,
                b"cached modifications"
            );
            for name in ["primary", "alias"] {
                assert_eq!(
                    fs::read(directory.path().join(name).join("dirty"))?,
                    b"working modifications"
                );
            }
            assert!(!source.exists());
            let mut invalid_plan = serde_json::from_slice::<serde_json::Value>(&bytes)?;
            invalid_plan["retired_repository"] = serde_json::json!([0]);
            assert!(
                serde_json::from_value::<MetadataRetirement>(invalid_plan)?
                    .apply()
                    .is_err()
            );
        }
        Ok(())
    }
}
