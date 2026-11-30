// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::os::fd::{AsRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;
use std::sync::OnceLock;

use rustix::fs::{self, AtFlags, Mode, OFlags};

use super::{FileStates, FileType, RESERVED_DIR_NAMES};
use jj_core::repo_path::{RepoPath, RepoPathBuf, RepoPathComponent};

#[derive(Eq)]
struct AsciiSpelling<'a>(&'a str);

impl PartialEq for AsciiSpelling<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.0.eq_ignore_ascii_case(other.0)
    }
}

impl Hash for AsciiSpelling<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.len().hash(state);
        for byte in self.0.bytes() {
            byte.to_ascii_lowercase().hash(state);
        }
    }
}

#[derive(Default)]
pub(super) struct DirectoryAliases<'a> {
    ascii_spellings: OnceLock<Option<HashSet<AsciiSpelling<'a>>>>,
    aliases: OnceLock<HashMap<OsString, &'a str>>,
}

impl<'a> DirectoryAliases<'a> {
    pub(super) fn resolve(
        &self,
        dir: &RepoPath,
        working_copy: &Path,
        states: FileStates<'a>,
        name: &str,
    ) -> Option<&'a str> {
        if let Some(aliases) = self.aliases.get() {
            return aliases.get(OsStr::new(name)).copied();
        }
        if name.is_ascii()
            && self
                .ascii_spellings
                .get_or_init(|| {
                    tracked_regular_names(dir, states)
                        .map(|name| name.is_ascii().then_some(AsciiSpelling(name)))
                        .collect()
                })
                .as_ref()
                .is_some_and(|spellings| !spellings.contains(&AsciiSpelling(name)))
        {
            return None;
        }
        self.aliases
            .get_or_init(|| file_aliases(dir, working_copy, states))
            .get(OsStr::new(name))
            .copied()
    }
}

fn tracked_regular_names<'a>(
    dir: &RepoPath,
    states: FileStates<'a>,
) -> impl Iterator<Item = &'a str> {
    let prefix_len = dir.as_internal_file_string().len() + usize::from(!dir.is_root());
    let entries = states.data;
    let mut start = 0;
    std::iter::from_fn(move || {
        while start < entries.len() {
            let entry = entries.entry(start);
            let tail = entry.path.get(prefix_len..).unwrap_or("");
            if let Some((name, _)) = tail.split_once('/') {
                // Descendants share a contiguous path prefix.
                start += entries.slice(start..entries.len()).partition_point(|path| {
                    path.get(prefix_len..)
                        .and_then(|tail| tail.strip_prefix(name))
                        .is_some_and(|suffix| suffix.starts_with('/'))
                });
                continue;
            }
            start += 1;
            if !tail.is_empty()
                && !RESERVED_DIR_NAMES.contains(&tail)
                && matches!(entry.file_state().file_type, FileType::Normal { .. })
            {
                return Some(tail);
            }
        }
        None
    })
}

fn is_possible_spelling(actual: &OsStr, tracked: &str) -> bool {
    // For two ASCII names, only case changes are in scope. Filesystem-specific
    // aliases such as short names are separate names. If either name is
    // non-ASCII, leave folding and normalization to the filesystem.
    actual.to_str().is_some_and(|actual| {
        !actual.is_ascii() || !tracked.is_ascii() || actual.eq_ignore_ascii_case(tracked)
    })
}

fn open_directory(working_copy: &Path, dir: &RepoPath) -> rustix::io::Result<OwnedFd> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut fd = fs::open(working_copy, flags, Mode::empty())?;
    // A stale monitor event can refer to a directory replaced by a symlink.
    // Open each component without following links, then keep all lookups relative to the fd.
    for component in dir.components() {
        let name = component
            .to_fs_name()
            .map_err(|_| rustix::io::Errno::INVAL)?;
        fd = fs::openat(&fd, name, flags, Mode::empty())?;
    }
    Ok(fd)
}

#[allow(unsafe_code)]
fn is_case_insensitive(dir: &OwnedFd) -> bool {
    // SAFETY: The owned directory descriptor stays open for the duration of the call.
    (unsafe { libc::fpathconf(dir.as_raw_fd(), libc::_PC_CASE_SENSITIVE) }) == 0
}

