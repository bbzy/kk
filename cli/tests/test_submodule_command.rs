// Copyright 2026 The kk Authors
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

fn fixture() -> (TestEnvironment, String, String) {
    let env = TestEnvironment::default();
    let source = testutils::git::init_bare(env.env_root().join("child.git"));
    let id = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"original\n",
        "Initial child",
        &[],
    )
    .commit_id;
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    let url = source.path().to_str().unwrap().to_owned();
    env.run_jj_in(".", ["git", "init", "parent"]).success();
    (env, url, id.to_string())
}

fn current(env: &TestEnvironment, directory: &str) -> String {
    env.run_jj_in(
        directory,
        [
            "log",
            "--ignore-working-copy",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "commit_id",
        ],
    )
    .success()
    .stdout
    .raw()
    .trim()
    .to_owned()
}

#[test]
fn test_add_exact_checkout_and_automatic_snapshot() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent
        .run_jj(["submodule", "add", &url, "deps/child"])
        .success();
    assert_eq!(current(&env, "parent/deps/child"), id);
    assert!(!parent.root().join(".git").exists());
    assert!(!parent.root().join("deps/child/.git").exists());
    for _ in 0..3 {
        parent.run_jj(["status"]).success();
        assert_eq!(current(&env, "parent/deps/child"), id);
    }
    let diff = parent.run_jj(["diff", "--git"]).success();
    assert!(diff.stdout.raw().contains("160000"));
    parent.run_jj(["new"]).success();
    std::fs::write(parent.root().join("deps/child/file"), "changed\n").unwrap();
    parent.run_jj(["status"]).success();
    let changed = current(&env, "parent/deps/child");
    assert_ne!(changed, id);
    let diff = parent.run_jj(["diff", "--git"]).success();
    assert!(diff.stdout.raw().contains(&changed));
    let files = parent.run_jj(["file", "list"]).success();
    assert!(files.stdout.raw().contains("deps/child\n"));
    assert!(!files.stdout.raw().contains("deps/child/file"));

    // A parent checkout must not import the stale child's revision back into its gitlink.
    parent.run_jj(["new", "@-"]).success();
    parent.run_jj(["status"]).success();
    let status = parent.run_jj(["submodule", "status"]).success();
    assert!(
        status
            .stdout
            .raw()
            .contains(&format!("needs-update deps/child {id} {changed}"))
    );
    let failed = parent.run_jj(["submodule", "update"]);
    assert!(failed.stderr.raw().contains("unpublished"));
    assert_eq!(
        std::fs::read_to_string(parent.root().join("deps/child/file")).unwrap(),
        "changed\n"
    );
}

#[test]
fn test_remove_protects_work_and_removes_clean_clone() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    std::fs::write(parent.root().join("child/local"), "local\n").unwrap();
    let failed = parent.run_jj([
        "--config=snapshot.auto-track='none()'",
        "submodule",
        "remove",
        "child",
    ]);
    assert!(failed.stderr.raw().contains("untracked or ignored"));
    assert!(parent.root().join("child/local").exists());
    assert!(
        std::fs::read_to_string(parent.root().join(".gitmodules"))
            .unwrap()
            .contains("child")
    );
    std::fs::remove_file(parent.root().join("child/local")).unwrap();
    parent.run_jj(["submodule", "remove", "child"]).success();
    assert!(!parent.root().join("child").exists());
    assert!(
        parent
            .run_jj(["submodule", "status"])
            .success()
            .stdout
            .raw()
            .is_empty()
    );
}

