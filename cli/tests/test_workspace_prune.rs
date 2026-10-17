// Copyright 2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;

use itertools::Itertools as _;
use jj_lib::simple_workspace_store::SimpleWorkspaceStore;
use jj_lib::workspace_store::WorkspaceStore as _;
use test_case::test_case;

use crate::common::TestEnvironment;
use crate::common::TestWorkDir;

fn workspace_store(work: &TestWorkDir) -> SimpleWorkspaceStore {
    SimpleWorkspaceStore::load(&work.root().join(".kk/repo/workspace_store")).unwrap()
}

fn operation(work: &TestWorkDir) -> String {
    work.run_jj([
        "--ignore-working-copy",
        "op",
        "log",
        "--no-graph",
        "-n1",
        "-T",
        "id",
    ])
    .success()
    .stdout
    .into_raw()
}

#[test]
fn test_workspace_prune_missing_paths_preserves_files_and_commits() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.write_file("tracked", "initial");
    main.run_jj(["commit", "-m", "initial"]).success();
    for name in ["alive", "missing", "metadata", "forgotten"] {
        main.run_jj(["workspace", "add", &format!("../{name}")])
            .success();
    }
    let missing = env.work_dir("missing");
    missing.write_file("tracked", "saved work");
    let saved = missing
        .run_jj(["log", "--no-graph", "-r@", "-T", "commit_id"])
        .success()
        .stdout
        .into_raw();
    main.run_jj(["workspace", "forget", "forgotten"]).success();
    fs::remove_dir_all(missing.root()).unwrap();
    fs::remove_dir_all(env.env_root().join("metadata/.kk")).unwrap();
    fs::remove_dir_all(env.env_root().join("forgotten")).unwrap();
    env.work_dir("metadata").write_file("untracked", "keep me");

    let store = workspace_store(&main);
    let namespace = store
        .submodule_namespace("metadata".as_ref(), None)
        .unwrap();
    main.create_dir_all(format!(".kk/repo/submodules/{namespace}"));
    main.write_file(
        format!(".kk/repo/submodules/{namespace}/payload"),
        "child work",
    );
    main.create_dir_all(".kk/repo/store/git/lfs/objects");
    main.write_file(".kk/repo/store/git/lfs/objects/payload", "lfs work");
    let checkout = fs::read(main.root().join(".kk/working_copy/checkout")).unwrap();
    let tree_state = fs::read(main.root().join(".kk/working_copy/tree_state")).unwrap();
    main.write_file("tracked", "not snapshotted");
    env.work_dir("alive")
        .write_file("tracked", "also not snapshotted");

    let output = main.run_jj(["workspace", "prune"]).success();
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Pruned workspace 'forgotten' at '$TEST_ENV/forgotten': workspace directory is missing.
    Pruned workspace 'metadata' at '$TEST_ENV/metadata': .kk directory is missing.
    Pruned workspace 'missing' at '$TEST_ENV/missing': workspace directory is missing.
    [EOF]
    ");
    assert_eq!(
        store
            .workspace_paths()
            .unwrap()
            .keys()
            .map(|name| name.as_str())
            .collect_vec(),
        ["alive", "default"]
    );
    assert_eq!(
        store
            .submodule_namespace("metadata".as_ref(), None)
            .unwrap(),
        namespace
    );
    assert_eq!(
        fs::read_to_string(
            main.root()
                .join(format!(".kk/repo/submodules/{namespace}/payload"))
        )
        .unwrap(),
        "child work"
    );
    assert_eq!(
        fs::read_to_string(main.root().join(".kk/repo/store/git/lfs/objects/payload")).unwrap(),
        "lfs work"
    );
    assert_eq!(
        fs::read_to_string(env.env_root().join("metadata/untracked")).unwrap(),
        "keep me"
    );
    assert_eq!(
        fs::read_to_string(main.root().join("tracked")).unwrap(),
        "not snapshotted"
    );
    assert_eq!(
        fs::read_to_string(env.env_root().join("alive/tracked")).unwrap(),
        "also not snapshotted"
    );
    assert_eq!(
        fs::read(main.root().join(".kk/working_copy/checkout")).unwrap(),
        checkout
    );
    assert_eq!(
        fs::read(main.root().join(".kk/working_copy/tree_state")).unwrap(),
        tree_state
    );
    let output = main
        .run_jj([
            "--ignore-working-copy",
            "file",
            "show",
            "-r",
            &saved,
            "tracked",
        ])
        .success();
    assert_eq!(output.stdout.raw(), "saved work");
    let output = main
        .run_jj([
            "--ignore-working-copy",
            "workspace",
            "list",
            "-T",
            r#"name ++ "\n""#,
        ])
        .success();
    assert_eq!(output.stdout.raw(), "alive\ndefault\n");
    let after = operation(&main);
    let output = main.run_jj(["workspace", "prune"]).success();
    assert!(output.stderr.raw().contains("Nothing changed."));
    assert_eq!(operation(&main), after);
}

