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

use crate::common::TestEnvironment;
use crate::common::TestWorkDir;

fn history(work_dir: &TestWorkDir, snapshots: &[(&str, &str)]) {
    for (index, (description, content)) in snapshots.iter().enumerate() {
        if index > 0 {
            work_dir.run_jj(["new"]).success();
        }

        work_dir.write_file("file", content);
        work_dir.run_jj(["describe", "-m", description]).success();
    }
}

fn show(work_dir: &TestWorkDir, rev: &str, path: &str) -> String {
    work_dir
        .run_jj(["file", "show", "-r", rev, path])
        .success()
        .stdout
        .into_raw()
}

fn graph(work_dir: &TestWorkDir, template: &str) -> String {
    work_dir
        .run_jj(["log", "--no-graph", "-r", "all()", "-T", template])
        .success()
        .stdout
        .into_raw()
}

fn operations(work_dir: &TestWorkDir) -> String {
    work_dir
        .run_jj(["op", "log", "--no-graph", "-T", "id ++ '\n'"])
        .success()
        .stdout
        .into_raw()
}

fn assert_rejected(work_dir: &TestWorkDir, args: &[&str], message: &str) {
    let before = operations(work_dir);
    let before_graph = graph(work_dir, "commit_id ++ '\n'");
    let output = work_dir.run_jj(args);
    assert!(!output.status.success(), "{output}");
    assert!(output.stderr.raw().contains(message), "{output}");
    assert_eq!(operations(work_dir), before);
    assert_eq!(graph(work_dir, "commit_id ++ '\n'"), before_graph);
}

#[test]
fn test_backward_lines_one_operation_undo_redo() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(
        &dir,
        &[
            ("base", "a\nkeep\nb\n"),
            ("first", "middle\nkeep\nb\n"),
            ("second", "A\nkeep\nB\n"),
            ("working", "A\nkeep\nB\nextra\n"),
        ],
    );
    let identities = graph(&dir, "change_id ++ description ++ '\n'");
    let before = graph(&dir, "commit_id ++ '\n'");
    let before_ops = operations(&dir);
    dir.run_jj([
        "squash-range",
        "--from",
        "@--::@-",
        "--into",
        "@---",
        "file",
        "--begin",
        "1",
        "--end",
        "1",
    ])
    .success();
    assert_eq!(show(&dir, "@---", "file"), "A\nkeep\nb\n");
    assert_eq!(show(&dir, "@--", "file"), "A\nkeep\nb\n");
    assert_eq!(show(&dir, "@-", "file"), "A\nkeep\nB\n");
    assert_eq!(show(&dir, "@", "file"), "A\nkeep\nB\nextra\n");
    assert_eq!(graph(&dir, "change_id ++ description ++ '\n'"), identities);
    assert_eq!(
        operations(&dir).lines().count(),
        before_ops.lines().count() + 1
    );
    let after = graph(&dir, "commit_id ++ '\n'");
    assert_ne!(after, before);
    dir.run_jj(["undo"]).success();
    assert_eq!(graph(&dir, "commit_id ++ '\n'"), before);
    dir.run_jj(["redo"]).success();
    assert_eq!(graph(&dir, "commit_id ++ '\n'"), after);
}

#[test]
fn test_backward_across_existing_category() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(
        &dir,
        &[
            ("destination", "a\nkeep\nb\n"),
            ("category", "a\ncategory\nb\n"),
            ("source", "A\ncategory\nB\n"),
        ],
    );
    dir.run_jj(["squash-range", "--from", "@", "--into", "@--", "file"])
        .success();
    assert_eq!(show(&dir, "@--", "file"), "A\nkeep\nB\n");
    assert_eq!(show(&dir, "@-", "file"), "A\ncategory\nB\n");
    assert_eq!(show(&dir, "@", "file"), "A\ncategory\nB\n");
}

