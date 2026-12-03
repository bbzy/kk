// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::os::fd::OwnedFd;
use std::os::unix::ffi::OsStringExt as _;
use std::path::Path;
use std::sync::OnceLock;

use rustix::fs::{self, AtFlags, Mode, OFlags};

use super::{FileStates, FileType, RESERVED_DIR_NAMES};
use jj_core::repo_path::{RepoPath, RepoPathBuf, RepoPathComponent};
use jj_local_util::file_util::is_case_insensitive;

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

/// Immediate tracked directories. Skip entire ranges of descendants at once.
fn tracked_directories<'a>(
    dir: &RepoPath,
    states: FileStates<'a>,
) -> impl Iterator<Item = &'a str> {
    let prefix_len = dir.as_internal_file_string().len() + usize::from(!dir.is_root());
    let entries = states.data;
    let mut start = 0;
    std::iter::from_fn(move || {
        while start < entries.len() {
            let tail = entries.entry(start).path.get(prefix_len..).unwrap_or("");
            start += 1;
            if let Some((name, _)) = tail.split_once('/') {
                start += entries.slice(start..entries.len()).partition_point(|path| {
                    path.get(prefix_len..)
                        .and_then(|tail| tail.strip_prefix(name))
                        .is_some_and(|suffix| suffix.starts_with('/'))
                });
                return Some(name);
            }
        }
        None
    })
}

fn directory_identity_matches(
    fd: &OwnedFd,
    actual: &OsStr,
    tracked: &str,
    deleted_event: bool,
) -> bool {
    let stat = |name: &OsStr| fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW);
    match (stat(actual), stat(tracked.as_ref())) {
        (Ok(a), Ok(b)) => {
            fs::FileType::from_raw_mode(a.st_mode).is_dir()
                && a.st_dev == b.st_dev
                && a.st_ino == b.st_ino
        }
        // A monitor may report the last disk spelling after the directory has
        // been removed. Include the tracked spelling in the deletion matcher.
        (Err(rustix::io::Errno::NOENT), Err(rustix::io::Errno::NOENT)) => {
            deleted_event
                && actual
                    .to_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(tracked))
        }
        _ => false,
    }
}

type Entries = Vec<(std::fs::DirEntry, OsString)>;
type Child = std::sync::Arc<SharedDirectory>;
type Routes = HashMap<OsString, Vec<(RepoPathBuf, Option<Child>)>>;

/// One physical directory can supply several independent logical directory visits.
/// Share its enumeration, but keep each visit's matcher, ignores and attributes.
#[derive(Debug)]
pub(super) struct SharedDirectory {
    physical: RepoPathBuf,
    parents: Vec<RepoPathBuf>,
    entries: OnceLock<std::io::Result<Entries>>,
    routes: OnceLock<Routes>,
}

pub(super) fn read_entries(path: &Path) -> std::io::Result<Entries> {
    std::fs::read_dir(path)?
        .map(|entry| {
            let entry = entry?;
            let name = entry.file_name();
            Ok((entry, name))
        })
        .collect()
}

impl SharedDirectory {
    pub(super) fn entries(&self, disk: &Path) -> std::io::Result<&Entries> {
        self.entries
            .get_or_init(|| read_entries(disk))
            .as_ref()
            .map_err(|err| std::io::Error::new(err.kind(), err.to_string()))
    }

    pub(super) fn routes(
        &self,
        working_copy: &Path,
        states: FileStates<'_>,
        entries: &Entries,
    ) -> &Routes {
        self.routes.get_or_init(|| {
            routes(
                working_copy,
                &self.physical,
                &self.parents,
                states,
                entries,
                true,
            )
        })
    }
}

