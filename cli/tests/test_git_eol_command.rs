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

use std::fs;

use testutils::TestResult;

use crate::common::TestEnvironment;

#[test]
fn test_git_eol_configuration_attributes_and_override() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let backing = work.git_dir();
    let config = backing.join("config");
    let mut contents = fs::read_to_string(&config)?;
    contents.push_str("\n[core]\nautocrlf=invalid\neol=invalid\n");
    fs::write(config, contents)?;
    work.write_file("file.txt", "a\r\n");
    assert_eq!(
        work.run_jj(["file", "show", "file.txt"])
            .success()
            .stdout
            .raw(),
        "a\r\n"
    );
    work.write_file(".gitattributes", "file.txt -text\n");
    assert_eq!(
        work.run_jj(["file", "show", "file.txt"])
            .success()
            .stdout
            .raw(),
        "a\r\n"
    );
    work.write_file(".gitattributes", "file.txt text eol=lf\n");
    assert_eq!(
        work.run_jj(["file", "show", "file.txt"])
            .success()
            .stdout
            .raw(),
        "a\n"
    );
    assert_eq!(fs::read(work.root().join("file.txt"))?, b"a\r\n");
    assert_eq!(
        work.run_jj([
            "--config",
            "working-copy.eol-conversion=\"none\"",
            "file",
            "show",
            "file.txt"
        ])
        .success()
        .stdout
        .raw(),
        "a\r\n"
    );
    Ok(())
}

#[test]
fn test_git_eol_relative_attributes_from_outside_workspace() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let backing = work.git_dir();
    let config = backing.join("config");
    let mut contents = fs::read_to_string(&config)?;
    contents.push_str("\n[core]\nattributesFile=attributes.rules\n");
    fs::write(config, contents)?;
    work.write_file("attributes.rules", "file.txt text\n");
    work.write_file("file.txt", "a\r\n");
    assert_eq!(
        env.run_jj_in(".", ["-R", "repo", "file", "show", "root:file.txt"])
            .success()
            .stdout
            .raw(),
        "a\r\n"
    );
    Ok(())
}

// Include file contents and modification times to catch both persisted operations
// and writes of unchanged metadata. Also record empty directories (e.g. LFS cache).
fn metadata_state(
    root: &std::path::Path,
) -> std::collections::BTreeMap<std::path::PathBuf, (std::time::SystemTime, Option<Vec<u8>>)> {
    fn visit(
        root: &std::path::Path,
        path: &std::path::Path,
        out: &mut std::collections::BTreeMap<
            std::path::PathBuf,
            (std::time::SystemTime, Option<Vec<u8>>),
        >,
    ) {
        use crate::common::owner_metadata::{database_for_file, database_state};
        if let Some(database) = database_for_file(path) {
            if path == database {
                out.insert(
                    path.strip_prefix(root).unwrap().to_owned(),
                    (std::time::UNIX_EPOCH, Some(database_state(path))),
                );
            }
            return;
        }
        let metadata = fs::metadata(path).unwrap();
        let bytes = metadata.is_file().then(|| fs::read(path).unwrap());
        // SQLite may create/remove coordination files in this directory on read.
        let modified =
            if metadata.is_dir() && database_for_file(&path.join("metadata.db")).is_some() {
                std::time::UNIX_EPOCH
            } else {
                metadata.modified().unwrap()
            };
        out.insert(
            path.strip_prefix(root).unwrap().to_owned(),
            (modified, bytes),
        );
        if metadata.is_dir() {
            for entry in fs::read_dir(path).unwrap() {
                visit(root, &entry.unwrap().path(), out);
            }
        }
    }
    let mut result = std::collections::BTreeMap::new();
    visit(root, root, &mut result);
    result
}

