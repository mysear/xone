use super::{
    err, header_fork, json, keccak256, quantity, quantity_u64, receipt_bytes, receipt_hex, rpc,
    verify_bor_header, verify_execution_header, Api, Result, Value,
};
use alloy_primitives::{Bytes, B256, U256};
use alloy_trie::{proof::verify_proof, Nibbles, TrieAccount};
use xone_simulation::evm_fixture::{
    FixtureAccount, FixtureState, StorageEntry, BEACON_ROOTS_ADDRESS,
};

fn mismatch() -> xone_domain::Error {
    err("EVM_NODE_RECEIPT_SOURCE_STATE_MISMATCH")
}

fn nodes(value: &Value) -> Result<Vec<Bytes>> {
    let nodes = value.as_array().ok_or_else(mismatch)?;
    if nodes.len() > 65 {
        return Err(mismatch());
    }
    nodes
        .iter()
        .map(|node| {
            let raw = receipt_hex(node)?;
            if raw.is_empty() || raw.len() > 2048 {
                return Err(mismatch());
            }
            Ok(hex::decode(raw).map_err(|_| mismatch())?.into())
        })
        .collect()
}

fn verify_account(
    root: B256,
    owner: &str,
    expected_exists: Option<bool>,
    proof: &Value,
) -> Result<Option<TrieAccount>> {
    if proof["address"] != owner {
        return Err(mismatch());
    }
    let address = receipt_bytes::<20>(&proof["address"])?;
    let account = TrieAccount {
        nonce: quantity_u64(&proof["nonce"])?,
        balance: U256::from_be_bytes(quantity(&proof["balance"])?.to_be_bytes()?),
        storage_root: receipt_bytes::<32>(&proof["storageHash"])?.into(),
        code_hash: receipt_bytes::<32>(&proof["codeHash"])?.into(),
    };
    let path = Nibbles::unpack(keccak256(&address));
    let proof_nodes = nodes(&proof["accountProof"])?;
    if expected_exists != Some(false)
        && verify_proof(root, path, Some(alloy_rlp::encode(account)), &proof_nodes).is_ok()
    {
        return Ok(Some(account));
    }
    if expected_exists == Some(true) || account.nonce != 0 || !account.balance.is_zero() {
        return Err(mismatch());
    }
    verify_proof(root, path, None, &proof_nodes).map_err(|_| mismatch())?;
    Ok(None)
}

fn verify_storage(storage_root: B256, entries: &[StorageEntry], proof: &Value) -> Result<()> {
    prove_storage(storage_root, entries, proof, |entry, value| {
        if receipt_bytes::<32>(&json!(entry.value))? != value {
            return Err(mismatch());
        }
        Ok(())
    })
}

fn prove_storage(
    storage_root: B256,
    entries: &[StorageEntry],
    proof: &Value,
    mut read: impl FnMut(&StorageEntry, [u8; 32]) -> Result<()>,
) -> Result<()> {
    let storage = proof["storageProof"].as_array().ok_or_else(mismatch)?;
    if storage.len() != entries.len() {
        return Err(mismatch());
    }
    for (entry, proof) in entries.iter().zip(storage) {
        let slot = receipt_bytes::<32>(&json!(entry.slot))?;
        let value = quantity(&proof["value"])?.to_be_bytes()?;
        if receipt_bytes::<32>(&proof["key"])? != slot {
            return Err(mismatch());
        }
        let encoded = (value != [0; 32]).then(|| alloy_rlp::encode(U256::from_be_bytes(value)));
        verify_proof(
            storage_root,
            Nibbles::unpack(keccak256(&slot)),
            encoded,
            &nodes(&proof["proof"])?,
        )
        .map_err(|_| mismatch())?;
        read(entry, value)?;
    }
    Ok(())
}

async fn account_proof(
    api: &Api,
    chain: &str,
    block_hash: &str,
    root: B256,
    account: &FixtureAccount,
    expected_exists: Option<bool>,
) -> Result<(Option<TrieAccount>, Value)> {
    account_proof_at(
        api,
        chain,
        json!({"blockHash":block_hash,"requireCanonical":true}),
        root,
        account,
        expected_exists,
    )
    .await
}

