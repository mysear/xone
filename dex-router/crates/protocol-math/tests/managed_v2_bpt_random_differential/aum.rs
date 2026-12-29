//! Sources in integration/tools/reference/balancer-managed-v2-aum/build-info/
//! ManagedPoolFactory.json.gz (input.sources): ExternalFees, ExternalAUMFees,
//! ManagedPoolSettings, ManagedPoolAumStorageLib and WeightedMath.
//! The Rust adapter supplies the error strings and representation of projected
//! execution clocks. All expected monetary values come from the formulas here.
use super::*;
use xone_protocol_math::{
    managed_v2_aum::{self as dut, AumAccrual, AumCollection, AumCollectionInput, AumSupplyView},
    managed_v2_pool as adapter,
};

const MAX_RATE: u64 = 950_000_000_000_000_000;
const OVERFLOW: &str = "MANAGED_V2_UINT256_OVERFLOW";
const PARAMS: &str = "MANAGED_V2_AUM_PARAMETERS";
const WIDTH: &str = "MANAGED_V2_COLLECTION_TIME_WIDTH";
const PAUSED: &str = "MANAGED_V2_PAUSED";

fn uint256(n: BigUint) -> Result<BigUint, String> {
    if n.bits() > 256 {
        return Err(OVERFLOW.into());
    }
    Ok(n)
}

// Solve B / (V + B) = rate for the annual mint, truncating before
// prorating. The getter has no protocol-share product.
fn view(v: &BigUint, now: u64, last: u32, rate: &BigUint) -> Result<AumSupplyView, String> {
    if v.bits() > 256 || rate > &BigUint::from(MAX_RATE) {
        return Err(PARAMS.into());
    }
    let elapsed = now.saturating_sub(u64::from(last));
    let mint = if elapsed == 0 || rate.is_zero() {
        BigUint::zero()
    } else {
        let annual = uint256(v * rate)? / (BigUint::from(ONE) - rate);
        uint256(annual * elapsed)? / YEAR
    };
    Ok(AumSupplyView {
        actual_supply: Amount(uint256(v + &mint)?),
        pending_bpt: Amount(mint),
    })
}

pub(super) fn pending(m: &BalancerManagedV2State, time: u64) -> Result<BigUint, String> {
    let fee = if m.recovery_mode {
        Amount::zero()
    } else {
        m.management_aum_fee.clone()
    };
    Ok(view(
        &m.virtual_supply.0,
        time,
        m.last_collection_timestamp,
        &fee.0,
    )?
    .pending_bpt
    .0)
}

fn preview(
    v: &BigUint,
    now: u64,
    last: u32,
    rate: &BigUint,
    share: &BigUint,
) -> Result<AumAccrual, String> {
    if share > &BigUint::from(ONE) {
        return Err(PARAMS.into());
    }
    let supply = view(v, now, last, rate)?;
    let protocol = up(
        &uint256(&supply.pending_bpt.0 * share)?,
        &BigUint::from(ONE),
    );
    Ok(AumAccrual {
        manager_bpt: Amount(&supply.pending_bpt.0 - &protocol),
        protocol_bpt: Amount(protocol),
        total_bpt: supply.pending_bpt,
        actual_supply: supply.actual_supply,
    })
}

fn ledger(m: &BalancerManagedV2State) -> AumCollectionInput {
    AumCollectionInput {
        total_supply: m.total_supply.clone(),
        vault_bpt_balance: Amount(&m.vault_bpt_cash.0 + &m.vault_bpt_managed.0),
        manager_bpt_balance: m.manager_bpt_balance.clone(),
        protocol_bpt_balance: m.protocol_collector_bpt_balance.clone(),
        same_recipient: m.manager == m.protocol_collector,
        last_collection_timestamp: m.last_collection_timestamp,
        annual_fee: m.management_aum_fee.clone(),
        cached_protocol_share: m.cached_protocol_aum_percentage.clone(),
        paused: m.paused,
        buffer_period_end: m.buffer_period_end,
        recovery_mode: m.recovery_mode,
    }
}

