use super::{amount, units, Case, Leg, Mode, Pool, PARTS};
use std::collections::BTreeMap;
use xone_domain::Amount;

#[derive(Debug, Clone)]
pub(super) struct Trace {
    pub amounts: Vec<Amount>,
    pub surplus: BTreeMap<String, Amount>,
}

impl Trace {
    pub fn input(&self) -> u128 {
        units(&self.amounts[0])
    }
    pub fn output(&self) -> u128 {
        units(self.amounts.last().unwrap())
    }
    pub fn value(&self, mode: Mode) -> u128 {
        match mode {
            Mode::In => self.output(),
            Mode::Out => self.input(),
        }
    }
}

// With no token repeated, a physical pair occurs at most once in a leg.
// Reverse quotations may therefore commit their own post-states immediately.
// Only subsequent legs can observe the writes.
pub(super) fn replay(
    state: &mut [Pool],
    leg: &Leg,
    mode: Mode,
    size: u128,
) -> Result<Trace, String> {
    assert!(size > 0);
    let mut amounts = vec![amount(size); leg.len() + 1];
    let mut surplus = BTreeMap::new();
    for step in 0..leg.len() {
        let i = match mode {
            Mode::In => step,
            Mode::Out => leg.len() - 1 - step,
        };
        let hop = leg[i];
        let p = &state[hop.pool];
        let (input, output, next) = match mode {
            Mode::In => {
                let q = xone_protocol_math::quote_exact_in(p, &amounts[i], hop.zero)
                    .map_err(|e| e.0)?;
                assert_eq!(q.consumed_in, amounts[i]);
                assert_eq!(q.remaining_in, Amount::zero());
                amounts[i + 1] = q.amount_out.clone();
                (q.consumed_in, q.amount_out, q.next_pool)
            }
            Mode::Out => {
                let target = &amounts[i + 1];
                let q = xone_protocol_math::exact_out::quote_exact_out(p, target, hop.zero)
                    .map_err(|e| e.0)?;
                assert!(q.amount_out >= *target);
                if i + 1 == leg.len() {
                    amounts[i + 1] = q.amount_out.clone();
                } else if q.amount_out > *target {
                    let token = if hop.zero { &p.token1 } else { &p.token0 };
                    surplus.insert(token.clone(), Amount(&q.amount_out.0 - &target.0));
                }
                amounts[i] = q.amount_in.clone();
                (q.amount_in, q.amount_out, q.next_pool)
            }
        };
        assert!(input > Amount::zero() && output > Amount::zero());
        if p.v3.is_none() {
            let before = super::graph::depth_in(p, !hop.zero);
            let after = super::graph::depth_in(&next, !hop.zero);
            // Curve can additionally remove an admin fee.
            assert!(after + units(&output) <= before, "{} oversold", p.protocol);
        } else {
            let a = p.v3.as_ref().unwrap();
            let b = next.v3.as_ref().unwrap();
            // One active range. Rounding may withhold output at a step but
            // cannot release more than the corresponding virtual reserve delta.
            assert_eq!(a.liquidity, b.liquidity);
            let (start, end) = (&a.sqrt_price_x96.0, &b.sqrt_price_x96.0);
            let available = if hop.zero {
                (&a.liquidity.0 * (start - end)) >> 96usize
            } else {
                ((&a.liquidity.0 * (end - start)) << 96usize) / (start * end)
            };
            assert!(output.0 <= available, "V3 oversold");
        }
        state[hop.pool] = next;
    }
    Ok(Trace { amounts, surplus })
}

#[derive(Default)]
pub(super) struct Grid {
    // For fixed leg count the cost is constant, so the same frontier answers
    // gross and net questions without repricing any pool.
    by_count: [Option<u128>; 3],
    pub curve_rejections: usize,
    pub rejected: usize,
    pub too_expensive: usize,
    pub full_paths: Vec<usize>,
}

impl Grid {
    pub fn best(&self, mode: Mode, cost: u128) -> Option<u128> {
        let mut best = None;
        for (i, slot) in self.by_count.iter().enumerate() {
            if let Some(gross) = slot {
                let score = mode.score(*gross, cost, i + 1);
                if best.is_none_or(|old| mode.better(score, old)) {
                    best = Some(score);
                }
            }
        }
        best
    }
    pub fn single(&self, mode: Mode, cost: u128) -> Option<u128> {
        self.by_count[0].map(|v| mode.score(v, cost, 1))
    }
}

fn reject(reason: &str, mode: Mode) {
    match (mode, reason) {
        (
            Mode::Out,
            "CURVE_EXACT_OUT_UNREACHABLE"
            | "BALANCER_MULTI_MAX_OUT_RATIO"
            | "EXACT_OUT_LIQUIDITY_BOUND",
        )
        | (Mode::In, "WEIGHTED_MAX_IN_RATIO") => {}
        _ => panic!("unexpected {mode:?} quote error: {reason}"),
    }
}

pub(super) fn enumerate(c: &Case, mode: Mode, total: u128, cap: u128) -> Grid {
    let mut grid = Grid::default();
    let mut pending = vec![(0usize, 0usize, c.pools.clone(), 0u128)];
    while let Some((used, mask, state, prior)) = pending.pop() {
        let count = mask.count_ones() as usize + 1;
        for (id, leg) in c.legs.iter().enumerate() {
            let bit = 1 << id;
            if mask & bit == 0 {
                let last = count == c.legs.len().min(3);
                let first_end = if last { PARTS } else { used + 1 };
                for end in first_end..=PARTS {
                    let qty =
                        total * end as u128 / PARTS as u128 - total * used as u128 / PARTS as u128;
                    let mut next = state.clone();
                    match replay(&mut next, leg, mode, qty) {
                        Ok(trace) => {
                            let value = prior + trace.value(mode);
                            if end < PARTS {
                                pending.push((end, mask | bit, next, value));
                            } else if mode == Mode::Out && value > cap {
                                grid.too_expensive += 1;
                            } else {
                                if count == 1 {
                                    grid.full_paths.push(id);
                                }
                                let slot = &mut grid.by_count[count - 1];
                                if slot.is_none_or(|old| mode.better(value, old)) {
                                    *slot = Some(value);
                                }
                            }
                        }
                        Err(reason) => {
                            reject(&reason, mode);
                            grid.rejected += 1;
                            grid.curve_rejections +=
                                usize::from(reason == "CURVE_EXACT_OUT_UNREACHABLE");
                        }
                    }
                }
            }
        }
    }
    grid
}
