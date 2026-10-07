// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Disposable compressed topology, bound to an exact commit-index snapshot.
//!
//! DAG and member-tree segments are query-ready little-endian bytes. Opening a
//! snapshot reads immutable files and verifies their digests; it never scans
//! nodes to reconstruct flags, edges, or hash maps. Both areas use ordinary reads.

mod chain;
mod storage;

use std::collections::HashMap;
use std::fs;
use std::io;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;

use blake2::Blake2b512;
use digest::Digest as _;
use jj_core::object_id::ObjectId as _;
use jj_local_util::lock::FileLock;
use smallvec::SmallVec;

use super::composite::CompositeCommitIndex;
use super::entry::GlobalCommitPosition as Pos;
use super::readonly::ReadonlyCommitIndexSegment;
use storage::ORDINARY;
use storage::Segment;
use storage::Storage;
use storage::invalid;
use storage::segment;
use storage::u32_at;
use storage::u64_at;

const DIRECTORY: &str = "compressed-topology-v2";
const MAGIC: &[u8; 8] = b"KKDAG002";
const NODE_SIZE: usize = 24;
const EDGE_SIZE: usize = 24;

#[derive(Clone, Debug)]
pub(super) struct GraphCacheSource {
    path: PathBuf,
    key: String,
    commits: u32,
    writable: bool,
    index: Arc<ReadonlyCommitIndexSegment>,
    reader: Arc<OnceLock<Option<SharedSkeleton>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Edge {
    head: u32,
    first: u32,
    tail: u32,
    members: u64,
}

#[derive(Clone)]
pub(super) struct Skeleton {
    data: Storage,
    root: u64,
    commits: u32,
    nonempty: u64,
}

#[derive(Clone)]
pub(super) struct SharedSkeleton(Arc<Skeleton>);

impl std::fmt::Debug for SharedSkeleton {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedSkeleton").finish_non_exhaustive()
    }
}

impl SharedSkeleton {
    pub(super) fn has_chains(&self) -> bool {
        self.0.nonempty != 0
    }

    pub(super) fn is_special(&self, pos: Pos) -> bool {
        self.0.link(pos.0).is_ok_and(|link| link & ORDINARY == 0)
    }

    pub(super) fn hop(&self, pos: Pos) -> Option<(i64, Pos)> {
        self.0
            .chain_edge_at(pos.0)
            .ok()
            .flatten()
            .map(|(chain, edge)| (chain, Pos(edge.tail)))
    }

    /// Race the two available locators: membership in an already reached chain
    /// and the ordinary node's downstream endpoint. This bounds work by the
    /// shorter search without a persistent ordinary-node-to-chain index.
    pub(super) fn reached_chain(
        &self,
        pos: Pos,
        chains: &HashMap<i64, Pos>,
    ) -> io::Result<Option<i64>> {
        let mut head = pos.0;
        let mut link = self.0.link(head)?;
        if link & ORDINARY == 0 {
            return Ok(None);
        }
        let mut candidates = chains.iter();
        loop {
            let Some((&chain, &first)) = candidates.next() else {
                return Ok(None);
            };
            let edge = self.0.edge(chain as u64)?;
            if edge.tail < pos.0 && pos <= first && self.in_chain(chain, pos)? {
                return Ok(Some(chain));
            }

            let child = (link & !ORDINARY) as u32;
            if child <= head {
                return Err(invalid());
            }
            head = child;
            link = self.0.link(head)?;
            if link & ORDINARY == 0 {
                let (chain, _) = self.0.chain_from_head(head, link, pos.0)?;
                return Ok(Some(chain)
                    .filter(|chain| chains.get(chain).is_some_and(|&first| pos <= first)));
            }
        }
    }

    pub(super) fn floor(&self, chain: i64, limit: Pos, tail: Pos) -> io::Result<Pos> {
        let edge = self.0.edge(chain as u64)?;
        if edge.tail != tail.0 {
            return Err(invalid());
        }
        Ok(Pos(self
            .0
            .data
            .tree_floor(edge.members, limit.0)?
            .unwrap_or(tail.0)))
    }

