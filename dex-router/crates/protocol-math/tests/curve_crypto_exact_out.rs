use num_bigint::BigUint;
use num_traits::Zero;
use xone_domain::{Amount, Pool};
use xone_protocol_math::curve_crypto::{
    quote_full_exact_out, CryptoFullLedger, CryptoParams, CryptoRamp, CryptoState,
};
use xone_protocol_math::multi_asset::{quote_exact_in_tokens, quote_exact_out_tokens};

#[path = "support/curve_crypto_reference.rs"]
mod reference;

fn reference_amount_out(pool: &Pool, input: &BigUint, i: usize, j: usize) -> BigUint {
    let state = pool.multi_asset.as_ref().unwrap();
    let crypto = state.curve_crypto.as_ref().unwrap();
    let balances = state
        .assets
        .iter()
        .map(|a| a.balance.0.clone())
        .collect::<Vec<_>>();
    let precisions = state
        .assets
        .iter()
        .map(|a| &a.scaling.0 / BigUint::from(1_000_000_000_000_000_000u64))
        .collect::<Vec<_>>();
    let ramp = crypto.ramp.as_ref();
    reference::exact_in_amount_out(
        &balances,
        &precisions,
        &state.amplification.0,
        &crypto.gamma.0,
        &BigUint::from(pool.fee_numerator),
        &crypto.out_fee.0,
        &crypto.fee_gamma.0,
        &crypto.invariant.0,
        &crypto.price_scale.0,
        crypto.future_a_gamma_time,
        ramp.map(|r| &r.initial_amp.0),
        ramp.map(|r| &r.initial_gamma.0),
        ramp.map(|r| r.initial_time),
        crypto.timestamp,
        input,
        i,
        j,
    )
}

fn direct_exact_out(
    pool: &Pool,
    output: &BigUint,
    i: usize,
    j: usize,
) -> xone_domain::Result<xone_protocol_math::curve_crypto::CryptoFullQuote> {
    let state = pool.multi_asset.as_ref().unwrap();
    let crypto = state.curve_crypto.as_ref().unwrap();
    let balances = state
        .assets
        .iter()
        .map(|a| a.balance.0.clone())
        .collect::<Vec<_>>();
    let precisions = state
        .assets
        .iter()
        .map(|a| &a.scaling.0 / BigUint::from(1_000_000_000_000_000_000u64))
        .collect::<Vec<_>>();
    let params = CryptoParams {
        amp: state.amplification.0.clone(),
        gamma: crypto.gamma.0.clone(),
        mid_fee: BigUint::from(pool.fee_numerator),
        out_fee: crypto.out_fee.0.clone(),
        fee_gamma: crypto.fee_gamma.0.clone(),
        allowed_extra_profit: crypto.allowed_extra_profit.0.clone(),
        adjustment_step: crypto.adjustment_step.0.clone(),
        admin_fee: BigUint::from(state.admin_fee),
        ma_half_time: BigUint::from(crypto.ma_half_time),
    };
    let pricing = CryptoState {
        invariant: crypto.invariant.0.clone(),
        price_scale: crypto.price_scale.0.clone(),
        price_oracle: crypto.price_oracle.0.clone(),
        last_prices: crypto.last_prices.0.clone(),
        last_prices_timestamp: crypto.last_prices_timestamp,
        xcp_profit: crypto.xcp_profit.0.clone(),
        xcp_profit_a: crypto.xcp_profit_a.0.clone(),
        virtual_price: crypto.virtual_price.0.clone(),
        not_adjusted: crypto.not_adjusted,
        future_a_gamma_time: crypto.future_a_gamma_time,
    };
    let ledger = CryptoFullLedger {
        total_supply: crypto.total_supply.0.clone(),
        receiver_balance: crypto.admin_receiver_balance.0.clone(),
        raw_balances: crypto.raw_balances.iter().map(|a| a.0.clone()).collect(),
        admin_receiver_enabled: crypto.admin_receiver != format!("0x{}", "0".repeat(40)),
        ramp: crypto.ramp.as_ref().map(|r| CryptoRamp {
            initial_amp: r.initial_amp.0.clone(),
            initial_gamma: r.initial_gamma.0.clone(),
            initial_time: r.initial_time,
        }),
    };
    quote_full_exact_out(
        &balances,
        &precisions,
        &params,
        &pricing,
        &ledger,
        crypto.timestamp,
        output,
        i,
        j,
    )
}

