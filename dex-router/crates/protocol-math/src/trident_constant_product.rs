//! Sushi Trident ConstantProductPool at b4f1e3bd. All amounts are BentoBox shares.
use num_bigint::BigUint;
use num_traits::{One, Zero};
use xone_domain::{err, Amount, Result};

const FEE_DENOMINATOR: u32 = 10_000;
const MAX_RESERVE: u128 = (1 << 112) - 1;
const MINIMUM_SHARE_BALANCE: u128 = 1_000;

/// Fee-free reserve price as token1 atoms per token0 atom before swap rounding.
pub fn spot_price(pool: &xone_domain::Pool) -> Result<(BigUint, BigUint)> {
    pool.validate()?;
    let state = pool
        .trident_constant_product
        .as_ref()
        .ok_or_else(|| err("TRIDENT_STATE_REQUIRED"))?;
    let [token0, token1] = &state.tokens;
    // Multiply the share reserve ratio by each vault's shares-to-atoms rate.
    let numerator = &token1.reserve_shares.0 * &token1.elastic.0 * &token0.base.0;
    let denominator = &token0.reserve_shares.0 * &token0.elastic.0 * &token1.base.0;
    Ok((numerator, denominator))
}

pub fn quote_pool(
    pool: &xone_domain::Pool,
    amount: &Amount,
    zero_for_one: bool,
    exact_out: bool,
) -> Result<crate::Swap> {
    quote_pool_with_settlement(pool, amount, zero_for_one, exact_out, Settlement::Wallet)
}

/// The input and output units of an ExactIn leg within a BentoBox route.
#[derive(Clone, Copy)]
pub enum Settlement {
    Wallet,
    Deposit,
    ShareTransfer,
    Withdraw,
}

pub fn quote_exact_in_leg(
    pool: &xone_domain::Pool,
    amount: &Amount,
    zero_for_one: bool,
    settlement: Settlement,
) -> Result<crate::Swap> {
    quote_pool_with_settlement(pool, amount, zero_for_one, false, settlement)
}

fn narrow(value: &Amount) -> Result<u128> {
    u128::try_from(&value.0).map_err(|_| vault_width())
}

fn pool_state(pool: &xone_domain::Pool) -> Result<(State, [BentoToken; 2], u64)> {
    pool.validate()?;
    let source = pool
        .trident_constant_product
        .as_ref()
        .ok_or_else(|| err("TRIDENT_STATE_REQUIRED"))?;
    let [a, b] = &source.tokens;
    let state = State {
        reserves: [narrow(&a.reserve_shares)?, narrow(&b.reserve_shares)?],
        balances: [narrow(&a.balance_shares)?, narrow(&b.balance_shares)?],
        fee: source.fee,
        block_timestamp_last: source.block_timestamp_last,
        price_cumulative_last: [
            a.price_cumulative_last.clone(),
            b.price_cumulative_last.clone(),
        ],
    };
    let vault = |token: &xone_domain::trident::BentoTokenState| -> Result<_> {
        Ok(BentoToken {
            elastic: narrow(&token.elastic)?,
            base: narrow(&token.base)?,
            liquid_balance: narrow(&token.liquid_balance)?,
        })
    };
    let vaults = [vault(a)?, vault(b)?];
    Ok((state, vaults, source.timestamp_ms / 1000))
}

pub fn required_hop_input(
    pool: &xone_domain::Pool,
    target: &Amount,
    zero_for_one: bool,
    settlement: Settlement,
) -> Result<Amount> {
    let (state, vaults, _) = pool_state(pool)?;
    let from = usize::from(!zero_for_one);
    let target = narrow(target)?;
    let target_shares = match settlement {
        Settlement::Wallet | Settlement::Withdraw => vaults[1 - from].to_shares(target, true)?,
        Settlement::Deposit | Settlement::ShareTransfer => target,
    };
    let shares = state.required_prefund(target_shares, zero_for_one)?;
    let input = match settlement {
        Settlement::Wallet | Settlement::Deposit => vaults[from].to_amount(shares, true)?,
        Settlement::Withdraw | Settlement::ShareTransfer => shares,
    };
    Ok(Amount(input.into()))
}

