use super::{
    failed_before_execution, fields, hash_projection_bytes, project_transaction_failure, varint,
    AccountUpdate, Fields, Pubkey, StreamLimits, TransactionUpdate, Wire,
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use xone_bank_source::receipt as native;
use xone_domain::{err, Result};

struct TokenBalance<'a> {
    index: u64,
    mint: &'a [u8],
    owner: &'a [u8],
    program: &'a [u8],
    decimals: u64,
    amount: &'a [u8],
}

pub(super) struct ReceiptMetadata<'a> {
    lamports: [Vec<u64>; 2],
    tokens: [Vec<TokenBalance<'a>>; 2],
    logs: Vec<&'a [u8]>,
    return_data: Option<(&'a [u8], &'a [u8])>,
}

pub(super) fn decode<'a>(
    status: &Fields<'a>,
    accounts: usize,
    failed_before_execution: bool,
    limits: StreamLimits,
) -> Result<ReceiptMetadata<'a>> {
    let lamports = [lamport_balances(status, 3)?, lamport_balances(status, 4)?];
    if lamports.iter().any(|balances| balances.len() != accounts)
        && !(failed_before_execution && lamports.iter().all(Vec::is_empty))
    {
        return Err(err("STREAM_TRANSACTION_LAMPORT_BALANCES"));
    }
    let tokens = [
        token_balances(status, 7, accounts, limits)?,
        token_balances(status, 8, accounts, limits)?,
    ];
    let mut logs = Vec::new();
    for line in status.repeated(6) {
        let line = line?;
        std::str::from_utf8(line).map_err(|_| err("STREAM_TRANSACTION_LOG_MESSAGES"))?;
        logs.push(line);
    }
    if status.boolean(11)? && !logs.is_empty() {
        return Err(err("STREAM_TRANSACTION_LOG_MESSAGES"));
    }
    let raw_return_data = status.optional_bytes(14)?;
    if status.boolean(15)? && raw_return_data.is_some() {
        return Err(err("STREAM_TRANSACTION_RETURN_DATA"));
    }
    let return_data = raw_return_data
        .map(|raw| {
            let data = fields(raw, limits)?;
            let program = data.bytes(1)?;
            if program.len() != 32 {
                return Err(err("STREAM_TRANSACTION_RETURN_DATA"));
            }
            Ok((program, data.optional_bytes(2)?.unwrap_or_default()))
        })
        .transpose()?;
    Ok(ReceiptMetadata {
        lamports,
        tokens,
        logs,
        return_data,
    })
}

pub(super) fn lamport_balances(status: &Fields<'_>, field: u32) -> Result<Vec<u64>> {
    let mut balances = Vec::new();
    let mut push = |balance| {
        if balances.len() >= 256 {
            return Err(err("STREAM_TRANSACTION_LAMPORT_BALANCES"));
        }
        balances.push(balance);
        Ok(())
    };
    for (_, value) in status.0.iter().filter(|(number, _)| *number == field) {
        match value {
            Wire::Number(value) => push(*value)?,
            Wire::Bytes(mut packed) => {
                while !packed.is_empty() {
                    push(varint(&mut packed)?)?;
                }
            }
            Wire::Fixed => return Err(err("STREAM_TRANSACTION_LAMPORT_BALANCES")),
        }
    }
    Ok(balances)
}

fn token_balances<'a>(
    status: &Fields<'a>,
    field: u32,
    accounts: usize,
    limits: StreamLimits,
) -> Result<Vec<TokenBalance<'a>>> {
    let invalid = || err("STREAM_TRANSACTION_TOKEN_BALANCES");
    let mut indices = BTreeSet::new();
    status
        .repeated(field)
        .map(|balance| {
            let balance = fields(balance?, limits)?;
            let index = balance.number(1)?;
            if index >= accounts as u64 || !indices.insert(index) {
                return Err(invalid());
            }
            let mint = balance.bytes(2)?;
            let owner = balance.optional_bytes(4)?.unwrap_or_default();
            let program = balance.optional_bytes(5)?.unwrap_or_default();
            if !valid_pubkey(mint)
                || (!owner.is_empty() && !valid_pubkey(owner))
                || (!program.is_empty() && !valid_pubkey(program))
            {
                return Err(invalid());
            }
            let token_amount = fields(balance.bytes(3)?, limits)?;
            let decimals = token_amount.number(2)?;
            let amount = token_amount.bytes(3)?;
            if decimals > u64::from(u8::MAX)
                || amount.is_empty()
                || amount.len() > 20
                || amount.iter().any(|byte| !byte.is_ascii_digit())
                || (amount.len() > 1 && amount[0] == b'0')
                || !std::str::from_utf8(amount).is_ok_and(|raw| raw.parse::<u64>().is_ok())
            {
                return Err(invalid());
            }
            Ok(TokenBalance {
                index,
                mint,
                owner,
                program,
                decimals,
                amount,
            })
        })
        .collect()
}

