// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Incremental directory summaries. Missing derived data always means unknown.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::ops::Range;
use std::path::Path;
use std::path::PathBuf;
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
#[derive(Clone, Default)]
struct Node {
    has_lfs: bool,
    // Empty files and pointers, keyed by relative path (empty for a blob).
    // Most nodes have no candidates, so allocate the map on its first entry.
    candidates: Option<Box<BTreeMap<String, Vec<u8>>>>,
}

impl Node {
    fn is_ordinary(&self) -> bool {
        !self.has_lfs && self.candidates.is_none()
    }

    fn blob_candidate(&self) -> Option<Vec<u8>> {
        self.candidates.as_ref()?.get("").cloned()
    }

    #[cfg(test)]
    fn candidates(&self) -> &BTreeMap<String, Vec<u8>> {
        static EMPTY: BTreeMap<String, Vec<u8>> = BTreeMap::new();
        self.candidates.as_deref().unwrap_or(&EMPTY)
    }
}

/// The last fully classified ordinary history root with only directory entries.
/// Git trees with different layouts continue through the regular decoder.
#[derive(Default)]
struct OrdinaryRoot {
    bytes: Vec<u8>,
    oid_offsets: Vec<usize>,
}

impl OrdinaryRoot {
    fn remember(&mut self, bytes: &[u8], tree: &gix::objs::TreeRef<'_>, oid_len: usize) {
        self.bytes.clear();
        self.oid_offsets.clear();
        // Bound the extra memory retained for this one history walk.
        if bytes.len() > 1024 * 1024
            || tree.entries.is_empty()
            || !tree.entries.iter().all(|entry| entry.mode.is_tree())
        {
            return;
        }
        let mut start = 0;
        for _ in &tree.entries {
            let nul = bytes[start..]
                .iter()
                .position(|&byte| byte == 0)
                .expect("decoded tree entry has a NUL-terminated filename");
            let offset = start + nul + 1;
            self.oid_offsets.push(offset);
            start = offset + oid_len;
        }
        self.bytes.extend_from_slice(bytes);
    }

    fn changed_directory(
        &mut self,
        bytes: &[u8],
        oid_len: usize,
    ) -> Option<(usize, gix::ObjectId)> {
        if bytes.len() != self.bytes.len() {
            return None;
        }
        let (group, (old, new)) = self
            .bytes
            .chunks(64)
            .zip(bytes.chunks(64))
            .enumerate()
            .find(|(_, (old, new))| old != new)?;
        let first = group * 64 + old.iter().zip(new).position(|(a, b)| a != b)?;
        let index = self
            .oid_offsets
            .partition_point(|&offset| offset <= first)
            .checked_sub(1)?;
        let start = self.oid_offsets[index];
        let end = start + oid_len;
        // The prefix already matched. Check every byte beyond this exact OID.
        if first >= end || self.bytes[end..] != bytes[end..] {
            return None;
        }
        let oid = &bytes[start..end];
        self.bytes[start..end].copy_from_slice(oid);
        Some((index, gix::ObjectId::from_bytes_or_panic(oid)))
    }
}

/// Compact index entries keep unrelated directory contents out of shard reads.
#[derive(Clone, Deserialize, Serialize, ContentHash)]
struct StoredNode {
    has_lfs: bool,
    candidates: Option<DataId>,
}

// Presence may be known even if the candidate list is unavailable. A miss
// on both lookups is unknown, never proof that a tree is ordinary.
struct TreeLookup {
    presence: Option<bool>,
    summary: Option<StoredNode>,
}

struct RewriteCache {
    trees: HashMap<gix::ObjectId, TreeLookup>,
    _reads: Option<jj_core::lfs_cache::ReadBatch>,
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
    dirty_nodes: gix::hashtable::HashMap<gix::ObjectId, Node>,
    dirty_summaries: HashMap<gix::ObjectId, StoredNode>,
    rewrite: Option<RewriteCache>,
    dirty_node_ids: HashMap<gix::ObjectId, gix::objs::Kind>,
    // None means a newly written commit could not be classified. Its children
    // can reuse that fact until flush, but only proven facts go to disk.
    dirty_history: HashMap<gix::ObjectId, Option<bool>>,
    shallow_file: PathBuf,
    shallow: Vec<u8>,
    shallow_roots: once_cell::unsync::OnceCell<HashSet<gix::ObjectId>>,
    dirty_policies: HashMap<Vec<u8>, Vec<String>>,
    directory_index: Option<jj_core::lfs_directory::DirectoryIndex>,
    directory_paths: HashMap<String, jj_core::lfs_directory::DirectoryId>,
    directory_flags: HashMap<gix::ObjectId, bool>,
    directory_scope: Option<Vec<u8>>,
}

fn get_git_backend(store: &jj_core::store::Store) -> io::Result<&GitBackend> {
    store
        .backend_impl::<GitBackend>()
        .ok_or_else(|| io::Error::other("LFS summaries require a Git backend"))
}

fn read_shallow(path: &Path) -> io::Result<Vec<u8>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

fn history_namespace(
    store: &DerivedDataStore,
    backend: &GitBackend,
    shallow: &[u8],
) -> io::Result<DerivedData<bool>> {
    let mut context = blake2::Blake2b512::new();
    let graph = backend.history_graph().map_err(io::Error::other)?;
    if graph.is_none() {
        // Older writers could retain a cut after the shallow file was
        // truncated at the same mtime. Empty and absent files share a key.
        context.update(b"native-shallow-bytes\0");
    }
    context.update(shallow);
    context.update(serde_json::to_vec(&graph)?);
    let key = jj_core::hex_util::encode_hex(&context.finalize());
    store.namespace("lfs-presence-history-v2", &key)
}

