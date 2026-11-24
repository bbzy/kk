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

use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;

use futures::AsyncRead;
use futures::AsyncReadExt as _;
use futures::Stream;
use futures::StreamExt as _;
use gix_filter::eol;
use pollster::FutureExt as _;
use rayon::prelude::*;

use super::EolConversionMode;
use super::EolPolicy;
use super::EolRules;
use super::EolSettings;
use super::TargetEolStrategy;
use jj_core::backend::TreeValue;
use jj_core::merged_tree::MergedTree;
use crate::repo_attributes::AttributeSource;
use jj_core::repo_path::RepoPath;
use jj_core::repo_path::RepoPathBuf;

type WorkingContent = (&'static str, Option<ContentInfo>);

/// Actual content and policies for one path. Inspection does not modify files.
pub struct EolInspection {
    /// Endings in the selected recorded tree, or the kind of a non-file entry.
    pub recorded: String,
    /// Endings on disk, or missing/non-file status.
    pub working: String,
    /// What snapshot would do to current working bytes.
    pub snapshot: String,
    /// What checkout would do to the selected recorded bytes.
    pub checkout: String,
    /// Winning repository attributes used for snapshot.
    pub snapshot_sources: Vec<String>,
    /// Winning repository attributes used for checkout.
    pub checkout_sources: Vec<String>,
}

/// Read-only inspector using the same rule resolution as snapshot and checkout.
pub struct EolInspector {
    root: PathBuf,
    recorded: MergedTree,
    current: MergedTree,
    settings: EolSettings,
    snapshot: EolRules,
    checkout: EolRules,
    #[cfg(feature = "git")]
    snapshot_lfs: Option<crate::lfs::WorkingCopyConversion>,
    #[cfg(feature = "git")]
    checkout_lfs: Option<crate::lfs::WorkingCopyConversion>,
}

impl EolInspector {
    /// Load rules without snapshotting, updating caches or creating LFS objects.
    pub async fn load(
        root: &Path,
        recorded: &MergedTree,
        current: &MergedTree,
        settings: EolSettings,
    ) -> io::Result<Self> {
        let snapshot = EolRules::for_inspection(root, current, AttributeSource::Worktree, settings);
        let checkout =
            EolRules::for_inspection(root, recorded, AttributeSource::Revision, settings);
        #[cfg(feature = "git")]
        let snapshot_lfs = crate::lfs::WorkingCopyConversion::with_attributes(
            current.store(),
            current,
            snapshot.attributes.clone(),
        )
        .await?;
        #[cfg(feature = "git")]
        let checkout_lfs = crate::lfs::WorkingCopyConversion::with_attributes(
            recorded.store(),
            recorded,
            checkout.attributes.clone(),
        )
        .await?;
        Ok(Self {
            root: root.to_owned(),
            recorded: recorded.clone(),
            current: current.clone(),
            settings,
            snapshot,
            checkout,
            #[cfg(feature = "git")]
            snapshot_lfs,
            #[cfg(feature = "git")]
            checkout_lfs,
        })
    }

    /// Inspect actual bytes and resolve policies for `path`.
    pub async fn inspect(&self, path: &RepoPath) -> io::Result<EolInspection> {
        self.inspect_prepared(path, None).await
    }

    fn read_working(root: &Path, path: &RepoPath) -> io::Result<WorkingContent> {
        let disk = path.to_fs_path(root).map_err(io::Error::other)?;
        Ok(match fs::symlink_metadata(&disk) {
            Ok(metadata) if metadata.is_file() => {
                let info = ContentInfo::read(futures::io::AllowStdIo::new(fs::File::open(disk)?))
                    .block_on()?;
                (info.endings(), Some(info))
            }
            Ok(metadata) if metadata.is_symlink() => ("symlink", None),
            Ok(_) => ("non-file", None),
            Err(err) if err.kind() == io::ErrorKind::NotFound => ("missing", None),
            Err(err) => return Err(err),
        })
    }

    /// Inspect a batch in input order. Only worktree reads run concurrently;
    /// each recorded blob is consumed before opening the next one.
    pub fn inspect_paths<'a>(
        &'a self,
        paths: &'a [RepoPathBuf],
    ) -> impl Stream<Item = (&'a RepoPath, io::Result<EolInspection>)> + 'a {
        let root = self.root.as_path();
        let working = if paths.len() >= 16 {
            paths
                .par_iter()
                .with_min_len(paths.len().div_ceil(4))
                .map(|path| Self::read_working(root, path))
                .collect()
        } else {
            Vec::new()
        };
        let mut working = working.into_iter();
        let paths = paths
            .iter()
            .map(move |path| (path.as_ref(), working.next()));
        futures::stream::iter(paths)
            .then(async move |(path, working)| (path, self.inspect_prepared(path, working).await))
    }

    async fn inspect_prepared(
        &self,
        path: &RepoPath,
        working: Option<io::Result<WorkingContent>>,
    ) -> io::Result<EolInspection> {
        let (recorded, recorded_info) = read_recorded(&self.recorded, path, false).await?;
        let (working, working_info) =
            working.unwrap_or_else(|| Self::read_working(&self.root, path))?;
        #[cfg_attr(not(feature = "git"), expect(unused_mut))]
        let mut snapshot_rules = self.snapshot.attributes.resolve(path, true)?;
        #[cfg_attr(not(feature = "git"), expect(unused_mut))]
        let mut checkout_rules = self.checkout.attributes.resolve(path, true)?;
        #[cfg(feature = "git")]
        let (snapshot_lfs, checkout_lfs) = (
            inspect_lfs(self.snapshot_lfs.as_ref(), path, &mut snapshot_rules),
            inspect_lfs(self.checkout_lfs.as_ref(), path, &mut checkout_rules),
        );
        #[cfg(not(feature = "git"))]
        let (snapshot_lfs, checkout_lfs) = (false, false);
        let snapshot_policy = self.snapshot.policy_for_attributes(snapshot_rules.values);
        let checkout_policy = self.checkout.policy_for_attributes(checkout_rules.values);
        let previous = if working_info
            .as_ref()
            .is_some_and(|info| info.stats.crlf > 0 && !info.stats.is_binary())
            && snapshot_policy.digest.is_auto_text()
        {
            read_recorded(&self.current, path, true).await?.1
        } else {
            None
        };
        let snapshot = action(
            self.settings,
            snapshot_policy,
            working_info.as_ref(),
            previous.as_ref(),
            snapshot_lfs,
            false,
            if recorded == "submodule" {
                "submodule"
            } else {
                working
            },
        );
        let checkout = action(
            self.settings,
            checkout_policy,
            recorded_info.as_ref(),
            None,
            checkout_lfs,
            true,
            recorded,
        );
        Ok(EolInspection {
            recorded: if checkout_lfs && recorded_info.as_ref().is_some_and(|info| info.lfs_pointer)
            {
                format!("{recorded}(lfs-pointer)")
            } else {
                recorded.to_owned()
            },
            working: working.to_owned(),
            snapshot,
            checkout,
            snapshot_sources: snapshot_rules.sources,
            checkout_sources: checkout_rules.sources,
        })
    }
}

#[cfg(feature = "git")]
fn inspect_lfs(
    conversion: Option<&crate::lfs::WorkingCopyConversion>,
    path: &RepoPath,
    rules: &mut crate::repo_attributes::ResolvedAttributes,
) -> bool {
    let Some(conversion) = conversion else {
        return false;
    };
    if crate::lfs_manifest::is_control_file(path) {
        return false;
    }
    rules.values.lfs.unwrap_or_else(|| {
        let recorded = conversion.is_recorded(path);
        if recorded {
            rules.sources.push(".kklfs".to_owned());
        }
        recorded
    })
}

fn action(
    settings: EolSettings,
    policy: EolPolicy,
    content: Option<&ContentInfo>,
    previous: Option<&ContentInfo>,
    lfs: bool,
    checkout: bool,
    kind: &str,
) -> String {
    let Some(content) = content else {
        return match kind {
            "symlink" | "submodule" | "directory" | "non-file" => "not-applicable".to_owned(),
            _ => format!("unavailable({kind})"),
        };
    };
    if lfs {
        return "preserve(lfs)".to_owned();
    }
    match settings.conversion {
        EolConversionMode::None => "preserve(disabled)".to_owned(),
        EolConversionMode::Input if checkout => "preserve(input-only)".to_owned(),
        EolConversionMode::Input | EolConversionMode::InputOutput => {
            if content.legacy_binary {
                "preserve(binary)".to_owned()
            } else if checkout {
                "crlf".to_owned()
            } else {
                "lf".to_owned()
            }
        }
        EolConversionMode::Attributes | EolConversionMode::Auto => {
            if policy.digest == eol::AttributesDigest::Binary {
                "preserve".to_owned()
            } else if policy.digest.is_auto_text() && content.stats.is_binary() {
                "preserve(binary)".to_owned()
            } else if checkout {
                if content
                    .stats
                    .will_convert_lf_to_crlf(policy.digest, policy.config)
                {
                    "crlf".to_owned()
                } else {
                    format!("preserve({})", content.endings())
                }
            } else if policy.digest.is_auto_text()
                && previous.is_some_and(|info| !info.stats.is_binary() && info.stats.crlf > 0)
            {
                "preserve(recorded-crlf)".to_owned()
            } else {
                "lf".to_owned()
            }
        }
    }
}

async fn read_recorded(
    tree: &MergedTree,
    path: &RepoPath,
    conflict_fallback: bool,
) -> io::Result<(&'static str, Option<ContentInfo>)> {
    let value = tree.path_value(path).await.map_err(io::Error::other)?;
    let value = if let Some(value) = value.as_normal() {
        Some(value)
    } else if conflict_fallback {
        value.adds().flatten().next()
    } else {
        return Ok(("conflict", None));
    };
    match value {
        Some(TreeValue::File { id, .. }) => {
            let info = ContentInfo::read(
                tree.store()
                    .read_file(path, id)
                    .await
                    .map_err(io::Error::other)?,
            )
            .await?;
            Ok((info.endings(), Some(info)))
        }
        Some(TreeValue::Symlink(_)) => Ok(("symlink", None)),
        Some(TreeValue::GitSubmodule(_)) => Ok(("submodule", None)),
        Some(TreeValue::Tree(_)) => Ok(("directory", None)),
        None => Ok(("missing", None)),
    }
}

struct ContentInfo {
    stats: eol::Stats,
    legacy_binary: bool,
    lfs_pointer: bool,
}

impl ContentInfo {
    async fn read(mut reader: impl AsyncRead + Unpin) -> io::Result<Self> {
        let mut stats = eol::Stats::default();
        let mut prefix = Vec::new();
        let mut last = None;
        let mut length = 0;
        let mut buffer = [0; 65536];
        loop {
            let n = reader.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            length += n;
            let bytes = &buffer[..n];
            prefix.extend_from_slice(
                &bytes[..n
                    .min((TargetEolStrategy::PROBE_LIMIT as usize).saturating_sub(prefix.len()))],
            );
            let mut part = eol::Stats::from_bytes(bytes);
            if last == Some(b'\r') && bytes[0] == b'\n' {
                stats.lone_cr -= 1;
                part.lone_lf -= 1;
                stats.crlf += 1;
            }
            last = bytes.last().copied();
            // Only the actual end-of-file DOS marker is special, not each chunk's last byte.
            if last == Some(0x1a) {
                part.non_printable += 1;
            }
            stats.null += part.null;
            stats.lone_cr += part.lone_cr;
            stats.lone_lf += part.lone_lf;
            stats.crlf += part.crlf;
            stats.printable += part.printable;
            stats.non_printable += part.non_printable;
        }
        if last == Some(0x1a) {
            stats.non_printable -= 1;
        }
        if prefix.len() == TargetEolStrategy::PROBE_LIMIT as usize && prefix.last() == Some(&b'\r')
        {
            prefix.pop();
        }
        #[cfg(feature = "git")]
        let lfs_pointer = length <= prefix.len() && crate::lfs::Pointer::parse(&prefix).is_some();
        #[cfg(not(feature = "git"))]
        let lfs_pointer = {
            let _ = length;
            false
        };
        Ok(Self {
            stats,
            lfs_pointer,
            legacy_binary: super::is_binary(&prefix),
        })
    }

    fn endings(&self) -> &'static str {
        if self.stats.is_binary() {
            "binary"
        } else if self.stats.crlf > 0 && self.stats.lone_lf > 0 {
            "mixed"
        } else if self.stats.crlf > 0 {
            "crlf"
        } else if self.stats.lone_lf > 0 {
            "lf"
        } else {
            "none"
        }
    }
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::task::Context;
    use std::task::Poll;

    use super::*;

    struct ShortReads<'a> {
        bytes: &'a [u8],
        limit: usize,
    }

    impl AsyncRead for ShortReads<'_> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            out: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            let n = self.bytes.len().min(out.len()).min(self.limit);
            out[..n].copy_from_slice(&self.bytes[..n]);
            self.bytes = &self.bytes[n..];
            Poll::Ready(Ok(n))
        }
    }

    #[tokio::test]
    async fn test_streamed_stats_across_crlf_and_dos_eof_boundaries() {
        let mut bytes = b"hello\r\nworld\n\x1a".repeat(15000);
        bytes.extend_from_slice(b"\r\n\x1a");
        let expected = eol::Stats::from_bytes(&bytes);
        for limit in [1, 7, 8192, 65536] {
            let info = ContentInfo::read(ShortReads {
                bytes: &bytes,
                limit,
            })
            .await
            .unwrap();
            let actual = info.stats;
            assert_eq!(actual.crlf, expected.crlf);
            assert_eq!(actual.lone_cr, expected.lone_cr);
            assert_eq!(actual.lone_lf, expected.lone_lf);
            assert_eq!(actual.null, expected.null);
            assert_eq!(actual.printable, expected.printable);
            assert_eq!(actual.non_printable, expected.non_printable);
            assert_eq!(info.endings(), "binary");
        }
    }

    #[tokio::test]
    async fn test_binary_after_probe_is_reported_but_legacy_policy_is_preserved() {
        let mut bytes = b"a\r\n".repeat(4000);
        bytes.push(0);
        let info = ContentInfo::read(bytes.as_slice()).await.unwrap();
        assert_eq!(info.endings(), "binary");
        assert!(!info.legacy_binary);
    }
}
