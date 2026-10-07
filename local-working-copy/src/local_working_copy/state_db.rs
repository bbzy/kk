// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Transactional working-copy state. Git tree IDs are metadata values, never
//! identities of the file-state collection or its individual rows.

use std::fs::File;
use std::io;
use std::io::Read as _;
use std::io::Seek as _;
use std::path::Path;

use jj_local_util::metadata::MetadataScope;
use prost::Message as _;
use rusqlite::Connection;
use rusqlite::OpenFlags;

use super::FileStatesMap;
use crate::protos::local_working_copy as proto;

const FORMAT: i64 = 1;

pub(super) fn managed_source(scope: &MetadataScope) -> Option<super::file_state_cache::Signature> {
    let collection = scope.record("file-collection", b"").ok()??;
    let token = scope.record("file-cache-token", b"").ok()??;
    Some(super::file_state_cache::Signature::managed(
        collection.as_slice().try_into().ok()?,
        token.as_slice().try_into().ok()?,
    ))
}

/// Reads authoritative metadata from the owner, without opening a child database.
pub(super) fn managed_metadata(scope: &MetadataScope) -> io::Result<proto::TreeState> {
    let bytes = scope
        .record("tree-metadata", b"")
        .map_err(error)?
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "Missing owner-managed tree state")
        })?;
    proto::TreeState::decode(bytes.as_slice()).map_err(error)
}

/// Loads a working copy's file rows in a single indexed collection read.
pub(super) fn load_managed(scope: &MetadataScope) -> io::Result<(proto::TreeState, FileStatesMap)> {
    let metadata = managed_metadata(scope)?;
    let records = scope.records("file-states", b"").map_err(error)?;
    let mut files = Vec::with_capacity(records.len());
    for (path, bytes) in records {
        let path = String::from_utf8(path).map_err(error)?;
        jj_core::repo_path::RepoPath::from_internal_string(&path).map_err(error)?;
        files.push(proto::FileStateEntry {
            path,
            state: Some(proto::FileState::decode(bytes.as_slice()).map_err(error)?),
        });
    }
    Ok((metadata, FileStatesMap::from_proto(files, false)))
}

/// Stages metadata and dirty rows; publication and dirty-state acknowledgement
/// belong to the owner. No SQLite transaction is committed here.
pub(super) fn save_managed(
    scope: &MetadataScope,
    metadata: &proto::TreeState,
    files: &FileStatesMap,
) -> io::Result<()> {
    let initial = scope
        .record("file-collection", b"")
        .map_err(error)?
        .is_none();
    if initial {
        scope
            .set_record(
                "file-collection",
                b"",
                Some(rand::random::<[u8; 16]>().to_vec()),
            )
            .map_err(error)?;
    }
    let bytes = metadata.encode_to_vec();
    let changed = initial
        || files.reset_rows
        || !files.dirty_rows.is_empty()
        || scope
            .record("tree-metadata", b"")
            .map_err(error)?
            .as_deref()
            != Some(bytes.as_slice());
    if changed {
        // A cache can be prepared before the owner commits. Its random token
        // becomes authoritative in that same transaction; an aborted batch's
        // cache cannot match a later writer that obtains the same generation.
        scope
            .set_record(
                "file-cache-token",
                b"",
                Some(rand::random::<[u8; 16]>().to_vec()),
            )
            .map_err(error)?;
    }
    scope
        .set_record("tree-metadata", b"", Some(bytes))
        .map_err(error)?;
    if initial || files.reset_rows {
        for key in scope.record_keys("file-states", b"").map_err(error)? {
            scope.set_record("file-states", &key, None).map_err(error)?;
        }
        for entry in files.all().data.iter() {
            scope
                .set_record(
                    "file-states",
                    entry.path.as_bytes(),
                    Some(entry.proto_state().unwrap().encode_to_vec()),
                )
                .map_err(error)?;
        }
    } else {
        for (path, state) in &files.dirty_rows {
            let bytes = state
                .as_ref()
                .map(|state| super::file_state_to_proto(state).encode_to_vec());
            scope
                .set_record(
                    "file-states",
                    path.as_internal_file_string().as_bytes(),
                    bytes,
                )
                .map_err(error)?;
        }
    }
    Ok(())
}

fn error(err: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::other(err)
}

