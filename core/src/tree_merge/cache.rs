// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Rebuildable automatic-merge results for immutable tree inputs.

use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::sync::Mutex;

use blake2::Blake2b512;
use blake2::Digest as _;
use clru::CLruCache;
use itertools::Itertools as _;

use crate::backend::TreeId;
use crate::content_hash::ContentHash as _;
use crate::derived_data::DerivedData;
use crate::derived_data::DerivedDataStore;
use crate::merge::Merge;
use crate::object_id::ObjectId as _;
use crate::store::Store;

// Count input and output IDs, since a conflicted merge can have many sides.
const BATCH_IDS: usize = 128 * 1024;

// A rebase compares two parent merges and a recorded tree. The same seven
// ids in a single flat merge can have a different result.
#[derive(Clone, Eq, Hash, PartialEq)]
pub(super) enum Input {
    Merge(Merge<TreeId>),
    Rebase(Merge<TreeId>),
}

impl Input {
    pub(super) fn ids(&self) -> &Merge<TreeId> {
        match self {
            Self::Merge(ids) | Self::Rebase(ids) => ids,
        }
    }
}

struct Entries {
    recent: CLruCache<Input, Merge<TreeId>>,
    users: usize,
    ids: usize,
    pending: HashMap<Input, Merge<TreeId>>,
}

impl Entries {
    fn new(capacity: NonZeroUsize) -> Self {
        Self {
            recent: CLruCache::new(capacity),
            users: 0,
            ids: 0,
            pending: HashMap::new(),
        }
    }

    fn get(&mut self, input: &Input) -> Option<Merge<TreeId>> {
        // A deferred write may have outlived its LRU entry.
        self.recent
            .get(input)
            .or_else(|| self.pending.get(input))
            .cloned()
    }

    fn take_pending(&mut self) -> HashMap<Input, Merge<TreeId>> {
        self.ids = 0;
        std::mem::take(&mut self.pending)
    }
}

struct Batch<'a>(&'a TreeMergeCache);

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        let cache = self.0;
        let mut entries = cache.entries.lock().unwrap();
        entries.users -= 1;
        if entries.users == 0 {
            let pending = entries.take_pending();
            drop(entries);
            cache.publish(pending);
        }
    }
}

/// Owned by one Store, whose backend and merge options remain fixed.
pub(crate) struct TreeMergeCache {
    entries: Mutex<Entries>,
    data: Option<DerivedData<Vec<String>>>,
}

impl TreeMergeCache {
    pub(crate) fn new(store: &Store) -> Self {
        let data = store
            .backend()
            .merge_cache_context()
            .ok()
            .flatten()
            .map(|backend_context| {
                let mut context = Blake2b512::new();
                context.update(b"kk-tree-merge-v1\0");
                context.update(format!("{:?}", store.merge_options()));
                let context = crate::hex_util::encode_hex(&context.finalize());
                DerivedDataStore::new(backend_context.repo_path)
                    .namespace("tree-merge-cache", &context)
                    .expect("literal namespace and hex context are valid")
            });

        Self {
            entries: Mutex::new(Entries::new(NonZeroUsize::new(256).unwrap())),
            data,
        }
    }