    pub(super) fn in_chain(&self, chain: i64, pos: Pos) -> io::Result<bool> {
        let edge = self.0.edge(chain as u64)?;
        self.0.data.tree_contains(edge.members, pos.0)
    }
}

/// Query adapter over immutable bytes; no member-to-chain map is built at open.
pub(super) struct QuerySkeleton {
    shared: SharedSkeleton,
}

impl QuerySkeleton {
    pub(super) fn new(shared: SharedSkeleton) -> Self {
        Self { shared }
    }

    pub(super) fn hop(&self, pos: Pos) -> Option<(i64, Pos)> {
        self.shared.hop(pos)
    }

    pub(super) fn in_chain(&mut self, pos: Pos, chain: i64) -> io::Result<bool> {
        self.shared.in_chain(chain, pos)
    }

    pub(super) fn next_on_chain(&mut self, pos: Pos, targets: &[Pos]) -> io::Result<Pos> {
        if targets.contains(&pos) {
            return Ok(pos);
        }
        let Some((_, edge)) = self.shared.0.chain_edge_at(pos.0).ok().flatten() else {
            return Ok(pos);
        };
        let mut next = Pos(edge.tail);
        for &target in targets {
            if target > next
                && target < pos
                && self.shared.0.data.tree_contains(edge.members, target.0)?
            {
                next = target;
            }
        }
        Ok(next)
    }
}

impl GraphCacheSource {
    pub(super) fn for_index(
        dir: &Path,
        index: &Arc<ReadonlyCommitIndexSegment>,
        commits: u32,
        writable: bool,
    ) -> Self {
        Self {
            path: dir.join(DIRECTORY),
            key: index.id().hex(),
            commits,
            writable,
            index: index.clone(),
            reader: Arc::new(OnceLock::new()),
        }
    }

    pub(super) fn readonly(mut self) -> Self {
        self.writable = false;
        self.reader = Arc::new(OnceLock::new());
        self
    }

    pub(super) fn existing(&self) -> Option<SharedSkeleton> {
        if let Some(reader) = self.reader.get() {
            return reader.clone();
        }
        let reader = match self.load_inner(true) {
            Ok(reader) => reader,
            Err(error) => {
                tracing::debug!(%error, "compressed topology unavailable; using parent walk");
                return None;
            }
        };
        let shared = (reader.nonempty != 0).then(|| SharedSkeleton(Arc::new(reader)));
        let _already_initialized = self.reader.set(shared);
        self.reader.get().cloned().flatten()
    }

    pub(super) fn shared(&self, index: &CompositeCommitIndex) -> Option<SharedSkeleton> {
        self.reader
            .get_or_init(|| {
                self.open(index)
                    .map(|reader| SharedSkeleton(Arc::new(reader)))
            })
            .clone()
    }

    pub(super) fn open(&self, index: &CompositeCommitIndex) -> Option<Skeleton> {
        let result = (|| {
            match self.load() {
                Ok(reader) => return Ok(reader),
                Err(error) if !self.writable => return Err(error),
                Err(_) => {}
            }
            fs::create_dir_all(&self.path)?;
            let _lock = self.lock()?;
            if let Ok(reader) = self.load() {
                return Ok(reader);
            }
            let mut reader = Skeleton::build(index)?;
            reader.compact()?;
            self.save(&reader)?;
            self.collect_unreferenced()
                .inspect_err(|error| {
                    tracing::debug!(%error, "compressed orphan collection deferred");
                })
                .ok();
            Ok(reader)
        })();
        result
            .inspect_err(|error: &io::Error| {
                tracing::debug!(%error, "compressed topology unavailable; using parent walk");
            })
            .ok()
    }

