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
use std::sync::Arc;
use crate::repo_attributes::{AttributeSource,RepositoryAttributes};
use jj_core::merged_tree::MergedTree;
use jj_core::repo_path::{RepoPath, RepoPathBuf};
use jj_core::store::Store;
use jj_core::tree::TreeMergeExt as _;
use std::collections::BTreeSet;
pub(crate) use jj_git_backend::lfs_state as state;
use jj_git_backend::git_backend::GitBackend;
use crate::repo_attributes::PathAttributes;
pub use jj_git_backend::lfs::{Cache, Pointer};

use std::sync::{OnceLock,RwLock};
use crate::repo_attributes::DirectoryRules;
use futures::{AsyncReadExt as _, StreamExt as _};
use futures::io::AllowStdIo;
use jj_core::backend::TreeValue;
use jj_core::matchers::EverythingMatcher;
use jj_core::merge::Merge;
use jj_core::merged_tree_builder::MergedTreeBuilder;
use crate::lfs_manifest::Manifest;
use jj_core::lfs_pointer::POINTER_LIMIT;

/// Reconciles the tracked LFS manifest after paths are removed from the tree.
pub async fn reconcile_manifest(root: &Path, tree: &MergedTree) -> io::Result<MergedTree> {
    let mut manifest = Manifest::load(tree).await?;
    manifest.reconcile(root, tree).await?;
    manifest.write_tree(tree).await
}

/// Shared attribute and LFS cache state for one working-copy operation.
pub struct WorkingCopyConversion {
    pub cache: Cache,
    pub(crate) attributes: Arc<RepositoryAttributes>,
    manifest: Manifest,
    added_files: OnceLock<RwLock<BTreeSet<RepoPathBuf>>>,
    snapshot_manifest: Option<(MergedTree, BTreeSet<RepoPathBuf>, bool)>,
}

impl WorkingCopyConversion {
    pub(crate) fn from_attributes(
        store: &Store,
        attributes: Arc<RepositoryAttributes>,
        manifest: Manifest,
    ) -> io::Result<Self> {
        let cache = Cache::from_backend(store.backend_impl::<GitBackend>().ok_or_else(|| io::Error::other("LFS requires a Git backend"))?)?;
        Ok(Self {
            cache,
            attributes,
            manifest,
            added_files: OnceLock::new(),
            snapshot_manifest: None,
        })
    }

    pub async fn new(
        store: &Store,
        root: &Path,
        tree: &MergedTree,
        source: AttributeSource,
    ) -> io::Result<Option<Self>> {
        if store.backend_impl::<GitBackend>().is_none() {
            return Ok(None);
        }
        let attributes =
            Arc::new(RepositoryAttributes::load(root, tree, source, &EverythingMatcher).await?);
        Self::with_attributes(store, tree, attributes).await
    }

    pub(crate) async fn with_attributes(
        store: &Store,
        tree: &MergedTree,
        attributes: Arc<RepositoryAttributes>,
    ) -> io::Result<Option<Self>> {
        if store.backend_impl::<GitBackend>().is_none() {
            return Ok(None);
        }
        let manifest = Manifest::load(tree).await?;
        Ok(Some(Self::from_attributes(store, attributes, manifest)?))
    }

