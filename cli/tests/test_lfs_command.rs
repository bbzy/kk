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
fn test_lfs_size_threshold_only_converts_new_files() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work = test_env.work_dir("repo");
    let payload = vec![b'x'; 1024 * 1024 + 1];
    work.write_file("existing.bin", &payload);
    work.write_file("growing.bin", b"small");
    work.run_jj(["--config=snapshot.max-new-file-size=0", "status"])
        .success();
    let before = recorded_commit(&work);
    let operation = work.current_operation_id();
    work.run_jj(["status"]).success();
    assert_eq!(recorded_commit(&work), before);
    assert_eq!(work.current_operation_id(), operation);
    assert!(!work.root().join(".kklfs").exists());

    work.write_file("growing.bin", &payload);
    work.write_file("new.bin", &payload);
    work.run_jj(["status"]).success();
    for name in ["existing.bin", "growing.bin"] {
        assert!(
            work.run_jj(["file", "show", name])
                .success()
                .stdout
                .raw()
                .as_bytes()
                == payload
        );
    }
    let encoded = work
        .run_jj(["file", "show", "new.bin"])
        .success()
        .stdout
        .raw()
        .to_owned();
    let pointer = Pointer::parse(encoded.as_bytes()).unwrap();
    assert_eq!(
        work.run_jj(["lfs", "list"]).success().stdout.raw(),
        format!("{} {} present new.bin\n", pointer.oid, payload.len())
    );
    Ok(())
}

#[test]
fn test_lfs_explicit_checkout_keeps_the_revision_and_user_edits() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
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
        "status",
    ])
    .success();
    assert_eq!(work.read_file("file.bin"), encoded);
    work.run_jj([
        "--config=git.executable-path='missing-git-binary'",
        "lfs",
        "checkout",
        "file.bin",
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
    fs::remove_file(work.root().join("file.bin"))?;
    work.run_jj(["lfs", "checkout"]).success();
    assert!(!work.root().join("file.bin").exists());
    Ok(())
}

#[test]
fn test_lfs_missing_cache_sparse_and_read_only_commands() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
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
    let backing = work.git_dir().display().to_string();
    let object = std::path::Path::new(&backing)
        .join("lfs/objects")
        .join(&oid[..2])
        .join(&oid[2..4])
        .join(&oid);
    fs::remove_file(&object)?;
    work.write_file("file.bin", &encoded);
    work.run_jj(["status"]).success();
    assert_eq!(fs::read(work.root().join("file.bin"))?, encoded.as_bytes());
    let missing = work.run_jj(["lfs", "checkout", "file.bin"]).success();
    work.run_jj(["lfs", "checkout", "file.bin"]).success();
    assert!(missing.stderr.raw().contains("object missing"), "{missing}");
    assert!(
        !work
            .run_jj(["--ignore-working-copy", "lfs", "checkout"])
            .status
            .success()
    );
    fs::write(&object, b"payload")?;
    work.run_jj(["--ignore-working-copy", "status"]).success();
    work.run_jj(["lfs", "list"]).success();
    assert_eq!(fs::read(work.root().join("file.bin"))?, encoded.as_bytes());
    work.run_jj(["sparse", "set", "--clear"]).success();
    work.run_jj(["status"]).success();
    assert!(!work.root().join("file.bin").exists());
    work.run_jj(["lfs", "checkout"]).success();
    assert!(!work.root().join("file.bin").exists());
    work.run_jj(["sparse", "set", "--add", "."]).success();
    assert_eq!(work.read_file("file.bin"), encoded);
    work.run_jj(["lfs", "checkout"]).success();
    assert_eq!(fs::read(work.root().join("file.bin"))?, b"payload");
    Ok(())
}

