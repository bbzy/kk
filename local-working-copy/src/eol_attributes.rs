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

//! Repository-owned attributes, independent of the object storage backend.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use bstr::BStr;
use futures::StreamExt as _;
use futures::AsyncReadExt as _;
use gix_attributes::StateRef;
use gix_filter::eol;

use jj_core::backend::TreeValue;
use jj_core::matchers::Matcher;
use jj_core::matchers::Visit;
use jj_core::matchers::VisitDirs;
use jj_core::matchers::VisitFiles;
use jj_core::merged_tree::MergedTree;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_core::repo_path::RepoPathComponent;

/// Attributes in directories visited by the scoped operation, including ancestors.
#[derive(Debug)]
pub(crate) struct AttributesMatcher<'a>(pub &'a dyn Matcher);

impl Matcher for AttributesMatcher<'_> {
    fn matches(&self, file: &RepoPath) -> bool {
        file.split().is_some_and(|(parent, name)| {
            name.as_internal_str() == ".gitattributes" && !self.0.visit(parent).is_nothing()
        })
    }

    fn visit(&self, dir: &RepoPath) -> Visit {
        let dirs = match self.0.visit(dir) {
            Visit::Nothing => return Visit::Nothing,
            Visit::AllRecursively => VisitDirs::All,
            Visit::Specific { dirs, .. } => dirs,
        };
        Visit::Specific {
            dirs,
            files: VisitFiles::Set(HashSet::from([RepoPathComponent::new(".gitattributes")
                .unwrap()
                .to_owned()])),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PathAttributes {
    pub lfs: Option<bool>,
    text: Option<eol::AttributesDigest>,
    crlf: Option<eol::AttributesDigest>,
    eol: Option<eol::Mode>,
}

impl PathAttributes {
    pub fn apply(&mut self, name: &str, state: StateRef<'_>) {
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
            "filter" => {
                self.lfs = match state {
                    StateRef::Unspecified => None,
                    _ => Some(state.as_bstr().is_some_and(|value| value == "lfs")),
                };
            }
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

#[derive(Clone, Copy)]
pub(crate) enum AttributeSource {
    Worktree,
    Revision,
}

#[derive(Clone)]
struct DirectoryRules {
    search: gix_attributes::Search,
    collection: gix_attributes::search::MetadataCollection,
}

/// The resolved attribute values and their winning locations.
pub(crate) struct ResolvedAttributes {
    pub values: PathAttributes,
    pub sources: Vec<String>,
}

pub(crate) struct EolAttributes {
    root: PathBuf,
    source: AttributeSource,
    recorded: BTreeMap<RepoPathBuf, Vec<u8>>,
    directories: Mutex<BTreeMap<RepoPathBuf, Arc<DirectoryRules>>>,
}

impl EolAttributes {
    pub async fn load(
        root: &Path,
        tree: &MergedTree,
        source: AttributeSource,
        scope: &dyn Matcher,
    ) -> io::Result<Self> {
        let mut recorded = BTreeMap::new();
        let matcher = AttributesMatcher(scope);
        let mut entries = tree.entries_matching(&matcher);
        while let Some((path, value)) = entries.next().await {
            let value = value.map_err(io::Error::other)?;
            // Preserve the existing first-added-side fallback for conflicted attributes.
            let value = value.as_normal().or_else(|| value.adds().flatten().next());
            if let Some(TreeValue::File { id, .. }) = value {
                let mut contents = Vec::new();
                tree.store()
                    .read_file(&path, id)
                    .await
                    .map_err(io::Error::other)?
                    .read_to_end(&mut contents)
                    .await?;
                recorded.insert(path, contents);
            }
        }
        Ok(Self {
            root: root.to_owned(),
            source,
            recorded,
            directories: Mutex::new(BTreeMap::new()),
        })
    }

    fn directory_rules(
        &self,
        directory: &RepoPath,
        cache: &mut BTreeMap<RepoPathBuf, Arc<DirectoryRules>>,
    ) -> io::Result<Arc<DirectoryRules>> {
        if let Some(rules) = cache.get(directory) {
            return Ok(rules.clone());
        }
        let mut rules = if let Some(parent) = directory.parent() {
            self.directory_rules(parent, cache)?.as_ref().clone()
        } else {
            let mut collection = gix_attributes::search::MetadataCollection::default();
            let search = gix_attributes::Search::new_globals(
                std::iter::empty::<PathBuf>(),
                &mut Vec::new(),
                &mut collection,
            )?;
            DirectoryRules { search, collection }
        };
        let path = directory.join(RepoPathComponent::new(".gitattributes").unwrap());
        let disk_path = path.to_fs_path(&self.root).map_err(io::Error::other)?;
        let mut bytes = None;
        if matches!(self.source, AttributeSource::Worktree) {
            match fs::symlink_metadata(&disk_path) {
                Ok(metadata) if metadata.is_file() => bytes = Some(fs::read(&disk_path)?),
                Ok(_) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => return Err(err),
            }
        }
        if let Some(bytes) = bytes.as_ref().or_else(|| self.recorded.get(&path)) {
            rules.search.add_patterns_buffer(
                bytes,
                disk_path,
                Some(&self.root),
                &mut rules.collection,
                directory.is_root(),
            );
        }
        let rules = Arc::new(rules);
        cache.insert(directory.to_owned(), rules.clone());
        Ok(rules)
    }

    pub fn at_path(&self, path: &RepoPath) -> io::Result<PathAttributes> {
        Ok(self.resolve(path, false)?.values)
    }

    pub fn resolve(
        &self,
        path: &RepoPath,
        include_sources: bool,
    ) -> io::Result<ResolvedAttributes> {
        let mut cache = self
            .directories
            .lock()
            .map_err(|_| io::Error::other("EOL attribute lock poisoned"))?;
        let directory = path.parent().unwrap_or(RepoPath::root());
        let rules = self.directory_rules(directory, &mut cache)?;
        drop(cache);
        let mut outcome = gix_attributes::search::Outcome::default();
        outcome.initialize(&rules.collection);
        rules.search.pattern_matching_relative_path(
            BStr::new(path.as_internal_file_string()),
            gix_glob::pattern::Case::Sensitive,
            Some(false),
            &mut outcome,
        );
        let mut values = PathAttributes::default();
        let mut sources = Vec::new();
        for attribute in outcome.iter() {
            let name = attribute.assignment.name.as_str();
            values.apply(name, attribute.assignment.state);
            if include_sources
                && matches!(name, "text" | "crlf" | "eol")
                && let Some(source) = attribute.location.source
            {
                let source = source.strip_prefix(&self.root).unwrap_or(source);
                sources.push(format!(
                    "{}:{} {}",
                    source.display(),
                    attribute.location.sequence_number,
                    attribute.assignment,
                ));
            }
        }
        Ok(ResolvedAttributes { values, sources })
    }
}