fn mint(input: &AumCollectionInput, now: u64) -> Result<AumCollection, String> {
    let timestamp = u32::try_from(now).map_err(|_| WIDTH)?;
    if input.paused && now <= input.buffer_period_end {
        return Err(PAUSED.into());
    }
    let supply = &input.total_supply.0;
    let registered = &input.vault_bpt_balance.0;
    let manager = &input.manager_bpt_balance.0;
    let collector = &input.protocol_bpt_balance.0;
    if [supply, registered, manager, collector]
        .iter()
        .any(|n| n.bits() > 256)
    {
        return Err(OVERFLOW.into());
    }
    if registered.bits() > 112 || supply <= registered {
        return Err("MANAGED_V2_UNINITIALIZED_OR_BPT_BALANCE".into());
    }
    let held = if input.same_recipient {
        if manager != collector {
            return Err("MANAGED_V2_RECIPIENT_ALIAS".into());
        }
        manager.clone()
    } else {
        manager + collector
    };
    if held > *supply {
        return Err("MANAGED_V2_BPT_LEDGER".into());
    }
    let rate = if input.recovery_mode {
        BigUint::zero()
    } else {
        input.annual_fee.0.clone()
    };
    let accrual = preview(
        &(supply - registered),
        now,
        input.last_collection_timestamp,
        &rate,
        &input.cached_protocol_share.0,
    )?;
    let (to_manager, to_collector) = if input.same_recipient {
        (&accrual.total_bpt.0, &accrual.total_bpt.0)
    } else {
        (&accrual.manager_bpt.0, &accrual.protocol_bpt.0)
    };
    let total = uint256(supply + &accrual.total_bpt.0)?;
    let next = AumCollectionInput {
        manager_bpt_balance: Amount(manager + to_manager),
        protocol_bpt_balance: Amount(collector + to_collector),
        last_collection_timestamp: timestamp,
        total_supply: Amount(total),
        ..input.clone()
    };
    // supply' - registered = V + mint, with no pending amount at now.
    Ok(AumCollection {
        virtual_supply_after: Amount(&next.total_supply.0 - registered),
        actual_supply_after: accrual.actual_supply.clone(),
        accrual,
        next,
    })
}

fn transition(p: &Pool, block: u64, time: u64) -> Result<(Pool, AumAccrual), String> {
    let mut next = reclock(p, block, time)?;
    let vault = next.multi_asset.as_ref().unwrap().vault.clone();
    let m = state_mut(&mut next);
    let c = mint(&ledger(m), time)?;
    m.last_collection_timestamp = c.next.last_collection_timestamp;
    m.total_supply = c.next.total_supply;
    m.manager_bpt_balance = c.next.manager_bpt_balance;
    m.protocol_collector_bpt_balance = c.next.protocol_bpt_balance;
    // A Vault alias observes that same recipient wallet after both mints.
    if m.manager == vault {
        m.vault_bpt_actual_balance = m.manager_bpt_balance.clone();
    } else if m.protocol_collector == vault {
        m.vault_bpt_actual_balance = m.protocol_collector_bpt_balance.clone();
    }
    m.virtual_supply = c.virtual_supply_after;
    m.actual_supply = c.actual_supply_after;
    m.pending_aum = Amount::zero();
    Ok((next, c.accrual))
}

pub(super) fn collect(p: &Pool, block: u64, time: u64) -> Result<Pool, String> {
    transition(p, block, time).map(|(pool, _)| pool)
}