fn valid_pubkey(raw: &[u8]) -> bool {
    raw.len() <= 44 && bs58::decode(raw).onto(&mut [0u8; 32]).ok() == Some(32)
}

/// Cross-check native account notifications after the whole Bank is assembled.
/// The manifest remains authoritative for writes without a transaction signature.
pub(super) fn verify_account_writes(
    versions: &BTreeMap<(Pubkey, u64), Arc<AccountUpdate>>,
    transactions: &BTreeMap<u64, TransactionUpdate>,
    limits: StreamLimits,
) -> Result<()> {
    let mut signed = BTreeMap::<&[u8; 64], Vec<&AccountUpdate>>::new();
    for update in versions.values() {
        if let Some(signature) = &update.txn_signature {
            signed.entry(signature).or_default().push(update);
        }
    }
    for tx in transactions.values() {
        if signed.is_empty() {
            return Ok(());
        }
        if let Some(writes) = signed.remove(&tx.signature) {
            verify_transaction_writes(tx, &writes, limits)?;
        }
    }
    if !signed.is_empty() {
        return Err(err("STREAM_ACCOUNT_WRITE_TRANSACTION_MISSING"));
    }
    Ok(())
}

fn verify_transaction_writes(
    tx: &TransactionUpdate,
    writes: &[&AccountUpdate],
    limits: StreamLimits,
) -> Result<()> {
    let signed = fields(&tx.transaction, limits)?;
    let message = fields(signed.bytes(2)?, limits)?;
    let status = fields(&tx.meta, limits)?;
    let header = fields(message.bytes(1)?, limits)?;
    let static_keys = message.repeated(2).count();
    let required = header.number(1)? as usize;
    let invalid = || err("STREAM_ACCOUNT_WRITE_NOT_WRITABLE");
    let writable_signed = required
        .checked_sub(header.number(2)? as usize)
        .ok_or_else(invalid)?;
    let writable_unsigned_end = static_keys
        .checked_sub(header.number(3)? as usize)
        .ok_or_else(invalid)?;
    let mut writable = BTreeMap::new();
    for (index, key) in message.repeated(2).enumerate() {
        if index < writable_signed || (required..writable_unsigned_end).contains(&index) {
            writable.insert(key?, index);
        }
    }
    let mut loaded_writable = 0;
    for (index, key) in status.repeated(12).enumerate() {
        writable.insert(key?, static_keys + index);
        loaded_writable += 1;
    }
    let post_lamports = lamport_balances(&status, 4)?;
    let accounts = static_keys + loaded_writable + status.repeated(13).count();
    if post_lamports.len() != accounts {
        // Older pre-execution failures may omit both balances. The signature
        // and writable key are still checked for fee-payer and nonce writes.
        let failure = project_transaction_failure(&status, limits)?;
        if !post_lamports.is_empty()
            || !lamport_balances(&status, 3)?.is_empty()
            || !failed_before_execution(failure.as_ref().map(|failure| &failure.error), &status)
        {
            return Err(err("STREAM_TRANSACTION_LAMPORT_BALANCES"));
        }
    }
    let post_tokens = token_balances(&status, 8, accounts, limits)?
        .into_iter()
        .map(|balance| (balance.index as usize, balance))
        .collect::<BTreeMap<_, _>>();
    for update in writes {
        let index = writable
            .remove(update.pubkey.as_slice())
            .ok_or_else(invalid)?;
        if post_lamports
            .get(index)
            .is_some_and(|balance| *balance != update.lamports)
        {
            return Err(err("STREAM_ACCOUNT_WRITE_LAMPORT_MISMATCH"));
        }
        if let Some(balance) = post_tokens.get(&index) {
            verify_post_token_balance(update, balance)?;
        }
    }
    Ok(())
}

