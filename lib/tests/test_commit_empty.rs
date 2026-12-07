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

use std::collections::BTreeSet;
use std::fs;
use std::sync::Arc;

use gix::objs::Write as _;
use itertools::Itertools as _;
use jj_lib::backend;
use jj_lib::backend::CopyId;
use jj_lib::backend::FileId;
use jj_lib::backend::TreeValue;
use jj_lib::commit::Commit;
use jj_lib::config::ConfigLayer;
use jj_lib::config::ConfigSource;
use jj_lib::conflict_labels::ConflictLabels;
use jj_lib::default_index::DefaultIndexStore;
use jj_lib::git_backend::GitBackend;
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo::Repo;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::repo_path::RepoPathComponentBuf;
use jj_lib::rewrite::merge_commit_trees;
use pollster::FutureExt as _;
use test_case::test_case;
use testutils::CommitBuilderExt as _;
use testutils::TestRepo;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::create_tree;
use testutils::create_tree_with;
use testutils::create_tree_with_copy_id;
use testutils::repo_path;

fn assert_matches_full_merge(repo: &dyn Repo, commit: &Commit) -> TestResult {
    let actual = commit.is_empty(repo.index()).block_on()?;
    let parents = commit.parents().block_on()?;
    let parent_tree = merge_commit_trees(repo, &parents).block_on()?;
    assert_eq!(actual, commit.tree_ids() == parent_tree.tree_ids());
    Ok(())
}

#[test_case(TestRepoBackend::Test, "line", "accept"; "test line accept")]
#[test_case(TestRepoBackend::Test, "line", "keep"; "test line keep")]
#[test_case(TestRepoBackend::Test, "word", "accept"; "test word accept")]
#[test_case(TestRepoBackend::Test, "word", "keep"; "test word keep")]
#[test_case(TestRepoBackend::Git, "line", "accept"; "git line accept")]
#[test_case(TestRepoBackend::Git, "line", "keep"; "git line keep")]
#[test_case(TestRepoBackend::Git, "word", "accept"; "git word accept")]
#[test_case(TestRepoBackend::Git, "word", "keep"; "git word keep")]
fn test_merge_empty_matches_full_merge(
    backend: TestRepoBackend,
    hunk_level: &str,
    same_change: &str,
) -> TestResult {
    let mut config = testutils::base_user_config();
    let mut layer = ConfigLayer::empty(ConfigSource::User);
    layer.set_value("merge.hunk-level", hunk_level)?;
    layer.set_value("merge.same-change", same_change)?;
    config.add_layer(layer);
    let settings = testutils::user_settings_from_config(config);
    let test_repo = TestRepo::init_with_backend_and_settings(backend, &settings);
    let repo = &test_repo.repo;
    let mut tx = repo.start_transaction();
    let repo_mut = tx.repo_mut();
    let base_tree = create_tree(repo, &[(repo_path("dir/file"), "one\ntwo\nthree\n")]);
    let base = repo_mut
        .new_commit(
            vec![repo.store().root_commit_id().clone()],
            base_tree.clone(),
        )
        .write_unwrap();
    let left_tree = create_tree_with(repo, |builder| {
        builder.file(repo_path("dir/file"), "ONE\ntwo\nthree\n");
        builder.file(repo_path("left"), "left").executable(true);
        builder.symlink(repo_path("link"), "left");
    });
    let left = repo_mut
        .new_commit(vec![base.id().clone()], left_tree.clone())
        .write_unwrap();
    let right_tree = create_tree_with(repo, |builder| {
        builder.file(repo_path("dir/file"), "one\ntwo\nTHREE\n");
        builder.file(repo_path("right"), "right");
        builder.submodule(repo_path("module"), base.id().clone());
    });
    let right = repo_mut
        .new_commit(vec![base.id().clone()], right_tree.clone())
        .write_unwrap();
    let third = repo_mut
        .new_commit(
            vec![base.id().clone()],
            create_tree(repo, &[(repo_path("third"), "third")]),
        )
        .write_unwrap();
    let merged = merge_commit_trees(repo_mut, &[left.clone(), right.clone()]).block_on()?;
    let merge1 = repo_mut
        .new_commit(vec![left.id().clone(), right.id().clone()], merged.clone())
        .write_unwrap();
    let merge2 = repo_mut
        .new_commit(
            vec![right.id().clone(), left.id().clone()],
            right_tree.clone(),
        )
        .write_unwrap();

    for parents in [
        vec![left.clone(), right.clone()],
        vec![left.clone(), right.clone(), third],
        vec![merge1, merge2],
        vec![left.clone(), right.clone(), base.clone()],
    ] {
        let expected = merge_commit_trees(repo_mut, &parents).block_on()?;
        for tree in [expected, left_tree.clone(), base_tree.clone()] {
            let ids = parents
                .iter()
                .map(|parent| parent.id().clone())
                .collect_vec();
            let commit = repo_mut.new_commit(ids, tree).write_unwrap();
            assert_matches_full_merge(repo_mut, &commit)?;
        }
    }

    // Both parents independently make the same change. Keep/accept must retain
    // the existing distinction, including when the result remains conflicted.
    let same_left = repo_mut
        .new_commit(vec![base.id().clone()], left_tree.clone())
        .write_unwrap();
    let same_right = repo_mut
        .new_commit(vec![base.id().clone()], left_tree.clone())
        .write_unwrap();
    let conflict =
        merge_commit_trees(repo_mut, &[same_left.clone(), same_right.clone()]).block_on()?;
    for tree in [conflict.clone(), left_tree] {
        let commit = repo_mut
            .new_commit(vec![same_left.id().clone(), same_right.id().clone()], tree)
            .write_unwrap();
        assert_matches_full_merge(repo_mut, &commit)?;
    }
    let conflicted_parent = repo_mut
        .new_commit(
            vec![same_left.id().clone(), same_right.id().clone()],
            conflict,
        )
        .write_unwrap();
    let commit = repo_mut
        .new_commit(
            vec![conflicted_parent.id().clone(), right.id().clone()],
            right_tree,
        )
        .write_unwrap();
    assert_matches_full_merge(repo_mut, &commit)?;
    assert_matches_full_merge(repo_mut, &base)?;
    assert_matches_full_merge(repo_mut, &repo.store().root_commit().block_on())?;
    Ok(())
}

