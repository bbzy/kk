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

//! Git LFS payload cache and working-copy conversions.

use std::fs;
use std::fs::File;
use std::io;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Mutex;

use bstr::BStr;
use bstr::BString;
use futures::AsyncRead;
use futures::AsyncReadExt as _;
use futures::io::AllowStdIo;
use tempfile::NamedTempFile;

use jj_core::backend::TreeValue;
use jj_local_util::file_util;
use crate::git_backend::GitBackend;
use jj_core::matchers::EverythingMatcher;

use futures::StreamExt as _;
const POINTER_LIMIT: u64 = 1024;
#[cfg(test)]
const VERSION: &str = "https://git-lfs.github.com/spec/v1";

pub use jj_core::lfs_pointer::Pointer;

/// The payload cache shared with the external git-lfs client.
#[derive(Clone, Debug)]
pub struct Cache {
    root: PathBuf,
}

impl Cache {
    /// Root directory for cached payloads.
    pub fn root(&self) -> &Path { &self.root }

    /// Resolves `lfs.storage` relative to the actual backing Git repository.
    pub fn from_backend(backend: &GitBackend) -> io::Result<Self> {
        let repo = backend.git_repo();
        let storage = repo.config_snapshot().string("lfs.storage");
        let root = match storage {
            Some(value) => backend
                .git_repo_path()
                .join(file_util::path_from_bytes(&value).map_err(io::Error::other)?),
            None => backend.git_repo_path().join("lfs"),
        };
        Ok(Self { root })
    }

    /// Returns the git-lfs-compatible sharded path for a payload.
    pub fn object_path(&self, pointer: &Pointer) -> PathBuf {
        let hex = pointer.oid.to_string();
        self.root
            .join("objects")
            .join(&hex[..2])
            .join(&hex[2..4])
            .join(hex)
    }

    /// Opens and verifies a cached payload. Missing payloads remain pointers.
    pub fn open(&self, pointer: &Pointer) -> io::Result<Option<File>> {
        if !pointer.can_materialize() {
            return Ok(None);
        }

        let path = self.object_path(pointer);
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err),
        };
        if !metadata.is_file() || metadata.len() != pointer.size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Invalid LFS object at {}: expected {} bytes",
                    path.display(),
                    pointer.size
                ),
            ));
        }

        let mut file = File::open(&path)?;
        let mut hash = gix::hash::hasher(gix::hash::Kind::Sha256);
        let mut buffer = [0; 65536];
        let mut size = 0;
        loop {
            let count = file.read(&mut buffer)?;
            if count == 0 {
                break;
            }

            hash.update(&buffer[..count]);
            size += count as u64;
        }

        if size != pointer.size || hash.try_finalize().map_err(io::Error::other)? != pointer.oid {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("LFS object failed SHA-256 verification: {}", path.display()),
            ));
        }

        file.rewind()?;
        Ok(Some(file))
    }

    /// Streams contents into the payload cache and returns the stored pointer.
    /// Existing pointers are preserved byte-for-byte, including unknown keys.
    pub async fn clean(
        &self,
        contents: &mut (dyn AsyncRead + Send + Unpin),
    ) -> io::Result<Vec<u8>> {
        let mut prefix = Vec::new();
        contents
            .take(POINTER_LIMIT)
            .read_to_end(&mut prefix)
            .await?;
        if prefix.is_empty() || Pointer::parse(&prefix).is_some() {
            return Ok(prefix);
        }

        let temporary_dir = self.root.join("tmp");
        fs::create_dir_all(&temporary_dir)?;
        let mut temporary = NamedTempFile::new_in(temporary_dir)?;
        let mut hash = gix::hash::hasher(gix::hash::Kind::Sha256);
        hash.update(&prefix);
        temporary.write_all(&prefix)?;
        let mut size = prefix.len() as u64;
        let mut buffer = [0; 65536];
        loop {
            let count = contents.read(&mut buffer).await?;
            if count == 0 {
                break;
            }

            hash.update(&buffer[..count]);
            temporary.write_all(&buffer[..count])?;
            size += count as u64;
        }

        let pointer = Pointer::new(hash.try_finalize().map_err(io::Error::other)?, size);
        let path = self.object_path(&pointer);
        fs::create_dir_all(path.parent().expect("object path has parent shards"))?;
        temporary.as_file_mut().sync_all()?;
        match temporary.persist_noclobber(&path) {
            Ok(_) => {}
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {
                self.open(&pointer)?;
            }
            Err(err) => return Err(err.error),
        }

        Ok(pointer.encode())
    }

    /// Converts a pointer reader into a verified cached payload reader.
    /// Non-pointer contents and unavailable objects pass through unchanged.
    pub async fn smudge(
        &self,
        mut contents: Pin<Box<dyn AsyncRead + Send>>,
    ) -> io::Result<Pin<Box<dyn AsyncRead + Send>>> {
        let mut prefix = Vec::new();
        (&mut contents)
            .take(POINTER_LIMIT)
            .read_to_end(&mut prefix)
            .await?;
        if let Some(pointer) = Pointer::parse(&prefix)
            && let Some(file) = self.open(&pointer)?
        {
            return Ok(Box::pin(AllowStdIo::new(file)));
        }

        Ok(Box::pin(futures::io::Cursor::new(prefix).chain(contents)))
    }
}

