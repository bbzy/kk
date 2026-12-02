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

//! Rebuildable repository data, independent of the algorithms that produce it.
//!
//! A namespace identifies one value type and one immutable semantic context.
//! Missing or damaged data is never an authoritative negative answer. Callers
//! own dependency fingerprints, computation, and publication of complete results.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::fs;
use std::io;
use std::io::BufWriter;
use std::io::Read as _;
use std::io::Seek as _;
use std::io::SeekFrom;
use std::io::Write as _;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use blake2::Blake2b512;
use blake2::Digest as _;
use serde::Deserialize;
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::content_hash::ContentHash;
use crate::hex_util;

/// Location of derived data shared by all workspaces of a repository.
#[derive(Clone, Debug)]
pub struct DerivedDataStore {
    repo_path: PathBuf,
    sqlite: Option<Arc<crate::lfs_cache::LfsCache>>,
}

/// A typed, sharded map of completed results in one semantic context.
#[derive(Debug)]
pub struct DerivedData<V> {
    repo_path: PathBuf,
    directory: PathBuf,
    shards: Mutex<HashMap<String, CachedShard<V>>>,
    sqlite: Option<SqliteNamespace>,
}

#[derive(Debug)]
struct SqliteNamespace {
    cache: Arc<crate::lfs_cache::LfsCache>,
    name: String,
    context: String,
    storage_name: String,
}

/// Content address of an immutable derived-data block.
#[derive(
    Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Deserialize, Serialize, ContentHash,
)]
pub struct DataId(String);

/// Exclusive ownership of a computation key, released even after a crash.
#[derive(Debug)]
pub struct ComputationGuard {
    _file: fs::File,
}

#[derive(Deserialize, Serialize)]
struct Shard<V> {
    entries: BTreeMap<String, V>,
    checksum: String,
}

#[derive(Debug)]
struct CachedShard<V> {
    entries: BTreeMap<String, V>,
    pending: BTreeMap<String, V>,
    checksum: Option<String>,
    write_token: Arc<()>,
}

impl<V> Default for CachedShard<V> {
    fn default() -> Self {
        Self {
            entries: BTreeMap::new(),
            pending: BTreeMap::new(),
            checksum: None,
            write_token: Arc::new(()),
        }
    }
}

impl<V> CachedShard<V> {
    fn get(&self, key: &str) -> Option<&V> {
        self.pending.get(key).or_else(|| self.entries.get(key))
    }
}

impl DerivedDataStore {
    /// Creates a handle without accessing or creating directories.
    pub fn new(repo_path: PathBuf) -> Self {
        Self {
            repo_path,
            sqlite: None,
        }
    }

    /// Creates an LFS-only SQLite store; other derived-data clients retain their format.
    pub fn new_lfs(repo_path: PathBuf) -> Self {
        Self {
            sqlite: Some(Arc::new(crate::lfs_cache::LfsCache::new(repo_path.clone()))),
            repo_path,
        }
    }

    /// Uses the owner's database for LFS tables while isolating module namespaces.
    pub fn new_lfs_shared(repo_path: PathBuf, database: PathBuf, module: &str) -> Self {
        Self {
            sqlite: Some(Arc::new(crate::lfs_cache::LfsCache::new_shared(
                repo_path.clone(),
                database,
                module,
            ))),
            repo_path,
        }
    }

    /// Attaches a module handle from its command's owner cache pool.
    pub fn with_lfs_cache(repo_path: PathBuf, cache: Arc<crate::lfs_cache::LfsCache>) -> Self {
        Self {
            repo_path,
            sqlite: Some(cache),
        }
    }

    /// Returns the LFS database handle for directory indexes.
    pub fn lfs_cache(&self) -> Option<&Arc<crate::lfs_cache::LfsCache>> {
        self.sqlite.as_ref()
    }

    /// Commits staged blocks and all namespaced values in one transaction.
    pub fn publish_batch(&self, batch: crate::lfs_cache::Batch) -> io::Result<()> {
        match &self.sqlite {
            Some(cache) => cache.publish(batch),
            None => Ok(()),
        }
    }