#[test]
fn test_lfs_checkout_keeps_corrupt_pointer_and_restores_available_objects() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let work = test_env.work_dir("repo");
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("bad.bin", b"damaged cache object");
    work.write_file("good.bin", b"available contents");
    work.run_jj(["status"]).success();

    let pointers: Vec<_> = ["bad.bin", "good.bin"]
        .iter()
        .map(|path| {
            work.run_jj(["file", "show", path])
                .success()
                .stdout
                .raw()
                .to_owned()
        })
        .collect();
    for (path, pointer) in ["bad.bin", "good.bin"].iter().zip(&pointers) {
        work.write_file(path, pointer);
    }

    let bad = Pointer::parse(pointers[0].as_bytes()).unwrap();
    let hash = bad.oid.to_string();
    let object = work
        .git_dir()
        .join("lfs/objects")
        .join(&hash[..2])
        .join(&hash[2..4])
        .join(&hash);
    fs::write(object, vec![0; bad.size as usize])?;
    let result = work.run_jj(["lfs", "checkout"]).success();
    assert!(result.stderr.raw().contains("Kept LFS pointer"), "{result}");
    assert!(result.stderr.raw().contains("bad.bin"), "{result}");
    assert_eq!(work.read_file("bad.bin"), pointers[0].as_str());
    assert_eq!(work.read_file("good.bin"), "available contents");
    Ok(())
}

#[test]
fn test_snapshot_batches_lfs_pointers_without_packing_payloads() -> TestResult {
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    for i in 0..80 {
        work.write_file(format!("{i}.bin"), format!("payload {i}\n"));
    }

    work.write_file("duplicate.bin", "payload 0\n");
    let missing = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize 123\n",
        "a".repeat(64)
    );
    work.write_file("missing.bin", &missing);
    work.run_jj(["util", "snapshot"]).success();

    let list = work.run_jj(["lfs", "list"]).success();
    assert_eq!(list.stdout.raw().lines().count(), 82);
    assert_eq!(list.stdout.raw().matches(" present ").count(), 81);
    assert!(list.stdout.raw().contains(" missing missing.bin\n"));
    let show = |path: &str| {
        work.run_jj(["--ignore-working-copy", "file", "show", "-r", "@", path])
            .success()
            .stdout
            .raw()
            .to_owned()
    };
    assert_eq!(show("missing.bin"), missing);
    let pointer = show("0.bin");
    assert_eq!(show("duplicate.bin"), pointer);
    assert!(Pointer::parse(pointer.as_bytes()).is_some());
    let git = gix::open(work.git_dir())?;
    let hash =
        |bytes: &[u8]| gix::objs::compute_hash(git.object_hash(), gix::objs::Kind::Blob, bytes);
    assert!(!git.has_object(hash(b"payload 0\n")?));
    let oid = hash(pointer.as_bytes())?;
    assert!(git.has_object(oid));
    let id = oid.to_string();
    let loose = work.git_dir().join("objects").join(&id[..2]).join(&id[2..]);
    assert!(!loose.exists(), "snapshot should pack the pointer");
    work.write_file("0.bin", &pointer);
    work.run_jj(["lfs", "checkout", "0.bin"]).success();
    assert_eq!(work.read_file("0.bin"), "payload 0\n");
    Ok(())
}

#[test]
fn test_lfs_list_reads_all_recorded_files_without_snapshotting() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "repo"]).success();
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
    work.create_dir("other");
    work.write_file("other/.gitattributes", "*.bin -filter\n");
    work.write_file("other/with spaces, commas.bin", &encoded);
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
    let backing = work.git_dir().display().to_string();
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
    test_env.run_jj_in(".", ["init", "repo"]).success();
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

    let backing = work.git_dir().display().to_string();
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
fn test_lfs_command_arguments() {
    let test_env = TestEnvironment::default();
    let help = test_env.run_jj_in(".", ["lfs", "--help"]).success();
    for command in ["list", "fetch", "checkout"] {
        assert!(help.stdout.raw().contains(command));
        assert_eq!(
            test_env
                .run_jj_in(".", ["lfs", command, "--remote", "origin"])
                .status
                .code(),
            Some(2)
        );
    }
    assert_eq!(
        test_env
            .run_jj_in(".", ["lfs", "list", "unexpected-argument"])
            .status
            .code(),
        Some(2)
    );
    let fetch_help = test_env
        .run_jj_in(".", ["lfs", "fetch", "--help"])
        .success();
    assert!(fetch_help.stdout.raw().contains("[PATH]..."));
}

