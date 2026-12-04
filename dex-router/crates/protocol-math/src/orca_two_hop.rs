//! Amounts and vault updates for the pinned Whirlpool two_hop_swap_v2.
use crate::{orca, Swap};
use xone_domain::{
    err, orca::OrcaWhirlpoolState, spl_token_2022::TransferFee, Amount, Pool, Result,
};

#[derive(Debug)]
pub struct TwoHopSwap {
    pub first: Swap,
    pub second: Swap,
    /// Total atoms debited from the first pool's vault and sent to the second.
    pub intermediate_gross: u64,
    /// Withheld once, by the second pool's input vault.
    pub intermediate_fee: u64,
}

/// Check the amount-independent requirements of the native instruction.
pub fn validate_pair(first: (&Pool, bool), second: (&Pool, bool)) -> Result<()> {
    Pair::new(first, second).map(|_| ())
}

/// Quotes the original vault-to-vault instruction. Each hop is required to
/// consume its complete input, as in the router's other atomic swap paths.
pub fn quote_exact_in(
    first: (&Pool, bool),
    second: (&Pool, bool),
    input: &Amount,
) -> Result<TwoHopSwap> {
    let pair = Pair::new(first, second)?;
    let first_quote = orca::quote_exact_in(first.0, input, first.1)?;
    let gross = pair.vault_output(&first_quote.next_pool)?;
    let second_quote = orca::quote_exact_in(second.0, &amount(gross), second.1)?;
    if &first_quote.consumed_in != input || second_quote.consumed_in != amount(gross) {
        return Err(err("ORCA_TWO_HOP_PARTIAL_FILL"));
    }
    pair.settle(first_quote, second_quote, gross)
}

pub fn quote_exact_out(
    first: (&Pool, bool),
    second: (&Pool, bool),
    output: &Amount,
) -> Result<TwoHopSwap> {
    let pair = Pair::new(first, second)?;
    let second_quote = orca::quote_exact_out(second.0, output, second.1)?;
    let gross = u64::try_from(&second_quote.consumed_in.0).map_err(|_| err("ORCA_U64_AMOUNT"))?;
    // The second quote includes the intermediate mint's transfer fee. The
    // original program asks pool one to deliver that transfer's net amount.
    let first_quote = orca::quote_exact_out(first.0, &amount(gross - pair.fee(gross)), first.1)?;
    pair.settle(first_quote, second_quote, gross)
}

struct Pair<'a> {
    first: &'a OrcaWhirlpoolState,
    first_input_is_a: bool,
    second: &'a OrcaWhirlpoolState,
    second_input_is_a: bool,
    transfer_fee: Option<TransferFee>,
}

impl<'a> Pair<'a> {
    fn new((one, one_a): (&'a Pool, bool), (two, two_a): (&'a Pool, bool)) -> Result<Self> {
        let (sell, intermediate) = tokens(one, one_a);
        let (second_input, buy) = tokens(two, two_a);
        if one.pool_id == two.pool_id || intermediate != second_input || sell == buy {
            return Err(err("ORCA_TWO_HOP_TOKEN_CONTINUITY"));
        }
        let first = state(one)?;
        let second = state(two)?;
        let bank = |s: &OrcaWhirlpoolState| (s.bank_slot, s.bank_epoch, s.bank_unix_timestamp);
        if one.chain_key != two.chain_key
            || bank(first) != bank(second)
            || first.program_id != second.program_id
            || first.programdata != second.programdata
            || first.deployed_slot != second.deployed_slot
            || first.program_code_sha256 != second.program_code_sha256
            || first.token_program_code_sha256 != second.token_program_code_sha256
        {
            return Err(err("ORCA_TWO_HOP_BANK_MISMATCH"));
        }
        if let (Some(a), Some(b)) = (&first.token_2022, &second.token_2022) {
            if a.programdata != b.programdata
                || a.deployed_slot != b.deployed_slot
                || a.program_code_sha256 != b.program_code_sha256
            {
                return Err(err("ORCA_TWO_HOP_BANK_MISMATCH"));
            }
        }
        if !xone_domain::unavailable_pool_reasons([one, two])?.is_empty() {
            return Err(err("ORCA_TWO_HOP_POOL_UNAVAILABLE"));
        }
        let output_asset = asset(first, !one_a);
        let input_asset = asset(second, two_a);
        if decimals(first, !one_a) != decimals(second, two_a)
            || output_asset.map(|a| &a.mint_data) != input_asset.map(|a| &a.mint_data)
        {
            return Err(err("ORCA_TWO_HOP_INTERMEDIATE_MINT_MISMATCH"));
        }
        let transfer_fee = output_asset
            .map(|a| a.transfer_fee(first.bank_epoch))
            .transpose()?;
        Ok(Self {
            first,
            first_input_is_a: one_a,
            second,
            second_input_is_a: two_a,
            transfer_fee,
        })
    }

