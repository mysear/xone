use super::{pool, Graph, Pool};
use serde_json::Value;

// Compare the logical view, including the ordered index (IndexSet's Eq
// ignores order). Storage sharing and validation evidence may differ.
#[track_caller]
fn same_view(actual: &Graph, full: &Graph, case: &str) {
    assert_eq!(actual.chain_key, full.chain_key, "{case}");
    assert_eq!(actual.excluded_pools, full.excluded_pools, "{case}");
    assert_eq!(
        actual.pool_order.as_slice(),
        full.pool_order.as_slice(),
        "{case}"
    );
    assert_eq!(actual.topologies, full.topologies, "{case}");
    assert_eq!(actual.pool_sources, full.pool_sources, "{case}");
    assert_eq!(actual.adjacency, full.adjacency, "{case}");
    assert_eq!(actual.incoming, full.incoming, "{case}");
    assert_eq!(
        actual.intermediate_degrees, full.intermediate_degrees,
        "{case}"
    );
}

fn factory_pair() -> [Pool; 2] {
    let mut first: Pool =
        serde_json::from_str(include_str!("../../../../test/contracts/v3-state.json")).unwrap();
    first.protocol = "pancake-v3".into();
    first.adapter_version = "pancake-v3/core-1".into();
    first.v3.as_mut().unwrap().factory_code_sha256 = "b".repeat(64);
    let mut second = first.clone();
    second.pool_id = format!("0x{}", "05".repeat(20));
    second.token1 = format!("0x{}", "06".repeat(20));
    [first, second]
}

#[test]
fn make_mut_requires_validation() {
    // No external clone remains to force a copy. An address alone would
    // allow a uniquely owned, mutated pool to masquerade as validated.
    let mut rows = [pool("p", "A", "B")];
    let graph = Graph::build(&rows).unwrap();
    rows[0].fee_denominator = 0;
    assert_eq!(graph.update(&rows).unwrap_err().0, "INVALID_FEE");
    rows[0].fee_denominator = 1000;
    assert!(graph.update(&rows).unwrap().is_none());
    let mut shared = rows.clone();
    shared[0].token1 = "A".into();
    assert!(!shared[0].shares_storage(&rows[0]));
    assert_eq!(
        graph.update(&shared).unwrap_err().0,
        "INVALID_POOL_IDENTITY"
    );
    assert!(graph.update(&rows).unwrap().is_none());
}

#[test]
fn changed_member_invalidates_factory_dependency() {
    let rows = factory_pair();
    let graph = Graph::build(&rows).unwrap();
    let mut child = rows.clone();
    child[1].v3.as_mut().unwrap().factory_code_sha256 = "c".repeat(64);
    child[1].validate().unwrap();
    assert!(rows[0].shares_storage(&child[0]));
    assert_eq!(
        graph.update(&child).unwrap_err().0,
        "PANCAKE_LM_SHARED_READONLY_CONFLICT"
    );
    // A group conflict still takes precedence over an invalid first row.
    child[0].v3.as_mut().unwrap().max_steps = 0;
    assert_eq!(
        graph.update(&child).unwrap_err().0,
        "PANCAKE_LM_SHARED_READONLY_CONFLICT"
    );
    assert!(graph.update(&rows).unwrap().is_none());
}

#[test]
fn reorder_updates_both_directions() {
    let mut rows = [pool("ab", "A", "B"), pool("parallel", "A", "B")];
    let graph = Graph::build(&rows).unwrap();
    rows.reverse();
    let next = graph.update(&rows).unwrap().expect("reorder returned None");
    assert_eq!(next.adjacency["A"][0].pool_id, "parallel");
    assert_eq!(next.incoming["B"][0].1.pool_id, "parallel");
    same_view(&next, &Graph::build(&rows).unwrap(), "reorder");
}