fn run_fixture(json: &str) {
    let fixture: serde_json::Value = serde_json::from_str(json).unwrap();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["expected"]["reverted"] != true)
        .unwrap();
    let pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let fixture_input: Amount = case["input"].as_str().unwrap().parse().unwrap();
    let i = case["index_in"].as_u64().unwrap() as usize;
    let j = case["index_out"].as_u64().unwrap() as usize;
    for (i, j, fixture_target) in [
        (
            i,
            j,
            Some(
                case["expected"]["amount_out"]
                    .as_str()
                    .unwrap()
                    .parse::<Amount>()
                    .unwrap(),
            ),
        ),
        (j, i, None),
    ] {
        let state = pool.multi_asset.as_ref().unwrap();
        let token_in = &state.assets[i].token;
        let token_out = &state.assets[j].token;
        // The fixture's expected amount is the independent original-program
        // reference for this ExactIn snapshot.
        let fixture_exact_in =
            quote_exact_in_tokens(&pool, &fixture_input, token_in, token_out).unwrap();
        if let Some(target) = fixture_target {
            assert_eq!(
                fixture_exact_in.amount_out, target,
                "ExactIn reference {}",
                case["name"]
            );
        }
        let input: Amount = "1000000000000".parse().unwrap();
        let independent = reference_amount_out(&pool, &input.0, i, j);
        let exact_in = quote_exact_in_tokens(&pool, &input, token_in, token_out).unwrap();
        assert_eq!(
            exact_in.amount_out.0, independent,
            "independent ExactIn oracle"
        );
        let target = exact_in.amount_out.clone();
        let exact_out = quote_exact_out_tokens(&pool, &target, token_in, token_out)
            .unwrap_or_else(|error| panic!("{}: {error}", case["name"]));
        let direct = direct_exact_out(&pool, &target.0, i, j)
            .unwrap_or_else(|error| panic!("{} direct: {error}", case["name"]));
        assert!(
            direct.evaluations <= 48,
            "{} evaluations={}",
            case["name"],
            direct.evaluations
        );
        assert!(exact_out.amount_out >= target, "{}", case["name"]);
        let replay =
            quote_exact_in_tokens(&pool, &exact_out.consumed_in, token_in, token_out).unwrap();
        assert_eq!(
            replay.amount_out, exact_out.amount_out,
            "replay {}",
            case["name"]
        );
        if !exact_out.consumed_in.0.is_zero() {
            let previous = Amount(&exact_out.consumed_in.0 - 1u8);
            let previous_out = quote_exact_in_tokens(&pool, &previous, token_in, token_out)
                .map(|quote| quote.amount_out);
            assert!(
                previous_out.is_err() || previous_out.unwrap() < target,
                "{}",
                case["name"]
            );
        }
    }
}

#[test]
fn crypto2_full_exact_out_matches_original_exact_in_both_directions() {
    run_fixture(include_str!(
        "../../../test/contracts/curve-crypto-service.json"
    ));
}

#[test]
fn crypto2_ramp_exact_out_matches_original_exact_in_both_directions() {
    run_fixture(include_str!(
        "../../../test/contracts/curve-crypto-ramp-service.json"
    ));
}

