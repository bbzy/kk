// Copyright 2020 The Jujutsu Authors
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
use std::path::PathBuf;

use jj_config::config::ConfigLayer;
use jj_config::config::ConfigSource;
use jj_config::settings::UserSettings;
use jj_core::backend::TreeValue;
use jj_core::conflict_labels::ConflictLabels;
use jj_core::merge::Merge;
use jj_core::merge::SameChange;
use jj_core::merged_tree::MergedTree;
use jj_git_backend::git_backend::GitBackend;
use jj_core::object_id::ObjectId as _;
use jj_lib::repo::Repo as _;
use jj_lib::rewrite::rebase_commit;
use jj_core::tree_merge::merge_trees;
use pollster::FutureExt as _;
use test_case::test_case;
use testutils::CommitBuilderExt as _;
use testutils::TestRepo;
use testutils::TestRepoBackend;
use testutils::TestResult;
use testutils::assert_tree_eq;
use testutils::create_tree;
use testutils::repo_path;

#[test]
fn test_simplify_conflict_after_resolving_parent() -> TestResult {
    let test_repo = TestRepo::init();
    let repo = &test_repo.repo;

    // Set up a repo like this:
    // D
    // | C
    // | B
    // |/
    // A
    //
    // Commit A has a file with 3 lines. B and D make conflicting changes to the
    // first line. C changes the third line. We then rebase B and C onto D,
    // which creates a conflict. We resolve the conflict in the first line and
    // rebase C2 (the rebased C) onto the resolved conflict. C3 should not have
    // a conflict since it changed an unrelated line.
    let path = repo_path("dir/file");
    let mut tx = repo.start_transaction();
    let tree_a = create_tree(repo, &[(path, "abc\ndef\nghi\n")]);
    let commit_a = tx
        .repo_mut()
        .new_commit(vec![repo.store().root_commit_id().clone()], tree_a)
        .write_unwrap();
    let tree_b = create_tree(repo, &[(path, "Abc\ndef\nghi\n")]);
    let commit_b = tx
        .repo_mut()
        .new_commit(vec![commit_a.id().clone()], tree_b)
        .write_unwrap();
    let tree_c = create_tree(repo, &[(path, "Abc\ndef\nGhi\n")]);
    let commit_c = tx
        .repo_mut()
        .new_commit(vec![commit_b.id().clone()], tree_c)
        .write_unwrap();
    let tree_d = create_tree(repo, &[(path, "abC\ndef\nghi\n")]);
    let commit_d = tx
        .repo_mut()
        .new_commit(vec![commit_a.id().clone()], tree_d)
        .write_unwrap();

    let commit_b2 =
        rebase_commit(tx.repo_mut(), commit_b, vec![commit_d.id().clone()]).block_on()?;
    let commit_c2 =
        rebase_commit(tx.repo_mut(), commit_c, vec![commit_b2.id().clone()]).block_on()?;

    // Test the setup: Both B and C should have conflicts.
    let tree_b2 = commit_b2.tree();
    let tree_c2 = commit_b2.tree();
    assert!(!tree_b2.path_value(path).block_on()?.is_resolved());
    assert!(!tree_c2.path_value(path).block_on()?.is_resolved());

    // Create the resolved B and rebase C on top.
    let tree_b3 = create_tree(repo, &[(path, "AbC\ndef\nghi\n")]);
    let commit_b3 = tx
        .repo_mut()
        .rewrite_commit(&commit_b2)
        .block_on()
        .set_tree(tree_b3)
        .write_unwrap();
    let commit_c3 =
        rebase_commit(tx.repo_mut(), commit_c2, vec![commit_b3.id().clone()]).block_on()?;
    tx.repo_mut().rebase_descendants().block_on()?;
    let repo = tx.commit("test").block_on()?;

    // The conflict should now be resolved.
    let tree_c2 = commit_c3.tree();
    let resolved_value = tree_c2.path_value(path).block_on()?;
    match resolved_value.into_resolved() {
        Ok(Some(TreeValue::File {
            id,
            executable: false,
            copy_id: _,
        })) => {
            assert_eq!(
                testutils::read_file(repo.store(), path, &id),
                b"AbC\ndef\nGhi\n"
            );
        }
        other => {
            panic!("unexpected value: {other:#?}");
        }
    }
    Ok(())
}

