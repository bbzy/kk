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
fn test_owner_first_write_from_child_migrates_root() -> testutils::TestResult {
    let env = TestEnvironment::default();
    let parent = env.work_dir("parent");
    pollster::block_on(testutils::legacy_submodule::init(parent.root(), false))?;
    assert_eq!(
        parent
            .run_jj(["util", "backend", "name"])
            .success()
            .stdout
            .raw(),
        "git\n"
    );
    parent.run_jj(["--ignore-working-copy", "status"]).success();
    for args in [
        vec!["lfs", "list"],
        vec!["debug", "index"],
        vec!["--ignore-working-copy", "debug", "index"],
        vec!["--ignore-working-copy", "op", "log"],
        vec!["--ignore-working-copy", "operation", "log"],
        vec!["--ignore-working-copy", "op", "show"],
        vec!["--ignore-working-copy", "op", "diff"],
        vec![
            "--ignore-working-copy",
            "workspace",
            "root",
            "--name",
            "default",
        ],
    ] {
        parent.run_jj(args).success();
        assert!(!parent.root().join(".kk/repo/metadata.db").exists());
        assert_eq!(
            std::fs::read_to_string(parent.root().join(".kk/repo/store/type"))?,
            "git"
        );
    }
    assert!(!parent.root().join(".kk/repo/metadata.db").exists());
    env.work_dir("parent/child/nested")
        .run_jj(["status"])
        .success();
    assert!(parent.root().join(".kk/repo/metadata.db").exists());
    assert!(!parent.root().join("child/.kk").exists());
    assert!(!parent.root().join("child/nested/.kk").exists());
    parent.run_jj(["new"]).success();
    parent.run_jj(["status"]).success();
    Ok(())
}

#[test]
fn test_owner_default_init_uses_single_database() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "owner"]).success();
    let parent = env.work_dir("owner");
    assert!(parent.root().join(".kk/repo/metadata.db").exists());
    assert_eq!(
        std::fs::read_to_string(parent.root().join(".kk/repo/store/type")).unwrap(),
        "git_owner_v1"
    );
    parent.run_jj(["status"]).success();
}

#[test]
fn test_owner_migration_preserves_partial_history() -> testutils::TestResult {
    let env = TestEnvironment::default();
    let parent = env.work_dir("parent");
    pollster::block_on(testutils::legacy_submodule::init(parent.root(), false))?;
    let root_repository = parent.root().join(".kk/repo");
    let child_repository = std::path::PathBuf::from(std::fs::read_to_string(
        parent.root().join("child/.kk/repo"),
    )?);
    let state = jj_lib::shallow::ShallowState {
        graph: Some(jj_lib::shallow::HistoryGraph {
            version: 2,
            native: Default::default(),
            generation: 17,
            ..Default::default()
        }),
    };
    state.save(&root_repository)?;
    state.save(&child_repository)?;
    parent.run_jj(["--ignore-working-copy", "status"]).success();
    assert!(!root_repository.join("metadata.db").exists());
    parent.run_jj(["status"]).success();
    assert!(root_repository.join("metadata.db").exists());
    assert_eq!(
        std::fs::read_to_string(child_repository.join("store/type"))?,
        "retired_owner_module_v1"
    );
    let db = jj_lib::metadata::MetadataStore::load(&root_repository.join("metadata.db"), false)?;
    let raw = db
        .snapshot()?
        .record(
            jj_lib::metadata::ROOT,
            jj_lib::metadata::ROOT,
            "history",
            b"state",
        )?
        .unwrap();
    let imported: jj_lib::shallow::ShallowState = serde_json::from_slice(&raw)?;
    assert_eq!(imported.graph.unwrap().generation, 17);
    Ok(())
}

#[test]
fn test_owner_migration_allows_legacy_import_recovery() -> testutils::TestResult {
    let env = TestEnvironment::default();
    let parent = env.work_dir("parent");
    pollster::block_on(testutils::legacy_submodule::init(parent.root(), false))?;
    let repository = parent.root().join(".kk/repo");
    let journal = repository.join("bundle-import-journal");
    std::fs::write(
        &journal,
        br#"{"commits":[],"boundaries":[],"payloads":0,"reindex":false}"#,
    )?;
    let blocked = parent.run_jj(["status"]);
    assert!(!blocked.status.success());
    assert!(blocked.stderr.raw().contains("Interrupted snapshot import"));
    // Recovery precedes validation of the next bundle, even if it is absent.
    let recovered = parent.run_jj(["bundle", "apply", "missing-bundle"]);
    assert!(!recovered.status.success());
    assert!(!journal.exists());
    assert!(!repository.join("metadata.db").exists());
    parent.run_jj(["status"]).success();
    assert!(repository.join("metadata.db").exists());
    Ok(())
}

#[test]
fn test_owner_migration_allows_legacy_workspace_prune() -> testutils::TestResult {
    use jj_lib::workspace_store::WorkspaceStore as _;
    let env = TestEnvironment::default();
    let parent = env.work_dir("parent");
    pollster::block_on(testutils::legacy_submodule::init(parent.root(), false))?;
    let repository = parent.root().join(".kk/repo");
    let store = jj_lib::simple_workspace_store::SimpleWorkspaceStore::load(
        &repository.join("workspace_store"),
    )?;
    store.add("missing".as_ref(), &env.env_root().join("missing"))?;
    parent.run_jj(["workspace", "prune"]).success();
    assert!(!repository.join("metadata.db").exists());
    assert!(
        !store
            .workspace_paths()?
            .contains_key(jj_lib::ref_name::WorkspaceName::new("missing"))
    );
    parent.run_jj(["status"]).success();
    assert!(repository.join("metadata.db").exists());
    Ok(())
}

#[test_case(false; "loaded")]
#[test_case(true; "cached")]
fn test_owner_migration_retains_nested_modules(cached: bool) -> testutils::TestResult {
    let env = TestEnvironment::default();
    let parent = env.work_dir("parent");
    pollster::block_on(testutils::legacy_submodule::init(parent.root(), cached))?;
    let old = parent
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
        .to_owned();
    pollster::block_on(jj_lib::migration::owner::migrate(
        &testutils::user_settings(),
        &parent.root().join(".kk/repo"),
    ))?;
    let new = parent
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
        .to_owned();
    assert_eq!(old, new);
    if cached {
        parent
            .run_jj(["submodule", "load", "--recursive"])
            .success();
    }
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/dirty"))?,
        "child work\n"
    );
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/nested/dirty"))?,
        "nested work\n"
    );
    assert!(!parent.root().join("child/.kk").exists());
    assert!(!parent.root().join("child/nested/.kk").exists());
    parent.run_jj(["status"]).success();
    parent
        .run_jj(["--ignore-working-copy", "util", "gc"])
        .success();
    Ok(())
}

#[test]
fn test_managed_add_uses_owner_directory_transaction() -> testutils::TestResult {
    let env = TestEnvironment::default();
    let source = testutils::git::init_bare(env.env_root().join("source.git"));
    let initial = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"source contents\n",
        "initial",
        &[],
    )
    .commit_id;
    testutils::git::add_commit(
        &source,
        "refs/heads/main",
        ".gitignore",
        b"ignored\n",
        "ignore fixture",
        &[initial],
    );
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    let alternate = testutils::git::init_bare(env.env_root().join("alternate.git"));
    let alternate_pin = testutils::git::add_commit(
        &alternate,
        "refs/heads/main",
        "file",
        b"alternate source\n",
        "alternate initial",
        &[],
    )
    .commit_id;
    let alternate_next_pin = testutils::git::add_commit(
        &alternate,
        "refs/heads/next",
        "file",
        b"alternate next\n",
        "alternate next",
        &[alternate_pin],
    )
    .commit_id;
    testutils::git::set_symbolic_reference(&alternate, "HEAD", "refs/heads/main");
    let root = env.env_root().join("parent");
    std::fs::create_dir(&root)?;
    pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
        &testutils::user_settings(),
        &root,
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
        &jj_lib::default_backend_factories::default_backend_factories(),
    ))?;
    let parent = env.work_dir("parent");
    parent.run_jj(["status"]).success();
    let database =
        jj_lib::metadata::MetadataStore::load(&root.join(".kk/repo/metadata.db"), false)?;
    let before = database.snapshot()?.generation();
    parent
        .run_jj(["submodule", "add", source.path().to_str().unwrap(), "child"])
        .success();
    assert_eq!(database.snapshot()?.generation(), before + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "source contents\n"
    );
    assert!(!root.join("child/.kk").exists());
    assert!(!root.join("child/.git").exists());
    assert!(!root.join(".kk/repo/submodules/format").exists());
    let loaded = current(&env, "parent");
    parent.run_jj(["status"]).success();
    assert_eq!(current(&env, "parent"), loaded);
    assert!(database.pending_preparation()?.is_none());
    let listed = parent.run_jj(["submodule", "list"]).success();
    assert!(listed.stdout.raw().starts_with("synced child "), "{listed}");
    let identity = jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
        .persistent_id()?;
    let (
        original_revision,
        renamed_revision,
        alternate_revision,
        alternate_next_revision,
        replacement_revision,
    ) = pollster::block_on(async {
        use jj_lib::object_id::ObjectId as _;
        use jj_lib::repo::Repo as _;
        let settings = testutils::user_settings();
        let factories = jj_lib::default_backend_factories::default_backend_factories();
        let loader = factories.load_repo(&settings, &root.join(".kk/repo"))?;
        let repo = loader.load_at_head(None).await?;
        let current = repo
            .store()
            .get_commit_async(
                repo.view()
                    .get_wc_commit_id(jj_lib::ref_name::WorkspaceName::DEFAULT)
                    .unwrap(),
            )
            .await?;
        loader.owner_metadata().unwrap().begin()?;
        let old_path = jj_lib::repo_path::RepoPath::from_internal_string("child")?;
        let new_path = jj_lib::repo_path::RepoPath::from_internal_string("renamed")?;
        let modules_path = jj_lib::repo_path::RepoPath::from_internal_string(".gitmodules")?;
        let value = current.tree().path_value(old_path).await?;
        let text = format!(
            "[submodule \"child\"]\npath = renamed\nurl = {}\n",
            source.path().display()
        );
        let file = testutils::write_file(repo.store(), modules_path, &text);
        let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(current.tree());
        tree.set_or_remove(old_path.to_owned(), None);
        tree.set_or_remove(new_path.to_owned(), value.as_normal().cloned());
        tree.set_or_remove(
            modules_path.to_owned(),
            Some(jj_lib::backend::TreeValue::File {
                id: file,
                executable: false,
                copy_id: jj_lib::backend::CopyId::placeholder(),
            }),
        );
        let mut tx = repo.start_transaction();
        let target = tx
            .repo_mut()
            .new_commit(vec![current.id().clone()], tree.write_tree().await?)
            .write()
            .await?;
        let text = format!(
            "[submodule \"child\"]\npath = child\nurl = {}\n",
            alternate.path().display()
        );
        let file = testutils::write_file(repo.store(), modules_path, &text);
        let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(current.tree());
        tree.set_or_remove(
            old_path.to_owned(),
            Some(jj_lib::backend::TreeValue::GitSubmodule(
                jj_lib::backend::CommitId::from_bytes(alternate_pin.as_bytes()),
            )),
        );
        tree.set_or_remove(
            modules_path.to_owned(),
            Some(jj_lib::backend::TreeValue::File {
                id: file,
                executable: false,
                copy_id: jj_lib::backend::CopyId::placeholder(),
            }),
        );
        let alternate_target = tx
            .repo_mut()
            .new_commit(vec![current.id().clone()], tree.write_tree().await?)
            .write()
            .await?;
        let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(alternate_target.tree());
        tree.set_or_remove(
            old_path.to_owned(),
            Some(jj_lib::backend::TreeValue::GitSubmodule(
                jj_lib::backend::CommitId::from_bytes(alternate_next_pin.as_bytes()),
            )),
        );
        let alternate_next_target = tx
            .repo_mut()
            .new_commit(
                vec![alternate_target.id().clone()],
                tree.write_tree().await?,
            )
            .write()
            .await?;
        let file = testutils::write_file(repo.store(), old_path, "ordinary replacement\n");
        let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(current.tree());
        tree.set_or_remove(
            old_path.to_owned(),
            Some(jj_lib::backend::TreeValue::File {
                id: file,
                executable: false,
                copy_id: jj_lib::backend::CopyId::placeholder(),
            }),
        );
        let replacement = tx
            .repo_mut()
            .new_commit(vec![current.id().clone()], tree.write_tree().await?)
            .write()
            .await?;
        tx.commit("prepare module path rename fixture").await?;
        loader.owner_metadata().unwrap().commit()?;
        testutils::TestResult::Ok((
            current.id().hex(),
            target.id().hex(),
            alternate_target.id().hex(),
            alternate_next_target.id().hex(),
            replacement.id().hex(),
        ))
    })?;
    parent.run_jj(["status"]).success();
    let before_rename = database.snapshot()?.generation();
    parent
        .run_jj(["restore", "--from", &renamed_revision])
        .success();
    assert_eq!(database.snapshot()?.generation(), before_rename + 1);
    assert!(!root.join("child").exists());
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("renamed/file"))?
            .persistent_id()?,
        identity
    );
    parent
        .run_jj(["restore", "--from", &original_revision])
        .success();
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
            .persistent_id()?,
        identity
    );
    parent.run_jj(["submodule", "unload", "child"]).success();
    parent
        .run_jj(["restore", "--from", &renamed_revision])
        .success();
    parent.run_jj(["submodule", "load", "renamed"]).success();
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("renamed/file"))?
            .persistent_id()?,
        identity
    );
    parent
        .run_jj(["restore", "--from", &original_revision])
        .success();
    parent.run_jj(["status"]).success();
    let before_source = database.snapshot()?.generation();
    let alternate_offline = env.env_root().join("alternate-offline.git");
    std::fs::rename(alternate.path(), &alternate_offline)?;
    let unavailable = parent.run_jj(["restore", "--from", &alternate_revision]);
    assert!(!unavailable.status.success(), "{unavailable}");
    assert_eq!(database.snapshot()?.generation(), before_source);
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "source contents\n"
    );
    assert!(database.pending_preparation()?.is_none());
    std::fs::rename(&alternate_offline, alternate.path())?;
    parent
        .run_jj(["restore", "--from", &alternate_revision])
        .success();
    assert_eq!(database.snapshot()?.generation(), before_source + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "alternate source\n"
    );
    let alternate_identity =
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
            .persistent_id()?;
    let alternate_directory_identity =
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child"))?.persistent_id()?;
    std::fs::rename(alternate.path(), &alternate_offline)?;
    let source_offline = env.env_root().join("source-offline.git");
    std::fs::rename(source.path(), &source_offline)?;
    for (revision, expected_identity) in [
        (&original_revision, identity),
        (&alternate_revision, alternate_identity),
        (&original_revision, identity),
    ] {
        let before = database.snapshot()?.generation();
        parent.run_jj(["restore", "--from", revision]).success();
        assert_eq!(database.snapshot()?.generation(), before + 1);
        assert_eq!(
            jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
                .persistent_id()?,
            expected_identity
        );
    }
    let before = database.snapshot()?.generation();
    parent
        .run_jj(["restore", "--from", &alternate_next_revision])
        .success();
    assert_eq!(database.snapshot()?.generation(), before + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "alternate next\n"
    );
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child"))?.persistent_id()?,
        alternate_directory_identity
    );
    parent
        .run_jj(["restore", "--from", &original_revision])
        .success();
    std::fs::rename(&source_offline, source.path())?;
    std::fs::rename(&alternate_offline, alternate.path())?;
    let before = database.snapshot()?.generation();
    parent
        .run_jj(["restore", "--from", &replacement_revision])
        .success();
    assert_eq!(database.snapshot()?.generation(), before + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child"))?,
        "ordinary replacement\n"
    );
    parent
        .run_jj(["restore", "--from", &original_revision])
        .success();
    parent.run_jj(["submodule", "load", "child"]).success();
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
            .persistent_id()?,
        identity
    );
    let before = database.snapshot()?.generation();
    parent.run_jj(["restore", "--from", "root()"]).success();
    assert_eq!(database.snapshot()?.generation(), before + 1);
    assert!(!root.join("child").exists());
    parent
        .run_jj(["restore", "--from", &original_revision])
        .success();
    parent.run_jj(["submodule", "load", "child"]).success();
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
            .persistent_id()?,
        identity
    );
    std::fs::write(root.join("child/ignored"), "keep ignored contents\n")?;
    let refused = parent.run_jj(["submodule", "remove", "child"]);
    assert!(!refused.status.success(), "{refused}");
    assert!(
        refused.stderr.raw().contains("untracked or ignored"),
        "{refused}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("child/ignored"))?,
        "keep ignored contents\n"
    );
    std::fs::remove_file(root.join("child/ignored"))?;
    std::fs::write(root.join("child/file"), "unpublished module draft\n")?;
    let refused = parent.run_jj(["submodule", "remove", "child"]);
    assert!(!refused.status.success(), "{refused}");
    assert!(refused.stderr.raw().contains("unpublished"), "{refused}");
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "unpublished module draft\n"
    );
    parent
        .run_jj(["submodule", "load", "child", "--revision", "main"])
        .success();
    parent.run_jj(["status"]).success();
    let before_remove = database.snapshot()?.generation();
    parent.run_jj(["submodule", "remove", "child"]).success();
    assert_eq!(database.snapshot()?.generation(), before_remove + 1);
    assert!(!root.join("child").exists());
    assert!(
        jj_lib::submodule::ModulesFile::load(&root)?
            .modules()?
            .is_empty()
    );
    parent.run_jj(["status"]).success();
    let offline = env.env_root().join("offline.git");
    std::fs::rename(source.path(), &offline)?;
    let before_recreate = database.snapshot()?.generation();
    parent
        .run_jj(["submodule", "add", source.path().to_str().unwrap(), "child"])
        .success();
    assert_eq!(database.snapshot()?.generation(), before_recreate + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "source contents\n"
    );
    std::fs::rename(&offline, source.path())?;
    assert!(!root.join("child/.kk").exists());
    assert!(!root.join("child/.git").exists());
    std::fs::create_dir(root.join("child/.kk"))?;
    std::fs::write(
        root.join("child/.kk/history"),
        "independent history must survive\n",
    )?;
    let refused = parent.run_jj(["submodule", "remove", "child"]);
    assert!(!refused.status.success(), "{refused}");
    assert!(
        refused
            .stderr
            .raw()
            .contains("independent repository metadata"),
        "{refused}"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("child/.kk/history"))?,
        "independent history must survive\n"
    );
    Ok(())
}

#[test]
fn test_managed_load_workspace_maintenance_preserves_module_state() -> testutils::TestResult {
    let env = TestEnvironment::default();
    let source = testutils::git::init_bare(env.env_root().join("source.git"));
    testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"shared contents\n",
        "initial",
        &[],
    );
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    let root = env.env_root().join("owned");
    std::fs::create_dir(&root)?;
    pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
        &testutils::user_settings(),
        &root,
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
        &jj_lib::default_backend_factories::default_backend_factories(),
    ))?;
    let parent = env.work_dir("owned");
    parent
        .run_jj(["submodule", "add", source.path().to_str().unwrap(), "child"])
        .success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../linked"])
        .success();
    let linked = env.work_dir("linked");
    linked.run_jj(["submodule", "load"]).success();
    let locator = std::fs::read(linked.root().join(".kk/working_copy/owner"))?;
    linked.run_jj(["workspace", "rename", "renamed"]).success();
    assert_eq!(
        std::fs::read(linked.root().join(".kk/working_copy/owner"))?,
        locator
    );
    parent.run_jj(["workspace", "forget", "renamed"]).success();
    linked.write_file("child/file", "unsnapshotted child edit\n");
    linked.write_file("untracked", "untracked parent edit\n");
    // Repair must use owner checkout state while preserving unsnapshotted files.
    std::fs::write(linked.root().join(".kk/repo"), "missing-repository")?;
    parent
        .run_jj(["workspace", "repair", "../linked"])
        .success();
    assert_eq!(
        std::fs::read_to_string(linked.root().join("child/file"))?,
        "unsnapshotted child edit\n"
    );
    assert_eq!(
        std::fs::read_to_string(linked.root().join("untracked"))?,
        "untracked parent edit\n"
    );
    assert_eq!(
        std::fs::read(linked.root().join(".kk/working_copy/owner"))?,
        locator
    );
    linked.run_jj(["status"]).success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../prunable"])
        .success();
    let prunable = env.work_dir("prunable");
    prunable.run_jj(["submodule", "load"]).success();
    prunable.write_file("child/file", "preserve after prune\n");
    std::fs::remove_dir_all(prunable.root().join(".kk"))?;
    parent.run_jj(["workspace", "prune"]).success();
    assert_eq!(
        std::fs::read_to_string(prunable.root().join("child/file"))?,
        "preserve after prune\n"
    );
    assert!(!linked.root().join("child/.kk").exists());
    assert!(!linked.root().join("child/.git").exists());
    let names = parent
        .run_jj(["workspace", "list", "-T", "name ++ \"\\n\""])
        .success()
        .stdout
        .into_raw();
    assert!(names.lines().any(|name| name == "renamed"), "{names}");
    assert!(!names.lines().any(|name| name == "prunable"), "{names}");
    Ok(())
}

fn assert_managed_module_contents(
    root: &std::path::Path,
    source: &std::path::Path,
    expected: &[(&str, &str)],
) -> testutils::TestResult {
    pollster::block_on(async {
        use jj_lib::metadata::ROOT;
        let settings = testutils::user_settings();
        let factories = jj_lib::default_backend_factories::default_backend_factories();
        let repository = root.join(".kk/repo");
        let loader =
            factories.load_repo(&settings, &repository)?;
        let owner = loader.owner_metadata().unwrap();
        let names = jj_lib::managed_workspace_store::ManagedWorkspaceStore::new(
            repository.clone(),
            owner.scope(ROOT, ROOT),
        );
        for &(name, contents) in expected {
            let workspace = names
                .workspace_id(jj_lib::ref_name::WorkspaceName::new(name))?
                .unwrap();
            let registry = jj_lib::submodule::managed::ManagedModules::new(
                repository.clone(),
                workspace,
                owner.clone(),
            );
            let id = registry
                .find(ROOT, "child", source.to_str().unwrap())?
                .unwrap()
                .id;
            let pin =
                jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy::loaded_commit(
                    &registry.scope(id),
                )?
                .unwrap();
            let store = registry.load_store(id, &settings)?;
            let commit = store.get_commit_async(&pin).await?;
            let path = jj_lib::repo_path::RepoPath::from_internal_string("file")?;
            let value = commit.tree().path_value(path).await?;
            let Some(jj_lib::backend::TreeValue::File { id, .. }) = value.as_normal() else {
                panic!("missing snapshotted file for {name}");
            };
            assert_eq!(testutils::read_file(&store, path, id), contents.as_bytes());
        }
        testutils::TestResult::Ok(())
    })
}

#[test]
fn test_managed_load_concurrent_workspaces_share_source() -> testutils::TestResult {
    let env = TestEnvironment::default();
    let source = testutils::git::init_bare(env.env_root().join("source.git"));
    let pin = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"shared source contents\n",
        "initial",
        &[],
    )
    .commit_id;
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    let origin = testutils::git::init_bare(env.env_root().join("origin.git"));
    let declared = testutils::git::add_commit(
        &origin,
        "refs/heads/main",
        ".gitmodules",
        format!(
            "[submodule \"child\"]\npath = child\nurl = {}\n",
            source.path().display()
        )
        .as_bytes(),
        "declaration",
        &[],
    )
    .commit_id;
    let mut tree = origin.find_commit(declared)?.tree()?.edit()?;
    tree.upsert("child", gix::object::tree::EntryKind::Commit, pin)?;
    testutils::git::write_commit(
        &origin,
        "refs/heads/main",
        tree.write()?.detach(),
        "module pin",
        &[declared],
    );
    testutils::git::set_symbolic_reference(&origin, "HEAD", "refs/heads/main");
    let root = env.env_root().join("owned");
    std::fs::create_dir(&root)?;
    pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
        &testutils::user_settings(),
        &root,
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
        &jj_lib::default_backend_factories::default_backend_factories(),
    ))?;
    let parent = env.work_dir("owned");
    parent
        .run_jj(["remote", "add", "origin", origin.path().to_str().unwrap()])
        .success();
    parent.run_jj(["fetch"]).success();
    parent.run_jj(["new", "main@origin"]).success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../one"])
        .success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../two"])
        .success();
    env.work_dir("one").run_jj(["status"]).success();
    env.work_dir("two").run_jj(["status"]).success();
    let mut one = env.new_jj_cmd();
    one.current_dir(env.work_dir("one").root())
        .args(["submodule", "load"]);
    let mut two = env.new_jj_cmd();
    two.current_dir(env.work_dir("two").root())
        .args(["submodule", "load"]);
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            one.assert().success();
        });
        let second = scope.spawn(|| {
            barrier.wait();
            two.assert().success();
        });
        first.join().unwrap();
        second.join().unwrap();
    });
    for directory in ["one", "two"] {
        let root = env.work_dir(directory).root().to_owned();
        assert_eq!(
            std::fs::read_to_string(root.join("child/file"))?,
            "shared source contents\n"
        );
        assert!(!root.join("child/.kk").exists());
        assert!(!root.join("child/.git").exists());
    }
    let stores = std::fs::read_dir(root.join(".kk/repo/submodules/objects"))?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(stores.len(), 1);
    std::fs::write(
        env.work_dir("one").root().join("child/file"),
        "one workspace change\n",
    )?;
    std::fs::write(
        env.work_dir("two").root().join("child/file"),
        "two workspace change\n",
    )?;
    let mut one = env.new_jj_cmd();
    one.current_dir(env.work_dir("one").root()).arg("status");
    let mut two = env.new_jj_cmd();
    two.current_dir(env.work_dir("two").root()).arg("status");
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            one.assert().success();
        });
        let second = scope.spawn(|| {
            barrier.wait();
            two.assert().success();
        });
        first.join().unwrap();
        second.join().unwrap();
    });
    assert_eq!(
        std::fs::read_to_string(env.work_dir("one").root().join("child/file"))?,
        "one workspace change\n"
    );
    assert_eq!(
        std::fs::read_to_string(env.work_dir("two").root().join("child/file"))?,
        "two workspace change\n"
    );
    assert_managed_module_contents(
        &root,
        source.path(),
        &[
            ("one", "one workspace change\n"),
            ("two", "two workspace change\n"),
        ],
    )?;
    std::fs::write(
        env.work_dir("one").root().join("child/file"),
        "same workspace concurrent change\n",
    )?;
    let mut first_status = env.new_jj_cmd();
    first_status
        .current_dir(env.work_dir("one").root())
        .arg("status");
    let mut second_status = env.new_jj_cmd();
    second_status
        .current_dir(env.work_dir("one").root())
        .arg("status");
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            barrier.wait();
            first_status.assert().success();
        });
        let second = scope.spawn(|| {
            barrier.wait();
            second_status.assert().success();
        });
        first.join().unwrap();
        second.join().unwrap();
    });
    assert_eq!(
        std::fs::read_to_string(env.work_dir("one").root().join("child/file"))?,
        "same workspace concurrent change\n"
    );
    assert_managed_module_contents(
        &root,
        source.path(),
        &[
            ("one", "same workspace concurrent change\n"),
            ("two", "two workspace change\n"),
        ],
    )?;
    Ok(())
}

#[test]
fn test_managed_load_updates_nested_pins_in_one_publication() -> testutils::TestResult {
    let (env, url, leaf) = nested_fixture();
    let source = gix::open(&url)?;
    let original = gix::ObjectId::from_hex(leaf.as_bytes())?;
    let next = testutils::git::add_commit(
        &source,
        "refs/heads/leaf",
        "file",
        b"nested next\n",
        "next leaf",
        &[original],
    )
    .commit_id;
    let root = env.env_root().join("owned");
    std::fs::create_dir(&root)?;
    let settings = testutils::user_settings();
    pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
        &settings,
        &root,
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
        &jj_lib::default_backend_factories::default_backend_factories(),
    ))?;
    let parent = env.work_dir("owned");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["status"]).success();
    let database =
        jj_lib::metadata::MetadataStore::load(&root.join(".kk/repo/metadata.db"), false)?;
    let initial = database.snapshot()?.generation();
    std::fs::write(
        root.join("child/nested/local"),
        "keep nested local contents\n",
    )?;
    let refused = parent.run_jj(["submodule", "load", "child", "--recursive"]);
    assert!(!refused.status.success(), "{refused}");
    assert_eq!(database.snapshot()?.generation(), initial);
    assert_eq!(
        std::fs::read_to_string(root.join("child/nested/local"))?,
        "keep nested local contents\n"
    );
    std::fs::remove_file(root.join("child/nested/local"))?;
    let offline = env.env_root().join("offline.git");
    std::fs::rename(&url, &offline)?;
    let unavailable = parent.run_jj(["submodule", "load", "child", "--recursive"]);
    assert!(!unavailable.status.success(), "{unavailable}");
    assert_eq!(database.snapshot()?.generation(), initial);
    assert_eq!(std::fs::read_dir(root.join("child/nested"))?.count(), 0);
    assert!(database.pending_preparation()?.is_none());
    std::fs::rename(&offline, &url)?;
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
    assert_eq!(database.snapshot()?.generation(), initial + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child/nested/file"))?,
        "original\n"
    );
    parent.run_jj(["submodule", "unload", "child"]).success();
    let cached = database.snapshot()?.generation();
    parent
        .run_jj(["submodule", "load", "child", "--recursive"])
        .success();
    assert_eq!(database.snapshot()?.generation(), cached + 1);
    parent.run_jj(["submodule", "unload", "child"]).success();
    let caches = std::fs::read_dir(root.join(".kk/managed-cache/unloaded"))?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(caches.len(), 1);
    std::fs::remove_dir_all(caches[0].path())?;
    parent.run_jj(["status"]).success();
    let missing = database.snapshot()?.generation();
    std::fs::rename(&url, &offline)?;
    parent
        .run_jj(["submodule", "load", "child", "--recursive"])
        .success();
    assert_eq!(database.snapshot()?.generation(), missing + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child/nested/file"))?,
        "original\n"
    );
    std::fs::rename(&offline, &url)?;
    parent.run_jj(["status"]).success();
    let previous = source.head_commit()?.id;
    let mut tree = source.head_commit()?.tree()?.edit()?;
    tree.upsert("nested", gix::object::tree::EntryKind::Commit, next)?;
    let tree_id = tree.write()?.detach();
    testutils::git::write_commit(
        &source,
        "refs/heads/main",
        tree_id,
        "Advance nested pin",
        &[previous],
    );

    let before = database.snapshot()?.generation();
    let identity = jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/nested"))?
        .persistent_id()?;
    parent
        .run_jj(["submodule", "load", "child", "--revision", "main"])
        .success();
    assert_eq!(database.snapshot()?.generation(), before + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child/nested/file"))?,
        "nested next\n"
    );
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/nested"))?
            .persistent_id()?,
        identity
    );
    assert!(!root.join("child/nested/.kk").exists());
    assert!(database.pending_preparation()?.is_none());
    let selected = current(&env, "owned");
    parent.run_jj(["status"]).success();
    assert_eq!(current(&env, "owned"), selected);
    parent.run_jj(["submodule", "unload", "child"]).success();
    let unloaded = database.snapshot()?.generation();
    parent
        .run_jj([
            "submodule",
            "load",
            "child",
            "--revision",
            &previous.to_string(),
            "--recursive",
        ])
        .success();
    assert_eq!(database.snapshot()?.generation(), unloaded + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child/nested/file"))?,
        "original\n"
    );
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/nested"))?
            .persistent_id()?,
        identity
    );
    assert!(database.pending_preparation()?.is_none());
    Ok(())
}

