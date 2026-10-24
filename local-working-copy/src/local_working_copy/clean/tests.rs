// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use jj_core::matchers::EverythingMatcher;

fn write(root: &Path, path: &str) {
    let path = root.join(path);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, b"keep or remove").unwrap();
}

fn options<'a>(
    rules: &str,
    matcher: &'a dyn Matcher,
    cwd: &'a str,
    dry_run: bool,
) -> CleanOptions<'a> {
    CleanOptions {
        base_ignores: GitIgnoreFile::empty()
            .chain(RepoPath::root(), Path::new("ignore"), rules.as_bytes())
            .unwrap(),
        matcher,
        current_directory: RepoPath::from_internal_string(cwd).unwrap(),
        dry_run,
    }
}

fn with_plan(
    root: &Path,
    tracked: &[&str],
    options: &CleanOptions,
    run: impl FnOnce(&CleanWalker),
) {
    let read_ignore = |dir: &Path, _: &RepoPath| {
        let path = dir.join(".gitignore");
        match path.symlink_metadata() {
            Ok(metadata) if metadata.is_file() => Ok(Some(fs::read(path).unwrap())),
            _ => Ok(None),
        }
    };
    let mut walker = CleanWalker {
        root,
        tracked_identities: tracked_identities(
            root,
            &tracked
                .iter()
                .map(|p| RepoPathBuf::from_internal_string(*p).unwrap())
                .collect_vec(),
        )
        .unwrap(),
        tracked: FilesMatcher::new(
            tracked
                .iter()
                .map(|p| RepoPath::from_internal_string(p).unwrap()),
        ),
        options,
        read_ignore: &read_ignore,
        directories: BTreeMap::new(),
        candidates: Vec::new(),
    };
    walker
        .scan_directory(RepoPath::root(), options.base_ignores.clone(), false)
        .unwrap();
    run(&walker);
}

fn execute(walker: &CleanWalker) -> Vec<String> {
    let mut paths = Vec::new();
    walker
        .execute(|path| {
            paths.push(path.as_internal_file_string().to_string());
            Ok(())
        })
        .unwrap();
    paths
}

#[test]
fn ignored_content_preserves_tracked_paths_and_missing_descendants() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for path in [
        "tracked",
        "keep",
        "remove",
        "parent/extra",
        "replaced/extra",
    ] {
        write(root, path);
    }
    let options = options("*\n!keep\n", &EverythingMatcher, "", false);
    with_plan(
        root,
        &["tracked", "parent/missing", "replaced"],
        &options,
        |walker| {
            assert_eq!(execute(walker), ["parent/extra", "remove"]);
        },
    );
    for path in ["tracked", "keep", "parent", "replaced/extra"] {
        assert!(root.join(path).exists(), "{path}");
    }
}

#[test]
fn preview_matches_removal_order_and_keeps_empty_current_directory() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for path in ["out/a", "out/sub/b", "other/file"] {
        write(root, path);
    }
    let matcher = PrefixMatcher::new([RepoPath::from_internal_string("out").unwrap()]);
    let mut options = options("out/\nother/\n", &matcher, "out", true);
    let mut preview = Vec::new();
    with_plan(root, &[], &options, |walker| preview = execute(walker));
    assert_eq!(preview, ["out/a", "out/sub"]);
    assert!(root.join("out/sub/b").exists());
    options.dry_run = false;
    with_plan(root, &[], &options, |walker| {
        assert_eq!(execute(walker), preview);
    });
    assert!(root.join("out").is_dir());
    assert!(root.join("other/file").exists());
}

#[test]
fn nested_repositories_and_metadata_survive_ignored_parents() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for path in [
        ".kk/state",
        ".jj/state",
        ".git",
        "out/plain/file",
        "out/kk/.kk/state",
        "out/jj/.jj",
        "out/git/.git",
        "out/git/keep",
        "out/bare/HEAD",
        "out/bare/objects/data",
        "out/bare/refs/main",
    ] {
        write(root, path);
    }
    with_plan(
        root,
        &[],
        &options("*", &EverythingMatcher, "", false),
        |walker| {
            assert_eq!(execute(walker), ["out/plain"]);
        },
    );
    assert!(root.join("out/git/keep").exists());
    assert!(root.join(".kk/state").exists());
}

#[test]
fn ignored_directory_does_not_read_its_own_negations() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "out/file");
    fs::write(root.join("out/.gitignore"), "!file\n").unwrap();
    with_plan(
        root,
        &[],
        &options("out/", &EverythingMatcher, "", false),
        |walker| {
            execute(walker);
        },
    );
    assert!(!root.join("out").exists());
}

#[test]
fn newly_added_content_prevents_directory_removal() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "out/a");
    with_plan(
        root,
        &[],
        &options("out/", &EverythingMatcher, "", false),
        |walker| {
            write(root, "out/new");
            let mut removed = Vec::new();
            assert!(
                walker
                    .execute(|path| {
                        removed.push(path.as_internal_file_string().to_string());
                        Ok(())
                    })
                    .is_err()
            );
            assert_eq!(removed, ["out/a"]);
        },
    );
    assert!(root.join("out/new").exists());
}

