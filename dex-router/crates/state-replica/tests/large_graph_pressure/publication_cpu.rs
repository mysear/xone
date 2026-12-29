//! Run alone with --release -- --ignored --nocapture --test-threads=1.
//! Independent probes overlap. Snapshot includes dependencies, pool validation
//! and scope hash. Graph repeats both validations. Publication includes both
//! paths plus encoding, protocol views and retention, but excludes decoding.
use super::{
    advance_reference, distribution, hash, pressure_size, scope_hash, Record, Replica, Snapshot,
    CHAIN,
};
use std::{collections::BTreeMap, hint::black_box};
use xone_domain::{unavailable_pool_reasons, validate_pool_dependencies, Pool, PoolEncoding};
use xone_routing::Graph;

fn cpu_ns() -> u128 {
    #[repr(C)]
    struct Timespec {
        seconds: i64,
        nanos: i64,
    }
    unsafe extern "C" {
        fn clock_gettime(clock: i32, time: *mut Timespec) -> i32;
    }
    #[cfg(target_os = "macos")]
    const PROCESS_CPU: i32 = 12;
    #[cfg(target_os = "linux")]
    const PROCESS_CPU: i32 = 2;
    let mut time = Timespec {
        seconds: 0,
        nanos: 0,
    };
    // SAFETY: the 64-bit Darwin and Linux timespec layouts both use two
    // consecutive signed 64-bit fields. The pointer is valid for this call.
    assert_eq!(unsafe { clock_gettime(PROCESS_CPU, &mut time) }, 0);
    time.seconds as u128 * 1_000_000_000 + time.nanos as u128
}

#[derive(Default)]
struct Samples(BTreeMap<&'static str, Vec<u128>>);

impl Samples {
    fn measure<T>(&mut self, name: &'static str, run: impl FnOnce() -> T) -> T {
        let start = cpu_ns();
        let value = black_box(run());
        let ns = cpu_ns() - start;
        self.0.entry(name).or_default().push(ns);
        value
    }
}

fn mixed(count: usize) -> Snapshot {
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    let v3: Pool =
        serde_json::from_str(include_str!("../../../../test/contracts/v3-state.json")).unwrap();
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../test/contracts/multi-asset-state.json"
    ))
    .unwrap();
    let balancer: Pool = serde_json::from_value(fixture["pools"][0].clone()).unwrap();
    let mut curve = balancer.clone();
    curve.protocol = "curve-plain3-basic".into();
    curve.adapter_version = "curve-plain3-basic/factory-1".into();
    curve.fee_numerator = 4_000_000;
    curve.fee_denominator = 10_000_000_000;
    let state = curve.multi_asset.as_mut().unwrap();
    state.vault.clear();
    state.vault_code_sha256.clear();
    state.pool_id.clear();
    state.weights.clear();
    state.amplification = "10000".parse().unwrap();
    state.admin_fee = 5_000_000_000;
    let templates = [bank.pools[0].clone(), v3, curve, balancer];
    bank.reference.adapter_set_hash = hash(
        &templates
            .iter()
            .map(|p| &p.adapter_version)
            .collect::<std::collections::BTreeSet<_>>(),
    )
    .unwrap();
    bank.pools = (0..count)
        .map(|i| {
            let mut p = templates[i % templates.len()].clone();
            let id = format!("0x{:040x}", 1_000_000 + i);
            p.pool_id = id.clone();
            let token = |n| format!("0x{:040x}", 100 + i + n);
            p.token0 = token(0);
            p.token1 = token(1);
            if let Some(m) = p.multi_asset.as_mut() {
                if !m.pool_id.is_empty() {
                    m.pool_id = format!("{id}0001{i:020x}");
                }
                for (n, asset) in m.assets.iter_mut().enumerate() {
                    asset.token = token(n);
                }
            }
            p
        })
        .collect();
    bank.reference.scope_hash = scope_hash(&bank.pools).unwrap();
    bank
}

// Compare the fields used by PoolTopology::matches for these four profiles
// in stable order. This proxy excludes the graph's private index lookups.
fn same_topology(a: &Pool, b: &Pool) -> bool {
    a.protocol == b.protocol
        && a.token_behavior == b.token_behavior
        && a.has_curve_meta_underlying() == b.has_curve_meta_underlying()
        && match (&a.multi_asset, &b.multi_asset) {
            (Some(x), Some(y)) => x
                .assets
                .iter()
                .map(|v| &v.token)
                .eq(y.assets.iter().map(|v| &v.token)),
            (None, None) => a.token0 == b.token0 && a.token1 == b.token1,
            _ => false,
        }
}

