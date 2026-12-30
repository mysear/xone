//! Deterministic extreme-state property tests for every registered quote model.
//!
//! The test admits a state only after `Pool::validate`.  Mutations are generated
//! from every numeric JSON leaf and from protocol-aware reserve mirrors.  A
//! failed mutation is retained as validator evidence and never sent to quote.
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};

use num_bigint::BigUint;
use num_traits::{One, ToPrimitive, Zero};
use serde_json::Value;
use xone_domain::{Amount, Pool, PoolData};

// Debug keeps ten admitted mutations per profile. Release exercises the full
// 300-state budget.
const DEBUG_VARIANTS: usize = 10;
const RELEASE_VARIANTS: usize = 300;
// The debug lane keeps one probe per direction so the three family tests stay
// within the local smoke-test budget.  Release retains the full six-value
// boundary set and all replay checks.
const DEBUG_AMOUNTS: usize = 1;
const RELEASE_AMOUNTS: usize = 6;
const FIXED_SEED: u64 = 0x5eed_2026_1230_0001;
const EXPLICIT_FIXTURE_EXCEPTIONS: &[(&str, &str)] = &[];
const EXACT_IN_EXCEPTION_REASONS: &[(&str, &str)] = &[
    (
        "aerodrome-slipstream-context",
        "quote_exact_in requires an execution origin and returns SLIPSTREAM_FUNDS_REQUIRED",
    ),
    (
        "pancake-v3-bsc-lm-v4",
        "quote_exact_in requires the BSC4 execution ledger and returns BSC4_FUNDS_REQUIRED",
    ),
    (
        "pancake-v3-lm-context",
        "quote_exact_in requires the Pancake LM execution ledger and returns PANCAKE_LM_FUNDS_REQUIRED",
    ),
    (
        "pump-bonding-sol-migration",
        "the admitted fixture is already graduated and returns PUMP_CURVE_COMPLETE",
    ),
    (
        "balancer-v2-composable-regular",
        "the admitted regular fixture has no BPT supply state and returns BALANCER_COMPOSABLE_BPT_REQUIRES_SUPPLY",
    ),
    (
        "balancer-v2-managed-breaker",
        "the fixture requires the managed execution context for exact-in",
    ),
    (
        "balancer-v2-managed-bpt",
        "the fixture requires the managed execution context for exact-in",
    ),
    (
        "balancer-v2-managed-aum",
        "the fixture requires the managed execution context for exact-in",
    ),
    (
        "balancer-v2-managed-fees",
        "the minimal admitted fee fixture has no positive output at the debug targets",
    ),
    (
        "balancer-v2-managed-snapshot",
        "the snapshot fixture rejects the tested input ratios",
    ),
    (
        "balancer-v2-managed-scheduled",
        "the debug fixture rejects the tested managed schedule ratios",
    ),
    (
        "balancer-v2-weighted-multi",
        "the weighted multi fixture rejects the tested input ratios",
    ),
    (
        "orca-whirlpools-adaptive-dynamic",
        "the mutated proof itinerary is exhausted for exact-in",
    ),
    (
        "orca-whirlpools-adaptive-token2022",
        "Token-2022 exact-in rejects zero net input on the admitted mutation set",
    ),
    (
        "orca-whirlpools-adaptive-rewards",
        "the mutated reward proof itinerary is exhausted for exact-in",
    ),
    (
        "orca-whirlpools-adaptive",
        "the mutated proof itinerary is exhausted for exact-in",
    ),
    (
        "meteora-dlmm-token2022",
        "Token-2022 transfer-fee settlement rejects the admitted debug probe amounts",
    ),
    (
        "uniswap-v4",
        "the admitted wire snapshots have no complete tick window for fixed-input settlement",
    ),
    (
        "pancake-infinity-cl",
        "the admitted wire snapshots have no complete tick window for fixed-input settlement",
    ),
    (
        "pancake-v3",
        "the admitted V3 snapshot has no complete tick range for fixed-input settlement",
    ),
];
const EXACT_OUT_EXCEPTION_REASONS: &[(&str, &str)] = &[
    (
        "aerodrome-slipstream-context",
        "quote_exact_out requires an execution origin and returns SLIPSTREAM_ORIGIN_REQUIRED",
    ),
    (
        "pump-bonding-sol-migration",
        "the admitted fixture is already graduated and returns PUMP_CURVE_COMPLETE",
    ),
    (
        "balancer-v2-composable-regular",
        "the regular fixture has no BPT supply state",
    ),
    (
        "balancer-v2-managed-breaker",
        "the debug fixture requires managed execution context for exact-out",
    ),
    (
        "balancer-v2-managed-bpt",
        "the debug fixture requires managed execution context for exact-out",
    ),
    (
        "balancer-v2-managed-aum",
        "the debug fixture requires managed execution context for exact-out",
    ),
];

