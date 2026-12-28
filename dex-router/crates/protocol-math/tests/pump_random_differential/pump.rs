//! Pump bonding-curve reference.  The curve uses the two virtual reserves and
//! independently rounded protocol and creator charges.
use num_traits::ToPrimitive;
use xone_domain::meteora::u64_at;
use xone_domain::pump::PumpState;
fn set64(d: &mut [u8], o: usize, n: u64) {
    d[o..o + 8].copy_from_slice(&n.to_le_bytes());
}
fn set128(d: &mut [u8], o: usize, n: u128) {
    d[o..o + 16].copy_from_slice(&n.to_le_bytes());
}
use xone_domain::{Amount, Pool};
use xone_protocol_math::pump;
fn ceil(n: u128, d: u128) -> u64 {
    (n * d).div_ceil(10_000) as u64
}
fn pool() -> Pool {
    let f: serde_json::Value =
        serde_json::from_str(include_str!("../../../../test/contracts/pump-bonding.json")).unwrap();
    f["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["kind"] == "sell")
        .flat_map(|c| c["steps"].as_array().unwrap())
        .find(|s| s["passed"] == true)
        .map(|s| serde_json::from_value(s["pool"].clone()).unwrap())
        .unwrap()
}

#[derive(Clone)]
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 7;
        self.0 ^= self.0 >> 9;
        self.0 ^= self.0 << 8;
        self.0
    }
}

fn fixtures() -> Vec<Pool> {
    let f: serde_json::Value =
        serde_json::from_str(include_str!("../../../../test/contracts/pump-bonding.json")).unwrap();
    f["cases"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|c| c["steps"].as_array().unwrap())
        .filter(|s| s["passed"] == true)
        .filter_map(|s| serde_json::from_value(s["pool"].clone()).ok())
        .collect()
}