/// Finds tracked regular files whose recorded spelling resolves to a different
/// directory entry. Returns no alias when either spelling is ambiguous.
fn file_aliases<'a>(
    dir: &RepoPath,
    working_copy: &Path,
    states: FileStates<'a>,
) -> HashMap<OsString, &'a str> {
    let mut aliases = HashMap::new();
    if states.is_empty() {
        return aliases;
    }
    let Ok(fd) = open_directory(working_copy, dir) else {
        return aliases;
    };
    if !is_case_insensitive(&fd) {
        return aliases;
    }
    let Ok(names) = fs::Dir::read_from(&fd).and_then(|entries| {
        entries
            .map(|entry| {
                entry.map(|entry| {
                    let name = OsString::from_vec(entry.file_name().to_bytes().to_vec());
                    (name, entry.ino())
                })
            })
            .collect::<rustix::io::Result<HashMap<_, _>>>()
    }) else {
        return aliases;
    };

    let mut missing = HashMap::new();
    for tail in tracked_regular_names(dir, states) {
        if names.contains_key(OsStr::new(tail)) {
            continue;
        }
        if let Ok(metadata) = fs::statat(&fd, tail, AtFlags::SYMLINK_NOFOLLOW)
            && fs::FileType::from_raw_mode(metadata.st_mode).is_file()
        {
            missing
                .entry(metadata.st_ino)
                .and_modify(|candidate| *candidate = None)
                .or_insert(Some((tail, metadata.st_dev)));
        }
    }
    if missing.is_empty() {
        return aliases;
    }

    let mut observed = HashMap::new();
    for (name, inode) in names {
        if missing.contains_key(&inode) {
            observed
                .entry(inode)
                .and_modify(|candidate| *candidate = None)
                .or_insert(Some(name));
        }
    }
    for (inode, actual) in observed {
        if let (Some(actual), Some((tracked, dev))) = (actual, missing[&inode])
            && is_possible_spelling(&actual, tracked)
            && fs::statat(&fd, actual.as_os_str(), AtFlags::SYMLINK_NOFOLLOW).is_ok_and(
                |metadata| {
                    fs::FileType::from_raw_mode(metadata.st_mode).is_file()
                        && metadata.st_ino == inode
                        && metadata.st_dev == dev
                },
            )
        {
            aliases.insert(actual, tracked);
        }
    }
    aliases
}

/// Keeps the original monitor notifications and adds recorded spellings for
/// aliases, including when the monitor reports only the new spelling.
pub(super) fn add_monitor_aliases(
    mut paths: Vec<RepoPathBuf>,
    working_copy: &Path,
    states: FileStates<'_>,
) -> Vec<RepoPathBuf> {
    let mut directory_aliases = HashMap::new();
    let mut canonical_paths = Vec::new();
    for path in &paths {
        if states.contains_path(path) {
            continue;
        }
        let Some((dir, name)) = path.split() else {
            continue;
        };
        let (states, aliases) = directory_aliases
            .entry(dir)
            .or_insert_with(|| (states.prefixed(dir), DirectoryAliases::default()));
        if let Some(canonical) = aliases.resolve(dir, working_copy, *states, name.as_internal_str())
        {
            canonical_paths.push(dir.join(RepoPathComponent::new(canonical).unwrap()));
        }
    }
    if !canonical_paths.is_empty() {
        let unique: HashSet<&RepoPath> = paths.iter().map(AsRef::as_ref).collect();
        canonical_paths.retain(|path| !unique.contains(path.as_ref()));
        canonical_paths.sort_unstable();
        canonical_paths.dedup();
        paths.extend(canonical_paths);
    }
    paths
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn test_open_case_alias_directory_rejects_symlink_ancestors() {
        let temp = tempfile::tempdir().unwrap();
        let worktree = temp.path().join("worktree");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(worktree.join("parent/real/nested")).unwrap();
        std::fs::create_dir_all(outside.join("nested")).unwrap();
        symlink(&outside, worktree.join("parent/link")).unwrap();

        let dir = |path| RepoPath::from_internal_string(path).unwrap();
        assert!(open_directory(&worktree, dir("parent/real/nested")).is_ok());
        assert!(open_directory(&worktree, dir("parent/link")).is_err());
        assert!(open_directory(&worktree, dir("parent/link/nested")).is_err());
        assert!(open_directory(&worktree, dir("../outside/nested")).is_err());
    }
}
