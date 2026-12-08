use sha2::{Digest, Sha256};

pub struct InnerInstruction<'a> {
    pub program_index: u8,
    pub accounts: &'a [u8],
    pub data: &'a [u8],
    pub stack_height: Option<u32>,
}

pub struct InnerGroup<'a> {
    pub index: u8,
    pub instructions: Vec<InnerInstruction<'a>>,
}

pub struct TokenBalance<'a> {
    pub account_index: u8,
    pub mint: &'a [u8],
    pub owner: &'a [u8],
    pub program: &'a [u8],
    pub decimals: u8,
    pub amount: &'a [u8],
}

pub struct ReceiptDetails<'a> {
    pub inner: Option<&'a [InnerGroup<'a>]>,
    pub logs: Option<&'a [&'a [u8]]>,
    pub token_balances: [&'a [TokenBalance<'a>]; 2],
    pub loaded_addresses: [&'a [[u8; 32]]; 2],
    pub return_data: Option<([u8; 32], &'a [u8])>,
}

fn count(digest: &mut Sha256, len: usize) {
    digest.update((len as u64).to_be_bytes());
}

fn bytes(digest: &mut Sha256, value: &[u8]) {
    count(digest, value.len());
    digest.update(value);
}

impl ReceiptDetails<'_> {
    /// Encode recorded metadata in ledger order. The two token and address
    /// lists are respectively pre/post and writable/readonly.
    pub fn digest(&self) -> [u8; 32] {
        let mut digest = Sha256::new();
        digest.update(b"xone/solana/native-receipt-details-v1\0");
        digest.update([u8::from(self.inner.is_some())]);
        if let Some(groups) = self.inner {
            count(&mut digest, groups.len());
            for group in groups {
                digest.update([group.index]);
                count(&mut digest, group.instructions.len());
                for instruction in &group.instructions {
                    digest.update([instruction.program_index]);
                    bytes(&mut digest, instruction.accounts);
                    bytes(&mut digest, instruction.data);
                    digest.update([u8::from(instruction.stack_height.is_some())]);
                    if let Some(height) = instruction.stack_height {
                        digest.update(height.to_be_bytes());
                    }
                }
            }
        }
        digest.update([u8::from(self.logs.is_some())]);
        if let Some(logs) = self.logs {
            count(&mut digest, logs.len());
            for line in logs {
                bytes(&mut digest, line);
            }
        }
        for balances in self.token_balances {
            count(&mut digest, balances.len());
            for balance in balances {
                digest.update([balance.account_index]);
                for field in [balance.mint, balance.owner, balance.program] {
                    bytes(&mut digest, field);
                }
                digest.update([balance.decimals]);
                bytes(&mut digest, balance.amount);
            }
        }
        for addresses in self.loaded_addresses {
            count(&mut digest, addresses.len());
            for address in addresses {
                digest.update(address);
            }
        }
        digest.update([u8::from(self.return_data.is_some())]);
        if let Some((program, data)) = self.return_data {
            digest.update(program);
            bytes(&mut digest, data);
        }
        digest.finalize().into()
    }
}