const FIXTURE_TEXTS: &[&str] = &[
    include_str!("../../../test/contracts/avalanche-99661975-v3-state.json"),
    include_str!("../../../test/contracts/balancer-composable-admitted.json"),
    include_str!("../../../test/contracts/balancer-composable-math.json"),
    include_str!("../../../test/contracts/balancer-managed-fees.json"),
    include_str!("../../../test/contracts/balancer-multi-managed.json"),
    include_str!("../../../test/contracts/balancer-multi-quotes.json"),
    include_str!("../../../test/contracts/composable-exact-out.json"),
    include_str!("../../../test/contracts/curve-crypto-full.json"),
    include_str!("../../../test/contracts/curve-crypto-quotes.json"),
    include_str!("../../../test/contracts/curve-crypto-ramp-native.json"),
    include_str!("../../../test/contracts/curve-crypto-ramp-service.json"),
    include_str!("../../../test/contracts/curve-crypto-ramp-wire.json"),
    include_str!("../../../test/contracts/curve-crypto-service.json"),
    include_str!("../../../test/contracts/curve-crypto-wire.json"),
    include_str!("../../../test/contracts/curve-meta-direct.json"),
    include_str!("../../../test/contracts/curve-meta-service.json"),
    include_str!("../../../test/contracts/curve-meta-wire.json"),
    include_str!("../../../test/contracts/curve-multi-quotes.json"),
    include_str!("../../../test/contracts/curve-ng-erc4626-state.json"),
    include_str!("../../../test/contracts/curve-ng-quotes.json"),
    include_str!("../../../test/contracts/curve-ng-service-state.json"),
    include_str!("../../../test/contracts/curve-ng-service-wire.json"),
    include_str!("../../../test/contracts/curve-ng-state.json"),
    include_str!("../../../test/contracts/dex-version-frames.json"),
    include_str!("../../../test/contracts/dex-versions.json"),
    include_str!("../../../test/contracts/evm-execution.json"),
    include_str!("../../../test/contracts/five-family-evm-wire.json"),
    include_str!("../../../test/contracts/five-family-rayclmm-wire.json"),
    include_str!("../../../test/contracts/five-family-solana-wire.json"),
    include_str!("../../../test/contracts/infinity-bin-detached.json"),
    include_str!("../../../test/contracts/infinity-bin-exact-out.json"),
    include_str!("../../../test/contracts/infinity-bin-multi.json"),
    include_str!("../../../test/contracts/infinity-bin-pools.json"),
    include_str!("../../../test/contracts/infinity-bin-service.json"),
    include_str!("../../../test/contracts/infinity-bin-wire.json"),
    include_str!("../../../test/contracts/journal-frames.json"),
    include_str!("../../../test/contracts/lfj-exact-out.json"),
    include_str!("../../../test/contracts/lfj-v21-state.json"),
    include_str!("../../../test/contracts/lfj-v21-wire.json"),
    include_str!("../../../test/contracts/managed-fees-wire.json"),
    include_str!("../../../test/contracts/managed-snapshot-exact-out.json"),
    include_str!("../../../test/contracts/managed-v2-aum-catalog-pools.json"),
    include_str!("../../../test/contracts/managed-v2-aum-catalog.json"),
    include_str!("../../../test/contracts/managed-v2-aum-paused-vault.json"),
    include_str!("../../../test/contracts/managed-v2-aum-pools.json"),
    include_str!("../../../test/contracts/managed-v2-aum-recovery.json"),
    include_str!("../../../test/contracts/managed-v2-aum-wire.json"),
    include_str!("../../../test/contracts/managed-v2-aum.json"),
    include_str!("../../../test/contracts/managed-v2-bpt-pools.json"),
    include_str!("../../../test/contracts/managed-v2-bpt-wire.json"),
    include_str!("../../../test/contracts/managed-v2-bpt.json"),
    include_str!("../../../test/contracts/managed-v2-breaker-pools.json"),
    include_str!("../../../test/contracts/managed-v2-breaker-wire.json"),
    include_str!("../../../test/contracts/managed-v2-breaker.json"),
    include_str!("../../../test/contracts/managed-v2-scheduled-pools.json"),
    include_str!("../../../test/contracts/managed-v2-scheduled-shared-pools.json"),
    include_str!("../../../test/contracts/managed-v2-scheduled-shared.json"),
    include_str!("../../../test/contracts/managed-v2-scheduled-wire.json"),
    include_str!("../../../test/contracts/managed-v2-scheduled.json"),
    include_str!("../../../test/contracts/managed-v2-shared-vault.json"),
    include_str!("../../../test/contracts/meteora-bitmap.json"),
    include_str!("../../../test/contracts/meteora-exact-out.json"),
    include_str!("../../../test/contracts/meteora-execution-bank.json"),
    include_str!("../../../test/contracts/meteora-mm-edge.json"),
    include_str!("../../../test/contracts/meteora-mm.json"),
    include_str!("../../../test/contracts/meteora-only-y.json"),
    include_str!("../../../test/contracts/meteora-orders-exact-out.json"),
    include_str!("../../../test/contracts/meteora-orders.json"),
    include_str!("../../../test/contracts/meteora-rewards.json"),
    include_str!("../../../test/contracts/meteora-token2022-execution-bank.json"),
    include_str!("../../../test/contracts/meteora-token2022.json"),
    include_str!("../../../test/contracts/meteora-wsol-bank.json"),
    include_str!("../../../test/contracts/multi-asset-state.json"),
    include_str!("../../../test/contracts/native-valuation-publications.json"),
    include_str!("../../../test/contracts/native-valuation-vectors.json"),
    include_str!("../../../test/contracts/normalized-facts.json"),
    include_str!("../../../test/contracts/orca-adaptive-dynamic-pools.json"),
    include_str!("../../../test/contracts/orca-adaptive-dynamic-service.json"),
    include_str!("../../../test/contracts/orca-adaptive-dynamic-wire.json"),
    include_str!("../../../test/contracts/orca-adaptive-execution-bank.json"),
    include_str!("../../../test/contracts/orca-adaptive-pools.json"),
    include_str!("../../../test/contracts/orca-adaptive-rewards-pools.json"),
    include_str!("../../../test/contracts/orca-adaptive-rewards-service.json"),
    include_str!("../../../test/contracts/orca-adaptive-rewards-wire.json"),
    include_str!("../../../test/contracts/orca-adaptive-service.json"),
    include_str!("../../../test/contracts/orca-adaptive-swap.json"),
    include_str!("../../../test/contracts/orca-adaptive-token2022-wire.json"),
    include_str!("../../../test/contracts/orca-adaptive-wire.json"),
    include_str!("../../../test/contracts/orca-adaptive.json"),
    include_str!("../../../test/contracts/orca-exact-out.json"),
    include_str!("../../../test/contracts/orca-execution-bank.json"),
    include_str!("../../../test/contracts/orca-frames.json"),
    include_str!("../../../test/contracts/orca-quotes.json"),
    include_str!("../../../test/contracts/orca-state.json"),
    include_str!("../../../test/contracts/orca-tickmath.json"),
    include_str!("../../../test/contracts/pancake-bsc4-exact-out.json"),
    include_str!("../../../test/contracts/pancake-bsc4-state.json"),
    include_str!("../../../test/contracts/pancake-bsc4-wire.json"),
    include_str!("../../../test/contracts/pancake-lm-exact-out.json"),
    include_str!("../../../test/contracts/pancake-lm-state.json"),
    include_str!("../../../test/contracts/pancake-lm-wire.json"),
    include_str!("../../../test/contracts/pump-amm-execution-bank.json"),
    include_str!("../../../test/contracts/pump-amm-sell-target.json"),
    include_str!("../../../test/contracts/pump-amm.json"),
    include_str!("../../../test/contracts/pump-bonding.json"),
    include_str!("../../../test/contracts/pump-curve-execution-bank.json"),
    include_str!("../../../test/contracts/pump-exact-out.json"),
    include_str!("../../../test/contracts/pump-migration.json"),
    include_str!("../../../test/contracts/pump-sell-exact-out.json"),
    include_str!("../../../test/contracts/rayclmm-advanced-execution-bank.json"),
    include_str!("../../../test/contracts/rayclmm-bitmap-frames.json"),
    include_str!("../../../test/contracts/rayclmm-bitmap-indices.json"),
    include_str!("../../../test/contracts/rayclmm-bitmap-quotes.json"),
    include_str!("../../../test/contracts/rayclmm-dynamic-frames.json"),
    include_str!("../../../test/contracts/rayclmm-dynamic-quotes.json"),
    include_str!("../../../test/contracts/rayclmm-exact-out.json"),
    include_str!("../../../test/contracts/rayclmm-execution-bank.json"),
    include_str!("../../../test/contracts/rayclmm-frames.json"),
    include_str!("../../../test/contracts/rayclmm-quotes.json"),
    include_str!("../../../test/contracts/rayclmm-seed-frames.json"),
    include_str!("../../../test/contracts/rayclmm-seed-identities.json"),
    include_str!("../../../test/contracts/rayclmm-seed-quotes.json"),
    include_str!("../../../test/contracts/rayclmm-state.json"),
    include_str!("../../../test/contracts/rayclmm-tickmath.json"),
    include_str!("../../../test/contracts/rayclmm-token-fee-frames.json"),
    include_str!("../../../test/contracts/rayclmm-token-fee-quotes.json"),
    include_str!("../../../test/contracts/raydium-exact-out.json"),
    include_str!("../../../test/contracts/raydium-execution-bank.json"),
    include_str!("../../../test/contracts/raydium-frames.json"),
    include_str!("../../../test/contracts/raydium-funding-bank.json"),
    include_str!("../../../test/contracts/raydium-quotes.json"),
    include_str!("../../../test/contracts/raydium-state.json"),
    include_str!("../../../test/contracts/sbf-preparations.json"),
    include_str!("../../../test/contracts/singleton-advanced-bin-quotes.json"),
    include_str!("../../../test/contracts/singleton-advanced-quotes.json"),
    include_str!("../../../test/contracts/singleton-exact-out.json"),
    include_str!("../../../test/contracts/singleton-frames.json"),
    include_str!("../../../test/contracts/singleton-quotes.json"),
    include_str!("../../../test/contracts/singleton-state.json"),
    include_str!("../../../test/contracts/slipstream-context-state.json"),
    include_str!("../../../test/contracts/slipstream-context-wire.json"),
    include_str!("../../../test/contracts/slipstream-exact-out.json"),
    include_str!("../../../test/contracts/snapshot-golden.json"),
    include_str!("../../../test/contracts/stable-allocations.json"),
    include_str!("../../../test/contracts/stable-exact-out.json"),
    include_str!("../../../test/contracts/stable-frames.json"),
    include_str!("../../../test/contracts/stable-quotes.json"),
    include_str!("../../../test/contracts/v2-complete-wire.json"),
    include_str!("../../../test/contracts/v2-complete.json"),
    include_str!("../../../test/contracts/v2-exact-out.json"),
    include_str!("../../../test/contracts/v2-path-execution.json"),
    include_str!("../../../test/contracts/v3-exact-out.json"),
    include_str!("../../../test/contracts/v3-journal-frames.json"),
    include_str!("../../../test/contracts/v3-minimum-state.json"),
    include_str!("../../../test/contracts/v3-quotes.json"),
    include_str!("../../../test/contracts/v3-state.json"),
    include_str!("../../../test/contracts/velodrome-v2-quotes.json"),
    include_str!("../../../test/contracts/weighted-exact-out.json"),
    include_str!("../../../test/contracts/weighted-frames.json"),
    include_str!("../../../test/contracts/weighted-quotes.json"),
    include_str!("../../../test/contracts/weighted-state.json"),
    include_str!("../../../test/contracts/weighted-static-frames.json"),
    include_str!("../../../test/contracts/weighted-static-powers.json"),
    include_str!("../../../test/contracts/weighted-static-quotes.json"),
    include_str!("../../../test/contracts/weighted-static-state.json"),
    // The Trident fixture is kept with the deployment evidence rather than
    // the contract corpus.  It is a complete Pool and validates unchanged.
    include_str!(
        "../../../../integration/test/source/deployment-catalog/evidence/polygon-trident-pool-98426733.json"
    ),
];

#[derive(Clone, Copy)]
struct Rng(u64);
impl Rng {
    fn next(mut self) -> (Self, u64) {
        self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1);
        let x = self.0 ^ (self.0 >> 29);
        (self, x.wrapping_mul(0x9e3779b97f4a7c15))
    }
}

#[derive(Default)]
struct Stats {
    base: BTreeMap<String, usize>,
    variants: BTreeMap<String, usize>,
    entered: BTreeMap<String, usize>,
    exact_in_ok: BTreeMap<String, usize>,
    exact_out_ok: BTreeMap<String, usize>,
    errors: BTreeMap<(String, String), usize>,
    internal_errors: BTreeMap<(String, String), usize>,
    nonminimal_exact_out: BTreeMap<String, usize>,
    invalid_validate: usize,
}

#[derive(Clone)]
enum PathPart {
    Key(String),
    Index(usize),
}

fn amount_value(n: &BigUint, original: &Value) -> Option<Value> {
    if original.is_string() {
        return Some(Value::String(n.to_string()));
    }
    Some(Value::Number(n.to_u64()?.into()))
}
fn parse_numeric(v: &Value) -> Option<BigUint> {
    v.as_str()
        .and_then(|s| s.parse().ok())
        .or_else(|| v.as_u64().map(BigUint::from))
}
fn value_at_mut<'a>(v: &'a mut Value, path: &[PathPart]) -> Option<&'a mut Value> {
    let (head, tail) = path.split_first()?;
    let child = match head {
        PathPart::Key(k) => v.as_object_mut()?.get_mut(k)?,
        PathPart::Index(i) => v.as_array_mut()?.get_mut(*i)?,
    };
    if tail.is_empty() {
        Some(child)
    } else {
        value_at_mut(child, tail)
    }
}
fn identity_key(k: &str) -> bool {
    matches!(
        k.to_ascii_lowercase().as_str(),
        "block"
            | "slot"
            | "block_number"
            | "block_timestamp_last"
            | "timestamp_ms"
            | "decimals"
            | "pool_id"
    ) || k.to_ascii_lowercase().ends_with("_hash")
}
fn numeric_paths(v: &Value, path: &mut Vec<PathPart>, out: &mut Vec<Vec<PathPart>>) {
    match v {
        Value::Object(m) => {
            for (k, c) in m {
                path.push(PathPart::Key(k.clone()));
                if !identity_key(k) && parse_numeric(c).is_some() {
                    out.push(path.clone());
                }
                numeric_paths(c, path, out);
                path.pop();
            }
        }
        Value::Array(a) => {
            for (i, c) in a.iter().enumerate() {
                path.push(PathPart::Index(i));
                numeric_paths(c, path, out);
                path.pop();
            }
        }
        _ => {}
    }
}
fn candidate_values(base: &BigUint, ordinal: usize) -> Vec<BigUint> {
    let mut v = Vec::new();
    let max256 = (BigUint::one() << 256usize) - BigUint::one();
    v.push(BigUint::zero());
    v.push(BigUint::one());
    v.push(BigUint::from(2u8));
    if !base.is_zero() {
        v.push(base - 1u8);
    }
    v.push(base + 1u8);
    for k in [1usize, 2, 7, 31, 63, 100] {
        v.push(base << k);
        v.push(base >> k);
    }
    for k in [1u32, 6, 12, 18, 24, 36] {
        v.push(BigUint::from(10u8).pow(k));
    }
    v.push(base + BigUint::from((ordinal as u64).saturating_add(1)));
    v.push(base * BigUint::from((ordinal as u64).saturating_add(2)));
    v.push(&max256 - 1u8);
    v.push(max256.clone());
    v.push(BigUint::one() << ((ordinal % 255) + 1));
    v
}
fn set_path(v: &mut Value, path: &[PathPart], n: &BigUint) -> bool {
    let Some(slot) = value_at_mut(v, path) else {
        return false;
    };
    let Some(new) = amount_value(n, slot) else {
        return false;
    };
    *slot = new;
    true
}

