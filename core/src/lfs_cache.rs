// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Rebuildable LFS metadata. Payloads and authoritative repository state are
//! deliberately outside this database.

use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::time::Duration;

use blake2::Blake2b512;
use blake2::Digest as _;
use rusqlite::Connection;
use rusqlite::OptionalExtension as _;
use rusqlite::config::DbConfig;
use rusqlite::params;

type Key = (String, String, Vec<u8>);

/// One independently checksummed metadata record.
#[derive(Clone, Debug)]
pub struct Record {
    /// Encoded value, never an entire namespace or directory index.
    pub bytes: Vec<u8>,
    /// Digest of the encoded bytes.
    pub checksum: Vec<u8>,
}

impl Record {
    /// Encodes an integrity-protected record.
    pub fn new(bytes: Vec<u8>) -> Self {
        let checksum = Blake2b512::digest(&bytes).to_vec();
        Self { bytes, checksum }
    }

    fn valid(&self) -> bool {
        Blake2b512::digest(&self.bytes).as_slice() == self.checksum
    }
}

/// A batch is committed atomically, after all computation has completed.
#[derive(Default, Debug)]
pub struct Batch {
    records: Vec<(Key, Cow<'static, Record>)>,
    blocks: Vec<(Vec<u8>, Record)>,
    pub(crate) graph: Vec<crate::lfs_directory::Mutation>,
}

impl Batch {
    /// Adds one namespaced metadata value.
    pub fn put(&mut self, namespace: &str, context: &str, key: &[u8], bytes: Vec<u8>) {
        self.append_record(namespace, context, key, Cow::Owned(Record::new(bytes)));
    }

    pub(crate) fn put_repeated_bool<'a>(
        &mut self,
        namespace: &str,
        context: &str,
        keys: impl IntoIterator<Item = &'a [u8]>,
        value: bool,
    ) -> io::Result<()> {
        static TRUE: LazyLock<Record> = LazyLock::new(|| Record::new(b"true".to_vec()));
        static FALSE: LazyLock<Record> = LazyLock::new(|| Record::new(b"false".to_vec()));
        let record: &Record = if value { &TRUE } else { &FALSE };
        for key in keys {
            if key.is_empty() {
                return Err(io::Error::other("empty derived-data key"));
            }
            self.append_record(namespace, context, key, Cow::Borrowed(record));
        }
        Ok(())
    }

    fn append_record(
        &mut self,
        namespace: &str,
        context: &str,
        key: &[u8],
        record: Cow<'static, Record>,
    ) {
        self.records.push((
            (namespace.to_owned(), context.to_owned(), key.to_vec()),
            record,
        ));
    }

    /// Adds a content-addressed metadata block.
    pub fn block(&mut self, key: &[u8], bytes: Vec<u8>) {
        self.blocks.push((key.to_vec(), Record::new(bytes)));
    }
}

#[derive(Debug, Default)]
struct Database {
    connection: Option<Connection>,
    // Some(0) starts a fresh snapshot at the next immutable lookup.
    read_batch: Option<usize>,
    lifecycle: Option<fs::File>,
    unavailable: bool,
    records: HashMap<Key, Cow<'static, Record>>,
    blocks: HashMap<Vec<u8>, Record>,
    populated: HashMap<String, HashMap<String, bool>>,
}

const READ_BATCH_SIZE: usize = 512;

impl Database {
    fn finish_reads(&mut self) {
        if let Some(reads) = &mut self.read_batch
            && *reads != 0
        {
            *reads = 0;
            if let Some(connection) = &self.connection
                && !connection.is_autocommit()
                && connection.execute_batch("ROLLBACK").is_err()
            {
                // Never return a connection with a stale snapshot to a writer.
                self.connection = None;
            }
        }
    }
}

/// Limits reuse of a disposable cache read view to one rewrite.
#[must_use]
pub struct ReadBatch(std::sync::Arc<Mutex<Database>>);

impl Drop for ReadBatch {
    fn drop(&mut self) {
        if let Ok(mut database) = self.0.lock() {
            database.finish_reads();
            database.read_batch = None;
        }
    }
}

/// A lazy repository-local SQLite handle, shared by its typed namespaces.
#[derive(Debug)]
pub struct LfsCache {
    repo_path: PathBuf,
    owner_database: Option<PathBuf>,
    namespace_prefix: String,
    database: std::sync::Arc<Mutex<Database>>,
}

fn error(error: impl std::fmt::Display) -> io::Error {
    io::Error::other(error.to_string())
}

