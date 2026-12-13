//! Authenticate regular signed EVM user envelopes before constructing a VM
//! transaction. Block/state provenance and canonicality remain separate.
use revm::primitives::{
    alloy_primitives::B512, keccak256, AccessListItem, Address, Bytes, OptimismFields, TxEnv,
    TxKind, B256, U256,
};
use xone_domain::{err, Result};

pub const VERSION: &str = "xone-op-signed-user-envelope/1";
pub const MAX_WIRE_BYTES: usize = 16 << 20;
const MAX_ACCESS_ITEMS: usize = 4096;

/// Maximum wire size for the exact zero-value call template with no access
/// list entries. R and S are at most 32 bytes each before their RLP prefix.
pub fn max_signed_zero_value_call_bytes(
    context: &crate::evm_fixture::TransactionContext,
    calldata_bytes: usize,
) -> Result<usize> {
    if context.chain_id == 0 || calldata_bytes > MAX_WIRE_BYTES || context.gas_price.0.bits() > 256
    {
        return Err(err("OP_USER_WIRE_BUDGET"));
    }
    let integer_size = |bits: u64| {
        if bits <= 7 {
            1
        } else {
            1 + bits.div_ceil(8) as usize
        }
    };
    let u64_size = |number: u64| integer_size(u64::from(64 - number.leading_zeros()));
    let prefix_size = |size: usize| {
        if size < 56 {
            1
        } else {
            1 + (usize::BITS - size.leading_zeros()).div_ceil(8) as usize
        }
    };
    let mut payload = u64_size(context.nonce)
        + integer_size(context.gas_price.0.bits())
        + u64_size(context.gas_limit)
        + 21
        + 1
        + prefix_size(calldata_bytes)
        + calldata_bytes
        + 66;
    let typed = if let Some(tip) = &context.max_priority_fee_per_gas {
        if tip > &context.gas_price {
            return Err(err("OP_USER_TRANSACTION_CONTEXT"));
        }
        // Chain, tip, empty access list and signature parity.
        payload += u64_size(context.chain_id) + integer_size(tip.0.bits()) + 2;
        1 // EIP-1559 type prefix.
    } else {
        let max_v = context
            .chain_id
            .checked_mul(2)
            .and_then(|id| id.checked_add(36))
            .ok_or_else(|| err("OP_USER_SIGNATURE_CHAIN"))?;
        payload += u64_size(max_v);
        0
    };
    let size = typed + prefix_size(payload) + payload;
    if size > MAX_WIRE_BYTES {
        return Err(err("OP_USER_WIRE_BUDGET"));
    }
    Ok(size)
}

/// Fields are private: execution cannot substitute another caller, calldata,
/// gas or fee while retaining a cheaper envelope for the L1 byte charge.
#[derive(Clone, Debug)]
pub struct AuthenticatedUser {
    env: TxEnv,
    transaction_hash: B256,
    transaction_type: u8,
}
impl AuthenticatedUser {
    pub fn transaction_hash(&self) -> B256 {
        self.transaction_hash
    }
    pub fn transaction_type(&self) -> u8 {
        self.transaction_type
    }
    pub fn environment(&self) -> &TxEnv {
        &self.env
    }
    pub(crate) fn into_environment(self) -> TxEnv {
        self.env
    }
}