fn quote_pool_with_settlement(
    pool: &xone_domain::Pool,
    amount: &Amount,
    zero_for_one: bool,
    exact_out: bool,
    settlement: Settlement,
) -> Result<crate::Swap> {
    let (state, vaults, timestamp) = pool_state(pool)?;
    let amount = narrow(amount)?;
    let quote = if exact_out {
        state.quote_asset_exact_out(vaults, amount, zero_for_one, timestamp)?
    } else {
        state.quote_with_settlement(vaults, amount, zero_for_one, timestamp, settlement)?
    };
    let mut next_pool = pool.clone();
    let next = next_pool
        .trident_constant_product
        .as_mut()
        .ok_or_else(|| err("TRIDENT_STATE_REQUIRED"))?;
    let share_state = quote.shares.next_state;
    for (i, (token, vault)) in next.tokens.iter_mut().zip(quote.next_vaults).enumerate() {
        token.reserve_shares = Amount(share_state.reserves[i].into());
        token.balance_shares = Amount(share_state.balances[i].into());
        token.price_cumulative_last = share_state.price_cumulative_last[i].clone();
        token.elastic = Amount(vault.elastic.into());
        token.base = Amount(vault.base.into());
        token.liquid_balance = Amount(vault.liquid_balance.into());
    }
    next.block_timestamp_last = share_state.block_timestamp_last;
    next_pool.validate()?;
    Ok(crate::Swap {
        amount_out: Amount(quote.output.into()),
        consumed_in: Amount(quote.input.into()),
        remaining_in: Amount::zero(),
        next_pool,
    })
}

/// BentoBox 534471f9 vault accounting for one admitted standard token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BentoToken {
    pub elastic: u128,
    pub base: u128,
    pub liquid_balance: u128,
}

impl BentoToken {
    fn to_shares(self, amount: u128, round_up: bool) -> Result<u128> {
        if self.elastic == 0 {
            return Ok(amount);
        }
        mul_div(amount, self.base, self.elastic, round_up)
    }

    fn to_amount(self, shares: u128, round_up: bool) -> Result<u128> {
        if self.base == 0 {
            return Ok(shares);
        }
        mul_div(shares, self.elastic, self.base, round_up)
    }

    fn deposit(&mut self, amount: u128) -> Result<u128> {
        let shares = self.to_shares(amount, false)?;
        let base = self.base.checked_add(shares).ok_or_else(vault_width)?;
        if base < MINIMUM_SHARE_BALANCE || shares == 0 {
            return Err(err("TRIDENT_BENTO_ZERO_DEPOSIT"));
        }
        *self = Self {
            base,
            elastic: self.elastic.checked_add(amount).ok_or_else(vault_width)?,
            liquid_balance: self
                .liquid_balance
                .checked_add(amount)
                .ok_or_else(vault_width)?,
        };
        Ok(shares)
    }

    fn withdraw(&mut self, shares: u128) -> Result<u128> {
        let amount = self.to_amount(shares, false)?;
        let base = self.base.checked_sub(shares).ok_or_else(vault_width)?;
        if base != 0 && base < MINIMUM_SHARE_BALANCE {
            return Err(err("TRIDENT_BENTO_MINIMUM_SHARES"));
        }
        *self = Self {
            base,
            elastic: self.elastic.checked_sub(amount).ok_or_else(vault_width)?,
            liquid_balance: self
                .liquid_balance
                .checked_sub(amount)
                .ok_or_else(|| err("TRIDENT_BENTO_LIQUIDITY"))?,
        };
        Ok(amount)
    }
}

fn vault_width() -> xone_domain::Error {
    err("TRIDENT_BENTO_TOTAL_WIDTH")
}