#[test]
fn changed_vault_excludes_unchanged_pool() {
    let source: Value = serde_json::from_str(include_str!(
        "../../../../test/contracts/managed-v2-shared-vault.json"
    ))
    .unwrap();
    let weighted: Value = serde_json::from_str(include_str!(
        "../../../../test/contracts/multi-asset-state.json"
    ))
    .unwrap();
    let mut cases = 0;
    for (height, bank) in source["banks"].as_object().unwrap() {
        let managed: Pool = serde_json::from_value(bank["pools"][0]["pool"].clone()).unwrap();
        let vault = managed.multi_asset.as_ref().unwrap();
        for registration in 100..105 {
            let mut other: Pool = serde_json::from_value(weighted["pools"][0].clone()).unwrap();
            let id = format!("0x{registration:040x}");
            other.pool_id = id.clone();
            other.multi_asset.as_mut().unwrap().pool_id = format!("{id}0001{registration:020x}");
            let before = [managed.clone(), other];
            let graph = Graph::build(&before).unwrap();
            assert!(graph.has_pool_edges(&managed.pool_id));
            let mut after = before.clone();
            let state = after[1].multi_asset.as_mut().unwrap();
            assert_ne!(state.vault, vault.vault);
            state.vault.clone_from(&vault.vault);
            state.vault_code_sha256.clone_from(&vault.vault_code_sha256);
            assert!(after[0].shares_storage(&before[0]));
            let next = graph
                .update(&after)
                .unwrap()
                .expect("missing Vault exclusion");
            assert_eq!(
                next.excluded_pools[&managed.pool_id],
                "SHARED_VAULT_MIXED_ADAPTER_UNSUPPORTED"
            );
            assert!(!next.has_pool_edges(&managed.pool_id));
            same_view(&next, &Graph::build(&after).unwrap(), height);
            same_view(&next.update(&before).unwrap().unwrap(), &graph, height);
            cases += 1;
        }
    }
    assert!(cases >= 30);
}

#[test]
fn consecutive_edits_match_rebuild() {
    let pair = factory_pair();
    for seed in 0..320u64 {
        let mut state = 0x71c3_d5a5 ^ seed.wrapping_mul(0xd1b5_4a32_d192_ed03);
        let mut pick = |limit: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            (state >> 32) as usize % limit
        };
        let mut rows = vec![
            pool("ab", "A", "B"),
            pool("ac", "A", "C"),
            pool("ad", "A", "D"),
        ];
        rows.extend(pair.clone());
        let mut graph = Graph::build(&rows).unwrap();
        let mut reference = Graph::build(&rows).unwrap();
        // Independently shuffle all operations per sequence. A failed edit
        // must leave the last successful graph usable for the next step.
        let mut edits = [
            "add",
            "delete",
            "reorder",
            "state",
            "topology",
            "protocol",
            "invalid",
            "dependency",
            "duplicate",
            "cross_chain",
            "exclude",
            "unchanged",
        ];
        for i in (1..edits.len()).rev() {
            edits.swap(i, pick(i + 1));
        }
        for (step, edit) in edits.into_iter().enumerate() {
            let case = format!("seed={seed} step={step} edit={edit}");
            let mut child = rows.clone();
            let ordinary: Vec<_> = (0..child.len())
                .filter(|&i| child[i].v3.is_none())
                .collect();
            let i = ordinary[pick(ordinary.len())];
            let expected_error = match edit {
                "invalid" => {
                    child[i].token1 = child[i].token0.clone();
                    Some("INVALID_POOL_IDENTITY")
                }
                "dependency" => {
                    let member = child
                        .iter_mut()
                        .filter(|p| p.v3.is_some())
                        .nth(pick(2))
                        .unwrap();
                    member.v3.as_mut().unwrap().factory_code_sha256 = "d".repeat(64);
                    Some("PANCAKE_LM_SHARED_READONLY_CONFLICT")
                }
                "duplicate" => {
                    child.push(child[i].clone());
                    Some("DUPLICATE_PHYSICAL_POOL")
                }
                "cross_chain" => {
                    child[i].chain_key = "evm:1".into();
                    Some("CROSS_CHAIN_GRAPH")
                }
                _ => None,
            };
            if expected_error.is_none() {
                match edit {
                    "add" => child.insert(pick(child.len() + 1), pool("new", "A", "B")),
                    "delete" => {
                        child.remove(i);
                    }
                    "reorder" => {
                        let j = (i + 1 + pick(child.len() - 1)) % child.len();
                        child.swap(i, j);
                    }
                    "state" => child[i].reserve0 = (1 + pick(999_999)).to_string().parse().unwrap(),
                    "topology" => child[i].token1 = format!("T{}", pick(100)),
                    "protocol" => {
                        child[i].protocol = "fixture-cpmm".into();
                        child[i].adapter_version = "fixture-cpmm/1".into();
                    }
                    "exclude" => child[i].token_behavior = "simulation-only".into(),
                    "unchanged" => {}
                    _ => unreachable!(),
                }
            }
            let full = Graph::build(&child);
            let result = graph.update(&child);
            same_view(&graph, &reference, &case);
            assert_eq!(
                full.as_ref().err().map(|e| e.0.as_str()),
                expected_error,
                "{case}"
            );
            assert_eq!(result.as_ref().err(), full.as_ref().err(), "{case}");
            if let Ok(rebuilt) = full {
                let update = result.unwrap();
                assert_eq!(
                    update.is_none(),
                    matches!(edit, "state" | "unchanged"),
                    "{case}"
                );
                if let Some(next) = update {
                    graph = next;
                }
                same_view(&graph, &rebuilt, &case);
                rows = child;
                reference = rebuilt;
            }
        }
    }
}
