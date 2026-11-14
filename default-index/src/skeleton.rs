// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Disposable, versioned compression of degree-one commit paths.
//!
//! Positions belong to an exact commit-index snapshot, not to a repository view
//! or a revset. A chain ID survives movement of its downstream endpoint. SQLite
//! snapshots are immutable sparse overlays; geometric merging bounds lookup
//! depth without copying a large base for each newly-created commit.

use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::time::Duration;

use jj_core::object_id::ObjectId as _;
use rusqlite::Connection;
use rusqlite::OpenFlags;
use rusqlite::OptionalExtension as _;
use rusqlite::params;

use super::composite::CompositeCommitIndex;
use super::entry::GlobalCommitPosition;
use super::readonly::ReadonlyCommitIndexSegment;

const FORMAT_VERSION: i64 = 1;
const DATABASE_NAME: &str = "skeleton.sqlite";

#[derive(Clone, Debug)]
pub(super) struct GraphCacheSource {
    path: PathBuf,
    key: String,
    commits: u32,
    writable: bool,
    reader: Arc<OnceLock<Option<SharedSkeleton>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Node {
    children: u32,
    chain: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Chain {
    head: u32,
    first: u32,
    tail: u32,
}

/// Indexed positions are dense. Flags avoid hashing every nontrivial node both
/// while loading the cache and while walking its compressed edges.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SpecialPositions {
    flags: Vec<bool>,
}

impl SpecialPositions {
    fn new(commits: u32) -> Self {
        Self {
            flags: vec![false; commits as usize],
        }
    }

    fn contains(&self, pos: &u32) -> bool {
        self.flags.get(*pos as usize).copied().unwrap_or(false)
    }

    fn set(&mut self, pos: u32, special: bool) -> rusqlite::Result<()> {
        let flag = self
            .flags
            .get_mut(pos as usize)
            .ok_or(rusqlite::Error::InvalidQuery)?;
        *flag = special;
        Ok(())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.flags.iter().filter(|&&special| special).count()
    }
}

/// The connection and its temporary lineage belong to one exact index snapshot.
pub(super) struct Skeleton {
    connection: Connection,
    snapshot: i64,
    next_chain: i64,
    special: Arc<SpecialPositions>,
    hops: HashMap<u32, Option<(i64, GlobalCommitPosition)>>,
    selected_chains: HashMap<u32, Option<i64>>,
}

/// Snapshot-owned reader, shared by queries without holding a statement across yields.
#[derive(Clone)]
pub(super) struct SharedSkeleton(Arc<SharedGraph>);

struct SharedGraph {
    reader: Mutex<Skeleton>,
    special: Arc<SpecialPositions>,
    hops: HashMap<u32, Option<(i64, GlobalCommitPosition)>>,
}

impl std::fmt::Debug for SharedSkeleton {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedSkeleton").finish_non_exhaustive()
    }
}

impl SharedSkeleton {
    fn new(mut reader: Skeleton) -> Self {
        let hops = std::mem::take(&mut reader.hops);
        Self(Arc::new(SharedGraph {
            special: reader.special.clone(),
            reader: Mutex::new(reader),
            hops,
        }))
    }

    pub(super) fn has_chains(&self) -> bool {
        !self.0.hops.is_empty()
    }

    pub(super) fn is_special(&self, pos: GlobalCommitPosition) -> bool {
        self.0.special.contains(&pos.0)
    }

    pub(super) fn hop(&self, pos: GlobalCommitPosition) -> Option<(i64, GlobalCommitPosition)> {
        if self.0.special.contains(&pos.0) {
            return None;
        }
        if let Some(hop) = self.0.hops.get(&pos.0) {
            return *hop;
        }
        self.0.reader.lock().ok()?.hop(pos)
    }

