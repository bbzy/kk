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
use std::num::NonZeroUsize;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::RwLock;

use bstr::BStr;
use clru::CLruCache;
use futures::AsyncReadExt as _;
use gix_attributes::StateRef;
use gix_filter::eol;
use pollster::FutureExt as _;

use jj_core::backend::FileId;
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
pub enum AttributeSource {
    Worktree,
    Revision,
}

#[derive(Clone)]
pub(crate) struct DirectoryRules {
    search: gix_attributes::Search,
    collection: gix_attributes::search::MetadataCollection,
    inputs: Vec<(RepoPathBuf, Vec<u8>)>,
}

type RuleKey = (PathBuf, Vec<(RepoPathBuf, Vec<u8>)>);

/// Parsed immutable rule inputs shared by operations within a Store.
pub(crate) struct AttributeCache {
    empty: once_cell::sync::OnceCell<Arc<DirectoryRules>>,
    rules: Mutex<CLruCache<RuleKey, Arc<DirectoryRules>>>,
    blobs: Mutex<CLruCache<FileId, Arc<Vec<u8>>>>,
}

impl Default for AttributeCache {
    fn default() -> Self {
        Self {
            empty: once_cell::sync::OnceCell::new(),
            rules: Mutex::new(CLruCache::new(NonZeroUsize::new(128).unwrap())),
            blobs: Mutex::new(CLruCache::new(NonZeroUsize::new(128).unwrap())),
        }
    }
}

/// The resolved attribute values and their winning locations.
pub(crate) struct ResolvedAttributes {
    pub values: PathAttributes,
    pub sources: Vec<String>,
}

type DirectoryCell = OnceLock<Result<Arc<DirectoryRules>, Arc<io::Error>>>;

/// Rules shared by LFS and EOL for one operation and attribute source.
pub(crate) struct RepositoryAttributes {
    root: PathBuf,
    source: AttributeSource,
    tree: Option<MergedTree>,
    directories: RwLock<BTreeMap<RepoPathBuf, Arc<DirectoryCell>>>,
}

impl RepositoryAttributes {
    pub async fn load(
        root: &Path,
        tree: &MergedTree,
        source: AttributeSource,
        _scope: &dyn Matcher,
    ) -> io::Result<Self> {
        Ok(Self {
            root: root.to_owned(),
            source,
            tree: Some(tree.clone()),
            directories: RwLock::new(BTreeMap::new()),
        })
    }

    pub fn directory_rules(&self, directory: &RepoPath) -> io::Result<Arc<DirectoryRules>> {
        let cached = self.directories.read().unwrap().get(directory).cloned();
        let cell = cached.unwrap_or_else(|| {
            self.directories
                .write()
                .unwrap()
                .entry(directory.to_owned())
                .or_default()
                .clone()
        });
        // Only this directory's first reader does I/O. Other directories and all
        // matching proceed independently of its initialization.
        cell.get_or_init(|| self.load_directory(directory).map_err(Arc::new))
            .clone()
            .map_err(|err| io::Error::new(err.kind(), err))
    }

    fn load_directory(&self, directory: &RepoPath) -> io::Result<Arc<DirectoryRules>> {
        let inherited = if let Some(parent) = directory.parent() {
            self.directory_rules(parent)?
        } else {
            let create = || -> io::Result<_> {
                let mut collection = gix_attributes::search::MetadataCollection::default();
                let search = gix_attributes::Search::new_globals(
                    std::iter::empty::<PathBuf>(),
                    &mut Vec::new(),
                    &mut collection,
                )?;
                Ok(Arc::new(DirectoryRules {
                    search,
                    collection,
                    inputs: Vec::new(),
                }))
            };
            if let Some(tree) = &self.tree {
                tree.store()
                    .extension_cache::<AttributeCache>()
                    .empty
                    .get_or_try_init(create)?
                    .clone()
            } else {
                create()?
            }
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
        if bytes.is_none()
            && let Some(tree) = &self.tree
        {
            bytes = async {
                let value = tree.path_value(&path).await.map_err(io::Error::other)?;
                // Keep the existing first-added-side fallback for conflicted rules.
                let value = value.as_normal().or_else(|| value.adds().flatten().next());
                if let Some(TreeValue::File { id, .. }) = value {
                    let cache = tree.store().extension_cache::<AttributeCache>();
                    if let Some(bytes) = cache.blobs.lock().unwrap().get(id).cloned() {
                        return Ok::<_, io::Error>(Some(bytes.as_ref().clone()));
                    }
                    let mut bytes = Vec::new();
                    tree.store()
                        .read_file(&path, id)
                        .await
                        .map_err(io::Error::other)?
                        .read_to_end(&mut bytes)
                        .await?;
                    cache
                        .blobs
                        .lock()
                        .unwrap()
                        .put(id.clone(), Arc::new(bytes.clone()));
                    Ok(Some(bytes))
                } else {
                    Ok(None)
                }
            }
            .block_on()?;
        }
        if let Some(bytes) = &bytes {
            let mut inputs = inherited.inputs.clone();
            inputs.push((directory.to_owned(), bytes.clone()));
            let key = (self.root.clone(), inputs.clone());
            if let Some(tree) = &self.tree
                && let Some(rules) = tree
                    .store()
                    .extension_cache::<AttributeCache>()
                    .rules
                    .lock()
                    .unwrap()
                    .get(&key)
                    .cloned()
            {
                return Ok(rules);
            }
            let mut rules = inherited.as_ref().clone();
            rules.inputs = inputs;
            rules
                .search
                .add_patterns_buffer(
                    bytes,
                    disk_path,
                    Some(&self.root),
                    &mut rules.collection,
                    directory.is_root(),
                )
                .map_err(io::Error::other)?;
            let rules = Arc::new(rules);
            if let Some(tree) = &self.tree {
                tree.store()
                    .extension_cache::<AttributeCache>()
                    .rules
                    .lock()
                    .unwrap()
                    .put(key, rules.clone());
            }
            Ok(rules)
        } else {
            Ok(inherited)
        }
    }

    pub fn at_path(&self, path: &RepoPath) -> io::Result<PathAttributes> {
        Ok(self.resolve(path, false)?.values)
    }

    pub fn resolve(
        &self,
        path: &RepoPath,
        include_sources: bool,
    ) -> io::Result<ResolvedAttributes> {
        let directory = path.parent().unwrap_or(RepoPath::root());
        let rules = self.directory_rules(directory)?;
        Ok(rules.resolve(path, include_sources, &self.root))
    }
}

impl DirectoryRules {
    pub fn at_path(&self, path: &RepoPath) -> PathAttributes {
        self.resolve(path, false, Path::new("")).values
    }