#[test_case(TestRepoBackend::Test; "test backend")]
#[test_case(TestRepoBackend::Git; "git backend")]
fn test_empty_special_tree_representations(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let repo = &test_repo.repo;
    let store = repo.store();
    let empty_dir = store
        .write_tree(
            &RepoPathBuf::root(),
            backend::Tree::from_sorted_entries(vec![(
                RepoPathComponentBuf::new("empty")?,
                TreeValue::Tree(store.empty_tree_id().clone()),
            )]),
        )
        .block_on()?;
    let copy_tree =
        create_tree_with_copy_id(repo, &[(repo_path("file"), "copy", &CopyId::new(vec![1]))]);
    let mut tx = repo.start_transaction();
    let repo_mut = tx.repo_mut();
    let parent1 = repo_mut
        .new_commit(
            vec![store.root_commit_id().clone()],
            store.empty_merged_tree(),
        )
        .write_unwrap();
    let parent2 = repo_mut
        .new_commit(
            vec![store.root_commit_id().clone()],
            store.empty_merged_tree(),
        )
        .write_unwrap();
    let empty_dir_tree = MergedTree::resolved(store.clone(), empty_dir.id().clone());
    for tree in [empty_dir_tree, copy_tree] {
        let parent3 = repo_mut
            .new_commit(vec![parent1.id().clone()], tree.clone())
            .write_unwrap();
        let commit = repo_mut
            .new_commit(vec![parent2.id().clone(), parent3.id().clone()], tree)
            .write_unwrap();
        assert_matches_full_merge(repo_mut, &commit)?;
    }
    let commit = repo_mut
        .new_commit(
            vec![parent1.id().clone(), parent2.id().clone()],
            MergedTree::new(
                store.clone(),
                Merge::resolved(empty_dir.id().clone()),
                ConflictLabels::unlabeled(),
            ),
        )
        .write_unwrap();
    assert!(!commit.is_empty(repo_mut.index()).block_on()?);
    assert_matches_full_merge(repo_mut, &commit)?;
    Ok(())
}

