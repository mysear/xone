//! Independent Q128 and signed-delta model. The multi-bin types below are
//! records for the Solidity traces. No pricing, validation or amount helpers
//! from the implementation participate in the reference calculation.
use num_bigint::{BigInt, BigUint};
use num_traits::{One, Zero};
use xone_domain::{
    infinity_bin::{InfinityBinEntry, InfinityBinState},
    Amount, Pool,
};
use xone_protocol_math::{
    infinity_bin_multi::{BinFill, BinReserves, MultiBinState, MultiBinSwap},
    Swap,
};

type Result<T> = std::result::Result<T, &'static str>;
const PPM: u32 = 1_000_000;

// singleton-advanced/InfinityManagerSettlement.sol::beforeSwap, before and
// afterSwapDelta. The override is per swap and never changes slot0.lpFee.
const OVERRIDE: u32 = 17_000;
const SPECIFIED: u32 = 7;
const UNSPECIFIED: u32 = 11;

#[derive(Debug)]
pub struct Outcome {
    pub swap: Swap,
    pub steps: u32,
    pub filled: u32,
    pub protocol: BigUint,
    pub fee: u32,
    pub fills: Vec<BinFill>,
}

// PriceHelper.getPriceFromId / Uint128x128Math.pow. Square the reciprocal
// (bounded by 2^128) and floor after *each* product. The positive exponent
// path takes one more reciprocal using uint256.max, not 2^256.
pub fn price(id: u32, step: u16) -> Result<BigUint> {
    let unity = BigUint::one() << 128usize;
    let max = &unity * &unity - 1u8;
    let center = 1 << 23;
    let mut exponent = id.abs_diff(center);
    if exponent >= 1 << 20 {
        return Err("INFINITY_BIN_PRICE_RANGE");
    }
    let base = &unity * (10_000 + u32::from(step)) / 10_000u32;
    let mut power = &max / base;
    let mut result = unity;
    while exponent != 0 {
        if exponent % 2 == 1 {
            result = (result * &power) >> 128usize;
        }
        exponent >>= 1;
        power = (&power * &power) >> 128usize;
    }
    if result.is_zero() {
        return Err("INFINITY_BIN_PRICE_RANGE");
    }
    Ok(if id > center { max / result } else { result })
}

fn ceil(n: BigUint, d: &BigUint) -> BigUint {
    // Only called with a strictly positive target or fully funded reserve.
    (n - 1u8) / d + 1u8
}

// InfinityBinMultiReference.sol::fill and infinity-bin-exact-out/Reference.sol
// call getAmountsOut and getAmountsIn respectively. Express both through the
// gross amount required to buy a target. Complementary floors avoid subtracting
// a separately rounded fee until after net and gross are known.
fn trade(
    state: &MultiBinState,
    id: u32,
    remaining: &BigUint,
    left: bool,
    exact_out: bool,
    bin: &mut BinReserves,
    rates: (u32, u32),
) -> Result<Option<BinFill>> {
    let (input, output) = if left {
        (&mut bin.reserve0.0, &mut bin.reserve1.0)
    } else {
        (&mut bin.reserve1.0, &mut bin.reserve0.0)
    };
    if output.is_zero() {
        return Ok(None);
    }
    let (keep, protocol) = rates;
    let price = price(id, state.bin_step)?;
    let unity = BigUint::one() << 128usize;
    let (numerator, denominator) = if left {
        (&price, &unity)
    } else {
        (&unity, &price)
    };
    let mut bought = if exact_out {
        remaining.min(output).clone()
    } else {
        output.clone()
    };
    let mut net = ceil(&bought * denominator, numerator);
    let mut gross = ceil(&net * PPM, &BigUint::from(keep));
    // The packed cap must fit before clipping even a tiny exact input.
    if gross.bits() > 128 {
        return Err("INFINITY_BIN_AMOUNT_WIDTH");
    }
    if !exact_out && remaining < &gross {
        gross = remaining.clone();
        net = &gross * keep / PPM;
        bought = &net * numerator / denominator;
    }
    let fee = &gross - net;
    let to_protocol = if protocol == 0 {
        BigUint::zero()
    } else {
        &fee * protocol / (PPM - keep)
    };
    *input += &gross - &to_protocol;
    *output -= &bought;
    if input.bits() > 128 {
        return Err("INFINITY_BIN_RESERVE_OVERFLOW");
    }
    let liquidity = &bin.reserve0.0 * &price + &bin.reserve1.0 * &unity;
    if liquidity.bits() > 256 {
        return Err("INFINITY_BIN_LIQUIDITY_OVERFLOW");
    }
    // BinHelper.getLiquidity and BinPool's per-bin MAX_LIQUIDITY_PER_BIN.
    if liquidity > ((&unity * &unity - 1u8) / 1_774_544u32) {
        return Err("INFINITY_BIN_MAX_LIQUIDITY");
    }
    Ok(Some(BinFill {
        id,
        amount_in: Amount(gross),
        amount_out: Amount(bought),
        total_fee: Amount(fee),
        protocol_amount: Amount(to_protocol),
        price_x128: Amount(price),
    }))
}

