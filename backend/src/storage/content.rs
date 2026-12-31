use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

/// Immutable bytes, not a provider identity or a process-local slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContentId([u8; 32]);

impl ContentId {
    pub fn hash(bytes: &[u8]) -> Self {
        Self(*blake3::hash(bytes).as_bytes())
    }

    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(self) -> String {
        to_hex(&self.0)
    }

    pub fn parse_hex(value: &str) -> anyhow::Result<Self> {
        parse_hex_bytes(value, false)
            .map(Self)
            .map_err(|msg| anyhow::anyhow!(msg))
    }
}

impl fmt::Display for ContentId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        format_hex(&self.0, formatter)
    }
}

impl Serialize for ContentId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(&self.0)
    }
}

impl<'de> Deserialize<'de> for ContentId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct DigestVisitor;
        impl de::Visitor<'_> for DigestVisitor {
            type Value = ContentId;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a 32-byte content identity")
            }

            fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<ContentId, E> {
                bytes
                    .try_into()
                    .map(ContentId)
                    .map_err(|_| E::invalid_length(bytes.len(), &self))
            }
        }
        deserializer.deserialize_bytes(DigestVisitor)
    }
}

pub fn format_hex(bytes: &[u8; 32], formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(blake3::Hash::from(*bytes).to_hex().as_str())
}

pub fn to_hex(bytes: &[u8; 32]) -> String {
    blake3::Hash::from(*bytes).to_hex().to_string()
}

pub fn parse_hex_bytes(value: &str, allow_uppercase: bool) -> Result<[u8; 32], &'static str> {
    if value.len() != 64 {
        return Err("digest must contain 64 hexadecimal digits");
    }
    let mut bytes = [0u8; 32];
    for (output, pair) in bytes.iter_mut().zip(value.as_bytes().as_chunks::<2>().0) {
        let digit = |byte: u8| -> Result<u8, &'static str> {
            match byte {
                b'0'..=b'9' => Ok(byte - b'0'),
                b'a'..=b'f' => Ok(byte - b'a' + 10),
                b'A'..=b'F' if allow_uppercase => Ok(byte - b'A' + 10),
                _ => Err("digest must use valid hexadecimal"),
            }
        };
        *output = (digit(pair[0])? << 4) | digit(pair[1])?;
    }
    Ok(bytes)
}

pub fn serialize_digest<S: Serializer>(bytes: &[u8; 32], serializer: S) -> Result<S::Ok, S::Error> {
    if serializer.is_human_readable() {
        serializer.serialize_str(blake3::Hash::from(*bytes).to_hex().as_str())
    } else {
        serializer.serialize_bytes(bytes)
    }
}

pub fn deserialize_digest<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<[u8; 32], D::Error> {
    struct DigestVisitor;
    impl de::Visitor<'_> for DigestVisitor {
        type Value = [u8; 32];

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a 32-byte identifier or 64-character hexadecimal string")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
            parse_hex_bytes(value, true).map_err(E::custom)
        }

        fn visit_bytes<E: de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
            value
                .try_into()
                .map_err(|_| E::invalid_length(value.len(), &self))
        }
    }
    deserializer.deserialize_any(DigestVisitor)
}