    /// Consult existing member metadata only for queried boundaries, never for every walked node.
    pub(super) fn chain_at(&self, pos: GlobalCommitPosition) -> rusqlite::Result<Option<i64>> {
        if self.0.special.contains(&pos.0) {
            return Ok(None);
        }
        if let Some(Some((chain, _))) = self.0.hops.get(&pos.0) {
            return Ok(Some(*chain));
        }
        let mut reader = self
            .0
            .reader
            .lock()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        if reader.special.contains(&pos.0) {
            return Ok(None);
        }
        if let Some(chain) = reader.selected_chains.get(&pos.0) {
            return Ok(*chain);
        }
        let chain = reader.node(pos.0)?.chain;
        reader.selected_chains.insert(pos.0, chain);
        Ok(chain)
    }

    /// Last member at or below a query boundary, with sparse overlay tombstones applied.
    pub(super) fn floor(
        &self,
        chain: i64,
        limit: GlobalCommitPosition,
        tail: GlobalCommitPosition,
    ) -> rusqlite::Result<GlobalCommitPosition> {
        let reader = self
            .0
            .reader
            .lock()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        // Seek a predecessor independently in each immutable overlay. A global
        // ORDER BY across all member rows sorts the entire matching chain even
        // when the caller needs only one position.
        let mut predecessor = reader.connection.prepare_cached(
            "SELECT max((SELECT m.pos FROM members m
              WHERE m.snapshot=a.snapshot AND m.chain=?1 AND m.pos<=?2 AND m.pos>?3
              ORDER BY m.pos DESC LIMIT 1)) FROM lineage a",
        )?;
        let mut presence = reader.connection.prepare_cached(
            "SELECT m.present FROM lineage a CROSS JOIN members m
             WHERE m.snapshot=a.snapshot AND m.chain=?1 AND m.pos=?2
             ORDER BY a.rank LIMIT 1",
        )?;
        let mut bound = limit.0;
        loop {
            let pos: Option<u32> =
                predecessor.query_row(params![chain, bound, tail.0], |row| row.get(0))?;
            let Some(pos) = pos else {
                return Ok(tail);
            };
            if presence.query_row(params![chain, pos], |row| row.get::<_, bool>(0))? {
                return Ok(GlobalCommitPosition(pos));
            }
            bound = pos - 1;
        }
    }
}

/// Small boundary memo owned by one graph query. Shared immutable hops do not
/// need a lock, and repeated selected-target tests do not lock the SQL connection.
pub(super) struct QuerySkeleton {
    shared: SharedSkeleton,
    selected_chains: HashMap<GlobalCommitPosition, Option<i64>>,
}

impl QuerySkeleton {
    pub(super) fn new(shared: SharedSkeleton) -> Self {
        Self {
            shared,
            selected_chains: HashMap::new(),
        }
    }

    pub(super) fn hop(&self, pos: GlobalCommitPosition) -> Option<(i64, GlobalCommitPosition)> {
        self.shared.hop(pos)
    }

    pub(super) fn in_chain(
        &mut self,
        pos: GlobalCommitPosition,
        chain: i64,
    ) -> rusqlite::Result<bool> {
        if self.shared.0.special.contains(&pos.0) {
            return Ok(false);
        }
        if let Some(found) = self.selected_chains.get(&pos) {
            return Ok(*found == Some(chain));
        }
        let found = self.shared.chain_at(pos)?;
        self.selected_chains.insert(pos, found);
        Ok(found == Some(chain))
    }

    pub(super) fn next_on_chain(
        &mut self,
        pos: GlobalCommitPosition,
        targets: &[GlobalCommitPosition],
    ) -> rusqlite::Result<GlobalCommitPosition> {
        if targets.contains(&pos) {
            return Ok(pos);
        }
        let Some((chain, tail)) = self.hop(pos) else {
            return Ok(pos);
        };
        let mut next = tail;
        for &target in targets {
            if target > next && target < pos && self.in_chain(target, chain)? {
                next = target;
            }
        }
        Ok(next)
    }
}

