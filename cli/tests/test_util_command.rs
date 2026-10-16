// Copyright 2023 The Jujutsu Authors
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

use insta::assert_snapshot;
use test_case::test_case;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::TestWorkspace;
use testutils::git;

use crate::common::TestEnvironment;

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

#[test_case(TestRepoBackend::Simple, "Simple" ; "simple backend")]
#[test_case(TestRepoBackend::Git, "git" ; "git backend")]
fn test_util_backend_name(backend: TestRepoBackend, expected_name: &str) {
    let test_env = TestEnvironment::default();
    let test_workspace = TestWorkspace::init_with_backend(backend);
    let root = test_workspace.workspace.workspace_root();
    let output = test_env
        .run_jj_in(&root, ["util", "backend", "name"])
        .success();
    assert_eq!(output.stdout.raw(), &[expected_name, "\n"].concat());
}

#[test]
fn test_util_config_schema() {
    let test_env = TestEnvironment::default();
    let output = test_env.run_jj_in(".", ["util", "config-schema"]);
    // Validate partial snapshot, redacting any lines nested 2+ indent levels.
    insta::with_settings!({filters => vec![(r"(?m)(^        .*$\r?\n)+", "        [...]\n")]}, {
        assert_snapshot!(output, @r#"
        {
            "$schema": "http://json-schema.org/draft-04/schema",
            "$comment": "`taplo` and the corresponding VS Code plugins only support version draft-04 of JSON Schema, see <https://taplo.tamasfe.dev/configuration/developing-schemas.html>. draft-07 is mostly compatible with it, newer versions may not be.",
            "title": "Jujutsu config",
            "type": "object",
            "description": "User configuration for Jujutsu VCS. See https://docs.jj-vcs.dev/latest/config/ for details",
            "properties": {
                [...]
            }
        }
        [EOF]
        "#);
    });
}

#[test]
fn test_gc_args() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    let output = work_dir.run_jj(["util", "gc"]);
    insta::assert_snapshot!(output, @"");

    let output = work_dir.run_jj(["util", "gc", "--at-op=@-"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Cannot garbage collect from a non-head operation
    [EOF]
    [exit status: 1]
    ");

    let output = work_dir.run_jj(["util", "gc", "--expire=foobar"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: --expire only accepts 'now'
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_gc_operation_log() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    // Create an operation.
    work_dir.write_file("file", "a change\n");
    work_dir.run_jj(["commit", "-m", "a change"]).success();
    let op_to_remove = work_dir.current_operation_id();

    // Make another operation the head.
    work_dir.write_file("file", "another change\n");
    work_dir
        .run_jj(["commit", "-m", "another change"])
        .success();

    // This works before the operation is removed.
    work_dir
        .run_jj(["debug", "object", "operation", &op_to_remove])
        .success();

    // Remove some operations.
    work_dir.run_jj(["operation", "abandon", "..@-"]).success();
    work_dir.run_jj(["util", "gc", "--expire=now"]).success();

    // Now this doesn't work.
    let output = work_dir.run_jj(["debug", "object", "operation", &op_to_remove]);
    insta::assert_snapshot!(output.strip_stderr_last_line(), @"
    ------- stderr -------
    Internal error: Failed to load an operation
    Caused by:
    1: Object 2bf28acab8bf15817f17f696d4483584440e13d155280691c7dd5abfa2e7e9b67258f06022cfdd5b86295cbfcfd42e9132740b8d3a75d18c2b0718b45f69d8d9 of type operation not found
    2: Cannot access $TEST_ENV/repo/.kk/repo/op_store/operations/2bf28acab8bf15817f17f696d4483584440e13d155280691c7dd5abfa2e7e9b67258f06022cfdd5b86295cbfcfd42e9132740b8d3a75d18c2b0718b45f69d8d9
    [EOF]
    [exit status: 255]
    ");
}

#[test_case(false; "default expiration")]
#[test_case(true; "immediate expiration")]
fn test_gc_clears_reflogs(expire_now: bool) {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    work_dir.write_file("file", "old content\n");
    work_dir.run_jj(["describe", "-m", "old"]).success();
    let old_operation = work_dir.current_operation_id();
    work_dir.write_file("file", "current content\n");
    work_dir.run_jj(["describe", "-m", "current"]).success();
    let current_operation = work_dir.current_operation_id();
    let current_commit = work_dir
        .run_jj(["log", "--no-graph", "-r", "@", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .to_owned();

    let git_dir = work_dir.git_dir();
    let git_repo = git::open(&git_dir);
    let reference = "refs/reflog-test";
    let reflog_only = git::add_commit(
        &git_repo,
        reference,
        "file",
        b"reflog-only content",
        "reflog-only commit",
        &[],
    );
    run_git(&git_dir, &["config", "gc.reflogExpire", "never"]);
    run_git(&git_dir, &["config", "gc.reflogExpireUnreachable", "never"]);
    run_git(
        &git_dir,
        &["update-ref", "--create-reflog", reference, &current_commit],
    );
    let reflog_path = git_dir.join("logs").join(reference);
    assert!(
        fs::read_to_string(&reflog_path)
            .unwrap()
            .contains(&reflog_only.commit_id.to_string())
    );

    let mut args = vec!["util", "gc"];
    if expire_now {
        args.push("--expire=now");
    }
    work_dir.run_jj(args).success();

    assert!(fs::read(&reflog_path).unwrap().is_empty());
    let git_repo = git::open(&git_dir);
    assert_eq!(
        git_repo.find_commit(reflog_only.commit_id).is_ok(),
        !expire_now
    );
    assert_eq!(work_dir.current_operation_id(), current_operation);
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
        "old content\n"
    );
}

#[test_case(false, false; "regular index")]
#[test_case(true, false; "split index")]
#[test_case(false, true; "regular index with unsaved content")]
#[test_case(true, true; "split index with unsaved content")]
fn test_gc_cleans_git_index(split_index: bool, unsaved_content: bool) {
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
        let output = work_dir.run_jj(["util", "gc", "--expire=now"]);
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

    work_dir.run_jj(["util", "gc"]).success();
    for (path, _) in &index_files {
        assert!(!path.exists());
    }
    assert!(!git_dir.join("index.lock").exists());
    work_dir.run_jj(["util", "gc", "--expire=now"]).success();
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
fn test_gc_preserves_unreadable_git_index(corrupt: bool) {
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
    let output = work_dir.run_jj(["util", "gc", "--expire=now"]);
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
fn test_gc_cleans_unused_git_index(orphan_shared_index: bool, object_hash: &str) {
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

    work_dir.run_jj(["util", "gc"]).success();
    for path in index_files {
        assert!(!path.exists());
    }
    assert_eq!(fs::read(other_file).unwrap(), b"preserve");
}

#[test_case(false, false, "sha1"; "loose refs with symbolic HEAD")]
#[test_case(true, true, "sha1"; "packed refs with detached HEAD")]
#[test_case(true, false, "sha256"; "packed sha256 refs")]
fn test_gc_cleans_git_refs(packed: bool, detached: bool, object_hash: &str) {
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
    assert_eq!(work_dir.current_operation_id(), operation);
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
    work_dir.run_jj(["util", "gc", "--expire=now"]).success();
}

#[test]
fn test_shell_completions() {
    #[track_caller]
    fn test(shell: &str) {
        let test_env = TestEnvironment::default();
        // Use the local backend because GitBackend::gc() depends on the git CLI.
        let output = test_env
            .run_jj_in(".", ["util", "completion", shell])
            .success();
        // Ensures only stdout contains text
        assert!(
            !output.stdout.is_empty() && output.stderr.is_empty(),
            "{output}"
        );
    }

    test("bash");
    test("elvish");
    test("fish");
    test("nushell");
    test("power-shell");
    test("zsh");
}

#[test]
fn test_util_diff() {
    let test_env = TestEnvironment::default();
    let work_dir = test_env.work_dir("").create_dir("work");

    // file1 == file2, != file3
    work_dir.write_file("file1", "foo\nbar\n");
    work_dir.write_file("file2", "foo\nbar\n");
    work_dir.write_file("file3", "foo\nbaz\n");

    let output = work_dir.run_jj(["util", "diff", "--git", "file1", "file2"]);
    insta::assert_snapshot!(output, @"");

    let output = work_dir.run_jj(["util", "diff", "--git", "file1", "file3"]);
    insta::assert_snapshot!(output, @"
    diff --git a/file1 b/file3
    --- file1
    +++ file3
    @@ -1,2 +1,2 @@
     foo
    -bar
    +baz
    [EOF]
    ");

    let output = work_dir.run_jj(["util", "diff", "file1", "file3", "--color=debug"]);
    insta::assert_snapshot!(output, @"
    [38;5;3m<<diff color_words header::Modified file3 (file1 => file3):>>[39m
    [2m[38;5;1m<<diff color_words context removed line_number::   1>>[0m<<diff color_words context:: >>[2m[38;5;2m<<diff color_words context added line_number::   1>>[0m<<diff color_words context::: foo>>
    [38;5;1m<<diff color_words removed line_number::   2>>[39m<<diff color_words:: >>[38;5;2m<<diff color_words added line_number::   2>>[39m<<diff color_words::: >>[4m[38;5;1m<<diff color_words removed token::bar>>[38;5;2m<<diff color_words added token::baz>>[24m[39m<<diff color_words::>>
    [EOF]
    ");
}

#[test]
fn test_util_exec() {
    let test_env = TestEnvironment::default();
    let formatter_path = assert_cmd::cargo::cargo_bin!("fake-formatter");
    let output = test_env.run_jj_in(
        ".",
        [
            "util",
            "exec",
            "--",
            formatter_path.to_str().unwrap(),
            "--append",
            "hello",
        ],
    );
    // Ensures only stdout contains text
    insta::assert_snapshot!(output, @"hello[EOF]");
}

#[test]
fn test_util_exec_fail() {
    let test_env = TestEnvironment::default();
    let formatter_path = assert_cmd::cargo::cargo_bin!("fake-formatter");
    let output = test_env.run_jj_in(
        ".",
        [
            "util",
            "exec",
            "--",
            formatter_path.to_str().unwrap(),
            "--badopt",
        ],
    );
    // Ensures only stdout contains text
    insta::assert_snapshot!(output.normalize_stderr_with(|s| s.replace(".exe", "")), @"
    ------- stderr -------
    error: unexpected argument '--badopt' found

      tip: a similar argument exists: '--abort'

    Usage: fake-formatter --abort

    For more information, try '--help'.
    [EOF]
    [exit status: 2]
    ");
}

#[test]
fn test_util_exec_not_found() {
    let test_env = TestEnvironment::default();
    let output = test_env.run_jj_in(".", ["util", "exec", "--", "jj-test-missing-program"]);
    insta::assert_snapshot!(output.strip_stderr_last_line(), @"
    ------- stderr -------
    Error: Failed to execute external command 'jj-test-missing-program'
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_util_exec_crash() {
    let test_env = TestEnvironment::default();
    let formatter_path = assert_cmd::cargo::cargo_bin!("fake-formatter");
    let output = test_env.run_jj_in(
        ".",
        [
            "util",
            "exec",
            "--",
            formatter_path.to_str().unwrap(),
            "--abort",
        ],
    );

    if cfg!(unix) {
        insta::assert_snapshot!(output, @"
        ------- stderr -------
        Error: External command was terminated by signal: 15 (SIGTERM)
        [EOF]
        [exit status: 1]
        ");
    } else if cfg!(windows) {
        // abort produces STATUS_STACK_BUFFER_OVERRUN (0xc0000409)
        insta::assert_snapshot!(output, @r"
        [exit status: -1073740791]
        ");
    }
}

#[cfg(unix)]
#[test]
fn test_util_exec_sets_env() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let output = test_env.run_jj_in(
        ".",
        [
            "-R",
            "repo",
            "util",
            "exec",
            "--",
            "/bin/sh",
            "-c",
            r#"echo "$JJ_WORKSPACE_ROOT""#,
        ],
    );
    insta::assert_snapshot!(output, @"
    $TEST_ENV/repo
    [EOF]
    ");
}

#[test]
fn test_install_man_pages() -> TestResult {
    let test_env = TestEnvironment::default();

    // no man pages present
    let man_dir = test_env.env_root().join("man1");
    assert!(!man_dir.exists());

    // install man pages
    let output = test_env.run_jj_in(".", ["util", "install-man-pages", "."]);
    insta::assert_snapshot!(output, @"");

    // Confirm the installed pages belong to kk and cannot overwrite jj's pages.
    assert!(man_dir.is_dir());
    assert!(man_dir.join("kk.1").is_file());
    assert!(!man_dir.join("jj.1").exists());
    assert!(fs::read_dir(man_dir)?.next().is_some());
    Ok(())
}

#[test]
fn test_util_snapshot() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("foo", "foo");

    let output = work_dir.run_jj(["util", "snapshot"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Snapshot complete.
    [EOF]
    ");
}

#[test]
fn test_util_snapshot_nothing_changed() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    let output = work_dir.run_jj(["util", "snapshot"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    No snapshot needed.
    [EOF]
    ");
}