    pub(crate) fn batch(&self) -> impl Drop + '_ {
        self.entries.lock().unwrap().users += 1;
        Batch(self)
    }

    fn publish(&self, pending: HashMap<Input, Merge<TreeId>>) {
        let Some(data) = &self.data else { return };
        if pending.is_empty() {
            return;
        }
        let entries = pending
            .into_iter()
            .map(|(input, result)| (Self::key(&input), result))
            .collect_vec();
        let values = entries
            .iter()
            .map(|(key, result)| (key.as_slice(), result.iter().map(TreeId::hex).collect()));
        if let Err(err) = data.put_many(values) {
            tracing::debug!(%err, "could not persist tree-merge cache");
        }
    }

    fn key(input: &Input) -> Vec<u8> {
        let mut hash = Blake2b512::new();
        if matches!(input, Input::Rebase(_)) {
            hash.update(b"kk-rebase-merge-v1\0");
        }
        input.ids().hash(&mut hash);
        hash.finalize().to_vec()
    }

    pub(super) fn get(&self, store: &Store, input: &Input) -> Option<Merge<TreeId>> {
        let memory = self.entries.lock().unwrap().get(input);
        if let Some(result) = memory {
            return Self::roots_available(store, input.ids(), &result).then_some(result);
        }

        let values = self.data.as_ref()?.get(&Self::key(input))?;
        if values.len() != 1
            && !matches!(input, Input::Merge(ids) if values.len() == ids.as_slice().len())
        {
            return None;
        }
        let ids: Option<Vec<_>> = values.iter().map(TreeId::try_from_hex).collect();
        let result = Merge::from_vec(ids?);
        if !Self::roots_available(store, input.ids(), &result) {
            return None;
        }

        self.entries
            .lock()
            .unwrap()
            .recent
            .put(input.clone(), result.clone());
        Some(result)
    }

    // Derived output trees may have been pruned. Check the object database, not
    // Store's tree LRU. Missing inputs fall through to the normal source error;
    // missing outputs are recomputed. Git GC preserves reachable object closure.
    fn roots_available(store: &Store, input: &Merge<TreeId>, result: &Merge<TreeId>) -> bool {
        input.iter().chain(result).unique().all(|id| {
            id == store.empty_tree_id()
                || (id.as_bytes().len() == store.empty_tree_id().as_bytes().len()
                    && store.backend().tree_is_available(id))
        })
    }

    pub(super) fn put(&self, input: &Input, result: &Merge<TreeId>) {
        let mut entries = self.entries.lock().unwrap();
        entries.recent.put(input.clone(), result.clone());
        let Some(data) = &self.data else { return };
        if entries.users > 0 {
            entries.ids += input.ids().as_slice().len() + result.as_slice().len();
            entries.pending.insert(input.clone(), result.clone());
            if entries.ids >= BATCH_IDS {
                let pending = entries.take_pending();
                drop(entries);
                self.publish(pending);
            }
            return;
        }
        drop(entries);
        let values = result.iter().map(TreeId::hex).collect();
        if let Err(err) = data.put(&Self::key(input), values) {
            tracing::debug!(%err, "could not persist tree-merge cache");
        }
    }

    pub(crate) fn clear(&self) {
        let mut entries = self.entries.lock().unwrap();
        entries.recent.clear();
        let pending = entries.take_pending();
        drop(entries);
        self.publish(pending);
        if let Some(data) = &self.data {
            data.refresh();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_batch_and_tail_survive_eviction() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let storage = DerivedDataStore::new(dir.path().to_owned());
        let reload = || storage.namespace::<Vec<String>>("tree-merge-cache", "test");
        let cache = TreeMergeCache {
            entries: Mutex::new(Entries::new(NonZeroUsize::new(1).unwrap())),
            data: Some(reload()?),
        };
        let input = |i: usize| Input::Merge(Merge::resolved(TreeId::from_bytes(&i.to_be_bytes())));
        let result = Merge::resolved(TreeId::from_bytes(b"out"));
        let expected = vec![result.first().hex()];
        let batch = cache.batch();
        let limit = BATCH_IDS / 2;
        for i in 0..limit {
            cache.put(&input(i), &result);
        }
        let fresh = reload()?;
        for i in [0, limit - 1] {
            assert_eq!(
                fresh.get(&TreeMergeCache::key(&input(i))),
                Some(expected.clone())
            );
        }
        let tail = TreeMergeCache::key(&input(limit));
        cache.put(&input(limit), &result);
        cache.put(&input(limit + 1), &result);
        assert_eq!(
            cache.entries.lock().unwrap().get(&input(limit)),
            Some(result)
        );
        assert_eq!(reload()?.get(&tail), None);
        drop(batch);
        assert_eq!(reload()?.get(&tail), Some(expected));
        Ok(())
    }
}
