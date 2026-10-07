// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use itertools::Itertools as _;
use jj_lib::object_id::ObjectId as _;
use jj_lib::workspace_store::WorkspaceStore as _;
use test_case::test_case;
use testutils::git;

use crate::common::TestEnvironment;
use crate::common::TestWorkDir;

struct Fixture {
    remote: gix::Repository,
    discarded: gix::ObjectId,
    blob: gix::ObjectId,
    boundary: gix::ObjectId,
    tip: gix::ObjectId,
}

fn setup(env: &TestEnvironment) -> Fixture {
    setup_format(env, false)
}

fn setup_format(env: &TestEnvironment, owned: bool) -> Fixture {
    env.add_config("[revset-aliases]\n'immutable_heads()' = 'remote_bookmarks()'\n");
    let remote = git::init_bare(env.env_root().join("remote"));
    let mut seed = 0x12345678_u32;
    let payload: Vec<u8> = (0..262_144)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect();
    let old = git::add_commit(&remote, "refs/heads/master", "file", &payload, "old", &[]);
    let blob = remote.write_blob(&payload).unwrap().detach();
    let next = git::add_commit(
        &remote,
        "refs/heads/master",
        "file",
        b"retained payload",
        "next",
        &[old.commit_id],
    );
    let boundary = git::write_commit(
        &remote,
        "refs/heads/master",
        next.tree_id,
        "boundary",
        &[next.commit_id],
    );
    let tip = git::write_commit(
        &remote,
        "refs/heads/master",
        next.tree_id,
        "tip",
        &[boundary],
    );
    if owned {
        let root = env.env_root().join("repo");
        fs::create_dir(&root).unwrap();
        pollster::block_on(jj_lib::workspace::Workspace::init_owned_internal_git(
            &testutils::user_settings(),
            &root,
            jj_lib::ref_name::WorkspaceName::DEFAULT,
            gix::hash::Kind::Sha1,
            &jj_lib::default_backend_factories::default_backend_factories(),
        ))
        .unwrap();
        let work = env.work_dir("repo");
        work.run_jj(["remote", "add", "origin", remote.path().to_str().unwrap()])
            .success();
        work.run_jj(["fetch"]).success();
        work.run_jj(["bookmark", "track", "master@origin"])
            .success();
        work.run_jj(["new", "master@origin"]).success();
    } else {
        env.run_jj_in(".", ["clone", "remote", "repo"]).success();
    }
    Fixture {
        remote,
        discarded: old.commit_id,
        blob,
        boundary,
        tip,
    }
}

fn current(work: &TestWorkDir) -> String {
    if let Some((registry, module)) = work.managed_module() {
        return jj_lib::submodule::managed_working_copy::ManagedModuleWorkingCopy::loaded_commit(
            &registry.scope(module),
        )
        .unwrap()
        .expect("module must be loaded")
        .hex();
    }
    work.run_jj([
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
    .to_owned()
}

fn history_state(repository: &Path) -> jj_lib::shallow::ShallowState {
    use jj_lib::metadata::{MetadataStore, ROOT};
    let metadata = MetadataStore::load(&repository.join("metadata.db"), false).unwrap();
    let snapshot = metadata.snapshot().unwrap();
    let bytes = snapshot.record(ROOT, ROOT, "history", b"state").unwrap();
    match bytes {
        Some(bytes) => serde_json::from_slice(&bytes).unwrap(),
        None => {
            assert!(
                snapshot
                    .record(ROOT, ROOT, "history", b"required")
                    .unwrap()
                    .is_none(),
                "required history state is missing"
            );
            jj_lib::shallow::ShallowState::default()
        }
    }
}

#[test_case(false; "normal")]
#[test_case(true; "interrupted")]
fn test_owned_shallow_preserves_authority_and_recovers(interrupted: bool) {
    let env = TestEnvironment::default();
    let fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    let repository = work.root().join(".kk/repo");
    let marker = fs::read(repository.join("store/type")).unwrap();
    {
        let writable =
            jj_lib::metadata::MetadataStore::load(&repository.join("metadata.db"), true).unwrap();
        let owner = writable.session().unwrap();
        owner.begin().unwrap();
        owner
            .scope(jj_lib::metadata::ROOT, jj_lib::metadata::ROOT)
            .set_record(
                "legacy-history-roots-v1",
                fixture.discarded.as_bytes(),
                Some(Vec::new()),
            )
            .unwrap();
        owner.commit().unwrap();
    }
    let metadata =
        jj_lib::metadata::MetadataStore::load(&repository.join("metadata.db"), false).unwrap();
    let generation = metadata.snapshot().unwrap().generation();
    let before = current(&work);
    work.write_file("file", "unsnapshotted edit");
    work.run_jj(["shallow", "-n"]).success();
    assert_eq!(metadata.snapshot().unwrap().generation(), generation);
    assert!(
        git::open(work.git_dir())
            .find_object(fixture.discarded)
            .is_ok()
    );
    assert_eq!(current(&work), before);
    if interrupted {
        let failed = work.run_jj([
            "--config=git.executable-path='missing-git-binary'",
            "shallow",
        ]);
        assert!(!failed.status.success(), "{failed}");
        assert_eq!(fs::read(repository.join("store/type")).unwrap(), marker);
        assert!(metadata.pending_preparation().unwrap().is_some());
        fs::remove_file(repository.join("shallow-journal")).unwrap();
        let interrupted_generation = metadata.snapshot().unwrap().generation();
        let blocked = work.run_jj(["status"]);
        assert!(!blocked.status.success(), "{blocked}");
        assert!(
            blocked.stderr.raw().contains("run `kk shallow` to resume"),
            "{blocked}"
        );
        let preview = work.run_jj(["shallow", "-n"]);
        assert!(!preview.status.success(), "{preview}");
        assert!(
            preview
                .stderr
                .raw()
                .contains("Cannot preview interrupted shallow maintenance"),
            "{preview}"
        );
        assert_eq!(
            metadata.snapshot().unwrap().generation(),
            interrupted_generation
        );
        assert!(!repository.join("shallow-journal").exists());
    }
    work.run_jj(["shallow"]).success();
    assert!(metadata.pending_preparation().unwrap().is_none());
    assert_eq!(fs::read(repository.join("store/type")).unwrap(), marker);
    assert!(!repository.join("shallow-state").exists());
    assert_eq!(current(&work), before);
    assert_eq!(
        fs::read(work.root().join("file")).unwrap(),
        b"unsnapshotted edit"
    );
    assert!(
        git::open(work.git_dir())
            .find_object(fixture.discarded)
            .is_err()
    );
    assert!(git::open(work.git_dir()).find_commit(fixture.tip).is_ok());
    assert!(
        metadata
            .snapshot()
            .unwrap()
            .record(
                jj_lib::metadata::ROOT,
                jj_lib::metadata::ROOT,
                "legacy-history-roots-v1",
                fixture.discarded.as_bytes()
            )
            .unwrap()
            .is_none()
    );
    work.run_jj(["--ignore-working-copy", "util", "gc"])
        .success();
    work.run_jj(["shallow"]).success();
    work.run_jj(["status"]).success();
}

#[test_case(false, false; "normal")]
#[test_case(true, false; "interrupted")]
#[test_case(false, true; "publication failure")]
fn test_owned_unshallow_restores_authority(interrupted: bool, publication_failure: bool) {
    let env = TestEnvironment::default();
    let fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    let repository = work.root().join(".kk/repo");
    let marker = fs::read(repository.join("store/type")).unwrap();
    work.run_jj(["shallow"]).success();
    if interrupted {
        work.run_jj(["remote", "add", "zz-later", "../later"])
            .success();
    }
    let before = current(&work);
    work.write_file("file", "unsnapshotted edit");
    let args = [
        "--ignore-working-copy",
        "fetch",
        "--unshallow",
        "--all-remotes",
    ];
    if interrupted {
        let failed = work.run_jj(args);
        assert!(!failed.status.success(), "{failed}");
        assert!(repository.join("unshallow-journal").is_file());
        assert!(!work.run_jj(["status"]).status.success());
        let later = git::init_bare(env.env_root().join("later"));
        git::add_commit(&later, "refs/heads/other", "other", b"other", "other", &[]);
    }
    if publication_failure {
        let database = repository.join("metadata.db");
        rusqlite::Connection::open(&database)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_history_publication BEFORE INSERT ON metadata_records
             WHEN NEW.kind = 'history'
             BEGIN SELECT RAISE(ABORT,'injected history publication failure'); END;",
            )
            .unwrap();
        let failed = work.run_jj(args);
        assert!(!failed.status.success(), "{failed}");
        assert!(
            failed
                .stderr
                .raw()
                .contains("injected history publication failure"),
            "{failed}"
        );
        assert!(
            repository.join("unshallow-journal").is_file(),
            "publication failure lost recovery journal"
        );
        rusqlite::Connection::open(&database)
            .unwrap()
            .execute_batch("DROP TRIGGER fail_history_publication")
            .unwrap();
        assert!(!work.run_jj(["status"]).status.success());
    }
    work.run_jj(args).success();
    assert_eq!(fs::read(repository.join("store/type")).unwrap(), marker);
    assert!(!repository.join("shallow-state").exists());
    assert!(!repository.join("unshallow-journal").exists());
    assert_eq!(current(&work), before);
    assert_eq!(
        fs::read(work.root().join("file")).unwrap(),
        b"unsnapshotted edit"
    );
    assert_eq!(
        target(&work, &fixture.discarded.to_string()),
        fixture.discarded.to_string()
    );
    assert!(git::open(work.git_dir()).find_blob(fixture.blob).is_ok());
    let settings = testutils::user_settings();
    let factories = jj_lib::default_backend_factories::default_backend_factories();
    let loader =
        factories.load_repo(&settings, &repository)
            .unwrap();
    let state = jj_lib::git::get_git_backend(loader.store())
        .unwrap()
        .history_state()
        .unwrap()
        .clone();
    assert!(!serde_json::to_string(&state).unwrap().contains("discarded"));
    assert!(state.graph.unwrap().missing.is_empty());
    drop(loader);
    drop(factories);
    work.run_jj(["--ignore-working-copy", "fetch"]).success();
}

#[test_case(false, false, false, false; "loaded")]
#[test_case(true, false, false, false; "cached")]
#[test_case(false, true, false, false; "interrupted")]
#[test_case(false, false, true, false; "restored pin")]
#[test_case(false, false, false, true; "stale workspace")]
fn test_owned_shallow_collects_module_history(
    cached: bool,
    interrupted: bool,
    restored: bool,
    stale: bool,
) {
    let env = TestEnvironment::default();
    let fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    if interrupted {
        // Leave only module collection eligible, so the fault occurs in its GC.
        work.run_jj(["shallow"]).success();
    }
    let url = fixture.remote.path().to_str().unwrap();
    work.run_jj(["submodule", "add", url, "child"]).success();
    let settings = testutils::user_settings();
    let factories = jj_lib::default_backend_factories::default_backend_factories();
    let repository = work.root().join(".kk/repo");
    let loader =
        factories.load_repo(&settings, &repository)
            .unwrap();
    let registry = jj_lib::submodule::managed::ManagedModules::new(
        repository.clone(),
        jj_lib::metadata::ROOT,
        loader.owner_metadata().unwrap().clone(),
    );
    let module = registry
        .find(jj_lib::metadata::ROOT, "child", url)
        .unwrap()
        .unwrap();
    let store = registry.load_store(module.id, &settings).unwrap();
    let module_git = jj_lib::git::get_git_backend(&store)
        .unwrap()
        .git_repo_path()
        .to_owned();
    let owner = loader.owner_metadata().unwrap();
    owner.begin().unwrap();
    jj_lib::git::get_git_backend(&store)
        .unwrap()
        .retain_legacy_history_roots(
            &[jj_lib::backend::CommitId::from_bytes(
                fixture.discarded.as_bytes(),
            )]
            .into_iter()
            .collect(),
            &Default::default(),
        )
        .unwrap();
    owner.commit().unwrap();
    drop(store);
    drop(registry);
    drop(loader);
    drop(factories);
    work.write_file("child/scratch", "module work\n");
    if cached {
        work.run_jj(["submodule", "unload", "child"]).success();
    }
    let metadata =
        jj_lib::metadata::MetadataStore::load(&repository.join("metadata.db"), false).unwrap();
    if stale {
        work.run_jj(["workspace", "add", "../second"]).success();
        work.run_jj(["describe", "-r", "second@", "-m", "changed elsewhere"])
            .success();
        let failed = work.run_jj(["shallow"]);
        assert!(!failed.status.success(), "{failed}");
        assert!(failed.stderr.raw().contains("stale"), "{failed}");
        assert!(metadata.pending_preparation().unwrap().is_none());
        assert!(
            git::open(&module_git)
                .find_commit(fixture.discarded)
                .is_ok()
        );
        env.work_dir("second")
            .run_jj(["workspace", "update-stale"])
            .success();
    }
    let before = current(&work);
    let generation = metadata.snapshot().unwrap().generation();
    work.run_jj(["shallow", "-n"]).success();
    assert_eq!(metadata.snapshot().unwrap().generation(), generation);
    work.run_jj(["shallow", "--before=1970-01-01"]).success();
    assert!(
        git::open(&module_git)
            .find_commit(fixture.discarded)
            .is_ok()
    );
    if interrupted {
        let failed = work.run_jj([
            "--config=git.executable-path='missing-git-binary'",
            "shallow",
        ]);
        assert!(!failed.status.success(), "{failed}");
        assert!(metadata.pending_preparation().unwrap().is_some());
        assert!(!repository.join("shallow-journal").exists());
        let blocked = work.run_jj(["status"]);
        assert!(!blocked.status.success(), "{blocked}");
        assert!(
            blocked.stderr.raw().contains("run `kk shallow` to resume"),
            "{blocked}"
        );
        let preview = work.run_jj(["shallow", "-n"]);
        assert!(!preview.status.success(), "{preview}");
        assert!(
            preview
                .stderr
                .raw()
                .contains("Cannot preview interrupted shallow maintenance"),
            "{preview}"
        );
    }
    work.run_jj(["shallow"]).success();
    assert!(metadata.pending_preparation().unwrap().is_none());
    assert!(
        git::open(&module_git)
            .find_commit(fixture.discarded)
            .is_err()
    );
    assert!(git::open(&module_git).find_commit(fixture.tip).is_ok());
    assert!(
        metadata
            .snapshot()
            .unwrap()
            .record(
                module.id,
                jj_lib::metadata::ROOT,
                "legacy-history-roots-v1",
                fixture.discarded.as_bytes()
            )
            .unwrap()
            .is_none()
    );
    work.run_jj(["--ignore-working-copy", "util", "gc"])
        .success();
    assert_eq!(current(&work), before);
    if cached {
        work.run_jj(["submodule", "load", "child"]).success();
    }
    assert_eq!(
        fs::read(work.root().join("child/scratch")).unwrap(),
        b"module work\n"
    );
    assert!(!work.root().join("child/.kk").exists());
    work.run_jj(["shallow"]).success();
    if restored {
        let middle = git::add_commit(
            &fixture.remote,
            "refs/heads/restored",
            "file",
            b"middle",
            "middle",
            &[fixture.discarded],
        );
        let tip = git::add_commit(
            &fixture.remote,
            "refs/heads/restored",
            "file",
            b"tip",
            "tip",
            &[middle.commit_id],
        );
        work.run_jj(["submodule", "load", "child", "--revision", "restored"])
            .success();
        work.run_jj([
            "submodule",
            "load",
            "child",
            "--revision",
            &fixture.discarded.to_string(),
        ])
        .success();
        assert!(
            git::open(&module_git)
                .find_commit(fixture.discarded)
                .is_ok()
        );
        let before = current(&work);
        work.run_jj(["shallow"]).success();
        let native = git::open(&module_git);
        assert!(
            native.find_commit(fixture.discarded).is_ok(),
            "restored pin was collected"
        );
        assert!(native.find_commit(tip.commit_id).is_ok());
        assert!(native.find_commit(middle.commit_id).is_err());
        assert_eq!(current(&work), before);
        work.run_jj(["status"]).success();
    }
}

fn target(work: &TestWorkDir, rev: &str) -> String {
    work.run_jj([
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "-r",
        rev,
        "-T",
        "commit_id",
    ])
    .success()
    .stdout
    .raw()
    .to_owned()
}

fn set_ref(repo: &gix::Repository, name: &str, oid: gix::ObjectId) {
    repo.reference(
        name,
        oid,
        gix::refs::transaction::PreviousValue::Any,
        "test update",
    )
    .unwrap();
}

fn metadata_files(path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        if entry.file_type().unwrap().is_dir() {
            files.extend(metadata_files(&entry.path()));
        } else if let Some(database) =
            crate::common::owner_metadata::database_for_file(&entry.path())
        {
            if entry.path() == database {
                files.insert(
                    database.clone(),
                    crate::common::owner_metadata::database_state(&database),
                );
            }
        } else {
            files.insert(entry.path(), fs::read(entry.path()).unwrap());
        }
    }
    files
}

