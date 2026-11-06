// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Incremental directory summaries. Missing derived data always means unknown.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::sync::Mutex;

use blake2::Digest as _;
use itertools::EitherOrBoth;
use itertools::Itertools as _;
use serde::Deserialize;
use serde::Serialize;

const POINTER_LIMIT: u64 = 1024;
const CANDIDATE_BRANCHES: &[u8] = b"KKLFC001\n";
use jj_core::backend::Backend as _;
use jj_core::backend::Commit;
use jj_core::backend::Tree;
use jj_core::backend::TreeId;
use jj_core::backend::TreeValue;
use jj_core::content_hash::ContentHash;
use jj_core::derived_data::DataId;
use jj_core::derived_data::DerivedData;
use jj_core::derived_data::DerivedDataStore;
use jj_core::lfs_pointer::Pointer;
use jj_core::object_id::ObjectId as _;

use crate::git_backend::GitBackend;

/// Intrinsic object facts, independent of paths, attributes and working files.
#[derive(Clone, Default, Deserialize, Serialize, ContentHash)]
struct Node {
    has_lfs: bool,
    // Empty files and pointer bytes, relative to this directory (empty for a blob).
    candidates: BTreeMap<String, Vec<u8>>,
}

/// Compact index entries keep unrelated directory contents out of shard reads.
#[derive(Clone, Deserialize, Serialize, ContentHash)]
struct StoredNode {
    has_lfs: bool,
    candidates: Option<DataId>,
}

/// Shared by all object writes and LFS queries using this backend.
pub(crate) struct State {
    data: DerivedDataStore,
    nodes: DerivedData<StoredNode>,
    legacy_nodes: DerivedData<StoredNode>,
    blobs: DerivedData<StoredNode>,
    ordinary_blobs: DerivedData<bool>,
    dirty_ordinary_blobs: HashSet<gix::ObjectId>,
    loaded_nodes: HashMap<gix::ObjectId, Node>,
    history: DerivedData<bool>,
    policies: DerivedData<Vec<String>>,
    dirty_nodes: HashMap<gix::ObjectId, Node>,
    dirty_summaries: HashMap<gix::ObjectId, StoredNode>,
    dirty_node_ids: HashMap<gix::ObjectId, gix::objs::Kind>,
    dirty_history: HashMap<gix::ObjectId, bool>,
    history_inputs: Vec<u8>,
    dirty_policies: HashMap<Vec<u8>, Vec<String>>,
}

fn get_git_backend(store: &jj_core::store::Store) -> io::Result<&GitBackend> {
    store
        .backend_impl::<GitBackend>()
        .ok_or_else(|| io::Error::other("LFS summaries require a Git backend"))
}

impl State {
    fn load(backend: &GitBackend) -> io::Result<Self> {
        let git = backend.git_repo_path();
        let store = DerivedDataStore::new(git.parent().unwrap().parent().unwrap().to_owned());
        let mut context = match std::fs::read(git.join("shallow")) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        context.extend(serde_json::to_vec(
            &backend.history_graph().map_err(io::Error::other)?,
        )?);
        let history_inputs = context.clone();
        let context = jj_core::hex_util::encode_hex(&blake2::Blake2b512::digest(&context));
        Ok(Self {
            nodes: store.namespace("lfs-directory-state", "v5")?,
            legacy_nodes: store.namespace("lfs-directory-state", "v4")?,
            blobs: store.namespace("lfs-blob-state", "v1")?,
            ordinary_blobs: store.namespace("lfs-ordinary-blobs", "v1")?,
            dirty_ordinary_blobs: HashSet::new(),
            loaded_nodes: HashMap::new(),
            history: store.namespace("lfs-presence-history-v2", &context)?,
            policies: store.namespace("lfs-path-policies", "v1")?,
            dirty_nodes: HashMap::new(),
            dirty_summaries: HashMap::new(),
            dirty_node_ids: HashMap::new(),
            dirty_history: HashMap::new(),
            history_inputs,
            dirty_policies: HashMap::new(),
            data: store,
        })
    }

    fn cached_node(&mut self, id: gix::ObjectId, kind: gix::objs::Kind) -> Option<Node> {
        if let Some(node) = self.loaded_nodes.get(&id) {
            return Some(node.clone());
        }
        if kind == gix::objs::Kind::Blob && self.ordinary_blobs.get(id.as_bytes()) == Some(true) {
            let node = Node::default();
            self.loaded_nodes.insert(id, node.clone());
            return Some(node);
        }

        // Directory queries must not load shards containing unrelated blobs.
        let stored = self.stored_node(id, kind)?;
        if kind == gix::objs::Kind::Blob && !stored.has_lfs && stored.candidates.is_none() {
            self.dirty_ordinary_blobs.insert(id);
        }
        let candidates = match stored.candidates {
            Some(block) => read_candidates(&self.data, block)?,
            None => BTreeMap::new(),
        };
        let node = Node {
            has_lfs: stored.has_lfs,
            candidates,
        };
        self.loaded_nodes.insert(id, node.clone());
        Some(node)
    }

    fn stored_node(&mut self, id: gix::ObjectId, kind: gix::objs::Kind) -> Option<StoredNode> {
        if let Some(stored) = self.dirty_summaries.get(&id) {
            return Some(stored.clone());
        }
        if kind != gix::objs::Kind::Tree {
            return self.blobs.get(id.as_bytes());
        }
        if let Some(stored) = self.nodes.get(id.as_bytes()) {
            return Some(stored);
        }
        let stored = self.legacy_nodes.get(id.as_bytes())?;
        self.dirty_summaries.insert(id, stored.clone());
        self.dirty_node_ids.insert(id, kind);
        Some(stored)
    }

    fn store_node(&self, node: &Node) -> io::Result<StoredNode> {
        Ok(StoredNode {
            has_lfs: node.has_lfs,
            candidates: if node.candidates.is_empty() {
                None
            } else {
                Some(
                    self.data
                        .write_block(&encode_candidates(&node.candidates)?)?,
                )
            },
        })
    }

