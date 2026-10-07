// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Repository-owned metadata shared by the root and its managed modules.
//!
//! A batch collects changes without holding a SQLite write transaction during
//! filesystem scans. Default snapshots validate the global generation. Owned
//! repositories can allow unrelated record updates, checking affected keys before
//! preparation and publication. A failed or abandoned batch never publishes part
//! of a module's metadata.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use rusqlite::Connection;
use rusqlite::OpenFlags;
use rusqlite::OptionalExtension as _;
use rusqlite::TransactionBehavior;
use rusqlite::config::DbConfig;
use rusqlite::params;
use thiserror::Error;

const FORMAT: i64 = 2;
const RECORD_BATCH: usize = 64;
const OBJECT_PROJECTION_VALUE_LIMIT: usize = 64 * 1024;
const WAL_CHECKPOINT_PAGES: i32 = 1000;

/// A stable module or workspace identity, independent of paths and Git OIDs.
pub type Identity = [u8; 16];

/// Encoded keys and values returned by an indexed collection read.
pub type MetadataEntries = Vec<(Vec<u8>, Vec<u8>)>;

/// Small record values and collection guards in the request's original order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecordProjection {
    /// One optional value per requested point, in request order.
    pub values: Vec<Option<Vec<u8>>>,
    /// One existence result per guarded collection, in request order.
    pub collections_nonempty: Vec<bool>,
}

/// An owner's observation inputs, keyed by stable module identity.
pub type MetadataProjections = BTreeMap<Identity, RecordProjection>;

/// One immutable object in a complete owner export. Bytes and IDs are opaque.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExportedObject {
    /// Original repository-local module identity.
    pub module: Identity,
    /// Collection name, including kinds unknown to the importer.
    pub kind: String,
    /// Original immutable object key.
    pub key: Vec<u8>,
    /// Original encoded contents.
    pub value: Vec<u8>,
}

/// One mutable record, retaining its original module and workspace namespace.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExportedRecord {
    /// Original repository-local module identity.
    pub module: Identity,
    /// Original workspace identity, or ROOT for a repository-wide record.
    pub workspace: Identity,
    /// Collection name, including kinds unknown to the importer.
    pub kind: String,
    /// Original record key.
    pub key: Vec<u8>,
    /// Original encoded contents.
    pub value: Vec<u8>,
}

/// Logical published state captured at one generation for owner adoption.
/// Concurrency guards and derived deletion tombstones are not application data.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MetadataExport {
    /// Source generation shared by every exported value.
    pub generation: i64,
    /// All immutable objects, ordered by module, kind and key.
    pub objects: Vec<ExportedObject>,
    /// All current records, ordered by module, workspace, kind and key.
    pub records: Vec<ExportedRecord>,
}

/// Identity reserved for the owning repository or repository-wide records.
pub const ROOT: Identity = [0; 16];

/// Failure to read, prepare, or atomically publish repository metadata.
#[derive(Debug, Error)]
pub enum MetadataError {
    /// The authoritative database path could not be resolved.
    #[error("Metadata database path: {0}")]
    File(#[from] std::io::Error),
    /// The database could not be accessed.
    #[error("Metadata database: {0}")]
    Database(#[from] rusqlite::Error),
    /// The database uses an unsupported format.
    #[error("Unsupported metadata database version {0}")]
    Version(i64),
    /// Another writer committed after the batch started.
    #[error("Repository metadata changed while preparing this operation")]
    ConcurrentWrite,
    /// Two immutable objects have the same identity but different bytes.
    #[error("Conflicting immutable metadata object")]
    ObjectCollision,
    /// The connection was deliberately opened without write access.
    #[error("Repository metadata was opened read-only")]
    ReadOnly,
    /// A consumer tried to write outside the owner's preparation phase.
    #[error("Metadata operation is not in the required preparation phase")]
    OperationState,
    /// A filesystem operation must be recovered before another writer may publish.
    #[error("Repository has an unfinished filesystem operation")]
    RecoveryRequired,
    /// The requested recovery no longer identifies the pending preparation.
    #[error("Filesystem preparation changed or no longer exists")]
    PreparationChanged,
}

/// The single authoritative metadata database of an owning repository.
#[derive(Clone)]
pub struct MetadataStore {
    path: PathBuf,
    connection: Arc<Mutex<Connection>>,
    writable: bool,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ObjectKey {
    module: Identity,
    kind: String,
    key: Vec<u8>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct RecordKey {
    module: Identity,
    workspace: Identity,
    kind: String,
    key: Vec<u8>,
}

/// An optimistic read snapshot. Mutable reads validate their generation or key
/// revisions; immutable objects remain readable across sibling publications.
#[derive(Clone)]
pub struct MetadataSnapshot {
    store: MetadataStore,
    generation: i64,
    scoped_concurrency: bool,
}

/// Unpublished metadata changes for all modules participating in an operation.
pub struct MetadataBatch {
    snapshot: MetadataSnapshot,
    objects: BTreeMap<ObjectKey, Option<Vec<u8>>>,
    records: BTreeMap<RecordKey, Option<Vec<u8>>>,
    preparation: Option<Identity>,
}

/// Durable, unpublished intent for a filesystem operation owned by the root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingPreparation {
    /// Identifies this preparation across process interruption.
    pub token: Identity,
    /// Generation of the still-published metadata.
    pub generation: i64,
    /// Owner-defined, versioned recovery instructions.
    pub intent: Vec<u8>,
}

/// Coordinates publication; module consumers receive scopes without commit access.
pub struct MetadataSession {
    store: MetadataStore,
    state: Arc<Mutex<SessionState>>,
    lazy_preparation: bool,
    scoped_concurrency: bool,
    filesystem_lock: Mutex<std::sync::Weak<crate::lock::FileLock>>,
}

/// Module/workspace access to a session, without independent publication rights.
#[derive(Clone)]
pub struct MetadataScope {
    state: Arc<Mutex<SessionState>>,
    module: Identity,
    workspace: Identity,
}

/// A bounded set of published immutable objects, with live session checks.
/// Missing objects and unpublished values are never cached.
/// Oversized values remain on the ordinary point-read path.
pub struct ObjectProjection {
    scope: MetadataScope,
    kind: String,
    generation: i64,
    values: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl ObjectProjection {
    /// Reads through current pending changes before consulting the projection.
    pub fn object(
        &self,
        scope: &MetadataScope,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, MetadataError> {
        if self.scope.module != scope.module || !Arc::ptr_eq(&self.scope.state, &scope.state) {
            return scope.object(&self.kind, key);
        }
        let state = scope.state.lock().unwrap();
        let snapshot = match &*state {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => snapshot,
            SessionState::Preparing(batch) => {
                let identity = ObjectKey {
                    module: scope.module,
                    kind: self.kind.clone(),
                    key: key.to_vec(),
                };
                if let Some(value) = batch.objects.get(&identity) {
                    return Ok(value.clone());
                }
                &batch.snapshot
            }
            SessionState::Closed => return Err(MetadataError::OperationState),
        };
        if snapshot.generation == self.generation
            && let Some(value) = self.values.get(key)
        {
            return Ok(Some(value.clone()));
        }
        snapshot.object(scope.module, &self.kind, key)
    }
}

impl std::fmt::Debug for MetadataScope {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MetadataScope")
            .field("module", &self.module)
            .field("workspace", &self.workspace)
            .finish_non_exhaustive()
    }
}

enum SessionState {
    Reading(MetadataSnapshot),
    Ready(MetadataSnapshot),
    Preparing(MetadataBatch),
    Closed,
}

impl SessionState {
    fn preparing(&mut self) -> Result<&mut MetadataBatch, MetadataError> {
        if let Self::Ready(snapshot) = self {
            *self = Self::Preparing(MetadataBatch {
                snapshot: snapshot.clone(),
                objects: BTreeMap::new(),
                records: BTreeMap::new(),
                preparation: None,
            });
        }
        match self {
            Self::Preparing(batch) => Ok(batch),
            _ => Err(MetadataError::OperationState),
        }
    }
}

impl MetadataStore {
    /// Initializes an already-created, empty SQLite database.
    ///
    /// The caller publishes the database together with its WAL sidecars. Existing
    /// schemas are rejected rather than overwritten; opening a store uses `load`.
    pub fn initialize(path: &Path) -> Result<Self, MetadataError> {
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        let existing_tables: i64 = connection.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
            [],
            |row| row.get(0),
        )?;
        if existing_tables != 0 {
            return Err(rusqlite::Error::InvalidQuery.into());
        }
        connection.pragma_update(None, "journal_mode", "WAL")?;
        configure(&connection, true)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute_batch(
            "CREATE TABLE metadata_owner (
                id INTEGER PRIMARY KEY CHECK(id=1),
                generation INTEGER NOT NULL CHECK(generation>=0)
            );
            INSERT INTO metadata_owner VALUES(1,0);
            CREATE TABLE metadata_objects (
                module BLOB NOT NULL CHECK(length(module)=16),
                kind TEXT NOT NULL,
                key BLOB NOT NULL,
                value BLOB NOT NULL,
                PRIMARY KEY(module,kind,key)
            ) WITHOUT ROWID;
            CREATE TABLE metadata_records (
                module BLOB NOT NULL CHECK(length(module)=16),
                workspace BLOB NOT NULL CHECK(length(workspace)=16),
                kind TEXT NOT NULL,
                key BLOB NOT NULL,
                value BLOB NOT NULL,
                generation INTEGER NOT NULL,
                PRIMARY KEY(module,workspace,kind,key)
            ) WITHOUT ROWID;
            CREATE TABLE metadata_record_deletions (
                module BLOB NOT NULL CHECK(length(module)=16),
                workspace BLOB NOT NULL CHECK(length(workspace)=16),
                kind TEXT NOT NULL,
                key BLOB NOT NULL,
                generation INTEGER NOT NULL,
                PRIMARY KEY(module,workspace,kind,key)
            ) WITHOUT ROWID;
            CREATE TABLE metadata_record_revisions (
                module BLOB NOT NULL CHECK(length(module)=16),
                workspace BLOB NOT NULL CHECK(length(workspace)=16),
                kind TEXT NOT NULL,
                generation INTEGER NOT NULL,
                PRIMARY KEY(module,workspace,kind)
            ) WITHOUT ROWID;
            CREATE TABLE metadata_preparation (
                id INTEGER PRIMARY KEY CHECK(id=1),
                token BLOB NOT NULL CHECK(length(token)=16),
                generation INTEGER NOT NULL,
                intent BLOB NOT NULL
            );
            CREATE TABLE metadata_prepared_objects (
                module BLOB NOT NULL CHECK(length(module)=16),
                kind TEXT NOT NULL,
                key BLOB NOT NULL,
                value BLOB,
                PRIMARY KEY(module,kind,key)
            ) WITHOUT ROWID;
            CREATE TABLE metadata_prepared_records (
                module BLOB NOT NULL CHECK(length(module)=16),
                workspace BLOB NOT NULL CHECK(length(workspace)=16),
                kind TEXT NOT NULL,
                key BLOB NOT NULL,
                value BLOB,
                PRIMARY KEY(module,workspace,kind,key)
            ) WITHOUT ROWID;
            ",
        )?;
        transaction.pragma_update(None, "user_version", FORMAT)?;
        transaction.commit()?;

        Ok(Self {
            path: std::fs::canonicalize(path)?,
            connection: Arc::new(Mutex::new(connection)),
            writable: true,
        })
    }

    /// Opens an existing store, upgrading supported writable metadata schemas.
    pub fn load(path: &Path, writable: bool) -> Result<Self, MetadataError> {
        let flags = if writable {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let mut connection = Connection::open_with_flags(path, flags)?;
        let mut version = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version == 1 && writable {
            configure(&connection, writable)?;
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if transaction.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?
                == 1
            {
                let next = generation(&transaction)?
                    .checked_add(1)
                    .ok_or(MetadataError::ConcurrentWrite)?;
                transaction.execute_batch("ALTER TABLE metadata_records ADD COLUMN generation INTEGER NOT NULL DEFAULT 0;
                    CREATE TABLE metadata_record_deletions (
                        module BLOB NOT NULL CHECK(length(module)=16), workspace BLOB NOT NULL CHECK(length(workspace)=16),
                        kind TEXT NOT NULL, key BLOB NOT NULL, generation INTEGER NOT NULL,
                        PRIMARY KEY(module,workspace,kind,key)
                    ) WITHOUT ROWID;")?;
                transaction
                    .execute("UPDATE metadata_owner SET generation=?1 WHERE id=1", [next])?;
                transaction.execute(
                    "UPDATE metadata_preparation SET generation=?1 WHERE id=1",
                    [next],
                )?;
                transaction.pragma_update(None, "user_version", FORMAT)?;
            }
            transaction.commit()?;
            version = connection.pragma_query_value(None, "user_version", |row| row.get(0))?;
        }
        if version != FORMAT {
            return Err(MetadataError::Version(version));
        }
        generation(&connection)?;
        configure(&connection, writable)?;

        Ok(Self {
            path: std::fs::canonicalize(path)?,
            connection: Arc::new(Mutex::new(connection)),
            writable,
        })
    }

    /// Reads recovery intent from supported schemas without upgrading metadata.
    pub fn inspect_preparation(path: &Path) -> Result<Option<PendingPreparation>, MetadataError> {
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        configure(&connection, false)?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let version: i64 =
            transaction.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if !matches!(version, 1 | FORMAT) {
            return Err(MetadataError::Version(version));
        }
        generation(&transaction)?;
        let pending = pending_preparation(&transaction)?;
        transaction.commit()?;
        Ok(pending)
    }

    /// Captures the generation used to validate subsequent reads and publication.
    pub fn snapshot(&self) -> Result<MetadataSnapshot, MetadataError> {
        let connection = self.connection.lock().unwrap();
        Ok(MetadataSnapshot {
            store: self.clone(),
            generation: generation(&connection)?,
            scoped_concurrency: false,
        })
    }

    /// Whether this handle permits preparing writes, independently of file permissions.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Starts a batch without opening a long-lived database transaction.
    pub fn batch(&self) -> Result<MetadataBatch, MetadataError> {
        if !self.writable {
            return Err(MetadataError::ReadOnly);
        }
        Ok(MetadataBatch {
            snapshot: self.snapshot()?,
            objects: BTreeMap::new(),
            records: BTreeMap::new(),
            preparation: None,
        })
    }

    /// Opens an owner-controlled session shared by all participating backends.
    pub fn session(&self) -> Result<MetadataSession, MetadataError> {
        Ok(MetadataSession {
            store: self.clone(),
            state: Arc::new(Mutex::new(SessionState::Reading(self.snapshot()?))),
            lazy_preparation: false,
            scoped_concurrency: false,
            filesystem_lock: Mutex::new(std::sync::Weak::new()),
        })
    }

    /// Reads an interrupted root operation without publishing its prepared data.
    pub fn pending_preparation(&self) -> Result<Option<PendingPreparation>, MetadataError> {
        pending_preparation(&self.connection.lock().unwrap())
    }
}

impl MetadataSession {
    /// Reads bounded observation inputs without expanding guarded collections.
    /// Staged point values are visible. Pending structural collection changes
    /// cannot certify a reusable snapshot and require the complete read path.
    pub fn project_records(
        &self,
        modules: &[Identity],
        workspace: Identity,
        points: &[(&str, &[u8])],
        collections: &[&str],
    ) -> Result<MetadataProjections, MetadataError> {
        let state = self.state.lock().unwrap();
        let (snapshot, pending) = match &*state {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => (snapshot, None),
            SessionState::Preparing(batch) => (&batch.snapshot, Some(&batch.records)),
            SessionState::Closed => return Err(MetadataError::OperationState),
        };
        if let Some(pending) = pending {
            for module in modules {
                for kind in collections {
                    let start = RecordKey {
                        module: *module,
                        workspace,
                        kind: (*kind).to_owned(),
                        key: Vec::new(),
                    };
                    if pending.range(start..).next().is_some_and(|(key, _)| {
                        key.module == *module && key.workspace == workspace && key.kind == *kind
                    }) {
                        return Err(MetadataError::OperationState);
                    }
                }
            }
        }

        let mut projected = snapshot.project_records(modules, workspace, points, collections)?;
        if let Some(pending) = pending {
            for (module, projection) in &mut projected {
                for ((kind, key), value) in points.iter().zip(&mut projection.values) {
                    let identity = RecordKey {
                        module: *module,
                        workspace,
                        kind: (*kind).to_owned(),
                        key: key.to_vec(),
                    };
                    if let Some(staged) = pending.get(&identity) {
                        *value = staged.clone();
                    }
                }
            }
        }

        Ok(projected)
    }

    /// Refreshes a read-only preparation boundary after waiting for another root
    /// filesystem operation. Never discards or rebases provisional writes.
    pub fn refresh_read_view(&self) -> Result<(), MetadataError> {
        let mut state = self.state.lock().unwrap();
        if !matches!(&*state, SessionState::Reading(_) | SessionState::Ready(_)) {
            return Err(MetadataError::OperationState);
        }
        let mut snapshot = self.store.snapshot()?;
        snapshot.scoped_concurrency = self.scoped_concurrency;
        *state = if self.lazy_preparation {
            SessionState::Ready(snapshot)
        } else {
            SessionState::Reading(snapshot)
        };
        Ok(())
    }

    /// Allows disjoint records to publish after unrelated owner generations.
    /// Every conflicting key is still checked before preparation or publication.
    pub fn enable_scoped_concurrency(&mut self) -> Result<(), MetadataError> {
        let mut state = self.state.lock().unwrap();
        let (SessionState::Reading(snapshot) | SessionState::Ready(snapshot)) = &mut *state else {
            return Err(MetadataError::OperationState);
        };
        snapshot.scoped_concurrency = true;
        self.scoped_concurrency = true;
        Ok(())
    }

    /// Shares the owner's filesystem lock with its own publication controller.
    /// The weak cache permits reentry without extending the critical section.
    pub fn lock_filesystem(&self) -> Result<Arc<crate::lock::FileLock>, MetadataError> {
        let mut cached = self.filesystem_lock.lock().unwrap();
        if let Some(lock) = cached.upgrade() {
            return Ok(lock);
        }
        let lock = Arc::new(
            crate::lock::FileLock::lock(
                self.store
                    .path
                    .parent()
                    .unwrap()
                    .join("managed-filesystem.lock"),
            )
            .map_err(std::io::Error::other)?,
        );
        *cached = Arc::downgrade(&lock);
        Ok(lock)
    }

    /// Inspects durable recovery state without exposing the store to consumers.
    pub fn pending_preparation(&self) -> Result<Option<PendingPreparation>, MetadataError> {
        self.store.pending_preparation()
    }

    /// Authorizes scopes to start staging on their first write. Only the owner
    /// controller can enable this; scope handles still cannot publish anything.
    pub fn enable_lazy_preparation(&mut self) -> Result<(), MetadataError> {
        if !self.store.writable {
            return Err(MetadataError::ReadOnly);
        }
        let mut state = self.state.lock().unwrap();
        let SessionState::Reading(snapshot) = &*state else {
            return Err(MetadataError::OperationState);
        };
        *state = SessionState::Ready(snapshot.clone());
        self.lazy_preparation = true;
        Ok(())
    }

    /// Reports whether the owner has staged changes that require publication.
    pub fn has_pending_changes(&self) -> bool {
        matches!(&*self.state.lock().unwrap(), SessionState::Preparing(batch)
            if !batch.objects.is_empty() || !batch.records.is_empty() || batch.preparation.is_some())
    }

    /// Returns a module's access to this session. This never creates a database.
    pub fn scope(&self, module: Identity, workspace: Identity) -> MetadataScope {
        MetadataScope {
            state: self.state.clone(),
            module,
            workspace,
        }
    }

    /// Stages removal of a retired module's objects and all workspace records.
    /// The owner must first prove the module unreachable and hold its maintenance
    /// lock. Registry references in ROOT remain the caller's responsibility.
    /// The batch uses global generation validation so concurrent inserts cannot
    /// escape the inventory. Filesystem preparation persists these deletions.
    pub fn remove_module(&self, module: Identity) -> Result<(), MetadataError> {
        if module == ROOT {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Cannot retire root metadata",
            ).into());
        }
        self.state.lock().unwrap().preparing()?.remove_module(module)
    }

    /// Starts staging from the same generation the repository was loaded from.
    pub fn begin(&self) -> Result<(), MetadataError> {
        if !self.store.writable {
            return Err(MetadataError::ReadOnly);
        }
        let mut state = self.state.lock().unwrap();
        let (SessionState::Reading(snapshot) | SessionState::Ready(snapshot)) = &*state else {
            return Err(MetadataError::OperationState);
        };
        let current = self.store.snapshot()?;
        if !self.scoped_concurrency && current.generation != snapshot.generation {
            return Err(MetadataError::ConcurrentWrite);
        }
        *state = SessionState::Preparing(MetadataBatch {
            snapshot: snapshot.clone(),
            objects: BTreeMap::new(),
            records: BTreeMap::new(),
            preparation: None,
        });
        Ok(())
    }

    /// Publishes all participating modules in a single database transaction.
    /// On failure the session closes, preventing use of provisional state.
    pub fn commit(&self) -> Result<i64, MetadataError> {
        let _filesystem = self
            .scoped_concurrency
            .then(|| self.lock_filesystem())
            .transpose()?;
        let mut state = self.state.lock().unwrap();
        if !matches!(&*state, SessionState::Preparing(_)) {
            return Err(MetadataError::OperationState);
        }
        let SessionState::Preparing(batch) = std::mem::replace(&mut *state, SessionState::Closed)
        else {
            unreachable!();
        };
        let generation = batch.commit()?;
        let snapshot = MetadataSnapshot {
            store: self.store.clone(),
            generation,
            scoped_concurrency: self.scoped_concurrency,
        };
        *state = if self.lazy_preparation {
            SessionState::Ready(snapshot)
        } else {
            SessionState::Reading(snapshot)
        };
        Ok(generation)
    }

    /// Let SQLite checkpoint on the final close after a bulk write. Reopening a
    /// large retained WAL in each new CLI process rebuilds the WAL index. SQLite
    /// defers cleanup if another connection is still using the database.
    pub fn checkpoint_on_close_after_bulk_write(&self) -> Result<(), MetadataError> {
        if self.store.writable {
            self.store
                .connection
                .lock()
                .unwrap()
                .set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)?;
        }
        Ok(())
    }

    /// Durably saves unpublished metadata and recovery intent BEFORE filesystem
    /// changes. No published heads or checkout state change. Other writers cannot
    /// publish until this preparation is recovered and committed. Repeated calls
    /// replace this owner's checkpoint, retaining the same token.
    pub fn prepare_filesystem(&self, intent: &[u8]) -> Result<Identity, MetadataError> {
        let mut state = self.state.lock().unwrap();
        let batch = state.preparing()?;
        batch.checkpoint(intent)
    }

    /// Restores an interrupted operation into this owner session. The caller must
    /// hold the repository's exclusive filesystem-operation lock while recovering
    /// and replaying the intent; the token is an identity, not a process lock.
    pub fn resume_preparation(&self, token: Identity) -> Result<Vec<u8>, MetadataError> {
        if !self.store.writable {
            return Err(MetadataError::ReadOnly);
        }
        let mut state = self.state.lock().unwrap();
        if !matches!(&*state, SessionState::Reading(_) | SessionState::Ready(_)) {
            return Err(MetadataError::OperationState);
        }
        let mut connection = self.store.connection.lock().unwrap();
        let transaction = connection.transaction()?;
        let pending =
            pending_preparation(&transaction)?.ok_or(MetadataError::PreparationChanged)?;
        if pending.token != token {
            return Err(MetadataError::PreparationChanged);
        }
        if generation(&transaction)? != pending.generation {
            return Err(MetadataError::ConcurrentWrite);
        }
        let mut batch = MetadataBatch {
            snapshot: MetadataSnapshot {
                store: self.store.clone(),
                generation: pending.generation,
                scoped_concurrency: self.scoped_concurrency,
            },
            objects: BTreeMap::new(),
            records: BTreeMap::new(),
            preparation: Some(token),
        };
        {
            let mut statement = transaction
                .prepare("SELECT module,kind,key,value FROM metadata_prepared_objects")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                batch.objects.insert(
                    ObjectKey {
                        module: row.get(0)?,
                        kind: row.get(1)?,
                        key: row.get(2)?,
                    },
                    row.get(3)?,
                );
            }
        }
        {
            let mut statement = transaction
                .prepare("SELECT module,workspace,kind,key,value FROM metadata_prepared_records")?;
            let mut rows = statement.query([])?;
            while let Some(row) = rows.next()? {
                batch.records.insert(
                    RecordKey {
                        module: row.get(0)?,
                        workspace: row.get(1)?,
                        kind: row.get(2)?,
                        key: row.get(3)?,
                    },
                    row.get(4)?,
                );
            }
        }
        transaction.rollback()?;
        *state = SessionState::Preparing(batch);

        Ok(pending.intent)
    }