#[test]
fn test_forward_lines_into_working_copy() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(
        &dir,
        &[
            ("base", "a\nkeep\nb\n"),
            ("first", "middle\nkeep\nb\n"),
            ("second", "A\nkeep\nB\n"),
            ("later", "A\nkeep\nB\nextra\n"),
            ("working", "A\nkeep\nB\nextra\n"),
        ],
    );
    dir.run_jj([
        "squash-range",
        "--from",
        "@---::@--",
        "--into",
        "@",
        "file",
        "--begin",
        "1",
        "--end",
        "1",
    ])
    .success();
    assert_eq!(show(&dir, "@---", "file"), "a\nkeep\nb\n");
    assert_eq!(show(&dir, "@--", "file"), "a\nkeep\nB\n");
    assert_eq!(show(&dir, "@-", "file"), "a\nkeep\nB\nextra\n");
    assert_eq!(show(&dir, "@", "file"), "A\nkeep\nB\nextra\n");
}

#[test]
fn test_forward_destination_keeps_later_cancellation() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(
        &dir,
        &[("base", "a\n"), ("source", "A\n"), ("working", "a\n")],
    );
    dir.run_jj(["squash-range", "--from", "@-", "--into", "@", "file"])
        .success();
    assert_eq!(show(&dir, "@-", "file"), "a\n");
    assert_eq!(show(&dir, "@", "file"), "a\n");
}

#[test]
fn test_original_deleted_line_preserves_bytes() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(
        &dir,
        &[("base", "keep\r\nremove\r\nend"), ("source", "keep\r\nend")],
    );
    dir.run_jj([
        "squash-range",
        "--from",
        "@",
        "--into",
        "@-",
        "file",
        "--side",
        "original",
        "--begin",
        "2",
        "--end",
        "2",
    ])
    .success();
    assert_eq!(show(&dir, "@-", "file"), "keep\r\nend");
    assert_eq!(show(&dir, "@", "file"), "keep\r\nend");
}

#[test]
fn test_whole_file_collapses_cancelled_edits() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(
        &dir,
        &[("base", "a\n"), ("first", "temporary\n"), ("second", "a\n")],
    );
    dir.run_jj(["squash-range", "--from", "@-::@", "--into", "@--", "file"])
        .success();
    assert_eq!(show(&dir, "@-", "file"), "a\n");
    assert_eq!(
        graph(&dir, "description.first_line() ++ ':' ++ empty ++ '\n'"),
        "second:true\nfirst:true\nbase:false\n:true\n"
    );
}

#[test]
fn test_side_branch_and_descendants_keep_trees() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(
        &dir,
        &[("base", "a\n"), ("source", "A\n"), ("working", "A\nmore\n")],
    );
    dir.run_jj(["new", "description(substring:base)", "-m", "sibling"])
        .success();
    dir.write_file("file", "a\nsibling\n");
    dir.run_jj(["edit", "description(substring:working)"])
        .success();
    let sibling = graph(&dir, "change_id ++ description ++ '\n'");
    dir.run_jj(["squash-range", "--from", "@-", "--into", "@--", "file"])
        .success();
    assert_eq!(
        show(&dir, "description(substring:sibling)", "file"),
        "a\nsibling\n"
    );
    assert_eq!(show(&dir, "@", "file"), "A\nmore\n");
    assert_eq!(graph(&dir, "change_id ++ description ++ '\n'"), sibling);
    assert_eq!(
        std::fs::read(dir.root().join("file")).unwrap(),
        b"A\nmore\n"
    );
}

#[test]
fn test_reject_invalid_selection_and_history_without_publication() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(
        &dir,
        &[
            ("base", "a\nkeep\n"),
            ("first", "A\nkeep\n"),
            ("second", "B\nkeep\n"),
        ],
    );
    for (from, into, file, extra, message) in [
        ("none()", "@-", "file", vec![], "source range is empty"),
        ("@-::@", "@-", "file", vec![], "outside the source range"),
        ("@ | @--", "root()", "file", vec![], "continuous, linear"),
        ("@", "@-", "missing", vec![], "No such file"),
        (
            "@",
            "@-",
            ".kk/repo",
            vec![],
            "excluding repository metadata",
        ),
        (
            "@",
            "@-",
            "file",
            vec!["--begin", "0", "--end", "1"],
            "1 <= begin <= end",
        ),
        (
            "@",
            "@-",
            "file",
            vec!["--begin", "3", "--end", "3"],
            "outside the selected side",
        ),
        (
            "@",
            "@-",
            "file",
            vec!["--begin", "2", "--end", "2"],
            "does not contain changed lines",
        ),
    ] {
        let mut args = vec!["squash-range", "--from", from, "--into", into, file];
        args.extend(extra);
        assert_rejected(&dir, &args, message);
    }
}

