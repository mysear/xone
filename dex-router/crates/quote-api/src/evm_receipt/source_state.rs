use super::{
    err, header_fork, json, keccak256, quantity, quantity_u64, receipt_bytes, receipt_hex, rpc,
    verify_bor_header, verify_bsc_header, verify_execution_header, Api, Result, Value,
};
use alloy_primitives::{Bytes, B256, U256};
use alloy_trie::{proof::verify_proof, Nibbles, TrieAccount};
use crate::transaction_lifecycle::primary_rpc_with_budget;
use xone_execution_plan::pancake_v3;
use xone_simulation::evm_fixture::{
    ExecutionEnvironment, FixtureAccount, FixtureBlockHash, FixtureState, StateAnchor, StorageEntry,
    BEACON_ROOTS_ADDRESS,
};

mod discovery;
type Discovery<'a> = (&'a pancake_v3::BoundSwap<'a>, u64);

fn mismatch() -> xone_domain::Error {
    err("EVM_NODE_RECEIPT_SOURCE_STATE_MISMATCH")
}

pub(super) fn nodes(value: &Value) -> Result<Vec<Bytes>> {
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

pub(super) fn verify_account(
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
        read(entry, verify_word(storage_root, slot, proof)?)?;
    }
    Ok(())
}

pub(super) fn verify_word(storage_root: B256, slot: [u8; 32], proof: &Value) -> Result<[u8; 32]> {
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
    Ok(value)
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
        None,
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
    bytes_left: Option<&mut usize>,
) -> Result<(Option<TrieAccount>, Value)> {
    let slots: Vec<_> = account.storage.iter().map(|entry| &entry.slot).collect();
    let proof = primary_rpc_with_budget(
        api,
        chain,
        "eth_getProof",
        json!([account.address, slots, selector]),
        bytes_left,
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

#[derive(Clone, Copy)]
pub(crate) enum ProofSource<'a> {
    Template(&'a FixtureState),
    Prepared(&'a [FixtureAccount]),
}

impl<'a> ProofSource<'a> {
    fn accounts(self) -> &'a [FixtureAccount] {
        match self {
            Self::Template(fixture) => &fixture.accounts,
            Self::Prepared(accounts) => accounts,
        }
    }

    fn template(self) -> Result<&'a FixtureState> {
        match self {
            Self::Template(fixture) => Ok(fixture),
            Self::Prepared(_) => Err(mismatch()),
        }
    }
}

/// Verifies account state against the observed source header and checks the
/// header hash and fixture ancestry on Polygon Bor.
pub(crate) async fn verify_trident_accounts(api: &Api, fixture: &FixtureState) -> Result<Value> {
    let (evidence, _) = verify_fixture_accounts(
        api, ProofSource::Template(fixture), None, false, None, None, None,
    ).await?;
    Ok(evidence)
}

/// Optionally bind the trie root to the quoted BSC block hash. Refresh uses
/// the preparation's pinned root and the same account proofs as verification.
/// This does not verify the Parlia seal, consensus or finality.
pub(crate) async fn verify_pancake_accounts(
    api: &Api,
    input: ProofSource<'_>,
    check_header: bool,
    refresh_root: Option<&str>,
    block_context: Option<(&xone_domain::BlockRef, &xone_domain::Amount)>,
    discovery: Option<Discovery<'_>>,
) -> Result<(Value, Option<FixtureState>)> {
    let config = api.config.config.api.pancake_v3_preparation.as_ref()
        .ok_or_else(|| err("EVM_PREPARATION_NOT_CONFIGURED"))?;
    if refresh_root.is_some() && !check_header {
        return Err(mismatch());
    }
    if let ProofSource::Template(fixture) = input {
        let anchor = &fixture.state_anchor;
        if anchor.chain_key != pancake_v3::CHAIN || anchor.genesis_hash != pancake_v3::GENESIS
            || refresh_root.or(anchor.state_root.as_deref()).is_none()
            || (block_context.is_none() && anchor.base_fee_per_gas.is_none())
            || (block_context.is_some() && fixture.execution_environment.fork != "shanghai")
            || fixture.execution_environment.chain_id != 56 || fixture.accounts.is_empty()
        {
            return Err(mismatch());
        }
    } else if discovery.is_none() || input.accounts().len() != 5 {
        return Err(mismatch());
    }
    // Chain ID, genesis, one proof per account and two reads of each header.
    let overhead = if discovery.is_some() {
        if block_context.is_none() {
            return Err(mismatch());
        }
        6 + discovery::CALLS
    } else if block_context.is_some() { 6 } else { 4 };
    if input.accounts().len().saturating_add(overhead) > config.max_calls {
        return Err(err("EVM_RPC_CALL_BUDGET"));
    }
    let successor = if let Some((block, fee)) = block_context {
        if block.chain_key != pancake_v3::CHAIN || block.timestamp_ms % 1000 != 0
        {
            return Err(mismatch());
        }
        let anchor = StateAnchor {
            chain_key: block.chain_key.clone(),
            genesis_hash: pancake_v3::GENESIS.to_owned(),
            block_number: block.number_or_slot,
            block_hash: block.hash.clone(),
            parent_hash: block.parent_hash.clone(),
            timestamp: block.timestamp_ms / 1000,
            state_root: Some(refresh_root.ok_or_else(mismatch)?.to_owned()),
            base_fee_per_gas: Some(fee.clone()),
        };
        Some((anchor, config.max_calls - overhead))
    } else {
        None
    };
    verify_fixture_accounts(
        api,
        input,
        Some(config.max_response_bytes),
        check_header,
        refresh_root,
        successor,
        discovery,
    )
    .await
}

async fn verify_fixture_accounts(
    api: &Api,
    input: ProofSource<'_>,
    mut bytes_left: Option<usize>,
    check_bsc_header: bool,
    refresh_root: Option<&str>,
    successor: Option<(StateAnchor, usize)>,
    discovery: Option<Discovery<'_>>,
) -> Result<(Value, Option<FixtureState>)> {
    let anchor = match &successor {
        Some((anchor, _)) => anchor,
        None => &input.template()?.state_anchor,
    };
    let chain = &anchor.chain_key;
    let height = format!("0x{:x}", anchor.block_number);
    let (chain_id, genesis, source) = if let Some(left) = bytes_left.as_mut() {
        (
            primary_rpc_with_budget(api, chain, "eth_chainId", json!([]), Some(left)).await?,
            primary_rpc_with_budget(api, chain, "eth_getBlockByNumber", json!(["0x0", false]), Some(left)).await?,
            primary_rpc_with_budget(api, chain, "eth_getBlockByNumber", json!([height, false]), Some(left)).await?,
        )
    } else {
        tokio::try_join!(
            rpc(api, chain, "eth_chainId", json!([])),
            rpc(api, chain, "eth_getBlockByNumber", json!(["0x0", false])),
            rpc(api, chain, "eth_getBlockByNumber", json!([height, false])),
        )?
    };
    let observed_chain = quantity_u64(&chain_id)?;
    if format!("evm:{observed_chain}") != *chain
        || matches!(input, ProofSource::Template(f) if observed_chain != f.execution_environment.chain_id)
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
    let source_ms = check_bsc_header.then(|| verify_bsc_header(&source)).transpose()
        .map_err(|_| mismatch())?;
    if chain == "evm:137" {
        verify_bor_header(&source)?;
        super::ancestors::verify(api, chain, input.template()?, &source).await?;
    }
    let root = B256::from(receipt_bytes::<32>(&source["stateRoot"])?);
    if let Some(captured_root) = refresh_root.or(anchor.state_root.as_deref()) {
        if root != B256::from(receipt_bytes::<32>(&json!(captured_root))?) {
            return Err(mismatch());
        }
    }
    // Only the preparation can supply a replacement root. Never mutate the
    // configured backend or publish a partial image on a failed proof.
    let mut discovered = None;
    let mut refreshed = if let Some((_, max_accounts)) = &successor {
        let number = anchor.block_number.checked_add(1).ok_or_else(mismatch)?;
        let child = primary_rpc_with_budget(
            api, chain, "eth_getBlockByNumber", json!([format!("0x{number:x}"), false]),
            bytes_left.as_mut(),
        ).await?;
        let execution_environment = project_bsc_child(
            anchor, &child, source_ms.ok_or_else(mismatch)?, number,
        ).map_err(|_| mismatch())?;
        let mut state = FixtureState {
            schema_version: 1,
            state_anchor: anchor.clone(),
            execution_environment,
            accounts: input.accounts().to_vec(),
            block_hashes: vec![FixtureBlockHash {
                number: anchor.block_number,
                hash: anchor.block_hash.clone(),
            }],
        };
        if let Some((bound, _)) = discovery {
            for address in [&bound.context().caller, &bound.context().recipient] {
                include_wallet(&mut state.accounts, address);
            }
        }
        include_wallet(&mut state.accounts, &state.execution_environment.coinbase);
        if state.accounts.len() > *max_accounts {
            return Err(err("EVM_RPC_CALL_BUDGET"));
        }
        if let Some((bound, gas)) = discovery {
            discovered = Some(discovery::extend(
                api, &mut state, bound, gas, &height, bytes_left.as_mut().ok_or_else(mismatch)?,
            ).await?);
        }
        Some(state)
    } else if let Some(root) = refresh_root {
        let mut state = input.template()?.clone();
        state.state_anchor.state_root = Some(root.to_owned());
        Some(state)
    } else {
        None
    };
    let mut slots = 0usize;
    let original = input.accounts();
    let accounts = refreshed.as_ref().map_or(original.len(), |s| s.accounts.len());
    for index in 0..accounts {
        let account = &refreshed.as_ref().map_or(original, |s| s.accounts.as_slice())[index];
        slots += account.storage.len();
        // Providers may accept only a height for eth_getProof. The contents
        // must still verify cryptographically against the pinned state root.
        let (proved, proof) = account_proof_at(
            api,
            chain,
            json!(height),
            root,
            account,
            if refreshed.is_some() {
                refresh_existence(account)
            } else {
                Some(account.exists)
            },
            bytes_left.as_mut(),
        )
        .await?;
        if let Some(state) = &mut refreshed {
            apply_proof(&mut state.accounts[index], proved, &proof)?;
        } else {
            let account = &original[index];
            let proved = proved.unwrap_or_default();
            if proved.nonce != account.nonce
                || proved.balance != U256::from_be_bytes(account.balance.to_be_bytes()?)
            {
                return Err(mismatch());
            }
            verify_storage(proved.storage_root, &account.storage, &proof)?;
        }
    }
    let after = primary_rpc_with_budget(
        api, chain, "eth_getBlockByNumber", json!([height, false]), bytes_left.as_mut(),
    ).await?;
    if after["hash"] != source["hash"] || after["stateRoot"] != source["stateRoot"]
        || (chain == pancake_v3::CHAIN && ["number", "parentHash", "timestamp", "baseFeePerGas"]
            .iter().any(|&field| after[field] != source[field]))
        || (check_bsc_header && verify_bsc_header(&after).is_err())
    {
        return Err(err("EVM_NODE_RECEIPT_REORGED"));
    }
    let header_hash_verified = check_bsc_header || chain == "evm:137";
    let mut evidence = json!({
        "scope":"FIXTURE_ACCOUNTS_AND_STORAGE",
        "authority": if header_hash_verified { "HASH_VERIFIED_HEADER_STATE_ROOT" } else { "RPC_OBSERVED_HEADER_STATE_ROOT" },
        "headerHashVerified":header_hash_verified,
        "blockHash":anchor.block_hash,"stateRoot":source["stateRoot"],
        "accounts":accounts,"storageSlots":slots,
    });
    if refreshed.is_some() {
        evidence["refreshed"] = true.into();
    }
    if let Some(added) = discovered {
        evidence["storageDiscovery"] = json!({
            "scope":"PANCAKE_V3_ACCESS_LIST_AND_LAYOUT",
            "accessListCalls":discovery::CALLS,
            "addedSlots":added,
        });
    }
    if successor.is_some() {
        let env = &refreshed.as_ref().ok_or_else(mismatch)?.execution_environment;
        let child = primary_rpc_with_budget(
            api, chain, "eth_getBlockByNumber", json!([format!("0x{:x}", env.block_number), false]),
            bytes_left.as_mut(),
        ).await?;
        if child["hash"] != env.block_hash || verify_bsc_header(&child).is_err() {
            return Err(err("EVM_NODE_RECEIPT_REORGED"));
        }
        evidence["executionContext"] = json!({
            "scope":"H_PLUS_ONE_SHANGHAI_PROJECTION","authority":"HASH_VERIFIED_BSC_HEADER",
            "blockHash":env.block_hash,"parentHash":env.parent_hash,"blockNumber":env.block_number,
            "coinbase":env.coinbase,"baseFee":env.base_fee,"timestamp":env.timestamp,
            "gasLimit":env.gas_limit,"prevrandao":env.prevrandao,
        });
    }
    Ok((evidence, refreshed))
}

// Bind only the fields used by the Shanghai simulator. The child header does
// not prove a Parlia seal, canonical finality or inclusion of the proposed swap.
fn project_bsc_child(
    anchor: &StateAnchor,
    child: &Value,
    source_ms: u64,
    number: u64,
) -> Result<ExecutionEnvironment> {
    let gas_limit = quantity_u64(&child["gasLimit"])?;
    if verify_bsc_header(child)? <= source_ms
        || quantity_u64(&child["number"])? != number
        || child["parentHash"] != anchor.block_hash
        || child["hash"] == anchor.block_hash
        || gas_limit == 0 || quantity_u64(&child["gasUsed"])? > gas_limit
    {
        return Err(mismatch());
    }
    let field = |key: &str| child[key].as_str().map(str::to_owned).ok_or_else(mismatch);
    Ok(ExecutionEnvironment {
        chain_id: 56,
        fork: "shanghai".into(),
        block_number: number,
        block_hash: field("hash")?,
        parent_hash: anchor.block_hash.clone(),
        timestamp: quantity_u64(&child["timestamp"])?,
        coinbase: field("miner")?,
        gas_limit,
        base_fee: quantity(&child["baseFeePerGas"])?,
        prevrandao: field("mixHash")?,
        excess_blob_gas: None,
        parent_beacon_block_root: None,
    })
}

fn include_wallet(accounts: &mut Vec<FixtureAccount>, address: &str) {
    if !accounts.iter().any(|row| row.address == address) {
        // The account loop must prove this address against H before dispatch.
        accounts.push(FixtureAccount {
            address: address.to_owned(),
            exists: false,
            balance: xone_domain::Amount::zero(),
            nonce: 0,
            code: "0x".into(),
            storage: Vec::new(),
        });
    }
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

fn refresh_existence(account: &FixtureAccount) -> Option<bool> {
    // Only code-less accounts without declared storage may change existence.
    (account.code != "0x" || !account.storage.is_empty()).then_some(account.exists)
}

fn apply_proof(
    account: &mut FixtureAccount,
    proved: Option<TrieAccount>,
    proof: &Value,
) -> Result<()> {
    account.exists = proved.is_some();
    let proved = proved.unwrap_or_default();
    let mut storage = Vec::with_capacity(account.storage.len());
    prove_storage(proved.storage_root, &account.storage, proof, |entry, value| {
        storage.push(StorageEntry {
            slot: entry.slot.clone(),
            value: format!("0x{}", hex::encode(value)),
        });
        Ok(())
    })?;
    account.balance = xone_domain::Amount::from_be_bytes(&proved.balance.to_be_bytes::<32>())?;
    account.nonce = proved.nonce;
    account.storage = storage;
    Ok(())
}

pub(super) async fn refresh_accounts(
    api: &Api,
    fixture: &mut FixtureState,
    source: &Value,
    wallets: [&str; 2],
) -> Result<()> {
    let root = B256::from(receipt_bytes::<32>(&source["stateRoot"])?);
    let anchor = &fixture.state_anchor;
    for account in &mut fixture.accounts {
        let (proved, proof) = account_proof(
            api,
            &anchor.chain_key,
            &anchor.block_hash,
            root,
            account,
            refresh_existence(account),
        )
        .await?;
        apply_proof(account, proved, &proof)?;
    }
    // The quote's wallet roles and the successor's fee recipient can change
    // independently of the template's contract and storage coverage.
    let coinbase = fixture.execution_environment.coinbase.as_str();
    xone_domain::protocols::validate_address(coinbase).map_err(|_| mismatch())?;
    let selector = json!({"blockHash": anchor.block_hash, "requireCanonical": true});
    for owner in wallets.into_iter().chain([coinbase]) {
        if fixture.accounts.iter().any(|row| row.address == owner) {
            continue;
        }
        let proof = rpc(
            api,
            &anchor.chain_key,
            "eth_getProof",
            json!([owner, [], selector]),
        )
        .await?;
        let proved = verify_account(root, owner, None, &proof)?;
        verify_storage(proved.unwrap_or_default().storage_root, &[], &proof)?;
        let code = match proved {
            Some(account) if account.code_hash.0 != keccak256(&[]) => {
                let code = rpc(api, &anchor.chain_key, "eth_getCode", json!([owner, selector]))
                    .await?;
                let code = code.as_str().ok_or_else(mismatch)?;
                if code_hash(code)? != account.code_hash.0 {
                    return Err(mismatch());
                }
                code.to_owned()
            }
            _ => "0x".into(),
        };
        let account = proved.unwrap_or_default();
        fixture.accounts.push(FixtureAccount {
            address: owner.to_owned(),
            exists: proved.is_some(),
            balance: xone_domain::Amount::from_be_bytes(&account.balance.to_be_bytes::<32>())?,
            nonce: account.nonce,
            code,
            storage: Vec::new(),
        });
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
    if anchor
        .state_root
        .as_deref()
        .is_some_and(|captured_root| source["stateRoot"].as_str() != Some(captured_root))
    {
        return Err(mismatch());
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_trie::{proof::ProofRetainer, HashBuilder};
    use axum::{routing::post, Json, Router};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[tokio::test]
    async fn refresh_proves_wallet_roles_and_a_new_contract_fee_recipient() {
        let caller = "0x1000000000000000000000000000000000000001";
        let recipient = "0x2000000000000000000000000000000000000002";
        let coinbase = "0x3000000000000000000000000000000000000003";
        let coinbase_code = "0x6000";
        let path = |owner: &str| Nibbles::unpack(keccak256(&hex::decode(&owner[2..]).unwrap()));
        let owners = [caller, recipient, coinbase];
        let caller_account = TrieAccount {
            balance: U256::from(250),
            nonce: 7,
            ..Default::default()
        };
        let coinbase_account = TrieAccount {
            balance: U256::from(19),
            code_hash: code_hash(coinbase_code).unwrap().into(),
            ..Default::default()
        };
        let account_rows = [(caller, caller_account), (coinbase, coinbase_account)];
        let mut leaves =
            account_rows.map(|(owner, account)| (path(owner), alloy_rlp::encode(account)));
        leaves.sort_by(|left, right| left.0.cmp(&right.0));
        let mut trie = HashBuilder::default()
            .with_proof_retainer(ProofRetainer::new(owners.map(path).to_vec()));
        for (key, value) in leaves {
            trie.add_leaf(key, &value);
        }
        let root = trie.root();
        let nodes = trie.take_proof_nodes();
        let mut proofs = std::collections::BTreeMap::new();
        for owner in owners {
            let account = account_rows
                .iter()
                .find(|(key, _)| *key == owner)
                .map(|(_, row)| *row)
                .unwrap_or_default();
            let account_proof: Vec<_> = nodes
                .matching_nodes_sorted(&path(owner))
                .into_iter()
                .map(|(_, node)| format!("0x{}", hex::encode(node)))
                .collect();
            proofs.insert(owner, json!({
                "address": owner, "nonce": format!("0x{:x}", account.nonce),
                "balance": format!("{:#x}", account.balance), "storageHash": format!("{:#x}", account.storage_root),
                "codeHash": format!("{:#x}", account.code_hash), "storageProof": [], "accountProof": account_proof,
            }));
        }

        let corpus: Value = serde_json::from_str(include_str!(
            "../../../../test/contracts/evm-execution.json"
        ))
        .unwrap();
        let case = &corpus["cases"][0];
        let mut fixture: FixtureState = serde_json::from_value(json!({
            "schema_version": 1, "state_anchor": case["state_anchor"],
            "execution_environment": case["execution_environment"], "accounts": [], "block_hashes": [],
        })).unwrap();
        fixture.execution_environment.coinbase = coinbase.into();
        let anchor =
            json!({"blockHash": fixture.state_anchor.block_hash, "requireCanonical": true});
        let tamper_code = Arc::new(AtomicBool::new(false));
        let router = Router::new().route(
            "/",
            post({
                let tamper_code = tamper_code.clone();
                move |Json(call): Json<Value>| {
                    let owner = call["params"][0].as_str().unwrap();
                    let result = match call["method"].as_str().unwrap() {
                        "eth_getProof" => {
                            assert_eq!(call["params"][1], json!([]));
                            assert_eq!(call["params"][2], anchor);
                            proofs[owner].clone()
                        }
                        "eth_getCode" => {
                            assert_eq!(owner, coinbase);
                            assert_eq!(call["params"][1], anchor);
                            json!(if tamper_code.load(Ordering::Relaxed) {
                                "0x6001"
                            } else {
                                coinbase_code
                            })
                        }
                        method => panic!("unexpected RPC method {method}"),
                    };
                    async move { Json(json!({"jsonrpc": "2.0", "id": 1, "result": result})) }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.token = "explicit-evm-state-refresh-test-credential".into();
        config
            .config
            .chains
            .iter_mut()
            .find(|chain| chain.key == fixture.state_anchor.chain_key)
            .unwrap()
            .rpc_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
        let api = Api::new(config).unwrap();
        let server = tokio::spawn(async { axum::serve(listener, router).await.unwrap() });
        let source = json!({"stateRoot": format!("{root:#x}")});
        let wallets = [caller, recipient];
        refresh_accounts(&api, &mut fixture, &source, wallets)
            .await
            .unwrap();
        assert_eq!(fixture.accounts.len(), 3);
        assert_eq!(fixture.accounts[0].nonce, caller_account.nonce);
        assert!(!fixture.accounts[1].exists);
        assert_eq!(fixture.accounts[2].code, coinbase_code);
        assert_eq!(fixture.accounts[2].balance.to_string(), "19");

        fixture.accounts.clear();
        tamper_code.store(true, Ordering::Relaxed);
        assert_eq!(
            refresh_accounts(&api, &mut fixture, &source, wallets)
                .await
                .unwrap_err()
                .0,
            mismatch().0
        );
        server.abort();
    }
}
