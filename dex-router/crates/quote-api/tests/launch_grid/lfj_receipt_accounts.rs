//! Project isolated VM balances onto the transaction-indexed RPC read set.
//! The controlled block reprices gas, so adjust only the native fee.
use super::{
    hex_num, mined, number, request, serve, Api, Archive, Case, Observation, Scenario, BTC, USDC,
    USDT, WAVAX,
};
use num_bigint::BigUint;
use serde_json::{json, Value};
use std::{fs, sync::Arc};

const PAIR: &str = "0xd446eb1660f766d533beceef890df7a69d26f7d1";
const LFJ: &str = "0x2d8c887a9b691f2b185d76cb3f7408163bc6717d";
const UNI: &str = "0x804226ca4edb38e7ef56d16d16e92dc3223347a0";

pub(super) struct Balances {
    pub(super) tokens: Value,
    pub(super) allowance: Value,
    native: [u128; 2],
    owner: String,
    sell: String,
    buy: String,
    recipient: String,
    executor: String,
    pool: &'static str,
}

impl Balances {
    pub(super) fn new(case: &Case, row: &Value, r: &Value) -> Self {
        let b = &case.latest["binding"];
        let owner = b["transaction"]["from"].as_str().unwrap();
        let executor = b["transaction"]["to"].as_str().unwrap();
        let recipient = super::recipient(b);
        let sell = b["allowance"]["token"].as_str().unwrap();
        let first = b["lfj_first"].as_bool();
        let mut tokens = json!({});
        let mut put = |token: &str, addr: &str, name: &str| {
            let point = json!({"before":row["before"][name],"after":row["after"][name]});
            assert!(point["before"].is_string() && point["after"].is_string());
            tokens[token][addr] = point;
        };
        let (pool, buy) = if let Some(lb) = first {
            let (a, c, buy) = if lb {
                (LFJ, UNI, USDT)
            } else {
                (UNI, LFJ, BTC)
            };
            put(USDC, owner, "payerMid");
            put(USDC, executor, "executorMid");
            put(sell, a, "firstSell");
            put(USDC, a, "firstMid");
            put(USDC, c, "secondMid");
            put(buy, c, "secondBuy");
            (a, buy)
        } else {
            let buy = if sell == USDC { WAVAX } else { USDC };
            put(sell, PAIR, "poolSell");
            put(buy, PAIR, "poolBuy");
            (PAIR, buy)
        };
        put(sell, owner, "payerSell");
        put(buy, &recipient, "recipientBuy");
        let start = row["before"]["native"]
            .as_str()
            .unwrap()
            .parse::<u128>()
            .unwrap();
        let fee = u128::from(number(&r["gasUsed"])) * u128::from(number(&r["effectiveGasPrice"]));
        Self {
            tokens,
            allowance: json!({"token":sell,"owner":owner,"spender":executor,
                "before":row["before"]["allowance"],"after":row["after"]["allowance"],
                "behavior":if r["status"]=="0x1" {"DECREMENTED"} else {"REVERTED_UNCHANGED"}}),
            native: [start, start - fee],
            owner: owner.into(),
            sell: sell.into(),
            buy: buy.into(),
            recipient,
            executor: executor.into(),
            pool,
        }
    }

    pub(super) fn respond(&self, obs: &Observation, s: Scenario, method: &str, p: &Value) -> Value {
        use Scenario::*;
        assert_eq!(
            p[1],
            json!({"blockHash":obs.block["hash"],"requireCanonical":true})
        );
        let index = number(&obs.receipt["transactionIndex"]);
        let last = index + 1 == obs.block["transactions"].as_array().unwrap().len() as u64;
        let trace = method == "debug_traceCall";
        let after = if trace {
            let at = number(&p[2]["txIndex"]);
            assert!(at == index || (!last && at == index + 1));
            at != index
        } else {
            assert!(last);
            true
        };
        let native = self.native[usize::from(after)] + u128::from(after && s == BadNative);
        let nonce = 9 + u64::from(after && s != BadNonce);
        match method {
            "eth_getBalance" | "eth_getTransactionCount" => {
                assert_eq!(p[0], self.owner);
                if method == "eth_getBalance" {
                    json!(format!("0x{native:x}"))
                } else {
                    hex_num(nonce)
                }
            }
            "debug_traceCall" if p[2]["tracer"] == "prestateTracer" => {
                assert_eq!(p[0]["to"], self.owner);
                json!({(self.owner.as_str()):{"nonce":nonce,"balance":format!("0x{native:x}")}})
            }
            "debug_traceCall" | "eth_call" => {
                let call = &p[0];
                let token = call["to"].as_str().unwrap();
                let data = call["data"].as_str().unwrap();
                let key = if after { "after" } else { "before" };
                let out = |value: BigUint| {
                    let word = format!("0x{value:064x}");
                    if trace {
                        assert_eq!(p[2]["tracer"], "callTracer");
                        json!({"output":word})
                    } else {
                        json!(word)
                    }
                };
                if data.starts_with("0xdd62ed3e") {
                    assert_eq!(token, self.sell);
                    assert_eq!(call["from"], self.owner);
                    assert_eq!(
                        data,
                        format!(
                            "0xdd62ed3e{:0>64}{:0>64}",
                            &self.owner[2..],
                            &self.executor[2..]
                        )
                    );
                    let observed = self.allowance[key]
                        .as_str()
                        .unwrap()
                        .parse::<BigUint>()
                        .unwrap();
                    return out(observed + u32::from(after && s == BadAllowance));
                }
                let suffix = data
                    .strip_prefix("0x70a08231000000000000000000000000")
                    .unwrap();
                assert_eq!(suffix.len(), 40);
                let who = format!("0x{suffix}");
                let mut balance = self.tokens[token][&who][key]
                    .as_str()
                    .unwrap()
                    .parse::<BigUint>()
                    .unwrap();
                let changed = match s {
                    BadSell | Shifted => token == self.sell && who == self.owner,
                    BadBuy => token == self.buy && who == self.recipient,
                    BadReserve => token == self.sell && who == self.pool,
                    BadRefund => token == USDC && who == self.owner,
                    BadExecutor => token == USDC && who == self.executor,
                    _ => false,
                };
                if changed && (after || s == Shifted) {
                    balance += 1u32;
                }
                out(balance)
            }
            _ => panic!("unexpected LFJ account RPC {method}"),
        }
    }