    fn fee(&self, gross: u64) -> u64 {
        self.transfer_fee.map_or(0, |fee| fee.fee(gross))
    }

    fn vault_output(&self, after: &Pool) -> Result<u64> {
        let output_is_a = !self.first_input_is_a;
        vault(self.first, output_is_a)
            .checked_sub(vault(state(after)?, output_is_a))
            .ok_or_else(|| err("ORCA_TWO_HOP_VAULT_AMOUNT"))
    }

    fn settle(&self, first: Swap, second: Swap, gross: u64) -> Result<TwoHopSwap> {
        let fee = self.fee(gross);
        let net = gross - fee;
        let first_after = state(&first.next_pool)?;
        let second_after = state(&second.next_pool)?;
        let credit = vault(second_after, self.second_input_is_a)
            .checked_sub(vault(self.second, self.second_input_is_a));
        if self.vault_output(&first.next_pool)? != gross
            || first.amount_out != amount(net)
            || second.consumed_in != amount(gross)
            || credit != Some(net)
            || withheld_delta(self.first, first_after, !self.first_input_is_a)? != Some(0)
            || withheld_delta(self.second, second_after, self.second_input_is_a)? != Some(fee)
        {
            return Err(err("ORCA_TWO_HOP_INTERMEDIATE_AMOUNT_MISMATCH"));
        }
        Ok(TwoHopSwap {
            first,
            second,
            intermediate_gross: gross,
            intermediate_fee: fee,
        })
    }
}

fn amount(atoms: u64) -> Amount {
    Amount(atoms.into())
}

fn tokens(pool: &Pool, input_is_a: bool) -> (&str, &str) {
    if input_is_a {
        (&pool.token0, &pool.token1)
    } else {
        (&pool.token1, &pool.token0)
    }
}

fn state(pool: &Pool) -> Result<&OrcaWhirlpoolState> {
    pool.orca_whirlpool
        .as_ref()
        .ok_or_else(|| err("ORCA_STATE_REQUIRED"))
}

fn decimals(s: &OrcaWhirlpoolState, a: bool) -> u32 {
    if a {
        s.mint0_decimals
    } else {
        s.mint1_decimals
    }
}

fn vault(s: &OrcaWhirlpoolState, a: bool) -> u64 {
    if a {
        s.raw_vault0
    } else {
        s.raw_vault1
    }
}

fn asset(
    s: &OrcaWhirlpoolState,
    a: bool,
) -> Option<&xone_domain::orca_token_2022::OrcaToken2022Asset> {
    s.token_2022.as_ref().and_then(|tokens| {
        if a {
            tokens.token0.as_ref()
        } else {
            tokens.token1.as_ref()
        }
    })
}

fn withheld_delta(
    before: &OrcaWhirlpoolState,
    after: &OrcaWhirlpoolState,
    a: bool,
) -> Result<Option<u64>> {
    match (asset(before, a), asset(after, a)) {
        (Some(before), Some(after)) => {
            Ok(after.withheld_fee()?.checked_sub(before.withheld_fee()?))
        }
        (None, None) => Ok(Some(0)),
        _ => Ok(None),
    }
}
