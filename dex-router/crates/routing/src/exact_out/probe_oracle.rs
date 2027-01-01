//! Compare the search probe with a whole-bank replay. The reference must
//! never use the scope index or the prepared fund-account checks.
use super::{replay_exact_out, ExactOutPathQuote, ExactOutSnapshot};
use crate::prepared_snapshot_tests::{pool, trident_pool};
use crate::{replay_exact_in, Edge, Funds, ProbeFunds, ProbeScope, ReplayPools, PROBE_CLONES};
use serde_json::Value;
use std::{cell::Cell, collections::BTreeMap};
use xone_domain::{Amount, Pool, Result};

type Bank = BTreeMap<String, Pool>;
const FUNDS: Funds<'static> = Funds {
    sender: "0x000000000000000000000000000000000000dead",
    recipient: "0x000000000000000000000000000000000000beef",
};

struct Oracle<'a> {
    bank: &'a Bank,
    blocked: BTreeMap<String, String>,
    probes: ProbeScope<'a>,
}

impl<'a> Oracle<'a> {
    fn new(bank: &'a Bank) -> Self {
        xone_domain::validate_pool_dependencies(bank.values()).unwrap();
        Self {
            bank,
            blocked: crate::exact_in_unavailable(bank).unwrap(),
            probes: ProbeScope::new(bank),
        }
    }

    fn check_in(
        &self,
        path: &[Edge],
        amount: &Amount,
        funds: Option<Funds<'_>>,
        prepared: &ProbeFunds<'_>,
    ) -> Result<Amount> {
        let (expected_hop, hop) = (Cell::new(0), Cell::new(0));
        let full = replay_exact_in(
            ReplayPools::Owned(self.bank.clone()),
            &self.blocked,
            path,
            amount,
            funds,
            None,
            &expected_hop,
            None,
        );
        let scoped = self
            .probes
            .replay_in(&self.blocked, path, amount, &hop, prepared);
        assert_eq!(hop.get(), expected_hop.get(), "ExactIn {path:?} {amount}");
        self.compare(full, scoped, path, amount)
    }

    fn check_out(
        &self,
        path: &[Edge],
        amount: &Amount,
        funds: Option<Funds<'_>>,
    ) -> Result<ExactOutPathQuote> {
        let chain = self
            .bank
            .values()
            .next()
            .map(|pool| pool.chain_key.as_str());
        let (expected_hop, hop) = (Cell::new(0), Cell::new(0));
        let full = replay_exact_out(
            ReplayPools::Reference(self.bank),
            chain,
            &self.blocked,
            path,
            amount,
            funds,
            &expected_hop,
        );
        let scoped = self
            .probes
            .replay_out(chain, &self.blocked, path, amount, funds, &hop);
        assert_eq!(hop.get(), expected_hop.get(), "ExactOut {path:?} {amount}");
        self.compare(full, scoped, path, amount)
    }

    fn compare<T: PartialEq + std::fmt::Debug>(
        &self,
        full: Result<(T, Bank)>,
        scoped: Result<(T, Bank)>,
        path: &[Edge],
        amount: &Amount,
    ) -> Result<T> {
        assert_eq!(
            full.as_ref().map(|(quote, _)| quote),
            scoped.as_ref().map(|(quote, _)| quote),
            "{path:?} {amount}",
        );
        let (quote, actual) = scoped?;
        let (_, expected) = full.unwrap();
        // Check the write set as well. An omitted sibling can silently miss
        // a propagated update even when the last hop's amount is unchanged.
        for (id, state) in expected {
            assert!(
                actual.get(&id).unwrap_or(&self.bank[&id]) == &state,
                "post-state mismatch for {id}, {path:?} {amount}",
            );
        }
        Ok(quote)
    }
}

fn address(id: usize) -> String {
    format!("0x{id:040x}")
}

fn v2(id: usize, a: usize, b: usize, x: usize, y: usize) -> Pool {
    use xone_domain::v2_swap;
    let mut p = pool(&address(id), &address(a), &address(b));
    p.protocol = v2_swap::PROFILE.into();
    p.adapter_version = v2_swap::ADAPTER.into();
    p.reserve0 = Amount(x.into());
    p.reserve1 = Amount(y.into());
    p.v2 = Some(xone_domain::protocols::V2State {
        factory: address(99),
        code_sha256: v2_swap::PAIR_CODE_SHA256.into(),
        swap: Some(v2_swap::V2SwapState {
            raw_balance0: p.reserve0.clone(),
            raw_balance1: p.reserve1.clone(),
            block_timestamp_last: 10,
            price0_cumulative_last: Amount::zero(),
            price1_cumulative_last: Amount::zero(),
            unlocked: true,
            factory_code_sha256: v2_swap::FACTORY_CODE_SHA256.into(),
            bank_block_number: 42,
            bank_block_hash: format!("0x{:064x}", 42),
            bank_unix_timestamp: 11,
        }),
    });
    p
}

