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
use serde::Deserialize;
use serde::Serialize;

const POINTER_LIMIT: u64 = 1024;
use jj_core::backend::Backend as _;
use jj_core::backend::Commit;
use jj_core::backend::Tree;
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
    loaded_nodes: HashMap<gix::ObjectId, Node>,
    history: DerivedData<bool>,
    policies: DerivedData<Vec<String>>,
    dirty_nodes: HashMap<gix::ObjectId, Node>,
    dirty_node_ids: HashSet<gix::ObjectId>,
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
            &backend.history_state().map_err(io::Error::other)?.graph,
        )?);
        let history_inputs = context.clone();
        let context = jj_core::hex_util::encode_hex(&blake2::Blake2b512::digest(&context));
        Ok(Self {
            nodes: store.namespace("lfs-directory-state", "v2")?,
            loaded_nodes: HashMap::new(),
            history: store.namespace("lfs-presence-history-v2", &context)?,
            policies: store.namespace("lfs-path-policies", "v1")?,
            dirty_nodes: HashMap::new(),
            dirty_node_ids: HashSet::new(),
            dirty_history: HashMap::new(),
            history_inputs,
            dirty_policies: HashMap::new(),
            data: store,
        })
    }

    fn cached_node(&mut self, id: gix::ObjectId) -> Option<Node> {
        if let Some(node) = self.loaded_nodes.get(&id) {
            return Some(node.clone());
        }

        let stored = self.nodes.get(id.as_bytes())?;
        let candidates = match stored.candidates {
            Some(block) => serde_json::from_slice(&self.data.read_block(&block)?).ok()?,
            None => BTreeMap::new(),
        };
        let node = Node {
            has_lfs: stored.has_lfs,
            candidates,
        };
        self.loaded_nodes.insert(id, node.clone());
        Some(node)
    }

    fn node(&mut self, backend: &GitBackend, id: gix::ObjectId) -> io::Result<Node> {
        if id.as_bytes() == backend.empty_tree_id().as_bytes() {
            return Ok(Node::default());
        }
        if let Some(node) = self
            .dirty_nodes
            .get(&id)
            .cloned()
            .or_else(|| self.cached_node(id))
        {
            return Ok(node);
        }
        // Imported objects are discovered once, stopping at cached subtrees.
        let git = backend.git_repo();
        let mut pending = vec![(id, false)];
        while let Some((current, expanded)) = pending.pop() {
            if self.dirty_nodes.contains_key(&current) {
                continue;
            }
            if let Some(node) = self.cached_node(current) {
                self.dirty_nodes.insert(current, node);
                continue;
            }
            let header = git.find_header(current).map_err(io::Error::other)?;
            if header.kind() == gix::objs::Kind::Blob && header.size() >= POINTER_LIMIT {
                self.dirty_nodes.insert(current, Node::default());
                self.dirty_node_ids.insert(current);
                continue;
            }
            let object = git.find_object(current).map_err(io::Error::other)?;
            let node = match object.kind {
                gix::objs::Kind::Blob => blob(&object.data),
                gix::objs::Kind::Tree => {
                    let tree = gix::objs::TreeRef::from_bytes(&object.data, git.object_hash())
                        .map_err(io::Error::other)?;
                    if !expanded {
                        pending.push((current, true));
                        for entry in &tree.entries {
                            if !entry.mode.is_commit() {
                                pending.push((entry.oid.to_owned(), false));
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
            self.dirty_node_ids.insert(current);
        }
        Ok(self.dirty_nodes[&id].clone())
    }

    fn history(&self, id: gix::ObjectId) -> Option<bool> {
        self.dirty_history
            .get(&id)
            .copied()
            .or_else(|| self.history.get(id.as_bytes()))
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut entries = Vec::new();
        for id in &self.dirty_node_ids {
            let node = &self.dirty_nodes[id];
            let candidates = if node.candidates.is_empty() {
                None
            } else {
                Some(
                    self.data
                        .write_block(&serde_json::to_vec(&node.candidates)?)?,
                )
            };
            entries.push((
                *id,
                StoredNode {
                    has_lfs: node.has_lfs,
                    candidates,
                },
            ));
        }
        self.nodes.put_many(
            entries
                .iter()
                .map(|(id, node)| (id.as_bytes(), node.clone())),
        )?;
        self.dirty_node_ids.clear();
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
        &backend.history_state().map_err(io::Error::other)?.graph,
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
        if !state.dirty_nodes.contains_key(&id) && state.cached_node(id).is_none() {
            state.dirty_nodes.insert(id, blob(bytes));
            state.dirty_node_ids.insert(id);
        }
    }
}

/// Uses the entries already being written; never reopens the resulting tree.
pub(crate) fn record_tree(backend: &GitBackend, id: gix::ObjectId, tree: &Tree) {
    let result = (|| -> io::Result<()> {
        let mut state = shared(backend)?.lock().unwrap();
        if state.dirty_nodes.contains_key(&id) || state.cached_node(id).is_some() {
            return Ok(());
        }
        let mut node = Node::default();
        for entry in tree.entries() {
            let (id, regular) = match entry.value() {
                TreeValue::File { id, .. } => (id.as_bytes(), true),
                TreeValue::Tree(id) => (id.as_bytes(), true),
                TreeValue::Symlink(id) => (id.as_bytes(), false),
                TreeValue::GitSubmodule(_) => continue,
            };
            let child = state.node(backend, gix::ObjectId::from_bytes_or_panic(id))?;
            extend(&mut node, entry.name().as_internal_str(), &child, regular);
        }
        state.dirty_nodes.insert(id, node);
        state.dirty_node_ids.insert(id);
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
    let graph = &backend.history_state().map_err(io::Error::other)?.graph;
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
            values.push(Some(
                state
                    .node(backend, gix::ObjectId::from_bytes_or_panic(tree.as_bytes()))?
                    .has_lfs,
            ));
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
        let mut value = state.node(backend, commit.tree())?.has_lfs;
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
        let node = state.node(backend, gix::ObjectId::from_bytes_or_panic(id.as_bytes()))?;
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
    let node = shared(backend)?
        .lock()
        .unwrap()
        .node(backend, gix::ObjectId::from_bytes_or_panic(id.as_bytes()))?;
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
            let state = shared(&backend)?.lock().unwrap();
            assert_eq!(
                state.dirty_nodes[&gix::ObjectId::from_bytes_or_panic(second.as_bytes())]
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
            let fresh = GitBackend::load(&settings(), &path)?;
            let mut state = shared(&fresh)?.lock().unwrap();
            let node = state.node(&fresh, gix::ObjectId::from_bytes_or_panic(first.as_bytes()))?;
            assert!(node.has_lfs);
            assert_eq!(node.candidates.get("a"), Some(&pointer.as_bytes().to_vec()));
            assert!(state.dirty_node_ids.is_empty());
        }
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
                .node(&backend, id)?
                .has_lfs
        );
        flush(&backend);
        let cache = backend
            .git_repo_path()
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("lfs-directory-state");
        std::fs::remove_dir_all(cache)?;
        let fresh = GitBackend::load(&settings(), &path)?;
        assert!(!shared(&fresh)?.lock().unwrap().node(&fresh, id)?.has_lfs);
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
                .node(&missing, id)
                .is_err()
        );
        Ok(())
    }
}
