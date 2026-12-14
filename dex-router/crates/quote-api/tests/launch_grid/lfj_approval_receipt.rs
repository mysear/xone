//! Real type-2 signatures, controlled ERC-20 events and post-block allowance
//! proofs. The approval uses nonce 8, before the same ephemeral owner's swap.
use super::super::rpc::{GENESIS, SLOT, USDT_IMPL, USDT_SLOT};
use super::{
    bytes, hex_num, mined, number, post_receipt, proofs, serve, Api, Archive, Case, Observation,
    Scenario, TENANT, USDC, USDT,
};
use alloy_primitives::keccak256;
use serde_json::{json, Value};
use std::{fs, path::PathBuf, sync::Arc};

const ENDPOINT: &str = "/v1/transactions/lfj/approval-receipt";

pub(super) struct Contracts {
    code: Arc<Value>,
    implementation: String,
}

fn word(v: &Value) -> String {
    format!("{:0>64}", &v.as_str().unwrap()[2..])
}

impl Contracts {
    pub(super) fn respond(&self, obs: &Observation, s: Scenario, method: &str, p: &Value) -> Value {
        let a = &obs.accounts.allowance;
        let pin = json!({"blockHash":obs.block["hash"],"requireCanonical":true});
        assert_eq!(p.as_array().unwrap().last(), Some(&pin));
        match method {
            "eth_getCode" => {
                let address = p[0].as_str().unwrap();
                let actual = &self.code[address];
                assert!(actual.is_string());
                if (s == Scenario::WrongCode && p[0] == a["spender"])
                    || (s == Scenario::WrongTokenCode && p[0] == a["token"])
                {
                    return json!("0x01");
                }
                actual.clone()
            }
            "eth_getStorageAt" => {
                assert_eq!(p[0], a["token"]);
                let (slot, address) = match p[0].as_str().unwrap() {
                    USDC => (SLOT, self.implementation.as_str()),
                    USDT => (USDT_SLOT, USDT_IMPL),
                    _ => panic!("unexpected proxy"),
                };
                assert_eq!(p[1], slot);
                let value = if s == Scenario::WrongProxyPointer {
                    "01"
                } else {
                    &address[2..]
                };
                json!(format!("0x{value:0>64}"))
            }
            "eth_call" => {
                assert_eq!(p[0]["from"], a["owner"]);
                assert_eq!(p[0]["to"], a["token"]);
                assert_eq!(
                    p[0]["data"],
                    format!("0xdd62ed3e{}{}", word(&a["owner"]), word(&a["spender"]))
                );
                let after = a["after"].as_str().unwrap().parse::<u128>().unwrap()
                    + u128::from(s == Scenario::BadAllowance);
                json!(format!("0x{after:064x}"))
            }
            _ => unreachable!(),
        }
    }
}

