use super::{calibrated, check, fixtures, model};
use num_bigint::BigUint;
use num_traits::{One, Zero};
use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{
    infinity_bin::{InfinityBinEntry as Entry, InfinityBinState, InfinityBinTreeWord as Word},
    singleton::{INFINITY_SETTLEMENT_HOOK_MODEL, ZERO_ADDRESS},
    Amount, Pool,
};

const MID: u32 = 1 << 23;
const LAST: u32 = 0xfffffe;

// The only domain key helper used is for admitting generated identities.
// No reference swap calls rebuild: a swap must preserve the entire bitmap.
pub(super) fn rebuild(p: &mut Pool) {
    let p = &mut **p;
    let s = p.infinity_bin.as_mut().unwrap();
    s.parameters = InfinityBinState::key_parameters(s.bin_step, &s.hook_model);
    s.pool_id = s.key_id(&p.token0, &p.token1).unwrap();
    p.pool_id = format!("{}/{}", s.manager, s.pool_id);
    p.fee_numerator = u64::from(s.lp_fee);

    let layer = |shift: u32| {
        let mut words = BTreeMap::<u32, BigUint>::new();
        for b in &s.bins {
            let id = b.id >> shift;
            words
                .entry(id >> 8)
                .or_default()
                .set_bit(u64::from(id % 256), true);
        }
        words
            .into_iter()
            .map(|(index, v)| Word {
                index,
                value: Amount(v),
            })
            .collect::<Vec<_>>()
    };
    s.tree_level0 = layer(16).pop().map(|w| w.value).unwrap_or_default();
    s.tree_level1 = layer(8);
    s.tree_level2 = layer(0);
}

// SplitMix64. Each test owns a fixed stream; counters never feed generation.
pub(super) struct Rng(u64);
impl Rng {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(super) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    pub(super) fn bit(&mut self) -> bool {
        self.next() & 1 != 0
    }

    pub(super) fn u32(&mut self, max: u32) -> u32 {
        (self.next() % (u64::from(max) + 1)) as u32
    }

    // Uniform bit length, uniform mantissa, always positive.
    pub(super) fn amount(&mut self, bits: u32) -> BigUint {
        let high = self.u32(bits - 1);
        let mut value = BigUint::from(self.next() >> (63 - high % 64));
        for _ in 0..high / 64 {
            value = (value << 64usize) + self.next();
        }
        value.set_bit(u64::from(high), true);
        value
    }

    fn fee(&mut self, max: u32) -> u32 {
        match self.u32(7) {
            0 => 0,
            1 => max,
            _ => self.u32(max),
        }
    }

    fn accrual(&mut self) -> Amount {
        Amount(match self.u32(5) {
            0 => BigUint::zero(),
            1 => (BigUint::one() << 256usize) - 1u8,
            2 => (BigUint::one() << 256usize) - self.amount(48),
            _ => self.amount(256),
        })
    }

    fn reserve(&mut self, wide: bool) -> BigUint {
        if wide && self.u32(15) == 0 {
            (BigUint::one() << 128usize) - 1u8
        } else {
            self.amount(if wide { 128 } else { 93 })
        }
    }

    fn entry(&mut self, id: u32, wide: bool) -> Entry {
        let shape = self.u32(5);
        Entry {
            id,
            reserve0: Amount(if shape == 0 || shape == 1 {
                BigUint::zero()
            } else {
                self.reserve(wide)
            }),
            reserve1: Amount(if shape == 0 || shape == 2 {
                BigUint::zero()
            } else {
                self.reserve(wide)
            }),
            total_shares: Amount(self.amount(255) + 1001u32),
        }
    }

    fn address(&mut self, prefix: u8) -> String {
        format!("0x{prefix:x}{:039x}", self.next())
    }

    fn hash(&mut self) -> String {
        format!(
            "{:016x}{:016x}{:016x}{:016x}",
            self.next(),
            self.next(),
            self.next(),
            self.next()
        )
    }

    pub(super) fn pool(&mut self, hooked: bool, detached: bool) -> Pool {
        self.generate(hooked, detached, false)
    }

