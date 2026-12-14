//! Synthetic Coreth account leaves attached to the settling header. Only the
//! executing block supplies the account RPC selector, even when SAE is active.
use super::{
    bytes, commit, hex_num, list, mined, number, request, serve, Api, Archive, Case, Observation,
    Scenario,
};
use alloy_primitives::keccak256;
use alloy_rlp::Encodable;
use alloy_trie::{proof::ProofRetainer, HashBuilder, Nibbles};
use serde_json::{json, Value};
use std::{fs, path::Path, sync::Arc};

#[path = "lfj_receipt_tokens.rs"]
mod tokens;

pub(super) struct Evidence {
    accounts: Value,
    prior: Value,
    next: Value,
    later: Value,
    fork: Value,
    broken: Value,
}

impl Evidence {
    pub(super) fn account(&self, obs: &Observation, s: Scenario, args: &Value) -> Value {
        assert_eq!(
            args[2],
            json!({"blockHash":obs.block["hash"],"requireCanonical":true})
        );
        let mut account = self.accounts[args[0].as_str().unwrap()].clone();
        assert!(account.is_object());
        if obs.approval.is_some() {
            account["storageProof"]
                .as_array_mut()
                .unwrap()
                .retain(|p| args[1].as_array().unwrap().contains(&p["key"]));
        }
        tokens::select(&mut account, args, s, &obs.accounts.allowance);
        if s == Scenario::AlteredProof && args[0] == obs.receipt["from"] {
            account["accountProof"][0] = json!("0xc0");
        }
        account
    }

    pub(super) fn tip(&self, s: Scenario) -> Value {
        if s == Scenario::FarFinality {
            let mut tip = self.next.clone();
            tip["number"] = hex_num(number(&tip["number"]) + 64);
            commit(&mut tip);
            return tip;
        }
        match s {
            Scenario::ShortFinality => &self.prior,
            Scenario::LongerFinality => &self.later,
            Scenario::ForkFinality => &self.fork,
            Scenario::BrokenLink => &self.broken,
            _ => &self.next,
        }
        .clone()
    }

    pub(super) fn header(&self, s: Scenario, height: &Value) -> Value {
        let tip = self.tip(s);
        if height == &tip["number"] {
            return tip;
        }
        if height == &self.prior["number"] {
            return self.prior.clone();
        }
        assert_eq!(height, &self.next["number"]);
        self.next.clone()
    }
}

fn successor(block: &Value) -> Value {
    let mut next = block.clone();
    let time = number(&next["timestamp"]) + 1;
    next["timestamp"] = hex_num(time);
    next["number"] = hex_num(number(&block["number"]) + 1);
    next["parentHash"] = block["hash"].clone();
    if !block["timestampMilliseconds"].is_null() {
        next["timestampMilliseconds"] = hex_num(time * 1000);
    }
    next["gasUsed"] = hex_num(0);
    next["transactions"] = json!([]);
    next["transactionsRoot"] = json!(super::root(&[]));
    next["receiptsRoot"] = next["transactionsRoot"].clone();
    next["logsBloom"] = json!(format!("0x{}", "00".repeat(256)));
    commit(&mut next);
    next
}

