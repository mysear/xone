//! Predicates used by pool validation. Wire conversion still decodes the values.
pub(crate) use crate::native_valuation::block_hash;
use crate::native_valuation::canonical_hex;

pub(crate) fn has_hex_prefix(s: &str) -> bool {
    s.starts_with("0x") || s.starts_with("0X")
}

pub(crate) fn physical_id(value: &str, manager: &str, pool: &str) -> bool {
    value.strip_prefix(manager).and_then(|s| s.strip_prefix('/')) == Some(pool)
}

pub(crate) fn managed_id_prefix(value: &str, pool: &str) -> bool {
    value.strip_prefix(pool).is_some_and(|s| s.starts_with("0001"))
}

pub(crate) fn advanced_protocol(value: &str, protocol: &str) -> bool {
    value.strip_suffix("-advanced") == Some(protocol)
}

pub(crate) fn address(s: &str) -> bool {
    s.strip_prefix("0x").is_some_and(|body| canonical_hex(body, 20))
}

pub(crate) fn digest(s: &str) -> bool {
    canonical_hex(s, 32)
}

pub(crate) fn mixed_case_digest(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn nonzero_hash(s: &str) -> bool {
    block_hash(s) && !s[2..].bytes().all(|b| b == b'0')
}

// After signed integer parsing, only a leading plus, padded zeros and
// negative zero can differ from the decimal rendering of the result.
pub(crate) fn canonical_parsed_integer(s: &str) -> bool {
    !s.starts_with('+') && !s.starts_with("-0") && (s.len() == 1 || !s.starts_with('0'))
}

pub(crate) fn matches_pubkey(key: &[u8; 32], s: &str) -> bool {
    // A 256-bit value has at most 44 base58 digits, including leading ones.
    let mut encoded = [0u8; 44];
    bs58::encode(key)
        .onto(&mut encoded[..])
        .is_ok_and(|n| &encoded[..n] == s.as_bytes())
}

#[cfg(test)]
mod tests;
