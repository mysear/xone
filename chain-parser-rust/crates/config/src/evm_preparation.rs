use crate::{err, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub(super) fn valid_digest(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        && value.bytes().any(|b| b != b'0')
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BaseV3SplitExecutor {
    pub target: String,
    pub code_sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LfjSingleExecutor {
    pub target: String,
    pub code_sha256: String,
}

fn valid_contract(target: &str, code_sha256: &str) -> bool {
    target != xone_domain::singleton::ZERO_ADDRESS
        && xone_domain::protocols::validate_address(target).is_ok()
        && valid_digest(code_sha256)
}

impl LfjSingleExecutor {
    pub fn validate(&self) -> Result<()> {
        if !valid_contract(&self.target, &self.code_sha256) {
            return Err(err("LFJ_SINGLE_EXECUTION_CONFIG"));
        }
        Ok(())
    }
}

impl BaseV3SplitExecutor {
    pub fn validate(&self) -> Result<()> {
        if !valid_contract(&self.target, &self.code_sha256) {
            return Err(err("BASE_V3_SPLIT_EXECUTION_CONFIG"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V4ExecutionConfig {
    pub executor: String,
    pub executor_code_sha256: String,
    pub token_code_sha256: BTreeMap<String, String>,
}
impl V4ExecutionConfig {
    pub fn validate(&self) -> Result<()> {
        let address = |s: &str| {
            xone_domain::protocols::validate_address(s).is_ok()
                && s != xone_domain::singleton::ZERO_ADDRESS
        };
        if !address(&self.executor)
            || !valid_digest(&self.executor_code_sha256)
            || !(1..=128).contains(&self.token_code_sha256.len())
            || self.token_code_sha256.iter().any(|(token, digest)| {
                !address(token) || token == &self.executor || !valid_digest(digest)
            })
        {
            return Err(err("V4_EXECUTION_CONFIG"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InfinityExecutionConfig {
    pub transaction: V4ExecutionConfig,
    pub vault: String,
    pub vault_code_sha256: String,
}

impl InfinityExecutionConfig {
    pub fn validate(&self, manager: &str) -> Result<()> {
        self.transaction.validate()?;
        for address in [manager, &self.vault] {
            xone_domain::protocols::validate_address(address)?;
            if address == xone_domain::singleton::ZERO_ADDRESS
                || address == self.transaction.executor
            {
                return Err(err("INFINITY_EXECUTION_CONFIG"));
            }
        }
        if manager == self.vault || !valid_digest(&self.vault_code_sha256) {
            return Err(err("INFINITY_EXECUTION_CONFIG"));
        }
        Ok(())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvmPreparationConfig {
    pub router: String,
    pub router_code_sha256: String,
    pub factory: String,
    pub factory_code_sha256: String,
    pub token_code_sha256: BTreeMap<String, String>,
    pub timeout_ms: u64,
    pub max_calls: usize,
    pub max_response_bytes: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PancakeV3PreparationConfig {
    pub token_code_sha256: BTreeMap<String, String>,
    pub timeout_ms: u64,
    pub max_calls: usize,
    pub max_response_bytes: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectV2TokenStorageLayout {
    pub code_sha256: String,
    pub balance_slot: u32,
    pub allowance_slot: u32,
}

impl DirectV2TokenStorageLayout {
    fn valid_for(&self, chain: &str, token: &str) -> bool {
        // SHA-256 of deployed runtime bytes from Base block 63180533.
        // The browser checks the USDC implementation at each observed root.
        const USDC_PROXY: &str = "98d785fcb1bf847f287adc2310759fd94cc13e754b974bc72131382e8266f607";
        const WETH: &str = "667c900c2c6da80d452501a9c6332e046384a0c438c3334ce6f71c86dd7b8735";
        let slots = (self.balance_slot, self.allowance_slot);
        match (chain, token) {
            ("evm:8453", "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913") => {
                self.code_sha256 == USDC_PROXY && slots == (9, 10)
            }
            ("evm:8453", "0x4200000000000000000000000000000000000006") => {
                self.code_sha256 == WETH && slots == (3, 4)
            }
            _ => self.code_sha256 != USDC_PROXY && self.balance_slot != self.allowance_slot,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectV2PreparationConfig {
    pub executor: String,
    pub executor_code_sha256: String,
    pub token_code_sha256: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub max_allowance_code_sha256: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub token_storage_layouts: BTreeMap<String, DirectV2TokenStorageLayout>,
    pub pool_code_sha256: BTreeMap<String, String>,
    pub factory_code_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_oracle_code_sha256: Option<String>,
}

pub(super) fn valid_direct_v2_chain(chain: &crate::Chain) -> bool {
    let [rpc] = chain.rpc_urls.as_slice() else {
        return false;
    };
    let Ok(url) = url::Url::parse(rpc) else {
        return false;
    };
    chain
        .genesis_hash
        .strip_prefix("0x")
        .is_some_and(valid_digest)
        && (url.scheme() == "https"
            || (url.scheme() == "http" && url.host_str() == Some("127.0.0.1")))
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

impl DirectV2PreparationConfig {
    pub fn validate(&self, chain: &str) -> Result<()> {
        use xone_domain::v2_swap::{
            PANCAKE_FACTORY, PANCAKE_FACTORY_CODE_SHA256, PANCAKE_PAIR_CODE_SHA256,
        };
        let invalid = || err("DIRECT_V2_PREPARATION_CONFIG");
        let reserved = match (chain, self.op_oracle_code_sha256.as_deref()) {
            ("evm:56", None) if self.factory_code_sha256 == PANCAKE_FACTORY_CODE_SHA256 => {
                PANCAKE_FACTORY
            }
            ("evm:10" | "evm:8453", Some(pin)) if valid_digest(pin) => {
                "0x420000000000000000000000000000000000000f"
            }
            _ => return Err(invalid()),
        };
        if !valid_contract(&self.executor, &self.executor_code_sha256)
            || self.executor == reserved
            || !valid_digest(&self.factory_code_sha256)
            || !(2..=128).contains(&self.token_code_sha256.len())
            || !(1..=128).contains(&self.pool_code_sha256.len())
            || self
                .token_code_sha256
                .iter()
                .chain(&self.pool_code_sha256)
                .any(|(address, digest)| {
                    !valid_contract(address, digest)
                        || address == &self.executor
                        || address == reserved
                })
            || self.pool_code_sha256.iter().any(|(pool, digest)| {
                self.token_code_sha256.contains_key(pool)
                    || (chain == "evm:56" && digest != PANCAKE_PAIR_CODE_SHA256)
            })
            || self
                .max_allowance_code_sha256
                .iter()
                .any(|(token, pin)| self.token_code_sha256.get(token) != Some(pin))
            || self.token_storage_layouts.iter().any(|(token, layout)| {
                self.token_code_sha256.get(token) != Some(&layout.code_sha256)
                    || !layout.valid_for(chain, token)
            })
        {
            return Err(invalid());
        }
        Ok(())
    }
}

impl PancakeV3PreparationConfig {
    pub fn validate(&self) -> Result<()> {
        if !(2..=128).contains(&self.token_code_sha256.len())
            || self.token_code_sha256.iter().any(|(token, code)| {
                xone_domain::protocols::validate_address(token).is_err()
                    || token == xone_domain::singleton::ZERO_ADDRESS
                    || !valid_digest(code)
            })
            || !(100..=15000).contains(&self.timeout_ms)
            || !(48..=256).contains(&self.max_calls)
            || !(262144..=16777216).contains(&self.max_response_bytes)
        {
            return Err(err("EVM_PANCAKE_V3_PREPARATION_CONFIG"));
        }
        Ok(())
    }
}
impl EvmPreparationConfig {
    pub fn validate(&self) -> Result<()> {
        let address = |s: &str| {
            xone_domain::protocols::validate_address(s).is_ok()
                && s != format!("0x{}", "0".repeat(40))
        };
        if !address(&self.router)
            || !address(&self.factory)
            || self.router == self.factory
            || !valid_digest(&self.router_code_sha256)
            || self.factory_code_sha256 != xone_domain::v2_swap::FACTORY_CODE_SHA256
            || self.token_code_sha256.len() < 2
            || self.token_code_sha256.len() > 128
            || self.token_code_sha256.iter().any(|(token, code)| {
                !address(token)
                    || !valid_digest(code)
                    || token == &self.router
                    || token == &self.factory
            })
            || !(100..=15000).contains(&self.timeout_ms)
            || !(32..=256).contains(&self.max_calls)
            || !(65536..=16777216).contains(&self.max_response_bytes)
        {
            return Err(err("EVM_PREPARATION_CONFIG"));
        }
        Ok(())
    }
}