#[test]
fn test_shallow_collects_owner_and_submodule_history() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj([
        "submodule",
        "add",
        fixture.remote.path().to_str().unwrap(),
        "child",
    ])
    .success();
    let child = env.work_dir("repo/child");
    let owner_before = current(&work);
    let child_before = current(&child);
    let output = work
        .run_jj(["shallow", "--before", "1970-01-01", "-n"])
        .success();
    assert_eq!(
        output
            .stderr
            .raw()
            .matches("No history can be removed.")
            .count(),
        1
    );
    let output = work.run_jj(["shallow", "-n"]).success();
    assert_eq!(
        output
            .stderr
            .raw()
            .matches("Would remove 3 commits;")
            .count(),
        1
    );
    assert!(
        output
            .stderr
            .raw()
            .contains("Would remove 3 commits in 1 managed submodules.")
    );
    assert!(
        gix::open(work.git_dir())
            .unwrap()
            .find_object(fixture.discarded)
            .is_ok()
    );
    assert!(
        gix::open(child.git_dir())
            .unwrap()
            .find_object(fixture.discarded)
            .is_ok()
    );

    let output = work.run_jj(["shallow"]).success();
    assert_eq!(output.stderr.raw().matches("Removed 3 commits;").count(), 1);
    assert!(
        output
            .stderr
            .raw()
            .contains("Removed 3 commits in 1 managed submodules.")
    );
    assert!(
        gix::open(work.git_dir())
            .unwrap()
            .find_object(fixture.discarded)
            .is_err()
    );
    assert!(
        gix::open(child.git_dir())
            .unwrap()
            .find_object(fixture.discarded)
            .is_err()
    );
    assert_eq!(current(&work), owner_before);
    assert_eq!(current(&child), child_before);
}

#[test]
fn test_shallow_dry_run_preserves_repository_and_workspaces() {
    let env = TestEnvironment::default();
    setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["workspace", "add", "../second"]).success();
    let second = env.work_dir("second");
    current(&work);
    current(&second);
    work.write_file("file", "unsnapshotted edit");
    second.write_file("untracked", "other workspace edit");
    let before = metadata_files(&work.root().join(".kk"));
    let second_before = metadata_files(&second.root().join(".kk"));
    for option in ["--dry-run", "-n"] {
        let result = work.run_jj(["shallow", option]).success();
        assert!(
            result.stderr.raw().contains("Would remove 3 commits;"),
            "{result}"
        );
        assert!(
            result
                .stderr
                .raw()
                .contains("Would reset previous operation history. No changes made (dry run)."),
            "{result}"
        );
        // Compare all persisted metadata, including objects, operations, index,
        // refs and workspace baselines, so even an unreferenced write is caught.
        assert_eq!(metadata_files(&work.root().join(".kk")), before);
        assert_eq!(metadata_files(&second.root().join(".kk")), second_before);
        assert_eq!(
            fs::read(work.root().join("file")).unwrap(),
            b"unsnapshotted edit"
        );
        assert_eq!(
            fs::read(second.root().join("untracked")).unwrap(),
            b"other workspace edit"
        );
    }
    let result = work.run_jj(["shallow"]).success();
    assert!(
        result.stderr.raw().contains("Removed 3 commits;"),
        "{result}"
    );
}

#[test]
fn test_shallow_dry_run_nothing_to_remove() {
    let env = TestEnvironment::default();
    setup(&env);
    let work = env.work_dir("repo");
    current(&work);
    let before = metadata_files(&work.root().join(".kk"));
    for option in ["--dry-run", "-n"] {
        let result = work
            .run_jj([
                "--config=revset-aliases.'immutable_heads()'='root()'",
                "shallow",
                option,
            ])
            .success();
        assert_eq!(
            result.stderr.raw(),
            "Would remove 0 commits in 0 managed submodules.\nNo history can be removed.\n"
        );
        assert_eq!(metadata_files(&work.root().join(".kk")), before);
    }
}

#[test]
fn test_shallow_reclaims_objects_preserving_workspace_files_and_ids() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["workspace", "add", "../second"]).success();
    let second = env.work_dir("second");
    let before = current(&work);
    let second_before = current(&second);
    work.write_file("file", "unsnapshotted edit");
    second.write_file("untracked", "other workspace edit");
    let bytes_before = jj_lib::shallow::storage_bytes(&work.git_dir().join("objects")).unwrap();
    let result = work.run_jj(["shallow"]).success();
    assert!(
        result.stderr.raw().contains("Removed 3 commits"),
        "{result}"
    );
    assert_eq!(current(&work), before);
    assert_eq!(current(&second), second_before);
    assert_eq!(
        fs::read(work.root().join("file")).unwrap(),
        b"unsnapshotted edit"
    );
    assert_eq!(
        fs::read(second.root().join("untracked")).unwrap(),
        b"other workspace edit"
    );
    let backing = git::open(work.git_dir());
    assert!(backing.find_object(fixture.discarded).is_err());
    assert!(backing.find_object(fixture.blob).is_err());
    assert!(backing.find_commit(fixture.boundary).is_err());
    assert!(backing.find_commit(fixture.tip).is_ok());
    let bytes_after = jj_lib::shallow::storage_bytes(&work.git_dir().join("objects")).unwrap();
    assert!(
        bytes_after < bytes_before,
        "object storage: {bytes_before} -> {bytes_after}"
    );
    let result = work.run_jj(["shallow"]).success();
    assert!(
        result.stderr.raw().contains("No history can be removed"),
        "{result}"
    );
    work.run_jj(["status"]).success();
    second.run_jj(["status"]).success();
}

#[test]
fn test_shallow_respects_immutable_even_with_ignore_immutable() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    let result = work
        .run_jj([
            "--ignore-immutable",
            "--config=revset-aliases.'immutable_heads()'='root()'",
            "shallow",
        ])
        .success();
    assert!(
        result.stderr.raw().contains("No history can be removed"),
        "{result}"
    );
    assert!(
        git::open(work.git_dir())
            .find_object(fixture.discarded)
            .is_ok()
    );
    assert!(!work.root().join(".kk/repo/shallow-state").exists());
}

#[test]
fn test_shallow_preserves_hidden_unpublished_commits() {
    let env = TestEnvironment::default();
    setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["describe", "-m", "hidden local version"])
        .success();
    let hidden = gix::ObjectId::from_hex(current(&work).as_bytes()).unwrap();
    work.run_jj(["describe", "-m", "current local version"])
        .success();
    work.run_jj([
        "--config=revset-aliases.'immutable_heads()'='all()'",
        "shallow",
    ])
    .success();
    assert!(git::open(work.git_dir()).find_commit(hidden).is_ok());
}

#[test]
fn test_shallow_intersects_workspace_immutable_configuration() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["workspace", "add", "../second"]).success();
    env.work_dir("second")
        .run_jj([
            "config",
            "set",
            "--workspace",
            "revset-aliases.'immutable_heads()'",
            "root()",
        ])
        .success();
    work.run_jj(["shallow"]).success();
    assert!(
        git::open(work.git_dir())
            .find_commit(fixture.discarded)
            .is_ok()
    );
    assert!(!work.root().join(".kk/repo/shallow-state").exists());
}

#[test]
fn test_shallow_missing_workspace_registration_fails_before_mutation() {
    let env = TestEnvironment::default();
    setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["workspace", "add", "../second"]).success();
    {
        use jj_lib::metadata::{MetadataStore, ROOT};
        let repository = work.root().join(".kk/repo");
        let metadata = MetadataStore::load(&repository.join("metadata.db"), true).unwrap();
        let owner = metadata.session().unwrap();
        owner.begin().unwrap();
        let store = jj_lib::managed_workspace_store::ManagedWorkspaceStore::new(
            repository,
            owner.scope(ROOT, ROOT),
        );
        store.forget_paths(&["second".as_ref()]).unwrap();
        owner.commit().unwrap();
    }
    let before = metadata_files(&work.root().join(".kk"));
    let second_before = metadata_files(&env.work_dir("second").root().join(".kk"));
    for args in [vec!["shallow", "--dry-run"], vec!["shallow"]] {
        let result = work.run_jj(args);
        assert!(!result.status.success(), "{result}");
        assert!(
            result
                .stderr
                .raw()
                .contains("Workspace WorkspaceNameBuf(\"second\") has no recorded path"),
            "{result}"
        );
        assert_eq!(metadata_files(&work.root().join(".kk")), before);
        assert_eq!(
            metadata_files(&env.work_dir("second").root().join(".kk")),
            second_before
        );
    }
}

#[test_case(false; "directory_exists")]
#[test_case(true; "directory_deleted")]
fn test_shallow_ignores_forgotten_workspace_registration(delete_directory: bool) {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["workspace", "add", "../second"]).success();
    let second = env.work_dir("second");
    second
        .run_jj([
            "config",
            "set",
            "--workspace",
            "revset-aliases.'immutable_heads()'",
            "root()",
        ])
        .success();
    second.write_file("untracked", "forgotten workspace edit");
    work.run_jj(["workspace", "forget", "second"]).success();
    let second_before = metadata_files(second.root());
    if delete_directory {
        fs::remove_dir_all(second.root()).unwrap();
    }
    let paths = || {
        use jj_lib::metadata::{MetadataStore, ROOT};
        let metadata =
            MetadataStore::load(&work.root().join(".kk/repo/metadata.db"), false).unwrap();
        metadata
            .snapshot()
            .unwrap()
            .records(ROOT, ROOT, "workspace-paths", b"")
            .unwrap()
    };
    let index_before = paths();
    let before = metadata_files(&work.root().join(".kk"));
    for option in ["--dry-run", "-n"] {
        let result = work.run_jj(["shallow", option]).success();
        assert!(
            result.stderr.raw().contains("Would remove 3 commits;"),
            "{result}"
        );
        assert_eq!(metadata_files(&work.root().join(".kk")), before);
    }
    let result = work.run_jj(["shallow"]).success();
    assert!(
        result.stderr.raw().contains("Removed 3 commits;"),
        "{result}"
    );
    assert!(
        git::open(work.git_dir())
            .find_object(fixture.discarded)
            .is_err()
    );
    assert_eq!(paths(), index_before);
    if delete_directory {
        assert!(!second.root().exists());
    } else {
        assert_eq!(metadata_files(second.root()), second_before);
    }
}

#[test]
fn test_shallow_missing_workspace_fails_before_mutation() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["workspace", "add", "../second"]).success();
    fs::rename(env.env_root().join("second"), env.env_root().join("moved")).unwrap();
    let before = metadata_files(&work.root().join(".kk"));
    for args in [vec!["shallow", "--dry-run"], vec!["shallow"]] {
        let result = work.run_jj(args);
        assert!(!result.status.success(), "{result}");
        assert_eq!(metadata_files(&work.root().join(".kk")), before);
    }
    assert!(!work.root().join(".kk/repo/shallow-journal").exists());
    assert!(!work.git_dir().join("shallow").exists());
    assert!(
        git::open(work.git_dir())
            .find_object(fixture.discarded)
            .is_ok()
    );
}

#[test]
fn test_shallow_lock_excludes_maintenance_but_allows_normal_commands() {
    let env = TestEnvironment::default();
    setup(&env);
    let work = env.work_dir("repo");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(work.root().join(".kk/repo/maintenance.lock"))
        .unwrap();
    lock.lock_shared().unwrap();
    work.run_jj(["--ignore-working-copy", "log"]).success();
    work.run_jj(["fetch", "--branch", "master"]).success();
    work.run_jj(["--ignore-working-copy", "fetch", "--branch", "master"]).success();
    let result = work.run_jj(["shallow"]);
    assert!(!result.status.success(), "{result}");
    assert!(!work.root().join(".kk/repo/shallow-journal").exists());
    let result = work.run_jj(["fetch", "--unshallow"]);
    assert!(!result.status.success(), "{result}");
    assert!(!work.root().join(".kk/repo/unshallow-journal").exists());
    lock.unlock().unwrap();
    lock.lock().unwrap();
    let result = work.run_jj(["--ignore-working-copy", "log"]);
    assert!(!result.status.success(), "{result}");
    lock.unlock().unwrap();
    work.run_jj(["shallow"]).success();
}