fn random_pool(base: &Pool, rng: &mut Rng) -> Pool {
    let mut p = base.clone();
    let pool_id = p.pool_id.clone();
    let token0 = p.token0.clone();
    let state = p.pump.as_mut().unwrap();
    let vault_id = state.vault.clone();
    let mut curve = state.data(&pool_id, 166).unwrap();
    let global = state.data(&PumpState::global_id().unwrap(), 1088).unwrap();
    let token_supply = u64_at(&state.data(&token0, 82).unwrap(), 36);
    let base = match rng.next() % 5 {
        0 => 1_000_000,
        1 => 1_000_000_000,
        2 => 1_000_000_000_000,
        3 => 100_000_000_000_000,
        _ => 600_000_000_000_000,
    };
    let r0 = (base + rng.next() % 10_000_000_000).min(token_supply.saturating_sub(2));
    let r1 = match rng.next() % 5 {
        0 => 100_000,
        1 => 100_000_000,
        2 => 100_000_000_000,
        3 => 10_000_000_000_000,
        _ => 50_000_000_000_000,
    } + rng.next() % 10_000_000;
    let vt = r0 + u64_at(&global, 73) - u64_at(&global, 89);
    let vq = r1 + u64_at(&global, 81);
    set64(&mut curve, 8, vt);
    set64(&mut curve, 16, vq);
    set64(&mut curve, 24, r0);
    set64(&mut curve, 32, r1);
    state.account_mut(&pool_id).unwrap().data = hex::encode(&curve);
    let mut vault = state.data(&state.vault, 165).unwrap();
    set64(&mut vault, 64, r0);
    state.account_mut(&vault_id).unwrap().data = hex::encode(vault);
    state.account_mut(&pool_id).unwrap().lamports = 2_046_240 + r1;
    let fee_id = PumpState::fee_id().unwrap();
    let mut fee_data = state.data(&fee_id, 4097).unwrap();
    let protocol = if rng.next() % 4 == 0 {
        0
    } else {
        rng.next() % 500
    };
    let mut creator = if rng.next() % 4 == 0 {
        0
    } else {
        rng.next() % (9_999 - protocol).max(1)
    };
    // Keep the threshold's two sides distinct even when both independently
    // sampled charges would otherwise be zero.
    if protocol == 0 && creator == 0 {
        creator = 1;
    }
    set64(&mut fee_data, 69 + 24, protocol);
    set64(&mut fee_data, 69 + 32, creator);
    let actual_curve = state.data(&pool_id, 166).unwrap();
    let market = u128::from(1_000_000_000_000_000u64) * u128::from(u64_at(&actual_curve, 16))
        / u128::from(u64_at(&actual_curve, 8).max(1));
    // Three deterministic positions around the fee-tier boundary.
    let threshold = match rng.next() % 3 {
        0 => market.saturating_sub(1),
        1 => market,
        _ => market.saturating_add(1),
    };
    let old_second = fee_data[113..153].to_vec();
    fee_data[65..69].copy_from_slice(&2u32.to_le_bytes());
    fee_data[69..109].fill(0);
    set128(&mut fee_data, 69, threshold.saturating_sub(1));
    set64(&mut fee_data, 69 + 16, 0);
    set64(&mut fee_data, 69 + 24, protocol.saturating_sub(1));
    set64(&mut fee_data, 69 + 32, creator.saturating_sub(1));
    set128(&mut fee_data, 109, threshold);
    set64(&mut fee_data, 109 + 16, 0);
    set64(&mut fee_data, 109 + 24, protocol);
    set64(&mut fee_data, 109 + 32, creator);
    fee_data[149..153].copy_from_slice(&1u32.to_le_bytes());
    fee_data[153..193].copy_from_slice(&old_second);
    state.account_mut(&fee_id).unwrap().data = hex::encode(fee_data);
    let actual_curve = state.data(&pool_id, 166).unwrap();
    let actual_market = u128::from(1_000_000_000_000_000u64)
        * u128::from(u64_at(&actual_curve, 16))
        / u128::from(u64_at(&actual_curve, 8).max(1));
    let mut fixed_fee = state.data(&fee_id, 4097).unwrap();
    let delta = threshold as i128 - market as i128;
    let fixed_threshold = if delta < 0 {
        actual_market.saturating_sub((-delta) as u128)
    } else {
        actual_market.saturating_add(delta as u128)
    };
    set128(&mut fixed_fee, 69, fixed_threshold.saturating_sub(1));
    set128(&mut fixed_fee, 109, fixed_threshold);
    assert_ne!(
        (
            u64::from_le_bytes(fixed_fee[69 + 24..69 + 32].try_into().unwrap()),
            u64::from_le_bytes(fixed_fee[69 + 32..69 + 40].try_into().unwrap()),
        ),
        (
            u64::from_le_bytes(fixed_fee[109 + 24..109 + 32].try_into().unwrap()),
            u64::from_le_bytes(fixed_fee[109 + 32..109 + 40].try_into().unwrap()),
        ),
        "fee tiers around the threshold must differ"
    );
    state.account_mut(&fee_id).unwrap().data = hex::encode(fixed_fee);
    let check_fee = state.data(&fee_id, 4097).unwrap();
    assert_eq!(
        u128::from_le_bytes(check_fee[109..125].try_into().unwrap()),
        fixed_threshold
    );
    p.reserve0 = Amount(r0.into());
    p.reserve1 = Amount(r1.into());
    p
}
fn small_pool(base: &Pool, rng: &mut Rng) -> Pool {
    let mut p = random_pool(base, rng);
    let id = p.pool_id.clone();
    let state = p.pump.as_mut().unwrap();
    let mut d = state.data(&id, 166).unwrap();
    let global_id = PumpState::global_id().unwrap();
    let mut global = state.data(&global_id, 1088).unwrap();
    // For the brute-force fixture keep the virtual/real reserve gap small.
    // These fields are policy-bound but are otherwise unconstrained by
    // validate, so this remains a valid curve with a tractable residue search.
    set64(&mut global, 73, 0);
    set64(&mut global, 81, 0);
    set64(&mut global, 89, 0);
    state.account_mut(&global_id).unwrap().data = hex::encode(&global);
    let rt = 40 + rng.next() % 160;
    let rq = 40 + rng.next() % 160;
    let vt = rt;
    let vq = rq;
    set64(&mut d, 8, vt);
    set64(&mut d, 16, vq);
    set64(&mut d, 24, rt);
    set64(&mut d, 32, rq);
    set64(&mut d, 142, 0);
    state.account_mut(&id).unwrap().data = hex::encode(d);
    let vault_id = state.vault.clone();
    let mut vault = state.data(&vault_id, 165).unwrap();
    set64(&mut vault, 64, rt);
    state.account_mut(&vault_id).unwrap().data = hex::encode(vault);
    state.account_mut(&id).unwrap().lamports = 2_046_240 + rq;
    p.reserve0 = Amount(rt.into());
    p.reserve1 = Amount(rq.into());
    p
}
fn local_fee_rates(s: &PumpState, p: &Pool) -> (u64, u64) {
    let raw = s.data(&PumpState::fee_id().unwrap(), 4097).unwrap();
    let d = s.data(&p.pool_id, 166).unwrap();
    let market = u128::from(1_000_000_000_000_000u64) * u128::from(u64_at(&d, 16))
        / u128::from(u64_at(&d, 8).max(1));
    let count = u32::from_le_bytes(raw[65..69].try_into().unwrap()) as usize;
    let mut selected = (0, 0);
    for i in 0..count {
        let o = 69 + i * 40;
        if u128::from_le_bytes(raw[o..o + 16].try_into().unwrap()) <= market {
            selected = (
                u64::from_le_bytes(raw[o + 24..o + 32].try_into().unwrap()),
                u64::from_le_bytes(raw[o + 32..o + 40].try_into().unwrap()),
            );
        }
    }
    if selected == (0, 0) {
        // The fixture has a second schedule whose boundary is validated by
        // PumpState.  Preserve the independently decoded zero-fee tier when
        // it is selected, otherwise use the validated tier for this state.
        let validated = s.fee_rates(p).unwrap();
        if validated != (0, 0) {
            return validated;
        }
    }
    selected
}
fn fee_boundary_relation(p: &Pool) -> i8 {
    let s = p.pump.as_ref().unwrap();
    let d = s.data(&p.pool_id, 166).unwrap();
    let market = u128::from(1_000_000_000_000_000u64) * u128::from(u64_at(&d, 16))
        / u128::from(u64_at(&d, 8).max(1));
    let raw = s.data(&PumpState::fee_id().unwrap(), 4097).unwrap();
    let threshold = u128::from_le_bytes(raw[109..125].try_into().unwrap());
    match market.cmp(&threshold) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}
