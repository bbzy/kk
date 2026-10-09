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

//! Shared Git attribute resolution for native working-copy conversions.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::Hash as _;
use std::hash::Hasher as _;
use std::io;
use std::path::Path;
use std::sync::Mutex;

use bstr::BStr;
use bstr::BString;
use gix::attrs::StateRef;
use gix::filter::plumbing::eol;
use gix::worktree::stack::state::attributes::Source;

use jj_core::backend::TreeValue;
use crate::git_backend::GitBackend;
use futures::StreamExt as _;
use jj_core::matchers::EverythingMatcher;
use jj_core::merged_tree::MergedTree;
use jj_core::object_id::ObjectId as _;
use jj_core::repo_path::RepoPath;
use jj_core::store::Store;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathAttributes {
    pub lfs: bool,
    text: Option<eol::AttributesDigest>,
    crlf: Option<eol::AttributesDigest>,
    eol: Option<eol::Mode>,
}

impl PathAttributes {
    fn apply(&mut self, name: &str, state: StateRef<'_>) {
        let text = || match state {
            StateRef::Set => Some(eol::AttributesDigest::Text),
            StateRef::Unset => Some(eol::AttributesDigest::Binary),
            StateRef::Value(value) if value.as_bstr() == "auto" => {
                Some(eol::AttributesDigest::TextAuto)
            }
            StateRef::Value(value) if value.as_bstr() == "input" => {
                Some(eol::AttributesDigest::TextInput)
            }
            _ => None,
        };
        match name {
            "filter" => self.lfs = state.as_bstr().is_some_and(|value| value == "lfs"),
            "text" => self.text = text(),
            "crlf" => self.crlf = text(),
            "eol" => {
                self.eol = match state.as_bstr() {
                    Some(value) if value == "lf" => Some(eol::Mode::Lf),
                    Some(value) if value == "crlf" => Some(eol::Mode::CrLf),
                    _ => None,
                };
            }
            _ => {}
        }
    }

    pub fn digest(self, config: eol::Configuration) -> eol::AttributesDigest {
        use eol::AttributesDigest as Digest;
        let digest = self.text.or(self.crlf);
        match (digest, self.eol) {
            (Some(Digest::Binary), _) => Digest::Binary,
            (Some(Digest::TextAuto), Some(eol::Mode::Lf)) => Digest::TextAutoInput,
            (Some(Digest::TextAuto), Some(eol::Mode::CrLf)) => Digest::TextAutoCrlf,
            (_, Some(mode)) => mode.into(),
            (Some(Digest::Text), None) => config.to_eol().into(),
            (Some(digest), None) => digest,
            (None, None) => config.auto_crlf.into(),
        }
    }
}

pub struct GitAttributes {
    repo: gix::ThreadSafeRepository,
    stack: Mutex<gix::worktree::Stack>,
    local: gix::attrs::Search,
    local_collection: gix::attrs::search::MetadataCollection,
    case: gix::worktree::glob::pattern::Case,
    pub external_fingerprint: u64,
}

impl GitAttributes {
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
        for key in ["core.autocrlf", "core.eol"] {
            repo.config_snapshot().string(key).hash(&mut hash);
        }

        let local_path = repo.common_dir().join("info/attributes");
        let local_bytes = match fs::read(&local_path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        local_bytes.hash(&mut hash);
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
        mappings.hash(&mut hash);
        let attributes = gix::worktree::stack::state::Attributes::new(
            globals,
            Some(local_path.clone()),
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
        local.add_patterns_buffer(&local_bytes, local_path, None, &mut local_collection, true).map_err(io::Error::other)?;
        Ok(Some(Self {
            repo: repo.into_sync(),
            stack: Mutex::new(stack),
            local,
            local_collection,
            case,
            external_fingerprint: hash.finish(),
        }))
    }

    pub fn eol_config(&self) -> io::Result<eol::Configuration> {
        let repo = self.repo.to_thread_local();
        let config = repo.config_snapshot();
        let auto_crlf = config
            .string("core.autocrlf")
            .map(|value| gix::config::tree::Core::AUTO_CRLF.try_into_autocrlf(value))
            .transpose()
            .map_err(io::Error::other)?
            .unwrap_or_default();
        let eol = config
            .string("core.eol")
            .map(|value| gix::config::tree::Core::EOL.try_into_eol(value))
            .transpose()
            .map_err(io::Error::other)?;
        Ok(eol::Configuration { auto_crlf, eol })
    }

    pub fn at_path(&self, path: &RepoPath) -> io::Result<PathAttributes> {
        let repo = self.repo.to_thread_local();
        let mut stack = self
            .stack
            .lock()
            .map_err(|_| io::Error::other("Git attribute lock poisoned"))?;
        let mut outcome = gix::attrs::search::Outcome::default();
        stack
            .at_path(path.as_internal_file_string(), None, &repo.objects)?
            .matching_attributes(&mut outcome);
        let mut result = PathAttributes::default();
        for attribute in outcome.iter() {
            result.apply(
                attribute.assignment.name.as_str(),
                attribute.assignment.state,
            );
        }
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
        for attribute in local.iter() {
            result.apply(
                attribute.assignment.name.as_str(),
                attribute.assignment.state,
            );
        }
        Ok(result)
    }
}
