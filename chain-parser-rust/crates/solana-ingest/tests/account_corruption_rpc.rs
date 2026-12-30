use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::json;
use std::panic::{catch_unwind, AssertUnwindSafe};
use xone_solana_ingest::raydium::RpcAccount;

#[test]
fn rpc_account_decode_extreme_inputs_are_fail_closed_and_repeatable() {
    let mut accepted = 0usize;
    for i in 0..500u16 {
        let bytes: Vec<u8> = (0..=(i % 255) as u8).collect();
        let value = json!({
            "owner": "So11111111111111111111111111111111111111112",
            "lamports": u64::from(i),
            "executable": i % 2 == 0,
            "data": [STANDARD.encode(&bytes), "base64"]
        });
        let first = catch_unwind(AssertUnwindSafe(|| RpcAccount::decode(&value)))
            .expect("RpcAccount::decode panicked on valid JSON")
            .unwrap();
        let second = RpcAccount::decode(&value).unwrap();
        assert_eq!(first.owner, second.owner);
        assert_eq!(first.data, second.data);
        assert_eq!(first.executable, second.executable);
        assert_eq!(first.lamports, second.lamports);
        assert_eq!(first.data, bytes);
        accepted += 1;
    }
    assert_eq!(accepted, 500);

    let mut rejected = 0usize;
    for i in 0..500u16 {
        let value = match i % 5 {
            0 => json!({"owner": "not-a-pubkey", "lamports": 1, "executable": false, "data": ["", "base64"]}),
            1 => json!({"owner": "So11111111111111111111111111111111111111112", "lamports": 1, "executable": false, "data": ["%%%", "base64"]}),
            2 => json!({"owner": "So11111111111111111111111111111111111111112", "lamports": 1, "executable": false}),
            3 => json!({"owner": "So11111111111111111111111111111111111111112", "lamports": -1, "executable": false, "data": ["AA==", "base64"]}),
            _ => json!({"owner": "So11111111111111111111111111111111111111112", "lamports": 1, "executable": false, "data": ["AA==", "hex"]}),
        };
        let result = catch_unwind(AssertUnwindSafe(|| RpcAccount::decode(&value)))
            .expect("RpcAccount::decode panicked on malformed JSON");
        assert!(result.is_err(), "accepted malformed RpcAccount sample {i}");
        rejected += 1;
    }
    println!("rpc_account valid=500 rejected={rejected}");
    assert_eq!(rejected, 500);
}