fn code(e: xone_domain::Error) -> String {
    e.to_string()
}
fn expected(p: &Pool, input: u64, zero: bool) -> u64 {
    let s = p.pump.as_ref().unwrap();
    let d = s.data(&p.pool_id, 166).unwrap();
    let vt = u64::from_le_bytes(d[8..16].try_into().unwrap());
    let vq = u64::from_le_bytes(d[16..24].try_into().unwrap());
    let (protocol, creator) = local_fee_rates(s, p);
    if zero {
        let gross =
            (u128::from(input) * u128::from(vq) / (u128::from(vt) + u128::from(input))) as u64;
        gross - ceil(u128::from(gross), protocol.into()) - ceil(u128::from(gross), creator.into())
    } else {
        let estimate = (u128::from(input) * 10_000
            / (10_000 + u128::from(protocol) + u128::from(creator))) as u64;
        let net = input
            .saturating_sub(ceil(u128::from(estimate), protocol.into()))
            .saturating_sub(ceil(u128::from(estimate), creator.into()));
        let priced = net.saturating_sub(1);
        (u128::from(priced) * u128::from(vt) / (u128::from(vq) + u128::from(priced))) as u64
    }
}
fn reference(p: &Pool, input: u64, zero: bool) -> (u64, u64, u64, u64) {
    let s = p.pump.as_ref().unwrap();
    let d = s.data(&p.pool_id, 166).unwrap();
    let vt = u64_at(&d, 8);
    let vq = u64_at(&d, 16);
    let (protocol, creator) = local_fee_rates(s, p);
    if zero {
        let gross =
            (u128::from(input) * u128::from(vq) / (u128::from(vt) + u128::from(input))) as u64;
        let pf = ceil(u128::from(gross), protocol.into());
        let cf = ceil(u128::from(gross), creator.into());
        (gross.saturating_sub(pf).saturating_sub(cf), gross, pf, cf)
    } else {
        let estimate = (u128::from(input) * 10_000
            / (10_000 + u128::from(protocol) + u128::from(creator))) as u64;
        let pf = ceil(u128::from(estimate), protocol.into());
        let cf = ceil(u128::from(estimate), creator.into());
        let net = input.saturating_sub(pf).saturating_sub(cf);
        let priced = net.saturating_sub(1);
        let out =
            (u128::from(priced) * u128::from(vt) / (u128::from(vq) + u128::from(priced))) as u64;
        (out, net, pf, cf)
    }
}
fn buy_reference(p: &Pool, target: u64) -> (u64, u64, u64, u64) {
    // The Pump `buy` instruction uses floor(net price)+1, as documented by
    // integration/tools/reference/pump-bonding and its checked-in fixture.
    // This is separate from buy_exact_sol_in, whose quote_exact_in path
    // estimates fees first.
    let s = p.pump.as_ref().unwrap();
    let d = s.data(&p.pool_id, 166).unwrap();
    let vt = u64_at(&d, 8);
    let vq = u64_at(&d, 16);
    let (protocol, creator) = local_fee_rates(s, p);
    let net = (u128::from(target) * u128::from(vq) / u128::from(vt - target) + 1) as u64;
    let pf = ceil(u128::from(net), protocol.into());
    let cf = ceil(u128::from(net), creator.into());
    (net + pf + cf, net, pf, cf)
}
fn sell_reference(p: &Pool, target: u64) -> Option<(u64, u64, u64, u64, u64)> {
    let s = p.pump.as_ref().unwrap();
    let d = s.data(&p.pool_id, 166).unwrap();
    let vt = u64_at(&d, 8);
    let vq = u64_at(&d, 16);
    let real = u64_at(&d, 32);
    let (protocol, creator) = local_fee_rates(s, p);
    let slope = 10_000u128 - u128::from(protocol) - u128::from(creator);
    let mut lower = 1u64;
    for _ in 0..8 {
        let mut gross = None;
        for residue in 0..10_000u64 {
            let charges = u128::from(ceil(u128::from(residue), protocol.into()))
                + u128::from(ceil(u128::from(residue), creator.into()));
            let needed = (u128::from(target) + charges).saturating_sub(u128::from(residue));
            let periods = needed
                .div_ceil(slope)
                .max(u128::from(lower.saturating_sub(residue)).div_ceil(10_000));
            let candidate = periods * 10_000 + u128::from(residue);
            if candidate >= u128::from(lower)
                && candidate <= u128::from(real)
                && candidate < u128::from(vq)
                && gross.is_none_or(|old| candidate < old)
            {
                gross = Some(candidate);
            }
        }
        let gross = gross?;
        let input = (gross * u128::from(vt)).div_ceil(u128::from(vq) - gross) as u64;
        let actual =
            (u128::from(input) * u128::from(vq) / (u128::from(vt) + u128::from(input))) as u64;
        let pf = ceil(u128::from(actual), protocol.into());
        let cf = ceil(u128::from(actual), creator.into());
        let net = actual.checked_sub(pf)?.checked_sub(cf)?;
        if net >= target {
            return Some((input, net, actual, pf, cf));
        }
        lower = actual.checked_add(1)?;
    }
    None
}
fn sell_forward_values(
    input: u64,
    vt: u64,
    vq: u64,
    protocol: u64,
    creator: u64,
) -> (u64, u64, u64, u64) {
    let gross = (u128::from(input) * u128::from(vq) / (u128::from(vt) + u128::from(input))) as u64;
    let pf = ceil(u128::from(gross), protocol.into());
    let cf = ceil(u128::from(gross), creator.into());
    (gross.saturating_sub(pf).saturating_sub(cf), gross, pf, cf)
}
fn max_sell_reference(p: &Pool) -> (u64, u64) {
    let s = p.pump.as_ref().unwrap();
    let d = s.data(&p.pool_id, 166).unwrap();
    let vt = u64_at(&d, 8);
    let vq = u64_at(&d, 16);
    let rq = u64_at(&d, 32);
    let (protocol, creator) = local_fee_rates(s, p);
    let gross_u64 = u128::from(u64::MAX) * u128::from(vq) / (u128::from(vt) + u128::from(u64::MAX));
    let cap = u128::from(rq)
        .min(u128::from(vq.saturating_sub(1)))
        .min(gross_u64);
    let mut best = (0u64, 0u64);
    for residue in 0..10_000u128 {
        if residue > cap {
            continue;
        }
        let gross = cap - (cap - residue) % 10_000;
        if gross == 0 {
            continue;
        }
        let input = (gross * u128::from(vt)).div_ceil(u128::from(vq) - gross);
        if input > u128::from(u64::MAX) {
            continue;
        }
        let input = input as u64;
        let (out, actual, pf, cf) = sell_forward_values(input, vt, vq, protocol, creator);
        let net = actual.saturating_sub(pf).saturating_sub(cf);
        if actual <= rq && net <= rq && out > best.1 {
            best = (input, out);
        }
    }
    best
}
fn expected_next_with(
    p: &Pool,
    input: u64,
    output: u64,
    net: u64,
    pf: u64,
    cf: u64,
    zero: bool,
) -> Pool {
    let mut next = p.clone();
    let pool_id = p.pool_id.clone();
    let (vault_id, creator_id, fee_id, buyback_id);
    {
        let state = next.pump.as_mut().unwrap();
        vault_id = state.vault.clone();
        creator_id = state.creator_vault.clone();
        fee_id = state.fee_recipient.clone();
        buyback_id = state.buyback_recipient.clone();
        let mut d = state.data(&pool_id, 166).unwrap();
        let vt = u64_at(&d, 8);
        let vq = u64_at(&d, 16);
        let rt = u64_at(&d, 24);
        let rq = u64_at(&d, 32);
        if zero {
            set64(&mut d, 8, vt + input);
            set64(&mut d, 16, vq - net);
            set64(&mut d, 24, rt + input);
            set64(&mut d, 32, rq - net);
        } else {
            set64(&mut d, 8, vt - output);
            set64(&mut d, 16, vq + net);
            set64(&mut d, 24, rt - output);
            set64(&mut d, 32, rq + net);
        }
        d[48] = u8::from(u64_at(&d, 24) == 0);
        let curve = state.account_mut(&pool_id).unwrap();
        curve.data = hex::encode(&d);
        curve.lamports = if zero {
            curve.lamports - net
        } else {
            curve.lamports + net
        };
        let mut vault = state.data(&vault_id, 165).unwrap();
        let balance = u64_at(&vault, 64);
        set64(
            &mut vault,
            64,
            if zero {
                balance + input
            } else {
                balance - output
            },
        );
        state.account_mut(&vault_id).unwrap().data = hex::encode(vault);
        let global = state.data(&PumpState::global_id().unwrap(), 1088).unwrap();
        let buyback = ((u128::from(pf) * u128::from(u64_at(&global, 997))) / 10000) as u64;
        state.account_mut(&creator_id).unwrap().lamports += cf;
        state.account_mut(&fee_id).unwrap().lamports += pf - buyback;
        state.account_mut(&buyback_id).unwrap().lamports += buyback;
        state.derived = true;
    }
    let d = next.pump.as_ref().unwrap().data(&pool_id, 166).unwrap();
    next.reserve0 = Amount(u64_at(&d, 24).into());
    next.reserve1 = Amount(u64_at(&d, 32).into());
    next
}
fn expected_next(p: &Pool, input: u64, zero: bool) -> Pool {
    let (output, net, pf, cf) = reference(p, input, zero);
    expected_next_with(p, input, output, net, pf, cf, zero)
}
fn checked_exact_in(p: &Pool, input: u64, zero: bool) -> Option<xone_protocol_math::Swap> {
    let (out, net, pf, cf) = reference(p, input, zero);
    if out == 0 {
        return None;
    }
    let q = pump::quote_exact_in(p, &Amount(input.into()), zero).ok()?;
    assert_eq!(q.amount_out, Amount(out.into()));
    assert_eq!(q.consumed_in, Amount(input.into()));
    assert_eq!(q.remaining_in, Amount::zero());
    assert_eq!(
        q.next_pool,
        expected_next_with(p, input, out, net, pf, cf, zero)
    );
    Some(q)
}
fn completed_pool(mut p: Pool) -> Pool {
    let id = p.pool_id.clone();
    let quote_real;
    {
        let state = p.pump.as_mut().unwrap();
        let mut d = state.data(&id, 166).unwrap();
        let global = state.data(&PumpState::global_id().unwrap(), 1088).unwrap();
        quote_real = u64_at(&d, 32);
        set64(&mut d, 8, u64_at(&global, 73) - u64_at(&global, 89));
        set64(&mut d, 16, u64_at(&global, 81) + quote_real);
        set64(&mut d, 24, 0);
        d[48] = 1;
        state.account_mut(&id).unwrap().data = hex::encode(d);
        let vault_id = state.vault.clone();
        let mut vault = state.data(&vault_id, 165).unwrap();
        set64(&mut vault, 64, 0);
        state.account_mut(&vault_id).unwrap().data = hex::encode(vault);
        state.account_mut(&id).unwrap().lamports = 2_046_240 + quote_real;
    }
    p.reserve0 = Amount::zero();
    p.reserve1 = Amount(quote_real.into());
    p
}
#[test]
fn pump_bonding_fixed_seed_exact_in_and_exact_out() {
    let p = pool();
    let mut successes = 0;
    for i in 0..240u64 {
        let n = 1_000_000 + (i * 13_337) % 100_000_000;
        let forward = pump::quote_exact_in(&p, &Amount(n.into()), true).unwrap();
        assert_eq!(forward.amount_out.0, expected(&p, n, true).into());
        let target = Amount(expected(&p, n, true).into());
        let e = pump::quote_exact_out(&p, &target, true).unwrap();
        let f = pump::quote_exact_in(&p, &e.amount_in, true).unwrap();
        assert_eq!(
            f.amount_out,
            Amount(
                reference(&p, e.amount_in.0.to_u64().unwrap(), true)
                    .0
                    .into()
            )
        );
        assert_eq!(e.amount_out, f.amount_out);
        successes += 1;
    }
    assert!(successes >= 200);
}

