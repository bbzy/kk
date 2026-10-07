// Copyright 2026 The kk Authors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
// https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::fs;

use jj_lib::backend::TreeValue;
use jj_lib::files;
use jj_lib::git::get_git_backend;
use jj_lib::lfs::Cache;
use jj_lib::lfs::Pointer;
use jj_lib::lfs::PushScanner;
use jj_lib::lfs::has_push_objects;
use jj_lib::lfs::list_files;
use jj_lib::local_working_copy::LockedLocalWorkingCopy;
use jj_lib::local_working_copy::TreeState;
use jj_lib::local_working_copy::TreeStateSettings;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::working_copy::SnapshotOptions;
use pollster::FutureExt as _;
use prost::Message as _;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::TestWorkspace;
use testutils::assert_tree_eq;
use testutils::commit_with_tree;
use testutils::create_tree;
use testutils::create_tree_with;
use testutils::empty_snapshot_options;
use testutils::repo_path;

fn read_blob(tree: &MergedTree, name: &str) -> Vec<u8> {
    let path = repo_path(name);
    let value = tree.path_value(path).block_on().unwrap();
    let Some(TreeValue::File { id, .. }) = value.as_normal() else {
        panic!("expected a resolved file at {name}");
    };
    testutils::read_file(tree.store(), path, id)
}

fn automatic_options() -> SnapshotOptions<'static> {
    SnapshotOptions {
        max_new_file_size: 128,
        ..empty_snapshot_options()
    }
}

#[test]
#[cfg(unix)]
fn test_validated_attribute_symlink_transition_preserves_lfs_associations() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    for name in [".gitattributes", "rules.txt"] {
        fs::write(root.join(name), "*.bin filter=lfs\n")?;
    }
    fs::write(root.join("file.bin"), "payload")?;
    workspace.snapshot()?;
    let settings = TreeStateSettings::try_from_user_settings(workspace.repo.settings())?;
    let mut state = TreeState::load(
        workspace.repo.store().clone(),
        root.clone(),
        root.join(".kk/working_copy"),
        &settings,
    )?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;
    fs::remove_file(root.join(".gitattributes"))?;
    std::os::unix::fs::symlink("rules.txt", root.join(".gitattributes"))?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert!(root.join(".kklfs").is_file());
    assert!(Pointer::parse(&read_blob(state.current_tree(), "file.bin")).is_some());
    fs::write(root.join("file.bin"), "new payload")?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_eq!(
        Pointer::parse(&read_blob(state.current_tree(), "file.bin"))
            .unwrap()
            .size,
        11
    );
    Ok(())
}

#[test_case::test_case(false; "small")]
#[test_case::test_case(true; "cached")]
fn test_ordinary_edit_preserves_pending_bytes_and_later_materializes_payload(
    large: bool,
) -> TestResult {
    use jj_local_working_copy::protos::local_working_copy as proto;

    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    if large {
        for index in 0..4096 {
            fs::write(root.join(format!("ordinary-{index}")), "ordinary")?;
        }
    }
    let payload = b"pending payload".repeat(100);
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    fs::write(root.join("file.bin"), &payload)?;
    let tree = workspace.snapshot()?;
    let encoded = read_blob(&tree, "file.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
    let object_path = cache.object_path(&pointer);
    let objects = object_path
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    fs::remove_dir_all(objects)?;
    assert!(!objects.exists());
    fs::write(root.join("file.bin"), &encoded)?;
    let old_time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
    for name in [".gitattributes", "file.bin"] {
        fs::OpenOptions::new()
            .write(true)
            .open(root.join(name))?
            .set_times(fs::FileTimes::new().set_modified(old_time))?;
    }
    workspace.snapshot()?;
    checkout_lfs(&mut workspace)?;
    let state_path = root.join(".kk/working_copy");
    let source = state_path.join("tree_state");
    let mut saved = proto::TreeState::decode(crate::read_tree_state(&source)?.as_slice())?;
    let pending = saved.pending_lfs_checkout.get_or_insert_with(|| {
        proto::PendingLfsCheckout {
            files: vec![proto::PendingLfsFile {
                path: "file.bin".to_owned(),
                pointer: encoded.clone(),
            }],
        }
        .encode_to_vec()
    });
    pending.extend([0x98, 0x06, 0x01]); // Unknown protobuf field 99.
    let expected = pending.clone();
    fs::write(&source, saved.encode_to_vec())?;
    let settings = TreeStateSettings::try_from_user_settings(workspace.repo.settings())?;
    let mut state = TreeState::load(
        workspace.repo.store().clone(),
        root.clone(),
        state_path,
        &settings,
    )?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;

    fs::write(root.join("ordinary"), "unrelated contents")?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;
    let saved = proto::TreeState::decode(crate::read_tree_state(&source)?.as_slice())?;
    assert_eq!(saved.pending_lfs_checkout, Some(expected));
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    cache.clean(&mut payload.as_slice()).block_on()?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    checkout_lfs(&mut workspace)?;
    assert_eq!(fs::read(root.join("file.bin"))?, payload);
    Ok(())
}

#[test_case::test_case("valid")]
#[test_case::test_case("missing")]
#[test_case::test_case("corrupt")]
#[test_case::test_case("unwritable")]
#[test_case::test_case("external edit")]
#[test_case::test_case("authority failure")]
fn test_large_pending_checkout_rebuilds_without_derived_cache(mode: &str) -> TestResult {
    use jj_local_working_copy::protos::local_working_copy as proto;

    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    for index in 0..4096 {
        fs::write(root.join(format!("ordinary-{index}")), "ordinary")?;
    }
    let payload = b"pending payload".repeat(100);
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    fs::write(root.join("file.bin"), &payload)?;
    let tree = workspace.snapshot()?;
    let encoded = read_blob(&tree, "file.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
    let object_path = cache.object_path(&pointer);
    fs::remove_dir_all(
        object_path
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .parent()
            .unwrap(),
    )?;
    fs::write(root.join("file.bin"), &encoded)?;
    workspace.snapshot()?;
    checkout_lfs(&mut workspace)?;

    let state_path = root.join(".kk/working_copy");
    let settings = TreeStateSettings::try_from_user_settings(workspace.repo.settings())?;
    let mut state = TreeState::load(
        workspace.repo.store().clone(),
        root.clone(),
        state_path.clone(),
        &settings,
    )?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;
    if mode == "authority failure" {
        let source = state_path.join("tree_state");
        fs::remove_file(&source)?;
        fs::create_dir(&source)?;
        assert!(state.save().is_err());
        fs::remove_dir(&source)?;
        state.save()?;
    }
    assert!(
        proto::TreeState::decode(
            crate::read_tree_state(state_path.join("tree_state"))?.as_slice()
        )?
        .pending_lfs_checkout
        .is_none()
    );
    drop(state);
    let derived = state_path.join("tree_state.cache");
    match mode {
        "missing" | "external edit" => fs::remove_file(&derived)?,
        "corrupt" => fs::write(&derived, "corrupt cache")?,
        "unwritable" => {
            fs::remove_file(&derived)?;
            fs::create_dir(&derived)?;
            let mut state = TreeState::load(
                workspace.repo.store().clone(),
                root.clone(),
                state_path.clone(),
                &settings,
            )?;
            state.snapshot(&empty_snapshot_options()).block_on()?;
            state.save()?;
            fs::remove_dir(&derived)?;
        }
        "valid" | "authority failure" => {}
        _ => unreachable!(),
    }
    if mode == "external edit" {
        fs::write(root.join("file.bin"), "external edit")?;
    }
    cache.clean(&mut payload.as_slice()).block_on()?;
    let mut reloaded = TreeState::load(
        workspace.repo.store().clone(),
        root.clone(),
        state_path,
        &settings,
    )?;
    reloaded.snapshot(&empty_snapshot_options()).block_on()?;
    if mode == "external edit" {
        assert_eq!(fs::read(root.join("file.bin"))?, b"external edit");
        assert_ne!(read_blob(reloaded.current_tree(), "file.bin"), encoded);
    } else {
        assert_eq!(fs::read(root.join("file.bin"))?, encoded);
        assert_eq!(read_blob(reloaded.current_tree(), "file.bin"), encoded);
    }
    let working_file = root.join("file.bin");
    checkout_lfs(&mut workspace)?;
    if mode == "external edit" {
        assert_eq!(fs::read(working_file)?, b"external edit");
    } else {
        assert_eq!(fs::read(working_file)?, payload);
    }
    assert_eq!(fs::read(root.join("ordinary-4095"))?, b"ordinary");
    Ok(())
}

#[test]
fn test_lfs_validated_snapshot_tracks_additions_edits_and_deletions() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs\n")?;
    fs::write(root.join("file.bin"), "payload")?;
    fs::write(root.join("deleted"), "before")?;
    workspace.snapshot()?;
    let settings = TreeStateSettings::try_from_user_settings(workspace.repo.settings())?;
    let mut state = TreeState::load(
        workspace.repo.store().clone(),
        root.clone(),
        root.join(".kk/working_copy"),
        &settings,
    )?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;

    fs::remove_file(root.join("deleted"))?;
    fs::write(root.join("file.bin"), "edited payload")?;
    fs::create_dir(root.join("nested"))?;
    fs::write(root.join("nested/new.bin"), "new payload")?;
    fs::write(root.join("nested/ordinary"), "new ordinary file")?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert!(
        state
            .current_tree()
            .path_value(repo_path("deleted"))
            .block_on()?
            .is_absent()
    );
    assert_eq!(
        read_blob(state.current_tree(), "nested/ordinary"),
        b"new ordinary file"
    );
    assert_eq!(
        Pointer::parse(&read_blob(state.current_tree(), "file.bin"))
            .unwrap()
            .size,
        14
    );
    assert_eq!(
        Pointer::parse(&read_blob(state.current_tree(), "nested/new.bin"))
            .unwrap()
            .size,
        11
    );
    Ok(())
}

#[test]
fn test_lfs_validated_snapshot_preserves_representation_after_rules_removed() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::write(root.join(".gitattributes"), "file.bin filter=lfs\n")?;
    fs::write(root.join("file.bin"), "payload")?;
    fs::write(root.join("ordinary"), "before")?;
    workspace.snapshot()?;
    let settings = TreeStateSettings::try_from_user_settings(workspace.repo.settings())?;
    let mut state = TreeState::load(
        workspace.repo.store().clone(),
        root.clone(),
        root.join(".kk/working_copy"),
        &settings,
    )?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;
    let pointer = read_blob(state.current_tree(), "file.bin");
    assert!(Pointer::parse(&pointer).is_some());

    fs::write(root.join("ordinary"), "after")?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_eq!(read_blob(state.current_tree(), "ordinary"), b"after");
    assert_eq!(read_blob(state.current_tree(), "file.bin"), pointer);

    fs::remove_file(root.join(".gitattributes"))?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_eq!(read_blob(state.current_tree(), "file.bin"), pointer);
    assert!(root.join(".kklfs").is_file());
    fs::write(root.join("file.bin"), "changed payload")?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    let changed = Pointer::parse(&read_blob(state.current_tree(), "file.bin")).unwrap();
    assert_eq!(changed.size, 15);
    assert_ne!(changed, Pointer::parse(&pointer).unwrap());
    Ok(())
}

