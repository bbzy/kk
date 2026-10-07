// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;

use futures::AsyncReadExt as _;
use jj_lib::backend::BackendError;
use jj_lib::backend::FileId;
use jj_lib::file_object::FileObject;
use jj_lib::file_object::FileObjectError;
use jj_lib::git::get_git_backend;
use jj_lib::lfs::Cache;
use jj_lib::lfs::Pointer;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::repo_path::RepoPath;
use pollster::FutureExt as _;
use testutils::TestRepo;
use testutils::TestRepoBackend;
use testutils::TestResult;

#[test]
fn test_file_object_plain_contents() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let store = test_repo.repo.store();
    for bytes in [
        vec![],
        b"text\n".to_vec(),
        vec![0, 255, 128],
        vec![42; 1 << 20],
    ] {
        let id = store
            .write_file(RepoPath::root(), &mut bytes.as_slice())
            .block_on()?;
        let object = FileObject::load(store.clone(), id).block_on()?;
        assert!(!object.is_lfs());
        assert_eq!(object.size(), bytes.len() as u64);
        let mut actual = Vec::new();
        object
            .read()
            .block_on()?
            .read_to_end(&mut actual)
            .block_on()?;
        assert_eq!(actual, bytes);
    }

    Ok(())
}

#[test]
fn test_file_object_lfs_contents_and_failures() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let store = test_repo.repo.store();
    let cache = Cache::from_backend(get_git_backend(store)?)?;
    for payload in [b"abc".as_slice(), b"".as_slice(), &[0, 255, 128]] {
        let mut hash = gix::hash::hasher(gix::hash::Kind::Sha256);
        hash.update(payload);
        let pointer = Pointer::new(hash.try_finalize()?, payload.len() as u64);
        let encoded = pointer.encode();
        let id = store
            .write_file(RepoPath::root(), &mut encoded.as_slice())
            .block_on()?;
        let object = FileObject::load(store.clone(), id).block_on()?;
        assert!(object.is_lfs());
        assert_eq!(object.size(), payload.len() as u64);
        assert!(matches!(
            object.read().block_on(),
            Err(FileObjectError::MissingLfs { .. })
        ));
        let path = cache.object_path(&pointer);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(&path, payload)?;
        let mut actual = Vec::new();
        object
            .read()
            .block_on()?
            .read_to_end(&mut actual)
            .block_on()?;
        assert_eq!(actual, payload);

        // Corruption with the correct length must also fail hash verification.
        if !payload.is_empty() {
            fs::write(&path, vec![b'x'; payload.len()])?;
            assert!(matches!(
                object.read().block_on(),
                Err(FileObjectError::Read { .. })
            ));
        }

        fs::write(&path, b"wrong length")?;
        assert!(matches!(
            object.read().block_on(),
            Err(FileObjectError::Read { .. })
        ));
    }

    Ok(())
}

#[test]
fn test_file_object_pointer_metadata() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let store = test_repo.repo.store();
    let oid = "a".repeat(64);
    let canonical =
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 4294967297\n");
    for (text, is_lfs, unsupported) in [
        (canonical.clone(), true, false),
        (format!("{canonical}ext-0-test required\n"), true, true),
        (
            canonical.replace("size 4294967297", "size -1"),
            false,
            false,
        ),
        (format!("{canonical}{}", "x".repeat(1024)), false, false),
    ] {
        let id = store
            .write_file(RepoPath::root(), &mut text.as_bytes())
            .block_on()?;
        let object = FileObject::load(store.clone(), id).block_on()?;
        assert_eq!(object.is_lfs(), is_lfs);
        assert_eq!(
            object.size(),
            if is_lfs {
                4294967297
            } else {
                text.len() as u64
            }
        );
        if unsupported {
            assert!(matches!(
                object.read().block_on(),
                Err(FileObjectError::UnsupportedLfs { .. })
            ));
        } else if is_lfs {
            assert!(matches!(
                object.read().block_on(),
                Err(FileObjectError::MissingLfs { .. })
            ));
        } else {
            let mut bytes = Vec::new();
            object
                .read()
                .block_on()?
                .read_to_end(&mut bytes)
                .block_on()?;
            assert_eq!(bytes, text.as_bytes());
        }
    }

    Ok(())
}

#[test]
fn test_file_object_invalid_objects() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let store = test_repo.repo.store();
    assert!(matches!(
        FileObject::load(store.clone(), FileId::new(vec![0])).block_on(),
        Err(FileObjectError::Backend(
            BackendError::InvalidHashLength { .. }
        ))
    ));
    assert!(matches!(
        FileObject::load(store.clone(), FileId::new(vec![1; 20])).block_on(),
        Err(FileObjectError::Backend(
            BackendError::ObjectNotFound { .. }
        ))
    ));
    let tree = store.empty_tree_id();
    assert!(matches!(
        FileObject::load(store.clone(), FileId::new(tree.to_bytes())).block_on(),
        Err(FileObjectError::Backend(BackendError::ReadObject { .. }))
    ));

    Ok(())
}
