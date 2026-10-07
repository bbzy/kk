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

use insta::assert_snapshot;
use test_case::test_case;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::TestWorkspace;

use crate::common::TestEnvironment;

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
            "title": "kk config",
            "type": "object",
            "description": "User configuration for kk VCS. See https://docs.jj-vcs.dev/latest/config/ for details",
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

    let output = work_dir.run_jj(["util", "gc", "--expire=now"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        output
            .stderr
            .raw()
            .contains("unexpected argument '--expire'")
    );
    let help = work_dir.run_jj(["util", "gc", "--help"]).success();
    assert!(!help.stdout.raw().contains("--expire"));
    assert!(help.stdout.raw().contains("deleted immediately"));

    let markdown = work_dir.run_jj(["util", "markdown-help"]).success();
    let actual = markdown
        .stdout
        .raw()
        .split_once("## `kk util gc`\n")
        .unwrap()
        .1
        .split("\n## ")
        .next()
        .unwrap()
        .trim();
    let expected = include_str!("cli-reference@.md.snap")
        .split_once("## `kk util gc`\n")
        .unwrap()
        .1
        .split("\n## ")
        .next()
        .unwrap()
        .trim();
    assert_eq!(actual, expected);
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
    work_dir.run_jj(["util", "gc"]).success();

    // Now this doesn't work.
    let output = work_dir.run_jj(["debug", "object", "operation", &op_to_remove]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Internal error: Failed to load an operation
    Caused by: Object bf5ae4a02ebc6d6c10931568f80889b63652eef03d857a5c8c258eaf0e53796597a321d20ec074c3657d22eefce529aa6cedf8218d4b7bb6f76d02fac76530f4 of type operation not found
    [EOF]
    [exit status: 255]
    ");
}

#[test]
fn test_gc_lfs_retains_history_and_immediately_collects_orphans() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitattributes", "*.bin filter=lfs\n");
    work.write_file("old.bin", "historical payload");
    let encoded = work
        .run_jj(["file", "show", "old.bin"])
        .success()
        .stdout
        .into_raw();
    let pointer = jj_lib::lfs::Pointer::parse(encoded.as_bytes()).unwrap();
    let oid = pointer.oid.to_string();
    let payload = work
        .git_dir()
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(&oid);
    fs::remove_file(work.root().join("old.bin")).unwrap();
    work.run_jj(["status"]).success();
    // Only old operation history still needs this version.
    work.run_jj(["util", "gc"]).success();
    assert!(payload.exists());
    work.run_jj(["new"]).success();
    work.run_jj(["op", "abandon", "..@-"]).success();
    work.run_jj(["util", "gc"]).success();
    assert!(!payload.exists());
    work.run_jj(["util", "gc"]).success();
}

#[test]
fn test_gc_lfs_ignores_payload_age_and_keeps_current_references() {
    use std::time::Duration;
    use std::time::SystemTime;

    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitattributes", "*.bin filter=lfs\n");
    work.write_file("keep.bin", "referenced payload");
    let encoded = work
        .run_jj(["file", "show", "keep.bin"])
        .success()
        .stdout
        .into_raw();
    let pointer = jj_lib::lfs::Pointer::parse(encoded.as_bytes()).unwrap();
    let oid = pointer.oid.to_string();
    let objects = work.git_dir().join("lfs/objects");
    let referenced = objects.join(&oid[..2]).join(&oid[2..4]).join(&oid);
    let orphan_oid = "a".repeat(64);
    let orphan = objects.join("aa/aa").join(&orphan_oid);
    fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    fs::write(&orphan, "fresh orphan").unwrap();
    // Clock skew must not make an unreferenced payload permanent.
    let future = SystemTime::now() + Duration::from_secs(30 * 86400);
    for path in [&referenced, &orphan] {
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(future))
            .unwrap();
    }
    work.run_jj(["util", "gc"]).success();
    assert!(referenced.exists());
    assert!(!orphan.exists());
    assert_eq!(
        fs::read_to_string(work.root().join("keep.bin")).unwrap(),
        "referenced payload"
    );
}