#[test_case(TestRepoBackend::Test; "test")]
#[test_case(TestRepoBackend::Git; "git")]
fn test_exact_empty_propagates_missing_file_errors(backend: TestRepoBackend) -> TestResult {
    let test_repo = TestRepo::init_with_backend(backend);
    let repo = &test_repo.repo;
    let store = repo.store();
    let base_tree = create_tree(repo, &[(repo_path("z"), "base")]);
    let left_tree = create_tree(repo, &[(repo_path("z"), "left")]);
    let mut builder = MergedTreeBuilder::new(store.empty_merged_tree());
    builder.set_or_remove(
        RepoPathBuf::from_internal_string("z")?,
        Some(TreeValue::File {
            id: FileId::new(vec![123; store.commit_id_length()]),
            executable: false,
            copy_id: CopyId::placeholder(),
        }),
    );
    let missing_tree = builder.write_tree().block_on()?;
    let mut tx = repo.start_transaction();
    let repo_mut = tx.repo_mut();
    let base = repo_mut
        .new_commit(vec![store.root_commit_id().clone()], base_tree)
        .write_unwrap();
    let left = repo_mut
        .new_commit(vec![base.id().clone()], left_tree.clone())
        .write_unwrap();
    let right = repo_mut
        .new_commit(vec![base.id().clone()], missing_tree)
        .write_unwrap();
    let different = create_tree(repo, &[(repo_path("a"), "extra"), (repo_path("z"), "left")]);
    let commit = repo_mut
        .new_commit(vec![left.id().clone(), right.id().clone()], different)
        .write_unwrap();
    // Exact checks preserve the original full-merge behavior, including errors.
    assert!(commit.is_empty(repo_mut.index()).block_on().is_err());
    if let Some(cache) = store.empty_cache() {
        assert_eq!(cache.get(&commit), None);
    }
    let commit = repo_mut
        .new_commit(vec![left.id().clone(), right.id().clone()], left_tree)
        .write_unwrap();
    assert!(commit.is_empty(repo_mut.index()).block_on().is_err());
    Ok(())
}

#[test]
fn test_cached_empty_lookup_does_not_create_parent_tree_objects() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let store = repo.store();
    let mut tx = repo.start_transaction();
    let repo_mut = tx.repo_mut();
    let left = repo_mut
        .new_commit(
            vec![store.root_commit_id().clone()],
            create_tree(repo, &[(repo_path("dir/left"), "left")]),
        )
        .write_unwrap();
    let right = repo_mut
        .new_commit(
            vec![store.root_commit_id().clone()],
            create_tree(repo, &[(repo_path("dir/right"), "right")]),
        )
        .write_unwrap();
    let commit = repo_mut
        .new_commit(
            vec![left.id().clone(), right.id().clone()],
            create_tree(repo, &[(repo_path("extra"), "extra")]),
        )
        .write_unwrap();
    let backend = store.backend().downcast_ref::<GitBackend>().unwrap();
    let tree_ids = || {
        let git = backend.git_repo();
        git.objects
            .iter()
            .unwrap()
            .map(Result::unwrap)
            .filter(|id| git.find_object(*id).unwrap().kind == gix::objs::Kind::Tree)
            .collect::<BTreeSet<_>>()
    };
    let before = tree_ids();
    assert_eq!(commit.cached_is_empty(repo_mut.index()).block_on()?, None);
    assert_eq!(tree_ids(), before);

    // Verify this fixture would detect materializing the full parent merge.
    let parent_tree = merge_commit_trees(repo_mut, &[left, right]).block_on()?;
    assert!(!before.contains(&gix::ObjectId::from_bytes_or_panic(
        parent_tree.tree_ids().as_resolved().unwrap().as_bytes()
    )));
    assert!(tree_ids().len() > before.len());
    assert!(!commit.is_empty(repo_mut.index()).block_on()?);
    assert_eq!(
        commit.cached_is_empty(repo_mut.index()).block_on()?,
        Some(false)
    );
    Ok(())
}