fn run_small_targets(json: &str) {
    let fixture: serde_json::Value = serde_json::from_str(json).unwrap();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["expected"]["reverted"] != true)
        .unwrap();
    let pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let source_i = case["index_in"].as_u64().unwrap() as usize;
    let source_j = case["index_out"].as_u64().unwrap() as usize;
    for (i, j) in [(source_i, source_j), (source_j, source_i)] {
        let state = pool.multi_asset.as_ref().unwrap();
        let token_in = &state.assets[i].token;
        let token_out = &state.assets[j].token;
        for target in [1u64, 2, 10, 100, 1_000] {
            let target: Amount = target.to_string().parse().unwrap();
            let quote = quote_exact_out_tokens(&pool, &target, token_in, token_out)
                .unwrap_or_else(|error| panic!("target {target}: {error}"));
            assert!(quote.amount_out >= target);
            // The independent exact-in oracle checks every input in the
            // returned 64-atom neighbourhood. Errors are below the valid
            // domain and therefore also cannot satisfy the target.
            let start = if quote.consumed_in.0 > BigUint::from(64u8) {
                &quote.consumed_in.0 - BigUint::from(64u8)
            } else {
                BigUint::from(0u8)
            };
            let mut first = None;
            let mut dx = start;
            loop {
                let input = Amount(dx.clone());
                let result = quote_exact_in_tokens(&pool, &input, token_in, token_out);
                if result.as_ref().is_ok_and(|q| q.amount_out >= target) {
                    first = Some(dx);
                    break;
                }
                if dx == quote.consumed_in.0 {
                    break;
                }
                dx += 1u8;
            }
            assert_eq!(
                first.as_ref(),
                Some(&quote.consumed_in.0),
                "target {target} returned {} first {:?}",
                quote.consumed_in,
                first
            );
            if !quote.consumed_in.0.is_zero() {
                let previous = Amount(&quote.consumed_in.0 - 1u8);
                let previous_quote = quote_exact_in_tokens(&pool, &previous, token_in, token_out);
                if let Ok(previous_quote) = previous_quote {
                    assert!(
                        previous_quote.amount_out < target,
                        "target {target} previous {} output {}",
                        previous,
                        previous_quote.amount_out
                    );
                }
            }
        }
    }
}

#[test]
fn crypto2_exact_out_small_targets_use_independent_exact_in_oracle() {
    run_small_targets(include_str!(
        "../../../test/contracts/curve-crypto-service.json"
    ));
    run_small_targets(include_str!(
        "../../../test/contracts/curve-crypto-ramp-service.json"
    ));
}

fn run_scale_targets(json: &str) {
    let fixture: serde_json::Value = serde_json::from_str(json).unwrap();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["expected"]["reverted"] != true)
        .unwrap();
    let pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let source_i = case["index_in"].as_u64().unwrap() as usize;
    let source_j = case["index_out"].as_u64().unwrap() as usize;
    for (i, j) in [(source_i, source_j), (source_j, source_i)] {
        let assets = &pool.multi_asset.as_ref().unwrap().assets;
        let token_in = &assets[i].token;
        let token_out = &assets[j].token;
        let balance = assets[i].balance.0.clone();
        for denominator in [
            1_000_000_000_000u64,
            1_000_000_000,
            1_000_000,
            1_000,
            100,
            10,
            4,
            2,
        ] {
            let input = Amount(&balance / denominator);
            let exact_in = quote_exact_in_tokens(&pool, &input, token_in, token_out)
                .unwrap_or_else(|error| panic!("scale 1/{denominator}: {error}"));
            assert_eq!(
                exact_in.amount_out.0,
                reference_amount_out(&pool, &input.0, i, j),
                "independent ExactIn scale reference 1/{denominator}"
            );
            let exact_out =
                quote_exact_out_tokens(&pool, &exact_in.amount_out, token_in, token_out)
                    .unwrap_or_else(|error| panic!("scale 1/{denominator} inverse: {error}"));
            let direct = direct_exact_out(&pool, &exact_in.amount_out.0, i, j)
                .unwrap_or_else(|error| panic!("scale 1/{denominator} direct: {error}"));
            assert!(
                direct.evaluations <= 48,
                "scale 1/{denominator} evaluations={} direction={i}->{j} input={input} target={}",
                direct.evaluations,
                exact_in.amount_out
            );
            assert!(exact_out.amount_out >= exact_in.amount_out);
            let deviation = if exact_out.consumed_in.0 >= input.0 {
                &exact_out.consumed_in.0 - &input.0
            } else {
                &input.0 - &exact_out.consumed_in.0
            };
            if input.0 >= BigUint::from(1_000_000_000_000u64) {
                assert!(deviation * BigUint::from(10_000_000u64) <= input.0);
            }
            let previous = Amount(&exact_out.consumed_in.0 - 1u8);
            let previous_out = quote_exact_in_tokens(&pool, &previous, token_in, token_out);
            assert!(
                previous_out.is_err() || previous_out.unwrap().amount_out < exact_in.amount_out
            );
        }
    }
}