fn sorted_batch_indices(records: &[(Key, Cow<'static, Record>)]) -> Vec<usize> {
    let mut order: Vec<_> = (0..records.len()).collect();
    let key = |i: usize| &records[i].0;
    let scope = |i: usize| (&key(i).0, &key(i).1);
    // The history walk appends one contiguous batch per namespace and context.
    if order.is_sorted_by(|&a, &b| scope(a) <= scope(b)) {
        for group in order.chunk_by_mut(|&a, &b| scope(a) == scope(b)) {
            group.sort_unstable_by(|&a, &b| key(a).2.cmp(&key(b).2).then_with(|| b.cmp(&a)));
        }
    } else {
        order.sort_unstable_by(|&a, &b| key(a).cmp(key(b)).then_with(|| b.cmp(&a)));
    }
    // On duplicate keys, keep the last value in original insertion order.
    order.dedup_by(|later, earlier| key(*later) == key(*earlier));
    order
}

fn publish_metadata<'a>(
    transaction: &rusqlite::Transaction<'_>,
    mut records: impl ExactSizeIterator<Item = (&'a Key, &'a Record)>,
) -> rusqlite::Result<()> {
    const WIDTH: usize = 32;
    fn upsert(values: &str) -> String {
        format!(
            "INSERT INTO metadata(namespace,context,key,value,checksum) VALUES {values}
             ON CONFLICT(namespace,context,key) DO UPDATE SET value=excluded.value,checksum=excluded.checksum"
        )
    }
    static SINGLE: std::sync::LazyLock<String> =
        std::sync::LazyLock::new(|| upsert("(?1,?2,?3,?4,?5)"));
    static GROUP: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        let values = (5..5 + WIDTH)
            .map(|key| format!("(?1,?2,?{key},?3,?4)"))
            .collect::<Vec<_>>()
            .join(",");
        upsert(&values)
    });
    let mut single = transaction.prepare_cached(&SINGLE)?;
    let mut write_one = |((ns, ctx, key), row): (&Key, &Record)| {
        single.execute(params![ns, ctx, key, row.bytes, row.checksum])?;
        Ok(())
    };
    if records.len() >= WIDTH {
        let mut multiple = transaction.prepare_cached(&GROUP)?;
        let mut group = Vec::with_capacity(WIDTH);
        while records.len() >= WIDTH {
            group.extend(records.by_ref().take(WIDTH));
            let ((ns, ctx, _), first) = group[0];
            // Ordinary blobs and directory summaries often share all columns except the key.
            if group[1..].iter().all(|((next_ns, next_ctx, _), row)| {
                next_ns == ns
                    && next_ctx == ctx
                    && row.checksum == first.checksum
                    && row.bytes == first.bytes
            }) {
                multiple.raw_bind_parameter(1, ns)?;
                multiple.raw_bind_parameter(2, ctx)?;
                multiple.raw_bind_parameter(3, &first.bytes)?;
                multiple.raw_bind_parameter(4, &first.checksum)?;
                for (i, ((_, _, key), _)) in group.iter().enumerate() {
                    multiple.raw_bind_parameter(i + 5, key)?;
                }
                multiple.raw_execute()?;
            } else {
                group.iter().copied().try_for_each(&mut write_one)?;
            }
            group.clear();
        }
    }
    records.try_for_each(write_one)
}

fn publish_sorted<'a>(
    connection: &mut Connection,
    graph: &[crate::lfs_directory::Mutation],
    records: impl ExactSizeIterator<Item = (&'a Key, &'a Cow<'static, Record>)>,
    blocks: &HashMap<Vec<u8>, Record>,
) -> io::Result<()> {
    let mut sorted_blocks: Vec<_> = blocks.iter().collect();
    // Match SQLite's primary-key order to avoid random B-tree page churn.
    sorted_blocks.sort_unstable_by(|a, b| a.0.cmp(b.0));
    let transaction = connection
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(error)?;
    crate::lfs_directory::publish(&transaction, graph).map_err(error)?;
    {
        let rows = records.map(|(key, record)| (key, record.as_ref()));
        publish_metadata(&transaction, rows).map_err(error)?;
        let mut statement = transaction
            .prepare_cached(
                "INSERT INTO blocks(key,value,checksum) VALUES(?1,?2,?3)
             ON CONFLICT(key) DO UPDATE SET value=excluded.value,checksum=excluded.checksum",
            )
            .map_err(error)?;
        for (key, record) in sorted_blocks {
            statement
                .execute(params![key, record.bytes, record.checksum])
                .map_err(error)?;
        }
    }
    transaction.commit().map_err(error)?;
    Ok(())
}

fn block_references(bytes: &[u8], pending: &mut Vec<String>) {
    let bytes = bytes.strip_prefix(b"KKLFC001\n").unwrap_or(bytes);
    fn visit(value: &serde_json::Value, pending: &mut Vec<String>) {
        match value {
            serde_json::Value::String(value)
                if value.len() == 128 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                pending.push(value.clone())
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    visit(value, pending);
                }
            }
            serde_json::Value::Object(values) => {
                for value in values.values() {
                    visit(value, pending);
                }
            }
            _ => {}
        }
    }
    if let Ok(value) = serde_json::from_slice(bytes) {
        visit(&value, pending);
    }
}

impl LfsCache {
    /// Creates a handle without doing I/O.
    pub fn new(repo_path: PathBuf) -> Self {
        Self {
            repo_path,
            owner_database: None,
            namespace_prefix: String::new(),
            database: std::sync::Arc::new(Mutex::new(Database::default())),
        }
    }

    /// Attaches disposable LFS tables to an existing owner database. This handle
    /// never creates, replaces, or recovers the authoritative database itself.
    pub fn new_shared(repo_path: PathBuf, database: PathBuf, module: &str) -> Self {
        Self {
            repo_path,
            owner_database: Some(database),
            namespace_prefix: format!("{module}:"),
            database: std::sync::Arc::new(Mutex::new(Database::default())),
        }
    }

    /// Reuses one command's cache connection while keeping module keys isolated.
    pub fn for_module(
        &self,
        repo_path: PathBuf,
        database: &Path,
        module: &str,
    ) -> io::Result<Self> {
        if self.owner_database.as_deref() != Some(database) {
            return Err(io::Error::other(
                "LFS cache belongs to another owner database",
            ));
        }
        Ok(Self {
            repo_path,
            owner_database: self.owner_database.clone(),
            namespace_prefix: format!("{module}:"),
            database: self.database.clone(),
        })
    }