pub(super) fn attach(obs: &mut Observation, archive: &Archive, row: &Value, s: Scenario) {
    let r = &obs.receipt;
    let native = row["before"]["native"]
        .as_str()
        .unwrap()
        .parse::<u128>()
        .unwrap()
        - u128::from(number(&r["gasUsed"])) * u128::from(number(&r["effectiveGasPrice"]));
    let caller = r["from"].as_str().unwrap();
    // An approve transaction targets the token, not the spender.
    let executor = obs.accounts.allowance["spender"].as_str().unwrap();
    let empty = keccak256([0x80u8]);
    let code = if s == Scenario::WrongExecutorLeaf {
        keccak256([1u8])
    } else {
        keccak256(bytes(&obs.code))
    };
    let mut accounts = json!({});
    let mut leaves = Vec::new();
    let contracts = tokens::contracts(archive, &obs.accounts.tokens, &obs.accounts.allowance, s);
    let base = [
        (
            caller,
            if obs.approval.is_some() && obs.previous.is_none() {
                9u64
            } else {
                10u64
            },
            native + u128::from(s == Scenario::WrongPayerLeaf),
            keccak256([]),
            true,
            empty,
            json!([]),
        ),
        (executor, 1, 0, code, false, empty, json!([])),
    ];
    for (owner, nonce, balance, digest, held, storage, slots) in base.into_iter().chain(
        contracts
            .into_iter()
            .map(|c| (c.owner, 1, 0, c.code, false, c.root, c.proofs)),
    ) {
        let mut fields = Vec::new();
        nonce.encode(&mut fields);
        balance.encode(&mut fields);
        storage.as_slice().encode(&mut fields);
        digest.as_slice().encode(&mut fields);
        if s != Scenario::EthereumLeaf {
            held.encode(&mut fields);
        }
        let path = Nibbles::unpack(&keccak256(hex::decode(&owner[2..]).unwrap()));
        leaves.push((path, owner, list(fields)));
        accounts[owner] = json!({"address":owner,"nonce":hex_num(nonce),"balance":format!("0x{balance:x}"),
            "storageHash":format!("{storage:#x}"),"codeHash":format!("{digest:#x}"),"storageProof":slots});
    }
    leaves.sort_by_key(|(key, _, _)| *key);
    let paths: Vec<_> = leaves.iter().map(|(path, _, _)| *path).collect();
    let mut trie = HashBuilder::default().with_proof_retainer(ProofRetainer::new(paths));
    for (key, _, value) in &leaves {
        trie.add_leaf(*key, value);
    }
    let root = trie.root();
    let nodes = trie.take_proof_nodes();
    for (key, owner, _) in leaves {
        let proof: Vec<_> = nodes
            .matching_nodes_sorted(&key)
            .into_iter()
            .map(|(_, node)| format!("0x{}", hex::encode(node)))
            .collect();
        accounts[owner]["accountProof"] = json!(proof);
    }
    let prior = if obs.child.is_some() {
        obs.block.clone()
    } else {
        archive.header.clone()
    };
    let anchor = obs.child.as_mut().unwrap_or(&mut obs.block);
    anchor["stateRoot"] = json!(format!("{root:#x}"));
    commit(anchor);
    let next = successor(anchor);
    let later = successor(&next);
    let mut fork = next.clone();
    fork["stateRoot"] = json!(format!("0x{}", "cd".repeat(32)));
    commit(&mut fork);
    let mut broken = next.clone();
    broken["parentHash"] = prior["hash"].clone();
    commit(&mut broken);
    let hash = &obs.block["hash"];
    for receipt in
        std::iter::once(&mut obs.receipt).chain(obs.previous.iter_mut().map(|p| &mut p.0))
    {
        receipt["blockHash"] = hash.clone();
        for log in receipt["logs"].as_array_mut().unwrap() {
            log["blockHash"] = hash.clone();
        }
    }
    obs.evidence = Some(Evidence {
        accounts,
        prior,
        next,
        later,
        fork,
        broken,
    });
}

pub(super) async fn query(
    api: &Api,
    obs: Arc<Observation>,
    modes: [Scenario; 2],
    body: Value,
    path: Option<&Path>,
) -> (u16, Value) {
    let node = serve(obs.clone(), modes[0]).await;
    let witness = serve(obs.clone(), modes[1]).await;
    let mut cfg = (*api.config).clone();
    if let Some(path) = path {
        cfg.config.api.transaction_receipt_journal = path.to_str().unwrap().into();
    }
    let mut fresh = Api::new(cfg).unwrap();
    let cfg = &mut Arc::make_mut(&mut fresh.config).config;
    cfg.chains[0].rpc_urls = vec![node.url.clone()];
    cfg.chains[0].genesis_hash = format!("0x{}", "ab".repeat(32));
    cfg.api.lfj_receipt_witness_rpc = witness.url.clone();
    request(&fresh, &body, &fresh.config.token, &obs.raw).await
}