// TODO: Add tests for simplification of multi-way conflicts. Both the content
// and the executable bit need testing.

#[test_case(SameChange::Keep)]
#[test_case(SameChange::Accept)]
fn test_rebase_linearize_lossy_merge(same_change: SameChange) -> TestResult {
    let settings = settings_with_same_change(same_change);
    let test_repo = TestRepo::init_with_settings(&settings);
    let repo = &test_repo.repo;

    // Test this rebase:
    // D    foo=2          D' foo=1 or 2
    // |\                  |
    // | C  foo=2          |
    // | |           =>    B  foo=2
    // B |  foo=2          |
    // |/                  |
    // A    foo=1          A  foo=1
    //
    // Since both B and C changed "1" to "2" but only one "2" remains in D, it
    // effectively discarded a change from "1" to "2". With `SameChange::Keep`,
    // D' is therefore "1". However, with `SameChange::Accept`, `jj show D` etc.
    // currently don't tell the user about the discarded change, so it's
    // surprising that the change in commit D is interpreted that way.
    let path = repo_path("foo");
    let mut tx = repo.start_transaction();
    let repo_mut = tx.repo_mut();
    let tree_1 = create_tree(repo, &[(path, "1")]);
    let tree_2 = create_tree(repo, &[(path, "2")]);
    let commit_a = repo_mut
        .new_commit(vec![repo.store().root_commit_id().clone()], tree_1.clone())
        .write_unwrap();
    let commit_b = repo_mut
        .new_commit(vec![commit_a.id().clone()], tree_2.clone())
        .write_unwrap();
    let commit_c = repo_mut
        .new_commit(vec![commit_a.id().clone()], tree_2.clone())
        .write_unwrap();
    let commit_d = repo_mut
        .new_commit(
            vec![commit_b.id().clone(), commit_c.id().clone()],
            tree_2.clone(),
        )
        .write_unwrap();

    match same_change {
        SameChange::Keep => assert!(!commit_d.is_empty(repo_mut.index()).block_on()?),
        SameChange::Accept => assert!(commit_d.is_empty(repo_mut.index()).block_on()?),
    }

    let commit_d2 = rebase_commit(repo_mut, commit_d, vec![commit_b.id().clone()]).block_on()?;

    match same_change {
        SameChange::Keep => assert_tree_eq!(commit_d2.tree(), tree_1),
        SameChange::Accept => assert_tree_eq!(commit_d2.tree(), tree_2),
    }
    Ok(())
}

