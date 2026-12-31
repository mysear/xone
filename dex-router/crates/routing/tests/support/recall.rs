//! Shared inputs for candidate recall and end-to-end optimizer regressions.
use std::collections::BTreeSet;
use xone_domain::{v2_swap, Pool};

#[derive(Clone, Copy, Debug)]
pub(crate) struct P {
    pub(crate) a: usize,
    pub(crate) b: usize,
    pub(crate) ra: u128,
    pub(crate) rb: u128,
}
#[derive(Clone, Debug)]
pub(crate) struct G {
    pub(crate) pools: Vec<P>,
    pub(crate) max_group: usize,
}

pub(crate) fn token(index: usize) -> String {
    format!("0x{:040x}", index + 1)
}

pub(crate) fn pool(id: usize, p: P) -> Pool {
    let (token0, token1) = (token(p.a), token(p.b));
    serde_json::from_value(serde_json::json!({
        "chain_key": "evm:31337", "pool_id": format!("0x{:040x}", id + 1000),
        "protocol": v2_swap::PROFILE, "adapter_version": v2_swap::ADAPTER,
        "token0": token0, "token1": token1, "reserve0": p.ra.to_string(),
        "reserve1": p.rb.to_string(), "fee_numerator": 3, "fee_denominator": 1000,
        "token_behavior": "standard",
        "v2": { "factory": "0x00000000000000000000000000000000000000fa",
            "code_sha256": v2_swap::PAIR_CODE_SHA256,
            "swap": { "raw_balance0": p.ra.to_string(), "raw_balance1": p.rb.to_string(),
                "block_timestamp_last": 999, "price0_cumulative_last": "0",
                "price1_cumulative_last": "0", "unlocked": true,
                "factory_code_sha256": v2_swap::FACTORY_CODE_SHA256,
                "bank_block_number": 1, "bank_block_hash": format!("0x{:064x}", 1),
                "bank_unix_timestamp": 1000 } }
    }))
    .unwrap()
}
pub(crate) fn next(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state >> 33
}
fn reserve(state: &mut u64, skew: usize) -> (u128, u128) {
    let scale = 10u128.pow(4 + (next(state) as usize % 3) as u32);
    let mut reserve_in = scale * (80 + (next(state) as u128 % 41));
    let ratio = 95 + (next(state) as u128 % 11);
    let mut reserve_out = reserve_in * ratio / 100;
    if skew.is_multiple_of(10) {
        reserve_in /= 10;
        reserve_out /= 10;
    }
    (reserve_in, reserve_out)
}
#[allow(clippy::too_many_arguments)]
fn add_group(
    pools: &mut Vec<P>,
    pairs: &mut BTreeSet<(usize, usize)>,
    max_group: &mut usize,
    state: &mut u64,
    a: usize,
    b: usize,
    requested: usize,
    skew: usize,
) {
    let count = requested.min(110usize.saturating_sub(pools.len()));
    let key = (a.min(b), a.max(b));
    if count == 0 || !pairs.insert(key) {
        return;
    }
    *max_group = (*max_group).max(count);
    for offset in 0..count {
        let (ra, rb) = reserve(state, skew + offset);
        let (a, b, ra, rb) = if a < b {
            (a, b, ra, rb)
        } else {
            (b, a, rb, ra)
        };
        pools.push(P { a, b, ra, rb });
    }
}
pub(crate) fn make_graph(seed: u64, tokens: usize, target_group: usize, dense: bool) -> G {
    let mut state = seed;
    let hubs = [1usize, 2, 4, 5];
    let core = [
        (0, 3),
        (0, hubs[0]),
        (hubs[0], 3),
        (hubs[0], hubs[1]),
        (hubs[1], 3),
    ];
    let mut pools = Vec::new();
    let mut pairs = BTreeSet::new();
    let mut max_group = 1;
    let big_count = 1 + (next(&mut state) as usize % 2);
    for _ in 0..big_count {
        let (a, b) = core[next(&mut state) as usize % core.len()];
        add_group(
            &mut pools,
            &mut pairs,
            &mut max_group,
            &mut state,
            a,
            b,
            target_group,
            0,
        );
    }
    for (index, &(a, b)) in core.iter().enumerate() {
        add_group(
            &mut pools,
            &mut pairs,
            &mut max_group,
            &mut state,
            a,
            b,
            1,
            index + 1,
        );
    }
    if dense {
        let degree_target = (tokens * 55).div_ceil(100);
        for &hub in &hubs[..2] {
            let mut targets = BTreeSet::new();
            targets.insert(0);
            targets.insert(3);
            while targets.len() < degree_target {
                let target = next(&mut state) as usize % tokens;
                if target != hub {
                    targets.insert(target);
                }
            }
            for target in targets {
                let skew = pools.len();
                add_group(
                    &mut pools,
                    &mut pairs,
                    &mut max_group,
                    &mut state,
                    hub,
                    target,
                    1,
                    skew,
                );
            }
        }
    }
    let fillers = [(6, 7), (4, 6), (5, 7), (tokens - 2, tokens - 1)];
    for &(a, b) in &fillers {
        if pools.len() >= 20 {
            break;
        }
        if a < tokens && b < tokens {
            let skew = pools.len();
            add_group(
                &mut pools,
                &mut pairs,
                &mut max_group,
                &mut state,
                a,
                b,
                4,
                skew,
            );
        }
    }
    for a in 4..tokens {
        for b in a + 1..tokens {
            if pools.len() >= 20 {
                break;
            }
            let skew = pools.len();
            add_group(
                &mut pools,
                &mut pairs,
                &mut max_group,
                &mut state,
                a,
                b,
                1,
                skew,
            );
        }
        if pools.len() >= 20 {
            break;
        }
    }
    G { pools, max_group }
}
