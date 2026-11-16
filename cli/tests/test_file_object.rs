// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::io::Write as _;
use std::process::Command;
use std::process::Stdio;

use jj_lib::lfs::Pointer;
use test_case::test_case;
use testutils::TestResult;

use crate::common::TestEnvironment;
use crate::common::owner_metadata::database_state;

#[test_case("sha1")]
#[test_case("sha256")]
fn test_file_object_queries(hash: &str) -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "--object-hash", hash, "repo"])
        .success();
    let work = env.work_dir("repo");
    let git = gix::open(work.git_dir())?;
    let bytes = b"hello\n\0world";
    let id = git.write_blob(bytes)?.detach().to_string();
    work.write_file("unsnapshotted", "local changes");
    let operation = work.current_operation_id();
    let database = work.root().join(".kk/repo/metadata.db");
    let metadata = database_state(&database);
    for packed in [false, true] {
        if packed {
            let mut child = Command::new("git")
                .arg("--git-dir")
                .arg(work.git_dir())
                .arg("pack-objects")
                .arg(work.git_dir().join("objects/pack/test"))
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()?;
            writeln!(child.stdin.take().unwrap(), "{id}")?;
            assert!(child.wait()?.success());
            fs::remove_file(work.git_dir().join("objects").join(&id[..2]).join(&id[2..]))?;
        }

        assert_eq!(
            work.run_jj(["file", "size", &id]).success().stdout.raw(),
            "12\n"
        );
        assert_eq!(
            work.run_jj(["file", "content", &id])
                .success()
                .stdout
                .raw()
                .as_bytes(),
            bytes
        );
    }

    for bad in ["not-hex".to_owned(), "aa".to_owned(), "1".repeat(id.len())] {
        for command in ["size", "content"] {
            let output = work.run_jj(["file", command, &bad]);
            assert!(!output.status.success());
            assert!(output.stdout.raw().is_empty());
        }
    }

    let tree = git
        .write_object(&gix::objs::Tree::default())?
        .detach()
        .to_string();
    assert!(!work.run_jj(["file", "size", &tree]).status.success());
    assert!(!work.run_jj(["file", "content", &tree]).status.success());
    assert!(!work.run_jj(["file", "size"]).status.success());
    assert!(!work.run_jj(["file", "content"]).status.success());
    assert_eq!(work.current_operation_id(), operation);
    assert_eq!(database_state(&database), metadata);
    assert_eq!(
        fs::read(work.root().join("unsnapshotted"))?,
        b"local changes"
    );
    Ok(())
}

#[test_case("sha1")]
#[test_case("sha256")]
fn test_file_object_lfs(hash: &str) -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "--object-hash", hash, "repo"])
        .success();
    let work = env.work_dir("repo");
    let git = gix::open(work.git_dir())?;
    let pointer = Pointer::new(
        gix::ObjectId::from_hex(
            b"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        )?,
        3,
    );
    let id = git.write_blob(pointer.encode())?.detach().to_string();
    let operation = work.current_operation_id();
    let database = work.root().join(".kk/repo/metadata.db");
    let metadata = database_state(&database);
    assert_eq!(
        work.run_jj(["file", "size", &id]).success().stdout.raw(),
        "3\n"
    );
    let missing = work.run_jj(["file", "content", &id]);
    assert!(!missing.status.success());
    assert!(missing.stdout.raw().is_empty());
    assert!(missing.stderr.raw().contains("missing locally"));
    assert!(!work.git_dir().join("lfs").exists());
    let oid = pointer.oid.to_string();
    let path = work
        .git_dir()
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(&oid);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(&path, b"abc")?;
    assert_eq!(
        work.run_jj(["file", "content", &id]).success().stdout.raw(),
        "abc"
    );
    fs::write(&path, b"xyz")?;
    let corrupt = work.run_jj(["file", "content", &id]);
    assert!(!corrupt.status.success());
    assert!(corrupt.stdout.raw().is_empty());
    assert!(corrupt.stderr.raw().contains("SHA-256 verification"));
    assert_eq!(work.current_operation_id(), operation);
    assert_eq!(database_state(&database), metadata);
    Ok(())
}