/// Attribute and cache state for one snapshot or checkout operation.
pub struct WorkingCopyConversion {
    pub cache: Cache,
    repo: gix::ThreadSafeRepository,
    attributes: Mutex<gix::worktree::Stack>,
    previous_attributes: Option<Mutex<gix::worktree::Stack>>,
    local_attributes: Option<(PathBuf, Vec<u8>)>,
    case: gix::worktree::glob::pattern::Case,
}

impl WorkingCopyConversion {
    pub async fn new(
        store: &Store,
        root: &Path,
        tree: &MergedTree,
        source: Source,
    ) -> io::Result<Option<Self>> {
        let Some(backend) = store.backend_impl::<GitBackend>() else {
            return Ok(None);
        };
        let mut repo = backend.git_repo();
        repo.set_workdir(Some(root.to_owned())).map_err(io::Error::other)?;
        let index = gix::index::State::new(repo.object_hash());
        let globals = repo
            .attributes_only(&index, source)
            .map_err(io::Error::other)?
            .detach();
        let mut mappings = Vec::new();
        let mut entries = tree.entries_matching(&EverythingMatcher);
        while let Some((path, value)) = entries.next().await {
            if path
                .split()
                .is_none_or(|(_, name)| name.as_internal_str() != ".gitattributes")
            {
                continue;
            }

            let value = value.map_err(io::Error::other)?;
            // Like Git's attribute lookup on an unmerged index, fall back to
            // the first side. Snapshot still prefers the working attributes.
            let value = value.as_normal().or_else(|| value.adds().flatten().next());
            if let Some(TreeValue::File { id, .. }) = value {
                use jj_core::object_id::ObjectId as _;
                mappings.push((
                    BString::from(path.as_internal_file_string()),
                    gix::ObjectId::from_hex(id.hex().as_bytes()).map_err(io::Error::other)?,
                ));
            }
        }

        mappings.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let case = if repo
            .config_snapshot()
            .boolean("core.ignorecase")
            .unwrap_or(false)
        {
            gix::worktree::glob::pattern::Case::Fold
        } else {
            gix::worktree::glob::pattern::Case::Sensitive
        };
        let previous_attributes = if matches!(source, Source::WorktreeThenIdMapping) {
            let previous = repo
                .attributes_only(&index, Source::IdMapping)
                .map_err(io::Error::other)?
                .detach();
            Some(Mutex::new(gix::worktree::Stack::new(
                root,
                previous.state().clone(),
                case,
                Vec::new(),
                mappings.clone(),
            )))
        } else {
            None
        };
        let attributes =
            gix::worktree::Stack::new(root, globals.state().clone(), case, Vec::new(), mappings);
        let local_path = repo.common_dir().join("info/attributes");
        let local_attributes = match fs::read(&local_path) {
            Ok(bytes) => Some((local_path, bytes)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        Ok(Some(Self {
            cache: Cache::from_backend(backend)?,
            repo: repo.into_sync(),
            attributes: Mutex::new(attributes),
            previous_attributes,
            local_attributes,
            case,
        }))
    }

    pub fn matches(&self, path: &RepoPath) -> io::Result<bool> {
        self.matches_stack(&self.attributes, path)
    }

    pub fn attributes_changed(&self, path: &RepoPath) -> io::Result<bool> {
        if let Some(previous) = &self.previous_attributes {
            return Ok(self.matches(path)? != self.matches_stack(previous, path)?);
        }

        Ok(false)
    }

    fn matches_stack(
        &self,
        attributes: &Mutex<gix::worktree::Stack>,
        path: &RepoPath,
    ) -> io::Result<bool> {
        let repo = self.repo.to_thread_local();
        let mut stack = attributes
            .lock()
            .map_err(|_| io::Error::other("LFS attribute lock poisoned"))?;
        let mut outcome = gix::attrs::search::Outcome::default();
        stack
            .at_path(path.as_internal_file_string(), None, &repo.objects)?
            .matching_attributes(&mut outcome);
        // gix keeps info/attributes in its root stack, so nested files can
        // override it. Apply it last, using the root macro definitions already
        // loaded by this stack, to retain Git's highest-priority local rules.
        if let Some((source, bytes)) = &self.local_attributes {
            let mut collection = stack.attributes_collection().clone();
            let mut search = gix::attrs::Search::default();
            search.add_patterns_buffer(bytes, source.clone(), None, &mut collection, true).map_err(io::Error::other)?;
            let mut local = gix::attrs::search::Outcome::default();
            local.initialize(&collection);
            search.pattern_matching_relative_path(
                BStr::new(path.as_internal_file_string()),
                self.case,
                Some(false),
                &mut local,
            );
            if let Some(attribute) = local
                .iter()
                .find(|attribute| attribute.assignment.name.as_str() == "filter")
            {
                return Ok(attribute
                    .assignment
                    .state
                    .as_bstr()
                    .is_some_and(|value| value == "lfs"));
            }
        }

        Ok(outcome.iter().any(|attribute| {
            attribute.assignment.name.as_str() == "filter"
                && attribute
                    .assignment
                    .state
                    .as_bstr()
                    .is_some_and(|value| value == "lfs")
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pollster::FutureExt as _;

    const ABC_OID: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    #[test]
    fn pointer_validation_and_extensions() {
        let bytes = format!("version {VERSION}\noid sha256:{ABC_OID}\nsize 3\n");
        let pointer = Pointer::parse(bytes.as_bytes()).unwrap();
        assert_eq!(pointer.size, 3);
        assert_eq!(pointer.encode(), bytes.as_bytes());
        for invalid in [
            bytes.replace("sha256:", "sha1:"),
            bytes.replace("size 3", "size -1"),
            bytes.replace("size 3", "size 18446744073709551616"),
            bytes.replace("oid sha256:", "oid  sha256:"),
            format!("{bytes}size 3\n"),
            bytes.replace(VERSION, "https://example.com/spec/v1"),
        ] {
            assert!(Pointer::parse(invalid.as_bytes()).is_none(), "{invalid}");
        }

        let extended = bytes.replace(
            "oid sha256:",
            &format!("ext-0-transform sha256:{ABC_OID}\nmetadata retained\noid sha256:"),
        );
        let pointer = Pointer::parse(extended.as_bytes()).unwrap();
        assert!(!pointer.can_materialize());
        assert_eq!(pointer.encode(), extended.as_bytes());
        assert!(
            Pointer::parse(
                bytes
                    .replace(VERSION, "https://hawser.github.com/spec/v1")
                    .as_bytes()
            )
            .is_some()
        );
        assert!(
            Pointer::parse(bytes.replace(VERSION, "http://git-media.io/v/2").as_bytes()).is_some()
        );
        assert!(
            Pointer::parse(
                bytes
                    .replace(VERSION, "https://git-lfs.github.com/spec/v1/")
                    .as_bytes()
            )
            .is_none()
        );
    }

    #[test]
    fn cache_hashing_preservation_and_corruption() -> crate::tests::TestResult {
        let directory = crate::tests::new_temp_dir();
        let cache = Cache {
            root: directory.path().join("lfs"),
        };
        let encoded = cache.clean(&mut b"abc".as_slice()).block_on()?;
        let pointer = Pointer::parse(&encoded).unwrap();
        assert_eq!(pointer.oid.to_string(), ABC_OID);
        assert_eq!(
            cache.object_path(&pointer),
            cache.root.join("objects/ba/78").join(ABC_OID)
        );
        assert_eq!(cache.clean(&mut encoded.as_slice()).block_on()?, encoded);
        assert_eq!(cache.clean(&mut b"abc".as_slice()).block_on()?, encoded);
        let mut restored = Vec::new();
        cache
            .smudge(Box::pin(futures::io::Cursor::new(encoded.clone())))
            .block_on()?
            .read_to_end(&mut restored)
            .block_on()?;
        assert_eq!(restored, b"abc");
        let extension = String::from_utf8(encoded.clone())?.replace(
            "oid sha256:",
            &format!("ext-0-transform sha256:{ABC_OID}\noid sha256:"),
        );
        assert_eq!(
            cache.clean(&mut extension.as_bytes()).block_on()?,
            extension.as_bytes()
        );

        fs::write(cache.object_path(&pointer), b"xyz")?;
        assert_eq!(
            cache.open(&pointer).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(cache.clean(&mut b"abc".as_slice()).block_on().is_err());
        fs::remove_file(cache.object_path(&pointer))?;
        let mut missing = Vec::new();
        cache
            .smudge(Box::pin(futures::io::Cursor::new(encoded.clone())))
            .block_on()?
            .read_to_end(&mut missing)
            .block_on()?;
        assert_eq!(missing, encoded);
        assert!(cache.clean(&mut b"".as_slice()).block_on()?.is_empty());
        Ok(())
    }

    #[test]
    fn large_content_is_streamed_without_eol_conversion() -> crate::tests::TestResult {
        let directory = crate::tests::new_temp_dir();
        let cache = Cache {
            root: directory.path().join("lfs"),
        };
        let bytes = b"one\r\ntwo\r\n\0".repeat(100000);
        let encoded = cache.clean(&mut bytes.as_slice()).block_on()?;
        assert!(encoded.len() < POINTER_LIMIT as usize);
        let pointer = Pointer::parse(&encoded).unwrap();
        let mut payload = Vec::new();
        cache.open(&pointer)?.unwrap().read_to_end(&mut payload)?;
        assert_eq!(payload, bytes);
        Ok(())
    }
}
