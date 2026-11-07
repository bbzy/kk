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

use test_case::test_case;

use crate::common::TestEnvironment;

#[test]
fn test_metadata_layout_submodule_cache_and_descendants() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    assert!(child.root().join(".kk/repo").is_file());
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    assert!(child.root().join("nested/.kk/repo").is_file());
    assert!(!child.root().join("nested/.jj").exists());
    child.write_file("scratch", "retained local work\n");
    parent.run_jj(["submodule", "unload", "child"]).success();
    let cache = jj_lib::submodule::working_copy_cache_path(
        parent.root(),
        &jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap(),
    )
    .unwrap();
    assert!(cache.join(".kk").is_dir());
    assert_eq!(
        std::fs::read_to_string(cache.join("scratch")).unwrap(),
        "retained local work\n"
    );
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    assert!(child.root().join(".kk").is_dir());
    assert_eq!(
        std::fs::read_to_string(child.root().join("scratch")).unwrap(),
        "retained local work\n"
    );
    parent.run_jj(["status"]).success();
    assert!(parent.root().join(".kk").is_dir());
}

#[test_case(false; "live child")]
#[test_case(true; "cached child")]
fn test_metadata_layout_rejects_jj_submodule_without_losing_work(cached: bool) {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    let repository = stored_repository(&env, "parent/child");
    child.write_file("scratch", "retained local work\n");
    let root = if cached {
        parent.run_jj(["submodule", "unload", "child"]).success();
        jj_lib::submodule::working_copy_cache_path(
            parent.root(),
            &jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap(),
        )
        .unwrap()
    } else {
        child.root().to_owned()
    };
    std::fs::rename(root.join(".kk"), root.join(".jj")).unwrap();

    for command in ["load", "unload", "remove"] {
        let output = parent.run_jj(["submodule", command, "child"]);
        if cached && command == "unload" {
            assert!(output.status.success(), "{output}");
        } else {
            assert!(!output.status.success(), "{output}");
        }

        assert!(root.join(".jj").is_dir());
        assert!(!root.join(".kk").exists());
        assert!(repository.is_dir());
        assert_eq!(
            std::fs::read_to_string(root.join("scratch")).unwrap(),
            "retained local work\n"
        );
    }
}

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
    env.run_jj_in(".", ["init", "parent"]).success();
    (env, url, id.to_string())
}

#[test]
fn test_submodule_load_after_clearing_storage_creates_new_layout() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    let legacy_store = parent.root().join(".kk/repo/submodule_store");
    assert!(!legacy_store.exists());
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let before = current(&env, "parent");
    parent.run_jj(["submodule", "unload", "child"]).success();

    std::fs::create_dir_all(&legacy_store).unwrap();
    std::fs::write(legacy_store.join("type"), "obsolete").unwrap();
    parent.run_jj(["status"]).success();
    std::fs::remove_dir_all(&legacy_store).unwrap();
    std::fs::remove_dir_all(parent.root().join(".kk/repo/submodules")).unwrap();

    parent.run_jj(["submodule", "load", "child"]).success();
    assert!(!legacy_store.exists());
    assert_eq!(current(&env, "parent"), before);
    assert_eq!(
        std::fs::read_to_string(parent.root().join(".kk/repo/submodules/format")).unwrap(),
        "shared-v1\n"
    );
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/file")).unwrap(),
        "original\n"
    );
    assert!(stored_repository(&env, "parent/child").is_dir());
}

#[test]
fn test_gc_collects_removed_submodule_only_after_owner_history_is_discarded() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let repository = stored_repository(&env, "parent/child");
    parent.run_jj(["submodule", "remove", "child"]).success();
    parent.run_jj(["util", "gc"]).success();
    assert!(
        repository.exists(),
        "old owner operations protect the child"
    );
    parent.run_jj(["new"]).success();
    parent.run_jj(["op", "abandon", "..@-"]).success();
    parent.run_jj(["util", "gc"]).success();
    assert!(!repository.exists());
    // A fresh load must not reuse the collected binding's checkout metadata.
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    assert!(env.work_dir("parent/child").root().join(".kk").is_dir());
}

#[test_case(false; "loaded")]
#[test_case(true; "cached")]
fn test_gc_recurses_without_removing_submodule_work(cached: bool) {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.write_file("local", "keep local work");
    child.run_jj(["status"]).success();
    let repository = stored_repository(&env, "parent/child");
    let oid = "a".repeat(64);
    let orphan = child.git_dir().join("lfs/objects/aa/aa").join(&oid);
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(&orphan, "orphaned payload").unwrap();
    let root = if cached {
        parent.run_jj(["submodule", "unload", "child"]).success();
        jj_lib::submodule::working_copy_cache_path(
            parent.root(),
            &jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap(),
        )
        .unwrap()
    } else {
        child.root().to_owned()
    };
    parent.run_jj(["util", "gc"]).success();
    assert!(repository.exists());
    assert!(!orphan.exists(), "child LFS cache must be collected too");
    assert_eq!(
        std::fs::read_to_string(root.join("local")).unwrap(),
        "keep local work"
    );
    parent.run_jj(["submodule", "load", "child"]).success();
    assert_eq!(
        std::fs::read_to_string(child.root().join("local")).unwrap(),
        "keep local work"
    );
}

#[test]
fn test_gc_retains_unpublished_history_in_detached_submodule() {
    let (env, url, published) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    let repository = stored_repository(&env, "parent/child");
    child
        .run_jj(["workspace", "add", "../../unpublished"])
        .success();
    let other = env.work_dir("unpublished");
    other.write_file("secret", "unpublished work");
    other.run_jj(["commit", "-m", "local work"]).success();
    child
        .run_jj(["workspace", "forget", "unpublished"])
        .success();
    std::fs::remove_dir_all(other.root()).unwrap();
    child
        .run_jj(["--ignore-immutable", "edit", &published])
        .success();
    parent.run_jj(["submodule", "remove", "child"]).success();
    parent.run_jj(["new"]).success();
    parent.run_jj(["op", "abandon", "..@-"]).success();
    parent.run_jj(["util", "gc"]).success();
    assert!(
        repository.exists(),
        "unpublished child history is independent of owner pins"
    );
}

#[test]
fn test_gc_submodule_lock_failure_precedes_payload_deletion() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let repository = stored_repository(&env, "parent/child");
    let lock = std::fs::File::open(repository.join("maintenance.lock")).unwrap();
    lock.lock_shared().unwrap();
    let orphan = parent
        .git_dir()
        .join("lfs/objects/aa/aa")
        .join("a".repeat(64));
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(&orphan, "orphan").unwrap();
    let output = parent.run_jj(["util", "gc"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(orphan.exists());
}

#[test]
fn test_gc_collects_unreferenced_published_submodule_subtree() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    let repository = stored_repository(&env, "parent/child");
    let nested = stored_repository(&env, "parent/child/nested");
    parent.run_jj(["submodule", "remove", "child"]).success();
    parent.run_jj(["new"]).success();
    parent.run_jj(["op", "abandon", "..@-"]).success();
    parent.run_jj(["util", "gc"]).success();
    assert!(!repository.exists());
    assert!(!nested.exists());
}

#[test]
fn test_gc_finishes_partially_deleted_submodule_storage() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let repository = stored_repository(&env, "parent/child");
    let retired = parent
        .root()
        .join(".kk/repo/submodules/gc")
        .join("a".repeat(128));
    std::fs::create_dir_all(retired.join("repo/store")).unwrap();
    std::fs::write(
        retired.join("repo/store/leftover"),
        "partially deleted storage",
    )
    .unwrap();
    parent.run_jj(["util", "gc"]).success();
    assert!(!retired.exists());
    assert!(repository.exists());
}

#[test_case("[submodule \"child\"]\npath = same\nurl = first\n[submodule \"child\"]\npath = same\nurl = second\n"; "duplicate declarations")]
#[test_case("[submodule \"child\"]\npath = same\nurl =\n[submodule \"other\"]\npath = same/nested\n"; "incomplete overlapping declarations")]
#[test_case("[submodule \"child\"\n"; "unreadable declarations")]
fn test_gc_historical_declarations_do_not_block_other_collection(declarations: &str) {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let repository = stored_repository(&env, "parent/child");
    parent.run_jj(["submodule", "remove", "child"]).success();
    parent.create_dir_all("historical");
    parent.write_file("historical/.gitmodules", declarations);
    parent.run_jj(["status"]).success();
    parent.run_jj(["new"]).success();
    parent.run_jj(["op", "abandon", "..@-"]).success();
    let orphan = parent
        .git_dir()
        .join("lfs/objects/aa/aa")
        .join("a".repeat(64));
    std::fs::create_dir_all(orphan.parent().unwrap()).unwrap();
    std::fs::write(&orphan, "orphan").unwrap();
    let output = parent.run_jj(["util", "gc"]).success();
    assert!(!orphan.exists());
    assert!(repository.exists());
    assert!(!output.stderr.raw().contains("Enumerating objects"));
}

fn nested_fixture() -> (TestEnvironment, String, String) {
    let (env, url, leaf) = fixture();
    let source = gix::open(&url).unwrap();
    let leaf_id = gix::ObjectId::from_hex(leaf.as_bytes()).unwrap();
    let declared = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        ".gitmodules",
        format!("[submodule \"nested\"]\npath = nested\nurl = {url}\n").as_bytes(),
        "Declare nested child",
        &[leaf_id],
    )
    .commit_id;
    let mut tree = source
        .find_commit(declared)
        .unwrap()
        .tree()
        .unwrap()
        .edit()
        .unwrap();
    tree.upsert("nested", gix::object::tree::EntryKind::Commit, leaf_id)
        .unwrap();
    let tree_id = tree.write().unwrap().detach();
    testutils::git::write_commit(
        &source,
        "refs/heads/main",
        tree_id,
        "Add nested child",
        &[declared],
    );
    (env, url, leaf)
}