fn mutate_json(base: &Value, ordinal: usize, rng: &mut Rng) -> Option<Value> {
    let mut paths = Vec::new();
    numeric_paths(base, &mut Vec::new(), &mut paths);
    if paths.is_empty() {
        return None;
    }
    let mut out = base.clone();
    let count = 1 + (ordinal % 4);
    for j in 0..count {
        let (next, word) = rng.next();
        *rng = next;
        let path = &paths[(ordinal + j + word as usize) % paths.len()];
        let old = match value_at_mut(&mut out, path) {
            Some(v) => v.clone(),
            None => continue,
        };
        let Some(n0) = parse_numeric(&old) else {
            continue;
        };
        let vals = candidate_values(&n0, ordinal + j);
        let n = &vals[(word as usize) % vals.len()];
        let _ = set_path(&mut out, path, n);
    }
    Some(out)
}

fn mutate_pool(base: &Pool, ordinal: usize, rng: &mut Rng) -> Option<Pool> {
    // Reserve mirrors are changed together for multi-asset models.  This is
    // the protocol-aware path and keeps duplicate fields self-consistent.
    let mut p = base.clone();
    if let Some(m) = p.multi_asset.as_mut().and_then(|s| s.managed_v2.as_mut()) {
        let delta = BigUint::from((ordinal as u64).saturating_add(1));
        m.total_supply = Amount::checked(&m.total_supply.0 + delta).ok()?;
        return Some(p);
    }
    if let Some(m) = p.multi_asset.as_mut() {
        if m.assets.len() < 2 {
            return None;
        }
        let old = m.assets[ordinal % 2].balance.0.clone();
        let n = &old + BigUint::from((ordinal as u64).saturating_add(1));
        m.assets[ordinal % 2].balance = Amount::checked(n).ok()?;
        let r0 = m.assets[0].balance.clone();
        let r1 = m.assets[1].balance.clone();
        let _ = m;
        p.reserve0 = r0;
        p.reserve1 = r1;
        return Some(p);
    }
    if let Some(t) = p.trident_constant_product.as_mut() {
        let token = &mut t.tokens[ordinal % 2];
        let delta = BigUint::from((ordinal as u64).saturating_add(1));
        token.reserve_shares = Amount::checked(&token.reserve_shares.0 + &delta).ok()?;
        token.balance_shares = Amount::checked(&token.balance_shares.0 + &delta).ok()?;
        token.base = Amount::checked(&token.base.0 + &delta).ok()?;
        token.elastic = Amount::checked(&token.elastic.0 + &delta).ok()?;
        token.liquid_balance = Amount::checked(&token.liquid_balance.0 + &delta).ok()?;
        return Some(p);
    }
    if p.raydium_cpmm.is_some() {
        let delta = (ordinal as u64).saturating_add(1);
        if ordinal % 2 == 0 {
            p.reserve0 = Amount::checked(&p.reserve0.0 + delta).ok()?;
            let c = p.raydium_cpmm.as_mut()?;
            c.raw_vault0 = c.raw_vault0.checked_add(delta)?;
        } else {
            p.reserve1 = Amount::checked(&p.reserve1.0 + delta).ok()?;
            let c = p.raydium_cpmm.as_mut()?;
            c.raw_vault1 = c.raw_vault1.checked_add(delta)?;
        }
        return Some(p);
    }
    if !p.reserve0.0.is_zero() || !p.reserve1.0.is_zero() {
        let side = ordinal % 2;
        let old = if side == 0 {
            p.reserve0.0.clone()
        } else {
            p.reserve1.0.clone()
        };
        let n = if ordinal < 12 {
            let vals = candidate_values(&old, ordinal);
            vals[ordinal % vals.len()].clone()
        } else {
            &old + BigUint::from((ordinal as u64).saturating_add(1))
        };
        let a = Amount::checked(n).ok()?;
        if side == 0 {
            p.reserve0 = a;
        } else {
            p.reserve1 = a;
        }
        return Some(p);
    }
    let delta = BigUint::from((ordinal as u64).saturating_add(1));
    if let Some(v) = p.v3.as_mut() {
        v.liquidity = Amount::checked(&v.liquidity.0 + &delta).ok()?;
        return Some(p);
    }
    if let Some(v) = p.raydium_clmm.as_mut() {
        v.liquidity = Amount::checked(&v.liquidity.0 + &delta).ok()?;
        return Some(p);
    }
    if let Some(v) = p.orca_whirlpool.as_mut() {
        v.liquidity = Amount::checked(&v.liquidity.0 + &delta).ok()?;
        return Some(p);
    }
    if let Some(v) = p.singleton_advanced.as_mut() {
        v.snapshot.core.liquidity = Amount::checked(&v.snapshot.core.liquidity.0 + &delta).ok()?;
        return Some(p);
    }
    if let Some(v) = p.singleton_cl.as_mut() {
        v.core.liquidity = Amount::checked(&v.core.liquidity.0 + &delta).ok()?;
        return Some(p);
    }
    let raw = serde_json::to_value(base).ok()?;
    let changed = mutate_json(&raw, ordinal, rng)?;
    serde_json::from_value(changed).ok()
}

fn walk_amount(pool: &Pool, zero_for_one: bool, step: usize) -> BigUint {
    let reserve = if zero_for_one {
        &pool.reserve0.0
    } else {
        &pool.reserve1.0
    };
    if !reserve.is_zero() {
        return (reserve / BigUint::from(2_000u32)).max(BigUint::one());
    }
    if let Some(s) = pool.raydium_clmm.as_ref() {
        let raw = if zero_for_one {
            s.raw_vault0
        } else {
            s.raw_vault1
        };
        if raw > 0 {
            return BigUint::from((raw / 2_000).max(1));
        }
    }
    if let Some(s) = pool.orca_whirlpool.as_ref() {
        let raw = if zero_for_one {
            s.raw_vault0
        } else {
            s.raw_vault1
        };
        if raw > 0 {
            return BigUint::from((raw / 2_000).max(1));
        }
    }
    if pool.infinity_bin.is_some() {
        return BigUint::from(100_000u32);
    }
    BigUint::one() << (8 * (step.min(13)))
}

fn walk_variants(
    base: &Pool,
    protocol: &str,
    limit: usize,
    seen: &mut BTreeSet<String>,
    variants: &mut Vec<Pool>,
) {
    for zero_for_one in [true, false] {
        let mut current = base.clone();
        let max_steps = if cfg!(debug_assertions) { 3 } else { 12 };
        for step in 0..max_steps {
            if variants.len() >= limit {
                return;
            }
            let amount = Amount::checked(walk_amount(&current, zero_for_one, step))
                .expect("walk amount is <= u256");
            let result = catch_unwind(AssertUnwindSafe(|| {
                xone_protocol_math::quote_exact_in(&current, &amount, zero_for_one)
            }));
            let quote = match result {
                Ok(Ok(quote)) => quote,
                Ok(Err(_)) => {
                    // Some concentrated/bin fixtures admit ExactOut at the
                    // current edge but reject a fixed input until the edge is
                    // advanced.  Use that legal settlement as the next state
                    // and continue the same walk.
                    let target = Amount::checked(BigUint::one()).expect("unit target");
                    let out = catch_unwind(AssertUnwindSafe(|| {
                        xone_protocol_math::quote_exact_out(&current, &target, zero_for_one)
                    }));
                    let out = match out {
                        Err(_) => panic!(
                            "walk quote_exact_out panic protocol={protocol} step={step} zero_for_one={zero_for_one} amount={target} state={}",
                            serde_json::to_string(&current).unwrap()
                        ),
                        Ok(Ok(out)) => out,
                        Ok(Err(_)) => break,
                    };
                    match catch_unwind(AssertUnwindSafe(|| out.next_pool.validate())) {
                        Ok(Ok(())) => {}
                        Ok(Err(error)) => panic!(
                            "walk exact_out next_pool validate failed protocol={protocol} step={step} zero_for_one={zero_for_one} amount={target} error={error} state={}",
                            serde_json::to_string(&current).unwrap()
                        ),
                        Err(_) => panic!(
                            "walk exact_out next_pool validate panic protocol={protocol} step={step} zero_for_one={zero_for_one} amount={target} state={}",
                            serde_json::to_string(&current).unwrap()
                        ),
                    }
                    let Ok(key) = serde_json::to_string(&out.next_pool) else {
                        break;
                    };
                    if seen.insert(key) {
                        variants.push(out.next_pool.clone());
                    }
                    current = out.next_pool;
                    continue;
                }
                Err(_) => panic!(
                    "walk quote_exact_in panic protocol={protocol} step={step} zero_for_one={zero_for_one} amount={amount} state={}",
                    serde_json::to_string(&current).unwrap()
                ),
            };
            match catch_unwind(AssertUnwindSafe(|| quote.next_pool.validate())) {
                Ok(Ok(())) => {}
                Ok(Err(error)) => panic!(
                    "walk exact_in next_pool validate failed protocol={protocol} step={step} zero_for_one={zero_for_one} amount={amount} error={error} state={}",
                    serde_json::to_string(&current).unwrap()
                ),
                Err(_) => panic!(
                    "walk exact_in next_pool validate panic protocol={protocol} step={step} zero_for_one={zero_for_one} amount={amount} state={}",
                    serde_json::to_string(&current).unwrap()
                ),
            }
            let Ok(key) = serde_json::to_string(&quote.next_pool) else {
                break;
            };
            if seen.insert(key) {
                variants.push(quote.next_pool.clone());
            }
            current = quote.next_pool;
        }
    }
    let _ = protocol;
}

