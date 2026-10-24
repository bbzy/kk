// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use futures::StreamExt as _;
use futures::TryStreamExt as _;
use itertools::Itertools as _;
use pollster::FutureExt as _;
use thiserror::Error;

use super::LockedLocalWorkingCopy;
use super::RESERVED_DIR_NAMES;
use super::read_gitignore;
use super::reject_reserved_existing_path;
use jj_core::backend::BackendError;
use jj_local_util::file_util::FileIdentity;
use jj_working_copy::gitignore::GitIgnoreError;
use jj_working_copy::gitignore::GitIgnoreFile;
use jj_core::matchers::FilesMatcher;
use jj_core::matchers::Matcher;
use jj_core::matchers::PrefixMatcher;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_core::repo_path::RepoPathComponent;
use jj_working_copy::working_copy::CheckoutError;
use jj_working_copy::working_copy::LockedWorkingCopy as _;
use jj_working_copy::working_copy::SnapshotError;
use jj_working_copy::working_copy::WorkingCopyStateError;

const BARE_REPOSITORY_ENTRIES: &[&str] = &["HEAD", "objects", "refs"];

/// Selection and preview settings for cleaning ignored files.
pub struct CleanOptions<'a> {
    /// Ignore rules inherited from outside the working tree.
    pub base_ignores: Arc<GitIgnoreFile>,
    /// Paths selected for cleaning.
    pub matcher: &'a dyn Matcher,
    /// Directory containing the caller, which must not itself be removed.
    pub current_directory: &'a RepoPath,
    /// Report candidates without deleting them.
    pub dry_run: bool,
}

