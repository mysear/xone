//! Fixed-seed arbitrary-target coverage for the Curve ExactOut kernels.
//! The independent reference is the existing differential model.  This suite
//! deliberately chooses targets between exact-in outputs so surplus rounding
//! is exercised instead of only replaying exact hits.
use num_bigint::BigUint;
use num_traits::{One, Zero};
use xone_domain::Amount;
use xone_protocol_math::{curve_multi, curve_plain};

type N = BigUint;
#[path = "curve_random_differential/reference.rs"]
mod reference;

#[derive(Clone, Copy)]
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    }
}

fn rate(decimals: u32) -> N {
    N::from(10u8).pow(36 - decimals)
}

fn pool(rng: &mut Rng, n: usize, decimals: &[u32]) -> (Vec<N>, Vec<N>) {
    let mut balances = Vec::with_capacity(n);
    let mut rates = Vec::with_capacity(n);
    for &dec in decimals {
        // Select the reserve magnitude by decade, then an independent
        // mantissa. This gives log-uniform, deliberately imbalanced states.
        let decade = rng.next() % 4;
        let mantissa = 1 + rng.next() % 9;
        balances.push(N::from(mantissa) * N::from(10u8).pow(dec + decade as u32));
        rates.push(rate(dec));
    }
    (balances, rates)
}

fn target(rng: &mut Rng, out: &N) -> Option<N> {
    if out.is_zero() {
        return None;
    }
    let span = (out / 17u8).max(N::one());
    let delta = N::from(rng.next()) % span;
    Some(if delta >= *out { N::one() } else { out - delta })
}

fn check_bound<F>(input: &N, target: &N, mut quote: F, non_monotonic: &mut usize)
where
    F: FnMut(&N) -> xone_domain::Result<N>,
{
    if input.is_zero() {
        return;
    }
    let previous = input - 1u8;
    match quote(&previous) {
        Ok(out) if out < *target => {}
        Ok(_) => *non_monotonic += 1,
        Err(e) if e.0 == "CURVE_INPUT_DUST" => {}
        Err(e) => panic!("previous-input quote failed: {e:?}"),
    }
}

fn multi_pool_from_sample(sample: &serde_json::Value, protocol: &str) -> xone_domain::Pool {
    let digest = "a".repeat(64);
    let assets: Vec<_> = sample["balances"]
        .as_array()
        .unwrap()
        .iter()
        .zip(sample["rates"].as_array().unwrap())
        .enumerate()
        .map(|(index, (balance, scaling))| {
            serde_json::json!({
                "token": format!("0x{:040x}", index + 1),
                "balance": balance,
                "scaling": scaling,
                "code_sha256": digest
            })
        })
        .collect();
    serde_json::from_value(serde_json::json!({
        "chain_key":"evm:31337","pool_id":"0x000000000000000000000000000000000000000f",
        "protocol":protocol,"adapter_version":format!("{protocol}/factory-1"),"token_behavior":"standard",
        "token0":assets[0]["token"],"token1":assets[1]["token"],"reserve0":assets[0]["balance"],"reserve1":assets[1]["balance"],
        "fee_numerator":sample["fee"].as_str().unwrap().parse::<u64>().unwrap(),"fee_denominator":10_000_000_000u64,
        "multi_asset":{"assets":assets,"code_sha256":digest,"vault":"","vault_code_sha256":"","pool_id":"","weights":[],
            "amplification":sample["amp"],"admin_fee":5_000_000_000u64}
    }))
    .unwrap()
}

