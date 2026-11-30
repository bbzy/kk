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
use std::collections::BTreeSet;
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
#[cfg(feature = "git")]
use futures::StreamExt as _;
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

/// Compares parsed rules without treating comments or line numbers as policies.
pub(crate) fn same_rules(left: &[u8], right: &[u8]) -> bool {
    if left == right {
        return true;
    }
    fn parse(
        bytes: &[u8],
    ) -> Option<
        Vec<(
            gix_attributes::parse::Kind,
            Vec<gix_attributes::AssignmentRef<'_>>,
        )>,
    > {
        gix_attributes::parse::Lines::new(bytes)
            .map(|line| {
                let (kind, assignments, _) = line.ok()?;
                Some((kind, assignments.collect::<Result<Vec<_>, _>>().ok()?))
            })
            .collect()
    }
    match (parse(left), parse(right)) {
        (Some(left), Some(right)) => left == right,
        _ => false,
    }
}

#[derive(Clone)]
pub(crate) struct DirectoryRules {
    search: gix_attributes::Search,
    collection: gix_attributes::search::MetadataCollection,
    inputs: Vec<(RepoPathBuf, Vec<u8>)>,
    may_disable_lfs: bool,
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

pub(crate) type VerifiedWorktreeAttributes = BTreeMap<RepoPathBuf, Vec<u8>>;

/// Rules shared by LFS and EOL for one operation and attribute source.
pub(crate) struct RepositoryAttributes {
    root: PathBuf,
    source: AttributeSource,
    tree: Option<MergedTree>,
    revision_directories: Option<BTreeSet<RepoPathBuf>>,
    verified_worktree_files: Option<Arc<VerifiedWorktreeAttributes>>,
    directories: RwLock<BTreeMap<RepoPathBuf, Arc<DirectoryCell>>>,
}

impl RepositoryAttributes {
    pub fn uncached(root: &Path, tree: &MergedTree, source: AttributeSource) -> Self {
        Self {
            root: root.to_owned(),
            source,
            tree: Some(tree.clone()),
            revision_directories: None,
            verified_worktree_files: None,
            directories: RwLock::new(BTreeMap::new()),
        }
    }

    #[cfg_attr(not(feature = "git"), expect(unused_variables))]
    pub async fn load(
        root: &Path,
        tree: &MergedTree,
        source: AttributeSource,
        scope: &dyn Matcher,
    ) -> io::Result<Self> {
        #[cfg(feature = "git")]
        let revision_directories = if matches!(source, AttributeSource::Worktree) {
            revision_attribute_directories(tree, scope).await
        } else {
            None
        };
        #[cfg(not(feature = "git"))]
        let revision_directories = None;
        let mut attributes = Self::uncached(root, tree, source);
        attributes.revision_directories = revision_directories;
        Ok(attributes)
    }

    pub fn with_verified_worktree_files(
        mut self,
        files: Option<Arc<VerifiedWorktreeAttributes>>,
    ) -> Self {
        self.verified_worktree_files = files;
        self
    }

    pub fn directory_rules(&self, directory: &RepoPath) -> io::Result<Arc<DirectoryRules>> {
        self.directory_rules_for_scan(directory, false)
    }

    /// A complete directory listing can prove the worktree file is absent.
    /// Recorded attributes still apply, including outside sparse patterns.
    pub fn directory_rules_for_scan(
        &self,
        directory: &RepoPath,
        worktree_attributes_absent: bool,
    ) -> io::Result<Arc<DirectoryRules>> {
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
        cell.get_or_init(|| {
            self.load_directory(directory, worktree_attributes_absent)
                .map_err(Arc::new)
        })
        .clone()
        .map_err(|err| io::Error::new(err.kind(), err))
    }