    fn summary(
        &mut self,
        backend: &GitBackend,
        id: gix::ObjectId,
        kind: gix::objs::Kind,
    ) -> io::Result<StoredNode> {
        if let Some(stored) = self.dirty_summaries.get(&id) {
            return Ok(stored.clone());
        }
        // Newly written ordinary blobs are already classified in memory. Their
        // enclosing directory summary is persisted; avoid a separate negative
        // blob publication solely for the write that produced them.
        if kind == gix::objs::Kind::Blob
            && self
                .loaded_nodes
                .get(&id)
                .is_some_and(|node| !node.has_lfs && node.candidates.is_empty())
        {
            return Ok(StoredNode {
                has_lfs: false,
                candidates: None,
            });
        }
        let stored = if let Some(node) = self.dirty_nodes.get(&id) {
            self.store_node(node)?
        } else if kind == gix::objs::Kind::Blob
            && self.ordinary_blobs.get(id.as_bytes()) == Some(true)
        {
            return Ok(StoredNode {
                has_lfs: false,
                candidates: None,
            });
        } else if let Some(stored) = self.stored_node(id, kind) {
            if kind == gix::objs::Kind::Blob && !stored.has_lfs && stored.candidates.is_none() {
                self.dirty_ordinary_blobs.insert(id);
            }
            return Ok(stored);
        } else {
            let node = self.node(backend, id, kind)?;
            self.store_node(&node)?
        };
        self.dirty_summaries.insert(id, stored.clone());
        self.dirty_node_ids.insert(id, kind);
        Ok(stored)
    }

    fn node(
        &mut self,
        backend: &GitBackend,
        id: gix::ObjectId,
        kind: gix::objs::Kind,
    ) -> io::Result<Node> {
        if id.as_bytes() == backend.empty_tree_id().as_bytes() {
            return Ok(Node::default());
        }
        if let Some(node) = self
            .dirty_nodes
            .get(&id)
            .cloned()
            .or_else(|| self.cached_node(id, kind))
        {
            return Ok(node);
        }
        self.dirty_summaries.remove(&id);
        self.dirty_node_ids.remove(&id);
        // Imported objects are discovered once, stopping at cached subtrees.
        let git = backend.git_repo();
        let mut pending = vec![(id, kind, false)];
        while let Some((current, kind, expanded)) = pending.pop() {
            if self.dirty_nodes.contains_key(&current) {
                continue;
            }
            if let Some(node) = self.cached_node(current, kind) {
                self.dirty_nodes.insert(current, node);
                continue;
            }
            self.dirty_summaries.remove(&current);
            self.dirty_node_ids.remove(&current);
            let header = git.find_header(current).map_err(io::Error::other)?;
            if header.kind() == gix::objs::Kind::Blob && header.size() >= POINTER_LIMIT {
                self.dirty_nodes.insert(current, Node::default());
                self.dirty_node_ids.insert(current, gix::objs::Kind::Blob);
                continue;
            }
            let object = git.find_object(current).map_err(io::Error::other)?;
            let node = match object.kind {
                gix::objs::Kind::Blob => blob(&object.data),
                gix::objs::Kind::Tree => {
                    let tree = gix::objs::TreeRef::from_bytes(&object.data, git.object_hash())
                        .map_err(io::Error::other)?;
                    if !expanded {
                        pending.push((current, gix::objs::Kind::Tree, true));
                        for entry in &tree.entries {
                            if !entry.mode.is_commit() {
                                let kind = if entry.mode.is_tree() {
                                    gix::objs::Kind::Tree
                                } else {
                                    gix::objs::Kind::Blob
                                };
                                pending.push((entry.oid.to_owned(), kind, false));
                            }
                        }
                        continue;
                    }
                    let mut node = Node::default();
                    for entry in &tree.entries {
                        if entry.mode.is_commit() {
                            continue;
                        }
                        let child = &self.dirty_nodes[&entry.oid.to_owned()];
                        if let Ok(name) = std::str::from_utf8(entry.filename) {
                            extend(&mut node, name, child, !entry.mode.is_link());
                        } else {
                            // Historical Git names need not be valid working-copy paths.
                            node.has_lfs |= child.has_lfs;
                        }
                    }
                    node
                }
                _ => {
                    return Err(io::Error::other(
                        "Expected a tree or blob for LFS directory state",
                    ));
                }
            };
            self.dirty_nodes.insert(current, node);
            self.dirty_node_ids.insert(current, object.kind);
        }
        Ok(self.dirty_nodes[&id].clone())
    }

    fn reuse_base(
        &mut self,
        backend: &GitBackend,
        base: &TreeId,
        contents: &Tree,
    ) -> io::Result<Option<StoredNode>> {
        if base.as_bytes().len() != backend.empty_tree_id().as_bytes().len() {
            return Ok(None);
        }
        let id = gix::ObjectId::from_bytes_or_panic(base.as_bytes());
        let stored = if base == backend.empty_tree_id() {
            StoredNode {
                has_lfs: false,
                candidates: None,
            }
        } else if let Some(stored) = self.stored_node(id, gix::objs::Kind::Tree) {
            stored
        } else {
            return Ok(None);
        };
        let git = backend.git_repo();
        let object = git.find_object(id).map_err(io::Error::other)?;
        if object.kind != gix::objs::Kind::Tree {
            return Ok(None);
        }
        let tree = gix::objs::TreeRef::from_bytes(&object.data, git.object_hash())
            .map_err(io::Error::other)?;
        // Git sorts directories as if their names end in '/'; backend trees
        // sort by name alone. Compare names in the same order before merging.
        let mut entries: Vec<_> = tree.entries.iter().collect();
        entries.sort_unstable_by(|a, b| a.filename.cmp(b.filename));
        for pair in entries
            .into_iter()
            .merge_join_by(contents.entries(), |old, new| {
                old.filename
                    .cmp(new.name().as_internal_str().as_bytes().into())
            })
        {
            let (old, new) = match pair {
                EitherOrBoth::Both(old, new) => (Some(old), Some(new)),
                EitherOrBoth::Left(old) => (Some(old), None),
                EitherOrBoth::Right(new) => (None, Some(new)),
            };
            let old = old.filter(|entry| !entry.mode.is_commit()).map(|entry| {
                (
                    entry.oid.to_owned(),
                    if entry.mode.is_tree() {
                        gix::objs::Kind::Tree
                    } else {
                        gix::objs::Kind::Blob
                    },
                    !entry.mode.is_link(),
                )
            });
            let new = new
                .and_then(|entry| match entry.value() {
                    TreeValue::File { id, .. } => {
                        Some((id.as_bytes(), gix::objs::Kind::Blob, true))
                    }
                    TreeValue::Tree(id) => Some((id.as_bytes(), gix::objs::Kind::Tree, true)),
                    TreeValue::Symlink(id) => Some((id.as_bytes(), gix::objs::Kind::Blob, false)),
                    TreeValue::GitSubmodule(_) => None,
                })
                .map(|(id, kind, regular)| (gix::ObjectId::from_bytes_or_panic(id), kind, regular));
            if old == new {
                continue;
            }
            // An empty summary proves every old entry contributes no pointer
            // or empty-file candidate. It needs no individual blob lookups.
            let before = if !stored.has_lfs && stored.candidates.is_none() {
                (false, None)
            } else {
                self.contribution(backend, old)?
            };
            if before != self.contribution(backend, new)? {
                return Ok(None);
            }
        }
        Ok(Some(stored))
    }

