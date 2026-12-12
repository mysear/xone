mod orca_support;
use axum::{extract::State, routing::post, Json, Router};
use base64::{engine::general_purpose::STANDARD, Engine};
use orca_support::{bytes, key, pda, put_key, Fixture, CLOCK, PROGRAM};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use xone_config::Chain;
use xone_solana_ingest::{orca, rpc::Rpc};

fn scope(count: usize) -> (Chain, BTreeMap<String, Value>) {
    let mut f = Fixture::new(false);
    let base = f.pool.clone();
    let pool_bytes = f.accounts[&base.id].data.clone();
    let vault0 = f.accounts[&base.accounts[1]].clone();
    let vault1 = f.accounts[&base.accounts[2]].clone();
    let mut pools = Vec::new();
    for i in 0..count {
        let cfg = key(30 + i as u8);
        let vaults = [key(100 + i as u8), key(160 + i as u8)];
        let (id, bump) = pda(&[
            b"whirlpool",
            &bytes(&cfg),
            &bytes(&base.token0),
            &bytes(&base.token1),
            &64u16.to_le_bytes(),
        ]);
        let mut p = base.clone();
        p.id = id.clone();
        p.accounts[0] = id.clone();
        p.accounts[1] = vaults[0].clone();
        p.accounts[2] = vaults[1].clone();
        p.accounts[3] = cfg.clone();
        let mut state = pool_bytes.clone();
        put_key(&mut state, 8, &cfg);
        state[40] = bump;
        put_key(&mut state, 133, &vaults[0]);
        put_key(&mut state, 213, &vaults[1]);
        let mut account = f.accounts[&base.id].clone();
        account.data = state;
        f.accounts.insert(id.clone(), account);
        f.accounts
            .insert(cfg, f.accounts[&base.accounts[3]].clone());
        for (address, template) in vaults.iter().zip([&vault0, &vault1]) {
            let mut account = template.clone();
            put_key(&mut account.data, 32, &id);
            f.accounts.insert(address.clone(), account);
        }
        let arrays = p.orca_whirlpool.as_ref().unwrap().tick_array_starts.clone();
        for (start, old) in arrays.into_iter().zip(&f.arrays) {
            let address = pda(&[b"tick_array", &bytes(&id), start.to_string().as_bytes()]).0;
            let mut account = f.accounts[old].clone();
            put_key(&mut account.data, 9956, &id);
            f.accounts.insert(address, account);
        }
        let oracle = pda(&[b"oracle", &bytes(&id)]).0;
        f.accounts.insert(oracle, f.accounts[&f.oracle].clone());
        pools.push(p);
    }
    f.chain.pools = pools;
    let required = f
        .chain
        .pools
        .iter()
        .flat_map(|p| orca::required_accounts(p).unwrap())
        .collect::<BTreeSet<_>>();
    let accounts=required.into_iter().map(|id|{
        let a=&f.accounts[&id];(id,json!({"owner":a.owner,"data":[STANDARD.encode(&a.data),"base64"],"executable":a.executable,"lamports":a.lamports}))
    }).collect();
    (f.chain, accounts)
}
#[derive(Clone)]
struct Mock {
    accounts: Arc<BTreeMap<String, Value>>,
    calls: Arc<Mutex<Vec<Value>>>,
    fault: &'static str,
    account_barrier: Option<Arc<tokio::sync::Barrier>>,
}
async fn serve(State(s): State<Mock>, Json(q): Json<Value>) -> Json<Value> {
    if q["method"] == "getMultipleAccounts" {
        if let Some(barrier) = &s.account_barrier {
            barrier.wait().await;
        }
    }
    let mut calls = s.calls.lock().unwrap();
    calls.push(q.clone());
    let n = calls
        .iter()
        .filter(|q| q["method"] == "getMultipleAccounts")
        .count();
    let block_n = calls.iter().filter(|q| q["method"] == "getBlock").count();
    let result = match q["method"].as_str().unwrap() {
        "getGenesisHash" => json!("test-genesis"),
        "getMultipleAccounts" => {
            let mut values = q["params"][0]
                .as_array()
                .unwrap()
                .iter()
                .map(|k| {
                    s.accounts
                        .get(k.as_str().unwrap())
                        .cloned()
                        .unwrap_or(Value::Null)
                })
                .collect::<Vec<_>>();
            let reads_since_genesis = calls
                .iter()
                .rev()
                .take_while(|call| call["method"] != "getGenesisHash")
                .filter(|call| call["method"] == "getMultipleAccounts")
                .count();
            let parallel_drift = reads_since_genesis > 1
                && (s.fault == "parallel-slot"
                    || (s.fault == "parallel-slot-once"
                        && n <= (s.accounts.len() - 1).div_ceil(9)));
            let advanced =
                s.fault == "parallel-slot-once" && q["params"][1]["minContextSlot"] == 101;
            let slot = if (n > 1 && s.fault == "slot") || parallel_drift || advanced {
                101
            } else if n > 1 && s.fault == "old-slot" {
                99
            } else {
                100
            };
            if n > 1 {
                match s.fault {
                    _ if parallel_drift || advanced => {
                        let clock = values.last_mut().unwrap();
                        let mut bytes =
                            STANDARD.decode(clock["data"][0].as_str().unwrap()).unwrap();
                        bytes[..8].copy_from_slice(&101u64.to_le_bytes());
                        clock["data"][0] = json!(STANDARD.encode(bytes));
                    }
                    "short" => {
                        values.pop();
                    }
                    "extra" => values.push(Value::Null),
                    "missing" => {
                        values[0] = Value::Null;
                    }
                    fault if fault.starts_with("clock-") => {
                        let last = values.last_mut().unwrap();
                        match fault {
                            "clock-null" => *last = Value::Null,
                            "clock-owner" => last["owner"] = json!(PROGRAM),
                            "clock-executable" => last["executable"] = json!(true),
                            _ => {
                                let mut data =
                                    STANDARD.decode(last["data"][0].as_str().unwrap()).unwrap();
                                match fault {
                                    "clock-size" => {
                                        data.pop();
                                    }
                                    "clock-slot" => {
                                        data[0..8].copy_from_slice(&101u64.to_le_bytes())
                                    }
                                    _ => data[16] ^= 1,
                                }
                                last["data"][0] = json!(STANDARD.encode(data));
                            }
                        }
                    }
                    _ => {}
                }
            }
            json!({"context":{"slot":slot},"value":values})
        }
        "getBlock" => {
            let (hash, previous, parent_slot) =
                if s.fault == "parallel-slot-once" && q["params"][0] == 101 {
                    (73, 70, 100)
                } else {
                    let hash = if s.fault == "anchor" && block_n > 1 {
                        72
                    } else {
                        70
                    };
                    let parent_slot = match s.fault {
                        "initial-anchor" => 100,
                        "parent-slot" if block_n > 1 => 98,
                        _ => 99,
                    };
                    (hash, 71, parent_slot)
                };
            json!({"blockTime":1000,"blockhash":key(hash),"previousBlockhash":key(previous),"parentSlot":parent_slot})
        }
        _ => panic!("unexpected {q}"),
    };
    let response = json!({"jsonrpc":"2.0","id":1,"result":result});
    calls.last_mut().unwrap()["response_bytes"] =
        json!(serde_json::to_vec(&response).unwrap().len());
    Json(response)
}
async fn start(
    accounts: BTreeMap<String, Value>,
    fault: &'static str,
) -> (String, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<Value>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let account_barrier = (fault == "parallel-required")
        .then(|| Arc::new(tokio::sync::Barrier::new((accounts.len() - 1).div_ceil(9))));
    let mock = Mock {
        accounts: Arc::new(accounts),
        calls: calls.clone(),
        fault,
        account_barrier,
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(
            listener,
            Router::new().route("/", post(serve)).with_state(mock),
        )
        .await
        .unwrap()
    });
    (format!("http://{address}/"), task, calls)
}
async fn execute(
    mut chain: Chain,
    accounts: BTreeMap<String, Value>,
    fault: &'static str,
    max_bytes: usize,
    recorder: Option<&xone_solana_ingest::source_wal::Recorder>,
) -> (xone_domain::Result<xone_domain::Snapshot>, Vec<Value>) {
    let (url, task, calls) = start(accounts, fault).await;
    chain.rpc_urls.insert(0, url);
    let rpc = Rpc {
        http: reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()
            .unwrap(),
        max_bytes,
    };
    let result = rpc.current_baseline_recorded(&chain, recorder).await;
    task.abort();
    let calls = calls.lock().unwrap().clone();
    (result, calls)
}
async fn run(
    count: usize,
    fault: &'static str,
) -> (xone_domain::Result<xone_domain::Snapshot>, Vec<Value>) {
    let (chain, accounts) = scope(count);
    execute(chain, accounts, fault, 4_000_000, None).await
}

