// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Retain immutable payloads without editing an external object's alternates.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use jj_local_util::file_util::{FileIdentity, path_from_bytes, path_to_bytes};
use jj_local_util::metadata::Identity;
use serde::{Deserialize, Serialize};

/// An owned object directory containing only this external node's payloads.
/// Its outgoing alternate edges are handled by the relocation graph separately.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectMirror {
    path: Vec<u8>,
    identity: Identity,
    #[serde(skip)]
    cleanup: bool,
}

impl ObjectMirror {
    /// Copy only immutable Git object files. Hardlinks preserve payloads across
    /// external GC on the same filesystem; cross-filesystem copies are synced.
    /// Uncheckpointed mirrors are cleaned on drop. The coordinator retains them
    /// immediately before attempting its durable owner checkpoint.
    pub fn prepare(source: &Path, repository: &Path) -> io::Result<Self> {
        let mut parent = repository.to_owned();
        for component in ["submodules", "adopted-objects"] {
            parent.push(component);
            match fs::create_dir(&parent) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            if !fs::symlink_metadata(&parent)?.is_dir() {
                return Err(invalid("Object mirror parent is not a real directory"));
            }
            sync_directory(parent.parent().unwrap())?;
        }
        let temporary = tempfile::Builder::new()
            .prefix("objects-")
            .tempdir_in(&parent)?;
        let inventory = inventory(source)?;
        for relative in inventory.files.keys() {
            let path = source.join(relative);
            let output = temporary.path().join(relative);
            fs::create_dir_all(output.parent().unwrap())?;
            if fs::symlink_metadata(&path)?.file_type().is_symlink()
                || fs::hard_link(&path, &output).is_err()
            {
                fs::copy(&path, &output)?;
            }
            fs::File::open(&output)?.sync_all()?;
        }
        verify_inventory(source, &inventory)?;
        for relative in inventory
            .directories
            .keys()
            .filter(|path| !path.as_os_str().is_empty())
        {
            let path = temporary.path().join(relative);
            if path.exists() {
                sync_directory(&path)?;
            }
        }
        sync_directory(temporary.path())?;
        let identity = FileIdentity::from_symlink_path(temporary.path())?.persistent_id()?;
        let path = path_to_bytes(temporary.path())
            .map_err(io::Error::other)?
            .to_vec();
        sync_directory(&parent)?;
        let _retained = temporary.keep();
        Ok(Self {
            identity,
            path,
            cleanup: true,
        })
    }

    pub(super) fn retain(&mut self) {
        self.cleanup = false;
    }

    /// Bind the owned node's outgoing edges before its first durable checkpoint.
    pub(super) fn set_alternates(&self, bytes: &[u8]) -> io::Result<()> {
        use std::io::Write as _;
        if bytes.is_empty() {
            return Ok(());
        }
        if !self.cleanup {
            return Err(invalid("Object mirror is already retained"));
        }
        let root = self.path()?;
        let info = root.join("info");
        fs::create_dir(&info)?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(info.join("alternates"))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        sync_directory(&info)?;
        sync_directory(&root)
    }

    /// Resolve the owned snapshot only while its captured directory still exists.
    pub fn path(&self) -> io::Result<PathBuf> {
        let path = path_from_bytes(&self.path).map_err(io::Error::other)?;
        if !fs::symlink_metadata(path)?.is_dir()
            || fs::canonicalize(path)? != path
            || FileIdentity::from_symlink_path(path)?.persistent_id()? != self.identity
        {
            return Err(invalid("Owned alternate object directory changed"));
        }
        Ok(path.to_owned())
    }
}

impl Drop for ObjectMirror {
    fn drop(&mut self) {
        if self.cleanup
            && let Ok(path) = self.path()
        {
            drop(fs::remove_dir_all(path));
        }
    }
}

#[derive(Eq, PartialEq)]
struct Inventory {
    directories: BTreeMap<PathBuf, (Identity, std::time::SystemTime)>,
    files: BTreeMap<PathBuf, (Identity, u64, std::time::SystemTime)>,
}