    // Liquid pools bound |id - MID| * step <= 70000, so price and inverse
    // stay below exp(7). With 93-bit reserves even full fills stay within
    // MAX_LIQUIDITY_PER_BIN. Wide pools lift both constraints independently.
    fn generate(&mut self, hooked: bool, detached: bool, wide: bool) -> Pool {
        // Reuse only the wire envelope for all the unrelated None profiles.
        let mut p = fixtures::wire();
        p.chain_key = format!("evm:{}", self.u32(1_000_000) + 1);
        let native = self.u32(7) == 0;
        p.token0 = if native {
            ZERO_ADDRESS.to_owned()
        } else {
            self.address(1)
        };
        p.token1 = self.address(2);
        let s = p.infinity_bin.as_mut().unwrap();
        s.manager = self.address(3);
        s.vault = self.address(4);
        s.manager_code_sha256 = self.hash();
        s.vault_code_sha256 = self.hash();
        s.token0_code_sha256 = if native { String::new() } else { self.hash() };
        s.token1_code_sha256 = self.hash();
        s.block_hash = format!("0x{}", self.hash());
        s.block_number = self.next();
        s.timestamp = 1 + self.next() % 10_000_000_000;
        s.hook_model = if hooked {
            INFINITY_SETTLEMENT_HOOK_MODEL.to_owned()
        } else {
            String::new()
        };
        s.hooks = if hooked {
            self.address(5)
        } else {
            ZERO_ADDRESS.to_owned()
        };
        s.lp_fee = self.fee(100_000);
        s.protocol_fee0 = self.fee(4000);
        s.protocol_fee1 = self.fee(4000);
        s.protocol_fees0 = self.accrual();
        s.protocol_fees1 = self.accrual();

        let step = 1 + self.fee(99);
        s.bin_step = step;
        let pivot = MID - 20_000 / step + self.u32(40_000 / step);
        s.active_id = if wide {
            match self.u32(7) {
                0 => 1,
                1 => LAST,
                2 => 1 + self.u32(255),
                3 => LAST - self.u32(255),
                4 | 5 => 1 + self.u32(LAST - 1),
                _ => pivot,
            }
        } else {
            pivot
        };
        s.detached_active = detached.then(|| {
            let mut b = self.entry(s.active_id, wide);
            b.total_shares = Amount(1000u32.into());
            b
        });
        let member = !detached && self.u32(3) > 0;
        s.bins.clear();
        if member {
            s.bins.push(self.entry(s.active_id, wide));
        }
        let n = if wide {
            1 + self.u32(39)
        } else {
            5 + self.u32(35)
        };
        let neighbors = n - u32::from(member);
        let lower = if wide {
            self.u32(neighbors)
        } else {
            2 + self.u32(neighbors - 4)
        };
        for (left, count) in [(true, lower), (false, neighbors - lower)] {
            // One random id in each disjoint interval, excluding the active id.
            let stride = 50_000 / step / count.max(1);
            for i in 0..count {
                let gap = i * stride + 1 + self.u32(stride - 1);
                let mut id = if left { pivot - gap } else { pivot + gap };
                if id == s.active_id {
                    id = pivot;
                }
                let mut b = self.entry(id, wide);
                if !wide && (i == 0 || i + 1 == count) {
                    let anchor = if left {
                        &mut b.reserve1
                    } else {
                        &mut b.reserve0
                    };
                    anchor.0 += 1u64 << 31;
                }
                s.bins.push(b);
            }
        }
        s.bins.sort_unstable_by_key(|b| b.id);
        s.app_reserve0 = if self.bit() {
            Amount::zero()
        } else {
            Amount(self.amount(255))
        };
        s.app_reserve1 = if self.bit() {
            Amount::zero()
        } else {
            Amount(self.amount(255))
        };
        for b in s.bins.iter().chain(&s.detached_active) {
            s.app_reserve0.0 += &b.reserve0.0;
            s.app_reserve1.0 += &b.reserve1.0;
        }
        s.max_bins = n + u32::from(detached) + self.u32(960);
        s.max_tree_words = 84 + self.u32(940);
        s.max_steps = if wide && self.bit() {
            1 + self.u32(n)
        } else {
            41 + self.u32(4055)
        };
        rebuild(&mut p);
        p
    }
}

