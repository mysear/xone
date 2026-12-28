//! Raydium 6d7a0f82. The native reward oracle in
//! integration/tools/reference/solana-advanced/raydium-clmm calls
//! PoolState::update_reward_infos and TickState::cross. Settlement vectors
//! come from integration/tools/ci/rayclmm-reward-execution-bank.py.
use super::{amount, ceil, Rng};
use num_bigint::BigUint as N;
use serde_json::Value;
use xone_domain::{
    raydium_clmm::{
        RaydiumCLMMRewardInfo as Reward, RaydiumCLMMState as State, RaydiumCLMMTick as Tick,
    },
    Amount, Pool,
};
use xone_protocol_math::raydium_clmm::position::{
    self, Position, PositionAccrual as Entry, Settlement,
};

type Check<T> = Result<T, &'static str>;
const EMPTY: &str = "11111111111111111111111111111111";
const Q: u128 = 1 << 64;

fn reward_shape(s: &State) -> Check<()> {
    if !matches!(s.reward_infos.len(), 0 | 3) {
        return Err("RAYCLMM_REWARD_COUNT");
    }
    for r in &s.reward_infos {
        for key in [&r.token_mint, &r.token_vault, &r.authority] {
            if key != EMPTY && bs58::decode(key).into_vec().map(|v| v.len()) != Ok(32) {
                return Err("SOLANA_PUBKEY_IDENTITY");
            }
        }
        if r.emissions_per_second_x64
            .0
            .bits()
            .max(r.reward_growth_global_x64.0.bits())
            > 128
        {
            return Err("RAYCLMM_U128_WIDTH");
        }
        if r.token_mint == EMPTY {
            if r.reward_state != 0
                || r.open_time
                    | r.end_time
                    | r.last_update_time
                    | r.reward_total_emitted
                    | r.reward_claimed
                    != 0
                || r.emissions_per_second_x64 != Amount::zero()
                || r.reward_growth_global_x64 != Amount::zero()
                || r.token_vault != EMPTY
            {
                return Err("RAYCLMM_UNINITIALIZED_REWARD");
            }
        } else if !(1..=3).contains(&r.reward_state)
            || r.token_vault == EMPTY
            || r.end_time <= r.open_time
            || !(r.open_time..=r.end_time).contains(&r.last_update_time)
            || (s.bank_unix_timestamp >= r.open_time && r.last_update_time > s.bank_unix_timestamp)
            || r.reward_total_emitted < r.reward_claimed
        {
            return Err("RAYCLMM_REWARD_PARAMETERS");
        }
    }
    for tick in s.tick_arrays.iter().flat_map(|a| &a.ticks) {
        if tick.reward_growths_outside.len() != s.reward_infos.len() {
            return Err("RAYCLMM_REWARD_TICK_WIDTH");
        }
        for (r, outside) in s.reward_infos.iter().zip(&tick.reward_growths_outside) {
            if outside.0.bits() > 128 {
                return Err("RAYCLMM_U128_WIDTH");
            }
            if r.token_mint == EMPTY && outside != &Amount::zero() {
                return Err("RAYCLMM_UNINITIALIZED_REWARD_GROWTH");
            }
        }
    }
    Ok(())
}