// WeightedMath._calcOutGivenIn, needed for native rows and for the token
// swap between a join and an exit. Only the two token ledgers change.
pub(super) fn regular(
    p: &Pool,
    input: &BigUint,
    i: usize,
    j: usize,
    block: u64,
    time: u64,
) -> Result<Swap, String> {
    let mut next = reclock(p, block, time)?;
    let m = state(&next);
    if !m.swaps_enabled {
        return Err("MANAGED_V2_SWAPS_DISABLED".into());
    }
    if m.paused || m.vault_paused {
        return Err(PAUSED.into());
    }
    if input.is_zero() {
        return Err("ZERO_INPUT".into());
    }
    let s = next.multi_asset.as_ref().unwrap();
    let one = BigUint::from(ONE);
    let bi = md(&s.assets[i].balance.0, &s.assets[i].scaling.0);
    let bo = md(&s.assets[j].balance.0, &s.assets[j].scaling.0);
    let gross = md(input, &s.assets[i].scaling.0);
    let net = &gross * (ONE - next.fee_numerator) / ONE;
    if &net * 10u8 > &bi * 3u8 {
        return Err("MANAGED_V2_MAX_IN_RATIO".into());
    }
    let base = up(&(&bi * ONE), &(&bi + net));
    let exponent = &s.weights[i].0 * ONE / &s.weights[j].0;
    let power = pow_up(&base, &exponent).map_err(|e| e.0)?;
    let scaled = bo * (&one - power.min(one.clone())) / ONE;
    if m.circuit_breakers.is_some() {
        breaker::check_regular(&next, i, j, &gross, &scaled)?;
    }
    let output = scaled * ONE / &s.assets[j].scaling.0;
    if output.is_zero() && m.circuit_breakers.is_none() {
        return Err("INSUFFICIENT_OUTPUT".into());
    }
    if output > m.token_info[j].cash.0 {
        return Err("MANAGED_V2_INSUFFICIENT_VAULT_CASH".into());
    }
    let s = next.multi_asset.as_mut().unwrap();
    let infos = &mut s.managed_v2.as_mut().unwrap().token_info;
    infos[i].cash.0 += input;
    infos[i].vault_actual_balance.0 += input;
    infos[j].cash.0 -= &output;
    infos[j].vault_actual_balance.0 -= &output;
    for k in [i, j] {
        infos[k].last_change_block = block & u64::from(u32::MAX);
        s.assets[k].balance = Amount(&infos[k].cash.0 + &infos[k].managed.0);
    }
    (next.reserve0, next.reserve1) = (s.assets[0].balance.clone(), s.assets[1].balance.clone());
    Ok(Swap {
        consumed_in: Amount(input.clone()),
        remaining_in: Amount::zero(),
        amount_out: Amount(output),
        next_pool: next,
    })
}

fn check_views(
    v: &Amount,
    time: u64,
    last: u32,
    rate: &Amount,
    share: &Amount,
) -> (Result<AumSupplyView, String>, Result<AumAccrual, String>) {
    let getter = view(&v.0, time, last, &rate.0);
    let split = preview(&v.0, time, last, &rate.0, &share.0);
    assert_eq!(dut::view_aum(v, time, last, rate).map_err(|e| e.0), getter);
    assert_eq!(
        dut::preview_aum(v, time, last, rate, share).map_err(|e| e.0),
        split
    );
    (getter, split)
}

fn check_mint(input: &AumCollectionInput, time: u64) -> Result<AumCollection, String> {
    let expected = mint(input, time);
    assert_eq!(dut::collect_aum(input, time).map_err(|e| e.0), expected);
    expected
}

fn check_adapter(p: &Pool, block: u64, time: u64) -> Result<(Pool, AumAccrual), String> {
    let expected = transition(p, block, time);
    let actual = adapter::collect_at(p, block, time)
        .map(|q| {
            assert_eq!((q.execution_block, q.execution_timestamp), (block, time));
            (q.next_pool, q.accrual)
        })
        .map_err(|e| e.0);
    assert_eq!(
        actual.as_ref().err(),
        expected.as_ref().err(),
        "collect_at {block} / {time}"
    );
    if let (Ok((got, distributed)), Ok((want, accrued))) = (&actual, &expected) {
        assert_eq!(distributed, accrued, "collect_at mint split");
        assert_eq!(
            state(got).vault_bpt_actual_balance,
            state(want).vault_bpt_actual_balance,
            "collect_at Vault BPT wallet"
        );
    }
    assert_eq!(actual, expected, "collection at {block} / {time}");
    expected
}

// Compare all four public results, including every field of both ledgers.
fn check_collection(p: &Pool, block: u64, time: u64) -> Result<(Pool, AumAccrual), String> {
    let m = state(p);
    let (getter, split) = check_views(
        &m.virtual_supply,
        time,
        m.last_collection_timestamp,
        &m.management_aum_fee,
        &m.cached_protocol_aum_percentage,
    );
    let supply = getter.unwrap();
    let accrual = split.unwrap();
    assert_eq!(supply.pending_bpt, accrual.total_bpt);
    assert_eq!(supply.actual_supply, accrual.actual_supply);
    let full = check_adapter(p, block, time);
    let money = check_mint(&ledger(m), time);
    assert_eq!(money.as_ref().err(), full.as_ref().err());
    if let Ok(q) = money {
        let (after, minted) = full.as_ref().unwrap();
        assert_eq!(q.accrual, accrual);
        assert_eq!(minted, &accrual);
        assert_eq!(q.actual_supply_after, supply.actual_supply);
        assert_eq!(state(after).virtual_supply, supply.actual_supply);
    }
    full
}