    /// Exports published source state while this session owns durable preparation.
    /// The caller holds the filesystem lock through recovery and source handoff.
    /// Staged rows are excluded; unrelated sessions cannot bypass the recovery gate.
    pub fn export_prepared(&self) -> Result<MetadataExport, MetadataError> {
        let state = self.state.lock().unwrap();
        let SessionState::Preparing(batch) = &*state else {
            return Err(MetadataError::OperationState);
        };
        let token = batch.preparation.ok_or(MetadataError::OperationState)?;
        batch.snapshot.export_with_preparation(Some(token))
    }

    /// Discards every pending module update and restores the starting read view.
    pub fn abort(&self) {
        let mut state = self.state.lock().unwrap();
        let previous = std::mem::replace(&mut *state, SessionState::Closed);
        *state = match previous {
            // Files may already have changed. Keep the durable preparation and
            // require explicit recovery, rather than treating this as a rollback.
            SessionState::Preparing(batch) if batch.preparation.is_some() => SessionState::Closed,
            SessionState::Preparing(batch) if self.lazy_preparation => {
                SessionState::Ready(batch.snapshot)
            }
            SessionState::Preparing(batch) => SessionState::Reading(batch.snapshot),
            other => other,
        };
    }
}

impl Drop for MetadataSession {
    fn drop(&mut self) {
        // Scope handles can outlive a CLI helper; none may retain provisional data.
        *self.state.lock().unwrap() = SessionState::Closed;

        // A new CLI process can rebuild the WAL index even for frames already
        // copied to the database. Check the live frame count once per owner,
        // including clean commands after another writer left a long log.
        // NOOP only observes the log. The file itself can be much larger
        // after SQLite restarts the log and reuses its allocation.
        if self.store.writable
            && let Ok(connection) = self.store.connection.try_lock()
            && let Ok(frames) =
                connection.query_row("PRAGMA main.wal_checkpoint(NOOP)", [], |row| {
                    row.get::<_, i32>(1)
                })
            && frames >= WAL_CHECKPOINT_PAGES
        {
            // SQLite only checkpoints on final close if no reader remains.
            // Maintenance must not turn a committed operation into a failure.
            if let Err(err) =
                connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)
            {
                tracing::debug!(%err, "Could not enable a final metadata checkpoint");
            }
        }
    }
}

impl MetadataScope {
    /// Whether two consumers belong to the same in-process publication owner.
    pub fn shares_owner_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }

    /// The owning database, for cache clients that share its physical storage.
    pub fn database_path(&self) -> Result<PathBuf, MetadataError> {
        match &*self.state.lock().unwrap() {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => {
                Ok(snapshot.store.path.clone())
            }
            SessionState::Preparing(batch) => Ok(batch.snapshot.store.path.clone()),
            SessionState::Closed => Err(MetadataError::OperationState),
        }
    }

    /// Stable module identity for namespacing optional derived data.
    pub fn module_id(&self) -> Identity {
        self.module
    }

    /// Stable owner-workspace identity, independent of directory placement.
    pub fn workspace_id(&self) -> Identity {
        self.workspace
    }

    /// Returns a collection revision suitable for validating derived caches.
    /// Sibling module and workspace commits do not change this revision.
    /// Pending writes to this collection cannot certify a published cache.
    pub fn record_revision(&self, kind: &str) -> Result<i64, MetadataError> {
        match &*self.state.lock().unwrap() {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => {
                snapshot.record_revision(self.module, self.workspace, kind)
            }
            SessionState::Preparing(batch) => {
                let start = RecordKey {
                    module: self.module,
                    workspace: self.workspace,
                    kind: kind.to_owned(),
                    key: Vec::new(),
                };
                if batch.records.range(start..).next().is_some_and(|(key, _)| {
                    key.module == self.module && key.workspace == self.workspace && key.kind == kind
                }) {
                    return Err(MetadataError::OperationState);
                }
                batch
                    .snapshot
                    .record_revision(self.module, self.workspace, kind)
            }
            SessionState::Closed => Err(MetadataError::OperationState),
        }
    }

    /// Reads a collection in one indexed query, avoiding per-file database reads.
    pub fn records(&self, kind: &str, prefix: &[u8]) -> Result<MetadataEntries, MetadataError> {
        match &*self.state.lock().unwrap() {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => {
                snapshot.records(self.module, self.workspace, kind, prefix)
            }
            SessionState::Preparing(batch) => {
                batch.records(self.module, self.workspace, kind, prefix)
            }
            SessionState::Closed => Err(MetadataError::OperationState),
        }
    }

    /// Reads immutable metadata, including the owner's pending writes.
    pub fn object(&self, kind: &str, key: &[u8]) -> Result<Option<Vec<u8>>, MetadataError> {
        match &*self.state.lock().unwrap() {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => {
                snapshot.object(self.module, kind, key)
            }
            SessionState::Preparing(batch) => batch.object(self.module, kind, key),
            SessionState::Closed => Err(MetadataError::OperationState),
        }
    }

    /// Prefetches only the requested published immutable objects.
    /// The returned projection resolves pending changes at lookup time, so an
    /// aborted preparation cannot leave unpublished values in the cache.
    pub fn project_objects(
        &self,
        kind: &str,
        keys: &[&[u8]],
    ) -> Result<ObjectProjection, MetadataError> {
        let state = self.state.lock().unwrap();
        let (snapshot, pending) = match &*state {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => (snapshot, None),
            SessionState::Preparing(batch) => (&batch.snapshot, Some(&batch.objects)),
            SessionState::Closed => return Err(MetadataError::OperationState),
        };
        let keys = keys
            .iter()
            .copied()
            .filter(|key| {
                pending.is_none_or(|pending| {
                    !pending.contains_key(&ObjectKey {
                        module: self.module,
                        kind: kind.to_owned(),
                        key: key.to_vec(),
                    })
                })
            })
            .collect::<Vec<_>>();
        Ok(ObjectProjection {
            scope: self.clone(),
            kind: kind.to_owned(),
            generation: snapshot.generation,
            values: snapshot.object_values(self.module, kind, &keys)?,
        })
    }

    /// Reads working-copy metadata, including the owner's pending writes.
    pub fn record(&self, kind: &str, key: &[u8]) -> Result<Option<Vec<u8>>, MetadataError> {
        match &*self.state.lock().unwrap() {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => {
                snapshot.record(self.module, self.workspace, kind, key)
            }
            SessionState::Preparing(batch) => batch.record(self.module, self.workspace, kind, key),
            SessionState::Closed => Err(MetadataError::OperationState),
        }
    }

    /// Reads scoped objects in one query, including the owner's pending writes.
    pub fn objects(&self, kind: &str, prefix: &[u8]) -> Result<MetadataEntries, MetadataError> {
        match &*self.state.lock().unwrap() {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => {
                snapshot.objects(self.module, kind, prefix)
            }
            SessionState::Preparing(batch) => batch.objects(self.module, kind, prefix),
            SessionState::Closed => Err(MetadataError::OperationState),
        }
    }

    /// Lists scoped object keys, including the owner's pending writes.
    pub fn object_keys(&self, kind: &str, prefix: &[u8]) -> Result<Vec<Vec<u8>>, MetadataError> {
        match &*self.state.lock().unwrap() {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => {
                snapshot.object_keys(self.module, kind, prefix)
            }
            SessionState::Preparing(batch) => batch.object_keys(self.module, kind, prefix),
            SessionState::Closed => Err(MetadataError::OperationState),
        }
    }

    /// Lists scoped working-copy record keys, including pending deletions.
    pub fn record_keys(&self, kind: &str, prefix: &[u8]) -> Result<Vec<Vec<u8>>, MetadataError> {
        match &*self.state.lock().unwrap() {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => {
                snapshot.record_keys(self.module, self.workspace, kind, prefix)
            }
            SessionState::Preparing(batch) => {
                batch.record_keys(self.module, self.workspace, kind, prefix)
            }
            SessionState::Closed => Err(MetadataError::OperationState),
        }
    }

    /// Reads the current committed projection plus this owner's pending changes.
    /// External Git refs use this to reconcile concurrent fetches; working-copy
    /// baselines must continue using the normal snapshot reads.
    pub fn latest_records(
        &self,
        kind: &str,
        prefix: &[u8],
    ) -> Result<MetadataEntries, MetadataError> {
        let state = self.state.lock().unwrap();
        let (snapshot, pending) = match &*state {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => (snapshot, None),
            SessionState::Preparing(batch) => (&batch.snapshot, Some(&batch.records)),
            SessionState::Closed => return Err(MetadataError::OperationState),
        };
        let connection = snapshot.store.connection.lock().unwrap();
        let records = read_records(&connection, self.module, self.workspace, kind, prefix)?;
        Ok(if let Some(pending) = pending {
            merge_records(pending, self.module, self.workspace, kind, prefix, records)
        } else {
            records
        })
    }

    /// Checks a shared projection without expanding its full collection.
    pub fn has_latest_records(&self, kind: &str) -> Result<bool, MetadataError> {
        let state = self.state.lock().unwrap();
        let (snapshot, pending) = match &*state {
            SessionState::Reading(snapshot) | SessionState::Ready(snapshot) => (snapshot, None),
            SessionState::Preparing(batch) => (&batch.snapshot, Some(&batch.records)),
            SessionState::Closed => return Err(MetadataError::OperationState),
        };
        let mut deleted = false;
        if let Some(pending) = pending {
            let start = RecordKey {
                module: self.module,
                workspace: self.workspace,
                kind: kind.to_owned(),
                key: Vec::new(),
            };
            for (key, value) in pending.range(start..) {
                if key.module != self.module || key.workspace != self.workspace || key.kind != kind
                {
                    break;
                }
                if value.is_some() {
                    return Ok(true);
                }
                deleted = true;
            }
        }
        let connection = snapshot.store.connection.lock().unwrap();
        if deleted {
            let records = read_records(&connection, self.module, self.workspace, kind, b"")?;
            return Ok(!merge_records(
                pending.unwrap(),
                self.module,
                self.workspace,
                kind,
                b"",
                records,
            )
            .is_empty());
        }
        Ok(connection
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM metadata_records
            WHERE module=?1 AND workspace=?2 AND kind=?3)",
            )?
            .query_row(
                params![self.module.as_slice(), self.workspace.as_slice(), kind],
                |row| row.get(0),
            )?)
    }

    /// Stages an immutable object without publishing an independent transaction.
    pub fn insert_object(
        &self,
        kind: &str,
        key: &[u8],
        value: Vec<u8>,
    ) -> Result<(), MetadataError> {
        self.state
            .lock()
            .unwrap()
            .preparing()?
            .insert_object(self.module, kind, key, value)
    }

    /// Stages removal of an unreachable object during owner-controlled GC.
    pub fn remove_object(&self, kind: &str, key: &[u8]) -> Result<(), MetadataError> {
        self.state
            .lock()
            .unwrap()
            .preparing()?
            .remove_object(self.module, kind, key);
        Ok(())
    }

    /// Stages a working-copy update or deletion without publishing independently.
    pub fn set_record(
        &self,
        kind: &str,
        key: &[u8],
        value: Option<Vec<u8>>,
    ) -> Result<(), MetadataError> {
        self.state.lock().unwrap().preparing()?.set_record(
            self.module,
            self.workspace,
            kind,
            key,
            value,
        );
        Ok(())
    }
}

impl MetadataSnapshot {
    fn project_records(
        &self,
        modules: &[Identity],
        workspace: Identity,
        points: &[(&str, &[u8])],
        collections: &[&str],
    ) -> Result<MetadataProjections, MetadataError> {
        use rusqlite::types::Type;
        use rusqlite::types::ValueRef;

        let connection = self.store.connection.lock().unwrap();
        let mut projected = BTreeMap::new();
        // Bound the statement size even when a workspace has thousands of modules.
        for modules in modules.chunks(64) {
            let mut parameters = vec![ValueRef::Blob(workspace.as_slice())];
            let requested = modules
                .iter()
                .map(|module| {
                    parameters.push(ValueRef::Blob(module.as_slice()));
                    format!("(?{})", parameters.len())
                })
                .collect::<Vec<_>>()
                .join(",");
            let mut columns = Vec::new();
            let mut kinds = Vec::new();
            for (kind, key) in points {
                parameters.push(ValueRef::Text(kind.as_bytes()));
                let kind_parameter = parameters.len();
                kinds.push(format!("?{kind_parameter}"));
                parameters.push(ValueRef::Blob(key));
                columns.push(format!(
                    "(SELECT r.value FROM metadata_records r WHERE r.module=requested.module
                     AND r.workspace=?1 AND r.kind=?{kind_parameter} AND r.key=?{})",
                    parameters.len()
                ));
            }

            for kind in collections {
                parameters.push(ValueRef::Text(kind.as_bytes()));
                let kind_parameter = parameters.len();
                kinds.push(format!("?{kind_parameter}"));
                columns.push(format!(
                    "EXISTS(SELECT 1 FROM metadata_records r WHERE r.module=requested.module
                     AND r.workspace=?1 AND r.kind=?{kind_parameter})"
                ));
            }