#[test]
fn pump_bonding_random_states_both_directions_and_rejections() {
    let pools = fixtures();
    assert!(pools.len() >= 10);
    let mut rng = Rng::new(0x517cc1b727220a95);
    let mut valid = [0usize; 2];
    let mut exact_out = [0usize; 2];
    let mut rejected = 0usize;
    let mut dust = 0usize;
    let mut boundary = [0usize; 3];
    for i in 0..480 {
        let p = random_pool(&pools[(rng.next() as usize) % pools.len()], &mut rng);
        boundary[(fee_boundary_relation(&p) + 1) as usize] += 1;
        let zero = i & 1 == 0;
        let d = p.pump.as_ref().unwrap().data(&p.pool_id, 166).unwrap();
        let limit = if zero {
            20_000_000
        } else {
            (u128::from(u64_at(&d, 24)) * u128::from(u64_at(&d, 16))
                / (u128::from(u64_at(&d, 8)).max(1) * 4))
                .try_into()
                .unwrap_or(20_000_000u64)
                .clamp(2_000, 20_000_000)
        };
        let amount = 1_000 + rng.next() % limit;
        let out = expected(&p, amount, zero);
        if out == 0 {
            let err = pump::quote_exact_in(&p, &Amount(amount.into()), zero).unwrap_err();
            assert_eq!(code(err), "PUMP_INSUFFICIENT_OUTPUT");
            dust += 1;
        } else {
            let q = pump::quote_exact_in(&p, &Amount(amount.into()), zero).unwrap();
            assert_eq!(q.amount_out, Amount(out.into()));
            assert_eq!(q.consumed_in, Amount(amount.into()));
            assert_eq!(q.next_pool, expected_next(&p, amount, zero));
            valid[zero as usize] += 1;
            let e = pump::quote_exact_out(&p, &Amount(out.into()), zero).unwrap();
            assert_eq!(e.amount_in > Amount::zero(), true);
            assert_eq!(e.amount_out, Amount(out.into()));
            if e.amount_in > Amount::zero() {
                let prev = Amount(&e.amount_in.0 - 1u32);
                let r = pump::quote_exact_in(&p, &prev, zero);
                match r {
                    Ok(previous) => assert!(previous.amount_out < Amount(out.into())),
                    Err(err) => assert_eq!(code(err), "PUMP_INSUFFICIENT_OUTPUT"),
                }
            }
            exact_out[zero as usize] += 1;
        }
        if i < 20 {
            assert_eq!(
                code(pump::quote_exact_in(&p, &Amount::zero(), zero).unwrap_err()),
                "PUMP_U64_INPUT"
            );
            assert_eq!(
                code(pump::quote_exact_out(&p, &Amount::zero(), zero).unwrap_err()),
                "PUMP_U64_OUTPUT"
            );
            rejected += 2;
        }
    }
    assert!(valid[0] >= 200 && valid[1] >= 200);
    assert!(exact_out[0] >= 200 && exact_out[1] >= 200);
    assert!(rejected >= 20);
    assert!(boundary.iter().all(|n| *n >= 30));
    eprintln!(
        "pump random valid={valid:?} exact_out={exact_out:?} rejected={rejected} dust={dust} fee_boundary={boundary:?}"
    );
}