// Work in Q64 token units throughout. If supply runs out, only the
// fractional-token budget actually backed by remaining atoms may accrue.
pub(super) fn update_rewards(s: &mut State) -> Check<()> {
    reward_shape(s)?;
    if s.liquidity.0.bits() > 128 {
        return Err("RAYCLMM_ARITHMETIC");
    }
    let now = s.bank_unix_timestamp;
    for r in s
        .reward_infos
        .iter_mut()
        .filter(|r| r.token_mint != EMPTY && now > r.open_time && r.reward_total_emitted < u64::MAX)
    {
        let end = now.min(r.end_time);
        let dt = end - r.last_update_time;
        if dt > 0 && s.liquidity != Amount::zero() {
            let product = &r.emissions_per_second_x64.0 * dt;
            let emitted = ceil(product.clone(), N::from(Q));
            let remaining = u64::MAX - r.reward_total_emitted;
            let (tokens, growth) = if emitted <= N::from(remaining) {
                (u64::try_from(emitted).unwrap(), product / &s.liquidity.0)
            } else {
                (remaining, (N::from(remaining) << 64usize) / &s.liquidity.0)
            };
            r.reward_total_emitted += tokens;
            r.reward_growth_global_x64.0 =
                (&r.reward_growth_global_x64.0 + growth) % (N::from(Q) << 64usize);
        }
        if dt > 0 || s.liquidity == Amount::zero() {
            r.reward_state = if end < r.end_time { 2 } else { 3 };
            r.last_update_time = end;
        }
    }
    s.recent_epoch = s.bank_epoch;
    Ok(())
}

fn word(x: &Amount) -> Check<u128> {
    u128::try_from(&x.0).map_err(|_| "RAYCLMM_ARITHMETIC")
}

pub(super) fn cross_reward_growths(rewards: &[Reward], outside: &mut [Amount]) -> Check<()> {
    if rewards.len() != outside.len() {
        return Err("RAYCLMM_REWARD_TICK_WIDTH");
    }
    for (r, x) in rewards.iter().zip(outside) {
        if r.token_mint != EMPTY {
            let modulus = N::from(Q) << 64usize;
            *x = amount((&modulus + word(&r.reward_growth_global_x64)? - word(x)?) % modulus);
        }
    }
    Ok(())
}

fn empty() -> Reward {
    Reward {
        reward_state: 0,
        open_time: 0,
        end_time: 0,
        last_update_time: 0,
        emissions_per_second_x64: Amount::zero(),
        reward_total_emitted: 0,
        reward_claimed: 0,
        token_mint: EMPTY.into(),
        token_vault: EMPTY.into(),
        authority: EMPTY.into(),
        reward_growth_global_x64: Amount::zero(),
    }
}

fn key(rng: &mut Rng) -> String {
    let bytes = [rng.next(), rng.next(), rng.next(), rng.next()].map(u64::to_le_bytes);
    bs58::encode(bytes.concat()).into_string()
}

fn reward(now: u64, rng: &mut Rng) -> Reward {
    let (open, end) = match rng.range(0, 5) {
        0 => (
            now + rng.log(1, 1 << 30),
            now + (1 << 31) + rng.next() % (1 << 30),
        ),
        1 => (now, now + rng.log(1, 1 << 31)),
        2 | 3 => (rng.log(0, now - 1), now + rng.log(1, 1 << 31)),
        _ => {
            let end = rng.log(1, now);
            (rng.log(0, end - 1), end)
        }
    };
    let last = rng.log(open, end.min(now).max(open));
    let emitted = rng.log(0, u64::MAX);
    Reward {
        reward_state: if last == open {
            1
        } else if last == end {
            3
        } else {
            2
        },
        open_time: open,
        end_time: end,
        last_update_time: last,
        emissions_per_second_x64: amount(rng.wide()),
        reward_total_emitted: emitted,
        reward_claimed: rng.log(0, emitted),
        token_mint: key(rng),
        token_vault: key(rng),
        authority: key(rng),
        reward_growth_global_x64: amount(rng.wide()),
    }
}