    pub(crate) async fn for_snapshot(
        store: &Store,
        root: &Path,
        tree: &MergedTree,
        attributes: Arc<RepositoryAttributes>,
        preserved: Option<BTreeSet<RepoPathBuf>>,
        rules_unchanged: bool,
    ) -> io::Result<Self> {
        let mut manifest = Manifest::load_worktree(root, tree).await?;
        let mut recorded = Manifest::load(tree).await?;
        manifest.files.append(&mut recorded.files);
        manifest.reconcile(root, tree).await?;
        let reconciled_files = manifest.files.clone();
        // Keep the recorded representation when shared rules are removed,
        // including pointers whose payloads are absent or have become small.
        let empty = BTreeSet::new();
        let preserved = match preserved {
            Some(paths) => Some(paths),
            None => state::policy_paths(tree, b"preserved", &empty)?,
        };
        if let Some(mut paths) = preserved {
            manifest.files.append(&mut paths);
            let mut conversion = Self::from_attributes(store, attributes, manifest)?;
            conversion.snapshot_manifest = Some((tree.clone(), reconciled_files, rules_unchanged));
            return Ok(conversion);
        }
        let previous = Self::new(store, root, tree, AttributeSource::Revision)
            .await?
            .expect("Git attributes require a Git backend");
        let mut preserved = BTreeSet::new();
        for path in state::candidates(tree)?.into_keys() {
            if !previous.matches(&path)? {
                continue;
            }
            // A resolved tree's candidate paths already prove the blob is an
            // empty file or a pointer. Merged sides still need resolution below.
            if tree.tree_ids().is_resolved() {
                preserved.insert(path);
                continue;
            }
            let value = tree.path_value(&path).await.map_err(io::Error::other)?;
            for value in value.adds().flatten() {
                if let TreeValue::File { id, .. } = value
                    && state::small_contents(store, id)?.is_some()
                {
                    preserved.insert(path.clone());
                    break;
                }
            }
        }
        state::remember_policy(tree, b"preserved", &empty, &preserved)?;
        manifest.files.append(&mut preserved);
        let mut conversion = Self::from_attributes(store, attributes, manifest)?;
        conversion.snapshot_manifest = Some((tree.clone(), reconciled_files, rules_unchanged));
        Ok(conversion)
    }

    pub(crate) fn filter(&self, path: &RepoPath) -> io::Result<Option<bool>> {
        if crate::lfs_manifest::is_control_file(path) {
            return Ok(Some(false));
        }
        Ok(self.attributes.at_path(path)?.lfs)
    }