fn observation(
    archive: &Archive,
    swap: &Case,
    sample: &Value,
    reset: bool,
    reverted: bool,
    fault: Scenario,
) -> (Observation, Value) {
    let a = &swap.latest["callerApproval"];
    let partial = matches!(fault, Scenario::Followed | Scenario::BadAllowance);
    let amount = if reset {
        0
    } else {
        a["requiredInput"]
            .as_str()
            .unwrap()
            .parse::<u128>()
            .unwrap()
            + u128::from(partial)
    };
    let wire = &swap.approvals[if partial { 2 } else { usize::from(reset) }];
    let hash = format!("{:#x}", keccak256(bytes(&json!(wire))));
    let body = json!({"transactionHash":hash,"owner":a["owner"],"token":a["token"],
        "spender":a["spender"],"amount":amount.to_string(),
        "executionAdapterVersion":swap.latest["executionAdapterVersion"],
        "checkWitness":true, "checkFinality":true, "checkTokenProof":true});
    let case = Case {
        latest: swap.latest.clone(),
        signed_transaction: wire.clone(),
        approvals: Default::default(),
    };
    let mut row = sample.clone();
    let logged = amount + u128::from(fault == Scenario::WrongTransfer);
    let event = json!({"address":a["token"],"topics":[
        format!("{:#x}",keccak256(b"Approval(address,address,uint256)")),
        format!("0x{}",word(&a["owner"])),format!("0x{}",word(&a["spender"]))],
        "data":format!("0x{logged:064x}")});
    let logs = if reverted { vec![] } else { vec![event] };
    row["receipt"] = json!({"type":"0x2","transactionHash":hash,"from":a["owner"],"to":a["token"],
        "transactionIndex":"0x0","contractAddress":null,"status":hex_num(u64::from(!reverted)),
        "gasUsed":hex_num(48000),"cumulativeGasUsed":hex_num(48000),"logs":logs});
    // Recommit the archived successful swap behind its preceding approval.
    // Some contracts also log the remaining allowance during transferFrom.
    let later = (fault == Scenario::Followed).then(|| {
        let mut later = sample.clone();
        let topic = format!("{:#x}", keccak256(b"Approval(address,address,uint256)"));
        for log in later["receipt"]["logs"].as_array_mut().unwrap() {
            if log["address"] == a["token"] && log["topics"][0] == topic {
                log["data"] = json!(format!("0x{:064x}", 1));
            }
        }
        later
    });
    let mut obs = mined(
        archive,
        &case,
        &row,
        Scenario::Archived,
        later.as_ref().map(|r| (swap, r)),
    );
    obs.approval = Some(Contracts {
        code: archive.code.clone(),
        implementation: archive.implementation.clone(),
    });
    obs.code = archive.code[a["spender"].as_str().unwrap()].clone();
    obs.accounts.allowance["after"] = json!(if partial {
        "1".to_owned()
    } else if reverted {
        "0".to_owned()
    } else {
        amount.to_string()
    });
    proofs::attach(&mut obs, archive, &row, fault);
    (obs, body)
}

async fn query(api: &Api, obs: &Arc<Observation>, body: &Value, s: Scenario) -> (u16, Value) {
    let node = serve(obs.clone(), s).await;
    let peer = serve(
        obs.clone(),
        if s == Scenario::Disagree {
            Scenario::Absent
        } else {
            Scenario::Found
        },
    )
    .await;
    let mut fresh = Api::new((*api.config).clone()).unwrap();
    let cfg = &mut Arc::make_mut(&mut fresh.config).config;
    cfg.chains[0].rpc_urls = vec![node.url.clone()];
    cfg.chains[0].genesis_hash = GENESIS.to_owned();
    cfg.api.lfj_receipt_witness_rpc = peer.url.clone();
    let token = if s == Scenario::Observer {
        TENANT
    } else {
        &fresh.config.token
    };
    post_receipt(&fresh, body, token, &obs.raw, ENDPOINT).await
}

fn export(index: usize, label: &str, body: &Value, response: &Value) {
    if let Some(dir) = std::env::var_os("XONE_LFJ_APPROVAL_RECEIPT_DIR") {
        let dir = PathBuf::from(dir);
        fs::create_dir_all(&dir).unwrap();
        let route = if body["executionAdapterVersion"] == "xone-lfj-single/1" {
            "single"
        } else {
            "mixed"
        };
        let file = dir.join(format!("{route}-{index}-{label}.json"));
        serde_json::to_writer(
            fs::File::create_new(file).unwrap(),
            &json!({"request":body,"response":response}),
        )
        .unwrap();
    }
}