#[test]
fn test_eol_inspection_dirty_files_rules_and_config_sources() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.run_jj([
        "config",
        "set",
        "--repo",
        "working-copy.checkout-eol",
        "crlf",
    ])
    .success();
    work.write_file(".gitattributes", "file text eol=crlf\n");
    work.write_file("file", "a\r\n");
    work.run_jj(["status"]).success();
    work.write_file(".gitattributes", "file -text\n");
    work.write_file("file", "changed\r\nline\n");
    let before = metadata_state(&work.root().join(".kk"));
    let output = work.run_jj(["file", "list", "--eol", "file"]).success();
    let text = output.stdout.raw();
    assert!(
        text.contains("eol-conversion=\"attributes\" source=default"),
        "{text}"
    );
    assert!(text.contains("checkout-eol=\"crlf\" source="), "{text}");
    assert!(text.contains("config.toml"), "{text}");
    assert!(
        text.contains("recorded/lf working/mixed snapshot/preserve checkout/crlf\tfile"),
        "{text}"
    );
    assert!(
        text.contains("snapshot attributes: .gitattributes:1 -text"),
        "{text}"
    );
    assert!(text.contains("checkout attributes:"), "{text}");
    assert!(text.contains("eol=crlf"), "{text}");
    assert!(!text.contains("\t.gitattributes"), "{text}");
    assert_eq!(metadata_state(&work.root().join(".kk")), before);
    assert_eq!(
        fs::read(work.root().join("file")).unwrap(),
        b"changed\r\nline\n"
    );
    let output = work.run_jj(["file", "list", "--eol", "--template", "path"]);
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("cannot be used with"));
}

#[test]
fn test_eol_inspection_does_not_upgrade_owner_metadata() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let database = work.root().join(".kk/repo/metadata.db");
    {
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "ALTER TABLE metadata_records DROP COLUMN generation;
             DROP TABLE metadata_record_deletions; PRAGMA user_version=1;",
            )
            .unwrap();
    }
    let before = fs::read(&database).unwrap();
    let output = work.run_jj(["file", "list", "--eol"]);
    assert!(!output.status.success(), "{output}");
    assert!(
        output
            .stderr
            .raw()
            .contains("Cannot open read-only owner metadata"),
        "{output}"
    );
    assert_eq!(fs::read(&database).unwrap(), before);
}

#[test]
fn test_eol_inspection_historical_missing_and_stale() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitattributes", "* text eol=crlf\n");
    work.write_file("file", "a\r\n");
    work.write_file("missing", "no newline");
    work.run_jj(["new"]).success();
    work.write_file(".gitattributes", "* text eol=lf\n");
    work.run_jj(["status"]).success();
    fs::remove_file(work.root().join("missing"))?;
    // Move the recorded workspace commit without updating its working-copy metadata.
    work.run_jj(["--ignore-working-copy", "describe", "-m", "stale"])
        .success();
    let before = metadata_state(&work.root().join(".kk"));
    let output = work
        .run_jj([
            "--config",
            "snapshot.auto-update-stale=true",
            "file",
            "list",
            "--eol",
            "-r",
            "@-",
        ])
        .success();
    let text = output.stdout.raw();
    assert!(text.contains("snapshot/lf checkout/crlf\tfile"), "{text}");
    assert!(
        text.contains("recorded/none working/missing snapshot/unavailable(missing)"),
        "{text}"
    );
    assert_eq!(metadata_state(&work.root().join(".kk")), before);
    Ok(())
}

#[test]
fn test_eol_inspection_does_not_reconcile_operations() {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file("file", "a\r\n");
    work.run_jj(["status"]).success();
    let operation = work.current_operation_id();
    work.run_jj(["describe", "-m", "one"]).success();
    work.run_jj(["--at-operation", &operation, "describe", "-m", "two"])
        .success();
    let before = metadata_state(&work.root().join(".kk"));
    let output = work.run_jj(["file", "list", "--eol"]);
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("--at-operation"));
    assert_eq!(metadata_state(&work.root().join(".kk")), before);
    work.run_jj(["--at-operation", &operation, "file", "list", "--eol"])
        .success();
    assert_eq!(metadata_state(&work.root().join(".kk")), before);
}

#[test]
fn test_eol_inspection_lfs_does_not_create_cache() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitattributes", "file filter=lfs text eol=lf\n");
    work.write_file("file", "a\r\n");
    work.run_jj(["status"]).success();
    fs::remove_dir_all(work.git_dir().join("lfs"))?;
    let before = metadata_state(&work.root().join(".kk"));
    let output = work.run_jj(["file", "list", "--eol", "file"]).success();
    let text = output.stdout.raw();
    assert!(
        text.contains(
            "recorded/lf(lfs-pointer) working/crlf snapshot/preserve(lfs) checkout/preserve(lfs)"
        ),
        "{text}"
    );
    assert!(text.contains("filter=lfs"), "{text}");
    assert_eq!(metadata_state(&work.root().join(".kk")), before);
    Ok(())
}