            // An unchanged owner generation certifies every requested namespace.
            // Only scoped reads after an owner change need individual revisions.
            columns.push(if kinds.is_empty() || !self.scoped_concurrency {
                "0".to_owned()
            } else {
                parameters.push(ValueRef::Integer(self.generation));
                format!(
                    "CASE WHEN (SELECT generation FROM metadata_owner WHERE id=1)=?{}
                     THEN 0 ELSE
                     (SELECT COALESCE(MAX(v.generation),0) FROM metadata_record_revisions v
                     WHERE v.module=requested.module AND v.workspace=?1 AND v.kind IN ({})) END",
                    parameters.len(),
                    kinds.join(",")
                )
            });
            columns.push("(SELECT generation FROM metadata_owner WHERE id=1)".to_owned());
            let sql = format!(
                "WITH requested(module) AS (VALUES {requested})
                 SELECT requested.module,{} FROM requested",
                columns.join(",")
            );
            let mut statement = connection.prepare_cached(&sql)?;
            let parameters = parameters
                .into_iter()
                .map(rusqlite::types::ToSqlOutput::Borrowed);
            let mut rows = statement.query(rusqlite::params_from_iter(parameters))?;
            while let Some(row) = rows.next()? {
                let module_bytes: Vec<u8> = row.get(0)?;
                let module: Identity = module_bytes.as_slice().try_into().map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(0, Type::Blob, Box::new(error))
                })?;
                let revision: i64 = row.get(1 + points.len() + collections.len())?;
                let current: i64 = row.get(2 + points.len() + collections.len())?;
                if (self.scoped_concurrency && revision > self.generation)
                    || (!self.scoped_concurrency && current != self.generation)
                {
                    return Err(MetadataError::ConcurrentWrite);
                }

                let values = (0..points.len())
                    .map(|index| row.get(1 + index))
                    .collect::<Result<_, _>>()?;
                let collections_nonempty = (0..collections.len())
                    .map(|index| row.get(1 + points.len() + index))
                    .collect::<Result<_, _>>()?;
                projected.insert(
                    module,
                    RecordProjection {
                        values,
                        collections_nonempty,
                    },
                );
            }
        }

        Ok(projected)
    }

    /// Returns this snapshot's generation, for cache and provenance checks.
    pub fn generation(&self) -> i64 {
        self.generation
    }

    /// Captures every published namespace in one SQLite read transaction.
    ///
    /// Adoption must separately prevent source writes until its filesystem and
    /// destination publication finish. This method never changes the source,
    /// exports unpublished preparations, or relaxes the global generation check.
    pub fn export(&self) -> Result<MetadataExport, MetadataError> {
        self.export_with_preparation(None)
    }

    fn export_with_preparation(
        &self,
        token: Option<Identity>,
    ) -> Result<MetadataExport, MetadataError> {
        let mut connection = self.store.connection.lock().unwrap();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Deferred)?;
        if generation(&transaction)? != self.generation {
            return Err(MetadataError::ConcurrentWrite);
        }
        validate_preparation(&transaction, token)?;
        let objects = transaction
            .prepare_cached(
                "SELECT module,kind,key,value FROM metadata_objects ORDER BY module,kind,key",
            )?
            .query_map([], |row| {
                Ok(ExportedObject {
                    module: row.get(0)?,
                    kind: row.get(1)?,
                    key: row.get(2)?,
                    value: row.get(3)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let records = transaction
            .prepare_cached(
                "SELECT module,workspace,kind,key,value FROM metadata_records ORDER BY module,workspace,kind,key",
            )?
            .query_map([], |row| {
                Ok(ExportedRecord {
                    module: row.get(0)?,
                    workspace: row.get(1)?,
                    kind: row.get(2)?,
                    key: row.get(3)?,
                    value: row.get(4)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        transaction.commit()?;
        Ok(MetadataExport {
            generation: self.generation,
            objects,
            records,
        })
    }

    /// Returns the committed revision of one module/workspace record collection.
    pub fn record_revision(
        &self,
        module: Identity,
        workspace: Identity,
        kind: &str,
    ) -> Result<i64, MetadataError> {
        let connection = self.store.connection.lock().unwrap();
        let (current, revision) = connection
            .prepare_cached(
                "SELECT generation, COALESCE((SELECT generation FROM metadata_record_revisions
             WHERE module=?1 AND workspace=?2 AND kind=?3),0) FROM metadata_owner WHERE id=1",
            )?
            .query_row(
                params![module.as_slice(), workspace.as_slice(), kind],
                |row| Ok((row.get::<_, i64>(0)?, row.get(1)?)),
            )?;
        if (self.scoped_concurrency && revision > self.generation)
            || (!self.scoped_concurrency && current != self.generation)
        {
            return Err(MetadataError::ConcurrentWrite);
        }
        Ok(revision)
    }

    /// Reads all values under an indexed collection prefix in one query.
    pub fn records(
        &self,
        module: Identity,
        workspace: Identity,
        kind: &str,
        prefix: &[u8],
    ) -> Result<MetadataEntries, MetadataError> {
        let connection = self.store.connection.lock().unwrap();
        let records = read_records(&connection, module, workspace, kind, prefix)?;
        let changed = if self.scoped_concurrency {
            collection_generation(&connection, module, workspace, kind)? > self.generation
        } else {
            generation(&connection)? != self.generation
        };
        if changed {
            return Err(MetadataError::ConcurrentWrite);
        }
        Ok(records)
    }

    /// Reads immutable objects in one module, using an indexed byte prefix.
    pub fn objects(
        &self,
        module: Identity,
        kind: &str,
        prefix: &[u8],
    ) -> Result<MetadataEntries, MetadataError> {
        let connection = self.store.connection.lock().unwrap();
        let mut statement = connection.prepare_cached(
            "SELECT key, value FROM metadata_objects WHERE module=?1 AND kind=?2
             AND key>=?3 AND (?4 IS NULL OR key<?4) ORDER BY key",
        )?;
        let entries = statement
            .query_map(
                params![module.as_slice(), kind, prefix, prefix_end(prefix)],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<Result<_, _>>()?;
        if !self.scoped_concurrency && generation(&connection)? != self.generation {
            return Err(MetadataError::ConcurrentWrite);
        }
        Ok(entries)
    }

    /// Lists immutable object keys in one module, using an indexed byte prefix.
    pub fn object_keys(
        &self,
        module: Identity,
        kind: &str,
        prefix: &[u8],
    ) -> Result<Vec<Vec<u8>>, MetadataError> {
        let connection = self.store.connection.lock().unwrap();
        let mut statement = connection.prepare_cached(
            "SELECT key FROM metadata_objects WHERE module=?1 AND kind=?2
             AND key>=?3 AND (?4 IS NULL OR key<?4) ORDER BY key",
        )?;
        let keys = statement
            .query_map(
                params![module.as_slice(), kind, prefix, prefix_end(prefix)],
                |row| row.get(0),
            )?
            .collect::<Result<_, _>>()?;
        if !self.scoped_concurrency && generation(&connection)? != self.generation {
            return Err(MetadataError::ConcurrentWrite);
        }
        Ok(keys)
    }

    /// Lists record keys in one module and workspace, using an indexed byte prefix.
    pub fn record_keys(
        &self,
        module: Identity,
        workspace: Identity,
        kind: &str,
        prefix: &[u8],
    ) -> Result<Vec<Vec<u8>>, MetadataError> {
        let connection = self.store.connection.lock().unwrap();
        let mut statement = connection.prepare_cached(
            "SELECT key FROM metadata_records WHERE module=?1 AND workspace=?2 AND kind=?3
             AND key>=?4 AND (?5 IS NULL OR key<?5) ORDER BY key",
        )?;
        let keys = statement
            .query_map(
                params![
                    module.as_slice(),
                    workspace.as_slice(),
                    kind,
                    prefix,
                    prefix_end(prefix)
                ],
                |row| row.get(0),
            )?
            .collect::<Result<_, _>>()?;
        let changed = if self.scoped_concurrency {
            collection_generation(&connection, module, workspace, kind)? > self.generation
        } else {
            generation(&connection)? != self.generation
        };
        if changed {
            return Err(MetadataError::ConcurrentWrite);
        }
        Ok(keys)
    }

    fn object_values(
        &self,
        module: Identity,
        kind: &str,
        keys: &[&[u8]],
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, MetadataError> {
        use rusqlite::types::ValueRef;

        let connection = self.store.connection.lock().unwrap();
        let mut values = BTreeMap::new();
        for keys in keys.chunks(64) {
            let mut parameters = vec![
                ValueRef::Blob(module.as_slice()),
                ValueRef::Text(kind.as_bytes()),
            ];
            let requested = keys
                .iter()
                .map(|key| {
                    parameters.push(ValueRef::Blob(key));
                    format!("(?{})", parameters.len())
                })
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!(
                "WITH requested(key) AS (VALUES {requested})
                 SELECT requested.key,
                    (SELECT CASE WHEN length(value)<={OBJECT_PROJECTION_VALUE_LIMIT}
                                 THEN value END FROM metadata_objects
                     WHERE module=?1 AND kind=?2 AND key=requested.key)
                 FROM requested CROSS JOIN metadata_owner WHERE id=1"
            );
            let mut statement = connection.prepare_cached(&sql)?;
            let parameters = parameters
                .into_iter()
                .map(rusqlite::types::ToSqlOutput::Borrowed);
            let rows = statement.query_map(rusqlite::params_from_iter(parameters), |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Option<Vec<u8>>>(1)?))
            })?;
            let mut count = 0;
            for row in rows {
                let (key, value) = row?;
                count += 1;
                if let Some(value) = value {
                    values.insert(key, value);
                }
            }
            if count != keys.len() {
                return Err(rusqlite::Error::QueryReturnedNoRows.into());
            }
        }
        Ok(values)
    }

    /// Reads an immutable object without invalidating it on sibling commits.
    pub fn object(
        &self,
        module: Identity,
        kind: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, MetadataError> {
        let connection = self.store.connection.lock().unwrap();
        let value = connection
            .prepare_cached(
                "SELECT
                (SELECT value FROM metadata_objects WHERE module=?1 AND kind=?2 AND key=?3)
             FROM metadata_owner WHERE id=1",
            )?
            .query_row(params![module.as_slice(), kind, key], |row| row.get(0))?;
        Ok(value)
    }

    /// Reads a mutable record, isolated by module and owner workspace.
    pub fn record(
        &self,
        module: Identity,
        workspace: Identity,
        kind: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, MetadataError> {
        let connection = self.store.connection.lock().unwrap();
        let (current, value, modified) = connection
            .prepare_cached(
                "SELECT generation,
                (SELECT value FROM metadata_records
                 WHERE module=?1 AND workspace=?2 AND kind=?3 AND key=?4),
                COALESCE((SELECT generation FROM metadata_records
                 WHERE module=?1 AND workspace=?2 AND kind=?3 AND key=?4),
                 (SELECT generation FROM metadata_record_deletions
                 WHERE module=?1 AND workspace=?2 AND kind=?3 AND key=?4),0)
             FROM metadata_owner WHERE id=1",
            )?
            .query_row(
                params![module.as_slice(), workspace.as_slice(), kind, key],
                |row| Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get::<_, i64>(2)?)),
            )?;
        if (self.scoped_concurrency && modified > self.generation)
            || (!self.scoped_concurrency && current != self.generation)
        {
            return Err(MetadataError::ConcurrentWrite);
        }
        Ok(value)
    }
}

impl MetadataBatch {
    fn remove_module(&mut self, module: Identity) -> Result<(), MetadataError> {
        let (objects, records) = {
            let connection = self.snapshot.store.connection.lock().unwrap();
            if generation(&connection)? != self.snapshot.generation {
                return Err(MetadataError::ConcurrentWrite);
            }
            let objects = connection.prepare_cached(
                "SELECT kind,key FROM metadata_objects WHERE module=?1",
            )?.query_map([module.as_slice()], |row| {
                Ok(ObjectKey { module, kind: row.get(0)?, key: row.get(1)? })
            })?.collect::<Result<Vec<_>, _>>()?;
            let records = connection.prepare_cached(
                "SELECT workspace,kind,key FROM metadata_records WHERE module=?1",
            )?.query_map([module.as_slice()], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?, row.get::<_, Vec<u8>>(2)?))
            })?.collect::<Result<Vec<_>, _>>()?;
            let records = records.into_iter().map(|(workspace, kind, key)| {
                let workspace = workspace.try_into().map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::InvalidData, "Invalid workspace identity")
                })?;
                Ok(RecordKey { module, workspace, kind, key })
            }).collect::<Result<Vec<_>, MetadataError>>()?;
            (objects, records)
        };

        self.snapshot.scoped_concurrency = false;
        for (key, value) in &mut self.objects {
            if key.module == module {
                *value = None;
            }
        }
        for (key, value) in &mut self.records {
            if key.module == module {
                *value = None;
            }
        }
        self.objects.extend(objects.into_iter().map(|key| (key, None)));
        self.records.extend(records.into_iter().map(|key| (key, None)));
        Ok(())
    }

    fn validate_generation(
        &self,
        connection: &Connection,
        current: i64,
    ) -> Result<(), MetadataError> {
        if current == self.snapshot.generation {
            return Ok(());
        }
        if !self.snapshot.scoped_concurrency
            || self.preparation.is_some()
            || current < self.snapshot.generation
        {
            return Err(MetadataError::ConcurrentWrite);
        }
        let mut checked_collection = None;
        for (key, desired) in &self.records {
            let collection = (key.module, key.workspace, key.kind.as_str());
            if checked_collection
                .as_ref()
                .is_none_or(|(previous, _)| previous != &collection)
            {
                let changed =
                    collection_generation(connection, key.module, key.workspace, &key.kind)?
                        > self.snapshot.generation;
                checked_collection = Some((collection, changed));
            }
            if !checked_collection.as_ref().unwrap().1 {
                continue;
            }
            let (value, modified): (Option<Vec<u8>>, i64) = connection
                .prepare_cached(
                    "SELECT (SELECT value FROM metadata_records
                 WHERE module=?1 AND workspace=?2 AND kind=?3 AND key=?4),
                 COALESCE((SELECT generation FROM metadata_records
                 WHERE module=?1 AND workspace=?2 AND kind=?3 AND key=?4),
                 (SELECT generation FROM metadata_record_deletions
                 WHERE module=?1 AND workspace=?2 AND kind=?3 AND key=?4),0)",
                )?
                .query_row(
                    params![
                        key.module.as_slice(),
                        key.workspace.as_slice(),
                        key.kind,
                        key.key
                    ],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
            if modified > self.snapshot.generation && &value != desired {
                return Err(MetadataError::ConcurrentWrite);
            }
        }
        Ok(())
    }

    fn checkpoint(&mut self, intent: &[u8]) -> Result<Identity, MetadataError> {
        let mut connection = self.snapshot.store.connection.lock().unwrap();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = generation(&transaction)?;
        self.validate_generation(&transaction, current)?;
        current
            .checked_add(1)
            .ok_or(rusqlite::Error::IntegralValueOutOfRange(0, current))?;
        validate_preparation(&transaction, self.preparation)?;
        {
            let mut lookup = transaction.prepare_cached(
                "SELECT value FROM metadata_objects WHERE module=?1 AND kind=?2 AND key=?3",
            )?;
            for (identity, value) in &self.objects {
                if let Some(value) = value {
                    let existing: Option<Vec<u8>> = lookup
                        .query_row(
                            params![identity.module.as_slice(), identity.kind, identity.key],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if existing.as_ref().is_some_and(|existing| existing != value) {
                        return Err(MetadataError::ObjectCollision);
                    }
                }
            }
        }
        let token = self.preparation.unwrap_or_else(rand::random);
        transaction.execute(
            "INSERT INTO metadata_preparation VALUES(1,?1,?2,?3)
             ON CONFLICT(id) DO UPDATE SET intent=excluded.intent",
            params![token.as_slice(), current, intent],
        )?;
        transaction.execute_batch(
            "DELETE FROM metadata_prepared_objects; DELETE FROM metadata_prepared_records;",
        )?;
        {
            let mut statement =
                transaction.prepare("INSERT INTO metadata_prepared_objects VALUES(?1,?2,?3,?4)")?;
            for (identity, value) in &self.objects {
                statement.execute(params![
                    identity.module.as_slice(),
                    identity.kind,
                    identity.key,
                    value
                ])?;
            }
        }
        {
            let mut statement = transaction
                .prepare("INSERT INTO metadata_prepared_records VALUES(?1,?2,?3,?4,?5)")?;
            for (identity, value) in &self.records {
                statement.execute(params![
                    identity.module.as_slice(),
                    identity.workspace.as_slice(),
                    identity.kind,
                    identity.key,
                    value
                ])?;
            }
        }
        transaction.commit()?;
        self.snapshot.generation = current;
        self.preparation = Some(token);

        Ok(token)
    }

    /// Reads a collection while merging only its scoped pending changes.
    pub fn records(
        &self,
        module: Identity,
        workspace: Identity,
        kind: &str,
        prefix: &[u8],
    ) -> Result<MetadataEntries, MetadataError> {
        let records = self.snapshot.records(module, workspace, kind, prefix)?;
        Ok(merge_records(
            &self.records,
            module,
            workspace,
            kind,
            prefix,
            records,
        ))
    }

    /// Reads objects, including unpublished updates and deletions in this batch.
    pub fn objects(
        &self,
        module: Identity,
        kind: &str,
        prefix: &[u8],
    ) -> Result<MetadataEntries, MetadataError> {
        let mut entries: BTreeMap<_, _> = self
            .snapshot
            .objects(module, kind, prefix)?
            .into_iter()
            .collect();
        let start = ObjectKey {
            module,
            kind: kind.to_owned(),
            key: prefix.to_vec(),
        };
        for (identity, value) in self.objects.range(start..) {
            if identity.module != module
                || identity.kind != kind
                || !identity.key.starts_with(prefix)
            {
                break;
            }
            if let Some(value) = value {
                entries.insert(identity.key.clone(), value.clone());
            } else {
                entries.remove(&identity.key);
            }
        }
        Ok(entries.into_iter().collect())
    }

    /// Lists object keys, including unpublished objects in this batch.
    pub fn object_keys(
        &self,
        module: Identity,
        kind: &str,
        prefix: &[u8],
    ) -> Result<Vec<Vec<u8>>, MetadataError> {
        let mut keys: BTreeSet<_> = self
            .snapshot
            .object_keys(module, kind, prefix)?
            .into_iter()
            .collect();
        let start = ObjectKey {
            module,
            kind: kind.to_owned(),
            key: prefix.to_vec(),
        };
        for (identity, value) in self.objects.range(start..) {
            if identity.module != module
                || identity.kind != kind
                || !identity.key.starts_with(prefix)
            {
                break;
            }
            if value.is_some() {
                keys.insert(identity.key.clone());
            } else {
                keys.remove(&identity.key);
            }
        }
        Ok(keys.into_iter().collect())
    }

    /// Lists record keys, merging pending updates and deletions by indexed scope.
    pub fn record_keys(
        &self,
        module: Identity,
        workspace: Identity,
        kind: &str,
        prefix: &[u8],
    ) -> Result<Vec<Vec<u8>>, MetadataError> {
        let mut keys: BTreeSet<_> = self
            .snapshot
            .record_keys(module, workspace, kind, prefix)?
            .into_iter()
            .collect();
        let start = RecordKey {
            module,
            workspace,
            kind: kind.to_owned(),
            key: prefix.to_vec(),
        };
        for (identity, value) in self.records.range(start..) {
            if identity.module != module
                || identity.workspace != workspace
                || identity.kind != kind
                || !identity.key.starts_with(prefix)
            {
                break;
            }
            if value.is_some() {
                keys.insert(identity.key.clone());
            } else {
                keys.remove(&identity.key);
            }
        }
        Ok(keys.into_iter().collect())
    }

    /// Reads an object, including unpublished objects in this batch.
    pub fn object(
        &self,
        module: Identity,
        kind: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, MetadataError> {
        let identity = ObjectKey {
            module,
            kind: kind.to_owned(),
            key: key.to_vec(),
        };
        match self.objects.get(&identity) {
            Some(value) => Ok(value.clone()),
            None => self.snapshot.object(module, kind, key),
        }
    }

    /// Stages an immutable object, rejecting identity collisions.
    pub fn insert_object(
        &mut self,
        module: Identity,
        kind: &str,
        key: &[u8],
        value: Vec<u8>,
    ) -> Result<(), MetadataError> {
        if let Some(existing) = self.object(module, kind, key)? {
            if existing != value {
                return Err(MetadataError::ObjectCollision);
            }
            return Ok(());
        }
        self.objects.insert(
            ObjectKey {
                module,
                kind: kind.to_owned(),
                key: key.to_vec(),
            },
            Some(value),
        );
        Ok(())
    }

    /// Stages removal of an unreachable immutable object in the same transaction.
    pub fn remove_object(&mut self, module: Identity, kind: &str, key: &[u8]) {
        self.objects.insert(
            ObjectKey {
                module,
                kind: kind.to_owned(),
                key: key.to_vec(),
            },
            None,
        );
    }

    /// Reads a record, including unpublished updates and deletions.
    pub fn record(
        &self,
        module: Identity,
        workspace: Identity,
        kind: &str,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, MetadataError> {
        let identity = RecordKey {
            module,
            workspace,
            kind: kind.to_owned(),
            key: key.to_vec(),
        };
        match self.records.get(&identity) {
            Some(value) => Ok(value.clone()),
            None => self.snapshot.record(module, workspace, kind, key),
        }
    }

    /// Stages an update, or deletion when `value` is `None`.
    pub fn set_record(
        &mut self,
        module: Identity,
        workspace: Identity,
        kind: &str,
        key: &[u8],
        value: Option<Vec<u8>>,
    ) {
        self.records.insert(
            RecordKey {
                module,
                workspace,
                kind: kind.to_owned(),
                key: key.to_vec(),
            },
            value,
        );
    }

    /// Publishes all changes atomically, or publishes nothing on any failure.
    /// Returns the new generation; no-op batches leave it unchanged.
    pub fn commit(self) -> Result<i64, MetadataError> {
        if self.objects.is_empty() && self.records.is_empty() && self.preparation.is_none() {
            let current = self.snapshot.store.snapshot()?.generation;
            if !self.snapshot.scoped_concurrency && current != self.snapshot.generation {
                return Err(MetadataError::ConcurrentWrite);
            }
            return Ok(current);
        }
        let mut connection = self.snapshot.store.connection.lock().unwrap();
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current = generation(&transaction)?;
        self.validate_generation(&transaction, current)?;
        let provisional_generation = current.saturating_add(1);
        validate_preparation(&transaction, self.preparation)?;
        let mut changed = false;
        for (identity, value) in self.objects {
            let Some(value) = value else {
                changed |= transaction
                    .prepare_cached(
                        "DELETE FROM metadata_objects WHERE module=?1 AND kind=?2 AND key=?3",
                    )?
                    .execute(params![
                        identity.module.as_slice(),
                        identity.kind,
                        identity.key
                    ])?
                    != 0;
                continue;
            };
            let inserted = transaction
                .prepare_cached(
                    "INSERT INTO metadata_objects VALUES(?1,?2,?3,?4)
                     ON CONFLICT(module,kind,key) DO NOTHING",
                )?
                .execute(params![
                    identity.module.as_slice(),
                    identity.kind,
                    identity.key,
                    value
                ])?;
            if inserted == 0 {
                let existing: Vec<u8> = transaction
                    .prepare_cached(
                        "SELECT value FROM metadata_objects WHERE module=?1 AND kind=?2 AND key=?3",
                    )?
                    .query_row(
                        params![identity.module.as_slice(), identity.kind, identity.key],
                        |row| row.get(0),
                    )?;
                if existing != value {
                    return Err(MetadataError::ObjectCollision);
                }
            }
            changed |= inserted != 0;
        }
        let mut touched = BTreeSet::new();
        let mut queries = BTreeMap::new();
        let mut tombstone_queries = BTreeMap::new();
        let mut range_writes = RecordRangeWrites::default();
        let mut rows = Vec::with_capacity(RECORD_BATCH);
        let mut keys = Vec::with_capacity(RECORD_BATCH);
        let mut records = self.records.into_iter().peekable();
        while let Some((identity, value)) = records.next() {
            let affected = match value {
                Some(value) => {
                    rows.clear();
                    rows.push((identity.key.clone(), value));
                    while rows.len() < RECORD_BATCH
                        && records.peek().is_some_and(|(next, value)| {
                            value.is_some()
                                && next.module == identity.module
                                && next.workspace == identity.workspace
                                && next.kind == identity.kind
                        })
                    {
                        let (next, value) = records.next().unwrap();
                        rows.push((next.key, value.unwrap()));
                    }
                    let query = queries.entry(rows.len()).or_insert_with(|| {
                        // Share collection and generation bindings across the rows.
                        // Even a full batch uses only 132 SQLite parameters.
                        let values = (0..rows.len())
                            .map(|row| format!("(?1,?2,?3,?{},?{},?4)", row * 2 + 5, row * 2 + 6))
                            .collect::<Vec<_>>()
                            .join(",");
                        format!(
                            "INSERT INTO metadata_records VALUES{values}
                             ON CONFLICT(module,workspace,kind,key)
                             DO UPDATE SET value=excluded.value,generation=excluded.generation
                             WHERE value!=excluded.value"
                        )
                    });
                    upsert_records(
                        &transaction,
                        &identity,
                        &rows,
                        provisional_generation,
                        query,
                    )?
                }
                None => {
                    keys.clear();
                    keys.push(identity.key.clone());
                    while keys.len() < RECORD_BATCH
                        && records.peek().is_some_and(|(next, value)| {
                            value.is_none()
                                && next.module == identity.module
                                && next.workspace == identity.workspace
                                && next.kind == identity.kind
                        })
                    {
                        let (next, _) = records.next().unwrap();
                        keys.push(next.key);
                    }
                    delete_records(
                        &transaction,
                        &identity,
                        &keys,
                        provisional_generation,
                        &mut tombstone_queries,
                        &mut range_writes,
                    )?
                }
            };
            changed |= affected != 0;
            if affected != 0 {
                touched.insert((identity.module, identity.workspace, identity.kind));
            }
        }
        if self.preparation.is_some() {
            transaction.execute_batch(
                "DELETE FROM metadata_prepared_objects; DELETE FROM metadata_prepared_records; \
                 DELETE FROM metadata_preparation;",
            )?;
            changed = true;
        }
        if !changed {
            transaction.rollback()?;
            return Ok(current);
        }
        let next = current
            .checked_add(1)
            .ok_or(rusqlite::Error::IntegralValueOutOfRange(0, current))?;
        transaction.execute("UPDATE metadata_owner SET generation=?1 WHERE id=1", [next])?;
        for (module, workspace, kind) in touched {
            transaction
                .prepare_cached(
                    "INSERT INTO metadata_record_revisions VALUES(?1,?2,?3,?4)
                     ON CONFLICT(module,workspace,kind) DO UPDATE SET \
                     generation=excluded.generation",
                )?
                .execute(params![module.as_slice(), workspace.as_slice(), kind, next])?;
        }
        transaction.commit()?;
        Ok(next)
    }
}

#[derive(Default)]
struct RecordRangeWrites {
    delete_allowed: Option<bool>,
    tombstone_update_allowed: Option<bool>,
    tombstone_scope: Option<TombstoneScope>,
}

struct TombstoneScope {
    module: Identity,
    workspace: Identity,
    kind: String,
    has_later_keys: bool,
}

fn delete_records(
    connection: &Connection,
    identity: &RecordKey,
    keys: &[Vec<u8>],
    generation: i64,
    tombstone_queries: &mut BTreeMap<usize, String>,
    range_writes: &mut RecordRangeWrites,
) -> Result<usize, MetadataError> {
    let module = identity.module.as_slice();
    let workspace = identity.workspace.as_slice();
    let kind = identity.kind.as_str();
    let common: [&dyn rusqlite::ToSql; 3] = [&module, &workspace, &kind];
    let mut deleted = Vec::with_capacity(keys.len());
    if keys.len() == RECORD_BATCH
        && try_delete_record_range(connection, identity, keys, &mut range_writes.delete_allowed)?
    {
        deleted.extend(keys);
    } else {
        let mut statement = connection.prepare_cached(
            "DELETE FROM metadata_records
             WHERE module=?1 AND workspace=?2 AND kind=?3 AND key=?4",
        )?;
        // raw_execute resets the statement and keeps the shared bindings.
        statement.raw_bind_parameter(1, module)?;
        statement.raw_bind_parameter(2, workspace)?;
        statement.raw_bind_parameter(3, kind)?;
        for key in keys {
            statement.raw_bind_parameter(4, key)?;
            if statement.raw_execute()? != 0 {
                deleted.push(key);
            }
        }
    }
    if deleted.is_empty() {
        return Ok(0);
    }
    if deleted.len() == RECORD_BATCH
        && try_update_tombstone_range(
            connection,
            identity,
            &deleted,
            generation,
            range_writes,
        )?
    {
        return Ok(deleted.len());
    }

    let query = tombstone_queries.entry(deleted.len()).or_insert_with(|| {
        let values = (0..deleted.len())
            .map(|row| format!("(?1,?2,?3,?{},?4)", row + 5))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "INSERT INTO metadata_record_deletions VALUES{values}
             ON CONFLICT(module,workspace,kind,key) DO UPDATE SET generation=excluded.generation"
        )
    });
    let parameters = common
        .into_iter()
        .chain(std::iter::once(&generation as &dyn rusqlite::ToSql))
        .chain(deleted.iter().map(|&key| key as &dyn rusqlite::ToSql));
    connection
        .prepare_cached(query)?
        .execute(rusqlite::params_from_iter(parameters))?;
    Ok(deleted.len())
}

fn try_delete_record_range(
    connection: &Connection,
    identity: &RecordKey,
    keys: &[Vec<u8>],
    range_delete_allowed: &mut Option<bool>,
) -> Result<bool, MetadataError> {
    if !range_write_allowed(connection, "metadata_records", range_delete_allowed)? {
        return Ok(false);
    }

    let bounds = params![
        identity.module.as_slice(),
        identity.workspace.as_slice(),
        identity.kind.as_str(),
        &keys[0],
        keys.last().unwrap(),
    ];
    let scan = "SELECT key FROM metadata_records
                WHERE module=?1 AND workspace=?2 AND kind=?3 AND key BETWEEN ?4 AND ?5
                ORDER BY key";
    if !range_matches(connection, scan, bounds, keys.iter().map(Vec::as_slice))? {
        return Ok(false);
    }
    let affected = connection
        .prepare_cached(
            "DELETE FROM metadata_records
             WHERE module=?1 AND workspace=?2 AND kind=?3 AND key BETWEEN ?4 AND ?5",
        )?
        .execute(bounds)?;
    if affected != keys.len() {
        return Err(rusqlite::Error::StatementChangedRows(affected).into());
    }
    Ok(true)
}

fn try_update_tombstone_range(
    connection: &Connection,
    identity: &RecordKey,
    keys: &[&Vec<u8>],
    generation: i64,
    range_writes: &mut RecordRangeWrites,
) -> Result<bool, MetadataError> {
    if !range_write_allowed(
        connection,
        "metadata_record_deletions",
        &mut range_writes.tombstone_update_allowed,
    )? {
        return Ok(false);
    }
    if !tombstone_scope_has_later_keys(
        connection,
        identity,
        keys[0],
        &mut range_writes.tombstone_scope,
    )? {
        return Ok(false);
    }
    let bounds = params![
        identity.module.as_slice(),
        identity.workspace.as_slice(),
        identity.kind.as_str(),
        keys[0],
        *keys.last().unwrap(),
    ];
    let scan = "SELECT key FROM metadata_record_deletions
                WHERE module=?1 AND workspace=?2 AND kind=?3 AND key BETWEEN ?4 AND ?5
                ORDER BY key";
    if !range_matches(
        connection,
        scan,
        bounds,
        keys.iter().map(|key| key.as_slice()),
    )? {
        return Ok(false);
    }
    let parameters = bounds
        .iter()
        .copied()
        .chain(std::iter::once(&generation as &dyn rusqlite::ToSql));
    let affected = connection
        .prepare_cached(
            "UPDATE metadata_record_deletions SET generation=?6
             WHERE module=?1 AND workspace=?2 AND kind=?3 AND key BETWEEN ?4 AND ?5",
        )?
        .execute(rusqlite::params_from_iter(parameters))?;
    if affected != keys.len() {
        return Err(rusqlite::Error::StatementChangedRows(affected).into());
    }
    Ok(true)
}

fn tombstone_scope_has_later_keys(
    connection: &Connection,
    identity: &RecordKey,
    first_key: &[u8],
    cached: &mut Option<TombstoneScope>,
) -> Result<bool, MetadataError> {
    if let Some(scope) = cached
        && scope.module == identity.module
        && scope.workspace == identity.workspace
        && scope.kind == identity.kind
    {
        return Ok(scope.has_later_keys);
    }
    // Batches in this scope are ordered. Tombstones written by an earlier
    // batch should not make a new range look eligible.
    let has_later_keys = connection.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM metadata_record_deletions
             WHERE module=?1 AND workspace=?2 AND kind=?3 AND key>=?4
         )",
        params![
            identity.module.as_slice(),
            identity.workspace.as_slice(),
            identity.kind.as_str(),
            first_key,
        ],
        |row| row.get(0),
    )?;
    *cached = Some(TombstoneScope {
        module: identity.module,
        workspace: identity.workspace,
        kind: identity.kind.clone(),
        has_later_keys,
    });
    Ok(has_later_keys)
}

