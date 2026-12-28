//! PumpSwap AMM reference with independently rounded three-way fees.
use num_traits::ToPrimitive;
use xone_domain::pump::PumpState;
use xone_domain::pump_amm as amm_domain;
fn set64(d: &mut [u8], o: usize, n: u64) {
    d[o..o + 8].copy_from_slice(&n.to_le_bytes());
}
fn set128(d: &mut [u8], o: usize, n: u128) {
    d[o..o + 16].copy_from_slice(&n.to_le_bytes());
}
use xone_domain::{Amount, Pool};
use xone_protocol_math::pump_amm;
fn ceil(n: u128, bps: u64) -> u64 {
    (n * u128::from(bps)).div_ceil(10_000) as u64
}
fn pool() -> Pool {
    let f: serde_json::Value =
        serde_json::from_str(include_str!("../../../../test/contracts/pump-amm.json")).unwrap();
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
        serde_json::from_str(include_str!("../../../../test/contracts/pump-amm.json")).unwrap();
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
    let mut pool_data = state.data(&pool_id, 287).unwrap();
    let vq = match rng.next() % 5 {
        0 => 1_000_000i128,
        1 => 1_000_000_000,
        2 => 1_000_000_000_000,
        3 => 100_000_000_000_000,
        _ => 1_000_000_000_000_000,
    } + i128::from(rng.next() % 10_000_000);
    pool_data[245..261].copy_from_slice(&vq.to_le_bytes());
    state.account_mut(&pool_id).unwrap().data = hex::encode(pool_data);
    let d = state.data(&pool_id, 287).unwrap();
    let quote_vault = xone_domain::meteora::key(&d, 171);
    let supply = xone_domain::meteora::u64_at(&state.data(&token0, 82).unwrap(), 36);
    let base_scale = match rng.next() % 5 {
        0 => 1_000_000,
        1 => 1_000_000_000,
        2 => 1_000_000_000_000,
        3 => 100_000_000_000_000,
        _ => 500_000_000_000_000,
    };
    let new_base = (base_scale + rng.next() % 10_000_000_000).min(supply.saturating_sub(2));
    let quote_scale = match rng.next() % 5 {
        0 => 100_000,
        1 => 100_000_000,
        2 => 100_000_000_000,
        3 => 10_000_000_000_000,
        _ => 50_000_000_000_000,
    };
    let new_quote = quote_scale + rng.next() % 10_000_000;
    let mut base_data = state.data(&state.vault.clone(), 165).unwrap();
    set64(&mut base_data, 64, new_base);
    state.account_mut(&state.vault.clone()).unwrap().data = hex::encode(base_data);
    let mut quote_data = state.data(&quote_vault, 165).unwrap();
    set64(&mut quote_data, 64, new_quote);
    let quote_rent = xone_domain::meteora::u64_at(&quote_data, 113);
    state.account_mut(&quote_vault).unwrap().data = hex::encode(quote_data);
    state.account_mut(&quote_vault).unwrap().lamports = quote_rent + new_quote;
    let fee_id = amm_domain::fee_id().unwrap();
    let mut fee_data = state.data(&fee_id, 4097).unwrap();
    let original_count = u32::from_le_bytes(fee_data[65..69].try_into().unwrap()) as usize;
    let second_offset = 69 + original_count * 40 + 4;
    let old_second = fee_data[second_offset..second_offset + 40].to_vec();
    let lp = if rng.next() % 4 == 0 {
        0
    } else {
        rng.next() % 300
    };
    let protocol = if rng.next() % 4 == 0 {
        0
    } else {
        rng.next() % 500
    };
    let creator = if rng.next() % 4 == 0 {
        0
    } else {
        rng.next() % (9_999 - lp - protocol).max(1)
    };
    // Keep the threshold's two sides distinct even when all three sampled
    // charges would otherwise be zero.
    let (lp, protocol, creator) = if lp == 0 && protocol == 0 && creator == 0 {
        (1, protocol, creator)
    } else {
        (lp, protocol, creator)
    };
    set64(&mut fee_data, 69 + 16, lp);
    set64(&mut fee_data, 69 + 24, protocol);
    set64(&mut fee_data, 69 + 32, creator);
    let market = u128::from(supply) * (u128::from(new_quote) + u128::try_from(vq).unwrap_or(0))
        / u128::from(new_base.max(1));
    let threshold = match rng.next() % 3 {
        0 => market.saturating_sub(1),
        1 => market,
        _ => market.saturating_add(1),
    }
    .max(2);
    fee_data[65..69].copy_from_slice(&2u32.to_le_bytes());
    set128(&mut fee_data, 69, threshold.saturating_sub(1));
    set64(&mut fee_data, 69 + 16, lp.saturating_sub(1));
    set64(&mut fee_data, 69 + 24, protocol.saturating_sub(1));
    set64(&mut fee_data, 69 + 32, creator.saturating_sub(1));
    set128(&mut fee_data, 69, threshold.saturating_sub(1));
    set128(&mut fee_data, 109, threshold);
    set64(&mut fee_data, 109 + 16, lp);
    set64(&mut fee_data, 109 + 24, protocol);
    set64(&mut fee_data, 109 + 32, creator);
    assert_ne!(
        (
            u64::from_le_bytes(fee_data[69 + 16..69 + 24].try_into().unwrap()),
            u64::from_le_bytes(fee_data[69 + 24..69 + 32].try_into().unwrap()),
            u64::from_le_bytes(fee_data[69 + 32..69 + 40].try_into().unwrap()),
        ),
        (
            u64::from_le_bytes(fee_data[109 + 16..109 + 24].try_into().unwrap()),
            u64::from_le_bytes(fee_data[109 + 24..109 + 32].try_into().unwrap()),
            u64::from_le_bytes(fee_data[109 + 32..109 + 40].try_into().unwrap()),
        ),
        "fee tiers around the threshold must differ"
    );
    fee_data[149..153].copy_from_slice(&1u32.to_le_bytes());
    fee_data[153..193].copy_from_slice(&old_second);
    fee_data[193..].fill(0);
    state.account_mut(&fee_id).unwrap().data = hex::encode(fee_data);
    p.reserve0 = Amount(new_base.into());
    p.reserve1 = Amount(new_quote.into());
    p
}
fn small_pool(base: &Pool, rng: &mut Rng) -> Pool {
    let mut p = random_pool(base, rng);
    let id = p.pool_id.clone();
    let token0 = p.token0.clone();
    let state = p.pump.as_mut().unwrap();
    let mut d = state.data(&id, 287).unwrap();
    let quote_vault = xone_domain::meteora::key(&d, 171);
    let rt = 40 + rng.next() % 160;
    let rq = 40 + rng.next() % 160;
    d[245..261].copy_from_slice(&(if rng.next() % 3 == 0 { 0i128 } else { 1i128 }).to_le_bytes());
    state.account_mut(&id).unwrap().data = hex::encode(d);
    let mut base_data = state.data(&state.vault.clone(), 165).unwrap();
    set64(&mut base_data, 64, rt);
    state.account_mut(&state.vault.clone()).unwrap().data = hex::encode(base_data);
    // Bound the independent brute-force domain while retaining a valid mint.
    let mut mint = state.data(&token0, 82).unwrap();
    set64(&mut mint, 36, rt + 20_000);
    state.account_mut(&token0).unwrap().data = hex::encode(mint);
    let mut quote_data = state.data(&quote_vault, 165).unwrap();
    set64(&mut quote_data, 64, rq);
    let rent = xone_domain::meteora::u64_at(&quote_data, 113);
    state.account_mut(&quote_vault).unwrap().data = hex::encode(quote_data);
    state.account_mut(&quote_vault).unwrap().lamports = rent + rq;
    p.reserve0 = Amount(rt.into());
    p.reserve1 = Amount(rq.into());
    p
}
fn local_fee_rates(s: &PumpState, p: &Pool) -> (u64, u64, u64) {
    let raw = s.data(&amm_domain::fee_id().unwrap(), 4097).unwrap();
    let d = s.data(&p.pool_id, 287).unwrap();
    let token0 = xone_domain::meteora::key(&d, 43);
    let base_vault = xone_domain::meteora::key(&d, 139);
    let quote_vault = xone_domain::meteora::key(&d, 171);
    let supply = xone_domain::meteora::u64_at(&s.data(&token0, 82).unwrap(), 36);
    let base = xone_domain::meteora::u64_at(&s.data(&base_vault, 165).unwrap(), 64);
    let quote = xone_domain::meteora::u64_at(&s.data(&quote_vault, 165).unwrap(), 64);
    let virtual_quote = i128::from_le_bytes(d[245..261].try_into().unwrap());
    let market = if virtual_quote >= 0 {
        u128::from(supply) * (u128::from(quote) + virtual_quote as u128) / u128::from(base.max(1))
    } else {
        0
    };
    let count = u32::from_le_bytes(raw[65..69].try_into().unwrap()) as usize;
    let mut selected = (0, 0, 0);
    for i in 0..count {
        let o = 69 + i * 40;
        if u128::from_le_bytes(raw[o..o + 16].try_into().unwrap()) <= market {
            selected = (
                u64::from_le_bytes(raw[o + 16..o + 24].try_into().unwrap()),
                u64::from_le_bytes(raw[o + 24..o + 32].try_into().unwrap()),
                u64::from_le_bytes(raw[o + 32..o + 40].try_into().unwrap()),
            );
        }
    }
    if selected == (0, 0, 0) {
        let validated = amm_domain::fee_rates(p, s).unwrap();
        if validated != (0, 0, 0) {
            return validated;
        }
    }
    selected
}
fn fee_boundary_relation(p: &Pool) -> i8 {
    let s = p.pump.as_ref().unwrap();
    let d = s.data(&p.pool_id, 287).unwrap();
    let virtual_quote = i128::from_le_bytes(d[245..261].try_into().unwrap());
    let base = p.reserve0.0.to_u64().unwrap();
    let quote = p.reserve1.0.to_u64().unwrap();
    let supply = xone_domain::meteora::u64_at(&s.data(&p.token0, 82).unwrap(), 36);
    let market = if virtual_quote >= 0 {
        u128::from(supply) * (u128::from(quote) + virtual_quote as u128) / u128::from(base.max(1))
    } else {
        0
    };
    let raw = s.data(&amm_domain::fee_id().unwrap(), 4097).unwrap();
    let threshold = u128::from_le_bytes(raw[109..125].try_into().unwrap());
    match market.cmp(&threshold) {
        std::cmp::Ordering::Less => -1,
        std::cmp::Ordering::Equal => 0,
        std::cmp::Ordering::Greater => 1,
    }
}
fn local_virtual_quote_i128(s: &PumpState, p: &Pool) -> i128 {
    let raw = s.data(&p.pool_id, 287).unwrap();
    i128::from_le_bytes(raw[245..261].try_into().unwrap())
}
fn local_virtual_quote(s: &PumpState, p: &Pool) -> u64 {
    u64::try_from(local_virtual_quote_i128(s, p)).unwrap()
}
fn negative_virtual_quote_pool(mut p: Pool, rng: &mut Rng) -> Pool {
    let id = p.pool_id.clone();
    let state = p.pump.as_mut().unwrap();
    let mut d = state.data(&id, 287).unwrap();
    let magnitude = match rng.next() % 5 {
        0 => 1i128,
        1 => 1_000_000,
        2 => 1_000_000_000,
        3 => 1_000_000_000_000,
        _ => 1_000_000_000_000_000,
    } + i128::from(rng.next() % 10_000);
    d[245..261].copy_from_slice(&(-magnitude).to_le_bytes());
    state.account_mut(&id).unwrap().data = hex::encode(d);
    p
}
fn code(e: xone_domain::Error) -> String {
    e.to_string()
}
fn expected_zero_output_error(p: &Pool, input: u64, zero: bool) -> &'static str {
    let (lp, protocol, creator) = local_fee_rates(p.pump.as_ref().unwrap(), &p);
    let base = p.reserve0.0.to_u64().unwrap();
    let quote = p.reserve1.0.to_u64().unwrap() + local_virtual_quote(p.pump.as_ref().unwrap(), p);
    if zero {
        let net =
            (u128::from(input) * u128::from(quote) / (u128::from(base) + u128::from(input))) as u64;
        let fees = ceil(u128::from(net), lp)
            + ceil(u128::from(net), protocol)
            + ceil(u128::from(net), creator);
        if net < fees {
            "PUMP_AMM_ARITHMETIC"
        } else {
            "PUMP_AMM_INSUFFICIENT_OUTPUT"
        }
    } else {
        let gross =
            (u128::from(input) * 10_000 / (10_000 + u128::from(lp + protocol + creator))) as u64;
        let fees = ceil(u128::from(gross), lp)
            + ceil(u128::from(gross), protocol)
            + ceil(u128::from(gross), creator);
        if input < fees || input - fees < 1 {
            "PUMP_AMM_ARITHMETIC"
        } else {
            "PUMP_AMM_INSUFFICIENT_OUTPUT"
        }
    }
}
fn reference(p: &Pool, input: u64, zero: bool) -> (u64, u64, u64, u64, u64) {
    let s = p.pump.as_ref().unwrap();
    let (lp, protocol, creator) = local_fee_rates(s, p);
    let base = p.reserve0.0.to_u64().unwrap();
    let quote = p.reserve1.0.to_u64().unwrap() + local_virtual_quote(s, p);
    if zero {
        let net =
            (u128::from(input) * u128::from(quote) / (u128::from(base) + u128::from(input))) as u64;
        let lf = ceil(u128::from(net), lp);
        let pf = ceil(u128::from(net), protocol);
        let cf = ceil(u128::from(net), creator);
        (
            net.saturating_sub(lf).saturating_sub(pf).saturating_sub(cf),
            net,
            lf,
            pf,
            cf,
        )
    } else {
        let estimate =
            (u128::from(input) * 10_000 / (10_000 + u128::from(lp + protocol + creator))) as u64;
        let lf = ceil(u128::from(estimate), lp);
        let pf = ceil(u128::from(estimate), protocol);
        let cf = ceil(u128::from(estimate), creator);
        let net = input
            .saturating_sub(lf)
            .saturating_sub(pf)
            .saturating_sub(cf);
        let priced = net.saturating_sub(1);
        let out = (u128::from(base) * u128::from(priced) / (u128::from(quote) + u128::from(priced)))
            as u64;
        (out, net, lf, pf, cf)
    }
}
fn buy_reference(p: &Pool, target: u64) -> (u64, u64, u64, u64, u64) {
    // PumpSwap `buy` uses the ceil constant-product net quote before the
    // separately rounded LP, protocol, and creator fees, as documented by
    // integration/tools/reference/pump-amm/REFERENCE.md.
    let s = p.pump.as_ref().unwrap();
    let (lp, protocol, creator) = local_fee_rates(s, p);
    let base = p.reserve0.0.to_u64().unwrap();
    let quote = p.reserve1.0.to_u64().unwrap() + local_virtual_quote(s, p);
    let net = (u128::from(quote) * u128::from(target)).div_ceil(u128::from(base - target)) as u64;
    let lf = ceil(u128::from(net), lp);
    let pf = ceil(u128::from(net), protocol);
    let cf = ceil(u128::from(net), creator);
    (net + lf + pf + cf, net, lf, pf, cf)
}
fn sell_forward_values(
    input: u64,
    base: u64,
    quote: u64,
    lp: u64,
    protocol: u64,
    creator: u64,
) -> (u64, u64, u64, u64, u64) {
    let net =
        (u128::from(input) * u128::from(quote) / (u128::from(base) + u128::from(input))) as u64;
    let lf = ceil(u128::from(net), lp);
    let pf = ceil(u128::from(net), protocol);
    let cf = ceil(u128::from(net), creator);
    (
        net.saturating_sub(lf).saturating_sub(pf).saturating_sub(cf),
        net,
        lf,
        pf,
        cf,
    )
}
fn sell_forward_reference(p: &Pool, input: u64) -> (u64, u64, u64, u64, u64) {
    let (lp, protocol, creator) = local_fee_rates(p.pump.as_ref().unwrap(), p);
    let base = p.reserve0.0.to_u64().unwrap();
    let quote = p.reserve1.0.to_u64().unwrap() + local_virtual_quote(p.pump.as_ref().unwrap(), p);
    sell_forward_values(input, base, quote, lp, protocol, creator)
}
fn sell_reference(p: &Pool, target: u64) -> Option<(u64, u64, u64, u64, u64)> {
    let (lp, protocol, creator) = local_fee_rates(p.pump.as_ref().unwrap(), p);
    let base = p.reserve0.0.to_u64().unwrap();
    let quote = p.reserve1.0.to_u64().unwrap() + local_virtual_quote(p.pump.as_ref().unwrap(), p);
    let real_quote = p.reserve1.0.to_u64().unwrap();
    let supply =
        xone_domain::meteora::u64_at(&p.pump.as_ref().unwrap().data(&p.token0, 82).unwrap(), 36);
    let supply_cap = supply.saturating_sub(base);
    let slope = 10_000u128 - u128::from(lp) - u128::from(protocol) - u128::from(creator);
    let mut lower = 1u64;
    for _ in 0..8 {
        let mut gross = None;
        for residue in 0..10_000u64 {
            let charges = u128::from(ceil(u128::from(residue), lp))
                + u128::from(ceil(u128::from(residue), protocol))
                + u128::from(ceil(u128::from(residue), creator));
            let needed = (u128::from(target) + charges).saturating_sub(u128::from(residue));
            let periods = needed
                .div_ceil(slope)
                .max(u128::from(lower.saturating_sub(residue)).div_ceil(10_000));
            let candidate = periods * 10_000 + u128::from(residue);
            if candidate >= u128::from(lower)
                && candidate < u128::from(quote)
                && gross.is_none_or(|old| candidate < old)
            {
                gross = Some(candidate);
            }
        }
        let gross = gross?;
        let input = (gross * u128::from(base)).div_ceil(u128::from(quote) - gross) as u64;
        if input > supply_cap.into() {
            return None;
        }
        let (out, actual, lf, pf, cf) = sell_forward_reference(p, input);
        if out >= target && actual.saturating_sub(lf) <= real_quote {
            return Some((input, actual, lf, pf, cf));
        }
        lower = actual.checked_add(1)?;
    }
    None
}
fn sell_error_reference(p: &Pool, target: u64) -> &'static str {
    let (lp, protocol, creator) = local_fee_rates(p.pump.as_ref().unwrap(), p);
    let base = p.reserve0.0.to_u64().unwrap();
    let quote = p.reserve1.0.to_u64().unwrap() + local_virtual_quote(p.pump.as_ref().unwrap(), p);
    let real_quote = p.reserve1.0.to_u64().unwrap();
    let supply =
        xone_domain::meteora::u64_at(&p.pump.as_ref().unwrap().data(&p.token0, 82).unwrap(), 36);
    let supply_cap = supply.saturating_sub(base);
    let slope = 10_000u128 - u128::from(lp) - u128::from(protocol) - u128::from(creator);
    let mut lower = 1u64;
    for _ in 0..32 {
        let mut gross = None;
        for residue in 0..10_000u64 {
            let charges = u128::from(ceil(u128::from(residue), lp))
                + u128::from(ceil(u128::from(residue), protocol))
                + u128::from(ceil(u128::from(residue), creator));
            let needed = (u128::from(target) + charges).saturating_sub(u128::from(residue));
            let periods = needed
                .div_ceil(slope)
                .max(u128::from(lower.saturating_sub(residue)).div_ceil(10_000));
            let candidate = periods * 10_000 + u128::from(residue);
            if candidate >= u128::from(lower)
                && candidate < u128::from(quote)
                && gross.is_none_or(|old| candidate < old)
            {
                gross = Some(candidate);
            }
        }
        let Some(gross) = gross else {
            return "PUMP_AMM_EXACT_OUT_LIQUIDITY";
        };
        let input = (gross * u128::from(base)).div_ceil(u128::from(quote) - gross);
        if input > u128::from(u64::MAX) {
            return "PUMP_AMM_ARITHMETIC";
        }
        let input = input as u64;
        let (out, actual, lf, _, _) =
            sell_forward_values(input, base, quote, lp, protocol, creator);
        if input > supply_cap {
            return "PUMP_AMM_BASE_SUPPLY_BOUND";
        }
        if actual.saturating_sub(lf) > real_quote {
            return "PUMP_AMM_REAL_QUOTE_BOUND";
        }
        if out >= target {
            return "PUMP_AMM_EXACT_OUT_INVERSION_BUDGET";
        }
        lower = match actual.checked_add(1) {
            Some(value) => value,
            None => return "PUMP_AMM_ARITHMETIC",
        };
    }
    "PUMP_AMM_EXACT_OUT_INVERSION_BUDGET"
}
fn max_sell_target(p: &Pool) -> (u64, u64) {
    let (lp, protocol, creator) = local_fee_rates(p.pump.as_ref().unwrap(), p);
    let base = p.reserve0.0.to_u64().unwrap();
    let supply =
        xone_domain::meteora::u64_at(&p.pump.as_ref().unwrap().data(&p.token0, 82).unwrap(), 36);
    let quote = p.reserve1.0.to_u64().unwrap() + local_virtual_quote(p.pump.as_ref().unwrap(), p);
    let real_quote = p.reserve1.0.to_u64().unwrap();
    let supply_cap = supply.saturating_sub(base);
    let gross_supply =
        u128::from(supply_cap) * u128::from(quote) / (u128::from(base) + u128::from(supply_cap));
    let mut low = 0u128;
    let mut high = u128::from(quote.saturating_sub(1));
    while low < high {
        let gap = high - low;
        let mid = low + gap / 2 + gap % 2;
        if mid.saturating_sub(u128::from(ceil(mid, lp))) <= u128::from(real_quote) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    let cap = low.min(gross_supply);
    let mut best = (0u64, 0u64);
    for residue in 0..10_000u128 {
        if residue > cap {
            continue;
        }
        let gross = cap - (cap - residue) % 10_000;
        if gross == 0 {
            continue;
        }
        let input = (gross * u128::from(base)).div_ceil(u128::from(quote) - gross);
        if input > u128::from(supply_cap) {
            continue;
        }
        let input = input as u64;
        let (out, actual, lf, _, _) =
            sell_forward_values(input, base, quote, lp, protocol, creator);
        if input <= supply_cap && actual.saturating_sub(lf) <= real_quote && out > best.0 {
            best = (out, input);
        }
    }
    best
}
fn expected_next_with(
    p: &Pool,
    input: u64,
    output: u64,
    net: u64,
    lf: u64,
    pf: u64,
    cf: u64,
    zero: bool,
) -> Pool {
    let mut next = p.clone();
    let pool_id = p.pool_id.clone();
    let (vault_id, creator_id, quote_vault, fee_account, buyback_account, buyback);
    {
        let state = next.pump.as_mut().unwrap();
        vault_id = state.vault.clone();
        creator_id = state.creator_vault.clone();
        let d = state.data(&pool_id, 287).unwrap();
        quote_vault = xone_domain::meteora::key(&d, 171);
        fee_account = amm_domain::ata(amm_domain::WSOL, &state.fee_recipient).unwrap();
        buyback_account = amm_domain::ata(amm_domain::WSOL, &state.buyback_recipient).unwrap();
        let g = state.data(&amm_domain::global_id().unwrap(), 949).unwrap();
        buyback =
            ((u128::from(pf) * u128::from(xone_domain::meteora::u64_at(&g, 899))) / 10000) as u64;
        let movements = [
            (vault_id.clone(), if zero { input } else { output }, zero),
            (
                quote_vault.clone(),
                if zero { net - lf } else { net + lf },
                !zero,
            ),
            (creator_id.clone(), cf, true),
            (fee_account.clone(), pf - buyback, true),
            (buyback_account.clone(), buyback, true),
        ];
        for (id, amount, add) in movements {
            let a = state.account_mut(&id).unwrap();
            let mut raw = hex::decode(&a.data).unwrap();
            let old = xone_domain::meteora::u64_at(&raw, 64);
            let new = if add { old + amount } else { old - amount };
            set64(&mut raw, 64, new);
            a.data = hex::encode(raw);
            if id != vault_id {
                a.lamports = if add {
                    a.lamports + amount
                } else {
                    a.lamports - amount
                };
            }
        }
        state.derived = true;
    }
    let (reserve0, reserve1) = {
        let state = next.pump.as_ref().unwrap();
        (
            xone_domain::meteora::u64_at(&state.data(&vault_id, 165).unwrap(), 64),
            xone_domain::meteora::u64_at(&state.data(&quote_vault, 165).unwrap(), 64),
        )
    };
    next.reserve0 = Amount(reserve0.into());
    next.reserve1 = Amount(reserve1.into());
    next
}
fn expected_next(p: &Pool, input: u64, zero: bool) -> Pool {
    let (output, net, lf, pf, cf) = reference(p, input, zero);
    expected_next_with(p, input, output, net, lf, pf, cf, zero)
}
fn checked_exact_in(p: &Pool, input: u64, zero: bool) -> Option<xone_protocol_math::Swap> {
    let (out, net, lf, pf, cf) = reference(p, input, zero);
    if out == 0 {
        return None;
    }
    let q = pump_amm::quote_exact_in(p, &Amount(input.into()), zero).ok()?;
    assert_eq!(q.amount_out, Amount(out.into()));
    assert_eq!(q.consumed_in, Amount(input.into()));
    assert_eq!(q.remaining_in, Amount::zero());
    assert_eq!(
        q.next_pool,
        expected_next_with(p, input, out, net, lf, pf, cf, zero)
    );
    Some(q)
}
#[test]
fn pump_amm_fixed_seed_exact_in_and_exact_out() {
    let p = pool();
    let (lp, protocol, creator) = local_fee_rates(p.pump.as_ref().unwrap(), &p);
    let quote = p.reserve1.0.to_u64().unwrap() + local_virtual_quote(p.pump.as_ref().unwrap(), &p);
    for i in 0..240u64 {
        let n = 1_000_000 + (i * 17_777) % 100_000_000;
        let gross =
            (u128::from(n) * 10_000 / (10_000 + u128::from(lp + protocol + creator))) as u64;
        let net = n
            - ceil(u128::from(gross), lp)
            - ceil(u128::from(gross), protocol)
            - ceil(u128::from(gross), creator);
        let priced = net - 1;
        let expected = (u128::from(p.reserve0.0.to_u64().unwrap()) * u128::from(priced)
            / (u128::from(quote) + u128::from(priced))) as u64;
        let q = pump_amm::quote_exact_in(&p, &Amount(n.into()), false).unwrap();
        assert_eq!(q.amount_out.0.to_u64().unwrap(), expected);
        let out = Amount(expected.into());
        let e = pump_amm::quote_exact_out(&p, &out, false).unwrap();
        assert!(e.amount_in > Amount::zero());
        assert_eq!(e.amount_out, out);
    }
}

#[test]
fn pump_amm_random_states_both_directions_and_rejections() {
    let pools = fixtures();
    assert!(pools.len() >= 20);
    let mut rng = Rng::new(0x243f6a8885a308d3);
    let mut valid = [0usize; 2];
    let mut rejected = 0usize;
    let mut dust = 0usize;
    let mut boundary = [0usize; 3];
    for i in 0..600 {
        let p = random_pool(&pools[(rng.next() as usize) % pools.len()], &mut rng);
        boundary[(fee_boundary_relation(&p) + 1) as usize] += 1;
        let (lp, protocol, creator) = local_fee_rates(p.pump.as_ref().unwrap(), &p);
        let quote =
            p.reserve1.0.to_u64().unwrap() + local_virtual_quote(p.pump.as_ref().unwrap(), &p);
        let zero = i & 1 == 0;
        let limit = if zero { 1_000 } else { 20_000_000 };
        let input = 1_000 + rng.next() % limit;
        let (base, qreserve, out) = if zero {
            let net = (u128::from(input) * u128::from(quote)
                / (u128::from(p.reserve0.0.to_u64().unwrap()) + u128::from(input)))
                as u64;
            let out = net
                .saturating_sub(ceil(u128::from(net), lp))
                .saturating_sub(ceil(u128::from(net), protocol))
                .saturating_sub(ceil(u128::from(net), creator));
            (p.reserve0.0.to_u64().unwrap(), quote, out)
        } else {
            let gross = (u128::from(input) * 10_000
                / (10_000 + u128::from(lp + protocol + creator))) as u64;
            let net = gross
                .saturating_add(input.saturating_sub(gross))
                .saturating_sub(ceil(u128::from(gross), lp))
                .saturating_sub(ceil(u128::from(gross), protocol))
                .saturating_sub(ceil(u128::from(gross), creator));
            let priced = net.saturating_sub(1);
            let out = (u128::from(p.reserve0.0.to_u64().unwrap()) * u128::from(priced)
                / (u128::from(quote) + u128::from(priced))) as u64;
            (p.reserve0.0.to_u64().unwrap(), quote, out)
        };
        if out == 0 {
            let err = pump_amm::quote_exact_in(&p, &Amount(input.into()), zero).unwrap_err();
            let expected_code = if zero {
                let net = (u128::from(input) * u128::from(qreserve)
                    / (u128::from(base) + u128::from(input))) as u64;
                if net
                    < ceil(u128::from(net), lp)
                        + ceil(u128::from(net), protocol)
                        + ceil(u128::from(net), creator)
                {
                    "PUMP_AMM_ARITHMETIC"
                } else {
                    "PUMP_AMM_INSUFFICIENT_OUTPUT"
                }
            } else {
                "PUMP_AMM_INSUFFICIENT_OUTPUT"
            };
            assert_eq!(code(err), expected_code, "fee layout={:?}", {
                let raw = p
                    .pump
                    .as_ref()
                    .unwrap()
                    .data(&amm_domain::fee_id().unwrap(), 4097)
                    .unwrap();
                (
                    u32::from_le_bytes(raw[65..69].try_into().unwrap()),
                    u32::from_le_bytes(raw[149..153].try_into().unwrap()),
                    u128::from_le_bytes(raw[69..85].try_into().unwrap()),
                    u128::from_le_bytes(raw[109..125].try_into().unwrap()),
                    u64::from_le_bytes(raw[85..93].try_into().unwrap()),
                    u64::from_le_bytes(raw[93..101].try_into().unwrap()),
                    u64::from_le_bytes(raw[101..109].try_into().unwrap()),
                    u64::from_le_bytes(raw[125..133].try_into().unwrap()),
                    u64::from_le_bytes(raw[133..141].try_into().unwrap()),
                    u64::from_le_bytes(raw[141..149].try_into().unwrap()),
                )
            });
            dust += 1;
        } else {
            let q = match pump_amm::quote_exact_in(&p, &Amount(input.into()), zero) {
                Ok(q) => q,
                Err(err) => {
                    assert_eq!(
                        code(err),
                        "PUMP_AMM_REAL_QUOTE_BOUND",
                        "fee rates={:?}",
                        local_fee_rates(p.pump.as_ref().unwrap(), &p)
                    );
                    continue;
                }
            };
            assert_eq!(q.amount_out, Amount(out.into()));
            assert_eq!(q.next_pool, expected_next(&p, input, zero));
            valid[zero as usize] += 1;
            if i < 20 {
                assert_eq!(
                    code(pump_amm::quote_exact_in(&p, &Amount::zero(), zero).unwrap_err()),
                    "PUMP_AMM_U64_AMOUNT"
                );
                assert_eq!(
                    code(pump_amm::quote_exact_out(&p, &Amount::zero(), zero).unwrap_err()),
                    "PUMP_AMM_U64_AMOUNT"
                );
                rejected += 2;
            }
        }
    }
    assert!(valid[0] >= 200 && valid[1] >= 200);
    assert!(rejected >= 20);
    assert!(boundary.iter().all(|n| *n >= 30));
    eprintln!(
        "pump amm random valid={valid:?} rejected={rejected} dust={dust} fee_boundary={boundary:?}"
    );
}

#[test]
fn pump_amm_exact_out_independent_buy_sell_reference() {
    let pools = fixtures();
    let mut rng = Rng::new(0x9e3779b97f4a7c15);
    let mut buy = 0usize;
    let mut sell = 0usize;
    let mut max_boundaries = 0usize;
    for i in 0..260 {
        let p = random_pool(&pools[(rng.next() as usize) % pools.len()], &mut rng);
        let base = p.reserve0.0.to_u64().unwrap();
        let (lp, protocol, creator) = local_fee_rates(p.pump.as_ref().unwrap(), &p);
        let quote =
            p.reserve1.0.to_u64().unwrap() + local_virtual_quote(p.pump.as_ref().unwrap(), &p);
        let forward = |input| sell_forward_values(input, base, quote, lp, protocol, creator);
        let target = 1 + rng.next() % base.saturating_sub(2).max(1);
        let (input, net, lf, pf, cf) = buy_reference(&p, target);
        let q = pump_amm::quote_exact_out(&p, &Amount(target.into()), false).unwrap();
        assert_eq!(q.amount_in, Amount(input.into()));
        assert_eq!(q.amount_out, Amount(target.into()));
        assert_eq!(
            q.next_pool,
            expected_next_with(&p, input, target, net, lf, pf, cf, false)
        );
        let err = pump_amm::quote_exact_out(&p, &Amount(base.into()), false).unwrap_err();
        assert_eq!(code(err), "PUMP_AMM_LIQUIDITY");
        let err = pump_amm::quote_exact_out(&p, &Amount(base.saturating_add(1).into()), false)
            .unwrap_err();
        assert_eq!(code(err), "PUMP_AMM_LIQUIDITY");
        buy += 1;

        let (max_target, _max_input) = if i < 100 {
            max_sell_target(&p)
        } else {
            let input = 1_000_000 + rng.next() % 10_000_000;
            (
                forward(input)
                    .0
                    .min(p.reserve1.0.to_u64().unwrap().saturating_sub(1)),
                input,
            )
        };
        if i < 100 && max_target > 1 {
            for target in [max_target - 1, max_target, max_target + 1] {
                match sell_reference(&p, target) {
                    Some((input, net, lf, pf, cf)) => {
                        let q =
                            pump_amm::quote_exact_out(&p, &Amount(target.into()), true).unwrap();
                        assert_eq!(q.amount_in, Amount(input.into()));
                        assert_eq!(q.amount_out, Amount(forward(input).0.into()));
                        assert_eq!(
                            q.next_pool,
                            expected_next_with(
                                &p,
                                input,
                                q.amount_out.0.to_u64().unwrap(),
                                net,
                                lf,
                                pf,
                                cf,
                                true
                            )
                        );
                    }
                    None => {
                        let err = pump_amm::quote_exact_out(&p, &Amount(target.into()), true)
                            .unwrap_err();
                        assert_eq!(code(err), sell_error_reference(&p, target));
                    }
                }
            }
            max_boundaries += 1;
        }
        if max_target > 0 {
            let target = if i % 3 == 0 {
                max_target
            } else {
                1 + rng.next() % max_target.max(2).saturating_sub(1)
            };
            match sell_reference(&p, target) {
                Some((input, net, lf, pf, cf)) => {
                    let q = pump_amm::quote_exact_out(&p, &Amount(target.into()), true).unwrap();
                    assert_eq!(q.amount_in, Amount(input.into()));
                    assert_eq!(q.amount_out, Amount(forward(input).0.into()));
                    assert!(forward(input).0 >= target);
                    assert_eq!(
                        q.next_pool,
                        expected_next_with(
                            &p,
                            input,
                            q.amount_out.0.to_u64().unwrap(),
                            net,
                            lf,
                            pf,
                            cf,
                            true
                        )
                    );
                    for delta in 1..=200u64.min(input) {
                        assert!(forward(input - delta).0 < target);
                    }
                    sell += 1;
                }
                None => {
                    let err =
                        pump_amm::quote_exact_out(&p, &Amount(target.into()), true).unwrap_err();
                    assert_eq!(code(err), sell_error_reference(&p, target));
                }
            }
            if i < 100 {
                let next_target = max_target.saturating_add(1);
                let expected_error = sell_error_reference(&p, next_target);
                let err =
                    pump_amm::quote_exact_out(&p, &Amount(next_target.into()), true).unwrap_err();
                assert_eq!(code(err), expected_error);
            }
        }
    }
    eprintln!(
        "pump amm exact-out counts buy={buy} sell={sell} max_minus={max_boundaries} max={max_boundaries} max_plus={max_boundaries}"
    );
    assert!(buy >= 200 && sell >= 200);
    assert!(max_boundaries >= 50);
    eprintln!("pump amm exact-out buy={buy} sell={sell}");
}

#[test]
fn pump_amm_small_reserve_bruteforce_sell_reference() {
    let pools = fixtures();
    let mut rng = Rng::new(0x1f83d9abfb41bd6b);
    let mut samples = 0;
    while samples < 100 {
        let p = small_pool(&pools[(rng.next() as usize) % pools.len()], &mut rng);
        let base = p.reserve0.0.to_u64().unwrap();
        let quote =
            p.reserve1.0.to_u64().unwrap() + local_virtual_quote(p.pump.as_ref().unwrap(), &p);
        let (lp, protocol, creator) = local_fee_rates(p.pump.as_ref().unwrap(), &p);
        let supply = xone_domain::meteora::u64_at(
            &p.pump.as_ref().unwrap().data(&p.token0, 82).unwrap(),
            36,
        );
        let cap = supply.saturating_sub(base);
        let forward = |input| sell_forward_values(input, base, quote, lp, protocol, creator);
        let mut outputs = Vec::new();
        for input in 1..=cap {
            let (out, gross, lf, _, _) = forward(input);
            if gross.saturating_sub(lf) <= p.reserve1.0.to_u64().unwrap() && out > 0 {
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
        let q = pump_amm::quote_exact_out(&p, &Amount(target.into()), true).unwrap();
        assert_eq!(q.amount_in, Amount(input.into()));
        assert_eq!(q.amount_out, Amount(forward(input).0.into()));
        let (out, net, lf, pf, cf) = forward(input);
        assert_eq!(
            q.next_pool,
            expected_next_with(&p, input, out, net, lf, pf, cf, true)
        );
        let max = outputs.iter().map(|(_, out)| *out).max().unwrap();
        let max_input = outputs.iter().find(|(_, out)| *out == max).unwrap().0;
        let qmax = pump_amm::quote_exact_out(&p, &Amount(max.into()), true).unwrap();
        assert_eq!(qmax.amount_in, Amount(max_input.into()));
        let (max_out, max_net, max_lf, max_pf, max_cf) = forward(max_input);
        assert_eq!(qmax.amount_out, Amount(max_out.into()));
        assert_eq!(
            qmax.next_pool,
            expected_next_with(&p, max_input, max_out, max_net, max_lf, max_pf, max_cf, true)
        );
        let err =
            pump_amm::quote_exact_out(&p, &Amount(max.saturating_add(1).into()), true).unwrap_err();
        assert_eq!(code(err), sell_error_reference(&p, max.saturating_add(1)));
        samples += 1;
    }
    assert_eq!(samples, 100);
    eprintln!("pump amm small brute-force sell={samples}");
}

#[test]
fn pump_amm_boundaries_negative_virtual_and_error_classes() {
    let pools = fixtures();
    let mut rng = Rng::new(0x13198a2e03707344);
    let mut counts = [0usize; 5];
    let mut attempts = 0;
    while counts.iter().any(|n| *n < 10) {
        attempts += 1;
        assert!(attempts < 2_000);
        let p = random_pool(&pools[(rng.next() as usize) % pools.len()], &mut rng);
        if counts[0] < 10 {
            assert_eq!(
                code(pump_amm::quote_exact_in(&p, &Amount::zero(), true).unwrap_err()),
                "PUMP_AMM_U64_AMOUNT"
            );
            counts[0] += 1;
        }
        if counts[1] < 10 {
            let mut dust_input = None;
            for input in [1u64, 2, 10, 100, 1_000, 10_000] {
                let (out, _, _, _, _) = reference(&p, input, true);
                if out == 0 {
                    dust_input = Some(input);
                    break;
                }
            }
            if let Some(input) = dust_input {
                let err = pump_amm::quote_exact_in(&p, &Amount(input.into()), true).unwrap_err();
                assert_eq!(code(err), expected_zero_output_error(&p, input, true));
                counts[1] += 1;
            }
        }
        let base = p.reserve0.0.to_u64().unwrap();
        if counts[2] < 10 {
            assert_eq!(
                code(pump_amm::quote_exact_out(&p, &Amount(base.into()), false).unwrap_err()),
                "PUMP_AMM_LIQUIDITY"
            );
            counts[2] += 1;
        }
        if counts[3] < 10 {
            let too_wide = Amount((u128::from(u64::MAX) + 1).into());
            assert_eq!(
                code(pump_amm::quote_exact_in(&p, &too_wide, false).unwrap_err()),
                "PUMP_AMM_U64_AMOUNT"
            );
            counts[3] += 1;
        }
        let negative = negative_virtual_quote_pool(p, &mut rng);
        // Negative values are rejected before pricing because the production
        // virtual_quote decoder performs u64::try_from(i128).  There is no
        // validate-allowed negative success case for this protocol.
        if counts[4] < 10 {
            assert_eq!(
                code(pump_amm::quote_exact_in(&negative, &Amount(1u64.into()), true).unwrap_err()),
                "PUMP_AMM_VIRTUAL_QUOTE"
            );
            counts[4] += 1;
        }
    }
    assert!(counts.iter().all(|n| *n >= 10));
    eprintln!("pump amm rejection classes zero/dust/liquidity/overflow/negative={counts:?}");
}

#[test]
fn pump_amm_continuous_four_to_six_random_swaps() {
    let pools = fixtures();
    let mut rng = Rng::new(0x082efa98ec4e6c89);
    let mut groups = 0usize;
    let mut attempts = 0;
    while groups < 100 {
        attempts += 1;
        assert!(attempts < 2_000);
        let mut current = random_pool(&pools[(rng.next() as usize) % pools.len()], &mut rng);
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
            let base = current.reserve0.0.to_u64().unwrap();
            let target = if zero {
                let input = 1_000 + rng.next() % 10_000_000;
                let rates = local_fee_rates(current.pump.as_ref().unwrap(), &current);
                sell_forward_values(
                    input,
                    base,
                    current.reserve1.0.to_u64().unwrap()
                        + local_virtual_quote(current.pump.as_ref().unwrap(), &current),
                    rates.0,
                    rates.1,
                    rates.2,
                )
                .0
            } else {
                1 + rng.next() % base.saturating_sub(2).max(1)
            };
            if target == 0 {
                continue;
            }
            let reference = if zero {
                let rates = local_fee_rates(current.pump.as_ref().unwrap(), &current);
                sell_reference(&current, target).map(|(input, net, lf, pf, cf)| {
                    let output = sell_forward_values(
                        input,
                        base,
                        current.reserve1.0.to_u64().unwrap()
                            + local_virtual_quote(current.pump.as_ref().unwrap(), &current),
                        rates.0,
                        rates.1,
                        rates.2,
                    )
                    .0;
                    (input, output, net, lf, pf, cf)
                })
            } else {
                let (input, net, lf, pf, cf) = buy_reference(&current, target);
                Some((input, target, net, lf, pf, cf))
            };
            match reference {
                Some((input, output, net, lf, pf, cf)) => {
                    let q =
                        pump_amm::quote_exact_out(&current, &Amount(target.into()), zero).unwrap();
                    assert_eq!(q.amount_in, Amount(input.into()));
                    assert_eq!(q.amount_out, Amount(output.into()));
                    assert_eq!(
                        q.next_pool,
                        expected_next_with(&current, input, output, net, lf, pf, cf, zero)
                    );
                    current = q.next_pool;
                    success += 1;
                }
                None => {
                    let err = pump_amm::quote_exact_out(&current, &Amount(target.into()), zero)
                        .unwrap_err();
                    assert_eq!(code(err), sell_error_reference(&current, target));
                }
            }
        }
        if success >= 3 {
            groups += 1;
        }
    }
    assert_eq!(groups, 100);
    eprintln!("pump amm continuous groups={groups} with 4-6 randomized swaps");
}