#[test]
fn test_gc_lfs_keeps_external_storage() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let storage = env.env_root().join("shared-lfs");
    fs::create_dir_all(&storage).unwrap();
    let git = gix::open(work.git_dir()).unwrap();
    let mut config = git.config_snapshot().clone();
    config
        .set_raw_value("lfs.storage", storage.to_str().unwrap())
        .unwrap();
    fs::write(work.git_dir().join("config"), config.to_string()).unwrap();
    let orphan = storage.join("objects/aa/aa").join("a".repeat(64));
    fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    fs::write(&orphan, "another repository's payload").unwrap();
    work.run_jj(["util", "gc"]).success();
    assert!(orphan.exists());
}

#[test]
fn test_gc_requires_exclusive_maintenance_lock() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(work.root().join(".kk/repo/maintenance.lock"))
        .unwrap();
    lock.lock_shared().unwrap();
    let output = work.run_jj(["util", "gc"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output
            .stderr
            .raw()
            .contains("Cannot lock repository for maintenance")
    );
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
    let formatter_path = crate::common::test_binary!("fake-formatter");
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
    let formatter_path = crate::common::test_binary!("fake-formatter");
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
    let formatter_path = crate::common::test_binary!("fake-formatter");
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
            r#"echo "$KK_WORKSPACE_ROOT""#,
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

#[test]
fn test_util_snapshot_does_not_prepare_summary_templates() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    work_dir.write_file("foo", "content\n");

    work_dir
        .run_jj([
            "--config",
            "templates.commit_summary='invalid_template()'",
            "--config",
            "templates.op_summary='invalid_template()'",
            "util",
            "snapshot",
        ])
        .success();
    let recorded = work_dir
        .run_jj(["--ignore-working-copy", "file", "show", "foo"])
        .success();
    assert_eq!(recorded.stdout.raw(), "content\n");

    work_dir.write_file("foo", "unsnapshotted\n");
    work_dir
        .run_jj(["--ignore-working-copy", "util", "snapshot"])
        .success();
    let recorded = work_dir
        .run_jj(["--ignore-working-copy", "file", "show", "foo"])
        .success();
    assert_eq!(recorded.stdout.raw(), "content\n");
}

#[test]
#[ignore = "creates a large disposable working copy for snapshot profiling"]
fn large_snapshot_profile() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let entries: usize = 229901;
    for directory in 0..entries.div_ceil(1024) {
        fs::create_dir(work.root().join(format!("dir-{directory}"))).unwrap();
    }
    for index in 0..entries {
        work.write_file(
            format!("dir-{}/file-{index}", index / 1024),
            "small tracked file\n",
        );
    }

    let started = std::time::Instant::now();
    work.run_jj(["util", "snapshot"]).success();
    let initial_ms = started.elapsed().as_secs_f64() * 1000.0;
    let recorded = work
        .run_jj(["--ignore-working-copy", "file", "list"])
        .success();
    assert_eq!(recorded.stdout.raw().lines().count(), entries);
    let mut samples = Vec::new();
    for iteration in 0..3 {
        for changed in [false, true] {
            if changed {
                work.write_file("dir-0/file-0", format!("changed {iteration}\n"));
            }
            let started = std::time::Instant::now();
            work.run_jj(["util", "snapshot"]).success();
            samples.push(serde_json::json!({
                "iteration": iteration, "changed": changed,
                "milliseconds": started.elapsed().as_secs_f64() * 1000.0,
            }));
        }
    }
    let recorded = work
        .run_jj(["--ignore-working-copy", "file", "show", "dir-0/file-0"])
        .success();
    assert_eq!(recorded.stdout.raw(), "changed 2\n");
    eprintln!(
        "LARGE_SNAPSHOT_PROFILE {}",
        serde_json::json!({"entries": entries, "initial_ms": initial_ms, "samples": samples})
    );
}