pub(super) async fn check(api: &Api, archive: &Archive, cases: &[Case], rows: &[Value]) {
    use Scenario::*;
    assert!(!cases.is_empty() && cases.len() == rows.len());
    for (i, (swap, row)) in cases.iter().zip(rows).enumerate() {
        let sample = &row["success"];
        let archived = &row["archived"]["success"];
        let (pair, request) = observation(archive, swap, archived, false, false, Followed);
        let (status, result) = query(api, &Arc::new(pair), &request, Found).await;
        assert_eq!(status, 200, "partial spend: {}", result["error"]);
        assert_eq!(result["status"], "SUCCESS");
        assert_eq!(result["amount"], request["amount"]);
        assert_ne!(result["amount"], "1");
        assert_eq!(result["settlement"]["allowanceAfter"], "1");
        assert_eq!(result["tokenProof"]["allowanceAfter"], "1");
        // The same signed approval and final state are inconsistent if no
        // later transaction could have spent the difference.
        let (last, same) = observation(archive, swap, archived, false, false, BadAllowance);
        assert_eq!(same, request);
        assert_eq!(query(api, &Arc::new(last), &request, Found).await.0, 422);
        for (label, reset, reverted) in [
            ("approve", false, false),
            ("reset", true, false),
            ("revert", false, true),
        ] {
            let (obs, body) = observation(archive, swap, sample, reset, reverted, Found);
            let obs = Arc::new(obs);
            let (code, value) = query(api, &obs, &body, Found).await;
            assert_eq!(code, 200, "{label}: {}", value["error"]);
            for field in [
                "transactionHash",
                "token",
                "owner",
                "spender",
                "amount",
                "executionAdapterVersion",
            ] {
                assert_eq!(value[field], body[field], "{field}");
            }
            for field in ["submitted", "broadcast", "verified", "finalized"] {
                assert_eq!(value[field], false, "{field}");
            }
            assert_eq!(
                value["status"],
                if reverted { "REVERTED" } else { "SUCCESS" }
            );
            assert_eq!(value["blockHash"], obs.block["hash"]);
            let anchor = obs.child.as_ref().unwrap_or(&obs.block);
            assert_eq!(value["receiptCommitment"]["anchorHash"], anchor["hash"]);
            assert_eq!(value["tokenProof"]["stateRoot"], anchor["stateRoot"]);
            assert_eq!(
                value["tokenProof"]["allowanceAfter"],
                obs.accounts.allowance["after"]
            );
            assert_eq!(
                value["settlement"]["allowanceAfter"],
                obs.accounts.allowance["after"]
            );
            assert_eq!(value["settlement"]["nonce"], "8");
            assert_eq!(value["settlement"]["gasUsed"], "48000");
            let price = number(&obs.receipt["effectiveGasPrice"]);
            assert_eq!(value["settlement"]["effectiveGasPrice"], price.to_string());
            assert_eq!(value["settlement"]["fee"], (48000 * price).to_string());
            assert_eq!(value["witness"]["matched"], true);
            assert_eq!(value["finality"]["finalizedTagCoversAnchor"], true);
            export(i, label, &body, &value);
            if reset || reverted {
                continue;
            }
            let mut basic = body.clone();
            for flag in ["checkWitness", "checkFinality", "checkTokenProof"] {
                basic[flag] = json!(false);
            }
            let (status, missing) = query(api, &obs, &basic, Absent).await;
            assert_eq!(status, 200);
            assert_eq!(missing["status"], "NOT_OBSERVED");
            assert!(missing["settlement"].is_null());
            export(i, "absent", &basic, &missing);
            if body["token"] == USDC || body["token"] == USDT {
                assert_eq!(query(api, &obs, &basic, WrongProxyPointer).await.0, 422);
            }
            if i != 0 {
                continue;
            }
            assert_eq!(query(api, &obs, &basic, Observer).await.0, 403);
            assert_eq!(query(api, &obs, &basic, Found).await.0, 200);
            for s in [WrongCode, WrongTokenCode, WrongGenesis, BadAllowance] {
                assert_eq!(query(api, &obs, &basic, s).await.0, 422, "{s:?}");
            }
            let mut paired = basic.clone();
            paired["checkWitness"] = json!(true);
            assert_eq!(query(api, &obs, &paired, Disagree).await.0, 422);
            assert_eq!(query(api, &obs, &basic, Reorg).await.0, 409);
            for s in [WrongTransfer, WrongAllowanceLeaf] {
                let (bad, _) = observation(archive, swap, sample, false, false, s);
                assert_eq!(
                    query(api, &Arc::new(bad), &body, Found).await.0,
                    422,
                    "{s:?}"
                );
            }
            let mut changed = basic.clone();
            changed["amount"] = json!("0");
            assert_eq!(query(api, &obs, &changed, Found).await.0, 422);
            let mut bad = basic.clone();
            bad["amount"] = json!("01");
            assert_eq!(query(api, &obs, &bad, Found).await.0, 400);
        }
    }
    println!("LFJ approvals: {} grants, resets, reverts, absent receipts, same-block partial spends and last-call mismatch rejections, witnessed Coreth allowance proofs", cases.len());
}