// A positive fee consumes a one-unit input by ceiling. Use the favorable
// outer price, leave the opposite protocol fee random, and keep both ledgers.
fn make_unit_executable(p: &mut Pool, left: bool) {
    let s = p.infinity_bin.as_mut().unwrap();
    s.lp_fee = 0;
    let edge = if left {
        s.bins.last_mut()
    } else {
        s.bins.first_mut()
    }
    .unwrap();
    let active = match &mut s.detached_active {
        Some(b) => {
            b.id = if left { edge.id + 1 } else { edge.id - 1 };
            b
        }
        None => edge,
    };
    s.active_id = active.id;
    if left {
        assert!(active.id > MID);
        s.protocol_fee0 = 0;
        active.reserve1.0 += 1u8;
        s.app_reserve1.0 += 1u8;
    } else {
        assert!(active.id < MID);
        s.protocol_fee1 = 0;
        active.reserve0.0 += 1u8;
        s.app_reserve0.0 += 1u8;
    }
    rebuild(p);
}

#[derive(Default, Debug)]
struct Cell {
    success: usize,
    crossed: usize,
    three_fills: usize,
    unit: usize,
    unit_rejected: usize,
    maximum: usize,
    below: usize,
    above_rejected: usize,
    tight: usize,
    short: usize,
    wrapped: usize,
    stayed: usize,
    departed: usize,
}

#[test]
fn full_ledger_matrix() {
    calibrated();
    let mut rng = Rng::new(0x0bee_1ed6_e232_15ac);
    let mut seen = BTreeSet::new();
    let mut counts = BTreeMap::<_, Cell>::new();
    let mut dust_errors = BTreeMap::new();
    for _ in 0..7680 {
        let (hooked, detached) = (rng.bit(), rng.bit());
        let (left, exact_out) = (rng.bit(), rng.bit());
        let kind = rng.u32(4);
        let mut p = rng.pool(hooked, detached);
        let mut tight = false;
        let amount = match kind {
            0 => {
                if !hooked && !exact_out {
                    make_unit_executable(&mut p, left);
                }
                BigUint::one()
            }
            1..=3 => {
                let cap = model::capacity(&p, left, exact_out);
                // Both outermost bins have nontrivial output. Each full
                // traversal visits the start plus every strict successor.
                if kind != 3 && rng.bit() {
                    let s = p.infinity_bin.as_mut().unwrap();
                    let visits = s
                        .bins
                        .iter()
                        .filter(|b| {
                            if left {
                                b.id < s.active_id
                            } else {
                                b.id > s.active_id
                            }
                        })
                        .count();
                    s.max_steps = 1 + u32::try_from(visits).unwrap();
                    tight = true;
                }
                cap + kind - 2u32
            }
            _ => {
                let cap = model::capacity(&p, left, exact_out);
                rng.amount(128) % cap + 1u8
            }
        };
        assert!(seen.insert(p.pool_id.clone()), "replayed pool identity");
        let c = counts
            .entry((hooked, detached, exact_out, left))
            .or_default();
        match check(&p, &amount, left, exact_out) {
            Ok(q) => {
                assert_ne!(kind, 3, "maximum + 1 must fail");
                assert!(kind != 0 || !hooked || exact_out);
                c.success += 1;
                c.crossed += usize::from(q.filled >= 2);
                c.three_fills += usize::from(q.filled >= 3);
                c.unit += usize::from(kind == 0);
                c.below += usize::from(kind == 1);
                c.maximum += usize::from(kind == 2);
                let before = p.infinity_bin.as_ref().unwrap();
                let after = q.swap.next_pool.infinity_bin.as_ref().unwrap();
                let wrapped = if left {
                    after.protocol_fees0 < before.protocol_fees0
                } else {
                    after.protocol_fees1 < before.protocol_fees1
                };
                c.wrapped += usize::from(wrapped);
                if detached {
                    if before.active_id == after.active_id {
                        let b = after.detached_active.as_ref().unwrap();
                        assert_eq!(b.id, before.active_id);
                        assert_eq!(b.total_shares.0, BigUint::from(1000u32));
                        c.stayed += 1;
                    } else {
                        assert!(after.detached_active.is_none());
                        c.departed += 1;
                    }
                }
                if tight {
                    assert_eq!(q.steps, before.max_steps);
                    c.tight += 1;
                    p.infinity_bin.as_mut().unwrap().max_steps -= 1;
                    assert_eq!(
                        check(&p, &amount, left, exact_out).unwrap_err(),
                        "INFINITY_BIN_STEP_BUDGET"
                    );
                    c.short += 1;
                }
            }
            Err(code) => match kind {
                0 if hooked && !exact_out => {
                    assert_eq!(code, "SINGLETON_HOOK_INPUT_TOO_SMALL");
                    c.unit_rejected += 1;
                }
                3 => {
                    assert_eq!(code, "INFINITY_BIN_OUT_OF_LIQUIDITY");
                    c.above_rejected += 1;
                }
                4 if !exact_out => {
                    assert!(matches!(
                        code,
                        "SINGLETON_HOOK_INPUT_TOO_SMALL"
                            | "SINGLETON_HOOK_OUTPUT_TOO_SMALL"
                            | "INFINITY_BIN_ZERO_OUTPUT"
                    ));
                    *dust_errors.entry(code).or_insert(0usize) += 1;
                }
                _ => panic!("unexpected rejection {code} kind={kind} amount={amount}"),
            },
        }
    }
    println!("(hooked, detached, exact_out, left), distinct pools={}, partial rejections={dust_errors:?}", seen.len());
    assert_eq!(counts.len(), 16);
    for (key @ (hooked, detached, exact_out, _), c) in counts {
        println!("{key:?} {c:?}");
        assert!(c.success >= 200 && c.crossed >= 50 && c.three_fills >= 50);
        assert!(c.maximum >= 50 && c.below >= 50 && c.above_rejected >= 50);
        if hooked && !exact_out {
            assert!(c.unit_rejected >= 50);
        } else {
            assert!(c.unit >= 50);
        }
        assert!(c.wrapped >= 10 && c.tight >= 50 && c.short == c.tight);
        if detached {
            assert!(c.stayed > 0 && c.departed >= 50);
        }
    }
}

