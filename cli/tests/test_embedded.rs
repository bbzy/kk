// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::env;
use std::process::Command;

use jj_cli::embedded::ChangedFile;
use jj_cli::embedded::DiffScope;
use jj_cli::embedded::FileStatus;
use jj_cli::embedded::Repository;

use crate::common::TestEnvironment;

// Run each case with a private configuration root shared by the library and CLI.
fn test_environment(name: &str) -> Option<TestEnvironment> {
    let config_var = "KK_EMBEDDED_TEST_CONFIG";
    if let Some(config_dir) = env::var_os(config_var) {
        let mut test_env = TestEnvironment::default();
        test_env.add_env_var("XDG_CONFIG_HOME", &config_dir);
        test_env.add_env_var("APPDATA", config_dir);
        return Some(test_env);
    }

    let config_dir = tempfile::tempdir().unwrap();
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", &format!("test_embedded::{name}")])
        .env(config_var, config_dir.path())
        .env("XDG_CONFIG_HOME", config_dir.path())
        .env("APPDATA", config_dir.path())
        .env("KK_CONFIG", config_dir.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    None
}

#[test]
fn pinned_queries_match_cli_after_the_workspace_advances() {
    let Some(env) = test_environment("pinned_queries_match_cli_after_the_workspace_advances")
    else {
        return;
    };
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let fsmonitor = if cfg!(feature = "watchman") {
        "watchman"
    } else {
        "none"
    };
    work.run_jj(["config", "set", "--repo", "fsmonitor.backend", fsmonitor])
        .success();
    if cfg!(feature = "watchman") {
        work.write_file(".watchmanconfig", "{}");
    }

    work.run_jj(["config", "set", "--repo", "user.name", "Test User"])
        .success();
    work.run_jj(["config", "set", "--repo", "user.email", "test@example.org"])
        .success();
    work.run_jj([
        "config",
        "set",
        "--repo",
        "revset-aliases.embedded_test",
        "@",
    ])
    .success();
    work.run_jj(["config", "set", "--repo", "revsets.log", "embedded_test"])
        .success();
    work.create_dir("nested");
    work.write_file("original", "original\n");
    work.write_file("nested/unmodified", "fixed");
    work.run_jj(["commit", "-m", "base"]).success();
    work.run_jj(["describe", "-m", "editing"]).success();

    let repository = Repository::open(&work.root().join("nested")).unwrap();
    assert_eq!(repository.root(), work.root());
    let previous = repository.latest_operation().unwrap();
    assert_eq!(previous, work.current_operation_id());
    work.remove_file("original");
    work.write_file("renamed.txt", "original\n");
    work.write_file("empty", "");
    work.write_file("nested/literal[1].txt", "literal");
    assert_eq!(repository.latest_operation().unwrap(), previous);

    let operation = repository.capture_working_copy().unwrap();
    assert_ne!(operation, previous);
    assert_eq!(operation, work.current_operation_id());
    let snapshot = repository.snapshot_at(&operation).unwrap();
    let template = r#"commit_id.shortest(8) ++ " " ++ description.first_line() ++ "\n""#;
    let expected_log = work
        .run_jj([
            "--at-operation",
            &operation,
            "log",
            "-G",
            "-n",
            "1",
            "-T",
            template,
        ])
        .success();
    assert_eq!(
        snapshot.revisions(None, 1, template).unwrap(),
        expected_log.stdout.raw().as_bytes()
    );
    assert_eq!(
        snapshot
            .revisions(Some("embedded_test"), 1, template)
            .unwrap(),
        expected_log.stdout.raw().as_bytes()
    );
    assert!(snapshot.revisions(None, 0, template).unwrap().is_empty());

    let renamed = ChangedFile {
        path: "renamed.txt".to_owned(),
        status: FileStatus::Renamed,
        source: Some("original".to_owned()),
        has_conflict: false,
    };
    let changes = snapshot
        .changed_files(DiffScope::Change("@"), None)
        .unwrap();
    assert!(changes.contains(&renamed));
    assert_eq!(
        snapshot
            .changed_files(
                DiffScope::Comparison {
                    base: "@-",
                    target: "@"
                },
                Some("renamed.txt"),
            )
            .unwrap(),
        [renamed]
    );

    work.write_file("renamed.txt", "third\n");
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| snapshot.file("@", "renamed.txt").unwrap());
        work.run_jj(["util", "snapshot"]).success();
        assert_eq!(reader.join().unwrap(), Some(b"original\n".to_vec()));
    });
    let advanced = work.current_operation_id();
    assert_ne!(advanced, operation);
    assert_eq!(
        snapshot.file("@", "renamed.txt").unwrap(),
        Some(b"original\n".to_vec())
    );
    assert_eq!(snapshot.file("@", "empty").unwrap(), Some(Vec::new()));
    assert_eq!(snapshot.file("@", "original").unwrap(), None);
    assert_eq!(
        snapshot.file("@", "nested/literal[1].txt").unwrap(),
        Some(b"literal".to_vec())
    );
    assert!(
        snapshot
            .file("@", "nested")
            .unwrap_err()
            .to_string()
            .contains("directory")
    );
    assert!(snapshot.file("@", "../original").is_err());
    assert_eq!(work.current_operation_id(), advanced);
}

