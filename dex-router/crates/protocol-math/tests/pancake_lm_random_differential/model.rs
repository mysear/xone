//! Contract-side accounting. Only V3's curve steps and final curve are shared.
//! Sources relative to integration/tools/reference/pancake-v3-lm/projects:
//! PancakeV3Pool.swap, Oracle.{observeSingle,write}, Tick.cross,
//! PancakeV3LmPool.{accumulateReward,crossLmTick} and MasterChefV3.getLatestPeriodInfo.
//! Fourth-generation slot precedence follows pancake-v3-lm-bsc/README.md.
use super::*;
use xone_domain::pancake_lm::{PancakeLmTick, PancakeObservation};

fn uint(value: N, width: usize) -> Amount {
    Amount(value % (N::one() << width))
}

fn outside(total: &Amount, old: &Amount, width: usize) -> Amount {
    uint(&total.0 + (N::one() << width) - &old.0, width)
}

fn int56(n: I) -> String {
    let bias = I::one() << 55usize;
    let modulus = &bias * 2u32;
    (((n + &bias) % &modulus + &modulus) % modulus - bias).to_string()
}

fn observe(s: &PancakeLmState, now: u32) -> PancakeObservation {
    let head = &s.observations[s.observation_index as usize];
    let elapsed = now.wrapping_sub(head.block_timestamp);
    let area = head.tick_cumulative.parse::<I>().unwrap() + I::from(s.tick) * elapsed;
    let seconds = (N::from(elapsed) << 128usize) / s.core.liquidity.0.clone().max(N::one());
    PancakeObservation {
        tick_cumulative: int56(area),
        block_timestamp: now,
        seconds_per_liquidity_cumulative_x128: uint(
            &head.seconds_per_liquidity_cumulative_x128.0 + seconds,
            160,
        ),
        initialized: true,
    }
}

// Solidity FullMath reverts if the quotient would not fit in uint256. Each
// call floors separately, in particular before multiplying by elapsed time.
fn quotient(n: N, d: &N, error: &str) -> Result<N> {
    let x = n / d;
    if x.bits() <= 256 {
        Ok(x)
    } else {
        Err(err(error))
    }
}

fn reward(s: &mut PancakeLmState, now: u32) -> Result<()> {
    let chef = &s.master_chef;
    let rate = if chef.total_alloc_point.0.is_zero() {
        N::zero()
    } else {
        let product = &chef.pool_alloc_point.0 * &chef.latest_period_cake_per_second.0;
        if product.bits() > 256 {
            return Err(err("PANCAKE_LM_MASTER_CHEF_CHECKED_OVERFLOW"));
        }
        product / &chef.total_alloc_point.0
    };
    if rate != chef.view_reward_per_second.0 || chef.view_end_time != chef.latest_period_end_time {
        return Err(err("PANCAKE_LM_REWARD_VIEW_MISMATCH"));
    }
    if now <= s.lm.last_reward_timestamp {
        return Ok(());
    }
    let end = (&chef.latest_period_end_time.0 % (N::one() << 32usize))
        .to_u32()
        .unwrap();
    let lm = &mut s.lm;
    let seconds = if end > now {
        now - lm.last_reward_timestamp
    } else {
        end.saturating_sub(lm.last_reward_timestamp)
    };
    if seconds > 0 && !lm.liquidity.0.is_zero() {
        let per_second = quotient(
            rate << 128usize,
            &N::from(1_000_000_000_000u64),
            "PANCAKE_LM_REWARD_FULLMATH_WIDTH",
        )?;
        let accrued = quotient(
            per_second * seconds,
            &lm.liquidity.0,
            "PANCAKE_LM_REWARD_GROWTH_WIDTH",
        )?;
        lm.reward_growth_global = uint(&lm.reward_growth_global.0 + accrued, 256);
    }
    lm.last_reward_timestamp = now;
    Ok(())
}

// The first predecessor has no flags. Consult newer flags in descending
// order. The caller materializes the chosen slot only when it is crossed.
pub(super) fn source(b: &PancakeBscLmState, i: usize) -> usize {
    if b.flags[i].migrated {
        3
    } else {
        (1..=2)
            .rev()
            .find(|&g| b.predecessors[g].flags[i].migrated)
            .unwrap_or(0)
    }
}

pub(super) fn slot(p: &Pool, i: usize) -> &PancakeLmTick {
    if let Some(b) = &p.pancake_bsc_lm {
        let generation = source(b, i);
        if generation < 3 {
            return &b.predecessors[generation].ticks[i];
        }
    }
    &ledger(p).lm.ticks[i]
}

// Check the whole LM window, even on fixture requests that would exceed
// available V3 liquidity. Express every interval relative to the left edge.
fn valid_curve(p: &Pool) -> Result<()> {
    let s = ledger(p);
    let (mut low, mut high, mut active, mut running) = (I::zero(), I::zero(), I::zero(), I::zero());
    for (i, t) in s.core.ticks.iter().enumerate() {
        running += slot(p, i).liquidity_net.parse::<I>().unwrap();
        low = low.min(running.clone());
        high = high.max(running.clone());
        if t.tick <= s.tick {
            active.clone_from(&running);
        }
    }
    let offset = I::from(s.lm.liquidity.0.clone()) - active;
    if low + &offset < I::zero() || (high + offset).bits() > 128 {
        return Err(err("PANCAKE_LM_LIQUIDITY_CURVE"));
    }
    Ok(())
}

