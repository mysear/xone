//! Private stdin/stdout worker protocol for the existing dex-router executable.
//! This worker never listens on a socket and never submits a transaction.
use crate::evm_fixture::{
    self, FixtureState, SimulationBudget, SimulationError, SimulationOutcome, TransactionContext,
};
use crate::prepared_evm::{
    simulate_prepared, simulate_prepared_exact_out, PreparedExactOutExecution, PreparedExecution,
    PreparedSimulation,
};
use crate::revm_backend::ExecutionControl;
use ring::digest;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    sync::Arc,
    time::{Duration, Instant},
};
use xone_domain::{err, Pool, Result, SnapshotRef};
use xone_execution_plan::{
    exact_out::ExactOutPlan, mixed_v2_v3, pancake_v3, v3_swap, v4_single, BoundEvmExactOutExecution, BoundEvmExecution,
    Context, ExecutorIdentity, Plan,
};
use xone_execution_preparation::evm::{
    ExactOutPreparation, FeeContext, FundingObservation, Preparation,
};

pub const WORKER_PROTOCOL: &str = "xone-local-evm-worker/1";
pub const MAX_WORKER_INPUT_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_WORKER_OUTPUT_BYTES: usize = 1024 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalApprovalReplay {
    pub caller: String,
    pub token: String,
    pub sequence: evm_fixture::ApprovalSequence,
    pub swap_context: TransactionContext,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalWrapReplay {
    pub caller: String,
    pub sequence: evm_fixture::WrapSequence,
    pub swap_context: TransactionContext,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalSimulationBundle {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrap_replay: Option<LocalWrapReplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_replay: Option<LocalApprovalReplay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split_executor: Option<xone_execution_plan::ordered_v2::SplitExecutor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_suffix_executor: Option<xone_execution_plan::ordered_v2::SplitExecutor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_prefix_executor: Option<xone_execution_plan::ordered_v2::SplitExecutor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_dag_executor: Option<xone_execution_plan::ordered_v2::SplitExecutor>,
    pub schema_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_attributes_calldata: Option<String>,
    pub fixture: FixtureState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub executor: Option<ExecutorIdentity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v3_executor: Option<v3_swap::Executor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixed_executor: Option<mixed_v2_v3::Executor>,
    pub transaction_context: TransactionContext,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerPreparation {
    pub funding: FundingObservation,
    pub fees: FeeContext,
    pub component: serde_json::Value,
}
impl WorkerPreparation {
    pub fn transaction_context(&self) -> TransactionContext {
        TransactionContext {
            nonce: self.fees.nonce,
            gas_limit: self.fees.gas_limit,
            gas_price: self.fees.max_fee_per_gas.clone(),
            max_priority_fee_per_gas: Some(self.fees.max_priority_fee_per_gas.clone()),
            chain_id: self.fees.chain_id,
        }
    }
}
/// Full signed envelope and source attributes, never independent VM overrides.
/// This optional extension is absent on the existing Shanghai worker wire.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerOpUser {
    pub transaction_hash: String,
    pub signed_wire: String,
    pub attributes_calldata: String,
}
impl WorkerOpUser {
    pub fn authenticated_context(
        &self,
        fixture: &FixtureState,
        caller: &str,
        budget: &SimulationBudget,
    ) -> Result<evm_fixture::OpTransactionContext> {
        let invalid = || err("SIMULATION_WORKER_OP_BINDING");
        let decode = |value: &str, maximum: usize| -> Result<Vec<u8>> {
            let raw = value.strip_prefix("0x").ok_or_else(invalid)?;
            if raw.len() % 2 != 0
                || raw.len() / 2 > maximum
                || !raw
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            {
                return Err(invalid());
            }
            hex::decode(raw).map_err(|_| invalid())
        };
        let wire = decode(
            &self.signed_wire,
            budget.max_input_bytes.min(16 * 1024 * 1024),
        )?;
        let attributes = decode(&self.attributes_calldata, 260)?;
        let hash = decode(&self.transaction_hash, 32)?;
        if hash.len() != 32 {
            return Err(invalid());
        }
        let expected_caller = caller.parse().map_err(|_| invalid())?;
        let transaction = crate::op_transaction::authenticate_user(
            fixture.execution_environment.chain_id,
            revm::primitives::B256::from_slice(&hash),
            expected_caller,
            &wire,
            budget.max_input_bytes,
        )
        .map_err(|_| invalid())?;
        let fork = historical_op_fork(&fixture.execution_environment)?;
        Ok(evm_fixture::OpTransactionContext {
            fork,
            transaction,
            attributes_calldata: attributes,
        })
    }
}
/// Validate the complete configured source attributes before offering a signing template.
pub fn historical_op_attributes(
    env: &evm_fixture::ExecutionEnvironment,
    encoded: &str,
) -> Result<Vec<u8>> {
    let bad = || err("SIMULATION_WORKER_OP_BINDING");
    let fork = historical_op_fork(env)?;
    let raw = encoded.strip_prefix("0x").ok_or_else(bad)?;
    if raw.len() > 520
        || raw.len() % 2 != 0
        || !raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(bad());
    }
    let bytes = hex::decode(raw).map_err(|_| bad())?;
    use crate::revm_backend::OpFork;
    if matches!(fork, OpFork::Regolith | OpFork::Canyon) {
        xone_execution_preparation::op_l1_cost::decode_parameters(
            &format!("evm:{}", env.chain_id),
            env.timestamp,
            &bytes,
        )?;
    } else {
        let (selector, size) = match fork {
            OpFork::Jovian | OpFork::Karst => ([0x3d, 0xb6, 0xbe, 0x2b], 178),
            OpFork::Isthmus => ([0x09, 0x89, 0x99, 0xbe], 176),
            _ => ([0x44, 0x0a, 0x5e, 0x20], 164),
        };
        if bytes.len() != size || bytes[..4] != selector {
            return Err(bad());
        }
        xone_execution_preparation::op_packed_cost::decode_packed_attributes(&bytes)?;
        if u64::from_be_bytes(bytes[20..28].try_into().unwrap()) > env.timestamp
            || (bytes[68..100].iter().all(|b| *b == 0) && bytes[4..12].iter().all(|b| *b == 0))
        {
            return Err(bad());
        }
    }
    Ok(bytes)
}

/// Exact pinned historical OP/Base interval, never an inferred current VM.
pub fn historical_op_fork(
    env: &evm_fixture::ExecutionEnvironment,
) -> Result<crate::revm_backend::OpFork> {
    let fork = crate::revm_backend::OpFork::at(env.chain_id, env.timestamp)
        .ok_or_else(|| err("SIMULATION_WORKER_OP_BINDING"))?;
    if fork.label() != env.fork {
        return Err(err("SIMULATION_WORKER_OP_BINDING"));
    }
    Ok(fork)
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pancake_v3: Option<WorkerPancakeV3>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mixed: Option<WorkerMixed>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub v3: Option<WorkerV3>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trident: Option<WorkerTrident>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub singleton: Option<WorkerSingleton>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_wrap: Option<evm_fixture::WrapSequence>,
    pub protocol: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split: Option<WorkerSplit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_suffix: Option<WorkerSharedSuffix>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_prefix: Option<WorkerSharedPrefix>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_dag: Option<WorkerSharedDag>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound: Option<BoundEvmExecution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact_out_bound: Option<BoundEvmExactOutExecution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared: Option<WorkerPreparation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub op_user: Option<WorkerOpUser>,
    pub pools: Vec<Pool>,
    pub allowed_targets: Vec<String>,
    pub fixture: FixtureState,
    pub transaction_context: TransactionContext,
    pub budget: SimulationBudget,
    pub expected_genesis_hash: String,
    pub timeout_ms: u64,
}
impl WorkerRequest {
    pub fn check_pancake_binding(
        &self,
    ) -> Result<Option<(&WorkerPancakeV3, pancake_v3::BoundSwap<'_>)>> {
        let Some(swap) = &self.pancake_v3 else { return Ok(None); };
        let invalid = || err("SIMULATION_WORKER_BINDING");
        let prepared = self.prepared.as_ref().ok_or_else(invalid)?;
        if self.op_user.is_some()
            || self.mixed.is_some()
            || self.v3.is_some()
            || self.trident.is_some()
            || self.singleton.is_some()
            || self.direct_wrap.is_some()
            || self.split.is_some()
            || self.shared_suffix.is_some()
            || self.shared_prefix.is_some()
            || self.shared_dag.is_some()
            || self.bound.is_some()
            || self.exact_out_bound.is_some()
            || self.expected_genesis_hash != pancake_v3::GENESIS
            || self.fixture.state_anchor.genesis_hash != pancake_v3::GENESIS
            || self.fixture.state_anchor.chain_key != pancake_v3::CHAIN
            || self.fixture.execution_environment.chain_id != 56
            || self.fixture.execution_environment.fork != "shanghai"
            || self.transaction_context.chain_id != 56
            || !self.allowed_targets.iter().any(|target| target == pancake_v3::ROUTER)
            || xone_domain::hash(&self.transaction_context)?
                != xone_domain::hash(&prepared.transaction_context())?
        {
            return Err(invalid());
        }
        Ok(Some((swap, swap.bind(&self.pools)?)))
    }

    /// Use the same validation path for in-process audits and the isolated worker.
    /// Invalid worker messages fail before execution. Bank or simulation failures
    /// carry a structured error with the worker's resource usage.
    pub fn simulate_prepared_pancake_v3(
        &self,
        control: ExecutionControl,
    ) -> Result<evm_fixture::Result<PreparedSimulation>> {
        let invalid = || err("SIMULATION_WORKER_BINDING");
        let (_, bound) = self.check_pancake_binding()?.ok_or_else(invalid)?;
        let prepared = self.prepared.as_ref().ok_or_else(invalid)?;
        let component: Preparation = serde_json::from_value(prepared.component.clone())
            .map_err(|_| invalid())?;
        if serde_json::to_value(&component).map_err(|_| invalid())? != prepared.component {
            return Err(invalid());
        }
        Ok(crate::prepared_evm::simulate_prepared_pancake_v3(
            &bound, self, prepared, &component, control,
        ))
    }

    pub(crate) fn shared_source(&self) -> Result<Option<evm_fixture::BoundSource<'_>>> {
        use evm_fixture::BoundSource;
        let invalid = || err("SIMULATION_WORKER_BINDING");
        let source = match (&self.shared_suffix, &self.shared_prefix, &self.shared_dag) {
            (Some(s), None, None) => BoundSource::SharedSuffix(&s.bound, &s.expected_executor),
            (None, Some(s), None) => BoundSource::SharedPrefix(&s.bound, &s.expected_executor),
            (None, None, Some(s)) => BoundSource::SharedDag(&s.bound, &s.expected_executor),
            (None, None, None) => return Ok(None),
            _ => return Err(invalid()),
        };
        if self.direct_wrap.is_some()
            || self.bound.is_some()
            || self.exact_out_bound.is_some()
            || self.prepared.is_some()
            || self.split.is_some()
            || self.singleton.is_some()
            || self.trident.is_some()
            || self.v3.is_some()
            || self.mixed.is_some()
        {
            return Err(invalid());
        }
        Ok(Some(source))
    }

    pub(crate) fn op_split(&self) -> Result<Option<&WorkerSplit>> {
        let Some(split) = &self.split else { return Ok(None); };
        if split.approval_sequence.is_some()
            || split.wrap_sequence.is_some()
            || self.direct_wrap.is_some()
            || self.bound.is_some()
            || self.exact_out_bound.is_some()
            || self.prepared.is_some()
            || self.singleton.is_some()
            || self.trident.is_some()
            || self.v3.is_some()
            || self.mixed.is_some()
            || self.shared_suffix.is_some()
            || self.shared_prefix.is_some()
            || self.shared_dag.is_some()
        {
            return Err(err("SIMULATION_WORKER_OP_BINDING"));
        }
        Ok(Some(split))
    }

    pub fn check_v3_binding(&self) -> Result<Option<(&WorkerV3, v3_swap::BoundSwap)>> {
        if self
            .fixture
            .execution_environment
            .restricted_v3_version()
            .is_some()
            && (self.v3.is_none() || self.op_user.is_some())
        {
            return Err(err("SIMULATION_WORKER_BINDING"));
        }
        let Some(v3) = &self.v3 else { return Ok(None); };
        if self.mixed.is_some() || !self.admits_concentrated(&v3.executor.target) {
            return Err(err("SIMULATION_WORKER_BINDING"));
        }
        Ok(Some((v3, v3.bind(&self.pools)?)))
    }

    pub fn check_mixed_binding(&self) -> Result<Option<(&WorkerMixed, mixed_v2_v3::BoundSwap)>> {
        let Some(mixed) = &self.mixed else { return Ok(None); };
        if self.v3.is_some() || !self.admits_concentrated(&mixed.executor.target) {
            return Err(err("SIMULATION_WORKER_BINDING"));
        }
        Ok(Some((mixed, mixed.bind(&self.pools)?)))
    }

    fn admits_concentrated(&self, target: &String) -> bool {
        !(self.pancake_v3.is_some()
            || self.trident.is_some()
            || self.singleton.is_some()
            || self.direct_wrap.is_some()
            || self.split.is_some()
            || self.shared_suffix.is_some()
            || self.shared_prefix.is_some()
            || self.shared_dag.is_some()
            || self.bound.is_some()
            || self.exact_out_bound.is_some()
            || self.prepared.is_some()
            || !self.allowed_targets.contains(target))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSharedSuffix {
    pub bound: xone_execution_plan::ordered_v2::shared_suffix::BoundSharedSuffix,
    pub expected_executor: xone_execution_plan::ordered_v2::SplitExecutor,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSharedPrefix {
    pub bound: xone_execution_plan::ordered_v2::shared_prefix::BoundSharedPrefix,
    pub expected_executor: xone_execution_plan::ordered_v2::SplitExecutor,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSharedDag {
    pub bound: xone_execution_plan::ordered_v2::shared_dag::BoundSharedDag,
    pub expected_executor: xone_execution_plan::ordered_v2::SplitExecutor,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSingleton {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signed_transaction: Option<SignedEvmTransaction>,
    pub plan: SingletonOrder,
    pub executor: String,
    pub executor_code_sha256: String,
    pub infinity_vault: Option<(String, String)>,
    pub token_digests: BTreeMap<String, String>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct SignedEvmTransaction {
    pub transaction_hash: String,
    pub signed_wire: String,
}
impl SignedEvmTransaction {
    pub(crate) fn authenticate(
        &self,
        chain_id: u64,
        caller: revm::primitives::Address,
        budget: &SimulationBudget,
    ) -> Result<(crate::op_transaction::AuthenticatedUser, usize)> {
        let invalid = || err("SIMULATION_WORKER_SIGNED_EVM_BINDING");
        let wire = self.signed_wire.strip_prefix("0x").ok_or_else(invalid)?;
        let hash = self
            .transaction_hash
            .strip_prefix("0x")
            .ok_or_else(invalid)?;
        if hash.len() != 64
            || wire.len() % 2 != 0
            || wire.len() / 2
                > budget
                    .max_input_bytes
                    .min(crate::op_transaction::MAX_WIRE_BYTES)
            || wire.len() as u64 / 2 > budget.max_total_input_bytes
            || !wire
                .bytes()
                .chain(hash.bytes())
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(invalid());
        }
        let wire = hex::decode(wire).map_err(|_| invalid())?;
        let hash = hex::decode(hash).map_err(|_| invalid())?;
        let authenticated = crate::op_transaction::authenticate_evm_user(
            chain_id,
            revm::primitives::B256::from_slice(&hash),
            caller,
            &wire,
            budget.max_input_bytes,
        )
        .map_err(|_| invalid())?;
        Ok((authenticated, wire.len()))
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum StandaloneSwapOrder {
    ExactIn(Box<Plan>),
    ExactOut(Box<ExactOutPlan>),
}
impl StandaloneSwapOrder {
    pub fn scope(&self) -> (&Context, &SnapshotRef, &'static str) {
        match self {
            Self::ExactIn(plan) => (&plan.context, &plan.snapshot, "EXACT_IN"),
            Self::ExactOut(plan) => (&plan.context, &plan.snapshot, "EXACT_OUT"),
        }
    }
}
pub type SingletonOrder = StandaloneSwapOrder;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerPancakeV3 {
    pub plan: StandaloneSwapOrder,
    pub token_code_sha256: BTreeMap<String, String>,
}
impl WorkerPancakeV3 {
    pub fn bind<'a>(&'a self, pools: &'a [Pool]) -> Result<pancake_v3::BoundSwap<'a>> {
        match &self.plan {
            StandaloneSwapOrder::ExactIn(plan) => {
                pancake_v3::bind_exact_in(plan, pools, &self.token_code_sha256)
            }
            StandaloneSwapOrder::ExactOut(plan) => {
                pancake_v3::bind_exact_out(plan, pools, &self.token_code_sha256)
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerMixed {
    pub plan: StandaloneSwapOrder,
    pub executor: mixed_v2_v3::Executor,
}
impl WorkerMixed {
    pub fn bind(&self, pools: &[Pool]) -> Result<mixed_v2_v3::BoundSwap> {
        match &self.plan {
            StandaloneSwapOrder::ExactIn(plan) => mixed_v2_v3::bind_exact_in(plan, pools, &self.executor),
            StandaloneSwapOrder::ExactOut(plan) => mixed_v2_v3::bind_exact_out(plan, pools, &self.executor),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerV3 {
    pub plan: StandaloneSwapOrder,
    pub executor: v3_swap::Executor,
}
impl WorkerV3 {
    pub fn scope(&self) -> (&Context, &SnapshotRef, &'static str) {
        self.plan.scope()
    }

    pub fn bind(&self, pools: &[Pool]) -> Result<v3_swap::BoundSwap> {
        match &self.plan {
            StandaloneSwapOrder::ExactIn(plan) => v3_swap::bind_exact_in(plan, pools, &self.executor),
            StandaloneSwapOrder::ExactOut(plan) => v3_swap::bind_exact_out(plan, pools, &self.executor),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerTrident {
    pub plan: StandaloneSwapOrder,
    pub executor: xone_execution_plan::trident::Executor,
}
impl WorkerTrident {
    fn plan(&self) -> evm_fixture::TridentPlan<'_> {
        match &self.plan {
            StandaloneSwapOrder::ExactIn(plan) => evm_fixture::TridentPlan::ExactIn(plan),
            StandaloneSwapOrder::ExactOut(plan) => evm_fixture::TridentPlan::ExactOut(plan),
        }
    }

    pub fn bind(&self, pools: &[Pool]) -> Result<xone_execution_plan::trident::BoundTridentSwap> {
        use xone_execution_plan::trident;
        match &self.plan {
            StandaloneSwapOrder::ExactIn(plan) => {
                trident::bind_exact_in(plan, pools, &self.executor)
            }
            StandaloneSwapOrder::ExactOut(plan) => {
                trident::bind_exact_out(plan, pools, &self.executor)
            }
        }
    }
}
impl WorkerSingleton {
    fn executor(&self) -> v4_single::Executor<'_> {
        v4_single::Executor {
            address: &self.executor,
            code_sha256: &self.executor_code_sha256,
            infinity_vault: self
                .infinity_vault
                .as_ref()
                .map(|(address, digest)| (address.as_str(), digest.as_str())),
        }
    }
    fn plan(&self) -> evm_fixture::SingletonPlan<'_> {
        match &self.plan {
            SingletonOrder::ExactIn(plan) => evm_fixture::SingletonPlan::ExactIn(plan),
            SingletonOrder::ExactOut(plan) => evm_fixture::SingletonPlan::ExactOut(plan),
        }
    }
    pub fn bind(&self, pools: &[Pool]) -> Result<v4_single::BoundV4Swap> {
        self.plan().bind(pools, self.executor())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerSplit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrap_sequence: Option<evm_fixture::WrapSequence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_sequence: Option<evm_fixture::ApprovalSequence>,
    pub bound: xone_execution_plan::ordered_v2::BoundSplit,
    pub expected_executor: xone_execution_plan::ordered_v2::SplitExecutor,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerResponse {
    pub protocol: String,
    pub worker_binary_sha256: String,
    pub outcome: Option<SimulationOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prepared: Option<PreparedSimulation>,
    pub error: Option<SimulationError>,
}
pub fn executable_sha256(path: &std::path::Path) -> Result<String> {
    let mut file =
        std::fs::File::open(path).map_err(|_| err("SIMULATION_WORKER_IDENTITY_UNAVAILABLE"))?;
    let mut hash = digest::Context::new(&digest::SHA256);
    let mut buffer = [0u8; 65536];
    loop {
        let size = file
            .read(&mut buffer)
            .map_err(|_| err("SIMULATION_WORKER_IDENTITY_UNAVAILABLE"))?;
        if size == 0 {
            break;
        }
        hash.update(&buffer[..size]);
    }
    Ok(hex::encode(hash.finish()))
}
pub fn run_stdio() -> Result<()> {
    let mut input = Vec::new();
    std::io::stdin()
        .take(MAX_WORKER_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut input)
        .map_err(|_| err("SIMULATION_WORKER_INPUT"))?;
    if input.len() > MAX_WORKER_INPUT_BYTES {
        return Err(err("SIMULATION_WORKER_INPUT_LIMIT"));
    }
    let request: WorkerRequest =
        serde_json::from_slice(&input).map_err(|_| err("SIMULATION_WORKER_INPUT"))?;
    if request.protocol != WORKER_PROTOCOL
        || !(1..=60000).contains(&request.timeout_ms)
        || request.fixture.state_anchor.genesis_hash != request.expected_genesis_hash
    {
        return Err(err("SIMULATION_WORKER_BINDING"));
    }
    let path =
        std::env::current_exe().map_err(|_| err("SIMULATION_WORKER_IDENTITY_UNAVAILABLE"))?;
    let quote = request.prepared.is_none()
        && request.op_user.is_none()
        && request.pancake_v3.is_none()
        && request
            .singleton
            .as_ref()
            .is_none_or(|s| s.signed_transaction.is_none());
    let (identity, result) = with_worker_identity(&path, quote, || execute(&request))?;
    let (outcome, prepared, error) = match result {
        Ok(Completed::Plain(value)) => (Some(value), None, None),
        Ok(Completed::Prepared(value)) => (None, Some(value), None),
        Err(error) => (None, None, Some(error)),
    };
    let response = WorkerResponse {
        protocol: WORKER_PROTOCOL.into(),
        worker_binary_sha256: identity,
        outcome,
        prepared,
        error,
    };
    let output = serde_json::to_vec(&response).map_err(|_| err("SIMULATION_WORKER_OUTPUT"))?;
    if output.len() > MAX_WORKER_OUTPUT_BYTES {
        return Err(err("SIMULATION_WORKER_OUTPUT_LIMIT"));
    }
    std::io::stdout()
        .write_all(&output)
        .map_err(|_| err("SIMULATION_WORKER_OUTPUT"))?;
    Ok(())
}

fn with_worker_identity<T>(
    path: &std::path::Path,
    overlap: bool,
    simulate: impl FnOnce() -> Result<T>,
) -> Result<(String, T)> {
    // The parent verifies the file before spawn. The child must also hash it
    // independently and join before returning even a simulation error.
    std::thread::scope(|scope| {
        if overlap {
            // Leave room for the 64 KiB read buffer without inheriting the
            // simulation's potentially much larger RUST_MIN_STACK.
            if let Ok(reader) = std::thread::Builder::new()
                .stack_size(512 * 1024)
                .spawn_scoped(scope, || executable_sha256(path))
            {
                let result = simulate();
                let identity = reader
                    .join()
                    .map_err(|_| err("SIMULATION_WORKER_IDENTITY_UNAVAILABLE"))??;
                return Ok((identity, result?));
            }
        }
        // Keep the serial path when a helper thread cannot be created.
        Ok((executable_sha256(path)?, simulate()?))
    })
}

enum Completed {
    Plain(SimulationOutcome),
    Prepared(PreparedSimulation),
}

fn execute(request: &WorkerRequest) -> Result<evm_fixture::Result<Completed>> {
    let control = ExecutionControl {
        cancellation: Arc::default(),
        deadline: Some(Instant::now() + Duration::from_millis(request.timeout_ms)),
        progress: None,
    };
    let mixed = request.check_mixed_binding()?;
    let v3 = request.check_v3_binding()?;
    let shared = request.shared_source()?;
    let op_context = if let Some(op) = &request.op_user {
        if request.prepared.is_some() || request.pancake_v3.is_some() {
            return Err(err("SIMULATION_WORKER_OP_BINDING"));
        }
        let caller = match (&request.bound, &request.exact_out_bound, &mixed, &v3, request.op_split()?, &shared) {
            (Some(bound), None, None, None, None, None) => &bound.transaction.from,
            (None, Some(bound), None, None, None, None) => &bound.transaction.from,
            (None, None, Some((_, bound)), None, None, None) => &bound.transaction.from,
            (None, None, None, Some((_, bound)), None, None) => &bound.transaction.from,
            (None, None, None, None, Some(split), None) => &split.bound.transaction.from,
            (None, None, None, None, None, Some(shared)) => &shared.view().transaction.from,
            _ => return Err(err("SIMULATION_WORKER_OP_BINDING")),
        };
        let authenticated = op.authenticated_context(&request.fixture, caller, &request.budget)?;
        if xone_domain::hash(&request.transaction_context)?
            != xone_domain::hash(
                &evm_fixture::op_context(&authenticated)
                    .map_err(|_| err("SIMULATION_WORKER_OP_BINDING"))?,
            )?
        {
            return Err(err("SIMULATION_WORKER_OP_BINDING"));
        }
        Some(authenticated)
    } else {
        None
    };
    let result = if request.pancake_v3.is_some() {
        request.simulate_prepared_pancake_v3(control)?.map(Completed::Prepared)
    } else if let Some((mixed, bound)) = mixed {
        let (context, snapshot, _) = mixed.plan.scope();
        evm_fixture::simulate_concentrated_swap(
            evm_fixture::ConcentratedSwap::Mixed(&bound),
            context,
            snapshot,
            &request.pools,
            &request.fixture,
            &request.transaction_context,
            &request.budget,
            control,
            op_context.as_ref(),
        ).map(Completed::Plain)
    } else if let Some((v3, bound)) = v3 {
        let (context, snapshot, _) = v3.scope();
        evm_fixture::simulate_concentrated_swap(
            evm_fixture::ConcentratedSwap::V3(&bound),
            context,
            snapshot,
            &request.pools,
            &request.fixture,
            &request.transaction_context,
            &request.budget,
            control,
            op_context.as_ref(),
        ).map(Completed::Plain)
    } else if let Some(trident) = &request.trident {
        if request.singleton.is_some()
            || request.direct_wrap.is_some()
            || request.split.is_some()
            || request.bound.is_some()
            || request.exact_out_bound.is_some()
            || request.prepared.is_some()
            || request.op_user.is_some()
            || request.shared_dag.is_some()
            || request.shared_prefix.is_some()
            || request.shared_suffix.is_some()
            || !request
                .allowed_targets
                .contains(&trident.executor.contract.address)
        {
            return Err(err("SIMULATION_WORKER_BINDING"));
        }
        evm_fixture::simulate_trident(
            trident.plan(),
            &request.pools,
            &trident.executor,
            &request.fixture,
            &request.transaction_context,
            &request.budget,
            control,
        )
        .map(Completed::Plain)
    } else if let Some(shared) = shared {
        evm_fixture::simulate_execution(
            shared,
            &request.pools,
            &request.allowed_targets,
            &request.fixture,
            &request.transaction_context,
            &request.budget,
            control,
            None,
            op_context.as_ref(),
        )
        .map(Completed::Plain)
    } else if let Some(singleton) = &request.singleton {
        if request.direct_wrap.is_some()
            || request.split.is_some()
            || request.bound.is_some()
            || request.exact_out_bound.is_some()
            || request.prepared.is_some()
            || request.op_user.is_some()
            || !request.allowed_targets.contains(&singleton.executor)
        {
            return Err(err("SIMULATION_WORKER_BINDING"));
        }
        evm_fixture::simulate_singleton_transaction(
            singleton.plan(),
            &request.pools,
            singleton.executor(),
            &singleton.token_digests,
            &request.fixture,
            &request.transaction_context,
            &request.budget,
            control,
            singleton.signed_transaction.as_ref(),
        )
        .map(Completed::Plain)
    } else if let Some(wrap) = &request.direct_wrap {
        if request.prepared.is_some() || request.split.is_some() || op_context.is_some() {
            return Err(err("SIMULATION_WORKER_BINDING"));
        }
        evm_fixture::simulate_wrapped_direct(request, wrap, control).map(Completed::Plain)
    } else if let Some(split) = &request.split {
        if request.bound.is_some()
            || request.exact_out_bound.is_some()
            || request.prepared.is_some()
        {
            return Err(err("SIMULATION_WORKER_BINDING"));
        }
        match op_context.as_ref() {
            Some(op) => evm_fixture::simulate_bound_op_user_split(
                &split.bound,
                &split.expected_executor,
                &request.pools,
                &request.allowed_targets,
                &request.fixture,
                op,
                &request.budget,
                control,
            ),
            None => evm_fixture::simulate_bound_split(
                &split.bound,
                &split.expected_executor,
                split.approval_sequence.as_ref(),
                split.wrap_sequence.as_ref(),
                &request.pools,
                &request.allowed_targets,
                &request.fixture,
                &request.transaction_context,
                &request.budget,
                control,
            ),
        }
        .map(Completed::Plain)
    } else {
        match (
            &request.bound,
            &request.exact_out_bound,
            &request.prepared,
            &op_context,
        ) {
            (Some(bound), None, None, Some(op)) => evm_fixture::simulate_bound_op_user(
                bound,
                &request.pools,
                &request.allowed_targets,
                &request.fixture,
                op,
                &request.budget,
                control,
            )
            .map(Completed::Plain),
            (None, Some(bound), None, Some(op)) => evm_fixture::simulate_bound_op_user_exact_out(
                bound,
                &request.pools,
                &request.allowed_targets,
                &request.fixture,
                op,
                &request.budget,
                control,
            )
            .map(Completed::Plain),
            (Some(bound), None, None, None) => evm_fixture::simulate_bound(
                bound,
                &request.pools,
                &request.allowed_targets,
                &request.fixture,
                &request.transaction_context,
                &request.budget,
                control,
            )
            .map(Completed::Plain),
            (None, Some(bound), None, None) => evm_fixture::simulate_bound_exact_out(
                bound,
                &request.pools,
                &request.allowed_targets,
                &request.fixture,
                &request.transaction_context,
                &request.budget,
                control,
            )
            .map(Completed::Plain),
            (Some(bound), None, Some(prepared), None) => {
                if xone_domain::hash(&request.transaction_context)?
                    != xone_domain::hash(&prepared.transaction_context())?
                {
                    return Err(err("SIMULATION_WORKER_BINDING"));
                }
                let component: Preparation = serde_json::from_value(prepared.component.clone())
                    .map_err(|_| err("SIMULATION_WORKER_BINDING"))?;
                simulate_prepared(
                    PreparedExecution {
                        bound,
                        pools: &request.pools,
                        allowed_targets: &request.allowed_targets,
                        funding: &prepared.funding,
                        fees: &prepared.fees,
                        preparation: &component,
                    },
                    &request.fixture,
                    &request.budget,
                    control,
                )
                .map(Completed::Prepared)
            }
            (None, Some(bound), Some(prepared), None) => {
                if xone_domain::hash(&request.transaction_context)?
                    != xone_domain::hash(&prepared.transaction_context())?
                {
                    return Err(err("SIMULATION_WORKER_BINDING"));
                }
                let component: ExactOutPreparation =
                    serde_json::from_value(prepared.component.clone())
                        .map_err(|_| err("SIMULATION_WORKER_BINDING"))?;
                simulate_prepared_exact_out(
                    PreparedExactOutExecution {
                        bound,
                        pools: &request.pools,
                        allowed_targets: &request.allowed_targets,
                        funding: &prepared.funding,
                        fees: &prepared.fees,
                        preparation: &component,
                    },
                    &request.fixture,
                    &request.budget,
                    control,
                )
                .map(Completed::Prepared)
            }
            _ => return Err(err("SIMULATION_WORKER_BINDING")),
        }
    };
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::{executable_sha256, with_worker_identity};
    use sha2::{Digest, Sha256};

    #[test]
    fn worker_identity_precedes_results_and_errors_in_both_modes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker");
        for overlap in [false, true] {
            let bytes = [u8::from(overlap); 4096];
            std::fs::write(&path, bytes).unwrap();
            let (identity, value) = with_worker_identity(&path, overlap, || Ok(42)).unwrap();
            assert_eq!(identity, hex::encode(Sha256::digest(bytes)));
            assert_eq!(value, 42);
            let failure = || Err::<(), _>(xone_domain::err("SIMULATION_WORKER_BINDING"));
            assert_eq!(
                with_worker_identity(&path, overlap, failure).unwrap_err().0,
                "SIMULATION_WORKER_BINDING"
            );
            std::fs::remove_file(&path).unwrap();
            assert_eq!(
                with_worker_identity(&path, overlap, failure).unwrap_err().0,
                "SIMULATION_WORKER_IDENTITY_UNAVAILABLE"
            );
            assert_eq!(
                with_worker_identity(&path, overlap, || Ok(42))
                    .unwrap_err()
                    .0,
                "SIMULATION_WORKER_IDENTITY_UNAVAILABLE"
            );
        }
    }

    #[test]
    fn executable_sha256_reads_every_byte_on_each_call() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker");
        let mut bytes: Vec<u8> = (0..131_073).map(|i| (i % 251) as u8).collect();
        let check = |data: &[u8]| {
            std::fs::write(&path, data).unwrap();
            assert_eq!(
                executable_sha256(&path).unwrap(),
                hex::encode(Sha256::digest(data))
            );
        };
        for size in [0, 1, 64, 65_535, 65_536, 65_537, bytes.len()] {
            check(&bytes[..size]);
        }
        bytes[65_536] ^= 1;
        check(&bytes);
        std::fs::remove_file(&path).unwrap();
        for unavailable in [path.as_path(), dir.path()] {
            assert_eq!(
                executable_sha256(unavailable).unwrap_err().0,
                "SIMULATION_WORKER_IDENTITY_UNAVAILABLE"
            );
        }
    }
}
