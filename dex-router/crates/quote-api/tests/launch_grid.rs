//! Offline replay only. There is no live source, signing or broadcast path.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
};
use tower::ServiceExt;
use xone_domain::Snapshot;
use xone_quote_api::Api;

#[path = "launch_grid/lfj_execution.rs"]
mod lfj_execution;
#[path = "launch_grid/multihop.rs"]
mod multihop;
#[path = "launch_grid/ordered.rs"]
mod ordered;
#[path = "launch_grid/ordered_fees.rs"]
mod ordered_fees;
#[path = "launch_grid/process.rs"]
mod process;
#[path = "launch_grid/signed_binding.rs"]
mod signed_binding;
#[path = "launch_grid/verify.rs"]
mod verify;

#[tokio::test]
#[ignore = "requires XONE_GRID_REPORTS, XONE_LFJ_EXECUTOR_JSON and new XONE_GRID_OUTPUT"]
async fn fixed_lfj_execution_grid() {
    lfj_execution::replay().await.unwrap();
}

#[tokio::test]
#[ignore = "requires local OrderedV2Split binding XONE_ORDERED_INPUT and new XONE_GRID_OUTPUT"]
async fn ordered_large_grid() {
    ordered::replay().await.unwrap();
}

#[test]
#[ignore = "requires a local Router02 receipt driver on stdin/stdout and --nocapture"]
fn ordered_fee_grid() {
    ordered_fees::replay();
}

#[tokio::test]
#[ignore = "requires both Ethereum reports and XONE_GRID_PAIRS from grid_v2_balances.cjs --pairs"]
async fn fixed_eth_multihop_grid() {
    multihop::replay().await.unwrap();
}

type Check<T> = Result<T, String>;