    /// Includes the module prefix used as part of the SQLite primary key.
    pub(crate) fn storage_namespace<'a>(&self, namespace: &'a str) -> Cow<'a, str> {
        if self.namespace_prefix.is_empty() {
            namespace.into()
        } else {
            format!("{}{namespace}", self.namespace_prefix).into()
        }
    }

    fn open_database(&self) -> rusqlite::Result<Connection> {
        let connection = match &self.owner_database {
            Some(path) => {
                Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?
            }
            None => Connection::open(self.repo_path.join("lfs-cache.sqlite"))?,
        };
        connection.busy_timeout(Duration::from_millis(50))?;
        let version: i64 = if self.owner_database.is_some() {
            let owner_version: i64 =
                connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
            let _: i64 = connection.query_row(
                "SELECT generation FROM metadata_owner WHERE id=1",
                [],
                |row| row.get(0),
            )?;
            let mode: String =
                connection.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
            if mode != "wal" || !matches!(owner_version, 1 | 2) {
                return Err(rusqlite::Error::InvalidQuery);
            }
            // Cache commits retain NORMAL durability, as before. Every connection
            // capable of checkpointing the shared WAL must preserve FULL hardware
            // synchronization for previously committed authoritative transactions.
            connection.execute_batch(
                "PRAGMA fullfsync=ON; PRAGMA checkpoint_fullfsync=ON;
                PRAGMA wal_autocheckpoint=1000;",
            )?;
            // Share the owner's bounded checkpoint policy. Cache-only writers
            // must also checkpoint periodically when no authoritative write follows.
            connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
            1
        } else {
            connection.query_row("PRAGMA user_version", [], |row| row.get(0))?
        };
        if version > 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        if self.owner_database.is_none() {
            connection.execute_batch("PRAGMA journal_mode=WAL;")?;
        }

        connection.execute_batch(
                    "PRAGMA synchronous=NORMAL;
                     PRAGMA foreign_keys=ON;
                     CREATE TABLE IF NOT EXISTS metadata(
                       namespace TEXT NOT NULL, context TEXT NOT NULL, key BLOB NOT NULL,
                       value BLOB NOT NULL, checksum BLOB NOT NULL,
                       PRIMARY KEY(namespace, context, key)) WITHOUT ROWID;
                     CREATE TABLE IF NOT EXISTS blocks(
                       key BLOB PRIMARY KEY, value BLOB NOT NULL, checksum BLOB NOT NULL) WITHOUT ROWID;
                     CREATE TABLE IF NOT EXISTS migrations(
                       namespace TEXT NOT NULL, context TEXT NOT NULL,
                       PRIMARY KEY(namespace, context)) WITHOUT ROWID;"
                )?;
        crate::lfs_directory::schema(&connection)?;
        if version == 0 && self.owner_database.is_none() {
            connection.pragma_update(None, "user_version", 1)?;
        }
        Ok(connection)
    }

    fn open<'a>(&self, database: &'a mut Database) -> io::Result<&'a mut Connection> {
        if database.unavailable {
            return Err(io::Error::other(
                "LFS metadata cache unavailable for this handle",
            ));
        }
        if database.connection.is_none() {
            // Do not recreate a removed repository or any repository ancestors.
            if !self.repo_path.is_dir() {
                return Err(io::Error::other("LFS cache repository no longer exists"));
            }
            if self.owner_database.is_some() {
                match self.open_database() {
                    Ok(connection) => database.connection = Some(connection),
                    Err(err) => {
                        database.unavailable = true;
                        return Err(error(err));
                    }
                }
                return Ok(database.connection.as_mut().unwrap());
            }
            let lifecycle = fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(self.repo_path.join("lfs-cache.sqlite.lock"))?;
            lifecycle.try_lock_shared().map_err(error)?;
            let result = self.open_database();
            let result = match result {
                Err(rusqlite::Error::SqliteFailure(ref failure, _))
                    if matches!(
                        failure.code,
                        rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
                    ) =>
                {
                    lifecycle.unlock()?;
                    lifecycle.try_lock().map_err(error)?;
                    // Recheck after obtaining exclusive ownership: another process
                    // may have repaired the database before this one got the lock.
                    match self.open_database() {
                        Ok(connection) => Ok(connection),
                        Err(rusqlite::Error::SqliteFailure(ref failure, _))
                            if matches!(
                                failure.code,
                                rusqlite::ErrorCode::DatabaseCorrupt
                                    | rusqlite::ErrorCode::NotADatabase
                            ) =>
                        {
                            let backup = self
                                .repo_path
                                .join(format!("lfs-cache-corrupt-{:016x}", rand::random::<u64>()));
                            fs::create_dir(&backup)?;
                            for name in [
                                "lfs-cache.sqlite",
                                "lfs-cache.sqlite-wal",
                                "lfs-cache.sqlite-shm",
                            ] {
                                let path = self.repo_path.join(name);
                                if path.exists() {
                                    fs::rename(path, backup.join(name))?;
                                }
                            }
                            self.open_database()
                        }
                        other => other,
                    }
                }
                other => other,
            };
            lifecycle.lock_shared()?;
            match result {
                Ok(connection) => {
                    database.connection = Some(connection);
                    database.lifecycle = Some(lifecycle);
                }
                Err(err) => {
                    database.unavailable = true;
                    return Err(error(err));
                }
            }
        }
        Ok(database.connection.as_mut().unwrap())
    }

    /// Amortizes WAL reader locks for a private rewrite. Only immutable hits
    /// are authoritative within a batch. A missing row remains unknown.
    pub fn batch_reads(&self) -> Option<ReadBatch> {
        self.owner_database.as_ref()?;
        let mut database = self.database.lock().unwrap();
        if database.read_batch.is_some() {
            return None;
        }
        database.read_batch = Some(0);
        Some(ReadBatch(self.database.clone()))
    }

    fn immutable_reader<'a>(&self, database: &'a mut Database) -> io::Result<&'a Connection> {
        if database.read_batch == Some(READ_BATCH_SIZE) {
            database.finish_reads();
        }
        let Some(count) = database.read_batch else {
            return Ok(self.open(database)?);
        };
        if count == 0 {
            self.open(database)?
                .execute_batch("BEGIN DEFERRED")
                .map_err(error)?;
        }
        database.read_batch = Some(count + 1);
        Ok(database.connection.as_ref().unwrap())
    }

    pub(crate) fn with_immutable_reader<T>(
        &self,
        operation: impl FnOnce(&Connection) -> rusqlite::Result<T>,
    ) -> io::Result<T> {
        let mut database = self.database.lock().unwrap();
        operation(self.immutable_reader(&mut database)?).map_err(error)
    }

    // Mutable directory reads, namespace initialization and all writes need
    // the latest view, including operations from another module on this handle.
    fn connect<'a>(&self, database: &'a mut Database) -> io::Result<&'a mut Connection> {
        database.finish_reads();
        self.open(database)
    }

    pub(crate) fn with_connection<T>(
        &self,
        operation: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> io::Result<T> {
        let mut database = self.database.lock().unwrap();
        operation(self.connect(&mut database)?).map_err(error)
    }

    /// Reads a verified record. All cache failures are misses.
    pub fn get(&self, namespace: &str, context: &str, key: &[u8]) -> Option<Vec<u8>> {
        self.get_scoped(&self.storage_namespace(namespace), context, key)
    }

    /// Reads using a storage namespace previously resolved by this handle.
    pub(crate) fn get_scoped(&self, namespace: &str, context: &str, key: &[u8]) -> Option<Vec<u8>> {
        let mut database = self.database.lock().unwrap();
        if !database.records.is_empty() {
            let owned = (namespace.to_owned(), context.to_owned(), key.to_vec());
            if let Some(value) = database.records.get(&owned) {
                return value.valid().then(|| value.bytes.clone());
            }
        }
        let populated = database
            .populated
            .get(namespace)
            .and_then(|contexts| contexts.get(context))
            .copied();
        let populated =
            match populated {
                Some(populated) => populated,
                None => {
                    let populated: bool = self.connect(&mut database).ok()?.query_row(
                    "SELECT EXISTS(SELECT 1 FROM metadata WHERE namespace=?1 AND context=?2)",
                    params![namespace, context], |row| row.get(0),
                ).ok()?;
                    database
                        .populated
                        .entry(namespace.to_owned())
                        .or_default()
                        .insert(context.to_owned(), populated);
                    populated
                }
            };
        if !populated {
            return None;
        }
        let connection = self.immutable_reader(&mut database).ok()?;
        let value = connection
            .prepare_cached(
                "SELECT value,checksum FROM metadata WHERE namespace=?1 AND context=?2 AND key=?3",
            )
            .ok()?
            .query_row(params![namespace, context, key], |row| {
                Ok(Record {
                    bytes: row.get(0)?,
                    checksum: row.get(1)?,
                })
            })
            .optional()
            .ok()??;
        value.valid().then_some(value.bytes)
    }

    /// Drops a namespace's empty-read snapshot after waiting for another producer.
    pub fn refresh_namespace(&self, namespace: &str, context: &str) {
        let namespace = self.storage_namespace(namespace);
        let namespace = namespace.as_ref();
        let mut database = self.database.lock().unwrap();
        database.finish_reads();
        if let Some(contexts) = database.populated.get_mut(namespace) {
            contexts.remove(context);
        }
    }

    /// Reads a verified immutable metadata block.
    pub fn read_block(&self, key: &[u8]) -> Option<Vec<u8>> {
        let mut database = self.database.lock().unwrap();
        if let Some(value) = database.blocks.get(key) {
            return value.valid().then(|| value.bytes.clone());
        }
        let connection = self.immutable_reader(&mut database).ok()?;
        let value = connection
            .query_row(
                "SELECT value,checksum FROM blocks WHERE key=?1",
                [key],
                |row| {
                    Ok(Record {
                        bytes: row.get(0)?,
                        checksum: row.get(1)?,
                    })
                },
            )
            .optional()
            .ok()??;
        value.valid().then_some(value.bytes)
    }

    /// Publishes a complete batch; failed persistence retains the results in memory.
    pub fn publish(&self, mut batch: Batch) -> io::Result<()> {
        for ((namespace, _, _), _) in &mut batch.records {
            *namespace = self.storage_namespace(namespace).into_owned();
        }
        let mut database = self.database.lock().unwrap();
        for ((namespace, context, _), _) in &batch.records {
            database
                .populated
                .entry(namespace.clone())
                .or_default()
                .insert(context.clone(), true);
        }
        let direct = (database.records.is_empty() && batch.records.len() > 1)
            .then(|| std::mem::take(&mut batch.records));
        database.records.extend(batch.records);
        database.blocks.extend(batch.blocks);
        if direct.is_none()
            && database.records.is_empty()
            && database.blocks.is_empty()
            && batch.graph.is_empty()
        {
            return Ok(());
        }
        let result = (|| {
            self.connect(&mut database)?;
            let Database {
                connection,
                records,
                blocks,
                ..
            } = &mut *database;
            let connection = connection.as_mut().unwrap();
            if let Some(direct) = &direct {
                let order = sorted_batch_indices(direct);
                let sorted = order.into_iter().map(|index| {
                    let (key, record) = &direct[index];
                    (key, record)
                });
                publish_sorted(connection, &batch.graph, sorted, blocks)
            } else {
                let mut sorted: Vec<_> = records.iter().collect();
                sorted.sort_unstable_by(|a, b| a.0.cmp(b.0));
                publish_sorted(connection, &batch.graph, sorted.into_iter(), blocks)
            }
        })();
        if result.is_ok() {
            database.records.clear();
            database.blocks.clear();
        } else if let Some(direct) = direct {
            // Preserve the same in-memory overlay for the next retry, after rollback.
            database.records.extend(direct);
        }
        result
    }

    /// Stages a block dependency for the next metadata transaction.
    pub fn stage_block(&self, key: &[u8], bytes: Vec<u8>) {
        self.database
            .lock()
            .unwrap()
            .blocks
            .insert(key.to_vec(), Record::new(bytes));
    }

    /// Imports one legacy namespace once. Invalid shards are ordinary cache misses.
    pub fn migrate<V>(&self, namespace: &str, context: &str, directory: &Path) -> io::Result<()>
    where
        V: serde::de::DeserializeOwned + serde::Serialize + crate::content_hash::ContentHash,
    {
        let namespace = self.storage_namespace(namespace);
        let namespace = namespace.as_ref();
        let mut database = self.database.lock().unwrap();
        let connection = self.connect(&mut database)?;
        let done: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM migrations WHERE namespace=?1 AND context=?2)",
                params![namespace, context],
                |row| row.get(0),
            )
            .map_err(error)?;
        if done {
            return Ok(());
        }
        // Read only this known namespace, never scan the entire repository.
        let mut records = Vec::new();
        let mut references = Vec::new();
        match fs::read_dir(directory) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    let name = entry.file_name();
                    let name = name.to_string_lossy();
                    if name.len() != 2 || !name.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                        continue;
                    }
                    if let Ok(entries) = crate::derived_data::legacy_shard::<V>(&entry.path()) {
                        for (key, value) in entries {
                            if let Some(key) = crate::hex_util::decode_hex(&key) {
                                let bytes = serde_json::to_vec(&value)?;
                                block_references(&bytes, &mut references);
                                records.push((key, Record::new(bytes)));
                            }
                        }
                    }
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        let mut blocks = Vec::new();
        let mut visited = HashSet::new();
        while let Some(id) = references.pop() {
            if !visited.insert(id.clone()) {
                continue;
            }
            let path = self
                .repo_path
                .join("derived-data/blocks")
                .join(&id[..2])
                .join(&id);
            let Ok(bytes) = fs::read(path) else {
                continue;
            };
            if crate::hex_util::encode_hex(&Blake2b512::digest(&bytes)) != id {
                continue;
            }
            block_references(&bytes, &mut references);
            blocks.push((id.into_bytes(), Record::new(bytes)));
        }
        let transaction = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(error)?;
        for (key, record) in blocks {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO blocks VALUES(?1,?2,?3)",
                    params![key, record.bytes, record.checksum],
                )
                .map_err(error)?;
        }
        for (key, record) in records {
            transaction
                .execute(
                    "INSERT OR IGNORE INTO metadata VALUES(?1,?2,?3,?4,?5)",
                    params![namespace, context, key, record.bytes, record.checksum],
                )
                .map_err(error)?;
        }
        transaction
            .execute(
                "INSERT OR IGNORE INTO migrations VALUES(?1,?2)",
                params![namespace, context],
            )
            .map_err(error)?;
        transaction.commit().map_err(error)?;
        database.populated.remove(namespace);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use test_case::test_case;

    use super::*;

    fn create_owner(path: &Path) -> io::Result<()> {
        let owner = Connection::open(path).map_err(error)?;
        owner
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
             PRAGMA fullfsync=ON; PRAGMA user_version=2;
             CREATE TABLE metadata_owner(id INTEGER PRIMARY KEY,generation INTEGER);
             INSERT INTO metadata_owner VALUES(1,42);",
            )
            .map_err(error)
    }

    #[test]
    fn immutable_read_batches_refresh_and_release_their_snapshot() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("metadata.db");
        create_owner(&path)?;
        let reader = LfsCache::new_shared(temp.path().to_owned(), path.clone(), "module");
        let writer = LfsCache::new_shared(temp.path().to_owned(), path.clone(), "module");
        let publish = |cache: &LfsCache, key: &[u8]| {
            let mut batch = Batch::default();
            batch.put("objects", "v1", key, key.to_vec());
            cache.publish(batch)
        };
        let lookup = |key: &[u8]| reader.get("objects", "v1", key);
        publish(&writer, b"old")?;
        let reads = reader.batch_reads().unwrap();
        assert!(reader.batch_reads().is_none());
        assert_eq!(lookup(b"old"), Some(b"old".to_vec()));
        publish(&writer, b"new")?;
        for _ in 1..READ_BATCH_SIZE {
            assert_eq!(lookup(b"new"), None);
        }
        assert_eq!(lookup(b"new"), Some(b"new".to_vec()));
        publish(&writer, b"external")?;
        assert_eq!(lookup(b"external"), None);
        reader.refresh_namespace("objects", "v1");
        assert_eq!(lookup(b"external"), Some(b"external".to_vec()));

        let sibling = reader.for_module(temp.path().to_owned(), &path, "other")?;
        publish(&sibling, b"own")?;
        assert_eq!(sibling.get("objects", "v1", b"own"), Some(b"own".to_vec()));
        assert_eq!(lookup(b"own"), None);
        sibling.with_connection(|db| db.transaction()?.commit())?;
        assert_eq!(lookup(b"later"), None);
        publish(&writer, b"later")?;
        assert_eq!(lookup(b"later"), None);
        drop(reads);
        assert_eq!(lookup(b"later"), Some(b"later".to_vec()));
        publish(&writer, b"last")?;
        assert_eq!(lookup(b"last"), Some(b"last".to_vec()));
        Ok(())
    }

    #[test]
    fn shared_cache_checkpoints_while_open_and_preserves_authoritative_rows() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("metadata.db");
        create_owner(&path)?;
        let cache = LfsCache::new_shared(temp.path().to_owned(), path.clone(), "module");
        {
            let mut database = cache.database.lock().unwrap();
            let connection = cache.connect(&mut database)?;
            assert!(
                connection
                    .db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE)
                    .map_err(error)?
            );
            assert!(
                connection
                    .pragma_query_value(None, "wal_autocheckpoint", |row| row.get::<_, i64>(0))
                    .map_err(error)?
                    > 0
            );
            assert_eq!(
                connection
                    .pragma_query_value(None, "checkpoint_fullfsync", |row| row.get::<_, i64>(0))
                    .map_err(error)?,
                1
            );
            connection
                .pragma_update(None, "wal_autocheckpoint", 2)
                .map_err(error)?;
        }
        let initial_database = fs::read(&path)?;
        let value = vec![7; 64 * 1024];
        let mut batch = Batch::default();
        batch.put("objects", "v1", b"key", value.clone());
        cache.publish(batch)?;
        assert_ne!(fs::read(&path)?, initial_database);
        drop(cache);

        let fresh = LfsCache::new_shared(temp.path().to_owned(), path.clone(), "module");
        assert_eq!(fresh.get("objects", "v1", b"key"), Some(value));
        let reader = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(error)?;
        assert_eq!(
            reader
                .query_row(
                    "SELECT generation FROM metadata_owner WHERE id=1",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .map_err(error)?,
            42
        );
        Ok(())
    }

    #[test_case(1, false; "owner_format_one")]
    #[test_case(2, false; "owner_format_two")]
    #[test_case(1, true; "owner_format_one_reused_connection")]
    #[test_case(2, true; "owner_format_two_reused_connection")]
    fn shared_cache_isolates_modules_and_preserves_owner_data(
        version: i64,
        reuse: bool,
    ) -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("metadata.db");
        let owner = Connection::open(&path).map_err(error)?;
        owner
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
            PRAGMA fullfsync=ON;
            CREATE TABLE metadata_owner(id INTEGER PRIMARY KEY,generation INTEGER);
            INSERT INTO metadata_owner VALUES(1,42);",
            )
            .map_err(error)?;
        owner
            .pragma_update(None, "user_version", version)
            .map_err(error)?;
        let first = LfsCache::new_shared(temp.path().to_owned(), path.clone(), "first");
        let second = if reuse {
            first.for_module(temp.path().to_owned(), &path, "second")?
        } else {
            LfsCache::new_shared(temp.path().to_owned(), path.clone(), "second")
        };
        let mut batch = Batch::default();
        batch.put("objects", "v1", b"key", b"first value".to_vec());
        first.publish(batch)?;
        let mut batch = Batch::default();
        batch.put("objects", "v1", b"key", b"second value".to_vec());
        second.publish(batch)?;
        assert_eq!(
            first.get("objects", "v1", b"key"),
            Some(b"first value".to_vec())
        );
        assert_eq!(
            second.get("objects", "v1", b"key"),
            Some(b"second value".to_vec())
        );
        assert_eq!(
            owner
                .query_row(
                    "SELECT generation FROM metadata_owner WHERE id=1",
                    [],
                    |row| row.get::<_, i64>(0)
                )
                .map_err(error)?,
            42
        );
        let flags = |cache| {
            crate::derived_data::DerivedDataStore::with_lfs_cache(
                temp.path().to_owned(),
                std::sync::Arc::new(cache),
            )
            .namespace::<bool>("flags", "v1")
        };
        let first_flags = flags(first)?;
        let second_flags = flags(second)?;
        first_flags.put(&[1], true)?;
        assert_eq!(second_flags.get(&[1]), None);
        second_flags.put(&[1], false)?;
        assert_eq!(first_flags.get(&[1]), Some(true));
        assert_eq!(second_flags.get(&[1]), Some(false));
        let reopened = LfsCache::new_shared(temp.path().to_owned(), path, "first");
        assert_eq!(
            reopened.get("objects", "v1", b"key"),
            Some(b"first value".to_vec())
        );
        assert_eq!(
            owner
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .map_err(error)?,
            version
        );
        assert!(!temp.path().join("lfs-cache.sqlite").exists());
        assert!(!temp.path().join("lfs-cache.sqlite.lock").exists());
        Ok(())
    }

    #[test]
    fn shared_cache_never_recreates_a_missing_or_corrupt_owner_database() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("metadata.db");
        let missing = LfsCache::new_shared(temp.path().to_owned(), path.clone(), "module");
        assert!(missing.get("objects", "v1", b"key").is_none());
        assert!(!path.exists());
        fs::write(&path, b"corrupt authoritative data")?;
        let corrupt = LfsCache::new_shared(temp.path().to_owned(), path.clone(), "module");
        assert!(corrupt.get("objects", "v1", b"key").is_none());
        let mut batch = Batch::default();
        batch.put("objects", "v1", b"key", b"value".to_vec());
        assert!(corrupt.publish(batch).is_err());
        assert_eq!(fs::read(&path)?, b"corrupt authoritative data");
        assert_eq!(fs::read_dir(temp.path())?.count(), 1);
        Ok(())
    }

    #[test]
    fn empty_namespace_snapshot_refreshes_and_local_publication_is_visible() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = LfsCache::new(temp.path().to_owned());
        let writer = LfsCache::new(temp.path().to_owned());
        assert!(cache.get("objects", "v1", b"external").is_none());
        let mut batch = Batch::default();
        batch.put("objects", "v1", b"external", b"first".to_vec());
        writer.publish(batch)?;
        cache.refresh_namespace("objects", "v1");
        assert_eq!(
            cache.get("objects", "v1", b"external"),
            Some(b"first".to_vec())
        );
        assert!(cache.get("other", "v1", b"local").is_none());
        let mut batch = Batch::default();
        batch.put("other", "v1", b"local", b"second".to_vec());
        cache.publish(batch)?;
        assert_eq!(cache.get("other", "v1", b"local"), Some(b"second".to_vec()));
        Ok(())
    }

    #[test]
    fn corrupt_database_rebuilds_under_exclusive_lifecycle_lock() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        fs::write(temp.path().join("lfs-cache.sqlite"), b"not a database")?;
        let cache = LfsCache::new(temp.path().to_owned());
        let mut batch = Batch::default();
        batch.put("objects", "v1", b"key", b"value".to_vec());
        cache.publish(batch)?;
        assert_eq!(cache.get("objects", "v1", b"key"), Some(b"value".to_vec()));
        assert!(
            fs::read_dir(temp.path())?.any(|entry| entry.is_ok_and(|entry| entry
                .file_name()
                .to_string_lossy()
                .starts_with("lfs-cache-corrupt-")))
        );
        Ok(())
    }

    #[test]
    fn busy_writer_retains_batch_for_retry_and_does_not_wait_forever() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = LfsCache::new(temp.path().to_owned());
        assert!(cache.get("objects", "v1", b"key").is_none());
        let connection = Connection::open(temp.path().join("lfs-cache.sqlite")).map_err(error)?;
        connection.execute_batch("BEGIN IMMEDIATE").map_err(error)?;
        let mut batch = Batch::default();
        batch.put("objects", "v1", b"key", b"value".to_vec());
        let start = std::time::Instant::now();
        assert!(cache.publish(batch).is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(cache.get("objects", "v1", b"key"), Some(b"value".to_vec()));
        connection.execute_batch("ROLLBACK").map_err(error)?;
        cache.publish(Batch::default())?;
        let fresh = LfsCache::new(temp.path().to_owned());
        assert_eq!(fresh.get("objects", "v1", b"key"), Some(b"value".to_vec()));
        Ok(())
    }

    #[test]
    fn repeated_booleans_encode_the_same_records() -> io::Result<()> {
        let mut actual = Batch::default();
        actual.put_repeated_bool("empty", "context", std::iter::empty(), true)?;
        assert!(actual.records.is_empty());

        let keys = [b"one".as_slice(), b"two".as_slice()];
        let mut expected = Batch::default();
        for (namespace, value) in [("true", true), ("false", false)] {
            actual.put_repeated_bool(namespace, "context", keys, value)?;
            for key in keys {
                expected.put(namespace, "context", key, serde_json::to_vec(&value)?);
            }
        }
        let error = actual
            .put_repeated_bool("invalid", "context", [keys[0], b"", keys[1]], true)
            .unwrap_err();
        assert_eq!(error.to_string(), "empty derived-data key");
        expected.put("invalid", "context", keys[0], serde_json::to_vec(&true)?);

        assert_eq!(actual.records.len(), expected.records.len());
        for ((key, record), (expected_key, expected_record)) in
            actual.records.into_iter().zip(expected.records)
        {
            assert_eq!(key, expected_key);
            assert_eq!(record.bytes, expected_record.bytes);
            assert_eq!(record.checksum, expected_record.checksum);
        }
        Ok(())
    }

    #[test]
    fn grouped_metadata_survives_rollback_and_mixed_replacements() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = LfsCache::new(temp.path().to_owned());
        cache.with_connection(|db| db.execute_batch(
            "CREATE TRIGGER reject_block BEFORE INSERT ON blocks BEGIN SELECT RAISE(ABORT,'block'); END;"
        ))?;
        let mut first = Batch::default();
        for key in 0u8..97 {
            first.put("scope", "ctx", &[key], b"old".to_vec());
        }
        first.block(b"block", b"contents".to_vec());
        assert!(cache.publish(first).is_err());
        let fresh = LfsCache::new(temp.path().to_owned());
        assert_eq!(fresh.get("scope", "ctx", &[32]), None);
        assert_eq!(cache.get("scope", "ctx", &[32]), Some(b"old".to_vec()));
        cache.with_connection(|db| db.execute_batch("DROP TRIGGER reject_block"))?;
        cache.publish(Batch::default())?;
        let mut next = Batch::default();
        for key in 0u8..97 {
            let value = if key == 66 {
                &b"other"[..]
            } else {
                &b"new"[..]
            };
            next.put("scope", "ctx", &[key], value.to_vec());
        }
        next.put("scope", "other", &[20], b"separate".to_vec());
        cache.publish(next)?;
        let fresh = LfsCache::new(temp.path().to_owned());
        for key in 0u8..97 {
            let value = if key == 66 {
                &b"other"[..]
            } else {
                &b"new"[..]
            };
            assert_eq!(fresh.get("scope", "ctx", &[key]).as_deref(), Some(value));
        }
        assert_eq!(
            fresh.get("scope", "other", &[20]),
            Some(b"separate".to_vec())
        );
        assert_eq!(fresh.read_block(b"block"), Some(b"contents".to_vec()));
        Ok(())
    }

    #[test]
    fn fresh_batch_writes_last_duplicate_once_in_primary_key_order() -> io::Result<()> {
        check_direct_batch_order(false)
    }

    #[test]
    fn grouped_batch_writes_last_duplicate_once_in_primary_key_order() -> io::Result<()> {
        check_direct_batch_order(true)
    }

    fn check_direct_batch_order(grouped: bool) -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = LfsCache::new(temp.path().to_owned());
        cache.with_connection(|connection| {
            connection.execute_batch(
                "CREATE TEMP TABLE written(namespace TEXT, context TEXT, key BLOB, value BLOB);
                 CREATE TEMP TRIGGER audit_metadata AFTER INSERT ON metadata BEGIN
                     INSERT INTO written VALUES (NEW.namespace, NEW.context, NEW.key, NEW.value);
                 END;",
            )
        })?;
        let mut inputs = [
            ("z", "v1", b"key".as_slice(), "last scope"),
            ("a", "v1", b"key", "discard"),
            ("a", "v2", b"key", "other context"),
            ("a", "v1", b"k\0", "short key"),
            ("a", "v1", b"key", "last value"),
        ];
        if grouped {
            inputs.sort_by_key(|&(namespace, context, _, _)| (namespace, context));
        }
        let mut batch = Batch::default();
        for (namespace, context, key, value) in inputs {
            batch.put(namespace, context, key, value.as_bytes().to_vec());
        }
        cache.publish(batch)?;

        let writes = cache.with_connection(|connection| {
            let mut query = connection.prepare(
                "SELECT namespace, context, hex(key), CAST(value AS TEXT) FROM written ORDER BY rowid"
            )?;
            query.query_map([], |row| {
                Ok([row.get::<_, String>(0)?, row.get(1)?, row.get(2)?, row.get(3)?])
            })?.collect::<rusqlite::Result<Vec<_>>>()
        })?;
        assert_eq!(
            writes,
            [
                ["a", "v1", "6B00", "short key"],
                ["a", "v1", "6B6579", "last value"],
                ["a", "v2", "6B6579", "other context"],
                ["z", "v1", "6B6579", "last scope"],
            ]
        );
        let fresh = LfsCache::new(temp.path().to_owned());
        assert_eq!(fresh.get("a", "v1", b"key"), Some(b"last value".to_vec()));
        Ok(())
    }

    #[test]
    fn block_failure_rolls_back_records_and_retains_both_for_retry() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = LfsCache::new(temp.path().to_owned());
        cache.with_connection(|connection| {
            connection.execute_batch(
                "CREATE TEMP TRIGGER reject_block BEFORE INSERT ON blocks
                 BEGIN SELECT RAISE(ABORT, 'reject block'); END;",
            )
        })?;
        let mut batch = Batch::default();
        batch.put("objects", "v1", b"record", b"superseded".to_vec());
        batch.put(
            "objects",
            "v2",
            b"record",
            b"absent from other handle".to_vec(),
        );
        batch.put("objects", "v1", b"record", b"value".to_vec());
        let boolean_keys = [b"one".as_slice(), b"two".as_slice()];
        batch.put_repeated_bool("flags", "v1", boolean_keys, false)?;
        batch.put_repeated_bool("flags", "v1", [boolean_keys[1]], true)?;
        batch.block(b"block", b"contents".to_vec());
        assert!(cache.publish(batch).is_err());
        assert_eq!(
            cache.get("objects", "v1", b"record"),
            Some(b"value".to_vec())
        );
        assert_eq!(cache.read_block(b"block"), Some(b"contents".to_vec()));
        assert_eq!(cache.get("flags", "v1", b"two"), Some(b"true".to_vec()));
        let fresh = LfsCache::new(temp.path().to_owned());
        assert!(fresh.get("objects", "v1", b"record").is_none());
        assert!(fresh.read_block(b"block").is_none());
        assert!(fresh.get("flags", "v1", b"two").is_none());

        cache
            .with_connection(|connection| connection.execute_batch("DROP TRIGGER reject_block"))?;
        let mut retry = Batch::default();
        retry.put("objects", "v1", b"record", b"retry".to_vec());
        cache.publish(retry)?;
        let fresh = LfsCache::new(temp.path().to_owned());
        assert_eq!(
            fresh.get("objects", "v1", b"record"),
            Some(b"retry".to_vec())
        );
        assert_eq!(
            fresh.get("objects", "v2", b"record"),
            Some(b"absent from other handle".to_vec())
        );
        assert_eq!(fresh.read_block(b"block"), Some(b"contents".to_vec()));
        assert_eq!(fresh.get("flags", "v1", b"one"), Some(b"false".to_vec()));
        assert_eq!(fresh.get("flags", "v1", b"two"), Some(b"true".to_vec()));
        Ok(())
    }

    #[test]
    fn legacy_import_preserves_reachable_blocks_after_old_files_are_removed() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let legacy = crate::derived_data::DerivedDataStore::new(temp.path().to_owned());
        let block = legacy.write_block(b"pointer metadata")?;
        legacy
            .namespace::<crate::derived_data::DataId>("lfs-targets", "v1")?
            .put(b"key", block.clone())?;
        let store = crate::derived_data::DerivedDataStore::new_lfs(temp.path().to_owned());
        let values = store.namespace::<crate::derived_data::DataId>("lfs-targets", "v1")?;
        fs::remove_dir_all(temp.path().join("lfs-targets"))?;
        fs::remove_dir_all(temp.path().join("derived-data"))?;
        assert_eq!(values.get(b"key"), Some(block.clone()));
        assert_eq!(store.read_block(&block), Some(b"pointer metadata".to_vec()));
        Ok(())
    }

    #[test]
    fn batches_survive_reopen_and_do_not_overwrite_unrelated_rows() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let cache = LfsCache::new(temp.path().to_owned());
        let mut first = Batch::default();
        first.put("objects", "v1", b"a", b"one".to_vec());
        first.put("objects", "v1", b"b", b"two".to_vec());
        cache.publish(first)?;
        let cache = LfsCache::new(temp.path().to_owned());
        let mut next = Batch::default();
        next.put("objects", "v1", b"a", b"new".to_vec());
        cache.publish(next)?;
        let fresh = LfsCache::new(temp.path().to_owned());
        assert_eq!(fresh.get("objects", "v1", b"a"), Some(b"new".to_vec()));
        assert_eq!(fresh.get("objects", "v1", b"b"), Some(b"two".to_vec()));
        Ok(())
    }

    #[test]
    fn failed_publication_preserves_results_and_repository_is_not_recreated() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("repo");
        fs::create_dir(&path)?;
        let cache = LfsCache::new(path.clone());
        fs::remove_dir(&path)?;
        let mut batch = Batch::default();
        batch.put("objects", "v1", b"a", b"one".to_vec());
        assert!(cache.publish(batch).is_err());
        assert_eq!(cache.get("objects", "v1", b"a"), Some(b"one".to_vec()));
        assert!(!path.exists());
        Ok(())
    }
}