#[test]
fn test_shallow_resumes_after_collection_failure() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    let before = current(&work);
    work.write_file("file", "keep this edit");
    let result = work.run_jj([
        "--config=git.executable-path='missing-git-binary'",
        "shallow",
    ]);
    assert!(!result.status.success(), "{result}");
    assert!(work.root().join(".kk/repo/shallow-journal").exists());
    let blocked = work.run_jj(["status"]);
    assert!(!blocked.status.success(), "{blocked}");
    assert!(blocked.stderr.raw().contains("run `kk shallow` to resume"));
    let interrupted = metadata_files(&work.root().join(".kk"));
    for option in ["--dry-run", "-n"] {
        let result = work.run_jj(["shallow", option]);
        assert!(!result.status.success(), "{result}");
        assert!(
            result
                .stderr
                .raw()
                .contains("Cannot preview interrupted shallow maintenance"),
            "{result}"
        );
        assert_eq!(metadata_files(&work.root().join(".kk")), interrupted);
    }
    work.run_jj(["shallow"]).success();
    assert_eq!(current(&work), before);
    assert_eq!(
        fs::read(work.root().join("file")).unwrap(),
        b"keep this edit"
    );
    assert!(
        git::open(work.git_dir())
            .find_object(fixture.discarded)
            .is_err()
    );
    assert!(!work.root().join(".kk/repo/shallow-journal").exists());
}

#[test]
fn shallow_fetch_replays_only_the_original_update_after_publication_failure() {
    let env = TestEnvironment::default();
    let fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let before = current(&work);
    let repository = work.root().join(".kk/repo");
    let journal = repository.join("shallow-fetch-journal");
    let database = repository.join("metadata.db");
    let branch = "refs/heads/dev";
    set_ref(&fixture.remote, branch, fixture.boundary);
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER stop_fetch BEFORE INSERT ON metadata_records
             WHEN NEW.kind = 'history'
             BEGIN SELECT RAISE(ABORT,'stop shallow publication'); END;",
        )
        .unwrap();
    let fetch = ["fetch", "-b", "dev"];
    let failed = work.run_jj(fetch);
    assert!(!failed.status.success(), "{failed}");
    assert!(
        failed.stderr.raw().contains("stop shallow publication"),
        "{failed}"
    );
    assert!(journal.is_file());
    rusqlite::Connection::open(&database)
        .unwrap()
        .execute_batch("DROP TRIGGER stop_fetch")
        .unwrap();
    set_ref(&fixture.remote, branch, fixture.discarded);
    for args in [&["status"][..], &["fetch"], &["fetch", "--unshallow"]] {
        let result = work.run_jj(args);
        assert!(!result.status.success(), "{result}");
        assert!(journal.is_file());
    }
    work.run_jj(fetch).success();
    assert!(!journal.exists());
    assert_eq!(target(&work, "dev@origin"), fixture.boundary.to_string());
    assert_eq!(
        target(&work, "parents(master@origin)"),
        fixture.boundary.to_string()
    );
    assert!(!git::open(work.git_dir()).has_object(fixture.discarded));
    assert_eq!(current(&work), before);
}

#[test]
fn shallow_fetch_without_tracked_refs_does_not_contact_the_remote() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    work.run_jj(["bookmark", "untrack", "master@origin"])
        .success();
    let op = work.current_operation_id();
    fs::rename(fixture.remote.path(), env.env_root().join("offline")).unwrap();
    work.run_jj(["fetch"]).success();
    assert_eq!(op, work.current_operation_id());
    assert_eq!(target(&work, "master@origin"), fixture.tip.to_string());
}

#[test]
fn shallow_fetch_rejects_inconsistent_native_boundaries() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let repository = work.root().join(".kk/repo");
    let graph = history_state(&repository).graph.unwrap();
    let path = work.git_dir().join("shallow");
    let original = fs::read(&path).unwrap();
    let op = work.current_operation_id();
    let next = git::add_commit(
        &fixture.remote,
        "refs/heads/master",
        "file",
        b"new",
        "new",
        &[fixture.tip],
    );
    fs::remove_file(&path).unwrap();
    let failed = work.run_jj(["fetch"]);
    assert!(!failed.status.success(), "{failed}");
    fs::write(&path, original).unwrap();
    assert_eq!(work.current_operation_id(), op);
    assert_eq!(
        history_state(&repository).graph.unwrap().missing,
        graph.missing
    );
    assert_eq!(target(&work, "master@origin"), fixture.tip.to_string());
    assert!(!git::open(work.git_dir()).has_object(next.commit_id));
}

#[test]
fn shallow_fetch_limits_discovery_and_does_not_follow_one_time_requests() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let remote = &fixture.remote;
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let before = current(&work);
    let x = git::add_commit(
        remote,
        "refs/heads/dev",
        "old",
        b"old side",
        "X",
        &[fixture.discarded],
    );
    let y = git::add_commit(remote, "refs/heads/dev", "new", b"tip", "Y", &[x.commit_id]);
    for i in 0..1000 {
        set_ref(remote, &format!("refs/heads/other-{i}"), x.commit_id);
    }
    set_ref(remote, "refs/tags/unrequested", x.commit_id);
    work.run_jj(["fetch"]).success();
    let git = git::open(work.git_dir());
    assert!(!git.has_object(y.commit_id));
    assert!(!git.has_object(x.commit_id));
    assert!(
        git.try_find_reference("refs/remotes/origin/other-999")
            .unwrap()
            .is_none()
    );
    work.run_jj(["fetch", "-b", "dev"]).success();
    assert_eq!(target(&work, "dev@origin"), y.commit_id.to_string());
    assert_eq!(target(&work, "parents(dev@origin)"), "0".repeat(40));
    assert!(!git.has_object(x.commit_id));
    assert!(!git.has_object(x.tree_id));
    assert!(!git.has_object(fixture.discarded));
    let z = git::write_commit(remote, "refs/heads/dev", y.tree_id, "Z", &[y.commit_id]);
    work.run_jj(["fetch"]).success();
    assert_eq!(target(&work, "dev@origin"), y.commit_id.to_string());
    assert!(!git.has_object(z));
    work.run_jj(["bookmark", "track", "dev@origin"]).success();
    work.run_jj(["fetch"]).success();
    assert_eq!(target(&work, "dev@origin"), z.to_string());
    assert_eq!(
        target(&work, "parents(dev@origin)"),
        y.commit_id.to_string()
    );
    assert_eq!(current(&work), before);
}

#[test]
fn shallow_fetch_does_not_treat_a_second_target_as_an_existing_base() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let remote = &fixture.remote;
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    // The tag is tracked and points to an already retained snapshot.
    set_ref(remote, "refs/tags/base", fixture.tip);
    work.run_jj(["fetch", "-t", "base"]).success();
    let branch = "refs/heads/master";
    let tree = remote
        .find_commit(fixture.tip)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    set_ref(remote, branch, fixture.boundary);
    let middle = git::write_commit(remote, branch, tree, "unselected", &[fixture.boundary]);
    let head = git::write_commit(remote, branch, tree, "new", &[middle]);
    set_ref(remote, "refs/tags/base", fixture.boundary);
    work.run_jj(["fetch"]).success();
    assert_eq!(target(&work, "master@origin"), head.to_string());
    assert_eq!(target(&work, "base"), fixture.boundary.to_string());
    assert_eq!(
        target(&work, &format!("parents({})", fixture.tip)),
        fixture.boundary.to_string()
    );
    let backing = git::open(work.git_dir());
    assert!(!backing.has_object(middle));
    assert!(!backing.has_object(fixture.discarded));
    assert_eq!(target(&work, "parents(master@origin)"), "0".repeat(40));
}

#[test]
fn shallow_fetch_keeps_only_the_force_pushed_tip_and_connecting_paths() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let remote = &fixture.remote;
    let work = env.work_dir("repo");
    set_ref(remote, "refs/heads/other", fixture.tip);
    work.run_jj(["fetch"]).success();
    work.run_jj(["bookmark", "track", "other@origin"]).success();
    work.run_jj(["shallow"]).success();
    let before = current(&work);
    let tree = remote
        .find_commit(fixture.tip)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let a = git::write_commit(remote, "refs/heads/other", tree, "linked", &[fixture.tip]);
    set_ref(remote, "refs/heads/master", fixture.discarded);
    let b = git::write_commit(
        remote,
        "refs/heads/master",
        tree,
        "bypass",
        &[fixture.discarded],
    );
    let y = git::write_commit(remote, "refs/heads/master", tree, "new base", &[b]);
    let m = git::write_commit(remote, "refs/heads/other", tree, "merge", &[a, b]);
    work.run_jj(["fetch"]).success();
    assert_eq!(target(&work, "master@origin"), y.to_string());
    assert_eq!(target(&work, "other@origin"), m.to_string());
    assert_eq!(target(&work, "parents(other@origin)"), a.to_string());
    assert_eq!(target(&work, "parents(master@origin)"), "0".repeat(40));
    let git = git::open(work.git_dir());
    assert!(git.has_object(fixture.tip));
    assert!(!git.has_object(b));
    assert!(!git.has_object(fixture.discarded));
    assert_eq!(current(&work), before);
    set_ref(remote, "refs/tags/restore", b);
    work.run_jj(["fetch", "-t", "restore"]).success();
    assert_eq!(target(&work, "parents(master@origin)"), b.to_string());
    assert!(target(&work, "parents(other@origin)").contains(&b.to_string()));
    assert!(!git.has_object(fixture.discarded));
}

#[test_case(true; "published tip")]
#[test_case(false; "alias only")]
fn shallow_forgets_untracked_refs_even_without_pruning(prune: bool) {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let remote = &fixture.remote;
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let before = current(&work);
    let obsolete = if prune {
        git::add_commit(
            remote,
            "refs/heads/obsolete",
            "extra",
            b"old",
            "obsolete",
            &[fixture.tip],
        )
        .commit_id
    } else {
        set_ref(remote, "refs/heads/obsolete", fixture.tip);
        fixture.tip
    };
    set_ref(remote, "refs/tags/alias", fixture.tip);
    work.run_jj(["fetch", "-b", "obsolete", "-t", "alias"])
        .success();
    work.run_jj(["tag", "untrack", "alias@origin"]).success();
    let bookmark = "refs/remotes/origin/obsolete";
    let tag = "refs/jj/remote-tags/origin/alias";
    let operation = work.current_operation_id();
    let preview = work.run_jj(["shallow", "-n"]).success();
    assert_eq!(
        preview
            .stderr
            .raw()
            .contains("Would reset previous operation history"),
        prune
    );
    for name in [bookmark, tag] {
        assert!(preview.stderr.raw().contains(name), "{preview}");
        assert!(git::open(work.git_dir()).find_reference(name).is_ok());
    }
    assert_eq!(work.current_operation_id(), operation);
    work.run_jj(["shallow"]).success();
    let git = git::open(work.git_dir());
    for name in [bookmark, tag] {
        assert!(git.try_find_reference(name).unwrap().is_none());
    }
    assert!(
        !work
            .run_jj(["bookmark", "list", "--all-remotes"])
            .success()
            .stdout
            .raw()
            .contains("obsolete")
    );
    assert_eq!(target(&work, "alias"), fixture.tip.to_string());
    assert_eq!(target(&work, "master@origin"), fixture.tip.to_string());
    assert_eq!(git.has_object(obsolete), !prune);
    if !prune {
        let old = work
            .run_jj(["--at-op", &operation, "bookmark", "list", "--all-remotes"])
            .success();
        assert!(old.stdout.raw().contains("obsolete"), "{old}");
    }
    assert!(remote.find_reference("refs/heads/obsolete").is_ok());
    assert!(remote.find_reference("refs/tags/alias").is_ok());
    assert_eq!(current(&work), before);
    let again = work.run_jj(["shallow"]).success();
    assert!(
        again.stderr.raw().contains("No history can be removed."),
        "{again}"
    );
}

#[test]
fn test_ordinary_fetch_reconnects_parent_only_after_it_arrives() {
    let env = TestEnvironment::default();
    let fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let before = current(&work);
    let repository = work.root().join(".kk/repo");
    let graph = history_state(&repository).graph.unwrap();
    let shallow = work.git_dir().join("shallow");
    let boundaries = fs::read(&shallow).unwrap();
    let parents = format!("parents({})", fixture.tip);
    assert!(graph.missing[&fixture.tip.to_string()].contains(&fixture.boundary.to_string()));

    work.run_jj(["fetch"]).success();
    let unchanged = history_state(&repository).graph.unwrap();
    assert_eq!(unchanged.missing, graph.missing);
    assert_eq!(unchanged.generation, graph.generation);
    assert_eq!(fs::read(&shallow).unwrap(), boundaries);
    assert_eq!(target(&work, &parents), "0".repeat(40));
    assert_eq!(current(&work), before);

    set_ref(&fixture.remote, "refs/heads/bridge", fixture.boundary);
    work.run_jj(["fetch"]).success();
    assert_eq!(
        history_state(&repository).graph.unwrap().missing,
        graph.missing
    );
    work.run_jj(["fetch", "-b", "bridge"]).success();
    let restored = history_state(&repository).graph.unwrap();
    assert!(!restored.missing.contains_key(&fixture.tip.to_string()));
    assert!(restored.missing.contains_key(&fixture.boundary.to_string()));
    assert_eq!(restored.generation, graph.generation + 1);
    assert_eq!(
        fs::read_to_string(&shallow).unwrap(),
        format!("{}\n", fixture.boundary)
    );
    assert!(
        git::open(work.git_dir())
            .find_commit(fixture.discarded)
            .is_err()
    );
    assert_eq!(target(&work, &parents), fixture.boundary.to_string());
    assert_eq!(target(&work, "bridge@origin"), fixture.boundary.to_string());
    assert_eq!(target(&work, "master@origin"), fixture.tip.to_string());
    assert_eq!(current(&work), before);
}

#[test]
fn test_ordinary_fetch_reconnects_one_parent_at_a_time() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    let remote = &fixture.remote;
    let tree = remote.find_commit(fixture.tip).unwrap().tree().unwrap().id;
    let p = git::write_commit(remote, "refs/heads/p", tree, "p", &[fixture.tip]);
    let q = git::write_commit(remote, "refs/heads/q", tree, "q", &[fixture.tip]);
    let m = git::write_commit(remote, "refs/heads/m", tree, "m", &[p, q]);
    work.run_jj(["fetch", "-b", "m", "--snapshot"]).success();
    let before = current(&work);
    let parents = format!("parents({m})");
    let shallow = work.git_dir().join("shallow");
    assert_eq!(target(&work, &parents), "0".repeat(40));

    work.run_jj(["fetch", "-b", "q"]).success();
    assert_eq!(target(&work, &parents), q.to_string());
    assert_eq!(target(&work, &format!("first_parent({m})")), "");
    assert_eq!(fs::read_to_string(&shallow).unwrap(), format!("{m}\n"));
    work.run_jj(["fetch", "-b", "p"]).success();
    assert_eq!(target(&work, &format!("first_parent({m})")), p.to_string());
    assert!(target(&work, &parents).contains(&q.to_string()));
    assert!(!shallow.exists());
    assert_eq!(current(&work), before);
}