#[test]
fn test_lfs_unchanged_snapshot_rechecks_rules_and_falls_back() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let rules = root.join(".gitattributes");
    fs::write(&rules, "file.bin filter=lfs\n")?;
    fs::write(root.join("file.bin"), "payload")?;
    let old_time = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10);
    for path in [&rules, &root.join("file.bin")] {
        fs::OpenOptions::new()
            .write(true)
            .open(path)?
            .set_times(fs::FileTimes::new().set_modified(old_time))?;
    }
    workspace.snapshot()?;
    let settings = TreeStateSettings::try_from_user_settings(workspace.repo.settings())?;
    let mut state = TreeState::load(
        workspace.repo.store().clone(),
        root.clone(),
        root.join(".kk/working_copy"),
        &settings,
    )?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;
    assert!(!state.snapshot(&empty_snapshot_options()).block_on()?.0);

    let commented = b"# shared policy\nfile.bin filter=lfs\n";
    fs::write(&rules, commented)?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_eq!(read_blob(state.current_tree(), ".gitattributes"), commented);
    assert!(Pointer::parse(&read_blob(state.current_tree(), "file.bin")).is_some());
    fs::write(&rules, "file.bin filter=lfs\n")?;
    fs::OpenOptions::new()
        .write(true)
        .open(&rules)?
        .set_times(fs::FileTimes::new().set_modified(old_time))?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;

    // Rule contents must be checked even when size and mtime are preserved.
    fs::write(&rules, "file.bin filter=off\n")?;
    fs::OpenOptions::new()
        .write(true)
        .open(&rules)?
        .set_times(fs::FileTimes::new().set_modified(old_time))?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_eq!(read_blob(state.current_tree(), "file.bin"), b"payload");
    fs::write(&rules, "file.bin filter=lfs\n")?;
    fs::OpenOptions::new()
        .write(true)
        .open(&rules)?
        .set_times(fs::FileTimes::new().set_modified(old_time))?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert!(Pointer::parse(&read_blob(state.current_tree(), "file.bin")).is_some());

    fs::create_dir(root.join("nested"))?;
    fs::write(root.join("nested/file.bin"), "nested payload")?;
    fs::write(root.join(".gitignore"), "nested/.gitattributes\n")?;
    fs::write(&rules, "file.bin filter=lfs\nnested/** filter=lfs\n")?;
    fs::write(root.join("nested/.gitattributes"), "* filter=off\n")?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_eq!(
        read_blob(state.current_tree(), "nested/file.bin"),
        b"nested payload"
    );
    state.save()?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    // An ignored override must not make its removal invisible to later scans.
    fs::remove_file(root.join("nested/.gitattributes"))?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert!(Pointer::parse(&read_blob(state.current_tree(), "nested/file.bin")).is_some());

    fs::write(root.join(".gitignore"), "nested/\n")?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    fs::write(root.join("nested/.gitattributes"), "* filter=off\n")?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert_eq!(
        read_blob(state.current_tree(), "nested/file.bin"),
        b"nested payload"
    );

    state.save()?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    fs::write(root.join(".kklfs"), "invalid generated manifest\n")?;
    let error = state
        .snapshot(&empty_snapshot_options())
        .block_on()
        .unwrap_err();
    assert!(format!("{error:?}").contains("Invalid .kklfs"));
    Ok(())
}

#[test]
fn test_push_objects_follow_selected_history_and_shallow_boundaries() -> TestResult {
    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 100\n",
        "a".repeat(64)
    );
    let tree = create_tree(repo, &[(repo_path("asset.bin"), &pointer)]);
    let parent = commit_with_tree(repo.store(), tree);
    assert!(has_push_objects(repo.as_ref(), &parent)?);

    let mut tx = repo.start_transaction();
    let child = tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], repo.store().empty_merged_tree())
        .write()
        .block_on()?;
    assert!(has_push_objects(repo.as_ref(), &child)?);
    let ordinary = commit_with_tree(
        repo.store(),
        create_tree(repo, &[(repo_path("ordinary"), &"x".repeat(8192))]),
    );
    assert!(!has_push_objects(repo.as_ref(), &ordinary)?);
    let gitlink = commit_with_tree(
        repo.store(),
        create_tree_with(repo, |builder| {
            builder.submodule(repo_path("child"), parent.id().clone());
        }),
    );
    assert!(!has_push_objects(repo.as_ref(), &gitlink)?);
    assert!(!has_push_objects(
        repo.as_ref(),
        &repo.store().root_commit().block_on()
    )?);

    // The historical pointer must not be visited beyond an explicit boundary.
    let backend = get_git_backend(repo.store())?;
    fs::write(
        backend.git_repo_path().join("shallow"),
        format!("{}\n", child.id().hex()),
    )?;
    assert!(!has_push_objects(repo.as_ref(), &child)?);
    fs::remove_file(backend.git_repo_path().join("shallow"))?;
    assert!(has_push_objects(repo.as_ref(), &child)?);
    Ok(())
}

