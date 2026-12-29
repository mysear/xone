use super::{amount, token, Rng};
use serde_json::Value;
use std::sync::OnceLock;
use xone_domain::{
    lfj::{set_field, LfjBin},
    protocols::V2State,
    v2_swap::{self, V2SwapState},
    v3::{sqrt_ratio_at_tick, V3BitmapWord, V3Tick},
    Amount, Pool, Snapshot,
};

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    V2,
    Volatile,
    Stable,
    Curve,
    V3,
    Weighted,
    Lfj,
    BalancerStable,
}
use Kind::*;

// Reuse the contract fixtures for protocol identities and encoding only.
fn template(kind: Kind) -> Pool {
    static POOLS: OnceLock<[Pool; 8]> = OnceLock::new();
    POOLS.get_or_init(|| {
        let snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json"))
                .unwrap();
        let mut pair = snapshot.pools[0].clone();
        let block = &snapshot.reference.block;
        pair.protocol = v2_swap::PROFILE.into();
        pair.adapter_version = v2_swap::ADAPTER.into();
        pair.v2 = Some(V2State {
            factory: format!("0x{}", "11".repeat(20)),
            code_sha256: v2_swap::PAIR_CODE_SHA256.into(),
            swap: Some(V2SwapState {
                raw_balance0: Amount::zero(),
                raw_balance1: Amount::zero(),
                block_timestamp_last: 0,
                price0_cumulative_last: Amount::zero(),
                price1_cumulative_last: Amount::zero(),
                unlocked: true,
                factory_code_sha256: v2_swap::FACTORY_CODE_SHA256.into(),
                bank_block_number: block.number_or_slot,
                bank_block_hash: block.hash.clone(),
                bank_unix_timestamp: block.timestamp_ms / 1000,
            }),
        });
        let stable: Value = serde_json::from_str(include_str!(
            "../../../../test/contracts/stable-allocations.json"
        ))
        .unwrap();
        let from_stable = |name: &str| {
            let case = stable["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|case| case["pool"]["protocol"] == name)
                .unwrap();
            serde_json::from_value(case["pool"].clone()).unwrap()
        };
        let weighted: Value = serde_json::from_str(include_str!(
            "../../../../test/contracts/weighted-quotes.json"
        ))
        .unwrap();
        let lfj: Value = serde_json::from_str(include_str!(
            "../../../../test/contracts/lfj-v21-state.json"
        ))
        .unwrap();
        [
            pair,
            from_stable("aerodrome-v2-volatile"),
            from_stable("aerodrome-v2-stable"),
            from_stable("curve-plain2-basic"),
            serde_json::from_str(include_str!("../../../../test/contracts/v3-state.json")).unwrap(),
            serde_json::from_value(weighted["cases"][0]["pool"].clone()).unwrap(),
            serde_json::from_value(lfj["cases"][0]["pool"].clone()).unwrap(),
            from_stable("balancer-v2-stable2"),
        ]
    })[kind as usize]
        .clone()
}

fn concentrated(p: &mut Pool, r: &mut Rng, liquidity: u128) {
    let (spacing, fee) = if r.range(0, 1) == 0 {
        (60, 3_000)
    } else {
        (200, 10_000)
    };
    p.fee_numerator = fee;
    let v = p.v3.as_mut().unwrap();
    v.tick_spacing = spacing;
    v.tick = r.range(0, 10) as i32 - 5;
    v.sqrt_price_x96 = Amount::checked(sqrt_ratio_at_tick(v.tick).unwrap()).unwrap();
    v.liquidity = amount(liquidity);
    // One position with independently drawn endpoints, covering both swap directions.
    let low = -(r.range(36_000, 44_000) as i32 / spacing);
    let high = r.range(36_000, 44_000) as i32 / spacing;
    v.tick_words = ((low >> 8)..=(high >> 8))
        .map(|word_pos| V3BitmapWord {
            word_pos,
            bitmap: Amount::zero(),
        })
        .collect();
    v.ticks.clear();
    for (index, net) in [
        (low, liquidity.to_string()),
        (high, format!("-{liquidity}")),
    ] {
        let word = &mut v.tick_words[((index >> 8) - (low >> 8)) as usize];
        word.bitmap.0.set_bit((index & 255) as u64, true);
        v.ticks.push(V3Tick {
            tick: index * spacing,
            liquidity_gross: amount(liquidity),
            liquidity_net: net,
        });
    }
}

fn liquidity_book(p: &mut Pool, r: &mut Rng, x: u128, y: u128) {
    let data = &mut **p;
    let state = data.lfj.as_mut().unwrap();
    let active = (1 << 23) + r.range(0, 2) - 1;
    state.bin_step = r.range(1, 4) as u32;
    state.code_sha256 = xone_domain::lfj::clone_sha256(
        &state.implementation,
        &data.token0,
        &data.token1,
        state.bin_step,
    )
    .unwrap();
    set_field(&mut state.parameters, 0, 16, r.range(5_000, 40_000));
    set_field(&mut state.parameters, 152, 24, active);
    set_field(&mut state.parameters, 232, 24, active);
    state.protocol_fees0 = amount(x / u128::from(r.range(20_000, 100_000)));
    state.protocol_fees1 = amount(y / u128::from(r.range(20_000, 100_000)));
    state.raw_reserve0 = Amount::checked(&state.protocol_fees0.0 + x).unwrap();
    state.raw_reserve1 = Amount::checked(&state.protocol_fees1.0 + y).unwrap();
    state.bins = vec![LfjBin {
        id: active as u32,
        reserve0: amount(x),
        reserve1: amount(y),
        total_shares: amount(x + y),
    }];
}

pub(super) fn build(
    r: &mut Rng,
    id: usize,
    a: u8,
    b: u8,
    decimals: &[u8],
    kind: Kind,
    depth: u128,
) -> Pool {
    let mut p = template(kind);
    let (lo, hi) = (a.min(b), a.max(b));
    p.pool_id = format!("0x{:040x}", 0x1000 + id);
    p.token0 = token(lo);
    p.token1 = token(hi);
    let [unit0, unit1] = [lo, hi].map(|i| 10u128.pow(decimals[i as usize].into()));
    let mut reserve = |unit| depth * unit * u128::from(r.range(999_500, 1_000_500)) / 1_000_000;
    let (x, y) = (reserve(unit0), reserve(unit1));
    if matches!(kind, V3 | Lfj) {
        assert_eq!(unit0, unit1);
    } else {
        p.reserve0 = amount(x);
        p.reserve1 = amount(y);
    }
    let scale = |unit| amount(10u128.pow(36) / unit);
    match kind {
        V2 => {
            // This factory pins the fee to 3/1000.
            let swap = p.v2.as_mut().unwrap().swap.as_mut().unwrap();
            swap.raw_balance0 = amount(x);
            swap.raw_balance1 = amount(y);
        }
        Volatile | Stable => {
            p.fee_numerator = r.range(1, 30);
            let state = p.stable.as_mut().unwrap();
            state.rate0 = amount(unit0);
            state.rate1 = amount(unit1);
        }
        Curve | BalancerStable => {
            p.fee_numerator = if kind == Curve {
                r.range(4_000_000, 30_000_000)
            } else {
                r.range(100_000_000_000_000, 3_000_000_000_000_000)
            };
            let data = &mut *p;
            let state = data.stable.as_mut().unwrap();
            state.rate0 = scale(unit0);
            state.rate1 = scale(unit1);
            let amp_precision = if kind == Curve { 100 } else { 1_000 };
            state.amplification = amount(u128::from(r.range(2, 200)) * amp_precision);
            if kind == BalancerStable {
                state.pool_id = format!("{}000000000000000000000001", data.pool_id);
            }
        }
        V3 => concentrated(&mut p, r, x),
        Weighted => {
            p.fee_numerator = r.range(100_000_000_000_000, 3_000_000_000_000_000);
            let data = &mut *p;
            let state = data.weighted.as_mut().unwrap();
            state.scaling0 = scale(unit0);
            state.scaling1 = scale(unit1);
            state.pool_id = format!("{}000200000000000000000001", data.pool_id);
        }
        Lfj => liquidity_book(&mut p, r, x, y),
    }
    p
}