fn stored_repository(env: &TestEnvironment, directory: &str) -> std::path::PathBuf {
    let git = env.work_dir(directory).git_dir().display().to_string();
    std::path::PathBuf::from(git)
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned()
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

fn assert_checkout_state(env: &TestEnvironment, directory: &str, path: &str, id: &str) {
    let parent = env.work_dir(directory);
    let child_directory = format!("{directory}/{path}");
    assert_eq!(current(env, &child_directory), id);
    let states = jj_lib::submodule::SubmoduleStates::load(parent.root()).unwrap();
    let state = &states.modules[path];
    assert_eq!(state.checkout.as_deref(), Some(id));
    assert_eq!(state.recorded.as_deref(), Some(id));
    let change = env
        .run_jj_in(
            &child_directory,
            [
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-r",
                "@",
                "-T",
                "change_id",
            ],
        )
        .success()
        .stdout
        .raw()
        .to_owned();
    assert_eq!(state.observed_change.as_deref(), Some(change.as_str()));
    let before = current(env, directory);
    assert!(
        parent
            .run_jj(["submodule", "list"])
            .success()
            .stdout
            .raw()
            .starts_with("synced ")
    );
    parent.run_jj(["status"]).success();
    assert_eq!(current(env, directory), before);
}

fn fetch_child_objects(env: &TestEnvironment, source: &str, destination: &str, id: &str) {
    let backing = |directory: &str| env.work_dir(directory).git_dir().display().to_string();
    // Transfer fixture objects without changing the destination child's operation or checkout.
    let output = std::process::Command::new("git")
        .args([
            "--git-dir",
            &backing(destination),
            "fetch",
            &backing(source),
            id,
        ])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_parent_snapshots_child_contents_and_observes_all_commit_changes() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent
        .run_jj(["submodule", "add", &url, "deps/child"])
        .success();
    assert_eq!(current(&env, "parent/deps/child"), id);
    assert!(!parent.root().join(".git").exists());
    assert!(!parent.root().join("deps/child/.git").exists());
    parent
        .run_jj(["submodule", "add", &url, "deps/other"])
        .success();
    for _ in 0..3 {
        parent.run_jj(["status"]).success();
        assert_eq!(current(&env, "parent/deps/child"), id);
    }
    let checkout_path = parent.root().join("deps/other/.kk/working_copy/checkout");
    let checkout = std::fs::read(&checkout_path).unwrap();
    std::fs::write(&checkout_path, b"invalid checkout state").unwrap();
    let failed = parent.run_jj(["status"]);
    assert!(!failed.status.success(), "{failed}");
    std::fs::write(&checkout_path, checkout).unwrap();
    parent.run_jj(["status"]).success();
    let state = jj_lib::submodule::SubmoduleStates::load(parent.root()).unwrap();
    let bindings_path = jj_lib::submodule::storage_directory(parent.root())
        .unwrap()
        .join("workspaces")
        .join(state.storage_id.unwrap())
        .join("bindings.toml");
    let bindings = std::fs::read(&bindings_path).unwrap();
    std::fs::write(&bindings_path, b"invalid bindings [").unwrap();
    let failed = parent.run_jj(["status"]);
    assert!(!failed.status.success(), "{failed}");
    std::fs::write(&bindings_path, bindings).unwrap();
    parent.run_jj(["status"]).success();
    let diff = parent.run_jj(["diff", "--git"]).success();
    assert!(diff.stdout.raw().contains("160000"));
    parent.run_jj(["new"]).success();
    std::fs::write(parent.root().join("deps/child/file"), "changed\n").unwrap();
    let before = current(&env, "parent");
    parent.run_jj(["status"]).success();
    let snapshotted = current(&env, "parent/deps/child");
    assert_ne!(snapshotted, id);
    assert_ne!(current(&env, "parent"), before);
    let child = env.work_dir("parent/deps/child");
    assert_eq!(
        child
            .run_jj(["file", "show", "file"])
            .success()
            .stdout
            .raw(),
        "changed\n"
    );
    let before = current(&env, "parent");
    child
        .run_jj(["describe", "--ignore-immutable", "-m", "Same change"])
        .success();
    assert_ne!(current(&env, "parent/deps/child"), id);
    parent.run_jj(["submodule", "list"]).success();
    assert_ne!(current(&env, "parent"), before);
    let described = current(&env, "parent/deps/child");
    assert_ne!(described, snapshotted);
    assert!(
        parent
            .run_jj(["diff", "--git"])
            .success()
            .stdout
            .raw()
            .contains(&described)
    );
    child.run_jj(["new"]).success();
    parent.run_jj(["status"]).success();
    let changed = current(&env, "parent/deps/child");
    assert_ne!(changed, id);
    let diff = parent.run_jj(["diff", "--git"]).success();
    assert!(diff.stdout.raw().contains(&changed));
    let files = parent.run_jj(["file", "list"]).success();
    assert!(files.stdout.raw().contains("deps/child\n"));
    assert!(!files.stdout.raw().contains("deps/child/file"));

    // Owner checkout now aligns the child and resets its observation baseline.
    parent.run_jj(["new", "@-"]).success();
    parent.run_jj(["status"]).success();
    let status = parent.run_jj(["submodule", "list"]).success();
    assert!(status.stdout.raw().starts_with("synced deps/child "));
    let before = current(&env, "parent");
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "parent/deps/child"), id);
    assert_eq!(current(&env, "parent"), before);
    assert_eq!(
        std::fs::read_to_string(parent.root().join("deps/child/file")).unwrap(),
        "original\n"
    );
    child
        .run_jj(["--ignore-working-copy", "log", "-r", &changed])
        .success();
}

#[test]
fn test_list_uses_both_ids_theme_labels_and_color_choice() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let plain = parent
        .run_jj(["submodule", "list", "--color=never"])
        .success();
    let revision = env
        .run_jj_in(
            "parent/child",
            [
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-r",
                "@",
                "-T",
                "format_short_change_id_with_change_offset(self) ++ ' ' ++ \
                 format_short_commit_id(commit_id)",
            ],
        )
        .success()
        .stdout
        .raw()
        .to_owned();
    assert_eq!(
        plain.stdout.raw(),
        format!("synced child {revision} {revision}\n")
    );
    assert!(!plain.stdout.raw().contains('\x1b'));
    let debug = parent
        .run_jj(["submodule", "list", "--color=debug"])
        .success();
    assert!(debug.stdout.raw().contains("submodule status synced"));
    assert!(debug.stdout.raw().contains("submodule path"));
    assert!(debug.stdout.raw().contains("submodule change_id"));
    assert!(debug.stdout.raw().contains("submodule commit_id"));
    assert!(
        debug
            .stdout
            .raw()
            .contains("submodule working_copy change_id")
    );
    assert!(
        debug
            .stdout
            .raw()
            .contains("submodule working_copy commit_id")
    );
    let colored = parent
        .run_jj(["submodule", "list", "--color=always"])
        .success();
    assert!(colored.stdout.raw().contains("\x1b[38;5;2msynced"));
    assert!(colored.stdout.raw().contains("\x1b[1mchild"));
    assert!(colored.stdout.raw().contains("\x1b[38;5;4m"));
    assert!(plain.stdout.raw().contains(&id[..8]));
    assert!(colored.stdout.raw().contains("\x1b[38;5;12m"));
    let custom = parent
        .run_jj([
            "--config=colors.'submodule status synced'='red'",
            "submodule",
            "list",
            "--color=always",
        ])
        .success();
    assert!(custom.stdout.raw().contains("\x1b[38;5;1msynced"));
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
    let repository = stored_repository(&env, "parent/child");
    parent.run_jj(["submodule", "remove", "child"]).success();
    assert!(!parent.root().join("child").exists());
    assert!(repository.exists());
    assert!(
        parent
            .run_jj(["submodule", "list"])
            .success()
            .stdout
            .raw()
            .is_empty()
    );
}

#[test]
fn test_clone_load_and_git_roundtrip() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["describe", "-m", "Add child"]).success();
    parent.run_jj(["bookmark", "create", "main"]).success();
    parent.publish_git_refs();
    let backing = parent.git_dir().display().to_string();
    let source = gix::open(&backing).unwrap();
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    env.run_jj_in(".", ["clone", &backing, "clone"]).success();
    let cloned = env.work_dir("clone");
    assert!(!cloned.root().join("child/.kk").exists());
    assert!(
        cloned
            .run_jj(["submodule", "list"])
            .success()
            .stdout
            .raw()
            .starts_with("uninitialized")
    );
    let init = cloned.run_jj(["submodule", "init"]);
    assert!(init.stderr.raw().contains("unrecognized subcommand"));
    assert!(!cloned.root().join("child/.kk").exists());
    cloned.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "clone/child"), id);
    assert_eq!(
        std::fs::read_to_string(cloned.root().join("child/file")).unwrap(),
        "original\n"
    );
    let revision = current(&env, "clone");
    cloned.run_jj(["submodule", "load"]).success();
    cloned.run_jj(["status"]).success();
    assert_eq!(current(&env, "clone"), revision);
}

#[test]
fn test_submodule_shallow_command_removed() {
    let (env, _, _) = fixture();
    let parent = env.work_dir("parent");
    let output = parent.run_jj(["submodule", "shallow"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(
        !parent
            .run_jj(["submodule", "--help"])
            .success()
            .stdout
            .raw()
            .contains("shallow")
    );
    parent.run_jj(["shallow", "-n"]).success();
}

#[test_case(false, false; "loaded")]
#[test_case(true, false; "cached")]
#[test_case(true, true; "resume cached")]
fn test_submodule_shallow_preserves_pins_and_work(cached: bool, interrupted: bool) {
    let (env, url, old) = fixture();
    env.add_config("[revset-aliases]\n'immutable_heads()' = 'remote_bookmarks()'\n");
    let source = gix::open(&url).unwrap();
    let old = gix::ObjectId::from_hex(old.as_bytes()).unwrap();
    let pin = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"pinned\n",
        "pin",
        &[old],
    )
    .commit_id;
    let middle = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"middle\n",
        "middle",
        &[pin],
    )
    .commit_id;
    let tip = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"tip\n",
        "tip",
        &[middle],
    )
    .commit_id;
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "child", "--revision", &pin.to_string()])
        .success();
    let historical_parent = current(&env, "parent");
    parent.run_jj(["new"]).success();
    parent
        .run_jj(["submodule", "load", "child", "--revision", &tip.to_string()])
        .success();
    let child = env.work_dir("parent/child");
    let git_path = child.git_dir();
    parent.run_jj(["workspace", "add", "../second"]).success();
    let second = env.work_dir("second");
    second.run_jj(["submodule", "load"]).success();
    let second_before = current(&env, "second/child");
    env.work_dir("second/child")
        .write_file("scratch", "other workspace\n");
    child.write_file("scratch", "local work\n");
    if cached {
        parent.run_jj(["submodule", "unload", "child"]).success();
    }

    let before = current(&env, "parent");
    parent
        .run_jj(["shallow", "--before", "2100-01-01", "-n"])
        .success();
    assert!(gix::open(&git_path).unwrap().find_object(old).is_ok());
    assert_eq!(current(&env, "parent"), before);
    if interrupted {
        let failed = parent.run_jj([
            "--config=git.executable-path='missing-git-binary'",
            "shallow",
        ]);
        assert!(!failed.status.success(), "{failed}");
        assert!(
            stored_repository(&env, "second/child")
                .join("shallow-journal")
                .exists()
        );
    }

    parent.run_jj(["shallow"]).success();
    let backing = gix::open(&git_path).unwrap();
    assert!(backing.find_object(old).is_err());
    assert!(backing.find_object(pin).is_ok());
    assert!(backing.find_object(tip).is_ok());
    assert_eq!(current(&env, "parent"), before);
    assert_eq!(child.root().join(".kk").exists(), !cached);
    assert_eq!(current(&env, "second/child"), second_before);
    assert_eq!(
        std::fs::read_to_string(second.root().join("child/scratch")).unwrap(),
        "other workspace\n"
    );
    if cached {
        parent.run_jj(["submodule", "load", "child"]).success();
    }

    assert_eq!(
        std::fs::read_to_string(child.root().join("scratch")).unwrap(),
        "local work\n"
    );
    parent.run_jj(["new", &historical_parent]).success();
    assert_eq!(current(&env, "parent/child"), pin.to_string());
}

#[test]
fn test_submodule_shallow_recursive_cached() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    let output = parent.run_jj(["shallow", "-n"]).success();
    assert!(output.stderr.raw().contains("Submodule child:"));
    assert!(output.stderr.raw().contains("Submodule child/nested:"));
    assert!(!parent.root().join("child/.kk").exists());
    let output = parent.run_jj(["shallow"]).success();
    assert!(output.stderr.raw().contains("Submodule child:"));
    assert!(output.stderr.raw().contains("Submodule child/nested:"));
    assert!(!parent.root().join("child/.kk").exists());
}

#[test]
fn test_load_all_and_recursive() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "load", "--all"]).success();
    for path in ["first", "second"] {
        parent.run_jj(["submodule", "add", &url, path]).success();
    }

    parent.run_jj(["submodule", "unload", "--all"]).success();
    parent.run_jj(["submodule", "load", "--all"]).success();
    for path in ["first", "second"] {
        assert!(parent.root().join(path).join(".kk").is_dir());
        assert!(!parent.root().join(path).join("nested/.kk").exists());
    }

    parent
        .run_jj(["submodule", "load", "--all", "--recursive"])
        .success();
    for path in ["first", "second"] {
        assert!(parent.root().join(path).join("nested/.kk").is_dir());
    }
}