/// Imports existing state without scanning or checking out worktree files.
/// The caller holds the legacy working-copy lock and aborts the owner on error.
pub(super) fn stage_legacy(directory: &Path, scope: &MetadataScope) -> io::Result<()> {
    let path = directory.join("tree_state");
    let mut file = File::open(&path)?;
    let (mut metadata, mut files, collection) = if is_database(&mut file)? {
        // load() also recovers a hot rollback journal before reading the rows.
        let (metadata, files) = load(&path)?;
        let connection = open(&path, false)?;
        let collection: Vec<u8> = connection
            .query_row("SELECT collection_id FROM metadata WHERE id=1", [], |row| {
                row.get(0)
            })
            .map_err(error)?;
        if collection.len() != 16 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Invalid legacy file collection identity",
            ));
        }
        (metadata, files, Some(collection))
    } else {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let mut metadata = proto::TreeState::decode(bytes.as_slice()).map_err(error)?;
        let mut paths = std::collections::HashSet::new();
        for entry in &metadata.file_states {
            jj_core::repo_path::RepoPath::from_internal_string(&entry.path).map_err(error)?;
            if entry.state.is_none() || !paths.insert(&entry.path) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid legacy file state row",
                ));
            }
        }
        let files = FileStatesMap::from_proto(std::mem::take(&mut metadata.file_states), false);
        (metadata, files, None)
    };
    // Large pending-LFS records can live in a validated disposable cache. If it
    // is absent, preserve None so the normal reader performs safe rediscovery.
    if metadata.pending_lfs_checkout.is_none()
        && cache_safe(directory)
        && let Some(signature) = super::file_state_cache::source_signature(&path)
        && let Some((cached, _)) = super::file_state_cache::load(directory, signature)
    {
        metadata.pending_lfs_checkout = cached.pending_lfs_checkout;
    }
    // A module's observation root and inherited configuration can change when
    // ownership changes. Revalidate on first use instead of certifying old input.
    metadata.watchman_clock = None;
    metadata.conversion_fingerprint = None;
    metadata.is_file_states_sorted = true;
    files.reset_rows = true;
    save_managed(scope, &metadata, &files)?;
    if let Some(collection) = collection {
        scope
            .set_record("file-collection", b"", Some(collection))
            .map_err(error)?;
    }
    // Do not advance the racy-file boundary to the migration time.
    scope
        .set_record("snapshot-mtime", b"", Some(0_i64.to_le_bytes().to_vec()))
        .map_err(error)
}

pub(super) fn is_database(file: &mut File) -> io::Result<bool> {
    let mut header = [0; 16];
    let result = file.read_exact(&mut header);
    file.rewind()?;
    match result {
        Ok(()) => Ok(&header == b"SQLite format 3\0"),
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(err) => Err(err),
    }
}

/// Includes SQLite's transaction change counter even on filesystems whose
/// timestamps cannot distinguish successive in-place commits.
pub fn revision(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut file = File::open(path)?;
    if !is_database(&mut file)? {
        return Ok(None);
    }
    let mut header = vec![0; 100];
    file.read_exact(&mut header)?;
    Ok(Some(header))
}

pub(super) fn cache_safe(directory: &Path) -> bool {
    // A hot rollback journal must be recovered before trusting derived views.
    !directory.join("tree_state-journal").exists()
}

fn open(path: &Path, write: bool) -> io::Result<Connection> {
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let connection = Connection::open_with_flags(path, flags).map_err(error)?;
    let version: i64 = connection
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(error)?;
    if version != FORMAT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "unsupported working-copy state database version",
        ));
    }
    Ok(connection)
}

pub(super) fn metadata(path: &Path) -> io::Result<proto::TreeState> {
    let recovery = path.with_file_name("tree_state-journal").exists();
    let connection = open(path, recovery)?;
    let bytes: Vec<u8> = connection
        .query_row("SELECT state FROM metadata WHERE id=1", [], |row| {
            row.get(0)
        })
        .map_err(error)?;
    proto::TreeState::decode(bytes.as_slice()).map_err(error)
}