fn check_regular(
    p: &Pool,
    input: &BigUint,
    i: usize,
    j: usize,
    block: u64,
    time: u64,
) -> Result<(Pool, Amount), String> {
    let s = p.multi_asset.as_ref().unwrap();
    let expected = regular(p, input, i, j, block, time).map(|q| (q.next_pool, q.amount_out));
    let amount = Amount(input.clone());
    let actual = adapter::quote_at(
        p,
        &amount,
        &s.assets[i].token,
        &s.assets[j].token,
        block,
        time,
    )
    .map(|q| {
        assert_eq!(q.consumed_in, amount);
        assert_eq!(q.remaining_in, Amount::zero());
        (q.next_pool, q.amount_out)
    })
    .map_err(|e| e.0);
    assert_eq!(actual, expected);
    expected
}

fn check_getter(p: &Pool) {
    let m = state(p);
    let (getter, split) = check_views(
        &m.virtual_supply,
        m.timestamp,
        m.last_collection_timestamp,
        &m.management_aum_fee,
        &m.cached_protocol_aum_percentage,
    );
    let supply = getter.unwrap();
    assert_eq!(m.pending_aum, supply.pending_bpt);
    assert_eq!(m.actual_supply, supply.actual_supply);
    assert_eq!(split.unwrap().actual_supply, supply.actual_supply);
}

fn check_raw_projection(bank: &Value, ordinal: usize, row: &Value) {
    let raw = &bank["cases"][ordinal];
    assert_eq!(raw["name"], row["name"]);
    assert_eq!(raw["operation"], row["operation"]);
    let refs = &row["source_refs"];
    if raw.get("source_bank4pools").is_some() {
        assert_eq!(raw["expected_native"], row["expected_native"]);
        for (pointer, pool) in [("source", "source_pool"), ("after", "observed_pool_after")] {
            assert_eq!(
                bank.pointer(refs[pointer].as_str().unwrap()).unwrap(),
                &row[pool]
            );
        }
    } else {
        assert_eq!(raw["expectation"], row["expected_native"]["expectation"]);
        let resolve = |key: &str| {
            assert_eq!(refs[key], raw["execution"][key]);
            &bank["objects"][refs[key]["ref"].as_str().unwrap()]["value"]
        };
        let status = resolve("transaction")["receipt"]["status"]
            .as_str()
            .unwrap();
        assert_eq!(
            row["expected_native"]["status"],
            u64::from_str_radix(&status[2..], 16).unwrap()
        );
        for (side, pool) in [("before", "source_pool"), ("after", "observed_pool_after")] {
            let snap = &resolve(side)["state"];
            let m = &row[pool]["multi_asset"]["managed_v2"];
            for key in [
                "total_supply",
                "virtual_supply",
                "pending_aum",
                "actual_supply",
            ] {
                assert_eq!(snap[key], m[key]);
            }
            for (role, key) in [
                ("manager", "manager_bpt_balance"),
                ("collector", "protocol_collector_bpt_balance"),
                ("vault", "vault_bpt_actual_balance"),
            ] {
                assert_eq!(
                    snap["bpt_balances"][snap["roles"][role].as_str().unwrap()],
                    m[key]
                );
            }
        }
    }
}