#[test]
fn test_forward_intermediate_conflict_is_not_published() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(
        &dir,
        &[
            ("base", "a\n"),
            ("source", "A\n"),
            ("later", "different\n"),
            ("destination", "different\n"),
        ],
    );
    assert_rejected(
        &dir,
        &["squash-range", "--from", "@--", "--into", "@", "file"],
        "conflict with later changes",
    );
}

#[test]
fn test_binary_whole_file_and_line_rejection() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("base", "old\0\n"), ("source", "new\0\n")]);
    assert_rejected(
        &dir,
        &[
            "squash-range",
            "--from",
            "@",
            "--into",
            "@-",
            "file",
            "--begin",
            "1",
            "--end",
            "1",
        ],
        "requires UTF-8 text",
    );
    dir.run_jj(["squash-range", "--from", "@", "--into", "@-", "file"])
        .success();
    assert_eq!(show(&dir, "@-", "file"), "new\0\n");
    assert_eq!(show(&dir, "@", "file"), "new\0\n");
}

#[test]
fn test_whole_file_rename_is_atomic() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("base", "content\n")]);
    dir.run_jj(["new", "-m", "source"]).success();
    std::fs::rename(dir.root().join("file"), dir.root().join("renamed")).unwrap();
    dir.run_jj(["status"]).success();
    assert_rejected(
        &dir,
        &[
            "squash-range",
            "--from",
            "@",
            "--into",
            "@-",
            "renamed",
            "--begin",
            "1",
            "--end",
            "1",
        ],
        "does not contain changed lines",
    );
    let before_ops = operations(&dir);
    dir.run_jj(["squash-range", "--from", "@", "--into", "@-", "renamed"])
        .success();
    assert_eq!(show(&dir, "@-", "renamed"), "content\n");
    let paths = dir
        .run_jj(["file", "list", "-r", "@-"])
        .success()
        .stdout
        .into_raw();
    assert_eq!(paths, "renamed\n");
    assert_eq!(
        operations(&dir).lines().count(),
        before_ops.lines().count() + 1
    );
}

#[test]
fn test_whole_file_copy_preserves_donor() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("base", "content\n")]);
    dir.run_jj(["new", "-m", "source"]).success();
    dir.write_file("copy", "content\n");
    dir.run_jj(["squash-range", "--from", "@", "--into", "@-", "copy"])
        .success();
    assert_eq!(show(&dir, "@-", "file"), "content\n");
    assert_eq!(show(&dir, "@-", "copy"), "content\n");
    assert_eq!(show(&dir, "@", "file"), "content\n");
}

#[test]
fn test_file_addition_and_deletion() {
    for delete in [false, true] {
        let env = TestEnvironment::default();
        env.run_jj_in(".", ["init", "repo"]).success();
        let dir = env.work_dir("repo");
        if delete {
            dir.write_file("file", "content\n");
        }

        dir.run_jj(["describe", "-m", "base"]).success();
        dir.run_jj(["new", "-m", "source"]).success();
        if delete {
            std::fs::remove_file(dir.root().join("file")).unwrap();
        } else {
            dir.write_file("file", "content\n");
        }

        dir.run_jj(["squash-range", "--from", "@", "--into", "@-", "file"])
            .success();
        let paths = dir
            .run_jj(["file", "list", "-r", "@-"])
            .success()
            .stdout
            .into_raw();
        assert_eq!(paths, if delete { "" } else { "file\n" });
    }
}

