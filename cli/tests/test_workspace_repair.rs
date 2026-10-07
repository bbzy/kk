// Copyright 2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

use std::fs;

use crate::common::owner_metadata::{self, OwnerWorkspaceStore};
use test_case::test_case;

use crate::common::TestEnvironment;
use crate::common::TestWorkDir;

fn workspace_store(main: &TestWorkDir) -> OwnerWorkspaceStore {
    OwnerWorkspaceStore::new(main.root())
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

fn commit(work: &TestWorkDir, revision: &str) -> String {
    work.run_jj([
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "-r",
        revision,
        "-T",
        "commit_id",
    ])
    .success()
    .stdout
    .into_raw()
}

#[test_case(false; "nonempty_commit")]
#[test_case(true; "abandoned_empty_commit")]
fn test_workspace_repair_forgotten_main_preserves_work(empty: bool) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.write_file(".gitignore", "ignored\n");
    main.write_file("tracked", "original");
    main.write_file("excluded", "outside sparse checkout");
    main.run_jj(["commit", "-m", "base"]).success();
    main.run_jj([
        "sparse",
        "set",
        "--clear",
        "--add",
        "tracked",
        "--add",
        ".gitignore",
    ])
    .success();
    if !empty {
        main.write_file("tracked", "recorded edit");
    }
    main.run_jj(["workspace", "add", "../other"]).success();
    let original = commit(&main, "@");
    let other = env.work_dir("other");
    let store = workspace_store(&main);
    let namespace = store.namespace("default".as_ref()).unwrap();
    main.create_dir_all(format!(".kk/repo/submodules/{namespace}"));
    main.write_file(
        format!(".kk/repo/submodules/{namespace}/payload"),
        "child work",
    );
    main.create_dir_all(".kk/repo/store/git/lfs/objects");
    main.write_file(".kk/repo/store/git/lfs/objects/payload", "lfs work");
    main.run_jj(["workspace", "forget"]).success();
    // Operations performed after forgetting must survive registration repair.
    other.run_jj(["new", "-m", "later work"]).success();
    let later = commit(&other, "@");
    main.write_file("tracked", "unsnapshotted edit");
    main.write_file("untracked", "new file");
    main.write_file("ignored", "ignored file");
    let tree = owner_metadata::working_copy_tree_state(main.root());
    let other_checkout = owner_metadata::working_copy_record(other.root(), "checkout");
    let output = main.run_jj(["workspace", "repair"]).success();
    assert!(
        output
            .stderr
            .raw()
            .contains("Restored workspace registrations: default.")
    );
    assert_eq!(commit(&main, "@"), original);
    assert_eq!(commit(&other, "@"), later);
    assert_eq!(
        fs::read_to_string(main.root().join("tracked")).unwrap(),
        "unsnapshotted edit"
    );
    assert_eq!(
        fs::read_to_string(main.root().join("untracked")).unwrap(),
        "new file"
    );
    assert_eq!(
        fs::read_to_string(main.root().join("ignored")).unwrap(),
        "ignored file"
    );
    assert!(!main.root().join("excluded").exists());
    assert_eq!(owner_metadata::working_copy_tree_state(main.root()), tree);
    assert_eq!(
        owner_metadata::working_copy_record(other.root(), "checkout"),
        other_checkout
    );
    assert_eq!(store.namespace("default".as_ref()).unwrap(), namespace);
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
    let after = operation(&main);
    let checkout = owner_metadata::working_copy_record(main.root(), "checkout");
    assert!(
        main.run_jj(["workspace", "repair"])
            .success()
            .stderr
            .raw()
            .contains("Nothing changed.")
    );
    assert_eq!(operation(&main), after);
    assert_eq!(
        owner_metadata::working_copy_record(main.root(), "checkout"),
        checkout
    );
    // The first ordinary snapshot must still observe the unsaved edits.
    assert!(
        main.run_jj(["status"])
            .success()
            .stdout
            .raw()
            .contains("tracked")
    );
}