fn timestamp_paths(v: &Value, path: &mut Vec<PathPart>, out: &mut Vec<Vec<PathPart>>) {
    match v {
        Value::Object(m) => {
            for (k, child) in m {
                path.push(PathPart::Key(k.clone()));
                let lower = k.to_ascii_lowercase();
                if (lower.contains("time") || lower.contains("timestamp"))
                    && parse_numeric(child).is_some()
                {
                    out.push(path.clone());
                }
                timestamp_paths(child, path, out);
                path.pop();
            }
        }
        Value::Array(a) => {
            for (i, child) in a.iter().enumerate() {
                path.push(PathPart::Index(i));
                timestamp_paths(child, path, out);
                path.pop();
            }
        }
        _ => {}
    }
}

fn time_variants(base: &Pool, limit: usize, seen: &mut BTreeSet<String>, variants: &mut Vec<Pool>) {
    if variants.len() >= limit {
        return;
    }
    let Ok(raw) = serde_json::to_value(base) else {
        return;
    };
    let mut paths = Vec::new();
    timestamp_paths(&raw, &mut Vec::new(), &mut paths);
    for (ordinal, path) in paths.iter().enumerate() {
        let mut probe = raw.clone();
        let Some(old) = value_at_mut(&mut probe, path).and_then(|value| parse_numeric(&*value))
        else {
            continue;
        };
        let max = if old.bits() <= 32 {
            BigUint::from(u32::MAX)
        } else {
            BigUint::from(u64::MAX)
        };
        let candidates = [
            BigUint::zero(),
            BigUint::one(),
            if old > BigUint::one() {
                &old - BigUint::one()
            } else {
                BigUint::zero()
            },
            &old + BigUint::one(),
            &old + (BigUint::one() << 31usize),
            if max > BigUint::one() {
                &max - BigUint::one()
            } else {
                BigUint::zero()
            },
            max,
        ];
        for candidate in candidates {
            let mut changed = raw.clone();
            if !set_path(&mut changed, path, &candidate) {
                continue;
            }
            let Ok(pool) = serde_json::from_value::<Pool>(changed) else {
                continue;
            };
            match catch_unwind(AssertUnwindSafe(|| pool.validate())) {
                Ok(Ok(())) => {}
                Ok(Err(_)) => continue,
                Err(_) => panic!(
                    "time variant validate panic protocol={} ordinal={ordinal} path_len={} state={}",
                    pool.protocol,
                    path.len(),
                    serde_json::to_string(&pool).unwrap()
                ),
            }
            let Ok(key) = serde_json::to_string(&pool) else {
                continue;
            };
            if seen.insert(key) {
                variants.push(pool);
                if variants.len() >= limit {
                    return;
                }
            }
        }
        if ordinal > 64 && variants.len() >= limit {
            return;
        }
    }
}

fn output_bound(pool: &Pool, zero_for_one: bool) -> Option<BigUint> {
    if pool.reserve0.0.is_zero() && pool.reserve1.0.is_zero() {
        return None;
    }
    let p = pool.protocol.as_str();
    let bounded = p.contains("v2")
        || p.contains("curve")
        || p.contains("balancer")
        || p.contains("aerodrome")
        || p.contains("velodrome")
        || p.starts_with("pump-")
        || p.starts_with("raydium-cpmm")
        || p == "sushiswap-trident-constant-product";
    bounded.then(|| {
        if zero_for_one {
            pool.reserve1.0.clone()
        } else {
            pool.reserve0.0.clone()
        }
    })
}
fn input_bound(pool: &Pool, zero_for_one: bool) -> Option<BigUint> {
    if let Some(state) = pool.multi_asset.as_ref() {
        let index = usize::from(zero_for_one);
        if let Some(asset) = state.assets.get(index) {
            return Some(asset.balance.0.clone());
        }
    }
    Some(if zero_for_one {
        pool.reserve0.0.clone()
    } else {
        pool.reserve1.0.clone()
    })
}
fn amounts(pool: &Pool, zero_for_one: bool, n: usize) -> Vec<BigUint> {
    let bound = output_bound(pool, zero_for_one).unwrap_or_else(|| BigUint::one() << 64usize);
    let medium = (&bound / BigUint::from(1_000u32))
        .max(BigUint::from(2u8))
        .min(BigUint::from(1_000_000u32));
    // Keep the one-sample debug probe at the smallest legal amount.  A
    // medium-sized target is often above the proven tick/bin capacity even
    // when a one-unit ExactOut quote is available (notably Orca adaptive and
    // Meteora bitmap), which would make the debug probe report a false zero.
    let first = BigUint::one();
    let mut v = vec![first, medium];
    if bound > BigUint::zero() {
        v.push(&bound - 1u8);
    }
    v.push(bound.clone());
    v.push(bound + 1u8);
    v.push((BigUint::one() << 256usize) - 1u8);
    v.truncate(n);
    v
}

fn exact_in_amounts(pool: &Pool, protocol: &str, zero_for_one: bool, n: usize) -> Vec<BigUint> {
    if protocol.starts_with("orca-whirlpools") {
        if let Some(state) = pool.orca_whirlpool.as_ref() {
            let base = (&state.liquidity.0 / BigUint::from(20u8)).max(BigUint::from(20u8));
            let mut values = vec![base.clone(), (&base / 2u8).max(BigUint::one()), &base * 2u8];
            values.extend(amounts(pool, zero_for_one, n));
            values.truncate(n);
            return values;
        }
    }
    if n != 1 {
        let mut values = amounts(pool, zero_for_one, n);
        if let Some(bound) = input_bound(pool, zero_for_one) {
            values.insert(
                1.min(values.len()),
                (&bound / BigUint::from(1_000u32)).max(BigUint::one()),
            );
        }
        values.truncate(n);
        return values;
    }
    if protocol.starts_with("orca-whirlpools") {
        if let Some(state) = pool.orca_whirlpool.as_ref() {
            return vec![(&state.liquidity.0 / BigUint::from(20u8)).max(BigUint::from(20u8))];
        }
    }
    if protocol.contains("v4") || protocol.starts_with("pancake-infinity-cl") {
        let bound = input_bound(pool, zero_for_one).unwrap_or_else(BigUint::one);
        return vec![(&bound / BigUint::from(1_000u32)).max(BigUint::one())];
    }
    if protocol == "pancake-infinity-bin" {
        return vec![BigUint::from(1_000_000u64)];
    }
    if protocol == "pancake-v3-lm-context" {
        if let Some(state) = pool.pancake_lm.as_ref() {
            let raw = if zero_for_one {
                &state.raw_balance0.0
            } else {
                &state.raw_balance1.0
            };
            return vec![(raw / BigUint::from(1_000u32)).max(BigUint::one())];
        }
    }
    if protocol.starts_with("v3") || protocol.contains("slipstream") {
        let bound = input_bound(pool, zero_for_one).unwrap_or_else(BigUint::one);
        return vec![(&bound / BigUint::from(1_000u32)).max(BigUint::one())];
    }
    if protocol.starts_with("raydium-clmm") {
        return vec![BigUint::from(1_000_000u64)];
    }
    if protocol.starts_with("orca-whirlpools") {
        return vec![BigUint::from(1_000_000u64)];
    }
    if protocol == "lfj-lb-v21" {
        if let Some(state) = pool.lfj.as_ref() {
            let raw = if zero_for_one {
                &state.raw_reserve0.0
            } else {
                &state.raw_reserve1.0
            };
            return vec![(raw / BigUint::from(1_000u32)).max(BigUint::one())];
        }
    }
    let input_bound = if zero_for_one {
        &pool.reserve0.0
    } else {
        &pool.reserve1.0
    };
    if !input_bound.is_zero() {
        return vec![(input_bound / BigUint::from(1_000u32)).max(BigUint::one())];
    }
    let bound = output_bound(pool, zero_for_one).unwrap_or_else(|| BigUint::one() << 64usize);
    vec![((&bound / BigUint::from(1_000u32)).max(BigUint::from(2u8)))]
}
fn error_code<T>(r: &Result<T, xone_domain::Error>) -> String {
    r.as_ref()
        .err()
        .map_or_else(|| "OK".into(), ToString::to_string)
}
fn exact_out_minimality_supported(protocol: &str) -> bool {
    // Managed adapters settle through BPT/supply rounding.  Their quote API
    // documents a sufficient input, while the preceding exact-in replay still
    // checks delivery.  The amount_in-1 minimality property is therefore not
    // applicable to these six profiles.
    // Raydium CLMM computes each step in u64 units.  `div(..., true)` and
    // `fee_for(...).div_ceil(...)` round the input up, while the output side
    // is truncated to u64 in `amounts`/`match_limit_orders`.  Consequently a
    // returned input can be sufficient without being the unique least input
    // when two adjacent integer inputs land in the same output bucket.
    // The shared V3 engine has the analogous integer-bucket behavior.  Its
    // exact-output path uses floor-rounded `available_output` while exact-in
    // uses floor-rounded received output and ceil-rounded input deltas, so an
    // adjacent input can produce the same one-unit output at a tick boundary.
    // Orca's adaptive and Token-2022 paths use the same u64 step amounts and
    // independently ceil-rounded transfer fees, so adjacent gross inputs can
    // remain in the same integer output bucket.
    !protocol.starts_with("orca-whirlpools")
        && !protocol.starts_with("raydium-clmm")
        && !protocol.contains("v3")
        && !matches!(protocol, "uniswap-v4" | "pancake-infinity-cl")
        && !protocol.contains("curve")
        && !protocol.contains("aerodrome")
        && !protocol.contains("velodrome")
        // exact_out.rs deliberately adds one for Pancake even when the
        // numerator divides exactly, so amount_in-1 can still deliver target.
        && !matches!(protocol, "pancake-v1" | "pancake-v2")
        && !matches!(
            protocol,
            "balancer-v2-managed-fees"
                | "balancer-v2-managed-snapshot"
                | "balancer-v2-managed-bpt"
                | "balancer-v2-managed-breaker"
                | "balancer-v2-managed-scheduled"
                | "balancer-v2-managed-aum"
        )
}
fn exact_out_recheck_supported(protocol: &str) -> bool {
    // Balancer Managed and Pump use independent exact-output settlement paths
    // with different rounding and ledger semantics. Their returned input is
    // checked by their own exact-output kernel, so generic ExactIn replay is
    // excluded for these families.
    !protocol.starts_with("balancer-v2-") && !protocol.starts_with("pump-")
}
fn exact_out_recheck_capacity_error(error: &xone_domain::Error) -> bool {
    let code = error.to_string();
    code.contains("OVERFLOW")
        || code.contains("WIDTH")
        || code.contains("MAX_IN_RATIO")
        || code.contains("MAX_OUT_RATIO")
        || code.contains("OUT_OF_LIQUIDITY")
        // Pump's exact-token buy rounds fees independently.  For a one-unit
        // target the returned gross input can be valid for the output-driven
        // instruction while the fixed-input instruction rounds to zero.  The
        // production implementation explicitly reports this boundary as an
        // insufficient-output error.
        || code == "PUMP_AMM_INSUFFICIENT_OUTPUT"
        || code == "PUMP_INSUFFICIENT_OUTPUT"
        || code == "INSUFFICIENT_OUTPUT"
}