    fn lock(&self) -> io::Result<FileLock> {
        FileLock::try_lock(self.path.join("lock"))
            .map_err(io::Error::other)?
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::WouldBlock, "compressed topology writer busy")
            })
    }

    /// Never create a cache for a command which did not previously request one.
    pub(super) fn update(&self, target: &Self, index: &CompositeCommitIndex) {
        if self.key == target.key || !self.path.exists() {
            return;
        }
        let result = (|| {
            let _lock = self.lock()?;
            if target.load().is_ok() {
                return Ok(());
            }
            let mut reader = match self.reader.get().and_then(|reader| reader.as_ref()) {
                Some(reader) => reader.0.as_ref().clone(),
                None => self.load()?,
            };
            // Normally identity of an ancestor segment proves prefix stability.
            // Squashing may remove it; compare the authoritative prefix then.
            let compatible = index
                .ancestor_files_without_local()
                .any(|segment| segment.id().hex() == self.key);
            if !compatible {
                let old = self.index.as_composite();
                if index.num_commits() < self.commits {
                    return Err(invalid());
                }
                for pos in 0..self.commits {
                    let pos = Pos(pos);
                    let a = old.entry_by_pos(pos);
                    let b = index.entry_by_pos(pos);
                    if a.commit_id() != b.commit_id()
                        || a.parent_positions() != b.parent_positions()
                    {
                        return Err(invalid());
                    }
                }
            }
            reader.extend(self.commits, index)?;
            reader.compact()?;
            target.save(&reader)?;
            if reader.data.segments.len() == 1 {
                target
                    .collect_unreferenced()
                    .inspect_err(|error| {
                        tracing::debug!(%error, "compressed orphan collection deferred");
                    })
                    .ok();
            }
            Ok::<_, io::Error>(())
        })();
        if let Err(error) = result {
            tracing::debug!(%error, "compressed update deferred to graph query");
        }
    }

    fn manifest(&self) -> PathBuf {
        self.path.join(format!("{}.root", self.key))
    }

    /// All published roots remain valid, including sibling/old operations.
    /// With the writer lock held, immutable files unreferenced by every root
    /// can be removed. Existing readers already own their bytes, not mappings.
    fn collect_unreferenced(&self) -> io::Result<()> {
        use std::collections::HashSet;

        let entries = fs::read_dir(&self.path)?.collect::<io::Result<Vec<_>>>()?;
        let mut retained = HashSet::new();
        for entry in &entries {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("root") {
                continue;
            }
            let bytes = fs::read(path)?;
            if bytes.len() < 232 || &bytes[..8] != MAGIC {
                return Err(invalid());
            }
            let (payload, digest) = bytes.split_at(bytes.len() - 64);
            let count = u32_at(payload, 12)? as usize;
            if payload.len() != 168 + count * 128
                || Blake2b512::digest(payload).as_slice() != digest
            {
                return Err(invalid());
            }
            for hashes in payload[168..].as_chunks::<128>().0 {
                retained.insert(format!("{}.dag", hex(&hashes[..64])));
                retained.insert(format!("{}.chains", hex(&hashes[64..])));
            }
        }
        for entry in entries {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some((stem, extension)) = name.rsplit_once('.') else {
                continue;
            };
            if stem.len() == 128
                && stem.bytes().all(|b| b.is_ascii_hexdigit())
                && matches!(extension, "dag" | "chains")
                && !retained.contains(name)
            {
                fs::remove_file(entry.path())?;
            }
        }
        Ok(())
    }

    fn load(&self) -> io::Result<Skeleton> {
        self.load_inner(false)
    }

    fn load_inner(&self, only_compressible: bool) -> io::Result<Skeleton> {
        let bytes = fs::read(self.manifest())?;
        if bytes.len() < 40 + 128 + 64 || &bytes[..8] != MAGIC {
            return Err(invalid());
        }
        let (payload, digest) = bytes.split_at(bytes.len() - 64);
        if Blake2b512::digest(payload).as_slice() != digest {
            return Err(invalid());
        }
        if payload.get(40..168) != Some(self.key.as_bytes()) || u32_at(payload, 8)? != self.commits
        {
            return Err(invalid());
        }
        let count = u32_at(payload, 12)? as usize;
        if count == 0 || count > 128 || payload.len() != 168 + count * 128 {
            return Err(invalid());
        }
        let root = u64_at(payload, 16)?;
        let nonempty = u64_at(payload, 24)?;
        let mut data = Storage::default();
        if only_compressible && nonempty == 0 {
            return Ok(Skeleton {
                data,
                root,
                commits: self.commits,
                nonempty,
            });
        }
        for entry in payload[168..].as_chunks::<128>().0 {
            let dag = super::cache_io::read_segment(
                &self.path.join(format!("{}.dag", hex(&entry[..64]))),
                &entry[..64],
            )?;
            let chains = super::cache_io::read_segment(
                &self.path.join(format!("{}.chains", hex(&entry[64..]))),
                &entry[64..],
            )?;
            if dag.len() < 8 || chains.len() < 8 {
                return Err(invalid());
            }
            data.segments.push(Segment {
                dag: Arc::new(dag),
                chains: Arc::new(chains),
                digests: Some((
                    entry[..64].try_into().unwrap(),
                    entry[64..].try_into().unwrap(),
                )),
            });
        }
        if self.commits != 0 {
            data.read(false, root, 2048)?;
        }
        Ok(Skeleton {
            data,
            root,
            commits: self.commits,
            nonempty,
        })
    }

    fn save(&self, reader: &Skeleton) -> io::Result<()> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&reader.commits.to_le_bytes());
        bytes.extend_from_slice(&(reader.data.segments.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&reader.root.to_le_bytes());
        bytes.extend_from_slice(&reader.nonempty.to_le_bytes());
        bytes.extend_from_slice(&0_u64.to_le_bytes());
        bytes.extend_from_slice(self.key.as_bytes());
        for (index, segment) in reader.data.segments.iter().enumerate() {
            for (contents, extension, digest) in [
                (
                    &segment.dag,
                    "dag",
                    segment.digests.as_ref().map(|hashes| &hashes.0),
                ),
                (
                    &segment.chains,
                    "chains",
                    segment.digests.as_ref().map(|hashes| &hashes.1),
                ),
            ] {
                let digest = digest
                    .copied()
                    .unwrap_or_else(|| Blake2b512::digest(contents.as_slice()).into());
                let path = self.path.join(format!("{}.{}", hex(&digest), extension));
                // Prefix files came from a verified load. A newly built suffix
                // may reproduce the name of a corrupt cache file: repair it.
                if !path.exists()
                    || (index + 1 == reader.data.segments.len()
                        && fs::read(&path)
                            .is_ok_and(|bytes| bytes.as_slice() != contents.as_slice()))
                {
                    atomic_write(&path, contents)?;
                }
                bytes.extend_from_slice(&digest);
            }
        }
        let digest = Blake2b512::digest(&bytes);
        bytes.extend_from_slice(&digest);
        atomic_write(&self.manifest(), &bytes)
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut result = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        write!(result, "{byte:02x}").unwrap();
    }
    result
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(path.parent().ok_or_else(invalid)?)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    #[cfg(unix)]
    fs::File::open(path.parent().unwrap())?.sync_all()?;
    Ok(())
}

