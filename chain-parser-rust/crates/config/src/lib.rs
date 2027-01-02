mod checkpoint_store;
pub use checkpoint_store::{CheckpointBudget, CheckpointRetention, CheckpointStore};
mod evm_preparation;
pub use evm_preparation::{
    BaseV3SplitExecutor, DirectV2PreparationConfig, DirectV2TokenStorageLayout,
    EvmPreparationConfig, InfinityExecutionConfig, LfjSingleExecutor, PancakeV3PreparationConfig,
    V4ExecutionConfig,
};
mod lfj;
mod kafka;
pub use kafka::Kafka;
mod tls;
pub use tls::TlsFiles;
mod meteora;
mod pancake_bsc_lm;
mod pancake_lm;
mod pump;
pub use pancake_bsc_lm::PancakeBscLmConfig;
mod slipstream_context;
pub use pancake_lm::PancakeLmConfig;
pub use slipstream_context::{SlipstreamContextConfig, SlipstreamModuleConfig};
mod managed_v2;
pub use managed_v2::{ManagedV2BptConfig, ManagedV2PoolConfig};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use xone_domain::{err, hash, validate_chain, Amount, Result};

// Largest whole millisecond duration supported by both owner runtimes.
pub const MAX_BASELINE_ATTEMPT_BUDGET_MS: u64 = 9_223_372_036_854;