pub(super) fn load(path: &Path) -> io::Result<(proto::TreeState, FileStatesMap)> {
    let recovery = path.with_file_name("tree_state-journal").exists();
    let mut connection = open(path, recovery)?;
    let transaction = connection.transaction().map_err(error)?;
    let bytes: Vec<u8> = transaction
        .query_row("SELECT state FROM metadata WHERE id=1", [], |row| {
            row.get(0)
        })
        .map_err(error)?;
    let metadata = proto::TreeState::decode(bytes.as_slice()).map_err(error)?;
    let mut statement = transaction
        .prepare("SELECT path,state FROM files")
        .map_err(error)?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .map_err(error)?;
    let mut files = Vec::new();
    for row in rows {
        let (path, bytes) = row.map_err(error)?;
        jj_core::repo_path::RepoPath::from_internal_string(&path).map_err(error)?;
        files.push(proto::FileStateEntry {
            path,
            state: Some(proto::FileState::decode(bytes.as_slice()).map_err(error)?),
        });
    }
    Ok((metadata, FileStatesMap::from_proto(files, false)))
}

/// Changes metadata and all affected file rows in the same durable transaction.
/// The initial legacy import is published by an atomic rename.
pub(super) fn save(
    directory: &Path,
    metadata: &proto::TreeState,
    files: &FileStatesMap,
) -> io::Result<()> {
    let path = directory.join("tree_state");
    let existing = match File::open(&path) {
        Ok(mut file) => is_database(&mut file)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    if existing {
        let mut connection = open(&path, true)?;
        write(&mut connection, metadata, files, false)?;
    } else {
        let temporary = tempfile::NamedTempFile::new_in(directory)?;
        let mut connection = Connection::open(temporary.path()).map_err(error)?;
        connection.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
            CREATE TABLE metadata(id INTEGER PRIMARY KEY CHECK(id=1), collection_id BLOB NOT NULL, state BLOB NOT NULL);
            CREATE TABLE files(path TEXT PRIMARY KEY, state BLOB NOT NULL) WITHOUT ROWID;
            PRAGMA user_version=1;").map_err(error)?;
        write(&mut connection, metadata, files, true)?;
        drop(connection);
        temporary.persist(&path).map_err(|err| err.error)?;
    }
    Ok(())
}

fn write(
    connection: &mut Connection,
    metadata: &proto::TreeState,
    files: &FileStatesMap,
    initial: bool,
) -> io::Result<()> {
    connection
        .pragma_update(None, "synchronous", "FULL")
        .map_err(error)?;
    let transaction = connection.transaction().map_err(error)?;
    let bytes = metadata.encode_to_vec();
    if initial {
        let identity: [u8; 16] = rand::random();
        transaction
            .execute(
                "INSERT INTO metadata VALUES(1,?1,?2)",
                rusqlite::params![identity.as_slice(), bytes],
            )
            .map_err(error)?;
    } else {
        transaction
            .execute(
                "UPDATE metadata SET state=?1 WHERE id=1 AND state!=?1",
                [bytes],
            )
            .map_err(error)?;
    }
    if initial || files.reset_rows {
        transaction
            .execute("DELETE FROM files", [])
            .map_err(error)?;
        let mut insert = transaction
            .prepare("INSERT INTO files VALUES(?1,?2)")
            .map_err(error)?;
        for entry in files.all().data.iter() {
            insert
                .execute(rusqlite::params![
                    entry.path,
                    entry.proto_state().unwrap().encode_to_vec()
                ])
                .map_err(error)?;
        }
    } else {
        let mut insert = transaction.prepare("INSERT INTO files VALUES(?1,?2) ON CONFLICT(path) DO UPDATE SET state=excluded.state WHERE state!=excluded.state").map_err(error)?;
        let mut delete = transaction
            .prepare("DELETE FROM files WHERE path=?1")
            .map_err(error)?;
        for (path, state) in &files.dirty_rows {
            let path = path.as_internal_file_string();
            if let Some(state) = state {
                insert
                    .execute(rusqlite::params![
                        path,
                        super::file_state_to_proto(state).encode_to_vec()
                    ])
                    .map_err(error)?;
            } else {
                delete.execute([path]).map_err(error)?;
            }
        }
    }
    transaction.commit().map_err(error)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;

    use super::*;
    use crate::local_working_copy::FileState;
    use jj_core::repo_path::RepoPathBuf;

    fn path(name: &str) -> RepoPathBuf {
        RepoPathBuf::from_internal_string(name).unwrap()
    }

    #[test_case::test_case(0; "valid")]
    #[test_case::test_case(1; "missing")]
    #[test_case::test_case(2; "corrupt")]
    fn legacy_import_recovers_offloaded_pending_only_from_valid_cache(
        cache_state: u8,
    ) -> testutils::TestResult {
        use jj_local_util::metadata::MetadataStore;
        let directory = testutils::new_temp_dir();
        let metadata = proto::TreeState {
            tree_ids: vec![vec![1; 20]],
            ..Default::default()
        };
        let mut files = FileStatesMap::new();
        files.merge_in(
            (0..1500)
                .map(|i| (path(&format!("file{i:04}")), FileState::placeholder()))
                .collect(),
            &HashSet::new(),
        );
        save(directory.path(), &metadata, &files)?;
        let mut cached = metadata.clone();
        let pending = proto::PendingLfsCheckout {
            files: vec![proto::PendingLfsFile {
                path: "pending".to_owned(),
                pointer: vec![7; 128 * 1024],
            }],
        }
        .encode_to_vec();
        cached.pending_lfs_checkout = Some(pending.clone());
        let signature =
            super::super::file_state_cache::source_signature(&directory.path().join("tree_state"))
                .unwrap();
        super::super::file_state_cache::save(
            directory.path(),
            &mut cached,
            files.all().data,
            signature,
            false,
            false,
        );
        let cache = directory.path().join("tree_state.cache");
        assert!(cache.exists());
        match cache_state {
            1 => fs::remove_file(&cache)?,
            2 => fs::write(&cache, b"damaged")?,
            _ => {}
        }
        let database = tempfile::NamedTempFile::new_in(directory.path())?;
        let store = MetadataStore::initialize(database.path())?;
        let owner = store.session()?;
        let scope = owner.scope([1; 16], [2; 16]);
        owner.begin()?;
        stage_legacy(directory.path(), &scope)?;
        owner.commit()?;
        assert_eq!(
            managed_metadata(&scope)?.pending_lfs_checkout,
            (cache_state == 0).then_some(pending)
        );
        assert_eq!(load_managed(&scope)?.1.data, files.data);
        assert!(metadata.pending_lfs_checkout.is_none());
        Ok(())
    }

    #[test_case::test_case(false; "protobuf")]
    #[test_case::test_case(true; "sqlite")]
    fn legacy_import_preserves_checkout_rows_sparse_and_pending(
        sqlite: bool,
    ) -> testutils::TestResult {
        use crate::local_working_copy::LocalWorkingCopy;
        use jj_core::object_id::ObjectId as _;
        use jj_local_util::metadata::MetadataStore;

        let directory = testutils::new_temp_dir();
        let state_path = directory.path().join("working_copy");
        fs::create_dir(&state_path)?;
        fs::write(directory.path().join("dirty"), b"unsnapshotted edit")?;
        let mut metadata = proto::TreeState {
            tree_ids: vec![vec![1; 20]],
            sparse_patterns: Some(proto::SparsePatterns {
                prefixes: vec!["src".to_owned()],
            }),
            pending_lfs_checkout: Some(vec![10, 0]),
            watchman_clock: Some(proto::WatchmanClock {
                watchman_clock: Some(proto::watchman_clock::WatchmanClock::StringClock(
                    "old-clock".to_owned(),
                )),
            }),
            conversion_fingerprint: Some(42),
            ..Default::default()
        };
        let mut files = FileStatesMap::new();
        files.merge_in(
            vec![
                (path("src/a"), FileState::placeholder()),
                (path("src/b"), FileState::placeholder()),
            ],
            &HashSet::new(),
        );
        let collection: Option<Vec<u8>> = if sqlite {
            save(&state_path, &metadata, &files)?;
            Some(open(&state_path.join("tree_state"), false)?.query_row(
                "SELECT collection_id FROM metadata",
                [],
                |row| row.get(0),
            )?)
        } else {
            let mut legacy = metadata.clone();
            legacy.file_states = files.data.clone();
            legacy.file_states.reverse();
            fs::write(state_path.join("tree_state"), legacy.encode_to_vec())?;
            None
        };
        let checkout = proto::Checkout {
            operation_id: vec![2; 64],
            workspace_name: String::new(),
        };
        fs::write(state_path.join("checkout"), checkout.encode_to_vec())?;
        let original_tree = fs::read(state_path.join("tree_state"))?;
        let original_checkout = fs::read(state_path.join("checkout"))?;
        let database = tempfile::NamedTempFile::new_in(directory.path())?;
        let store = MetadataStore::initialize(database.path())?;
        let owner = store.session()?;
        let scope = owner.scope([1; 16], [2; 16]);
        owner.begin()?;
        let (operation, name) = LocalWorkingCopy::stage_legacy(&state_path, &scope)?;
        assert_eq!(operation.as_bytes(), checkout.operation_id);
        assert_eq!(name, jj_core::ref_name::WorkspaceName::DEFAULT);
        assert!(
            store
                .snapshot()?
                .record([1; 16], [2; 16], "tree-metadata", b"")?
                .is_none()
        );
        owner.abort();
        assert!(scope.record("checkout", b"")?.is_none());
        owner.begin()?;
        LocalWorkingCopy::stage_legacy(&state_path, &scope)?;
        LocalWorkingCopy::stage_legacy(&state_path, &scope)?;
        owner.commit()?;
        metadata.watchman_clock = None;
        metadata.conversion_fingerprint = None;
        metadata.is_file_states_sorted = true;
        let (imported, imported_files) = load_managed(&scope)?;
        assert_eq!(imported, metadata);
        assert_eq!(imported_files.data, files.data);
        if let Some(collection) = collection {
            assert_eq!(scope.record("file-collection", b"")?, Some(collection));
        }
        assert_eq!(
            scope.record("snapshot-mtime", b"")?,
            Some(0_i64.to_le_bytes().to_vec())
        );
        assert_eq!(fs::read(state_path.join("tree_state"))?, original_tree);
        assert_eq!(fs::read(state_path.join("checkout"))?, original_checkout);
        assert_eq!(
            fs::read(directory.path().join("dirty"))?,
            b"unsnapshotted edit"
        );
        Ok(())
    }

    #[test]
    fn managed_file_rows_follow_owner_commit_and_keep_collection_identity() -> testutils::TestResult
    {
        use jj_local_util::metadata::MetadataStore;
        use jj_local_util::metadata::ROOT;

        let file = tempfile::NamedTempFile::new()?;
        let store = MetadataStore::initialize(file.path())?;
        let owner = store.session()?;
        let scope = owner.scope([1; 16], [2; 16]);
        let metadata = proto::TreeState {
            tree_ids: vec![vec![1; 20]],
            pending_lfs_checkout: Some(vec![1, 2, 3]),
            ..Default::default()
        };
        let mut files = FileStatesMap::new();
        files.merge_in(
            vec![
                (path("a"), FileState::placeholder()),
                (path("b"), FileState::placeholder()),
            ],
            &HashSet::new(),
        );
        owner.begin()?;
        save_managed(&scope, &metadata, &files)?;
        assert_eq!(load_managed(&scope)?.0, metadata);
        assert_eq!(
            store
                .snapshot()?
                .record([1; 16], [2; 16], "tree-metadata", b"")?,
            None
        );
        owner.commit()?;
        let collection = scope.record("file-collection", b"")?;
        let (_, mut files) = load_managed(&scope)?;
        files.merge_in(
            vec![(
                path("a"),
                FileState {
                    size: 9,
                    ..FileState::placeholder()
                },
            )],
            &HashSet::from([path("b")]),
        );
        owner.begin()?;
        save_managed(&scope, &metadata, &files)?;
        owner.abort();
        let (_, original) = load_managed(&scope)?;
        assert!(original.all().contains_path(&path("b")));
        owner.begin()?;
        save_managed(&scope, &metadata, &files)?;
        owner.commit()?;
        let (loaded, changed) = load_managed(&scope)?;
        assert_eq!(loaded, metadata);
        assert_eq!(changed.all().get(&path("a")).unwrap().size, 9);
        assert!(!changed.all().contains_path(&path("b")));
        assert_eq!(scope.record("file-collection", b"")?, collection);
        assert_eq!(
            store.snapshot()?.record(ROOT, ROOT, "tree-metadata", b"")?,
            None
        );
        Ok(())
    }

    #[test]
    fn incremental_rows_keep_collection_identity_and_skip_unmodified_files() -> testutils::TestResult
    {
        let directory = tempfile::tempdir()?;
        let mut files = FileStatesMap::new();
        files.merge_in(
            (0..10_000)
                .map(|i| (path(&format!("file-{i:05}")), FileState::placeholder()))
                .collect(),
            &HashSet::new(),
        );
        let mut metadata = proto::TreeState::default();
        save(directory.path(), &metadata, &files)?;
        let database = directory.path().join("tree_state");
        let connection = open(&database, true)?;
        let identity: Vec<u8> =
            connection.query_row("SELECT collection_id FROM metadata", [], |row| row.get(0))?;
        connection.execute_batch("CREATE TABLE edits(path TEXT); CREATE TRIGGER updated AFTER UPDATE ON files BEGIN INSERT INTO edits VALUES(new.path); END; CREATE TRIGGER inserted AFTER INSERT ON files BEGIN INSERT INTO edits VALUES(new.path); END; CREATE TRIGGER deleted AFTER DELETE ON files BEGIN INSERT INTO edits VALUES(old.path); END;")?;
        let (_, mut files) = load(&database)?;
        let state = FileState {
            size: 7,
            ..FileState::placeholder()
        };
        files.merge_in(
            vec![
                (path("file-00001"), state.clone()),
                (path("file-00002"), state),
                (path("new-file"), FileState::placeholder()),
            ],
            &HashSet::from([path("file-00003")]),
        );
        metadata.tree_ids = vec![vec![1; 20]];
        save(directory.path(), &metadata, &files)?;
        assert_eq!(
            connection.query_row("SELECT count(*) FROM edits", [], |row| row.get::<_, i64>(0))?,
            4
        );
        let (loaded, files) = load(&database)?;
        assert_eq!(loaded, metadata);
        assert_eq!(files.all().get(&path("file-00001")).unwrap().size, 7);
        assert!(!files.all().contains_path(&path("file-00003")));
        assert_eq!(files.all().iter().len(), 10_000);
        metadata.tree_ids = vec![vec![2; 20]];
        save(directory.path(), &metadata, &files)?;
        assert_eq!(
            connection.query_row("SELECT count(*) FROM edits", [], |row| row.get::<_, i64>(0))?,
            4
        );
        assert_eq!(
            connection.query_row("SELECT collection_id FROM metadata", [], |row| row
                .get::<_, Vec<u8>>(0))?,
            identity
        );
        let before = fs::read(&database)?;
        save(directory.path(), &metadata, &files)?;
        assert_eq!(fs::read(database)?, before);
        Ok(())
    }

    #[test]
    fn failed_update_rolls_back_metadata_and_rows_for_retry() -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let metadata = proto::TreeState::default();
        save(directory.path(), &metadata, &FileStatesMap::new())?;
        let database = directory.path().join("tree_state");
        let connection = open(&database, true)?;
        connection.execute_batch("CREATE TRIGGER fail BEFORE INSERT ON files WHEN new.path='b' BEGIN SELECT RAISE(ABORT,'test failure'); END;")?;
        let (_, mut files) = load(&database)?;
        files.merge_in(
            vec![
                (path("a"), FileState::placeholder()),
                (path("b"), FileState::placeholder()),
            ],
            &HashSet::new(),
        );
        let changed = proto::TreeState {
            tree_ids: vec![vec![3; 20]],
            ..metadata.clone()
        };
        assert!(save(directory.path(), &changed, &files).is_err());
        let (old, old_files) = load(&database)?;
        assert_eq!(old, metadata);
        assert!(old_files.all().is_empty());
        connection.execute_batch("DROP TRIGGER fail")?;
        save(directory.path(), &changed, &files)?;
        let (actual, files) = load(&database)?;
        assert_eq!(actual, changed);
        assert_eq!(files.all().iter().len(), 2);
        Ok(())
    }

    #[test]
    fn legacy_import_and_unknown_database_version() -> testutils::TestResult {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("tree_state");
        let metadata = proto::TreeState {
            tree_ids: vec![vec![4; 20]],
            ..Default::default()
        };
        fs::write(&database, metadata.encode_to_vec())?;
        save(directory.path(), &metadata, &FileStatesMap::new())?;
        assert_eq!(load(&database)?.0, metadata);
        open(&database, true)?.pragma_update(None, "user_version", 2)?;
        assert!(load(&database).is_err());
        assert!(save(directory.path(), &metadata, &FileStatesMap::new()).is_err());
        Ok(())
    }
}