// A position below or above the current tick accrues only the difference
// between the two outside counters. Inside the interval remove both sides.
fn growths(s: &State, low: &Tick, high: &Tick) -> Check<[u128; 5]> {
    let inside = |g: &Amount, x: &Amount, y: &Amount| -> Check<u128> {
        let (g, x, y) = (word(g)?, word(x)?, word(y)?);
        let modulus = N::from(Q) << 64usize;
        let v = if s.tick_current < low.tick {
            &modulus + x - y
        } else if s.tick_current >= high.tick {
            &modulus + y - x
        } else {
            &modulus * 2u32 + g - x - y
        };
        Ok(u128::try_from(v % modulus).unwrap())
    };
    let mut values = [0; 5];
    values[0] = inside(
        &s.fee_growth_global0,
        &low.fee_growth_outside0,
        &high.fee_growth_outside0,
    )?;
    values[1] = inside(
        &s.fee_growth_global1,
        &low.fee_growth_outside1,
        &high.fee_growth_outside1,
    )?;
    for (i, r) in s.reward_infos.iter().enumerate() {
        if r.token_mint != EMPTY {
            values[i + 2] = inside(
                &r.reward_growth_global_x64,
                &low.reward_growths_outside[i],
                &high.reward_growths_outside[i],
            )?;
        }
    }
    Ok(values)
}

struct Case {
    pool: Pool,
    position: Position,
    balances: [u64; 3],
    status: u8,
}

impl Case {
    fn state(&self) -> &State {
        self.pool.raydium_clmm.as_ref().unwrap()
    }

    fn bounds(&self) -> (&Tick, &Tick) {
        let arrays = &self.state().tick_arrays;
        let low = arrays
            .iter()
            .flat_map(|a| &a.ticks)
            .find(|t| t.tick == self.position.lower_tick)
            .unwrap();
        let high = arrays
            .iter()
            .flat_map(|a| &a.ticks)
            .find(|t| t.tick == self.position.upper_tick)
            .unwrap();
        (low, high)
    }

    fn model(&self) -> Check<Settlement> {
        let (low, high) = self.bounds();
        let mut next_position = self.position.clone();
        let mut next_pool = self.state().clone();
        let mut fees = [0; 2];
        let mut rewards = [0; 3];
        let update = self.status & 2 == 0;
        let pay_fees = self.status & 4 == 0;
        let pay_rewards = self.status & 8 == 0;
        if !(update || pay_fees || pay_rewards) {
            return Err("RAYCLMM_POSITION_NOT_APPROVED");
        }
        let liquidity = next_position.liquidity;
        if (low.tick, high.tick) != (next_position.lower_tick, next_position.upper_tick)
            || low.tick >= high.tick
            || next_pool.reward_infos.len() != 3
            || [low, high].iter().any(|t| {
                t.liquidity_gross.0 < N::from(liquidity) || t.reward_growths_outside.len() != 3
            })
        {
            return Err("RAYCLMM_POSITION_TICKS");
        }
        if update {
            update_rewards(&mut next_pool)?;
            let checkpoints = growths(&next_pool, low, high)?;
            for (i, entry) in next_position
                .fees
                .iter_mut()
                .chain(&mut next_position.rewards)
                .enumerate()
            {
                let delta = checkpoints[i].wrapping_sub(entry.growth_inside_last_x64);
                let earned = N::from(delta) * liquidity / Q;
                // PersonalPositionState records sub-u64::MAX changes only.
                // A failed u128 quotient is fatal only for the fee counters.
                if earned.bits() > 128 && i < 2 {
                    return Err("RAYCLMM_POSITION_FEE_OVERFLOW");
                }
                if earned < N::from(u64::MAX) {
                    entry.owed = u64::try_from(earned + entry.owed)
                        .map_err(|_| "RAYCLMM_POSITION_OWED_OVERFLOW")?;
                }
                entry.growth_inside_last_x64 = checkpoints[i];
            }
            next_position.recent_epoch = next_pool.bank_epoch;
        }
        if pay_fees {
            for i in 0..2 {
                fees[i] = next_position.fees[i].owed;
                next_position.fees[i].owed = 0;
            }
        }
        if pay_rewards {
            for (i, r) in next_pool.reward_infos.iter_mut().enumerate() {
                let owed = &mut next_position.rewards[i].owed;
                if r.token_mint != EMPTY {
                    if *owed > r.reward_total_emitted.saturating_sub(r.reward_claimed) {
                        return Err("RAYCLMM_POSITION_REWARD_LEDGER");
                    }
                    rewards[i] = self.balances[i].min(*owed);
                    *owed -= rewards[i];
                    r.reward_claimed += rewards[i];
                }
            }
        }
        Ok(Settlement {
            fees,
            rewards,
            next_position,
            next_pool,
        })
    }
}

