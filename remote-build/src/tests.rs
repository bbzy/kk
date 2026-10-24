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
fn flat_configuration_wins_and_nested_defaults_use_current_source_directory() {
    let directory = temp();
    let root = directory.path();
    let args = config::Cli::try_parse_from(["remote-build"]).unwrap();
    let nested = resolve(
        root,
        "[defaults]\nhost='nested'\ncommand='true'\n",
        &["remote-build"],
    );
    assert_eq!(nested.local_dir, root);
    assert_eq!(nested.post_dir, root.join("remote-build"));
    fs::write(
        root.join("remote-build.toml"),
        "[defaults]\nhost='flat'\ncommand='true'\n",
    )
    .unwrap();
    let flat = config::resolve(&args, root).unwrap();
    assert_eq!(flat.host, "flat");
    assert_eq!(flat.post_dir, root);
    assert_ne!(nested.namespace, flat.namespace);
}

fn temp() -> tempfile::TempDir {
    let root = std::env::var_os("TEMP_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    tempfile::Builder::new()
        .prefix("kk-remote-build-test-")
        .tempdir_in(root)
        .unwrap()
}

fn resolve(root: &Path, text: &str, args: &[&str]) -> config::Config {
    fs::create_dir_all(root.join("remote-build")).unwrap();
    fs::write(root.join("remote-build/config.toml"), text).unwrap();
    config::resolve(&config::Cli::try_parse_from(args).unwrap(), root).unwrap()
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
local-dir = '..'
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
            "remote-build",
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
    assert_eq!(cfg.output_dir, root.join("remote-build/downloads"));
    assert_eq!(cfg.post_dir, root.join("remote-build"));
    assert_eq!(cfg.command, "echo '$LITERAL' && true");
    assert_eq!(cfg.artifacts, ["cli/*.apk"]);
    assert_eq!(cfg.env["A"], "cli");
    assert_eq!(cfg.env["B"], "retained");
    assert_eq!(cfg.env["C"], "a=b");
    let subdir = root.join("other");
    assert_eq!(config::locate(&subdir), None);
}

#[test]
fn ten_profiles_have_stable_distinct_remote_namespaces() {
    let directory = temp();
    let mut document =
        "[defaults]\nhost='bpg'\nlocal-dir='..'\nremote-dir='/tmp'\ncommand='true'\n".to_string();
    for index in 0..10 {
        writeln!(document, "[profiles.p{index}]").unwrap();
    }
    let mut seen = std::collections::BTreeSet::new();
    for index in 0..10 {
        let name = format!("p{index}");
        let first = resolve(directory.path(), &document, &["remote-build", &name]);
        let second = resolve(
            directory.path(),
            &document,
            &["remote-build", &name, "--command", "different command"],
        );
        assert_eq!(first.namespace, second.namespace);
        assert!(seen.insert(first.namespace));
    }
    let other = temp();
    let config = resolve(other.path(), &document, &["remote-build", "p0"]);
    assert!(!seen.contains(&config.namespace));
}

#[test]
fn cli_without_configuration_creates_ignored_local_state() {
    let directory = temp();
    let cli = config::Cli::try_parse_from([
        "remote-build",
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
    assert!(!first.state_dir.join("config.toml").exists());
}

#[test]
fn invalid_configuration_fails_before_execution() {
    let directory = temp();
    fs::create_dir(directory.path().join("remote-build")).unwrap();
    for bad in [
        "[defaults]\nhost='bpg'\nlocal_dir='..'\ncommand='true'",
        "[defaults]\nhost='bpg'\ncommand=['true']",
    ] {
        fs::write(directory.path().join("remote-build/config.toml"), bad).unwrap();
        assert!(
            config::resolve(
                &config::Cli::try_parse_from(["remote-build"]).unwrap(),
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