fn inventory(source: &Path) -> io::Result<Inventory> {
    let mut result = Inventory {
        directories: BTreeMap::new(),
        files: BTreeMap::new(),
    };
    result.directories.insert(
        PathBuf::new(),
        (
            FileIdentity::from_symlink_path(source)?.persistent_id()?,
            fs::metadata(source)?.modified()?,
        ),
    );
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let loose = name.len() == 2 && is_hex(name);
        if !loose && name != "pack" {
            continue;
        }
        if !fs::metadata(entry.path())?.is_dir() {
            return Err(invalid("External object shard is not a directory"));
        }
        result.directories.insert(
            PathBuf::from(name),
            (
                FileIdentity::from_symlink_path(&entry.path())?.persistent_id()?,
                fs::metadata(entry.path())?.modified()?,
            ),
        );
        for object in fs::read_dir(entry.path())? {
            let object = object?;
            let filename = object.file_name();
            let Some(filename) = filename.to_str() else {
                continue;
            };
            let selected = if loose {
                matches!(filename.len(), 38 | 62) && is_hex(filename)
            } else {
                packed_object(filename)
            };
            if !selected {
                continue;
            }
            let path = object.path();
            if !fs::metadata(&path)?.is_file() {
                return Err(invalid("External object is not a regular file"));
            }
            let metadata = fs::metadata(&path)?;
            result.files.insert(
                PathBuf::from(name).join(filename),
                (
                    FileIdentity::from_symlink_path(&path)?.persistent_id()?,
                    metadata.len(),
                    metadata.modified()?,
                ),
            );
        }
    }
    Ok(result)
}

fn verify_inventory(source: &Path, before: &Inventory) -> io::Result<()> {
    if inventory(source)? != *before {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "External object store changed while preparing adoption; retry",
        ));
    }
    Ok(())
}

fn is_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn packed_object(value: &str) -> bool {
    let Some(value) = value.strip_prefix("pack-") else {
        return false;
    };
    let Some((hash, extension)) = value.rsplit_once('.') else {
        return false;
    };
    matches!(hash.len(), 40 | 64)
        && is_hex(hash)
        && matches!(extension, "pack" | "idx" | "rev" | "bitmap")
}

fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    Ok(())
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_and_loose_objects_survive_external_collection() -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let external = directory.path().join("external");
        let repo = gix::init_bare(&external)?;
        let packed = repo.write_blob(b"packed retained")?.detach();
        let before_repack = inventory(&external.join("objects"))?;
        let hex = packed.to_string();
        for args in [
            vec!["update-ref", "refs/tags/retained", &hex],
            vec!["repack", "-a", "-d"],
        ] {
            let output = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(&external)
                .args(args)
                .output()?;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        assert_eq!(
            verify_inventory(&external.join("objects"), &before_repack)
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        let loose = repo.write_blob(b"loose retained")?.detach();
        let owner = directory.path().join("owner");
        fs::create_dir(&owner)?;
        let mirror = ObjectMirror::prepare(&external.join("objects"), &owner)?;
        let path = mirror.path()?;
        assert!(fs::read_dir(path.join("pack"))?.any(|entry| {
            entry
                .unwrap()
                .path()
                .extension()
                .is_some_and(|ext| ext == "pack")
        }));
        fs::remove_dir_all(external.join("objects"))?;
        let consumer_path = directory.path().join("consumer");
        drop(gix::init_bare(&consumer_path)?);
        fs::create_dir_all(consumer_path.join("objects/info"))?;
        fs::write(
            consumer_path.join("objects/info/alternates"),
            path_to_bytes(&path)?,
        )?;
        let consumer = gix::open(&consumer_path)?;
        assert_eq!(consumer.find_object(packed)?.data, b"packed retained");
        assert_eq!(consumer.find_object(loose)?.data, b"loose retained");
        assert!(!path.join("info/alternates").exists());
        fs::rename(&path, path.with_extension("preserved"))?;
        fs::create_dir(&path)?;
        assert!(mirror.path().is_err());
        Ok(())
    }

    #[test]
    fn mirrors_are_cleaned_until_checkpoint_and_recovery_does_not_delete_them()
    -> testutils::TestResult {
        let directory = testutils::new_temp_dir();
        let external = directory.path().join("external");
        drop(gix::init_bare(&external)?);
        let owner = directory.path().join("owner");
        fs::create_dir(&owner)?;
        let mirror = ObjectMirror::prepare(&external.join("objects"), &owner)?;
        let path = mirror.path()?;
        drop(mirror);
        assert!(!path.exists());
        let mut mirror = ObjectMirror::prepare(&external.join("objects"), &owner)?;
        let path = mirror.path()?;
        let bytes = serde_json::to_vec(&mirror)?;
        mirror.retain();
        drop(mirror);
        let recovered: ObjectMirror = serde_json::from_slice(&bytes)?;
        assert_eq!(recovered.path()?, path);
        drop(recovered);
        assert!(path.is_dir());
        Ok(())
    }
}