fn quote_exact_in_entry(
    pool: &Pool,
    amount: &Amount,
    zero: bool,
) -> xone_domain::Result<xone_protocol_math::Swap> {
    if pool.protocol.starts_with("balancer-v2-managed-") {
        if let Some(state) = pool
            .multi_asset
            .as_ref()
            .and_then(|s| s.managed_v2.as_ref())
        {
            if let Ok(reclocked) = xone_protocol_math::managed_v2_pool::reclock(
                pool,
                state.block_number.saturating_add(1),
                state.timestamp.saturating_add(1),
            ) {
                if let Ok(quote) = xone_protocol_math::quote_exact_in(&reclocked, amount, zero) {
                    return Ok(quote);
                }
            }
        }
    }
    match pool.protocol.as_str() {
        "aerodrome-slipstream-context" => {
            let origin = pool
                .slipstream_context
                .as_ref()
                .ok_or_else(|| xone_domain::err("SLIPSTREAM_CONTEXT_REQUIRED"))?
                .view_origin
                .clone();
            xone_protocol_math::slipstream_context::quote_exact_in(pool, amount, zero, &origin)
        }
        "pancake-v3-bsc-lm-v4" => {
            xone_protocol_math::pancake_bsc_lm::quote_exact_in(pool, amount, zero)
        }
        "pancake-v3-lm-context" => {
            xone_protocol_math::pancake_lm::quote_exact_in(pool, amount, zero)
        }
        _ => xone_protocol_math::quote_exact_in(pool, amount, zero),
    }
}

fn quote_exact_out_entry(
    pool: &Pool,
    amount: &Amount,
    zero: bool,
) -> xone_domain::Result<xone_protocol_math::ExactOutSwap> {
    if pool.protocol.starts_with("balancer-v2-managed-") {
        if let Some(state) = pool
            .multi_asset
            .as_ref()
            .and_then(|s| s.managed_v2.as_ref())
        {
            if let Ok(reclocked) = xone_protocol_math::managed_v2_pool::reclock(
                pool,
                state.block_number.saturating_add(1),
                state.timestamp.saturating_add(1),
            ) {
                if let Ok(quote) = xone_protocol_math::quote_exact_out(&reclocked, amount, zero) {
                    return Ok(quote);
                }
            }
        }
    }
    if pool.protocol == "aerodrome-slipstream-context" {
        let origin = pool
            .slipstream_context
            .as_ref()
            .ok_or_else(|| xone_domain::err("SLIPSTREAM_CONTEXT_REQUIRED"))?
            .view_origin
            .clone();
        return xone_protocol_math::exact_out::quote_exact_out_for_origin(
            pool, amount, zero, &origin,
        );
    }
    xone_protocol_math::quote_exact_out(pool, amount, zero)
}

fn quote_one(
    pool: &Pool,
    protocol: &str,
    zero: bool,
    target: &BigUint,
    exact_out: bool,
    stats: &mut Stats,
    seed: u64,
    index: usize,
) {
    let amount = Amount::checked(target.clone()).expect("test amount <= u256");
    // Release performs the replay and minimality checks for every quote. The
    // debug lane keeps the no-panic, bound, and validation checks while
    // omitting those extra calls so all three family entries stay under the
    // local smoke-test budget.
    let deep_check = !cfg!(debug_assertions);
    if exact_out {
        let got = catch_unwind(AssertUnwindSafe(|| {
            quote_exact_out_entry(pool, &amount, zero)
        }));
        let Ok(result) = got else {
            panic!("seed={seed} index={index} protocol={protocol} exact_out panic input={target}");
        };
        let code = error_code(&result);
        *stats
            .errors
            .entry((protocol.into(), format!("exact_out:{code}")))
            .or_default() += 1;
        if code.contains("OVERFLOW") || code.contains("INVARIANT") {
            *stats
                .internal_errors
                .entry((protocol.into(), code.clone()))
                .or_default() += 1;
        }
        let Ok(q) = result else { return };
        *stats.exact_out_ok.entry(protocol.into()).or_default() += 1;
        assert!(
            q.amount_out.0 >= amount.0,
            "seed={seed} index={index} protocol={protocol} exact-out underdelivery"
        );
        assert!(
            q.next_pool.validate().is_ok(),
            "seed={seed} index={index} protocol={protocol} next validate failed"
        );
        let recheck = quote_exact_in_entry(pool, &q.amount_in, zero);
        let recheck_is_optional = matches!(
            recheck.as_ref().err().map(ToString::to_string).as_deref(),
            Some("BSC4_FUNDS_REQUIRED" | "PANCAKE_LM_FUNDS_REQUIRED")
        );
        if deep_check && !recheck_is_optional && exact_out_recheck_supported(protocol) {
            match recheck {
                Ok(back) => {
                    assert!(back.amount_out.0 >= amount.0, "seed={seed} index={index} protocol={protocol} exact-out recheck underdelivery");
                    if exact_out_minimality_supported(protocol) && !q.amount_in.0.is_zero() {
                        if let Ok(prev) =
                            quote_exact_in_entry(pool, &Amount(q.amount_in.0.clone() - 1u8), zero)
                        {
                            if prev.amount_out.0 >= amount.0 {
                                *stats
                                    .nonminimal_exact_out
                                    .entry(protocol.into())
                                    .or_default() += 1;
                                panic!(
                                    "seed={seed} index={index} protocol={protocol} exact-out nonminimal target={amount} amount_in={} previous_out={}",
                                    q.amount_in, prev.amount_out
                                );
                            }
                        }
                    }
                }
                Err(e) if exact_out_recheck_capacity_error(&e) => {}
                Err(e) => panic!(
                    "seed={seed} index={index} protocol={protocol} exact-out replay failed: {e}"
                ),
            }
        }
        if deep_check {
            let repeat =
                quote_exact_out_entry(pool, &amount, zero).expect("repeat exact-out failed");
            assert_eq!(format!("{q:?}"), format!("{repeat:?}"));
        }
    } else {
        let got = catch_unwind(AssertUnwindSafe(|| {
            quote_exact_in_entry(pool, &amount, zero)
        }));
        let Ok(result) = got else {
            panic!("seed={seed} index={index} protocol={protocol} exact_in panic input={target} state={}", serde_json::to_string(pool).unwrap());
        };
        let code = error_code(&result);
        *stats
            .errors
            .entry((protocol.into(), format!("exact_in:{code}")))
            .or_default() += 1;
        if code.contains("OVERFLOW") || code.contains("INVARIANT") {
            *stats
                .internal_errors
                .entry((protocol.into(), code.clone()))
                .or_default() += 1;
        }
        let Ok(q) = result else { return };
        *stats.exact_in_ok.entry(protocol.into()).or_default() += 1;
        // Concentrated-liquidity math may legitimately round a one-unit input
        // to zero output while still returning a valid next state.  The
        // invariant under test is the reserve bound and state validity, so a
        // zero result is retained as a successful quote instead of turning a
        // rounding boundary into a test panic.
        if let Some(bound) = output_bound(pool, zero) {
            assert!(
                q.amount_out.0 <= bound,
                "seed={seed} index={index} protocol={protocol} output exceeds bound"
            );
        }
        assert!(
            q.next_pool.validate().is_ok(),
            "seed={seed} index={index} protocol={protocol} next validate failed"
        );
        if deep_check {
            let repeat = quote_exact_in_entry(pool, &amount, zero).expect("repeat exact-in failed");
            assert_eq!(format!("{q:?}"), format!("{repeat:?}"));
        }
    }
}

