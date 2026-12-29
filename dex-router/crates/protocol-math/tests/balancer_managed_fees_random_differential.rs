//! ManagedPool, revision e281ff40583c39bf1d46c322334b2b13936e0e33.
//! Sources in integration/tools/reference/balancer-multi/sources/<revision>/pkg:
//! pool-weighted/contracts/{WeightedMath,smart/ManagedPool}.sol and
//! pool-utils/contracts/BaseMinimalSwapInfoPool.sol. The observer in
//! balancer-managed-fees/ManagedFeesHarness.sol records scaled callback amounts.
//! Keep callback accounting separate from the Vault's integral token transfers.

#[allow(dead_code)]
#[path = "support/log_exp_reference.rs"]
mod log_exp_reference;

use log_exp_reference::{pow_down, pow_up};
use num_bigint::BigUint as N;
use num_traits::{One, Zero};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{err, Result, Snapshot};
use xone_protocol_math::balancer_managed_fees::{self as sut, ManagedFeeQuote, ManagedFeeState};

const WAD: u64 = 1_000_000_000_000_000_000;
const MIN_FEE: u64 = 1_000_000_000_000;
const MAX_FEE: u64 = 800_000_000_000_000_000;

#[derive(Clone, Debug)]
struct Request {
    cash: Vec<N>,
    weights: Vec<N>,
    scales: Vec<N>,
    fee: N,
    state: ManagedFeeState,
    i: usize,
    j: usize,
    exact_out: bool,
    amount: N,
}

#[derive(Debug)]
struct Observation {
    pre: [N; 2],
    post: [N; 2],
    net: N,
    gross: N,
    out: N,
    invariants: Option<[N; 2]>,
}

fn word(x: N) -> Result<N> {
    if x.bits() > 256 {
        return Err(err("BALANCER_MANAGED_UINT256"));
    }
    Ok(x)
}

fn ceil(n: N, d: &N) -> N {
    (n + d - 1u8) / d
}

// The harness admits compressed weights (whose sum may drift), but its scale
// for a token with d decimals is exactly 10^(36-d).
fn admission(r: &Request) -> Result<()> {
    if r.exact_out && r.amount.is_zero() {
        return Err(err("EXACT_OUT_ZERO_OUTPUT"));
    }
    let s = &r.state;
    let owner = &s.owner_balance;
    let collector = &s.protocol_collector_balance;
    let issued = &s.total_supply;
    for v in [
        owner,
        collector,
        issued,
        &s.protocol_swap_fee,
        &s.management_swap_fee,
    ] {
        word(v.clone())?;
    }
    let covered = if s.same_recipient {
        owner == collector && owner <= issued
    } else {
        owner + collector <= *issued
    };
    if !covered
        || issued.is_zero()
        || s.protocol_swap_fee > N::from(WAD / 2)
        || s.management_swap_fee > WAD.into()
    {
        return Err(err("BALANCER_MANAGED_FEE_STATE"));
    }
    if !(N::from(MIN_FEE)..=N::from(MAX_FEE)).contains(&r.fee) {
        return Err(err("BALANCER_MANAGED_SWAP_FEE"));
    }
    let len = r.cash.len();
    if !(2..=38).contains(&len) || [r.scales.len(), r.weights.len()] != [len; 2] {
        return Err(err("BALANCER_MANAGED_LENGTH"));
    }
    if r.i == r.j || r.i.max(r.j) >= len {
        return Err(err("BALANCER_MANAGED_INDEX"));
    }
    for ((cash, w), scale) in r.cash.iter().zip(&r.weights).zip(&r.scales) {
        word(w.clone())?;
        if w.is_zero() || w > &WAD.into() {
            return Err(err("BALANCER_MANAGED_WEIGHT"));
        }
        let digits = scale.to_str_radix(10).len();
        if !(19..=37).contains(&digits) || *scale != N::from(10u8).pow(digits as u32 - 1) {
            return Err(err("BALANCER_MANAGED_SCALE"));
        }
        if cash.bits() > 112 {
            return Err(err("BALANCER_MANAGED_UINT112"));
        }
        if cash.is_zero() {
            return Err(err("BALANCER_MANAGED_ZERO_BALANCE"));
        }
    }
    word(r.amount.clone())?;
    Ok(())
}

