// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Direct fixture access to authoritative metadata, without CLI side effects.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jj_lib::managed_workspace_store::ManagedWorkspaceStore;
use jj_lib::metadata::{MetadataStore, ROOT};
use jj_lib::ref_name::{WorkspaceName, WorkspaceNameBuf};
use jj_lib::workspace_store::WorkspaceStore as _;
use testutils::TestResult;

fn repository(root: &Path) -> PathBuf {
    let metadata = root.join(".kk");
    let pointer = metadata.join("repo");
    if pointer.is_file() {
        let bytes = std::fs::read(&pointer).unwrap();
        metadata.join(jj_lib::file_util::path_from_bytes(&bytes).unwrap())
    } else {
        pointer
    }
}

/// Recognizes only the owner's database and its SQLite coordination files.
pub fn database_for_file(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    if !parent.ends_with(".kk/repo")
        || !matches!(
            path.file_name()?.to_str()?,
            "metadata.db" | "metadata.db-wal" | "metadata.db-shm"
        )
    {
        return None;
    }
    let database = parent.join("metadata.db");
    database.is_file().then_some(database)
}

/// Captures committed WAL contents, schema, generations and every table row.
/// Physical checkpointing and shared-memory lock bookkeeping are not data changes.
pub fn database_state(path: &Path) -> Vec<u8> {
    fn rows(connection: &rusqlite::Connection, sql: &str) -> Vec<String> {
        use rusqlite::types::ValueRef;
        let mut statement = connection.prepare(sql).unwrap();
        let columns = statement.column_count();
        let mut rows = statement
            .query_map([], |row| {
                let values = (0..columns)
                    .map(|column| {
                        Ok(match row.get_ref(column)? {
                            ValueRef::Null => serde_json::json!(["null"]),
                            ValueRef::Integer(value) => serde_json::json!(["integer", value]),
                            ValueRef::Real(value) => serde_json::json!(["real", value.to_bits()]),
                            ValueRef::Text(value) => {
                                serde_json::json!(["text", jj_lib::hex_util::encode_hex(value)])
                            }
                            ValueRef::Blob(value) => {
                                serde_json::json!(["blob", jj_lib::hex_util::encode_hex(value)])
                            }
                        })
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(serde_json::to_string(&values).unwrap())
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        rows.sort_unstable();
        rows
    }

    let mut connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let transaction = connection.transaction().unwrap();
    let schema = rows(
        &transaction,
        "SELECT type, name, tbl_name, sql FROM sqlite_schema",
    );
    let versions = ["user_version", "schema_version", "application_id"].map(|name| {
        transaction
            .pragma_query_value(None, name, |row| row.get::<_, i64>(0))
            .unwrap()
    });
    let storage = (
        ["journal_mode", "encoding"].map(|name| {
            transaction
                .pragma_query_value(None, name, |row| row.get::<_, String>(0))
                .unwrap()
        }),
        ["page_size", "auto_vacuum"].map(|name| {
            transaction
                .pragma_query_value(None, name, |row| row.get::<_, i64>(0))
                .unwrap()
        }),
    );
    let names = transaction
        .prepare("SELECT name FROM sqlite_schema WHERE type='table'")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let tables: BTreeMap<_, _> = names
        .into_iter()
        .map(|name| {
            let sql = format!("SELECT * FROM \"{}\"", name.replace('"', "\"\""));
            let contents = rows(&transaction, &sql);
            (name, contents)
        })
        .collect();
    serde_json::to_vec(&(versions, storage, schema, tables)).unwrap()
}

pub fn working_copy_record(root: &Path, kind: &str) -> Vec<u8> {
    let store = MetadataStore::load(&repository(root).join("metadata.db"), false).unwrap();
    let workspace = std::fs::read(root.join(".kk/working_copy/owner"))
        .unwrap()
        .try_into()
        .unwrap();
    store
        .snapshot()
        .unwrap()
        .record(ROOT, workspace, kind, b"")
        .unwrap()
        .unwrap()
}

#[derive(Debug, PartialEq, Eq)]
pub struct WorkingCopyTreeState {
    metadata: Vec<u8>,
    files: Vec<(Vec<u8>, Vec<u8>)>,
}

/// Includes both the tree header and every per-file row formerly in tree_state.
pub fn working_copy_tree_state(root: &Path) -> WorkingCopyTreeState {
    let store = MetadataStore::load(&repository(root).join("metadata.db"), false).unwrap();
    let workspace = std::fs::read(root.join(".kk/working_copy/owner"))
        .unwrap()
        .try_into()
        .unwrap();
    let snapshot = store.snapshot().unwrap();
    WorkingCopyTreeState {
        metadata: snapshot
            .record(ROOT, workspace, "tree-metadata", b"")
            .unwrap()
            .unwrap(),
        files: snapshot
            .records(ROOT, workspace, "file-states", b"")
            .unwrap(),
    }
}

pub fn set_working_copy_record(root: &Path, kind: &str, value: Vec<u8>) {
    let store = MetadataStore::load(&repository(root).join("metadata.db"), true).unwrap();
    let workspace = std::fs::read(root.join(".kk/working_copy/owner"))
        .unwrap()
        .try_into()
        .unwrap();
    let owner = store.session().unwrap();
    owner.begin().unwrap();
    owner
        .scope(ROOT, workspace)
        .set_record(kind, b"", Some(value))
        .unwrap();
    owner.commit().unwrap();
}

pub fn remove_operation(root: &Path, id: &str) {
    use jj_lib::object_id::ObjectId as _;
    let id = jj_lib::op_store::OperationId::try_from_hex(id).unwrap();
    let connection = rusqlite::Connection::open(repository(root).join("metadata.db")).unwrap();
    assert_eq!(
        connection
            .execute(
                "DELETE FROM metadata_objects WHERE module=?1 AND kind='operation' AND key=?2",
                rusqlite::params![ROOT.as_slice(), id.as_bytes()],
            )
            .unwrap(),
        1
    );
}

/// Deliberately bypasses immutable-object writes to exercise corruption errors.
pub fn corrupt_operation(root: &Path, id: &str, bytes: &[u8]) {
    use jj_lib::object_id::ObjectId as _;
    let id = jj_lib::op_store::OperationId::try_from_hex(id).unwrap();
    let connection = rusqlite::Connection::open(repository(root).join("metadata.db")).unwrap();
    assert_eq!(
        connection.execute(
            "UPDATE metadata_objects SET value=?1 WHERE module=?2 AND kind='operation' AND key=?3",
            rusqlite::params![bytes, ROOT.as_slice(), id.as_bytes()],
        ).unwrap(),
        1
    );
}

/// Replaces a published head while keeping the operation object and checkout.
pub fn replace_operation_head(root: &Path, old: &str, new: &str) -> TestResult {
    use jj_lib::object_id::ObjectId as _;
    use jj_lib::op_store::OperationId;

    let store = MetadataStore::load(&repository(root).join("metadata.db"), true)?;
    let owner = store.session()?;
    owner.begin()?;
    let scope = owner.scope(ROOT, ROOT);
    let old = OperationId::try_from_hex(old).unwrap();
    let new = OperationId::try_from_hex(new).unwrap();
    assert!(scope.record("op-heads", old.as_bytes())?.is_some());
    scope.set_record("op-heads", old.as_bytes(), None)?;
    scope.set_record("op-heads", new.as_bytes(), Some(Vec::new()))?;
    owner.commit()?;
    Ok(())
}

pub struct OwnerWorkspaceStore {
    repository: PathBuf,
}

impl OwnerWorkspaceStore {
    pub fn new(root: &Path) -> Self {
        Self {
            repository: repository(root),
        }
    }

    fn access<T>(
        &self,
        write: bool,
        action: impl FnOnce(&ManagedWorkspaceStore) -> TestResult<T>,
    ) -> TestResult<T> {
        let metadata = MetadataStore::load(&self.repository.join("metadata.db"), write)?;
        let owner = metadata.session()?;
        if write {
            owner.begin()?;
        }
        let store = ManagedWorkspaceStore::new(self.repository.clone(), owner.scope(ROOT, ROOT));
        let result = action(&store)?;
        if write {
            owner.commit()?;
        }
        Ok(result)
    }

    pub fn add(&self, name: &WorkspaceName, path: &Path) -> TestResult {
        self.access(true, |store| Ok(store.add(name, path)?))
    }

    pub fn forget_paths(&self, names: &[&WorkspaceName]) -> TestResult {
        self.access(true, |store| Ok(store.forget_paths(names)?))
    }

    pub fn get_workspace_path(&self, name: &WorkspaceName) -> TestResult<Option<PathBuf>> {
        self.access(false, |store| Ok(store.get_workspace_path(name)?))
    }

    pub fn workspace_paths(&self) -> TestResult<BTreeMap<WorkspaceNameBuf, PathBuf>> {
        self.access(false, |store| Ok(store.workspace_paths()?))
    }

    pub fn namespace(&self, name: &WorkspaceName) -> TestResult<String> {
        self.access(false, |store| {
            Ok(jj_lib::hex_util::encode_hex(
                &store.workspace_id(name)?.unwrap(),
            ))
        })
    }

    pub fn path_records(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        let metadata = MetadataStore::load(&self.repository.join("metadata.db"), false).unwrap();
        metadata
            .snapshot()
            .unwrap()
            .records(ROOT, ROOT, "workspace-paths", b"")
            .unwrap()
    }

    pub fn set_path_record(&self, key: &[u8], value: Option<Vec<u8>>) {
        let metadata = MetadataStore::load(&self.repository.join("metadata.db"), true).unwrap();
        let owner = metadata.session().unwrap();
        owner.begin().unwrap();
        owner
            .scope(ROOT, ROOT)
            .set_record("workspace-paths", key, value)
            .unwrap();
        owner.commit().unwrap();
    }
}

#[test]
fn database_snapshot_reads_wal_and_detects_generation_and_schema_changes() {
    let directory = testutils::new_temp_dir();
    let repository = directory.path().join(".kk/repo");
    std::fs::create_dir_all(&repository).unwrap();
    let database = repository.join("metadata.db");
    std::fs::File::create(&database).unwrap();
    drop(MetadataStore::initialize(&database).unwrap());
    let writer = rusqlite::Connection::open(&database).unwrap();
    writer.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    let before = database_state(&database);
    writer
        .execute(
            "INSERT INTO metadata_objects(module,kind,key,value) VALUES(?1,'fixture',?2,?3)",
            rusqlite::params![ROOT.as_slice(), b"key", b"uncheckpointed data"],
        )
        .unwrap();
    assert!(
        std::fs::metadata(repository.join("metadata.db-wal"))
            .unwrap()
            .len()
            > 0
    );
    let committed = database_state(&database);
    assert_ne!(committed, before);
    writer
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    assert_eq!(database_state(&database), committed);
    writer
        .execute("UPDATE metadata_owner SET generation=generation+1", [])
        .unwrap();
    let next_generation = database_state(&database);
    assert_ne!(next_generation, committed);
    writer
        .execute_batch("CREATE TABLE additional_data(value BLOB);")
        .unwrap();
    let new_schema = database_state(&database);
    assert_ne!(new_schema, next_generation);
    writer
        .execute(
            "INSERT INTO additional_data VALUES(?1)",
            [b"additional row".as_slice()],
        )
        .unwrap();
    assert_ne!(database_state(&database), new_schema);
    let before_mode_change = database_state(&database);
    writer
        .pragma_update(None, "journal_mode", "DELETE")
        .unwrap();
    assert_ne!(database_state(&database), before_mode_change);

    assert_eq!(
        database_for_file(&repository.join("metadata.db-wal")),
        Some(database)
    );
    let ordinary = directory.path().join("metadata.db");
    std::fs::write(&ordinary, "ordinary tracked file").unwrap();
    assert_eq!(database_for_file(&ordinary), None);
}
