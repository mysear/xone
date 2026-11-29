use crate::{err, wire, Amount, Pool, Result};
use num_bigint::BigUint;
use num_traits::One;
use serde::{Deserialize, Serialize};

pub const ERC4626_ADAPTER: &str = "curve-stableswap-ng/3332cd44-erc4626-1";
pub const ORACLE_ADAPTER: &str = "curve-stableswap-ng/3332cd44-oracle-1";
pub const REBASING_ADAPTER: &str = "curve-stableswap-ng/3332cd44-rebasing-1";
pub const STLINK_ADAPTER: &str = "curve-stableswap-ng/3332cd44-stlink-1";
const STLINK_TOKEN: &str = "0xb8b295df2cd735b15be5eb419517aa626fc43cd5";
const STLINK_PROXY_SHA256: &str =
    "3cc5e539eb61133fec38655ae3f55d8e1f944fce2cbc02e151972cf9c9880545";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct StlinkShares {
    pub token_index: u32,
    pub pool_shares: Amount,
    pub total_shares: Amount,
    pub total_staked: Amount,
}

impl StlinkShares {
    pub fn balance(&self) -> Result<Amount> {
        if self.total_shares.0.bits() == 0
            || self.total_shares.0.bits() > 256
            || self.total_staked.0.bits() == 0
            || self.total_staked.0.bits() > 256
            || self.pool_shares > self.total_shares
        {
            return Err(err("CURVE_NG_STLINK_SHARES"));
        }
        let product = Amount::checked(&self.pool_shares.0 * &self.total_staked.0)?;
        let balance = product.0 / &self.total_shares.0;
        if balance < BigUint::from(100u8) {
            return Ok(Amount::zero());
        }
        Amount::checked(balance)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OracleRate {
    pub token_index: u32,
    pub provider: String,
    pub provider_code_sha256: String,
    pub selector: String,
    pub token_decimals: u32,
    pub observed_rate: Amount,
}

impl OracleRate {
    fn scaling(&self) -> Result<BigUint> {
        if self.token_decimals > 18 {
            return Err(err("CURVE_NG_ORACLE_DECIMALS"));
        }
        let product = BigUint::from(10u8).pow(36 - self.token_decimals) * &self.observed_rate.0;
        if product.bits() == 0 || product.bits() > 256 {
            return Err(err("CURVE_NG_ORACLE_RATE"));
        }
        Ok(product / BigUint::from(10u8).pow(18))
    }

    fn selector_bytes(&self) -> Result<[u8; 4]> {
        let value = self
            .selector
            .strip_prefix("0x")
            .ok_or_else(|| err("CURVE_NG_ORACLE_IDENTITY"))?;
        if value.len() != 8 || value.bytes().any(|byte| byte.is_ascii_uppercase()) {
            return Err(err("CURVE_NG_ORACLE_IDENTITY"));
        }
        let mut selector = [0; 4];
        hex::decode_to_slice(value, &mut selector).map_err(|_| err("CURVE_NG_ORACLE_IDENTITY"))?;
        Ok(selector)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Erc4626Rate {
    pub token_index: u32,
    pub underlying_token: String,
    pub underlying_code_sha256: String,
    pub share_decimals: u32,
    pub underlying_decimals: u32,
    pub converted_assets: Amount,
}

impl Erc4626Rate {
    fn scaling(&self) -> Result<BigUint> {
        if self.share_decimals > 18 || self.underlying_decimals > 18 {
            return Err(err("CURVE_NG_ERC4626_DECIMALS"));
        }
        let exponent = 54 - self.share_decimals - self.underlying_decimals;
        let product = BigUint::from(10u8).pow(exponent) * &self.converted_assets.0;
        if product.bits() == 0 || product.bits() > 256 {
            return Err(err("CURVE_NG_ERC4626_RATE"));
        }
        Ok(product / BigUint::from(10u8).pow(18))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CurveNGState {
    pub stored_balances: Vec<Amount>,
    pub admin_balances: Vec<Amount>,
    pub last_prices_packed: Vec<Amount>,
    pub last_d_packed: Amount,
    pub ma_last_time: Amount,
    pub ma_exp_time: u64,
    pub d_ma_time: u64,
    pub timestamp: u64,
    pub block_number: u64,
    pub block_hash: String,
    pub offpeg_fee_multiplier: Amount,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub erc4626_rates: Vec<Erc4626Rate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub oracle_rates: Vec<OracleRate>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rebasing_token_indices: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub live_balances: Vec<Amount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stlink_shares: Option<StlinkShares>,
}
impl Pool {
    pub(crate) fn validate_curve_ng(&self) -> Result<()> {
        let s = self
            .multi_asset
            .as_ref()
            .ok_or_else(|| err("CURVE_NG_STATE_REQUIRED"))?;
        let g = s
            .curve_ng
            .as_ref()
            .ok_or_else(|| err("CURVE_NG_STATE_REQUIRED"))?;
        let n = s.assets.len();
        if !(2..=8).contains(&n)
            || !s.weights.is_empty()
            || !s.vault.is_empty()
            || !s.vault_code_sha256.is_empty()
            || !s.pool_id.is_empty()
            || g.stored_balances.len() != n
            || g.admin_balances.len() != n
            || g.last_prices_packed.len() != n - 1
            || g.ma_exp_time == 0
            || g.d_ma_time == 0
            || g.timestamp == 0
            || g.timestamp.checked_mul(1000).is_none()
            || g.block_hash.len() != 66
            || !g.block_hash.starts_with("0x")
            || g.block_hash != g.block_hash.to_ascii_lowercase()
            || hex::decode(&g.block_hash[2..]).is_err()
            || g.block_hash[2..].bytes().all(|b| b == b'0')
        {
            return Err(err("CURVE_NG_PARAMETERS"));
        }
        let stlink = self.adapter_version == STLINK_ADAPTER;
        let rebasing = self.adapter_version == REBASING_ADAPTER || stlink;
        if stlink != g.stlink_shares.is_some() {
            return Err(err("CURVE_NG_STLINK_PROFILE"));
        }
        if rebasing == g.rebasing_token_indices.is_empty()
            || (rebasing && g.live_balances.len() != n)
            || (!rebasing && !g.live_balances.is_empty())
        {
            return Err(err("CURVE_NG_REBASE_PROFILE"));
        }
        if (!rebasing && (self.adapter_version == ORACLE_ADAPTER) == g.oracle_rates.is_empty())
            || g.oracle_rates.len() + g.erc4626_rates.len() + g.rebasing_token_indices.len() > n
        {
            return Err(err("CURVE_NG_ORACLE_PROFILE"));
        }
        if !rebasing
            && self.adapter_version != ORACLE_ADAPTER
            && (self.adapter_version == ERC4626_ADAPTER) == g.erc4626_rates.is_empty()
        {
            return Err(err("CURVE_NG_ERC4626_PROFILE"));
        }
        let mut previous = None;
        let mut dynamic = [false; 8];
        for &index in &g.rebasing_token_indices {
            if index as usize >= n || previous.is_some_and(|prior| prior >= index) {
                return Err(err("CURVE_NG_REBASE_INDEX"));
            }
            dynamic[index as usize] = true;
            previous = Some(index);
        }
        if let Some(shares) = &g.stlink_shares {
            let i = shares.token_index as usize;
            if self.chain_key != "evm:1"
                || i >= n
                || !dynamic[i]
                || s.assets[i].token != STLINK_TOKEN
                || s.assets[i].code_sha256 != STLINK_PROXY_SHA256
            {
                return Err(err("CURVE_NG_STLINK_IDENTITY"));
            }
            if shares.balance()? != g.live_balances[i] {
                return Err(err("CURVE_NG_STLINK_BALANCE"));
            }
        }
        previous = None;
        for rate in &g.erc4626_rates {
            let asset = s
                .assets
                .get(rate.token_index as usize)
                .ok_or_else(|| err("CURVE_NG_ERC4626_IDENTITY"))?;
            crate::protocols::validate_identity(
                &rate.underlying_token,
                &rate.underlying_code_sha256,
            )?;
            if previous.is_some_and(|index| index >= rate.token_index)
                || dynamic[rate.token_index as usize]
                || rate.underlying_token[2..].bytes().all(|b| b == b'0')
                || rate.underlying_token == self.pool_id
                || rate.underlying_token == asset.token
            {
                return Err(err("CURVE_NG_ERC4626_IDENTITY"));
            }
            if rate.scaling()? != asset.scaling.0 {
                return Err(err("CURVE_NG_ERC4626_RATE"));
            }
            previous = Some(rate.token_index);
            dynamic[rate.token_index as usize] = true;
        }
        previous = None;
        for rate in &g.oracle_rates {
            let index = rate.token_index as usize;
            let asset = s
                .assets
                .get(index)
                .ok_or_else(|| err("CURVE_NG_ORACLE_IDENTITY"))?;
            crate::protocols::validate_identity(&rate.provider, &rate.provider_code_sha256)?;
            rate.selector_bytes()?;
            if previous.is_some_and(|index| index >= rate.token_index)
                || dynamic[index]
                || rate.provider == self.pool_id
                || rate.provider[2..].bytes().all(|b| b == b'0')
            {
                return Err(err("CURVE_NG_ORACLE_IDENTITY"));
            }
            if rate.scaling()? != asset.scaling.0 {
                return Err(err("CURVE_NG_ORACLE_RATE"));
            }
            previous = Some(rate.token_index);
        }
        if s.amplification.0 < BigUint::from(100u32)
            || s.amplification.0 >= BigUint::from(100_000_000u32)
            || self.fee_numerator > 5_000_000_000
            || s.admin_fee != 5_000_000_000
        {
            return Err(err("CURVE_NG_FEE_OR_AMP"));
        }
        let product = &g.offpeg_fee_multiplier.0 * BigUint::from(self.fee_numerator);
        if g.offpeg_fee_multiplier.0.bits() > 256
            || product.bits() > 256
            || product > BigUint::from(5_000_000_000u64) * BigUint::from(10_000_000_000u64)
        {
            return Err(err("CURVE_NG_OFFPEG_FEE"));
        }
        let raw = if rebasing {
            &g.live_balances
        } else {
            &g.stored_balances
        };
        for (i, balance) in raw.iter().enumerate() {
            let expected = &s.assets[i].balance.0 + &g.admin_balances[i].0;
            if expected.bits() > 256
                || g.stored_balances[i].0.bits() > 256
                || g.admin_balances[i].0.bits() > 256
                || balance.0 != expected
            {
                return Err(err("CURVE_NG_BALANCE_ACCOUNTING"));
            }
        }
        let mask = (BigUint::one() << 128usize) - BigUint::one();
        let cap = BigUint::from(2_000_000_000_000_000_000u64);
        for a in &g.last_prices_packed {
            if a.0.bits() > 256 || (&a.0 & &mask) > cap || (&a.0 >> 128usize) > cap {
                return Err(err("CURVE_NG_ORACLE_PRICE"));
            }
        }
        if g.last_d_packed.0.bits() > 256 || g.ma_last_time.0.bits() > 256 {
            return Err(err("CURVE_NG_ORACLE_WIDTH"));
        }
        let now = BigUint::from(g.timestamp);
        if (&g.ma_last_time.0 & mask) > now || (&g.ma_last_time.0 >> 128usize) > now {
            return Err(err("CURVE_NG_ORACLE_TIME"));
        }
        Ok(())
    }
}
impl CurveNGState {
    pub fn to_proto(&self) -> Result<wire::CurveNgState> {
        fn amount(a: &Amount) -> Result<Option<wire::Amount>> {
            Ok(Some(wire::Amount {
                uint256_be: a.to_be_bytes()?.to_vec(),
            }))
        }
        fn values(v: &[Amount]) -> Result<Vec<wire::Amount>> {
            v.iter()
                .map(|a| {
                    Ok(wire::Amount {
                        uint256_be: a.to_be_bytes()?.to_vec(),
                    })
                })
                .collect()
        }
        let hash = hex::decode(
            self.block_hash
                .strip_prefix("0x")
                .ok_or_else(|| err("CURVE_NG_BLOCK_HASH"))?,
        )
        .map_err(|_| err("CURVE_NG_BLOCK_HASH"))?;
        if hash.len() != 32 {
            return Err(err("CURVE_NG_BLOCK_HASH"));
        }
        let erc4626_rates = self
            .erc4626_rates
            .iter()
            .map(|rate| {
                let code = hex::decode(&rate.underlying_code_sha256)
                    .map_err(|_| err("CURVE_NG_ERC4626_IDENTITY"))?;
                if code.len() != 32 {
                    return Err(err("CURVE_NG_ERC4626_IDENTITY"));
                }
                Ok(wire::CurveNgErc4626Rate {
                    token_index: Some(rate.token_index),
                    underlying_token: rate.underlying_token.clone(),
                    underlying_code_sha256: code,
                    share_decimals: Some(rate.share_decimals),
                    underlying_decimals: Some(rate.underlying_decimals),
                    converted_assets: amount(&rate.converted_assets)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let oracle_rates = self
            .oracle_rates
            .iter()
            .map(|rate| {
                crate::protocols::validate_identity(&rate.provider, &rate.provider_code_sha256)?;
                Ok(wire::CurveNgOracleRate {
                    token_index: Some(rate.token_index),
                    provider: rate.provider.clone(),
                    provider_code_sha256: hex::decode(&rate.provider_code_sha256)
                        .map_err(|_| err("CURVE_NG_ORACLE_IDENTITY"))?,
                    selector: rate.selector_bytes()?.to_vec(),
                    token_decimals: Some(rate.token_decimals),
                    observed_rate: amount(&rate.observed_rate)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(wire::CurveNgState {
            stored_balances: values(&self.stored_balances)?,
            admin_balances: values(&self.admin_balances)?,
            last_prices_packed: values(&self.last_prices_packed)?,
            last_d_packed: amount(&self.last_d_packed)?,
            ma_last_time: amount(&self.ma_last_time)?,
            ma_exp_time: self.ma_exp_time,
            d_ma_time: self.d_ma_time,
            timestamp: self.timestamp,
            block_number: self.block_number,
            block_hash: hash,
            offpeg_fee_multiplier: amount(&self.offpeg_fee_multiplier)?,
            erc4626_rates,
            oracle_rates,
            rebasing_token_indices: self.rebasing_token_indices.clone(),
            live_balances: values(&self.live_balances)?,
            stlink_shares: self
                .stlink_shares
                .as_ref()
                .map(|shares| {
                    Ok(wire::CurveNgStlinkShares {
                        token_index: Some(shares.token_index),
                        pool_shares: amount(&shares.pool_shares)?,
                        total_shares: amount(&shares.total_shares)?,
                        total_staked: amount(&shares.total_staked)?,
                    })
                })
                .transpose()?,
        })
    }
    pub fn from_proto(s: wire::CurveNgState) -> Result<Self> {
        fn amount(a: Option<wire::Amount>) -> Result<Amount> {
            Amount::from_be_bytes(&a.ok_or_else(|| err("CURVE_NG_AMOUNT_REQUIRED"))?.uint256_be)
        }
        fn values(v: Vec<wire::Amount>) -> Result<Vec<Amount>> {
            v.into_iter().map(|a| amount(Some(a))).collect()
        }
        if s.block_hash.len() != 32 {
            return Err(err("CURVE_NG_BLOCK_HASH"));
        }
        let erc4626_rates = s
            .erc4626_rates
            .into_iter()
            .map(|rate| {
                let required =
                    |value: Option<u32>| value.ok_or_else(|| err("CURVE_NG_ERC4626_WIRE"));
                if rate.underlying_code_sha256.len() != 32 {
                    return Err(err("CURVE_NG_ERC4626_WIRE"));
                }
                Ok(Erc4626Rate {
                    token_index: required(rate.token_index)?,
                    underlying_token: rate.underlying_token,
                    underlying_code_sha256: hex::encode(rate.underlying_code_sha256),
                    share_decimals: required(rate.share_decimals)?,
                    underlying_decimals: required(rate.underlying_decimals)?,
                    converted_assets: amount(rate.converted_assets)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let oracle_rates = s
            .oracle_rates
            .into_iter()
            .map(|rate| {
                let required =
                    |value: Option<u32>| value.ok_or_else(|| err("CURVE_NG_ORACLE_WIRE"));
                if rate.provider_code_sha256.len() != 32 || rate.selector.len() != 4 {
                    return Err(err("CURVE_NG_ORACLE_WIRE"));
                }
                Ok(OracleRate {
                    token_index: required(rate.token_index)?,
                    provider: rate.provider,
                    provider_code_sha256: hex::encode(rate.provider_code_sha256),
                    selector: format!("0x{}", hex::encode(rate.selector)),
                    token_decimals: required(rate.token_decimals)?,
                    observed_rate: amount(rate.observed_rate)?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            stored_balances: values(s.stored_balances)?,
            admin_balances: values(s.admin_balances)?,
            last_prices_packed: values(s.last_prices_packed)?,
            last_d_packed: amount(s.last_d_packed)?,
            ma_last_time: amount(s.ma_last_time)?,
            ma_exp_time: s.ma_exp_time,
            d_ma_time: s.d_ma_time,
            timestamp: s.timestamp,
            block_number: s.block_number,
            block_hash: format!("0x{}", hex::encode(s.block_hash)),
            offpeg_fee_multiplier: amount(s.offpeg_fee_multiplier)?,
            erc4626_rates,
            oracle_rates,
            rebasing_token_indices: s.rebasing_token_indices,
            live_balances: values(s.live_balances)?,
            stlink_shares: s
                .stlink_shares
                .map(|shares| {
                    Ok(StlinkShares {
                        token_index: shares
                            .token_index
                            .ok_or_else(|| err("CURVE_NG_STLINK_WIRE"))?,
                        pool_shares: amount(shares.pool_shares)?,
                        total_shares: amount(shares.total_shares)?,
                        total_staked: amount(shares.total_staked)?,
                    })
                })
                .transpose()?,
        })
    }
}