fn public_plain_multi_surplus_samples(model: &str, protocol: &str, seed: u64) {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/curve-multi-quotes.json"
    ))
    .unwrap();
    let sample = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["model"] == model && case["expected"]["amount_out"] != "0")
        .unwrap();
    let mut pool = multi_pool_from_sample(sample, protocol);
    let (reserve0, reserve1) = {
        let state = pool.multi_asset.as_mut().unwrap();
        state.assets[0].balance = Amount::checked(N::from(1_000_000u64)).unwrap();
        state.assets[0].scaling = Amount::checked(N::from(10u8).pow(30)).unwrap();
        for asset in &mut state.assets[1..] {
            asset.balance = Amount::checked(N::from(1_000_000_000_000_000_000u64)).unwrap();
            asset.scaling = Amount::checked(N::from(10u8).pow(18)).unwrap();
        }
        (
            state.assets[0].balance.clone(),
            state.assets[1].balance.clone(),
        )
    };
    pool.reserve0 = reserve0;
    pool.reserve1 = reserve1;
    let assets = pool.multi_asset.as_ref().unwrap().assets.clone();
    let balances: Vec<N> = assets.iter().map(|asset| asset.balance.0.clone()).collect();
    let rates: Vec<N> = assets.iter().map(|asset| asset.scaling.0.clone()).collect();
    let amp = pool.multi_asset.as_ref().unwrap().amplification.0.clone();
    let fee = N::from(pool.fee_numerator);
    let admin = N::from(pool.multi_asset.as_ref().unwrap().admin_fee);
    let mut rng = Rng(seed);
    let mut surplus = 0usize;
    for _ in 0..300 {
        if surplus >= 30 {
            break;
        }
        let input = (&balances[0] / N::from(20u64 + rng.next() % 100)).max(N::one());
        let exact_in = match xone_protocol_math::quote_exact_in(&pool, &Amount(input.clone()), true)
        {
            Ok(q) if q.amount_out.0 > N::one() => q,
            _ => continue,
        };
        let span = (&exact_in.amount_out.0 / 2u8).max(N::one());
        let delta = (N::from(rng.next()) % span) + 1u8;
        if delta >= exact_in.amount_out.0 {
            continue;
        }
        let target = Amount(&exact_in.amount_out.0 - &delta);
        let exact_out = xone_protocol_math::exact_out::quote_exact_out(&pool, &target, true)
            .unwrap_or_else(|error| {
                panic!("{protocol} public ExactOut rejected target: {error:?}")
            });
        assert!(exact_out.amount_in <= Amount(input));
        let replay = xone_protocol_math::quote_exact_in(&pool, &exact_out.amount_in, true).unwrap();
        let independent = reference::old_quote(
            &balances,
            &amp,
            &rates,
            &fee,
            &admin,
            &exact_out.amount_in.0,
            0,
            1,
        );
        assert_eq!(exact_out.amount_out.0, independent.out);
        assert_eq!(exact_out.amount_out, replay.amount_out);
        assert_eq!(exact_out.next_pool, replay.next_pool);
        assert_eq!(
            replay
                .next_pool
                .multi_asset
                .as_ref()
                .unwrap()
                .assets
                .iter()
                .map(|asset| asset.balance.0.clone())
                .collect::<Vec<_>>(),
            independent.next
        );
        if exact_out.amount_out > target {
            surplus += 1;
        }
    }
    assert!(surplus >= 30, "{protocol} public surplus samples={surplus}");
}