#[test_case(SameChange::Keep)]
#[test_case(SameChange::Accept)]
fn test_rebase_on_lossy_merge(same_change: SameChange) -> TestResult {
    let settings = settings_with_same_change(same_change);
    let test_repo = TestRepo::init_with_settings(&settings);
    let repo = &test_repo.repo;

    // Test this rebase:
    // D    foo=2          D'   foo=3 or 2+(3-1) (conflict)
    // |\                  |\
    // | C  foo=2          | C' foo=3
    // | |           =>    | |
    // B |  foo=2          B |  foo=2
    // |/                  |/
    // A    foo=1          A    foo=1
    //
    // Commit D effectively discarded a change from "1" to "2", so one
    // reasonable result in D' is "3". That's the result with
    // `SameChange::Keep`. However, with `SameChange::Accept`, we resolve the
    // auto-merged parents to just "2" before the rebase in order to be
    // consistent with `jj show D` and other commands for inspecting the commit,
    // so we instead get a conflict after the rebase.
    let path = repo_path("foo");
    let mut tx = repo.start_transaction();
    let repo_mut = tx.repo_mut();
    let tree_1 = create_tree(repo, &[(path, "1")]);
    let tree_2 = create_tree(repo, &[(path, "2")]);
    let tree_3 = create_tree(repo, &[(path, "3")]);
    let commit_a = repo_mut
        .new_commit(vec![repo.store().root_commit_id().clone()], tree_1.clone())
        .write_unwrap();
    let commit_b = repo_mut
        .new_commit(vec![commit_a.id().clone()], tree_2.clone())
        .write_unwrap();
    let commit_c = repo_mut
        .new_commit(vec![commit_a.id().clone()], tree_2.clone())
        .write_unwrap();
    let commit_d = repo_mut
        .new_commit(
            vec![commit_b.id().clone(), commit_c.id().clone()],
            tree_2.clone(),
        )
        .write_unwrap();

    match same_change {
        SameChange::Keep => assert!(!commit_d.is_empty(repo_mut.index()).block_on()?),
        SameChange::Accept => assert!(commit_d.is_empty(repo_mut.index()).block_on()?),
    }

    let commit_c2 = repo_mut
        .new_commit(vec![commit_a.id().clone()], tree_3.clone())
        .write_unwrap();
    let commit_d2 = rebase_commit(
        repo_mut,
        commit_d,
        vec![commit_b.id().clone(), commit_c2.id().clone()],
    )
    .block_on()?;

    match same_change {
        SameChange::Keep => assert_tree_eq!(commit_d2.tree(), tree_3),
        SameChange::Accept => {
            let expected_tree_id = Merge::from_vec(vec![
                tree_2.into_tree_ids(),
                tree_1.into_tree_ids(),
                tree_3.into_tree_ids(),
            ])
            .flatten();
            assert_eq!(*commit_d2.tree_ids(), expected_tree_id);
        }
    }
    Ok(())
}

fn settings_with_same_change(same_change: SameChange) -> UserSettings {
    let mut config = testutils::base_user_config();
    let mut layer = ConfigLayer::empty(ConfigSource::User);
    let same_change_str = match same_change {
        SameChange::Keep => "keep",
        SameChange::Accept => "accept",
    };
    layer
        .set_value("merge.same-change", same_change_str)
        .unwrap();
    config.add_layer(layer);
    testutils::user_settings_from_config(config)
}

#[test]
fn test_resolve_directory_after_canceling_file_terms() -> TestResult {
    let settings = settings_with_same_change(SameChange::Keep);
    let test_repo = TestRepo::init_with_settings(&settings);
    let repo = &test_repo.repo;
    let d = repo_path("d");
    let a = repo_path("d/a");
    let b = repo_path("d/b");
    let q = repo_path("q");
    let terms = [
        create_tree(repo, &[(a, "1\n"), (q, "0\n")]),
        create_tree(repo, &[(d, "9\n"), (q, "0\n")]),
        create_tree(repo, &[(d, "9\n"), (q, "1\n")]),
        create_tree(repo, &[(a, "0\n"), (q, "1\n")]),
        create_tree(repo, &[(a, "0\n"), (b, "2\n"), (q, "0\n")]),
    ];
    let tree_ids = Merge::from_vec(terms.map(|tree| tree.tree_ids().first().clone()).to_vec());
    // The two file terms at d cancel, but their containing trees differ at q.
    // Resolving q used to expose the directory merge only on the second pass.
    assert_eq!(tree_ids.simplify(), tree_ids);
    let tree = MergedTree::new(
        repo.store().clone(),
        tree_ids,
        ConflictLabels::from_vec(
            ["a", "base1", "b", "base2", "c"]
                .map(str::to_owned)
                .to_vec(),
        ),
    );
    let expected = create_tree(repo, &[(a, "1\n"), (b, "2\n"), (q, "0\n")]);
    let resolved = tree.resolve().block_on()?;
    assert_tree_eq!(resolved, expected);
    let again = resolved.clone().resolve().block_on()?;
    assert_tree_eq!(again, resolved);
    Ok(())
}