#[tokio::test]
async fn moved_orca_windows_refetch_the_complete_scope_in_fresh_shards() {
    let (mut chain, accounts) = scope(16);
    let configured = chain.pools[0]
        .orca_whirlpool
        .as_ref()
        .unwrap()
        .tick_array_starts
        .clone();
    let span = configured[1] - configured[0];
    for pool in &mut chain.pools {
        let config = pool.orca_whirlpool.as_mut().unwrap();
        for start in &mut config.tick_array_starts {
            *start += 4 * span;
        }
    }
    for fault in ["anchor", "parent-slot"] {
        let (conflict, _) = execute(chain.clone(), accounts.clone(), fault, 4_000_000, None).await;
        assert_eq!(
            conflict.as_ref().err().map(|error| error.0.as_str()),
            Some("TICK_WINDOW_BANK_CONFLICT"),
            "{fault}"
        );
    }

    let (result, calls) = execute(chain, accounts, "", 4_000_000, None).await;
    let snapshot = result.unwrap();
    assert_eq!(snapshot.pools.len(), 16);
    assert_eq!(snapshot.source, "RPC_SAME_FINALIZED_CONTEXT_SHARDS");
    for pool in snapshot.pools {
        let state = pool.into_data().orca_whirlpool.unwrap();
        assert_eq!(state.bank_slot, 100);
        assert_eq!(
            state
                .tick_arrays
                .iter()
                .map(|array| array.start_tick_index)
                .collect::<Vec<_>>(),
            configured
        );
    }
    let shards = calls
        .iter()
        .filter(|call| call["method"] == "getMultipleAccounts")
        .collect::<Vec<_>>();
    assert_eq!(shards.len(), 4);
    assert_ne!(shards[0]["params"][0], shards[2]["params"][0]);
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["method"] == "getBlock")
            .count(),
        3
    );
}