fn public_ng_surplus_samples() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/curve-ng-service-state.json"
    ))
    .unwrap();
    let mut pool: xone_domain::Pool =
        serde_json::from_value(fixture["cases"][0]["pool"].clone()).unwrap();
    let (reserve0, reserve1, balances_for_state) = {
        let state = pool.multi_asset.as_mut().unwrap();
        state.assets[0].balance = Amount::checked(N::from(1_000_000u64)).unwrap();
        state.assets[0].scaling = Amount::checked(N::from(10u8).pow(30)).unwrap();
        for asset in &mut state.assets[1..] {
            asset.balance = Amount::checked(N::from(1_000_000_000_000_000_000u64)).unwrap();
            asset.scaling = Amount::checked(N::from(10u8).pow(18)).unwrap();
        }
        let balances = state
            .assets
            .iter()
            .map(|asset| asset.balance.clone())
            .collect::<Vec<_>>();
        let ng = state.curve_ng.as_mut().unwrap();
        ng.stored_balances = balances.clone();
        ng.live_balances.clear();
        ng.admin_balances = vec![Amount::zero(); balances.len()];
        (balances[0].clone(), balances[1].clone(), balances)
    };
    pool.reserve0 = reserve0;
    pool.reserve1 = reserve1;
    let state = pool.multi_asset.as_ref().unwrap();
    let balances: Vec<N> = balances_for_state
        .into_iter()
        .map(|asset| asset.0)
        .collect();
    let rates: Vec<N> = state
        .assets
        .iter()
        .map(|asset| asset.scaling.0.clone())
        .collect();
    let amp = state.amplification.0.clone();
    let fee = N::from(pool.fee_numerator);
    let admin = N::from(state.admin_fee);
    let multiplier = state
        .curve_ng
        .as_ref()
        .unwrap()
        .offpeg_fee_multiplier
        .0
        .clone();
    let mut rng = Rng(0x7075626c69635f6e);
    let mut surplus = 0usize;
    for _ in 0..300 {
        if surplus >= 30 {
            break;
        }
        let input = (&balances[0] / N::from(20u64 + rng.next() % 100)).max(N::one());
        let exact_in = match xone_protocol_math::quote_exact_in(&pool, &Amount(input.clone()), true)
        {
            Ok(q) if q.amount_out.0 > N::one() => q,
            _ => continue,
        };
        let span = (&exact_in.amount_out.0 / 2u8).max(N::one());
        let delta = (N::from(rng.next()) % span) + 1u8;
        if delta >= exact_in.amount_out.0 {
            continue;
        }
        let target = Amount(&exact_in.amount_out.0 - &delta);
        let exact_out = xone_protocol_math::exact_out::quote_exact_out(&pool, &target, true)
            .unwrap_or_else(|error| panic!("NG public ExactOut rejected target: {error:?}"));
        assert!(exact_out.amount_in <= Amount(input));
        let replay = xone_protocol_math::quote_exact_in(&pool, &exact_out.amount_in, true).unwrap();
        let independent = reference::ng_quote(
            &balances,
            &amp,
            &rates,
            &fee,
            &admin,
            &multiplier,
            &exact_out.amount_in.0,
            0,
            1,
        );
        assert_eq!(exact_out.amount_out.0, independent.out);
        assert_eq!(exact_out.amount_out, replay.amount_out);
        assert_eq!(exact_out.next_pool, replay.next_pool);
        assert_eq!(
            replay
                .next_pool
                .multi_asset
                .as_ref()
                .unwrap()
                .assets
                .iter()
                .map(|asset| asset.balance.0.clone())
                .collect::<Vec<_>>(),
            independent.next
        );
        if exact_out.amount_out > target {
            surplus += 1;
        }
    }
    assert!(
        surplus >= 30,
        "curve-stableswap-ng public surplus samples={surplus}"
    );
}