#[test]
fn test_resolve_directory_cancellation_with_unresolved_terms() -> TestResult {
    let settings = settings_with_same_change(SameChange::Keep);
    let test_repo = TestRepo::init_with_settings(&settings);
    let repo = &test_repo.repo;
    let d = repo_path("d");
    let a = repo_path("d/a");
    let q = repo_path("q");
    let terms = [
        create_tree(repo, &[(a, "1\n"), (q, "0\n")]),
        create_tree(repo, &[(d, "9\n"), (q, "1\n")]),
        create_tree(repo, &[(d, "9\n"), (q, "2\n")]),
        create_tree(repo, &[(a, "0\n"), (q, "3\n")]),
        create_tree(repo, &[(a, "2\n"), (q, "4\n")]),
    ];
    let tree = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(terms.map(|tree| tree.tree_ids().first().clone()).to_vec()),
        ConflictLabels::from_vec(
            ["a", "base1", "b", "base2", "c"]
                .map(str::to_owned)
                .to_vec(),
        ),
    );
    // The file terms at d cancel, but d/a and q still conflict. The canceled
    // file at d is removed from its terms, which doesn't change the meaning of
    // the merge.
    let expected = MergedTree::new(
        repo.store().clone(),
        Merge::from_vec(
            [
                create_tree(repo, &[(a, "1\n"), (q, "0\n")]),
                create_tree(repo, &[(q, "1\n")]),
                create_tree(repo, &[(q, "2\n")]),
                create_tree(repo, &[(a, "0\n"), (q, "3\n")]),
                create_tree(repo, &[(a, "2\n"), (q, "4\n")]),
            ]
            .map(|tree| tree.tree_ids().first().clone())
            .to_vec(),
        ),
        ConflictLabels::from_vec(
            ["a", "base1", "b", "base2", "c"]
                .map(str::to_owned)
                .to_vec(),
        ),
    );
    let resolved = tree.resolve().block_on()?;
    assert_tree_eq!(resolved, expected);
    let again = resolved.clone().resolve().block_on()?;
    assert_tree_eq!(again, resolved);
    Ok(())
}


fn merge_cache_shards(test_repo: &TestRepo) -> Vec<PathBuf> {
    let directory = test_repo.repo_path().join("tree-merge-cache");
    fs::read_dir(directory)
        .unwrap()
        .flat_map(|context| {
            fs::read_dir(context.unwrap().path())
                .unwrap()
                .map(|entry| entry.unwrap().path())
        })
        .filter(|path| path.file_name().unwrap().len() == 2)
        .collect()
}

#[test_case(false; "empty merge")]
#[test_case(true; "manual edits")]
fn test_rebase_merge_keeps_recorded_changes_and_both_parents(manual: bool) -> TestResult {
    use jj_core::tree_merge::try_rebase_merge;

    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let a = repo_path("dir/deep/a");
    let b = repo_path("dir/deep/b");
    let dest = repo_path("destination");
    let base = create_tree(repo, &[(a, "a"), (b, "b")]);
    let left = create_tree(repo, &[(a, "A"), (b, "b")]);
    let right = create_tree(repo, &[(a, "a"), (b, "B")]);
    let next_base = create_tree(repo, &[(a, "a"), (b, "b"), (dest, "new")]);
    let next_left = create_tree(repo, &[(a, "A"), (b, "b"), (dest, "new")]);
    let next_right = create_tree(repo, &[(a, "a"), (b, "B"), (dest, "new")]);
    let contents = if manual { "edited" } else { "A" };
    let recorded = create_tree(repo, &[(a, contents), (b, "B")]);
    let expected = create_tree(repo, &[(a, contents), (b, "B"), (dest, "new")]);
    let parents = |l: &MergedTree, base: &MergedTree, r: &MergedTree| {
        MergedTree::merge_no_resolve(Merge::from_vec(vec![
            (l.clone(), "left".to_owned()),
            (base.clone(), "base".to_owned()),
            (r.clone(), "right".to_owned()),
        ]))
    };
    let old = parents(&left, &base, &right);
    let new = parents(&next_left, &next_base, &next_right);
    let reference = parents(
        &new.clone().resolve().block_on()?,
        &old.clone().resolve().block_on()?,
        &recorded,
    )
    .resolve()
    .block_on()?;
    assert_tree_eq!(reference, expected);
    // The same ids in an ordinary flat merge must not be a rebase hit.
    let flat = Merge::from_vec(
        old.tree_ids()
            .iter()
            .chain(new.tree_ids())
            .chain(recorded.tree_ids())
            .cloned()
            .collect::<Vec<_>>(),
    );
    let ordinary = merge_trees(repo.store(), flat.clone()).block_on()?;
    assert_ne!(&ordinary, expected.tree_ids());
    for _ in 0..2 {
        let result = try_rebase_merge(&old, &new, &recorded).block_on()?.unwrap();
        assert_tree_eq!(result, expected);
        assert_eq!(
            merge_trees(repo.store(), flat.clone()).block_on()?,
            ordinary
        );
        repo.store().clear_caches();
    }

    let mut tx = repo.start_transaction();
    let mut commit = |parents, tree| tx.repo_mut().new_commit(parents, tree).write_unwrap();
    let root = repo.store().root_commit_id().clone();
    let base = commit(vec![root.clone()], base);
    let left = commit(vec![base.id().clone()], left);
    let right = commit(vec![base.id().clone()], right);
    let merge = commit(vec![left.id().clone(), right.id().clone()], recorded);
    let base = commit(vec![root], next_base);
    let left = commit(vec![base.id().clone()], next_left);
    let right = commit(vec![base.id().clone()], next_right);
    let ids = vec![left.id().clone(), right.id().clone()];
    let rebased = rebase_commit(tx.repo_mut(), merge, ids.clone()).block_on()?;
    assert_eq!(rebased.parent_ids(), &ids);
    assert_tree_eq!(rebased.tree(), expected);
    Ok(())
}