fn error_code(e: xone_domain::Error) -> String {
    e.0
}

fn settlement_fixture(status: u8, rng: &mut Rng) -> Case {
    let mut pool: Pool = serde_json::from_str(include_str!(
        "../../../../test/contracts/solana-advanced/raydium-clmm-rewards.json"
    ))
    .ok()
    .and_then(|v: Value| serde_json::from_value(v["base_pool"].clone()).ok())
    .unwrap();
    let state = pool.raydium_clmm.as_mut().unwrap();
    state.bank_unix_timestamp = state.bank_unix_timestamp + rng.range(0, 50);
    let position = Position {
        liquidity: 100,
        lower_tick: -20,
        upper_tick: 60,
        fees: [
            Entry {
                growth_inside_last_x64: rng.range(0, 20) as u128,
                owed: rng.range(0, 10),
            },
            Entry {
                growth_inside_last_x64: rng.range(0, 20) as u128,
                owed: rng.range(0, 10),
            },
        ],
        rewards: [
            Entry {
                growth_inside_last_x64: rng.range(0, 20) as u128,
                owed: rng.range(0, 10),
            },
            Entry {
                growth_inside_last_x64: rng.range(0, 20) as u128,
                owed: rng.range(0, 10),
            },
            Entry {
                growth_inside_last_x64: 0,
                owed: 0,
            },
        ],
        recent_epoch: state.bank_epoch,
    };
    Case {
        pool,
        position,
        balances: [rng.range(0, 500), rng.range(0, 500), 0],
        status,
    }
}

#[test]
fn raydium_reward_kernels_match_all_reference_cases() {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../test/contracts/solana-advanced/raydium-clmm-rewards.json"
    ))
    .unwrap();
    let kernels = corpus["kernels"].as_array().unwrap();
    assert_eq!(kernels.len(), 13, "reference kernel case count changed");
    for case in kernels {
        let mut state: State =
            serde_json::from_value(case["pool"]["raydium_clmm"].clone()).unwrap();
        let mut outside: Vec<Amount> = serde_json::from_value(case["outside"].clone()).unwrap();
        let actual = update_rewards(&mut state)
            .and_then(|_| cross_reward_growths(&state.reward_infos, &mut outside));
        if case["expected"]
            .get("reverted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            assert!(actual.is_err(), "{} unexpectedly succeeded", case["name"]);
        } else {
            actual.unwrap_or_else(|e| panic!("{}: {e}", case["name"]));
            let got_rewards: Value = serde_json::to_value(state.reward_infos).unwrap();
            assert_eq!(
                got_rewards, case["expected"]["reward_infos"],
                "{} rewards",
                case["name"]
            );
            assert_eq!(
                serde_json::to_value(outside).unwrap(),
                case["expected"]["outside"],
                "{} crossing",
                case["name"]
            );
        }
    }
}

