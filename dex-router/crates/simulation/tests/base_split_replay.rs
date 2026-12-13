//! Cross-engine replay of the addressed Base grids. Only the token ledger,
//! executor and explicitly identified fee accumulator are local models.
use revm::primitives::{keccak256, AccountInfo, Address, Bytes, B256, KECCAK_EMPTY, U256};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, env, fs, sync::atomic::Ordering, time::Instant};
use xone_simulation::{
    base_split_replay::{replay, replay_slipstream},
    revm_backend::{BoundReadLimits, ExecutionControl, ExecutionLimits, ImageData},
};

const UNI: &str = "0xd0b53d9277642d899df5c87a3966a349a798f224";
const SLIP: &str = "0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59";
const WETH: &str = "0x4200000000000000000000000000000000000006";
const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
// Canonical digest of the six address -> runtime SHA256 pairs executed by
// both directions at Base 63180533 (pool, implementation and fee dependencies).
const RUNTIMES: &str = "d1ac0e6ae59fc9bd4d3b1155c1658b64fc1bd3106c9e9ee0385ee55b89bbf258";
const SINGLE_RUNTIMES: &str = "8d69af551f15aaab8b5cb9c893f058045813fd5d5df9eae12146f7b7bf607bfb";
const SINGLE_ACCOUNTS: &str = "10a8b90a3d9a5fcb02673134cd15b30b254d7b2af872456ccf7d798920e4cf17";