#[test]
fn plain2_arbitrary_targets_cover_all_decimal_pairs() {
    let mut rng = Rng(0x706c61696e325f72);
    let pairs = [(6, 18), (8, 18), (18, 18), (18, 6), (6, 6)];
    let mut non_monotonic = 0;
    for &(din, dout) in &pairs {
        let mut accepted = 0;
        while accepted < 200 {
            let (b, r) = pool(&mut rng, 2, &[din, dout]);
            let amp = N::from(100u64 + rng.next() % 999_900);
            let fee = 4_000_000 + rng.next() % 96_000_001;
            let input = &b[0] / (20u64 + rng.next() % 50);
            let exact = match curve_plain::quote_exact_in(
                [&b[0], &b[1]],
                [&r[0], &r[1]],
                &amp,
                fee,
                5_000_000_000,
                &input,
                true,
            ) {
                Ok(q) if !q.amount_out.is_zero() => q,
                _ => continue,
            };
            let Some(want) = target(&mut rng, &exact.amount_out) else {
                continue;
            };
            let (x, q) = curve_plain::quote_exact_out(
                [&b[0], &b[1]],
                [&r[0], &r[1]],
                &amp,
                fee,
                5_000_000_000,
                &want,
                true,
            )
            .unwrap();
            let replay = curve_plain::quote_exact_in(
                [&b[0], &b[1]],
                [&r[0], &r[1]],
                &amp,
                fee,
                5_000_000_000,
                &x,
                true,
            )
            .unwrap();
            assert_eq!(q, replay);
            let independent = reference::plain_quote(
                &[b[0].clone(), b[1].clone()],
                &amp,
                &[r[0].clone(), r[1].clone()],
                &N::from(fee),
                &N::from(5_000_000_000u64),
                &x,
                true,
            );
            assert_eq!(q.amount_out, independent.out);
            assert_eq!(q.next_balances.to_vec(), independent.next);
            assert!(q.amount_out >= want);
            check_bound(
                &x,
                &want,
                |v| {
                    curve_plain::quote_exact_in(
                        [&b[0], &b[1]],
                        [&r[0], &r[1]],
                        &amp,
                        fee,
                        5_000_000_000,
                        v,
                        true,
                    )
                    .map(|q| q.amount_out)
                },
                &mut non_monotonic,
            );
            accepted += 1;
        }
    }
    assert_eq!(non_monotonic, 0, "plain2 non-monotonic crossings observed");
}

fn multi_targets(n: usize, seed: u64) {
    let mut rng = Rng(seed);
    let pairs = [(6, 18), (8, 18), (18, 18), (18, 6), (6, 6)];
    let mut non_monotonic = 0;
    for &(din, dout) in &pairs {
        let mut accepted = 0;
        while accepted < 200 {
            let mut decimals = vec![18; n];
            decimals[0] = din;
            decimals[n - 1] = dout;
            let (b, r) = pool(&mut rng, n, &decimals);
            let amp = N::from(100u64 + rng.next() % 999_900);
            let fee = N::from(4_000_000u64 + rng.next() % 96_000_001);
            let admin = N::from(5_000_000_000u64);
            let input = &b[0] / (20u64 + rng.next() % 50);
            let exact =
                match curve_multi::quote_exact_in(&b, &amp, &r, &fee, &admin, &input, 0, n - 1) {
                    Ok(q) if !q.amount_out.is_zero() => q,
                    _ => continue,
                };
            let Some(want) = target(&mut rng, &exact.amount_out) else {
                continue;
            };
            let q =
                curve_multi::quote_exact_out(&b, &amp, &r, &fee, &admin, &want, 0, n - 1).unwrap();
            let replay =
                curve_multi::quote_exact_in(&b, &amp, &r, &fee, &admin, &q.amount_in, 0, n - 1)
                    .unwrap();
            let independent =
                reference::old_quote(&b, &amp, &r, &fee, &admin, &q.amount_in, 0, n - 1);
            assert_eq!(q.amount_out, replay.amount_out);
            assert_eq!(q.next_balances, replay.next_balances);
            assert_eq!(q.amount_out, independent.out);
            assert_eq!(q.next_balances, independent.next);
            assert!(q.amount_out >= want);
            check_bound(
                &q.amount_in,
                &want,
                |v| {
                    curve_multi::quote_exact_in(&b, &amp, &r, &fee, &admin, v, 0, n - 1)
                        .map(|q| q.amount_out)
                },
                &mut non_monotonic,
            );
            accepted += 1;
        }
    }
    assert_eq!(
        non_monotonic, 0,
        "plain{n} non-monotonic crossings observed"
    );
}

#[test]
fn plain3_and_plain4_arbitrary_targets_cover_all_decimal_pairs() {
    multi_targets(3, 0x706c61696e335f72);
    multi_targets(4, 0x706c61696e345f72);
}