// WeightedMath._calculateInvariant evaluated on just the two selected assets.
// Unchanged terms cancel before the ratio is taken.
fn invariant(r: &Request, pair: &[N; 2]) -> Result<N> {
    let x = pow_down(&pair[0], &r.weights[r.i])?;
    let y = pow_down(&pair[1], &r.weights[r.j])?;
    let value = word(x * y)? / WAD;
    if value.is_zero() {
        return Err(err("BALANCER_MANAGED_ZERO_INVARIANT"));
    }
    Ok(value)
}

// WeightedMath._calcDueProtocolSwapFeeBptAmount. The debt is settled at once
// by minting: after dilution, the recipients should own k of the new supply.
// Fixed-point floors apply *before* each division. There is no carried debt
// field in the original callback or ManagedFeeState.
fn due(r: &Request, obs: &mut Observation, observe_zero: bool) -> Result<(N, N)> {
    let one = N::from(WAD);
    let p = &r.state.protocol_swap_fee;
    let m = &r.state.management_swap_fee;
    let rate = p + (&one - p) * m / WAD;
    if !rate.is_zero() || observe_zero {
        obs.invariants = Some([invariant(r, &obs.pre)?, invariant(r, &obs.post)?]);
    }
    if rate.is_zero() {
        return Ok((N::zero(), N::zero()));
    }
    let [before, after] = obs.invariants.as_ref().unwrap();
    let growth = word(after * WAD)? / before;
    if growth <= one {
        return Ok((N::zero(), N::zero()));
    }
    let earned = word((&growth - &one) * &rate)? / WAD;
    let k = word(earned * WAD)? / growth;
    assert!(k < one);
    let principal = word(&r.state.total_supply * k.clone())? / WAD;
    let debt = word(principal * WAD)? / (&one - k);
    // ManagedPool._payProtocolAndManagementFees gives the protocol first
    // claim, rounding both its share of the fee and its mint upwards.
    let protocol = ceil(word(&debt * ceil(p * WAD, &rate))?, &one);
    let management = debt - &protocol;
    Ok((protocol, management))
}

fn model(r: &Request, observe_zero: bool) -> Result<(ManagedFeeQuote, Observation)> {
    admission(r)?;
    let (i, j) = (r.i, r.j);
    let one = N::from(WAD);
    let keep = &one - &r.fee;
    let unit_in = &r.scales[i] / WAD;
    let unit_out = &r.scales[j] / WAD;
    let a = &r.cash[i] * &unit_in;
    let b = &r.cash[j] * &unit_out;
    let (wi, wo) = (&r.weights[i], &r.weights[j]);

    // Solve (a+net)^wi (b-out)^wo = a^wi b^wo in the requested direction.
    // GIVEN_OUT pays the fee after rounding to raw units in the Vault, but
    // the pool prices its fee share using the unrounded scaled net.
    let (net, out, amount_in, amount_out) = if r.exact_out {
        let out = word(&r.amount * &r.scales[j])? / WAD;
        if &out * 10u8 > &b * 3u8 {
            return Err(err("BALANCER_MANAGED_MAX_OUT_RATIO"));
        }
        let factor = pow_up(&ceil(&b * WAD, &(&b - &out)), &ceil(wo * WAD, wi))?;
        let net = ceil(word(&a * (factor - &one))?, &one);
        let input = ceil(word(ceil(word(&net * WAD)?, &r.scales[i]) * WAD)?, &keep);
        (net, out, input, r.amount.clone())
    } else {
        // floor(x * keep) = x - ceil(x * fee). Check the actual Solidity
        // product even though we use the complementary expression.
        word(&r.amount * &r.fee)?;
        let raw_net = &r.amount * &keep / WAD;
        let net = word(raw_net * &r.scales[i])? / WAD;
        if &net * 10u8 > &a * 3u8 {
            return Err(err("BALANCER_MANAGED_MAX_IN_RATIO"));
        }
        let factor = pow_up(&ceil(&a * WAD, &(&a + &net)), &(wi * WAD / wo))?;
        let out = &b * (&one - factor.min(one.clone())) / WAD;
        let output = &out / &unit_out;
        (net, out, r.amount.clone(), output)
    };
    let gross = ceil(word(&net * WAD)?, &keep);
    let mut cash = r.cash.clone();
    cash[i] += &amount_in;
    cash[j] -= &amount_out;
    if cash[i].bits() > 112 {
        return Err(err("BALANCER_MANAGED_UINT112"));
    }
    let mut observation = Observation {
        post: [word(&a + &gross)?, &b - &out],
        pre: [a, b],
        net,
        gross,
        out,
        invariants: None,
    };
    let (protocol_bpt, management_bpt) = due(r, &mut observation, observe_zero)?;
    let minted = &protocol_bpt + &management_bpt;
    let mut next = r.state.clone();
    next.total_supply = word(next.total_supply + &minted)?;
    // Admission bounds each wallet by supply. Monotone mints can overflow
    // neither wallet if the final supply fits, even for overlapping roles.
    next.owner_balance += if next.same_recipient {
        &minted
    } else {
        &management_bpt
    };
    next.protocol_collector_balance += if next.same_recipient {
        &minted
    } else {
        &protocol_bpt
    };
    Ok((
        ManagedFeeQuote {
            amount_in,
            amount_out,
            next_balances: cash,
            next_state: next,
            protocol_bpt,
            management_bpt,
        },
        observation,
    ))
}