    /// Returns a matcher that reuses attribute rules for consecutive paths in a directory.
    pub fn directory_matcher(&self) -> impl FnMut(&RepoPath) -> io::Result<bool> + '_ {
    let mut directory_context: Option<(
        RepoPathBuf,
        Arc<DirectoryRules>,
        gix_attributes::search::Outcome,
    )> = None;
        move |path| {
        let filter = if crate::lfs_manifest::is_control_file(path) {
            Some(false)
        } else {
            let directory = path.parent().unwrap_or(RepoPath::root());
            if directory_context
                .as_ref()
                .is_none_or(|(loaded, _, _)| &**loaded != directory)
            {
                directory_context = Some((
                    directory.to_owned(),
                    self.attributes.directory_rules(directory)?,
                    gix_attributes::search::Outcome::default(),
                ));
            }
            let (_, rules, outcome) = directory_context.as_mut().unwrap();
            rules.at_path(path, outcome).lfs
        };
            Ok(filter.unwrap_or_else(|| self.is_recorded(path)))
        }
    }

    pub fn matches(&self, path: &RepoPath) -> io::Result<bool> {
        Ok(self.filter(path)?.unwrap_or_else(|| self.is_recorded(path)))
    }

    pub(crate) fn is_recorded(&self, path: &RepoPath) -> bool {
        self.manifest.files.contains(path)
            || self
                .added_files
                .get()
                .is_some_and(|files| files.read().unwrap().contains(path))
    }

    pub(crate) fn track_file(
        &self,
        path: &RepoPath,
        attributes: PathAttributes,
        size: u64,
        limit: u64,
        is_new_file: bool,
    ) -> (bool, bool) {
        if crate::lfs_manifest::is_control_file(path) {
            return (false, self.is_recorded(path));
        }
        let filter = attributes.lfs;
        let recorded = self.is_recorded(path);
        if filter == Some(false) {
            return (false, recorded);
        }

        let track = filter == Some(true) || (is_new_file && size > limit);
        if track && !recorded {
            self.added_files
                .get_or_init(Default::default)
                .write()
                .unwrap()
                .insert(path.to_owned());
        }

        (recorded || track, recorded)
    }

    pub(crate) async fn into_snapshot_manifest(
        self,
        root: &Path,
        tree: &MergedTree,
        only_ordinary_file_edits: bool,
    ) -> io::Result<Manifest> {
        let mut manifest = self.manifest;
        let added = self.added_files.into_inner();
        if added.is_none()
            && let Some((original, files, rules_unchanged)) = self.snapshot_manifest
            && (original.tree_ids_and_labels() == tree.tree_ids_and_labels()
                || ((rules_unchanged || only_ordinary_file_edits) && files.is_empty()))
        {
            // Unchanged rules cannot create a manifest record if there were no
            // records or new LFS associations before this scan.
            manifest.files = files;
            return Ok(manifest);
        }
        if let Some(files) = added {
            manifest.files.append(&mut files.into_inner().unwrap());
        }
        manifest.reconcile(root, tree).await?;
        Ok(manifest)
    }

    /// Applies explicit ordinary-storage rules even to sparse-excluded pointers.
    pub(crate) async fn restore_ordinary_files(
        &self,
        tree: &MergedTree,
        eol: Option<&crate::eol::EolRules>,
        fallback: &crate::eol::TargetEolStrategy,
    ) -> io::Result<MergedTree> {
        let mut builder = None;
        let mut directory_rules: Option<(RepoPathBuf, Arc<DirectoryRules>)> = None;
        let mut directory_tree = None;
        let mut outcome = gix_attributes::search::Outcome::default();
        let mut bytes = Vec::new();
        let added_files = self
            .added_files
            .get()
            .map(|files| files.read().unwrap().clone())
            .unwrap_or_default();
        for path in self.manifest.files.union(&added_files) {
            let directory = path.parent().unwrap_or(RepoPath::root());
            if directory_rules
                .as_ref()
                .is_none_or(|(current, _)| &**current != directory)
            {
                directory_rules = Some((
                    directory.to_owned(),
                    self.attributes.directory_rules(directory)?,
                ));
                directory_tree = None;
                outcome = gix_attributes::search::Outcome::default();
            }
            let (_, rules) = directory_rules.as_ref().unwrap();
            if !rules.may_disable_lfs() || rules.at_path(path, &mut outcome).lfs != Some(false) {
                continue;
            }
            let path_value;
            let values = if let Some((_, basename)) = path.split() {
                if directory_tree.is_none() {
                    directory_tree = Some(
                        tree.trees()
                            .await
                            .map_err(io::Error::other)?
                            .sub_tree_recursive(directory)
                            .await
                            .map_err(io::Error::other)?,
                    );
                }
                directory_tree
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .map_or_else(Merge::absent, |trees| trees.value(basename))
            } else {
                path_value = tree.path_value(path).await.map_err(io::Error::other)?;
                path_value.map(Option::as_ref)
            };
            let Some(value) = values.as_resolved() else {
                return Err(io::Error::other(format!(
                    "Resolve the LFS conflict at {path:?} before disabling LFS"
                )));
            };
            let Some(TreeValue::File {
                id,
                executable,
                copy_id,
            }) = value
            else {
                continue;
            };

            bytes.clear();
            tree.store()
                .read_file(path, id)
                .await
                .map_err(io::Error::other)?
                .take(POINTER_LIMIT)
                .read_to_end(&mut bytes)
                .await?;
            let Some(pointer) = Pointer::parse(&bytes) else {
                continue;
            };
            let payload = self.cache.open(&pointer)?.ok_or_else(|| {
                io::Error::other(format!(
                    "LFS content for {path:?} is unavailable; fetch it before disabling LFS"
                ))
            })?;
            let contents = AllowStdIo::new(payload);
            let mut ordinary = if let Some(rules) = eol {
                rules.policy(path)?.clean(contents, tree, path).await?
            } else {
                fallback.convert_eol_for_snapshot(contents).await?
            };
            let new_id = tree
                .store()
                .write_file(path, &mut ordinary)
                .await
                .map_err(io::Error::other)?;
            if new_id != *id {
                let restored = Merge::normal(TreeValue::File {
                    id: new_id,
                    executable: *executable,
                    copy_id: copy_id.clone(),
                });
                builder
                    .get_or_insert_with(|| MergedTreeBuilder::new(tree.clone()))
                    .set_or_remove_merge(path.clone(), restored)
                    .map_err(io::Error::other)?;
            }
        }

        match builder {
            Some(builder) => builder.write_tree().await.map_err(io::Error::other),
            None => Ok(tree.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use pollster::FutureExt as _;
    use jj_core::backend::CopyId;
    use crate::eol::{CheckoutEol, EolConversionMode, TargetEolStrategy};
    #[test]
    fn unchanged_lfs_updates_preserve_unrelated_merge() -> Result<(), Box<dyn std::error::Error>> {
        for has_manifest in [false, true] {
            let root = tempfile::tempdir()?;
            let settings = jj_git_backend::git_backend::GitBackendSettings { git_executable: "git".into(), write_change_id_header: false, user_name: "test".into(), user_email: "test@example.org".into() };
            let backend_path = root.path().join("store");
            fs::create_dir(&backend_path)?;
            let store = Store::new(
                Box::new(GitBackend::init_internal(
                    &settings,
                    &backend_path,
                    gix::hash::Kind::Sha1,
                )?),
                jj_core::signing::Signer::new(None, vec![]),
                jj_core::files::MergeOptions { hunk_level: jj_core::files::FileMergeHunkLevel::Line, same_change: jj_core::merge::SameChange::Accept },
            );
            let mut manifest = Manifest::default();
            if has_manifest {
                manifest
                    .files
                    .insert(RepoPathBuf::from_internal_string("asset.bin")?);
            }
            let encoded = manifest.encode()?;
            let file_path = RepoPath::from_internal_string("file")?;
            let make_tree = |contents: &str| -> jj_core::backend::BackendResult<MergedTree> {
                let mut builder = MergedTreeBuilder::new(store.empty_merged_tree());
                let mut entries = vec![(file_path, contents.as_bytes())];
                if let Some(bytes) = &encoded {
                    entries.push((crate::lfs_manifest::path(), bytes));
                }
                for (path, mut bytes) in entries {
                    let id = store.write_file(path, &mut bytes).block_on()?;
                    builder.set_or_remove(
                        path.to_owned(),
                        Some(TreeValue::File {
                            id,
                            executable: false,
                            copy_id: CopyId::placeholder(),
                        }),
                    );
                }
                builder.write_tree().block_on()
            };
            let tree = MergedTree::merge_no_resolve(Merge::from_removes_adds(
                vec![(make_tree("a\nb\nc\n")?, "base".to_owned())],
                vec![
                    (make_tree("A\nb\nc\n")?, "left".to_owned()),
                    (make_tree("a\nb\nC\n")?, "right".to_owned()),
                ],
            ));
            // This merge can resolve, but an unchanged LFS operation must leave
            // unrelated tree values and their conflict labels alone.
            assert!(tree.clone().resolve().block_on()?.tree_ids().is_resolved());
            let conversion =
                WorkingCopyConversion::new(&store, root.path(), &tree, AttributeSource::Revision)
                    .block_on()?
                    .unwrap();
            let restored = conversion
                .restore_ordinary_files(
                    &tree,
                    None,
                    &TargetEolStrategy::new(EolConversionMode::None, CheckoutEol::Lf),
                )
                .block_on()?;
            assert_eq!(restored.tree_ids_and_labels(), tree.tree_ids_and_labels());
            let written = manifest.write_tree(&tree).block_on()?;
            assert_eq!(written.tree_ids_and_labels(), tree.tree_ids_and_labels());
        }
        Ok(())
    }

}