#[test]
fn unreachable_targets_keep_the_public_error_code() {
    let b = vec![
        N::from(1_000_000u64) * N::from(10u8).pow(6),
        N::from(1_000_000u64) * N::from(10u8).pow(18),
    ];
    let r = vec![rate(6), rate(18)];
    let err = curve_plain::quote_exact_out(
        [&b[0], &b[1]],
        [&r[0], &r[1]],
        &N::from(10_000u64),
        4_000_000,
        5_000_000_000,
        &(&b[1] + 1u8),
        true,
    )
    .unwrap_err();
    assert_eq!(err.0, "CURVE_EXACT_OUT_UNREACHABLE");

    for n in [3usize, 4] {
        let (balances, rates) = pool(
            &mut Rng(0x756e7265616368 + n as u64),
            n,
            &[6, 18, 18, 18][..n],
        );
        let err = curve_multi::quote_exact_out(
            &balances,
            &N::from(10_000u64),
            &rates,
            &N::from(4_000_000u64),
            &N::from(5_000_000_000u64),
            &(&balances[n - 1] + 1u8),
            0,
            n - 1,
        )
        .unwrap_err();
        assert_eq!(err.0, "CURVE_EXACT_OUT_UNREACHABLE");
    }

    let (meta_balances, _) = pool(&mut Rng(0x6d657461_756e7265), 2, &[6, 18]);
    let err = curve_multi::quote_meta_exact_out(
        &meta_balances,
        &N::from(10_000u64),
        &rate(6),
        &rate(18),
        &N::from(4_000_000u64),
        &N::from(5_000_000_000u64),
        &(&meta_balances[1] + 1u8),
        0,
        1,
    )
    .unwrap_err();
    assert_eq!(err.0, "CURVE_EXACT_OUT_UNREACHABLE");

    let (ng_balances, ng_rates) = pool(&mut Rng(0x6e675f756e6e7265), 2, &[6, 18]);
    let ng_state = xone_protocol_math::curve_ng::NgOracleState {
        stored_balances: ng_balances.clone(),
        live_balances: Vec::new(),
        stlink_shares: None,
        admin_balances: vec![N::zero(); 2],
        last_prices_packed: vec![N::zero()],
        last_d_packed: N::zero(),
        ma_last_time: N::zero(),
        ma_exp_time: 0,
        d_ma_time: 0,
        timestamp: 1,
    };
    let err = xone_protocol_math::curve_ng::quote_full_exact_out(
        &ng_balances,
        &N::from(10_000u64),
        &ng_rates,
        &N::from(4_000_000u64),
        &N::from(5_000_000_000u64),
        &N::from(20_000_000_000u64),
        &(&ng_balances[1] + 1u8),
        0,
        1,
        &ng_state,
    )
    .unwrap_err();
    assert_eq!(err.0, "CURVE_EXACT_OUT_UNREACHABLE");
}

#[test]
fn public_plain_dispatch_replays_an_arbitrary_target() {
    let data: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    let case = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| {
            c["pool"]["protocol"] == "curve-plain2-basic" && c["expected"]["amount_out"] != "0"
        })
        .unwrap();
    let pool: xone_domain::Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let target: N = case["expected"]["amount_out"]
        .as_str()
        .unwrap()
        .parse::<N>()
        .unwrap()
        - 1u8;
    let quote = xone_protocol_math::exact_out::quote_exact_out(
        &pool,
        &Amount::checked(target.clone()).unwrap(),
        case["zero_for_one"].as_bool().unwrap(),
    )
    .unwrap();
    assert!(quote.amount_out >= Amount::checked(target.clone()).unwrap());
    let replay = xone_protocol_math::quote_exact_in(
        &pool,
        &quote.amount_in,
        case["zero_for_one"].as_bool().unwrap(),
    )
    .unwrap();
    assert_eq!(quote.amount_out, replay.amount_out);
}