    /// Opens a namespace without creating it. Names and contexts are components.
    ///
    /// The caller must change the context when the value format or meaning
    /// changes. Separate namespaces must not share a directory across value types.
    /// Keys must be nonempty and have a fixed width within a namespace.
    pub fn namespace<V>(&self, name: &str, context: &str) -> io::Result<DerivedData<V>>
    where
        V: DeserializeOwned + Serialize + ContentHash,
    {
        for component in [name, context] {
            if component.is_empty()
                || Path::new(component).components().count() != 1
                || !matches!(
                    Path::new(component).components().next(),
                    Some(Component::Normal(_))
                )
            {
                return Err(io::Error::other("invalid derived-data namespace component"));
            }
        }
        let directory = self.repo_path.join(name).join(context);
        if let Some(cache) = &self.sqlite {
            if let Err(err) = cache.migrate::<V>(name, context, &directory) {
                tracing::debug!(%err, name, context, "could not import legacy LFS cache");
            }
        }
        Ok(DerivedData {
            repo_path: self.repo_path.clone(),
            directory: self.repo_path.join(name).join(context),
            shards: Mutex::new(HashMap::new()),
            sqlite: self.sqlite.as_ref().map(|cache| SqliteNamespace {
                cache: cache.clone(),
                name: name.to_owned(),
                context: context.to_owned(),
                storage_name: cache.storage_namespace(name).into_owned(),
            }),
        })
    }

    /// Publishes a complete immutable block before indexes may reference it.
    pub fn write_block(&self, bytes: &[u8]) -> io::Result<DataId> {
        let id = DataId::for_bytes(bytes);
        if let Some(cache) = &self.sqlite {
            cache.stage_block(id.0.as_bytes(), bytes.to_vec());
            return Ok(id);
        }
        let path = self.block_path(&id)?;
        if fs::read(&path).is_ok_and(|existing| existing == bytes) {
            return Ok(id);
        }
        let directory = path.parent().expect("block path has a parent");
        create_directories(&self.repo_path, directory)?;
        let mut file = tempfile::NamedTempFile::new_in(directory)?;
        file.write_all(bytes)?;
        file.persist(path).map_err(|err| err.error)?;
        Ok(id)
    }

    /// Reads and verifies a block. Any failure is a cache miss.
    pub fn read_block(&self, id: &DataId) -> Option<Vec<u8>> {
        if let Some(cache) = &self.sqlite {
            if let Some(bytes) = cache.read_block(id.0.as_bytes()) {
                return (DataId::for_bytes(&bytes) == *id).then_some(bytes);
            }
            let bytes = fs::read(self.block_path(id).ok()?).ok()?;
            if DataId::for_bytes(&bytes) != *id {
                return None;
            }
            cache.stage_block(id.0.as_bytes(), bytes.clone());
            return Some(bytes);
        }
        let bytes = fs::read(self.block_path(id).ok()?).ok()?;
        (DataId::for_bytes(&bytes) == *id).then_some(bytes)
    }

    fn block_path(&self, id: &DataId) -> io::Result<PathBuf> {
        if id.0.len() != 128
            || !id
                .0
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err(io::Error::other("invalid derived-data block ID"));
        }
        Ok(self
            .repo_path
            .join("derived-data")
            .join("blocks")
            .join(&id.0[..2])
            .join(&id.0))
    }
}

impl DataId {
    /// Computes a block's identity without requiring successful persistence.
    pub fn for_bytes(bytes: &[u8]) -> Self {
        Self(hex_util::encode_hex(&Blake2b512::digest(bytes)))
    }
}

impl<V: Clone + ContentHash + DeserializeOwned + Serialize> DerivedData<V> {
    /// Reads a completed result, or returns `None` if it must be computed.
    pub fn get(&self, key: &[u8]) -> Option<V> {
        if let Some(scope) = &self.sqlite {
            let bytes = scope
                .cache
                .get_scoped(&scope.storage_name, &scope.context, key)?;
            return serde_json::from_slice(&bytes).ok();
        }
        let key = hex_util::encode_hex(key);
        let shard = key.get(..2)?;
        self.shards
            .lock()
            .unwrap()
            .entry(shard.to_owned())
            .or_insert_with(|| read_shard(&self.directory.join(shard)).unwrap_or_default())
            .get(&key)
            .cloned()
    }