#[test]
fn test_load_all_rejects_paths_and_revision() {
    let (env, _, _) = fixture();
    let parent = env.work_dir("parent");
    for args in [vec!["child"], vec!["--revision", "main"]] {
        let output = parent.run_jj(["submodule", "load", "--all"].into_iter().chain(args));
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stderr.raw().contains("cannot be used with"));
    }
}

#[test]
fn test_unload_requires_paths_or_all() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let missing = parent.run_jj(["submodule", "unload"]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(missing.stderr.raw().contains("<PATH>"));
    let conflict = parent.run_jj(["submodule", "unload", "--all", "child"]);
    assert_eq!(conflict.status.code(), Some(2));
    assert!(conflict.stderr.raw().contains("cannot be used with"));
    assert!(parent.root().join("child/.kk").is_dir());
}

#[test]
fn test_unload_all_preserves_and_restores_multiple_subtrees() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "unload", "--all"]).success();
    for path in ["first", "second", "cached"] {
        parent.run_jj(["submodule", "add", &url, path]).success();
    }

    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    for path in ["first", "second", "cached"] {
        env.work_dir(format!("parent/{path}/nested"))
            .write_file("scratch", "retained nested work\n");
    }

    parent.run_jj(["submodule", "unload", "cached"]).success();
    let before = current(&env, "parent");
    let modules = std::fs::read(parent.root().join(".gitmodules")).unwrap();
    parent.run_jj(["submodule", "unload", "--all"]).success();
    parent.run_jj(["submodule", "unload", "--all"]).success();
    for path in ["first", "second", "cached"] {
        assert_eq!(
            std::fs::read_dir(parent.root().join(path)).unwrap().count(),
            0
        );
    }

    parent.run_jj(["status"]).success();
    assert_eq!(current(&env, "parent"), before);
    assert_eq!(
        std::fs::read(parent.root().join(".gitmodules")).unwrap(),
        modules
    );
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["submodule", "load"]).success();
    for path in ["first", "second", "cached"] {
        assert!(parent.root().join(path).join("nested/.kk").is_dir());
        assert_eq!(
            std::fs::read_to_string(parent.root().join(path).join("nested/scratch")).unwrap(),
            "retained nested work\n"
        );
    }
}

#[test]
fn test_unload_preserves_parent_and_restores_without_remote() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let before = current(&env, "parent");
    let modules = std::fs::read(parent.root().join(".gitmodules")).unwrap();
    let child = env.work_dir("parent/child");
    let operation = child
        .run_jj(["op", "log", "--no-graph", "-T", "id ++ '\n'"])
        .success()
        .stdout
        .raw()
        .to_owned();
    parent.run_jj(["submodule", "unload", "child"]).success();
    assert!(parent.root().join("child").is_dir());
    assert_eq!(
        std::fs::read_dir(parent.root().join("child"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(
        std::fs::read(parent.root().join(".gitmodules")).unwrap(),
        modules
    );
    parent.run_jj(["status"]).success();
    assert_eq!(current(&env, "parent"), before);
    assert!(
        parent
            .run_jj(["submodule", "list"])
            .success()
            .stdout
            .raw()
            .starts_with("unloaded child ")
    );
    parent.run_jj(["submodule", "unload", "child"]).success();
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "parent/child"), id);
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "original\n"
    );
    let after = child
        .run_jj(["op", "log", "--no-graph", "-T", "id ++ '\n'"])
        .success()
        .stdout
        .raw()
        .to_owned();
    for old in operation.lines() {
        assert!(after.contains(old));
    }
}

#[test]
fn test_unload_keeps_unpublished_and_untracked_work() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    std::fs::write(child.root().join("file"), "local draft\n").unwrap();
    std::fs::write(child.root().join("scratch"), "untracked\n").unwrap();
    parent
        .run_jj([
            "--config=snapshot.auto-track='none()'",
            "submodule",
            "unload",
            "child",
        ])
        .success();
    let cache = jj_lib::submodule::working_copy_cache_path(
        parent.root(),
        &jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap(),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(cache.join("scratch")).unwrap(),
        "untracked\n"
    );
    assert!(cache.join(".kk").is_dir());
    assert_eq!(std::fs::read_dir(child.root()).unwrap().count(), 0);
    std::fs::remove_file(cache.join("scratch")).unwrap();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "local draft\n"
    );
    let removal = parent.run_jj(["submodule", "remove", "child"]);
    assert!(removal.stderr.raw().contains("unpublished"));
}

#[test]
fn test_unload_restore_refuses_new_contents_and_remove_handles_cache() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    std::fs::write(parent.root().join("child/local"), "new local file\n").unwrap();
    let update = parent.run_jj(["submodule", "load"]);
    assert!(update.stderr.raw().contains("non-empty directory"));
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/local")).unwrap(),
        "new local file\n"
    );
    std::fs::remove_file(parent.root().join("child/local")).unwrap();
    let cache = jj_lib::submodule::working_copy_cache_path(
        parent.root(),
        &jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap(),
    )
    .unwrap();
    parent.run_jj(["submodule", "remove", "child"]).success();
    assert!(!parent.root().join("child").exists());
    assert!(!cache.exists());
}

