use serde_json::Value;
use std::collections::BTreeMap;
use xone_domain::{Amount, Pool};
use xone_routing::{Edge, Funds};
type Bank = BTreeMap<String, Pool>;

struct DeterministicRandom(u64);

impl DeterministicRandom {
    fn next_index(&mut self, modulus: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % modulus.max(1)
    }
}

fn walk(v: &Value, out: &mut Vec<Bank>) {
    match v {
        Value::Array(a) => {
            let ps: Vec<Pool> = a
                .iter()
                .filter(|x| x.get("pool_id").is_some() && x.get("protocol").is_some())
                .filter_map(|x| serde_json::from_value(x.clone()).ok())
                .collect();
            if !ps.is_empty() {
                out.push(ps.into_iter().map(|p| (p.pool_id.clone(), p)).collect());
            } else {
                a.iter().for_each(|x| walk(x, out));
            }
        }
        Value::Object(o) => {
            if o.contains_key("pool_id") && o.contains_key("protocol") {
                if let Ok(p) = serde_json::from_value::<Pool>(v.clone()) {
                    out.push([(p.pool_id.clone(), p)].into());
                    return;
                }
            }
            o.values().for_each(|x| walk(x, out));
        }
        _ => {}
    }
}
fn files(d: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let Ok(rd) = std::fs::read_dir(d) else { return };
    let mut entries: Vec<_> = rd.filter_map(|x| x.ok()).collect();
    entries.sort_by_key(|x| x.path());
    for entry in entries {
        let file_type = entry.file_type().unwrap();
        if file_type.is_symlink() {
            continue;
        }
        if file_type.is_dir() {
            files(&entry.path(), out);
        } else if entry.path().extension().is_some_and(|s| s == "json")
            && entry.metadata().unwrap().len() < 4_000_000
        {
            out.push(entry.path());
        }
    }
}
fn edges(p: &Pool) -> Vec<(String, Edge)> {
    let mk = |zero_for_one, from_token, to: &str| Edge {
        orca_two_hop: false,
        from_token,
        protocol: p.protocol.clone(),
        pool_id: p.pool_id.clone(),
        zero_for_one,
        to: to.into(),
    };
    if let Some(m) = &p.multi_asset {
        let mut result = vec![];
        for (i, asset) in m.assets.iter().enumerate() {
            for (j, other) in m.assets.iter().enumerate() {
                if i != j {
                    result.push((
                        asset.token.clone(),
                        mk(
                            i == 0 && j == 1,
                            Some(asset.token.clone()),
                            &other.token,
                        ),
                    ));
                }
            }
        }
        if m.managed_v2.is_some() {
            for asset in &m.assets {
                if asset.token != p.pool_id {
                    result.push((
                        asset.token.clone(),
                        mk(false, Some(asset.token.clone()), &p.pool_id),
                    ));
                    result.push((
                        p.pool_id.clone(),
                        mk(false, Some(p.pool_id.clone()), &asset.token),
                    ));
                }
            }
        }
        result
    } else {
        vec![
            (p.token0.clone(), mk(true, None, &p.token1)),
            (p.token1.clone(), mk(false, None, &p.token0)),
        ]
    }
}
fn addrs(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(s)
            if (s.len() == 42 && s.starts_with("0x")) || (43..=44).contains(&s.len()) =>
        {
            out.push(s.clone());
        }
        Value::Array(values) => values.iter().for_each(|value| addrs(value, out)),
        Value::Object(values) => values.values().for_each(|value| addrs(value, out)),
        _ => {}
    }
}