impl State {
    fn load(backend: &GitBackend) -> io::Result<Self> {
        let git = backend.git_repo_path();
        let repository = git.parent().unwrap().parent().unwrap().to_owned();
        let store = match (backend.owner_lfs_cache.as_ref(), backend.owner_metadata()) {
            (Some(cache), _) => DerivedDataStore::with_lfs_cache(repository, cache.clone()),
            (None, Some(scope)) => DerivedDataStore::new_lfs_shared(
                repository,
                scope.database_path().map_err(io::Error::other)?,
                &jj_core::hex_util::encode_hex(&scope.module_id()),
            ),
            (None, None) => DerivedDataStore::new_lfs(repository),
        };
        let shallow_file = backend
            .git_repo()
            .shallow_file()
            .map_err(io::Error::other)?;
        let shallow = read_shallow(&shallow_file)?;
        Ok(Self {
            nodes: store.namespace("lfs-directory-state", "v5")?,
            legacy_nodes: store.namespace("lfs-directory-state", "v4")?,
            blobs: store.namespace("lfs-blob-state", "v1")?,
            ordinary_blobs: store.namespace("lfs-ordinary-blobs", "v1")?,
            dirty_ordinary_blobs: HashSet::new(),
            loaded_nodes: HashMap::new(),
            history: history_namespace(&store, backend, &shallow)?,
            policies: store.namespace("lfs-path-policies", "v1")?,
            dirty_nodes: gix::hashtable::HashMap::default(),
            dirty_summaries: HashMap::new(),
            rewrite: None,
            dirty_node_ids: HashMap::new(),
            dirty_history: HashMap::new(),
            shallow_file,
            shallow,
            shallow_roots: Default::default(),
            dirty_policies: HashMap::new(),
            data: store,
            directory_index: None,
            directory_paths: HashMap::new(),
            directory_flags: HashMap::new(),
            directory_scope: None,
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
            Some(block) => {
                let candidates = read_candidates(&self.data, block)?;
                (!candidates.is_empty()).then(|| Box::new(candidates))
            }
            None => None,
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
        if let Some(hit) = self.rewrite.as_ref().and_then(|cache| cache.trees.get(&id)) {
            return hit.summary.clone();
        }
        let presence =
            jj_core::lfs_directory::presence(self.data.lfs_cache().unwrap(), id.as_bytes());
        let summary = match presence {
            Some((has_lfs, false)) => Some(StoredNode {
                has_lfs,
                candidates: None,
            }),
            _ => self.tree_metadata(id),
        };
        if let Some(cache) = &mut self.rewrite {
            let trees = &mut cache.trees;
            // Neighboring merges tend to revisit the same few trees. Bound
            // memory even when every commit introduces distinct directories.
            if trees.len() == 64 {
                trees.clear();
            }
            trees.insert(
                id,
                TreeLookup {
                    presence: presence
                        .map(|(value, _)| value)
                        .or_else(|| summary.as_ref().map(|s| s.has_lfs)),
                    summary: summary.clone(),
                },
            );
        }
        summary
    }

    fn tree_metadata(&mut self, id: gix::ObjectId) -> Option<StoredNode> {
        if let Some(stored) = self.nodes.get(id.as_bytes()) {
            return Some(stored);
        }
        let stored = self.legacy_nodes.get(id.as_bytes())?;
        self.dirty_summaries.insert(id, stored.clone());
        self.dirty_node_ids.insert(id, gix::objs::Kind::Tree);
        Some(stored)
    }

    fn store_node(&self, node: &Node) -> io::Result<StoredNode> {
        Ok(StoredNode {
            has_lfs: node.has_lfs,
            candidates: node
                .candidates
                .as_deref()
                .map(|candidates| self.data.write_block(&encode_candidates(candidates)?))
                .transpose()?,
        })
    }

    // Only adjacent files are inlined. Historical trees and new tree writes
    // share the same immutable child blocks, even across different parents.
    fn store_directory(
        &self,
        files: &Node,
        mut branches: Vec<(String, DataId)>,
    ) -> io::Result<StoredNode> {
        let mut stored = self.store_node(files)?;
        if !branches.is_empty() {
            if let Some(block) = stored.candidates {
                branches.push((String::new(), block));
            }
            let mut bytes = CANDIDATE_BRANCHES.to_vec();
            serde_json::to_writer(&mut bytes, &branches)?;
            stored.candidates = Some(self.data.write_block(&bytes)?);
        }
        Ok(stored)
    }

    fn summary(
        &mut self,
        backend: &GitBackend,
        id: gix::ObjectId,
        kind: gix::objs::Kind,
    ) -> io::Result<Option<StoredNode>> {
        if let Some(stored) = self.dirty_summaries.get(&id) {
            return Ok(Some(stored.clone()));
        }
        // Newly written ordinary blobs are already classified in memory. Their
        // enclosing directory summary is persisted; avoid a separate negative
        // blob publication solely for the write that produced them.
        if kind == gix::objs::Kind::Blob
            && self
                .loaded_nodes
                .get(&id)
                .is_some_and(|node| !node.has_lfs && node.candidates.is_none())
        {
            return Ok(Some(StoredNode {
                has_lfs: false,
                candidates: None,
            }));
        }
        let stored = if let Some(node) = self.dirty_nodes.get(&id) {
            self.store_node(node)?
        } else if kind == gix::objs::Kind::Blob
            && self.ordinary_blobs.get(id.as_bytes()) == Some(true)
        {
            return Ok(Some(StoredNode {
                has_lfs: false,
                candidates: None,
            }));
        } else if let Some(stored) = self.stored_node(id, kind) {
            if kind == gix::objs::Kind::Blob && !stored.has_lfs && stored.candidates.is_none() {
                self.dirty_ordinary_blobs.insert(id);
            }
            return Ok(Some(stored));
        } else if kind == gix::objs::Kind::Tree {
            // Rewriting a parent must not start a recursive scan of imported
            // history. Leave the parent unknown until a reader needs it.
            return Ok(None);
        } else {
            let node = self.node(backend, id, kind)?;
            self.store_node(&node)?
        };
        self.dirty_summaries.insert(id, stored.clone());
        self.dirty_node_ids.insert(id, kind);
        Ok(Some(stored))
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
        self.walk(backend, id, kind, &mut None, None)?;
        Ok(self.dirty_nodes[&id].clone())
    }

    // Explicit candidate readers need the expanded paths. Discovery for a
    // history walk only needs presence and compact directory summaries.
    fn walk(
        &mut self,
        backend: &GitBackend,
        id: gix::ObjectId,
        kind: gix::objs::Kind,
        reader: &mut Option<gix::Repository>,
        mut ordinary_root: Option<&mut OrdinaryRoot>,
    ) -> io::Result<()> {
        let history = ordinary_root.is_some();
        self.dirty_summaries.remove(&id);
        self.dirty_node_ids.remove(&id);
        // Imported objects are discovered once, stopping at cached subtrees.
        let git = reader.get_or_insert_with(|| {
            let mut git = backend.git_repo();
            if kind == gix::objs::Kind::Tree
                && git
                    .config_snapshot()
                    .integer("core.deltaBaseCacheLimit")
                    .is_none()
                && git
                    .config_snapshot()
                    .integer("gitoxide.core.deltaBaseCacheLimit")
                    .is_none()
            {
                // Keep decoded bases across neighboring files during this tree walk.
                git.objects.set_pack_cache(|| {
                    Box::new(gix::odb::pack::cache::lru::MemoryCappedHashmap::new(
                        1024 * 1024,
                    ))
                });
            }
            git
        });
        let mut pending = vec![(id, kind, false)];
        // Only trees awaiting their children need a range. Keep it off the object stack.
        let mut child_ranges: Vec<(Range<usize>, Option<gix::ObjectId>)> = Vec::new();
        while let Some((current, kind, expanded)) = pending.pop() {
            let children = expanded.then(|| child_ranges.pop().expect("expanded tree has a range"));
            if self.dirty_nodes.contains_key(&current) {
                continue;
            }
            if history && kind == gix::objs::Kind::Tree {
                if let Some(stored) = self.stored_node(current, kind) {
                    self.dirty_summaries.insert(current, stored);
                    continue;
                }
            } else if let Some(node) = self.cached_node(current, kind) {
                self.dirty_nodes.insert(current, node);
                continue;
            }
            self.dirty_summaries.remove(&current);
            self.dirty_node_ids.remove(&current);
            // Expanded frames already parsed this object as a tree.
            if !expanded {
                let header = git.find_header(current).map_err(io::Error::other)?;
                if header.kind() != kind {
                    return Err(io::Error::other(format!(
                        "Unexpected Git object type for {current} during LFS discovery"
                    )));
                }
                if header.kind() == gix::objs::Kind::Blob && header.size() >= POINTER_LIMIT {
                    self.dirty_nodes.insert(current, Node::default());
                    self.dirty_node_ids.insert(current, gix::objs::Kind::Blob);
                    continue;
                }
            }
            let all_ordinary = children.as_ref().is_some_and(|(range, child)| {
                range.is_empty()
                    || child
                        .as_ref()
                        .is_some_and(|id| self.dirty_nodes.get(id).is_some_and(Node::is_ordinary))
            });
            // The first pass validated the tree's contents. Once its remaining
            // children prove ordinary, only the object's presence and kind matter.
            if all_ordinary
                && git.find_header(current).map_err(io::Error::other)?.kind()
                    == gix::objs::Kind::Tree
            {
                self.dirty_nodes.insert(current, Node::default());
                self.dirty_node_ids.insert(current, gix::objs::Kind::Tree);
                continue;
            }
            let object = git.find_object(current).map_err(io::Error::other)?;
            let node = match object.kind {
                gix::objs::Kind::Blob => blob(&object.data),
                gix::objs::Kind::Tree => {
                    let oid_len = git.object_hash().len_in_bytes();
                    let mut root = ordinary_root
                        .as_deref_mut()
                        .filter(|_| current == id && !expanded);
                    if let Some((index, child)) = root
                        .as_mut()
                        .and_then(|root| root.changed_directory(&object.data, oid_len))
                    {
                        // Every unchanged entry contributed nothing to the previous root.
                        pending.push((current, gix::objs::Kind::Tree, true));
                        if !self.dirty_nodes.contains_key(&child) {
                            pending.push((child, gix::objs::Kind::Tree, false));
                        }
                        child_ranges.push((index..index + 1, Some(child)));
                        continue;
                    }
                    let tree = gix::objs::TreeRef::from_bytes(&object.data, git.object_hash())
                        .map_err(io::Error::other)?;
                    if let Some(root) = root {
                        root.remember(&object.data, &tree, oid_len);
                    }
                    let range = if let Some((range, _)) = children {
                        range
                    } else {
                        pending.push((current, gix::objs::Kind::Tree, true));
                        let mut relevant = 0..0;
                        // The stack pops the last entry first. Visit siblings in Git tree order.
                        for (index, entry) in tree.entries.iter().enumerate().rev() {
                            if entry.mode.is_commit() {
                                continue;
                            }
                            if let Some(child) = self.dirty_nodes.get(entry.oid) {
                                if child.is_ordinary() {
                                    continue;
                                }
                            } else {
                                let kind = if entry.mode.is_tree() {
                                    gix::objs::Kind::Tree
                                } else {
                                    gix::objs::Kind::Blob
                                };
                                pending.push((entry.oid.to_owned(), kind, false));
                            }
                            if relevant.is_empty() {
                                relevant.end = index + 1;
                            }
                            relevant.start = index;
                        }
                        let only_child = (relevant.len() == 1)
                            .then(|| tree.entries[relevant.start].oid.to_owned());
                        child_ranges.push((relevant, only_child));
                        continue;
                    };
                    let mut node = Node::default();
                    let mut branches = Vec::new();
                    for entry in &tree.entries[range] {
                        if entry.mode.is_commit() {
                            continue;
                        }
                        if history && entry.mode.is_tree() {
                            let child = entry.oid.to_owned();
                            let summary = if let Some(stored) = self.dirty_summaries.get(&child) {
                                stored
                            } else {
                                let stored = self.store_node(&self.dirty_nodes[&child])?;
                                self.dirty_summaries.entry(child).or_insert(stored)
                            };
                            node.has_lfs |= summary.has_lfs;
                            if let Some(block) = &summary.candidates
                                && let Ok(name) = std::str::from_utf8(entry.filename)
                            {
                                branches.push((name.to_owned(), block.clone()));
                            }
                            continue;
                        }
                        let child = &self.dirty_nodes[&entry.oid.to_owned()];
                        if child.candidates.is_some()
                            && !entry.mode.is_link()
                            && let Ok(name) = std::str::from_utf8(entry.filename)
                        {
                            extend(&mut node, name, child, true);
                        } else {
                            // Historical Git names need not be valid working-copy paths.
                            node.has_lfs |= child.has_lfs;
                        }
                    }
                    if !branches.is_empty() {
                        let stored = self.store_directory(&node, branches)?;
                        self.dirty_summaries.insert(current, stored);
                        self.dirty_node_ids.insert(current, kind);
                        continue;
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
        Ok(())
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
                Some((false, None))
            } else {
                self.contribution(backend, old)?
            };
            if before.is_none() || before != self.contribution(backend, new)? {
                return Ok(None);
            }
        }
        Ok(Some(stored))
    }

    fn contribution(
        &mut self,
        backend: &GitBackend,
        entry: Option<(gix::ObjectId, gix::objs::Kind, bool)>,
    ) -> io::Result<Option<(bool, Option<DataId>)>> {
        let Some((id, kind, regular)) = entry else {
            return Ok(Some((false, None)));
        };
        Ok(self.summary(backend, id, kind)?.map(|summary| {
            (
                summary.has_lfs,
                if regular { summary.candidates } else { None },
            )
        }))
    }

    fn memory_presence(&self, id: gix::ObjectId) -> Option<bool> {
        self.directory_flags
            .get(&id)
            .copied()
            .or_else(|| self.dirty_nodes.get(&id).map(|node| node.has_lfs))
            .or_else(|| self.loaded_nodes.get(&id).map(|node| node.has_lfs))
            .or_else(|| self.dirty_summaries.get(&id).map(|node| node.has_lfs))
    }

    fn cached_tree_has_lfs(&mut self, id: gix::ObjectId) -> Option<bool> {
        if let Some(value) = self.memory_presence(id) {
            return Some(value);
        }
        if let Some(hit) = self.rewrite.as_ref().and_then(|cache| cache.trees.get(&id)) {
            return hit.presence;
        }
        if let Some((value, _)) =
            jj_core::lfs_directory::presence(self.data.lfs_cache().unwrap(), id.as_bytes())
        {
            return Some(value);
        }
        // The intrinsic classification is complete even when the separately
        // stored candidate list needs rebuilding. Candidate readers validate
        // every referenced block before using any paths.
        self.tree_metadata(id).map(|stored| stored.has_lfs)
    }

    // A single immutable subtree with a pointer proves that the tip contains
    // LFS content. Bound this optional probe so a cold or ordinary tree still
    // uses the regular history walk. A miss never establishes absence.
    fn has_cached_lfs_subtree(&mut self, git: &gix::Repository, root: gix::ObjectId) -> bool {
        let mut remaining = 64;
        let mut trees = vec![root];
        let mut next = 0;
        while let Some(&id) = trees.get(next) {
            next += 1;
            match self.cached_tree_has_lfs(id) {
                Some(true) => return true,
                Some(false) => continue,
                None => {}
            }
            if remaining == 0 {
                continue;
            }
            let Ok(tree) = git.find_tree(id) else {
                return false;
            };
            for entry in tree.iter().take(remaining) {
                let Ok(entry) = entry else {
                    return false;
                };
                remaining -= 1;
                if entry.mode().is_tree() {
                    trees.push(entry.id().detach());
                }
            }
        }
        false
    }

    fn tree_has_lfs(
        &mut self,
        backend: &GitBackend,
        id: gix::ObjectId,
        reader: &mut Option<gix::Repository>,
        previous_root: &mut OrdinaryRoot,
    ) -> io::Result<bool> {
        if let Some(value) = self.cached_tree_has_lfs(id) {
            return Ok(value);
        }
        // Only a completed ordinary root can supply a template for another commit.
        let mut root = std::mem::take(previous_root);
        if id.as_bytes() == backend.empty_tree_id().as_bytes() {
            return Ok(false);
        }
        self.walk(backend, id, gix::objs::Kind::Tree, reader, Some(&mut root))?;
        if let Some(summary) = self.dirty_summaries.get(&id) {
            return Ok(summary.has_lfs);
        }
        let node = &self.dirty_nodes[&id];
        if node.is_ordinary() {
            *previous_root = root;
        }
        Ok(node.has_lfs)
    }

    // Read the edges from the same bytes that identify this history cache.
    // gix's shared shallow snapshot is keyed by mtime and can be stale even
    // when history_state() has already switched to a new cache namespace.
    fn visible_parents(
        &self,
        backend: &GitBackend,
        current: gix::ObjectId,
        parents: impl Iterator<Item = gix::ObjectId>,
    ) -> io::Result<Vec<gix::ObjectId>> {
        if let Some(graph) = backend.history_graph().map_err(io::Error::other)? {
            if let Some(missing) = graph.missing.get(&current.to_string()) {
                return Ok(parents
                    .filter(|p| !missing.contains(&p.to_string()))
                    .collect());
            }
        } else if !self.shallow.is_empty() {
            let boundaries = self.shallow_roots.get_or_try_init(|| {
                use gix::bstr::ByteSlice as _;
                self.shallow
                    .lines()
                    .map(gix::ObjectId::from_hex)
                    .collect::<Result<_, _>>()
                    .map_err(io::Error::other)
            })?;
            if boundaries.contains(&current) {
                return Ok(Vec::new());
            }
        }
        Ok(parents.collect())
    }

    fn history(&self, id: gix::ObjectId) -> Option<bool> {
        self.dirty_history
            .get(&id)
            .copied()
            .unwrap_or_else(|| self.history.get(id.as_bytes()))
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(cache) = &mut self.rewrite {
            cache.trees.clear();
        }
        let mut batch = jj_core::lfs_cache::Batch::default();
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
        self.nodes.put_many_in(
            &mut batch,
            trees.iter().map(|(id, node)| (id.as_bytes(), node.clone())),
        )?;
        self.blobs.put_many_in(
            &mut batch,
            blobs.iter().map(|(id, node)| (id.as_bytes(), node.clone())),
        )?;
        self.ordinary_blobs.put_repeated_in(
            &mut batch,
            self.dirty_ordinary_blobs.iter().map(|id| id.as_bytes()),
            true,
        )?;
        self.history.put_many_in(
            &mut batch,
            self.dirty_history
                .iter()
                .filter_map(|(id, value)| value.map(|value| (id.as_bytes(), value))),
        )?;
        self.policies.put_many_in(
            &mut batch,
            self.dirty_policies
                .iter()
                .map(|(key, paths)| (key.as_slice(), paths.clone())),
        )?;
        if let Some(index) = &mut self.directory_index {
            index.append(&mut batch)?;
        }
        self.data.publish_batch(batch)?;
        if let Some(index) = &mut self.directory_index {
            index.published()?;
        }
        self.dirty_ordinary_blobs.clear();
        self.dirty_node_ids.clear();
        self.dirty_summaries.clear();
        self.loaded_nodes.extend(self.dirty_nodes.drain());
        self.dirty_history.clear();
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

pub(crate) fn begin_rewrite(backend: &GitBackend) {
    if let Ok(state) = shared(backend) {
        let mut state = state.lock().unwrap();
        state.rewrite = Some(RewriteCache {
            trees: HashMap::new(),
            _reads: state.data.lfs_cache().unwrap().batch_reads(),
        });
    }
}

pub(crate) fn end_rewrite(backend: &GitBackend) {
    if let Some(state) = backend.lfs_state.get()
        && let Ok(mut state) = state.lock()
    {
        state.rewrite = None;
    }
}

fn history_state(backend: &GitBackend) -> io::Result<std::sync::MutexGuard<'_, State>> {
    let mut state = shared(backend)?.lock().unwrap();
    // Both the Git configuration and the projected graph are fixed for
    // this backend. The native shallow file can change between any two calls.
    let shallow = read_shallow(&state.shallow_file)?;
    if shallow != state.shallow {
        state.history = history_namespace(&state.data, backend, &shallow)?;
        state.shallow = shallow;
        state.shallow_roots.take();
        state.dirty_history.clear();
    }
    Ok(state)
}

fn blob(bytes: &[u8]) -> Node {
    let has_lfs = bytes.len() < POINTER_LIMIT as usize && Pointer::parse(bytes).is_some();
    let candidates = (bytes.is_empty() || has_lfs)
        .then(|| Box::new(BTreeMap::from([(String::new(), bytes.to_vec())])));
    Node {
        has_lfs,
        candidates,
    }
}

fn extend(node: &mut Node, name: &str, child: &Node, regular: bool) {
    node.has_lfs |= child.has_lfs;
    if regular && let Some(child_candidates) = child.candidates.as_deref() {
        let candidates = node.candidates.get_or_insert_with(Default::default);
        for (suffix, bytes) in child_candidates {
            let path = if suffix.is_empty() {
                name.to_owned()
            } else {
                format!("{name}/{suffix}")
            };
            candidates.insert(path, bytes.clone());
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
        remember_blob(&mut state.lock().unwrap(), id, bytes);
    }
}

/// Restaging an existing blob need not read or publish a persistent cache
/// entry. Keep its classification for any changed directory in this snapshot.
pub(crate) fn record_existing_blob(backend: &GitBackend, id: gix::ObjectId, bytes: &[u8]) {
    if let Ok(state) = shared(backend) {
        state.lock().unwrap().loaded_nodes.insert(id, blob(bytes));
    }
}

/// Reuses bytes already read by checkout without initializing an unused cache.
pub(crate) fn record_read_blob(backend: &GitBackend, id: &[u8], bytes: &[u8]) {
    if let Some(state) = backend.lfs_state.get() {
        remember_blob(&mut state.lock().unwrap(), id, bytes);
    }
}

fn remember_blob(state: &mut State, id: &[u8], bytes: &[u8]) {
    let id = gix::ObjectId::from_bytes_or_panic(id);
    let node = blob(bytes);
    if !node.has_lfs && node.candidates.is_none() {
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

/// Uses the entries already being written; never reopens the resulting tree.
pub(crate) fn record_tree_at(
    backend: &GitBackend,
    id: gix::ObjectId,
    path: &jj_core::repo_path::RepoPath,
    tree: &Tree,
    base: Option<&TreeId>,
    changes: Option<&[jj_core::backend::TreeEntryChange]>,
    scope: Option<&[u8]>,
) {
    if !update_index(backend, scope, |state, index| {
        state.update_directory(backend, index, id, path, tree, base, changes)?;
        Ok(true)
    }) {
        record_tree(backend, id, tree, base);
    }
}

fn update_index(
    backend: &GitBackend,
    scope: Option<&[u8]>,
    apply: impl FnOnce(&mut State, &mut jj_core::lfs_directory::DirectoryIndex) -> io::Result<bool>,
) -> bool {
    let Ok(state) = shared(backend) else {
        return false;
    };
    let mut state = state.lock().unwrap();
    if scope.is_none() || scope != state.directory_scope.as_deref() {
        return false;
    }

    let Some(mut index) = state.directory_index.take() else {
        return false;
    };
    match apply(&mut state, &mut index) {
        Ok(updated) => {
            state.directory_index = Some(index);
            updated
        }
        Err(err) => {
            // Never publish a partially updated index.
            tracing::debug!(%err,"stable LFS directory cache update failed");
            false
        }
    }
}

/// Starts a working-copy directory cache scope, independently of other workspaces.
pub fn begin_snapshot(backend: &GitBackend, scope: &[u8], tree: &jj_core::merged_tree::MergedTree) {
    let result = (|| -> io::Result<()> {
        let mut state = shared(backend)?.lock().unwrap();
        state.directory_index = None;
        state.directory_scope = None;
        state.directory_paths.clear();
        state.directory_flags.clear();
        let Some(root) = tree.tree_ids().as_resolved() else {
            return Ok(());
        };
        let cache = state.data.lfs_cache().unwrap().clone();
        let (mut index, valid) =
            jj_core::lfs_directory::DirectoryIndex::load(cache, scope.to_vec(), root.as_bytes())?;
        let root_id = index.root;
        state.directory_paths.insert(String::new(), root_id);
        if !valid {
            state.build_directory(
                backend,
                &mut index,
                root_id,
                gix::ObjectId::from_bytes_or_panic(root.as_bytes()),
                "",
                false,
            )?;
        }
        state.directory_index = Some(index);
        state.directory_scope = Some(scope.to_vec());
        Ok(())
    })();
    if let Err(err) = result {
        tracing::debug!(%err,"could not initialize stable LFS directory cache");
    }
}

/// Reconciles final root-only edits (such as a regenerated manifest) into the scope.
pub async fn reconcile_snapshot(
    backend: &GitBackend,
    scope: &[u8],
    old: &jj_core::merged_tree::MergedTree,
    new: &jj_core::merged_tree::MergedTree,
) {
    let result = async {
        let (Some(old_root), Some(new_root)) =
            (old.tree_ids().as_resolved(), new.tree_ids().as_resolved())
        else {
            return Ok::<_, io::Error>(());
        };
        if old_root == new_root {
            return Ok(());
        }
        {
            let mut state = shared(backend)?.lock().unwrap();
            if state.directory_scope.as_deref() == Some(scope)
                && let Some(index) = state.directory_index.as_mut()
                && index
                    .directory(index.root)
                    .is_ok_and(|node| node.git_oid == new_root.as_bytes())
            {
                return Ok(());
            }
        }
        begin_snapshot(backend, scope, old);
        if shared(backend)?.lock().unwrap().directory_index.is_none() {
            return Ok(());
        }
        enum Work {
            Read(jj_core::repo_path::RepoPathBuf, TreeId, TreeId),
            Publish(
                jj_core::repo_path::RepoPathBuf,
                TreeId,
                jj_core::tree::Tree,
                Vec<jj_core::backend::TreeEntryChange>,
            ),
        }
        let checkout = checkout_changes(old, new).unwrap_or_default();
        let mut pending = vec![Work::Read(
            jj_core::repo_path::RepoPathBuf::root(),
            old_root.clone(),
            new_root.clone(),
        )];
        while let Some(work) = pending.pop() {
            match work {
                Work::Read(path, base, oid) => {
                    if base == oid {
                        continue;
                    }

                    // A completed file diff is sufficient for leaf edits in an
                    // indexed directory. Keep the full walk for subtree edits,
                    // including moves and directory/file replacements.
                    if let Some(changes) = checkout.get(&path)
                        && leaf_changes(changes)
                        && reconcile_leaves(backend, scope, &path, &base, &oid, changes)
                    {
                        continue;
                    }

                    let before = old
                        .store()
                        .get_tree(path.clone(), &base)
                        .await
                        .map_err(io::Error::other)?;
                    let after = new
                        .store()
                        .get_tree(path.clone(), &oid)
                        .await
                        .map_err(io::Error::other)?;
                    let mut changes = Vec::new();
                    for pair in before
                        .data()
                        .entries()
                        .merge_join_by(after.data().entries(), |a, b| a.name().cmp(b.name()))
                    {
                        let (name, before, after) = match pair {
                            EitherOrBoth::Left(entry) => {
                                (entry.name().to_owned(), Some(entry.value().clone()), None)
                            }
                            EitherOrBoth::Right(entry) => {
                                (entry.name().to_owned(), None, Some(entry.value().clone()))
                            }
                            EitherOrBoth::Both(a, b) => (
                                a.name().to_owned(),
                                Some(a.value().clone()),
                                Some(b.value().clone()),
                            ),
                        };
                        if before != after {
                            changes.push(jj_core::backend::TreeEntryChange {
                                name,
                                before,
                                after,
                            });
                        }
                    }
                    let children: Vec<_> = changes
                        .iter()
                        .filter_map(|change| {
                            let Some(TreeValue::Tree(oid)) = &change.after else {
                                return None;
                            };
                            let base = match &change.before {
                                Some(TreeValue::Tree(base)) => base.clone(),
                                _ => old.store().empty_tree_id().clone(),
                            };
                            Some(Work::Read(path.join(&change.name), base, oid.clone()))
                        })
                        .collect();
                    pending.push(Work::Publish(path, base, after, changes));
                    pending.extend(children);
                }
                Work::Publish(path, base, tree, changes) => record_tree_at(
                    backend,
                    gix::ObjectId::from_bytes_or_panic(tree.id().as_bytes()),
                    &path,
                    tree.data(),
                    Some(&base),
                    Some(&changes),
                    Some(scope),
                ),
            }
        }
        Ok(())
    }
    .await;
    if let Err(err) = result {
        tracing::debug!(%err,"could not reconcile switched LFS directory cache");
    }
}

fn checkout_changes(
    old: &jj_core::merged_tree::MergedTree,
    new: &jj_core::merged_tree::MergedTree,
) -> Option<HashMap<jj_core::repo_path::RepoPathBuf, Vec<jj_core::backend::TreeEntryChange>>> {
    let mut by_dir = HashMap::new();
    for (path, values) in old.cached_checkout_diff(new)? {
        let Some((dir, name)) = path.split() else {
            continue;
        };
        let entries = by_dir.entry(dir.to_owned()).or_insert_with(Vec::new);
        entries.push(jj_core::backend::TreeEntryChange {
            name: name.to_owned(),
            before: values.before.into_resolved().ok()?,
            after: values.after.into_resolved().ok()?,
        });
    }

    Some(by_dir)
}

fn leaf_changes(changes: &[jj_core::backend::TreeEntryChange]) -> bool {
    changes.iter().all(|change| {
        !matches!(change.before, Some(TreeValue::Tree(_)))
            && !matches!(change.after, Some(TreeValue::Tree(_)))
    })
}

fn reconcile_leaves(
    backend: &GitBackend,
    scope: &[u8],
    path: &jj_core::repo_path::RepoPath,
    base: &TreeId,
    oid: &TreeId,
    changes: &[jj_core::backend::TreeEntryChange],
) -> bool {
    update_index(backend, Some(scope), |state, index| {
        let id = state.directory_id(index, path.as_internal_file_string())?;
        if index.directory(id)?.git_oid != base.as_bytes() {
            return Ok(false);
        }

        state.update_leaves(
            backend,
            index,
            id,
            gix::ObjectId::from_bytes_or_panic(oid.as_bytes()),
            changes,
        )?;
        Ok(true)
    })
}

/// Reconciles final root-only edits (such as a regenerated manifest) into the scope.
pub async fn finish_snapshot(
    backend: &GitBackend,
    scope: &[u8],
    tree: &jj_core::merged_tree::MergedTree,
) {
    let result = async {
        let Some(root) = tree.tree_ids().as_resolved() else {
            return Ok::<_, io::Error>(());
        };
        {
            let mut state = shared(backend)?.lock().unwrap();
            if state.directory_scope.as_deref() != Some(scope) {
                return Ok(());
            }
            let Some(index) = state.directory_index.as_mut() else {
                return Ok(());
            };
            if index
                .directory(index.root)
                .is_ok_and(|node| node.git_oid == root.as_bytes())
            {
                return Ok(());
            }
        }
        let contents = tree
            .store()
            .get_tree(jj_core::repo_path::RepoPathBuf::root(), root)
            .await
            .map_err(io::Error::other)?;
        record_tree_at(
            backend,
            gix::ObjectId::from_bytes_or_panic(root.as_bytes()),
            jj_core::repo_path::RepoPath::root(),
            contents.data(),
            None,
            None,
            Some(scope),
        );
        Ok(())
    }
    .await;
    if let Err(err) = result {
        tracing::debug!(%err,"could not finalize stable LFS directory cache");
    }
}

impl State {
    fn build_directory(
        &mut self,
        backend: &GitBackend,
        index: &mut jj_core::lfs_directory::DirectoryIndex,
        node: jj_core::lfs_directory::DirectoryId,
        oid: gix::ObjectId,
        path: &str,
        known_empty: bool,
    ) -> io::Result<()> {
        // This fallback replaces a complete subtree, including removed names.
        for name in index.names(node)? {
            index.set(node, &name, None)?;
        }
        if oid.as_bytes() == backend.empty_tree_id().as_bytes() {
            index.set_oid(node, oid.as_bytes())?;
            self.directory_flags.insert(oid, false);
            return Ok(());
        }
        let empty = known_empty
            || self
                .stored_node(oid, gix::objs::Kind::Tree)
                .is_some_and(|value| !value.has_lfs && value.candidates.is_none());
        let git = backend.git_repo();
        let object = git.find_object(oid).map_err(io::Error::other)?;
        let tree = gix::objs::TreeRef::from_bytes(&object.data, git.object_hash())
            .map_err(io::Error::other)?;
        for entry in tree.entries {
            let name = std::str::from_utf8(entry.filename).map_err(io::Error::other)?;
            let value = if entry.mode.is_tree() {
                let child = index.create(entry.oid.as_bytes());
                let child_path = if path.is_empty() {
                    name.to_owned()
                } else {
                    format!("{path}/{name}")
                };
                self.directory_paths.insert(child_path.clone(), child);
                self.build_directory(
                    backend,
                    index,
                    child,
                    entry.oid.to_owned(),
                    &child_path,
                    empty,
                )?;
                let summary = index.directory(child)?;
                Some(jj_core::lfs_directory::Entry::Directory(
                    child,
                    summary.has_lfs(),
                    summary.has_candidates(),
                ))
            } else if empty || entry.mode.is_commit() {
                None
            } else {
                let value = self.node(backend, entry.oid.to_owned(), gix::objs::Kind::Blob)?;
                Some(jj_core::lfs_directory::Entry::File(
                    value.has_lfs,
                    (!entry.mode.is_link())
                        .then(|| value.blob_candidate())
                        .flatten(),
                ))
            };
            index.set(node, name, value)?;
        }
        index.set_oid(node, oid.as_bytes())?;
        self.directory_flags
            .insert(oid, index.directory(node)?.has_lfs());
        Ok(())
    }

    fn directory_id(
        &mut self,
        index: &mut jj_core::lfs_directory::DirectoryIndex,
        path: &str,
    ) -> io::Result<jj_core::lfs_directory::DirectoryId> {
        if let Some(id) = self.directory_paths.get(path) {
            return Ok(*id);
        }
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        let parent = self.directory_id(index, parent)?;
        let id = match index.entry(parent, name)? {
            Some(jj_core::lfs_directory::Entry::Directory(id, _, _)) => id,
            _ => index.create(&[]),
        };
        self.directory_paths.insert(path.to_owned(), id);
        Ok(id)
    }

    fn update_directory(
        &mut self,
        backend: &GitBackend,
        index: &mut jj_core::lfs_directory::DirectoryIndex,
        oid: gix::ObjectId,
        path: &jj_core::repo_path::RepoPath,
        tree: &Tree,
        base: Option<&TreeId>,
        changes: Option<&[jj_core::backend::TreeEntryChange]>,
    ) -> io::Result<()> {
        use jj_core::lfs_directory::Entry;
        let path = path.as_internal_file_string();
        let mut id = self.directory_id(index, path)?;
        let previous = index.directory(id)?;
        let complete = base.is_some_and(|base| base.as_bytes() == previous.git_oid);
        if !complete
            && base.is_some_and(|base| base == backend.empty_tree_id())
            && !previous.git_oid.is_empty()
        {
            id = index.create(&[]);
            self.directory_paths.insert(path.to_owned(), id);
        }

        if complete
            && let Some(changes) = changes
            && changes.len() >= 16
            && leaf_changes(changes)
        {
            return self.update_leaves(backend, index, id, oid, changes);
        }

        let names: Vec<_> = if complete {
            changes.map(|changes| {
                changes
                    .iter()
                    .map(|change| change.name.as_internal_str().to_owned())
                    .collect()
            })
        } else {
            None
        }
        .unwrap_or_else(|| {
            let mut names = index.names(id).unwrap_or_default();
            names.extend(
                tree.entries()
                    .map(|entry| entry.name().as_internal_str().to_owned()),
            );
            names.sort_unstable();
            names.dedup();
            names
        });
        // A same-directory move whose old name disappears can retain its node.
        let mut moved = HashMap::new();
        if let Some(changes) = changes {
            for change in changes {
                if let Some(TreeValue::Tree(old)) = &change.before
                    && change.after.is_none()
                    && let Some(Entry::Directory(id, _, _)) =
                        index.entry(id, change.name.as_internal_str())?
                {
                    moved.insert(old.as_bytes().to_vec(), id);
                }
            }
        }
        for name in names {
            let component =
                jj_core::repo_path::RepoPathComponent::new(&name).map_err(io::Error::other)?;
            let value = match tree.value(component) {
                Some(TreeValue::Tree(child_oid)) => {
                    let child_path = if path.is_empty() {
                        name.clone()
                    } else {
                        format!("{path}/{name}")
                    };
                    let child = if let Some(child) = moved.remove(child_oid.as_bytes()) {
                        self.directory_paths.insert(child_path.clone(), child);
                        child
                    } else {
                        self.directory_id(index, &child_path)?
                    };
                    if index.directory(child)?.git_oid != child_oid.as_bytes() {
                        self.build_directory(
                            backend,
                            index,
                            child,
                            gix::ObjectId::from_bytes_or_panic(child_oid.as_bytes()),
                            &child_path,
                            false,
                        )?;
                    }
                    let value = index.directory(child)?;
                    Some(Entry::Directory(
                        child,
                        value.has_lfs(),
                        value.has_candidates(),
                    ))
                }
                leaf => self.leaf_entry(backend, leaf)?,
            };
            index.set(id, &name, value)?;
        }
        index.set_oid(id, oid.as_bytes())?;
        self.directory_flags
            .insert(oid, index.directory(id)?.has_lfs());
        Ok(())
    }

    fn update_leaves(
        &mut self,
        backend: &GitBackend,
        index: &mut jj_core::lfs_directory::DirectoryIndex,
        id: jj_core::lfs_directory::DirectoryId,
        oid: gix::ObjectId,
        changes: &[jj_core::backend::TreeEntryChange],
    ) -> io::Result<()> {
        let names = changes
            .iter()
            .map(|change| change.name.as_internal_str().to_owned())
            .collect_vec();
        let mut changes = changes.iter();
        index.update_entries(id, &names, |_| {
            self.leaf_entry(backend, changes.next().unwrap().after.as_ref())
        })?;
        index.set_oid(id, oid.as_bytes())?;
        self.directory_flags
            .insert(oid, index.directory(id)?.has_lfs());
        Ok(())
    }

    fn leaf_entry(
        &mut self,
        backend: &GitBackend,
        value: Option<&TreeValue>,
    ) -> io::Result<Option<jj_core::lfs_directory::Entry>> {
        use jj_core::lfs_directory::Entry;
        let (blob, regular) = match value {
            Some(TreeValue::File { id, .. }) => (id.as_bytes(), true),
            Some(TreeValue::Symlink(id)) => (id.as_bytes(), false),
            _ => return Ok(None),
        };
        let value = self.node(
            backend,
            gix::ObjectId::from_bytes_or_panic(blob),
            gix::objs::Kind::Blob,
        )?;
        let bytes = if regular {
            value.blob_candidate()
        } else {
            None
        };
        Ok(Some(Entry::File(value.has_lfs, bytes)))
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
        let mut complete = true;
        let mut has_lfs = false;
        let mut branches = Vec::new();
        let mut files = Node::default();
        for entry in tree.entries() {
            let (bytes, regular, kind) = match entry.value() {
                TreeValue::File { id, .. } => (id.as_bytes(), true, gix::objs::Kind::Blob),
                TreeValue::Tree(id) => (id.as_bytes(), true, gix::objs::Kind::Tree),
                TreeValue::Symlink(id) => (id.as_bytes(), false, gix::objs::Kind::Blob),
                TreeValue::GitSubmodule(_) => continue,
            };
            let child_id = gix::ObjectId::from_bytes_or_panic(bytes);
            if complete && kind == gix::objs::Kind::Blob {
                let child = state.node(backend, child_id, kind)?;
                has_lfs |= child.has_lfs;
                extend(&mut files, entry.name().as_internal_str(), &child, regular);
            } else if complete && let Some(child) = state.summary(backend, child_id, kind)? {
                has_lfs |= child.has_lfs;
                if let Some(block) = child.candidates {
                    branches.push((entry.name().as_internal_str().to_owned(), block));
                }
            } else {
                // An imported subtree leaves the candidate list incomplete. A
                // known pointer anywhere still proves presence. Only consult
                // memory for the remaining entries, in either directory order.
                complete = false;
                if has_lfs || state.memory_presence(child_id) == Some(true) {
                    state.directory_flags.insert(id, true);
                    return Ok(());
                }
            }
        }
        if !complete {
            return Ok(());
        }
        files.has_lfs = has_lfs;
        let leaf = branches.is_empty();
        let stored = state.store_directory(&files, branches)?;
        if leaf {
            state.loaded_nodes.insert(id, files);
        }
        state.dirty_summaries.insert(id, stored);
        state.dirty_node_ids.insert(id, gix::objs::Kind::Tree);
        Ok(())
    })();
    if let Err(err) = result {
        tracing::debug!(%err, "LFS directory state remains unknown");
    }
}

/// Reuses known tree and parent facts; imported trees remain unknown until queried.
pub(crate) fn record_commit(backend: &GitBackend, id: &[u8], commit: &Commit) {
    let result = (|| -> io::Result<()> {
        let mut state = history_state(backend)?;
        let current = gix::ObjectId::from_bytes_or_panic(id);
        let visible = state.visible_parents(
            backend,
            current,
            commit
                .parents
                .iter()
                .filter(|p| *p != backend.root_commit_id())
                .map(|p| gix::ObjectId::from_bytes_or_panic(p.as_bytes())),
        )?;
        let mut value = Some(false);
        // A positive parent already proves presence, even if a later tree
        // deletes its last pointer. Avoid opening the other summaries.
        for parent in visible {
            match state.history(parent) {
                Some(true) => {
                    state.dirty_history.insert(current, Some(true));
                    return Ok(());
                }
                Some(false) => {}
                None => value = None,
            }
        }
        for tree in &commit.root_tree {
            if tree == backend.empty_tree_id() {
                continue;
            }
            match state.cached_tree_has_lfs(gix::ObjectId::from_bytes_or_panic(tree.as_bytes())) {
                Some(true) => {
                    value = Some(true);
                    break;
                }
                Some(false) => {}
                None => value = None,
            }
        }
        state.dirty_history.insert(current, value);
        Ok(())
    })();
    if let Err(err) = result {
        tracing::debug!(%err, "LFS history remains unknown");
    }
}

/// Computes missing history summaries without rebuilding an upload manifest.
pub fn discover(backend: &GitBackend, id: &[u8]) -> io::Result<bool> {
    discover_with_progress(backend, id, &jj_core::progress::Progress::default())
}

/// Reports only visits that miss the history cache.
pub fn discover_with_progress(
    backend: &GitBackend,
    id: &[u8],
    progress: &jj_core::progress::Progress,
) -> io::Result<bool> {
    let scan = progress.start("Checking LFS history", "commits", None);
    enum Work {
        Visit(gix::ObjectId),
        Summarize {
            commit: gix::ObjectId,
            first_parent: usize,
        },
    }

    let mut state = history_state(backend)?;
    let git = backend.git_repo();
    // Neighboring commits often refer to trees stored as deltas of each other.
    let mut tree_reader = None;
    let mut ordinary_root = OrdinaryRoot::default();
    let root = gix::ObjectId::from_bytes_or_panic(id);
    let mut pending = vec![Work::Visit(root)];
    let mut parent_ids = Vec::new();
    while let Some(work) = pending.pop() {
        match work {
            Work::Visit(current) => {
                if let Some(known) = state.history(current) {
                    if current == root {
                        return Ok(known);
                    }
                    continue;
                }
                let object = git.find_commit(current).map_err(io::Error::other)?;
                let commit = object.decode().map_err(io::Error::other)?;
                scan.advance(1);
                // A pointer in this tree proves presence for all descendants
                // on this path, even if the tip has since removed the pointer.
                let known_pointer = current == root
                    && commit.parents().next().is_some()
                    && state.has_cached_lfs_subtree(&git, commit.tree());
                if known_pointer
                    || state.tree_has_lfs(
                        backend,
                        commit.tree(),
                        &mut tree_reader,
                        &mut ordinary_root,
                    )?
                {
                    state.dirty_history.insert(current, Some(true));
                    continue;
                }
                let visible = state.visible_parents(backend, current, commit.parents())?;
                pending.push(Work::Summarize {
                    commit: current,
                    first_parent: parent_ids.len(),
                });
                pending.extend(visible.iter().copied().map(Work::Visit));
                parent_ids.extend(visible);
            }
            Work::Summarize {
                commit,
                first_parent,
            } => {
                let visible = parent_ids.drain(first_parent..);
                if state.history(commit).is_some() {
                    continue;
                }
                let mut value = false;
                for parent in visible {
                    value |= state.history(parent).ok_or_else(history_changed)?;
                }
                state.dirty_history.insert(commit, Some(value));
            }
        }
    }
    // A long scan uses one consistent set of edges. Don't return its answer
    // to a caller whose native history changed while we were walking it.
    if backend.history_graph().map_err(io::Error::other)?.is_none()
        && read_shallow(&state.shallow_file)? != state.shallow
    {
        return Err(history_changed());
    }
    Ok(state.history(root).expect("root was processed"))
}

fn history_changed() -> io::Error {
    io::Error::other("Git history changed during LFS discovery; retry the operation")
}

/// Returns only empty files and pointer candidates, without walking ordinary files.
pub fn candidates(
    tree: &jj_core::merged_tree::MergedTree,
) -> io::Result<BTreeMap<jj_core::repo_path::RepoPathBuf, Vec<u8>>> {
    let backend = get_git_backend(tree.store()).map_err(io::Error::other)?;
    let mut state = shared(backend)?.lock().unwrap();
    if let Some(root) = tree.tree_ids().as_resolved() {
        if let Some(mut index) = state.directory_index.take() {
            let result = if index.directory(index.root)?.git_oid == root.as_bytes() {
                Some(index.candidates())
            } else {
                None
            };
            state.directory_index = Some(index);
            if let Some(Ok(result)) = result {
                return result
                    .into_iter()
                    .map(|(path, bytes)| {
                        Ok((
                            jj_core::repo_path::RepoPathBuf::from_internal_string(path)
                                .map_err(io::Error::other)?,
                            bytes,
                        ))
                    })
                    .collect();
            }
        }
        if let Ok(Some(result)) =
            jj_core::lfs_directory::candidates(state.data.lfs_cache().unwrap(), root.as_bytes())
        {
            return result
                .into_iter()
                .map(|(path, bytes)| {
                    Ok((
                        jj_core::repo_path::RepoPathBuf::from_internal_string(path)
                            .map_err(io::Error::other)?,
                        bytes,
                    ))
                })
                .collect();
        }
    }
    let mut result = BTreeMap::new();
    for id in tree.tree_ids() {
        let node = state.node(
            backend,
            gix::ObjectId::from_bytes_or_panic(id.as_bytes()),
            gix::objs::Kind::Tree,
        )?;
        let Some(candidates) = node.candidates else {
            continue;
        };
        for (path, bytes) in *candidates {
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
    Ok(node.blob_candidate())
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

    fn remove_metadata(
        root: &std::path::Path,
        namespace: &str,
        context: Option<&str>,
    ) -> crate::tests::TestResult {
        let connection = rusqlite::Connection::open(root.join("lfs-cache.sqlite"))?;
        connection.execute(
            "DELETE FROM metadata WHERE namespace=?1 AND (?2 IS NULL OR context=?2)",
            rusqlite::params![namespace, context],
        )?;
        Ok(())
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

    // Bypass KK's object-write hooks, as happens for imported Git subtrees.
    fn imported_file_tree(backend: &GitBackend, bytes: &[u8]) -> crate::tests::TestResult<TreeId> {
        let git = backend.git_repo();
        let tree = git.write_object(&gix::objs::Tree {
            entries: vec![gix::objs::tree::Entry {
                mode: gix::object::tree::EntryKind::Blob.into(),
                filename: "file".into(),
                oid: git.write_blob(bytes)?.detach(),
            }],
        })?;
        Ok(TreeId::from_bytes(tree.as_bytes()))
    }

    fn write_revision(
        backend: &GitBackend,
        parents: &[&jj_core::backend::CommitId],
        tree: &TreeId,
    ) -> crate::tests::TestResult<jj_core::backend::CommitId> {
        let mut commit = backend.read_commit(backend.root_commit_id()).block_on()?;
        commit.parents = parents.iter().copied().cloned().collect();
        commit.root_tree = jj_core::merge::Merge::resolved(tree.clone());
        Ok(backend.write_commit(commit, None).block_on()?.0)
    }

    #[test]
    fn rewrite_tree_misses_do_not_escape_the_pack() -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let state = shared(&backend)?;
        let kind = gix::objs::Kind::Tree;
        for finish in [false, true] {
            let tree = imported_file_tree(&backend, &[u8::from(finish)])?;
            let oid = gix::ObjectId::from_bytes_or_panic(tree.as_bytes());
            let pack = backend.start_rewrite_pack()?;
            {
                let mut state = state.lock().unwrap();
                assert!(state.stored_node(oid, kind).is_none());
                assert_eq!(state.cached_tree_has_lfs(oid), None);
            }
            // A different producer supplies a complete ordinary directory.
            rusqlite::Connection::open(temp.path().join("lfs-cache.sqlite"))?.execute(
                "INSERT INTO directory_presence(git_oid,has_lfs,has_candidates) VALUES (?1,0,0)",
                [tree.as_bytes()],
            )?;
            if finish {
                pack.finish()?;
            } else {
                drop(pack);
            }
            assert_eq!(state.lock().unwrap().cached_tree_has_lfs(oid), Some(false));
        }
        Ok(())
    }

    #[test_case::test_case(gix::hash::Kind::Sha1, false; "sha1")]
    #[test_case::test_case(gix::hash::Kind::Sha256, false; "sha256")]
    #[test_case::test_case(gix::hash::Kind::Sha1, true; "rewrite pack")]
    fn partial_tree_presence_survives_rewrite_without_truncating_candidates(
        hash: gix::hash::Kind,
        packed: bool,
    ) -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, hash)?;
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 7\n",
            "3".repeat(64)
        );
        let file = backend
            .write_file(RepoPath::root(), &mut pointer.as_bytes())
            .block_on()?;
        let assets = backend
            .write_tree(RepoPath::root(), &tree(&[("asset", file)]))
            .block_on()?;
        let imported = imported_file_tree(&backend, b"")?;
        let base = write_revision(&backend, &[backend.root_commit_id()], &imported)?;
        assert_eq!(get(&backend, base.as_bytes()), None);
        let pack = packed.then(|| backend.start_rewrite_pack()).transpose()?;
        let mut cases = Vec::new();
        for (known, other) in [("a", "z"), ("z", "a")] {
            let mut entries = vec![
                (
                    RepoPathComponent::new(known)?.to_owned(),
                    TreeValue::Tree(assets.clone()),
                ),
                (
                    RepoPathComponent::new(other)?.to_owned(),
                    TreeValue::Tree(imported.clone()),
                ),
            ];
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let partial = backend
                .write_tree(RepoPath::root(), &Tree::from_sorted_entries(entries))
                .block_on()?;
            let root = backend
                .write_tree(RepoPath::root(), &directory("nested", partial))
                .block_on()?;
            let pointed = write_revision(&backend, &[&base], &root)?;
            assert_eq!(get(&backend, pointed.as_bytes()), Some(true));
            let removed = write_revision(&backend, &[&pointed], &imported)?;
            let merged = write_revision(&backend, &[&base, &removed], backend.empty_tree_id())?;
            cases.push((known, other, root, pointed, removed, merged));
        }
        if let Some(pack) = pack {
            pack.finish()?;
        }
        flush(&backend);
        let fresh = GitBackend::load(&settings(), &path)?;
        assert_eq!(get(&fresh, base.as_bytes()), None);
        let oid = |id: &TreeId| gix::ObjectId::from_bytes_or_panic(id.as_bytes());
        assert!(
            shared(&fresh)?
                .lock()
                .unwrap()
                .nodes
                .get(imported.as_bytes())
                .is_none()
        );
        for (known, other, root, pointed, removed, merged) in cases {
            for id in [pointed, removed, merged] {
                assert_eq!(get(&fresh, id.as_bytes()), Some(true));
            }
            let mut state = shared(&fresh)?.lock().unwrap();
            assert!(state.nodes.get(root.as_bytes()).is_none());
            let node = state.node(&fresh, oid(&root), gix::objs::Kind::Tree)?;
            assert_eq!(node.candidates().len(), 2);
            assert_eq!(
                node.candidates()[&format!("nested/{known}/asset")],
                pointer.as_bytes()
            );
            assert!(node.candidates()[&format!("nested/{other}/file")].is_empty());
        }
        Ok(())
    }

    #[test_case::test_case(gix::hash::Kind::Sha1; "sha1")]
    #[test_case::test_case(gix::hash::Kind::Sha256; "sha256")]
    fn cold_discovery_stops_at_pointer_before_older_history(
        hash: gix::hash::Kind,
    ) -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, hash)?;
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 7\n",
            "4".repeat(64)
        );
        let ordinary = imported_file_tree(&backend, b"ordinary")?;
        let older = write_revision(&backend, &[backend.root_commit_id()], &ordinary)?;
        let tree = imported_file_tree(&backend, pointer.as_bytes())?;
        let pointed = write_revision(&backend, &[&older], &tree)?;
        let removed = write_revision(&backend, &[&pointed], backend.empty_tree_id())?;
        flush(&backend);
        let fresh = GitBackend::load(&settings(), &path)?;
        assert_eq!(get(&fresh, removed.as_bytes()), None);
        assert!(discover(&fresh, removed.as_bytes())?);
        assert_eq!(get(&fresh, pointed.as_bytes()), Some(true));
        assert_eq!(get(&fresh, older.as_bytes()), None);
        flush(&fresh);
        let reopened = GitBackend::load(&settings(), &path)?;
        assert_eq!(get(&reopened, removed.as_bytes()), Some(true));
        assert!(!discover(&reopened, older.as_bytes())?);
        Ok(())
    }

    #[test]
    fn imported_commit_defers_discovery_and_reuses_checkout_bytes() -> crate::tests::TestResult {
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 7\n",
            "1".repeat(64)
        );
        for hash in [gix::hash::Kind::Sha1, gix::hash::Kind::Sha256] {
            for bytes in [b"ordinary".as_slice(), b"", pointer.as_bytes()] {
                let temp = crate::tests::new_temp_dir();
                let path = temp.path().join("store");
                std::fs::create_dir(&path)?;
                let backend = GitBackend::init_internal(&settings(), &path, hash)?;
                // Import directly into Git, without the KK object-write cache hooks.
                let file = backend.git_repo().write_blob(bytes)?.detach();
                let root = backend
                    .git_repo()
                    .write_object(&gix::objs::Tree {
                        entries: vec![gix::objs::tree::Entry {
                            mode: gix::object::tree::EntryKind::Blob.into(),
                            filename: b"file".as_slice().into(),
                            oid: file,
                        }],
                    })?
                    .detach();
                let mut commit = backend.read_commit(backend.root_commit_id()).block_on()?;
                commit.parents = vec![backend.root_commit_id().clone()];
                commit.root_tree =
                    jj_core::merge::Merge::resolved(TreeId::from_bytes(root.as_bytes()));
                let (id, _) = backend.write_commit(commit, None).block_on()?;
                assert_eq!(get(&backend, id.as_bytes()), None);
                {
                    let state = shared(&backend)?.lock().unwrap();
                    assert!(!state.loaded_nodes.contains_key(&file));
                    assert!(!state.dirty_nodes.contains_key(&file));
                }

                let reader = backend
                    .read_file(RepoPath::root(), &FileId::from_bytes(file.as_bytes()))
                    .block_on()?;
                drop(reader);
                let hex = file.to_string();
                std::fs::remove_file(
                    backend
                        .git_repo_path()
                        .join("objects")
                        .join(&hex[..2])
                        .join(&hex[2..]),
                )?;
                // The subsequent directory reconciliation must not reopen the blob.
                let node = shared(&backend)?.lock().unwrap().node(
                    &backend,
                    root,
                    gix::objs::Kind::Tree,
                )?;
                let has_lfs = Pointer::parse(bytes).is_some();
                assert_eq!(node.has_lfs, has_lfs);
                if bytes.is_empty() || has_lfs {
                    assert_eq!(node.candidates().get("file"), Some(&bytes.to_vec()));
                } else {
                    assert!(node.candidates().is_empty());
                }
                assert_eq!(discover(&backend, id.as_bytes())?, has_lfs);
                flush(&backend);

                let fresh = GitBackend::load(&settings(), &path)?;
                assert_eq!(get(&fresh, id.as_bytes()), Some(has_lfs));
                let node =
                    shared(&fresh)?
                        .lock()
                        .unwrap()
                        .node(&fresh, root, gix::objs::Kind::Tree)?;
                assert_eq!(node.has_lfs, has_lfs);
            }
        }
        Ok(())
    }

    #[test_case::test_case(gix::hash::Kind::Sha1; "sha1")]
    #[test_case::test_case(gix::hash::Kind::Sha256; "sha256")]
    fn discover_inherits_lfs_across_merge_parents(
        hash: gix::hash::Kind,
    ) -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let store = temp.path().join("store");
        std::fs::create_dir(&store)?;
        let backend = GitBackend::init_internal(&settings(), &store, hash)?;
        let git = backend.git_repo();
        let empty = git
            .write_object(&gix::objs::Tree { entries: vec![] })?
            .detach();
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 7\n",
            "1".repeat(64)
        );
        let pointed = git
            .write_object(&gix::objs::Tree {
                entries: vec![gix::objs::tree::Entry {
                    mode: gix::object::tree::EntryKind::Blob.into(),
                    filename: "file".into(),
                    oid: git.write_blob(pointer.as_bytes())?.detach(),
                }],
            })?
            .detach();
        // Write directly to Git so the history starts without any derived summaries.
        let commit = |name: &str,
                      tree: gix::ObjectId,
                      parents: &[gix::ObjectId]|
         -> crate::tests::TestResult<gix::ObjectId> {
            use std::fmt::Write as _;
            let mut raw = format!("tree {tree}\n");
            for parent in parents {
                writeln!(raw, "parent {parent}")?;
            }
            let signature = "User <user@example.org> 0 +0000";
            write!(raw, "author {signature}\ncommitter {signature}\n\n{name}\n")?;
            Ok(git
                .write_object(&gix::objs::CommitRef::from_bytes(raw.as_bytes(), hash)?)?
                .detach())
        };
        let base = commit("base", empty, &[])?;
        let ordinary = commit("ordinary", empty, &[base])?;
        let with_pointer = commit("add pointer", pointed, &[base])?;
        let removed = commit("remove pointer", empty, &[with_pointer])?;
        let sibling = commit("sibling", empty, &[base])?;
        let merged = commit("merge", empty, &[ordinary, removed, sibling])?;
        assert_eq!(get(&backend, merged.as_bytes()), None);
        assert!(discover(&backend, merged.as_bytes())?);
        for id in [base, ordinary, sibling] {
            assert_eq!(get(&backend, id.as_bytes()), Some(false));
        }
        for id in [with_pointer, removed, merged] {
            assert_eq!(get(&backend, id.as_bytes()), Some(true));
        }
        let reordered = commit("cached parents", empty, &[sibling, ordinary, removed])?;
        assert!(discover(&backend, reordered.as_bytes())?);

        let unseen = commit("unscanned parent", empty, &[base])?;
        let wrap = |kind: gix::object::tree::EntryKind, oid| -> crate::tests::TestResult<_> {
            Ok(git
                .write_object(&gix::objs::Tree {
                    entries: vec![gix::objs::tree::Entry {
                        mode: kind.into(),
                        filename: "nested".into(),
                        oid,
                    }],
                })?
                .detach())
        };
        let nested = wrap(gix::object::tree::EntryKind::Tree, pointed)?;
        let tip_tree = wrap(gix::object::tree::EntryKind::Tree, nested)?;
        let tip = commit("new tree, known pointer below", tip_tree, &[unseen])?;
        assert!(discover(&backend, tip.as_bytes())?);
        assert_eq!(get(&backend, tip.as_bytes()), Some(true));
        assert_eq!(get(&backend, unseen.as_bytes()), None);
        let link = wrap(gix::object::tree::EntryKind::Commit, tip)?;
        let linked = commit("gitlink only", link, &[unseen])?;
        assert!(!discover(&backend, linked.as_bytes())?);
        assert_eq!(get(&backend, unseen.as_bytes()), Some(false));
        Ok(())
    }