#[derive(Clone, Copy)]
struct Node<'a> {
    encoded: &'a [u8],
    payload: &'a [u8],
    list: bool,
}
fn invalid() -> xone_domain::Error {
    err("OP_USER_WIRE_RLP")
}
fn node(input: &[u8]) -> Result<(Node<'_>, &[u8])> {
    let p = *input.first().ok_or_else(invalid)?;
    let (head, length, list) = match p {
        0..=0x7f => (0usize, 1usize, false),
        0x80..=0xb7 => (1, (p - 0x80) as usize, false),
        0xc0..=0xf7 => (1, (p - 0xc0) as usize, true),
        _ => {
            let n = if p < 0xc0 { p - 0xb7 } else { p - 0xf7 } as usize;
            if n > std::mem::size_of::<usize>() || input.len() <= n || input[1] == 0 {
                return Err(invalid());
            }
            let mut size = 0usize;
            for byte in &input[1..=n] {
                size = size
                    .checked_mul(256)
                    .and_then(|v| v.checked_add(*byte as usize))
                    .ok_or_else(invalid)?;
            }
            if size < 56 {
                return Err(invalid());
            }
            (n + 1, size, p >= 0xc0)
        }
    };
    let end = head
        .checked_add(length)
        .filter(|n| *n <= input.len())
        .ok_or_else(invalid)?;
    let payload = &input[head..end];
    if !list && head == 1 && length == 1 && payload[0] < 0x80 {
        return Err(invalid());
    }
    Ok((
        Node {
            encoded: &input[..end],
            payload,
            list,
        },
        &input[end..],
    ))
}
fn children(n: Node<'_>, max: usize) -> Result<Vec<Node<'_>>> {
    if !n.list {
        return Err(invalid());
    }
    let mut tail = n.payload;
    let mut out = Vec::new();
    while !tail.is_empty() {
        if out.len() == max {
            return Err(err("OP_USER_WIRE_ACCESS_BUDGET"));
        }
        let (item, rest) = node(tail)?;
        out.push(item);
        tail = rest;
    }
    Ok(out)
}
fn bytes(n: Node<'_>) -> Result<&[u8]> {
    if n.list {
        return Err(invalid());
    }
    Ok(n.payload)
}
fn integer(n: Node<'_>) -> Result<U256> {
    let b = bytes(n)?;
    if b.len() > 32 || b.first() == Some(&0) {
        return Err(invalid());
    }
    Ok(U256::from_be_slice(b))
}
fn u64_integer(n: Node<'_>) -> Result<u64> {
    integer(n)?.try_into().map_err(|_| invalid())
}

/// Extract only the RPC signature fields from an already authenticated type-2 wire.
pub(crate) fn type2_signature(wire: &[u8]) -> Result<[U256; 3]> {
    let (root, tail) = node(wire.strip_prefix(&[2]).ok_or_else(invalid)?)?;
    let fields = children(root, 12)?;
    if !tail.is_empty() || fields.len() != 12 {
        return Err(invalid());
    }
    Ok([
        integer(fields[9])?,
        integer(fields[10])?,
        integer(fields[11])?,
    ])
}
fn rlp_list(body: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(body.len() + 9);
    if body.len() < 56 {
        result.push(0xc0 + body.len() as u8);
    } else {
        let size = body.len().to_be_bytes();
        let length = size.iter().position(|n| *n != 0).unwrap();
        result.push(0xf7 + (size.len() - length) as u8);
        result.extend_from_slice(&size[length..]);
    }
    result.extend_from_slice(body);
    result
}
fn rlp_chain_id(chain: u64) -> Vec<u8> {
    if chain < 0x80 {
        return vec![chain as u8];
    }
    let bytes = chain.to_be_bytes();
    let start = bytes.iter().position(|b| *b != 0).unwrap();
    let mut out = vec![0x80 + (8 - start) as u8];
    out.extend_from_slice(&bytes[start..]);
    out
}
fn access_list(n: Node<'_>) -> Result<Vec<AccessListItem>> {
    let mut items = Vec::new();
    let mut budget = MAX_ACCESS_ITEMS;
    for item in children(n, MAX_ACCESS_ITEMS)? {
        let entry = children(item, 2)?;
        if entry.len() != 2 || bytes(entry[0])?.len() != 20 {
            return Err(invalid());
        }
        budget = budget.checked_sub(1).ok_or_else(invalid)?;
        let mut storage_keys = Vec::new();
        for slot in children(entry[1], budget)? {
            let value = bytes(slot)?;
            if value.len() != 32 {
                return Err(invalid());
            }
            budget = budget.checked_sub(1).ok_or_else(invalid)?;
            storage_keys.push(B256::from_slice(value));
        }
        items.push(AccessListItem {
            address: Address::from_slice(bytes(entry[0])?),
            storage_keys,
        });
    }
    Ok(items)
}

/// Only EIP-155 legacy, EIP-2930 and EIP-1559 are admitted here. Deposits,
/// unprotected legacy, blobs and authorization transactions need other rules.
/// Expected hash/caller are supplied by the bound source or execution plan;
/// a valid signature alone does not prove block inclusion or freshness.
pub fn authenticate_user(
    chain_id: u64,
    expected_hash: B256,
    expected_caller: Address,
    wire: &[u8],
    max_bytes: usize,
) -> Result<AuthenticatedUser> {
    if !matches!(chain_id, 10 | 8453) {
        return Err(err("OP_USER_CHAIN_UNSUPPORTED"));
    }
    let mut authenticated =
        authenticate_evm_user(chain_id, expected_hash, expected_caller, wire, max_bytes)?;
    authenticated.env.optimism = OptimismFields {
        enveloped_tx: Some(Bytes::copy_from_slice(wire)),
        ..Default::default()
    };
    Ok(authenticated)
}

/// Check a wallet's type-2 envelope against the bound split before reading
/// state. The caller must still compare the returned signing payload with
/// the exact transaction rebuilt using the fixed-block nonce.
pub fn authenticate_base_split(
    tx: &xone_execution_plan::Transaction,
    fees: &xone_execution_preparation::evm_rpc::BaseSplitFees,
    expected_hash: &str,
    signed: &str,
) -> Result<(Vec<u8>, String)> {
    authenticate_bound_call(tx, fees, expected_hash, signed, 8453, 9)
        .map(|call| (call.wire, call.signing))
        .map_err(|_| err("BASE_V3_SPLIT_SIGNED_MISMATCH"))
}

/// A single-pool call has a distinct selector and only seven ABI words.
pub fn authenticate_base_slipstream(
    tx: &xone_execution_plan::Transaction,
    fees: &xone_execution_preparation::evm_rpc::BaseSplitFees,
    expected_hash: &str,
    signed: &str,
) -> Result<(Vec<u8>, String)> {
    let mismatch = || err("BASE_V3_SPLIT_SIGNED_MISMATCH");
    if xone_execution_plan::base_v3_split::binding_domain(&tx.data).map_err(|_| mismatch())?
        != "base-slipstream/1"
    {
        return Err(mismatch());
    }
    authenticate_bound_call(tx, fees, expected_hash, signed, 8453, 7)
        .map(|call| (call.wire, call.signing))
        .map_err(|_| mismatch())
}

/// LFJ only needs the signing payload for comparison with the fresh nonce.
/// Keep the signed bytes local to authentication.
pub fn authenticate_lfj_single(
    tx: &xone_execution_plan::Transaction,
    fees: &xone_execution_preparation::evm_rpc::LfjFees,
    expected_hash: &str,
    signed: &str,
) -> Result<String> {
    authenticated_lfj_call(tx, fees, expected_hash, signed).map(|call| call.signing)
}

/// Verify the external signature over the rebuilt two-hop transaction. The
/// caller compares this payload with the nonce-pinned unsigned transaction.
pub fn authenticate_lfj_v3(
    tx: &xone_execution_plan::Transaction,
    fees: &xone_execution_preparation::evm_rpc::LfjFees,
    expected_hash: &str,
    signed: &str,
) -> Result<String> {
    authenticated_lfj_v3_call(tx, fees, expected_hash, signed).map(|call| call.signing)
}

pub(crate) fn authenticated_lfj_v3_call(
    tx: &xone_execution_plan::Transaction,
    fees: &xone_execution_preparation::evm_rpc::LfjFees,
    expected_hash: &str,
    signed: &str,
) -> Result<AuthenticatedCall> {
    let mismatch = || err("LFJ_V3_SIGNED_MISMATCH");
    let data = tx.data.strip_prefix("0x").ok_or_else(mismatch)?;
    let hex_len = |words: usize| 2 * (4 + words * 32);
    let (signature, words) = match data.len() {
        n if n == hex_len(6) => (
            "executeExactIn(bool,address,address,uint256,uint256,uint256)",
            6,
        ),
        n if n == hex_len(9) => (
            "execute(bool,address,address,uint256,uint256,uint256,uint256,uint256,uint256)",
            9,
        ),
        _ => return Err(mismatch()),
    };
    let selector = hex::encode(&keccak256(signature.as_bytes())[..4]);
    if !data.starts_with(&selector) {
        return Err(mismatch());
    }
    authenticate_bound_call(tx, fees, expected_hash, signed, 43114, words).map_err(|_| mismatch())
}

pub(crate) struct AuthenticatedCall {
    wire: Vec<u8>,
    signing: String,
    pub(crate) nonce: u64,
}

pub(crate) fn authenticated_lfj_call(
    tx: &xone_execution_plan::Transaction,
    fees: &xone_execution_preparation::evm_rpc::LfjFees,
    expected_hash: &str,
    signed: &str,
) -> Result<AuthenticatedCall> {
    authenticate_bound_call(tx, fees, expected_hash, signed, 43114, 7)
        .map_err(|_| err("LFJ_SINGLE_SIGNED_MISMATCH"))
}

pub(crate) fn canonical(value: &str, max: usize) -> Option<Vec<u8>> {
    let body = value.strip_prefix("0x")?;
    if body.len() > max * 2 || body.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    hex::decode(body).ok()
}

/// Authenticate a zero-value SwapRouter call against the selected local VM
/// transaction. The signed bytes never enter the simulation or its evidence.
pub fn authenticate_local_v3(
    tx: &xone_execution_plan::Transaction,
    context: &crate::evm_fixture::TransactionContext,
    transaction_hash: &str,
    signed: &str,
) -> Result<()> {
    let mismatch = || err("V3_SIGNED_MISMATCH");
    let max = max_signed_zero_value_call_bytes(context, tx.data.len().saturating_sub(2) / 2)
        .map_err(|_| mismatch())?
        .min(128 * 1024);
    let wire = canonical(signed, max).ok_or_else(mismatch)?;
    let hash = canonical(transaction_hash, 32).ok_or_else(mismatch)?;
    let caller = canonical(&tx.from, 20).ok_or_else(mismatch)?;
    if hash.len() != 32 || caller.len() != 20 {
        return Err(mismatch());
    }
    let user = authenticate_evm_user(
        context.chain_id,
        B256::from_slice(&hash),
        Address::from_slice(&caller),
        &wire,
        max,
    )
    .map_err(|_| mismatch())?;
    let env = user.environment();
    let tip = context.max_priority_fee_per_gas.as_ref();
    if tx.chain_key != format!("evm:{}", context.chain_id)
        || user.transaction_type() != if tip.is_some() { 2 } else { 0 }
        || env.nonce != Some(context.nonce)
        || env.gas_limit != context.gas_limit
        || env.gas_price.to_be_bytes::<32>() != context.gas_price.to_be_bytes()?
        || env.gas_priority_fee.map(|p| p.to_be_bytes::<32>())
            != tip.map(|p| p.to_be_bytes()).transpose()?
        || !env.access_list.is_empty()
        || !matches!(env.transact_to, TxKind::Call(to) if tx.to == format!("{to:#x}"))
        || tx.value != xone_domain::Amount::zero()
        || !env.value.is_zero()
        || tx.data != format!("0x{}", hex::encode(&env.data))
    {
        return Err(mismatch());
    }
    Ok(())
}

/// Authenticate against the exact EIP-1559 signing payload retained by
/// prepare-evm. Both the template and the payer must come from the cache.
pub fn authenticate_prepared(
    unsigned: &str,
    caller: &str,
    transaction_hash: &str,
    signed: &str,
) -> Result<()> {
    // Preparation permits 128 KiB of calldata. The remaining fixed-width
    // fields, RLP prefixes and signature fit in another 256 bytes.
    const MAX_BYTES: usize = 128 * 1024 + 256;
    let mismatch = || err("EVM_PREPARATION_SIGNED_MISMATCH");
    let template = canonical(unsigned, MAX_BYTES).ok_or_else(mismatch)?;
    let hash = canonical(transaction_hash, 32).ok_or_else(mismatch)?;
    let payer = canonical(caller, 20).ok_or_else(mismatch)?;
    let wire = canonical(signed, MAX_BYTES).ok_or_else(mismatch)?;
    if template.first() != Some(&2)
        || wire.first() != Some(&2)
        || hash.len() != 32
        || payer.len() != 20
    {
        return Err(mismatch());
    }
    let (root, tail) = node(&template[1..]).map_err(|_| mismatch())?;
    let fields = children(root, 9).map_err(|_| mismatch())?;
    if !tail.is_empty() || fields.len() != 9 {
        return Err(mismatch());
    }
    let chain = u64_integer(fields[0]).map_err(|_| mismatch())?;
    let (user, signing) = authenticate_evm_user_payload(
        chain,
        B256::from_slice(&hash),
        Address::from_slice(&payer),
        &wire,
        MAX_BYTES,
    )
    .map_err(|_| mismatch())?;
    let env = user.environment();
    if signing != template
        || !matches!(env.transact_to, TxKind::Call(_))
        || !env.value.is_zero()
        || !env.access_list.is_empty()
        || env.data.len() > 128 * 1024
    {
        return Err(mismatch());
    }
    Ok(())
}

fn authenticate_bound_call(
    tx: &xone_execution_plan::Transaction,
    fees: &xone_execution_preparation::evm_rpc::BaseSplitFees,
    expected_hash: &str,
    signed: &str,
    chain_id: u64,
    abi_words: usize,
) -> Result<AuthenticatedCall> {
    const MAX_BYTES: usize = 512;
    let wire = canonical(signed, MAX_BYTES).ok_or_else(invalid)?;
    let hash = canonical(expected_hash, 32).ok_or_else(invalid)?;
    let caller = canonical(&tx.from, 20).ok_or_else(invalid)?;
    let to = canonical(&tx.to, 20).ok_or_else(invalid)?;
    if tx.chain_key != format!("evm:{chain_id}")
        || tx.value != xone_domain::Amount::zero()
        || wire.first() != Some(&2)
        || hash.len() != 32
        || caller.len() != 20
        || to.len() != 20
    {
        return Err(invalid());
    }
    let (user, signing) = authenticate_evm_user_payload(
        chain_id,
        B256::from_slice(&hash),
        Address::from_slice(&caller),
        &wire,
        MAX_BYTES,
    )?;
    let env = user.environment();
    if env.transact_to != TxKind::Call(Address::from_slice(&to))
        || !env.access_list.is_empty()
        || !env.value.is_zero()
        || env.data.len() != 4 + abi_words * 32
        || tx.data != format!("0x{}", hex::encode(&env.data))
        || env.gas_limit != fees.gas_limit
        || env.gas_price.to_be_bytes::<32>() != fees.max_fee_per_gas.to_be_bytes()?
        || env.gas_priority_fee.map(|p| p.to_be_bytes::<32>())
            != Some(fees.max_priority_fee_per_gas.to_be_bytes()?)
    {
        return Err(invalid());
    }
    Ok(AuthenticatedCall {
        wire,
        signing: format!("0x{}", hex::encode(signing)),
        nonce: env.nonce.ok_or_else(invalid)?,
    })
}

pub fn authenticate_evm_user(
    chain_id: u64,
    expected_hash: B256,
    expected_caller: Address,
    wire: &[u8],
    max_bytes: usize,
) -> Result<AuthenticatedUser> {
    authenticate_evm_user_payload(chain_id, expected_hash, expected_caller, wire, max_bytes)
        .map(|(user, _)| user)
}

// Return the exact bytes used for signature recovery so a bound call never
// needs to parse the envelope again to verify the rebuilt signing payload.
fn authenticate_evm_user_payload(
    chain_id: u64,
    expected_hash: B256,
    expected_caller: Address,
    wire: &[u8],
    max_bytes: usize,
) -> Result<(AuthenticatedUser, Vec<u8>)> {
    if chain_id == 0 {
        return Err(err("OP_USER_SIGNATURE_CHAIN"));
    }
    if wire.is_empty() || wire.len() > max_bytes || wire.len() > MAX_WIRE_BYTES {
        return Err(err("OP_USER_WIRE_BUDGET"));
    }
    if keccak256(wire) != expected_hash {
        return Err(err("OP_USER_TRANSACTION_HASH"));
    }
    let (kind, payload) = match wire[0] {
        1 | 2 => (wire[0], &wire[1..]),
        0xc0..=0xff => (0, wire),
        _ => return Err(err("OP_USER_TYPE_UNSUPPORTED")),
    };
    let (root, tail) = node(payload)?;
    let fields = children(root, 12)?;
    let (sig, nonce, price, priority, gas, to, value, data, access) = match kind {
        0 if fields.len() == 9 => (6, 0, 1, None, 2, 3, 4, 5, None),
        1 if fields.len() == 11 => (8, 1, 2, None, 3, 4, 5, 6, Some(7)),
        2 if fields.len() == 12 => (9, 1, 3, Some(2), 4, 5, 6, 7, Some(8)),
        _ => return Err(invalid()),
    };
    if !tail.is_empty() {
        return Err(invalid());
    }
    let mut unsigned = fields[..sig]
        .iter()
        .flat_map(|n| n.encoded.iter().copied())
        .collect::<Vec<_>>();
    let parity = if kind == 0 {
        let v = u64_integer(fields[sig])?;
        let protected = chain_id
            .checked_mul(2)
            .and_then(|id| id.checked_add(35))
            .ok_or_else(|| err("OP_USER_SIGNATURE_CHAIN"))?;
        if v.checked_sub(protected).is_none_or(|parity| parity > 1) {
            return Err(err("OP_USER_SIGNATURE_CHAIN"));
        }
        unsigned.extend(rlp_chain_id(chain_id));
        unsigned.extend([0x80, 0x80]);
        (v - protected) as u8
    } else {
        if u64_integer(fields[0])? != chain_id {
            return Err(err("OP_USER_SIGNATURE_CHAIN"));
        }
        let v = u64_integer(fields[sig])?;
        if v > 1 {
            return Err(err("OP_USER_SIGNATURE_PARITY"));
        }
        v as u8
    };
    let mut signing = rlp_list(&unsigned);
    if kind != 0 {
        signing.insert(0, kind);
    }
    let r = integer(fields[sig + 1])?;
    let s = integer(fields[sig + 2])?;
    let half_order = U256::from_be_slice(
        &hex::decode("7fffffffffffffffffffffffffffffff5d576e7357a4501ddfe92f46681b20a0").unwrap(),
    );
    if r.is_zero() || s.is_zero() || s > half_order {
        return Err(err("OP_USER_SIGNATURE"));
    }
    let mut signature = [0; 64];
    signature[..32].copy_from_slice(&r.to_be_bytes::<32>());
    signature[32..].copy_from_slice(&s.to_be_bytes::<32>());
    let recovered = revm::precompile::secp256k1::ecrecover(
        &B512::from(signature),
        parity,
        &keccak256(&signing),
    )
    .map_err(|_| err("OP_USER_SIGNATURE"))?;
    let caller = Address::from_slice(&recovered[12..]);
    if caller != expected_caller {
        return Err(err("OP_USER_CALLER"));
    }
    let nonce = u64_integer(fields[nonce])?;
    let gas_limit = u64_integer(fields[gas])?;
    let gas_price = integer(fields[price])?;
    let gas_priority_fee = priority.map(|i| integer(fields[i])).transpose()?;
    let target = bytes(fields[to])?;
    if nonce == u64::MAX
        || gas_limit < 21000
        || gas_priority_fee.is_some_and(|tip| tip > gas_price)
        || !matches!(target.len(), 0 | 20)
    {
        return Err(err("OP_USER_TRANSACTION_CONTEXT"));
    }
    let env = TxEnv {
        caller,
        gas_limit,
        gas_price,
        gas_priority_fee,
        transact_to: if target.is_empty() {
            TxKind::Create
        } else {
            TxKind::Call(Address::from_slice(target))
        },
        value: integer(fields[value])?,
        data: Bytes::copy_from_slice(bytes(fields[data])?),
        nonce: Some(nonce),
        chain_id: Some(chain_id),
        access_list: access
            .map(|i| access_list(fields[i]))
            .transpose()?
            .unwrap_or_default(),
        ..Default::default()
    };
    Ok((
        AuthenticatedUser {
            env,
            transaction_hash: expected_hash,
            transaction_type: kind,
        },
        signing,
    ))
}