#[test]
fn test_stale_operation_is_not_published() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("base", "a\n"), ("source", "A\n")]);
    let old_op = dir.current_operation_id();
    dir.run_jj(["describe", "-m", "concurrent"]).success();
    assert_rejected(
        &dir,
        &[
            "squash-range",
            "--from",
            "@",
            "--into",
            "@-",
            "file",
            "--at-operation",
            &old_op,
        ],
        "repository changed while preparing",
    );
    let path = write_json(
        &env,
        &serde_json::json!({
            "from": "@", "into": "@-", "files": [{"path": "file"}]
        }),
    );
    assert_rejected(
        &dir,
        &[
            "squash-range",
            "--json-file",
            &path,
            "--at-operation",
            &old_op,
        ],
        "repository changed while preparing",
    );
    assert_eq!(show(&dir, "@-", "file"), "a\n");
}

#[test]
fn test_no_integrate_keeps_current_history() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("base", "a\n"), ("source", "A\n")]);
    let before = operations(&dir);
    let before_graph = graph(&dir, "commit_id ++ '\n'");
    dir.run_jj([
        "squash-range",
        "--from",
        "@",
        "--into",
        "@-",
        "file",
        "--no-integrate-operation",
    ])
    .success();
    assert_eq!(operations(&dir), before);
    assert_eq!(graph(&dir, "commit_id ++ '\n'"), before_graph);
}

#[test]
fn test_immutable_history_is_not_published() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("base", "a\n"), ("source", "A\n")]);
    assert_rejected(
        &dir,
        &[
            "squash-range",
            "--from",
            "@",
            "--into",
            "@-",
            "file",
            "--config",
            "revset-aliases.'immutable_heads()'='@-'",
        ],
        "immutable",
    );
}

#[test]
fn test_non_directory_parent_is_not_overwritten() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("destination", "keep\n")]);
    dir.run_jj(["new", "-m", "base"]).success();
    dir.remove_file("file");
    dir.run_jj(["new", "-m", "source"]).success();
    dir.write_file("file/deep/nested", "content\n");
    dir.run_jj(["status"]).success();
    assert_rejected(
        &dir,
        &[
            "squash-range",
            "--from",
            "@",
            "--into",
            "@--",
            "file/deep/nested",
        ],
        "parent path is not a directory",
    );
    assert_eq!(show(&dir, "@--", "file"), "keep\n");
}

#[test]
fn test_executable_bit_moves_only_with_whole_file() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("base", "a\n"), ("source", "A\n")]);
    dir.run_jj(["file", "chmod", "x", "file"]).success();
    dir.run_jj([
        "squash-range",
        "--from",
        "@",
        "--into",
        "@-",
        "file",
        "--begin",
        "1",
        "--end",
        "1",
    ])
    .success();
    let partial = dir.run_jj(["diff", "--git"]).success();
    assert!(
        partial.stdout.raw().contains("old mode 100644"),
        "{partial}"
    );
    assert!(
        partial.stdout.raw().contains("new mode 100755"),
        "{partial}"
    );
    dir.run_jj(["squash-range", "--from", "@", "--into", "@-", "file"])
        .success();
    assert!(dir.run_jj(["diff", "--git"]).success().stdout.is_empty());
}

#[test]
fn test_merge_and_cross_branch_destinations_are_rejected() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("base", "a\n"), ("source", "A\n")]);
    dir.run_jj(["new", "description(substring:base)", "-m", "sibling"])
        .success();
    dir.write_file("other", "other\n");
    dir.run_jj(["new", "description(substring:source)", "@", "-m", "merge"])
        .success();
    assert_rejected(
        &dir,
        &[
            "squash-range",
            "--from",
            "description(substring:source)",
            "--into",
            "@",
            "file",
        ],
        "linear history",
    );
    assert_rejected(
        &dir,
        &[
            "squash-range",
            "--from",
            "description(substring:source)",
            "--into",
            "description(substring:sibling)",
            "file",
        ],
        "ancestor or descendant",
    );
}