    pub(super) fn verify(&self, result: &Value) {
        let balances = &result["settlement"]["balances"];
        assert_eq!(result["balancesVerified"], true);
        assert_eq!(balances["tokens"], self.tokens);
        assert_eq!(balances["nonceBefore"], 9);
        assert_eq!(balances["nonceAfter"], 10);
        assert_eq!(balances["payerNativeBefore"], self.native[0].to_string());
        assert_eq!(balances["payerNativeAfter"], self.native[1].to_string());
    }

    pub(super) fn verify_allowance(&self, result: &Value) {
        assert_eq!(
            result["settlement"]["balances"]["allowance"],
            self.allowance
        );
        if let Some(proof) = result.get("tokenProof") {
            let mut expected = self.allowance.clone();
            let summary = expected.as_object_mut().unwrap();
            summary.remove("before");
            summary.remove("behavior");
            assert_eq!(proof["allowance"], expected);
        }
    }
}

async fn exercise(
    api: &Api,
    archive: &Archive,
    cases: &[Case],
    rows: &[Value],
    s: Scenario,
    row: &Value,
) {
    use Scenario::*;
    let suffix = (s == Followed).then_some((&cases[1], &rows[1]["revert"]));
    let obs = Arc::new(mined(archive, &cases[0], row, s, suffix));
    let node = serve(obs.clone(), s).await;
    let witness = serve(obs.clone(), if s == Shifted { Found } else { s }).await;
    let mut fresh = Api::new((*api.config).clone()).unwrap();
    let cfg = &mut Arc::make_mut(&mut fresh.config).config;
    cfg.chains[0].rpc_urls = vec![node.url.clone()];
    cfg.chains[0].genesis_hash = format!("0x{}", "ab".repeat(32));
    cfg.api.lfj_receipt_witness_rpc = witness.url.clone();
    let body = json!({"transactionHash":obs.receipt["transactionHash"],"binding":cases[0].latest["binding"],
        "checkBalances":!matches!(s, Followed | BadAllowance),
        "checkAllowance":matches!(s, Followed | BadAllowance),
        "checkWitness":matches!(s,Followed|Shifted)});
    let (status, value) = request(&fresh, &body, &fresh.config.token, &obs.raw).await;
    if s == Followed {
        assert_eq!(status, 200, "{s:?} {}", value["error"]);
        obs.accounts.verify(&value);
        obs.accounts.verify_allowance(&value);
        assert_eq!(value["witness"]["matched"], true);
    } else {
        assert_eq!(status, 422, "{s:?} {}", value["error"]);
        assert_eq!(
            value["error"],
            if s == Shifted {
                "EVM_NODE_RECEIPT_WITNESS_MISMATCH"
            } else {
                "EVM_NODE_RECEIPT_MISMATCH"
            }
        );
    }
}

