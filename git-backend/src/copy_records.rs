// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Local, rebuildable copy detection results for ordered immutable tree inputs.

use std::path::PathBuf;

use blake2::Blake2b512;
use blake2::Digest as _;
use jj_core::backend::BackendResult;
use jj_core::backend::TreeId;
use jj_core::derived_data::DataId;
use jj_core::derived_data::DerivedData;
use jj_core::derived_data::DerivedDataStore;
use jj_core::object_id::ObjectId as _;
use jj_core::repo_path::RepoPath;
use serde::Deserialize;
use serde::Serialize;

#[derive(Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) struct TreeCopyRecord {
    pub source: Vec<u8>,
    pub target: Vec<u8>,
    pub source_file: Vec<u8>,
}

impl TreeCopyRecord {
    fn is_valid(&self, hash_len: usize) -> bool {
        self.source_file.len() == hash_len
            && [&self.source, &self.target].into_iter().all(|path| {
                str::from_utf8(path)
                    .ok()
                    .is_some_and(|path| RepoPath::from_internal_string(path).is_ok())
            })
    }
}

pub(crate) fn rewrites() -> gix::diff::Rewrites {
    gix::diff::Rewrites {
        copies: Some(gix::diff::rewrites::Copies {
            source: gix::diff::rewrites::CopySource::FromSetOfModifiedFiles,
            percentage: Some(0.5),
        }),
        percentage: Some(0.5),
        limit: 1000,
        track_empty: false,
    }
}

pub(crate) struct CopyRecordCache {
    store: DerivedDataStore,
    index: DerivedData<DataId>,
    hash_len: usize,
}

impl CopyRecordCache {
    pub(crate) fn new(repo_path: PathBuf, object_hash: gix::hash::Kind) -> Self {
        // Bump the version when gix detection semantics or new_diff_platform's
        // default ToGit conversion, empty attributes or driver policy changes.
        let mut context = Blake2b512::new();
        context.update(b"kk-copy-records-v1-gix-diff-0.70-default-ToGit\0");
        context.update(format!("{object_hash:?}:{:?}", rewrites()));
        let context = jj_core::hex_util::encode_hex(&context.finalize());
        let store = DerivedDataStore::new(repo_path);
        let index = store
            .namespace("copy-record-cache", &context)
            .expect("literal namespace and hex context are valid");
        Self {
            store,
            index,
            hash_len: object_hash.len_in_bytes(),
        }
    }

    pub(crate) fn get_or_compute(
        &self,
        source: &TreeId,
        target: &TreeId,
        compute: impl FnOnce() -> BackendResult<Vec<TreeCopyRecord>>,
    ) -> BackendResult<Vec<TreeCopyRecord>> {
        let key = [source.as_bytes(), target.as_bytes()].concat();
        if let Some(records) = self.get(&key) {
            tracing::debug!("copy record cache hit");
            return Ok(records);
        }

        // A failed claim (e.g. read-only cache) must not block a correct diff.
        let _claim = self.index.claim(&key).ok();
        self.index.refresh();
        if let Some(records) = self.get(&key) {
            tracing::debug!("copy record cache hit after waiting");
            return Ok(records);
        }

        let records = compute()?;
        if records.iter().all(|record| record.is_valid(self.hash_len)) {
            let published = serde_json::to_vec(&records)
                .map_err(std::io::Error::other)
                .and_then(|bytes| self.store.write_block(&bytes))
                .and_then(|id| self.index.put(&key, id));
            if let Err(err) = published {
                tracing::debug!(%err, "could not persist copy records");
            }
        }

        Ok(records)
    }