impl Skeleton {
    fn link(&self, pos: u32) -> io::Result<u64> {
        if pos >= self.commits {
            return Err(invalid());
        }
        let link = self.data.directory_get(self.root, pos)?;
        if link & ORDINARY != 0 && (link & !ORDINARY) >= u64::from(self.commits) {
            return Err(invalid());
        }
        Ok(link)
    }

    fn set(&mut self, pos: u32, link: u64) -> io::Result<()> {
        self.root = self.data.directory_set(self.root, pos, link)?;
        Ok(())
    }

    fn node_edge_refs(
        &self,
        pos: u32,
        link: u64,
    ) -> io::Result<(u32, impl Iterator<Item = u64> + use<>)> {
        if link & ORDINARY != 0 {
            return Err(invalid());
        }
        let bytes = self.data.read(false, link, NODE_SIZE)?;
        if u32_at(bytes, 0)? != pos {
            return Err(invalid());
        }
        let count = u32_at(bytes, 8)? as usize;
        let edges = u64_at(bytes, 16)?;
        if count != 0 {
            self.data.read(
                false,
                edges,
                count.checked_mul(EDGE_SIZE).ok_or_else(invalid)?,
            )?;
        }
        let references = (0..count).map(move |i| edges + (i * EDGE_SIZE) as u64);
        Ok((u32_at(bytes, 4)?, references))
    }

