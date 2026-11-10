// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use clap::Parser as _;

use super::artifacts;
use super::config;
use super::util;

#[test]
fn job_ids_belong_to_recovery_subcommands() {
    let id = "0123456789abcdef0123456789abcdef";
    for operation in ["status", "logs", "fetch"] {
        let cli = config::Cli::try_parse_from(["rbuild", operation, id]).unwrap();
        assert!(cli.profile.is_none());
        let parsed_id = match cli.action.unwrap() {
            config::Action::Status { job_id } if operation == "status" => job_id,
            config::Action::Logs { job_id } if operation == "logs" => job_id,
            config::Action::Fetch { job_id } if operation == "fetch" => job_id,
            _ => panic!("wrong recovery subcommand"),
        };
        assert_eq!(parsed_id, id);
        assert!(config::Cli::try_parse_from(["rbuild", operation]).is_err());
        assert!(
            config::Cli::try_parse_from(["rbuild", operation, id, "--host", "builder"]).is_err()
        );
        assert!(
            config::Cli::try_parse_from(["rbuild", "--host", "builder", operation, id]).is_err()
        );
        let help = config::Cli::try_parse_from(["rbuild", operation, "--help"]).unwrap_err();
        assert_eq!(help.kind(), clap::error::ErrorKind::DisplayHelp);
        assert!(help.to_string().contains("<JOB_ID>"));
    }
    let cli = config::Cli::try_parse_from(["rbuild", "release"]).unwrap();
    assert_eq!(cli.profile.as_deref(), Some("release"));
    assert!(cli.action.is_none());
    assert!(config::Cli::try_parse_from(["rbuild", "release", id]).is_err());
    let help = config::Cli::try_parse_from(["rbuild", "--help"])
        .unwrap_err()
        .to_string();
    assert!(!help.contains("[JOB_ID]"));
    assert!(!help.contains("<JOB_ID>"));
}

#[test]
fn flat_configuration_wins_and_nested_defaults_use_current_source_directory() {
    let directory = temp();
    let root = directory.path();
    let args = config::Cli::try_parse_from(["rbuild"]).unwrap();
    let nested = resolve(
        root,
        "[defaults]\nhost='nested'\ncommand='true'\n",
        &["rbuild"],
    );
    assert_eq!(nested.local_dir, root);
    assert_eq!(nested.post_dir, root);
    fs::write(
        root.join("kk-rbuild.toml"),
        "[defaults]\nhost='flat'\ncommand='true'\n",
    )
    .unwrap();
    let flat = config::resolve(&args, root).unwrap();
    assert_eq!(flat.host, "flat");
    assert_eq!(flat.post_dir, root);
    assert_ne!(nested.namespace, flat.namespace);
}

fn temp() -> tempfile::TempDir {
    let root = std::env::temp_dir();
    tempfile::Builder::new()
        .prefix("kk-remote-build-test-")
        .tempdir_in(root.canonicalize().unwrap())
        .unwrap()
}

fn resolve(root: &Path, text: &str, args: &[&str]) -> config::Config {
    fs::create_dir_all(root.join(".kk-rbuild")).unwrap();
    fs::write(root.join(".kk-rbuild/kk-rbuild.toml"), text).unwrap();
    config::resolve(&config::Cli::try_parse_from(args).unwrap(), root).unwrap()
}

#[test]
fn build_files_replace_profile_lists_and_reject_escaping_paths() {
    let directory = temp();
    let text = "[defaults]\nhost='builder'\ncommand='true'\nbuild-files=['scripts']\n[profiles.\
                release]\nbuild-files=['release.sh']\n";
    let cfg = resolve(directory.path(), text, &["rbuild", "release"]);
    assert_eq!(cfg.build_files, [PathBuf::from("release.sh")]);
    let defaults = resolve(directory.path(), text, &["rbuild"]);
    assert_eq!(defaults.build_files, [PathBuf::from("scripts")]);
    for invalid in [
        "../outside",
        "/absolute",
        ".",
        ".kk/repo",
        "child/.git/config",
    ] {
        let text =
            format!("[defaults]\nhost='builder'\ncommand='true'\nbuild-files=['{invalid}']\n");
        fs::write(directory.path().join(".kk-rbuild/kk-rbuild.toml"), text).unwrap();
        assert!(
            config::resolve(
                &config::Cli::try_parse_from(["rbuild"]).unwrap(),
                directory.path()
            )
            .is_err()
        );
    }
}