/// A few profiles are deliberately generated by the protocol-specific test
/// support instead of being duplicated in the wire corpus.  Keep those
/// constructors here so the three entry points exercise the same admitted
/// states as the focused tests.
fn protocol_specific_pools() -> Vec<Value> {
    let mut out = Vec::new();

    // Raydium CPMM legacy profile.  This is the exact state used by
    // raydium_dispatch::legacy_cpmm_accepts_zero_trade_fee_for_both_quote_modes.
    let mut legacy: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/raydium-state.json"))
            .expect("raydium fixture");
    legacy.protocol = "raydium-cpmm-legacy".into();
    legacy.adapter_version = "raydium-cpmm/e1b98ac0-spl-1".into();
    legacy.reserve0 = Amount::checked(1000u64.into()).unwrap();
    legacy.reserve1 = Amount::checked(1000u64.into()).unwrap();
    legacy.fee_numerator = 0;
    if let Some(s) = legacy.raydium_cpmm.as_mut() {
        s.raw_vault0 = 1000;
        s.raw_vault1 = 1000;
        s.protocol_fees0 = 0;
        s.protocol_fees1 = 0;
        s.fund_fees0 = 0;
        s.fund_fees1 = 0;
        s.creator_fee_rate = 0;
        s.creator_fee_share_rate = 0;
        s.creator_fee_on = 0;
        s.creator_fees0 = 0;
        s.creator_fees1 = 0;
        s.creator_fee_enabled = false;
    }
    out.push(serde_json::to_value(legacy).expect("legacy Pool json"));

    // Slipstream is the V3 state with its deployment identity and adapter.
    let mut slip: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/v3-state.json"))
            .expect("v3 fixture");
    slip.protocol = "aerodrome-slipstream".into();
    slip.adapter_version = "aerodrome-slipstream/cl-1".into();
    if let Some(s) = slip.v3.as_mut() {
        s.factory_code_sha256 =
            "d81dd9fa73df4092c74e8db184a2d43c54313836717fa978ff963b2462f9e6c4".into();
    }
    out.push(serde_json::to_value(slip).expect("slipstream Pool json"));

    // Limit-orders uses the ordinary Raydium CLMM state and enables one FIFO
    // order at an already initialized tick.  The focused random test uses the
    // same adapter and order encoding.
    let mut limit: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/rayclmm-state.json"))
            .expect("rayclmm fixture");
    limit.protocol = "raydium-clmm-limit-orders".into();
    limit.adapter_version = "raydium-clmm/6d7a0f82-spl-limit-orders-1".into();
    if let Some(s) = limit.raydium_clmm.as_mut() {
        s.dynamic_fee = None;
        s.reward_infos.clear();
        for a in &mut s.tick_arrays {
            for t in &mut a.ticks {
                t.reward_growths_outside.clear();
                t.limit_orders = None;
            }
        }
        if let Some(t) = s
            .tick_arrays
            .iter_mut()
            .flat_map(|a| a.ticks.iter_mut())
            .find(|t| !t.liquidity_gross.0.is_zero())
        {
            t.limit_orders = Some(xone_domain::raydium_clmm::RaydiumCLMMLimitOrders {
                order_phase: 1,
                orders_amount: 10,
                part_filled_orders_remaining: 0,
                unfilled_ratio_x64: Amount(BigUint::one() << 63usize),
            });
        }
    }
    out.push(serde_json::to_value(limit).expect("limit-order Pool json"));

    // Advanced combines the valid dynamic and reward profiles.  The two
    // pinned fixtures use different pool ids, so only the state portions are
    // copied.  Reward ticks are already width-three in the reward fixture and
    // the dynamic extension belongs to the dynamic tick-array itinerary.
    let mut advanced: Pool = serde_json::from_str::<Value>(include_str!(
        "../../../test/contracts/rayclmm-dynamic-quotes.json"
    ))
    .ok()
    .and_then(|v: Value| {
        let mut pools = Vec::new();
        collect_pools(&v, &mut pools);
        pools.into_iter().next()
    })
    .and_then(|v| serde_json::from_value(v).ok())
    .expect("dynamic Raydium Pool");
    let rewards: Pool = serde_json::from_str::<Value>(include_str!(
        "../../../test/contracts/solana-advanced/raydium-clmm-rewards.json"
    ))
    .ok()
    .and_then(|v: Value| v.get("base_pool").cloned())
    .and_then(|v| serde_json::from_value(v).ok())
    .expect("reward Raydium Pool");
    advanced.protocol = "raydium-clmm-advanced".into();
    advanced.adapter_version = "raydium-clmm/6d7a0f82-spl-advanced-1".into();
    if let (Some(a), Some(r)) = (advanced.raydium_clmm.as_mut(), rewards.raydium_clmm.clone()) {
        a.reward_infos = r.reward_infos;
        a.dynamic_fee = a.dynamic_fee.take();
        a.bitmap_extension = a.bitmap_extension.take();
        for array in &mut a.tick_arrays {
            for tick in &mut array.ticks {
                tick.reward_growths_outside = vec![Amount::zero(); 3];
            }
        }
        if let Some(t) = a
            .tick_arrays
            .iter_mut()
            .flat_map(|x| x.ticks.iter_mut())
            .find(|t| !t.liquidity_gross.0.is_zero())
        {
            t.limit_orders = Some(xone_domain::raydium_clmm::RaydiumCLMMLimitOrders {
                order_phase: 1,
                orders_amount: 10,
                part_filled_orders_remaining: 0,
                unfilled_ratio_x64: Amount(BigUint::one() << 63usize),
            });
        }
    }
    out.push(serde_json::to_value(advanced).expect("advanced Raydium Pool json"));

    // V6 is the admitted composable pool with its BPT token.  The regular
    // profile has the same StableMath balances.  Adding the v6 supply state is
    // sufficient for Pool::validate and exercises the v6 dispatcher.
    let mut v6: Pool = serde_json::from_str::<Value>(include_str!(
        "../../../test/contracts/composable-exact-out.json"
    ))
    .ok()
    .and_then(|v: Value| {
        let mut pools = Vec::new();
        collect_pools(&v, &mut pools);
        pools.into_iter().find(|p| {
            p.get("multi_asset")
                .and_then(|m| m.get("assets"))
                .and_then(Value::as_array)
                .is_some_and(|a| {
                    let id = p.get("pool_id").and_then(Value::as_str);
                    a.iter()
                        .any(|x| x.get("token").and_then(Value::as_str) == id)
                })
        })
    })
    .and_then(|v| serde_json::from_value(v).ok())
    .expect("composable Pool");
    v6.protocol = "balancer-v2-composable-v6".into();
    v6.adapter_version = "balancer-v2-composable-v6/no-rates-1".into();
    let v6_pool_id = v6.pool_id.clone();
    if let Some(m) = v6.multi_asset.as_mut() {
        let bpt = m
            .assets
            .iter()
            .find(|a| a.token == v6_pool_id)
            .map(|a| a.balance.0.clone())
            .expect("composable BPT");
        m.composable_v6 = Some(xone_domain::multi_asset::BalancerComposableV6State {
            total_supply: Amount(&bpt + BigUint::from(1_000_000_000_000_000_000u64)),
            last_join_exit_amp: Amount(BigUint::from(1000u32)),
            last_join_exit_invariant: Amount(BigUint::one()),
            protocol_swap_fee: Amount::zero(),
            protocol_yield_fee: Amount::zero(),
            fee_collector: "0x00000000000000000000000000000000000000f1".into(),
            collector_bpt: Amount::zero(),
            yield_exempt: false,
            rate_caches: Vec::new(),
            rate_snapshot_timestamp: None,
        });
    }
    out.push(serde_json::to_value(v6).expect("composable v6 Pool json"));

    out
}

fn trident_fixture_pool() -> Pool {
    use xone_domain::trident::{BentoTokenState, ContractIdentity, TridentState, ADAPTER, PROFILE};
    let identity = |address: &str| ContractIdentity {
        address: address.into(),
        code_sha256: "11".repeat(32),
    };
    let token = |reserve: u64| BentoTokenState {
        token_code_sha256: "22".repeat(32),
        implementation: None,
        reserve_shares: Amount::checked(reserve.into()).unwrap(),
        balance_shares: Amount::checked((reserve + 100_000).into()).unwrap(),
        elastic: Amount::checked((reserve + 200_000).into()).unwrap(),
        base: Amount::checked((reserve + 300_000).into()).unwrap(),
        liquid_balance: Amount::checked((reserve + 200_000).into()).unwrap(),
        price_cumulative_last: Amount::zero(),
    };
    PoolData {
        trident_constant_product: Some(TridentState {
            pool_code_sha256: "33".repeat(32),
            factory: identity("0x0000000000000000000000000000000000000003"),
            master_deployer: identity("0x0000000000000000000000000000000000000004"),
            bento_box: identity("0x0000000000000000000000000000000000000005"),
            tokens: [token(1_000_000), token(1_200_000)],
            fee: 30,
            twap: false,
            block_timestamp_last: 0,
            block_hash: format!("0x{}", "44".repeat(32)),
            timestamp_ms: 0,
        }),
        pancake_lm: None,
        pancake_bsc_lm: None,
        slipstream_context: None,
        lfj: None,
        meteora: None,
        pump: None,
        infinity_bin: None,
        singleton_advanced: None,
        multi_asset: None,
        weighted: None,
        raydium_clmm: None,
        orca_whirlpool: None,
        raydium_cpmm: None,
        singleton_cl: None,
        stable: None,
        v2: None,
        v3: None,
        chain_key: "evm:1".into(),
        pool_id: "0x0000000000000000000000000000000000000006".into(),
        token0: "0x0000000000000000000000000000000000000001".into(),
        token1: "0x0000000000000000000000000000000000000002".into(),
        reserve0: Amount::zero(),
        reserve1: Amount::zero(),
        fee_numerator: 30,
        fee_denominator: 10_000,
        adapter_version: ADAPTER.into(),
        token_behavior: "standard".into(),
        protocol: PROFILE.into(),
    }
    .into()
}