#[test_case(SameChange::Keep)]
#[test_case(SameChange::Accept)]
fn test_rebase_merge_resolves_same_change_per_step(same_change: SameChange) -> TestResult {
    let settings = settings_with_same_change(same_change);
    let test_repo = TestRepo::init_with_settings(&settings);
    let repo = &test_repo.repo;
    let file = repo_path("file");
    let base = create_tree(repo, &[(file, "base")]);
    let parents = |text| {
        let side = create_tree(repo, &[(file, text)]);
        MergedTree::merge_no_resolve(Merge::from_vec(vec![
            (side.clone(), "left".to_owned()),
            (base.clone(), "base".to_owned()),
            (side, "right".to_owned()),
        ]))
    };
    let old = parents("old");
    let new = parents("new");
    let recorded = create_tree(repo, &[(file, "old")]);
    let result = jj_core::tree_merge::try_rebase_merge(&old, &new, &recorded).block_on()?;
    match same_change {
        SameChange::Keep => assert!(result.is_none()),
        SameChange::Accept => {
            let expected = create_tree(repo, &[(file, "new")]);
            assert_tree_eq!(result.unwrap(), expected);
        }
    }
    Ok(())
}

#[test]
fn test_rebase_merge_rechecks_conflicts_overlaps_and_missing_dirs() -> TestResult {
    use jj_core::tree_merge::try_rebase_merge;

    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let a = repo_path("dir/a");
    let b = repo_path("dir/b");
    let dest = repo_path("destination");
    let parents = |moved: bool, conflict: bool| {
        let tree = |x, y| {
            let mut files = vec![(a, x), (b, y)];
            if moved {
                files.push((dest, "new"));
            }
            create_tree(repo, &files)
        };
        MergedTree::merge_no_resolve(Merge::from_vec(vec![
            (tree("A", "b"), "left".to_owned()),
            (tree("a", "b"), "base".to_owned()),
            (
                tree(if conflict { "other" } else { "a" }, "B"),
                "right".to_owned(),
            ),
        ]))
    };
    let current = create_tree(repo, &[(a, "A"), (b, "B")]);
    let diverged = create_tree(repo, &[(a, "A"), (b, "B"), (dest, "local")]);
    let conflict = parents(false, true);
    let moved = parents(true, true);
    let fast = |old, new, tree| try_rebase_merge(old, new, tree).block_on();
    assert!(fast(&conflict, &moved, &current)?.is_none());
    let resolved = conflict.clone().resolve().block_on()?;
    assert!(!resolved.tree_ids().is_resolved());
    let old = parents(false, false);
    let new = parents(true, false);
    assert!(fast(&old, &new, &diverged)?.is_none());
    assert!(fast(&old, &new, &moved)?.is_none());
    assert!(fast(&current, &new, &current)?.is_none());

    // The same missing directory on both sides must not cancel out.
    let left = MergedTree::resolved(repo.store().clone(), old.tree_ids().first().clone());
    let value = left.path_value(repo_path("dir")).block_on()?;
    let Some(TreeValue::Tree(id)) = value.as_normal() else {
        panic!("expected a directory");
    };
    let git = repo
        .store()
        .backend_impl::<GitBackend>()
        .unwrap()
        .git_repo();
    let hex = id.hex();
    fs::remove_file(git.path().join("objects").join(&hex[..2]).join(&hex[2..]))?;
    repo.store().clear_caches();
    assert!(fast(&old, &new, &current)?.is_none());
    assert!(old.resolve().block_on().is_err());
    Ok(())
}