#[test]
fn test_remove_protects_unpublished_nested_cache() {
    let (env, url, id) = fixture();
    let source = gix::open(&url).unwrap();
    let original = gix::ObjectId::from_hex(id.as_bytes()).unwrap();
    let modules = format!("[submodule \"nested\"]\npath = nested\nurl = {url}\n");
    let with_modules = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        ".gitmodules",
        modules.as_bytes(),
        "Declare nested child",
        &[original],
    )
    .commit_id;
    let mut tree = source
        .find_commit(with_modules)
        .unwrap()
        .tree()
        .unwrap()
        .edit()
        .unwrap();
    tree.upsert("nested", gix::object::tree::EntryKind::Commit, original)
        .unwrap();
    let tree_id = tree.write().unwrap().detach();
    testutils::git::write_commit(
        &source,
        "refs/heads/main",
        tree_id,
        "Add nested child",
        &[with_modules],
    );
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    let child = env.work_dir("parent/child");
    let nested = env.work_dir("parent/child/nested");
    child.run_jj(["new"]).success();
    nested.run_jj(["new"]).success();
    std::fs::write(nested.root().join("file"), "unpublished nested work\n").unwrap();
    nested.run_jj(["status"]).success();
    child
        .run_jj(["describe", "-m", "Child references nested work"])
        .success();
    child.run_jj(["bookmark", "create", "topic"]).success();
    child.run_jj(["push", "--bookmark", "topic"]).success();
    parent.run_jj(["status"]).success();
    child.run_jj(["submodule", "unload", "nested"]).success();
    let cache = jj_lib::submodule::working_copy_cache_path(
        child.root(),
        &jj_lib::repo_path::RepoPathBuf::from_internal_string("nested").unwrap(),
    )
    .unwrap();
    let removal = parent.run_jj(["submodule", "remove", "child"]);
    assert!(removal.stderr.raw().contains("unpublished"));
    assert!(cache.join(".kk").is_dir());
    assert_eq!(
        std::fs::read_to_string(cache.join("file")).unwrap(),
        "unpublished nested work\n"
    );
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
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_snapshot_preflight_reuses_and_invalidates_leaf_results() {
    let (mut env, url, _) = fixture();
    env.add_env_var("KK_TIMESTAMP", "2001-02-03T04:05:06+07:00");
    env.add_env_var("KK_OP_TIMESTAMP", "2001-02-03T04:05:06+07:00");
    env.add_env_var("KK_RANDOMNESS_SEED", "1");
    env.add_config(
        "fsmonitor.backend = 'watchman'\nfsmonitor.watchman.register-snapshot-trigger = false\n",
    );
    env.add_env_var(
        "KK_LOG",
        "jj_cli::commands::submodule::snapshot=debug,jj_lib::fsmonitor=info",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    let hit = "Reusing unchanged submodule snapshot";
    parent.run_jj(["status"]).success();
    let warm = parent.run_jj(["status"]).success();
    assert!(warm.stderr.raw().contains(hit), "{warm}");
    assert_eq!(
        warm.stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{warm}"
    );

    child.write_file("file", "changed from the parent\n");
    let changed = parent.run_jj(["status"]).success();
    assert!(!changed.stderr.raw().contains(hit), "{changed}");
    assert_eq!(
        changed
            .stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{changed}"
    );
    assert!(
        parent
            .run_jj(["diff", "--git"])
            .success()
            .stdout
            .raw()
            .contains("160000")
    );
    assert!(
        parent
            .run_jj(["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );

    child
        .run_jj(["describe", "-m", "metadata-only rewrite"])
        .success();
    let metadata = parent.run_jj(["status"]).success();
    assert!(!metadata.stderr.raw().contains(hit), "{metadata}");
    assert!(
        parent
            .run_jj(["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );

    let configured = parent
        .run_jj(["--config", "snapshot.max-new-file-size=12345", "status"])
        .success();
    assert!(!configured.stderr.raw().contains(hit), "{configured}");
    parent.run_jj(["status"]).success();
    assert!(
        parent
            .run_jj(["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );

    let external_ignore = env.env_root().join("external-ignore");
    std::fs::write(&external_ignore, "").unwrap();
    assert!(
        std::process::Command::new("git")
            .arg("--git-dir")
            .arg(child.git_dir())
            .args(["config", "core.excludesFile"])
            .arg(&external_ignore)
            .status()
            .unwrap()
            .success()
    );
    parent.run_jj(["status"]).success();
    assert!(
        parent
            .run_jj(["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );
    std::fs::write(&external_ignore, "external-pattern\n").unwrap();
    let ignored_rules = parent.run_jj(["status"]).success();
    assert!(!ignored_rules.stderr.raw().contains(hit), "{ignored_rules}");
    assert!(
        parent
            .run_jj(["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );

    let recrawl = std::process::Command::new("watchman")
        .arg("watch-del")
        .arg(parent.root())
        .output()
        .unwrap();
    assert!(recrawl.status.success());
    let fresh = parent.run_jj(["status"]).success();
    assert!(!fresh.stderr.raw().contains(hit), "{fresh}");
    assert_eq!(
        fresh
            .stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{fresh}"
    );
    assert!(
        parent
            .run_jj(["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );

    std::fs::remove_dir_all(parent.root().join(".kk/repo/submodule-snapshots")).unwrap();
    let cold = parent.run_jj(["status"]).success();
    assert!(!cold.stderr.raw().contains(hit), "{cold}");
    assert!(
        parent
            .run_jj(["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );
    let readonly = parent.run_jj(["--ignore-working-copy", "status"]).success();
    assert!(!readonly.stderr.raw().contains(hit), "{readonly}");
    assert!(
        !readonly.stderr.raw().contains("Querying Watchman"),
        "{readonly}"
    );
    parent.run_jj(["new"]).success();
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "changed from the parent\n"
    );
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_snapshot_preflight_keeps_pending_lfs_and_nested_work() {
    use sha2::Digest as _;

    let (mut env, url, _) = nested_fixture();
    env.add_env_var("KK_TIMESTAMP", "2001-02-03T04:05:06+07:00");
    env.add_env_var("KK_OP_TIMESTAMP", "2001-02-03T04:05:06+07:00");
    env.add_env_var("KK_RANDOMNESS_SEED", "1");
    env.add_config(
        "fsmonitor.backend = 'watchman'\nfsmonitor.watchman.register-snapshot-trigger = false\n",
    );
    env.add_env_var("KK_LOG", "jj_cli::commands::submodule::snapshot=debug");
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    parent.run_jj(["status"]).success();
    parent.run_jj(["status"]).success();
    let leaf = env.work_dir("parent/child/nested");
    leaf.write_file("file", "captured below an unchanged outer module\n");
    parent.run_jj(["status"]).success();
    assert_eq!(
        leaf.run_jj(["--ignore-working-copy", "file", "show", "file"])
            .success()
            .stdout
            .raw(),
        "captured below an unchanged outer module\n"
    );

    leaf.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    let payload = b"payload";
    let oid = format!("{:x}", sha2::Sha256::digest(payload));
    let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 7\n");
    leaf.write_file("missing.bin", &pointer);
    parent.run_jj(["status"]).success();
    let pending = parent.run_jj(["status"]).success();
    assert!(
        !pending
            .stderr
            .raw()
            .contains("Reusing unchanged submodule snapshot"),
        "{pending}"
    );
    assert_eq!(
        std::fs::read_to_string(leaf.root().join("missing.bin")).unwrap(),
        pointer
    );
    // Simulate another workspace/client filling the shared object cache: no
    // working-directory file is edited, so a Watchman-only gate would miss it.
    let object = leaf
        .git_dir()
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(&oid);
    std::fs::create_dir_all(object.parent().unwrap()).unwrap();
    std::fs::write(object, payload).unwrap();
    parent.run_jj(["status"]).success();
    assert_eq!(
        std::fs::read(leaf.root().join("missing.bin")).unwrap(),
        payload
    );
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_snapshot_preflight_reuses_uninitialized_nested_declarations() {
    let (mut env, url, _) = nested_fixture();
    env.add_env_var("KK_TIMESTAMP", "2001-02-03T04:05:06+07:00");
    env.add_env_var("KK_OP_TIMESTAMP", "2001-02-03T04:05:06+07:00");
    env.add_env_var("KK_RANDOMNESS_SEED", "1");
    env.add_config(
        "fsmonitor.backend = 'watchman'\nfsmonitor.watchman.register-snapshot-trigger = false\n",
    );
    env.add_env_var("KK_LOG", "jj_cli::commands::submodule::snapshot=debug");
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    assert!(child.root().join(".gitmodules").is_file());
    assert!(!child.root().join("nested/.kk").exists());
    parent.run_jj(["status"]).success();
    let warm = parent.run_jj(["status"]).success();
    assert!(
        warm.stderr
            .raw()
            .contains("Reusing unchanged submodule snapshot"),
        "{warm}"
    );
    assert!(!child.root().join("nested/.kk").exists());

    child.run_jj(["submodule", "load", "nested"]).success();
    let nested = env.work_dir("parent/child/nested");
    nested.write_file("file", "newly loaded nested work\n");
    parent.run_jj(["status"]).success();
    assert_eq!(
        nested
            .run_jj(["--ignore-working-copy", "file", "show", "file"])
            .success()
            .stdout
            .raw(),
        "newly loaded nested work\n"
    );
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_snapshot_preflight_batches_metadata_and_checkout() {
    let (mut env, url, _) = fixture();
    env.add_env_var("KK_TIMESTAMP", "2001-02-03T04:05:06+07:00");
    env.add_env_var("KK_OP_TIMESTAMP", "2001-02-03T04:05:06+07:00");
    env.add_env_var("KK_RANDOMNESS_SEED", "1");
    env.add_config(
        "fsmonitor.backend = 'watchman'\nfsmonitor.watchman.register-snapshot-trigger = false\n",
    );
    env.add_env_var(
        "KK_LOG",
        "jj_cli::commands::submodule::snapshot=debug,jj_lib::fsmonitor=info",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    parent.run_jj(["submodule", "add", &url, "a"]).success();
    parent.run_jj(["submodule", "add", &url, "b"]).success();
    let child = env.work_dir("parent/a");
    child.run_jj(["new"]).success();
    parent.run_jj(["status"]).success();
    let warm = parent.run_jj(["status"]).success();
    assert_eq!(
        warm.stderr
            .raw()
            .matches("Using shared Watchman connection")
            .count(),
        0,
        "{warm}"
    );
    assert_eq!(
        warm.stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{warm}"
    );
    assert_eq!(
        warm.stderr
            .raw()
            .matches("Unregistering Watchman trigger")
            .count(),
        1,
        "{warm}"
    );
    child
        .run_jj(["describe", "-m", "same tree, new commit ID"])
        .success();
    let metadata = parent.run_jj(["status"]).success();
    assert!(
        metadata
            .stderr
            .raw()
            .contains("Reusing submodule file snapshot after metadata update"),
        "{metadata}"
    );
    assert_eq!(
        metadata
            .stderr
            .raw()
            .matches("Reusing unchanged submodule snapshot")
            .count(),
        1,
        "{metadata}"
    );
    parent.run_jj(["new"]).success();
    child.write_file("file", "retained before moving to the old pin\n");
    parent.run_jj(["status"]).success();
    let captured = child
        .run_jj([
            "--ignore-working-copy",
            "log",
            "-r",
            "@",
            "--no-graph",
            "-T",
            "commit_id",
        ])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    let checkout = parent.run_jj(["edit", "@-"]).success();
    assert!(
        checkout
            .stderr
            .raw()
            .contains("Reusing saved submodule snapshot before checkout"),
        "{checkout}"
    );
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "original\n"
    );
    assert_eq!(
        child
            .run_jj([
                "--ignore-working-copy",
                "file",
                "show",
                "-r",
                &captured,
                "file"
            ])
            .success()
            .stdout
            .raw(),
        "retained before moving to the old pin\n"
    );
}

#[test]
fn test_parent_snapshot_resolves_urls_only_for_loaded_included_children() {
    for mode in ["unloaded", "sparse", "loaded"] {
        let (env, url, _) = fixture();
        let parent = env.work_dir("parent");
        parent.run_jj(["submodule", "add", &url, "child"]).success();
        parent.run_jj(["remote", "add", "origin", &url]).success();
        match mode {
            "unloaded" => {
                parent.run_jj(["submodule", "unload", "child"]).success();
            }
            "sparse" => {
                parent
                    .run_jj(["sparse", "set", "--clear", "--add", ".gitmodules"])
                    .success();
            }
            _ => {}
        }
        let relative = "../".repeat(1000);
        parent.write_file(
            ".gitmodules",
            format!("[submodule \"child\"]\npath=child\nurl={relative}child.git\n"),
        );
        let output = parent.run_jj(["status"]);
        if mode == "loaded" {
            assert!(!output.status.success(), "{output}");
            assert!(
                output
                    .stderr
                    .raw()
                    .contains("Submodule URL escapes its remote path")
            );
        } else {
            output.success();
            parent.write_file(".gitmodules", "[submodule \"broken\"]\npath=child\n");
            let invalid = parent.run_jj(["status"]);
            assert!(!invalid.status.success(), "{invalid}");
            assert!(invalid.stderr.raw().contains("has no url"));
        }
    }
}

#[test]
fn test_parent_snapshot_does_not_parse_child_display_templates() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["new"]).success();
    let child = env.work_dir("parent/child");
    let repository = child.root().join(".kk").join(
        std::fs::read_to_string(child.root().join(".kk/repo"))
            .unwrap()
            .trim(),
    );
    let config = repository.join("config.toml");
    let original_config = std::fs::read(&config).unwrap_or_default();
    let mut changed_config = original_config.clone();
    changed_config.extend_from_slice(
        b"\n[templates]\ncommit_summary = 'invalid('\nop_summary = 'invalid('\n",
    );
    std::fs::write(&config, changed_config).unwrap();
    child.write_file("file", "captured without display templates\n");

    parent.run_jj(["status"]).success();
    let direct = child.run_jj(["status"]);
    assert!(!direct.status.success(), "{direct}");
    assert!(!direct.stderr.raw().contains("panicked"));

    std::fs::write(config, original_config).unwrap();
    assert_eq!(
        child
            .run_jj(["--ignore-working-copy", "file", "show", "file"])
            .success()
            .stdout
            .raw(),
        "captured without display templates\n"
    );
    let captured = current(&env, "parent/child");
    assert!(
        parent
            .run_jj(["diff", "--git"])
            .success()
            .stdout
            .raw()
            .contains(&captured)
    );
}

#[test]
fn test_parent_snapshots_child_file_changes_with_or_without_parent_edits() {
    for parent_changed in [false, true] {
        let (env, url, original) = fixture();
        let parent = env.work_dir("parent");
        parent.run_jj(["submodule", "add", &url, "child"]).success();
        parent.run_jj(["new"]).success();
        let child = env.work_dir("parent/child");
        std::fs::rename(child.root().join("file"), child.root().join("renamed")).unwrap();
        std::fs::write(child.root().join("renamed"), "renamed and edited\n").unwrap();
        std::fs::write(child.root().join("added"), "added from the parent\n").unwrap();
        if parent_changed {
            std::fs::write(parent.root().join("parent-file"), "parent edit\n").unwrap();
        }

        parent.run_jj(["status"]).success();
        let captured = current(&env, "parent/child");
        assert_ne!(captured, original);
        let files = child.run_jj(["file", "list"]).success();
        assert_eq!(files.stdout.raw(), "added\nrenamed\n");
        assert_eq!(
            child
                .run_jj(["file", "show", "renamed"])
                .success()
                .stdout
                .raw(),
            "renamed and edited\n"
        );
        assert!(
            parent
                .run_jj(["diff", "--git"])
                .success()
                .stdout
                .raw()
                .contains(&captured)
        );

        let parent_commit = current(&env, "parent");
        parent.run_jj(["status"]).success();
        assert_eq!(current(&env, "parent/child"), captured);
        assert_eq!(current(&env, "parent"), parent_commit);
    }
}

#[test]
fn test_parent_new_preserves_automatically_snapshotted_child_work() {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    std::fs::write(parent.root().join("child/file"), "child work\n").unwrap();

    parent.run_jj(["new"]).success();
    let captured = current(&env, "parent/child");
    assert_ne!(captured, original);
    assert_checkout_state(&env, "parent", "child", &captured);
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/file")).unwrap(),
        "child work\n"
    );
    assert!(
        parent
            .run_jj(["diff", "--git"])
            .success()
            .stdout
            .raw()
            .is_empty()
    );
    parent.run_jj(["status"]).success();
    assert_eq!(current(&env, "parent/child"), captured);
}

#[test]
fn test_parent_snapshot_captures_nested_child_files_recursively() {
    let (env, url, original_leaf) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    let child = env.work_dir("parent/child");
    let nested = env.work_dir("parent/child/nested");
    std::fs::write(nested.root().join("file"), "nested file change\n").unwrap();

    parent.run_jj(["status"]).success();
    let leaf = current(&env, "parent/child/nested");
    let direct = current(&env, "parent/child");
    assert_ne!(leaf, original_leaf);
    assert!(
        child
            .run_jj(["diff", "--git"])
            .success()
            .stdout
            .raw()
            .contains(&leaf)
    );
    assert!(
        parent
            .run_jj(["diff", "--git"])
            .success()
            .stdout
            .raw()
            .contains(&direct)
    );
    assert_eq!(
        nested
            .run_jj(["file", "show", "file"])
            .success()
            .stdout
            .raw(),
        "nested file change\n"
    );

    std::fs::write(nested.root().join("file"), "later nested change\n").unwrap();
    let parent_commit = current(&env, "parent");
    parent.run_jj(["status", "--ignore-working-copy"]).success();
    assert_eq!(current(&env, "parent/child/nested"), leaf);
    assert_eq!(current(&env, "parent/child"), direct);
    assert_eq!(current(&env, "parent"), parent_commit);
    parent.run_jj(["status"]).success();
    assert_ne!(current(&env, "parent/child/nested"), leaf);
}

#[test]
fn test_retains_mutable_gitlinks_across_child_gc() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    std::fs::write(child.root().join("file"), "one\n").unwrap();
    child.run_jj(["status"]).success();
    parent.run_jj(["status"]).success();
    let old = current(&env, "parent/child");
    parent.run_jj(["new"]).success();
    child.run_jj(["new"]).success();
    std::fs::write(child.root().join("file"), "two\n").unwrap();
    child.run_jj(["status"]).success();
    parent.run_jj(["status"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["util", "gc"]).success();
    let backing = child.git_dir().display().to_string();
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
            .run_jj(["submodule", "list"])
            .success()
            .stdout
            .raw()
            .starts_with("uninitialized")
    );
    sibling.run_jj(["submodule", "load"]).success();
    let sibling_child = current(&env, "sibling/child");
    std::fs::write(parent.root().join("child/file"), "changed\n").unwrap();
    let parent_child = current(&env, "parent/child");
    parent.run_jj(["status", "--ignore-working-copy"]).success();
    assert_eq!(current(&env, "parent/child"), parent_child);
    sibling.run_jj(["status"]).success();
    assert_eq!(current(&env, "sibling/child"), sibling_child);
    parent.run_jj(["status"]).success();
    assert_ne!(current(&env, "parent/child"), parent_child);
    assert_eq!(current(&env, "sibling/child"), sibling_child);
    env.work_dir("parent/child").run_jj(["new"]).success();
    parent.run_jj(["status"]).success();
    assert_ne!(current(&env, "parent/child"), parent_child);
    let selected = current(&env, "parent/child");
    fetch_child_objects(&env, "parent/child", "sibling/child", &selected);
    sibling.run_jj(["workspace", "update-stale"]).success();
    assert_checkout_state(&env, "sibling", "child", &selected);
    sibling
        .run_jj(["sparse", "set", "--clear", "--add", ".gitmodules"])
        .success();
    let update = sibling.run_jj(["submodule", "load"]).success();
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
    assert!(!parent.root().join("child/.kk").exists());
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
            .run_jj(["submodule", "list"])
            .success()
            .stdout
            .raw()
            .starts_with("conflicted child ")
    );
    let result = parent.run_jj(["submodule", "remove", "child"]);
    assert!(result.stderr.raw().contains("conflicts"));
    assert!(child.root().join(".kk").is_dir());
}

#[test]
fn test_parent_checkout_aligns_published_child_and_load_preserves_it() {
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
    child.run_jj(["push", "--bookmark", "topic"]).success();
    parent.run_jj(["status"]).success();
    parent.run_jj(["new", "@-"]).success();
    let before = current(&env, "parent/child");
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "parent/child"), before);
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "original\n"
    );
    child.run_jj(["log", "-r", "topic"]).success();
}

#[test]
fn test_load_preserves_repository_after_remote_history_is_rewritten() {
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
    let backing = parent.git_dir().display().to_string();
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
    parent.seed_git_fixture_refs();
    parent.import_git_refs();
    let owner_before = current(&env, "parent");
    let child_before = current(&env, "parent/child");
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    let failed = parent.run_jj(["new", "updated"]);
    assert!(
        failed
            .stderr
            .raw()
            .contains("Fetch the recorded commit inside the submodule")
    );
    assert_eq!(current(&env, "parent"), owner_before);
    assert_eq!(current(&env, "parent/child"), child_before);
    std::fs::rename(format!("{url}.offline"), &url).unwrap();
    std::fs::remove_dir_all(parent.root().join("child")).unwrap();
    parent.run_jj(["new", "updated"]).success();
    let original = child_before.clone();
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "parent/child"), original);
    std::fs::rename(format!("{url}.offline"), &url).unwrap();
    let child_backing = parent.root().join("child/.kk/repo");
    assert!(child_backing.is_file());
    let backing = env.work_dir("parent/child").git_dir().display().to_string();
    let transferred = std::process::Command::new("git")
        .args(["--git-dir", &backing, "fetch", &url, &new_child.to_string()])
        .output()
        .unwrap();
    assert!(transferred.status.success());
    parent.run_jj(["edit", "updated"]).success();
    assert_eq!(current(&env, "parent/child"), new_child.to_string());
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/file")).unwrap(),
        "rewritten\n"
    );
}

#[test]
fn test_recursive_load_keeps_single_operation_head() {
    let (env, url, leaf) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();

    // Inspect heads before running any command that could reconcile divergence.
    for directory in ["parent/child", "parent/child/nested"] {
        let repository = stored_repository(&env, directory);
        assert_eq!(
            repository
                .join("op_heads/heads")
                .read_dir()
                .unwrap()
                .count(),
            1,
            "{directory}"
        );
        let output = env
            .work_dir(directory)
            .run_jj([
                "--ignore-working-copy",
                "--at-op=@",
                "log",
                "--no-graph",
                "-r",
                "@",
                "-T",
                "commit_id",
            ])
            .success();
        if directory == "parent/child/nested" {
            assert_eq!(output.stdout.raw().trim(), leaf);
        }
    }
}

#[test]
fn test_load_and_list_snapshot_child_work_once_without_discarding_files() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    let checkout = child.root().join(".kk/working_copy/checkout");

    std::fs::write(child.root().join("file"), "unsnapshotted work\n").unwrap();
    std::fs::write(child.root().join("scratch"), "untracked work\n").unwrap();
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["submodule", "list"]).success();
    let captured = current(&env, "parent/child");
    assert_ne!(captured, id);
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    let before = std::fs::read(&checkout).unwrap();
    for _ in 0..3 {
        parent.run_jj(["submodule", "list"]).success();
        parent
            .run_jj(["submodule", "load", "--recursive"])
            .success();
        assert_eq!(std::fs::read(&checkout).unwrap(), before);
        assert_eq!(current(&env, "parent/child"), captured);
        assert_eq!(
            std::fs::read_to_string(child.root().join("file")).unwrap(),
            "unsnapshotted work\n"
        );
        assert_eq!(
            std::fs::read_to_string(child.root().join("scratch")).unwrap(),
            "untracked work\n"
        );
    }
    for old in ["init", "update", "status"] {
        let output = parent.run_jj(["submodule", old]);
        assert!(output.stderr.raw().contains("unrecognized subcommand"));
    }
}

#[test]
fn test_load_restores_cached_child_at_its_revision_despite_different_parent_pin() {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["new"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    let selected = current(&env, "parent/child");
    parent.run_jj(["status"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    parent.run_jj(["new", "@-"]).success();
    let before = current(&env, "parent");
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "parent/child"), selected);
    assert_eq!(current(&env, "parent"), before);
    let output = parent.run_jj(["submodule", "list"]).success();
    assert!(
        output.stdout.raw().starts_with("local-work child "),
        "{output}"
    );
    assert_ne!(current(&env, "parent"), before);
    assert!(
        parent
            .run_jj(["diff", "--git"])
            .success()
            .stdout
            .raw()
            .contains(&selected)
    );
    parent.run_jj(["edit", "@-"]).success();
    assert_checkout_state(&env, "parent", "child", &original);
}

#[test]
fn test_parent_detects_child_operation_restore() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    let initial = current(&env, "parent/child");
    parent.run_jj(["status"]).success();
    parent.run_jj(["new"]).success();
    let operation = child
        .run_jj([
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "--limit",
            "1",
            "-T",
            "id",
        ])
        .success()
        .stdout
        .raw()
        .to_owned();
    child.run_jj(["new"]).success();
    let changed = current(&env, "parent/child");
    assert_ne!(changed, initial);
    parent.run_jj(["status"]).success();
    assert!(
        parent
            .run_jj(["diff", "--git"])
            .success()
            .stdout
            .raw()
            .contains(&changed)
    );
    child.run_jj(["op", "restore", &operation]).success();
    assert_eq!(current(&env, "parent/child"), initial);
    parent.run_jj(["status"]).success();
    assert!(
        parent
            .run_jj(["diff", "--git"])
            .success()
            .stdout
            .raw()
            .is_empty()
    );
}

#[test]
fn test_parent_new_edit_undo_redo_and_operation_restore_align_child_checkout() {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["bookmark", "create", "version-one"])
        .success();
    parent.run_jj(["new"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    std::fs::write(child.root().join("file"), "version two\n").unwrap();
    child.run_jj(["status"]).success();
    let version_two = current(&env, "parent/child");
    parent.run_jj(["status"]).success();
    parent
        .run_jj(["bookmark", "create", "version-two"])
        .success();
    let operation = parent
        .run_jj([
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "--limit",
            "1",
            "-T",
            "id",
        ])
        .success()
        .stdout
        .raw()
        .to_owned();

    parent.run_jj(["new", "version-one"]).success();
    assert_checkout_state(&env, "parent", "child", &original);
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "original\n"
    );
    parent.run_jj(["new", "version-two"]).success();
    assert_checkout_state(&env, "parent", "child", &version_two);
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "version two\n"
    );

    parent.run_jj(["edit", "version-one"]).success();
    assert_checkout_state(&env, "parent", "child", &original);
    parent.run_jj(["undo"]).success();
    assert_checkout_state(&env, "parent", "child", &version_two);
    parent.run_jj(["redo"]).success();
    assert_checkout_state(&env, "parent", "child", &original);
    parent.run_jj(["op", "restore", &operation]).success();
    assert_checkout_state(&env, "parent", "child", &version_two);
}

#[test]
fn test_parent_checkout_preserves_unsnapshotted_child_work_in_history() {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["new"]).success();
    let child = env.work_dir("parent/child");
    std::fs::write(child.root().join("file"), "unsnapshotted local work\n").unwrap();
    parent.run_jj(["edit", "@-"]).success();
    assert_checkout_state(&env, "parent", "child", &original);
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "original\n"
    );
    let saved = child
        .run_jj([
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "all()",
            "-T",
            "commit_id",
            "-p",
        ])
        .success();
    assert!(saved.stdout.raw().contains("unsnapshotted local work"));
}

#[test]
fn test_parent_checkout_keeps_unloaded_children_unloaded() {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    let cache = jj_lib::submodule::working_copy_cache_path(
        parent.root(),
        &jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap(),
    )
    .unwrap();
    let metadata = std::fs::read(cache.join(".kk/working_copy/checkout")).unwrap();
    parent.run_jj(["new"]).success();
    assert!(!parent.root().join("child/.kk").exists());
    assert_eq!(
        std::fs::read(cache.join(".kk/working_copy/checkout")).unwrap(),
        metadata
    );
    assert!(
        parent
            .run_jj(["submodule", "list"])
            .success()
            .stdout
            .raw()
            .starts_with("unloaded child ")
    );
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "parent/child"), original);
}

#[test]
fn test_parent_checkout_aligns_loaded_descendants_recursively() {
    let (env, url, original) = fixture();
    let source = gix::open(&url).unwrap();
    let original_oid = gix::ObjectId::from_hex(original.as_bytes()).unwrap();
    let with_modules = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        ".gitmodules",
        format!("[submodule \"nested\"]\npath = nested\nurl = {url}\n").as_bytes(),
        "Declare nested child",
        &[original_oid],
    )
    .commit_id;
    let mut tree = source
        .find_commit(with_modules)
        .unwrap()
        .tree()
        .unwrap()
        .edit()
        .unwrap();
    tree.upsert("nested", gix::object::tree::EntryKind::Commit, original_oid)
        .unwrap();
    let tree_id = tree.write().unwrap().detach();
    testutils::git::write_commit(
        &source,
        "refs/heads/main",
        tree_id,
        "Add nested child",
        &[with_modules],
    );
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    let first_child = current(&env, "parent/child");
    parent
        .run_jj(["bookmark", "create", "version-one"])
        .success();
    parent.run_jj(["new"]).success();
    let child = env.work_dir("parent/child");
    let nested = env.work_dir("parent/child/nested");
    child.run_jj(["new"]).success();
    nested.run_jj(["new"]).success();
    std::fs::write(nested.root().join("file"), "nested version two\n").unwrap();
    nested.run_jj(["status"]).success();
    let second_nested = current(&env, "parent/child/nested");
    child.run_jj(["status"]).success();
    let second_child = current(&env, "parent/child");
    parent.run_jj(["status"]).success();
    parent
        .run_jj(["bookmark", "create", "version-two"])
        .success();

    parent.run_jj(["new", "version-one"]).success();
    assert_checkout_state(&env, "parent", "child", &first_child);
    assert_checkout_state(&env, "parent/child", "nested", &original);
    assert_eq!(
        std::fs::read_to_string(nested.root().join("file")).unwrap(),
        "original\n"
    );
    parent.run_jj(["new", "version-two"]).success();
    assert_checkout_state(&env, "parent", "child", &second_child);
    assert_checkout_state(&env, "parent/child", "nested", &second_nested);
    assert_eq!(
        std::fs::read_to_string(nested.root().join("file")).unwrap(),
        "nested version two\n"
    );
}

#[test]
fn test_parent_checkout_refuses_untracked_child_files_before_moving_parent() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["bookmark", "create", "original"]).success();
    parent.run_jj(["new"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    std::fs::write(child.root().join("file"), "local work\n").unwrap();
    child.run_jj(["status"]).success();
    parent.run_jj(["status"]).success();
    let parent_before = current(&env, "parent");
    let child_before = current(&env, "parent/child");
    std::fs::write(child.root().join("scratch"), "untracked work\n").unwrap();
    let failed = parent.run_jj(["--config=snapshot.auto-track='none()'", "new", "original"]);
    assert!(failed.stderr.raw().contains("untracked or ignored"));
    assert_eq!(current(&env, "parent"), parent_before);
    assert_eq!(current(&env, "parent/child"), child_before);
    assert_eq!(
        std::fs::read_to_string(child.root().join("scratch")).unwrap(),
        "untracked work\n"
    );
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "local work\n"
    );
}

#[test]
fn test_parent_checkout_caches_children_removed_from_selected_revision() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["bookmark", "create", "with-child"])
        .success();
    std::fs::write(parent.root().join("child/file"), "local files survive\n").unwrap();
    parent.run_jj(["new", "root()"]).success();
    assert!(!parent.root().join("child/.kk").exists());
    let cache = jj_lib::submodule::working_copy_cache_path(
        parent.root(),
        &jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap(),
    )
    .unwrap();
    assert_eq!(
        std::fs::read_to_string(cache.join("file")).unwrap(),
        "local files survive\n"
    );
    parent.run_jj(["new", "with-child"]).success();
    assert!(!parent.root().join("child/.kk").exists());
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/file")).unwrap(),
        "local files survive\n"
    );
}

#[test]
fn test_failed_load_does_not_leave_a_partial_child_and_can_retry() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    std::fs::remove_dir_all(parent.root().join("child")).unwrap();
    let repository = jj_lib::submodule::repository_path(
        parent.root(),
        &jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap(),
    )
    .unwrap();
    std::fs::remove_dir_all(repository).unwrap();
    let offline = format!("{url}.offline");
    std::fs::rename(&url, &offline).unwrap();
    let failed = parent.run_jj(["submodule", "load"]);
    assert!(!failed.status.success(), "{failed}");
    assert!(!parent.root().join("child/.kk").exists());
    let cache = jj_lib::submodule::working_copy_cache_path(
        parent.root(),
        &jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap(),
    )
    .unwrap();
    assert!(!cache.exists());
    std::fs::rename(&offline, &url).unwrap();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "parent/child"), id);
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/file")).unwrap(),
        "original\n"
    );
}