fn cross(parent: &Pool, next: &mut Pool, index: i32, zero: bool, obs: &PancakeObservation) {
    let i = ledger(parent)
        .ticks
        .binary_search_by_key(&index, |t| t.tick)
        .unwrap();
    if let Some(bsc) = &mut next.pancake_bsc_lm {
        bsc.ledger.lm.ticks[i] = slot(parent, i).clone();
        bsc.flags[i].migrated = true;
    }
    let s = ledger_mut(next);
    let lm = &mut s.lm.ticks[i];
    if !lm.liquidity_gross.0.is_zero() {
        lm.reward_growth_outside =
            outside(&s.lm.reward_growth_global, &lm.reward_growth_outside, 256);
        let net = lm.liquidity_net.parse::<I>().unwrap();
        let liquidity = I::from(s.lm.liquidity.0.clone()) + if zero { -net } else { net };
        s.lm.liquidity = Amount(liquidity.to_biguint().unwrap());
    }
    let tick = &mut s.ticks[i];
    tick.fee_growth_outside0 = outside(&s.fee_growth_global0, &tick.fee_growth_outside0, 256);
    tick.fee_growth_outside1 = outside(&s.fee_growth_global1, &tick.fee_growth_outside1, 256);
    tick.seconds_per_liquidity_outside_x128 = outside(
        &obs.seconds_per_liquidity_cumulative_x128,
        &tick.seconds_per_liquidity_outside_x128,
        160,
    );
    tick.tick_cumulative_outside = int56(
        obs.tick_cumulative.parse::<I>().unwrap()
            - tick.tick_cumulative_outside.parse::<I>().unwrap(),
    );
    tick.seconds_outside = obs.block_timestamp.wrapping_sub(tick.seconds_outside);
}

pub(super) fn reference(p: &Pool, amount: &Amount, zero: bool, out: bool) -> Result<Swap> {
    valid_curve(p)?;
    let start = ledger(p);
    let mut thin = p.clone();
    thin.pancake_bsc_lm = None;
    thin.pancake_lm = None;
    thin.protocol = "pancake-v3".into();
    thin.adapter_version = "pancake-v3/core-1".into();
    thin.v3 = Some(start.core.clone());
    let (curve, steps) = if out {
        v3::quote_exact_out_with_trace(&thin, amount, zero)?
    } else {
        v3::quote_exact_in_with_trace(&thin, amount, zero)?
    };
    let mut next = p.clone();
    let now = start.timestamp as u32;
    reward(ledger_mut(&mut next), now)?;
    let obs = observe(start, now);
    let rate = (start.fee_protocol >> if zero { 0 } else { 16 }) % 65536;
    for step in steps {
        let s = ledger_mut(&mut next);
        let (counter, growth) = if zero {
            (&mut s.protocol_fees0, &mut s.fee_growth_global0)
        } else {
            (&mut s.protocol_fees1, &mut s.fee_growth_global1)
        };
        let product = &step.fee_amount * rate;
        if product.bits() > 256 {
            return Err(err("PANCAKE_LM_PROTOCOL_MULTIPLICATION_OVERFLOW"));
        }
        let cut = product / 10_000u32;
        // Immediate storage addition modulo 2^128 is equivalent to accruing a
        // uint128 subtotal and then adding that subtotal to protocolFees.
        *counter = uint(&counter.0 + &cut, 128);
        if !step.liquidity.is_zero() {
            let delta = quotient(
                (step.fee_amount - cut) << 128usize,
                &step.liquidity,
                "PANCAKE_LM_FEE_GROWTH_WIDTH",
            )?;
            *growth = uint(&growth.0 + delta, 256);
        }
        if let Some(index) = step.crossed_tick {
            cross(p, &mut next, index, zero, &obs);
        }
    }

    let s = ledger_mut(&mut next);
    s.core = curve.next_pool.into_data().v3.unwrap();
    s.tick = s.core.tick;
    if s.tick != start.tick
        && now != start.observations[start.observation_index as usize].block_timestamp
    {
        let next_index = start.observation_index + 1;
        if next_index == start.observation_cardinality {
            s.observation_cardinality = start.observation_cardinality_next;
        }
        s.observation_index = next_index % s.observation_cardinality;
        s.observations[s.observation_index as usize] = obs;
    }
    let (paid, received, reserved) = if zero {
        (&mut s.raw_balance0, &mut s.raw_balance1, &s.protocol_fees1)
    } else {
        (&mut s.raw_balance1, &mut s.raw_balance0, &s.protocol_fees0)
    };
    if received.0 < curve.amount_out.0 {
        return Err(err("PANCAKE_LM_RAW_BALANCE"));
    }
    received.0 -= &curve.amount_out.0;
    paid.0 += &curve.consumed_in.0;
    if paid.0.bits() > 256 {
        return Err(err("AMOUNT_OVERFLOW"));
    }
    if received.0 < reserved.0 {
        return Err(err("PANCAKE_LM_PROTOCOL_RAW_BALANCE"));
    }
    s.derived = true;
    Ok(Swap {
        amount_out: if out {
            amount.clone()
        } else {
            curve.amount_out
        },
        consumed_in: if out {
            curve.consumed_in
        } else {
            amount.clone()
        },
        remaining_in: Amount::default(),
        next_pool: next,
    })
}
