use std::collections::{BTreeMap, BTreeSet};

use num_bigint::{BigInt, BigUint, Sign};
use num_traits::{ToPrimitive, Zero};
use xone_domain::{
    err,
    facts::{
        apply_position_tick, position_tick_amounts, ConcentratedSwapState, FactBatch,
        LiquidityFact, SwapFact,
    },
    Pool, Result,
};

use super::{
    amount0_delta, amount1_delta, ceil_div, cross_liquidity, next_price, next_price_from_output,
    next_tick_from_bitmap, parse_liquidity_net, sqrt_ratio_at_tick, supports_exact_out, V3State,
    MAX_TICK, MIN_TICK,
};

const STEP_AMOUNT_MISMATCH: &str = "V3_SWAP_STEP_AMOUNT_MISMATCH";
const POSITION_AMOUNT_MISMATCH: &str = "V3_POSITION_AMOUNT_MISMATCH";

struct Replay<'a> {
    parent: Option<&'a V3State>,
    spacing: i32,
    words: BTreeMap<i32, BigUint>,
    ticks: BTreeMap<i32, (BigInt, BigInt)>,
    price: BigUint,
    tick: i32,
    liquidity: BigUint,
    fee_complement: BigUint,
}

fn receipt_core(pool: &Pool) -> Option<&V3State> {
    pool.v3.as_ref().filter(|state| {
        supports_exact_out(&pool.protocol)
            && pool.token_behavior == "standard"
            && pool.fee_denominator == 1_000_000
            && pool.fee_numerator < 1_000_000
            && state.tick_spacing > 0
    })
}

/// Check normalized swap and position amounts in receipt order from either
/// the established parent or an Initialize event with an empty bitmap.
pub fn validate_receipt_amounts<'a>(
    parent: &'a [Pool],
    child: &'a [Pool],
    facts: &FactBatch,
) -> Result<()> {
    let mut opening_ids = facts
        .blocks
        .iter()
        .flat_map(|block| &block.liquidity)
        .filter(|event| event.initialization.is_some())
        .map(|event| event.pool_id.as_str())
        .collect::<BTreeSet<_>>();
    let selected = facts
        .blocks
        .iter()
        .flat_map(|block| &block.swaps)
        .filter(|swap| swap.concentrated.is_some())
        .map(|swap| swap.pool_id.as_str())
        .chain(facts.blocks.iter().flat_map(|block| {
            block
                .liquidity
                .iter()
                .filter(|event| event.concentrated.is_some())
                .map(|event| event.pool_id.as_str())
        }))
        .collect::<BTreeSet<_>>();
    if selected.is_empty() && opening_ids.is_empty() {
        return Ok(());
    }
    let mut replays = parent
        .iter()
        .filter_map(|pool| {
            let id = pool.pool_id.as_str();
            opening_ids.remove(id);
            let state = receipt_core(pool)?;
            selected.contains(id).then(|| {
                (
                    id,
                    Replay {
                        parent: Some(state),
                        spacing: state.tick_spacing,
                        words: BTreeMap::new(),
                        ticks: BTreeMap::new(),
                        price: state.sqrt_price_x96.0.clone(),
                        tick: state.tick,
                        liquidity: state.liquidity.0.clone(),
                        fee_complement: BigUint::from(1_000_000u64 - pool.fee_numerator),
                    },
                )
            })
        })
        .collect::<BTreeMap<_, _>>();
    let new_pools = if opening_ids.is_empty() { &[] } else { child };
    let mut openings = new_pools
        .iter()
        .filter(|pool| opening_ids.contains(pool.pool_id.as_str()))
        .filter_map(|pool| {
            Some((
                pool.pool_id.as_str(),
                (receipt_core(pool)?.tick_spacing, pool.fee_numerator),
            ))
        })
        .collect::<BTreeMap<_, _>>();
    if replays.is_empty() && openings.is_empty() {
        return Ok(());
    }
    let mut position = |event: &LiquidityFact, replays: &mut BTreeMap<&'a str, Replay<'a>>| {
        let id = event.pool_id.as_str();
        if let Some(init) = &event.initialization {
            if let Some((id, (spacing, fee))) = openings.remove_entry(id) {
                replays.insert(
                    id,
                    Replay {
                        parent: None,
                        spacing,
                        words: BTreeMap::new(),
                        ticks: BTreeMap::new(),
                        price: init.sqrt_price_x96.0.clone(),
                        tick: init.tick,
                        liquidity: BigUint::zero(),
                        fee_complement: BigUint::from(1_000_000u64 - fee),
                    },
                );
            }
        } else if let Some(replay) = replays.get_mut(id) {
            replay.apply_position(event)?;
        }
        Ok::<(), xone_domain::Error>(())
    };
    for block in &facts.blocks {
        let mut positions = block.liquidity.iter().peekable();
        for swap in &block.swaps {
            while let Some(event) = positions.next_if(|event| event.log_index < swap.log_index) {
                position(event, &mut replays)?;
            }
            if let Some(state) = &swap.concentrated {
                let Some(replay) = replays.get_mut(swap.pool_id.as_str()) else {
                    continue;
                };
                replay.validate(swap, state)?;
                replay.price.clone_from(&state.sqrt_price_x96.0);
                replay.tick = state.tick;
                replay.liquidity.clone_from(&state.liquidity.0);
            } else {
                // Legacy swap facts may omit their ending price.
                replays.remove(swap.pool_id.as_str());
            }
        }
        for event in positions {
            position(event, &mut replays)?;
        }
    }
    Ok(())
}