    fn put_node(&mut self, pos: u32, children: u32, edges: &[Edge]) -> io::Result<()> {
        let mut bytes = Vec::with_capacity(edges.len() * EDGE_SIZE);
        for edge in edges {
            if edge.head != pos || edge.tail >= pos || edge.first >= pos || edge.first < edge.tail {
                return Err(invalid());
            }
            bytes.extend_from_slice(&edge.head.to_le_bytes());
            bytes.extend_from_slice(&edge.first.to_le_bytes());
            bytes.extend_from_slice(&edge.tail.to_le_bytes());
            bytes.extend_from_slice(&0_u32.to_le_bytes());
            bytes.extend_from_slice(&edge.members.to_le_bytes());
        }
        let edge_ref = if bytes.is_empty() {
            0
        } else {
            self.data.append(false, &bytes)?
        };
        let mut bytes = Vec::with_capacity(NODE_SIZE);
        for value in [pos, children, edges.len() as u32, 0] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        bytes.extend_from_slice(&edge_ref.to_le_bytes());
        let reference = self.data.append(false, &bytes)?;
        self.set(pos, reference)
    }

    fn edge(&self, reference: u64) -> io::Result<Edge> {
        let bytes = self.data.read(false, reference, EDGE_SIZE)?;
        let edge = Edge {
            head: u32_at(bytes, 0)?,
            first: u32_at(bytes, 4)?,
            tail: u32_at(bytes, 8)?,
            members: u64_at(bytes, 16)?,
        };
        if edge.head >= self.commits
            || edge.tail > edge.first
            || edge.first >= edge.head
            || (edge.tail == edge.first && edge.members != 0)
            || (edge.tail != edge.first && edge.members == 0)
        {
            return Err(invalid());
        }
        Ok(edge)
    }

    fn edges(&self, pos: u32) -> io::Result<(u32, Vec<Edge>)> {
        let (children, references) = self.node_edge_refs(pos, self.link(pos)?)?;
        Ok((
            children,
            references
                .map(|r| self.edge(r))
                .collect::<io::Result<Vec<_>>>()?,
        ))
    }

    fn chain_at(&self, pos: u32) -> io::Result<Option<i64>> {
        Ok(self.chain_edge_at(pos)?.map(|(chain, _)| chain))
    }

    fn chain_edge_at(&self, pos: u32) -> io::Result<Option<(i64, Edge)>> {
        let mut head = pos;
        let mut link = self.link(head)?;
        if link & ORDINARY == 0 {
            return Ok(None);
        }
        loop {
            let child = (link & !ORDINARY) as u32;
            if child <= head {
                return Err(invalid());
            }
            head = child;
            link = self.link(head)?;
            if link & ORDINARY == 0 {
                break;
            }
        }
        self.chain_from_head(head, link, pos).map(Some)
    }

    fn chain_from_head(&self, head: u32, link: u64, pos: u32) -> io::Result<(i64, Edge)> {
        for reference in self.node_edge_refs(head, link)?.1 {
            let edge = self.edge(reference)?;
            if edge.tail < pos && pos <= edge.first && self.data.tree_contains(edge.members, pos)? {
                return Ok((reference as i64, edge));
            }
        }
        Err(invalid())
    }