/// Failure to scan or remove ignored content. Earlier removals are not rolled back.
#[derive(Debug, Error)]
pub enum CleanError {
    /// A filesystem operation failed at the named path.
    #[error("Failed to clean {path}")]
    Io {
        /// Path being inspected or removed.
        path: PathBuf,
        /// Underlying filesystem error.
        source: io::Error,
    },
    /// Recorded tree could not be read.
    #[error(transparent)]
    Backend(#[from] BackendError),
    /// Ignore rules could not be read.
    #[error(transparent)]
    Ignore(#[from] GitIgnoreError),
    /// Sparse ignore-file fallback could not be read.
    #[error(transparent)]
    Snapshot(#[from] SnapshotError),
    /// Working-copy metadata could not be read.
    #[error(transparent)]
    State(#[from] WorkingCopyStateError),
    /// A path could not be validated against protected metadata.
    #[error(transparent)]
    Path(#[from] CheckoutError),
}

impl CleanError {
    fn io(path: impl Into<PathBuf>, source: io::Error) -> Self {
        Self::Io {
            path: path.into(),
            source,
        }
    }
}

struct Candidate {
    path: RepoPathBuf,
    #[cfg(not(unix))]
    identity: FileIdentity,
    metadata: fs::Metadata,
    children: Vec<Self>,
}

type IgnoreReader<'a> = dyn Fn(&Path, &RepoPath) -> Result<Option<Vec<u8>>, SnapshotError> + 'a;

struct CleanWalker<'a> {
    root: &'a Path,
    tracked: FilesMatcher,
    tracked_identities: HashSet<FileIdentity>,
    options: &'a CleanOptions<'a>,
    read_ignore: &'a IgnoreReader<'a>,
    directories: BTreeMap<RepoPathBuf, FileIdentity>,
    candidates: Vec<Candidate>,
}

impl LockedLocalWorkingCopy {
    /// Scans ignored, untracked content before removing any paths.
    ///
    /// Keeps the working-copy lock throughout scanning and deletion. Does not
    /// snapshot, change the recorded tree, or write working-copy metadata.
    /// Reports whole removable directories once, or individual files otherwise.
    /// On failure, reports completed removals before returning the error.
    pub fn clean_ignored(
        &self,
        options: &CleanOptions,
        report: impl FnMut(&RepoPath) -> io::Result<()>,
    ) -> Result<(), CleanError> {
        let root = self
            .wc
            .working_copy_path
            .canonicalize()
            .map_err(|err| CleanError::io(&self.wc.working_copy_path, err))?;
        let tracked: Vec<_> = self
            .old_tree
            .entries()
            .map(|(path, value)| value.map(|_| path))
            .try_collect().block_on()?;
        let sparse = PrefixMatcher::new(self.sparse_patterns()?);
        let read_ignore = |disk_dir: &Path, repo_dir: &RepoPath| {
            read_gitignore(
                &self.wc.store,
                &self.old_tree,
                &sparse,
                disk_dir,
                repo_dir,
                RepoPathComponent::new(".gitignore").expect("static component"),
            )
            .block_on()
        };
        let mut walker = CleanWalker {
            root: &root,
            tracked_identities: tracked_identities(&root, &tracked)?,
            tracked: FilesMatcher::new(tracked),
            options,
            read_ignore: &read_ignore,
            directories: BTreeMap::new(),
            candidates: Vec::new(),
        };
        walker.scan_directory(RepoPath::root(), options.base_ignores.clone(), false)?;
        walker.execute(report)
    }
}

impl CleanWalker<'_> {
    // Returns whether the directory will become empty and itself be removed.
    fn scan_directory(
        &mut self,
        dir: &RepoPath,
        mut ignores: Arc<GitIgnoreFile>,
        ignored: bool,
    ) -> Result<bool, CleanError> {
        let disk = dir.to_fs_path_unchecked(self.root);
        let identity =
            FileIdentity::from_symlink_path(&disk).map_err(|err| CleanError::io(&disk, err))?;
        self.directories.insert(dir.to_owned(), identity);
        if !ignored && let Some(contents) = (self.read_ignore)(&disk, dir)? {
            ignores = ignores.chain(dir, &disk.join(".gitignore"), &contents)?;
        }

        let entries = fs::read_dir(&disk)
            .and_then(|entries| entries.try_collect::<_, Vec<_>, _>())
            .map_err(|err| CleanError::io(&disk, err))?;
        let first_candidate = self.candidates.len();
        let mut empty = true;
        for entry in entries.into_iter().sorted_by_key(|entry| entry.file_name()) {
            let name = entry.file_name();
            let name = name.to_str().ok_or_else(|| {
                CleanError::io(
                    entry.path(),
                    io::Error::new(io::ErrorKind::InvalidData, "Non-UTF-8 filename"),
                )
            })?;
            let component = RepoPathComponent::new(name).map_err(|err| {
                CleanError::io(
                    entry.path(),
                    io::Error::new(io::ErrorKind::InvalidData, err),
                )
            })?;
            let path = dir.join(component);
            if RESERVED_DIR_NAMES.contains(&name) || self.tracked.matches(&path) {
                empty = false;
                continue;
            }
            match reject_reserved_existing_path(&entry.path()) {
                Ok(()) => {}
                Err(CheckoutError::ReservedPathComponent { .. }) => {
                    empty = false;
                    continue;
                }
                Err(err) => return Err(err.into()),
            }
            let metadata = fs::symlink_metadata(entry.path())
                .map_err(|err| CleanError::io(entry.path(), err))?;
            // A different spelling can name a recorded path on a case-insensitive
            // filesystem. Protect that entry instead of treating it as untracked.
            if self.tracked.visit(&path).is_nothing()
                && self.tracked_identities.contains(
                    &FileIdentity::from_symlink_path(entry.path())
                        .map_err(|err| CleanError::io(entry.path(), err))?,
                )
            {
                empty = false;
                continue;
            }
            let remove = if metadata.is_dir() {
                if (self.options.matcher.visit(&path).is_nothing()
                    && !self.options.matcher.matches(&path))
                    || contains_repository(&entry.path())
                        .map_err(|err| CleanError::io(entry.path(), err))?
                {
                    false
                } else {
                    self.scan_directory(
                        &path,
                        ignores.clone(),
                        ignored || ignores.matches_dir(&path),
                    )?
                }
            } else if self.tracked.visit(&path).is_nothing()
                && self.options.matcher.matches(&path)
                && (ignored || ignores.matches_file(&path))
            {
                self.push_candidate(path, metadata, Vec::new())?;
                true
            } else {
                false
            };
            empty &= remove;
        }

        let remove = empty
            && ignored
            && self.options.matcher.matches(dir)
            && self.tracked.visit(dir).is_nothing()
            && !self.options.current_directory.starts_with(dir);
        if remove {
            let metadata = fs::symlink_metadata(&disk).map_err(|err| CleanError::io(&disk, err))?;
            let children = self.candidates.split_off(first_candidate);
            self.push_candidate(dir.to_owned(), metadata, children)?;
        }
        Ok(remove)
    }

    fn push_candidate(
        &mut self,
        path: RepoPathBuf,
        metadata: fs::Metadata,
        children: Vec<Candidate>,
    ) -> Result<(), CleanError> {
        let disk = path.to_fs_path_unchecked(self.root);
        #[cfg(not(unix))]
        let identity =
            FileIdentity::from_symlink_path(&disk).map_err(|err| CleanError::io(&disk, err))?;
        // Revalidate the entry without following a link before saving it.
        reject_reserved_existing_path(&disk)?;
        self.candidates.push(Candidate {
            path,
            #[cfg(not(unix))]
            identity,
            metadata,
            children,
        });
        Ok(())
    }

    fn execute(
        &self,
        mut report: impl FnMut(&RepoPath) -> io::Result<()>,
    ) -> Result<(), CleanError> {
        for candidate in &self.candidates {
            if self.options.dry_run {
                report(&candidate.path).map_err(|err| {
                    CleanError::io(candidate.path.to_fs_path_unchecked(self.root), err)
                })?;
            } else {
                let mut removed = Vec::new();
                let result = self.remove_candidate(candidate, &mut removed);
                for path in removed {
                    report(path)
                        .map_err(|err| CleanError::io(path.to_fs_path_unchecked(self.root), err))?;
                }
                result?;
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    fn remove_candidate<'a>(
        &self,
        candidate: &'a Candidate,
        removed: &mut Vec<&'a RepoPath>,
    ) -> Result<(), CleanError> {
        use rustix::fs::Mode;
        use rustix::fs::OFlags;
        use rustix::fs::open;

        // Resolve ancestors once for the whole directory task. Descendants use
        // these handles, never a symlink that may have replaced a scanned path.
        let parent = (|| -> io::Result<_> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut parent = fs::File::from(open(self.root, flags, Mode::empty())?);
            self.check_directory_identity(RepoPath::root(), &parent)?;
            let mut path = RepoPathBuf::root();
            for component in candidate
                .path
                .parent()
                .expect("candidate is not root")
                .components()
            {
                path = path.join(component);
                parent = self.open_directory(&path, &parent)?;
            }
            Ok(parent)
        })()
        .map_err(|err| CleanError::io(candidate.path.to_fs_path_unchecked(self.root), err))?;
        self.remove_candidate_at(candidate, &parent, removed)
    }

    #[cfg(unix)]
    fn open_directory(&self, path: &RepoPath, parent: &fs::File) -> io::Result<fs::File> {
        use rustix::fs::AtFlags;
        use rustix::fs::Mode;
        use rustix::fs::OFlags;
        use rustix::fs::openat;
        use rustix::fs::statat;

        let (_, name) = path.split().expect("directory is not root");
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let directory = fs::File::from(openat(
            parent,
            name.as_internal_str(),
            flags,
            Mode::empty(),
        )?);
        self.check_directory_identity(path, &directory)?;
        for marker in RESERVED_DIR_NAMES {
            match statat(&directory, *marker, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => return Err(changed_path()),
                Err(rustix::io::Errno::NOENT) => {}
                Err(err) => return Err(err.into()),
            }
        }
        for entry in BARE_REPOSITORY_ENTRIES {
            match statat(&directory, *entry, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(_) => {}
                Err(rustix::io::Errno::NOENT) => return Ok(directory),
                Err(err) => return Err(err.into()),
            }
        }
        Err(changed_path())
    }

    #[cfg(unix)]
    fn remove_candidate_at<'a>(
        &self,
        candidate: &'a Candidate,
        parent: &fs::File,
        removed: &mut Vec<&'a RepoPath>,
    ) -> Result<(), CleanError> {
        use std::os::unix::fs::MetadataExt as _;

        use rustix::fs::AtFlags;
        use rustix::fs::statat;
        use rustix::fs::unlinkat;

        let first_removed = removed.len();
        let io_error = |err| CleanError::io(candidate.path.to_fs_path_unchecked(self.root), err);
        if candidate.metadata.is_dir() {
            let directory = self
                .open_directory(&candidate.path, parent)
                .map_err(io_error)?;
            for child in &candidate.children {
                self.remove_candidate_at(child, &directory, removed)?;
            }
        }
        let (_, name) = candidate.path.split().expect("candidate is not root");
        let stat = statat(parent, name.as_internal_str(), AtFlags::SYMLINK_NOFOLLOW)
            .map_err(|err| io_error(err.into()))?;
        // libc's device and inode types differ across Unix platforms.
        #[allow(clippy::unnecessary_cast)]
        let same_file = stat.st_dev as u64 == candidate.metadata.dev()
            && stat.st_ino as u64 == candidate.metadata.ino();
        if !same_file {
            return Err(io_error(changed_path()));
        }
        // Only remove scanned entries. A new child makes REMOVEDIR fail instead
        // of being swept up by an unrestricted recursive directory deletion.
        let flags = if candidate.metadata.is_dir() {
            AtFlags::REMOVEDIR
        } else {
            AtFlags::empty()
        };
        unlinkat(parent, name.as_internal_str(), flags).map_err(|err| io_error(err.into()))?;
        removed.truncate(first_removed);
        removed.push(&candidate.path);
        Ok(())
    }

    #[cfg(unix)]
    fn check_directory_identity(&self, path: &RepoPath, directory: &fs::File) -> io::Result<()> {
        let identity = FileIdentity::from_file(directory.try_clone()?)?;
        if self.directories.get(path) != Some(&identity) {
            return Err(changed_path());
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn remove_candidate<'a>(
        &self,
        candidate: &'a Candidate,
        removed: &mut Vec<&'a RepoPath>,
    ) -> Result<(), CleanError> {
        let first_removed = removed.len();
        for child in &candidate.children {
            self.remove_candidate(child, removed)?;
        }
        self.remove_single_candidate(candidate)
            .map_err(|err| CleanError::io(candidate.path.to_fs_path_unchecked(self.root), err))?;
        removed.truncate(first_removed);
        removed.push(&candidate.path);
        Ok(())
    }

    #[cfg(not(unix))]
    fn check_candidate_ancestors(&self, candidate: &Candidate) -> io::Result<()> {
        for path in candidate
            .path
            .parent()
            .expect("candidate is not root")
            .ancestors()
        {
            let disk = path.to_fs_path_unchecked(self.root);
            let metadata = fs::symlink_metadata(&disk)?;
            if !metadata.is_dir()
                || metadata.is_symlink()
                || self.directories.get(path) != Some(&FileIdentity::from_symlink_path(&disk)?)
                || (!path.is_root() && contains_repository(&disk)?)
            {
                return Err(changed_path());
            }
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn remove_single_candidate(&self, candidate: &Candidate) -> io::Result<()> {
        self.check_candidate_ancestors(candidate)?;
        let disk = candidate.path.to_fs_path_unchecked(self.root);
        if FileIdentity::from_symlink_path(&disk)? != candidate.identity {
            return Err(changed_path());
        }
        let is_directory = candidate.metadata.is_dir();
        #[cfg(windows)]
        let is_directory = {
            use std::os::windows::fs::FileTypeExt as _;
            is_directory || candidate.metadata.file_type().is_symlink_dir()
        };
        if is_directory {
            fs::remove_dir(&disk)
        } else {
            fs::remove_file(&disk)
        }
    }
}

fn contains_repository(dir: &Path) -> io::Result<bool> {
    for marker in RESERVED_DIR_NAMES {
        match fs::symlink_metadata(dir.join(marker)) {
            Ok(_) => return Ok(true),
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    // Bare Git repositories have no .git entry. Conservatively preserve their
    // layout as well, without invoking Git or requiring the Git backend.
    for entry in BARE_REPOSITORY_ENTRIES {
        match fs::symlink_metadata(dir.join(entry)) {
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

fn tracked_identities(
    root: &Path,
    paths: &[RepoPathBuf],
) -> Result<HashSet<FileIdentity>, CleanError> {
    let mut identities = HashSet::new();
    let mut visited = HashSet::new();
    for path in paths.iter().flat_map(|path| path.ancestors()) {
        if path.is_root() || !visited.insert(path) {
            continue;
        }
        let disk = path
            .to_fs_path(root)
            .map_err(|err| CleanError::io(root, io::Error::new(io::ErrorKind::InvalidData, err)))?;
        match FileIdentity::from_symlink_path(&disk) {
            Ok(identity) => {
                identities.insert(identity);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) => {}
            Err(err) => return Err(CleanError::io(disk, err)),
        }
    }
    Ok(identities)
}

fn changed_path() -> io::Error {
    io::Error::other("Path changed or became a repository during cleaning; retry after checking it")
}

#[cfg(test)]
mod tests;
