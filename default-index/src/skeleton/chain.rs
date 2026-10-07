// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Copy-on-write, blocked member trees. Splits share whole subtrees; positions
//! are sorted keys, not globally contiguous ranges and not chain-ID mappings.

use std::io;

use super::storage::Storage;
use super::storage::invalid;
use super::storage::u32_at;
use super::storage::u64_at;

const HEADER: usize = 24;
const LEAF: usize = (4096 - HEADER) / 4;
const BRANCH: usize = (4096 - HEADER) / 16;

#[derive(Clone, Copy)]
pub(super) struct Summary {
    pub height: u32,
    pub count: u32,
    pub min: u32,
    pub max: u32,
    pub len: usize,
}

impl Storage {
    pub fn summary(&self, root: u64) -> io::Result<Summary> {
        let bytes = self.read(true, root, HEADER)?;
        let result = Summary {
            height: u32_at(bytes, 0)?,
            count: u32_at(bytes, 4)?,
            min: u32_at(bytes, 8)?,
            max: u32_at(bytes, 12)?,
            len: u32_at(bytes, 16)? as usize,
        };
        if result.height > 32
            || result.len == 0
            || result.min > result.max
            || result.len > if result.height == 0 { LEAF } else { BRANCH }
        {
            return Err(invalid());
        }
        Ok(result)
    }

    fn leaf(&mut self, values: &[u32]) -> io::Result<u64> {
        if values.is_empty() {
            return Ok(0);
        }
        if values.len() > LEAF || values.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(invalid());
        }
        let mut bytes = Vec::with_capacity(HEADER + values.len() * 4);
        for value in [
            0,
            values.len() as u32,
            values[0],
            *values.last().unwrap(),
            values.len() as u32,
            0,
        ] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        for value in values {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        self.append(true, &bytes)
    }

    fn branch(&mut self, children: &[u64]) -> io::Result<u64> {
        if children.is_empty() {
            return Ok(0);
        }
        if children.len() > BRANCH {
            return Err(invalid());
        }
        let summaries = children
            .iter()
            .map(|&root| self.summary(root))
            .collect::<io::Result<Vec<_>>>()?;
        let height = summaries[0].height + 1;
        if summaries.iter().any(|s| s.height + 1 != height)
            || summaries.windows(2).any(|pair| pair[0].max >= pair[1].min)
        {
            return Err(invalid());
        }
        let count = summaries
            .iter()
            .try_fold(0_u32, |sum, s| sum.checked_add(s.count).ok_or_else(invalid))?;
        let mut bytes = Vec::with_capacity(HEADER + children.len() * 16);
        for value in [
            height,
            count,
            summaries[0].min,
            summaries.last().unwrap().max,
            children.len() as u32,
            0,
        ] {
            bytes.extend_from_slice(&value.to_le_bytes());
        }
        for (&child, summary) in children.iter().zip(&summaries) {
            bytes.extend_from_slice(&summary.max.to_le_bytes());
            bytes.extend_from_slice(&summary.count.to_le_bytes());
            bytes.extend_from_slice(&child.to_le_bytes());
        }
        self.append(true, &bytes)
    }

    pub fn children(&self, root: u64) -> io::Result<Vec<u64>> {
        let summary = self.summary(root)?;
        if summary.height == 0 {
            return Err(invalid());
        }
        let bytes = self.read(true, root, HEADER + summary.len * 16)?;
        (0..summary.len)
            .map(|i| u64_at(bytes, HEADER + i * 16 + 8))
            .collect()
    }

    fn values(&self, root: u64) -> io::Result<Vec<u32>> {
        let summary = self.summary(root)?;
        if summary.height != 0 {
            return Err(invalid());
        }
        let bytes = self.read(true, root, HEADER + summary.len * 4)?;
        (0..summary.len)
            .map(|i| u32_at(bytes, HEADER + i * 4))
            .collect()
    }

    pub fn tree_build(&mut self, values: &[u32]) -> io::Result<u64> {
        let mut roots = values
            .chunks(LEAF)
            .map(|chunk| self.leaf(chunk))
            .collect::<io::Result<Vec<_>>>()?;
        while roots.len() > 1 {
            roots = roots
                .chunks(BRANCH)
                .map(|chunk| self.branch(chunk))
                .collect::<io::Result<Vec<_>>>()?;
        }
        Ok(roots.first().copied().unwrap_or(0))
    }

    fn normalize(&self, mut root: u64) -> io::Result<u64> {
        while root != 0 {
            let summary = self.summary(root)?;
            if summary.height == 0 || summary.len != 1 {
                break;
            }
            root = self.children(root)?[0];
        }
        Ok(root)
    }

    pub fn tree_split(&mut self, root: u64, pivot: u32) -> io::Result<(u64, u64)> {
        let (left, right) = self.split_inner(root, pivot)?;
        Ok((self.normalize(left)?, self.normalize(right)?))
    }

    fn split_inner(&mut self, root: u64, pivot: u32) -> io::Result<(u64, u64)> {
        if root == 0 {
            return Ok((0, 0));
        }
        let summary = self.summary(root)?;
        if pivot < summary.min {
            return Ok((0, root));
        }
        if pivot > summary.max {
            return Ok((root, 0));
        }
        if summary.height == 0 {
            let values = self.values(root)?;
            let low = values.partition_point(|&pos| pos < pivot);
            let high = values.partition_point(|&pos| pos <= pivot);
            return Ok((self.leaf(&values[..low])?, self.leaf(&values[high..])?));
        }
        let children = self.children(root)?;
        let mut left = Vec::new();
        let mut right = Vec::new();
        for child in children {
            let (a, b) = self.split_inner(child, pivot)?;
            if a != 0 {
                left.push(a);
            }
            if b != 0 {
                right.push(b);
            }
        }
        Ok((self.branch(&left)?, self.branch(&right)?))
    }