    fn contribution(
        &mut self,
        backend: &GitBackend,
        entry: Option<(gix::ObjectId, gix::objs::Kind, bool)>,
    ) -> io::Result<(bool, Option<DataId>)> {
        let Some((id, kind, regular)) = entry else {
            return Ok((false, None));
        };
        let summary = self.summary(backend, id, kind)?;
        Ok((
            summary.has_lfs,
            if regular { summary.candidates } else { None },
        ))
    }

    fn tree_has_lfs(&mut self, backend: &GitBackend, id: gix::ObjectId) -> io::Result<bool> {
        if let Some(node) = self
            .dirty_nodes
            .get(&id)
            .or_else(|| self.loaded_nodes.get(&id))
        {
            return Ok(node.has_lfs);
        }
        // The intrinsic classification is complete even when the separately
        // stored candidate list needs rebuilding. Candidate readers validate
        // every referenced block before using any paths.
        if let Some(stored) = self.stored_node(id, gix::objs::Kind::Tree) {
            return Ok(stored.has_lfs);
        }
        Ok(self.node(backend, id, gix::objs::Kind::Tree)?.has_lfs)
    }

    fn history(&self, id: gix::ObjectId) -> Option<bool> {
        self.dirty_history
            .get(&id)
            .copied()
            .or_else(|| self.history.get(id.as_bytes()))
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut trees = Vec::new();
        let mut blobs = Vec::new();
        for (id, kind) in &self.dirty_node_ids {
            let stored = if let Some(stored) = self.dirty_summaries.get(id) {
                stored.clone()
            } else {
                self.store_node(&self.dirty_nodes[id])?
            };
            if *kind == gix::objs::Kind::Blob && !stored.has_lfs && stored.candidates.is_none() {
                self.dirty_ordinary_blobs.insert(*id);
                continue;
            }
            let entries = if *kind == gix::objs::Kind::Tree {
                &mut trees
            } else {
                &mut blobs
            };
            entries.push((*id, stored));
        }
        self.nodes
            .put_many_parallel(trees.iter().map(|(id, node)| (id.as_bytes(), node.clone())))?;
        self.blobs
            .put_many(blobs.iter().map(|(id, node)| (id.as_bytes(), node.clone())))?;
        self.ordinary_blobs.put_many(
            self.dirty_ordinary_blobs
                .iter()
                .map(|id| (id.as_bytes(), true)),
        )?;
        self.dirty_ordinary_blobs.clear();
        self.dirty_node_ids.clear();
        self.dirty_summaries.clear();
        self.loaded_nodes.extend(self.dirty_nodes.drain());
        self.history.put_many(
            self.dirty_history
                .iter()
                .map(|(id, value)| (id.as_bytes(), *value)),
        )?;
        self.dirty_history.clear();
        self.policies.put_many(
            self.dirty_policies
                .iter()
                .map(|(key, paths)| (key.as_slice(), paths.clone())),
        )?;
        self.dirty_policies.clear();
        Ok(())
    }
}

fn encode_candidates(candidates: &BTreeMap<String, Vec<u8>>) -> io::Result<Vec<u8>> {
    // Pointer text and empty blobs are UTF-8. Strings avoid serializing each
    // byte as a separate JSON integer while retaining the exact original bytes.
    let text = candidates
        .iter()
        .map(|(path, bytes)| {
            std::str::from_utf8(bytes)
                .map(|text| (path, text))
                .map_err(io::Error::other)
        })
        .collect::<io::Result<BTreeMap<_, _>>>()?;
    serde_json::to_vec(&text).map_err(io::Error::other)
}

fn decode_candidates(bytes: &[u8]) -> serde_json::Result<BTreeMap<String, Vec<u8>>> {
    let text: BTreeMap<String, String> = serde_json::from_slice(bytes)?;
    Ok(text
        .into_iter()
        .map(|(path, text)| (path, text.into_bytes()))
        .collect())
}

fn read_candidates(data: &DerivedDataStore, block: DataId) -> Option<BTreeMap<String, Vec<u8>>> {
    let mut result = BTreeMap::new();
    let mut pending = vec![(String::new(), block)];
    while let Some((prefix, block)) = pending.pop() {
        let bytes = data.read_block(&block)?;
        if let Some(branches) = bytes.strip_prefix(CANDIDATE_BRANCHES) {
            let branches: Vec<(String, DataId)> = serde_json::from_slice(branches).ok()?;
            pending.extend(branches.into_iter().map(|(name, block)| {
                let path = if name.is_empty() {
                    prefix.clone()
                } else if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };
                (path, block)
            }));
        } else {
            for (suffix, bytes) in decode_candidates(&bytes).ok()? {
                let path = if prefix.is_empty() {
                    suffix
                } else if suffix.is_empty() {
                    prefix.clone()
                } else {
                    format!("{prefix}/{suffix}")
                };
                result.insert(path, bytes);
            }
        }
    }
    Some(result)
}

