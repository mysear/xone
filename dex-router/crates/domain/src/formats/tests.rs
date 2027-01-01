use super::*;
use crate::{err, pancake_lm, protocols, v2_swap, v3, Amount, Result};
use num_bigint::BigUint;

const CASES: usize = 120_000;
const ADDRESS: &str = "0x0123456789abcdef0123456789abcdef01234567";
const CODE: &str = v2_swap::FACTORY_CODE_SHA256;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

// Each shape gets its own fixed boundary sweep and seeded random population.
// Vary the background as well as the byte under test, including the prefix.
fn hex_inputs(prefix: &str, width: usize, mut check: impl FnMut(&str)) {
    let len = prefix.len() + width;
    for s in ["", "0", "0x", "0X", "é", "☃", "0x☃"] {
        check(s);
    }
    for n in [width - 2, width - 1, width, width + 1, width + 2] {
        for byte in ["0", "f", "A", "g"] {
            check(&format!("{prefix}{}", byte.repeat(n)));
        }
    }
    for c in ["é", "☃", "🦀"] {
        for i in 0..=len - c.len() {
            let mut s = format!("{prefix}{}", "a".repeat(width));
            s.replace_range(i..i + c.len(), c);
            check(&s);
        }
    }
    for i in 0..CASES {
        let mut s = format!("{prefix}{i:0width$x}").into_bytes();
        s[i % len] = ((i / len) % 128) as u8;
        check(std::str::from_utf8(&s).unwrap());
    }

    let mut rng = Rng(0xbaf3_d5aa_7eee_b034);
    let mut s = format!("{prefix}{}", "0".repeat(width)).into_bytes();
    for i in 0..CASES {
        s[..prefix.len()].copy_from_slice(prefix.as_bytes());
        for byte in &mut s[prefix.len()..] {
            *byte = b"0123456789abcdef"[rng.next() as usize % 16];
        }
        let j = rng.next() as usize % len;
        match i % 4 {
            0 => {}
            1 => s[j] = b'A' + (rng.next() % 6) as u8,
            2 => s[j] = b'g',
            _ => s[j] = (rng.next() % 128) as u8,
        }
        check(std::str::from_utf8(&s).unwrap());
    }
}

fn old_address(s: &str) -> Result<()> {
    if s.len() != 42
        || !s.starts_with("0x")
        || s != s.to_ascii_lowercase()
        || hex::decode(&s[2..]).is_err()
    {
        return Err(err("POOL_ADDRESS_NOT_CANONICAL"));
    }
    Ok(())
}

fn old_identity(factory: &str, code: &str) -> Result<()> {
    if factory.len() != 42
        || !factory.starts_with("0x")
        || factory != factory.to_ascii_lowercase()
        || hex::decode(&factory[2..]).is_err()
    {
        return Err(err("POOL_FACTORY_IDENTITY"));
    }
    if code.len() != 64 || code != code.to_ascii_lowercase() || hex::decode(code).is_err() {
        return Err(err("POOL_CODE_IDENTITY"));
    }
    Ok(())
}

#[test]
fn addresses_factory_and_prefix_match_old_checks() {
    hex_inputs("0x", 40, |s| {
        assert_eq!(protocols::validate_address(s), old_address(s), "{s:?}");
        assert_eq!(protocols::validate_identity(s, CODE), old_identity(s, CODE));
        assert_eq!(protocols::validate_identity(s, ""), old_identity(s, ""));
        assert_eq!(has_hex_prefix(s), s.to_ascii_lowercase().starts_with("0x"));
        assert_eq!(s == crate::singleton::ZERO_ADDRESS, s == format!("0x{}", "0".repeat(40)));
    });
}