#[test]
fn build_files_stream_snapshots_permissions_and_cleanup_owned_files() {
    use std::os::unix::fs::PermissionsExt as _;

    use super::build_files;

    let directory = temp();
    let root = directory.path().join("source");
    fs::create_dir_all(root.join("scripts/sub")).unwrap();
    let script = root.join("scripts/build.sh");
    fs::write(&script, "#!/bin/sh\nprintf built\n").unwrap();
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
    fs::write(root.join("scripts/sub/data"), vec![0xa5; 5 * 1024 * 1024]).unwrap();
    let snapshot = directory.path().join("snapshot");
    let manifest = build_files::snapshot(
        &root,
        &["scripts".into(), "scripts/build.sh".into()],
        &snapshot,
    )
    .unwrap();
    assert_eq!(manifest.len(), 2);
    fs::write(&script, "changed after capture").unwrap();
    let mut wire = Vec::new();
    build_files::send(&snapshot, &manifest, &mut wire).unwrap();
    let received = directory.path().join("received");
    build_files::receive(&received, &manifest, &mut wire.as_slice()).unwrap();
    let truncated = directory.path().join("truncated");
    assert!(build_files::receive(&truncated, &manifest, &mut &wire[..wire.len() - 1]).is_err());
    let mut corrupt = wire.clone();
    corrupt[0] ^= 1;
    assert!(
        build_files::receive(
            &directory.path().join("corrupt"),
            &manifest,
            &mut corrupt.as_slice()
        )
        .is_err()
    );
    let work = directory.path().join("work");
    fs::create_dir(&work).unwrap();
    let journal = directory.path().join("owner.json");
    build_files::install(&snapshot, &work, &manifest, &journal).unwrap();
    assert_eq!(
        fs::read_to_string(work.join("scripts/build.sh")).unwrap(),
        "#!/bin/sh\nprintf built\n"
    );
    assert_eq!(
        fs::metadata(work.join("scripts/build.sh"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o755
    );
    fs::write(work.join("unrelated"), "keep").unwrap();
    build_files::cleanup(&work, &journal).unwrap();
    assert!(!work.join("scripts/build.sh").exists());
    assert!(!work.join("scripts/sub/data").exists());
    assert!(work.join("unrelated").exists());
    build_files::install(&snapshot, &work, &manifest, &journal).unwrap();
    fs::write(work.join("scripts/build.sh"), "user edit").unwrap();
    assert!(build_files::cleanup(&work, &journal).is_err());
    assert_eq!(
        fs::read_to_string(work.join("scripts/build.sh")).unwrap(),
        "user edit"
    );
}

#[test]
fn build_files_refuse_symlinks_collisions_and_recursive_staging() {
    use std::os::unix::fs::symlink;

    use super::build_files;

    let directory = temp();
    let root = directory.path().join("source");
    fs::create_dir_all(root.join("scripts")).unwrap();
    fs::write(root.join("scripts/build.sh"), "original").unwrap();
    symlink("scripts", root.join("alias")).unwrap();
    let stage = directory.path().join("stage");
    assert!(build_files::snapshot(&root, &["alias/build.sh".into()], &stage).is_err());
    assert!(build_files::snapshot(&root, &["missing".into()], &stage).is_err());
    assert!(
        build_files::snapshot(&root, &["scripts".into()], &root.join("scripts/jobs/stage"))
            .is_err()
    );
    let manifest = build_files::snapshot(&root, &["scripts".into()], &stage).unwrap();
    let journal = directory.path().join("journal.json");
    assert!(build_files::install(&stage, &root, &manifest, &journal).is_err());
    assert!(!journal.exists());
    assert_eq!(
        fs::read_to_string(root.join("scripts/build.sh")).unwrap(),
        "original"
    );
    let work = directory.path().join("work");
    fs::create_dir(&work).unwrap();
    symlink(root.join("scripts"), work.join("scripts")).unwrap();
    assert!(build_files::install(&stage, &work, &manifest, &journal).is_err());
    let mut malicious = manifest.clone();
    malicious[0].path = "../escape".into();
    assert!(build_files::validate_manifest(&malicious).is_err());
}

#[test]
fn build_file_cache_reuses_contents_and_repairs_corruption() {
    use super::build_files;

    let directory = temp();
    let root = directory.path();
    let cache = root.join("cache");
    let content = b"#!/bin/sh\nprintf built\n";
    let mut first = artifacts::Artifact {
        path: "build.sh".into(),
        sha256: util::digest(content),
        size: content.len() as u64,
        mode: 0o755,
    };
    let mut duplicate = first.clone();
    duplicate.path = "copy.sh".into();
    let manifest = vec![first.clone(), duplicate];
    let stage = root.join("first");
    let missing = build_files::prepare_cached(&cache, &stage, &manifest).unwrap();
    assert_eq!(missing, [0]);
    let mut wire = content.as_slice();
    build_files::receive_cached(&cache, &stage, &manifest, &missing, &mut wire).unwrap();
    assert!(wire.is_empty());
    assert_eq!(fs::read(cache.join(&first.sha256)).unwrap(), content);
    first.path = "renamed.sh".into();
    first.mode = 0o644;
    let stage = root.join("second");
    let missing = build_files::prepare_cached(&cache, &stage, &[first.clone()]).unwrap();
    assert!(missing.is_empty());
    build_files::receive_cached(&cache, &stage, &[first.clone()], &missing, &mut &b""[..]).unwrap();
    assert!(!stage.join("renamed.sh").exists());
    let work = root.join("work");
    fs::create_dir(&work).unwrap();
    build_files::install(&cache, &work, &[first.clone()], &root.join("owner.json")).unwrap();
    assert_eq!(fs::read(work.join("renamed.sh")).unwrap(), content);
    // Modifying a job copy cannot poison cached contents or another job copy.
    fs::write(work.join("renamed.sh"), "modified by build").unwrap();
    assert_eq!(fs::read(cache.join(&first.sha256)).unwrap(), content);
    fs::write(cache.join(&first.sha256), vec![b'x'; content.len()]).unwrap();
    let stage = root.join("repair");
    let missing = build_files::prepare_cached(&cache, &stage, &[first.clone()]).unwrap();
    assert_eq!(missing, [0]);
    build_files::receive_cached(
        &cache,
        &stage,
        &[first.clone()],
        &missing,
        &mut content.as_slice(),
    )
    .unwrap();
    assert_eq!(fs::read(cache.join(&first.sha256)).unwrap(), content);
    first.path = "new.sh".into();
    first.sha256 = util::digest(b"changed");
    first.size = 7;
    let stage = root.join("interrupted");
    let missing = build_files::prepare_cached(&cache, &stage, &[first.clone()]).unwrap();
    assert!(
        build_files::receive_cached(
            &cache,
            &stage,
            &[first.clone()],
            &missing,
            &mut &b"short"[..]
        )
        .is_err()
    );
    assert!(!cache.join(&first.sha256).exists());
}

#[test]
fn build_file_dirty_records_persist_and_detect_same_size_edits() {
    use std::os::unix::fs::MetadataExt as _;

    use super::build_files;

    let directory = temp();
    let source = directory.path().join("source");
    fs::create_dir(&source).unwrap();
    let path = source.join("data");
    fs::write(&path, b"original").unwrap();
    let cache = directory.path().join("cache");
    let first = build_files::snapshot(&source, &["data".into()], &cache).unwrap();
    let blob = cache.join(&first[0].sha256);
    let before = fs::metadata(&blob).unwrap();
    let source_index = fs::read_dir(cache.join("sources"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let index_before = fs::metadata(&source_index).unwrap();
    let second = build_files::snapshot(&source, &["data".into()], &cache).unwrap();
    assert_eq!(first, second);
    assert_eq!(before.ino(), fs::metadata(&blob).unwrap().ino());
    assert_eq!(
        index_before.ino(),
        fs::metadata(&source_index).unwrap().ino()
    );
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    fs::write(&path, b"modified").unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
    let changed = build_files::snapshot(&source, &["data".into()], &cache).unwrap();
    assert_ne!(changed[0].sha256, first[0].sha256);
    assert_eq!(
        fs::read(cache.join(&changed[0].sha256)).unwrap(),
        b"modified"
    );
    fs::write(cache.join(&changed[0].sha256), b"tampered").unwrap();
    let repaired = build_files::snapshot(&source, &["data".into()], &cache).unwrap();
    assert_eq!(repaired, changed);
    assert_eq!(
        fs::read(cache.join(&changed[0].sha256)).unwrap(),
        b"modified"
    );
}

#[test]
fn configuration_paths_overrides_and_shell_text_are_preserved() {
    let directory = temp();
    let root = directory.path();
    fs::create_dir(root.join("other")).unwrap();
    let cfg = resolve(
        root,
        r#"
[defaults]
host = 'bpg'
local-dir = '.'
command = 'echo "$HOME" | cat'
artifacts = ['default/*.apk']
[defaults.env]
A = 'default'
B = 'retained'
[profiles.debug]
build-dir = 'android'
artifacts = ['profile/*.apk']
output-dir = 'downloads'
[profiles.debug.env]
A = 'profile'
"#,
        &[
            "rbuild",
            "debug",
            "--local-dir",
            "other",
            "--command",
            "echo '$LITERAL' && true",
            "--artifacts",
            "cli/*.apk",
            "--env",
            "A=cli",
            "--env",
            "C=a=b",
        ],
    );
    assert_eq!(cfg.local_dir, root.join("other"));
    assert_eq!(cfg.output_dir, root.join("downloads"));
    assert_eq!(cfg.post_dir, root);
    assert_eq!(cfg.command, "echo '$LITERAL' && true");
    assert_eq!(cfg.artifacts, ["cli/*.apk"]);
    assert_eq!(cfg.env["A"], config::EnvValue::Set("cli".into()));
    assert_eq!(cfg.env["B"], config::EnvValue::Set("retained".into()));
    assert_eq!(cfg.env["C"], config::EnvValue::Set("a=b".into()));
    let subdir = root.join("other");
    assert_eq!(config::locate(&subdir).unwrap(), None);
}

#[test]
fn environment_extensions_preserve_remote_values_and_literal_text() {
    use std::ffi::OsStr;

    let value: config::EnvValue = serde_json::from_str(
        r#"{"prepend":["/opt/tool bin", "$(touch sentinel)"],"append":["/opt/last"]}"#,
    )
    .unwrap();
    assert_eq!(
        value.resolve(Some(OsStr::new("/usr/bin:/bin"))),
        "/opt/tool bin:$(touch sentinel):/usr/bin:/bin:/opt/last"
    );
    assert_eq!(
        value.resolve(None),
        "/opt/tool bin:$(touch sentinel):/opt/last"
    );
    assert_eq!(value.resolve(Some(OsStr::new(""))), value.resolve(None));
    let flags: config::EnvValue =
        serde_json::from_str(r#"{"append":["-g", "-O2"],"separator":" "}"#).unwrap();
    assert_eq!(flags.resolve(Some(OsStr::new("-Wall"))), "-Wall -g -O2");
    let literal = config::EnvValue::Set("$PATH".into());
    assert_eq!(literal.resolve(Some(OsStr::new("/bin"))), "$PATH");
    let encoded = serde_json::to_string(&value).unwrap();
    assert_eq!(
        serde_json::from_str::<config::EnvValue>(&encoded).unwrap(),
        value
    );
    assert_eq!(serde_json::to_string(&literal).unwrap(), r#""$PATH""#);
}

#[test]
fn environment_extensions_merge_by_key_and_cli_replaces_rules() {
    let directory = temp();
    let text = r#"
[defaults]
host = 'builder'
command = 'true'
[defaults.env]
PATH = { prepend = ['/default/bin'] }
FLAGS = { append = ['-g'], separator = ' ' }
[profiles.release.env]
PATH = { append = ['/profile/bin'] }
"#;
    let cfg = resolve(directory.path(), text, &["rbuild", "release"]);
    assert_eq!(
        cfg.env["PATH"].resolve(Some(std::ffi::OsStr::new("/bin"))),
        "/bin:/profile/bin"
    );
    assert_eq!(cfg.env["FLAGS"].resolve(None), "-g");
    let cfg = resolve(
        directory.path(),
        text,
        &["rbuild", "release", "--env", "PATH=/cli/bin"],
    );
    assert_eq!(cfg.env["PATH"], config::EnvValue::Set("/cli/bin".into()));
    for invalid in [
        "{ prepand = ['/typo'] }",
        "{ prepend = '/not-an-array' }",
        "{ append = [''] }",
        r#"{ separator = "\u0000" }"#,
    ] {
        fs::write(
            directory.path().join(".kk-rbuild/kk-rbuild.toml"),
            format!("[defaults]\nhost='builder'\ncommand='true'\n[defaults.env]\nPATH={invalid}\n"),
        )
        .unwrap();
        assert!(
            config::resolve(
                &config::Cli::try_parse_from(["rbuild"]).unwrap(),
                directory.path()
            )
            .is_err()
        );
    }
}

#[test]
fn shell_execution_applies_environment_rules_without_shell_expansion() {
    let directory = temp();
    let env = std::collections::BTreeMap::from([(
        "KK_TEST_ENV_EXTENSION".into(),
        config::EnvValue::Extend(config::EnvExtension {
            prepend: vec!["$(touch sentinel)".into()],
            append: vec!["tail".into()],
            separator: ":".into(),
        }),
    )]);
    let code = util::run_shell(
        r#"/bin/sh -c 'printf "%s" "$KK_TEST_ENV_EXTENSION" > output'"#,
        directory.path(),
        &env,
    )
    .unwrap();
    assert_eq!(code, 0);
    assert_eq!(
        fs::read_to_string(directory.path().join("output")).unwrap(),
        "$(touch sentinel):tail"
    );
    assert!(!directory.path().join("sentinel").exists());
}

#[test]
fn remote_directory_overrides_follow_config_precedence() {
    let directory = temp();
    let cfg = resolve(
        directory.path(),
        r#"
[defaults]
host = 'builder'
command = 'true'
remote-dir = '/base'
remote-repo-dir = '/default-repo'
remote-work-dir = '/default-work'
[profiles.release]
remote-repo-dir = '/profile-repo'
remote-work-dir = '/profile-work'
"#,
        &["rbuild", "release", "--remote-work-dir", "/cli-work"],
    );
    assert_eq!(cfg.remote_dir.as_deref(), Some(Path::new("/base")));
    assert_eq!(
        cfg.remote_repo_dir.as_deref(),
        Some(Path::new("/profile-repo"))
    );
    assert_eq!(cfg.remote_work_dir.as_deref(), Some(Path::new("/cli-work")));
}

#[test]
fn host_strings_arrays_and_overrides_preserve_order() {
    let directory = temp();
    let text = r#"
[defaults]
host = ['builder-a', 'builder-b']
command = 'true'
[profiles.release]
host = ['builder-c', 'builder-d']
[profiles.single]
host = 'builder-e'
"#;
    let defaults = resolve(directory.path(), text, &["rbuild"]);
    assert_eq!(defaults.host, "builder-a");
    assert_eq!(defaults.hosts, ["builder-a", "builder-b"]);
    let profile = resolve(directory.path(), text, &["rbuild", "release"]);
    assert_eq!(profile.host, "builder-c");
    assert_eq!(profile.hosts, ["builder-c", "builder-d"]);
    let single = resolve(directory.path(), text, &["rbuild", "single"]);
    assert_eq!(single.hosts, ["builder-e"]);
    let overridden = resolve(
        directory.path(),
        text,
        &["rbuild", "release", "--host", "user@builder-f"],
    );
    assert_eq!(overridden.host, "user@builder-f");
    assert_eq!(overridden.hosts, ["user@builder-f"]);

    let mut historical = serde_json::to_value(&defaults).unwrap();
    historical.as_object_mut().unwrap().remove("hosts");
    let restored: config::Config = serde_json::from_value(historical).unwrap();
    assert_eq!(restored.host, "builder-a");
}

#[test]
fn historical_jobs_keep_saved_paths_without_new_directory_fields() {
    let job: super::protocol::RemoteJob = serde_json::from_value(serde_json::json!({
        "task": {
            "id": "0123456789abcdef0123456789abcdef",
            "namespace": "old-namespace",
            "remote_dir": "/old-root",
            "build_dir": ".",
            "command": "true",
            "artifacts": [],
            "env": {},
            "repositories": [{
                "path": "",
                "key": "old-repository-hash",
                "commit": "old-commit",
                "object_format": "sha1",
                "parent": null,
                "url": null,
                "submodule_name": null
            }]
        },
        "work_dir": "/old-root/kk-remote-build/work/old-namespace/source",
        "pool_dir": "/old-root/kk-remote-build/repo",
        "phase": "succeeded",
        "exit_code": 0,
        "error": null,
        "manifest": []
    }))
    .unwrap();
    assert_eq!(
        job.work_dir,
        Path::new("/old-root/kk-remote-build/work/old-namespace/source")
    );
    assert_eq!(job.pool_dir, Path::new("/old-root/kk-remote-build/repo"));
    assert!(job.targets.is_empty());
    assert!(job.task.remote_repo_dir.is_none());
    assert!(job.task.remote_work_dir.is_none());
    assert_eq!(job.task.repositories[0].name, "old-repository-hash");
}

#[test]
fn moving_configuration_preserves_local_paths() {
    let directory = temp();
    let root = directory.path();
    fs::create_dir(root.join("source")).unwrap();
    fs::create_dir(root.join("post")).unwrap();
    let nested = resolve(
        root,
        r#"
[defaults]
host = 'builder'
command = 'true'
local-dir = 'source'
output-dir = 'downloads'
post-dir = 'post'
"#,
        &["rbuild"],
    );
    fs::rename(
        root.join(".kk-rbuild/kk-rbuild.toml"),
        root.join("kk-rbuild.toml"),
    )
    .unwrap();
    let args = config::Cli::try_parse_from(["rbuild"]).unwrap();
    let flat = config::resolve(&args, root).unwrap();
    assert_eq!(flat.local_dir, root.join("source"));
    assert_eq!(flat.output_dir, root.join("downloads"));
    assert_eq!(flat.post_dir, root.join("post"));
    assert_eq!(nested.local_dir, flat.local_dir);
    assert_eq!(nested.output_dir, flat.output_dir);
    assert_eq!(nested.post_dir, flat.post_dir);
}

#[test]
fn obsolete_configuration_location_is_not_discovered() {
    let directory = temp();
    fs::create_dir(directory.path().join("remote-build")).unwrap();
    fs::write(directory.path().join("remote-build/config.toml"), "invalid").unwrap();
    assert_eq!(config::locate(directory.path()).unwrap(), None);
}

#[test]
fn init_generates_a_complete_parseable_template_without_runtime_state() {
    let directory = temp();
    let path = config::init(directory.path()).unwrap();
    assert_eq!(path, directory.path().join("kk-rbuild.toml"));
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    let text = fs::read_to_string(&path).unwrap();
    for (profile, command, artifacts) in [
        ("debug", "./build.sh debug", "out/debug/**/*"),
        ("release", "./build.sh release", "out/release/**/*"),
    ] {
        let args = config::Cli::try_parse_from(["rbuild", profile]).unwrap();
        let cfg = config::resolve(&args, directory.path()).unwrap();
        assert_eq!(cfg.host, "builder");
        assert_eq!(cfg.command, command);
        assert_eq!(cfg.artifacts, [artifacts]);
    }

    // Uncomment example settings so optional fields and environment tables are
    // checked by the same strict parser as the active settings.
    let complete = text
        .lines()
        .map(|line| match line.strip_prefix("# ") {
            Some(example) if example.contains(" = ") => example,
            _ => line,
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&path, &complete).unwrap();
    let args = config::Cli::try_parse_from(["rbuild", "release"]).unwrap();
    let cfg = config::resolve(&args, directory.path()).unwrap();
    assert_eq!(cfg.local_dir, directory.path());
    assert_eq!(cfg.remote_dir, Some(PathBuf::from("/data/builds")));
    assert_eq!(cfg.build_dir, Path::new("."));
    assert_eq!(cfg.output_dir, directory.path().join("artifacts"));
    assert_eq!(cfg.post_command.as_deref(), Some("./postprocess.sh"));
    assert_eq!(cfg.post_dir, directory.path());
    assert_eq!(
        cfg.env["JAVA_HOME"],
        config::EnvValue::Set("/opt/jdk-17".into())
    );
    assert_eq!(
        cfg.env["ANDROID_HOME"],
        config::EnvValue::Set("/opt/android-sdk".into())
    );
    assert_eq!(
        cfg.env["BUILD_MODE"],
        config::EnvValue::Set("release".into())
    );
}

#[test]
fn init_preserves_existing_configs_directories_and_symlinks() {
    use std::os::unix::fs::symlink;

    for name in ["kk-rbuild.toml", ".kk-rbuild/kk-rbuild.toml"] {
        for kind in ["file", "directory", "symlink", "dangling"] {
            let directory = temp();
            let root = directory.path();
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let target = root.join("target");
            match kind {
                "file" => fs::write(&path, "invalid config to preserve").unwrap(),
                "directory" => fs::create_dir(&path).unwrap(),
                "symlink" => {
                    fs::write(&target, "target to preserve").unwrap();
                    symlink(&target, &path).unwrap();
                }
                "dangling" => symlink(&target, &path).unwrap(),
                _ => unreachable!(),
            }
            let error = config::init(root).unwrap_err().to_string();
            assert!(error.contains(path.to_str().unwrap()), "{error}");
            match kind {
                "file" => assert_eq!(
                    fs::read_to_string(&path).unwrap(),
                    "invalid config to preserve"
                ),
                "directory" => assert!(path.is_dir()),
                "symlink" => assert_eq!(fs::read_to_string(&target).unwrap(), "target to preserve"),
                "dangling" => assert!(!target.exists()),
                _ => unreachable!(),
            }
            if name.starts_with(".kk-rbuild/") {
                assert!(!root.join("kk-rbuild.toml").exists());
            }
        }
    }
}

#[test]
fn concurrent_init_creates_one_complete_config() {
    let directory = temp();
    let barrier = std::sync::Barrier::new(8);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    config::init(directory.path()).is_ok()
                })
            })
            .collect();
        let successes = handles
            .into_iter()
            .map(|handle| usize::from(handle.join().unwrap()))
            .sum::<usize>();
        assert_eq!(successes, 1);
    });
    let args = config::Cli::try_parse_from(["rbuild", "debug"]).unwrap();
    assert!(config::resolve(&args, directory.path()).is_ok());
}

#[test]
fn custom_ignore_rules_are_preserved() {
    for rules in ["", "# User rules\n*\n!kk-rbuild.toml\n!.gitignore\n"] {
        let directory = temp();
        let state = directory.path().join(".kk-rbuild");
        fs::create_dir(&state).unwrap();
        fs::write(state.join(".gitignore"), rules).unwrap();
        resolve(
            directory.path(),
            "[defaults]\nhost='builder'\ncommand='true'\n",
            &["rbuild"],
        );
        assert_eq!(fs::read_to_string(state.join(".gitignore")).unwrap(), rules);
    }
}

#[test]
fn ten_profiles_have_stable_distinct_remote_namespaces() {
    let directory = temp();
    let mut document =
        "[defaults]\nhost='bpg'\nlocal-dir='.'\nremote-dir='/tmp'\ncommand='true'\n".to_string();
    for index in 0..10 {
        writeln!(document, "[profiles.p{index}]").unwrap();
    }
    let mut seen = std::collections::BTreeSet::new();
    for index in 0..10 {
        let name = format!("p{index}");
        let first = resolve(directory.path(), &document, &["rbuild", &name]);
        let second = resolve(
            directory.path(),
            &document,
            &["rbuild", &name, "--command", "different command"],
        );
        assert_eq!(first.namespace, second.namespace);
        assert!(seen.insert(first.namespace));
    }
    let other = temp();
    let config = resolve(other.path(), &document, &["rbuild", "p0"]);
    assert!(!seen.contains(&config.namespace));
}

#[test]
fn cli_without_configuration_creates_ignored_local_state() {
    let directory = temp();
    let cli = config::Cli::try_parse_from([
        "rbuild",
        "--host",
        "bpg",
        "--command",
        "printf hello",
        "--output-dir",
        "out",
    ])
    .unwrap();
    let first = config::resolve(&cli, directory.path()).unwrap();
    let second = config::resolve(&cli, directory.path()).unwrap();
    assert_eq!(first.namespace, second.namespace);
    assert_eq!(first.output_dir, directory.path().join("out"));
    assert_eq!(
        fs::read_to_string(first.state_dir.join(".gitignore")).unwrap(),
        "*\n"
    );
    assert!(!first.state_dir.join("kk-rbuild.toml").exists());
}

#[test]
fn cli_build_settings_match_for_both_entrypoints() {
    for explicit in [false, true] {
        let directory = temp();
        let mut args = vec!["rbuild"];
        if explicit {
            args.push("build");
        }

        args.extend([
            "--no-config",
            "--host",
            "first",
            "--host",
            "second",
            "--command",
            "sh scripts/build.sh",
            "--build-files",
            "scripts",
            "--build-files",
            "tool.conf",
            "--env",
            "MODE=debug",
            "--env",
            "MODE=release",
            "--env",
            "LITERAL={prepend=['text']}",
            "--env-extend",
            "FLAGS={append=['old']}",
            "--env-extend",
            "FLAGS={prepend=['before'],append=['after'],separator=' '}",
        ]);
        let cli = config::Cli::try_parse_from(args).unwrap();
        let cli = match &cli.action {
            Some(config::Action::Build(args)) => args.as_cli(),
            None => cli,
            _ => panic!("unexpected action"),
        };
        let cfg = config::resolve(&cli, directory.path()).unwrap();
        assert_eq!(cfg.host, "first");
        assert_eq!(cfg.hosts, ["first", "second"]);
        assert_eq!(
            cfg.build_files,
            [PathBuf::from("scripts"), PathBuf::from("tool.conf")]
        );
        assert_eq!(cfg.config_dir, directory.path());
        assert_eq!(cfg.env["MODE"], config::EnvValue::Set("release".into()));
        assert_eq!(
            cfg.env["LITERAL"],
            config::EnvValue::Set("{prepend=['text']}".into())
        );
        assert_eq!(
            cfg.env["FLAGS"].resolve(Some(std::ffi::OsStr::new("inherited"))),
            "before inherited after"
        );
    }
}

#[test]
fn cli_build_files_replace_config_and_use_invocation_directory() {
    let directory = temp();
    let cfg = resolve(
        directory.path(),
        r#"
[defaults]
host = ['default']
command = 'true'
build-files = ['default.sh']
[defaults.env]
PATH = { append = ['/default'] }
KEEP = 'unchanged'
[profiles.release]
host = ['profile']
build-files = ['profile.sh']
"#,
        &[
            "rbuild",
            "release",
            "--host",
            "cli-a",
            "--host",
            "cli-b",
            "--build-files",
            "scripts",
            "--env-extend",
            "PATH={prepend=['/cli']}",
        ],
    );
    assert_eq!(cfg.hosts, ["cli-a", "cli-b"]);
    assert_eq!(cfg.config_dir, directory.path());
    assert_eq!(cfg.build_files, [PathBuf::from("scripts")]);
    assert_eq!(
        cfg.env["PATH"].resolve(Some(std::ffi::OsStr::new("/bin"))),
        "/cli:/bin"
    );
    assert_eq!(cfg.env["KEEP"], config::EnvValue::Set("unchanged".into()));
}

#[test]
fn no_config_skips_invalid_files_and_rejects_profiles() {
    let directory = temp();
    fs::create_dir(directory.path().join(".kk-rbuild")).unwrap();
    for path in ["kk-rbuild.toml", ".kk-rbuild/kk-rbuild.toml"] {
        fs::write(directory.path().join(path), "invalid TOML [").unwrap();
    }

    let cli = config::Cli::try_parse_from([
        "rbuild",
        "--no-config",
        "--host",
        "cli",
        "--command",
        "true",
    ])
    .unwrap();
    assert_eq!(config::resolve(&cli, directory.path()).unwrap().host, "cli");
    let mut cli = cli;
    cli.no_config = false;
    assert!(config::resolve(&cli, directory.path()).is_err());
    for args in [
        vec!["rbuild", "release", "--no-config"],
        vec!["rbuild", "build", "release", "--no-config"],
    ] {
        assert!(config::Cli::try_parse_from(args).is_err());
    }
}

#[test]
fn invalid_cli_extensions_hosts_and_build_paths_are_rejected() {
    for extra in [
        vec!["--env-extend", "MISSING_EQUALS"],
        vec!["--env-extend", "={append=['x']}"],
        vec!["--env-extend", "X='literal'"],
        vec!["--env-extend", "X={prepand=['x']}"],
        vec!["--env-extend", "X={append='x'}"],
        vec!["--env-extend", "X={append=['']}"],
        vec!["--env-extend", r#"X={separator="\u0000"}"#],
        vec!["--env", "X=literal", "--env-extend", "X={}"],
        vec!["--env-extend", "X={}", "--env", "X=literal"],
        vec!["--host", ""],
        vec!["--host=-oProxyCommand=touch"],
        vec!["--build-files", "../outside"],
        vec!["--build-files", "/absolute"],
        vec!["--build-files", ".kk/repo"],
    ] {
        let directory = temp();
        let mut args = vec!["rbuild", "--host", "builder", "--command", "true"];
        args.extend(extra);
        let cli = config::Cli::try_parse_from(args).unwrap();
        assert!(config::resolve(&cli, directory.path()).is_err());
        assert!(!directory.path().join(".kk-rbuild").exists());
    }
}

#[test]
fn invalid_configuration_fails_before_execution() {
    let directory = temp();
    fs::create_dir(directory.path().join(".kk-rbuild")).unwrap();
    for bad in [
        "[defaults]\nhost='bpg'\nlocal_dir='..'\ncommand='true'",
        "[defaults]\nhost='bpg'\ncommand=['true']",
        "[defaults]\nhost=[]\ncommand='true'",
        "[defaults]\nhost=['valid', '']\ncommand='true'",
        "[defaults]\nhost=['valid', '-oProxyCommand=touch']\ncommand='true'",
        "[defaults]\nhost=['valid', 1]\ncommand='true'",
        "[defaults]\nhost=[['nested']]\ncommand='true'",
    ] {
        fs::write(directory.path().join(".kk-rbuild/kk-rbuild.toml"), bad).unwrap();
        assert!(
            config::resolve(
                &config::Cli::try_parse_from(["rbuild"]).unwrap(),
                directory.path()
            )
            .is_err()
        );
    }
    assert!(artifacts::patterns(&["../*.apk".into()]).is_err());
    assert!(util::check_host("-oProxyCommand=touch").is_err());
}

#[test]
fn artifact_verification_rejects_tampering_and_escaping_symlinks() {
    use std::os::unix::fs::symlink;
    let directory = temp();
    fs::write(directory.path().join("file"), "expected").unwrap();
    let manifest = [artifacts::Artifact {
        path: "file".into(),
        sha256: util::digest(b"expected"),
        size: 8,
        mode: 0o644,
    }];
    artifacts::verify(directory.path(), &manifest).unwrap();
    fs::write(directory.path().join("file"), "tampered").unwrap();
    assert!(artifacts::verify(directory.path(), &manifest).is_err());
    fs::remove_file(directory.path().join("file")).unwrap();
    symlink("/etc/passwd", directory.path().join("file")).unwrap();
    assert!(artifacts::verify(directory.path(), &manifest).is_err());
}

#[test]
fn artifact_publication_preserves_unowned_files_and_accepts_empty_directories() {
    let directory = temp();
    let received = directory.path().join("received");
    let output = directory.path().join("output");
    fs::create_dir(&received).unwrap();
    fs::create_dir(&output).unwrap();
    fs::write(received.join("package"), "bytes").unwrap();
    fs::write(output.join("user-file"), "preserve").unwrap();
    let manifest = [artifacts::Artifact {
        path: "package".into(),
        sha256: util::digest(b"bytes"),
        size: 5,
        mode: 0o644,
    }];
    assert!(artifacts::publish(&received, &output, &manifest, "owner", "job").is_err());
    assert_eq!(
        fs::read_to_string(output.join("user-file")).unwrap(),
        "preserve"
    );
    fs::remove_file(output.join("user-file")).unwrap();
    artifacts::publish(&received, &output, &manifest, "owner", "job").unwrap();
    assert!(artifacts::published(&output, "owner", "job"));
    assert!(artifacts::publish(&received, &output, &manifest, "another-owner", "job2").is_err());
}

#[test]
fn artifact_stream_is_bounded_and_rejects_invalid_contents() {
    let directory = temp();
    let bytes = [0, 255, 10, 13, 0, 127];
    let item = artifacts::Artifact {
        path: "nested/中文 binary.dat".into(),
        sha256: util::digest(&bytes),
        size: bytes.len() as u64,
        mode: 0o644,
    };
    let mut wire = bytes.to_vec();
    wire.extend_from_slice(b"next frame");
    let mut input = std::io::Cursor::new(wire);
    artifacts::receive_file(directory.path(), &item, &mut input).unwrap();
    assert_eq!(input.position(), item.size);
    assert_eq!(fs::read(directory.path().join(&item.path)).unwrap(), bytes);
    assert!(artifacts::receive_file(directory.path(), &item, &mut &bytes[..]).is_err());
    for payload in [&bytes[..3], &[1, 2, 3, 4, 5, 6][..]] {
        let target = temp();
        assert!(artifacts::receive_file(target.path(), &item, &mut &payload[..]).is_err());
    }
    let target = temp();
    let escaping = artifacts::Artifact {
        path: "../escape".into(),
        ..item
    };
    assert!(artifacts::receive_file(target.path(), &escaping, &mut &bytes[..]).is_err());
}

#[test]
fn remote_paths_are_interpreted_by_the_receiver() {
    let directory = temp();
    let cfg = resolve(
        directory.path(),
        "[defaults]\nhost='windows'\nremote-dir='C:\\builds'\ncommand='echo ready'\n",
        &["rbuild"],
    );
    assert_eq!(cfg.remote_dir.unwrap().to_str().unwrap(), r"C:\builds");
}

#[test]
fn tui_profiles_are_read_only_sorted_and_inherit_hosts() {
    let directory = temp();
    let root = directory.path();
    assert!(config::build_profiles(root).is_err());
    assert!(!root.join(".kk-rbuild").exists());
    fs::write(
        root.join("kk-rbuild.toml"),
        "[defaults]\nhost=['apg','bpg']\n[profiles.release]\nhost='release-host'\n[profiles.\
         debug]\n",
    )
    .unwrap();
    let profiles = config::build_profiles(root).unwrap();
    assert_eq!(profiles.len(), 2);
    assert_eq!(profiles[0].name.as_deref(), Some("debug"));
    assert_eq!(profiles[0].hosts, ["apg", "bpg"]);
    assert_eq!(profiles[1].hosts, ["release-host"]);
    assert!(!root.join(".kk-rbuild").exists());
    fs::create_dir(root.join(".kk-rbuild")).unwrap();
    fs::write(root.join(".kk-rbuild/kk-rbuild.toml"), "invalid").unwrap();
    assert!(config::build_profiles(root).is_ok());
    fs::remove_file(root.join("kk-rbuild.toml")).unwrap();
    assert!(config::build_profiles(root).is_err());
    fs::write(
        root.join(".kk-rbuild/kk-rbuild.toml"),
        "[defaults]\nhost='only'\n",
    )
    .unwrap();
    let profiles = config::build_profiles(root).unwrap();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].name, None);
    assert_eq!(profiles[0].hosts, ["only"]);
    fs::write(
        root.join(".kk-rbuild/kk-rbuild.toml"),
        "[defaults]\nhost=[]\n",
    )
    .unwrap();
    assert!(config::build_profiles(root).is_err());
}