#[test]
fn test_repository_stays_in_owner_storage_across_unload_load_and_parent_move() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let repository = stored_repository(&env, "parent/child");
    assert!(repository.starts_with(parent.root().join(".kk/repo/submodules")));
    assert!(parent.root().join("child/.kk/repo").is_file());
    assert!(gix::open(repository.join("store/git")).unwrap().is_bare());
    for _ in 0..2 {
        parent.run_jj(["submodule", "unload", "child"]).success();
        assert!(repository.is_dir());
        parent.run_jj(["submodule", "load"]).success();
        assert_eq!(stored_repository(&env, "parent/child"), repository);
        assert_eq!(current(&env, "parent/child"), id);
    }
    let moved = env.work_dir("moved");
    std::fs::rename(parent.root(), moved.root()).unwrap();
    moved.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "moved/child"), id);
    assert!(
        stored_repository(&env, "moved/child")
            .starts_with(moved.root().join(".kk/repo/submodules"))
    );
}

#[test]
fn test_deleted_working_copy_reuses_parent_and_nested_repositories_offline() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    let outer = stored_repository(&env, "parent/child");
    let nested = stored_repository(&env, "parent/child/nested");
    let before = current(&env, "parent/child");
    let nested_before = current(&env, "parent/child/nested");
    let op_before = env
        .work_dir("parent/child")
        .run_jj([
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-T",
            "id ++ '\n'",
        ])
        .success()
        .stdout
        .raw()
        .to_owned();
    std::fs::remove_dir_all(parent.root().join("child")).unwrap();
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    assert!(outer.exists());
    assert!(nested.exists());
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    assert_eq!(stored_repository(&env, "parent/child"), outer);
    assert_eq!(stored_repository(&env, "parent/child/nested"), nested);
    assert_eq!(current(&env, "parent/child"), before);
    assert_eq!(current(&env, "parent/child/nested"), nested_before);
    let op_after = env
        .work_dir("parent/child")
        .run_jj([
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-T",
            "id ++ '\n'",
        ])
        .success()
        .stdout
        .raw()
        .to_owned();
    assert_eq!(op_before, op_after);
}

