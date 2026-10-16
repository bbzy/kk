// Copyright 2026 The Jujutsu Authors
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
use std::path::Path;
use std::process::Command;

use test_case::test_case;
use testutils::git;

use crate::common::TestEnvironment;

#[test_case(false; "unborn head")]
#[test_case(true; "unrecorded head")]
fn test_migrate_colocated_repository_preserves_pending_changes(unrecorded_head: bool) {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let root = test_env.work_dir("repo");
    let head = root
        .run_jj([
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "commit_id",
        ])
        .success()
        .stdout
        .raw()
        .to_owned();
    if unrecorded_head {
        root.run_jj(["new"]).success();
    }
    let before = root.current_operation_id();
    let git_path = root.root().join(".kk/repo/store/git");
    let mut config = gix::config::File::from_path_no_includes(
        git_path.join("config"),
        gix::config::Source::Local,
    )
    .unwrap();
    config.set_raw_value("core.bare", "false").unwrap();
    fs::write(git_path.join("config"), config.to_string()).unwrap();
    if unrecorded_head {
        fs::write(git_path.join("HEAD"), format!("{head}\n")).unwrap();
    }
    fs::rename(git_path, root.root().join(".git")).unwrap();
    root.write_file(".kk/repo/store/git_target", "../../../.git");
    root.write_file("pending", "keep these bytes\r\n");
    let checkout = fs::read(root.root().join(".kk/working_copy/checkout")).unwrap();
    fs::rename(root.root().join(".kk"), root.root().join(".jj")).unwrap();
    let output = root.run_jj(["migrate"]).success();
    assert!(
        output
            .stderr
            .raw()
            .contains("Migrated repository and 1 workspaces to kk.")
    );
    assert_eq!(
        fs::read(root.root().join("pending")).unwrap(),
        b"keep these bytes\r\n"
    );
    assert_eq!(
        fs::read(root.root().join(".kk/working_copy/checkout")).unwrap(),
        checkout
    );
    assert_ne!(root.current_operation_id(), before);
    root.run_jj(["log", "--ignore-working-copy"]).success();
    let migrated = root.current_operation_id();
    let output = root.run_jj(["migrate"]).success();
    assert!(output.stderr.raw().contains("already support kk"));
    assert_eq!(root.current_operation_id(), migrated);
}

#[test]
fn test_migrate_internal_repository_is_a_noop() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let root = test_env.work_dir("repo");
    root.run_jj(["workspace", "add", "../child"]).success();
    let before = root.current_operation_id();
    test_env
        .run_jj_in(".", ["-R", "child", "migrate"])
        .success();
    assert_eq!(root.current_operation_id(), before);
}

#[test]
fn test_migrate_rejects_historical_and_unpublished_modes() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let root = test_env.work_dir("repo");
    let before = root.current_operation_id();
    for args in [
        vec!["migrate", "--at-op=@"],
        vec!["migrate", "--no-integrate-operation"],
        vec!["migrate", "unrequested-destination"],
    ] {
        let output = root.run_jj(args);
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(root.current_operation_id(), before);
    }
}

