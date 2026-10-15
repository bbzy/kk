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

use test_case::test_case;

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
