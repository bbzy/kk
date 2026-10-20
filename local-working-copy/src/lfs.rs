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

//! Working-copy LFS conversion and attribute lookup.
use std::io;
use std::path::Path;
use gix::worktree::stack::state::attributes::Source;
use jj_core::merged_tree::MergedTree;
use jj_core::repo_path::RepoPath;
use jj_core::store::Store;
use jj_git_backend::git_backend::GitBackend;
pub use jj_git_backend::lfs::{Cache, Pointer};

/// Shared attribute and LFS cache state for one working-copy operation.
pub struct WorkingCopyConversion {
    pub cache: Cache,
    pub(crate) attributes: crate::git_attributes::GitAttributes,
}

impl WorkingCopyConversion {
    pub async fn new(
        store: &Store,
        root: &Path,
        tree: &MergedTree,
        source: Source,
    ) -> io::Result<Option<Self>> {
        let Some(attributes) =
            crate::git_attributes::GitAttributes::new(store, root, tree, source).await?
        else {
            return Ok(None);
        };
        Ok(Some(Self::from_attributes(store, attributes)?))
    }

    pub(crate) fn from_attributes(store: &Store, attributes: crate::git_attributes::GitAttributes) -> io::Result<Self> {
        let backend = store.backend_impl::<GitBackend>().ok_or_else(|| io::Error::other("LFS attributes require the Git backend"))?;
        Ok(Self { cache: Cache::from_backend(backend)?, attributes })
    }

    pub fn matches(&self, path: &RepoPath) -> io::Result<bool> {
        Ok(self.attributes.at_path(path)?.lfs)
    }
}