fn shared(backend: &GitBackend) -> io::Result<&Mutex<State>> {
    backend
        .lfs_state
        .get_or_try_init(|| State::load(backend).map(Mutex::new))
}

fn history_state(backend: &GitBackend) -> io::Result<std::sync::MutexGuard<'_, State>> {
    let mut state = shared(backend)?.lock().unwrap();
    let mut inputs = match std::fs::read(backend.git_repo_path().join("shallow")) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => return Err(err),
    };
    inputs.extend(serde_json::to_vec(
        &backend.history_graph().map_err(io::Error::other)?,
    )?);
    if inputs != state.history_inputs {
        let fresh = State::load(backend)?;
        state.history = fresh.history;
        state.history_inputs = fresh.history_inputs;
        state.dirty_history.clear();
    }
    Ok(state)
}

fn blob(bytes: &[u8]) -> Node {
    let has_lfs = bytes.len() < POINTER_LIMIT as usize && Pointer::parse(bytes).is_some();
    let candidates = if bytes.is_empty() || has_lfs {
        BTreeMap::from([(String::new(), bytes.to_vec())])
    } else {
        BTreeMap::new()
    };
    Node {
        has_lfs,
        candidates,
    }
}

fn extend(node: &mut Node, name: &str, child: &Node, regular: bool) {
    node.has_lfs |= child.has_lfs;
    if regular {
        for (suffix, bytes) in &child.candidates {
            let path = if suffix.is_empty() {
                name.to_owned()
            } else {
                format!("{name}/{suffix}")
            };
            node.candidates.insert(path, bytes.clone());
        }
    }
}

/// Returns the cached LFS classification for a commit.
pub fn get(backend: &GitBackend, id: &[u8]) -> Option<bool> {
    history_state(backend)
        .ok()?
        .history(gix::ObjectId::from_bytes_or_panic(id))
}

pub(crate) fn record_blob(backend: &GitBackend, id: &[u8], bytes: &[u8]) {
    if let Ok(state) = shared(backend) {
        let mut state = state.lock().unwrap();
        let id = gix::ObjectId::from_bytes_or_panic(id);
        let node = blob(bytes);
        if !node.has_lfs && node.candidates.is_empty() {
            state.loaded_nodes.insert(id, node);
            return;
        }
        if !state.dirty_nodes.contains_key(&id)
            && state.cached_node(id, gix::objs::Kind::Blob).is_none()
        {
            state.dirty_nodes.insert(id, node);
            state.dirty_node_ids.insert(id, gix::objs::Kind::Blob);
        }
    }
}

/// Uses the entries already being written; never reopens the resulting tree.
pub(crate) fn record_tree(
    backend: &GitBackend,
    id: gix::ObjectId,
    tree: &Tree,
    base: Option<&TreeId>,
) {
    let result = (|| -> io::Result<()> {
        let mut state = shared(backend)?.lock().unwrap();
        if state.dirty_nodes.contains_key(&id)
            || state.stored_node(id, gix::objs::Kind::Tree).is_some()
        {
            return Ok(());
        }
        if let Some(base) = base
            && let Ok(Some(stored)) = state.reuse_base(backend, base, tree)
        {
            state.dirty_summaries.insert(id, stored);
            state.dirty_node_ids.insert(id, gix::objs::Kind::Tree);
            return Ok(());
        }
        let mut has_lfs = false;
        let mut branches = Vec::new();
        let mut files = Node::default();
        for entry in tree.entries() {
            let (id, regular, kind) = match entry.value() {
                TreeValue::File { id, .. } => (id.as_bytes(), true, gix::objs::Kind::Blob),
                TreeValue::Tree(id) => (id.as_bytes(), true, gix::objs::Kind::Tree),
                TreeValue::Symlink(id) => (id.as_bytes(), false, gix::objs::Kind::Blob),
                TreeValue::GitSubmodule(_) => continue,
            };
            let id = gix::ObjectId::from_bytes_or_panic(id);
            if kind == gix::objs::Kind::Blob {
                let child = state.node(backend, id, kind)?;
                has_lfs |= child.has_lfs;
                extend(&mut files, entry.name().as_internal_str(), &child, regular);
            } else {
                let child = state.summary(backend, id, kind)?;
                has_lfs |= child.has_lfs;
                if let Some(block) = child.candidates {
                    branches.push((entry.name().as_internal_str().to_owned(), block));
                }
            }
        }
        files.has_lfs = has_lfs;
        // Keep adjacent files in a flat block: expanding a directory must not
        // require one small block read per pointer. Only directories form edges.
        let inline = state.store_node(&files)?.candidates;
        let candidates = if branches.is_empty() {
            state.loaded_nodes.insert(id, files);
            inline
        } else {
            if let Some(block) = inline {
                branches.push((String::new(), block));
            }
            let mut bytes = CANDIDATE_BRANCHES.to_vec();
            serde_json::to_writer(&mut bytes, &branches)?;
            Some(state.data.write_block(&bytes)?)
        };
        state.dirty_summaries.insert(
            id,
            StoredNode {
                has_lfs,
                candidates,
            },
        );
        state.dirty_node_ids.insert(id, gix::objs::Kind::Tree);
        Ok(())
    })();
    if let Err(err) = result {
        tracing::debug!(%err, "LFS directory state remains unknown");
    }
}

fn parents(
    backend: &GitBackend,
    id: &[u8],
    parents: impl Iterator<Item = gix::ObjectId>,
) -> io::Result<Vec<gix::ObjectId>> {
    let graph = backend.history_graph().map_err(io::Error::other)?;
    let current = jj_core::backend::CommitId::from_bytes(id);
    if graph.is_none()
        && backend
            .git_repo()
            .shallow_commits()
            .map_err(io::Error::other)?
            .is_some_and(|boundaries| boundaries.contains(&gix::ObjectId::from_bytes_or_panic(id)))
    {
        return Ok(Vec::new());
    }
    let missing = graph
        .as_ref()
        .and_then(|graph| graph.missing.get(&current.hex()));
    Ok(parents
        .filter(|parent| !missing.is_some_and(|missing| missing.contains(&parent.to_string())))
        .collect())
}