#[test]
fn test_managed_load_initializes_from_owner_gitlink() -> testutils::TestResult {
    use jj_lib::backend::CommitId;
    use jj_lib::backend::TreeValue;
    use jj_lib::default_backend_factories::default_backend_factories;
    use jj_lib::metadata::MetadataStore;
    use jj_lib::object_id::ObjectId as _;
    use jj_lib::ref_name::WorkspaceName;
    use jj_lib::repo::Repo as _;
    use jj_lib::repo_path::RepoPath;

    let env = TestEnvironment::default();
    let source = testutils::git::init_bare(env.env_root().join("source.git"));
    let pin = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"remote contents\n",
        "initial",
        &[],
    )
    .commit_id;
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    let root = env.env_root().join("parent");
    std::fs::create_dir(&root)?;
    let settings = testutils::user_settings();
    pollster::block_on(async {
        let factories = default_backend_factories();
        let (mut workspace, repo) = jj_lib::workspace::Workspace::init_owned_internal_git(
            &settings,
            &root,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
            &factories,
        )
        .await?;
        let current = repo
            .store()
            .get_commit_async(
                repo.view()
                    .get_wc_commit_id(WorkspaceName::DEFAULT)
                    .unwrap(),
            )
            .await?;
        let modules_path = RepoPath::from_internal_string(".gitmodules")?;
        let text = format!(
            "[submodule \"child\"]\npath = child\nurl = {url}\n[submodule \"other\"]\npath = other\nurl = {url}\n",
            url = source.path().display()
        );
        let file = testutils::write_file(repo.store(), modules_path, &text);
        let mut builder = jj_lib::merged_tree_builder::MergedTreeBuilder::new(current.tree());
        builder.set_or_remove(
            modules_path.to_owned(),
            Some(TreeValue::File {
                id: file,
                executable: false,
                copy_id: jj_lib::backend::CopyId::placeholder(),
            }),
        );
        builder.set_or_remove(
            RepoPath::from_internal_string("child")?.to_owned(),
            Some(TreeValue::GitSubmodule(CommitId::from_bytes(
                pin.as_bytes(),
            ))),
        );
        builder.set_or_remove(
            RepoPath::from_internal_string("other")?.to_owned(),
            Some(TreeValue::GitSubmodule(CommitId::from_bytes(
                pin.as_bytes(),
            ))),
        );
        let mut tx = repo.start_transaction();
        let commit = tx
            .repo_mut()
            .rewrite_commit(&current)
            .await
            .set_tree(builder.write_tree().await?)
            .write()
            .await?;
        tx.repo_mut()
            .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), commit.id().clone())?;
        tx.repo_mut().rebase_descendants().await?;
        let updated = tx.commit("declare unloaded module").await?;
        workspace
            .check_out(updated.op_id().clone(), Some(&current.tree()), &commit)
            .await?;
        repo.loader().owner_metadata().unwrap().commit()?;
        testutils::TestResult::Ok(())
    })?;
    env.work_dir("parent").run_jj(["status"]).success();
    let database = MetadataStore::load(&root.join(".kk/repo/metadata.db"), false)?;
    let before = database.snapshot()?.generation();
    let parent = env.work_dir("parent");
    std::fs::create_dir_all(root.join("child"))?;
    std::fs::write(root.join("child/local"), "keep local contents\n")?;
    let refused = parent.run_jj(["submodule", "load", "child"]);
    assert!(!refused.status.success(), "{refused}");
    assert!(refused.stderr.raw().contains("not empty"), "{refused}");
    assert_eq!(
        std::fs::read_to_string(root.join("child/local"))?,
        "keep local contents\n"
    );
    assert_eq!(database.snapshot()?.generation(), before);
    std::fs::remove_file(root.join("child/local"))?;

    let offline = env.env_root().join("offline.git");
    std::fs::rename(source.path(), &offline)?;
    let unavailable = parent.run_jj(["submodule", "load", "child"]);
    assert!(!unavailable.status.success(), "{unavailable}");
    assert_eq!(database.snapshot()?.generation(), before);
    assert_eq!(std::fs::read_dir(root.join("child"))?.count(), 0);
    std::fs::rename(&offline, source.path())?;
    parent
        .run_jj(["submodule", "load", "child", "--revision", &pin.to_string()])
        .success();
    assert_eq!(database.snapshot()?.generation(), before + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "remote contents\n"
    );
    assert!(!root.join("child/.kk").exists());
    assert!(!root.join("child/.git").exists());
    let listed = parent.run_jj(["submodule", "list"]).success();
    assert!(listed.stdout.raw().starts_with("synced child "), "{listed}");
    let loaded = current(&env, "parent");
    parent.run_jj(["status"]).success();
    assert_eq!(current(&env, "parent"), loaded);
    std::fs::remove_dir_all(root.join("child"))?;
    let missing = database.snapshot()?.generation();
    parent
        .run_jj(["submodule", "load", "child", "--revision", &pin.to_string()])
        .success();
    assert_eq!(database.snapshot()?.generation(), missing + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "remote contents\n"
    );
    let identity = jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
        .persistent_id()?;
    parent.run_jj(["submodule", "unload", "child"]).success();
    let unloaded = database.snapshot()?.generation();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(database.snapshot()?.generation(), unloaded + 1);
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
            .persistent_id()?,
        identity
    );
    assert_eq!(
        std::fs::read_to_string(root.join("other/file"))?,
        "remote contents\n"
    );
    assert!(!root.join("other/.kk").exists());
    assert!(!root.join("other/.git").exists());
    let next_pin = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"remote next contents\n",
        "next",
        &[pin],
    )
    .commit_id;
    parent.run_jj(["status"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    let before_revision = database.snapshot()?.generation();
    parent
        .run_jj(["submodule", "load", "child", "--revision", "main"])
        .success();
    assert_eq!(database.snapshot()?.generation(), before_revision + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "remote next contents\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("other/file"))?,
        "remote contents\n"
    );
    let selected = current(&env, "parent");
    parent.run_jj(["status"]).success();
    assert_eq!(current(&env, "parent"), selected);
    let directory_identity =
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child"))?.persistent_id()?;
    parent.run_jj(["submodule", "unload", "child"]).success();
    parent
        .run_jj(["restore", "--from", &loaded, "child"])
        .success();
    parent.run_jj(["status"]).success();
    std::fs::rename(source.path(), &offline)?;
    let before_cached_load = database.snapshot()?.generation();
    parent.run_jj(["submodule", "load", "child"]).success();
    assert_eq!(database.snapshot()?.generation(), before_cached_load + 1);
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child"))?.persistent_id()?,
        directory_identity
    );
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "remote next contents\n"
    );
    parent
        .run_jj([
            "submodule",
            "load",
            "child",
            "--revision",
            &next_pin.to_string(),
        ])
        .success();
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "remote next contents\n"
    );
    parent
        .run_jj(["submodule", "load", "child", "--revision", &pin.to_string()])
        .success();
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "remote contents\n"
    );
    parent.run_jj(["submodule", "unload", "other"]).success();
    let caches = std::fs::read_dir(root.join(".kk/managed-cache/unloaded"))?
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(caches.len(), 1);
    std::fs::remove_dir_all(caches[0].path())?;
    parent.run_jj(["status"]).success();
    let before_missing_cache = database.snapshot()?.generation();
    parent.run_jj(["submodule", "load", "other"]).success();
    assert_eq!(database.snapshot()?.generation(), before_missing_cache + 1);
    assert_eq!(
        std::fs::read_to_string(root.join("other/file"))?,
        "remote contents\n"
    );
    std::fs::rename(&offline, source.path())?;
    assert!(!root.join("child/.kk").exists());
    assert!(!root.join("child/.git").exists());
    let prepared_operation = pollster::block_on(async {
        use jj_lib::metadata::ROOT;
        use jj_lib::submodule::managed::ManagedModules;
        use jj_lib::submodule::managed_update::ManagedModuleUpdate;
        use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;
        use jj_lib::workspace::WorkspaceLoaderFactory as _;
        let factories = default_backend_factories();
        let workspace = jj_lib::workspace::DefaultWorkspaceLoaderFactory
            .create(&root)?
            .load(
                &settings,
                &factories,
                &jj_lib::default_backend_factories::default_working_copy_factories(),
            )?;
        let repo = workspace.repo_loader().load_at_head(None).await?;
        let owner = repo.loader().owner_metadata().unwrap().clone();
        let names = jj_lib::managed_workspace_store::ManagedWorkspaceStore::new(
            root.join(".kk/repo"),
            owner.scope(ROOT, ROOT),
        );
        let workspace_id = names.workspace_id(WorkspaceName::DEFAULT)?.unwrap();
        let registry = ManagedModules::new(root.join(".kk/repo"), workspace_id, owner.clone());
        let id = registry
            .find(ROOT, "child", source.path().to_str().unwrap())?
            .unwrap()
            .id;
        let target = CommitId::from_bytes(next_pin.as_bytes());
        let child = registry
            .load_store(id, &settings)?
            .get_commit_async(&target)
            .await?;
        ManagedModuleWorkingCopy::prepare_pin(&registry.scope(id), &target)?;
        let mut states = jj_lib::submodule::SubmoduleStates::load_managed(&registry.scope(ROOT))?;
        if let Some(mut state) = states.modules.get_mut("child") {
            state.checkout = Some(child.id().hex());
            state.recorded = Some(child.id().hex());
            state.observed_change = Some(child.change_id().reverse_hex());
        }
        states.save_managed(&registry.scope(ROOT))?;
        let current = repo
            .store()
            .get_commit_async(
                repo.view()
                    .get_wc_commit_id(WorkspaceName::DEFAULT)
                    .unwrap(),
            )
            .await?;
        let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(current.tree());
        tree.set_or_remove(
            RepoPath::from_internal_string("child")?.to_owned(),
            Some(TreeValue::GitSubmodule(target.clone())),
        );
        let root_path = RepoPath::from_internal_string("root-file")?;
        let root_file = testutils::write_file(repo.store(), root_path, "intended root contents\n");
        tree.set_or_remove(
            root_path.to_owned(),
            Some(TreeValue::File {
                id: root_file,
                executable: false,
                copy_id: jj_lib::backend::CopyId::placeholder(),
            }),
        );
        let mut tx = repo.start_transaction();
        let commit = tx
            .repo_mut()
            .rewrite_commit(&current)
            .await
            .set_tree(tree.write_tree().await?)
            .write()
            .await?;
        tx.repo_mut()
            .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), commit.id().clone())?;
        tx.repo_mut().rebase_descendants().await?;
        let updated = tx.commit("interrupted module checkout").await?;
        let mut update =
            ManagedModuleUpdate::lock(&root, root.join(".kk/repo"), workspace_id, owner.clone())?;
        update
            .prepare_owner(
                &[(id, target)],
                &settings,
                updated.loader(),
                &commit,
                updated.op_id(),
            )
            .await?;
        std::fs::write(
            root.join("root-file"),
            "user edit after parent checkout interruption\n",
        )?;
        std::fs::write(
            root.join("child/file"),
            "user edit after checkout interruption\n",
        )?;
        owner.abort();
        testutils::TestResult::Ok(updated.op_id().clone())
    })?;
    assert!(database.pending_preparation()?.is_some());
    parent.run_jj(["status"]).success();
    assert!(database.pending_preparation()?.is_none());
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "user edit after checkout interruption\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("root-file"))?,
        "user edit after parent checkout interruption\n"
    );
    let history = parent
        .run_jj(["op", "log", "--no-graph", "-T", "id ++ '\n'"])
        .success();
    assert!(
        history.stdout.raw().contains(&prepared_operation.hex()),
        "{history}"
    );
    parent
        .run_jj(["restore", "--from", &selected, "child"])
        .success();
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "remote next contents\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("root-file"))?,
        "user edit after parent checkout interruption\n"
    );
    let restored = current(&env, "parent");
    parent.run_jj(["status"]).success();
    assert_eq!(current(&env, "parent"), restored);
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    assert!(!root.join(".kk/repo/submodules/format").exists());
    assert!(!root.join("child/.kk").exists());
    Ok(())
}

#[test]
fn test_managed_status_snapshots_child_in_one_owner_transaction() -> testutils::TestResult {
    managed_status_snapshots_child(false)
}

#[test]
#[cfg(unix)]
fn test_managed_status_persists_initial_scan_boundary() -> testutils::TestResult {
    use jj_lib::metadata::MetadataStore;
    use jj_lib::metadata::ROOT;

    let env = TestEnvironment::default();
    let source = testutils::git::init_bare(env.env_root().join("source.git"));
    testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"original\n",
        "initial",
        &[],
    );
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    let root = env.env_root().join("owned");
    std::fs::create_dir(&root)?;
    pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
        &testutils::user_settings(),
        &root,
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
        &jj_lib::default_backend_factories::default_backend_factories(),
    ))?;
    let parent = env.work_dir("owned");
    parent
        .run_jj(["submodule", "add", source.path().to_str().unwrap(), "child"])
        .success();
    let database = MetadataStore::load(&root.join(".kk/repo/metadata.db"), false)?;
    let ids = database.snapshot()?.object_keys(ROOT, "modules", b"")?;
    assert_eq!(ids.len(), 1);
    let module: [u8; 16] = ids[0].as_slice().try_into()?;
    let workspace: [u8; 16] = std::fs::read(root.join(".kk/working_copy/owner"))?
        .try_into()
        .unwrap();
    let boundary = || -> testutils::TestResult<i64> {
        let bytes = database
            .snapshot()?
            .record(module, workspace, "snapshot-mtime", b"")?
            .unwrap();
        Ok(i64::from_le_bytes(bytes.as_slice().try_into()?))
    };
    assert_eq!(boundary()?, 0);
    let before = parent
        .run_jj([
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "commit_id",
        ])
        .success();
    let status = || {
        parent.run_jj_with(|command| {
            command
                .env_remove("KK_RANDOMNESS_SEED")
                .env_remove("KK_TIMESTAMP")
                .env_remove("KK_OP_TIMESTAMP")
                .arg("status")
        })
    };
    let generation = database.snapshot()?.generation();
    std::thread::sleep(std::time::Duration::from_millis(2));
    status().success();
    let module_name: String = module.iter().map(|byte| format!("{byte:02x}")).collect();
    let marker = root
        .join(".kk/managed-cache")
        .join(module_name)
        .join("tree_state.timestamp");
    let identity = jj_lib::file_util::FileIdentity::from_symlink_path(&marker)?.persistent_id()?;
    assert_eq!(boundary()?, 0);
    assert_eq!(database.snapshot()?.generation(), generation);
    status().success();
    status().success();
    assert_eq!(database.snapshot()?.generation(), generation);
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(&marker)?.persistent_id()?,
        identity
    );
    let after = parent
        .run_jj([
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "commit_id",
        ])
        .success();
    assert_eq!(before.stdout.raw(), after.stdout.raw());
    assert_eq!(std::fs::read(root.join("child/file"))?, b"original\n");
    Ok(())
}

#[test]
fn test_managed_status_snapshots_multiple_modules_atomically() -> testutils::TestResult {
    use jj_lib::repo::Repo as _;

    let env = TestEnvironment::default();
    let source = testutils::git::init_bare(env.env_root().join("source.git"));
    testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"original\n",
        "initial",
        &[],
    );
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    let root = env.env_root().join("owned");
    std::fs::create_dir(&root)?;
    let settings = testutils::user_settings();
    pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
        &settings,
        &root,
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
        &jj_lib::default_backend_factories::default_backend_factories(),
    ))?;
    let parent = env.work_dir("owned");
    for index in 0..8 {
        let name = format!("child{index}");
        parent
            .run_jj(["submodule", "add", source.path().to_str().unwrap(), &name])
            .success();
    }
    let database =
        jj_lib::metadata::MetadataStore::load(&root.join(".kk/repo/metadata.db"), false)?;
    let before = database.snapshot()?.generation();
    for index in 0..8 {
        std::fs::write(
            root.join(format!("child{index}/file")),
            format!("edit for child{index}\n"),
        )?;
    }
    std::fs::create_dir(root.join("child2/.kk"))?;
    let rejected =
        parent.run_jj_with(|command| command.env_remove("KK_RANDOMNESS_SEED").arg("status"));
    assert!(!rejected.status.success(), "{rejected}");
    assert!(
        rejected
            .stderr
            .raw()
            .contains("independent repository metadata"),
        "{rejected}"
    );
    assert_eq!(database.snapshot()?.generation(), before);
    assert!(database.pending_preparation()?.is_none());
    std::fs::remove_dir(root.join("child2/.kk"))?;
    parent
        .run_jj_with(|command| command.env_remove("KK_RANDOMNESS_SEED").arg("status"))
        .success();
    assert_eq!(database.snapshot()?.generation(), before + 1);

    let factories = jj_lib::default_backend_factories::default_backend_factories();
    let loader = factories.load_repo(&settings, &root.join(".kk/repo"))?;
    let repo = pollster::block_on(loader.load_at_head(None))?;
    let owner = loader.owner_metadata().unwrap();
    let names = jj_lib::managed_workspace_store::ManagedWorkspaceStore::new(
        root.join(".kk/repo"),
        owner.scope(jj_lib::metadata::ROOT, jj_lib::metadata::ROOT),
    );
    let workspace = names
        .workspace_id(jj_lib::ref_name::WorkspaceName::DEFAULT)?
        .unwrap();
    let modules = jj_lib::submodule::managed::ManagedModules::new(
        root.join(".kk/repo"),
        workspace,
        owner.clone(),
    );
    let current = repo.store().get_commit(
        repo.view()
            .get_wc_commit_id(jj_lib::ref_name::WorkspaceName::DEFAULT)
            .unwrap(),
    )?;
    for index in 0..8 {
        let name = format!("child{index}");
        let id = modules
            .find(
                jj_lib::metadata::ROOT,
                &name,
                source.path().to_str().unwrap(),
            )?
            .unwrap()
            .id;
        let pin = jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy::loaded_commit(
            &modules.scope(id),
        )?
        .unwrap();
        let path = jj_lib::repo_path::RepoPath::from_internal_string(&name)?;
        let value = pollster::block_on(current.tree().path_value(path))?;
        assert!(
            matches!(value.as_normal(), Some(jj_lib::backend::TreeValue::GitSubmodule(actual)) if actual == &pin)
        );
        let store = modules.load_store(id, &settings)?;
        let commit = store.get_commit(&pin)?;
        let path = jj_lib::repo_path::RepoPath::from_internal_string("file")?;
        let value = pollster::block_on(commit.tree().path_value(path))?;
        let Some(jj_lib::backend::TreeValue::File { id, .. }) = value.as_normal() else {
            panic!("missing snapshotted file");
        };
        let expected = format!("edit for {name}\n");
        assert_eq!(testutils::read_file(&store, path, id), expected.as_bytes());
        assert_eq!(
            std::fs::read(root.join(&name).join("file"))?,
            expected.as_bytes()
        );
        assert!(!root.join(&name).join(".kk").exists());
        assert!(!root.join(&name).join(".git").exists());
    }

    // macOS filesystems reject invalid UTF-8 names before snapshot can see them.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStringExt as _;
        let name = std::ffi::OsString::from_vec(b"invalid\xff".to_vec());
        for index in 0..8 {
            std::fs::write(root.join(format!("child{index}")).join(&name), "skipped")?;
        }
        let warnings = parent
            .run_jj_with(|command| command.env_remove("KK_RANDOMNESS_SEED").arg("status"))
            .success();
        assert_eq!(warnings.stderr.raw().matches("not valid UTF-8").count(), 8);
        let positions = (0..8)
            .map(|index| {
                warnings
                    .stderr
                    .raw()
                    .find(&format!("child{index}"))
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(
            positions.windows(2).all(|pair| pair[0] < pair[1]),
            "{warnings}"
        );
    }

    Ok(())
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_managed_status_with_watchman_uses_one_owner_query() -> testutils::TestResult {
    managed_status_snapshots_child(true)
}

fn managed_status_snapshots_child(watchman: bool) -> testutils::TestResult {
    use jj_lib::backend::TreeValue;
    use jj_lib::default_backend_factories::default_backend_factories;
    use jj_lib::metadata::MetadataStore;
    use jj_lib::metadata::ROOT;
    use jj_lib::object_id::ObjectId as _;
    use jj_lib::ref_name::WorkspaceName;
    use jj_lib::repo::Repo as _;
    use jj_lib::repo_path::RepoPath;
    use jj_lib::submodule::managed::ManagedModules;
    use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;

    let mut env = TestEnvironment::default();
    let root = env.env_root().join("parent");
    std::fs::create_dir(&root)?;
    if watchman {
        env.add_config("fsmonitor.backend = 'watchman'\nfsmonitor.watchman.register-snapshot-trigger = false\n");
        env.add_env_var(
            "KK_LOG",
            "jj_local_working_copy::fsmonitor=info,jj_cli::commands::submodule::managed_snapshot=debug",
        );
        std::fs::write(root.join(".watchmanconfig"), "{}\n")?;
    }
    let settings = testutils::user_settings();
    let (module_id, original_pin, child_change) = pollster::block_on(async {
        let factories = default_backend_factories();
        let (mut workspace, repo) = jj_lib::workspace::Workspace::init_owned_internal_git(
            &settings,
            &root,
            WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
            &factories,
        )
        .await?;
        let owner = repo.loader().owner_metadata().unwrap();
        let names = jj_lib::managed_workspace_store::ManagedWorkspaceStore::new(
            workspace.repo_path().to_owned(),
            owner.scope(ROOT, ROOT),
        );
        let workspace_id = names.workspace_id(WorkspaceName::DEFAULT)?.unwrap();
        let registry = ManagedModules::new(
            workspace.repo_path().to_owned(),
            workspace_id,
            owner.clone(),
        );
        let path = RepoPath::from_internal_string("child")?;
        let url = "https://example.invalid/child";
        let id = registry.register(ROOT, "child", url)?.id;
        registry.place(ROOT, path, id)?;
        let store = registry.initialize_store(id, &settings, gix::hash::Kind::Sha1)?;
        let disk = root.join("child");
        let cache = root
            .join(".kk/managed-cache")
            .join(jj_lib::hex_util::encode_hex(&id));
        std::fs::create_dir(&disk)?;
        std::fs::create_dir_all(&cache)?;
        let tree_settings =
            jj_lib::local_working_copy::TreeStateSettings::try_from_user_settings(&settings)?;
        let (mut module, _) = ManagedModuleWorkingCopy::initialize(
            store.clone(),
            disk.clone(),
            cache,
            &tree_settings,
            registry.scope(id),
            store.root_commit_id(),
        )
        .await?;
        std::fs::write(disk.join("file"), "original\n")?;
        let current = repo
            .store()
            .get_commit_async(
                repo.view()
                    .get_wc_commit_id(WorkspaceName::DEFAULT)
                    .unwrap(),
            )
            .await?;
        let (child, _) = module
            .snapshot(
                current.change_id(),
                &settings,
                &testutils::empty_snapshot_options(),
            )
            .await?;
        let modules_path = RepoPath::from_internal_string(".gitmodules")?;
        let text = format!("[submodule \"child\"]\npath = child\nurl = {url}\n");
        let file = testutils::write_file(repo.store(), modules_path, &text);
        let mut builder = jj_lib::merged_tree_builder::MergedTreeBuilder::new(current.tree());
        builder.set_or_remove(
            modules_path.to_owned(),
            Some(TreeValue::File {
                id: file,
                executable: false,
                copy_id: jj_lib::backend::CopyId::placeholder(),
            }),
        );
        builder.set_or_remove(
            path.to_owned(),
            Some(TreeValue::GitSubmodule(child.id().clone())),
        );
        let tree = builder.write_tree().await?;
        let mut tx = repo.start_transaction();
        let commit = tx
            .repo_mut()
            .rewrite_commit(&current)
            .await
            .set_tree(tree)
            .write()
            .await?;
        tx.repo_mut()
            .set_wc_commit(WorkspaceName::DEFAULT.to_owned(), commit.id().clone())?;
        tx.repo_mut().rebase_descendants().await?;
        let updated = tx.commit("initialize managed module fixture").await?;
        workspace
            .check_out(updated.op_id().clone(), Some(&current.tree()), &commit)
            .await?;
        let mut states = jj_lib::submodule::SubmoduleStates::load_managed(&registry.scope(ROOT))?;
        states.modules.insert(
            "child".into(),
            jj_lib::submodule::SubmoduleState {
                url: url.into(),
                checkout: Some(child.id().hex()),
                recorded: Some(child.id().hex()),
                observed_change: Some(child.change_id().reverse_hex()),
            },
        );
        states.save_managed(&registry.scope(ROOT))?;
        owner.commit()?;
        testutils::TestResult::Ok((id, child.id().clone(), child.change_id().clone()))
    })?;
    let database = MetadataStore::load(&root.join(".kk/repo/metadata.db"), false)?;
    let before = database.snapshot()?.generation();
    let stable_status = || {
        env.work_dir("parent").run_jj_with(|command| {
            command
                .env_remove("KK_RANDOMNESS_SEED")
                .env_remove("KK_TIMESTAMP")
                .env_remove("KK_OP_TIMESTAMP")
                .arg("status")
        })
    };
    std::fs::write(root.join("child/file"), "modified child contents\n")?;
    stable_status().success();
    assert_eq!(database.snapshot()?.generation(), before + 1);
    if watchman {
        let workspace_id: [u8; 16] = std::fs::read(root.join(".kk/working_copy/owner"))?
            .try_into()
            .expect("owner workspace identity");
        let file_token =
            database
                .snapshot()?
                .record(module_id, workspace_id, "file-cache-token", b"")?;
        assert!(file_token.is_some());
        let output = stable_status().success();
        let native_hit = "Reusing managed module without opening Git";
        assert!(output.stderr.raw().contains(native_hit), "{output}");
        assert_eq!(
            output
                .stderr
                .raw()
                .matches("Querying Watchman for changed files")
                .count(),
            1,
            "{output}"
        );
        let warm_generation = database.snapshot()?.generation();
        let proof = database
            .snapshot()?
            .record(module_id, workspace_id, "snapshot-proof", b"")?;
        stable_status().success();
        stable_status().success();
        assert_eq!(database.snapshot()?.generation(), warm_generation);
        assert_eq!(
            database
                .snapshot()?
                .record(module_id, workspace_id, "snapshot-proof", b"")?,
            proof,
            "Empty owner queries must not rewrite durable coverage proofs"
        );
        assert_eq!(
            database
                .snapshot()?
                .record(module_id, workspace_id, "file-cache-token", b"",)?,
            file_token,
            "Empty owner queries must reuse leaf file state across multiple cursors"
        );

        // Configuration outside the watched worktree must invalidate reuse.
        let descriptor = database
            .snapshot()?
            .object(ROOT, "modules", &module_id)?
            .unwrap();
        let descriptor: serde_json::Value = serde_json::from_slice(&descriptor)?;
        let native_git = root
            .join(".kk/repo")
            .join(descriptor["git_store"].as_str().unwrap())
            .join("git");
        let configure = |key: &str, value: &str| {
            assert!(
                std::process::Command::new("git")
                    .arg("--git-dir")
                    .arg(&native_git)
                    .args(["config", key, value])
                    .status()
                    .unwrap()
                    .success()
            );
        };
        let native_names = || -> testutils::TestResult<String> {
            let checkout = database
                .snapshot()?
                .record(module_id, workspace_id, "module-checkout", b"")?
                .unwrap();
            let checkout: serde_json::Value = serde_json::from_slice(&checkout)?;
            let bytes: Vec<u8> = checkout["commit"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_u64().unwrap().try_into().unwrap())
                .collect();
            let pin = jj_lib::hex_util::encode_hex(&bytes);
            let output = std::process::Command::new("git")
                .arg("--git-dir")
                .arg(&native_git)
                .args(["ls-tree", "--name-only", &pin])
                .output()?;
            assert!(output.status.success(), "{output:?}");
            Ok(String::from_utf8(output.stdout)?)
        };
        let rules = env.env_root().join("native-ignore");
        std::fs::write(&rules, "")?;
        configure("core.excludesFile", rules.to_str().unwrap());
        let changed = stable_status().success();
        assert!(!changed.stderr.raw().contains(native_hit), "{changed}");
        let warm = stable_status().success();
        assert!(warm.stderr.raw().contains(native_hit), "{warm}");
        std::fs::write(&rules, "latent\n")?;
        let changed = stable_status().success();
        assert!(!changed.stderr.raw().contains(native_hit), "{changed}");
        std::fs::write(root.join("child/latent"), "ignored file\n")?;
        stable_status().success();
        assert!(!native_names()?.lines().any(|name| name == "latent"));
        std::fs::write(&rules, "")?;
        let changed = stable_status().success();
        assert!(!changed.stderr.raw().contains(native_hit), "{changed}");
        assert!(native_names()?.lines().any(|name| name == "latent"));
        let warm = stable_status().success();
        assert!(warm.stderr.raw().contains(native_hit), "{warm}");

        // Includes retain the full Git/config path, including changes to the
        // included file that do not touch native config or the worktree.
        let included = env.env_root().join("native-included-config");
        std::fs::write(&included, "[core]\nfileMode = true\n")?;
        configure("include.path", included.to_str().unwrap());
        stable_status().success();
        let complex = stable_status().success();
        assert!(!complex.stderr.raw().contains(native_hit), "{complex}");
        std::fs::write(&included, "[core]\nfileMode = false\n")?;
        let changed = stable_status().success();
        assert!(!changed.stderr.raw().contains(native_hit), "{changed}");
        assert!(
            std::process::Command::new("git")
                .arg("--git-dir")
                .arg(&native_git)
                .args(["config", "--unset", "include.path"])
                .status()?
                .success()
        );
        stable_status().success();
        let warm = stable_status().success();
        assert!(warm.stderr.raw().contains(native_hit), "{warm}");

        // A changed process context must refresh an otherwise reusable proof.
        let switched_status = || {
            env.work_dir("parent").run_jj_with(|command| {
                command
                    .env_remove("KK_RANDOMNESS_SEED")
                    .env_remove("KK_TIMESTAMP")
                    .env_remove("KK_OP_TIMESTAMP")
                    .env("GIX_PROOF_TEST", "changed")
                    .arg("status")
            })
        };
        let switched = switched_status().success();
        assert!(!switched.stderr.raw().contains(native_hit), "{switched}");
        let switched = switched_status().success();
        assert!(switched.stderr.raw().contains(native_hit), "{switched}");
        stable_status().success();
        let warm = stable_status().success();
        assert!(warm.stderr.raw().contains(native_hit), "{warm}");

        std::fs::create_dir(root.join("child/.kk"))?;
        let output = stable_status();
        assert!(!output.status.success(), "{output}");
        assert!(
            output
                .stderr
                .raw()
                .contains("independent repository metadata"),
            "{output}"
        );
        std::fs::remove_dir(root.join("child/.kk"))?;

        std::fs::write(root.join("child/new-file"), "new child contents\n")?;
        env.work_dir("parent")
            .run_jj(["status", "--config", "snapshot.auto-track='none()'"])
            .success();
        env.work_dir("parent").run_jj(["status"]).success();
    }
    let restored_operation = env
        .work_dir("parent")
        .run_jj(["op", "log", "--no-graph", "-n", "1", "-T", "id"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    std::fs::write(root.join("child/file"), "later child snapshot\n")?;
    env.work_dir("parent").run_jj(["status"]).success();
    env.work_dir("parent")
        .run_jj(["op", "restore", &restored_operation])
        .success();
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "modified child contents\n"
    );
    std::fs::write(root.join("child/file"), "edit after operation restore\n")?;
    env.work_dir("parent").run_jj(["status"]).success();
    std::fs::write(root.join("child/file"), "modified child contents\n")?;
    env.work_dir("parent").run_jj(["status"]).success();
    let factories = default_backend_factories();
    let loader = factories.load_repo(&settings, &root.join(".kk/repo"))?;
    let repo = pollster::block_on(loader.load_at_head(None))?;
    let commit = repo.store().get_commit(
        repo.view()
            .get_wc_commit_id(WorkspaceName::DEFAULT)
            .unwrap(),
    )?;
    let value = pollster::block_on(
        commit
            .tree()
            .path_value(RepoPath::from_internal_string("child")?),
    )?;
    let Some(TreeValue::GitSubmodule(pin)) = value.as_normal() else {
        panic!("missing managed gitlink");
    };
    assert_ne!(pin, &original_pin);
    let owner = loader.owner_metadata().unwrap();
    let names = jj_lib::managed_workspace_store::ManagedWorkspaceStore::new(
        root.join(".kk/repo"),
        owner.scope(ROOT, ROOT),
    );
    let registry = ManagedModules::new(
        root.join(".kk/repo"),
        names.workspace_id(WorkspaceName::DEFAULT)?.unwrap(),
        owner.clone(),
    );
    let child = registry.load_store(module_id, &settings)?.get_commit(pin)?;
    assert_eq!(child.change_id(), &child_change);
    if watchman {
        let value = pollster::block_on(
            child
                .tree()
                .path_value(RepoPath::from_internal_string("new-file")?),
        )?;
        assert!(
            matches!(value.as_normal(), Some(TreeValue::File { .. })),
            "Changing auto-tracking must invalidate leaf reuse and track the new file"
        );
    }
    assert!(!root.join("child/.kk").exists());
    assert!(!root.join("child/.git").exists());
    assert!(!root.join(".kk/working_copy/submodules.db").exists());
    let listed = env
        .work_dir("parent")
        .run_jj(["submodule", "list"])
        .success();
    assert!(
        listed.stdout.raw().starts_with("local-work child "),
        "{listed}"
    );
    env.work_dir("parent").run_jj(["new"]).success();
    let fresh_owner = env
        .work_dir("parent")
        .run_jj(["submodule", "list"])
        .success();
    assert!(
        fresh_owner.stdout.raw().starts_with("synced child "),
        "{fresh_owner}"
    );
    let identity = jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
        .persistent_id()?;
    env.work_dir("parent")
        .run_jj(["submodule", "unload", "child"])
        .success();
    assert!(!root.join("child").exists());
    let listed = env
        .work_dir("parent")
        .run_jj(["submodule", "list", "--recursive"])
        .success();
    assert!(
        listed.stdout.raw().starts_with("unloaded child "),
        "{listed}"
    );
    let cached = root
        .join(".kk/managed-cache/unloaded")
        .join(jj_lib::hex_util::encode_hex(&module_id));
    assert_eq!(
        std::fs::read_to_string(cached.join("file"))?,
        "modified child contents\n"
    );
    env.work_dir("parent")
        .run_jj(["submodule", "load", "child"])
        .success();
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "modified child contents\n"
    );
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
            .persistent_id()?,
        identity
    );
    assert!(!root.join("child/.kk").exists());
    env.work_dir("parent").run_jj(["new"]).success();
    let listed = env
        .work_dir("parent")
        .run_jj(["submodule", "list"])
        .success();
    assert!(listed.stdout.raw().starts_with("synced child "), "{listed}");
    std::fs::write(root.join("child/file"), "edit after owner new\n")?;
    env.work_dir("parent").run_jj(["status"]).success();
    let fresh_factories = default_backend_factories();
    let loader =
        fresh_factories.load_repo(&settings, &root.join(".kk/repo"))?;
    let updated = pollster::block_on(loader.load_at_head(None))?;
    let head = updated.store().get_commit(
        updated
            .view()
            .get_wc_commit_id(WorkspaceName::DEFAULT)
            .unwrap(),
    )?;
    let value = pollster::block_on(
        head.tree()
            .path_value(RepoPath::from_internal_string("child")?),
    )?;
    let Some(TreeValue::GitSubmodule(next_pin)) = value.as_normal() else {
        panic!("missing managed gitlink after new");
    };
    let fresh_owner = loader.owner_metadata().unwrap();
    let registry = ManagedModules::new(
        root.join(".kk/repo"),
        registry.scope(ROOT).workspace_id(),
        fresh_owner.clone(),
    );
    let next = registry
        .load_store(module_id, &settings)?
        .get_commit(next_pin)?;
    assert_ne!(next.change_id(), &child_change);
    assert_eq!(next.parent_ids(), &[child.id().clone()]);
    std::fs::write(root.join("notes"), "ordinary parent change\n")?;
    env.work_dir("parent").run_jj(["status"]).success();
    let identity = jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
        .persistent_id()?;
    env.work_dir("parent")
        .run_jj(["restore", "--from", "@-", "notes"])
        .success();
    assert!(!root.join("notes").exists());
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(root.join("child/file"))?
            .persistent_id()?,
        identity
    );
    assert!(!root.join("child/.kk").exists());
    assert!(!root.join(".kk/repo/submodules/format").exists());
    Ok(())
}

