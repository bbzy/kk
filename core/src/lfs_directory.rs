// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Mutable directory identities for a single working-copy cache root.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::io;
use std::sync::Arc;

use rusqlite::OptionalExtension as _;
use rusqlite::params;

use crate::lfs_cache::Batch;
use crate::lfs_cache::LfsCache;

/// Identity of a directory, independent of its current Git content hash.
pub type DirectoryId = [u8; 16];

/// A directory's own and immediate-child contributions.
#[derive(Clone, Debug, Default)]
pub struct Directory {
    /// Current Git tree identity.
    pub git_oid: Vec<u8>,
    pointers: i64,
    candidates: i64,
    pointer_children: i64,
    candidate_children: i64,
}

impl Directory {
    /// Whether pointer content exists in this subtree, using the existing semantics.
    pub fn has_lfs(&self) -> bool {
        self.pointers > 0 || self.pointer_children > 0
    }
    /// Whether this subtree has pointer or empty-file candidates.
    pub fn has_candidates(&self) -> bool {
        self.candidates > 0 || self.candidate_children > 0
    }
}

/// One immediate entry's contribution; ordinary nonempty files have no record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Entry {
    /// A stable subdirectory reference and the last propagated child flags.
    Directory(DirectoryId, bool, bool),
    /// Pointer-presence contribution and optional regular-file candidate bytes.
    File(bool, Option<Vec<u8>>),
}

#[derive(Clone, Debug)]
pub(crate) enum Mutation {
    Node(DirectoryId, Directory),
    Entry(DirectoryId, String, Option<Entry>),
    Root {
        scope: Vec<u8>,
        expected: Option<Vec<u8>>,
        id: DirectoryId,
        oid: Vec<u8>,
    },
    Prune(DirectoryId),
}

/// Changes to one working-copy graph. Git computation happens outside SQL transactions.
pub struct DirectoryIndex {
    cache: Arc<LfsCache>,
    scope: Vec<u8>,
    /// Stable root identity.
    pub root: DirectoryId,
    expected: Option<Vec<u8>>,
    nodes: HashMap<DirectoryId, Directory>,
    entries: BTreeMap<(DirectoryId, String), Option<Entry>>,
    dirty: HashSet<DirectoryId>,
    fresh: HashSet<DirectoryId>,
    detached: HashSet<DirectoryId>,
    prune: HashSet<DirectoryId>,
}

impl DirectoryIndex {
    /// Loads a matching root, or allocates a fresh graph for rebuilding.
    pub fn load(cache: Arc<LfsCache>, scope: Vec<u8>, oid: &[u8]) -> io::Result<(Self, bool)> {
        let previous = cache.with_connection(|connection| {
            query_row(
                connection,
                "SELECT node,git_oid FROM directory_roots WHERE scope=?1",
                [&scope],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
            )
            .optional()
        })?;
        let valid = previous
            .as_ref()
            .is_some_and(|(id, old)| id.len() == 16 && old == oid);
        let root = if valid {
            previous.as_ref().unwrap().0.as_slice().try_into().unwrap()
        } else {
            rand::random()
        };
        let mut index = Self {
            cache,
            scope,
            root,
            expected: previous.map(|(_, oid)| oid),
            nodes: HashMap::new(),
            entries: BTreeMap::new(),
            dirty: HashSet::new(),
            fresh: HashSet::new(),
            detached: HashSet::new(),
            prune: HashSet::new(),
        };
        if !valid {
            index.nodes.insert(
                root,
                Directory {
                    git_oid: oid.to_vec(),
                    ..Directory::default()
                },
            );
            index.dirty.insert(root);
            index.fresh.insert(root);
        }
        Ok((index, valid))
    }

    /// Creates a directory identity without publishing it.
    pub fn create(&mut self, oid: &[u8]) -> DirectoryId {
        let id = rand::random();
        self.nodes.insert(
            id,
            Directory {
                git_oid: oid.to_vec(),
                ..Directory::default()
            },
        );
        self.dirty.insert(id);
        self.fresh.insert(id);
        id
    }

    /// Reads a directory record, retaining only touched nodes in memory.
    pub fn directory(&mut self, id: DirectoryId) -> io::Result<Directory> {
        if let Some(node) = self.nodes.get(&id) {
            return Ok(node.clone());
        }
        let node = self.cache.with_connection(|connection| query_row(connection,
            "SELECT git_oid,pointers,candidates,pointer_children,candidate_children FROM directory_nodes WHERE id=?1", [&id[..]],
            |row| Ok(Directory {git_oid:row.get(0)?,pointers:row.get(1)?,candidates:row.get(2)?,pointer_children:row.get(3)?,candidate_children:row.get(4)?})))?;
        self.nodes.insert(id, node.clone());
        Ok(node)
    }

    /// Reads one immediate name without scanning a directory.
    pub fn entry(&self, id: DirectoryId, name: &str) -> io::Result<Option<Entry>> {
        if let Some(entry) = self.entries.get(&(id, name.to_owned())) {
            return Ok(entry.clone());
        }
        if self.fresh.contains(&id) {
            return Ok(None);
        }
        self.cache.with_connection(|connection| {
            query_row(
                connection,
                "SELECT child,has_lfs,bytes,has_candidates,checksum FROM directory_entries WHERE parent=?1 AND name=?2",
                params![&id[..], name],
                decode_entry,
            )
            .optional()
        })
    }

