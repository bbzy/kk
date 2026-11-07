// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Transactional working-copy state. Git tree IDs are metadata values, never
//! identities of the file-state collection or its individual rows.

use std::fs::File;
use std::io;
use std::io::Read as _;
use std::io::Seek as _;
use std::path::Path;

use prost::Message as _;
use rusqlite::Connection;
use rusqlite::OpenFlags;

use super::FileStatesMap;
use crate::protos::local_working_copy as proto;

const FORMAT: i64 = 1;

fn error(err: impl std::error::Error + Send + Sync + 'static) -> io::Error {
    io::Error::other(err)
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