#[test]
fn crypto2_exact_out_scales_cover_large_amounts_and_local_bound() {
    run_scale_targets(include_str!(
        "../../../test/contracts/curve-crypto-service.json"
    ));
    run_scale_targets(include_str!(
        "../../../test/contracts/curve-crypto-ramp-service.json"
    ));
}

fn run_random_targets(json: &str) {
    let fixture: serde_json::Value = serde_json::from_str(json).unwrap();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["expected"]["reverted"] != true)
        .unwrap();
    let pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let source_i = case["index_in"].as_u64().unwrap() as usize;
    let source_j = case["index_out"].as_u64().unwrap() as usize;
    let mut state = 0x9e3779b97f4a7c15u64;
    for n in 0..200 {
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let (i, j) = if n % 2 == 0 {
            (source_i, source_j)
        } else {
            (source_j, source_i)
        };
        let assets = &pool.multi_asset.as_ref().unwrap().assets;
        let balance = &assets[i].balance.0;
        let fraction = BigUint::from(state % 1_000_000u64 + 1_000u64);
        let input = Amount(balance * &fraction / BigUint::from(2_000_000u64));
        let exact_in = quote_exact_in_tokens(&pool, &input, &assets[i].token, &assets[j].token)
            .unwrap_or_else(|error| panic!("random {n} exact-in: {error}"));
        assert_eq!(
            exact_in.amount_out.0,
            reference_amount_out(&pool, &input.0, i, j),
            "independent ExactIn random reference {n}"
        );
        let exact_out = quote_exact_out_tokens(
            &pool,
            &exact_in.amount_out,
            &assets[i].token,
            &assets[j].token,
        )
        .unwrap_or_else(|error| panic!("random {n} exact-out: {error}"));
        let direct = direct_exact_out(&pool, &exact_in.amount_out.0, i, j)
            .unwrap_or_else(|error| panic!("random {n} direct: {error}"));
        assert!(
            direct.evaluations <= 48,
            "random {n} evaluations={}",
            direct.evaluations
        );
        assert!(exact_out.amount_out >= exact_in.amount_out);
        let previous = Amount(&exact_out.consumed_in.0 - 1u8);
        let previous_out =
            quote_exact_in_tokens(&pool, &previous, &assets[i].token, &assets[j].token);
        assert!(previous_out.is_err() || previous_out.unwrap().amount_out < exact_in.amount_out);
    }
}

#[test]
fn crypto2_exact_out_random_targets_have_local_minimum() {
    run_random_targets(include_str!(
        "../../../test/contracts/curve-crypto-service.json"
    ));
    run_random_targets(include_str!(
        "../../../test/contracts/curve-crypto-ramp-service.json"
    ));
}

#[test]
fn crypto2_exact_out_handles_six_and_eighteen_decimal_scales() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/curve-crypto-service.json"
    ))
    .unwrap();
    let case = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["expected"]["reverted"] != true)
        .unwrap();
    let mut pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let state = pool.multi_asset.as_mut().unwrap();
    state.assets[0].scaling = "1000000000000000000000000".parse().unwrap();
    state.assets[0].balance = "1000000000000000000".parse().unwrap();
    pool.reserve0 = "1000000000000000000".parse().unwrap();
    let state = pool.multi_asset.as_ref().unwrap();
    let token_in = &state.assets[0].token;
    let token_out = &state.assets[1].token;
    let input: Amount = "1000000".parse().unwrap();
    let exact_in = quote_exact_in_tokens(&pool, &input, token_in, token_out).unwrap();
    let exact_out =
        quote_exact_out_tokens(&pool, &exact_in.amount_out, token_in, token_out).unwrap();
    assert!(exact_out.amount_out >= exact_in.amount_out);
    let replay = quote_exact_in_tokens(&pool, &exact_out.consumed_in, token_in, token_out).unwrap();
    assert_eq!(replay.amount_out, exact_out.amount_out);
}