    fn committed_entries(
        &self,
        id: DirectoryId,
        names: &[String],
    ) -> io::Result<Option<BTreeMap<String, Entry>>> {
        let Some(expected) = &self.expected else {
            return Ok(None);
        };
        let keys = vec!["?"; names.len()].join(",");
        let sql = format!(
            "SELECT e.child,e.has_lfs,e.bytes,e.has_candidates,e.checksum,e.name
             FROM directory_roots r LEFT JOIN directory_entries e
             ON e.parent=?4 AND e.name IN ({keys})
             WHERE r.scope=?1 AND r.node=?2 AND r.git_oid=?3"
        );
        self.cache.with_connection(|connection| {
            let scope: [&dyn rusqlite::ToSql; 4] = [&self.scope, &self.root, expected, &id];
            let parameters = scope
                .into_iter()
                .chain(names.iter().map(|name| name as &dyn rusqlite::ToSql));
            let mut statement = connection.prepare_cached(&sql)?;
            let mut rows = statement.query(rusqlite::params_from_iter(parameters))?;
            let mut committed = None;
            while let Some(row) = rows.next()? {
                // The LEFT JOIN distinguishes a matching root with no entries from a stale root.
                let entries = committed.get_or_insert_with(BTreeMap::new);
                if let Some(name) = row.get::<_, Option<String>>(5)? {
                    entries.insert(name, decode_entry(row)?);
                }
            }
            Ok(committed)
        })
    }

    /// Returns only indexed entries, for the full-rebuild fallback.
    pub fn names(&self, id: DirectoryId) -> io::Result<Vec<String>> {
        self.names_matching(id, false)
    }

    fn names_matching(&self, id: DirectoryId, candidates_only: bool) -> io::Result<Vec<String>> {
        let mut names = if self.fresh.contains(&id) {
            Vec::new()
        } else {
            self.cache.with_connection(|connection| {
                let mut statement = connection.prepare(if candidates_only {
                    "SELECT name FROM directory_entries WHERE parent=?1 AND has_candidates=1"
                } else {
                    "SELECT name FROM directory_entries WHERE parent=?1"
                })?;
                statement
                    .query_map(params![&id[..]], |row| row.get(0))?
                    .collect::<Result<Vec<String>, _>>()
            })?
        };
        names.extend(
            self.entries
                .range((id, String::new())..)
                .take_while(|((parent, _), _)| *parent == id)
                .map(|((_, name), _)| name.clone()),
        );
        names.sort_unstable();
        names.dedup();
        Ok(names)
    }

    /// Applies one name's final contribution; equal entries cause no candidate CRUD.
    pub fn set(&mut self, id: DirectoryId, name: &str, value: Option<Entry>) -> io::Result<()> {
        let old = self.entry(id, name)?;
        self.set_with_old(id, name, value, old)
    }

    /// Updates changed names in order, reusing one bounded read of persisted entries.
    ///
    /// The callback computes each value without publishing changes to this scope.
    pub fn update_entries(
        &mut self,
        id: DirectoryId,
        names: &[String],
        mut new_entry: impl FnMut(&str) -> io::Result<Option<Entry>>,
    ) -> io::Result<()> {
        for names in names.chunks(64) {
            let committed = if names.len() >= 16 && !self.fresh.contains(&id) {
                // Point reads report a failed read or decode at the original name.
                self.committed_entries(id, names).ok().flatten()
            } else {
                None
            };
            for name in names {
                let value = new_entry(name)?;
                if let Some(committed) = &committed {
                    let old = self
                        .entries
                        .get(&(id, name.clone()))
                        .cloned()
                        .unwrap_or_else(|| committed.get(name).cloned());
                    self.set_with_old(id, name, value, old)?;
                } else {
                    self.set(id, name, value)?;
                }
            }
        }
        Ok(())
    }

    fn set_with_old(
        &mut self,
        id: DirectoryId,
        name: &str,
        value: Option<Entry>,
        old: Option<Entry>,
    ) -> io::Result<()> {
        let value = value.filter(|value| !matches!(value, Entry::File(false, None)));
        if old == value {
            return Ok(());
        }
        if let Some(Entry::Directory(child, _, _)) = &old
            && !matches!(&value,Some(Entry::Directory(next,_,_)) if next==child)
        {
            self.detached.insert(*child);
        }
        let mut node = self.directory(id)?;
        for (entry, add) in [(old.as_ref(), false), (value.as_ref(), true)] {
            let Some(entry) = entry else {
                continue;
            };
            let (pointers, candidates) = match entry {
                Entry::Directory(_, p, c) => (
                    &mut node.pointer_children,
                    (&mut node.candidate_children, *p, *c),
                ),
                Entry::File(p, bytes) => (
                    &mut node.pointers,
                    (&mut node.candidates, *p, bytes.is_some()),
                ),
            };
            let (candidate_count, p, c) = candidates;
            if add {
                *pointers += i64::from(p);
                *candidate_count += i64::from(c);
            } else {
                *pointers = pointers
                    .checked_sub(i64::from(p))
                    .filter(|value| *value >= 0)
                    .ok_or_else(|| io::Error::other("invalid LFS pointer count"))?;
                *candidate_count = candidate_count
                    .checked_sub(i64::from(c))
                    .filter(|value| *value >= 0)
                    .ok_or_else(|| io::Error::other("invalid LFS candidate count"))?;
            }
        }
        self.nodes.insert(id, node);
        self.dirty.insert(id);
        self.entries.insert((id, name.to_owned()), value);
        Ok(())
    }

    /// Rebinds content without changing directory identity.
    pub fn set_oid(&mut self, id: DirectoryId, oid: &[u8]) -> io::Result<()> {
        let mut node = self.directory(id)?;
        if node.git_oid != oid {
            node.git_oid = oid.to_vec();
            self.nodes.insert(id, node);
            self.dirty.insert(id);
        }
        Ok(())
    }