fn edge(p: &Pool, forward: bool) -> Edge {
    let (from, to) = if forward {
        (&p.token0, &p.token1)
    } else {
        (&p.token1, &p.token0)
    };
    Edge {
        orca_two_hop: false,
        from_token: p.multi_asset.as_ref().map(|_| from.clone()),
        protocol: p.protocol.clone(),
        pool_id: p.pool_id.clone(),
        zero_for_one: forward,
        to: to.clone(),
    }
}

fn bank(pools: impl IntoIterator<Item = Pool>) -> Bank {
    pools.into_iter().map(|p| (p.pool_id.clone(), p)).collect()
}

#[test]
fn exact_in_clone_count_is_independent_of_bank_size() {
    for size in [1, 2048, 3000] {
        let pools = bank((0..size).map(|i| v2(100 + i, 1, 2, 10_000, 20_000)));
        let path = [edge(&pools[&address(100)], true)];
        let oracle = Oracle::new(&pools);
        let checks = ProbeFunds::new(&pools, None);
        for amount in [100u32, 200] {
            PROBE_CLONES.set(0);
            oracle
                .probes
                .replay_in(
                    &oracle.blocked,
                    &path,
                    &Amount(amount.into()),
                    &Cell::default(),
                    &checks,
                )
                .unwrap();
            assert_eq!(PROBE_CLONES.get(), 1, "bank size {size}");
        }
    }
}

#[test]
fn exact_out_clone_count_is_independent_of_bank_size() {
    for size in [1, 2048, 3000] {
        let pools = bank((0..size).map(|i| v2(100 + i, 1, 2, 10_000, 20_000)));
        let path = [edge(&pools[&address(100)], true)];
        let snapshot = ExactOutSnapshot::new(&pools, None).unwrap();
        let probes = ProbeScope::new(&pools);
        for amount in [100u32, 200] {
            let amount = Amount(amount.into());
            PROBE_CLONES.set(0);
            let quote = probes
                .replay_out(
                    snapshot.chain,
                    &snapshot.excluded,
                    &path,
                    &amount,
                    None,
                    &Cell::default(),
                )
                .unwrap()
                .0;
            assert_eq!(PROBE_CLONES.get(), 1, "bank size {size}");
            PROBE_CLONES.set(0);
            assert_eq!(snapshot.quote(&path, &amount).unwrap(), quote);
            assert_eq!(PROBE_CLONES.get(), 1, "snapshot quote, bank size {size}");
        }
    }
}

#[test]
fn randomized_probes_match_whole_bank_replay() {
    let mut seed = 0x5ce1_2ba7_b6da_713du64;
    let mut draw = |limit: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed as usize) % limit
    };
    let mut comparisons = 0;
    let mut successes = [0, 0];
    let mut blocked = [0, 0];
    let mut capacity = false;
    for _ in 0..32 {
        // Four parallel pairs, random shortcuts, and one unavailable edge.
        let mut pools = Vec::new();
        for a in 1..=4 {
            for _ in 0..2 {
                pools.push(v2(
                    100 + pools.len(),
                    a,
                    a + 1,
                    500 + draw(5000),
                    500 + draw(5000),
                ));
            }
        }
        for a in 1..=3 {
            pools.push(v2(100 + pools.len(), a, a + 2 + draw(4 - a), 1000, 3000));
        }
        let mut unavailable = pool(&address(200), &address(1), &address(2));
        unavailable.token_behavior = "fee-on-transfer".into();
        pools.push(unavailable);
        let bank = bank(pools.iter().cloned());
        let oracle = Oracle::new(&bank);
        for funds in [None, Some(FUNDS)] {
            if let Some(funds) = funds {
                super::validate_funds(&bank, funds).unwrap();
            }
            let checks = ProbeFunds::new(&bank, funds);
            let prefix = checks.prefix();
            for trial in 0..40 {
                let reverse = draw(2) == 1;
                let mut route = match trial % 10 {
                    0 => vec![pools.last().unwrap(), &pools[2]],
                    1 => vec![&pools[8 + draw(3)]],
                    _ => {
                        let start = draw(4);
                        (start..=start + draw(4 - start))
                            .map(|i| &pools[2 * i + draw(2)])
                            .collect()
                    }
                };
                if reverse {
                    route.reverse();
                }
                let path: Vec<_> = route.into_iter().map(|p| edge(p, !reverse)).collect();
                for input in [
                    50 + draw(100),
                    1 + draw(10),
                    2000 + draw(5000),
                    200 + draw(500),
                ] {
                    let amount = Amount(input.into());
                    let (source, prepared) = if trial % 3 == 0 {
                        (
                            funds.map(|f| Funds {
                                sender: f.sender,
                                recipient: f.sender,
                            }),
                            &prefix,
                        )
                    } else {
                        (funds, &checks)
                    };
                    let exact_in = oracle.check_in(&path, &amount, source, prepared);
                    let exact_out = oracle.check_out(&path, &amount, funds);
                    for (i, result) in [exact_in.map(|_| ()), exact_out.map(|_| ())]
                        .iter()
                        .enumerate()
                    {
                        match result {
                            Ok(()) => successes[i] += 1,
                            Err(e) if e.0 == "TOKEN_BEHAVIOR_UNSUPPORTED" => blocked[i] += 1,
                            Err(e) if e.0 == "EXACT_OUT_LIQUIDITY_BOUND" => capacity = true,
                            Err(_) => {}
                        }
                        comparisons += 1;
                    }
                }
            }
        }
    }
    assert_eq!(comparisons, 20_480);
    assert!(successes.iter().all(|n| *n > 3000), "{successes:?}");
    assert!(blocked.iter().all(|n| *n > 0) && capacity);
}

fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/contracts");
    serde_json::from_slice(&std::fs::read(path.join(name)).unwrap()).unwrap()
}

fn shared(bank: &Bank, path: &[Edge], input: &str, target: &str, funds: Option<Funds<'_>>) {
    let oracle = Oracle::new(bank);
    let checks = ProbeFunds::new(bank, funds);
    let snapshot = ExactOutSnapshot::new(bank, funds).unwrap();
    for n in [1u32, 2] {
        let input = Amount(input.parse::<Amount>().unwrap().0 * n);
        let target = Amount(target.parse::<Amount>().unwrap().0 * n);
        oracle.check_in(path, &input, funds, &checks).unwrap();
        let quote = oracle.check_out(path, &target, funds).unwrap();
        assert_eq!(snapshot.quote(path, &target).unwrap(), quote);
    }
}

#[test]
fn shared_neighbors_include_managed_vault_and_bin_currency() {
    let managed = fixture("managed-v2-shared-vault.json");
    let bin = fixture("infinity-bin-pools.json");
    for (rows, amount) in [
        (&managed["banks"]["H38"]["pools"], "100000000000000000000"),
        (&bin["banks"][0]["items"], "100000"),
    ] {
        let pools = bank(
            rows.as_array()
                .unwrap()
                .iter()
                .map(|row| serde_json::from_value(row["pool"].clone()).unwrap()),
        );
        let route = edge(pools.values().next().unwrap(), true);
        shared(&pools, &[route], amount, amount, None);
    }
}

#[test]
fn shared_neighbors_cover_trident_share_transfers_and_bpt_issuers() {
    let first = trident_pool(10, &address(1), &address(2));
    let second = trident_pool(11, &address(2), &address(3));
    let sibling = trident_pool(12, &address(2), &address(4));
    let path = [edge(&first, true), edge(&second, true)];
    let pools = bank([first, second, sibling]);
    // The third pool shares the transferred BentoBox token but is not on
    // the route. Share settlement need not change that sibling's balances.
    assert_eq!(ProbeScope::new(&pools).candidate(&path).len(), 3);
    shared(&pools, &path, "1000", "100", Some(FUNDS));

    let data = fixture("managed-v2-bpt-pools.json");
    let issuer: Pool =
        serde_json::from_value(data["banks"][0]["pools"][0]["pool"].clone()).unwrap();
    let mut external = v2(15, 1, 2, 50_000, 80_000);
    external.token1 = issuer.pool_id.clone();
    let path = [edge(&external, true)];
    let pools = bank([external, issuer]);
    shared(&pools, &path, "1000", "100", Some(FUNDS));
    let oracle = Oracle::new(&pools);
    let amount = Amount(100u32.into());
    let checks = ProbeFunds::new(&pools, None);
    let err = "MANAGED_V2_BPT_FUNDS_REQUIRED";
    assert_eq!(
        oracle
            .check_in(&path, &amount, None, &checks)
            .unwrap_err()
            .0,
        err
    );
    assert_eq!(oracle.check_out(&path, &amount, None).unwrap_err().0, err);
}

