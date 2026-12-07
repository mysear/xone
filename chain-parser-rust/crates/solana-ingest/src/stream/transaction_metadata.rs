use super::{fields, hash_projection_bytes, varint, Fields, StreamLimits, Wire};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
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

fn lamport_balances(status: &Fields<'_>, field: u32) -> Result<Vec<u64>> {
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

impl ReceiptMetadata<'_> {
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