    #[test]
    fn restaged_blobs_feed_new_trees_without_publishing_blob_state() -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let git = backend.git_repo();
        let batch = backend.snapshot_blob_batch();
        let mut last = None;
        for i in 1..=crate::snapshot_pack::MIN_BLOBS {
            let pointer = format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{i:064x}\nsize 7\n"
            );
            let oid = git.write_blob(pointer.as_bytes())?.detach();
            let id = batch.stage_lfs_conversion(pointer.as_bytes()).block_on()?;
            assert_eq!(id.as_bytes(), oid.as_bytes());
            last = Some((id, pointer));
        }
        batch.finish()?;
        assert!(shared(&backend)?.lock().unwrap().dirty_node_ids.is_empty());

        // Writing a changed directory must not reopen the restaged blob.
        let (file, bytes) = last.unwrap();
        let hex = file.hex();
        std::fs::remove_file(
            backend
                .git_repo_path()
                .join("objects")
                .join(&hex[..2])
                .join(&hex[2..]),
        )?;
        let root = backend
            .write_tree(RepoPath::root(), &tree(&[("added", file)]))
            .block_on()?;
        flush(&backend);
        let fresh = GitBackend::load(&settings(), &path)?;
        let node = shared(&fresh)?.lock().unwrap().node(
            &fresh,
            gix::ObjectId::from_bytes_or_panic(root.as_bytes()),
            gix::objs::Kind::Tree,
        )?;
        assert!(node.has_lfs);
        assert_eq!(node.candidates()["added"], bytes.as_bytes());
        Ok(())
    }

    #[test]
    fn ordinary_reads_do_not_initialize_lfs_state() -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let file = backend.git_repo().write_blob(b"ordinary")?.detach();
        let reader = backend
            .read_file(RepoPath::root(), &FileId::from_bytes(file.as_bytes()))
            .block_on()?;
        drop(reader);
        assert!(backend.lfs_state.get().is_none());
        Ok(())
    }

    #[test]
    fn full_directory_rebuild_removes_stale_candidates_including_empty_trees()
    -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 7\n",
            "1".repeat(64)
        );
        let file = backend
            .write_file(RepoPath::root(), &mut pointer.as_bytes())
            .block_on()?;
        let old = backend
            .write_tree(RepoPath::root(), &tree(&[("removed", file)]))
            .block_on()?;
        let file = backend
            .write_file(RepoPath::root(), &mut b"ordinary".as_slice())
            .block_on()?;
        let new = backend
            .write_tree(RepoPath::root(), &tree(&[("ordinary", file)]))
            .block_on()?;
        let mut state = shared(&backend)?.lock().unwrap();
        let cache = state.data.lfs_cache().unwrap().clone();
        let (mut index, _) = jj_core::lfs_directory::DirectoryIndex::load(
            cache,
            b"workspace".to_vec(),
            old.as_bytes(),
        )?;
        let root = index.root;
        state.build_directory(
            &backend,
            &mut index,
            root,
            gix::ObjectId::from_bytes_or_panic(old.as_bytes()),
            "",
            false,
        )?;
        assert_eq!(index.candidates()?["removed"], pointer.as_bytes());
        state.build_directory(
            &backend,
            &mut index,
            root,
            gix::ObjectId::from_bytes_or_panic(new.as_bytes()),
            "",
            false,
        )?;
        assert!(index.candidates()?.is_empty());
        assert!(!index.directory(root)?.has_lfs());
        state.build_directory(
            &backend,
            &mut index,
            root,
            gix::ObjectId::from_bytes_or_panic(old.as_bytes()),
            "",
            false,
        )?;
        assert!(index.directory(root)?.has_lfs());
        state.build_directory(
            &backend,
            &mut index,
            root,
            gix::ObjectId::from_bytes_or_panic(backend.empty_tree_id().as_bytes()),
            "",
            false,
        )?;
        assert!(index.candidates()?.is_empty());
        assert!(!index.directory(root)?.has_lfs());
        Ok(())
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
            assert!(directory.candidates().is_empty());
            // An independent blob query must still classify the original
            // object correctly when no persisted negative fact exists.
            let file = state.node(
                &fresh,
                gix::ObjectId::from_bytes_or_panic(second.as_bytes()),
                gix::objs::Kind::Blob,
            )?;
            assert!(!file.has_lfs);
            assert!(file.candidates().is_empty());
        }
        Ok(())
    }

    #[test]
    fn decoded_empty_candidate_map_preserves_lfs_presence() -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let id = backend.git_repo().write_blob(b"ordinary")?.detach();
        let mut state = shared(&backend)?.lock().unwrap();
        let block = state.data.write_block(b"{}")?;
        state.blobs.put(
            id.as_bytes(),
            StoredNode {
                has_lfs: true,
                candidates: Some(block),
            },
        )?;

        let node = state.node(&backend, id, gix::objs::Kind::Blob)?;
        assert!(node.has_lfs);
        assert!(node.candidates.is_none());
        let stored = state.store_node(&node)?;
        assert!(stored.has_lfs && stored.candidates.is_none());
        Ok(())
    }

    #[test]
    fn ordinary_blob_facts_migrate_without_requiring_the_source_blob() -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let id = backend.git_repo().write_blob(b"ordinary")?.detach();
        DerivedDataStore::new(temp.path().to_owned())
            .namespace::<StoredNode>("lfs-blob-state", "v1")?
            .put(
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
    fn checkout_changes_update_only_matching_lfs_directories() -> crate::tests::TestResult {
        use futures::StreamExt as _;
        use jj_core::files::FileMergeHunkLevel;
        use jj_core::files::MergeOptions;
        use jj_core::matchers::EverythingMatcher;
        use jj_core::merge::SameChange;
        use jj_core::merged_tree::MergedTree;
        use jj_core::signing::Signer;
        use jj_core::store::Store;

        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
            "b".repeat(64)
        );
        let ordinary = imported_file_tree(&backend, b"ordinary")?;
        let tracked = imported_file_tree(&backend, pointer.as_bytes())?;
        let parent = |child: &TreeId| {
            backend
                .write_tree(RepoPath::root(), &directory("data", child.clone()))
                .block_on()
        };
        let old = parent(&ordinary)?;
        let new = parent(&tracked)?;
        let store = Store::new(
            Box::new(backend),
            Signer::new(None, Vec::new()),
            MergeOptions {
                hunk_level: FileMergeHunkLevel::Line,
                same_change: SameChange::Accept,
            },
        );
        let backend = get_git_backend(&store)?;
        let old = MergedTree::resolved(store.clone(), old);
        let new = MergedTree::resolved(store.clone(), new);
        let scope = b"checkout";
        let data = RepoPath::from_internal_string("data")?;
        let read_diff = |a: &MergedTree, b: &MergedTree| {
            a.diff_for_file_system(b, &EverythingMatcher)
                .map(|entry| entry.values.unwrap())
                .collect::<Vec<_>>()
                .block_on()
        };
        assert_eq!(read_diff(&old, &new).len(), 1);
        let changes = checkout_changes(&old, &new).unwrap();
        assert!(!leaf_changes(&changes[RepoPath::root()]));
        let leaves = &changes[data];
        assert!(leaf_changes(leaves));
        begin_snapshot(backend, scope, &old);
        assert!(!reconcile_leaves(
            backend, b"other", data, &ordinary, &tracked, leaves
        ));
        assert!(!reconcile_leaves(
            backend, scope, data, &tracked, &ordinary, leaves
        ));
        flush(backend);
        assert!(reconcile_leaves(
            backend, scope, data, &ordinary, &tracked, leaves
        ));
        // Discard the incomplete update and reload the published starting
        // index on the next checkout.
        assert!(!update_index(backend, Some(scope), |_, _| {
            Err(io::Error::other("incomplete checkout"))
        }));
        assert!(shared(backend)?.lock().unwrap().directory_index.is_none());
        for (from, to, has_lfs) in [(&old, &new, true), (&new, &old, false)] {
            assert_eq!(read_diff(from, to).len(), 1);
            reconcile_snapshot(backend, scope, from, to).block_on();
            assert!(from.cached_checkout_diff(to).is_some());
            let mut state = shared(backend)?.lock().unwrap();
            let index = state.directory_index.as_mut().unwrap();
            let root = index.directory(index.root)?;
            assert_eq!(
                root.git_oid,
                to.tree_ids().as_resolved().unwrap().as_bytes()
            );
            assert_eq!(root.has_lfs(), has_lfs);
            let files = index.candidates()?;
            if has_lfs {
                assert_eq!(files["data/file"], pointer.as_bytes());
            } else {
                assert!(files.is_empty());
            }

            drop(state);
            flush(backend);
        }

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
                    .candidates()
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
            remove_metadata(temp.path(), "lfs-blob-state", None)?;
            let fresh = GitBackend::load(&settings(), &path)?;
            let mut state = shared(&fresh)?.lock().unwrap();
            let node = state.node(
                &fresh,
                gix::ObjectId::from_bytes_or_panic(first.as_bytes()),
                gix::objs::Kind::Tree,
            )?;
            assert!(node.has_lfs);
            assert_eq!(node.candidates().len(), 1);
            assert_eq!(
                node.candidates().get("a"),
                Some(&pointer.as_bytes().to_vec())
            );
            assert!(state.dirty_node_ids.is_empty());

            // A legacy flat block remains usable and is migrated without
            // depending on the removed pointer blob or blob index.
            let stored = state.store_node(&node)?;
            let root = gix::ObjectId::from_bytes_or_panic(first.as_bytes());
            state.legacy_nodes.put(root.as_bytes(), stored)?;
            drop(state);
            remove_metadata(temp.path(), "lfs-directory-state", Some("v5"))?;
            let migrated = GitBackend::load(&settings(), &path)?;
            assert_eq!(
                shared(&migrated)?
                    .lock()
                    .unwrap()
                    .node(&migrated, root, gix::objs::Kind::Tree)?
                    .candidates(),
                node.candidates()
            );
            flush(&migrated);
            remove_metadata(temp.path(), "lfs-directory-state", Some("v4"))?;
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

    #[test_case::test_case(gix::hash::Kind::Sha1; "sha1")]
    #[test_case::test_case(gix::hash::Kind::Sha256; "sha256")]
    fn rewritten_roots_defer_imported_trees_and_share_history_blocks(
        hash: gix::hash::Kind,
    ) -> crate::tests::TestResult {
        use gix::object::tree::EntryKind;
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, hash)?;
        let git = backend.git_repo();
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 7\n",
            "a".repeat(64)
        );
        let entry = |kind: EntryKind, name: &str, oid| gix::objs::tree::Entry {
            mode: kind.into(),
            filename: name.into(),
            oid,
        };
        let leaf = git
            .write_object(&gix::objs::Tree {
                entries: vec![entry(
                    EntryKind::Blob,
                    "x",
                    git.write_blob(pointer.as_bytes())?.detach(),
                )],
            })?
            .detach();
        let mut ids = Vec::new();
        for value in [b"first".as_slice(), b"other"] {
            let assets = git
                .write_object(&gix::objs::Tree {
                    entries: vec![
                        entry(EntryKind::Tree, "kept", leaf),
                        entry(EntryKind::Blob, "ordinary", git.write_blob(value)?.detach()),
                    ],
                })?
                .detach();
            let root = backend
                .write_tree(
                    RepoPath::root(),
                    &directory("assets", TreeId::from_bytes(assets.as_bytes())),
                )
                .block_on()?;
            let mut commit = backend.read_commit(backend.root_commit_id()).block_on()?;
            commit.parents = vec![backend.root_commit_id().clone()];
            commit.root_tree = jj_core::merge::Merge::resolved(root.clone());
            let (id, _) = backend.write_commit(commit, None).block_on()?;
            assert_eq!(get(&backend, id.as_bytes()), None);
            assert!(
                !shared(&backend)?
                    .lock()
                    .unwrap()
                    .dirty_nodes
                    .contains_key(&leaf)
            );
            ids.push((
                id,
                assets,
                gix::ObjectId::from_bytes_or_panic(root.as_bytes()),
            ));
        }
        flush(&backend);
        let fresh = GitBackend::load(&settings(), &path)?;
        for (id, _, _) in &ids {
            assert_eq!(get(&fresh, id.as_bytes()), None);
            assert!(discover(&fresh, id.as_bytes())?);
        }
        flush(&fresh);
        let reader = GitBackend::load(&settings(), &path)?;
        let mut state = shared(&reader)?.lock().unwrap();
        let mut blocks = Vec::new();
        for (id, assets, root) in ids {
            assert_eq!(
                state.history(gix::ObjectId::from_bytes_or_panic(id.as_bytes())),
                Some(true)
            );
            let block = state
                .nodes
                .get(assets.as_bytes())
                .unwrap()
                .candidates
                .unwrap();
            assert!(
                state
                    .data
                    .read_block(&block)
                    .unwrap()
                    .starts_with(CANDIDATE_BRANCHES)
            );
            blocks.push(block);
            let node = state.node(&reader, root, gix::objs::Kind::Tree)?;
            assert_eq!(node.candidates()["assets/kept/x"], pointer.as_bytes());
        }
        assert_eq!(blocks[0], blocks[1]);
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
                    .unwrap()
                    .candidates,
            );
            let node = state.node(&backend, id, gix::objs::Kind::Tree)?;
            assert!(node.has_lfs);
            assert_eq!(
                node.candidates(),
                &BTreeMap::from([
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
        assert_eq!(outer.candidates().len(), 3);
        assert_eq!(
            outer.candidates().get("outer/direct"),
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
    fn cold_tree_uses_known_children_and_keeps_missing_child_order() -> crate::tests::TestResult {
        use gix::objs::Write as _;

        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let git = backend.git_repo();
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
            "a".repeat(64)
        );
        let blob = git
            .objects
            .write_buf(gix::objs::Kind::Blob, pointer.as_bytes())?;
        let kind = gix::objs::Kind::Tree;
        let empty = git.objects.write_buf(gix::objs::Kind::Blob, b"")?;
        let ordinary = git.objects.write_buf(gix::objs::Kind::Blob, b"ordinary")?;
        let unseen = git.objects.write_buf(gix::objs::Kind::Blob, b"unseen")?;
        let mut bytes = b"100644 0-ordinary\0".to_vec();
        bytes.extend_from_slice(ordinary.as_slice());
        bytes.extend_from_slice(b"100644 a-empty\0");
        bytes.extend_from_slice(empty.as_slice());
        bytes.extend_from_slice(b"100644 a-new\0");
        bytes.extend_from_slice(unseen.as_slice());
        bytes.extend_from_slice(b"100644 a-regular\0");
        bytes.extend_from_slice(blob.as_slice());
        bytes.extend_from_slice(b"120000 b-link\0");
        bytes.extend_from_slice(blob.as_slice());
        bytes.extend_from_slice(b"100644 b-ordinary\0");
        bytes.extend_from_slice(ordinary.as_slice());
        let complete = git.objects.write_buf(kind, &bytes)?;
        let first_missing = gix::ObjectId::from_bytes_or_panic(&[0x11; 20]);
        let second_missing = gix::ObjectId::from_bytes_or_panic(&[0x22; 20]);
        bytes.extend_from_slice(b"100644 c-first-missing\0");
        bytes.extend_from_slice(first_missing.as_slice());
        bytes.extend_from_slice(b"100644 d-second-missing\0");
        bytes.extend_from_slice(second_missing.as_slice());
        let incomplete = git.objects.write_buf(kind, &bytes)?;

        let mut state = shared(&backend)?.lock().unwrap();
        assert!(state.node(&backend, blob, gix::objs::Kind::Blob)?.has_lfs);
        assert!(
            !state
                .node(&backend, ordinary, gix::objs::Kind::Blob)?
                .has_lfs
        );
        assert!(!state.node(&backend, empty, gix::objs::Kind::Blob)?.has_lfs);
        let hex = blob.to_string();
        std::fs::remove_file(
            backend
                .git_repo_path()
                .join("objects")
                .join(&hex[..2])
                .join(&hex[2..]),
        )?;
        assert!(backend.git_repo().find_object(blob).is_err());

        let result = state.node(&backend, complete, kind)?;
        assert!(result.has_lfs);
        assert_eq!(
            result.candidates(),
            &BTreeMap::from([
                ("a-empty".to_owned(), Vec::new()),
                ("a-regular".to_owned(), pointer.into_bytes()),
            ])
        );
        let error = state
            .node(&backend, incomplete, kind)
            .err()
            .expect("the first unknown child should be missing");
        assert!(
            error.to_string().contains(&first_missing.to_string()),
            "{error}"
        );
        Ok(())
    }

    #[test]
    fn cold_tree_propagates_presence_without_encoding_unusable_names() -> crate::tests::TestResult {
        use gix::objs::Write as _;

        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let git = backend.git_repo();
        let tree = gix::objs::Kind::Tree;
        let blob = gix::objs::Kind::Blob;
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
            "a".repeat(64)
        );
        let pointer = git.objects.write_buf(blob, pointer.as_bytes())?;
        let empty = git.objects.write_buf(blob, b"")?;

        let mut bytes = b"100644 pointer\0".to_vec();
        bytes.extend_from_slice(pointer.as_slice());
        let pointer_tree = git.objects.write_buf(tree, &bytes)?;
        let mut bytes = b"40000 \xff\0".to_vec();
        bytes.extend_from_slice(pointer_tree.as_slice());
        let invalid_name_tree = git.objects.write_buf(tree, &bytes)?;

        let mut bytes = b"100644 empty\0".to_vec();
        bytes.extend_from_slice(empty.as_slice());
        let empty_tree = git.objects.write_buf(tree, &bytes)?;
        let mut bytes = b"40000 directory\0".to_vec();
        bytes.extend_from_slice(empty_tree.as_slice());
        bytes.extend_from_slice(b"120000 link\0");
        bytes.extend_from_slice(pointer.as_slice());
        let linked_tree = git.objects.write_buf(tree, &bytes)?;

        let mut state = shared(&backend)?.lock().unwrap();
        let invalid = state.node(&backend, invalid_name_tree, tree)?;
        assert!(invalid.has_lfs);
        assert!(invalid.candidates().is_empty());
        let linked = state.node(&backend, linked_tree, tree)?;
        assert!(linked.has_lfs);
        assert_eq!(
            linked.candidates(),
            &BTreeMap::from([("directory/empty".to_owned(), Vec::new())])
        );
        Ok(())
    }

    #[test]
    fn single_child_tree_keeps_empty_files_and_lfs_presence() -> crate::tests::TestResult {
        use gix::objs::Write as _;

        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let git = backend.git_repo();
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
            "a".repeat(64)
        );
        let mut state = shared(&backend)?.lock().unwrap();
        for (mode, bytes, has_lfs, candidate) in [
            ("100644", b"ordinary".as_slice(), false, None),
            ("100644", b"".as_slice(), false, Some(b"".as_slice())),
            ("120000", pointer.as_bytes(), true, None),
            ("100644", pointer.as_bytes(), true, Some(pointer.as_bytes())),
        ] {
            let blob = git.objects.write_buf(gix::objs::Kind::Blob, bytes)?;
            let mut contents = format!("{mode} only\0").into_bytes();
            contents.extend_from_slice(blob.as_slice());
            let tree = git.objects.write_buf(gix::objs::Kind::Tree, &contents)?;
            let node = state.node(&backend, tree, gix::objs::Kind::Tree)?;
            assert_eq!(node.has_lfs, has_lfs);
            assert_eq!(node.candidates().get("only").map(Vec::as_slice), candidate);
        }
        // Even an absent child must not mask malformed entries later in the tree.
        let mut malformed = b"100644 absent\0".to_vec();
        malformed.extend_from_slice(&[0x11; 20]);
        malformed.extend_from_slice(b"invalid entry");
        let error = gix::objs::TreeRef::from_bytes(&malformed, git.object_hash()).unwrap_err();
        let tree = git.objects.write_buf(gix::objs::Kind::Tree, &malformed)?;
        let actual = state
            .node(&backend, tree, gix::objs::Kind::Tree)
            .err()
            .unwrap();
        assert_eq!(actual.to_string(), error.to_string());
        Ok(())
    }

    #[test_case::test_case(gix::hash::Kind::Sha1; "sha1")]
    #[test_case::test_case(gix::hash::Kind::Sha256; "sha256")]
    fn history_root_reuses_only_a_single_changed_directory(
        hash: gix::hash::Kind,
    ) -> crate::tests::TestResult {
        use gix::objs::Write as _;

        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, hash)?;
        let git = backend.git_repo();
        let tree = gix::objs::Kind::Tree;
        let append = |raw: &mut Vec<u8>, name: &[u8], oid: gix::ObjectId| {
            raw.extend_from_slice(name);
            raw.push(0);
            raw.extend_from_slice(oid.as_bytes());
        };
        let directory = |value: &[u8]| -> crate::tests::TestResult<gix::ObjectId> {
            let blob = git.objects.write_buf(gix::objs::Kind::Blob, value)?;
            let mut raw = Vec::new();
            append(&mut raw, b"100644 file", blob);
            Ok(git.objects.write_buf(tree, &raw)?)
        };
        let left = directory(b"left")?;
        let raw_root = |right: gix::ObjectId| {
            let mut raw = Vec::new();
            append(&mut raw, b"40000 left", left);
            append(&mut raw, b"40000 right", right);
            raw
        };
        let mut reader = None;
        let mut root = OrdinaryRoot::default();
        let mut state = shared(&backend)?.lock().unwrap();
        let initial = raw_root(directory(b"before")?);
        let initial_id = git.objects.write_buf(tree, &initial)?;
        assert!(!state.tree_has_lfs(&backend, initial_id, &mut reader, &mut root)?);
        assert_eq!(root.bytes, initial);

        let changed = raw_root(directory(b"after")?);
        let changed_id = git.objects.write_buf(tree, &changed)?;
        assert!(!state.tree_has_lfs(&backend, changed_id, &mut reader, &mut root)?);
        assert_eq!(root.bytes, changed);
        let empty = git.objects.write_buf(tree, &raw_root(directory(b"")?))?;
        assert!(!state.tree_has_lfs(&backend, empty, &mut reader, &mut root)?);
        assert_eq!(
            state.node(&backend, empty, tree)?.candidates()["right/file"].as_slice(),
            b""
        );
        assert!(root.bytes.is_empty());

        let ordinary = raw_root(directory(b"again")?);
        let ordinary_id = git.objects.write_buf(tree, &ordinary)?;
        assert!(!state.tree_has_lfs(&backend, ordinary_id, &mut reader, &mut root)?);
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
            "a".repeat(64)
        );
        let pointed = git
            .objects
            .write_buf(tree, &raw_root(directory(pointer.as_bytes())?))?;
        assert!(state.tree_has_lfs(&backend, pointed, &mut reader, &mut root)?);
        assert_eq!(
            state.node(&backend, pointed, tree)?.candidates()["right/file"].as_slice(),
            pointer.as_bytes()
        );
        assert!(root.bytes.is_empty());

        let base = raw_root(directory(b"before two changes")?);
        let base_id = git.objects.write_buf(tree, &base)?;
        assert!(!state.tree_has_lfs(&backend, base_id, &mut reader, &mut root)?);
        let mut both = Vec::new();
        append(&mut both, b"40000 left", directory(b"")?);
        append(&mut both, b"40000 right", directory(pointer.as_bytes())?);
        let both_id = git.objects.write_buf(tree, &both)?;
        assert!(state.tree_has_lfs(&backend, both_id, &mut reader, &mut root)?);
        let both_node = state.node(&backend, both_id, tree)?;
        let both_candidates = both_node.candidates();
        assert_eq!(both_candidates.len(), 2);
        assert_eq!(both_candidates["left/file"].as_slice(), b"");
        assert_eq!(both_candidates["right/file"].as_slice(), pointer.as_bytes());
        assert!(root.bytes.is_empty());

        let base = raw_root(directory(b"last")?);
        let base_id = git.objects.write_buf(tree, &base)?;
        assert!(!state.tree_has_lfs(&backend, base_id, &mut reader, &mut root)?);
        let mut malformed = base;
        let at = root.oid_offsets[0];
        malformed[at..at + hash.len_in_bytes()].fill(0x11);
        malformed[at + hash.len_in_bytes()] = b'!';
        let error = gix::objs::TreeRef::from_bytes(&malformed, hash).unwrap_err();
        let bad = git.objects.write_buf(tree, &malformed)?;
        let actual = state
            .tree_has_lfs(&backend, bad, &mut reader, &mut root)
            .unwrap_err();
        assert_eq!(actual.to_string(), error.to_string());
        assert!(root.bytes.is_empty());
        Ok(())
    }

    fn seed_stale_history(backend: &GitBackend, id: &[u8]) -> crate::tests::TestResult {
        let state = history_state(backend)?;
        let mut old = blake2::Blake2b512::new();
        old.update(&state.shallow);
        old.update(serde_json::to_vec(&backend.history_graph()?)?);
        let key = jj_core::hex_util::encode_hex(&old.finalize());
        let legacy = state.data.namespace("lfs-presence-history-v2", &key)?;
        legacy.put(id, false)?;
        assert_eq!(legacy.get(id), Some(false));
        Ok(())
    }

    #[test_case::test_case(true, false; "recreate")]
    #[test_case::test_case(false, false; "replace during rewrite")]
    #[test_case::test_case(false, true; "replace before discovery")]
    fn history_observes_replaced_shallow_boundaries(
        remove: bool,
        scan: bool,
    ) -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 7\n",
            "1".repeat(64)
        );
        let file = backend
            .write_file(RepoPath::root(), &mut pointer.as_bytes())
            .block_on()?;
        let assets = backend
            .write_tree(RepoPath::root(), &tree(&[("asset", file)]))
            .block_on()?;
        let parent = write_revision(&backend, &[backend.root_commit_id()], &assets)?;
        let write_child = || write_revision(&backend, &[&parent], backend.empty_tree_id());
        let child = write_child()?;
        assert_eq!(get(&backend, child.as_bytes()), Some(true));
        flush(&backend);

        let pack = backend.start_rewrite_pack()?;
        let shallow = backend.git_repo().shallow_file()?;
        std::fs::write(&shallow, format!("{}\n", child.hex()))?;
        let modified = shallow.metadata()?.modified()?;
        assert_eq!(write_child()?, child);
        assert_eq!(get(&backend, child.as_bytes()), Some(false));
        flush(&backend);
        if remove {
            std::fs::remove_file(&shallow)?;
            assert_eq!(write_child()?, child);
            assert_eq!(get(&backend, child.as_bytes()), Some(true));
        }
        // Replacing the file may preserve both its size and timestamp.
        // The new boundary leaves the parent's pointer visible.
        std::fs::write(&shallow, format!("{}\n", parent.hex()))?;
        std::fs::File::options()
            .write(true)
            .open(&shallow)?
            .set_modified(modified)?;
        assert_eq!(
            write_revision(&backend, &[backend.root_commit_id()], &assets)?,
            parent
        );
        if scan {
            // Simulate an incorrect answer persisted by a timestamp-based
            // reader in the old namespace for these exact bytes.
            seed_stale_history(&backend, child.as_bytes())?;
            assert_eq!(get(&backend, child.as_bytes()), None);
            assert!(discover(&backend, child.as_bytes())?);
        } else {
            assert_eq!(write_child()?, child);
        }
        assert_eq!(get(&backend, child.as_bytes()), Some(true));
        pack.finish()?;
        flush(&backend);

        let fresh = GitBackend::load(&settings(), &path)?;
        assert_eq!(get(&fresh, child.as_bytes()), Some(true));
        std::fs::write(&shallow, format!("{}\n", child.hex()))?;
        assert_eq!(get(&fresh, child.as_bytes()), Some(false));
        Ok(())
    }

    #[test]
    fn full_history_ignores_stale_summaries_after_truncating_shallow_file()
    -> crate::tests::TestResult {
        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let backend = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let pointer = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 7\n",
            "1".repeat(64)
        );
        let tree = imported_file_tree(&backend, pointer.as_bytes())?;
        let parent = write_revision(&backend, &[backend.root_commit_id()], &tree)?;
        let child = write_revision(&backend, &[&parent], backend.empty_tree_id())?;
        let shallow = backend.git_repo().shallow_file()?;
        std::fs::write(&shallow, format!("{}\n", child.hex()))?;
        let modified = shallow.metadata()?.modified()?;
        assert!(!discover(&backend, child.as_bytes())?);
        flush(&backend);

        // Older readers could retain the cut at child when the file was
        // truncated and the timestamp restored, then cache that result
        // under the same key as a missing shallow file.
        std::fs::write(&shallow, b"")?;
        std::fs::File::options()
            .write(true)
            .open(&shallow)?
            .set_modified(modified)?;
        seed_stale_history(&backend, child.as_bytes())?;
        std::fs::remove_file(&shallow)?;

        let fresh = GitBackend::load(&settings(), &path)?;
        assert!(discover(&fresh, child.as_bytes())?);
        flush(&fresh);
        assert_eq!(get(&fresh, child.as_bytes()), Some(true));
        Ok(())
    }

    #[test]
    fn read_history_parents_refreshes_custom_shallow_file_on_same_reader()
    -> crate::tests::TestResult {
        use std::fs::FileTimes;
        use std::fs::OpenOptions;
        use std::time::Duration;
        use std::time::UNIX_EPOCH;

        let temp = crate::tests::new_temp_dir();
        let path = temp.path().join("store");
        std::fs::create_dir(&path)?;
        let initial = GitBackend::init_internal(&settings(), &path, gix::hash::Kind::Sha1)?;
        let config_path = initial.git_repo_path().join("config");
        let mut config = std::fs::read(&config_path)?;
        config.extend_from_slice(b"\n[gitoxide \"core\"]\n\tshallowFile = custom-shallow\n");
        std::fs::write(&config_path, config)?;

        let backend = GitBackend::load(&settings(), &path)?;
        let git = backend.git_repo();
        let shallow = backend.git_repo_path().join("custom-shallow");
        assert_eq!(git.shallow_file()?, shallow);
        let child = gix::ObjectId::from_bytes_or_panic(&[0x11; 20]);
        let parent = gix::ObjectId::from_bytes_or_panic(&[0x22; 20]);
        let read_parents =
            || history_state(&backend)?.visible_parents(&backend, child, [parent].into_iter());
        let write_shallow = |value: &str, tick: u64| -> io::Result<()> {
            std::fs::write(&shallow, value)?;
            let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000 + tick);
            OpenOptions::new()
                .write(true)
                .open(&shallow)?
                .set_times(FileTimes::new().set_modified(modified))
        };
        assert_eq!(read_parents()?, vec![parent]);
        write_shallow(&format!("{parent}\r\n{child}\r\n"), 1)?;
        assert!(read_parents()?.is_empty());
        let cut_inputs = history_state(&backend)?.shallow.clone();
        write_shallow(&format!("{parent}\n"), 2)?;
        assert_ne!(history_state(&backend)?.shallow, cut_inputs);
        assert_eq!(read_parents()?, vec![parent]);
        write_shallow("invalid boundary\n", 3)?;
        assert!(read_parents().is_err());

        backend.save_history_state(&crate::history::ShallowState {
            graph: Some(crate::history::HistoryGraph {
                version: 2,
                missing: BTreeMap::from([(
                    child.to_string(),
                    BTreeSet::from([parent.to_string()]),
                )]),
                ..Default::default()
            }),
        })?;
        let backend = GitBackend::load(&settings(), &path)?;
        // Projected history ignores the invalid native boundary above.
        let filtered =
            history_state(&backend)?.visible_parents(&backend, child, [parent].into_iter())?;
        assert!(filtered.is_empty());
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
            .unwrap()
            .candidates
            .unwrap();
        flush(&backend);
        let encoded = serde_json::to_value(&block)?;
        let hex = encoded.as_str().unwrap();
        rusqlite::Connection::open(temp.path().join("lfs-cache.sqlite"))?.execute(
            "UPDATE blocks SET value=?1 WHERE key=?2",
            rusqlite::params![b"corrupt".as_slice(), hex.as_bytes()],
        )?;
        let root = gix::ObjectId::from_bytes_or_panic(root.as_bytes());
        let fresh = GitBackend::load(&settings(), &path)?;
        assert_eq!(
            shared(&fresh)?
                .lock()
                .unwrap()
                .node(&fresh, root, gix::objs::Kind::Tree)?
                .candidates()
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
        remove_metadata(temp.path(), "lfs-blob-state", None)?;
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
        remove_metadata(temp.path(), "lfs-ordinary-blobs", None)?;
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
