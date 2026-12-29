//! Independent BentoBox/Trident share reference.
//! No fixed Trident differential corpus exists in this crate.

use num_bigint::BigUint;
use num_traits::{ToPrimitive, Zero};
use xone_domain::{
    trident::{BentoTokenState, ContractIdentity, TridentState, ADAPTER, PROFILE},
    Amount, Pool, PoolData,
};
use xone_protocol_math::trident_constant_product::quote_pool;

#[derive(Clone, Copy)]
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
    fn range(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}
#[derive(Clone, Copy)]
struct V {
    reserve: u128,
    balance: u128,
    elastic: u128,
    base: u128,
    liquid: u128,
}
#[derive(Clone, Copy)]
struct S {
    v: [V; 2],
    fee: u128,
}
struct Q {
    input: u128,
    output: u128,
    next: S,
}
fn shares(v: V, amount: u128, up: bool) -> u128 {
    if v.elastic == 0 {
        amount
    } else {
        let n = BigUint::from(amount) * v.base;
        let q = &n / v.elastic;
        let r = up && !(&n % v.elastic).is_zero();
        (q + u8::from(r)).to_u128().unwrap()
    }
}
fn amount(v: V, shares: u128, up: bool) -> u128 {
    if v.base == 0 {
        shares
    } else {
        let n = BigUint::from(shares) * v.elastic;
        let q = &n / v.base;
        let r = up && !(&n % v.base).is_zero();
        (q + u8::from(r)).to_u128().unwrap()
    }
}
fn reference_in(s: S, input: u128, zero: bool) -> Result<Q, &'static str> {
    let from = usize::from(!zero);
    let to = 1 - from;
    let mut v = s.v;
    let in_shares = shares(v[from], input, false);
    if in_shares == 0 || v[from].base + in_shares < 1000 {
        return Err("TRIDENT_BENTO_ZERO_DEPOSIT");
    }
    v[from].base += in_shares;
    v[from].elastic += input;
    v[from].liquid += input;
    let mut balances = [v[0].balance, v[1].balance];
    balances[from] += in_shares;
    let received = balances[from] - s.v[from].reserve;
    let adjusted = received * (10_000 - s.fee);
    let denominator = s.v[from].reserve * 10_000 + adjusted;
    let out_shares = adjusted * s.v[to].reserve / denominator;
    if out_shares == 0 {
        return Err("INSUFFICIENT_OUTPUT");
    }
    balances[to] -= out_shares;
    let output = amount(v[to], out_shares, false);
    if output == 0 {
        return Err("INSUFFICIENT_OUTPUT");
    }
    v[to].base -= out_shares;
    v[to].elastic -= output;
    v[to].liquid -= output;
    v[from].reserve = balances[from];
    v[to].reserve = balances[to];
    v[from].balance = balances[from];
    v[to].balance = balances[to];
    Ok(Q {
        input,
        output,
        next: S { v, fee: s.fee },
    })
}
fn reference_out(s: S, target: u128, zero: bool) -> Result<Q, &'static str> {
    if target == 0 {
        return Err("TRIDENT_SHARE_TARGET");
    }
    let from = usize::from(!zero);
    let to = 1 - from;
    let target_shares = shares(s.v[to], target, true);
    if target_shares >= s.v[to].reserve {
        return Err("TRIDENT_SHARE_TARGET");
    }
    let numerator = s.v[from].reserve * target_shares * 10_000;
    let denominator = (s.v[to].reserve - target_shares) * (10_000 - s.fee);
    let needed = numerator.div_ceil(denominator);
    let prefunded = s.v[from].balance - s.v[from].reserve;
    let input_shares = needed.saturating_sub(prefunded).max(1);
    let input = amount(s.v[from], input_shares, true);
    reference_in(s, input, zero)
}
fn pool(s: S) -> Pool {
    let id = |a: &str| ContractIdentity {
        address: a.into(),
        code_sha256: "11".repeat(32),
    };
    let token = |v: V| BentoTokenState {
        token_code_sha256: "22".repeat(32),
        implementation: None,
        reserve_shares: Amount(v.reserve.into()),
        balance_shares: Amount(v.balance.into()),
        elastic: Amount(v.elastic.into()),
        base: Amount(v.base.into()),
        liquid_balance: Amount(v.liquid.into()),
        price_cumulative_last: Amount::zero(),
    };
    PoolData {
        trident_constant_product: Some(TridentState {
            pool_code_sha256: "33".repeat(32),
            factory: id("0x0000000000000000000000000000000000000003"),
            master_deployer: id("0x0000000000000000000000000000000000000004"),
            bento_box: id("0x0000000000000000000000000000000000000005"),
            tokens: [token(s.v[0]), token(s.v[1])],
            fee: s.fee as u32,
            twap: false,
            block_timestamp_last: 0,
            block_hash: format!("0x{}", "44".repeat(32)),
            timestamp_ms: 0,
        }),
        pancake_lm: None,
        pancake_bsc_lm: None,
        slipstream_context: None,
        lfj: None,
        meteora: None,
        pump: None,
        infinity_bin: None,
        singleton_advanced: None,
        multi_asset: None,
        weighted: None,
        raydium_clmm: None,
        orca_whirlpool: None,
        raydium_cpmm: None,
        singleton_cl: None,
        stable: None,
        v2: None,
        v3: None,
        chain_key: "evm:1".into(),
        pool_id: "0x0000000000000000000000000000000000000006".into(),
        token0: "0x0000000000000000000000000000000000000001".into(),
        token1: "0x0000000000000000000000000000000000000002".into(),
        reserve0: Amount::zero(),
        reserve1: Amount::zero(),
        fee_numerator: s.fee as u64,
        fee_denominator: 10_000,
        adapter_version: ADAPTER.into(),
        token_behavior: "standard".into(),
        protocol: PROFILE.into(),
    }
    .into()
}
fn random_state(r: &mut Rng) -> S {
    let mk = |r: &mut Rng| {
        let reserve = 100_000 + r.range(2_000_000) as u128;
        let donation = r.range(100_000) as u128;
        let balance = reserve + donation;
        let base = balance + r.range(200_000) as u128 + 1_000;
        let elastic = base * (1 + r.range(4) as u128) + r.range(10_000) as u128;
        V {
            reserve,
            balance,
            elastic,
            base,
            liquid: elastic + 100_000,
        }
    };
    S {
        v: [mk(r), mk(r)],
        fee: r.range(9_999) as u128,
    }
}
fn assert_token(actual: &BentoTokenState, expected: V) {
    assert_eq!(actual.reserve_shares.0, expected.reserve.into());
    assert_eq!(actual.balance_shares.0, expected.balance.into());
    assert_eq!(actual.elastic.0, expected.elastic.into());
    assert_eq!(actual.base.0, expected.base.into());
    assert_eq!(actual.liquid_balance.0, expected.liquid.into());
    assert_eq!(actual.price_cumulative_last, Amount::zero());
}
fn assert_trident_state(actual: &TridentState, expected: S) {
    assert_eq!(actual.fee, expected.fee as u32);
    assert!(!actual.twap);
    assert_eq!(actual.block_timestamp_last, 0);
    assert_eq!(actual.timestamp_ms, 0);
    assert_eq!(actual.block_hash, format!("0x{}", "44".repeat(32)));
    assert_token(&actual.tokens[0], expected.v[0]);
    assert_token(&actual.tokens[1], expected.v[1]);
    let expected_pool = pool(expected);
    let expected_state = expected_pool.trident_constant_product.as_ref().unwrap();
    assert_eq!(actual, expected_state);
}

