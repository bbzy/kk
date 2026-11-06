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

//! Incremental, content-addressed summaries of selected Git history.

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;

use blake2::Blake2b512;
use blake2::Digest as _;
use itertools::Itertools as _;
use serde::Deserialize;
use serde::Serialize;

use super::POINTER_LIMIT;
use super::Pointer;
use crate::backend::CommitId;
use crate::commit::Commit;
use crate::content_hash::ContentHash;
use crate::derived_data::DataId;
use crate::derived_data::DerivedData;
use crate::derived_data::DerivedDataStore;
use crate::git::get_git_backend;
use crate::hex_util;
use crate::object_id::ObjectId as _;
use crate::repo::Repo;

/// Complete small pointer candidates reachable from one selected push target.
/// Raw blobs are retained so git-lfs owns decoding, extensions and upload rules.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct PushObjects {
    recognized: bool,
    blobs: Vec<Vec<u8>>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, ContentHash)]
struct Summary {
    recognized: bool,
    node: Option<DataId>,
}

#[derive(Clone, Deserialize, Serialize)]
enum Node {
    Blob(Vec<u8>),
    Union(Vec<DataId>),
}

/// Reuses immutable object summaries across targets, processes and workspaces.
pub struct PushScanner {
    git: gix::Repository,
    root: CommitId,
    shallow: HashSet<gix::ObjectId>,
    graph: Option<crate::shallow::HistoryGraph>,
    store: DerivedDataStore,
    objects: DerivedData<Summary>,
    history: DerivedData<Summary>,
    targets: DerivedData<DataId>,
    summaries: HashMap<gix::ObjectId, Summary>,
    nodes: HashMap<DataId, Node>,
    object_updates: HashMap<gix::ObjectId, Summary>,
    history_updates: HashMap<gix::ObjectId, Summary>,
    durable: bool,
    source_objects: usize,
}

impl PushObjects {
    /// Whether the original native pointer check requires an LFS transfer.
    pub fn is_needed(&self) -> bool {
        self.recognized
    }
}

impl PushScanner {
    /// Loads history boundaries; no cache directories or objects are written yet.
    pub fn load(repo: &dyn Repo) -> io::Result<Self> {
        let backend = get_git_backend(repo.store()).map_err(io::Error::other)?;
        let git = backend.git_repo();
        let mut boundaries = git
            .shallow_commits()
            .map_err(io::Error::other)?
            .map_or_else(Vec::new, |ids| ids.iter().copied().collect_vec());
        boundaries.sort_unstable();
        let mut hash = Blake2b512::new();
        hash.update(b"kk-lfs-history-v1\0");
        for id in &boundaries {
            hash.update(id.as_bytes());
        }
        let graph = backend.history_graph().map_err(io::Error::other)?.cloned();
        hash.update(serde_json::to_vec(&graph)?);
        let context = hex_util::encode_hex(&hash.finalize());
        let store = DerivedDataStore::new_lfs(
            backend
                .git_repo_path()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .to_owned(),
        );
        Ok(Self {
            root: repo.store().root_commit_id().clone(),
            shallow: boundaries.into_iter().collect(),
            graph,
            objects: store.namespace("lfs-objects", "v1")?,
            history: store.namespace("lfs-history", &context)?,
            targets: store.namespace("lfs-targets", &context)?,
            git,
            store,
            summaries: HashMap::new(),
            nodes: HashMap::new(),
            object_updates: HashMap::new(),
            history_updates: HashMap::new(),
            durable: true,
            source_objects: 0,
        })
    }

