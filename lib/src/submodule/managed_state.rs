// Copyright 2026 The kk Authors
// SPDX-License-Identifier: Apache-2.0

//! Read-only observations. A retained pin and the contents of a logical
//! directory are independent, particularly after restoring files from backup.

use std::fs;
use std::io;
use std::path::Path;

use crate::backend::CommitId;
use crate::metadata::Identity;

use super::managed::ManagedModules;
use super::managed_working_copy::ManagedModuleError;
use super::managed_working_copy::ManagedModuleWorkingCopy;

/// Checkout relative to its parent. A loaded child can live in a cached parent.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum CheckoutState {
    /// No checkout record in this workspace.
    #[default]
    Uninitialized,
    /// Active checkout.
    Loaded(CommitId),
    /// A retained checkout expected at the module's cache path.
    Cached(CommitId),
    /// Empty baseline at the logical path, possibly with local files.
    UnloadedInPlace(CommitId),
}

impl CheckoutState {
    /// Missing placements do not require a metadata lookup.
    pub fn read(
        registry: &ManagedModules,
        id: Option<Identity>,
    ) -> Result<Self, ManagedModuleError> {
        match id {
            Some(id) => ManagedModuleWorkingCopy::checkout(&registry.scope(id)),
            None => Ok(Self::Uninitialized),
        }
    }

    /// Retained native commit, regardless of visibility.
    pub fn pin(&self) -> Option<&CommitId> {
        match self {
            Self::Uninitialized => None,
            Self::Loaded(pin) | Self::Cached(pin) | Self::UnloadedInPlace(pin) => Some(pin),
        }
    }

    /// Whether this module is active in its parent.
    pub fn loaded(&self) -> bool {
        matches!(self, Self::Loaded(_))
    }
}

/// Occupancy at a validated module path.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectoryState {
    /// No directory entry.
    Missing,
    /// Directory with no entries.
    Empty,
    /// At least one entry, including hidden files.
    NonEmpty,
}

impl DirectoryState {
    /// Only probe the first entry. Permission and iteration errors propagate.
    pub fn read(path: &Path) -> io::Result<Self> {
        match fs::read_dir(path) {
            Ok(mut entries) => match entries.next().transpose()? {
                Some(_) => Ok(Self::NonEmpty),
                None => Ok(Self::Empty),
            },
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::Missing),
            Err(err) => Err(err),
        }
    }
}

/// Facts about one validated logical path, independent of command policy.
pub struct ModuleInspection<'a> {
    /// The checkout bound to this path.
    pub checkout: &'a CheckoutState,
    /// Contents of the logical path, never its retained cache.
    pub directory: DirectoryState,
}

/// Discrepancies between a checkout and local storage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModuleIssue {
    /// Files without a checkout.
    UninitializedFiles,
    /// Files beside a retained cache.
    UnloadedFiles,
    /// An active directory disappeared.
    MissingDirectory,
    /// The retained checkout disappeared.
    MissingCache,
}

impl<'a> ModuleInspection<'a> {
    /// Caller resolves the logical path with child_path before probing.
    pub fn read(checkout: &'a CheckoutState, path: &Path) -> io::Result<Self> {
        Ok(Self {
            checkout,
            directory: DirectoryState::read(path)?,
        })
    }

    /// Supply cache presence only when the caller needs to check it.
    pub fn issue(&self, cache_present: Option<bool>) -> Option<ModuleIssue> {
        match (self.checkout, self.directory) {
            (CheckoutState::Uninitialized, DirectoryState::NonEmpty) => {
                Some(ModuleIssue::UninitializedFiles)
            }
            (CheckoutState::Cached(_), DirectoryState::NonEmpty) => {
                Some(ModuleIssue::UnloadedFiles)
            }
            (CheckoutState::Loaded(_), DirectoryState::Missing) => {
                Some(ModuleIssue::MissingDirectory)
            }
            (CheckoutState::Cached(_), _) if cache_present == Some(false) => {
                Some(ModuleIssue::MissingCache)
            }
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::object_id::ObjectId as _;

    #[test]
    fn occupancy_is_independent_of_checkout() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("child");
        let pin = CommitId::from_hex("1234");
        let cached = CheckoutState::Cached(pin.clone());
        let issue = |state: &CheckoutState| {
            ModuleInspection::read(state, &path)
                .unwrap()
                .issue(Some(false))
        };
        assert_eq!(
            issue(&CheckoutState::Loaded(pin.clone())),
            Some(ModuleIssue::MissingDirectory)
        );
        assert_eq!(issue(&cached), Some(ModuleIssue::MissingCache));
        fs::create_dir(&path)?;
        assert_eq!(issue(&CheckoutState::Uninitialized), None);
        fs::write(path.join(".local"), "private")?;
        assert_eq!(
            issue(&CheckoutState::Uninitialized),
            Some(ModuleIssue::UninitializedFiles)
        );
        assert_eq!(issue(&cached), Some(ModuleIssue::UnloadedFiles));
        assert_eq!(issue(&CheckoutState::UnloadedInPlace(pin)), None);
        Ok(())
    }
}