fn trident_pool(id: u32, token0: &str, token1: &str) -> Pool {
    let address = |value: u32| format!("0x{value:040x}");
    let token_state = |token: &str| {
        let code = token.trim_start_matches("0x");
        serde_json::json!({
            "token_code_sha256": format!("{code:0>64}"),
            "reserve_shares": "1000000",
            "balance_shares": "1000000",
            "elastic": "6000000",
            "base": "3000000",
            "liquid_balance": "3000000",
            "price_cumulative_last": "0"
        })
    };
    serde_json::from_value(serde_json::json!({
        "chain_key": "evm:31337",
        "pool_id": address(id),
        "protocol": xone_domain::trident::PROFILE,
        "adapter_version": xone_domain::trident::ADAPTER,
        "token0": token0,
        "token1": token1,
        "reserve0": "0",
        "reserve1": "0",
        "fee_numerator": 30,
        "fee_denominator": 10000,
        "token_behavior": "standard",
        "trident_constant_product": {
            "pool_code_sha256": format!("{id:064x}"),
            "factory": { "address": address(100), "code_sha256": format!("{:064x}", 100) },
            "master_deployer": { "address": address(101), "code_sha256": format!("{:064x}", 101) },
            "bento_box": { "address": address(102), "code_sha256": format!("{:064x}", 102) },
            "tokens": [token_state(token0), token_state(token1)],
            "fee": 30,
            "twap": false,
            "block_timestamp_last": 0,
            "block_hash": format!("0x{:064x}", 103),
            "timestamp_ms": 1000
        }
    }))
    .unwrap()
}

fn fixture_banks() -> Vec<Bank> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test");
    let mut fixture_files = vec![];
    files(&root, &mut fixture_files);
    let mut raw = vec![];
    for file in fixture_files {
        if let Ok(value) = serde_json::from_slice(&std::fs::read(file).unwrap()) {
            walk(&value, &mut raw);
        }
    }
    let valid_bank = |bank: &Bank| {
        xone_domain::validate_pool_dependencies(bank.values()).is_ok()
            && bank
                .values()
                .all(|pool| pool.chain_key == bank.values().next().unwrap().chain_key)
    };
    let mut good: Vec<Bank> = vec![];
    let mut protocols = std::collections::BTreeSet::new();
    for b in &raw {
        if valid_bank(b) {
            let new_protocol = b.values().any(|pool| protocols.insert(pool.protocol.clone()));
            if new_protocol {
                good.push(b.clone());
            }
        }
    }
    // merged cross-protocol banks per chain
    for pass in 0..2 {
        let mut per: BTreeMap<String, Bank> = BTreeMap::new();
        let mut order: Vec<_> = (0..raw.len()).collect();
        let mut random = DeterministicRandom(77 + pass);
        for index in (1..order.len()).rev() {
            order.swap(index, random.next_index(index + 1));
        }
        for index in order {
            let chain = raw[index].values().next().unwrap().chain_key.clone();
            let bank = per.entry(chain).or_default();
            if bank.len() > 45 {
                continue;
            }
            for (pool_id, pool) in raw[index].iter().take(6) {
                if bank.contains_key(pool_id) {
                    continue;
                }
                let mut candidate = bank.clone();
                candidate.insert(pool_id.clone(), pool.clone());
                if valid_bank(&candidate) {
                    *bank = candidate;
                }
            }
        }
        good.extend(per.into_values().filter(|bank| bank.len() > 1));
    }
    good
}

