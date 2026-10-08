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

use jj_lib::lfs::Pointer;
use testutils::TestResult;

use crate::common::TestEnvironment;
use crate::common::TestWorkDir;

fn recorded_commit(work: &TestWorkDir) -> String {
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

#[test]
fn test_lfs_checkout_keeps_the_revision_and_user_edits() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work = test_env.work_dir("repo");
    let payload = b"payload\r\nwith exact byte endings\n";
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("file.bin", payload);
    let encoded = work
        .run_jj(["file", "show", "file.bin"])
        .success()
        .stdout
        .raw()
        .to_owned();
    assert!(Pointer::parse(encoded.as_bytes()).is_some());
    let before = recorded_commit(&work);
    let operation = work.current_operation_id();
    work.write_file("file.bin", &encoded);
    work.run_jj([
        "--config=git.executable-path='missing-git-binary'",
        "lfs",
        "checkout",
    ])
    .success();
    assert_eq!(fs::read(work.root().join("file.bin"))?, payload);
    assert_eq!(recorded_commit(&work), before);
    assert_eq!(work.current_operation_id(), operation);
    // The refreshed file state must not turn the payload into a revision change.
    assert_eq!(
        work.run_jj(["file", "show", "file.bin"])
            .success()
            .stdout
            .raw(),
        encoded
    );
    assert_eq!(recorded_commit(&work), before);
    work.write_file("file.bin", "edited actual contents");
    work.run_jj(["lfs", "checkout"]).success();
    assert_eq!(
        fs::read(work.root().join("file.bin"))?,
        b"edited actual contents"
    );
    assert_eq!(recorded_commit(&work), before);
    fs::remove_file(work.root().join("file.bin"))?;
    work.run_jj(["lfs", "checkout"]).success();
    assert!(!work.root().join("file.bin").exists());
    assert_eq!(recorded_commit(&work), before);
    Ok(())
}