fn compare(r: &Request, fixture: bool) -> Result<(ManagedFeeQuote, Observation)> {
    let expected = model(r, fixture);
    let quote = if r.exact_out {
        sut::quote_exact_out
    } else {
        sut::quote_exact_in
    };
    let actual = quote(
        &r.cash, &r.weights, &r.scales, &r.fee, &r.amount, r.i, r.j, &r.state,
    );
    assert_eq!(actual.as_ref(), expected.as_ref().map(|(q, _)| q), "{r:?}");
    expected
}

fn number(v: &Value) -> N {
    v.as_str().unwrap().parse().unwrap()
}

fn numbers(v: &Value) -> Vec<N> {
    v.as_array().unwrap().iter().map(number).collect()
}

fn ledger(v: &Value) -> ManagedFeeState {
    ManagedFeeState {
        total_supply: number(&v["total_supply"]),
        owner_balance: number(&v["owner_balance"]),
        protocol_collector_balance: number(&v["protocol_collector_balance"]),
        management_swap_fee: number(&v["management_swap_fee"]),
        protocol_swap_fee: number(&v["protocol_swap_fee"]),
        same_recipient: v["same_recipient"].as_bool().unwrap(),
    }
}

fn original(c: &Value) -> Request {
    let exact_out = c.get("output").is_some();
    Request {
        cash: numbers(&c["balances"]),
        weights: numbers(&c["weights"]),
        scales: numbers(&c["scales"]),
        fee: number(&c["fee"]),
        state: ledger(&c["state"]),
        i: c["index_in"].as_u64().unwrap() as usize,
        j: c["index_out"].as_u64().unwrap() as usize,
        amount: number(&c[if exact_out { "output" } else { "input" }]),
        exact_out,
    }
}