#[tokio::test]
async fn same_finalized_context_shards_decode_all_pools_without_cross_slot_stitching() {
    let (chain, accounts) = scope(16);
    assert!(accounts.len() > 100);
    assert_eq!(chain.pools.len(), 16);
    let (result, calls) = run(16, "").await;
    let snapshot = result.unwrap();
    assert_eq!(snapshot.pools.len(), 16);
    assert_eq!(snapshot.reference.block.number_or_slot, 100);
    assert_eq!(snapshot.source, "RPC_SAME_FINALIZED_CONTEXT_SHARDS");
    let batches = calls
        .iter()
        .filter(|q| q["method"] == "getMultipleAccounts")
        .collect::<Vec<_>>();
    assert!(batches.len() > 1);
    let mut seen = BTreeSet::new();
    for q in batches {
        let keys = q["params"][0].as_array().unwrap();
        assert!(keys.len() <= 100);
        assert!(keys.contains(&json!(CLOCK)));
        assert_eq!(q["params"][1]["commitment"], "finalized");
        assert!(q["params"][1].get("minContextSlot").is_none());
        for id in keys {
            if id.as_str() != Some(CLOCK) {
                assert!(seen.insert(id.as_str().unwrap()));
            }
        }
    }
    assert_eq!(seen.len() + 1, accounts.len());
    assert!(snapshot
        .pools
        .iter()
        .all(|p| p.orca_whirlpool.as_ref().unwrap().bank_slot == 100));
    assert_eq!(
        calls.iter().filter(|q| q["method"] == "getBlock").count(),
        2
    );
    assert_eq!(
        snapshot.pools[0]
            .orca_whirlpool
            .as_ref()
            .unwrap()
            .program_id,
        PROGRAM
    );
}
#[tokio::test]
async fn different_shard_context_fails_the_whole_snapshot() {
    let (result, _) = run(16, "slot").await;
    assert_eq!(result.unwrap_err().0, "ACCOUNT_SHARD_CONTEXT_MISMATCH");
}

#[tokio::test]
async fn configured_account_batch_limit_shards_small_finalized_scopes() {
    let (mut chain, accounts) = scope(4);
    assert!((11..=100).contains(&accounts.len()));
    chain.solana_rpc_account_batch_size = Some(10);
    let (result, calls) = execute(
        chain.clone(),
        accounts.clone(),
        "parallel-required",
        4_000_000,
        None,
    )
    .await;
    let snapshot = result.unwrap();
    assert_eq!(snapshot.pools.len(), 4);
    assert_eq!(snapshot.source, "RPC_SAME_FINALIZED_CONTEXT_SHARDS");
    let batches = calls
        .iter()
        .filter(|call| call["method"] == "getMultipleAccounts")
        .map(|call| call["params"][0].as_array().unwrap())
        .collect::<Vec<_>>();
    assert!(batches.len() > 1);
    assert!(batches
        .iter()
        .all(|keys| keys.len() <= 10 && keys.contains(&json!(CLOCK))));

    let (result, calls) = execute(chain, accounts, "parallel-slot", 4_000_000, None).await;
    assert_eq!(result.unwrap_err().0, "ACCOUNT_SHARD_CONTEXT_MISMATCH");
    assert_eq!(
        calls
            .iter()
            .filter(|call| call["method"] == "getGenesisHash")
            .count(),
        3
    );
}