#[test_case(false, b"bad-\xff"; "unchanged boundary")]
#[test_case(true, b"bad-\xff"; "parent also fetched")]
#[test_case(false, b"new/dir/bad-\xff"; "new directory")]
#[test_case(true, b"new/dir/bad-\xff"; "new directory while reconnecting")]
fn test_ordinary_fetch_checks_new_ancestors(bridge: bool, path: &[u8]) {
    let env = TestEnvironment::default();
    let fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let before = current(&work);
    let repository = work.root().join(".kk/repo");
    let graph = history_state(&repository).graph.unwrap();

    // Only the intermediate commit has a path that KK cannot represent.
    let remote = &fixture.remote;
    let tree = remote.find_commit(fixture.tip).unwrap().tree().unwrap();
    let mut editor = remote.edit_tree(tree.id).unwrap();
    editor
        .upsert(
            bstr::BStr::new(path),
            gix::object::tree::EntryKind::Blob,
            fixture.blob,
        )
        .unwrap();
    let invalid = git::write_commit(
        remote,
        "refs/heads/master",
        editor.write().unwrap().detach(),
        "invalid",
        &[fixture.tip],
    );
    let tip = git::write_commit(
        remote,
        "refs/heads/master",
        tree.id,
        "valid tip",
        &[invalid],
    );
    let keep = format!("refs/jj/keep/{tip}");
    if bridge {
        set_ref(remote, "refs/heads/bridge", fixture.boundary);
    }

    // Retrying must validate the intermediate commit even if its object exists.
    for _ in 0..2 {
        let result = work.run_jj(["fetch", "-b", "*"]);
        assert!(!result.status.success(), "{result}");
        assert!(result.stderr.raw().contains("utf-8"), "{result}");
        assert_eq!(target(&work, "master@origin"), fixture.tip.to_string());
        assert!(
            git::open(work.git_dir())
                .try_find_reference(keep.as_str())
                .unwrap()
                .is_none()
        );
        assert_eq!(current(&work), before);
        let unchanged = history_state(&repository).graph.unwrap();
        assert_eq!(unchanged.missing, graph.missing);
        assert_eq!(unchanged.generation, graph.generation);
        assert_eq!(
            target(&work, &format!("parents({})", fixture.tip)),
            "0".repeat(40)
        );
    }
    set_ref(remote, "refs/heads/master", fixture.tip);
    work.run_jj(["fetch", "-b", "*"]).success();
    assert_eq!(
        !history_state(&repository)
            .graph
            .unwrap()
            .missing
            .contains_key(&fixture.tip.to_string()),
        bridge
    );
    assert_eq!(current(&work), before);
}

#[test]
fn test_fetch_restores_old_refs_and_accepts_known_safe_targets() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    set_ref(&fixture.remote, "refs/heads/master", fixture.discarded);
    set_ref(&fixture.remote, "refs/heads/old", fixture.discarded);
    set_ref(&fixture.remote, "refs/tags/old", fixture.discarded);
    set_ref(&fixture.remote, "refs/heads/safe", fixture.tip);
    set_ref(&fixture.remote, "refs/tags/safe-tag", fixture.tip);
    let result = work.run_jj(["fetch", "--all-remotes"]).success();
    assert!(!result.stderr.raw().contains("Skipped"), "{result}");
    assert_eq!(
        target(&work, "master@origin"),
        fixture.discarded.to_string()
    );
    assert!(
        git::open(work.git_dir())
            .try_find_reference("refs/remotes/origin/safe")
            .unwrap()
            .is_none()
    );
    work.run_jj(["fetch", "-b", "*", "-t", "*"]).success();
    assert_eq!(target(&work, "safe@origin"), fixture.tip.to_string());
    assert!(
        git::open(work.git_dir())
            .find_object(fixture.discarded)
            .is_ok()
    );
    fixture
        .remote
        .find_reference("refs/heads/safe")
        .unwrap()
        .delete()
        .unwrap();
    work.run_jj(["fetch", "--all-remotes", "-b", "*"]).success();
    let result = work.run_jj(["bookmark", "list", "--all-remotes"]);
    assert!(!result.stdout.raw().contains("safe"), "{result}");
}

#[test]
fn test_fetch_accepts_targets_without_filter_support() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let update = git::add_commit(
        &fixture.remote,
        "refs/heads/master",
        "new-file",
        b"not fetched",
        "update",
        &[fixture.tip],
    );
    let blob = fixture.remote.write_blob(b"not fetched").unwrap().detach();
    let result = work.run_jj(["fetch"]).success();
    assert!(!result.stderr.raw().contains("cannot verify dependencies"));
    assert_eq!(target(&work, "master@origin"), update.commit_id.to_string());
    let backing = git::open(work.git_dir());
    assert!(backing.find_object(update.commit_id).is_ok());
    assert!(backing.find_object(blob).is_ok());

    set_ref(&fixture.remote, "refs/heads/new-branch", update.commit_id);
    let result = work.run_jj(["fetch", "-b", "new-branch"]).success();
    assert!(!result.stderr.raw().contains("cannot verify dependencies"));
    assert!(!result.stderr.raw().contains("No matching branches"));
    assert!(
        git::open(work.git_dir())
            .find_object(update.commit_id)
            .is_ok()
    );

    let result = work.run_jj(["fetch", "-b", "absent-branch"]).success();
    assert!(result.stderr.raw().contains("No matching branches"));
}

#[cfg(feature = "git-network")]
#[test]
fn test_fetch_accepts_merge_and_safe_snapshot() {
    check_fetch_metadata("2");
}

#[cfg(feature = "git-network")]
#[test]
fn test_fetch_merge_with_protocol_v1() {
    check_fetch_metadata("1");
}

#[cfg(feature = "git-network")]
fn check_fetch_metadata(protocol: &str) {
    use std::fmt::Write as _;

    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let local_config = work.git_dir().join("config");
    let mut config = fs::read_to_string(&local_config).unwrap();
    writeln!(config, "\n[protocol]\nversion = {protocol}").unwrap();
    fs::write(local_config, config).unwrap();
    let config_path = fixture.remote.path().join("config");
    let mut config = fs::read_to_string(&config_path).unwrap();
    config.push_str("\n[uploadpack]\nallowFilter = true\n");
    fs::write(config_path, config).unwrap();
    let old_payload = fixture.remote.find_blob(fixture.blob).unwrap();
    let safe = git::add_commit(
        &fixture.remote,
        "refs/heads/master",
        "file",
        &old_payload.data,
        "safe",
        &[fixture.tip],
    );
    let unsafe_commit = git::add_commit(
        &fixture.remote,
        "refs/heads/unsafe",
        "forbidden",
        b"must not download",
        "unsafe merge",
        &[fixture.tip, fixture.discarded],
    );
    let forbidden_blob = fixture
        .remote
        .write_blob(b"must not download")
        .unwrap()
        .detach();
    set_ref(&fixture.remote, "refs/tags/unsafe", unsafe_commit.commit_id);
    for (name, target) in [
        ("safe-annotated", safe.commit_id),
        ("unsafe-annotated", unsafe_commit.commit_id),
    ] {
        fixture
            .remote
            .tag(
                name,
                target,
                gix::object::Kind::Commit,
                None,
                "annotated tag",
                gix::refs::transaction::PreviousValue::MustNotExist,
            )
            .unwrap();
    }
    set_ref(&fixture.remote, "refs/tags/blob", forbidden_blob);
    let result = work
        .run_jj(["fetch", "--all-remotes", "-b", "*", "-t", "*"])
        .success();
    assert!(!result.stderr.raw().contains("Skipped"), "{result}");
    assert_eq!(target(&work, "master@origin"), safe.commit_id.to_string());
    assert_eq!(
        target(&work, "unsafe@origin"),
        unsafe_commit.commit_id.to_string()
    );
    let backing = git::open(work.git_dir());
    assert!(backing.find_object(fixture.discarded).is_err());
    assert!(backing.find_object(unsafe_commit.commit_id).is_ok());
    assert!(backing.find_object(forbidden_blob).is_ok());
    assert_eq!(target(&work, "safe-annotated"), safe.commit_id.to_string());
    assert_eq!(
        target(&work, "unsafe-annotated"),
        unsafe_commit.commit_id.to_string()
    );
    let graph = history_state(&work.root().join(".kk/repo")).graph.unwrap();
    assert!(
        graph.missing[&unsafe_commit.commit_id.to_string()]
            .contains(&fixture.discarded.to_string())
    );
    assert!(graph.missing.contains_key(&fixture.tip.to_string()));
    assert_eq!(
        target(&work, "parents(unsafe@origin)"),
        fixture.tip.to_string()
    );
    // The safe snapshot can reuse content whose only old copy was collected.
    assert!(backing.find_object(fixture.blob).is_ok());
}

#[test]
fn test_fetch_ordinary_shallow_clone_accepts_new_history() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    env.run_jj_in(".", ["clone", "--depth", "1", "remote", "shallow-clone"])
        .success();
    let work = env.work_dir("shallow-clone");
    assert!(work.git_dir().join("shallow").exists());
    assert!(!work.root().join(".kk/repo/shallow-state").exists());
    let update = git::add_commit(
        &fixture.remote,
        "refs/heads/master",
        "new-file",
        b"ordinary shallow fetch",
        "update",
        &[fixture.tip],
    );
    // Selection also works without server-side filtering.
    work.run_jj(["fetch"]).success();
    assert_eq!(target(&work, "master@origin"), update.commit_id.to_string());
}

#[test_case("sha1")]
#[test_case("sha256")]
fn test_fetch_unshallow_restores_unchanged_merge_history(object_hash: &str) {
    let env = TestEnvironment::default();
    let remote_path = env.env_root().join("remote");
    let output = std::process::Command::new("git")
        .args(["init", "--bare", &format!("--object-format={object_hash}")])
        .arg(&remote_path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let remote = git::open(&remote_path);
    let old = git::add_commit(&remote, "refs/heads/master", "file", b"old", "old", &[]);
    let left = git::add_commit(
        &remote,
        "refs/heads/master",
        "file",
        b"left",
        "left",
        &[old.commit_id],
    );
    let right = git::add_commit(
        &remote,
        "refs/heads/side",
        "file",
        b"right",
        "right",
        &[old.commit_id],
    );
    let tip = git::write_commit(
        &remote,
        "refs/heads/master",
        left.tree_id,
        "merge",
        &[left.commit_id, right.commit_id],
    );
    env.run_jj_in(
        ".",
        [
            "clone",
            "--object-hash",
            object_hash,
            "--depth",
            "1",
            "--branch",
            "master",
            "remote",
            "repo",
        ],
    )
    .success();
    let work = env.work_dir("repo");
    work.write_file("file", "local edit");
    work.run_jj(["status"]).success();
    work.run_jj(["workspace", "add", "../other"]).success();
    let other = env.work_dir("other");
    let before = current(&work);
    let other_before = current(&other);
    let other_file_before = fs::read(other.root().join("file")).unwrap();
    let old_op = work
        .run_jj(["op", "log", "--no-graph", "-n", "1", "-T", "id"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    let ancestors = || {
        work.run_jj([
            "log",
            "--no-graph",
            "-r",
            "::master@origin ~ root()",
            "-T",
            "description ++ '\n'",
        ])
        .success()
        .stdout
        .raw()
        .to_owned()
    };
    assert_eq!(ancestors(), "merge\n");

    work.run_jj(["fetch", "--unshallow", "--tracked"]).success();
    assert!(!work.git_dir().join("shallow").exists());
    assert_eq!(target(&work, "master@origin"), tip.to_string());
    let history = ancestors();
    assert_eq!(history.lines().count(), 4, "{history}");
    for id in [old.commit_id, left.commit_id, right.commit_id] {
        assert_eq!(target(&work, &id.to_string()), id.to_string());
    }
    assert_eq!(
        work.run_jj(["file", "show", "-r", &old.commit_id.to_string(), "file"])
            .success()
            .stdout
            .raw(),
        "old"
    );
    assert_eq!(current(&work), before);
    assert_eq!(current(&other), other_before);
    assert_eq!(fs::read(work.root().join("file")).unwrap(), b"local edit");
    assert_eq!(
        fs::read(other.root().join("file")).unwrap(),
        other_file_before
    );
    work.run_jj(["--at-op", &old_op, "log", "-r", &old.commit_id.to_string()])
        .success();
    work.run_jj(["fetch", "--unshallow", "--tracked"]).success();
    assert_eq!(ancestors(), history);
}

#[test]
fn test_fetch_unshallow_restores_collected_history_and_removes_protection() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let before = current(&work);
    work.write_file("file", "unsnapshotted edit");
    work.run_jj([
        "--ignore-working-copy",
        "fetch",
        "--unshallow",
        "--branch",
        "master",
    ])
    .success();
    assert_eq!(current(&work), before);
    assert_eq!(
        fs::read(work.root().join("file")).unwrap(),
        b"unsnapshotted edit"
    );
    assert_eq!(
        target(&work, &fixture.discarded.to_string()),
        fixture.discarded.to_string()
    );
    assert!(git::open(work.git_dir()).find_blob(fixture.blob).is_ok());
    let state = history_state(&work.root().join(".kk/repo"));
    assert!(!serde_json::to_string(&state).unwrap().contains("discarded"));
    assert!(!work.root().join(".kk/repo/unshallow-journal").exists());

    set_ref(&fixture.remote, "refs/heads/restored", fixture.discarded);
    work.run_jj(["fetch"]).success();
    assert_eq!(
        target(&work, "restored@origin"),
        fixture.discarded.to_string()
    );
}

#[test]
fn test_fetch_unshallow_tracks_selected_tags_and_multiple_remotes() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    env.run_jj_in(".", ["clone", "--depth", "1", "remote", "shallow-clone"])
        .success();
    let work = env.work_dir("shallow-clone");
    set_ref(&fixture.remote, "refs/heads/unselected", fixture.discarded);
    set_ref(&fixture.remote, "refs/tags/old", fixture.discarded);
    work.run_jj(["remote", "add", "second", "../remote"])
        .success();
    work.run_jj([
        "fetch",
        "--unshallow",
        "--all-remotes",
        "--branch",
        "master",
        "--tag",
        "old",
    ])
    .success();
    assert_eq!(target(&work, "master@second"), fixture.tip.to_string());
    let tags = work.run_jj(["tag", "list", "--all-remotes"]).success();
    assert!(tags.stdout.raw().contains("old"), "{tags}");
    let bookmarks = work.run_jj(["bookmark", "list", "--all-remotes"]).success();
    assert!(
        !bookmarks.stdout.raw().contains("unselected"),
        "{bookmarks}"
    );
    assert_eq!(
        target(&work, &fixture.discarded.to_string()),
        fixture.discarded.to_string()
    );
}

#[test]
fn test_fetch_unshallow_preserves_protection_for_unrestored_history() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    let old = git::add_commit(
        &fixture.remote,
        "refs/heads/side",
        "side",
        b"old side",
        "old side",
        &[],
    );
    let mut tip = old.commit_id;
    for _ in 0..3 {
        tip = git::write_commit(
            &fixture.remote,
            "refs/heads/side",
            old.tree_id,
            "side",
            &[tip],
        );
    }
    work.run_jj(["fetch", "--branch", "side"]).success();
    work.run_jj(["bookmark", "track", "side@origin"]).success();
    work.run_jj(["shallow"]).success();
    // The source can restore master but is itself shallow on the side branch.
    // Git may deepen all known boundaries even with a single selected ref.
    let master_boundary = fixture.tip.to_string();
    let side_boundaries = fs::read_to_string(work.git_dir().join("shallow"))
        .unwrap()
        .lines()
        .filter(|id| *id != master_boundary)
        .join("\n");
    assert!(!side_boundaries.is_empty());
    fs::write(
        fixture.remote.path().join("shallow"),
        format!("{side_boundaries}\n"),
    )
    .unwrap();
    work.run_jj(["fetch", "--unshallow", "--branch", "master"])
        .success();
    assert!(
        git::open(work.git_dir())
            .find_commit(old.commit_id)
            .is_err()
    );
    assert!(
        git::open(work.git_dir())
            .find_commit(fixture.discarded)
            .is_ok()
    );
    set_ref(&fixture.remote, "refs/heads/still-discarded", old.commit_id);
    work.run_jj(["fetch", "-b", "still-discarded"]).success();
    assert_eq!(
        target(&work, "still-discarded@origin"),
        old.commit_id.to_string()
    );
    assert!(git::open(work.git_dir()).find_object(old.commit_id).is_ok());
}