#[test]
fn test_rename_chain_moves_temporary_names_together() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("base", "content\n")]);
    dir.run_jj(["new", "-m", "first"]).success();
    std::fs::rename(dir.root().join("file"), dir.root().join("temporary")).unwrap();
    dir.run_jj(["new", "-m", "second"]).success();
    std::fs::rename(dir.root().join("temporary"), dir.root().join("renamed")).unwrap();
    dir.run_jj(["status"]).success();
    assert_rejected(
        &dir,
        &["squash-range", "--from", "@-::@", "--into", "@--", "file"],
        "rename destination path",
    );
    dir.run_jj([
        "squash-range",
        "--from",
        "@-::@",
        "--into",
        "@--",
        "renamed",
    ])
    .success();
    for rev in ["@--", "@-", "@"] {
        assert_eq!(
            dir.run_jj(["file", "list", "-r", rev])
                .success()
                .stdout
                .raw(),
            "renamed\n"
        );
        assert_eq!(show(&dir, rev, "renamed"), "content\n");
    }
}

#[test]
fn test_forward_rename_into_working_copy() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("base", "content\n")]);
    dir.run_jj(["new", "-m", "source"]).success();
    std::fs::rename(dir.root().join("file"), dir.root().join("renamed")).unwrap();
    dir.run_jj(["new", "-m", "destination"]).success();
    dir.run_jj(["squash-range", "--from", "@-", "--into", "@", "renamed"])
        .success();
    assert_eq!(
        dir.run_jj(["file", "list", "-r", "@-"])
            .success()
            .stdout
            .raw(),
        "file\n"
    );
    assert_eq!(
        dir.run_jj(["file", "list", "-r", "@"])
            .success()
            .stdout
            .raw(),
        "renamed\n"
    );
}

#[test]
fn test_detected_copy_rejects_partial_selection() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(
        &dir,
        &[("base", "a\nb\nc\nd\n"), ("source", "a\nb\nc\nD\n")],
    );
    dir.write_file("copy", "a\nb\nc\nd\n");
    dir.run_jj(["status"]).success();
    assert_rejected(
        &dir,
        &[
            "squash-range",
            "--from",
            "@",
            "--into",
            "@-",
            "copy",
            "--begin",
            "1",
            "--end",
            "1",
        ],
        "whole-file selection",
    );
    dir.run_jj(["squash-range", "--from", "@", "--into", "@-", "copy"])
        .success();
    assert_eq!(show(&dir, "@-", "file"), "a\nb\nc\nd\n");
    assert_eq!(show(&dir, "@", "file"), "a\nb\nc\nD\n");
}

#[test]
fn test_non_utf8_file_moves_without_reencoding() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    dir.write_file("file", [0xff, 0xfe, 0]);
    dir.run_jj(["describe", "-m", "base"]).success();
    dir.run_jj(["new", "-m", "source"]).success();
    dir.write_file("file", [0xff, 0xfe, 1]);
    dir.run_jj(["squash-range", "--from", "@", "--into", "@-", "file"])
        .success();
    assert!(dir.run_jj(["diff", "--git"]).success().stdout.is_empty());
    assert_eq!(dir.read_file("file"), &[0xff, 0xfe, 1][..]);
    let output = env
        .new_jj_cmd()
        .current_dir(dir.root())
        .args(["file", "show", "-r", "@-", "file"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, [0xff, 0xfe, 1]);
}

fn write_json(env: &TestEnvironment, value: &serde_json::Value) -> String {
    let path = env.env_root().join("selection.json");
    std::fs::write(&path, serde_json::to_vec(value).unwrap()).unwrap();
    path.to_str().unwrap().to_owned()
}

