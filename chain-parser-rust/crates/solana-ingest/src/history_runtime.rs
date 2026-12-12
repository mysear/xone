//! Normal public history RPC worker. Network I/O never holds the online actor.
use crate::{
    checkpoint_remote::Remote,
    history_projection,
    history_queue::*,
    history_transaction,
    rpc::{build_client, provider_deadline},
    store::Store,
    stream::advance_inner_stack_height,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use futures_util::{stream, Stream, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::{poll_fn, Future},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::sync::{mpsc, watch, OnceCell, OwnedSemaphorePermit, Semaphore};
use xone_config::ConfigSnapshot;
use xone_domain::{err, Result};
const MAX_HISTORY_TRANSACTION_VERSION: u64 = 1;
const HISTORY_PAGE_RPC_CONCURRENCY: usize = 4;
const MAX_PAGE_PROOF_RESERVE_BYTES: usize = 32 << 10;
const RPC_RESPONSE_LIMIT: &str = "HISTORY_RPC_RESPONSE_LIMIT";
const PAGE_VERIFICATION: &str = "PUBLIC_RPC_FINALIZED_TRANSACTIONS_META_SIGNATURES_RAW_V2";
const CLOSING_HEAD_COLLECTION_TIME: Duration = Duration::from_millis(5);
const RESTORE_MAX_PAGES: usize = 8;
const RESTORE_MAX_BYTES: usize = 64 << 20;
const RESTORE_PARALLEL_READS: usize = 4;
const RESTORE_TIMEOUT: Duration = Duration::from_secs(30);

fn supported_transaction_version(transaction: &Value, advertised: u64) -> bool {
    let config = &transaction["transaction"]["message"]["transactionConfig"];
    match transaction.get("version") {
        None => advertised == 0 && config.is_null(),
        Some(version) if version == "legacy" => config.is_null(),
        Some(version) => version.as_u64().is_some_and(|n| {
            n <= advertised
                && if n == 1 {
                    history_transaction::config(config).is_some()
                } else {
                    config.is_null()
                }
        }),
    }
}

#[cfg(test)]
mod transaction_version_tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn public_mainnet_block_preserves_legacy_v0_and_v1_transactions() {
        let source =
            include_bytes!("../../../test/fixtures/solana/mainnet-get-block-v1-476473874.json.gz");
        let slot = 476473874;
        let mut receipt = RpcReceipt {
            method: "getBlock".into(),
            params: json!([slot, {"transactionDetails":"full","maxSupportedTransactionVersion":1}]),
            response: Vec::new(),
        };
        flate2::read::GzDecoder::new(&source[..])
            .read_to_end(&mut receipt.response)
            .expect("decompress the public getBlock response");
        let body = value(&receipt).expect("decode the public getBlock response");
        let block = &body;
        assert_eq!(
            block["blockhash"],
            "E8YDD3gXKBftB5DKgBaX9JHboUaurcVQTNzyeCgWZcZT"
        );
        assert_eq!(block["parentSlot"], 476473873);
        let transactions =
            block_transactions(&json!({"maxSupportedTransactionVersion": 1}), block).unwrap();
        assert_eq!(transactions.len(), 207);
        let compact = rpc_result(history_projection::block_reply(&receipt.response).unwrap())
            .expect("decode the compact proof from the same receipt");
        let compact_transactions = block_transactions(&receipt.params[1], &compact).unwrap();
        assert_eq!(compact_transactions.len(), transactions.len());
        let original = restore_block_contents(transactions, &|| false).unwrap();
        let projected = restore_block_contents(compact_transactions, &|| false).unwrap();
        assert!(original == projected);
        let mut changed = compact_transactions.to_vec();
        let fee = changed[0]["meta"]["fee"].as_u64().unwrap();
        changed[0]["meta"]["fee"] = json!(fee + 1);
        let changed = restore_block_contents(&changed, &|| false).unwrap();
        assert_eq!(changed.signatures, original.signatures);
        assert_ne!(changed.transactions, original.transactions);
        let mut mismatched_lookup = compact.clone();
        let loaded = mismatched_lookup["transactions"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find_map(|tx| {
                let loaded = tx["meta"]["loadedAddresses"]["readonly"].as_array_mut()?;
                (!loaded.is_empty()).then_some(loaded)
            })
            .expect("the public block contains a transaction with readonly lookup accounts");
        loaded.pop();
        assert_eq!(
            block_transactions(&receipt.params[1], &mismatched_lookup)
                .unwrap_err()
                .0,
            "HISTORY_TRANSACTION_ADDRESS_LOOKUPS"
        );
        let mut invalid_program = compact.clone();
        let instruction = invalid_program["transactions"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find_map(|tx| {
                tx["transaction"]["message"]["instructions"]
                    .as_array_mut()?
                    .first_mut()
            })
            .expect("the public block contains an instruction");
        instruction["programIdIndex"] = json!(256);
        assert_eq!(
            block_transactions(&receipt.params[1], &invalid_program)
                .unwrap_err()
                .0,
            "HISTORY_TRANSACTION_INSTRUCTION"
        );
        let mut invalid_inner = compact.clone();
        let group = invalid_inner["transactions"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find_map(|tx| tx["meta"]["innerInstructions"].as_array_mut()?.first_mut())
            .expect("the public block contains inner instructions");
        group["index"] = json!(256);
        assert_eq!(
            block_transactions(&receipt.params[1], &invalid_inner)
                .unwrap_err()
                .0,
            "HISTORY_TRANSACTION_INSTRUCTION"
        );
        for (small, full) in compact_transactions.iter().zip(transactions) {
            assert_eq!(small["version"], full["version"]);
            assert_eq!(
                small["transaction"]["signatures"],
                full["transaction"]["signatures"]
            );
            assert_eq!(small["meta"]["fee"], full["meta"]["fee"]);
        }
        for (version, count) in [(json!("legacy"), 62), (json!(0), 66), (json!(1), 79)] {
            assert_eq!(
                transactions
                    .iter()
                    .filter(|tx| tx["version"] == version)
                    .count(),
                count
            );
        }
        let witnesses = include_bytes!(
            "../../../test/fixtures/solana/mainnet-get-block-signatures-476473874.json.gz"
        );
        let witnesses: Value =
            serde_json::from_reader(flate2::read::GzDecoder::new(&witnesses[..]))
                .expect("decode the public signature responses");
        assert_eq!(witnesses["slot"], slot);
        assert_eq!(witnesses["request"]["params"][0], slot);
        assert_eq!(witnesses["request"]["params"][1]["commitment"], "finalized");
        assert_eq!(
            witnesses["request"]["params"][1]["transactionDetails"],
            "signatures"
        );
        let expected_header = header(slot, block, u64::MAX).unwrap();
        assert_eq!(header(slot, &compact, u64::MAX).unwrap(), expected_header);
        let (fetched, _) = fetched_block_header(slot, &receipt, u64::MAX).unwrap();
        assert_eq!(
            (fetched.hash, fetched.parent_slot, fetched.parent_hash),
            expected_header
        );
        assert!(fetched.transactions.is_null());
        let observations = witnesses["observations"].as_array().unwrap();
        assert_eq!(observations.len(), 3);
        for observation in observations {
            let raw = observation["response"].as_str().unwrap();
            let witnessed = value(&RpcReceipt {
                method: "getBlock".into(),
                params: witnesses["request"]["params"].clone(),
                response: raw.as_bytes().to_vec(),
            })
            .unwrap();
            assert_eq!(header(slot, &witnessed, u64::MAX).unwrap(), expected_header);
            verify_block_signatures(transactions, &witnessed["signatures"]).unwrap();
            verify_block_signatures(compact_transactions, &witnessed["signatures"]).unwrap();
        }
        let mut legacy_body = transactions
            .iter()
            .find(|tx| tx["version"] == "legacy")
            .unwrap()
            .clone();
        legacy_body["transaction"]["message"]["recentBlockhash"] =
            json!(bs58::encode([7; 32]).into_string());
        let mut lookup_body = transactions
            .iter()
            .find(|tx| {
                tx["version"] == 0
                    && tx["transaction"]["message"]["addressTableLookups"]
                        .as_array()
                        .is_some_and(|lookups| !lookups.is_empty())
            })
            .unwrap()
            .clone();
        lookup_body["transaction"]["message"]["addressTableLookups"][0]["accountKey"] =
            json!(bs58::encode([8; 32]).into_string());
        let mut v1_body = transactions
            .iter()
            .find(|tx| tx["version"] == 1)
            .unwrap()
            .clone();
        let config = &mut v1_body["transaction"]["message"]["transactionConfig"];
        let priority = config["priorityFee"].as_u64().unwrap_or_default();
        config["priorityFee"] = json!(priority ^ 1);
        for changed in [legacy_body, lookup_body, v1_body] {
            let signatures = json!([changed["transaction"]["signatures"][0]]);
            assert_eq!(
                verify_block_signatures(&[changed], &signatures)
                    .unwrap_err()
                    .0,
                "HISTORY_TRANSACTION_SIGNATURE_INVALID"
            );
        }
        let mut oversized = transactions
            .iter()
            .find(|tx| {
                tx["version"] == 1
                    && tx["transaction"]["message"]["instructions"]
                        .as_array()
                        .is_some_and(|instructions| !instructions.is_empty())
            })
            .unwrap()
            .clone();
        oversized["transaction"]["message"]["instructions"][0]["accounts"] = json!(vec![0; 256]);
        let signatures = json!([oversized["transaction"]["signatures"][0]]);
        assert_eq!(
            verify_block_signatures(&[oversized], &signatures)
                .unwrap_err()
                .0,
            "HISTORY_TRANSACTION_SIGNED_MESSAGE"
        );
        let mut reordered: Vec<_> = transactions
            .iter()
            .map(|tx| tx["transaction"]["signatures"][0].clone())
            .collect();
        reordered.swap(0, 1);
        assert_eq!(
            verify_block_signatures(transactions, &Value::Array(reordered))
                .unwrap_err()
                .0,
            "HISTORY_TRANSACTION_SIGNATURE_MISMATCH"
        );
        let duplicated = vec![transactions[0].clone(), transactions[0].clone()];
        let signature = &transactions[0]["transaction"]["signatures"][0];
        assert_eq!(
            verify_block_signatures(&duplicated, &json!([signature, signature]))
                .unwrap_err()
                .0,
            "HISTORY_TRANSACTION_SIGNATURE_MISMATCH"
        );
        let mut legacy = transactions
            .iter()
            .find(|tx| tx["version"] == "legacy")
            .unwrap()
            .clone();
        legacy.as_object_mut().unwrap().remove("version");
        let old_block = json!({"transactions": [legacy]});
        let old_transactions = block_transactions(&json!({}), &old_block).unwrap();
        assert_eq!(old_transactions.len(), 1);
        verify_block_signatures(
            old_transactions,
            &json!([legacy["transaction"]["signatures"][0]]),
        )
        .unwrap();
        for version in [0, 2] {
            assert_eq!(
                block_transactions(&json!({"maxSupportedTransactionVersion": version}), block)
                    .unwrap_err()
                    .0,
                "HISTORY_TRANSACTION_VERSION"
            );
        }
    }

    #[test]
    fn compact_and_full_block_validation_match_for_invalid_facts() {
        let signature = bs58::encode([9u8; 64]).into_string();
        let tx = json!({
            "version": 1,
            "transaction": {
                "message": {
                    "header": {"numRequiredSignatures": 1, "numReadonlySignedAccounts": 0,
                               "numReadonlyUnsignedAccounts": 0},
                    "accountKeys": [bs58::encode([1u8; 32]).into_string()],
                    "recentBlockhash": bs58::encode([2u8; 32]).into_string(),
                    "instructions": [],
                    "transactionConfig": {"computeUnitLimit": 300000},
                },
                "signatures": [signature],
            },
            "meta": {"err": null, "fee": 5000, "preBalances": [6000], "postBalances": [1000],
                     "logMessages": ["keep the exact raw receipt"], "returnData": null,
                     "computeUnitsConsumed": 100, "costUnits": 200, "status": {"Ok": null}},
        });
        for (path, bad) in [
            ("/version", json!(2)),
            ("/version", Value::Null),
            ("/transaction/message", json!([])),
            (
                "/transaction/message/transactionConfig",
                json!("not an object"),
            ),
            ("/transaction/signatures", json!([])),
            ("/transaction/signatures/0", json!("too short")),
            ("/transaction/message/header/numRequiredSignatures", json!(2)),
            ("/transaction/message/header/numReadonlySignedAccounts", json!(1)),
            ("/transaction/message/header/numReadonlyUnsignedAccounts", json!(1)),
            ("/transaction/message/accountKeys/0", json!("invalid")),
            ("/transaction/message/recentBlockhash", json!("invalid")),
            ("/meta", Value::Null),
            ("/meta/fee", json!("5000")),
            ("/meta/postBalances", json!([])),
            ("/meta/logMessages", json!([1])),
            ("/meta/returnData", json!({"programId": bs58::encode([1u8; 32]).into_string(),
                                       "data": ["*", "base64"]})),
            ("/meta/computeUnitsConsumed", json!(-1)),
            ("/meta/costUnits", json!("200")),
            ("/meta/err", json!(false)),
            ("/meta/status", json!({"Err": "AccountNotFound"})),
            ("/meta/status", json!({"Ok": null, "unknown": null})),
        ] {
            let mut bad_tx = tx.clone();
            *bad_tx.pointer_mut(path).unwrap() = bad;
            let reply = serde_json::to_vec(&json!({
                "jsonrpc":"2.0", "id":1, "result":{"transactions":[bad_tx]},
            }))
            .unwrap();
            let full = rpc_result(serde_json::from_slice(&reply).unwrap()).unwrap();
            let compact = rpc_result(history_projection::block_reply(&reply).unwrap()).unwrap();
            let options = json!({"maxSupportedTransactionVersion":1});
            assert_eq!(
                block_transactions(&options, &full).unwrap_err().0,
                block_transactions(&options, &compact).unwrap_err().0,
                "{path}"
            );
        }
    }

    #[test]
    fn history_rejects_impossible_failure_positions_and_cpi_stack_changes() {
        let account = |byte| bs58::encode([byte; 32]).into_string();
        let instruction = |height| json!({
            "programIdIndex": 1, "accounts": [0], "data": "", "stackHeight": height
        });
        let failure = json!({"InstructionError": [0, {"Custom": 7}]});
        let good = json!({
            "version": "legacy",
            "transaction": {
                "signatures": [bs58::encode([9u8; 64]).into_string()],
                "message": {
                    "accountKeys": [account(1), account(2)],
                    "recentBlockhash": account(3),
                    "header": {"numRequiredSignatures": 1, "numReadonlySignedAccounts": 0,
                               "numReadonlyUnsignedAccounts": 1},
                    "instructions": [instruction(json!(1)), instruction(Value::Null)],
                }
            },
            "meta": {
                "fee": 5000, "preBalances": [6000, 0], "postBalances": [1000, 0],
                "err": failure, "status": {"Err": failure},
                "innerInstructions": [{
                    "index": 0, "instructions": [
                        instruction(json!(2)), instruction(Value::Null),
                        instruction(json!(4)), instruction(json!(2)),
                    ],
                }],
            },
        });
        let validate = |transaction: &Value| {
            let receipt = RpcReceipt {
                method: "getBlock".into(),
                params: json!([100, {"transactionDetails":"full","maxSupportedTransactionVersion":1}]),
                response: serde_json::to_vec(&json!({
                    "jsonrpc":"2.0", "id":1, "result":{"transactions":[transaction]},
                })).unwrap(),
            };
            let body = value(&receipt).unwrap();
            let projected = projected_block_value(&receipt).unwrap();
            let full_error = block_transactions(&receipt.params[1], &body)
                .err()
                .map(|error| error.0);
            let projected_error = block_transactions(&receipt.params[1], &projected)
                .err()
                .map(|error| error.0);
            assert_eq!(full_error, projected_error);
            full_error
        };
        assert_eq!(validate(&good), None);

        for failure in [
            json!("InstructionError"),
            json!({"InstructionError": [2, {"Custom": 7}]}),
            json!({"InstructionError": [-1, "InvalidArgument"]}),
            json!({"InstructionError": [0, {"Custom": 4294967296u64}]}),
            json!({"InstructionError": [0, {}]}),
        ] {
            let mut bad = good.clone();
            bad["meta"]["err"] = failure.clone();
            bad["meta"]["status"] = json!({"Err": failure});
            assert_eq!(validate(&bad).as_deref(), Some("HISTORY_TRANSACTION_STATUS"));
        }
        for (path, value) in [
            ("/meta/innerInstructions/0/index", json!(1)),
            ("/meta/innerInstructions/0/instructions/0/stackHeight", json!(3)),
            ("/meta/innerInstructions/0/instructions/1/stackHeight", json!(4)),
            ("/meta/innerInstructions/0/instructions/2/stackHeight", json!(5)),
            ("/transaction/message/instructions/0/stackHeight", json!(2)),
        ] {
            let mut bad = good.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert_eq!(
                validate(&bad).as_deref(),
                Some("HISTORY_TRANSACTION_INSTRUCTION"),
                "{path}"
            );
        }
    }

    #[test]
    fn compact_decoder_validates_discarded_json() {
        let base = br#"{"jsonrpc":"2.0","id":1,"result":{"end":"#;
        let nesting = "[".repeat(150) + "0" + &"]".repeat(150) + "}}";
        for tail in [
            br#"{"n":1e400}}}"#.as_slice(),
            br#""\uD800"}}"#,
            &[b'"', 255, b'"', b'}', b'}'],
            br#"null}} false"#,
            nesting.as_bytes(),
        ] {
            let mut reply = base.to_vec();
            reply.extend(tail);
            assert!(serde_json::from_slice::<Value>(&reply).is_err());
            assert!(history_projection::block_reply(&reply).is_err());
        }
    }

    #[test]
    fn block_projection_rejects_duplicate_evidence_fields() {
        for reply in [
            br#"{"jsonrpc":"2.0","id":1,"id":1,"result":{}}"#.as_slice(),
            br#"{"jsonrpc":"2.0","id":1,"result":{"parentSlot":"bad","parentSlot":2}}"#,
            br#"{"jsonrpc":"2.0","id":1,"result":{"signatures":[],"signatures":[]}}"#,
            br#"{"jsonrpc":"2.0","id":1,"result":{"transactions":[{"meta":{"err":{},"err":null}}]}}"#,
        ] {
            assert!(history_projection::block_reply(reply).is_err());
            assert!(history_projection::complete_block_reply(reply).is_err());
        }
    }
}

fn block_transactions<'a>(options: &Value, block: &'a Value) -> Result<&'a [Value]> {
    block_transactions_with_cancel(options, block, &|| false)
}

fn block_transactions_with_cancel<'a>(
    options: &Value,
    block: &'a Value,
    cancelled: &impl Fn() -> bool,
) -> Result<&'a [Value]> {
    let tx = block["transactions"]
        .as_array()
        .ok_or_else(|| err("HISTORY_TRANSACTIONS_UNKNOWN"))?;
    let advertised = options
        .get("maxSupportedTransactionVersion")
        .map_or(Some(0), Value::as_u64)
        .filter(|n| *n <= MAX_HISTORY_TRANSACTION_VERSION)
        .ok_or_else(|| err("HISTORY_TRANSACTION_VERSION"))?;
    if tx.len() > 4096 {
        return Err(err("HISTORY_TRANSACTIONS_UNKNOWN"));
    }
    for transaction in tx {
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        let meta = &transaction["meta"];
        if !meta.is_object()
            || meta.get("err").is_none()
            || meta["fee"].as_u64().is_none()
            || !valid_transaction_message(&transaction["transaction"])
        {
            return Err(err("HISTORY_TRANSACTIONS_UNKNOWN"));
        }
        if !supported_transaction_version(transaction, advertised) {
            return Err(err("HISTORY_TRANSACTION_VERSION"));
        }
        let (static_accounts, declared_accounts, actual_accounts) =
            transaction_account_layout(transaction)
                .ok_or_else(|| err("HISTORY_TRANSACTION_ADDRESS_LOOKUPS"))?;
        let instructions = transaction["transaction"]["message"]["instructions"]
            .as_array()
            .ok_or_else(|| err("HISTORY_TRANSACTION_INSTRUCTION"))?;
        let failure = transaction_failure_index(meta, instructions.len())?;
        if !valid_transaction_instructions(
            instructions,
            &meta["innerInstructions"],
            failure,
            static_accounts,
            declared_accounts,
            actual_accounts,
        ) {
            return Err(err("HISTORY_TRANSACTION_INSTRUCTION"));
        }
        if !valid_transaction_balances(transaction, actual_accounts) {
            return Err(err("HISTORY_TRANSACTION_BALANCES"));
        }
        if !valid_execution_metadata(meta) {
            return Err(err("HISTORY_TRANSACTION_EXECUTION_METADATA"));
        }
    }
    Ok(tx)
}

fn transaction_failure_index(meta: &Value, instructions: usize) -> Result<Option<u64>> {
    let invalid = || err("HISTORY_TRANSACTION_STATUS");
    let error = &meta["err"];
    if let Some(status) = meta.get("status") {
        let status = status
            .as_object()
            .filter(|status| status.len() == 1)
            .ok_or_else(invalid)?;
        let matches = if error.is_null() {
            status.get("Ok").is_some_and(Value::is_null)
        } else {
            status.get("Err") == Some(error)
        };
        if !matches {
            return Err(invalid());
        }
    }
    if error.is_null()
        || error
            .as_str()
            .is_some_and(|name| !name.is_empty() && name != "InstructionError")
    {
        return Ok(None);
    }
    let tagged = error
        .as_object()
        .filter(|tagged| tagged.len() == 1 && tagged.keys().all(|name| !name.is_empty()))
        .ok_or_else(invalid)?;
    let Some(failure) = tagged.get("InstructionError") else {
        return Ok(None);
    };
    let Some([index, reason]) = failure.as_array().map(Vec::as_slice) else {
        return Err(invalid());
    };
    let index = index
        .as_u64()
        .filter(|index| *index <= u8::MAX as u64 && *index < instructions as u64)
        .ok_or_else(invalid)?;
    let valid_reason = reason.as_str().is_some_and(|name| !name.is_empty())
        || reason.as_object().is_some_and(|tagged| {
            tagged.len() == 1
                && tagged.keys().all(|name| !name.is_empty())
                && tagged.get("Custom").is_none_or(|number| {
                    number.as_u64().is_some_and(|code| code <= u32::MAX as u64)
                })
        });
    if !valid_reason {
        return Err(invalid());
    }
    Ok(Some(index))
}

fn valid_execution_metadata(meta: &Value) -> bool {
    let logs = &meta["logMessages"];
    let returned = &meta["returnData"];
    (logs.is_null() || logs.as_array().is_some_and(|lines| lines.iter().all(Value::is_string)))
        && ["computeUnitsConsumed", "costUnits"]
            .iter()
            .all(|field| meta[*field].is_null() || meta[*field].is_u64())
        && (returned.is_null()
            || (returned["programId"].as_str().is_some_and(hash32)
                && returned["data"].as_array().is_some_and(|data| {
                    matches!(data.as_slice(), [encoded, encoding]
                        if encoding == "base64"
                            && encoded.as_str().is_some_and(|data| STANDARD.decode(data).is_ok()))
                })))
}

fn valid_transaction_instructions(
    instructions: &[Value],
    inner: &Value,
    failed_instruction: Option<u64>,
    static_accounts: usize,
    declared_accounts: usize,
    actual_accounts: usize,
) -> bool {
    if !instructions.iter().all(|instruction| {
        valid_compiled_instruction(instruction, 1..static_accounts, declared_accounts)
            && (instruction["stackHeight"].is_null()
                || instruction["stackHeight"].as_u64() == Some(1))
    }) {
        return false;
    }
    // Older blocks can omit CPI recording.
    inner.is_null() || inner.as_array().is_some_and(|groups| {
        let mut previous = None;
        groups.iter().all(|group| {
            let Some(index) = group["index"].as_u64().filter(|index| {
                *index < instructions.len() as u64
                    && previous.is_none_or(|last| *index > last)
                    && failed_instruction.is_none_or(|failed| *index <= failed)
            }) else {
                return false;
            };
            previous = Some(index);
            group["instructions"].as_array().is_some_and(|rows| {
                // CPI rows are in invocation order. Returns can unwind
                // several frames, while each invocation can add only one.
                // Unknown heights preserve a bound from the observed prefix.
                let mut height_limit = 1u64;
                rows.iter().all(|instruction| {
                    let raw_height = &instruction["stackHeight"];
                    let height = raw_height.as_u64();
                    if height.is_none() && !raw_height.is_null() {
                        return false;
                    }
                    advance_inner_stack_height(&mut height_limit, height)
                        && valid_compiled_instruction(instruction, 0..actual_accounts, actual_accounts)
                })
            })
        })
    })
}

