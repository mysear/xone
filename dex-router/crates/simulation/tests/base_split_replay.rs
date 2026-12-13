//! Cross-engine replay of the addressed Base split grid. Only the token ledger,
//! executor and explicitly identified fee accumulator are local models.
use revm::primitives::{keccak256, AccountInfo, Address, Bytes, B256, KECCAK_EMPTY, U256};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, env, fs, sync::atomic::Ordering, time::Instant};
use xone_simulation::{
    base_split_replay::replay,
    revm_backend::{BoundReadLimits, ExecutionControl, ExecutionLimits, ImageData},
};

const UNI: &str = "0xd0b53d9277642d899df5c87a3966a349a798f224";
const WETH: &str = "0x4200000000000000000000000000000000000006";
const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
// Canonical digest of the six address -> runtime SHA256 pairs executed by
// both directions at Base 63180533 (pool, implementation and fee dependencies).
const RUNTIMES: &str = "d1ac0e6ae59fc9bd4d3b1155c1658b64fc1bd3106c9e9ee0385ee55b89bbf258";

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
    }
}

#[test]
#[ignore = "requires base_execution.py --require-http --revm-input"]
fn archived_splits_match_ganache_and_reject_incomplete_state() {
    let raw = fs::read(env::var_os("XONE_BASE_REVM_INPUT").unwrap()).unwrap();
    let input: Value = serde_json::from_slice(&raw).unwrap();
    let grid_bytes = fs::read(env::var_os("XONE_BASE_REVM_GRID").unwrap()).unwrap();
    assert_eq!(input["grid_sha256"], digest(&grid_bytes));
    let grid: Value = serde_json::from_slice(&grid_bytes).unwrap();
    let sources = grid["rows"].as_array().unwrap();
    let job = &input["job"];
    let block = &job["block"];
    let reference = &input["ganache"];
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
    assert_eq!((calls.len(), expected.len(), sources.len()), (4, 4, 4));
    for ((call, row), source) in calls.iter().zip(expected).zip(sources) {
        check_grid_row(source, job, call, row);
        let zero = call["zero"].as_bool().unwrap();
        assert!(seen.insert((zero, call["exact"].as_bool().unwrap())));
        assert_eq!(
            xone_domain::hash(&row["executed_runtime_sha256"]).unwrap(),
            RUNTIMES
        );
        for (address, digest) in row["executed_runtime_sha256"].as_object().unwrap() {
            assert_eq!(digest, &input["runtime_sha256"][address]);
        }
        let mut image = archived.clone();
        let defaults = &row["zero_initialized_fee_growth"];
        if zero {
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
        if !zero {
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
            .remove(&(UNI.parse().unwrap(), U256::ZERO))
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
        let rehashed = xone_domain::hash(&("base-v3-split/1", &*bound)).unwrap();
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
        if !zero {
            actual["rejected"]
                .as_array_mut()
                .unwrap()
                .push(json!("missing_fee_growth"));
        }
        rows.push(actual);
    }
    assert_eq!(sensitivity_count, 4);
    let report = json!({"scope":"BASE_ARCHIVED_SHANGHAI_REVM","block":block,"input_sha256":digest(&raw),
        "grid_sha256":input["grid_sha256"],"rows":rows,"synthetic_erc20":true,"production":false,
        "transactions_submitted":false,"passed":true,"sensitivity_count":sensitivity_count});
    let mut output = fs::File::create_new(env::var_os("XONE_BASE_REVM_OUTPUT").unwrap()).unwrap();
    serde_json::to_writer_pretty(&mut output, &report).unwrap();
}
