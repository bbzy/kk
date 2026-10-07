// Copyright 2022 The Jujutsu Authors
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

use indoc::indoc;
use jj_lib::object_id::ObjectId as _;
use pollster::FutureExt as _;
use test_case::test_case;
use testutils::TestResult;

use crate::common::CommandOutput;
use crate::common::TestEnvironment;
use crate::common::TestWorkDir;

#[test]
fn test_workspaces_add_uses_internal_git_storage() {
    let test_env = TestEnvironment::default();
    test_env.add_config("git.colocate = true");
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();

    assert!(!main_dir.root().join(".git").exists());
    assert!(!test_env.work_dir("secondary").root().join(".git").exists());
    assert!(gix::open(main_dir.git_dir()).unwrap().is_bare());

    for flag in ["--colocate", "--no-colocate"] {
        let output = main_dir.run_jj(["workspace", "add", flag, "../rejected"]);
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stderr.raw().contains("unexpected argument"));
        assert!(!test_env.work_dir("rejected").root().exists());
    }
}

#[test]
fn test_workspaces_invalid_name() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let main_dir = test_env.work_dir("repo");

    // refuse to create, directory not created
    let output = main_dir.run_jj(["workspace", "add", "--name", "", "../secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: New workspace name cannot be empty
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("secondary").exists());

    // refuse to rename
    let output = main_dir.run_jj(["workspace", "rename", ""]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: New workspace name cannot be empty
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_workspaces_invalid_revision() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    test_env.add_config(r"revsets.workspace-add = 'non-existent'");
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["workspace", "add", "../secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Revision `non-existent` doesn't exist
    Hint: Use `--revision` to specify parent revisions.
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("secondary").exists());
}

/// Test adding a second and a third workspace
#[test]
fn test_workspaces_add_second_and_third_workspace() {
    let test_env = TestEnvironment::default();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");
    let output = test_env.run_jj_in(".", ["init", main_dir.root().to_str().unwrap()]);
    insta::assert_snapshot!(output, @r#"
    ------- stderr -------
    Initialized repo in "$TEST_ENV/main"
    [EOF]
    "#);

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    [EOF]
    ");

    let output = main_dir.run_jj([
        "workspace",
        "add",
        "--name",
        "second",
        secondary_dir.root().to_str().unwrap(),
    ]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: rzvqmyuk 42960ba4 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Can see the working-copy commit in each workspace in the log output. The "@"
    // node in the graph indicates the current workspace's working-copy commit.
    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @  504e3d8c1bcd default@
    ○  7b22a8cbe888 "initial"
    │ ○  42960ba4ec00 second@
    ├─╯
    ◆  000000000000
    [EOF]
    "#);
    insta::assert_snapshot!(get_log_output(&secondary_dir), @r#"
    @  42960ba4ec00 second@
    │ ○  504e3d8c1bcd default@
    │ ○  7b22a8cbe888 "initial"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);

    // Both workspaces show up when we list them
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    second: ../secondary rzvqmyuk 42960ba4 (empty) (no description set)
    [EOF]
    ");

    // Check that a workspace can be created in an existing empty directory
    main_dir.create_dir("../third");
    let output = main_dir.run_jj(["workspace", "add", "--name", "third", "../third"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/third"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: nuwvvtmy a5c05b8e (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Duplicate names are not allowed, directory not created
    let output = main_dir.run_jj(["workspace", "add", "--name", "third", "../tertiary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Error: Workspace named 'third' already exists
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("tertiary").exists());
}

#[test]
fn test_workspaces_add_with_message() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    let output = main_dir.run_jj([
        "workspace",
        "add",
        "--name",
        "second",
        "-m",
        "add second workspace",
        "../secondary",
    ]);

    // Check that the newly created workspace has a description for the commit
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: pmmvwywv 5a4eac98 (empty) add second workspace
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    main_dir
        .run_jj([
            "workspace",
            "add",
            "--name",
            "third",
            "-m",
            "first message",
            "-m",
            "second message",
            "../tertiary",
        ])
        .success();

    // Check that multiple messages work as expected like with the "new" command
    let output = main_dir.run_jj(["log", "-r", "third@", "-Tdescription", "--no-graph"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    first message

    second message
    [EOF]
    ");

    // Test that adding workspace with no message has no trailers
    test_env.add_config(
        r#"[templates]
        commit_trailers = '"Signed-off-by: " ++ committer.email()'
        "#,
    );

    let output = main_dir.run_jj(["workspace", "add", "--name", "fourth", "../quaternary"]);

    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/quaternary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: nppvrztz b9e9705d (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);
}

/// Test how sparse patterns are inherited
#[test]
fn test_workspaces_sparse_patterns() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "ws1"]).success();
    let ws1_dir = test_env.work_dir("ws1");
    let ws2_dir = test_env.work_dir("ws2");
    let ws3_dir = test_env.work_dir("ws3");
    let ws4_dir = test_env.work_dir("ws4");
    let ws5_dir = test_env.work_dir("ws5");
    let ws6_dir = test_env.work_dir("ws6");

    ws1_dir
        .run_jj(["sparse", "set", "--clear", "--add=foo"])
        .success();
    ws1_dir.run_jj(["workspace", "add", "../ws2"]).success();
    let output = ws2_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    foo
    [EOF]
    ");
    ws2_dir.run_jj(["sparse", "set", "--add=bar"]).success();
    ws2_dir.run_jj(["workspace", "add", "../ws3"]).success();
    let output = ws3_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    bar
    foo
    [EOF]
    ");
    // --sparse-patterns behavior
    ws3_dir
        .run_jj(["workspace", "add", "--sparse-patterns=copy", "../ws4"])
        .success();
    let output = ws4_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    bar
    foo
    [EOF]
    ");
    ws3_dir
        .run_jj(["workspace", "add", "--sparse-patterns=full", "../ws5"])
        .success();
    let output = ws5_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"
    .
    [EOF]
    ");
    ws3_dir
        .run_jj(["workspace", "add", "--sparse-patterns=empty", "../ws6"])
        .success();
    let output = ws6_dir.run_jj(["sparse", "list"]);
    insta::assert_snapshot!(output, @"");
}

/// Test adding a second workspace while the current workspace is editing a
/// merge
#[test]
fn test_workspaces_add_second_workspace_on_merge() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.run_jj(["describe", "-m=left"]).success();
    main_dir.run_jj(["new", "@-", "-m=right"]).success();
    main_dir.run_jj(["new", "@-+", "-m=merge"]).success();

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"
    default (current): . zsuskuln 46ed31b6 (empty) merge
    [EOF]
    ");

    main_dir
        .run_jj([
            "workspace",
            "add",
            "--name",
            "second",
            "-r",
            "@-",
            "../secondary",
        ])
        .success();

    // The new workspace's working-copy commit shares all parents with the old one.
    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @    46ed31b61ce9 default@ "merge"
    ├─╮
    │ │ ○  d23b2d4ff55c second@
    ╭─┬─╯
    │ ○  3c52528f5893 "left"
    ○ │  a3155ab1bf5a "right"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);
}

/// Test adding a workspace when the current working-copy commit has multiple
/// closest immutable ancestors
#[test]
fn test_workspaces_add_second_workspace_on_multiple_immutable_heads() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    test_env.add_config(r#"revset-aliases."immutable_heads()" = "bookmarks()""#);
    let main_dir = test_env.work_dir("main");

    main_dir.run_jj(["describe", "-m=left"]).success();
    main_dir
        .run_jj(["bookmark", "create", "-r@", "left"])
        .success();
    main_dir.run_jj(["new", "root()", "-m=right"]).success();
    main_dir
        .run_jj(["bookmark", "create", "-r@", "right"])
        .success();
    main_dir
        .run_jj(["new", "left", "right", "-m=merge"])
        .success();
    main_dir.run_jj(["new", "-m=child"]).success();

    let output = main_dir.run_jj(["workspace", "add", "--name", "second", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: nuwvvtmy b654f607 (empty) (no description set)
    Parent commit (@-)      : zsuskuln 06135f2a right | (empty) right
    Parent commit (@-)      : qpvuntsm 3c52528f left | (empty) left
    [EOF]
    "#);

    // The new workspace's working-copy commit is a merge of both immutable heads
    // and doesn't include the mutable "merge" and "child" commits.
    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @  fb9c48c68744 default@ "child"
    ○    ab041354c6f4 "merge"
    ├─╮
    │ │ ○  b654f6077538 second@
    ╭─┬─╯
    ◆ │  3c52528f5893 left "left"
    │ ◆  06135f2a91ad right "right"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);
}

/// Test adding a workspace when the parent of the current working-copy commit
/// is already immutable
#[test]
fn test_workspaces_add_second_workspace_parent_immutable() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    test_env.add_config(r#"revset-aliases."immutable_heads()" = "bookmarks()""#);
    let main_dir = test_env.work_dir("main");

    main_dir.run_jj(["commit", "-m=initial"]).success();
    main_dir
        .run_jj(["bookmark", "create", "-r@-", "main"])
        .success();

    // No message about `revsets.workspace-add` since the result is the same as
    // with `-r @-`
    let output = main_dir.run_jj(["workspace", "add", "--name", "second", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/secondary"
    Working copy  (@) now at: rzvqmyuk 5613445d (empty) (no description set)
    Parent commit (@-)      : qpvuntsm 36a55b44 main | (empty) initial
    [EOF]
    "#);
}

/// Test that --ignore-working-copy is respected
#[test]
fn test_workspaces_add_ignore_working_copy() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["workspace", "add", "--ignore-working-copy", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --ignore-working-copy.
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("secondary").exists());
}

/// Test that --no-integrate-operation is respected
#[test]
fn test_workspaces_add_no_integrate_operation() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj([
        "workspace",
        "add",
        "--no-integrate-operation",
        "../secondary",
    ]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --no-integrate-operation.
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("secondary").exists());
}

/// Test that --at-op is respected
#[test]
fn test_workspaces_add_at_operation() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file1", "");
    let output = main_dir.run_jj(["commit", "-m1"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Working copy  (@) now at: rlvkpnrz 59e07459 (empty) (no description set)
    Parent commit (@-)      : qpvuntsm 9e4b0b91 1
    [EOF]
    ");

    main_dir.write_file("file2", "");
    let output = main_dir.run_jj(["commit", "-m2"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Working copy  (@) now at: kkmpptxz 6e9610ac (empty) (no description set)
    Parent commit (@-)      : rlvkpnrz 8b7259b9 2
    [EOF]
    ");

    // --at-op should disable snapshot in the main workspace, but the newly
    // created workspace should still be writable.
    main_dir.write_file("file3", "");
    let output = main_dir.run_jj(["workspace", "add", "--at-op=@-", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: rzvqmyuk 42960ba4 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);
    let secondary_dir = test_env.work_dir("secondary");

    // New snapshot can be taken in the secondary workspace.
    secondary_dir.write_file("file4", "");
    let output = secondary_dir.run_jj(["status"]);
    insta::assert_snapshot!(output, @"
    Working copy changes:
    A file4
    Working copy  (@) : rzvqmyuk 8c04862f (no description set)
    Parent commit (@-): zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    ------- stderr -------
    Concurrent modification detected, resolving automatically.
    [EOF]
    ");

    let output = secondary_dir.run_jj(["op", "log", "-Tdescription"]);
    insta::assert_snapshot!(output, @"
    @  snapshot working copy
    ○    reconcile divergent operations
    ├─╮
    ○ │  commit 9152e822279787a168ddf4cede6440a21faa00d7
    │ ○  create initial working-copy commit in workspace secondary
    │ ○  add workspace 'secondary'
    ├─╯
    ○  snapshot working copy
    ○  commit 093c3c9624b6cfe22b310586f5638792aa80e6d7
    ○  snapshot working copy
    ○  add workspace 'default'
    ○
    [EOF]
    ");
}

/// Test adding a workspace, but at a specific revision using '-r'
#[test]
fn test_workspaces_add_workspace_at_revision() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file-1", "contents");
    main_dir.run_jj(["commit", "-m", "first"]).success();

    main_dir.write_file("file-2", "contents");
    main_dir.run_jj(["commit", "-m", "second"]).success();

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"
    default (current): . kkmpptxz 5ac9178d (empty) (no description set)
    [EOF]
    ");

    let output = main_dir.run_jj([
        "workspace",
        "add",
        "--name",
        "second",
        "../secondary",
        "-r",
        "@--",
    ]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/secondary"
    Working copy  (@) now at: zxsnswpr ea5860fb (empty) (no description set)
    Parent commit (@-)      : qpvuntsm 27473635 first
    Added 1 files, modified 0 files, removed 0 files
    [EOF]
    "#);

    // Can see the working-copy commit in each workspace in the log output. The "@"
    // node in the graph indicates the current workspace's working-copy commit.
    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @  5ac9178da8b2 default@
    ○  a47d8a593529 "second"
    │ ○  ea5860fbd622 second@
    ├─╯
    ○  27473635a942 "first"
    ◆  000000000000
    [EOF]
    "#);
    insta::assert_snapshot!(get_log_output(&secondary_dir), @r#"
    @  ea5860fbd622 second@
    │ ○  5ac9178da8b2 default@
    │ ○  a47d8a593529 "second"
    ├─╯
    ○  27473635a942 "first"
    ◆  000000000000
    [EOF]
    "#);
}

/// Test that an invalid '-r' doesn't leave a half-created workspace behind
#[test]
fn test_workspaces_add_workspace_at_invalid_revision() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["workspace", "add", "../secondary", "-r", "nonexistent"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Revision `nonexistent` doesn't exist
    [EOF]
    [exit status: 1]
    ");
    assert!(!test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"
    default (current): . qpvuntsm e8849ae1 (empty) (no description set)
    [EOF]
    ");
}

/// Test multiple `-r` flags to `workspace add` to create a workspace
/// working-copy commit with multiple parents.
#[test]
fn test_workspaces_add_workspace_multiple_revisions() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file-1", "contents");
    main_dir.run_jj(["commit", "-m", "first"]).success();
    main_dir.run_jj(["new", "-r", "root()"]).success();

    main_dir.write_file("file-2", "contents");
    main_dir.run_jj(["commit", "-m", "second"]).success();
    main_dir.run_jj(["new", "-r", "root()"]).success();

    main_dir.write_file("file-3", "contents");
    main_dir.run_jj(["commit", "-m", "third"]).success();
    main_dir.run_jj(["new", "-r", "root()"]).success();

    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @  8d23abddc924
    │ ○  eba7f49e2358 "third"
    ├─╯
    │ ○  62444a45efcf "second"
    ├─╯
    │ ○  27473635a942 "first"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);

    let output = main_dir.run_jj([
        "workspace",
        "add",
        "--name=merge",
        "../merged",
        "-r=subject(third)",
        "-r=subject(second)",
        "-r=subject(first)",
    ]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/merged"
    Working copy  (@) now at: wmwvqwsz 2d7c9a2d (empty) (no description set)
    Parent commit (@-)      : mzvwutvl eba7f49e third
    Parent commit (@-)      : kkmpptxz 62444a45 second
    Parent commit (@-)      : qpvuntsm 27473635 first
    Added 3 files, modified 0 files, removed 0 files
    [EOF]
    "#);

    insta::assert_snapshot!(get_log_output(&main_dir), @r#"
    @  8d23abddc924 default@
    │ ○      2d7c9a2d41dc merge@
    │ ├─┬─╮
    │ │ │ ○  27473635a942 "first"
    ├─│─│─╯
    │ │ ○  62444a45efcf "second"
    ├─│─╯
    │ ○  eba7f49e2358 "third"
    ├─╯
    ◆  000000000000
    [EOF]
    "#);
}

#[test]
fn test_workspaces_add_workspace_from_subdir() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    let subdir_dir = main_dir.create_dir("subdir");
    subdir_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 0ba0ff35 (empty) (no description set)
    [EOF]
    ");

    // Create workspace while in sub-directory of current workspace
    let output = subdir_dir.run_jj(["workspace", "add", "../../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: rzvqmyuk 42960ba4 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Both workspaces show up when we list them
    let output = secondary_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: ../main rlvkpnrz 0ba0ff35 (empty) (no description set)
    secondary (current): . rzvqmyuk 42960ba4 (empty) (no description set)
    [EOF]
    ");
}

#[test]
fn test_workspaces_add_workspace_in_current_workspace() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    // Try to create workspace using name instead of path
    let output = main_dir.run_jj(["workspace", "add", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/main/secondary"
    Warning: Workspace created inside current directory. If this was unintentional, delete the "secondary" directory and run `kk workspace forget secondary` to remove it.
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: pmmvwywv 337ba39f (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Workspace created despite warning
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    secondary: secondary pmmvwywv 337ba39f (empty) (no description set)
    [EOF]
    ");

    // Use explicit path instead (no warning)
    let output = main_dir.run_jj(["workspace", "add", "./third"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/main/third"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: zxsnswpr b9671a25 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Both workspaces created
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    secondary: secondary pmmvwywv 337ba39f (empty) (no description set)
    third: third zxsnswpr b9671a25 (empty) (no description set)
    [EOF]
    ");

    let output = main_dir.run_jj(["file", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    file
    [EOF]
    ");
}

#[test]
fn test_workspace_add_override_path_in_store() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    let output = main_dir.run_jj(["workspace", "add", "--name", "second", "../secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/secondary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: pmmvwywv 337ba39f (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Both workspaces show up when we list them
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    second: ../secondary pmmvwywv 337ba39f (empty) (no description set)
    [EOF]
    ");

    // Undoing workspace addition
    let output = main_dir.run_jj(["operation", "restore", "@--"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Restored to operation: 0328fbe77cd5 (2001-02-03 08:05:08) commit 006bd1130b84e90ab082adeabd7409270d5a86da
    [EOF]
    ");

    // Only default workspace show up when we list them
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    [EOF]
    ");

    // Re-creating the same workspace with different path
    let output = main_dir.run_jj(["workspace", "add", "--name", "second", "../tertiary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Created workspace in "$TEST_ENV/tertiary"
    Created working copy on top of `revsets.workspace-add` instead of the current working copy's parents.
    Hint: Use `-r @-` to create it on top of the current working copy's parents instead.
    Working copy  (@) now at: spxsnpux 82612b50 (empty) (no description set)
    Parent commit (@-)      : zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    "#);

    // Both workspaces show up when we list them
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz 504e3d8c (empty) (no description set)
    second: ../tertiary spxsnpux 82612b50 (empty) (no description set)
    [EOF]
    ");

    // The 'second' workspace points to the new path
    let output = main_dir.run_jj(["workspace", "root", "--name", "second"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/tertiary
    [EOF]
    ");
}

/// Test making changes to the working copy in a workspace as it gets rewritten
/// from another workspace
#[test]
fn test_workspaces_conflicting_edits() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "contents\n");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  393250c59e39 default@
    │ ○  547036666102 secondary@
    ├─╯
    ○  9a462e35578a
    ◆  000000000000
    [EOF]
    ");

    // Make changes in both working copies
    main_dir.write_file("file", "changed in main\n");
    secondary_dir.write_file("file", "changed in second\n");
    // Squash the changes from the main workspace into the initial commit (before
    // running any command in the secondary workspace
    let output = main_dir.run_jj(["squash"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Rebased 1 descendant commits.
    Working copy  (@) now at: mzvwutvl 3a9b690d (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    [EOF]
    ");

    // The secondary workspace's working-copy commit was updated
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  3a9b690d6e67 default@
    │ ○  90f3d42e0bff secondary@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
    let output = secondary_dir.run_jj(["st"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: The working copy is stale (not updated since operation 3f61791eceb8).
    Hint: Run `kk workspace update-stale` to update it.
    See https://docs.jj-vcs.dev/latest/working-copy/#stale-working-copy for more information.
    [EOF]
    [exit status: 1]
    ");
    // Same error on second run, and from another command
    let output = secondary_dir.run_jj(["log"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: The working copy is stale (not updated since operation 3f61791eceb8).
    Hint: Run `kk workspace update-stale` to update it.
    See https://docs.jj-vcs.dev/latest/working-copy/#stale-working-copy for more information.
    [EOF]
    [exit status: 1]
    ");
    // It was detected that the working copy is now stale.
    // Since there was an uncommitted change in the working copy, it should
    // have been committed first (causing divergence)
    let output = secondary_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Concurrent modification detected, resolving automatically.
    Rebased 1 descendant commits onto commits rewritten by other operation.
    Working copy  (@) now at: pmmvwywv/2 90f3d42e (divergent) (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    Added 0 files, modified 1 files, removed 0 files
    Updated working copy to fresh commit 90f3d42e0bff
    [EOF]
    ");
    insta::assert_snapshot!(get_log_output(&secondary_dir),
    @"
    @  90f3d42e0bff secondary@ (divergent)
    │ ×  12e32e346591 (divergent)
    ├─╯
    │ ○  3a9b690d6e67 default@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
    // The stale working copy should have been resolved by the previous command
    insta::assert_snapshot!(get_log_output(&secondary_dir), @"
    @  90f3d42e0bff secondary@ (divergent)
    │ ×  12e32e346591 (divergent)
    ├─╯
    │ ○  3a9b690d6e67 default@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
}

/// Test a clean working copy that gets rewritten from another workspace
#[test]
fn test_workspaces_updated_by_other() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "contents\n");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  393250c59e39 default@
    │ ○  547036666102 secondary@
    ├─╯
    ○  9a462e35578a
    ◆  000000000000
    [EOF]
    ");

    // Rewrite the check-out commit in one workspace.
    main_dir.write_file("file", "changed in main\n");
    let output = main_dir.run_jj(["squash"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Rebased 1 descendant commits.
    Working copy  (@) now at: mzvwutvl 3a9b690d (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    [EOF]
    ");

    // The secondary workspace's working-copy commit was updated.
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  3a9b690d6e67 default@
    │ ○  90f3d42e0bff secondary@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
    let output = secondary_dir.run_jj(["st"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: The working copy is stale (not updated since operation 3f61791eceb8).
    Hint: Run `kk workspace update-stale` to update it.
    See https://docs.jj-vcs.dev/latest/working-copy/#stale-working-copy for more information.
    [EOF]
    [exit status: 1]
    ");
    // It was detected that the working copy is now stale, but clean. So no
    // divergent commit should be created.
    let output = secondary_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Working copy  (@) now at: pmmvwywv 90f3d42e (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    Added 0 files, modified 1 files, removed 0 files
    Updated working copy to fresh commit 90f3d42e0bff
    [EOF]
    ");
    insta::assert_snapshot!(get_log_output(&secondary_dir),
    @"
    @  90f3d42e0bff secondary@
    │ ○  3a9b690d6e67 default@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
}

/// Test a clean working copy that gets rewritten from another workspace
#[test]
fn test_workspaces_updated_by_other_automatic() {
    let test_env = TestEnvironment::default();
    test_env.add_config("snapshot.auto-update-stale = true\n");

    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "contents\n");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  393250c59e39 default@
    │ ○  547036666102 secondary@
    ├─╯
    ○  9a462e35578a
    ◆  000000000000
    [EOF]
    ");

    // Rewrite the check-out commit in one workspace.
    main_dir.write_file("file", "changed in main\n");
    let output = main_dir.run_jj(["squash"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Rebased 1 descendant commits.
    Working copy  (@) now at: mzvwutvl 3a9b690d (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    [EOF]
    ");

    // The secondary workspace's working-copy commit was updated.
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  3a9b690d6e67 default@
    │ ○  90f3d42e0bff secondary@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");

    // The first working copy gets automatically updated.
    let output = secondary_dir.run_jj(["st"]);
    insta::assert_snapshot!(output, @"
    The working copy has no changes.
    Working copy  (@) : pmmvwywv 90f3d42e (empty) (no description set)
    Parent commit (@-): qpvuntsm b853f7c8 (no description set)
    [EOF]
    ------- stderr -------
    Working copy  (@) now at: pmmvwywv 90f3d42e (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    Added 0 files, modified 1 files, removed 0 files
    Updated working copy to fresh commit 90f3d42e0bff
    [EOF]
    ");

    insta::assert_snapshot!(get_log_output(&secondary_dir),
    @"
    @  90f3d42e0bff secondary@
    │ ○  3a9b690d6e67 default@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");
}

/// Test a dirty working copy that gets rewritten from another workspace
#[test]
fn test_workspaces_updated_by_other_with_changes_in_working_copy_automatic() {
    let test_env = TestEnvironment::default();
    test_env.add_config("snapshot.auto-update-stale = true\n");

    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "contents\n");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  393250c59e39 default@
    │ ○  547036666102 secondary@
    ├─╯
    ○  9a462e35578a
    ◆  000000000000
    [EOF]
    ");

    // Rewrite all commits from one workspace.
    main_dir.write_file("file", "changed in main\n");
    let output = main_dir.run_jj(["squash"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Rebased 1 descendant commits.
    Working copy  (@) now at: mzvwutvl 3a9b690d (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    [EOF]
    ");

    // The secondary workspace's working-copy commit was updated.
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  3a9b690d6e67 default@
    │ ○  90f3d42e0bff secondary@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    ");

    // The first working copy gets automatically updated.
    secondary_dir.write_file("file", "modified contents\n");
    let output = secondary_dir.run_jj(["describe", "-m", "modified"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Concurrent modification detected, resolving automatically.
    Rebased 1 descendant commits onto commits rewritten by other operation.
    Working copy  (@) now at: pmmvwywv/2 90f3d42e (divergent) (empty) (no description set)
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    Added 0 files, modified 1 files, removed 0 files
    Updated working copy to fresh commit 90f3d42e0bff
    Working copy  (@) now at: pmmvwywv/0 c38323e3 (divergent) (empty) modified
    Parent commit (@-)      : qpvuntsm b853f7c8 (no description set)
    [EOF]
    ");

    // The snapshotting of the modified contents happens on top of the old
    // operation. The `describe` operation itself happens on top the reconciled
    // operation.
    let output = main_dir.run_jj(["op", "log", "-Tdescription"]);
    insta::assert_snapshot!(output, @"
    @  describe commit 90f3d42e0bff073721e2640e32c18fb1c386d7ce
    ○    reconcile divergent operations
    ├─╮
    ○ │  squash commits into 9a462e35578a347e6a3951bf7a58ad7146959a8b
    ○ │  snapshot working copy
    │ ○  snapshot working copy
    ├─╯
    ○  create initial working-copy commit in workspace secondary
    ○  add workspace 'secondary'
    ○  new empty commit
    ○  snapshot working copy
    ○  add workspace 'default'
    ○
    [EOF]
    ");

    // We get divergence between the newly described commit and the commit created
    // by snapshotting (the reconciliation happened to point secondary@ to the child
    // of the squashed commit rather than the snapshot commit).
    insta::assert_snapshot!(get_log_output(&secondary_dir),
    @r#"
    @  c38323e3e6f3 secondary@ (divergent) "modified"
    │ ×  6fd02ca19f9e (divergent)
    ├─╯
    │ ○  3a9b690d6e67 default@
    ├─╯
    ○  b853f7c8b006
    ◆  000000000000
    [EOF]
    "#);
}

#[test_case(false; "manual")]
#[test_case(true; "automatic")]
fn test_workspaces_current_op_discarded_by_other(automatic: bool) {
    let test_env = TestEnvironment::default();
    if automatic {
        test_env.add_config("snapshot.auto-update-stale = true\n");
    }

    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("modified", "base\n");
    main_dir.write_file("deleted", "base\n");
    main_dir.write_file("sparse", "base\n");
    main_dir.run_jj(["new"]).success();
    main_dir.write_file("modified", "main\n");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();
    // Make unsnapshotted writes in the secondary working copy
    secondary_dir
        .run_jj([
            "sparse",
            "set",
            "--clear",
            "--add=modified",
            "--add=deleted",
            "--add=added",
        ])
        .success();
    secondary_dir.write_file("modified", "secondary\n");
    secondary_dir.remove_file("deleted");
    secondary_dir.write_file("added", "secondary\n");

    // Create an op by abandoning the parent commit. Importantly, that commit also
    // changes the target tree in the secondary workspace.
    main_dir.run_jj(["abandon", "@-"]).success();

    let output = main_dir.run_jj([
        "operation",
        "log",
        "--template",
        r#"id.short(10) ++ " " ++ description"#,
    ]);
    insta::allow_duplicates! {
        insta::assert_snapshot!(output, @"
        @  8f47131585 abandon commit de90575a14d8b9198dc0930f9de4a69f846ded36
        ○  694d89ca6c create initial working-copy commit in workspace secondary
        ○  fe4ef913a8 add workspace 'secondary'
        ○  a1ca7ee0f7 new empty commit
        ○  b484b4031f snapshot working copy
        ○  db1dd8df84 new empty commit
        ○  5bfcc2f640 snapshot working copy
        ○  f63ee16f95 add workspace 'default'
        ○  0000000000
        [EOF]
        ");
    }

    // Abandon ops, including the one the secondary workspace is currently on.
    main_dir.run_jj(["operation", "abandon", "..@-"]).success();
    main_dir.run_jj(["util", "gc"]).success();

    insta::allow_duplicates! {
        insta::assert_snapshot!(get_log_output(&main_dir), @"
        @  320bc89effc9 default@
        │ ○  891f00062e10 secondary@
        ├─╯
        ○  367415be5b44
        ◆  000000000000
        [EOF]
        ");
    }

    if automatic {
        // Run a no-op command to set the randomness seed for commit hashes.
        secondary_dir.run_jj(["help"]).success();

        let output = secondary_dir.run_jj(["st"]);
        insta::assert_snapshot!(output, @"
        Working copy changes:
        C {modified => added}
        D deleted
        M modified
        Working copy  (@) : kmkuslsw 121bc839 RECOVERY COMMIT FROM `kk workspace update-stale`
        Parent commit (@-): rzvqmyuk 891f0006 (empty) (no description set)
        [EOF]
        ------- stderr -------
        Failed to read working copy's current operation; attempting recovery. Error message from read attempt: Object 694d89ca6c2402d073b229277262969b44bdd0edbcc4c4483fc2fa8489a06d467f760a4d4c8e6666f3b83b3f9c7ca801e26eee9f0acfb6fbff176c18e83764d3 of type operation not found
        Created and checked out recovery commit f477f5120898
        [EOF]
        ");
    } else {
        let output = secondary_dir.run_jj(["st"]);
        insta::assert_snapshot!(output, @"
        ------- stderr -------
        Error: Could not read working copy's operation.
        Hint: Run `kk workspace update-stale` to recover.
        See https://docs.jj-vcs.dev/latest/working-copy/#stale-working-copy for more information.
        [EOF]
        [exit status: 1]
        ");

        let output = secondary_dir.run_jj(["workspace", "update-stale"]);
        insta::assert_snapshot!(output, @"
        ------- stderr -------
        Failed to read working copy's current operation; attempting recovery. Error message from read attempt: Object 694d89ca6c2402d073b229277262969b44bdd0edbcc4c4483fc2fa8489a06d467f760a4d4c8e6666f3b83b3f9c7ca801e26eee9f0acfb6fbff176c18e83764d3 of type operation not found
        Created and checked out recovery commit f477f5120898
        [EOF]
        ");
    }

    insta::allow_duplicates! {
        insta::assert_snapshot!(get_log_output(&main_dir), @r#"
        @  320bc89effc9 default@
        │ ○  121bc8396e66 secondary@ "RECOVERY COMMIT FROM `kk workspace update-stale`"
        │ ○  891f00062e10
        ├─╯
        ○  367415be5b44
        ◆  000000000000
        [EOF]
        "#);
    }

    // The sparse patterns should remain
    let output = secondary_dir.run_jj(["sparse", "list"]);
    insta::allow_duplicates! {
        insta::assert_snapshot!(output, @"
        added
        deleted
        modified
        [EOF]
        ");
    }
    let output = secondary_dir.run_jj(["st"]);
    insta::allow_duplicates! {
        insta::assert_snapshot!(output, @"
        Working copy changes:
        C {modified => added}
        D deleted
        M modified
        Working copy  (@) : kmkuslsw 121bc839 RECOVERY COMMIT FROM `kk workspace update-stale`
        Parent commit (@-): rzvqmyuk 891f0006 (empty) (no description set)
        [EOF]
        ");
    }
    insta::allow_duplicates! {
        // The modified file should have the same contents it had before (not reset to
        // the base contents)
        insta::assert_snapshot!(secondary_dir.read_file("modified"), @"secondary");
    }

    let output = secondary_dir.run_jj(["evolog"]);
    if automatic {
        insta::assert_snapshot!(output, @"
        @  kmkuslsw test.user@example.com 2001-02-03 08:05:18 secondary@ 121bc839
        │  RECOVERY COMMIT FROM `kk workspace update-stale`
        │  -- operation 66af671ae2a5 snapshot working copy
        ○  kmkuslsw/1 test.user@example.com 2001-02-03 08:05:18 f477f512 (hidden)
           (empty) RECOVERY COMMIT FROM `kk workspace update-stale`
           -- operation 4df18397df87 recovery commit
        [EOF]
        ");
    } else {
        insta::assert_snapshot!(output, @"
        @  kmkuslsw test.user@example.com 2001-02-03 08:05:18 secondary@ 121bc839
        │  RECOVERY COMMIT FROM `kk workspace update-stale`
        │  -- operation 7bbc85e185d7 snapshot working copy
        ○  kmkuslsw/1 test.user@example.com 2001-02-03 08:05:18 f477f512 (hidden)
           (empty) RECOVERY COMMIT FROM `kk workspace update-stale`
           -- operation 4df18397df87 recovery commit
        [EOF]
        ");
    }
}

#[test]
fn test_workspaces_update_stale_all() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main = test_env.work_dir("main");
    main.write_file("base", "original\n");
    main.run_jj(["new"]).success();
    for name in ["secondary", "third", "forgotten"] {
        main.run_jj(["workspace", "add", "-r", "@-", &format!("../{name}")])
            .success();
    }

    main.run_jj(["workspace", "forget", "forgotten"]).success();
    let secondary = test_env.work_dir("secondary");
    let third = test_env.work_dir("third");
    secondary.write_file("local", "unsaved secondary\n");
    third.write_file("local", "unsaved third\n");
    main.write_file("base", "updated\n");
    main.run_jj(["squash"]).success();
    assert!(
        secondary
            .run_jj(["status"])
            .stderr
            .raw()
            .contains("working copy is stale")
    );
    assert!(
        third
            .run_jj(["status"])
            .stderr
            .raw()
            .contains("working copy is stale")
    );

    // The command must also work when invoked from a stale linked workspace.
    secondary
        .run_jj(["workspace", "update-stale", "--all"])
        .success();
    for dir in [&main, &secondary, &third] {
        dir.run_jj(["status"]).success();
        assert_eq!(dir.read_file("base"), "updated\n");
    }

    // Recovery preserves dirty snapshots as divergent revisions, matching the
    // single-workspace command rather than merging them into the fresh checkout.
    let saved = main
        .run_jj([
            "log",
            "-r",
            "files(local)",
            "--no-graph",
            "-T",
            "commit_id ++ '\n'",
        ])
        .success();
    let mut contents = saved
        .stdout
        .raw()
        .lines()
        .map(|id| {
            main.run_jj(["file", "show", "-r", id, "local"])
                .success()
                .stdout
                .raw()
                .to_owned()
        })
        .collect::<Vec<_>>();
    contents.sort();
    assert_eq!(contents, ["unsaved secondary\n", "unsaved third\n"]);
    assert_eq!(
        test_env.work_dir("forgotten").read_file("base"),
        "original\n"
    );
    main.run_jj(["workspace", "update-stale", "--all"])
        .success();
}

#[test]
fn test_workspaces_update_stale_all_invalid_target() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main = test_env.work_dir("main");
    main.run_jj(["workspace", "add", "../missing"]).success();
    std::fs::remove_dir_all(test_env.work_dir("missing").root()).unwrap();
    main.write_file("local", "not snapshotted\n");
    let before = main
        .run_jj([
            "--ignore-working-copy",
            "log",
            "-r",
            "@",
            "-T",
            "commit_id",
            "--no-graph",
        ])
        .success();
    let output = main.run_jj(["workspace", "update-stale", "--all"]);
    assert!(!output.status.success());
    let after = main
        .run_jj([
            "--ignore-working-copy",
            "log",
            "-r",
            "@",
            "-T",
            "commit_id",
            "--no-graph",
        ])
        .success();
    assert_eq!(before.stdout, after.stdout);
    assert_eq!(main.read_file("local"), "not snapshotted\n");

    // Replacing the missing path with an unrelated repository is also rejected.
    test_env.run_jj_in(".", ["init", "missing"]).success();
    let output = main.run_jj(["workspace", "update-stale", "--all"]);
    assert!(!output.status.success());
    assert!(
        output
            .stderr
            .raw()
            .contains("does not identify that workspace")
    );
}

#[test]
fn test_workspaces_update_stale_all_requires_writable_current_operation() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main = test_env.work_dir("main");
    for option in [
        "--ignore-working-copy",
        "--no-integrate-operation",
        "--at-op=@-",
    ] {
        let output = main.run_jj(["workspace", "update-stale", "--all", option]);
        assert!(!output.status.success());
        assert!(
            output
                .stderr
                .raw()
                .contains("requires the current operation")
        );
    }
}

#[test]
fn test_workspaces_update_stale_noop() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    let output = main_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Attempted recovery, but the working copy is not stale.
    [EOF]
    ");

    let output = main_dir.run_jj(["workspace", "update-stale", "--ignore-working-copy"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --ignore-working-copy.
    [EOF]
    [exit status: 1]
    ");

    let output = main_dir.run_jj(["op", "log", "-Tdescription"]);
    insta::assert_snapshot!(output, @"
    @  add workspace 'default'
    ○
    [EOF]
    ");
}

/// If the working copy was last updated to an unpublished operation, it should
/// be reported, even if the latest published operation has the same tree.
#[test]
fn test_workspaces_unpublished_operation_same_tree() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.run_jj(["desc", "-m=A"]).success();
    let a_op_id = main_dir.current_operation_id();
    main_dir.run_jj(["new", "-m=B"]).success();
    let b_op_id = main_dir.current_operation_id();
    // Make the repo forget about the B operation
    crate::common::owner_metadata::replace_operation_head(main_dir.root(), &b_op_id, &a_op_id)
        .unwrap();
    main_dir
        .run_jj(["new", "-m=C", "--ignore-working-copy"])
        .success();
    // The working copy should be stale
    let output = main_dir.run_jj(["status"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Internal error: The repo was loaded at operation 14ad6c201bdb, which seems to be a sibling of the working copy's operation cbc6792cb38c
    Hint: Run `kk op integrate cbc6792cb38c` to add the working copy's operation to the operation log.
    [EOF]
    [exit status: 255]
    ");
    // Test recovery by running `jj workspace update-stale` even though `jj op
    // integrate` is a better solution
    let output = main_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Working copy  (@) now at: zsuskuln 36a15ac4 (empty) C
    Parent commit (@-)      : qpvuntsm 8777db25 (empty) A
    Updated working copy to fresh commit 36a15ac414e8
    [EOF]
    ");
}

/// Test "update-stale" in a dirty, but not stale working copy.
#[test]
fn test_workspaces_update_stale_snapshot() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "changed in main\n");
    main_dir.run_jj(["new"]).success();
    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    // Record new operation in one workspace.
    main_dir.run_jj(["new"]).success();

    // Snapshot the other working copy, which unfortunately results in concurrent
    // operations, but should be resolved cleanly.
    secondary_dir.write_file("file", "changed in second\n");
    let output = secondary_dir.run_jj(["workspace", "update-stale"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Concurrent modification detected, resolving automatically.
    Attempted recovery, but the working copy is not stale.
    [EOF]
    ");

    insta::assert_snapshot!(get_log_output(&secondary_dir), @"
    @  35d779b3baea secondary@
    │ ○  c9516583d53b default@
    │ ○  f6ae7810ef56
    ├─╯
    ○  7d5738ba9943
    ◆  000000000000
    [EOF]
    ");
}

/// Test forgetting workspaces
#[test]
fn test_workspaces_forget() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["new"]).success();

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    let output = main_dir.run_jj(["workspace", "forget"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: The current workspace 'default' no longer exists after this operation. The working copy was left untouched.
    Hint: Run `kk workspace repair` to register an existing workspace directory again, or `kk undo` to undo the operation.
    [EOF]
    ");

    // When listing workspaces, only the secondary workspace shows up
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    secondary: ../secondary pmmvwywv 337ba39f (empty) (no description set)
    [EOF]
    ");

    // After forgetting the default, secondary root is still recorded, default no
    // longer exists
    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
    let output = main_dir.run_jj(["workspace", "root", "--name", "default"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: No such workspace: default
    [EOF]
    [exit status: 1]
    ");

    // The old working copy doesn't get an "@" in the log output
    // TODO: It seems useful to still have the "secondary@" marker here even though
    // there's only one workspace. We should show it when the command is not run
    // from that workspace.
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    ○  337ba39f440e
    │ ○  006bd1130b84
    ├─╯
    ◆  000000000000
    [EOF]
    ");

    // Revision "@" cannot be used
    let output = main_dir.run_jj(["log", "-r", "@"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Workspace `default` doesn't have a working-copy commit
    [EOF]
    [exit status: 1]
    ");

    // Try to add back the workspace
    // TODO: We should make this just add it back instead of failing
    let output = main_dir.run_jj(["workspace", "add", "."]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Workspace `default` doesn't have a working-copy commit
    Hint: Use `--revision` to specify parent revisions.
    [EOF]
    [exit status: 1]
    ");

    // Add a third workspace...
    main_dir
        .run_jj(["workspace", "add", "../third", "-r", "root()"])
        .success();
    // ... and then forget it, a non-existent one, and the secondary workspace too
    let output = main_dir.run_jj(["workspace", "forget", "secondary", "nonexistent", "third"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: No such workspace: nonexistent
    [EOF]
    ");
    assert!(test_env.env_root().join("secondary").is_dir());
    assert!(test_env.env_root().join("third").is_dir());
    // No workspaces left
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"");
}

/// Test forgetting workspace created before workspace store
#[test]
fn test_workspaces_forget_from_before_workspace_store() {
    let test_env = TestEnvironment::default();
    let main_dir = test_env.work_dir("main");
    init_legacy_workspace_without_paths(&main_dir);

    let output = main_dir.run_jj(["workspace", "forget"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: The current workspace 'default' no longer exists after this operation. The working copy was left untouched.
    Hint: Run `kk workspace repair` to register an existing workspace directory again, or `kk undo` to undo the operation.
    [EOF]
    ");

    // No workspaces left
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output, @"");
}

#[test]
fn test_workspaces_forget_nothing_changed() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let output = main_dir.run_jj(["workspace", "forget", "second", "third"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Warning: No such workspace: second
    Warning: No such workspace: third
    Nothing changed.
    [EOF]
    ");
}

#[test]
fn test_workspaces_forget_multi_transaction() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["new"]).success();

    main_dir.run_jj(["workspace", "add", "../second"]).success();
    main_dir.run_jj(["workspace", "add", "../third"]).success();

    // there should be three workspaces
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz f6bf8819 (empty) (no description set)
    second: ../second pmmvwywv 337ba39f (empty) (no description set)
    third: ../third rzvqmyuk 42960ba4 (empty) (no description set)
    [EOF]
    ");

    // delete two at once, in a single tx
    main_dir
        .run_jj(["workspace", "forget", "second", "third", "fourth"])
        .success();
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz f6bf8819 (empty) (no description set)
    [EOF]
    ");

    // the op log should have the multiple valid workspaces forgotten in a single tx
    let output = main_dir.run_jj(["op", "log", "--limit", "1"]);
    insta::assert_snapshot!(output, @"
    @  0b02fdc13daa test-username@host.example.com default@ 2001-02-03 04:05:12.000 +07:00 - 2001-02-03 04:05:12.000 +07:00
    │  forget workspaces second, third
    │  args: kk workspace forget second third fourth
    [EOF]
    ");

    // now, undo, and that should restore both workspaces
    main_dir.run_jj(["undo"]).success();

    // finally, there should be three workspaces at the end, with their
    // recorded paths intact
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . rlvkpnrz f6bf8819 (empty) (no description set)
    second: ../second pmmvwywv 337ba39f (empty) (no description set)
    third: ../third rzvqmyuk 42960ba4 (empty) (no description set)
    [EOF]
    ");
}

#[test]
fn test_workspaces_forget_abandon_commits() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");

    main_dir.run_jj(["workspace", "add", "../second"]).success();
    main_dir.run_jj(["workspace", "add", "../third"]).success();
    main_dir.run_jj(["workspace", "add", "../fourth"]).success();
    let third_dir = test_env.work_dir("third");
    third_dir.run_jj(["edit", "second@"]).success();
    let fourth_dir = test_env.work_dir("fourth");
    fourth_dir.run_jj(["edit", "second@"]).success();

    // there should be four workspaces, three of which are at the same empty commit
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . qpvuntsm 006bd113 (no description set)
    fourth: ../fourth uuqppmxq 94f41578 (empty) (no description set)
    second: ../second uuqppmxq 94f41578 (empty) (no description set)
    third: ../third uuqppmxq 94f41578 (empty) (no description set)
    [EOF]
    ");
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  006bd1130b84 default@
    │ ○  94f41578a9e1 fourth@ second@ third@
    ├─╯
    ◆  000000000000
    [EOF]
    ");

    // delete the default workspace (should not abandon commit since not empty)
    main_dir
        .run_jj(["workspace", "forget", "default"])
        .success();
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    ○  94f41578a9e1 fourth@ second@ third@
    │ ○  006bd1130b84
    ├─╯
    ◆  000000000000
    [EOF]
    ");

    // delete the second workspace (should not abandon commit since other workspaces
    // still have commit checked out)
    main_dir.run_jj(["workspace", "forget", "second"]).success();
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    ○  94f41578a9e1 fourth@ third@
    │ ○  006bd1130b84
    ├─╯
    ◆  000000000000
    [EOF]
    ");

    // delete the last 2 workspaces (commit should be abandoned now even though
    // forgotten in same tx)
    main_dir
        .run_jj(["workspace", "forget", "third", "fourth"])
        .success();
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    ○  006bd1130b84
    ◆  000000000000
    [EOF]
    ");
}

#[test]
fn test_workspaces_remove_removes_directory() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();
    let secondary_dir = test_env.work_dir("secondary");
    secondary_dir.write_file("secondary_file", "secondary contents");
    secondary_dir.run_jj(["status"]).success();

    assert!(test_env.env_root().join("secondary").is_dir());
    assert!(test_env.env_root().join("secondary/file").is_file());
    assert!(
        test_env
            .env_root()
            .join("secondary/secondary_file")
            .is_file()
    );

    let output = main_dir.run_jj(["workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Removed workspace directory "$TEST_ENV/secondary".
    [EOF]
    "#);

    assert!(!test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["log", "--limit", "3"]);
    insta::assert_snapshot!(output, @"
    @  rlvkpnrz test.user@example.com 2001-02-03 08:05:08 504e3d8c
    │  (empty) (no description set)
    │ ○  pmmvwywv test.user@example.com 2001-02-03 08:05:10 0464fb03
    ├─╯  (no description set)
    ○  qpvuntsm test.user@example.com 2001-02-03 08:05:08 7b22a8cb
    │  initial
    [EOF]
    ");

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();
    assert!(test_env.env_root().join("secondary").is_dir());
}

#[test]
fn test_workspaces_remove_snapshots_before_removal() {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["debug", "init-simple", "main"])
        .success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();

    let secondary_dir = test_env.work_dir("secondary");
    secondary_dir.write_file("unsnapshotted.txt", "important data");

    let output = main_dir.run_jj([
        "workspace",
        "remove",
        "secondary",
        "--config=snapshot.max-new-file-size=10",
    ]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Warning: Refused to snapshot some files:
      ../secondary/unsnapshotted.txt: 14.0B (14 bytes); the maximum size allowed is 10.0B (10 bytes)
    Hint: This is to prevent large files from being added by accident. To fix this:
      * Add the file(s) to `.gitignore`
      * Run `kk config set --repo snapshot.max-new-file-size 14`
        This will increase the maximum file size allowed for new files, in this repository only.
      * Run `kk --config snapshot.max-new-file-size=14 status`
        This will increase the maximum file size allowed for new files, for this command only.
    Error: Cannot remove workspace 'secondary' with unsnapshotted changes
    [EOF]
    [exit status: 1]
    ");

    assert!(test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Snapshot commit created for workspace 'secondary': 585dc09f2cef
    Removed workspace directory "$TEST_ENV/secondary".
    [EOF]
    "#);

    assert!(!test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["log", "--summary"]);
    insta::assert_snapshot!(output, @"
    @  rlvkpnrz test.user@example.com 2001-02-03 08:05:08 8969869a
    │  (empty) (no description set)
    ○  qpvuntsm test.user@example.com 2001-02-03 08:05:08 9b363cb1
    │  initial
    │  A file
    │ ○  mzvwutvl test.user@example.com 2001-02-03 08:05:11 585dc09f
    │ │  SNAPSHOT OF REMOVED WORKSPACE `secondary`
    │ │  A unsnapshotted.txt
    │ ○  pmmvwywv test.user@example.com 2001-02-03 08:05:09 8b9b4d44
    ├─╯  (empty) (no description set)
    ◆  zzzzzzzz root() 00000000
    [EOF]
    ");
}

#[test]
fn test_workspaces_remove_snapshots_stale_before_removal() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-minitial"]).success();

    main_dir
        .run_jj(["workspace", "add", "-r", "@-", "../secondary"])
        .success();

    let secondary_dir = test_env.work_dir("secondary");
    secondary_dir.write_file("unsnapshotted.txt", "important data");

    main_dir
        .run_jj(["describe", "-rsecondary@", "-mstale"])
        .success();

    let output = main_dir.run_jj(["workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Snapshot commit created for workspace 'secondary': ff0805347b96
    Removed workspace directory "$TEST_ENV/secondary".
    [EOF]
    "#);

    assert!(!test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["log", "--summary"]);
    insta::assert_snapshot!(output, @"
    @  rlvkpnrz test.user@example.com 2001-02-03 08:05:08 504e3d8c
    │  (empty) (no description set)
    │ ○  mzvwutvl test.user@example.com 2001-02-03 08:05:11 ff080534
    │ │  SNAPSHOT OF REMOVED WORKSPACE `secondary`
    │ │  A unsnapshotted.txt
    │ ○  pmmvwywv/1 test.user@example.com 2001-02-03 08:05:09 058f604d (divergent)
    ├─╯  (empty) (no description set)
    │ ○  pmmvwywv/0 test.user@example.com 2001-02-03 08:05:10 8cee6445 (divergent)
    ├─╯  (empty) stale
    ○  qpvuntsm test.user@example.com 2001-02-03 08:05:08 7b22a8cb
    │  initial
    │  A file
    ◆  zzzzzzzz root() 00000000
    [EOF]
    ");
}

#[test]
fn test_workspaces_remove_requires_writable_working_copy() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    let secondary_dir = test_env.work_dir("secondary");
    secondary_dir.write_file("unsnapshotted.txt", "important data");

    let output = main_dir.run_jj(["--ignore-working-copy", "workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --ignore-working-copy.
    Hint: Use `kk workspace forget` to stop tracking a workspace without deleting files.
    [EOF]
    [exit status: 1]
    ");
    assert!(
        test_env
            .env_root()
            .join("secondary/unsnapshotted.txt")
            .is_file()
    );

    let output = main_dir.run_jj(["--at-op=@-", "workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --at-op.
    Hint: Use `kk workspace forget` to stop tracking a workspace without deleting files.
    [EOF]
    [exit status: 1]
    ");
    assert!(
        test_env
            .env_root()
            .join("secondary/unsnapshotted.txt")
            .is_file()
    );

    let output = main_dir.run_jj([
        "--no-integrate-operation",
        "workspace",
        "remove",
        "secondary",
    ]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: This command must be able to update the working copy.
    Hint: Don't use --no-integrate-operation.
    Hint: Use `kk workspace forget` to stop tracking a workspace without deleting files.
    [EOF]
    [exit status: 1]
    ");
    assert!(
        test_env
            .env_root()
            .join("secondary/unsnapshotted.txt")
            .is_file()
    );
}

#[test]
fn test_workspaces_remove_refuses_main_workspace() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    for args in [
        vec!["workspace", "remove", "default"],
        vec!["workspace", "remove"],
        vec!["-R", "../main", "workspace", "remove"],
    ] {
        let output = main_dir.run_jj(args);
        insta::allow_duplicates! {
            insta::assert_snapshot!(output, @r#"
    ------- stderr -------
    Error: Cannot remove workspace 'default' because it contains the repository
    [EOF]
    [exit status: 1]
    "#);
        }

        assert!(test_env.env_root().join("main/.kk/repo").is_dir());
    }
}

#[test]
fn test_workspaces_remove_refuses_foreign_repository() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();

    // Replace the recorded workspace directory with an unrelated repository.
    std::fs::remove_dir_all(test_env.env_root().join("secondary")).unwrap();
    test_env.run_jj_in(".", ["init", "secondary"]).success();

    let output = main_dir.run_jj(["workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Cannot remove workspace 'secondary' because it belongs to another repository
    Hint: Use `kk workspace forget` to stop tracking a workspace without deleting files.
    [EOF]
    [exit status: 1]
    ");
    assert!(test_env.env_root().join("secondary/.kk").is_dir());
}

#[test]
fn test_workspaces_remove_current_workspace() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    let output = main_dir.run_jj(["-R", "../secondary", "workspace", "remove", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @r#"
    ------- stderr -------
    Removed workspace directory "$TEST_ENV/secondary".
    [EOF]
    "#);
    assert!(!test_env.env_root().join("secondary").exists());
}

#[test]
fn test_workspaces_remove_defaults_to_selected_workspace() {
    let mut cases = vec![("main", vec!["-R", "../secondary", "workspace", "remove"])];
    if cfg!(unix) {
        cases.push(("secondary", vec!["workspace", "remove"]));
    }

    for (cwd, args) in cases {
        let test_env = TestEnvironment::default();
        test_env.run_jj_in(".", ["init", "main"]).success();
        let main_dir = test_env.work_dir("main");
        main_dir
            .run_jj(["workspace", "add", "--name", "other", "../secondary"])
            .success();
        let secondary_dir = test_env.work_dir("secondary");
        secondary_dir.write_file("file", "before");
        secondary_dir.run_jj(["status"]).success();
        let commit = secondary_dir
            .run_jj(["log", "--no-graph", "-r", "@", "-T", "change_id"])
            .success()
            .stdout
            .into_raw();
        secondary_dir.write_file("file", "after");

        let output = test_env.run_jj_in(cwd, args).success();
        insta::allow_duplicates! {
            insta::assert_snapshot!(output.normalize_backslash(), @r#"
            ------- stderr -------
            Removed workspace directory "$TEST_ENV/secondary".
            [EOF]
            "#);
        }

        assert!(!test_env.env_root().join("secondary").exists());
        assert!(test_env.env_root().join("main/.kk/repo").is_dir());
        let names = main_dir
            .run_jj(["workspace", "list", "-T", "name"])
            .success();
        assert_eq!(names.stdout.raw(), "default");
        let file = main_dir
            .run_jj(["file", "show", "-r", &commit, "file"])
            .success();
        assert_eq!(file.stdout.raw(), "after");
    }
}

#[test]
fn test_list_workspaces_template() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();
    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();

    // Default template
    let output = main_dir.run_jj(["workspace", "list", "--color=always"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    [1m[38;5;2mdefault[39m (current): [39m.[39m [38;5;13mr[38;5;8mlvkpnrz[39m [38;5;12m5[38;5;8m04e3d8c[39m [38;5;10m(empty)[39m [38;5;10m(no description set)[39m[0m
    [38;5;2msecond[39m: [39m../secondary[39m [1m[38;5;5mp[0m[38;5;8mmmvwywv[39m [1m[38;5;4m3[0m[38;5;8m37ba39f[39m [38;5;2m(empty)[39m [38;5;2m(no description set)[39m
    [EOF]
    ");

    let template = indoc! {r#"
        separate(" ",
            name ++ ":",
            target.commit_id().short(),
            if(current_workspace, "(current workspace)"),
            if(target.current_working_copy(), "(current @)"),
        ) ++ "\n"
    "#};

    // "current_working_copy" should point to the workspace we operate on
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output, @"
    default: 504e3d8c1bcd (current workspace) (current @)
    second: 337ba39f440e
    [EOF]
    ");

    let output = secondary_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output, @"
    default: 504e3d8c1bcd
    second: 337ba39f440e (current workspace) (current @)
    [EOF]
    ");

    // Make multiple workspaces point to the same commit.
    secondary_dir.run_jj(["edit", "default@"]).success();

    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output, @"
    default: 504e3d8c1bcd (current workspace) (current @)
    second: 504e3d8c1bcd (current @)
    [EOF]
    ");
    let output = secondary_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output, @"
    default: 504e3d8c1bcd (current @)
    second: 504e3d8c1bcd (current workspace) (current @)
    [EOF]
    ");
}

#[test]
fn test_list_workspaces_template_root() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();

    let template = r#"name ++ ": " ++ root ++ "\n""#;
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: $TEST_ENV/main
    second: $TEST_ENV/secondary
    [EOF]
    ");

    let template = r#"name ++ ": " ++ if(root, root ++ " " ++ root.relative()) ++ "\n""#;
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: $TEST_ENV/main .
    second: $TEST_ENV/secondary ../secondary
    [EOF]
    ");

    let template = r#"name ++ ": " ++ if(root, root.relative()) ++ "\n""#;
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: .
    second: ../secondary
    [EOF]
    ");
}

#[test]
fn test_list_workspaces_template_root_unavailable() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();
    std::fs::remove_dir_all(test_env.env_root().join("secondary")).unwrap();

    let template = r#"name ++ ": " ++ root ++ "\n""#;
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: $TEST_ENV/main
    second: $TEST_ENV/secondary
    [EOF]
    ");

    let template = r#"name ++ ": " ++ if(root, root.relative()) ++ "\n""#;
    let output = main_dir.run_jj(["workspace", "list", "-T", template]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default: .
    second: ../secondary
    [EOF]
    ");

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . qpvuntsm e8849ae1 (empty) (no description set)
    second: ../secondary uuqppmxq 94f41578 (empty) (no description set)
    [EOF]
    ");
}

/// Test getting the workspace root from primary and secondary workspaces
#[test]
fn test_workspaces_root() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let secondary_dir = test_env.work_dir("secondary");

    let output = main_dir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/main
    [EOF]
    ");
    let main_subdir_dir = main_dir.create_dir("subdir");
    let output = main_subdir_dir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/main
    [EOF]
    ");

    main_dir
        .run_jj(["workspace", "add", "--name", "secondary", "../secondary"])
        .success();
    // Explicitly request root of 'secondary' workspace from main workspace
    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
    let output = secondary_dir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
    let secondary_subdir_dir = secondary_dir.create_dir("subdir");
    let output = secondary_subdir_dir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
}

#[test]
fn test_workspaces_relative_path() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();

    let repo_file = test_env.env_root().join("secondary/.kk/repo");
    let repo_path_bytes = std::fs::read(&repo_file)?;
    let stored_path = String::from_utf8(repo_path_bytes)?;
    assert_eq!(stored_path, "../../main/.kk/repo");

    let secondary_dir = test_env.work_dir("secondary");
    let output = secondary_dir.run_jj(["status"]);
    insta::assert_snapshot!(output, @"
    The working copy has no changes.
    Working copy  (@) : uuqppmxq 94f41578 (empty) (no description set)
    Parent commit (@-): zzzzzzzz 00000000 (empty) (no description set)
    [EOF]
    ");

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . qpvuntsm e8849ae1 (empty) (no description set)
    secondary: ../secondary uuqppmxq 94f41578 (empty) (no description set)
    [EOF]
    ");

    let output = secondary_dir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");

    let secondary_subdir = secondary_dir.create_dir("subdir");
    let output = secondary_subdir.run_jj(["workspace", "root"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");

    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
    Ok(())
}

#[test]
fn test_workspaces_root_unavailable() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();

    std::fs::remove_dir_all(test_env.env_root().join("secondary"))?;

    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash().strip_stderr_last_line(), @"
    $TEST_ENV/secondary
    [EOF]
    ------- stderr -------
    Warning: Cannot access workspace path: $TEST_ENV/secondary
    [EOF]
    ");
    Ok(())
}

#[test]
fn test_debug_snapshot() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");

    work_dir.write_file("file", "contents");
    work_dir.run_jj(["util", "snapshot"]).success();
    let output = work_dir.run_jj(["op", "log"]);
    insta::assert_snapshot!(output, @"
    @  697a6ae25e10 test-username@host.example.com default@ 2001-02-03 04:05:08.000 +07:00 - 2001-02-03 04:05:08.000 +07:00
    │  snapshot working copy
    │  args: kk util snapshot
    ○  f63ee16f9553 test-username@host.example.com 2001-02-03 04:05:07.000 +07:00 - 2001-02-03 04:05:07.000 +07:00
    │  add workspace 'default'
    ○  000000000000 root()
    [EOF]
    ");
    work_dir.run_jj(["describe", "-m", "initial"]).success();
    let output = work_dir.run_jj(["op", "log"]);
    insta::assert_snapshot!(output, @"
    @  a70e4bc7a214 test-username@host.example.com default@ 2001-02-03 04:05:10.000 +07:00 - 2001-02-03 04:05:10.000 +07:00
    │  describe commit 006bd1130b84e90ab082adeabd7409270d5a86da
    │  args: kk describe -m initial
    ○  697a6ae25e10 test-username@host.example.com default@ 2001-02-03 04:05:08.000 +07:00 - 2001-02-03 04:05:08.000 +07:00
    │  snapshot working copy
    │  args: kk util snapshot
    ○  f63ee16f9553 test-username@host.example.com 2001-02-03 04:05:07.000 +07:00 - 2001-02-03 04:05:07.000 +07:00
    │  add workspace 'default'
    ○  000000000000 root()
    [EOF]
    ");
}

#[test]
fn test_workspaces_rename_nothing_changed() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    let output = main_dir.run_jj(["workspace", "rename", "default"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Nothing changed.
    [EOF]
    ");
}

#[test]
fn test_workspaces_rename_new_workspace_name_already_used() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();
    let output = main_dir.run_jj(["workspace", "rename", "second"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Failed to rename a workspace
    Caused by: Workspace second already exists
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_workspaces_remove_undo_readd() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir.write_file("file", "contents");
    main_dir.run_jj(["commit", "-m", "initial"]).success();

    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    assert!(test_env.env_root().join("secondary").is_dir());

    main_dir
        .run_jj(["workspace", "remove", "secondary"])
        .success();
    assert!(!test_env.env_root().join("secondary").exists());

    let output = main_dir.run_jj(["undo"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    ------- stderr -------
    Warning: Undoing a workspace removal restores the workspace, but does not restore the workspace directory.
    Hint: Run `kk workspace forget` then `kk workspace add` to recreate the directory.
    Undid operation: 460fec82e070 (2001-02-03 08:05:10) remove workspace secondary
    Restored to operation: ad8944235615 (2001-02-03 08:05:09) create initial working-copy commit in workspace secondary
    [EOF]
    ");

    // Removing a workspace deletes its store path, so undo cannot restore it.
    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: Workspace has no recorded path: secondary
    [EOF]
    [exit status: 1]
    ");

    main_dir
        .run_jj(["workspace", "forget", "secondary"])
        .success();
    main_dir
        .run_jj(["workspace", "add", "../secondary"])
        .success();
    assert!(test_env.env_root().join("secondary").is_dir());

    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    $TEST_ENV/secondary
    [EOF]
    ");
}

#[test]
fn test_workspaces_rename_forgotten_workspace() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();
    main_dir.run_jj(["workspace", "forget", "second"]).success();
    let secondary_dir = test_env.work_dir("secondary");
    let output = secondary_dir.run_jj(["workspace", "rename", "third"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: The current workspace 'second' is not tracked in the repo.
    [EOF]
    [exit status: 1]
    ");
}

#[test]
fn test_workspaces_rename_workspace() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "main"]).success();
    let main_dir = test_env.work_dir("main");
    main_dir
        .run_jj(["workspace", "add", "--name", "second", "../secondary"])
        .success();
    let secondary_dir = test_env.work_dir("secondary");

    // Both workspaces show up when we list them
    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . qpvuntsm e8849ae1 (empty) (no description set)
    second: ../secondary uuqppmxq 94f41578 (empty) (no description set)
    [EOF]
    ");

    let output = secondary_dir.run_jj(["workspace", "rename", "third"]);
    insta::assert_snapshot!(output, @"");

    let output = main_dir.run_jj(["workspace", "list"]);
    insta::assert_snapshot!(output.normalize_backslash(), @"
    default (current): . qpvuntsm e8849ae1 (empty) (no description set)
    third: ../secondary uuqppmxq 94f41578 (empty) (no description set)
    [EOF]
    ");

    // Can see the working-copy commit in each workspace in the log output.
    insta::assert_snapshot!(get_log_output(&main_dir), @"
    @  e8849ae12c70 default@
    │ ○  94f41578a9e1 third@
    ├─╯
    ◆  000000000000
    [EOF]
    ");
    insta::assert_snapshot!(get_log_output(&secondary_dir), @"
    @  94f41578a9e1 third@
    │ ○  e8849ae12c70 default@
    ├─╯
    ◆  000000000000
    [EOF]
    ");

    // The new workspace root is recorded and accessible
    let output = main_dir.run_jj(["workspace", "root", "--name", "secondary"]);
    insta::assert_snapshot!(output, @"
    ------- stderr -------
    Error: No such workspace: secondary
    [EOF]
    [exit status: 1]
    ");
    let output = main_dir.run_jj(["workspace", "root", "--name", "third"]);
    insta::assert_snapshot!(output, @"
    $TEST_ENV/secondary
    [EOF]
    ");
}

#[test]
fn test_workspaces_rename_workspace_from_before_workspace_store() {
    let test_env = TestEnvironment::default();
    let main_dir = test_env.work_dir("main");
    let commit = init_legacy_workspace_without_paths(&main_dir);

    let output = main_dir.run_jj(["workspace", "rename", "third"]);
    insta::assert_snapshot!(output, @"");

    let output = main_dir.run_jj(["workspace", "list", "-T", r#"name ++ "\n""#]);
    insta::assert_snapshot!(output, @"
    third
    [EOF]
    ");
    assert_eq!(
        main_dir
            .run_jj(["log", "-r", "@", "--no-graph", "-T", "commit_id"])
            .success()
            .stdout
            .raw(),
        commit
    );

    // Conversion reconstructs the root from the legacy checkout location.
    let output = main_dir.run_jj(["workspace", "root", "--name", "third"]);
    assert_eq!(
        std::path::Path::new(output.success().stdout.raw().trim()),
        main_dir.root()
    );

    let output = main_dir.run_jj(["workspace", "list", "-T", r#"name ++ ": " ++ root ++ "\n""#]);
    assert_eq!(
        output.success().stdout.raw(),
        format!("third: {}\n", main_dir.root().display())
    );
}

fn init_legacy_workspace_without_paths(directory: &TestWorkDir) -> String {
    std::fs::create_dir_all(directory.root()).unwrap();
    let (workspace, repo) = jj_lib::workspace::Workspace::init_internal_git(
        &testutils::user_settings(),
        directory.root(),
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
    )
    .block_on()
    .unwrap();
    let commit = repo
        .view()
        .get_wc_commit_id(workspace.workspace_name())
        .unwrap()
        .hex();
    drop((workspace, repo));
    directory.remove_dir_all(".kk/repo/workspace_store");
    commit
}

#[must_use]
fn get_log_output(work_dir: &TestWorkDir) -> CommandOutput {
    let template = r#"
    separate(" ",
      commit_id.short(),
      bookmarks,
      working_copies,
      if(divergent, "(divergent)"),
      surround('"', '"', description.first_line()),
    )
    "#;
    work_dir.run_jj(["log", "-T", template, "-r", "all()"])
}

#[test]
fn test_workspace_tui_list_template_and_explicit_remove_target() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    main.run_jj(["workspace", "add", "../other", "--name=-other"])
        .success();
    // Metadata is separate from the unmodified normal workspace-list rendering.
    let template = r#"json(name) ++ "\0" ++ json(root) ++ "\0" ++ json(current_workspace) ++ "\0" ++ (builtin_workspace_list) ++ "\0""#;
    let output = main
        .run_jj([
            "workspace",
            "list",
            "--ignore-working-copy",
            "--color",
            "always",
            "-T",
            template,
        ])
        .success();
    let fields: Vec<_> = output.stdout.raw().split_terminator('\0').collect();
    assert_eq!(fields.len(), 8);
    assert_eq!(serde_json::from_str::<String>(fields[0]).unwrap(), "-other");
    assert!(
        serde_json::from_str::<String>(fields[1])
            .unwrap()
            .ends_with("/other")
    );
    assert_eq!(fields[2], "false");
    assert_eq!(fields[6], "true");
    let default = main
        .run_jj([
            "workspace",
            "list",
            "--ignore-working-copy",
            "--color",
            "always",
        ])
        .success();
    assert_eq!(format!("{}{}", fields[3], fields[7]), default.stdout.raw());
    main.run_jj(["workspace", "remove", "--", "-other"])
        .success();
    assert!(!env.work_dir("other").root().exists());
    let output = main.run_jj(["workspace", "remove", "--", "default"]);
    assert!(!output.status.success());
    assert!(main.root().exists());
}

#[cfg(all(unix, feature = "watchman"))]
#[test]
#[ignore = "requires an installed Watchman executable"]
fn test_workspaces_remove_watchman_roots() {
    use std::process::Child;
    use std::process::Command;
    use std::process::Stdio;
    use std::time::Duration;
    use std::time::Instant;

    struct Daemon(Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            drop(self.0.kill());
            drop(self.0.wait());
        }
    }

    let mut env = TestEnvironment::default();
    let socket = env.env_root().join("wm.sock");
    env.add_env_var("WATCHMAN_SOCK", &socket);
    let daemon = Daemon(
        Command::new("watchman")
            .args(["--foreground", "--no-save-state", "--unix-listener-path"])
            .arg(&socket)
            .arg("--pidfile")
            .arg(env.env_root().join("wm.pid"))
            .arg("--logfile")
            .arg(env.env_root().join("wm.log"))
            .arg("--statefile")
            .arg(env.env_root().join("wm.state"))
            .stdin(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while !socket.exists() {
        assert!(Instant::now() < deadline, "private Watchman failed to start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let watchman = |args: &[&str]| {
        let out = Command::new("watchman")
            .args(["--no-spawn", "--no-local", "--unix-listener-path"])
            .arg(&socket)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };

    env.run_jj_in(".", ["init", "main"]).success();
    let main = env.work_dir("main");
    std::fs::create_dir(env.env_root().join("shared")).unwrap();
    for path in ["../exact", "../shared/child", "../sibling"] {
        main.run_jj(["workspace", "add", path]).success();
    }
    for name in ["exact", "shared", "sibling"] {
        let path = env.env_root().join(name);
        let value = watchman(&["watch", path.to_str().unwrap()]);
        assert_eq!(value["watch"], path.to_str().unwrap());
    }
    let removal = main
        .run_jj(["--debug", "workspace", "remove", "exact", "child"])
        .success();
    // A live daemon can independently notice directory deletion. Verify kk
    // explicitly released the watch while the directory was still present.
    let released = removal
        .stderr
        .raw()
        .matches("Released Watchman workspace root")
        .count();
    assert_eq!(released, 1);
    main.run_jj(["workspace", "forget", "sibling"]).success();
    std::fs::remove_dir_all(env.env_root().join("sibling/.kk")).unwrap();
    main.run_jj(["workspace", "prune"]).success();
    let list = watchman(&["watch-list"]);
    let roots = list["roots"].as_array().unwrap();
    assert_eq!(roots.len(), 2);
    for name in ["shared", "sibling"] {
        assert!(roots.contains(&serde_json::json!(env.env_root().join(name))));
    }
    assert!(!env.env_root().join("exact").exists());
    assert!(!env.env_root().join("shared/child").exists());
    drop(daemon);
}