#[test]
fn composite_ids_match_formatted_strings() {
    let check = |prefix: &str, pool: &str, suffix: &str, mutate: bool| {
        let mut physical = format!("{prefix}/{pool}{suffix}");
        let mut managed = format!("{prefix}{suffix}0001{pool}");
        let mut advanced = format!("{prefix}-advanced{suffix}");
        if mutate {
            // Replace one ASCII separator byte of each otherwise valid ID.
            let i = prefix.len();
            for id in [&mut physical, &mut managed, &mut advanced] {
                id.replace_range(i..i + 1, "#");
            }
        }
        assert_eq!(
            physical_id(&physical, prefix, pool),
            physical == format!("{prefix}/{pool}")
        );
        assert_eq!(
            managed_id_prefix(&managed, prefix),
            managed.starts_with(&format!("{prefix}0001"))
        );
        assert_eq!(
            advanced_protocol(&advanced, prefix),
            advanced == format!("{prefix}-advanced")
        );
    };
    let boundaries = ["", "/", "0001", "池", "0X", "-advanced", "\0"];
    let mut rng = Rng(0x3456_1234_ffff_aaac);
    for i in 0..CASES {
        let prefix = format!("{i}/{}", boundaries[i % boundaries.len()]);
        check(&prefix, boundaries[(i / 7) % 7], boundaries[(i / 49) % 7], false);
        let prefix = format!("0x{:040x}", rng.next());
        let pool = format!("0x{:064x}", rng.next());
        check(&prefix, &pool, "", rng.next() & 1 == 0);
    }
}

fn old_orca_code(s: &str) -> Result<()> {
    if s.bytes().any(|b| b.is_ascii_uppercase()) {
        return Err(err("ORCA_TOKEN2022_ENCODING"));
    }
    if hex::decode(s).map_err(|_| err("ORCA_TOKEN2022_ENCODING"))?.len() != 32 {
        return Err(err("ORCA_TOKEN2022_DEPLOYMENT"));
    }
    Ok(())
}

fn old_trident_digest(value: &str) -> Result<()> {
    if value.len() != 64 || value != value.to_ascii_lowercase() {
        return Err(err("TRIDENT_CODE_IDENTITY"));
    }
    hex::decode(value).map(|_| ()).map_err(|_| err("TRIDENT_CODE_IDENTITY"))
}

#[test]
fn digest_policies_match_old_checks() {
    let contract = |id: u8| crate::trident::ContractIdentity {
        address: format!("0x{id:040x}"),
        code_sha256: CODE.into(),
    };
    let mut executor = crate::trident::Executor {
        contract: contract(1),
        factory: contract(2),
        master_deployer: contract(3),
        bento_box: contract(4),
        exact_out: false,
    };
    hex_inputs("", 64, |s| {
        let old = s.len() == 64 && s == s.to_ascii_lowercase() && hex::decode(s).is_ok();
        assert_eq!(digest(s), old, "{s:?}");
        assert_eq!(protocols::validate_identity(ADDRESS, s), old_identity(ADDRESS, s));
        assert_eq!(mixed_case_digest(s), s.len() == 64 && hex::decode(s).is_ok());
        assert_eq!(crate::orca_token_2022::validate_code(s), old_orca_code(s));
        s.clone_into(&mut executor.contract.code_sha256);
        assert_eq!(executor.validate(), old_trident_digest(s));
    });
}

fn old_bank_hash(s: &str) -> Result<()> {
    let digest = s.strip_prefix("0x").ok_or_else(|| err("V2_SWAP_BANK_HASH"))?;
    if digest.len() != 64
        || digest != digest.to_ascii_lowercase()
        || digest.bytes().all(|b| b == b'0')
        || hex::decode(digest).is_err()
    {
        return Err(err("V2_SWAP_BANK_HASH"));
    }
    Ok(())
}

fn old_snapshot_hash(s: &str) -> Result<()> {
    if !s.starts_with("0x") || s.len() != 66 || s != s.to_ascii_lowercase() {
        return Err(err("SINGLETON_DIGEST"));
    }
    let hash = hex::decode(&s[2..]).map_err(|_| err("SINGLETON_DIGEST"))?;
    if hash.iter().all(|b| *b == 0) {
        return Err(err("SINGLETON_BLOCK_HASH_REQUIRED"));
    }
    Ok(())
}

#[test]
fn prefixed_hashes_and_v2_state_match_old_checks() {
    let mut state = v2_swap::V2SwapState {
        raw_balance0: Amount::zero(),
        raw_balance1: Amount::zero(),
        block_timestamp_last: 0,
        price0_cumulative_last: Amount::zero(),
        price1_cumulative_last: Amount::zero(),
        unlocked: true,
        factory_code_sha256: CODE.into(),
        bank_block_number: 1,
        bank_block_hash: String::new(),
        bank_unix_timestamp: 1,
    };
    hex_inputs("0x", 64, |s| {
        let old = s.len() == 66 && s.starts_with("0x")
            && s == s.to_ascii_lowercase() && hex::decode(&s[2..]).is_ok();
        assert_eq!(block_hash(s), old, "{s:?}");
        assert_eq!(nonzero_hash(s), old && !s[2..].bytes().all(|b| b == b'0'));
        assert_eq!(crate::singleton::validate_snapshot_hash(s), old_snapshot_hash(s));
        s.clone_into(&mut state.bank_block_hash);
        assert_eq!(state.validate(), old_bank_hash(s), "{s:?}");
    });
}