#[test]
fn test_metadata_layout_submodule_cache_and_descendants() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    assert_managed_loaded(&env, "parent/child", true);
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    assert_managed_loaded(&env, "parent/child/nested", true);
    assert!(!child.root().join("nested/.jj").exists());
    child.write_file("scratch", "retained local work\n");
    parent.run_jj(["submodule", "unload", "child"]).success();
    let cache = managed_module_cache(&env, "parent/child");
    assert!(!cache.join(".kk").exists());
    assert!(!cache.join("nested/.kk").exists());
    assert_eq!(
        std::fs::read_to_string(cache.join("scratch")).unwrap(),
        "retained local work\n"
    );
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    assert_managed_loaded(&env, "parent/child", true);
    assert_managed_loaded(&env, "parent/child/nested", true);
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
        managed_module_cache(&env, "parent/child")
    } else {
        child.root().to_owned()
    };
    std::fs::create_dir(root.join(".jj")).unwrap();
    std::fs::write(root.join(".jj/sentinel"), "foreign repository metadata\n").unwrap();

    for command in ["load", "unload", "remove"] {
        let output = parent.run_jj(["submodule", command, "child"]);
        if cached && command == "unload" {
            assert!(output.status.success(), "{output}");
        } else {
            assert!(!output.status.success(), "{output}");
        }

        assert!(root.join(".jj").is_dir());
        assert_eq!(
            std::fs::read_to_string(root.join(".jj/sentinel")).unwrap(),
            "foreign repository metadata\n"
        );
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
    let (env, url, pin) = fixture();
    let parent = env.work_dir("parent");
    let legacy_store = parent.root().join(".kk/repo/submodule_store");
    assert!(!legacy_store.exists());
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let (_, identity) = env.work_dir("parent/child").managed_module().unwrap();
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
    assert!(!parent.root().join(".kk/repo/submodules/format").exists());
    let (_, restored) = env.work_dir("parent/child").managed_module().unwrap();
    assert_eq!(restored, identity);
    assert!(gix::open(env.work_dir("parent/child").git_dir()).unwrap()
        .find_commit(gix::ObjectId::from_hex(pin.as_bytes()).unwrap()).is_ok());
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
    assert!(!env.work_dir("parent/child").root().join(".kk").exists());
    assert_managed_loaded(&env, "parent/child", true);
    assert_eq!(std::fs::read(parent.root().join("child/file")).unwrap(), b"original\n");
    parent.run_jj(["util", "gc"]).success();
}

#[test_case(false; "root storage")]
#[test_case(true; "sibling storage")]
fn test_gc_retains_module_storage_used_by_another_lfs_cache(sibling: bool) -> testutils::TestResult {
    use sha2::Digest as _;

    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    if sibling {
        parent.run_jj(["submodule", "add", &url, "other"]).success();
    }
    let repository = stored_repository(&env, "parent/child");
    let storage = env.work_dir("parent/child").git_dir().join("lfs");
    let consumer = env.work_dir(if sibling { "parent/other" } else { "parent" });
    let git = gix::open(consumer.git_dir())?;
    let mut config = git.config_snapshot().clone();
    config.set_raw_value("lfs.storage", storage.to_str().unwrap())?;
    std::fs::write(git.path().join("config"), config.to_string())?;
    consumer.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    let payload = b"payload owned by another retained repository\n";
    consumer.write_file("asset.bin", payload);
    parent.run_jj(["status"]).success();
    let oid = format!("{:x}", sha2::Sha256::digest(payload));
    let object = storage.join("objects").join(&oid[..2]).join(&oid[2..4]).join(&oid);
    assert_eq!(std::fs::read(&object)?, payload);

    parent.run_jj(["submodule", "remove", "child"]).success();
    parent.run_jj(["new"]).success();
    parent.run_jj(["op", "abandon", "..@-"]).success();
    parent.run_jj(["util", "gc"]).success();
    assert!(repository.exists(), "another repository still depends on this LFS storage");
    assert_eq!(std::fs::read(&object)?, payload);
    assert_eq!(std::fs::read(consumer.root().join("asset.bin"))?, payload);
    parent.run_jj(["util", "gc"]).success();
    assert_eq!(std::fs::read(object)?, payload);
    Ok(())
}

#[test_case(false; "before move")]
#[test_case(true; "after move")]
fn test_gc_retirement_recovers_from_another_owner_workspace(moved: bool) -> testutils::TestResult {
    use jj_lib::metadata::MetadataStore;
    use jj_lib::submodule::managed_filesystem::ManagedFilesystem;

    let (env, _, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["workspace", "add", "../second"]).success();
    let repository = parent.root().join(".kk/repo");
    let source = std::path::PathBuf::from("submodules/objects/interrupted");
    let destination = std::path::PathBuf::from("submodules/retired").join("a".repeat(32));
    std::fs::create_dir_all(repository.join(&source))?;
    std::fs::create_dir_all(repository.join(destination.parent().unwrap()))?;
    std::fs::write(repository.join(&source).join("object"), b"retired bytes")?;
    {
        let database = MetadataStore::load(&repository.join("metadata.db"), true)?;
        let owner = std::sync::Arc::new(database.session()?);
        owner.begin()?;
        owner.scope([9; 16], [8; 16]).set_record("checkout", b"", Some(vec![1]))?;
        owner.commit()?;
        owner.begin()?;
        owner.remove_module([9; 16])?;
        let mut operation = ManagedFilesystem::lock(&repository, owner)?;
        operation.prepare_store_retirement(&[(source.clone(), destination.clone())])?;
        if moved {
            operation.apply()?;
        }
        // Leave the durable preparation unpublished, as if the process exited.
    }
    let second = env.work_dir("second");
    second.run_jj(["status"]).success();
    let database = MetadataStore::load(&repository.join("metadata.db"), false)?;
    assert!(database.pending_preparation()?.is_none());
    assert!(database.snapshot()?.record([9; 16], [8; 16], "checkout", b"")?.is_none());
    assert!(!repository.join(source).exists());
    assert_eq!(std::fs::read(repository.join(&destination).join("object"))?, b"retired bytes");
    second.run_jj(["util", "gc"]).success();
    assert!(!repository.join(destination).exists());
    Ok(())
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
        managed_module_cache(&env, "parent/child")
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
    let native = child.git_dir();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../unpublished"])
        .success();
    let other = env.work_dir("unpublished");
    other.run_jj(["submodule", "load", "child"]).success();
    other.write_file("child/secret", "unpublished work");
    other.run_jj(["commit", "-m", "local work"]).success();
    let unpublished_owner = other.run_jj([
        "--ignore-working-copy", "log", "--no-graph", "-r", "@-", "-T", "commit_id",
    ]).success().stdout.raw().trim().to_owned();
    let unpublished = current(&env, "unpublished/child");
    assert_ne!(unpublished, published);
    assert_eq!(current(&env, "parent/child"), published);
    assert!(gix::open(&url).unwrap().try_find_object(
        gix::ObjectId::from_hex(unpublished.as_bytes()).unwrap()
    ).unwrap().is_none());
    other.run_jj(["submodule", "load", "child", "--revision", "main"]).success();
    assert_eq!(current(&env, "unpublished/child"), published);
    parent
        .run_jj(["workspace", "forget", "unpublished"])
        .success();
    std::fs::remove_dir_all(other.root()).unwrap();
    parent.run_jj(["abandon", &format!("{unpublished_owner}::")]).success();
    parent.run_jj(["submodule", "remove", "child"]).success();
    parent.run_jj(["new"]).success();
    parent.run_jj(["op", "abandon", "..@-"]).success();
    parent.run_jj(["util", "gc"]).success();
    assert!(
        repository.exists(),
        "unpublished child history is independent of owner pins"
    );
    let git = gix::open(native).unwrap();
    let commit = git.find_commit(gix::ObjectId::from_hex(unpublished.as_bytes()).unwrap()).unwrap();
    let tree = commit.tree().unwrap();
    let secret = tree.find_entry("secret").unwrap();
    assert_eq!(secret.object().unwrap().into_blob().data, b"unpublished work");
}

#[test]
fn test_gc_retains_restored_submodule_history_after_shallow() {
    let (env, url, old) = fixture();
    let old_id = gix::ObjectId::from_hex(old.as_bytes()).unwrap();
    let source = gix::open(&url).unwrap();
    let tip = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"tip\n",
        "new tip",
        &[old_id],
    ).commit_id;
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    let native = child.git_dir();
    assert_eq!(current(&env, "parent/child"), tip.to_string());
    parent.run_jj(["shallow", "--before", "2100-01-01"]).success();
    assert!(gix::open(&native).unwrap().find_commit(old_id).is_err());
    {
        let (registry, id) = child.managed_module().unwrap();
        let scope = registry.repository_scope(id);
        let bytes = scope.record("history", b"state").unwrap().unwrap();
        let history: jj_lib::shallow::ShallowState = serde_json::from_slice(&bytes).unwrap();
        assert!(history.graph.unwrap().missing.get(&tip.to_string()).unwrap().contains(&old));
        assert!(!String::from_utf8(bytes).unwrap().contains("discarded"));
        assert!(scope.object("git-extra", old_id.as_bytes()).unwrap().is_some());
    }

    // Restore an old native object without adding a saved checkout or Git ref.
    // Its missing-parent edge remains in owner metadata until explicitly restored.
    let fetched = std::process::Command::new("git")
        .arg("--git-dir").arg(&native)
        .args(["fetch", "--no-write-fetch-head", &url, &old])
        .output().unwrap();
    assert!(fetched.status.success(), "{}", String::from_utf8_lossy(&fetched.stderr));
    assert!(gix::open(&native).unwrap().find_commit(old_id).is_ok());
    assert_eq!(current(&env, "parent/child"), tip.to_string());
    parent.run_jj(["util", "gc"]).success();
    let git = gix::open(&native).unwrap();
    let commit = git.find_commit(old_id).unwrap();
    let tree = commit.tree().unwrap();
    assert_eq!(tree.find_entry("file").unwrap().object().unwrap().into_blob().data, b"original\n");
}

#[test]
fn test_gc_submodule_lock_failure_precedes_payload_deletion() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let repository = parent.root().join(".kk/repo");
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
fn test_gc_finishes_partially_deleted_submodule_storage() -> testutils::TestResult {
    let env = TestEnvironment::default();
    let parent = env.work_dir("parent");
    pollster::block_on(testutils::legacy_submodule::init(parent.root(), false))?;
    let repository = std::path::PathBuf::from(std::fs::read_to_string(
        parent.root().join("child/.kk/repo"),
    )?);
    let retired = [parent.root().join(".kk/repo"), repository.clone()]
        .map(|path| path.join("submodules/gc").join("a".repeat(128)));
    for path in &retired {
        std::fs::create_dir_all(path.join("repo/store"))?;
        std::fs::write(path.join("repo/store/leftover"), "partially deleted storage")?;
    }
    parent.run_jj(["status"]).success();
    assert!(parent.root().join(".kk/repo/metadata.db").exists());
    parent.run_jj(["util", "gc"]).success();
    for path in &retired {
        assert!(!path.exists());
    }
    assert!(repository.exists());
    assert_eq!(std::fs::read(parent.root().join("child/dirty"))?, b"child work\n");
    assert_eq!(std::fs::read(parent.root().join("child/nested/dirty"))?, b"nested work\n");
    Ok(())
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

#[test_case(false; "root")]
#[test_case(true; "module")]
fn test_managed_gc_preserves_imported_hidden_history(module_case: bool) -> testutils::TestResult {
    use jj_lib::metadata::ROOT;
    let env = TestEnvironment::default();
    let source_path = env.env_root().join("archive-source.git");
    let source = testutils::git::init_bare(&source_path);
    testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"source",
        "initial",
        &[],
    );
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    let root = env.env_root().join("parent");
    std::fs::create_dir(&root)?;
    let settings = testutils::user_settings();
    pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
        &settings,
        &root,
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
        &jj_lib::default_backend_factories::default_backend_factories(),
    ))?;
    let parent = env.work_dir("parent");
    parent
        .run_jj(["submodule", "add", source_path.to_str().unwrap(), "child"])
        .success();
    let repository = root.join(".kk/repo");
    let factories = jj_lib::default_backend_factories::default_backend_factories();
    let loader =
        factories.load_repo(&settings, &repository)?;
    let owner = loader.owner_metadata().unwrap();
    let registry =
        jj_lib::submodule::managed::ManagedModules::new(repository.clone(), ROOT, owner.clone());
    let module = registry
        .find(ROOT, "child", source_path.to_str().unwrap())?
        .unwrap();
    let (id, native_path) = if module_case {
        let store = registry.load_store(module.id, &settings)?;
        (
            module.id,
            jj_lib::git::get_git_backend(&store)?
                .git_repo_path()
                .to_owned(),
        )
    } else {
        (ROOT, parent.git_dir())
    };
    let git = gix::open(&native_path)?;
    let hidden = testutils::git::add_commit(
        &git,
        "refs/heads/archive-only",
        "hidden",
        b"unpublished legacy work",
        "legacy hidden",
        &[],
    )
    .commit_id;
    git.find_reference("refs/heads/archive-only")?.delete()?;
    // Model the root set imported alongside archived legacy operations. There is
    // deliberately no current view, gitlink or native ref retaining this commit.
    owner.begin()?;
    owner.scope(id, ROOT).set_record(
        "legacy-history-roots-v1",
        hidden.as_bytes(),
        Some(Vec::new()),
    )?;
    owner.commit()?;
    for directory in std::fs::read_dir(native_path.join("objects"))? {
        let directory = directory?;
        if directory.file_name().to_string_lossy().len() != 2 || !directory.file_type()?.is_dir() {
            continue;
        }
        for object in std::fs::read_dir(directory.path())? {
            let object = object?;
            if object.file_type()?.is_file() {
                #[cfg(windows)]
                let permissions = object.metadata()?.permissions();
                #[cfg(windows)]
                {
                    let mut writable = permissions.clone();
                    writable.set_readonly(false);
                    std::fs::set_permissions(object.path(), writable)?;
                }
                std::fs::OpenOptions::new()
                    .read(true)
                    .write(cfg!(windows))
                    .open(object.path())?
                    .set_modified(std::time::SystemTime::UNIX_EPOCH)?;
                #[cfg(windows)]
                std::fs::set_permissions(object.path(), permissions)?;
            }
        }
    }
    drop(git);
    drop(registry);
    drop(loader);
    drop(factories);
    parent.run_jj(["util", "gc"]).success();
    assert!(
        gix::open(&native_path)?.find_commit(hidden).is_ok(),
        "GC removed imported hidden history"
    );
    parent.run_jj(["shallow"]).success();
    parent.run_jj(["util", "gc"]).success();
    assert!(
        gix::open(&native_path)?.find_commit(hidden).is_ok(),
        "Shallow removed unpublished imported history"
    );
    Ok(())
}

#[test_case(false, false; "module_lfs")]
#[test_case(true, false; "shared_owner_lfs")]
#[test_case(false, true; "nested_module")]
fn test_managed_gc_preserves_loaded_and_cached_module_history(
    shared_lfs: bool,
    nested: bool,
) -> testutils::TestResult {
    use sha2::Digest as _;

    let env = TestEnvironment::default();
    let source_path = env.env_root().join("gc-source.git");
    let source = testutils::git::init_bare(&source_path);
    let initial = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"original module contents\n",
        "initial",
        &[],
    )
    .commit_id;
    let attributes = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        ".gitattributes",
        b"*.bin filter=lfs -text\n",
        "attributes",
        &[initial],
    )
    .commit_id;
    let payload = b"retained module payload";
    let pointer = jj_lib::lfs::Pointer::new(
        gix::ObjectId::from_bytes_or_panic(&sha2::Sha256::digest(payload)),
        payload.len() as u64,
    );
    let contents = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "asset.bin",
        &pointer.encode(),
        "payload",
        &[attributes],
    )
    .commit_id;
    let leaf_path = env.env_root().join("gc-leaf.git");
    if nested {
        let leaf = testutils::git::init_bare(&leaf_path);
        let pin = testutils::git::add_commit(
            &leaf,
            "refs/heads/main",
            "file",
            b"nested original\n",
            "leaf",
            &[],
        )
        .commit_id;
        let declaration = testutils::git::add_commit(
            &source,
            "refs/heads/main",
            ".gitmodules",
            format!(
                "[submodule \"nested\"]\npath = nested\nurl = {}\n",
                leaf_path.to_string_lossy().replace('\\', "/")
            )
            .as_bytes(),
            "nested declaration",
            &[contents],
        )
        .commit_id;
        let mut tree = source.find_commit(declaration)?.tree()?.edit()?;
        tree.upsert("nested", gix::object::tree::EntryKind::Commit, pin)?;
        testutils::git::write_commit(
            &source,
            "refs/heads/main",
            tree.write()?.detach(),
            "nested pin",
            &[declaration],
        );
    }
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    let root = env.env_root().join("parent");
    std::fs::create_dir(&root)?;
    pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
        &testutils::user_settings(),
        &root,
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
        &jj_lib::default_backend_factories::default_backend_factories(),
    ))?;
    let parent = env.work_dir("parent");
    parent
        .run_jj(["submodule", "add", source_path.to_str().unwrap(), "child"])
        .success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    let original = current(&env, "parent");
    parent.run_jj(["new"]).success();
    std::fs::write(root.join("child/file"), "local module contents\n")?;
    if nested {
        std::fs::write(root.join("child/nested/file"), "nested local\n")?;
    }
    parent.run_jj(["status"]).success();
    let modified = current(&env, "parent");
    assert_ne!(original, modified);

    let (module_git, orphan, kept_payload, orphan_payload) = {
        let settings = testutils::user_settings();
        let factories = jj_lib::default_backend_factories::default_backend_factories();
        let loader = factories.load_repo(&settings, &root.join(".kk/repo"))?;
        let modules = jj_lib::submodule::managed::ManagedModules::new(
            root.join(".kk/repo"),
            jj_lib::metadata::ROOT,
            loader.owner_metadata().unwrap().clone(),
        );
        let module = modules
            .find(
                jj_lib::metadata::ROOT,
                "child",
                source_path.to_str().unwrap(),
            )?
            .unwrap();
        let store = modules.load_store(module.id, &settings)?;
        let backend = jj_lib::git::get_git_backend(&store)?;
        let git = backend.git_repo();
        if shared_lfs {
            let storage = parent.git_dir().join("lfs");
            let mut config = git.config_snapshot().clone();
            config.set_raw_value("lfs.storage", storage.to_str().unwrap())?;
            std::fs::write(backend.git_repo_path().join("config"), config.to_string())?;
        }
        let fresh = modules.load_store(module.id, &settings)?;
        let cache = jj_lib::lfs::Cache::from_backend(jj_lib::git::get_git_backend(&fresh)?)?;
        let kept_payload = cache.object_path(&pointer);
        std::fs::create_dir_all(kept_payload.parent().unwrap())?;
        std::fs::write(&kept_payload, payload)?;
        let unused = b"unreferenced payload";
        let unused = jj_lib::lfs::Pointer::new(
            gix::ObjectId::from_bytes_or_panic(&sha2::Sha256::digest(unused)),
            unused.len() as u64,
        );
        let orphan_payload = cache.object_path(&unused);
        std::fs::create_dir_all(orphan_payload.parent().unwrap())?;
        std::fs::write(&orphan_payload, b"unreferenced payload")?;
        let orphan = git.write_blob(b"unreferenced module object")?.detach();
        let hex = orphan.to_string();
        let loose = backend
            .git_repo_path()
            .join("objects")
            .join(&hex[..2])
            .join(&hex[2..]);
        #[cfg(windows)]
        let permissions = std::fs::metadata(&loose)?.permissions();
        #[cfg(windows)]
        {
            let mut writable = permissions.clone();
            writable.set_readonly(false);
            std::fs::set_permissions(&loose, writable)?;
        }
        std::fs::OpenOptions::new()
            .read(true)
            .write(cfg!(windows))
            .open(&loose)?
            .set_modified(std::time::SystemTime::UNIX_EPOCH)?;
        #[cfg(windows)]
        std::fs::set_permissions(&loose, permissions)?;
        (
            backend.git_repo_path().to_owned(),
            orphan,
            kept_payload,
            orphan_payload,
        )
    };
    parent.run_jj(["util", "gc"]).success();
    assert!(gix::open(&module_git)?.try_find_object(orphan)?.is_none());
    assert_eq!(std::fs::read(kept_payload)?, payload);
    assert!(!orphan_payload.exists());
    assert_eq!(current(&env, "parent"), modified);
    parent
        .run_jj(["restore", "--from", &original, "child"])
        .success();
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "original module contents\n"
    );
    parent
        .run_jj(["restore", "--from", &modified, "child"])
        .success();
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "local module contents\n"
    );

    parent.run_jj(["new"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    assert!(!root.join("child").exists());
    drop(source);
    std::fs::remove_dir_all(source_path)?;
    if nested {
        std::fs::remove_dir_all(leaf_path)?;
    }
    parent.run_jj(["util", "gc"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive", "child"])
        .success();
    if nested {
        assert_eq!(
            std::fs::read_to_string(root.join("child/nested/file"))?,
            "nested local\n"
        );
    }
    assert_eq!(
        std::fs::read_to_string(root.join("child/file"))?,
        "local module contents\n"
    );
    assert!(!root.join("child/.kk").exists());
    assert!(!root.join("child/.git").exists());
    assert!(!root.join(".kk/repo/submodules/format").exists());
    parent.run_jj(["status"]).success();
    Ok(())
}

// File bundles retain gitlinks. Tests of transported module snapshots use
// the package actually emitted by bundle sync, including its negotiated LFS.
fn capture_module_sync(
    env: &TestEnvironment,
    source: &crate::common::TestWorkDir,
    selection: &str,
    file: &str,
) -> testutils::TestResult {
    let destination = format!(
        "test-host:{}",
        env.env_root().join("sync-capture").display()
    );
    source
        .run_jj([
            "bundle",
            "sync-to",
            &destination,
            "-r",
            selection,
            "--no-edit",
        ])
        .success();
    std::fs::write(
        env.env_root().join(file),
        super::test_bundle_command::captured_sync_bundle(env),
    )?;
    Ok(())
}

#[test_case(false; "absolute_source")]
#[test_case(true; "relative_source")]
fn test_managed_bundle_preserves_unpushed_module_contents_offline(
    relative: bool,
) -> testutils::TestResult {
    let mut env = TestEnvironment::default();
    super::test_bundle_command::configure_sync_transport(&mut env);
    env.add_config("git.write-change-id-header = false");
    let source_path = env.env_root().join("bundle-source.git");
    let source = testutils::git::init_bare(&source_path);
    testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"original module contents\n",
        "initial",
        &[],
    );
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    init_bundle_owner_workspaces(&env, "parent")?;
    let parent = env.work_dir("parent");
    parent
        .run_jj(["submodule", "add", source_path.to_str().unwrap(), "child"])
        .success();
    if relative {
        parent.write_file(
            ".gitmodules",
            "[submodule \"child\"]\npath = child\nurl = ../bundle-source.git\n",
        );
    }
    parent.run_jj(["new"]).success();
    parent.write_file("child/file", "unpushed module contents\n");
    parent.run_jj(["status"]).success();
    let head = current(&env, "parent");
    capture_module_sync(&env, &parent, "root()..@", "owner.kkbundle")?;
    drop(source);
    std::fs::remove_dir_all(source_path)?;

    let receiver = env.work_dir("recipient/receiver");
    receiver
        .run_jj(["bundle", "apply", "../../owner.kkbundle"])
        .success();
    receiver.run_jj(["edit", &head]).success();
    receiver.run_jj(["submodule", "load", "child"]).success();
    assert_eq!(
        receiver.read_file("child/file"),
        "unpushed module contents\n"
    );
    assert!(!receiver.root().join("child/.kk").exists());
    assert!(!receiver.root().join("child/.git").exists());
    receiver.run_jj(["status"]).success();
    assert_eq!(current(&env, "recipient/receiver"), head);
    Ok(())
}

#[test]
fn test_managed_bundle_preserves_nested_module_contents_offline() -> testutils::TestResult {
    let (mut env, url, _) = nested_fixture();
    super::test_bundle_command::configure_sync_transport(&mut env);
    init_bundle_owner_workspaces(&env, "owned")?;
    let parent = env.work_dir("owned");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    parent.run_jj(["new"]).success();
    parent.write_file("child/nested/file", "unpushed nested module contents\n");
    parent.run_jj(["status"]).success();
    let head = current(&env, "owned");
    capture_module_sync(&env, &parent, "root()..@", "nested.kkbundle")?;
    std::fs::remove_dir_all(url)?;

    let receiver = env.work_dir("recipient/receiver");
    receiver
        .run_jj(["bundle", "apply", "../../nested.kkbundle"])
        .success();
    receiver.run_jj(["edit", &head]).success();
    receiver
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    assert_eq!(
        receiver.read_file("child/nested/file"),
        "unpushed nested module contents\n"
    );
    for path in [
        "child/.kk",
        "child/.git",
        "child/nested/.kk",
        "child/nested/.git",
    ] {
        assert!(!receiver.root().join(path).exists());
    }
    receiver.run_jj(["status"]).success();
    assert_eq!(current(&env, "recipient/receiver"), head);
    Ok(())
}

#[test]
fn test_managed_bundle_only_requires_selected_module_lfs() -> testutils::TestResult {
    use jj_lib::metadata::ROOT;
    use sha2::Digest as _;

    let mut env = TestEnvironment::default();
    super::test_bundle_command::configure_sync_transport(&mut env);
    let source_path = env.env_root().join("lfs-source.git");
    let source = testutils::git::init_bare(&source_path);
    let attributes = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        ".gitattributes",
        b"*.bin filter=lfs -text\n",
        "attributes",
        &[],
    )
    .commit_id;
    let pointer = |payload: &[u8]| {
        let hash = format!("{:x}", sha2::Sha256::digest(payload));
        jj_lib::lfs::Pointer::new(
            gix::ObjectId::from_hex(hash.as_bytes()).unwrap(),
            payload.len() as u64,
        )
    };
    let old = pointer(b"unselected old LFS content\n");
    let current_payload = b"selected current LFS content\n";
    let current_pointer = pointer(current_payload);
    let old_commit = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "data.bin",
        &old.encode(),
        "old unselected snapshot",
        &[attributes],
    )
    .commit_id;
    let selected_commit = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "data.bin",
        &current_pointer.encode(),
        "selected snapshot",
        &[old_commit],
    )
    .commit_id;
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    let hash = current_pointer.oid.to_string();
    let cached = source_path
        .join("lfs/objects")
        .join(&hash[..2])
        .join(&hash[2..4])
        .join(&hash);
    std::fs::create_dir_all(cached.parent().unwrap())?;
    std::fs::write(cached, current_payload)?;
    init_bundle_owner_workspaces(&env, "parent")?;
    let parent = env.work_dir("parent");
    parent
        .run_jj(["submodule", "add", source_path.to_str().unwrap(), "child"])
        .success();
    parent.write_file("child/data.bin", current_payload);
    parent.run_jj(["status"]).success();
    let head = current(&env, "parent");
    capture_module_sync(&env, &parent, "root()..@", "lfs.kkbundle")?;
    drop(source);
    std::fs::remove_dir_all(source_path)?;

    let receiver = env.work_dir("recipient/receiver");
    receiver
        .run_jj(["bundle", "apply", "../../lfs.kkbundle"])
        .success();
    receiver.run_jj(["edit", &head]).success();
    receiver.run_jj(["submodule", "load"]).success();
    assert_eq!(receiver.read_file("child/data.bin"), current_pointer.encode());
    receiver
        .run_jj(["lfs", "checkout", "child/data.bin"])
        .success();
    assert_eq!(
        receiver.read_file("child/data.bin"),
        current_payload.as_slice()
    );
    let repository = receiver.root().join(".kk/repo");
    let database = jj_lib::metadata::MetadataStore::load(&repository.join("metadata.db"), false)?;
    let snapshot = database.snapshot()?;
    let modules = snapshot.object_keys(ROOT, "modules", b"")?;
    assert_eq!(modules.len(), 1);
    let module: jj_lib::submodule::managed::ManagedModule =
        serde_json::from_slice(&snapshot.object(ROOT, "modules", &modules[0])?.unwrap())?;
    let git = gix::open(repository.join(module.git_store).join("git"))?;
    assert!(git.try_find_object(old_commit)?.is_none());
    assert!(git.find_commit(selected_commit).is_ok());
    assert!(
        git.shallow_commits()?
            .is_some_and(|ids| ids.contains(&selected_commit))
    );
    receiver.run_jj(["status"]).success();
    assert_eq!(current(&env, "recipient/receiver"), head);
    Ok(())
}