async fn account_proof_at(
    api: &Api,
    chain: &str,
    selector: Value,
    root: B256,
    account: &FixtureAccount,
    expected_exists: Option<bool>,
) -> Result<(Option<TrieAccount>, Value)> {
    let slots: Vec<_> = account.storage.iter().map(|entry| &entry.slot).collect();
    let proof = rpc(
        api,
        chain,
        "eth_getProof",
        json!([account.address, slots, selector]),
    )
    .await?;
    let proved = verify_account(root, &account.address, expected_exists, &proof)?;
    if let Some(proved) = proved {
        if proved.code_hash.0 != code_hash(&account.code)? {
            return Err(mismatch());
        }
    }
    Ok((proved, proof))
}

/// Verifies account state against the observed source header and checks the
/// header hash and fixture ancestry on Polygon Bor.
pub(crate) async fn verify_trident_accounts(api: &Api, fixture: &FixtureState) -> Result<Value> {
    let anchor = &fixture.state_anchor;
    let chain = &anchor.chain_key;
    let height = format!("0x{:x}", anchor.block_number);
    let (chain_id, genesis, source) = tokio::try_join!(
        rpc(api, chain, "eth_chainId", json!([])),
        rpc(api, chain, "eth_getBlockByNumber", json!(["0x0", false])),
        rpc(api, chain, "eth_getBlockByNumber", json!([height, false])),
    )?;
    let observed_chain = quantity_u64(&chain_id)?;
    if format!("evm:{observed_chain}") != *chain
        || observed_chain != fixture.execution_environment.chain_id
        || genesis["number"] != "0x0"
        || genesis["hash"] != anchor.genesis_hash
        || source["hash"] != anchor.block_hash
        || source["parentHash"] != anchor.parent_hash
        || quantity_u64(&source["number"])? != anchor.block_number
        || quantity_u64(&source["timestamp"])? != anchor.timestamp
    {
        return Err(mismatch());
    }
    if let Some(base_fee) = &anchor.base_fee_per_gas {
        if &quantity(&source["baseFeePerGas"])? != base_fee {
            return Err(mismatch());
        }
    }
    let header_hash_verified = chain == "evm:137";
    if header_hash_verified {
        verify_bor_header(&source)?;
        super::ancestors::verify(api, chain, fixture, &source).await?;
    }
    let root = B256::from(receipt_bytes::<32>(&source["stateRoot"])?);
    if let Some(captured_root) = &anchor.state_root {
        if root != B256::from(receipt_bytes::<32>(&Value::String(captured_root.clone()))?) {
            return Err(mismatch());
        }
    }
    let mut slots = 0usize;
    for account in &fixture.accounts {
        // Providers may accept only a height for eth_getProof. The contents
        // must still verify cryptographically against the pinned state root.
        let (proved, proof) = account_proof_at(
            api,
            chain,
            json!(height),
            root,
            account,
            Some(account.exists),
        )
        .await?;
        let proved = proved.unwrap_or_default();
        if proved.nonce != account.nonce
            || proved.balance != U256::from_be_bytes(account.balance.to_be_bytes()?)
        {
            return Err(mismatch());
        }
        verify_storage(proved.storage_root, &account.storage, &proof)?;
        slots += account.storage.len();
    }
    let after = rpc(api, chain, "eth_getBlockByNumber", json!([height, false])).await?;
    if after["hash"] != source["hash"] || after["stateRoot"] != source["stateRoot"] {
        return Err(err("EVM_NODE_RECEIPT_REORGED"));
    }
    Ok(json!({
        "scope":"FIXTURE_ACCOUNTS_AND_STORAGE",
        "authority": if header_hash_verified { "HASH_VERIFIED_HEADER_STATE_ROOT" } else { "RPC_OBSERVED_HEADER_STATE_ROOT" },
        "headerHashVerified":header_hash_verified,
        "blockHash":anchor.block_hash,"stateRoot":source["stateRoot"],
        "accounts":fixture.accounts.len(),"storageSlots":slots,
    }))
}

