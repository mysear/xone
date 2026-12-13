//! One-shot loopback RPC with pinned archived bytecode. Funding and execution
//! responses are modeled; the separate Ganache pass checks the exact calls.
use super::{build, signed, signed_vm, Api, Arc, PathBuf, StatusCode, Value};
use axum::{routing::post, Json, Router};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{process::Command, sync::Mutex};

const SLOT: &str = "0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3";
const USDC: &str = "0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e";
const NATIVE: u64 = 1_000_000_000_000_000_000;

pub(super) struct Archive {
    header: Value,
    code: Arc<Value>,
    implementation: String,
}

pub(super) enum Order<'a> {
    Fixed(usize),
    Synthetic(&'a secp256k1::SecretKey, &'a mut Vec<signed_vm::Case>),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Case {
    Funding,
    Simulation,
    ShortBalance,
    ShortAllowance,
    ChangedBlock,
    ChangedLatestMillis,
    WrongImplementation,
    ChangedProxy,
    UnavailableGas,
    WrongOutput,
    LowNative,
    Latest,
    HeadDrift,
    Pending,
    PendingDrift,
    Expired,
    ShortReserve,
    LowFee,
    ShortLatestAllowance,
}

impl Case {
    fn latest(self) -> bool {
        use Case::*;
        matches!(
            self,
            Latest
                | HeadDrift
                | Pending
                | PendingDrift
                | Expired
                | ShortReserve
                | LowFee
                | ShortLatestAllowance
        )
    }
}

fn next_header(archive: &Value, expiry: Option<u64>) -> Value {
    let number = |key: &str| u64::from_str_radix(&archive[key].as_str().unwrap()[2..], 16).unwrap();
    let timestamp = expiry.unwrap_or_else(|| number("timestamp") + 2);
    json!({"number":format!("0x{:x}",number("number")+1),
        "hash":format!("0x{}","dd".repeat(32)),"parentHash":archive["hash"],
        "stateRoot":format!("0x{}","ee".repeat(32)),
        "timestamp":format!("0x{timestamp:x}"),"timestampMilliseconds":format!("0x{:x}",timestamp*1000),
        "baseFeePerGas":archive["baseFeePerGas"],"gasLimit":archive["gasLimit"]})
}

impl Archive {
    pub(super) fn read(target: &str, runtime: &str) -> Self {
        let catalog = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../../integration/test/source/deployment-catalog");
        let output = Command::new("tar").arg("-xOzf")
            .arg(catalog.join("evidence/avalanche-lfj-v21-101598757.tar.gz"))
            .arg("integration/test/source/deployment-catalog/evm-continuation-v2/avalanche-lfj-anchor.EbsiIkbo/prestate-evidence.json")
            .output().unwrap();
        assert!(output.status.success());
        assert_eq!(
            hex::encode(Sha256::digest(&output.stdout)),
            "1b7156ef3829ad71746d8a441971afda90842a9b1d11e3caabb758f75ad3aab9"
        );
        let archive: Value = serde_json::from_slice(&output.stdout).unwrap();
        let mut code = json!({(target):runtime});
        let deployments = archive["deployments"].as_array().unwrap();
        for d in deployments {
            code[d["address"].as_str().unwrap()] = d["code"].clone();
        }
        let proxy = deployments.iter().find(|d| d["address"] == USDC).unwrap();
        let slot = proxy["proof"]["storageProof"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["key"] == SLOT)
            .unwrap();
        let implementation = slot["value"].as_str().unwrap().to_owned();
        assert!(code[&implementation].is_string());
        Self {
            header: archive["block"].clone(),
            code: Arc::new(code),
            implementation,
        }
    }

