use super::{pools, token, units, Pool, MAX_HOPS};
use std::collections::BTreeSet;

pub(super) struct Rng(pub u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    pub(super) fn range(&mut self, low: u64, high: u64) -> u64 {
        low + self.next() % (high - low + 1)
    }
    fn pick<T: Copy>(&mut self, values: &[T]) -> T {
        values[self.range(0, values.len() as u64 - 1) as usize]
    }
    fn shuffle<T>(&mut self, values: &mut [T]) {
        for i in 1..values.len() {
            values.swap(i, self.range(0, i as u64) as usize);
        }
    }
    // Floating point is confined to sampling. Keep atomic amounts, not whole bps.
    pub(super) fn sample(&mut self, base: u128, max_bps: u32) -> u128 {
        let u = (self.next() >> 11) as f64 / (1_u64 << 53) as f64;
        // Apply the sampled fraction to the integer balance without rounding
        // 18-decimal balances through f64 (which would zero the low bits).
        let fraction = (f64::from(max_bps).powf(u) * 1e12) as u128;
        let scale = 10u128.pow(16);
        let n = base / scale * fraction + (base % scale) * fraction / scale;
        assert!(n > 0 && n * 10_000 >= base && n * 10_000 <= base * u128::from(max_bps));
        n
    }
    pub(super) fn depth(&mut self) -> u128 {
        let decade = self.range(4, 7);
        u128::from(self.range(1000, 9999)) * 10u128.pow(decade as u32 - 3)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Hop {
    pub pool: usize,
    pub zero: bool,
}
pub(super) type Leg = Vec<Hop>;

pub(super) struct Case {
    pub pools: Vec<Pool>,
    pub legs: Vec<Leg>,
    pub shallow: u128,
    pub buy_scale: u128,
    pub topology: Vec<(usize, usize)>,
}

fn enumerate(pairs: &[(usize, usize)]) -> Vec<Leg> {
    fn visit(at: usize, seen: u8, pairs: &[(usize, usize)], path: &mut Leg, result: &mut Vec<Leg>) {
        if at == 1 {
            result.push(path.clone());
        } else if path.len() < MAX_HOPS {
            for (pool, &(a, b)) in pairs.iter().enumerate() {
                if at == a || at == b {
                    let next = if at == a { b } else { a };
                    // A repeated physical pool would also repeat a token.
                    if seen & (1 << next) == 0 {
                        path.push(Hop {
                            pool,
                            zero: at < next,
                        });
                        visit(next, seen | (1 << next), pairs, path, result);
                        path.pop();
                    }
                }
            }
        }
    }
    let mut result = Vec::new();
    visit(0, 1, pairs, &mut Vec::new(), &mut result);
    result
}

pub(super) fn depth_in(pool: &Pool, zero: bool) -> u128 {
    if let Some(v) = &pool.v3 {
        units(&v.liquidity)
    } else if let Some(l) = &pool.lfj {
        units(if zero {
            &l.bins[0].reserve0
        } else {
            &l.bins[0].reserve1
        })
    } else {
        units(if zero { &pool.reserve0 } else { &pool.reserve1 })
    }
}

use pools::Kind::{self, *};

// Use the unfunded path families in routing/src/exact_out.rs:107-141.
// For the alternative profiles choose Base Aerodrome over Optimism Velodrome
// and Avalanche LFJ over Infinity Bin (cross-pool vault writes in
// routing/src/lib.rs:3924). V3 and LB use same-decimal pairs near unit price.
pub(super) fn generate(index: usize, r: &mut Rng) -> Case {
    let mut digits = vec![6, 8, 18];
    r.shuffle(&mut digits);
    let mut links = Vec::<(usize, usize, Kind)>::new();
    let mut chain = "evm:1";
    let mut filler = vec![V2, Weighted, BalancerStable, Curve];
    match index {
        0..=39 => {
            chain = "evm:8453";
            filler = vec![Volatile, Stable];
            if r.range(0, 1) == 0 {
                digits.insert(2, digits[1]);
                links.extend([(0, 2, Volatile), (2, 1, V3), (2, 1, Stable)]);
            } else {
                digits.insert(2, digits[0]);
                links.extend([(0, 2, V3), (0, 2, Volatile), (2, 1, Volatile)]);
                if r.range(0, 1) == 0 {
                    links.push((0, 2, Stable));
                }
                filler.push(V2);
            }
        }
        40..=179 => {
            // Parallel branches before or after a common swap, in both directions.
            let (common, branch) = if r.range(0, 1) == 0 {
                ((0, 2), (2, 1))
            } else {
                ((2, 1), (0, 2))
            };
            let shared = match index {
                40..=63 => {
                    digits.insert(2, digits[if common.0 == 0 { 0 } else { 1 }]);
                    V3
                }
                64..=95 => BalancerStable,
                _ => r.pick(&[V2, Weighted]),
            };
            links.push((common.0, common.1, shared));
            let mut kinds = vec![V2, Weighted];
            if r.range(0, 1) == 0 {
                kinds.push(r.pick(&[V2, Weighted]));
            }
            for kind in kinds {
                links.push((branch.0, branch.1, kind));
            }
        }
        180..=227 => {
            links.extend([(0, 1, V2), (0, 1, Weighted)]);
            if index < 196 {
                // Four paths compete for three slots. Two share the first swap.
                links.extend([
                    (0, 2, r.pick(&[V2, Weighted])),
                    (2, 1, V2),
                    (2, 1, Weighted),
                ]);
            } else if r.range(0, 1) == 0 {
                links.extend([(0, 2, V2), (2, 1, Weighted)]);
            } else {
                links.push((0, 1, r.pick(&[V2, Weighted, BalancerStable])));
            }
        }
        228..=255 => {
            digits.insert(1, digits[0]);
            links.extend([(0, 1, V3), (0, 1, V2), (0, 1, Weighted)]);
        }
        256..=281 => {
            chain = "evm:43114";
            digits.insert(1, digits[0]);
            if r.range(0, 1) == 0 {
                digits.insert(2, digits[0]);
                links.extend([(0, 2, Lfj), (2, 1, V3), (2, 1, Lfj)]);
            } else {
                links.extend([(0, 1, Lfj), (0, 1, V3)]);
            }
        }
        282..=307 => {
            chain = "evm:8453";
            filler = vec![Volatile, Stable, V2, Weighted];
            links.extend([(0, 1, Volatile), (0, 1, Stable)]);
        }
        308..=327 => {
            links.push((0, 1, BalancerStable));
            if r.range(0, 1) == 0 {
                links.push((0, 1, Weighted));
            }
        }
        328..=361 => {
            // Targets on a coarse -> fine edge need not have an exact preimage.
            if index < 352 {
                digits.sort_unstable_by(|a, b| b.cmp(a));
            } else {
                digits.sort_unstable();
            }
            links.push((0, 1, Curve));
            if index < 332 {
                links.push((0, 1, Weighted));
            }
        }
        362..=381 => {
            links.push((0, 1, Weighted));
        }
        _ => {
            // Random two-component cuts or paths longer than the hop cap.
            digits.extend([r.pick(&[6, 8, 18]), r.pick(&[6, 8, 18])]);
            let mut middle = [2, 3, 4];
            r.shuffle(&mut middle);
            let [a, b, c] = middle;
            let pairs = match r.range(0, 2) {
                0 => vec![(0, a), (1, b), (1, c), (b, c)],
                1 => vec![(0, a), (0, b), (1, c), (a, b)],
                _ => vec![(0, a), (a, b), (b, 1), (a, c), (c, b)],
            };
            for &(s, t) in &pairs {
                links.push((s, t, r.pick(&filler)));
            }
            for _ in pairs.len()..r.range(5, 8) as usize {
                let (s, t) = r.pick(&pairs);
                links.push((s, t, r.pick(&filler)));
            }
            r.shuffle(&mut filler);
            for (edge, &kind) in links.iter_mut().zip(&filler) {
                edge.2 = kind;
            }
        }
    }
    let active = links.len();
    if index < 382 {
        let mut have = links.iter().map(|p| p.2).collect::<BTreeSet<_>>();
        r.shuffle(&mut filler);
        // Side edges are real graph edges, but cannot reach BUY in two hops.
        let mut side = if links.iter().any(|&(s, t, _)| s == 2 || t == 2) {
            if digits.len() == 3 {
                digits.push(r.pick(&[6, 8, 18]));
            }
            vec![(2, 3)]
        } else {
            vec![(0, 2)]
        };
        if digits.len() == 3 && r.range(0, 1) == 1 {
            digits.push(r.pick(&[6, 8, 18]));
        }
        if digits.len() == 4 && r.range(0, 1) == 1 {
            digits.push(r.pick(&[6, 8, 18]));
        }
        for j in 3..digits.len() {
            if !side.contains(&(2, j)) {
                side.push((2, j));
            }
        }
        let count = (links.len() + side.len()).max(r.range(4, 8) as usize);
        for i in 0..count - active {
            let (s, t) = if i < side.len() {
                side[i]
            } else {
                r.pick(&side)
            };
            let kind = if have.len() < 3 {
                *filler.iter().find(|p| !have.contains(p)).unwrap()
            } else {
                r.pick(&filler)
            };
            have.insert(kind);
            links.push((s, t, kind));
        }
    }
    let center = r.depth();
    let mut pools = Vec::new();
    let mut topology = Vec::new();
    for (i, (a, b, kind)) in links.into_iter().enumerate() {
        let depth = if i < active && index < 382 {
            center * u128::from(r.range(800, 1200)) / 1000
        } else {
            r.depth()
        };
        let mut p = pools::build(r, i, a as u8, b as u8, &digits, kind, depth);
        p.chain_key = chain.into();
        p.validate()
            .unwrap_or_else(|e| panic!("graph {index} {} {e:?}", p.protocol));
        assert_eq!(
            (&p.token0, &p.token1),
            (&token(a.min(b) as u8), &token(a.max(b) as u8))
        );
        topology.push((a.min(b), a.max(b)));
        pools.push(p);
    }
    let scale = |t: usize| 10u128.pow(u32::from(digits[t]));
    let legs = enumerate(&topology);
    assert!(legs.len() <= 4);
    let normalized = |h: &Hop| {
        let (a, b) = topology[h.pool];
        let d = depth_in(&pools[h.pool], h.zero);
        let from = scale(if h.zero { a } else { b });
        if from > scale(0) {
            d / (from / scale(0))
        } else {
            d * (scale(0) / from)
        }
    };
    let shallow = if legs.is_empty() {
        topology
            .iter()
            .enumerate()
            .filter(|(_, p)| p.0 == 0)
            .map(|(i, _)| depth_in(&pools[i], true))
            .min()
            .unwrap()
    } else {
        legs.iter().flatten().map(normalized).min().unwrap()
    };
    assert!((4..=8).contains(&pools.len()));
    assert_eq!(
        topology
            .iter()
            .flat_map(|&(a, b)| [a, b])
            .collect::<BTreeSet<_>>()
            .len(),
        digits.len()
    );
    assert_eq!(digits.iter().collect::<BTreeSet<_>>().len(), 3);
    assert!(
        pools
            .iter()
            .map(|p| &p.protocol)
            .collect::<BTreeSet<_>>()
            .len()
            >= 3
    );
    topology.sort_unstable();
    Case {
        pools,
        legs,
        shallow,
        buy_scale: scale(1),
        topology,
    }
}