#[test]
fn test_clone_init_update_and_git_roundtrip() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["describe", "-m", "Add child"]).success();
    parent.run_jj(["bookmark", "create", "main"]).success();
    parent.run_jj(["git", "export"]).success();
    let backing = parent
        .run_jj(["git", "root"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    let source = gix::open(&backing).unwrap();
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    env.run_jj_in(".", ["git", "clone", &backing, "clone"])
        .success();
    let cloned = env.work_dir("clone");
    assert!(!cloned.root().join("child/.jj").exists());
    assert!(
        cloned
            .run_jj(["submodule", "status"])
            .success()
            .stdout
            .raw()
            .starts_with("uninitialized")
    );
    cloned.run_jj(["submodule", "init"]).success();
    assert!(!cloned.root().join("child/.jj").exists());
    cloned.run_jj(["submodule", "update"]).success();
    assert_eq!(current(&env, "clone/child"), id);
    assert_eq!(
        std::fs::read_to_string(cloned.root().join("child/file")).unwrap(),
        "original\n"
    );
    let revision = current(&env, "clone");
    cloned.run_jj(["submodule", "update"]).success();
    cloned.run_jj(["status"]).success();
    assert_eq!(current(&env, "clone"), revision);
}

#[test]
fn test_rejects_existing_git_and_unsafe_paths() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    let git_child = parent.root().join("git-child");
    testutils::git::init(&git_child);
    let failed = parent.run_jj(["submodule", "add", &url, "git-child"]);
    assert!(failed.stderr.raw().contains("migrate"));
    assert!(git_child.join(".git").exists());
    assert!(!parent.root().join(".gitmodules").exists());
    let failed = parent.run_jj(["submodule", "add", &url, "../outside"]);
    assert!(!failed.stderr.raw().is_empty());
    assert!(!env.env_root().join("outside").exists());
}

#[test]
fn test_retains_mutable_gitlinks_across_child_gc() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    std::fs::write(parent.root().join("child/file"), "one\n").unwrap();
    parent.run_jj(["status"]).success();
    let old = current(&env, "parent/child");
    parent.run_jj(["new"]).success();
    std::fs::write(parent.root().join("child/file"), "two\n").unwrap();
    parent.run_jj(["status"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["util", "gc", "--expire", "now"]).success();
    let backing = child
        .run_jj(["git", "root"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    let repo = gix::open(backing).unwrap();
    assert!(
        repo.find_object(gix::ObjectId::from_hex(old.as_bytes()).unwrap())
            .is_ok()
    );
    assert!(
        repo.find_reference(&format!("refs/jj/submodules/{old}"))
            .is_ok()
    );
}

#[test]
fn test_workspace_isolation_sparse_and_readonly_snapshot() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../sibling"])
        .success();
    let sibling = env.work_dir("sibling");
    assert!(
        sibling
            .run_jj(["submodule", "status"])
            .success()
            .stdout
            .raw()
            .starts_with("uninitialized")
    );
    sibling.run_jj(["submodule", "update"]).success();
    let sibling_child = current(&env, "sibling/child");
    std::fs::write(parent.root().join("child/file"), "changed\n").unwrap();
    let parent_child = current(&env, "parent/child");
    parent.run_jj(["status", "--ignore-working-copy"]).success();
    assert_eq!(current(&env, "parent/child"), parent_child);
    sibling.run_jj(["status"]).success();
    assert_eq!(current(&env, "sibling/child"), sibling_child);
    parent.run_jj(["status"]).success();
    assert_ne!(current(&env, "parent/child"), parent_child);
    sibling.run_jj(["workspace", "update-stale"]).success();
    sibling
        .run_jj(["sparse", "set", "--clear", "--add", ".gitmodules"])
        .success();
    let update = sibling.run_jj(["submodule", "update"]).success();
    assert!(update.stderr.raw().contains("sparse-excluded"));
    parent.run_jj(["workspace", "forget", "default"]).success();
    parent.run_jj(["status"]).success();
}

#[test]
fn test_failed_add_leaves_declarations_unchanged_and_can_retry() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    let missing = env.env_root().join("missing.git");
    let failed = parent.run_jj(["submodule", "add", missing.to_str().unwrap(), "child"]);
    assert!(!failed.stderr.raw().is_empty());
    assert!(!parent.root().join(".gitmodules").exists());
    assert!(!parent.root().join("child/.jj").exists());
    parent.run_jj(["submodule", "add", &url, "child"]).success();
}