#[test]
fn test_lfs_directory_summary_recovers_missing_and_corrupt_blocks() -> TestResult {
    for corrupt in [false, true] {
        let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
        let root = workspace.workspace.workspace_root().to_owned();
        fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
        fs::write(root.join("file.bin"), b"payload".repeat(100))?;
        let tree = workspace.snapshot()?;
        let repo_path = workspace.repo_path();
        assert!(repo_path.join("lfs-cache.sqlite").is_file());
        let connection = rusqlite::Connection::open(repo_path.join("lfs-cache.sqlite"))?;
        if corrupt {
            connection.execute(
                "UPDATE blocks SET value=?1",
                [b"corrupt derived block".as_slice()],
            )?;
            connection.execute(
                "UPDATE directory_entries SET bytes=?1 WHERE bytes IS NOT NULL",
                [b"corrupt candidate".as_slice()],
            )?;
        } else {
            connection.execute("DELETE FROM blocks", [])?;
            connection.execute("DELETE FROM directory_entries", [])?;
        }
        drop(connection);

        let reloaded = workspace
            .env
            .load_repo_at_head(workspace.repo.settings(), repo_path);
        let tree = MergedTree::new(
            reloaded.store().clone(),
            tree.tree_ids().clone(),
            jj_lib::conflict_labels::ConflictLabels::unlabeled(),
        );
        let mut tx = reloaded.start_transaction();
        let commit = tx
            .repo_mut()
            .new_commit(vec![reloaded.store().root_commit_id().clone()], tree)
            .set_description("rebuild directory summary")
            .write()
            .block_on()?;
        assert!(has_push_objects(tx.repo_mut(), &commit)?);
        let repo = tx.commit("rebuild directory summary").block_on()?;
        // Classification can reuse its intrinsic fact without the candidate
        // block. Reading candidates must still rebuild missing or corrupt data.
        let candidates = jj_git_backend::lfs_state::candidates(&commit.tree())?;
        assert_eq!(candidates.len(), 1);
        assert!(Pointer::parse(&candidates[testutils::repo_path("file.bin")]).is_some());
        jj_git_backend::lfs_state::flush(get_git_backend(repo.store())?);
        assert!(repo_path.join("lfs-cache.sqlite").is_file());
        assert_eq!(
            list_files(repo.store(), &root, &commit.tree())
                .block_on()?
                .len(),
            1
        );
    }
    Ok(())
}

#[test]
fn test_push_cache_rebuilds_missing_blocks_and_preserves_source_errors() -> TestResult {
    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 100\n",
        "b".repeat(64)
    );
    let tree = create_tree(repo, &[(repo_path("asset"), &pointer)]);
    let parent = commit_with_tree(repo.store(), tree);
    assert!(PushScanner::load(repo.as_ref())?.scan(&parent)?.is_needed());
    let backend = get_git_backend(repo.store())?;
    let root = backend.git_repo_path().parent().unwrap().parent().unwrap();
    let connection = rusqlite::Connection::open(root.join("lfs-cache.sqlite"))?;
    connection.execute("DELETE FROM blocks", [])?;
    // Index checksums still match, but every referenced block has disappeared.
    assert!(PushScanner::load(repo.as_ref())?.scan(&parent)?.is_needed());
    let mut tx = repo.start_transaction();
    let child = tx
        .repo_mut()
        .new_commit(vec![parent.id().clone()], repo.store().empty_merged_tree())
        .write()
        .block_on()?;
    // The historical blob can disappear after caching without affecting an
    // already-complete manifest. Recovery must report its absence if needed.
    let oid = backend
        .git_repo()
        .write_blob(pointer.as_bytes())?
        .detach()
        .to_string();
    fs::remove_file(
        backend
            .git_repo_path()
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..]),
    )?;
    assert!(PushScanner::load(repo.as_ref())?.scan(&parent)?.is_needed());
    assert!(PushScanner::load(repo.as_ref())?.scan(&child)?.is_needed());
    connection.execute("DELETE FROM blocks", [])?;
    assert!(PushScanner::load(repo.as_ref())?.scan(&child).is_err());
    Ok(())
}

#[test]
fn test_push_cache_is_optional_and_shared_between_scanners() -> TestResult {
    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let ordinary = commit_with_tree(
        repo.store(),
        create_tree(repo, &[(repo_path("plain"), "ordinary")]),
    );
    let mut first = PushScanner::load(repo.as_ref())?;
    let mut second = PushScanner::load(repo.as_ref())?;
    assert!(!first.scan(&ordinary)?.is_needed());
    assert!(!second.scan(&ordinary)?.is_needed());
    let backend = get_git_backend(repo.store())?;
    let root = backend.git_repo_path().parent().unwrap().parent().unwrap();
    let connection = rusqlite::Connection::open(root.join("lfs-cache.sqlite"))?;
    connection.execute_batch("CREATE TRIGGER deny_metadata BEFORE INSERT ON metadata BEGIN SELECT RAISE(ABORT,'unwritable cache'); END;
        CREATE TRIGGER deny_blocks BEFORE INSERT ON blocks BEGIN SELECT RAISE(ABORT,'unwritable cache'); END;")?;
    let ordinary = commit_with_tree(
        repo.store(),
        create_tree(repo, &[(repo_path("plain"), "changed ordinary")]),
    );
    assert!(
        !PushScanner::load(repo.as_ref())?
            .scan(&ordinary)?
            .is_needed()
    );
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
        "a".repeat(64)
    );
    let lfs = commit_with_tree(
        repo.store(),
        create_tree(repo, &[(repo_path("asset"), &pointer)]),
    );
    assert!(PushScanner::load(repo.as_ref())?.scan(&lfs)?.is_needed());
    Ok(())
}

#[test]
fn test_lfs_snapshot_preserves_recorded_and_concurrent_new_paths() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"parallel LFS additions".repeat(32);
    fs::write(root.join("recorded.bin"), &payload)?;
    workspace.snapshot_with_options(&automatic_options())?;
    for index in 0..256 {
        fs::write(root.join(format!("new-{index:03}.bin")), &payload)?;
    }
    fs::write(root.join("ordinary.txt"), b"small")?;
    fs::write(root.join("recorded.bin"), b"still tracked")?;
    let tree = workspace.snapshot_with_options(&automatic_options())?.0;
    let files = list_files(workspace.repo.store(), &root, &tree).block_on()?;
    assert_eq!(files.len(), 257);
    assert!(Pointer::parse(&read_blob(&tree, "recorded.bin")).is_some());
    for index in 0..256 {
        assert!(Pointer::parse(&read_blob(&tree, &format!("new-{index:03}.bin"))).is_some());
    }
    assert_eq!(read_blob(&tree, "ordinary.txt"), b"small");
    assert_tree_eq!(
        tree,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    Ok(())
}

