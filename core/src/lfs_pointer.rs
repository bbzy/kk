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

//! Parsing and encoding Git LFS content pointers.

use std::collections::BTreeMap;
use std::collections::HashSet;

/// Exclusive upper bound on the size of an LFS pointer.
pub const POINTER_LIMIT: u64 = 1024;
const VERSION: &str = "https://git-lfs.github.com/spec/v1";

/// The content address and size described by a Git LFS pointer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pointer {
    /// SHA-256 of the payload, without Git's object header.
    pub oid: gix_hash::ObjectId,
    /// Size of the payload in bytes.
    pub size: u64,
    extensions: bool,
    extra_keys: BTreeMap<String, String>,
}

impl Pointer {
    /// Creates a canonical pointer without extension keys.
    pub fn new(oid: gix_hash::ObjectId, size: u64) -> Self {
        Self {
            oid,
            size,
            extensions: false,
            extra_keys: BTreeMap::new(),
        }
    }

    /// Recognizes a small LFS pointer without interpreting its extensions.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.len() as u64 >= POINTER_LIMIT {
            return None;
        }

        let text = std::str::from_utf8(bytes).ok()?;
        // Canonical pointers need neither duplicate-key tracking nor an extras map.
        // Keep the general parser for legacy versions, extensions and other layouts.
        if let Some(rest) =
            text.strip_prefix("version https://git-lfs.github.com/spec/v1\noid sha256:")
            && let Some((hex, size)) = rest.split_once("\nsize ")
            && let Some(size) = size.strip_suffix('\n')
            && hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
            && !size.is_empty()
            && size.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(Self::new(
                gix_hash::ObjectId::from_hex(hex.as_bytes()).ok()?,
                size.parse().ok()?,
            ));
        }
        let mut lines = text.lines();
        let version = lines.next()?.strip_prefix("version ")?;
        if !matches!(
            version,
            VERSION | "https://hawser.github.com/spec/v1" | "http://git-media.io/v/2"
        ) {
            return None;
        }

        let mut keys = HashSet::new();
        let mut oid = None;
        let mut size = None;
        let mut extensions = false;
        let mut extra_keys = BTreeMap::new();
        for line in lines {
            let (key, value) = line.split_once(' ')?;
            if key.is_empty()
                || !key.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'-')
                })
                || !keys.insert(key)
                || value.is_empty()
                || value.contains(['\r', '\n'])
            {
                return None;
            }

            match key {
                "version" => return None,
                "oid" => {
                    let hex = value.strip_prefix("sha256:")?;
                    if hex.len() != 64
                        || !hex
                            .bytes()
                            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                    {
                        return None;
                    }

                    oid = Some(gix_hash::ObjectId::from_hex(hex.as_bytes()).ok()?);
                }
                "size" => {
                    if !value.bytes().all(|b| b.is_ascii_digit()) {
                        return None;
                    }

                    size = Some(value.parse().ok()?);
                }
                _ => {
                    extensions |= key.starts_with("ext-");
                    extra_keys.insert(key.to_owned(), value.to_owned());
                }
            }
        }

        Some(Self {
            oid: oid?,
            size: size?,
            extensions,
            extra_keys,
        })
    }

    /// Emits the canonical v1 pointer for newly captured contents.
    pub fn encode(&self) -> Vec<u8> {
        let mut entries = self.extra_keys.clone();
        entries.insert("oid".to_owned(), format!("sha256:{}", self.oid));
        entries.insert("size".to_owned(), self.size.to_string());
        let mut encoded = format!("version {VERSION}\n");
        for (key, value) in entries {
            encoded.push_str(&key);
            encoded.push(' ');
            encoded.push_str(&value);
            encoded.push('\n');
        }

        encoded.into_bytes()
    }

    /// Whether native checkout can materialize the payload without filters.
    pub fn can_materialize(&self) -> bool {
        !self.extensions
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_and_general_layouts_have_the_same_pointer() {
        let oid = "0123456789abcdef".repeat(4);
        let canonical = format!("version {VERSION}\noid sha256:{oid}\nsize 3\n");
        let expected = Pointer::new(gix_hash::ObjectId::from_hex(oid.as_bytes()).unwrap(), 3);
        for bytes in [
            canonical.clone(),
            canonical.trim_end().to_owned(),
            canonical.replace('\n', "\r\n"),
            canonical.replace("size 3", "size 0003"),
            canonical.replace(VERSION, "https://hawser.github.com/spec/v1"),
            format!("version {VERSION}\nsize 3\noid sha256:{oid}\n"),
        ] {
            assert_eq!(Pointer::parse(bytes.as_bytes()), Some(expected.clone()));
        }
        for bytes in [
            format!("{canonical}size 4\n"),
            canonical.replace("size 3", "size 18446744073709551616"),
            canonical.replace("size 3", "size -3"),
            canonical.replace("size 3", "size "),
            canonical.replace(&oid, &oid.to_uppercase()),
            format!("{canonical}\n"),
        ] {
            assert!(Pointer::parse(bytes.as_bytes()).is_none(), "{bytes:?}");
        }
        let extended =
            Pointer::parse(format!("{canonical}ext-0-test required\n").as_bytes()).unwrap();
        assert!(!extended.can_materialize());
        assert!(
            String::from_utf8(extended.encode())
                .unwrap()
                .contains("ext-0-test required")
        );
    }
}