fn load(path: &Path) -> Check<Value> {
    serde_json::from_slice(&fs::read(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

fn replay_config(
    chain: &str,
    customize: impl FnOnce(&mut Value),
) -> Check<(xone_config::ConfigSnapshot, Value)> {
    // Apply overrides before validation and policy hashing. Include only the
    // solver deadline from the API section in the independent replay report.
    let mut raw: Value = serde_json::from_str(include_str!("../../../config/config-test.yaml"))
        .map_err(|e| e.to_string())?;
    raw["chains"][usize::from(chain.starts_with("solana:"))]["key"] = chain.into();
    raw["routing"]["max_state_age_ms"] = 315_360_000_000u64.into();
    customize(&mut raw);
    let mut file = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
    serde_json::to_writer(&mut file, &raw).map_err(|e| e.to_string())?;
    let config = xone_config::load(file.path(), "dex-router").map_err(|e| e.0)?;
    if raw["simulation"]["backend"] != "disabled"
        || raw["simulation"]["rpc_url"] != ""
        || config
            .config
            .chains
            .iter()
            .any(|chain| !chain.rpc_urls.is_empty())
    {
        return Err("expected offline replay configuration".into());
    }
    let economic_policy = json!({
        "api":{"quote_timeout_ms":raw["api"]["quote_timeout_ms"]},
        "routing":raw["routing"],"simulation":raw["simulation"],"chains":raw["chains"]
    });
    if xone_domain::hash(&economic_policy).map_err(|e| e.0)? != config.economic_hash {
        return Err("replay economic policy mismatch".into());
    }
    Ok((config, economic_policy))
}

fn install(body: &Value, solana: bool) -> Check<Api> {
    let snapshot: Snapshot = serde_json::from_value(body.clone()).map_err(|e| e.to_string())?;
    if solana
        && (snapshot.reference.block.number_or_slot != 296
            || snapshot.reference.block.hash != "21HfgWbzcL2GzN4inGgFBFYS5t6t1vgqaWyJx1RUcdNE")
    {
        return Err("expected the fixed localnet Bank at slot 296".into());
    }
    install_snapshot(snapshot, solana)
}

fn install_snapshot(snapshot: Snapshot, solana: bool) -> Check<Api> {
    let chain = &snapshot.reference.block.chain_key;
    if !solana && snapshot.source == multihop::SOURCE {
        multihop::validate(&snapshot)?;
    } else if (solana && chain != "solana:localnet")
        || (!solana && (!chain.starts_with("evm:") || snapshot.pools.len() != 1))
    {
        return Err("unexpected archived chain or pool scope".into());
    }
    if solana {
        let profiles = snapshot
            .pools
            .iter()
            .map(|p| p.protocol.as_str())
            .collect::<BTreeSet<_>>();
        let ids = snapshot
            .pools
            .iter()
            .map(|p| &p.pool_id)
            .collect::<BTreeSet<_>>();
        if snapshot.pools.len() != 3
            || ids.len() != 3
            || profiles
                != BTreeSet::from([
                    "raydium-cpmm-creator",
                    "raydium-clmm-static",
                    "orca-whirlpools-static",
                ])
        {
            return Err("expected three distinct localnet pools on the restarted Bank".into());
        }
    }
    let (config, _) = replay_config(chain, |_| {})?;
    let api = Api::new(config).map_err(|e| e.0)?;
    api.replica.install_baseline(snapshot).map_err(|e| e.0)?;
    Ok(api)
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Mode {
    #[default]
    Quotes,
    Plans,
    Capabilities,
    DerivedVolatile,
    DerivedPairs,
    Enriched,
    Process,
}

impl Mode {
    fn derives(self, id: &str) -> bool {
        (matches!(self, Self::DerivedVolatile | Self::Enriched) && volatile::IDS.contains(&id))
            || (matches!(self, Self::DerivedPairs | Self::Enriched) && pairs::IDS.contains(&id))
    }

    fn derived_count(self) -> usize {
        match self {
            Self::DerivedVolatile => volatile::IDS.len(),
            Self::DerivedPairs => pairs::IDS.len(),
            Self::Enriched => volatile::IDS.len() + pairs::IDS.len(),
            _ => 0,
        }
    }
}

#[path = "launch_grid/pairs.rs"]
mod pairs;
#[path = "launch_grid/volatile.rs"]
mod volatile;

// Same canonical [reference, pools, request, recipient delta] pins as
// integration/tools/acceptance/grid_parity.py. Run paths and logs can change
// the full report digest, but none of these fixed regression inputs may move.
fn report_facts(report: &Value) -> Check<String> {
    let body = &report["parser_baseline"]["body"];
    let mut facts = json!([
        body["reference"],
        body["pools"],
        report["quote_request"],
        report["original_VM_recipient_delta"]
    ]);
    facts.sort_all_objects();
    Ok(hex::encode(Sha256::digest(
        serde_json::to_vec(&facts).map_err(|e| e.to_string())?,
    )))
}

fn verify_report_bytes(id: &str, bytes: &[u8], row: &Value, pin: &str) -> Check<()> {
    let report: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if row["archive_id"] != id
        || report["id"] != id
        || row["report_sha256"] != hex::encode(Sha256::digest(bytes))
        || report_facts(&report)? != pin
    {
        return Err(format!("fixed VM report mismatch: {id}"));
    }
    Ok(())
}

// Pin every byte of the proof, including row order and execution traces,
// except the 64 digits of each report digest. Each digit is checked against
// the current report separately, even for rows not used by the current plan.
fn normalized_proof_digest(bytes: &[u8], count: usize) -> Option<String> {
    let mut bytes = bytes.to_vec();
    let key = br#""report_sha256":""#;
    let mut rest = bytes.as_mut_slice();
    for _ in 0..count {
        let start = rest.windows(key.len()).position(|w| w == key)? + key.len();
        let digits = rest.get_mut(start..start + 64)?;
        if !digits
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        {
            return None;
        }
        digits.fill(b'0');
        rest = &mut rest[start + 64..];
    }
    Some(hex::encode(Sha256::digest(bytes)))
}

fn verify_replayed_reports(data: &Value, ids: &[&str]) -> Check<()> {
    let root = PathBuf::from(env::var_os("XONE_GRID_REPORTS").ok_or("missing XONE_GRID_REPORTS")?);
    for &id in ids {
        let pin = match id {
            "ethereum-uniswap-v2" => {
                "cb97b6a903197dcb4ac6332165856d2f276572528430f4f75255336e52c1ecce"
            }
            "ethereum-uniswap-v2-dai-weth" => {
                "90ba1de9ce4d25842d31546e21a6809b72b66b13625120de3abbae19ddb61f44"
            }
            "bsc-pancake-v2" => "2abb13b399db8837c33a6c718d7c77363398520cea85b7ec426d3b0d2f43f16a",
            "base-aerodrome-v2" => {
                "3eeb3edcfcef87bafd1daee322f90392b0c4fdab29545dc23c428cd8d3f62213"
            }
            "optimism-velodrome-v2" => {
                "3b542251754405b061ef38fb22aec4e3d561ae67ff99bacef7e1d157cba86f83"
            }
            _ => return Err("unknown fixed V2 report".into()),
        };
        let row = data["rows"]
            .as_array()
            .and_then(|rows| rows.iter().find(|r| r["archive_id"] == id))
            .ok_or("missing fixed V2 proof row")?;
        let bytes = fs::read(root.join(id).join("report.json")).map_err(|e| e.to_string())?;
        verify_report_bytes(id, &bytes, row, pin)?;
    }
    Ok(())
}

#[test]
fn replay_pins_only_ignore_report_digest_digits() {
    let proof = |digest: &str, value: u64| {
        serde_json::to_vec(&json!({"report_sha256":digest,"raw_balance0":value})).unwrap()
    };
    let old = normalized_proof_digest(&proof(&"ab".repeat(32), 7), 1).unwrap();
    assert_eq!(
        old,
        normalized_proof_digest(&proof(&"cd".repeat(32), 7), 1).unwrap()
    );
    assert_ne!(
        old,
        normalized_proof_digest(&proof(&"cd".repeat(32), 8), 1).unwrap()
    );
    assert!(normalized_proof_digest(&proof(&"zz".repeat(32), 7), 1).is_none());
}

#[test]
fn replay_checks_full_report_and_independent_semantic_commitment() {
    let mut report = json!({"id":"sample","parser_baseline":{"body":{"reference":{"height":1},"pools":[{"reserve0":"5"}]}},
        "quote_request":{"sellAmount":"1"},"original_VM_recipient_delta":"2"});
    let pin = report_facts(&report).unwrap();
    let row = |v: &Value| json!({"archive_id":"sample","report_sha256":hex::encode(Sha256::digest(v.to_string()))});
    let check = |v: &Value, evidence: &Value| {
        verify_report_bytes("sample", v.to_string().as_bytes(), evidence, &pin)
    };
    let old = row(&report);
    report["log"] = "new run".into();
    assert!(check(&report, &old).is_err());
    check(&report, &row(&report)).unwrap();
    for path in [
        "/parser_baseline/body/reference/height",
        "/parser_baseline/body/pools/0/reserve0",
        "/quote_request/sellAmount",
        "/original_VM_recipient_delta",
    ] {
        let mut changed = report.clone();
        *changed.pointer_mut(path).unwrap() = "3".into();
        assert!(check(&changed, &row(&changed)).is_err());
    }
}

fn derivative(original: &Value, source: &str) -> Check<Value> {
    let mut snapshot = original.clone();
    snapshot["source"] = source.into();
    for key in ["online_generation", "journal_seq"] {
        snapshot["reference"][key] = original["reference"][key]
            .as_u64()
            .and_then(|n| n.checked_add(1))
            .ok_or_else(|| format!("invalid original {key}"))?
            .into();
    }
    Ok(snapshot)
}

// Each id is independently pinned to a chain, profile and physical pool in replay_evm.
// A complete snapshot must exercise the ordinary plan path even under this mode.
fn missing_exact_out_state(id: &str, pool: &Value) -> Option<&'static str> {
    match id {
        "ethereum-uniswap-v2" | "ethereum-uniswap-v2-dai-weth" | "bsc-pancake-v2"
            if pool["v2"].is_object() && pool["v2"].get("swap").is_none() =>
        {
            Some("MISSING_V2_SWAP_STATE")
        }
        "base-aerodrome-v2" | "optimism-velodrome-v2"
            if pool["stable"].is_object()
                && pool["stable"].get("raw_balance0").is_none()
                && pool["stable"].get("raw_balance1").is_none() =>
        {
            Some("MISSING_RAW_BALANCES")
        }
        _ => None,
    }
}

#[derive(Default)]
struct Replay {
    mode: Mode,
    captured_bank: Option<BankPins>,
    gaps: Vec<Value>,
    derived: Vec<Value>,
    balances: Option<volatile::Evidence>,
    rows: Vec<Value>,
    errors: Vec<Value>,
    cells: BTreeSet<(String, String, String, bool, bool)>,
    mixed: BTreeSet<(bool, bool)>,
}

impl Replay {
    fn claim(&mut self, snapshot: &Value, request: &Value, body: &Value) -> Check<()> {
        let exact_out = match request["kind"].as_str() {
            Some("EXACT_IN") => false,
            Some("EXACT_OUT") => true,
            _ => return Err("unexpected kind".into()),
        };
        let [route] = body["routes"]
            .as_array()
            .ok_or("missing routes")?
            .as_slice()
        else {
            return Err("expected one route".into());
        };
        let path = if exact_out { route } else { &route["path"] };
        let edges = path["edges"].as_array().ok_or("missing edges")?;
        if request["constraints"]["maxHops"] == 2 && request["chainKey"] == "solana:localnet" {
            let [first, second] = edges.as_slice() else {
                return Err("expected mixed route".into());
            };
            let zero = first["zero_for_one"].as_bool().ok_or("missing direction")?;
            let mut profiles = ["raydium-cpmm-creator", "orca-whirlpools-static"];
            if !zero {
                profiles.reverse();
            }
            let tokens = path["tokens"].as_array().ok_or("missing token path")?;
            if tokens.len() != 3
                || request["sellToken"] != tokens[0]
                || request["buyToken"] != tokens[2]
            {
                return Err("wrong mixed endpoints".into());
            }
            for ((edge, protocol), pair) in [first, second]
                .into_iter()
                .zip(profiles)
                .zip(tokens.windows(2))
            {
                let pool = snapshot["pools"]
                    .as_array()
                    .ok_or("missing pools")?
                    .iter()
                    .find(|p| p["pool_id"] == edge["pool_id"] && p["protocol"] == protocol)
                    .ok_or("wrong mixed pool")?;
                if edge["protocol"] != protocol
                    || edge["zero_for_one"] != zero
                    || edge["to"] != pair[1]
                    || pair[0] != pool[if zero { "token0" } else { "token1" }]
                    || pair[1] != pool[if zero { "token1" } else { "token0" }]
                {
                    return Err("wrong mixed token path".into());
                }
            }
            if !self.mixed.insert((exact_out, zero)) {
                return Err("duplicate mixed route".into());
            }
            return Ok(());
        }
        let [edge] = edges.as_slice() else {
            return Err("expected one direct fill".into());
        };
        let zero = edge["zero_for_one"].as_bool().ok_or("missing direction")?;
        let pool = snapshot["pools"]
            .as_array()
            .ok_or("missing pools")?
            .iter()
            .find(|p| p["pool_id"] == edge["pool_id"] && p["protocol"] == edge["protocol"])
            .ok_or("unknown physical pool")?;
        let (sell, buy) = if zero {
            (&pool["token0"], &pool["token1"])
        } else {
            (&pool["token1"], &pool["token0"])
        };
        if request["sellToken"] != *sell
            || request["buyToken"] != *buy
            || request["chainKey"] != pool["chain_key"]
            || path["tokens"] != json!([sell, buy])
            || edge["to"] != *buy
        {
            return Err("request, route and pool do not agree".into());
        }
        let key = (
            pool["chain_key"].as_str().ok_or("chain")?.to_owned(),
            pool["protocol"].as_str().ok_or("protocol")?.to_owned(),
            pool["pool_id"].as_str().ok_or("pool")?.to_owned(),
            exact_out,
            zero,
        );
        if !self.cells.insert(key) {
            return Err("duplicate grid cell".into());
        }
        Ok(())
    }
    fn finish(mut self, source: &str, expected: usize) {
        let plans = self
            .rows
            .iter()
            .filter(|r| r["execution_plan"].is_object())
            .count();
        if self.mode == Mode::Capabilities && (self.gaps.len() != 10 || plans != 46) {
            self.errors.push(json!({"error":"expected 46 plans and 10 addressed rejections in the pinned archives"}));
        }
        if self.mode.derived_count() > 0 {
            if self.derived.len() != self.mode.derived_count()
                || plans != expected
                || self.cells.len() != expected
            {
                self.errors
                    .push(json!({"error":"incomplete derived plan grid"}));
            }
        }
        let output = PathBuf::from(env::var_os("XONE_GRID_OUTPUT").expect("new JSON output path"));
        let mut report = json!({
            "source":source, "offline":true, "production":false, "freshness_claimed":false,
            "expected_requests":expected, "rows":self.rows, "errors":self.errors,
            "single_pool_cells":self.cells.len(),"mixed_routes":self.mixed.len()
        });
        if let Some(pins) = &self.captured_bank {
            report["snapshot_sha256"] = json!(pins.snapshot);
            report["quotes_sha256"] = json!(pins.quotes);
        }
        if self.mode == Mode::Process {
            report["missing_process_reports"] = json!(self.gaps);
            report["full_grid_complete"] = (self.errors.is_empty()
                && self.gaps.is_empty()
                && plans == expected
                && self.cells.len() == expected)
                .into();
        }
        if self.mode != Mode::Quotes {
            report["execution_plan_rows"] = plans.into();
            report["plan_replay"] = (self.mode != Mode::Capabilities).into();
            if self.mode == Mode::Capabilities {
                report["capability_replay"] = true.into();
                report["missing_execution_plans"] = json!(self.gaps);
            }
            if self.mode.derived_count() > 0 {
                report["derived_snapshots"] = json!(self.derived);
                report["parser_output"] = false.into();
            }
        }
        let bytes = serde_json::to_vec_pretty(&report).expect("serialize grid report");
        File::create_new(output)
            .expect("refuse to replace existing evidence")
            .write_all(&bytes)
            .expect("write grid report");
        assert!(
            self.errors.is_empty(),
            "replay errors: {}",
            json!(self.errors)
        );
        if self.mode == Mode::Process && env::var("XONE_GRID_PARTIAL").as_deref() == Ok("1") {
            assert!(
                self.gaps.len() < pairs::IDS.len() + volatile::IDS.len(),
                "no new process reports"
            );
            assert_eq!(plans, expected - 4 * self.gaps.len());
            assert_eq!(plans, self.rows.len());
            assert_eq!(plans, self.cells.len());
        } else {
            assert_eq!(self.rows.len(), expected);
            if self.mode == Mode::Process {
                assert_eq!(report["full_grid_complete"], true);
            }
        }
    }

    async fn plan(api: &Api, quote: &Value) -> Check<Value> {
        if quote["estimateOnly"] == true
            || quote.get("executionSelectionHash").is_some()
            || quote["quality"]["orderedExecutionAvailable"] == false
        {
            return Err("expected an ordered quote with its own execution plan".into());
        }
        let id = quote["quoteId"].as_str().ok_or("missing quoteId")?;
        let response = api
            .handler()
            .oneshot(
                Request::get(format!("/internal/quotes/{id}/evidence"))
                    .header("authorization", format!("Bearer {}", api.config.token))
                    .body(Body::empty())
                    .map_err(|e| e.to_string())?,
            )
            .await
            .unwrap();
        let status = response.status();
        let mut evidence: Value = serde_json::from_slice(
            &to_bytes(response.into_body(), 4 << 20)
                .await
                .map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        if !status.is_success() {
            return Err(format!("evidence {status} {evidence}"));
        }
        if &evidence["quote"] != quote
            || evidence["expired"] != false
            || evidence["snapshot_valid"] != true
            || evidence["price_current"] != true
            || !evidence["execution_plan"].is_object()
        {
            return Err("missing, stale or mismatched cached execution plan".into());
        }
        Ok(evidence["execution_plan"].take())
    }

    fn local_request(&self, mut request: Value) -> Value {
        if self.mode == Mode::Plans {
            // Local test identities used by raydium_exact_out.rs. No account
            // balance, signature or actual settlement is implied.
            request["caller"] = "9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso".into();
            request["recipient"] = "4pKpaEbYfLmCba11Zz9o1V2Ter2FR1mdoeaQ1abjqXxE".into();
        }
        request
    }

    async fn post(api: &Api, request: &Value) -> Check<(StatusCode, Value)> {
        let path = match request["kind"].as_str() {
            Some("EXACT_IN") => "/v1/quote",
            Some("EXACT_OUT") => "/v1/quote-exact-out",
            _ => return Err("unknown request kind".into()),
        };
        let response = api
            .handler()
            .oneshot(
                Request::post(path)
                    .header("authorization", format!("Bearer {}", api.config.token))
                    .header("content-type", "application/json")
                    .body(Body::from(request.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let body: Value = serde_json::from_slice(
            &to_bytes(response.into_body(), 4 << 20)
                .await
                .map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        Ok((status, body))
    }

    async fn quote(
        &mut self,
        api: &Api,
        request: &Value,
        snapshot: &Value,
        evidence: &str,
        expected: Option<&Value>,
    ) -> Check<Value> {
        let exact_out = request["kind"] == "EXACT_OUT";
        let (status, body) = Self::post(api, request).await?;
        if !status.is_success() {
            return Err(format!("{status} {body}"));
        }
        let sold = if exact_out {
            "requiredSellAmount"
        } else {
            "consumedIn"
        };
        if body["snapshotRef"] != snapshot["reference"]
            || body["kind"] != request["kind"]
            || body["chainKey"] != request["chainKey"]
            || body[sold].as_str().is_none()
            || body["grossBuyAmount"].as_str().is_none()
            || (!exact_out && body[sold] != request["sellAmount"])
            || (exact_out && body["grossBuyAmount"] != request["buyAmount"])
        {
            return Err(format!(
                "snapshot or delivered amount mismatch for {request}"
            ));
        }
        if let Some(old) = expected {
            for field in ["snapshotRef", "kind", sold, "grossBuyAmount"] {
                if self.mode.derived_count() > 0 && field == "snapshotRef" {
                    // Both references are checked against their own snapshots.
                    continue;
                }
                if old[field] != body[field] {
                    return Err(format!(
                        "{field}: expected {}, got {}",
                        old[field], body[field]
                    ));
                }
            }
        }
        let mut row = json!({"request":request, "response":body, "http_status":status.as_u16(),
                             "reference_kind":evidence});
        if self.mode != Mode::Quotes {
            let plan = Self::plan(api, &body).await?;
            if self.captured_bank.is_some() {
                // The default verifier reinstalls the fixed slot-296 archive.
                verify::check_with_api(api, request, &body, &plan)?;
            } else {
                verify::check(request, &body, snapshot, &plan)?;
            }
            row["execution_plan"] = plan;
        }
        self.claim(snapshot, request, &body)?;
        self.rows.push(row);
        Ok(body["grossBuyAmount"].clone())
    }

    async fn capability_gap(
        &mut self,
        api: &Api,
        request: &Value,
        snapshot: &Value,
        id: &str,
        reason: &str,
    ) -> Check<()> {
        let (status, error) = Self::post(api, request).await?;
        if status != StatusCode::NOT_FOUND || error != json!({"error":"NO_ROUTE","reason":reason}) {
            return Err(format!(
                "expected addressed ExactOut NO_ROUTE for {reason}, got {status} {error}"
            ));
        }
        let mut estimate = request.clone();
        for key in ["caller", "recipient"] {
            estimate.as_object_mut().unwrap().remove(key);
        }
        // Use ordinary estimate validation, then merge only a valid, distinct cell.
        let mut replay = Replay::default();
        replay
            .quote(api, &estimate, snapshot, "ROUTER_ONLY", None)
            .await?;
        let row = replay.rows.pop().unwrap();
        let body = &row["response"];
        if body["estimateOnly"] != true
            || body.get("quoteId").is_some()
            || body.get("planHash").is_some()
        {
            return Err("expected an addressless ExactOut estimate without a plan".into());
        }
        self.claim(snapshot, &estimate, body)?;
        self.gaps.push(
            json!({"index":self.rows.len(),"archive_id":id,"reason":reason,
            "request":request,"http_status":status.as_u16(),"response":error}),
        );
        self.rows.push(row);
        Ok(())
    }

    async fn evm(
        &mut self,
        directory: &Path,
        processes: Option<&process::Reports>,
        (id, chain, protocol, pool_id, vm): (&str, &str, &str, &str, &str),
    ) -> Check<()> {
        let replacement = processes.filter(|r| r.cases.contains_key(id));
        if replacement.is_some_and(|r| r.cases[id]["passed"] == false) {
            self.gaps.push(json!(id));
            return Ok(());
        }
        let protocol = if replacement.is_some() && protocol == "uniswap-v2" {
            xone_domain::v2_swap::PROFILE
        } else {
            protocol
        };
        let root = replacement.map_or(directory, |r| r.root.as_path());
        let bytes = fs::read(root.join(id).join("report.json")).map_err(|e| e.to_string())?;
        let report: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if let Some(reports) = replacement {
            reports.check(directory, id, &bytes, &report)?;
        }
        let snapshot = &report["parser_baseline"]["body"];
        let original = &report["quote"]["body"];
        let block = &snapshot["reference"]["block"];
        let pool = &snapshot["pools"][0];
        if report["id"] != id
            || report["chain"] != id.split('-').next().unwrap()
            || report["profile"] != protocol
            || pool["protocol"] != protocol
            || pool["pool_id"] != pool_id
            || block["chain_key"] != chain
            || block["number_or_slot"] != report["fixed_H"]["height"]
            || block["hash"] != report["fixed_H"]["hash"]
            || report["parser_baseline"]["status"] != 200
            || report["quote"]["status"] != 200
            || report["normal_parser_router_quote_observed"] != true
            || report["original_VM_recipient_delta"] != vm
            || report["pool_gross_equals_original_VM_recipient_delta"] != true
            || original["grossBuyAmount"] != report["original_VM_recipient_delta"]
            || original["snapshotRef"] != snapshot["reference"]
        {
            return Err("missing or inconsistent forward VM evidence".into());
        }
        let derived;
        let first_row = self.rows.len();
        let snapshot = if self.mode.derives(id) {
            let sha = hex::encode(Sha256::digest(&bytes));
            derived = if pairs::IDS.contains(&id) {
                pairs::derive(id, snapshot, &sha)?
            } else {
                if self.balances.is_none() {
                    self.balances = Some(volatile::Evidence::read()?);
                }
                self.balances.as_ref().unwrap().derive(id, snapshot, &sha)?
            };
            self.derived.push(derived.clone());
            &derived["snapshot"]
        } else {
            snapshot
        };
        let api = install(snapshot, false)?;
        let forward = &report["quote_request"];
        if forward["kind"] != "EXACT_IN"
            || (self.mode != Mode::Quotes
                && ["caller", "recipient"]
                    .iter()
                    .any(|key| forward[*key].as_str().is_none_or(str::is_empty)))
        {
            return Err("missing original ExactIn request or plan identities".into());
        }
        let mut reverse = forward.clone();
        reverse["sellToken"] = forward["buyToken"].clone();
        reverse["buyToken"] = forward["sellToken"].clone();
        reverse["sellAmount"] = original["grossBuyAmount"].clone();
        for (side, request, evidence, expected) in [
            (
                "forward",
                forward,
                "ARCHIVED_VM_FORWARD_OUTPUT",
                Some(original),
            ),
            ("reverse", &reverse, "ROUTER_ONLY", None),
        ] {
            let target = match self
                .quote(&api, request, snapshot, evidence, expected)
                .await
            {
                Ok(value) => value,
                Err(error) => {
                    self.errors
                        .push(json!({"id":id,"side":side,"kind":"EXACT_IN","request":request,"error":error,
                                            "exact_out_skipped":"no matching ExactIn output"}));
                    continue;
                }
            };
            // Addressless ExactOut estimates also cover reserve-only profiles.
            let mut out = json!({"chainKey":request["chainKey"], "kind":"EXACT_OUT",
                             "sellToken":request["sellToken"], "buyToken":request["buyToken"],
                             "buyAmount":target, "maxSellAmount":"115792089237316195423570985008687907853269984665640564039457584007913129639935",
                             "slippageBps":0, "verification":"FAST"});
            if self.mode != Mode::Quotes {
                out["caller"] = forward["caller"].clone();
                out["recipient"] = forward["recipient"].clone();
            }
            let result = match (self.mode, missing_exact_out_state(id, pool)) {
                (Mode::Capabilities, Some(reason)) => {
                    self.capability_gap(&api, &out, snapshot, id, reason).await
                }
                _ => self
                    .quote(&api, &out, snapshot, "ROUTER_ONLY", None)
                    .await
                    .map(|_| ()),
            };
            if let Err(error) = result {
                self.errors.push(
                    json!({"id":id,"side":side,"kind":"EXACT_OUT","request":out,"error":error}),
                );
            }
        }
        if self.mode.derived_count() > 0 {
            for row in &mut self.rows[first_row..] {
                row["archive_id"] = id.into();
                row["derived_snapshot"] = self.mode.derives(id).into();
            }
        }
        if self.mode == Mode::Process {
            let sha = hex::encode(Sha256::digest(&bytes));
            for row in &mut self.rows[first_row..] {
                row["archive_id"] = id.into();
                row["report_sha256"] = json!(sha);
            }
        }
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires fixed-block public EVM archives and a new output path"]
async fn fixed_evm_grid() {
    replay_evm(Mode::Quotes).await;
}

#[tokio::test]
#[ignore = "requires fixed-block public EVM archives and a new plan output path"]
async fn fixed_evm_plan_grid() {
    replay_evm(Mode::Plans).await;
}

#[tokio::test]
#[ignore = "requires XONE_GRID_PROCESS_REPORTS and the original fixed reports"]
async fn fixed_parser_plan_grid() {
    replay_evm(Mode::Process).await;
}

#[tokio::test]
#[ignore = "requires fixed-block public EVM archives and a new capability output path"]
async fn fixed_evm_capability_grid() {
    replay_evm(Mode::Capabilities).await;
}

#[tokio::test]
#[ignore = "requires archived token balance proofs and a new derived plan output path"]
async fn fixed_volatile_plan_grid() {
    replay_evm(Mode::DerivedVolatile).await;
}

#[tokio::test]
#[ignore = "requires archived V2 swap proofs and a new derived plan output path"]
async fn fixed_pair_plan_grid() {
    replay_evm(Mode::DerivedPairs).await;
}

#[tokio::test]
#[ignore = "requires both archived pair and volatile balance proofs and a new output path"]
async fn fixed_enriched_plan_grid() {
    replay_evm(Mode::Enriched).await;
}

async fn replay_evm(mode: Mode) {
    let directory = PathBuf::from(env::var_os("XONE_GRID_REPORTS").expect("fixed EVM reports"));
    let mut replay = Replay {
        mode,
        ..Replay::default()
    };
    let ids = [
        (
            "arbitrum-uniswap-v3",
            "evm:42161",
            "uniswap-v3",
            "0xc6962004f452be9203591991d15f6b388e09e8d0",
            "166253",
        ),
        (
            "avalanche-lfj-v21",
            "evm:43114",
            "lfj-lb-v21",
            "0xd446eb1660f766d533beceef890df7a69d26f7d1",
            "134",
        ),
        (
            "avalanche-uniswap-v3",
            "evm:43114",
            "uniswap-v3",
            "0xfae3f424a0a47706811521e3ee268f00cfb5c45e",
            "659",
        ),
        (
            "base-aerodrome-slipstream",
            "evm:8453",
            "aerodrome-slipstream-context",
            "0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59",
            "166349",
        ),
        (
            "base-aerodrome-v2",
            "evm:8453",
            "aerodrome-v2-volatile",
            "0xcdac0d6c6c59727a65f871236188350531885c43",
            "166299",
        ),
        (
            "base-uniswap-v3",
            "evm:8453",
            "uniswap-v3",
            "0xd0b53d9277642d899df5c87a3966a349a798f224",
            "166255",
        ),
        (
            "bsc-pancake-v2",
            "evm:56",
            "pancake-v2",
            "0x16b9a82891338f9ba80e2d6970fdda79d1eb0dae",
            "55361279474212605",
        ),
        (
            "bsc-pancake-v3",
            "evm:56",
            "pancake-v3-bsc-lm-v4",
            "0x36696169c63e42cd08ce11f5deebbcebae652050",
            "55536458068512518",
        ),
        (
            "ethereum-uniswap-v2-dai-weth",
            "evm:1",
            "uniswap-v2",
            "0xa478c2975ab1ea89e8196811f51a7b7ade33eb11",
            "165074215811127810",
        ),
        (
            "ethereum-uniswap-v2",
            "evm:1",
            "uniswap-v2",
            "0xb4e16d0168e52d35cacd2c6185b44281ec28c9dc",
            "165056",
        ),
        (
            "ethereum-uniswap-v3",
            "evm:1",
            "uniswap-v3",
            "0x88e6a0c2ddd26feeb64f039a2c41296fcb3f5640",
            "165469",
        ),
        (
            "optimism-uniswap-v3",
            "evm:10",
            "uniswap-v3",
            "0x1fb3cf6e48f1e7b10213e7b6d87d4c073c7fdb7b",
            "166230",
        ),
        (
            "optimism-velodrome-v2",
            "evm:10",
            "velodrome-v2-volatile",
            "0xf4f2657ae744354baca871e56775e5083f7276ab",
            "165448",
        ),
        (
            "polygon-uniswap-v3",
            "evm:137",
            "uniswap-v3",
            "0xb6e57ed85c4c9dbfef2a68711e9d6f36c56e0fcb",
            "7",
        ),
    ];
    let processes = (mode == Mode::Process).then(|| process::Reports::read().unwrap());
    for deployment @ (id, ..) in ids {
        if matches!(mode, Mode::DerivedVolatile | Mode::DerivedPairs) && !mode.derives(id) {
            continue;
        }
        if let Err(error) = replay.evm(&directory, processes.as_ref(), deployment).await {
            replay.errors.push(json!({"id":id,"error":error}));
        }
    }
    let (source, pools) = match mode {
        Mode::DerivedVolatile => ("LOCAL_DERIVED_VOLATILE_BALANCE_REPLAY", volatile::IDS.len()),
        Mode::DerivedPairs => ("LOCAL_DERIVED_V2_SWAP_REPLAY", pairs::IDS.len()),
        Mode::Enriched => ("LOCAL_ENRICHED_EVM_PLAN_REPLAY", ids.len()),
        Mode::Process => ("FIXED_EVM_PROCESS_PLAN_REPLAY", ids.len()),
        _ => ("FIXED_EVM_PARSER_ARCHIVE", ids.len()),
    };
    replay.finish(source, pools * 4);
}

// Validate archived paths separately, before the new Router can replace a bad
// route with a good one. Only the historical grid lacks all four Orca singles.
fn needs_orca_replay(snapshot: &Value, cases: &[Value]) -> Check<bool> {
    let pools = snapshot["pools"].as_array().ok_or("missing pools")?;
    if pools.len() != 3 {
        return Err("expected one restarted pool per protocol".into());
    }
    let mut archived = Replay::default();
    for (index, case) in cases.iter().enumerate() {
        let request = &case["request"];
        let response = &case["response"];
        if case["http_status"] != 200
            || request["chainKey"] != "solana:localnet"
            || response["snapshotRef"]["block"]["chain_key"] != request["chainKey"]
            || ["kind", "chainKey", "sellToken", "buyToken"]
                .iter()
                .any(|&key| request[key] != response[key])
            || !matches!(request["constraints"]["maxHops"].as_u64(), Some(1 | 2))
        {
            return Err(format!("invalid localnet request or response at {index}"));
        }
        archived
            .claim(snapshot, request, response)
            .map_err(|e| format!("archived route {index}: {e}"))?;
        if request["kind"] == "EXACT_IN" {
            if request["sellAmount"] != "1000" || response["consumedIn"] != "1000" {
                return Err(format!("wrong archived ExactIn amount at {index}"));
            }
        } else {
            let clmm = response["routes"][0]["edges"][0]["protocol"] == "raydium-clmm-static";
            let target = if clmm { "17" } else { "100" };
            if request["buyAmount"] != target
                || request["maxSellAmount"] != "1000"
                || response["buyAmount"] != target
                || response["grossBuyAmount"] != target
            {
                return Err(format!("wrong archived ExactOut amount at {index}"));
            }
        }
    }
    let count = |protocol: &str| {
        archived
            .cells
            .iter()
            .filter(|(_, p, ..)| p == protocol)
            .count()
    };
    if archived.mixed.len() != 4
        || count("raydium-cpmm-creator") != 4
        || count("raydium-clmm-static") != 4
    {
        return Err("incomplete archived Raydium or mixed routes".into());
    }
    match (cases.len(), count("orca-whirlpools-static")) {
        (12, 0) => Ok(true),
        (16, 4) => Ok(false),
        _ => Err("incomplete or unexpected archived Orca routes".into()),
    }
}

#[test]
fn only_historical_bank_grids_can_add_synthetic_orca_requests() {
    let chain = "solana:localnet";
    let cpmm = "raydium-cpmm-creator";
    let clmm = "raydium-clmm-static";
    let orca = "orca-whirlpools-static";
    let snapshot = json!({"pools":[
        {"chain_key":chain,"pool_id":"p","protocol":cpmm,"token0":"a","token1":"b"},
        {"chain_key":chain,"pool_id":"q","protocol":clmm,"token0":"d","token1":"e"},
        {"chain_key":chain,"pool_id":"r","protocol":orca,"token0":"b","token1":"c"}
    ]});
    let mut cases = Vec::new();
    for ids in [vec![0usize], vec![1], vec![0, 2], vec![2]] {
        for zero in [true, false] {
            let mut pools = ids.clone();
            if !zero {
                pools.reverse();
            }
            let mut tokens = Vec::new();
            let mut edges = Vec::new();
            for id in pools {
                let pool = &snapshot["pools"][id];
                if tokens.is_empty() {
                    tokens.push(&pool[if zero { "token0" } else { "token1" }]);
                }
                let to = &pool[if zero { "token1" } else { "token0" }];
                tokens.push(to);
                edges.push(
                    json!({"pool_id":pool["pool_id"],"protocol":pool["protocol"],
                                  "to":to,"zero_for_one":zero}),
                );
            }
            let path = json!({"tokens":tokens,"edges":edges});
            for kind in ["EXACT_IN", "EXACT_OUT"] {
                let mut request = json!({"chainKey":chain,"kind":kind,"sellToken":tokens[0],
                    "buyToken":tokens.last(),"constraints":{"maxHops":ids.len()}});
                let mut response = request.clone();
                response["snapshotRef"] = json!({"block":{"chain_key":chain}});
                if kind == "EXACT_IN" {
                    request["sellAmount"] = json!("1000");
                    response["consumedIn"] = json!("1000");
                    response["routes"] = json!([{"path":path}]);
                } else {
                    let target = if ids == [1] { "17" } else { "100" };
                    request["buyAmount"] = json!(target);
                    request["maxSellAmount"] = json!("1000");
                    response["buyAmount"] = json!(target);
                    response["grossBuyAmount"] = json!(target);
                    response["routes"] = json!([path]);
                }
                cases.push(json!({"http_status":200,"request":request,"response":response}));
            }
        }
    }
    assert!(needs_orca_replay(&snapshot, &cases[..12]).unwrap());
    assert!(!needs_orca_replay(&snapshot, &cases).unwrap());
    for end in 13..16 {
        assert!(needs_orca_replay(&snapshot, &cases[..end]).is_err());
    }
    let mut duplicate = cases.clone();
    duplicate[15] = cases[13].clone();
    assert!(needs_orca_replay(&snapshot, &duplicate).is_err());
    for (pointer, value) in [
        ("/request/buyAmount", json!("101")),
        ("/response/sellToken", json!("b")),
        ("/response/routes/0/edges/0/zero_for_one", json!(true)),
        ("/response/routes/0/edges/0/pool_id", json!("p")),
    ] {
        let mut altered = cases.clone();
        *altered[15].pointer_mut(pointer).unwrap() = value;
        assert!(needs_orca_replay(&snapshot, &altered).is_err());
    }
}

struct BankPins {
    snapshot: String,
    quotes: String,
}

fn pinned_json(path: &Path, expected: &str) -> Check<Value> {
    let raw = fs::read(path).map_err(|e| e.to_string())?;
    if hex::encode(Sha256::digest(&raw)) != expected {
        return Err(format!("SHA-256 mismatch for {}", path.display()));
    }
    serde_json::from_slice(&raw).map_err(|e| e.to_string())
}

#[test]
fn captured_bank_pins_bind_raw_bytes_before_parsing() {
    let file = tempfile::NamedTempFile::new().unwrap();
    let pin = hex::encode(Sha256::digest(b"[]"));
    fs::write(file.path(), b"[]").unwrap();
    assert_eq!(pinned_json(file.path(), &pin).unwrap(), json!([]));
    fs::write(file.path(), b"[]\n").unwrap();
    assert!(pinned_json(file.path(), &pin).is_err());
    assert!(pinned_json(file.path(), "").is_err());
}

fn check_captured_sources(bank: &Snapshot, cases: &[Value]) -> Check<()> {
    let mut owners = BTreeMap::new();
    let base = &bank.reference;
    for case in cases {
        // The live owner can advance while the Router serves the grid, but
        // every use of one journal sequence must attest the exact same state.
        let owner = &case["owner_snapshot"];
        let reference = &case["response"]["snapshotRef"];
        if owner["reference"] != *reference {
            return Err("quoted reference does not match owner snapshot".into());
        }
        let source: xone_domain::SnapshotRef =
            serde_json::from_value(reference.clone()).map_err(|e| e.to_string())?;
        if let Some(previous) = owners.insert(source.journal_seq, owner) {
            if previous != owner {
                return Err("conflicting owner snapshots at one journal sequence".into());
            }
            continue;
        }
        let pools: Vec<xone_domain::Pool> =
            serde_json::from_value(owner["pools"].clone()).map_err(|e| e.to_string())?;
        Snapshot::validate_scope(
            &source,
            &pools,
            &base.owner_service,
            base.owner_assignment_version,
        )
        .map_err(|e| e.0)?;
        if source.block.chain_key != base.block.chain_key
            || source.scope_hash != base.scope_hash
            || source.adapter_set_hash != base.adapter_set_hash
            || source.journal_seq < base.journal_seq
            || source.block.number_or_slot < base.block.number_or_slot
            || (source.journal_seq == base.journal_seq && (&source != base || pools != bank.pools))
        {
            return Err("incompatible restarted quote source".into());
        }
    }
    Ok(())
}

#[test]
fn captured_quotes_require_one_owner_state_per_journal_sequence() {
    let bank: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let mut next = bank.reference.clone();
    next.journal_seq += 1;
    let row = json!({"response":{"snapshotRef":next},
                     "owner_snapshot":{"reference":next,"pools":bank.pools}});
    check_captured_sources(&bank, &[row.clone(), row.clone()]).unwrap();
    let mut altered = row.clone();
    altered["owner_snapshot"]["reference"]["block"]["hash"] = json!("other");
    assert!(check_captured_sources(&bank, std::slice::from_ref(&altered)).is_err());
    altered["response"]["snapshotRef"] = altered["owner_snapshot"]["reference"].clone();
    assert!(check_captured_sources(&bank, &[row.clone(), altered]).is_err());
    let mut changed = row.clone();
    changed["owner_snapshot"]["pools"][0]["reserve0"] = json!("123");
    assert!(check_captured_sources(&bank, &[row, changed]).is_err());
}

async fn replay_local_bank(directory: &Path, replay: &mut Replay) -> Check<()> {
    let state = directory.join("restarted-snapshot.json");
    let quotes = directory.join("restarted-quotes.json");
    let (snapshot, cases, api) = if let Some(pins) = &replay.captured_bank {
        let snapshot = pinned_json(&state, &pins.snapshot)?;
        let cases = pinned_json(&quotes, &pins.quotes)?;
        let bank: Snapshot = serde_json::from_value(snapshot.clone()).map_err(|e| e.to_string())?;
        check_captured_sources(&bank, cases.as_array().ok_or("expected quote array")?)?;
        (snapshot, cases, install_snapshot(bank, true)?)
    } else {
        let snapshot = load(&state)?;
        let api = install(&snapshot, true)?;
        (snapshot, load(&quotes)?, api)
    };
    let cases = cases.as_array().ok_or("expected quote array")?;
    let historical = needs_orca_replay(&snapshot, cases)?;
    if historical && replay.captured_bank.is_some() {
        return Err("captured Bank requires all 16 archived requests".into());
    }
    for (index, case) in cases.iter().enumerate() {
        let original = &case["response"]["snapshotRef"];
        let same_bank = original == &snapshot["reference"];
        let request = replay.local_request(case["request"].clone());
        if let Err(error) = replay
            .quote(
                &api,
                &request,
                &snapshot,
                if same_bank {
                    "LOCALNET_PREVIOUS_ROUTER"
                } else {
                    "ROUTER_ONLY"
                },
                same_bank.then_some(&case["response"]),
            )
            .await
        {
            replay
                .errors
                .push(json!({"index":index,"request":request,"error":error}));
        } else {
            replay.rows.last_mut().unwrap()["request_source_ref"] = original.clone();
        }
    }
    if historical {
        replay_missing_orca(&api, &snapshot, replay).await?;
    }
    if replay.cells.len() != 12 || replay.mixed.len() != 4 {
        return Err("expected 12 direct cells and four mixed paths".into());
    }
    Ok(())
}

async fn replay_missing_orca(api: &Api, snapshot: &Value, replay: &mut Replay) -> Check<()> {
    let orca = snapshot["pools"]
        .as_array()
        .ok_or("missing pools")?
        .iter()
        .find(|p| p["protocol"] == "orca-whirlpools-static")
        .ok_or("missing Orca pool")?;
    for zero in [true, false] {
        let (sell, buy) = if zero {
            (&orca["token0"], &orca["token1"])
        } else {
            (&orca["token1"], &orca["token0"])
        };
        for kind in ["EXACT_IN", "EXACT_OUT"] {
            let mut request = json!({"chainKey":"solana:localnet","kind":kind,
                    "sellToken":sell,"buyToken":buy,"constraints":{"maxHops":1},
                    "slippageBps":50,"verification":"FAST"});
            if kind == "EXACT_IN" {
                request["sellAmount"] = json!("1000");
            } else {
                request["buyAmount"] = json!("100");
                request["maxSellAmount"] = json!(u64::MAX.to_string());
            }
            let request = replay.local_request(request);
            if let Err(error) = replay
                .quote(api, &request, snapshot, "ROUTER_ONLY", None)
                .await
            {
                replay.errors.push(json!({"protocol":"orca-whirlpools-static","kind":kind,"zero":zero,"request":request,"error":error}));
            }
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires localnet restarted Bank and historical Router responses"]
async fn local_bank_grid() {
    run_local_bank(Mode::Quotes, None).await;
}

#[tokio::test]
#[ignore = "requires localnet restarted Bank and a new plan output path"]
async fn local_bank_plan_grid() {
    run_local_bank(Mode::Plans, None).await;
}

fn capture_pins() -> BankPins {
    BankPins {
        snapshot: env::var("XONE_LOCAL_BANK_SNAPSHOT_SHA256").expect("snapshot SHA-256"),
        quotes: env::var("XONE_LOCAL_BANK_QUOTES_SHA256").expect("quotes SHA-256"),
    }
}

#[tokio::test]
#[ignore = "requires pinned restarted Bank and all 16 captured localnet quotes"]
async fn captured_bank_grid() {
    run_local_bank(Mode::Quotes, Some(capture_pins())).await;
}

#[tokio::test]
#[ignore = "requires pinned restarted Bank, 16 captured quotes and a new plan output path"]
async fn captured_bank_plan_grid() {
    run_local_bank(Mode::Plans, Some(capture_pins())).await;
}

async fn run_local_bank(mode: Mode, captured_bank: Option<BankPins>) {
    let directory =
        PathBuf::from(env::var_os("XONE_LOCAL_BANK_REPORTS").expect("local Bank reports"));
    let source = if captured_bank.is_some() {
        "SOLANA_LOCALNET_CAPTURED_BANK"
    } else {
        "SOLANA_LOCALNET_RESTARTED_BANK"
    };
    let mut replay = Replay {
        mode,
        captured_bank,
        ..Replay::default()
    };
    if let Err(error) = replay_local_bank(&directory, &mut replay).await {
        replay.errors.push(json!({"error":error}));
    }
    replay.finish(source, 16);
}

#[test]
fn duplicate_or_reversed_request_cannot_complete_a_grid() {
    let mut replay = Replay::default();
    let snapshot = json!({"pools":[{"chain_key":"evm:1","protocol":"uniswap-v2","pool_id":"p","token0":"a","token1":"b"}]});
    let mut request = json!({"chainKey":"evm:1","kind":"EXACT_IN","sellToken":"a","buyToken":"b"});
    let quote = json!({"routes":[{"path":{"tokens":["a","b"],"edges":[{"pool_id":"p","protocol":"uniswap-v2","zero_for_one":true,"to":"b"}]}}]});
    replay.claim(&snapshot, &request, &quote).unwrap();
    assert_eq!(
        replay.claim(&snapshot, &request, &quote).unwrap_err(),
        "duplicate grid cell"
    );
    request["sellToken"] = json!("b");
    request["buyToken"] = json!("a");
    assert!(replay.claim(&snapshot, &request, &quote).is_err());
    assert_eq!(replay.cells.len(), 1);
}