#[test]
fn test_lfs_generated_manifest_lifecycle() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"exact\r\n\0bytes".repeat(100);
    fs::write(root.join("asset with spaces.bin"), &payload)?;
    // Generated metadata must be included even when new ordinary files matching
    // the same ignore pattern would be left untracked.
    fs::write(root.join(".gitignore"), ".kklfs\n")?;
    let (tree, stats) = workspace.snapshot_with_options(&automatic_options())?;
    assert!(stats.untracked_paths.is_empty());
    let encoded = read_blob(&tree, "asset with spaces.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let manifest = read_blob(&tree, ".kklfs");
    assert!(manifest.starts_with(b"# Generated by kk. Do not edit manually.\n"));
    assert!(String::from_utf8(manifest.clone())?.contains("asset with spaces.bin"));
    let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
    assert_eq!(fs::read(cache.object_path(&pointer))?, payload);
    assert_eq!(fs::read(root.join("asset with spaces.bin"))?, payload);
    let before = fs::metadata(root.join(".kklfs"))?.modified()?;
    assert_tree_eq!(
        tree,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    assert_eq!(fs::metadata(root.join(".kklfs"))?.modified()?, before);
    assert_eq!(
        list_files(workspace.repo.store(), &root, &tree)
            .block_on()?
            .len(),
        1
    );

    fs::write(root.join("asset with spaces.bin"), b"small")?;
    let small = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(Pointer::parse(&read_blob(&small, "asset with spaces.bin")).is_some());
    assert_eq!(read_blob(&small, ".kklfs"), manifest);
    fs::write(root.join("asset with spaces.bin"), b"")?;
    let truncated = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(read_blob(&truncated, "asset with spaces.bin").is_empty());
    assert_eq!(read_blob(&truncated, ".kklfs"), manifest);
    fs::write(root.join("asset with spaces.bin"), b"tiny")?;
    let grown = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(Pointer::parse(&read_blob(&grown, "asset with spaces.bin")).is_some());
    fs::remove_file(root.join("asset with spaces.bin"))?;
    let empty = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(
        empty
            .path_value(repo_path(".kklfs"))
            .block_on()?
            .is_absent()
    );
    assert!(!root.join(".kklfs").exists());
    Ok(())
}

#[test]
fn test_lfs_size_threshold_preserves_tracked_files() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"ordinary contents".repeat(100);
    fs::write(root.join("large.bin"), &payload)?;
    fs::write(root.join("growing.bin"), b"small")?;
    fs::create_dir(root.join("ignored"))?;
    fs::write(root.join("ignored/tracked.bin"), &payload)?;
    let ordinary = workspace.snapshot()?;
    assert_tree_eq!(
        ordinary,
        workspace.snapshot_with_options(&automatic_options())?.0
    );

    let modified_payload = b"modified ordinary contents".repeat(100);
    fs::write(root.join("large.bin"), &modified_payload)?;
    fs::write(root.join("growing.bin"), &modified_payload)?;
    fs::write(root.join("ignored/tracked.bin"), &modified_payload)?;
    fs::write(root.join(".gitignore"), "ignored/\n")?;
    let modified = workspace.snapshot_with_options(&automatic_options())?.0;
    for name in ["large.bin", "growing.bin", "ignored/tracked.bin"] {
        assert_eq!(read_blob(&modified, name), modified_payload);
    }
    assert!(
        modified
            .path_value(repo_path(".kklfs"))
            .block_on()?
            .is_absent()
    );
    assert!(!root.join(".kklfs").exists());
    assert_tree_eq!(
        modified,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    Ok(())
}

#[test]
fn test_lfs_new_files_respect_size_threshold_and_ignores() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let options = automatic_options();
    let threshold_payload = vec![b'x'; options.max_new_file_size as usize];
    let large_payload = vec![b'y'; options.max_new_file_size as usize + 1];
    fs::write(root.join("threshold.bin"), &threshold_payload)?;
    fs::write(root.join("large.bin"), &large_payload)?;
    fs::write(root.join(".gitignore"), "ignored.bin\nignored/\n")?;
    fs::write(root.join("ignored.bin"), &large_payload)?;
    fs::create_dir(root.join("ignored"))?;
    fs::write(root.join("ignored/large.bin"), &large_payload)?;
    let tree = workspace.snapshot_with_options(&options)?.0;
    assert_eq!(read_blob(&tree, "threshold.bin"), threshold_payload);
    assert!(Pointer::parse(&read_blob(&tree, "large.bin")).is_some());
    for name in ["ignored.bin", "ignored/large.bin"] {
        assert!(tree.path_value(repo_path(name)).block_on()?.is_absent());
    }
    assert_eq!(
        String::from_utf8(read_blob(&tree, ".kklfs"))?,
        "# Generated by kk. Do not edit manually.\nfiles = [\"large.bin\"]\n"
    );
    assert_tree_eq!(tree, workspace.snapshot_with_options(&options)?.0);
    Ok(())
}

#[test]
fn test_lfs_generated_manifest_attribute_handoff() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"ordinary contents".repeat(100);
    fs::write(root.join("file.bin"), &payload)?;
    let converted = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(Pointer::parse(&read_blob(&converted, "file.bin")).is_some());

    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    let attributed = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_eq!(
        read_blob(&attributed, "file.bin"),
        read_blob(&converted, "file.bin")
    );
    assert!(!root.join(".kklfs").exists());
    fs::remove_file(root.join(".gitattributes"))?;
    let restored = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_eq!(
        read_blob(&restored, "file.bin"),
        read_blob(&converted, "file.bin")
    );
    assert_eq!(
        read_blob(&restored, ".kklfs"),
        read_blob(&converted, ".kklfs")
    );
    assert_tree_eq!(
        restored,
        workspace.snapshot_with_options(&automatic_options())?.0
    );

    fs::write(root.join(".gitattributes"), "*.bin -filter\n")?;
    let disabled = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_eq!(read_blob(&disabled, "file.bin"), payload);
    assert!(!root.join(".kklfs").exists());

    fs::write(root.join(".gitattributes"), "*.bin filter=lfs\n")?;
    let enabled = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(Pointer::parse(&read_blob(&enabled, "file.bin")).is_some());
    fs::write(
        root.join(".gitattributes"),
        "[attr]ordinary -filter\n*.bin ordinary\n",
    )?;
    let disabled = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_eq!(read_blob(&disabled, "file.bin"), payload);
    assert!(!root.join(".kklfs").exists());
    Ok(())
}

#[test]
fn test_lfs_generated_manifest_reconciles_mixed_directory_rules() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"ordinary contents".repeat(100);
    for directory in ["left", "right"] {
        fs::create_dir(root.join(directory))?;
        for name in ["a.bin", "b.bin", "c.bin"] {
            fs::write(root.join(directory).join(name), &payload)?;
        }
    }
    workspace.snapshot_with_options(&automatic_options())?;

    fs::write(
        root.join("left/.gitattributes"),
        "a.bin filter=lfs\nb.bin -filter\n",
    )?;
    fs::write(
        root.join("right/.gitattributes"),
        "a.bin -filter\nb.bin filter=lfs\n",
    )?;
    let (tree, _) = workspace.snapshot_with_options(&automatic_options())?;
    for path in ["left/a.bin", "left/c.bin", "right/b.bin", "right/c.bin"] {
        assert!(Pointer::parse(&read_blob(&tree, path)).is_some(), "{path}");
    }
    for path in ["left/b.bin", "right/a.bin"] {
        assert_eq!(read_blob(&tree, path), payload, "{path}");
    }
    let manifest = String::from_utf8(read_blob(&tree, ".kklfs"))?;
    for path in ["left/c.bin", "right/c.bin"] {
        assert!(manifest.contains(path), "{manifest}");
    }
    for path in ["left/a.bin", "left/b.bin", "right/a.bin", "right/b.bin"] {
        assert!(!manifest.contains(path), "{manifest}");
    }
    assert_tree_eq!(tree, workspace.snapshot_with_options(&automatic_options())?.0);
    Ok(())
}

#[test]
fn test_lfs_empty_file_with_untracked_rule_updates_manifest() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::write(root.join(".gitignore"), ".gitattributes\n")?;
    fs::write(root.join("empty.bin"), b"")?;
    let ordinary = workspace.snapshot()?;
    assert!(
        ordinary
            .path_value(repo_path(".kklfs"))
            .block_on()?
            .is_absent()
    );

    // The blob stays empty and the new rule is not in the resulting tree.
    // Tracking the path must still invalidate the reconciled manifest.
    fs::write(root.join(".gitattributes"), "empty.bin filter=lfs\n")?;
    let converted = workspace.snapshot()?;
    assert_eq!(read_blob(&converted, "empty.bin"), b"");
    assert!(String::from_utf8(read_blob(&converted, ".kklfs"))?.contains("empty.bin"));
    assert!(
        converted
            .path_value(repo_path(".gitattributes"))
            .block_on()?
            .is_absent()
    );
    assert_tree_eq!(converted, workspace.snapshot()?);
    fs::remove_file(root.join(".gitattributes"))?;
    assert_tree_eq!(converted, workspace.snapshot()?);
    Ok(())
}

#[test]
fn test_lfs_sqlite_keeps_directory_identity_and_updates_only_candidates() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::create_dir_all(root.join("a/deep"))?;
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs\n")?;
    fs::write(root.join("a/deep/file.bin"), b"first payload")?;
    fs::write(root.join("a/deep/plain.txt"), b"ordinary")?;
    workspace.snapshot()?;
    let connection = rusqlite::Connection::open(workspace.repo_path().join("lfs-cache.sqlite"))?;
    let node = |name: &str| -> rusqlite::Result<Vec<u8>> {
        connection.query_row(
            "SELECT child FROM directory_entries WHERE name=?1 AND child IS NOT NULL",
            [name],
            |row| row.get(0),
        )
    };
    let deep = node("deep")?;
    let node_count: i64 =
        connection.query_row("SELECT COUNT(*) FROM directory_nodes", [], |row| row.get(0))?;
    fs::write(root.join("a/deep/plain.txt"), b"changed ordinary")?;
    workspace.snapshot()?;
    assert_eq!(node("deep")?, deep);
    let current_count: i64 =
        connection.query_row("SELECT COUNT(*) FROM directory_nodes", [], |row| row.get(0))?;
    assert_eq!(current_count, node_count);
    let candidate_count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM directory_entries WHERE bytes IS NOT NULL",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(candidate_count, 1);
    fs::write(root.join("a/deep/file.bin"), b"new payload")?;
    let tree = workspace.snapshot()?;
    assert_eq!(node("deep")?, deep);
    let candidates = jj_git_backend::lfs_state::candidates(&tree)?;
    assert_eq!(candidates.len(), 1);
    assert_eq!(
        Pointer::parse(&candidates[repo_path("a/deep/file.bin")])
            .unwrap()
            .size,
        11
    );
    Ok(())
}