    fn build(index: &CompositeCommitIndex) -> io::Result<Self> {
        let commits = index.num_commits();
        let mut children = vec![0_u32; commits as usize];
        let mut sole = vec![0_u32; commits as usize];
        for pos in 0..commits {
            for parent in index.entry_by_pos(Pos(pos)).parent_positions() {
                if parent.0 >= pos {
                    return Err(invalid());
                }
                children[parent.0 as usize] += 1;
                sole[parent.0 as usize] = pos;
            }
        }
        let special = (0..commits)
            .map(|pos| {
                children[pos as usize] != 1 || index.entry_by_pos(Pos(pos)).num_parents() != 1
            })
            .collect::<Vec<_>>();
        let mut data = Storage::default();
        data.begin()?;
        let mut result = Self {
            data,
            root: 0,
            commits,
            nonempty: 0,
        };
        for pos in 0..commits {
            if !special[pos as usize] {
                result.set(pos, ORDINARY | u64::from(sole[pos as usize]))?;
                continue;
            }
            let mut edges = Vec::new();
            for parent in index.entry_by_pos(Pos(pos)).parent_positions() {
                let mut tail = parent.0;
                let mut members = Vec::new();
                while !special[tail as usize] {
                    members.push(tail);
                    tail = index.entry_by_pos(Pos(tail)).parent_positions()[0].0;
                }
                members.reverse();
                let root = result.data.tree_build(&members)?;
                result.nonempty += u64::from(root != 0);
                edges.push(Edge {
                    head: pos,
                    first: parent.0,
                    tail,
                    members: root,
                });
            }
            result.put_node(pos, children[pos as usize], &edges)?;
        }
        Ok(result)
    }

    fn extend(&mut self, start: u32, index: &CompositeCommitIndex) -> io::Result<()> {
        if start != self.commits || start > index.num_commits() {
            return Err(invalid());
        }
        self.data.begin()?;
        self.commits = index.num_commits();
        for pos in start..self.commits {
            let mut edges: SmallVec<[Edge; 2]> = index
                .entry_by_pos(Pos(pos))
                .parent_positions()
                .into_iter()
                .map(|parent| Edge {
                    head: pos,
                    first: parent.0,
                    tail: parent.0,
                    members: 0,
                })
                .collect();
            let mut order: SmallVec<[usize; 2]> = (0..edges.len()).collect();
            order.sort_unstable_by_key(|&i| edges[i].first);
            // Process ancestors before descendants. Once a leaf moves to this
            // new endpoint, all parents inside its old chain are already done.
            // Keep output edges in their original order, and count duplicate
            // parents together so a twice-used leaf never becomes ordinary.
            let mut offset = 0;
            while offset < order.len() {
                let begin = offset;
                let parent = Pos(edges[order[begin]].first);
                while offset < order.len() && edges[order[offset]].first == parent.0 {
                    offset += 1;
                }
                let added = u32::try_from(offset - begin).map_err(|_| invalid())?;
                if parent.0 >= pos {
                    return Err(invalid());
                }
                let link = self.link(parent.0)?;
                if link & ORDINARY != 0 {
                    // The only child is encoded in the same slot as a special
                    // node reference. Locate the old downstream endpoint before
                    // turning this interior member into a branch.
                    let id = self.chain_at(parent.0)?.ok_or_else(invalid)?;
                    let old = self.edge(id as u64)?;
                    let (lower, upper) = self.data.tree_split(old.members, parent.0)?;
                    let (count, mut outgoing) = self.edges(old.head)?;
                    let edge = outgoing
                        .iter_mut()
                        .find(|edge| **edge == old)
                        .ok_or_else(invalid)?;
                    self.nonempty -= u64::from(old.members != 0);
                    self.nonempty += u64::from(lower != 0) + u64::from(upper != 0);
                    *edge = Edge {
                        head: old.head,
                        first: if upper == 0 {
                            parent.0
                        } else {
                            self.data.summary(upper)?.max
                        },
                        tail: parent.0,
                        members: upper,
                    };
                    self.put_node(old.head, count, &outgoing)?;
                    let edge = Edge {
                        head: parent.0,
                        first: if lower == 0 {
                            old.tail
                        } else {
                            self.data.summary(lower)?.max
                        },
                        tail: old.tail,
                        members: lower,
                    };
                    self.put_node(
                        parent.0,
                        1_u32.checked_add(added).ok_or_else(invalid)?,
                        &[edge],
                    )?;
                } else {
                    let (count, outgoing) = self.edges(parent.0)?;
                    if count == 0 && added == 1 && index.entry_by_pos(parent).num_parents() == 1 {
                        let mut edge = *outgoing.first().ok_or_else(invalid)?;
                        let one = self.data.tree_build(&[parent.0])?;
                        let root = self.data.tree_join(edge.members, one)?;
                        self.nonempty += u64::from(edge.members == 0);
                        edge.head = pos;
                        edge.first = parent.0;
                        edge.members = root;
                        self.set(parent.0, ORDINARY | u64::from(pos))?;
                        edges[order[begin]] = edge;
                        continue;
                    }
                    self.put_node(
                        parent.0,
                        count.checked_add(added).ok_or_else(invalid)?,
                        &outgoing,
                    )?;
                }
            }
            self.put_node(pos, 0, &edges)?;
        }
        Ok(())
    }