#[test]
fn wide_and_sparse() {
    calibrated();
    let mut rng = Rng::new(0x4e73_6911_e70c_1205);
    let mut sizes = BTreeSet::new();
    let mut errors = BTreeMap::new();
    let mut shapes = [0usize; 4];
    let mut extreme_ok = [0usize; 2];
    let mut surplus = [0usize; 4];
    let mut distinct = 0;
    let mut endpoints = [[0usize; 2]; 4];
    let (mut successes, mut large_reserves) = (0, 0);
    for _ in 0..1024 {
        let (hooked, detached) = (rng.bit(), rng.bit());
        let (left, exact_out) = (rng.bit(), rng.bit());
        let p = rng.generate(hooked, detached, true);
        let s = p.infinity_bin.as_ref().unwrap();
        sizes.insert(s.bins.len());
        for (counts, (v, min, max)) in endpoints.iter_mut().zip([
            (s.bin_step, 1, 100),
            (s.lp_fee, 0, 100_000),
            (s.protocol_fee0, 0, 4000),
            (s.protocol_fee1, 0, 4000),
        ]) {
            counts[0] += usize::from(v == min);
            counts[1] += usize::from(v == max);
        }
        let bins = s.bins.iter().chain(&s.detached_active);
        let x: BigUint = bins.clone().map(|b| &b.reserve0.0).sum();
        let y: BigUint = bins.map(|b| &b.reserve1.0).sum();
        assert!(s.app_reserve0.0 >= x && s.app_reserve1.0 >= y);
        let mask = usize::from(s.app_reserve0.0 > x) + 2 * usize::from(s.app_reserve1.0 > y);
        surplus[mask] += 1;
        distinct += usize::from(
            s.manager_code_sha256 != s.vault_code_sha256
                && s.token0_code_sha256 != s.token1_code_sha256
                && s.block_number != s.timestamp
                && s.lp_fee != s.protocol_fee0
                && s.lp_fee != s.protocol_fee1
                && s.protocol_fee0 != s.protocol_fee1
                && s.protocol_fees0 != s.protocol_fees1
                && s.app_reserve0 != s.app_reserve1
                && s.bins.iter().any(|b| {
                    b.reserve0 != b.reserve1
                        && b.total_shares != b.reserve0
                        && b.total_shares != b.reserve1
                }),
        );
        if let Some(b) = &s.detached_active {
            shapes
                [usize::from(b.reserve0.0.is_zero()) + 2 * usize::from(b.reserve1.0.is_zero())] +=
                1;
        }
        large_reserves += s
            .bins
            .iter()
            .filter(|b| b.reserve0.0.bits() == 128 || b.reserve1.0.bits() == 128)
            .count();
        let amount = rng.amount(128);
        match check(&p, &amount, left, exact_out) {
            Ok(q) => {
                successes += 1;
                if s.active_id == 1 || s.active_id == LAST {
                    assert!(q.steps > 1);
                    extreme_ok[usize::from(s.active_id == LAST)] += 1;
                }
            }
            Err(code) => *errors.entry(code).or_insert(0usize) += 1,
        }
    }
    println!("wide successes={successes} extreme crossings={extreme_ok:?} tree sizes={} 128-bit reserves={large_reserves} detached shapes={shapes:?} errors={errors:?}", sizes.len());
    println!("distinct adjacent fields={distinct} Vault surplus masks={surplus:?} endpoints (step, LP, protocol0, protocol1)={endpoints:?}");
    assert!(distinct >= 500 && surplus.iter().all(|&n| n >= 100));
    assert!(endpoints.iter().flatten().all(|&n| n >= 50));
    assert_eq!(sizes.len(), 40);
    assert!(large_reserves >= 100 && shapes.iter().all(|&n| n >= 10));
    assert!(successes >= 50 && extreme_ok.iter().all(|&n| n > 0));
    assert!(errors["INFINITY_BIN_PRICE_RANGE"] >= 10);
}