#[test]
fn new_repository_boundary_stops_deletion() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "out/a");
    with_plan(
        root,
        &[],
        &options("out/", &EverythingMatcher, "", false),
        |walker| {
            write(root, "out/.git");
            assert!(
                walker
                    .execute(|_| panic!("must not remove anything"))
                    .is_err()
            );
        },
    );
    assert!(root.join("out/a").exists());
}

#[cfg(unix)]
#[test]
fn replaced_parent_symlink_cannot_delete_external_content() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let external = temp.path().join("external");
    write(&root, "out/a");
    write(&external, "a");
    with_plan(
        &root,
        &[],
        &options("out/", &EverythingMatcher, "", false),
        |walker| {
            fs::rename(root.join("out"), root.join("moved")).unwrap();
            symlink(&external, root.join("out")).unwrap();
            assert!(
                walker
                    .execute(|_| panic!("must not remove anything"))
                    .is_err()
            );
        },
    );
    assert!(external.join("a").exists());
    assert!(root.join("moved/a").exists());
}

#[cfg(unix)]
#[test]
fn links_are_removed_without_following_targets() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let external = temp.path().join("external");
    fs::create_dir(&root).unwrap();
    write(&external, "a");
    symlink(&external, root.join("link")).unwrap();
    symlink("missing", root.join("dangling")).unwrap();
    with_plan(
        &root,
        &[],
        &options("*", &EverythingMatcher, "", false),
        |walker| {
            assert_eq!(execute(walker), ["dangling", "link"]);
        },
    );
    assert!(external.join("a").exists());
}

#[cfg(unix)]
#[test]
fn ignored_sockets_are_unlinked_without_opening_them() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir(root.join("out")).unwrap();
    let _listener = std::os::unix::net::UnixListener::bind(root.join("out/socket")).unwrap();
    with_plan(
        root,
        &[],
        &options("out/", &EverythingMatcher, "", false),
        |walker| {
            assert_eq!(execute(walker), ["out"]);
        },
    );
    assert!(!root.join("out").exists());
}

#[test]
fn aliases_of_recorded_files_are_protected() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "tracked");
    fs::hard_link(root.join("tracked"), root.join("alias")).unwrap();
    with_plan(
        root,
        &["tracked"],
        &options("*", &EverythingMatcher, "", false),
        |walker| {
            assert!(execute(walker).is_empty());
        },
    );
    assert!(root.join("alias").exists());
}

#[test]
fn complete_directory_is_reported_once_and_partial_selection_stays_separate() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for file in 0..100 {
        write(root, &format!("out/sub/file-{file}"));
    }
    write(root, "out/keep");
    let matcher = FilesMatcher::new([RepoPath::from_internal_string("out/sub/file-0").unwrap()]);
    with_plan(root, &[], &options("out/", &matcher, "", false), |walker| {
        assert_eq!(execute(walker), ["out/sub/file-0"]);
    });
    assert!(root.join("out/sub/file-1").exists());
    assert!(root.join("out/keep").exists());

    let mut settings = options("out/", &EverythingMatcher, "", true);
    with_plan(root, &[], &settings, |walker| {
        assert_eq!(execute(walker), ["out"]);
    });
    assert!(root.join("out/sub/file-1").exists());
    settings.dry_run = false;
    with_plan(root, &[], &settings, |walker| {
        assert_eq!(execute(walker), ["out"]);
    });
    assert!(!root.join("out").exists());
}

#[test]
fn failed_directory_reports_completed_children_and_preserves_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write(root, "out/a/file");
    write(root, "out/b");
    with_plan(
        root,
        &[],
        &options("out/", &EverythingMatcher, "", false),
        |walker| {
            fs::rename(root.join("out/b"), root.join("saved")).unwrap();
            write(root, "out/b");
            let mut removed = Vec::new();
            let error = walker
                .execute(|path| {
                    removed.push(path.as_internal_file_string().to_string());
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(removed, ["out/a"]);
            assert!(matches!(error, CleanError::Io { path, .. } if path == root.join("out/b")));
        },
    );
    assert!(root.join("out/b").exists());
    assert!(root.join("saved").exists());
}

#[cfg(unix)]
#[test]
fn replaced_directory_inside_group_cannot_follow_external_symlink() {
    use std::os::unix::fs::symlink;

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("root");
    let external = temp.path().join("external");
    write(&root, "out/sub/file");
    write(&external, "file");
    with_plan(
        &root,
        &[],
        &options("out/", &EverythingMatcher, "", false),
        |walker| {
            fs::rename(root.join("out/sub"), root.join("saved")).unwrap();
            symlink(&external, root.join("out/sub")).unwrap();
            assert!(
                walker
                    .execute(|_| panic!("must not remove anything"))
                    .is_err()
            );
        },
    );
    assert!(external.join("file").exists());
    assert!(root.join("saved/file").exists());
}
