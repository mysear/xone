use super::{fields, proto_error, transaction_config, Fields, StreamLimits};
use solana_message::{
    compiled_instruction::CompiledInstruction, v0, v1, Address, Hash, MessageHeader,
    VersionedMessage,
};
use solana_signature::Signature;
use xone_domain::{err, Result};

pub(super) fn decode(message: &Fields<'_>, limits: StreamLimits) -> Result<VersionedMessage> {
    message.allowed(&[1, 2, 3, 4, 5, 6, 7])?;
    let header = fields(message.bytes(1)?, limits)?;
    header.allowed(&[1, 2, 3])?;
    let header = MessageHeader {
        num_required_signatures: byte_field(&header, 1)?,
        num_readonly_signed_accounts: byte_field(&header, 2)?,
        num_readonly_unsigned_accounts: byte_field(&header, 3)?,
    };
    let account_keys = message
        .repeated(2)
        .map(|key| {
            key?.try_into()
                .map(Address::new_from_array)
                .map_err(|_| proto_error())
        })
        .collect::<Result<Vec<_>>>()?;
    let blockhash = Hash::new_from_array(message.bytes(3)?.try_into().map_err(|_| proto_error())?);
    let instructions = message
        .repeated(4)
        .map(|instruction| {
            let instruction = fields(instruction?, limits)?;
            instruction.allowed(&[1, 2, 3])?;
            Ok(CompiledInstruction {
                program_id_index: byte_field(&instruction, 1)?,
                accounts: instruction.optional_bytes(2)?.unwrap_or_default().to_vec(),
                data: instruction.optional_bytes(3)?.unwrap_or_default().to_vec(),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let versioned = message.boolean(5)?;
    let config = transaction_config(message, limits)?;
    if (!versioned || config.is_some()) && message.repeated(6).next().is_some() {
        return Err(err("STREAM_TRANSACTION_ACCOUNT_LAYOUT"));
    }
    if let Some([priority_fee, compute_unit_limit, loaded_accounts_data_size_limit, heap_size]) =
        config
    {
        if !versioned {
            return Err(proto_error());
        }
        // transaction_config has checked the widths of the three u32 fields.
        return Ok(VersionedMessage::V1(v1::Message {
            header,
            config: v1::TransactionConfig {
                priority_fee,
                compute_unit_limit: compute_unit_limit.map(|value| value as u32),
                loaded_accounts_data_size_limit: loaded_accounts_data_size_limit
                    .map(|value| value as u32),
                heap_size: heap_size.map(|value| value as u32),
            },
            lifetime_specifier: blockhash,
            account_keys,
            instructions,
        }));
    }
    if versioned {
        let address_table_lookups = message
            .repeated(6)
            .map(|lookup| {
                let lookup = fields(lookup?, limits)?;
                lookup.allowed(&[1, 2, 3])?;
                let account_key = lookup
                    .bytes(1)?
                    .try_into()
                    .map(Address::new_from_array)
                    .map_err(|_| err("STREAM_TRANSACTION_ACCOUNT_LAYOUT"))?;
                Ok(v0::MessageAddressTableLookup {
                    account_key,
                    writable_indexes: lookup.optional_bytes(2)?.unwrap_or_default().to_vec(),
                    readonly_indexes: lookup.optional_bytes(3)?.unwrap_or_default().to_vec(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        return Ok(VersionedMessage::V0(v0::Message {
            header,
            account_keys,
            recent_blockhash: blockhash,
            instructions,
            address_table_lookups,
        }));
    }
    if header.num_required_signatures & 0x80 != 0 {
        return Err(proto_error());
    }
    Ok(VersionedMessage::Legacy(solana_message::Message {
        header,
        account_keys,
        recent_blockhash: blockhash,
        instructions,
    }))
}

pub(super) fn verify_signatures(
    signed: &Fields<'_>,
    message: &VersionedMessage,
    primary: &[u8; 64],
) -> Result<()> {
    if signed.repeated(1).next().transpose()? != Some(primary.as_slice()) {
        return Err(err("STREAM_TRANSACTION_SIGNATURE_MISMATCH"));
    }
    let header = message.header();
    let required = usize::from(header.num_required_signatures);
    let keys = message.static_account_keys();
    if signed.repeated(1).count() != required
        || usize::from(header.num_readonly_signed_accounts) >= required
        || required + usize::from(header.num_readonly_unsigned_accounts) > keys.len()
    {
        return Err(proto_error());
    }
    let bytes = wincode::serialize(message).map_err(|_| proto_error())?;
    for (raw, key) in signed.repeated(1).zip(keys) {
        let raw: [u8; 64] = raw?.try_into().map_err(|_| proto_error())?;
        if !Signature::from(raw).verify(key.as_ref(), &bytes) {
            return Err(err("STREAM_TRANSACTION_SIGNATURE_INVALID"));
        }
    }
    Ok(())
}

fn byte_field(fields: &Fields<'_>, tag: u32) -> Result<u8> {
    fields.number(tag)?.try_into().map_err(|_| proto_error())
}