#[test]
fn test_eol_global_settings_and_attributes_are_not_inherited_on_clone() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "source"]).success();
    let source = env.work_dir("source");
    source.write_file("file", "a\r\n");
    source.run_jj(["bookmark", "create", "main"]).success();
    // Clone using a real remote ref; the internal store has no local branch mirrors.
    let git_repo = gix::open(source.git_dir())?;
    let id = source
        .run_jj(["log", "--no-graph", "-r", "@", "-T", "commit_id"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    git_repo.reference(
        "refs/heads/main",
        gix::ObjectId::from_hex(id.as_bytes()).unwrap(),
        gix::refs::transaction::PreviousValue::Any,
        "test",
    )?;
    fs::write(source.git_dir().join("HEAD"), "ref: refs/heads/main\n")?;
    let global = env.env_root().join("global.gitconfig");
    let attributes = env.env_root().join("global.attributes");
    fs::write(&attributes, "* text eol=lf\n")?;
    fs::write(
        &global,
        format!(
            "[core]\nautocrlf=true\neol=lf\nattributesFile={}\n",
            attributes.display()
        ),
    )?;
    env.run_jj_with(|cmd| {
        cmd.args(["clone"])
            .arg(source.git_dir())
            .arg("clone")
            .env("GIT_CONFIG_GLOBAL", &global)
            .env("GIT_CONFIG_SYSTEM", &global)
    })
    .success();
    let work = env.work_dir("clone");
    assert_eq!(fs::read(work.root().join("file"))?, b"a\r\n");
    work.write_file("new", "b\r\n");
    let output = work
        .run_jj_with(|cmd| {
            cmd.args(["file", "show", "new"])
                .env("GIT_CONFIG_GLOBAL", &global)
                .env("GIT_CONFIG_SYSTEM", &global)
        })
        .success();
    assert_eq!(output.stdout.raw(), "b\r\n");
    assert_eq!(
        work.run_jj(["config", "get", "working-copy.eol-conversion"])
            .success()
            .stdout
            .raw(),
        "attributes\n"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn test_eol_inspection_symlinks_are_not_followed() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file("file", "a\r\n");
    std::os::unix::fs::symlink("file", work.root().join("link"))?;
    work.run_jj(["status"]).success();
    let text = work
        .run_jj(["file", "list", "--eol", "link"])
        .success()
        .stdout
        .raw()
        .to_owned();
    assert!(
        text.contains(
            "recorded/symlink working/symlink snapshot/not-applicable checkout/not-applicable"
        ),
        "{text}"
    );
    Ok(())
}

#[test]
fn test_eol_inspection_does_not_rebuild_missing_index() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file("file", "a\r\n");
    work.run_jj(["status"]).success();
    fs::remove_dir_all(work.root().join(".kk/repo/index"))?;
    fs::create_dir(work.root().join(".kk/repo/index"))?;
    fs::write(work.root().join(".kk/repo/index/type"), "default")?;
    let before = metadata_state(&work.root().join(".kk"));
    // A missing index may be rebuilt in memory, but must never be written back.
    let output = work.run_jj(["file", "list", "--eol"]).success();
    assert!(
        output.stdout.raw().contains("recorded/crlf working/crlf"),
        "{output}"
    );
    assert_eq!(metadata_state(&work.root().join(".kk")), before);
    Ok(())
}

#[test]
fn test_eol_inspection_does_not_create_missing_lock() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file("file", "a\r\n");
    work.run_jj(["status"]).success();
    fs::remove_file(work.root().join(".kk/repo/maintenance.lock"))?;
    let before = metadata_state(&work.root().join(".kk"));
    let output = work.run_jj(["file", "list", "--eol"]);
    assert!(!output.status.success());
    assert!(output.stderr.raw().contains("maintenance lock is missing"));
    assert_eq!(metadata_state(&work.root().join(".kk")), before);
    Ok(())
}