#[test]
fn artifact_paths_are_readable_and_default_configuration_changes_reuse_output() {
    let directory = temp();
    let document =
        "[defaults]\nhost='builder'\ncommand='true'\n[profiles.release]\n[profiles.default]\n";
    let first = resolve(directory.path(), document, &["rbuild"]);
    let second = resolve(
        directory.path(),
        document,
        &["rbuild", "--command", "different"],
    );
    assert_eq!(
        first.output_dir,
        directory.path().join(".kk-rbuild/artifacts/default")
    );
    assert_eq!(first.output_dir, second.output_dir);
    assert_eq!(first.namespace, second.namespace);
    let explicit_default = resolve(directory.path(), document, &["rbuild", "default"]);
    assert_eq!(first.namespace, explicit_default.namespace);
    assert_eq!(first.output_dir, explicit_default.output_dir);
    let release = resolve(directory.path(), document, &["rbuild", "release"]);
    assert_eq!(
        release.output_dir,
        directory.path().join(".kk-rbuild/artifacts/release")
    );
    assert_eq!(
        release.artifact_slot,
        PathBuf::from(directory.path().file_name().unwrap()).join("release")
    );
    let bad = "[defaults]\nhost='builder'\ncommand='true'\n[profiles.'../escape']\n";
    fs::write(directory.path().join(".kk-rbuild/kk-rbuild.toml"), bad).unwrap();
    let cli = config::Cli::try_parse_from(["rbuild", "../escape"]).unwrap();
    assert!(config::resolve(&cli, directory.path()).is_err());
}

