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
use jj_lib::lfs::list_files;
use jj_lib::local_working_copy::LockedLocalWorkingCopy;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo::Repo as _;
use jj_lib::working_copy::SnapshotOptions;
use pollster::FutureExt as _;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::TestWorkspace;
use testutils::assert_tree_eq;
use testutils::commit_with_tree;
use testutils::create_tree;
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
    assert_eq!(stats.untracked_paths.len(), 2);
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
    assert_eq!(stats.untracked_paths.len(), 1);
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
        encoded
    );
    let listed =
        list_files(test_workspace.repo.store(), &root, &with_local_attributes).block_on()?;
    assert_eq!(
        listed
            .iter()
            .map(|entry| entry.path.as_internal_file_string())
            .collect::<Vec<_>>(),
        ["large.bin", "nested/file.bin", "raw.bin"]
    );
    Ok(())
}

#[test]
fn test_lfs_checkout_missing_cache_and_explicit_materialization() -> TestResult {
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
    let mut locked = test_workspace
        .workspace
        .start_working_copy_mutation()
        .block_on()?;
    let wc = locked
        .locked_wc()
        .downcast_mut::<LockedLocalWorkingCopy>()
        .unwrap();
    assert_eq!(wc.checkout_lfs().block_on()?.updated_files, 1);
    locked.finish(repo.op_id().clone()).block_on()?;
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
