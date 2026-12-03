use std::io;

use base64::{engine::general_purpose::STANDARD, read::DecoderReader};
use schemars::JsonSchema;
use serde::{Deserialize, Deserializer, Serialize, de};

pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;
pub const MAX_TIMEOUT_MS: u64 = 120_000;
pub const MAX_FILE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_BATCH_ENTRIES: usize = 256;
pub const MAX_BATCH_BYTES: usize = 3 * 1024 * 1024;

pub(crate) const fn default_timeout_ms() -> u64 {
    DEFAULT_TIMEOUT_MS
}

pub(crate) fn deserialize_timeout<'de, D: Deserializer<'de>>(de: D) -> Result<u64, D::Error> {
    let value = u64::deserialize(de)?;
    if !(1..=MAX_TIMEOUT_MS).contains(&value) {
        return Err(de::Error::custom("timeout_ms must be between 1 and 120000"));
    }
    Ok(value)
}

/// Return the size charged by Native files:write_batch, including each path.
pub fn batch_size<'a>(
    entries: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<usize, BatchSizeError> {
    let mut total = 0;
    for (index, (path, encoded)) in entries.into_iter().enumerate() {
        if index >= MAX_BATCH_ENTRIES {
            return Err(BatchSizeError::TooManyEntries);
        }
        let remaining = MAX_BATCH_BYTES - total;
        if path.len() > remaining {
            return Err(BatchSizeError::TooLarge);
        }
        let remaining = remaining - path.len();
        let size = base64_size(encoded, remaining)?;
        total += path.len() + size;
    }
    Ok(total)
}

/// Validate standard padded base64 and count bytes without allocating a decoded copy.
pub fn base64_size(encoded: &str, limit: usize) -> Result<usize, BatchSizeError> {
    // Reject oversized input before scanning or allocating for it.
    if encoded.len() > limit.div_ceil(3).saturating_mul(4) {
        return Err(BatchSizeError::TooLarge);
    }
    let mut decoder = DecoderReader::new(encoded.as_bytes(), &STANDARD);
    let size =
        io::copy(&mut decoder, &mut io::sink()).map_err(|_| BatchSizeError::InvalidBase64)?;
    if size > limit as u64 {
        return Err(BatchSizeError::TooLarge);
    }
    Ok(size as usize)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BatchSizeError {
    #[error("file batch may contain at most 256 entries")]
    TooManyEntries,
    #[error("decoded input exceeds the byte limit")]
    TooLarge,
    #[error("file data must be standard padded base64")]
    InvalidBase64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BusyPolicy {
    #[default]
    Wait,
    Reject,
}
