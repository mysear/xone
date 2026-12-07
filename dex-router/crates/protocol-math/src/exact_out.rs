//! Independent exact-output target and original Router02 integer rounding.
//! Pair settlement uses the chosen output, never the maximum ExactIn output.
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};
use xone_domain::{err, v2_swap, Amount, Pool, Result};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExactOutSwap {
    pub amount_in: Amount,
    pub amount_out: Amount,
    pub next_pool: Pool,
}

/// Each admitted profile has an independent exact-output kernel and original-program oracle.
/// Execution preparation is advertised separately by the capability catalog.
pub fn supports_protocol(protocol: &str) -> bool {
    if crate::managed_v2_pool::supports_regular_exact_out(protocol)
        || crate::singleton::supports_exact_out(protocol)
        || crate::aerodrome::supports_exact_out(protocol)
        || xone_domain::protocols::curve_exact_out(protocol)
        || matches!(
            protocol,
            "pancake-infinity-bin"
                | "balancer-v2-stable2"
                | "balancer-v2-weighted2-equal"
                | "balancer-v2-weighted2-static"
                | "balancer-v2-weighted-multi"
                | "balancer-v2-managed-snapshot"
                | "balancer-v2-managed-fees"
                | "balancer-v2-composable-regular"
                | xone_domain::multi_asset::COMPOSABLE_V6_PROTOCOL
        )
    {
        return true;
    }
    if crate::orca::supports_profile(protocol)
        || crate::raydium_clmm::supports_profile(protocol)
        || crate::v3::supports_exact_out(protocol)
    {
        return true;
    }
    matches!(
        protocol,
        v2_swap::PROFILE
            | xone_domain::trident::PROFILE
            | "uniswap-v2"
            | "sushiswap-v2"
            | "pancake-v1"
            | "pancake-v2"
            | "aerodrome-slipstream"
            | xone_domain::raydium::PROFILE
            | xone_domain::raydium::LEGACY_PROFILE
            | xone_domain::pancake_bsc_lm::PROFILE
            | xone_domain::pancake_lm::PROFILE
            | xone_domain::slipstream_context::PROFILE
            | xone_domain::lfj::PROFILE
            | xone_domain::meteora::PROFILE
            | xone_domain::meteora_token2022::PROFILE
            | xone_domain::meteora::REWARDS_PROFILE
            | xone_domain::meteora::BITMAP_PROFILE
            | xone_domain::meteora::ORDERS_PROFILE
            | xone_domain::meteora::ONLY_Y_PROFILE
            | xone_domain::pump::PROFILE
            | xone_domain::pump::MIGRATION_PROFILE
            | xone_domain::pump_amm::PROFILE
            | xone_domain::pump_amm::BOOST_PROFILE
    )
}

pub fn supports_pair(pool: &Pool, token_in: &str, token_out: &str) -> bool {
    supports_protocol(&pool.protocol)
        && ((token_in != pool.pool_id && token_out != pool.pool_id)
            || (pool.protocol != "balancer-v2-composable-regular"
                && (!crate::managed_v2_pool::supports_regular_exact_out(&pool.protocol)
                    || crate::managed_v2_pool::supports_bpt_exact_out(&pool.protocol))))
}

/// Contextual profiles bind tx.origin to the explicitly admitted request caller.
pub fn quote_exact_out_for_origin(
    pool: &Pool,
    output: &Amount,
    zero: bool,
    origin: &str,
) -> Result<ExactOutSwap> {
    if pool.protocol == xone_domain::slipstream_context::PROFILE {
        let q = crate::slipstream_context::quote_exact_out(pool, output, zero, origin)?;
        if q.amount_out != *output || q.remaining_in != Amount::zero() {
            return Err(err("EXACT_OUT_TARGET_NOT_CONSERVED"));
        }
        return Ok(ExactOutSwap {
            amount_in: q.consumed_in,
            amount_out: q.amount_out,
            next_pool: q.next_pool,
        });
    }
    quote_exact_out(pool, output, zero)
}