#[test]
fn test_workspace_repair_all_forgotten_and_default_scope() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../linked"]).success();
    let linked = env.work_dir("linked");
    let original = commit(&linked, "@");
    main.run_jj(["workspace", "forget", "default", "linked"])
        .success();
    linked.run_jj(["workspace", "repair"]).success();
    assert_eq!(commit(&linked, "@"), original);
    let names = linked
        .run_jj([
            "--ignore-working-copy",
            "workspace",
            "list",
            "-T",
            r#"name ++ "\n""#,
        ])
        .success();
    assert_eq!(names.stdout.raw(), "linked\n");
    main.create_dir_all("nested");
    env.work_dir("main/nested")
        .run_jj(["workspace", "repair"])
        .success();
    assert!(
        main.run_jj([
            "--ignore-working-copy",
            "workspace",
            "list",
            "-T",
            r#"name ++ "\n""#
        ])
        .success()
        .stdout
        .raw()
        .contains("default\n")
    );
}

#[test_case("foreign"; "foreign_repository")]
#[test_case("ordinary-file"; "ordinary_file")]
fn test_workspace_repair_paths_without_snapshot_or_operation(wrong_path: &str) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    env.run_jj_in(".", ["init", "foreign"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../linked"]).success();
    let linked = env.work_dir("linked");
    let store = workspace_store(&main);
    // The wrong path may point at another real workspace with the same name.
    fs::write(env.env_root().join("ordinary-file"), "keep me").unwrap();
    store
        .add("default".as_ref(), &env.env_root().join(wrong_path))
        .unwrap();
    store.forget_paths(&["linked".as_ref()]).unwrap();
    main.write_file("file", "do not snapshot");
    let before = operation(&main);
    let checkout = owner_metadata::working_copy_record(main.root(), "checkout");
    main.run_jj([
        "--ignore-working-copy",
        "workspace",
        "repair",
        ".",
        "../linked",
        "../linked",
    ])
    .success();
    assert_eq!(
        store
            .get_workspace_path("default".as_ref())
            .unwrap()
            .unwrap(),
        main.root()
    );
    assert_eq!(
        store
            .get_workspace_path("linked".as_ref())
            .unwrap()
            .unwrap(),
        linked.root()
    );
    assert_eq!(operation(&main), before);
    assert_eq!(
        owner_metadata::working_copy_record(main.root(), "checkout"),
        checkout
    );
}

#[test]
fn test_workspace_repair_known_locator_with_foreign_pointer_is_protected() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    env.run_jj_in(".", ["init", "foreign"]).success();
    let main = env.work_dir("main");
    let foreign = env.work_dir("foreign");
    // Model another copy of this workspace whose repository pointer is wrong.
    // Its stable locator still identifies live work in the selected owner.
    fs::copy(
        main.root().join(".kk/working_copy/owner"),
        foreign.root().join(".kk/working_copy/owner"),
    )
    .unwrap();
    let store = workspace_store(&main);
    store.add("default".as_ref(), foreign.root()).unwrap();
    let before = operation(&main);
    let paths = store.path_records();
    main.write_file("pending", "preserve these bytes");
    let output = main.run_jj(["workspace", "repair", "."]);
    assert_eq!(output.status.code(), Some(1), "{output}");
    assert!(output.stderr.raw().contains("already present"), "{output}");
    assert_eq!(operation(&main), before);
    assert_eq!(store.path_records(), paths);
    assert_eq!(
        fs::read_to_string(main.root().join("pending")).unwrap(),
        "preserve these bytes"
    );
}

#[test]
fn test_workspace_repair_path_to_foreign_legacy_workspace() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    let foreign = env.work_dir("foreign");
    fs::create_dir_all(foreign.root()).unwrap();
    pollster::block_on(jj_lib::workspace::Workspace::init_internal_git(
        &testutils::user_settings(),
        foreign.root(),
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
    ))
    .unwrap();
    let store = workspace_store(&main);
    store.add("default".as_ref(), foreign.root()).unwrap();
    let before = operation(&main);
    main.run_jj(["workspace", "repair", "."]).success();
    assert_eq!(operation(&main), before);
    assert_eq!(
        store
            .get_workspace_path("default".as_ref())
            .unwrap()
            .unwrap(),
        main.root()
    );
    assert!(!foreign.root().join(".kk/repo/metadata.db").exists());
}