fn old_net(s: &str) -> Result<i128> {
    let n = s.parse::<i128>().map_err(|_| err("V3_LIQUIDITY_NET_WIDTH"))?;
    if n.to_string() != s {
        return Err(err("V3_LIQUIDITY_NET_WIDTH"));
    }
    Ok(n)
}

fn old_signed56(s: &str) -> Result<i64> {
    let n = s.parse::<i64>().map_err(|_| err("PANCAKE_LM_SIGNED56"))?;
    if n.to_string() != s || !(-(1i64 << 55)..(1i64 << 55)).contains(&n) {
        return Err(err("PANCAKE_LM_SIGNED56"));
    }
    Ok(n)
}

#[test]
fn signed_decimal_matches_parse_and_format() {
    let check = |s: &str| {
        assert_eq!(v3::parse_liquidity_net(s), old_net(s), "{s:?}");
        let old = old_signed56(s);
        assert_eq!(pancake_lm::signed56(s), old, "{s:?}");
        assert_eq!(crate::slipstream_context::signed56(s), old.map_err(|_| err("SLIPSTREAM_SIGNED56")));
    };
    for s in ["", "+", "-", "-0", "00", "0", "+0", "01", "１", "1 ", "-01"] {
        check(s);
    }
    let mut rng = Rng(0xbcbc_9ef9_2bf6_86da);
    for i in 0..CASES {
        let edge = [i128::MIN, i128::MAX, -(1 << 55), 1 << 55, 0][i % 5];
        let offset = (i / 5) as i128;
        check(&edge.wrapping_add(if i % 2 == 0 { offset } else { -offset }).to_string());
        let n = (rng.next() as i64) >> (rng.next() % 32);
        let mut s = n.to_string().into_bytes();
        match i % 4 {
            0 => s[0] = b'+',
            1 => s[0] = b'0',
            2 => s.insert(0, b"+0-"[rng.next() as usize % 3]),
            _ => {}
        }
        check(std::str::from_utf8(&s).unwrap());
    }
}

#[test]
fn amount_width_matches_old_serialization() {
    let check = |a: Amount| {
        let old = if a.0.bits() > 256 {
            Err(err("AMOUNT_OVERFLOW"))
        } else {
            let mut b = [0u8; 32];
            let v = a.0.to_bytes_be();
            b[32 - v.len()..].copy_from_slice(&v);
            Ok(b)
        };
        assert_eq!(a.validate_width(), old.map(|_| ()));
    };
    let mut rng = Rng(0xa11c_e001_33cd_f477);
    let limit = BigUint::from(1u8) << 256usize;
    check(Amount::zero());
    for i in 0..CASES {
        let delta = BigUint::from(i);
        check(Amount(if i % 2 == 0 { &limit + delta } else { &limit - delta }));
        let mut bytes = [0u8; 40];
        for chunk in bytes.chunks_mut(8) {
            chunk.copy_from_slice(&rng.next().to_le_bytes());
        }
        check(Amount(BigUint::from_bytes_le(&bytes[..31 + (rng.next() % 4) as usize])));
    }
}

#[test]
fn pubkey_encoding_matches_old_string_comparison() {
    let check = |key: [u8; 32], mutate: bool| {
        let canonical = bs58::encode(key).into_string();
        let mut bytes = canonical.as_bytes().to_vec();
        if mutate {
            bytes[0] = b'0';
        }
        let s = std::str::from_utf8(&bytes).unwrap();
        assert_eq!(matches_pubkey(&key, s), canonical == s);
    };
    let mut rng = Rng(0x555b_57bf_7130_bed1);
    for i in 0..CASES {
        let mut key = [0u8; 32];
        key[24..].copy_from_slice(&(i as u64).to_be_bytes());
        check(key, i % 2 == 0);
        for chunk in key.chunks_mut(8) {
            chunk.copy_from_slice(&rng.next().to_le_bytes());
        }
        check(key, i % 2 == 1);
    }
}