fn max_target(s: S, zero: bool) -> u128 {
    let to = usize::from(zero);
    let mut target = amount(s.v[to], s.v[to].reserve - 1, false);
    while target > 0 && reference_out(s, target, zero).is_err() {
        target -= 1;
    }
    target
}

fn assert_exact_out(pool: &Pool, s: S, target: u128, zero: bool) {
    let expected = reference_out(s, target, zero).unwrap();
    let actual = quote_pool(pool, &Amount(target.into()), zero, true).unwrap();
    assert_eq!(actual.consumed_in.0, expected.input.into());
    assert_eq!(actual.amount_out.0, expected.output.into());
    let forward = reference_in(s, expected.input, zero).unwrap();
    assert!(forward.output >= target);
    if expected.input > 0 {
        match reference_in(s, expected.input - 1, zero) {
            Ok(previous) => assert!(previous.output < target),
            Err(code) => {
                let from = usize::from(!zero);
                let previous_shares = shares(s.v[from], expected.input - 1, false);
                let expected_code =
                    if previous_shares == 0 || s.v[from].base + previous_shares < 1000 {
                        "TRIDENT_BENTO_ZERO_DEPOSIT"
                    } else {
                        "INSUFFICIENT_OUTPUT"
                    };
                assert_eq!(code, expected_code);
            }
        }
    }
    assert_trident_state(
        actual.next_pool.trident_constant_product.as_ref().unwrap(),
        forward.next,
    );
}

