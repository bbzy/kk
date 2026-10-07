use std::path::PathBuf;

// Export a state fixture to the legacy protobuf representation so wire-format
// compatibility/corruption tests can also seed a migrated working copy.
fn read_tree_state(path: impl AsRef<std::path::Path>) -> testutils::TestResult<Vec<u8>> {
    use prost::Message as _;
    let path = path.as_ref();
    let bytes = std::fs::read(path)?;
    if !bytes.starts_with(b"SQLite format 3\0") {
        return Ok(bytes);
    }
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let metadata: Vec<u8> =
        connection.query_row("SELECT state FROM metadata WHERE id=1", [], |row| {
            row.get(0)
        })?;
    let mut proto = jj_local_working_copy::protos::local_working_copy::TreeState::decode(metadata.as_slice())?;
    let mut query = connection.prepare("SELECT path,state FROM files")?;
    let rows = query.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    for row in rows {
        let (path, state) = row?;
        proto
            .file_states
            .push(jj_local_working_copy::protos::local_working_copy::FileStateEntry {
                path,
                state: Some(jj_local_working_copy::protos::local_working_copy::FileState::decode(
                    state.as_slice(),
                )?),
            });
    }
    proto.is_file_states_sorted = false;
    Ok(proto.encode_to_vec())
}

#[test]
fn test_no_forgotten_test_files() {
    let test_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests");
    testutils::assert_no_forgotten_test_files(&test_dir);
}

mod test_annotate;
mod test_bad_locking;
mod test_bisect;
mod test_bundle;
mod test_commit_builder;
mod test_commit_concurrent;
mod test_commit_empty;
mod test_conflicts;
mod test_converge;
mod test_default_revset_graph_iterator;
mod test_eol;
mod test_evolution_predecessors;
mod test_file_object;
mod test_fix;
mod test_git;
mod test_git_backend;
mod test_git_eol;
mod test_gpg;
mod test_id_prefix;
mod test_index;
mod test_init;
mod test_lfs;
mod test_load_repo;
mod test_local_working_copy;
mod test_local_working_copy_concurrent;
mod test_local_working_copy_executable_bit;
mod test_local_working_copy_sparse;
mod test_merge_operations;
mod test_merge_trees;
mod test_merged_tree;
mod test_mut_repo;
mod test_operations;
mod test_refs;
mod test_revset;
mod test_revset_optimized;
mod test_rewrite;
mod test_rewrite_duplicate;
mod test_rewrite_transform;
mod test_signing;
mod test_ssh_signing;
mod test_submodule;
mod test_view;
mod test_workspace;