#[test]
fn meta_direct_arbitrary_targets_cover_all_decimal_pairs() {
    let mut rng = Rng(0x6d6574615f746172);
    let pairs = [(6, 18), (8, 18), (18, 18), (18, 6), (6, 6)];
    let mut non_monotonic = 0;
    for &(din, dout) in &pairs {
        let mut accepted = 0;
        while accepted < 200 {
            let (b, _) = pool(&mut rng, 2, &[din, dout]);
            let meta_rate = rate(din);
            let base_price = rate(dout);
            let amp = N::from(100u64 + rng.next() % 999_900);
            let fee = N::from(4_000_000u64 + rng.next() % 96_000_001);
            let admin = N::from(5_000_000_000u64);
            let input = &b[0] / (20u64 + rng.next() % 50);
            let exact = match curve_multi::quote_meta_exact_in(
                &b,
                &amp,
                &meta_rate,
                &base_price,
                &fee,
                &admin,
                &input,
                0,
                1,
            ) {
                Ok(q) if !q.amount_out.is_zero() => q,
                _ => continue,
            };
            let Some(want) = target(&mut rng, &exact.amount_out) else {
                continue;
            };
            let q = curve_multi::quote_meta_exact_out(
                &b,
                &amp,
                &meta_rate,
                &base_price,
                &fee,
                &admin,
                &want,
                0,
                1,
            )
            .unwrap();
            let replay = curve_multi::quote_meta_exact_in(
                &b,
                &amp,
                &meta_rate,
                &base_price,
                &fee,
                &admin,
                &q.amount_in,
                0,
                1,
            )
            .unwrap();
            let independent = reference::old_quote(
                &b,
                &amp,
                &[meta_rate.clone(), base_price.clone()],
                &fee,
                &admin,
                &q.amount_in,
                0,
                1,
            );
            assert_eq!(q.amount_out, replay.amount_out);
            assert_eq!(q.next_balances, replay.next_balances);
            assert_eq!(q.amount_out, independent.out);
            assert_eq!(q.next_balances, independent.next);
            assert!(q.amount_out >= want);
            check_bound(
                &q.amount_in,
                &want,
                |v| {
                    curve_multi::quote_meta_exact_in(
                        &b,
                        &amp,
                        &meta_rate,
                        &base_price,
                        &fee,
                        &admin,
                        v,
                        0,
                        1,
                    )
                    .map(|q| q.amount_out)
                },
                &mut non_monotonic,
            );
            accepted += 1;
        }
    }
    assert_eq!(
        non_monotonic, 0,
        "meta direct non-monotonic crossings observed"
    );
}