#[test]
fn test_lfs_sqlite_move_reuses_identity_copy_is_independent_and_delete_reclaims() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::create_dir_all(root.join("old/deep"))?;
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs\n")?;
    fs::write(root.join("old/deep/file.bin"), b"payload")?;
    workspace.snapshot()?;
    let connection = rusqlite::Connection::open(workspace.repo_path().join("lfs-cache.sqlite"))?;
    let child = |name: &str| -> rusqlite::Result<Vec<u8>> {
        connection.query_row(
            "SELECT child FROM directory_entries WHERE name=?1 AND child IS NOT NULL",
            [name],
            |row| row.get(0),
        )
    };
    let old = child("old")?;
    fs::rename(root.join("old"), root.join("renamed"))?;
    workspace.snapshot()?;
    assert_eq!(child("renamed")?, old);
    fs::create_dir_all(root.join("copy/deep"))?;
    fs::copy(
        root.join("renamed/deep/file.bin"),
        root.join("copy/deep/file.bin"),
    )?;
    workspace.snapshot()?;
    let copied = child("copy")?;
    assert_ne!(copied, old);
    fs::remove_dir_all(root.join("copy"))?;
    workspace.snapshot()?;
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM directory_nodes WHERE id=?1)",
        [&copied],
        |row| row.get(0),
    )?;
    assert!(!exists);
    assert_eq!(child("renamed")?, old);
    Ok(())
}

#[test]
fn test_lfs_ignores_local_attributes_and_keeps_shared_manifest() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::write(root.join("file.bin"), b"payload".repeat(100))?;
    let first = workspace.snapshot_with_options(&automatic_options())?.0;
    let backend = get_git_backend(workspace.repo.store())?;
    fs::create_dir_all(backend.git_repo_path().join("info"))?;
    fs::write(
        backend.git_repo_path().join("info/attributes"),
        "*.bin filter=lfs\n",
    )?;
    let second = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_tree_eq!(first, second);
    fs::write(root.join("small.bin"), "small")?;
    let with_small = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(!String::from_utf8(read_blob(&with_small, ".kklfs"))?.contains("small.bin"));
    assert_eq!(read_blob(&with_small, "small.bin"), b"small");
    assert_tree_eq!(
        with_small,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    Ok(())
}

#[test]
fn test_lfs_manifest_checkout_missing_cache_and_literal_pointer() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"payload".repeat(100);
    fs::write(root.join("file.bin"), &payload)?;
    let tree = workspace.snapshot_with_options(&automatic_options())?.0;
    let encoded = read_blob(&tree, "file.bin");
    fs::write(root.join("literal.txt"), &encoded)?;
    let tree = workspace.snapshot()?;
    let commit = commit_with_tree(workspace.repo.store(), tree.clone());
    let empty = commit_with_tree(
        workspace.repo.store(),
        workspace.repo.store().empty_merged_tree(),
    );
    let op = workspace.repo.op_id().clone();
    workspace
        .workspace
        .check_out(op.clone(), None, &empty)
        .block_on()?;
    workspace
        .workspace
        .check_out(op.clone(), None, &commit)
        .block_on()?;
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    assert_eq!(fs::read(root.join("literal.txt"))?, encoded);
    let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
    let pointer = Pointer::parse(&encoded).unwrap();
    fs::remove_file(cache.object_path(&pointer))?;
    workspace
        .workspace
        .check_out(op.clone(), None, &empty)
        .block_on()?;
    workspace
        .workspace
        .check_out(op, None, &commit)
        .block_on()?;
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    assert_tree_eq!(
        tree,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    fs::write(root.join(".gitattributes"), "file.bin -filter\n")?;
    assert!(
        workspace
            .snapshot_with_options(&automatic_options())
            .is_err()
    );
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    cache.clean(&mut payload.as_slice()).block_on()?;
    let ordinary = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_eq!(read_blob(&ordinary, "file.bin"), payload);
    assert_eq!(fs::read(root.join("file.bin"))?, payload);
    assert_tree_eq!(
        ordinary,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    Ok(())
}

#[test]
fn test_lfs_manifest_protects_non_generated_files_and_cache_failure() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::write(root.join("file.bin"), b"payload".repeat(100))?;
    fs::write(root.join(".kklfs"), "user-owned contents\n")?;
    assert!(
        workspace
            .snapshot_with_options(&automatic_options())
            .is_err()
    );
    assert_eq!(
        fs::read_to_string(root.join(".kklfs"))?,
        "user-owned contents\n"
    );
    fs::remove_file(root.join(".kklfs"))?;
    let backend = get_git_backend(workspace.repo.store())?;
    fs::write(backend.git_repo_path().join("lfs"), "not a directory")?;
    assert!(
        workspace
            .snapshot_with_options(&automatic_options())
            .is_err()
    );
    assert!(!root.join(".kklfs").exists());
    Ok(())
}

#[test]
fn test_lfs_manifest_sparse_preserves_unmaterialized_paths() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::write(root.join("left.bin"), b"left".repeat(100))?;
    fs::write(root.join("right.bin"), b"right\r\n".repeat(100))?;
    let tree = workspace.snapshot_with_options(&automatic_options())?.0;
    let mut locked = workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    locked
        .locked_wc()
        .set_sparse_patterns(vec![repo_path("left.bin").to_owned()])
        .block_on()?;
    locked.finish(workspace.repo.op_id().clone()).block_on()?;
    assert!(!root.join("right.bin").exists());
    assert!(!root.join(".kklfs").exists());
    assert_tree_eq!(
        tree,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    fs::remove_file(root.join("left.bin"))?;
    let deleted = workspace.snapshot_with_options(&automatic_options())?.0;
    let manifest = String::from_utf8(read_blob(&deleted, ".kklfs"))?;
    assert!(!manifest.contains("left.bin"));
    assert!(manifest.contains("right.bin"));
    let mut locked = workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    locked
        .locked_wc()
        .set_sparse_patterns(vec![
            repo_path(".kklfs").to_owned(),
            repo_path(".gitattributes").to_owned(),
        ])
        .block_on()?;
    locked.finish(workspace.repo.op_id().clone()).block_on()?;
    fs::write(
        root.join(".gitattributes"),
        "right.bin -filter text eol=lf\n",
    )?;
    let ordinary = workspace.snapshot_with_options(&automatic_options())?.0;
    assert_eq!(read_blob(&ordinary, "right.bin"), b"right\n".repeat(100));
    assert!(!root.join("right.bin").exists());
    assert!(!root.join(".kklfs").exists());
    Ok(())
}

#[test]
fn test_lfs_manifest_merge_reconciles_generated_records() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 100\n",
        "a".repeat(64)
    );
    let left = create_tree(
        &workspace.repo,
        &[
            (repo_path("left.bin"), &pointer),
            (
                repo_path(".kklfs"),
                "# Generated by kk. Do not edit manually.\nfiles = [\"left.bin\"]\n",
            ),
        ],
    );
    let right = create_tree(
        &workspace.repo,
        &[
            (repo_path("right.bin"), &pointer),
            (
                repo_path(".kklfs"),
                "# Generated by kk. Do not edit manually.\nfiles = [\"right.bin\"]\n",
            ),
        ],
    );
    let tree = MergedTree::merge(Merge::from_removes_adds(
        vec![(workspace.repo.store().empty_merged_tree(), "base".into())],
        vec![(left, "left".into()), (right, "right".into())],
    ))
    .block_on()?;
    let commit = commit_with_tree(workspace.repo.store(), tree);
    workspace
        .workspace
        .check_out(workspace.repo.op_id().clone(), None, &commit)
        .block_on()?;
    let merged = workspace.snapshot_with_options(&automatic_options())?.0;
    assert!(
        merged
            .path_value(repo_path(".kklfs"))
            .block_on()?
            .is_resolved()
    );
    let manifest = String::from_utf8(read_blob(&merged, ".kklfs"))?;
    assert!(manifest.contains("left.bin") && manifest.contains("right.bin"));
    assert_eq!(
        list_files(workspace.repo.store(), &root, &merged)
            .block_on()?
            .len(),
        2
    );
    assert_tree_eq!(
        merged,
        workspace.snapshot_with_options(&automatic_options())?.0
    );
    Ok(())
}