#[test]
fn test_empty_rechecks_merge_base_after_unshallow() -> TestResult {
    let settings = testutils::user_settings();
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let mut tx = repo.start_transaction();
    let base = tx
        .repo_mut()
        .new_commit(
            vec![repo.store().root_commit_id().clone()],
            create_tree(repo, &[(repo_path("file"), "base")]),
        )
        .write_unwrap();
    let left_tree = create_tree(repo, &[(repo_path("file"), "left")]);
    let left = tx
        .repo_mut()
        .new_commit(vec![base.id().clone()], left_tree.clone())
        .write_unwrap();
    let right = tx
        .repo_mut()
        .new_commit(vec![base.id().clone()], base.tree())
        .write_unwrap();
    let merged = tx
        .repo_mut()
        .new_commit(vec![left.id().clone(), right.id().clone()], left_tree)
        .write_unwrap();
    let repo = tx.commit("test").block_on()?;
    let backend = repo.store().backend().downcast_ref::<GitBackend>().unwrap();
    let shallow_file = backend.git_repo().shallow_file()?;

    for (shallow, expected) in [
        (
            format!("{}\n{}\n", left.id().hex(), right.id().hex()),
            false,
        ),
        (String::new(), true),
    ] {
        fs::write(&shallow_file, shallow)?;
        repo.index_store()
            .downcast_ref::<DefaultIndexStore>()
            .unwrap()
            .reinit()?;
        let reloaded = test_repo
            .env
            .load_repo_at_head(&settings, test_repo.repo_path());
        let commit = reloaded.store().get_commit(merged.id())?;
        assert_eq!(
            commit.is_empty(reloaded.as_ref().index()).block_on()?,
            expected
        );
        assert_matches_full_merge(reloaded.as_ref(), &commit)?;
    }
    Ok(())
}

#[test]
fn test_empty_uses_reloaded_repository_store_and_merge_options() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;
    let mut tx = repo.start_transaction();
    let base = tx
        .repo_mut()
        .new_commit(
            vec![repo.store().root_commit_id().clone()],
            create_tree(repo, &[(repo_path("file"), "base")]),
        )
        .write_unwrap();
    let tree = create_tree(repo, &[(repo_path("file"), "changed")]);
    let left = tx
        .repo_mut()
        .new_commit(vec![base.id().clone()], tree.clone())
        .write_unwrap();
    let right = tx
        .repo_mut()
        .new_commit(vec![base.id().clone()], tree.clone())
        .write_unwrap();
    let commit = tx
        .repo_mut()
        .new_commit(vec![left.id().clone(), right.id().clone()], tree)
        .write_unwrap();
    tx.commit("test").block_on()?;

    for (same_change, expected) in [("accept", true), ("keep", false)] {
        let mut config = testutils::base_user_config();
        let mut layer = ConfigLayer::empty(ConfigSource::User);
        layer.set_value("merge.same-change", same_change)?;
        config.add_layer(layer);
        let settings = testutils::user_settings_from_config(config);
        let reloaded = test_repo
            .env
            .load_repo_at_head(&settings, test_repo.repo_path());
        // The core API uses each Commit's Store for merge options.
        let commit = reloaded.store().get_commit(commit.id())?;
        assert_matches_full_merge(reloaded.as_ref(), &commit)?;
        assert_eq!(
            commit.is_empty(reloaded.as_ref().index()).block_on()?,
            expected
        );
    }
    Ok(())
}

