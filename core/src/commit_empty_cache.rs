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

//! Rebuildable, context-specific results of exact merge-empty checks.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use blake2::Blake2b512;
use blake2::Digest as _;

use crate::backend::BackendResult;
use crate::backend::CommitId;
use crate::hex_util;
use crate::object_id::ObjectId as _;
use crate::store::Store;

/// A small sharded cache, shared by workspaces using the same merge context.
/// Neither cache errors nor missing entries are authoritative answers.
#[derive(Debug)]
pub struct CommitEmptyCache {
    repo_path: PathBuf,
    directory: PathBuf,
    context: String,
    boundaries: Vec<CommitId>,
    shards: Mutex<HashMap<String, BTreeMap<String, bool>>>,
}

#[derive(serde::Deserialize, serde::Serialize)]
struct Shard {
    entries: BTreeMap<String, bool>,
    checksum: String,
}

impl CommitEmptyCache {
    pub(crate) fn new(store: &Store) -> BackendResult<Option<Self>> {
        let Some(context) = store.backend().merge_cache_context()? else {
            return Ok(None);
        };
        let repo_path = context.repo_path;
        let mut boundaries = context.shallow_boundary_ids;
        boundaries.sort_unstable();
        let mut hash = Blake2b512::new();
        // Bump this when either the serialization or empty/merge semantics change.
        hash.update(b"kk-merge-empty-v1\0");
        hash.update(format!("{:?}", store.merge_options()));
        for id in &boundaries {
            hash.update(id.as_bytes());
        }
        let context = hex_util::encode_hex(&hash.finalize());
        Ok(Some(Self {
            repo_path: repo_path.to_owned(),
            directory: repo_path.join("empty-cache").join(&context),
            context,
            boundaries,
            shards: Mutex::new(HashMap::new()),
        }))
    }

    /// Shared repository directory containing this rebuildable cache.
    pub fn repo_path(&self) -> &Path {
        &self.repo_path
    }

    /// Fingerprint of the effective merge rules, history boundaries and format.
    pub fn context(&self) -> &str {
        &self.context
    }

    /// Checks whether maintenance has changed this Store's history boundaries.
    /// Call while holding the repository maintenance lock.
    pub fn history_is_current(&self) -> bool {
        let path = self.repo_path.join("store/git/shallow");
        let contents = match fs::read_to_string(path) {
            Ok(contents) => contents,
            Err(err) if err.kind() == io::ErrorKind::NotFound => String::new(),
            Err(_) => return false,
        };
        let Some(mut boundaries) = contents
            .lines()
            .map(CommitId::try_from_hex)
            .collect::<Option<Vec<_>>>()
        else {
            return false;
        };
        boundaries.sort_unstable();
        boundaries == self.boundaries
    }

    /// Looks up an answer without reading or merging the commit's trees.
    pub fn get(&self, id: &CommitId) -> Option<bool> {
        let key = id.hex();
        let shard = &key[..2];
        let mut shards = self.shards.lock().unwrap();
        let entries = shards
            .entry(shard.to_owned())
            .or_insert_with(|| read_shard(&self.directory.join(shard)).unwrap_or_default());
        entries.get(&key).copied()
    }

    /// Records a successful exact answer. Persistence failures are harmless.
    pub fn put(&self, id: &CommitId, empty: bool) {
        let key = id.hex();
        let shard = &key[..2];
        self.shards
            .lock()
            .unwrap()
            .entry(shard.to_owned())
            .or_insert_with(|| read_shard(&self.directory.join(shard)).unwrap_or_default())
            .insert(key.clone(), empty);
        if let Err(err) = self.persist(shard, &key, empty) {
            tracing::debug!(%err, "could not persist merge-empty cache");
        }
    }

    fn persist(&self, shard: &str, key: &str, empty: bool) -> io::Result<()> {
        // Do not recreate repository ancestors if a background task outlives
        // deletion or relocation of its repository.
        for directory in [self.directory.parent().unwrap(), &self.directory] {
            match fs::create_dir(directory) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(err),
            }
        }
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.directory.join(format!("{shard}.lock")))?;
        lock.lock()?;
        let path = self.directory.join(shard);
        let mut entries = read_shard(&path).unwrap_or_default();
        entries.insert(key.to_owned(), empty);
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        let checksum = checksum(&entries);
        serde_json::to_writer(file.as_file_mut(), &Shard { entries, checksum })?;
        file.persist(path).map_err(|err| err.error)?;
        Ok(())
    }
}

fn read_shard(path: &Path) -> io::Result<BTreeMap<String, bool>> {
    let shard: Shard = serde_json::from_slice(&fs::read(path)?)?;
    if checksum(&shard.entries) != shard.checksum {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid empty-cache checksum",
        ));
    }
    Ok(shard.entries)
}

fn checksum(entries: &BTreeMap<String, bool>) -> String {
    let mut hash = Blake2b512::new();
    for (id, empty) in entries {
        hash.update(id.as_bytes());
        hash.update([u8::from(*empty)]);
    }
    hex_util::encode_hex(&hash.finalize())
}