    pub(super) async fn verify(
        &self,
        api: &Api,
        req: &Value,
        q: &Value,
        template: &Value,
        mut order: Order<'_>,
    ) -> Value {
        use Case::*;
        let simulation = json!({"checkLfjSimulation":true});
        if matches!(order, Order::Fixed(0)) {
            for extra in ["checkLfjFunding", "checkBaseSimulation"] {
                let error = build(
                    api,
                    q,
                    json!({"checkLfjSimulation":true,(extra):true}),
                    StatusCode::BAD_REQUEST,
                )
                .await;
                assert_eq!(error["error"], "INVALID_BUILD_REQUEST");
            }
            let error = build(api, q, simulation.clone(), StatusCode::UNPROCESSABLE_ENTITY).await;
            assert_eq!(error["error"], "PREPARATION_RPC_NOT_CONFIGURED");
        }
        let tx = &template["transaction"];
        let target = tx["to"].as_str().unwrap();
        let caller = req["caller"].as_str().unwrap();
        let token = req["sellToken"].as_str().unwrap();
        let call =
            json!({"from":caller,"to":target,"value":"0x0","data":tx["data"],"gas":"0x4c4b40"});
        let owner = format!("{:0>64}", &caller[2..]);
        let auth = format!("0xdd62ed3e{owner}{:0>64}", &target[2..]);
        let balance_of = format!("0x70a08231{owner}");
        let required = q["consumedIn"].as_str().unwrap().parse::<u128>().unwrap();
        let output = q["grossBuyAmount"]
            .as_str()
            .unwrap()
            .parse::<u128>()
            .unwrap();
        let budget = if req["kind"] == "EXACT_OUT" {
            &req["maxSellAmount"]
        } else {
            &req["sellAmount"]
        };
        let mut checks = if matches!(order, Order::Synthetic(..)) {
            vec![Latest]
        } else {
            vec![Funding, Simulation, Latest]
        };
        if matches!(order, Order::Fixed(0)) {
            checks.extend([
                ShortAllowance,
                ShortBalance,
                LowNative,
                ChangedBlock,
                WrongImplementation,
                HeadDrift,
                Pending,
                PendingDrift,
            ]);
        }
        if matches!(order, Order::Fixed(5)) {
            assert_eq!(q["outputSurplus"], "1");
            checks.extend([WrongOutput, ShortReserve, ShortLatestAllowance]);
        }
        if matches!(order, Order::Fixed(2)) {
            checks.extend([
                ChangedProxy,
                UnavailableGas,
                ChangedLatestMillis,
                Expired,
                LowFee,
            ]);
        }
        let mut evidence = json!({});
        for case in checks {
            let allowance =
                required - u128::from(matches!(case, ShortAllowance | ShortLatestAllowance));
            let native = match case {
                LowNative => 1,
                ShortReserve => 6_000_000_000_000_000 - 1,
                _ => NATIVE,
            };
            let balance = if case == ShortBalance {
                (required - 1).to_string()
            } else {
                budget.as_str().unwrap().to_owned()
            };
            let balance_word =
                format!("0x{:064x}", balance.parse::<num_bigint::BigUint>().unwrap());
            let delivered = output - u128::from(case == WrongOutput);
            let code = self.code.clone();
            let header = self.header.clone();
            let head = if case.latest() {
                next_header(
                    &header,
                    (case == Expired)
                        .then(|| q["validity"]["expiresAtMs"].as_u64().unwrap() / 1000 + 1),
                )
            } else {
                header.clone()
            };
            let hash = head["hash"].clone();
            let expected_hash = hash.clone();
            let implementation = self.implementation.clone();
            let genesis = format!("0x{}", "ab".repeat(32));
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut checked = api.clone();
            let chain = &mut Arc::make_mut(&mut checked.config).config.chains[0];
            chain.rpc_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
            chain.genesis_hash = genesis.clone();
            let calls = Arc::new(Mutex::new(Vec::new()));
            let captured = calls.clone();
            let call = if case.latest() {
                json!({"type":"0x2","chainId":"0xa86a","nonce":"0x9","accessList":[],
                    "maxFeePerGas":"0x2540be400","maxPriorityFeePerGas":"0x5f5e100",
                    "gas":"0x927c0","from":caller,"to":target,"value":"0x0","data":tx["data"]})
            } else {
                call.clone()
            };
            let caller = caller.to_owned();
            let token = token.to_owned();
            let auth = auth.clone();
            let balance_of = balance_of.clone();
            let app = Router::new().route(
                "/",
                post(move |Json(request): Json<Value>| async move {
                    let p = &request["params"];
                    let method = request["method"].as_str().unwrap();
                    let mut log = captured.lock().unwrap();
                    let mut response = json!({"jsonrpc":"2.0","id":request["id"]});
                    let result = match method {
                        "eth_chainId" => json!("0xa86a"),
                        "eth_getBlockByNumber" if p[0] == "0x0" => {
                            json!({"number":"0x0","hash":genesis})
                        }
                        "eth_getBlockByNumber" if p[0] == "latest" => {
                            let mut latest = head;
                            if case == HeadDrift && log.iter().any(|r: &Value| r["params"] == *p) {
                                latest["hash"] = json!(format!("0x{}", "cc".repeat(32)));
                            }
                            if case == ChangedLatestMillis {
                                // Same height, hash and whole second; only subsecond precision differs.
                                let timestamp = latest["timestampMilliseconds"].as_str().unwrap();
                                let ms = u64::from_str_radix(&timestamp[2..], 16).unwrap() ^ 1;
                                latest["timestampMilliseconds"] = json!(format!("0x{ms:x}"));
                            }
                            latest
                        }
                        "eth_getBlockByNumber" if p[0] == header["number"] => {
                            let mut next = header;
                            if case == ChangedBlock && log.iter().any(|r: &Value| r["params"] == *p)
                            {
                                next["hash"] = json!(format!("0x{}", "cc".repeat(32)));
                            }
                            next
                        }
                        "eth_getBlockByNumber" if p[0] == head["number"] => head,
                        "eth_getTransactionCount" if p[1] == "pending" => {
                            assert_eq!(p[0], caller);
                            if case == Pending
                                || case == PendingDrift && log.iter().any(|r| r["params"] == *p)
                            {
                                json!("0xa")
                            } else {
                                json!("0x9")
                            }
                        }
                        "eth_getCode"
                        | "eth_call"
                        | "eth_getStorageAt"
                        | "eth_getBalance"
                        | "eth_getTransactionCount"
                        | "eth_estimateGas" => {
                            let anchor = p.as_array().unwrap().last().unwrap();
                            assert_eq!(anchor["requireCanonical"], true);
                            if anchor["blockHash"] != hash {
                                assert_eq!(anchor["blockHash"].as_str().unwrap().len(), 66);
                                response["error"] =
                                    json!({"code":-32000,"message":"header not found"});
                                log.push(request);
                                return Json(response);
                            }
                            match method {
                                "eth_getTransactionCount" if p[0] == caller => json!("0x9"),
                                "eth_getCode" if p[0] == caller && code[&caller].is_null() => {
                                    json!("0x")
                                }
                                "eth_getCode" => {
                                    let address = p[0].as_str().unwrap();
                                    assert!(code[address].is_string());
                                    if case == WrongImplementation && address == implementation {
                                        json!("0x00")
                                    } else {
                                        code[address].clone()
                                    }
                                }
                                "eth_getStorageAt" => {
                                    assert_eq!(p[0], USDC);
                                    assert_eq!(p[1], SLOT);
                                    if case == ChangedProxy {
                                        json!(format!("0x{:064x}", 1))
                                    } else {
                                        json!(format!("0x{:0>64}", &implementation[2..]))
                                    }
                                }
                                "eth_getBalance" if p[0] == caller => {
                                    json!(format!("0x{native:x}"))
                                }
                                "eth_call" if p[0] == call => {
                                    json!(format!("0x{required:064x}{delivered:064x}"))
                                }
                                "eth_estimateGas" if p[0] == call && case == UnavailableGas => {
                                    json!("0x0")
                                }
                                "eth_estimateGas" if p[0] == call => json!("0x7a120"),
                                "eth_call" if p[0]["to"] == token && p[0]["from"] == caller => {
                                    if p[0]["data"] == auth {
                                        json!(format!("0x{allowance:064x}"))
                                    } else {
                                        assert_eq!(p[0]["data"], balance_of);
                                        json!(balance_word)
                                    }
                                }
                                _ => panic!("unexpected pinned call"),
                            }
                        }
                        _ => panic!("unexpected RPC method"),
                    };
                    log.push(request);
                    response["result"] = result;
                    Json(response)
                }),
            );
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let error = match case {
                WrongOutput => Some("EVM_RPC_LFJ_SIMULATION_AMOUNT_MISMATCH"),
                ChangedBlock | ChangedLatestMillis | HeadDrift => Some("EVM_RPC_BLOCK_CHANGED"),
                Pending => Some("EVM_RPC_PENDING_TRANSACTIONS"),
                PendingDrift => Some("PREPARATION_EVM_NONCE_CHANGED"),
                Expired => Some("QUOTE_EXPIRED"),
                LowFee => Some("LFJ_FEE_LIMIT"),
                ShortReserve | ShortLatestAllowance => Some("LFJ_FUNDING_REQUIRED"),
                WrongImplementation => Some("EVM_RPC_CODE_CHANGED"),
                ChangedProxy => Some("EVM_RPC_CONTRACT_IDENTITY"),
                _ => None,
            };
            let body = if case.latest() {
                let mut fees = signed::fees();
                if case == LowFee {
                    fees["maxFeePerGas"] = json!("7000000000");
                }
                json!({"checkLfjLatest":fees})
            } else if case == Funding {
                json!({"checkLfjFunding":true})
            } else {
                simulation.clone()
            };
            let result = build(
                &checked,
                q,
                body,
                if case == Expired {
                    StatusCode::CONFLICT
                } else if error.is_some() {
                    StatusCode::UNPROCESSABLE_ENTITY
                } else {
                    StatusCode::OK
                },
            )
            .await;
            if let Order::Synthetic(key, cases) = &mut order {
                cases.push(signed::verify(&checked, q, key, &result, &calls).await);
                server.abort();
                continue;
            }
            server.abort();
            if let Some(reason) = error {
                assert_eq!(result["error"], reason);
                continue;
            }
            let mut without = result.clone();
            let digest = without
                .as_object_mut()
                .unwrap()
                .remove("buildHash")
                .unwrap();
            assert_eq!(digest, xone_domain::hash(&without).unwrap());
            for name in [
                "binding",
                "bindingHash",
                "transaction",
                "snapshotRef",
                "quoteId",
            ] {
                assert_eq!(result[name], template[name]);
            }
            assert_eq!(
                result["authority"],
                if case.latest() {
                    "LATEST_BLOCK_RPC"
                } else {
                    "FIXED_BLOCK_RPC"
                }
            );
            assert_eq!(result["deploymentVerified"], true);
            assert_eq!(
                result["callerApproval"]["observedAllowance"],
                allowance.to_string()
            );
            assert_eq!(result["callerBalance"]["observedBalance"], balance);
            assert_eq!(result["callerNativeBalance"], native.to_string());
            for k in [
                "ready",
                "signed",
                "submitted",
                "verified",
                "productionReady",
            ] {
                assert_eq!(result[k], false);
            }
            let log = calls.lock().unwrap();
            let funded = !matches!(case, ShortBalance | ShortAllowance);
            let executed = funded && case != Funding;
            let tx_requests = log
                .iter()
                .filter(|r| r["params"][0]["to"] == tx["to"])
                .collect::<Vec<_>>();
            assert_eq!(
                tx_requests.len(),
                if case == UnavailableGas {
                    3
                } else if executed {
                    4
                } else {
                    0
                }
            );
            let sim = &result["lfjSimulation"];
            if case == Funding {
                assert!(sim.is_null());
                evidence["funding"] = result;
            } else if !funded {
                assert_eq!(sim["status"], "SKIPPED");
                assert_eq!(sim["reason"], "INSUFFICIENT_FUNDING");
                let blocker = if case == ShortBalance {
                    "CALLER_BALANCE_REQUIRED"
                } else {
                    "CALLER_APPROVAL_REQUIRED"
                };
                assert!(result["blockers"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(blocker)));
                for k in ["spent", "received", "gasEstimate"] {
                    assert!(sim[k].is_null());
                }
            } else {
                assert_eq!(sim["status"], "SUCCEEDED");
                assert_eq!(sim["spent"], q["consumedIn"]);
                assert_eq!(sim["received"], q["grossBuyAmount"]);
                if case == UnavailableGas {
                    assert_eq!(sim.get("gasEstimate"), Some(&Value::Null));
                    assert_eq!(sim.get("nativeBalanceCoversBaseFee"), Some(&Value::Null));
                    continue;
                }
                assert_eq!(sim["nativeBalanceCoversBaseFee"], case != LowNative);
                assert_eq!(sim["gasEstimate"]["gasUnits"], 500000);
                assert_eq!(sim["latest"]["isSnapshot"], !case.latest());
                if matches!(case, Simulation | Latest) {
                    let observed = tx_requests
                        .iter()
                        .find(|r| {
                            r["method"] == "eth_call"
                                && r["params"][1]["blockHash"] == expected_hash
                        })
                        .unwrap();
                    if case == Latest {
                        assert_eq!(sim["quoteBlockHash"], self.header["hash"]);
                        assert_eq!(sim["blockHash"], expected_hash);
                        assert_eq!(result["lfjFees"]["maximumFunding"], "6000000000000000");
                        assert_eq!(
                            log.iter()
                                .filter(|r| r["method"] == "eth_getTransactionCount"
                                    && r["params"][1] == "pending")
                                .count(),
                            2
                        );
                        evidence["latest"] = result;
                        evidence["latestCall"] = observed["params"].clone();
                    } else {
                        evidence["simulation"] = result;
                        evidence["call"] = observed["params"].clone();
                    }
                }
            }
        }
        evidence
    }
}