fn text(value: &Value) -> &str {
    value.as_str().unwrap()
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn slot(owner: Address, index: U256) -> U256 {
    let mut encoded = [0; 64];
    encoded[12..32].copy_from_slice(owner.as_slice());
    encoded[32..].copy_from_slice(&index.to_be_bytes::<32>());
    U256::from_be_slice(keccak256(encoded).as_slice())
}

fn install(image: &mut ImageData, address: Address, runtime: &Value, expected: &Value) {
    let code = hex::decode(text(runtime).strip_prefix("0x").unwrap()).unwrap();
    assert!(!code.is_empty());
    assert_eq!(digest(&code), text(expected));
    let code_hash = keccak256(&code);
    let info = AccountInfo {
        balance: U256::ZERO,
        nonce: 1,
        code_hash,
        code: None,
    };
    if let Some(previous) = image.accounts.insert(address, Some(info.clone())) {
        assert_eq!(previous, Some(info));
    }
    image.bytecodes.insert(code_hash, Bytes::from(code));
}

fn archive(input: &Value) -> ImageData {
    let job = &input["job"];
    let reference = &input["ganache"];
    assert_eq!(job["tokens"], json!([WETH, USDC]));
    let executor: Address = text(&reference["executor"]["target"]).parse().unwrap();
    let mut image = ImageData::default();
    for account in job["accounts"].as_array().unwrap() {
        let addr = text(&account["address"]).to_ascii_lowercase();
        let address = addr.parse().unwrap();
        if addr == WETH || addr == USDC || address == executor || account["code"] == "0x" {
            continue;
        }
        install(
            &mut image,
            address,
            &account["code"],
            &input["runtime_sha256"][&addr],
        );
        assert_eq!(
            image.accounts[&address].as_ref().unwrap().code_hash,
            text(&account["codeHash"]).parse::<B256>().unwrap()
        );
        for pair in account["storage"].as_array().unwrap() {
            let key = text(&pair[0]).parse().unwrap();
            let value = text(&pair[1]).parse().unwrap();
            if let Some(previous) = image.storage.insert((address, key), value) {
                assert_eq!(previous, value, "conflicting archived storage at {addr}");
            }
        }
    }
    assert_eq!(
        image.accounts.len(),
        input["runtime_sha256"].as_object().unwrap().len()
    );
    install(
        &mut image,
        executor,
        &input["executor_runtime"],
        &reference["executor"]["code_sha256"],
    );
    for index in 0u64..4 {
        image
            .storage
            .insert((executor, U256::from(index)), U256::ZERO);
    }
    for token in [WETH, USDC] {
        let token = token.parse().unwrap();
        install(
            &mut image,
            token,
            &input["ledger_runtime"],
            &reference["ledger_sha256"],
        );
        for pool in job["pools"].as_array().unwrap() {
            let key = slot(text(pool).parse().unwrap(), U256::ZERO);
            assert!(image
                .storage
                .insert((token, key), U256::from(1) << 160)
                .is_none());
        }
    }
    let caller = text(&job["origin"]).parse().unwrap();
    let eoa = AccountInfo {
        balance: U256::from(1_000_000_000_000_000_000u64),
        nonce: 0,
        code_hash: KECCAK_EMPTY,
        code: None,
    };
    assert!(image.accounts.insert(caller, Some(eoa)).is_none());
    assert!(image.accounts.insert(Address::ZERO, None).is_none());
    image
}

fn limits() -> ExecutionLimits {
    ExecutionLimits {
        reads: BoundReadLimits {
            max_reads: 2048,
            max_bytes: 2 << 20,
        },
        max_gas_limit: 12_000_000,
        max_instructions: 2_000_000,
        max_input_bytes: 1024,
        max_memory_bytes: 16 << 20,
    }
}

fn check_grid_row(source: &Value, job: &Value, call: &Value, row: &Value) {
    let quote = &source["response"];
    let request = &source["request"];
    assert_eq!(request["caller"], job["origin"]);
    assert_eq!(request["recipient"], job["recipient"]);
    assert_eq!(quote["snapshotRef"]["block"], job["block"]);
    assert_eq!(quote["quoteId"], row["quote_id"]);
    assert_eq!(quote["planHash"], row["plan_hash"]);
    assert_eq!(quote["consumedIn"], row["spent"]);
    assert_eq!(quote["grossBuyAmount"], row["received"]);
    assert_eq!(source["bound"], call["bound"]);
    assert_eq!(source["bound"]["transaction"]["data"], row["call_data"]);
    assert_eq!(source["bound"]["plan_hash"], row["plan_hash"]);
    let amount = if call["exact"].as_bool().unwrap() {
        "maxSellAmount"
    } else {
        "sellAmount"
    };
    assert_eq!(request[amount], call["budget"]);
    for (name, evidence) in [
        ("build", "http_build_hash"),
        ("fundingBuild", "mock_funding_build_hash"),
        ("simulationBuild", "mock_simulation_build_hash"),
        ("feeBuild", "mock_fee_build_hash"),
    ] {
        let mut build = source[name].clone();
        let commitment = build.as_object_mut().unwrap().remove("buildHash").unwrap();
        assert_eq!(commitment, xone_domain::hash(&build).unwrap());
        assert_eq!(commitment, row[evidence]);
        assert_eq!(build["quoteId"], quote["quoteId"]);
        assert_eq!(build["planHash"], quote["planHash"]);
        assert_eq!(build["binding"], call["bound"]);
        assert_eq!(build["transaction"], call["bound"]["transaction"]);
        if job["slipstreamOnly"] == true {
            assert_eq!(build["executionAdapterVersion"], "xone-base-slipstream/1");
        }
    }
}

#[test]
#[ignore = "requires base_execution.py --require-http --revm-input"]
fn archived_splits_match_ganache_and_reject_incomplete_state() {
    check_archive(false);
}

#[test]
#[ignore = "requires base_slipstream.py --revm-input"]
fn archived_slipstream_matches_ganache() {
    check_archive(true);
}

fn same_pool_delta(actual: &Value, expected: &Value) -> bool {
    actual.as_object().is_some_and(|delta| !delta.is_empty()) && actual == expected
}

fn check_single_delta(actual: &Value, row: &Value, image: &ImageData) {
    let delta = &actual["pool_storage_delta"];
    let reference = &row["pool_storage_delta"];
    assert!(same_pool_delta(delta, reference));
    let pool = SLIP.parse().unwrap();
    for (key, change) in delta.as_object().unwrap() {
        let (address, slot) = key.split_once(':').unwrap();
        assert_eq!(address, SLIP);
        let index: U256 = slot.parse().unwrap();
        assert_eq!(slot, format!("{index:#066x}"));
        assert_eq!(change.as_array().unwrap().len(), 2);
        assert_eq!(change[0], image.storage[&(pool, index)].to_string());
        assert_ne!(change[0], change[1]);
        assert!(row["storage_writes"]
            .as_array()
            .unwrap()
            .contains(&json!(key)));
    }
    let key = delta.as_object().unwrap().keys().next().unwrap();
    let mut forged = reference.clone();
    forged[key][1] = delta[key][0].clone();
    assert!(!same_pool_delta(delta, &forged));
    forged.as_object_mut().unwrap().remove(key);
    assert!(!same_pool_delta(delta, &forged));
}

fn check_archive(single: bool) {
    let raw = fs::read(env::var_os("XONE_BASE_REVM_INPUT").unwrap()).unwrap();
    let input: Value = serde_json::from_slice(&raw).unwrap();
    let grid_bytes = fs::read(env::var_os("XONE_BASE_REVM_GRID").unwrap()).unwrap();
    assert_eq!(input["grid_sha256"], digest(&grid_bytes));
    let grid: Value = serde_json::from_slice(&grid_bytes).unwrap();
    let sources = grid["rows"].as_array().unwrap();
    let job = &input["job"];
    let block = &job["block"];
    let reference = &input["ganache"];
    assert_eq!(job["slipstreamOnly"] == true, single);
    if single {
        assert_eq!(job["pools"], json!([SLIP]));
        assert_eq!(reference["scope"], "BASE_ARCHIVED_SINGLE_SLIPSTREAM");
        assert_eq!(
            xone_domain::hash(&job["accounts"]).unwrap(),
            SINGLE_ACCOUNTS
        );
    }
    assert_eq!(
        block["hash"],
        "0x1dfa68bc932bef7579dc936e2f1f1a4a836016701d1aa47c430fc76ef2617484"
    );
    assert_eq!(block["number_or_slot"], 63180533);
    assert_eq!(block["timestamp_ms"], 1795826482000u64);
    assert_eq!(*block, reference["block"]);
    assert_eq!(reference["passed"], true);
    assert_eq!(reference["production"], false);
    assert_eq!(reference["transactions_submitted"], false);
    assert_eq!(reference["grid_sha256"], input["grid_sha256"]);
    let origin = text(&job["origin"]);
    let recipient = text(&job["recipient"]);
    let caller = origin.parse().unwrap();
    let executor = text(&reference["executor"]["target"]).parse().unwrap();
    let allowance = slot(executor, slot(caller, U256::from(1)));
    let ledger = text(&reference["ledger_sha256"]);
    let archived = archive(&input);
    let mut seen = BTreeSet::new();
    let mut rows = Vec::new();
    let mut sensitivity_count = 0;
    let calls = job["calls"].as_array().unwrap();
    let expected = reference["rows"].as_array().unwrap();
    let count = if single { 16 } else { 4 };
    assert_eq!([calls.len(), expected.len(), sources.len()], [count; 3]);
    for ((call, row), source) in calls.iter().zip(expected).zip(sources) {
        check_grid_row(source, job, call, row);
        let zero = call["zero"].as_bool().unwrap();
        let exact = call["exact"].as_bool().unwrap();
        let req = &source["request"];
        let bps = u16::try_from(req["slippageBps"].as_u64().unwrap()).unwrap();
        let mut divisor = 1;
        if single {
            let full: u64 = match (zero, exact) {
                (true, false) => 900_000_000_000_000_000,
                (true, true) => 1_500_000_000,
                (false, false) => 350_000_000,
                (false, true) => 210_000_000_000_000_000,
            };
            let fixed_amount = if exact {
                assert_eq!(req["buyAmount"], row["received"]);
                assert_eq!(req["buyAmount"], call["bound"]["min_output"]);
                &req["buyAmount"]
            } else {
                assert_eq!(req["sellAmount"], row["spent"]);
                assert_eq!(req["sellAmount"], call["bound"]["max_input"]);
                &req["sellAmount"]
            };
            let fixed: u64 = text(fixed_amount).parse().unwrap();
            divisor = [1, 10, 100]
                .into_iter()
                .find(|d| full / d == fixed)
                .unwrap();
            assert!(bps == 0 || (bps == 50 && divisor == 10));
            assert_eq!(req["kind"], if exact { "EXACT_OUT" } else { "EXACT_IN" });
            assert_eq!(req["sellToken"], if zero { WETH } else { USDC });
            assert_eq!(req["buyToken"], if zero { USDC } else { WETH });
        } else {
            assert_eq!(bps, 0);
        }
        assert!(seen.insert((zero, exact, divisor, bps)));
        assert_eq!(
            xone_domain::hash(&row["executed_runtime_sha256"]).unwrap(),
            if single { SINGLE_RUNTIMES } else { RUNTIMES }
        );
        for (address, digest) in row["executed_runtime_sha256"].as_object().unwrap() {
            assert_eq!(digest, &input["runtime_sha256"][address]);
        }
        let mut image = archived.clone();
        let defaults = &row["zero_initialized_fee_growth"];
        if zero || single {
            assert_eq!(*defaults, json!([]));
        } else {
            assert_eq!(*defaults, json!([format!("{UNI}:0x{:064x}", 2)]));
            assert!(image
                .storage
                .insert((UNI.parse().unwrap(), U256::from(2)), U256::ZERO)
                .is_none());
        }
        let (sell, buy) = if zero { (WETH, USDC) } else { (USDC, WETH) };
        let sell = sell.parse().unwrap();
        let buy = buy.parse().unwrap();
        let approved: U256 = text(&call["bound"]["allowance"]["amount"]).parse().unwrap();
        image.storage.insert((sell, allowance), approved);
        image.storage.insert(
            (sell, slot(caller, U256::ZERO)),
            text(&call["budget"]).parse().unwrap(),
        );
        image.storage.insert(
            (buy, slot(recipient.parse().unwrap(), U256::ZERO)),
            U256::ZERO,
        );

        let run = |state: ImageData, request: &Value, budget, control| {
            if single {
                return replay_slipstream(
                    state, block, request, origin, recipient, ledger, bps, budget, control,
                );
            }
            replay(
                state, block, request, origin, recipient, ledger, budget, control,
            )
        };
        let mut actual = run(image.clone(), call, limits(), ExecutionControl::default()).unwrap();
        let settlements = [
            "binding_hash",
            "spent",
            "received",
            "unspent",
            "allowance_before",
            "allowance_after",
            "call_result",
            "legs",
        ];
        for field in settlements {
            assert_eq!(actual[field], row[field], "{field}");
        }
        for field in ["production", "verified", "submitted"] {
            assert_eq!(actual[field], false);
        }
        assert!(actual["gas_used"].as_u64().unwrap() > 21_000);
        assert!(actual["storage_reads"].as_u64().unwrap() > 0);
        assert_eq!(text(&actual["state_delta_sha256"]).len(), 64);

        let reject = |state, request: &Value| {
            run(state, request, limits(), ExecutionControl::default()).unwrap_err();
        };
        if single {
            check_single_delta(&actual, row, &image);
            let mut wrong = call.clone();
            let binding = &mut wrong["bound"];
            binding["executor"]["code_sha256"] = json!("00".repeat(32));
            binding["binding_hash"] = json!("");
            binding["binding_hash"] =
                json!(xone_domain::hash(&("base-slipstream/1", &*binding)).unwrap());
            reject(image.clone(), &wrong);
            replay(
                image.clone(),
                block,
                call,
                origin,
                recipient,
                ledger,
                limits(),
                ExecutionControl::default(),
            )
            .unwrap_err();
            replay_slipstream(
                image.clone(),
                block,
                call,
                origin,
                recipient,
                ledger,
                if bps == 0 { 50 } else { 0 },
                limits(),
                ExecutionControl::default(),
            )
            .unwrap_err();
            actual["slippage_bps"] = json!(bps);
        } else if !zero {
            // This accumulator is not in the historical proof. Explicitly
            // exercise ordinary and wrapping growth without asserting its value.
            let key = (UNI.parse().unwrap(), U256::from(2));
            let mut missing = image.clone();
            assert_eq!(missing.storage.remove(&key), Some(U256::ZERO));
            reject(missing, call);
            let mut probes = Vec::new();
            for start in [U256::from(1), U256::MAX] {
                let mut alternate = image.clone();
                alternate.storage.insert(key, start);
                let result = run(alternate, call, limits(), ExecutionControl::default()).unwrap();
                for field in settlements {
                    assert_eq!(result[field], actual[field], "{field} at {start}");
                }
                probes.push(
                    json!({"initial":start.to_string(),"gas_used":result["gas_used"],
                                    "state_delta_sha256":result["state_delta_sha256"]}),
                );
                sensitivity_count += 1;
            }
            actual["fee_growth_sensitivity"] = json!(probes);
        }
        let mut wrong = call.clone();
        wrong["legs"][0]["sold"] = json!("1");
        reject(image.clone(), &wrong);
        let mut wrong = call.clone();
        wrong["bound"]["binding_hash"] = json!("00".repeat(32));
        reject(image.clone(), &wrong);
        let mut missing = image.clone();
        assert!(missing
            .storage
            .remove(&(
                (if single { SLIP } else { UNI }).parse().unwrap(),
                U256::ZERO
            ))
            .is_some());
        reject(missing, call);
        let mut missing = image.clone();
        let hash = missing.accounts[&executor].as_ref().unwrap().code_hash;
        missing.bytecodes.remove(&hash).unwrap();
        reject(missing, call);
        let mut short = image.clone();
        short
            .storage
            .insert((sell, allowance), approved - U256::from(1));
        reject(short, call);
        let mut expired = call.clone();
        let last = block["timestamp_ms"].as_u64().unwrap() / 1000 - 1;
        expired["deadline"] = json!(last);
        let bound = &mut expired["bound"];
        let calldata = text(&bound["transaction"]["data"]);
        let updated = format!("{}{:064x}", &calldata[..calldata.len() - 64], last);
        bound["transaction"]["data"] = json!(updated);
        bound["binding_hash"] = json!("");
        let domain = if single {
            "base-slipstream/1"
        } else {
            "base-v3-split/1"
        };
        let rehashed = xone_domain::hash(&(domain, &*bound)).unwrap();
        bound["binding_hash"] = json!(rehashed);
        reject(image.clone(), &expired);
        let mut low = limits();
        low.reads.max_reads = 1;
        run(image.clone(), call, low, ExecutionControl::default()).unwrap_err();
        let cancelled = ExecutionControl::default();
        cancelled.cancellation.store(true, Ordering::Release);
        run(image.clone(), call, limits(), cancelled).unwrap_err();
        run(
            image,
            call,
            limits(),
            ExecutionControl {
                deadline: Some(Instant::now()),
                ..Default::default()
            },
        )
        .unwrap_err();
        actual["zero_initialized_fee_growth"] = defaults.clone();
        actual["rejected"] = json!([
            "amount",
            "binding",
            "storage",
            "runtime",
            "allowance",
            "expired",
            "reads",
            "cancelled",
            "deadline"
        ]);
        if single {
            actual["rejected"].as_array_mut().unwrap().extend([
                json!("pool_delta"),
                json!("rehashed_executor"),
                json!("wrong_adapter"),
                json!("slippage"),
            ]);
        } else if !zero {
            actual["rejected"]
                .as_array_mut()
                .unwrap()
                .push(json!("missing_fee_growth"));
        }
        rows.push(actual);
    }
    assert_eq!(sensitivity_count, if single { 0 } else { 4 });
    let scope = if single {
        "BASE_ARCHIVED_SLIPSTREAM_SHANGHAI_REVM"
    } else {
        "BASE_ARCHIVED_SHANGHAI_REVM"
    };
    let report = json!({"scope":scope,"block":block,"input_sha256":digest(&raw),
        "grid_sha256":input["grid_sha256"],"rows":rows,"synthetic_erc20":true,"production":false,
        "transactions_submitted":false,"passed":true,"sensitivity_count":sensitivity_count});
    let mut output = fs::File::create_new(env::var_os("XONE_BASE_REVM_OUTPUT").unwrap()).unwrap();
    serde_json::to_writer_pretty(&mut output, &report).unwrap();
}