#[test]
fn fixture_aum_getters_collections_and_intervening_operations() {
    let wire = fixture("managed-v2-aum-wire.json");
    assert_eq!(wire["snapshot"]["pools"][0], wire["original_fields"]);
    check_getter(&serde_json::from_value(wire["original_fields"].clone()).unwrap());

    let mut collected = 0;
    let mut rejected = 0;
    let mut swaps = 0;
    for (suffix, raw_suffix, count) in [
        ("-pools", Some(""), 27),
        ("-catalog-pools", Some("-catalog"), 8),
        ("-paused-vault", None, 3),
        ("-recovery", None, 7),
    ] {
        let bank = fixture(&format!("managed-v2-aum{suffix}.json"));
        let raw = raw_suffix.map(|name| fixture(&format!("managed-v2-aum{name}.json")));
        let rows = bank["cases"].as_array().unwrap();
        assert_eq!(rows.len(), count);
        let mut saved_fees = None;
        for (index, row) in rows.iter().enumerate() {
            if let Some(raw) = &raw {
                assert_eq!(raw["cases"].as_array().unwrap().len(), count);
                check_raw_projection(raw, index, row);
            }
            let read = |key: &str| serde_json::from_value::<Pool>(row[key].clone()).unwrap();
            let before = read("source_pool");
            let observed = read("observed_pool_after");
            let expected = read("expected_pool_after");
            check_getter(&before);
            check_getter(&observed);
            assert_eq!(expected, derived(&before, &observed));
            let params = &row["params"];
            let block = params["execution_block"].as_u64().unwrap();
            let time = params["execution_timestamp"].as_u64().unwrap();
            let native = &row["expected_native"];
            let operation = row["operation"].as_str().unwrap();
            let result = match operation {
                "collect" => check_collection(&before, block, time)
                    .map(|(pool, accrual)| (pool, accrual.total_bpt)),
                "swap" => check_regular(
                    &before,
                    &params["amount"].as_str().unwrap().parse().unwrap(),
                    params["index_in"].as_u64().unwrap() as usize,
                    params["index_out"].as_u64().unwrap() as usize,
                    block,
                    time,
                ),
                // These are external control and asset-manager observations.
                // They have no corresponding local quote API.
                "control" => {
                    assert_eq!(native["model_execution"], false);
                    let mut next = reclock(&before, block, time).unwrap();
                    let m = state_mut(&mut next);
                    m.recovery_mode = !m.recovery_mode;
                    if m.recovery_mode {
                        saved_fees = Some((
                            m.management_aum_fee.clone(),
                            m.cached_protocol_aum_percentage.clone(),
                        ));
                        m.management_aum_fee = Amount::zero();
                        m.cached_protocol_aum_percentage = Amount::zero();
                        m.actual_supply = m.virtual_supply.clone();
                        m.pending_aum = Amount::zero();
                    } else {
                        (m.management_aum_fee, m.cached_protocol_aum_percentage) =
                            saved_fees.take().unwrap();
                        m.last_collection_timestamp = u32::try_from(time).unwrap();
                    }
                    Ok((next, Amount::zero()))
                }
                "withdraw" | "deposit" => {
                    let mut next = reclock(&before, block, time).unwrap();
                    let index = params["token_index"].as_u64().unwrap() as usize;
                    let token = &mut state_mut(&mut next).token_info[index];
                    let amount: Amount = params["amount"].as_str().unwrap().parse().unwrap();
                    if operation == "withdraw" {
                        token.managed.0 += &amount.0;
                        token.cash.0 -= &amount.0;
                        token.vault_actual_balance.0 -= &amount.0;
                    } else {
                        token.managed.0 -= &amount.0;
                        token.cash.0 += &amount.0;
                        token.vault_actual_balance.0 += &amount.0;
                    }
                    Ok((next, amount))
                }
                _ => panic!("unrecognized AUM operation {operation}"),
            };
            if native["status"] == 0 {
                let reason = if operation == "collect" {
                    WIDTH
                } else {
                    PAUSED
                };
                assert_eq!(result.unwrap_err(), reason);
                rejected += 1;
            } else {
                assert_eq!(native["status"], 1);
                let (pool, amount) = result.unwrap();
                let quantity = native
                    .get("quantity")
                    .or_else(|| native.get("minted_bpt"))
                    .unwrap_or(&native["amount_out"]);
                assert_eq!(amount.to_string(), quantity.as_str().unwrap());
                assert_eq!(pool, expected, "{}", row["name"]);
                collected += usize::from(operation == "collect");
                swaps += usize::from(operation == "swap");
            }
        }
    }
    assert_eq!((collected, swaps, rejected), (23, 15, 3));
}