/// Reuses tree and parent IDs already available to the commit writer.
pub(crate) fn record_commit(backend: &GitBackend, id: &[u8], commit: &Commit) {
    let result = (|| -> io::Result<()> {
        let mut state = history_state(backend)?;
        let mut values = Vec::new();
        for tree in &commit.root_tree {
            values.push(Some(state.tree_has_lfs(
                backend,
                gix::ObjectId::from_bytes_or_panic(tree.as_bytes()),
            )?));
        }
        for parent in parents(
            backend,
            id,
            commit
                .parents
                .iter()
                .filter(|p| *p != backend.root_commit_id())
                .map(|p| gix::ObjectId::from_bytes_or_panic(p.as_bytes())),
        )? {
            values.push(state.history(parent));
        }
        let value = if values.contains(&Some(true)) {
            Some(true)
        } else if values.iter().all(|v| *v == Some(false)) {
            Some(false)
        } else {
            None
        };
        if let Some(value) = value {
            state
                .dirty_history
                .insert(gix::ObjectId::from_bytes_or_panic(id), value);
        }
        Ok(())
    })();
    if let Err(err) = result {
        tracing::debug!(%err, "LFS history remains unknown");
    }
}

/// Computes missing history summaries without rebuilding an upload manifest.
pub fn discover(backend: &GitBackend, id: &[u8]) -> io::Result<bool> {
    let mut state = history_state(backend)?;
    let git = backend.git_repo();
    let root = gix::ObjectId::from_bytes_or_panic(id);
    let mut pending = vec![(root, false)];
    while let Some((current, expanded)) = pending.pop() {
        if state.history(current).is_some() {
            continue;
        }
        let object = git.find_commit(current).map_err(io::Error::other)?;
        let commit = object.decode().map_err(io::Error::other)?;
        let parents = parents(backend, current.as_bytes(), commit.parents())?;
        if !expanded {
            pending.push((current, true));
            pending.extend(parents.into_iter().map(|p| (p, false)));
            continue;
        }
        let mut value = state.tree_has_lfs(backend, commit.tree())?;
        for parent in parents {
            value |= state.history(parent).expect("parents were processed first");
        }
        state.dirty_history.insert(current, value);
    }
    Ok(state.history(root).expect("root was processed"))
}

/// Returns only empty files and pointer candidates, without walking ordinary files.
pub fn candidates(
    tree: &jj_core::merged_tree::MergedTree,
) -> io::Result<BTreeMap<jj_core::repo_path::RepoPathBuf, Vec<u8>>> {
    let backend = get_git_backend(tree.store()).map_err(io::Error::other)?;
    let mut state = shared(backend)?.lock().unwrap();
    let mut result = BTreeMap::new();
    for id in tree.tree_ids() {
        let node = state.node(
            backend,
            gix::ObjectId::from_bytes_or_panic(id.as_bytes()),
            gix::objs::Kind::Tree,
        )?;
        for (path, bytes) in node.candidates {
            result.insert(
                jj_core::repo_path::RepoPathBuf::from_internal_string(path)
                    .map_err(io::Error::other)?,
                bytes,
            );
        }
    }
    Ok(result)
}

/// Reuses immutable blob classification and bytes captured at write or discovery.
pub fn small_contents(
    store: &jj_core::store::Store,
    id: &jj_core::backend::FileId,
) -> io::Result<Option<Vec<u8>>> {
    let backend = get_git_backend(store).map_err(io::Error::other)?;
    let node = shared(backend)?.lock().unwrap().node(
        backend,
        gix::ObjectId::from_bytes_or_panic(id.as_bytes()),
        gix::objs::Kind::Blob,
    )?;
    Ok(node.candidates.get("").cloned())
}

fn policy_key(
    tree: &jj_core::merged_tree::MergedTree,
    kind: &[u8],
    paths: &BTreeSet<jj_core::repo_path::RepoPathBuf>,
) -> Vec<u8> {
    let mut hash = blake2::Blake2b512::new();
    blake2::Digest::update(&mut hash, kind);
    ContentHash::hash(tree.tree_ids(), &mut hash);
    for path in paths {
        ContentHash::hash(path.as_internal_file_string(), &mut hash);
    }
    hash.finalize().to_vec()
}

/// Returns cached attribute policy paths for the given tree and inputs.
pub fn policy_paths(
    tree: &jj_core::merged_tree::MergedTree,
    kind: &[u8],
    input: &BTreeSet<jj_core::repo_path::RepoPathBuf>,
) -> io::Result<Option<BTreeSet<jj_core::repo_path::RepoPathBuf>>> {
    let backend = get_git_backend(tree.store()).map_err(io::Error::other)?;
    let state = shared(backend)?.lock().unwrap();
    let key = policy_key(tree, kind, input);
    let result = state
        .dirty_policies
        .get(&key)
        .cloned()
        .or_else(|| state.policies.get(&key));
    Ok(result.and_then(|paths| {
        paths
            .into_iter()
            .map(jj_core::repo_path::RepoPathBuf::from_internal_string)
            .collect::<Result<_, _>>()
            .ok()
    }))
}

/// Records attribute policy paths for the given tree and inputs.
pub fn remember_policy(
    tree: &jj_core::merged_tree::MergedTree,
    kind: &[u8],
    input: &BTreeSet<jj_core::repo_path::RepoPathBuf>,
    output: &BTreeSet<jj_core::repo_path::RepoPathBuf>,
) -> io::Result<()> {
    let backend = get_git_backend(tree.store()).map_err(io::Error::other)?;
    shared(backend)?.lock().unwrap().dirty_policies.insert(
        policy_key(tree, kind, input),
        output
            .iter()
            .map(|p| p.as_internal_file_string().to_owned())
            .collect(),
    );
    Ok(())
}

/// Publishes only dirty summaries, once per transaction or completed push scan.
pub fn flush(backend: &GitBackend) {
    if let Some(state) = backend.lfs_state.get()
        && let Err(err) = state.lock().unwrap().flush()
    {
        tracing::debug!(%err, "could not persist LFS directory state");
    }
}

#[cfg(test)]
mod tests {
    use jj_core::backend::FileId;
    use jj_core::repo_path::RepoPath;
    use jj_core::repo_path::RepoPathComponent;
    use pollster::FutureExt as _;

