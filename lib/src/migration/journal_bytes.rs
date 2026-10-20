// Copyright 2026 The Jujutsu Authors
// SPDX-License-Identifier: Apache-2.0

use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize as _;
use serde::Serializer;
use serde::de::Error as _;

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredBytes {
    Hex(String),
    Legacy(Vec<u8>),
}

#[expect(clippy::ref_option, reason = "Serde passes a reference to the field")]
pub(super) fn serialize<S: Serializer>(
    bytes: &Option<Vec<u8>>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    // A TOML integer array creates a separate node for every byte of an index
    // or reflog. A single string avoids that per-byte allocation overhead.
    bytes
        .as_deref()
        .map(crate::hex_util::encode_hex)
        .serialize(serializer)
}

pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<u8>>, D::Error> {
    Option::<StoredBytes>::deserialize(deserializer)?
        .map(|bytes| match bytes {
            StoredBytes::Hex(value) => crate::hex_util::decode_hex(value)
                .ok_or_else(|| D::Error::custom("Invalid migration journal hex data")),
            StoredBytes::Legacy(value) => Ok(value),
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize, Eq, PartialEq, serde::Serialize)]
    struct Payload {
        #[serde(default, with = "super")]
        bytes: Option<Vec<u8>>,
    }

    #[test]
    fn compact_binary_payloads_roundtrip() {
        for bytes in [
            None,
            Some(vec![]),
            Some((0..=255).cycle().take(65536).collect()),
        ] {
            let length = bytes.as_ref().map_or(0, Vec::len);
            let payload = Payload { bytes };
            let encoded = toml_edit::ser::to_string(&payload).unwrap();
            assert!(encoded.len() <= length * 2 + 32);
            assert_eq!(
                toml_edit::de::from_str::<Payload>(&encoded).unwrap(),
                payload
            );
        }
    }

    #[test]
    fn legacy_integer_arrays_remain_readable() {
        let payload: Payload = toml_edit::de::from_str("bytes = [0, 128, 255]").unwrap();
        assert_eq!(payload.bytes, Some(vec![0, 128, 255]));
        let empty: Payload = toml_edit::de::from_str("bytes = []").unwrap();
        assert_eq!(empty.bytes, Some(vec![]));
    }

    #[test]
    fn malformed_payloads_are_rejected() {
        for value in ["\"f\"", "\"gg\"", "[256]", "[-1]"] {
            assert!(toml_edit::de::from_str::<Payload>(&format!("bytes = {value}")).is_err());
        }
    }
}