#[test]
fn capture_reports_a_stale_working_copy() {
    let Some(env) = test_environment("capture_reports_a_stale_working_copy") else {
        return;
    };
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["config", "set", "--repo", "fsmonitor.backend", "none"])
        .success();
    main.run_jj([
        "config",
        "set",
        "--repo",
        "snapshot.auto-update-stale",
        "false",
    ])
    .success();
    main.write_file("file", "contents\n");
    main.run_jj(["new"]).success();
    main.run_jj(["workspace", "add", "-r", "@-", "../secondary"]).success();
    let secondary = env.work_dir("secondary");
    let repository = Repository::open(secondary.root()).unwrap();

    main.write_file("file", "changed in main\n");
    secondary.write_file("file", "changed in second\n");
    main.run_jj(["squash"]).success();
    let operation = main.current_operation_id();
    let error = repository.capture_working_copy().unwrap_err();
    assert!(error.is_stale_working_copy(), "{error}");
    assert_eq!(main.current_operation_id(), operation);
}

#[test]
fn merge_diff_and_materialized_file_bytes_match_cli() {
    let Some(env) = test_environment("merge_diff_and_materialized_file_bytes_match_cli") else {
        return;
    };
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.run_jj(["config", "set", "--repo", "fsmonitor.backend", "none"])
        .success();
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("payload.bin", "payload\r\n");
    work.write_file("shared.txt", "base\n");
    work.run_jj(["describe", "-m", "base"]).success();

    work.run_jj(["new", "-m", "first"]).success();
    work.write_file("shared.txt", "first\n");
    work.write_file("first.txt", "inherited from the first parent\n");
    work.run_jj(["new", "@-", "-m", "second"]).success();
    work.write_file("shared.txt", "second\n");
    work.write_file("second.txt", "inherited from the second parent\n");
    work.run_jj(["new", "@-+", "-m", "merge"]).success();
    work.write_file("merge.txt", "new in the merge\n");
    work.run_jj(["util", "snapshot"]).success();

    let repository = Repository::open(work.root()).unwrap();
    let operation = repository.latest_operation().unwrap();
    let snapshot = repository.snapshot_at(&operation).unwrap();
    let change = snapshot
        .changed_files(DiffScope::Change("@"), None)
        .unwrap();
    assert_eq!(
        change,
        [ChangedFile {
            path: "merge.txt".to_owned(),
            status: FileStatus::Added,
            source: None,
            has_conflict: false,
        }]
    );

    let changes = snapshot
        .changed_files(
            DiffScope::Comparison {
                base: "@--",
                target: "@",
            },
            Some("shared.txt"),
        )
        .unwrap();
    assert_eq!(changes.len(), 1);
    assert!(changes[0].has_conflict);

    let template = r#"'"file: " ++ path ++ "\n"'"#;
    work.run_jj(["config", "set", "--repo", "templates.file_show", template])
        .success();
    for path in ["payload.bin", "shared.txt"] {
        let cli = work
            .run_jj(["--at-operation", &operation, "file", "show", path])
            .success();
        let content = snapshot.file("@", path).unwrap().unwrap();
        assert_eq!(content, cli.stdout.raw().as_bytes());

        let marker = if path == "payload.bin" {
            "version https://git-lfs.github.com/spec/v1"
        } else {
            "<<<<<<< conflict 1 of 1"
        };
        assert!(cli.stdout.raw().contains(marker));
    }

    assert_eq!(work.current_operation_id(), operation);
}

#[test]
fn queries_accept_private_operation_prefixes_and_reject_ambiguity() {
    let Some(env) =
        test_environment("queries_accept_private_operation_prefixes_and_reject_ambiguity")
    else {
        return;
    };
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file("original", "original");
    work.run_jj(["commit", "-m", "base"]).success();

    let repository = Repository::open(work.root()).unwrap();
    let published = work.current_operation_id();
    work.write_file("private", "private content");
    let output = work
        .run_jj(["squash", "--no-integrate-operation"])
        .success();
    let prefix = output
        .stderr
        .raw()
        .lines()
        .find_map(|line| {
            line.strip_prefix(
                "Operation left uncommitted because --no-integrate-operation was requested: ",
            )
        })
        .unwrap();
    assert_eq!(prefix.len(), 12);
    assert_eq!(work.current_operation_id(), published);
    assert!(repository.snapshot_at(&prefix[..11]).is_err());

    let snapshot = repository.snapshot_at(prefix).unwrap();
    assert_eq!(snapshot.operation(), prefix);
    assert_eq!(
        snapshot.file("@-", "private").unwrap(),
        Some(b"private content".to_vec())
    );
    let template = "commit_id";
    let log = work
        .run_jj([
            "--at-operation",
            prefix,
            "log",
            "-G",
            "-r",
            "@-",
            "-n",
            "1",
            "-T",
            template,
        ])
        .success();
    assert_eq!(
        snapshot.revisions(Some("@-"), 1, template).unwrap(),
        log.stdout.raw().as_bytes()
    );
    assert_eq!(
        repository
            .snapshot_at(&published)
            .unwrap()
            .file("@-", "private")
            .unwrap(),
        None
    );

    // Install another operation key with the same prefix in this fixture.
    let full_id = work
        .run_jj([
            "--at-operation",
            prefix,
            "op",
            "log",
            "-G",
            "-n",
            "1",
            "-T",
            "id",
        ])
        .success();
    let mut collision = jj_lib::hex_util::decode_hex(full_id.stdout.raw().trim()).unwrap();
    let store =
        jj_lib::metadata::MetadataStore::load(&work.root().join(".kk/repo/metadata.db"), true)
            .unwrap();
    let owner = store.session().unwrap();
    owner.begin().unwrap();
    let scope = owner.scope(jj_lib::metadata::ROOT, jj_lib::metadata::ROOT);
    let encoded = scope.object("operation", &collision).unwrap().unwrap();
    *collision.last_mut().unwrap() ^= 1;
    scope
        .insert_object("operation", &collision, encoded)
        .unwrap();
    owner.commit().unwrap();

    let error = snapshot.file("@-", "private").unwrap_err();
    assert!(error.to_string().contains("ambiguous"), "{error}");
    assert_eq!(work.current_operation_id(), published);
}
