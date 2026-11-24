// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Decoded delta bases for repeated reads from a packed object database.

use gix::objs::Kind;
use gix::odb::pack::cache::DecodeEntry;
use gix::odb::pack::cache::lru::MemoryCappedHashmap;
use gix::odb::pack::cache::lru::StaticLinkedList;

const SMALL_CAPACITY: usize = 1024 * 1024;
const LARGE_SLOTS: usize = 64;

struct PackCache {
    small: MemoryCappedHashmap,
    large: StaticLinkedList<LARGE_SLOTS>,
}

impl Default for PackCache {
    fn default() -> Self {
        Self {
            small: MemoryCappedHashmap::new(SMALL_CAPACITY),
            large: StaticLinkedList::default(),
        }
    }
}

impl DecodeEntry for PackCache {
    fn put(&mut self, pack_id: u32, offset: u64, data: &[u8], kind: Kind, compressed_size: usize) {
        // Small bases can fit many more than 64 at a time. Keep the original
        // cache for larger bases, which could exhaust the small cache in one put.
        if data.len() <= SMALL_CAPACITY / LARGE_SLOTS {
            self.small.put(pack_id, offset, data, kind, compressed_size);
        } else {
            self.large.put(pack_id, offset, data, kind, compressed_size);
        }
    }

    fn get(&mut self, pack_id: u32, offset: u64, out: &mut Vec<u8>) -> Option<(Kind, usize)> {
        self.small
            .get(pack_id, offset, out)
            .or_else(|| self.large.get(pack_id, offset, out))
    }
}

pub(crate) fn configure(repo: &mut gix::Repository) {
    let config = repo.config_snapshot();
    if config.string("core.deltaBaseCacheLimit").is_none()
        && config.string("gitoxide.core.deltaBaseCacheLimit").is_none()
    {
        repo.objects.set_pack_cache(|| Box::<PackCache>::default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retains_small_and_large_bases_at_pack_specific_offsets() {
        let mut cache = PackCache::default();
        let large = vec![42; SMALL_CAPACITY + 1];
        cache.put(1, 0, &large, Kind::Blob, 40);
        for offset in 0..256 {
            cache.put(2, offset, &offset.to_le_bytes(), Kind::Tree, 6);
        }
        let mut out = Vec::new();
        assert_eq!(cache.get(2, 0, &mut out), Some((Kind::Tree, 6)));
        assert_eq!(out, 0u64.to_le_bytes());
        assert_eq!(cache.get(1, 0, &mut out), Some((Kind::Blob, 40)));
        assert_eq!(out, large);
        assert_eq!(cache.get(3, 0, &mut out), None);
    }
}