fn shared_fixture_case(protocol_fragment: &str) -> (Bank, Edge, BTreeMap<String, Pool>) {
    let known = match protocol_fragment {
        "balancer-v2-managed" => {
            let fixture: Value = serde_json::from_str(include_str!(
                "../../../test/contracts/managed-v2-shared-vault.json"
            ))
            .unwrap();
            fixture["banks"]["H38"]["pools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| serde_json::from_value::<Pool>(item["pool"].clone()).unwrap())
                .collect::<Vec<_>>()
        }
        "pancake-infinity-bin" => {
            let fixture: Value = serde_json::from_str(include_str!(
                "../../../test/contracts/infinity-bin-pools.json"
            ))
            .unwrap();
            fixture["banks"][0]["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| serde_json::from_value::<Pool>(item["pool"].clone()).unwrap())
                .collect::<Vec<_>>()
        }
        "curve-meta" => {
            let fixture: Value = serde_json::from_str(include_str!(
                "../../../test/contracts/curve-meta-service.json"
            ))
            .unwrap();
            [0usize, 8, 16, 24]
                .into_iter()
                .map(|index| serde_json::from_value::<Pool>(fixture["cases"][index]["pool"].clone()).unwrap())
                .collect::<Vec<_>>()
        }
        _ => vec![],
    };
    if !known.is_empty() {
        let bank = known
            .iter()
            .map(|pool| (pool.pool_id.clone(), pool.clone()))
            .collect::<Bank>();
        for pool in bank.values() {
            for (_, edge) in edges(pool) {
                let prepared = xone_routing::PreparedExactInSnapshot::new(&bank, None).unwrap();
                let scope = prepared.scope_for_paths([std::slice::from_ref(&edge)]);
                if scope.len() > 1 {
                    return (bank, edge, scope);
                }
            }
        }
    }
    for bank in fixture_banks() {
        for pool in bank.values() {
            if !pool.protocol.contains(protocol_fragment) {
                continue;
            }
            for (_, edge) in edges(pool) {
                let prepared = xone_routing::PreparedExactInSnapshot::new(&bank, None).unwrap();
                let scope = prepared.scope_for_paths([std::slice::from_ref(&edge)]);
                if scope.len() > 1 {
                    return (bank, edge, scope);
                }
            }
        }
    }
    panic!("no shared fixture for {protocol_fragment}");
}

#[test]
fn prepared_replay_shared_fixture_neighbors_match_full_replay() {
    for protocol in ["balancer-v2-managed", "pancake-infinity-bin", "curve-meta"] {
        let (bank, edge, scope) = shared_fixture_case(protocol);
        if protocol == "curve-meta" {
            // curve-meta-service has base_pool identity and virtual-price snapshots,
            // but no executable base_pool_state swap payload. Use the same
            // dependency edit as the routing fixture test to exercise the conflict.
            let mut changed_scope = scope.clone();
            let neighbour_id = changed_scope
                .keys()
                .find(|pool_id| *pool_id != &edge.pool_id)
                .unwrap()
                .clone();
            changed_scope
                .get_mut(&neighbour_id)
                .unwrap()
                .multi_asset
                .as_mut()
                .unwrap()
                .curve_meta
                .as_mut()
                .unwrap()
                .base_virtual_price
                .0 += 1u8;
            let amount: Amount = "1".parse().unwrap();
            let public = xone_routing::evaluate_path_owned(
                changed_scope.clone(),
                std::slice::from_ref(&edge),
                &amount,
                None,
            );
            let prepared = xone_routing::PreparedExactInSnapshot::new(&bank, None).unwrap();
            let prepared_result = prepared.replay_owned(
                changed_scope,
                std::slice::from_ref(&edge),
                &amount,
                None,
                None,
            );
            assert_eq!(
                public.as_ref().map_err(|error| error.0.clone()),
                prepared_result.as_ref().map_err(|error| error.0.clone()),
            );
            assert!(public.is_err());
            continue;
        }
        let mut verified = false;
        for amount in [
            "1".parse().unwrap(),
            "1000".parse().unwrap(),
            "1000000".parse().unwrap(),
            "1000000000000".parse().unwrap(),
            "100000000000000000000".parse().unwrap(),
        ] {
            let Ok((_, full_state)) = xone_routing::evaluate_path_owned(
                bank.clone(),
                std::slice::from_ref(&edge),
                &amount,
                None,
            ) else {
                continue;
            };
            let prepared = xone_routing::PreparedExactInSnapshot::new(&bank, None).unwrap();
            let Ok((_, prepared_state)) = prepared.replay_owned(
                scope.clone(),
                std::slice::from_ref(&edge),
                &amount,
                None,
                None,
            ) else {
                continue;
            };
            let changed_neighbour = scope.iter().any(|(pool_id, before)| {
                pool_id != &edge.pool_id
                    && full_state.get(pool_id).is_some_and(|after| after != before)
            });
            if !changed_neighbour {
                continue;
            }
            for pool_id in scope.keys() {
                assert_eq!(prepared_state.get(pool_id), full_state.get(pool_id));
            }
            verified = true;
            break;
        }
        assert!(verified, "{protocol} fixture did not change a neighbour");
    }
}

#[test]
fn prepared_replay_trident_scope_oracle() {
    let a = "0x0000000000000000000000000000000000000001";
    let b = "0x0000000000000000000000000000000000000002";
    let c = "0x0000000000000000000000000000000000000003";
    let d = "0x0000000000000000000000000000000000000004";
    let pools = [
        trident_pool(10, a, b),
        trident_pool(11, b, c),
        trident_pool(12, b, d),
        trident_pool(13, a, d),
    ];
    let bank: Bank = pools
        .iter()
        .map(|pool| (pool.pool_id.clone(), pool.clone()))
        .collect();
    let edge = Edge {
        orca_two_hop: false,
        from_token: None,
        protocol: pools[0].protocol.clone(),
        pool_id: pools[0].pool_id.clone(),
        zero_for_one: true,
        to: b.into(),
    };
    let prepared = xone_routing::PreparedExactInSnapshot::new(&bank, None).unwrap();
    let scope = prepared.scope_for_paths([std::slice::from_ref(&edge)]);
    assert_eq!(scope.len(), pools.len());
    let amount: Amount = "1000".parse().unwrap();
    let (public_trace, public_state) =
        xone_routing::evaluate_path_owned_with_trace(
            bank.clone(),
            std::slice::from_ref(&edge),
            &amount,
            None,
        )
            .unwrap();
    let mut prepared_trace =
        xone_routing::exact_in_amount_trace(&scope, std::slice::from_ref(&edge), &amount);
    let (prepared_amount, prepared_state) = prepared
        .replay_owned(scope, &[edge], &amount, None, Some(&mut prepared_trace))
        .unwrap();
    assert_eq!(prepared_trace, public_trace);
    assert_eq!(prepared_amount, public_trace.amounts.last().unwrap().clone());
    for pool in pools.iter().skip(1) {
        assert_eq!(prepared_state.get(&pool.pool_id), public_state.get(&pool.pool_id));
    }
}
#[test]
fn prepared_replay_pump_shared_account_two_leg_oracle() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/pump-amm-execution-bank.json"
    ))
    .unwrap();
    let pools: Vec<Pool> = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|case| case.get("pool"))
        .map(|pool| serde_json::from_value(pool.clone()).unwrap())
        .collect();
    assert!(pools.len() >= 2);
    let first = pools[0].clone();
    let second = pools[1].clone();
    let mut aligned_second = second.clone();
    for account in &first.pump.as_ref().unwrap().accounts {
        if let Some(other) = aligned_second
            .pump
            .as_mut()
            .unwrap()
            .accounts
            .iter_mut()
            .find(|other| other.address == account.address)
        {
            *other = account.clone();
        }
    }
    let bank: Bank = [first.clone(), aligned_second.clone()]
        .iter()
        .map(|pool| (pool.pool_id.clone(), pool.clone()))
        .collect();
    let routes = [
        Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: first.protocol.clone(),
            pool_id: first.pool_id.clone(),
            zero_for_one: true,
            to: first.token1.clone(),
        },
        Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: second.protocol.clone(),
            pool_id: second.pool_id.clone(),
            zero_for_one: true,
            to: second.token1.clone(),
        },
    ];
    let amount: Amount = "1".parse().unwrap();
    let mut public_state = bank.clone();
    let mut public_results = Vec::new();
    let mut public_error = None;
    for route in &routes {
        match xone_routing::evaluate_path_owned(public_state, std::slice::from_ref(route), &amount, None) {
            Ok((quote, state)) => {
                public_results.push(format!("{quote:?}"));
                public_state = state;
            }
            Err(error) => {
                public_error = Some(error.0);
                break;
            }
        }
    }
    let prepared = xone_routing::PreparedExactInSnapshot::new(&bank, None);
    let prepared = prepared.unwrap();
    let scope = prepared.scope_for_paths(routes.iter().map(std::slice::from_ref));
    let mut prepared_state = scope;
    let mut prepared_results = Vec::new();
    let mut prepared_error = None;
    for route in &routes {
        match prepared.replay_owned(
            prepared_state,
            std::slice::from_ref(route),
            &amount,
            None,
            None,
        ) {
            Ok((quote, state)) => {
                prepared_results.push(format!("{quote:?}"));
                prepared_state = state;
            }
            Err(error) => {
                prepared_error = Some(error.0);
                break;
            }
        }
    }
    assert_eq!(public_results, prepared_results);
    assert_eq!(public_error, prepared_error);
}