#[test]
fn test_adopting_embedded_repository_preserves_aliases_config_and_history() {
    let (env, url, _) = fixture();
    env.run_jj_in(".", ["init", "parent/child"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["describe", "-m", "Existing child"]).success();
    child
        .run_jj(["config", "set", "--repo", "test.module", "preserved-value"])
        .success();
    child
        .run_jj(["workspace", "add", "--name", "alias", "../alias"])
        .success();
    let id = current(&env, "parent/child");
    let operations = child
        .run_jj([
            "--ignore-working-copy",
            "op",
            "log",
            "--no-graph",
            "-T",
            "id ++ '\n'",
        ])
        .success()
        .stdout
        .raw()
        .to_owned();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    assert!(child.root().join(".kk/repo").is_file());
    assert_eq!(current(&env, "parent/child"), id);
    assert_eq!(
        stored_repository(&env, "parent/child"),
        stored_repository(&env, "parent/alias")
    );
    assert_eq!(
        child
            .run_jj(["config", "get", "test.module"])
            .success()
            .stdout
            .raw()
            .trim(),
        "preserved-value"
    );
    assert_eq!(
        child
            .run_jj([
                "--ignore-working-copy",
                "op",
                "log",
                "--no-graph",
                "-T",
                "id ++ '\n'"
            ])
            .success()
            .stdout
            .raw(),
        operations
    );
    let removal = parent.run_jj(["submodule", "remove", "child"]);
    assert!(!removal.status.success());
    assert!(child.root().join(".kk/repo").exists());
}

#[test]
fn test_legacy_submodule_storage_is_rejected_without_modification() {
    let (env, _, _) = fixture();
    let directory = env
        .work_dir("parent")
        .root()
        .join(".kk/repo/submodules/old-owner/old-module/repo");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("sentinel"), "legacy local data").unwrap();
    let result = env.work_dir("parent").run_jj(["submodule", "load"]);
    assert!(
        result
            .stderr
            .raw()
            .contains("Unsupported submodule storage layout")
    );
    assert_eq!(
        std::fs::read_to_string(directory.join("sentinel")).unwrap(),
        "legacy local data"
    );
    assert!(
        !directory
            .ancestors()
            .nth(3)
            .unwrap()
            .join("format")
            .exists()
    );
}

#[test]
fn test_workspace_rename_preserves_namespace_and_repository_location() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let repository = stored_repository(&env, "parent/child");
    parent.run_jj(["workspace", "rename", "renamed"]).success();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(stored_repository(&env, "parent/child"), repository);
    parent
        .run_jj([
            "workspace",
            "add",
            "--name",
            "default",
            "-r",
            "@",
            "../other",
        ])
        .success();
    let other = env.work_dir("other");
    other.run_jj(["submodule", "load"]).success();
    assert_eq!(stored_repository(&env, "other/child"), repository);
}

#[test]
fn test_remove_protects_repository_after_working_copy_is_deleted() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    std::fs::write(child.root().join("file"), "unpublished repository data\n").unwrap();
    child.run_jj(["status"]).success();
    let repository = stored_repository(&env, "parent/child");
    std::fs::remove_dir_all(child.root()).unwrap();
    let removal = parent.run_jj(["submodule", "remove", "child"]);
    assert!(removal.stderr.raw().contains("unpublished"));
    assert!(repository.exists());
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "unpublished repository data\n"
    );
}

#[test]
fn test_remove_protects_unpublished_nested_repository_without_working_copy() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    let nested = env.work_dir("parent/child/nested");
    nested.run_jj(["new"]).success();
    std::fs::write(nested.root().join("file"), "unpublished nested data\n").unwrap();
    nested.run_jj(["status"]).success();
    let repository = stored_repository(&env, "parent/child/nested");
    std::fs::remove_dir_all(nested.root()).unwrap();
    let removal = parent.run_jj(["submodule", "remove", "child"]);
    assert!(removal.stderr.raw().contains("unpublished"));
    assert!(repository.exists());
    assert!(parent.root().join("child/.kk/repo").exists());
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
    assert!(parent.root().join("child/.kk").is_dir());
}

#[test]
fn test_shared_submodule_offline_objects_and_lfs_with_independent_workspaces() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    child.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    child.write_file("payload.bin", b"shared payload\r\nexact bytes\n");
    // The owner captures the child's LFS payload without a child command.
    parent.run_jj(["status"]).success();
    let pin = current(&env, "parent/child");
    let repository = stored_repository(&env, "parent/child");
    parent
        .run_jj(["workspace", "add", "-r", "@", "../sibling"])
        .success();
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    let sibling = env.work_dir("sibling");
    sibling.run_jj(["submodule", "load"]).success();
    assert_eq!(stored_repository(&env, "sibling/child"), repository);
    assert_eq!(current(&env, "sibling/child"), pin);
    assert_eq!(
        std::fs::read(sibling.root().join("child/payload.bin")).unwrap(),
        b"shared payload\r\nexact bytes\n"
    );
    let path = jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap();
    assert_ne!(
        jj_lib::submodule::binding(parent.root(), &path)
            .unwrap()
            .workspace,
        jj_lib::submodule::binding(sibling.root(), &path)
            .unwrap()
            .workspace,
    );
    let peer = env.work_dir("sibling/child");
    peer.run_jj(["new"]).success();
    peer.write_file("file", "sibling edit\n");
    peer.run_jj(["status"]).success();
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "original\n"
    );
    assert_eq!(current(&env, "parent/child"), pin);
    parent.run_jj(["submodule", "unload", "child"]).success();
    assert_eq!(
        std::fs::read_to_string(peer.root().join("file")).unwrap(),
        "sibling edit\n"
    );
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "parent/child"), pin);
    assert_eq!(
        std::fs::read_dir(repository.join("op_heads/heads"))
            .unwrap()
            .count(),
        1
    );
}