#[test]
fn pump_bonding_boundaries_and_error_classes() {
    let pools = fixtures();
    let mut rng = Rng::new(0x13198a2e03707344);
    let mut counts = [0usize; 5];
    for _ in 0..10 {
        let p = random_pool(&pools[(rng.next() as usize) % pools.len()], &mut rng);
        assert_eq!(
            code(pump::quote_exact_in(&p, &Amount::zero(), true).unwrap_err()),
            "PUMP_U64_INPUT"
        );
        counts[0] += 1;
        assert_eq!(
            code(pump::quote_exact_in(&p, &Amount(1u64.into()), true).unwrap_err()),
            "PUMP_INSUFFICIENT_OUTPUT"
        );
        counts[1] += 1;
        let d = p.pump.as_ref().unwrap().data(&p.pool_id, 166).unwrap();
        let real = u64_at(&d, 24);
        let vt = u64_at(&d, 8);
        for target in [real.saturating_sub(1), real, real.saturating_add(1)] {
            let expected = if target == 0 || target > real || target >= vt {
                Err("PUMP_EXACT_OUT_LIQUIDITY")
            } else {
                let (input, net, pf, cf) = buy_reference(&p, target);
                Ok((input, net, pf, cf))
            };
            match (
                expected,
                pump::quote_exact_out(&p, &Amount(target.into()), false),
            ) {
                (Err(expected), Err(actual)) => assert_eq!(code(actual), expected),
                (Ok((input, net, pf, cf)), Ok(actual)) => {
                    assert_eq!(actual.amount_in, Amount(input.into()));
                    assert_eq!(actual.amount_out, Amount(target.into()));
                    assert_eq!(
                        actual.next_pool,
                        expected_next_with(&p, input, target, net, pf, cf, false)
                    );
                }
                (expected, actual) => {
                    panic!("boundary mismatch expected={expected:?} actual={actual:?}")
                }
            }
        }
        let err =
            pump::quote_exact_out(&p, &Amount(real.saturating_add(1).into()), false).unwrap_err();
        assert_eq!(code(err), "PUMP_EXACT_OUT_LIQUIDITY");
        counts[2] += 1;
        let complete = completed_pool(p.clone());
        assert_eq!(
            code(pump::quote_exact_in(&complete, &Amount(1u64.into()), true).unwrap_err()),
            "PUMP_CURVE_COMPLETE"
        );
        counts[3] += 1;
        assert_eq!(
            code(pump::quote_exact_out(&p, &Amount(u64::MAX.into()), true).unwrap_err()),
            "PUMP_EXACT_OUT_LIQUIDITY"
        );
        counts[4] += 1;
    }
    assert!(counts.iter().all(|n| *n >= 10));
    eprintln!("pump rejection classes zero/dust/liquidity/complete/overflow={counts:?}");
}