#[test]
fn test_lfs_attributes_and_large_snapshot() -> TestResult {
    let mut test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = test_workspace.workspace.workspace_root().to_owned();
    fs::create_dir(root.join("nested"))?;
    fs::write(
        root.join(".gitattributes"),
        "[attr]media filter=lfs -text\n*.bin media\nraw.bin -filter\n",
    )?;
    fs::write(root.join("nested/.gitattributes"), "*.bin -filter\n")?;
    let payload = b"large\r\n\0".repeat(10000);
    fs::write(root.join("large.bin"), &payload)?;
    fs::write(root.join("empty.bin"), b"")?;
    fs::write(root.join("raw.bin"), &payload)?;
    fs::write(root.join("nested/file.bin"), &payload)?;
    let (tree, stats) = test_workspace.snapshot_with_options(&SnapshotOptions {
        max_new_file_size: 128,
        ..empty_snapshot_options()
    })?;
    assert!(stats.untracked_paths.is_empty());
    assert_eq!(read_blob(&tree, "raw.bin"), payload);
    assert_eq!(read_blob(&tree, "nested/file.bin"), payload);
    let encoded = read_blob(&tree, "large.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    assert_eq!(pointer.size, payload.len() as u64);
    assert!(read_blob(&tree, "empty.bin").is_empty());
    let cache = Cache::from_backend(get_git_backend(test_workspace.repo.store())?)?;
    assert_eq!(fs::read(cache.object_path(&pointer))?, payload);
    assert_eq!(fs::read(root.join("large.bin"))?, payload);
    let listed = list_files(test_workspace.repo.store(), &root, &tree).block_on()?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].path.as_ref(), repo_path("large.bin"));
    assert_eq!(listed[0].pointer, pointer);
    assert!(listed[0].cached);
    assert!(!listed[0].conflicted);
    assert_tree_eq!(
        tree,
        test_workspace
            .snapshot_with_options(&SnapshotOptions {
                max_new_file_size: 128,
                ..empty_snapshot_options()
            })?
            .0
    );

    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    let (converted, stats) = test_workspace.snapshot_with_options(&SnapshotOptions {
        max_new_file_size: 128,
        ..empty_snapshot_options()
    })?;
    assert!(stats.untracked_paths.is_empty());
    assert_eq!(read_blob(&converted, "raw.bin"), encoded);
    let backend = get_git_backend(test_workspace.repo.store())?;
    fs::create_dir_all(backend.git_repo_path().join("info"))?;
    fs::write(
        backend.git_repo_path().join("info/attributes"),
        "nested/*.bin filter=lfs\n",
    )?;
    let (with_local_attributes, stats) =
        test_workspace.snapshot_with_options(&SnapshotOptions {
            max_new_file_size: 128,
            ..empty_snapshot_options()
        })?;
    assert!(stats.untracked_paths.is_empty());
    assert_eq!(
        read_blob(&with_local_attributes, "nested/file.bin"),
        payload
    );
    let listed =
        list_files(test_workspace.repo.store(), &root, &with_local_attributes).block_on()?;
    assert_eq!(
        listed
            .iter()
            .map(|entry| entry.path.as_internal_file_string())
            .collect::<Vec<_>>(),
        ["large.bin", "raw.bin"]
    );
    Ok(())
}

#[test]
fn test_lfs_checkout_missing_cache_and_same_revision_materialization() -> TestResult {
    let mut test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = test_workspace.workspace.workspace_root().to_owned();
    let payload = b"keep\r\nexact\0bytes";
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    fs::write(root.join("file.bin"), payload)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(root.join("file.bin"), fs::Permissions::from_mode(0o755))?;
    }
    let tree = test_workspace.snapshot()?;
    let encoded = read_blob(&tree, "file.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let repo = test_workspace.repo.clone();
    let cache = Cache::from_backend(get_git_backend(repo.store())?)?;
    fs::remove_file(cache.object_path(&pointer))?;
    let commit = commit_with_tree(repo.store(), tree.clone());
    let empty = commit_with_tree(repo.store(), repo.store().empty_merged_tree());
    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &empty)
        .block_on()?;
    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);

    cache.clean(&mut payload.as_slice()).block_on()?;
    let stats = test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_eq!(stats.updated_files, 0);
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    checkout_lfs(&mut test_workspace)?;
    assert_eq!(fs::read(root.join("file.bin"))?, payload);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_ne!(
            fs::metadata(root.join("file.bin"))?.permissions().mode() & 0o111,
            0
        );
    }
    assert_tree_eq!(tree, test_workspace.snapshot()?);

    fs::write(root.join("file.bin"), b"user edits")?;
    let mut locked = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    assert_eq!(
        locked
            .locked_wc()
            .downcast_mut::<LockedLocalWorkingCopy>()
            .unwrap()
            .checkout_lfs()
            .block_on()?
            .updated_files,
        0
    );
    locked.finish(repo.op_id().clone()).block_on()?;
    assert_eq!(fs::read(root.join("file.bin"))?, b"user edits");

    fs::write(root.join("file.bin"), &encoded)?;
    fs::write(cache.object_path(&pointer), vec![0; pointer.size as usize])?;
    let mut locked = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    assert!(
        locked
            .locked_wc()
            .downcast_mut::<LockedLocalWorkingCopy>()
            .unwrap()
            .checkout_lfs()
            .block_on()
            .is_err()
    );
    drop(locked);
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    Ok(())
}

#[test]
fn test_lfs_snapshot_keeps_pointer_when_shared_cache_changes() -> TestResult {
    for automatic in [false, true] {
        let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
        let root = workspace.workspace.workspace_root().to_owned();
        let payload = b"exact\r\n\0bytes".repeat(100);
        if !automatic {
            fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
        }
        fs::write(root.join("file.bin"), &payload)?;
        let tree = workspace.snapshot_with_options(&automatic_options())?.0;
        let encoded = read_blob(&tree, "file.bin");
        let pointer = Pointer::parse(&encoded).unwrap();
        let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
        let object_path = cache.object_path(&pointer);
        if automatic {
            // Remove objects/<prefix>/<prefix>/<oid> together with the directory
            // whose absence lets an entire pending set skip object queries.
            fs::remove_dir_all(object_path.ancestors().nth(3).unwrap())?;
        } else {
            fs::remove_file(object_path)?;
        }
        fs::write(root.join("file.bin"), &encoded)?;
        assert_tree_eq!(
            tree,
            workspace.snapshot_with_options(&automatic_options())?.0
        );
        assert_eq!(fs::read(root.join("file.bin"))?, encoded);

        // Simulate another workspace filling the shared cache, without changing
        // this workspace's files or the fsmonitor's list of changed paths.
        let settings = TreeStateSettings {
            fsmonitor_settings: jj_lib::fsmonitor::FsmonitorSettings::Test {
                changed_files: Vec::new(),
            },
            ..TreeStateSettings::try_from_user_settings(workspace.repo.settings())?
        };
        let mut state = TreeState::load(
            workspace.repo.store().clone(),
            root.clone(),
            root.join(".kk/working_copy"),
            &settings,
        )?;
        state.snapshot(&automatic_options()).block_on()?;
        assert_eq!(fs::read(root.join("file.bin"))?, encoded);
        cache.clean(&mut payload.as_slice()).block_on()?;
        assert!(!state.snapshot(&automatic_options()).block_on()?.0);
        assert_tree_eq!(tree, state.current_tree().clone());
        assert_eq!(fs::read(root.join("file.bin"))?, encoded);
        state.save()?;
        let mut state = TreeState::load(
            workspace.repo.store().clone(),
            root.clone(),
            root.join(".kk/working_copy"),
            &settings,
        )?;
        assert!(!state.snapshot(&automatic_options()).block_on()?.0);
        assert_tree_eq!(tree, state.current_tree().clone());

        // Applying the same sparse selection also keeps the pointer.
        fs::write(root.join("file.bin"), &encoded)?;
        let repo = workspace.repo.clone();
        let mut locked = workspace
            .workspace
            .start_working_copy_mutation()
            .block_on()?;
        let patterns = locked.locked_wc().sparse_patterns()?.to_vec();
        assert_eq!(
            locked
                .locked_wc()
                .set_sparse_patterns(patterns)
                .block_on()?
                .updated_files,
            0
        );
        locked.finish(repo.op_id().clone()).block_on()?;
        assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    }
    Ok(())
}