    use super::*;

    fn settings() -> crate::git_backend::GitBackendSettings {
        crate::git_backend::GitBackendSettings {
            git_executable: "git".into(),
            write_change_id_header: false,
            user_name: "Someone".into(),
            user_email: "someone@example.com".into(),
        }
    }

    fn tree(entries: &[(&str, FileId)]) -> Tree {
        Tree::from_sorted_entries(
            entries
                .iter()
                .map(|(name, id)| {
                    (
                        RepoPathComponent::new(name).unwrap().to_owned(),
                        TreeValue::File {
                            id: id.clone(),
                            executable: false,
                            copy_id: jj_core::backend::CopyId::placeholder(),
                        },
                    )
                })
                .collect(),
        )
    }

    fn directory(name: &str, id: jj_core::backend::TreeId) -> Tree {
        Tree::from_sorted_entries(vec![(
            RepoPathComponent::new(name).unwrap().to_owned(),
            TreeValue::Tree(id),
        )])
    }

    #[test]
    fn written_ordinary_blobs_need_no_persisted_negative_facts() -> crate::tests::TestResult {
        for hash in [gix::hash::Kind::Sha1, gix::hash::Kind::Sha256] {
            let temp = crate::tests::new_temp_dir();
            let path = temp.path().join("store");
            std::fs::create_dir(&path)?;
            let backend = GitBackend::init_internal(&settings(), &path, hash)?;
            let first = backend
                .write_file(RepoPath::root(), &mut b"ordinary".as_slice())
                .block_on()?;
            let base = backend
                .write_tree(RepoPath::root(), &tree(&[("file", first)]))
                .block_on()?;
            flush(&backend);
            let second = backend
                .write_file(RepoPath::root(), &mut b"changed ordinary".as_slice())
                .block_on()?;
            let next = backend
                .write_tree_with_base(
                    RepoPath::root(),
                    &tree(&[("file", second.clone())]),
                    Some(&base),
                )
                .block_on()?;
            flush(&backend);
            assert!(!temp.path().join("lfs-ordinary-blobs").exists());
            assert!(!temp.path().join("lfs-blob-state").exists());

            let fresh = GitBackend::load(&settings(), &path)?;
            let mut state = shared(&fresh)?.lock().unwrap();
            let directory = state.node(
                &fresh,
                gix::ObjectId::from_bytes_or_panic(next.as_bytes()),
                gix::objs::Kind::Tree,
            )?;
            assert!(!directory.has_lfs);
            assert!(directory.candidates.is_empty());
            // An independent blob query must still classify the original
            // object correctly when no persisted negative fact exists.
            let file = state.node(
                &fresh,
                gix::ObjectId::from_bytes_or_panic(second.as_bytes()),
                gix::objs::Kind::Blob,
            )?;
            assert!(!file.has_lfs);
            assert!(file.candidates.is_empty());
        }
        Ok(())
    }