    /// Computes an exact manifest. Cache failures cause recomputation, while
    /// missing or unreadable source objects remain errors.
    pub fn scan(&mut self, commit: &Commit) -> io::Result<PushObjects> {
        if commit.id() == &self.root {
            return Ok(PushObjects::default());
        }
        let key = commit.id().as_bytes();
        if let Some(result) = self.cached_target(key) {
            tracing::debug!(target = %commit.id().hex(), "LFS manifest cache hit");
            return Ok(result);
        }
        // One root claim only; dependent objects never claim recursively.
        // Unwritable caches must not prevent a correct push.
        let _claim = self.targets.claim(key).ok();
        self.targets.refresh();
        if let Some(result) = self.cached_target(key) {
            return Ok(result);
        }
        self.objects.refresh();
        self.history.refresh();
        let id = gix::ObjectId::from_bytes_or_panic(key);
        let before = self.source_objects;
        let summary = self.summarize(id, true)?;
        let (result, leaves) = if let Some(result) = self.flatten(&summary) {
            result
        } else {
            // A valid index can outlive one of its blocks. Rebuild from source;
            // never interpret a missing dependency as an empty subtree.
            self.summaries.clear();
            self.nodes.clear();
            self.object_updates.clear();
            self.history_updates.clear();
            let summary = self.summarize(id, false)?;
            self.flatten(&summary)
                .expect("fresh nodes are retained in memory")
        };
        // Compact only selected targets, not every historical commit. A future
        // child can then reuse this frontier without traversing old history.
        let compact = Summary {
            recognized: result.recognized,
            node: self.union(leaves)?,
        };
        self.summaries.insert(id, compact.clone());
        self.history_updates.insert(id, compact);
        let bytes = serde_json::to_vec(&result)?;
        let block = self.publish(&bytes);
        if self.durable {
            let mut batch = jj_core::lfs_cache::Batch::default();
            for outcome in [
                self.objects.put_many_in(
                    &mut batch,
                    self.object_updates
                        .iter()
                        .map(|(id, value)| (id.as_bytes(), value.clone())),
                ),
                self.history.put_many_in(
                    &mut batch,
                    self.history_updates
                        .iter()
                        .map(|(id, value)| (id.as_bytes(), value.clone())),
                ),
                self.targets.put_many_in(&mut batch, [(key, block)]),
            ] {
                if let Err(err) = outcome {
                    tracing::debug!(%err, "could not persist LFS derived-data index");
                }
            }
            if let Err(err) = self.store.publish_batch(batch) {
                tracing::debug!(%err, "could not commit LFS push metadata");
            }
        }
        self.object_updates.clear();
        self.history_updates.clear();
        tracing::debug!(
            source_objects = self.source_objects - before,
            candidates = result.blobs.len(),
            "prepared LFS manifest"
        );
        Ok(result)
    }

    fn cached_target(&self, key: &[u8]) -> Option<PushObjects> {
        let id = self.targets.get(key)?;
        serde_json::from_slice(&self.store.read_block(&id)?).ok()
    }

    fn publish(&mut self, bytes: &[u8]) -> DataId {
        match self.store.write_block(bytes) {
            Ok(id) => id,
            Err(err) => {
                tracing::debug!(%err, "could not persist LFS derived-data block");
                self.durable = false;
                DataId::for_bytes(bytes)
            }
        }
    }

    fn node(&mut self, node: Node) -> io::Result<DataId> {
        let bytes = serde_json::to_vec(&node)?;
        let id = self.publish(&bytes);
        self.nodes.insert(id.clone(), node);
        Ok(id)
    }

    fn union(&mut self, mut children: Vec<DataId>) -> io::Result<Option<DataId>> {
        children.sort_unstable();
        children.dedup();
        match children.len() {
            0 => Ok(None),
            1 => Ok(children.pop()),
            _ => self.node(Node::Union(children)).map(Some),
        }
    }

