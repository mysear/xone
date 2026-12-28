//! Q64 reserve equations used by both managers. Keep individual step fields
//! wide until the contract's corresponding conversion or settlement.
use num_bigint::BigUint as N;
use num_traits::{CheckedSub, One, Zero};
use std::sync::OnceLock;
use xone_domain::{err, Result};

pub(super) fn ceil(n: N, d: N) -> N {
    (n + &d - 1u32) / d
}

// SPL transfer_fee::calculate_fee and calculate_pre_fee_amount. A transfer
// can reach a net either before the kink or by paying the absolute cap.
pub(super) fn fee(gross: u64, bps: u16, cap: u64) -> u64 {
    ceil(N::from(gross) * bps, N::from(10000u32))
        .min(cap.into())
        .try_into()
        .unwrap()
}

pub(super) fn gross(net: u64, bps: u16, cap: u64) -> Option<u64> {
    let capped = N::from(net) + cap;
    if net == 0 {
        Some(0)
    } else if bps == 10000 {
        capped.try_into().ok()
    } else {
        let proportional = ceil(N::from(net) * 10000u32, N::from(10000 - bps));
        proportional.min(capped).try_into().ok()
    }
}

// Raydium libraries/tick_math.rs uses quantized reciprocal powers. They
// cannot be substituted by Whirlpool's floor(sqrt(1.0001^tick) * 2^64).
const RECIPROCAL: [u64; 19] = [
    0xfffcb933bd6fb800,
    0xfff97272373d4000,
    0xfff2e50f5f657000,
    0xffe5caca7e10f000,
    0xffcb9843d60f7000,
    0xff973b41fa98e800,
    0xff2ea16466c9b000,
    0xfe5dee046a9a3800,
    0xfcbe86c7900bb000,
    0xf987a7253ac65800,
    0xf3392b0822bb6000,
    0xe7159475a2caf000,
    0xd097f3bdfd2f2000,
    0xa9f746462d9f8000,
    0x70d869a156f31c00,
    0x31be135f97ed3200,
    0x09aa508b5b85a500,
    0x005d6af8dedc582c,
    0x00002216e584f5fa,
];

fn powers(num: u32, den: u32, bits: usize) -> [N; 19] {
    // Derive Whirlpool's Q96/Q64 multipliers at Q384 precision, then
    // truncate each power separately as in the original tick table.
    let mut x = ((N::from(num) << 768usize) / den).sqrt();
    std::array::from_fn(|_| {
        let v = &x >> (384 - bits);
        x = x.pow(2) >> 384usize;
        v
    })
}

pub(super) fn price(ray: bool, tick: i32) -> u128 {
    assert!(tick.abs() <= 443636);
    let mut magnitude = tick.unsigned_abs();
    if ray {
        let mut q = 1u128 << 64;
        while magnitude != 0 {
            let i = magnitude.trailing_zeros() as usize;
            q = (q * u128::from(RECIPROCAL[i])) >> 64;
            magnitude &= magnitude - 1;
        }
        return if tick > 0 { u128::MAX / q } else { q };
    }
    static UP: OnceLock<[N; 19]> = OnceLock::new();
    static DOWN: OnceLock<[N; 19]> = OnceLock::new();
    let (table, bits) = if tick > 0 {
        (UP.get_or_init(|| powers(10001, 10000, 96)), 96usize)
    } else {
        (DOWN.get_or_init(|| powers(10000, 10001, 64)), 64)
    };
    let mut q = N::one() << bits;
    while magnitude != 0 {
        q = (q * &table[magnitude.trailing_zeros() as usize]) >> bits;
        magnitude &= magnitude - 1;
    }
    (q >> (bits - 64)).try_into().unwrap()
}

pub(super) fn tick_at(ray: bool, p: u128) -> i32 {
    let mut tick = -443636;
    for bit in (0..20).rev() {
        let candidate = tick + (1 << bit);
        if candidate <= 443636 && price(ray, candidate) <= p {
            tick = candidate;
        }
    }
    tick
}

// dX = L * Q * |1/P' - 1/P| and dY = L * |P' - P| / Q.
// Debits round up, credits round down, including at exact exhaustion.
pub(super) fn deltas(left: bool, liquidity: u128, p: u128, target: u128) -> (N, N) {
    let change = N::from(liquidity) * p.abs_diff(target);
    let denom = N::from(p) * target;
    if left {
        (ceil(&change << 64usize, denom), change >> 64usize)
    } else {
        (
            ceil(change.clone(), N::one() << 64usize),
            (change << 64usize) / denom,
        )
    }
}

#[derive(Debug)]
pub(super) struct Step {
    pub paid: u64,
    pub out: u64,
    pub fee: u64,
    pub price: u128,
}

#[derive(Debug)]
pub(super) struct RawStep {
    pub input: u64,
    pub out: u64,
    pub fee: u64,
    pub price: u128,
}