    /// Stages graph changes alongside other LFS metadata.
    pub fn append(&mut self, batch: &mut Batch) -> io::Result<()> {
        self.resolve_moves()?;
        for id in &self.dirty {
            batch
                .graph
                .push(Mutation::Node(*id, self.nodes[id].clone()));
        }
        for ((id, name), value) in &self.entries {
            batch
                .graph
                .push(Mutation::Entry(*id, name.clone(), value.clone()));
        }
        for id in &self.prune {
            batch.graph.push(Mutation::Prune(*id));
        }
        let oid = self.directory(self.root)?.git_oid;
        if !self.dirty.is_empty() || !self.entries.is_empty() {
            batch.graph.push(Mutation::Root {
                scope: self.scope.clone(),
                expected: self.expected.clone(),
                id: self.root,
                oid,
            });
        }
        Ok(())
    }

    /// Marks the graph durable only after the containing transaction commits.
    pub fn published(&mut self) -> io::Result<()> {
        self.expected = Some(self.directory(self.root)?.git_oid);
        self.dirty.clear();
        self.fresh.clear();
        self.entries.clear();
        self.detached.clear();
        self.prune.clear();
        Ok(())
    }

    fn resolve_moves(&mut self) -> io::Result<()> {
        let mut removed: HashMap<Vec<u8>, Vec<DirectoryId>> = HashMap::new();
        let attached: HashSet<_> = self
            .entries
            .values()
            .filter_map(|value| match value {
                Some(Entry::Directory(child, _, _)) => Some(*child),
                _ => None,
            })
            .collect();
        for id in self.detached.clone() {
            if attached.contains(&id) {
                continue;
            }
            removed
                .entry(self.directory(id)?.git_oid)
                .or_default()
                .push(id);
        }
        let additions: Vec<_> = self
            .entries
            .iter()
            .filter_map(|((parent, name), value)| match value {
                Some(Entry::Directory(child, p, c)) => {
                    Some((*parent, name.clone(), *child, *p, *c))
                }
                _ => None,
            })
            .collect();
        let mut targets: HashMap<Vec<u8>, Vec<_>> = HashMap::new();
        for entry in additions {
            targets
                .entry(self.directory(entry.2)?.git_oid)
                .or_default()
                .push(entry);
        }
        // A removed ancestor can contain the source of a cross-parent move.
        // Resolve it through indexed OIDs and parent edges, without scanning siblings.
        if !self.detached.is_empty() {
            for oid in targets.keys() {
                let sources = self.cache.with_connection(|connection| {
                    let mut statement = connection
                        .prepare_cached("SELECT id FROM directory_nodes WHERE git_oid=?1")?;
                    statement
                        .query_map([oid], |row| row.get::<_, Vec<u8>>(0))?
                        .collect::<Result<Vec<_>, _>>()
                })?;
                for source in sources {
                    let source: DirectoryId = source
                        .try_into()
                        .map_err(|_| io::Error::other("invalid directory identity"))?;
                    if removed
                        .get(oid)
                        .is_some_and(|sources| sources.contains(&source))
                    {
                        continue;
                    }
                    let mut cursor = source;
                    let mut visited = HashSet::new();
                    while visited.insert(cursor) {
                        if self.detached.contains(&cursor) {
                            if self.directory(source)?.git_oid == *oid {
                                removed.entry(oid.clone()).or_default().push(source);
                            }
                            break;
                        }
                        let parent = self.cache.with_connection(|connection| {
                            query_row(
                                connection,
                                "SELECT parent FROM directory_entries WHERE child=?1",
                                [&cursor[..]],
                                |row| row.get::<_, Vec<u8>>(0),
                            )
                            .optional()
                        })?;
                        let Some(parent) = parent else {
                            break;
                        };
                        cursor = parent
                            .try_into()
                            .map_err(|_| io::Error::other("invalid parent identity"))?;
                    }
                }
            }
        }
        for (oid, old) in removed {
            let Some(new) = targets.get(&oid) else {
                continue;
            };
            if old.len() != 1 || new.len() != 1 {
                continue;
            }
            let (parent, name, child, p, c) = &new[0];
            if *child == old[0] {
                continue;
            }
            self.entries.insert(
                (*parent, name.clone()),
                Some(Entry::Directory(old[0], *p, *c)),
            );
            self.prune.insert(*child);
        }
        Ok(())
    }