#[test_case("100644", true; "canonical")]
#[test_case("100664", false; "historic group writable")]
#[test_case("100600", false; "noncanonical mode")]
fn test_empty_cache_preserves_raw_git_tree_identity(mode: &str, expected: bool) -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let store = repo.store();
    let git = store
        .backend()
        .downcast_ref::<GitBackend>()
        .unwrap()
        .git_repo();
    let blob = git.write_blob("content")?.detach();
    let mut bytes = Vec::new();
    for name in ["a", "b"] {
        bytes.extend_from_slice(format!("{mode} {name}\0").as_bytes());
        bytes.extend_from_slice(blob.as_bytes());
    }
    let tree_id = git
        .objects
        .write_buf(gix::objs::Kind::Tree, &bytes)
        .unwrap();
    let mut tx = repo.start_transaction();
    let r = tx.repo_mut();
    let left = r
        .new_commit(
            vec![store.root_commit_id().clone()],
            create_tree(repo, &[(repo_path("a"), "content")]),
        )
        .write_unwrap();
    let right = r
        .new_commit(
            vec![store.root_commit_id().clone()],
            create_tree(repo, &[(repo_path("b"), "content")]),
        )
        .write_unwrap();
    let tree = MergedTree::resolved(
        store.clone(),
        backend::TreeId::from_bytes(tree_id.as_bytes()),
    );
    let commit = r
        .new_commit(vec![left.id().clone(), right.id().clone()], tree)
        .write_unwrap();
    assert_eq!(commit.cached_is_empty(r.index()).block_on()?, None);
    assert_eq!(commit.is_empty(r.index()).block_on()?, expected);
    assert_eq!(
        commit.cached_is_empty(r.index()).block_on()?,
        Some(expected)
    );
    assert_matches_full_merge(r, &commit)?;
    let repo = tx.commit("test").block_on()?;
    let reloaded = test_repo
        .env
        .load_repo_at_head(repo.settings(), test_repo.repo_path());
    let commit = reloaded.store().get_commit(commit.id())?;
    assert_eq!(
        commit
            .cached_is_empty(reloaded.as_ref().index())
            .block_on()?,
        Some(expected)
    );
    Ok(())
}

#[test]
fn test_empty_cache_reuses_metadata_rewrites_and_separates_change_versions() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let mut tx = repo.start_transaction();
    let repo_mut = tx.repo_mut();
    let left_tree = create_tree(repo, &[(repo_path("left"), "left")]);
    let left = repo_mut
        .new_commit(
            vec![repo.store().root_commit_id().clone()],
            left_tree.clone(),
        )
        .write_unwrap();
    let right = repo_mut
        .new_commit(
            vec![repo.store().root_commit_id().clone()],
            create_tree(repo, &[(repo_path("right"), "right")]),
        )
        .write_unwrap();
    let tree = merge_commit_trees(repo_mut, &[left.clone(), right.clone()]).block_on()?;
    let original = repo_mut
        .new_commit(vec![left.id().clone(), right.id().clone()], tree)
        .write_unwrap();
    assert!(original.is_empty(repo_mut.index()).block_on()?);
    let renamed = repo_mut
        .rewrite_commit(&original).block_on()
        .set_description("updated description")
        .write_unwrap();
    assert_eq!(renamed.change_id(), original.change_id());
    assert_ne!(renamed.id(), original.id());
    assert_eq!(
        renamed.cached_is_empty(repo_mut.index()).block_on()?,
        Some(true)
    );

    let edited = repo_mut
        .rewrite_commit(&original).block_on()
        .set_tree(left_tree)
        .write_unwrap();
    assert_eq!(edited.change_id(), original.change_id());
    assert_eq!(edited.cached_is_empty(repo_mut.index()).block_on()?, None);
    assert!(!edited.is_empty(repo_mut.index()).block_on()?);
    let reparented = repo_mut
        .rewrite_commit(&original).block_on()
        .set_parents(vec![right.id().clone(), left.id().clone()])
        .write_unwrap();
    assert_eq!(
        reparented.cached_is_empty(repo_mut.index()).block_on()?,
        None
    );
    assert!(reparented.is_empty(repo_mut.index()).block_on()?);
    repo_mut.rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;
    let reloaded = test_repo
        .env
        .load_repo_at_head(repo.settings(), test_repo.repo_path());
    for (commit, expected) in [
        (original, true),
        (renamed, true),
        (edited, false),
        (reparented, true),
    ] {
        let commit = reloaded.store().get_commit(commit.id())?;
        assert_eq!(
            commit
                .cached_is_empty(reloaded.as_ref().index())
                .block_on()?,
            Some(expected)
        );
    }
    Ok(())
}