fn verify(obs: &Observation, value: &Value, later: bool) {
    verify_finality(obs, value, later);
    verify_proof(obs, value);
    verify_tokens(obs, value);
}

fn verify_tokens(obs: &Observation, value: &Value) {
    let proof = &value["tokenProof"];
    for key in ["anchorHash", "blockHash", "stateRoot"] {
        assert_eq!(proof[key], value["stateProof"][key], "{key}");
    }
    let mut expected = json!({});
    for (token, owners) in obs.accounts.tokens.as_object().unwrap() {
        for (owner, point) in owners.as_object().unwrap() {
            expected[token][owner] = point["after"].clone();
        }
    }
    assert_eq!(proof["tokens"], expected);
}

fn verify_finality(obs: &Observation, value: &Value, later: bool) {
    let e = obs.evidence.as_ref().unwrap();
    let common = if later { &e.later } else { &e.next };
    let anchor = obs.child.as_ref().unwrap_or(&obs.block);
    assert_eq!(value["finalized"], false);
    assert_eq!(value["verified"], false);
    assert_eq!(value["witness"]["matched"], true);
    assert_eq!(value["finality"]["finalizedTagCoversAnchor"], true);
    assert_eq!(value["finality"]["commonHash"], common["hash"]);
    assert_eq!(value["finality"]["commonNumber"], common["number"]);
    assert_eq!(value["finality"]["anchorHash"], anchor["hash"]);
    assert_eq!(value["finality"]["anchorNumber"], anchor["number"]);
}

fn verify_proof(obs: &Observation, value: &Value) {
    let anchor = obs.child.as_ref().unwrap_or(&obs.block);
    obs.accounts.verify(value);
    let state = &value["stateProof"];
    assert_eq!(state["stateRoot"], anchor["stateRoot"]);
    assert_eq!(state["anchorHash"], anchor["hash"]);
    assert_eq!(state["blockHash"], obs.block["hash"]);
    assert_eq!(state["payer"], obs.receipt["from"]);
    assert_eq!(state["executor"], obs.receipt["to"]);
    assert_eq!(state["nonceAfter"], 10);
    assert_eq!(
        state["payerNativeAfter"],
        value["settlement"]["balances"]["payerNativeAfter"]
    );
    assert_eq!(
        state["executorCodeHash"],
        format!("{:#x}", keccak256(bytes(&obs.code)))
    );
}

async fn independent_checks(api: &Api, obs: &Arc<Observation>, binding: &Value) {
    use Scenario::*;
    // Supply invalid evidence for the unused check, then reverse the faults
    // to ensure an explicit false on restart cannot weaken a saved check.
    for (option, unused, required) in [
        ("checkStateProof", AlteredStorageNode, AlteredProof),
        ("checkTokenProof", ShortFinality, AlteredStorageNode),
        ("checkFinality", AlteredProof, ShortFinality),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lfj");
        let mut initial = json!({"transactionHash":obs.receipt["transactionHash"],"binding":binding,"persist":true});
        initial[option] = json!(true);
        let resume = json!({
            "transactionHash":obs.receipt["transactionHash"], "bindingHash":binding["binding_hash"],
            "persist":true, "checkTokenProof":false, "checkStateProof":false, "checkBalances":false,
            "checkFinality":false, "checkWitness":false
        });
        let proof = option != "checkFinality";
        let tokens = option == "checkTokenProof";
        for (request, recovered) in [(initial, false), (resume.clone(), true)] {
            let (status, result) = query(api, obs.clone(), [unused; 2], request, Some(&path)).await;
            assert_eq!(status, 200, "{option} {}", result["error"]);
            assert_eq!(result["status"], "SUCCESS");
            let journal = &result["journal"];
            assert_eq!(journal["revision"], 1);
            assert_eq!(journal["recovered"], recovered);
            assert_eq!(journal["checkTokenProof"], tokens);
            assert!(journal.get("checkAllowance").is_none());
            if tokens {
                verify_tokens(obs, &result);
            } else {
                assert!(result.get("tokenProof").is_none());
            }
            assert_eq!(journal["checkStateProof"], proof);
            assert_eq!(journal["checkBalances"], proof);
            assert_eq!(journal["checkFinality"], !proof);
            assert_eq!(journal["checkWitness"], !proof);
            if proof {
                verify_proof(obs, &result);
                assert!(result.get("finality").is_none());
                assert!(result.get("witness").is_none());
            } else {
                verify_finality(obs, &result, false);
                assert!(result.get("stateProof").is_none());
                assert_eq!(result["balancesVerified"], false);
                assert!(result["settlement"].get("balances").is_none());
            }
        }
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(saved.lines().count(), 1);
        let (status, result) = query(api, obs.clone(), [required; 2], resume, Some(&path)).await;
        assert_eq!(status, 422, "{option} {}", result["error"]);
        assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH");
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    }
}