fn verify_post_token_balance(update: &AccountUpdate, balance: &TokenBalance<'_>) -> Result<()> {
    let invalid = || err("STREAM_ACCOUNT_WRITE_TOKEN_MISMATCH");
    let program = bs58::encode(update.owner).into_string();
    if !matches!(
        program.as_str(),
        crate::rpc::TOKEN_PROGRAM | xone_domain::spl_token_2022::PROGRAM
    ) || (!balance.program.is_empty() && balance.program != program.as_bytes())
    {
        return Err(invalid());
    }
    let match_key = |text: &[u8], raw: &[u8]| {
        let mut decoded = [0; 32];
        bs58::decode(text).onto(&mut decoded).ok() == Some(decoded.len())
            && decoded.as_slice() == raw
    };
    let Some(data) = update.data.get(..72) else {
        return Err(invalid());
    };
    let amount = u64::from_le_bytes(data[64..72].try_into().expect("SPL account amount width"));
    if !match_key(balance.mint, &data[..32])
        || (!balance.owner.is_empty() && !match_key(balance.owner, &data[32..64]))
        || amount.to_string().as_bytes() != balance.amount
    {
        return Err(invalid());
    }
    Ok(())
}

impl ReceiptMetadata<'_> {
    pub(super) fn native_details(
        &self,
        status: &Fields<'_>,
        limits: StreamLimits,
    ) -> Result<[u8; 32]> {
        let invalid = || err("STREAM_NATIVE_RECEIPT_DETAILS_FORMAT");
        // The pinned status service never includes transaction rewards.
        if status.repeated(9).next().is_some() || status.boolean(15)? != self.return_data.is_none() {
            return Err(invalid());
        }
        let mut groups = Vec::new();
        for group in status.repeated(5) {
            let group = fields(group?, limits)?;
            let index = u8::try_from(group.number(1)?).map_err(|_| invalid())?;
            let instructions = group
                .repeated(2)
                .map(|instruction| {
                    let instruction = fields(instruction?, limits)?;
                    let program_index = u8::try_from(instruction.number(1)?).map_err(|_| invalid())?;
                    let stack_height = instruction.optional_number(4)?
                        .ok_or_else(invalid)
                        .and_then(|height| u32::try_from(height).map_err(|_| invalid()))?;
                    Ok(native::InnerInstruction {
                        program_index,
                        accounts: instruction.optional_bytes(2)?.unwrap_or_default(),
                        data: instruction.optional_bytes(3)?.unwrap_or_default(),
                        stack_height: Some(stack_height),
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            if instructions.is_empty() {
                return Err(invalid());
            }
            groups.push(native::InnerGroup { index, instructions });
        }
        let inner_none = status.boolean(10)?;
        if inner_none && !groups.is_empty() {
            return Err(invalid());
        }
        let mut tokens = [Vec::new(), Vec::new()];
        for (projected, balances) in tokens.iter_mut().zip(&self.tokens) {
            for balance in balances {
                if balance.owner.is_empty() || balance.program.is_empty() {
                    return Err(invalid());
                }
                projected.push(native::TokenBalance {
                    account_index: u8::try_from(balance.index).map_err(|_| invalid())?,
                    mint: balance.mint,
                    owner: balance.owner,
                    program: balance.program,
                    decimals: u8::try_from(balance.decimals).map_err(|_| invalid())?,
                    amount: balance.amount,
                });
            }
        }
        let address = |raw: &[u8]| <[u8; 32]>::try_from(raw).map_err(|_| invalid());
        let loaded_addresses = |field| {
            status.repeated(field).map(|raw| address(raw?)).collect::<Result<Vec<_>>>()
        };
        let writable = loaded_addresses(12)?;
        let readonly = loaded_addresses(13)?;
        Ok(native::ReceiptDetails {
            inner: (!inner_none).then_some(groups.as_slice()),
            logs: (!status.boolean(11)?).then_some(self.logs.as_slice()),
            token_balances: [&tokens[0], &tokens[1]],
            loaded_addresses: [&writable, &readonly],
            return_data: self.return_data
                .map(|(program, data)| -> Result<_> { Ok((address(program)?, data)) })
                .transpose()?,
        }.digest())
    }

    pub(super) fn update_digest(&self, digest: &mut Sha256) {
        for balances in &self.lamports {
            digest.update((balances.len() as u64).to_le_bytes());
            for balance in balances {
                digest.update(balance.to_le_bytes());
            }
        }
        for balances in &self.tokens {
            digest.update((balances.len() as u64).to_le_bytes());
            for balance in balances {
                digest.update(balance.index.to_le_bytes());
                for key in [balance.mint, balance.owner, balance.program] {
                    hash_projection_bytes(digest, key);
                }
                digest.update(balance.decimals.to_le_bytes());
                hash_projection_bytes(digest, balance.amount);
            }
        }
        digest.update((self.logs.len() as u64).to_le_bytes());
        for line in &self.logs {
            hash_projection_bytes(digest, line);
        }
        digest.update([u8::from(self.return_data.is_some())]);
        if let Some((program, data)) = self.return_data {
            hash_projection_bytes(digest, program);
            hash_projection_bytes(digest, data);
        }
    }
}