#[cfg(unix)]
#[test]
fn test_workspace_repair_recorded_metadata_symlink_is_rejected() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    env.run_jj_in(".", ["init", "foreign"]).success();
    let main = env.work_dir("main");
    let recorded = env.env_root().join("recorded");
    fs::create_dir(&recorded).unwrap();
    std::os::unix::fs::symlink(
        env.work_dir("foreign").root().join(".kk"),
        recorded.join(".kk"),
    )
    .unwrap();
    let store = workspace_store(&main);
    store.add("default".as_ref(), &recorded).unwrap();
    let before = operation(&main);
    let paths = store.path_records();
    let output = main.run_jj(["workspace", "repair", "."]);
    assert_eq!(output.status.code(), Some(1), "{output}");
    assert!(output.stderr.raw().contains("not a directory"), "{output}");
    assert_eq!(operation(&main), before);
    assert_eq!(store.path_records(), paths);
}

#[test_case(false; "wrong_pointer")]
#[test_case(true; "missing_pointer")]
fn test_workspace_repair_moved_directory_and_broken_pointer(missing: bool) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../linked"]).success();
    let original = commit(&env.work_dir("linked"), "@");
    main.run_jj(["workspace", "forget", "linked"]).success();
    let moved = env.work_dir("moved");
    fs::rename(env.env_root().join("linked"), moved.root()).unwrap();
    let pointer = moved.root().join(".kk/repo");
    if missing {
        fs::remove_file(&pointer).unwrap();
    } else {
        fs::write(&pointer, "../../wrong/.kk/repo").unwrap();
    }
    moved.write_file("unsaved", "keep me");
    let output = moved.run_jj(["workspace", "repair"]);
    assert_eq!(output.status.code(), Some(1), "{output}");
    assert!(output.stderr.raw().contains("-R <available-workspace>"));
    moved
        .run_jj(["-R", "../main", "workspace", "repair", "."])
        .success();
    assert_eq!(commit(&moved, "@"), original);
    assert_eq!(fs::read_to_string(pointer).unwrap(), "../../main/.kk/repo");
    assert_eq!(
        workspace_store(&main)
            .get_workspace_path("linked".as_ref())
            .unwrap()
            .unwrap(),
        moved.root()
    );
    assert_eq!(
        fs::read_to_string(moved.root().join("unsaved")).unwrap(),
        "keep me"
    );
}

#[test]
fn test_workspace_repair_moved_main_and_pointer_to_wrong_live_repo() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../linked"]).success();
    let linked = env.work_dir("linked");
    let original = commit(&linked, "@");
    fs::rename(main.root(), env.env_root().join("moved-main")).unwrap();
    // The old location now contains an unrelated, loadable repository.
    env.run_jj_in(".", ["init", "main"]).success();
    let foreign_op = operation(&main);
    let moved = env.work_dir("moved-main");
    let before = operation(&moved);
    moved
        .run_jj(["workspace", "repair", ".", "../linked"])
        .success();
    assert_eq!(operation(&moved), before);
    assert_eq!(operation(&main), foreign_op);
    assert_eq!(commit(&linked, "@"), original);
    assert_eq!(
        fs::read_to_string(linked.root().join(".kk/repo")).unwrap(),
        "../../moved-main/.kk/repo"
    );
}

#[test_case(false; "active_stale")]
#[test_case(true; "forgotten_stale")]
fn test_workspace_repair_stale_workspace(forgotten: bool) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.write_file("tracked", "original");
    main.run_jj(["commit", "-m", "base"]).success();
    main.run_jj(["workspace", "add", "../linked"]).success();
    let linked = env.work_dir("linked");
    let original = commit(&linked, "@");
    main.run_jj(["edit", "linked@"]).success();
    main.write_file("tracked", "rewritten elsewhere");
    main.run_jj(["status"]).success();
    let newer = commit(&main, "linked@");
    main.run_jj(["new"]).success();
    if forgotten {
        main.run_jj(["workspace", "forget", "linked"]).success();
    }
    linked.write_file("tracked", "local edits");
    let checkout = owner_metadata::working_copy_record(linked.root(), "checkout");
    let before = operation(&main);
    workspace_store(&main)
        .forget_paths(&["linked".as_ref()])
        .unwrap();
    linked.run_jj(["workspace", "repair"]).success();
    assert_eq!(
        fs::read_to_string(linked.root().join("tracked")).unwrap(),
        "local edits"
    );
    if forgotten {
        assert_eq!(commit(&linked, "@"), original);
        linked.run_jj(["status"]).success();
    } else {
        assert_eq!(commit(&linked, "@"), newer);
        assert_eq!(operation(&main), before);
        assert_eq!(
            owner_metadata::working_copy_record(linked.root(), "checkout"),
            checkout
        );
        let output = linked.run_jj(["--config", "snapshot.auto-update-stale=false", "status"]);
        assert_eq!(output.status.code(), Some(1), "{output}");
    }
}