fn arbitrary_trident_max(s: S, zero: bool) -> u128 {
    let to = usize::from(zero);
    let mut lo = 1u128;
    let mut hi = amount(s.v[to], s.v[to].reserve.saturating_sub(1), false);
    let mut best = 0u128;
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        if reference_out(s, mid, zero).is_ok() {
            best = mid;
            lo = mid.saturating_add(1);
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    best
}

fn arbitrary_log_target(r: &mut Rng, max: u128) -> u128 {
    let bits = 128 - max.leading_zeros();
    let exponent = r.range(u64::from(bits.saturating_sub(1))) as u32;
    let low = 1u128 << exponent;
    let high = if exponent + 1 >= 128 {
        max
    } else {
        max.min((1u128 << (exponent + 1)) - 1)
    };
    if high < low {
        max
    } else {
        low + u128::from(r.range((high - low + 1).min(u128::from(u64::MAX)) as u64))
    }
}

#[test]
fn trident_arbitrary_exact_out_targets_use_independent_capacity() {
    let mut r = Rng(0x5a17_0b1e_2026_1229);
    let mut successful = [0usize; 2];
    let mut rejected = [0usize; 2];
    let mut errors: [std::collections::BTreeMap<&'static str, usize>; 2] = [
        std::collections::BTreeMap::new(),
        std::collections::BTreeMap::new(),
    ];
    for (d, zero) in [true, false].into_iter().enumerate() {
        for _ in 0..40 {
            let s = random_state(&mut r);
            let p = pool(s);
            p.validate().unwrap();
            let max = arbitrary_trident_max(s, zero);
            assert!(max > 8, "capacity too small for arbitrary target campaign");
            let targets = [
                arbitrary_log_target(&mut r, max),
                (max / 8).max(1),
                (max / 4).max(1),
                max,
                max.saturating_add(1),
            ];
            for target in targets {
                let expected = reference_out(s, target, zero);
                let actual = xone_protocol_math::quote_exact_out(&p, &Amount(target.into()), zero);
                match (expected, actual) {
                    (Ok(expected), Ok(actual)) => {
                        assert!(actual.amount_out.0 >= target.into());
                        assert_eq!(actual.amount_in.0, expected.input.into());
                        let forward_ref = reference_in(s, expected.input, zero).unwrap();
                        let forward = xone_protocol_math::quote_exact_in(
                            &p,
                            &Amount(expected.input.into()),
                            zero,
                        )
                        .unwrap();
                        assert_eq!(forward.amount_out.0, forward_ref.output.into());
                        assert!(forward.amount_out.0 >= target.into());
                        if expected.input > 0 {
                            match (
                                reference_in(s, expected.input - 1, zero),
                                xone_protocol_math::quote_exact_in(
                                    &p,
                                    &Amount((expected.input - 1).into()),
                                    zero,
                                ),
                            ) {
                                (Ok(r), Ok(a)) => {
                                    assert!(r.output < target);
                                    assert!(a.amount_out.0 < target.into());
                                }
                                (Err(code), Err(actual)) => assert_eq!(actual.0, code),
                                (Err(code), Ok(_)) => panic!("ExactIn predecessor accepted {code}"),
                                (Ok(_), Err(error)) => {
                                    panic!("ExactIn predecessor rejected {}", error.0)
                                }
                            }
                        }
                        let forward_pool = pool(forward_ref.next);
                        assert_eq!(actual.next_pool, forward_pool);
                        successful[d] += 1;
                    }
                    (Err(code), Err(actual)) => {
                        assert_eq!(actual.0, code);
                        *errors[d].entry(code).or_default() += 1;
                        rejected[d] += 1;
                    }
                    (Err(code), Ok(_)) => panic!("reference rejected {code}, production accepted"),
                    (Ok(_), Err(error)) => {
                        panic!("reference accepted, production rejected {}", error.0)
                    }
                }
            }
        }
        eprintln!(
            "trident arbitrary zero_for_one={zero} successful={} rejected={} errors={:?}",
            successful[d], rejected[d], errors[d]
        );
        assert!(successful[d] >= 150);
    }
}

#[test]
fn trident_random_bento_ratios_donations_exact_in_out_and_sequences() {
    let mut r = Rng(0x7c0ffee);
    let mut success = [0usize; 2];
    let mut exact = [0usize; 2];
    let mut rejected = 0;
    let mut zero_rejected = 0;
    let mut target_rejected = 0;
    let mut dust_rejected = 0;
    let mut illegal_rejected = 0;
    let mut overflow_rejected = 0;
    let mut same_sequences = [0usize; 2];
    let mut reverse_sequences = [0usize; 2];
    let mut max_target_success = [0usize; 2];
    let mut error_counts: std::collections::BTreeMap<&'static str, usize> =
        std::collections::BTreeMap::new();
    for zero in [true, false] {
        for _ in 0..10 {
            let s = random_state(&mut r);
            let p = pool(s);
            let er = reference_in(s, 0, zero);
            let ar = quote_pool(&p, &Amount::zero(), zero, false);
            match (er, ar) {
                (Err(code), Err(actual)) => {
                    assert_eq!(actual.0, code);
                    rejected += 1;
                    zero_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
                (Ok(_), Ok(_)) => panic!("expected rejection"),
            }
            let er = reference_out(s, 0, zero);
            let ar = quote_pool(&p, &Amount::zero(), zero, true);
            match (er, ar) {
                (Err(code), Err(actual)) => {
                    assert_eq!(actual.0, code);
                    rejected += 1;
                    target_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
                (Ok(_), Ok(_)) => panic!("expected rejection"),
            }
        }
    }
    for (d, zero) in [true, false].into_iter().enumerate() {
        for _ in 0..20 {
            let s = random_state(&mut r);
            let target = max_target(s, zero);
            assert!(target > 0);
            assert_exact_out(&pool(s), s, target, zero);
            max_target_success[d] += 1;
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let mut s = random_state(&mut r);
            let from = usize::from(!zero);
            s.v[from] = V {
                reserve: 1_000,
                balance: 1_000,
                elastic: 1_000_000_000_000_000_000,
                base: 1_000,
                liquid: 1_000_000_000_000_000_000,
            };
            let p = pool(s);
            let expected = reference_in(s, 1, zero);
            let actual = quote_pool(&p, &Amount(1u64.into()), zero, false);
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    assert_eq!(code, "TRIDENT_BENTO_ZERO_DEPOSIT");
                    assert_eq!(actual.0, code);
                    rejected += 1;
                    dust_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
                (Ok(_), Ok(_)) => panic!("expected dust rejection"),
            }
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let mut s = random_state(&mut r);
            s.fee = 10_001;
            let p = pool(s);
            let expected = "TRIDENT_STATE";
            let actual = quote_pool(&p, &Amount(1u64.into()), zero, false);
            assert_eq!(actual.unwrap_err().0, expected);
            rejected += 1;
            illegal_rejected += 1;
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let s = random_state(&mut r);
            let wide = Amount(BigUint::from(1u8) << 128usize);
            let expected = "TRIDENT_BENTO_TOTAL_WIDTH";
            let actual = quote_pool(&pool(s), &wide, zero, false);
            assert_eq!(actual.unwrap_err().0, expected);
            rejected += 1;
            overflow_rejected += 1;
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let s = random_state(&mut r);
            let p = pool(s);
            let to = usize::from(zero);
            let target = amount(s.v[to], s.v[to].reserve, true) + 1;
            let er = reference_out(s, target, zero);
            let ar = quote_pool(&p, &Amount(target.into()), zero, true);
            match (er, ar) {
                (Err(code), Err(actual)) => {
                    assert_eq!(actual.0, code);
                    rejected += 1;
                    target_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
                (Ok(_), Ok(_)) => panic!("expected target rejection"),
            }
        }
    }
    for _ in 0..260 {
        for (d, zero) in [true, false].into_iter().enumerate() {
            let s = random_state(&mut r);
            let p = pool(s);
            let input = if r.range(10) == 0 {
                1
            } else {
                1_000 + r.range(300_000) as u128
            };
            let er = reference_in(s, input, zero);
            let ar = quote_pool(&p, &Amount(input.into()), zero, false);
            match (er, ar) {
                (Ok(e), Ok(q)) => {
                    assert_eq!(q.amount_out.0, e.output.into());
                    assert_eq!(q.consumed_in.0, input.into());
                    let ts = q.next_pool.trident_constant_product.as_ref().unwrap();
                    assert_trident_state(ts, e.next);
                    success[d] += 1;
                    let target = 1 + r.range(20_000) as u128;
                    let eo = reference_out(s, target, zero);
                    let aq = quote_pool(&p, &Amount(target.into()), zero, true);
                    match (eo, aq) {
                        (Ok(eo), Ok(aq)) => {
                            assert_eq!(aq.consumed_in.0, eo.input.into());
                            assert_eq!(aq.amount_out.0, eo.output.into());
                            assert!(aq.amount_out.0 >= target.into());
                            let forward = reference_in(s, eo.input, zero).unwrap();
                            assert!(forward.output >= target);
                            if eo.input > 0 {
                                let previous = reference_in(s, eo.input - 1, zero);
                                match previous {
                                    Ok(previous) => assert!(previous.output < target),
                                    Err(code) => {
                                        let from = usize::from(!zero);
                                        let previous_shares =
                                            shares(s.v[from], eo.input - 1, false);
                                        let expected = if previous_shares == 0
                                            || s.v[from].base + previous_shares < 1000
                                        {
                                            "TRIDENT_BENTO_ZERO_DEPOSIT"
                                        } else {
                                            "INSUFFICIENT_OUTPUT"
                                        };
                                        assert_eq!(code, expected);
                                    }
                                }
                            }
                            let ts = aq.next_pool.trident_constant_product.as_ref().unwrap();
                            assert_trident_state(ts, eo.next);
                            exact[d] += 1
                        }
                        (Err(code), Err(actual)) => assert_eq!(actual.0, code),
                        (Err(code), Ok(_)) => panic!("expected {code}"),
                        (Ok(_), Err(e)) => panic!("unexpected {e}"),
                    };
                    if same_sequences[d] < 100 {
                        let second = 1_000 + r.range(300_000) as u128;
                        let er2 = reference_in(e.next, second, zero);
                        let aq2 = quote_pool(&q.next_pool, &Amount(second.into()), zero, false);
                        match (er2, aq2) {
                            (Ok(er2), Ok(aq2)) => {
                                assert_eq!(aq2.consumed_in.0, er2.input.into());
                                assert_eq!(aq2.amount_out.0, er2.output.into());
                                assert_trident_state(
                                    aq2.next_pool.trident_constant_product.as_ref().unwrap(),
                                    er2.next,
                                );
                                same_sequences[d] += 1;
                            }
                            (Err(code), Err(actual)) => assert_eq!(actual.0, code),
                            (Err(code), Ok(_)) => panic!("expected same second {code}"),
                            (Ok(_), Err(error)) => panic!("unexpected same second {error}"),
                        }
                    }
                    if reverse_sequences[d] < 50 {
                        let second = 1_000 + r.range(300_000) as u128;
                        let er2 = reference_in(e.next, second, !zero);
                        let aq2 = quote_pool(&q.next_pool, &Amount(second.into()), !zero, false);
                        match (er2, aq2) {
                            (Ok(er2), Ok(aq2)) => {
                                assert_eq!(aq2.consumed_in.0, er2.input.into());
                                assert_eq!(aq2.amount_out.0, er2.output.into());
                                assert_trident_state(
                                    aq2.next_pool.trident_constant_product.as_ref().unwrap(),
                                    er2.next,
                                );
                                reverse_sequences[d] += 1;
                            }
                            (Err(code), Err(actual)) => assert_eq!(actual.0, code),
                            (Err(code), Ok(_)) => panic!("expected reverse second {code}"),
                            (Ok(_), Err(error)) => panic!("unexpected reverse second {error}"),
                        }
                    }
                }
                (Err(code), Err(actual)) => {
                    *error_counts.entry(code).or_default() += 1;
                    rejected += 1;
                    assert_eq!(actual.0, code)
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
            }
        }
    }
    println!("Trident exact-in={success:?} exact-out={exact:?} same_sequences={same_sequences:?} reverse_sequences={reverse_sequences:?} max_targets={max_target_success:?} rejected={rejected} zero={zero_rejected} target={target_rejected} dust={dust_rejected} illegal={illegal_rejected} overflow={overflow_rejected} errors={error_counts:?}");
    assert!(success.into_iter().all(|n| n >= 200));
    assert!(exact.into_iter().all(|n| n >= 200));
    assert!(same_sequences.into_iter().all(|n| n >= 100));
    assert!(reverse_sequences.into_iter().all(|n| n >= 50));
    assert!(max_target_success.into_iter().all(|n| n >= 20));
    assert!(rejected >= 10);
    assert!(zero_rejected >= 10 && target_rejected >= 10);
    assert!(dust_rejected >= 10 && illegal_rejected >= 10 && overflow_rejected >= 10);
}