#[test]
fn test_child_conflicts_are_reported_and_protected() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new", &id]).success();
    std::fs::write(child.root().join("file"), "left\n").unwrap();
    child.run_jj(["describe", "-m", "Left"]).success();
    let left = current(&env, "parent/child");
    child.run_jj(["new", &id]).success();
    std::fs::write(child.root().join("file"), "right\n").unwrap();
    child.run_jj(["describe", "-m", "Right"]).success();
    let right = current(&env, "parent/child");
    child.run_jj(["new", &left, &right]).success();
    assert!(
        parent
            .run_jj(["submodule", "status"])
            .success()
            .stdout
            .raw()
            .starts_with("conflicted child ")
    );
    let result = parent.run_jj(["submodule", "remove", "child"]);
    assert!(result.stderr.raw().contains("conflicts"));
    assert!(child.root().join(".jj").is_dir());
}

#[test]
fn test_update_can_switch_back_after_child_work_is_published() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["new"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new", &id]).success();
    std::fs::write(child.root().join("file"), "published\n").unwrap();
    child
        .run_jj(["describe", "-m", "Published child work"])
        .success();
    child.run_jj(["bookmark", "create", "topic"]).success();
    child
        .run_jj(["git", "push", "--bookmark", "topic"])
        .success();
    parent.run_jj(["status"]).success();
    parent.run_jj(["new", "@-"]).success();
    parent.run_jj(["submodule", "update"]).success();
    assert_eq!(current(&env, "parent/child"), id);
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "original\n"
    );
    child.run_jj(["log", "-r", "topic"]).success();
}

#[test]
fn test_update_fetches_pin_after_remote_history_is_rewritten() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let source = gix::open(&url).unwrap();
    let new_child = testutils::git::add_commit(
        &source,
        "refs/heads/rewrite",
        "file",
        b"rewritten\n",
        "New root",
        &[],
    )
    .commit_id;
    source
        .reference(
            "refs/heads/main",
            new_child,
            gix::refs::transaction::PreviousValue::Any,
            "rewrite branch",
        )
        .unwrap();
    let backing = parent
        .run_jj(["git", "root"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    let repo = gix::open(backing).unwrap();
    let old_parent = gix::ObjectId::from_hex(current(&env, "parent").as_bytes()).unwrap();
    let mut tree = repo
        .find_commit(old_parent)
        .unwrap()
        .tree()
        .unwrap()
        .edit()
        .unwrap();
    tree.upsert("child", gix::object::tree::EntryKind::Commit, new_child)
        .unwrap();
    let tree_id = tree.write().unwrap().detach();
    testutils::git::write_commit(
        &repo,
        "refs/heads/updated",
        tree_id,
        "Update pinned child",
        &[old_parent],
    );
    parent.run_jj(["git", "import"]).success();
    parent.run_jj(["new", "updated"]).success();
    parent.run_jj(["submodule", "update"]).success();
    assert_eq!(current(&env, "parent/child"), new_child.to_string());
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/file")).unwrap(),
        "rewritten\n"
    );
}

#[test]
fn test_remove_protects_contents_of_undeclared_gitlinks() {
    let (env, url, id) = fixture();
    let source = gix::open(&url).unwrap();
    let id = gix::ObjectId::from_hex(id.as_bytes()).unwrap();
    let mut tree = source
        .find_commit(id)
        .unwrap()
        .tree()
        .unwrap()
        .edit()
        .unwrap();
    tree.upsert("orphan", gix::object::tree::EntryKind::Commit, id)
        .unwrap();
    let tree_id = tree.write().unwrap().detach();
    testutils::git::write_commit(
        &source,
        "refs/heads/main",
        tree_id,
        "Legacy gitlink without declaration",
        &[id],
    );
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let local = parent.root().join("child/orphan/local");
    std::fs::write(&local, "local work\n").unwrap();
    let result = parent.run_jj(["submodule", "remove", "child"]);
    assert!(result.stderr.raw().contains("untracked or ignored"));
    assert_eq!(std::fs::read_to_string(local).unwrap(), "local work\n");
    assert!(parent.root().join("child/.jj").is_dir());
}