#[test]
fn test_empty_cache_merge_options_and_history_context() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let store = repo.store();
    let commit = store.root_commit().block_on();
    let id = commit.id();
    store.empty_cache().unwrap().put(&commit, true);
    let original_context = store.empty_cache().unwrap().context().to_owned();
    assert!(store.empty_cache().unwrap().history_is_current(store));
    let mut config = testutils::base_user_config();
    let mut layer = ConfigLayer::empty(ConfigSource::User);
    layer.set_value("merge.same-change", "keep")?;
    config.add_layer(layer);
    let settings = testutils::user_settings_from_config(config);
    let changed = test_repo
        .env
        .load_repo_at_head(&settings, test_repo.repo_path());
    let cache = changed.store().empty_cache().unwrap();
    assert_ne!(cache.context(), original_context);
    assert_eq!(cache.get(&commit), None);
    cache.put(&commit, false);
    assert_eq!(store.empty_cache().unwrap().get(&commit), Some(true));

    let backend = store.backend().downcast_ref::<GitBackend>().unwrap();
    fs::write(
        backend.git_repo().shallow_file()?,
        format!("{}\n", id.hex()),
    )?;
    assert!(!store.empty_cache().unwrap().history_is_current(store));
    let changed = test_repo
        .env
        .load_repo_at_head(repo.settings(), test_repo.repo_path());
    assert_ne!(
        changed.store().empty_cache().unwrap().context(),
        original_context
    );
    assert_eq!(changed.store().empty_cache().unwrap().get(&commit), None);
    Ok(())
}

#[test]
fn test_empty_cache_corruption_and_failed_persistence() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let commit = repo.store().root_commit().block_on();
    let cache = repo.store().empty_cache().unwrap();
    cache.put(&commit, true);
    let path = test_repo
        .repo_path()
        .join("empty-cache")
        .join(cache.context())
        .join(&commit.change_id().hex()[..2]);
    let contents = fs::read_to_string(&path)?;
    // Valid JSON with a flipped answer must still be rejected by the checksum.
    fs::write(&path, contents.replace("true", "false"))?;
    let reloaded = test_repo
        .env
        .load_repo_at_head(repo.settings(), test_repo.repo_path());
    let cache = reloaded.store().empty_cache().unwrap();
    assert_eq!(cache.get(&commit), None);
    cache.put(&commit, true);
    let reloaded = test_repo
        .env
        .load_repo_at_head(repo.settings(), test_repo.repo_path());
    assert_eq!(
        reloaded.store().empty_cache().unwrap().get(&commit),
        Some(true)
    );

    fs::remove_file(&path)?;
    fs::create_dir(&path)?;
    let reloaded = test_repo
        .env
        .load_repo_at_head(repo.settings(), test_repo.repo_path());
    let cache = reloaded.store().empty_cache().unwrap();
    cache.put(&commit, false);
    assert_eq!(cache.get(&commit), Some(false));
    Ok(())
}

#[test]
fn test_empty_cache_concurrent_writers_preserve_the_same_shard() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let mut threads = Vec::new();
    for suffix in 0..16 {
        let repo = test_repo
            .env
            .load_repo_at_head(test_repo.repo.settings(), test_repo.repo_path());
        threads.push(std::thread::spawn(move || {
            let root = repo.store().root_commit().block_on();
            let mut data = root.store_commit().as_ref().clone();
            let mut bytes = data.change_id.to_bytes();
            *bytes.last_mut().unwrap() = suffix;
            data.change_id = backend::ChangeId::new(bytes);
            let commit = Commit::new(repo.store().clone(), root.id().clone(), Arc::new(data));
            repo.store()
                .empty_cache()
                .unwrap()
                .put(&commit, suffix % 2 == 0);
        }));
    }
    for thread in threads {
        thread.join().unwrap();
    }
    let repo = test_repo
        .env
        .load_repo_at_head(test_repo.repo.settings(), test_repo.repo_path());
    for suffix in 0..16 {
        let root = repo.store().root_commit().block_on();
        let mut data = root.store_commit().as_ref().clone();
        let mut bytes = data.change_id.to_bytes();
        *bytes.last_mut().unwrap() = suffix;
        data.change_id = backend::ChangeId::new(bytes);
        let commit = Commit::new(repo.store().clone(), root.id().clone(), Arc::new(data));
        assert_eq!(
            repo.store().empty_cache().unwrap().get(&commit),
            Some(suffix % 2 == 0)
        );
    }
    Ok(())
}

#[test]
fn test_empty_cache_does_not_recreate_a_moved_repository() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let store = test_repo.repo.store();
    let cache = store.empty_cache().unwrap();
    let original = test_repo.repo_path();
    fs::rename(original, test_repo.env.root().join("moved"))?;
    cache.put(&store.root_commit().block_on(), true);
    assert!(!original.exists());
    Ok(())
}