#[test]
#[ignore = "requires git-lfs"]
fn test_lfs_fetch_selected_paths() -> TestResult {
    let test_env = TestEnvironment::default();
    test_env.run_jj_in(".", ["init", "remote"]).success();
    test_env.run_jj_in(".", ["init", "repo"]).success();
    let remote = test_env.work_dir("remote");
    let work = test_env.work_dir("repo");
    work.run_jj([
        "remote",
        "add",
        "origin",
        remote.git_dir().to_str().unwrap(),
    ])
    .success();
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("ordinary.txt", "ordinary");
    fs::create_dir(work.root().join("assets"))?;
    let files = [
        ("assets/a[1].bin", "shared"),
        ("assets/alias.bin", "shared"),
        ("assets/b.bin", "second"),
        ("assets/c.bin", "third"),
        ("cached.bin", "cached"),
        ("sparse.bin", "sparse"),
    ];
    for (path, payload) in files {
        work.write_file(path, payload);
    }
    work.run_jj(["status"]).success();
    let commit = recorded_commit(&work);
    let mut pointers = Vec::new();
    let mut objects = Vec::new();
    for (path, _) in files {
        let exact_path = format!(r#"file:"{path}""#);
        let output = work
            .run_jj(["--ignore-working-copy", "file", "show", &exact_path])
            .success();
        let encoded = output.stdout.raw();
        let oid = Pointer::parse(encoded.as_bytes())
            .unwrap_or_else(|| panic!("Expected an LFS pointer at {path}, got {encoded:?}"))
            .oid
            .to_string();
        let relative = format!("lfs/objects/{}/{}/{oid}", &oid[..2], &oid[2..4]);
        let local_object = work.git_dir().join(&relative);
        let remote_object = remote.git_dir().join(&relative);
        fs::create_dir_all(remote_object.parent().unwrap())?;
        fs::copy(&local_object, remote_object)?;
        pointers.push(encoded.to_owned());
        objects.push(local_object);
    }
    for (index, (path, _)) in files.into_iter().enumerate() {
        if path != "cached.bin" && objects[index].exists() {
            fs::remove_file(&objects[index])?;
        }
        work.write_file(path, &pointers[index]);
    }

    let assets = test_env.work_dir("repo/assets");
    for invalid in ["missing.bin", ".", "../ordinary.txt"] {
        let output = assets.run_jj(["lfs", "fetch", "a[1].bin", invalid]);
        assert!(!output.status.success());
        assert!(output.stderr.raw().contains("No unconflicted LFS file"));
        assert!(!objects[0].exists());
    }

    assets
        .run_jj_with(|cmd| {
            cmd.args(["lfs", "fetch", "a[1].bin"])
                .env("GIT_CONFIG_COUNT", "2")
                .env("GIT_CONFIG_KEY_0", "lfs.fetchinclude")
                .env("GIT_CONFIG_VALUE_0", "cached.bin")
                .env("GIT_CONFIG_KEY_1", "lfs.fetchexclude")
                .env("GIT_CONFIG_VALUE_1", "assets")
        })
        .success();
    assert_eq!(work.read_file("assets/a[1].bin"), "shared");
    assert_eq!(work.read_file("assets/alias.bin"), pointers[1].as_str());
    assert_eq!(work.read_file("cached.bin"), pointers[4].as_str());
    assert!(!objects[2].exists());
    assert!(!objects[3].exists());

    assets
        .run_jj(["--ignore-working-copy", "lfs", "fetch", "b.bin", "c.bin"])
        .success();
    assert!(objects[2].exists());
    assert!(objects[3].exists());
    assert_eq!(work.read_file("assets/b.bin"), pointers[2].as_str());
    assert_eq!(work.read_file("assets/c.bin"), pointers[3].as_str());

    work.write_file("assets/c.bin", "local edit");
    fs::remove_file(work.root().join("assets/alias.bin"))?;
    assets
        .run_jj(["lfs", "fetch", "b.bin", "c.bin", "alias.bin"])
        .success();
    assert_eq!(work.read_file("assets/b.bin"), "second");
    assert_eq!(work.read_file("assets/c.bin"), "local edit");
    assert!(!work.root().join("assets/alias.bin").exists());
    assert_eq!(work.read_file("cached.bin"), pointers[4].as_str());

    work.run_jj(["lfs", "fetch"]).success();
    assert_eq!(work.read_file("cached.bin"), "cached");
    assert_eq!(work.read_file("sparse.bin"), "sparse");
    assert_eq!(recorded_commit(&work), commit);

    work.run_jj(["sparse", "set", "--clear", "--add", "assets"])
        .success();
    fs::remove_file(&objects[5])?;
    work.run_jj(["lfs", "fetch", "sparse.bin"]).success();
    assert!(objects[5].exists());
    assert!(!work.root().join("sparse.bin").exists());

    // The generic git-lfs exit message does not identify the missing object.
    // Keep the preceding diagnostic even if normal status is suppressed.
    let before_failure = recorded_commit(&work);
    let relative = objects[5].strip_prefix(work.git_dir()).unwrap();
    fs::remove_file(remote.git_dir().join(relative))?;
    fs::remove_file(&objects[5])?;
    let oid = objects[5].file_name().unwrap().to_str().unwrap();
    for flag in ["--quiet", "--no-progress"] {
        let out = work.run_jj([flag, "lfs", "fetch", "sparse.bin"]);
        assert!(!out.status.success(), "{out}");
        assert!(out.stderr.raw().contains(oid), "{out}");
        assert!(!out.stderr.raw().contains("[progress]"), "{out}");
    }
    assert_eq!(recorded_commit(&work), before_failure);

    Ok(())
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
    for name in ["list", "fetch", "checkout"] {
        assert!(
            output.stdout.raw().lines().any(|line| line == name),
            "{output}"
        );
    }
}

#[test]
fn test_redundant_lfs_commands_are_removed() {
    let test_env = TestEnvironment::default();
    for command in ["pull", "push"] {
        let output = test_env.run_jj_in(".", ["lfs", command]);
        assert!(!output.status.success());
        assert!(
            output
                .stderr
                .raw()
                .contains(&format!("unrecognized subcommand '{command}'"))
        );
    }
}

fn read_http_request(stream: &mut std::net::TcpStream) -> std::io::Result<(String, Vec<u8>)> {
    use std::io::BufRead as _;
    use std::io::Read as _;
    use std::time::Duration;

    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = std::io::BufReader::new(stream);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse::<usize>().unwrap();
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok((request, body))
}

#[test]
#[ignore = "requires git-lfs and a local HTTP listener"]
fn test_lfs_fetch_reports_real_transfer() -> TestResult {
    use std::io::Write as _;
    use std::time::Duration;
    use std::time::Instant;

    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let env = TestEnvironment::default();
    env.run_jj_in(".", ["init", "repo"]).success();
    let work = env.work_dir("repo");
    let url = format!("http://{address}/lfs");
    work.run_jj(["remote", "add", "origin", &url]).success();
    let payload = "x".repeat(128 * 1024);
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("asset.bin", &payload);
    work.run_jj(["status"]).success();
    let encoded = work.run_jj(["file", "show", "asset.bin"]).success();
    let oid = Pointer::parse(encoded.stdout.raw().as_bytes())
        .unwrap()
        .oid
        .to_string();
    fs::remove_file(work.git_dir().join(format!(
        "lfs/objects/{}/{}/{oid}",
        &oid[..2],
        &oid[2..4]
    )))?;
    work.write_file("asset.bin", encoded.stdout.raw());
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(work.git_dir().join("config"))?;
    writeln!(
        config,
        "\n[lfs]\nurl = {url}\n[lfs \"transfer\"]\nmaxretries = 0"
    )?;
    let op = work.current_operation_id();

    let (output, server) = std::thread::scope(|scope| {
        let server = scope.spawn(|| -> std::io::Result<()> {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(err) => return Err(err),
                };
                let (request, _) = read_http_request(&mut stream)?;
                if request.starts_with("POST /lfs/objects/batch ") {
                    let response = serde_json::json!({"objects": [{
                        "oid": oid, "size": payload.len(),
                        "actions": {"download": {"href": format!("{url}/asset")}}
                    }]})
                    .to_string();
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: \
                         application/vnd.git-lfs+json\r\nContent-Length: {}\r\nConnection: \
                         close\r\n\r\n{response}",
                        response.len()
                    )?;
                } else if request.starts_with("GET /lfs/asset ") {
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    )?;
                    let (first, last) = payload.as_bytes().split_at(payload.len() / 2);
                    stream.write_all(first)?;
                    // Keep one object in flight across several real meter updates.
                    std::thread::sleep(Duration::from_millis(1800));
                    stream.write_all(last)?;
                    return Ok(());
                } else {
                    return Err(std::io::Error::other(request));
                }
            }
            Err(std::io::ErrorKind::TimedOut.into())
        });
        let output = work.run_jj(["lfs", "fetch"]);
        (output, server.join().unwrap())
    });
    server.unwrap_or_else(|err| panic!("{err}: {}", output.stderr.raw()));
    let output = output.success();
    let stderr = output.stderr.raw();
    assert!(
        stderr.lines().any(
            |line| line.starts_with("[progress] Downloading LFS objects")
                && line.contains("0/1 objects")
        ),
        "{stderr}"
    );
    assert!(output.stdout.raw().is_empty());
    assert_eq!(work.read_file("asset.bin"), payload);
    assert_eq!(work.current_operation_id(), op);
    Ok(())
}