#[test]
fn test_lfs_missing_cache_sparse_and_read_only_checkout() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work = test_env.work_dir("repo");
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("file.bin", "payload");
    let encoded = work
        .run_jj(["file", "show", "file.bin"])
        .success()
        .stdout
        .raw()
        .to_owned();
    let pointer = Pointer::parse(encoded.as_bytes()).unwrap();
    let oid = pointer.oid.to_string();
    let backing = work
        .run_jj(["git", "root"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    let object = std::path::Path::new(&backing)
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(&oid);
    fs::remove_file(&object)?;
    work.write_file("file.bin", &encoded);
    work.run_jj(["lfs", "checkout"]).success();
    assert_eq!(fs::read(work.root().join("file.bin"))?, encoded.as_bytes());
    fs::write(&object, b"payload")?;
    let failure = work.run_jj(["--ignore-working-copy", "lfs", "checkout"]);
    assert!(!failure.status.success());
    assert_eq!(fs::read(work.root().join("file.bin"))?, encoded.as_bytes());
    work.run_jj(["sparse", "set", "--clear"]).success();
    work.run_jj(["lfs", "checkout"]).success();
    assert!(!work.root().join("file.bin").exists());
    work.run_jj(["sparse", "set", "--add", "."]).success();
    assert_eq!(fs::read(work.root().join("file.bin"))?, b"payload");
    Ok(())
}

#[test]
fn test_lfs_list_reads_all_recorded_files_without_snapshotting() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work = test_env.work_dir("repo");
    assert!(
        work.run_jj(["lfs", "list"])
            .success()
            .stdout
            .raw()
            .is_empty()
    );
    work.create_dir("assets");
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("assets/.gitattributes", "plain.bin -filter\n");
    work.write_file("data.bin", "payload");
    work.write_file("assets/with spaces, commas.bin", "payload");
    let encoded = work
        .run_jj(["file", "show", "data.bin"])
        .success()
        .stdout
        .raw()
        .to_owned();
    let pointer = Pointer::parse(encoded.as_bytes()).unwrap();
    work.write_file("literal.txt", &encoded);
    work.write_file("assets/plain.bin", &encoded);
    work.run_jj(["status"]).success();
    let expected = format!(
        "{} 7 present assets/with spaces, commas.bin\n{} 7 present data.bin\n",
        pointer.oid, pointer.oid
    );
    assert_eq!(
        work.run_jj(["lfs", "list"]).success().stdout.raw(),
        expected
    );

    // Listing includes sparse exclusions and uses recorded attributes even
    // when local attributes, deletions, and new files have not been snapshotted.
    work.run_jj(["sparse", "set", "--clear"]).success();
    let backing = work
        .run_jj(["git", "root"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    let oid = pointer.oid.to_string();
    let object = std::path::Path::new(&backing)
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(&oid);
    fs::remove_file(&object)?;
    let before = recorded_commit(&work);
    let operation = work.current_operation_id();
    work.write_file(".gitattributes", "*.bin -filter\n");
    work.write_file("new.bin", "unrecorded payload");
    let output = work
        .run_jj([
            "--ignore-working-copy",
            "--config=git.executable-path='missing-git-binary'",
            "lfs",
            "list",
        ])
        .success();
    assert_eq!(output.stdout.raw(), expected.replace("present", "missing"));
    assert_eq!(recorded_commit(&work), before);
    assert_eq!(work.current_operation_id(), operation);
    assert!(!object.exists());
    assert!(!work.root().join("data.bin").exists());
    assert_eq!(
        fs::read(work.root().join("new.bin"))?,
        b"unrecorded payload"
    );
    // The default command is equally read-only without the global option.
    assert_eq!(
        work.run_jj(["lfs", "list"]).success().stdout.raw(),
        output.stdout.raw()
    );
    assert_eq!(recorded_commit(&work), before);
    assert_eq!(work.current_operation_id(), operation);
    Ok(())
}

#[test]
fn test_lfs_list_uses_theme_labels_and_color_choice() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["git", "init", "repo"]).success();
    let work = test_env.work_dir("repo");
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("file.bin", "payload");
    let encoded = work
        .run_jj(["file", "show", "file.bin"])
        .success()
        .stdout
        .raw()
        .to_owned();
    let pointer = Pointer::parse(encoded.as_bytes()).unwrap();
    let plain = work.run_jj(["lfs", "list", "--color=never"]).success();
    assert_eq!(
        plain.stdout.raw(),
        format!("{} 7 present file.bin\n", pointer.oid)
    );
    assert!(!plain.stdout.raw().contains('\x1b'));
    let colored = work.run_jj(["lfs", "list", "--color=always"]).success();
    assert!(
        colored
            .stdout
            .raw()
            .contains(&format!("\x1b[38;5;4m{}", pointer.oid))
    );
    assert!(colored.stdout.raw().contains("\x1b[38;5;8m7"));
    assert!(colored.stdout.raw().contains("\x1b[38;5;2mpresent"));
    assert!(colored.stdout.raw().contains("\x1b[1mfile.bin"));
    let custom = work
        .run_jj([
            "--config=colors.'lfs_list cache present'='magenta'",
            "lfs",
            "list",
            "--color=always",
        ])
        .success();
    assert!(custom.stdout.raw().contains("\x1b[38;5;5mpresent"));

    let backing = work
        .run_jj(["git", "root"])
        .success()
        .stdout
        .raw()
        .trim()
        .to_owned();
    let oid = pointer.oid.to_string();
    let object = std::path::Path::new(&backing)
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(&oid);
    fs::remove_file(&object)?;
    let missing = work.run_jj(["lfs", "list", "--color=always"]).success();
    assert!(missing.stdout.raw().contains("\x1b[38;5;3mmissing"));

    work.run_jj(["bookmark", "create", "left"]).success();
    work.run_jj(["new", "@-"]).success();
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("file.bin", "other");
    work.run_jj(["bookmark", "create", "right"]).success();
    work.run_jj(["new", "left", "right"]).success();
    let conflicted = work.run_jj(["lfs", "list", "--color=always"]).success();
    assert_eq!(conflicted.stdout.raw().lines().count(), 2);
    assert!(conflicted.stdout.raw().contains("\x1b[38;5;1m(conflicted)"));
    Ok(())
}

#[test]
fn test_lfs_commands_are_argument_free() {
    let test_env = TestEnvironment::default();
    let help = test_env.run_jj_in(".", ["lfs", "--help"]).success();
    for command in ["list", "fetch", "checkout", "pull", "push"] {
        assert!(help.stdout.raw().contains(command));
        assert_eq!(
            test_env
                .run_jj_in(".", ["lfs", command, "unexpected-argument"])
                .status
                .code(),
            Some(2)
        );
        assert_eq!(
            test_env
                .run_jj_in(".", ["lfs", command, "--remote", "origin"])
                .status
                .code(),
            Some(2)
        );
    }
}

#[test]
fn test_lfs_completion_lists_all_commands() {
    let test_env = TestEnvironment::default();
    let output = test_env
        .work_dir(".")
        .run_jj_with(|command| {
            command
                .env("COMPLETE", "bash")
                .env("_CLAP_COMPLETE_INDEX", "2")
                .args(["--", "kk", "lfs", ""])
        })
        .success();
    for name in ["list", "fetch", "checkout", "pull", "push"] {
        assert!(
            output.stdout.raw().lines().any(|line| line == name),
            "{output}"
        );
    }
}