impl Replay<'_> {
    fn parent_word(parent: &V3State, word: i32) -> Option<&BigUint> {
        let index = parent
            .tick_words
            .binary_search_by_key(&word, |row| row.word_pos)
            .ok()?;
        Some(&parent.tick_words[index].bitmap.0)
    }

    fn apply_position(&mut self, event: &LiquidityFact) -> Result<()> {
        let Some(change) = &event.concentrated else {
            return Ok(());
        };
        let burn = event.kind == "BURN";
        let magnitude = &change.liquidity.0;
        if magnitude.bits() > 127 || (!burn && magnitude.is_zero()) {
            return Err(err(POSITION_AMOUNT_MISMATCH));
        }
        let lower = sqrt_ratio_at_tick(change.tick_lower)?;
        let upper = sqrt_ratio_at_tick(change.tick_upper)?;
        let amount0 = if self.tick < change.tick_upper {
            let start = if self.tick < change.tick_lower {
                &lower
            } else {
                &self.price
            };
            amount0_delta(start, &upper, magnitude, !burn)?
        } else {
            BigUint::zero()
        };
        let amount1 = if self.tick >= change.tick_lower {
            let end = if self.tick >= change.tick_upper {
                &upper
            } else {
                &self.price
            };
            amount1_delta(&lower, end, magnitude, !burn)?
        } else {
            BigUint::zero()
        };
        if event.amount0.0 != amount0 || event.amount1.0 != amount1 {
            return Err(err(POSITION_AMOUNT_MISMATCH));
        }
        if (change.tick_lower..change.tick_upper).contains(&self.tick) {
            if burn {
                if &self.liquidity < magnitude {
                    return Err(err("V3_ACTIVE_LIQUIDITY_WIDTH"));
                }
                self.liquidity -= magnitude;
            } else {
                self.liquidity += magnitude;
                if self.liquidity.bits() > 128 {
                    return Err(err("V3_ACTIVE_LIQUIDITY_WIDTH"));
                }
            }
        }
        let delta = BigInt::from_biguint(
            if burn { Sign::Minus } else { Sign::Plus },
            magnitude.clone(),
        );
        let empty_word = BigUint::zero();
        for (tick, upper) in [(change.tick_lower, false), (change.tick_upper, true)] {
            if tick % self.spacing != 0 {
                return Err(err("V3_PARENT_TICK_LIQUIDITY_WIDTH"));
            }
            let compressed = tick.div_euclid(self.spacing);
            let (word, bit) = (
                compressed.div_euclid(256),
                compressed.rem_euclid(256) as u64,
            );
            let Some(original) = self
                .parent
                .map_or(Some(&empty_word), |parent| Self::parent_word(parent, word))
            else {
                continue;
            };
            let amounts = match self.ticks.entry(tick) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(self.parent.map_or_else(
                        || Ok((BigInt::zero(), BigInt::zero())),
                        |parent| position_tick_amounts(parent, tick),
                    )?)
                }
                std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            };
            if !apply_position_tick(amounts, &delta, upper) {
                return Err(err("V3_PARENT_TICK_LIQUIDITY_WIDTH"));
            }
            self.words
                .entry(word)
                .or_insert_with(|| original.clone())
                .set_bit(bit, !amounts.0.is_zero());
        }
        Ok(())
    }

    fn net_at(&self, tick: i32) -> Result<i128> {
        if let Some((_, net)) = self.ticks.get(&tick) {
            return net.to_i128().ok_or_else(|| err("V3_LIQUIDITY_NET_WIDTH"));
        }
        let parent = self.parent.ok_or_else(|| err("V3_INCOMPLETE_TICKS"))?;
        let index = parent
            .ticks
            .binary_search_by_key(&tick, |row| row.tick)
            .map_err(|_| err("V3_INCOMPLETE_TICKS"))?;
        parse_liquidity_net(&parent.ticks[index].liquidity_net)
    }

    fn validate(&self, swap: &SwapFact, state: &ConcentratedSwapState) -> Result<()> {
        let end = &state.sqrt_price_x96.0;
        let spacing = self.spacing;
        let start_bucket = self.tick.div_euclid(spacing);
        let end_bucket = state.tick.div_euclid(spacing);
        let zero = if start_bucket == end_bucket {
            end < &self.price || end == &self.price && !swap.amount0_in.0.is_zero()
        } else {
            if let Some(parent) = self.parent {
                let Some((first, last)) = parent.tick_words.first().zip(parent.tick_words.last())
                else {
                    return Ok(());
                };
                if start_bucket.min(end_bucket) + 1 < first.word_pos * 256
                    || start_bucket.max(end_bucket) >= (last.word_pos + 1) * 256
                {
                    return Ok(());
                }
            }
            state.tick < self.tick
        };
        let (input, output, other_input, other_output) = if zero {
            (
                &swap.amount0_in,
                &swap.amount1_out,
                &swap.amount1_in,
                &swap.amount0_out,
            )
        } else {
            (
                &swap.amount1_in,
                &swap.amount0_out,
                &swap.amount0_in,
                &swap.amount1_out,
            )
        };
        if !other_input.0.is_zero()
            || !other_output.0.is_zero()
            || (zero && end > &self.price)
            || (!zero && end < &self.price)
        {
            return Err(err(STEP_AMOUNT_MISMATCH));
        }
        let (mut input, mut output) = (input.0.clone(), output.0.clone());
        if start_bucket == end_bucket {
            return self.validate_final_step(
                &self.price,
                end,
                &self.liquidity,
                zero,
                (&input, &output),
            );
        }
        let (mut price, mut tick, mut liquidity) =
            (self.price.clone(), self.tick, self.liquidity.clone());
        // Every traversed word boundary or initialized tick advances the
        // compressed tick, even when price movement consumes zero tokens.
        let max_steps = self.parent.map_or_else(
            || (MAX_TICK.div_euclid(spacing) - MIN_TICK.div_euclid(spacing) + 1) as usize,
            |parent| parent.tick_words.len() * 256,
        );
        let empty_word = BigUint::zero();
        for _ in 0..=max_steps {
            let boundary = next_tick_from_bitmap(tick, spacing, zero, |word| {
                self.words.get(&word).or_else(|| {
                    self.parent
                        .map_or(Some(&empty_word), |parent| Self::parent_word(parent, word))
                })
            });
            let (next, initialized) = match boundary {
                Ok(value) => value,
                Err(error)
                    if error.0 == "V3_TICK_RANGE_INCOMPLETE"
                        && tick.div_euclid(spacing) == end_bucket =>
                {
                    return self.validate_final_step(
                        &price,
                        end,
                        &liquidity,
                        zero,
                        (&input, &output),
                    );
                }
                Err(error) => return Err(error),
            };
            let boundary_price = sqrt_ratio_at_tick(next)?;
            if (zero && end > &boundary_price) || (!zero && end < &boundary_price) {
                return self.validate_final_step(&price, end, &liquidity, zero, (&input, &output));
            }
            let (gross, received) = self.step_amounts(&price, &boundary_price, &liquidity, zero)?;
            tick = if zero { next - 1 } else { next };
            if end == &boundary_price {
                if tick != state.tick {
                    return Err(err("V3_SWAP_CROSSING_TICK_MISMATCH"));
                }
                if input <= gross {
                    return self.validate_final_step(
                        &price,
                        end,
                        &liquidity,
                        zero,
                        (&input, &output),
                    );
                }
                if output != received {
                    return Err(err(STEP_AMOUNT_MISMATCH));
                }
                if initialized {
                    liquidity = cross_liquidity(&liquidity, self.net_at(next)?, zero)?;
                }
                input -= gross;
                // A remaining ExactIn atom can become fee without moving the
                // price after the crossing.
                return self.validate_final_step(
                    end,
                    end,
                    &liquidity,
                    zero,
                    (&input, &BigUint::zero()),
                );
            }
            if input < gross || output < received {
                return Err(err(STEP_AMOUNT_MISMATCH));
            }
            input -= gross;
            output -= received;
            if initialized {
                liquidity = cross_liquidity(&liquidity, self.net_at(next)?, zero)?;
            }
            price = boundary_price;
        }
        Err(err(STEP_AMOUNT_MISMATCH))
    }

    fn step_amounts(
        &self,
        start: &BigUint,
        end: &BigUint,
        liquidity: &BigUint,
        zero: bool,
    ) -> Result<(BigUint, BigUint)> {
        let (net, output) = if zero {
            (
                amount0_delta(start, end, liquidity, true)?,
                amount1_delta(start, end, liquidity, false)?,
            )
        } else {
            (
                amount1_delta(start, end, liquidity, true)?,
                amount0_delta(start, end, liquidity, false)?,
            )
        };
        Ok((ceil_div(net * 1_000_000u64, &self.fee_complement)?, output))
    }

    fn validate_final_step(
        &self,
        start: &BigUint,
        end: &BigUint,
        liquidity: &BigUint,
        zero: bool,
        (input, output): (&BigUint, &BigUint),
    ) -> Result<()> {
        let (min_input, max_output) = self.step_amounts(start, end, liquidity, zero)?;
        if input < &min_input || output > &max_output {
            return Err(err(STEP_AMOUNT_MISMATCH));
        }
        if output < &max_output {
            // ExactOut may cap the amount after rounding the next price.
            if input != &min_input
                || output.is_zero()
                || next_price_from_output(start, liquidity, output, zero)
                    .ok()
                    .as_ref()
                    != Some(end)
            {
                return Err(err(STEP_AMOUNT_MISMATCH));
            }
        } else if input > &min_input {
            let after_fee = input * &self.fee_complement / 1_000_000u64;
            if next_price(start, liquidity, &after_fee, zero).ok().as_ref() != Some(end) {
                return Err(err(STEP_AMOUNT_MISMATCH));
            }
        }
        Ok(())
    }
}
