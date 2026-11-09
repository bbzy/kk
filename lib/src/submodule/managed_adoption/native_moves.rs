// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Identity-checked native-store moves recorded in the owner's adoption journal.

use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;

use jj_local_util::file_util::FileIdentity;
use jj_local_util::file_util::path_from_bytes;
use jj_local_util::file_util::path_to_bytes;
use jj_local_util::metadata::Identity;
use serde::Deserialize;
use serde::Serialize;

use super::registration::ModuleTransfer;
use crate::submodule::managed_filesystem;
use crate::submodule::managed_filesystem::DirectoryMove;

/// Immutable move plan. Serializing it is not enough: the coordinator must save
/// it in the destination's durable metadata preparation before calling apply.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeMoves {
    root: Vec<u8>,
    source: Vec<u8>,
    destination: Vec<u8>,
    source_identity: Identity,
    destination_identity: Identity,
    moves: Vec<DirectoryMove>,
    markers: Vec<NativeMarker>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct NativeMarker {
    destination: Vec<u8>,
    original: Vec<u8>,
}

impl NativeMoves {
    /// Prepares moves into existing empty destination parent directories. The
    /// caller holds the source gate and destination maintenance lock. No store
    /// or worktree is changed; cross-filesystem moves fail during preflight.
    pub fn prepare(
        source: &Path,
        destination: &Path,
        transfers: &[ModuleTransfer],
    ) -> io::Result<Self> {
        if fs::canonicalize(source)? != source || fs::canonicalize(destination)? != destination {
            return Err(invalid("Adoption repository paths must be canonical"));
        }
        let root = source
            .ancestors()
            .last()
            .ok_or_else(|| invalid("Missing filesystem root"))?;
        if destination.ancestors().last() != Some(root) || source == destination {
            return Err(invalid(
                "Native adoption requires distinct repositories on one filesystem",
            ));
        }
        let mut pairs = Vec::new();
        let mut markers = Vec::new();
        for transfer in transfers {
            let from = &transfer.source_store;
            let to = destination.join(&transfer.destination.git_store);
            validate_paths(source, destination, from, &to)?;
            let marker = from.join("git_target");
            if !fs::symlink_metadata(&marker)?.is_file() {
                return Err(invalid("Native Git target marker is not a regular file"));
            }
            let original = fs::read(&marker)?;
            if fs::canonicalize(from.join(path_from_bytes(&original).map_err(io::Error::other)?))?
                != from.join("git")
            {
                return Err(invalid(
                    "Native Git target is not the internal object store",
                ));
            }
            markers.push(NativeMarker {
                destination: path_to_bytes(&to).map_err(io::Error::other)?.to_vec(),
                original,
            });
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt as _;
                if fs::metadata(from)?.dev() != fs::metadata(to.parent().unwrap())?.dev() {
                    return Err(invalid("Native adoption cannot rename across filesystems"));
                }
            }
            pairs.push((
                from.strip_prefix(root)
                    .map_err(io::Error::other)?
                    .to_owned(),
                to.strip_prefix(root).map_err(io::Error::other)?.to_owned(),
            ));
        }
        if pairs.is_empty() {
            return Err(invalid("Adoption has no native stores"));
        }
        let moves = managed_filesystem::prepare_directory_moves(root, &pairs)?;
        Ok(Self {
            root: path_to_bytes(root).map_err(io::Error::other)?.to_vec(),
            source: path_to_bytes(source).map_err(io::Error::other)?.to_vec(),
            destination: path_to_bytes(destination)
                .map_err(io::Error::other)?
                .to_vec(),
            source_identity: identity(source)?,
            destination_identity: identity(destination)?,
            moves,
            markers,
        })
    }

    /// Validates a recovered journal before applying any move. The coordinator
    /// must complete this phase before retiring the source repository directory.
    pub fn validate(&self) -> io::Result<()> {
        let root = path_from_bytes(&self.root).map_err(io::Error::other)?;
        let source = path_from_bytes(&self.source).map_err(io::Error::other)?;
        let destination = path_from_bytes(&self.destination).map_err(io::Error::other)?;
        if self.moves.is_empty() || source == destination {
            return Err(invalid(
                "Adoption requires native stores and distinct repositories",
            ));
        }
        if source.ancestors().last() != Some(root)
            || destination.ancestors().last() != Some(root)
            || identity(destination)? != self.destination_identity
        {
            return Err(invalid("Adoption destination or filesystem root changed"));
        }
        if identity(source)? != self.source_identity {
            return Err(invalid("Adoption source repository was replaced"));
        }
        managed_filesystem::validate_directory_moves(root, &self.moves)?;
        let paths = managed_filesystem::directory_move_sources(root, &self.moves)?;
        let mut markers = std::collections::BTreeSet::new();
        for marker in &self.markers {
            let path = path_from_bytes(&marker.destination).map_err(io::Error::other)?;
            if !paths.contains_key(path) || !markers.insert(path) || marker.original.is_empty() {
                return Err(invalid("Invalid native Git target rewrite plan"));
            }
        }
        if markers.len() != paths.len() {
            return Err(invalid("Native Git target rewrite plan is incomplete"));
        }
        for (to, from) in paths {
            validate_paths(source, destination, &from, &to)?;
        }
        Ok(())
    }

    /// Idempotently renames stores without replacing unexpected destinations.
    /// On failure the owner journal must remain pending for recovery.
    pub fn apply(&self) -> io::Result<()> {
        self.validate()?;
        managed_filesystem::apply_directory_moves(
            path_from_bytes(&self.root).map_err(io::Error::other)?,
            &self.moves,
        )?;
        for marker in &self.markers {
            let store = path_from_bytes(&marker.destination).map_err(io::Error::other)?;
            let path = store.join("git_target");
            if !fs::symlink_metadata(&path)?.is_file() {
                return Err(invalid("Moved native Git target marker was replaced"));
            }
            let current = fs::read(&path)?;
            if current != b"git" {
                if current != marker.original {
                    return Err(invalid("Moved native Git target marker changed"));
                }
                let mut file = tempfile::NamedTempFile::new_in(store)?;
                file.write_all(b"git")?;
                jj_local_util::file_util::persist_temp_file(file, &path)?;
            }
            #[cfg(unix)]
            fs::File::open(store)?.sync_all()?;
        }
        Ok(())
    }
}