fn calibrated_success(r: &Request, c: &Value) -> ManagedFeeQuote {
    let (q, obs) = compare(r, true).unwrap();
    let e = &c["expected"];
    assert_eq!(
        q,
        ManagedFeeQuote {
            amount_in: number(if r.exact_out {
                &e["amount_in"]
            } else {
                &c["input"]
            }),
            amount_out: number(if r.exact_out {
                &c["output"]
            } else {
                &e["amount_out"]
            }),
            next_balances: numbers(&e["next_balances"]),
            next_state: ledger(&e["next_state"]),
            protocol_bpt: number(&e["protocol_bpt"]),
            management_bpt: number(&e["management_bpt"]),
        }
    );
    // The compact GIVEN_OUT corpus retains the receipt and full ledger,
    // but omits the observer's intermediate fields.
    if r.exact_out {
        return q;
    }
    let v = &c["internal"];
    assert_eq!(obs.net, number(&v["net_scaled"]));
    assert_eq!(obs.gross, number(&v["reconstructed_gross_scaled"]));
    assert_eq!(obs.out, number(&v["amount_out_scaled"]));
    assert_eq!(obs.pre.as_slice(), numbers(&v["pre_balances"]));
    assert_eq!(obs.post.as_slice(), numbers(&v["post_balances"]));
    assert_eq!(
        obs.invariants.unwrap(),
        [number(&v["pre_invariant"]), number(&v["post_invariant"])]
    );
    assert_eq!(
        obs.gross != &q.amount_in * &r.scales[r.i] / WAD,
        v["reconstructed_gross_differs"]
    );
    assert_eq!(
        obs.out != &q.amount_out * &r.scales[r.j] / WAD,
        v["pre_downscale_differs"]
    );
    q
}

#[test]
fn fixture_original_observer_sequences_and_rollbacks() {
    let file = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test/contracts/balancer-managed-fees.json");
    let corpus: Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    assert_eq!(
        corpus["reference"]["revision"],
        "e281ff40583c39bf1d46c322334b2b13936e0e33"
    );
    let mut stored = BTreeMap::new();
    let mut steps = 0;
    for seq in corpus["sequences"].as_array().unwrap() {
        let mut cash = numbers(&seq["balances"]);
        let mut state = ledger(&seq["state"]);
        for step in seq["steps"].as_array().unwrap() {
            let r = original(step);
            assert_eq!(r.cash, cash);
            assert_eq!(r.state, state);
            assert_eq!(r.weights, numbers(&seq["weights"]));
            assert_eq!(r.scales, numbers(&seq["scales"]));
            assert_eq!(r.fee, number(&seq["fee"]));
            let q = calibrated_success(&r, step);
            cash = q.next_balances;
            state = q.next_state;
            steps += 1;
        }
        stored.insert(seq["steps"][0]["pool"].as_str().unwrap(), cash);
    }
    assert_eq!((stored.len(), steps), (30, 120));
    let cases = corpus["cases"].as_array().unwrap();
    let mut guards = BTreeSet::new();
    for guard in corpus["guards"].as_array().unwrap() {
        let idx = guard["case_index"].as_u64().unwrap() as usize;
        for (key, field) in cases[idx]["expected"].as_object().unwrap() {
            assert_eq!(field, &guard[key]);
        }
        assert!(guards.insert(idx));
    }
    let (mut good, mut bad) = (0, 0);
    for (idx, c) in cases.iter().enumerate() {
        let r = original(c);
        let e = &c["expected"];
        if e["reverted"] == true {
            let code = match e["reason"].as_str().unwrap() {
                "BAL#304" => "BALANCER_MANAGED_MAX_IN_RATIO",
                "BAL#526" => "BALANCER_MANAGED_UINT112",
                "BAL#000" | "BAL#003" => "BALANCER_MANAGED_UINT256",
                other => panic!("unmapped Solidity error {other}"),
            };
            assert_eq!(compare(&r, false).unwrap_err().0, code, "case {idx}");
            assert_eq!(r.state, ledger(&e["next_state"]));
            assert_eq!(e["rollback_verified"], true);
            // The two guard transactions run after the four-step sequence
            // with injected callback balances. The Vault keeps its stored cash.
            let unchanged = if guards.remove(&idx) {
                &stored[c["pool"].as_str().unwrap()]
            } else {
                &r.cash
            };
            assert_eq!(*unchanged, numbers(&e["next_balances"]));
            bad += 1;
        } else {
            calibrated_success(&r, c);
            good += 1;
        }
    }
    assert!(guards.is_empty());
    assert_eq!((good, bad), (275, 82));
}