async fn journal(api: &Api, archive: &Archive, case: &Case, row: &Value) {
    use Scenario::*;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("receipts");
    // Each request reopens from disk. Only the explicit upgrade asks for
    // balances or a witness. Later hash-only calls must retain both checks.
    let mut steps = vec![
        (Found, 404, 0, 0),
        (Absent, 200, 1, 0),
        (Found, 200, 2, 0),
        (Found, 200, 3, 0),
        (Found, 200, 4, 0),
        (Found, 200, 4, 0),
        (BadNative, 422, 4, 0),
        (Disagree, 422, 4, 0),
        (Shifted, 409, 4, 0),
        (Replacement, 200, 5, 1),
        (Absent, 200, 6, 2),
        // Losing inclusion must not discard the previous balance commitment.
        (Shifted, 409, 6, 2),
        (Found, 200, 7, 2),
    ];
    if archive.header.get("settledHeight").is_some() {
        steps.push((NewAnchor, 200, 8, 3));
    }
    let mut last = 0;
    for (s, expected, revision, reorg) in steps {
        let sample = if s == Replacement {
            &row["revert"]
        } else {
            &row["success"]
        };
        let obs = Arc::new(mined(archive, case, sample, s, None));
        let node = serve(obs.clone(), s).await;
        let witness = serve(obs.clone(), if s == Disagree { Absent } else { s }).await;
        let mut cfg = (*api.config).clone();
        cfg.config.api.transaction_receipt_journal = path.to_str().unwrap().into();
        let mut fresh = Api::new(cfg).unwrap();
        let cfg = &mut Arc::make_mut(&mut fresh.config).config;
        cfg.chains[0].rpc_urls = vec![node.url.clone()];
        cfg.chains[0].genesis_hash = format!("0x{}", "ab".repeat(32));
        cfg.api.lfj_receipt_witness_rpc = witness.url.clone();
        let mut body = json!({"transactionHash":obs.receipt["transactionHash"],"persist":true});
        if revision == 1 {
            body["binding"] = case.latest["binding"].clone();
        } else {
            body["bindingHash"] = case.latest["binding"]["binding_hash"].clone();
        }
        if last == 2 {
            body["checkBalances"] = json!(true);
        }
        if last == 3 {
            body["checkWitness"] = json!(true);
        }
        let prior = fs::read_to_string(&path).unwrap();
        let (status, result) = request(&fresh, &body, &fresh.config.token, &obs.raw).await;
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(
            status, expected,
            "{s:?} revision {revision} {}",
            result["error"]
        );
        assert_eq!(saved.lines().count(), revision);
        assert!(!saved.contains(&obs.raw[obs.raw.len() - 48..]));
        assert!(
            !saved.contains("signedTransaction")
                && !saved.contains(&node.url)
                && !saved.contains(&witness.url)
        );
        if revision == last {
            assert!(saved == prior);
        }
        if status != 200 {
            assert_eq!(
                result["error"],
                match s {
                    Found => "RECEIPT_NOT_FOUND",
                    BadNative => "EVM_NODE_RECEIPT_MISMATCH",
                    Disagree => "EVM_NODE_RECEIPT_WITNESS_MISMATCH",
                    Shifted => "RECEIPT_JOURNAL_CONFLICT",
                    _ => unreachable!(),
                }
            );
            continue;
        }
        last = revision;
        let info = &result["journal"];
        assert_eq!(info["revision"], revision);
        assert_eq!(info["reorganizations"], reorg);
        assert_eq!(info["recovered"], revision != 1);
        assert_eq!(info["checkBalances"], revision >= 3);
        assert_eq!(info["checkWitness"], revision >= 4);
        assert_eq!(
            result["status"],
            match s {
                Absent => "NOT_OBSERVED",
                Replacement => "REVERTED",
                _ => "SUCCESS",
            }
        );
        if revision >= 4 {
            assert_eq!(result["witness"]["matched"], true);
        }
        if revision >= 3 && s != Absent {
            obs.accounts.verify(&result);
        } else {
            assert_eq!(result["balancesVerified"], false);
        }
    }
    let log = fs::read_to_string(&path).unwrap();
    let mut cfg = (*api.config).clone();
    cfg.config.api.transaction_receipt_journal = path.to_str().unwrap().into();
    fs::write(&path, format!("{log}{{\"torn\":")).unwrap();
    drop(Api::new(cfg.clone()).unwrap());
    assert!(fs::read_to_string(&path).unwrap() == log);
    let damaged = log.replacen("SUCCESS", "REVERTED", 1);
    assert!(damaged != log);
    fs::write(&path, damaged).unwrap();
    assert!(Api::new(cfg).is_err());
    println!("LFJ external journal: {last} revisions, restart, retained checks, conflict, replacement, disappearance, recovery, torn tail and corruption");
}

pub(super) async fn check(api: &Api, archive: &Archive, cases: &[Case], rows: &[Value]) {
    use Scenario::*;
    let mut scenarios = vec![
        Followed,
        BadNative,
        BadNonce,
        BadSell,
        BadBuy,
        BadReserve,
        Shifted,
        BadAllowance,
    ];
    if cases[0].latest["binding"].get("lfj_first").is_some() {
        scenarios.extend([BadRefund, BadExecutor]);
    }
    for &s in &scenarios {
        exercise(api, archive, cases, rows, s, &rows[0]["success"]).await;
    }
    exercise(api, archive, cases, rows, BadBuy, &rows[0]["revert"]).await;
    exercise(api, archive, cases, rows, BadAllowance, &rows[0]["revert"]).await;
    println!("LFJ independent account reads: {} success/revert pairs, non-last transaction and {} rejections",cases.len(),scenarios.len()+1);
    journal(api, archive, &cases[0], &rows[0]).await;
}