#[test]
fn test_json_batch_one_operation_in_both_directions() {
    for forward in [false, true] {
        let env = TestEnvironment::default();
        env.run_jj_in(".", ["init", "repo"]).success();
        let dir = env.work_dir("repo");
        for (index, content) in [
            "a\nkeep\nb\nkeep\nc\n",
            "A\nkeep\nb\nkeep\nc\n",
            "A\nkeep\nB\nkeep\nC\n",
            "A\nkeep\nB\nkeep\nC\n",
        ]
        .iter()
        .enumerate()
        {
            if index > 0 {
                dir.run_jj(["new"]).success();
            }

            dir.write_file("file", content);
            dir.write_file(
                "other",
                if index < 2 {
                    "one\nkeep\ntwo\n"
                } else {
                    "ONE\nkeep\nTWO\n"
                },
            );
            dir.write_file("binary", if index < 2 { b"\0old" } else { b"\0new" });
            dir.run_jj(["describe", "-m", &format!("commit {index}")])
                .success();
        }

        let path = write_json(
            &env,
            &serde_json::json!({
                "from": "@--::@-", "into": if forward { "@" } else { "@---" },
                "files": [
                    {"path": "file", "ranges": [{"begin": 1, "end": 1}, {"begin": 5, "end": 5}]},
                    {"path": "other", "ranges": [{"begin": 1, "end": 1, "side": "original"}, {"begin": 3, "end": 3}]},
                    {"path": "binary"}
                ]
            }),
        );
        let before = graph(&dir, "commit_id ++ '\n'");
        let identities = graph(&dir, "change_id ++ description ++ '\n'");
        let before_ops = operations(&dir);
        dir.run_jj(["squash-range", "--json-file", &path]).success();
        assert_eq!(
            operations(&dir).lines().count(),
            before_ops.lines().count() + 1
        );
        assert_eq!(graph(&dir, "change_id ++ description ++ '\n'"), identities);
        assert_eq!(show(&dir, "@", "file"), "A\nkeep\nB\nkeep\nC\n");
        assert_eq!(show(&dir, "@", "other"), "ONE\nkeep\nTWO\n");
        if forward {
            assert_eq!(show(&dir, "@-", "file"), "a\nkeep\nB\nkeep\nc\n");
            assert_eq!(show(&dir, "@-", "other"), "one\nkeep\ntwo\n");
            assert_eq!(show(&dir, "@-", "binary"), "\0old");
        } else {
            assert_eq!(show(&dir, "@---", "file"), "A\nkeep\nb\nkeep\nC\n");
            assert_eq!(show(&dir, "@---", "other"), "ONE\nkeep\nTWO\n");
            assert_eq!(show(&dir, "@---", "binary"), "\0new");
        }

        let after = graph(&dir, "commit_id ++ '\n'");
        dir.run_jj(["undo"]).success();
        assert_eq!(graph(&dir, "commit_id ++ '\n'"), before);
        dir.run_jj(["redo"]).success();
        assert_eq!(graph(&dir, "commit_id ++ '\n'"), after);
    }
}