fn valid_compiled_instruction(
    instruction: &Value,
    programs: std::ops::Range<usize>,
    accounts: usize,
) -> bool {
    instruction["programIdIndex"].as_u64().is_some_and(|index| {
        (programs.start as u64..programs.end as u64).contains(&index)
    }) && instruction["accounts"].as_array().is_some_and(|indices| {
        indices.iter().all(|index| {
            index.as_u64().is_some_and(|index| index < accounts as u64)
        })
    }) && instruction["data"].as_str().is_some_and(|data| {
        data.bytes().all(|byte| {
            matches!(byte, b'1'..=b'9' | b'A'..=b'H' | b'J'..=b'N' |
                b'P'..=b'Z' | b'a'..=b'k' | b'm'..=b'z')
        })
    })
}

fn valid_transaction_balances(transaction: &Value, accounts: usize) -> bool {
    let meta = &transaction["meta"];
    ["preBalances", "postBalances"].iter().all(|field| {
        meta[*field].as_array().is_some_and(|balances| {
            balances.len() == accounts && balances.iter().all(Value::is_u64)
        })
    }) && ["preTokenBalances", "postTokenBalances"].iter().all(|field| {
        let rows = &meta[*field];
        // Token balance recording was unavailable for some historical slots.
        rows.is_null()
            || rows.as_array().is_some_and(|rows| {
                let mut seen = BTreeSet::new();
                rows.iter().all(|row| {
                    row["accountIndex"].as_u64().is_some_and(|index| {
                        index < accounts as u64 && seen.insert(index)
                    })
                        && row["mint"].as_str().is_some_and(hash32)
                        && ["owner", "programId"].iter().all(|key| {
                            row[*key].is_null() || row[*key].as_str().is_some_and(hash32)
                        })
                        && row["uiTokenAmount"]["decimals"]
                            .as_u64()
                            .is_some_and(|value| value <= u8::MAX as u64)
                        && row["uiTokenAmount"]["amount"].as_str().is_some_and(|raw| {
                            raw.len() <= 20
                                && raw.bytes().all(|byte| byte.is_ascii_digit())
                                && (raw == "0" || !raw.starts_with('0'))
                                && raw.parse::<u64>().is_ok()
                        })
                })
            })
    })
}

fn transaction_account_layout(transaction: &Value) -> Option<(usize, usize, usize)> {
    let message = &transaction["transaction"]["message"];
    let lookups = match message.get("addressTableLookups").filter(|value| !value.is_null()) {
        Some(value) if transaction["version"].as_u64() == Some(0) => match value.as_array() {
            Some(lookups) => lookups.as_slice(),
            None => return None,
        },
        None if transaction["version"].as_u64() != Some(0) => &[],
        _ => return None,
    };
    let mut counts = [0usize; 2];
    let partitions = [
        ("writableIndexes", "writable"),
        ("readonlyIndexes", "readonly"),
    ];
    for lookup in lookups {
        if !lookup["accountKey"].as_str().is_some_and(hash32) {
            return None;
        }
        for (count, (index_field, _)) in counts.iter_mut().zip(partitions) {
            let Some(indexes) = lookup[index_field].as_array() else {
                return None;
            };
            *count = count.checked_add(indexes.len())?;
            if *count > 256
                || indexes.iter().any(|index| {
                    index.as_u64().is_none_or(|index| index > u8::MAX as u64)
                })
            {
                return None;
            }
        }
    }
    let static_count = message["accountKeys"].as_array()?.len();
    let declared = static_count + counts.iter().sum::<usize>();
    if declared > 256 {
        return None;
    }
    let meta = &transaction["meta"];
    let mut loaded_counts = [0; 2];
    if !meta["loadedAddresses"].is_null() {
        for (count, (_, field)) in loaded_counts.iter_mut().zip(partitions) {
            let keys = meta["loadedAddresses"][field].as_array()?;
            if !keys.iter().all(|key| key.as_str().is_some_and(hash32)) {
                return None;
            }
            *count = keys.len();
        }
    }
    if loaded_counts != counts {
        // A fee-only failure can stop before loading addresses. A failure
        // while executing an instruction or recorded CPI requires the full
        // list so instruction and balance indices use the same accounts.
        let before_execution = !meta["err"].is_null()
            && meta["err"].get("InstructionError").is_none()
            && (meta["innerInstructions"].is_null()
                || meta["innerInstructions"].as_array().is_some_and(Vec::is_empty));
        if !before_execution || loaded_counts != [0, 0] {
            return None;
        }
    }
    let actual = static_count + loaded_counts.iter().sum::<usize>();
    Some((static_count, declared, actual))
}

fn valid_transaction_message(transaction: &Value) -> bool {
    let message = &transaction["message"];
    let header = &message["header"];
    let (Some(signatures), Some(keys)) = (
        transaction["signatures"].as_array(),
        message["accountKeys"].as_array(),
    ) else {
        return false;
    };
    let signers = signatures.len();
    signers > 0
        && signers <= u8::MAX as usize
        && signers <= keys.len()
        && keys.len() <= 256
        && header["numRequiredSignatures"].as_u64() == Some(signers as u64)
        // The first signed account pays the fee and must be writable.
        && header["numReadonlySignedAccounts"]
            .as_u64()
            .is_some_and(|count| count < signers as u64)
        && header["numReadonlyUnsignedAccounts"]
            .as_u64()
            .is_some_and(|count| count <= (keys.len() - signers) as u64)
        && message["recentBlockhash"].as_str().is_some_and(hash32)
        && keys.iter().all(|key| key.as_str().is_some_and(hash32))
        && signatures.iter().all(|signature| {
            signature
                .as_str()
                .is_some_and(|s| fixed_base58::<64>(s, 88))
        })
}

fn verify_block_signatures(transactions: &[Value], witness: &Value) -> Result<()> {
    verify_block_signatures_with_cancel(transactions, witness, &|| false)
}

fn verify_block_signatures_with_cancel(
    transactions: &[Value],
    witness: &Value,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    let mismatch = || err("HISTORY_TRANSACTION_SIGNATURE_MISMATCH");
    let signatures = witness.as_array().ok_or_else(mismatch)?;
    if transactions.len() != signatures.len() {
        return Err(mismatch());
    }
    let mut seen = BTreeSet::new();
    for (transaction, signature) in transactions.iter().zip(signatures) {
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        let primary = signature.as_str().ok_or_else(mismatch)?;
        if !fixed_base58::<64>(primary, 88)
            || transaction["transaction"]["signatures"][0] != *signature
            || !seen.insert(primary)
        {
            return Err(mismatch());
        }
    }
    verify_transaction_bodies(transactions, cancelled)
}

fn verify_transaction_bodies(transactions: &[Value], cancelled: &impl Fn() -> bool) -> Result<()> {
    for transaction in transactions {
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        history_transaction::verify(transaction)?;
    }
    Ok(())
}

fn restore_block_contents(
    transactions: &[Value],
    cancelled: &impl Fn() -> bool,
) -> Result<RestoreBlockContents> {
    let mut signatures = Sha256::new();
    let mut projection = Sha256::new();
    projection.update(b"solana-history-transaction-projection/1");
    for transaction in transactions {
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        let signature = transaction["transaction"]["signatures"][0]
            .as_str()
            .filter(|signature| signature.len() <= 88)
            .ok_or_else(|| err("HISTORY_RESTORE_SIGNATURE_CONFLICT"))?;
        signatures.update([signature.len() as u8]);
        signatures.update(signature.as_bytes());
        let transaction = history_projection::restore_transaction(transaction)
            .map_err(|_| err("HISTORY_RESTORE_TRANSACTION_PROJECTION"))?;
        let encoded = serde_json::to_vec(&transaction)
            .map_err(|_| err("HISTORY_RESTORE_TRANSACTION_PROJECTION"))?;
        projection.update((encoded.len() as u64).to_be_bytes());
        projection.update(encoded);
    }
    Ok(RestoreBlockContents {
        signatures: signatures.finalize().into(),
        transactions: projection.finalize().into(),
    })
}

fn value(r: &RpcReceipt) -> Result<Value> {
    if r.method == "getBlock" {
        if matches!(
            r.params[1]["transactionDetails"].as_str(),
            Some("none" | "signatures")
        ) {
            return projected_block_value(r);
        }
        return rpc_result(
            history_projection::complete_block_reply(&r.response)
                .map_err(|_| err("HISTORY_RPC_JSON"))?,
        );
    }
    rpc_result(serde_json::from_slice(&r.response).map_err(|_| err("HISTORY_RPC_JSON"))?)
}

fn projected_block_value(r: &RpcReceipt) -> Result<Value> {
    rpc_result(history_projection::block_reply(&r.response).map_err(|_| err("HISTORY_RPC_JSON"))?)
}

fn rpc_result(mut v: Value) -> Result<Value> {
    if v["jsonrpc"] != "2.0" || v["id"] != 1 {
        return Err(err("HISTORY_RPC_UNKNOWN"));
    }
    if !v["error"].is_null() {
        let code = if v.get("result").is_none() {
            v["error"]["code"].as_i64()
        } else {
            None
        };
        let reason = match code {
            Some(-32001) => "HISTORY_RPC_PRUNED",
            // Neither skip response proves the canonical parent/child link.
            Some(-32007 | -32009) => "HISTORY_RPC_SLOT_MISSING",
            Some(-32014) => "HISTORY_RPC_BLOCK_STATUS_PENDING",
            Some(-32015) => "HISTORY_RPC_UNSUPPORTED_TRANSACTION_VERSION",
            Some(-32600 | -32601 | -32602) => "HISTORY_RPC_REQUEST_REJECTED",
            Some(_) => "HISTORY_RPC_UNAVAILABLE",
            None => "HISTORY_RPC_UNKNOWN",
        };
        return Err(err(reason));
    }
    match v.get_mut("result") {
        Some(Value::Null) => Err(err("HISTORY_RPC_UNAVAILABLE")),
        Some(result) => Ok(result.take()),
        None => Err(err("HISTORY_RPC_UNKNOWN")),
    }
}

#[test]
fn a_history_rpc_error_cannot_override_a_result() {
    let mut reply = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32004}});
    assert!(source_read_unavailable(
        &rpc_result(reply.clone()).unwrap_err()
    ));
    for result in [Value::Null, json!({"blockhash":"conflicting"})] {
        reply["result"] = result;
        let error = rpc_result(reply.clone()).unwrap_err();
        assert_eq!(error.0, "HISTORY_RPC_UNKNOWN");
        assert!(!source_read_unavailable(&error));
    }
}

fn source_read_unavailable(error: &xone_domain::Error) -> bool {
    matches!(
        error.0.as_str(),
        "HISTORY_SOURCE_UNREACHABLE"
            | "HISTORY_HTTP_RATE_LIMIT"
            | "HISTORY_HTTP_RETRY_AFTER"
            | "HISTORY_HTTP_STATUS"
            | "HISTORY_RPC_UNAVAILABLE"
            | "HISTORY_RPC_PRUNED"
            | "HISTORY_RPC_SLOT_MISSING"
            | "HISTORY_RPC_BLOCK_STATUS_PENDING"
    )
}

fn can_shorten_transaction_read(error: &xone_domain::Error) -> bool {
    source_read_unavailable(error)
        || matches!(
            error.0.as_str(),
            "HISTORY_RESPONSE_BUDGET" | RPC_RESPONSE_LIMIT
        )
}

fn source_budget_or_availability_error(error: &xone_domain::Error) -> bool {
    can_shorten_transaction_read(error) || error.0 == "HISTORY_SOURCE_DEADLINE"
}

fn can_probe_retention(error: &xone_domain::Error) -> bool {
    matches!(
        error.0.as_str(),
        "HISTORY_RPC_UNAVAILABLE"
            | "HISTORY_RPC_PRUNED"
            | "HISTORY_RPC_SLOT_MISSING"
            | "HISTORY_COVERAGE_UNKNOWN"
    )
}

fn source_retry_priority(error: &xone_domain::Error) -> u8 {
    match error.0.as_str() {
        PINNED_BOUNDARY_MISMATCH | PINNED_HEAD_MISMATCH => 6,
        _ if page_evidence_conflict(error) => 6,
        "HISTORY_RESPONSE_BUDGET" | RPC_RESPONSE_LIMIT => 5,
        // These observations can trigger a retention-floor probe.
        "HISTORY_RPC_PRUNED" => 4,
        _ if can_probe_retention(error) => 3,
        "HISTORY_SOURCE_DEADLINE" => 2,
        "HISTORY_HTTP_RETRY_AFTER" => 0,
        _ => 1,
    }
}

fn page_evidence_conflict(error: &xone_domain::Error) -> bool {
    matches!(
        error.0.as_str(),
        "HISTORY_BLOCK_HEIGHT_CONFLICT"
            | "HISTORY_PARENT_CONFLICT"
            | "HISTORY_ENUMERATION_PARENT_MISSING"
            | "HISTORY_ENUMERATION_HEAD_PARENT"
            | "HISTORY_ENUMERATION_INCOMPLETE"
            | "HISTORY_SUCCESSOR_UNKNOWN"
            | "HISTORY_TRANSACTIONS_UNKNOWN"
            | "HISTORY_TRANSACTION_SIGNATURE_EVIDENCE_MISSING"
            | "HISTORY_TRANSACTION_SIGNATURE_MISMATCH"
            | "HISTORY_TRANSACTION_SIGNATURE_INVALID"
            | "HISTORY_TRANSACTION_SIGNED_MESSAGE"
            | "HISTORY_TRANSACTION_STATUS"
            | "HISTORY_TRANSACTION_EXECUTION_METADATA"
            | "HISTORY_TRANSACTION_INSTRUCTION"
            | "HISTORY_TRANSACTION_BALANCES"
            | "HISTORY_TRANSACTION_ADDRESS_LOOKUPS"
            | "HISTORY_TRANSACTION_VERSION"
            | "HISTORY_ADJACENT_PAGE_CONFLICT"
    )
}

async fn bounded_history_rpc<T>(
    deadline: tokio::time::Instant,
    read: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout_at(deadline, read)
        .await
        .map_err(|_| err("HISTORY_SOURCE_DEADLINE"))?
}

pub(crate) fn materialize_transactions(page: &mut HistoryPage, now: u64) -> Result<()> {
    let mut blocks = BTreeMap::new();
    for block in &mut page.produced {
        if blocks.insert(block.slot, block).is_some() {
            return Err(err("HISTORY_DUPLICATE_BLOCK"));
        }
    }
    if blocks.is_empty() {
        return Ok(());
    }
    let mut full = BTreeMap::new();
    let mut witnesses = BTreeMap::new();
    for receipt in page
        .raw
        .iter()
        .filter(|receipt| receipt.method == "getBlock")
    {
        let destination = match receipt.params[1]["transactionDetails"].as_str() {
            Some("full") => &mut full,
            Some("signatures") => &mut witnesses,
            _ => continue,
        };
        let slot = receipt.params[0]
            .as_u64()
            .ok_or_else(|| err("HISTORY_CORRUPT"))?;
        if blocks.contains_key(&slot) && destination.insert(slot, receipt).is_some() {
            return Err(err("HISTORY_DUPLICATE_BLOCK"));
        }
    }
    for (slot, block) in blocks {
        let receipt = full
            .remove(&slot)
            .ok_or_else(|| err("HISTORY_TRANSACTIONS_UNKNOWN"))?;
        let witness = witnesses
            .remove(&slot)
            .ok_or_else(|| err("HISTORY_TRANSACTION_SIGNATURE_EVIDENCE_MISSING"))?;
        let mut body = value(receipt)?;
        let (hash, parent_slot, parent_hash) = header(slot, &body, now)?;
        if hash != block.hash
            || parent_slot != block.parent_slot
            || parent_hash != block.parent_hash
        {
            return Err(err("HISTORY_FACT_MISMATCH"));
        }
        let transactions = block_transactions(&receipt.params[1], &body)?;
        let signatures = value(witness)?;
        if header(slot, &signatures, now)? != (hash, parent_slot, parent_hash)
        {
            return Err(err("HISTORY_TRANSACTION_SIGNATURE_MISMATCH"));
        }
        reconcile_block_height(block_time_and_height(&body), block_time_and_height(&signatures))?;
        verify_block_signatures(transactions, &signatures["signatures"])?;
        if block.transactions.is_null() {
            block.transactions = body["transactions"].take();
        } else if block.transactions != body["transactions"] {
            return Err(err("HISTORY_FACT_MISMATCH"));
        }
    }
    Ok(())
}

fn hash32(s: &str) -> bool {
    fixed_base58::<32>(s, 44)
}

fn fixed_base58<const N: usize>(value: &str, max_len: usize) -> bool {
    (N..=max_len).contains(&value.len())
        && bs58::decode(value)
            .onto(&mut [0u8; N][..])
            .is_ok_and(|decoded| decoded == N)
}
fn validate_header_fields(
    slot: u64,
    hash: &str,
    previous: &str,
    parent: u64,
    time: Option<u64>,
    now: u64,
) -> Result<()> {
    if !hash32(hash)
        || !hash32(previous)
        || (slot != 0 && parent >= slot)
        || (slot == 0 && parent != 0)
        || time.is_some_and(|t| t.saturating_mul(1000) > now.saturating_add(30000))
    {
        return Err(err("HISTORY_BLOCK_HEADER_OR_FUTURE"));
    }
    Ok(())
}
pub(crate) fn header(slot: u64, v: &Value, now: u64) -> Result<(String, u64, String)> {
    let h = v["blockhash"]
        .as_str()
        .ok_or_else(|| err("HISTORY_BLOCK_HEADER"))?;
    let p = v["previousBlockhash"]
        .as_str()
        .ok_or_else(|| err("HISTORY_BLOCK_HEADER"))?;
    let parent = v["parentSlot"]
        .as_u64()
        .ok_or_else(|| err("HISTORY_BLOCK_HEADER"))?;
    let time = v["blockTime"].as_u64();
    if time.is_none() && !v["blockTime"].is_null() {
        return Err(err("HISTORY_BLOCK_HEADER_OR_FUTURE"));
    }
    if !v["blockHeight"].is_null() && !v["blockHeight"].is_u64() {
        return Err(err("HISTORY_BLOCK_HEADER"));
    }
    validate_header_fields(slot, h, p, parent, time, now)?;
    Ok((h.into(), parent, p.into()))
}

pub(crate) fn finalized_header_params(slot: u64) -> Value {
    finalized_block_params(slot, "none")
}

fn finalized_block_params(slot: u64, details: &str) -> Value {
    json!([slot, {
        "encoding":"json","transactionDetails":details,"rewards":false,
        "commitment":"finalized","maxSupportedTransactionVersion":MAX_HISTORY_TRANSACTION_VERSION
    }])
}

type BlockTimeAndHeight = (Option<u64>, Option<u64>);

#[derive(Clone, Copy, PartialEq, Eq)]
struct RestoreBlockContents {
    signatures: [u8; 32],
    transactions: [u8; 32],
}

#[derive(Clone)]
struct RestoreAnchor {
    hash: String,
    parent: Option<u64>,
    parent_hash: String,
    height: Option<u64>,
    contents: Option<RestoreBlockContents>,
}

#[derive(Default)]
struct RestoreWitnesses {
    head: Option<(u64, BlockTimeAndHeight)>,
    sources: BTreeMap<String, RestoreHeadWitness>,
    blocks: BTreeMap<u64, RestoreBlockWitness>,
}

struct VerifiedHistoryHead {
    parent: u64,
    height: Option<u64>,
}

fn add_restore_anchor(
    anchors: &mut BTreeMap<u64, RestoreAnchor>,
    slot: u64,
    observed: RestoreAnchor,
) -> Result<()> {
    match anchors.entry(slot) {
        std::collections::btree_map::Entry::Vacant(entry) => {
            entry.insert(observed);
        }
        std::collections::btree_map::Entry::Occupied(mut entry) => {
            let stored = entry.get_mut();
            if stored.hash != observed.hash
                || stored.parent_hash != observed.parent_hash
                || matches!((stored.parent, observed.parent), (Some(a), Some(b)) if a != b)
                || matches!((stored.height, observed.height), (Some(a), Some(b)) if a != b)
                || matches!((stored.contents, observed.contents), (Some(a), Some(b)) if a != b)
            {
                return Err(err("HISTORY_RESTORE_CANONICAL_CONFLICT"));
            }
            stored.parent = stored.parent.or(observed.parent);
            stored.height = stored.height.or(observed.height);
            stored.contents = stored.contents.or(observed.contents);
        }
    }
    Ok(())
}

fn block_time_and_height(block: &Value) -> BlockTimeAndHeight {
    (block["blockTime"].as_u64(), block["blockHeight"].as_u64())
}

fn reconcile_block_height(
    body: BlockTimeAndHeight,
    witness: BlockTimeAndHeight,
) -> Result<Option<u64>> {
    if body.0 != witness.0 || matches!((body.1, witness.1), (Some(a), Some(b)) if a != b) {
        return Err(err("HISTORY_TRANSACTION_SIGNATURE_MISMATCH"));
    }
    Ok(body.1.or(witness.1))
}

fn verify_block_parent(
    block: &HistoryBlock,
    previous: Option<&HistoryBlock>,
    start: u64,
) -> Result<()> {
    if let Some(parent) = previous {
        if block.parent_slot != parent.slot || block.parent_hash != parent.hash {
            return Err(err("HISTORY_PARENT_CONFLICT"));
        }
    } else if block.slot != 0 && block.parent_slot >= start {
        return Err(err("HISTORY_ENUMERATION_PARENT_MISSING"));
    }
    Ok(())
}

fn verify_block_height(
    last_known: &mut Option<(usize, u64)>,
    produced_index: usize,
    height: Option<u64>,
) -> Result<()> {
    if let Some(height) = height {
        if last_known.is_some_and(|(index, previous)| {
            produced_index
                .checked_sub(index)
                .and_then(|distance| previous.checked_add(distance as u64))
                != Some(height)
        }) {
            return Err(err("HISTORY_BLOCK_HEIGHT_CONFLICT"));
        }
        *last_known = Some((produced_index, height));
    }
    Ok(())
}

