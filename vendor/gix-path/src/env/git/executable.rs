use std::{
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, Read},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[derive(Debug, PartialEq)]
pub(super) struct NativeGit {
    pub executable: PathBuf,
    pub path: OsString,
}

/// Returns an executable and child PATH override only when Git resolves to a non-native wrapper.
pub(super) fn native_git_override(path: &OsStr, cwd: &Path) -> Option<NativeGit> {
    let mut found_wrapper = false;
    for directory in env::split_paths(path) {
        let candidate = cwd.join(&directory).join(super::EXE_NAME);
        let Ok(metadata) = fs::metadata(&candidate) else {
            continue;
        };
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            continue;
        }
        // If the first executable cannot be inspected, preserve normal lookup.
        let native = is_native_binary(&candidate).ok()?;
        if !found_wrapper {
            if native {
                return None;
            }
            found_wrapper = true;
        } else if native {
            // Keep every original entry for any helpers used by the binary.
            let path = env::join_paths(std::iter::once(directory).chain(env::split_paths(path))).ok()?;
            return Some(NativeGit {
                executable: candidate,
                path,
            });
        }
    }
    None
}

fn is_native_binary(path: &Path) -> io::Result<bool> {
    let mut header = [0; 4];
    match fs::File::open(path)?.read_exact(&mut header) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(false),
        Err(err) => return Err(err),
    }
    Ok(header.starts_with(b"MZ")
        || matches!(
            &header,
            b"\x7fELF"
                | b"\xfe\xed\xfa\xce"
                | b"\xce\xfa\xed\xfe"
                | b"\xfe\xed\xfa\xcf"
                | b"\xcf\xfa\xed\xfe"
                | b"\xca\xfe\xba\xbe"
                | b"\xbe\xba\xfe\xca"
                | b"\xca\xfe\xba\xbf"
                | b"\xbf\xba\xfe\xca"
        ))
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::symlink, path::PathBuf};

    use super::*;

    fn git(directory: &Path, contents: &[u8], mode: u32) -> PathBuf {
        fs::create_dir_all(directory).unwrap();
        let path = directory.join("git");
        fs::write(&path, contents).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    #[test]
    fn native_first_keeps_path_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let native = temp.path().join("native");
        let wrapper = temp.path().join("wrapper");
        git(&native, b"\x7fELF", 0o755);
        git(&wrapper, b"#!/bin/sh\nexit 1\n", 0o755);
        let path = env::join_paths([native, wrapper]).unwrap();
        assert_eq!(native_git_override(&path, temp.path()), None);
    }

    #[test]
    fn wrapper_first_prefers_later_native_and_preserves_original_entries() {
        let temp = tempfile::tempdir().unwrap();
        let wrapper = temp.path().join("wrapper");
        let second_wrapper = temp.path().join("second wrapper");
        let native = temp.path().join("native git");
        git(&wrapper, b"#!/bin/sh\nexit 1\n", 0o755);
        git(&second_wrapper, b"exec /some/git\n", 0o755);
        git(&native, b"\x7fELF", 0o755);
        let path = env::join_paths([&wrapper, &second_wrapper, &native]).unwrap();
        let expected = env::join_paths([&native, &wrapper, &second_wrapper, &native]).unwrap();
        assert_eq!(
            native_git_override(&path, temp.path()),
            Some(NativeGit {
                executable: native.join("git"),
                path: expected
            })
        );
    }

    #[test]
    fn wrapper_without_native_keeps_path_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        git(temp.path(), b"#!/bin/sh\nexit 1\n", 0o755);
        assert_eq!(native_git_override(temp.path().as_os_str(), temp.path()), None);
    }

    #[test]
    fn missing_git_keeps_path_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        assert_eq!(native_git_override(temp.path().as_os_str(), temp.path()), None);
    }

    #[test]
    fn non_executable_files_and_directories_do_not_count_as_wrappers() {
        let temp = tempfile::tempdir().unwrap();
        let non_executable = temp.path().join("non-executable");
        let directory = temp.path().join("directory");
        let native = temp.path().join("native");
        git(&non_executable, b"#!/bin/sh\nexit 1\n", 0o644);
        fs::create_dir_all(directory.join("git")).unwrap();
        git(&native, b"\x7fELF", 0o755);
        let path = env::join_paths([non_executable, directory, native]).unwrap();
        assert_eq!(native_git_override(&path, temp.path()), None);
    }

    #[test]
    fn symlinks_are_classified_by_their_target() {
        let temp = tempfile::tempdir().unwrap();
        let native = temp.path().join("native");
        let link = temp.path().join("link");
        let wrapper = temp.path().join("wrapper");
        let binary = git(&native, b"\x7fELF", 0o755);
        git(&wrapper, b"#!/bin/sh\nexit 1\n", 0o755);
        fs::create_dir_all(&link).unwrap();
        symlink(binary, link.join("git")).unwrap();
        let path = env::join_paths([&link, &wrapper, &native]).unwrap();
        assert_eq!(native_git_override(&path, temp.path()), None);
        fs::remove_file(link.join("git")).unwrap();
        symlink(wrapper.join("git"), link.join("git")).unwrap();
        let expected = env::join_paths([&native, &link, &wrapper, &native]).unwrap();
        assert_eq!(
            native_git_override(&path, temp.path()),
            Some(NativeGit {
                executable: native.join("git"),
                path: expected
            })
        );
    }

    #[test]
    fn relative_and_empty_entries_use_the_child_working_directory() {
        let temp = tempfile::tempdir().unwrap();
        git(temp.path(), b"#!/bin/sh\nexit 1\n", 0o755);
        git(&temp.path().join("native"), b"\x7fELF", 0o755);
        let path = env::join_paths(["", "native"]).unwrap();
        let expected = env::join_paths(["native", "", "native"]).unwrap();
        assert_eq!(
            native_git_override(&path, temp.path()),
            Some(NativeGit {
                executable: temp.path().join("native/git"),
                path: expected
            })
        );
    }

    #[test]
    fn recognizes_native_formats_and_rejects_text() {
        let temp = tempfile::tempdir().unwrap();
        for header in [
            b"\x7fELF",
            b"\xfe\xed\xfa\xce",
            b"\xce\xfa\xed\xfe",
            b"\xfe\xed\xfa\xcf",
            b"\xcf\xfa\xed\xfe",
            b"\xca\xfe\xba\xbe",
            b"\xbe\xba\xfe\xca",
            b"\xca\xfe\xba\xbf",
            b"\xbf\xba\xfe\xca",
            b"MZ\x90\0",
        ] {
            assert!(is_native_binary(&git(temp.path(), header, 0o755)).unwrap());
        }
        for text in [b"".as_slice(), b"#!/bin/sh", b"exec git", b"#!"] {
            assert!(!is_native_binary(&git(temp.path(), text, 0o755)).unwrap());
        }
    }
}