#[tokio::test]
async fn failed_shard_releases_other_requests_before_provider_fallback() {
    use axum::{http::StatusCode, response::IntoResponse};
    use std::{future::pending, time::Duration};
    use tokio::sync::Barrier;

    let (mut chain, accounts) = scope(4);
    chain.solana_rpc_account_batch_size = Some(10);
    let first_account = accounts
        .keys()
        .find(|id| id.as_str() != CLOCK)
        .unwrap()
        .clone();
    let shards = (accounts.len() - 1).div_ceil(9);
    assert!((2..=8).contains(&shards));
    let barrier = Arc::new(Barrier::new(shards));
    let primary = Router::new().route(
        "/",
        post(move |Json(request): Json<Value>| {
            let first_account = first_account.clone();
            let barrier = barrier.clone();
            async move {
                match request["method"].as_str().unwrap() {
                    "getGenesisHash" => {
                        Json(json!({"jsonrpc":"2.0","id":1,"result":"test-genesis"}))
                            .into_response()
                    }
                    "getMultipleAccounts" => {
                        barrier.wait().await;
                        if request["params"][0][0] != first_account {
                            pending::<()>().await;
                        }
                        StatusCode::SERVICE_UNAVAILABLE.into_response()
                    }
                    method => panic!("unexpected {method}"),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let primary_task = tokio::spawn(async move { axum::serve(listener, primary).await.unwrap() });
    let (fallback, fallback_task, calls) = start(accounts, "ok").await;
    chain.rpc_urls = vec![format!("http://{address}/"), fallback];
    let rpc = Rpc {
        http: reqwest::Client::new(),
        max_bytes: 4_000_000,
    };
    let result = tokio::time::timeout(Duration::from_secs(3), rpc.current_baseline(&chain)).await;
    primary_task.abort();
    fallback_task.abort();
    let snapshot = result
        .expect("fallback waited for a failed provider's other shards")
        .unwrap();
    assert_eq!(snapshot.pools.len(), 4);
    assert_eq!(snapshot.source, "RPC_SAME_FINALIZED_CONTEXT_SHARDS");
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|q| q["method"] == "getMultipleAccounts")
            .count(),
        shards
    );
}

#[tokio::test]
async fn shard_clock_completeness_and_bank_barriers_reject_partial_snapshots() {
    for (fault, expected) in [
        ("old-slot", "ACCOUNT_SHARD_CONTEXT_MISMATCH"),
        ("short", "ACCOUNT_BATCH_INCOMPLETE"),
        ("extra", "ACCOUNT_BATCH_INCOMPLETE"),
        ("clock-null", "ACCOUNT_SHARD_CLOCK_INVALID"),
        ("clock-owner", "ACCOUNT_SHARD_CLOCK_INVALID"),
        ("clock-executable", "ACCOUNT_SHARD_CLOCK_INVALID"),
        ("clock-size", "ACCOUNT_SHARD_CLOCK_INVALID"),
        ("clock-slot", "ACCOUNT_SHARD_CLOCK_INVALID"),
        ("clock-drift", "ACCOUNT_SHARD_CLOCK_CHANGED"),
        ("initial-anchor", "BLOCK_PARENT_SLOT_INVALID"),
        ("anchor", "ACCOUNT_BANK_ANCHOR_CHANGED"),
    ] {
        let (result, calls) = run(16, fault).await;
        assert_eq!(result.unwrap_err().0, expected, "{fault}");
        if fault == "initial-anchor" {
            assert_eq!(
                calls
                    .iter()
                    .filter(|q| q["method"] == "getMultipleAccounts")
                    .count(),
                1
            );
        }
    }
    let (result, _) = run(16, "missing").await;
    assert!(result.is_err());
}
#[tokio::test]
async fn aggregate_account_wire_budget_is_not_multiplied_by_the_number_of_shards() {
    for batch_size in [None, Some(10)] {
        let (mut chain, accounts) = scope(16);
        chain.solana_rpc_account_batch_size = batch_size;
        let (result, calls) = execute(chain.clone(), accounts.clone(), "", 4_000_000, None).await;
        result.unwrap();
        let sizes = calls
            .iter()
            .filter(|q| q["method"] == "getMultipleAccounts")
            .map(|q| q["response_bytes"].as_u64().unwrap() as usize)
            .collect::<Vec<_>>();
        let total = sizes.iter().sum::<usize>();
        let largest = *sizes.iter().max().unwrap();
        assert!(total > largest);
        for budget in [largest, total - 1] {
            let (result, _) = execute(chain.clone(), accounts.clone(), "", budget, None).await;
            assert_eq!(result.unwrap_err().0, "ACCOUNT_SHARD_RESPONSE_BUDGET");
        }
        assert!(execute(chain, accounts, "", total, None).await.0.is_ok());
    }
}
#[tokio::test]
async fn single_batch_compatibility_is_retained_and_nonfinalized_shards_rejected() {
    let (result, calls) = run(1, "").await;
    let snapshot = result.unwrap();
    assert_eq!(snapshot.source, "RPC_CONTEXT_SLOT_ACCOUNTS");
    assert_eq!(
        calls
            .iter()
            .map(|q| q["method"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "getGenesisHash",
            "getMultipleAccounts",
            "getBlock",
            "getBlock"
        ]
    );
    let (mut chain, accounts) = scope(16);
    chain.confirmation_tag = "confirmed".into();
    assert!(execute(chain, accounts, "", 4_000_000, None)
        .await
        .0
        .is_err());
}
fn numbered(n: usize) -> String {
    let mut bytes = [0u8; 32];
    bytes[..8].copy_from_slice(&(n as u64).to_le_bytes());
    bs58::encode(bytes).into_string()
}
fn archive_scope(count: usize, share_last: bool) -> (Chain, BTreeMap<String, Value>) {
    let (mut chain, _) = scope(1);
    chain.pools.clear();
    let mut accounts = BTreeMap::new();
    for i in 0..count {
        let mut ids = (0..6).map(|j| numbered(i * 6 + j + 1)).collect::<Vec<_>>();
        if share_last && i == count - 1 {
            ids[4] = numbered(5);
            ids[5] = numbered(6);
        }
        let pool=serde_json::from_value(json!({"id":ids[0],"protocol":"raydium-cpmm","token0":ids[4],"token1":ids[5],"fee_numerator":2500,"fee_denominator":1000000,"program_id":xone_solana_ingest::rpc::CPMM_PROGRAM,"accounts":ids})).unwrap();
        let mut state = vec![0u8; 637];
        state[..8].copy_from_slice(&[247, 237, 227, 245, 215, 195, 222, 70]);
        for (at, id) in [
            (8, &ids[3]),
            (72, &ids[1]),
            (104, &ids[2]),
            (168, &ids[4]),
            (200, &ids[5]),
            (232, &xone_solana_ingest::rpc::TOKEN_PROGRAM.to_string()),
            (264, &xone_solana_ingest::rpc::TOKEN_PROGRAM.to_string()),
        ] {
            put_key(&mut state, at, id);
        }
        let mut cfg = vec![0u8; 236];
        cfg[..8].copy_from_slice(&[218, 244, 33, 104, 203, 203, 43, 111]);
        cfg[12..20].copy_from_slice(&2500u64.to_le_bytes());
        for (id, owner, data) in [
            (ids[0].clone(), xone_solana_ingest::rpc::CPMM_PROGRAM, state),
            (ids[3].clone(), xone_solana_ingest::rpc::CPMM_PROGRAM, cfg),
        ] {
            accounts.insert(id,json!({"owner":owner,"data":[STANDARD.encode(data),"base64"],"executable":false,"lamports":1}));
        }
        for side in 0..2 {
            let mut mint = vec![0u8; 82];
            mint[45] = 1;
            let mut vault = vec![0u8; 165];
            put_key(&mut vault, 0, &ids[4 + side]);
            vault[108] = 1;
            vault[64..72].copy_from_slice(&10_000_000u64.to_le_bytes());
            for (id, data) in [
                (ids[4 + side].clone(), mint),
                (ids[1 + side].clone(), vault),
            ] {
                accounts.insert(id,json!({"owner":xone_solana_ingest::rpc::TOKEN_PROGRAM,"data":[STANDARD.encode(data),"base64"],"executable":false,"lamports":1}));
            }
        }
        chain.pools.push(pool);
    }
    let (_, orca) = scope(1);
    accounts.insert(CLOCK.into(), orca[CLOCK].clone());
    (chain, accounts)
}
#[tokio::test]
async fn archive_only_scopes_cannot_bypass_shard_guards_and_exact_100_stays_single() {
    let (chain, accounts) = archive_scope(20, false);
    let (result, calls) = execute(chain, accounts, "", 4_000_000, None).await;
    assert_eq!(result.unwrap().pools.len(), 20);
    assert_eq!(
        calls.iter().filter(|q| q["method"] == "getBlock").count(),
        2
    );
    let (mut chain, accounts) = archive_scope(20, false);
    chain.confirmation_tag = "confirmed".into();
    let (result, calls) = execute(chain, accounts, "", 4_000_000, None).await;
    assert_eq!(result.unwrap_err().0, "ACCOUNT_SHARDS_REQUIRES_FINALIZED");
    assert_eq!(calls.len(), 1);
    let (chain, accounts) = archive_scope(17, true);
    let (result, calls) = execute(chain, accounts, "", 4_000_000, None).await;
    let snapshot = result.unwrap();
    assert_eq!(snapshot.source, "RPC_CONTEXT_SLOT_ACCOUNTS");
    let batches = calls
        .iter()
        .filter(|q| q["method"] == "getMultipleAccounts")
        .collect::<Vec<_>>();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0]["params"][0].as_array().unwrap().len(), 100);
    let (chain, accounts) = archive_scope(600, false);
    let (result, calls) = execute(chain, accounts, "", 4_000_000, None).await;
    assert_eq!(result.unwrap_err().0, "ACCOUNT_SHARD_COUNT_LIMIT");
    assert_eq!(calls.len(), 1);
}
#[tokio::test]
async fn mixed_decoder_dependencies_and_decoder_specific_null_oracles_remain_exact() {
    let (mut chain, mut accounts) = scope(16);
    let (archive, extra) = archive_scope(20, false);
    chain.pools.extend(archive.pools);
    accounts.extend(extra);
    for pool in chain
        .pools
        .iter()
        .filter(|p| p.protocol == "orca-whirlpools-static")
    {
        let address = pda(&[b"oracle", &bytes(&pool.id)]).0;
        accounts.insert(address, Value::Null);
    }
    let (result, calls) = execute(chain, accounts, "", 4_000_000, None).await;
    assert_eq!(result.unwrap().pools.len(), 36);
    assert!(
        calls
            .iter()
            .filter(|q| q["method"] == "getMultipleAccounts")
            .count()
            >= 3
    );
}
#[tokio::test]
async fn export_account_shard_fixture_only_when_requested() {
    if let Some(path) = std::env::var_os("XONE_ACCOUNT_SHARD_FIXTURE") {
        let (chain, accounts) = scope(16);
        std::fs::write(
            path,
            serde_json::to_vec_pretty(
                &json!({"chain":chain,"accounts":accounts,"synthetic":true,"source_slot":100}),
            )
            .unwrap(),
        )
        .unwrap();
    }
}

#[tokio::test]
async fn maximum_shard_plan_is_32_requests_and_35_total_calls() {
    let (chain, accounts) = archive_scope(528, false);
    let (result, calls) = execute(chain, accounts, "", 4_000_000, None).await;
    assert_eq!(result.unwrap().pools.len(), 528);
    assert_eq!(
        calls
            .iter()
            .filter(|q| q["method"] == "getMultipleAccounts")
            .count(),
        32
    );
    assert_eq!(calls.len(), 35);
}
#[tokio::test]
async fn provider_fallback_restarts_the_entire_frozen_manifest() {
    let (mut chain, accounts) = scope(16);
    let mut backup = accounts.clone();
    for pool in &chain.pools {
        let value = backup.get_mut(&pool.accounts[1]).unwrap();
        let mut data = STANDARD.decode(value["data"][0].as_str().unwrap()).unwrap();
        data[64..72].copy_from_slice(&7_000_000u64.to_le_bytes());
        value["data"][0] = json!(STANDARD.encode(data));
    }
    let (url, task, calls) = start(backup, "").await;
    chain.rpc_urls = vec![url];
    let (result, primary) = execute(chain, accounts, "slot", 4_000_000, None).await;
    let snapshot = result.unwrap();
    assert!(snapshot
        .pools
        .iter()
        .all(|p| p.orca_whirlpool.as_ref().unwrap().raw_vault0 == 7_000_000));
    let backup = calls.lock().unwrap().clone();
    task.abort();
    assert_eq!(
        primary
            .iter()
            .find(|q| q["method"] == "getMultipleAccounts")
            .unwrap()["params"],
        backup
            .iter()
            .find(|q| q["method"] == "getMultipleAccounts")
            .unwrap()["params"]
    );
    assert_eq!(backup[0]["method"], "getGenesisHash");
}
#[tokio::test]
async fn incomplete_providers_never_fill_each_others_missing_accounts() {
    let (mut chain, mut accounts) = scope(16);
    let mut backup = accounts.clone();
    accounts.insert(chain.pools[0].accounts[1].clone(), Value::Null);
    backup.insert(chain.pools[15].accounts[2].clone(), Value::Null);
    let (url, task, backup_calls) = start(backup, "").await;
    chain.rpc_urls = vec![url];
    let (result, primary) = execute(chain, accounts, "", 4_000_000, None).await;
    task.abort();
    assert!(result.is_err());
    for calls in [primary, backup_calls.lock().unwrap().clone()] {
        assert!(
            calls
                .iter()
                .filter(|q| q["method"] == "getMultipleAccounts")
                .count()
                > 1
        );
    }
}
#[tokio::test]
async fn rejected_shards_are_recorded_before_context_decode_and_wal_failure_never_falls_back() {
    use xone_solana_ingest::source_wal::{Recorder, SourceWal, WalLimits};
    let base = std::env::temp_dir().join(format!(
        "xone-shards-wal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    for (capacity, fault) in [(10, "slot"), (3, "")] {
        let path = base.join(capacity.to_string());
        let limits = WalLimits {
            max_response_bytes: 4_000_000,
            max_records: capacity,
        };
        let recorder = Recorder::new(SourceWal::open(&path, "solana:test", limits).unwrap());
        let (mut chain, accounts) = scope(16);
        let (url, task, backup) = start(accounts.clone(), "").await;
        chain.rpc_urls = vec![url];
        // The malformed-context attempt gets no usable fallback so its error remains visible.
        if fault == "slot" {
            chain.rpc_urls.clear();
        }
        let (result, _) = execute(chain, accounts, fault, 4_000_000, Some(&recorder)).await;
        task.abort();
        if capacity == 3 {
            assert_eq!(result.unwrap_err().0, "SOURCE_WAL_CAPACITY");
            assert!(backup.lock().unwrap().is_empty());
            assert_eq!(recorder.len().unwrap(), 3);
        } else {
            assert_eq!(result.unwrap_err().0, "ACCOUNT_SHARD_CONTEXT_MISMATCH");
            assert_eq!(recorder.len().unwrap(), 4);
            let record = recorder.read(4).unwrap();
            assert_eq!(record.method, "getMultipleAccounts");
            assert_eq!(
                serde_json::from_slice::<Value>(&record.response).unwrap()["result"]["context"]
                    ["slot"],
                101
            );
        }
        drop(recorder);
        let reopened = SourceWal::open(&path, "solana:test", limits).unwrap();
        assert!(reopened.status()["records"].as_u64().unwrap() > 0);
        drop(reopened);
    }
    std::fs::remove_dir_all(base).unwrap();
}

#[tokio::test]
async fn offline_replay_consumes_the_exact_successful_provider_reads() {
    use sha2::{Digest, Sha256};
    use xone_solana_ingest::{
        rpc::replay_baseline,
        source_wal::{Recorder, SourceWal, WalLimits},
    };

    for (count, batch_size) in [(1, None), (4, Some(10)), (16, None)] {
        let (mut chain, accounts) = scope(count);
        chain.solana_rpc_account_batch_size = batch_size;
        let (bad, bad_task, _) = start(accounts.clone(), "anchor").await;
        let fault = if batch_size.is_some() {
            "parallel-slot-once"
        } else {
            ""
        };
        let (good, good_task, calls) = start(accounts, fault).await;
        chain.rpc_urls = vec![bad, good.clone()];
        let path = std::env::temp_dir().join(format!(
            "xone-solana-baseline-replay-{}-{count}",
            std::process::id()
        ));
        let limits = WalLimits {
            max_response_bytes: 4_000_000,
            max_records: 80,
        };
        let recorder = Recorder::new(SourceWal::open(&path, &chain.key, limits).unwrap());
        let rpc = Rpc {
            http: reqwest::Client::new(),
            max_bytes: limits.max_response_bytes,
        };
        let online = rpc
            .current_baseline_recorded(&chain, Some(&recorder))
            .await
            .unwrap();
        let calls = calls.lock().unwrap().clone();
        if batch_size.is_some() {
            assert_eq!(online.reference.block.number_or_slot, 101);
            assert_eq!(online.reference.block.hash, key(73));
            assert_eq!(
                calls
                    .iter()
                    .filter(|call| call["method"] == "getGenesisHash")
                    .count(),
                2
            );
        }
        let start = calls
            .iter()
            .rposition(|call| call["method"] == "getGenesisHash")
            .unwrap();
        let expected_calls = calls.len() - start;
        drop(recorder);
        bad_task.abort();
        good_task.abort();
        let _ = bad_task.await;
        let _ = good_task.await;

        let files = || {
            std::fs::read_dir(&path)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    (
                        entry.file_name(),
                        Sha256::digest(std::fs::read(entry.path()).unwrap()),
                    )
                })
                .collect::<BTreeMap<_, _>>()
        };
        let before = files();
        let (offline, number, read) = replay_baseline(&path, &chain, limits, Some(1))
            .await
            .unwrap();
        assert_eq!(number, 1);
        assert_eq!(online, offline);
        assert_eq!(read.min_shard_slot, batch_size.map(|_| 101));
        assert_eq!(read.sequences.len(), expected_calls);
        assert_eq!(read.source_id, hex::encode(Sha256::digest(good.as_bytes())));
        let unique: BTreeSet<_> = read.sequences.iter().collect();
        assert!(
            unique.len() < expected_calls,
            "identical closing block still needs its own call"
        );
        assert_eq!(before, files(), "offline replay changed the source WAL");

        let head = path.join("SOURCE_HEAD");
        let original_marker: Value =
            serde_json::from_slice(&std::fs::read(&head).unwrap()).unwrap();
        let key = "baseline/00000000000000000001";
        let (original, original_meta): (Value, Value) = {
            let db = rocksdb::DB::open_default(&path).unwrap();
            (
                serde_json::from_slice(&db.get(key).unwrap().unwrap()).unwrap(),
                serde_json::from_slice(&db.get(b"meta").unwrap().unwrap()).unwrap(),
            )
        };
        let rewrite = |entry: Option<&Value>| {
            let mut marker = original_marker.clone();
            let mut meta = original_meta.clone();
            let db = rocksdb::DB::open_default(&path).unwrap();
            if let Some(entry) = entry {
                let raw = serde_json::to_vec(entry).unwrap();
                let index = json!({"count":1,"bytes":raw.len(),"last_hash":hex::encode(Sha256::digest(&raw))});
                marker["baseline_reads"] = index.clone();
                meta["baseline_reads"] = index;
                db.put(key, raw).unwrap();
            } else {
                db.delete(key).unwrap();
                marker.as_object_mut().unwrap().remove("baseline_reads");
                meta.as_object_mut().unwrap().remove("baseline_reads");
            }
            db.put(b"meta", serde_json::to_vec(&meta).unwrap()).unwrap();
            marker.as_object_mut().unwrap().remove("checksum");
            let sum = Sha256::digest(serde_json::to_vec(&marker).unwrap());
            marker["checksum"] = json!(hex::encode(sum));
            std::fs::write(&head, serde_json::to_vec(&marker).unwrap()).unwrap();
        };
        for (fault, expected) in [
            ("other-provider", "SOURCE_WAL_REPLAY_REQUEST_MISMATCH"),
            ("reordered", "SOURCE_WAL_REPLAY_REQUEST_MISMATCH"),
            ("missing-close", "SOURCE_WAL_REPLAY_INCOMPLETE"),
            ("extra-close", "SOURCE_WAL_REPLAY_MISMATCH"),
            ("changed-result", "SOURCE_WAL_REPLAY_MISMATCH"),
            ("legacy", "SOURCE_WAL_BASELINE_READ_MISSING"),
        ] {
            let mut entry = original.clone();
            let seq = entry["read"]["sequences"].as_array_mut().unwrap();
            match fault {
                "other-provider" => seq[0] = json!(1),
                "reordered" => seq.swap(0, 1),
                "missing-close" => {
                    seq.pop();
                }
                "extra-close" => seq.push(seq.last().unwrap().clone()),
                "changed-result" => entry["read"]["snapshot_sha256"] = json!("f".repeat(64)),
                "legacy" => {}
                _ => unreachable!(),
            }
            rewrite((fault != "legacy").then_some(&entry));
            assert_eq!(
                replay_baseline(&path, &chain, limits, None)
                    .await
                    .unwrap_err()
                    .0,
                expected,
                "{fault}"
            );
        }
        rewrite(Some(&original));
        chain.rpc_urls.remove(1);
        assert_eq!(
            replay_baseline(&path, &chain, limits, None)
                .await
                .unwrap_err()
                .0,
            "SOURCE_WAL_REPLAY_PROVIDER"
        );
        std::fs::remove_dir_all(path).unwrap();
    }
}
