//! Register before the quote expires. Reopen the file after clearing both
//! quote caches and compare each binding to the actual signed VM swap.
use super::{
    json, post,
    tracked::{dual, expected, ok, PAGE},
    Api, Observation, Rpc, StatusCode, Value, URI,
};
use crate::execution_receipts::Journal;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};

pub(in super::super) struct Registrations {
    dir: tempfile::TempDir,
    verified: Vec<Value>,
}

fn open(api: &Api, path: &Path) -> Api {
    let mut server = api.clone();
    server.receipts = Some(Arc::new(Mutex::new(Journal::open(path, 8).unwrap())));
    server
}

fn check_journal(path: &Path, cases: &[Value], count: usize) {
    let log = std::fs::read_to_string(path).unwrap();
    assert_eq!(log.lines().count(), count);
    for case in cases {
        let wire = case["signedTransaction"].as_str().unwrap();
        assert!(!log.contains(&wire[2..]));
    }
}

impl Registrations {
    pub(in super::super) fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            verified: Vec::new(),
        }
    }

    pub(in super::super) async fn register(
        &mut self,
        api: &Api,
        rpc: &Rpc,
        uri: &str,
        signed: &Value,
        verified: &Value,
        case: &Value,
    ) {
        let mut request = signed.clone();
        request["persistBinding"] = json!(true);
        let path = self.dir.path().join("registered.journal");
        let server = open(api, &path);
        let len = path.metadata().unwrap().len();
        assert_eq!(
            post(&server, uri, &request, false).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, body) = post(api, uri, &request, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "RECEIPT_JOURNAL_UNAVAILABLE");
        let mut malformed = request.clone();
        malformed["persistBinding"] = Value::Null;
        let (status, body) = post(&server, uri, &malformed, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "EVM_PREPARATION_REQUEST_INVALID");
        let mut wrong = request.clone();
        wrong["transactionHash"] = json!(format!("0x{}", "ab".repeat(32)));
        let (status, body) = post(&server, uri, &wrong, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "EVM_PREPARATION_SIGNED_MISMATCH");
        assert_eq!(path.metadata().unwrap().len(), len);

        let saved = ok(&server, uri, &request).await;
        let mut plain = saved.clone();
        plain.as_object_mut().unwrap().remove("tracking");
        assert!(plain == *verified);
        let len = path.metadata().unwrap().len();
        assert!(ok(&server, uri, &request).await == saved);
        assert_eq!(path.metadata().unwrap().len(), len);

        // A pre-existing hash-only observation must survive late registration.
        if self.verified.is_empty() {
            let late = open(api, &self.dir.path().join("late.journal"));
            rpc.observe(Some(Observation {
                hash: case["transactionHash"].clone(),
                ..Default::default()
            }));
            let lookup = json!({"transactionHash":case["transactionHash"],"persist":true});
            let unseen = ok(&late, URI, &lookup).await;
            rpc.observe(None);
            assert_eq!(unseen["status"], "NOT_OBSERVED");
            let mut attached = unseen["tracking"].clone();
            attached["registration"] = saved["tracking"]["registration"].clone();
            attached["revision"] = json!(2);
            assert!(ok(&late, uri, &request).await["tracking"] == attached);
            assert!(ok(&late, PAGE, &json!({})).await["items"][0] == attached);
        }
        self.verified.push(saved);
    }

    pub(super) async fn recover(
        self,
        api: &Api,
        first: &Rpc,
        second: &Rpc,
        report: &Value,
        cases: &[Value],
        witnessed: &[Value],
    ) -> Vec<Value> {
        assert_eq!(self.verified.len(), cases.len());
        let path = self.dir.path().join("registered.journal");
        check_journal(&path, cases, 4);
        let server = open(api, &path);
        let page = ok(&server, PAGE, &json!({})).await;
        let items = page["items"].as_array().unwrap();
        assert_eq!(items.len(), cases.len());
        assert!(page["nextAfter"].is_null());
        let mut rows = Vec::new();
        for (i, case) in cases.iter().enumerate() {
            let q = &case["quote"];
            let p = &case["prepared"];
            let success = &witnessed[i * 2];
            let verified = &self.verified[i];
            let registration = json!({
                "quoteId":q["quoteId"], "preparationHash":p["preparationHash"],
                "planHash":q["planHash"], "bindingHash":p["bindingHash"],
                "quotedInput":q["consumedIn"], "quotedOutput":q["grossBuyAmount"], "swap":success["swap"]
            });
            let hash = &case["transactionHash"];
            let item = items
                .iter()
                .find(|r| r["transactionHash"] == *hash)
                .unwrap();
            assert!(
                *item
                    == json!({
                        "transactionHash":hash,"status":"REGISTERED","revision":1,"reorganizations":0,
                        "checkBalances":false,"checkWitness":false,"checkFinality":false,
                        "blockNumber":null,"blockHash":null,"coverage":null,"registration":registration
                    }),
                "registration does not match quote and signed VM transaction"
            );
            assert!(verified["tracking"] == *item);
            let mut obs = Observation::new(case, &report["results"][i]["mined"]);
            obs.swap = success["swap"].clone();
            dual(first, second, &obs, true);
            let request = json!({"transactionHash":hash,"checkBalances":true,
                "checkWitness":true,"checkFinality":true,"persist":true});
            let receipt = ok(&server, URI, &request).await;
            let mut target = expected(success, 2, 0);
            target["tracking"]["registration"] = registration;
            assert!(receipt == target, "binding changed on settlement");
            rows.push(json!({"verified":verified,"pageItem":item,"receipt":receipt}));
        }
        first.observe(None);
        second.observe(None);
        drop(server);
        check_journal(&path, cases, 8);
        let reopened = open(api, &path);
        let settled = ok(&reopened, PAGE, &json!({})).await;
        let mut latest: Vec<_> = rows.iter().map(|r| &r["receipt"]["tracking"]).collect();
        latest.sort_by(|a, b| {
            a["transactionHash"]
                .as_str()
                .cmp(&b["transactionHash"].as_str())
        });
        assert!(settled == json!({"items":latest,"nextAfter":null}));
        eprintln!("Pancake recovered 4 registered quote bindings before and after settlement");
        rows
    }
}