#[test]
fn test_workspace_repair_preflight_rejects_foreign_target() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    env.run_jj_in(".", ["init", "foreign"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../aaa"]).success();
    main.run_jj(["workspace", "forget", "aaa"]).success();
    fs::write(env.env_root().join("aaa/.kk/repo"), "wrong").unwrap();
    let before = operation(&main);
    let index = workspace_store(&main).path_records();
    let output = main.run_jj(["workspace", "repair", "../aaa", "../foreign"]);
    assert_eq!(output.status.code(), Some(1), "{output}");
    assert_eq!(operation(&main), before);
    assert_eq!(workspace_store(&main).path_records(), index);
    assert_eq!(
        fs::read_to_string(env.env_root().join("aaa/.kk/repo")).unwrap(),
        "wrong"
    );
}

#[test]
fn test_workspace_repair_name_reused_by_live_workspace() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../old", "--name", "linked"])
        .success();
    main.run_jj(["workspace", "forget", "linked"]).success();
    main.run_jj(["workspace", "add", "../new", "--name", "linked"])
        .success();
    let before = operation(&main);
    let output = env.work_dir("old").run_jj(["workspace", "repair"]);
    assert_eq!(output.status.code(), Some(1), "{output}");
    assert!(output.stderr.raw().contains("already present"));
    assert_eq!(operation(&main), before);
    assert_eq!(
        workspace_store(&main)
            .get_workspace_path("linked".as_ref())
            .unwrap()
            .unwrap(),
        env.work_dir("new").root()
    );
    // Explicitly selecting both copies must also fail before any update.
    let output = main.run_jj(["workspace", "repair", "../new", "../old"]);
    assert_eq!(output.status.code(), Some(1), "{output}");
    assert_eq!(operation(&main), before);
}

#[test]
fn test_workspace_repair_missing_operation_and_invalid_metadata() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../linked"]).success();
    let linked = env.work_dir("linked");
    let local_op = operation(&linked);
    main.run_jj(["workspace", "forget", "linked"]).success();
    let before = operation(&main);
    owner_metadata::remove_operation(main.root(), &local_op);
    let output = linked.run_jj(["workspace", "repair"]);
    assert_eq!(output.status.code(), Some(1), "{output}");
    assert_eq!(operation(&main), before);
    owner_metadata::set_working_copy_record(linked.root(), "checkout", b"invalid".to_vec());
    let output = main.run_jj(["workspace", "repair", "../linked"]);
    assert_eq!(output.status.code(), Some(1), "{output}");
    assert_eq!(operation(&main), before);
}

#[test]
fn test_workspace_repair_undo_and_global_options() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../linked"]).success();
    main.run_jj(["workspace", "forget", "linked"]).success();
    let linked = env.work_dir("linked");
    let before = operation(&main);
    for args in [
        vec!["--at-operation", "@"],
        vec!["--no-integrate-operation"],
    ] {
        let output = main.run_jj(args.into_iter().chain(["workspace", "repair", "../linked"]));
        assert_eq!(output.status.code(), Some(1), "{output}");
        assert_eq!(operation(&main), before);
    }
    let store = workspace_store(&main);
    store.forget_paths(&["linked".as_ref()]).unwrap();
    main.run_jj(["workspace", "repair", "../linked"]).success();
    main.run_jj(["undo"]).success();
    assert_eq!(
        store
            .get_workspace_path("linked".as_ref())
            .unwrap()
            .unwrap(),
        linked.root()
    );
    let output = main.run_jj(["--ignore-working-copy", "log", "-r", "linked@"]);
    assert_eq!(output.status.code(), Some(1), "{output}");
    linked.run_jj(["workspace", "repair"]).success();
}