#[test]
fn test_shared_submodule_remove_retains_repo_and_ignores_other_workspace_work() {
    let (env, url, pin) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let repository = stored_repository(&env, "parent/child");
    parent
        .run_jj(["workspace", "add", "-r", "@", "../sibling"])
        .success();
    env.work_dir("sibling")
        .run_jj(["submodule", "load"])
        .success();
    let peer = env.work_dir("sibling/child");
    peer.run_jj(["new"]).success();
    peer.write_file("file", "private unpublished work\n");
    peer.run_jj(["status"]).success();
    let peer_id = current(&env, "sibling/child");
    parent.run_jj(["submodule", "remove", "child"]).success();
    assert!(repository.exists());
    assert_eq!(current(&env, "sibling/child"), peer_id);
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    assert_eq!(stored_repository(&env, "parent/child"), repository);
    assert_eq!(current(&env, "parent/child"), pin);
    parent.run_jj(["submodule", "remove", "child"]).success();
    assert!(repository.exists());
}

#[test]
fn test_shared_submodule_different_declarations_are_separate() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "first"]).success();
    parent
        .run_jj(["submodule", "add", &url, "second"])
        .success();
    assert_ne!(
        stored_repository(&env, "parent/first"),
        stored_repository(&env, "parent/second")
    );
}

#[test]
fn test_shared_nested_submodule_load_is_offline_in_second_owner() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../sibling"])
        .success();
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    env.work_dir("sibling")
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    for suffix in ["child", "child/nested"] {
        assert_eq!(
            stored_repository(&env, &format!("parent/{suffix}")),
            stored_repository(&env, &format!("sibling/{suffix}"))
        );
        assert_eq!(
            current(&env, &format!("parent/{suffix}")),
            current(&env, &format!("sibling/{suffix}"))
        );
    }
}

#[test]
fn test_shared_submodule_concurrent_first_load_has_one_repository_and_head() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../one"])
        .success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../two"])
        .success();
    let mut one = env.new_jj_cmd();
    one.current_dir(env.work_dir("one").root())
        .args(["submodule", "load"]);
    let mut two = env.new_jj_cmd();
    two.current_dir(env.work_dir("two").root())
        .args(["submodule", "load"]);
    // Delete only fixture storage to exercise creation, not merely reuse.
    let repository = stored_repository(&env, "parent/child");
    std::fs::remove_dir_all(&repository).unwrap();
    std::thread::scope(|scope| {
        let first = scope.spawn(move || one.assert().success());
        let second = scope.spawn(move || two.assert().success());
        first.join().unwrap();
        second.join().unwrap();
    });
    assert_eq!(
        stored_repository(&env, "one/child"),
        stored_repository(&env, "two/child")
    );
    assert_eq!(
        std::fs::read_dir(repository.join("op_heads/heads"))
            .unwrap()
            .count(),
        1
    );
    env.work_dir("one/child")
        .run_jj([
            "--ignore-working-copy",
            "--at-op=@",
            "log",
            "-r",
            "@",
            "--no-graph",
        ])
        .success();
}

#[test]
fn test_shared_submodule_missing_pin_keeps_fetch_and_retries_original_command() {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    child.write_file("file", "not published yet\n");
    child.run_jj(["status"]).success();
    parent.run_jj(["status"]).success();
    let missing = current(&env, "parent/child");
    parent
        .run_jj(["workspace", "add", "-r", "@", "../sibling"])
        .success();
    let repository = stored_repository(&env, "parent/child");
    let backup = env.env_root().join("saved-child-repository");
    std::fs::rename(&repository, &backup).unwrap();
    let sibling = env.work_dir("sibling");
    let failed = sibling.run_jj(["submodule", "load", "child"]);
    assert!(!failed.status.success());
    assert!(
        failed
            .stderr
            .raw()
            .contains("downloaded objects are retained")
    );
    assert!(failed.stderr.raw().contains(&missing));
    assert!(!sibling.root().join("child/.kk").exists());
    let path = jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap();
    let incomplete = jj_lib::submodule::working_copy_cache_path(sibling.root(), &path).unwrap();
    std::fs::create_dir_all(incomplete.join(".kk")).unwrap();
    std::fs::write(incomplete.join(".kk/partial"), "interrupted initialization").unwrap();
    let git = gix::open(repository.join("store/git")).unwrap();
    assert!(
        git.find_commit(gix::ObjectId::from_hex(original.as_bytes()).unwrap())
            .is_ok()
    );
    // Restore availability on the fixture remote without repairing kk metadata.
    let output = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(backup.join("store/git"))
        .args(["push", &url, &format!("{missing}:refs/heads/recovered")])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    sibling.run_jj(["submodule", "load", "child"]).success();
    assert_eq!(current(&env, "sibling/child"), missing);
    assert_eq!(
        std::fs::read_to_string(sibling.root().join("child/file")).unwrap(),
        "not published yet\n"
    );
    assert_eq!(
        std::fs::read_dir(repository.join("op_heads/heads"))
            .unwrap()
            .count(),
        1
    );
}

fn parent_with_declaration(env: &TestEnvironment, path: &str, url: &str, pin: &str) -> String {
    let parent = env.work_dir("parent");
    let git = gix::open(parent.git_dir()).unwrap();
    let head = gix::ObjectId::from_hex(current(env, "parent").as_bytes()).unwrap();
    let modules = testutils::git::add_commit(
        &git,
        "refs/heads/declaration",
        ".gitmodules",
        format!("[submodule \"child\"]\npath = {path}\nurl = {url}\n").as_bytes(),
        "Change declaration",
        &[head],
    )
    .commit_id;
    let mut tree = git
        .find_commit(modules)
        .unwrap()
        .tree()
        .unwrap()
        .edit()
        .unwrap();
    tree.remove("child").unwrap();
    tree.upsert(
        path,
        gix::object::tree::EntryKind::Commit,
        gix::ObjectId::from_hex(pin.as_bytes()).unwrap(),
    )
    .unwrap();
    let id = testutils::git::write_commit(
        &git,
        "refs/heads/declaration",
        tree.write().unwrap().detach(),
        "Change placement",
        &[modules],
    );
    parent.seed_git_fixture_refs();
    id.to_string()
}

#[test]
fn test_shared_submodule_path_rename_restores_same_binding_offline() {
    let (env, url, pin) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let repository = stored_repository(&env, "parent/child");
    env.work_dir("parent/child")
        .write_file("scratch", "untracked local files\n");
    parent.run_jj(["status"]).success();
    let captured = current(&env, "parent/child");
    assert_ne!(captured, pin);
    let revision = parent_with_declaration(&env, "moved", &url, &pin);
    parent.run_jj(["new", &revision]).success();
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(stored_repository(&env, "parent/moved"), repository);
    assert_eq!(current(&env, "parent/moved"), captured);
    assert_eq!(
        std::fs::read_to_string(parent.root().join("moved/scratch")).unwrap(),
        "untracked local files\n"
    );
}

#[test]
fn test_shared_submodule_source_switch_preserves_both_cached_bindings() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let original_parent = current(&env, "parent");
    let original_repo = stored_repository(&env, "parent/child");
    env.work_dir("parent/child")
        .write_file("scratch", "original local files\n");
    let other = testutils::git::init_bare(env.env_root().join("other.git"));
    let pin = testutils::git::add_commit(
        &other,
        "refs/heads/main",
        "file",
        b"other source\n",
        "Other repository",
        &[],
    )
    .commit_id
    .to_string();
    testutils::git::set_symbolic_reference(&other, "HEAD", "refs/heads/main");
    let other_url = other.path().to_str().unwrap();
    let revision = parent_with_declaration(&env, "child", other_url, &pin);
    parent.run_jj(["new", &revision]).success();
    parent.run_jj(["submodule", "load"]).success();
    assert_ne!(stored_repository(&env, "parent/child"), original_repo);
    assert_eq!(current(&env, "parent/child"), pin);
    assert!(!parent.root().join("child/scratch").exists());
    parent.run_jj(["new", &original_parent]).success();
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(stored_repository(&env, "parent/child"), original_repo);
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/scratch")).unwrap(),
        "original local files\n"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn test_remote_build_prepares_shared_submodule_storage_across_profiles() {
    let env = TestEnvironment::default();
    let remote = env.env_root().join("remote");
    let state = env.env_root().join("remote-state");
    let key = "a".repeat(64);
    let mut children = Vec::new();
    for (id, namespace) in [
        ("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "a".repeat(64)),
        ("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb", "b".repeat(64)),
    ] {
        let request = serde_json::json!({
            "operation": "prepare",
            "task": {
                "id": id, "namespace": namespace, "remote_dir": remote,
                "artifact_slot": format!("project/{namespace}"),
                "build_dir": "", "command": "true", "artifacts": [], "env": {},
                "repositories": [
                    {"path": "", "key": key, "commit": "1".repeat(40), "object_format": "sha1", "parent": null, "url": null, "submodule_name": null},
                    {"path": "placement", "key": key, "commit": "2".repeat(40), "object_format": "sha1", "parent": "", "url": "https://invalid.example/child.git", "submodule_name": "logical-child"}
                ]
            }
        });
        let output = env
            .new_jj_cmd()
            .env("KK_REMOTE_BUILD_INTERNAL", "rpc")
            .env("XDG_STATE_HOME", &state)
            .args(["rbuild"])
            .write_stdin(format!("{request}\n"))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let responses: Vec<serde_json::Value> = String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let prepared = responses
            .iter()
            .find(|value| value["result"] == "prepared")
            .unwrap_or_else(|| {
                panic!("{responses:?}\n{}", String::from_utf8_lossy(&output.stderr))
            });
        let child = std::path::PathBuf::from(prepared["destinations"][1].as_str().unwrap());
        let pointer = std::fs::read_to_string(child.join(".kk/repo")).unwrap();
        children.push(std::fs::canonicalize(child.join(".kk").join(pointer)).unwrap());
    }
    assert_eq!(children[0], children[1]);
}

#[test]
fn test_shared_submodule_workspace_repair_preserves_binding_identity() {
    let (env, url, pin) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../sibling"])
        .success();
    env.work_dir("sibling")
        .run_jj(["submodule", "load"])
        .success();
    let repository = stored_repository(&env, "parent/child");
    let child = env.work_dir("parent/child");
    child.write_file("file", "unsnapshotted repair data\n");
    std::fs::write(child.root().join(".kk/repo"), "missing-repository").unwrap();
    env.work_dir("sibling/child")
        .run_jj(["workspace", "repair", child.root().to_str().unwrap()])
        .success();
    assert_eq!(current(&env, "parent/child"), pin);
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(stored_repository(&env, "parent/child"), repository);
    assert_ne!(current(&env, "parent/child"), pin);
    assert_eq!(
        child
            .run_jj(["file", "show", "file"])
            .success()
            .stdout
            .raw(),
        "unsnapshotted repair data\n"
    );
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "unsnapshotted repair data\n"
    );
}

#[test]
fn test_remove_last_binding_retains_nested_storage_for_offline_reuse() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    let outer_repo = stored_repository(&env, "parent/child");
    let nested_repo = stored_repository(&env, "parent/child/nested");
    let child = env.work_dir("parent/child");
    child.run_jj(["submodule", "unload", "nested"]).success();
    let path = jj_lib::repo_path::RepoPathBuf::from_internal_string("nested").unwrap();
    let cache = jj_lib::submodule::working_copy_cache_path(child.root(), &path).unwrap();
    parent.run_jj(["submodule", "remove", "child"]).success();
    assert!(outer_repo.exists());
    assert!(nested_repo.exists());
    assert!(!cache.exists());
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    assert_eq!(stored_repository(&env, "parent/child"), outer_repo);
    assert_eq!(stored_repository(&env, "parent/child/nested"), nested_repo);
}