#[test]
fn ng_arbitrary_targets_replay_oracle_state_for_all_decimal_pairs() {
    let mut rng = Rng(0x6e675f7461726765);
    let pairs = [(6, 18), (8, 18), (18, 18), (18, 6), (6, 6)];
    let mut non_monotonic = 0;
    for &(din, dout) in &pairs {
        let mut accepted = 0;
        while accepted < 200 {
            let (b, r) = pool(&mut rng, 2, &[din, dout]);
            let amp = N::from(100u64 + rng.next() % 999_900);
            let fee = N::from(4_000_000u64 + rng.next() % 96_000_001);
            let admin = N::from(5_000_000_000u64);
            let multiplier = N::from(20_000_000_000u64);
            let state = xone_protocol_math::curve_ng::NgOracleState {
                stored_balances: b.clone(),
                live_balances: Vec::new(),
                stlink_shares: None,
                admin_balances: vec![N::zero(); 2],
                last_prices_packed: vec![N::zero()],
                last_d_packed: N::zero(),
                ma_last_time: N::zero(),
                ma_exp_time: 0,
                d_ma_time: 0,
                timestamp: 1,
            };
            let input = &b[0] / (20u64 + rng.next() % 50);
            let exact = match xone_protocol_math::curve_ng::quote_full_exact_in(
                &b,
                &amp,
                &r,
                &fee,
                &admin,
                &multiplier,
                &input,
                0,
                1,
                &state,
            ) {
                Ok(q) if !q.amount_out.is_zero() => q,
                _ => continue,
            };
            let Some(want) = target(&mut rng, &exact.amount_out) else {
                continue;
            };
            let q = xone_protocol_math::curve_ng::quote_full_exact_out(
                &b,
                &amp,
                &r,
                &fee,
                &admin,
                &multiplier,
                &want,
                0,
                1,
                &state,
            )
            .unwrap();
            let replay = xone_protocol_math::curve_ng::quote_full_exact_in(
                &b,
                &amp,
                &r,
                &fee,
                &admin,
                &multiplier,
                &q.amount_in,
                0,
                1,
                &state,
            )
            .unwrap();
            let independent =
                reference::ng_quote(&b, &amp, &r, &fee, &admin, &multiplier, &q.amount_in, 0, 1);
            assert_eq!(q.amount_out, replay.amount_out);
            assert_eq!(q.next_balances, replay.next_balances);
            assert_eq!(q.next_state, replay.next_state);
            assert_eq!(q.amount_out, independent.out);
            assert_eq!(q.next_balances, independent.next);
            assert!(q.amount_out >= want);
            check_bound(
                &q.amount_in,
                &want,
                |v| {
                    xone_protocol_math::curve_ng::quote_full_exact_in(
                        &b,
                        &amp,
                        &r,
                        &fee,
                        &admin,
                        &multiplier,
                        v,
                        0,
                        1,
                        &state,
                    )
                    .map(|q| q.amount_out)
                },
                &mut non_monotonic,
            );
            accepted += 1;
        }
    }
    assert_eq!(non_monotonic, 0, "NG non-monotonic crossings observed");
}