#[test]
fn test_workspace_prune_path_only_retry_does_not_create_operation() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../secondary"]).success();
    // This is also the state left if pruning commits the view update but fails
    // to write the path table. Retrying must finish without another operation.
    main.run_jj(["workspace", "forget", "secondary"]).success();
    fs::remove_dir_all(env.env_root().join("secondary")).unwrap();
    let before = operation(&main);
    main.run_jj(["--ignore-working-copy", "workspace", "prune"])
        .success();
    assert_eq!(operation(&main), before);
    assert!(
        workspace_store(&main)
            .get_workspace_path("secondary".as_ref())
            .unwrap()
            .is_none()
    );
}

#[test]
fn test_workspace_prune_undo_restores_only_registrations() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    for name in ["first", "second"] {
        main.run_jj(["workspace", "add", &format!("../{name}")])
            .success();
        fs::remove_dir_all(env.env_root().join(name)).unwrap();
    }
    main.run_jj(["workspace", "prune"]).success();
    let output = main.run_jj(["undo"]).success();
    assert!(
        output
            .stderr
            .raw()
            .contains("does not restore deleted path records")
    );
    let output = main
        .run_jj([
            "--ignore-working-copy",
            "workspace",
            "list",
            "-T",
            r#"name ++ "\n""#,
        ])
        .success();
    assert_eq!(output.stdout.raw(), "default\nfirst\nsecond\n");
    for name in ["first", "second"] {
        assert!(!env.env_root().join(name).exists());
        assert!(
            workspace_store(&main)
                .get_workspace_path(name.as_ref())
                .unwrap()
                .is_none()
        );
    }
    let before = operation(&main);
    let output = main.run_jj(["workspace", "prune"]).success();
    assert!(output.stderr.raw().contains("no recorded path"));
    assert_eq!(operation(&main), before);
}

#[test]
fn test_workspace_prune_retains_invalid_metadata_and_foreign_paths() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    env.run_jj_in(".", ["init", "foreign"]).success();
    let main = env.work_dir("main");
    for name in ["broken", "foreign", "mismatch", "alive", "file"] {
        main.run_jj(["workspace", "add", "--name", name, &format!("../ws-{name}")])
            .success();
    }
    let store = workspace_store(&main);
    fs::write(
        env.env_root().join("ws-broken/.kk/repo"),
        "missing-repository",
    )
    .unwrap();
    store
        .add("foreign".as_ref(), &env.env_root().join("foreign"))
        .unwrap();
    store
        .add("mismatch".as_ref(), &env.env_root().join("ws-alive"))
        .unwrap();
    fs::remove_dir_all(env.env_root().join("ws-file/.kk")).unwrap();
    fs::write(env.env_root().join("ws-file/.kk"), "keep me").unwrap();
    let before = operation(&main);
    let paths = store.workspace_paths().unwrap();
    let foreign_index = fs::read(
        env.env_root()
            .join("foreign/.kk/repo/workspace_store/index"),
    )
    .unwrap();
    let output = main.run_jj(["workspace", "prune"]).success();
    for name in ["broken", "foreign", "mismatch", "file"] {
        assert!(
            output
                .stderr
                .raw()
                .contains(&format!("Keeping workspace '{name}'"))
        );
    }
    assert_eq!(store.workspace_paths().unwrap(), paths);
    assert_eq!(operation(&main), before);
    assert_eq!(
        fs::read(
            env.env_root()
                .join("foreign/.kk/repo/workspace_store/index")
        )
        .unwrap(),
        foreign_index
    );
    assert_eq!(
        fs::read_to_string(env.env_root().join("ws-file/.kk")).unwrap(),
        "keep me"
    );
}