fn overflow(ray: bool) -> xone_domain::Error {
    err(if ray {
        "RAYCLMM_ARITHMETIC"
    } else {
        "ORCA_ARITHMETIC"
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn step(
    ray: bool,
    left: bool,
    exact_in: bool,
    fee_on_input: bool,
    rate: u32,
    liquidity: u128,
    p: u128,
    target: u128,
    remaining: u64,
) -> Result<Step> {
    let r = raw_step(
        ray,
        left,
        exact_in,
        fee_on_input,
        rate,
        liquidity,
        p,
        target,
        remaining,
    )?;
    let paid = r
        .input
        .checked_add(if fee_on_input { r.fee } else { 0 })
        .ok_or_else(|| overflow(ray))?;
    Ok(Step {
        paid,
        out: r.out,
        fee: r.fee,
        price: r.price,
    })
}

// Raydium swap_math::compute_swap and Whirlpool token_math::get_next_sqrt_price.
// Solve the reserve equations directly in integers. The manager checks gross
// debit separately from the two u64 fields returned by its step function.
#[allow(clippy::too_many_arguments)]
pub(super) fn raw_step(
    ray: bool,
    left: bool,
    exact_in: bool,
    fee_on_input: bool,
    rate: u32,
    liquidity: u128,
    p: u128,
    target: u128,
    remaining: u64,
) -> Result<RawStep> {
    const D: u32 = 1_000_000;
    let fault = || overflow(ray);
    if rate >= D || p == 0 || target == 0 || (left && target > p) || (!left && target < p) {
        return Err(fault());
    }
    let gross = |n: &N| ceil(n * D, N::from(D - rate));
    let net = |n: &N| n * (D - rate) / D;
    let fixed = N::from(remaining);
    let budget = match (exact_in, fee_on_input) {
        (true, true) => net(&fixed),
        (false, false) => gross(&fixed),
        _ => fixed.clone(),
    };
    let (input, output) = deltas(left, liquidity, p, target);
    let fixed_x = left == exact_in;
    let shifted = |q: u128| (N::from(liquidity) * q.abs_diff(p)).bits() > 192;
    if budget.bits() > 64 || (!ray && fixed_x && shifted(target)) {
        return Err(fault());
    }
    let reached = (!ray || input.bits().max(output.bits()) <= 64)
        && &budget >= if exact_in { &input } else { &output };
    let next = if reached {
        target
    } else if budget.is_zero() {
        p
    } else {
        let add_or_remove = |x: N, v: N| {
            if exact_in {
                Ok(x + v)
            } else {
                x.checked_sub(&v).ok_or_else(fault)
            }
        };
        let q = if fixed_x {
            let lq = N::from(liquidity) << 64usize;
            let den = add_or_remove(lq.clone(), &budget * p)?;
            let num = lq * p;
            if den.is_zero() || (!ray && num.bits() > 256) {
                return Err(fault());
            }
            ceil(num, den)
        } else {
            if liquidity == 0 {
                return Err(fault());
            }
            add_or_remove(N::from(liquidity) * p, &budget << 64usize)? / liquidity
        };
        u128::try_from(q).map_err(|_| fault())?
    };
    if next < p.min(target) || next > p.max(target) || (!ray && shifted(next)) {
        return Err(fault());
    }
    let (mut input, raw_out) = if reached {
        (input, output)
    } else {
        deltas(left, liquidity, p, next)
    };
    if input.bits().max(raw_out.bits()) > 64 {
        return Err(fault());
    }
    let mut out = if fee_on_input {
        raw_out.clone()
    } else {
        net(&raw_out)
    };
    if !exact_in {
        out = out.min(fixed.clone());
    }
    let partial = exact_in && next != target;
    let charge = if fee_on_input {
        let debit = if partial { fixed } else { gross(&input) };
        debit.checked_sub(&input).ok_or_else(fault)?
    } else {
        if partial {
            input = fixed;
        }
        raw_out - &out
    };
    let narrow = |n: N| u64::try_from(n).map_err(|_| fault());
    Ok(RawStep {
        input: narrow(input)?,
        out: narrow(out)?,
        fee: narrow(charge)?,
        price: next,
    })
}

#[test]
fn pinned_tick_prices_and_inverse_boundaries() {
    for (ray, name, count, fields) in [
        (
            true,
            "rayclmm",
            2053,
            ["tick_below", "tick_from_price", "tick_above"],
        ),
        (
            false,
            "orca",
            1045,
            [
                "price_minus_one_inverse_tick",
                "inverse_tick",
                "price_plus_one_inverse_tick",
            ],
        ),
    ] {
        let path = format!(
            "{}/../../test/contracts/{name}-tickmath.json",
            env!("CARGO_MANIFEST_DIR")
        );
        let corpus: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let vectors = corpus["vectors"].as_array().unwrap();
        assert_eq!(vectors.len(), count);
        let lo = price(ray, -443636);
        let hi = price(ray, 443636) - u128::from(ray);
        for v in vectors {
            let t = v["tick"].as_i64().unwrap() as i32;
            let p = price(ray, t);
            assert_eq!(p.to_string(), v["sqrt_price_x64"]);
            for (key, q) in fields.into_iter().zip([p - 1, p, p + 1]) {
                let expected = v[key].as_i64();
                assert_eq!(
                    (lo..=hi).contains(&q).then(|| i64::from(tick_at(ray, q))),
                    expected,
                    "{name} {key} at {t}"
                );
            }
        }
        eprintln!("{name} tick vectors={count}");
    }
}