#[test_case("parent")]
#[test_case("tree")]
#[test_case("blob")]
fn test_fetch_unshallow_reconnects_only_complete_local_history(missing: &str) {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["describe", "-m", "local only"]).success();
    work.run_jj(["bookmark", "create", "local", "-r", "@"])
        .success();
    let local = current(&work);
    let parent = target(&work, "@-");
    let git = git::open(work.git_dir());

    // A second, local-only boundary has a merge parent with incomplete history.
    let side = git::add_commit(&git, "refs/test/side", "side", b"unique", "side", &[]);
    let tree = git
        .find_commit(fixture.tip)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let merge = git::write_commit(
        &git,
        "refs/test/merge",
        tree,
        "merge",
        &[fixture.tip, side.commit_id],
    );
    git.find_reference("refs/test/side")
        .unwrap()
        .delete()
        .unwrap();
    let missing_id = match missing {
        "parent" => side.commit_id,
        "tree" => side.tree_id,
        "blob" => git.write_blob(b"unique").unwrap().detach(),
        _ => unreachable!(),
    }
    .to_string();
    let shallow = work.git_dir().join("shallow");
    fs::write(&shallow, format!("{local}\n{merge}\n")).unwrap();
    fs::remove_file(
        work.git_dir()
            .join("objects")
            .join(&missing_id[..2])
            .join(&missing_id[2..]),
    )
    .unwrap();

    for _ in 0..2 {
        work.run_jj(["fetch", "--unshallow", "--branch", "master"])
            .success();
        assert_eq!(fs::read_to_string(&shallow).unwrap(), format!("{merge}\n"));
        assert_eq!(current(&work), local);
        assert_eq!(target(&work, "local"), local);
        assert_eq!(target(&work, "local-"), parent);
    }
}

#[test]
fn test_fetch_unshallow_from_shallow_remote() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    // Keep the source shallow at the boundary; the destination starts at its tip.
    fs::write(
        fixture.remote.path().join("shallow"),
        format!("{}\n", fixture.boundary),
    )
    .unwrap();
    env.run_jj_in(".", ["clone", "--depth", "1", "remote", "shallow-clone"])
        .success();
    let work = env.work_dir("shallow-clone");
    let result = work.run_jj(["fetch", "--unshallow"]).success();
    assert!(
        result.stderr.raw().contains("Some history remains shallow"),
        "{result}"
    );
    assert_eq!(
        target(&work, "master@origin-"),
        fixture.boundary.to_string()
    );
    let history = work
        .run_jj([
            "log",
            "--no-graph",
            "-r",
            "::master@origin ~ root()",
            "-T",
            "description ++ '\n'",
        ])
        .success();
    assert_eq!(history.stdout.raw(), "tip\nboundary\n");
    assert!(!work.root().join(".kk/repo/unshallow-journal").exists());
}

#[test]
fn test_fetch_unshallow_failure_before_boundary_change_does_not_block_repo() {
    let env = TestEnvironment::default();
    setup(&env);
    env.run_jj_in(".", ["clone", "--depth", "1", "remote", "shallow-clone"])
        .success();
    let work = env.work_dir("shallow-clone");
    let before = fs::read(work.git_dir().join("shallow")).unwrap();
    let result = work.run_jj([
        "--config=git.executable-path='missing-git-binary'",
        "fetch",
        "--unshallow",
    ]);
    assert!(!result.status.success(), "{result}");
    assert_eq!(fs::read(work.git_dir().join("shallow")).unwrap(), before);
    assert!(!work.root().join(".kk/repo/unshallow-journal").exists());
    work.run_jj(["status"]).success();
    work.run_jj(["fetch", "--unshallow"]).success();
}

#[cfg(unix)]
#[test]
fn test_fetch_unshallow_retries_after_tips_were_fetched() {
    use std::os::unix::fs::PermissionsExt as _;

    let env = TestEnvironment::default();
    let fixture = setup(&env);
    env.run_jj_in(".", ["clone", "--depth", "1", "remote", "shallow-clone"])
        .success();
    let work = env.work_dir("shallow-clone");
    let original = current(&work);
    let shallow = work.git_dir().join("shallow");
    let boundaries = fs::read(&shallow).unwrap();

    set_ref(&fixture.remote, "refs/heads/pick-old", fixture.tip);
    work.run_jj(["fetch", "--branch", "pick-old"]).success();
    fixture
        .remote
        .find_reference("refs/heads/pick-old")
        .unwrap()
        .delete()
        .unwrap();
    let new = git::add_commit(
        &fixture.remote,
        "refs/heads/pick-new",
        "f",
        b"new",
        "new",
        &[],
    );
    set_ref(&fixture.remote, "refs/heads/other", new.commit_id);
    set_ref(&fixture.remote, "refs/tags/pick-new", new.commit_id);
    set_ref(&fixture.remote, "refs/tags/other", new.commit_id);

    let wrapper = env.env_root().join("git-wrapper");
    fs::write(
        &wrapper,
        r#"#!/bin/sh
for arg do
    if test "$arg" = --unshallow; then exit 1; fi
done
exec git "$@"
"#,
    )
    .unwrap();
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
    let config = format!(
        "--config=git.executable-path={}",
        crate::common::to_toml_value(wrapper.to_str().unwrap())
    );
    let args = [
        "fetch",
        "--unshallow",
        "--branch",
        "pick-*",
        "--tag",
        "pick-*",
    ];
    let failed = work.run_jj(std::iter::once(config.as_str()).chain(args));
    assert!(!failed.status.success(), "{failed}");
    assert_eq!(fs::read(&shallow).unwrap(), boundaries);
    let local = git::open(work.git_dir());
    assert_eq!(
        local
            .find_reference("refs/remotes/origin/pick-new")
            .unwrap()
            .id()
            .detach(),
        new.commit_id
    );
    assert!(
        local
            .try_find_reference("refs/remotes/origin/pick-old")
            .unwrap()
            .is_none()
    );
    let journal = work.root().join(".kk/repo/unshallow-journal");
    assert!(journal.is_file());
    assert!(!work.run_jj(["fetch", "--unshallow"]).status.success());
    assert!(
        !work
            .run_jj(std::iter::once(config.as_str()).chain(args))
            .status
            .success()
    );
    assert!(journal.is_file());

    for _ in 0..2 {
        work.run_jj(args).success();
        assert_eq!(target(&work, "pick-new@origin"), new.commit_id.to_string());
        assert_eq!(current(&work), original);
        assert!(!journal.exists());
        assert!(
            local
                .try_find_reference("refs/remotes/origin/other")
                .unwrap()
                .is_none()
        );
        assert!(
            local
                .try_find_reference("refs/jj/remote-tags/origin/other")
                .unwrap()
                .is_none()
        );
        assert!(
            !work
                .run_jj(["log", "-r", "pick-old@origin"])
                .status
                .success()
        );
        assert_eq!(
            target(&work, "remote_tags(pick-new)"),
            new.commit_id.to_string()
        );
    }
}

#[test]
fn test_fetch_unshallow_resumes_after_later_remote_fails() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    env.run_jj_in(".", ["clone", "--depth", "1", "remote", "shallow-clone"])
        .success();
    let work = env.work_dir("shallow-clone");
    work.run_jj(["remote", "add", "zz-later", "../later"])
        .success();
    let failed = work.run_jj(["fetch", "--unshallow", "--all-remotes"]);
    assert!(!failed.status.success(), "{failed}");
    assert!(!work.git_dir().join("shallow").exists());
    assert!(work.root().join(".kk/repo/unshallow-journal").is_file());
    assert!(!work.run_jj(["log"]).status.success());

    let later = git::init_bare(env.env_root().join("later"));
    let new = git::add_commit(&later, "refs/heads/master", "other", b"other", "other", &[]);
    work.run_jj(["fetch", "--unshallow", "--all-remotes"])
        .success();
    assert_eq!(target(&work, "master@zz-later"), new.commit_id.to_string());
    assert_eq!(
        target(&work, &fixture.discarded.to_string()),
        fixture.discarded.to_string()
    );
    assert!(!work.root().join(".kk/repo/unshallow-journal").exists());
}