#[test]
fn test_workspace_prune_protects_current_and_repository_paths() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../secondary"]).success();
    let store = workspace_store(&main);
    store
        .add("secondary".as_ref(), &env.env_root().join("missing"))
        .unwrap();
    store.add("owner".as_ref(), env.env_root()).unwrap();
    let paths = store.workspace_paths().unwrap();
    let output = env
        .work_dir("secondary")
        .run_jj(["workspace", "prune"])
        .success();
    assert!(output.stderr.raw().contains("Nothing changed."));
    assert_eq!(store.workspace_paths().unwrap(), paths);
}

#[test_case("--at-op=@")]
#[test_case("--no-integrate-operation")]
fn test_workspace_prune_rejects_detached_operation(flag: &str) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../secondary"]).success();
    fs::remove_dir_all(env.env_root().join("secondary")).unwrap();
    let before = operation(&main);
    let paths = workspace_store(&main).workspace_paths().unwrap();
    let output = main.run_jj([flag, "workspace", "prune"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.raw().contains("cannot be used with"));
    assert_eq!(operation(&main), before);
    assert_eq!(workspace_store(&main).workspace_paths().unwrap(), paths);
}

#[test]
fn test_workspace_prune_requires_exclusive_maintenance_lock() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../secondary"]).success();
    fs::remove_dir_all(env.env_root().join("secondary")).unwrap();
    let lock = fs::File::open(main.root().join(".kk/repo/maintenance.lock")).unwrap();
    lock.lock_shared().unwrap();
    let output = main.run_jj(["workspace", "prune"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        output
            .stderr
            .raw()
            .contains("Cannot lock repository for maintenance")
    );
    assert!(
        workspace_store(&main)
            .get_workspace_path("secondary".as_ref())
            .unwrap()
            .is_some()
    );
    drop(lock);
    main.run_jj(["workspace", "prune"]).success();
}

#[test]
fn test_workspace_prune_corrupt_path_table_leaves_view_unchanged() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../secondary"]).success();
    fs::remove_dir_all(env.env_root().join("secondary")).unwrap();
    let before = operation(&main);
    let index = main.root().join(".kk/repo/workspace_store/index");
    let original = fs::read(&index).unwrap();
    fs::write(&index, b"invalid protobuf").unwrap();
    assert!(!main.run_jj(["workspace", "prune"]).status.success());
    assert_eq!(fs::read(&index).unwrap(), b"invalid protobuf");
    fs::write(&index, original).unwrap();
    assert_eq!(operation(&main), before);
    main.run_jj(["workspace", "prune"]).success();
}

#[cfg(unix)]
#[test]
fn test_workspace_prune_keeps_io_errors() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    let store = workspace_store(&main);
    let loop_path = env.env_root().join("loop");
    std::os::unix::fs::symlink("loop", &loop_path).unwrap();
    store
        .add("unreadable".as_ref(), &loop_path.join("workspace"))
        .unwrap();
    let before = operation(&main);
    let output = main.run_jj(["workspace", "prune"]).success();
    assert!(
        output
            .stderr
            .raw()
            .contains("Keeping workspace 'unreadable'")
    );
    assert!(
        store
            .get_workspace_path("unreadable".as_ref())
            .unwrap()
            .is_some()
    );
    assert_eq!(operation(&main), before);
}