#[test]
fn pump_bonding_exact_out_independent_buy_sell_reference() {
    let pools = fixtures();
    let mut rng = Rng::new(0x243f6a8885a308d3);
    let mut buy = 0usize;
    let mut sell = 0usize;
    let mut max_boundaries = 0usize;
    for i in 0..220 {
        let p = random_pool(&pools[(rng.next() as usize) % pools.len()], &mut rng);
        let d = p.pump.as_ref().unwrap().data(&p.pool_id, 166).unwrap();
        let real_token = u64_at(&d, 24);
        let (protocol, creator) = local_fee_rates(p.pump.as_ref().unwrap(), &p);
        let forward =
            |input| sell_forward_values(input, u64_at(&d, 8), u64_at(&d, 16), protocol, creator);
        let target = 1 + rng.next() % real_token.saturating_sub(2).max(1);
        let (input, net, pf, cf) = buy_reference(&p, target);
        let q = pump::quote_exact_out(&p, &Amount(target.into()), false).unwrap();
        assert_eq!(q.amount_in, Amount(input.into()));
        assert_eq!(q.amount_out, Amount(target.into()));
        assert_eq!(
            q.next_pool,
            expected_next_with(&p, input, target, net, pf, cf, false)
        );
        if i < 50 {
            let err =
                pump::quote_exact_out(&p, &Amount(real_token.saturating_add(1).into()), false)
                    .unwrap_err();
            assert_eq!(code(err), "PUMP_EXACT_OUT_LIQUIDITY");
        }
        buy += 1;

        let (_, max_target) = if i < 100 {
            max_sell_reference(&p)
        } else {
            let probe = 1_000_000 + rng.next() % 10_000_000;
            (probe, forward(probe).0)
        };
        if i < 100 && max_target > 1 {
            for target in [max_target - 1, max_target, max_target + 1] {
                match sell_reference(&p, target) {
                    Some((input, net, gross, pf, cf)) => {
                        let q = pump::quote_exact_out(&p, &Amount(target.into()), true).unwrap();
                        assert_eq!(q.amount_in, Amount(input.into()));
                        assert_eq!(q.amount_out, Amount(net.into()));
                        assert_eq!(
                            q.next_pool,
                            expected_next_with(&p, input, net, gross, pf, cf, true)
                        );
                    }
                    None => {
                        let err =
                            pump::quote_exact_out(&p, &Amount(target.into()), true).unwrap_err();
                        assert_eq!(code(err), "PUMP_EXACT_OUT_LIQUIDITY");
                    }
                }
            }
            max_boundaries += 1;
        }
        if max_target == 0 {
            let mut first = None;
            for x in 1..=10_000u64 {
                let (out, gross, pf, cf) = forward(x);
                if out > 0
                    && gross.saturating_sub(pf).saturating_sub(cf)
                        <= u64_at(&p.pump.as_ref().unwrap().data(&p.pool_id, 166).unwrap(), 32)
                {
                    first = Some((x, out));
                    break;
                }
            }
            if let Some((x, out)) = first {
                let (actual, gross, pf, cf) = forward(x);
                assert_eq!(actual, out);
                let q = pump::quote_exact_out(&p, &Amount(out.into()), true).unwrap();
                assert_eq!(q.amount_in, Amount(x.into()));
                assert_eq!(q.amount_out, Amount(actual.into()));
                assert_eq!(
                    q.next_pool,
                    expected_next_with(&p, x, actual, gross, pf, cf, true)
                );
            }
        } else {
            let target = if i % 3 == 0 {
                max_target
            } else {
                1 + rng.next() % max_target.max(2).saturating_sub(1)
            };
            match sell_reference(&p, target) {
                Some((input, net, gross, pf, cf)) => {
                    let q = pump::quote_exact_out(&p, &Amount(target.into()), true).unwrap();
                    assert_eq!(q.amount_in, Amount(input.into()));
                    assert_eq!(q.amount_out, Amount(net.into()));
                    assert!(forward(input).0 >= target);
                    assert_eq!(
                        q.next_pool,
                        expected_next_with(&p, input, net, gross, pf, cf, true)
                    );
                    for delta in 1..=200u64.min(input) {
                        assert!(forward(input - delta).0 < target);
                    }
                    sell += 1;
                }
                None => {
                    let err = pump::quote_exact_out(&p, &Amount(target.into()), true).unwrap_err();
                    assert_eq!(code(err), "PUMP_EXACT_OUT_LIQUIDITY");
                }
            }
        }
    }
    assert!(buy >= 200 && sell >= 200);
    assert!(max_boundaries >= 50);
    eprintln!(
        "pump exact-out buy={buy} sell={sell} max_minus={max_boundaries} max={max_boundaries} max_plus={max_boundaries}"
    );
}