fn range_write_allowed(
    connection: &Connection,
    table: &str,
    cached: &mut Option<bool>,
) -> Result<bool, MetadataError> {
    if let Some(allowed) = *cached {
        return Ok(allowed);
    }
    // Row triggers can change which keys survive or depend on statement order.
    let allowed = connection.query_row(
        "SELECT NOT EXISTS (
             SELECT 1 FROM main.sqlite_schema
             WHERE type='trigger' AND tbl_name=?1 COLLATE NOCASE
             UNION ALL
             SELECT 1 FROM temp.sqlite_schema
             WHERE type='trigger' AND tbl_name=?1 COLLATE NOCASE
         )",
        [table],
        |row| row.get(0),
    )?;
    *cached = Some(allowed);
    Ok(allowed)
}

fn range_matches<'a>(
    connection: &Connection,
    query: &str,
    bounds: &[&dyn rusqlite::ToSql],
    keys: impl IntoIterator<Item = &'a [u8]>,
) -> Result<bool, MetadataError> {
    // The enclosing immediate transaction prevents another writer changing
    // the verified range before the next statement.
    let mut statement = connection.prepare_cached(query)?;
    let mut rows = statement.query(bounds)?;
    for key in keys {
        let Some(row) = rows.next()? else {
            return Ok(false);
        };
        if row.get_ref(0)? != rusqlite::types::ValueRef::Blob(key) {
            return Ok(false);
        }
    }
    Ok(rows.next()?.is_none())
}

fn upsert_records(
    connection: &Connection,
    identity: &RecordKey,
    rows: &[(Vec<u8>, Vec<u8>)],
    generation: i64,
    query: &str,
) -> Result<usize, MetadataError> {
    let module = identity.module.as_slice();
    let workspace = identity.workspace.as_slice();
    let kind = identity.kind.as_str();
    let common: [&dyn rusqlite::ToSql; 4] = [&module, &workspace, &kind, &generation];
    let parameters = common.into_iter().chain(
        rows.iter()
            .flat_map(|(key, value)| [key as &dyn rusqlite::ToSql, value as &dyn rusqlite::ToSql]),
    );
    Ok(connection
        .prepare_cached(query)?
        .execute(rusqlite::params_from_iter(parameters))?)
}

fn read_records(
    connection: &Connection,
    module: Identity,
    workspace: Identity,
    kind: &str,
    prefix: &[u8],
) -> Result<MetadataEntries, MetadataError> {
    let mut statement = connection.prepare_cached("SELECT key,value FROM metadata_records
        WHERE module=?1 AND workspace=?2 AND kind=?3 AND key>=?4 AND (?5 IS NULL OR key<?5) ORDER BY key")?;
    Ok(statement
        .query_map(
            params![
                module.as_slice(),
                workspace.as_slice(),
                kind,
                prefix,
                prefix_end(prefix)
            ],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?
        .collect::<Result<_, _>>()?)
}

fn merge_records(
    pending: &BTreeMap<RecordKey, Option<Vec<u8>>>,
    module: Identity,
    workspace: Identity,
    kind: &str,
    prefix: &[u8],
    committed: MetadataEntries,
) -> MetadataEntries {
    let mut records: BTreeMap<_, _> = committed.into_iter().collect();
    let start = RecordKey {
        module,
        workspace,
        kind: kind.to_owned(),
        key: prefix.to_vec(),
    };
    for (identity, value) in pending.range(start..) {
        if identity.module != module
            || identity.workspace != workspace
            || identity.kind != kind
            || !identity.key.starts_with(prefix)
        {
            break;
        }
        if let Some(value) = value {
            records.insert(identity.key.clone(), value.clone());
        } else {
            records.remove(&identity.key);
        }
    }
    records.into_iter().collect()
}

fn collection_generation(
    connection: &Connection,
    module: Identity,
    workspace: Identity,
    kind: &str,
) -> Result<i64, MetadataError> {
    Ok(connection
        .prepare_cached(
            "SELECT COALESCE((SELECT generation FROM metadata_record_revisions
        WHERE module=?1 AND workspace=?2 AND kind=?3),0)",
        )?
        .query_row(
            params![module.as_slice(), workspace.as_slice(), kind],
            |row| row.get(0),
        )?)
}