pub(super) async fn check_archived(api: &Api, archive: &Archive, case: &Case, pair: &Value) {
    use Scenario::*;
    let build = |row: &Value| {
        let mut obs = mined(archive, case, row, Archived, None);
        attach(&mut obs, archive, row, Found);
        Arc::new(obs)
    };
    let body = json!({
        "transactionHash":pair["success"]["receipt"]["transactionHash"],
        "binding":case.latest["binding"], "checkFinality":true,
        "checkTokenProof":true, "checkAllowance":true
    });
    for outcome in ["success", "revert"] {
        let obs = build(&pair[outcome]);
        let (status, result) = query(api, obs.clone(), [Found; 2], body.clone(), None).await;
        assert_eq!(status, 200, "archived {outcome} {}", result["error"]);
        assert_eq!(result["transactionHash"], body["transactionHash"]);
        super::verify_settlement(&obs, case, &result, Archived);
        verify(&obs, &result, false);
        obs.accounts.verify_allowance(&result);
    }
    // Recommit the altered amount so the receipt root still authenticates:
    // the event stream itself must disagree with the signed fill.
    let mut changed = pair["success"].clone();
    let transfer = format!("{:#x}", keccak256(b"Transfer(address,address,uint256)"));
    let log = changed["receipt"]["logs"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|log| log["topics"][0] == transfer)
        .unwrap();
    let mut amount = bytes(&log["data"]);
    amount[31] ^= 1;
    log["data"] = json!(format!("0x{}", hex::encode(amount)));
    let (status, result) = query(api, build(&changed), [Found; 2], body, None).await;
    assert_eq!(status, 422);
    assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH");
    assert!(result["settlement"].is_null());
}