fn random_ledger_pool(base: &Pool, seed: &mut u64, alias: usize) -> Pool {
    let mut pool = base.clone();
    let vault = pool.multi_asset.as_ref().unwrap().vault.clone();
    let m = state_mut(&mut pool);
    let rnd = |s: &mut u64| BigUint::from(next_random(s));
    m.block_number += next_random(seed) % 10_000_000;
    m.timestamp += next_random(seed) % YEAR;
    m.last_collection_timestamp = m.timestamp as u32;
    m.virtual_supply = Amount((rnd(seed) + 1u8) * pow10((next_random(seed) % 13) as u32));
    m.vault_bpt_cash = Amount((rnd(seed) + 1u8) * pow10(14));
    m.total_supply = Amount(&m.vault_bpt_cash.0 + &m.virtual_supply.0);
    let balance = |s: &mut u64| rnd(s) * &m.virtual_supply.0 / u64::MAX / 5u8;
    m.vault_bpt_actual_balance = Amount(&m.vault_bpt_cash.0 + balance(seed));
    m.manager_bpt_balance = Amount(balance(seed));
    m.protocol_collector_bpt_balance = Amount(balance(seed));
    m.actual_supply = m.virtual_supply.clone();
    m.pending_aum = Amount::zero();
    if matches!(alias, 2 | 4) {
        m.manager = vault.clone();
        m.manager_bpt_balance = m.vault_bpt_actual_balance.clone();
    }
    if matches!(alias, 3 | 4) {
        m.protocol_collector = vault;
        m.protocol_collector_bpt_balance = m.vault_bpt_actual_balance.clone();
    }
    if alias == 1 {
        m.protocol_collector = m.manager.clone();
        m.protocol_collector_bpt_balance = m.manager_bpt_balance.clone();
    }
    m.management_aum_fee = Amount((1 + next_random(seed) % MAX_RATE).into());
    m.cached_protocol_aum_percentage = Amount((1 + next_random(seed) % ONE).into());
    m.live_provider_aum_percentage = Amount((next_random(seed) % ONE).into());
    pool
}

#[test]
fn random_aum_inclusive_pause_expiry_recovery_and_recipient_aliases() {
    let base: Pool = serde_json::from_str(include_str!("../fixtures/managed_v2_aum.json")).unwrap();
    let mut seed = 0x45ab_cc9a_06d9_e892;
    let mut accepted = [0; 5];
    let mut refused = [0; 2];
    let mut nonzero = [0; 5];
    let mut recovery = 0;
    let mut endpoints = [0; 8];
    for alias in 0..5 {
        for n in 0..320 {
            let mut p = random_ledger_pool(&base, &mut seed, alias);
            let m = state_mut(&mut p);
            m.recovery_mode = n % 7 == 0;
            if m.recovery_mode || n % 6 == 0 {
                m.management_aum_fee = Amount::zero();
            } else if n % 6 == 1 {
                m.management_aum_fee = Amount(MAX_RATE.into());
            }
            if m.recovery_mode || n % 5 == 0 {
                m.cached_protocol_aum_percentage = Amount::zero();
            } else if n % 5 == 1 {
                m.cached_protocol_aum_percentage = Amount(ONE.into());
            }
            let dt = match n % 8 {
                0 => 0,
                1 => 1,
                2 => YEAR,
                3 => 10 * YEAR,
                _ => next_random(&mut seed) % (12 * YEAR),
            };
            let now = m.timestamp + dt;
            let block = m.block_number + next_random(&mut seed) % 20_000;
            m.paused = true;
            m.vault_paused = true;
            m.buffer_period_end = now + 1;
            // Public collection depends on the pool's own pause alone.
            m.vault_buffer_period_end = now + next_random(&mut seed) % 4;
            for (offset, count) in refused.iter_mut().enumerate() {
                assert_eq!(
                    check_collection(&p, block, now + offset as u64).unwrap_err(),
                    PAUSED
                );
                *count += 1;
            }
            let (_, accrued) = check_collection(&p, block, now + 2).unwrap();
            accepted[alias] += 1;
            nonzero[alias] += usize::from(!accrued.total_bpt.0.is_zero());
            recovery += usize::from(state(&p).recovery_mode);

            // Also exercise the exact, unshifted dt, especially dt=0 and 1.
            state_mut(&mut p).paused = false;
            let (_, accrued) = check_collection(&p, block, now).unwrap();
            if dt == 0 || state(&p).recovery_mode {
                assert_eq!(accrued.total_bpt, Amount::zero());
            }
            let m = state(&p);
            if m.recovery_mode {
                // The monetary API also accepts an unmasked stored rate.
                let mut raw = ledger(m);
                raw.annual_fee = Amount((1 + next_random(&mut seed) % MAX_RATE).into());
                assert_eq!(check_mint(&raw, now).unwrap().accrual, accrued);
            }
            let conditions = [
                dt == 0,
                dt == 1,
                dt == YEAR,
                dt == 10 * YEAR,
                m.management_aum_fee.0.is_zero(),
                m.management_aum_fee.0 == MAX_RATE.into(),
                m.cached_protocol_aum_percentage.0.is_zero(),
                m.cached_protocol_aum_percentage.0 == ONE.into(),
            ];
            for (count, reached) in endpoints.iter_mut().zip(conditions) {
                *count += usize::from(reached);
            }
            accepted[alias] += 1;
        }
    }
    assert_eq!(accepted, [640; 5]);
    assert_eq!(refused, [1600; 2]);
    assert!(recovery >= 200);
    assert!(endpoints.iter().all(|&n| n >= 200), "{endpoints:?}");
    assert!(nonzero.iter().all(|&n| n >= 200), "{nonzero:?}");
}