#[test]
fn test_lfs_pending_state_bootstrap_and_recovery() -> TestResult {
    use jj_lib::matchers::FilesMatcher;
    use jj_local_working_copy::protos::local_working_copy as proto;

    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"pending content".repeat(100);
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    fs::write(root.join("file.bin"), &payload)?;
    fs::write(root.join("other.bin"), &payload)?;
    let tree = workspace.snapshot()?;
    let encoded = read_blob(&tree, "file.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
    fs::remove_file(cache.object_path(&pointer))?;
    fs::write(root.join("file.bin"), &encoded)?;
    fs::write(root.join("other.bin"), &encoded)?;
    assert_tree_eq!(tree, workspace.snapshot()?);
    checkout_lfs(&mut workspace)?;
    let settings = TreeStateSettings {
        fsmonitor_settings: jj_lib::fsmonitor::FsmonitorSettings::Test {
            changed_files: Vec::new(),
        },
        ..TreeStateSettings::try_from_user_settings(workspace.repo.settings())?
    };
    let state_path = root.join(".kk/working_copy/tree_state");
    let saved = proto::TreeState::decode(crate::read_tree_state(&state_path)?.as_slice())?;
    let saved_pending =
        proto::PendingLfsCheckout::decode(saved.pending_lfs_checkout.as_deref().unwrap())?;
    assert_eq!(saved_pending.files.len(), 2);
    for pending in [
        None,
        Some(proto::PendingLfsCheckout {
            files: vec![
                proto::PendingLfsFile {
                    path: "file.bin".to_owned(),
                    pointer: encoded.clone(),
                },
                proto::PendingLfsFile {
                    path: "file.bin".to_owned(),
                    pointer: encoded.clone(),
                },
            ],
        }),
        Some(proto::PendingLfsCheckout {
            files: vec![proto::PendingLfsFile {
                path: "file.bin".to_owned(),
                pointer: b"invalid cached pointer".to_vec(),
            }],
        }),
        Some(proto::PendingLfsCheckout {
            files: vec![proto::PendingLfsFile {
                path: "../outside".to_owned(),
                pointer: encoded.clone(),
            }],
        }),
    ]
    .into_iter()
    .map(|pending| pending.map(|pending| pending.encode_to_vec()))
    .chain([Some(vec![0xff])])
    {
        let mut old = saved.clone();
        old.pending_lfs_checkout = pending;
        fs::write(&state_path, old.encode_to_vec())?;
        checkout_lfs(&mut workspace)?;
        let rebuilt = proto::TreeState::decode(crate::read_tree_state(&state_path)?.as_slice())?;
        assert_eq!(rebuilt.pending_lfs_checkout, saved.pending_lfs_checkout);
        assert_eq!(fs::read(root.join("file.bin"))?, encoded);
        let mut state = TreeState::load(
            workspace.repo.store().clone(),
            root.clone(),
            root.join(".kk/working_copy"),
            &settings,
        )?;
        assert!(!state.snapshot(&empty_snapshot_options()).block_on()?.0);
    }
    let mut old = saved;
    old.pending_lfs_checkout = None;
    fs::write(&state_path, old.encode_to_vec())?;
    cache.clean(&mut payload.as_slice()).block_on()?;
    let mut locked = workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    let stats = locked
        .locked_wc()
        .downcast_mut::<LockedLocalWorkingCopy>()
        .unwrap()
        .checkout_lfs_matching(&FilesMatcher::new([repo_path("file.bin")]))
        .block_on()?;
    locked.finish(workspace.repo.op_id().clone()).block_on()?;
    assert_eq!(stats.updated_files, 1);
    assert_eq!(fs::read(root.join("file.bin"))?, payload);
    assert_eq!(fs::read(root.join("other.bin"))?, encoded);
    let partial = proto::TreeState::decode(crate::read_tree_state(&state_path)?.as_slice())?;
    assert!(partial.pending_lfs_checkout.is_none());
    assert_tree_eq!(tree, workspace.snapshot()?);
    assert_eq!(fs::read(root.join("other.bin"))?, encoded);
    checkout_lfs(&mut workspace)?;
    assert_eq!(fs::read(root.join("other.bin"))?, payload);
    Ok(())
}

#[test]
fn test_lfs_checkout_reports_completed_pointer_checks() -> TestResult {
    use jj_lib::progress::Event;
    use jj_lib::progress::Progress;

    let (send, events) = std::sync::mpsc::channel();
    let progress = Progress::new(move |event| {
        if let Event::Finish(phase) = event
            && matches!(
                phase.name.as_ref(),
                "Checking LFS pointers" | "Finding LFS pointers" | "Materializing LFS files"
            )
        {
            send.send((phase.name.clone(), phase.position(), phase.counter().1))
                .unwrap();
        }
    });
    let settings = testutils::user_settings().with_progress(progress);
    let mut workspace =
        TestWorkspace::init_with_backend_and_settings(TestRepoBackend::Git, &settings);
    let root = workspace.workspace.workspace_root().to_owned();
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    fs::write(root.join("file.bin"), "cached content")?;
    let tree = workspace.snapshot()?;
    fs::write(root.join("file.bin"), read_blob(&tree, "file.bin"))?;
    checkout_lfs(&mut workspace)?;
    assert_eq!(fs::read(root.join("file.bin"))?, b"cached content");
    let finished = events.try_iter().collect::<Vec<_>>();
    assert_eq!(finished.len(), 3, "{finished:?}");
    assert_eq!(finished[0].0, "Checking LFS pointers");
    assert!(finished[0].1 > 0);
    assert_eq!(Some(finished[0].1), finished[0].2);
    assert_eq!(finished[1].0, "Finding LFS pointers");
    assert_eq!(finished[2].0, "Materializing LFS files");
    assert_eq!((finished[2].1, finished[2].2), (1, Some(1)));
    Ok(())
}

fn checkout_lfs(workspace: &mut TestWorkspace) -> TestResult {
    let mut locked = workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    locked
        .locked_wc()
        .downcast_mut::<LockedLocalWorkingCopy>()
        .unwrap()
        .checkout_lfs()
        .block_on()?;
    locked.finish(workspace.repo.op_id().clone()).block_on()?;
    Ok(())
}

#[test]
fn test_lfs_pending_state_preserves_external_edits_without_notifications() -> TestResult {
    for deleted in [false, true] {
        let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
        let root = workspace.workspace.workspace_root().to_owned();
        let payload = b"cached content".repeat(100);
        fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
        fs::write(root.join("file.bin"), &payload)?;
        let tree = workspace.snapshot()?;
        let encoded = read_blob(&tree, "file.bin");
        let pointer = Pointer::parse(&encoded).unwrap();
        let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
        fs::remove_file(cache.object_path(&pointer))?;
        fs::write(root.join("file.bin"), &encoded)?;
        assert_tree_eq!(tree, workspace.snapshot()?);
        cache.clean(&mut payload.as_slice()).block_on()?;
        if deleted {
            fs::remove_file(root.join("file.bin"))?;
        } else {
            fs::write(root.join("file.bin"), b"external edit")?;
        }
        checkout_lfs(&mut workspace)?;
        if deleted {
            assert!(!root.join("file.bin").exists());
        } else {
            assert_eq!(fs::read(root.join("file.bin"))?, b"external edit");
        }
    }
    Ok(())
}

#[test]
fn test_lfs_pointers_follow_sparse_reset_and_recover() -> TestResult {
    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let payload = b"cached content".repeat(100);
    fs::write(root.join(".gitattributes"), "*.bin filter=lfs -text\n")?;
    fs::write(root.join("file.bin"), &payload)?;
    let tree = workspace.snapshot()?;
    let encoded = read_blob(&tree, "file.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let cache = Cache::from_backend(get_git_backend(workspace.repo.store())?)?;
    fs::remove_file(cache.object_path(&pointer))?;
    fs::write(root.join("file.bin"), &encoded)?;
    assert_tree_eq!(tree, workspace.snapshot()?);
    let settings = TreeStateSettings::try_from_user_settings(workspace.repo.settings())?;
    let mut state = TreeState::load(
        workspace.repo.store().clone(),
        root.clone(),
        root.join(".kk/working_copy"),
        &settings,
    )?;
    state
        .set_sparse_patterns(vec![repo_path(".gitattributes").to_owned()])
        .block_on()?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    state.save()?;
    cache.clean(&mut payload.as_slice()).block_on()?;
    state.snapshot(&empty_snapshot_options()).block_on()?;
    assert!(!root.join("file.bin").exists());
    state
        .set_sparse_patterns(vec![repo_path("").to_owned()])
        .block_on()?;
    assert_eq!(fs::read(root.join("file.bin"))?, encoded);

    for recover in [false, true] {
        fs::remove_file(cache.object_path(&pointer))?;
        fs::write(root.join("file.bin"), &encoded)?;
        state.snapshot(&empty_snapshot_options()).block_on()?;
        if recover {
            state.recover(&tree).block_on()?;
        } else {
            state.reset(&tree).block_on()?;
        }
        state.snapshot(&empty_snapshot_options()).block_on()?;
        state.save()?;
        cache.clean(&mut payload.as_slice()).block_on()?;
        let no_changes = TreeStateSettings {
            fsmonitor_settings: jj_lib::fsmonitor::FsmonitorSettings::Test {
                changed_files: Vec::new(),
            },
            ..settings.clone()
        };
        let mut reloaded = TreeState::load(
            workspace.repo.store().clone(),
            root.clone(),
            root.join(".kk/working_copy"),
            &no_changes,
        )?;
        reloaded.snapshot(&empty_snapshot_options()).block_on()?;
        assert_eq!(fs::read(root.join("file.bin"))?, encoded);
    }
    Ok(())
}

#[test]
fn test_lfs_list_preserves_path_order_and_rechecks_cache_across_batches() -> TestResult {
    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let root = workspace.workspace.workspace_root();
    let cache = Cache::from_backend(get_git_backend(repo.store())?)?;
    let encoded = cache.clean(&mut b"payload".as_slice()).block_on()?;
    let pointer = Pointer::parse(&encoded).unwrap();
    let present = std::str::from_utf8(&encoded)?;
    let absent = present.replace(&pointer.oid.to_string(), &"a".repeat(64));
    let paths: Vec<_> = (0..1031).map(|i| format!("{i:04}.bin")).collect();
    let mut files = vec![(repo_path(".gitattributes"), "*.bin filter=lfs\n")];
    for (i, path) in paths.iter().enumerate().rev() {
        let contents = if i % 2 == 0 { present } else { &absent };
        files.push((repo_path(path), contents));
    }
    let tree = create_tree(repo, &files);
    let entries = list_files(repo.store(), root, &tree).block_on()?;
    assert_eq!(entries.len(), paths.len());
    for (i, entry) in entries.iter().enumerate() {
        assert_eq!(entry.path.as_ref(), repo_path(&paths[i]));
        assert_eq!(entry.cached, i % 2 == 0);
    }
    fs::remove_file(cache.object_path(&pointer))?;
    let entries = list_files(repo.store(), root, &tree).block_on()?;
    assert_eq!(entries.len(), paths.len());
    assert!(entries.iter().all(|entry| !entry.cached));
    Ok(())
}

#[test]
fn test_lfs_pointer_merges_are_atomic_and_resolutions_are_cleaned() -> TestResult {
    let mut test_workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = test_workspace.repo.clone();
    let base = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 3\n",
        "a".repeat(64)
    );
    let left = base.replace(&"a".repeat(64), &"b".repeat(64));
    let right = base.replace("size 3", "size 4");
    assert!(
        files::try_merge(
            &Merge::from_removes_adds(
                vec![base.as_bytes()],
                vec![left.as_bytes(), right.as_bytes()]
            ),
            repo.store().merge_options()
        )
        .is_none()
    );
    let attributes = repo_path(".gitattributes");
    let path = repo_path("file.bin");
    let make_tree = |content: &str| {
        create_tree(
            &repo,
            &[(attributes, "*.bin filter=lfs -text\n"), (path, content)],
        )
    };
    let tree = MergedTree::merge(Merge::from_removes_adds(
        vec![(make_tree(&base), "base".into())],
        vec![
            (make_tree(&left), "left".into()),
            (make_tree(&right), "right".into()),
        ],
    ))
    .block_on()?;
    assert!(!tree.path_value(path).block_on()?.is_resolved());
    let listed = list_files(
        repo.store(),
        test_workspace.workspace.workspace_root(),
        &tree,
    )
    .block_on()?;
    assert_eq!(listed.len(), 2);
    assert!(
        listed
            .iter()
            .all(|entry| entry.path.as_ref() == path && entry.conflicted && !entry.cached)
    );
    assert_eq!(listed[0].pointer, Pointer::parse(left.as_bytes()).unwrap());
    assert_eq!(listed[1].pointer, Pointer::parse(right.as_bytes()).unwrap());
    let commit = commit_with_tree(repo.store(), tree.clone());
    test_workspace
        .workspace
        .check_out(repo.op_id().clone(), None, &commit)
        .block_on()?;
    assert_tree_eq!(tree, test_workspace.snapshot()?);
    let payload = b"resolved\r\nreal contents\0".repeat(10000);
    fs::write(
        test_workspace
            .workspace
            .workspace_root()
            .join(".gitattributes"),
        "*.bin -filter\n",
    )?;
    let err = test_workspace.snapshot().unwrap_err();
    let jj_lib::working_copy::SnapshotError::Other { err, .. } = err else {
        panic!("expected an unresolved LFS transition error");
    };
    assert!(err.to_string().contains("Resolve the LFS conflict"));
    fs::write(
        test_workspace
            .workspace
            .workspace_root()
            .join(".gitattributes"),
        "*.bin filter=lfs -text\n",
    )?;
    fs::write(
        test_workspace.workspace.workspace_root().join("file.bin"),
        &payload,
    )?;
    let resolved = test_workspace.snapshot()?;
    let encoded = read_blob(&resolved, "file.bin");
    let pointer = Pointer::parse(&encoded).unwrap();
    let cache = Cache::from_backend(get_git_backend(repo.store())?)?;
    assert_eq!(fs::read(cache.object_path(&pointer))?, payload);
    // Resolved payloads must never have been written as ordinary Git blobs.
    assert!(
        get_git_backend(repo.store())?
            .git_repo()
            .find_object(
                gix::objs::compute_hash(gix::hash::Kind::Sha1, gix::objs::Kind::Blob, &payload)
                    .map_err(std::io::Error::other)?
            )
            .is_err()
    );
    Ok(())
}

#[test]
fn test_lfs_only_uses_case_sensitive_project_attributes() -> TestResult {
    use std::io::Write as _;

    let mut workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let root = workspace.workspace.workspace_root().to_owned();
    let backend = get_git_backend(workspace.repo.store())?;
    let info = backend.git_repo_path().join("info/attributes");
    fs::create_dir_all(&info)?; // Reading this as an attribute file would fail.
    let external = root.join("external-attributes");
    fs::write(&external, "*.bin filter=lfs\n")?;
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(backend.git_repo_path().join("config"))?;
    writeln!(
        config,
        "[core]\nignoreCase = true\nattributesFile = {}",
        external.display()
    )?;
    fs::write(root.join(".gitattributes"), "*.BIN filter=lfs\n")?;
    fs::write(root.join("upper.BIN"), "upper payload")?;
    fs::write(root.join("lower.bin"), "lower payload")?;
    let tree = workspace.snapshot()?;
    assert!(Pointer::parse(&read_blob(&tree, "upper.BIN")).is_some());
    assert_eq!(read_blob(&tree, "lower.bin"), b"lower payload");
    assert_tree_eq!(tree, workspace.snapshot()?);
    Ok(())
}

#[test]
fn test_write_time_lfs_presence_does_not_read_blobs_at_push() -> TestResult {
    let workspace = TestWorkspace::init_with_backend(TestRepoBackend::Git);
    let repo = &workspace.repo;
    let backend = get_git_backend(repo.store())?;
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 1\n",
        "a".repeat(64)
    );
    for (contents, expected) in [("ordinary", false), (pointer.as_str(), true)] {
        let tree = create_tree(repo, &[(repo_path("file"), contents)]);
        let commit = commit_with_tree(repo.store(), tree);
        let oid = backend
            .git_repo()
            .write_blob(contents.as_bytes())?
            .detach()
            .to_string();
        fs::remove_file(
            backend
                .git_repo_path()
                .join("objects")
                .join(&oid[..2])
                .join(&oid[2..]),
        )?;
        assert_eq!(has_push_objects(repo.as_ref(), &commit)?, expected);
    }
    Ok(())
}
