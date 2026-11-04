// Copyright 2026 The kk Authors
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

//! Write-time LFS presence summaries. Missing state always means unknown.

use std::io;

use blake2::Digest as _;

use jj_core::lfs_pointer::Pointer;
use jj_core::derived_data::DerivedData;
use jj_core::derived_data::DerivedDataStore;
use crate::git_backend::GitBackend;

fn data(backend: &GitBackend, history: bool) -> io::Result<DerivedData<bool>> {
    let git = backend.git_repo_path();
    let store = DerivedDataStore::new(git.parent().unwrap().parent().unwrap().to_owned());
    let context = if history {
        let bytes = match std::fs::read(git.join("shallow")) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        let mut bytes = bytes;
        bytes.extend(serde_json::to_vec(&backend.history_state().map_err(io::Error::other)?.graph)?);
        jj_core::hex_util::encode_hex(&blake2::Blake2b512::digest(&bytes))
    } else {
        "v1".to_owned()
    };
    store.namespace(
        if history {
            "lfs-presence-history-v1"
        } else {
            "lfs-presence-objects"
        },
        &context,
    )
}

/// Returns a recorded LFS presence summary, or unknown.
pub fn get(backend: &GitBackend, id: &[u8]) -> Option<bool> {
    data(backend, true).ok()?.get(id)
}

/// Records a completed LFS presence summary.
pub fn put(backend: &GitBackend, id: &[u8], value: bool) {
    if let Ok(data) = data(backend, true)
        && let Err(err) = data.put(id, value)
    {
        tracing::debug!(%err, "could not persist LFS presence");
    }
}

pub(crate) fn record_blob(backend: &GitBackend, id: &[u8], bytes: &[u8]) {
    let value = Pointer::parse(bytes).is_some();
    backend
        .lfs_pending
        .lock()
        .unwrap()
        .insert(gix::ObjectId::from_bytes_or_panic(id), value);
}

pub(crate) fn record_object(backend: &GitBackend, id: gix::ObjectId) {
    if let Err(err) = record(backend, id) {
        tracing::debug!(%err, "LFS presence remains unknown");
    }
}

fn record(backend: &GitBackend, id: gix::ObjectId) -> io::Result<()> {
    let git = backend.git_repo();
    let object = git.find_object(id).map_err(io::Error::other)?;
    let objects = data(backend, false)?;
    let history = data(backend, true)?;
    let mut pending = backend.lfs_pending.lock().unwrap();
    let lookup = |id: &gix::oid| {
        if id == gix::ObjectId::empty_tree(git.object_hash()).as_ref() {
            Some(false)
        } else {
            pending
                .get(id)
                .copied()
                .or_else(|| objects.get(id.as_bytes()))
        }
    };
    let is_tree = object.kind == gix::objs::Kind::Tree;
    let (values, destination) = match object.kind {
        gix::objs::Kind::Tree => {
            let tree = gix::objs::TreeRef::from_bytes(&object.data, git.object_hash())
                .map_err(io::Error::other)?;
            (
                tree.entries
                    .iter()
                    .filter(|e| !e.mode.is_commit())
                    .map(|e| lookup(e.oid))
                    .collect::<Vec<_>>(),
                &objects,
            )
        }
        gix::objs::Kind::Commit => {
            let commit = gix::objs::CommitRef::from_bytes(&object.data, git.object_hash())
                .map_err(io::Error::other)?;
            let mut values = vec![lookup(commit.tree().as_ref())];
            let shallow = git.shallow_commits().map_err(io::Error::other)?;
            if let Some(graph) = &backend.history_state().map_err(io::Error::other)?.graph {
                let missing = graph.missing.get(&id.to_string());
                values.extend(
                    commit
                        .parents()
                        .filter(|parent| {
                            !missing.is_some_and(|ids| ids.contains(&parent.to_string()))
                        })
                        .map(|parent| history.get(parent.as_bytes())),
                );
            } else if !shallow.is_some_and(|ids| ids.contains(&id)) {
                values.extend(
                    commit
                        .parents()
                        .map(|parent| history.get(parent.as_bytes())),
                );
            }
            (values, &history)
        }
        _ => return Ok(()),
    };
    let value = if values.contains(&Some(true)) {
        Some(true)
    } else if values.iter().all(|v| *v == Some(false)) {
        Some(false)
    } else {
        None
    };
    if is_tree {
        if let Some(value) = value {
            pending.insert(id, value);
        }
    } else {
        objects.put_many(pending.iter().map(|(id, value)| (id.as_bytes(), *value)))?;
        pending.clear();
        if let Some(value) = value {
            destination.put(id.as_bytes(), value)?;
        }
    }
    Ok(())
}