#[test]
fn prepared_replay_fixture_oracle() {
    let banks = fixture_banks();
    let (mut cases, mut successful_cases, mut multi_route_cases) = (0usize, 0usize, 0usize);
    let mut protocols = std::collections::BTreeSet::new();

    let required_protocols = [
        "aerodrome-slipstream-context", "aerodrome-v2-stable", "aerodrome-v2-volatile",
        "balancer-v2-composable-regular", "balancer-v2-managed-aum", "balancer-v2-managed-bpt",
        "balancer-v2-managed-breaker", "balancer-v2-managed-fees", "balancer-v2-managed-scheduled",
        "balancer-v2-managed-snapshot", "balancer-v2-stable2", "balancer-v2-weighted-multi",
        "balancer-v2-weighted2-equal", "balancer-v2-weighted2-static", "curve-crypto2-full",
        "curve-crypto2-ramp", "curve-metausd-direct", "curve-plain2-basic", "curve-plain3-basic",
        "curve-plain4-basic", "curve-stableswap-ng", "lfj-lb-v21", "meteora-dlmm-mm",
        "meteora-dlmm-orders", "orca-whirlpools-adaptive", "orca-whirlpools-adaptive-dynamic",
        "orca-whirlpools-adaptive-rewards", "orca-whirlpools-adaptive-token2022",
        "orca-whirlpools-rewards", "orca-whirlpools-static", "pancake-infinity-bin",
        "pancake-infinity-cl", "pancake-infinity-cl-advanced", "pancake-v1", "pancake-v2",
        "pancake-v3", "pancake-v3-bsc-lm-v4", "pancake-v3-lm-context", "pump-amm-classic-wsol",
        "pump-amm-classic-wsol-boost", "pump-bonding-sol-classic", "raydium-clmm-rewards",
        "raydium-clmm-static", "raydium-cpmm-creator", "sushiswap-v2", "uniswap-v2",
        "uniswap-v2-complete", "uniswap-v3", "uniswap-v4", "uniswap-v4-advanced",
        "velodrome-v2-stable", "velodrome-v2-volatile",
    ];
    let trial_amounts = [
        "1", "1000", "1000000", "1000000000", "1000000000000", "1000000000000000",
        "1000000000000000000", "1000000000000000000000",
    ];
    for protocol in required_protocols {
        let mut succeeded = false;
        for bank in &banks {
            for pool in bank.values().filter(|pool| pool.protocol == protocol) {
                let neutral_funds = protocol.contains("managed") || protocol.contains("composable");
                let funds = neutral_funds.then_some(Funds {
                    sender: "0x1111111111111111111111111111111111111112",
                    recipient: "0x2222222222222222222222222222222222222223",
                });
                for (_, edge) in edges(pool) {
                    for amount_text in trial_amounts {
                        let amount: Amount = amount_text.parse().unwrap();
                        let public = xone_routing::evaluate_path_owned_with_trace(
                            bank.clone(),
                            std::slice::from_ref(&edge),
                            &amount,
                            funds,
                        );
                        let Ok((public_trace, public_state)) = public else {
                            continue;
                        };
                        let prepared = xone_routing::PreparedExactInSnapshot::new(bank, funds)
                            .unwrap();
                        let scope = prepared.scope_for_paths([std::slice::from_ref(&edge)]);
                        let mut prepared_trace = xone_routing::exact_in_amount_trace(
                            &scope,
                            std::slice::from_ref(&edge),
                            &amount,
                        );
                        let (prepared_amount, _prepared_state) = prepared
                            .replay_owned(
                                scope,
                                std::slice::from_ref(&edge),
                                &amount,
                                funds,
                                Some(&mut prepared_trace),
                            )
                            .unwrap();
                        assert_eq!(prepared_trace, public_trace);
                        assert_eq!(prepared_amount, public_trace.amounts.last().unwrap().clone());
                        let route = vec![(vec![edge.clone()], amount.clone())];
                        if let Some(reason) = scoped(
                            bank,
                            &route,
                            funds,
                            false,
                            &public_state,
                            &[format!("{public_trace:?}")],
                            &None,
                        ) {
                            panic!("protocol {protocol} oracle mismatch: {reason}");
                        }
                        protocols.insert(protocol.to_string());
                        succeeded = true;
                        break;
                    }
                    if succeeded { break; }
                }
                if succeeded { break; }
            }
            if succeeded { break; }
        }
        assert!(succeeded, "no successful prepared replay for {protocol}");
    }

    for (bank_index, bank) in banks.iter().enumerate() {
        let mut random = DeterministicRandom(1 + bank_index as u64 * 7919);
        let ids: Vec<_> = bank.keys().cloned().collect();
        let mut addresses = vec![];
        addrs(&serde_json::to_value(bank).unwrap(), &mut addresses);
        addresses.sort();
        addresses.dedup();
        let solana = bank
            .values()
            .next()
            .unwrap()
            .chain_key
            .starts_with("solana");
        let neutral = if solana {
            [
                "4Nd1mBQtrMJVYVfKf2PJy9NZUZdTAsp7D4xWLs4gDB4T",
                "9xQeWvG816bUx9EPjHmaT23yvVM2ZWbrrpZb9PusVFin",
            ]
        } else {
            [
                "0x1111111111111111111111111111111111111112",
                "0x2222222222222222222222222222222222222223",
            ]
        };
        for trial in 0..(if bank.len() > 8 { 40 } else { 3 }) {
            let mode = random.next_index(4);
            let sender;
            let recipient;
            let funds = match mode {
                0 | 1 => None,
                2 => Some(Funds {
                    sender: neutral[0],
                    recipient: neutral[1],
                }),
                _ => {
                    sender = if random.next_index(2) == 0 || addresses.is_empty() {
                        neutral[0].to_string()
                    } else {
                        addresses[random.next_index(addresses.len())].clone()
                    };
                    recipient = if addresses.is_empty() {
                        neutral[1].to_string()
                    } else {
                        addresses[random.next_index(addresses.len())].clone()
                    };
                    Some(Funds {
                        sender: &sender,
                        recipient: &recipient,
                    })
                }
            };
            let mut paths = vec![];
            let hub = if random.next_index(2) == 0 {
                let pool = &bank[&ids[random.next_index(ids.len())]];
                Some(pool.token0.clone())
            } else {
                None
            };
            for _ in 0..1 + random.next_index(3) {
                let candidates: Vec<_> = ids
                    .iter()
                    .filter(|id| {
                        hub.as_ref().is_none_or(|hub| {
                            edges(&bank[*id])
                                .iter()
                                .any(|(from, edge)| from == hub || &edge.to == hub)
                        })
                    })
                    .collect();
                if candidates.is_empty() {
                    continue;
                }
                let pool = &bank[candidates[random.next_index(candidates.len())]];
                let pool_edges = edges(pool);
                if pool_edges.is_empty() {
                    continue;
                }
                let (_, edge) = pool_edges[random.next_index(pool_edges.len())].clone();
                let mut path = vec![edge];
                while random.next_index(3) == 0 && path.len() < 3 {
                    let token = path.last().unwrap().to.clone();
                    let next: Vec<Edge> = ids
                        .iter()
                        .flat_map(|id| edges(&bank[id]))
                        .filter(|(from, edge)| {
                            *from == token
                                && path.iter().all(|current| current.pool_id != edge.pool_id)
                        })
                        .map(|(_, edge)| edge)
                        .collect();
                    if next.is_empty() {
                        break;
                    }
                    path.push(next[random.next_index(next.len())].clone());
                }
                let base = pool.reserve0.0.clone().max(1_000_000u32.into());
                let amount = base / 10u64.pow(1 + random.next_index(8) as u32) + 1u32;
                let amount = if random.next_index(3) == 0 {
                    (1000u32 * (1 + random.next_index(100000) as u32)).into()
                } else {
                    amount
                };
                paths.push((path, Amount(amount)));
            }
            if paths.is_empty() {
                continue;
            }
            for exact_out in [false, true] {
                cases += 1;
                if paths.len() > 1 {
                    multi_route_cases += 1;
                }
                let mut state = bank.clone();
                let mut results = vec![];
                let mut error = None;
                for (path, amount) in &paths {
                    let result = if exact_out {
                        xone_routing::exact_out::evaluate_path_owned(
                            state.clone(), path, amount, funds,
                        )
                        .map(|(quote, state)| (format!("{quote:?}"), state))
                    } else {
                        xone_routing::evaluate_path_owned_with_trace(
                            state.clone(), path, amount, funds,
                        )
                        .map(|(quote, state)| (format!("{quote:?}"), state))
                    };
                    match result {
                        Ok((quote, next_state)) => {
                            results.push(quote);
                            state = next_state;
                        }
                        Err(error_value) => {
                            error = Some(error_value.0);
                            break;
                        }
                    }
                }
                if error.is_none() {
                    successful_cases += 1;
                    for (path, _) in &paths {
                        for edge in path {
                            protocols.insert(edge.protocol.clone());
                        }
                    }
                }
                if let Some(reason) = scoped(
                    bank,
                    &paths,
                    funds,
                    exact_out,
                    &state,
                    &results,
                    &error,
                )
                {
                    panic!(
                        "prepared replay mismatch in bank {bank_index}, trial {trial}, exact_out={exact_out}: {reason}"
                    );
                }
            }
        }
    }
    assert!(!banks.is_empty());
    assert!(cases > 0);
    assert!(successful_cases > 0);
    assert!(multi_route_cases > 0);
}
fn scoped(
    bank: &Bank,
    paths: &[(Vec<Edge>, Amount)],
    funds: Option<Funds<'_>>,
    exact_out: bool,
    full: &Bank,
    expected: &[String],
    expected_error: &Option<String>,
) -> Option<String> {
    let mut got = vec![];
    let mut error = None;
    let mut state;
    if exact_out {
        let prepared = match xone_routing::exact_out::PreparedExactOutSnapshot::new(bank, funds) {
            Ok(prepared) => prepared,
            Err(preparation_error) => {
                return (expected_error.is_none())
                    .then(|| format!("prep err {preparation_error:?} full ok"));
            }
        };
        state = prepared.scope_for_paths(paths.iter().map(|path| path.0.as_slice()));
        for (path, amount) in paths {
            let result = prepared.replay_owned(state.clone(), path, amount, funds);
            match result {
                Ok((quote, next_state)) => {
                    got.push(format!("{quote:?}"));
                    state = next_state;
                }
                Err(replay_error) => {
                    error = Some(replay_error.0);
                    break;
                }
            }
        }
    } else {
        let prepared = match xone_routing::PreparedExactInSnapshot::new(bank, funds) {
            Ok(prepared) => prepared,
            Err(preparation_error) => {
                return (expected_error.is_none())
                    .then(|| format!("prep err {preparation_error:?} full ok"));
            }
        };
        state = prepared.scope_for_paths(paths.iter().map(|path| path.0.as_slice()));
        for (path, amount) in paths {
            let mut trace = xone_routing::exact_in_amount_trace(&state, path, amount);
            let result = prepared.replay_owned(
                state.clone(),
                path,
                amount,
                funds,
                Some(&mut trace),
            );
            match result {
                Ok((_, next_state)) => {
                    got.push(format!("{trace:?}"));
                    state = next_state;
                }
                Err(replay_error) => {
                    error = Some(replay_error.0);
                    break;
                }
            }
        }
    }
    if &error != expected_error {
        return Some(format!("err {error:?} vs {expected_error:?}"));
    }
    if got != expected {
        return Some("quote differs".into());
    }
    if error.is_none() {
        for (pool_id, pool) in full {
            let prepared_pool = state.get(pool_id).unwrap_or(&bank[pool_id]);
            if prepared_pool != pool {
                return Some(format!(
                    "state differs {pool_id} {} inscope {}",
                    pool.protocol,
                    state.contains_key(pool_id)
                ));
            }
        }
    }
    None
}