#[test]
fn history_height_checks_preserve_the_last_observed_height() {
    let mut observed = None;
    verify_block_height(&mut observed, 0, Some(20)).unwrap();
    verify_block_height(&mut observed, 1, None).unwrap();
    assert_eq!(
        verify_block_height(&mut observed, 2, Some(21)).unwrap_err().0,
        "HISTORY_BLOCK_HEIGHT_CONFLICT"
    );
    verify_block_height(&mut observed, 2, Some(22)).unwrap();
    assert_eq!(observed, Some((2, 22)));
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BlockHeaderFields {
    blockhash: String,
    previous_blockhash: String,
    parent_slot: u64,
    block_time: Option<u64>,
    block_height: Option<u64>,
}

#[derive(Deserialize)]
struct BlockHeaderReply {
    jsonrpc: String,
    id: u64,
    error: Option<serde::de::IgnoredAny>,
    result: BlockHeaderFields,
}

fn fetched_block_header(
    slot: u64,
    receipt: &RpcReceipt,
    now: u64,
) -> Result<(HistoryBlock, BlockTimeAndHeight)> {
    // Skip the transaction body until the blocking page verifier needs it.
    // The projection preserves RPC error and compatibility semantics
    // when a reply cannot be read as the usual successful block shape.
    let ((hash, parent_slot, parent_hash), facts) =
        match serde_json::from_slice::<BlockHeaderReply>(&receipt.response) {
            Ok(reply) if reply.jsonrpc == "2.0" && reply.id == 1 && reply.error.is_none() => {
                let h = reply.result;
                validate_header_fields(
                    slot,
                    &h.blockhash,
                    &h.previous_blockhash,
                    h.parent_slot,
                    h.block_time,
                    now,
                )?;
                (
                    (h.blockhash, h.parent_slot, h.previous_blockhash),
                    (h.block_time, h.block_height),
                )
            }
            _ => {
                let block = projected_block_value(receipt)?;
                (header(slot, &block, now)?, block_time_and_height(&block))
            }
        };
    Ok((
        HistoryBlock {
            slot,
            hash,
            parent_slot,
            parent_hash,
            transactions: Value::Null,
        },
        facts,
    ))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub(crate) struct HistoryEdge {
    pub predecessor: (u64, String),
    // Only an archive written before successor checks covered dense pages can lack this.
    pub successor: Option<(u64, String)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub successor_height: Option<u64>,
}
const PINNED_BOUNDARY_MISMATCH: &str = "HISTORY_PINNED_BOUNDARY_MISMATCH";
const PINNED_HEAD_MISMATCH: &str = "HISTORY_PINNED_HEAD_MISMATCH";

impl HistoryEdge {
    pub(crate) fn agrees_with(&self, observed: &Self) -> bool {
        self.predecessor == observed.predecessor
            && !matches!((&self.successor, &observed.successor), (Some(a), Some(b)) if a != b)
            && !matches!((self.successor_height, observed.successor_height), (Some(a), Some(b)) if a != b)
    }

    fn require_pin(&self, observed: &Self) -> Result<()> {
        if !self.agrees_with(observed) {
            return Err(err(PINNED_BOUNDARY_MISMATCH));
        }
        Ok(())
    }

    fn from_block(block: &HistoryBlock) -> Self {
        Self {
            predecessor: (block.parent_slot, block.parent_hash.clone()),
            successor: Some((block.slot, block.hash.clone())),
            successor_height: None,
        }
    }
}

pub(crate) fn archived_edge(p: &HistoryPage, left: bool, now: u64) -> Result<HistoryEdge> {
    if let (true, Some(first)) = (left, p.produced.first()) {
        return Ok(HistoryEdge::from_block(first));
    }
    let lookup = p.raw.iter().find(|r| r.method == "getBlocksWithLimit");
    let next = if let Some(lookup) = lookup {
        value(lookup)?[0]
            .as_u64()
            .filter(|slot| p.to < *slot && *slot <= p.head.slot)
            .ok_or_else(|| err("HISTORY_CORRUPT"))?
    } else {
        p.head.slot
    };
    let receipt = p
        .raw
        .iter()
        .find(|r| {
            r.method == "getBlock"
                && r.params[0] == next
                && r.params[1]["transactionDetails"] == "none"
        })
        .ok_or_else(|| err("HISTORY_CORRUPT"))?;
    let block = value(receipt)?;
    let (hash, parent, previous) = header(next, &block, now)?;
    match p.produced.last() {
        Some(last) if parent == last.slot && previous == last.hash => {}
        None if parent < p.from => {}
        Some(last) if lookup.is_none() && last.slot == p.to && parent > p.to => {
            return Ok(HistoryEdge {
                predecessor: (last.slot, last.hash.clone()),
                successor: None,
                successor_height: None,
            });
        }
        _ => return Err(err("HISTORY_CORRUPT")),
    }
    Ok(HistoryEdge {
        predecessor: (parent, previous),
        successor: Some((next, hash)),
        successor_height: block_time_and_height(&block).1,
    })
}

/// Revalidate retained raw receipts, not just caller-supplied parsed facts.
pub(crate) fn validate_page(
    c: &HistoryClaim,
    p: &HistoryPage,
    l: &HistoryLimits,
    now: u64,
    require_transactions: bool,
    cancelled: &impl Fn() -> bool,
    observe_block: impl FnMut(&HistoryBlock, Option<u64>, &[Value]) -> Result<()>,
) -> Result<(HistoryEdge, HistoryEdge, usize)> {
    if p.dataset != c.dataset
        || p.canonical_revision != c.canonical_revision
        || p.history_epoch != c.epoch
        || p.head != c.head
        || p.from != c.from
        || p.to > c.to
    {
        return Err(err("HISTORY_PAGE_IDENTITY_OR_FUTURE"));
    }
    if require_transactions && p.produced.iter().any(|block| block.transactions.is_null()) {
        return Err(err("HISTORY_FACT_MISMATCH"));
    }
    let (mut left, mut right, bytes, _) =
        validate_page_evidence_with_cancel(p, l, now, cancelled, observe_block)?;
    if let Some(hint) = &c.first_block_hint {
        extend_boundary_height(hint, &mut left, &mut right, p.produced.len())?;
    }
    if let Some(hint) = c.last_block_hint.as_ref().filter(|_| p.to == c.to) {
        backfill_boundary_height(hint, &mut left, &mut right, p.produced.len())?;
    }
    Ok((left, right, bytes))
}

pub(crate) fn extend_boundary_height(
    prior: &HistoryEdge,
    left: &mut HistoryEdge,
    right: &mut HistoryEdge,
    produced: usize,
) -> Result<()> {
    if !prior.agrees_with(left) {
        return Err(err("HISTORY_ADJACENT_PAGE_CONFLICT"));
    }
    if let Some(height) = prior.successor_height {
        let mut observed = Some((0, height));
        verify_block_height(&mut observed, 0, left.successor_height)?;
        verify_block_height(&mut observed, produced, right.successor_height)?;
        left.successor_height = Some(height);
        right.successor_height = Some(
            height
                .checked_add(produced as u64)
                .ok_or_else(|| err("HISTORY_BLOCK_HEIGHT_CONFLICT"))?,
        );
    }
    Ok(())
}

pub(crate) fn backfill_boundary_height(
    next: &HistoryEdge,
    left: &mut HistoryEdge,
    right: &mut HistoryEdge,
    produced: usize,
) -> Result<()> {
    if !next.agrees_with(right) {
        return Err(err("HISTORY_ADJACENT_PAGE_CONFLICT"));
    }
    if let Some(height) = next.successor_height {
        let start = height
            .checked_sub(produced as u64)
            .ok_or_else(|| err("HISTORY_BLOCK_HEIGHT_CONFLICT"))?;
        let mut observed = Some((0, start));
        verify_block_height(&mut observed, 0, left.successor_height)?;
        verify_block_height(&mut observed, produced, right.successor_height)?;
        left.successor_height = Some(start);
        right.successor_height = Some(height);
    }
    Ok(())
}

fn validate_page_evidence_with_cancel(
    p: &HistoryPage,
    l: &HistoryLimits,
    now: u64,
    cancelled: &impl Fn() -> bool,
    mut observe_block: impl FnMut(&HistoryBlock, Option<u64>, &[Value]) -> Result<()>,
) -> Result<(HistoryEdge, HistoryEdge, usize, VerifiedHistoryHead)> {
    if p.verification != PAGE_VERIFICATION
        || p.historical_accounts_complete
        || p.genesis_hash != p.dataset.genesis_hash
        || p.source_fingerprint != p.dataset.source_fingerprint
        || p.rpc_source_fingerprint
            .as_deref()
            .is_some_and(|source| !is_sha256(source))
        || p.from > p.to
        || p.to >= p.head.slot
        || p.to - p.from >= l.page_slots
        || p.head.timestamp_ms > now.saturating_add(30000)
        || p.raw.len() > 2 * l.page_slots as usize + 9
    {
        return Err(err("HISTORY_PAGE_IDENTITY_OR_FUTURE"));
    }
    let mut identities = 0;
    let mut heads = 0;
    let mut head_parent = None;
    let mut head_time_and_height = None;
    let mut slots = 0;
    let mut enumeration = None;
    let mut successor_slot = None;
    let mut successor_headers = BTreeMap::new();
    let mut blocks = BTreeMap::new();
    let mut signature_witnesses = BTreeMap::new();
    let mut transferred = 0usize;
    // Older pages can contain expanded facts that must match all the data
    // in the receipts. Compact pages compare header identities and evidence.
    let compact = p.produced.iter().all(|block| block.transactions.is_null());
    for r in &p.raw {
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        transferred = transferred
            .checked_add(r.response.len())
            .and_then(|n| n.checked_add(serde_json::to_vec(&r.params).ok()?.len()))
            .ok_or_else(|| err("HISTORY_RESPONSE_BUDGET"))?;
        if r.response.len() > l.response_limit(&r.method, &r.params)
            || transferred > l.max_batch_bytes
        {
            return Err(err("HISTORY_RESPONSE_BUDGET"));
        }
        let mut v =
            if compact && r.method == "getBlock" && r.params[1]["transactionDetails"] == "full" {
                projected_block_value(r)?
            } else {
                value(r)?
            };
        match r.method.as_str() {
            "getGenesisHash" => {
                if v.as_str() != Some(p.dataset.genesis_hash.as_str()) {
                    return Err(err("HISTORY_GENESIS_MISMATCH"));
                }
                identities += 1;
            }
            "getSlot" => {
                if r.params[0]["commitment"] != "finalized"
                    || v.as_u64().is_none_or(|s| s < p.head.slot)
                {
                    return Err(err("HISTORY_FINALIZED_HEAD_UNKNOWN"));
                }
                slots += 1;
            }
            "getBlocksWithLimit" => {
                if successor_slot.is_some()
                    || r.params[0] != p.to + 1
                    || r.params[1] != 1
                    || r.params[2]["commitment"] != "finalized"
                {
                    return Err(err("HISTORY_SUCCESSOR_UNKNOWN"));
                }
                let rows = v
                    .as_array()
                    .ok_or_else(|| err("HISTORY_SUCCESSOR_UNKNOWN"))?;
                if rows.len() != 1 {
                    return Err(err("HISTORY_SUCCESSOR_UNKNOWN"));
                }
                let slot = rows[0]
                    .as_u64()
                    .ok_or_else(|| err("HISTORY_SUCCESSOR_UNKNOWN"))?;
                if slot <= p.to || slot > p.head.slot {
                    return Err(err("HISTORY_SUCCESSOR_UNKNOWN"));
                }
                successor_slot = Some(slot);
            }
            "getBlocks" => {
                if enumeration.is_some()
                    || r.params[0] != p.from
                    || r.params[1] != p.to
                    || r.params[2]["commitment"] != "finalized"
                {
                    return Err(err("HISTORY_ENUMERATION"));
                }
                let rows = v.as_array().ok_or_else(|| err("HISTORY_ENUMERATION"))?;
                if rows.len() > l.page_slots as usize {
                    return Err(err("HISTORY_ENUMERATION"));
                }
                let mut out = Vec::new();
                for row in rows {
                    let slot = row.as_u64().ok_or_else(|| err("HISTORY_ENUMERATION"))?;
                    if slot < p.from || slot > p.to || out.last().is_some_and(|last| *last >= slot)
                    {
                        return Err(err("HISTORY_ENUMERATION"));
                    }
                    out.push(slot);
                }
                enumeration = Some(out);
            }
            "getBlock" => {
                let slot = r.params[0]
                    .as_u64()
                    .ok_or_else(|| err("HISTORY_BLOCK_HEADER"))?;
                if r.params[1]["commitment"] != "finalized" || r.params[1]["encoding"] != "json" {
                    return Err(err("HISTORY_FINALIZED_HEAD_UNKNOWN"));
                }
                let (h, parent, previous) = header(slot, &v, now)?;
                if slot == p.head.slot && r.params[1]["transactionDetails"] == "none" {
                    let time_and_height = block_time_and_height(&v);
                    if h != p.head.hash
                        || previous != p.head.parent_hash
                        || head_parent.is_some_and(|p| p != parent)
                    {
                        return Err(err("HISTORY_CANONICAL_HEAD_CHANGED"));
                    }
                    head_parent = Some(parent);
                    let height = match head_time_and_height {
                        Some(previous) => reconcile_block_height(previous, time_and_height)
                            .map_err(|_| err("HISTORY_CANONICAL_HEAD_CHANGED"))?,
                        None => time_and_height.1,
                    };
                    head_time_and_height = Some((time_and_height.0, height));
                    heads += 1;
                } else if slot > p.to
                    && slot < p.head.slot
                    && r.params[1]["transactionDetails"] == "none"
                {
                    if successor_headers
                        .insert(slot, (h, parent, previous, block_time_and_height(&v).1))
                        .is_some()
                        || successor_headers.len() > 1
                    {
                        return Err(err("HISTORY_SUCCESSOR_UNKNOWN"));
                    }
                } else {
                    if slot < p.from || slot > p.to {
                        return Err(err("HISTORY_TRANSACTIONS_UNKNOWN"));
                    }
                    if r.params[1]["transactionDetails"] == "signatures" {
                        let time_and_height = block_time_and_height(&v);
                        let signatures = v
                            .get("signatures")
                            .ok_or_else(|| err("HISTORY_TRANSACTION_SIGNATURE_EVIDENCE_MISSING"))?;
                        if signature_witnesses
                            .insert(slot, (h, parent, previous, time_and_height, signatures.clone()))
                            .is_some()
                        {
                            return Err(err("HISTORY_TRANSACTION_SIGNATURE_MISMATCH"));
                        }
                        continue;
                    }
                    if r.params[1]["transactionDetails"] != "full" {
                        return Err(err("HISTORY_TRANSACTIONS_UNKNOWN"));
                    }
                    block_transactions_with_cancel(&r.params[1], &v, cancelled)?;
                    if blocks
                        .insert(
                            slot,
                            (
                                block_time_and_height(&v),
                                HistoryBlock {
                                    slot,
                                    hash: h,
                                    parent_slot: parent,
                                    parent_hash: previous,
                                    transactions: v["transactions"].take(),
                                },
                            ),
                        )
                        .is_some()
                    {
                        return Err(err("HISTORY_DUPLICATE_BLOCK"));
                    }
                }
            }
            _ => return Err(err("HISTORY_RPC_METHOD")),
        }
    }
    if identities != 2 || heads != 2 || slots != 2 {
        return Err(err("HISTORY_IDENTITY_EVIDENCE_MISSING"));
    }
    let enumerated = enumeration.ok_or_else(|| err("HISTORY_ENUMERATION_MISSING"))?;
    if !blocks.keys().copied().eq(enumerated.iter().copied())
        || p.produced.len() != enumerated.len()
    {
        return Err(err("HISTORY_ENUMERATION_INCOMPLETE"));
    }
    if !signature_witnesses.keys().eq(blocks.keys()) {
        return Err(err("HISTORY_TRANSACTION_SIGNATURE_EVIDENCE_MISSING"));
    }
    if p.skipped != skipped_ranges(p.from, p.to, &enumerated) {
        return Err(err("HISTORY_SKIP_PROOF"));
    }
    let parent = head_parent.ok_or_else(|| err("HISTORY_FINALIZED_HEAD_UNKNOWN"))?;
    if parent >= p.from && parent <= p.to {
        if blocks
            .last_key_value()
            .is_none_or(|(slot, (_, block))| *slot != parent || block.hash != p.head.parent_hash)
        {
            return Err(err("HISTORY_ENUMERATION_HEAD_PARENT"));
        }
    } else if parent < p.from && !blocks.is_empty() {
        return Err(err("HISTORY_ENUMERATION_HEAD_PARENT"));
    }
    let mut right = if parent > p.to {
        let slot = successor_slot.ok_or_else(|| err("HISTORY_COVERAGE_UNKNOWN"))?;
        let (hash, parent, previous, height) = if slot == p.head.slot {
            (
                p.head.hash.clone(),
                parent,
                p.head.parent_hash.clone(),
                head_time_and_height.and_then(|facts| facts.1),
            )
        } else {
            successor_headers
                .remove(&slot)
                .ok_or_else(|| err("HISTORY_SUCCESSOR_UNKNOWN"))?
        };
        match blocks.last_key_value() {
            Some((last, (_, block))) if parent == *last && previous == block.hash => {}
            None if parent < p.from => {}
            _ => return Err(err("HISTORY_COVERAGE_UNKNOWN")),
        }
        HistoryEdge {
            predecessor: (parent, previous),
            successor: Some((slot, hash)),
            successor_height: height,
        }
    } else {
        HistoryEdge {
            predecessor: (parent, p.head.parent_hash.clone()),
            successor: Some((p.head.slot, p.head.hash.clone())),
            successor_height: head_time_and_height.and_then(|facts| facts.1),
        }
    };
    let mut previous = None;
    let mut last_height = None;
    for (index, (provided, slot)) in p.produced.iter().zip(enumerated).enumerate() {
        if cancelled() {
            return Err(err("HISTORY_CANCELLED"));
        }
        let (block_time_and_height, b) = &blocks[&slot];
        let (hash, parent_slot, parent_hash, witness_time_and_height, signatures) =
            &signature_witnesses[&slot];
        if hash != &b.hash || *parent_slot != b.parent_slot || parent_hash != &b.parent_hash
        {
            return Err(err("HISTORY_TRANSACTION_SIGNATURE_MISMATCH"));
        }
        let height = reconcile_block_height(*block_time_and_height, *witness_time_and_height)?;
        let transactions = b
            .transactions
            .as_array()
            .ok_or_else(|| err("HISTORY_TRANSACTIONS_UNKNOWN"))?;
        verify_block_signatures_with_cancel(transactions, signatures, cancelled)?;
        if provided.slot != b.slot
            || provided.hash != b.hash
            || provided.parent_slot != b.parent_slot
            || provided.parent_hash != b.parent_hash
            || (!provided.transactions.is_null() && provided.transactions != b.transactions)
        {
            return Err(err("HISTORY_FACT_MISMATCH"));
        }
        verify_block_parent(b, previous, p.from)?;
        verify_block_height(&mut last_height, index, height)?;
        observe_block(b, height, transactions)?;
        previous = Some(b);
    }
    verify_block_height(&mut last_height, p.produced.len(), right.successor_height)?;
    // Verified parent links count produced blocks even when individual
    // getBlock responses omit their height. Retain both derived boundaries
    // so adjacent pages compare the same heights at their shared edge.
    let first_height = if let Some((index, height)) = last_height {
        right.successor_height = Some(
            height
                .checked_add((p.produced.len() - index) as u64)
                .ok_or_else(|| err("HISTORY_BLOCK_HEIGHT_CONFLICT"))?,
        );
        Some(
            height
                .checked_sub(index as u64)
                .ok_or_else(|| err("HISTORY_BLOCK_HEIGHT_CONFLICT"))?,
        )
    } else {
        None
    };
    let left = if let Some(first) = p.produced.first() {
        let mut edge = HistoryEdge::from_block(first);
        edge.successor_height = first_height;
        edge
    } else {
        right.clone()
    };
    let head = VerifiedHistoryHead {
        parent,
        height: head_time_and_height.and_then(|facts| facts.1),
    };
    Ok((left, right, transferred, head))
}
pub(crate) fn skipped_ranges(from: u64, to: u64, produced: &[u64]) -> Vec<xone_domain::Gap> {
    let mut ranges = Vec::new();
    let mut cursor = from;
    for slot in produced {
        if cursor < *slot {
            ranges.push(xone_domain::Gap {
                from: cursor,
                to: slot - 1,
                reason: "GETBLOCKS_FINALIZED_AT_BOUND_HEAD".into(),
            });
        }
        cursor = slot.saturating_add(1);
    }
    if cursor <= to {
        ranges.push(xone_domain::Gap {
            from: cursor,
            to,
            reason: "GETBLOCKS_FINALIZED_AT_BOUND_HEAD".into(),
        });
    }
    ranges
}
#[derive(Clone)]
struct HistorySource {
    url: String,
    fingerprint: String,
    retry_at: Arc<Mutex<Option<tokio::time::Instant>>>,
}

impl HistorySource {
    fn retry_deadline(&self) -> Option<tokio::time::Instant> {
        *self.retry_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn cooling(&self, now: tokio::time::Instant) -> bool {
        self.retry_deadline().is_some_and(|until| until > now)
    }

    fn defer_until(&self, until: tokio::time::Instant) {
        let mut deadline = self
            .retry_at
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *deadline = Some(deadline.map_or(until, |previous| previous.max(until)));
    }
}

fn assign_ready_history_source<'a>(
    sources: &mut [(&'a str, usize)],
    preferred: Option<&str>,
    deferred: Option<&str>,
) -> Option<&'a str> {
    let (source, assigned) = sources
        .iter_mut()
        .min_by_key(|(source, assigned)| {
            (
                Some(*source) == deferred,
                *assigned,
                Some(*source) != preferred,
            )
        })?;
    *assigned += 1;
    Some(*source)
}

#[test]
fn replay_affinity_does_not_concentrate_parallel_pages_on_one_source() {
    let mut ready = [("primary", 0), ("backup", 0)];
    assert_eq!(
        assign_ready_history_source(&mut ready, Some("primary"), None),
        Some("primary")
    );
    assert_eq!(
        assign_ready_history_source(&mut ready, Some("primary"), None),
        Some("backup")
    );
    assert_eq!(
        assign_ready_history_source(&mut ready, Some("primary"), Some("primary")),
        Some("backup")
    );
    assert_eq!(
        assign_ready_history_source(&mut ready, Some("backup"), None),
        Some("primary")
    );
}

fn history_attempt_deadline(
    deadline: tokio::time::Instant,
    sources: &[&HistorySource],
) -> tokio::time::Instant {
    let now = tokio::time::Instant::now();
    let remaining = deadline.saturating_duration_since(now);
    let mut eligible = 0u32;
    let mut cooling = Vec::new();
    for source in sources {
        match source.retry_deadline() {
            Some(until) if until > now => cooling.push(until),
            _ => eligible += 1,
        }
    }
    cooling.sort_unstable();
    for until in cooling {
        // With an additional endpoint, its turn starts after the other
        // endpoints have each used one share of the remaining time.
        let start = deadline - remaining / (eligible + 1);
        if until > start {
            break;
        }
        eligible += 1;
    }
    provider_deadline(deadline, eligible.max(1) as usize)
}

#[test]
fn short_source_cooldowns_reserve_attempt_time() {
    let active = HistorySource {
        url: String::new(),
        fingerprint: String::new(),
        retry_at: Arc::default(),
    };
    let standby = HistorySource {
        retry_at: Arc::default(),
        ..active.clone()
    };
    let now = tokio::time::Instant::now();
    let deadline = now + Duration::from_secs(8);
    standby.defer_until(now + Duration::from_secs(1));
    assert!(history_attempt_deadline(deadline, &[&active, &standby]) < deadline);
    standby.defer_until(now + Duration::from_secs(7));
    assert_eq!(
        history_attempt_deadline(deadline, &[&active, &standby]),
        deadline
    );
    // The third provider cannot return before the first attempt ends,
    // but it can still be ready after both active providers have tried.
    let second_active = HistorySource {
        retry_at: Arc::default(),
        ..active.clone()
    };
    let third = HistorySource {
        retry_at: Arc::default(),
        ..active.clone()
    };
    let now = tokio::time::Instant::now();
    let deadline = now + Duration::from_secs(9);
    third.defer_until(now + Duration::from_secs(5));
    assert!(
        history_attempt_deadline(deadline, &[&active, &second_active, &third])
            < now + Duration::from_secs(4)
    );
}

fn retry_after_delay(value: &reqwest::header::HeaderValue, now: SystemTime) -> Option<Duration> {
    let value = value.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value.parse::<u64>().ok().map(Duration::from_secs);
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(date.duration_since(now).unwrap_or_default())
}

#[test]
fn retry_after_accepts_seconds_and_http_dates_and_rejects_invalid_values() {
    use reqwest::header::HeaderValue;
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_796_000_000);
    let date = httpdate::fmt_http_date(now + Duration::from_secs(7));
    let expired = httpdate::fmt_http_date(now - Duration::from_secs(1));
    assert_eq!(
        retry_after_delay(&HeaderValue::from_static("2"), now),
        Some(Duration::from_secs(2))
    );
    assert_eq!(
        retry_after_delay(&HeaderValue::from_str(&date).unwrap(), now),
        Some(Duration::from_secs(7))
    );
    assert_eq!(
        retry_after_delay(&HeaderValue::from_str(&expired).unwrap(), now),
        Some(Duration::ZERO)
    );
    for invalid in ["", "-1", "+1", "18446744073709551616", "unknown"] {
        assert_eq!(
            retry_after_delay(&HeaderValue::from_str(invalid).unwrap(), now),
            None
        );
    }
}

struct PublicSource {
    http: reqwest::Client,
    source: HistorySource,
    limits: HistoryLimits,
    remaining: Arc<AtomicUsize>,
    proof_reserve: usize,
    rpc_permits: Semaphore,
}

#[derive(Clone, Debug)]
struct HeadEvidence {
    receipts: [RpcReceipt; 3],
    parent: u64,
    time_and_height: BlockTimeAndHeight,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
struct HeadReadKey {
    source: String,
    genesis: String,
    slot: u64,
    hash: String,
    parent_hash: String,
    timestamp_ms: u64,
}

#[derive(Clone, Copy)]
enum HeadReadPhase {
    Opening,
    Closing,
}

type HeadReadEntries = Mutex<BTreeMap<HeadReadKey, Arc<OnceCell<HeadEvidence>>>>;

struct BatchHeads<'a> {
    opening: HeadReadEntries,
    pending_closing: HeadReadEntries,
    shared_closes: &'a AtomicU64,
}

impl<'a> BatchHeads<'a> {
    fn new(shared_closes: &'a AtomicU64) -> Self {
        Self {
            opening: Mutex::default(),
            pending_closing: Mutex::default(),
            shared_closes,
        }
    }

    async fn read(
        &self,
        source: &PublicSource,
        claim: &HistoryClaim,
        phase: HeadReadPhase,
    ) -> Result<HeadEvidence> {
        let key = HeadReadKey {
            source: source.source.fingerprint.clone(),
            genesis: claim.dataset.genesis_hash.clone(),
            slot: claim.head.slot,
            hash: claim.head.hash.clone(),
            parent_hash: claim.head.parent_hash.clone(),
            timestamp_ms: claim.head.timestamp_ms,
        };
        let entries = match phase {
            HeadReadPhase::Opening => &self.opening,
            HeadReadPhase::Closing => &self.pending_closing,
        };
        let entry = entries
            .lock()
            .map_err(|_| err("HISTORY_WORKER_LOCK"))?
            .entry(key.clone())
            .or_default()
            .clone();
        let mut charged = false;
        let evidence = entry
            .get_or_try_init(|| async {
                if matches!(phase, HeadReadPhase::Closing) {
                    tokio::time::sleep(CLOSING_HEAD_COLLECTION_TIME).await;
                    // New pages may join only before the RPC starts. A page
                    // reaching this point later needs a new source observation.
                    let mut pending = entries.lock().map_err(|_| err("HISTORY_WORKER_LOCK"))?;
                    if pending
                        .get(&key)
                        .is_some_and(|read| Arc::ptr_eq(read, &entry))
                    {
                        pending.remove(&key);
                    }
                }
                charged = true;
                source.head_receipts(claim).await
            })
            .await?;
        if !charged {
            // Each page retains these exact bytes, so charge both the raw
            // replies and their request parameters even when no HTTP was needed.
            for receipt in &evidence.receipts {
                source.charge(request_bytes(&receipt.params)? + receipt.response.len())?;
            }
            if matches!(phase, HeadReadPhase::Closing) {
                self.shared_closes.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(evidence.clone())
    }
}

fn request_bytes(params: &Value) -> Result<usize> {
    serde_json::to_vec(params)
        .map(|bytes| bytes.len())
        .map_err(|_| err("HISTORY_ENCODING"))
}

#[tokio::test]
async fn closing_head_reads_share_only_pages_ready_before_dispatch() {
    use axum::{routing::post, Json, Router};
    use tokio::sync::Semaphore;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let hash = bs58::encode([1u8; 32]).into_string();
    let parent_hash = bs58::encode([2u8; 32]).into_string();
    let calls = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Semaphore::new(0));
    let (first_sent, mut first_seen) = watch::channel(false);
    let serve = {
        let hash = hash.clone();
        let parent_hash = parent_hash.clone();
        let calls = calls.clone();
        let release = release.clone();
        move |Json(body): Json<Value>| {
            let (hash, parent_hash, calls, release, first_sent) = (
                hash.clone(),
                parent_hash.clone(),
                calls.clone(),
                release.clone(),
                first_sent.clone(),
            );
            async move {
                let value = match body["method"].as_str().unwrap() {
                    "getGenesisHash" => json!("genesis"),
                    "getSlot" => json!(100),
                    "getBlock" => {
                        let blockhash = if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            first_sent.send_replace(true);
                            release.acquire().await.unwrap().forget();
                            hash
                        } else {
                            bs58::encode([3u8; 32]).into_string()
                        };
                        json!({"blockhash":blockhash,"parentSlot":99,"previousBlockhash":parent_hash,"blockTime":1})
                    }
                    _ => unreachable!(),
                };
                Json(json!({"jsonrpc":"2.0","id":1,"result":value}))
            }
        }
    };
    let app = Router::new().route("/", post(serve));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let claim = HistoryClaim {
        id: "test".into(),
        epoch: "epoch".into(),
        session: 0,
        attempt: 1,
        lease_until_ms: 0,
        dataset: HistoryDataset {
            chain_key: "solana:localnet".into(),
            genesis_hash: "genesis".into(),
            scope_hash: "scope".into(),
            decoder_hash: "decoder".into(),
            source_fingerprint: "source".into(),
        },
        canonical_revision: 1,
        from: 1,
        to: 1,
        head: HistoryHead {
            slot: 100,
            hash,
            parent_hash,
            timestamp_ms: 1000,
        },
        last_rpc_source_fingerprint: None,
        preferred_rpc_source_fingerprint: None,
        deferred_rpc_source_fingerprint: None,
        first_block_hint: None,
        last_block_hint: None,
    };
    let source = || PublicSource {
        http: reqwest::Client::new(),
        source: HistorySource {
            url: url.clone(),
            fingerprint: "source".into(),
            retry_at: Arc::default(),
        },
        limits: HistoryLimits::default(),
        remaining: Arc::new(AtomicUsize::new(4096)),
        proof_reserve: 0,
        rpc_permits: Semaphore::new(HISTORY_PAGE_RPC_CONCURRENCY),
    };
    let (first, sibling, late) = (source(), source(), source());
    let shared = AtomicU64::default();
    let heads = BatchHeads::new(&shared);
    let phase = HeadReadPhase::Closing;
    let (one, two, three) = tokio::time::timeout(Duration::from_secs(3), async {
        tokio::join!(
            heads.read(&first, &claim, phase),
            heads.read(&sibling, &claim, phase),
            async {
                first_seen.wait_for(|sent| *sent).await.unwrap();
                let result = heads.read(&late, &claim, phase).await;
                release.add_permits(1);
                result
            },
        )
    })
    .await
    .expect("a late page must start its own head read while the first is held");
    assert_eq!(one.unwrap().receipts[2].response, two.unwrap().receipts[2].response);
    assert_eq!(three.unwrap_err().0, "HISTORY_CANONICAL_HEAD_CHANGED");
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(shared.load(Ordering::Relaxed), 1);
    let charged = first.remaining.load(Ordering::Relaxed);
    assert!(charged < 4096);
    assert_eq!(sibling.remaining.load(Ordering::Relaxed), charged);
    server.abort();
}

#[tokio::test]
async fn service_unavailable_with_a_retry_date_defers_further_requests() {
    use axum::{http, routing::post, Router};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = Router::new().route(
            "/",
            post(|| async {
                let retry = httpdate::fmt_http_date(SystemTime::now() + Duration::from_secs(5));
                (
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    [(http::header::RETRY_AFTER, retry)],
                )
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });
    let source = PublicSource {
        http: reqwest::Client::new(),
        source: HistorySource {
            url,
            fingerprint: String::new(),
            retry_at: Arc::default(),
        },
        limits: HistoryLimits::default(),
        remaining: Arc::new(AtomicUsize::new(1024)),
        proof_reserve: 0,
        rpc_permits: Semaphore::new(HISTORY_PAGE_RPC_CONCURRENCY),
    };
    assert_eq!(
        source
            .receipt("getGenesisHash", json!([]))
            .await
            .unwrap_err()
            .0,
        "HISTORY_HTTP_RETRY_AFTER"
    );
    assert!(source.source.cooling(tokio::time::Instant::now()));
    let before = source.remaining.load(Ordering::Relaxed);
    assert_eq!(
        source
            .receipt("getGenesisHash", json!([]))
            .await
            .unwrap_err()
            .0,
        "HISTORY_HTTP_RETRY_AFTER"
    );
    assert_eq!(source.remaining.load(Ordering::Relaxed), before);
    server.abort();
}

struct BlockEvidence {
    block: HistoryBlock,
    height: Option<u64>,
    receipts: [RpcReceipt; 2],
}

type BlockRead<'a> = Pin<Box<dyn Future<Output = Result<Option<BlockEvidence>>> + Send + 'a>>;

struct ReadHistoryPage {
    page: HistoryPage,
    deferred_slot: Option<u64>,
}

impl PublicSource {
    fn charge(&self, bytes: usize) -> Result<()> {
        self.charge_with_reserve(bytes, 0)
    }

    fn charge_with_reserve(&self, bytes: usize, reserve: usize) -> Result<()> {
        let previous = self
            .remaining
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                let available = remaining.saturating_sub(reserve);
                Some(remaining - bytes.min(available))
            })
            .map_err(|_| err("HISTORY_RESPONSE_BUDGET"))?;
        if bytes > previous.saturating_sub(reserve) {
            return Err(err("HISTORY_RESPONSE_BUDGET"));
        }
        Ok(())
    }

    async fn receipt(&self, method: &str, params: Value) -> Result<RpcReceipt> {
        let transaction_view = method == "getBlock"
            && matches!(
                params[1]["transactionDetails"].as_str(),
                Some("full" | "signatures")
            );
        // Block bodies and signatures leave room for boundary requests.
        let reserve = if transaction_view {
            self.proof_reserve
        } else {
            0
        };
        self.receipt_with_reserve(method, params, reserve).await
    }

    async fn receipt_with_reserve(
        &self,
        method: &str,
        params: Value,
        reserve: usize,
    ) -> Result<RpcReceipt> {
        let _permit = self
            .rpc_permits
            .acquire()
            .await
            .map_err(|_| err("HISTORY_RPC_UNAVAILABLE"))?;
        if self.source.cooling(tokio::time::Instant::now()) {
            return Err(err("HISTORY_HTTP_RETRY_AFTER"));
        }
        let maximum = self.limits.response_limit(method, &params);
        let charge = |bytes| self.charge_with_reserve(bytes, reserve);
        charge(request_bytes(&params)?)?;
        let mut response = self
            .http
            .post(&self.source.url)
            .json(&json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}))
            .send()
            .await
            .map_err(|_| err("HISTORY_SOURCE_UNREACHABLE"))?;
        let status = response.status();
        if matches!(
            status,
            reqwest::StatusCode::TOO_MANY_REQUESTS | reqwest::StatusCode::SERVICE_UNAVAILABLE
        ) {
            if let Some(until) = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| retry_after_delay(value, SystemTime::now()))
                // An expired date or zero delay adds no cooldown.
                // Apply the default status handling below instead.
                .filter(|delay| !delay.is_zero())
                .and_then(|delay| tokio::time::Instant::now().checked_add(delay))
            {
                self.source.defer_until(until);
                return Err(err("HISTORY_HTTP_RETRY_AFTER"));
            }
        }
        if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            // Share a short cooldown across pages when the provider gives
            // no usable Retry-After header.
            self.source
                .defer_until(tokio::time::Instant::now() + Duration::from_secs(1));
            return Err(err("HISTORY_HTTP_RATE_LIMIT"));
        }
        if !status.is_success() {
            return Err(err("HISTORY_HTTP_STATUS"));
        }
        if let Some(length) = response.content_length() {
            if length > maximum as u64 {
                return Err(err(RPC_RESPONSE_LIMIT));
            }
            let available = self
                .remaining
                .load(Ordering::Relaxed)
                .saturating_sub(reserve);
            if length > available as u64 {
                return Err(err("HISTORY_RESPONSE_BUDGET"));
            }
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| err("HISTORY_SOURCE_UNREACHABLE"))?
        {
            charge(chunk.len())?;
            if bytes
                .len()
                .checked_add(chunk.len())
                .is_none_or(|n| n > maximum)
            {
                return Err(err(RPC_RESPONSE_LIMIT));
            }
            bytes.extend(chunk);
        }
        Ok(RpcReceipt {
            method: method.into(),
            params,
            response: bytes,
        })
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        value(&self.receipt(method, params).await?)
    }

    async fn block_receipts(&self, slot: u64) -> Result<[RpcReceipt; 2]> {
        let (full, signatures) = tokio::try_join!(
            self.receipt("getBlock", finalized_block_params(slot, "full")),
            self.receipt("getBlock", finalized_block_params(slot, "signatures")),
        )?;
        Ok([full, signatures])
    }

    async fn block_evidence_before(
        &self,
        slot: u64,
        deadline: tokio::time::Instant,
    ) -> Result<Option<BlockEvidence>> {
        let Ok(receipts) = tokio::time::timeout_at(deadline, self.block_receipts(slot)).await
        else {
            return Ok(None);
        };
        let receipts = receipts?;
        let now = xone_observability::now_ms();
        let (block, block_time_and_height) = fetched_block_header(slot, &receipts[0], now)?;
        let (signatures, witness_time_and_height) = fetched_block_header(slot, &receipts[1], now)?;
        if signatures.hash != block.hash
            || signatures.parent_slot != block.parent_slot
            || signatures.parent_hash != block.parent_hash
        {
            return Err(err("HISTORY_TRANSACTION_SIGNATURE_MISMATCH"));
        }
        let height = reconcile_block_height(block_time_and_height, witness_time_and_height)?;
        Ok(Some(BlockEvidence {
            block,
            height,
            receipts,
        }))
    }

    async fn block_wave_before(
        &self,
        batch: &[u64],
        deadline: tokio::time::Instant,
        minimum_tail_wait: Duration,
        mut first_read: Option<BlockRead<'_>>,
    ) -> Result<Vec<BlockEvidence>> {
        let started = tokio::time::Instant::now();
        let mut reads = stream::FuturesUnordered::new();
        for (index, &slot) in batch.iter().enumerate() {
            let started = first_read.take();
            reads
                .push(async move { (index, self.await_block_read(slot, deadline, started).await) });
        }
        let mut ready = BTreeMap::new();
        let mut prefix = Vec::with_capacity(batch.len());
        let mut first_missing = batch.len();
        let mut until = deadline;
        while prefix.len() < first_missing {
            let Ok(Some((index, result))) = tokio::time::timeout_at(until, reads.next()).await
            else {
                break;
            };
            match result {
                Ok(Some(block)) => {
                    ready.insert(index, block);
                }
                Ok(None) => first_missing = first_missing.min(index),
                Err(error) if index > 0 && source_budget_or_availability_error(&error) => {
                    first_missing = first_missing.min(index);
                }
                Err(error) => return Err(error),
            }
            let retained = prefix.len();
            while prefix.len() < first_missing {
                let Some(block) = ready.remove(&prefix.len()) else {
                    break;
                };
                prefix.push(block);
            }
            if prefix.len() > retained {
                // Keep a progressing prefix alive within the original
                // block budget, which already reserves time for its proof.
                let now = tokio::time::Instant::now();
                until = (now + (now - started).max(minimum_tail_wait)).min(deadline);
            }
        }
        Ok(prefix)
    }

    async fn await_block_read(
        &self,
        slot: u64,
        deadline: tokio::time::Instant,
        started: Option<BlockRead<'_>>,
    ) -> Result<Option<BlockEvidence>> {
        if let Some(started) = started {
            return tokio::time::timeout_at(deadline, started)
                .await
                .unwrap_or(Ok(None));
        }
        self.block_evidence_before(slot, deadline).await
    }

    async fn hinted_block(
        &self,
        slot: u64,
        edge: &HistoryEdge,
        deadline: tokio::time::Instant,
    ) -> Result<Option<BlockEvidence>> {
        let result = self.block_evidence_before(slot, deadline).await?;
        if let Some(read) = &result {
            let mut observed = HistoryEdge::from_block(&read.block);
            observed.successor_height = read.height;
            edge.require_pin(&observed)?;
        }
        Ok(result)
    }

    async fn head_receipts(&self, c: &HistoryClaim) -> Result<HeadEvidence> {
        let (genesis, finalized, block) = tokio::try_join!(
            self.receipt("getGenesisHash", json!([])),
            self.receipt("getSlot", json!([{"commitment":"finalized"}])),
            self.header_receipt(c.head.slot),
        )?;
        if value(&genesis)?.as_str() != Some(&c.dataset.genesis_hash) {
            return Err(err("HISTORY_GENESIS_MISMATCH"));
        }
        if value(&finalized)?
            .as_u64()
            .ok_or_else(|| err("HISTORY_RPC_UNKNOWN"))?
            < c.head.slot
        {
            return Err(err("HISTORY_FINALIZED_HEAD_UNKNOWN"));
        }
        let block_value = value(&block)?;
        let time_and_height = block_time_and_height(&block_value);
        let (hash, parent, previous) =
            header(c.head.slot, &block_value, xone_observability::now_ms())?;
        if hash != c.head.hash || previous != c.head.parent_hash {
            return Err(err("HISTORY_CANONICAL_HEAD_CHANGED"));
        }
        Ok(HeadEvidence {
            receipts: [genesis, finalized, block],
            parent,
            time_and_height,
        })
    }

    async fn check_head(
        &self,
        claim: &HistoryClaim,
        heads: Option<&BatchHeads<'_>>,
        phase: HeadReadPhase,
    ) -> Result<HeadEvidence> {
        let result = match heads {
            Some(heads) => heads.read(self, claim, phase).await,
            None => self.head_receipts(claim).await,
        };
        match result {
            Err(error)
                if matches!(phase, HeadReadPhase::Opening)
                    && error.0 == "HISTORY_CANONICAL_HEAD_CHANGED" =>
            {
                Err(err(PINNED_HEAD_MISMATCH))
            }
            result => result,
        }
    }

    async fn header_receipt(&self, slot: u64) -> Result<RpcReceipt> {
        self.receipt("getBlock", finalized_header_params(slot)).await
    }

    async fn verify_restore_anchor(
        &self,
        slot: u64,
        expected: &RestoreAnchor,
        deadline: tokio::time::Instant,
        gate: &Arc<tokio::sync::OwnedMutexGuard<()>>,
        closing_reserve: usize,
    ) -> Result<(RestoreBlockWitness, BlockTimeAndHeight, usize)> {
        let full = expected.contents.is_some();
        let details = if full { "full" } else { "none" };
        let receipt = self
            .receipt_with_reserve(
                "getBlock",
                finalized_block_params(slot, details),
                closing_reserve,
            )
            .await?;
        let receipt_bytes = request_bytes(&receipt.params)?.saturating_add(receipt.response.len());
        let expected = expected.clone();
        let source_fingerprint = self.source.fingerprint.clone();
        let check = move || {
            let cancelled = || tokio::time::Instant::now() >= deadline;
            if cancelled() {
                return Err(err("HISTORY_SOURCE_DEADLINE"));
            }
            let block = if full { projected_block_value(&receipt)? } else { value(&receipt)? };
            let (observed, parent, previous) = header(slot, &block, xone_observability::now_ms())?;
            let facts = block_time_and_height(&block);
            if observed != expected.hash
                || previous != expected.parent_hash
                || expected.parent.is_some_and(|slot| slot != parent)
                || matches!((expected.height, facts.1), (Some(a), Some(b)) if a != b)
            {
                return Err(err("HISTORY_RESTORE_CANONICAL_CONFLICT"));
            }
            if let Some(contents) = expected.contents {
                let read = || {
                    let transactions = block_transactions_with_cancel(&receipt.params[1], &block, &cancelled)?;
                    let read = restore_block_contents(transactions, &cancelled)?;
                    if read.signatures != contents.signatures {
                        return Err(err("HISTORY_RESTORE_SIGNATURE_CONFLICT"));
                    }
                    if read.transactions != contents.transactions {
                        return Err(err("HISTORY_RESTORE_TRANSACTION_CONFLICT"));
                    }
                    verify_transaction_bodies(transactions, &cancelled)
                };
                read().map_err(|error| {
                    if cancelled() { err("HISTORY_SOURCE_DEADLINE") } else { error }
                })?;
            }
            Ok((
                RestoreBlockWitness {
                    slot,
                    block_hash: observed,
                    parent_slot: parent,
                    parent_hash: previous,
                    block_height: facts.1,
                    ordered_primary_signatures_sha256: expected.contents.map(|c| hex::encode(c.signatures)),
                    transaction_projection_sha256: expected.contents.map(|c| hex::encode(c.transactions)),
                    source_fingerprint,
                    response_sha256: hex::encode(Sha256::digest(&receipt.response)),
                },
                facts,
                receipt_bytes,
            ))
        };
        if full {
            let gate = gate.clone();
            tokio::task::spawn_blocking(move || {
                let _gate = gate;
                check()
            })
            .await
            .map_err(|_| err("HISTORY_READ"))?
        } else {
            check()
        }
    }

    async fn verify_restore_anchors(
        &self,
        target: &RestoreTarget,
        anchors: &BTreeMap<u64, RestoreAnchor>,
        witnesses: &Mutex<RestoreWitnesses>,
        deadline: tokio::time::Instant,
        gate: &Arc<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<()> {
        let genesis = async {
            if self.call("getGenesisHash", json!([])).await?.as_str()
                != Some(&target.dataset.genesis_hash)
            {
                return Err(err("HISTORY_GENESIS_MISMATCH"));
            }
            Ok(())
        };
        let (_, finalized) = tokio::try_join!(
            genesis,
            self.call("getSlot", json!([{"commitment":"finalized"}])),
        )?;
        let current = target.head.slot;
        if finalized
            .as_u64()
            .ok_or_else(|| err("HISTORY_RPC_UNKNOWN"))?
            < current
        {
            return Err(err("HISTORY_FINALIZED_HEAD_UNKNOWN"));
        }
        let expected = anchors
            .get(&current)
            .ok_or_else(|| err("HISTORY_COVERAGE_UNKNOWN"))?;
        let (opening, mut head_metadata, closing_reserve) =
            self.verify_restore_anchor(current, expected, deadline, gate, 0).await?;
        let pending = {
            let witnessed = witnesses.lock().map_err(|_| err("HISTORY_READ"))?;
            anchors
                .iter()
                .rev()
                .filter(|(&slot, _)| slot != current && !witnessed.blocks.contains_key(&slot))
                .collect::<Vec<_>>()
        };
        let mut blocks = BTreeMap::new();
        let mut unavailable = None;
        if !pending.is_empty() {
            // Leave time and the observed cost of one head read for closing
            // the current anchor after a slow or oversized supporting read.
            let check_until =
                deadline - deadline.saturating_duration_since(tokio::time::Instant::now()) / 4;
            let mut checks = pending.into_iter().map(|(&slot, anchor)| async move {
                let (block, _, _) = self
                    .verify_restore_anchor(slot, anchor, check_until, gate, closing_reserve)
                    .await?;
                Ok::<_, xone_domain::Error>(block)
            });
            let mut reads = stream::FuturesUnordered::new();
            reads.extend(checks.by_ref().take(RESTORE_PARALLEL_READS));
            let mut continue_reading = true;
            while !reads.is_empty() {
                let result = match tokio::time::timeout_at(check_until, reads.next()).await {
                    Ok(Some(result)) => result,
                    Ok(None) => break,
                    Err(_) => {
                        if unavailable.is_none() {
                            unavailable = Some(err("HISTORY_SOURCE_DEADLINE"));
                        }
                        break;
                    }
                };
                match result {
                    Ok(block) => {
                        blocks.insert(block.slot, block);
                    }
                    Err(error) => {
                        if !source_budget_or_availability_error(&error) {
                            return Err(error);
                        }
                        // A pruned slot describes an individual gap. A
                        // failed transport or response budget applies to
                        // this source while outstanding reads drain.
                        continue_reading &= can_probe_retention(&error);
                        if unavailable.as_ref().is_none_or(|prior| {
                            source_retry_priority(&error) > source_retry_priority(prior)
                        }) {
                            unavailable = Some(error);
                        }
                    }
                }
                if continue_reading {
                    if let Some(next) = checks.next() {
                        reads.push(next);
                    }
                }
            }
        }
        let (closing, closing_metadata, _) =
            self.verify_restore_anchor(current, expected, deadline, gate, 0).await?;
        if opening.parent_slot != closing.parent_slot {
            return Err(err("HISTORY_RESTORE_CANONICAL_CONFLICT"));
        }
        head_metadata.1 = reconcile_block_height(head_metadata, closing_metadata)
            .map_err(|_| err("HISTORY_RESTORE_CANONICAL_CONFLICT"))?;
        {
            let mut witnessed = witnesses.lock().map_err(|_| err("HISTORY_READ"))?;
            if let Some((prior_parent, prior_metadata)) = witnessed.head {
                if prior_parent != opening.parent_slot {
                    return Err(err("HISTORY_RESTORE_CANONICAL_CONFLICT"));
                }
                head_metadata.1 = reconcile_block_height(prior_metadata, head_metadata)
                    .map_err(|_| err("HISTORY_RESTORE_CANONICAL_CONFLICT"))?;
            }
            witnessed.head = Some((opening.parent_slot, head_metadata));
            witnessed.sources.insert(
                opening.source_fingerprint,
                RestoreHeadWitness {
                    opening_response_sha256: opening.response_sha256,
                    closing_response_sha256: closing.response_sha256,
                },
            );
            witnessed.blocks.extend(blocks);
            if witnessed.blocks.len() + 1 == anchors.len() {
                return Ok(());
            }
        }
        Err(unavailable.unwrap_or_else(|| err("HISTORY_COVERAGE_UNKNOWN")))
    }

    async fn retention_floor(self, c: &HistoryClaim) -> Result<RetentionObservation> {
        // Let the floor request overlap the anchor reads, but interpret its
        // result only after checking the source's chain and finalized head.
        let mut head = std::pin::pin!(self.head_receipts(c));
        let mut floor = std::pin::pin!(self.call("getFirstAvailableBlock", json!([])));
        let (head, floor) = tokio::select! {
            result = &mut head => (result?, floor.await?),
            result = &mut floor => (head.await?, result?),
        };
        let floor = floor
            .as_u64()
            .filter(|slot| c.from < *slot && *slot <= head.parent)
            .ok_or_else(|| err("HISTORY_RETENTION_UNKNOWN"))?;
        let block = value(&self.header_receipt(floor).await?)?;
        let (hash, _, _) = header(floor, &block, xone_observability::now_ms())?;
        if floor == head.parent && hash != c.head.parent_hash {
            return Err(err("HISTORY_CANONICAL_HEAD_CHANGED"));
        }
        let (_, floor_height) = block_time_and_height(&block);
        // Close the read on the same source before validating the height
        // distance. Either observation may supply the head height.
        let closing = self.head_receipts(c).await?;
        if closing.parent != head.parent {
            return Err(err("HISTORY_CANONICAL_HEAD_CHANGED"));
        }
        let head_height = reconcile_block_height(head.time_and_height, closing.time_and_height)
            .map_err(|_| err("HISTORY_CANONICAL_HEAD_CHANGED"))?;
        if let (Some(floor_height), Some(head_height)) = (floor_height, head_height) {
            // Block height counts produced blocks, while slot distance also
            // includes skipped slots. The bound head's parent is exactly
            // one produced block behind it.
            let distance = if floor == head.parent {
                1..=1
            } else {
                2..=c.head.slot - floor
            };
            if !head_height
                .checked_sub(floor_height)
                .is_some_and(|height| distance.contains(&height))
            {
                return Err(err("HISTORY_BLOCK_HEIGHT_CONFLICT"));
            }
        }
        Ok(RetentionObservation {
            slot: floor,
            source: self.source.fingerprint.clone(),
        })
    }

    async fn successor_lookup(&self, to: u64, head: u64) -> Result<(RpcReceipt, u64)> {
        let lookup = self
            .receipt(
                "getBlocksWithLimit",
                json!([to+1,1,{"commitment":"finalized"}]),
            )
            .await?;
        let next = value(&lookup)?;
        let rows = next
            .as_array()
            .ok_or_else(|| err("HISTORY_SUCCESSOR_UNKNOWN"))?;
        let slot = match rows.as_slice() {
            [] => return Err(err("HISTORY_RPC_UNAVAILABLE")),
            [row] => row
                .as_u64()
                .filter(|s| to < *s && *s <= head)
                .ok_or_else(|| err("HISTORY_SUCCESSOR_UNKNOWN"))?,
            _ => return Err(err("HISTORY_SUCCESSOR_UNKNOWN")),
        };
        Ok((lookup, slot))
    }

    async fn successor_receipts(
        &self,
        c: &HistoryClaim,
        to: u64,
        head_parent: u64,
        head_height: Option<u64>,
        expected: Option<u64>,
    ) -> Result<(Vec<RpcReceipt>, HistoryEdge)> {
        let pin = c.last_block_hint.as_ref().filter(|_| to == c.to);
        let pinned_slot = pin.and_then(|edge| edge.successor.as_ref().map(|(slot, _)| *slot));
        let check_pin = |observed: HistoryEdge| -> Result<HistoryEdge> {
            if let Some(pin) = pin {
                pin.require_pin(&observed)?;
            }
            Ok(observed)
        };
        let anchored = || {
            check_pin(HistoryEdge {
                predecessor: (head_parent, c.head.parent_hash.clone()),
                successor: Some((c.head.slot, c.head.hash.clone())),
                successor_height: head_height,
            })
        };
        if head_parent <= to {
            if expected.is_some() {
                return Err(err("HISTORY_SUCCESSOR_UNKNOWN"));
            }
            return Ok((Vec::new(), anchored()?));
        }
        let expected = expected.or(pinned_slot);
        let candidate = expected.unwrap_or(to + 1);
        if candidate > c.head.slot {
            return Err(err(PINNED_BOUNDARY_MISMATCH));
        }
        let lookup = async {
            let (receipt, slot) = self.successor_lookup(to, c.head.slot).await?;
            if expected.is_some_and(|expected| slot != expected) {
                return Err(err(if pinned_slot.is_some() {
                    PINNED_BOUNDARY_MISMATCH
                } else {
                    "HISTORY_SUCCESSOR_UNKNOWN"
                }));
            }
            Ok((receipt, slot))
        };
        if candidate == c.head.slot {
            // Any earlier slot would disagree with the expected successor.
            // The finalized head already has opening and closing receipts.
            let (receipt, _) = lookup.await?;
            return Ok((vec![receipt], anchored()?));
        }
        let ((lookup, slot), matched_header) = {
            let mut lookup = std::pin::pin!(lookup);
            let mut candidate_read = std::pin::pin!(self.header_receipt(candidate));
            let (found, candidate_result) = tokio::select! {
                found = &mut lookup => (found?, None),
                result = &mut candidate_read => (lookup.await?, Some(result)),
            };
            if found.1 == c.head.slot {
                return Ok((vec![found.0], anchored()?));
            }
            let matched_header = if found.1 == candidate {
                Some(match candidate_result {
                    Some(result) => result?,
                    None => candidate_read.await?,
                })
            } else {
                // Discard even a failed adjacent read if the slot was skipped.
                None
            };
            (found, matched_header)
        };
        let block = match matched_header {
            Some(block) => block,
            None => self.header_receipt(slot).await?,
        };
        let observed = value(&block)?;
        let (hash, parent, parent_hash) = header(slot, &observed, xone_observability::now_ms())?;
        let edge = check_pin(HistoryEdge {
            predecessor: (parent, parent_hash),
            successor: Some((slot, hash)),
            successor_height: block_time_and_height(&observed).1,
        })?;
        Ok((vec![lookup, block], edge))
    }

    async fn enumerate_range(&self, from: u64, to: u64) -> Result<RpcReceipt> {
        self.receipt("getBlocks", json!([from,to,{"commitment":"finalized"}]))
            .await
    }

    fn enumerated_slots(&self, from: u64, to: u64, receipt: &RpcReceipt) -> Result<Vec<u64>> {
        let enumerated = value(receipt)?;
        let listed = enumerated
            .as_array()
            .ok_or_else(|| err("HISTORY_ENUMERATION"))?;
        if listed.len() > self.limits.page_slots as usize {
            return Err(err("HISTORY_ENUMERATION"));
        }
        let mut slots = Vec::with_capacity(listed.len());
        for row in listed {
            let slot = row.as_u64().ok_or_else(|| err("HISTORY_ENUMERATION"))?;
            if slot < from || slot > to || slots.last().is_some_and(|p| *p >= slot) {
                return Err(err("HISTORY_ENUMERATION"));
            }
            slots.push(slot);
        }
        Ok(slots)
    }

    async fn fetch(
        mut self,
        c: &HistoryClaim,
        deadline: tokio::time::Instant,
        heads: Option<&BatchHeads<'_>>,
    ) -> Result<ReadHistoryPage> {
        let start = tokio::time::Instant::now();
        let initial_budget = self.remaining.load(Ordering::Relaxed);
        self.proof_reserve = (initial_budget / 8).min(MAX_PAGE_PROOF_RESERVE_BYTES);
        let left_slot = c
            .first_block_hint
            .as_ref()
            .and_then(|edge| edge.successor.as_ref().map(|(slot, _)| *slot));
        let hint = c
            .first_block_hint
            .as_ref()
            .zip(left_slot.filter(|slot| (c.from..=c.to).contains(slot)));
        let mut first_read: Option<BlockRead<'_>> = hint
            .map(|(edge, slot)| Box::pin(self.hinted_block(slot, edge, deadline)) as BlockRead<'_>);
        let mut open = std::pin::pin!(async {
            let mut head = std::pin::pin!(self.check_head(c, heads, HeadReadPhase::Opening));
            let mut listing = std::pin::pin!(self.enumerate_range(c.from, c.to));
            // Hold the listing until the pinned head has passed verification.
            Ok::<_, xone_domain::Error>(tokio::select! {
                result = &mut head => (result?, listing.await?),
                result = &mut listing => (head.await?, result?),
            })
        });
        let (opening, initial_listing) = if let Some(read) = first_read.as_mut()
        {
            tokio::select! {
                biased;
                metadata = &mut open => metadata,
                result = read => {
                    first_read = Some(Box::pin(std::future::ready(result)));
                    open.await
                }
            }
        } else {
            open.await
        }?;
        let head_parent = opening.parent;
        let head_time_and_height = opening.time_and_height;
        let mut opening = opening.receipts;
        let slots = self.enumerated_slots(c.from, c.to, &initial_listing)?;
        let left_expected = left_slot.filter(|slot| *slot <= c.to);
        let right_expected = c
            .last_block_hint
            .as_ref()
            .map(|edge| (edge.predecessor.0 >= c.from).then_some(edge.predecessor.0));
        if slots.is_empty() && (left_expected.is_some() || right_expected.flatten().is_some()) {
            return Err(err("HISTORY_COVERAGE_UNKNOWN"));
        }
        let left_listing_conflict = left_slot.is_some() && slots.first().copied() != left_expected;
        let right_listing_conflict =
            right_expected.is_some_and(|slot| slots.last().copied() != slot);
        if left_listing_conflict || right_listing_conflict {
            return Err(err(PINNED_BOUNDARY_MISMATCH));
        }
        // A shortened page needs a range proof and then a second head check.
        // Use two metadata rounds at the observed opening pace as an estimate.
        let metadata_reserve = start
            .elapsed()
            .saturating_mul(2)
            .max(deadline.duration_since(start) / 10);
        let metadata_bytes = opening
            .iter()
            .chain([&initial_listing])
            .map(|receipt| receipt.response.len())
            .sum::<usize>()
            .saturating_mul(2);
        let minimum_tail_wait = deadline.duration_since(start) / 4;
        let mut produced = Vec::with_capacity(slots.len());
        // The listing has confirmed the hinted first slot. Seed the height
        // check from its durable boundary even if the fresh RPC omits it.
        let mut last_height = hint
            .and_then(|(edge, _)| edge.successor_height)
            .map(|height| (0, height));
        let mut block_evidence = Vec::with_capacity(2 * slots.len());
        let mut retained_bytes = opening.iter_mut().try_fold(0usize, |len, receipt| {
            receipt.encoded_len().map(|size| len + size + 1)
        })?;
        let mut largest_block = 0usize;
        let mut longest_wave = Duration::ZERO;
        let mut full_successor = None;
        let mut pending_successor = None;
        let mut wave_limit = 2;
        let mut deferred_slot = None;
        // Start with two slots to measure the response size. A wider wave can
        // queue the next slot's RPCs as soon as any request releases a permit.
        'waves: while produced.len() < slots.len() {
            let tail = &slots[produced.len()..];
            let batch = &tail[..wave_limit.min(tail.len())];
            let wave_started = tokio::time::Instant::now();
            let reserved_deadline = deadline
                .checked_sub(metadata_reserve)
                .filter(|end| *end > wave_started);
            if !produced.is_empty() && reserved_deadline.is_none() {
                break;
            }
            let block_deadline = if batch.len() > 1 || !produced.is_empty() {
                reserved_deadline.unwrap_or(deadline)
            } else {
                deadline
            };
            let reads = if slots.len() == 1 {
                // The exact listing has fixed the boundary of any successful
                // page. Prove it during the block read, then recheck the head.
                let (block, successor) = tokio::try_join!(
                    self.await_block_read(batch[0], block_deadline, first_read.take()),
                    self.successor_receipts(c, c.to, head_parent, head_time_and_height.1, None),
                )?;
                full_successor = Some(Ok(successor));
                Ok(block.into_iter().collect())
            } else {
                let mut reads = std::pin::pin!(self.block_wave_before(
                    batch,
                    block_deadline,
                    minimum_tail_wait,
                    first_read.take(),
                ));
                if batch.len() == tail.len() && head_parent > c.to {
                    let successor = pending_successor.insert(Box::pin(self.successor_receipts(
                        c,
                        c.to,
                        head_parent,
                        head_time_and_height.1,
                        None,
                    )));
                    tokio::select! {
                        biased;
                        // Start the block reads first. The successor can use
                        // a permit as soon as one response finishes.
                        result = &mut reads => result,
                        proof = successor => {
                            full_successor = Some(match proof {
                                Err(error) if error.0 == PINNED_BOUNDARY_MISMATCH => return Err(error),
                                proof => proof,
                            });
                            reads.await
                        }
                    }
                } else {
                    reads.await
                }
            };
            let wave = match reads {
                Ok(receipts) => receipts,
                Err(error)
                    if !produced.is_empty() && source_budget_or_availability_error(&error) =>
                {
                    deferred_slot = Some(batch[0]);
                    break;
                }
                Err(error) => return Err(error),
            };
            if wave.is_empty() {
                if produced.is_empty() {
                    return Err(err("HISTORY_SOURCE_DEADLINE"));
                }
                deferred_slot = Some(batch[0]);
                break;
            }
            longest_wave = longest_wave.max(wave_started.elapsed());
            deferred_slot = batch.get(wave.len()).copied();
            for BlockEvidence {
                block,
                height,
                mut receipts,
            } in wave
            {
                if produced.is_empty() {
                    if let Some(pin) = &c.first_block_hint {
                        let mut observed = HistoryEdge::from_block(&block);
                        observed.successor_height = height;
                        pin.require_pin(&observed)?;
                    }
                }
                if c.last_block_hint.as_ref().is_some_and(|edge| {
                    edge.predecessor.0 == block.slot && edge.predecessor.1 != block.hash
                }) {
                    return Err(err(PINNED_BOUNDARY_MISMATCH));
                }
                retained_bytes += receipts.iter_mut().try_fold(0usize, |len, receipt| {
                    receipt.encoded_len().map(|size| len + size + 1)
                })?;
                retained_bytes += serde_json::to_vec(&block)
                    .map_err(|_| err("HISTORY_ENCODING"))?
                    .len();
                if retained_bytes > self.limits.max_batch_bytes {
                    if produced.is_empty() {
                        return Err(err("HISTORY_PAGE_BUDGET"));
                    }
                    deferred_slot = None;
                    break 'waves;
                }
                verify_block_parent(&block, produced.last(), c.from)?;
                verify_block_height(&mut last_height, produced.len(), height)?;
                largest_block = largest_block.max(receipts.iter().map(|r| r.response.len()).sum());
                produced.push(block);
                block_evidence.extend(receipts);
            }
            let unread = slots.len() - produced.len();
            if unread == 0 {
                break;
            }
            // Reserve another metadata round. Use the observed block sizes
            // and elapsed time to decide whether to attempt the next wave.
            let remaining = self.remaining.load(Ordering::Relaxed);
            let page_left =
                (self.limits.max_batch_bytes / 4 * 3).saturating_sub(initial_budget - remaining);
            let available = remaining
                .saturating_sub(self.proof_reserve)
                .min(page_left.saturating_sub(metadata_bytes));
            wave_limit = available
                .checked_div(largest_block)
                .unwrap_or(HISTORY_PAGE_RPC_CONCURRENCY)
                .min(HISTORY_PAGE_RPC_CONCURRENCY);
            if deferred_slot.is_some()
                || wave_limit == 0
                || longest_wave + metadata_reserve
                    >= deadline.saturating_duration_since(tokio::time::Instant::now())
            {
                break;
            }
        }
        // A shortened range needs its own successor. Cancel any full-range
        // read before spending the remaining budget on that shorter proof.
        if produced.len() != slots.len() {
            drop(pending_successor.take());
            full_successor = None;
        }
        let mut initial_listing = Some(initial_listing);
        let mut page = HistoryPage {
            dataset: c.dataset.clone(),
            canonical_revision: c.canonical_revision,
            history_epoch: c.epoch.clone(),
            verification: PAGE_VERIFICATION.into(),
            historical_accounts_complete: false,
            skipped: Vec::new(),
            genesis_hash: c.dataset.genesis_hash.clone(),
            source_fingerprint: c.dataset.source_fingerprint.clone(),
            rpc_source_fingerprint: Some(self.source.fingerprint.clone()),
            from: c.from,
            to: c.to,
            head: c.head.clone(),
            produced,
            raw: Vec::new(),
        };
        loop {
            let retained = &slots[..page.produced.len()];
            // The selected prefix determines the only successor that the
            // page must prove. An unread tail is outside that boundary.
            let (mut enumeration, (mut successor, right)) =
                if let Some(&next) = slots.get(retained.len()) {
                    page.to = next - 1;
                    let evidence = tokio::try_join!(
                        self.enumerate_range(c.from, page.to),
                        self.successor_receipts(
                            c,
                            page.to,
                            head_parent,
                            head_time_and_height.1,
                            Some(next)
                        ),
                    )?;
                    if self.enumerated_slots(c.from, page.to, &evidence.0)? != retained {
                        return Err(err("HISTORY_ENUMERATION_INCOMPLETE"));
                    }
                    evidence
                } else {
                    let successor = match (full_successor.take(), pending_successor.take()) {
                        (Some(proof), _) => proof?,
                        (None, Some(read)) => read.await?,
                        (None, None) => {
                            self.successor_receipts(
                                c,
                                page.to,
                                head_parent,
                                head_time_and_height.1,
                                None,
                            )
                            .await?
                        }
                    };
                    let enumeration = initial_listing
                        .take()
                        .ok_or_else(|| err("HISTORY_ENUMERATION_MISSING"))?;
                    (enumeration, successor)
                };
            if page.produced.is_empty() {
                if let Some(pin) = &c.first_block_hint {
                    pin.require_pin(&right)?;
                }
            }
            if let Some(height) = c
                .last_block_hint
                .as_ref()
                .filter(|_| page.to == c.to)
                .and_then(|pin| pin.successor_height)
            {
                verify_block_height(&mut last_height, page.produced.len(), Some(height))
                    .map_err(|_| err(PINNED_BOUNDARY_MISMATCH))?;
            }
            match page.produced.last() {
                Some(last)
                    if last.slot == right.predecessor.0 && last.hash == right.predecessor.1 => {}
                None if right.predecessor.0 < page.from => {}
                _ if head_parent <= page.to => {
                    return Err(err("HISTORY_ENUMERATION_HEAD_PARENT"));
                }
                _ => return Err(err("HISTORY_COVERAGE_UNKNOWN")),
            }
            page.skipped = skipped_ranges(c.from, page.to, retained);
            let closing = self.check_head(c, heads, HeadReadPhase::Closing).await?;
            if head_parent != closing.parent
                || reconcile_block_height(head_time_and_height, closing.time_and_height).is_err()
            {
                return Err(err("HISTORY_CANONICAL_HEAD_CHANGED"));
            }
            let mut closing = closing.receipts;
            let raw_len = opening
                .iter_mut()
                .chain([&mut enumeration])
                .chain(&mut block_evidence)
                .chain(&mut successor)
                .chain(&mut closing)
                .try_fold(0usize, |len, receipt| {
                    receipt.encoded_len().map(|size| len + size + 1)
                })?;
            let page_len = serde_json::to_vec(&page)
                .map_err(|_| err("HISTORY_ENCODING"))?
                .len();
            if page_len + raw_len.saturating_sub(1) > self.limits.max_batch_bytes {
                if page.produced.len() <= 1 {
                    return Err(err("HISTORY_PAGE_BUDGET"));
                }
                // Keep the downloaded prefix, then prove its shorter range
                // and close it under the same deadline and transfer budget.
                page.produced.truncate(page.produced.len() - 1);
                block_evidence.truncate(2 * page.produced.len());
                continue;
            }
            page.raw.extend(opening);
            page.raw.push(enumeration);
            page.raw.extend(block_evidence);
            page.raw.extend(successor);
            page.raw.extend(closing.into_iter().rev());
            return Ok(ReadHistoryPage {
                page,
                deferred_slot,
            });
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn a_durable_successor_qualifies_the_entire_history_read() {
    use axum::{routing::post, Json, Router};

    fn hash(byte: u8) -> String {
        bs58::encode([byte; 32]).into_string()
    }

    let different_successor = Arc::new(AtomicBool::new(true));
    let source_state = different_successor.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/",
        post(move |Json(request): Json<Value>| {
            let wrong = source_state.load(Ordering::Relaxed);
            async move {
                let result = match request["method"].as_str().unwrap() {
                    "getGenesisHash" => json!(hash(99)),
                    "getSlot" => json!(16),
                    "getBlocks" => json!([12]),
                    "getBlocksWithLimit" => json!([14]),
                    "getBlock" => {
                        let slot = request["params"][0].as_u64().unwrap();
                        let parent = if slot == 14 { 12 } else { slot - 1 };
                        let byte = if slot == 14 && wrong { 42 } else { slot as u8 };
                        let height = if slot >= 14 { slot - 1 } else { slot };
                        let mut block = json!({"blockhash":hash(byte),"parentSlot":parent,
                        "previousBlockhash":hash(parent as u8),"blockTime":1,"blockHeight":height});
                        match request["params"][1]["transactionDetails"].as_str().unwrap() {
                            "full" => block["transactions"] = json!([]),
                            "signatures" => block["signatures"] = json!([]),
                            "none" => (),
                            _ => unreachable!(),
                        }
                        block
                    }
                    _ => unreachable!(),
                };
                Json(json!({"jsonrpc":"2.0","id":1,"result":result}))
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let claim = HistoryClaim {
        id: "pin".into(),
        epoch: "epoch".into(),
        session: 1,
        attempt: 1,
        lease_until_ms: 0,
        dataset: HistoryDataset {
            chain_key: "solana:localnet".into(),
            genesis_hash: hash(99),
            scope_hash: "scope".into(),
            decoder_hash: "decoder".into(),
            source_fingerprint: "source".into(),
        },
        canonical_revision: 1,
        from: 12,
        to: 13,
        head: HistoryHead {
            slot: 16,
            hash: hash(16),
            parent_hash: hash(15),
            timestamp_ms: 1000,
        },
        last_rpc_source_fingerprint: None,
        preferred_rpc_source_fingerprint: None,
        deferred_rpc_source_fingerprint: None,
        first_block_hint: None,
        last_block_hint: Some(HistoryEdge {
            predecessor: (12, hash(12)),
            successor: Some((14, hash(14))),
            successor_height: Some(13),
        }),
    };
    let source = || PublicSource {
        http: reqwest::Client::new(),
        source: HistorySource {
            url: url.clone(),
            fingerprint: HistoryRegistration::rpc_fingerprint(&url).unwrap(),
            retry_at: Arc::default(),
        },
        limits: HistoryLimits::default(),
        remaining: Arc::new(AtomicUsize::new(64 << 10)),
        proof_reserve: 0,
        rpc_permits: Semaphore::new(HISTORY_PAGE_RPC_CONCURRENCY),
    };
    let deadline = || tokio::time::Instant::now() + Duration::from_secs(3);
    let rejected = source().fetch(&claim, deadline(), None).await;
    assert_eq!(rejected.err().unwrap().0, PINNED_BOUNDARY_MISMATCH);
    different_successor.store(false, Ordering::Relaxed);
    let read = source().fetch(&claim, deadline(), None).await.unwrap();
    let (_, right, _) = validate_page(
        &claim,
        &read.page,
        &HistoryLimits::default(),
        xone_observability::now_ms(),
        false,
        &|| false,
        |_, _, _| Ok(()),
    )
    .unwrap();
    assert_eq!(right, claim.last_block_hint.unwrap());
    server.abort();
}

#[cfg(test)]
#[tokio::test]
async fn parallel_block_receipts_share_the_decoded_response_budget() {
    use axum::{routing::post, Json, Router};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let app = Router::new().route(
            "/",
            post(|| async { Json(json!({"jsonrpc":"2.0","id":1,"result":"x".repeat(320)})) }),
        );
        axum::serve(listener, app).await.unwrap();
    });
    let mut source = PublicSource {
        http: reqwest::Client::new(),
        source: HistorySource {
            url,
            fingerprint: String::new(),
            retry_at: Arc::default(),
        },
        limits: HistoryLimits {
            max_response_bytes: 512,
            max_batch_bytes: 1024,
            ..HistoryLimits::default()
        },
        remaining: Arc::new(AtomicUsize::new(1024)),
        proof_reserve: 0,
        rpc_permits: Semaphore::new(HISTORY_PAGE_RPC_CONCURRENCY),
    };
    let [full, signatures] = source.block_receipts(123).await.unwrap();
    assert_eq!(full.response, signatures.response);
    assert!(full.response.len() + signatures.response.len() > 640);
    source.proof_reserve = 256;
    source.remaining.store(512, Ordering::Relaxed);
    let error = source
        .receipt("getBlock", full.params.clone())
        .await
        .unwrap_err();
    assert_eq!(error.0, "HISTORY_RESPONSE_BUDGET");
    assert_eq!(
        source.remaining.load(Ordering::Relaxed),
        512 - request_bytes(&full.params).unwrap()
    );
    source.remaining.store(640, Ordering::Relaxed);
    let budget_error = tokio::time::timeout(Duration::from_secs(2), source.block_receipts(123))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(budget_error.0, "HISTORY_RESPONSE_BUDGET");
    assert!(source.remaining.load(Ordering::Relaxed) >= 256);
    source.remaining.store(256, Ordering::Relaxed);
    assert!(source.charge(128).is_ok());
    assert_eq!(source.charge(129).unwrap_err().0, "HISTORY_RESPONSE_BUDGET");
    assert_eq!(source.remaining.load(Ordering::Relaxed), 0);
    assert_eq!(source.charge(1).unwrap_err().0, "HISTORY_RESPONSE_BUDGET");
    server.abort();
}

/// One scheduler per Parser, shared by all its chains. A bounded step can
/// overshoot a duty-cycle window by one step. Time already spent waiting
/// during that step contributes to the interval needed to repay its charge.
#[derive(Debug)]
pub struct HistoryScheduler {
    share: f64,
    next: Option<Instant>,
    pub last_work: Duration,
    pub cooldown: Duration,
}
impl HistoryScheduler {
    pub fn new(share: f64) -> Result<Self> {
        if !share.is_finite() || !(0.0..=0.25).contains(&share) {
            return Err(err("HISTORY_SHARE"));
        }
        Ok(Self {
            share: share.min(0.15),
            next: Some(Instant::now()),
            last_work: Duration::ZERO,
            cooldown: Duration::ZERO,
        })
    }
    pub fn delay(&self, now: Instant) -> Duration {
        if self.share == 0.0 {
            Duration::from_secs(1)
        } else {
            self.next
                .map_or(Duration::MAX, |next| next.saturating_duration_since(now))
        }
    }
    pub fn finish(&mut self, started: Instant, finished: Instant) {
        self.finish_charged(
            started,
            finished,
            finished.saturating_duration_since(started),
        );
    }
    fn finish_charged(&mut self, started: Instant, finished: Instant, work: Duration) {
        self.last_work = work;
        let interval =
            Duration::try_from_secs_f64(work.as_secs_f64() / self.share.max(f64::MIN_POSITIVE))
                .unwrap_or(Duration::MAX);
        self.cooldown = interval.saturating_sub(finished.saturating_duration_since(started));
        self.next = finished.checked_add(self.cooldown);
    }
}

#[test]
fn dedicated_rpc_wait_counts_toward_the_interval_required_by_the_worker_share() {
    let started = Instant::now();
    let finished = started + Duration::from_millis(500);
    let mut scheduler = HistoryScheduler::new(0.15).unwrap();
    scheduler.finish_charged(started, finished, Duration::from_millis(90));
    assert_eq!(scheduler.last_work, Duration::from_millis(90));
    assert_eq!(scheduler.delay(finished), Duration::from_millis(100));
    scheduler.finish_charged(started, finished, Duration::from_millis(60));
    assert_eq!(scheduler.delay(finished), Duration::ZERO);
}

#[derive(Default)]
struct HistoryTurnWork(AtomicU64);

impl HistoryTurnWork {
    fn add_elapsed(&self, started: Instant) {
        self.charge(started.elapsed());
    }

    fn charge(&self, elapsed: Duration) {
        let elapsed = elapsed.as_nanos().min(u64::MAX as u128) as u64;
        let _ = self
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |total| {
                Some(total.saturating_add(elapsed))
            });
    }

    fn charged(&self) -> Duration {
        Duration::from_nanos(self.0.load(Ordering::Relaxed))
    }

    async fn elapsed<F: Future>(meter: Option<&Self>, future: F) -> F::Output {
        let started = meter.map(|_| Instant::now());
        let result = future.await;
        if let Some((meter, started)) = meter.zip(started) {
            meter.add_elapsed(started);
        }
        result
    }

    async fn active<F: Future>(meter: Option<&Self>, future: F) -> F::Output {
        let Some(meter) = meter else {
            return future.await;
        };
        let mut future = std::pin::pin!(future);
        poll_fn(|cx| {
            let started = Instant::now();
            let result = future.as_mut().poll(cx);
            meter.add_elapsed(started);
            result
        })
        .await
    }
}

#[derive(Default)]
struct ArchiveWork(Mutex<Vec<(Instant, Instant)>>);

impl ArchiveWork {
    async fn observe<T>(work: Option<&Self>, future: impl Future<Output = Result<T>>) -> Result<T> {
        let start = work.map(|_| Instant::now());
        let result = future.await;
        if let Some((work, start)) = work.zip(start) {
            let end = Instant::now();
            work.0
                .lock()
                .map_err(|_| err("HISTORY_ARCHIVE_WORK_LOCK"))?
                .push((start, end));
        }
        result
    }

    fn elapsed(self) -> Result<Duration> {
        let mut spans = self
            .0
            .into_inner()
            .map_err(|_| err("HISTORY_ARCHIVE_WORK_LOCK"))?;
        spans.sort_unstable();
        let mut end = None;
        let mut elapsed = Duration::ZERO;
        for (from, to) in spans {
            let previous = end.unwrap_or(from);
            elapsed += to.saturating_duration_since(from.max(previous));
            end = Some(to.max(previous));
        }
        Ok(elapsed)
    }
}

#[test]
fn overlapping_archive_work_excludes_idle_gaps() {
    let started = Instant::now();
    let span = |from, to| {
        (
            started + Duration::from_millis(from),
            started + Duration::from_millis(to),
        )
    };
    let work = ArchiveWork(Mutex::new(vec![
        span(30, 70),
        span(10, 50),
        span(20, 25),
        span(80, 100),
    ]));
    assert_eq!(work.elapsed().unwrap(), Duration::from_millis(80));
}

struct ArchiveBatch<'a> {
    limit: usize,
    initial: Vec<Result<HistoryArchiveCandidate>>,
    fresh: mpsc::Receiver<HistoryArchiveCandidate>,
    reclaimed: mpsc::Sender<()>,
    meter: Option<&'a HistoryTurnWork>,
}

#[derive(Clone, Copy, Serialize)]
pub struct ReplayBatchStatus {
    claimed: usize,
    committed: usize,
    prepared_full_ranges: usize,
    rpc_pressured: usize,
}

struct ReplayWindow {
    maximum: u8,
    limit: u8,
    full_successes: u8,
    last_batch: Option<ReplayBatchStatus>,
}

impl ReplayWindow {
    fn new(maximum: u8) -> Self {
        Self {
            maximum,
            limit: maximum,
            full_successes: 0,
            last_batch: None,
        }
    }

    fn observe(&mut self, claimed: u8, pressured: usize, succeeded: bool) {
        // A single expired page can be a slow slot, even on a healthy source.
        if pressured >= usize::from(claimed.div_ceil(2).max(2)) {
            self.limit = claimed / 2;
            self.full_successes = 0;
        } else if succeeded && claimed == self.limit && self.limit < self.maximum {
            self.full_successes += 1;
            if self.full_successes == 2 {
                self.limit += 1;
                self.full_successes = 0;
            }
        } else {
            self.full_successes = 0;
        }
    }
}

struct ReplayTurn<'a> {
    window: &'a mut ReplayWindow,
    remaining_pages: u8,
    meter: Option<&'a HistoryTurnWork>,
    archive: Option<&'a mpsc::Sender<HistoryArchiveCandidate>>,
}

#[derive(Default)]
struct LastHistoryTurn {
    work_ms: u64,
    elapsed_ms: u64,
    cooldown_ms: u64,
    error: String,
    archive_error: String,
    replay_parallel_pages: Option<u8>,
    last_replay_batch: Option<ReplayBatchStatus>,
    completed_slots: u64,
    last_completed_ms: Option<u64>,
    last_completion_sample: Option<(String, u64, Instant)>,
    seconds_per_slot: Option<f64>,
}

const HISTORY_COMPLETION_SAMPLE_MAX_AGE: Duration = Duration::from_secs(60);

impl LastHistoryTurn {
    fn record_completion(&mut self, epoch: &str, control_version: u64, slots: u64) {
        let now = Instant::now();
        let interval = self.last_completion_sample.as_ref().and_then(|(previous_epoch, previous_version, previous)| {
            let elapsed = now.duration_since(*previous);
            (previous_epoch == epoch && *previous_version == control_version && elapsed > Duration::ZERO
                && elapsed <= HISTORY_COMPLETION_SAMPLE_MAX_AGE)
                .then_some(elapsed.as_secs_f64() / slots as f64)
        });
        self.seconds_per_slot = interval.map(|latest| {
            self.seconds_per_slot.map_or(latest, |average| average + (latest - average) / 4.0)
        });
        self.last_completion_sample = Some((epoch.into(), control_version, now));
        self.completed_slots = self.completed_slots.saturating_add(slots);
        self.last_completed_ms = Some(xone_observability::now_ms());
    }

    fn repair_eta(&self, epoch: &str, control_version: u64, backlog: u64) -> Option<f64> {
        if !self.error.is_empty() {
            return None;
        }
        if backlog == 0 {
            return Some(0.0);
        }
        self.last_completion_sample.as_ref()
            .filter(|(sample_epoch, sample_version, completed)| sample_epoch == epoch
                && *sample_version == control_version
                && completed.elapsed() <= HISTORY_COMPLETION_SAMPLE_MAX_AGE)
            .and(self.seconds_per_slot)
            .map(|rate| rate * backlog as f64)
    }
}

struct HistoryWorker {
    share: f64,
    parallel_pages: u8,
    status: Mutex<LastHistoryTurn>,
    shared_closing_head_reads: AtomicU64,
    control: watch::Sender<u64>,
}

#[derive(Clone, Serialize)]
pub struct HistoryRuntimeStatus {
    pub max_worker_share: f64,
    pub chain_worker_share: f64,
    pub solana_dedicated_rpc_pacing: bool,
    pub parallel_pages: u8,
    pub process_parallel_pages: usize,
    pub available_process_pages: usize,
    pub replay_parallel_pages: u8,
    pub last_replay_batch: Option<ReplayBatchStatus>,
    pub completed_slots: u64,
    pub last_completed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repair_eta_seconds: Option<f64>,
    pub shared_closing_head_reads: u64,
    pub rpc_read_timeout_ms: u64,
    pub closed: bool,
    pub last_work_ms: u64,
    pub last_turn_elapsed_ms: u64,
    pub cooldown_ms: u64,
    pub runtime_error: String,
    pub archive_enabled: bool,
    pub archive_error: String,
    pub queue: Option<HistoryStatus>,
}
pub struct HistoryRuntime {
    queues: BTreeMap<String, HistoryQueue>,
    replay_page_slots: Arc<Semaphore>,
    replay_page_limit: usize,
    workers: BTreeMap<String, HistoryWorker>,
    sources: BTreeMap<String, Vec<HistorySource>>,
    http: reqwest::Client,
    share: f64,
    dedicated_rpc_pacing: bool,
    enabled: bool,
    timeout: Duration,
    rpc_read_timeout: Duration,
    limits: HistoryLimits,
    archive: Option<Remote>,
    restore_gate: Arc<tokio::sync::Mutex<()>>,
    closed: AtomicBool,
    started: AtomicBool,
    task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

struct RetentionObservation {
    slot: u64,
    source: String,
}

enum PreparedHistoryRead {
    Page(Box<PreparedHistoryPage>),
    RetentionFloor(RetentionObservation),
}

struct UploadedHistory {
    page: HistoryArchivePage,
    receipt: HistoryArchiveReceipt,
}

async fn finish_in_order<R, T, F>(
    reads: impl Stream<Item = R>,
    count: usize,
    finish: impl FnMut(T) -> F,
) -> (usize, Result<()>)
where
    R: Future<Output = T>,
    F: Future<Output = Result<bool>>,
{
    finish_read_results(reads.take(count).buffered(count), count, finish).await
}

async fn finish_read_results<T, F>(
    reads: impl Stream<Item = T>,
    count: usize,
    mut finish: impl FnMut(T) -> F,
) -> (usize, Result<()>)
where
    F: Future<Output = Result<bool>>,
{
    if count == 0 {
        return (0, Ok(()));
    }
    let (send, mut ready) = tokio::sync::mpsc::channel(count);
    let read = async move {
        tokio::pin!(reads);
        while let Some(page) = reads.next().await {
            if send.send(page).await.is_err() {
                break;
            }
        }
    };
    let settle = async {
        let mut saved = 0;
        let mut result = Ok(());
        while let Some(page) = ready.recv().await {
            let settled = finish(page).await;
            saved += usize::from(matches!(&settled, Ok(true)));
            result = match (result, settled) {
                (Ok(()), Ok(_)) => Ok(()),
                (Err(previous), Err(next))
                    if source_budget_or_availability_error(&previous)
                        && !source_budget_or_availability_error(&next) =>
                {
                    Err(next)
                }
                (Err(error), _) | (_, Err(error)) => Err(error),
            };
        }
        (saved, result)
    };
    // Continue reads while committing completed results from the bounded channel.
    tokio::join!(read, settle).1
}
impl HistoryRuntime {
    pub(crate) fn catalog_request(&self, chain: &str, seen: &BTreeSet<usize>) -> Result<Option<usize>> {
        self.queues.get(chain).ok_or_else(|| err("HISTORY_DATASET_CHANGED"))?.catalog_request(seen)
    }

    pub fn new(
        config: &ConfigSnapshot,
        stores: &BTreeMap<String, Arc<Mutex<Store>>>,
    ) -> Result<Arc<Self>> {
        config.config.validate_dedicated_history_rpc()?;
        let h = &config.config.history;
        if h.namespace != "history" || h.online_write_permission {
            return Err(err("HISTORY_NAMESPACE"));
        }
        let scheduler = HistoryScheduler::new(h.max_worker_share)?;
        let timeout =
            Duration::from_millis(config.config.journal.request_timeout_ms.clamp(1, 5000));
        let rpc_read_timeout = h
            .solana_rpc_read_timeout_ms
            .map_or(timeout, Duration::from_millis);
        let http = build_client(
            Duration::from_millis(config.config.journal.request_timeout_ms).max(rpc_read_timeout),
        )?;
        let archive = if h.solana_archive_offload {
            let journal = &config.config.journal;
            let store = journal
                .checkpoint_store
                .as_ref()
                .ok_or_else(|| err("SOLANA_HISTORY_ARCHIVE_CONFIG"))?;
            let token = journal
                .source_auth_tokens
                .get(&store.base_url)
                .map_or("", String::as_str);
            Some(Remote::new(store, token, timeout)?)
        } else {
            None
        };
        let mut queues = BTreeMap::new();
        let mut sources = BTreeMap::new();
        let mut sources_by_url = BTreeMap::<&str, HistorySource>::new();
        let mut limits = HistoryLimits::default();
        limits.max_history_bytes = h
            .solana_archive_max_bytes
            .unwrap_or(limits.max_history_bytes);
        limits.max_records = h.solana_archive_max_pages.unwrap_or(limits.max_records);
        limits.max_response_bytes = limits
            .max_response_bytes
            .min(config.config.journal.max_payload_bytes);
        limits.validate()?;
        for chain in &config.config.chains {
            let urls = h.solana_rpc_urls.get(&chain.key).unwrap_or(&chain.rpc_urls);
            let primary = urls.first().map_or("", String::as_str);
            let reg = HistoryRegistration::new(
                &chain.key,
                &chain.genesis_hash,
                primary,
                h.enabled,
                limits.clone(),
            )?;
            let mut queue = HistoryQueue::open(stores[&chain.key].clone(), reg)?;
            if h.enabled {
                queue.catalog_targets = Arc::new(crate::service::history_targets(config, chain)?);
            }
            queues.insert(chain.key.clone(), queue);
            let mut seen = BTreeSet::new();
            let configured = urls
                .iter()
                .filter(|url| seen.insert(*url))
                .map(|url| match sources_by_url.entry(url) {
                    std::collections::btree_map::Entry::Occupied(entry) => Ok(entry.get().clone()),
                    std::collections::btree_map::Entry::Vacant(entry) => Ok(entry
                        .insert(HistorySource {
                            url: url.clone(),
                            fingerprint: HistoryRegistration::rpc_fingerprint(url)?,
                            retry_at: Arc::default(),
                        })
                        .clone()),
                })
                .collect::<Result<Vec<_>>>()?;
            sources.insert(chain.key.clone(), configured);
        }
        let chains = queues.len().max(1);
        let page_budget = usize::from(h.solana_parallel_pages.unwrap_or(1));
        let workers = queues
            .keys()
            .enumerate()
            .map(|(index, key)| {
                let pages = page_budget / chains + usize::from(index < page_budget % chains);
                (
                    key.clone(),
                    HistoryWorker {
                        share: scheduler.share / chains as f64,
                        parallel_pages: pages.max(1) as u8,
                        status: Mutex::default(),
                        shared_closing_head_reads: AtomicU64::default(),
                        control: watch::channel(0).0,
                    },
                )
            })
            .collect();
        Ok(Arc::new(Self {
            queues,
            replay_page_slots: Arc::new(Semaphore::new(page_budget)),
            replay_page_limit: page_budget,
            workers,
            sources,
            http,
            share: scheduler.share,
            dedicated_rpc_pacing: h.solana_dedicated_rpc_pacing,
            enabled: h.enabled,
            timeout,
            rpc_read_timeout,
            limits,
            archive,
            restore_gate: Arc::default(),
            closed: AtomicBool::new(false),
            started: AtomicBool::new(false),
            task: tokio::sync::Mutex::new(None),
        }))
    }
    pub async fn start(self: &Arc<Self>, stop: watch::Receiver<bool>) {
        let mut task = self.task.lock().await;
        if self.closed.load(Ordering::SeqCst)
            || *stop.borrow()
            || self.started.swap(true, Ordering::SeqCst)
        {
            return;
        }
        *task = Some(tokio::spawn(self.clone().run(stop)));
    }
    pub async fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        for worker in self.workers.values() {
            worker.control.send_modify(|v| *v = v.wrapping_add(1));
        }
        if let Some(task) = self.task.lock().await.take() {
            let _ = task.await;
        }
        // An archive request can outlive the worker task while a blocking
        // reader, verifier or owner write finishes.
        let _restore = self.restore_gate.lock().await;
    }
    pub fn status(&self, key: &str) -> Result<HistoryRuntimeStatus> {
        let q = self.queues.get(key).ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        let worker = &self.workers[key];
        let queue = q.status();
        let s = worker
            .status
            .lock()
            .map_err(|_| err("HISTORY_STATUS_LOCK"))?;
        let closed = self.closed.load(Ordering::SeqCst);
        let repair_eta_seconds = queue.as_ref().ok()
            .filter(|queue| self.enabled && self.share > 0.0 && !closed && queue.enabled
                && !queue.paused && queue.source_status != "QUOTA_PAUSED")
            .and_then(|queue| s.repair_eta(&queue.epoch, *worker.control.borrow(), queue.backlog_slots?));
        Ok(HistoryRuntimeStatus {
            max_worker_share: self.share,
            chain_worker_share: worker.share,
            solana_dedicated_rpc_pacing: self.dedicated_rpc_pacing,
            parallel_pages: worker.parallel_pages,
            process_parallel_pages: self.replay_page_limit,
            available_process_pages: self.replay_page_slots.available_permits(),
            replay_parallel_pages: s.replay_parallel_pages.unwrap_or(worker.parallel_pages),
            last_replay_batch: s.last_replay_batch,
            completed_slots: s.completed_slots,
            last_completed_ms: s.last_completed_ms,
            repair_eta_seconds,
            shared_closing_head_reads: worker.shared_closing_head_reads.load(Ordering::Relaxed),
            rpc_read_timeout_ms: self.rpc_read_timeout.as_millis() as u64,
            closed,
            last_work_ms: s.work_ms,
            last_turn_elapsed_ms: s.elapsed_ms,
            cooldown_ms: s.cooldown_ms,
            runtime_error: queue
                .as_ref()
                .err()
                .map_or_else(|| s.error.clone(), |e| e.0.clone()),
            archive_enabled: self.archive.is_some(),
            archive_error: s.archive_error.clone(),
            queue: queue.ok(),
        })
    }
    pub(crate) fn append_backlog_metrics(&self, output: &mut String) {
        use std::fmt::Write;

        for (chain, queue) in &self.queues {
            if let Ok(status) = self.workers[chain].status.lock() {
                let _ = writeln!(
                    output,
                    "xone_history_completed_slots_total{{chain={chain:?}}} {}",
                    status.completed_slots,
                );
                if let Some(completed_ms) = status.last_completed_ms {
                    let _ = writeln!(
                        output,
                        "xone_history_last_completed_timestamp_seconds{{chain={chain:?}}} {}",
                        completed_ms / 1000,
                    );
                }
            }
            if let Ok(Some(backlog)) = queue.backlog() {
                let _ = writeln!(
                    output,
                    "xone_history_gap_range_count{{chain={chain:?}}} {}\n\
                     xone_history_lag_slots{{chain={chain:?}}} {}\n\
                     xone_history_unqueued_tail_slots{{chain={chain:?}}} {}\n\
                     xone_history_backlog_slots{{chain={chain:?}}} {}\n\
                     xone_history_unqueued_slots{{chain={chain:?}}} {}\n\
                     xone_history_queue_jobs{{chain={chain:?}}} {}\n\
                     xone_history_queue_job_limit{{chain={chain:?}}} {}\n\
                     xone_history_retained_bytes{{chain={chain:?}}} {}\n\
                     xone_history_retained_byte_limit{{chain={chain:?}}} {}",
                    backlog.gap_count,
                    backlog.lag,
                    backlog.unqueued,
                    backlog.backlog_slots,
                    backlog.unqueued_slots,
                    backlog.jobs,
                    backlog.job_limit,
                    backlog.retained_bytes,
                    backlog.byte_limit,
                );
                if let Ok(status) = self.workers[chain].status.lock() {
                    if backlog.repair_active && self.enabled && self.share > 0.0
                        && !self.closed.load(Ordering::Relaxed)
                    {
                        if let Some(eta) = status.repair_eta(
                            &backlog.epoch, *self.workers[chain].control.borrow(), backlog.backlog_slots,
                        ) {
                            let _ = writeln!(output, "xone_history_repair_eta_seconds{{chain={chain:?}}} {eta:.3}");
                        }
                    }
                }
            }
        }
    }

    pub fn archive_receipt(
        &self,
        key: &str,
        dataset: &str,
        revision: u64,
        from: u64,
        to: u64,
    ) -> Result<HistoryArchiveReceipt> {
        self.queues
            .get(key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?
            .archive_receipt(dataset, revision, from, to)
    }

    pub(crate) fn restore_evidence(
        &self,
        key: &str,
        dataset: &str,
        revision: u64,
        from: u64,
        to: u64,
    ) -> Result<HistoryRestoreEvidence> {
        self.queues
            .get(key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?
            .restore_evidence(dataset, revision, from, to)
    }

    fn source_order<'a>(
        &'a self,
        key: &str,
        preferred: Option<&str>,
        deferred: Option<&str>,
    ) -> impl Iterator<Item = &'a HistorySource> + 'a {
        let sources = &self.sources[key];
        let index = |fingerprint: &str| {
            sources
                .iter()
                .position(|source| source.fingerprint == fingerprint)
        };
        let deferred = deferred.and_then(index);
        let preferred = preferred.and_then(index).filter(|i| Some(*i) != deferred);
        preferred
            .into_iter()
            .chain(
                (0..sources.len()).filter(move |i| Some(*i) != preferred && Some(*i) != deferred),
            )
            .chain(deferred)
            .map(|i| &sources[i])
    }

    async fn try_sources<T, Read>(
        &self,
        key: &str,
        preferred: Option<&str>,
        deferred: Option<&str>,
        deadline: tokio::time::Instant,
        remaining: &Arc<AtomicUsize>,
        read: impl Fn(PublicSource, tokio::time::Instant) -> Read,
    ) -> Result<T>
    where
        Read: Future<Output = Result<T>> + Send,
    {
        let mut untried = self
            .source_order(key, preferred, deferred)
            .collect::<Vec<_>>();
        let mut last = err(if untried.is_empty() {
            "HISTORY_SOURCE_UNREACHABLE"
        } else {
            "HISTORY_HTTP_RETRY_AFTER"
        });
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(err("HISTORY_SOURCE_DEADLINE"));
            }
            if remaining.load(Ordering::Relaxed) == 0 {
                return Err(err("HISTORY_RESPONSE_BUDGET"));
            }
            // Refresh readiness after each failure. Another endpoint may
            // have finished cooling down while this claim was in flight.
            let mut ready = untried
                .iter()
                .enumerate()
                .filter_map(|(index, source)| (!source.cooling(now)).then_some(index));
            let Some(index) = ready.next() else {
                let next = untried
                    .iter()
                    .filter_map(|source| source.retry_deadline())
                    .min();
                let Some(next) = next.filter(|until| *until < deadline) else {
                    break;
                };
                // A short cooldown can end within this claim's deadline.
                // Recheck readiness after waking in case another request
                // extended the cooldown in the meantime.
                tokio::time::sleep_until(next).await;
                continue;
            };
            let end = history_attempt_deadline(deadline, &untried);
            let source = untried.remove(index);
            let reader = PublicSource {
                http: self.http.clone(),
                source: source.clone(),
                limits: self.limits.clone(),
                remaining: remaining.clone(),
                proof_reserve: 0,
                rpc_permits: Semaphore::new(HISTORY_PAGE_RPC_CONCURRENCY),
            };
            let failure = match read(reader, end).await {
                Ok(result) => return Ok(result),
                // A response cap or transaction proof reserve can stop one
                // source while bytes remain. A smaller response from another
                // source may still fit the original transfer budget.
                Err(e)
                    if matches!(e.0.as_str(), RPC_RESPONSE_LIMIT | "HISTORY_RESPONSE_BUDGET") =>
                {
                    err("HISTORY_RESPONSE_BUDGET")
                }
                Err(e)
                    if source_read_unavailable(&e)
                        || page_evidence_conflict(&e)
                        || matches!(
                            e.0.as_str(),
                            "HISTORY_COVERAGE_UNKNOWN"
                                | PINNED_BOUNDARY_MISMATCH
                                | PINNED_HEAD_MISMATCH
                                | "HISTORY_RETENTION_UNKNOWN"
                                | "HISTORY_FINALIZED_HEAD_UNKNOWN"
                                | "HISTORY_SOURCE_DEADLINE"
                        ) =>
                {
                    e
                }
                Err(e) => return Err(e),
            };
            if source_retry_priority(&failure) >= source_retry_priority(&last) {
                last = failure;
            }
        }
        Err(last)
    }

    async fn read_history<Prepare>(
        &self,
        key: &str,
        claim: &HistoryClaim,
        preferred: Option<&str>,
        deadline: tokio::time::Instant,
        heads: Option<&BatchHeads<'_>>,
        prepare: impl Fn(ReadHistoryPage, bool) -> Prepare + Sync,
    ) -> Result<Option<PreparedHistoryRead>>
    where
        Prepare: Future<Output = Result<Option<PreparedHistoryRead>>> + Send,
    {
        let source_started = tokio::time::Instant::now();
        let remaining = Arc::new(AtomicUsize::new(self.limits.max_batch_bytes));
        let deferred = claim.deferred_rpc_source_fingerprint.as_deref();
        // A later transfer-limit error can take precedence over a pruning
        // response in try_sources. Keep that evidence for the floor probe.
        let retention_hint = AtomicBool::new(false);
        let hint = &retention_hint;
        match self
            .try_sources(
                key,
                preferred,
                deferred,
                deadline,
                &remaining,
                |source, end| {
                    let prepare = &prepare;
                    async move {
                        let result = bounded_history_rpc(end, source.fetch(claim, end, heads)).await;
                        if result.as_ref().is_err_and(can_probe_retention) {
                            hint.store(true, Ordering::Relaxed);
                        }
                        // Only completed validation qualifies an RPC source.
                        // CPU work uses the claim lease, and any further RPC
                        // attempt still uses the original transfer deadline.
                        prepare(result?, source_started.elapsed() <= self.rpc_read_timeout / 2)
                            .await
                    }
                },
            )
            .await
        {
            Ok(page) => Ok(page),
            Err(error) if error.0 == PINNED_BOUNDARY_MISMATCH => {
                Err(err("HISTORY_ADJACENT_PAGE_CONFLICT"))
            }
            Err(error) if error.0 == PINNED_HEAD_MISMATCH => {
                Err(err("HISTORY_CANONICAL_HEAD_CHANGED"))
            }
            Err(cause)
                if (can_probe_retention(&cause)
                    || source_budget_or_availability_error(&cause)
                        && retention_hint.load(Ordering::Relaxed))
                    && remaining.load(Ordering::Relaxed) > 0
                    && tokio::time::Instant::now() < deadline =>
            {
                // A source pruned beyond this whole claim has no suffix to
                // recover. Keep its floor as a fallback, and let other
                // sources try to find a floor inside the claim first.
                let past_claim = Mutex::new(None);
                let fallback = &past_claim;
                let floor = self.try_sources(
                    key,
                    preferred,
                    deferred,
                    deadline,
                    &remaining,
                    |source, end| async move {
                        let floor = bounded_history_rpc(end, source.retention_floor(claim)).await?;
                        if floor.slot > claim.to {
                            let mut observed =
                                fallback.lock().map_err(|_| err("HISTORY_WORKER_LOCK"))?;
                            if observed
                                .as_ref()
                                .is_none_or(|prior: &RetentionObservation| floor.slot < prior.slot)
                            {
                                *observed = Some(floor);
                            }
                            return Err(err("HISTORY_RETENTION_UNKNOWN"));
                        }
                        Ok(floor)
                    },
                )
                .await;
                match floor {
                    Ok(floor) => Ok(Some(PreparedHistoryRead::RetentionFloor(floor))),
                    Err(error) if source_budget_or_availability_error(&error)
                        || matches!(
                            error.0.as_str(),
                            "HISTORY_RETENTION_UNKNOWN" | "HISTORY_FINALIZED_HEAD_UNKNOWN"
                        ) =>
                    {
                        past_claim
                            .into_inner()
                            .map_err(|_| err("HISTORY_WORKER_LOCK"))?
                            .map(|floor| Some(PreparedHistoryRead::RetentionFloor(floor)))
                            .ok_or(cause)
                    }
                    Err(error) => Err(error),
                }
            }
            Err(cause) => Err(cause),
        }
    }

    pub(crate) async fn restore_archive(
        &self,
        key: &str,
        pins: Vec<HistoryArchivePin>,
    ) -> Result<HistoryRestoreResult> {
        let gate = Arc::new(
            self.restore_gate
                .clone()
                .try_lock_owned()
                .map_err(|_| err("HISTORY_RESTORE_BUSY"))?,
        );
        if pins.is_empty() || pins.len() > RESTORE_MAX_PAGES {
            return Err(err("HISTORY_RESTORE_LIMIT"));
        }
        let mut digests = BTreeSet::new();
        for pin in &pins {
            pin.validate()?;
            if !digests.insert(&pin.page_sha256) {
                return Err(err("HISTORY_ARCHIVE_IDENTITY"));
            }
        }
        let remote = self
            .archive
            .as_ref()
            .ok_or_else(|| err("HISTORY_ARCHIVE_DISABLED"))?;
        let queue = self
            .queues
            .get(key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?
            .clone();
        let reader = queue.clone();
        let mut changes = self.workers[key].control.subscribe();
        if self.closed.load(Ordering::SeqCst) {
            return Err(err("HISTORY_RESTORE_STALE"));
        }
        let deadline = tokio::time::Instant::now() + RESTORE_TIMEOUT;
        let (_request_lifetime, active) = watch::channel(());
        let reader_gate = gate.clone();
        let reader_active = active.clone();
        let reader_changes = changes.clone();
        let target = tokio::select! {
            biased;
            _ = changes.changed() => return Err(err("HISTORY_RESTORE_STALE")),
            result = tokio::time::timeout_at(
                deadline,
                tokio::task::spawn_blocking(move || {
                    let _gate = reader_gate;
                    if reader_changes.has_changed().unwrap_or(true) {
                        return Err(err("HISTORY_RESTORE_STALE"));
                    }
                    if tokio::time::Instant::now() >= deadline || reader_active.has_changed().is_err() {
                        return Err(err("HISTORY_RESTORE_DEADLINE"));
                    }
                    reader.restore_target()
                }),
            ) => result.map_err(|_| err("HISTORY_RESTORE_DEADLINE"))?
                .map_err(|_| err("HISTORY_WORKER_JOIN"))??,
        };
        let (pages, proofs) = tokio::select! {
            biased;
            _ = changes.changed() => return Err(err("HISTORY_RESTORE_STALE")),
            result = tokio::time::timeout_at(
                deadline,
                self.prepare_restore(key, remote, &target, &pins, deadline, &gate),
            ) => result.map_err(|_| err("HISTORY_RESTORE_DEADLINE"))??,
        };
        if self.closed.load(Ordering::SeqCst) || changes.has_changed().unwrap_or(true) {
            return Err(err("HISTORY_RESTORE_STALE"));
        }
        tokio::task::spawn_blocking(move || {
            // Keep the gate until the blocking write exits, including when
            // the request future is dropped while the write is queued.
            let _gate = gate;
            let stale = || changes.has_changed().unwrap_or(true);
            queue
                .restore_archives(&target, pages, proofs, xone_observability::now_ms(), || {
                    tokio::time::Instant::now() >= deadline || active.has_changed().is_err() || stale()
                })
                .map_err(|error| {
                    if error.0 == "HISTORY_RESTORE_DEADLINE" && stale() {
                        err("HISTORY_RESTORE_STALE")
                    } else {
                        error
                    }
                })
        })
        .await
        .map_err(|_| err("HISTORY_WORKER_JOIN"))?
    }

    async fn prepare_restore(
        &self,
        key: &str,
        remote: &Remote,
        target: &RestoreTarget,
        pins: &[HistoryArchivePin],
        deadline: tokio::time::Instant,
        gate: &Arc<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<(Vec<RestorePage>, RestoreProofs)> {
        let mut manifests = Vec::with_capacity(pins.len());
        for pin in pins {
            manifests.push(remote.load_history_manifest(pin, self.limits.max_batch_bytes));
        }
        let mut receipts: Vec<_> = stream::iter(manifests)
            .buffered(RESTORE_PARALLEL_READS)
            .try_collect()
            .await?;
        let mut remaining = RESTORE_MAX_BYTES;
        let revision = receipts
            .first()
            .ok_or_else(|| err("HISTORY_RESTORE_LIMIT"))?
            .manifest
            .canonical_revision;
        if !target.accepts_revision(revision) {
            return Err(err("HISTORY_RESTORE_REVISION"));
        }
        for receipt in &receipts {
            let manifest = &receipt.manifest;
            remaining = remaining
                .checked_sub(manifest.page_bytes)
                .ok_or_else(|| err("HISTORY_ARCHIVE_MANIFEST"))?;
            if manifest.dataset != target.dataset
                || manifest.canonical_revision != revision
                || manifest.from > manifest.to
                || manifest.to >= target.head.slot
            {
                return Err(err("HISTORY_ARCHIVE_IDENTITY"));
            }
        }
        receipts.sort_unstable_by_key(|receipt| receipt.manifest.from);
        if receipts
            .windows(2)
            .any(|pair| pair[0].manifest.to >= pair[1].manifest.from)
        {
            return Err(err("HISTORY_ARCHIVE_OVERLAP"));
        }
        let mut pages: Vec<RestorePage> = Vec::with_capacity(pins.len());
        let mut anchors = BTreeMap::from([(
            target.head.slot,
            RestoreAnchor {
                hash: target.head.hash.clone(),
                parent: None,
                parent_hash: target.head.parent_hash.clone(),
                height: None,
                contents: None,
            },
        )]);
        // Keep downloads and blocking validation in the same bounded
        // pipeline so a slow verifier does not pause unrelated downloads.
        // Dropping the sender also stops detached blocking verifiers on error.
        let (_verification_lifetime, active) = watch::channel(());
        let verify = |receipt| {
            let limits = self.limits.clone();
            let expected_dataset = target.dataset.clone();
            let latest = target.head.slot;
            let active = active.clone();
            let verifier_gate = gate.clone();
            async move {
                let bytes = remote.load_history_payload(&receipt).await?;
                tokio::task::spawn_blocking(move || {
                    let _gate = verifier_gate;
                    let expired = || tokio::time::Instant::now() >= deadline;
                    if expired() {
                        return Err(err("HISTORY_RESTORE_DEADLINE"));
                    }
                    if active.has_changed().is_err() {
                        return Err(err("HISTORY_CANCELLED"));
                    }
                    let page: HistoryPage =
                        serde_json::from_slice(&bytes).map_err(|_| err("HISTORY_CORRUPT"))?;
                    let manifest = &receipt.manifest;
                    if page.dataset != expected_dataset
                        || manifest.dataset != page.dataset
                        || manifest.canonical_revision != page.canonical_revision
                        || (manifest.from, manifest.to) != (page.from, page.to)
                        || page.head.slot > latest
                    {
                        return Err(err("HISTORY_ARCHIVE_IDENTITY"));
                    }
                    let cancelled = || expired() || active.has_changed().is_err();
                    let mut produced_anchors = BTreeMap::new();
                    let (left, right, _, verified_head) = validate_page_evidence_with_cancel(
                        &page,
                        &limits,
                        xone_observability::now_ms(),
                        &cancelled,
                        |block, height, transactions| {
                            produced_anchors.insert(
                                block.slot,
                                RestoreAnchor {
                                    hash: block.hash.clone(),
                                    parent: Some(block.parent_slot),
                                    parent_hash: block.parent_hash.clone(),
                                    height,
                                    contents: Some(restore_block_contents(transactions, &cancelled)?),
                                },
                            );
                            Ok(())
                        },
                    )
                    .map_err(|error| {
                        if error.0 == "HISTORY_CANCELLED" && expired() {
                            err("HISTORY_RESTORE_DEADLINE")
                        } else {
                            error
                        }
                    })?;
                    let archived_head_slot = page.head.slot;
                    Ok((
                        (page.head, verified_head),
                        page.produced
                            .into_iter()
                            .enumerate()
                            .map(|(index, block)| {
                                (
                                    block.slot,
                                    (index, block.hash, block.parent_slot, block.parent_hash),
                                )
                            })
                            .collect::<BTreeMap<_, _>>(),
                        RestorePage {
                            receipt,
                            archived_head_slot,
                            left,
                            right,
                        },
                        produced_anchors,
                    ))
                })
                .await
                .map_err(|_| err("HISTORY_WORKER_JOIN"))?
            }
        };
        let verified = stream::iter(receipts)
            .map(verify)
            .buffer_unordered(RESTORE_PARALLEL_READS);
        tokio::pin!(verified);
        let mut verified_pages = Vec::new();
        while let Some(page) = verified.try_next().await? {
            verified_pages.push(page);
        }
        verified_pages.sort_unstable_by_key(|(_, _, page, _)| page.receipt.manifest.from);
        let mut archived_blocks = Vec::with_capacity(verified_pages.len());
        // Carry heights observed at the end of a contiguous run back through
        // any preceding pages whose receipts omit them.
        for index in (1..verified_pages.len()).rev() {
            let (earlier, later) = verified_pages.split_at_mut(index);
            let (_, produced, page, _) = &mut earlier[index - 1];
            let next = &later[0].2;
            if page.receipt.manifest.to.checked_add(1) != Some(next.receipt.manifest.from) {
                continue;
            }
            backfill_boundary_height(&next.left, &mut page.left, &mut page.right, produced.len())?;
        }
        for ((head, verified_head), produced, mut restored, produced_anchors) in verified_pages {
            if let Some(previous) = pages.last() {
                if previous.receipt.manifest.to.checked_add(1)
                    == Some(restored.receipt.manifest.from)
                {
                    extend_boundary_height(
                        &previous.right,
                        &mut restored.left,
                        &mut restored.right,
                        produced.len(),
                    )?;
                }
            }
            add_restore_anchor(
                &mut anchors,
                head.slot,
                RestoreAnchor {
                    hash: head.hash,
                    parent: Some(verified_head.parent),
                    parent_hash: head.parent_hash,
                    height: verified_head.height,
                    contents: None,
                },
            )?;
            for edge in [&restored.left, &restored.right] {
                let (slot, block) = edge
                    .successor
                    .as_ref()
                    .ok_or_else(|| err("HISTORY_COVERAGE_UNKNOWN"))?;
                let (parent, parent_hash) = &edge.predecessor;
                add_restore_anchor(
                    &mut anchors,
                    *slot,
                    RestoreAnchor {
                        hash: block.clone(),
                        parent: Some(*parent),
                        parent_hash: parent_hash.clone(),
                        height: edge.successor_height,
                        contents: None,
                    },
                )?;
            }
            for (slot, anchor) in produced_anchors {
                add_restore_anchor(&mut anchors, slot, anchor)?;
            }
            archived_blocks.push(produced);
            pages.push(restored);
        }
        let mut page_height_spans = Vec::with_capacity(pages.len());
        for (page, blocks) in pages.iter().zip(&archived_blocks) {
            let manifest = &page.receipt.manifest;
            let (left, _) = page.left.successor.as_ref().expect("checked boundary");
            let (right, _) = page.right.successor.as_ref().expect("checked boundary");
            let mut previous = (*left, 0);
            for (slot, anchor) in anchors.range(manifest.from..=manifest.to) {
                let Some((index, hash, parent, parent_hash)) = blocks.get(slot) else {
                    return Err(err("HISTORY_RESTORE_CANONICAL_CONFLICT"));
                };
                if hash != &anchor.hash
                    || parent_hash != &anchor.parent_hash
                    || anchor.parent.is_some_and(|expected| expected != *parent)
                {
                    return Err(err("HISTORY_RESTORE_CANONICAL_CONFLICT"));
                }
                if *slot != previous.0 {
                    page_height_spans.push((previous.0, *slot, (*index - previous.1) as u64));
                    previous = (*slot, *index);
                }
            }
            if previous.0 != *right {
                page_height_spans.push((previous.0, *right, (blocks.len() - previous.1) as u64));
            }
        }
        let anchors = &anchors;
        let verified = Mutex::new(RestoreWitnesses::default());
        let witnesses = &verified;
        // Preserve the configured per-page allowance while capping the whole
        // restore, including retries across sources.
        let witness_budget = self
            .limits
            .max_batch_bytes
            .saturating_mul(pages.len())
            .min(RESTORE_MAX_BYTES);
        let remaining = Arc::new(AtomicUsize::new(witness_budget));
        self.try_sources(
            key,
            None,
            None,
            deadline,
            &remaining,
            |source, end| async move {
                bounded_history_rpc(
                    end,
                    source.verify_restore_anchors(target, anchors, witnesses, end, gate),
                )
                .await
            },
        )
        .await?;

        let RestoreWitnesses {
            head,
            sources,
            blocks,
        } = verified.into_inner().map_err(|_| err("HISTORY_READ"))?;
        let current = target.head.slot;
        let (head_parent, (_, head_height)) =
            head.ok_or_else(|| err("HISTORY_COVERAGE_UNKNOWN"))?;
        let mut parents = BTreeMap::from([(current, head_parent)]);
        let mut heights = anchors
            .iter()
            .filter_map(|(&slot, anchor)| anchor.height.map(|height| (slot, height)))
            .collect::<BTreeMap<_, _>>();
        if let Some(height) = head_height {
            heights.insert(current, height);
        }
        for (&slot, block) in &blocks {
            parents.insert(slot, block.parent_slot);
            if let Some(height) = block.block_height {
                heights.insert(slot, height);
            }
        }
        let archives = &pages;
        let mut previous_slot = None;
        let mut archived_parent_spans = Vec::new();
        for (&slot, &parent) in &parents {
            if let Some(older) = previous_slot {
                if parent < older
                    || (parent == older && anchors[&slot].parent_hash != anchors[&older].hash)
                {
                    return Err(err("HISTORY_RESTORE_CANONICAL_CONFLICT"));
                }
            }
            previous_slot = Some(slot);
            if parent == slot {
                continue;
            }
            let first = archives.partition_point(|page| page.receipt.manifest.to < parent);
            for (page, blocks) in archives[first..].iter().zip(&archived_blocks[first..]) {
                let from = page.receipt.manifest.from;
                if from >= slot {
                    break;
                }
                if from <= parent {
                    let Some((index, hash, _, _)) = blocks.get(&parent) else {
                        return Err(err("HISTORY_RESTORE_CANONICAL_CONFLICT"));
                    };
                    if hash != &anchors[&slot].parent_hash {
                        return Err(err("HISTORY_RESTORE_CANONICAL_CONFLICT"));
                    }
                    let (left, _) = page.left.successor.as_ref().expect("checked boundary");
                    if *left != parent {
                        archived_parent_spans.push((*left, parent, *index as u64));
                    }
                }
                if blocks.range((parent + 1)..slot).next().is_some() {
                    return Err(err("HISTORY_RESTORE_CANONICAL_CONFLICT"));
                }
            }
        }
        // Both an archived span and a direct parent link certify an
        // exact height difference. Propagate evidence in both directions.
        let mut neighbors = BTreeMap::<_, Vec<_>>::new();
        for (left, right, count) in page_height_spans
            .iter()
            .copied()
            .chain(archived_parent_spans)
            .chain(
                parents
                    .iter()
                    .filter_map(|(&child, &parent)| (child > parent).then_some((parent, child, 1))),
            )
        {
            neighbors
                .entry(left)
                .or_default()
                .push((right, count, true));
            neighbors
                .entry(right)
                .or_default()
                .push((left, count, false));
        }
        let height_conflict = || err("HISTORY_RESTORE_CANONICAL_CONFLICT");
        let mut pending: Vec<_> = heights.keys().copied().collect();
        while let Some(slot) = pending.pop() {
            let height = heights[&slot];
            for &(other, count, forward) in neighbors.get(&slot).into_iter().flatten() {
                let expected = if forward {
                    height.checked_add(count)
                } else {
                    height.checked_sub(count)
                }
                .ok_or_else(height_conflict)?;
                if let Some(&known) = heights.get(&other) {
                    if known != expected {
                        return Err(height_conflict());
                    }
                } else {
                    heights.insert(other, expected);
                    pending.push(other);
                }
            }
        }
        // Across gaps the exact produced count can be unknown, but
        // each newer produced block advances height by at least one
        // and by no more than the elapsed slots.
        let mut prior = None;
        for (&slot, &height) in &heights {
            if let Some((older_slot, older_height)) = prior {
                let distance = height.checked_sub(older_height);
                // The upper endpoint is a produced block even when
                // its height was inferred from a child beyond it.
                let mut produced = BTreeSet::from([slot]);
                let mut skipped = 0;
                for (&child, &parent) in parents.range((older_slot + 1)..=slot) {
                    produced.insert(child);
                    if parent > older_slot {
                        produced.insert(parent);
                    }
                    // An earlier ancestry pass rejected links that
                    // skip another verified anchor. These gaps are disjoint.
                    skipped += child - parent - 1;
                }
                let possible = produced.len() as u64..=slot - older_slot - skipped;
                if !distance.is_some_and(|count| possible.contains(&count)) {
                    return Err(err("HISTORY_RESTORE_CANONICAL_CONFLICT"));
                }
            }
            prior = Some((slot, height));
        }
        for page in &mut pages {
            for edge in [&mut page.left, &mut page.right] {
                if let Some((slot, _)) = &edge.successor {
                    edge.successor_height = heights.get(slot).copied().or(edge.successor_height);
                }
            }
        }
        Ok((
            pages,
            RestoreProofs {
                checked_at_ms: xone_observability::now_ms(),
                sources,
                blocks,
            },
        ))
    }

    pub async fn pause(&self, key: &str, paused: bool) -> Result<()> {
        let q = self
            .queues
            .get(key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?
            .clone();
        let control = self.workers[key].control.clone();
        tokio::task::spawn_blocking(move || {
            q.set_paused_and_notify(paused, || control.send_modify(|v| *v = v.wrapping_add(1)))
        })
        .await
        .map_err(|_| err("HISTORY_WORKER_JOIN"))?
    }
    async fn settle(
        &self,
        q: &HistoryQueue,
        claim: &HistoryClaim,
        cancel: bool,
        reason: &str,
    ) -> Result<()> {
        let deadline = tokio::time::Instant::now() + self.timeout;
        loop {
            if xone_observability::now_ms() >= claim.lease_until_ms {
                return Ok(());
            }
            let queue = q.clone();
            let job = claim.clone();
            let reason = reason.to_owned();
            let result = tokio::task::spawn_blocking(move || {
                let now = xone_observability::now_ms();
                if cancel {
                    queue.cancel(&job, now)
                } else {
                    queue.retry(&job, now, &reason)
                }
            })
            .await
            .map_err(|_| err("HISTORY_WORKER_JOIN"))?;
            if result.as_ref().is_err_and(|error| error.0 == "HISTORY_STALE_CLAIM") {
                // A control change or a later claim already retired this lease.
                return Ok(());
            }
            if result.as_ref().is_err_and(|e| e.0 == "HISTORY_OWNER_BUSY")
                && tokio::time::Instant::now() < deadline
            {
                let retry = tokio::time::Instant::now() + Duration::from_millis(1);
                tokio::time::sleep_until(retry.min(deadline)).await;
                if tokio::time::Instant::now() >= deadline {
                    return result;
                }
                continue;
            }
            return result;
        }
    }

    async fn upload_archive(
        &self,
        queue: &HistoryQueue,
        remote: &Remote,
        candidate: HistoryArchiveCandidate,
        stop: &mut watch::Receiver<bool>,
        changes: &mut watch::Receiver<u64>,
    ) -> Result<Option<UploadedHistory>> {
        let deadline = tokio::time::Instant::now() + self.timeout;
        if self.history_cancelled(stop, changes) {
            return Ok(None);
        }
        let reader = queue.clone();
        let page = tokio::task::spawn_blocking(move || {
            reader.prepare_archive(candidate, xone_observability::now_ms())
        })
        .await
        .map_err(|_| err("HISTORY_WORKER_JOIN"))??;
        if self.history_cancelled(stop, changes) {
            return Ok(None);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(err("HISTORY_ARCHIVE_DEADLINE"));
        }
        let receipt = tokio::select! {
            biased;
            _ = stop.changed() => return Ok(None),
            _ = changes.changed() => return Ok(None),
            result = tokio::time::timeout_at(deadline, remote.archive_history(&page)) => {
                result.map_err(|_| err("HISTORY_ARCHIVE_DEADLINE"))??
            }
        };
        Ok(Some(UploadedHistory { page, receipt }))
    }

    async fn retry_owner_operation<T: Send + 'static>(
        &self,
        stop: &watch::Receiver<bool>,
        changes: &watch::Receiver<u64>,
        deadline: tokio::time::Instant,
        operation: impl Fn() -> Result<T> + Send + Sync + 'static,
    ) -> Result<Option<T>> {
        let mut stop = stop.clone();
        let mut changes = changes.clone();
        let operation = Arc::new(operation);
        let retry = Duration::from_millis(self.limits.poll_ms.min(50));
        while !self.history_cancelled(&stop, &changes) {
            let attempt = operation.clone();
            let result = tokio::task::spawn_blocking(move || attempt())
                .await
                .map_err(|_| err("HISTORY_WORKER_JOIN"))?;
            let now = tokio::time::Instant::now();
            match result {
                Err(e) if e.0 == "HISTORY_OWNER_BUSY" && now < deadline => {
                    tokio::select! {
                        biased;
                        _ = stop.changed() => break,
                        _ = changes.changed() => break,
                        _ = tokio::time::sleep_until((now + retry).min(deadline)) => {}
                    }
                    if tokio::time::Instant::now() >= deadline {
                        return Err(e);
                    }
                }
                result => return result.map(Some),
            }
        }
        Ok(None)
    }

    async fn finish_archive(
        &self,
        queue: &HistoryQueue,
        uploaded: Option<UploadedHistory>,
        stop: &watch::Receiver<bool>,
        changes: &watch::Receiver<u64>,
    ) -> Result<bool> {
        let Some(UploadedHistory { page, receipt }) = uploaded else {
            return Ok(false);
        };
        let owner = queue.clone();
        let archive_stop = stop.clone();
        let archive_changes = changes.clone();
        self.retry_owner_operation(
            stop,
            changes,
            tokio::time::Instant::now() + self.timeout,
            move || {
                owner.finish_archive(&page, &receipt, &|| {
                    *archive_stop.borrow()
                        || archive_stop.has_changed().is_err()
                        || archive_changes.has_changed().unwrap_or(true)
                })
            },
        )
        .await
        .map(Option::unwrap_or_default)
    }

    async fn archive_pages(
        &self,
        queue: &HistoryQueue,
        remote: &Remote,
        stop: &watch::Receiver<bool>,
        changes: &watch::Receiver<u64>,
        batch: ArchiveBatch<'_>,
    ) -> Result<bool> {
        let ArchiveBatch {
            limit,
            initial,
            fresh,
            reclaimed,
            meter,
        } = batch;
        let mut initial_remaining = initial.len();
        let mut reclaimed = (initial_remaining != 0).then_some(reclaimed);
        let work = meter.map(|_| ArchiveWork::default());
        let tracked = work.as_ref();
        let pages = stream::iter(initial.into_iter().map(|page| (true, page))).chain(
            tokio_stream::wrappers::ReceiverStream::new(fresh).map(|page| (false, Ok(page))),
        );
        let reads = pages.take(limit).map(|(initial, candidate)| async move {
            let uploaded = match candidate {
                Ok(candidate) => {
                    ArchiveWork::observe(
                        tracked,
                        self.upload_archive(
                            queue,
                            remote,
                            candidate,
                            &mut stop.clone(),
                            &mut changes.clone(),
                        ),
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            (initial, uploaded)
        });
        let (archived, result) = finish_read_results(
            reads.buffer_unordered(limit),
            limit,
            |(initial, uploaded)| {
                let notify = if initial {
                    initial_remaining -= 1;
                    if initial_remaining == 0 {
                        // The replay may be waiting for quota. Release its sender
                        // after the last initial page settles even on an error.
                        reclaimed.take()
                    } else {
                        reclaimed.clone()
                    }
                } else {
                    None
                };
                async move {
                    if self.history_cancelled(stop, changes) {
                        return Ok(false);
                    }
                    let archived = ArchiveWork::observe(
                        tracked,
                        self.finish_archive(queue, uploaded?, stop, changes),
                    )
                    .await?;
                    if let Some(reclaimed) = notify.filter(|_| archived) {
                        let _ = reclaimed.try_send(());
                    }
                    Ok(archived)
                }
            },
        )
        .await;
        if let Some((work, meter)) = work.zip(meter) {
            meter.charge(work.elapsed()?);
        }
        result.map(|()| archived != 0)
    }

    fn history_cancelled(
        &self,
        stop: &watch::Receiver<bool>,
        changes: &watch::Receiver<u64>,
    ) -> bool {
        *stop.borrow()
            || stop.has_changed().is_err()
            || changes.has_changed().unwrap_or(true)
            || self.closed.load(Ordering::SeqCst)
    }

    async fn replay_pages(
        &self,
        key: &str,
        queue: &HistoryQueue,
        stop: &watch::Receiver<bool>,
        changes: &watch::Receiver<u64>,
        turn: ReplayTurn<'_>,
    ) -> Result<(u8, bool)> {
        let ReplayTurn {
            window,
            remaining_pages,
            meter,
            archive,
        } = turn;
        let sources = &self.sources[key];
        let sources_cooling = || {
            let now = tokio::time::Instant::now();
            !sources.is_empty() && sources.iter().all(|source| source.cooling(now))
        };
        if sources_cooling() {
            return Ok((0, false));
        }
        let reader = queue.clone();
        // Reserve capacity before leasing ranges so contending chains do not
        // consume lease time waiting for their share of the process budget.
        // Wait for one permit, then use any spare permits to widen the turn.
        // A large requested window must not hold up a smaller runnable turn.
        // Leave control changes pending on the turn's receivers. The caller
        // can retry after an archive reclaim within this same turn.
        let mut slot_stop = stop.clone();
        let mut slot_changes = changes.clone();
        let mut slots = tokio::select! {
            biased;
            _ = slot_stop.changed() => return Ok((0, false)),
            _ = slot_changes.changed() => return Ok((0, false)),
            slots = self.replay_page_slots.clone().acquire_owned() => {
                slots.map_err(|_| err("HISTORY_WORKER_JOIN"))?
            }
        };
        if self.history_cancelled(stop, changes) || sources_cooling() {
            return Ok((0, false));
        }
        for _ in 1..remaining_pages.min(window.limit) {
            let Ok(extra) = self.replay_page_slots.clone().try_acquire_owned() else {
                break;
            };
            slots.merge(extra);
        }
        let parallel_pages = slots.num_permits() as u8;
        let claims = HistoryTurnWork::elapsed(meter, async move {
            tokio::task::spawn_blocking(move || {
                reader.claim_pages(xone_observability::now_ms(), parallel_pages)
            })
            .await
        })
        .await
        .map_err(|_| err("HISTORY_WORKER_JOIN"))??;
        // The queue can admit fewer pages than requested under its local
        // quotas. Return unused capacity before reading the admitted pages.
        let unused = usize::from(parallel_pages) - claims.len();
        if unused > 0 {
            drop(slots.split(unused));
        }
        let Some(first) = claims.first() else {
            return Ok((0, false));
        };
        let now = tokio::time::Instant::now();
        let mut ready_sources = self
            .source_order(key, first.last_rpc_source_fingerprint.as_deref(), None)
            .filter(|source| !source.cooling(now))
            .map(|source| (source.fingerprint.as_str(), 0))
            .collect::<Vec<_>>();
        // Single-page windows leave their page for the next turn, where its
        // upload can overlap the next history read. A partial batch from a
        // wider window can use the current turn's spare archive capacity.
        let archive = archive.filter(|_| window.limit > 1);
        let heads = (claims.len() > 1)
            .then(|| BatchHeads::new(&self.workers[key].shared_closing_head_reads));
        let heads = heads.as_ref();
        let reads = claims.into_iter().map(|claim| {
            let slot = Arc::new(slots.split(1).expect("one permit per admitted history page"));
            let preferred = assign_ready_history_source(
                &mut ready_sources,
                claim.preferred_rpc_source_fingerprint.as_deref(),
                claim.deferred_rpc_source_fingerprint.as_deref(),
            );
            async move {
                let outcome = self
                    .fetch_claim(
                        key,
                        &claim,
                        preferred,
                        heads,
                        &mut stop.clone(),
                        &mut changes.clone(),
                        |page, source_has_headroom| {
                            Self::prepare_read(
                                queue,
                                &claim,
                                page,
                                source_has_headroom,
                                meter,
                                stop.clone(),
                                changes.clone(),
                                slot.clone(),
                            )
                        },
                    )
                    .await;
                let outcome = match outcome {
                    _ if self.history_cancelled(stop, changes) => Ok(None),
                    outcome => outcome,
                };
                (claim, outcome, slot)
            }
        });
        let count = reads.len();
        let mut pressured = 0;
        let mut full_pages = 0;
        let (committed, result) = finish_in_order(stream::iter(reads), count, |(claim, outcome, slot)| {
            full_pages += usize::from(matches!(
                &outcome,
                Ok(Some(PreparedHistoryRead::Page(page))) if page.fills_claim()
            ));
            pressured += usize::from(matches!(&outcome, Err(error) if matches!(
                error.0.as_str(),
                "HISTORY_SOURCE_DEADLINE" | "HISTORY_HTTP_RATE_LIMIT" | "HISTORY_HTTP_RETRY_AFTER"
            )));
            async move {
                let result = HistoryTurnWork::elapsed(
                    meter,
                    self.finish_claim(queue, claim, outcome, archive, stop, changes),
                )
                .await;
                // The page is durable or settled for retry. Return its
                // capacity even if a later page in this turn is still reading.
                drop(slot);
                result
            }
        })
        .await;
        window.last_batch = Some(ReplayBatchStatus {
            claimed: count,
            committed,
            prepared_full_ranges: full_pages,
            rpc_pressured: pressured,
        });
        if !self.history_cancelled(stop, changes) {
            window.observe(
                count as u8,
                pressured,
                full_pages == count && committed == count,
            );
        }
        result.map(|()| (count as u8, committed != 0))
    }

    async fn fetch_claim<Prepare>(
        &self,
        key: &str,
        claim: &HistoryClaim,
        preferred: Option<&str>,
        heads: Option<&BatchHeads<'_>>,
        stop: &mut watch::Receiver<bool>,
        changes: &mut watch::Receiver<u64>,
        prepare: impl Fn(ReadHistoryPage, bool) -> Prepare + Sync,
    ) -> Result<Option<PreparedHistoryRead>>
    where
        Prepare: Future<Output = Result<Option<PreparedHistoryRead>>> + Send,
    {
        if self.history_cancelled(stop, changes) {
            return Ok(None);
        }
        let source_started = tokio::time::Instant::now();
        let lease_remaining = Duration::from_millis(
            claim.lease_until_ms.saturating_sub(xone_observability::now_ms()),
        );
        if lease_remaining.is_zero() {
            return Err(err("HISTORY_STALE_CLAIM"));
        }
        // A slow read at the front of a batch must leave time for ordered
        // settlement and for committing the pages that have finished behind it.
        let commit_reserve = (lease_remaining / 4).min(Duration::from_secs(1));
        let read_budget = lease_remaining - commit_reserve;
        let deadline = source_started + self.rpc_read_timeout.min(read_budget);
        // The batch's ready-source assignment already used affinity as a
        // tie-breaker. Reapplying affinity here would undo the distribution.
        let preferred = preferred
            .or(claim.preferred_rpc_source_fingerprint.as_deref())
            .or(claim.last_rpc_source_fingerprint.as_deref());
        let outcome = tokio::select! {
            biased;
            _ = stop.changed() => return Ok(None),
            _ = changes.changed() => return Ok(None),
            result = self.read_history(key, claim, preferred, deadline, heads, prepare) => result,
        };
        if xone_observability::now_ms() >= claim.lease_until_ms {
            return Err(err("HISTORY_STALE_CLAIM"));
        }
        outcome
    }

    async fn prepare_read(
        queue: &HistoryQueue,
        claim: &HistoryClaim,
        read: ReadHistoryPage,
        source_has_headroom: bool,
        meter: Option<&HistoryTurnWork>,
        stop: watch::Receiver<bool>,
        changes: watch::Receiver<u64>,
        slot: Arc<OwnedSemaphorePermit>,
    ) -> Result<Option<PreparedHistoryRead>> {
        let owner = queue.clone();
        let claim = claim.clone();
        let (prepared, work) = tokio::task::spawn_blocking(move || {
            // Dropping the async source attempt cannot release process
            // capacity before the blocking validator has exited.
            let _slot = slot;
            let started = Instant::now();
            let lease_expired = || xone_observability::now_ms() >= claim.lease_until_ms;
            let ReadHistoryPage {
                page,
                deferred_slot,
            } = read;
            let prepared = owner.prepare_page_with_cancel(
                &claim,
                page,
                xone_observability::now_ms(),
                HistoryPageOrigin::Rpc {
                    source_has_headroom,
                    deferred_slot,
                },
                &|| {
                    lease_expired()
                        || *stop.borrow()
                        || stop.has_changed().is_err()
                        || changes.has_changed().unwrap_or(true)
                },
            );
            let prepared = if lease_expired() {
                Err(err("HISTORY_STALE_CLAIM"))
            } else {
                prepared
            };
            (prepared, started.elapsed())
        })
        .await
        .map_err(|_| err("HISTORY_WORKER_JOIN"))?;
        if let Some(meter) = meter {
            meter.charge(work);
        }
        match prepared {
            Ok(page) => Ok(Some(PreparedHistoryRead::Page(Box::new(page)))),
            Err(error) if error.0 == "HISTORY_CANCELLED" => Ok(None),
            Err(error) => Err(error),
        }
    }

    async fn finish_claim(
        &self,
        queue: &HistoryQueue,
        claim: HistoryClaim,
        outcome: Result<Option<PreparedHistoryRead>>,
        archive: Option<&mpsc::Sender<HistoryArchiveCandidate>>,
        stop: &watch::Receiver<bool>,
        changes: &watch::Receiver<u64>,
    ) -> Result<bool> {
        let control_version = *changes.borrow();
        let outcome = if self.history_cancelled(stop, changes) {
            Ok(None)
        } else {
            outcome
        };
        let result = match outcome {
            Ok(Some(read)) => {
                let owner = queue.clone();
                let job = claim.clone();
                let commit_stop = stop.clone();
                let commit_changes = changes.clone();
                let lease_remaining = Duration::from_millis(
                    claim.lease_until_ms.saturating_sub(xone_observability::now_ms()),
                );
                self.retry_owner_operation(
                    stop,
                    changes,
                    tokio::time::Instant::now() + lease_remaining,
                    move || {
                        let cancelled = || {
                            *commit_stop.borrow()
                                || commit_stop.has_changed().is_err()
                                || commit_changes.has_changed().unwrap_or(true)
                        };
                        if cancelled() {
                            return Err(err("HISTORY_CANCELLED"));
                        }
                        let now = xone_observability::now_ms();
                        if now >= job.lease_until_ms {
                            return Err(err("HISTORY_STALE_CLAIM"));
                        }
                        match &read {
                            PreparedHistoryRead::Page(page) => owner
                                .commit_prepared_page_with_cancel((**page).clone(), now, &cancelled)
                                .map(Some),
                            PreparedHistoryRead::RetentionFloor(floor) => owner
                                .defer_retention(
                                    &job, floor.slot, Some(&floor.source), now, &cancelled,
                                )
                                .map(|_| None),
                        }
                    },
                )
                .await
                .and_then(|result| result.ok_or_else(|| err("HISTORY_CANCELLED")))
            }
            Ok(None) => {
                self.settle(queue, &claim, true, "HISTORY_CANCELLED")
                    .await?;
                return Ok(false);
            }
            Err(e) => Err(e),
        };
        match result {
            Ok(page) => {
                let committed = page.is_some();
                if let Some(slots) = page.as_ref().and_then(HistoryArchiveCandidate::committed_slots) {
                    if let Ok(mut status) = self.workers[&claim.dataset.chain_key].status.lock() {
                        status.record_completion(&claim.epoch, control_version, slots);
                    }
                }
                if let Some((archive, page)) = archive.zip(page) {
                    // The ordinary scan can pick up any durable page beyond
                    // this turn's archive allowance.
                    let _ = archive.try_send(page);
                }
                Ok(committed)
            }
            Err(e) if e.0 == "HISTORY_CANCELLED" => {
                self.settle(queue, &claim, true, &e.0).await?;
                Ok(false)
            }
            Err(e) if e.0 == "HISTORY_STALE_CLAIM" => Ok(false),
            Err(e)
                if e.0 == "HISTORY_OWNER_BUSY"
                    && xone_observability::now_ms() >= claim.lease_until_ms =>
            {
                Ok(false)
            }
            Err(_) if self.history_cancelled(stop, changes) => {
                self.settle(queue, &claim, true, "HISTORY_CANCELLED")
                    .await?;
                Ok(false)
            }
            Err(e) => {
                self.settle(queue, &claim, false, &e.0).await?;
                Err(e)
            }
        }
    }

    async fn run(self: Arc<Self>, stop: watch::Receiver<bool>) {
        if !self.enabled || self.share == 0.0 {
            return;
        }
        futures_util::future::join_all(
            self.queues
                .iter()
                .map(|(key, queue)| self.run_chain(key, queue, stop.clone())),
        )
        .await;
    }

    async fn run_chain(&self, key: &str, queue: &HistoryQueue, mut stop: watch::Receiver<bool>) {
        let worker = &self.workers[key];
        let mut scheduler = HistoryScheduler::new(worker.share).unwrap();
        let mut changes = worker.control.subscribe();
        let mut archive_retry_at = None;
        let mut replay_window = ReplayWindow::new(worker.parallel_pages);
        loop {
            if *stop.borrow() || stop.has_changed().is_err() || self.closed.load(Ordering::SeqCst) {
                break;
            }
            let delay = scheduler
                .delay(Instant::now())
                .max(Duration::from_millis(self.limits.poll_ms))
                .min(Duration::from_secs(1));
            tokio::select! {_=stop.changed()=>continue,_=changes.changed()=>continue,_=tokio::time::sleep(delay)=>{}}
            if !scheduler.delay(Instant::now()).is_zero() {
                continue;
            }
            let started = Instant::now();
            let meter = self.dedicated_rpc_pacing.then(HistoryTurnWork::default);
            let meter = meter.as_ref();
            let remote = self
                .archive
                .as_ref()
                .filter(|_| archive_retry_at.is_none_or(|retry| started >= retry));
            let selection = HistoryTurnWork::elapsed(meter, async {
                if remote.is_some() {
                    let reader = queue.clone();
                    let parallel_pages = worker.parallel_pages;
                    self.retry_owner_operation(
                        &stop,
                        &changes,
                        tokio::time::Instant::now() + self.timeout,
                        move || reader.archive_candidates(parallel_pages),
                    )
                    .await
                    .map(Option::flatten)
                } else {
                    Ok(None)
                }
            })
            .await;
            if *stop.borrow() || self.closed.load(Ordering::SeqCst) {
                break;
            }

            // Start with durable pages already in the store. A multi-page
            // replay can also hand off commits within this turn's allowance.
            let wait_for_archive = selection
                .as_ref()
                .ok()
                .and_then(Option::as_ref)
                .is_some_and(|selection| !selection.room_for_next_page);
            let archive_stop = stop.clone();
            let archive_changes = changes.clone();
            let parallel = usize::from(worker.parallel_pages);
            let (committed, ready) = mpsc::channel(parallel);
            let (reclaimed, mut quota) = mpsc::channel(parallel);
            let (archived, replayed): (Result<bool>, Result<bool>) = tokio::join!(
                async {
                    let Some(remote) = remote else {
                        drop(reclaimed);
                        return Ok(false);
                    };
                    if self.history_cancelled(&archive_stop, &archive_changes) {
                        return Ok(false);
                    }
                    let initial = selection?.map_or_else(Vec::new, |selection| selection.pages);
                    self.archive_pages(
                        queue,
                        remote,
                        &archive_stop,
                        &archive_changes,
                        ArchiveBatch {
                            limit: parallel,
                            initial,
                            fresh: ready,
                            reclaimed,
                            meter,
                        },
                    )
                    .await
                },
                async {
                    let mut replayed = false;
                    let mut attempted = false;
                    let mut remaining_pages = replay_window.limit;
                    while remaining_pages > 0 {
                        let quota_open =
                            (!wait_for_archive && !attempted) || quota.recv().await.is_some();
                        // If no receipt landed, still let the queue report
                        // its current quota state after the archive attempt.
                        if !quota_open && attempted {
                            break;
                        }
                        if self.history_cancelled(&stop, &changes) {
                            break;
                        }
                        attempted = true;
                        let (claimed, saved) = HistoryTurnWork::active(
                            meter,
                            self.replay_pages(
                                key,
                                queue,
                                &stop,
                                &changes,
                                ReplayTurn {
                                    window: &mut replay_window,
                                    remaining_pages,
                                    meter,
                                    archive: remote.map(|_| &committed),
                                },
                            ),
                        )
                        .await?;
                        remaining_pages -= claimed;
                        replayed |= saved;
                    }
                    drop(committed);
                    Ok(replayed)
                },
            );
            let finished = Instant::now();
            if let Some(meter) = meter {
                scheduler.finish_charged(started, finished, meter.charged());
            } else {
                scheduler.finish(started, finished);
            }
            if remote.is_some() {
                archive_retry_at = archived
                    .as_ref()
                    .err()
                    .map(|_| finished + Duration::from_secs(1));
            }
            if let Ok(mut s) = worker.status.lock() {
                s.replay_parallel_pages = Some(replay_window.limit);
                s.last_replay_batch = replay_window.last_batch;
                if remote.is_some() {
                    s.archive_error = archived
                        .as_ref()
                        .err()
                        .map_or_else(String::new, |error| error.0.clone());
                }
                s.work_ms = scheduler.last_work.as_millis().min(u64::MAX as u128) as u64;
                s.elapsed_ms = finished
                    .duration_since(started)
                    .as_millis()
                    .min(u64::MAX as u128) as u64;
                s.cooldown_ms = scheduler.cooldown.as_millis().min(u64::MAX as u128) as u64;
                if !matches!(replayed, Ok(false)) || matches!(archived, Ok(true)) {
                    s.error = replayed.err().map_or_else(String::new, |e| e.0);
                }
            }
        }
    }
}