/// Bind the block fields used by the local Trident replay to the Bor successor.
pub(crate) async fn verify_trident_execution_context(
    api: &Api,
    fixture: &FixtureState,
) -> Result<Value> {
    let bad = || err("TRIDENT_EXECUTION_CONTEXT_MISMATCH");
    let anchor = &fixture.state_anchor;
    let env = &fixture.execution_environment;
    if anchor.chain_key != "evm:137"
        || env.chain_id != 137
        || anchor.block_number.checked_add(1) != Some(env.block_number)
        || anchor.block_hash != env.parent_hash
    {
        return Err(bad());
    }
    let height = format!("0x{:x}", env.block_number);
    let block = rpc(
        api,
        &anchor.chain_key,
        "eth_getBlockByNumber",
        json!([height, false]),
    )
    .await?;
    if block["hash"] != env.block_hash {
        return Err(bad());
    }
    let blob_fields_committed = check_trident_environment(&block, fixture)?;
    verify_bor_header(&block)?;
    Ok(json!({
        "scope":"H_PLUS_ONE_HEADER_FIELDS", "authority":"HASH_VERIFIED_BOR_HEADER",
        "blockHash":env.block_hash,
        "parentHash":env.parent_hash, "blockNumber":env.block_number,
        "blobFieldsCommitted":blob_fields_committed,
    }))
}

pub(super) fn check_trident_environment(block: &Value, fixture: &FixtureState) -> Result<bool> {
    let bad = || err("TRIDENT_EXECUTION_CONTEXT_MISMATCH");
    let env = &fixture.execution_environment;
    if block["parentHash"] != fixture.state_anchor.block_hash
        || quantity_u64(&block["number"])? != env.block_number
        || quantity_u64(&block["timestamp"])? != env.timestamp
        || block["miner"] != env.coinbase
        || quantity_u64(&block["gasLimit"])? != env.gas_limit
        || quantity(&block["baseFeePerGas"])? != env.base_fee
        || block["mixHash"] != env.prevrandao
        || block["parentBeaconBlockRoot"].as_str() != env.parent_beacon_block_root.as_deref()
    {
        return Err(bad());
    }
    let excess = &block["excessBlobGas"];
    let blob_fields_committed = !excess.is_null();
    if blob_fields_committed {
        if block["blobGasUsed"].is_null() || env.excess_blob_gas != Some(quantity_u64(excess)?) {
            return Err(bad());
        }
    } else if !block["blobGasUsed"].is_null() || env.excess_blob_gas.is_some_and(|value| value != 0) {
        return Err(bad());
    }
    Ok(blob_fields_committed)
}

pub(super) async fn refresh_accounts(
    api: &Api,
    fixture: &mut FixtureState,
    source: &Value,
) -> Result<()> {
    let root = B256::from(receipt_bytes::<32>(&source["stateRoot"])?);
    let anchor = &fixture.state_anchor;
    for account in &mut fixture.accounts {
        // Only code-less accounts without declared storage may change existence.
        let expected_exists =
            (account.code != "0x" || !account.storage.is_empty()).then_some(account.exists);
        let (proved, proof) = account_proof(
            api,
            &anchor.chain_key,
            &anchor.block_hash,
            root,
            account,
            expected_exists,
        )
        .await?;
        account.exists = proved.is_some();
        let proved = proved.unwrap_or_default();
        let mut storage = Vec::with_capacity(account.storage.len());
        prove_storage(
            proved.storage_root,
            &account.storage,
            &proof,
            |entry, value| {
                storage.push(StorageEntry {
                    slot: entry.slot.clone(),
                    value: format!("0x{}", hex::encode(value)),
                });
                Ok(())
            },
        )?;
        account.balance = xone_domain::Amount::from_be_bytes(&proved.balance.to_be_bytes::<32>())?;
        account.nonce = proved.nonce;
        account.storage = storage;
    }
    Ok(())
}