#[test]
fn fixture_exact_out_original_callbacks_and_ledger() {
    let corpus: Value =
        serde_json::from_str(include_str!("fixtures/managed_fee_exact_out.json")).unwrap();
    assert_eq!(
        corpus["reference"]["revision"],
        "e281ff40583c39bf1d46c322334b2b13936e0e33"
    );
    let (mut good, mut reverted, mut zero, mut steps) = (0, 0, 0, 0);
    for c in corpus["cases"].as_array().unwrap() {
        let r = original(c);
        let e = &c["expected"];
        if r.amount.is_zero() {
            // The harness accepts a no-op. The router rejects a zero target
            // before invoking the callback.
            assert_eq!(number(&e["amount_in"]), N::zero());
            assert_eq!(r.cash, numbers(&e["next_balances"]));
            assert_eq!(r.state, ledger(&e["next_state"]));
            assert_eq!(compare(&r, false).unwrap_err().0, "EXACT_OUT_ZERO_OUTPUT");
            zero += 1;
        } else if e["reverted"] == true {
            let code = match e["reason"].as_str().unwrap() {
                "BAL#305" => "BALANCER_MANAGED_MAX_OUT_RATIO",
                "BAL#526" => "BALANCER_MANAGED_UINT112",
                "BAL#000" => "BALANCER_MANAGED_UINT256",
                other => panic!("unmapped Solidity error {other}"),
            };
            assert_eq!(compare(&r, false).unwrap_err().0, code);
            assert_eq!(r.state, ledger(&e["next_state"]));
            assert_eq!(e["rollback_verified"], true);
            reverted += 1;
        } else {
            calibrated_success(&r, c);
            good += 1;
        }
    }
    for seq in corpus["sequences"].as_array().unwrap() {
        let mut cash = numbers(&seq["balances"]);
        let mut state = ledger(&seq["state"]);
        for c in seq["steps"].as_array().unwrap() {
            let r = original(c);
            assert_eq!((&r.cash, &r.state), (&cash, &state));
            let quote = calibrated_success(&r, c);
            cash = quote.next_balances;
            state = quote.next_state;
            steps += 1;
        }
    }
    assert_eq!((good, reverted, zero, steps), (8, 3, 1, 4));
}

#[test]
fn fixture_wire_all_ordered_pairs_in_both_modes() {
    let wire: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/managed-fees-wire.json"
    ))
    .unwrap();
    let bytes = hex::decode(wire["protobuf_hex"].as_str().unwrap()).unwrap();
    assert_eq!(hex::encode(Sha256::digest(bytes)), wire["protobuf_sha256"]);
    let snap: Snapshot = serde_json::from_value(wire["snapshot"].clone()).unwrap();
    snap.validate(
        &snap.reference.owner_service,
        snap.reference.owner_assignment_version,
    )
    .unwrap();
    let mut count = 0;
    for p in &snap.pools {
        let a = p.multi_asset.as_ref().unwrap();
        let s = a.managed_fees.as_ref().unwrap();
        for i in 0..a.assets.len() {
            for j in (0..a.assets.len()).filter(|&j| j != i) {
                for exact_out in [false, true] {
                    let r = Request {
                        cash: a.assets.iter().map(|v| v.balance.0.clone()).collect(),
                        scales: a.assets.iter().map(|v| v.scaling.0.clone()).collect(),
                        weights: a.weights.iter().map(|v| v.0.clone()).collect(),
                        state: ManagedFeeState {
                            total_supply: s.total_supply.0.clone(),
                            protocol_swap_fee: s.protocol_swap_fee.0.clone(),
                            management_swap_fee: s.management_swap_fee.0.clone(),
                            owner_balance: s.owner_balance.0.clone(),
                            protocol_collector_balance: s.protocol_collector_balance.0.clone(),
                            same_recipient: s.owner == s.protocol_collector,
                        },
                        fee: p.fee_numerator.into(),
                        i,
                        j,
                        exact_out,
                        amount: &a.assets[if exact_out { j } else { i }].balance.0 / 137u16 + 1u8,
                    };
                    let q = compare(&r, false).unwrap().0;
                    assert!(!q.protocol_bpt.is_zero() && !q.management_bpt.is_zero());
                    count += 1;
                }
            }
        }
    }
    assert_eq!(count, 12);
}