#[test_case(false; "incidental_parent_is_not_retained")]
#[test_case(true; "boundary_failure_can_retry")]
fn test_managed_bundle_validates_history_before_retention(
    fail_boundary: bool,
) -> testutils::TestResult {
    use jj_lib::metadata::MetadataStore;
    use jj_lib::metadata::ROOT;
    use jj_lib::submodule::managed::ManagedModules;

    let mut env = TestEnvironment::default();
    super::test_bundle_command::configure_sync_transport(&mut env);
    let source_path = env.env_root().join("history-source.git");
    let source = testutils::git::init_bare(&source_path);
    let old = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"unselected ancestor\n",
        "old",
        &[],
    )
    .commit_id;
    let selected = testutils::git::add_commit(
        &source,
        "refs/heads/main",
        "file",
        b"selected snapshot\n",
        "selected",
        &[old],
    )
    .commit_id;
    testutils::git::set_symbolic_reference(&source, "HEAD", "refs/heads/main");
    init_bundle_owner_workspaces(&env, "parent")?;
    let parent = env.work_dir("parent");
    parent
        .run_jj(["submodule", "add", source_path.to_str().unwrap(), "child"])
        .success();
    let head = current(&env, "parent");
    capture_module_sync(&env, &parent, "root()..@", "history.kkbundle")?;

    let receiver = env.work_dir("recipient/receiver");
    let repository = receiver.root().join(".kk/repo");
    let database = MetadataStore::load(&repository.join("metadata.db"), true)?;
    let owner = database.session()?;
    owner.begin()?;
    let owner = std::sync::Arc::new(owner);
    let registry = ManagedModules::new(repository, ROOT, owner.clone());
    let module = registry.register(ROOT, "child", source_path.to_str().unwrap())?;
    let store = registry.initialize_store(
        module.id,
        &testutils::user_settings(),
        gix::hash::Kind::Sha1,
    )?;
    let git_path = jj_lib::git::get_git_backend(&store)?
        .git_repo_path()
        .to_owned();
    owner.commit()?;
    drop(store);
    drop(registry);
    drop(owner);
    if fail_boundary {
        std::fs::create_dir(git_path.join("shallow"))?;
    } else {
        use gix::objs::Write as _;
        // An incidental commit object is not a verified retained snapshot.
        let raw = source.find_object(old)?;
        let git = gix::open(&git_path)?;
        git.objects.write_buf(raw.kind, &raw.data)?;
        assert!(git.find_commit(old)?.tree().is_err());
    }
    drop(source);
    std::fs::remove_dir_all(source_path)?;
    let generation = database.snapshot()?.generation();
    if fail_boundary {
        let failed = receiver.run_jj(["bundle", "apply", "../../history.kkbundle"]);
        assert!(!failed.status.success(), "{failed}");
        assert_eq!(database.snapshot()?.generation(), generation);
        assert!(database.pending_preparation()?.is_none());
        let git = gix::open(&git_path)?;
        assert!(
            git.find_reference(&format!("refs/jj/keep/{selected}"))
                .is_err()
        );
        std::fs::remove_dir(git_path.join("shallow"))?;
    }
    receiver
        .run_jj(["bundle", "apply", "../../history.kkbundle"])
        .success();
    let git = gix::open(&git_path)?;
    assert!(
        git.shallow_commits()?
            .is_some_and(|ids| ids.contains(&selected))
    );
    receiver.run_jj(["edit", &head]).success();
    receiver.run_jj(["submodule", "load"]).success();
    assert_eq!(receiver.read_file("child/file"), "selected snapshot\n");
    receiver.run_jj(["status"]).success();
    assert_eq!(current(&env, "recipient/receiver"), head);
    assert_eq!(
        database
            .snapshot()?
            .object_keys(ROOT, "modules", b"")?
            .len(),
        1
    );
    Ok(())
}

#[test]
fn test_managed_bundle_preserves_renamed_parent_source_context() -> testutils::TestResult {
    use jj_lib::backend::CommitId;
    use jj_lib::backend::CopyId;
    use jj_lib::backend::TreeValue;
    use jj_lib::metadata::ROOT;
    use jj_lib::object_id::ObjectId as _;
    use jj_lib::repo::Repo as _;
    use jj_lib::repo_path::RepoPath;
    use jj_lib::submodule::managed::ManagedModules;
    use sha2::Digest as _;

    let mut env = TestEnvironment::default();
    super::test_bundle_command::configure_sync_transport(&mut env);
    let leaf_path = env.env_root().join("leaf-source.git");
    let leaf = testutils::git::init_bare(&leaf_path);
    let leaf_pin = testutils::git::add_commit(
        &leaf,
        "refs/heads/main",
        "file",
        b"nested source context\n",
        "leaf",
        &[],
    )
    .commit_id;
    let outer_path = env.env_root().join("outer-source.git");
    let outer = testutils::git::init_bare(&outer_path);
    let payload = b"shared parent module LFS contents\n";
    let hash = format!("{:x}", sha2::Sha256::digest(payload));
    let pointer = jj_lib::lfs::Pointer::new(
        gix::ObjectId::from_hex(hash.as_bytes())?,
        payload.len() as u64,
    );
    let attributes = testutils::git::add_commit(
        &outer,
        "refs/heads/main",
        ".gitattributes",
        b"*.bin filter=lfs -text\n",
        "attributes",
        &[],
    )
    .commit_id;
    let contents = testutils::git::add_commit(
        &outer,
        "refs/heads/main",
        "shared.bin",
        &pointer.encode(),
        "shared payload",
        &[attributes],
    )
    .commit_id;
    let declaration = testutils::git::add_commit(
        &outer,
        "refs/heads/main",
        ".gitmodules",
        b"[submodule \"nested\"]\npath = nested\nurl = nested.git\n",
        "declare nested",
        &[contents],
    )
    .commit_id;
    let mut tree = outer.find_commit(declaration)?.tree()?.edit()?;
    tree.upsert("nested", gix::object::tree::EntryKind::Commit, leaf_pin)?;
    let outer_pin = testutils::git::write_commit(
        &outer,
        "refs/heads/main",
        tree.write()?.detach(),
        "nested pin",
        &[declaration],
    );
    init_bundle_owner_workspaces(&env, "parent")?;
    let root = env.env_root().join("parent");
    let revisions = pollster::block_on(async {
        let settings = testutils::user_settings();
        let factories = jj_lib::default_backend_factories::default_backend_factories();
        let loader = factories.load_repo(&settings, &root.join(".kk/repo"))?;
        let repo = loader.load_at_head(None).await?;
        let owner = loader.owner_metadata().unwrap();
        owner.begin()?;
        let registry = ManagedModules::new(root.join(".kk/repo"), ROOT, owner.clone());
        let parent = registry.register(ROOT, "outer", outer_path.to_str().unwrap())?;
        seed_bundle_module_store(&registry, parent.id, &outer, outer_pin)?;
        let store = registry.load_store(parent.id, &settings)?;
        let cache = jj_lib::lfs::Cache::from_backend(jj_lib::git::get_git_backend(&store)?)?;
        let object = cache.object_path(&pointer);
        std::fs::create_dir_all(object.parent().unwrap())?;
        std::fs::write(object, payload)?;
        for name in ["old", "new"] {
            std::fs::create_dir(root.join(name))?;
            let source = root.join(name).join("nested.git");
            let nested = registry.register(parent.id, "nested", source.to_str().unwrap())?;
            seed_bundle_module_store(&registry, nested.id, &leaf, leaf_pin)?;
        }
        let mut tx = repo.start_transaction();
        let mut previous = repo.store().root_commit_id().clone();
        let mut revisions = Vec::new();
        let modules = RepoPath::from_internal_string(".gitmodules")?;
        for name in ["old", "new"] {
            let mut tree = jj_lib::merged_tree_builder::MergedTreeBuilder::new(
                repo.store().empty_merged_tree(),
            );
            let text = format!(
                "[submodule \"outer\"]\npath = {name}\nurl = {}\n",
                outer_path.display()
            );
            let file = testutils::write_file(repo.store(), modules, &text);
            tree.set_or_remove(
                modules.to_owned(),
                Some(TreeValue::File {
                    id: file,
                    executable: false,
                    copy_id: CopyId::placeholder(),
                }),
            );
            tree.set_or_remove(
                RepoPath::from_internal_string(name)?.to_owned(),
                Some(TreeValue::GitSubmodule(CommitId::from_bytes(
                    outer_pin.as_bytes(),
                ))),
            );
            let commit = tx
                .repo_mut()
                .new_commit(vec![previous], tree.write_tree().await?)
                .write()
                .await?;
            previous = commit.id().clone();
            revisions.push(commit.id().hex());
        }
        tx.commit("prepare renamed parent source contexts").await?;
        owner.commit()?;
        testutils::TestResult::Ok(revisions)
    })?;
    let parent = env.work_dir("parent");
    capture_module_sync(
        &env,
        &parent,
        &format!("{}|{}", revisions[0], revisions[1]),
        "renamed.kkbundle",
    )?;
    let packed = std::fs::read(env.env_root().join("renamed.kkbundle"))?;
    let size = u64::from_le_bytes(packed[8..16].try_into()?) as usize;
    let manifest: serde_json::Value = serde_json::from_slice(&packed[16..16 + size])?;
    let module_payload_count: usize = manifest["modules"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|module| module["data"]["payloads"].as_array())
        .map(Vec::len)
        .sum();
    assert_eq!(module_payload_count, 1);
    let contexts: Vec<_> = manifest["modules"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|module| module["name"] == "outer")
        .collect();
    assert_eq!(contexts.len(), 2);
    assert_eq!(
        contexts
            .iter()
            .filter(|module| module["data"].is_object())
            .count(),
        1
    );
    assert_eq!(
        contexts
            .iter()
            .filter(|module| module["data_source"].is_number())
            .count(),
        1
    );
    let mut invalid_manifest = manifest.clone();
    let alias = invalid_manifest["modules"]
        .as_array()
        .unwrap()
        .iter()
        .position(|module| module["data_source"].is_number())
        .unwrap();
    invalid_manifest["modules"][alias]["data_source"] = serde_json::json!(usize::MAX);
    let invalid_json = serde_json::to_vec(&invalid_manifest)?;
    let mut invalid = packed[..8].to_vec();
    invalid.extend_from_slice(&(invalid_json.len() as u64).to_le_bytes());
    invalid.extend_from_slice(&invalid_json);
    invalid.extend_from_slice(&packed[16 + size..packed.len() - 32]);
    let checksum = sha2::Sha256::digest(&invalid);
    invalid.extend_from_slice(&checksum);
    std::fs::write(env.env_root().join("invalid-source.kkbundle"), invalid)?;
    drop(tree);
    drop(outer);
    drop(leaf);
    std::fs::remove_dir_all(outer_path)?;
    std::fs::remove_dir_all(leaf_path)?;

    let receiver = env.work_dir("recipient/receiver");
    receiver.run_jj(["status"]).success();
    let before = current(&env, "recipient/receiver");
    let database = jj_lib::metadata::MetadataStore::load(
        &receiver.root().join(".kk/repo/metadata.db"),
        false,
    )?;
    let generation = database.snapshot()?.generation();
    let invalid = receiver.run_jj(["bundle", "apply", "../../invalid-source.kkbundle"]);
    assert!(!invalid.status.success(), "{invalid}");
    assert!(
        invalid
            .stderr
            .raw()
            .contains("Invalid shared module data source"),
        "{invalid}"
    );
    assert_eq!(database.snapshot()?.generation(), generation);
    assert_eq!(current(&env, "recipient/receiver"), before);
    assert!(!receiver.root().join(".kk/repo/submodules/objects").exists());
    receiver
        .run_jj(["bundle", "apply", "../../renamed.kkbundle"])
        .success();
    receiver.run_jj(["edit", &revisions[1]]).success();
    receiver
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    assert_eq!(
        receiver.read_file("new/nested/file"),
        "nested source context\n"
    );
    assert!(jj_lib::lfs::Pointer::parse(receiver.read_file("new/shared.bin").as_slice()).is_some());
    receiver
        .run_jj(["lfs", "checkout", "new/shared.bin"])
        .success();
    assert_eq!(receiver.read_file("new/shared.bin"), payload.as_slice());
    assert!(!receiver.root().join("new/.kk").exists());
    assert!(!receiver.root().join("new/nested/.kk").exists());
    receiver.run_jj(["status"]).success();
    assert_eq!(current(&env, "recipient/receiver"), revisions[1]);
    Ok(())
}

fn seed_bundle_module_store(
    registry: &jj_lib::submodule::managed::ManagedModules,
    module: jj_lib::metadata::Identity,
    source: &gix::Repository,
    pin: gix::ObjectId,
) -> testutils::TestResult {
    use gix::objs::Write as _;

    let store =
        registry.initialize_store(module, &testutils::user_settings(), gix::hash::Kind::Sha1)?;
    let backend = jj_lib::git::get_git_backend(&store)?;
    let git = backend.git_repo();
    let mut pending = vec![pin];
    let mut seen = std::collections::BTreeSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id) {
            continue;
        }
        let object = source.find_object(id)?;
        if object.kind == gix::objs::Kind::Commit {
            let commit = object.try_to_commit_ref()?;
            pending.push(commit.tree());
            pending.extend(commit.parents());
        } else if object.kind == gix::objs::Kind::Tree {
            let tree = gix::objs::TreeRef::from_bytes(&object.data, source.object_hash())?;
            for entry in tree.entries {
                if !entry.mode.is_commit() {
                    pending.push(entry.oid.to_owned());
                }
            }
        }
        git.objects.write_buf(object.kind, &object.data)?;
    }
    let id = jj_lib::backend::CommitId::from_bytes(pin.as_bytes());
    let metadata = jj_lib::git_backend::read_bundle_commit(source, &id)?;
    backend.import_bundle_metadata(&[(id, metadata)])?;
    Ok(())
}

fn init_bundle_owner_workspaces(env: &TestEnvironment, source: &str) -> testutils::TestResult {
    for name in [source, "recipient/receiver"] {
        let root = env.env_root().join(name);
        std::fs::create_dir_all(&root)?;
        pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
            &testutils::user_settings(),
            &root,
            jj_lib::ref_name::WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
            &jj_lib::default_backend_factories::default_backend_factories(),
        ))?;
    }
    Ok(())
}

fn stored_repository(env: &TestEnvironment, directory: &str) -> std::path::PathBuf {
    let git = dunce::canonicalize(env.work_dir(directory).git_dir()).unwrap();
    git.parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_owned()
}