impl GraphCacheSource {
    pub(super) fn for_index(
        dir: &Path,
        index: &ReadonlyCommitIndexSegment,
        commits: u32,
        writable: bool,
    ) -> Self {
        Self {
            path: dir.join(DATABASE_NAME),
            key: index.id().hex(),
            commits,
            writable,
            reader: Arc::new(OnceLock::new()),
        }
    }

    pub(super) fn readonly(mut self) -> Self {
        self.writable = false;
        self.reader = Arc::new(OnceLock::new());
        self
    }

    /// New topology consumers reuse an existing snapshot without causing a
    /// formerly cheap non-graph command to build the entire cache on a miss.
    pub(super) fn existing(&self) -> Option<SharedSkeleton> {
        if let Some(reader) = self.reader.get() {
            return reader.clone();
        }
        let reader = self
            .try_existing()
            .inspect_err(|error| {
                tracing::debug!(%error, "compressed query cache unavailable; using parent walk");
            })
            .ok()?;
        // A present snapshot with no ordinary chains is a stable negative
        // result. A missing/locked cache is not: a graph query can build it later.
        let shared = reader.map(SharedSkeleton::new);
        let _already_initialized = self.reader.set(shared);
        self.reader.get().cloned().flatten()
    }

    fn try_existing(&self) -> rusqlite::Result<Option<Skeleton>> {
        let connection = open_database(&self.path, false)?;
        let Some((snapshot, next_chain)) = find_snapshot(&connection, &self.key, self.commits)?
        else {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        };
        let mut reader = Skeleton::from_connection(connection);
        reader.activate(snapshot, next_chain)?;
        // An empty partial chain index proves that no ancestor path can be
        // shortened. Avoid loading all special-node flags in that case.
        let has_chains: bool = reader.connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM lineage a CROSS JOIN chains c
             WHERE c.snapshot=a.snapshot AND c.first!=c.tail)",
            [],
            |row| row.get(0),
        )?;
        if !has_chains {
            return Ok(None);
        }
        reader.load_graph_metadata()?;
        Ok(Some(reader))
    }

    pub(super) fn shared(&self, index: &CompositeCommitIndex) -> Option<SharedSkeleton> {
        self.reader
            .get_or_init(|| self.open(index).map(SharedSkeleton::new))
            .clone()
    }

    pub(super) fn open(&self, index: &CompositeCommitIndex) -> Option<Skeleton> {
        self.try_open(index)
            .inspect_err(|error| {
                tracing::debug!(%error, "compressed graph cache unavailable; using parent walk");
            })
            .ok()
    }

    fn try_open(&self, index: &CompositeCommitIndex) -> rusqlite::Result<Skeleton> {
        let connection = open_database(&self.path, self.writable)?;
        let found = find_snapshot(&connection, &self.key, self.commits)?;
        let mut skeleton = Skeleton::from_connection(connection);
        if let Some((snapshot, next_chain)) = found {
            skeleton.activate(snapshot, next_chain)?;
        } else if self.writable {
            skeleton.build(&self.key, index)?;
        } else {
            return Err(rusqlite::Error::QueryReturnedNoRows);
        }
        skeleton.load_graph_metadata()?;
        Ok(skeleton)
    }

    /// Extend an existing cache only. Commands which never requested a graph
    /// don't pay for creating one as a side effect of writing their index.
    pub(super) fn update(&self, target: &Self, index: &CompositeCommitIndex) {
        if self.key == target.key || !self.path.exists() {
            return;
        }
        let result: rusqlite::Result<()> = (|| {
            let connection = open_database(&self.path, true)?;
            if find_snapshot(&connection, &target.key, target.commits)?.is_some() {
                return Ok(());
            }
            let Some((base, next_chain)) = find_snapshot(&connection, &self.key, self.commits)?
            else {
                return Ok(());
            };
            let mut skeleton = Skeleton::from_connection(connection);
            skeleton.activate(base, next_chain)?;
            skeleton.extend(&target.key, self.commits, index)
        })();
        if let Err(error) = result {
            tracing::debug!(%error, "compressed graph update deferred to next graph query");
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;

fn open_database(path: &Path, writable: bool) -> rusqlite::Result<Connection> {
    let flags = if writable {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let connection = Connection::open_with_flags(path, flags)?;
    connection.busy_timeout(Duration::ZERO)?;
    connection.pragma_update(None, "mmap_size", 256_i64 * 1024 * 1024)?;
    let mapped: i64 = connection.pragma_query_value(None, "mmap_size", |row| row.get(0))?;
    tracing::debug!(mmap_size = mapped, "opened compressed graph cache");
    let version: i64 = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version == 0 && writable {
        connection.execute_batch(
            "PRAGMA journal_mode=WAL;
             BEGIN IMMEDIATE;
             CREATE TABLE IF NOT EXISTS snapshots (
                 id INTEGER PRIMARY KEY, key TEXT UNIQUE NOT NULL,
                 parent INTEGER, commits INTEGER NOT NULL, next_chain INTEGER NOT NULL,
                 weight INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS nodes (
                 snapshot INTEGER NOT NULL, pos INTEGER NOT NULL,
                 children INTEGER NOT NULL, chain INTEGER,
                 PRIMARY KEY(snapshot,pos)) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS special_nodes ON nodes(snapshot,pos) WHERE chain IS NULL;
             CREATE TABLE IF NOT EXISTS chains (
                 snapshot INTEGER NOT NULL, chain INTEGER NOT NULL,
                 head INTEGER NOT NULL, first INTEGER NOT NULL, tail INTEGER NOT NULL,
                 PRIMARY KEY(snapshot,chain)) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS chain_hops ON chains(snapshot,chain,first,tail) WHERE first!=tail;
             CREATE TABLE IF NOT EXISTS chain_heads (
                 snapshot INTEGER NOT NULL, head INTEGER NOT NULL,
                 chain INTEGER NOT NULL, present INTEGER NOT NULL,
                 PRIMARY KEY(snapshot,head,chain)) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS members (
                 snapshot INTEGER NOT NULL, chain INTEGER NOT NULL,
                 pos INTEGER NOT NULL, present INTEGER NOT NULL,
                 PRIMARY KEY(snapshot,chain,pos)) WITHOUT ROWID;
             PRAGMA user_version=1;
             COMMIT;",
        )?;
    } else if version != FORMAT_VERSION {
        return Err(rusqlite::Error::InvalidQuery);
    }
    connection.execute_batch(
        "CREATE TEMP TABLE lineage (snapshot INTEGER PRIMARY KEY, rank INTEGER NOT NULL);
         CREATE INDEX lineage_rank ON lineage(rank);",
    )?;
    Ok(connection)
}

fn find_snapshot(
    connection: &Connection,
    key: &str,
    commits: u32,
) -> rusqlite::Result<Option<(i64, i64)>> {
    connection
        .query_row(
            "SELECT id,next_chain FROM snapshots WHERE key=?1 AND commits=?2",
            params![key, commits],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
}

impl Skeleton {
    fn from_connection(connection: Connection) -> Self {
        Self {
            connection,
            snapshot: 0,
            next_chain: 0,
            special: Arc::default(),
            hops: HashMap::new(),
            selected_chains: HashMap::new(),
        }
    }

    fn activate(&mut self, snapshot: i64, next_chain: i64) -> rusqlite::Result<()> {
        self.connection.execute("DELETE FROM lineage", [])?;
        let mut current = Some(snapshot);
        let mut rank = 0;
        while let Some(id) = current {
            if rank > 128 {
                return Err(rusqlite::Error::InvalidQuery);
            }
            self.connection
                .execute("INSERT INTO lineage VALUES(?1,?2)", params![id, rank])?;
            current = self.connection.query_row(
                "SELECT parent FROM snapshots WHERE id=?1",
                [id],
                |row| row.get(0),
            )?;
            rank += 1;
        }
        self.snapshot = snapshot;
        self.next_chain = next_chain;
        Ok(())
    }

    fn build(&mut self, key: &str, index: &CompositeCommitIndex) -> rusqlite::Result<()> {
        let count = index.num_commits();
        let mut nodes = vec![
            Node {
                children: 0,
                chain: None
            };
            count as usize
        ];
        for pos in 0..count {
            for parent in index
                .entry_by_pos(GlobalCommitPosition(pos))
                .parent_positions()
            {
                nodes[parent.0 as usize].children += 1;
            }
        }
        let special: Vec<bool> = (0..count)
            .map(|pos| {
                nodes[pos as usize].children != 1
                    || index.entry_by_pos(GlobalCommitPosition(pos)).num_parents() != 1
            })
            .collect();
        self.connection.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            self.start_snapshot(key, None, count)?;
            for head in 0..count {
                if !special[head as usize] {
                    continue;
                }
                for mut parent in index
                    .entry_by_pos(GlobalCommitPosition(head))
                    .parent_positions()
                {
                    let first = parent.0;
                    let chain = self.next_chain;
                    self.next_chain += 1;
                    while !special[parent.0 as usize] {
                        nodes[parent.0 as usize].chain = Some(chain);
                        self.put_member(chain, parent.0, true)?;
                        parent = index.entry_by_pos(parent).parent_positions()[0];
                    }
                    self.put_chain(
                        chain,
                        Chain {
                            head,
                            first,
                            tail: parent.0,
                        },
                    )?;
                }
            }
            for (pos, node) in nodes.into_iter().enumerate() {
                self.put_node(pos as u32, node)?;
            }
            self.finish_snapshot()?;
            self.connection.execute_batch("COMMIT")
        })();
        if result.is_err() {
            drop(self.connection.execute_batch("ROLLBACK"));
        }
        result
    }

    fn start_snapshot(
        &mut self,
        key: &str,
        parent: Option<i64>,
        commits: u32,
    ) -> rusqlite::Result<()> {
        self.connection.execute(
            "INSERT INTO snapshots(key,parent,commits,next_chain) VALUES(?1,?2,?3,?4)",
            params![key, parent, commits, self.next_chain],
        )?;
        let snapshot = self.connection.last_insert_rowid();
        self.activate(snapshot, self.next_chain)
    }

    fn finish_snapshot(&mut self) -> rusqlite::Result<()> {
        self.connection.execute(
            "UPDATE snapshots SET next_chain=?2,
             weight=(SELECT count(*) FROM nodes WHERE snapshot=?1)
                   +(SELECT count(*) FROM chains WHERE snapshot=?1)
                   +(SELECT count(*) FROM chain_heads WHERE snapshot=?1)
                   +(SELECT count(*) FROM members WHERE snapshot=?1) WHERE id=?1",
            params![self.snapshot, self.next_chain],
        )?;
        // Same size-ratio policy as the commit index. Preserve old roots while
        // merging their records into the new overlay with newest records winning.
        loop {
            let (parent, weight): (Option<i64>, i64) = self.connection.query_row(
                "SELECT parent,weight FROM snapshots WHERE id=?1",
                [self.snapshot],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let Some(parent) = parent else { break };
            let (grandparent, parent_weight): (Option<i64>, i64) = self.connection.query_row(
                "SELECT parent,weight FROM snapshots WHERE id=?1",
                [parent],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            if weight.saturating_mul(2) < parent_weight {
                break;
            }
            for table in ["nodes", "chains", "members", "chain_heads"] {
                let columns = match table {
                    "nodes" => "pos,children,chain",
                    "chains" => "chain,head,first,tail",
                    "chain_heads" => "head,chain,present",
                    _ => "chain,pos,present",
                };
                self.connection.execute(&format!(
                    "INSERT OR IGNORE INTO {table} SELECT ?1,{columns} FROM {table} WHERE snapshot=?2"
                ), params![self.snapshot, parent])?;
            }
            self.connection.execute(
                "UPDATE snapshots SET parent=?2,
                 weight=(SELECT count(*) FROM nodes WHERE snapshot=?1)
                       +(SELECT count(*) FROM chains WHERE snapshot=?1)
                       +(SELECT count(*) FROM chain_heads WHERE snapshot=?1)
                       +(SELECT count(*) FROM members WHERE snapshot=?1) WHERE id=?1",
                params![self.snapshot, grandparent],
            )?;
        }
        self.activate(self.snapshot, self.next_chain)
    }

    fn node(&self, pos: u32) -> rusqlite::Result<Node> {
        self.connection
            .prepare_cached(
                "SELECT n.children,n.chain FROM lineage a CROSS JOIN nodes n
             WHERE n.snapshot=a.snapshot AND n.pos=?1 ORDER BY a.rank LIMIT 1",
            )?
            .query_row([pos], |row| {
                Ok(Node {
                    children: row.get(0)?,
                    chain: row.get(1)?,
                })
            })
    }

    fn chain(&self, chain: i64) -> rusqlite::Result<Chain> {
        self.connection
            .prepare_cached(
                "SELECT c.head,c.first,c.tail FROM lineage a CROSS JOIN chains c
             WHERE c.snapshot=a.snapshot AND c.chain=?1 ORDER BY a.rank LIMIT 1",
            )?
            .query_row([chain], |row| {
                Ok(Chain {
                    head: row.get(0)?,
                    first: row.get(1)?,
                    tail: row.get(2)?,
                })
            })
    }

    fn put_node(&self, pos: u32, node: Node) -> rusqlite::Result<()> {
        self.connection
            .prepare_cached(
                "INSERT INTO nodes VALUES(?1,?2,?3,?4) ON CONFLICT(snapshot,pos)
             DO UPDATE SET children=excluded.children,chain=excluded.chain",
            )?
            .execute(params![self.snapshot, pos, node.children, node.chain])?;
        Ok(())
    }

    fn put_chain(&self, id: i64, chain: Chain) -> rusqlite::Result<()> {
        if let Some(old) = self.chain(id).optional()?
            && old.head != chain.head
        {
            self.put_head(old.head, id, false)?;
        }
        self.put_head(chain.head, id, true)?;
        self.connection
            .prepare_cached(
                "INSERT INTO chains VALUES(?1,?2,?3,?4,?5) ON CONFLICT(snapshot,chain)
             DO UPDATE SET head=excluded.head,first=excluded.first,tail=excluded.tail",
            )?
            .execute(params![
                self.snapshot,
                id,
                chain.head,
                chain.first,
                chain.tail
            ])?;
        Ok(())
    }

    fn put_head(&self, head: u32, chain: i64, present: bool) -> rusqlite::Result<()> {
        self.connection
            .prepare_cached(
                "INSERT INTO chain_heads VALUES(?1,?2,?3,?4) ON CONFLICT(snapshot,head,chain)
             DO UPDATE SET present=excluded.present",
            )?
            .execute(params![self.snapshot, head, chain, present])?;
        Ok(())
    }

    fn put_member(&self, chain: i64, pos: u32, present: bool) -> rusqlite::Result<()> {
        self.connection
            .prepare_cached(
                "INSERT INTO members VALUES(?1,?2,?3,?4) ON CONFLICT(snapshot,chain,pos)
             DO UPDATE SET present=excluded.present",
            )?
            .execute(params![self.snapshot, chain, pos, present])?;
        Ok(())
    }

    fn members(&self, chain: i64) -> rusqlite::Result<Vec<u32>> {
        let mut statement = self.connection.prepare_cached(
            "SELECT m.pos,m.present FROM lineage a CROSS JOIN members m
             WHERE m.snapshot=a.snapshot AND m.chain=?1 ORDER BY m.pos,a.rank",
        )?;
        let mut rows = statement.query([chain])?;
        let mut members = Vec::new();
        let mut previous = None;
        while let Some(row) = rows.next()? {
            let pos: u32 = row.get(0)?;
            if previous != Some(pos) && row.get::<_, bool>(1)? {
                members.push(pos);
            }
            previous = Some(pos);
        }
        Ok(members)
    }

    fn outgoing_chain(&self, head: u32) -> rusqlite::Result<i64> {
        let mut statement = self.connection.prepare_cached(
            "SELECT h.chain,h.present FROM lineage a CROSS JOIN chain_heads h
             WHERE h.snapshot=a.snapshot AND h.head=?1 ORDER BY a.rank",
        )?;
        let mut seen = HashSet::new();
        let mut rows = statement.query([head])?;
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(0)?;
            if seen.insert(id) && row.get::<_, bool>(1)? {
                return Ok(id);
            }
        }
        Err(rusqlite::Error::QueryReturnedNoRows)
    }

    fn split_chain(&mut self, pos: u32, id: i64) -> rusqlite::Result<()> {
        let old = self.chain(id)?;
        let members = self.members(id)?;
        let pivot = members
            .binary_search(&pos)
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        let new_id = self.next_chain;
        self.next_chain += 1;
        let lower = &members[..pivot];
        let upper = &members[pivot + 1..];
        let lower_chain = Chain {
            head: pos,
            first: lower.last().copied().unwrap_or(old.tail),
            tail: old.tail,
        };
        let upper_chain = Chain {
            head: old.head,
            first: upper.last().copied().unwrap_or(pos),
            tail: pos,
        };
        let (moved, new_chain, kept_chain) = if lower.len() <= upper.len() {
            (lower, lower_chain, upper_chain)
        } else {
            (upper, upper_chain, lower_chain)
        };
        self.put_chain(id, kept_chain)?;
        self.put_chain(new_id, new_chain)?;
        self.put_member(id, pos, false)?;
        for &member in moved {
            let mut node = self.node(member)?;
            node.chain = Some(new_id);
            self.put_node(member, node)?;
            self.put_member(id, member, false)?;
            self.put_member(new_id, member, true)?;
        }
        Ok(())
    }

    fn extend(
        &mut self,
        key: &str,
        start: u32,
        index: &CompositeCommitIndex,
    ) -> rusqlite::Result<()> {
        if start > index.num_commits() {
            return Err(rusqlite::Error::InvalidQuery);
        }
        self.connection.execute_batch("BEGIN IMMEDIATE")?;
        let result = (|| {
            self.start_snapshot(key, Some(self.snapshot), index.num_commits())?;
            for pos in start..index.num_commits() {
                self.put_node(
                    pos,
                    Node {
                        children: 0,
                        chain: None,
                    },
                )?;
                for parent in index
                    .entry_by_pos(GlobalCommitPosition(pos))
                    .parent_positions()
                {
                    let mut node = self.node(parent.0)?;
                    let old_children = node.children;
                    node.children += 1;
                    if let Some(chain) = node.chain.take() {
                        // Ordinary -> branching: preserve the larger half's ID.
                        self.split_chain(parent.0, chain)?;
                    }
                    if old_children == 0 && index.entry_by_pos(parent).num_parents() == 1 {
                        // Former leaf -> ordinary. The chain is reused unchanged
                        // except for its endpoint and one additional member.
                        let id = self.outgoing_chain(parent.0)?;
                        let mut chain = self.chain(id)?;
                        chain.head = pos;
                        chain.first = parent.0;
                        self.put_chain(id, chain)?;
                        node.chain = Some(id);
                        self.put_member(id, parent.0, true)?;
                    } else {
                        let id = self.next_chain;
                        self.next_chain += 1;
                        self.put_chain(
                            id,
                            Chain {
                                head: pos,
                                first: parent.0,
                                tail: parent.0,
                            },
                        )?;
                    }
                    self.put_node(parent.0, node)?;
                }
            }
            self.finish_snapshot()?;
            self.connection.execute_batch("COMMIT")
        })();
        if result.is_err() {
            drop(self.connection.execute_batch("ROLLBACK"));
        }
        result
    }

    fn load_graph_metadata(&mut self) -> rusqlite::Result<()> {
        let commits: u32 = self.connection.query_row(
            "SELECT commits FROM snapshots WHERE id=?1",
            [self.snapshot],
            |row| row.get(0),
        )?;
        self.special = Arc::new(SpecialPositions::new(commits));
        let mut lineage = self
            .connection
            .prepare_cached("SELECT snapshot FROM lineage ORDER BY rank DESC")?;
        let levels = lineage
            .query_map([], |row| row.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let Some((&base, overlays)) = levels.split_first() else {
            return Err(rusqlite::Error::InvalidQuery);
        };

        // Read the base's partial index once, then replay sparse updates. Do
        // not perform a correlated nearest-version lookup for every base row.
        let mut special = self
            .connection
            .prepare_cached("SELECT pos FROM nodes WHERE snapshot=?1 AND chain IS NULL")?;
        for pos in special.query_map([base], |row| row.get::<_, u32>(0))? {
            Arc::make_mut(&mut self.special).set(pos?, true)?;
        }
        let mut nodes = self
            .connection
            .prepare_cached("SELECT pos,chain FROM nodes WHERE snapshot=?1")?;
        let mut changes = self
            .connection
            .prepare_cached("SELECT chain,first,tail FROM chains WHERE snapshot=?1")?;
        let mut overrides = HashMap::new();
        for &snapshot in overlays {
            for row in nodes.query_map([snapshot], |row| {
                Ok((row.get::<_, u32>(0)?, row.get::<_, Option<i64>>(1)?))
            })? {
                let (pos, chain) = row?;
                Arc::make_mut(&mut self.special).set(pos, chain.is_none())?;
            }
            for row in changes.query_map([snapshot], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, u32>(1)?,
                    row.get::<_, u32>(2)?,
                ))
            })? {
                let (chain, first, tail) = row?;
                overrides.insert(chain, (first, tail));
            }
        }

        // Only the first ordinary member of each compressed edge is prefetched.
        // Members in the middle of a chain are located on demand (e.g. selected
        // interior commits). Reserve once to avoid rehashing the whole base.
        let hop_count: u32 = self.connection.query_row(
            "SELECT count(*) FROM chains WHERE snapshot=?1 AND first!=tail",
            [base],
            |row| row.get(0),
        )?;
        self.hops.reserve(hop_count as usize + overrides.len());
        let mut hops = self.connection.prepare_cached(
            "SELECT chain,first,tail FROM chains WHERE snapshot=?1 AND first!=tail",
        )?;
        for row in hops.query_map([base], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, u32>(1)?,
                row.get::<_, u32>(2)?,
            ))
        })? {
            let (chain, first, tail) = row?;
            if overrides.contains_key(&chain) {
                continue;
            }
            if tail >= first || first >= commits {
                return Err(rusqlite::Error::InvalidQuery);
            }
            self.hops
                .insert(first, Some((chain, GlobalCommitPosition(tail))));
        }
        for (chain, (first, tail)) in overrides {
            if first == tail {
                continue;
            }
            if tail >= first || first >= commits {
                return Err(rusqlite::Error::InvalidQuery);
            }
            self.hops
                .insert(first, Some((chain, GlobalCommitPosition(tail))));
        }
        Ok(())
    }

    /// Returns the chain and its upstream nontrivial endpoint. No member scan.
    pub(super) fn hop(&mut self, pos: GlobalCommitPosition) -> Option<(i64, GlobalCommitPosition)> {
        if self.special.contains(&pos.0) {
            return None;
        }
        if let Some(hop) = self.hops.get(&pos.0) {
            return *hop;
        }
        let result = (|| {
            let Some(id) = self.node(pos.0)?.chain else {
                return Ok(None);
            };
            let chain = self.chain(id)?;
            if chain.tail >= pos.0 || chain.head <= pos.0 {
                return Err(rusqlite::Error::InvalidQuery);
            }
            Ok(Some((id, GlobalCommitPosition(chain.tail))))
        })();
        let hop = result.unwrap_or(None);
        self.hops.insert(pos.0, hop);
        hop
    }
}