    /// Join balanced trees. Only their touching spines and boundary leaves are
    /// rebuilt; joining two roots never grows an unbalanced binary rope.
    pub fn tree_join(&mut self, left: u64, right: u64) -> io::Result<u64> {
        if left == 0 {
            return Ok(right);
        }
        if right == 0 {
            return Ok(left);
        }
        if self.summary(left)?.max >= self.summary(right)?.min {
            return Err(invalid());
        }
        let roots = self.join_inner(left, right)?;
        if roots.len() == 1 {
            self.normalize(roots[0])
        } else {
            self.branch(&roots)
        }
    }

    fn join_inner(&mut self, left: u64, right: u64) -> io::Result<Vec<u64>> {
        let a = self.summary(left)?;
        let b = self.summary(right)?;
        if a.height == 0 && b.height == 0 {
            let mut values = self.values(left)?;
            values.extend(self.values(right)?);
            if values.len() <= LEAF {
                return Ok(vec![self.leaf(&values)?]);
            }
            let mid = values.len() / 2;
            return Ok(vec![self.leaf(&values[..mid])?, self.leaf(&values[mid..])?]);
        }
        let mut children = if a.height == b.height {
            let mut values = self.children(left)?;
            let mut right = self.children(right)?;
            let last = values.pop().ok_or_else(invalid)?;
            let first = right.remove(0);
            values.extend(self.join_inner(last, first)?);
            values.extend(right);
            values
        } else if a.height > b.height {
            let mut values = self.children(left)?;
            let last = values.pop().ok_or_else(invalid)?;
            values.extend(self.join_inner(last, right)?);
            values
        } else {
            let mut values = self.children(right)?;
            let first = values.remove(0);
            let mut joined = self.join_inner(left, first)?;
            joined.extend(values);
            joined
        };
        if children.len() <= BRANCH {
            return Ok(vec![self.branch(&children)?]);
        }
        let right = children.split_off(children.len() / 2);
        Ok(vec![self.branch(&children)?, self.branch(&right)?])
    }

    pub fn tree_floor(&self, mut root: u64, limit: u32) -> io::Result<Option<u32>> {
        for _ in 0..34 {
            if root == 0 {
                return Ok(None);
            }
            let summary = self.summary(root)?;
            if limit < summary.min {
                return Ok(None);
            }
            if limit >= summary.max {
                return Ok(Some(summary.max));
            }
            if summary.height == 0 {
                let bytes = self.read(true, root, HEADER + summary.len * 4)?;
                let mut low = 0;
                let mut high = summary.len;
                while low < high {
                    let mid = (low + high) / 2;
                    if u32_at(bytes, HEADER + mid * 4)? <= limit {
                        low = mid + 1;
                    } else {
                        high = mid;
                    }
                }
                return if low == 0 {
                    Ok(None)
                } else {
                    Ok(Some(u32_at(bytes, HEADER + (low - 1) * 4)?))
                };
            }
            let bytes = self.read(true, root, HEADER + summary.len * 16)?;
            let mut low = 0;
            let mut high = summary.len;
            while low < high {
                let mid = (low + high) / 2;
                if u32_at(bytes, HEADER + mid * 16)? < limit {
                    low = mid + 1;
                } else {
                    high = mid;
                }
            }
            let child = u64_at(bytes, HEADER + low * 16 + 8)?;
            if self.summary(child)?.min <= limit {
                root = child;
            } else if low != 0 {
                return Ok(Some(u32_at(bytes, HEADER + (low - 1) * 16)?));
            } else {
                return Ok(None);
            }
        }
        Err(invalid())
    }

    pub fn tree_contains(&self, root: u64, pos: u32) -> io::Result<bool> {
        Ok(self.tree_floor(root, pos)? == Some(pos))
    }

    #[cfg(test)]
    pub fn tree_values(&self, root: u64) -> io::Result<Vec<u32>> {
        if root == 0 {
            return Ok(Vec::new());
        }
        if self.summary(root)?.height == 0 {
            return self.values(root);
        }
        let mut values = Vec::new();
        for child in self.children(root)? {
            values.extend(self.tree_values(child)?);
        }
        Ok(values)
    }

    pub fn copy_tree(
        &self,
        root: u64,
        start: usize,
        target: &mut Self,
        copied: &mut std::collections::HashMap<u64, u64>,
    ) -> io::Result<u64> {
        if root == 0 || super::storage::segment(root) < start {
            return Ok(root);
        }
        if let Some(&found) = copied.get(&root) {
            return Ok(found);
        }
        let result = if self.summary(root)?.height == 0 {
            target.leaf(&self.values(root)?)?
        } else {
            let children = self
                .children(root)?
                .into_iter()
                .map(|child| self.copy_tree(child, start, target, copied))
                .collect::<io::Result<Vec<_>>>()?;
            target.branch(&children)?
        };
        copied.insert(root, result);
        Ok(result)
    }
}