    /// Enumerates staged and persisted candidates without touching ordinary files.
    pub fn candidates(&mut self) -> io::Result<BTreeMap<String, Vec<u8>>> {
        let root = self.directory(self.root)?;
        if !root.has_candidates() {
            return Ok(BTreeMap::new());
        }
        if self.dirty.is_empty() && self.entries.is_empty() {
            if let Some(result) = candidates(&self.cache, &root.git_oid)? {
                return Ok(result);
            }
            return Err(io::Error::other("missing published LFS directory"));
        }
        let mut result = BTreeMap::new();
        let mut pending = vec![(String::new(), self.root)];
        while let Some((prefix, id)) = pending.pop() {
            let node = self.directory(id)?;
            let mut entries = if self.fresh.contains(&id) {
                BTreeMap::new()
            } else {
                self.cache.with_connection(|connection| {
                let mut statement = connection.prepare_cached(
                    "SELECT name,child,has_lfs,bytes,has_candidates,checksum FROM directory_entries WHERE parent=?1 AND has_candidates=1",
                )?;
                statement.query_map([&id[..]], |row| {
                    let child: Option<Vec<u8>> = row.get(1)?;
                    let entry = if let Some(child) = child {
                        let id: DirectoryId = child.try_into().map_err(|_| rusqlite::Error::InvalidQuery)?;
                        Entry::Directory(id, row.get(2)?, row.get(4)?)
                    } else {
                        let bytes: Vec<u8> = row.get(3)?;
                        let checksum: Vec<u8> = row.get(5)?;
                        if crate::lfs_cache::Record::new(bytes.clone()).checksum != checksum {
                            return Err(rusqlite::Error::InvalidQuery);
                        }
                        Entry::File(row.get(2)?, Some(bytes))
                    };
                    Ok((row.get::<_, String>(0)?, entry))
                })?.collect::<Result<BTreeMap<_, _>, _>>()
            })?
            };
            for ((_, name), entry) in self
                .entries
                .range((id, String::new())..)
                .take_while(|((parent, _), _)| *parent == id)
            {
                match entry {
                    Some(entry) => {
                        entries.insert(name.clone(), entry.clone());
                    }
                    None => {
                        entries.remove(name);
                    }
                }
            }
            let mut files = 0;
            let mut children = 0;
            for (name, entry) in entries {
                let path = if prefix.is_empty() {
                    name
                } else {
                    format!("{prefix}/{name}")
                };
                match entry {
                    Entry::Directory(child, _, true) => {
                        children += 1;
                        pending.push((path, child));
                    }
                    Entry::File(_, Some(bytes)) => {
                        files += 1;
                        result.insert(path, bytes);
                    }
                    _ => {}
                }
            }
            if files != node.candidates || children != node.candidate_children {
                return Err(io::Error::other("incomplete LFS candidate directory"));
            }
        }
        Ok(result)
    }
}

// Tree updates reuse the same statements for every affected directory.
fn query_row<T>(
    connection: &rusqlite::Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
    decode: impl FnOnce(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    connection
        .prepare_cached(sql)?
        .query_row(parameters, decode)
}

fn decode_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<Entry> {
    if let Some(child) = row.get::<_, Option<Vec<u8>>>(0)? {
        let id = child
            .try_into()
            .map_err(|_| rusqlite::Error::InvalidQuery)?;
        Ok(Entry::Directory(id, row.get(1)?, row.get(3)?))
    } else {
        let bytes: Option<Vec<u8>> = row.get(2)?;
        if let Some(bytes) = &bytes {
            let checksum: Option<Vec<u8>> = row.get(4)?;
            if checksum.as_deref()
                != Some(
                    crate::lfs_cache::Record::new(bytes.clone())
                        .checksum
                        .as_slice(),
                )
            {
                return Err(rusqlite::Error::InvalidQuery);
            }
        }
        Ok(Entry::File(row.get(1)?, bytes))
    }
}

fn execute_cached(
    connection: &rusqlite::Connection,
    sql: &str,
    parameters: impl rusqlite::Params,
) -> rusqlite::Result<usize> {
    connection.prepare_cached(sql)?.execute(parameters)
}

pub(crate) fn schema(connection: &rusqlite::Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS directory_nodes(id BLOB PRIMARY KEY,git_oid BLOB NOT NULL,
           pointers INTEGER NOT NULL,candidates INTEGER NOT NULL,pointer_children INTEGER NOT NULL,candidate_children INTEGER NOT NULL) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS directory_entries(parent BLOB NOT NULL,name TEXT NOT NULL,child BLOB,
           has_lfs INTEGER NOT NULL,bytes BLOB,has_candidates INTEGER NOT NULL,checksum BLOB,PRIMARY KEY(parent,name)) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS directory_candidates ON directory_entries(parent,has_candidates,name);
         CREATE TABLE IF NOT EXISTS directory_roots(scope BLOB PRIMARY KEY,node BLOB NOT NULL,git_oid BLOB NOT NULL) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS directory_root_oid ON directory_roots(git_oid);
         CREATE INDEX IF NOT EXISTS directory_node_oid ON directory_nodes(git_oid);
         CREATE INDEX IF NOT EXISTS directory_entry_child ON directory_entries(child);
         CREATE INDEX IF NOT EXISTS directory_root_node ON directory_roots(node);
         CREATE TABLE IF NOT EXISTS directory_presence(git_oid BLOB PRIMARY KEY,has_lfs INTEGER NOT NULL,has_candidates INTEGER NOT NULL) WITHOUT ROWID;"
    )
}

fn removal_names<'a>(
    parent: &DirectoryId,
    name: &'a str,
    changes: &mut std::iter::Peekable<std::slice::Iter<'a, Mutation>>,
    names: &mut Vec<&'a str>,
) {
    names.clear();
    names.push(name);
    while names.len() < 64
        && let Some(Mutation::Entry(next_parent, name, None)) = changes.peek()
        && next_parent == parent
    {
        names.push(name.as_str());
        changes.next();
    }
}

fn removal_parameters<'a>(
    parent: &'a DirectoryId,
    names: &'a [&str],
) -> impl rusqlite::Params + 'a {
    let parameters = std::iter::once(parent as &dyn rusqlite::ToSql)
        .chain(names.iter().map(|name| name as &dyn rusqlite::ToSql));
    rusqlite::params_from_iter(parameters)
}