#[test_case("commit")]
#[test_case("main")]
#[test_case("release")]
fn test_load_revision_replaces_unavailable_pin(revision: &str) {
    let (env, url, original) = fixture();
    let source = gix::open(&url).unwrap();
    source
        .reference(
            "refs/tags/release",
            gix::ObjectId::from_hex(original.as_bytes()).unwrap(),
            gix::refs::transaction::PreviousValue::Any,
            "fixture",
        )
        .unwrap();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    child.write_file("file", "unpublished pin\n");
    child.run_jj(["status"]).success();
    parent.run_jj(["status"]).success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../sibling"])
        .success();
    std::fs::remove_dir_all(stored_repository(&env, "parent/child")).unwrap();
    let sibling = env.work_dir("sibling");
    assert!(
        !sibling
            .run_jj(["submodule", "load", "child"])
            .status
            .success()
    );
    let before = current(&env, "sibling");
    let modules = std::fs::read(sibling.root().join(".gitmodules")).unwrap();
    let revision = if revision == "commit" {
        &original
    } else {
        revision
    };
    sibling
        .run_jj(["submodule", "load", "child", "--revision", revision])
        .success();
    assert_ne!(current(&env, "sibling"), before);
    assert_checkout_state(&env, "sibling", "child", &original);
    assert_eq!(
        std::fs::read(sibling.root().join(".gitmodules")).unwrap(),
        modules
    );
    sibling.run_jj(["submodule", "load", "child"]).success();
    assert_checkout_state(&env, "sibling", "child", &original);
    assert_eq!(
        std::fs::read_dir(stored_repository(&env, "sibling/child").join("op_heads/heads"))
            .unwrap()
            .count(),
        1
    );
}

#[test_case(false; "loaded")]
#[test_case(true; "cached")]
fn test_load_revision_preserves_local_work_and_sibling(cached: bool) {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../sibling"])
        .success();
    env.work_dir("sibling")
        .run_jj(["submodule", "load", "child"])
        .success();
    // Keep the parent changes independent, rather than rewriting the sibling's ancestor.
    parent.run_jj(["new"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    child.write_file("file", "unsnapshotted revision work\n");
    if cached {
        parent.run_jj(["submodule", "unload", "child"]).success();
    }
    let source = gix::open(&url).unwrap();
    let target = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"replacement\n",
        "Replacement",
        &[gix::ObjectId::from_hex(original.as_bytes()).unwrap()],
    )
    .commit_id
    .to_string();
    parent
        .run_jj(["submodule", "load", "child", "--revision", "main"])
        .success();
    assert_checkout_state(&env, "parent", "child", &target);
    assert_checkout_state(&env, "sibling", "child", &original);
    let saved = child
        .run_jj([
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "all()",
            "-p",
        ])
        .success();
    assert!(saved.stdout.raw().contains("unsnapshotted revision work"));
    parent.run_jj(["submodule", "unload", "child"]).success();
    parent.run_jj(["submodule", "load", "child"]).success();
    assert_checkout_state(&env, "parent", "child", &target);
}

#[test]
fn test_load_revision_validation_and_retry() {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let before = current(&env, "parent");
    for args in [
        vec!["submodule", "load", "--revision", "main"],
        vec!["submodule", "load", "child", "child", "--revision", "main"],
        vec!["submodule", "load", "child", "--revision", "absent"],
        vec![
            "submodule",
            "load",
            "child",
            "--revision",
            "1111111111111111111111111111111111111111",
        ],
        vec![
            "submodule",
            "load",
            "child",
            "--revision",
            "0000000000000000000000000000000000000000",
        ],
    ] {
        assert!(!parent.run_jj(args).status.success());
        assert_eq!(current(&env, "parent"), before);
        assert_checkout_state(&env, "parent", "child", &original);
    }
    parent
        .run_jj(["submodule", "load", "child", "--revision", "main"])
        .success();
    assert_checkout_state(&env, "parent", "child", &original);
    assert_eq!(current(&env, "parent"), before);
    parent.run_jj(["submodule", "unload", "child"]).success();
    parent
        .run_jj(["sparse", "set", "--clear", "--add", ".gitmodules"])
        .success();
    let failed = parent.run_jj(["submodule", "load", "child", "--revision", "main"]);
    assert!(failed.stderr.raw().contains("sparse-excluded"));
}

#[test]
fn test_load_revision_ambiguous_branch_and_tag() {
    let (env, url, original) = fixture();
    let source = gix::open(&url).unwrap();
    source
        .reference(
            "refs/tags/main",
            gix::ObjectId::from_hex(original.as_bytes()).unwrap(),
            gix::refs::transaction::PreviousValue::Any,
            "fixture",
        )
        .unwrap();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let target = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"branch\n",
        "New branch tip",
        &[gix::ObjectId::from_hex(original.as_bytes()).unwrap()],
    )
    .commit_id
    .to_string();
    let before = current(&env, "parent");
    let failed = parent.run_jj(["submodule", "load", "child", "--revision", "main"]);
    assert!(failed.stderr.raw().contains("Ambiguous"));
    assert_eq!(current(&env, "parent"), before);
    parent
        .run_jj([
            "submodule",
            "load",
            "child",
            "--revision",
            "refs/heads/main",
        ])
        .success();
    assert_checkout_state(&env, "parent", "child", &target);
    parent
        .run_jj(["submodule", "load", "child", "--revision", "refs/tags/main"])
        .success();
    assert_checkout_state(&env, "parent", "child", &original);
}

#[test]
fn test_load_revision_recursive_uses_nested_pin() {
    let (env, url, leaf) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj([
            "submodule",
            "load",
            "child",
            "--revision",
            "main",
            "--recursive",
        ])
        .success();
    assert_eq!(current(&env, "parent/child/nested"), leaf);
    assert_ne!(current(&env, "parent/child"), leaf);
}

#[test]
fn test_load_revision_refuses_untracked_files_and_uses_offline_commit() {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    child.write_file("file", "local\n");
    child.run_jj(["status"]).success();
    parent.run_jj(["status"]).success();
    let before = current(&env, "parent");
    child.write_file("scratch", "untracked\n");
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    let failed = parent.run_jj([
        "--config=snapshot.auto-track='none()'",
        "submodule",
        "load",
        "child",
        "--revision",
        &original,
    ]);
    assert!(failed.stderr.raw().contains("untracked or ignored"));
    assert_eq!(current(&env, "parent"), before);
    assert_eq!(
        std::fs::read_to_string(child.root().join("scratch")).unwrap(),
        "untracked\n"
    );
    parent
        .run_jj(["submodule", "load", "child", "--revision", &original])
        .success();
    assert_checkout_state(&env, "parent", "child", &original);
}

#[test]
fn test_load_revision_replaces_missing_retained_checkout() {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.run_jj(["new"]).success();
    child.write_file("file", "lost checkout\n");
    child.run_jj(["status"]).success();
    parent.run_jj(["status"]).success();
    let repository = stored_repository(&env, "parent/child");
    parent.run_jj(["submodule", "unload", "child"]).success();
    let path = jj_lib::repo_path::RepoPathBuf::from_internal_string("child").unwrap();
    let cache = jj_lib::submodule::working_copy_cache_path(parent.root(), &path).unwrap();
    // Simulate loss of both the stored checkout and objects, but keep the binding.
    std::fs::remove_dir_all(cache).unwrap();
    std::fs::remove_dir_all(repository).unwrap();
    parent
        .run_jj(["submodule", "load", "child", "--revision", &original])
        .success();
    assert_checkout_state(&env, "parent", "child", &original);
}

#[test]
fn test_load_revision_nested_failure_retains_pin_for_retry() {
    let (env, url, leaf) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let source = gix::open(&url).unwrap();
    let nested_id = source.head_id().unwrap().detach();
    let declaration = format!("[submodule \"nested\"]\npath = nested\nurl = {url}.missing\n");
    let target = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        ".gitmodules",
        declaration.as_bytes(),
        "Unavailable nested remote",
        &[nested_id],
    )
    .commit_id
    .to_string();
    let failed = parent.run_jj([
        "submodule",
        "load",
        "child",
        "--revision",
        "main",
        "--recursive",
    ]);
    assert!(!failed.status.success());
    assert_checkout_state(&env, "parent", "child", &target);
    let destination = format!("{url}.missing");
    let output = std::process::Command::new("git")
        .args(["clone", "--bare", &url, &destination])
        .output()
        .unwrap();
    assert!(output.status.success());
    parent
        .run_jj(["submodule", "load", "child", "--recursive"])
        .success();
    assert_checkout_state(&env, "parent/child", "nested", &leaf);
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_snapshot_preflight_shares_across_batches_and_failed_passes() {
    let (mut env, url, _) = fixture();
    env.add_env_var("KK_TIMESTAMP", "2001-02-03T04:05:06+07:00");
    env.add_env_var("KK_OP_TIMESTAMP", "2001-02-03T04:05:06+07:00");
    env.add_env_var("KK_RANDOMNESS_SEED", "1");
    env.add_config(
        "fsmonitor.backend = 'watchman'\nfsmonitor.watchman.register-snapshot-trigger = false\n",
    );
    env.add_env_var(
        "KK_LOG",
        "jj_cli::commands::submodule::snapshot=debug,jj_lib::fsmonitor=info",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    for index in 0..9 {
        parent
            .run_jj(["submodule", "add", &url, &format!("child{index}")])
            .success();
    }
    parent.run_jj(["status"]).success();
    let warm = parent.run_jj(["status"]).success();
    assert_eq!(
        warm.stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{warm}"
    );
    assert_eq!(
        warm.stderr
            .raw()
            .matches("Reusing unchanged submodule snapshot")
            .count(),
        9,
        "{warm}"
    );

    // The last child fails after an earlier batch has published leaf proofs.
    // Retrying must not treat those proofs as coverage of a completed root pass.
    let last = env.work_dir("parent/child8");
    let repository = last.root().join(".kk").join(
        std::fs::read_to_string(last.root().join(".kk/repo"))
            .unwrap()
            .trim(),
    );
    let config = repository.join("config.toml");
    let original = std::fs::read(&config).unwrap_or_default();
    let mut invalid = original.clone();
    invalid.extend_from_slice(b"\n[snapshot]\nmax-new-file-size = 'invalid'\n");
    std::fs::write(&config, invalid).unwrap();
    let failed = parent.run_jj(["status"]);
    assert!(!failed.status.success(), "{failed}");
    std::fs::write(config, original).unwrap();

    for index in 0..9 {
        let child = env.work_dir(format!("parent/child{index}"));
        child.write_file("added", format!("after failed pass {index}\n"));
        std::fs::remove_file(child.root().join("file")).unwrap();
    }
    parent.write_file("parent-file", "parent changed too\n");
    let captured = parent.run_jj(["status"]).success();
    assert_eq!(
        captured
            .stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{captured}"
    );
    for index in 0..9 {
        let child = env.work_dir(format!("parent/child{index}"));
        assert_eq!(
            child
                .run_jj(["--ignore-working-copy", "file", "show", "added"])
                .success()
                .stdout
                .raw(),
            format!("after failed pass {index}\n")
        );
        assert_eq!(
            child
                .run_jj(["--ignore-working-copy", "file", "list"])
                .success()
                .stdout
                .raw(),
            "added\n"
        );
    }
    let warm = parent.run_jj(["status"]).success();
    assert_eq!(
        warm.stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{warm}"
    );
    assert_eq!(
        warm.stderr
            .raw()
            .matches("Reusing unchanged submodule snapshot")
            .count(),
        9,
        "{warm}"
    );
}