struct Random(u64);
impl Random {
    fn draw(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }

    fn request(&mut self, n: usize, exact_out: bool) -> Request {
        let i = self.draw(n as u64) as usize;
        let j = (i + 1 + self.draw(n as u64 - 1) as usize) % n;
        let same = self.draw(3) == 0;
        let supply = N::from(self.draw(10_000_000) + 100_000) * WAD + self.draw(WAD);
        let owner = &supply * self.draw(501) / 1000u16;
        let collector = if same {
            owner.clone()
        } else {
            &supply * self.draw(501) / 1000u16
        };
        let mut cash = Vec::new();
        let mut scales = Vec::new();
        let sizes: Vec<u64> = (0..n).map(|_| self.draw(12) + 1).collect();
        let total = sizes.iter().sum::<u64>();
        let mut weights = Vec::new();
        // Reserve at least 1% per token. Distribute the rest proportionally.
        let extra = WAD - WAD / 100 * n as u64;
        for size in sizes {
            let decimals = self.draw(19) as u32;
            let unit = N::from(10u8).pow(decimals);
            cash.push(&unit * (50_000 + self.draw(1_000_000)) + N::from(self.draw(WAD)) % unit);
            scales.push(N::from(10u8).pow(36 - decimals));
            weights.push(N::from(WAD / 100 + size * extra / total));
        }
        let remainder = N::from(WAD) - weights.iter().sum::<N>();
        weights[i] += remainder;
        let (protocol, manager) = match self.draw(10) {
            0 => (0, 0),
            1 => (0, self.draw(WAD) + 1),
            2 => (self.draw(WAD / 2) + 1, 0),
            3 => (WAD / 2, WAD),
            _ => (self.draw(WAD / 2), self.draw(WAD)),
        };
        Request {
            cash,
            scales,
            weights,
            i,
            j,
            exact_out,
            amount: N::one(),
            fee: match self.draw(8) {
                0 => MIN_FEE,
                1 => MAX_FEE,
                _ => self.draw(MAX_FEE - MIN_FEE) + MIN_FEE,
            }
            .into(),
            state: ManagedFeeState {
                total_supply: supply,
                owner_balance: owner,
                protocol_collector_balance: collector,
                protocol_swap_fee: protocol.into(),
                management_swap_fee: manager.into(),
                same_recipient: same,
            },
        }
    }
}

#[test]
fn random_both_modes_settle_all_bpt_debt_and_carry_the_entire_ledger() {
    for exact_out in [false, true] {
        let mut rng = Random(0x0cc0_8936_f064_67b9 ^ u64::from(exact_out));
        let mut sizes = BTreeSet::new();
        let (mut success, mut joint, mut aliases, mut zero, mut rounded) = (0, 0, 0, 0, 0);
        for k in 0..200 {
            let mut r = rng.request(2 + k % 37, exact_out);
            for round in 0..2 {
                let base = &r.cash[if exact_out { r.j } else { r.i }];
                r.amount = match rng.draw(10) {
                    0 => N::one(),
                    1 => base * 3u8 / 10u8,
                    _ => base * (rng.draw(250_000) + 1) / 1_000_000u64 + 1u8,
                };
                let (q, obs) = compare(&r, false).unwrap();
                let delta = &q.next_state.total_supply - &r.state.total_supply;
                assert_eq!(delta, &q.management_bpt + &q.protocol_bpt);
                sizes.insert(r.cash.len());
                success += 1;
                joint += usize::from(!q.protocol_bpt.is_zero() && !q.management_bpt.is_zero());
                aliases += usize::from(r.state.same_recipient && !delta.is_zero());
                zero += usize::from(delta.is_zero());
                rounded += usize::from(obs.gross != &q.amount_in * &r.scales[r.i] / WAD);
                if round == 0 {
                    r.cash = q.next_balances;
                    r.state = q.next_state;
                    std::mem::swap(&mut r.i, &mut r.j);
                }
            }
        }
        assert!(
            success >= 300
                && sizes.len() == 37
                && joint >= 100
                && aliases >= 30
                && zero >= 10
                && rounded >= 100
        );
        eprintln!("fees exact_out={exact_out} ok={success} joint={joint} aliases={aliases} zero={zero} scaled_gross_differs={rounded}");
    }
}