#[test]
fn public_dispatch_entries_retain_real_curve_outputs() {
    let stable: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    let case = stable["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| {
            case["pool"]["protocol"] == "curve-plain2-basic"
                && case["expected"]["amount_out"] != "0"
        })
        .unwrap();
    let pool: xone_domain::Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let target: xone_domain::Amount = case["expected"]["amount_out"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let q = xone_protocol_math::exact_out::quote_exact_out(
        &pool,
        &target,
        case["zero_for_one"].as_bool().unwrap(),
    )
    .unwrap();
    assert!(q.amount_out >= target);

    let meta: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/curve-meta-service.json"
    ))
    .unwrap();
    let case = &meta["cases"][0];
    let pool: xone_domain::Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let original = &case["original"];
    let i = original["index_in"].as_u64().unwrap() as usize;
    let j = original["index_out"].as_u64().unwrap() as usize;
    let input: xone_domain::Amount = original["input"].as_str().unwrap().parse().unwrap();
    let exact_in = xone_protocol_math::multi_asset::quote_exact_in_tokens(
        &pool,
        &input,
        &pool.multi_asset.as_ref().unwrap().assets[i].token,
        &pool.multi_asset.as_ref().unwrap().assets[j].token,
    )
    .unwrap();
    let target = xone_domain::Amount(exact_in.amount_out.0.clone() - 1u8);
    let exact_out = xone_protocol_math::multi_asset::quote_exact_out_tokens(
        &pool,
        &target,
        &pool.multi_asset.as_ref().unwrap().assets[i].token,
        &pool.multi_asset.as_ref().unwrap().assets[j].token,
    )
    .unwrap();
    assert!(exact_out.amount_out >= target);
    let meta_replay = xone_protocol_math::multi_asset::quote_exact_in_tokens(
        &pool,
        &exact_out.consumed_in,
        &pool.multi_asset.as_ref().unwrap().assets[i].token,
        &pool.multi_asset.as_ref().unwrap().assets[j].token,
    )
    .unwrap();
    assert_eq!(exact_out.amount_out, meta_replay.amount_out);
    assert_eq!(exact_out.next_pool, meta_replay.next_pool);

    let ng: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/curve-ng-service-state.json"
    ))
    .unwrap();
    let case = &ng["cases"][0];
    let pool: xone_domain::Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let original = &case["original"];
    let i = original["index_in"].as_u64().unwrap() as usize;
    let j = original["index_out"].as_u64().unwrap() as usize;
    let input: xone_domain::Amount = original["input"].as_str().unwrap().parse().unwrap();
    let exact_in = xone_protocol_math::multi_asset::quote_exact_in_tokens(
        &pool,
        &input,
        &pool.multi_asset.as_ref().unwrap().assets[i].token,
        &pool.multi_asset.as_ref().unwrap().assets[j].token,
    )
    .unwrap();
    let target = xone_domain::Amount(exact_in.amount_out.0.clone() - 1u8);
    let exact_out = xone_protocol_math::multi_asset::quote_exact_out_tokens(
        &pool,
        &target,
        &pool.multi_asset.as_ref().unwrap().assets[i].token,
        &pool.multi_asset.as_ref().unwrap().assets[j].token,
    )
    .unwrap();
    assert!(exact_out.amount_out >= target);
    let ng_replay = xone_protocol_math::multi_asset::quote_exact_in_tokens(
        &pool,
        &exact_out.consumed_in,
        &pool.multi_asset.as_ref().unwrap().assets[i].token,
        &pool.multi_asset.as_ref().unwrap().assets[j].token,
    )
    .unwrap();
    assert_eq!(exact_out.amount_out, ng_replay.amount_out);
    assert_eq!(exact_out.next_pool, ng_replay.next_pool);

    let multi: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/curve-multi-quotes.json"
    ))
    .unwrap();
    for (model, protocol) in [
        ("Plain3Basic", "curve-plain3-basic"),
        ("Plain4Basic", "curve-plain4-basic"),
    ] {
        let sample = multi["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| {
                c["model"] == model
                    && c["expected"]["amount_out"].as_str().is_some()
                    && c["expected"]["amount_out"] != "0"
            })
            .unwrap();
        let digest = "a".repeat(64);
        let assets: Vec<_> = sample["balances"]
            .as_array()
            .unwrap()
            .iter()
            .zip(sample["rates"].as_array().unwrap())
            .enumerate()
            .map(|(index, (balance, scaling))| {
                serde_json::json!({
                    "token": format!("0x{:040x}", index + 1),
                    "balance": balance,
                    "scaling": scaling,
                    "code_sha256": digest
                })
            })
            .collect();
        let pool: xone_domain::Pool = serde_json::from_value(serde_json::json!({
            "chain_key":"evm:31337","pool_id":"0x000000000000000000000000000000000000000f",
            "protocol":protocol,"adapter_version":format!("{protocol}/factory-1"),"token_behavior":"standard",
            "token0":assets[0]["token"],"token1":assets[1]["token"],"reserve0":assets[0]["balance"],"reserve1":assets[1]["balance"],
            "fee_numerator":sample["fee"].as_str().unwrap().parse::<u64>().unwrap(),"fee_denominator":10_000_000_000u64,
            "multi_asset":{"assets":assets,"code_sha256":digest,"vault":"","vault_code_sha256":"","pool_id":"","weights":[],
                "amplification":sample["amp"],"admin_fee":5_000_000_000u64}
        })).unwrap();
        let i = sample["index_in"].as_u64().unwrap() as usize;
        let j = sample["index_out"].as_u64().unwrap() as usize;
        let target: Amount = sample["expected"]["amount_out"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let q = xone_protocol_math::multi_asset::quote_exact_out_tokens(
            &pool,
            &target,
            &assets[i]["token"].as_str().unwrap(),
            &assets[j]["token"].as_str().unwrap(),
        )
        .unwrap();
        assert!(q.amount_out >= target);
    }
    public_plain_multi_surplus_samples("Plain3Basic", "curve-plain3-basic", 0x7075626c69635f33);
    public_plain_multi_surplus_samples("Plain4Basic", "curve-plain4-basic", 0x7075626c69635f34);
    public_ng_surplus_samples();
}