fn current(env: &TestEnvironment, directory: &str) -> String {
    if let Some((registry, module)) = env.work_dir(directory).managed_module() {
        use jj_lib::object_id::ObjectId as _;

        return jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy::loaded_commit(
            &registry.scope(module),
        )
        .unwrap()
        .expect("module must be loaded")
        .hex();
    }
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

fn managed_commit(env: &TestEnvironment, directory: &str) -> jj_lib::commit::Commit {
    let (registry, module) = env.work_dir(directory).managed_module().unwrap();
    let pin = jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy::loaded_commit(
        &registry.scope(module),
    )
    .unwrap()
    .expect("module must be loaded");
    let store = registry
        .load_store(module, &testutils::user_settings())
        .unwrap();
    pollster::block_on(store.get_commit_async(&pin)).unwrap()
}

fn assert_module_file(commit: &jj_lib::commit::Commit, name: &str, expected: &[u8]) {
    let path = jj_lib::repo_path::RepoPath::from_internal_string(name).unwrap();
    let value = pollster::block_on(commit.tree().path_value(path)).unwrap();
    let Some(jj_lib::backend::TreeValue::File { id, .. }) = value.as_normal() else {
        panic!("expected captured module file: {name}");
    };
    assert_eq!(testutils::read_file(commit.store(), path, id), expected);
}

#[cfg(feature = "watchman")]
fn watchman_command(
    work: &crate::common::TestWorkDir,
    args: &[&str],
) -> crate::common::CommandOutput {
    work.run_jj_with(|command| {
        command
            .env_remove("KK_RANDOMNESS_SEED")
            .env_remove("KK_TIMESTAMP")
            .env_remove("KK_OP_TIMESTAMP")
            .args(args)
    })
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_root_preflight_without_modules() -> testutils::TestResult {
    let mut env = TestEnvironment::default();
    env.add_config(
        "fsmonitor.backend='watchman'\nfsmonitor.watchman.register-snapshot-trigger=false\n",
    );
    env.add_env_var(
        "KK_LOG",
        "jj_local_working_copy::local_working_copy=debug,jj_local_working_copy::fsmonitor=info,jj_cli::commands::submodule=debug",
    );
    env.run_jj_in(".", ["init", "parent"]).success();
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    for index in 0..1056 {
        parent.write_file(format!("file-{index:04}"), "original\n");
    }
    watchman_command(&parent, &["status"]).success();
    let hit = "Reusing working-copy snapshot without loading file states";
    let warm = watchman_command(&parent, &["status"]).success();
    assert!(warm.stderr.raw().contains(hit), "{warm}");
    assert_eq!(
        warm.stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{warm}"
    );
    parent.write_file("file-0000", "modified\n");
    let edited = watchman_command(&parent, &["status"]).success();
    assert!(!edited.stderr.raw().contains(hit), "{edited}");
    assert_eq!(
        edited
            .stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{edited}"
    );
    assert!(
        watchman_command(&parent, &["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );
    assert!(
        watchman_command(&parent, &["diff", "--git"])
            .success()
            .stdout
            .raw()
            .contains("+modified")
    );

    watchman_command(&parent, &["new"]).success();
    parent.write_file("file-0000", "new checkout content\n");
    watchman_command(&parent, &["status"]).success();
    watchman_command(&parent, &["restore", "file-0000"]).success();
    let restored = watchman_command(&parent, &["status"]).success();
    assert!(
        restored
            .stderr
            .raw()
            .contains("Using Watchman paths for snapshot"),
        "{restored}"
    );
    assert_eq!(
        std::fs::read_to_string(parent.root().join("file-0000"))?,
        "modified\n"
    );

    // Metadata changes are excluded from the root Watchman response. A missing
    // proof still has to trigger the complete path, then become reusable again.
    std::fs::remove_file(parent.root().join(".kk/working_copy/tree_state.snapshot"))?;
    assert!(
        !watchman_command(&parent, &["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );
    assert!(
        watchman_command(&parent, &["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );
    parent.write_file("later", "not automatically tracked\n");
    for _ in 0..2 {
        let output = watchman_command(
            &parent,
            &["--config", "snapshot.auto-track='none()'", "status"],
        )
        .success();
        assert!(
            output.stdout.raw().contains("Untracked paths:")
                && output.stdout.raw().contains("later"),
            "{output}"
        );
        assert!(!output.stderr.raw().contains(hit), "{output}");
    }
    watchman_command(&parent, &["status"]).success();
    assert!(
        watchman_command(&parent, &["file", "list"])
            .success()
            .stdout
            .raw()
            .lines()
            .any(|line| line == "later")
    );
    Ok(())
}

#[cfg(feature = "watchman")]
#[test_case(false, 2; "single_root")]
#[test_case(true, 6; "parallel_roots")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_preflight_reuses_nested_subtree(parallel: bool, expected: usize) {
    let (mut env, url, _) = nested_fixture();
    env.add_config(
        "fsmonitor.backend='watchman'\nfsmonitor.watchman.register-snapshot-trigger=false\n",
    );
    env.add_env_var(
        "KK_LOG",
        "jj_cli::commands::submodule=debug,jj_local_working_copy::fsmonitor=info,jj_local_working_copy::local_working_copy=debug",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    watchman_command(&parent, &["submodule", "add", &url, "child"]).success();
    if parallel {
        for sibling in ["second", "third"] {
            watchman_command(&parent, &["submodule", "add", &url, sibling]).success();
        }
    }

    watchman_command(&parent, &["submodule", "load", "--recursive"]).success();
    watchman_command(&parent, &["status"]).success();
    let warm = watchman_command(&parent, &["status"]).success();
    let hit = "Reusing managed module without opening Git";
    assert_eq!(warm.stderr.raw().matches(hit).count(), expected, "{warm}");
    assert_eq!(
        warm.stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{warm}"
    );
    assert!(
        warm.stderr
            .raw()
            .contains("Reusing working-copy snapshot without loading file states"),
        "{warm}"
    );

    let nested = env.work_dir("parent/child/nested");
    nested.write_file("file", "nested change\n");
    watchman_command(&parent, &["status"]).success();
    assert_module_file(
        &managed_commit(&env, "parent/child/nested"),
        "file",
        b"nested change\n",
    );
    let warm = watchman_command(&parent, &["status"]).success();
    assert_eq!(warm.stderr.raw().matches(hit).count(), expected, "{warm}");

    // A changed nested checkout must invalidate the ancestor proof even when
    // the change is entirely inside the owner's excluded metadata directory.
    watchman_command(&nested, &["describe", "-m", "metadata-only nested change"]).success();
    watchman_command(&parent, &["status"]).success();
    assert_module_file(
        &managed_commit(&env, "parent/child/nested"),
        "file",
        b"nested change\n",
    );
    let nested_commit = managed_commit(&env, "parent/child/nested");
    let outer = managed_commit(&env, "parent/child");
    let value = pollster::block_on(
        outer
            .tree()
            .path_value(jj_lib::repo_path::RepoPath::from_internal_string("nested").unwrap()),
    )
    .unwrap();
    assert!(matches!(
        value.as_normal(),
        Some(jj_lib::backend::TreeValue::GitSubmodule(id)) if id == nested_commit.id()
    ));
    nested.write_file("later", "untracked descendant\n");
    for _ in 0..2 {
        let output = watchman_command(
            &parent,
            &["--config", "snapshot.auto-track='none()'", "status"],
        )
        .success();
        assert!(
            output
                .stderr
                .raw()
                .contains("incomplete snapshot diagnostics"),
            "{output}"
        );
    }
    watchman_command(&parent, &["status"]).success();
    assert_module_file(
        &managed_commit(&env, "parent/child/nested"),
        "later",
        b"untracked descendant\n",
    );
}

fn assert_single_owner_head(env: &TestEnvironment, directory: &str) {
    let (registry, module) = env.work_dir(directory).managed_module().unwrap();
    assert_eq!(
        registry
            .repository_scope(jj_lib::metadata::ROOT)
            .record_keys("op-heads", b"")
            .unwrap()
            .len(),
        1,
        "{directory}"
    );
    assert!(
        registry
            .repository_scope(module)
            .record_keys("op-heads", b"")
            .unwrap()
            .is_empty(),
        "module must not publish independent operation heads: {directory}"
    );
    assert!(!stored_repository(env, directory).join("op_heads").exists());
}

fn assert_child_file_in_owner_history(env: &TestEnvironment, expected: &[u8]) {
    pollster::block_on(async {
        use jj_lib::metadata::ROOT;
        let settings = testutils::user_settings();
        let factories = jj_lib::default_backend_factories::default_backend_factories();
        let loader = factories.load_repo(&settings, &env.work_dir("parent").root().join(".kk/repo"))?;
        let (registry, module) = env.work_dir("parent/child").managed_module().unwrap();
        let store = registry.load_store(module, &settings)?;
        let mut pending = registry
            .repository_scope(ROOT)
            .record_keys("op-heads", b"")?
            .into_iter()
            .map(jj_lib::op_store::OperationId::new)
            .collect::<Vec<_>>();
        let mut visited = std::collections::HashSet::new();
        let child_path = jj_lib::repo_path::RepoPath::from_internal_string("child")?;
        let file_path = jj_lib::repo_path::RepoPath::from_internal_string("file")?;
        while let Some(id) = pending.pop() {
            if !visited.insert(id.clone()) {
                continue;
            }
            let operation = loader.load_operation(&id).await?;
            pending.extend_from_slice(operation.parent_ids());
            let view = operation.view().await?;
            for commit_id in view.wc_commit_ids().values() {
                let commit = loader.store().get_commit_async(commit_id).await?;
                let value = commit.tree().path_value(child_path).await?;
                let Some(jj_lib::backend::TreeValue::GitSubmodule(pin)) = value.as_normal() else {
                    continue;
                };
                let child = store.get_commit_async(pin).await?;
                let value = child.tree().path_value(file_path).await?;
                if let Some(jj_lib::backend::TreeValue::File { id, .. }) = value.as_normal()
                    && testutils::read_file(&store, file_path, id) == expected
                {
                    return testutils::TestResult::Ok(());
                }
            }
        }
        panic!("child file contents were not retained by owner operation history");
    })
    .unwrap();
}

fn assert_managed_loaded(env: &TestEnvironment, directory: &str, expected: bool) {
    let work = env.work_dir(directory);
    assert!(!work.root().join(".kk").exists());
    let loaded = work.managed_module().is_some_and(|(registry, module)| {
        jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy::loaded_commit(
            &registry.scope(module),
        )
        .unwrap()
        .is_some()
    });
    assert_eq!(loaded, expected, "load state of {directory}");
}

fn managed_module_cache(env: &TestEnvironment, directory: &str) -> std::path::PathBuf {
    let work = env.work_dir(directory);
    let (_, module) = work.managed_module().expect("managed module identity");
    let root = work
        .root()
        .ancestors()
        .skip(1)
        .find(|path| path.join(".kk").is_dir())
        .unwrap();
    root.join(".kk/managed-cache/unloaded")
        .join(jj_lib::hex_util::encode_hex(&module))
}

fn managed_module_checkout(env: &TestEnvironment, directory: &str) -> Vec<u8> {
    let (registry, module) = env.work_dir(directory).managed_module().unwrap();
    registry
        .scope(module)
        .record("module-checkout", b"")
        .unwrap()
        .unwrap()
}

fn assert_managed_unloaded(env: &TestEnvironment, directory: &str) {
    assert_managed_loaded(env, directory, false);
    match std::fs::read_dir(env.work_dir(directory).root()) {
        Ok(entries) => assert_eq!(entries.count(), 0),
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
    }
}

fn assert_checkout_state(env: &TestEnvironment, directory: &str, path: &str, id: &str) {
    let parent = env.work_dir(directory);
    let child_directory = format!("{directory}/{path}");
    assert_eq!(current(env, &child_directory), id);
    let (registry, module) = env.work_dir(&child_directory).managed_module().unwrap();
    let parent_module = parent
        .managed_module()
        .map_or(jj_lib::metadata::ROOT, |(_, id)| id);
    let states =
        jj_lib::submodule::SubmoduleStates::load_managed(&registry.scope(parent_module)).unwrap();
    let state = &states.modules[path];
    assert_eq!(state.checkout.as_deref(), Some(id));
    assert_eq!(state.recorded.as_deref(), Some(id));
    let store = registry
        .load_store(module, &testutils::user_settings())
        .unwrap();
    let commit = store
        .get_commit(&jj_lib::backend::CommitId::try_from_hex(id).unwrap())
        .unwrap();
    let change = commit.change_id().reverse_hex();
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
    let (_, other_id) = env.work_dir("parent/deps/other").managed_module().unwrap();
    let workspace: jj_lib::metadata::Identity = std::fs::read(parent.root().join(".kk/working_copy/owner"))
        .unwrap().try_into().unwrap();
    let write_record = |module, kind: &str, key: &[u8], bytes: Vec<u8>| {
        let metadata = jj_lib::metadata::MetadataStore::load(
            &parent.root().join(".kk/repo/metadata.db"), true,
        ).unwrap();
        let owner = metadata.session().unwrap();
        owner.begin().unwrap();
        owner.scope(module, workspace).set_record(kind, key, Some(bytes)).unwrap();
        owner.commit().unwrap();
    };
    let checkout = managed_module_checkout(&env, "parent/deps/other");
    let before = current(&env, "parent");
    write_record(other_id, "module-checkout", b"", b"invalid checkout state".to_vec());
    let failed = parent.run_jj(["status"]);
    assert!(!failed.status.success(), "{failed}");
    assert_eq!(current(&env, "parent"), before);
    write_record(other_id, "module-checkout", b"", checkout);
    parent.run_jj(["status"]).success();
    let before = current(&env, "parent");
    write_record(jj_lib::metadata::ROOT, "placements", b"deps/other", b"invalid binding".to_vec());
    let failed = parent.run_jj(["status"]);
    assert!(!failed.status.success(), "{failed}");
    assert_eq!(current(&env, "parent"), before);
    write_record(jj_lib::metadata::ROOT, "placements", b"deps/other", other_id.to_vec());
    parent.run_jj(["status"]).success();
    let diff = parent.run_jj(["diff", "--git"]).success();
    assert!(diff.stdout.raw().contains("160000"));
    let original_owner = current(&env, "parent");
    parent.run_jj(["new"]).success();
    std::fs::write(parent.root().join("deps/child/file"), "changed\n").unwrap();
    let before = current(&env, "parent");
    parent.run_jj(["status"]).success();
    let snapshotted = current(&env, "parent/deps/child");
    assert_ne!(snapshotted, id);
    assert_ne!(current(&env, "parent"), before);
    let child = env.work_dir("parent/deps/child");
    let captured = managed_commit(&env, "parent/deps/child");
    let file_path = jj_lib::repo_path::RepoPath::from_internal_string("file").unwrap();
    let value = pollster::block_on(captured.tree().path_value(file_path)).unwrap();
    let Some(jj_lib::backend::TreeValue::File { id: file_id, .. }) = value.as_normal() else {
        panic!("expected captured child file");
    };
    assert_eq!(testutils::read_file(captured.store(), file_path, file_id), b"changed\n");
    let before = current(&env, "parent");
    child
        .run_jj(["describe", "--ignore-immutable", "-m", "Same change"])
        .success();
    assert_ne!(current(&env, "parent/deps/child"), id);
    parent.run_jj(["submodule", "list"]).success();
    assert_ne!(current(&env, "parent"), before);
    let described = current(&env, "parent/deps/child");
    assert_eq!(described, snapshotted, "owner description must not rewrite module content");
    assert!(
        parent
            .run_jj(["diff", "--git"])
            .success()
            .stdout
            .raw()
            .contains(&described)
    );
    child.run_jj(["new"]).success();
    child.write_file("file", "changed again\n");
    parent.run_jj(["status"]).success();
    let changed = current(&env, "parent/deps/child");
    assert_ne!(changed, described);
    let diff = parent.run_jj(["diff", "--git"]).success();
    assert!(diff.stdout.raw().contains(&changed));
    let files = parent.run_jj(["file", "list"]).success();
    assert!(files.stdout.raw().contains("deps/child\n"));
    assert!(!files.stdout.raw().contains("deps/child/file"));

    // Owner checkout now aligns the child and resets its observation baseline.
    parent.run_jj(["new", &original_owner]).success();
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
    let native = gix::open(child.git_dir()).unwrap();
    let retained = native.find_commit(gix::ObjectId::from_hex(changed.as_bytes()).unwrap()).unwrap();
    let tree = retained.tree().unwrap();
    let file = tree.find_entry("file").unwrap();
    assert_eq!(file.object().unwrap().into_blob().data, b"changed again\n");
}

#[test]
fn test_list_uses_both_ids_theme_labels_and_color_choice() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let plain = parent
        .run_jj(["submodule", "list", "--color=never"])
        .success();
    let commit = managed_commit(&env, "parent/child");
    let change = commit.change_id().reverse_hex();
    assert_eq!(commit.id().to_string(), id);
    let revision = format!("{} {}", &change[..8], &id[..8]);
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
    let custom_ids = parent
        .run_jj([
            "--config=template-aliases.'format_short_change_id(id)'='id.short(16)'",
            "--config=template-aliases.'format_short_commit_id(id)'='id.short(20)'",
            "submodule",
            "list",
            "--color=never",
        ])
        .success();
    let revision = format!("{} {}", &change[..16], &id[..20]);
    assert_eq!(
        custom_ids.stdout.raw(),
        format!("synced child {revision} {revision}\n")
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
fn test_module_list_shortest_ids_disambiguate_native_history() {
    let (env, url, original) = fixture();
    let remote = gix::open(&url).unwrap();
    let mut ids = vec![original];
    for index in 0..16 {
        let tip = testutils::git::add_commit(
            &remote,
            "refs/heads/main",
            "file",
            format!("revision {index}\n").as_bytes(),
            "Native history",
            &[gix::ObjectId::from_hex(ids.last().unwrap().as_bytes()).unwrap()],
        ).commit_id.to_string();
        let collides = ids.iter().any(|id| id[..1] == tip[..1]);
        ids.push(tip);
        if collides {
            break;
        }
    }
    let tip = ids.last().unwrap();
    let prefix_len = (1..=tip.len()).find(|&len| {
        ids[..ids.len() - 1].iter().all(|id| id[..len] != tip[..len])
    }).unwrap();
    assert!(prefix_len > 1, "17 native commit IDs must collide in one hex digit");
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    assert_eq!(current(&env, "parent/child"), *tip);
    let output = parent.run_jj([
        "--config=template-aliases.'format_short_change_id(id)'='id.short(8)'",
        "--config=template-aliases.'format_short_commit_id(id)'='id.shortest(1)'",
        "submodule", "list", "--color=never",
    ]).success();
    let columns = output.stdout.raw().split_whitespace().collect::<Vec<_>>();
    assert_eq!(columns.len(), 6);
    assert_eq!(columns[3], &tip[..prefix_len]);
    assert_eq!(columns[5], &tip[..prefix_len]);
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
    parent.run_jj(["workspace", "add", "-r", "@-", "../second"]).success();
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
        let database = jj_lib::metadata::MetadataStore::load(
            &parent.root().join(".kk/repo/metadata.db"), false,
        ).unwrap();
        let pending = database.pending_preparation().unwrap().unwrap();
        let intent: serde_json::Value = serde_json::from_slice(&pending.intent).unwrap();
        assert_eq!(intent["kind"], "shallow-modules");
        assert!(!intent["entries"].as_array().unwrap().is_empty());
    }

    parent.run_jj(["shallow"]).success();
    let backing = gix::open(&git_path).unwrap();
    assert!(backing.find_object(old).is_err());
    assert!(backing.find_object(pin).is_ok());
    assert!(backing.find_object(tip).is_ok());
    assert_eq!(current(&env, "parent"), before);
    assert_managed_loaded(&env, "parent/child", !cached);
    let database = jj_lib::metadata::MetadataStore::load(
        &parent.root().join(".kk/repo/metadata.db"), false,
    ).unwrap();
    assert!(database.pending_preparation().unwrap().is_none());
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
    let (env, url, leaf) = nested_fixture();
    let source = gix::open(&url).unwrap();
    let tip = source.head_commit().unwrap();
    let middle = tip.parent_ids().next().unwrap().detach();
    let pins = [tip.id, gix::ObjectId::from_hex(leaf.as_bytes()).unwrap()];
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    let stores = [
        env.work_dir("parent/child").git_dir(),
        env.work_dir("parent/child/nested").git_dir(),
    ];
    parent.run_jj(["submodule", "unload", "child"]).success();
    let output = parent.run_jj(["shallow", "-n"]).success();
    assert!(output.stderr.raw().contains("managed submodules"));
    for store in &stores {
        assert!(gix::open(store).unwrap().find_commit(middle).is_ok());
    }
    assert!(!parent.root().join("child/.kk").exists());
    let output = parent.run_jj(["shallow"]).success();
    assert!(output.stderr.raw().contains("managed submodules"));
    for (store, pin) in stores.iter().zip(pins) {
        let git = gix::open(store).unwrap();
        assert!(git.find_commit(middle).is_err());
        assert!(git.find_commit(pin).is_ok());
    }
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
        assert_managed_loaded(&env, &format!("parent/{path}"), true);
        assert_managed_loaded(&env, &format!("parent/{path}/nested"), false);
    }

    parent
        .run_jj(["submodule", "load", "--all", "--recursive"])
        .success();
    for path in ["first", "second"] {
        assert_managed_loaded(&env, &format!("parent/{path}/nested"), true);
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
    assert_managed_loaded(&env, "parent/child", true);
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
        assert_managed_unloaded(&env, &format!("parent/{path}"));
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
        assert_managed_loaded(&env, &format!("parent/{path}/nested"), true);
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
    assert_managed_unloaded(&env, "parent/child");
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
    let cache = managed_module_cache(&env, "parent/child");
    assert_eq!(
        std::fs::read_to_string(cache.join("scratch")).unwrap(),
        "untracked\n"
    );
    assert!(!cache.join(".kk").exists());
    assert_managed_unloaded(&env, "parent/child");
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
    std::fs::create_dir_all(parent.root().join("child")).unwrap();
    std::fs::write(parent.root().join("child/local"), "new local file\n").unwrap();
    let update = parent.run_jj(["submodule", "load"]);
    assert_eq!(update.status.code(), Some(1), "{update}");
    assert!(
        update
            .stderr
            .raw()
            .contains("Module destination is not empty"),
        "{update}"
    );
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/local")).unwrap(),
        "new local file\n"
    );
    std::fs::remove_file(parent.root().join("child/local")).unwrap();
    let cache = managed_module_cache(&env, "parent/child");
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
    let outer_pin = current(&env, "parent/child");
    let nested_pin = current(&env, "parent/child/nested");
    let pushed = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(child.git_dir())
        .args(["push", &url, &format!("{outer_pin}:refs/heads/topic")])
        .output()
        .unwrap();
    assert!(pushed.status.success(), "{}", String::from_utf8_lossy(&pushed.stderr));
    parent.run_jj(["submodule", "load", "child", "--revision", "topic"]).success();
    assert_eq!(current(&env, "parent/child"), outer_pin);
    assert_eq!(current(&env, "parent/child/nested"), nested_pin);
    let remote = gix::open(&url).unwrap();
    assert!(remote.find_commit(gix::ObjectId::from_hex(outer_pin.as_bytes()).unwrap()).is_ok());
    assert!(remote.try_find_object(gix::ObjectId::from_hex(nested_pin.as_bytes()).unwrap()).unwrap().is_none());
    let (registry, module) = child.managed_module().unwrap();
    assert_eq!(registry.repository_scope(module).record("remote-heads", b"refs/heads/topic").unwrap(),
        Some(gix::ObjectId::from_hex(outer_pin.as_bytes()).unwrap().as_bytes().to_vec()));
    drop(registry);
    parent.run_jj(["status"]).success();
    child.run_jj(["submodule", "unload", "nested"]).success();
    let cache = managed_module_cache(&env, "parent/child/nested");
    let removal = parent.run_jj(["submodule", "remove", "child"]);
    assert!(!removal.status.success(), "{removal}");
    assert!(removal.stderr.raw().contains("unpublished"));
    assert!(!cache.join(".kk").exists());
    assert_eq!(current(&env, "parent/child"), outer_pin);
    assert!(std::fs::read_to_string(parent.root().join(".gitmodules")).unwrap().contains("child"));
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
fn test_watchman_snapshot_settings_use_effective_scan_inputs() {
    let (mut env, url, _) = fixture();
    env.add_config(
        "fsmonitor.backend='watchman'\nfsmonitor.watchman.register-snapshot-trigger=false\n\
         snapshot.max-new-file-size='1MiB'\nsnapshot.auto-track='selected()'\n\
         fileset-aliases.'selected()'='all()'\nworking-copy.exec-bit-change='auto'\n\
         ui.conflict-marker-style='diff'\n",
    );
    env.add_env_var(
        "KK_LOG",
        "jj_cli::commands::submodule::managed_snapshot=debug,jj_local_working_copy::local_working_copy=debug",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    watchman_command(&parent, &["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    let hit = "Reusing managed module without opening Git";
    let owner_hit = "Reusing working-copy snapshot without loading file states";
    watchman_command(&parent, &["status"]).success();
    for config in [
        "ui.color='never'",
        "ui.color='auto'",
        "snapshot.max-new-file-size=1048576",
        "snapshot.auto-track='selected()'",
    ] {
        let output = watchman_command(&parent, &["--config", config, "status"]).success();
        assert!(output.stderr.raw().contains(hit), "{config}: {output}");
        assert!(output.stderr.raw().contains(owner_hit), "{config}: {output}");
    }
    for config in [
        "snapshot.max-new-file-size=12345",
        "working-copy.exec-bit-change='ignore'",
        "ui.conflict-marker-style='git'",
        "snapshot.auto-track='none()'",
        "fileset-aliases.'selected()'='none()'",
    ] {
        let output = watchman_command(&parent, &["--config", config, "status"]).success();
        assert!(!output.stderr.raw().contains(hit), "{config}: {output}");
        assert!(!output.stderr.raw().contains(owner_hit), "{config}: {output}");
        let reset = watchman_command(&parent, &["status"]).success();
        assert!(!reset.stderr.raw().contains(hit), "{config}: {reset}");
        let warm = watchman_command(&parent, &["status"]).success();
        assert!(warm.stderr.raw().contains(hit), "{warm}");
    }
    child.write_file("later", "pending\n");
    let pin = current(&env, "parent/child");
    watchman_command(
        &parent,
        &["--config", "fileset-aliases.'selected()'='none()'", "status"],
    )
    .success();
    assert_eq!(current(&env, "parent/child"), pin);
    watchman_command(&parent, &["--config", "ui.color='never'", "status"]).success();
    assert_module_file(&managed_commit(&env, "parent/child"), "later", b"pending\n");
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_snapshot_settings_keep_legacy_proof_separate() -> testutils::TestResult {
    let (mut env, url, _) = fixture();
    env.add_config(
        "fsmonitor.backend='watchman'\nfsmonitor.watchman.register-snapshot-trigger=false\n",
    );
    env.add_env_var("KK_LOG", "jj_cli::commands::submodule::managed_snapshot=debug");
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    watchman_command(&parent, &["submodule", "add", &url, "child"]).success();
    watchman_command(&parent, &["status"]).success();
    let hit = "Reusing managed module without opening Git";
    let warm = watchman_command(&parent, &["status"]).success();
    assert!(warm.stderr.raw().contains(hit), "{warm}");

    // Reproduce an older writer replacing the sole module record. Even an
    // otherwise matching proof in the old slot cannot authorize a new hit.
    let db = rusqlite::Connection::open(parent.root().join(".kk/repo/metadata.db"))?;
    let read = || -> testutils::TestResult<serde_json::Value> {
        let bytes: Vec<u8> = db.query_row(
            "SELECT value FROM metadata_records WHERE kind='snapshot-proof'",
            [],
            |row| row.get(0),
        )?;
        Ok(serde_json::from_slice(&bytes)?)
    };
    let legacy = read()?["watchman_v3"].take();
    assert!(legacy["clock"].is_string());
    assert_eq!(
        db.execute(
            "UPDATE metadata_records SET value=? WHERE kind='snapshot-proof'",
            [serde_json::to_vec(&legacy)?],
        )?,
        1
    );
    let cold = watchman_command(&parent, &["status"]).success();
    assert!(!cold.stderr.raw().contains(hit), "{cold}");
    let mut both = read()?;
    let updated = both.as_object_mut().unwrap().remove("watchman_v3").unwrap();
    assert_eq!(updated["clock"], legacy["clock"]);
    assert_eq!(both, legacy);
    let warm = watchman_command(&parent, &["status"]).success();
    assert!(warm.stderr.raw().contains(hit), "{warm}");

    env.work_dir("parent/child")
        .write_file("file", "new contents\n");
    let changed = watchman_command(&parent, &["status"]).success();
    assert!(!changed.stderr.raw().contains(hit), "{changed}");
    assert_module_file(
        &managed_commit(&env, "parent/child"),
        "file",
        b"new contents\n",
    );
    assert!(read()?.get("clock").is_none());
    Ok(())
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
        "jj_cli::commands::submodule::managed_snapshot=debug,jj_local_working_copy::fsmonitor=info",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    watchman_command(&parent, &["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    let hit = "Reusing managed module without opening Git";
    watchman_command(&parent, &["status"]).success();
    let warm = watchman_command(&parent, &["status"]).success();
    assert!(warm.stderr.raw().contains(hit), "{warm}");
    assert_eq!(
        warm.stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{warm}"
    );

    // A burst of private Git/KK events must not be queried repeatedly. The
    // module proof stays usable, and the first real edit must still be seen.
    let root = parent.root().canonicalize().unwrap();
    let key = jj_lib::content_hash::blake2b_hash(&root.as_os_str().as_encoded_bytes().to_vec());
    let cursor = || {
        jj_lib::derived_data::DerivedDataStore::new(root.join(".kk/repo"))
            .namespace::<Vec<String>>("submodule-snapshots", "watchman-shared-v3")
            .unwrap()
            .get(&key)
            .unwrap()
    };
    let before = cursor();
    parent.write_file(".kk/watchman-cursor-test", "metadata\n");
    let idle = watchman_command(&parent, &["status"]).success();
    assert!(idle.stderr.raw().contains(hit), "{idle}");
    let after = cursor();
    assert_eq!(before[0], after[0]);
    assert_ne!(before[3], after[3]);

    child.write_file("file", "changed from the parent\n");
    let changed = watchman_command(&parent, &["status"]).success();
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
        watchman_command(&parent, &["diff", "--git"])
            .success()
            .stdout
            .raw()
            .contains("160000")
    );
    assert!(
        watchman_command(&parent, &["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );

    let pin = current(&env, "parent/child");
    watchman_command(&parent, &["describe", "-m", "metadata-only owner rewrite"]).success();
    let metadata = watchman_command(&parent, &["status"]).success();
    assert_eq!(current(&env, "parent/child"), pin);
    assert!(metadata.stderr.raw().contains(hit), "{metadata}");
    assert!(
        watchman_command(&parent, &["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );

    let configured = watchman_command(
        &parent,
        &["--config", "snapshot.max-new-file-size=12345", "status"],
    )
    .success();
    assert!(!configured.stderr.raw().contains(hit), "{configured}");
    watchman_command(&parent, &["status"]).success();
    assert!(
        watchman_command(&parent, &["status"])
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
    watchman_command(&parent, &["status"]).success();
    assert!(
        watchman_command(&parent, &["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );
    std::fs::write(&external_ignore, "external-pattern\n").unwrap();
    let ignored_rules = watchman_command(&parent, &["status"]).success();
    assert!(!ignored_rules.stderr.raw().contains(hit), "{ignored_rules}");
    assert!(
        watchman_command(&parent, &["status"])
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
    let fresh = watchman_command(&parent, &["status"]).success();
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
        watchman_command(&parent, &["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );

    // Invalidate only the disposable module proof, never owner history/state.
    rusqlite::Connection::open(parent.root().join(".kk/repo/metadata.db"))
        .unwrap()
        .execute(
            "DELETE FROM metadata_records WHERE kind='snapshot-proof'",
            [],
        )
        .unwrap();
    let cold = watchman_command(&parent, &["status"]).success();
    assert!(!cold.stderr.raw().contains(hit), "{cold}");
    assert!(
        watchman_command(&parent, &["status"])
            .success()
            .stderr
            .raw()
            .contains(hit)
    );
    let readonly = watchman_command(&parent, &["--ignore-working-copy", "status"]).success();
    assert!(!readonly.stderr.raw().contains(hit), "{readonly}");
    assert!(
        !readonly.stderr.raw().contains("Querying Watchman"),
        "{readonly}"
    );
    watchman_command(&parent, &["new"]).success();
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "changed from the parent\n"
    );
}

#[cfg(feature = "watchman")]
fn watchman_parent_with_child() -> TestEnvironment {
    let (mut env, url, _) = fixture();
    env.add_config(
        "fsmonitor.backend='watchman'\nfsmonitor.watchman.register-snapshot-trigger=false\n",
    );
    env.add_env_var(
        "KK_LOG",
        "jj_local_working_copy::local_working_copy=debug,jj_cli::commands::submodule::managed_snapshot=debug",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    watchman_command(&parent, &["submodule", "add", &url, "child"]).success();
    env
}

#[cfg(feature = "watchman")]
fn assert_parent_snapshot_file(parent: &crate::common::TestWorkDir, path: &str, expected: &str) {
    let recorded = watchman_command(
        parent,
        &["--ignore-working-copy", "file", "show", "-r", "@", path],
    )
    .success();
    assert_eq!(recorded.stdout.raw(), expected);
}

#[cfg(feature = "watchman")]
fn assert_parent_snapshot_pointer(parent: &crate::common::TestWorkDir, path: &str, contents: &str) {
    use sha2::Digest as _;

    let oid = format!("{:x}", sha2::Sha256::digest(contents));
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
        contents.len()
    );
    assert_parent_snapshot_file(parent, path, &pointer);
    assert_eq!(parent.read_file(path), contents);
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_parent_snapshot_ordinary_edits_do_not_copy_lfs_paths() -> testutils::TestResult {
    let env = watchman_parent_with_child();
    let parent = env.work_dir("parent");
    parent.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    parent.create_dir("assets");
    parent.write_file("assets/data.bin", "payload\n");
    parent.write_file("assets/untouched.bin", "other payload\n");
    parent.write_file("ordinary", "original\n");
    parent.write_file("to-delete", "tracked\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    // Changing .gitattributes invalidates the conversion settings. Finish
    // that rescan before measuring edits with an unchanged policy.
    parent.write_file("ordinary", "warm\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    let count = || -> rusqlite::Result<i64> {
        let db = rusqlite::Connection::open(parent.root().join(".kk/repo/metadata.db"))?;
        db.query_row(
            "SELECT count(*) FROM metadata WHERE namespace=?1 AND context='v1'
             AND instr(CAST(value AS TEXT), 'data.bin') > 0",
            [format!(
                "{}:lfs-path-policies",
                jj_lib::hex_util::encode_hex(&jj_lib::metadata::ROOT)
            )],
            |row| row.get(0),
        )
    };
    let before = count()?;
    for contents in ["first\n", "second\n", "third\n"] {
        parent.write_file("ordinary", contents);
        watchman_command(&parent, &["util", "snapshot"]).success();
        assert_parent_snapshot_file(&parent, "ordinary", contents);
    }

    assert_eq!(count()?, before);

    // Keep an unrelated pointer in the same directory. Replacing a tracked
    // payload must not copy the tree's full set of LFS paths to a new key.
    for contents in ["changed payload\n", "another payload\n", "payload\n"] {
        // Recreating the file also notifies its parent directory.
        std::fs::remove_file(parent.root().join("assets/data.bin"))?;
        parent.write_file("assets/data.bin", contents);
        watchman_command(&parent, &["util", "snapshot"]).success();
        assert_parent_snapshot_pointer(&parent, "assets/data.bin", contents);
        assert!(!parent.root().join(".kklfs").exists());
    }

    assert_eq!(count()?, before);

    // The notification names a known ordinary file, but the scan finds a deletion.
    std::fs::remove_file(parent.root().join("to-delete"))?;
    watchman_command(&parent, &["util", "snapshot"]).success();
    let files = watchman_command(&parent, &["--ignore-working-copy", "file", "list"]).success();
    assert!(!files.stdout.raw().lines().any(|line| line == "to-delete"));
    assert!(count()? > before, "the fallback must exercise the policy cache");

    // Removing the rule still needs the prior pointer, even with an ordinary edit.
    parent.write_file(".gitattributes", "");
    parent.write_file("ordinary", "fourth\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    let manifest = std::fs::read_to_string(parent.root().join(".kklfs"))?;
    assert!(manifest.contains("assets/data.bin"));
    assert!(manifest.contains("assets/untouched.bin"));
    assert_eq!(parent.read_file("assets/data.bin"), "payload\n");
    Ok(())
}

#[cfg(feature = "watchman")]
#[test_case(false; "loaded")]
#[test_case(true; "unloaded")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_parent_snapshot_after_path_restore(unload: bool) {
    let env = watchman_parent_with_child();
    let parent = env.work_dir("parent");
    if unload {
        watchman_command(&parent, &["submodule", "unload", "child"]).success();
    }

    parent.write_file("ordinary", "original\n");
    parent.write_file("other", "untouched\n");
    watchman_command(&parent, &["new"]).success();
    parent.write_file("ordinary", "first edit\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    watchman_command(&parent, &["restore", "ordinary"]).success();
    assert_eq!(parent.read_file("ordinary"), "original\n");

    parent.write_file("other", "after path restore\n");
    let result = watchman_command(&parent, &["util", "snapshot"]).success();
    assert!(
        result.stderr.raw().contains("Using Watchman paths for snapshot"),
        "{result}"
    );
    assert_parent_snapshot_file(&parent, "other", "after path restore\n");
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_parent_snapshot_after_ordinary_restore() {
    let env = watchman_parent_with_child();
    let parent = env.work_dir("parent");
    // Restore must replace the rule file. A deletion alone would force a rescan.
    parent.write_file(".gitignore", "");
    parent.write_file("ordinary", "original\n");
    parent.write_file("other", "untouched\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    let op = parent.current_operation_id();
    let restore = || {
        watchman_command(&parent, &["op", "restore", &op]).success();
    };
    parent.write_file("ordinary", "first edit\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    restore();
    assert_eq!(parent.read_file("ordinary"), "original\n");
    parent.write_file("ordinary", "second edit\n");
    parent.write_file("other", "concurrent edit\n");
    let result = watchman_command(&parent, &["util", "snapshot"]).success();
    let incremental = "Using Watchman paths for snapshot";
    assert!(result.stderr.raw().contains(incremental), "{result}");
    assert!(
        result.stderr.raw().contains("Reusing managed module without opening Git"),
        "{result}"
    );
    assert_parent_snapshot_file(&parent, "ordinary", "second edit\n");
    assert_parent_snapshot_file(&parent, "other", "concurrent edit\n");

    // A checkout that changes ignore rules cannot carry the ordinary-file proof.
    parent.write_file(".gitignore", "hidden\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    parent.write_file("hidden", "now visible\n");
    restore();
    let rescan = watchman_command(&parent, &["util", "snapshot"]).success();
    assert!(!rescan.stderr.raw().contains(incremental), "{rescan}");
    assert_parent_snapshot_file(&parent, "hidden", "now visible\n");

    // Parent and child notifications arriving after an ordinary checkout
    // must both be consumed, despite retaining the old shared cursor.
    restore();
    parent.write_file("ordinary", "third edit\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    restore();
    env.work_dir("parent/child").write_file("file", "child edit\n");
    parent.write_file("other", "another edit\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    assert_parent_snapshot_file(&parent, "other", "another edit\n");
    assert_module_file(
        &managed_commit(&env, "parent/child"),
        "file",
        b"child edit\n",
    );
}

#[cfg(feature = "watchman")]
fn has_module_proof(work: &crate::common::TestWorkDir) -> bool {
    let (registry, module) = work.managed_module().unwrap();
    registry
        .scope(module)
        .record("snapshot-proof", b"")
        .unwrap()
        .is_some()
}

#[cfg(feature = "watchman")]
#[test_case(false; "operation")]
#[test_case(true; "path")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_parent_snapshot_after_module_restore(by_path: bool) {
    let env = watchman_parent_with_child();
    let parent = env.work_dir("parent");
    let child = env.work_dir("parent/child");
    parent.write_file("ordinary", "original\n");
    watchman_command(&parent, &["new"]).success();
    let op = parent.current_operation_id();
    child.write_file("file", "first child edit\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    if by_path {
        watchman_command(&parent, &["restore", "child"]).success();
    } else {
        watchman_command(&parent, &["op", "restore", &op]).success();
    }

    assert_eq!(child.read_file("file"), "original\n");

    // A parent proof alone doesn't prevent a complete rescan of the child.
    assert!(has_module_proof(&child));
    child.write_file("file", "second child edit\n");
    parent.write_file("ordinary", "concurrent parent edit\n");
    let result = watchman_command(&parent, &["util", "snapshot"]).success();
    assert_parent_snapshot_file(&parent, "ordinary", "concurrent parent edit\n");
    assert_module_file(
        &managed_commit(&env, "parent/child"),
        "file",
        b"second child edit\n",
    );
    assert!(
        result.stderr.raw().contains("Using Watchman paths for snapshot"),
        "{result}"
    );
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_module_restore_exposes_ignored_files() {
    let env = watchman_parent_with_child();
    let parent = env.work_dir("parent");
    let child = env.work_dir("parent/child");
    // A rule replacement must expose previously ignored paths even if the
    // files themselves have not changed since the last successful snapshot.
    child.write_file(".gitignore", "");
    watchman_command(&parent, &["util", "snapshot"]).success();
    let op = parent.current_operation_id();
    child.write_file(".gitignore", "hidden\n");
    child.write_file("hidden", "now visible\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    watchman_command(&parent, &["op", "restore", &op]).success();
    assert!(!has_module_proof(&child));
    watchman_command(&parent, &["util", "snapshot"]).success();
    assert_module_file(
        &managed_commit(&env, "parent/child"),
        "hidden",
        b"now visible\n",
    );
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_nested_lfs_edit_after_module_restore() {
    use sha2::Digest as _;

    let (env, url, _) = nested_fixture();
    env.add_config(
        "fsmonitor.backend='watchman'\nfsmonitor.watchman.register-snapshot-trigger=false\n",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    watchman_command(&parent, &["submodule", "add", &url, "child"]).success();
    watchman_command(&parent, &["submodule", "load", "--recursive"]).success();
    let leaf = env.work_dir("parent/child/nested");
    leaf.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    leaf.write_file("asset.bin", "original\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    let op = parent.current_operation_id();
    leaf.write_file("asset.bin", "first edit\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    watchman_command(&parent, &["op", "restore", &op]).success();
    assert_eq!(leaf.read_file("asset.bin"), "original\n");
    assert!(has_module_proof(&leaf));

    let contents = "new nested content\n";
    leaf.write_file("asset.bin", contents);
    leaf.write_file("other", "nearby change\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    let oid = format!("{:x}", sha2::Sha256::digest(contents));
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
        contents.len()
    );
    let recorded = managed_commit(&env, "parent/child/nested");
    assert_module_file(&recorded, "asset.bin", pointer.as_bytes());
    assert_module_file(&recorded, "other", b"nearby change\n");
    assert_eq!(leaf.read_file("asset.bin"), contents);
}

#[cfg(feature = "watchman")]
#[test_case(false; "operation")]
#[test_case(true; "path")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_parent_snapshot_after_lfs_restore(by_path: bool) {
    let env = watchman_parent_with_child();
    let parent = env.work_dir("parent");
    parent.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    parent.write_file("asset.bin", "original\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    watchman_command(&parent, &["new"]).success();
    let op = parent.current_operation_id();
    parent.write_file("asset.bin", "first edit\n");
    watchman_command(&parent, &["util", "snapshot"]).success();
    if by_path {
        watchman_command(&parent, &["restore", "asset.bin"]).success();
    } else {
        watchman_command(&parent, &["op", "restore", &op]).success();
    }

    assert_eq!(parent.read_file("asset.bin"), "original\n");

    let contents = "edited after restoring the original\n";
    parent.write_file("asset.bin", contents);
    parent.write_file("other", "new file\n");
    let result = watchman_command(&parent, &["util", "snapshot"]).success();
    assert_parent_snapshot_file(&parent, "other", "new file\n");
    assert_parent_snapshot_pointer(&parent, "asset.bin", contents);
    assert!(
        result.stderr.raw().contains("Using Watchman paths for snapshot"),
        "{result}"
    );
}

#[test]
#[cfg(feature = "watchman")]
#[ignore = "requires an installed Watchman service"]
fn test_watchman_parent_pending_lfs_preserves_shared_coverage() -> testutils::TestResult {
    use sha2::Digest as _;

    let (mut env, url, _) = fixture();
    env.add_config(
        "fsmonitor.backend = 'watchman'\nfsmonitor.watchman.register-snapshot-trigger = false\n",
    );
    env.add_env_var(
        "KK_LOG",
        "jj_cli::commands::submodule=debug,jj_local_working_copy::fsmonitor=info,jj_local_working_copy::local_working_copy=debug",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    watchman_command(&parent, &["submodule", "add", &url, "child"]).success();

    parent.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    parent.write_file("ordinary", "original\n");
    // Exercise the file-state cache with LFS pointers in a large working copy.
    for index in 0..1024 {
        parent.write_file(&format!("ordinary-{index}"), "unchanged\n");
    }
    let payload = b"late payload";
    let oid = format!("{:x}", sha2::Sha256::digest(payload));
    let pointer = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize {}\n",
        payload.len()
    );
    for name in ["restore.bin", "edit.bin", "delete.bin"] {
        parent.write_file(name, &pointer);
    }
    watchman_command(&parent, &["status"]).success();
    let objects = parent.git_dir().join("lfs/objects");
    assert!(!objects.exists());

    let hit = "Reusing working-copy snapshot without loading file states";
    let child_hit = "Reusing managed module without opening Git";
    let warm = watchman_command(&parent, &["status"]).success();
    assert!(warm.stderr.raw().contains("Some(Clock("), "{warm}");
    assert!(warm.stderr.raw().contains(hit), "{warm}");
    assert!(warm.stderr.raw().contains(child_hit), "{warm}");

    parent.write_file("ordinary", "parent edit\n");
    let child = env.work_dir("parent/child");
    child.write_file("file", "child edit\n");
    parent.write_file("edit.bin", "keep the user edit\n");
    std::fs::remove_file(parent.root().join("delete.bin"))?;
    watchman_command(&parent, &["status"]).success();
    let parent_file = watchman_command(
        &parent,
        &["--ignore-working-copy", "file", "show", "-r", "@", "ordinary"],
    )
    .success();
    assert_eq!(parent_file.stdout.raw(), "parent edit\n");
    assert_module_file(
        &managed_commit(&env, "parent/child"),
        "file",
        b"child edit\n",
    );

    let object = objects.join(&oid[..2]).join(&oid[2..4]).join(&oid);
    std::fs::create_dir_all(object.parent().unwrap())?;
    let still_pending = watchman_command(&parent, &["status"]).success();
    assert!(
        still_pending.stderr.raw().contains("Some(Clock("),
        "{still_pending}"
    );
    assert_eq!(
        std::fs::read_to_string(parent.root().join("restore.bin"))?,
        pointer
    );
    std::fs::write(object, payload)?;
    let restored = watchman_command(&parent, &["status"]).success();
    assert!(
        restored.stderr.raw().contains("Some(Clock("),
        "{restored}"
    );
    assert_eq!(parent.read_file("restore.bin"), pointer);
    parent.run_jj(["lfs", "checkout", "restore.bin"]).success();
    assert_eq!(std::fs::read(parent.root().join("restore.bin"))?, payload);
    assert_eq!(
        std::fs::read(parent.root().join("edit.bin"))?,
        b"keep the user edit\n"
    );
    assert!(!parent.root().join("delete.bin").exists());
    Ok(())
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
    env.add_env_var(
        "KK_LOG",
        "jj_cli::commands::submodule::managed_snapshot=debug",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    watchman_command(&parent, &["submodule", "add", &url, "child"]).success();
    watchman_command(&parent, &["submodule", "load", "--recursive"]).success();
    watchman_command(&parent, &["status"]).success();
    watchman_command(&parent, &["status"]).success();
    let leaf = env.work_dir("parent/child/nested");
    leaf.write_file("file", "captured below an unchanged outer module\n");
    watchman_command(&parent, &["status"]).success();
    assert_module_file(
        &managed_commit(&env, "parent/child/nested"),
        "file",
        b"captured below an unchanged outer module\n",
    );

    leaf.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    let payload = b"payload";
    let oid = format!("{:x}", sha2::Sha256::digest(payload));
    let pointer = format!("version https://git-lfs.github.com/spec/v1\noid sha256:{oid}\nsize 7\n");
    leaf.write_file("missing.bin", &pointer);
    watchman_command(&parent, &["status"]).success();
    watchman_command(&parent, &["status"]).success();
    assert_eq!(
        std::fs::read_to_string(leaf.root().join("missing.bin")).unwrap(),
        pointer
    );
    // A newly cached object must leave the working pointer untouched until checkout.
    let object = leaf
        .git_dir()
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(&oid);
    std::fs::create_dir_all(object.parent().unwrap()).unwrap();
    std::fs::write(object, payload).unwrap();
    watchman_command(&parent, &["status"]).success();
    assert_eq!(leaf.read_file("missing.bin"), pointer);
    parent
        .run_jj(["lfs", "checkout", "child/nested/missing.bin"])
        .success();
    assert_eq!(leaf.read_file("missing.bin"), payload.as_slice());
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
    env.add_env_var(
        "KK_LOG",
        "jj_cli::commands::submodule::managed_snapshot=debug",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    watchman_command(&parent, &["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    assert!(child.root().join(".gitmodules").is_file());
    assert!(!child.root().join("nested/.kk").exists());
    watchman_command(&parent, &["status"]).success();
    let warm = watchman_command(&parent, &["status"]).success();
    assert!(
        warm.stderr
            .raw()
            .contains("Reusing managed module without opening Git"),
        "{warm}"
    );
    assert!(!child.root().join("nested/.kk").exists());

    watchman_command(&parent, &["submodule", "load", "child/nested"]).success();
    let nested = env.work_dir("parent/child/nested");
    nested.write_file("file", "newly loaded nested work\n");
    watchman_command(&parent, &["status"]).success();
    assert_module_file(
        &managed_commit(&env, "parent/child/nested"),
        "file",
        b"newly loaded nested work\n",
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
        "jj_cli::commands::submodule::managed_snapshot=debug,jj_local_working_copy::fsmonitor=info",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    watchman_command(&parent, &["submodule", "add", &url, "a"]).success();
    watchman_command(&parent, &["submodule", "add", &url, "b"]).success();
    let child = env.work_dir("parent/a");
    watchman_command(&parent, &["new"]).success();
    watchman_command(&parent, &["status"]).success();
    let warm = watchman_command(&parent, &["status"]).success();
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
    let pin = current(&env, "parent/a");
    watchman_command(
        &parent,
        &["describe", "-m", "same tree, new owner commit ID"],
    )
    .success();
    let metadata = watchman_command(&parent, &["status"]).success();
    assert_eq!(current(&env, "parent/a"), pin);
    assert_eq!(
        metadata
            .stderr
            .raw()
            .matches("Reusing managed module without opening Git")
            .count(),
        2,
        "{metadata}"
    );
    watchman_command(&parent, &["new"]).success();
    child.write_file("file", "retained before moving to the old pin\n");
    watchman_command(&parent, &["status"]).success();
    let captured = managed_commit(&env, "parent/a");
    let checkout = watchman_command(&parent, &["edit", "@-"]).success();
    assert_eq!(
        checkout
            .stderr
            .raw()
            .matches("Querying Watchman for changed files")
            .count(),
        1,
        "{checkout}"
    );
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "original\n"
    );
    assert_module_file(
        &captured,
        "file",
        b"retained before moving to the old pin\n",
    );
}

#[test]
fn test_parent_snapshot_resolves_urls_only_for_loaded_included_children() {
    for mode in ["unloaded", "unloaded-existing", "sparse", "loaded"] {
        let (env, url, _) = fixture();
        let parent = env.work_dir("parent");
        parent.run_jj(["submodule", "add", &url, "child"]).success();
        parent.run_jj(["remote", "add", "origin", &url]).success();
        match mode {
            "unloaded" | "unloaded-existing" => {
                parent.run_jj(["submodule", "unload", "child"]).success();
                if mode == "unloaded-existing" {
                    std::fs::create_dir(parent.root().join("child")).unwrap();
                    parent.write_file("child/local", "unrelated local contents\n");
                }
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
            if mode == "unloaded-existing" {
                assert_eq!(
                    std::fs::read(parent.root().join("child/local")).unwrap(),
                    b"unrelated local contents\n"
                );
                assert_managed_loaded(&env, "parent/child", false);
            }
            parent.write_file(".gitmodules", "[submodule \"broken\"]\npath=child\n");
            let invalid = parent.run_jj(["status"]);
            assert!(!invalid.status.success(), "{invalid}");
            assert!(invalid.stderr.raw().contains("has no url"));
        }
    }
}

#[test]
fn test_parent_snapshot_does_not_parse_child_display_templates() -> testutils::TestResult {
    let env = TestEnvironment::default();
    let parent = env.work_dir("parent");
    pollster::block_on(testutils::legacy_submodule::init(parent.root(), false))?;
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
    std::fs::write(&config, &changed_config)?;
    for contents in ["captured during migration\n", "captured after migration\n"] {
        child.write_file("file", contents);
        parent.run_jj(["status"]).success();
        assert!(!child.root().join(".kk").exists());
        assert_eq!(std::fs::read(&config)?, changed_config);
        let commit = managed_commit(&env, "parent/child");
        let path = jj_lib::repo_path::RepoPath::from_internal_string("file")?;
        let value = pollster::block_on(commit.tree().path_value(path))?;
        let Some(jj_lib::backend::TreeValue::File { id, .. }) = value.as_normal() else {
            panic!("expected captured ordinary file");
        };
        assert_eq!(testutils::read_file(commit.store(), path, id), contents.as_bytes());
        let captured = current(&env, "parent/child");
        assert!(parent.run_jj(["diff", "--git"]).success().stdout.raw().contains(&captured));
        child.run_jj(["status"]).success();
        assert_eq!(current(&env, "parent/child"), captured);
    }
    Ok(())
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
        let commit = managed_commit(&env, "parent/child");
        let entries = pollster::block_on(async {
            use futures::StreamExt as _;
            commit.tree().entries().collect::<Vec<_>>().await
        });
        assert_eq!(
            entries
                .iter()
                .map(|(path, _)| path.as_internal_file_string())
                .collect::<Vec<_>>(),
            ["added", "renamed"]
        );
        for ((path, value), expected) in entries
            .iter()
            .zip(["added from the parent\n", "renamed and edited\n"])
        {
            let Some(jj_lib::backend::TreeValue::File { id, .. }) =
                value.as_ref().unwrap().as_normal()
            else {
                panic!("expected captured ordinary file");
            };
            assert_eq!(
                testutils::read_file(commit.store(), path, id),
                expected.as_bytes()
            );
        }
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
    let nested = env.work_dir("parent/child/nested");
    std::fs::write(nested.root().join("file"), "nested file change\n").unwrap();

    parent.run_jj(["status"]).success();
    let leaf = current(&env, "parent/child/nested");
    let direct = current(&env, "parent/child");
    assert_ne!(leaf, original_leaf);
    let child_commit = managed_commit(&env, "parent/child");
    let nested_path = jj_lib::repo_path::RepoPath::from_internal_string("nested").unwrap();
    let nested_value = pollster::block_on(child_commit.tree().path_value(nested_path)).unwrap();
    assert_eq!(
        nested_value.as_normal(),
        Some(&jj_lib::backend::TreeValue::GitSubmodule(
            jj_lib::backend::CommitId::try_from_hex(&leaf).unwrap()
        ))
    );
    assert!(
        parent
            .run_jj(["diff", "--git"])
            .success()
            .stdout
            .raw()
            .contains(&direct)
    );
    let leaf_commit = managed_commit(&env, "parent/child/nested");
    let file = jj_lib::repo_path::RepoPath::from_internal_string("file").unwrap();
    let value = pollster::block_on(leaf_commit.tree().path_value(file)).unwrap();
    let Some(jj_lib::backend::TreeValue::File { id, .. }) = value.as_normal() else {
        panic!("expected captured nested file");
    };
    assert_eq!(
        testutils::read_file(leaf_commit.store(), file, id),
        b"nested file change\n"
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
    let old_owner = current(&env, "parent");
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
    assert_eq!(std::fs::read(child.root().join("file")).unwrap(), b"two\n");
    parent.run_jj(["new", &old_owner]).success();
    assert_eq!(current(&env, "parent/child"), old);
    assert_eq!(std::fs::read(child.root().join("file")).unwrap(), b"one\n");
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
fn test_sparse_load_preserves_unloaded_module_cache() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    let cache = managed_module_cache(&env, "parent/child");
    let checkout = managed_module_checkout(&env, "parent/child");
    parent
        .run_jj(["sparse", "set", "--clear", "--add", ".gitmodules"])
        .success();

    let output = parent.run_jj(["submodule", "load"]).success();
    assert!(output.stderr.raw().contains("sparse-excluded"), "{output}");
    assert!(!parent.root().join("child").exists());
    assert_managed_loaded(&env, "parent/child", false);
    assert_eq!(managed_module_checkout(&env, "parent/child"), checkout);
    assert_eq!(std::fs::read(cache.join("file")).unwrap(), b"original\n");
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
fn test_child_conflicts_are_reported_and_protected() -> testutils::TestResult {
    use jj_lib::backend::{CommitId, TreeId};
    use jj_lib::metadata::MetadataStore;
    use jj_lib::metadata::ROOT;
    use jj_lib::object_id::ObjectId as _;
    use jj_lib::submodule::managed::ManagedModules;

    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    let (_, module) = child.managed_module().unwrap();
    let native = child.git_dir();
    // Construct a real conflicted module commit, without an independent child
    // operation history. Child CLI commands now operate on the owner history.
    let conflict = pollster::block_on(async {
        let repository = parent.root().join(".kk/repo");
        let database = MetadataStore::load(&repository.join("metadata.db"), true)?;
        let owner = std::sync::Arc::new(database.session()?);
        owner.begin()?;
        let registry = ManagedModules::new(repository, ROOT, owner.clone());
        let store = registry.load_store(module, &testutils::user_settings())?;
        let backend = store.backend();
        let mut commit = backend.read_commit(&CommitId::try_from_hex(&id).unwrap()).await?;
        let base = commit.root_tree.as_resolved().unwrap().clone();
        let git = gix::open(&native)?;
        let original = gix::ObjectId::from_hex(id.as_bytes())?;
        let left = testutils::git::add_commit(
            &git, "refs/heads/left", "file", b"left\n", "Left", &[original],
        );
        let right = testutils::git::add_commit(
            &git, "refs/heads/right", "file", b"right\n", "Right", &[original],
        );
        commit.parents = vec![
            CommitId::from_bytes(left.commit_id.as_bytes()),
            CommitId::from_bytes(right.commit_id.as_bytes()),
        ];
        commit.root_tree = jj_lib::merge::Merge::from_vec(vec![
            TreeId::from_bytes(left.tree_id.as_bytes()), base,
            TreeId::from_bytes(right.tree_id.as_bytes()),
        ]);
        commit.description = "Conflicted module".to_owned();
        let (id, _) = backend.write_commit(commit, None).await?;
        owner.commit()?;
        testutils::TestResult::Ok(id)
    })?;
    // Reach the conflict guard rather than the earlier unpublished-work guard.
    let pushed = std::process::Command::new("git")
        .arg("--git-dir").arg(&native)
        .args(["push", &url, &format!("{}:refs/heads/conflicted", conflict.hex())])
        .output()?;
    assert!(pushed.status.success(), "{}", String::from_utf8_lossy(&pushed.stderr));
    parent.run_jj(["submodule", "load", "child", "--revision", "conflicted"]).success();
    assert_eq!(current(&env, "parent/child"), conflict.hex());
    let contents = std::fs::read(child.root().join("file"))?;
    assert!(
        parent
            .run_jj(["submodule", "list"])
            .success()
            .stdout
            .raw()
            .starts_with("conflicted child ")
    );
    let result = parent.run_jj(["submodule", "remove", "child"]);
    assert!(!result.status.success());
    assert!(result.stderr.raw().contains("conflicts"));
    assert_eq!(current(&env, "parent/child"), conflict.hex());
    assert_eq!(std::fs::read(child.root().join("file"))?, contents);
    assert!(!child.root().join(".kk").exists());
    Ok(())
}

#[test]
fn test_parent_checkout_aligns_published_child_and_load_preserves_it() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["new"]).success();
    let child = env.work_dir("parent/child");
    let remote = gix::open(&url).unwrap();
    let published = testutils::git::add_commit(
        &remote,
        "refs/heads/topic",
        "file",
        b"published\n",
        "Published child work",
        &[gix::ObjectId::from_hex(id.as_bytes()).unwrap()],
    )
    .commit_id;
    parent
        .run_jj(["submodule", "load", "child", "--revision", "topic"])
        .success();
    assert_eq!(current(&env, "parent/child"), published.to_string());
    assert_eq!(std::fs::read(child.root().join("file")).unwrap(), b"published\n");
    parent.run_jj(["status"]).success();
    parent.run_jj(["new", "@-"]).success();
    let before = current(&env, "parent/child");
    assert_eq!(before, id);
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "parent/child"), before);
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "original\n"
    );
    let git = gix::open(child.git_dir()).unwrap();
    let commit = git.find_commit(published).unwrap();
    let tree = commit.tree().unwrap();
    let file = tree.find_entry("file").unwrap();
    assert_eq!(file.object().unwrap().into_blob().data, b"published\n");
}

#[test]
fn test_missing_module_can_be_added_again_after_owner_removes_placement() {
    let (env, url, pin) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let repository = stored_repository(&env, "parent/child");
    let (_, identity) = env.work_dir("parent/child").managed_module().unwrap();
    std::fs::remove_dir_all(parent.root().join("child")).unwrap();
    parent.run_jj(["new", "root()"]).success();
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    assert_eq!(stored_repository(&env, "parent/child"), repository);
    let (_, restored) = env.work_dir("parent/child").managed_module().unwrap();
    assert_eq!(restored, identity);
    assert_eq!(current(&env, "parent/child"), pin);
    assert_eq!(std::fs::read(parent.root().join("child/file")).unwrap(), b"original\n");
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
    parent.run_jj(["new", "-m", "Local work"]).success();
    let owner_before = current(&env, "parent");
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.write_file("child/file", "unsnapshotted tracked change\n");
    let checkout = parent.run_jj(["new", "updated"]).success();
    assert!(checkout.stderr.raw().contains(&format!(
        "Left submodule child unloaded because commit {new_child} is missing locally."
    )));
    assert_ne!(current(&env, "parent"), owner_before);
    assert_managed_unloaded(&env, "parent/child");
    assert!(!parent.run_jj(["submodule", "load"]).status.success());
    assert_managed_unloaded(&env, "parent/child");
    std::fs::rename(format!("{url}.offline"), &url).unwrap();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(current(&env, "parent/child"), new_child.to_string());
    assert_child_file_in_owner_history(&env, b"unsnapshotted tracked change\n");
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
        assert_single_owner_head(&env, directory);
        if directory == "parent/child/nested" {
            assert_eq!(current(&env, directory), leaf);
        }
    }
    parent
        .run_jj([
            "--ignore-working-copy",
            "--at-op=@",
            "log",
            "--no-graph",
            "-r",
            "@",
        ])
        .success();
}

#[test]
fn test_load_and_list_snapshot_child_work_once_without_discarding_files() {
    let (env, url, id) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");

    std::fs::write(child.root().join("file"), "unsnapshotted work\n").unwrap();
    std::fs::write(child.root().join("scratch"), "untracked work\n").unwrap();
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["submodule", "list"]).success();
    let captured = current(&env, "parent/child");
    assert_ne!(captured, id);
    parent
        .run_jj(["submodule", "load", "--recursive"])
        .success();
    let before = managed_module_checkout(&env, "parent/child");
    for _ in 0..3 {
        parent.run_jj(["submodule", "list"]).success();
        parent
            .run_jj(["submodule", "load", "--recursive"])
            .success();
        assert_eq!(managed_module_checkout(&env, "parent/child"), before);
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

#[test_case(false; "plain")]
#[test_case(true; "recursive")]
fn test_load_restores_cached_child_at_its_revision_despite_different_parent_pin(recursive: bool) {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["new"]).success();
    let child = env.work_dir("parent/child");
    child.write_file("file", "cached child work\n");
    child.run_jj(["status"]).success();
    let selected = current(&env, "parent/child");
    assert_ne!(selected, original);
    parent.run_jj(["status"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    parent.run_jj(["new", "@-"]).success();
    let before = current(&env, "parent");
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    let mut args = vec!["submodule", "load"];
    if recursive {
        args.push("--recursive");
    }
    parent.run_jj(args).success();
    assert_eq!(current(&env, "parent/child"), selected);
    assert_eq!(
        std::fs::read(child.root().join("file")).unwrap(),
        b"cached child work\n"
    );
    assert_eq!(current(&env, "parent"), before);
    let output = parent.run_jj(["submodule", "list"]).success();
    assert!(
        output.stdout.raw().starts_with("synced child "),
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
    child.write_file("file", "work before operation restore\n");
    child.run_jj(["status"]).success();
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
    assert_eq!(std::fs::read(child.root().join("file")).unwrap(), b"original\n");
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
    assert_child_file_in_owner_history(&env, b"unsnapshotted local work\n");
}

#[test]
fn test_parent_checkout_keeps_unloaded_children_unloaded() {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    let cache = managed_module_cache(&env, "parent/child");
    assert!(cache.join("file").is_file());
    let metadata = managed_module_checkout(&env, "parent/child");
    parent.run_jj(["new"]).success();
    assert!(!parent.root().join("child/.kk").exists());
    assert_eq!(managed_module_checkout(&env, "parent/child"), metadata);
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

#[test_case(false, false; "direct")]
#[test_case(true, false; "nested")]
#[test_case(false, true; "ancestor of loaded module")]
fn test_rebase_unloads_submodule_with_missing_target(nested_case: bool, loaded_descendant: bool) {
    let (env, url, original) = if nested_case || loaded_descendant {
        nested_fixture()
    } else {
        fixture()
    };
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    if nested_case || loaded_descendant {
        parent
            .run_jj(["submodule", "load", "--recursive"])
            .success();
    }
    let path = if nested_case { "child/nested" } else { "child" };
    let module_directory = format!("parent/{path}");
    let module = env.work_dir(&module_directory);
    let cache = managed_module_cache(&env, &module_directory);
    let before = current(&env, "parent");
    let base_child = current(&env, "parent/child");
    parent.run_jj(["new", "-m", "Topic"]).success();
    parent.write_file("topic", "topic work\n");

    let source = gix::open(&url).unwrap();
    let old_pin = if loaded_descendant {
        gix::ObjectId::from_hex(base_child.as_bytes()).unwrap()
    } else {
        gix::ObjectId::from_hex(original.as_bytes()).unwrap()
    };
    let new_pin = testutils::git::add_commit(
        &source,
        "refs/heads/target",
        "file",
        b"target contents\n",
        "Update module",
        &[old_pin],
    )
    .commit_id;
    let owner_target = if nested_case {
        // The owner's direct module is available, without fetching its new nested pin.
        let child_store = gix::open(env.work_dir("parent/child").git_dir()).unwrap();
        let child_head = gix::ObjectId::from_hex(base_child.as_bytes()).unwrap();
        let mut tree = child_store
            .find_commit(child_head)
            .unwrap()
            .tree()
            .unwrap()
            .edit()
            .unwrap();
        tree.upsert("nested", gix::object::tree::EntryKind::Commit, new_pin)
            .unwrap();
        testutils::git::write_commit(
            &child_store,
            "refs/heads/target",
            tree.write().unwrap().detach(),
            "Update nested pin",
            &[child_head],
        )
    } else {
        new_pin
    };

    let root_store = gix::open(parent.git_dir()).unwrap();
    let base = gix::ObjectId::from_hex(before.as_bytes()).unwrap();
    let mut tree = root_store
        .find_commit(base)
        .unwrap()
        .tree()
        .unwrap()
        .edit()
        .unwrap();
    tree.upsert("child", gix::object::tree::EntryKind::Commit, owner_target)
        .unwrap();
    testutils::git::write_commit(
        &root_store,
        "refs/heads/destination",
        tree.write().unwrap().detach(),
        "Update child pin",
        &[base],
    );
    parent.seed_git_fixture_refs();
    parent.import_git_refs();

    module.write_file("scratch", "local file\n");
    let descendant = env.work_dir("parent/child/nested");
    if loaded_descendant {
        descendant.write_file("scratch", "local descendant file\n");
    }
    let rebase = [
        "--config=snapshot.auto-track='none()'",
        "rebase",
        "-r",
        "@",
        "-o",
        "destination",
    ];

    let result = parent.run_jj(rebase).success();
    let pin = new_pin.to_string();
    let stderr = result.stderr.raw();
    assert!(
        stderr.contains(&format!(
            "Left submodule {path} unloaded because commit {pin} is missing locally."
        )),
        "{result}"
    );
    assert!(
        stderr.contains(&format!("kk submodule load --revision {pin} -- {path}")),
        "{result}"
    );
    assert!(
        stderr.contains("Rebased 1 commits to destination."),
        "{result}"
    );
    assert_managed_loaded(&env, &module_directory, false);
    assert!(!cache.exists());
    assert!(!module.root().join("file").exists());
    assert_eq!(
        std::fs::read_to_string(module.root().join("scratch")).unwrap(),
        "local file\n"
    );
    assert!(
        parent
            .run_jj(["submodule", "list", "--recursive"])
            .success()
            .stdout
            .raw()
            .lines()
            .any(|line| line.starts_with(&format!("unloaded {path} ")) && line.contains(&pin))
    );
    if nested_case {
        assert_checkout_state(&env, "parent", "child", &owner_target.to_string());
    }
    if loaded_descendant {
        assert_managed_loaded(&env, "parent/child/nested", false);
        assert!(!descendant.root().join("file").exists());
        assert_eq!(
            std::fs::read_to_string(descendant.root().join("scratch")).unwrap(),
            "local descendant file\n"
        );
    }
    let tip = current(&env, "parent");
    parent
        .run_jj(["submodule", "load", "--revision", &pin, "--", path])
        .success();
    assert_eq!(current(&env, &module_directory), pin);
    assert_eq!(current(&env, "parent"), tip);
    if loaded_descendant {
        parent
            .run_jj(["submodule", "load", "--recursive", "child"])
            .success();
        assert_eq!(current(&env, "parent/child/nested"), original);
        assert_eq!(
            std::fs::read_to_string(descendant.root().join("scratch")).unwrap(),
            "local descendant file\n"
        );
    }
    assert_eq!(
        std::fs::read_to_string(module.root().join("scratch")).unwrap(),
        "local file\n"
    );
    assert_eq!(
        std::fs::read_to_string(module.root().join("file")).unwrap(),
        "target contents\n"
    );
}

#[test_case(false, false; "before move")]
#[test_case(true, false; "after move")]
#[test_case(false, true; "before clearing tracked files")]
#[test_case(true, true; "after clearing tracked files")]
fn test_checkout_recovers_staged_module_unload(applied: bool, in_place: bool) -> testutils::TestResult {
    use jj_lib::repo::Repo as _;
    use jj_lib::submodule::managed_update::ManagedModuleUpdate;
    use jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy;

    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    let (_, id) = child.managed_module().unwrap();
    let cache = managed_module_cache(&env, "parent/child");
    std::fs::create_dir_all(cache.parent().unwrap())?;
    child.write_file("scratch", "local contents\n");

    pollster::block_on(async {
        let root = parent.root();
        let settings = testutils::user_settings();
        let repository = root.join(".kk/repo");
        let factories = jj_lib::default_backend_factories::default_backend_factories();
        let loader =
            factories.load_repo(&settings, &repository)?;
        let repo = loader.load_at_head(None).await?;
        let owner = loader.owner_metadata().unwrap();
        let workspace = std::fs::read(root.join(".kk/working_copy/owner"))?
            .try_into()
            .unwrap();
        let commit = repo
            .store()
            .get_commit_async(
                repo.view()
                    .get_wc_commit_id(jj_lib::ref_name::WorkspaceName::DEFAULT)
                    .unwrap(),
            )
            .await?;
        owner.begin()?;
        let mut update = ManagedModuleUpdate::lock(root, repository, workspace, owner.clone())?;
        if in_place {
            let targets = [(id, repo.store().root_commit_id().clone())];
            update
                .prepare_owner(&targets, &settings, &loader, &commit, repo.op_id())
                .await?;
            if applied {
                update.apply(&settings).await?;
            }
        } else {
            ManagedModuleWorkingCopy::set_loaded(&owner.scope(id, workspace), false)?;
            update.stage_moves(&[("child".into(), cache.strip_prefix(root)?.to_owned())])?;
            update
                .prepare_owner(&[], &settings, &loader, &commit, repo.op_id())
                .await?;
            if applied {
                update.move_directories()?;
            }
        }
        owner.abort();
        testutils::TestResult::Ok(())
    })?;

    parent.run_jj(["status"]).success();
    if in_place {
        assert_managed_loaded(&env, "parent/child", false);
        assert!(!cache.exists());
        assert_eq!(child.root().join("file").exists(), !applied);
        assert_eq!(
            std::fs::read_to_string(child.root().join("scratch"))?,
            "local contents\n"
        );
    } else {
        assert_managed_unloaded(&env, "parent/child");
        assert_eq!(
            std::fs::read_to_string(cache.join("scratch"))?,
            "local contents\n"
        );
        assert_eq!(std::fs::read_to_string(cache.join("file"))?, "original\n");
    }
    parent.run_jj(["submodule", "load", "child"]).success();
    assert_eq!(current(&env, "parent/child"), original);
    assert_eq!(
        std::fs::read_to_string(child.root().join("scratch"))?,
        "local contents\n"
    );
    Ok(())
}

#[test]
fn test_parent_checkout_keeps_untracked_child_file_at_conflicting_path() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.write_file("scratch", "saved in target\n");
    parent
        .run_jj(["bookmark", "create", "with-scratch"])
        .success();
    parent.run_jj(["new"]).success();
    std::fs::remove_file(child.root().join("scratch")).unwrap();
    parent.run_jj(["status"]).success();
    let before = current(&env, "parent");
    child.write_file("scratch", "untracked work\n");

    let output = parent
        .run_jj([
            "--config=snapshot.auto-track='none()'",
            "edit",
            "with-scratch",
        ])
        .success();
    assert_ne!(current(&env, "parent"), before);
    assert!(
        output
            .stderr
            .raw()
            .contains("Skipped 1 conflicting working-copy updates in submodule")
    );
    assert_eq!(
        std::fs::read_to_string(child.root().join("scratch")).unwrap(),
        "untracked work\n"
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
    let cache = managed_module_cache(&env, "parent/child");
    std::fs::write(parent.root().join("child/file"), "local files survive\n").unwrap();
    parent.run_jj(["new", "root()"]).success();
    assert!(!parent.root().join("child/.kk").exists());
    assert_eq!(
        std::fs::read_to_string(cache.join("file")).unwrap(),
        "local files survive\n"
    );
    parent.run_jj(["new", "with-child"]).success();
    assert!(!parent.root().join("child/.kk").exists());
    parent.run_jj(["submodule", "load"]).success();
    assert_managed_loaded(&env, "parent/child", true);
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
    let cache = managed_module_cache(&env, "parent/child");
    let repository = {
        let (registry, module) = env.work_dir("parent/child").managed_module().unwrap();
        registry.git_store_path(module).unwrap()
    };
    std::fs::remove_dir_all(parent.root().join("child")).unwrap();
    std::fs::remove_dir_all(repository).unwrap();
    let offline = format!("{url}.offline");
    std::fs::rename(&url, &offline).unwrap();
    let failed = parent.run_jj(["submodule", "load"]);
    assert!(!failed.status.success(), "{failed}");
    assert!(!parent.root().join("child/.kk").exists());
    if parent.root().join("child").exists() {
        assert_eq!(
            std::fs::read_dir(parent.root().join("child"))
                .unwrap()
                .count(),
            0
        );
    }
    assert!(!cache.exists());
    std::fs::rename(&offline, &url).unwrap();
    parent.run_jj(["submodule", "load"]).success();
    assert_managed_loaded(&env, "parent/child", true);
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
    assert_managed_loaded(&env, "parent/child", true);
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
fn test_adopting_embedded_repository_preserves_aliases_config_and_history() -> testutils::TestResult
{
    use jj_lib::metadata::{MetadataStore, ROOT};
    use jj_lib::submodule::managed_adoption::{alias::ModuleAlias, archived_export};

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
    let source = child.root().join(".kk/repo");
    let original = MetadataStore::load(&source.join("metadata.db"), false)?
        .snapshot()?
        .export()?;
    let primary = std::fs::read(child.root().join(".kk/working_copy/owner"))?;
    let config_id = std::fs::read(source.join("config-id"))?;
    let config_path = env
        .home_dir()
        .join(".config/jj/repos")
        .join(std::str::from_utf8(&config_id)?)
        .join("config.toml");
    let config = std::fs::read(&config_path)?;
    std::fs::write(child.root().join("dirty"), b"unrecorded child edits")?;
    let alias = env.work_dir("parent/alias");
    std::fs::write(alias.root().join("dirty"), b"unrecorded alias edits")?;
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    assert!(!child.root().join(".kk").exists());
    assert_eq!(current(&env, "parent/child"), id);
    assert!(!alias.root().join(".kk/repo").exists());
    let locator = ModuleAlias::read(alias.root())?.unwrap();
    assert_eq!(
        locator.owner_root(alias.root())?,
        std::fs::canonicalize(parent.root())?
    );
    assert_eq!(
        std::fs::read(child.root().join("dirty"))?,
        b"unrecorded child edits"
    );
    assert_eq!(
        std::fs::read(alias.root().join("dirty"))?,
        b"unrecorded alias edits"
    );
    let repository = parent.root().join(".kk/repo");
    let database = MetadataStore::load(&repository.join("metadata.db"), false)?;
    let exported = database.snapshot()?.export()?;
    let manifest = exported
        .objects
        .iter()
        .find(|object| object.module == ROOT && object.kind == "adopted-owner-manifest-v1")
        .unwrap();
    let token: jj_lib::metadata::Identity = manifest.key.as_slice().try_into()?;
    // Exact archived export includes all operations, unpublished commits and
    // stable source workspace identities, not just the currently visible pin.
    assert_eq!(
        archived_export(&database.session()?, token)?.unwrap(),
        original
    );
    let archive = repository
        .join("submodules/adopted-metadata")
        .join(jj_lib::hex_util::encode_hex(&token))
        .join(jj_lib::hex_util::encode_hex(&primary));
    assert_eq!(std::fs::read(archive.join("repo/config-id"))?, config_id);
    assert_eq!(std::fs::read(&config_path)?, config);
    let (registry, module) = child.managed_module().unwrap();
    let history =
        jj_lib::migration::owner_history::inspect_managed(&registry.repository_scope(module))?;
    let store = registry.load_store(module, &testutils::user_settings())?;
    for commit in history.commit_roots {
        pollster::block_on(store.get_commit_async(&commit))?;
    }
    alias.run_jj(["root"]).success();
    let removal = parent.run_jj(["submodule", "remove", "child"]);
    assert!(!removal.status.success());
    assert_eq!(
        std::fs::read(child.root().join("dirty"))?,
        b"unrecorded child edits"
    );
    Ok(())
}

#[test]
fn test_adopting_repository_recovers_source_only_preparation() -> testutils::TestResult {
    use jj_lib::metadata::MetadataStore;
    use jj_lib::submodule::managed_adoption::SourceHandoff;

    let (env, url, _) = fixture();
    env.run_jj_in(".", ["init", "parent/child"]).success();
    let parent = env.work_dir("parent");
    let child = env.work_dir("parent/child");
    let pin = current(&env, "parent/child");
    let source = child.root().join(".kk/repo");
    let destination = parent.root().join(".kk/repo");
    std::fs::write(child.root().join("dirty"), b"before interrupted adoption")?;
    // Emulate process death after source gating, before any destination journal.
    drop(SourceHandoff::prepare(&source, &destination, [71; 16])?);
    assert!(
        MetadataStore::load(&source.join("metadata.db"), false)?
            .pending_preparation()?
            .is_some()
    );
    assert!(
        MetadataStore::load(&destination.join("metadata.db"), false)?
            .pending_preparation()?
            .is_none()
    );
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    assert_eq!(current(&env, "parent/child"), pin);
    assert_eq!(
        std::fs::read(child.root().join("dirty"))?,
        b"before interrupted adoption"
    );
    assert!(!child.root().join(".kk").exists());
    Ok(())
}

#[test]
fn test_adopting_legacy_repository_migrates_nested_metadata() -> testutils::TestResult {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    let child = env.work_dir("parent/adopted");
    pollster::block_on(testutils::legacy_submodule::init(child.root(), false))?;
    assert!(!child.root().join(".kk/repo/metadata.db").exists());
    let dirty = std::fs::read(child.root().join("child/dirty"))?;
    parent
        .run_jj(["submodule", "add", &url, "adopted"])
        .success();
    assert!(!child.root().join(".kk").exists());
    assert!(!child.root().join("child/.kk").exists());
    assert!(!child.root().join("child/nested/.kk").exists());
    assert_eq!(std::fs::read(child.root().join("child/dirty"))?, dirty);
    assert!(env.work_dir("parent/adopted").managed_module().is_some());
    assert!(
        env.work_dir("parent/adopted/child")
            .managed_module()
            .is_some()
    );
    assert!(
        env.work_dir("parent/adopted/child/nested")
            .managed_module()
            .is_some()
    );
    Ok(())
}

#[test]
fn test_adopted_external_alias_uses_owner_workspace() -> testutils::TestResult {
    use jj_lib::managed_workspace_store::ManagedWorkspaceStore;
    use jj_lib::metadata::{MetadataStore, ROOT};
    use jj_lib::ref_name::WorkspaceName;
    use jj_lib::submodule::managed_adoption::alias::ModuleAlias;
    use jj_lib::submodule::managed_adoption::registration::AdoptedWorkspace;

    let (env, _, _) = fixture();
    let parent = env.work_dir("parent");
    let repository = parent.root().join(".kk/repo");
    let alias = env.work_dir("external-alias");
    std::fs::create_dir(alias.root())?;
    let database = MetadataStore::load(&repository.join("metadata.db"), true)?;
    let owner = database.session()?;
    let scope = owner.scope(ROOT, ROOT);
    let names = ManagedWorkspaceStore::new(repository.clone(), scope.clone());
    let workspace = names.workspace_id(WorkspaceName::DEFAULT)?.unwrap();
    owner.begin()?;
    let registration = AdoptedWorkspace {
        module: [7; 16],
        source_workspace: [8; 16],
        workspace: [9; 16],
        name: "external".into(),
        path: Some(jj_lib::file_util::path_to_bytes(alias.root())?.to_vec()),
        handoff: [10; 16],
    };
    let mut key = registration.module.to_vec();
    key.extend(registration.source_workspace);
    scope.set_record(
        "adopted-workspaces-v1", &key, Some(serde_json::to_vec(&registration)?),
    )?;
    owner.commit()?;
    ModuleAlias::prepare(&repository, workspace, &registration)?.install(alias.root(), None)?;
    let output = alias.run_jj(["root"]).success();
    assert_eq!(output.stdout.raw().trim(), parent.root().to_str().unwrap());
    assert!(!alias.root().join(".kk/repo").exists());
    assert!(!alias.root().join(".kk/working_copy").exists());
    Ok(())
}

#[test]
fn test_legacy_submodule_storage_is_rejected_without_modification() -> testutils::TestResult {
    let env = TestEnvironment::default();
    let parent = env.work_dir("parent");
    std::fs::create_dir_all(parent.root())?;
    pollster::block_on(jj_lib::workspace::Workspace::init_internal_git(
        &testutils::user_settings(),
        parent.root(),
        jj_lib::ref_name::WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
    ))?;
    let directory = env
        .work_dir("parent")
        .root()
        .join(".kk/repo/submodules/old-owner/old-module/repo");
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("sentinel"), "legacy local data").unwrap();
    let result = env.work_dir("parent").run_jj(["submodule", "load"]);
    assert!(!result.status.success(), "{result}");
    assert!(
        result
            .stderr
            .raw()
            .contains("Unsupported submodule storage layout")
    );
    assert!(!parent.root().join(".kk/repo/metadata.db").exists());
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
    Ok(())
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
    assert_managed_loaded(&env, "parent/child", true);
    assert_eq!(
        std::fs::read(parent.root().join("child/file")).unwrap(),
        b"original\n"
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
    assert_managed_loaded(&env, "parent/child", true);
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
    let pointer = sibling.read_file("child/payload.bin");
    assert!(jj_lib::lfs::Pointer::parse(pointer.as_slice()).is_some());
    sibling.run_jj(["status"]).success();
    assert_eq!(sibling.read_file("child/payload.bin"), pointer);
    assert_eq!(child.read_file("payload.bin"), "shared payload\r\nexact bytes\n");
    env.work_dir("sibling/child")
        .run_jj(["lfs", "checkout"])
        .success();
    assert_eq!(sibling.read_file("child/payload.bin"), "shared payload\r\nexact bytes\n");
    {
        let (parent_registry, parent_module) = child.managed_module().unwrap();
        let (sibling_registry, sibling_module) =
            env.work_dir("sibling/child").managed_module().unwrap();
        assert_eq!(parent_module, sibling_module);
        assert_ne!(
            parent_registry.scope(parent_module).workspace_id(),
            sibling_registry.scope(sibling_module).workspace_id(),
        );
    }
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
    assert_single_owner_head(&env, "parent/child");
    assert_single_owner_head(&env, "sibling/child");
}

#[test]
fn test_lfs_checkout_validates_all_modules_before_materializing() -> testutils::TestResult {
    use sha2::Digest as _;

    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    for index in 0..9 {
        parent
            .run_jj(["submodule", "add", &url, &format!("child{index}")])
            .success();
    }

    parent.run_jj(["submodule", "unload", "child8"]).success();
    let mut files = vec!["asset.bin".to_owned()];
    files.extend((0..8).rev().map(|i| format!("child{i}/asset.bin")));
    let contents = b"restore cached LFS contents";
    let pointer = jj_lib::lfs::Pointer::new(
        gix::ObjectId::from_bytes_or_panic(&sha2::Sha256::digest(contents)),
        contents.len() as u64,
    )
    .encode();
    for path in &files {
        parent.write_file(
            path.replace("asset.bin", ".gitattributes"),
            "*.bin filter=lfs -text\n",
        );
        parent.write_file(path, contents);
    }

    parent.run_jj(["status"]).success();
    let pins = || {
        (0..8)
            .map(|i| current(&env, &format!("parent/child{i}")))
            .collect::<Vec<_>>()
    };
    let head = current(&env, "parent");
    let before = pins();
    for path in &files {
        parent.write_file(path, &pointer);
    }

    let mut args = vec!["lfs", "checkout"];
    args.extend(files.iter().map(String::as_str));
    args.push("child3/asset.bin");
    let rejected = parent.run_jj_with(|cmd| cmd.args(&args).arg("child8/asset.bin"));
    assert!(!rejected.status.success(), "{rejected}");
    assert!(
        rejected.stderr.raw().contains("is not loaded"),
        "{rejected}"
    );
    for path in &files {
        assert_eq!(parent.read_file(path), pointer);
    }

    parent.run_jj(args).success();
    for path in &files {
        assert_eq!(parent.read_file(path), contents.as_slice());
    }

    assert_eq!(current(&env, "parent"), head);
    assert_eq!(pins(), before);
    Ok(())
}

#[test]
fn test_lfs_checkout_selects_a_nested_submodule_path() -> testutils::TestResult {
    use sha2::Digest as _;

    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "load", "--recursive"]).success();
    let leaf = env.work_dir("parent/child/nested");
    let payload = b"shared cache payload";
    leaf.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    leaf.write_file("first.bin", payload);
    leaf.write_file("second.bin", payload);
    parent.run_jj(["status"]).success();
    let pin = managed_commit(&env, "parent/child/nested");
    let hash = sha2::Sha256::digest(payload);
    let pointer = jj_lib::lfs::Pointer::new(
        gix::ObjectId::from_bytes_or_panic(&hash),
        payload.len() as u64,
    )
    .encode();
    assert_module_file(&pin, "first.bin", &pointer);
    leaf.write_file("first.bin", &pointer);
    leaf.write_file("second.bin", &pointer);

    parent
        .run_jj(["lfs", "checkout", "child/nested/first.bin"])
        .success();
    assert_eq!(leaf.read_file("first.bin"), payload.as_slice());
    assert_eq!(leaf.read_file("second.bin"), pointer);
    assert_eq!(managed_commit(&env, "parent/child/nested").id(), pin.id());
    leaf.write_file("first.bin", &pointer);
    parent
        .run_jj([
            "lfs",
            "checkout",
            "child/nested/second.bin",
            "child/nested/first.bin",
            "child/nested/second.bin",
        ])
        .success();
    assert_eq!(leaf.read_file("first.bin"), payload.as_slice());
    assert_eq!(leaf.read_file("second.bin"), payload.as_slice());
    assert_eq!(managed_commit(&env, "parent/child/nested").id(), pin.id());
    Ok(())
}

#[test_case::test_case(false; "missing")]
#[test_case::test_case(true; "corrupt")]
fn test_submodule_pin_preserves_lfs_checkout_until_cache_is_unavailable(
    corrupt: bool,
) -> testutils::TestResult {
    use sha2::Digest as _;

    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let child = env.work_dir("parent/child");
    child.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    let first_payload = b"first cached payload";
    let second_payload = b"second cached payload";
    child.write_file("asset.bin", first_payload);
    parent.run_jj(["describe", "-m", "first"]).success();
    let first = current(&env, "parent");

    parent.run_jj(["new", "-m", "same object"]).success();
    child.write_file("other", b"another file");
    let asset = child.root().join("asset.bin");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        std::fs::set_permissions(&asset, std::fs::Permissions::from_mode(0o755))?;
    }
    parent.run_jj(["status"]).success();
    let same = current(&env, "parent");

    parent.run_jj(["new", "-m", "second object"]).success();
    child.write_file("asset.bin", second_payload);
    parent.run_jj(["status"]).success();
    let second = current(&env, "parent");

    parent.run_jj(["edit", &first]).success();
    assert_eq!(child.read_file("asset.bin"), first_payload.as_slice());
    let before = std::fs::metadata(&asset)?;
    parent.run_jj(["edit", &same]).success();
    let after = std::fs::metadata(&asset)?;
    assert_eq!(after.modified()?, before.modified()?);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;

        assert_eq!(after.ino(), before.ino());
        assert_eq!(before.mode() & 0o111, 0);
        assert_ne!(after.mode() & 0o111, 0);
    }
    parent.run_jj(["edit", &second]).success();
    assert_eq!(child.read_file("asset.bin"), second_payload.as_slice());

    let hash = format!("{:x}", sha2::Sha256::digest(first_payload));
    let object = child
        .git_dir()
        .join("lfs/objects")
        .join(&hash[..2])
        .join(&hash[2..4])
        .join(&hash);
    let cached = std::fs::read(&object)?;
    let reason = if corrupt {
        std::fs::write(&object, vec![0; cached.len()])?;
        "SHA-256 verification"
    } else {
        std::fs::remove_file(&object)?;
        "object missing"
    };
    let switched = parent.run_jj(["edit", &first]).success();
    assert!(switched.stderr.raw().contains("Kept LFS pointer"), "{switched}");
    assert!(switched.stderr.raw().contains("asset.bin"), "{switched}");
    assert!(switched.stderr.raw().contains(reason), "{switched}");
    let pointer = child.read_file("asset.bin");
    assert!(jj_lib::lfs::Pointer::parse(pointer.as_slice()).is_some());

    std::fs::write(object, cached)?;
    parent.run_jj(["edit", &second]).success();
    assert!(jj_lib::lfs::Pointer::parse(child.read_file("asset.bin").as_slice()).is_some());
    parent
        .run_jj(["lfs", "checkout", "child/asset.bin"])
        .success();
    assert_eq!(child.read_file("asset.bin"), second_payload.as_slice());

    parent.run_jj(["new", "-m", "remove LFS path"]).success();
    std::fs::remove_file(child.root().join("asset.bin"))?;
    parent.run_jj(["status"]).success();
    parent.run_jj(["edit", &second]).success();
    assert!(jj_lib::lfs::Pointer::parse(child.read_file("asset.bin").as_slice()).is_some());
    Ok(())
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
    assert_single_owner_head(&env, "one/child");
    assert_single_owner_head(&env, "two/child");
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
    assert!(!failed.status.success(), "{failed}");
    assert!(failed.stderr.raw().contains(&missing), "{failed}");
    assert!(!sibling.root().join("child/.kk").exists());
    assert!(!sibling.root().join("child/file").exists());
    assert!(env.work_dir("sibling/child").managed_module().is_none());
    let database = jj_lib::metadata::MetadataStore::load(
        &parent.root().join(".kk/repo/metadata.db"), false,
    ).unwrap();
    assert!(database.pending_preparation().unwrap().is_none());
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
    assert_single_owner_head(&env, "sibling/child");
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
    let directory = jj_lib::file_util::FileIdentity::from_symlink_path(parent.root().join("child"))
        .unwrap().persistent_id().unwrap();
    let revision = parent_with_declaration(&env, "moved", &url, &pin);
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["new", &revision]).success();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(
        jj_lib::file_util::FileIdentity::from_symlink_path(parent.root().join("moved"))
            .unwrap().persistent_id().unwrap(),
        directory
    );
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
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    parent.run_jj(["new", &original_parent]).success();
    parent.run_jj(["submodule", "load"]).success();
    assert_eq!(stored_repository(&env, "parent/child"), original_repo);
    assert_eq!(
        std::fs::read_to_string(parent.root().join("child/scratch")).unwrap(),
        "original local files\n"
    );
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
    let sibling = env.work_dir("sibling");
    let child = env.work_dir("sibling/child");
    let (_, identity) = child.managed_module().unwrap();
    let owner_identity = std::fs::read(sibling.root().join(".kk/working_copy/owner")).unwrap();
    child.write_file("file", "unsnapshotted repair data\n");
    std::fs::write(sibling.root().join(".kk/repo"), "missing-repository").unwrap();
    env.work_dir("parent/child")
        .run_jj(["workspace", "repair", sibling.root().to_str().unwrap()])
        .success();
    assert_eq!(std::fs::read(sibling.root().join(".kk/working_copy/owner")).unwrap(), owner_identity);
    let (_, repaired) = child.managed_module().unwrap();
    assert_eq!(repaired, identity);
    assert_eq!(current(&env, "sibling/child"), pin);
    sibling.run_jj(["submodule", "load"]).success();
    assert_eq!(stored_repository(&env, "sibling/child"), repository);
    assert_ne!(current(&env, "sibling/child"), pin);
    assert_eq!(current(&env, "parent/child"), pin);
    assert_eq!(std::fs::read(parent.root().join("child/file")).unwrap(), b"original\n");
    let commit = managed_commit(&env, "sibling/child");
    let path = jj_lib::repo_path::RepoPath::from_internal_string("file").unwrap();
    let value = pollster::block_on(commit.tree().path_value(path)).unwrap();
    let Some(jj_lib::backend::TreeValue::File { id, .. }) = value.as_normal() else {
        panic!("expected repaired workspace's captured file");
    };
    assert_eq!(
        testutils::read_file(commit.store(), path, id),
        b"unsnapshotted repair data\n"
    );
    assert_eq!(
        std::fs::read_to_string(child.root().join("file")).unwrap(),
        "unsnapshotted repair data\n"
    );
}

#[test]
fn test_owner_unloads_nested_paths_without_independent_metadata() {
    for mode in ["root", "child", "overlap", "cached-ancestor"] {
        let (env, url, _) = nested_fixture();
        let parent = env.work_dir("parent");
        parent.run_jj(["submodule", "add", &url, "child"]).success();
        parent.run_jj(["submodule", "load", "--recursive"]).success();
        parent.write_file("child/nested/file", "retained nested work\n");
        parent.run_jj(["status"]).success();
        let root_pin = current(&env, "parent");
        let outer_pin = current(&env, "parent/child");
        let nested_pin = current(&env, "parent/child/nested");
        let cache = managed_module_cache(&env, "parent/child");
        let nested_cache = managed_module_cache(&env, "parent/child/nested");
        std::fs::rename(&url, format!("{url}.offline")).unwrap();
        let invalid = parent.run_jj([
            "submodule", "unload", "child/nested", "child/missing",
        ]);
        assert!(!invalid.status.success(), "{invalid}");
        assert!(parent.root().join("child/nested/file").is_file());
        assert_managed_loaded(&env, "parent/child/nested", true);
        match mode {
            "child" => {
                env.work_dir("parent/child")
                    .run_jj(["submodule", "unload", "nested"])
                    .success();
            }
            "overlap" => {
                parent
                    .run_jj(["submodule", "unload", "child", "child/nested"])
                    .success();
            }
            "cached-ancestor" => {
                parent.run_jj(["submodule", "unload", "child"]).success();
                parent.run_jj(["submodule", "unload", "child/nested"]).success();
            }
            _ => {
                parent.run_jj(["submodule", "unload", "child/nested"]).success();
            }
        }
        let cached_file = if matches!(mode, "overlap" | "cached-ancestor") {
            assert!(!parent.root().join("child").exists());
            assert!(!nested_cache.exists());
            cache.join("nested/file")
        } else {
            assert!(parent.root().join("child/file").is_file());
            assert!(!parent.root().join("child/nested").exists());
            assert_managed_loaded(&env, "parent/child/nested", false);
            nested_cache.join("file")
        };
        assert_eq!(std::fs::read(cached_file).unwrap(), b"retained nested work\n");
        assert_eq!(current(&env, "parent"), root_pin);
        parent.run_jj(["submodule", "load", "--recursive"]).success();
        assert_eq!(current(&env, "parent/child"), outer_pin);
        assert_eq!(current(&env, "parent/child/nested"), nested_pin);
        assert_eq!(
            std::fs::read(parent.root().join("child/nested/file")).unwrap(),
            b"retained nested work\n"
        );
        assert_managed_loaded(&env, "parent/child", true);
        assert_managed_loaded(&env, "parent/child/nested", true);
    }
}

#[test]
fn test_owner_loads_only_requested_nested_branch() {
    for mode in ["root", "child", "recursive", "cached-ancestor", "missing-ancestor"] {
        let (env, url, leaf) = nested_fixture();
        let source = gix::open(&url).unwrap();
        let original = source.head_id().unwrap().detach();
        let declared = testutils::git::add_commit(
            &source,
            "refs/heads/main",
            ".gitmodules",
            format!(
                "[submodule \"nested\"]\npath=nested\nurl={url}\n\
                 [submodule \"skipped\"]\npath=skipped\nurl={url}.missing\n"
            )
            .as_bytes(),
            "Declare an unrelated unavailable nested module",
            &[original],
        )
        .commit_id;
        let mut tree = source
            .find_commit(declared)
            .unwrap()
            .tree()
            .unwrap()
            .edit()
            .unwrap();
        tree.upsert(
            "skipped",
            gix::object::tree::EntryKind::Commit,
            gix::ObjectId::from_hex(leaf.as_bytes()).unwrap(),
        )
        .unwrap();
        let tree_id = tree.write().unwrap().detach();
        testutils::git::write_commit(
            &source,
            "refs/heads/main",
            tree_id,
            "Add skipped pin",
            &[declared],
        );
        let parent = env.work_dir("parent");
        parent.run_jj(["submodule", "add", &url, "child"]).success();
        parent.run_jj(["submodule", "load", "child/nested"]).success();
        assert_eq!(current(&env, "parent/child/nested"), leaf);
        parent.write_file("child/nested/file", "saved selected branch\n");
        parent.run_jj(["status"]).success();
        let pin = current(&env, "parent/child/nested");
        let root_pin = current(&env, "parent");
        std::fs::rename(&url, format!("{url}.offline")).unwrap();
        parent.run_jj(["submodule", "unload", "child/nested"]).success();
        let checkout = managed_module_checkout(&env, "parent/child/nested");
        let failed = parent.run_jj(["submodule", "load", "child/nested", "child/missing"]);
        assert!(!failed.status.success(), "{failed}");
        assert!(!parent.root().join("child/nested/file").exists());
        assert_eq!(managed_module_checkout(&env, "parent/child/nested"), checkout);
        if mode == "cached-ancestor" {
            parent.run_jj(["submodule", "unload", "child"]).success();
        } else if mode == "missing-ancestor" {
            std::fs::remove_dir_all(parent.root().join("child")).unwrap();
        }
        if mode == "child" {
            env.work_dir("parent/child")
                .run_jj(["submodule", "load", "nested"])
                .success();
        } else if mode == "recursive" {
            parent.run_jj(["submodule", "load", "child/nested", "--recursive"]).success();
        } else {
            parent.run_jj(["submodule", "load", "child/nested"]).success();
        }
        assert_eq!(current(&env, "parent"), root_pin);
        assert_eq!(current(&env, "parent/child/nested"), pin);
        assert_eq!(
            std::fs::read(parent.root().join("child/nested/file")).unwrap(),
            b"saved selected branch\n"
        );
        assert!(!parent.root().join("child/skipped/file").exists());
        let (registry, id) = env.work_dir("parent/child").managed_module().unwrap();
        assert!(
            registry.find(id, "skipped", &format!("{url}.missing")).unwrap().is_none()
        );
    }
}

#[test]
fn test_sparse_nested_load_validates_paths_before_loading_other_modules() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "load", "--recursive"]).success();
    parent.run_jj(["submodule", "add", &url, "second"]).success();
    parent.run_jj(["submodule", "unload", "child", "second"]).success();
    parent
        .run_jj(["sparse", "set", "--clear", "--add", ".gitmodules", "--add", "second"])
        .success();
    let child_state = managed_module_checkout(&env, "parent/child");
    let second_state = managed_module_checkout(&env, "parent/second");
    std::fs::rename(&url, format!("{url}.offline")).unwrap();
    let valid = parent.run_jj(["submodule", "load", "child/nested"]).success();
    assert!(valid.stderr.raw().contains("sparse-excluded"), "{valid}");
    let invalid = parent.run_jj(["submodule", "load", "second", "child/missing"]);
    assert!(!invalid.status.success(), "{invalid}");
    assert!(invalid.stderr.raw().contains("No submodule at"), "{invalid}");
    assert!(!parent.root().join("child/file").exists());
    assert!(!parent.root().join("second/file").exists());
    assert_eq!(managed_module_checkout(&env, "parent/child"), child_state);
    assert_eq!(managed_module_checkout(&env, "parent/second"), second_state);
}

#[test]
fn test_nested_unload_rejects_foreign_metadata_in_sparse_ancestor() {
    for metadata in [".git", ".jj", ".kk"] {
        let (env, url, _) = nested_fixture();
        let parent = env.work_dir("parent");
        parent.run_jj(["submodule", "add", &url, "child"]).success();
        parent.run_jj(["submodule", "load", "--recursive"]).success();
        let checkout = managed_module_checkout(&env, "parent/child/nested");
        let cache = managed_module_cache(&env, "parent/child/nested");
        parent
            .run_jj(["sparse", "set", "--clear", "--add", ".gitmodules"])
            .success();
        assert!(parent.root().join("child/nested/file").is_file());
        let foreign = parent.root().join("child").join(metadata);
        std::fs::create_dir(&foreign).unwrap();
        std::fs::write(foreign.join("sentinel"), "foreign metadata\n").unwrap();
        let failed = parent.run_jj(["submodule", "unload", "child/nested"]);
        assert!(!failed.status.success(), "{failed}");
        assert_eq!(
            std::fs::read(parent.root().join("child/nested/file")).unwrap(),
            b"original\n"
        );
        assert_eq!(
            std::fs::read(foreign.join("sentinel")).unwrap(),
            b"foreign metadata\n"
        );
        assert!(!cache.exists());
        std::fs::remove_file(foreign.join("sentinel")).unwrap();
        std::fs::remove_dir(foreign).unwrap();
        assert_eq!(managed_module_checkout(&env, "parent/child/nested"), checkout);
    }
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
    let cache = managed_module_cache(&env, "parent/child/nested");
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
    assert_single_owner_head(&env, "sibling/child");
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
    assert_child_file_in_owner_history(&env, b"unsnapshotted revision work\n");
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

#[test_case(false, false, false; "root loaded")]
#[test_case(true, false, false; "child cwd loaded")]
#[test_case(false, true, false; "root cached ancestor")]
#[test_case(false, false, true; "missing leaf")]
#[test_case(false, true, true; "cached ancestor missing leaf")]
fn test_owner_load_revision_targets_nested_module(child_cwd: bool, cached: bool, missing: bool) {
    let (env, url, leaf) = nested_fixture();
    let source = gix::open(&url).unwrap();
    let next = testutils::git::add_commit(
        &source, "refs/heads/nested-next", "file", b"nested next\n", "next",
        &[gix::ObjectId::from_hex(leaf.as_bytes()).unwrap()],
    ).commit_id;
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "load", "--recursive"]).success();
    let original = current(&env, "parent");
    if missing {
        std::fs::remove_dir_all(parent.root().join("child/nested")).unwrap();
    }
    if cached {
        parent.run_jj(["submodule", "unload", "child"]).success();
    }
    let caller = env.work_dir(if child_cwd { "parent/child" } else { "parent" });
    let path = if child_cwd { "nested" } else { "child/nested" };
    caller.run_jj(["submodule", "load", path, "--revision", "nested-next"]).success();
    assert_eq!(current(&env, "parent/child/nested"), next.to_string());
    assert_eq!(std::fs::read(parent.root().join("child/nested/file")).unwrap(), b"nested next\n");
    assert_eq!(std::fs::read(parent.root().join("child/file")).unwrap(), b"original\n");
    assert_ne!(current(&env, "parent"), original);
    assert!(!parent.root().join("child/.kk").exists());
    assert!(!parent.root().join("child/nested/.kk").exists());
    parent.run_jj(["undo"]).success();
    assert_eq!(current(&env, "parent/child/nested"), leaf);
    assert_eq!(std::fs::read(parent.root().join("child/nested/file")).unwrap(), b"original\n");
}

#[test]
fn test_owner_nested_revision_replaces_unavailable_old_pin() {
    let (env, url, leaf) = nested_fixture();
    let source = gix::open(&url).unwrap();
    let ancestor = source.head_id().unwrap().detach();
    let mut tree = source.find_commit(ancestor).unwrap().tree().unwrap().edit().unwrap();
    tree.upsert(
        "nested",
        gix::object::tree::EntryKind::Commit,
        gix::ObjectId::from_hex(b"1111111111111111111111111111111111111111").unwrap(),
    ).unwrap();
    let tree_id = tree.write().unwrap().detach();
    testutils::git::write_commit(&source, "refs/heads/main", tree_id, "Unavailable nested pin", &[ancestor]);
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let original = current(&env, "parent");
    assert!(!parent.root().join("child/nested/file").exists());
    parent.run_jj(["submodule", "load", "child/nested", "--revision", &leaf]).success();
    assert_eq!(current(&env, "parent/child/nested"), leaf);
    assert_eq!(std::fs::read(parent.root().join("child/nested/file")).unwrap(), b"original\n");
    assert_ne!(current(&env, "parent"), original);
    assert!(!parent.root().join("child/nested/.kk").exists());
}

#[test_case(false, false, false; "loaded")]
#[test_case(true, false, false; "cached descendant")]
#[test_case(false, true, false; "cached ancestor")]
#[test_case(true, true, false; "cached ancestor and descendant")]
#[test_case(false, false, true; "missing ancestor")]
#[test_case(false, true, true; "missing cached ancestor")]
fn test_owner_remove_nested_module(cached: bool, cached_parent: bool, missing: bool) {
    let (env, url, leaf) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "load", "--recursive"]).success();
    let nested_repository = stored_repository(&env, "parent/child/nested");
    if cached {
        parent.run_jj(["submodule", "unload", "child/nested"]).success();
    }
    let ancestor_cache = managed_module_cache(&env, "parent/child");
    if cached_parent {
        parent.run_jj(["submodule", "unload", "child"]).success();
    }
    if missing {
        std::fs::remove_dir_all(if cached_parent { ancestor_cache.clone() } else { parent.root().join("child") }).unwrap();
    }
    let child = env.work_dir("parent/child");
    if missing {
        parent.run_jj(["submodule", "remove", "child/nested"]).success();
        parent.run_jj(["submodule", "load", "child"]).success();
    } else if cached_parent {
        parent.run_jj(["submodule", "remove", "child/nested"]).success();
        assert_managed_loaded(&env, "parent/child", false);
        assert!(!ancestor_cache.join("nested").exists());
    } else {
        child.run_jj(["submodule", "remove", "nested"]).success();
    }
    assert!(!parent.root().join("child/nested").exists());
    let ancestor = if cached_parent && !missing { ancestor_cache } else { child.root().to_owned() };
    let declarations = std::fs::read_to_string(ancestor.join(".gitmodules")).unwrap();
    assert!(!declarations.contains("nested"));
    assert!(nested_repository.exists(), "owner undo history still needs native objects");
    parent.run_jj(["undo"]).success();
    parent.run_jj(["submodule", "load", "child/nested"]).success();
    assert_eq!(current(&env, "parent/child/nested"), leaf);
    assert_eq!(std::fs::read(parent.root().join("child/nested/file")).unwrap(), b"original\n");
}

#[test]
fn test_owner_remove_deep_cached_module_undo() {
    let (env, url, leaf) = nested_fixture();
    let source = gix::open(&url).unwrap();
    let middle = source.head_id().unwrap().detach();
    let mut tree = source.find_commit(middle).unwrap().tree().unwrap().edit().unwrap();
    tree.upsert("nested", gix::object::tree::EntryKind::Commit, middle).unwrap();
    let tree = tree.write().unwrap().detach();
    testutils::git::write_commit(&source, "refs/heads/main", tree, "Third level", &[middle]);
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "load", "--recursive"]).success();
    parent.run_jj(["submodule", "unload", "child/nested"]).success();
    let cache = managed_module_cache(&env, "parent/child/nested");
    parent.run_jj(["submodule", "remove", "child/nested/nested"]).success();
    assert_managed_loaded(&env, "parent/child/nested", false);
    assert!(!cache.join("nested").exists());
    parent.run_jj(["undo"]).success();
    parent.run_jj(["submodule", "load", "child/nested/nested"]).success();
    assert_eq!(current(&env, "parent/child/nested/nested"), leaf);
    assert_eq!(std::fs::read(parent.root().join("child/nested/nested/file")).unwrap(), b"original\n");
}

#[test_case(false; "missing directory")]
#[test_case(true; "missing cache")]
fn test_owner_nested_remove_missing_ancestor_immediate_undo(cached: bool) {
    let (env, url, leaf) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "load", "--recursive"]).success();
    let directory = if cached {
        parent.run_jj(["submodule", "unload", "child"]).success();
        managed_module_cache(&env, "parent/child")
    } else {
        parent.root().join("child")
    };
    std::fs::remove_dir_all(directory).unwrap();
    parent.run_jj(["submodule", "remove", "child/nested"]).success();
    parent.run_jj(["undo"]).success();
    parent.run_jj(["submodule", "load", "child/nested"]).success();
    assert_eq!(current(&env, "parent/child/nested"), leaf);
    assert_eq!(std::fs::read(parent.root().join("child/nested/file")).unwrap(), b"original\n");
}

#[test]
fn test_owner_nested_remove_protects_dirty_ancestor_cache() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "load", "--recursive"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    let cache = managed_module_cache(&env, "parent/child");
    let path = cache.join(".gitmodules");
    let dirty = format!("{}\n# user cached edit\n", std::fs::read_to_string(&path).unwrap());
    std::fs::write(&path, &dirty).unwrap();
    let original = current(&env, "parent");
    let failed = parent.run_jj(["submodule", "remove", "child/nested"]);
    assert!(!failed.status.success(), "{failed}");
    assert_eq!(current(&env, "parent"), original);
    assert_eq!(std::fs::read_to_string(path).unwrap(), dirty);
    assert_eq!(std::fs::read(cache.join("nested/file")).unwrap(), b"original\n");
}

#[test]
fn test_owner_undo_protects_dirty_cached_checkout() {
    let (env, url, original) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let source = gix::open(&url).unwrap();
    testutils::git::add_commit(&source, "refs/heads/main", "file", b"updated\n", "Update",
        &[gix::ObjectId::from_hex(original.as_bytes()).unwrap()]);
    parent.run_jj(["submodule", "load", "child", "--revision", "main"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    let cache = managed_module_cache(&env, "parent/child");
    std::fs::write(cache.join("file"), b"dirty cached bytes\n").unwrap();
    let before = current(&env, "parent");
    let failed = parent.run_jj(["undo"]);
    assert!(!failed.status.success(), "{failed}");
    assert_eq!(current(&env, "parent"), before);
    assert_eq!(std::fs::read(cache.join("file")).unwrap(), b"dirty cached bytes\n");
    assert_managed_loaded(&env, "parent/child", false);
}

#[test]
fn test_owner_remove_nested_and_root_together() {
    let (env, url, leaf) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "add", &url, "other"]).success();
    parent.run_jj(["submodule", "load", "child", "--recursive"]).success();
    let original = current(&env, "parent");
    let failed = parent.run_jj(["submodule", "remove", "child/nested", "zz-absent"]);
    assert!(!failed.status.success());
    assert_eq!(current(&env, "parent"), original);
    assert_eq!(std::fs::read(parent.root().join("child/nested/file")).unwrap(), b"original\n");
    parent.run_jj(["submodule", "remove", "child/nested", "other"]).success();
    assert!(!parent.root().join("child/nested").exists());
    assert!(!parent.root().join("other").exists());
    assert!(!std::fs::read_to_string(parent.root().join(".gitmodules")).unwrap().contains("other"));
    parent.run_jj(["undo"]).success();
    parent.run_jj(["submodule", "load", "child/nested", "other"]).success();
    assert_eq!(current(&env, "parent/child/nested"), leaf);
    assert_eq!(std::fs::read(parent.root().join("other/file")).unwrap(), b"original\n");
}

#[test]
fn test_owner_nested_remove_preserves_dirty_cached_files() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "add", &url, "aaa"]).success();
    parent.run_jj(["submodule", "load", "child", "--recursive"]).success();
    let cache = managed_module_cache(&env, "parent/child/nested");
    parent.run_jj(["submodule", "unload", "child/nested"]).success();
    std::fs::write(cache.join("file"), b"dirty cached bytes\n").unwrap();
    let original = current(&env, "parent");
    let declarations = std::fs::read(parent.root().join("child/.gitmodules")).unwrap();
    let failed = parent.run_jj(["submodule", "remove", "aaa", "child/nested"]);
    assert!(!failed.status.success());
    assert_eq!(current(&env, "parent"), original);
    assert_eq!(std::fs::read(parent.root().join("child/.gitmodules")).unwrap(), declarations);
    assert_eq!(std::fs::read(cache.join("file")).unwrap(), b"dirty cached bytes\n");
    assert_eq!(std::fs::read(parent.root().join("aaa/file")).unwrap(), b"original\n");
}

#[test]
fn test_owner_remove_multiple_children_from_one_native_tree() {
    let (env, url, leaf) = nested_fixture();
    let source = gix::open(&url).unwrap();
    let previous = source.head_id().unwrap().detach();
    let declared = testutils::git::add_commit(&source, "refs/heads/main", ".gitmodules",
        format!("[custom]\nkeep = value\n[submodule \"nested\"]\npath = nested\nurl = {url}\n[submodule \"second\"]\npath = second\nurl = {url}\n").as_bytes(),
        "Second child", &[previous]).commit_id;
    let mut tree = source.find_commit(declared).unwrap().tree().unwrap().edit().unwrap();
    tree.upsert("second", gix::object::tree::EntryKind::Commit, gix::ObjectId::from_hex(leaf.as_bytes()).unwrap()).unwrap();
    let tree = tree.write().unwrap().detach();
    testutils::git::write_commit(&source, "refs/heads/main", tree, "Two children", &[declared]);
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "load", "--recursive"]).success();
    parent.run_jj(["submodule", "remove", "child/nested", "child/second"]).success();
    for path in ["child/nested", "child/second"] {
        assert!(!parent.root().join(path).exists());
    }
    let declarations = std::fs::read_to_string(parent.root().join("child/.gitmodules")).unwrap();
    assert!(declarations.contains("keep = value"));
    assert!(!declarations.contains("submodule"));
    parent.run_jj(["undo"]).success();
    parent.run_jj(["submodule", "load", "child/nested", "child/second"]).success();
    for path in ["parent/child/nested", "parent/child/second"] {
        assert_eq!(current(&env, path), leaf);
        assert_eq!(std::fs::read(env.work_dir(path).root().join("file")).unwrap(), b"original\n");
    }
}

#[test]
fn test_owner_nested_remove_refuses_sparse_excluded_ancestor() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "load", "--recursive"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    let cache = managed_module_cache(&env, "parent/child");
    let declarations = std::fs::read(cache.join(".gitmodules")).unwrap();
    parent.run_jj(["sparse", "set", "--clear", "--add", ".gitmodules"]).success();
    let before = current(&env, "parent");
    let failed = parent.run_jj(["submodule", "remove", "child/nested"]);
    assert!(failed.stderr.raw().contains("sparse-excluded"), "{failed}");
    assert_eq!(current(&env, "parent"), before);
    assert_eq!(std::fs::read(cache.join(".gitmodules")).unwrap(), declarations);
    assert_eq!(std::fs::read(cache.join("nested/file")).unwrap(), b"original\n");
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
    let cache = managed_module_cache(&env, "parent/child");
    // Simulate loss of both the stored checkout and objects, but keep the binding.
    std::fs::remove_dir_all(cache).unwrap();
    std::fs::remove_dir_all(repository).unwrap();
    parent
        .run_jj(["submodule", "load", "child", "--revision", &original])
        .success();
    assert_checkout_state(&env, "parent", "child", &original);
}

#[test]
fn test_load_revision_nested_failure_preserves_checkout_for_retry() {
    let (env, url, leaf) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    let root_before = current(&env, "parent");
    let child_before = current(&env, "parent/child");
    let checkout_before = managed_module_checkout(&env, "parent/child");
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
    assert!(!failed.status.success(), "{failed}");
    assert_eq!(current(&env, "parent"), root_before);
    assert_checkout_state(&env, "parent", "child", &child_before);
    assert_eq!(managed_module_checkout(&env, "parent/child"), checkout_before);
    assert_eq!(
        std::fs::read(parent.root().join("child/file")).unwrap(),
        b"original\n"
    );
    assert!(
        gix::open(env.work_dir("parent/child").git_dir())
            .unwrap()
            .find_commit(gix::ObjectId::from_hex(target.as_bytes()).unwrap())
            .is_ok()
    );
    let destination = format!("{url}.missing");
    let output = std::process::Command::new("git")
        .args(["clone", "--bare", &url, &destination])
        .output()
        .unwrap();
    assert!(output.status.success());
    parent
        .run_jj([
            "submodule", "load", "child", "--revision", "main", "--recursive",
        ])
        .success();
    assert_checkout_state(&env, "parent", "child", &target);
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
        "jj_cli::commands::submodule::managed_snapshot=debug,jj_local_working_copy::fsmonitor=info",
    );
    let parent = env.work_dir("parent");
    parent.write_file(".watchmanconfig", "{}\n");
    for index in 0..9 {
        watchman_command(
            &parent,
            &["submodule", "add", &url, &format!("child{index}")],
        )
        .success();
    }
    watchman_command(&parent, &["status"]).success();
    let warm = watchman_command(&parent, &["status"]).success();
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
            .matches("Reusing managed module without opening Git")
            .count(),
        9,
        "{warm}"
    );

    // A later module failure must abort every earlier staged proof/state update.
    let database =
        jj_lib::metadata::MetadataStore::load(&parent.root().join(".kk/repo/metadata.db"), false)
            .unwrap();
    let generation = database.snapshot().unwrap().generation();
    let last = env.work_dir("parent/child8");
    let obstruction = last.root().join(".jj");
    std::fs::create_dir(&obstruction).unwrap();
    let failed = watchman_command(&parent, &["status"]);
    assert!(!failed.status.success(), "{failed}");
    assert_eq!(database.snapshot().unwrap().generation(), generation);
    std::fs::remove_dir(obstruction).unwrap();

    for index in 0..9 {
        let child = env.work_dir(format!("parent/child{index}"));
        child.write_file("added", format!("after failed pass {index}\n"));
        std::fs::remove_file(child.root().join("file")).unwrap();
    }
    parent.write_file("parent-file", "parent changed too\n");
    let captured = watchman_command(&parent, &["status"]).success();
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
        let commit = managed_commit(&env, &format!("parent/child{index}"));
        assert_module_file(
            &commit,
            "added",
            format!("after failed pass {index}\n").as_bytes(),
        );
        let entries = pollster::block_on(async {
            use futures::StreamExt as _;
            commit.tree().entries().collect::<Vec<_>>().await
        });
        assert_eq!(
            entries
                .iter()
                .map(|(path, _)| path.as_internal_file_string())
                .collect::<Vec<_>>(),
            ["added"]
        );
    }
    let warm = watchman_command(&parent, &["status"]).success();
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
            .matches("Reusing managed module without opening Git")
            .count(),
        9,
        "{warm}"
    );
}

fn unmanaged_fixture() -> TestEnvironment {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent
        .run_jj(["workspace", "add", "-r", "@", "../sibling"])
        .success();
    let sibling = env.work_dir("sibling");
    sibling.write_file("child/.local", "private\n");
    env
}

#[test]
fn test_unmanaged_directory_is_not_a_parent_file() {
    let env = unmanaged_fixture();
    let sibling = env.work_dir("sibling");
    let before = current(&env, "sibling");
    sibling.run_jj(["status"]).success();
    let files = sibling.run_jj(["file", "list", "child"]).success();
    assert_eq!(files.stdout.raw(), "child\n");
    for action in ["load", "remove"] {
        let result = sibling.run_jj(["submodule", action, "child"]);
        assert_eq!(result.status.code(), Some(1), "{result}");
    }
    assert_eq!(current(&env, "sibling"), before);
    assert_eq!(
        std::fs::read(sibling.root().join("child/.local")).unwrap(),
        b"private\n"
    );
    assert_managed_loaded(&env, "parent/child", true);
}

#[test]
fn test_unmanaged_module_warnings_and_mixed_unload() {
    let env = unmanaged_fixture();
    let sibling = env.work_dir("sibling");
    let path = sibling.root().join("child/.local");
    let before = current(&env, "sibling");
    let listed = sibling.run_jj(["submodule", "list"]).success();
    assert!(listed.stdout.raw().starts_with("uninitialized child "));
    assert_eq!(listed.stdout.raw().split_whitespace().count(), 6);
    assert!(
        listed.stderr.raw().contains("child is uninitialized"),
        "{listed}"
    );
    let repeated = sibling
        .run_jj(["--quiet", "submodule", "unload", "child", "child"])
        .success();
    assert_eq!(
        repeated
            .stderr
            .raw()
            .matches("child is uninitialized")
            .count(),
        1
    );
    assert_eq!(before, current(&env, "sibling"));
    let url = env.env_root().join("child.git").display().to_string();
    sibling
        .run_jj(["submodule", "add", &url, "other"])
        .success();
    let result = sibling.run_jj(["submodule", "unload", "--all"]).success();
    assert!(
        result.stderr.raw().contains("child is uninitialized"),
        "{result}"
    );
    assert_managed_unloaded(&env, "sibling/other");
    assert_eq!(std::fs::read(&path).unwrap(), b"private\n");
    std::fs::remove_file(path).unwrap();
    let empty = sibling.run_jj(["submodule", "unload", "--all"]).success();
    assert!(!empty.stderr.raw().contains("not empty"));
}

#[test]
fn test_unmanaged_files_beside_cache_survive_repeated_unload() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.write_file("child/private", "cached");
    parent.run_jj(["submodule", "unload", "child"]).success();
    parent.write_file("child/new", "different");
    for action in ["list", "unload"] {
        let result = parent.run_jj(["submodule", action, "child"]).success();
        assert!(
            result.stderr.raw().contains("child is already unloaded"),
            "{result}"
        );
    }
    assert_eq!(
        std::fs::read(parent.root().join("child/new")).unwrap(),
        b"different"
    );
    std::fs::remove_file(parent.root().join("child/new")).unwrap();
    parent.run_jj(["submodule", "load", "child"]).success();
    assert_eq!(
        std::fs::read(parent.root().join("child/private")).unwrap(),
        b"cached"
    );
}

#[test_case(&["new", "root()"]; "new")]
#[test_case(&["restore", "--from", "root()"]; "restore")]
#[test_case(&["rebase", "-r", "@", "-d", "root()"]; "rebase")]
fn test_unmanaged_gitlink_loss_is_atomic(args: &[&str]) {
    let env = unmanaged_fixture();
    let sibling = env.work_dir("sibling");
    let before = current(&env, "sibling");
    let result = sibling.run_jj(args.iter().copied());
    assert_eq!(result.status.code(), Some(1), "{result}");
    assert!(result.stderr.raw().contains("unmanaged files"), "{result}");
    assert_eq!(current(&env, "sibling"), before);
    assert_eq!(
        sibling
            .run_jj(["file", "list", "child"])
            .success()
            .stdout
            .raw(),
        "child\n"
    );
    assert_eq!(
        std::fs::read(sibling.root().join("child/.local")).unwrap(),
        b"private\n"
    );
    std::fs::remove_file(sibling.root().join("child/.local")).unwrap();
    sibling.run_jj(args.iter().copied()).success();
}

#[test]
fn test_op_restore_replacing_an_unmanaged_gitlink_with_a_directory() {
    let env = unmanaged_fixture();
    let sibling = env.work_dir("sibling");
    let gitlink = current(&env, "parent");
    let private = sibling.root().join("child/.local");
    std::fs::remove_file(&private).unwrap();
    sibling.run_jj(["new", "root()"]).success();
    sibling.write_file("child/tracked", "ordinary\n");
    sibling.run_jj(["status"]).success();
    let target = sibling
        .run_jj(["op", "log", "--no-graph", "-n", "1", "-T", "id"])
        .success()
        .stdout
        .raw()
        .to_owned();
    sibling.run_jj(["new", &gitlink]).success();
    sibling.write_file("child/.local", "private\n");
    let before = current(&env, "sibling");
    let tracked = sibling.root().join("child/tracked");
    assert!(!tracked.exists());
    let result = sibling.run_jj(["op", "restore", &target]);
    assert_eq!(result.status.code(), Some(1), "{result}");
    assert!(result.stderr.raw().contains("unmanaged files"), "{result}");
    assert_eq!(current(&env, "sibling"), before);
    assert_eq!(std::fs::read(&private).unwrap(), b"private\n");
    assert!(!tracked.exists());

    std::fs::remove_file(private).unwrap();
    sibling.run_jj(["op", "restore", &target]).success();
    assert_eq!(std::fs::read(tracked).unwrap(), b"ordinary\n");
}

#[test]
fn test_unmanaged_lfs_path_and_clean() {
    let env = unmanaged_fixture();
    let sibling = env.work_dir("sibling");
    sibling.write_file(".gitignore", "*.bin\n");
    sibling.write_file("child/local.bin", "private");
    let result = sibling.run_jj(["lfs", "checkout", "child/local.bin"]);
    assert_eq!(result.status.code(), Some(1), "{result}");
    assert!(result.stderr.raw().contains("not loaded"), "{result}");
    sibling.run_jj(["clean"]).success();
    assert_eq!(
        std::fs::read(sibling.root().join("child/local.bin")).unwrap(),
        b"private"
    );
}

#[test_case("child"; "file")]
#[test_case("child/tracked"; "directory")]
fn test_unmanaged_edit_replacement(target: &str) {
    let env = unmanaged_fixture();
    let sibling = env.work_dir("sibling");
    let before = current(&env, "sibling");
    let parent = env.work_dir("parent");
    parent.run_jj(["new", "root()"]).success();
    parent.write_file(target, "replacement");
    parent.run_jj(["status"]).success();
    let replacement = current(&env, "parent");
    parent.run_jj(["new"]).success();
    let result = sibling.run_jj(["edit", &replacement]);
    assert_eq!(result.status.code(), Some(1), "{result}");
    assert!(result.stderr.raw().contains("unmanaged files"), "{result}");
    assert_eq!(current(&env, "sibling"), before);
    assert_eq!(
        std::fs::read(sibling.root().join("child/.local")).unwrap(),
        b"private\n"
    );
}

#[test]
fn test_unmanaged_nested_path_and_cached_ancestor() {
    let (env, url, _) = nested_fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.write_file("child/nested/.local", "private");
    for args in [["list", "--recursive"], ["unload", "child/nested"]] {
        let result = parent.run_jj(["submodule", args[0], args[1]]).success();
        assert!(
            result
                .stderr
                .raw()
                .contains("child/nested is uninitialized"),
            "{result}"
        );
    }
    let before = current(&env, "parent");
    let refused = parent.run_jj(["submodule", "load", "child/nested", "--revision", "main"]);
    assert_eq!(refused.status.code(), Some(1), "{refused}");
    assert!(refused.stderr.raw().contains("not empty"), "{refused}");
    assert_eq!(current(&env, "parent"), before);
    parent.run_jj(["submodule", "unload", "child"]).success();
    let result = parent
        .run_jj(["submodule", "list", "--recursive"])
        .success();
    assert!(!result.stderr.raw().contains("not empty"));
    parent.run_jj(["submodule", "load", "child"]).success();
    assert_eq!(
        std::fs::read(parent.root().join("child/nested/.local")).unwrap(),
        b"private"
    );
}

#[test]
fn test_unmanaged_sparse_round_trip() {
    let env = unmanaged_fixture();
    let sibling = env.work_dir("sibling");
    let before = current(&env, "sibling");
    sibling
        .run_jj(["sparse", "set", "--clear", "--add", ".gitmodules"])
        .success();
    let skipped = sibling.run_jj(["submodule", "load"]).success();
    assert!(
        skipped.stderr.raw().contains("sparse-excluded"),
        "{skipped}"
    );
    sibling.run_jj(["sparse", "reset"]).success();
    sibling.run_jj(["status"]).success();
    assert_eq!(current(&env, "sibling"), before);
    assert_eq!(
        std::fs::read(sibling.root().join("child/.local")).unwrap(),
        b"private\n"
    );
}

#[test]
fn test_unmanaged_cached_directory_blocks_gitlink_loss() {
    let (env, url, _) = fixture();
    let parent = env.work_dir("parent");
    parent.run_jj(["submodule", "add", &url, "child"]).success();
    parent.run_jj(["submodule", "unload", "child"]).success();
    let before = current(&env, "parent");
    let cache = managed_module_cache(&env, "parent/child");
    parent.write_file("child/extra", "private");
    let rejected = parent.run_jj(["new", "root()"]);
    assert!(
        rejected.stderr.raw().contains("unmanaged files"),
        "{rejected}"
    );
    assert_eq!(current(&env, "parent"), before);
    assert_eq!(std::fs::read(cache.join("file")).unwrap(), b"original\n");
    assert_eq!(
        std::fs::read(parent.root().join("child/extra")).unwrap(),
        b"private"
    );
}
