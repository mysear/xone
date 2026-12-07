use std::collections::{BTreeMap, BTreeSet};

use num_bigint::{BigInt, Sign};
use num_traits::Zero;

use crate::{
    err,
    facts::{ConcentratedSwapState, FactBatch, LiquidityFact},
    v3::{parse_liquidity_net, V3State, MAX_TICK, MIN_TICK},
    Pool, Result,
};

struct SwapReplay<'a> {
    parent: Option<&'a V3State>,
    spacing: i32,
    first: i32,
    width: usize,
    net: BTreeMap<usize, BigInt>,
    tick: i32,
    liquidity: BigInt,
}

impl<'a> SwapReplay<'a> {
    fn new(parent: &'a V3State) -> Self {
        Self {
            parent: Some(parent),
            spacing: parent.tick_spacing,
            first: parent
                .tick_words
                .first()
                .map_or(0, |word| word.word_pos * 256),
            width: parent.tick_words.len() * 256,
            net: BTreeMap::new(),
            tick: parent.tick,
            liquidity: BigInt::from(parent.liquidity.0.clone()),
        }
    }

    fn initialized(spacing: i32, tick: i32) -> Self {
        let first = MIN_TICK.div_euclid(spacing).div_euclid(256) * 256;
        let end = (MAX_TICK.div_euclid(spacing).div_euclid(256) + 1) * 256;
        Self {
            parent: None,
            spacing,
            first,
            width: (end - first) as usize,
            net: BTreeMap::new(),
            tick,
            liquidity: BigInt::zero(),
        }
    }

    fn seed_parent_ticks(&mut self) -> Result<()> {
        if let Some(parent) = self.parent.take() {
            for row in &parent.ticks {
                self.add_net(
                    row.tick,
                    &BigInt::from(parse_liquidity_net(&row.liquidity_net)?),
                );
            }
        }
        Ok(())
    }

    // A Fenwick tree serves covered crossings without scanning every tick.
    fn add_net(&mut self, tick: i32, delta: &BigInt) {
        let position = tick.div_euclid(self.spacing) - self.first;
        if delta.is_zero() || position < 0 {
            return;
        }
        let mut index = position as usize + 1;
        while index <= self.width {
            *self.net.entry(index).or_default() += delta;
            index += index & index.wrapping_neg();
        }
    }

    fn prefix(&self, mut count: usize) -> BigInt {
        let mut sum = BigInt::zero();
        while count > 0 {
            if let Some(value) = self.net.get(&count) {
                sum += value;
            }
            count &= count - 1;
        }
        sum
    }

    fn apply_swap(&mut self, swap: &ConcentratedSwapState) -> Result<()> {
        let start = self.tick.div_euclid(self.spacing);
        let end = swap.tick.div_euclid(self.spacing);
        let (low, high) = (start.min(end), start.max(end));
        let liquidity = BigInt::from(swap.liquidity.0.clone());
        if low == high {
            if self.liquidity != liquidity {
                return Err(err("V3_SWAP_CROSSING_LIQUIDITY_MISMATCH"));
            }
        } else if low + 1 >= self.first && high < self.first + self.width as i32 {
            self.seed_parent_ticks()?;
            let delta = self.prefix((high - self.first + 1) as usize)
                - self.prefix((low - self.first + 1) as usize);
            let expected = if end < start {
                &self.liquidity - delta
            } else {
                &self.liquidity + delta
            };
            if expected != liquidity {
                return Err(err("V3_SWAP_CROSSING_LIQUIDITY_MISMATCH"));
            }
        }
        // A swap beyond the captured words becomes the next anchor.
        self.tick = swap.tick;
        self.liquidity = liquidity;
        Ok(())
    }
}

fn apply_position(
    replays: &mut BTreeMap<&str, SwapReplay<'_>>,
    event: &LiquidityFact,
) -> Result<()> {
    if let Some((replay, change)) = replays
        .get_mut(event.pool_id.as_str())
        .zip(event.concentrated.as_ref())
    {
        let sign = if event.kind == "BURN" {
            Sign::Minus
        } else {
            Sign::Plus
        };
        let delta = BigInt::from_biguint(sign, change.liquidity.0.clone());
        if (change.tick_lower..change.tick_upper).contains(&replay.tick) {
            replay.liquidity += &delta;
            if replay.liquidity.sign() == Sign::Minus || replay.liquidity.bits() > 128 {
                return Err(err("V3_ACTIVE_LIQUIDITY_WIDTH"));
            }
        }
        replay.add_net(change.tick_lower, &delta);
        replay.add_net(change.tick_upper, &-delta);
    }
    Ok(())
}

impl FactBatch {
    /// Replay swaps from the parent bitmap or the pool's Initialize event.
    pub fn validate_swap_crossings<'a>(&self, parent: &'a [Pool], child: &'a [Pool]) -> Result<()> {
        let selected = self
            .blocks
            .iter()
            .flat_map(|block| &block.swaps)
            .filter(|swap| swap.concentrated.is_some())
            .map(|swap| swap.pool_id.as_str())
            .collect::<BTreeSet<_>>();
        if selected.is_empty() {
            return Ok(());
        }
        let mut opening_ids = self
            .blocks
            .iter()
            .flat_map(|block| &block.liquidity)
            .filter(|event| {
                event.initialization.is_some() && selected.contains(event.pool_id.as_str())
            })
            .map(|event| event.pool_id.as_str())
            .collect::<BTreeSet<_>>();
        let mut replays = BTreeMap::new();
        for pool in parent {
            let id = pool.pool_id.as_str();
            opening_ids.remove(id);
            if selected.contains(id) {
                if let Some(core) = pool
                    .concentrated_core()
                    .filter(|core| core.tick_spacing > 0)
                {
                    replays.insert(id, SwapReplay::new(core));
                }
            }
        }
        let new_pools = if opening_ids.is_empty() { &[] } else { child };
        let mut openings = new_pools
            .iter()
            .filter(|pool| opening_ids.contains(pool.pool_id.as_str()))
            .filter_map(|pool| {
                let spacing = pool.concentrated_core()?.tick_spacing;
                (spacing > 0).then_some((pool.pool_id.as_str(), spacing))
            })
            .collect::<BTreeMap<_, _>>();
        let mut apply_event = |replays: &mut BTreeMap<&'a str, SwapReplay<'a>>,
                               event: &LiquidityFact| {
            if let Some(init) = &event.initialization {
                if let Some((id, spacing)) = openings.remove_entry(event.pool_id.as_str()) {
                    replays.insert(id, SwapReplay::initialized(spacing, init.tick));
                }
            }
            apply_position(replays, event)
        };
        for block in &self.blocks {
            let mut positions = block.liquidity.iter().peekable();
            for swap in &block.swaps {
                while let Some(event) = positions.next_if(|event| event.log_index < swap.log_index)
                {
                    apply_event(&mut replays, event)?;
                }
                if let Some(state) = &swap.concentrated {
                    if let Some(replay) = replays.get_mut(swap.pool_id.as_str()) {
                        replay.apply_swap(state)?;
                    }
                } else {
                    replays.remove(swap.pool_id.as_str());
                }
            }
            for event in positions {
                apply_event(&mut replays, event)?;
            }
        }
        Ok(())
    }
}