#[test]
#[ignore = "mixed release profile, process CPU in ns, parent and child probes overlap"]
fn mixed_publication_cpu() {
    assert!(!cfg!(debug_assertions), "run with --release");
    let repeats = pressure_size("XONE_PROFILE_REPEATS", 5, 1000);
    for count in [1000, 4000, 16000] {
        let base = mixed(count);
        for (case, changes) in [
            ("same", 0),
            ("one", 1),
            ("percent", count / 100),
            ("topology", 1),
            ("build", count),
        ] {
            let new_replica = || Replica::new(vec![(CHAIN.into(), "chain-parser-go".into(), 1)]);
            let mut replica = new_replica();
            let mut bank = base.clone();
            let build = case == "build";
            // Keep an independent predecessor for the incremental probes.
            // They must not publish or pre-intern the input to Replica::apply.
            let mut prior = None;
            let mut probe = Graph::default();
            if !build {
                replica.install_baseline(bank.clone()).unwrap();
                let initial = Snapshot::validated_scope(
                    &bank.reference,
                    &bank.pools,
                    "chain-parser-go",
                    1,
                    None,
                )
                .unwrap();
                probe = probe.update_validated(&initial).unwrap().unwrap();
                prior = Some(initial);
            }
            let mut samples = Samples::default();
            for iteration in 0..=repeats {
                if build {
                    replica = new_replica();
                } else {
                    advance_reference(&mut bank);
                    if case == "topology" {
                        bank.pools[0].token0 = format!("T{iteration}");
                    } else {
                        for p in bank.pools.iter_mut().step_by(100).take(changes) {
                            p.reserve1 = (1_100_000 + iteration).to_string().parse().unwrap();
                        }
                    }
                }
                let bytes = serde_json::to_vec(&bank).unwrap();
                let next: Snapshot =
                    samples.measure("json", || serde_json::from_slice(&bytes).unwrap());
                drop(bytes);
                samples.measure("snapshot", || next.validate("chain-parser-go", 1).unwrap());
                let pools = &next.pools;
                assert_eq!(
                    samples.measure("scope", || scope_hash(pools).unwrap()),
                    next.reference.scope_hash
                );
                let payload_hash = samples.measure("payload", || {
                    PoolEncoding::new(pools).unwrap().digest().to_owned()
                });
                samples.measure("deps", || validate_pool_dependencies(pools).unwrap());
                samples.measure("validate", || {
                    pools.iter().try_for_each(Pool::validate).unwrap()
                });
                samples.measure("unavailable", || unavailable_pool_reasons(pools).unwrap());
                let checked = samples.measure("accepted_scope", || {
                    Snapshot::validated_scope(
                        &next.reference,
                        pools,
                        "chain-parser-go",
                        1,
                        prior.as_ref(),
                    )
                    .unwrap()
                });
                assert_eq!(checked.pools().as_ref(), pools);
                if build {
                    // Cold publication has no old pool or topology comparisons.
                    samples.measure("graph", || Graph::build(pools).unwrap());
                    samples.measure("accepted_graph", || {
                        Graph::default()
                            .update_validated(&checked)
                            .unwrap()
                            .unwrap()
                    });
                    drop(checked);
                    samples.measure("publish", || replica.install_baseline(next).unwrap());
                } else {
                    let old = replica.view(CHAIN).unwrap();
                    assert!(old
                        .pools
                        .iter()
                        .zip(pools)
                        .all(|(a, b)| !a.shares_storage(b)));
                    assert_eq!(
                        samples.measure("content", || old
                            .pools
                            .iter()
                            .zip(pools)
                            .filter(|(a, b)| a != b)
                            .count()),
                        changes
                    );
                    assert_eq!(
                        samples.measure("topology", || old
                            .pools
                            .iter()
                            .zip(pools)
                            .filter(|(a, b)| !same_topology(a, b))
                            .count()),
                        usize::from(case == "topology")
                    );
                    let updated = samples.measure("graph", || old.graph.update(pools).unwrap());
                    assert_eq!(updated.is_some(), case == "topology");
                    let accepted = samples.measure("accepted_graph", || {
                        probe.update_validated(&checked).unwrap()
                    });
                    assert_eq!(accepted.is_some(), updated.is_some());
                    if let Some(g) = accepted {
                        probe = g;
                    }
                    prior = Some(checked);
                    drop((updated, old));
                    let record = Record {
                        kind: "BLOCK_COMMIT".into(),
                        record_id: hash(&next.reference).unwrap(),
                        reference: next.reference,
                        pools: next.pools,
                        payload_hash,
                        normalized_facts: None,
                    };
                    samples.measure("publish", || replica.apply(record).unwrap());
                }
                assert_eq!(replica.view(CHAIN).unwrap().pools.as_ref(), &bank.pools);
                if iteration == 0 {
                    samples.0.clear();
                }
            }
            let p50: BTreeMap<_, _> = samples
                .0
                .iter()
                .map(|(k, v)| (k, distribution(v)["p50"].as_u64().unwrap()))
                .collect();
            println!(
                "{}",
                serde_json::json!({"count":count, "case":case, "repeats":repeats, "p50_ns":p50, "publish_ns":samples.0["publish"]})
            );
        }
    }
}