    fn resolve(&self, path: &RepoPath, include_sources: bool, root: &Path) -> ResolvedAttributes {
        let mut outcome = gix_attributes::search::Outcome::default();
        outcome.initialize(&self.collection);
        self.search.pattern_matching_relative_path(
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
                && matches!(name, "filter" | "text" | "crlf" | "eol")
                && let Some(source) = attribute.location.source
            {
                let source = source.strip_prefix(root).unwrap_or(source);
                sources.push(format!(
                    "{}:{} {}",
                    source.display(),
                    attribute.location.sequence_number,
                    attribute.assignment,
                ));
            }
        }
        ResolvedAttributes { values, sources }
    }
}

#[cfg(test)]
mod tests {
    use rayon::prelude::*;

    use super::*;

    #[test]
    fn separate_operations_share_rules_and_invalidate_changed_inputs() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let settings = jj_config::settings::UserSettings::from_config_and_home_dir(
            jj_config::config::StackedConfig::with_defaults(),
            None,
        )?;
        let backend_path = root.path().join("store");
        fs::create_dir(&backend_path)?;
        let store = jj_core::store::Store::new(
            Box::new(jj_simple_stores::simple_backend::SimpleBackend::init(&backend_path)),
            jj_core::signing::Signer::new(None, vec![]),
            jj_core::files::MergeOptions { hunk_level: jj_core::files::FileMergeHunkLevel::Line, same_change: jj_core::merge::SameChange::Accept },
        );
        let tree = store.empty_merged_tree();
        let load = || {
            RepositoryAttributes::load(
                root.path(),
                &tree,
                AttributeSource::Worktree,
                &jj_core::matchers::EverythingMatcher,
            )
            .block_on()
        };
        fs::write(root.path().join(".gitattributes"), "*.bin filter=lfs\n")?;
        let first = load()?;
        let second = load()?;
        let first_rules = first.directory_rules(RepoPath::root())?;
        assert!(Arc::ptr_eq(
            &first_rules,
            &second.directory_rules(RepoPath::root())?
        ));
        fs::write(root.path().join(".gitattributes"), "*.bin -filter\n")?;
        let third = load()?;
        let path = RepoPath::from_internal_string("asset.bin")?;
        assert_eq!(first.at_path(path)?.lfs, Some(true));
        assert_eq!(third.at_path(path)?.lfs, Some(false));
        assert!(!Arc::ptr_eq(
            &first_rules,
            &third.directory_rules(RepoPath::root())?
        ));
        fs::remove_file(root.path().join(".gitattributes"))?;
        assert_eq!(load()?.at_path(path)?.lfs, None);
        Ok(())
    }

    #[test]
    fn concurrent_directory_rules_are_isolated_and_reused() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        fs::write(
            root.path().join(".gitattributes"),
            "[attr]media filter=lfs -text\n*.bin media\n",
        )?;
        fs::create_dir(root.path().join("ordinary"))?;
        fs::write(
            root.path().join("ordinary/.gitattributes"),
            "*.bin -filter text eol=lf\n",
        )?;
        let attributes = RepositoryAttributes {
            root: root.path().to_owned(),
            source: AttributeSource::Worktree,
            tree: None,
            directories: RwLock::new(BTreeMap::new()),
        };
        (0..512)
            .into_par_iter()
            .try_for_each(|index| -> io::Result<()> {
                let ordinary = index % 2 == 0;
                let name = if ordinary {
                    "ordinary/file.bin"
                } else {
                    "inherited/file.bin"
                };
                let path = RepoPath::from_internal_string(name).unwrap();
                let values = attributes.at_path(path)?;
                assert_eq!(values.lfs, Some(!ordinary));
                assert_eq!(
                    values.text,
                    Some(if ordinary {
                        eol::AttributesDigest::Text
                    } else {
                        eol::AttributesDigest::Binary
                    })
                );
                Ok(())
            })?;
        let root_rules = attributes.directory_rules(RepoPath::root())?;
        let inherited =
            attributes.directory_rules(RepoPath::from_internal_string("inherited").unwrap())?;
        assert!(Arc::ptr_eq(&root_rules, &inherited));
        // Changing a file cannot change a ruleset already used by this operation.
        fs::write(
            root.path().join("ordinary/.gitattributes"),
            "*.bin filter=lfs\n",
        )?;
        let path = RepoPath::from_internal_string("ordinary/file.bin").unwrap();
        assert_eq!(attributes.at_path(path)?.lfs, Some(false));
        let next = RepositoryAttributes {
            directories: RwLock::new(BTreeMap::new()),
            ..attributes
        };
        assert_eq!(next.at_path(path)?.lfs, Some(true));
        Ok(())
    }
}