pub fn core(
    state: &MultiBinState,
    detached: Option<&BinReserves>,
    amount: &BigUint,
    left: bool,
    exact_out: bool,
) -> Result<MultiBinSwap> {
    if amount.is_zero() || amount.bits() > 127 {
        return Err("INFINITY_BIN_INPUT");
    }
    let protocol = if left {
        state.protocol_fee0
    } else {
        state.protocol_fee1
    };
    let retained = u64::from(PPM - protocol) * u64::from(PPM - state.lp_fee) / u64::from(PPM);
    let keep = u32::try_from(retained).unwrap();
    let mut next = state.clone();
    let mut ghost = detached.cloned();
    // TreeMath visits the active slot even if absent, then only strict
    // predecessors/successors. A visit to an empty slot costs a full step.
    let mut path: Vec<_> = state
        .bins
        .keys()
        .copied()
        .filter(|&id| {
            if left {
                id < state.active_id
            } else {
                id > state.active_id
            }
        })
        .collect();
    if left {
        path.reverse();
    }
    let mut fills = Vec::new();
    let (mut paid, mut received, mut fees) = (BigUint::zero(), BigUint::zero(), BigUint::zero());
    for (index, id) in std::iter::once(state.active_id).chain(path).enumerate() {
        let steps = u32::try_from(index + 1).unwrap();
        if steps > state.max_steps {
            return Err("INFINITY_BIN_STEP_BUDGET");
        }
        let remaining = amount - if exact_out { &received } else { &paid };
        let slot = if index == 0 && ghost.is_some() {
            ghost.as_mut()
        } else {
            next.bins.get_mut(&id)
        };
        if let Some(bin) = slot {
            if let Some(fill) = trade(
                state,
                id,
                &remaining,
                left,
                exact_out,
                bin,
                (keep, protocol),
            )? {
                paid += &fill.amount_in.0;
                received += &fill.amount_out.0;
                fees += &fill.protocol_amount.0;
                if received.bits() > 128 || fees.bits() > 128 {
                    return Err("INFINITY_BIN_AMOUNT_WIDTH");
                }
                fills.push(fill);
            }
        }
        let specified = if exact_out { &received } else { &paid };
        if specified == amount {
            if received.is_zero() {
                return Err("INFINITY_BIN_ZERO_OUTPUT");
            }
            if paid.bits() > 127 || received.bits() > 127 {
                return Err("INFINITY_BIN_OUTPUT_WIDTH");
            }
            next.active_id = id;
            return Ok(MultiBinSwap {
                amount_out: Amount(received),
                consumed_in: Amount(paid),
                remaining_in: Amount::default(),
                protocol_amount: Amount(fees),
                swap_fee: PPM - keep,
                steps,
                bin_fills: fills,
                next_state: next,
                detached_active: if index == 0 { ghost } else { None },
            });
        }
    }
    Err("INFINITY_BIN_OUT_OF_LIQUIDITY")
}

fn reserves(b: &InfinityBinEntry) -> BinReserves {
    BinReserves {
        reserve0: b.reserve0.clone(),
        reserve1: b.reserve1.clone(),
    }
}

fn book(s: &InfinityBinState) -> MultiBinState {
    MultiBinState {
        active_id: s.active_id,
        bin_step: u16::try_from(s.bin_step).unwrap(),
        lp_fee: if s.hook_model.is_empty() {
            s.lp_fee
        } else {
            OVERRIDE
        },
        protocol_fee0: s.protocol_fee0,
        protocol_fee1: s.protocol_fee1,
        max_steps: s.max_steps,
        tree_min_id: 0,
        tree_max_id: 0xffffff,
        bins: s.bins.iter().map(|b| (b.id, reserves(b))).collect(),
    }
}