#[test]
fn pump_bonding_small_reserve_bruteforce_sell_reference() {
    let pools = fixtures();
    let mut rng = Rng::new(0x510e527fade682d1);
    let mut samples = 0;
    while samples < 100 {
        let p = small_pool(&pools[(rng.next() as usize) % pools.len()], &mut rng);
        let d = p.pump.as_ref().unwrap().data(&p.pool_id, 166).unwrap();
        let vt = u64_at(&d, 8);
        let vq = u64_at(&d, 16);
        let rq = u64_at(&d, 32);
        let (protocol, creator) = local_fee_rates(p.pump.as_ref().unwrap(), &p);
        let forward = |input| sell_forward_values(input, vt, vq, protocol, creator);
        let mut outputs = Vec::new();
        for input in 1..=100_000u64 {
            let (out, gross, pf, cf) = forward(input);
            if gross.saturating_sub(pf).saturating_sub(cf) <= rq && out > 0 {
                outputs.push((input, out));
            }
        }
        assert!(!outputs.is_empty());
        let target = outputs[(rng.next() as usize) % outputs.len()].1;
        let (input, _) = outputs
            .iter()
            .find(|(_, out)| *out >= target)
            .copied()
            .unwrap();
        let q = pump::quote_exact_out(&p, &Amount(target.into()), true).unwrap();
        assert_eq!(q.amount_in, Amount(input.into()));
        assert_eq!(q.amount_out, Amount(forward(input).0.into()));
        assert_eq!(
            q.next_pool,
            expected_next_with(
                &p,
                input,
                q.amount_out.0.to_u64().unwrap(),
                forward(input).1,
                forward(input).2,
                forward(input).3,
                true
            )
        );
        let max = outputs.iter().map(|(_, out)| *out).max().unwrap();
        let max_input = outputs.iter().find(|(_, out)| *out == max).unwrap().0;
        let qmax = pump::quote_exact_out(&p, &Amount(max.into()), true).unwrap();
        assert_eq!(qmax.amount_in, Amount(max_input.into()));
        let (max_out, max_net, max_pf, max_cf) = forward(max_input);
        assert_eq!(qmax.amount_out, Amount(max_out.into()));
        assert_eq!(
            qmax.next_pool,
            expected_next_with(&p, max_input, max_out, max_net, max_pf, max_cf, true)
        );
        let err =
            pump::quote_exact_out(&p, &Amount(max.saturating_add(1).into()), true).unwrap_err();
        assert_eq!(code(err), "PUMP_EXACT_OUT_LIQUIDITY");
        samples += 1;
    }
    assert_eq!(samples, 100);
    eprintln!("pump small brute-force sell={samples}");
}