pub(super) async fn check(api: &Api, archive: &Archive, cases: &[Case], rows: &[Value]) {
    use Scenario::*;
    let case = &cases[0];
    let sample = &rows[0]["success"];
    let body = |obs: &Observation| json!({"transactionHash":obs.receipt["transactionHash"],"binding":case.latest["binding"]});
    let build = |s: Scenario, row: &Value| {
        let suffix = (s == Followed).then_some((&cases[1], &rows[1]["revert"]));
        let mut obs = mined(archive, case, row, s, suffix);
        attach(&mut obs, archive, row, s);
        obs
    };
    for s in [
        AlteredProof,
        WrongPayerLeaf,
        WrongExecutorLeaf,
        EthereumLeaf,
        Followed,
    ] {
        let obs = Arc::new(build(s, sample));
        let mut b = body(&obs);
        b["checkStateProof"] = json!(true);
        let (status, result) = query(api, obs, [s, s], b, None).await;
        assert_eq!(status, 422, "{s:?} {}", result["error"]);
        assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH", "{s:?}");
    }
    let obs = Arc::new(build(Found, sample));
    independent_checks(api, &obs, &case.latest["binding"]).await;
    // Commit the wrong remaining allowance under an otherwise valid root.
    // Balance-only proofs still succeed at this root.
    let bad = Arc::new(build(WrongAllowanceLeaf, sample));
    let mut b = body(&bad);
    b["checkTokenProof"] = json!(true);
    let (status, result) = query(api, bad.clone(), [Found; 2], b.clone(), None).await;
    assert_eq!(status, 200, "{}", result["error"]);
    verify_tokens(&bad, &result);
    assert!(result["tokenProof"].get("allowance").is_none());
    assert!(result["settlement"]["balances"].get("allowance").is_none());
    b["checkAllowance"] = json!(true);
    let (status, result) = query(api, bad, [Found; 2], b, None).await;
    assert_eq!(status, 422);
    assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH");
    // Set the same bit in every USDC word while leaving balanceOf unchanged.
    // The two archived implementations interpret it differently.
    let high = Arc::new(build(UsdcHighBit, sample));
    let mut b = body(&high);
    b["checkTokenProof"] = json!(true);
    let (status, result) = query(api, high.clone(), [UsdcHighBit; 2], b, None).await;
    match archive.implementation.as_str() {
        "0x30dfe0469803bce76f8f62ac24b18d33d3d6ffe6" => {
            assert_eq!(status, 200, "{}", result["error"]);
            verify_proof(&high, &result);
            verify_tokens(&high, &result);
        }
        "0xa3fa3d254bf6af295b5b22cc6730b04144314890" => {
            assert_eq!(status, 422, "{}", result["error"]);
            assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH");
        }
        other => panic!("unrecognized USDC implementation {other}"),
    }
    for s in [
        WrongTokenLeaf,
        WrongProxyPointer,
        WrongImplementationCode,
        WrongTokenCode,
        AlteredStorageNode,
        AlteredStorageValue,
        DuplicateStorageSlot,
        MissingStorageSlot,
        WrongStorageKey,
    ] {
        let obs = Arc::new(build(s, sample));
        let mut b = body(&obs);
        b["checkTokenProof"] = json!(true);
        let (status, result) = query(api, obs, [s; 2], b, None).await;
        assert_eq!(status, 422, "{s:?} {}", result["error"]);
        assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH", "{s:?}");
    }
    for (case, row) in cases.iter().zip(rows) {
        for outcome in ["success", "revert"] {
            let mut branch = mined(archive, case, &row[outcome], Found, None);
            attach(&mut branch, archive, &row[outcome], Found);
            let branch = Arc::new(branch);
            let b = json!({"transactionHash":branch.receipt["transactionHash"],
                "binding":case.latest["binding"], "checkTokenProof":true, "checkAllowance":true});
            let (status, result) = query(api, branch.clone(), [Found; 2], b, None).await;
            assert_eq!(status, 200, "{outcome} {}", result["error"]);
            verify_proof(&branch, &result);
            verify_tokens(&branch, &result);
            branch.accounts.verify_allowance(&result);
        }
    }
    println!("LFJ allowance proofs: {} success/revert pairs and a valid trie with wrong allowance checked", cases.len());
    if obs.child.is_some() {
        // Query the first execution in a multi-block window. Even a valid
        // account path at its terminal root cannot certify an earlier state.
        let mut head = build(Found, sample);
        let mut last = mined(archive, &cases[1], &rows[1]["success"], Found, None);
        super::delayed(&mut last, build(Found, sample), Delayed);
        let first = last.window.take().unwrap();
        head.block = first.start;
        head.receipt = first.receipt;
        head.window = Some(super::Window {
            start: last.block,
            receipt: last.receipt,
            raw: last.raw,
            waiting: first.waiting,
        });
        let mut anchor = last.child.unwrap();
        anchor["stateRoot"] = head.child.take().unwrap()["stateRoot"].clone();
        commit(&mut anchor);
        head.child = Some(anchor);
        let head = Arc::new(head);
        let mut b = body(&head);
        b["checkBalances"] = json!(true);
        let (status, result) = query(api, head.clone(), [Found; 2], b.clone(), None).await;
        assert_eq!(status, 200, "{}", result["error"]);
        assert_ne!(
            result["receiptCommitment"]["windowEnd"],
            head.block["number"]
        );
        b["checkStateProof"] = json!(true);
        let (status, result) = query(api, head, [Found; 2], b, None).await;
        assert_eq!(status, 422);
        assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH");
    }
    for s in [ShortFinality, BrokenLink, ForkFinality, FarFinality] {
        let mut b = body(&obs);
        b["checkFinality"] = json!(true);
        let (status, result) = query(api, obs.clone(), [Found, s], b, None).await;
        assert_eq!(status, 422, "{s:?} {}", result["error"]);
        assert_eq!(
            result["error"],
            if s == ForkFinality {
                "EVM_NODE_RECEIPT_WITNESS_MISMATCH"
            } else if s == FarFinality {
                "EVM_NODE_RECEIPT_BODY_LIMIT"
            } else {
                "EVM_NODE_RECEIPT_MISMATCH"
            },
            "{s:?}"
        );
    }
    let reverted = Arc::new(build(Found, &rows[0]["revert"]));
    let mut b = body(&reverted);
    b["checkTokenProof"] = json!(true);
    b["checkFinality"] = json!(true);
    let (status, result) = query(api, reverted.clone(), [Found, LongerFinality], b, None).await;
    assert_eq!(status, 200, "{}", result["error"]);
    assert_eq!(result["status"], "REVERTED");
    verify(&reverted, &result, false);

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lfj");
    let mut b = body(&obs);
    b["persist"] = json!(true);
    let (status, result) = query(api, obs.clone(), [Found; 2], b, Some(&path)).await;
    assert_eq!(status, 200, "{}", result["error"]);
    assert_eq!(result["journal"]["revision"], 1);
    let resume = json!({"transactionHash":obs.receipt["transactionHash"],"bindingHash":case.latest["binding"]["binding_hash"],"persist":true});
    let mut upgrade = resume.clone();
    upgrade["checkTokenProof"] = json!(true);
    upgrade["checkFinality"] = json!(true);
    for (request, modes) in [
        (upgrade, [Found, LongerFinality]),
        (resume.clone(), [LongerFinality; 2]),
    ] {
        let (status, result) = query(api, obs.clone(), modes, request, Some(&path)).await;
        assert_eq!(status, 200, "{modes:?} {}", result["error"]);
        assert_eq!(result["status"], "SUCCESS");
        verify(&obs, &result, modes[0] == LongerFinality);
        for key in [
            "checkTokenProof",
            "checkStateProof",
            "checkFinality",
            "checkBalances",
            "checkWitness",
            "recovered",
        ] {
            assert_eq!(result["journal"][key], true, "{key}");
        }
        assert_eq!(result["journal"]["revision"], 2);
    }
    let saved = fs::read_to_string(&path).unwrap();
    assert_eq!(saved.lines().count(), 2);
    assert!(!saved.contains(&obs.raw[obs.raw.len() - 48..]));
    assert!(!saved.contains("accountProof"));
    assert!(!saved.contains("storageProof"));
    for (branch, modes, expected) in [
        (obs.clone(), [Found, AlteredStorageNode], 422),
        (obs.clone(), [AlteredProof; 2], 422),
        (obs.clone(), [ShortFinality; 2], 422),
        (obs.clone(), [ForkFinality; 2], 409),
        (reverted, [Found; 2], 409),
    ] {
        let (status, result) = query(api, branch, modes, resume.clone(), Some(&path)).await;
        assert_eq!(status, expected, "{modes:?} {}", result["error"]);
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);
    }
    println!("LFJ proofs: Coreth accounts and token storage for {} success/revert pairs, dual finalized ancestry, journal upgrade and restart, wrong leaves, proxy, fork, gaps and replacement rejected",cases.len());
}