    #[test]
    fn ordinary_blob_facts_migrate_without_requiring_the_source_blob() -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let id = backend.git_repo().write_blob(b"ordinary")?.detach();
        shared(&backend)?.lock().unwrap().blobs.put(
            id.as_bytes(),
            StoredNode {
                has_lfs: false,
                candidates: None,
            },
        )?;
        let hex = id.to_string();
        std::fs::remove_file(
            backend
                .git_repo_path()
                .join("objects")
                .join(&hex[..2])
                .join(&hex[2..]),
        )?;
        assert!(
            !shared(&backend)?
                .lock()
                .unwrap()
                .node(&backend, id, gix::objs::Kind::Blob)?
                .has_lfs
        );
        flush(&backend);
        std::fs::remove_dir_all(temp.path().join("lfs-blob-state"))?;
        let fresh = GitBackend::load(&settings(), &path)?;
        assert!(
            !shared(&fresh)?
                .lock()
                .unwrap()
                .node(&fresh, id, gix::objs::Kind::Blob)?
                .has_lfs
        );
        Ok(())
    }

    #[test]
    fn candidate_blocks_preserve_exact_text_and_reject_invalid_encoding() -> io::Result<()> {
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\r\noid sha256:{}\r\nsize 1\r\n",
            "a".repeat(64)
        );
        let candidates = BTreeMap::from([
            ("empty".to_owned(), Vec::new()),
            ("目录/pointer".to_owned(), pointer.into_bytes()),
            ("escaped".to_owned(), b"\"\\\n\t".to_vec()),
        ]);
        let encoded = encode_candidates(&candidates)?;
        assert_eq!(decode_candidates(&encoded)?, candidates);
        assert!(encoded.len() < serde_json::to_vec(&candidates)?.len());
        assert!(decode_candidates(br#"{"file":[118,101]}"#).is_err());
        assert!(decode_candidates(b"incomplete").is_err());
        assert!(encode_candidates(&BTreeMap::from([("file".to_owned(), vec![0xff])])).is_err());
        Ok(())
    }

    #[test]
    fn directory_state_reuses_written_children_and_survives_reopen() -> crate::tests::TestResult {
        for hash in [gix::hash::Kind::Sha1, gix::hash::Kind::Sha256] {
            let temp = crate::tests::new_temp_dir();
            let path = temp.path().join("store");
            std::fs::create_dir(&path)?;
            let backend = GitBackend::init_internal(&settings(), &path, hash)?;
            let pointer = format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
                "a".repeat(64)
            );
            let id = backend
                .write_file(RepoPath::root(), &mut pointer.as_bytes())
                .block_on()?;
            // A directory write must use its children's known state, not reopen blobs.
            let hex = id.hex();
            std::fs::remove_file(
                backend
                    .git_repo_path()
                    .join("objects")
                    .join(&hex[..2])
                    .join(&hex[2..]),
            )?;
            let first = backend
                .write_tree(RepoPath::root(), &tree(&[("a", id.clone())]))
                .block_on()?;
            let second = backend
                .write_tree(RepoPath::root(), &tree(&[("a", id.clone()), ("b", id)]))
                .block_on()?;
            let mut state = shared(&backend)?.lock().unwrap();
            assert_eq!(
                state
                    .node(
                        &backend,
                        gix::ObjectId::from_bytes_or_panic(second.as_bytes()),
                        gix::objs::Kind::Tree
                    )?
                    .candidates
                    .len(),
                2
            );
            assert!(
                !backend
                    .git_repo_path()
                    .parent()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("lfs-directory-state")
                    .exists()
            );
            drop(state);
            flush(&backend);
            // A persisted directory summary is usable without the blob index
            // or the original pointer blob (removed above).
            std::fs::remove_dir_all(path.parent().unwrap().join("lfs-blob-state"))?;
            let fresh = GitBackend::load(&settings(), &path)?;
            let mut state = shared(&fresh)?.lock().unwrap();
            let node = state.node(
                &fresh,
                gix::ObjectId::from_bytes_or_panic(first.as_bytes()),
                gix::objs::Kind::Tree,
            )?;
            assert!(node.has_lfs);
            assert_eq!(node.candidates.len(), 1);
            assert_eq!(node.candidates.get("a"), Some(&pointer.as_bytes().to_vec()));
            assert!(state.dirty_node_ids.is_empty());

            // A legacy flat block remains usable and is migrated without
            // depending on the removed pointer blob or blob index.
            let stored = state.store_node(&node)?;
            let root = gix::ObjectId::from_bytes_or_panic(first.as_bytes());
            state.legacy_nodes.put(root.as_bytes(), stored)?;
            drop(state);
            std::fs::remove_dir_all(temp.path().join("lfs-directory-state/v5"))?;
            let migrated = GitBackend::load(&settings(), &path)?;
            assert_eq!(
                shared(&migrated)?
                    .lock()
                    .unwrap()
                    .node(&migrated, root, gix::objs::Kind::Tree)?
                    .candidates,
                node.candidates
            );
            flush(&migrated);
            std::fs::remove_dir_all(temp.path().join("lfs-directory-state/v4"))?;
            let reopened = GitBackend::load(&settings(), &path)?;
            assert!(
                shared(&reopened)?
                    .lock()
                    .unwrap()
                    .node(&reopened, root, gix::objs::Kind::Tree)?
                    .has_lfs
            );
        }
        Ok(())
    }

    #[test]
    fn directory_branches_reuse_candidates_across_unrelated_edits() -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
            "a".repeat(64)
        );
        let pointer_id = backend
            .write_file(RepoPath::root(), &mut pointer.as_bytes())
            .block_on()?;
        let empty = backend
            .write_file(RepoPath::root(), &mut b"".as_slice())
            .block_on()?;
        let child = backend
            .write_tree(
                RepoPath::root(),
                &tree(&[("empty", empty), ("pointer", pointer_id.clone())]),
            )
            .block_on()?;
        let mut blocks = Vec::new();
        let mut last: Option<TreeId> = None;
        for mut contents in [b"first".as_slice(), b"second".as_slice()] {
            let ordinary = backend
                .write_file(RepoPath::root(), &mut contents)
                .block_on()?;
            let entries = Tree::from_sorted_entries(vec![
                (
                    RepoPathComponent::new("direct")?.to_owned(),
                    TreeValue::File {
                        id: pointer_id.clone(),
                        executable: false,
                        copy_id: jj_core::backend::CopyId::placeholder(),
                    },
                ),
                (
                    RepoPathComponent::new("directory")?.to_owned(),
                    TreeValue::Tree(child.clone()),
                ),
                (
                    RepoPathComponent::new("link")?.to_owned(),
                    TreeValue::Symlink(jj_core::backend::SymlinkId::new(pointer_id.to_bytes())),
                ),
                (
                    RepoPathComponent::new("ordinary")?.to_owned(),
                    TreeValue::File {
                        id: ordinary,
                        executable: false,
                        copy_id: jj_core::backend::CopyId::placeholder(),
                    },
                ),
            ]);
            if let Some(base) = &last {
                assert!(
                    shared(&backend)?
                        .lock()
                        .unwrap()
                        .reuse_base(&backend, base, &entries)?
                        .is_some()
                );
            }
            let id = backend
                .write_tree_with_base(RepoPath::root(), &entries, last.as_ref())
                .block_on()?;
            last = Some(id.clone());
            let mut state = shared(&backend)?.lock().unwrap();
            let id = gix::ObjectId::from_bytes_or_panic(id.as_bytes());
            blocks.push(
                state
                    .summary(&backend, id, gix::objs::Kind::Tree)?
                    .candidates,
            );
            let node = state.node(&backend, id, gix::objs::Kind::Tree)?;
            assert!(node.has_lfs);
            assert_eq!(
                node.candidates,
                BTreeMap::from([
                    ("direct".to_owned(), pointer.as_bytes().to_vec()),
                    ("directory/empty".to_owned(), Vec::new()),
                    ("directory/pointer".to_owned(), pointer.as_bytes().to_vec()),
                ])
            );
        }
        assert!(blocks[0].is_some());
        assert_eq!(blocks[0], blocks[1]);
        let outer = backend
            .write_tree(RepoPath::root(), &directory("outer", last.unwrap()))
            .block_on()?;
        let mut state = shared(&backend)?.lock().unwrap();
        let outer = state.node(
            &backend,
            gix::ObjectId::from_bytes_or_panic(outer.as_bytes()),
            gix::objs::Kind::Tree,
        )?;
        assert_eq!(outer.candidates.len(), 3);
        assert_eq!(
            outer.candidates.get("outer/direct"),
            Some(&pointer.into_bytes())
        );
        Ok(())
    }

    #[test]
    fn empty_base_summary_avoids_unchanged_and_removed_blob_reads() -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let old = backend
            .git_repo()
            .write_blob(b"old ordinary file")?
            .detach();
        let id = FileId::from_bytes(old.as_bytes());
        let base = backend
            .write_tree(
                RepoPath::root(),
                &tree(&[("a", id.clone()), ("z", id.clone())]),
            )
            .block_on()?;
        let replacement = backend
            .write_file(RepoPath::root(), &mut b"replacement".as_slice())
            .block_on()?;
        {
            let mut state = shared(&backend)?.lock().unwrap();
            state.dirty_nodes.remove(&old);
            state.loaded_nodes.remove(&old);
            state.dirty_summaries.remove(&old);
        }
        let hex = old.to_string();
        std::fs::remove_file(
            backend
                .git_repo_path()
                .join("objects")
                .join(&hex[..2])
                .join(&hex[2..]),
        )?;
        let changed = tree(&[("a", replacement), ("z", id)]);
        let rewritten = backend
            .write_tree_with_base(RepoPath::root(), &changed, Some(&base))
            .block_on()?;
        let mut state = shared(&backend)?.lock().unwrap();
        let summary = state
            .stored_node(
                gix::ObjectId::from_bytes_or_panic(rewritten.as_bytes()),
                gix::objs::Kind::Tree,
            )
            .expect("base summary was reused without opening either old blob");
        assert!(!summary.has_lfs);
        assert!(summary.candidates.is_none());
        Ok(())
    }

    #[test]
    fn changed_candidates_and_entry_types_reject_base_reuse() -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
            "a".repeat(64)
        );
        let file = backend
            .write_file(RepoPath::root(), &mut pointer.as_bytes())
            .block_on()?;
        let ordinary = backend
            .write_file(RepoPath::root(), &mut b"ordinary".as_slice())
            .block_on()?;
        let empty = backend
            .write_file(RepoPath::root(), &mut b"".as_slice())
            .block_on()?;
        let base = backend
            .write_tree(
                RepoPath::root(),
                &tree(&[("empty", empty.clone()), ("pointer", file.clone())]),
            )
            .block_on()?;
        let link = Tree::from_sorted_entries(vec![
            (
                RepoPathComponent::new("empty")?.to_owned(),
                TreeValue::File {
                    id: empty.clone(),
                    executable: false,
                    copy_id: jj_core::backend::CopyId::placeholder(),
                },
            ),
            (
                RepoPathComponent::new("pointer")?.to_owned(),
                TreeValue::Symlink(jj_core::backend::SymlinkId::from_bytes(file.as_bytes())),
            ),
        ]);
        for changed in [
            tree(&[("empty", empty.clone())]),
            tree(&[("empty", empty), ("renamed", file.clone())]),
            tree(&[("empty", ordinary.clone()), ("pointer", file)]),
            link,
        ] {
            assert!(
                shared(&backend)?
                    .lock()
                    .unwrap()
                    .reuse_base(&backend, &base, &changed)?
                    .is_none()
            );
            let expected = backend.write_tree(RepoPath::root(), &changed).block_on()?;
            let actual = backend
                .write_tree_with_base(RepoPath::root(), &changed, Some(&base))
                .block_on()?;
            assert_eq!(actual, expected);
        }
        let unknown = TreeId::from_bytes(&[42; 20]);
        let changed = tree(&[("new", ordinary)]);
        assert!(
            shared(&backend)?
                .lock()
                .unwrap()
                .reuse_base(&backend, &unknown, &changed)?
                .is_none()
        );
        assert_eq!(
            backend.write_tree(RepoPath::root(), &changed).block_on()?,
            backend
                .write_tree_with_base(RepoPath::root(), &changed, Some(&unknown))
                .block_on()?
        );
        Ok(())
    }

    #[test]
    fn broken_branch_blocks_rebuild_or_report_missing_source() -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
            "a".repeat(64)
        );
        let file = backend
            .write_file(RepoPath::root(), &mut pointer.as_bytes())
            .block_on()?;
        let child = backend
            .write_tree(RepoPath::root(), &tree(&[("a", file.clone())]))
            .block_on()?;
        let root = backend
            .write_tree(RepoPath::root(), &directory("child", child.clone()))
            .block_on()?;
        let block = shared(&backend)?
            .lock()
            .unwrap()
            .summary(
                &backend,
                gix::ObjectId::from_bytes_or_panic(child.as_bytes()),
                gix::objs::Kind::Tree,
            )?
            .candidates
            .unwrap();
        flush(&backend);
        let encoded = serde_json::to_value(&block)?;
        let hex = encoded.as_str().unwrap();
        let block_path = temp
            .path()
            .join("derived-data/blocks")
            .join(&hex[..2])
            .join(hex);
        std::fs::write(block_path, b"corrupt")?;
        let root = gix::ObjectId::from_bytes_or_panic(root.as_bytes());
        let fresh = GitBackend::load(&settings(), &path)?;
        assert_eq!(
            shared(&fresh)?
                .lock()
                .unwrap()
                .node(&fresh, root, gix::objs::Kind::Tree)?
                .candidates
                .get("child/a"),
            Some(&pointer.into_bytes())
        );
        let hex = file.hex();
        std::fs::remove_file(
            backend
                .git_repo_path()
                .join("objects")
                .join(&hex[..2])
                .join(&hex[2..]),
        )?;
        std::fs::remove_dir_all(temp.path().join("lfs-blob-state"))?;
        let missing = GitBackend::load(&settings(), &path)?;
        assert!(
            shared(&missing)?
                .lock()
                .unwrap()
                .node(&missing, root, gix::objs::Kind::Tree)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn missing_directory_state_rebuilds_but_missing_source_is_an_error() -> crate::tests::TestResult
    {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        // Simulate external Git import, which has no write-time summaries.
        let id = backend.git_repo().write_blob(b"ordinary")?.detach();
        assert!(
            !shared(&backend)?
                .lock()
                .unwrap()
                .node(&backend, id, gix::objs::Kind::Blob)?
                .has_lfs
        );
        flush(&backend);
        let cache = backend
            .git_repo_path()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("lfs-ordinary-blobs");
        std::fs::remove_dir_all(cache)?;
        let fresh = GitBackend::load(&settings(), &path)?;
        assert!(
            !shared(&fresh)?
                .lock()
                .unwrap()
                .node(&fresh, id, gix::objs::Kind::Blob)?
                .has_lfs
        );
        let hex = id.to_string();
        std::fs::remove_file(
            fresh
                .git_repo_path()
                .join("objects")
                .join(&hex[..2])
                .join(&hex[2..]),
        )?;
        let missing = GitBackend::load(&settings(), &path)?;
        assert!(
            shared(&missing)?
                .lock()
                .unwrap()
                .node(&missing, id, gix::objs::Kind::Blob)
                .is_err()
        );
        Ok(())
    }
}