fn mul_div(amount: u128, numerator: u128, denominator: u128, round_up: bool) -> Result<u128> {
    let product = BigUint::from(amount) * numerator;
    let quotient = &product / denominator;
    let remainder = round_up && !(&product % denominator).is_zero();
    u128::try_from(quotient + u8::from(remainder)).map_err(|_| vault_width())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetSwap {
    pub input: u128,
    pub output: u128,
    pub shares: ShareSwap,
    pub next_vaults: [BentoToken; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub reserves: [u128; 2],
    pub balances: [u128; 2],
    pub fee: u32,
    pub block_timestamp_last: u32,
    pub price_cumulative_last: [Amount; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ShareSwap {
    pub input: u128,
    pub output: u128,
    pub next_state: State,
}

impl State {
    /// Quotes a wallet deposit, pool swap, then withdrawal by shares.
    pub fn quote_asset_exact_in(
        &self,
        vaults: [BentoToken; 2],
        input: u128,
        zero_for_one: bool,
        timestamp: u64,
    ) -> Result<AssetSwap> {
        self.quote_with_settlement(vaults, input, zero_for_one, timestamp, Settlement::Wallet)
    }

    fn quote_with_settlement(
        &self,
        mut vaults: [BentoToken; 2],
        input: u128,
        zero_for_one: bool,
        timestamp: u64,
        settlement: Settlement,
    ) -> Result<AssetSwap> {
        for (vault, balance) in vaults.iter().zip(self.balances) {
            if vault.elastic == 0 || vault.base == 0 || balance > vault.base {
                return Err(err("TRIDENT_BENTO_BALANCE"));
            }
        }
        let from = usize::from(!zero_for_one);
        let input_shares = match settlement {
            Settlement::Wallet | Settlement::Deposit => vaults[from].deposit(input)?,
            Settlement::ShareTransfer | Settlement::Withdraw => input,
        };
        let shares = self.quote_exact_in(input_shares, zero_for_one, timestamp)?;
        let output = match settlement {
            Settlement::Wallet | Settlement::Withdraw => {
                vaults[1 - from].withdraw(shares.output)?
            }
            Settlement::Deposit | Settlement::ShareTransfer => shares.output,
        };
        if output == 0 {
            return Err(err("INSUFFICIENT_OUTPUT"));
        }
        Ok(AssetSwap {
            input,
            output,
            shares,
            next_vaults: vaults,
        })
    }

    /// Derives the smallest positive funded input and settles the actual wallet output.
    pub fn quote_asset_exact_out(
        &self,
        vaults: [BentoToken; 2],
        target: u128,
        zero_for_one: bool,
        timestamp: u64,
    ) -> Result<AssetSwap> {
        let from = usize::from(!zero_for_one);
        let target_shares = vaults[1 - from].to_shares(target, true)?;
        let shares = self.required_prefund(target_shares, zero_for_one)?;
        let input = vaults[from].to_amount(shares, true)?;
        let swap = self.quote_asset_exact_in(vaults, input, zero_for_one, timestamp)?;
        if swap.output < target {
            return Err(err("TRIDENT_ASSET_TARGET"));
        }
        Ok(swap)
    }

    fn check(&self) -> Result<()> {
        if self.fee > FEE_DENOMINATOR
            || self
                .reserves
                .iter()
                .any(|&reserve| reserve == 0 || reserve > MAX_RESERVE)
            || self
                .price_cumulative_last
                .iter()
                .any(|value| value.0.bits() > 256)
        {
            return Err(err("TRIDENT_SHARE_STATE"));
        }
        Ok(())
    }

    /// Quotes a prefunded swap with BentoBox share transfer on both sides.
    pub fn quote_exact_in(
        &self,
        input: u128,
        zero_for_one: bool,
        timestamp: u64,
    ) -> Result<ShareSwap> {
        self.check()?;
        if input == 0 {
            return Err(err("ZERO_INPUT"));
        }
        let from = usize::from(!zero_for_one);
        let to = 1 - from;
        let mut balances = self.balances;
        balances[from] = balances[from]
            .checked_add(input)
            .filter(|&balance| balance <= MAX_RESERVE)
            .ok_or_else(|| err("TRIDENT_RESERVE_WIDTH"))?;
        let received = balances[from]
            .checked_sub(self.reserves[from])
            .ok_or_else(|| err("TRIDENT_BENTO_BALANCE"))?;
        let adjusted = BigUint::from(received) * (FEE_DENOMINATOR - self.fee);
        let denominator = BigUint::from(self.reserves[from]) * FEE_DENOMINATOR + &adjusted;
        let output = u128::try_from(adjusted * self.reserves[to] / denominator)
            .map_err(|_| err("TRIDENT_RESERVE_WIDTH"))?;
        if output == 0 {
            return Err(err("INSUFFICIENT_OUTPUT"));
        }
        balances[to] = balances[to]
            .checked_sub(output)
            .filter(|&balance| balance <= MAX_RESERVE)
            .ok_or_else(|| err("TRIDENT_BENTO_BALANCE"))?;
        let mut next_state = self.clone();
        next_state.reserves = balances;
        next_state.balances = balances;
        if self.block_timestamp_last != 0 {
            let timestamp = timestamp as u32;
            let elapsed = timestamp.wrapping_sub(self.block_timestamp_last);
            let modulus = BigUint::one() << 256usize;
            for (i, cumulative) in next_state.price_cumulative_last.iter_mut().enumerate() {
                let price = (BigUint::from(self.reserves[1 - i]) << 112usize) / self.reserves[i];
                cumulative.0 = (&cumulative.0 + price * elapsed) % &modulus;
            }
            next_state.block_timestamp_last = timestamp;
        }
        Ok(ShareSwap {
            input,
            output,
            next_state,
        })
    }

    /// Uses the native getAmountIn rounding, then replays the funded swap.
    /// The settled output can exceed the requested minimum in whole shares.
    pub fn quote_exact_out(
        &self,
        target: u128,
        zero_for_one: bool,
        timestamp: u64,
    ) -> Result<ShareSwap> {
        let input = self.required_shares(target, zero_for_one)?;
        let swap = self.quote_exact_in(input, zero_for_one, timestamp)?;
        if swap.output < target {
            return Err(err("TRIDENT_SHARE_TARGET"));
        }
        Ok(swap)
    }

    fn required_shares(&self, target: u128, zero_for_one: bool) -> Result<u128> {
        let (numerator, denominator) = self.input_fraction(target, zero_for_one)?;
        u128::try_from(numerator / denominator + BigUint::one())
            .map_err(|_| err("TRIDENT_RESERVE_WIDTH"))
    }

    fn required_prefund(&self, target: u128, zero_for_one: bool) -> Result<u128> {
        let (numerator, denominator) = self.input_fraction(target, zero_for_one)?;
        let from = usize::from(!zero_for_one);
        let prefunded = self.balances[from]
            .checked_sub(self.reserves[from])
            .ok_or_else(|| err("TRIDENT_BENTO_BALANCE"))?;
        // The pool includes preexisting excess shares in received input.
        let required = u128::try_from((numerator + &denominator - BigUint::one()) / denominator)
            .map_err(|_| err("TRIDENT_RESERVE_WIDTH"))?;
        Ok(required.saturating_sub(prefunded).max(1))
    }

    fn input_fraction(&self, target: u128, zero_for_one: bool) -> Result<(BigUint, BigUint)> {
        self.check()?;
        let from = usize::from(!zero_for_one);
        let to = 1 - from;
        if target == 0 || target >= self.reserves[to] || self.fee == FEE_DENOMINATOR {
            return Err(err("TRIDENT_SHARE_TARGET"));
        }
        let numerator = BigUint::from(self.reserves[from]) * target * FEE_DENOMINATOR;
        let denominator = BigUint::from(self.reserves[to] - target) * (FEE_DENOMINATOR - self.fee);
        Ok((numerator, denominator))
    }
}