#[test]
fn test_workspace_repair_holds_exclusive_maintenance_lock() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(main.root().join(".kk/repo/maintenance.lock"))
        .unwrap();
    lock.lock_shared().unwrap();
    let output = main.run_jj(["workspace", "repair"]);
    assert_eq!(output.status.code(), Some(1), "{output}");
    assert!(
        output
            .stderr
            .raw()
            .contains("Cannot lock repository for maintenance")
    );
    lock.unlock().unwrap();
    main.run_jj(["workspace", "repair"]).success();
}

#[test]
fn test_workspace_repair_all_from_linked_discovers_main() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../linked"]).success();
    main.run_jj(["workspace", "add", "../forgotten"]).success();
    main.run_jj(["workspace", "forget", "forgotten"]).success();
    let linked = env.work_dir("linked");
    let forgotten = env.work_dir("forgotten");
    let store = workspace_store(&main);
    store.forget_paths(&["default".as_ref()]).unwrap();
    fs::write(forgotten.root().join(".kk/repo"), "broken").unwrap();
    main.write_file("unsaved", "main edit");
    linked.write_file("unsaved", "linked edit");
    let main_commit = commit(&main, "@");
    let linked_commit = commit(&linked, "@");
    let tree = owner_metadata::working_copy_tree_state(main.root());

    linked.run_jj(["workspace", "repair", "--all"]).success();
    assert_eq!(
        store
            .get_workspace_path("default".as_ref())
            .unwrap()
            .unwrap(),
        main.root()
    );
    assert_eq!(commit(&main, "@"), main_commit);
    assert_eq!(commit(&linked, "@"), linked_commit);
    assert_eq!(owner_metadata::working_copy_tree_state(main.root()), tree);
    assert_eq!(
        fs::read_to_string(main.root().join("unsaved")).unwrap(),
        "main edit"
    );
    assert_eq!(
        fs::read_to_string(linked.root().join("unsaved")).unwrap(),
        "linked edit"
    );
    forgotten
        .run_jj(["--ignore-working-copy", "log", "-r", "@"])
        .success();
    let after = operation(&linked);
    assert!(
        linked
            .run_jj(["workspace", "repair", "--all"])
            .success()
            .stderr
            .raw()
            .contains("Nothing changed.")
    );
    assert_eq!(operation(&linked), after);
}

#[test_case(false; "unknown_path")]
#[test_case(true; "missing_directory")]
fn test_workspace_repair_all_preflight(missing_directory: bool) {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../linked"]).success();
    let store = workspace_store(&main);
    store.forget_paths(&["default".as_ref()]).unwrap();
    if missing_directory {
        fs::remove_dir_all(env.work_dir("linked").root()).unwrap();
    } else {
        store.forget_paths(&["linked".as_ref()]).unwrap();
    }

    let before = operation(&main);
    let index = workspace_store(&main).path_records();
    let output = main.run_jj(["workspace", "repair", "--all"]);
    assert_eq!(output.status.code(), Some(1), "{output}");
    assert!(output.stderr.raw().contains("linked"), "{output}");
    assert_eq!(operation(&main), before);
    assert_eq!(workspace_store(&main).path_records(), index);
    let output = main.run_jj(["workspace", "repair", "--all", "."]);
    assert_eq!(output.status.code(), Some(2), "{output}");
}

#[cfg(unix)]
#[test]
fn test_workspace_repair_all_symlinked_main_and_duplicate_paths() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../linked"]).success();
    let linked = env.work_dir("linked");
    fs::rename(main.root(), env.env_root().join("moved")).unwrap();
    std::os::unix::fs::symlink("moved", main.root()).unwrap();
    let moved = env.work_dir("moved");
    let store = workspace_store(&moved);
    store.forget_paths(&["default".as_ref()]).unwrap();
    std::os::unix::fs::symlink("linked", env.env_root().join("alias")).unwrap();
    store
        .add("linked".as_ref(), &env.env_root().join("alias"))
        .unwrap();

    linked.run_jj(["workspace", "repair", "--all"]).success();
    assert_eq!(
        store
            .get_workspace_path("default".as_ref())
            .unwrap()
            .unwrap(),
        moved.root()
    );
    assert_eq!(
        store
            .get_workspace_path("linked".as_ref())
            .unwrap()
            .unwrap(),
        linked.root()
    );
    assert_eq!(
        fs::read_to_string(linked.root().join(".kk/repo")).unwrap(),
        "../../main/.kk/repo"
    );
    linked.run_jj(["shallow", "--dry-run"]).success();
}