#[test]
fn sequential_swaps() {
    calibrated();
    let mut rng = Rng::new(0x7590_a821_f16f_3440);
    let mut lengths = [0usize; 3];
    let (mut successes, mut rejects, mut reversals) = (0, 0, 0);
    for _ in 0..128 {
        let (hooked, detached) = (rng.bit(), rng.bit());
        let mut p = rng.pool(hooked, detached);
        let length = 4 + rng.u32(2);
        let fault = rng.bit().then(|| rng.u32(length - 1));
        let mut ok = 0;
        let mut previous = None;
        for i in 0..length {
            let (left, exact_out) = (rng.bit(), rng.bit());
            let amount = if fault == Some(i) {
                (BigUint::one() << 127usize) + 1u8 + rng.u32(65535)
            } else {
                BigUint::from(65536 + rng.u32(65535))
            };
            match check(&p, &amount, left, exact_out) {
                Ok(q) => {
                    assert_ne!(fault, Some(i));
                    p = q.swap.next_pool;
                    reversals += usize::from(previous == Some(!left));
                    previous = Some(left);
                    ok += 1;
                }
                Err(code) => {
                    assert_eq!(fault, Some(i), "unexpected {code}");
                    assert_eq!(
                        code,
                        if hooked && !exact_out {
                            "INFINITY_BIN_INT128_RANGE"
                        } else {
                            "INFINITY_BIN_INPUT"
                        }
                    );
                    rejects += 1;
                }
            }
            // Only the chain advances after a rejected trade.
            let s = p.infinity_bin.as_mut().unwrap();
            s.timestamp += u64::from(1 + rng.u32(60));
            s.block_number += u64::from(1 + rng.u32(5));
            s.block_hash = format!("0x{}", rng.hash());
        }
        assert!(ok >= 3);
        successes += ok;
        lengths[(length - 4) as usize] += 1;
    }
    println!("sequences by length 4/5/6={lengths:?} successes={successes} rejections={rejects} reversals={reversals}");
    assert!(lengths.iter().sum::<usize>() >= 100 && lengths.iter().all(|&n| n > 0));
    assert!(rejects > 0 && reversals >= 100);
}