pub(crate) fn publish(
    transaction: &rusqlite::Transaction<'_>,
    changes: &[Mutation],
) -> rusqlite::Result<()> {
    for change in changes {
        if let Mutation::Root {
            scope, expected, ..
        } = change
        {
            let current = query_row(
                transaction,
                "SELECT git_oid FROM directory_roots WHERE scope=?1",
                [scope],
                |row| row.get::<_, Vec<u8>>(0),
            )
            .optional()?;
            if current != *expected {
                return Err(rusqlite::Error::ExecuteReturnedResults);
            }
        }
    }
    let mut garbage = Vec::<Vec<u8>>::new();
    let mut names = Vec::new();
    let mut removal_queries = BTreeMap::new();
    let mut preflight = changes.iter().peekable();
    while let Some(change) = preflight.next() {
        match change {
            Mutation::Prune(id) => garbage.push(id.to_vec()),
            Mutation::Root { scope, id, .. } => {
                if let Some(old) = query_row(
                    transaction,
                    "SELECT node FROM directory_roots WHERE scope=?1",
                    [scope],
                    |row| row.get::<_, Vec<u8>>(0),
                )
                .optional()?
                {
                    if old != id.as_slice() {
                        garbage.push(old);
                    }
                }
            }
            Mutation::Entry(parent, name, Some(value)) => {
                let old = query_row(
                    transaction,
                    "SELECT child FROM directory_entries WHERE parent=?1 AND name=?2",
                    params![&parent[..], name],
                    |row| row.get::<_, Option<Vec<u8>>>(0),
                )
                .optional()?
                .flatten();
                let new = match value {
                    Entry::Directory(child, _, _) => Some(&child[..]),
                    _ => None,
                };
                if let Some(old) = old {
                    if Some(old.as_slice()) != new {
                        garbage.push(old);
                    }
                }
            }
            Mutation::Entry(parent, name, None) => {
                // Every append observes the original graph, including repeated keys.
                removal_names(parent, name, &mut preflight, &mut names);
                let (select, _) = removal_queries.entry(names.len()).or_insert_with(|| {
                    let keys = vec!["?"; names.len()].join(",");
                    let predicate = format!("parent=? AND name IN ({keys})");
                    (
                        format!("SELECT child FROM directory_entries WHERE {predicate} AND child IS NOT NULL ORDER BY name"),
                        format!("DELETE FROM directory_entries WHERE {predicate}"),
                    )
                });
                let mut statement = transaction.prepare_cached(select)?;
                for child in statement.query_map(removal_parameters(parent, &names), |row| {
                    row.get::<_, Vec<u8>>(0)
                })? {
                    garbage.push(child?);
                }
            }
            _ => {}
        }
    }
    let mut changes = changes.iter().peekable();
    while let Some(change) = changes.next() {
        match change {
            Mutation::Node(id, node) => {
                execute_cached(
                    transaction,
                    "INSERT INTO directory_nodes VALUES(?1,?2,?3,?4,?5,?6) ON CONFLICT(id) DO UPDATE SET git_oid=excluded.git_oid,pointers=excluded.pointers,candidates=excluded.candidates,pointer_children=excluded.pointer_children,candidate_children=excluded.candidate_children",
                    params![
                        &id[..],
                        node.git_oid,
                        node.pointers,
                        node.candidates,
                        node.pointer_children,
                        node.candidate_children
                    ],
                )?;
                execute_cached(
                    transaction,
                    "INSERT INTO directory_presence VALUES(?1,?2,?3) ON CONFLICT(git_oid) DO UPDATE SET has_lfs=excluded.has_lfs,has_candidates=excluded.has_candidates",
                    params![node.git_oid, node.has_lfs(), node.has_candidates()],
                )?;
            }
            Mutation::Entry(id, name, None) => {
                removal_names(id, name, &mut changes, &mut names);
                let (_, delete) = &removal_queries[&names.len()];
                execute_cached(transaction, delete, removal_parameters(id, &names))?;
            }
            Mutation::Entry(id, name, Some(entry)) => {
                let (child, pointer, bytes, candidates) = match entry {
                    Entry::Directory(child, p, c) => (Some(&child[..]), *p, None, *c),
                    Entry::File(p, bytes) => (None, *p, bytes.as_deref(), bytes.is_some()),
                };
                execute_cached(
                    transaction,
                    "INSERT INTO directory_entries VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(parent,name) DO UPDATE SET child=excluded.child,has_lfs=excluded.has_lfs,bytes=excluded.bytes,has_candidates=excluded.has_candidates,checksum=excluded.checksum",
                    params![
                        &id[..],
                        name,
                        child,
                        pointer,
                        bytes,
                        candidates,
                        bytes.map(|bytes| crate::lfs_cache::Record::new(bytes.to_vec()).checksum)
                    ],
                )?;
            }
            Mutation::Root { scope, id, oid, .. } => {
                execute_cached(
                    transaction,
                    "INSERT INTO directory_roots VALUES(?1,?2,?3) ON CONFLICT(scope) DO UPDATE SET node=excluded.node,git_oid=excluded.git_oid",
                    params![scope, &id[..], oid],
                )?;
            }
            Mutation::Prune(_) => {}
        }
    }
    while let Some(id) = garbage.pop() {
        let referenced: bool = query_row(
            transaction,
            "SELECT EXISTS(SELECT 1 FROM directory_entries WHERE child=?1) OR EXISTS(SELECT 1 FROM directory_roots WHERE node=?1)",
            [&id],
            |row| row.get(0),
        )?;
        if referenced {
            continue;
        }
        {
            let mut statement = transaction.prepare(
                "SELECT child FROM directory_entries WHERE parent=?1 AND child IS NOT NULL",
            )?;
            garbage.extend(
                statement
                    .query_map([&id], |row| row.get::<_, Vec<u8>>(0))?
                    .collect::<Result<Vec<_>, _>>()?,
            );
        }
        execute_cached(
            transaction,
            "DELETE FROM directory_entries WHERE parent=?1",
            [&id],
        )?;
        execute_cached(
            transaction,
            "DELETE FROM directory_nodes WHERE id=?1",
            [&id],
        )?;
    }
    Ok(())
}

