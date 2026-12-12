//! One compute price per atomic message. The RPC total already includes the
//! priority fee; never add it a second time to the payer's funding requirement.
use super::*;

#[derive(Clone, Copy)]
pub(super) struct SwapBudget {
    limit: u32,
    price: u64,
}

impl SwapBudget {
    pub(super) fn new(price: u64, concentrated: bool, legs: usize) -> Result<Self> {
        if price > u64::MAX / u64::from(orca::COMPUTE_LIMIT) || legs == 0 {
            return Err(err("PREPARATION_COMPUTE_BUDGET_INVALID"));
        }
        let limit = if concentrated {
            orca::COMPUTE_LIMIT
        } else if price == 0 {
            0
        } else {
            // Explicitly retain the standard 200k CU per CPMM swap.
            u32::try_from(legs)
                .map_err(|_| bad())?
                .saturating_mul(200_000)
                .min(orca::COMPUTE_LIMIT)
        };
        Ok(Self { limit, price })
    }

    pub(super) fn priced(self) -> bool {
        self.price != 0
    }

    pub(super) fn prefix(self) -> Vec<Instruction> {
        let ix = |tag: u8, value: &[u8]| Instruction {
            program_id: orca::COMPUTE_BUDGET.into(),
            accounts: Vec::new(),
            data_base64: STANDARD.encode([&[tag][..], value].concat()),
        };
        let mut prefix = Vec::new();
        if self.limit != 0 {
            prefix.push(ix(2, &self.limit.to_le_bytes()));
        }
        if self.priced() {
            prefix.push(ix(3, &self.price.to_le_bytes()));
        }
        prefix
    }

    /// Reject just this candidate if the budget prefix takes the swap
    /// over a legacy packet limit. Never ask the RPC to price invalid wire.
    pub(super) fn compile(
        payer: &str,
        blockhash: &str,
        instructions: &[Instruction],
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        if instructions.len() > xone_execution_plan::solana_unsigned::MAX_INSTRUCTIONS {
            return Err(err("PREPARATION_TRANSACTION_TOO_LARGE"));
        }
        let message = compile_message_many(payer, blockhash, instructions)?;
        let wire = unsigned_packet(&message)?;
        Ok((message, wire))
    }

    pub(super) fn check_program(self, bank: &BTreeMap<String, Option<Account>>) -> Result<()> {
        if self.limit != 0 {
            verify_program(bank)?;
        }
        Ok(())
    }

    pub(super) fn disclose(self, result: &mut Value) -> Result<()> {
        if self.limit != 0 {
            result["computeUnitLimit"] = self.limit.into();
        }
        if self.priced() {
            let priority = (u64::from(self.limit) * self.price).div_ceil(1_000_000);
            let total = result["feeLamports"]
                .as_str()
                .and_then(|n| n.parse::<u64>().ok());
            if total.is_none_or(|fee| fee < priority) {
                return Err(err("PREPARATION_NATIVE_COST_MISMATCH"));
            }
            result["computeUnitPriceMicroLamports"] = self.price.to_string().into();
            result["priorityFeeLamports"] = priority.to_string().into();
        }
        Ok(())
    }
}

pub(super) fn verify_program(bank: &BTreeMap<String, Option<Account>>) -> Result<()> {
    let budget = get(bank, orca::COMPUTE_BUDGET)?;
    if !budget.executable
        || budget.owner != "NativeLoader1111111111111111111111111111111"
        || budget.data != b"compute_budget_program"
    {
        return Err(err("PREPARATION_PROGRAM_CHANGED"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_price_binds_the_message_limit_and_rounds_once() {
        assert!(SwapBudget::new(0, false, 1).unwrap().prefix().is_empty());
        assert!(SwapBudget::new(u64::MAX / 1_400_000 + 1, false, 1).is_err());
        let budget = SwapBudget::new(7, false, 2).unwrap();
        let instructions = budget.prefix();
        assert_eq!(instructions.len(), 2);
        assert!(instructions
            .iter()
            .all(|ix| ix.accounts.is_empty() && ix.program_id == orca::COMPUTE_BUDGET));
        assert_eq!(
            STANDARD.decode(&instructions[0].data_base64).unwrap(),
            [2, 128, 26, 6, 0]
        );
        assert_eq!(
            STANDARD.decode(&instructions[1].data_base64).unwrap(),
            [3, 7, 0, 0, 0, 0, 0, 0, 0]
        );
        let mut result = json!({"feeLamports":"5003"});
        budget.disclose(&mut result).unwrap();
        assert_eq!(result["priorityFeeLamports"], "3");
        assert_eq!(result["feeLamports"], "5003");
        assert_eq!(result["computeUnitLimit"], 400_000);
        assert_eq!(result["computeUnitPriceMicroLamports"], "7");
        assert!(budget.disclose(&mut json!({"feeLamports":"2"})).is_err());
        let clmm = SwapBudget::new(7, true, 1).unwrap();
        clmm.disclose(&mut result).unwrap();
        assert_eq!(result["priorityFeeLamports"], "10");
        assert_eq!(result["computeUnitLimit"], 1_400_000);
    }
}