#[test]
fn shared_neighbors_follow_curve_meta_base_repricing() {
    use xone_domain::curve_meta_state::{BASE_COINS, BASE_LP_RUNTIME_SHA256, BASE_RUNTIME_SHA256};
    // Add the executable base snapshot from tests/curve_meta_underlying.rs
    // to a service fixture that otherwise only has a fixed virtual price.
    let mut raw = fixture("curve-meta-service.json")["cases"][24]["pool"].take();
    raw["chain_key"] = "evm:1".into();
    raw["multi_asset"]["assets"][1]["code_sha256"] = BASE_LP_RUNTIME_SHA256.into();
    let meta = &mut raw["multi_asset"]["curve_meta"];
    meta["base_pool_code_sha256"] = BASE_RUNTIME_SHA256.into();
    meta["base_virtual_price"] = "1035816864512184633".into();
    meta["base_pool_state"] = serde_json::json!({
        "balances": ["28086765629238325382913520", "28487956359872", "103331634741618"],
        "admin_balances": ["5702159388109678049974", "7183458578", "6778098172"],
        "rates": ["1000000000000000000", "1000000000000000000000000000000", "1000000000000000000000000000000"],
        "amplification": "200000", "fee": 1000000u64, "admin_fee": 5000000000u64,
        "total_supply": "154355679851216307800770291"
    });
    let make = |id| {
        let mut p: Pool = serde_json::from_value(raw.clone()).unwrap();
        p.pool_id = address(id);
        p.token0 = address(id + 10);
        p.multi_asset.as_mut().unwrap().assets[0].token = p.token0.clone();
        p
    };
    let (first, second, sibling) = (make(1), make(2), make(3));
    let mut exit = edge(&first, true);
    exit.zero_for_one = false;
    exit.to = BASE_COINS[1].into();
    let mut join = edge(&second, false);
    join.from_token = Some(exit.to.clone());
    let mut unrelated = v2(100, 30, 31, 1000, 2000);
    unrelated.chain_key = first.chain_key.clone();
    let pools = bank([first, second, sibling, unrelated]);
    let path = [exit, join];
    assert!(super::reprices_shared_curve_base(&path));
    shared(
        &pools,
        &path,
        "1000000000000000000",
        "1000000000000000000",
        None,
    );

    // Both state-returning APIs must overlay the winning attempt and
    // preserve the unrelated V2 pool that was absent from every probe.
    let target = "1000000000000000000".parse().unwrap();
    let snapshot = ExactOutSnapshot::new(&pools, None).unwrap();
    let expected = replay_exact_out(
        ReplayPools::Reference(&pools),
        snapshot.chain,
        &snapshot.excluded,
        &path,
        &target,
        None,
        &Cell::default(),
    )
    .unwrap();
    let mut state = pools.clone();
    let quote = super::evaluate_path_context(&mut state, &path, &target, None).unwrap();
    assert_eq!((quote, state), expected);
    assert_eq!(
        super::evaluate_path_owned(pools, &path, &target, None).unwrap(),
        expected
    );
}

#[test]
fn fund_aliases_outside_the_route_differ_from_prefix_funds() {
    let lfj: Pool =
        serde_json::from_value(fixture("lfj-v21-state.json")["cases"][0]["pool"].take()).unwrap();
    let unrelated = v2(100, 1, 2, 1000, 2000);
    let meteora: Pool =
        serde_json::from_value(fixture("meteora-execution-bank.json")["pool"].take()).unwrap();
    let bitmap: Pool = serde_json::from_value(
        fixture("meteora-bitmap.json")["cases"][0]["steps"][0]["pool"].take(),
    )
    .unwrap();
    for (route, other, sender, error) in [
        (lfj, unrelated, FUNDS.sender, "LFJ_UNMODELED_SELF_FUNDING"),
        (
            meteora,
            bitmap,
            "9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso",
            "METEORA_UNMODELED_SELF_FUNDING",
        ),
    ] {
        let recipient = other.pool_id.clone();
        let path = [edge(&route, true)];
        let pools = bank([route, other]);
        let oracle = Oracle::new(&pools);
        let funds = Some(Funds {
            sender,
            recipient: &recipient,
        });
        let prefix = Some(Funds {
            sender,
            recipient: sender,
        });
        let checks = ProbeFunds::new(&pools, funds);
        let input = Amount(1000u32.into());
        assert_eq!(
            oracle
                .check_in(&path, &input, funds, &checks)
                .unwrap_err()
                .0,
            error
        );
        let result = oracle.check_in(&path, &input, prefix, &checks.prefix());
        assert!(!result.is_err_and(|err| err.0 == error));
        // Invalid amount precedes the account scan, including cached aliases.
        let err = oracle
            .check_in(&path, &Amount::zero(), funds, &checks)
            .unwrap_err();
        assert_eq!(err.0, "INVALID_PATH");
        let err = ExactOutSnapshot::new(&pools, funds).err().unwrap();
        assert_eq!(err.0, "EXACT_OUT_UNMODELED_SELF_FUNDING");
        assert!(ExactOutSnapshot::new(&pools, prefix).is_ok());
    }
}