#[test]
fn random_boundary_scaled_swap_ratios() {
    let mut rng = Random(0xb75f_a01e_22d3_5cca);
    for exact_out in [false, true] {
        let mut states = BTreeSet::new();
        for k in 0..48 {
            let mut r = rng.request(2 + k % 37, exact_out);
            let side = if exact_out { r.j } else { r.i };
            let scale = &r.scales[side] / WAD;
            // Make the scaled 30% endpoint representable in raw tokens.
            // For an unscaled token also exercise the floor of a fractional cap.
            if !scale.is_one() {
                r.cash[side] = &r.cash[side] / 10u8 * 10u8;
            }
            let cap = &r.cash[side] * &scale * 3u8 / 10u8;
            let raw = &cap / &scale;
            let keep = N::from(WAD) - &r.fee;
            // net(g) = floor(g * keep / WAD). Pick the last g of the
            // plateau so g+1 is the first input producing raw+1 net.
            r.amount = if exact_out {
                raw
            } else {
                ceil((raw + 1u8) * WAD, &keep) - 1u8
            };
            let (_, obs) = compare(&r, false).unwrap();
            assert_eq!(if exact_out { obs.out } else { obs.net }, cap);

            r.amount += 1u8;
            let (next, code) = if exact_out {
                (r.amount.clone(), "BALANCER_MANAGED_MAX_OUT_RATIO")
            } else {
                (
                    &r.amount - ceil(&r.amount * &r.fee, &WAD.into()),
                    "BALANCER_MANAGED_MAX_IN_RATIO",
                )
            };
            assert_eq!(next * &scale, &cap + &scale);
            assert_eq!(compare(&r, false).unwrap_err().0, code);
            assert!(states.insert(r.state.total_supply));
        }
        assert_eq!(states.len(), 48);
    }
}