/// Quotes a fixed output using the pool's admitted pricing model.
pub fn quote_exact_out(pool: &Pool, output: &Amount, zero: bool) -> Result<ExactOutSwap> {
    if pool.protocol == xone_domain::trident::PROFILE {
        let quote = crate::trident_constant_product::quote_pool(pool, output, zero, true)?;
        return Ok(ExactOutSwap {
            amount_in: quote.consumed_in,
            amount_out: quote.amount_out,
            next_pool: quote.next_pool,
        });
    }
    if matches!(
        pool.protocol.as_str(),
        "uniswap-v2" | "sushiswap-v2" | "pancake-v1" | "pancake-v2"
    ) {
        return v2_reserve_exact_out(pool, output, zero);
    }
    if crate::aerodrome::supports_exact_out(&pool.protocol) {
        pool.validate()?;
        if pool.token_behavior != "standard" {
            return Err(err("TOKEN_BEHAVIOR_UNSUPPORTED"));
        }
        let (reserve_in, reserve_out) = if zero {
            (&pool.reserve0.0, &pool.reserve1.0)
        } else {
            (&pool.reserve1.0, &pool.reserve0.0)
        };
        let (gross, next_in, next_out) = if crate::aerodrome::is_stable_profile(&pool.protocol) {
            let state = pool
                .stable
                .as_ref()
                .ok_or_else(|| err("STABLE_STATE_REQUIRED"))?;
            let decimals = if zero {
                [&state.rate0.0, &state.rate1.0]
            } else {
                [&state.rate1.0, &state.rate0.0]
            };
            crate::aerodrome::quote_stable_exact_out(
                [reserve_in, reserve_out],
                decimals,
                pool.fee_numerator,
                &output.0,
            )?
        } else {
            crate::aerodrome::quote_volatile_exact_out(
                reserve_in,
                reserve_out,
                pool.fee_numerator,
                &output.0,
            )?
        };
        let (next_in, next_out) = (Amount::checked(next_in)?, Amount::checked(next_out)?);
        let mut next_pool = pool.clone();
        (next_pool.reserve0, next_pool.reserve1) = if zero {
            (next_in, next_out)
        } else {
            (next_out, next_in)
        };
        return Ok(ExactOutSwap {
            amount_in: Amount::checked(gross)?,
            amount_out: output.clone(),
            next_pool,
        });
    }
    if pool.protocol == xone_domain::infinity_bin::PROFILE {
        let q = crate::infinity_bin_online::quote_exact_out(pool, output, zero)?;
        return Ok(ExactOutSwap {
            amount_in: q.consumed_in,
            amount_out: q.amount_out,
            next_pool: q.next_pool,
        });
    }
    if crate::singleton::supports_exact_out(&pool.protocol) {
        return crate::singleton::quote_exact_out(pool, output, zero);
    }
    if crate::orca::supports_profile(&pool.protocol) {
        let q = crate::orca::quote_exact_out(pool, output, zero)?;
        return Ok(ExactOutSwap {
            amount_in: q.consumed_in,
            amount_out: q.amount_out,
            next_pool: q.next_pool,
        });
    }
    if crate::raydium_clmm::supports_profile(&pool.protocol) {
        let q = crate::raydium_clmm::quote_exact_out(pool, output, zero)?;
        return Ok(ExactOutSwap {
            amount_in: q.consumed_in,
            amount_out: q.amount_out,
            next_pool: q.next_pool,
        });
    }
    if crate::v3::supports_exact_out(&pool.protocol) || pool.protocol == "aerodrome-slipstream" {
        // The static profile has both external fee modules disabled. Its curve
        // is quotable without the contextual Slipstream execution ledger.
        let q = crate::v3::quote_exact_out(pool, output, zero)?;
        return Ok(ExactOutSwap {
            amount_in: q.consumed_in,
            amount_out: q.amount_out,
            next_pool: q.next_pool,
        });
    }
    if matches!(
        pool.protocol.as_str(),
        "balancer-v2-stable2" | "curve-plain2-basic"
    ) {
        pool.validate()?;
        let s = pool
            .stable
            .as_ref()
            .ok_or_else(|| err("STABLE_STATE_REQUIRED"))?;
        let balances = [&pool.reserve0.0, &pool.reserve1.0];
        let rates = [&s.rate0.0, &s.rate1.0];
        let (input, next) = if pool.protocol == "curve-plain2-basic" {
            let (input, quote) = crate::curve_plain::quote_exact_out(
                balances,
                rates,
                &s.amplification.0,
                pool.fee_numerator,
                s.admin_fee,
                &output.0,
                zero,
            )?;
            (input, quote.next_balances)
        } else {
            let quote = crate::balancer_stable::quote_exact_out(
                balances,
                &s.amplification.0,
                rates,
                &BigUint::from(pool.fee_numerator),
                &output.0,
                zero,
            )?;
            (quote.amount_in, quote.next_balances)
        };
        let [reserve0, reserve1] = next;
        let mut next_pool = pool.clone();
        next_pool.reserve0 = Amount::checked(reserve0)?;
        next_pool.reserve1 = Amount::checked(reserve1)?;
        next_pool.validate()?;
        return Ok(ExactOutSwap {
            amount_in: Amount::checked(input)?,
            amount_out: output.clone(),
            next_pool,
        });
    }
    if matches!(
        pool.protocol.as_str(),
        "balancer-v2-weighted2-equal" | "balancer-v2-weighted2-static"
    ) {
        pool.validate()?;
        let s = pool
            .weighted
            .as_ref()
            .ok_or_else(|| err("WEIGHTED_STATE_REQUIRED"))?;
        let q = crate::balancer_weighted::quote_exact_out_weighted(
            [&pool.reserve0.0, &pool.reserve1.0],
            [&s.scaling0.0, &s.scaling1.0],
            [&s.weight0.0, &s.weight1.0],
            &BigUint::from(pool.fee_numerator),
            &output.0,
            zero,
        )?;
        let mut next_pool = pool.clone();
        next_pool.reserve0 = Amount::checked(q.next_balances[0].clone())?;
        next_pool.reserve1 = Amount::checked(q.next_balances[1].clone())?;
        next_pool.validate()?;
        return Ok(ExactOutSwap {
            amount_in: Amount::checked(q.amount_in)?,
            amount_out: output.clone(),
            next_pool,
        });
    }
    if crate::managed_v2_pool::supports_regular_exact_out(&pool.protocol)
        || pool.protocol == "balancer-v2-weighted-multi"
        || pool.protocol == "balancer-v2-managed-snapshot"
        || pool.protocol == "balancer-v2-managed-fees"
        || pool.protocol == "balancer-v2-composable-regular"
        || pool.protocol == xone_domain::multi_asset::COMPOSABLE_V6_PROTOCOL
        || pool.protocol == "curve-plain3-basic"
        || pool.protocol == "curve-plain4-basic"
        || pool.protocol == "curve-metausd-direct"
        || pool.protocol == "curve-stableswap-ng"
    {
        let (input, output_token) = if zero {
            (&pool.token0, &pool.token1)
        } else {
            (&pool.token1, &pool.token0)
        };
        let q = crate::multi_asset::quote_exact_out_tokens(pool, output, input, output_token)?;
        return Ok(ExactOutSwap {
            amount_in: q.consumed_in,
            amount_out: q.amount_out,
            next_pool: q.next_pool,
        });
    }
    if xone_domain::raydium::adapter(&pool.protocol).is_some() {
        return crate::raydium::quote_exact_out(pool, output, zero);
    }
    if xone_domain::pump_amm::supports_profile(&pool.protocol) {
        return crate::pump_amm::quote_exact_out(pool, output, zero);
    }
    if xone_domain::pump::supports_curve_profile(&pool.protocol) {
        return crate::pump::quote_exact_out(pool, output, zero);
    }
    if xone_domain::meteora::supports_profile(&pool.protocol) {
        return crate::meteora::quote_exact_out(pool, output, zero);
    }
    if pool.protocol == xone_domain::slipstream_context::PROFILE {
        return Err(err("SLIPSTREAM_ORIGIN_REQUIRED"));
    }
    if pool.protocol == xone_domain::lfj::PROFILE {
        let q = crate::lfj::quote_exact_out(pool, output, zero)?;
        return Ok(ExactOutSwap {
            amount_in: q.consumed_in,
            amount_out: q.amount_out,
            next_pool: q.next_pool,
        });
    }
    if matches!(
        pool.protocol.as_str(),
        xone_domain::pancake_bsc_lm::PROFILE | xone_domain::pancake_lm::PROFILE
    ) {
        let q = if pool.protocol == xone_domain::pancake_bsc_lm::PROFILE {
            crate::pancake_bsc_lm::quote_exact_out(pool, output, zero)?
        } else {
            crate::pancake_lm::quote_exact_out(pool, output, zero)?
        };
        if q.amount_out != *output || q.remaining_in != Amount::zero() {
            return Err(err("EXACT_OUT_TARGET_NOT_CONSERVED"));
        }
        return Ok(ExactOutSwap {
            amount_in: q.consumed_in,
            amount_out: q.amount_out,
            next_pool: q.next_pool,
        });
    }
    if pool.protocol != v2_swap::PROFILE {
        return Err(err("EXACT_OUT_PROTOCOL_UNSUPPORTED"));
    }
    let source = pool
        .v2
        .as_ref()
        .and_then(|s| s.swap.as_ref())
        .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?;
    let settled =
        crate::v2_complete::quote_exact_out(pool, output, zero, source.bank_unix_timestamp)?;
    Ok(ExactOutSwap {
        amount_in: settled.consumed_in,
        amount_out: settled.amount_out,
        next_pool: settled.next_pool,
    })
}

