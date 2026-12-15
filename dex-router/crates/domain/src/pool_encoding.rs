use crate::{err, escape_json, Pool, Record, Result};
use sha2::{Digest, Sha256};
use std::{ops::Range, sync::OnceLock};

/// Short-lived canonical JSON for a single publication. The borrowed slice
/// binds every range to the exact pool and position that produced its bytes.
pub struct PoolEncoding<'a> {
    pools: &'a [Pool],
    json: Vec<u8>,
    ranges: Vec<Range<usize>>,
    digest: OnceLock<String>,
}

impl Record {
    /// Check the same payload and facts as validate_payload, retaining the
    /// canonical pool bytes for subsequent protocol projections.
    pub fn validated_pool_encoding(&self) -> Result<PoolEncoding<'_>> {
        let encoded = PoolEncoding::new(&self.pools)?;
        self.check_payload(encoded.digest())?;
        Ok(encoded)
    }
}

impl<'a> PoolEncoding<'a> {
    pub fn new(pools: &'a [Pool]) -> Result<Self> {
        let mut json = vec![b'['];
        let mut ranges = Vec::with_capacity(pools.len());
        for pool in pools {
            if !ranges.is_empty() {
                json.push(b',');
            }
            let start = json.len();
            // Normalize object keys exactly as hash() does, but materialize
            // only one pool's Value at a time.
            let value = serde_json::to_value(pool).map_err(|_| err("HASH_ENCODING"))?;
            serde_json::to_writer(&mut json, &value).map_err(|_| err("HASH_ENCODING"))?;
            let bytes = &json[start..];
            // U+2028 and U+2029 both begin with 0xe2 in UTF-8.
            if bytes.iter().any(|b| matches!(b, b'<' | b'>' | b'&' | 0xe2)) {
                let escaped =
                    escape_json(std::str::from_utf8(bytes).map_err(|_| err("HASH_ENCODING"))?);
                json.truncate(start);
                json.extend_from_slice(escaped.as_bytes());
            }
            ranges.push(start..json.len());
        }
        json.push(b']');
        Ok(Self {
            pools,
            json,
            ranges,
            digest: OnceLock::new(),
        })
    }

    pub fn pools(&self) -> &'a [Pool] {
        self.pools
    }

    /// Digest of the complete array in original journal order.
    pub fn digest(&self) -> &str {
        self.digest
            .get_or_init(|| hex::encode(Sha256::digest(&self.json)))
    }

    /// Digest the JSON array in the requested order, including its framing.
    pub fn selection_hash(&self, indices: &[usize]) -> Result<String> {
        if indices.iter().copied().eq(0..self.pools.len()) {
            return Ok(self.digest().to_owned());
        }
        let mut digest = Sha256::new();
        digest.update(b"[");
        for (position, index) in indices.iter().enumerate() {
            let range = self.ranges.get(*index).ok_or_else(|| err("MISSING_POOL"))?;
            if position != 0 {
                digest.update(b",");
            }
            digest.update(&self.json[range.clone()]);
        }
        digest.update(b"]");
        Ok(hex::encode(digest.finalize()))
    }
}