#[test]
fn random_one_fault_rejections() {
    let mut rng = Random(0x3922_de06_135b_d66c);
    let mut seen = BTreeMap::<&str, BTreeSet<N>>::new();
    for k in 0..12 {
        for exact_out in [false, true] {
            let mut r = rng.request(k + 2, exact_out);
            let (i, j) = (r.i, r.j);
            r.amount = &r.cash[if exact_out { j } else { i }] / 100u8;
            let mut reject = |base: &Request, code: &'static str, mutate: &dyn Fn(&mut Request)| {
                let mut broken = base.clone();
                mutate(&mut broken);
                assert_eq!(compare(&broken, false).unwrap_err().0, code, "{broken:?}");
                seen.entry(code)
                    .or_default()
                    .insert(base.state.total_supply.clone());
            };
            compare(&r, false).unwrap();
            reject(&r, "BALANCER_MANAGED_UINT256", &|x| {
                x.amount = N::one() << 256usize
            });
            reject(&r, "BALANCER_MANAGED_UINT256", &|x| {
                x.amount = (N::one() << 256usize) - 1u8
            });
            reject(&r, "BALANCER_MANAGED_FEE_STATE", &|x| {
                x.state.protocol_swap_fee = (WAD / 2 + 1).into()
            });
            reject(&r, "BALANCER_MANAGED_FEE_STATE", &|x| {
                x.state.management_swap_fee = (WAD + 1).into()
            });
            reject(&r, "BALANCER_MANAGED_FEE_STATE", &|x| {
                x.state.owner_balance = if x.state.same_recipient {
                    &x.state.protocol_collector_balance + 1u8
                } else {
                    &x.state.total_supply - &x.state.protocol_collector_balance + 1u8
                }
            });
            reject(&r, "BALANCER_MANAGED_SWAP_FEE", &|x| {
                x.fee = if exact_out { MAX_FEE + 1 } else { MIN_FEE - 1 }.into()
            });
            reject(&r, "BALANCER_MANAGED_LENGTH", &|x| {
                x.scales.pop();
            });
            reject(&r, "BALANCER_MANAGED_INDEX", &|x| {
                x.i = if exact_out { j } else { x.cash.len() }
            });
            reject(&r, "BALANCER_MANAGED_WEIGHT", &|x| x.weights[i] = N::zero());
            reject(&r, "BALANCER_MANAGED_SCALE", &|x| x.scales[j] += 1u8);
            reject(&r, "BALANCER_MANAGED_UINT112", &|x| {
                x.cash[i] = N::one() << 112usize
            });
            reject(&r, "BALANCER_MANAGED_ZERO_BALANCE", &|x| {
                x.cash[j] = N::zero()
            });
            if exact_out {
                reject(&r, "EXACT_OUT_ZERO_OUTPUT", &|x| x.amount = N::zero());
                reject(&r, "BALANCER_MANAGED_MAX_OUT_RATIO", &|x| {
                    x.amount = &x.cash[j] * 3u8 / 10u8 + 1u8
                });
            } else {
                reject(&r, "BALANCER_MANAGED_MAX_IN_RATIO", &|x| {
                    x.amount = ceil(
                        (&x.cash[i] * 3u8 / 10u8 + 1u8) * WAD,
                        &(N::from(WAD) - &x.fee),
                    )
                });
                reject(&r, "BALANCER_MANAGED_UINT112", &|x| {
                    x.cash[i] = (N::one() << 112usize) - 1u8
                });
            }

            // Prepare a successful high-exponent baseline. Changing only the
            // requested output reaches the LogExpMath domain or the following
            // FixedPoint.powUp error-allowance product (ln(power) near 128).
            let mut extreme = rng.request(2, true);
            let (a, b) = (extreme.i, extreme.j);
            extreme.weights[a] = N::from(WAD / 360);
            extreme.weights[b] = N::from(WAD) - &extreme.weights[a];
            extreme.amount = &extreme.cash[b] / 1000u16;
            compare(&extreme, false).unwrap();
            reject(&extreme, "WEIGHTED_INTERMEDIATE_OVERFLOW", &|x| {
                x.amount = &x.cash[b] * 3u8 / 10u8
            });
            extreme.weights[a] = N::from(WAD / 500);
            extreme.weights[b] = N::from(WAD) - &extreme.weights[a];
            compare(&extreme, false).unwrap();
            reject(&extreme, "WEIGHTED_LOGEXP_PRODUCT_BOUND", &|x| {
                x.amount = &x.cash[b] * 3u8 / 10u8
            });

            let mut tiny = rng.request(2, false);
            tiny.state.protocol_swap_fee = (WAD / 2).into();
            tiny.scales[tiny.j] = WAD.into();
            // At weight 98%, ln(1e-18) * w stays above -41 but
            // the power rounds down to zero after its error allowance.
            tiny.weights[tiny.i] = (WAD / 50).into();
            tiny.weights[tiny.j] = (WAD - WAD / 50).into();
            tiny.amount = &tiny.cash[tiny.i] / 10u8;
            compare(&tiny, false).unwrap();
            reject(&tiny, "BALANCER_MANAGED_ZERO_INVARIANT", &|x| {
                x.cash[x.j] = N::one()
            });
            reject(&tiny, "BALANCER_MANAGED_UINT256", &|x| {
                x.state.total_supply = (N::one() << 256usize) - 1u8
            });
        }
    }
    // Validated positive divisors and bounded complements exclude division
    // by zero and subtraction overflow. pow inputs here have at most 172
    // base bits and 120 exponent bits, far inside the signed/X/Y bounds.
    assert_eq!(seen.len(), 15, "{seen:?}");
    for (code, states) in seen {
        assert!(states.len() >= 10, "{code}: {} states", states.len());
    }
}