    fn get(&self, key: &[u8]) -> Option<Vec<TreeCopyRecord>> {
        let id = self.index.get(key)?;
        let records: Vec<TreeCopyRecord> =
            serde_json::from_slice(&self.store.read_block(&id)?).ok()?;
        records
            .iter()
            .all(|record| record.is_valid(self.hash_len))
            .then_some(records)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;
    use std::sync::atomic::Ordering;

    use jj_core::backend::BackendError;
    use test_case::test_case;

    use super::*;

    fn trees(kind: gix::hash::Kind) -> (TreeId, TreeId) {
        (
            TreeId::from_bytes(&vec![1; kind.len_in_bytes()]),
            TreeId::from_bytes(&vec![2; kind.len_in_bytes()]),
        )
    }

    fn record(kind: gix::hash::Kind) -> TreeCopyRecord {
        TreeCopyRecord {
            source: b"old".to_vec(),
            target: b"new".to_vec(),
            source_file: vec![3; kind.len_in_bytes()],
        }
    }

    #[test_case(gix::hash::Kind::Sha1; "sha1")]
    #[test_case(gix::hash::Kind::Sha256; "sha256")]
    fn cache_reopens_and_preserves_direction(kind: gix::hash::Kind) {
        let directory = crate::tests::new_temp_dir();
        let cache = CopyRecordCache::new(directory.path().to_owned(), kind);
        let (source, target) = trees(kind);
        cache
            .get_or_compute(&source, &target, || Ok(vec![record(kind)]))
            .unwrap();
        let reopened = CopyRecordCache::new(directory.path().to_owned(), kind);
        let found = reopened
            .get_or_compute(&source, &target, || panic!("must use persisted result"))
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].source, b"old");
        assert_eq!(found[0].target, b"new");
        assert_eq!(found[0].source_file, record(kind).source_file);
        assert!(
            reopened
                .get_or_compute(&target, &source, || Ok(Vec::new()))
                .unwrap()
                .is_empty()
        );
        assert!(
            reopened
                .get_or_compute(&target, &source, || panic!("empty result is a hit"))
                .unwrap()
                .is_empty()
        );
        let changed = TreeId::from_bytes(&vec![4; kind.len_in_bytes()]);
        let mut computed = false;
        reopened
            .get_or_compute(&source, &changed, || {
                computed = true;
                Ok(Vec::new())
            })
            .unwrap();
        assert!(computed);
    }

    #[test]
    fn failures_and_invalid_records_are_not_published() {
        let directory = crate::tests::new_temp_dir();
        let kind = gix::hash::Kind::Sha1;
        let cache = CopyRecordCache::new(directory.path().to_owned(), kind);
        let (source, target) = trees(kind);
        assert!(
            cache
                .get_or_compute(&source, &target, || {
                    Err(BackendError::Other(std::io::Error::other("failed").into()))
                })
                .is_err()
        );
        for invalid in [b"bad/".to_vec(), vec![255]] {
            let records = cache
                .get_or_compute(&source, &target, || {
                    let mut entry = record(kind);
                    entry.source = invalid.clone();
                    Ok(vec![entry])
                })
                .unwrap();
            assert_eq!(records[0].source, invalid);
        }

        let key = [source.as_bytes(), target.as_bytes()].concat();
        assert!(cache.index.get(&key).is_none());
        cache
            .get_or_compute(&source, &target, || Ok(vec![record(kind)]))
            .unwrap();
        assert!(cache.index.get(&key).is_some());
    }

    #[test]
    fn damaged_or_missing_blocks_are_recomputed() {
        let directory = crate::tests::new_temp_dir();
        let kind = gix::hash::Kind::Sha1;
        let cache = CopyRecordCache::new(directory.path().to_owned(), kind);
        let (source, target) = trees(kind);
        let key = [source.as_bytes(), target.as_bytes()].concat();
        for bytes in [
            b"invalid".to_vec(),
            serde_json::to_vec(&vec![record(gix::hash::Kind::Sha256)]).unwrap(),
        ] {
            let block = cache.store.write_block(&bytes).unwrap();
            cache.index.put(&key, block).unwrap();
            let mut computed = false;
            cache
                .get_or_compute(&source, &target, || {
                    computed = true;
                    Ok(vec![record(kind)])
                })
                .unwrap();
            assert!(computed);
        }

        std::fs::remove_dir_all(directory.path().join("derived-data/blocks")).unwrap();
        let found = cache
            .get_or_compute(&source, &target, || Ok(Vec::new()))
            .unwrap();
        assert!(found.is_empty());
    }

    #[test]
    fn damaged_index_is_recomputed() {
        let directory = crate::tests::new_temp_dir();
        let kind = gix::hash::Kind::Sha1;
        let cache = CopyRecordCache::new(directory.path().to_owned(), kind);
        let (source, target) = trees(kind);
        cache
            .get_or_compute(&source, &target, || Ok(vec![record(kind)]))
            .unwrap();
        let namespace = std::fs::read_dir(directory.path().join("copy-record-cache"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::write(namespace.join("01"), b"invalid index").unwrap();
        let reopened = CopyRecordCache::new(directory.path().to_owned(), kind);
        let mut computed = false;
        reopened
            .get_or_compute(&source, &target, || {
                computed = true;
                Ok(Vec::new())
            })
            .unwrap();
        assert!(computed);
    }

    #[test]
    fn unwritable_cache_does_not_prevent_computation() {
        let directory = crate::tests::new_temp_dir();
        let blocked = directory.path().join("blocked");
        std::fs::write(&blocked, b"file prevents cache directory creation").unwrap();
        let kind = gix::hash::Kind::Sha1;
        let cache = CopyRecordCache::new(blocked, kind);
        let (source, target) = trees(kind);
        for _ in 0..2 {
            let found = cache
                .get_or_compute(&source, &target, || Ok(vec![record(kind)]))
                .unwrap();
            assert_eq!(found.len(), 1);
        }
    }

    #[test]
    fn concurrent_requests_compute_once() {
        let directory = crate::tests::new_temp_dir();
        let count = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(6));
        std::thread::scope(|scope| {
            for _ in 0..6 {
                let count = count.clone();
                let barrier = barrier.clone();
                let path = directory.path();
                scope.spawn(move || {
                    let kind = gix::hash::Kind::Sha1;
                    let cache = CopyRecordCache::new(path.to_owned(), kind);
                    let (source, target) = trees(kind);
                    barrier.wait();
                    cache
                        .get_or_compute(&source, &target, || {
                            count.fetch_add(1, Ordering::SeqCst);
                            Ok(vec![record(kind)])
                        })
                        .unwrap();
                });
            }
        });
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn persisted_cache_is_used_by_another_process() {
        let directory = crate::tests::new_temp_dir();
        let kind = gix::hash::Kind::Sha1;
        let cache = CopyRecordCache::new(directory.path().to_owned(), kind);
        let (source, target) = trees(kind);
        cache
            .get_or_compute(&source, &target, || Ok(vec![record(kind)]))
            .unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "copy_records::tests::cache_process_child"])
            .env("KK_TEST_COPY_CACHE", directory.path())
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[test]
    fn cache_process_child() {
        let Some(directory) = std::env::var_os("KK_TEST_COPY_CACHE") else {
            return;
        };
        let kind = gix::hash::Kind::Sha1;
        let cache = CopyRecordCache::new(directory.into(), kind);
        let (source, target) = trees(kind);
        let found = cache
            .get_or_compute(&source, &target, || {
                panic!("child must use persisted result")
            })
            .unwrap();
        assert_eq!(found[0].source, b"old");
    }
}
