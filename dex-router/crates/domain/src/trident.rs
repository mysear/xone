use crate::{err, wire, Amount, Pool, Result};
use num_traits::Zero;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const PROFILE: &str = "sushiswap-trident-constant-product";
pub const ADAPTER: &str = "sushiswap-trident/b4f1e3bd-constant-product-1";
pub const FEE_DENOMINATOR: u32 = 10_000;
pub const POLYGON_USDC_E: &str = "0x2791bca1f2de4661ed88a30c99a7a9449aa84174";
pub const POLYGON_USDC_E_PROXY_SHA256: &str =
    "edca5f058a3c0bc46ad3dd4073a7ff525338aad88cf2c502aa049432addad0ba";
pub const POLYGON_USDC_E_IMPLEMENTATION_SLOT: &str =
    "0xbaab7dbf64751104133af04abc7d9979f0fda3b059a322a8333f533d3f32bf7f";

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ContractIdentity {
    pub address: String,
    pub code_sha256: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Executor {
    pub contract: ContractIdentity,
    pub factory: ContractIdentity,
    pub master_deployer: ContractIdentity,
    pub bento_box: ContractIdentity,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub exact_out: bool,
}

impl Executor {
    pub fn validate(&self) -> Result<()> {
        let mut addresses = BTreeSet::new();
        for contract in [
            &self.contract,
            &self.factory,
            &self.master_deployer,
            &self.bento_box,
        ] {
            crate::protocols::validate_address(&contract.address)?;
            validate_digest(&contract.code_sha256)?;
            if contract.address == crate::singleton::ZERO_ADDRESS
                || !addresses.insert(&contract.address)
            {
                return Err(err("TRIDENT_EXECUTION_IDENTITY"));
            }
        }
        Ok(())
    }

    pub fn matches_pool(&self, pool: &Pool) -> bool {
        pool.protocol == PROFILE
            && pool.trident_constant_product.as_ref().is_some_and(|state| {
                state.factory == self.factory
                    && state.master_deployer == self.master_deployer
                    && state.bento_box == self.bento_box
                    && (pool.chain_key != "evm:137"
                        || [&pool.token0, &pool.token1]
                            .into_iter()
                            .zip(&state.tokens)
                            .all(|(address, token)| {
                                address != POLYGON_USDC_E || token.implementation.is_some()
                            }))
            })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct BentoTokenState {
    pub token_code_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub implementation: Option<ContractIdentity>,
    pub reserve_shares: Amount,
    pub balance_shares: Amount,
    pub elastic: Amount,
    pub base: Amount,
    pub liquid_balance: Amount,
    pub price_cumulative_last: Amount,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TridentState {
    pub pool_code_sha256: String,
    pub factory: ContractIdentity,
    pub master_deployer: ContractIdentity,
    pub bento_box: ContractIdentity,
    pub tokens: [BentoTokenState; 2],
    pub fee: u32,
    pub twap: bool,
    pub block_timestamp_last: u32,
    pub block_hash: String,
    pub timestamp_ms: u64,
}

pub fn validate_dependencies<'a>(pools: impl IntoIterator<Item = &'a Pool>) -> Result<()> {
    let mut vaults = BTreeMap::new();
    let mut contract_codes = BTreeMap::new();
    let mut token_identities = BTreeMap::new();
    let mut tokens = BTreeMap::new();
    let mut remaining = BTreeMap::new();
    for pool in pools {
        let Some(state) = &pool.trident_constant_product else {
            continue;
        };
        let vault = (&pool.chain_key, &state.bento_box.address);
        let identity = (
            &state.bento_box.code_sha256,
            &state.block_hash,
            state.timestamp_ms,
        );
        if vaults
            .insert(vault, identity)
            .is_some_and(|old| old != identity)
        {
            return Err(err("TRIDENT_BENTO_DEPENDENCY"));
        }
        let mut check_code = |address: &'a String, digest: &'a String| {
            !contract_codes.insert((&pool.chain_key, &state.block_hash, address), digest)
                .is_some_and(|prior| prior != digest)
        };
        for (address, digest) in [
            (&state.factory.address, &state.factory.code_sha256),
            (&state.master_deployer.address, &state.master_deployer.code_sha256),
            (&state.bento_box.address, &state.bento_box.code_sha256),
            (&pool.pool_id, &state.pool_code_sha256),
        ] {
            if !check_code(address, digest) {
                return Err(err("TRIDENT_CODE_DEPENDENCY"));
            }
        }
        for (mint, token) in [&pool.token0, &pool.token1].into_iter().zip(&state.tokens) {
            let identity = (&token.token_code_sha256, &token.implementation);
            if token_identities
                .insert((&pool.chain_key, &state.block_hash, mint), identity)
                .is_some_and(|old| old != identity)
            {
                return Err(err("TRIDENT_BENTO_TOKEN_DEPENDENCY"));
            }
            if !check_code(mint, &token.token_code_sha256)
                || token.implementation.as_ref().is_some_and(|implementation| {
                    !check_code(&implementation.address, &implementation.code_sha256)
                })
            {
                return Err(err("TRIDENT_CODE_DEPENDENCY"));
            }
            let observation = (
                &token.base,
                &token.elastic,
                &token.liquid_balance,
            );
            if tokens
                .insert((vault, mint), observation)
                .is_some_and(|old| old != observation)
            {
                return Err(err("TRIDENT_BENTO_TOKEN_DEPENDENCY"));
            }
            let available = remaining
                .entry((vault, mint))
                .or_insert_with(|| token.base.0.clone());
            if *available < token.balance_shares.0 {
                return Err(err("TRIDENT_BENTO_SHARE_ACCOUNTING"));
            }
            *available -= &token.balance_shares.0;
        }
    }
    Ok(())
}

fn validate_digest(value: &str) -> Result<()> {
    if !crate::formats::digest(value) {
        return Err(err("TRIDENT_CODE_IDENTITY"));
    }
    Ok(())
}

fn digest(value: &str) -> Result<Vec<u8>> {
    if value.len() != 64 || value != value.to_ascii_lowercase() {
        return Err(err("TRIDENT_CODE_IDENTITY"));
    }
    hex::decode(value).map_err(|_| err("TRIDENT_CODE_IDENTITY"))
}

impl TridentState {
    pub fn validate(&self, pool: &Pool) -> Result<()> {
        if !pool.chain_key.starts_with("evm:")
            || pool.adapter_version != ADAPTER
            || pool.token_behavior != "standard"
            || pool.token0 >= pool.token1
            || !pool.reserve0.0.is_zero()
            || !pool.reserve1.0.is_zero()
            || pool.fee_denominator != u64::from(FEE_DENOMINATOR)
            || pool.fee_numerator != u64::from(self.fee)
        {
            return Err(err("TRIDENT_PROFILE"));
        }
        crate::validate_chain(&pool.chain_key)?;
        let mut seen = BTreeSet::new();
        for address in [
            &pool.pool_id,
            &pool.token0,
            &pool.token1,
            &self.factory.address,
            &self.master_deployer.address,
            &self.bento_box.address,
        ] {
            crate::protocols::validate_address(address)?;
            if address == crate::singleton::ZERO_ADDRESS || !seen.insert(address) {
                return Err(err("TRIDENT_CONTRACT_IDENTITY"));
            }
        }
        if self.fee > FEE_DENOMINATOR
            || self.timestamp_ms % 1000 != 0
            || !self.twap && self.block_timestamp_last != 0
        {
            return Err(err("TRIDENT_STATE"));
        }
        validate_digest(
            self.block_hash
                .strip_prefix("0x")
                .ok_or_else(|| err("TRIDENT_STATE"))?,
        )?;
        for value in [
            &self.pool_code_sha256,
            &self.factory.code_sha256,
            &self.master_deployer.code_sha256,
            &self.bento_box.code_sha256,
        ] {
            validate_digest(value)?;
        }
        for (address, token) in [&pool.token0, &pool.token1].into_iter().zip(&self.tokens) {
            validate_digest(&token.token_code_sha256)?;
            if let Some(implementation) = &token.implementation {
                crate::protocols::validate_address(&implementation.address)?;
                validate_digest(&implementation.code_sha256)?;
                if pool.chain_key != "evm:137"
                    || address != POLYGON_USDC_E
                    || token.token_code_sha256 != POLYGON_USDC_E_PROXY_SHA256
                    || implementation.address == crate::singleton::ZERO_ADDRESS
                    || seen.contains(&implementation.address)
                {
                    return Err(err("TRIDENT_TOKEN_PROXY_BINDING"));
                }
            }
            if token.reserve_shares.0.is_zero()
                || token.reserve_shares.0.bits() > 112
                || token.reserve_shares > token.balance_shares
                || token.balance_shares > token.base
                || token.base.0.bits() > 128
                || token.elastic.0.is_zero()
                || token.elastic.0.bits() > 128
                || token.liquid_balance.0.bits() > 128
                || token.price_cumulative_last.0.bits() > 256
                || !self.twap && !token.price_cumulative_last.0.is_zero()
            {
                return Err(err("TRIDENT_SHARE_STATE"));
            }
        }
        Ok(())
    }

    pub fn to_proto(&self) -> Result<wire::TridentConstantProductState> {
        let identity = |value: &ContractIdentity| -> Result<_> {
            Ok(wire::TridentContractIdentity {
                address: value.address.clone(),
                code_sha256: digest(&value.code_sha256)?,
            })
        };
        let amount = |value: &Amount| -> Result<_> {
            Ok(Some(wire::Amount {
                uint256_be: value.to_be_bytes()?.to_vec(),
            }))
        };
        Ok(wire::TridentConstantProductState {
            pool_code_sha256: digest(&self.pool_code_sha256)?,
            factory: Some(identity(&self.factory)?),
            master_deployer: Some(identity(&self.master_deployer)?),
            bento_box: Some(identity(&self.bento_box)?),
            tokens: self
                .tokens
                .iter()
                .map(|token| {
                    Ok(wire::TridentBentoTokenState {
                        token_code_sha256: digest(&token.token_code_sha256)?,
                        implementation: token.implementation.as_ref().map(identity).transpose()?,
                        reserve_shares: amount(&token.reserve_shares)?,
                        balance_shares: amount(&token.balance_shares)?,
                        elastic: amount(&token.elastic)?,
                        base: amount(&token.base)?,
                        liquid_balance: amount(&token.liquid_balance)?,
                        price_cumulative_last: amount(&token.price_cumulative_last)?,
                    })
                })
                .collect::<Result<_>>()?,
            fee: Some(self.fee),
            twap: Some(self.twap),
            block_timestamp_last: Some(self.block_timestamp_last),
            block_hash: digest(
                self.block_hash
                    .strip_prefix("0x")
                    .ok_or_else(|| err("TRIDENT_STATE"))?,
            )?,
            timestamp_ms: Some(self.timestamp_ms),
        })
    }

    pub fn from_proto(value: wire::TridentConstantProductState) -> Result<Self> {
        let identity = |value: Option<wire::TridentContractIdentity>| -> Result<_> {
            let value = value.ok_or_else(|| err("TRIDENT_WIRE_FIELDS"))?;
            Ok(ContractIdentity {
                address: value.address,
                code_sha256: hex::encode(value.code_sha256),
            })
        };
        let amount = |value: Option<wire::Amount>| -> Result<_> {
            Amount::from_be_bytes(&value.ok_or_else(|| err("TRIDENT_WIRE_AMOUNT"))?.uint256_be)
        };
        let tokens = value
            .tokens
            .into_iter()
            .map(|token| {
                Ok(BentoTokenState {
                    token_code_sha256: hex::encode(token.token_code_sha256),
                    implementation: token
                        .implementation
                        .map(|value| identity(Some(value)))
                        .transpose()?,
                    reserve_shares: amount(token.reserve_shares)?,
                    balance_shares: amount(token.balance_shares)?,
                    elastic: amount(token.elastic)?,
                    base: amount(token.base)?,
                    liquid_balance: amount(token.liquid_balance)?,
                    price_cumulative_last: amount(token.price_cumulative_last)?,
                })
            })
            .collect::<Result<Vec<_>>>()?
            .try_into()
            .map_err(|_| err("TRIDENT_WIRE_TOKEN"))?;
        Ok(Self {
            pool_code_sha256: hex::encode(value.pool_code_sha256),
            factory: identity(value.factory)?,
            master_deployer: identity(value.master_deployer)?,
            bento_box: identity(value.bento_box)?,
            tokens,
            fee: value.fee.ok_or_else(|| err("TRIDENT_WIRE_FIELDS"))?,
            twap: value.twap.ok_or_else(|| err("TRIDENT_WIRE_FIELDS"))?,
            block_timestamp_last: value
                .block_timestamp_last
                .ok_or_else(|| err("TRIDENT_WIRE_FIELDS"))?,
            block_hash: format!("0x{}", hex::encode(value.block_hash)),
            timestamp_ms: value
                .timestamp_ms
                .ok_or_else(|| err("TRIDENT_WIRE_FIELDS"))?,
        })
    }
}
