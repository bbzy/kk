// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Payload retention follows the Git objects that survived backend collection.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;

use super::Cache;
use super::POINTER_LIMIT;
use super::Pointer;
use crate::backend::CommitId;
use crate::git_backend::GitBackend;

/// References in all surviving Git objects, including conflict trees.
/// Construct only after backend GC, under the maintenance lock.
#[derive(Default)]
pub struct RetainedObjects {
    payloads: HashSet<gix::ObjectId>,
    /// Gitlinks that may still require a shared child repository.
    pub submodule_pins: HashSet<CommitId>,
    /// Declared names conservatively protect repositories with unavailable pins.
    pub submodule_names: HashSet<String>,
    /// Unreadable declarations prevent child-storage deletion, not payload GC.
    pub unknown_submodule_references: bool,
}

impl RetainedObjects {
    /// Includes payloads retained by another store before collecting a shared cache.
    pub fn retain_payloads_from(&mut self, other: &Self) {
        self.payloads.extend(other.payloads.iter().copied());
    }

    /// Scans each stored object once; large ordinary blobs are never loaded.
    /// A failed scan must prevent payload and child-repository deletion.
    pub fn scan(backend: &GitBackend) -> io::Result<Self> {
        // Git GC may have replaced packs used by the backend's cached handle.
        let git = gix::open(backend.git_repo_path()).map_err(io::Error::other)?;
        let mut result = Self::default();
        let mut seen = HashSet::new();
        let mut modules = HashSet::new();
        for id in git.objects.iter().map_err(io::Error::other)? {
            let id = id.map_err(io::Error::other)?;
            if !seen.insert(id) {
                continue;
            }
            let header = git.find_header(id).map_err(io::Error::other)?;
            match header.kind() {
                gix::objs::Kind::Blob if header.size() < POINTER_LIMIT => {
                    let object = git.find_object(id).map_err(io::Error::other)?;
                    if let Some(pointer) = Pointer::parse(&object.data) {
                        result.payloads.insert(pointer.oid);
                    }
                }
                gix::objs::Kind::Tree => {
                    let object = git.find_object(id).map_err(io::Error::other)?;
                    let tree = gix::objs::TreeRef::from_bytes(&object.data, git.object_hash())
                        .map_err(io::Error::other)?;
                    for entry in tree.entries {
                        if entry.mode.is_commit() {
                            result
                                .submodule_pins
                                .insert(CommitId::from_bytes(entry.oid.as_bytes()));
                        } else if entry.filename == b".gitmodules" && entry.mode.is_blob() {
                            modules.insert(entry.oid.to_owned());
                        }
                    }
                }
                _ => {}
            }
        }
        for id in modules {
            let object = git.find_object(id).map_err(io::Error::other)?;
            match gix::config::File::from_bytes_no_includes(
                &object.data,
                gix::config::file::Metadata::from(gix::config::Source::Api),
                Default::default(),
            ) {
                Ok(config) => {
                    for section in config.sections_by_name("submodule").into_iter().flatten() {
                        match section
                            .header()
                            .subsection_name()
                            .and_then(|name| std::str::from_utf8(name).ok())
                        {
                            Some(name) => {
                                result.submodule_names.insert(name.to_owned());
                            }
                            None => result.unknown_submodule_references = true,
                        }
                    }
                }
                Err(_) => result.unknown_submodule_references = true,
            }
        }
        Ok(result)
    }

    /// Deletes unreferenced payload files in repository-owned storage immediately.
    /// External `lfs.storage` may be shared with other repositories and is retained.
    pub fn collect_payloads(&self, backend: &GitBackend) -> io::Result<usize> {
        let cache = Cache::from_backend(backend)?;
        let root = match fs::canonicalize(&cache.root()) {
            Ok(root) => root,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
            Err(err) => return Err(err),
        };
        if !root.starts_with(fs::canonicalize(backend.git_repo_path())?) {
            return Ok(0);
        }
        let objects = cache.root().join("objects");
        let mut candidates = Vec::new();
        for first in directories(&objects)? {
            for second in directories(&first)? {
                for entry in fs::read_dir(second)? {
                    let entry = entry?;
                    let metadata = entry.path().symlink_metadata()?;
                    if !metadata.is_file() {
                        continue;
                    }
                    let name = entry.file_name();
                    let Some(hex) = name.to_str().filter(|hex| hex.len() == 64) else {
                        continue;
                    };
                    let Ok(oid) = gix::ObjectId::from_hex(hex.as_bytes()) else {
                        continue;
                    };
                    let pointer = Pointer::new(oid, metadata.len());
                    if cache.object_path(&pointer) == entry.path() && !self.payloads.contains(&oid)
                    {
                        candidates.push(entry.path());
                    }
                }
            }
        }
        for path in &candidates {
            fs::remove_file(path)?;
        }
        Ok(candidates.len())
    }
}

fn directories(path: &Path) -> io::Result<Vec<std::path::PathBuf>> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            return Err(io::Error::other(format!(
                "Invalid LFS directory: {}",
                path.display()
            )));
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    }
    let mut directories = Vec::new();
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            directories.push(entry.path());
        }
    }
    Ok(directories)
}