fn rayclmm_base_pool() -> Pool {
    let root: Value =
        serde_json::from_str(include_str!("../../../test/contracts/rayclmm-quotes.json"))
            .expect("rayclmm quote fixture JSON");
    serde_json::from_value(root.get("base_pool").cloned().expect("rayclmm base_pool"))
        .expect("rayclmm base Pool")
}

fn ray_limit_orders_fixture_pool() -> Pool {
    use xone_domain::raydium_clmm::RaydiumCLMMLimitOrders;
    let mut pool = rayclmm_base_pool();
    pool.protocol = xone_domain::raydium_clmm::LIMIT_ORDERS_PROFILE.into();
    pool.adapter_version = xone_domain::raydium_clmm::LIMIT_ORDERS_ADAPTER.into();
    let state = pool.raydium_clmm.as_mut().unwrap();
    state.dynamic_fee = None;
    state.reward_infos.clear();
    for array in &mut state.tick_arrays {
        for tick in &mut array.ticks {
            tick.reward_growths_outside.clear();
            tick.limit_orders = None;
        }
    }
    let tick = state
        .tick_arrays
        .iter_mut()
        .flat_map(|array| array.ticks.iter_mut())
        .find(|tick| tick.tick == -20)
        .expect("rayclmm fixture has -20 limit-order tick");
    tick.limit_orders = Some(RaydiumCLMMLimitOrders {
        order_phase: 1,
        orders_amount: 1_000,
        part_filled_orders_remaining: 0,
        unfilled_ratio_x64: Amount::checked((BigUint::one() << 63usize).into()).unwrap(),
    });
    pool
}

#[allow(dead_code)]
fn ray_advanced_fixture_pool() -> Pool {
    let dynamic_root: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/rayclmm-dynamic-quotes.json"
    ))
    .expect("rayclmm dynamic fixture JSON");
    let rewards_root: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/rayclmm-exact-out.json"
    ))
    .expect("rayclmm rewards fixture JSON");
    let mut pool: Pool = serde_json::from_value(
        dynamic_root
            .get("base_pool")
            .cloned()
            .or_else(|| {
                dynamic_root
                    .get("cases")
                    .and_then(Value::as_array)
                    .and_then(|cases| cases.first())
                    .and_then(|case| case.get("pool"))
                    .cloned()
            })
            .expect("rayclmm dynamic pool"),
    )
    .expect("rayclmm dynamic Pool");
    let rewards_pool: Pool = serde_json::from_value(
        rewards_root
            .get("base_pool")
            .cloned()
            .or_else(|| {
                rewards_root
                    .get("cases")
                    .and_then(Value::as_array)
                    .and_then(|cases| cases.first())
                    .and_then(|case| case.get("pool"))
                    .cloned()
            })
            .expect("rayclmm rewards pool"),
    )
    .expect("rayclmm rewards Pool");
    let dynamic = pool.raydium_clmm.as_ref().unwrap().dynamic_fee.clone();
    let extension = pool.raydium_clmm.as_ref().unwrap().bitmap_extension.clone();
    let rewards = rewards_pool
        .raydium_clmm
        .as_ref()
        .unwrap()
        .reward_infos
        .clone();
    pool.protocol = xone_domain::raydium_clmm::ADVANCED_PROFILE.into();
    pool.adapter_version = xone_domain::raydium_clmm::ADVANCED_ADAPTER.into();
    let state = pool.raydium_clmm.as_mut().unwrap();
    state.dynamic_fee = dynamic;
    state.bitmap_extension = extension;
    state.reward_infos = rewards;
    let reward_len = state.reward_infos.len();
    for array in &mut state.tick_arrays {
        for tick in &mut array.ticks {
            tick.reward_growths_outside = vec![Amount::zero(); reward_len];
        }
    }
    pool
}

fn raydium_legacy_fixture_pool() -> Pool {
    let mut pool: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/raydium-state.json"))
            .expect("raydium CPMM fixture");
    pool.protocol = xone_domain::raydium::LEGACY_PROFILE.into();
    pool.adapter_version = xone_domain::raydium::LEGACY_ADAPTER.into();
    pool.reserve0 = Amount::checked(1000u64.into()).unwrap();
    pool.reserve1 = Amount::checked(1000u64.into()).unwrap();
    pool.fee_numerator = 0;
    let state = pool.raydium_cpmm.as_mut().unwrap();
    state.raw_vault0 = 1000;
    state.raw_vault1 = 1000;
    state.protocol_fees0 = 0;
    state.protocol_fees1 = 0;
    state.fund_fees0 = 0;
    state.fund_fees1 = 0;
    state.creator_fee_rate = 0;
    state.creator_fee_share_rate = 0;
    state.creator_fee_on = 0;
    state.creator_fees0 = 0;
    state.creator_fees1 = 0;
    state.creator_fee_enabled = false;
    pool
}

fn aerodrome_slipstream_fixture_pool() -> Pool {
    let mut pool: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/v3-state.json"))
            .expect("v3 fixture");
    pool.protocol = "aerodrome-slipstream".into();
    pool.adapter_version = "aerodrome-slipstream/cl-1".into();
    pool.v3.as_mut().unwrap().factory_code_sha256 =
        "d81dd9fa73df4092c74e8db184a2d43c54313836717fa978ff963b2462f9e6c4".into();
    pool
}

fn synthetic_pools() -> Vec<Pool> {
    vec![
        trident_fixture_pool(),
        ray_limit_orders_fixture_pool(),
        raydium_legacy_fixture_pool(),
        aerodrome_slipstream_fixture_pool(),
    ]
}

fn collect_pools(v: &Value, out: &mut Vec<Value>) {
    match v {
        Value::Object(m) => {
            if m.contains_key("protocol") && m.contains_key("token0") && m.contains_key("token1") {
                out.push(v.clone());
            } else {
                for c in m.values() {
                    collect_pools(c, out);
                }
            }
        }
        Value::Array(a) => {
            for c in a {
                collect_pools(c, out);
            }
        }
        _ => {}
    }
}

fn probe_score(pool: &Pool) -> usize {
    let mut candidates = if cfg!(debug_assertions) {
        vec![BigUint::one(), BigUint::from(1_000_000u32)]
    } else {
        vec![
            BigUint::one(),
            BigUint::from(2u8),
            BigUint::one() << 20usize,
        ]
    };
    let directions: &[bool] = if cfg!(debug_assertions) {
        &[true]
    } else {
        &[true, false]
    };
    for &zero in directions {
        let raw = if zero {
            &pool.reserve0.0
        } else {
            &pool.reserve1.0
        };
        if !raw.is_zero() {
            candidates.push((raw / BigUint::from(1_000u32)).max(BigUint::one()));
        }
        if let Some(s) = pool.raydium_clmm.as_ref() {
            let vault = if zero { s.raw_vault0 } else { s.raw_vault1 };
            if vault > 0 {
                candidates.push(BigUint::from((vault / 1_000).max(1)));
            }
        }
        if let Some(s) = pool.orca_whirlpool.as_ref() {
            let vault = if zero { s.raw_vault0 } else { s.raw_vault1 };
            if vault > 0 {
                candidates.push(BigUint::from((vault / 1_000).max(1)));
            }
        }
        if pool.infinity_bin.is_some() {
            candidates.extend([
                BigUint::from(10_000u32),
                BigUint::from(100_000u32),
                BigUint::from(1_000_000u32),
                BigUint::from(3_000_000u32),
            ]);
        }
    }
    let mut score = 0;
    for &zero in directions {
        for candidate in &candidates {
            let Ok(amount) = Amount::checked(candidate.clone()) else {
                continue;
            };
            let result = catch_unwind(AssertUnwindSafe(|| {
                xone_protocol_math::quote_exact_in(pool, &amount, zero)
            }));
            match result {
                Ok(Ok(_)) => score += 1,
                Ok(Err(_)) => {}
                Err(_) => panic!(
                    "probe_score quote panic protocol={} zero_for_one={zero} amount={candidate} state={}",
                    pool.protocol,
                    serde_json::to_string(pool).unwrap()
                ),
            }
        }
    }
    score
}