// Keep paths on the outside of the final join. Otherwise SQLite can start
// with every file (child IS NULL) in every module sharing the database.
const CANDIDATE_PATHS: &str = "WITH RECURSIVE paths(id,path) AS (SELECT ?1,'' UNION ALL
      SELECT e.child,CASE WHEN p.path='' THEN e.name ELSE p.path||'/'||e.name END
      FROM paths p JOIN directory_entries e ON e.parent=p.id WHERE e.child IS NOT NULL AND e.has_candidates=1)
    SELECT CASE WHEN p.path='' THEN e.name ELSE p.path||'/'||e.name END,e.bytes,e.checksum
    FROM paths p CROSS JOIN directory_entries e
    WHERE e.parent=p.id AND e.child IS NULL AND e.bytes IS NOT NULL";

/// Enumerates a matching published root in one SQLite read snapshot.
pub fn candidates(
    cache: &LfsCache,
    oid: &[u8],
) -> io::Result<Option<std::collections::BTreeMap<String, Vec<u8>>>> {
    cache.with_connection(|connection| {
        let transaction=connection.transaction()?;
        let connection=&transaction;
        let root=query_row(connection, "SELECT id FROM directory_nodes WHERE git_oid=?1 LIMIT 1",[oid],|row|row.get::<_,Vec<u8>>(0)).optional()?;
        let Some(root)=root else{return Ok(None);};
        let invalid:bool=query_row(connection,
            "WITH RECURSIVE nodes(id) AS (SELECT ?1 UNION ALL SELECT e.child FROM nodes n JOIN directory_entries e ON e.parent=n.id WHERE e.child IS NOT NULL AND e.has_candidates=1)
             SELECT EXISTS(SELECT 1 FROM nodes n LEFT JOIN directory_nodes d ON d.id=n.id WHERE d.id IS NULL
               OR d.candidates!=(SELECT COUNT(*) FROM directory_entries e WHERE e.parent=n.id AND e.has_candidates=1 AND e.child IS NULL)
               OR d.candidate_children!=(SELECT COUNT(*) FROM directory_entries e WHERE e.parent=n.id AND e.has_candidates=1 AND e.child IS NOT NULL))",
            [&root],|row|row.get(0))?;
        if invalid {return Err(rusqlite::Error::InvalidQuery);}
        let mut statement = connection.prepare(CANDIDATE_PATHS)?;
        let rows=statement.query_map([root],|row|{
            let bytes:Vec<u8>=row.get(1)?;
            let checksum:Vec<u8>=row.get(2)?;
            if crate::lfs_cache::Record::new(bytes.clone()).checksum!=checksum {return Err(rusqlite::Error::InvalidQuery);}
            Ok((row.get::<_,String>(0)?,bytes))
        })?;
        Ok(Some(rows.collect::<Result<_,_>>()?))
    })
}

