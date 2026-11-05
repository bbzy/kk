// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Rebuildable automatic-merge results for immutable tree inputs.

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

/// Owned by one Store, whose backend and merge options remain fixed.
pub(crate) struct TreeMergeCache {
    memory: Mutex<CLruCache<Merge<TreeId>, Merge<TreeId>>>,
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
            memory: Mutex::new(CLruCache::new(NonZeroUsize::new(256).unwrap())),
            data,
        }
    }

    fn key(input: &Merge<TreeId>) -> Vec<u8> {
        let mut hash = Blake2b512::new();
        input.hash(&mut hash);
        hash.finalize().to_vec()
    }

    pub(crate) fn get(&self, store: &Store, input: &Merge<TreeId>) -> Option<Merge<TreeId>> {
        let memory = self.memory.lock().unwrap().get(input).cloned();
        let result = memory.or_else(|| {
            let values = self.data.as_ref()?.get(&Self::key(input))?;
            if values.len() != 1 && values.len() != input.as_slice().len() {
                return None;
            }

            let ids: Option<Vec<_>> = values.iter().map(TreeId::try_from_hex).collect();
            let ids = ids?;
            if ids
                .iter()
                .any(|id| id.as_bytes().len() != store.empty_tree_id().as_bytes().len())
            {
                return None;
            }

            Some(Merge::from_vec(ids))
        })?;

        if !Self::roots_available(store, input, &result) {
            return None;
        }

        self.memory
            .lock()
            .unwrap()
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

    pub(crate) fn put(&self, input: &Merge<TreeId>, result: &Merge<TreeId>) {
        self.memory
            .lock()
            .unwrap()
            .put(input.clone(), result.clone());
        if let Some(data) = &self.data {
            let values = result.iter().map(TreeId::hex).collect();
            if let Err(err) = data.put(&Self::key(input), values) {
                tracing::debug!(%err, "could not persist tree-merge cache");
            }
        }
    }

    pub(crate) fn clear(&self) {
        self.memory.lock().unwrap().clear();
        if let Some(data) = &self.data {
            data.refresh();
        }
    }
}