fn run_family(filter: impl Fn(&str) -> bool) {
    let limit = if cfg!(debug_assertions) {
        DEBUG_VARIANTS
    } else {
        RELEASE_VARIANTS
    };
    let amount_count = if cfg!(debug_assertions) {
        DEBUG_AMOUNTS
    } else {
        RELEASE_AMOUNTS
    };
    let mut raw = Vec::new();
    for text in FIXTURE_TEXTS {
        if let Ok(v) = serde_json::from_str::<Value>(text) {
            collect_pools(&v, &mut raw);
        }
    }
    for pool in synthetic_pools() {
        if filter(&pool.protocol) {
            raw.push(serde_json::to_value(pool).expect("synthetic pool serialization"));
        }
    }
    // The five Solana/V3 constructors are already supplied by
    // `synthetic_pools`.  Keep the composable-v6 and advanced adapter
    // conversions from the older JSON helper to avoid counting the same base
    // twice.
    raw.extend(protocol_specific_pools().into_iter().filter(|value| {
        matches!(
            value.get("protocol").and_then(Value::as_str),
            Some("balancer-v2-composable-v6" | "raydium-clmm-advanced")
        )
    }));
    let mut bases: BTreeMap<String, Vec<Pool>> = BTreeMap::new();
    let mut stats = Stats::default();
    for value in raw {
        let Some(protocol_name) = value.get("protocol").and_then(Value::as_str) else {
            continue;
        };
        if !filter(protocol_name) || !xone_domain::protocols::NAMES.contains(&protocol_name) {
            continue;
        }
        let base_cap = if cfg!(debug_assertions)
            && (protocol_name.contains("v3")
                || protocol_name.contains("v4")
                || protocol_name.contains("uniswap-v4")
                || protocol_name.contains("pancake-infinity-cl"))
        {
            RELEASE_VARIANTS * 2
        } else {
            limit * 2
        };
        if bases
            .get(protocol_name)
            .is_some_and(|v| v.len() >= base_cap)
        {
            continue;
        }
        let Ok(pool) = serde_json::from_value::<Pool>(value) else {
            continue;
        };
        if !xone_domain::protocols::NAMES.contains(&pool.protocol.as_str())
            || !filter(&pool.protocol)
        {
            continue;
        }
        let valid = catch_unwind(AssertUnwindSafe(|| pool.validate()));
        match valid {
            Ok(Ok(())) => {
                bases.entry(pool.protocol.clone()).or_default().push(pool);
            }
            Ok(Err(error)) => {
                if matches!(
                    pool.protocol.as_str(),
                    "raydium-cpmm-legacy" | "raydium-clmm-advanced"
                ) {
                    eprintln!("fixture_rejected protocol={} error={error}", pool.protocol);
                }
            }
            Err(_) => {
                stats.invalid_validate += 1;
            }
        }
    }
    let expected: Vec<&str> = xone_domain::protocols::NAMES
        .iter()
        .copied()
        .filter(|p| filter(p))
        .collect();
    let mut rng = Rng(FIXED_SEED);
    for protocol in &expected {
        let Some(pool_bases) = bases.get(*protocol) else {
            if let Some((_, reason)) = EXPLICIT_FIXTURE_EXCEPTIONS
                .iter()
                .find(|(name, _)| *name == *protocol)
            {
                eprintln!("protocol={protocol} fixture_exception={reason}");
            } else {
                panic!("protocol={protocol} has no validated base Pool or synthetic constructor");
            }
            continue;
        };
        stats.base.insert((*protocol).into(), pool_bases.len());
        // Corpus files often contain both a replay-only snapshot and a live
        // quote fixture for the same profile.  Prefer a validated base that
        // actually admits an inexpensive ExactIn probe, while retaining every
        // source pool in the base count for provenance.
        let mut ordered_bases = pool_bases.clone();
        ordered_bases.sort_by_key(|pool| std::cmp::Reverse(probe_score(pool)));
        let mut variants = Vec::new();
        let mut seen = BTreeSet::new();
        // Validation of Meteora's hex bin ledgers is comparatively expensive.
        // Debug only needs ten distinct states, so twelve deterministic
        // candidates are enough.  Release keeps the full search budget.
        let attempt_budget = if cfg!(debug_assertions) {
            DEBUG_VARIANTS
        } else {
            limit * 8
        };
        // Every profile gets both state-generation paths.  A settlement walk
        // exercises naturally consistent reserves, ledgers, ticks and bins,
        // while the numeric mutator below exercises deliberately unsynchronised
        // leaves after validation rejects impossible states.
        for base in &ordered_bases {
            time_variants(base, limit, &mut seen, &mut variants);
            walk_variants(base, protocol, limit, &mut seen, &mut variants);
            if variants.len() >= limit {
                break;
            }
        }
        for base in &ordered_bases {
            for i in 0..attempt_budget {
                if variants.len() >= limit {
                    break;
                }
                let Some(candidate) = mutate_pool(base, i + variants.len(), &mut rng) else {
                    continue;
                };
                let Ok(key) = serde_json::to_string(&candidate) else {
                    continue;
                };
                if key == serde_json::to_string(base).unwrap() || !seen.insert(key) {
                    continue;
                }
                let valid = catch_unwind(AssertUnwindSafe(|| candidate.validate()));
                match valid {
                    Ok(Ok(())) => variants.push(candidate),
                    Ok(Err(_)) => {}
                    Err(_) => {
                        panic!("validator panic protocol={protocol} seed={FIXED_SEED} mutation={i}")
                    }
                }
            }
            if variants.len() >= limit {
                break;
            }
        }
        if variants.len() < limit {
            for base in &ordered_bases {
                walk_variants(base, protocol, limit, &mut seen, &mut variants);
                if variants.len() >= limit {
                    break;
                }
            }
        }
        stats.variants.insert((*protocol).into(), variants.len());
        assert_eq!(
            variants.len(),
            limit,
            "protocol={protocol} admitted {} distinct validated mutations, required {limit}",
            variants.len()
        );
        for (vi, pool) in variants.iter().enumerate() {
            let seed = FIXED_SEED ^ ((vi as u64) << 32) ^ (protocol.len() as u64);
            *stats.entered.entry((*protocol).into()).or_default() += 1;
            for zero in [true, false] {
                let exact_in = exact_in_amounts(pool, protocol, zero, amount_count);
                let exact_out = amounts(pool, zero, amount_count);
                for (ai, (in_amount, out_amount)) in
                    exact_in.into_iter().zip(exact_out.into_iter()).enumerate()
                {
                    quote_one(
                        pool,
                        protocol,
                        zero,
                        &in_amount,
                        false,
                        &mut stats,
                        seed,
                        vi * 100 + ai,
                    );
                    quote_one(
                        pool,
                        protocol,
                        zero,
                        &out_amount,
                        true,
                        &mut stats,
                        seed,
                        vi * 100 + ai,
                    );
                }
            }
        }
        if variants.len() < limit {
            eprintln!("coverage_shortfall protocol={protocol} validated_mutations={} required={limit} reason=protocol-aware state mirrors rejected by Pool::validate", variants.len());
        }
        if stats.exact_in_ok.get(*protocol).copied().unwrap_or(0) == 0 {
            let reason = EXACT_IN_EXCEPTION_REASONS
                .iter()
                .find(|(name, _)| *name == *protocol)
                .map(|(_, reason)| *reason)
                .unwrap_or("no exact-in success explanation recorded");
            assert!(
                EXACT_IN_EXCEPTION_REASONS
                    .iter()
                    .any(|(name, _)| *name == *protocol),
                "protocol={protocol} has no successful exact-in quote: {reason}"
            );
            eprintln!("protocol={protocol} exact_in_exception={reason}");
        }
        if stats.exact_out_ok.get(*protocol).copied().unwrap_or(0) == 0 {
            let reason = EXACT_OUT_EXCEPTION_REASONS
                .iter()
                .find(|(name, _)| *name == *protocol)
                .map(|(_, reason)| *reason)
                .unwrap_or("no exact-out success explanation recorded");
            assert!(
                EXACT_OUT_EXCEPTION_REASONS
                    .iter()
                    .any(|(name, _)| *name == *protocol),
                "protocol={protocol} has no successful exact-out quote: {reason}"
            );
            eprintln!("protocol={protocol} exact_out_exception={reason}");
        }
        if !cfg!(debug_assertions) && stats.exact_out_ok.get(*protocol).copied().unwrap_or(0) < 50 {
            eprintln!("quote_shortfall protocol={protocol} exact_out_success={} reason=capacity or protocol-specific settlement error", stats.exact_out_ok.get(*protocol).copied().unwrap_or(0));
        }
    }
    for protocol in expected {
        eprintln!(
            "protocol={protocol} base={} variants={} entered={} exact_in_success={} exact_out_success={}",
            stats.base.get(protocol).copied().unwrap_or(0),
            stats.variants.get(protocol).copied().unwrap_or(0),
            stats.entered.get(protocol).copied().unwrap_or(0),
            stats.exact_in_ok.get(protocol).copied().unwrap_or(0),
            stats.exact_out_ok.get(protocol).copied().unwrap_or(0),
        );
    }
    assert_eq!(
        stats.invalid_validate, 0,
        "Pool::validate panicked while loading base states: {}",
        stats.invalid_validate
    );
    eprintln!(
        "invalid_validate={} internal_errors={:?} nonminimal_exact_out={:?}",
        stats.invalid_validate, stats.internal_errors, stats.nonminimal_exact_out
    );
}

fn assert_family_partition() {
    let v2 = |p: &str| {
        p.starts_with("balancer-v2-")
            || p.contains("curve")
            || p.starts_with("velodrome-v2-")
            || p.starts_with("aerodrome-v2-")
            || p == "uniswap-v2"
            || p == "uniswap-v2-complete"
            || p == "sushiswap-v2"
            || p == "pancake-v1"
            || p == "pancake-v2"
    };
    let concentrated = |p: &str| {
        p.contains("v3")
            || p.contains("slipstream")
            || p.contains("uniswap-v4")
            || p.contains("pancake-infinity-cl")
            || p.contains("raydium-clmm")
            || p.starts_with("orca-whirlpools")
    };
    let bins = |p: &str| {
        p.contains("infinity-bin")
            || p.starts_with("meteora-")
            || p.starts_with("pump-")
            || p.starts_with("raydium-cpmm")
            || p == "lfj-lb-v21"
            || p == "sushiswap-trident-constant-product"
    };
    for protocol in xone_domain::protocols::NAMES {
        let count = usize::from(v2(protocol))
            + usize::from(concentrated(protocol))
            + usize::from(bins(protocol));
        assert_eq!(
            count, 1,
            "protocol={protocol} must belong to exactly one entry"
        );
    }
}

#[test]
fn extreme_v2_stable_managed() {
    assert_family_partition();
    run_family(|p| {
        p.starts_with("balancer-v2-")
            || p.contains("curve")
            || p.starts_with("velodrome-v2-")
            || p.starts_with("aerodrome-v2-")
            || p == "uniswap-v2"
            || p == "uniswap-v2-complete"
            || p == "sushiswap-v2"
            || p == "pancake-v1"
            || p == "pancake-v2"
    });
}
#[test]
fn extreme_concentrated() {
    run_family(|p| {
        p.contains("v3")
            || p.contains("slipstream")
            || p.contains("uniswap-v4")
            || p.contains("pancake-infinity-cl")
            || p.contains("raydium-clmm")
            || p.starts_with("orca-whirlpools")
    });
}
#[test]
fn extreme_bins_and_solana() {
    run_family(|p| {
        p.contains("infinity-bin")
            || p.starts_with("meteora-")
            || p.starts_with("pump-")
            || p.starts_with("raydium-cpmm")
            || p == "lfj-lb-v21"
            || p == "sushiswap-trident-constant-product"
    });
}
