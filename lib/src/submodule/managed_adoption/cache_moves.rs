// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Move the adopted primary workspace's cached worktrees before retiring .kk.

use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use jj_local_util::file_util::FileIdentity;
use jj_local_util::file_util::path_from_bytes;
use jj_local_util::file_util::path_to_bytes;
use jj_local_util::metadata::Identity;
use jj_local_util::metadata::ROOT;
use serde::Deserialize;
use serde::Serialize;

use super::registration::ModuleTransfer;
use crate::submodule::managed_filesystem;
use crate::submodule::managed_filesystem::DirectoryMove;

/// Only the primary workspace becomes the owner's active module worktree.
/// Other workspaces' caches remain with their retained metadata archives.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheMoves {
    root: Vec<u8>,
    owner_root: Vec<u8>,
    owner_identity: Identity,
    moves: Vec<DirectoryMove>,
}

impl CacheMoves {
    pub(super) fn owner_root(&self) -> io::Result<&Path> {
        path_from_bytes(&self.owner_root).map_err(io::Error::other)
    }

    pub(super) fn path_mappings(&self) -> io::Result<Vec<(PathBuf, PathBuf)>> {
        Ok(managed_filesystem::directory_move_sources(
            path_from_bytes(&self.root).map_err(io::Error::other)?,
            &self.moves,
        )?
        .into_iter()
        .map(|(target, original)| (original, target))
        .collect())
    }

    /// Captures every existing primary cache, including cached descendants of
    /// cached parents. Loaded descendants stay inside their parent's directory.
    /// Call while holding source workspace and destination filesystem locks.
    pub fn prepare(source: &Path, owner: &Path, modules: &[ModuleTransfer]) -> io::Result<Self> {
        if source == owner
            || fs::canonicalize(source)? != source
            || fs::canonicalize(owner)? != owner
        {
            return Err(invalid("Invalid cache transfer workspaces"));
        }
        let root = source
            .ancestors()
            .last()
            .ok_or_else(|| invalid("Missing filesystem root"))?;
        if owner.ancestors().last() != Some(root) {
            return Err(invalid("Cache transfer requires one filesystem root"));
        }
        let source_cache = source.join(".kk/managed-cache/unloaded");
        let destination_cache = owner.join(".kk/managed-cache/unloaded");
        let mut pairs = Vec::new();
        for module in modules {
            if module.source == ROOT {
                continue;
            }
            let from = source_cache.join(crate::hex_util::encode_hex(&module.source));
            match fs::symlink_metadata(&from) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error),
                Ok(info) if !info.is_dir() => {
                    return Err(invalid("Cached module is not a directory"));
                }
                Ok(_) => {}
            }
            create_cache_parent(owner)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                if fs::metadata(&from)?.dev() != fs::metadata(&destination_cache)?.dev() {
                    return Err(invalid("Cache transfer cannot rename across filesystems"));
                }
            }
            let to = destination_cache.join(crate::hex_util::encode_hex(&module.destination.id));
            pairs.push((
                from.strip_prefix(root)
                    .map_err(io::Error::other)?
                    .to_owned(),
                to.strip_prefix(root).map_err(io::Error::other)?.to_owned(),
            ));
        }
        let moves = managed_filesystem::prepare_directory_moves(root, &pairs)?;
        Ok(Self {
            root: path_to_bytes(root).map_err(io::Error::other)?.to_vec(),
            owner_root: path_to_bytes(owner).map_err(io::Error::other)?.to_vec(),
            owner_identity: FileIdentity::from_symlink_path(owner)?.persistent_id()?,
            moves,
        })
    }

    /// Caller checkpoints the plan before moving anything. This must finish
    /// before source .kk retirement, which moves the original cache parents.
    pub fn apply(&self) -> io::Result<()> {
        let owner = path_from_bytes(&self.owner_root).map_err(io::Error::other)?;
        if !fs::symlink_metadata(owner)?.is_dir()
            || FileIdentity::from_symlink_path(owner)?.persistent_id()? != self.owner_identity
        {
            return Err(invalid("Cache destination workspace changed"));
        }
        managed_filesystem::apply_directory_moves(
            path_from_bytes(&self.root).map_err(io::Error::other)?,
            &self.moves,
        )
    }
}

fn create_cache_parent(owner: &Path) -> io::Result<()> {
    let mut path = owner.to_owned();
    for part in [".kk", "managed-cache", "unloaded"] {
        path.push(part);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        if !fs::symlink_metadata(&path)?.is_dir() {
            return Err(invalid("Cache parent is not a real directory"));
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
    use crate::submodule::managed::ManagedModule;

    #[test]
    fn caches_move_by_identity_and_retry_without_losing_dirty_descendants() -> testutils::TestResult
    {
        let directory = testutils::new_temp_dir();
        let source = directory.path().join("source");
        let owner = directory.path().join("owner");
        fs::create_dir(&source)?;
        fs::create_dir(&owner)?;
        let modules: Vec<_> = [(1, 11), (2, 12)]
            .into_iter()
            .map(|(from, to)| ModuleTransfer {
                source: [from; 16],
                destination: ManagedModule {
                    id: [to; 16],
                    parent: ROOT,
                    name: format!("module-{from}"),
                    url: "native-source".into(),
                    git_store: "unused/store".into(),
                },
                source_store: source.join("unused/store"),
            })
            .collect();
        for module in &modules {
            let cache = source
                .join(".kk/managed-cache/unloaded")
                .join(crate::hex_util::encode_hex(&module.source));
            fs::create_dir_all(cache.join("loaded-child"))?;
            fs::write(cache.join("loaded-child/dirty"), module.source)?;
        }
        let plan = CacheMoves::prepare(&source, &owner, &modules)?;
        let plan: CacheMoves = serde_json::from_slice(&serde_json::to_vec(&plan)?)?;
        managed_filesystem::apply_directory_moves(path_from_bytes(&plan.root)?, &plan.moves[..1])?;
        let conflict = owner
            .join(".kk/managed-cache/unloaded")
            .join(crate::hex_util::encode_hex(&modules[1].destination.id));
        fs::create_dir(&conflict)?;
        fs::write(conflict.join("foreign"), b"preserve")?;
        assert!(plan.apply().is_err());
        assert_eq!(fs::read(conflict.join("foreign"))?, b"preserve");
        fs::rename(&conflict, owner.join("preserved-conflict"))?;
        plan.apply()?;
        plan.apply()?;
        for module in &modules {
            let cache = owner
                .join(".kk/managed-cache/unloaded")
                .join(crate::hex_util::encode_hex(&module.destination.id));
            assert_eq!(fs::read(cache.join("loaded-child/dirty"))?, module.source);
        }
        assert!(CacheMoves::prepare(&source, &source, &modules).is_err());
        Ok(())
    }
}
