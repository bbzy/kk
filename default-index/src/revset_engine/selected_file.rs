// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

use std::cell::RefCell;
use std::num::NonZeroUsize;

use clru::CLruCache;
use jj_core::backend::BackendResult;
use jj_core::backend::TreeEntryReader;
use jj_core::backend::TreeId;
use jj_core::backend::TreeValue;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;
use jj_core::repo_path::RepoPathComponentBuf;

/// Named entries visited by one exact-file predicate. At a given depth the
/// directory and basename are fixed for the entire walk.
pub(super) struct SelectedFile {
    components: Vec<(RepoPathBuf, RepoPathComponentBuf)>,
    entries: RefCell<CLruCache<(usize, TreeId), Option<TreeValue>>>,
}

impl SelectedFile {
    pub(super) fn new(path: &RepoPath) -> Self {
        let mut components: Vec<_> = path
            .ancestors()
            .filter_map(|path| path.split())
            .map(|(dir, name)| (dir.to_owned(), name.to_owned()))
            .collect();
        components.reverse();
        debug_assert!(!components.is_empty());
        Self {
            components,
            entries: RefCell::new(CLruCache::new(NonZeroUsize::new(1000).unwrap())),
        }
    }

    pub(super) fn changed(
        &self,
        reader: &dyn TreeEntryReader,
        before: &TreeId,
        after: &TreeId,
    ) -> BackendResult<bool> {
        let mut before = Some(TreeValue::Tree(before.clone()));
        let mut after = Some(TreeValue::Tree(after.clone()));
        let mut cache = self.entries.borrow_mut();
        for (depth, (dir, name)) in self.components.iter().enumerate() {
            let as_dir = |value| match value {
                Some(TreeValue::Tree(id)) => Some(id),
                _ => None,
            };
            let (left, right) = (as_dir(before), as_dir(after));
            if left == right {
                return Ok(false);
            }
            let mut read = |id: Option<TreeId>| -> BackendResult<Option<TreeValue>> {
                let Some(id) = id else { return Ok(None) };
                let key = (depth, id);
                if let Some(value) = cache.get(&key) {
                    return Ok(value.clone());
                }
                let value = reader.read_tree_entry(dir, &key.1, name)?;
                cache.put(key, value.clone());
                Ok(value)
            };
            before = read(left)?;
            after = read(right)?;
        }
        // The ordinary file diff omits directories at the selected path.
        let file = |value: Option<TreeValue>| value.filter(|v| !matches!(v, TreeValue::Tree(_)));
        Ok(file(before) != file(after))
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use jj_core::backend::SymlinkId;
    use jj_core::object_id::ObjectId as _;
    use jj_core::repo_path::RepoPathComponent;

    use super::*;

    #[test]
    fn shared_tree_at_different_depths_looks_up_different_names() {
        // Tree 1 contains d pointing to tree 2. Tree 2 contains only f.
        struct Reader(Cell<usize>);

        impl TreeEntryReader for Reader {
            fn read_tree_entry(
                &self,
                dir: &RepoPath,
                id: &TreeId,
                name: &RepoPathComponent,
            ) -> BackendResult<Option<TreeValue>> {
                self.0.set(self.0.get() + 1);
                let value = match (
                    dir.as_internal_file_string(),
                    id.as_bytes(),
                    name.as_internal_str(),
                ) {
                    ("", [1], "d") => Some(TreeValue::Tree(TreeId::new(vec![2]))),
                    ("", [2], "d") => None,
                    ("d", [2], "f") => Some(TreeValue::Symlink(SymlinkId::new(vec![3]))),
                    path => panic!("unexpected tree lookup: {path:?}"),
                };
                Ok(value)
            }
        }

        let reader = Reader(Cell::new(0));
        let file = SelectedFile::new(RepoPath::from_internal_string("d/f").unwrap());
        let first = TreeId::new(vec![1]);
        let second = TreeId::new(vec![2]);
        assert!(file.changed(&reader, &first, &second).unwrap());
        assert!(file.changed(&reader, &second, &first).unwrap());
        assert!(!file.changed(&reader, &second, &second).unwrap());
        assert_eq!(reader.0.get(), 3);
    }
}