#[test]
fn test_fetch_unshallow_recovers_changed_boundaries_and_failed_reindex() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let repo_path = work.root().join(".kk/repo");
    // Simulate interruption after Git published history, before kk rebuilt its index.
    let output = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(work.git_dir())
        .args(["fetch", "--unshallow", "--no-write-fetch-head", "origin"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    fs::write(
        repo_path.join("unshallow-journal"),
        serde_json::to_vec(&serde_json::json!({
            "branches": null, "tags": null, "tracked": false,
            "remotes": null, "all_remotes": false, "unshallow": true
        }))
        .unwrap(),
    )
    .unwrap();
    let blocked = work.run_jj(["log"]);
    assert!(!blocked.status.success(), "{blocked}");
    assert!(
        blocked
            .stderr
            .raw()
            .contains("Interrupted history restoration"),
        "{blocked}"
    );
    let blocked = work.run_jj(["migrate"]);
    assert!(!blocked.status.success(), "{blocked}");
    assert!(
        blocked
            .stderr
            .raw()
            .contains("Interrupted history restoration"),
        "{blocked}"
    );
    let mismatched = work.run_jj(["fetch", "--unshallow", "--branch", "master"]);
    assert!(!mismatched.status.success(), "{mismatched}");
    assert!(
        mismatched
            .stderr
            .raw()
            .contains("repeat the original fetch selection"),
        "{mismatched}"
    );

    let failed = work.run_jj([
        "--config=git.executable-path='missing-git-binary'",
        "fetch",
        "--unshallow",
    ]);
    assert!(!failed.status.success());
    assert!(repo_path.join("unshallow-journal").is_file());
    assert!(!work.run_jj(["status"]).status.success());

    let segments = repo_path.join("index/segments");
    let saved = repo_path.join("saved-segments");
    fs::rename(&segments, &saved).unwrap();
    fs::write(&segments, "block index recreation").unwrap();
    let failed = work.run_jj(["fetch", "--unshallow"]);
    assert!(!failed.status.success(), "{failed}");
    assert!(repo_path.join("unshallow-journal").is_file());
    fs::remove_file(&segments).unwrap();
    fs::rename(&saved, &segments).unwrap();
    work.run_jj(["fetch", "--unshallow"]).success();
    assert_eq!(
        target(&work, &fixture.discarded.to_string()),
        fixture.discarded.to_string()
    );
    assert!(
        !serde_json::to_string(&history_state(&repo_path))
            .unwrap()
            .contains("discarded")
    );
    assert!(!repo_path.join("unshallow-journal").exists());
}

fn setup_dated(
    env: &TestEnvironment,
    object_hash: &str,
    depth: Option<&str>,
) -> (gix::Repository, Vec<gix::ObjectId>) {
    env.add_config("[revset-aliases]\n'immutable_heads()' = 'remote_bookmarks()'\n");
    let remote_path = env.env_root().join("dated-remote");
    let output = std::process::Command::new("git")
        .args(["init", "--bare", &format!("--object-format={object_hash}")])
        .arg(&remote_path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let remote = git::open(&remote_path);
    let seed = git::add_commit(&remote, "refs/heads/master", "file", b"dated", "seed", &[]);
    let mut commits: Vec<gix::ObjectId> = Vec::new();
    for day in [1, 10, 20, 30] {
        let mut command = std::process::Command::new("git");
        command
            .arg("--git-dir")
            .arg(&remote_path)
            .args([
                "commit-tree",
                &seed.tree_id.to_string(),
                "-m",
                &format!("day {day}"),
            ])
            .env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_AUTHOR_DATE", format!("2001-01-{day:02}T12:00:00Z"))
            .env("GIT_COMMITTER_DATE", format!("2001-01-{day:02}T12:00:00Z"));
        if let Some(parent) = commits.last() {
            command.args(["-p", &parent.to_string()]);
        }
        let output = command.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        commits.push(gix::ObjectId::from_hex(output.stdout.trim_ascii()).unwrap());
    }
    set_ref(&remote, "refs/heads/master", *commits.last().unwrap());
    let mut args = vec!["clone", "--object-hash", object_hash];
    if let Some(depth) = depth {
        args.extend(["--depth", depth]);
    }
    args.extend(["dated-remote", "repo"]);
    env.run_jj_in(".", args).success();
    (remote, commits)
}

fn dated_history(work: &TestWorkDir) -> String {
    work.run_jj([
        "--ignore-working-copy",
        "log",
        "--no-graph",
        "-r",
        "::master@origin ~ root()",
        "-T",
        "description.first_line() ++ '\n'",
    ])
    .success()
    .stdout
    .raw()
    .to_owned()
}

#[test]
fn test_shallow_default_keeps_only_the_immutable_head_and_allows_new() {
    let env = TestEnvironment::default();
    let (_, commits) = setup_dated(&env, "sha1", None);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    assert_eq!(dated_history(&work), "day 30\n");
    assert_eq!(target(&work, "master@origin"), commits[3].to_string());
    work.run_jj(["new", "master@origin", "-m", "continue development"])
        .success();
    assert_eq!(target(&work, "@-"), commits[3].to_string());
    work.write_file("file", "new work");
    work.run_jj(["status"]).success();
}

#[test]
fn test_shallow_preserves_conflict_patch_after_cutting_an_older_merge_base() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    let left = git::add_commit(
        &fixture.remote,
        "refs/heads/left",
        "file",
        b"left\n",
        "left",
        &[fixture.boundary],
    );
    let right = git::add_commit(
        &fixture.remote,
        "refs/heads/right",
        "file",
        b"right\n",
        "right",
        &[fixture.boundary],
    );
    let merge = git::add_commit(
        &fixture.remote,
        "refs/heads/merged",
        "file",
        b"resolution\n",
        "merge",
        &[left.commit_id, right.commit_id],
    )
    .commit_id
    .to_string();
    work.run_jj(["fetch"]).success();
    // Retain both parent snapshots while collecting their common ancestor.
    work.run_jj([
        "bookmark",
        "track",
        "left@origin",
        "right@origin",
        "merged@origin",
    ])
    .success();
    let commands = [
        vec!["show", "-T", "", "--git", &merge],
        vec!["diff", "--git", "-r", &merge],
        vec!["log", "-T", "", "--no-graph", "-p", "--git", "-r", &merge],
    ];
    let before = commands
        .iter()
        .map(|args| work.run_jj(args).success())
        .collect::<Vec<_>>();
    assert!(before[0].stdout.raw().contains("+resolution"));
    work.run_jj(["shallow"]).success();
    assert!(
        git::open(work.git_dir())
            .find_commit(fixture.boundary)
            .is_err()
    );
    assert_eq!(
        target(&work, &format!("{merge}- & left@origin")),
        left.commit_id.to_string()
    );
    assert_eq!(
        target(&work, &format!("{merge}- & right@origin")),
        right.commit_id.to_string()
    );
    work.run_jj(["util", "gc"]).success();
    for (args, expected) in commands.iter().zip(before) {
        assert_eq!(
            work.run_jj(args).success().stdout.raw(),
            expected.stdout.raw()
        );
    }
}

#[test]
fn test_native_shallow_root_patch_matches_git() {
    let env = TestEnvironment::default();
    let (_, commits) = setup_dated(&env, "sha1", Some("1"));
    let work = env.work_dir("repo");
    let id = commits[3].to_string();
    let git = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(work.git_dir())
        .args(["show", "--format=", "--name-status", &id])
        .output()
        .unwrap();
    assert!(git.status.success());
    let kk = work.run_jj(["show", "-T", "", "--summary", &id]).success();
    assert_eq!(
        kk.stdout.raw().split_whitespace().collect::<Vec<_>>(),
        std::str::from_utf8(&git.stdout)
            .unwrap()
            .split_whitespace()
            .collect::<Vec<_>>(),
    );
}

#[test]
fn test_shallow_preserves_an_old_tag_without_keeping_its_parent() {
    let env = TestEnvironment::default();
    let (remote, commits) = setup_dated(&env, "sha1", None);
    let work = env.work_dir("repo");
    set_ref(&remote, "refs/tags/older", commits[1]);
    work.run_jj(["fetch", "--tag", "older"]).success();
    work.run_jj(["shallow"]).success();
    assert_eq!(dated_history(&work), "day 30\n");
    assert_eq!(
        target(&work, &commits[1].to_string()),
        commits[1].to_string()
    );
    let backing = git::open(work.git_dir());
    assert!(backing.find_commit(commits[0]).is_err());
    assert!(backing.find_commit(commits[2]).is_err());
}

#[test_case("2001-01-20T12:00:00Z")]
#[test_case("14 days ago")]
fn test_shallow_before_keeps_the_cutoff_commit(before: &str) {
    let env = TestEnvironment::default();
    let (_, commits) = setup_dated(&env, "sha1", None);
    let work = env.work_dir("repo");
    let before_metadata = metadata_files(&work.root().join(".kk"));
    work.run_jj_with(|command| {
        command
            .args(["shallow", "--before", before, "-n"])
            .env("KK_TIMESTAMP", "2001-02-03T12:00:00Z")
    })
    .success();
    assert_eq!(metadata_files(&work.root().join(".kk")), before_metadata);
    work.run_jj_with(|command| {
        command
            .args(["shallow", "--before", before])
            .env("KK_TIMESTAMP", "2001-02-03T12:00:00Z")
    })
    .success();
    assert_eq!(dated_history(&work), "day 30\nday 20\n");
    let backing = git::open(work.git_dir());
    assert!(backing.find_commit(commits[1]).is_err());
    assert!(backing.find_commit(commits[2]).is_ok());
}

#[test]
fn test_dated_shallow_recovery_stops_after_journal() {
    let env = TestEnvironment::default();
    let (_, commits) = setup_dated(&env, "sha1", None);
    let work = env.work_dir("repo");
    let failed = work.run_jj([
        "--config=git.executable-path='missing-git-binary'",
        "shallow",
        "--before",
        "2001-01-20",
    ]);
    assert!(!failed.status.success());
    work.run_jj(["shallow"]).success();
    let git = git::open(work.git_dir());
    assert!(git.find_commit(commits[1]).is_err());
    assert!(git.find_commit(commits[2]).is_ok());
}

#[test_case("sha1", false)]
#[test_case("sha256", false)]
#[test_case("sha1", true)]
#[test_case("sha256", true)]
fn test_fetch_unshallow_since_only_extends_history(object_hash: &str, collected: bool) {
    let env = TestEnvironment::default();
    let (_, commits) = setup_dated(&env, object_hash, (!collected).then_some("1"));
    let work = env.work_dir("repo");
    if collected {
        work.run_jj(["shallow"]).success();
    }
    let before = current(&work);
    work.write_file("file", "keep local edits");
    work.run_jj(["fetch", "--unshallow", "--since", "2001-01-20T12:00:00Z"])
        .success();
    assert_eq!(dated_history(&work), "day 30\nday 20\n");
    assert!(git::open(work.git_dir()).find_commit(commits[1]).is_err());
    assert!(git::open(work.git_dir()).find_commit(commits[2]).is_ok());
    work.run_jj(["fetch", "--unshallow", "--since", "2001-01-29"])
        .success();
    assert_eq!(dated_history(&work), "day 30\nday 20\n");
    work.run_jj(["fetch", "--unshallow", "--since", "2001-01-10T12:00:00Z"])
        .success();
    assert_eq!(dated_history(&work), "day 30\nday 20\nday 10\n");
    work.run_jj(["fetch", "--unshallow"]).success();
    assert_eq!(dated_history(&work), "day 30\nday 20\nday 10\nday 1\n");
    // Normal fetch snapshots local edits, but restoration never replaces them.
    assert_eq!(target(&work, "@-"), commits[3].to_string());
    assert_ne!(current(&work), before);
    assert_eq!(
        fs::read(work.root().join("file")).unwrap(),
        b"keep local edits"
    );
}

#[test]
fn test_history_date_arguments_reject_invalid_input_without_changes() {
    let env = TestEnvironment::default();
    setup_dated(&env, "sha1", Some("1"));
    let work = env.work_dir("repo");
    let before = metadata_files(&work.root().join(".kk"));
    for args in [
        vec!["shallow", "--before", "not-a-date"],
        vec!["fetch", "--unshallow", "--since", "not-a-date"],
        vec!["fetch", "--since", "2001-01-01"],
    ] {
        let result = work.run_jj(args);
        assert!(!result.status.success(), "{result}");
        assert_eq!(metadata_files(&work.root().join(".kk")), before);
    }
    let result = work.run_jj(["fetch", "--unshallow", "--since", "2002-01-01"]);
    assert!(!result.status.success(), "{result}");
    assert!(!work.root().join(".kk/repo/unshallow-journal").exists());
    assert_eq!(dated_history(&work), "day 30\n");
    work.run_jj(["status"]).success();
}

#[test]
fn test_fetch_unshallow_since_preserves_complete_history() {
    let env = TestEnvironment::default();
    setup_dated(&env, "sha1", None);
    let work = env.work_dir("repo");
    let before = dated_history(&work);
    work.run_jj(["fetch", "--unshallow", "--since", "2001-01-29"])
        .success();
    assert_eq!(dated_history(&work), before);
    assert!(!work.git_dir().join("shallow").exists());
}

#[test_case(false)]
#[test_case(true)]
fn test_fetch_unshallow_since_connects_a_new_merge_to_existing_parents(partial: bool) {
    let env = TestEnvironment::default();
    let (remote, commits) = setup_dated(&env, "sha1", partial.then_some("1"));
    let work = env.work_dir("repo");
    let tree = remote.find_commit(commits[3]).unwrap().tree().unwrap().id;
    let side = git::write_commit(&remote, "refs/heads/side", tree, "old side", &[commits[1]]);
    if !partial {
        work.run_jj(["fetch", "--branch", "side"]).success();
    }
    let original_parent = target(&work, "@-");
    let output = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(remote.path())
        .args([
            "commit-tree",
            &tree.to_string(),
            "-m",
            "new merge",
            "-p",
            &commits[3].to_string(),
            "-p",
            &side.to_string(),
        ])
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_AUTHOR_DATE", "2001-02-20T12:00:00Z")
        .env("GIT_COMMITTER_DATE", "2001-02-20T12:00:00Z")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let merge = gix::ObjectId::from_hex(output.stdout.trim_ascii()).unwrap();
    set_ref(&remote, "refs/heads/master", merge);
    work.run_jj([
        "fetch",
        "--unshallow",
        "--since",
        "2001-02-10",
        "-b",
        "master",
    ])
    .success();
    assert_eq!(target(&work, "master@origin"), merge.to_string());
    if partial {
        assert_eq!(target(&work, "parents(master@origin)"), original_parent);
        assert_eq!(target(&work, "@-"), original_parent);
        assert_eq!(work.read_file("file"), "dated");
        return;
    }
    let history = dated_history(&work);
    assert_eq!(history.lines().count(), 6, "{history}");
    assert!(history.contains("old side"), "{history}");
    assert!(!work.git_dir().join("shallow").exists());
}

#[test]
fn test_fetch_unshallow_since_retry_freezes_relative_time() {
    let env = TestEnvironment::default();
    let (remote, _) = setup_dated(&env, "sha1", Some("1"));
    let work = env.work_dir("repo");
    work.run_jj(["remote", "add", "zz-later", "../later"])
        .success();
    let args = [
        "fetch",
        "--unshallow",
        "--all-remotes",
        "--since",
        "14 days ago",
    ];
    let failed = work.run_jj_with(|command| {
        command
            .args(args)
            .env("KK_TIMESTAMP", "2001-02-03T12:00:00Z")
    });
    assert!(!failed.status.success(), "{failed}");
    let journal_path = work.root().join(".kk/repo/unshallow-journal");
    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    let cutoff = "2001-01-20T12:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_millisecond();
    assert_eq!(journal["since"], cutoff);
    let metadata = metadata_files(&work.root().join(".kk"));
    let mismatched = work.run_jj([
        "fetch",
        "--unshallow",
        "--all-remotes",
        "--since",
        "13 days ago",
    ]);
    assert!(!mismatched.status.success(), "{mismatched}");
    assert_eq!(metadata_files(&work.root().join(".kk")), metadata);
    let output = std::process::Command::new("git")
        .args(["clone", "--bare"])
        .arg(remote.path())
        .arg(env.env_root().join("later"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    work.run_jj_with(|command| {
        command
            .args(args)
            .env("KK_TIMESTAMP", "2001-02-20T12:00:00Z")
    })
    .success();
    assert_eq!(dated_history(&work), "day 30\nday 20\n");
    assert!(!journal_path.exists());
}

#[test]
fn test_fetch_unshallow_since_recovers_interrupted_shortening() {
    let env = TestEnvironment::default();
    let (_, commits) = setup_dated(&env, "sha1", Some("2"));
    let work = env.work_dir("repo");
    let before = current(&work);
    work.write_file("file", "unsnapshotted edit");
    let journal_path = work.root().join(".kk/repo/unshallow-journal");
    let since = "2001-01-29T00:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_millisecond();
    fs::write(
        &journal_path,
        serde_json::to_vec(&serde_json::json!({
            "args": {
                "branches": null, "tags": null, "tracked": false, "remotes": null,
                "all_remotes": false, "unshallow": true, "since": "2001-01-29"
            },
            "since": since,
            "baseline": { "heads": [before], "boundaries": [commits[2].to_string()] }
        }))
        .unwrap(),
    )
    .unwrap();
    let output = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(work.git_dir())
        .args([
            "fetch",
            "--shallow-since=2001-01-29",
            "--no-write-fetch-head",
            "origin",
        ])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    work.run_jj(["fetch", "--unshallow", "--since", "2001-01-29"])
        .success();
    assert_eq!(dated_history(&work), "day 30\nday 20\n");
    assert_eq!(
        fs::read(work.root().join("file")).unwrap(),
        b"unsnapshotted edit"
    );
    assert!(!journal_path.exists());
}

#[test]
fn test_shallow_exact_diffs_use_available_merge_bases() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();

    let remote = &fixture.remote;
    let base_tree = remote
        .find_commit(fixture.tip)
        .unwrap()
        .tree_id()
        .unwrap()
        .detach();
    let left = git::write_commit(remote, "refs/heads/left", base_tree, "left", &[fixture.tip]);
    let right = git::write_commit(
        remote,
        "refs/heads/right",
        base_tree,
        "right",
        &[fixture.tip],
    );
    let merged = git::add_commit(
        remote,
        "refs/heads/merged",
        "file",
        b"resolved line\n",
        "merged",
        &[left, right],
    );
    let other_merge = git::write_commit(
        remote,
        "refs/heads/other-merge",
        merged.tree_id,
        "other merge",
        &[right, left],
    );
    let criss_cross = git::write_commit(
        remote,
        "refs/heads/criss-cross",
        merged.tree_id,
        "criss cross",
        &[merged.commit_id, other_merge],
    );
    for id in [left, right, merged.commit_id, other_merge, criss_cross] {
        work.run_jj(["fetch", "--commit", &id.to_string()])
            .success();
    }
    assert!(
        git::open(work.git_dir())
            .find_commit(fixture.boundary)
            .is_err()
    );

    let changed = r#"files(file:"file")"#;
    let added = r#"diff_lines_added(substring:"resolved line", file:"file")"#;
    let removed = r#"diff_lines_removed(substring:"retained payload", file:"file")"#;
    let lines = r#"diff_lines(substring:"resolved line", file:"file")"#;
    for filter in [changed, added, removed, lines] {
        assert_eq!(
            target(&work, &format!("{} & {filter}", merged.commit_id)),
            merged.commit_id.to_string()
        );
    }
    assert_eq!(
        target(&work, &format!("{} & empty()", merged.commit_id)),
        ""
    );
    assert_eq!(
        target(&work, &format!("{other_merge} & {changed}")),
        other_merge.to_string()
    );
    work.run_jj(["show", "-r", &criss_cross.to_string(), "--name-only"])
        .success();
    work.run_jj(["debug", "index-changed-paths", "-n", "4"])
        .success();
    let index_before = work.run_jj(["debug", "index"]).success();
    let index_error = work.run_jj(["debug", "index-changed-paths"]);
    assert!(!index_error.status.success());
    let message = index_error.stderr.raw();
    assert!(
        message.contains(&format!(
            "Commit {} has missing parent history. Fetch missing parent {} first.",
            fixture.tip, fixture.boundary
        )),
        "{message}"
    );
    let index_after = work.run_jj(["debug", "index"]).success();
    assert_eq!(index_after.stdout.raw(), index_before.stdout.raw());
    assert_eq!(
        target(&work, &format!("{} & {changed}", merged.commit_id)),
        merged.commit_id.to_string()
    );
    assert_eq!(
        target(&work, &format!("{criss_cross} & empty()")),
        criss_cross.to_string()
    );

    let boundary = fixture.tip.to_string();
    for filter in [changed, added, removed, lines, "empty()"] {
        assert_eq!(target(&work, &format!("{boundary} & {filter}")), "");
    }
    work.run_jj(["diff", "-r", &boundary, "--name-only"])
        .success();
    work.run_jj([
        "diff",
        "--from",
        &boundary,
        "--to",
        &merged.commit_id.to_string(),
    ])
    .success();

    let annotation = work
        .run_jj([
            "file",
            "annotate",
            "-r",
            &left.to_string(),
            "-T",
            "if(commit, commit.commit_id(), 'unknown') ++ if(original_line_number, ' has line')",
            "file",
        ])
        .success();
    assert_eq!(annotation.stdout.raw(), "unknown");
    assert_eq!(target(&work, "root() & empty()"), "0".repeat(40));
}

#[test]
fn test_shallow_search_skips_merges_with_unknown_bases() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();

    let remote = &fixture.remote;
    let left = git::add_commit(
        remote,
        "refs/heads/left",
        "file",
        b"left\n",
        "left",
        &[fixture.discarded],
    );
    let right = git::add_commit(
        remote,
        "refs/heads/right",
        "file",
        b"right\n",
        "right",
        &[fixture.discarded],
    );
    let merge = git::add_commit(
        remote,
        "refs/heads/merged",
        "file",
        b"resolved\n",
        "merge",
        &[left.commit_id, right.commit_id],
    );
    for id in [left.commit_id, right.commit_id, merge.commit_id] {
        work.run_jj(["fetch", "--commit", &id.to_string()])
            .success();
    }
    let id = merge.commit_id.to_string();
    let empty = ["log", "-G", "-r", &id, "-T", "empty"];
    let first = work.run_jj(empty).success();
    let message = first.stdout.raw();
    let hint = format!("Fetch missing parent {} first.", fixture.discarded);
    assert!(message.contains(&hint), "{message}");
    assert_eq!(work.run_jj(empty).success().stdout.raw(), message);

    let files = r#"files(file:"file")"#;
    let lines = r#"diff_lines_added(substring:"resolved", file:"file")"#;
    for filter in [files, lines, "empty()"] {
        assert_eq!(target(&work, &format!("{id} & {filter}")), "");
    }
    let exact = work.run_jj(["show", "-r", &id]);
    assert!(!exact.status.success());
    assert!(exact.stderr.raw().contains(&hint));
    assert_eq!(
        work.run_jj(["log", "-G", "-r", &id, "-T", "empty_status"])
            .success()
            .stdout
            .raw(),
        "unknown"
    );
    assert_eq!(
        target(&work, &format!("({id} | @) & empty()")),
        current(&work)
    );

    work.run_jj(["fetch", "--commit", &fixture.discarded.to_string()])
        .success();
    assert_eq!(target(&work, &format!("{id} & {files}")), id);
    assert_eq!(target(&work, &format!("{id} & {lines}")), id);
    assert_eq!(target(&work, &format!("{id} & empty()")), "");
    work.run_jj(["show", "-r", &id, "--name-only"]).success();
}

#[test]
fn test_rebase_range_rejects_missing_selected_object() {
    let env = TestEnvironment::default();
    setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["describe", "-m", "local"]).success();
    let missing = current(&work);
    work.run_jj(["new", "-m", "child"]).success();
    let head = current(&work);
    let operation = work.current_operation_id();
    let object = work
        .git_dir()
        .join("objects")
        .join(&missing[..2])
        .join(&missing[2..]);
    let bytes = fs::read(&object).unwrap();
    fs::remove_file(&object).unwrap();
    let result = work.run_jj([
        "--ignore-working-copy",
        "rebase",
        "-r",
        &format!("{missing}::"),
        "-o",
        "root()",
    ]);
    fs::write(object, bytes).unwrap();
    assert!(!result.status.success());
    let message = result.stderr.raw();
    assert!(message.contains(&missing), "{message}");
    assert_eq!(work.current_operation_id(), operation);
    assert_eq!(current(&work), head);
    assert_eq!(target(&work, "@-"), missing);
}