#[test_case(false, false; "resolved")]
#[test_case(true, false; "unresolved")]
#[test_case(false, true; "resolved batch")]
#[test_case(true, true; "unresolved batch")]
fn test_tree_merge_cache_persists_results_and_preserves_labels(
    conflicting: bool,
    batch: bool,
) -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let path = repo_path("file");
    let base = create_tree(repo, &[(path, "one\ntwo\nthree\n")]);
    let left = create_tree(
        repo,
        &[(path, "ONE\ntwo\nthree\n"), (repo_path("left"), "left")],
    );
    let right_contents = if conflicting {
        "another\ntwo\nthree\n"
    } else {
        "one\ntwo\nTHREE\n"
    };
    let right = create_tree(
        repo,
        &[(path, right_contents), (repo_path("right"), "right")],
    );
    let input = Merge::from_vec(vec![
        left.tree_ids().as_resolved().unwrap().clone(),
        base.tree_ids().as_resolved().unwrap().clone(),
        right.tree_ids().as_resolved().unwrap().clone(),
    ]);
    let outer = batch.then(|| repo.store().batch_tree_merge_cache_writes());
    let inner = batch.then(|| repo.store().batch_tree_merge_cache_writes());
    let expected = merge_trees(repo.store(), input.clone()).block_on()?;
    assert_eq!(expected.is_resolved(), !conflicting);
    drop(outer);
    if batch {
        assert!(!test_repo.repo_path().join("tree-merge-cache").exists());
        assert_eq!(
            merge_trees(repo.store(), input.clone()).block_on()?,
            expected
        );
    }
    drop(inner);
    let shards = merge_cache_shards(&test_repo);
    assert_eq!(shards.len(), 1);
    #[cfg(unix)]
    let inode = {
        use std::os::unix::fs::MetadataExt as _;
        fs::metadata(&shards[0])?.ino()
    };

    for store in [
        repo.store().clone(),
        test_repo
            .env
            .load_repo_at_head(repo.settings(), test_repo.repo_path())
            .store()
            .clone(),
    ] {
        assert_eq!(merge_trees(&store, input.clone()).block_on()?, expected);
        // A cache hit does not republish the shard, even in a fresh Store.
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            assert_eq!(fs::metadata(&shards[0])?.ino(), inode);
        }
        for prefix in ["first", "second"] {
            let labels = ConflictLabels::from_merge(Merge::from_vec(vec![
                format!("{prefix} left"),
                format!("{prefix} base"),
                format!("{prefix} right"),
            ]));
            let resolved = MergedTree::new(store.clone(), input.clone(), labels.clone())
                .resolve()
                .block_on()?;
            assert_eq!(*resolved.tree_ids(), expected);
            if conflicting {
                assert_eq!(*resolved.labels(), labels);
            } else {
                assert!(!resolved.labels().has_labels());
            }
        }
    }
    let changed = Merge::from_vec(vec![
        input.as_slice()[2].clone(),
        input.as_slice()[1].clone(),
        input.as_slice()[0].clone(),
    ]);
    let reversed = merge_trees(repo.store(), changed).block_on()?;
    if conflicting {
        assert_eq!(
            reversed,
            Merge::from_vec(vec![
                expected.as_slice()[2].clone(),
                expected.as_slice()[1].clone(),
                expected.as_slice()[0].clone(),
            ])
        );
    } else {
        assert_eq!(reversed, expected);
    }

    let lazy = MergedTree::merge_with_labels(
        Merge::from_vec(vec![(left, "left"), (base, "base"), (right, "right")]),
        |label| {
            assert!(conflicting, "clean merge formatted a conflict label");
            label.to_owned()
        },
    )
    .block_on()?;
    assert_eq!(*lazy.tree_ids(), expected);
    if conflicting {
        assert_eq!(lazy.labels().as_slice(), ["left", "base", "right"]);
    } else {
        assert!(!lazy.labels().has_labels());
    }
    Ok(())
}

