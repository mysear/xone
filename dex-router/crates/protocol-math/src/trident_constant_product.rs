//! Sushi Trident ConstantProductPool at b4f1e3bd. All amounts are BentoBox shares.
use num_bigint::BigUint;
use num_traits::One;
use xone_domain::{err, Amount, Result};

const FEE_DENOMINATOR: u32 = 10_000;
const MAX_RESERVE: u128 = (1 << 112) - 1;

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
        self.check()?;
        let from = usize::from(!zero_for_one);
        let to = 1 - from;
        if target == 0 || target >= self.reserves[to] || self.fee == FEE_DENOMINATOR {
            return Err(err("TRIDENT_SHARE_TARGET"));
        }
        let numerator = BigUint::from(self.reserves[from]) * target * FEE_DENOMINATOR;
        let denominator = BigUint::from(self.reserves[to] - target) * (FEE_DENOMINATOR - self.fee);
        let input = u128::try_from(numerator / denominator + BigUint::one())
            .map_err(|_| err("TRIDENT_RESERVE_WIDTH"))?;
        let swap = self.quote_exact_in(input, zero_for_one, timestamp)?;
        if swap.output < target {
            return Err(err("TRIDENT_SHARE_TARGET"));
        }
        Ok(swap)
    }
}