#[test]
fn test_partial_fetch_reconnects_merge_parents_independently() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let p = git::add_commit(
        &fixture.remote,
        "refs/heads/p",
        "p",
        b"p",
        "p",
        &[fixture.discarded],
    );
    let q = git::add_commit(
        &fixture.remote,
        "refs/heads/q",
        "q",
        b"q",
        "q",
        &[fixture.discarded],
    );
    let m = git::add_commit(
        &fixture.remote,
        "refs/heads/m",
        "m",
        b"m",
        "m",
        &[p.commit_id, q.commit_id],
    );
    work.write_file("unsaved", "preserved");
    let before = target(&work, "@");
    work.run_jj(["fetch", "-b", "m", "--snapshot"]).success();
    assert_eq!(target(&work, "m@origin"), m.commit_id.to_string());
    assert_eq!(target(&work, "@"), before);
    assert_eq!(work.read_file("unsaved"), "preserved");
    assert_eq!(
        target(&work, &format!("parents({})", m.commit_id)),
        "0".repeat(40)
    );
    let operation = work.current_operation_id();
    let merge_id = m.commit_id.to_string();
    let check_rebase = |expected: &str| {
        let operation = work.current_operation_id();
        let result = work.run_jj([
            "--ignore-working-copy",
            "rebase",
            "--ignore-immutable",
            "-r",
            &format!("@ | {merge_id}"),
            "-o",
            "root()",
        ]);
        assert!(!result.status.success());
        let message = result.stderr.raw();
        assert!(message.contains(expected), "{message}");
        assert_eq!(work.current_operation_id(), operation);
        assert_eq!(target(&work, "m@origin"), merge_id);
        assert_eq!(current(&work), before);
        assert_eq!(work.read_file("unsaved"), "preserved");
    };
    let show = ["--ignore-working-copy", "show", "-r", &merge_id];
    let missing_both = work.run_jj(show);
    assert!(!missing_both.status.success());
    let message = missing_both.stderr.raw();
    assert!(
        message.contains(&format!(
            "Commit {merge_id} has missing parent history. Fetch missing parents {}, {} first.",
            p.commit_id, q.commit_id
        )),
        "{message}"
    );
    check_rebase(message.trim());
    assert_eq!(work.current_operation_id(), operation);
    assert_eq!(target(&work, "m@origin"), merge_id);
    assert_eq!(current(&work), before);
    assert_eq!(work.read_file("unsaved"), "preserved");

    work.run_jj(["fetch", "--commit", &q.commit_id.to_string()])
        .success();
    assert_eq!(
        target(&work, &format!("parents({})", m.commit_id)),
        q.commit_id.to_string()
    );
    assert_eq!(target(&work, &format!("first_parent({})", m.commit_id)), "");
    assert_eq!(
        target(&work, &format!("first_ancestors({})", m.commit_id)),
        m.commit_id.to_string()
    );
    assert_eq!(
        target(&work, &format!("{} & merges()", m.commit_id)),
        m.commit_id.to_string()
    );
    let raw = git::open(work.git_dir())
        .find_commit(m.commit_id)
        .unwrap()
        .parent_ids()
        .map(|id| id.to_string())
        .collect::<Vec<_>>();
    assert_eq!(raw, vec![p.commit_id.to_string(), q.commit_id.to_string()]);
    let incomplete = work.run_jj(show);
    assert!(!incomplete.status.success());
    let message = incomplete.stderr.raw();
    assert!(
        message.contains(&format!(
            "Commit {merge_id} has missing parent history. Fetch missing parent {} first.",
            p.commit_id
        )),
        "{message}"
    );
    check_rebase(message.trim());
    let graph = work.run_jj(["log", "-r", &m.commit_id.to_string(), "-T", "commit_id"]);
    graph.success();
    work.run_jj(["util", "gc"]).success();
    assert!(git::open(work.git_dir()).find_commit(q.commit_id).is_ok());
    assert!(git::open(work.git_dir()).find_commit(p.commit_id).is_err());
    work.run_jj(["fetch", "--commit", &p.commit_id.to_string()])
        .success();
    let parents = work
        .run_jj([
            "log",
            "--no-graph",
            "-r",
            &format!("parents({})", m.commit_id),
            "-T",
            "commit_id ++ '\n'",
        ])
        .success()
        .stdout
        .raw()
        .to_owned();
    assert!(parents.contains(&p.commit_id.to_string()));
    assert!(parents.contains(&q.commit_id.to_string()));
    assert!(
        git::open(work.git_dir())
            .find_commit(fixture.discarded)
            .is_err()
    );
    work.run_jj(["bookmark", "track", "m@origin"]).success();
    let operation = work.current_operation_id();
    let failed = work.run_jj(["shallow"]);
    assert!(!failed.status.success());
    assert!(
        failed
            .stderr
            .raw()
            .contains("Deepen the source history first")
    );
    assert_eq!(operation, work.current_operation_id());
    assert!(git::open(work.git_dir()).find_commit(p.commit_id).is_ok());
    assert!(git::open(work.git_dir()).find_commit(q.commit_id).is_ok());

    work.run_jj(["fetch", "--commit", &fixture.discarded.to_string()])
        .success();
    let args = ["show", "-T", "", "--git", &m.commit_id.to_string()];
    let expected = work.run_jj(args).success();
    work.run_jj(["shallow"]).success();
    assert!(git::open(work.git_dir()).find_commit(p.commit_id).is_err());
    assert!(git::open(work.git_dir()).find_commit(q.commit_id).is_err());
    assert_eq!(target(&work, "m@origin"), m.commit_id.to_string());
    assert_eq!(
        work.run_jj(args).success().stdout.raw(),
        expected.stdout.raw()
    );
}

#[test]
fn test_partial_fetch_depth_unions_history_and_restores_discarded_target() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    work.run_jj(["fetch", "--commit", &fixture.discarded.to_string()])
        .success();
    assert!(
        git::open(work.git_dir())
            .find_commit(fixture.discarded)
            .is_ok()
    );
    work.run_jj(["fetch", "-b", "master", "--depth", "3"])
        .success();
    assert!(
        git::open(work.git_dir())
            .find_commit(fixture.boundary)
            .is_ok()
    );
    work.run_jj(["fetch", "-b", "master", "--snapshot"])
        .success();
    assert!(
        git::open(work.git_dir())
            .find_commit(fixture.boundary)
            .is_ok()
    );
    assert_eq!(
        fs::read_to_string(work.root().join(".kk/repo/store/type")).unwrap(),
        jj_lib::git_backend::GitBackend::MANAGED_NAME
    );
}

#[test]
fn test_partial_fetch_rejects_invalid_selection_without_publication() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let before = metadata_files(&work.root().join(".kk/repo/store"));
    let repo = work.root().join(".kk/repo");
    let state = serde_json::to_value(history_state(&repo)).unwrap();
    let op = work.current_operation_id();
    for args in [
        vec!["fetch", "--snapshot"],
        vec!["fetch", "-b", "*", "--snapshot"],
        vec!["fetch", "-b", "master | some-*", "--snapshot"],
        vec![
            "--no-integrate-operation",
            "fetch",
            "-b",
            "master",
            "--snapshot",
        ],
        vec!["fetch", "--commit", "bad"],
        vec![
            "fetch",
            "--commit",
            "0000000000000000000000000000000000000000",
        ],
        vec!["fetch", "-b", "master", "--depth", "0"],
        vec!["fetch", "-b", "master", "--snapshot", "--unshallow"],
    ] {
        assert!(!work.run_jj(args).status.success());
    }
    assert_eq!(work.current_operation_id(), op);
    assert_eq!(serde_json::to_value(history_state(&repo)).unwrap(), state);
    assert!(!repo.join(jj_lib::bundle::snapshot::JOURNAL).exists());
    assert!(jj_lib::metadata::MetadataStore::inspect_preparation(&repo.join("metadata.db")).unwrap().is_none());
    assert_eq!(metadata_files(&work.root().join(".kk/repo/store")), before);
    assert_eq!(target(&work, "master@origin"), fixture.tip.to_string());
}