#[test_case::test_case("false"; "unlocked_incremental")]
#[test_case::test_case("true"; "locked_ordinary_file")]
#[test_case::test_case(""; "unknown_locking")]
#[ignore = "requires git-lfs and a local HTTP listener"]
fn test_push_allows_missing_local_content_already_on_http_remote(locks: &str) -> TestResult {
    use std::io::Write as _;
    use std::sync::atomic::AtomicBool;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let mut test_env = TestEnvironment::default();
    test_env.add_env_var("KK_LOG", "jj_lib::lfs=debug");
    if std::env::var_os("KK_LFS_TEST_KEEP_REFS").is_some() {
        test_env.add_env_var("GIT_TRACE_PERFORMANCE", "1");
    }
    test_env.add_env_var("GIT_TRACE", "1");
    test_env.run_jj_in(".", ["init", "origin"]).success();
    test_env.run_jj_in(".", ["init", "local"]).success();
    let work = test_env.work_dir("local");
    work.run_jj([
        "remote",
        "add",
        "origin",
        test_env.work_dir("origin").git_dir().to_str().unwrap(),
    ])
    .success();
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("asset.bin", "remote contents");
    work.write_file("ordinary.txt", "also check locks on ordinary files");
    work.run_jj(["describe", "-m", "Publish existing remote contents"])
        .success();
    work.run_jj(["bookmark", "create", "main"]).success();
    let encoded = work.run_jj(["file", "show", "asset.bin"]).success();
    let pointer = Pointer::parse(encoded.stdout.raw().as_bytes()).unwrap();
    let oid = pointer.oid.to_string();
    fs::remove_file(
        work.git_dir()
            .join("lfs/objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(&oid),
    )?;
    work.write_file("asset.bin", encoded.stdout.raw());
    // git-lfs accepts leading blank lines that the native pointer parser rejects.
    // A cached transfer must carry the original candidate, not re-encode only
    // pointers recognized by kk. The server already has both payloads.
    let alternate_oid = "c".repeat(64);
    let alternate = format!(
        "\nversion https://git-lfs.github.com/spec/v1\noid sha256:{alternate_oid}\nsize 5\n"
    );
    assert!(Pointer::parse(alternate.as_bytes()).is_none());
    work.write_file("alternate-pointer", alternate);
    let mut config = fs::OpenOptions::new()
        .append(true)
        .open(work.git_dir().join("config"))?;
    writeln!(
        config,
        "\n[lfs]\nurl = http://{address}/lfs\n[lfs \"transfer\"]\nmaxretries = 0"
    )?;
    if !locks.is_empty() {
        writeln!(config, "\n[lfs]\nlocksverify = {locks}")?;
    }
    work.run_jj(["status"]).success();
    let before = recorded_commit(&work);
    // Internal keep refs must not be enumerated by LFS discovery.
    fs::create_dir_all(work.git_dir().join("refs/jj/keep"))?;
    fs::write(
        work.git_dir().join("refs/jj/keep/unrelated"),
        format!("{before}\n"),
    )?;
    if let Ok(count) = std::env::var("KK_LFS_TEST_KEEP_REFS") {
        for index in 0..count.parse::<usize>()? {
            fs::write(
                work.git_dir().join(format!("refs/jj/keep/fixture-{index}")),
                format!("{before}\n"),
            )?;
        }
    }
    let stopped = AtomicBool::new(false);
    let (output, batches) = std::thread::scope(|scope| {
        let server = scope.spawn(|| -> std::io::Result<(Vec<serde_json::Value>, usize)> {
            let mut batches = Vec::new();
            let mut lock_requests = 0;
            while !stopped.load(Ordering::Relaxed) {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(err) => return Err(err),
                };
                let (request, body) = read_http_request(&mut stream)?;
                if request.contains("/locks/") {
                    lock_requests += 1;
                }
                if request.starts_with("POST /lfs/locks/verify ") && locks == "true" {
                    let response = serde_json::json!({"ours": [], "theirs": [{"id": "1", "path": "ordinary.txt", "owner": {"name": "Another user"}}]}).to_string();
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.git-lfs+json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len())?;
                    continue;
                }
                if !request.starts_with("POST /lfs/objects/batch ") {
                    stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )?;
                    continue;
                }
                let body: serde_json::Value = serde_json::from_slice(&body)?;
                let response = serde_json::json!({
                    "transfer": "basic",
                    "objects": body["objects"],
                })
                .to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: \
                     application/vnd.git-lfs+json\r\nContent-Length: {}\r\nConnection: \
                     close\r\n\r\n{response}",
                    response.len()
                )?;
                batches.push(body);
            }
            Ok((batches, lock_requests))
        });
        let started = std::time::Instant::now();
        let output = work.run_jj(["push", "--bookmark", "main"]);
        if std::env::var_os("KK_LFS_TEST_KEEP_REFS").is_some() {
            eprintln!("initial push: {:?}", started.elapsed());
            for line in output
                .stderr
                .raw()
                .lines()
                .filter(|line| line.contains("performance:"))
            {
                eprintln!("{line}");
            }
        }
        stopped.store(true, Ordering::Relaxed);
        (output, server.join().unwrap())
    });
    let (batches, lock_requests) = batches?;
    assert_eq!(lock_requests == 0, locks == "false");
    if locks == "true" {
        assert!(!output.status.success());
        assert!(output.stderr.raw().contains("ordinary.txt"));
        assert!(
            !test_env
                .work_dir("origin")
                .git_dir()
                .join("refs/heads/main")
                .exists()
        );
        return Ok(());
    }
    assert!(
        output
            .stderr
            .raw()
            .contains("using recorded LFS reference state")
    );
    output.success();
    // The listener is stopped: unchanged pushes must not even contact LFS.
    let started = std::time::Instant::now();
    let repeated = work.run_jj(["push", "--bookmark", "main"]).success();
    if std::env::var_os("KK_LFS_TEST_KEEP_REFS").is_some() {
        eprintln!("unchanged push: {:?}", started.elapsed());
    }
    assert!(!repeated.stderr.raw().contains("Uploading large-file"));
    assert!(!repeated.stderr.raw().contains("pre-push"));
    assert!(!batches.is_empty());
    for body in batches {
        assert_eq!(body["operation"], "upload");
        let objects = body["objects"].as_array().unwrap();
        assert_eq!(objects.len(), 2);
        assert!(objects.iter().any(|object| object["oid"] == oid));
        assert!(objects.iter().any(|object| object["oid"] == alternate_oid));
        assert_eq!(body["ref"]["name"], "refs/heads/main");
    }
    assert_eq!(
        work.run_jj(["log", "--no-graph", "-r", "main@origin", "-T", "commit_id"])
            .success()
            .stdout
            .raw(),
        before
    );
    assert!(
        !work
            .git_dir()
            .join("lfs/objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(&oid)
            .exists()
    );
    Ok(())
}