// Only missing tracked spellings with a plausible disk candidate require I/O.
pub(super) fn routes(
    working_copy: &Path,
    physical: &RepoPath,
    parents: &[RepoPathBuf],
    states: FileStates<'_>,
    entries: &Entries,
    shared: bool,
) -> Routes {
    // d_type is already available from readdir on APFS. A directory containing
    // only leaves cannot have an observed child directory alias.
    if !shared
        && !entries
            .iter()
            .any(|(entry, _)| entry.file_type().is_ok_and(|kind| kind.is_dir()))
    {
        return Routes::new();
    }
    let names = OnceLock::new();
    let fd = OnceLock::new();
    let mut aliases: HashMap<&OsStr, Vec<RepoPathBuf>> = HashMap::new();
    for parent in parents {
        for tracked in tracked_directories(parent, states.prefixed(parent)) {
            if names
                .get_or_init(|| {
                    entries
                        .iter()
                        .map(|(_, name)| name.as_os_str())
                        .collect::<HashSet<_>>()
                })
                .contains(OsStr::new(tracked))
                || RESERVED_DIR_NAMES.contains(&tracked)
            {
                continue;
            }
            for (entry, actual) in entries {
                if is_possible_spelling(actual, tracked)
                    && entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && !actual
                        .to_str()
                        .is_some_and(|s| RESERVED_DIR_NAMES.contains(&s))
                    && fd
                        .get_or_init(|| {
                            open_directory(working_copy, physical)
                                .ok()
                                .filter(is_case_insensitive)
                        })
                        .as_ref()
                        .is_some_and(|fd| directory_identity_matches(fd, actual, tracked, false))
                {
                    aliases
                        .entry(actual)
                        .or_default()
                        .push(parent.join(RepoPathComponent::new(tracked).unwrap()));
                    break;
                }
            }
        }
    }
    let mut result = Routes::new();
    if !shared && aliases.is_empty() {
        return result;
    }
    let file_aliases: Vec<_> = parents
        .iter()
        .map(|_| DirectoryAliases::default())
        .collect();
    for (entry, actual) in entries {
        let Some(name) = actual.to_str().and_then(|s| RepoPathComponent::new(s).ok()) else {
            continue;
        };
        let alternate = aliases.remove(actual.as_os_str());
        if !shared && alternate.is_none() {
            continue;
        }
        let disk_path = physical.join(name);
        let directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
        let mut paths = alternate.unwrap_or_default();
        for (parent, aliases) in parents.iter().zip(&file_aliases) {
            let path = parent.join(name);
            if !states.prefixed(&path).is_empty() {
                paths.push(path);
            } else if shared
                && entry.file_type().is_ok_and(|kind| kind.is_file())
                && let Some(spelling) = aliases.resolve(
                    parent,
                    working_copy,
                    states.prefixed(parent),
                    name.as_internal_str(),
                )
            {
                paths.push(parent.join(RepoPathComponent::new(spelling).unwrap()));
            }
        }
        if (directory || paths.is_empty()) && !paths.contains(&disk_path) {
            paths.push(disk_path.clone());
        }
        let child = (directory && (paths.len() > 1 || paths[0] != disk_path)).then(|| {
            std::sync::Arc::new(SharedDirectory {
                physical: disk_path,
                parents: paths.clone(),
                entries: OnceLock::new(),
                routes: OnceLock::new(),
            })
        });
        result.insert(
            actual.clone(),
            paths
                .into_iter()
                .map(|path| (path, child.clone()))
                .collect(),
        );
    }
    result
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

/// A snapshot from an older client may contain both logical spellings of a
/// directory entry. Removing one can unlink the only physical copy of the other.
pub(super) fn missing_retained_files(
    deleted: &HashSet<RepoPathBuf>,
    working_copy: &Path,
    states: FileStates<'_>,
) -> Vec<RepoPathBuf> {
    let mut parents = HashMap::new();
    let mut missing = Vec::new();
    for path in deleted {
        let Some((parent, name)) = path.split() else {
            continue;
        };
        let alternatives = parents.entry(parent).or_insert_with(|| {
            add_monitor_aliases(vec![parent.to_owned()], working_copy, states)
        });
        // The original spelling is always first.
        for directory in alternatives.iter().skip(1) {
            let candidate = directory.join(name);
            if !deleted.contains(&candidate)
                && states.contains_path(&candidate)
                && candidate.to_fs_path(working_copy).is_ok_and(|disk| {
                    disk.symlink_metadata()
                        .is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound)
                })
            {
                missing.push(candidate);
            }
        }
    }
    missing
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
    let mut children = HashMap::new();
    let mut alternate_dirs = HashMap::new();
    for path in &paths {
        if states.contains_path(path) {
            continue;
        }
        let mut prefixes = vec![RepoPathBuf::root()];
        let mut components = path.components().peekable();
        while let Some(name) = components.next() {
            let mut next = Vec::new();
            for prefix in prefixes {
                let exact = prefix.join(name);
                let alternatives = alternate_dirs.entry(exact.clone()).or_insert_with(|| {
                    let tracked = children.entry(prefix.clone()).or_insert_with(|| {
                        tracked_directories(&prefix, states.prefixed(&prefix)).collect::<Vec<_>>()
                    });
                    let fd = OnceLock::new();
                    tracked
                        .iter()
                        .copied()
                        .filter(|tracked| {
                            *tracked != name.as_internal_str()
                                && !RESERVED_DIR_NAMES.contains(tracked)
                                && is_possible_spelling(OsStr::new(name.as_internal_str()), tracked)
                                && fd
                                    .get_or_init(|| {
                                        open_directory(working_copy, &prefix)
                                            .ok()
                                            .filter(is_case_insensitive)
                                    })
                                    .as_ref()
                                    .is_some_and(|fd| {
                                        directory_identity_matches(fd, name.as_internal_str().as_ref(), tracked, true)
                                    })
                        })
                        .map(|tracked| prefix.join(RepoPathComponent::new(tracked).unwrap()))
                        .collect::<Vec<_>>()
                });
                next.extend(alternatives.iter().cloned());
                if components.peek().is_none() {
                    let (states, aliases) = directory_aliases
                        .entry(prefix.clone())
                        .or_insert_with(|| (states.prefixed(&prefix), DirectoryAliases::default()));
                    if let Some(canonical) =
                        aliases.resolve(&prefix, working_copy, *states, name.as_internal_str())
                    {
                        next.push(prefix.join(RepoPathComponent::new(canonical).unwrap()));
                    }
                }
                next.push(exact);
            }
            prefixes = next;
        }
        canonical_paths.extend(prefixes.into_iter().filter(|candidate| candidate != path));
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