#[test]
fn test_partial_fetch_recovery_requires_the_same_selection() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    work.run_jj(["fetch", "-b", "master", "--snapshot"])
        .success();
    let state = serde_json::to_value(history_state(&work.root().join(".kk/repo"))).unwrap();
    let journal = serde_json::json!({
        "commits": [fixture.tip.to_string()],
        "boundaries": state["graph"]["missing"].as_object().unwrap().keys().collect::<Vec<_>>(),
        "payloads": 0, "reindex": true, "state": state,
        "fetch_request": {"branches": ["master"], "tags": null, "tracked": false,
            "remotes": null, "all_remotes": false, "unshallow": false, "since": null,
            "snapshot": true, "commits": [], "depth": null}
    });
    let path = work.root().join(".kk/repo/bundle-import-journal");
    fs::write(&path, serde_json::to_vec(&journal).unwrap()).unwrap();
    assert!(
        !work
            .run_jj(["fetch", "--commit", &fixture.tip.to_string()])
            .status
            .success()
    );
    assert!(path.exists());
    let wrong = work.run_jj(["bundle", "apply", "missing.kkbundle"]);
    assert!(!wrong.status.success());
    assert!(path.exists());
    work.run_jj(["fetch", "-b", "master", "--snapshot"])
        .success();
    assert!(!path.exists());
}

#[test]
fn test_partial_history_missing_state_fails_closed() {
    let env = TestEnvironment::default();
    setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["fetch", "-b", "master", "--snapshot"])
        .success();
    {
        use jj_lib::metadata::{MetadataStore, ROOT};
        let metadata =
            MetadataStore::load(&work.root().join(".kk/repo/metadata.db"), true).unwrap();
        let owner = metadata.session().unwrap();
        owner.begin().unwrap();
        owner
            .scope(ROOT, ROOT)
            .set_record("history", b"state", None)
            .unwrap();
        owner.commit().unwrap();
    }
    let result = work.run_jj(["status"]);
    assert!(!result.status.success());
    assert!(
        result
            .stderr
            .raw()
            .contains("Partial history state is missing")
    );
}

#[test]
fn test_partial_fetch_resolves_relative_config_includes_at_source() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    let config = work.git_dir().join("config");
    let mut contents = fs::read_to_string(&config).unwrap();
    contents.push_str("\n[include]\npath = extra.conf\n");
    fs::write(&config, contents).unwrap();
    fs::write(
        work.git_dir().join("extra.conf"),
        format!(
            "[remote \"included\"]\nurl = {}\n",
            fixture.remote.path().display()
        ),
    )
    .unwrap();
    work.run_jj(["fetch", "--remote", "included", "-b", "master", "--snapshot"])
        .success();
    assert_eq!(target(&work, "master@included"), fixture.tip.to_string());
}

#[test]
fn test_shallow_rebuilds_missing_index_without_restoring_pruned_history() {
    let env = TestEnvironment::default();
    let fixture = setup(&env);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let expected = current(&work);
    let index = work.root().join(".kk/repo/index");
    for name in ["segments", "op_links", "changed_paths"] {
        fs::remove_dir_all(index.join(name)).unwrap();
    }
    assert_eq!(current(&work), expected);
    assert!(index.join("segments").is_dir());
    work.run_jj(["status"]).success();
    assert_eq!(current(&work), expected);
    let git = gix::open(work.git_dir()).unwrap();
    assert!(git.find_object(fixture.discarded).is_err());
}

#[test]
fn test_legacy_discarded_layout_upgrade_is_atomic_and_readonly_safe() {
    use jj_lib::metadata::{MetadataStore, ROOT};
    let env = TestEnvironment::default();
    let _fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    let repository = work.root().join(".kk/repo");
    let before = current(&work);
    let database = MetadataStore::load(&repository.join("metadata.db"), true).unwrap();
    let owner = database.session().unwrap();
    owner.begin().unwrap();
    let original =
        serde_json::to_vec(&serde_json::json!({"discarded":vec!["a".repeat(40);4096]})).unwrap();
    owner
        .scope(ROOT, ROOT)
        .set_record("history", b"layout", None)
        .unwrap();
    owner
        .scope(ROOT, ROOT)
        .set_record("history", b"state", Some(original.clone()))
        .unwrap();
    owner.commit().unwrap();
    let failed = work.run_jj(["--ignore-working-copy", "log", "--no-graph", "-r", "@"]);
    assert!(!failed.status.success());
    assert!(failed.stderr.raw().contains("kk status"));
    assert_eq!(
        database
            .snapshot()
            .unwrap()
            .record(ROOT, ROOT, "history", b"state")
            .unwrap(),
        Some(original)
    );
    work.run_jj(["status"]).success();
    assert_eq!(current(&work), before);
    let state = database
        .snapshot()
        .unwrap()
        .record(ROOT, ROOT, "history", b"state")
        .unwrap()
        .unwrap();
    assert_eq!(state, b"{}");
    work.run_jj(["--ignore-working-copy", "log", "--no-graph", "-r", "@"])
        .success();
}

fn paused_fetch(env: &TestEnvironment, args: &[&str]) -> std::process::Child {
    use std::process::Stdio;
    use std::time::Duration;
    use std::time::Instant;

    let wrapper = crate::common::test_binary!("fake-git");
    let mut command = env.new_jj_process();
    command.current_dir(env.work_dir("repo").root());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
    }
    let mut child = command
        .env("KK_TEST_FETCH_GATE", env.env_root())
        .arg(format!(
            "--config=git.executable-path={}",
            crate::common::to_toml_value(wrapper.to_str().unwrap())
        ))
        .arg("fetch")
        .args(args)
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    while !env.env_root().join("ready").exists() {
        if child.try_wait().unwrap().is_some() || Instant::now() >= deadline {
            drop(child.kill());
            panic!(
                "fetch never paused: {:?}",
                child.wait_with_output().unwrap()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }

    child
}

#[test_case(true)]
#[test_case(false)]
fn fetch_progress_before_publication(snapshot: bool) {
    let mut env = TestEnvironment::default();
    env.add_env_var("COLUMNS", "20");
    let fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    git::add_commit(
        &fixture.remote,
        "refs/heads/topic",
        "f",
        b"remote",
        "topic",
        &[fixture.tip],
    );
    let mut args = vec!["--branch", "topic"];
    if snapshot {
        args.push("--snapshot");
    }
    fs::write(env.env_root().join("meter"), []).unwrap();
    let mut live = crate::common::LiveCommand::new(paused_fetch(&env, &args));
    let reported = live.wait_for("50% 2/4 objects 2 KiB | 1 KiB/s");
    let reference = git::open(work.git_dir())
        .try_find_reference("refs/remotes/origin/topic")
        .map(|reference| reference.is_some());
    fs::write(env.env_root().join("resume"), []).unwrap();
    let stderr = live.finish();
    assert!(reported, "{stderr}");
    assert!(!reference.unwrap());
    assert!(!stderr.contains(['\r', '\x1b']));
    assert!(!stderr.contains("git: Receiving objects:"), "{stderr}");
    assert!(!stderr.contains("remote: Counting objects:"), "{stderr}");
}

#[test_case("ordinary")]
#[test_case("ignored")]
#[test_case("depth")]
#[test_case("snapshot")]
#[test_case("commit")]
#[test_case("partial")]
fn fetch_concurrency_preserves_rebase(mode: &str) {
    let env = TestEnvironment::default();
    let fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    if mode == "partial" {
        work.run_jj(["shallow"]).success();
    }
    let new = git::add_commit(
        &fixture.remote,
        "refs/heads/topic",
        "f",
        b"remote",
        "topic",
        &[fixture.tip],
    );
    let id = new.commit_id.to_string();
    let args = match mode {
        "ignored" => vec![
            "--ignore-working-copy",
            "--remote",
            "origin",
            "--branch",
            "topic",
        ],
        "depth" => vec!["--branch", "topic", "--depth", "1"],
        "snapshot" => vec!["--branch", "topic", "--snapshot"],
        "commit" => vec!["--commit", &id],
        _ => vec!["--branch", "topic"],
    };
    work.run_jj(["describe", "-m", "local base"]).success();
    work.run_jj(["new", "-m", "local"]).success();
    let before = current(&work);
    let mut child = paused_fetch(&env, &args);
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(work.root().join(".kk/repo/maintenance.lock"))
        .unwrap();
    if let Err(error) = lock.try_lock_shared() {
        fs::write(env.env_root().join("resume"), []).unwrap();
        child.wait().unwrap();
        panic!("exclusive maintenance during transfer: {error}");
    }
    lock.unlock().unwrap();
    if matches!(mode, "ordinary" | "ignored" | "partial") {
        assert!(matches!(
            lock.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
    } else {
        lock.try_lock().unwrap();
        lock.unlock().unwrap();
    }
    assert!(
        git::open(work.git_dir())
            .try_find_reference("refs/remotes/origin/topic")
            .unwrap()
            .is_none()
    );
    work.run_jj(["log", "-r", "@"]).success();
    work.run_jj(["status"]).success();
    work.run_jj(["rebase", "-r", "@", "-o", "master@origin"])
        .success();
    let rebased = current(&work);
    assert_ne!(before, rebased);
    work.write_file("unsaved", "keep");
    fs::write(env.env_root().join("resume"), []).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(current(&work), rebased);
    assert_eq!(target(&work, "@-"), fixture.tip.to_string());
    assert_eq!(work.read_file("unsaved"), "keep");
    if mode == "commit" {
        assert_eq!(target(&work, &id), id);
    } else {
        assert_eq!(target(&work, "topic@origin"), id);
    }
}

#[test_case(false, "same")]
#[test_case(true, "same")]
#[test_case(false, "other")]
#[test_case(true, "other")]
#[test_case(false, "url")]
#[test_case(true, "url")]
#[test_case(false, "failure")]
#[test_case(true, "failure")]
fn fetch_concurrency_checks_publication(finite: bool, concurrent: &str) {
    let env = TestEnvironment::default();
    let fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    let first = git::add_commit(
        &fixture.remote,
        "refs/heads/topic",
        "f",
        b"first",
        "first",
        &[fixture.tip],
    );
    let mut args = vec!["--branch", "topic"];
    if finite {
        args.push("--snapshot");
    }
    let child = paused_fetch(&env, &args);
    let git = git::open(work.git_dir());
    assert!(git.find_object(first.commit_id).is_err());
    let before = current(&work);
    let branch = if concurrent == "same" {
        "topic"
    } else {
        "other"
    };
    let second = git::add_commit(
        &fixture.remote,
        "refs/heads/other",
        "f",
        b"second",
        "second",
        &[fixture.tip],
    );
    if concurrent == "same" {
        set_ref(&fixture.remote, "refs/heads/topic", second.commit_id);
    }
    match concurrent {
        "same" | "other" => {
            work.run_jj(["fetch", "--branch", branch]).success();
        }
        "url" => {
            work.run_jj(["remote", "set-url", "origin", "different"])
                .success();
        }
        "failure" => {
            fs::write(env.env_root().join("fail"), []).unwrap();
        }
        _ => unreachable!(),
    }
    fs::write(env.env_root().join("resume"), []).unwrap();
    let output = child.wait_with_output().unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.success(), concurrent == "other", "{error}");
    if matches!(concurrent, "same" | "url") {
        assert!(error.contains("changed during fetch"), "{error}");
    }
    if matches!(concurrent, "same" | "other") {
        assert_eq!(
            target(&work, &format!("{branch}@origin")),
            second.commit_id.to_string()
        );
    }
    if concurrent == "other" {
        assert_eq!(target(&work, "topic@origin"), first.commit_id.to_string());
    } else {
        assert!(
            git::open(work.git_dir())
                .find_object(first.commit_id)
                .is_err()
        );
    }
    assert_eq!(current(&work), before);
    assert!(!work.root().join(".kk/repo/bundle-import-journal").exists());
    assert!(fs::read_dir(work.git_dir()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("fetch-")
    }));
    work.run_jj(["status"]).success();
}

#[test]
fn explicit_unshallow_keeps_exclusive_maintenance_during_fetch() {
    let env = TestEnvironment::default();
    let _fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    work.run_jj(["shallow"]).success();
    let child = paused_fetch(&env, &["--unshallow"]);
    let lock = fs::File::open(work.root().join(".kk/repo/maintenance.lock")).unwrap();
    assert!(matches!(
        lock.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    fs::write(env.env_root().join("resume"), []).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    lock.try_lock_shared().unwrap();
}

#[cfg(unix)]
#[test_case(false)]
#[test_case(true)]
fn interrupt_fetch_removes_private_download(finite: bool) {
    use nix::sys::signal::Signal;
    use nix::sys::signal::killpg;
    use nix::unistd::Pid;

    let env = TestEnvironment::default();
    let fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    let new = git::add_commit(
        &fixture.remote,
        "refs/heads/topic",
        "f",
        b"topic",
        "topic",
        &[fixture.tip],
    );
    let mut args = vec!["--branch", "topic"];
    if finite {
        args.push("--depth=1");
    }
    let child = paused_fetch(&env, &args);
    let path = PathBuf::from(fs::read_to_string(env.env_root().join("staging")).unwrap());
    assert_ne!(path, work.git_dir());
    assert!(path.join("config").exists());
    killpg(
        Pid::from_raw(child.id().try_into().unwrap()),
        Signal::SIGINT,
    )
    .unwrap();
    assert!(!child.wait_with_output().unwrap().status.success());

    assert!(!path.exists(), "staging directory survived SIGINT");
    let git = git::open(work.git_dir());
    assert!(git.find_object(new.commit_id).is_err());
    assert!(
        git.try_find_reference("refs/remotes/origin/topic")
            .unwrap()
            .is_none()
    );
    work.run_jj(["fetch", "--branch", "topic"]).success();
    assert_eq!(target(&work, "topic@origin"), new.commit_id.to_string());
}

#[test]
fn fetch_restores_obstructing_branch_when_update_fails() {
    let env = TestEnvironment::default();
    let fixture = setup_format(&env, true);
    let work = env.work_dir("repo");
    let name = "refs/heads/topic";
    set_ref(&fixture.remote, name, fixture.tip);
    work.run_jj(["fetch", "--branch", "topic"]).success();
    fixture
        .remote
        .find_reference(name)
        .unwrap()
        .delete()
        .unwrap();
    set_ref(&fixture.remote, "refs/heads/topic/sub", fixture.tip);

    let child = paused_fetch(&env, &["--remote", "origin"]);
    fs::write(env.env_root().join("reject-second-update"), []).unwrap();
    fs::write(env.env_root().join("resume"), []).unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains("rejected update after pruning"),
        "{stderr}"
    );
    let git = git::open(work.git_dir());
    assert_eq!(
        git.find_reference("refs/remotes/origin/topic")
            .unwrap()
            .id()
            .detach(),
        fixture.tip
    );
    assert_eq!(target(&work, "topic@origin"), fixture.tip.to_string());
    work.run_jj(["fetch"]).success();
    assert_eq!(target(&work, "topic/sub@origin"), fixture.tip.to_string());
}