#[test]
fn test_tree_merge_cache_separates_merge_rules() -> TestResult {
    let test_repo = TestRepo::init_with_backend_and_settings(
        TestRepoBackend::Git,
        &settings_with_same_change(SameChange::Accept),
    );
    let repo = &test_repo.repo;
    let base = create_tree(repo, &[(repo_path("file"), "base")]);
    let side = create_tree(repo, &[(repo_path("file"), "same")]);
    let input = Merge::from_vec(vec![
        side.tree_ids().as_resolved().unwrap().clone(),
        base.tree_ids().as_resolved().unwrap().clone(),
        side.tree_ids().as_resolved().unwrap().clone(),
    ]);
    assert!(
        merge_trees(repo.store(), input.clone())
            .block_on()?
            .is_resolved()
    );
    let keep = test_repo.env.load_repo_at_head(
        &settings_with_same_change(SameChange::Keep),
        test_repo.repo_path(),
    );
    assert!(
        !merge_trees(keep.store(), input.clone())
            .block_on()?
            .is_resolved()
    );
    assert_eq!(merge_cache_shards(&test_repo).len(), 2);
    assert!(merge_trees(repo.store(), input).block_on()?.is_resolved());
    Ok(())
}

#[test]
fn test_tree_merge_cache_recovers_from_corruption_and_pruned_output() -> TestResult {
    let test_repo = TestRepo::init_with_backend(TestRepoBackend::Git);
    let repo = &test_repo.repo;
    let base = create_tree(repo, &[(repo_path("file"), "one\ntwo\nthree\n")]);
    let left = create_tree(repo, &[(repo_path("file"), "ONE\ntwo\nthree\n")]);
    let right = create_tree(repo, &[(repo_path("file"), "one\ntwo\nTHREE\n")]);
    let input = Merge::from_vec(vec![
        left.tree_ids().as_resolved().unwrap().clone(),
        base.tree_ids().as_resolved().unwrap().clone(),
        right.tree_ids().as_resolved().unwrap().clone(),
    ]);
    let expected = merge_trees(repo.store(), input.clone()).block_on()?;
    let shard = merge_cache_shards(&test_repo).pop().unwrap();
    fs::write(&shard, "corrupt")?;
    let reloaded = test_repo
        .env
        .load_repo_at_head(repo.settings(), test_repo.repo_path());
    assert_eq!(
        merge_trees(reloaded.store(), input.clone()).block_on()?,
        expected
    );
    let output = expected.as_resolved().unwrap();
    assert!(!input.iter().any(|id| id == output));
    let git = repo
        .store()
        .backend_impl::<GitBackend>()
        .unwrap()
        .git_repo();
    let hex = output.hex();
    let output_path = git.path().join("objects").join(&hex[..2]).join(&hex[2..]);
    fs::remove_file(&output_path)?;
    let reloaded = test_repo
        .env
        .load_repo_at_head(repo.settings(), test_repo.repo_path());
    assert_eq!(
        merge_trees(reloaded.store(), input.clone()).block_on()?,
        expected
    );
    assert!(output_path.is_file());

    let hex = input.as_slice()[0].hex();
    fs::remove_file(git.path().join("objects").join(&hex[..2]).join(&hex[2..]))?;
    let reloaded = test_repo
        .env
        .load_repo_at_head(repo.settings(), test_repo.repo_path());
    assert!(merge_trees(reloaded.store(), input).block_on().is_err());
    Ok(())
}