    fn load_directory(
        &self,
        directory: &RepoPath,
        worktree_attributes_absent: bool,
    ) -> io::Result<Arc<DirectoryRules>> {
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
                    may_disable_lfs: false,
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
        if matches!(self.source, AttributeSource::Worktree) && !worktree_attributes_absent {
            if let Some(verified) = self
                .verified_worktree_files
                .as_ref()
                .and_then(|files| files.get(&path))
            {
                bytes = Some(verified.clone());
            } else {
                match fs::symlink_metadata(&disk_path) {
                    Ok(metadata) if metadata.is_file() => bytes = Some(fs::read(&disk_path)?),
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
        }
        if bytes.is_none()
            && self
                .revision_directories
                .as_ref()
                .is_none_or(|paths| paths.contains(directory))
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
            rules.may_disable_lfs |= may_disable_lfs(bytes);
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
        let directory = path.parent().unwrap_or(RepoPath::root());
        let rules = self.directory_rules(directory)?;
        Ok(rules.at_path(path, &mut gix_attributes::search::Outcome::default()))
    }

    /// Whether all rules actually used by this scan match the resulting tree.
    pub async fn matches_tree(&self, tree: &MergedTree) -> io::Result<bool> {
        let inputs = {
            let directories = self.directories.read().unwrap();
            let mut inputs = BTreeMap::new();
            for cell in directories.values() {
                let Some(Ok(rules)) = cell.get() else {
                    return Ok(false);
                };
                for (directory, bytes) in &rules.inputs {
                    inputs
                        .entry(directory.clone())
                        .or_insert_with(|| bytes.clone());
                }
            }
            inputs
        };
        for (directory, bytes) in inputs {
            let path = directory.join(RepoPathComponent::new(".gitattributes").unwrap());
            let value = tree.path_value(&path).await.map_err(io::Error::other)?;
            let Some(TreeValue::File { id, .. }) = value.as_normal() else {
                return Ok(false);
            };
            let mut recorded = Vec::new();
            tree.store()
                .read_file(&path, id)
                .await
                .map_err(io::Error::other)?
                .read_to_end(&mut recorded)
                .await?;
            if bytes != recorded {
                return Ok(false);
            }
        }
        Ok(true)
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
    pub fn may_disable_lfs(&self) -> bool {
        self.may_disable_lfs
    }

    pub fn at_path(
        &self,
        path: &RepoPath,
        outcome: &mut gix_attributes::search::Outcome,
    ) -> PathAttributes {
        if self.inputs.is_empty() {
            return PathAttributes::default();
        }
        self.resolve_with_outcome(path, false, Path::new(""), outcome)
            .values
    }

    fn resolve(&self, path: &RepoPath, include_sources: bool, root: &Path) -> ResolvedAttributes {
        let mut outcome = gix_attributes::search::Outcome::default();
        self.resolve_with_outcome(path, include_sources, root, &mut outcome)
    }

    fn resolve_with_outcome(
        &self,
        path: &RepoPath,
        include_sources: bool,
        root: &Path,
        outcome: &mut gix_attributes::search::Outcome,
    ) -> ResolvedAttributes {
        outcome.initialize(&self.collection);
        self.search.pattern_matching_relative_path(
            BStr::new(path.as_internal_file_string()),
            gix_glob::pattern::Case::Sensitive,
            Some(false),
            outcome,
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

#[cfg(feature = "git")]
async fn revision_attribute_directories(
    tree: &MergedTree,
    scope: &dyn Matcher,
) -> Option<BTreeSet<RepoPathBuf>> {
    tree.store().backend_impl::<jj_git_backend::git_backend::GitBackend>()?;
    if !matches!(scope.visit(RepoPath::root()), Visit::AllRecursively) {
        // A narrow scan can read its few fallback attribute paths directly.
        // Loading a global policy shard costs more than those lookups.
        return None;
    }
    let input = BTreeSet::new();
    if let Ok(Some(cached)) =
        crate::lfs::state::policy_paths(tree, b"attribute-directories", &input)
    {
        return Some(cached);
    }
    let matcher = AttributesMatcher(&jj_core::matchers::EverythingMatcher);
    let mut entries = tree.entries_matching(&matcher);
    let mut directories = BTreeSet::new();
    while let Some((path, value)) = entries.next().await {
        // An unavailable unrelated subtree must not break a scoped operation.
        if !value.ok()?.is_resolved() {
            return None;
        }
        if let Some((parent, name)) = path.split()
            && name.as_internal_str() == ".gitattributes"
        {
            directories.insert(parent.to_owned());
        }
    }
    if let Err(err) =
        crate::lfs::state::remember_policy(tree, b"attribute-directories", &input, &directories)
    {
        tracing::debug!(%err, "could not cache revision attribute directories");
    }
    Some(directories)
}

fn may_disable_lfs(bytes: &[u8]) -> bool {
    for line in gix_attributes::parse::Lines::new(bytes) {
        let Ok((_, assignments, _)) = line else {
            // Malformed or unsupported input must keep the full matching path.
            return true;
        };
        for assignment in assignments {
            let Ok(assignment) = assignment else {
                return true;
            };
            let mut values = PathAttributes::default();
            values.apply(assignment.name.as_str(), assignment.state);
            if values.lfs == Some(false) {
                return true;
            }
        }
    }

    false
}

#[cfg(test)]
mod tests {
    use rayon::prelude::*;

    use super::*;

    #[test]
    fn rule_comparison_preserves_patterns_macros_and_parse_errors() {
        let rules = b"[attr]media filter=lfs -text\n*.bin media\n";
        assert!(same_rules(
            rules,
            b"# before\n[attr]media filter=lfs -text\n# between\n*.bin media\n# after"
        ));
        assert!(same_rules(
            b"*.bin filter=lfs\n",
            b"\xef\xbb\xbf# comment\n*.bin filter=lfs\r\n"
        ));
        assert!(same_rules(
            "目录/*.bin filter=lfs\n".as_bytes(),
            "# comment\n目录/*.bin filter=lfs\n".as_bytes()
        ));
        assert!(!same_rules(
            rules,
            b"[attr]media filter=off -text\n*.bin media\n"
        ));
        assert!(!same_rules(
            b"#*.bin filter=lfs\n",
            b"\\#*.bin filter=lfs\n"
        ));
        assert!(!same_rules(
            b"#*.bin filter=lfs\n",
            b"\"#*.bin\" filter=lfs\n"
        ));
        assert!(!same_rules(
            b"*.bin invalid?\n",
            b"# comment\n*.bin invalid?\n"
        ));
    }

    #[cfg(feature = "git")]
    #[test]
    fn recorded_tree_index_changes_without_hiding_worktree_rules() -> testutils::TestResult {
        let root = testutils::new_temp_dir();
        let settings = jj_config::settings::UserSettings::from_config_and_home_dir(
            jj_config::config::StackedConfig::with_defaults(),
            None,
        )?;
        let backend_path = root.path().join("store");
        fs::create_dir(&backend_path)?;
        let store = jj_core::store::Store::new(
            Box::new(jj_git_backend::git_backend::GitBackend::init_internal(
                &crate::tests::git_settings(),
                &backend_path,
                gix::hash::Kind::Sha1,
            )?),
            jj_core::signing::Signer::new(None, vec![]),
            settings.merge_options()?,
        );
        let empty = store.empty_merged_tree();
        let path = RepoPath::from_internal_string("recorded/.gitattributes")?;
        let id = store
            .write_file(path, &mut b"*.bin filter=lfs\n".as_slice())
            .block_on()?;
        let mut builder = jj_core::merged_tree_builder::MergedTreeBuilder::new(empty.clone());
        builder.set_or_remove(
            path.to_owned(),
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: jj_core::backend::CopyId::placeholder(),
            }),
        );
        let recorded = builder.write_tree().block_on()?;
        let scoped = jj_core::matchers::FilesMatcher::new([RepoPath::from_internal_string(
            "recorded/file.bin",
        )?]);
        let partial =
            RepositoryAttributes::load(root.path(), &recorded, AttributeSource::Worktree, &scoped)
                .block_on()?;
        assert!(partial.revision_directories.is_none());
        assert_eq!(
            partial
                .at_path(RepoPath::from_internal_string("recorded/file.bin")?)?
                .lfs,
            Some(true)
        );
        let load = |tree: &MergedTree| {
            RepositoryAttributes::load(
                root.path(),
                tree,
                AttributeSource::Worktree,
                &jj_core::matchers::EverythingMatcher,
            )
            .block_on()
        };
        let first = load(&recorded)?;
        assert!(
            first
                .revision_directories
                .as_ref()
                .unwrap()
                .contains(path.parent().unwrap())
        );
        let file = RepoPath::from_internal_string("recorded/file.bin")?;
        assert_eq!(first.at_path(file)?.lfs, Some(true));
        let scanned = load(&recorded)?;
        scanned.directory_rules_for_scan(file.parent().unwrap(), true)?;
        assert_eq!(scanned.at_path(file)?.lfs, Some(true));
        let absent = RepoPath::from_internal_string("unrecorded/file.bin")?;
        assert_eq!(first.at_path(absent)?.lfs, None);
        let absent_scan = load(&recorded)?;
        absent_scan.directory_rules_for_scan(absent.parent().unwrap(), true)?;
        assert_eq!(absent_scan.at_path(absent)?.lfs, None);
        fs::create_dir(root.path().join("unrecorded"))?;
        fs::write(
            root.path().join("unrecorded/.gitattributes"),
            "*.bin -filter\n",
        )?;
        assert_eq!(load(&recorded)?.at_path(absent)?.lfs, Some(false));
        let added_scan = load(&recorded)?;
        added_scan.directory_rules_for_scan(absent.parent().unwrap(), false)?;
        assert_eq!(added_scan.at_path(absent)?.lfs, Some(false));
        fs::remove_file(root.path().join("unrecorded/.gitattributes"))?;
        let removed_scan = load(&recorded)?;
        removed_scan.directory_rules_for_scan(absent.parent().unwrap(), true)?;
        assert_eq!(removed_scan.at_path(absent)?.lfs, None);
        assert_eq!(load(&empty)?.at_path(file)?.lfs, None);
        assert_eq!(load(&recorded)?.at_path(file)?.lfs, Some(true));
        Ok(())
    }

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
            revision_directories: None,
            verified_worktree_files: None,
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
        assert!(!root_rules.may_disable_lfs());
        let ordinary_rules =
            attributes.directory_rules(RepoPath::from_internal_string("ordinary").unwrap())?;
        assert!(ordinary_rules.may_disable_lfs());
        let mut outcome = gix_attributes::search::Outcome::default();
        for name in ["first.bin", "unmatched.txt", "last.bin", "unmatched.txt"] {
            let path = RepoPath::from_internal_string(name).unwrap();
            let values = root_rules.at_path(path, &mut outcome);
            let matched = name.ends_with(".bin");
            assert_eq!(values.lfs, matched.then_some(true));
            assert_eq!(
                values.text,
                matched.then_some(eol::AttributesDigest::Binary)
            );
        }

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

    #[test]
    fn lfs_disable_summary_is_conservative() {
        for bytes in [
            b"*.bin filter=lfs -text\n".as_slice(),
            b"[attr]media filter=lfs -text\n*.bin media\n",
            b"*.bin !filter\n",
        ] {
            assert!(!may_disable_lfs(bytes));
        }
        for bytes in [
            b"*.bin -filter\n".as_slice(),
            b"*.bin filter\n",
            b"*.bin filter=other\n",
            b"[attr]ordinary -filter\n*.bin ordinary\n",
            b"*.bin invalid/name\n",
        ] {
            assert!(may_disable_lfs(bytes));
        }
    }
}