#[test]
fn artifact_replacement_removes_stale_files_and_rejects_superseded_jobs() {
    let directory = temp();
    let received = directory.path().join("received");
    let output = directory.path().join("output");
    fs::create_dir(&received).unwrap();
    fs::write(received.join("old"), "old").unwrap();
    let old =
        artifacts::archive(&received, &directory.path().join("archive"), &["*".into()]).unwrap();
    artifacts::publish(&received, &output, &old, "owner", "first").unwrap();
    fs::remove_file(received.join("old")).unwrap();
    fs::write(received.join("new"), "new").unwrap();
    let new = [artifacts::Artifact {
        path: "new".into(),
        sha256: util::digest(b"new"),
        size: 3,
        mode: 0o644,
    }];
    artifacts::publish(&received, &output, &new, "owner", "second").unwrap();
    assert!(!output.join("old").exists());
    artifacts::verify_published(&output, &new, "owner", "second").unwrap();
    assert!(artifacts::verify_published(&output, &old, "owner", "first").is_err());
    fs::write(received.join("new"), "corrupt").unwrap();
    assert!(artifacts::publish(&received, &output, &new, "owner", "third").is_err());
    artifacts::verify_published(&output, &new, "owner", "second").unwrap();
}

#[test]
fn list_parses_and_shared_queries_deduplicate_hosts() {
    assert!(config::Cli::try_parse_from(["rbuild", "list"]).is_ok());
    let mut queries = crate::HostQueries::default();
    assert_eq!(
        queries.pending(&["a".into(), "a".into(), "b".into()]),
        vec!["a", "b"]
    );
    assert_eq!(queries.status("a"), "querying…");
    queries.received("a".into(), Err("offline".into()));
    assert_eq!(queries.status("a"), "unavailable: offline");
    assert!(queries.pending(&["a".into(), "b".into()]).is_empty());
}

#[test]
fn explicit_build_accepts_subcommand_names_as_profiles() {
    for name in ["list", "build", "init", "status", "logs", "fetch"] {
        let cli =
            config::Cli::try_parse_from(["rbuild", "build", name, "--host", "builder"]).unwrap();
        let Some(config::Action::Build(args)) = cli.action else {
            panic!("expected build")
        };
        assert_eq!(args.as_cli().profile.as_deref(), Some(name));
        assert_eq!(args.as_cli().host, ["builder"]);
    }
    assert!(config::Cli::try_parse_from(["rbuild", "build"]).is_ok());
    assert!(config::Cli::try_parse_from(["rbuild", "debug"]).is_ok());
}
