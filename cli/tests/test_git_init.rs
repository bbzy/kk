// Copyright 2024 The Jujutsu Authors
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

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use test_case::test_case;

use crate::common::TestEnvironment;

fn read_state(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn visit(root: &Path, dir: &Path, state: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap().to_owned();
            if entry.file_type().unwrap().is_dir() {
                state.insert(relative, None);
                visit(root, &path, state);
            } else if let Some(database) = crate::common::owner_metadata::database_for_file(&path) {
                if path == database {
                    state.insert(
                        relative,
                        Some(crate::common::owner_metadata::database_state(&database)),
                    );
                }
            } else {
                state.insert(relative, Some(fs::read(path).unwrap()));
            }
        }
    }

    let mut state = BTreeMap::new();
    visit(root, root, &mut state);
    state
}

#[test_case("sha1")]
#[test_case("sha256")]
fn test_git_init_internal(object_hash: &str) {
    let test_env = TestEnvironment::default();
    test_env
        .run_jj_in(".", ["init", "--object-hash", object_hash, "repo"])
        .success();
    let work_dir = test_env.work_dir("repo");
    let git_path = work_dir.root().join(".kk/repo/store/git");
    assert!(gix::open(&git_path).unwrap().is_bare());
    assert!(!work_dir.root().join(".git").exists());
    assert_eq!(
        fs::read_to_string(work_dir.root().join(".kk/repo/store/git_target")).unwrap(),
        "git"
    );
    assert_eq!(work_dir.git_dir(), git_path);
}

#[test_case("true")]
#[test_case("false")]
#[test_case("'invalid'")]
fn test_git_init_ignores_stale_colocation_setting(value: &str) {
    let test_env = TestEnvironment::default();
    test_env.add_config(format!("git.colocate = {value}"));
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    assert!(!work_dir.root().join(".git").exists());
    assert!(
        gix::open(work_dir.root().join(".kk/repo/store/git"))
            .unwrap()
            .is_bare()
    );
}

#[test_case(false; "directory")]
#[test_case(true; "worktree file")]
fn test_git_init_preserves_git_entry(is_file: bool) {
    let test_env = TestEnvironment::default();
    let work_dir = test_env.work_dir("repo");
    fs::create_dir_all(work_dir.root()).unwrap();
    if is_file {
        work_dir.write_file(".git", "gitdir: /unused/worktree");
    } else {
        work_dir.create_dir(".git");
        work_dir.write_file(".git/HEAD", "ref: refs/heads/main");
    }

    work_dir.write_file("file", "keep this file");
    let before = read_state(work_dir.root());
    work_dir.run_jj(["init"]).success();
    let after = read_state(work_dir.root());
    for (path, value) in before {
        assert_eq!(after.get(&path), Some(&value));
    }
    assert_eq!(
        fs::read_to_string(work_dir.root().join("file")).unwrap(),
        "keep this file"
    );
}

#[test]
fn test_git_init_does_not_inherit_parent_git_worktree() {
    let test_env = TestEnvironment::default();
    let parent = test_env.work_dir("parent");
    testutils::git::init(parent.root());
    parent.run_jj(["init", "child"]).success();
    assert!(!parent.root().join("child/.git").exists());
    assert!(parent.root().join(".git").exists());
}

#[test]
fn test_removed_git_layout_controls_are_rejected() {
    let test_env = TestEnvironment::default();
    for args in [
        vec!["init", "--colocate", "repo"],
        vec!["init", "--no-colocate", "repo"],
        vec!["init", "--git-repo=.", "repo"],
        vec!["clone", "--colocate", "source", "repo"],
        vec!["clone", "--no-colocate", "source", "repo"],
        vec!["git", "colocation", "status"],
    ] {
        let output = test_env.run_jj_in(".", args);
        assert_eq!(output.status.code(), Some(2));
        assert!(!test_env.env_root().join("repo").exists());
    }

    for args in [vec!["init"], vec!["clone"]] {
        let args: Vec<_> = args.into_iter().chain(["--help"]).collect();
        let output = test_env.run_jj_in(".", args).success();
        assert!(!output.stdout.raw().contains("--colocate"));
        assert!(!output.stdout.raw().contains("--no-colocate"));
        assert!(!output.stdout.raw().contains("--git-repo"));
        assert!(!output.stdout.raw().contains("colocation"));
    }
}

#[test_case(false; "bare external")]
#[test_case(true; "colocated")]
fn test_legacy_git_layout_is_rejected_without_changes(colocated: bool) {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    let old_git_path = work_dir.root().join(".kk/repo/store/git");
    let target = if colocated {
        work_dir.root().join(".git")
    } else {
        test_env.env_root().join("external.git")
    };
    fs::rename(old_git_path, &target).unwrap();
    if colocated {
        let output = std::process::Command::new("git")
            .arg("--git-dir")
            .arg(&target)
            .args(["config", "core.bare", "false"])
            .output()
            .unwrap();
        assert!(output.status.success());
    }

    work_dir.write_file(".kk/repo/store/git_target", target.to_str().unwrap());
    work_dir.write_file("file", "keep pending changes");
    let operation = work_dir.current_operation_id();
    let before = read_state(test_env.env_root());
    for flags in [
        vec![],
        vec!["--ignore-working-copy"],
        vec!["--at-op", operation.as_str()],
    ] {
        let args: Vec<_> = flags.into_iter().chain(["status"]).collect();
        let output = work_dir.run_jj(args);
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stderr.raw().contains("kk"));
        assert!(
            output.stderr.raw().contains("unsupported")
                || output.stderr.raw().contains("does not support")
        );
        assert_eq!(read_state(test_env.env_root()), before);
    }
}

#[test]
fn test_internal_store_with_git_worktree_file_is_rejected() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    work_dir.write_file(".git", "gitdir: .kk/repo/store/git");
    let before = read_state(work_dir.root());
    let output = work_dir.run_jj(["status", "--ignore-working-copy"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.raw().contains("does not support"));
    assert_eq!(read_state(work_dir.root()), before);
}

#[test]
fn test_internal_store_must_remain_bare() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    let git_path = work_dir.root().join(".kk/repo/store/git");
    let output = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(git_path)
        .args(["config", "core.bare", "false"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let before = read_state(work_dir.root());
    let output = work_dir.run_jj(["status"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.raw().contains("unsupported"));
    assert_eq!(read_state(work_dir.root()), before);
}

#[test]
fn test_local_git_references_are_ignored() {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work_dir = test_env.work_dir("repo");
    work_dir
        .run_jj(["bookmark", "create", "-r@", "main"])
        .success();
    let git = gix::open(work_dir.root().join(".kk/repo/store/git")).unwrap();
    assert!(git.try_find_reference("refs/heads/main").unwrap().is_none());
    work_dir.publish_git_refs();
    let oid = git
        .find_reference("refs/heads/main")
        .unwrap()
        .into_fully_peeled_id()
        .unwrap()
        .detach();
    git.reference(
        "refs/heads/from-git",
        oid,
        gix::refs::transaction::PreviousValue::Any,
        "test",
    )
    .unwrap();
    assert!(
        !work_dir
            .run_jj(["bookmark", "list"])
            .success()
            .stdout
            .raw()
            .contains("from-git")
    );
    work_dir.run_jj(["status"]).success();
    assert!(
        !work_dir
            .run_jj(["bookmark", "list"])
            .success()
            .stdout
            .raw()
            .contains("from-git")
    );
}
