use crate::transaction_signatures::{self, SignatureError};
use serde_json::Value;
use solana_message::{
    compiled_instruction::CompiledInstruction, v0, v1, Address, Hash, MessageHeader,
    VersionedMessage,
};
use solana_signature::Signature;
use xone_domain::{err, Result};

pub(crate) fn verify(transaction: &Value) -> Result<()> {
    let invalid_message = || err("HISTORY_TRANSACTION_SIGNED_MESSAGE");
    let body = &transaction["transaction"];
    let message =
        decode(&body["message"], transaction.get("version")).ok_or_else(invalid_message)?;
    let signatures = body["signatures"].as_array().ok_or_else(invalid_message)?;
    transaction_signatures::verify(
        &message,
        signatures
            .iter()
            .map(|value| decode_base58(value).map(Signature::from)),
    )
    .map_err(|error| match error {
        SignatureError::Message => invalid_message(),
        SignatureError::Signature => err("HISTORY_TRANSACTION_SIGNATURE_INVALID"),
    })
}

fn decode(message: &Value, version: Option<&Value>) -> Option<VersionedMessage> {
    let header = &message["header"];
    let header = MessageHeader {
        num_required_signatures: byte(&header["numRequiredSignatures"])?,
        num_readonly_signed_accounts: byte(&header["numReadonlySignedAccounts"])?,
        num_readonly_unsigned_accounts: byte(&header["numReadonlyUnsignedAccounts"])?,
    };
    let account_keys = message["accountKeys"]
        .as_array()?
        .iter()
        .map(|key| decode_base58(key).map(Address::new_from_array))
        .collect::<Option<Vec<_>>>()?;
    let blockhash = Hash::new_from_array(decode_base58(&message["recentBlockhash"])?);
    let instructions = message["instructions"]
        .as_array()?
        .iter()
        .map(instruction)
        .collect::<Option<Vec<_>>>()?;
    match version {
        Some(version) if version.as_u64() == Some(1) => Some(VersionedMessage::V1(v1::Message {
            header,
            config: config(&message["transactionConfig"])?,
            lifetime_specifier: blockhash,
            account_keys,
            instructions,
        })),
        Some(version) if version.as_u64() == Some(0) => {
            let address_table_lookups = message["addressTableLookups"]
                .as_array()?
                .iter()
                .map(|lookup| {
                    Some(v0::MessageAddressTableLookup {
                        account_key: Address::new_from_array(decode_base58(&lookup["accountKey"])?),
                        writable_indexes: bytes(&lookup["writableIndexes"])?,
                        readonly_indexes: bytes(&lookup["readonlyIndexes"])?,
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            Some(VersionedMessage::V0(v0::Message {
                header,
                account_keys,
                recent_blockhash: blockhash,
                instructions,
                address_table_lookups,
            }))
        }
        _ if version.is_none_or(|version| version == "legacy") => {
            if header.num_required_signatures & 0x80 != 0 {
                return None;
            }
            Some(VersionedMessage::Legacy(solana_message::Message {
                header,
                account_keys,
                recent_blockhash: blockhash,
                instructions,
            }))
        }
        _ => None,
    }
}

pub(crate) fn config(value: &Value) -> Option<v1::TransactionConfig> {
    let mut config = v1::TransactionConfig::default();
    for (key, value) in value.as_object()? {
        match key.as_str() {
            "priorityFee" => config.priority_fee = optional(value, Value::as_u64)?,
            "computeUnitLimit" => config.compute_unit_limit = optional(value, u32_value)?,
            "loadedAccountsDataSizeLimit" => {
                config.loaded_accounts_data_size_limit = optional(value, u32_value)?
            }
            "heapSize" => config.heap_size = optional(value, u32_value)?,
            _ => return None,
        }
    }
    Some(config)
}

fn instruction(instruction: &Value) -> Option<CompiledInstruction> {
    let data = instruction["data"].as_str()?;
    // No single signed instruction can take more than the largest native
    // transaction. A generous base58 length ceiling bounds the conversion.
    if data.len() > v1::MAX_TRANSACTION_SIZE * 2 {
        return None;
    }
    Some(CompiledInstruction {
        program_id_index: byte(&instruction["programIdIndex"])?,
        accounts: bytes(&instruction["accounts"])?,
        data: bs58::decode(data).into_vec().ok()?,
    })
}

fn optional<T>(value: &Value, parse: impl Fn(&Value) -> Option<T>) -> Option<Option<T>> {
    if value.is_null() {
        return Some(None);
    }
    parse(value).map(Some)
}

fn u32_value(value: &Value) -> Option<u32> {
    value.as_u64()?.try_into().ok()
}

fn byte(value: &Value) -> Option<u8> {
    value.as_u64()?.try_into().ok()
}

fn bytes(values: &Value) -> Option<Vec<u8>> {
    values.as_array()?.iter().map(byte).collect()
}

fn decode_base58<const N: usize>(value: &Value) -> Option<[u8; N]> {
    let mut bytes = [0; N];
    let decoded = bs58::decode(value.as_str()?).onto(&mut bytes[..]).ok()?;
    (decoded == N).then_some(bytes)
}