fn pending_preparation(
    connection: &Connection,
) -> Result<Option<PendingPreparation>, MetadataError> {
    Ok(connection
        .prepare_cached("SELECT token,generation,intent FROM metadata_preparation WHERE id=1")?
        .query_row([], |row| {
            Ok(PendingPreparation {
                token: row.get(0)?,
                generation: row.get(1)?,
                intent: row.get(2)?,
            })
        })
        .optional()?)
}

fn validate_preparation(
    connection: &Connection,
    token: Option<Identity>,
) -> Result<(), MetadataError> {
    match (pending_preparation(connection)?, token) {
        (None, None) => Ok(()),
        (Some(pending), Some(token)) if pending.token == token => Ok(()),
        (Some(_), None) => Err(MetadataError::RecoveryRequired),
        _ => Err(MetadataError::PreparationChanged),
    }
}

fn generation(connection: &Connection) -> Result<i64, MetadataError> {
    Ok(connection
        .prepare_cached("SELECT generation FROM metadata_owner WHERE id=1")?
        .query_row([], |row| row.get(0))?)
}

fn configure(connection: &Connection, writable: bool) -> Result<(), MetadataError> {
    // The same SQL shapes are used repeatedly across module/workspace scopes.
    connection.set_prepared_statement_cache_capacity(64);
    // Retain small logs between commands. The session can opt back into
    // SQLite's last-close checkpoint once the log reaches this same threshold.
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
    connection.pragma_update(None, "wal_autocheckpoint", WAL_CHECKPOINT_PAGES)?;
    if writable {
        // Authoritative commits remain FULL; WAL allows optional cache readers
        // to share the database without holding a root write transaction open.
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.pragma_update(None, "fullfsync", true)?;
    }
    Ok(())
}