// For the bounded, fully drainable generator. Exact input capacity is the
// cost of buying *all* reachable output, including every per-bin ceiling.
pub fn capacity(pool: &Pool, left: bool, exact_out: bool) -> BigUint {
    let s = pool.infinity_bin.as_ref().unwrap();
    let output: BigUint = s
        .bins
        .iter()
        .chain(&s.detached_active)
        .filter(|b| {
            if left {
                b.id <= s.active_id
            } else {
                b.id >= s.active_id
            }
        })
        .map(|b| if left { &b.reserve1.0 } else { &b.reserve0.0 })
        .sum();
    let delta = if s.hook_model.is_empty() {
        0
    } else {
        SPECIFIED
    };
    if exact_out {
        output - delta
    } else {
        let detached = s.detached_active.as_ref().map(reserves);
        core(&book(s), detached.as_ref(), &output, left, true)
            .unwrap()
            .consumed_in
            .0
            + delta
    }
}

pub fn quote(pool: &Pool, amount: &BigUint, left: bool, exact_out: bool) -> Result<Outcome> {
    let s = pool
        .infinity_bin
        .as_ref()
        .ok_or("INFINITY_BIN_STATE_REQUIRED")?;
    let hooked = !s.hook_model.is_empty();
    let limit = BigUint::one() << 127usize;
    let mut specified = BigInt::from(amount.clone());
    if !exact_out {
        if hooked && amount > &limit {
            return Err("INFINITY_BIN_INT128_RANGE");
        }
        specified = -specified;
    } else if amount.is_zero() {
        return Err("INFINITY_BIN_INPUT");
    }
    if hooked {
        specified += SPECIFIED;
        if specified.bits() > 256 {
            return Err("AMOUNT_OVERFLOW");
        }
        if !exact_out && specified >= BigInt::zero() {
            return Err("SINGLETON_HOOK_INPUT_TOO_SMALL");
        }
    }
    let detached = s.detached_active.as_ref().map(reserves);
    let q = core(
        &book(s),
        detached.as_ref(),
        specified.magnitude(),
        left,
        exact_out,
    )?;
    let mut next_pool = pool.clone();
    let next = next_pool.infinity_bin.as_mut().unwrap();
    next.active_id = q.next_state.active_id;
    for entry in &mut next.bins {
        let updated = &q.next_state.bins[&entry.id];
        entry.reserve0 = updated.reserve0.clone();
        entry.reserve1 = updated.reserve1.clone();
    }
    // infinity-bin-detached/README.md: burn leaves MINIMUM_SHARE = 1000
    // at the same id. Swap only changes reserves. After crossing, raw storage
    // persists but is neither the active slot nor a member of the tree.
    next.detached_active = q.detached_active.map(|updated| InfinityBinEntry {
        reserve0: updated.reserve0,
        reserve1: updated.reserve1,
        ..s.detached_active.clone().unwrap()
    });

    // InfinityManagerSettlement.sol::run checks appAfter + poolDelta ==
    // appBefore. Only the caller's deltas include the hook's two takes.
    let (cash_in, cash_out, fees) = if left {
        (
            &mut next.app_reserve0.0,
            &mut next.app_reserve1.0,
            &mut next.protocol_fees0.0,
        )
    } else {
        (
            &mut next.app_reserve1.0,
            &mut next.app_reserve0.0,
            &mut next.protocol_fees1.0,
        )
    };
    *cash_in += &q.consumed_in.0;
    if cash_in.bits() > 256 {
        return Err("AMOUNT_OVERFLOW");
    }
    if *cash_out < q.amount_out.0 {
        return Err("INFINITY_BIN_APP_RESERVE_UNDERFLOW");
    }
    *cash_out -= &q.amount_out.0;
    *fees = (&*fees + &q.protocol_amount.0) & ((BigUint::one() << 256usize) - 1u8);
    let mut paid = q.consumed_in.0;
    let mut received = q.amount_out.0;
    if hooked {
        let (debit, credit) = if exact_out {
            (UNSPECIFIED, SPECIFIED)
        } else {
            (SPECIFIED, UNSPECIFIED)
        };
        paid += debit;
        if paid > limit {
            return Err("INFINITY_BIN_INT128_RANGE");
        }
        if received <= BigUint::from(credit) {
            return Err("SINGLETON_HOOK_OUTPUT_TOO_SMALL");
        }
        received -= credit;
    }
    Ok(Outcome {
        swap: Swap {
            consumed_in: Amount(paid),
            amount_out: Amount(received),
            remaining_in: Amount::default(),
            next_pool,
        },
        steps: q.steps,
        filled: q
            .bin_fills
            .iter()
            .filter(|f| !f.amount_out.0.is_zero())
            .count()
            .try_into()
            .unwrap(),
        protocol: q.protocol_amount.0,
        fee: q.swap_fee,
        fills: q.bin_fills,
    })
}