fn valid_source_token(value: &str) -> bool {
    let bytes = value.as_bytes();
    if !(1..=64).contains(&bytes.len())
        || (!bytes[0].is_ascii_lowercase() && !bytes[0].is_ascii_digit())
    {
        return false;
    }
    bytes[1..].iter().all(|b| {
        b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
    })
}
fn source_host(endpoint: &str) -> Option<String> {
    url::Url::parse(endpoint).ok().and_then(|url| {
        url.host_str().map(|host| {
            host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase()
        })
    })
}
fn independent_identities(entries: impl IntoIterator<Item = (String, String, String)>) -> bool {
    let mut hosts = std::collections::HashMap::<String, (String, String)>::new();
    for (host, provider, domain) in entries {
        if let Some((old_provider, old_domain)) = hosts.get(&host) {
            if old_provider != &provider || old_domain != &domain {
                return false;
            }
            continue;
        }
        hosts.insert(host, (provider, domain));
    }
    let mut providers = std::collections::HashMap::<String, usize>::new();
    let mut domains = std::collections::HashMap::<String, usize>::new();
    let mut pairs = std::collections::HashMap::<(String, String), usize>::new();
    let mut total = 0usize;
    for (provider, domain) in hosts.values() {
        let same = *pairs.get(&(provider.clone(), domain.clone())).unwrap_or(&0);
        let candidates = total as i64
            - providers.get(provider).copied().unwrap_or(0) as i64
            - domains.get(domain).copied().unwrap_or(0) as i64
            + same as i64;
        if candidates > 0 {
            return true;
        }
        *providers.entry(provider.clone()).or_default() += 1;
        *domains.entry(domain.clone()).or_default() += 1;
        *pairs.entry((provider.clone(), domain.clone())).or_default() += 1;
        total += 1;
    }
    false
}
pub fn validate_rpc_source_set(
    rpc_urls: &[String],
    rpc_sources: Option<&[RpcSourceIdentity]>,
    require: bool,
) -> Result<()> {
    if let Some(sources) = rpc_sources {
        if sources.len() != rpc_urls.len()
            || sources.iter().any(|s| {
                !valid_source_token(&s.provider) || !valid_source_token(&s.failure_domain)
            })
        {
            return Err(err("SOURCE_IDENTITY_INVALID"));
        }
    }
    if !require {
        return Ok(());
    }
    let sources = rpc_sources.ok_or_else(|| err("INDEPENDENT_SOURCES_REQUIRED"))?;
    if sources.len() < 2 {
        return Err(err("INDEPENDENT_SOURCES_REQUIRED"));
    }
    let entries = rpc_urls
        .iter()
        .zip(sources)
        .map(|(url, source)| {
            Ok((
                source_host(url).ok_or_else(|| err("INDEPENDENT_SOURCES_REQUIRED"))?,
                source.provider.clone(),
                source.failure_domain.clone(),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    if independent_identities(entries) {
        Ok(())
    } else {
        Err(err("INDEPENDENT_SOURCES_REQUIRED"))
    }
}

pub fn validate_yellowstone_source_set(
    sources: &[YellowstoneSourceConfig],
    require: bool,
) -> Result<()> {
    let any_declared = sources
        .iter()
        .any(|source| source.provider.is_some() || source.failure_domain.is_some());
    if sources
        .iter()
        .any(|source| source.provider.is_some() != source.failure_domain.is_some())
        || (any_declared
            && sources
                .iter()
                .any(|source| source.provider.is_none() || source.failure_domain.is_none()))
        || sources.iter().any(|source| {
            source.provider.as_deref().is_some_and(|v| !valid_source_token(v))
                || source.failure_domain.as_deref().is_some_and(|v| !valid_source_token(v))
        })
    {
        return Err(err("SOURCE_IDENTITY_INVALID"));
    }
    if !require {
        return Ok(());
    }
    if !any_declared || sources.len() < 2 {
        return Err(err("INDEPENDENT_SOURCES_REQUIRED"));
    }
    let entries = sources
        .iter()
        .map(|source| {
            Ok((
                source_host(&source.endpoint)
                    .ok_or_else(|| err("INDEPENDENT_SOURCES_REQUIRED"))?,
                source.provider.clone().unwrap(),
                source.failure_domain.clone().unwrap(),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    if independent_identities(entries) {
        Ok(())
    } else {
        Err(err("INDEPENDENT_SOURCES_REQUIRED"))
    }
}

macro_rules! config_struct {($name:ident {$($f:ident:$ty:ty),* $(,)?})=>{#[derive(Clone,Debug,Serialize,Deserialize)] #[serde(deny_unknown_fields)] pub struct $name {$(pub $f:$ty),*}};}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub name: String,
    pub role: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_independent_sources: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub solana_block_commits: bool,
}
config_struct!(Startup {
    mode: String,
    resume_previous_online_cursor: bool,
    history_catchup_blocks_online_readiness: bool,
    max_baseline_age_ms: u64,
    max_tail_blocks: u64
});
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct History {
    pub enabled: bool,
    pub namespace: String,
    pub online_write_permission: bool,
    pub max_worker_share: f64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub solana_rpc_urls: BTreeMap<String, Vec<String>>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub solana_dedicated_rpc_pacing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solana_rpc_read_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solana_parallel_pages: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solana_archive_max_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solana_archive_max_pages: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub solana_archive_offload: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Logging {
    pub level: String,
    pub format: String,
    pub queue_capacity: usize,
    pub max_event_bytes: usize,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "xone_domain::managed_v2_state::deserialize_present"
    )]
    pub trace_sample_every: Option<u32>,
}

impl Logging {
    fn valid_trace_sampling(&self) -> bool {
        self.trace_sample_every.is_none_or(|n| (1..=1_000_000).contains(&n))
    }
}
config_struct!(Control {
    backend: String,
    dsn_file: String,
    instance_id: String,
    lease_ttl_ms: u64,
    renewal_ms: u64,
    min_commit_remaining_ms: u64,
    allow_plaintext_development: bool
});
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_store: Option<CheckpointStore>,
    pub kafka: Kafka,
    pub transport: String,
    pub source_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_tls: Option<TlsFiles>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub state_control_sources: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checkpoint_peer_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_peer_tls: Option<TlsFiles>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub checkpoint_peer_auth_tokens: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub source_auth_tokens: BTreeMap<String, String>,
    pub poll_interval_ms: u64,
    pub request_timeout_ms: u64,
    pub max_payload_bytes: usize,
}

impl std::fmt::Debug for Journal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Journal")
            .field("checkpoint_store", &self.checkpoint_store)
            .field("kafka", &self.kafka)
            .field("transport", &self.transport)
            .field("source_urls", &self.source_urls)
            .field("state_control_sources", &self.state_control_sources)
            .field("checkpoint_peer_urls", &self.checkpoint_peer_urls)
            .field("poll_interval_ms", &self.poll_interval_ms)
            .field("request_timeout_ms", &self.request_timeout_ms)
            .field("max_payload_bytes", &self.max_payload_bytes)
            .finish_non_exhaustive()
    }
}
config_struct!(State {
    engine: String,
    path: String
});
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Api {
    pub listen: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<TlsFiles>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_control_listen: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_peer: Option<CheckpointPeerListener>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub evm_preparation: BTreeMap<String, EvmPreparationConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub direct_v2_preparation: BTreeMap<String, DirectV2PreparationConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pancake_v3_preparation: Option<PancakeV3PreparationConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub v4_execution: BTreeMap<String, evm_preparation::V4ExecutionConfig>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub infinity_execution:
        BTreeMap<String, BTreeMap<String, evm_preparation::InfinityExecutionConfig>>,
    /// Chain key -> pool address -> CurveNGSingleSwap executor address.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub curve_ng_execution: BTreeMap<String, BTreeMap<String, String>>,
    /// Chain key -> Trident constant-product factory address -> share executor.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub trident_execution: BTreeMap<String, BTreeMap<String, xone_domain::trident::Executor>>,
    /// Optional unsigned Base WETH/USDC split preparation, keyed by chain.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub base_v3_split_execution: BTreeMap<String, BaseV3SplitExecutor>,
    /// Optional Base single-pool Slipstream executor, distinct from the split executor.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub base_slipstream_execution: BTreeMap<String, BaseV3SplitExecutor>,
    /// Optional unsigned Avalanche LBPair v2.1 execution, keyed by chain.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lfj_single_execution: BTreeMap<String, LfjSingleExecutor>,
    /// Optional Avalanche LFJ and Uniswap V3 two-hop ExactOut executor.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub lfj_v3_execution: BTreeMap<String, LfjSingleExecutor>,
    /// Optional second RPC used only for cross-checking Base split observations.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub base_receipt_witness_rpc: String,
    /// Optional second RPC for Avalanche LFJ receipt observations.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub lfj_receipt_witness_rpc: String,
    /// Optional second RPC for BSC Pancake V3 receipt observations.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub pancake_receipt_witness_rpc: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub solana_runtime_manifest: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub transaction_submission_enabled: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub transaction_receipt_journal: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transaction_submission_chains: Vec<String>,
    #[serde(default, skip_serializing_if = "api_zero_u16")]
    pub transaction_max_pending: u16,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cors_allowed_origins: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub auth_token: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tenants: BTreeMap<String, TenantPolicy>,
    pub max_body_bytes: usize,
    pub requests_per_minute: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_mode_requests_per_minute: Option<QuoteModeLimits>,
    #[serde(default)]
    pub quote_timeout_ms: u64,
    #[serde(default)]
    pub quote_concurrency: usize,
    #[serde(default, skip_serializing_if = "simulation_zero_usize")]
    pub quote_queue_capacity: usize,
    #[serde(default, skip_serializing_if = "simulation_zero_u64")]
    pub quote_queue_wait_ms: u64,
    #[serde(default, skip_serializing_if = "simulation_zero_usize")]
    pub quote_refresh_concurrency: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_view_budget: Option<QuoteViewBudgetConfig>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteModeLimits {
    pub fast: u64,
    pub verified: u64,
}

impl QuoteModeLimits {
    fn fits(self, total: u64) -> bool {
        self.fast > 0 && self.verified > 0
            && self.fast.checked_add(self.verified).is_some_and(|sum| sum <= total)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantPolicy {
    pub auth_token: String,
    pub allowed_chains: Vec<String>,
    pub allowed_sources: Vec<String>,
    #[serde(default = "default_liquidity_sources")]
    pub allowed_liquidity_sources: Vec<String>,
    pub allowed_modes: Vec<String>,
    pub allowed_verifications: Vec<String>,
    pub quote_requests_per_minute: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote_mode_requests_per_minute: Option<QuoteModeLimits>,
    pub simulation_requests_per_minute: u64,
}

fn default_liquidity_sources() -> Vec<String> {
    vec!["local-amm".into()]
}

impl std::fmt::Debug for TenantPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TenantPolicy")
            .field("allowed_chains", &self.allowed_chains)
            .field("allowed_sources", &self.allowed_sources)
            .field("allowed_liquidity_sources", &self.allowed_liquidity_sources)
            .field("allowed_modes", &self.allowed_modes)
            .field("allowed_verifications", &self.allowed_verifications)
            .field("quote_requests_per_minute", &self.quote_requests_per_minute)
            .field("quote_mode_requests_per_minute", &self.quote_mode_requests_per_minute)
            .field(
                "simulation_requests_per_minute",
                &self.simulation_requests_per_minute,
            )
            .finish_non_exhaustive()
    }
}

fn valid_state_token(value: &str) -> bool {
    (24..=8192).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic())
}

impl Config {
    fn validate_independent_sources(&self, expected: &str) -> Result<()> {
        let enforce = self.service.require_independent_sources
            && expected != "dex-router"
            && self.service.role == "online"
            && self.service.mode == "rpc";
        for chain in &self.chains {
            validate_rpc_source_set(&chain.rpc_urls, chain.rpc_sources.as_deref(), false)?;
            if enforce && chain.owner_service == self.service.name {
                validate_rpc_source_set(&chain.rpc_urls, chain.rpc_sources.as_deref(), true)?;
            }
        }
        for stream in self.yellowstone.values() {
            let sources = std::iter::once(stream.primary_source())
                .chain(stream.failover_sources.clone())
                .collect::<Vec<_>>();
            validate_yellowstone_source_set(&sources, false)?;
            if enforce {
                validate_yellowstone_source_set(&sources, true)?;
            }
        }
        Ok(())
    }
    fn validate_tenants(&self, expected: &str) -> Result<()> {
        use std::collections::BTreeSet;
        let api = &self.api;
        if api.quote_mode_requests_per_minute.is_some_and(|limits| {
            expected != "dex-router" || !limits.fits(api.requests_per_minute)
        }) {
            return Err(err("QUOTE_MODE_LIMIT_INVALID"));
        }
        if api.tenants.is_empty() {
            return Ok(());
        }
        let invalid = || err("TENANT_POLICY_INVALID");
        if expected != "dex-router" || !valid_state_token(&api.auth_token) || api.tenants.len() > 1024
        {
            return Err(invalid());
        }
        let chains: BTreeSet<_> = self.chains.iter().map(|c| c.key.as_str()).collect();
        let mut tokens = BTreeSet::from([&api.auth_token]);
        tokens.extend(api.checkpoint_peer.iter().map(|peer| &peer.auth_token));
        tokens.extend(self.journal.checkpoint_peer_auth_tokens.values());
        tokens.extend(self.journal.source_auth_tokens.values());
        fn allowed(values: &[String], valid: impl Fn(&str) -> bool) -> bool {
            let mut seen = BTreeSet::new();
            !values.is_empty() && values.iter().all(|v| valid(v) && seen.insert(v))
        }
        fn sources(values: &[String]) -> bool {
            values.len() <= 256
                && allowed(values, |v| {
                    (1..=256).contains(&v.len()) && v.bytes().all(|b| b.is_ascii_graphic())
                })
        }
        for (id, policy) in &api.tenants {
            if !(1..=64).contains(&id.len())
                || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                || !valid_state_token(&policy.auth_token)
                || !tokens.insert(&policy.auth_token)
                || policy.quote_requests_per_minute == 0
                || policy.quote_mode_requests_per_minute
                    .is_some_and(|limits| !limits.fits(policy.quote_requests_per_minute))
                || policy.simulation_requests_per_minute == 0
                || !allowed(&policy.allowed_chains, |v| chains.contains(v))
                || !sources(&policy.allowed_sources)
                || !sources(&policy.allowed_liquidity_sources)
                || !allowed(&policy.allowed_modes, |v| matches!(v, "EXACT_IN" | "EXACT_OUT"))
                || !allowed(&policy.allowed_verifications, |v| matches!(v, "FAST" | "VERIFIED"))
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteViewBudgetConfig {
    pub per_chain_views: usize,
    pub total_views: usize,
    pub per_chain_bytes: usize,
    pub total_bytes: usize,
}

impl QuoteViewBudgetConfig {
    pub fn validate(&self) -> Result<()> {
        if self.per_chain_views == 0
            || self.per_chain_views > self.total_views
            || self.per_chain_bytes == 0
            || self.per_chain_bytes > self.total_bytes
        {
            return Err(err("QUOTE_VIEW_BUDGET_INVALID"));
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointPeerListener {
    pub listen: String,
    pub tls: TlsFiles,
    pub auth_token: String,
}

impl std::fmt::Debug for CheckpointPeerListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CheckpointPeerListener")
            .field("listen", &self.listen)
            .field("tls", &self.tls)
            .finish_non_exhaustive()
    }
}
fn api_zero_u16(value: &u16) -> bool {
    *value == 0
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Routing {
    pub max_hops: usize,
    pub max_candidates: usize,
    pub max_expansions: usize,
    pub split_parts: usize,
    pub max_splits: usize,
    pub route_activation_cost: Amount,
    pub max_state_age_ms: u64,
    pub quote_ttl_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_touched_ticks: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_pools_per_hop: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_allocation_evaluations: Option<usize>,
}

impl Routing {
    pub fn allocation_evaluation_limit(&self) -> usize {
        self.max_allocation_evaluations
            .unwrap_or(self.max_expansions)
    }
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Simulation {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "xone_domain::managed_v2_state::deserialize_present"
    )]
    pub evm_worker_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arbitrum_fee_rpc_url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub evm_profiles: BTreeMap<String, EvmSimulationProfile>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub evm_cancun_verified_chain: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub evm_cancun_verified_rpc_state: bool,
    #[serde(default, skip_serializing_if = "simulation_zero_usize")]
    pub candidate_cost_max_plans: usize,
    #[serde(default, skip_serializing_if = "simulation_zero_usize")]
    pub solana_candidate_cost_max_plans: usize,
    #[serde(default, skip_serializing_if = "simulation_zero_u64")]
    pub solana_compute_unit_price_micro_lamports: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_valuation: Option<xone_domain::native_valuation::NativeValuationConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solana_native_valuation: Option<xone_domain::native_valuation::SolanaNativeValuationConfig>,
    pub backend: String,
    pub rpc_url: String,
    pub max_gas: u64,
    pub max_state_reads: u64,
    pub timeout_ms: u64,
    pub allowed_targets: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state_file: String,
    #[serde(default, skip_serializing_if = "simulation_zero_u64")]
    pub max_state_bytes: u64,
    #[serde(default, skip_serializing_if = "simulation_zero_u64")]
    pub max_instructions: u64,
    #[serde(default, skip_serializing_if = "simulation_zero_u64")]
    pub max_memory_bytes: u64,
    #[serde(default, skip_serializing_if = "simulation_zero_usize")]
    pub concurrency: usize,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvmSimulationProfile {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub state_file: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pancake_prepared_rpc: bool,
    pub allowed_targets: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancun_verified: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cancun_rpc_state: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prague_verified: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prague_rpc_state: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub osaka_verified: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub osaka_rpc_state: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_valuation: Option<xone_domain::native_valuation::NativeValuationConfig>,
}
impl Simulation {
    fn valid_evm_worker(&self) -> bool {
        self.evm_worker_sha256.as_ref().is_none_or(|digest| {
            self.backend == "revm-fixture"
                && digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
    }

    pub fn evm_fork_verified(&self, chain: &str, fork: &str) -> bool {
        match fork {
            "cancun" => self.evm_cancun_verified(chain),
            "prague" => self.evm_profiles.get(chain).is_some_and(|p| p.prague_verified),
            "osaka" => self.evm_profiles.get(chain).is_some_and(|p| p.osaka_verified),
            _ => false,
        }
    }

    pub fn evm_fork_rpc_state(&self, chain: &str, fork: &str) -> bool {
        match fork {
            "cancun" => self.evm_cancun_rpc_state(chain),
            "prague" => self.evm_profiles.get(chain).is_some_and(|p| p.prague_verified && p.prague_rpc_state),
            "osaka" => self.evm_profiles.get(chain).is_some_and(|p| p.osaka_verified && p.osaka_rpc_state),
            _ => false,
        }
    }

    pub fn evm_cancun_verified(&self, chain: &str) -> bool {
        if self.evm_profiles.is_empty() {
            !chain.is_empty() && self.evm_cancun_verified_chain == chain
        } else {
            self.evm_profiles.get(chain).is_some_and(|p| p.cancun_verified)
        }
    }

    pub fn evm_cancun_rpc_state(&self, chain: &str) -> bool {
        self.evm_cancun_verified(chain)
            && if self.evm_profiles.is_empty() {
                self.evm_cancun_verified_rpc_state
            } else {
                self.evm_profiles.get(chain).is_some_and(|p| p.cancun_rpc_state)
            }
    }

    pub fn evm_allowed_targets(&self, chain: &str) -> &[String] {
        if self.evm_profiles.is_empty() {
            &self.allowed_targets
        } else {
            self.evm_profiles.get(chain).map_or(&[], |p| p.allowed_targets.as_slice())
        }
    }

    pub fn evm_native_valuation(
        &self,
        chain: &str,
    ) -> Option<&xone_domain::native_valuation::NativeValuationConfig> {
        if self.evm_profiles.is_empty() {
            self.native_valuation.as_ref()
        } else {
            self.evm_profiles.get(chain)?.native_valuation.as_ref()
        }
    }
}
fn valid_evm_state_file(path: &str) -> bool {
    !path.is_empty() && path.len() <= 4096 && !path.contains('\0')
}
fn valid_evm_targets(targets: &[String]) -> bool {
    !targets.is_empty()
        && targets.len() <= 64
        && targets.iter().all(|target| {
            xone_domain::protocols::validate_address(target).is_ok()
                && target != xone_domain::singleton::ZERO_ADDRESS
        })
        && targets.iter().collect::<std::collections::BTreeSet<_>>().len() == targets.len()
}
fn simulation_zero_u64(value: &u64) -> bool {
    *value == 0
}
fn simulation_zero_usize(value: &usize) -> bool {
    *value == 0
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct V3PoolConfig {
    #[serde(default)]
    pub expected_implementation: String,
    #[serde(default)]
    pub expected_implementation_code_sha256: String,
    #[serde(default)]
    pub expected_factory_code_sha256: String,
    pub expected_factory: String,
    pub expected_code_sha256: String,
    #[serde(default, skip_serializing_if = "v3_default_read_option")]
    pub tick_read_concurrency: u32,
    #[serde(default, skip_serializing_if = "v3_default_read_option")]
    pub tick_read_batch_size: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub tick_read_multicall: bool,
    pub tick_word_radius: u32,
    pub max_initialized_ticks: u32,
    pub max_steps: u32,
}
fn v3_default_read_option(value: &u32) -> bool {
    *value == 0
}
config_struct!(V2PoolConfig {
    expected_factory: String,
    expected_code_sha256: String
});
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StablePoolConfig {
    pub expected_code_sha256: String,
    #[serde(default)]
    pub expected_implementation: String,
    #[serde(default)]
    pub expected_implementation_code_sha256: String,
    #[serde(default)]
    pub expected_factory: String,
    #[serde(default)]
    pub expected_factory_code_sha256: String,
    #[serde(default)]
    pub expected_vault: String,
    #[serde(default)]
    pub expected_vault_code_sha256: String,
    #[serde(default)]
    pub pool_id: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SingletonCLPoolConfig {
    pub manager: String,
    pub expected_manager_code_sha256: String,
    pub pool_id: String,
    pub lp_fee: u32,
    pub tick_spacing: i32,
    pub parameters: String,
    pub tick_word_radius: u32,
    pub max_initialized_ticks: u32,
    pub max_steps: u32,
}
/// The canonical ProgramData PDA for classic SPL Token under Upgradeable Loader.
pub const CLASSIC_TOKEN_PROGRAMDATA: &str = "3gvYRKWyXRR9xKWe1ZjPhLY5ZJRN7KDB4rFZFGoJfFk2";
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenProgramUpgradeConfig {
    pub programdata: String,
    pub deployed_slot: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RaydiumCPMMConfig {
    pub expected_programdata: String,
    pub expected_program_code_sha256: String,
    pub expected_deployed_slot: u64,
    pub expected_token_program_code_sha256: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub capture_observation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_program_upgrade: Option<TokenProgramUpgradeConfig>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrcaWhirlpoolConfig {
    pub expected_programdata: String,
    pub expected_program_code_sha256: String,
    pub expected_deployed_slot: u64,
    pub expected_token_program_code_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_program_upgrade: Option<TokenProgramUpgradeConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_2022: Option<OrcaToken2022Config>,
    pub tick_array_starts: Vec<i32>,
    pub max_steps: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrcaToken2022Config {
    pub programdata: String,
    pub deployed_slot: u64,
    pub code_sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RaydiumCLMMConfig {
    pub expected_programdata: String,
    pub expected_program_code_sha256: String,
    pub expected_deployed_slot: u64,
    pub expected_token_program_code_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_program_upgrade: Option<TokenProgramUpgradeConfig>,
    pub tick_array_starts: Vec<i32>,
    pub max_steps: u32,
}
config_struct!(WeightedPoolConfig {
    expected_code_sha256: String,
    expected_vault: String,
    expected_vault_code_sha256: String,
    pool_id: String,
    expected_token0_code_sha256: String,
    expected_token1_code_sha256: String,
    token_policy: String
});
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiTokenConfig {
    pub token: String,
    pub expected_code_sha256: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rate_provider: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rate_provider_code_sha256: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rate_provider_context_independent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curve_ng_erc4626: Option<CurveNGErc4626Config>,
    #[serde(default)]
    pub curve_ng_oracle: Option<CurveNGOracleConfig>,
    #[serde(default)]
    pub curve_ng_rebasing: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CurveNGOracleConfig {
    pub provider: String,
    pub provider_code_sha256: String,
    pub selector: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CurveNGErc4626Config {
    pub underlying_token: String,
    pub underlying_code_sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiAssetConfig {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "xone_domain::managed_v2_state::deserialize_present"
    )]
    pub managed_v2: Option<ManagedV2PoolConfig>,
    #[serde(default)]
    pub expected_lp_token: String,
    #[serde(default)]
    pub expected_lp_token_code_sha256: String,
    #[serde(default)]
    pub expected_base_pool_code_sha256: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub enable_underlying: bool,
    pub expected_code_sha256: String,
    #[serde(default)]
    pub expected_implementation: String,
    #[serde(default)]
    pub expected_implementation_code_sha256: String,
    #[serde(default)]
    pub expected_vault: String,
    #[serde(default)]
    pub expected_vault_code_sha256: String,
    #[serde(default)]
    pub pool_id: String,
    pub tokens: Vec<MultiTokenConfig>,
    pub token_policy: String,
}
config_struct!(InfinityBinConfig {
    manager: String,
    expected_manager_code_sha256: String,
    vault: String,
    expected_vault_code_sha256: String,
    pool_id: String,
    bin_step: u32,
    lp_fee: u32,
    hooks: Option<String>,
    hook_model: Option<String>,
    expected_token0_code_sha256: String,
    expected_token1_code_sha256: String,
    token_policy: String,
    max_bins: u32,
    max_tree_words: u32,
    max_steps: u32
});
config_struct!(SingletonAdvancedPoolConfig {
    protocol: String,
    manager: String,
    expected_manager_code_sha256: String,
    pool_id: String,
    currency0: String,
    currency1: String,
    key_fee: u32,
    tick_spacing: i32,
    hooks: String,
    parameters: String,
    hook_model: Option<String>,
    tick_word_radius: u32,
    max_initialized_ticks: u32,
    max_steps: u32
});
config_struct!(LfjConfig {
    expected_code_sha256: String,
    expected_implementation: String,
    expected_implementation_code_sha256: String,
    expected_factory: String,
    expected_factory_code_sha256: String,
    expected_token0_code_sha256: String,
    expected_token1_code_sha256: String,
    bin_step: u32,
    token_policy: String,
    max_bins: u32,
    max_steps: u32
});
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeteoraConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token2022_upgrade: Option<TokenProgramUpgradeConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitmap_extension: Option<String>,
    pub expected_programdata: String,
    pub expected_program_code_sha256: String,
    pub expected_deployed_slot: u64,
    pub expected_token_program_code_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_program_upgrade: Option<TokenProgramUpgradeConfig>,
    pub bin_array_indices: Vec<i64>,
    pub max_steps: u32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PumpConfig {
    pub expected_programdata: String,
    pub expected_deployed_slot: u64,
    pub expected_program_code_sha256: String,
    pub expected_fee_programdata: String,
    pub expected_fee_deployed_slot: u64,
    pub expected_fee_program_code_sha256: String,
    pub expected_token_program_code_sha256: String,
    pub user: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_program_upgrade: Option<TokenProgramUpgradeConfig>,
}
config_struct!(TridentConfig {
    expected_pool_code_sha256: String,
    factory: xone_domain::trident::ContractIdentity,
    master_deployer: xone_domain::trident::ContractIdentity,
    bento_box: xone_domain::trident::ContractIdentity,
    token_implementations: Option<[Option<xone_domain::trident::ContractIdentity>; 2]>,
    expected_token_code_sha256: [String; 2],
    token_policy: String,
    twap: bool,
});
config_struct!(PoolConfig {trident_constant_product:Option<TridentConfig>,pump:Option<PumpConfig>,meteora:Option<MeteoraConfig>,pancake_bsc_lm:Option<PancakeBscLmConfig>,pancake_lm:Option<PancakeLmConfig>,slipstream_context:Option<SlipstreamContextConfig>,lfj:Option<LfjConfig>,infinity_bin:Option<InfinityBinConfig>,singleton_advanced:Option<SingletonAdvancedPoolConfig>,multi_asset:Option<MultiAssetConfig>,weighted:Option<WeightedPoolConfig>,raydium_clmm:Option<RaydiumCLMMConfig>,orca_whirlpool:Option<OrcaWhirlpoolConfig>,raydium_cpmm:Option<RaydiumCPMMConfig>,singleton_cl:Option<SingletonCLPoolConfig>,id:String,protocol:String,token0:String,token1:String,fee_numerator:u64,fee_denominator:u64,program_id:String,accounts:Vec<String>,v3:Option<V3PoolConfig>,v2:Option<V2PoolConfig>,stable:Option<StablePoolConfig>});
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RpcSourceIdentity {
    pub provider: String,
    pub failure_domain: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chain {
    pub key: String,
    pub owner_service: String,
    pub assignment_version: u64,
    pub genesis_hash: String,
    pub rpc_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rpc_sources: Option<Vec<RpcSourceIdentity>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solana_rpc_account_batch_size: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_state_age_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_attempt_budget_ms: Option<u64>,
    /// Resolved from the admitted Yellowstone catalog.
    #[serde(skip)]
    pub solana_capture_execution_accounts: bool,
    pub pools: Vec<PoolConfig>,
    pub confirmation_tag: String,
    pub auto_reorg_window: u64,
    #[serde(default, skip_serializing_if = "simulation_zero_u64")]
    pub analysis_interval_ms: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveRetention {
    pub max_segments: usize,
    pub max_bytes: u64,
}
/// Bounded current-account discovery under operator-approved deployments.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolanaCatalogDiscovery {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub template_pool_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub token_pairs: Vec<[String; 2]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub templates: Vec<SolanaDiscoveryTemplate>,
    pub interval_ms: u64,
    pub max_dynamic_pools: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolanaDiscoveryTemplate {
    pub template_pool_id: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub token_pairs: Vec<[String; 2]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub explicit_pools: Vec<SolanaDiscoveryAddress>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SolanaDiscoveryAddress {
    pub pool_id: String,
    pub token_pair: [String; 2],
}

impl SolanaCatalogDiscovery {
    pub fn candidates(&self) -> impl Iterator<Item = (&str, &[String; 2], Option<&str>)> {
        self.token_pairs
            .iter()
            .map(|pair| (self.template_pool_id.as_str(), pair, None))
            .chain(self.templates.iter().flat_map(|template| {
                let id = template.template_pool_id.as_str();
                template.token_pairs.iter().map(move |pair| (id, pair, None)).chain(
                    template.explicit_pools.iter().map(move |entry| {
                        (id, &entry.token_pair, Some(entry.pool_id.as_str()))
                    }),
                )
            }))
    }
}

/// Explicit per-chain budgets. A public/self-hosted Geyser needs no token.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct YellowstoneConfig {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shared_reclamation: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive_retention: Option<ArchiveRetention>,
    #[serde(default)]
    pub require_native_transaction_witness: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_native_receipt_witness: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_native_receipt_details_witness: bool,
    /// Operator-selected independent finalized JSON-RPC providers, in fallback order.
    /// On mainnet their hosts and known operators must differ from the online sources.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub finalized_witness_rpc_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_discovery: Option<SolanaCatalogDiscovery>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failover_sources: Vec<YellowstoneSourceConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_domain: Option<String>,
    pub endpoint: String,
    pub source_id: String,
    pub proto_commit: String,
    #[serde(default)]
    pub token_file: Option<String>,
    pub allow_loopback_plaintext: bool,
    pub connect_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    pub wal_ack_timeout_ms: u64,
    pub reconnect_delay_ms: u64,
    pub max_frame_bytes: usize,
    pub max_wal_bytes: usize,
    pub max_wal_records: usize,
    pub max_replay_records: usize,
    pub max_replay_slots: u64,
    pub max_stream_bytes: usize,
    pub max_stream_slots: usize,
    pub max_stream_updates: usize,
    pub max_manifest_bytes: usize,
    pub max_catalog_pools: usize,
    pub manifest_directory: String,
    pub catalog_file: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct YellowstoneSourceConfig {
    pub endpoint: String,
    pub source_id: String,
    #[serde(default)]
    pub token_file: Option<String>,
    pub allow_loopback_plaintext: bool,
    pub manifest_directory: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_domain: Option<String>,
}
impl YellowstoneConfig {
    pub fn primary_source(&self) -> YellowstoneSourceConfig {
        YellowstoneSourceConfig {
            endpoint: self.endpoint.clone(),
            source_id: self.source_id.clone(),
            token_file: self.token_file.clone(),
            allow_loopback_plaintext: self.allow_loopback_plaintext,
            manifest_directory: self.manifest_directory.clone(),
            provider: self.provider.clone(),
            failure_domain: self.failure_domain.clone(),
        }
    }

    pub fn has_source(&self, source_id: &str) -> bool {
        self.source_id == source_id
            || self
                .failover_sources
                .iter()
                .any(|source| source.source_id == source_id)
    }

    pub fn validate(&self) -> Result<()> {
        let fail = || err("YELLOWSTONE_CONFIG_CONSTRAINT");
        if self.archive_retention.as_ref().is_some_and(|a| {
            !(1..=4096).contains(&a.max_segments)
                || !(1..=4 * 1024 * 1024 * 1024u64).contains(&a.max_bytes)
        }) {
            return Err(fail());
        }
        if self.proto_commit != "10f0af69d150637d8e3eaaf83b179d640988dd3c"
            || self.failover_sources.len() > 7
            || self.finalized_witness_rpc_urls.len() > 8
            || self.catalog_file.is_empty()
            || [
                self.connect_timeout_ms,
                self.idle_timeout_ms,
                self.wal_ack_timeout_ms,
                self.reconnect_delay_ms,
            ]
            .iter()
            .any(|v| !(1..=300_000).contains(v))
            || !(1..=32 * 1024 * 1024).contains(&self.max_frame_bytes)
            || !(self.max_frame_bytes..=4 * 1024 * 1024 * 1024usize).contains(&self.max_wal_bytes)
            || !(1..=1_000_000).contains(&self.max_wal_records)
            || !(1..=self.max_wal_records).contains(&self.max_replay_records)
            || !(1..=4096).contains(&self.max_replay_slots)
            || !(self.max_frame_bytes..=1024 * 1024 * 1024).contains(&self.max_stream_bytes)
            || !(1..=4096).contains(&self.max_stream_slots)
            || !(1..=1_000_000).contains(&self.max_stream_updates)
            || !(1..=32 * 1024 * 1024).contains(&self.max_manifest_bytes)
            || !(1..=100_000).contains(&self.max_catalog_pools)
        {
            return Err(fail());
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut endpoints = std::collections::BTreeSet::new();
        let primary = self.primary_source();
        if self.shared_reclamation
            && (self.failover_sources.len() != 1
                || self.failover_sources[0].manifest_directory == primary.manifest_directory)
        {
            return Err(fail());
        }
        for source in std::iter::once(&primary).chain(&self.failover_sources) {
            if !ids.insert(&source.source_id) || !endpoints.insert(source.validate_endpoint()?) {
                return Err(fail());
            }
        }
        for endpoint in &self.finalized_witness_rpc_urls {
            let url = url::Url::parse(endpoint).map_err(|_| fail())?;
            let host = url.host_str().ok_or_else(fail)?;
            let loopback = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
            if !(url.scheme() == "https"
                || url.scheme() == "http" && self.allow_loopback_plaintext && loopback)
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
            {
                return Err(fail());
            }
            let host = host
                .trim_end_matches('.')
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_ascii_lowercase();
            let port = url.port_or_known_default().filter(|port| *port != 0).ok_or_else(fail)?;
            if !endpoints.insert((host, port)) {
                return Err(fail());
            }
        }
        if let Some(discovery) = &self.catalog_discovery {
            if self.finalized_witness_rpc_urls.is_empty()
                || !(1..=64).contains(&discovery.candidates().take(65).count())
                || !(1_000..=300_000).contains(&discovery.interval_ms)
                || !(1..=32.min(self.max_catalog_pools)).contains(&discovery.max_dynamic_pools)
                || discovery.template_pool_id.is_empty() != discovery.token_pairs.is_empty()
                || discovery.templates.iter().any(|template| {
                    template.token_pairs.is_empty() && template.explicit_pools.is_empty()
                })
            {
                return Err(fail());
            }
            let mut pairs = std::collections::BTreeSet::new();
            let mut explicit = std::collections::BTreeSet::new();
            for (template, [token0, token1], pool) in discovery.candidates() {
                xone_domain::raydium::validate_pubkey(template)?;
                let first = xone_domain::raydium::validate_pubkey(token0)?;
                let second = xone_domain::raydium::validate_pubkey(token1)?;
                if first >= second {
                    return Err(fail());
                }
                if let Some(pool) = pool {
                    xone_domain::raydium::validate_pubkey(pool)?;
                    if pool == template || !explicit.insert(pool) {
                        return Err(fail());
                    }
                } else if !pairs.insert((template, first, second)) {
                    return Err(fail());
                }
            }
        }
        Ok(())
    }

    fn validate_mainnet_finalized_witnesses(&self, rpc_urls: &[String]) -> Result<()> {
        if self.finalized_witness_rpc_urls.is_empty() {
            return Ok(());
        }
        let operators = std::iter::once(&self.endpoint)
            .chain(self.failover_sources.iter().map(|source| &source.endpoint))
            .chain(rpc_urls)
            .map(|endpoint| mainnet_witness_operator(endpoint, false))
            .collect::<Result<std::collections::BTreeSet<_>>>()?;
        for endpoint in &self.finalized_witness_rpc_urls {
            if operators.contains(&mainnet_witness_operator(endpoint, true)?) {
                return Err(err("YELLOWSTONE_FINALIZED_WITNESS_INDEPENDENCE"));
            }
        }
        Ok(())
    }
}

/// Reject obvious operator overlap. Distinct hosts do not establish independent
/// infrastructure. Only a pair of loopback endpoints may use plaintext.
pub fn validate_base_receipt_witness(primary: &str, witness: &str) -> Result<()> {
    validate_receipt_witness(primary, witness, "BASE_RECEIPT_WITNESS_CONFIG")
}

pub fn validate_lfj_receipt_witness(primary: &str, witness: &str) -> Result<()> {
    validate_receipt_witness(primary, witness, "LFJ_RECEIPT_WITNESS_CONFIG")
}

pub fn validate_pancake_receipt_witness(primary: &str, witness: &str) -> Result<()> {
    validate_receipt_witness(primary, witness, "PANCAKE_RECEIPT_WITNESS_CONFIG")
}

pub fn validate_solana_receipt_witness(primary: &str, witness: &str) -> Result<()> {
    validate_receipt_witness(primary, witness, "RECEIPT_WITNESS_NOT_DISTINCT")
}

fn validate_receipt_witness(primary: &str, witness: &str, code: &'static str) -> Result<()> {
    let invalid = || err(code);
    let parse = |endpoint: &str| {
        let url = url::Url::parse(endpoint).map_err(|_| invalid())?;
        let port = url
            .port_or_known_default()
            .filter(|p| *p != 0)
            .ok_or_else(invalid)?;
        if !matches!(url.scheme(), "https" | "http")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || endpoint.contains('\\')
            || endpoint
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
            || !endpoint.split_once("://").is_some_and(|(_, rest)| {
                let authority = rest.split(['/', '?']).next().unwrap_or_default();
                !authority.is_empty() && !authority.contains('@')
            })
        {
            return Err(invalid());
        }
        let loopback = match url.host().ok_or_else(invalid)? {
            url::Host::Domain(host) => host.trim_end_matches('.') == "localhost",
            url::Host::Ipv4(ip) => ip.is_loopback(),
            url::Host::Ipv6(ip) => ip
                .to_ipv4_mapped()
                .map_or(ip.is_loopback(), |v| v.is_loopback()),
        };
        Ok((loopback, port))
    };
    let (local, port) = parse(primary)?;
    let (other_local, other_port) = parse(witness)?;
    if local && other_local {
        return (port != other_port).then_some(()).ok_or_else(invalid);
    }
    let operator = |endpoint| mainnet_witness_operator(endpoint, true).map_err(|_| invalid());
    if operator(primary)? == operator(witness)? {
        return Err(invalid());
    }
    Ok(())
}

fn mainnet_witness_operator(endpoint: &str, witness: bool) -> Result<String> {
    let invalid = || err("YELLOWSTONE_FINALIZED_WITNESS_INDEPENDENCE");
    let url = url::Url::parse(endpoint).map_err(|_| invalid())?;
    if witness && url.scheme() != "https" {
        return Err(invalid());
    }
    use std::net::IpAddr;
    let ip = match url.host().ok_or_else(invalid)? {
        url::Host::Domain(host) => {
            let host = host.trim_end_matches('.').to_ascii_lowercase();
            if host.is_empty() || witness && (host == "localhost" || host.ends_with(".localhost")) {
                return Err(invalid());
            }
            // Alchemy acquired Blast API. Keep this alias aligned with the independent RPC verifier.
            if ["alchemy.com", "blastapi.io"].into_iter().any(|domain| {
                host == domain
                    || host
                        .strip_suffix(domain)
                        .is_some_and(|stem| stem.ends_with('.'))
            }) {
                return Ok("alchemy.com".into());
            }
            return Ok(host);
        }
        url::Host::Ipv4(addr) => IpAddr::V4(addr),
        url::Host::Ipv6(addr) => addr.to_ipv4_mapped().map_or(IpAddr::V6(addr), IpAddr::V4),
    };
    if witness && (ip.is_loopback() || ip.is_unspecified()) {
        return Err(invalid());
    }
    Ok(ip.to_string())
}

impl YellowstoneSourceConfig {
    fn validate_endpoint(&self) -> Result<(String, u16)> {
        let fail = || err("YELLOWSTONE_CONFIG_CONSTRAINT");
        if self.source_id.is_empty()
            || self.source_id.len() > 128
            || !self
                .source_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            || self.endpoint.contains(['@', '?', '#'])
            || self.manifest_directory.is_empty()
            || self.token_file.as_ref().is_some_and(String::is_empty)
        {
            return Err(fail());
        }
        let authority = self
            .endpoint
            .strip_prefix("https://")
            .or_else(|| self.endpoint.strip_prefix("http://"))
            .ok_or_else(fail)?;
        let authority = authority.strip_suffix('/').unwrap_or(authority);
        if authority.is_empty()
            || authority.contains('/')
            || !authority.is_ascii()
            || authority
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(fail());
        }
        let (name, port) = if authority.starts_with('[') {
            let end = authority.find(']').ok_or_else(fail)?;
            authority[1..end]
                .parse::<std::net::Ipv6Addr>()
                .map_err(|_| fail())?;
            let suffix = &authority[end + 1..];
            (
                &authority[..end + 1],
                if suffix.is_empty() {
                    None
                } else {
                    Some(suffix.strip_prefix(':').ok_or_else(fail)?)
                },
            )
        } else {
            match authority.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (authority, None),
            }
        };
        if name.is_empty()
            || (!name.starts_with('[')
                && !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-'))
            || port.is_some_and(|p| p.parse::<u16>().map_or(true, |n| n == 0))
        {
            return Err(fail());
        }
        let host = self.endpoint.strip_prefix("http://");
        if !(self.endpoint.starts_with("https://")
            || self.allow_loopback_plaintext
                && host.is_some_and(|h| {
                    h == "localhost"
                        || h.starts_with("localhost:")
                        || h == "127.0.0.1"
                        || h.starts_with("127.0.0.1:")
                        || h == "[::1]"
                        || h.starts_with("[::1]:")
                }))
        {
            return Err(fail());
        }
        let name = if name.starts_with('[') {
            name[1..name.len() - 1]
                .parse::<std::net::Ipv6Addr>()
                .map_err(|_| fail())?
                .to_string()
        } else {
            name.trim_end_matches('.').to_ascii_lowercase()
        };
        if name.is_empty() {
            return Err(fail());
        }
        let port = port.and_then(|p| p.parse().ok()).unwrap_or_else(|| {
            if self.endpoint.starts_with("https://") { 443 } else { 80 }
        });
        Ok((name, port))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub control: Control,
    pub service: Service,
    pub startup: Startup,
    pub history: History,
    pub logging: Logging,
    pub journal: Journal,
    pub state: State,
    pub api: Api,
    pub chains: Vec<Chain>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub yellowstone: BTreeMap<String, YellowstoneConfig>,
    #[serde(default)]
    pub routing: Routing,
    #[serde(default)]
    pub simulation: Simulation,
}
impl Default for Routing {
    fn default() -> Self {
        Self {
            max_hops: 0,
            max_candidates: 0,
            max_expansions: 0,
            split_parts: 0,
            max_splits: 0,
            route_activation_cost: "0".parse().expect("zero amount"),
            max_state_age_ms: 0,
            quote_ttl_ms: 0,
            max_touched_ticks: None,
            max_pools_per_hop: None,
            max_allocation_evaluations: None,
        }
    }
}
#[derive(Clone)]
pub struct ConfigSnapshot {
    pub config: Config,
    pub release: String,
    pub public_hash: String,
    pub economic_hash: String,
    pub root: PathBuf,
    pub token: String,
    pub control_dsn: String,
}
pub trait ConfigProvider {
    fn load(&self, path: &Path) -> Result<Vec<u8>>;
}
pub struct FileConfigProvider;
impl ConfigProvider for FileConfigProvider {
    fn load(&self, path: &Path) -> Result<Vec<u8>> {
        let meta = fs::metadata(path).map_err(|_| err("CONFIG_FILE_UNREADABLE"))?;
        if !meta.is_file() || meta.len() > 4 * 1024 * 1024 {
            return Err(err("CONFIG_FILE_LIMIT"));
        }
        let file = fs::File::open(path).map_err(|_| err("CONFIG_FILE_UNREADABLE"))?;
        let mut b = Vec::new();
        file.take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut b)
            .map_err(|_| err("CONFIG_FILE_UNREADABLE"))?;
        if b.len() > 4 * 1024 * 1024 {
            return Err(err("CONFIG_FILE_LIMIT"));
        }
        Ok(b)
    }
}
pub fn decode_document(b: &[u8]) -> Result<serde_json::Value> {
    let text = std::str::from_utf8(b).map_err(|_| err("INVALID_YAML"))?;
    if text.contains("${") {
        return Err(err("ENV_INTERPOLATION_FORBIDDEN"));
    }
    // Reject aliases before deserializing. Anchors and tags outside quotes are deliberately unsupported.
    let mut quote = None;
    let mut escape = false;
    let mut comment = false;
    let mut prev = ' ';
    for c in text.chars() {
        if comment {
            if c == '\n' {
                comment = false;
            }
            prev = c;
            continue;
        }
        if let Some(q) = quote {
            if escape {
                escape = false;
            } else if c == '\\' && q == '"' {
                escape = true;
            } else if c == q {
                quote = None;
            }
        } else if c == '"' || c == '\'' {
            quote = Some(c);
        } else if c == '#' && prev.is_whitespace() {
            comment = true;
        } else if (c == '&' || c == '*' || c == '!')
            && (prev.is_whitespace() || [':', '[', ',', '{'].contains(&prev))
        {
            return Err(err("YAML_ALIAS_OR_TAG"));
        }
        prev = c;
    }
    // serde_yaml's Mapping rejects duplicate keys before conversion to JSON maps.
    let yaml: serde_yaml::Value =
        serde_yaml::from_slice(b).map_err(|_| err("INVALID_YAML_OR_DUPLICATE_KEY"))?;
    fn depth(v: &serde_yaml::Value, d: usize) -> Result<()> {
        if d > 32 {
            return Err(err("YAML_DEPTH"));
        }
        match v {
            serde_yaml::Value::Mapping(m) => {
                for (k, v) in m {
                    if k.as_str() == Some("<<") {
                        return Err(err("YAML_MERGE_FORBIDDEN"));
                    }
                    depth(v, d + 1)?
                }
            }
            serde_yaml::Value::Sequence(v) => {
                for x in v {
                    depth(x, d + 1)?
                }
            }
            serde_yaml::Value::Tagged(_) => return Err(err("YAML_TAG_FORBIDDEN")),
            _ => {}
        }
        Ok(())
    }
    depth(&yaml, 0)?;
    let v = serde_json::to_value(yaml).map_err(|_| err("INVALID_YAML"))?;
    if !v.is_object() {
        return Err(err("CONFIG_REQUIRES_MAP"));
    }
    Ok(v)
}

fn check_role_schema(value: &serde_json::Value, expected: &str) -> Result<()> {
    fn has_key(value: &serde_json::Value, keys: &[&str]) -> bool {
        keys.iter().any(|key| value.get(*key).is_some())
    }

    if value["chains"].as_array().is_some_and(|chains| {
        chains.iter().any(|chain| {
            chain
                .get("baseline_attempt_budget_ms")
                .is_some_and(|value| !value.is_u64())
        })
    }) {
        return Err(err("CHAIN_BASELINE_ATTEMPT_BUDGET_INVALID"));
    }

    if value["chains"].as_array().is_some_and(|chains| {
        chains.iter().any(|chain| {
            chain
                .get("max_state_age_ms")
                .is_some_and(serde_json::Value::is_null)
        })
    }) {
        return Err(err("CHAIN_MAX_STATE_AGE_INVALID"));
    }

    if ["tls", "state_control_listen", "checkpoint_peer"]
        .iter()
        .any(|key| value["api"].get(*key).is_some_and(serde_json::Value::is_null))
        || ["source_tls", "checkpoint_peer_tls"].iter().any(|key| {
            value["journal"].get(*key).is_some_and(serde_json::Value::is_null)
        })
    {
        return Err(err("CONFIG_SCHEMA_MISMATCH"));
    }

    // The role-specific schemas previously rejected these keys even when their
    // values were empty. Check the document before serde supplies defaults.
    let foreign_key = match expected {
        "chain-parser-rust" => {
            has_key(
                &value["api"],
                &[
                    "direct_v2_preparation",
                    "pancake_v3_preparation",
                    "trident_execution",
                    "base_v3_split_execution",
                    "base_slipstream_execution",
                    "lfj_single_execution",
                    "lfj_v3_execution",
                    "base_receipt_witness_rpc",
                    "lfj_receipt_witness_rpc",
                    "pancake_receipt_witness_rpc",
                    "quote_view_budget",
                    "quote_queue_capacity",
                    "quote_queue_wait_ms",
                    "quote_refresh_concurrency",
                    "tenants",
                ],
            ) || has_key(
                &value["routing"],
                &[
                    "max_touched_ticks",
                    "max_pools_per_hop",
                    "max_allocation_evaluations",
                ],
            ) || has_key(
                &value["simulation"],
                &["arbitrum_fee_rpc_url", "evm_worker_sha256"],
            ) || value["simulation"]["evm_profiles"]
                .as_object()
                .is_some_and(|profiles| {
                    profiles
                        .values()
                        .any(|profile| has_key(profile, &["pancake_prepared_rpc"]))
                })
        }
        "dex-router" => {
            has_key(
                &value["history"],
                &[
                    "solana_rpc_urls",
                    "solana_dedicated_rpc_pacing",
                    "solana_rpc_read_timeout_ms",
                    "solana_parallel_pages",
                    "solana_archive_max_bytes",
                    "solana_archive_max_pages",
                    "solana_archive_offload",
                ],
            ) || value["yellowstone"].as_object().is_some_and(|streams| {
                streams.values().any(|stream| {
                    has_key(
                        stream,
                        &[
                            "require_native_transaction_witness",
                            "require_native_receipt_witness",
                            "require_native_receipt_details_witness",
                            "finalized_witness_rpc_urls",
                            "catalog_discovery",
                        ],
                    )
                })
            })
        }
        _ => false,
    };
    if foreign_key {
        return Err(err("CONFIG_SCHEMA_MISMATCH"));
    }
    Ok(())
}

#[cfg(test)]
mod role_schema_tests {
    use super::check_role_schema;
    use serde_json::json;

    #[test]
    fn solana_block_commits_default_is_false_and_public_encoding_is_stable() {
        let base = json!({"name":"chain-parser-rust", "role":"online", "mode":"rpc"});
        let explicit = json!({"name":"chain-parser-rust", "role":"online", "mode":"rpc", "solana_block_commits":false});
        let omitted: super::Service = serde_json::from_value(base).unwrap();
        let with_false: super::Service = serde_json::from_value(explicit).unwrap();
        assert!(!omitted.solana_block_commits);
        assert_eq!(serde_json::to_value(omitted).unwrap(), serde_json::to_value(with_false).unwrap());
        for invalid in [json!(null), json!(0), json!("false"), json!([])] {
            let mut value = json!({"name":"chain-parser-rust", "role":"online", "mode":"rpc"});
            value["solana_block_commits"] = invalid;
            assert!(serde_json::from_value::<super::Service>(value).is_err());
        }
    }

    #[test]
    fn evm_worker_requires_an_explicit_digest_and_local_backend() {
        let mut sim = super::Simulation {
            backend: "revm-fixture".into(),
            ..Default::default()
        };
        let mut doc = serde_json::to_value(&sim).unwrap();
        assert!(doc.get("evm_worker_sha256").is_none());
        assert!(sim.valid_evm_worker());
        for invalid in [json!(null), json!(1), json!(false)] {
            doc["evm_worker_sha256"] = invalid;
            assert!(serde_json::from_value::<super::Simulation>(doc.clone()).is_err());
        }
        for invalid in [
            String::new(),
            "0".repeat(63),
            "0".repeat(65),
            "A".repeat(64),
            "g".repeat(64),
        ] {
            sim.evm_worker_sha256 = Some(invalid);
            assert!(!sim.valid_evm_worker());
        }
        sim.evm_worker_sha256 = Some("af02".repeat(16));
        assert!(sim.valid_evm_worker());
        sim.backend = "disabled".into();
        assert!(!sim.valid_evm_worker());
    }

    #[test]
    fn trace_sampling_keeps_legacy_encoding_and_requires_a_bounded_integer() {
        let mut value = json!({
            "level":"info", "format":"json", "queue_capacity":64, "max_event_bytes":4096
        });
        let decode = |v| serde_json::from_value::<super::Logging>(v);
        let original = decode(value.clone()).unwrap();
        assert_eq!(original.trace_sample_every, None);
        assert_eq!(serde_json::to_value(original).unwrap(), value);
        for invalid in [json!(null), json!(-1), json!(1.0), json!("1"), json!(true)] {
            value["trace_sample_every"] = invalid;
            assert!(decode(value.clone()).is_err());
        }
        for n in [0, 1, 1_000_000, 1_000_001] {
            value["trace_sample_every"] = json!(n);
            let logging = decode(value.clone()).unwrap();
            assert_eq!(logging.valid_trace_sampling(), (1..=1_000_000).contains(&n));
        }
    }

    #[test]
    fn baseline_attempt_budget_requires_an_unsigned_integer() {
        for value in [json!(null), json!("1"), json!(-1), json!(1.0), json!(true)] {
            let document = json!({"chains": [{}, {"baseline_attempt_budget_ms": value}]});
            assert_eq!(
                check_role_schema(&document, "chain-parser-rust")
                    .unwrap_err()
                    .0,
                "CHAIN_BASELINE_ATTEMPT_BUDGET_INVALID"
            );
        }
    }

    #[test]
    fn explicit_null_chain_age_does_not_disable_the_limit() {
        let document = json!({"chains": [{}, {"max_state_age_ms": null}]});
        assert_eq!(
            check_role_schema(&document, "chain-parser-rust")
                .unwrap_err()
                .0,
            "CHAIN_MAX_STATE_AGE_INVALID"
        );
    }

    #[test]
    fn state_control_listener_requires_explicit_private_ip_and_port() {
        for address in ["127.0.0.1:8192", "10.2.1.1:8192", "[fd00::1]:8192"] {
            assert!(super::valid_private_listener(address), "{address}");
        }
        for address in [
            "0.0.0.0:8192",
            "127.0.0.1:0",
            "localhost:8192",
            "203.0.113.1:8192",
            "[::]:8192",
            "[::ffff:127.0.0.1]:8192",
        ] {
            assert!(!super::valid_private_listener(address), "{address}");
        }
    }

    #[test]
    fn explicit_empty_values_do_not_bypass_role_schemas() {
        let documents = [
            (
                json!({"routing": {"max_touched_ticks": null}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"api": {"direct_v2_preparation": {}}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"simulation": {"arbitrum_fee_rpc_url": null}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"simulation": {"evm_worker_sha256": null}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"simulation": {"evm_profiles": {"evm:56": {"pancake_prepared_rpc": false}}}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"api": {"trident_execution": {}}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"api": {"lfj_single_execution": {}}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"api": {"lfj_v3_execution": {}}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"api": {"base_v3_split_execution": {}}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"api": {"base_slipstream_execution": {}}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"api": {"pancake_receipt_witness_rpc": ""}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"api": {"lfj_receipt_witness_rpc": ""}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"api": {"base_receipt_witness_rpc": ""}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"api": {"tenants": {}}}),
                "chain-parser-rust",
                "dex-router",
            ),
            (
                json!({"history": {"solana_archive_offload": false}}),
                "dex-router",
                "chain-parser-rust",
            ),
            (
                json!({"yellowstone": {"solana:test": {"finalized_witness_rpc_urls": []}}}),
                "dex-router",
                "chain-parser-rust",
            ),
        ];
        for (document, forbidden, allowed) in documents {
            assert_eq!(
                check_role_schema(&document, forbidden).unwrap_err().0,
                "CONFIG_SCHEMA_MISMATCH",
            );
            check_role_schema(&document, allowed).unwrap();
        }
    }
}

pub fn load(path: impl AsRef<Path>, expected: &str) -> Result<ConfigSnapshot> {
    let provider = FileConfigProvider;
    let path = fs::canonicalize(path).map_err(|_| err("CONFIG_PATH"))?;
    let root = path
        .parent()
        .ok_or_else(|| err("CONFIG_PATH"))?
        .to_path_buf();
    let value = decode_document(&provider.load(&path)?)?;
    check_role_schema(&value, expected)?;
    let config: Config =
        serde_json::from_value(value.clone()).map_err(|_| err("CONFIG_SCHEMA_MISMATCH"))?;
    config.validate(expected)?;
    if config.journal.transport == "kafka" {
        config.journal.kafka.connection(&root)?;
    }
    if let Some(tls) = &config.api.tls {
        tls.server_config(&root)?;
    }
    if let Some(tls) = &config.journal.source_tls {
        tls.client_config(&root)?;
    }
    if let Some(peer) = &config.api.checkpoint_peer {
        peer.tls.server_config(&root)?;
    }
    if let Some(tls) = &config.journal.checkpoint_peer_tls {
        tls.client_config(&root)?;
    }
    let token = config.api.auth_token.clone();
    let mut public_value = value;
    // Match the compiler's typed defaults in Go while removing credentials.
    // Omitted/explicit default checkpoint options must have one public identity.
    let mut public_api =
        serde_json::to_value(&config.api).map_err(|_| err("CONFIG_SCHEMA_MISMATCH"))?;
    public_api
        .as_object_mut()
        .ok_or_else(|| err("CONFIG_SCHEMA_MISMATCH"))?
        .remove("auth_token");
    if let Some(tenants) = public_api
        .get_mut("tenants")
        .and_then(serde_json::Value::as_object_mut)
    {
        for policy in tenants.values_mut() {
            policy
                .as_object_mut()
                .ok_or_else(|| err("CONFIG_SCHEMA_MISMATCH"))?
                .remove("auth_token");
        }
    }
    if let Some(peer) = public_api
        .get_mut("checkpoint_peer")
        .and_then(serde_json::Value::as_object_mut)
    {
        peer.remove("auth_token");
    }
    public_value["api"] = public_api;
    // Normalize only the new flag before hashing. Keep legacy service fields
    // byte-for-byte compatible, including an explicitly supplied false value.
    if let Some(service) = public_value.get_mut("service").and_then(serde_json::Value::as_object_mut) {
        if config.service.solana_block_commits {
            service.insert("solana_block_commits".into(), serde_json::Value::Bool(true));
        } else {
            service.remove("solana_block_commits");
        }
    }
    let mut public_journal =
        serde_json::to_value(&config.journal).map_err(|_| err("CONFIG_SCHEMA_MISMATCH"))?;
    let journal_fields = public_journal
        .as_object_mut()
        .ok_or_else(|| err("CONFIG_SCHEMA_MISMATCH"))?;
    journal_fields.remove("source_auth_tokens");
    journal_fields.remove("checkpoint_peer_auth_tokens");
    public_value["journal"] = public_journal;
    let public_hash = hash(&public_value)?;
    let mut policy = serde_json::json!({
        "routing": public_value.get("routing"),
        "simulation": public_value.get("simulation"),
        "chains": public_value.get("chains"),
    });
    if expected == "dex-router" {
        // Only the solver deadline affects ranking. Keep admission and credentials out.
        policy["api"] = serde_json::json!({"quote_timeout_ms": config.api.quote_timeout_ms});
    }
    let economic_hash = hash(&policy)?;
    let control_dsn = if config.control.backend == "postgres" {
        let path = root.join(&config.control.dsn_file);
        let meta = fs::metadata(&path).map_err(|_| err("CONTROL_SECRET_PERMISSIONS"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err(err("CONTROL_SECRET_PERMISSIONS"));
            }
        }
        if !meta.is_file() || meta.len() > 4096 {
            return Err(err("CONTROL_SECRET_INVALID"));
        }
        String::from_utf8(provider.load(&path)?)
            .map_err(|_| err("CONTROL_SECRET_INVALID"))?
            .trim()
            .to_owned()
    } else {
        String::new()
    };
    Ok(ConfigSnapshot {
        control_dsn,
        config,
        release: path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("config")
            .to_owned(),
        public_hash,
        economic_hash,
        root,
        token,
    })
}
impl Config {
    fn capped_age_ms(&self, chain_key: &str, global: u64) -> u64 {
        self.chains
            .iter()
            .find(|chain| chain.key == chain_key)
            .and_then(|chain| chain.max_state_age_ms)
            .map_or(global, |limit| limit.min(global))
    }

    pub fn baseline_age_ms(&self, chain_key: &str) -> u64 {
        self.capped_age_ms(chain_key, self.startup.max_baseline_age_ms)
    }

    pub fn state_age_ms(&self, chain_key: &str) -> u64 {
        self.capped_age_ms(chain_key, self.routing.max_state_age_ms)
    }

    pub fn validate_dedicated_history_rpc(&self) -> Result<()> {
        let history = &self.history;
        if !history.solana_dedicated_rpc_pacing {
            return Ok(());
        }
        let invalid = || err("SOLANA_HISTORY_DEDICATED_RPC_CONFIG");
        if self.service.name != "chain-parser-rust"
            || !history.enabled
            || self.chains.iter().any(|chain| {
                history
                    .solana_rpc_urls
                    .get(&chain.key)
                    .is_none_or(Vec::is_empty)
            })
        {
            return Err(invalid());
        }
        let host = |endpoint: &str| {
            url::Url::parse(endpoint)
                .ok()
                .and_then(|url| {
                    url.host_str()
                        .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
                })
                .ok_or_else(invalid)
        };
        let online_hosts = self
            .chains
            .iter()
            .flat_map(|chain| chain.rpc_urls.iter().map(String::as_str))
            .chain(
                self.yellowstone
                    .values()
                    .flat_map(|config| {
                        std::iter::once(config.endpoint.as_str()).chain(
                            config.failover_sources.iter().map(|source| source.endpoint.as_str()),
                        )
                    }),
            )
            .map(host)
            .collect::<Result<std::collections::BTreeSet<_>>>()?;
        for endpoint in history.solana_rpc_urls.values().flatten() {
            if online_hosts.contains(&host(endpoint)?) {
                return Err(invalid());
            }
        }
        Ok(())
    }

    pub fn validate(&self, expected: &str) -> Result<()> {
        let fail = || err("CONFIG_CONSTRAINT_VIOLATION");
        self.validate_independent_sources(expected)?;
        for (chain, stream) in &self.yellowstone {
            stream.validate()?;
            if !chain.starts_with("solana:")
                || (expected != "chain-parser-rust"
                    && (stream.require_native_transaction_witness
                        || stream.require_native_receipt_witness
                        || stream.require_native_receipt_details_witness
                        || !stream.finalized_witness_rpc_urls.is_empty()
                        || stream.catalog_discovery.is_some()))
            {
                return Err(err("YELLOWSTONE_CHAIN_CONFIG"));
            }
            let chain = self
                .chains
                .iter()
                .find(|c| {
                    c.key == *chain
                        && c.owner_service == "chain-parser-rust"
                        && c.confirmation_tag == "finalized"
                })
                .ok_or_else(|| err("YELLOWSTONE_CHAIN_CONFIG"))?;
            if chain.key == "solana:mainnet-beta" {
                stream.validate_mainnet_finalized_witnesses(&chain.rpc_urls)?;
            }
        }
        if self.service.name != expected
            || !["chain-parser-go", "chain-parser-rust", "dex-router"].contains(&expected)
            || !["online", "analytics"].contains(&self.service.role.as_str())
            || !(["rpc"].contains(&self.service.mode.as_str())
                || expected == "chain-parser-go"
                    && self.service.role == "analytics"
                    && ["journal", "journal-continuous"].contains(&self.service.mode.as_str()))
            || (["journal", "journal-continuous"].contains(&self.service.mode.as_str())
                && (self.journal.transport != "kafka" || self.control.backend != "disabled"))
        {
            return Err(fail());
        }
        for (chain, preparation) in &self.api.evm_preparation {
            preparation.validate()?;
            let configured = self
                .chains
                .iter()
                .find(|c| &c.key == chain)
                .ok_or_else(|| err("EVM_PREPARATION_CONFIG"))?;
            let digest = configured.genesis_hash.strip_prefix("0x").unwrap_or("");
            if expected != "dex-router"
                || !chain.starts_with("evm:")
                || configured.rpc_urls.len() != 1
                || digest.len() != 64
                || !digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
                || digest.bytes().all(|b| b == b'0')
            {
                return Err(err("EVM_PREPARATION_CONFIG"));
            }
        }
        for (key, preparation) in &self.api.direct_v2_preparation {
            preparation.validate(key)?;
            if expected != "dex-router"
                || !self.chains.iter().any(|chain| {
                    &chain.key == key && evm_preparation::valid_direct_v2_chain(chain)
                })
            {
                return Err(err("DIRECT_V2_PREPARATION_CONFIG"));
            }
        }
        if let Some(preparation) = &self.api.pancake_v3_preparation {
            preparation.validate()?;
            if expected != "dex-router"
                || !self.chains.iter().any(|chain| {
                    chain.key == "evm:56"
                        && chain.rpc_urls.len() == 1
                        && chain.genesis_hash
                            == "0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b"
                })
            {
                return Err(err("EVM_PANCAKE_V3_PREPARATION_CONFIG"));
            }
        }
        for (chain, execution) in &self.api.v4_execution {
            execution.validate()?;
            if expected != "dex-router"
                || !chain.starts_with("evm:")
                || !self.chains.iter().any(|c| {
                    &c.key == chain
                        && c.rpc_urls.len() == 1
                        && c.genesis_hash
                            .strip_prefix("0x")
                            .is_some_and(evm_preparation::valid_digest)
                })
            {
                return Err(err("V4_EXECUTION_CONFIG"));
            }
        }
        for (chain, managers) in &self.api.infinity_execution {
            if expected != "dex-router"
                || !chain.starts_with("evm:")
                || !(1..=128).contains(&managers.len())
                || !self.chains.iter().any(|c| {
                    &c.key == chain
                        && c.rpc_urls.len() == 1
                        && c.genesis_hash
                            .strip_prefix("0x")
                            .is_some_and(evm_preparation::valid_digest)
                })
            {
                return Err(err("INFINITY_EXECUTION_CONFIG"));
            }
            for (manager, execution) in managers {
                execution.validate(manager)?;
            }
        }
        for (chain, pools) in &self.api.curve_ng_execution {
            let valid_address = |address: &str| {
                address != xone_domain::singleton::ZERO_ADDRESS
                    && xone_domain::protocols::validate_address(address).is_ok()
            };
            if expected != "dex-router"
                || !chain.starts_with("evm:")
                || !(1..=128).contains(&pools.len())
                || !self.chains.iter().any(|c| {
                    &c.key == chain
                        && c.rpc_urls.len() == 1
                        && c.genesis_hash
                            .strip_prefix("0x")
                            .is_some_and(evm_preparation::valid_digest)
                })
                || pools.iter().any(|(pool, executor)| {
                    pool == executor || !valid_address(pool) || !valid_address(executor)
                })
            {
                return Err(err("CURVE_NG_EXECUTION_CONFIG"));
            }
        }
        for (entries, error) in [
            (&self.api.lfj_single_execution, "LFJ_SINGLE_EXECUTION_CONFIG"),
            (&self.api.lfj_v3_execution, "LFJ_V3_EXECUTION_CONFIG"),
        ] {
            for (chain, executor) in entries {
                if expected != "dex-router"
                    || chain != "evm:43114"
                    || executor.validate().is_err()
                    || !self.chains.iter().any(|c| &c.key == chain)
                    || !self.simulation.evm_allowed_targets(chain).contains(&executor.target)
                {
                    return Err(err(error));
                }
            }
        }
        if let (Some(single), Some(mixed)) = (
            self.api.lfj_single_execution.get("evm:43114"),
            self.api.lfj_v3_execution.get("evm:43114"),
        ) {
            if single.target == mixed.target {
                return Err(err("LFJ_V3_EXECUTION_CONFIG"));
            }
        }
        for (executors, code) in [
            (
                &self.api.base_v3_split_execution,
                "BASE_V3_SPLIT_EXECUTION_CONFIG",
            ),
            (
                &self.api.base_slipstream_execution,
                "BASE_SLIPSTREAM_EXECUTION_CONFIG",
            ),
        ] {
            for (chain, executor) in executors {
                if expected != "dex-router"
                    || chain != "evm:8453"
                    || executor.validate().is_err()
                    || !self.chains.iter().any(|c| &c.key == chain)
                    || !self
                        .simulation
                        .evm_allowed_targets(chain)
                        .contains(&executor.target)
                {
                    return Err(err(code));
                }
            }
        }
        if let (Some(single), Some(split)) = (
            self.api.base_slipstream_execution.get("evm:8453"),
            self.api.base_v3_split_execution.get("evm:8453"),
        ) {
            if single.target == split.target {
                return Err(err("BASE_SLIPSTREAM_EXECUTION_CONFIG"));
            }
        }
        for (key, witness, enabled, code) in [
            (
                "evm:56",
                &self.api.pancake_receipt_witness_rpc,
                self.api.pancake_v3_preparation.is_some(),
                "PANCAKE_RECEIPT_WITNESS_CONFIG",
            ),
            (
                "evm:8453",
                &self.api.base_receipt_witness_rpc,
                self.api.base_v3_split_execution.contains_key("evm:8453")
                    || self.api.base_slipstream_execution.contains_key("evm:8453"),
                "BASE_RECEIPT_WITNESS_CONFIG",
            ),
            (
                "evm:43114",
                &self.api.lfj_receipt_witness_rpc,
                self.api.lfj_single_execution.contains_key("evm:43114")
                    || self.api.lfj_v3_execution.contains_key("evm:43114"),
                "LFJ_RECEIPT_WITNESS_CONFIG",
            ),
        ] {
            if witness.is_empty() {
                continue;
            }
            let invalid = || err(code);
            let chain = self
                .chains
                .iter()
                .find(|c| c.key == key)
                .ok_or_else(invalid)?;
            if expected != "dex-router"
                || !enabled
                || chain.rpc_urls.len() != 1
                || !chain
                    .genesis_hash
                    .strip_prefix("0x")
                    .is_some_and(evm_preparation::valid_digest)
            {
                return Err(invalid());
            }
            validate_receipt_witness(&chain.rpc_urls[0], witness, code)?;
        }
        for (chain, factories) in &self.api.trident_execution {
            if expected != "dex-router"
                || !chain.starts_with("evm:")
                || !(1..=128).contains(&factories.len())
                || !self.chains.iter().any(|c| {
                    &c.key == chain
                        && c.rpc_urls.len() == 1
                        && c.genesis_hash
                            .strip_prefix("0x")
                            .is_some_and(evm_preparation::valid_digest)
                })
            {
                return Err(err("TRIDENT_EXECUTION_CONFIG"));
            }
            for (factory, executor) in factories {
                executor.validate()?;
                if factory != &executor.factory.address {
                    return Err(err("TRIDENT_EXECUTION_CONFIG"));
                }
            }
        }
        let s = &self.startup;
        let h = &self.history;
        if s.mode != "HEAD_FIRST"
            || s.resume_previous_online_cursor
            || s.history_catchup_blocks_online_readiness
            || s.max_baseline_age_ms == 0
            || s.max_tail_blocks == 0
            || h.online_write_permission
            || h.namespace != "history"
            || !(0.0..=0.25).contains(&h.max_worker_share)
            || h.solana_rpc_read_timeout_ms.is_some_and(|timeout| {
                expected != "chain-parser-rust" || !(1..=15_000).contains(&timeout)
            })
            || h.solana_parallel_pages
                .is_some_and(|pages| expected != "chain-parser-rust" || !(1..=32).contains(&pages))
            || h.solana_archive_max_bytes.is_some_and(|bytes| {
                expected != "chain-parser-rust" || !(1..=(4 << 30)).contains(&bytes)
            })
            || h.solana_archive_max_pages.is_some_and(|pages| {
                expected != "chain-parser-rust" || !(1..=65_536).contains(&pages)
            })
        {
            return Err(fail());
        }
        for (chain, urls) in &h.solana_rpc_urls {
            let invalid = || err("SOLANA_HISTORY_RPC_CONFIG");
            if expected != "chain-parser-rust"
                || !chain.starts_with("solana:")
                || !self.chains.iter().any(|entry| &entry.key == chain)
                || urls.is_empty()
            {
                return Err(invalid());
            }
            let mut seen = std::collections::HashSet::new();
            for url in urls {
                let parsed = url::Url::parse(url).map_err(|_| invalid())?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || parsed.host().is_none()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.fragment().is_some()
                    || !seen.insert(parsed)
                {
                    return Err(invalid());
                }
            }
        }
        self.validate_dedicated_history_rpc()?;
        let l = &self.logging;
        if l.format != "json"
            || !["debug", "info", "warn", "error"].contains(&l.level.as_str())
            || !(1..=65536).contains(&l.queue_capacity)
            || !(512..=65536).contains(&l.max_event_bytes)
            || !l.valid_trace_sampling()
        {
            return Err(fail());
        }
        let j = &self.journal;
        self.validate_tenants(expected)?;
        if self.api.tls.is_some()
            && (expected != "chain-parser-rust" || !valid_state_token(&self.api.auth_token))
        {
            return Err(err("STATE_TLS_LISTENER_CONFIG_INVALID"));
        }
        if j.source_tls.is_some()
            && (expected != "dex-router"
                || j.source_urls.is_empty()
                || j.source_urls.iter().any(|source| {
                    checkpoint_store::validate_base_url(source, false).is_err()
                        || !j
                            .source_auth_tokens
                            .get(source)
                            .is_some_and(|token| valid_state_token(token))
                }))
        {
            return Err(err("STATE_SOURCE_TLS_CONFIG_INVALID"));
        }
        if self.api.state_control_listen.as_ref().is_some_and(|listen| {
            expected != "chain-parser-rust"
                || self.service.role != "online"
                || self.api.tls.is_none()
                || listen == &self.api.listen
                || !valid_private_listener(listen)
        }) {
            return Err(err("STATE_CONTROL_LISTENER_CONFIG_INVALID"));
        }
        if !j.state_control_sources.is_empty()
            && (expected != "dex-router"
                || j.transport != "kafka"
                || j.source_tls.is_none()
                || j.state_control_sources.iter().any(|(owner, endpoint)| {
                    !j.source_urls.contains(owner)
                        || checkpoint_store::validate_base_url(endpoint, false).is_err()
                        || endpoint
                            .strip_prefix("https://")
                            .is_none_or(|authority| authority.contains('/'))
                }))
        {
            return Err(err("STATE_CONTROL_SOURCE_CONFIG_INVALID"));
        }
        if h.solana_archive_offload
            && (expected != "chain-parser-rust" || !h.enabled || j.checkpoint_store.is_none())
        {
            return Err(err("SOLANA_HISTORY_ARCHIVE_CONFIG"));
        }
        if self.api.checkpoint_peer.as_ref().is_some_and(|peer| {
            expected != "dex-router"
                || self.service.role != "online"
                || j.transport != "kafka"
                || !valid_private_listener(&peer.listen)
                || peer.listen == self.api.listen
                || !valid_state_token(&peer.auth_token)
                || peer.auth_token == self.api.auth_token
        }) {
            return Err(err("CHECKPOINT_PEER_LISTENER_CONFIG_INVALID"));
        }
        let secure_peers = j.checkpoint_peer_tls.is_some();
        if secure_peers
            || !j.checkpoint_peer_auth_tokens.is_empty()
            || !j.checkpoint_peer_urls.is_empty()
        {
            if expected != "dex-router"
                || j.transport != "kafka"
                || j.checkpoint_peer_urls.is_empty()
                || j.checkpoint_peer_urls.len() > 8
                || (secure_peers
                    && j.checkpoint_peer_auth_tokens.len() != j.checkpoint_peer_urls.len())
                || (!secure_peers
                    && (!j.checkpoint_peer_auth_tokens.is_empty()
                        || !j.kafka.allow_plaintext_development))
            {
                return Err(err("CHECKPOINT_PEER_CONFIG_INVALID"));
            }
            let tokens = if secure_peers {
                &j.checkpoint_peer_auth_tokens
            } else {
                &j.source_auth_tokens
            };
            let mut seen = std::collections::BTreeSet::new();
            for url in &j.checkpoint_peer_urls {
                if checkpoint_store::validate_base_url(url, !secure_peers).is_err()
                    || !seen.insert(url)
                    || !tokens
                        .get(url)
                        .is_some_and(|token| valid_state_token(token))
                {
                    return Err(err("CHECKPOINT_PEER_CONFIG_INVALID"));
                }
            }
        }
        if let Some(store) = &j.checkpoint_store {
            store.validate()?;
            if store
                .local_retention
                .as_ref()
                .is_some_and(|policy| policy.reclaim_enabled)
            {
                let rust_auto = expected == "chain-parser-rust"
                    && store.local_retention.as_ref().is_some_and(|p| p.auto_reclaim);
                if (expected != "chain-parser-go" && !rust_auto) || self.service.role != "online" {
                    return Err(err("CHECKPOINT_RECLAIM_OWNER"));
                }
                if !(24..=8192).contains(&self.api.auth_token.len()) {
                    return Err(err("CHECKPOINT_RECLAIM_AUTH_REQUIRED"));
                }
                if store
                    .local_retention
                    .as_ref()
                    .is_some_and(|policy| policy.auto_reclaim)
                    && (store.local_budget.is_none() || store.publish_interval_ms == 0)
                {
                    return Err(err("CHECKPOINT_RECLAIM_AUTO_CONFIG"));
                }
            }
            if store.local_retention.is_some()
                && ((expected != "chain-parser-go" && expected != "chain-parser-rust")
                    || self.service.role != "online")
            {
                return Err(err("CHECKPOINT_RETENTION_OWNER"));
            }
            if store.publish_interval_ms > 0
                && ((expected != "chain-parser-go" && expected != "chain-parser-rust")
                    || self.service.role != "online")
            {
                return Err(err("CHECKPOINT_PUBLISH_OWNER"));
            }
        }
        if !["http-development", "kafka"].contains(&j.transport.as_str())
            || j.poll_interval_ms == 0
            || j.request_timeout_ms == 0
            || !(1024..=67108864).contains(&j.max_payload_bytes)
        {
            return Err(fail());
        }
        if self.api.solana_runtime_manifest.len() > 4096
            || self.api.solana_runtime_manifest.contains('\0')
            || (expected != "dex-router" && !self.api.solana_runtime_manifest.is_empty())
        {
            return Err(fail());
        }
        let api = &self.api;
        if api.transaction_receipt_journal.len() > 4096
            || api.transaction_receipt_journal.contains('\0')
            || api.transaction_submission_chains.len() > 16
            || api.transaction_max_pending > 256
            || api.transaction_submission_chains.iter().any(|key| {
                !key.starts_with("solana:") || !self.chains.iter().any(|c| &c.key == key)
            })
            || api
                .transaction_submission_chains
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != api.transaction_submission_chains.len()
            || (api.transaction_submission_enabled
                && (expected != "dex-router"
                    || api.solana_runtime_manifest.is_empty()
                    || api.transaction_receipt_journal.is_empty()
                    || api.transaction_submission_chains.is_empty()
                    || api.transaction_max_pending == 0))
            || (expected != "dex-router"
                && (!api.transaction_receipt_journal.is_empty()
                    || !api.transaction_submission_chains.is_empty()
                    || api.transaction_max_pending != 0))
        {
            return Err(fail());
        }
        if self.api.cors_allowed_origins.len() > 32
            || self.api.cors_allowed_origins.iter().any(|origin| {
                let host = origin
                    .strip_prefix("http://")
                    .or_else(|| origin.strip_prefix("https://"));
                origin.len() > 512
                    || host.is_none_or(|h| {
                        h.is_empty()
                            || h.chars()
                                .any(|c| c.is_whitespace() || c.is_control() || "/?#@*".contains(c))
                    })
            })
        {
            return Err(fail());
        }
        if self.api.listen.is_empty()
            || (!self.api.auth_token.is_empty() && self.api.auth_token.len() < 24)
            || !(1024..=8388608).contains(&self.api.max_body_bytes)
            || self.api.requests_per_minute == 0
            || self.chains.is_empty()
        {
            return Err(fail());
        }
        let r = &self.routing;
        let sim = &self.simulation;
        if expected == "dex-router" {
            if !xone_domain::valid_route_search_budget(
                r.max_hops,
                r.max_candidates,
                r.max_expansions,
                r.split_parts,
            ) || !(1..=8).contains(&r.max_splits)
                || r.max_touched_ticks == Some(0)
                || r.max_pools_per_hop.is_some_and(|limit| limit == 0)
                || !(1..=1_000_000).contains(&r.allocation_evaluation_limit())
                || r.max_state_age_ms == 0
                || r.quote_ttl_ms == 0
            {
                return Err(fail());
            }
            if !["disabled", "evm-rpc", "revm-fixture"].contains(&sim.backend.as_str())
                || sim.max_gas == 0
                || sim.max_state_reads == 0
                || sim.timeout_ms == 0
            {
                return Err(fail());
            }
            if self.api.quote_timeout_ms == 0
                || !(1..=256).contains(&self.api.quote_concurrency)
                || self.api.quote_refresh_concurrency > self.api.quote_concurrency
                || self.api.quote_queue_capacity > 1024
                || (self.api.quote_queue_capacity == 0) != (self.api.quote_queue_wait_ms == 0)
                || self.api.quote_queue_wait_ms > self.api.quote_timeout_ms / 2
            {
                return Err(fail());
            }
            self.api
                .quote_view_budget
                .ok_or_else(|| err("QUOTE_VIEW_BUDGET_REQUIRED"))?
                .validate()?;
        } else if self.api.quote_view_budget.is_some()
            || self.api.quote_queue_capacity != 0
            || self.api.quote_queue_wait_ms != 0
            || self.api.quote_refresh_concurrency != 0
            || r.max_touched_ticks.is_some()
            || r.max_pools_per_hop.is_some()
            || r.max_allocation_evaluations.is_some()
        {
            return Err(fail());
        }
        if !sim.valid_evm_worker() {
            return Err(fail());
        }
        if let Some(endpoint) = &sim.arbitrum_fee_rpc_url {
            let url = url::Url::parse(endpoint).map_err(|_| fail())?;
            if expected != "dex-router"
                || sim.backend != "revm-fixture"
                || !matches!(url.scheme(), "http" | "https")
                || !url.has_host()
                || !url.username().is_empty()
                || url.password().is_some()
                || url.fragment().is_some()
                || !self.chains.iter().any(|chain| {
                    chain.key == "evm:42161" && chain.rpc_urls.contains(endpoint)
                })
                || (!sim.evm_profiles.is_empty() && !sim.evm_profiles.contains_key("evm:42161"))
            {
                return Err(fail());
            }
        }
        if sim.candidate_cost_max_plans > 0
            && (expected != "dex-router"
                || sim.backend != "revm-fixture"
                || (sim.native_valuation.is_none()
                    && !sim.evm_profiles.values().any(|p| p.native_valuation.is_some()))
                || sim.candidate_cost_max_plans > 16
                || r.max_splits > 2)
        {
            return Err(fail());
        }
        if sim.solana_compute_unit_price_micro_lamports > 0
            && (sim.solana_candidate_cost_max_plans == 0
                || sim.solana_compute_unit_price_micro_lamports > u64::MAX / 1_400_000)
        {
            return Err(fail());
        }
        if sim.solana_candidate_cost_max_plans > 0
            && (expected != "dex-router"
                || sim.solana_candidate_cost_max_plans > 16
                || api.solana_runtime_manifest.is_empty()
                || self.journal.source_urls.is_empty()
                || !self
                    .chains
                    .iter()
                    .any(|chain| chain.key.starts_with("solana:") && !chain.rpc_urls.is_empty()))
        {
            return Err(fail());
        }
        if sim.evm_cancun_verified_rpc_state && sim.evm_cancun_verified_chain.is_empty() {
            return Err(fail());
        }
        if !sim.evm_cancun_verified_chain.is_empty()
            && (expected != "dex-router"
                || sim.backend != "revm-fixture"
                || !sim.evm_cancun_verified_chain.starts_with("evm:")
                || !self.chains.iter().any(|chain| {
                    chain.key == sim.evm_cancun_verified_chain && !chain.rpc_urls.is_empty()
                }))
        {
            return Err(fail());
        }
        if let Some(valuation) = &sim.native_valuation {
            valuation.validate()?;
            if expected != "dex-router"
                || sim.backend != "revm-fixture"
                || valuation.policies.iter().any(|p| {
                    !self
                        .chains
                        .iter()
                        .any(|c| c.key == p.chain_key && c.genesis_hash == p.genesis_hash)
                })
            {
                return Err(fail());
            }
        }
        if let Some(valuation) = &sim.solana_native_valuation {
            valuation.validate()?;
            if expected != "dex-router"
                || sim.solana_candidate_cost_max_plans == 0
                || valuation.policies.iter().any(|p| {
                    !self.chains.iter().any(|c| {
                        c.key == p.chain_key
                            && c.genesis_hash == p.genesis_hash
                            && !c.rpc_urls.is_empty()
                    })
                })
            {
                return Err(fail());
            }
        }
        if !sim.evm_profiles.is_empty() {
            if expected != "dex-router"
                || sim.backend != "revm-fixture"
                || sim.evm_profiles.len() > 8
                || !sim.state_file.is_empty()
                || !sim.allowed_targets.is_empty()
                || !sim.evm_cancun_verified_chain.is_empty()
                || sim.evm_cancun_verified_rpc_state
                || sim.native_valuation.is_some()
            {
                return Err(fail());
            }
            let mut journals = std::collections::BTreeSet::new();
            for (key, profile) in &sim.evm_profiles {
                let chain = self.chains.iter().find(|chain| chain.key == *key).ok_or_else(fail)?;
                if profile.pancake_prepared_rpc {
                    // The preparation policy above already pins BSC genesis and a single RPC.
                    if key != "evm:56"
                        || self.api.pancake_v3_preparation.is_none()
                        || !profile.state_file.is_empty()
                        || profile.allowed_targets.as_slice()
                            != ["0x1b81d678ffb9c0263b24a97847620c99d213eb14"]
                        || profile.cancun_verified
                        || profile.cancun_rpc_state
                        || profile.prague_verified
                        || profile.prague_rpc_state
                        || profile.osaka_verified
                        || profile.osaka_rpc_state
                        || profile.native_valuation.is_some()
                    {
                        return Err(fail());
                    }
                    continue;
                }
                if !key.starts_with("evm:")
                    || !valid_evm_state_file(&profile.state_file)
                    || !valid_evm_targets(&profile.allowed_targets)
                    || (profile.cancun_verified && chain.rpc_urls.is_empty())
                    || (profile.cancun_rpc_state && !profile.cancun_verified)
                    || ((profile.prague_verified || profile.osaka_verified)
                        && (key != "evm:1" || chain.rpc_urls.is_empty()))
                    || (profile.prague_rpc_state && !profile.prague_verified)
                    || (profile.osaka_rpc_state && !profile.osaka_verified)
                {
                    return Err(fail());
                }
                if let Some(valuation) = &profile.native_valuation {
                    valuation.validate()?;
                    if valuation.policies.iter().any(|p| {
                        p.chain_key != *key || p.genesis_hash != chain.genesis_hash
                    }) || valuation.publication_journal.as_ref().is_some_and(|p| !journals.insert(p))
                    {
                        return Err(fail());
                    }
                }
            }
        }
        if sim.backend == "revm-fixture" {
            if expected != "dex-router"
                || !sim.rpc_url.is_empty()
                || (sim.evm_profiles.is_empty()
                    && (!valid_evm_state_file(&sim.state_file)
                        || !valid_evm_targets(&sim.allowed_targets)))
                || !(1024..=16_777_216).contains(&sim.max_state_bytes)
                || !(1..=100_000_000).contains(&sim.max_instructions)
                || !(65_536..=67_108_864).contains(&sim.max_memory_bytes)
                || !(1..=8).contains(&sim.concurrency)
            {
                return Err(fail());
            }
        } else if !sim.state_file.is_empty()
            || sim.max_state_bytes != 0
            || sim.max_instructions != 0
            || sim.max_memory_bytes != 0
            || sim.concurrency != 0
        {
            return Err(fail());
        }
        let engine = match expected {
            "chain-parser-go" => "pebble",
            "chain-parser-rust" => "rocksdb",
            _ => "memory",
        };
        if self.state.engine != engine {
            return Err(fail());
        }
        let mut seen = std::collections::BTreeSet::new();
        for c in &self.chains {
            if let Some(ms) = c.baseline_attempt_budget_ms {
                let rpc_owner = match expected {
                    "chain-parser-go" => c.key.starts_with("evm:"),
                    "chain-parser-rust" => {
                        c.key.starts_with("solana:") && !self.yellowstone.contains_key(&c.key)
                    }
                    _ => false,
                };
                if !(1..=MAX_BASELINE_ATTEMPT_BUDGET_MS).contains(&ms)
                    || self.service.role != "online"
                    || self.service.mode != "rpc"
                    || c.owner_service != expected
                    || !rpc_owner
                {
                    return Err(err("CHAIN_BASELINE_ATTEMPT_BUDGET_INVALID"));
                }
            }
            if c.max_state_age_ms
                .is_some_and(|age| !(1..=315_360_000_000).contains(&age))
            {
                return Err(err("CHAIN_MAX_STATE_AGE_INVALID"));
            }
            if c.solana_rpc_account_batch_size.is_some_and(|size| {
                !c.key.starts_with("solana:")
                    || c.confirmation_tag != "finalized"
                    || !(2..=100).contains(&size)
            }) {
                return Err(err("CONFIG_SOLANA_RPC_ACCOUNT_BATCH_SIZE"));
            }
            if c.key.starts_with("evm:")
                && !matches!(c.confirmation_tag.as_str(), "latest" | "safe" | "finalized")
            {
                return Err(err("CONFIG_CHAIN_CONFIRMATION"));
            }
            if expected == "chain-parser-go"
                && self.service.role == "analytics"
                && ["journal", "journal-continuous"].contains(&self.service.mode.as_str())
                && !(1..=86_400_000).contains(&c.analysis_interval_ms)
            {
                return Err(fail());
            }
            let mut raydium_program = None;
            for p in &c.pools {
                let profile = xone_domain::protocols::protocol(&p.protocol);
                if p.pump.is_some()
                    && !matches!(
                        p.protocol.as_str(),
                        xone_domain::pump::PROFILE
                            | xone_domain::pump::MIGRATION_PROFILE
                            | xone_domain::pump_amm::PROFILE
                            | xone_domain::pump_amm::BOOST_PROFILE
                    )
                {
                    return Err(err("PUMP_CONFIG_PROTOCOL"));
                }
                if matches!(
                    p.protocol.as_str(),
                    xone_domain::pump::PROFILE
                        | xone_domain::pump::MIGRATION_PROFILE
                        | xone_domain::pump_amm::PROFILE
                        | xone_domain::pump_amm::BOOST_PROFILE
                ) {
                    p.pump
                        .as_ref()
                        .ok_or_else(|| err("PUMP_CONFIG_REQUIRED"))?
                        .validate(p, &c.key)?;
                    continue;
                }
                if p.meteora.is_some() && !xone_domain::meteora::supports_profile(&p.protocol) {
                    return Err(err("METEORA_CONFIG_PROTOCOL"));
                }
                if p.protocol == xone_domain::pancake_bsc_lm::PROFILE {
                    p.pancake_bsc_lm
                        .as_ref()
                        .ok_or_else(|| err("BSC4_CONFIG_REQUIRED"))?
                        .validate(p, &c.key)?;
                    continue;
                }
                if p.pancake_bsc_lm.is_some() {
                    return Err(err("BSC4_CONFIG_PROTOCOL"));
                }
                if p.protocol == xone_domain::pancake_lm::PROFILE {
                    p.pancake_lm
                        .as_ref()
                        .ok_or_else(|| err("PANCAKE_LM_CONFIG_REQUIRED"))?
                        .validate(p, &c.key)?;
                    continue;
                }
                if p.pancake_lm.is_some() {
                    return Err(err("PANCAKE_LM_CONFIG_PROTOCOL"));
                }
                if p.protocol == xone_domain::slipstream_context::PROFILE {
                    p.slipstream_context
                        .as_ref()
                        .ok_or_else(|| err("SLIPSTREAM_CONTEXT_CONFIG_REQUIRED"))?
                        .validate(p, &c.key)?;
                    continue;
                }
                if p.slipstream_context.is_some() {
                    return Err(err("SLIPSTREAM_CONTEXT_CONFIG_PROTOCOL"));
                }
                if xone_domain::meteora::supports_profile(&p.protocol) {
                    p.meteora
                        .as_ref()
                        .ok_or_else(|| err("METEORA_CONFIG_REQUIRED"))?
                        .validate(p, &c.key)?;
                    continue;
                }
                if p.meteora.is_some() {
                    return Err(err("METEORA_CONFIG_PROTOCOL"));
                }
                if p.protocol == xone_domain::lfj::PROFILE {
                    p.lfj
                        .as_ref()
                        .ok_or_else(|| err("LFJ_CONFIG_REQUIRED"))?
                        .validate(p, &c.key)?;
                    continue;
                }
                if p.lfj.is_some() {
                    return Err(err("LFJ_CONFIG_PROTOCOL"));
                }
                if p.protocol == xone_domain::trident::PROFILE {
                    let v = p.trident_constant_product.as_ref().ok_or_else(fail)?;
                    let denominator = u64::from(xone_domain::trident::FEE_DENOMINATOR);
                    if !c.key.starts_with("evm:") || v.token_policy != "standard"
                        || p.token0 >= p.token1 || p.fee_denominator != denominator || p.fee_numerator > denominator
                        || !p.program_id.is_empty() || !p.accounts.is_empty()
                        || [p.infinity_bin.is_some(), p.singleton_advanced.is_some(), p.lfj.is_some(),
                            p.pancake_bsc_lm.is_some(), p.pancake_lm.is_some(), p.slipstream_context.is_some(),
                            p.multi_asset.is_some(), p.weighted.is_some(), p.raydium_clmm.is_some(), p.orca_whirlpool.is_some(),
                            p.raydium_cpmm.is_some(), p.singleton_cl.is_some(), p.stable.is_some(), p.v2.is_some(), p.v3.is_some(),
                            p.pump.is_some(), p.meteora.is_some()].into_iter().any(|present| present)
                    {
                        return Err(fail());
                    }
                    let mut addresses = std::collections::BTreeSet::new();
                    for (address, code) in [(&p.id, &v.expected_pool_code_sha256),
                        (&p.token0, &v.expected_token_code_sha256[0]), (&p.token1, &v.expected_token_code_sha256[1]),
                        (&v.factory.address, &v.factory.code_sha256), (&v.master_deployer.address, &v.master_deployer.code_sha256),
                        (&v.bento_box.address, &v.bento_box.code_sha256)] {
                        if xone_domain::protocols::validate_address(address).is_err()
                            || address == xone_domain::singleton::ZERO_ADDRESS || !addresses.insert(address)
                            || code.len() != 64 || code != &code.to_ascii_lowercase() || hex::decode(code).is_err() {
                            return Err(fail());
                        }
                    }
                    continue;
                }
                if p.trident_constant_product.is_some() {
                    return Err(fail());
                }
                if p.infinity_bin.is_some() && p.protocol != xone_domain::infinity_bin::PROFILE {
                    return Err(fail());
                }
                if p.protocol == xone_domain::infinity_bin::PROFILE {
                    let v = p.infinity_bin.as_ref().ok_or_else(fail)?;
                    if v.token_policy != "standard"
                        || !p.program_id.is_empty()
                        || !p.accounts.is_empty()
                        || p.singleton_advanced.is_some()
                        || p.multi_asset.is_some()
                        || p.weighted.is_some()
                        || p.raydium_clmm.is_some()
                        || p.orca_whirlpool.is_some()
                        || p.raydium_cpmm.is_some()
                        || p.singleton_cl.is_some()
                        || p.stable.is_some()
                        || p.v2.is_some()
                        || p.v3.is_some()
                    {
                        return Err(fail());
                    }
                    use xone_domain::infinity_bin::{
                        InfinityBinEntry, InfinityBinState, InfinityBinTreeWord,
                    };
                    let root: Amount = "340282366920938463463374607431768211456".parse()?;
                    let state = InfinityBinState {
                        detached_active: None,
                        manager: v.manager.clone(),
                        manager_code_sha256: v.expected_manager_code_sha256.clone(),
                        vault: v.vault.clone(),
                        vault_code_sha256: v.expected_vault_code_sha256.clone(),
                        pool_id: v.pool_id.clone(),
                        hooks: v
                            .hooks
                            .clone()
                            .unwrap_or_else(|| xone_domain::singleton::ZERO_ADDRESS.into()),
                        hook_model: v.hook_model.clone().unwrap_or_default(),
                        parameters: InfinityBinState::key_parameters(
                            v.bin_step,
                            v.hook_model.as_deref().unwrap_or_default(),
                        ),
                        token0_code_sha256: v.expected_token0_code_sha256.clone(),
                        token1_code_sha256: v.expected_token1_code_sha256.clone(),
                        bin_step: v.bin_step,
                        active_id: 8388608,
                        lp_fee: v.lp_fee,
                        protocol_fee0: 0,
                        protocol_fee1: 0,
                        max_bins: v.max_bins,
                        max_tree_words: v.max_tree_words,
                        max_steps: v.max_steps,
                        tree_level0: root,
                        tree_level1: vec![InfinityBinTreeWord {
                            index: 128,
                            value: "1".parse()?,
                        }],
                        tree_level2: vec![InfinityBinTreeWord {
                            index: 32768,
                            value: "1".parse()?,
                        }],
                        bins: vec![InfinityBinEntry {
                            id: 8388608,
                            reserve0: Amount::zero(),
                            reserve1: Amount::zero(),
                            total_shares: "1".parse()?,
                        }],
                        app_reserve0: Amount::zero(),
                        app_reserve1: Amount::zero(),
                        protocol_fees0: Amount::zero(),
                        protocol_fees1: Amount::zero(),
                        block_number: 1,
                        timestamp: 1,
                        block_hash: format!("0x{}", "1".repeat(64)),
                    };
                    let mut model = xone_domain::Pool::from(xone_domain::PoolData {
                        trident_constant_product: None,
                        pancake_bsc_lm: None,
                        pancake_lm: None,
                        slipstream_context: None,
                        lfj: None,
                        meteora: None,
                        pump: None,
                        infinity_bin: None,
                        singleton_advanced: None,
                        multi_asset: None,
                        weighted: None,
                        raydium_clmm: None,
                        orca_whirlpool: None,
                        raydium_cpmm: None,
                        singleton_cl: None,
                        stable: None,
                        v2: None,
                        v3: None,
                        chain_key: c.key.clone(),
                        pool_id: p.id.clone(),
                        protocol: p.protocol.clone(),
                        token0: p.token0.clone(),
                        token1: p.token1.clone(),
                        reserve0: Amount::zero(),
                        reserve1: Amount::zero(),
                        fee_numerator: p.fee_numerator,
                        fee_denominator: p.fee_denominator,
                        adapter_version: xone_domain::infinity_bin::ADAPTER.into(),
                        token_behavior: "standard".into(),
                    });
                    model.infinity_bin = Some(state);
                    model.validate()?;
                    continue;
                }

                if p.singleton_advanced.is_some()
                    && profile.is_none_or(|v| v.family != "singleton-advanced")
                {
                    return Err(fail());
                }
                if profile.is_some_and(|v| v.family == "singleton-advanced") {
                    let v = p.singleton_advanced.as_ref().ok_or_else(fail)?;
                    if p.multi_asset.is_some()
                        || p.weighted.is_some()
                        || p.singleton_cl.is_some()
                        || p.stable.is_some()
                        || p.v2.is_some()
                        || p.v3.is_some()
                        || p.orca_whirlpool.is_some()
                        || p.raydium_clmm.is_some()
                        || p.raydium_cpmm.is_some()
                        || !c.key.starts_with("evm:")
                        || p.protocol != format!("{}-advanced", v.protocol)
                        || p.id != format!("{}/{}", v.manager, v.pool_id)
                        || p.token0 != v.currency0
                        || p.token1 != v.currency1
                        || p.fee_denominator != 1000000
                        || p.fee_numerator != u64::from(v.key_fee)
                        || v.tick_word_radius > 16
                        || !(1..=4096).contains(&v.max_initialized_ticks)
                        || !(1..=8192).contains(&v.max_steps)
                    {
                        return Err(fail());
                    }
                    xone_domain::protocols::validate_identity(
                        &v.manager,
                        &v.expected_manager_code_sha256,
                    )?;
                    let state = xone_domain::singleton::SingletonAdvancedState {
                        protocol: v.protocol.clone(),
                        currency0: v.currency0.clone(),
                        currency1: v.currency1.clone(),
                        key_fee: v.key_fee,
                        snapshot_block_hash: format!("0x{}", "1".repeat(64)),
                        hook_model: v.hook_model.clone().unwrap_or_default(),
                        snapshot: xone_domain::singleton::SingletonCLState {
                            manager: v.manager.clone(),
                            manager_code_sha256: v.expected_manager_code_sha256.clone(),
                            pool_id: v.pool_id.clone(),
                            lp_fee: if v.key_fee == xone_domain::singleton::DYNAMIC_FEE_FLAG {
                                0
                            } else {
                                v.key_fee
                            },
                            protocol_fee0: 0,
                            protocol_fee1: 0,
                            hooks: v.hooks.clone(),
                            parameters: v.parameters.clone(),
                            core: xone_domain::singleton::ConcentratedState {
                                sqrt_price_x96: "79228162514264337593543950336".parse()?,
                                tick: 0,
                                liquidity: "1".parse()?,
                                tick_spacing: v.tick_spacing,
                                max_steps: v.max_steps,
                                tick_words: vec![],
                                ticks: vec![],
                            },
                        },
                    };
                    state.validate_identity()?;
                    continue;
                }

                if p.multi_asset
                    .as_ref()
                    .is_some_and(|v| v.managed_v2.is_some())
                    && !managed_v2::is_managed_v2_protocol(&p.protocol)
                {
                    return Err(fail());
                }
                if p.multi_asset.is_some() && profile.is_none_or(|v| v.family != "multi") {
                    return Err(fail());
                }
                if let Some(profile) = profile.filter(|v| v.family == "multi") {
                    let v = p.multi_asset.as_ref().ok_or_else(fail)?;
                    let v6 = p.protocol == xone_domain::multi_asset::COMPOSABLE_V6_PROTOCOL;
                    let composable = p.protocol == "balancer-v2-composable-regular" || v6;
                    if (v.token_policy != "standard-no-bpt"
                        && !(p.protocol == xone_domain::managed_v2_bpt_state::PROTOCOL
                            && v.token_policy == "standard-bpt")
                        && !(p.protocol == xone_domain::managed_v2_circuit_state::PROTOCOL
                            && v.token_policy == "standard-breaker-bpt")
                        && !(composable && v.token_policy == "standard-with-own-bpt")
                        && !(p.protocol == "curve-metausd-direct"
                            && v.token_policy == "standard-base-lp"))
                        || (v6 && v.token_policy != "standard-with-own-bpt")
                        || p.weighted.is_some()
                        || p.stable.is_some()
                        || p.v2.is_some()
                        || p.v3.is_some()
                        || p.singleton_cl.is_some()
                        || p.raydium_cpmm.is_some()
                        || p.orca_whirlpool.is_some()
                        || p.raydium_clmm.is_some()
                        || !p.program_id.is_empty()
                        || !p.accounts.is_empty()
                    {
                        return Err(fail());
                    }
                    if managed_v2::is_managed_v2_protocol(&p.protocol) {
                        if v.tokens.iter().any(|token| {
                            token.curve_ng_erc4626.is_some()
                                || token.curve_ng_oracle.is_some()
                                || token.curve_ng_rebasing
                        }) {
                            return Err(fail());
                        }
                        p.validate_managed_v2(&c.key)?;
                        continue;
                    }
                    if !matches!(
                        p.protocol.as_str(),
                        "curve-crypto2-full" | "curve-crypto2-ramp"
                    ) && (!v.expected_lp_token.is_empty()
                        || !v.expected_lp_token_code_sha256.is_empty())
                    {
                        return Err(fail());
                    }
                    if matches!(
                        p.protocol.as_str(),
                        "curve-crypto2-full" | "curve-crypto2-ramp"
                    ) && (xone_domain::protocols::validate_address(&v.expected_lp_token)
                        .is_err()
                        || v.expected_lp_token_code_sha256
                            != xone_domain::curve_crypto_state::LP_RUNTIME_SHA256
                        || !v.expected_implementation.is_empty()
                        || !v.expected_implementation_code_sha256.is_empty())
                    {
                        return Err(fail());
                    }
                    if p.protocol != "curve-metausd-direct"
                        && !v.expected_base_pool_code_sha256.is_empty()
                    {
                        return Err(fail());
                    }
                    if p.protocol == "curve-metausd-direct"
                        && (v.token_policy != "standard-base-lp"
                            || v.expected_implementation.is_empty()
                            || c.pools
                                .iter()
                                .any(|other| other.id == xone_domain::curve_meta_state::BASE_POOL))
                    {
                        return Err(fail());
                    }
                    if v.enable_underlying
                        && (p.protocol != "curve-metausd-direct"
                            || c.key != "evm:1"
                            || v.expected_base_pool_code_sha256
                                != xone_domain::curve_meta_state::BASE_RUNTIME_SHA256
                            || !v.tokens.get(1).is_some_and(|token| {
                                token.expected_code_sha256
                                    == xone_domain::curve_meta_state::BASE_LP_RUNTIME_SHA256
                            }))
                    {
                        return Err(fail());
                    }
                    let n = v.tokens.len();
                    if !(2..=38).contains(&n) {
                        return Err(fail());
                    }
                    let weighted = p.protocol.starts_with("balancer-v2-");
                    if weighted {
                        if !v.expected_implementation.is_empty()
                            || !v.expected_implementation_code_sha256.is_empty()
                        {
                            return Err(fail());
                        }
                    } else if !v.expected_implementation.is_empty() {
                        xone_domain::protocols::validate_identity(
                            &v.expected_implementation,
                            &v.expected_implementation_code_sha256,
                        )?;
                    } else if !v.expected_implementation_code_sha256.is_empty() {
                        return Err(fail());
                    }
                    let weights = if weighted && !composable {
                        (0..n)
                            .map(|i| {
                                if i + 1 == n {
                                    (1_000_000_000_000_000_000u64
                                        - 10_000_000_000_000_000u64 * (n as u64 - 1))
                                        .to_string()
                                        .parse()
                                } else {
                                    "10000000000000000".parse()
                                }
                            })
                            .collect::<Result<Vec<_>>>()?
                    } else {
                        Vec::new()
                    };
                    let assets = v
                        .tokens
                        .iter()
                        .map(|a| {
                            Ok(xone_domain::multi_asset::MultiAsset {
                                token: a.token.clone(),
                                balance: xone_domain::Amount::zero(),
                                scaling: "1000000000000000000".parse()?,
                                code_sha256: a.expected_code_sha256.clone(),
                            })
                        })
                        .collect::<Result<Vec<_>>>()?;
                    let mut ng = if p.protocol == "curve-stableswap-ng" {
                        if !v.expected_implementation.is_empty()
                            || !v.expected_implementation_code_sha256.is_empty()
                        {
                            return Err(fail());
                        }
                        Some(xone_domain::curve_ng_state::CurveNGState {
                            stored_balances: vec![Amount::zero(); n],
                            admin_balances: vec![Amount::zero(); n],
                            last_prices_packed: vec![Amount::zero(); n - 1],
                            last_d_packed: Amount::zero(),
                            ma_last_time: Amount::zero(),
                            ma_exp_time: 1,
                            d_ma_time: 1,
                            timestamp: 1,
                            block_number: 1,
                            block_hash: format!("0x{}", "1".repeat(64)),
                            offpeg_fee_multiplier: "10000000000".parse()?,
                            erc4626_rates: Vec::new(),
                            oracle_rates: Vec::new(),
                            rebasing_token_indices: Vec::new(),
                            live_balances: Vec::new(),
                            stlink_shares: None,
                        })
                    } else {
                        None
                    };
                    if p.protocol == "balancer-v2-managed-fees" {
                        return Err(err("MANAGED_FEE_RUNTIME_UNAVAILABLE"));
                    }
                    let managed_fees = None;
                    let amplification: Amount = if composable {
                        "100000"
                    } else if weighted {
                        "0"
                    } else {
                        "10000"
                    }
                    .parse()?;
                    let crypto_gamma: Amount = "10000000000".parse()?;
                    let mut rate_caches = Vec::new();
                    for (index, token) in v.tokens.iter().enumerate() {
                        if token.curve_ng_rebasing {
                            let state = ng.as_mut().ok_or_else(fail)?;
                            if token.curve_ng_erc4626.is_some()
                                || token.curve_ng_oracle.is_some()
                                || !token.rate_provider.is_empty()
                                || !token.rate_provider_code_sha256.is_empty()
                                || token.rate_provider_context_independent
                            {
                                return Err(fail());
                            }
                            state.rebasing_token_indices.push(index as u32);
                        }
                        if let Some(source) = &token.curve_ng_erc4626 {
                            let state = ng.as_mut().ok_or_else(fail)?;
                            if !token.rate_provider.is_empty()
                                || !token.rate_provider_code_sha256.is_empty()
                                || token.rate_provider_context_independent
                                || token.curve_ng_oracle.is_some()
                            {
                                return Err(fail());
                            }
                            state
                                .erc4626_rates
                                .push(xone_domain::curve_ng_state::Erc4626Rate {
                                    token_index: index as u32,
                                    underlying_token: source.underlying_token.clone(),
                                    underlying_code_sha256: source.underlying_code_sha256.clone(),
                                    share_decimals: 18,
                                    underlying_decimals: 18,
                                    converted_assets: "1000000000000000000".parse()?,
                                });
                        }
                        if let Some(source) = &token.curve_ng_oracle {
                            let state = ng.as_mut().ok_or_else(fail)?;
                            if !token.rate_provider.is_empty()
                                || !token.rate_provider_code_sha256.is_empty()
                                || token.rate_provider_context_independent
                            {
                                return Err(fail());
                            }
                            state
                                .oracle_rates
                                .push(xone_domain::curve_ng_state::OracleRate {
                                    token_index: index as u32,
                                    provider: source.provider.clone(),
                                    provider_code_sha256: source.provider_code_sha256.clone(),
                                    selector: source.selector.clone(),
                                    token_decimals: 18,
                                    observed_rate: "1000000000000000000".parse()?,
                                });
                        }
                        if token.rate_provider.is_empty()
                            && token.rate_provider_code_sha256.is_empty()
                            && !token.rate_provider_context_independent
                        {
                            continue;
                        }
                        if !v6 {
                            return Err(fail());
                        }
                        rate_caches.push(xone_domain::multi_asset::BalancerComposableV6RateCache {
                            token_index: index as u32,
                            provider: token.rate_provider.clone(),
                            provider_code_sha256: token.rate_provider_code_sha256.clone(),
                            current: "1000000000000000000".parse()?,
                            old: "1000000000000000000".parse()?,
                            duration: 0,
                            expires: 1,
                            observed_refresh_rate: None,
                        });
                    }
                    if let Some(state) = ng
                        .as_mut()
                        .filter(|state| !state.rebasing_token_indices.is_empty())
                    {
                        state.live_balances = vec![Amount::zero(); n];
                    }
                    let has_rebasing = ng
                        .as_ref()
                        .is_some_and(|state| !state.live_balances.is_empty());
                    let has_rates = !rate_caches.is_empty();
                    let has_erc4626 = ng
                        .as_ref()
                        .is_some_and(|state| !state.erc4626_rates.is_empty());
                    let has_oracle = ng
                        .as_ref()
                        .is_some_and(|state| !state.oracle_rates.is_empty());
                    let state = xone_domain::multi_asset::MultiAssetState {
                        composable_v6: if v6 {
                            Some(xone_domain::multi_asset::BalancerComposableV6State {
                                total_supply: "1".parse()?,
                                last_join_exit_amp: amplification.clone(),
                                last_join_exit_invariant: "1".parse()?,
                                protocol_swap_fee: Amount::zero(),
                                protocol_yield_fee: Amount::zero(),
                                fee_collector: format!("0x{}", "1".repeat(40)),
                                collector_bpt: Amount::zero(),
                                yield_exempt: false,
                                rate_snapshot_timestamp: has_rates.then_some(1),
                                rate_caches,
                            })
                        } else {
                            None
                        },
                        managed_v2: None,
                        curve_crypto: if matches!(
                            p.protocol.as_str(),
                            "curve-crypto2-full" | "curve-crypto2-ramp"
                        ) {
                            Some(xone_domain::curve_crypto_state::CurveCryptoState {
                                ramp: if p.protocol == "curve-crypto2-ramp" {
                                    Some(xone_domain::curve_crypto_state::CurveCryptoRamp {
                                        initial_amp: amplification.clone(),
                                        initial_gamma: crypto_gamma.clone(),
                                        initial_time: 0,
                                    })
                                } else {
                                    None
                                },
                                gamma: crypto_gamma,
                                out_fee: p.fee_numerator.max(500000).to_string().parse()?,
                                fee_gamma: "230000000000000".parse()?,
                                allowed_extra_profit: "1000000000000000000".parse()?,
                                adjustment_step: "146000000000000".parse()?,
                                ma_half_time: 600,
                                invariant: "2000000000000000000000000".parse()?,
                                price_scale: "1000000000000000000".parse()?,
                                price_oracle: "1000000000000000000".parse()?,
                                last_prices: "1000000000000000000".parse()?,
                                last_prices_timestamp: 0,
                                xcp_profit: "1000000000000000000".parse()?,
                                xcp_profit_a: "1000000000000000000".parse()?,
                                virtual_price: "1000000000000000000".parse()?,
                                not_adjusted: false,
                                future_a_gamma_time: 0,
                                lp_token: v.expected_lp_token.clone(),
                                lp_token_code_sha256: v.expected_lp_token_code_sha256.clone(),
                                total_supply: "1000000000000000000000000".parse()?,
                                admin_receiver: format!("0x{}", "0".repeat(40)),
                                admin_receiver_balance: Amount::zero(),
                                raw_balances: vec![Amount::zero(); 2],
                                timestamp: 1,
                                block_number: 1,
                                block_hash: format!("0x{}", "1".repeat(64)),
                            })
                        } else {
                            None
                        },
                        curve_meta: if p.protocol == "curve-metausd-direct" {
                            Some(xone_domain::curve_meta_state::CurveMetaState {
                                implementation: v.expected_implementation.clone(),
                                implementation_code_sha256: v
                                    .expected_implementation_code_sha256
                                    .clone(),
                                base_pool: xone_domain::curve_meta_state::BASE_POOL.into(),
                                base_pool_code_sha256: v.expected_base_pool_code_sha256.clone(),
                                base_virtual_price: "1000000000000000000".parse()?,
                                stored_balances: vec![Amount::zero(); 2],
                                admin_balances: vec![Amount::zero(); 2],
                                timestamp: 1,
                                block_number: 1,
                                block_hash: format!("0x{}", "1".repeat(64)),
                                base_pool_state: None,
                            })
                        } else {
                            None
                        },
                        managed_fees,
                        curve_ng: ng,
                        code_sha256: v.expected_code_sha256.clone(),
                        vault: v.expected_vault.clone(),
                        vault_code_sha256: v.expected_vault_code_sha256.clone(),
                        pool_id: v.pool_id.clone(),
                        assets,
                        weights,
                        amplification,
                        admin_fee: if weighted { 0 } else { 5_000_000_000 },
                    };
                    let pool = xone_domain::Pool::from(xone_domain::PoolData {
                        trident_constant_product: None,
                        pancake_bsc_lm: None,
                        pancake_lm: None,
                        slipstream_context: None,
                        lfj: None,
                        meteora: None,
                        pump: None,
                        infinity_bin: None,
                        multi_asset: Some(state),
                        singleton_advanced: None,
                        weighted: None,
                        stable: None,
                        v2: None,
                        v3: None,
                        singleton_cl: None,
                        raydium_cpmm: None,
                        orca_whirlpool: None,
                        raydium_clmm: None,
                        chain_key: c.key.clone(),
                        pool_id: p.id.clone(),
                        protocol: p.protocol.clone(),
                        token0: p.token0.clone(),
                        token1: p.token1.clone(),
                        reserve0: xone_domain::Amount::zero(),
                        reserve1: xone_domain::Amount::zero(),
                        fee_numerator: p.fee_numerator,
                        fee_denominator: p.fee_denominator,
                        adapter_version: if has_rates {
                            xone_domain::multi_asset::COMPOSABLE_V6_CACHED_ADAPTER.into()
                        } else if has_rebasing {
                            xone_domain::curve_ng_state::REBASING_ADAPTER.into()
                        } else if has_oracle {
                            xone_domain::curve_ng_state::ORACLE_ADAPTER.into()
                        } else if has_erc4626 {
                            xone_domain::curve_ng_state::ERC4626_ADAPTER.into()
                        } else {
                            profile.adapter.into()
                        },
                        token_behavior: "standard".into(),
                    });
                    pool.validate()?;
                    continue;
                }

                if p.weighted.is_some() && profile.is_none_or(|v| v.family != "weighted") {
                    return Err(fail());
                }
                if profile.is_some_and(|x| x.family == "rayclmm") {
                    let v = p.raydium_clmm.as_ref().ok_or_else(fail)?;
                    if v.expected_programdata != xone_domain::raydium_clmm::PROGRAM_DATA
                        || !c.key.starts_with("solana:")
                        || c.confirmation_tag != "finalized"
                        || p.program_id != xone_domain::raydium_clmm::PROGRAM_ID
                        || p.accounts.len() != 7
                        || p.accounts[0] != p.id
                        || p.accounts[4] != p.token0
                        || p.accounts[5] != p.token1
                        || p.fee_denominator != 1000000
                        || p.fee_numerator >= 1000000
                        || p.v2.is_some()
                        || p.v3.is_some()
                        || p.stable.is_some()
                        || p.singleton_cl.is_some()
                        || p.raydium_cpmm.is_some()
                        || p.orca_whirlpool.is_some()
                        || !(1..=8192).contains(&v.max_steps)
                        || !(3..=7).contains(&v.tick_array_starts.len())
                    {
                        return Err(fail());
                    }
                    let span =
                        i64::from(v.tick_array_starts[1]) - i64::from(v.tick_array_starts[0]);
                    if span <= 0 || span % 60 != 0 || span / 60 > 1000 {
                        return Err(fail());
                    }
                    for (i, start) in v.tick_array_starts.iter().enumerate() {
                        let start = i64::from(*start);
                        if start % span != 0
                            || (!xone_domain::raydium_clmm::supports_bitmap_extension(&p.protocol)
                                && !(-512..=511).contains(&(start / span)))
                            || !(-7680..=7679).contains(&(start / span))
                            || start > 443636
                            || start + span <= -443636
                            || i > 0 && start != i64::from(v.tick_array_starts[i - 1]) + span
                        {
                            return Err(fail());
                        }
                    }
                    let mut keys = std::collections::BTreeSet::new();
                    for key in p.accounts.iter().map(String::as_str).chain([
                        p.program_id.as_str(),
                        v.expected_programdata.as_str(),
                        xone_domain::raydium::TOKEN_PROGRAM,
                        xone_domain::raydium::CLOCK,
                    ]) {
                        xone_domain::raydium::validate_pubkey(key)?;
                        if !keys.insert(key) {
                            return Err(fail());
                        }
                    }
                    if let Some(token) = &v.token_program_upgrade {
                        if token.programdata != CLASSIC_TOKEN_PROGRAMDATA
                            || token.deployed_slot == 0
                            || !keys.insert(token.programdata.as_str())
                        {
                            return Err(fail());
                        }
                    }
                    for h in [
                        &v.expected_program_code_sha256,
                        &v.expected_token_program_code_sha256,
                    ] {
                        if h.len() != 64 || *h != h.to_ascii_lowercase() || hex::decode(h).is_err()
                        {
                            return Err(fail());
                        }
                    }
                    if xone_domain::raydium::validate_pubkey(&p.token0)?
                        >= xone_domain::raydium::validate_pubkey(&p.token1)?
                    {
                        return Err(fail());
                    }
                    continue;
                } else if p.raydium_clmm.is_some() {
                    return Err(fail());
                }

                if profile.is_some_and(|x| x.family == "orca") {
                    let v = p.orca_whirlpool.as_ref().ok_or_else(fail)?;
                    if v.expected_programdata != xone_domain::orca::PROGRAM_DATA
                        || !c.key.starts_with("solana:")
                        || c.confirmation_tag != "finalized"
                        || p.program_id != xone_domain::orca::PROGRAM_ID
                        || p.accounts.len() != 6
                        || p.accounts[0] != p.id
                        || p.accounts[4] != p.token0
                        || p.accounts[5] != p.token1
                        || p.fee_denominator != 1000000
                        || p.fee_numerator > 60000
                        || p.v2.is_some()
                        || p.v3.is_some()
                        || p.stable.is_some()
                        || p.singleton_cl.is_some()
                        || p.raydium_cpmm.is_some()
                        || !(1..=8192).contains(&v.max_steps)
                        || !(3..=7).contains(&v.tick_array_starts.len())
                        || (p.protocol == xone_domain::orca_token_2022::PROFILE)
                            != v.token_2022.is_some()
                        || matches!(
                            p.protocol.as_str(),
                            "orca-whirlpools-adaptive" | "orca-whirlpools-adaptive-rewards"
                        ) && v.tick_array_starts.len() != 3
                        || v.tick_array_starts.windows(2).any(|x| x[1] <= x[0])
                    {
                        return Err(fail());
                    }
                    if matches!(
                        p.protocol.as_str(),
                        "orca-whirlpools-adaptive"
                            | "orca-whirlpools-adaptive-rewards"
                            | "orca-whirlpools-adaptive-dynamic"
                            | xone_domain::orca_token_2022::PROFILE
                    ) {
                        let starts = &v.tick_array_starts;
                        let span = i64::from(starts[1]) - i64::from(starts[0]);
                        if span <= 0
                            || span % 88 != 0
                            || span / 88 > u16::MAX.into()
                            || starts
                                .windows(2)
                                .any(|w| i64::from(w[1]) - i64::from(w[0]) != span)
                            || starts.iter().any(|start| {
                                let start = i64::from(*start);
                                start % span != 0
                                    || start
                                        < i64::from(xone_domain::orca::MIN_TICK).div_euclid(span)
                                            * span
                                    || start > i64::from(xone_domain::orca::MAX_TICK)
                            })
                        {
                            return Err(fail());
                        }
                    }
                    let mut keys = std::collections::BTreeSet::new();
                    for key in p.accounts.iter().map(String::as_str).chain([
                        p.program_id.as_str(),
                        v.expected_programdata.as_str(),
                        xone_domain::raydium::TOKEN_PROGRAM,
                        xone_domain::raydium::CLOCK,
                    ]) {
                        xone_domain::raydium::validate_pubkey(key)?;
                        if !keys.insert(key) {
                            return Err(fail());
                        }
                    }
                    if let Some(token) = &v.token_2022 {
                        if token.programdata != xone_domain::spl_token_2022::PROGRAMDATA
                            || token.deployed_slot == 0
                            || token.code_sha256.len() != 64
                            || token.code_sha256 != token.code_sha256.to_ascii_lowercase()
                            || hex::decode(&token.code_sha256).is_err()
                            || !keys.insert(token.programdata.as_str())
                            || !keys.insert(xone_domain::spl_token_2022::PROGRAM)
                        {
                            return Err(fail());
                        }
                    }
                    if let Some(token) = &v.token_program_upgrade {
                        if token.programdata != CLASSIC_TOKEN_PROGRAMDATA
                            || token.deployed_slot == 0
                            || !keys.insert(token.programdata.as_str())
                        {
                            return Err(fail());
                        }
                    }
                    for code in [
                        &v.expected_program_code_sha256,
                        &v.expected_token_program_code_sha256,
                    ] {
                        if code.len() != 64
                            || *code != code.to_ascii_lowercase()
                            || hex::decode(code).is_err()
                        {
                            return Err(fail());
                        }
                    }
                    if xone_domain::raydium::validate_pubkey(&p.token0)?
                        >= xone_domain::raydium::validate_pubkey(&p.token1)?
                    {
                        return Err(fail());
                    }
                    continue;
                } else if p.orca_whirlpool.is_some() {
                    return Err(fail());
                }

                if profile.is_some_and(|x| x.family == "raydium") {
                    let v = p.raydium_cpmm.as_ref().ok_or_else(fail)?;
                    let identity = (
                        p.protocol.as_str(),
                        v.expected_programdata.as_str(),
                        v.expected_deployed_slot,
                        v.expected_program_code_sha256.as_str(),
                    );
                    if raydium_program.replace(identity).is_some_and(|prior| prior != identity) {
                        return Err(err("RAYDIUM_PROGRAM_VERSION_CONFLICT"));
                    }
                    if v.expected_programdata != xone_domain::raydium::PROGRAM_DATA
                        || !c.key.starts_with("solana:")
                        || c.confirmation_tag != "finalized"
                        || p.program_id != xone_domain::raydium::PROGRAM_ID
                        || p.accounts.len() != 6
                        || p.accounts[0] != p.id
                        || p.accounts[4] != p.token0
                        || p.accounts[5] != p.token1
                        || p.fee_denominator != 1000000
                        || p.fee_numerator >= 1000000
                        || p.v2.is_some()
                        || p.v3.is_some()
                        || p.stable.is_some()
                        || p.singleton_cl.is_some()
                    {
                        return Err(fail());
                    }
                    let mut keys = std::collections::BTreeSet::new();
                    for key in p.accounts.iter().map(String::as_str).chain([
                        p.program_id.as_str(),
                        v.expected_programdata.as_str(),
                        xone_domain::raydium::TOKEN_PROGRAM,
                        xone_domain::raydium::CLOCK,
                    ]) {
                        xone_domain::raydium::validate_pubkey(key)?;
                        if !keys.insert(key) {
                            return Err(fail());
                        }
                    }
                    if let Some(token) = &v.token_program_upgrade {
                        if token.programdata != CLASSIC_TOKEN_PROGRAMDATA
                            || token.deployed_slot == 0
                            || !keys.insert(token.programdata.as_str())
                        {
                            return Err(fail());
                        }
                    }
                    for h in [
                        &v.expected_program_code_sha256,
                        &v.expected_token_program_code_sha256,
                    ] {
                        if h.len() != 64 || *h != h.to_ascii_lowercase() || hex::decode(h).is_err()
                        {
                            return Err(fail());
                        }
                    }
                    if xone_domain::raydium::validate_pubkey(&p.token0)?
                        >= xone_domain::raydium::validate_pubkey(&p.token1)?
                    {
                        return Err(fail());
                    }
                    continue;
                } else if p.raydium_cpmm.is_some() {
                    return Err(fail());
                }

                if profile.is_none_or(|x| x.family != "singleton")
                    && c.key.starts_with("evm:")
                    && p.id.to_ascii_lowercase().starts_with("0x")
                {
                    xone_domain::protocols::validate_address(&p.id)?;
                }
                if profile.is_some() && !c.key.starts_with("evm:") {
                    return Err(fail());
                }
                if p.v2.is_some() {
                    for a in [&p.id, &p.token0, &p.token1] {
                        if !a.starts_with("0x")
                            || a.len() != 42
                            || *a != a.to_ascii_lowercase()
                            || hex::decode(&a[2..]).is_err()
                        {
                            return Err(fail());
                        }
                    }
                }
                if profile.is_none() && expected == "chain-parser-go" {
                    return Err(fail());
                }
                if let Some(profile) = profile.filter(|p| p.family == "weighted") {
                    let v = p.weighted.as_ref().ok_or_else(fail)?;
                    if p.stable.is_some()
                        || p.v2.is_some()
                        || p.v3.is_some()
                        || p.singleton_cl.is_some()
                        || p.raydium_cpmm.is_some()
                        || p.orca_whirlpool.is_some()
                        || p.raydium_clmm.is_some()
                        || v.token_policy != "standard-no-bpt"
                        || !p.program_id.is_empty()
                        || !p.accounts.is_empty()
                    {
                        return Err(fail());
                    }
                    let model = xone_domain::Pool::from(xone_domain::PoolData {
                        trident_constant_product: None,
                        pancake_bsc_lm: None,
                        pancake_lm: None,
                        slipstream_context: None,
                        lfj: None,
                        meteora: None,
                        pump: None,
                        infinity_bin: None,
                        multi_asset: None,
                        singleton_advanced: None,
                        weighted: Some(xone_domain::weighted::WeightedState {
                            code_sha256: v.expected_code_sha256.clone(),
                            vault: v.expected_vault.clone(),
                            vault_code_sha256: v.expected_vault_code_sha256.clone(),
                            pool_id: v.pool_id.clone(),
                            scaling0: "1000000000000000000".parse()?,
                            scaling1: "1000000000000000000".parse()?,
                            weight0: "500000000000000000".parse()?,
                            weight1: "500000000000000000".parse()?,
                            token0_code_sha256: v.expected_token0_code_sha256.clone(),
                            token1_code_sha256: v.expected_token1_code_sha256.clone(),
                        }),
                        stable: None,
                        v2: None,
                        v3: None,
                        singleton_cl: None,
                        raydium_cpmm: None,
                        orca_whirlpool: None,
                        raydium_clmm: None,
                        chain_key: c.key.clone(),
                        pool_id: p.id.clone(),
                        protocol: p.protocol.clone(),
                        token0: p.token0.clone(),
                        token1: p.token1.clone(),
                        reserve0: xone_domain::Amount::zero(),
                        reserve1: xone_domain::Amount::zero(),
                        fee_numerator: p.fee_numerator,
                        fee_denominator: p.fee_denominator,
                        adapter_version: profile.adapter.into(),
                        token_behavior: "standard".into(),
                    });
                    model.validate()?;
                    continue;
                } else if p.weighted.is_some() {
                    return Err(fail());
                }
                if profile.is_some_and(|p| p.family == "singleton") {
                    let v = p.singleton_cl.as_ref().ok_or_else(fail)?;
                    xone_domain::protocols::validate_identity(
                        &v.manager,
                        &v.expected_manager_code_sha256,
                    )?;
                    if p.v2.is_some()
                        || p.v3.is_some()
                        || p.stable.is_some()
                        || v.tick_word_radius > 16
                        || !(1..=4096).contains(&v.max_initialized_ticks)
                        || !(1..=8192).contains(&v.max_steps)
                        || p.fee_denominator != 1000000
                        || p.fee_numerator != u64::from(v.lp_fee)
                    {
                        return Err(fail());
                    }
                    let id = xone_domain::singleton::pool_id(
                        &p.protocol,
                        &v.manager,
                        &p.token0,
                        &p.token1,
                        v.lp_fee,
                        v.tick_spacing,
                        &v.parameters,
                    )?;
                    if id != v.pool_id || p.id != format!("{}/{}", v.manager, id) {
                        return Err(fail());
                    }
                } else if p.singleton_cl.is_some() {
                    return Err(fail());
                }
                if let Some(profile) =
                    profile.filter(|p| ["aero", "curve", "balancer"].contains(&p.family))
                {
                    let v = p.stable.as_ref().ok_or_else(fail)?;
                    if p.v2.is_some()
                        || p.v3.is_some()
                        || p.fee_denominator != profile.fee_denominator
                    {
                        return Err(fail());
                    }
                    xone_domain::protocols::validate_identity(&p.id, &v.expected_code_sha256)?;
                    for a in [&p.token0, &p.token1] {
                        xone_domain::protocols::validate_address(a)?;
                    }
                    if !v.expected_implementation.is_empty() {
                        xone_domain::protocols::validate_identity(
                            &v.expected_implementation,
                            &v.expected_implementation_code_sha256,
                        )?;
                    } else if !v.expected_implementation_code_sha256.is_empty() {
                        return Err(fail());
                    }
                    match profile.family {
                        "aero" => {
                            xone_domain::protocols::validate_identity(
                                &v.expected_factory,
                                &v.expected_factory_code_sha256,
                            )?;
                            if !v.expected_vault.is_empty() || !v.pool_id.is_empty() {
                                return Err(fail());
                            }
                        }
                        "curve" => {
                            if !v.expected_factory.is_empty()
                                || !v.expected_vault.is_empty()
                                || !v.pool_id.is_empty()
                            {
                                return Err(fail());
                            }
                        }
                        "balancer" => {
                            xone_domain::protocols::validate_identity(
                                &v.expected_vault,
                                &v.expected_vault_code_sha256,
                            )?;
                            if v.pool_id.len() != 66
                                || !v.pool_id.starts_with("0x")
                                || hex::decode(&v.pool_id[2..]).is_err()
                                || !v.expected_factory.is_empty()
                            {
                                return Err(fail());
                            }
                        }
                        _ => return Err(fail()),
                    }
                } else if p.stable.is_some() {
                    return Err(fail());
                }
                if let Some(v) = &p.v2 {
                    if profile.is_none_or(|p| p.family != "v2") {
                        return Err(fail());
                    }
                    xone_domain::protocols::validate_identity(
                        &v.expected_factory,
                        &v.expected_code_sha256,
                    )?;
                }
                if let Some(profile) = profile.filter(|p| p.family == "v2") {
                    if profile.require_identity && p.v2.is_none() {
                        return Err(fail());
                    }
                    if p.protocol == xone_domain::v2_swap::PROFILE {
                        let v = p.v2.as_ref().ok_or_else(fail)?;
                        if v.expected_code_sha256 != xone_domain::v2_swap::PAIR_CODE_SHA256
                            || p.token0 >= p.token1
                            || !p.program_id.is_empty()
                            || !p.accounts.is_empty()
                        {
                            return Err(fail());
                        }
                        for a in [&p.id, &p.token0, &p.token1, &v.expected_factory] {
                            if xone_domain::protocols::validate_address(a).is_err()
                                || a[2..].bytes().all(|b| b == b'0')
                            {
                                return Err(fail());
                            }
                        }
                    }
                    if profile.fee_denominator != 0
                        && (p.fee_numerator != profile.fee_numerator
                            || p.fee_denominator != profile.fee_denominator)
                    {
                        return Err(fail());
                    }
                }
                if profile.is_some_and(|p| p.family == "v3") {
                    let v = p.v3.as_ref().ok_or_else(fail)?;
                    if !v.expected_implementation.is_empty() {
                        xone_domain::protocols::validate_identity(
                            &v.expected_implementation,
                            &v.expected_implementation_code_sha256,
                        )?;
                    } else if !v.expected_implementation_code_sha256.is_empty() {
                        return Err(fail());
                    }
                    if p.protocol == "aerodrome-slipstream"
                        || !v.expected_factory_code_sha256.is_empty()
                    {
                        xone_domain::protocols::validate_identity(
                            &v.expected_factory,
                            &v.expected_factory_code_sha256,
                        )?;
                    }
                    if v.tick_word_radius > 16
                        || v.tick_read_concurrency > 4
                        || v.tick_read_batch_size > 16
                        || (v.tick_read_multicall
                            && (p.protocol != "uniswap-v3"
                                || !matches!(c.key.as_str(), "evm:8453" | "evm:42161")
                                || v.tick_read_batch_size != 0))
                        || !(1..=4096).contains(&v.max_initialized_ticks)
                        || !(1..=8192).contains(&v.max_steps)
                        || p.fee_denominator != 1000000
                        || p.fee_numerator >= 1000000
                    {
                        return Err(fail());
                    }
                    for a in [&p.id, &p.token0, &p.token1, &v.expected_factory] {
                        if !a.starts_with("0x")
                            || a.len() != 42
                            || *a != a.to_ascii_lowercase()
                            || hex::decode(&a[2..]).is_err()
                        {
                            return Err(fail());
                        }
                    }
                    if v.expected_code_sha256.len() != 64
                        || v.expected_code_sha256 != v.expected_code_sha256.to_ascii_lowercase()
                        || hex::decode(&v.expected_code_sha256).is_err()
                    {
                        return Err(fail());
                    }
                } else if p.v3.is_some() {
                    return Err(fail());
                }
            }
            validate_chain(&c.key)?;
            if !seen.insert(&c.key)
                || c.assignment_version == 0
                || c.genesis_hash.is_empty()
                || c.auto_reorg_window == 0
                || expected != "dex-router" && c.owner_service != expected
            {
                return Err(fail());
            }
            if c.key.starts_with("evm:") && c.owner_service != "chain-parser-go"
                || c.key.starts_with("solana:") && c.owner_service != "chain-parser-rust"
                || expected != "dex-router"
                    && self.service.mode == "rpc"
                    && c.rpc_urls.is_empty()
                    && !self.yellowstone.contains_key(&c.key)
            {
                return Err(fail());
            }
        }
        if s.max_baseline_age_ms > 315360000000
            || s.max_tail_blocks > 100000
            || j.poll_interval_ms > 60000
            || j.request_timeout_ms > 60000
            || self.api.quote_timeout_ms > 60000
            || self.api.requests_per_minute > 1000000
            || r.max_state_age_ms > 315360000000
            || r.quote_ttl_ms > 600000
            || self.control.lease_ttl_ms > 3600000
            || self.control.min_commit_remaining_ms == 0
            || j.kafka.transaction_timeout_ms > 60000
            || sim.max_gas > 1000000000
            || sim.max_state_reads > 1000000
            || sim.timeout_ms > 60000
        {
            return Err(fail());
        }
        let c = &self.control;
        let k = &self.journal.kafka;
        if c.instance_id.is_empty()
            || c.lease_ttl_ms < 1000
            || c.renewal_ms == 0
            || c.renewal_ms >= c.lease_ttl_ms / 3
            || c.min_commit_remaining_ms >= c.lease_ttl_ms
            || !["disabled", "postgres"].contains(&c.backend.as_str())
        {
            return Err(fail());
        }
        if c.backend == "postgres"
            && (c.dsn_file.is_empty()
                || expected != "chain-parser-rust" && !c.allow_plaintext_development)
        {
            return Err(fail());
        }
        if k.replica_id.is_empty()
            || !(1024..=1048576).contains(&k.chunk_bytes)
            || k.transaction_timeout_ms == 0
            || !(3..=100000).contains(&k.max_tail_records)
        {
            return Err(fail());
        }
        if j.transport == "kafka" {
            if k.brokers.is_empty()
                || !k.valid_security_profile()
                || expected != "dex-router"
                    && c.backend != "postgres"
                    && !(expected == "chain-parser-go"
                        && self.service.role == "analytics"
                        && ["journal", "journal-continuous"].contains(&self.service.mode.as_str()))
                || c.min_commit_remaining_ms <= k.transaction_timeout_ms
            {
                return Err(fail());
            }
            let mut topics = std::collections::BTreeSet::new();
            for chain in &self.chains {
                let topic = k.topics.get(&chain.key).ok_or_else(fail)?;
                if topic.is_empty() || !topics.insert(topic) {
                    return Err(fail());
                }
            }
        }
        Ok(())
    }
}
fn valid_private_listener(listen: &str) -> bool {
    use std::net::{IpAddr, SocketAddr};
    let Ok(address) = listen.parse::<SocketAddr>() else {
        return false;
    };
    address.port() != 0
        && match address.ip() {
            IpAddr::V4(ip) => ip.is_loopback() || ip.is_private(),
            IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local(),
        }
}

impl ConfigSnapshot {
    pub fn validate_workload_chain(&self) -> Result<()> {
        use std::ffi::OsStr;

        let key = std::env::var_os("XONE_EXPECTED_CHAIN_KEY");
        let owner = std::env::var_os("XONE_EXPECTED_CHAIN_OWNER");
        let genesis = std::env::var_os("XONE_EXPECTED_CHAIN_GENESIS");
        if key.is_none() && owner.is_none() && genesis.is_none() {
            return Ok(());
        }
        if self.config.service.role == "online"
            && matches!(self.config.chains.as_slice(), [chain]
                if key.as_deref() == Some(OsStr::new(&chain.key))
                    && owner.as_deref() == Some(OsStr::new(&chain.owner_service))
                    && genesis.as_deref() == Some(OsStr::new(&chain.genesis_hash)))
        {
            return Ok(());
        }
        Err(err("WORKLOAD_CHAIN_CONFIG_MISMATCH"))
    }

    pub fn resolve(&self, p: &str) -> PathBuf {
        self.root.join(p)
    }

    pub fn control_secret_path(&self) -> PathBuf {
        self.resolve(&self.config.control.dsn_file)
    }
}
pub fn cli_args() -> Result<(String, bool)> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let mut path = None;
    let mut check = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--config" if path.is_none() && i + 1 < args.len() => {
                i += 1;
                path = Some(args[i].clone());
            }
            "--check-config" if !check => check = true,
            _ => {
                return Err(err(
                    "USAGE: --config config/config-dev.yaml [--check-config]",
                ))
            }
        }
        i += 1;
    }
    Ok((path.ok_or_else(|| err("CONFIG_ARGUMENT_REQUIRED"))?, check))
}
