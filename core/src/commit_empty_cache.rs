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

use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use blake2::Blake2b512;
use blake2::Digest as _;

use crate::backend::BackendError;
use crate::backend::BackendResult;
use crate::backend::CommitId;
use crate::commit::Commit;
use crate::content_hash::ContentHash as _;
use crate::derived_data::DerivedData;
use crate::derived_data::DerivedDataStore;
use crate::hex_util;
use crate::object_id::ObjectId as _;
use crate::store::Store;

/// A small sharded cache, shared by workspaces using the same merge context.
/// Neither cache errors nor missing entries are authoritative answers.
#[derive(Debug)]
pub struct CommitEmptyCache {
    repo_path: PathBuf,
    context: String,
    boundaries: Vec<CommitId>,
    graph: Vec<u8>,
    data: DerivedData<bool>,
    missing_history: DerivedData<Vec<u8>>,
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
        hash.update(b"kk-merge-empty-v2\0");
        hash.update(format!("{:?}", store.merge_options()));
        for id in &boundaries {
            hash.update(id.as_bytes());
        }
        let graph = context.history_graph;
        hash.update(&graph);
        let context = hex_util::encode_hex(&hash.finalize());
        let data_store = DerivedDataStore::new(repo_path.clone());
        Ok(Some(Self {
            repo_path,
            data: data_store
                .namespace("empty-cache", &context)
                .expect("literal namespace and hex context are valid"),
            missing_history: data_store
                .namespace("empty-cache", &format!("{context}-missing-history"))
                .expect("literal namespace and context are valid"),
            context,
            boundaries,
            graph,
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
        let graph = match fs::read(self.repo_path.join("shallow-state")) {
            Ok(bytes) => serde_json::from_slice::<serde_json::Value>(&bytes).ok(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Some(serde_json::Value::Null),
            Err(_) => None,
        };
        boundaries == self.boundaries
            && graph
                .and_then(|state| {
                    serde_json::to_vec(state.get("graph").unwrap_or(&serde_json::Value::Null)).ok()
                })
                .is_some_and(|graph| graph == self.graph)
    }

    fn key(commit: &Commit) -> Vec<u8> {
        let mut fingerprint = Blake2b512::new();
        commit.tree_ids().hash(&mut fingerprint);
        commit.parent_ids().hash(&mut fingerprint);
        let mut key = commit.change_id().to_bytes();
        key.extend_from_slice(&fingerprint.finalize());
        key
    }

    /// Looks up this change's exact content and parent version.
    ///
    /// Metadata-only rewrites share a result; edits, rebases and divergent
    /// versions do not.
    pub fn get(&self, commit: &Commit) -> Option<bool> {
        self.data.get(&Self::key(commit))
    }

    pub(crate) fn lookup(&self, commit: &Commit) -> BackendResult<Option<bool>> {
        let key = Self::key(commit);
        if let Some(empty) = self.data.get(&key) {
            return Ok(Some(empty));
        }
        if let Some(commit_id) = self.missing_history.get(&key) {
            return Err(BackendError::MissingParentHistory {
                commit_id: CommitId::new(commit_id),
            });
        }
        Ok(None)
    }

    /// Records a successful exact answer. Persistence failures are harmless.
    pub fn put(&self, commit: &Commit, empty: bool) {
        if let Err(err) = self.data.put(&Self::key(commit), empty) {
            tracing::debug!(%err, "could not persist merge-empty cache");
        }
    }

    pub(crate) fn put_missing_history(&self, commit: &Commit, commit_id: &CommitId) {
        if let Err(err) = self
            .missing_history
            .put(&Self::key(commit), commit_id.to_bytes())
        {
            tracing::debug!(%err, "could not persist missing history for merge-empty cache");
        }
    }
}