#[test]
fn test_json_invalid_batch_is_not_published() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(
        &dir,
        &[("base", "a\nkeep\nb\n"), ("source", "A\nkeep\nB\n")],
    );
    for (files, message) in [
        (serde_json::json!([]), "at least one file"),
        (
            serde_json::json!([{"path":"file","ranges":[]}]),
            "Empty ranges",
        ),
        (
            serde_json::json!([{"path":"file","ranges":null}]),
            "invalid type",
        ),
        (
            serde_json::json!([{"path":"file"},{"path":"./file"}]),
            "only once",
        ),
        (
            serde_json::json!([{"path":"file"},{"path":"missing"}]),
            "missing",
        ),
        (
            serde_json::json!([{"path":"file","ranges":[{"begin":1,"end":1},{"begin":2,"end":2}]}]),
            "Range 2",
        ),
        (
            serde_json::json!([{"path":"file","ranges":[{"begin":1,"end":1},{"begin":4,"end":4}]}]),
            "Range 2",
        ),
        (
            serde_json::json!([{"path":"file","ranges":[{"begin":0,"end":1}]}]),
            "1 <= begin <= end",
        ),
        (
            serde_json::json!([{"path":"file","ranges":[{"begin":2,"end":1}]}]),
            "1 <= begin <= end",
        ),
        (
            serde_json::json!([{"path":"file","ranges":[{"begin":1}]}]),
            "missing field",
        ),
        (
            serde_json::json!([{"path":"file","ranges":[{"begin":1,"end":1,"side":"invalid"}]}]),
            "unknown variant",
        ),
        (
            serde_json::json!([{"path":"file","range":[]}]),
            "unknown field",
        ),
        (
            serde_json::json!([{"path":".kk/repo"}]),
            "excluding repository metadata",
        ),
    ] {
        let path = write_json(
            &env,
            &serde_json::json!({"from":"@","into":"@-","files":files}),
        );
        assert_rejected(&dir, &["squash-range", "--json-file", &path], message);
    }

    for value in [
        serde_json::json!({}),
        serde_json::json!({"from":"@","into":"@-","files":[],"extra":true}),
    ] {
        let path = write_json(&env, &value);
        assert_rejected(&dir, &["squash-range", "--json-file", &path], "field");
    }

    let path = env.env_root().join("malformed.json");
    std::fs::write(&path, "{").unwrap();
    assert_rejected(
        &dir,
        &["squash-range", "--json-file", path.to_str().unwrap()],
        "malformed.json",
    );
    assert_rejected(
        &dir,
        &["squash-range", "--json-file", "missing.json"],
        "missing.json",
    );
    for extra in [
        vec!["--from", "@"],
        vec!["--into", "@-"],
        vec!["file"],
        vec!["--begin", "1", "--end", "1"],
        vec!["--side", "modified"],
    ] {
        let mut args = vec!["squash-range", "--json-file", "missing.json"];
        args.extend(extra);
        assert_rejected(&dir, &args, "cannot be used with");
    }
}

#[test]
fn test_json_paths_are_relative_to_invocation_directory() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    dir.write_file("sub/file", "old\n");
    dir.run_jj(["new"]).success();
    dir.write_file("sub/file", "new\n");
    dir.run_jj(["status"]).success();
    write_json(
        &env,
        &serde_json::json!({"from":"@","into":"@-","files":[{"path":"file"}]}),
    );
    env.run_jj_in(
        "repo/sub",
        ["squash-range", "--json-file", "../../selection.json"],
    )
    .success();
    assert_eq!(show(&dir, "@-", "sub/file"), "new\n");
}

#[test]
fn test_json_forward_batch_propagates_through_intermediate_commit() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    dir.write_file("file", "a\nkeep\n");
    dir.write_file("other", "b\nkeep\n");
    dir.run_jj(["new"]).success();
    dir.write_file("file", "A\nkeep\n");
    dir.write_file("other", "B\nkeep\n");
    dir.run_jj(["new"]).success();
    dir.write_file("file", "A\nkeep\nlater\n");
    dir.write_file("other", "B\nkeep\nlater\n");
    dir.run_jj(["new"]).success();
    let path = write_json(
        &env,
        &serde_json::json!({
            "from": "@--", "into": "@",
            "files": [{"path":"file"}, {"path":"other"}]
        }),
    );
    dir.run_jj(["squash-range", "--json-file", &path]).success();
    assert_eq!(show(&dir, "@--", "file"), "a\nkeep\n");
    assert_eq!(show(&dir, "@--", "other"), "b\nkeep\n");
    assert_eq!(show(&dir, "@-", "file"), "a\nkeep\nlater\n");
    assert_eq!(show(&dir, "@-", "other"), "b\nkeep\nlater\n");
    assert_eq!(show(&dir, "@", "file"), "A\nkeep\nlater\n");
    assert_eq!(show(&dir, "@", "other"), "B\nkeep\nlater\n");
}

