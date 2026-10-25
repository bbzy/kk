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

//! Git attribute resolution for native LFS conversion. EOL rules are separate.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::Hash as _;
use std::hash::Hasher as _;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Mutex;

use bstr::BStr;
use bstr::BString;
use gix::worktree::stack::state::attributes::Source;

use jj_core::backend::TreeValue;
use crate::eol_attributes::AttributesMatcher;
use crate::eol_attributes::PathAttributes;
use crate::eol_attributes::ResolvedAttributes;
use jj_git_backend::git_backend::GitBackend;
use futures::StreamExt as _;
use jj_core::matchers::EverythingMatcher;
use jj_core::matchers::Matcher;
use jj_core::merged_tree::MergedTree;
use jj_core::object_id::ObjectId as _;
use jj_core::repo_path::RepoPath;
use jj_core::store::Store;

pub(crate) struct GitAttributes {
    repo: gix::ThreadSafeRepository,
    stack: Mutex<gix::worktree::Stack>,
    local: gix::attrs::Search,
    local_collection: gix::attrs::search::MetadataCollection,
    case: gix::worktree::glob::pattern::Case,
}

/// Attribute inputs outside the monitored tree, loaded before deciding to snapshot.
pub(crate) struct GitAttributeInputs {
    repo: gix::ThreadSafeRepository,
    globals: gix::attrs::Search,
    collection: gix::attrs::search::MetadataCollection,
    local_path: PathBuf,
    local_bytes: Vec<u8>,
    case: gix::worktree::glob::pattern::Case,
    pub fingerprint: u64,
    repository_only: bool,
}

impl GitAttributeInputs {
    pub fn load(store: &Store, root: &Path) -> io::Result<Option<Self>> {
        let Some(backend) = store.backend_impl::<GitBackend>() else {
            return Ok(None);
        };
        let repo = backend.git_repo();
        let case = if repo
            .config_snapshot()
            .boolean("core.ignorecase")
            .unwrap_or(false)
        {
            gix::worktree::glob::pattern::Case::Fold
        } else {
            gix::worktree::glob::pattern::Case::Sensitive
        };
        let mut env = |name: &str| std::env::var_os(name);
        let global_file = repo
            .config_snapshot()
            .trusted_path("core.attributesFile")
            .map_err(io::Error::other)?
            .or_else(|| gix::attrs::Source::Git.storage_location(&mut env));
        let files = [
            gix::attrs::Source::GitInstallation,
            gix::attrs::Source::System,
        ]
        .into_iter()
        .filter_map(|source| source.storage_location(&mut env))
        .chain(global_file)
        .map(|file| root.join(file));
        let mut collection = gix::attrs::search::MetadataCollection::default();
        let mut buf = Vec::new();
        let globals = gix::attrs::Search::new_globals(files, &mut buf, &mut collection)?;
        let mut hash = DefaultHasher::new();
        globals.hash(&mut hash);
        (case == gix::worktree::glob::pattern::Case::Fold).hash(&mut hash);

        let local_path = repo.common_dir().join("info/attributes");
        let local_bytes = match fs::read(&local_path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        local_bytes.hash(&mut hash);
        Ok(Some(Self {
            repo: repo.into_sync(),
            globals,
            collection,
            local_path,
            local_bytes,
            case,
            fingerprint: hash.finish(),
            repository_only: false,
        }))
    }

    pub fn into_attributes(
        self,
        root: &Path,
        tree: &MergedTree,
        source: Source,
        scope: &dyn Matcher,
    ) -> io::Result<GitAttributes> {
        let Self {
            repo,
            globals,
            collection,
            local_path,
            local_bytes,
            case,
            fingerprint: _,
            repository_only,
        } = self;
        let repo = repo.to_thread_local();
        let mut mappings = Vec::new();
        for (path, value) in tree.entries_matching(&AttributesMatcher(scope)) {
            let value = value.map_err(io::Error::other)?;
            // Match Git's first-stage fallback for unmerged attribute files.
            let value = value.as_normal().or_else(|| value.adds().flatten().next());
            if let Some(TreeValue::File { id, .. }) = value {
                mappings.push((
                    BString::from(path.as_internal_file_string()),
                    gix::ObjectId::from_hex(id.hex().as_bytes()).map_err(io::Error::other)?,
                ));
            }
        }
        mappings.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        let attributes = gix::worktree::stack::state::Attributes::new(
            globals,
            (!repository_only).then(|| local_path.clone()),
            source,
            collection,
        );
        let mut stack = gix::worktree::Stack::new(
            root,
            gix::worktree::stack::State::AttributesStack(attributes),
            case,
            Vec::new(),
            mappings,
        );
        // Load root macros before compiling the highest-priority local rules.
        let _ = stack.at_path(".gitattributes", None, &repo.objects)?;
        let mut local_collection = stack.attributes_collection().clone();
        let mut local = gix::attrs::Search::default();
        local.add_patterns_buffer(&local_bytes, local_path, None, &mut local_collection, true);
        Ok(GitAttributes {
            repo: repo.into_sync(),
            stack: Mutex::new(stack),
            local,
            local_collection,
            case,
        })
    }
}

impl GitAttributes {
    /// Loads only versioned attribute rules, without machine-local overrides.
    pub async fn repository_only(
        store: &Store,
        root: &Path,
        tree: &MergedTree,
    ) -> io::Result<Self> {
        let mut inputs = GitAttributeInputs::load(store, root)?
            .ok_or_else(|| io::Error::other("LFS requires a Git backend"))?;
        inputs.globals = gix::attrs::Search::default();
        inputs.local_bytes.clear();
        inputs.repository_only = true;
        inputs.into_attributes(root, tree, Source::IdMapping, &EverythingMatcher)
    }

    pub async fn new(
        store: &Store,
        root: &Path,
        tree: &MergedTree,
        source: Source,
    ) -> io::Result<Option<Self>> {
        GitAttributeInputs::load(store, root)?
            .map(|inputs| inputs.into_attributes(root, tree, source, &EverythingMatcher))
            .transpose()
    }

    pub fn at_path(&self, path: &RepoPath) -> io::Result<PathAttributes> {
        Ok(self.resolve(path, false)?.values)
    }

    pub fn resolve(
        &self,
        path: &RepoPath,
        include_sources: bool,
    ) -> io::Result<ResolvedAttributes> {
        let repo = self.repo.to_thread_local();
        let mut stack = self
            .stack
            .lock()
            .map_err(|_| io::Error::other("Git attribute lock poisoned"))?;
        let mut outcome = gix::attrs::search::Outcome::default();
        stack
            .at_path(path.as_internal_file_string(), None, &repo.objects)?
            .matching_attributes(&mut outcome);
        // gix places info/attributes at the root level. Apply it last so nested
        // .gitattributes cannot override it; parse it only once per operation.
        let mut local = gix::attrs::search::Outcome::default();
        local.initialize(&self.local_collection);
        self.local.pattern_matching_relative_path(
            BStr::new(path.as_internal_file_string()),
            self.case,
            Some(false),
            &mut local,
        );
        let mut values = PathAttributes::default();
        let mut sources = Vec::new();
        for attribute in outcome.iter().chain(local.iter()) {
            let name = attribute.assignment.name.as_str();
            values.apply(name, attribute.assignment.state);
            if include_sources && name == "filter" {
                sources.clear();
                if let Some(source) = attribute.location.source {
                    sources.push(format!(
                        "{}:{} {}",
                        source.display(),
                        attribute.location.sequence_number,
                        attribute.assignment,
                    ));
                }
            }
        }
        Ok(ResolvedAttributes { values, sources })
    }
}
