// Copyright 2023 The Jujutsu Authors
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

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::Mutex;

use clru::CLruCache;
use futures::StreamExt as _;
use jj_core::backend::CommitId;
use jj_core::matchers::EverythingMatcher;
use jj_core::repo_path::RepoPathBuf;
use jj_core::store::Store;
use pollster::FutureExt as _;

enum Entry {
    Seen,
    Skip,
    Paths(Vec<RepoPathBuf>),
}

/// Repeated annotations ask about many paths in the same immutable commits.
pub(super) struct AnnotationPaths(Mutex<CLruCache<CommitId, Entry>>);

impl Default for AnnotationPaths {
    fn default() -> Self {
        Self(Mutex::new(CLruCache::new(NonZeroUsize::new(1024).unwrap())))
    }
}

impl AnnotationPaths {
    pub(super) fn matches(
        &self,
        store: &Arc<Store>,
        id: &CommitId,
        path: &RepoPathBuf,
    ) -> Option<bool> {
        {
            let mut entries = self.0.lock().unwrap();
            match entries.get(id) {
                Some(Entry::Paths(paths)) => return Some(paths.binary_search(path).is_ok()),
                Some(Entry::Skip) => return None,
                Some(Entry::Seen) => {}
                None => {
                    entries.put(id.clone(), Entry::Seen);
                    return None;
                }
            }
            entries.put(id.clone(), Entry::Skip);
        }

        // A speculative full diff can encounter an unrelated unreadable subtree.
        // Fall back to the original path-limited query on any failure.
        let paths = small_diff(store, id).block_on()?;
        let matched = paths.binary_search(path).is_ok();
        self.0.lock().unwrap().put(id.clone(), Entry::Paths(paths));
        Some(matched)
    }
}

async fn small_diff(store: &Arc<Store>, id: &CommitId) -> Option<Vec<RepoPathBuf>> {
    let commit = store.get_commit_async(id).await.ok()?;
    let parents = commit.complete_parents().await.ok()?;
    let [parent] = parents.as_slice() else {
        return None;
    };
    if !parent.tree_ids().is_resolved() || !commit.tree_ids().is_resolved() {
        return None;
    }
    let before = parent.tree();
    let after = commit.tree();
    let mut diff = before.diff(&after, &EverythingMatcher);
    let mut paths = Vec::new();
    while let Some(entry) = diff.next().await {
        if paths.len() == 64 {
            return None;
        }
        if entry.values.ok()?.is_changed() {
            paths.push(entry.path);
        }
    }
    paths.sort_unstable();
    Some(paths)
}
