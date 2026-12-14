//! C-Chain account inclusion at the end of an execution block. Under SAE only
//! the last block in a settlement window has its post-state committed here.
use super::super::{keccak256, quantity, receipt_bytes, source_state::nodes};
use super::{coreth::Proof, err, json, quantity_u64, rpc, Api, Result, Value, CHAIN, MISMATCH};
use alloy_primitives::{B256, U256};
use alloy_rlp::RlpEncodable;
use alloy_trie::{proof::verify_proof, Nibbles};

mod token;
pub(super) use token::{approval, approval_token, tokens};

// Coreth commits a fifth field that is not part of the EIP-1186 response.
// Reconstruct both canonical boolean encodings and require inclusion, never
// an exclusion proof for an account with a zero balance.
#[derive(RlpEncodable)]
struct Account {
    nonce: u64,
    balance: U256,
    storage_root: B256,
    code_hash: B256,
    held_x_chain_asset: bool,
}

fn account(root: B256, owner: &Value, response: &Value, slots: usize) -> Result<Account> {
    if response["address"] != *owner
        || response["storageProof"].as_array().map(Vec::len) != Some(slots)
    {
        return Err(err(MISMATCH));
    }
    let path = Nibbles::unpack(keccak256(&receipt_bytes::<20>(owner)?));
    let proof = nodes(&response["accountProof"])?;
    let mut leaf = Account {
        nonce: quantity_u64(&response["nonce"])?,
        balance: U256::from_be_bytes(quantity(&response["balance"])?.to_be_bytes()?),
        storage_root: receipt_bytes::<32>(&response["storageHash"])?.into(),
        code_hash: receipt_bytes::<32>(&response["codeHash"])?.into(),
        held_x_chain_asset: false,
    };
    for held in [false, true] {
        leaf.held_x_chain_asset = held;
        if verify_proof(root, path, Some(alloy_rlp::encode(&leaf)), &proof).is_ok() {
            return Ok(leaf);
        }
    }
    Err(err(MISMATCH))
}

pub(super) async fn check(
    api: &Api,
    proof: &Proof,
    receipt: &Value,
    code: &[u8],
    balances: &Value,
) -> Result<Value> {
    let block = &proof.block;
    let bad = || err(MISMATCH);
    let txs = block["transactions"].as_array().ok_or_else(bad)?;
    let index = usize::try_from(quantity_u64(&receipt["transactionIndex"])?).map_err(|_| bad())?;
    if txs.len().checked_sub(1) != Some(index) || proof.commitment["windowEnd"] != block["number"] {
        return Err(bad());
    }
    let root = B256::from(receipt_bytes::<32>(&proof.state_root)?);
    let read = |owner: &Value| {
        rpc(
            api,
            CHAIN,
            "eth_getProof",
            json!([owner, [], {"blockHash":block["hash"],"requireCanonical":true}]),
        )
    };
    let (payer_proof, executor_proof) =
        tokio::try_join!(read(&receipt["from"]), read(&receipt["to"]))?;
    let payer = account(root, &receipt["from"], &payer_proof, 0).map_err(|_| bad())?;
    let executor = account(root, &receipt["to"], &executor_proof, 0).map_err(|_| bad())?;
    if balances["payerNativeAfter"] != payer.balance.to_string()
        || balances["nonceAfter"] != payer.nonce
        || executor.code_hash != B256::from(keccak256(code))
    {
        return Err(bad());
    }
    Ok(json!({
        "stateRoot":proof.state_root, "anchorHash":proof.commitment["anchorHash"],
        "blockHash":block["hash"], "payer":receipt["from"], "executor":receipt["to"],
        "payerNativeAfter":payer.balance.to_string(), "nonceAfter":payer.nonce,
        "executorCodeHash":format!("{:#x}", executor.code_hash)
    }))
}

#[test]
fn archived_coreth_accounts_require_the_successor_state_root() {
    use std::{path::Path, process::Command};
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(
        "../../test/fixtures/native-state-proof/testdata/avalanche-99656725.json.gz",
    );
    let bytes = Command::new("gzip").arg("-dc").arg(path).output().unwrap();
    assert!(bytes.status.success());
    let archive: Value = serde_json::from_slice(&bytes.stdout).unwrap();
    let result = |key: &str| {
        let response: Value =
            serde_json::from_str(archive[key]["response"].as_str().unwrap()).unwrap();
        response["result"].clone()
    };
    let header = result("99656733");
    assert_eq!(quantity_u64(&header["settledHeight"]).unwrap(), 99_656_725);
    assert_eq!(
        header["stateRoot"],
        "0x73086b04cd3638862deefcd487d680bc60f87a1d7ccfca54978b0f872e0d549c"
    );
    let root = B256::from(receipt_bytes::<32>(&header["stateRoot"]).unwrap());
    let stale = B256::from(receipt_bytes::<32>(&result("99656725")["stateRoot"]).unwrap());
    let mut counts = [0; 2];
    for key in archive
        .as_object()
        .unwrap()
        .keys()
        .filter(|k| k.len() == 42)
    {
        let mut proof = result(key);
        // Some historical unpartitioned storage claims contradict their
        // paths. Project only the original account proof, as in the Go test.
        proof["storageProof"] = json!([]);
        let owner = json!(key);
        let verified = account(root, &owner, &proof, 0);
        if matches!(
            key.as_str(),
            "0x000000000000000000000000000000000000cafe"
                | "0xfdea03dbcbeaa743f7f0cb1ae0d1c6677b88852d"
        ) {
            assert!(verified.is_err());
            counts[0] += 1;
            continue;
        }
        let code = result(&format!("{key}-code"));
        let bytes = hex::decode(code.as_str().unwrap().strip_prefix("0x").unwrap()).unwrap();
        assert_eq!(verified.unwrap().code_hash, B256::from(keccak256(&bytes)));
        assert!(account(stale, &owner, &proof, 0).is_err());
        proof["balance"] = json!("0x1");
        assert!(account(root, &owner, &proof, 0).is_err());
        counts[1] += 1;
    }
    assert_eq!(counts, [2, 9]);
}