fn run_git(git_dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("--git-dir")
        .arg(git_dir)
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test.user@example.com")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test_case(false, false; "regular index")]
#[test_case(true, false; "split index")]
#[test_case(false, true; "regular index with unsaved content")]
#[test_case(true, true; "split index with unsaved content")]
fn test_migrate_cleans_git_index(split_index: bool, unsaved_content: bool) {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    work_dir.write_file("file", "old content\n");
    work_dir.run_jj(["describe", "-m", "old"]).success();
    let old_operation = work_dir.current_operation_id();
    let old_commit = work_dir
        .run_jj(["log", "--no-graph", "-r", "@", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    work_dir.write_file("file", "current content\n");
    work_dir.run_jj(["describe", "-m", "current"]).success();

    let git_dir = work_dir.git_dir();
    run_git(&git_dir, &["read-tree", &old_commit]);
    if unsaved_content {
        let staged_blob = git::open(&git_dir)
            .write_blob(b"staged content\n")
            .unwrap()
            .detach();
        run_git(
            &git_dir,
            &[
                "update-index",
                "--cacheinfo",
                &format!("100644,{staged_blob},file"),
            ],
        );
    }
    if split_index {
        run_git(&git_dir, &["update-index", "--split-index"]);
    }
    let index_files: Vec<_> = fs::read_dir(&git_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name == "index" || name.starts_with("sharedindex.")
        })
        .map(|path| {
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect();
    assert_eq!(index_files.len() > 1, split_index);

    if unsaved_content {
        let output = work_dir.run_jj(["migrate"]);
        assert!(!output.status.success());
        assert!(
            output
                .stderr
                .raw()
                .contains("file content not retained by kk")
        );
        for (path, bytes) in &index_files {
            assert_eq!(fs::read(path).unwrap(), *bytes);
        }
        work_dir.write_file("file", "staged content\n");
        work_dir
            .run_jj(["describe", "-m", "preserve staged content"])
            .success();
    }

    work_dir.run_jj(["migrate"]).success();
    for (path, _) in &index_files {
        assert!(!path.exists());
    }
    assert!(!git_dir.join("index.lock").exists());
    work_dir.run_jj(["migrate"]).success();
    assert_eq!(
        work_dir
            .run_jj(["file", "show", "file"])
            .success()
            .stdout
            .raw(),
        if unsaved_content {
            "staged content\n"
        } else {
            "current content\n"
        }
    );
    assert_eq!(
        work_dir
            .run_jj(["--at-op", &old_operation, "file", "show", "file"])
            .success()
            .stdout
            .raw(),
        "old content\n"
    );
}

#[test_case(false; "locked index")]
#[test_case(true; "corrupt index")]
fn test_migrate_preserves_unreadable_git_index(corrupt: bool) {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    let git_dir = work_dir.git_dir();
    run_git(&git_dir, &["read-tree", "--empty"]);
    let index_path = git_dir.join("index");
    if corrupt {
        fs::write(&index_path, b"invalid index").unwrap();
    } else {
        fs::write(git_dir.join("index.lock"), b"another writer").unwrap();
    }
    let bytes = fs::read(&index_path).unwrap();
    let output = work_dir.run_jj(["migrate"]);
    assert!(!output.status.success());
    assert_eq!(fs::read(&index_path).unwrap(), bytes);
    if !corrupt {
        assert_eq!(
            fs::read(git_dir.join("index.lock")).unwrap(),
            b"another writer"
        );
    }
}

#[test_case(false, "sha1"; "empty index")]
#[test_case(true, "sha1"; "orphan shared index")]
#[test_case(true, "sha256"; "orphan sha256 shared index")]
fn test_migrate_cleans_unused_git_index(orphan_shared_index: bool, object_hash: &str) {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["init", "--object-hash", object_hash, "repo"])
        .success();
    let work_dir = test_env.work_dir("repo");
    let git_dir = work_dir.git_dir();
    run_git(&git_dir, &["read-tree", "--empty"]);
    if orphan_shared_index {
        run_git(&git_dir, &["update-index", "--split-index"]);
        fs::remove_file(git_dir.join("index")).unwrap();
    }
    let index_files: Vec<_> = fs::read_dir(&git_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_str().unwrap();
            name == "index" || name.starts_with("sharedindex.")
        })
        .collect();
    assert!(!index_files.is_empty());
    let other_file = git_dir.join("sharedindex.backup");
    fs::write(&other_file, b"preserve").unwrap();

    work_dir.run_jj(["migrate"]).success();
    for path in index_files {
        assert!(!path.exists());
    }
    assert_eq!(fs::read(other_file).unwrap(), b"preserve");
}

#[test_case(false, false, "sha1"; "loose refs with symbolic HEAD")]
#[test_case(true, true, "sha1"; "packed refs with detached HEAD")]
#[test_case(true, false, "sha256"; "packed sha256 refs")]
fn test_migrate_cleans_git_refs(packed: bool, detached: bool, object_hash: &str) {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["init", "--object-hash", object_hash, "repo"])
        .success();
    let work_dir = test_env.work_dir("repo");
    work_dir.write_file("file", "retained content\n");
    work_dir.run_jj(["commit", "-m", "retained"]).success();
    work_dir
        .run_jj(["bookmark", "create", "main", "-r@-"])
        .success();
    work_dir
        .run_jj(["tag", "set", "release", "annotated", "-r@-"])
        .success();
    let old_operation = work_dir.current_operation_id();
    let commit = work_dir
        .run_jj(["log", "--no-graph", "-r", "@-", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    work_dir.write_file("file", "current content\n");
    work_dir.run_jj(["describe", "-m", "current"]).success();
    // Old migrated repositories can retain mirrors of names later removed in kk.
    work_dir.run_jj(["bookmark", "delete", "main"]).success();
    work_dir.run_jj(["tag", "delete", "release"]).success();
    let operation = work_dir.current_operation_id();
    let bookmarks = work_dir.run_jj(["bookmark", "list"]).success().stdout;
    let tags = work_dir.run_jj(["tag", "list"]).success().stdout;

    let git_dir = work_dir.git_dir();
    for reference in [
        "refs/heads/main",
        "refs/tags/release",
        "refs/remotes/origin/main",
        "refs/stash",
    ] {
        run_git(&git_dir, &["update-ref", reference, &commit]);
    }
    run_git(
        &git_dir,
        &[
            "tag",
            "-a",
            "annotated",
            "-m",
            "preserve annotation",
            &commit,
        ],
    );
    let annotation = git::open(&git_dir)
        .find_reference("refs/tags/annotated")
        .unwrap()
        .id()
        .detach();
    run_git(
        &git_dir,
        &[
            "update-ref",
            "refs/jj/remote-tags/origin/annotated",
            &annotation.to_string(),
        ],
    );
    if detached {
        run_git(&git_dir, &["update-ref", "--no-deref", "HEAD", &commit]);
    } else {
        run_git(&git_dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    }
    if packed {
        run_git(&git_dir, &["pack-refs", "--all", "--prune"]);
        assert!(!git_dir.join("refs/heads/main").exists());
    }

    work_dir.run_jj(["migrate"]).success();
    work_dir.run_jj(["util", "gc", "--expire=now"]).success();
    let git_repo = git::open(&git_dir);
    for reference in [
        "refs/heads/main",
        "refs/tags/release",
        "refs/tags/annotated",
    ] {
        assert!(git_repo.try_find_reference(reference).unwrap().is_none());
    }
    for reference in ["refs/remotes/origin/main", "refs/stash"] {
        assert_eq!(
            git_repo.find_reference(reference).unwrap().id().to_string(),
            commit
        );
    }
    assert_eq!(
        git_repo
            .find_reference("refs/jj/remote-tags/origin/annotated")
            .unwrap()
            .id()
            .detach(),
        annotation
    );
    assert!(
        git_repo
            .find_tag(annotation)
            .unwrap()
            .decode()
            .unwrap()
            .message
            .starts_with(b"preserve annotation")
    );
    assert!(git_repo.head().unwrap().is_unborn());
    assert!(git_dir.join("HEAD").is_file());
    assert!(
        git_repo
            .references()
            .unwrap()
            .prefixed("refs/jj/keep/")
            .unwrap()
            .next()
            .is_some()
    );
    assert_ne!(work_dir.current_operation_id(), operation);
    assert_eq!(
        work_dir.run_jj(["bookmark", "list"]).success().stdout,
        bookmarks
    );
    assert_eq!(work_dir.run_jj(["tag", "list"]).success().stdout, tags);
    assert_eq!(
        work_dir
            .run_jj(["file", "show", "file"])
            .success()
            .stdout
            .raw(),
        "current content\n"
    );
    assert_eq!(
        work_dir
            .run_jj(["--at-op", &old_operation, "file", "show", "file"])
            .success()
            .stdout
            .raw(),
        "retained content\n"
    );
    work_dir.run_jj(["migrate"]).success();
}

#[test_case("branch"; "unrecorded branch name")]
#[test_case("target"; "unrecorded branch target")]
#[test_case("head"; "unretained detached HEAD")]
#[test_case("annotation"; "unretained annotation")]
#[test_case("blob-tag"; "non-commit tag")]
#[test_case("symbolic"; "symbolic branch")]
#[test_case("ref-file"; "unrecognized reference file")]
#[test_case("reflog-lock"; "active reflog writer")]
fn test_migrate_preserves_unimported_git_metadata(problem: &str) {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let root = test_env.work_dir("repo");
    root.run_jj(["bookmark", "create", "main"]).success();
    root.run_jj(["tag", "set", "release"]).success();
    let commit = root
        .run_jj(["log", "--no-graph", "-r@", "-Tcommit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    let operation = root.current_operation_id();
    let git_dir = root.git_dir();
    let git_repo = git::open(&git_dir);
    let path = match problem {
        "branch" => {
            run_git(&git_dir, &["update-ref", "refs/heads/unrecorded", &commit]);
            "refs/heads/unrecorded"
        }
        "target" | "head" => {
            let mut object = git_repo
                .find_commit(gix::ObjectId::from_hex(commit.as_bytes()).unwrap())
                .unwrap()
                .decode()
                .unwrap()
                .to_owned()
                .unwrap();
            object.message = "unretained Git commit".into();
            let id = git_repo.write_object(&object).unwrap().to_string();
            let name = if problem == "head" {
                "HEAD"
            } else {
                "refs/heads/main"
            };
            run_git(&git_dir, &["update-ref", "--no-deref", name, &id]);
            name
        }
        "annotation" => {
            run_git(
                &git_dir,
                &["tag", "-a", "release", "-m", "unique annotation", &commit],
            );
            "refs/tags/release"
        }
        "blob-tag" => {
            let id = git_repo.write_blob(b"unique blob").unwrap().to_string();
            run_git(&git_dir, &["update-ref", "refs/tags/release", &id]);
            "refs/tags/release"
        }
        "symbolic" => {
            run_git(
                &git_dir,
                &["update-ref", "refs/remotes/origin/main", &commit],
            );
            run_git(
                &git_dir,
                &[
                    "symbolic-ref",
                    "refs/heads/main",
                    "refs/remotes/origin/main",
                ],
            );
            "refs/heads/main"
        }
        "ref-file" => {
            fs::create_dir_all(git_dir.join("refs/heads")).unwrap();
            fs::write(git_dir.join("refs/heads/.hidden"), "unknown data").unwrap();
            "refs/heads/.hidden"
        }
        "reflog-lock" => {
            fs::create_dir_all(git_dir.join("logs")).unwrap();
            fs::write(git_dir.join("logs/HEAD.lock"), "active writer").unwrap();
            "logs/HEAD.lock"
        }
        _ => unreachable!(),
    };
    let bytes = fs::read(git_dir.join(path)).unwrap();
    assert!(!root.run_jj(["migrate"]).status.success());
    assert_eq!(root.current_operation_id(), operation);
    assert_eq!(fs::read(git_dir.join(path)).unwrap(), bytes);
}

#[test]
fn test_migrate_cleans_reflogs_without_collecting_objects() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let root = test_env.work_dir("repo");
    let git_dir = root.git_dir();
    let git_repo = git::open(&git_dir);
    let object = git_repo
        .write_blob(b"unreachable but not collected by migration")
        .unwrap()
        .detach();
    run_git(&git_dir, &["config", "core.logAllRefUpdates", "always"]);
    let commit = root
        .run_jj(["log", "--no-graph", "-r@", "-Tcommit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    run_git(
        &git_dir,
        &["update-ref", "refs/remotes/origin/main", &commit],
    );
    assert!(git_dir.join("logs/refs/remotes/origin/main").is_file());

    root.run_jj(["migrate"]).success();
    assert!(!git_dir.join("logs").exists());
    assert!(
        !git::open(&git_dir)
            .config_snapshot()
            .boolean("core.logAllRefUpdates")
            .unwrap()
    );
    assert!(git_repo.find_object(object).is_ok());
    let operation = root.current_operation_id();
    root.run_jj(["migrate"]).success();
    assert_eq!(root.current_operation_id(), operation);

    // Even an overriding user configuration must not re-enable kk reflogs.
    run_git(&git_dir, &["config", "core.logAllRefUpdates", "always"]);
    root.write_file("file", "new content");
    root.run_jj(["commit", "-m", "native write"]).success();
    assert!(!git_dir.join("logs").exists());
    let remote = test_env.env_root().join("remote");
    let remote_git = git::init(&remote);
    git::add_commit(
        &remote_git,
        "refs/heads/main",
        "remote",
        b"remote content",
        "remote",
        &[],
    );
    root.run_jj(["remote", "add", "origin", remote.to_str().unwrap()])
        .success();
    root.run_jj(["fetch"]).success();
    assert!(!git_dir.join("logs").exists());
    assert!(!git_dir.join("FETCH_HEAD").exists());
    root.run_jj(["util", "gc", "--expire=now"]).success();
    assert!(git::open(&git_dir).find_object(object).is_err());
}

#[test]
fn test_gc_leaves_conversion_metadata_for_migrate() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let root = test_env.work_dir("repo");
    root.run_jj(["bookmark", "create", "main"]).success();
    let commit = root
        .run_jj(["log", "--no-graph", "-r@", "-Tcommit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    let git_dir = root.git_dir();
    run_git(&git_dir, &["read-tree", &commit]);
    run_git(&git_dir, &["update-ref", "refs/heads/main", &commit]);
    run_git(&git_dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    root.run_jj(["util", "gc", "--expire=now"]).success();
    assert!(git_dir.join("index").exists());
    assert!(!git::open(&git_dir).head().unwrap().is_unborn());
    root.run_jj(["migrate"]).success();
    assert!(!git_dir.join("index").exists());
    assert!(git::open(&git_dir).head().unwrap().is_unborn());
}