#[test]
fn raydium_reward_lifecycle_random_one_to_three_slots() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../../test/contracts/solana-advanced/raydium-clmm-rewards.json"
    ))
    .unwrap();
    let base: Pool = serde_json::from_value(fixture["base_pool"].clone()).unwrap();
    let mut rng = Rng(0x44c1_9d72);
    let mut counts = [[0usize; 3]; 3];
    for active in 1..=3 {
        for lifecycle in 0..3 {
            while counts[active - 1][lifecycle] < 50 {
                let mut pool = base.clone();
                let state = pool.raydium_clmm.as_mut().unwrap();
                let now = 1_800_000_000 + rng.range(0, 100_000);
                state.bank_unix_timestamp = now;
                state.bank_slot += rng.range(0, 10_000);
                state.liquidity = amount(rng.log(1_000_000_000, 1_000_000_000_000));
                for (i, slot) in state.reward_infos.iter_mut().enumerate() {
                    if i >= active {
                        *slot = empty();
                    } else {
                        *slot = reward(now, &mut rng);
                        match lifecycle {
                            0 => {
                                slot.open_time = now + rng.range(1, 10_000);
                                slot.end_time = slot.open_time + rng.range(1, 10_000);
                                slot.last_update_time = slot.open_time;
                                slot.reward_state = 1;
                            }
                            1 => {
                                slot.open_time = now.saturating_sub(rng.range(1, 10_000));
                                slot.end_time = now + rng.range(1, 10_000);
                                slot.last_update_time = rng.range(slot.open_time, now);
                                slot.reward_state = 2;
                            }
                            _ => {
                                slot.open_time = now.saturating_sub(rng.range(2, 10_000));
                                slot.end_time = now.saturating_sub(1);
                                slot.last_update_time = rng.range(slot.open_time, slot.end_time);
                                slot.reward_state = 3;
                            }
                        }
                        slot.reward_total_emitted = rng.range(0, 1_000_000_000);
                        slot.reward_claimed = rng.range(0, slot.reward_total_emitted);
                        slot.emissions_per_second_x64 = amount(rng.wide());
                        slot.reward_growth_global_x64 = amount(rng.wide());
                    }
                }
                for tick in state.tick_arrays.iter_mut().flat_map(|a| &mut a.ticks) {
                    for (i, outside) in tick.reward_growths_outside.iter_mut().enumerate() {
                        *outside = if i < active {
                            amount(rng.wide())
                        } else {
                            Amount::zero()
                        };
                    }
                }
                let mut expected = state.clone();
                update_rewards(&mut expected).unwrap();
                pool.validate().unwrap();
                let mut actual = pool.raydium_clmm.clone().unwrap();
                xone_protocol_math::raydium_clmm::update_rewards(&mut actual).unwrap();
                assert_eq!(actual.reward_infos, expected.reward_infos);
                assert_eq!(actual.recent_epoch, expected.recent_epoch);
                counts[active - 1][lifecycle] += 1;
            }
        }
    }
    eprintln!("Ray reward lifecycle counts [1..3 slots] x [before/active/ended]={counts:?}");
    assert!(counts.iter().flatten().all(|n| *n >= 50));
}

#[test]
fn raydium_position_settlement_matches_independent_model() {
    let mut rng = Rng(0x91e10da5);
    let mut counts = [0usize; 4];
    for i in 0..200 {
        let status = match i % 4 {
            0 => 0,
            1 => 2,
            2 => 4,
            _ => 8,
        };
        let c = settlement_fixture(status, &mut rng);
        let (low, high) = c.bounds();
        let expected = c.model().map_err(str::to_owned);
        let actual = position::settle(c.state(), &c.position, low, high, status, c.balances)
            .map_err(error_code);
        match (expected, actual) {
            (Ok(exp), Ok(got)) => {
                assert_eq!(exp.fees, got.fees, "case {i} fees");
                assert_eq!(exp.rewards, got.rewards, "case {i} rewards");
                assert_eq!(exp.next_position, got.next_position, "case {i} position");
                assert_eq!(exp.next_pool, got.next_pool, "case {i} pool");
                counts[match status {
                    0 => 0,
                    2 => 1,
                    4 => 2,
                    8 => 3,
                    _ => unreachable!(),
                }] += 1;
            }
            (Err(a), Err(b)) => {
                assert_eq!(a, b, "case {i} error");
                counts[match status {
                    0 => 0,
                    2 => 1,
                    4 => 2,
                    8 => 3,
                    _ => unreachable!(),
                }] += 1;
            }
            (Err(e), Ok(_)) | (Ok(_), Err(e)) => panic!("case {i} one-sided result {e}"),
        }
    }
    eprintln!("position settlement counts: {counts:?}");
    assert!(counts.iter().all(|n| *n >= 50));
}