fn validate_paths(source: &Path, destination: &Path, from: &Path, to: &Path) -> io::Result<()> {
    let source_suffix = from.strip_prefix(source).map_err(io::Error::other)?;
    let target_suffix = to
        .strip_prefix(destination.join("submodules"))
        .map_err(io::Error::other)?;
    for path in [source_suffix, target_suffix] {
        if path.file_name() != Some(std::ffi::OsStr::new("store"))
            || path
                .components()
                .any(|part| !matches!(part, std::path::Component::Normal(_)))
        {
            return Err(invalid("Invalid native-store transfer path"));
        }
    }
    if target_suffix.components().count() < 2 {
        return Err(invalid("Native destination requires a module directory"));
    }
    Ok(())
}

fn identity(path: &Path) -> io::Result<Identity> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return Err(invalid("Native repository root is not a directory"));
    }
    FileIdentity::from_symlink_path(path)?.persistent_id()
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::submodule::managed::ManagedModule;

    #[test]
    fn resumes_partial_native_moves_without_replacing_other_directories() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let source = directory.path().join("source");
        let destination = directory.path().join("destination");
        let mut transfers = Vec::new();
        let settings = crate::default_backend_factories::git_backend_settings(&testutils::user_settings())?;
        for (id, suffix) in [(1, "store"), (2, "submodules/old/store")] {
            let from = source.join(suffix);
            let target = format!("submodules/{id}/store");
            fs::create_dir_all(&from)?;
            drop(crate::git_backend::GitBackend::init_internal(
                &settings,
                &from,
                gix::hash::Kind::Sha1,
            )?);
            if id == 2 {
                fs::write(from.join("git_target"), path_to_bytes(&from.join("git"))?)?;
            }
            drop(crate::git_backend::GitBackend::load(&settings, &from)?);
            fs::write(from.join("native-data"), [id])?;
            fs::create_dir_all(destination.join(&target).parent().unwrap())?;
            transfers.push(ModuleTransfer {
                source: [id; 16],
                source_store: from,
                destination: ManagedModule {
                    id: [id; 16],
                    parent: [0; 16],
                    name: format!("module{id}"),
                    url: "source".into(),
                    git_store: target,
                },
            });
        }
        let plan = NativeMoves::prepare(&source, &destination, &transfers)?;
        let bytes = serde_json::to_vec(&plan)?;
        let mut malformed = serde_json::to_value(&plan)?;
        malformed["moves"] = serde_json::json!([]);
        let empty: NativeMoves = serde_json::from_value(malformed)?;
        assert!(empty.apply().is_err());
        let mut malformed = serde_json::to_value(&plan)?;
        malformed["markers"] = serde_json::json!([]);
        let missing_markers: NativeMoves = serde_json::from_value(malformed)?;
        assert!(missing_markers.apply().is_err());
        let mut malformed = serde_json::to_value(&plan)?;
        malformed["source"] = malformed["destination"].clone();
        malformed["source_identity"] = malformed["destination_identity"].clone();
        let same_repository: NativeMoves = serde_json::from_value(malformed)?;
        assert!(same_repository.apply().is_err());
        assert!(
            transfers
                .iter()
                .all(|transfer| transfer.source_store.exists())
        );
        let first = destination.join(&transfers[0].destination.git_store);
        fs::rename(&transfers[0].source_store, &first)?;
        let plan: NativeMoves = serde_json::from_slice(&bytes)?;
        let second = destination.join(&transfers[1].destination.git_store);
        fs::create_dir(&second)?;
        fs::write(second.join("unexpected"), "keep")?;
        assert!(plan.apply().is_err());
        assert_eq!(fs::read_to_string(second.join("unexpected"))?, "keep");
        assert!(transfers[1].source_store.exists());
        fs::remove_file(second.join("unexpected"))?;
        fs::remove_dir(&second)?;
        plan.apply()?;
        plan.apply()?;
        fs::write(second.join("git_target"), b"unexpected")?;
        assert!(plan.apply().is_err());
        assert_eq!(fs::read(second.join("git_target"))?, b"unexpected");
        fs::write(second.join("git_target"), b"git")?;
        plan.apply()?;
        for (index, transfer) in transfers.iter().enumerate() {
            assert!(!transfer.source_store.exists());
            assert_eq!(
                fs::read(
                    destination
                        .join(&transfer.destination.git_store)
                        .join("native-data")
                )?,
                [index as u8 + 1]
            );
            let moved = destination.join(&transfer.destination.git_store);
            assert_eq!(fs::read(moved.join("git_target"))?, b"git");
            drop(crate::git_backend::GitBackend::load(&settings, &moved)?);
        }
        fs::rename(&source, directory.path().join("saved-source"))?;
        fs::create_dir(&source)?;
        assert!(plan.apply().is_err());
        Ok(())
    }
}