#[test_case::test_case("lfs"; "default_cache")]
#[test_case::test_case("../shared-lfs"; "parent_relative_cache")]
#[ignore = "requires git-lfs"]
fn test_incremental_lfs_push_and_retry(storage: &str) -> TestResult {
    let mut test_env = TestEnvironment::default();
    test_env.add_env_var("GIT_TRACE", "1");
    test_env.run_jj_in(".", ["init", "origin"]).success();
    test_env.run_jj_in(".", ["init", "local"]).success();
    let work = test_env.work_dir("local");
    let remote = test_env.work_dir("origin");
    for repo in [&work, &remote] {
        use std::io::Write as _;
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(repo.git_dir().join("config"))?;
        writeln!(file, "[lfs]\nstorage = {storage}")?;
    }
    work.run_jj([
        "remote",
        "add",
        "origin",
        remote.git_dir().to_str().unwrap(),
    ])
    .success();
    work.write_file(".gitattributes", "*.bin filter=lfs -text\n");
    work.write_file("asset.bin", "first contents");
    work.run_jj(["describe", "-m", "first"]).success();
    work.run_jj(["bookmark", "create", "main"]).success();
    let first_pointer = work.run_jj(["file", "show", "asset.bin"]).success();
    let first = Pointer::parse(first_pointer.stdout.raw().as_bytes()).unwrap();
    let payload_path = |git: std::path::PathBuf, pointer: &Pointer| {
        let oid = pointer.oid.to_string();
        git.join(storage)
            .join("objects")
            .join(&oid[..2])
            .join(&oid[2..4])
            .join(oid)
    };
    let pushed = work.run_jj(["push", "--bookmark", "main"]).success();
    assert!(
        payload_path(remote.git_dir(), &first).exists(),
        "{}",
        pushed.stderr.raw()
    );
    assert_eq!(
        fs::read(payload_path(remote.git_dir(), &first))?,
        b"first contents"
    );
    // Remote loss is not repaired by ordinary unchanged pushes.
    fs::remove_file(payload_path(remote.git_dir(), &first))?;
    work.run_jj(["push", "--bookmark", "main"]).success();
    assert!(!payload_path(remote.git_dir(), &first).exists());
    work.run_jj(["new", "main", "-m", "second"]).success();
    work.write_file("asset.bin", "second contents");
    work.run_jj(["bookmark", "move", "main", "--to", "@"])
        .success();
    let second_pointer = work.run_jj(["file", "show", "asset.bin"]).success();
    let second = Pointer::parse(second_pointer.stdout.raw().as_bytes()).unwrap();
    let path = payload_path(work.git_dir(), &second);
    let bytes = fs::read(&path)?;
    fs::remove_file(&path)?;
    work.write_file("asset.bin", second_pointer.stdout.raw());
    let before = fs::read(remote.git_dir().join("refs/heads/main"))?;
    let failed = work.run_jj(["push", "--bookmark", "main"]);
    assert!(!failed.status.success());
    assert_eq!(fs::read(remote.git_dir().join("refs/heads/main"))?, before);
    fs::write(path, bytes)?;
    work.run_jj(["push", "--bookmark", "main"]).success();
    assert_eq!(
        fs::read(payload_path(remote.git_dir(), &second))?,
        b"second contents"
    );
    assert!(!payload_path(remote.git_dir(), &first).exists());
    Ok(())
}