pub(super) async fn verify_beacon_storage(
    api: &Api,
    chain: &str,
    block: &Value,
    fixture: &FixtureState,
    beacon_root: &str,
) -> Result<()> {
    let mismatch = || err("EVM_NODE_RECEIPT_BEACON_STATE_MISMATCH");
    let env = &fixture.execution_environment;
    let account = fixture
        .accounts
        .iter()
        .find(|row| row.address == BEACON_ROOTS_ADDRESS)
        .ok_or_else(mismatch)?;
    if account.code == "0x" {
        return Ok(());
    }
    let [timestamp_slot, root_slot] = env
        .beacon_root_slots()
        .map_err(|_| mismatch())?
        .ok_or_else(mismatch)?;
    let entries = [
        StorageEntry {
            slot: format!("0x{timestamp_slot:064x}"),
            value: format!("0x{:064x}", env.timestamp),
        },
        StorageEntry {
            slot: format!("0x{root_slot:064x}"),
            value: beacon_root.into(),
        },
    ];
    let anchor = json!({"blockHash":block["hash"],"requireCanonical":true});
    let proof = rpc(
        api,
        chain,
        "eth_getProof",
        json!([
            BEACON_ROOTS_ADDRESS,
            [&entries[0].slot, &entries[1].slot],
            anchor
        ]),
    )
    .await?;
    let state_root = receipt_bytes::<32>(&block["stateRoot"])?.into();
    let bad = |_| mismatch();
    let proved = verify_account(state_root, BEACON_ROOTS_ADDRESS, Some(true), &proof)
        .map_err(bad)?
        .ok_or_else(mismatch)?;
    if proved.code_hash.0 != code_hash(&account.code)? {
        return Err(mismatch());
    }
    verify_storage(proved.storage_root, &entries, &proof).map_err(bad)
}

fn code_hash(value: &str) -> Result<[u8; 32]> {
    let code = value.strip_prefix("0x").ok_or_else(mismatch)?;
    Ok(keccak256(&hex::decode(code).map_err(|_| mismatch())?))
}

pub(super) async fn verify(api: &Api, chain: &str, fixture: &FixtureState, execution: &Value) -> Result<Value> {
    let anchor = &fixture.state_anchor;
    let source = rpc(
        api,
        chain,
        "eth_getBlockByNumber",
        json!([format!("0x{:x}", anchor.block_number), false]),
    )
    .await?;
    if source["hash"] != anchor.block_hash {
        return Err(err("EVM_NODE_RECEIPT_REORGED"));
    }
    if source["parentHash"] != anchor.parent_hash
        || quantity_u64(&source["number"])? != anchor.block_number
        || quantity_u64(&source["timestamp"])? != anchor.timestamp
    {
        return Err(mismatch());
    }
    verify_execution_header(&source, header_fork(&source))?;
    verify_blob_transition(fixture, &source, execution)?;
    if let Some(expected) = &anchor.base_fee_per_gas {
        if &quantity(&source["baseFeePerGas"])? != expected {
            return Err(mismatch());
        }
    }
    super::ancestors::verify(api, chain, fixture, &source).await?;
    let root = B256::from(receipt_bytes::<32>(&source["stateRoot"])?);
    for account in &fixture.accounts {
        let (proved, proof) = account_proof(
            api,
            chain,
            &anchor.block_hash,
            root,
            account,
            Some(account.exists),
        )
        .await?;
        let proved = proved.unwrap_or_default();
        if proved.nonce != account.nonce
            || proved.balance != U256::from_be_bytes(account.balance.to_be_bytes()?)
        {
            return Err(mismatch());
        }
        verify_storage(proved.storage_root, &account.storage, &proof)?;
    }
    Ok(source["stateRoot"].clone())
}

pub(super) fn verify_blob_transition(fixture: &FixtureState, source: &Value, execution: &Value) -> Result<()> {
    let env = &fixture.execution_environment;
    if env.fork == "osaka" {
        env.verify_osaka_blob_transition(
            quantity_u64(&source["timestamp"])?,
            quantity_u64(&source["blobGasUsed"])?,
            quantity_u64(&source["excessBlobGas"])?,
            &quantity(&source["baseFeePerGas"])?,
            quantity_u64(&execution["blobGasUsed"])?,
        ).map_err(|_| err("EVM_NODE_SIMULATION_MISMATCH"))?;
    }
    Ok(())
}