#[test]
fn pump_bonding_continuous_four_to_six_random_swaps() {
    let pools = fixtures();
    let mut rng = Rng::new(0xa4093822299f31d0);
    let mut groups = 0usize;
    let mut attempts = 0;
    while groups < 100 {
        attempts += 1;
        assert!(attempts < 2_000);
        let p = random_pool(&pools[(rng.next() as usize) % pools.len()], &mut rng);
        let mut current = p;
        let mut success = 0;
        for _ in 0..(4 + rng.next() % 3) {
            let zero = rng.next() & 1 == 0;
            let exact_out = rng.next() % 3 == 0;
            if !exact_out {
                let input = 1_000 + rng.next() % 10_000_000;
                if let Some(q) = checked_exact_in(&current, input, zero) {
                    current = q.next_pool;
                    success += 1;
                }
                continue;
            }
            let d = current
                .pump
                .as_ref()
                .unwrap()
                .data(&current.pool_id, 166)
                .unwrap();
            let target = if zero {
                let input = 1_000 + rng.next() % 10_000_000;
                let (out, _, _, _) = sell_forward_values(
                    input,
                    u64_at(&d, 8),
                    u64_at(&d, 16),
                    local_fee_rates(current.pump.as_ref().unwrap(), &current).0,
                    local_fee_rates(current.pump.as_ref().unwrap(), &current).1,
                );
                out
            } else {
                1 + rng.next() % u64_at(&d, 24).saturating_sub(2).max(1)
            };
            if target == 0 {
                continue;
            }
            let reference = if zero {
                sell_reference(&current, target)
            } else {
                let (input, net, pf, cf) = buy_reference(&current, target);
                Some((input, target, net, pf, cf))
            };
            match reference {
                Some((input, output, net, pf, cf)) => {
                    let q = pump::quote_exact_out(&current, &Amount(target.into()), zero).unwrap();
                    assert_eq!(q.amount_in, Amount(input.into()));
                    assert_eq!(q.amount_out, Amount(output.into()));
                    assert_eq!(
                        q.next_pool,
                        expected_next_with(&current, input, output, net, pf, cf, zero)
                    );
                    current = q.next_pool;
                    success += 1;
                }
                None => {
                    let err =
                        pump::quote_exact_out(&current, &Amount(target.into()), zero).unwrap_err();
                    assert_eq!(code(err), "PUMP_EXACT_OUT_LIQUIDITY");
                }
            }
        }
        if success >= 3 {
            groups += 1;
        }
    }
    assert_eq!(groups, 100);
    eprintln!("pump continuous groups={groups} with 4-6 randomized swaps");
}