    /// Merge a geometric suffix. References into untouched prefix segments stay
    /// valid; copied DAG/member blocks retain sharing via write-time memo tables.
    fn compact(&mut self) -> io::Result<()> {
        let mut start = self.data.segments.len() - 1;
        let size = |segment: &Segment| segment.dag.len() + segment.chains.len();
        let mut weight = size(&self.data.segments[start]);
        while start > 0 && weight.saturating_mul(2) >= size(&self.data.segments[start - 1]) {
            start -= 1;
            weight += size(&self.data.segments[start]);
        }
        if start == self.data.segments.len() - 1 {
            return Ok(());
        }
        let mut target = Storage {
            segments: self.data.segments[..start].to_vec(),
        };
        target.begin()?;
        let mut dag = HashMap::new();
        let mut chains = HashMap::new();
        let root = self.copy_directory(self.root, 3, start, &mut target, &mut dag, &mut chains)?;
        self.data = target;
        self.root = root;
        Ok(())
    }

    fn copy_directory(
        &self,
        reference: u64,
        level: u32,
        start: usize,
        target: &mut Storage,
        dag: &mut HashMap<u64, u64>,
        chains: &mut HashMap<u64, u64>,
    ) -> io::Result<u64> {
        if reference == 0 || segment(reference) < start {
            return Ok(reference);
        }
        if let Some(&found) = dag.get(&reference) {
            return Ok(found);
        }
        let mut bytes = self.data.read(false, reference, 2048)?.to_vec();
        for slot in bytes.as_chunks_mut::<8>().0 {
            let reference = u64_at(slot, 0)?;
            let copied = if level != 0 {
                self.copy_directory(reference, level - 1, start, target, dag, chains)?
            } else if reference == 0 || reference & ORDINARY != 0 || segment(reference) < start {
                reference
            } else {
                self.copy_node(reference, start, target, dag, chains)?
            };
            slot.copy_from_slice(&copied.to_le_bytes());
        }
        let copied = target.append(false, &bytes)?;
        dag.insert(reference, copied);
        Ok(copied)
    }

    fn copy_node(
        &self,
        reference: u64,
        start: usize,
        target: &mut Storage,
        dag: &mut HashMap<u64, u64>,
        chains: &mut HashMap<u64, u64>,
    ) -> io::Result<u64> {
        if let Some(&found) = dag.get(&reference) {
            return Ok(found);
        }
        let mut node = self.data.read(false, reference, NODE_SIZE)?.to_vec();
        let count = u32_at(&node, 8)? as usize;
        let edges = u64_at(&node, 16)?;
        if count != 0 && segment(edges) >= start {
            let mut bytes = self
                .data
                .read(
                    false,
                    edges,
                    count.checked_mul(EDGE_SIZE).ok_or_else(invalid)?,
                )?
                .to_vec();
            for edge in bytes.as_chunks_mut::<EDGE_SIZE>().0 {
                let root = self
                    .data
                    .copy_tree(u64_at(edge, 16)?, start, target, chains)?;
                edge[16..24].copy_from_slice(&root.to_le_bytes());
            }
            let edges = target.append(false, &bytes)?;
            node[16..24].copy_from_slice(&edges.to_le_bytes());
        }
        let copied = target.append(false, &node)?;
        dag.insert(reference, copied);
        Ok(copied)
    }
}

#[cfg(test)]
pub(crate) mod tests;