    /// Reads keys in input order, loading each shard at most once per handle.
    pub fn get_many<'a>(&self, keys: impl IntoIterator<Item = &'a [u8]>) -> Vec<Option<V>> {
        if self.sqlite.is_some() {
            return keys.into_iter().map(|key| self.get(key)).collect();
        }
        let mut shards = self.shards.lock().unwrap();
        keys.into_iter()
            .map(|key| {
                let key = hex_util::encode_hex(key);
                let shard = key.get(..2)?;
                shards
                    .entry(shard.to_owned())
                    .or_insert_with(|| read_shard(&self.directory.join(shard)).unwrap_or_default())
                    .get(&key)
                    .cloned()
            })
            .collect()
    }

    /// Drops the read snapshot, for example after waiting for another producer.
    pub fn refresh(&self) {
        if let Some(scope) = &self.sqlite {
            scope.cache.refresh_namespace(&scope.name, &scope.context);
        }
        self.shards.lock().unwrap().clear();
    }

    /// Publishes one result immediately. A failed write still updates memory.
    pub fn put(&self, key: &[u8], value: V) -> io::Result<()> {
        self.put_many([(key, value)])
    }

    /// Merges a batch with concurrent publications, writing each shard once.
    ///
    /// Only call after all blocks referenced by these values were published.
    /// Persistence errors are reported to the caller, who may continue with its
    /// already-computed result. Neither calculation nor transport runs under a lock.
    pub fn put_many<'a>(&self, entries: impl IntoIterator<Item = (&'a [u8], V)>) -> io::Result<()> {
        if let Some(scope) = &self.sqlite {
            let mut batch = crate::lfs_cache::Batch::default();
            self.put_many_in(&mut batch, entries)?;
            return scope.cache.publish(batch);
        }
        let mut updates: BTreeMap<String, BTreeMap<String, V>> = BTreeMap::new();
        for (key, value) in entries {
            let key = hex_util::encode_hex(key);
            let shard = key
                .get(..2)
                .ok_or_else(|| io::Error::other("empty derived-data key"))?;
            updates
                .entry(shard.to_owned())
                .or_default()
                .insert(key, value);
        }
        if updates.is_empty() {
            return Ok(());
        }
        let write_token = Arc::new(());
        {
            let mut shards = self.shards.lock().unwrap();
            for (shard, entries) in &updates {
                let cached = shards
                    .entry(shard.clone())
                    .or_insert_with(|| read_shard(&self.directory.join(shard)).unwrap_or_default());
                cached.pending.extend(entries.clone());
                cached.write_token = write_token.clone();
            }
        }
        create_directories(&self.repo_path, &self.directory)?;
        for (shard, updates) in updates {
            let lock = open_lock(&self.directory.join(format!("{shard}.lock")))?;
            lock.lock()?;
            let path = self.directory.join(&shard);
            let expected = self
                .shards
                .lock()
                .unwrap()
                .get(&shard)
                .and_then(|cached| cached.checksum.clone());
            // The trailer identifies a previously verified immutable snapshot.
            // Check it under the publication lock before reusing that snapshot.
            let unchanged = expected
                .as_deref()
                .is_some_and(|checksum| matches_checksum(&path, checksum));
            let (reused, mut pending) = {
                let shards = self.shards.lock().unwrap();
                match shards.get(&shard) {
                    Some(cached) => (
                        (unchanged && cached.checksum == expected).then(|| cached.entries.clone()),
                        cached.pending.clone(),
                    ),
                    None => (None, BTreeMap::new()),
                }
            };
            let mut entries =
                reused.unwrap_or_else(|| read_shard(&path).unwrap_or_default().entries);
            // Preserve earlier failed publications. This call's values win in
            // publication order if another local writer has queued the same key.
            pending.extend(updates);
            entries.extend(pending);
            let checksum = checksum(&entries);
            let published = Shard { entries, checksum };
            let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
            {
                let mut writer = BufWriter::new(file.as_file_mut());
                serde_json::to_writer(&mut writer, &published)?;
                writer.flush()?;
            }
            file.persist(path).map_err(|err| err.error)?;
            if let Some(cached) = self.shards.lock().unwrap().get_mut(&shard) {
                if Arc::ptr_eq(&cached.write_token, &write_token) {
                    cached.entries = published.entries;
                    cached.pending.clear();
                    cached.checksum = Some(published.checksum);
                } else {
                    // A newer local writer still owns the pending overlay.
                    // Keep it and reload the published base on its next write.
                    cached.checksum = None;
                }
            }
        }
        Ok(())
    }

    /// Publishes independent shards concurrently, retaining the normal per-shard
    /// merge and failure behavior. Small batches use the sequential writer.
    pub fn put_many_parallel<'a>(
        &self,
        entries: impl IntoIterator<Item = (&'a [u8], V)>,
    ) -> io::Result<()>
    where
        V: Send,
    {
        if self.sqlite.is_some() {
            return self.put_many(entries);
        }
        let mut shards: BTreeMap<u8, Vec<(&[u8], V)>> = BTreeMap::new();
        for (key, value) in entries {
            let shard = *key
                .first()
                .ok_or_else(|| io::Error::other("empty derived-data key"))?;
            shards.entry(shard).or_default().push((key, value));
        }
        if shards.len() < 16 {
            return self.put_many(shards.into_values().flatten());
        }

        let workers = std::thread::available_parallelism()
            .map_or(1, |count| count.get())
            .min(4);
        if workers == 1 {
            return self.put_many(shards.into_values().flatten());
        }
        let mut batches: Vec<Vec<_>> = (0..workers).map(|_| Vec::new()).collect();
        for (index, entries) in shards.into_values().enumerate() {
            batches[index % workers].extend(entries);
        }
        std::thread::scope(|scope| {
            let writers: Vec<_> = batches
                .into_iter()
                .map(|batch| scope.spawn(move || self.put_many(batch)))
                .collect();
            let mut result = Ok(());
            for writer in writers {
                let written = writer.join().expect("derived-data writer panicked");
                if result.is_ok() {
                    result = written;
                }
            }
            result
        })
    }

    /// Adds this namespace's updates to an LFS transaction.
    pub fn put_many_in<'a>(
        &self,
        batch: &mut crate::lfs_cache::Batch,
        entries: impl IntoIterator<Item = (&'a [u8], V)>,
    ) -> io::Result<()> {
        if let Some(scope) = &self.sqlite {
            for (key, value) in entries {
                if key.is_empty() {
                    return Err(io::Error::other("empty derived-data key"));
                }
                batch.put(
                    &scope.name,
                    &scope.context,
                    key,
                    serde_json::to_vec(&value)?,
                );
            }
            Ok(())
        } else {
            self.put_many(entries)
        }
    }

    /// Waits for exclusive computation ownership. Refresh and recheck afterward.
    ///
    /// This is independent of shard publication locks. Callers must not acquire
    /// nested claims or hold publication locks while computing dependencies.
    pub fn claim(&self, key: &[u8]) -> io::Result<ComputationGuard> {
        if key.is_empty() {
            return Err(io::Error::other("empty derived-data key"));
        }
        let directory = self.directory.join("computations");
        create_directories(&self.repo_path, &directory)?;
        let file = open_lock(&directory.join(hex_util::encode_hex(key)))?;
        file.lock()?;
        Ok(ComputationGuard { _file: file })
    }
}