/// Immutable subtree presence facts, separate from mutable directory identities.
pub fn presence(cache: &LfsCache, oid: &[u8]) -> Option<(bool, bool)> {
    cache
        .with_immutable_reader(|connection| {
            query_row(
                connection,
                "SELECT has_lfs,has_candidates FROM directory_presence WHERE git_oid=?1",
                [oid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
        })
        .ok()
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commit(index: &mut DirectoryIndex, cache: &LfsCache) -> io::Result<()> {
        let mut batch = Batch::default();
        index.append(&mut batch)?;
        cache.publish(batch)?;
        index.published()
    }

    #[test]
    fn candidate_lookup_does_not_scan_unrelated_roots() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = Arc::new(LfsCache::new(temp.path().to_owned()));
        let (mut index, _) = DirectoryIndex::load(cache.clone(), b"a".to_vec(), b"first")?;
        let root = index.root;
        index.set(root, "file", Some(Entry::File(true, Some(vec![1]))))?;
        commit(&mut index, &cache)?;

        let steps = || {
            cache.with_connection(|connection| {
                let mut query = connection.prepare(CANDIDATE_PATHS)?;
                let mut rows = query.query([&root[..]])?;
                assert_eq!(rows.next()?.unwrap().get::<_, String>(0)?, "file");
                assert!(rows.next()?.is_none());
                drop(rows);
                Ok(query.get_status(rusqlite::StatementStatus::VmStep))
            })
        };
        let before = steps()?;
        let (mut other, _) = DirectoryIndex::load(cache.clone(), b"b".to_vec(), b"second")?;
        for i in 0..1024 {
            other.set(
                other.root,
                &format!("other{i}"),
                Some(Entry::File(true, Some(vec![2]))),
            )?;
        }
        commit(&mut other, &cache)?;
        let after = steps()?;
        assert!(after <= before * 2, "SQLite steps: {before} -> {after}");
        Ok(())
    }

    #[test]
    fn pointer_changes_keep_child_identity_and_parent_edge() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = Arc::new(LfsCache::new(temp.path().to_owned()));
        let (mut index, _) =
            DirectoryIndex::load(cache.clone(), b"workspace".to_vec(), b"root-old")?;
        let root = index.root;
        let child = index.create(b"child-old");
        index.set(
            child,
            "file",
            Some(Entry::File(true, Some(b"pointer1".to_vec()))),
        )?;
        index.set(root, "dir", Some(Entry::Directory(child, true, true)))?;
        commit(&mut index, &cache)?;
        let (mut index, valid) =
            DirectoryIndex::load(cache.clone(), b"workspace".to_vec(), b"root-old")?;
        assert!(valid);
        assert_eq!(index.root, root);
        index.set(
            child,
            "file",
            Some(Entry::File(true, Some(b"pointer2".to_vec()))),
        )?;
        index.set_oid(child, b"child-new")?;
        index.set(root, "dir", Some(Entry::Directory(child, true, true)))?;
        index.set_oid(root, b"root-new")?;
        assert!(!index.entries.contains_key(&(root, "dir".to_owned())));
        commit(&mut index, &cache)?;
        assert_eq!(
            candidates(&cache, b"root-new")?.unwrap()["dir/file"],
            b"pointer2"
        );
        assert!(candidates(&cache, b"root-old")?.is_none());
        Ok(())
    }

    #[test]
    fn empty_candidates_and_last_pointer_removal_have_separate_counts() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = Arc::new(LfsCache::new(temp.path().to_owned()));
        let (mut index, _) = DirectoryIndex::load(cache.clone(), b"workspace".to_vec(), b"root")?;
        let root = index.root;
        let child = index.create(b"child");
        index.set(child, "empty", Some(Entry::File(false, Some(Vec::new()))))?;
        index.set(
            child,
            "pointer",
            Some(Entry::File(true, Some(b"pointer".to_vec()))),
        )?;
        index.set(root, "dir", Some(Entry::Directory(child, true, true)))?;
        commit(&mut index, &cache)?;
        index.set(child, "pointer", None)?;
        let node = index.directory(child)?;
        assert!(!node.has_lfs());
        assert!(node.has_candidates());
        index.set(
            root,
            "dir",
            Some(Entry::Directory(
                child,
                node.has_lfs(),
                node.has_candidates(),
            )),
        )?;
        assert!(!index.directory(root)?.has_lfs());
        assert!(index.directory(root)?.has_candidates());
        commit(&mut index, &cache)?;
        assert_eq!(
            candidates(&cache, b"root")?
                .unwrap()
                .into_keys()
                .collect::<Vec<_>>(),
            ["dir/empty"]
        );
        Ok(())
    }

    #[test]
    fn missing_candidate_is_an_error_for_published_and_staged_graphs() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = Arc::new(LfsCache::new(temp.path().to_owned()));
        let (mut index, _) = DirectoryIndex::load(cache.clone(), b"workspace".to_vec(), b"root")?;
        let root = index.root;
        index.set(
            root,
            "file",
            Some(Entry::File(true, Some(b"pointer".to_vec()))),
        )?;
        commit(&mut index, &cache)?;
        cache.with_connection(|connection| {
            connection.execute("DELETE FROM directory_entries WHERE parent=?1", [&root[..]])
        })?;
        assert!(index.candidates().is_err());
        index.set_oid(root, b"changed")?;
        assert!(index.candidates().is_err());
        Ok(())
    }

    #[test]
    fn prefetch_uses_staged_entries_and_preserves_point_read_errors() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = Arc::new(LfsCache::new(temp.path().to_owned()));
        let (mut index, _) = DirectoryIndex::load(cache.clone(), b"workspace".to_vec(), b"old")?;
        let root = index.root;
        let payload = b"pointer";
        let names: Vec<_> = (0..70).map(|number| format!("file-{number:02}")).collect();
        for name in &names {
            index.set(root, name, Some(Entry::File(true, Some(payload.to_vec()))))?;
        }
        commit(&mut index, &cache)?;
        index.set(root, &names[0], None)?;

        let replace_bytes = |bytes: &[u8]| {
            cache.with_connection(|connection| {
                connection.execute(
                    "UPDATE directory_entries SET bytes=?1 WHERE parent=?2 AND name=?3",
                    params![bytes, root, names[63]],
                )
            })
        };
        replace_bytes(b"wrong")?;
        let mut visited = 0;
        assert!(
            index
                .update_entries(root, &names, |name| {
                    assert_eq!(name, names[visited]);
                    visited += 1;
                    Ok(None)
                })
                .is_err()
        );
        assert_eq!(visited, 64);
        assert_eq!(index.directory(root)?.pointers, 7);

        replace_bytes(payload)?;
        index.update_entries(root, &names, |_| Ok(None))?;
        assert_eq!(index.directory(root)?.pointers, 0);
        index.set_oid(root, b"new")?;
        commit(&mut index, &cache)?;
        assert!(candidates(&cache, b"new")?.unwrap().is_empty());
        Ok(())
    }

    #[test]
    fn prefetch_does_not_use_rows_after_other_connection_rebinds_root() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = Arc::new(LfsCache::new(temp.path().to_owned()));
        let other = Arc::new(LfsCache::new(temp.path().to_owned()));
        let scope = b"workspace".to_vec();
        let (mut first, _) = DirectoryIndex::load(cache.clone(), scope.clone(), b"old")?;
        commit(&mut first, &cache)?;
        let (mut winner, valid) = DirectoryIndex::load(other.clone(), scope.clone(), b"old")?;
        assert!(valid);
        let names = vec!["unused".to_owned()];
        assert!(
            first
                .committed_entries(first.root, &names)?
                .unwrap()
                .is_empty()
        );

        winner.set_oid(winner.root, b"winner")?;
        commit(&mut winner, &other)?;
        assert!(first.committed_entries(first.root, &names)?.is_none());
        first.set_oid(first.root, b"stale")?;
        assert!(commit(&mut first, &cache).is_err());
        assert!(DirectoryIndex::load(other, scope, b"winner")?.1);
        Ok(())
    }

    #[test]
    fn workspace_graphs_are_independent_even_with_identical_git_content() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = Arc::new(LfsCache::new(temp.path().to_owned()));
        let mut roots = Vec::new();
        for scope in [b"workspace-a", b"workspace-b"] {
            let (mut index, valid) = DirectoryIndex::load(cache.clone(), scope.to_vec(), b"old")?;
            assert!(!valid);
            let root = index.root;
            index.set(
                root,
                "file",
                Some(Entry::File(true, Some(b"pointer".to_vec()))),
            )?;
            commit(&mut index, &cache)?;
            roots.push(root);
        }
        assert_ne!(roots[0], roots[1]);
        let (mut first, valid) =
            DirectoryIndex::load(cache.clone(), b"workspace-a".to_vec(), b"old")?;
        assert!(valid);
        first.set(roots[0], "file", None)?;
        first.set_oid(roots[0], b"new")?;
        commit(&mut first, &cache)?;
        let (second, valid) = DirectoryIndex::load(cache.clone(), b"workspace-b".to_vec(), b"old")?;
        assert!(valid);
        assert_eq!(second.root, roots[1]);
        assert_eq!(candidates(&cache, b"old")?.unwrap()["file"], b"pointer");
        assert!(candidates(&cache, b"new")?.unwrap().is_empty());
        Ok(())
    }

    #[test]
    fn batched_removals_prune_only_unreferenced_children() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = Arc::new(LfsCache::new(temp.path().to_owned()));
        let (mut index, _) = DirectoryIndex::load(cache.clone(), b"workspace".to_vec(), b"old")?;
        let root = index.root;
        let removed = index.create(b"removed");
        let moved = index.create(b"moved");
        let pointer = Entry::File(true, Some(b"pointer".to_vec()));
        for child in [removed, moved] {
            index.set(child, "file-00", Some(pointer.clone()))?;
        }
        index.set(
            root,
            "subdir-a",
            Some(Entry::Directory(removed, true, true)),
        )?;
        index.set(root, "subdir-b", Some(Entry::Directory(moved, true, true)))?;
        let names: Vec<_> = (0..66).map(|number| format!("file-{number:02}")).collect();
        for name in &names {
            index.set(root, name, Some(pointer.clone()))?;
        }
        commit(&mut index, &cache)?;

        for name in &names {
            index.set(root, name, None)?;
        }
        index.set(root, "subdir-a", None)?;
        index.set(root, "subdir-b", None)?;
        index.set(root, "subdir-c", Some(Entry::Directory(moved, true, true)))?;
        index.set_oid(root, b"new")?;

        cache.with_connection(|connection| {
            connection.execute_batch(
                "CREATE TRIGGER fail_removal BEFORE DELETE ON directory_entries
                 WHEN OLD.name='file-65' BEGIN SELECT RAISE(ABORT,'failed deletion'); END;",
            )
        })?;
        assert!(commit(&mut index, &cache).is_err());
        assert_eq!(candidates(&cache, b"old")?.unwrap().len(), 68);
        assert!(candidates(&cache, b"new")?.is_none());
        cache
            .with_connection(|connection| connection.execute_batch("DROP TRIGGER fail_removal"))?;
        commit(&mut index, &cache)?;

        assert_eq!(
            candidates(&cache, b"new")?.unwrap(),
            BTreeMap::from([("subdir-c/file-00".to_owned(), b"pointer".to_vec())]),
        );
        assert!(candidates(&cache, b"removed")?.is_none());
        assert!(candidates(&cache, b"moved")?.is_some());
        Ok(())
    }

    #[test]
    fn removal_after_replacement_uses_child_before_publication() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = Arc::new(LfsCache::new(temp.path().to_owned()));
        let (mut index, _) = DirectoryIndex::load(cache.clone(), b"workspace".to_vec(), b"root")?;
        let root = index.root;
        let old = index.create(b"old");
        let replacement = index.create(b"replacement");
        index.set(root, "dir", Some(Entry::Directory(old, false, false)))?;
        commit(&mut index, &cache)?;

        let mut batch = Batch::default();
        index.set(
            root,
            "dir",
            Some(Entry::Directory(replacement, false, false)),
        )?;
        index.append(&mut batch)?;
        index.set(root, "dir", None)?;
        index.append(&mut batch)?;
        cache.publish(batch)?;

        let (index, valid) = DirectoryIndex::load(cache.clone(), b"workspace".to_vec(), b"root")?;
        assert!(valid);
        assert_eq!(index.entry(root, "dir")?, None);
        assert!(candidates(&cache, b"old")?.is_none());
        assert!(candidates(&cache, b"replacement")?.is_some());
        Ok(())
    }

    #[test]
    fn rename_changes_only_parent_name_and_stale_root_cannot_overwrite() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = Arc::new(LfsCache::new(temp.path().to_owned()));
        let (mut index, _) = DirectoryIndex::load(cache.clone(), b"workspace".to_vec(), b"old")?;
        let root = index.root;
        let child = index.create(b"child");
        index.set(
            child,
            "file",
            Some(Entry::File(true, Some(b"pointer".to_vec()))),
        )?;
        index.set(root, "before", Some(Entry::Directory(child, true, true)))?;
        commit(&mut index, &cache)?;
        let (mut stale, _) = DirectoryIndex::load(cache.clone(), b"workspace".to_vec(), b"old")?;
        index.set(root, "before", None)?;
        index.set(root, "after", Some(Entry::Directory(child, true, true)))?;
        index.set_oid(root, b"new")?;
        assert!(!index.dirty.contains(&child));
        commit(&mut index, &cache)?;
        stale.set_oid(root, b"stale")?;
        assert!(commit(&mut stale, &cache).is_err());
        assert!(
            candidates(&cache, b"new")?
                .unwrap()
                .contains_key("after/file")
        );
        assert!(candidates(&cache, b"stale")?.is_none());
        Ok(())
    }
}
