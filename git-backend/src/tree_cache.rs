// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Bounded decoded tree reuse within one backend instance.

use gix::odb::pack::cache::object::MemoryCappedHashmap;

const CAPACITY: usize = 16 * 1024 * 1024;
const MAX_ENTRY: usize = 1024 * 1024;

struct TreeCache {
    objects: MemoryCappedHashmap,
}

impl gix::odb::pack::cache::Object for TreeCache {
    fn put(&mut self, id: gix::ObjectId, kind: gix::objs::Kind, data: &[u8]) {
        // The underlying cache copies before checking its capacity and retains
        // a rejected buffer. Filter blobs and large trees before that copy.
        if kind == gix::objs::Kind::Tree && data.len() <= MAX_ENTRY {
            self.objects.put(id, kind, data);
        }
    }

    fn get(&mut self, id: &gix::ObjectId, out: &mut Vec<u8>) -> Option<gix::objs::Kind> {
        self.objects.get(id, out)
    }
}

pub(crate) fn configure(repo: &mut gix::Repository) {
    // Allocation grows with cached trees; opening many modules does not reserve
    // CAPACITY for each of them. Cache lifetime is the backend's lifetime.
    repo.objects.set_object_cache(|| {
        Box::new(TreeCache {
            objects: MemoryCappedHashmap::new(CAPACITY),
        })
    });
}

#[cfg(test)]
mod tests {
    use gix::odb::pack::cache::Object as _;

    use super::*;

    #[test]
    fn tree_cache_keeps_only_small_trees() {
        let mut cache = TreeCache {
            objects: MemoryCappedHashmap::new(CAPACITY),
        };
        let tree = gix::ObjectId::empty_tree(gix::hash::Kind::Sha1);
        let blob = gix::ObjectId::empty_blob(gix::hash::Kind::Sha1);
        let oversized = gix::ObjectId::null(gix::hash::Kind::Sha1);
        let mut bytes = Vec::new();
        cache.put(tree, gix::objs::Kind::Tree, b"tree bytes");
        cache.put(blob, gix::objs::Kind::Blob, b"blob bytes");
        cache.put(oversized, gix::objs::Kind::Tree, &vec![0; MAX_ENTRY + 1]);
        assert_eq!(cache.get(&blob, &mut bytes), None);
        assert_eq!(cache.get(&oversized, &mut bytes), None);
        assert_eq!(cache.get(&tree, &mut bytes), Some(gix::objs::Kind::Tree));
        assert_eq!(bytes, b"tree bytes");
    }
}