fn prefix_end(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    while let Some(last) = end.pop() {
        if let Some(next) = last.checked_add(1) {
            end.push(next);
            return Some(end);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TestResult;

    #[test]
    fn committed_wal_survives_close_and_is_readable_without_a_checkpoint() -> TestResult {
        let (directory, store) = scoped_database();
        let path = directory.path().join("metadata.db");
        let initial_database = std::fs::read(&path)?;
        {
            let connection = store.connection.lock().unwrap();
            assert_eq!(
                connection.pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))?,
                2
            );
            assert_eq!(
                connection.pragma_query_value(None, "fullfsync", |row| row.get::<_, i64>(0))?,
                1
            );
            assert!(
                connection
                    .pragma_query_value(None, "wal_autocheckpoint", |row| row.get::<_, i64>(0))?
                    > 0
            );
        }
        let mut batch = store.batch()?;
        batch.set_record(ROOT, ROOT, "durable", b"key", Some(b"committed".to_vec()));
        let generation = batch.commit()?;
        drop(store.session()?);
        drop(store);

        assert_eq!(std::fs::read(&path)?, initial_database);
        assert!(std::fs::metadata(directory.path().join("metadata.db-wal"))?.len() > 32);
        let reopened = MetadataStore::load(&path, false)?;
        let snapshot = reopened.snapshot()?;
        assert_eq!(snapshot.generation(), generation);
        assert_eq!(
            snapshot.record(ROOT, ROOT, "durable", b"key")?,
            Some(b"committed".to_vec())
        );
        Ok(())
    }

    fn large_record(store: &MetadataStore) -> rusqlite::Result<Vec<u8>> {
        let connection = store.connection.lock().unwrap();
        let page_size: i32 = connection.pragma_query_value(None, "page_size", |row| row.get(0))?;
        Ok(vec![42; (page_size * WAL_CHECKPOINT_PAGES) as usize])
    }

    #[test]
    fn large_wal_is_retired_when_the_last_writer_closes() -> TestResult {
        let (directory, store) = scoped_database();
        let path = directory.path().join("metadata.db");
        let wal = directory.path().join("metadata.db-wal");
        let owner = scoped_owner(&store);
        let payload = large_record(&store)?;
        owner
            .scope(ROOT, ROOT)
            .set_record("bulk", b"key", Some(payload.clone()))?;
        let generation = owner.commit()?;
        drop(owner);
        assert!(wal.metadata()?.len() > payload.len() as u64);
        drop(store);
        assert!(!wal.exists());
        let snapshot = MetadataStore::load(&path, false)?.snapshot()?;
        assert_eq!(snapshot.generation(), generation);
        assert_eq!(snapshot.record(ROOT, ROOT, "bulk", b"key")?, Some(payload));
        Ok(())
    }

    #[test]
    fn large_wal_waits_for_a_writable_owner_after_a_reader_leaves() -> TestResult {
        let (directory, store) = scoped_database();
        let path = directory.path().join("metadata.db");
        let wal = directory.path().join("metadata.db-wal");
        let reader = MetadataStore::load(&path, false)?;
        let connection = reader.connection.lock().unwrap();
        connection.execute_batch("BEGIN")?;
        let initial = generation(&connection)?;
        let owner = scoped_owner(&store);
        owner
            .scope(ROOT, ROOT)
            .set_record("bulk", b"key", Some(large_record(&store)?))?;
        let published = owner.commit()?;
        drop(owner);
        drop(store);
        assert_eq!(generation(&connection)?, initial);
        connection.execute_batch("COMMIT")?;
        assert_eq!(generation(&connection)?, published);
        drop(connection);
        drop(reader);
        assert!(wal.exists());

        let readonly = MetadataStore::load(&path, false)?;
        drop(readonly.session()?);
        assert!(
            readonly
                .connection
                .lock()
                .unwrap()
                .db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE)?
        );
        drop(readonly);
        assert!(wal.exists());

        // Even a clean snapshot should retire a previous writer's long log.
        let next = MetadataStore::load(&path, true)?;
        drop(next.session()?);
        drop(next);
        assert!(!wal.exists());
        let reopened = MetadataStore::load(&path, false)?;
        assert_eq!(reopened.snapshot()?.generation(), published);
        Ok(())
    }

    #[test]
    fn large_wal_allocation_with_a_short_reused_log_is_retained() -> TestResult {
        let (directory, store) = scoped_database();
        let wal = directory.path().join("metadata.db-wal");
        let owner = scoped_owner(&store);
        let scope = owner.scope(ROOT, ROOT);
        let payload = large_record(&store)?;
        let size = payload.len() as u64;
        scope.set_record("bulk", b"key", Some(payload))?;
        owner.commit()?;
        store
            .connection
            .lock()
            .unwrap()
            .execute_batch("PRAGMA main.wal_checkpoint(RESTART)")?;
        scope.set_record("small", b"key", Some(b"updated".to_vec()))?;
        let published = owner.commit()?;
        drop(owner);
        drop(store);
        assert!(wal.metadata()?.len() > size);
        let snapshot =
            MetadataStore::load(&directory.path().join("metadata.db"), false)?.snapshot()?;
        assert_eq!(snapshot.generation(), published);
        assert_eq!(
            snapshot.record(ROOT, ROOT, "small", b"key")?,
            Some(b"updated".to_vec())
        );
        Ok(())
    }

    #[test]
    fn bulk_write_cleanup_respects_readers_and_reopens_durably() -> TestResult {
        let (directory, store) = scoped_database();
        let path = directory.path().join("metadata.db");
        let reader = MetadataStore::load(&path, false)?;
        let mut batch = store.batch()?;
        batch.set_record(ROOT, ROOT, "bulk", b"key", Some(b"published".to_vec()));
        let generation = batch.commit()?;
        store.session()?.checkpoint_on_close_after_bulk_write()?;
        drop(store);
        assert_eq!(reader.snapshot()?.generation(), generation);
        drop(reader);

        let writer = MetadataStore::load(&path, true)?;
        writer.session()?.checkpoint_on_close_after_bulk_write()?;
        drop(writer);
        assert!(!directory.path().join("metadata.db-wal").exists());
        let reopened = MetadataStore::load(&path, false)?;
        assert_eq!(
            reopened.snapshot()?.record(ROOT, ROOT, "bulk", b"key")?,
            Some(b"published".to_vec())
        );
        Ok(())
    }

    #[test]
    fn batched_records_preserve_scopes_noops_and_deletions() -> TestResult {
        let (_directory, store) = scoped_database();
        let count = RECORD_BATCH + 7;
        let mut initial = store.batch()?;
        for module in [ROOT, [1; 16]] {
            for workspace in [ROOT, [2; 16]] {
                for kind in ["first", "second"] {
                    for index in 0..count {
                        initial.set_record(
                            module,
                            workspace,
                            kind,
                            &(index as u32).to_be_bytes(),
                            Some(vec![index as u8]),
                        );
                    }
                }
            }
        }
        let generation = initial.commit()?;
        let mut unchanged = store.batch()?;
        for record in store.snapshot()?.export()?.records {
            unchanged.set_record(
                record.module,
                record.workspace,
                &record.kind,
                &record.key,
                Some(record.value),
            );
        }
        assert_eq!(unchanged.commit()?, generation);

        let mut changed = store.batch()?;
        for record in store.snapshot()?.export()?.records {
            let index = u32::from_be_bytes(record.key.as_slice().try_into()?);
            let value = match index % 7 {
                0 => None,
                1 => Some(vec![255]),
                _ => Some(record.value),
            };
            changed.set_record(
                record.module,
                record.workspace,
                &record.kind,
                &record.key,
                value,
            );
        }
        assert_eq!(changed.commit()?, generation + 1);
        let snapshot = store.snapshot()?;
        for module in [ROOT, [1; 16]] {
            for workspace in [ROOT, [2; 16]] {
                for kind in ["first", "second"] {
                    for index in 0..count {
                        let expected = match index % 7 {
                            0 => None,
                            1 => Some(vec![255]),
                            _ => Some(vec![index as u8]),
                        };
                        assert_eq!(
                            snapshot.record(
                                module,
                                workspace,
                                kind,
                                &(index as u32).to_be_bytes()
                            )?,
                            expected,
                        );
                    }
                    let connection = store.connection.lock().unwrap();
                    let unchanged: i64 = connection.query_row(
                        "SELECT generation FROM metadata_records
                         WHERE module=?1 AND workspace=?2 AND kind=?3 AND key=?4",
                        params![
                            module.as_slice(),
                            workspace.as_slice(),
                            kind,
                            2_u32.to_be_bytes()
                        ],
                        |row| row.get(0),
                    )?;
                    assert_eq!(unchanged, generation);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn record_deletion_batches_only_tombstone_present_keys() -> TestResult {
        let (_directory, store) = scoped_database();
        let workspace = [2; 16];
        let count = (RECORD_BATCH * 2 + 7) as u32;
        let mut initial = store.batch()?;
        for index in 0..count {
            let key = index.to_be_bytes();
            if index % 3 != 0 {
                initial.set_record(ROOT, ROOT, "rows", &key, Some(vec![1]));
            }
            initial.set_record(ROOT, workspace, "rows", &key, Some(vec![2]));
        }
        let generation = initial.commit()?;

        for expected in [generation + 1, generation + 1] {
            let mut deletion = store.batch()?;
            for index in 0..count {
                deletion.set_record(ROOT, ROOT, "rows", &index.to_be_bytes(), None);
            }
            assert_eq!(deletion.commit()?, expected);
        }

        let snapshot = store.snapshot()?;
        assert!(snapshot.records(ROOT, ROOT, "rows", b"")?.is_empty());
        assert_eq!(
            snapshot.records(ROOT, workspace, "rows", b"")?.len(),
            count as usize
        );
        let connection = store.connection.lock().unwrap();
        let mut query = connection
            .prepare("SELECT key, generation FROM metadata_record_deletions ORDER BY key")?;
        let tombstones = query
            .query_map([], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let expected: Vec<_> = (0..count)
            .filter(|index| index % 3 != 0)
            .map(|index| (index.to_be_bytes().to_vec(), generation + 1))
            .collect();
        assert_eq!(tombstones, expected);
        Ok(())
    }

    #[test]
    fn record_delete_range_matches_all_binary_keys_before_deleting() -> TestResult {
        let mut keys: Vec<_> = (0..RECORD_BATCH)
            .map(|index| vec![0, index as u8])
            .collect();
        keys[0] = vec![0];
        let neighbor = vec![0, 29, 0];
        let missing = 32;
        let workspace = [2; 16];
        for include_neighbor in [false, true] {
            let (_directory, store) = scoped_database();
            let mut initial = store.batch()?;
            for (index, key) in keys.iter().enumerate() {
                if !include_neighbor || index != missing {
                    initial.set_record(ROOT, ROOT, "rows", key, Some(vec![1]));
                }
                initial.set_record(ROOT, workspace, "rows", key, Some(vec![2]));
            }
            if include_neighbor {
                initial.set_record(ROOT, ROOT, "rows", &neighbor, Some(vec![3]));
            }
            initial.set_record(ROOT, ROOT, "rows", b"outside", Some(vec![4]));
            let generation = initial.commit()?;

            let mut deletion = store.batch()?;
            for key in &keys {
                deletion.set_record(ROOT, ROOT, "rows", key, None);
            }
            assert_eq!(deletion.commit()?, generation + 1);
            let snapshot = store.snapshot()?;
            let mut retained = Vec::new();
            if include_neighbor {
                retained.push((neighbor.clone(), vec![3]));
            }
            retained.push((b"outside".to_vec(), vec![4]));
            assert_eq!(snapshot.records(ROOT, ROOT, "rows", b"")?, retained);
            assert_eq!(
                snapshot.records(ROOT, workspace, "rows", b"")?,
                keys.iter()
                    .map(|key| (key.clone(), vec![2]))
                    .collect::<Vec<_>>()
            );
            let connection = store.connection.lock().unwrap();
            let mut query = connection
                .prepare("SELECT key, generation FROM metadata_record_deletions ORDER BY key")?;
            let tombstones = query
                .query_map([], |row| {
                    Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let expected = keys
                .iter()
                .enumerate()
                .filter(|(index, _)| !include_neighbor || *index != missing)
                .map(|(_, key)| (key.clone(), generation + 1))
                .collect::<Vec<_>>();
            assert_eq!(tombstones, expected);
        }
        Ok(())
    }

    #[test]
    fn record_delete_range_preserves_main_and_temp_delete_triggers() -> TestResult {
        for schema in ["", "TEMP "] {
            let (_directory, store) = scoped_database();
            let mut initial = store.batch()?;
            for index in 0..RECORD_BATCH as u32 {
                initial.set_record(ROOT, ROOT, "rows", &index.to_be_bytes(), Some(vec![1]));
            }
            let generation = initial.commit()?;
            store.connection.lock().unwrap().execute_batch(&format!(
                "CREATE {schema}TRIGGER keep_first BEFORE DELETE ON main.metadata_records
                 WHEN OLD.key=x'00000000'
                 BEGIN SELECT RAISE(IGNORE); END;"
            ))?;

            let mut deletion = store.batch()?;
            for index in 0..RECORD_BATCH as u32 {
                deletion.set_record(ROOT, ROOT, "rows", &index.to_be_bytes(), None);
            }
            assert_eq!(deletion.commit()?, generation + 1);
            assert_eq!(
                store.snapshot()?.records(ROOT, ROOT, "rows", b"")?,
                vec![(0_u32.to_be_bytes().to_vec(), vec![1])]
            );
            let retained_tombstone: i64 = store.connection.lock().unwrap().query_row(
                "SELECT COUNT(*) FROM metadata_record_deletions WHERE key=x'00000000'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(retained_tombstone, 0);
        }
        Ok(())
    }

    #[test]
    fn tombstone_range_updates_only_keys_deleted_by_this_batch() -> TestResult {
        let (_directory, store) = scoped_database();
        let keys: Vec<_> = (0..RECORD_BATCH * 3)
            .map(|index| vec![0, index as u8])
            .collect();
        let missing_tombstone = RECORD_BATCH + 32;
        let missing_record = RECORD_BATCH * 2 + 32;
        let neighbor = vec![0, (missing_tombstone - 1) as u8, 0];
        let mut initial = store.batch()?;
        for (index, key) in keys.iter().enumerate() {
            if index != missing_tombstone {
                initial.set_record(ROOT, ROOT, "rows", key, Some(vec![1]));
            }
        }
        initial.set_record(ROOT, ROOT, "rows", &neighbor, Some(vec![1]));
        initial.commit()?;

        let mut first_deletion = store.batch()?;
        for key in &keys {
            first_deletion.set_record(ROOT, ROOT, "rows", key, None);
        }
        first_deletion.set_record(ROOT, ROOT, "rows", &neighbor, None);
        let previous_tombstone_generation = first_deletion.commit()?;

        let mut restored = store.batch()?;
        for (index, key) in keys.iter().enumerate() {
            if index != missing_record {
                restored.set_record(ROOT, ROOT, "rows", key, Some(vec![2]));
            }
        }
        let generation = restored.commit()?;

        let mut deletion = store.batch()?;
        for key in &keys {
            deletion.set_record(ROOT, ROOT, "rows", key, None);
        }
        let next = deletion.commit()?;
        assert_eq!(next, generation + 1);
        assert!(
            store
                .snapshot()?
                .records(ROOT, ROOT, "rows", b"")?
                .is_empty()
        );
        let connection = store.connection.lock().unwrap();
        let mut statement = connection
            .prepare("SELECT key,generation FROM metadata_record_deletions ORDER BY key")?;
        let tombstones = statement
            .query_map([], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?))
            })?
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        let mut expected: BTreeMap<_, _> = keys
            .iter()
            .enumerate()
            .map(|(index, key)| {
                let expected_generation = if index == missing_record {
                    previous_tombstone_generation
                } else {
                    next
                };
                (key.clone(), expected_generation)
            })
            .collect();
        expected.insert(neighbor, previous_tombstone_generation);
        assert_eq!(tombstones, expected);
        Ok(())
    }

    #[test]
    fn tombstone_range_preserves_main_and_temp_insert_triggers() -> TestResult {
        for schema in ["", "TEMP "] {
            let (_directory, store) = scoped_database();
            let keys: Vec<_> = (0..RECORD_BATCH as u32).map(u32::to_be_bytes).collect();
            let mut initial = store.batch()?;
            for key in &keys {
                initial.set_record(ROOT, ROOT, "rows", key, Some(vec![1]));
            }
            initial.commit()?;

            let mut first_deletion = store.batch()?;
            for key in &keys {
                first_deletion.set_record(ROOT, ROOT, "rows", key, None);
            }
            let previous_tombstone_generation = first_deletion.commit()?;

            let mut restored = store.batch()?;
            for key in &keys {
                restored.set_record(ROOT, ROOT, "rows", key, Some(vec![1]));
            }
            let generation = restored.commit()?;
            store.connection.lock().unwrap().execute_batch(&format!(
                "CREATE {schema}TRIGGER keep_generation BEFORE INSERT ON main.metadata_record_deletions
                 WHEN NEW.key=x'00000000'
                 BEGIN SELECT RAISE(IGNORE); END;"
            ))?;

            let mut deletion = store.batch()?;
            for key in &keys {
                deletion.set_record(ROOT, ROOT, "rows", key, None);
            }
            let next = deletion.commit()?;
            assert_eq!(next, generation + 1);
            assert!(
                store
                    .snapshot()?
                    .records(ROOT, ROOT, "rows", b"")?
                    .is_empty()
            );
            let connection = store.connection.lock().unwrap();
            let mut statement = connection
                .prepare("SELECT generation FROM metadata_record_deletions ORDER BY key")?;
            let tombstones = statement
                .query_map([], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let mut expected = vec![next; RECORD_BATCH];
            expected[0] = previous_tombstone_generation;
            assert_eq!(tombstones, expected);
        }
        Ok(())
    }

    #[test]
    fn tombstone_range_update_rolls_back_after_later_record_failure() -> TestResult {
        let (_directory, store) = scoped_database();
        let keys: Vec<_> = (0..RECORD_BATCH as u32).map(u32::to_be_bytes).collect();
        let mut initial = store.batch()?;
        for key in &keys {
            initial.set_record(ROOT, ROOT, "rows", key, Some(vec![1]));
        }
        initial.commit()?;
        let mut remove = store.batch()?;
        for key in &keys {
            remove.set_record(ROOT, ROOT, "rows", key, None);
        }
        let tombstone_generation = remove.commit()?;
        let mut restore = store.batch()?;
        for key in &keys {
            restore.set_record(ROOT, ROOT, "rows", key, Some(vec![2]));
        }
        let generation = restore.commit()?;
        store.connection.lock().unwrap().execute_batch(
            "CREATE TRIGGER reject_record BEFORE INSERT ON metadata_records
             WHEN NEW.kind='reject'
             BEGIN SELECT RAISE(ABORT,'rejected test row'); END;",
        )?;

        let mut batch = store.batch()?;
        for key in &keys {
            batch.set_record(ROOT, ROOT, "rows", key, None);
        }
        batch.set_record([1; 16], ROOT, "reject", b"later", Some(vec![3]));
        assert!(batch.commit().is_err());
        let snapshot = store.snapshot()?;
        assert_eq!(snapshot.generation(), generation);
        assert_eq!(
            snapshot.records(ROOT, ROOT, "rows", b"")?,
            keys.iter().map(|key| (key.to_vec(), vec![2])).collect::<Vec<_>>()
        );
        let retained: i64 = store.connection.lock().unwrap().query_row(
            "SELECT COUNT(*) FROM metadata_record_deletions WHERE generation=?1",
            [tombstone_generation],
            |row| row.get(0),
        )?;
        assert_eq!(retained, RECORD_BATCH as i64);
        Ok(())
    }

    #[test]
    fn tombstone_batch_failure_rolls_back_record_deletions() -> TestResult {
        let (_directory, store) = scoped_database();
        let count = (RECORD_BATCH * 2) as u32;
        let mut initial = store.batch()?;
        for index in 0..count {
            initial.set_record(ROOT, ROOT, "rows", &index.to_be_bytes(), Some(vec![1]));
        }
        let generation = initial.commit()?;
        store.connection.lock().unwrap().execute_batch(&format!(
            "CREATE TRIGGER reject_tombstone BEFORE INSERT ON metadata_record_deletions
             WHEN NEW.key=x'{RECORD_BATCH:08x}'
             BEGIN SELECT RAISE(ABORT,'rejected test tombstone'); END;"
        ))?;

        let mut deletion = store.batch()?;
        for index in 0..count {
            deletion.set_record(ROOT, ROOT, "rows", &index.to_be_bytes(), None);
        }
        assert!(deletion.commit().is_err());
        let snapshot = store.snapshot()?;
        assert_eq!(snapshot.generation(), generation);
        assert_eq!(
            snapshot.records(ROOT, ROOT, "rows", b"")?.len(),
            count as usize
        );
        let tombstones: i64 = store.connection.lock().unwrap().query_row(
            "SELECT COUNT(*) FROM metadata_record_deletions",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(tombstones, 0);
        Ok(())
    }

    #[test]
    fn record_batch_failure_rolls_back_earlier_batches_and_tombstones() -> TestResult {
        let (_directory, store) = scoped_database();
        let mut initial = store.batch()?;
        initial.set_record(ROOT, ROOT, "rows", b"before", Some(vec![1]));
        let generation = initial.commit()?;
        store.connection.lock().unwrap().execute_batch(
            "CREATE TRIGGER reject_record BEFORE INSERT ON metadata_records
             WHEN NEW.kind='reject' BEGIN SELECT RAISE(ABORT,'rejected test row'); END;",
        )?;
        let mut batch = store.batch()?;
        batch.set_record(ROOT, ROOT, "rows", b"before", None);
        for index in 0..(RECORD_BATCH * 2 + 7) {
            batch.set_record(
                ROOT,
                ROOT,
                "rows",
                format!("row-{index:04}").as_bytes(),
                Some(vec![2]),
            );
        }
        batch.set_record([1; 16], ROOT, "reject", b"last", Some(vec![3]));
        assert!(batch.commit().is_err());
        let snapshot = store.snapshot()?;
        assert_eq!(snapshot.generation(), generation);
        assert_eq!(
            snapshot.records(ROOT, ROOT, "rows", b"")?,
            vec![(b"before".to_vec(), vec![1])]
        );
        let tombstones: i64 = store.connection.lock().unwrap().query_row(
            "SELECT COUNT(*) FROM metadata_record_deletions",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(tombstones, 0);
        Ok(())
    }

    #[test]
    fn export_preserves_all_published_namespaces_and_opaque_bytes() -> TestResult {
        let (directory, store) = scoped_database();
        let owner = scoped_owner(&store);
        let mut objects = Vec::new();
        let mut records = Vec::new();
        for module in [ROOT, [1; 16], [2; 16]] {
            let object = ExportedObject { module, kind: "unknown-history-kind".into(), key: vec![0, 255], value: vec![255, 0, module[0]] };
            owner.scope(module, ROOT).insert_object(&object.kind, &object.key, object.value.clone())?;
            objects.push(object);
            for workspace in [ROOT, [3; 16], [4; 16]] {
                let record = ExportedRecord { module, workspace, kind: "unknown-workspace-kind".into(), key: vec![0, 255], value: vec![module[0], workspace[0], 255] };
                owner.scope(module, workspace).set_record(&record.kind, &record.key, Some(record.value.clone()))?;
                records.push(record);
            }
        }
        owner.scope(ROOT, ROOT).set_record("deleted", b"old", Some(vec![1]))?;
        owner.commit()?;
        owner.scope(ROOT, ROOT).set_record("deleted", b"old", None)?;
        let generation = owner.commit()?;
        owner.scope(ROOT, ROOT).insert_object("unpublished", b"pending", vec![9])?;
        owner.scope(ROOT, ROOT).set_record("unpublished", b"pending", Some(vec![9]))?;
        let expected = MetadataExport { generation, objects, records };
        assert_eq!(store.snapshot()?.export()?, expected);
        let reader = MetadataStore::load(&directory.path().join("metadata.db"), false)?;
        assert_eq!(reader.snapshot()?.export()?, expected);
        assert_eq!(store.snapshot()?.generation(), generation);
        owner.abort();
        assert_eq!(store.snapshot()?.export()?, expected);
        Ok(())
    }

    #[test]
    fn prepared_export_survives_reopen_and_excludes_staging() -> TestResult {
        let (_directory, store) = scoped_database();
        let owner = store.session()?;
        let scope = owner.scope(ROOT, ROOT);
        owner.begin()?;
        scope.set_record("source", b"key", Some(vec![1]))?;
        owner.commit()?;
        let expected = store.snapshot()?.export()?;
        let observer = store.session()?;
        assert!(matches!(
            owner.export_prepared(),
            Err(MetadataError::OperationState)
        ));
        owner.begin()?;
        scope.set_record("source", b"key", Some(vec![2]))?;
        assert!(matches!(
            owner.export_prepared(),
            Err(MetadataError::OperationState)
        ));
        let lock = owner.lock_filesystem()?;
        let token = owner.prepare_filesystem(b"source handoff")?;
        assert_eq!(owner.export_prepared()?, expected);
        assert!(matches!(
            observer.export_prepared(),
            Err(MetadataError::OperationState)
        ));
        owner.abort();
        drop(lock);
        assert!(matches!(
            owner.export_prepared(),
            Err(MetadataError::OperationState)
        ));
        let reopened = MetadataStore::load(&store.path, true)?;
        let recovered = reopened.session()?;
        let _lock = recovered.lock_filesystem()?;
        recovered.resume_preparation(token)?;
        assert_eq!(recovered.export_prepared()?, expected);
        assert!(matches!(
            reopened.snapshot()?.export(),
            Err(MetadataError::RecoveryRequired)
        ));
        recovered.commit()?;
        assert!(matches!(
            recovered.export_prepared(),
            Err(MetadataError::OperationState)
        ));
        assert_eq!(
            reopened.snapshot()?.record(ROOT, ROOT, "source", b"key")?,
            Some(vec![2])
        );
        Ok(())
    }

    #[test]
    fn export_rejects_stale_generation_and_pending_filesystem_changes() -> TestResult {
        let (_directory, store) = scoped_database();
        let owner = scoped_owner(&store);
        let mut stale = store.snapshot()?;
        // An owner-wide export never relaxes its guard for scoped concurrency.
        stale.scoped_concurrency = true;
        owner.scope([1; 16], [2; 16]).set_record("checkout", b"", Some(vec![1]))?;
        owner.commit()?;
        assert!(matches!(stale.export(), Err(MetadataError::ConcurrentWrite)));
        let snapshot = store.snapshot()?;
        owner.scope([1; 16], [2; 16]).set_record("checkout", b"", Some(vec![2]))?;
        let token = owner.prepare_filesystem(b"source adoption preparation")?;
        assert!(matches!(snapshot.export(), Err(MetadataError::RecoveryRequired)));
        owner.abort();
        assert!(matches!(store.snapshot()?.export(), Err(MetadataError::RecoveryRequired)));
        let recovered = scoped_owner(&store);
        let _lock = recovered.lock_filesystem()?;
        recovered.resume_preparation(token)?;
        recovered.commit()?;
        assert!(matches!(snapshot.export(), Err(MetadataError::ConcurrentWrite)));
        let exported = store.snapshot()?.export()?;
        assert_eq!(exported.records.len(), 1);
        assert_eq!(exported.records[0].value, vec![2]);
        Ok(())
    }

    #[test]
    fn module_removal_is_scoped_atomic_and_recoverable() -> TestResult {
        let (_directory, store) = scoped_database();
        let owner = scoped_owner(&store);
        let module = [1; 16];
        for id in [ROOT, module, [2; 16]] {
            owner.scope(id, ROOT).insert_object("history", b"old", vec![1])?;
            for workspace in [ROOT, [3; 16], [4; 16]] {
                owner.scope(id, workspace).set_record("checkout", b"old", Some(vec![2]))?;
            }
        }
        owner.commit()?;
        assert!(owner.remove_module(ROOT).is_err());
        owner.scope(module, ROOT).insert_object("new-kind", b"pending", vec![3])?;
        owner.scope(module, [5; 16]).set_record("new-kind", b"pending", Some(vec![4]))?;
        owner.remove_module(module)?;
        assert!(owner.scope(module, ROOT).object("new-kind", b"pending")?.is_none());
        assert!(owner.scope(module, [5; 16]).record("new-kind", b"pending")?.is_none());
        for workspace in [ROOT, [3; 16], [4; 16]] {
            assert!(owner.scope(module, workspace).record("checkout", b"old")?.is_none());
            assert_eq!(store.snapshot()?.record(module, workspace, "checkout", b"old")?, Some(vec![2]));
        }
        owner.abort();
        assert_eq!(owner.scope(module, ROOT).object("history", b"old")?, Some(vec![1]));
        owner.remove_module(module)?;
        let token = owner.prepare_filesystem(b"retire module")?;
        drop(owner);

        let recovered = scoped_owner(&store);
        assert_eq!(recovered.resume_preparation(token)?, b"retire module");
        recovered.commit()?;
        let snapshot = store.snapshot()?;
        assert!(snapshot.object(module, "history", b"old")?.is_none());
        for workspace in [ROOT, [3; 16], [4; 16]] {
            assert!(snapshot.record(module, workspace, "checkout", b"old")?.is_none());
        }
        for id in [ROOT, [2; 16]] {
            assert_eq!(snapshot.object(id, "history", b"old")?, Some(vec![1]));
            assert_eq!(snapshot.record(id, [4; 16], "checkout", b"old")?, Some(vec![2]));
        }
        // Reusing a stable module ID cannot inherit old checkout state.
        recovered.scope(module, ROOT).insert_object("history", b"old", vec![9])?;
        recovered.commit()?;
        assert!(store.snapshot()?.record(module, [3; 16], "checkout", b"old")?.is_none());
        Ok(())
    }

    #[test]
    fn module_removal_rejects_concurrent_inserts() -> TestResult {
        let (_directory, store) = scoped_database();
        let module = [1; 16];
        let stale = scoped_owner(&store);
        let owner = scoped_owner(&store);
        owner.remove_module(module)?;
        let writer = scoped_owner(&store);
        writer.scope(module, ROOT).insert_object("history", b"new", vec![1])?;
        writer.scope(module, [2; 16]).set_record("checkout", b"new", Some(vec![2]))?;
        writer.commit()?;
        assert!(matches!(stale.remove_module(module), Err(MetadataError::ConcurrentWrite)));
        assert!(matches!(owner.commit(), Err(MetadataError::ConcurrentWrite)));
        let snapshot = store.snapshot()?;
        assert_eq!(snapshot.object(module, "history", b"new")?, Some(vec![1]));
        assert_eq!(snapshot.record(module, [2; 16], "checkout", b"new")?, Some(vec![2]));
        Ok(())
    }

    fn scoped_database() -> (tempfile::TempDir, MetadataStore) {
        let directory = tempfile::tempdir().unwrap();
        std::fs::File::create(directory.path().join("metadata.db")).unwrap();
        let store = MetadataStore::initialize(&directory.path().join("metadata.db")).unwrap();
        (directory, store)
    }

    fn scoped_owner(store: &MetadataStore) -> MetadataSession {
        let mut owner = store.session().unwrap();
        owner.enable_scoped_concurrency().unwrap();
        owner.enable_lazy_preparation().unwrap();
        owner
    }

    #[test]
    fn object_projections_batch_requested_keys_and_isolate_owners() -> TestResult {
        let (_directory, store) = scoped_database();
        let owner = scoped_owner(&store);
        let scope = owner.scope([1; 16], [2; 16]);
        let keys = (0_u16..130)
            .map(|index| index.to_le_bytes().to_vec())
            .collect::<Vec<_>>();
        for key in &keys {
            scope.insert_object("git-extra", key, key.clone())?;
        }
        let other = owner.scope([3; 16], [2; 16]);
        other.insert_object("git-extra", &keys[0], vec![9])?;
        scope.insert_object("another-kind", &keys[0], vec![8])?;
        owner.commit()?;
        let mut requested = keys.iter().map(Vec::as_slice).collect::<Vec<_>>();
        requested.extend([keys[0].as_slice(), b"missing"]);
        let projection = scope.project_objects("git-extra", &requested)?;
        for key in &keys {
            assert_eq!(projection.object(&scope, key)?, Some(key.clone()));
        }
        assert_eq!(projection.object(&scope, b"missing")?, None);
        assert_eq!(projection.object(&other, &keys[0])?, Some(vec![9]));
        assert_eq!(scope.object("another-kind", &keys[0])?, Some(vec![8]));

        let (_other_directory, other_store) = scoped_database();
        let other_owner = scoped_owner(&other_store);
        let same_identity = other_owner.scope([1; 16], [2; 16]);
        same_identity.insert_object("git-extra", &keys[0], vec![7])?;
        other_owner.commit()?;
        assert_eq!(projection.object(&same_identity, &keys[0])?, Some(vec![7]));
        Ok(())
    }

    #[test]
    fn object_projections_bound_cached_bytes_without_hiding_large_values() -> TestResult {
        let (_directory, store) = scoped_database();
        let owner = scoped_owner(&store);
        let scope = owner.scope([1; 16], [2; 16]);
        let boundary = vec![1; OBJECT_PROJECTION_VALUE_LIMIT];
        let large = vec![2; OBJECT_PROJECTION_VALUE_LIMIT + 1];
        scope.insert_object("git-extra", b"boundary", boundary.clone())?;
        scope.insert_object("git-extra", b"large", large.clone())?;
        owner.commit()?;
        let projection = scope.project_objects("git-extra", &[b"boundary", b"large"])?;
        assert!(
            projection
                .values
                .values()
                .all(|value| value.len() <= OBJECT_PROJECTION_VALUE_LIMIT)
        );
        assert_eq!(projection.object(&scope, b"boundary")?, Some(boundary));
        assert_eq!(projection.object(&scope, b"large")?, Some(large));
        Ok(())
    }

    #[test]
    fn object_projections_do_not_retain_aborted_or_closed_values() -> TestResult {
        let (_directory, store) = scoped_database();
        let owner = scoped_owner(&store);
        let scope = owner.scope([1; 16], [2; 16]);
        scope.insert_object("git-extra", b"old", vec![1])?;
        owner.commit()?;
        let published = scope.project_objects("git-extra", &[b"old", b"new"])?;
        scope.remove_object("git-extra", b"old")?;
        scope.insert_object("git-extra", b"old", vec![2])?;
        scope.insert_object("git-extra", b"new", vec![3])?;
        let staged = scope.project_objects("git-extra", &[b"old", b"new"])?;
        assert_eq!(published.object(&scope, b"old")?, Some(vec![2]));
        assert_eq!(staged.object(&scope, b"new")?, Some(vec![3]));
        owner.abort();
        assert_eq!(staged.object(&scope, b"old")?, Some(vec![1]));
        assert_eq!(staged.object(&scope, b"new")?, None);
        scope.remove_object("git-extra", b"old")?;
        owner.prepare_filesystem(b"remove after aborted projection")?;
        assert_eq!(published.object(&scope, b"old")?, None);
        owner.commit()?;
        assert_eq!(published.object(&scope, b"old")?, None);
        scope.insert_object("git-extra", b"old", vec![4])?;
        owner.commit()?;
        assert_eq!(published.object(&scope, b"old")?, Some(vec![4]));
        assert_eq!(staged.object(&scope, b"old")?, Some(vec![4]));
        let closed = scope.project_objects("git-extra", &[b"old"])?;
        owner.begin()?;
        owner.prepare_filesystem(b"requires recovery")?;
        owner.abort();
        assert!(matches!(
            closed.object(&scope, b"old"),
            Err(MetadataError::OperationState)
        ));
        Ok(())
    }

    #[test]
    fn object_projections_do_not_cache_missing_objects_or_hide_invalid_owner() -> TestResult {
        let (_directory, store) = scoped_database();
        let owner = scoped_owner(&store);
        let scope = owner.scope([1; 16], [2; 16]);
        let projection = scope.project_objects("git-extra", &[b"later"])?;
        assert_eq!(projection.object(&scope, b"later")?, None);
        let writer = scoped_owner(&store);
        writer
            .scope([1; 16], [2; 16])
            .insert_object("git-extra", b"later", vec![1])?;
        writer.commit()?;
        assert_eq!(projection.object(&scope, b"later")?, Some(vec![1]));
        store
            .connection
            .lock()
            .unwrap()
            .execute("DELETE FROM metadata_owner", [])?;
        assert!(matches!(
            scope.project_objects("git-extra", &[b"later"]),
            Err(MetadataError::Database(
                rusqlite::Error::QueryReturnedNoRows
            ))
        ));
        Ok(())
    }

    #[test]
    fn projections_are_bounded_scoped_and_include_staged_point_values() -> TestResult {
        let (_directory, store) = scoped_database();
        let owner = scoped_owner(&store);
        let modules = (0_u16..130)
            .map(|index| {
                let mut module = [0; 16];
                module[..2].copy_from_slice(&index.to_le_bytes());
                module
            })
            .collect::<Vec<_>>();
        for (index, module) in modules.iter().enumerate() {
            owner.scope(*module, [1; 16]).set_record(
                "point",
                b"",
                Some(index.to_le_bytes().to_vec()),
            )?;
            owner.scope(*module, [2; 16]).set_record(
                "children",
                b"other-workspace",
                Some(vec![9]),
            )?;
        }
        owner
            .scope(modules[0], [1; 16])
            .set_record("children", b"child", Some(vec![1]))?;
        owner.commit()?;
        owner
            .scope(modules[129], [1; 16])
            .set_record("point", b"", Some(vec![7]))?;
        owner
            .scope(modules[128], [1; 16])
            .set_record("point", b"", None)?;
        let projected = owner.project_records(
            &modules,
            [1; 16],
            &[("point", b""), ("missing", b"")],
            &["children", "absent"],
        )?;
        assert_eq!(projected.len(), modules.len());
        for (index, module) in modules.iter().enumerate() {
            let expected = match index {
                128 => None,
                129 => Some(vec![7]),
                _ => Some(index.to_le_bytes().to_vec()),
            };
            assert_eq!(projected[module].values, vec![expected, None]);
            assert_eq!(
                projected[module].collections_nonempty,
                vec![index == 0, false]
            );
        }
        assert_eq!(store.snapshot()?.generation(), 1);
        Ok(())
    }

    #[test]
    fn projections_refuse_pending_collection_changes_and_stale_deletions() -> TestResult {
        let (_directory, store) = scoped_database();
        let owner = scoped_owner(&store);
        let scope = owner.scope([1; 16], [2; 16]);
        scope.set_record("children", b"child", Some(vec![1]))?;
        assert!(matches!(
            owner.project_records(&[[1; 16]], [2; 16], &[], &["children"]),
            Err(MetadataError::OperationState)
        ));
        owner.commit()?;
        scope.set_record("children", b"child", None)?;
        assert!(matches!(
            owner.project_records(&[[1; 16]], [2; 16], &[], &["children"]),
            Err(MetadataError::OperationState)
        ));
        owner.abort();
        let stale = scoped_owner(&store);
        let writer = scoped_owner(&store);
        writer
            .scope([1; 16], [2; 16])
            .set_record("children", b"child", None)?;
        writer.commit()?;
        assert!(matches!(
            stale.project_records(&[[1; 16]], [2; 16], &[], &["children"]),
            Err(MetadataError::ConcurrentWrite)
        ));
        Ok(())
    }

    #[test]
    fn projections_validate_generation_without_rejecting_unrelated_scopes() -> TestResult {
        let (_directory, store) = scoped_database();
        let global = store.session()?;
        let scoped = scoped_owner(&store);
        let writer = scoped_owner(&store);
        for (module, workspace, kind) in [
            ([3; 16], [2; 16], "point"),
            ([1; 16], [4; 16], "point"),
            ([1; 16], [2; 16], "unrelated"),
        ] {
            writer
                .scope(module, workspace)
                .set_record(kind, b"", Some(vec![1]))?;
        }
        writer.commit()?;
        let projected =
            scoped.project_records(&[[1; 16]], [2; 16], &[("point", b"")], &["children"])?;
        assert_eq!(projected[&[1; 16]].values, vec![None]);
        assert_eq!(projected[&[1; 16]].collections_nonempty, vec![false]);
        assert!(matches!(
            global.project_records(&[[1; 16]], [2; 16], &[("point", b"")], &[]),
            Err(MetadataError::ConcurrentWrite)
        ));
        writer
            .scope([1; 16], [2; 16])
            .set_record("point", b"", Some(vec![2]))?;
        writer.commit()?;
        assert!(matches!(
            scoped.project_records(&[[1; 16]], [2; 16], &[("point", b"")], &[]),
            Err(MetadataError::ConcurrentWrite)
        ));
        Ok(())
    }

    #[test]
    fn scoped_writers_merge_disjoint_rows_and_identical_shared_values() -> TestResult {
        let (_directory, store) = scoped_database();
        let first = scoped_owner(&store);
        let second = scoped_owner(&store);
        let identical = scoped_owner(&store);
        for owner in [&first, &second, &identical] {
            owner
                .scope(ROOT, ROOT)
                .set_record("shared", b"id", Some(vec![7]))?;
        }
        first
            .scope(ROOT, [1; 16])
            .set_record("files", b"a", Some(vec![1]))?;
        second
            .scope(ROOT, [2; 16])
            .set_record("files", b"a", Some(vec![2]))?;
        assert_eq!(first.commit()?, 1);
        assert_eq!(
            second.scope(ROOT, [2; 16]).record("files", b"missing")?,
            None
        );
        assert_eq!(second.commit()?, 2);
        assert_eq!(identical.commit()?, 2);
        assert_eq!(
            first.scope(ROOT, [1; 16]).records("files", b"")?,
            vec![(b"a".to_vec(), vec![1])]
        );
        assert_eq!(
            store.snapshot()?.record(ROOT, [2; 16], "files", b"a")?,
            Some(vec![2])
        );
        Ok(())
    }

    #[test]
    fn scoped_writers_reject_conflicting_updates_and_deleted_records() -> TestResult {
        for deleted in [false, true] {
            let (_directory, store) = scoped_database();
            let seed = scoped_owner(&store);
            seed.scope(ROOT, ROOT)
                .set_record("state", b"key", Some(vec![1]))?;
            seed.commit()?;
            let loser = scoped_owner(&store);
            let reader = scoped_owner(&store);
            let winner = scoped_owner(&store);
            loser
                .scope(ROOT, ROOT)
                .set_record("state", b"key", Some(vec![2]))?;
            loser
                .scope(ROOT, ROOT)
                .insert_object("objects", b"unpublished", vec![3])?;
            winner
                .scope(ROOT, ROOT)
                .set_record("state", b"key", (!deleted).then_some(vec![4]))?;
            winner.commit()?;
            assert!(matches!(
                reader.scope(ROOT, ROOT).record("state", b"key"),
                Err(MetadataError::ConcurrentWrite)
            ));
            assert!(matches!(
                loser.commit(),
                Err(MetadataError::ConcurrentWrite)
            ));
            assert_eq!(
                store.snapshot()?.object(ROOT, "objects", b"unpublished")?,
                None
            );
            assert_eq!(
                store.snapshot()?.record(ROOT, ROOT, "state", b"key")?,
                (!deleted).then_some(vec![4])
            );
        }
        Ok(())
    }

    #[test]
    fn scoped_checkpoint_rebases_unrelated_commits_without_publishing_early() -> TestResult {
        let (_directory, store) = scoped_database();
        let first = scoped_owner(&store);
        let other = scoped_owner(&store);
        first
            .scope(ROOT, [1; 16])
            .set_record("files", b"a", Some(vec![1]))?;
        other
            .scope(ROOT, [2; 16])
            .set_record("files", b"a", Some(vec![2]))?;
        other.commit()?;
        first.prepare_filesystem(b"intent")?;
        assert_eq!(store.pending_preparation()?.unwrap().generation, 1);
        assert_eq!(
            store.snapshot()?.record(ROOT, [1; 16], "files", b"a")?,
            None
        );
        assert_eq!(first.commit()?, 2);
        assert_eq!(
            store.snapshot()?.record(ROOT, [1; 16], "files", b"a")?,
            Some(vec![1])
        );
        assert_eq!(
            store.snapshot()?.record(ROOT, [2; 16], "files", b"a")?,
            Some(vec![2])
        );
        Ok(())
    }

    #[test]
    fn scoped_publication_waits_for_active_owner_filesystem_work() -> TestResult {
        let (_directory, store) = scoped_database();
        let first = scoped_owner(&store);
        let second = scoped_owner(&store);
        let filesystem = first.lock_filesystem()?;
        first
            .scope(ROOT, [1; 16])
            .set_record("checkout", b"", Some(vec![1]))?;
        first.prepare_filesystem(b"intent")?;
        second
            .scope(ROOT, [2; 16])
            .set_record("checkout", b"", Some(vec![2]))?;
        let (started, receiving_started) = std::sync::mpsc::channel();
        let (finished, receiving_finished) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            started.send(()).unwrap();
            finished.send(second.commit()).unwrap();
        });
        receiving_started.recv()?;
        assert!(matches!(
            receiving_finished.recv_timeout(std::time::Duration::from_millis(50)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        first.commit()?;
        drop(filesystem);
        assert_eq!(
            receiving_finished.recv_timeout(std::time::Duration::from_secs(5))??,
            2
        );
        writer.join().unwrap();
        assert_eq!(
            store.snapshot()?.record(ROOT, [1; 16], "checkout", b"")?,
            Some(vec![1])
        );
        assert_eq!(
            store.snapshot()?.record(ROOT, [2; 16], "checkout", b"")?,
            Some(vec![2])
        );
        Ok(())
    }

    #[test]
    fn preparation_inspection_preserves_supported_schemas() -> TestResult {
        for version in [1, FORMAT] {
            for prepared in [false, true] {
                let (directory, store) = scoped_database();
                let owner = store.session()?;
                if prepared {
                    owner.begin()?;
                    owner
                        .scope(ROOT, ROOT)
                        .set_record("state", b"", Some(vec![1]))?;
                    owner.prepare_filesystem(b"unpublished recovery intent")?;
                    owner.abort();
                }
                if version == 1 {
                    store.connection.lock().unwrap().execute_batch(
                        "ALTER TABLE metadata_records DROP COLUMN generation;
                        DROP TABLE metadata_record_deletions; PRAGMA user_version=1;",
                    )?;
                }
                let path = directory.path().join("metadata.db");
                let generation = store.snapshot()?.generation();
                let pending = store.pending_preparation()?;
                assert_eq!(MetadataStore::inspect_preparation(&path)?, pending);
                assert_eq!(store.snapshot()?.generation(), generation);
                assert_eq!(store.pending_preparation()?, pending);
                let connection = store.connection.lock().unwrap();
                assert_eq!(
                    connection
                        .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))?,
                    version
                );
                connection.pragma_update(None, "user_version", FORMAT + 1)?;
                assert!(
                    matches!(MetadataStore::inspect_preparation(&path), Err(MetadataError::Version(value)) if value == FORMAT + 1)
                );
            }
        }
        Ok(())
    }

    #[test]
    fn schema_upgrade_retains_prepared_rows_and_invalidates_old_generation() -> TestResult {
        let (directory, store) = scoped_database();
        let owner = store.session()?;
        owner.begin()?;
        owner
            .scope(ROOT, ROOT)
            .set_record("state", b"", Some(vec![1]))?;
        owner.commit()?;
        owner.begin()?;
        owner
            .scope(ROOT, ROOT)
            .set_record("state", b"", Some(vec![2]))?;
        let token = owner.prepare_filesystem(b"upgrade intent")?;
        store.connection.lock().unwrap().execute_batch(
            "ALTER TABLE metadata_records DROP COLUMN generation;
            DROP TABLE metadata_record_deletions; PRAGMA user_version=1;",
        )?;
        let upgraded = MetadataStore::load(&directory.path().join("metadata.db"), true)?;
        assert_eq!(upgraded.snapshot()?.generation(), 2);
        assert_eq!(upgraded.pending_preparation()?.unwrap().generation, 2);
        assert!(matches!(
            owner.commit(),
            Err(MetadataError::ConcurrentWrite)
        ));
        let recovered = scoped_owner(&upgraded);
        assert_eq!(recovered.resume_preparation(token)?, b"upgrade intent");
        assert_eq!(
            recovered.scope(ROOT, ROOT).record("state", b"")?,
            Some(vec![2])
        );
        assert_eq!(recovered.commit()?, 3);
        assert_eq!(
            upgraded.snapshot()?.record(ROOT, ROOT, "state", b"")?,
            Some(vec![2])
        );
        Ok(())
    }

    #[test]
    fn shared_projection_reads_merge_pending_updates_and_deletions() -> TestResult {
        let (_directory, store) = scoped_database();
        let reader = scoped_owner(&store);
        let writer = scoped_owner(&store);
        writer
            .scope(ROOT, ROOT)
            .set_record("refs", b"a", Some(vec![1]))?;
        writer.commit()?;
        let scope = reader.scope(ROOT, ROOT);
        assert!(matches!(
            scope.records("refs", b""),
            Err(MetadataError::ConcurrentWrite)
        ));
        assert!(scope.has_latest_records("refs")?);
        scope.set_record("refs", b"a", None)?;
        assert!(!scope.has_latest_records("refs")?);
        scope.set_record("refs", b"b", Some(vec![2]))?;
        assert!(scope.has_latest_records("refs")?);
        assert_eq!(
            scope.latest_records("refs", b"")?,
            vec![(b"b".to_vec(), vec![2])]
        );
        Ok(())
    }

    #[test]
    fn owner_refreshes_after_waiting_without_discarding_prepared_writes() -> TestResult {
        let (_file, store) = database();
        let mut owner = store.session()?;
        owner.enable_lazy_preparation()?;
        let scope = owner.scope(ROOT, ROOT);
        let mut other = store.batch()?;
        other.set_record(ROOT, ROOT, "checkout", b"", Some(vec![1]));
        other.commit()?;
        assert!(matches!(
            scope.record("checkout", b""),
            Err(MetadataError::ConcurrentWrite)
        ));
        owner.refresh_read_view()?;
        assert_eq!(scope.record("checkout", b"")?, Some(vec![1]));
        scope.set_record("checkout", b"", Some(vec![2]))?;
        assert!(matches!(
            owner.refresh_read_view(),
            Err(MetadataError::OperationState)
        ));
        assert_eq!(scope.record("checkout", b"")?, Some(vec![2]));
        owner.commit()?;
        assert_eq!(scope.record("checkout", b"")?, Some(vec![2]));
        Ok(())
    }

    #[test]
    fn interrupted_filesystem_preparation_preserves_old_state_and_blocks_writers() -> TestResult {
        let (file, store) = database();
        let owner = store.session()?;
        owner.begin()?;
        let root = owner.scope(ROOT, [1; 16]);
        let child = owner.scope([2; 16], [1; 16]);
        root.set_record("checkout", b"", Some(vec![3]))?;
        child.set_record("checkout", b"", Some(vec![4]))?;
        child.insert_object("git-extra", b"commit", vec![5])?;
        let token = owner.prepare_filesystem(b"versioned recovery intent")?;
        assert_eq!(store.snapshot()?.generation(), 0);
        assert!(
            store
                .snapshot()?
                .record(ROOT, [1; 16], "checkout", b"")?
                .is_none()
        );
        assert!(
            store
                .snapshot()?
                .object([2; 16], "git-extra", b"commit")?
                .is_none()
        );
        let mut competing = store.batch()?;
        competing.set_record(ROOT, ROOT, "other", b"", Some(vec![1]));
        assert!(matches!(
            competing.commit(),
            Err(MetadataError::RecoveryRequired)
        ));
        owner.abort();
        assert!(matches!(
            root.record("checkout", b""),
            Err(MetadataError::OperationState)
        ));
        drop(owner);
        drop(store);

        let store = MetadataStore::load(file.path(), true)?;
        let pending = store.pending_preparation()?.unwrap();
        assert_eq!(pending.token, token);
        assert_eq!(pending.intent, b"versioned recovery intent");
        let recovered = store.session()?;
        assert!(matches!(
            recovered.resume_preparation([9; 16]),
            Err(MetadataError::PreparationChanged)
        ));
        assert_eq!(recovered.resume_preparation(token)?, pending.intent);
        assert_eq!(
            recovered.scope([2; 16], [1; 16]).record("checkout", b"")?,
            Some(vec![4])
        );
        assert_eq!(recovered.commit()?, 1);
        assert!(store.pending_preparation()?.is_none());
        assert_eq!(
            store.snapshot()?.record(ROOT, [1; 16], "checkout", b"")?,
            Some(vec![3])
        );
        assert_eq!(
            store
                .snapshot()?
                .record([2; 16], [1; 16], "checkout", b"")?,
            Some(vec![4])
        );
        assert_eq!(
            store.snapshot()?.object([2; 16], "git-extra", b"commit")?,
            Some(vec![5])
        );
        Ok(())
    }

    #[test]
    fn filesystem_checkpoint_updates_and_failed_publication_remain_recoverable() -> TestResult {
        let (_file, store) = database();
        let owner = store.session()?;
        owner.begin()?;
        let scope = owner.scope(ROOT, ROOT);
        scope.set_record("checkout", b"", Some(vec![1]))?;
        let token = owner.prepare_filesystem(b"step one")?;
        scope.set_record("checkout", b"", Some(vec![2]))?;
        assert_eq!(owner.prepare_filesystem(b"step two")?, token);
        store.connection.lock().unwrap().execute_batch(
            "CREATE TRIGGER fail_publication BEFORE INSERT ON metadata_records
             BEGIN SELECT RAISE(ABORT,'injected failure'); END;",
        )?;
        assert!(owner.commit().is_err());
        assert_eq!(store.pending_preparation()?.unwrap().intent, b"step two");
        assert_eq!(store.snapshot()?.generation(), 0);
        store
            .connection
            .lock()
            .unwrap()
            .execute_batch("DROP TRIGGER fail_publication")?;
        let retry = store.session()?;
        retry.resume_preparation(token)?;
        assert_eq!(
            retry.scope(ROOT, ROOT).record("checkout", b"")?,
            Some(vec![2])
        );
        retry.commit()?;
        assert!(store.pending_preparation()?.is_none());
        Ok(())
    }

    #[test]
    fn empty_filesystem_preparation_requires_explicit_finish_and_cannot_be_replayed() -> TestResult
    {
        let (_file, store) = database();
        let owner = store.session()?;
        owner.begin()?;
        let token = owner.prepare_filesystem(b"filesystem-only operation")?;
        assert!(owner.has_pending_changes());
        let stale_recovery = store.session()?;
        stale_recovery.resume_preparation(token)?;
        assert_eq!(owner.commit()?, 1);
        assert!(matches!(
            stale_recovery.commit(),
            Err(MetadataError::ConcurrentWrite)
        ));
        assert!(store.pending_preparation()?.is_none());
        let no_longer_pending = store.session()?;
        assert!(matches!(
            no_longer_pending.resume_preparation(token),
            Err(MetadataError::PreparationChanged)
        ));
        Ok(())
    }
    struct TestDatabase {
        file: tempfile::NamedTempFile,
        _directory: tempfile::TempDir,
    }

    impl TestDatabase {
        fn path(&self) -> &Path {
            self.file.path()
        }
    }

    fn database() -> (TestDatabase, MetadataStore) {
        let directory = tempfile::tempdir().unwrap();
        let file = tempfile::NamedTempFile::new_in(directory.path()).unwrap();
        let store = MetadataStore::initialize(file.path()).unwrap();
        (
            TestDatabase {
                file,
                _directory: directory,
            },
            store,
        )
    }

    #[test]
    fn publishes_all_modules_in_one_generation() -> TestResult {
        let (file, store) = database();
        let mut batch = store.batch()?;
        for module in 0..65 {
            let identity = [module; 16];
            batch.insert_object(identity, "extra", b"commit", vec![module])?;
            batch.insert_object(identity, "view", b"view-id", vec![module])?;
            batch.set_record(identity, ROOT, "checkout", b"", Some(vec![module]));
            assert_eq!(
                batch.object(identity, "extra", b"commit")?,
                Some(vec![module])
            );
            assert_eq!(
                store.snapshot()?.object(identity, "extra", b"commit")?,
                None
            );
        }
        assert_eq!(batch.commit()?, 1);
        drop(store);

        let store = MetadataStore::load(file.path(), false)?;
        let snapshot = store.snapshot()?;
        assert_eq!(snapshot.generation(), 1);
        for module in 0..65 {
            assert_eq!(
                snapshot.record([module; 16], ROOT, "checkout", b"")?,
                Some(vec![module])
            );
        }
        assert!(matches!(store.batch(), Err(MetadataError::ReadOnly)));
        Ok(())
    }

    #[test]
    fn workspace_isolation_and_noop_publication() -> TestResult {
        let (file, store) = database();
        let mut batch = store.batch()?;
        batch.set_record(ROOT, [1; 16], "files", b"a", Some(vec![1]));
        batch.set_record(ROOT, [2; 16], "files", b"a", Some(vec![2]));
        batch.commit()?;
        let before = std::fs::read(file.path())?;

        let mut batch = store.batch()?;
        batch.set_record(ROOT, [1; 16], "files", b"a", Some(vec![1]));
        batch.set_record(ROOT, [2; 16], "files", b"missing", None);
        assert_eq!(batch.commit()?, 1);
        assert_eq!(std::fs::read(file.path())?, before);
        let snapshot = store.snapshot()?;
        assert_eq!(
            snapshot.record(ROOT, [1; 16], "files", b"a")?,
            Some(vec![1])
        );
        assert_eq!(
            snapshot.record(ROOT, [2; 16], "files", b"a")?,
            Some(vec![2])
        );

        let mut batch = store.batch()?;
        batch.set_record(ROOT, [1; 16], "files", b"a", None);
        assert_eq!(batch.record(ROOT, [1; 16], "files", b"a")?, None);
        batch.commit()?;
        assert_eq!(
            store.snapshot()?.record(ROOT, [1; 16], "files", b"a")?,
            None
        );
        Ok(())
    }

    #[test]
    fn competing_writer_invalidates_reads_and_publication() -> TestResult {
        let (file, store) = database();
        let other = MetadataStore::load(file.path(), true)?;
        let snapshot = store.snapshot()?;
        let mut stale = store.batch()?;
        stale.set_record(ROOT, ROOT, "checkout", b"", Some(vec![1]));
        let mut winner = other.batch()?;
        winner.set_record(ROOT, ROOT, "checkout", b"", Some(vec![2]));
        winner.commit()?;
        assert!(matches!(
            snapshot.record(ROOT, ROOT, "checkout", b""),
            Err(MetadataError::ConcurrentWrite)
        ));
        assert!(matches!(
            stale.commit(),
            Err(MetadataError::ConcurrentWrite)
        ));
        assert_eq!(
            store.snapshot()?.record(ROOT, ROOT, "checkout", b"")?,
            Some(vec![2])
        );
        Ok(())
    }

    #[test]
    fn failed_sql_rolls_back_every_module() -> TestResult {
        let (_file, store) = database();
        store.connection.lock().unwrap().execute_batch(
            "CREATE TRIGGER reject_second BEFORE INSERT ON metadata_records
             WHEN NEW.key=x'62' BEGIN SELECT RAISE(ABORT,'injected failure'); END;",
        )?;
        let mut batch = store.batch()?;
        batch.insert_object(ROOT, "extra", b"commit", vec![1])?;
        batch.set_record([1; 16], ROOT, "checkout", b"a", Some(vec![1]));
        batch.set_record([2; 16], ROOT, "checkout", b"b", Some(vec![2]));
        assert!(batch.commit().is_err());
        let snapshot = store.snapshot()?;
        assert_eq!(snapshot.generation(), 0);
        assert_eq!(snapshot.object(ROOT, "extra", b"commit")?, None);
        assert_eq!(snapshot.record([1; 16], ROOT, "checkout", b"a")?, None);
        Ok(())
    }

    #[test]
    fn immutable_collision_and_abandoned_batch_do_not_publish() -> TestResult {
        let (_file, store) = database();
        let mut batch = store.batch()?;
        batch.insert_object(ROOT, "extra", b"commit", vec![1])?;
        assert!(matches!(
            batch.insert_object(ROOT, "extra", b"commit", vec![2]),
            Err(MetadataError::ObjectCollision)
        ));
        drop(batch);
        assert_eq!(store.snapshot()?.object(ROOT, "extra", b"commit")?, None);
        let mut batch = store.batch()?;
        batch.insert_object(ROOT, "extra", b"commit", vec![1])?;
        batch.commit()?;
        let mut batch = store.batch()?;
        batch.insert_object(ROOT, "extra", b"commit", vec![1])?;
        assert_eq!(batch.commit()?, 1);
        assert!(matches!(
            store
                .batch()?
                .insert_object(ROOT, "extra", b"commit", vec![2]),
            Err(MetadataError::ObjectCollision)
        ));
        Ok(())
    }

    #[test]
    fn load_never_creates_or_silently_reinitializes() -> TestResult {
        let directory = tempfile::tempdir()?;
        let missing = directory.path().join("missing");
        assert!(MetadataStore::load(&missing, false).is_err());
        assert!(MetadataStore::load(&missing, true).is_err());
        assert!(!missing.exists());
        let (file, store) = database();
        store
            .connection
            .lock()
            .unwrap()
            .pragma_update(None, "user_version", 999)?;
        drop(store);
        assert!(matches!(
            MetadataStore::load(file.path(), false),
            Err(MetadataError::Version(999))
        ));
        assert!(MetadataStore::initialize(file.path()).is_err());
        Ok(())
    }

    #[test]
    fn updating_one_file_does_not_rewrite_its_siblings() -> TestResult {
        let (_file, store) = database();
        let mut initial = store.batch()?;
        for index in 0_u32..10_000 {
            initial.set_record(
                [7; 16],
                [9; 16],
                "files",
                &index.to_be_bytes(),
                Some(vec![1]),
            );
        }
        initial.commit()?;
        store.connection.lock().unwrap().execute_batch(
            "CREATE TRIGGER forbid_sibling_updates BEFORE UPDATE ON metadata_records
             WHEN OLD.key!=x'0000002a' BEGIN SELECT RAISE(ABORT,'rewrote sibling'); END;",
        )?;

        // Backends can retain the same owner connection without borrowing a CLI helper.
        let backend_store = store.clone();
        let mut update = backend_store.batch()?;
        drop(backend_store);
        update.set_record(
            [7; 16],
            [9; 16],
            "files",
            &42_u32.to_be_bytes(),
            Some(vec![2]),
        );
        update.commit()?;
        let snapshot = store.snapshot()?;
        assert_eq!(snapshot.generation(), 2);
        assert_eq!(
            snapshot.record([7; 16], [9; 16], "files", &42_u32.to_be_bytes())?,
            Some(vec![2])
        );
        assert_eq!(
            snapshot.record([7; 16], [9; 16], "files", &43_u32.to_be_bytes())?,
            Some(vec![1])
        );
        Ok(())
    }

    #[test]
    fn generation_exhaustion_rolls_back_prepared_objects() -> TestResult {
        let (_file, store) = database();
        store.connection.lock().unwrap().execute(
            "UPDATE metadata_owner SET generation=?1 WHERE id=1",
            [i64::MAX],
        )?;
        let mut batch = store.batch()?;
        batch.insert_object(ROOT, "operation", b"new", vec![1])?;
        batch.set_record(ROOT, ROOT, "checkout", b"", Some(vec![1]));
        assert!(batch.commit().is_err());
        let snapshot = store.snapshot()?;
        assert_eq!(snapshot.generation(), i64::MAX);
        assert_eq!(snapshot.object(ROOT, "operation", b"new")?, None);
        assert_eq!(snapshot.record(ROOT, ROOT, "checkout", b"")?, None);
        Ok(())
    }

    #[test]
    fn key_enumeration_respects_namespace_prefix_and_unpublished_changes() -> TestResult {
        let (_file, store) = database();
        let mut batch = store.batch()?;
        for key in [b"a/1".as_slice(), b"a/2", b"b/1", &[255, 255]] {
            batch.insert_object([1; 16], "view", key, vec![1])?;
            batch.set_record([1; 16], ROOT, "files", key, Some(vec![1]));
        }
        batch.insert_object([2; 16], "view", b"a/foreign", vec![1])?;
        batch.set_record([1; 16], [2; 16], "files", b"a/foreign", Some(vec![1]));
        assert_eq!(
            batch.object_keys([1; 16], "view", b"a/")?,
            vec![b"a/1".to_vec(), b"a/2".to_vec()]
        );
        batch.commit()?;
        let mut update = store.batch()?;
        update.set_record([1; 16], ROOT, "files", b"a/1", None);
        update.set_record([1; 16], ROOT, "files", b"a/3", Some(vec![1]));
        assert_eq!(
            update.record_keys([1; 16], ROOT, "files", b"a/")?,
            vec![b"a/2".to_vec(), b"a/3".to_vec()]
        );
        assert_eq!(
            store.snapshot()?.object_keys([1; 16], "view", &[255])?,
            vec![vec![255, 255]]
        );
        assert!(
            store
                .snapshot()?
                .object_keys([1; 16], "operation", b"")?
                .is_empty()
        );
        assert_eq!(
            store.snapshot()?.object_keys([1; 16], "view", b"")?.len(),
            4
        );
        update.commit()?;
        assert_eq!(
            store
                .snapshot()?
                .record_keys([1; 16], ROOT, "files", b"a/")?,
            vec![b"a/2".to_vec(), b"a/3".to_vec()]
        );
        Ok(())
    }

    #[test]
    fn object_collection_merges_pending_values_in_its_namespace() -> TestResult {
        let (_file, store) = database();
        let mut batch = store.batch()?;
        batch.insert_object([1; 16], "extra", b"a/1", vec![1])?;
        batch.insert_object([1; 16], "extra", b"a/2", vec![2])?;
        batch.insert_object([1; 16], "other", b"a/foreign", vec![3])?;
        batch.insert_object([2; 16], "extra", b"a/foreign", vec![4])?;
        batch.insert_object([1; 16], "extra", &[255, 255], vec![5])?;
        batch.commit()?;
        let mut update = store.batch()?;
        update.remove_object([1; 16], "extra", b"a/1");
        update.insert_object([1; 16], "extra", b"a/3", vec![6])?;
        let expected = vec![(b"a/2".to_vec(), vec![2]), (b"a/3".to_vec(), vec![6])];
        assert_eq!(update.objects([1; 16], "extra", b"a/")?, expected);
        assert_eq!(store.snapshot()?.objects([1; 16], "extra", &[255])?,
            vec![(vec![255, 255], vec![5])]);
        assert_eq!(store.snapshot()?.objects([1; 16], "extra", b"a/")?,
            vec![(b"a/1".to_vec(), vec![1]), (b"a/2".to_vec(), vec![2])]);
        update.commit()?;
        assert_eq!(store.snapshot()?.objects([1; 16], "extra", b"a/")?, expected);
        Ok(())
    }

    #[test]
    fn module_scopes_share_owner_publication_and_cannot_commit_independently() -> TestResult {
        let (_file, store) = database();
        let owner = store.session()?;
        let parent = owner.scope(ROOT, ROOT);
        let child = owner.scope([1; 16], ROOT);
        assert!(matches!(
            child.set_record("checkout", b"", Some(vec![1])),
            Err(MetadataError::OperationState)
        ));
        owner.begin()?;
        parent.insert_object("operation", b"op", vec![1])?;
        child.set_record("checkout", b"", Some(vec![2]))?;
        assert_eq!(child.clone().record("checkout", b"")?, Some(vec![2]));
        assert_eq!(
            store.snapshot()?.record([1; 16], ROOT, "checkout", b"")?,
            None
        );
        assert_eq!(owner.commit()?, 1);
        assert_eq!(parent.object("operation", b"op")?, Some(vec![1]));
        assert_eq!(child.record("checkout", b"")?, Some(vec![2]));
        assert!(matches!(owner.commit(), Err(MetadataError::OperationState)));
        owner.begin()?;
        child.set_record("checkout", b"", None)?;
        owner.abort();
        assert_eq!(child.record("checkout", b"")?, Some(vec![2]));
        owner.begin()?;
        child.set_record("checkout", b"", Some(vec![3]))?;
        drop(owner);
        assert!(matches!(
            child.record("checkout", b""),
            Err(MetadataError::OperationState)
        ));
        assert_eq!(
            store.snapshot()?.record([1; 16], ROOT, "checkout", b"")?,
            Some(vec![2])
        );
        Ok(())
    }

    #[test]
    fn failed_owner_publication_invalidates_all_provisional_scopes() -> TestResult {
        let (file, store) = database();
        let owner = store.session()?;
        let child = owner.scope([1; 16], ROOT);
        owner.begin()?;
        child.set_record("checkout", b"", Some(vec![1]))?;
        let other = MetadataStore::load(file.path(), true)?;
        let mut winner = other.batch()?;
        winner.set_record(ROOT, ROOT, "head", b"", Some(vec![2]));
        winner.commit()?;
        assert!(matches!(
            owner.commit(),
            Err(MetadataError::ConcurrentWrite)
        ));
        assert!(matches!(
            child.record("checkout", b""),
            Err(MetadataError::OperationState)
        ));
        assert_eq!(
            store.snapshot()?.record([1; 16], ROOT, "checkout", b"")?,
            None
        );
        Ok(())
    }

    #[test]
    fn sibling_updates_do_not_invalidate_unmodified_collections() -> TestResult {
        let (_file, store) = database();
        let owner = store.session()?;
        let first = owner.scope([1; 16], [1; 16]);
        let sibling = owner.scope([2; 16], [1; 16]);
        assert_eq!(first.record_revision("files")?, 0);
        owner.begin()?;
        first.set_record("files", b"a", Some(vec![1]))?;
        assert!(matches!(
            first.record_revision("files"),
            Err(MetadataError::OperationState)
        ));
        owner.commit()?;
        assert_eq!(first.record_revision("files")?, 1);
        owner.begin()?;
        sibling.set_record("files", b"a", Some(vec![2]))?;
        owner.commit()?;
        assert_eq!(first.record_revision("files")?, 1);
        assert_eq!(sibling.record_revision("files")?, 2);
        owner.begin()?;
        first.set_record("files", b"a", Some(vec![1]))?;
        owner.commit()?;
        assert_eq!(first.record_revision("files")?, 1);
        assert_eq!(first.records("files", b"")?, vec![(b"a".to_vec(), vec![1])]);
        Ok(())
    }

    #[test]
    fn owner_authorization_lazily_stages_without_independent_scope_commits() -> TestResult {
        let (file, store) = database();
        let mut owner = store.session()?;
        owner.enable_lazy_preparation()?;
        let child = owner.scope([1; 16], ROOT);
        assert!(!owner.has_pending_changes());
        child.insert_object("git-extra", b"commit", vec![1])?;
        assert!(owner.has_pending_changes());
        assert_eq!(
            store.snapshot()?.object([1; 16], "git-extra", b"commit")?,
            None
        );
        owner.commit()?;
        let snapshot = store.snapshot()?;
        let other = MetadataStore::load(file.path(), true)?;
        let mut other_batch = other.batch()?;
        other_batch.set_record([2; 16], ROOT, "files", b"path", Some(vec![2]));
        other_batch.commit()?;
        assert_eq!(
            snapshot.object([1; 16], "git-extra", b"commit")?,
            Some(vec![1])
        );
        child.set_record("files", b"path", Some(vec![3]))?;
        assert!(matches!(
            owner.commit(),
            Err(MetadataError::ConcurrentWrite)
        ));
        assert_eq!(
            store.snapshot()?.record([1; 16], ROOT, "files", b"path")?,
            None
        );
        Ok(())
    }
}