fn v2_reserve_exact_out(pool: &Pool, output: &Amount, zero: bool) -> Result<ExactOutSwap> {
    pool.validate()?;
    if pool.token_behavior != "standard" {
        return Err(err("TOKEN_BEHAVIOR_UNSUPPORTED"));
    }
    if output == &Amount::zero() {
        return Err(err("EXACT_OUT_ZERO_OUTPUT"));
    }
    let (reserve_in, reserve_out) = if zero {
        (&pool.reserve0.0, &pool.reserve1.0)
    } else {
        (&pool.reserve1.0, &pool.reserve0.0)
    };
    if reserve_in.bits() == 0 || &output.0 >= reserve_out {
        return Err(err("EXACT_OUT_LIQUIDITY_BOUND"));
    }
    if reserve_in.bits() > 112 || reserve_out.bits() > 112 {
        return Err(err("V2_RESERVE_OVERFLOW"));
    }
    let numerator = reserve_in * &output.0 * pool.fee_denominator;
    let denominator = (reserve_out - &output.0) * (pool.fee_denominator - pool.fee_numerator);
    let amount_in = if matches!(pool.protocol.as_str(), "pancake-v1" | "pancake-v2") {
        // Both PancakeSwap routers add one even on exact division.
        numerator / denominator + 1u8
    } else {
        (numerator + &denominator - 1u8) / denominator
    };
    let amount_in = Amount::checked(amount_in)?;
    let next_in = reserve_in + &amount_in.0;
    if next_in.bits() > 112 {
        return Err(err("V2_RESERVE_OVERFLOW"));
    }
    let next_in = Amount::checked(next_in)?;
    let next_out = Amount::checked(reserve_out - &output.0)?;
    let mut next_pool = pool.clone();
    (next_pool.reserve0, next_pool.reserve1) = if zero {
        (next_in, next_out)
    } else {
        (next_out, next_in)
    };
    Ok(ExactOutSwap {
        amount_in,
        amount_out: output.clone(),
        next_pool,
    })
}

pub fn quote_exact_out_with_limit(
    pool: &Pool,
    output: &Amount,
    max_input: &Amount,
    zero: bool,
) -> Result<ExactOutSwap> {
    if max_input.0.bits() > 256 {
        return Err(err("EXACT_OUT_AMOUNT_WIDTH"));
    }
    let quote = quote_exact_out(pool, output, zero)?;
    if quote.amount_in.0 > max_input.0 {
        return Err(err("EXACT_OUT_MAX_INPUT"));
    }
    Ok(quote)
}