    fn summarize(&mut self, root: gix::ObjectId, use_cache: bool) -> io::Result<Summary> {
        // Iterative postorder keeps deep histories off the native stack.
        let mut pending = vec![(root, gix::objs::Kind::Commit, None::<Vec<gix::ObjectId>>)];
        while let Some((id, kind, children)) = pending.pop() {
            if self.summaries.contains_key(&id) {
                continue;
            }
            let data = if kind == gix::objs::Kind::Commit {
                &self.history
            } else {
                &self.objects
            };
            if use_cache && let Some(value) = data.get(id.as_bytes()) {
                self.summaries.insert(id, value);
                continue;
            }
            let summary = if let Some(children) = children {
                let values = children
                    .iter()
                    .map(|id| self.summaries[id].clone())
                    .collect_vec();
                Summary {
                    recognized: values.iter().any(|value| value.recognized),
                    node: self
                        .union(values.into_iter().filter_map(|value| value.node).collect())?,
                }
            } else if kind == gix::objs::Kind::Blob {
                self.source_objects += 1;
                let header = self.git.find_header(id).map_err(io::Error::other)?;
                if header.kind() != kind {
                    return Err(io::Error::other(format!(
                        "Unexpected object type in LFS history: {id}"
                    )));
                }
                if header.size() >= POINTER_LIMIT {
                    Summary::default()
                } else {
                    let object = self.git.find_object(id).map_err(io::Error::other)?;
                    let recognized = Pointer::parse(&object.data).is_some();
                    // Keep every candidate accepted by git-lfs's preliminary
                    // matcher, including encodings our stricter parser rejects.
                    let candidate =
                        [b"git-lfs".as_slice(), b"hawser", b"git-media"]
                            .iter()
                            .any(|needle| {
                                object
                                    .data
                                    .windows(needle.len())
                                    .any(|part| part == *needle)
                            });
                    let bytes = object.data.clone();
                    drop(object);
                    Summary {
                        recognized,
                        node: if candidate {
                            Some(self.node(Node::Blob(bytes))?)
                        } else {
                            None
                        },
                    }
                }
            } else {
                self.source_objects += 1;
                let object = self.git.find_object(id).map_err(io::Error::other)?;
                if object.kind != kind {
                    return Err(io::Error::other(format!(
                        "Unexpected object type in LFS history: {id}"
                    )));
                }
                let children: Vec<_> = match kind {
                    gix::objs::Kind::Commit => {
                        let commit =
                            gix::objs::CommitRef::from_bytes(&object.data, self.git.object_hash())
                                .map_err(io::Error::other)?;
                        let mut children = vec![(commit.tree(), gix::objs::Kind::Tree)];
                        if let Some(graph) = &self.graph {
                            let missing = graph.missing.get(&id.to_string());
                            children.extend(
                                commit
                                    .parents()
                                    .filter(|parent| {
                                        !missing
                                            .is_some_and(|ids| ids.contains(&parent.to_string()))
                                    })
                                    .map(|id| (id, gix::objs::Kind::Commit)),
                            );
                        } else if !self.shallow.contains(&id) {
                            children
                                .extend(commit.parents().map(|id| (id, gix::objs::Kind::Commit)));
                        }
                        children
                    }
                    gix::objs::Kind::Tree => {
                        gix::objs::TreeRef::from_bytes(&object.data, self.git.object_hash())
                            .map_err(io::Error::other)?
                            .entries
                            .into_iter()
                            .filter(|entry| !entry.mode.is_commit())
                            .map(|entry| {
                                (
                                    entry.oid.to_owned(),
                                    if entry.mode.is_tree() {
                                        gix::objs::Kind::Tree
                                    } else {
                                        gix::objs::Kind::Blob
                                    },
                                )
                            })
                            .collect()
                    }
                    _ => return Err(io::Error::other("unexpected object in LFS history")),
                };
                pending.push((
                    id,
                    kind,
                    Some(children.iter().map(|(id, _)| *id).collect_vec()),
                ));
                pending.extend(children.into_iter().map(|(id, kind)| (id, kind, None)));
                continue;
            };
            if kind == gix::objs::Kind::Commit {
                self.history_updates.insert(id, summary.clone());
            } else {
                self.object_updates.insert(id, summary.clone());
            }
            self.summaries.insert(id, summary);
        }
        Ok(self.summaries[&root].clone())
    }

    fn flatten(&mut self, summary: &Summary) -> Option<(PushObjects, Vec<DataId>)> {
        let mut pending: Vec<_> = summary.node.iter().cloned().collect();
        let mut seen = HashSet::new();
        let mut leaves = Vec::new();
        let mut blobs = BTreeSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            if !self.nodes.contains_key(&id) {
                let node = serde_json::from_slice(&self.store.read_block(&id)?).ok()?;
                self.nodes.insert(id.clone(), node);
            }
            match &self.nodes[&id] {
                Node::Blob(bytes) => {
                    leaves.push(id);
                    blobs.insert(bytes.clone());
                }
                Node::Union(children) => pending.extend(children.iter().cloned()),
            }
        }
        Some((
            PushObjects {
                recognized: summary.recognized,
                blobs: blobs.into_iter().collect(),
            },
            leaves,
        ))
    }
}