impl DerivedData<bool> {
    /// Adds a common boolean value for multiple keys to an LFS transaction.
    pub fn put_repeated_in<'a>(
        &self,
        batch: &mut crate::lfs_cache::Batch,
        keys: impl IntoIterator<Item = &'a [u8]>,
        value: bool,
    ) -> io::Result<()> {
        if let Some(scope) = &self.sqlite {
            batch.put_repeated_bool(&scope.name, &scope.context, keys, value)
        } else {
            self.put_many(keys.into_iter().map(|key| (key, value)))
        }
    }
}

fn create_directories(repo_path: &Path, directory: &Path) -> io::Result<()> {
    let relative = directory
        .strip_prefix(repo_path)
        .map_err(io::Error::other)?;
    let mut path = repo_path.to_owned();
    // Never recreate repository ancestors if a task outlives a moved repository.
    for component in relative.components() {
        path.push(component);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
    Ok(())
}

fn open_lock(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}

fn matches_checksum(path: &Path, checksum: &str) -> bool {
    const PREFIX: &[u8] = b",\"checksum\":\"";
    const SUFFIX: &[u8] = b"\"}";
    const CHECKSUM_LEN: usize = 128;
    const TRAILER_LEN: usize = PREFIX.len() + CHECKSUM_LEN + SUFFIX.len();

    let matches = || -> io::Result<bool> {
        if checksum.len() != CHECKSUM_LEN {
            return Ok(false);
        }
        let mut file = fs::File::open(path)?;
        file.seek(SeekFrom::End(-(TRAILER_LEN as i64)))?;
        let mut trailer = [0; TRAILER_LEN];
        file.read_exact(&mut trailer)?;
        Ok(trailer.starts_with(PREFIX)
            && trailer.ends_with(SUFFIX)
            && &trailer[PREFIX.len()..PREFIX.len() + CHECKSUM_LEN] == checksum.as_bytes())
    };
    matches().unwrap_or(false)
}

fn read_shard<V: DeserializeOwned + ContentHash>(path: &Path) -> io::Result<CachedShard<V>> {
    let shard: Shard<V> = serde_json::from_slice(&fs::read(path)?)?;
    if checksum(&shard.entries) != shard.checksum {
        return Err(io::Error::other("invalid derived-data checksum"));
    }
    Ok(CachedShard {
        entries: shard.entries,
        checksum: Some(shard.checksum),
        ..CachedShard::default()
    })
}

pub(crate) fn legacy_shard<V: DeserializeOwned + ContentHash>(
    path: &Path,
) -> io::Result<BTreeMap<String, V>> {
    Ok(read_shard(path)?.entries)
}

fn checksum<V: ContentHash>(entries: &BTreeMap<String, V>) -> String {
    let mut hash = Blake2b512::new();
    // Keys have a fixed width within each namespace. Keep the original empty
    // cache's byte encoding so old workers and existing shards remain compatible.
    for (key, value) in entries {
        blake2::Digest::update(&mut hash, key.as_bytes());
        value.hash(&mut hash);
    }
    hex_util::encode_hex(&hash.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_publication_failure_preserves_memory_for_retry() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = DerivedDataStore::new(temp.path().to_owned());
        let data = store.namespace::<bool>("parallel", "v1")?;
        let keys: Vec<_> = (0..32).map(|shard| [shard, 0]).collect();
        fs::write(temp.path().join("parallel"), b"blocked")?;
        assert!(
            data.put_many_parallel(keys.iter().map(|key| (key.as_slice(), true)))
                .is_err()
        );
        for key in &keys {
            assert_eq!(data.get(key), Some(true));
        }
        fs::remove_file(temp.path().join("parallel"))?;
        data.put_many_parallel(keys.iter().map(|key| (key.as_slice(), true)))?;
        let fresh = store.namespace::<bool>("parallel", "v1")?;
        for key in keys {
            assert_eq!(fresh.get(&key), Some(true));
        }
        Ok(())
    }

    #[test]
    fn parallel_batches_merge_with_other_producers() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = DerivedDataStore::new(temp.path().to_owned());
        let first = store.namespace::<bool>("parallel", "v1")?;
        let second = store.namespace::<bool>("parallel", "v1")?;
        let first_keys: Vec<_> = (0..64).map(|shard| [shard, 0]).collect();
        let second_keys: Vec<_> = (0..64).map(|shard| [shard, 1]).collect();
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                first.put_many_parallel(first_keys.iter().map(|key| (key.as_slice(), true)))
            });
            second.put_many_parallel(second_keys.iter().map(|key| (key.as_slice(), false)))?;
            writer.join().unwrap()
        })?;
        let fresh = store.namespace::<bool>("parallel", "v1")?;
        for key in first_keys {
            assert_eq!(fresh.get(&key), Some(true));
        }
        for key in second_keys {
            assert_eq!(fresh.get(&key), Some(false));
        }
        Ok(())
    }

    #[test]
    fn legacy_bool_encoding_and_batch_merge() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = DerivedDataStore::new(temp.path().to_owned());
        let first = store.namespace::<bool>("empty-cache", "context")?;
        let second = store.namespace::<bool>("empty-cache", "context")?;
        let key = [0x12, 0x34];
        assert_eq!(second.get(&key), None);
        first.put(&key, false)?;
        second.put(&[0x12, 0x35], true)?;
        let bytes = fs::read(temp.path().join("empty-cache/context/12"))?;
        let shard: Shard<bool> = serde_json::from_slice(&bytes)?;
        assert_eq!(
            shard.checksum,
            hex_util::encode_hex(&Blake2b512::digest(b"1234\x001235\x01"))
        );
        second.refresh();
        assert_eq!(
            second.get_many([key.as_slice(), &[0x12, 0x35]]),
            [Some(false), Some(true)]
        );
        // Valid JSON with an altered answer must also be rejected.
        fs::write(
            temp.path().join("empty-cache/context/12"),
            String::from_utf8(bytes).unwrap().replace("false", "true"),
        )?;
        second.refresh();
        assert_eq!(second.get(&key), None);
        Ok(())
    }

    #[test]
    fn publication_merges_a_changed_verified_snapshot() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = DerivedDataStore::new(temp.path().to_owned());
        let first = store.namespace::<bool>("cache", "v1")?;
        first.put(&[0x12, 1], false)?;
        let second = store.namespace::<bool>("cache", "v1")?;
        second.put_many([(&[0x12, 1][..], true), (&[0x12, 2][..], true)])?;
        first.put(&[0x12, 3], false)?;
        let expected = [Some(true), Some(true), Some(false)];
        assert_eq!(
            first.get_many([&[0x12, 1][..], &[0x12, 2][..], &[0x12, 3][..]]),
            expected
        );
        assert_eq!(
            store.namespace::<bool>("cache", "v1")?.get_many([
                &[0x12, 1][..],
                &[0x12, 2][..],
                &[0x12, 3][..],
            ]),
            expected
        );
        Ok(())
    }

    #[test]
    fn verified_memory_repairs_a_damaged_shard_body() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = DerivedDataStore::new(temp.path().to_owned());
        let data = store.namespace::<bool>("cache", "v1")?;
        data.put(&[0x12, 1], true)?;
        let path = temp.path().join("cache/v1/12");
        let bytes = fs::read_to_string(&path)?;
        fs::write(&path, bytes.replace("\"1201\":true", "\"1201\":false"))?;
        assert_eq!(
            store.namespace::<bool>("cache", "v1")?.get(&[0x12, 1]),
            None
        );
        data.put(&[0x12, 2], false)?;
        assert_eq!(
            store
                .namespace::<bool>("cache", "v1")?
                .get_many([&[0x12, 1][..], &[0x12, 2][..]]),
            [Some(true), Some(false)]
        );
        Ok(())
    }

    #[test]
    fn publication_accepts_noncanonical_valid_json() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = DerivedDataStore::new(temp.path().to_owned());
        let data = store.namespace::<bool>("cache", "v1")?;
        data.put(&[0x12, 1], true)?;
        let path = temp.path().join("cache/v1/12");
        let shard: Shard<bool> = serde_json::from_slice(&fs::read(&path)?)?;
        fs::write(&path, serde_json::to_vec_pretty(&shard)?)?;
        data.put(&[0x12, 2], false)?;
        assert_eq!(
            store
                .namespace::<bool>("cache", "v1")?
                .get_many([&[0x12, 1][..], &[0x12, 2][..]]),
            [Some(true), Some(false)]
        );
        Ok(())
    }

    #[test]
    fn failed_publication_survives_another_producer() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = DerivedDataStore::new(temp.path().to_owned());
        let data = store.namespace::<bool>("cache", "v1")?;
        data.put(&[0x12, 1], true)?;
        let lock = temp.path().join("cache/v1/12.lock");
        fs::remove_file(&lock)?;
        fs::create_dir(&lock)?;
        assert!(data.put(&[0x12, 2], false).is_err());
        assert_eq!(data.get(&[0x12, 2]), Some(false));
        fs::remove_dir(&lock)?;
        store
            .namespace::<bool>("cache", "v1")?
            .put(&[0x12, 3], true)?;
        data.put(&[0x12, 4], false)?;
        assert_eq!(
            store.namespace::<bool>("cache", "v1")?.get_many([
                &[0x12, 1][..],
                &[0x12, 2][..],
                &[0x12, 3][..],
                &[0x12, 4][..],
            ]),
            [Some(true), Some(false), Some(true), Some(false)]
        );
        Ok(())
    }

    #[test]
    fn concurrent_publication_through_one_handle_preserves_keys() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = DerivedDataStore::new(temp.path().to_owned());
        let data = store.namespace::<u64>("cache", "v1")?;
        std::thread::scope(|scope| {
            for i in 0..8 {
                let data = &data;
                scope.spawn(move || data.put(&[0x12, i], u64::from(i)).unwrap());
            }
        });
        let reloaded = store.namespace::<u64>("cache", "v1")?;
        for i in 0..8 {
            assert_eq!(data.get(&[0x12, i]), Some(u64::from(i)));
            assert_eq!(reloaded.get(&[0x12, i]), Some(u64::from(i)));
        }
        Ok(())
    }

    #[test]
    fn large_values_survive_publication_and_reload() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = DerivedDataStore::new(temp.path().to_owned());
        let value = vec!["path".repeat(4097), "路径".repeat(4099)];
        let data = store.namespace::<Vec<String>>("large-values", "v1")?;
        data.put_many([(&[1][..], value.clone()), (&[2][..], value.clone())])?;
        let reloaded = store.namespace::<Vec<String>>("large-values", "v1")?;
        assert_eq!(reloaded.get(&[1]), Some(value.clone()));
        assert_eq!(reloaded.get(&[2]), Some(value));
        Ok(())
    }

    #[test]
    fn blocks_are_verified_and_do_not_recreate_repository() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("repo");
        fs::create_dir(&path)?;
        let store = DerivedDataStore::new(path.clone());
        let id = store.write_block(b"complete")?;
        assert_eq!(
            store.read_block(&id).as_deref(),
            Some(b"complete".as_slice())
        );
        fs::write(store.block_path(&id)?, b"broken")?;
        assert_eq!(store.read_block(&id), None);
        store.write_block(b"complete")?;
        fs::rename(&path, temp.path().join("moved"))?;
        let data = store.namespace::<bool>("cache", "v1")?;
        assert!(data.put(&[1], false).is_err());
        assert_eq!(data.get(&[1]), Some(false));
        assert!(store.write_block(b"complete").is_err());
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn computation_claim_serializes_producers() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let store = DerivedDataStore::new(temp.path().to_owned());
        std::thread::scope(|scope| {
            for _ in 0..8 {
                let store = &store;
                scope.spawn(move || {
                    let data = store.namespace::<u64>("compute", "v1").unwrap();
                    let _guard = data.claim(&[1]).unwrap();
                    data.refresh();
                    data.put(&[1], data.get(&[1]).unwrap_or(0) + 1).unwrap();
                });
            }
        });
        assert_eq!(store.namespace::<u64>("compute", "v1")?.get(&[1]), Some(8));
        Ok(())
    }

    #[test]
    fn process_writer() -> io::Result<()> {
        let Some(path) = std::env::var_os("KK_DERIVED_DATA_TEST_REPO") else {
            return Ok(());
        };
        let store = DerivedDataStore::new(path.into());
        let data = store.namespace::<u64>("process", "v1")?;
        let _guard = data.claim(&[1])?;
        data.refresh();
        data.put(&[1], data.get(&[1]).unwrap_or(0) + 1)
    }

    #[test]
    fn computation_claim_serializes_processes() -> io::Result<()> {
        let temp = tempfile::tempdir()?;
        let mut children = Vec::new();
        for _ in 0..4 {
            children.push(
                std::process::Command::new(std::env::current_exe()?)
                    .args(["--exact", "derived_data::tests::process_writer"])
                    .env("KK_DERIVED_DATA_TEST_REPO", temp.path())
                    .stdout(std::process::Stdio::null())
                    .spawn()?,
            );
        }
        for mut child in children {
            assert!(child.wait()?.success());
        }
        let store = DerivedDataStore::new(temp.path().to_owned());
        assert_eq!(store.namespace::<u64>("process", "v1")?.get(&[1]), Some(4));
        Ok(())
    }
}