#[test]
fn test_partial_selection_traces_historical_rename() {
    for (forward, include_rename) in [(false, true), (false, false), (true, true)] {
        let env = TestEnvironment::default();
        env.run_jj_in(".", ["init", "repo"]).success();
        let dir = env.work_dir("repo");
        history(&dir, &[("base", "a\nkeep\nb\n")]);
        dir.run_jj(["new", "-m", "rename"]).success();
        std::fs::rename(dir.root().join("file"), dir.root().join("renamed")).unwrap();
        dir.run_jj(["new", "-m", "edits"]).success();
        dir.write_file("renamed", "A\nkeep\nB\n");
        dir.run_jj(["new", "-m", "descendant"]).success();
        dir.write_file("renamed", "A\nkeep\nB\nextra\n");
        dir.run_jj(["status"]).success();
        let before = graph(&dir, "commit_id ++ '\n'");
        let before_ops = operations(&dir);
        let path = write_json(
            &env,
            &serde_json::json!({
                "from": if include_rename { "@--::@-" } else { "@-" },
                "into": if forward { "@" } else { "@---" },
                "files": [{"path": "renamed", "ranges": [{"begin": 1, "end": 1}]}]
            }),
        );
        dir.run_jj(["squash-range", "--json-file", &path]).success();
        assert_eq!(
            show(&dir, "@---", "file"),
            if forward {
                "a\nkeep\nb\n"
            } else {
                "A\nkeep\nb\n"
            }
        );
        assert_eq!(
            show(&dir, "@--", "renamed"),
            if forward {
                "a\nkeep\nb\n"
            } else {
                "A\nkeep\nb\n"
            }
        );
        assert_eq!(
            show(&dir, "@-", "renamed"),
            if forward {
                "a\nkeep\nB\n"
            } else {
                "A\nkeep\nB\n"
            }
        );
        assert_eq!(show(&dir, "@", "renamed"), "A\nkeep\nB\nextra\n");
        for (rev, expected) in [
            ("@---", "file\n"),
            ("@--", "renamed\n"),
            ("@-", "renamed\n"),
            ("@", "renamed\n"),
        ] {
            assert_eq!(
                dir.run_jj(["file", "list", "-r", rev])
                    .success()
                    .stdout
                    .raw(),
                expected
            );
        }
        assert_eq!(
            operations(&dir).lines().count(),
            before_ops.lines().count() + 1
        );
        let after = graph(&dir, "commit_id ++ '\n'");
        dir.run_jj(["undo"]).success();
        assert_eq!(graph(&dir, "commit_id ++ '\n'"), before);
        dir.run_jj(["redo"]).success();
        assert_eq!(graph(&dir, "commit_id ++ '\n'"), after);
    }
}

#[test]
fn test_partial_original_selection_through_rename_round_trip() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let dir = env.work_dir("repo");
    history(&dir, &[("base", "a\r\nremove\r\nkeep\r\nb\r\n")]);
    dir.run_jj(["new", "-m", "rename"]).success();
    std::fs::rename(dir.root().join("file"), dir.root().join("temporary")).unwrap();
    dir.run_jj(["new", "-m", "edit"]).success();
    dir.write_file("temporary", "a\r\nkeep\r\nB\r\n");
    dir.run_jj(["new", "-m", "rename back"]).success();
    std::fs::rename(dir.root().join("temporary"), dir.root().join("file")).unwrap();
    dir.run_jj([
        "squash-range",
        "--from",
        "@--::@",
        "--into",
        "@---",
        "file",
        "--side",
        "original",
        "--begin",
        "2",
        "--end",
        "2",
    ])
    .success();
    assert_eq!(show(&dir, "@---", "file"), "a\r\nkeep\r\nb\r\n");
    assert_eq!(show(&dir, "@--", "temporary"), "a\r\nkeep\r\nb\r\n");
    assert_eq!(show(&dir, "@-", "temporary"), "a\r\nkeep\r\nB\r\n");
    assert_eq!(show(&dir, "@", "file"), "a\r\nkeep\r\nB\r\n");
    for (rev, expected) in [
        ("@---", "file\n"),
        ("@--", "temporary\n"),
        ("@-", "temporary\n"),
        ("@", "file\n"),
    ] {
        assert_eq!(
            dir.run_jj(["file", "list", "-r", rev])
                .success()
                .stdout
                .raw(),
            expected
        );
    }
}