#[test]
fn random_aum_single_faults_and_safe_math() {
    const LEDGER: &str = "MANAGED_V2_BPT_LEDGER";
    const UNINITIALIZED: &str = "MANAGED_V2_UNINITIALIZED_OR_BPT_BALANCE";
    const CONTEXT: &str = "MANAGED_V2_EXECUTION_CONTEXT";
    let base: Pool = serde_json::from_str(include_str!("../fixtures/managed_v2_aum.json")).unwrap();
    let mut legacy: Pool =
        serde_json::from_value(fixture("managed-fees-wire.json")["snapshot"]["pools"][0].clone())
            .unwrap();
    let mut seed = 0xb312_382b_588c_61b9;
    let mut counts = std::collections::BTreeMap::new();
    for _ in 0..12 {
        let p = random_ledger_pool(&base, &mut seed, 0);
        let m = state(&p);
        legacy.fee_numerator = 1_000_000_000_000 + next_random(&mut seed) % 9_000_000_000_000_000;
        let mut reject = |actual: String, expected: &'static str| {
            assert_eq!(actual, expected);
            let key = if expected == "MANAGED_V2_PROFILE" {
                BigUint::from(legacy.fee_numerator)
            } else {
                m.total_supply.0.clone()
            };
            counts
                .entry(expected)
                .or_insert_with(std::collections::BTreeSet::new)
                .insert(key);
        };
        let (h, t) = (m.block_number, m.timestamp);
        let at = t + YEAR;
        let mut healthy = ledger(m);
        healthy.buffer_period_end = at;
        check_collection(&p, h, at).unwrap();
        let mut invalid = |reason, edit: fn(&mut AumCollectionInput)| {
            let mut input = healthy.clone();
            edit(&mut input);
            reject(check_mint(&input, at).unwrap_err(), reason);
        };
        invalid(PARAMS, |x| x.annual_fee = Amount((MAX_RATE + 1).into()));
        invalid(PARAMS, |x| {
            x.cached_protocol_share = Amount((ONE + 1).into())
        });
        invalid(UNINITIALIZED, |x| {
            x.vault_bpt_balance = x.total_supply.clone()
        });
        invalid(LEDGER, |x| {
            x.manager_bpt_balance.0 = &x.total_supply.0 + 1u8
        });
        invalid(LEDGER, |x| x.protocol_bpt_balance = x.total_supply.clone());
        invalid("MANAGED_V2_RECIPIENT_ALIAS", |x| x.same_recipient = true);
        invalid(OVERFLOW, |x| x.total_supply.0 = BigUint::one() << 255usize);
        invalid(OVERFLOW, |x| {
            x.manager_bpt_balance.0 = BigUint::one() << 256usize
        });
        invalid(PAUSED, |x| x.paused = true);
        let overflow_time = u64::from(u32::MAX) + 1;
        reject(check_collection(&p, h, overflow_time).unwrap_err(), WIDTH);
        reject(check_adapter(&p, h - 1, at).unwrap_err(), CONTEXT);
        reject(check_adapter(&p, h, t - 1).unwrap_err(), CONTEXT);
        reject(check_adapter(&p, h, u64::MAX).unwrap_err(), CONTEXT);
        let mut stale = p.clone();
        state_mut(&mut stale).last_collection_timestamp -= 1;
        reject(
            check_adapter(&stale, h, at).unwrap_err(),
            "MANAGED_V2_AUM_VIEW_MISMATCH",
        );
        let mut wide = p.clone();
        state_mut(&mut wide).token_info[0].last_change_block = 1u64 << 32;
        reject(
            check_adapter(&wide, (1u64 << 32) + 1, at).unwrap_err(),
            "MANAGED_V2_VAULT_BLOCK_WIDTH",
        );
        reject(
            check_adapter(&legacy, h, at).unwrap_err(),
            "MANAGED_V2_PROFILE",
        );

        // A source with a zero time delta is admissible even when the
        // first nonzero elapsed second would overflow the annual product.
        let mut huge_supply = p.clone();
        let hm = state_mut(&mut huge_supply);
        hm.virtual_supply.0 += BigUint::one() << 255usize;
        hm.actual_supply = hm.virtual_supply.clone();
        hm.total_supply.0 += BigUint::one() << 255usize;
        check_adapter(&huge_supply, h, t).unwrap();
        reject(check_adapter(&huge_supply, h, t + 1).unwrap_err(), OVERFLOW);

        let v = &m.virtual_supply;
        let rate = &m.management_aum_fee;
        let share = &m.cached_protocol_aum_percentage;
        let last = m.last_collection_timestamp;
        let (getter, split) = check_views(v, at, last, rate, &Amount((ONE + 1).into()));
        getter.unwrap();
        reject(split.unwrap_err(), PARAMS);
        let max = Amount((BigUint::one() << 256usize) - 1u8);
        for (supply, fee, time, code) in [
            (v, Amount((MAX_RATE + 1).into()), at, PARAMS),
            (&Amount(&max.0 + 1u8), rate.clone(), at, PARAMS),
            (&max, rate.clone(), at, OVERFLOW),
            (&max, Amount(1u8.into()), u64::MAX, OVERFLOW),
            (&max, Amount(1u8.into()), at, OVERFLOW),
        ] {
            let (getter, split) = check_views(supply, time, last, &fee, share);
            reject(getter.unwrap_err(), code);
            reject(split.unwrap_err(), code);
        }
        // A valid getter can exceed the subsequent protocol split's product limit.
        let huge = Amount(pow10(59) + &v.0);
        let (getter, split) = check_views(
            &huge,
            at,
            last,
            &Amount(MAX_RATE.into()),
            &Amount(ONE.into()),
        );
        getter.unwrap();
        reject(split.unwrap_err(), OVERFLOW);
        let (getter, split) = check_views(&max, t - 1, last, rate, share);
        assert_eq!(getter.unwrap().actual_supply, max);
        assert_eq!(split.unwrap().actual_supply, max);
    }
    assert_eq!(counts.len(), 11, "{counts:?}");
    assert!(counts.values().all(|states| states.len() >= 10));
    // PROTOCOL_SPLIT and SUPPLY_CONTINUITY are identities once share <= 1
    // and uint256 arithmetic succeeds: ceil(mint * share) <= mint and
    // (total + mint) - registered = virtual + mint.
}

#[test]
fn random_collect_join_token_swap_exit_and_advance() {
    let mut seed = 0x018a_ef73_1104_9250;
    let mut completed = 0;
    for round in 0..112 {
        let p = random_pool(&mut seed);
        let m = state(&p);
        let h = if round % 4 == 0 {
            u64::from(u32::MAX) - 2
        } else {
            m.block_number
        };
        let t = m.timestamp + next_random(&mut seed) % (YEAR / 4);
        let delta = 1 + next_random(&mut seed) % 86_400;
        let (collected, _) = check_collection(&p, h, t).unwrap();
        let funds = |n| BptExecution {
            sender: ACTOR,
            recipient: ACTOR,
            block_number: h + n,
            timestamp: t + n * delta,
        };
        let out_join = round % 2 == 0;
        let amount = if out_join {
            &state(&collected).virtual_supply.0 / 100_000u32
        } else {
            &collected.reserve0.0 / 50u8
        };
        let join = compare(&collected, true, out_join, 0, &amount, funds(1)).unwrap();
        assert!(!join.amount_out.0.is_zero());
        let amount_in = &join.next_pool.reserve0.0 / 20_000u32;
        let (swapped, _) =
            check_regular(&join.next_pool, &amount_in, 0, 1, h + 2, t + 2 * delta).unwrap();
        let out_exit = round % 4 >= 2;
        let amount = if out_exit {
            &swapped.reserve1.0 / 100_000_000u32
        } else {
            &join.amount_out.0 / 2u8
        };
        let exit = compare(&swapped, false, out_exit, 1, &amount, funds(3)).unwrap();
        assert!(exit.consumed_in.0 <= join.amount_out.0);
        let later = t + 3 * delta + 1 + next_random(&mut seed) % (2 * YEAR);
        let expected = reclock(&exit.next_pool, h + 4, later).unwrap();
        let actual = adapter::reclock(&exit.next_pool, h + 4, later).unwrap();
        assert_eq!(actual, expected, "round {round}, after elapsed time");
        completed += 1;
    }
    assert!(completed >= 100);
}
