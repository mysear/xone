//! Configured local-state diagnostics, isolated in a one-request worker process.
use crate::exact_out::ExactOutCached;
use crate::{Cached, CancelOnDrop};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{OwnedSemaphorePermit, Semaphore},
};
use xone_config::ConfigSnapshot;
use xone_domain::{err, hash, Amount, Result};
#[cfg(test)]
use xone_execution_plan::ExecutorIdentity;
use xone_execution_plan::{
    pancake_v3,
    ordered_v2::{self, SplitPlan},
    BoundEvmExactOutExecution, BoundEvmExecution, Transaction,
};
use xone_simulation::{
    evm_fixture::{
        restricted_v3_version, FixtureState, NativeFeeMeasurements, SimulationBudget,
        TransactionContext, ARBITRUM_V3_SIMULATOR_VERSION, AVALANCHE_V3_SIMULATOR_VERSION,
        MIXED_V2_V3_SIMULATOR_VERSION, PANCAKE_V3_SIMULATOR_VERSION, POLYGON_V3_SIMULATOR_VERSION,
        SINGLETON_SIMULATOR_VERSION, TRIDENT_SIMULATOR_VERSION, V3_SWAP_SIMULATOR_VERSION,
    },
    revm_backend::StateImage,
    worker::{
        executable_sha256, LocalSimulationBundle, SignedEvmTransaction, SingletonOrder,
        WorkerMixed, WorkerOpUser, WorkerPancakeV3, WorkerPreparation, WorkerRequest, WorkerResponse, WorkerSharedDag,
        WorkerSharedPrefix, WorkerSharedSuffix, WorkerSingleton, WorkerSplit, WorkerTrident, WorkerV3,
        MAX_WORKER_INPUT_BYTES, MAX_WORKER_OUTPUT_BYTES, WORKER_PROTOCOL,
    },
    worker_op::OpReceiptCommitment,
};

#[cfg(test)]
mod arbitrum_busy;
#[cfg(test)]
mod arbitrum_fixture;

pub(crate) enum SharedCandidate {
    Dag(String),
    Prefix(String),
    Suffix(String),
}

impl SharedCandidate {
    pub(super) fn from_hashes(
        suffix: Option<String>,
        prefix: Option<String>,
        dag: Option<String>,
    ) -> Option<Self> {
        suffix.map(Self::Suffix)
            .or_else(|| prefix.map(Self::Prefix))
            .or_else(|| dag.map(Self::Dag))
    }

    pub(crate) fn from_execution_selection(choice: &Value) -> Result<Self> {
        let invalid = || err("EXECUTION_SELECTION_HASH_MISMATCH");
        let hash = choice["candidateHash"]
            .as_str()
            .filter(|hash| super::valid_candidate_hash(hash))
            .ok_or_else(invalid)?
            .to_owned();
        match choice["kind"].as_str() {
            Some("SHARED_DAG") => Ok(Self::Dag(hash)),
            Some("SHARED_PREFIX") => Ok(Self::Prefix(hash)),
            Some("SHARED_SUFFIX") => Ok(Self::Suffix(hash)),
            _ => Err(invalid()),
        }
    }

    pub(crate) fn quality_field(&self) -> &'static str {
        match self {
            Self::Dag(_) => "sharedDag",
            Self::Prefix(_) => "sharedPrefix",
            Self::Suffix(_) => "sharedSuffix",
        }
    }

    pub(crate) fn response_field(&self) -> &'static str {
        match self {
            Self::Dag(_) => "sharedDagCandidateHash",
            Self::Prefix(_) => "sharedPrefixCandidateHash",
            Self::Suffix(_) => "sharedSuffixCandidateHash",
        }
    }

    pub(crate) fn hash(&self) -> &str {
        match self {
            Self::Dag(hash) | Self::Prefix(hash) | Self::Suffix(hash) => hash,
        }
    }
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(crate) struct SignedOpRequest {
    pub transaction_hash: String,
    pub signed_wire: String,
}

const MAX_STDERR: usize = 64 * 1024;

#[derive(Debug)]
pub(crate) struct Failure {
    pub code: String,
    pub phase: String,
    pub usage: Option<Value>,
}
impl Failure {
    pub(crate) fn new(code: &str, phase: &str) -> Self {
        Self {
            code: code.into(),
            phase: phase.into(),
            usage: None,
        }
    }
}

#[derive(Clone)]
pub(crate) enum Selection {
    ExactIn(Cached),
    ExactOut(ExactOutCached),
}
enum DirectBinding {
    ExactIn(BoundEvmExecution),
    ExactOut(BoundEvmExactOutExecution),
}
impl DirectBinding {
    fn transaction(&self) -> (&Transaction, &str) {
        match self {
            Self::ExactIn(bound) => (&bound.transaction, &bound.binding_hash),
            Self::ExactOut(bound) => (&bound.transaction, &bound.binding_hash),
        }
    }
}
impl From<Cached> for Selection {
    fn from(c: Cached) -> Self {
        Self::ExactIn(c)
    }
}
impl From<ExactOutCached> for Selection {
    fn from(c: ExactOutCached) -> Self {
        Self::ExactOut(c)
    }
}
impl Selection {
    pub(super) fn uses_uniswap_v3(&self) -> bool {
        self.paths().iter().flat_map(|edges| edges.iter())
            .any(|edge| edge.protocol == xone_execution_plan::v3_swap::PROFILE)
    }

    fn paths(&self) -> Vec<&[xone_routing::Edge]> {
        match self {
            Self::ExactIn(c) => c.plan.allocation.routes.iter().map(|route| route.path.edges.as_slice()).collect(),
            Self::ExactOut(c) => c.plan.allocation.routes.iter().map(|route| route.edges.as_slice()).collect(),
        }
    }

    fn standalone_order(&self) -> SingletonOrder {
        match self {
            Self::ExactIn(c) => SingletonOrder::ExactIn(Box::new(c.plan.clone())),
            Self::ExactOut(c) => SingletonOrder::ExactOut(Box::new(c.plan.clone())),
        }
    }

    pub(crate) fn is_trident(&self) -> bool {
        let first = match self {
            Self::ExactIn(c) => c
                .plan
                .allocation
                .routes
                .first()
                .and_then(|route| route.path.edges.first()),
            Self::ExactOut(c) => c
                .plan
                .allocation
                .routes
                .first()
                .and_then(|route| route.edges.first()),
        };
        first.is_some_and(|edge| edge.protocol == xone_domain::trident::PROFILE)
    }
    pub(crate) fn response(&self) -> &Value {
        match self {
            Self::ExactIn(c) => &c.response,
            Self::ExactOut(c) => &c.response,
        }
    }
    pub(crate) fn quote_verification_evidence(&self) -> Option<&Value> {
        match self {
            Self::ExactIn(c) => c.quote_verification_evidence.as_ref(),
            Self::ExactOut(c) => c.quote_verification_evidence.as_ref(),
        }
    }
    pub(crate) fn view(&self) -> &Arc<crate::QuoteView> {
        match self {
            Self::ExactIn(c) => &c.view,
            Self::ExactOut(c) => &c.view,
        }
    }
    pub(crate) fn expires(&self) -> u64 {
        match self {
            Self::ExactIn(c) => c.expires,
            Self::ExactOut(c) => c.expires,
        }
    }
    pub(super) fn plan_hash(&self) -> &str {
        match self {
            Self::ExactIn(c) => &c.plan.plan_hash,
            Self::ExactOut(c) => &c.plan.plan_hash,
        }
    }

    fn snapshot(&self) -> &xone_domain::SnapshotRef {
        match self {
            Self::ExactIn(c) => &c.plan.snapshot,
            Self::ExactOut(c) => &c.plan.snapshot,
        }
    }
    pub(crate) fn prepared(&self) -> Option<&crate::evm_preparation::Prepared> {
        match self {
            Self::ExactIn(c) => c.evm_preparation.as_ref(),
            Self::ExactOut(c) => c.evm_preparation.as_ref(),
        }
    }
    pub(crate) fn context(&self) -> &xone_execution_plan::Context {
        match self {
            Self::ExactIn(c) => &c.plan.context,
            Self::ExactOut(c) => &c.plan.context,
        }
    }

    fn shared_basis(
        &self, field: &str, candidate_hash: &str, mismatch: &str,
    ) -> Result<(SplitPlan, xone_optimizer::shared_v2::SharedFlowQuote)> {
        let evidence = super::shared_candidates::find_evidence(
            &self.response()["quality"], field, candidate_hash,
        ).ok_or_else(|| err(mismatch))?;
        let candidate = serde_json::from_value(evidence["candidate"].clone())
            .map_err(|_| err(mismatch))?;
        match self {
            Self::ExactIn(cached) => {
                let basis = cached.shared_basis.get(candidate_hash).map(Arc::as_ref).unwrap_or(&cached.plan);
                if evidence["basisPlanHash"] != basis.plan_hash
                    || basis.context != cached.plan.context
                    || basis.snapshot != cached.plan.snapshot
                    || basis.economic_policy_hash != cached.plan.economic_policy_hash
                    || basis.allocation.sell_amount != cached.plan.allocation.sell_amount
                {
                    return Err(err(mismatch));
                }
                Ok((SplitPlan::ExactIn(basis.clone()), candidate))
            }
            Self::ExactOut(cached) => {
                let basis = cached.shared_basis.get(candidate_hash).map(Arc::as_ref).unwrap_or(&cached.plan);
                if evidence["basisPlanHash"] != basis.plan_hash
                    || basis.context != cached.plan.context
                    || basis.snapshot != cached.plan.snapshot
                    || basis.economic_policy_hash != cached.plan.economic_policy_hash
                    || basis.allocation.input_budget != cached.plan.allocation.input_budget
                    || basis.allocation.target_output != cached.plan.allocation.target_output
                {
                    return Err(err(mismatch));
                }
                Ok((SplitPlan::ExactOut(basis.clone()), candidate))
            }
        }
    }
}
fn trident_order(config: &ConfigSnapshot, cached: &Selection) -> Result<Option<WorkerTrident>> {
    let edges = match cached {
        Selection::ExactIn(quote) => {
            let [route] = quote.plan.allocation.routes.as_slice() else {
                return Ok(None);
            };
            &route.path.edges
        }
        Selection::ExactOut(quote) => {
            let [route] = quote.plan.allocation.routes.as_slice() else {
                return Ok(None);
            };
            &route.edges
        }
    };
    let Some(first) = edges
        .first()
        .filter(|edge| edge.protocol == xone_domain::trident::PROFILE)
    else {
        return Ok(None);
    };
    let executor = cached
        .view()
        .pools
        .iter()
        .find(|pool| pool.pool_id == first.pool_id)
        .and_then(|pool| crate::trident_execution::executor(&config.config.api, pool))
        .filter(|executor| {
            config
                .config
                .simulation
                .evm_allowed_targets(&cached.context().chain_key)
                .contains(&executor.contract.address)
        })
        .ok_or_else(|| err("EXECUTION_TARGET_NOT_ALLOWED"))?;
    let plan = match cached {
        Selection::ExactIn(quote) => SingletonOrder::ExactIn(Box::new(quote.plan.clone())),
        Selection::ExactOut(quote) => SingletonOrder::ExactOut(Box::new(quote.plan.clone())),
    };
    Ok(Some(WorkerTrident {
        plan,
        executor: executor.clone(),
    }))
}

fn singleton_order(config: &ConfigSnapshot, cached: &Selection) -> Result<WorkerSingleton> {
    let unsupported = || err("EXECUTION_ADAPTER_UNSUPPORTED");
    let (pool_id, plan) = match cached {
        Selection::ExactIn(c) => {
            let [route] = c.plan.allocation.routes.as_slice() else {
                return Err(unsupported());
            };
            let [edge] = route.path.edges.as_slice() else {
                return Err(unsupported());
            };
            (
                &edge.pool_id,
                SingletonOrder::ExactIn(Box::new(c.plan.clone())),
            )
        }
        Selection::ExactOut(c) => {
            let [route] = c.plan.allocation.routes.as_slice() else {
                return Err(unsupported());
            };
            let [edge] = route.edges.as_slice() else {
                return Err(unsupported());
            };
            (
                &edge.pool_id,
                SingletonOrder::ExactOut(Box::new(c.plan.clone())),
            )
        }
    };
    let pool = cached
        .view()
        .pools
        .iter()
        .find(|pool| pool.pool_id == *pool_id)
        .ok_or_else(unsupported)?;
    let (executor, token_digests) =
        crate::v4_execution::configuration(&config.config.api, pool).ok_or_else(unsupported)?;
    if !config
        .config
        .simulation
        .evm_allowed_targets(&cached.context().chain_key)
        .iter()
        .any(|target| target == executor.address)
    {
        return Err(err("EXECUTION_TARGET_NOT_ALLOWED"));
    }
    Ok(WorkerSingleton {
        signed_transaction: None,
        plan,
        executor: executor.address.into(),
        executor_code_sha256: executor.code_sha256.into(),
        infinity_vault: executor
            .infinity_vault
            .map(|(address, digest)| (address.into(), digest.into())),
        token_digests: [&pool.token0, &pool.token1]
            .into_iter()
            .filter_map(|token| {
                token_digests
                    .get(token)
                    .map(|digest| (token.clone(), digest.clone()))
            })
            .collect(),
    })
}
#[derive(Clone)]
pub(crate) struct LocalSimulation {
    wrap_source: Option<Arc<crate::wrapped_funding::Source>>,
    bundle: Arc<LocalSimulationBundle>,
    valuation: Option<Arc<crate::transaction_economics::ValuationState>>,
    valuation_store: Option<Arc<crate::transaction_economics::ValuationStore>>,
    prices_pinned: bool,
    // Retained immutable validation image; each child creates its own overlay.
    _image: Arc<StateImage>,
    pub bundle_sha256: String,
    pub worker_sha256: String,
    worker_path: PathBuf,
    budget: SimulationBudget,
    pub permits: Arc<Semaphore>,
    #[cfg(test)]
    test_launch: Option<TestLaunch>,
}

#[derive(Default)]
pub(crate) struct ConfiguredSimulations {
    pub legacy: Option<Arc<LocalSimulation>>,
    pub by_chain: BTreeMap<String, Arc<LocalSimulation>>,
    pub pancake_rpc: Option<PancakeRpc>,
}

/// This backend has no block state until both headers and all proofs pass.
/// Every request shares the same worker identity and concurrency limit.
#[derive(Clone)]
pub(crate) struct PancakeRpc {
    worker_path: PathBuf,
    worker_sha256: String,
    permits: Arc<Semaphore>,
}

impl PancakeRpc {
    #[cfg(test)]
    pub(crate) fn set_test_worker(&mut self, path: PathBuf) {
        self.worker_sha256 = executable_sha256(&path).unwrap();
        self.worker_path = path;
    }

    pub(super) fn materialize(
        &self,
        config: &ConfigSnapshot,
        fixture: FixtureState,
        transaction_context: TransactionContext,
    ) -> Result<Arc<LocalSimulation>> {
        let bundle = LocalSimulationBundle {
            schema_version: 1,
            fixture,
            transaction_context,
            executor: Some(pancake_v3::executor()),
            wrap_replay: None,
            approval_replay: None,
            split_executor: None,
            shared_suffix_executor: None,
            shared_prefix_executor: None,
            shared_dag_executor: None,
            op_attributes_calldata: None,
            v3_executor: None,
            mixed_executor: None,
        };
        LocalSimulation::from_bundle(
            config,
            bundle,
            Some(pancake_v3::CHAIN),
            &self.worker_path,
            &self.worker_sha256,
            self.permits.clone(),
        )
    }
}

// These small values are taken from the exact request serialized to child stdin.
// Keeping them together also makes the reported fee context unambiguous.
struct ExecutionCommitment {
    standalone: Option<StandaloneCommitment>,
    wrap: Option<crate::wrapped_funding::Commitment>,
    op: Option<OpReceiptCommitment>,
    binding_hash: String,
    quote_kind: &'static str,
    expected_preparation: Option<(String, Option<String>)>,
    transaction: Transaction,
    transaction_context: TransactionContext,
    execution_base_fee: Amount,
    execution_coinbase: String,
    caller_native_before: Option<Amount>,
    coinbase_native_before: Option<Amount>,
    executor: Value,
    approval: Option<crate::evm_approval::Requirement>,
    approval_sequence: Option<crate::approval_sequence::Commitment>,
    split_receipt: Option<Value>,
    split_executor: Option<ordered_v2::SplitExecutor>,
}

impl ExecutionCommitment {
    // Prepared and signed replays have their own fee context. Never issue
    // NodeInterface requests or change the scope of those local receipts.
    fn estimate_arbitrum_fee(&self) -> bool {
        self.transaction.chain_key == "evm:42161"
            && self.expected_preparation.is_none()
            && self.op.is_none()
            && self.standalone.as_ref().is_none_or(|s| s.signed_transaction_hash.is_none())
    }
}

struct StandaloneCommitment {
    simulator_version: &'static str,
    context: xone_execution_plan::Context,
    fixture_hash: String,
    budget: SimulationBudget,
    signed_transaction_hash: Option<String>,
    route_limits: Option<Value>,
}
impl StandaloneCommitment {
    fn allowance_phase(&self) -> Option<&'static str> {
        match self.simulator_version {
            V3_SWAP_SIMULATOR_VERSION
            | ARBITRUM_V3_SIMULATOR_VERSION
            | POLYGON_V3_SIMULATOR_VERSION
            | AVALANCHE_V3_SIMULATOR_VERSION => Some("v3_caller_allowance_before"),
            MIXED_V2_V3_SIMULATOR_VERSION => Some("mixed_caller_allowance_before"),
            PANCAKE_V3_SIMULATOR_VERSION => Some("pancake_caller_allowance_before"),
            _ => None,
        }
    }
}
struct PreparedExecution {
    input: Vec<u8>,
    commitment: ExecutionCommitment,
}
impl PreparedExecution {
    #[cfg(test)]
    fn from_request(request: WorkerRequest) -> std::result::Result<Self, Failure> {
        Self::from_source(request, None)
    }
    fn from_source(
        request: WorkerRequest,
        source: Option<&crate::wrapped_funding::Source>,
    ) -> std::result::Result<Self, Failure> {
        let op = request
            .op_user
            .as_ref()
            .map(|_| OpReceiptCommitment::from_request(&request))
            .transpose()
            .map_err(|_| Failure::new("SIMULATION_WORKER_OP_BINDING", "op_authentication"))?;
        let mut output = LimitedWriter(Vec::new());
        serde_json::to_writer(&mut output, &request)
            .map_err(|_| Failure::new("SIMULATION_WORKER_INPUT_LIMIT", "serialize"))?;
        let expected_preparation = if let Some(p) = &request.prepared {
            let component = if request.exact_out_bound.is_some() {
                &p.component["preparation"]
            } else {
                &p.component
            };
            let inner = component["preparation_hash"]
                .as_str()
                .ok_or_else(|| Failure::new("SIMULATION_WORKER_BINDING", "prepare"))?
                .to_owned();
            let outer = if request.exact_out_bound.is_some() {
                Some(
                    p.component["exact_out_preparation_hash"]
                        .as_str()
                        .ok_or_else(|| Failure::new("SIMULATION_WORKER_BINDING", "prepare"))?
                        .to_owned(),
                )
            } else {
                None
            };
            Some((inner, outer))
        } else {
            None
        };
        let approval_sequence = crate::approval_sequence::Commitment::new(&request)
            .map_err(|e| Failure::new(&e.0, "approval_binding"))?;
        let wrap_seq = request
            .direct_wrap
            .as_ref()
            .or_else(|| request.split.as_ref()?.wrap_sequence.as_ref());
        let wrap = crate::wrapped_funding::bind(source, &request, wrap_seq)
            .map_err(|e| Failure::new(&e.0, "wrap_binding"))?;
        let swap_env = wrap_seq
            .map(|s| &s.swap_environment)
            .or_else(|| {
                request
                    .split
                    .as_ref()?
                    .approval_sequence
                    .as_ref()
                    .map(|s| &s.swap_environment)
            })
            .unwrap_or(&request.fixture.execution_environment)
            .clone();
        let atomic_v2 = request.fixture.execution_environment.atomic_v2_simulator_version().filter(|_| {
            request.singleton.is_none()
                && request.op_user.is_none()
                && wrap_seq.is_none()
                && request.split.as_ref().is_none_or(|split| split.approval_sequence.is_none())
        });
        let template_bound = if let Some(shared) = &request.shared_dag {
            Some(json!(shared.bound))
        } else if let Some(shared) = &request.shared_prefix {
            Some(json!(shared.bound))
        } else if let Some(shared) = &request.shared_suffix {
            Some(json!(shared.bound))
        } else if let Some(s) = &request.split {
            Some(
                if let (Some(wrap), Some(seq)) = (wrap_seq, &s.approval_sequence) {
                    json!(["ordered-wrap-approval-sequence/1", s.bound, wrap, seq])
                } else if let Some(seq) = wrap_seq {
                    json!(["ordered-wrap-sequence/1", s.bound, seq])
                } else if let Some(seq) = &s.approval_sequence {
                    json!(["ordered-approval-sequence/1", s.bound, seq])
                } else {
                    json!(s.bound)
                },
            )
        } else if atomic_v2.is_some() {
            request
                .bound
                .as_ref()
                .map(|bound| json!(bound))
                .or_else(|| request.exact_out_bound.as_ref().map(|bound| json!(bound)))
        } else {
            wrap_seq.map(|seq| {
                if let Some(b) = &request.bound {
                    json!(["ordered-wrap-sequence/1", b, seq])
                } else {
                    json!(["ordered-wrap-sequence/1", request.exact_out_bound, seq])
                }
            })
        };
        let split_receipt = if let Some(bound) = template_bound {
            let simulator_version = atomic_v2.unwrap_or(xone_simulation::evm_fixture::SIMULATOR_VERSION);
            Some(
                json!({"bound":bound,"source_fixture_hash":hash(&request.fixture).map_err(|_| Failure::new("SIMULATION_WORKER_BINDING","fixture"))?,"transaction_context":request.transaction_context,"limits":request.budget,"simulator_version":simulator_version}),
            )
        } else {
            None
        };
        let mut approval = match (
            &request.bound,
            &request.exact_out_bound,
            &request.split,
            &request.shared_suffix,
            &request.shared_prefix,
            &request.shared_dag,
        ) {
            (Some(b), None, None, None, None, None) => Some((
                &b.plan.context,
                &b.plan.allocation.sell_amount,
                &b.transaction.to,
            )),
            (None, Some(b), None, None, None, None) => Some((
                &b.plan.context,
                &b.plan.allocation.required_input,
                &b.transaction.to,
            )),
            (None, None, Some(s), None, None, None) => {
                let (ctx, input) = match &s.bound.plan {
                    SplitPlan::ExactIn(p) => (&p.context, &p.allocation.sell_amount),
                    SplitPlan::ExactOut(p) => (&p.context, &p.allocation.required_input),
                };
                Some((ctx, input, &s.bound.transaction.to))
            }
            (None, None, None, Some(shared), None, None) => Some((
                shared.bound.context(),
                &shared.bound.sell_amount,
                &shared.bound.transaction.to,
            )),
            (None, None, None, None, Some(shared), None) => Some((
                shared.bound.context(),
                &shared.bound.sell_amount,
                &shared.bound.transaction.to,
            )),
            (None, None, None, None, None, Some(shared)) => Some((
                shared.bound.context(),
                &shared.bound.sell_amount,
                &shared.bound.transaction.to,
            )),
            _ => None,
        }
        .map(|(ctx, input, to)| crate::evm_approval::Requirement {
            token: ctx.sell_token.clone(),
            owner: ctx.caller.clone(),
            spender: to.clone(),
            input: input.clone(),
        });
        let split_executor = request
            .split
            .as_ref()
            .map(|s| s.expected_executor.clone())
            .or_else(|| {
                request
                    .shared_suffix
                    .as_ref()
                    .map(|s| s.expected_executor.clone())
            })
            .or_else(|| {
                request
                    .shared_prefix
                    .as_ref()
                    .map(|s| s.expected_executor.clone())
            })
            .or_else(|| {
                request
                    .shared_dag
                    .as_ref()
                    .map(|s| s.expected_executor.clone())
            });
        let mut standalone_commitment = None;
        let v3 = request.check_v3_binding().map_err(|_| Failure::new("SIMULATION_WORKER_BINDING", "v3_swap"))?;
        let mixed = request.check_mixed_binding().map_err(|_| Failure::new("SIMULATION_WORKER_BINDING", "mixed_swap"))?;
        let pancake = request.check_pancake_binding()
            .map_err(|_| Failure::new("SIMULATION_WORKER_BINDING", "pancake_v3"))?;
        let (binding_hash, transaction, executor, quote_kind) = if let Some((order, bound)) = pancake {
            let (context, _, kind) = order.plan.scope();
            approval = Some(crate::evm_approval::Requirement {
                token: context.sell_token.clone(),
                owner: context.caller.clone(),
                spender: bound.transaction().to.clone(),
                input: bound.required_input().clone(),
            });
            standalone_commitment = Some(StandaloneCommitment {
                simulator_version: PANCAKE_V3_SIMULATOR_VERSION,
                context: context.clone(),
                fixture_hash: hash(&request.fixture).map_err(|_| Failure::new("SIMULATION_WORKER_BINDING", "fixture"))?,
                budget: request.budget.clone(),
                signed_transaction_hash: None,
                route_limits: None,
            });
            (bound.binding_hash().to_owned(), bound.transaction().clone(), json!(bound.executor()), kind)
        } else if let Some((mixed, bound)) = mixed {
            let (context, _, kind) = mixed.plan.scope();
            let input = Amount::checked(bound.legs.iter().map(|leg| &leg.quoted_input.0).sum())
                .map_err(|_| Failure::new("SIMULATION_WORKER_BINDING", "mixed_swap"))?;
            approval = Some(crate::evm_approval::Requirement {
                token: context.sell_token.clone(),
                owner: context.caller.clone(),
                spender: bound.transaction.to.clone(),
                input,
            });
            standalone_commitment = Some(StandaloneCommitment {
                simulator_version: MIXED_V2_V3_SIMULATOR_VERSION,
                context: context.clone(),
                fixture_hash: hash(&request.fixture).map_err(|_| Failure::new("SIMULATION_WORKER_BINDING", "fixture"))?,
                budget: request.budget.clone(),
                signed_transaction_hash: None,
                route_limits: None,
            });
            (bound.binding_hash, bound.transaction, json!(bound.executor), kind)
        } else if let Some((v3, bound)) = v3 {
            let (context, _, kind) = v3.scope();
            approval = Some(crate::evm_approval::Requirement {
                token: context.sell_token.clone(),
                owner: context.caller.clone(),
                spender: bound.transaction.to.clone(),
                input: bound.quoted_input.clone(),
            });
            let route_limits = bound.legs.iter().map(|leg| {
                json!({"maxInput":leg.input_limit,"minOutput":leg.min_output})
            }).collect::<Vec<_>>();
            standalone_commitment = Some(StandaloneCommitment {
                simulator_version: swap_env
                    .restricted_v3_version()
                    .unwrap_or(V3_SWAP_SIMULATOR_VERSION),
                context: context.clone(),
                fixture_hash: hash(&request.fixture).map_err(|_| Failure::new("SIMULATION_WORKER_BINDING", "fixture"))?,
                budget: request.budget.clone(),
                signed_transaction_hash: None,
                route_limits: Some(json!(route_limits)),
            });
            (bound.binding_hash, bound.transaction, json!(bound.executor), kind)
        } else if let Some(trident) =
            &request.trident
        {
            let invalid = || Failure::new("SIMULATION_WORKER_BINDING", "trident");
            if request.singleton.is_some()
                || request.bound.is_some()
                || request.exact_out_bound.is_some()
                || request.split.is_some()
                || request.shared_suffix.is_some()
                || request.shared_prefix.is_some()
                || request.shared_dag.is_some()
                || request.prepared.is_some()
                || request.op_user.is_some()
                || request.direct_wrap.is_some()
                || !request
                    .allowed_targets
                    .contains(&trident.executor.contract.address)
            {
                return Err(invalid());
            }
            let bound = trident.bind(&request.pools).map_err(|_| invalid())?;
            let (context, kind) = match &trident.plan {
                SingletonOrder::ExactIn(plan) => (&plan.context, "EXACT_IN"),
                SingletonOrder::ExactOut(plan) => (&plan.context, "EXACT_OUT"),
            };
            standalone_commitment = Some(StandaloneCommitment {
                simulator_version: TRIDENT_SIMULATOR_VERSION,
                context: context.clone(),
                fixture_hash: hash(&request.fixture).map_err(|_| invalid())?,
                budget: request.budget.clone(),
                signed_transaction_hash: None,
                route_limits: None,
            });
            (
                bound.binding_hash,
                bound.transaction,
                json!(bound.executor),
                kind,
            )
        } else if let Some(singleton) = &request.singleton {
            let invalid = || Failure::new("SIMULATION_WORKER_BINDING", "singleton");
            if request.bound.is_some()
                || request.exact_out_bound.is_some()
                || request.split.is_some()
                || request.shared_suffix.is_some()
                || request.shared_prefix.is_some()
                || request.shared_dag.is_some()
                || request.prepared.is_some()
                || request.op_user.is_some()
                || request.direct_wrap.is_some()
                || !request.allowed_targets.contains(&singleton.executor)
            {
                return Err(invalid());
            }
            let bound = singleton.bind(&request.pools).map_err(|_| invalid())?;
            let (context, kind) = match &singleton.plan {
                SingletonOrder::ExactIn(plan) => (&plan.context, "EXACT_IN"),
                SingletonOrder::ExactOut(plan) => (&plan.context, "EXACT_OUT"),
            };
            standalone_commitment = Some(StandaloneCommitment {
                simulator_version: SINGLETON_SIMULATOR_VERSION,
                context: context.clone(),
                fixture_hash: hash(&request.fixture).map_err(|_| invalid())?,
                budget: request.budget.clone(),
                signed_transaction_hash: singleton
                    .signed_transaction
                    .as_ref()
                    .map(|signed| signed.transaction_hash.clone()),
                route_limits: None,
            });
            let executor = json!({"target":bound.transaction.to,"code_sha256":bound.executor_code_sha256,
                "manager":bound.manager,"manager_code_sha256":bound.manager_code_sha256,"infinity":bound.infinity});
            (bound.binding_hash, bound.transaction, executor, kind)
        } else {
            match (
                request.bound,
                request.exact_out_bound,
                request.split,
                request.shared_suffix,
                request.shared_prefix,
                request.shared_dag,
            ) {
                (Some(b), None, None, None, None, None) => {
                    (b.binding_hash, b.transaction, json!(b.executor), "EXACT_IN")
                }
                (None, Some(b), None, None, None, None) => (
                    b.binding_hash,
                    b.transaction,
                    json!(b.executor),
                    "EXACT_OUT",
                ),
                (None, None, Some(s), None, None, None)
                    if request.prepared.is_none() =>
                {
                    let kind = match s.bound.plan {
                        SplitPlan::ExactIn(_) => "EXACT_IN",
                        SplitPlan::ExactOut(_) => "EXACT_OUT",
                    };
                    (
                        s.bound.binding_hash,
                        s.bound.transaction,
                        json!(s.expected_executor.router),
                        kind,
                    )
                }
                (None, None, None, Some(shared), None, None)
                    if request.prepared.is_none() =>
                {
                    (
                        shared.bound.binding_hash,
                        shared.bound.transaction,
                        json!(shared.expected_executor.router),
                        match &shared.bound.basis_plan {
                            SplitPlan::ExactIn(_) => "EXACT_IN",
                            SplitPlan::ExactOut(_) => "EXACT_OUT",
                        },
                    )
                }
                (None, None, None, None, Some(shared), None)
                    if request.prepared.is_none() =>
                {
                    (
                        shared.bound.binding_hash,
                        shared.bound.transaction,
                        json!(shared.expected_executor.router),
                        match &shared.bound.basis_plan {
                            SplitPlan::ExactIn(_) => "EXACT_IN",
                            SplitPlan::ExactOut(_) => "EXACT_OUT",
                        },
                    )
                }
                (None, None, None, None, None, Some(shared))
                    if request.prepared.is_none() =>
                {
                    (
                        shared.bound.binding_hash,
                        shared.bound.transaction,
                        json!(shared.expected_executor.router),
                        match &shared.bound.basis_plan {
                            SplitPlan::ExactIn(_) => "EXACT_IN",
                            SplitPlan::ExactOut(_) => "EXACT_OUT",
                        },
                    )
                }
                _ => return Err(Failure::new("SIMULATION_WORKER_BINDING", "prepare")),
            }
        };
        let balance = |owner: &str| {
            request
                .fixture
                .accounts
                .iter()
                .find(|a| a.address.eq_ignore_ascii_case(owner))
                .map(|a| {
                    if a.exists {
                        a.balance.clone()
                    } else {
                        Amount::zero()
                    }
                })
        };
        let caller_native_before = balance(&transaction.from);
        let coinbase_native_before = balance(&request.fixture.execution_environment.coinbase);
        Ok(Self {
            input: output.0,
            commitment: ExecutionCommitment {
                op,
                standalone: standalone_commitment,
                binding_hash,
                transaction,
                executor,
                approval,
                approval_sequence,
                wrap,
                split_receipt,
                split_executor,
                quote_kind,
                expected_preparation,
                transaction_context: request.transaction_context,
                execution_base_fee: swap_env.base_fee,
                execution_coinbase: swap_env.coinbase,
                caller_native_before,
                coinbase_native_before,
            },
        })
    }
}

pub(crate) const MAX_FIXTURE_SLOTS: usize = 65_536;

fn worker_digest(path: &Path, pin: Option<&str>) -> Result<(String, Option<std::fs::Metadata>)> {
    let stamp = if pin.is_some() {
        let unavailable = || err("SIMULATION_WORKER_IDENTITY_UNAVAILABLE");
        let metadata = path.symlink_metadata().map_err(|_| unavailable())?;
        if !metadata.is_file() {
            return Err(unavailable());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 == 0 {
                return Err(unavailable());
            }
        }
        Some(metadata)
    } else {
        None
    };
    let digest = executable_sha256(path)?;
    if pin.is_some_and(|expected| digest != expected) {
        return Err(err("SIMULATION_WORKER_IDENTITY"));
    }
    Ok((digest, stamp))
}

fn resolve_worker(mut executable: PathBuf, pin: Option<&str>) -> Result<(PathBuf, String)> {
    if pin.is_some() {
        executable.set_file_name(format!("xone-evm-worker{}", std::env::consts::EXE_SUFFIX));
    }
    let (digest, _) = worker_digest(&executable, pin)?;
    Ok((executable, digest))
}

impl LocalSimulation {
    fn check_worker(
        &self,
        pin: Option<&str>,
    ) -> std::result::Result<Option<std::fs::Metadata>, Failure> {
        let invalid = || Failure::new("SIMULATION_WORKER_IDENTITY", "identity");
        let (digest, stamp) = worker_digest(&self.worker_path, pin).map_err(|_| invalid())?;
        if digest != self.worker_sha256 {
            return Err(invalid());
        }
        Ok(stamp)
    }

    pub(crate) fn with_verified_fixture(
        &self,
        fixture: FixtureState,
        caller: &str,
    ) -> Result<Arc<Self>> {
        self.with_verified_input(fixture, caller, None)
    }

    pub(super) fn with_verified_input(
        &self,
        fixture: FixtureState,
        caller: &str,
        prepared: Option<TransactionContext>,
    ) -> Result<Arc<Self>> {
        let mut bundle = (*self.bundle).clone();
        if let Some(context) = prepared {
            bundle.transaction_context = context;
        }
        bundle.transaction_context.nonce = fixture
            .accounts
            .iter()
            .find(|account| account.address == caller && account.exists)
            .ok_or_else(|| err("SIMULATION_OBSERVATION_UNAVAILABLE"))?
            .nonce;
        bundle.fixture = fixture;
        let image = bundle
            .fixture
            .to_image(&self.budget)
            .map_err(|_| err("SIMULATION_STATE_INVALID"))?;
        Ok(Arc::new(Self {
            bundle_sha256: hash(&bundle)?,
            bundle: Arc::new(bundle),
            _image: image,
            ..self.clone()
        }))
    }

    pub(crate) fn fixture(&self) -> &xone_simulation::evm_fixture::FixtureState {
        &self.bundle.fixture
    }
    #[cfg(test)]
    pub(crate) fn set_test_worker(&mut self, path: PathBuf) {
        self.worker_sha256 = executable_sha256(&path).unwrap();
        self.worker_path = path;
    }

    #[cfg(test)]
    pub(crate) fn prepared_request(
        &self,
        config: &ConfigSnapshot,
        cached: &Selection,
        prepared: WorkerPreparation,
    ) -> WorkerRequest {
        self.worker_request(config, cached, Some(prepared), None, None, 20_000).unwrap()
    }

    pub(super) fn covers_pancake_pool(
        &self,
        pool: &xone_domain::Pool,
        tokens: &BTreeMap<String, String>,
    ) -> bool {
        let Some(executor) = &self.bundle.executor else { return false; };
        self.uses_pancake_router()
            && pancake_v3::supports_pool(pool, tokens)
            && self.fixture_code_matches(&executor.target, &executor.code_sha256)
            && self.fixture_code_matches(&executor.factory, &executor.factory_code_sha256)
            && pool.v3.as_ref().is_some_and(|v| self.fixture_code_matches(&pool.pool_id, &v.code_sha256))
            && [&pool.token0, &pool.token1].into_iter()
                .all(|token| self.fixture_code_matches(token, &tokens[token]))
    }
    pub(super) fn requires_pancake_prepared_code(&self) -> bool {
        self.uses_pancake_router() && self.fixture().accounts.is_empty()
    }
    pub(super) fn requires_pancake_discovery(&self, pool: &xone_domain::Pool) -> bool {
        let Some(executor) = &self.bundle.executor else { return true };
        [&executor.target, &executor.factory, &pool.pool_id, &pool.token0, &pool.token1]
            .into_iter()
            .any(|address| !self.fixture().accounts.iter()
                .any(|a| a.address == *address && !a.storage.is_empty()))
    }
    pub(super) fn uses_pancake_router(&self) -> bool {
        self.bundle.executor.as_ref().is_some_and(|executor| {
            self.fixture().state_anchor.chain_key == pancake_v3::CHAIN
                && executor.target == pancake_v3::ROUTER
        })
    }
    pub(super) fn verified_route_scope<'a>(
        &self,
        config: &ConfigSnapshot,
        pools: &'a [xone_domain::Pool],
        exact_out: bool,
    ) -> super::quote_verification::VerifiedRouteScope<'a> {
        super::quote_verification::VerifiedRouteScope::new(config, &self.bundle, pools, exact_out)
    }
    pub(super) fn v3_executor_for_pool(
        &self,
        pool: &xone_domain::Pool,
    ) -> Option<&xone_execution_plan::v3_swap::Executor> {
        let executor = self.bundle.v3_executor.as_ref().filter(|e| e.supports_pool(pool))?;
        let state = pool.v3.as_ref()?;
        (self.fixture_code_matches(&executor.target, &executor.code_sha256)
            && self.fixture_code_matches(&executor.factory, &executor.factory_code_sha256)
            && self.fixture_code_matches(&pool.pool_id, &state.code_sha256)
            && [&pool.token0, &pool.token1].into_iter().all(|token| {
                self.fixture_code_matches(token, &executor.token_code_sha256[token])
            }))
        .then_some(executor)
    }

    // Base and OP builds need the historical attributes and an identifiable
    // source state. A generic EVM replay cannot price these transactions.
    pub(super) fn supports_v3_template(&self) -> bool {
        let anchor = &self.fixture().state_anchor;
        match anchor.chain_key.as_str() {
            "evm:10" | "evm:8453" => {
                self.has_op_source()
                    && anchor.state_root.is_some()
                    && anchor.base_fee_per_gas.is_some()
            }
            _ => !self.has_op_source(),
        }
    }

    pub(super) fn local_v3_binding(
        &self,
        config: &ConfigSnapshot,
        cached: &Selection,
    ) -> Result<xone_execution_plan::v3_swap::BoundSwap> {
        let unsupported = || err("EXECUTION_ADAPTER_UNSUPPORTED");
        let quote = cached.response();
        if !self.supports_v3_template()
            || quote["verification"]["level"] != "INDICATIVE"
            || cached.quote_verification_evidence().is_some()
            || !quote["executionSelectionHash"].is_null()
        {
            return Err(unsupported());
        }
        let allowed = config.config.simulation.evm_allowed_targets(&cached.context().chain_key);
        let order = self.v3_order(cached, allowed)?.ok_or_else(unsupported)?;
        let pools = &cached.view().pools;
        let bound = order.bind(pools)?;
        for (address, digest) in &bound.code_dependencies {
            if !self.fixture_code_matches(address, digest) {
                return Err(unsupported());
            }
        }
        if !self.fixture_code_matches(&bound.executor.target, &bound.executor.code_sha256)
            || !self.fixture_code_matches(&bound.executor.factory, &bound.executor.factory_code_sha256)
        {
            return Err(unsupported());
        }
        Ok(bound)
    }

    pub(super) fn covers_mixed_pool(&self, pool: &xone_domain::Pool) -> bool {
        let Some(executor) = self.bundle.mixed_executor.as_ref()
            .filter(|executor| executor.supports_pool(pool))
        else {
            return false;
        };
        let digest = pool.v2.as_ref().map(|state| &state.code_sha256)
            .or_else(|| pool.v3.as_ref().map(|state| &state.code_sha256));
        self.fixture_code_matches(&executor.target, &executor.code_sha256)
            && [&executor.v2_factory, &executor.v3_factory].iter().all(|factory| {
                self.fixture_code_matches(&factory.address, &factory.code_sha256)
            })
            && digest.is_some_and(|digest| self.fixture_code_matches(&pool.pool_id, digest))
            && [&pool.token0, &pool.token1].into_iter().all(|token| {
                self.fixture_code_matches(token, &executor.token_code_sha256[token])
            })
    }

    fn fixture_code_matches(&self, address: &str, expected: &str) -> bool {
        use sha2::{Digest, Sha256};
        self.fixture().accounts.iter()
            .find(|row| row.exists && row.address == address)
            .and_then(|row| row.code.strip_prefix("0x"))
            .and_then(|code| hex::decode(code).ok())
            .is_some_and(|code| !code.is_empty() && hex::encode(Sha256::digest(code)) == expected)
    }

    pub(crate) fn covers_trident_pool(
        &self,
        pool: &xone_domain::Pool,
        executor: &xone_domain::trident::Executor,
    ) -> bool {
        let Some(state) = pool.trident_constant_product.as_ref() else {
            return false;
        };
        let fixture = self.fixture();
        if !matches!(
            fixture.execution_environment.fork.as_str(),
            "shanghai" | "cancun"
        ) {
            return false;
        }
        let account = |address: &str| {
            fixture
                .accounts
                .iter()
                .find(|row| row.exists && row.address == address)
        };
        let code_matches = |address: &str, expected: &str| self.fixture_code_matches(address, expected);
        [
            &executor.contract,
            &state.factory,
            &state.master_deployer,
            &state.bento_box,
        ]
        .into_iter()
        .all(|contract| code_matches(&contract.address, &contract.code_sha256))
            && code_matches(&pool.pool_id, &state.pool_code_sha256)
            && [&pool.token0, &pool.token1].into_iter().zip(&state.tokens).all(|(address, token)| {
                code_matches(address, &token.token_code_sha256)
                    && token.implementation.as_ref().is_none_or(|implementation| {
                        let Some(address_hex) = implementation.address.strip_prefix("0x") else {
                            return false;
                        };
                        let padded_address = format!("0x{address_hex:0>64}");
                        code_matches(&implementation.address, &implementation.code_sha256)
                            && account(address).is_some_and(|row| row.storage.iter().any(|entry| {
                                entry.slot == xone_domain::trident::POLYGON_USDC_E_IMPLEMENTATION_SLOT
                                    && entry.value == padded_address
                            }))
                    })
            })
    }
    pub(crate) fn uses_singleton_cancun(&self) -> bool {
        self.bundle.fixture.execution_environment.fork == "cancun" && self.bundle.executor.is_none()
    }
    pub(crate) fn matches_snapshot(
        &self,
        reference: &xone_domain::SnapshotRef,
        genesis: &str,
    ) -> bool {
        let source = &self.bundle.fixture.state_anchor;
        let block = &reference.block;
        source.genesis_hash == genesis
            && source.chain_key == block.chain_key
            && source.block_number == block.number_or_slot
            && source.block_hash == block.hash
            && source.parent_hash == block.parent_hash
            && source.timestamp.checked_mul(1000) == Some(block.timestamp_ms)
    }
    pub fn load(config: &ConfigSnapshot) -> Result<ConfiguredSimulations> {
        let sim = &config.config.simulation;
        if sim.backend != "revm-fixture" {
            return Ok(ConfiguredSimulations::default());
        }
        let executable =
            std::env::current_exe().map_err(|_| err("SIMULATION_WORKER_IDENTITY_UNAVAILABLE"))?;
        let (worker_path, worker_sha256) =
            resolve_worker(executable, sim.evm_worker_sha256.as_deref())?;
        if sim.evm_profiles.is_empty() {
            return Ok(ConfiguredSimulations {
                legacy: Some(Self::load_file(config, &sim.state_file, None, &worker_path, &worker_sha256)?),
                ..Default::default()
            });
        }
        let mut loaded = ConfiguredSimulations::default();
        for (chain, profile) in &sim.evm_profiles {
            if profile.pancake_prepared_rpc {
                if chain != pancake_v3::CHAIN || !profile.state_file.is_empty()
                    || config.config.api.pancake_v3_preparation.is_none()
                    || !profile.allowed_targets.iter().any(|t| t == pancake_v3::ROUTER)
                    || profile.native_valuation.is_some()
                {
                    return Err(err("SIMULATION_STATE_EXECUTOR_MODE"));
                }
                loaded.pancake_rpc = Some(PancakeRpc {
                    worker_path: worker_path.clone(),
                    worker_sha256: worker_sha256.clone(),
                    permits: Arc::new(Semaphore::new(sim.concurrency)),
                });
                continue;
            }
            let backend = Self::load_file(config, &profile.state_file, Some(chain), &worker_path, &worker_sha256)?;
            loaded.by_chain.insert(chain.clone(), backend);
        }
        Ok(loaded)
    }

    fn load_file(
        config: &ConfigSnapshot,
        state_file: &str,
        expected_chain: Option<&str>,
        worker_path: &Path,
        worker_sha256: &str,
    ) -> Result<Arc<Self>> {
        let sim = &config.config.simulation;
        let path = config.resolve(state_file);
        let admitted = std::fs::metadata(&path).map_err(|_| err("SIMULATION_STATE_UNREADABLE"))?;
        if !admitted.is_file() || admitted.len() > sim.max_state_bytes {
            return Err(err("SIMULATION_STATE_LIMIT"));
        }
        let file = std::fs::File::open(&path).map_err(|_| err("SIMULATION_STATE_UNREADABLE"))?;
        let meta = file
            .metadata()
            .map_err(|_| err("SIMULATION_STATE_UNREADABLE"))?;
        if !meta.is_file() || meta.len() > sim.max_state_bytes {
            return Err(err("SIMULATION_STATE_LIMIT"));
        }
        let mut bytes = Vec::new();
        file.take(sim.max_state_bytes + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| err("SIMULATION_STATE_UNREADABLE"))?;
        if bytes.len() as u64 > sim.max_state_bytes {
            return Err(err("SIMULATION_STATE_LIMIT"));
        }
        let bundle: LocalSimulationBundle =
            serde_json::from_slice(&bytes).map_err(|_| err("SIMULATION_STATE_INVALID"))?;
        Self::from_bundle(
            config, bundle, expected_chain, worker_path, worker_sha256,
            Arc::new(Semaphore::new(sim.concurrency)),
        )
    }

    fn from_bundle(
        config: &ConfigSnapshot,
        bundle: LocalSimulationBundle,
        expected_chain: Option<&str>,
        worker_path: &Path,
        worker_sha256: &str,
        permits: Arc<Semaphore>,
    ) -> Result<Arc<Self>> {
        let sim = &config.config.simulation;
        if bundle.schema_version != 1 {
            return Err(err("SIMULATION_STATE_SCHEMA"));
        }
        if let Some(attributes) = &bundle.op_attributes_calldata {
            xone_simulation::worker::historical_op_attributes(
                &bundle.fixture.execution_environment,
                attributes,
            )?;
        }
        let anchor = &bundle.fixture.state_anchor;
        if expected_chain.is_some_and(|chain| {
            let chain_id = chain.strip_prefix("evm:").and_then(|id| id.parse::<u64>().ok());
            chain != anchor.chain_key
                || chain_id != Some(bundle.fixture.execution_environment.chain_id)
                || chain_id != Some(bundle.transaction_context.chain_id)
        })
            || !config
            .config
            .chains
            .iter()
            .any(|c| c.key == anchor.chain_key && c.genesis_hash == anchor.genesis_hash)
        {
            return Err(err("SIMULATION_STATE_CHAIN_MISMATCH"));
        }
        let allowed = sim.evm_allowed_targets(&anchor.chain_key);
        let env = &bundle.fixture.execution_environment;
        let pinned = pancake_v3::executor();
        if let Some(executor) = bundle.executor.as_ref().filter(|e| {
            e.adapter_version == pinned.adapter_version
                || (anchor.chain_key == pancake_v3::CHAIN && e.target == pinned.target)
        }) {
            if hash(executor)? != hash(&pinned)?
                || config.config.api.pancake_v3_preparation.is_none()
                || anchor.chain_key != pancake_v3::CHAIN
                || anchor.genesis_hash != pancake_v3::GENESIS
                || anchor.state_root.is_none()
                || anchor.base_fee_per_gas.is_none()
                || anchor.block_number.checked_add(1) != Some(env.block_number)
                || env.parent_hash != anchor.block_hash
                || env.block_hash == anchor.block_hash
                || env.timestamp < anchor.timestamp
                || !bundle.fixture.block_hashes.iter().any(|entry| {
                    entry.number == anchor.block_number && entry.hash == anchor.block_hash
                })
                || env.chain_id != 56
                || bundle.transaction_context.chain_id != 56
                || env.fork != "shanghai"
                || env.parent_beacon_block_root.is_some()
                || bundle.v3_executor.is_some() || bundle.mixed_executor.is_some()
                || bundle.split_executor.is_some() || bundle.shared_suffix_executor.is_some()
                || bundle.shared_prefix_executor.is_some() || bundle.shared_dag_executor.is_some()
                || bundle.wrap_replay.is_some() || bundle.approval_replay.is_some()
                || bundle.op_attributes_calldata.is_some()
            {
                return Err(err("SIMULATION_STATE_EXECUTOR_MODE"));
            }
        }
        // A V3-only local profile may not borrow another chain's environment
        // or an Ethereum beacon context. Other protocols have separate models.
        if (bundle.v3_executor.is_some() || bundle.mixed_executor.is_some())
            && restricted_v3_version(&anchor.chain_key) != env.restricted_v3_version()
        {
            return Err(err("SIMULATION_STATE_EXECUTOR_MODE"));
        }
        if env.restricted_v3_version().is_some() {
            if bundle.transaction_context.chain_id != env.chain_id
                || bundle.v3_executor.is_none()
                || bundle.executor.is_some()
                || bundle.mixed_executor.is_some()
                || bundle.split_executor.is_some()
                || bundle.shared_suffix_executor.is_some()
                || bundle.shared_prefix_executor.is_some()
                || bundle.shared_dag_executor.is_some()
                || bundle.op_attributes_calldata.is_some()
                || bundle.approval_replay.is_some()
                || bundle.wrap_replay.is_some()
                || sim.evm_cancun_verified(&anchor.chain_key)
            {
                return Err(err("SIMULATION_STATE_EXECUTOR_MODE"));
            }
        }
        let concentrated_fork = bundle.op_attributes_calldata.is_some()
            || (env.atomic_v2_simulator_version().is_some()
                && env.parent_beacon_block_root.is_some());
        if let Some(profile) = sim.evm_profiles.get(&anchor.chain_key) {
            if (profile.cancun_verified || profile.prague_verified || profile.osaka_verified)
                && (!sim.evm_fork_verified(&anchor.chain_key, &env.fork)
                    || env.parent_beacon_block_root.is_none())
            {
                return Err(err("SIMULATION_STATE_EXECUTOR_MODE"));
            }
        }
        if bundle.fixture.execution_environment.atomic_v2_simulator_version().is_some()
            && (bundle.wrap_replay.is_some()
                || bundle.approval_replay.is_some()
                || bundle.op_attributes_calldata.is_some())
        {
            return Err(err("SIMULATION_STATE_EXECUTOR_MODE"));
        }
        if let Some(v3) = &bundle.v3_executor {
            v3.validate()?;
            if !allowed.contains(&v3.target) {
                return Err(err("EXECUTION_TARGET_NOT_ALLOWED"));
            }
            if !concentrated_fork && env.restricted_v3_version().is_none() {
                return Err(err("SIMULATION_STATE_EXECUTOR_MODE"));
            }
        }
        if let Some(mixed) = &bundle.mixed_executor {
            mixed.validate()?;
            if !allowed.contains(&mixed.target) {
                return Err(err("EXECUTION_TARGET_NOT_ALLOWED"));
            }
            if !concentrated_fork {
                return Err(err("SIMULATION_STATE_EXECUTOR_MODE"));
            }
        }
        if bundle.executor.as_ref().is_some_and(|executor| !allowed.contains(&executor.target))
            || (env.fork != "cancun" && bundle.executor.is_none() && bundle.v3_executor.is_none()
                && bundle.mixed_executor.is_none())
        {
            return Err(err("EXECUTION_TARGET_NOT_ALLOWED"));
        }
        let shared_executors = bundle
            .shared_suffix_executor
            .iter()
            .chain(bundle.shared_prefix_executor.iter())
            .chain(bundle.shared_dag_executor.iter());
        if bundle.op_attributes_calldata.is_some()
            && bundle.split_executor.is_some()
            && (bundle.wrap_replay.is_some() || bundle.approval_replay.is_some())
        {
            return Err(err("SIMULATION_SPLIT_EXECUTOR_MISMATCH"));
        }
        let mut split_targets = std::collections::BTreeSet::new();
        for split in bundle.split_executor.iter().chain(shared_executors) {
            let router = bundle
                .executor
                .as_ref()
                .ok_or_else(|| err("SIMULATION_SPLIT_EXECUTOR_MISMATCH"))?;
            if !split_targets.insert(&split.target)
                || hash(&split.router)? != hash(router)?
                || !allowed.contains(&split.target)
            {
                return Err(err("SIMULATION_SPLIT_EXECUTOR_MISMATCH"));
            }
            let account = bundle
                .fixture
                .accounts
                .iter()
                .find(|a| a.exists && a.address == split.target)
                .ok_or_else(|| err("SIMULATION_SPLIT_EXECUTOR_MISMATCH"))?;
            use sha2::{Digest, Sha256};
            let code = account
                .code
                .strip_prefix("0x")
                .and_then(|s| hex::decode(s).ok())
                .filter(|b| !b.is_empty())
                .ok_or_else(|| err("SIMULATION_SPLIT_EXECUTOR_MISMATCH"))?;
            if hex::encode(Sha256::digest(code)) != split.code_sha256 {
                return Err(err("SIMULATION_SPLIT_EXECUTOR_MISMATCH"));
            }
        }
        crate::approval_sequence::validate_bundle(&bundle, sim.max_gas)?;
        let budget = SimulationBudget {
            max_fixture_json_bytes: sim.max_state_bytes as usize,
            max_accounts: 2048,
            max_storage_slots: MAX_FIXTURE_SLOTS,
            max_code_bytes: sim.max_state_bytes as usize,
            max_image_bytes: sim.max_state_bytes as usize,
            max_reads: sim.max_state_reads,
            max_read_bytes: sim.max_state_bytes * 2,
            max_instructions: sim.max_instructions,
            max_input_bytes: 128 * 1024,
            max_total_input_bytes: sim.max_state_bytes,
            max_transaction_gas: sim.max_gas,
            probe_gas_limit: 200_000,
            max_total_gas: sim.max_gas,
            max_memory_bytes: sim.max_memory_bytes,
            max_output_bytes: 64 * 1024,
        };
        let image = bundle
            .fixture
            .to_image(&budget)
            .map_err(|_| err("SIMULATION_STATE_INVALID"))?;
        // Domain SHA-256 commits the canonical parsed bundle, independent of whitespace.
        let bundle_sha256 = hash(&bundle)?;
        let valuation_store =
            crate::transaction_economics::ValuationStore::load(config, &bundle.fixture)?
                .map(Arc::new);
        let valuation = valuation_store.as_ref().map(|s| s.snapshot()).transpose()?;
        Ok(Arc::new(Self {
            valuation,
            valuation_store,
            prices_pinned: false,
            wrap_source: crate::wrapped_funding::Source::load(&bundle, sim.max_gas)?.map(Arc::new),
            bundle: Arc::new(bundle),
            _image: image,
            bundle_sha256,
            worker_sha256: worker_sha256.to_owned(),
            worker_path: worker_path.to_owned(),
            budget,
            permits,
            #[cfg(test)]
            test_launch: None,
        }))
    }

    fn wrap_model(
        &self,
        cached: &Selection,
        split: bool,
    ) -> Option<&xone_simulation::worker::LocalWrapReplay> {
        let input = match cached {
            Selection::ExactIn(c) => &c.plan.allocation.sell_amount,
            Selection::ExactOut(c) => &c.plan.allocation.required_input,
        };
        self.wrap_source
            .as_deref()?
            .for_plan(cached.context(), input, split)
    }
    fn split_binding(&self, cached: &Selection, allowed: &[String]) -> Result<Option<WorkerSplit>> {
        let plan = match cached {
            Selection::ExactIn(c) if c.plan.allocation.routes.len() > 1 => {
                SplitPlan::ExactIn(c.plan.clone())
            }
            Selection::ExactOut(c) if c.plan.allocation.routes.len() > 1 => {
                SplitPlan::ExactOut(c.plan.clone())
            }
            _ => return Ok(None),
        };
        let expected = self
            .bundle
            .split_executor
            .as_ref()
            .ok_or_else(|| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
        let bound = ordered_v2::bind(&plan, &cached.view().pools, expected, allowed)?;
        let wrap = self.wrap_model(cached, true);
        Ok(Some(WorkerSplit {
            wrap_sequence: wrap.map(|m| m.sequence.clone()),
            approval_sequence: self
                .bundle
                .approval_replay
                .as_ref()
                .filter(|model| {
                    wrap.is_none_or(|w| w.sequence.first_approval_environment.is_some())
                        && model.caller == cached.context().caller
                        && model.token == cached.context().sell_token
                })
                .map(|model| model.sequence.clone()),
            bound,
            expected_executor: expected.clone(),
        }))
    }
    pub(crate) fn candidate_binding(
        &self,
        config: &ConfigSnapshot,
        cached: &Selection,
    ) -> Result<String> {
        let allowed = config.config.simulation.evm_allowed_targets(&cached.context().chain_key);
        if let Some(mixed) = self.mixed_order(cached, allowed) {
            return Ok(mixed.bind(&cached.view().pools)?.binding_hash);
        }
        if let Some(v3) = self.v3_order(cached, allowed)? {
            return Ok(v3.bind(&cached.view().pools)?.binding_hash);
        }
        if self.uses_singleton_cancun() {
            return Ok(singleton_order(config, cached)?
                .bind(&cached.view().pools)?
                .binding_hash);
        }
        if let Some(split) = self.split_binding(cached, allowed)? {
            return Ok(split.bound.binding_hash);
        }
        Ok(self
            .direct_binding(cached, allowed)?
            .transaction()
            .1
            .to_owned())
    }

    fn mixed_order(&self, cached: &Selection, allowed: &[String]) -> Option<WorkerMixed> {
        let executor = self.bundle.mixed_executor.as_ref().filter(|executor| allowed.contains(&executor.target))?;
        let paths = cached.paths();
        let v2 = if paths.len() > 1 {
            self.bundle.split_executor.as_ref()
                .filter(|split| allowed.contains(&split.target) && allowed.contains(&split.router.target))
                .map(|split| &split.router)
        } else {
            self.bundle.executor.as_ref().filter(|router| allowed.contains(&router.target))
        };
        let v3 = self.bundle.v3_executor.as_ref().filter(|router| allowed.contains(&router.target));
        let mut native_v2 = v2.is_some();
        let mut native_v3 = v3.is_some();
        for edge in paths.into_iter().flatten() {
            let pool = cached.view().pools.iter().find(|pool| pool.pool_id == edge.pool_id)?;
            if !executor.supports_pool(pool) {
                return None;
            }
            native_v2 &= v2.is_some_and(|router| router.supports_pool(pool, false));
            native_v3 &= v3.is_some_and(|router| router.supports_pool(pool));
        }
        (!native_v2 && !native_v3).then(|| WorkerMixed { plan: cached.standalone_order(), executor: executor.clone() })
    }

    fn v3_order(&self, cached: &Selection, allowed: &[String]) -> Result<Option<WorkerV3>> {
        if self
            .fixture()
            .execution_environment
            .restricted_v3_version()
            .is_some()
            && cached
                .paths()
                .iter()
                .flat_map(|path| path.iter())
                .any(|edge| edge.protocol != xone_execution_plan::v3_swap::PROFILE)
        {
            return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
        }
        if !cached.uses_uniswap_v3() {
            return Ok(None);
        }
        let executor = self.bundle.v3_executor.as_ref()
            .filter(|executor| allowed.contains(&executor.target))
            .ok_or_else(|| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
        let plan = cached.standalone_order();
        Ok(Some(WorkerV3 { plan, executor: executor.clone() }))
    }

    fn direct_binding(&self, cached: &Selection, allowed: &[String]) -> Result<DirectBinding> {
        let executor = self
            .bundle
            .executor
            .as_ref()
            .ok_or_else(|| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
        match cached {
            Selection::ExactIn(c) => {
                xone_execution_plan::bind_v2_execution(&c.plan, &c.view.pools, executor, allowed)
                    .map(DirectBinding::ExactIn)
            }
            Selection::ExactOut(c) => xone_execution_plan::bind_v2_exact_out_execution(
                &c.plan,
                &c.view.pools,
                executor,
                allowed,
            )
            .map(DirectBinding::ExactOut),
        }
    }

    pub(crate) fn shared_suffix_binding(
        &self,
        config: &ConfigSnapshot,
        cached: &Selection,
        candidate_hash: &str,
    ) -> Result<Option<WorkerSharedSuffix>> {
        let Some(executor) = &self.bundle.shared_suffix_executor else {
            return Ok(None);
        };
        let (plan, candidate) = cached.shared_basis("sharedSuffix", candidate_hash, "EXECUTION_SHARED_SUFFIX_HASH_MISMATCH")?;
        let bound = ordered_v2::shared_suffix::bind_candidate(
            &plan,
            &cached.view().pools,
            executor,
            config.config.simulation.evm_allowed_targets(&cached.context().chain_key),
            &candidate,
        )?;
        if bound.candidate_hash != candidate_hash {
            return Err(err("EXECUTION_SHARED_SUFFIX_HASH_MISMATCH"));
        }
        Ok(Some(WorkerSharedSuffix {
            bound,
            expected_executor: executor.clone(),
        }))
    }

    pub(crate) fn has_op_source(&self) -> bool {
        self.bundle.op_attributes_calldata.is_some()
    }

    pub(crate) fn shared_prefix_binding(
        &self,
        config: &ConfigSnapshot,
        cached: &Selection,
        candidate_hash: &str,
    ) -> Result<Option<WorkerSharedPrefix>> {
        let Some(executor) = &self.bundle.shared_prefix_executor else {
            return Ok(None);
        };
        let (plan, candidate) = cached.shared_basis("sharedPrefix", candidate_hash, "EXECUTION_SHARED_PREFIX_HASH_MISMATCH")?;
        let bound = ordered_v2::shared_prefix::bind_candidate(
            &plan,
            &cached.view().pools,
            executor,
            config.config.simulation.evm_allowed_targets(&cached.context().chain_key),
            &candidate,
        )?;
        if bound.candidate_hash != candidate_hash {
            return Err(err("EXECUTION_SHARED_PREFIX_HASH_MISMATCH"));
        }
        Ok(Some(WorkerSharedPrefix {
            bound,
            expected_executor: executor.clone(),
        }))
    }

    pub(crate) fn has_shared_executor(&self, prefix: bool, suffix: bool, dag: bool) -> bool {
        (prefix && self.bundle.shared_prefix_executor.is_some())
            || (suffix && self.bundle.shared_suffix_executor.is_some())
            || (dag && self.bundle.shared_dag_executor.is_some())
    }

    pub(super) fn supports_shared_scope(&self, selected: &Selection, flow: super::shared_candidates::Flow) -> bool {
        use super::shared_candidates::Flow;
        let anchor = &self.bundle.fixture.state_anchor;
        let block = &selected.snapshot().block;
        self.has_shared_executor(matches!(flow, Flow::Prefix), matches!(flow, Flow::Suffix), matches!(flow, Flow::Dag))
            && anchor.chain_key == block.chain_key
            && anchor.block_number == block.number_or_slot
            && anchor.block_hash == block.hash
            && anchor.parent_hash == block.parent_hash
            && anchor.timestamp.checked_mul(1000) == Some(block.timestamp_ms)
    }

    pub(crate) fn supports_shared_suffix(
        &self,
        config: &ConfigSnapshot,
        selected: &Selection,
    ) -> bool {
        self.supports_shared_scope(selected, super::shared_candidates::Flow::Suffix)
            && selected.response()["quality"]["sharedSuffix"]["candidateHash"]
                .as_str()
                .is_some_and(|hash| {
                    matches!(
                        self.shared_suffix_binding(config, selected, hash),
                        Ok(Some(_))
                    )
                })
    }

    pub(crate) fn supports_shared_prefix(
        &self,
        config: &ConfigSnapshot,
        selected: &Selection,
    ) -> bool {
        self.supports_shared_scope(selected, super::shared_candidates::Flow::Prefix)
            && selected.response()["quality"]["sharedPrefix"]["candidateHash"]
                .as_str()
                .is_some_and(|hash| {
                    matches!(
                        self.shared_prefix_binding(config, selected, hash),
                        Ok(Some(_))
                    )
                })
    }

    pub(crate) fn shared_dag_binding(
        &self,
        config: &ConfigSnapshot,
        cached: &Selection,
        candidate_hash: &str,
    ) -> Result<Option<WorkerSharedDag>> {
        let Some(executor) = &self.bundle.shared_dag_executor else {
            return Ok(None);
        };
        let (plan, candidate) = cached.shared_basis("sharedDag", candidate_hash, "EXECUTION_SHARED_DAG_HASH_MISMATCH")?;
        let bound = ordered_v2::shared_dag::bind_candidate(
            &plan,
            &cached.view().pools,
            executor,
            config.config.simulation.evm_allowed_targets(&cached.context().chain_key),
            &candidate,
        )?;
        if bound.candidate_hash != candidate_hash {
            return Err(err("EXECUTION_SHARED_DAG_HASH_MISMATCH"));
        }
        Ok(Some(WorkerSharedDag {
            bound,
            expected_executor: executor.clone(),
        }))
    }

    pub(crate) fn supports_shared_dag(
        &self,
        config: &ConfigSnapshot,
        selected: &Selection,
    ) -> bool {
        self.supports_shared_scope(selected, super::shared_candidates::Flow::Dag)
            && selected.response()["quality"]["sharedDag"]["candidateHash"]
                .as_str()
                .is_some_and(|hash| {
                    matches!(self.shared_dag_binding(config, selected, hash), Ok(Some(_)))
                })
    }

    pub(crate) fn price_identity(&self) -> Option<(&str, u64)> {
        self.valuation
            .as_ref()
            .map(|p| (p.book_hash(), p.revision()))
    }
    pub(crate) fn pin_prices(self: &Arc<Self>) -> Result<Arc<Self>> {
        if self.prices_pinned {
            return Ok(self.clone());
        }
        let Some(store) = &self.valuation_store else {
            return Ok(self.clone());
        };
        Ok(Arc::new(Self {
            wrap_source: self.wrap_source.clone(),
            bundle: self.bundle.clone(),
            valuation: Some(store.snapshot()?),
            valuation_store: self.valuation_store.clone(),
            prices_pinned: true,
            _image: self._image.clone(),
            bundle_sha256: self.bundle_sha256.clone(),
            worker_sha256: self.worker_sha256.clone(),
            worker_path: self.worker_path.clone(),
            budget: self.budget.clone(),
            permits: self.permits.clone(),
            #[cfg(test)]
            test_launch: self.test_launch.clone(),
        }))
    }
    pub(crate) fn check_current_prices(&self) -> Result<()> {
        if let Some(store) = &self.valuation_store {
            let current = store.snapshot()?;
            if self.price_identity() != Some((current.book_hash(), current.revision())) {
                return Err(err("NATIVE_VALUATION_QUOTE_PRICE_CHANGED"));
            }
        }
        Ok(())
    }
    pub(crate) fn reload_prices(
        &self,
        config: &ConfigSnapshot,
        command: crate::transaction_economics::PublicationCommand,
        cancelled: &AtomicBool,
        deadline: Instant,
    ) -> Result<Value> {
        self.valuation_store
            .as_ref()
            .ok_or_else(|| err("NATIVE_VALUATION_NOT_CONFIGURED"))?
            .reload(config, &self.bundle.fixture, command, cancelled, deadline)
    }

    pub async fn build_op_template(
        self: Arc<Self>,
        config: Arc<ConfigSnapshot>,
        cached: Selection,
        deadline: Instant,
        shared_candidate: Option<SharedCandidate>,
    ) -> std::result::Result<Value, Failure> {
        if !self.has_op_source() {
            return Err(Failure::new("EXECUTION_ADAPTER_UNSUPPORTED", "build"));
        }
        let permit = self
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| Failure::new("SIMULATION_BUSY", "admission"))?;
        let task = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            self.op_template(&config, &cached, deadline, shared_candidate.as_ref())
        });
        tokio::time::timeout_at(deadline.into(), task)
            .await
            .map_err(|_| Failure::new("SIMULATION_TIMEOUT", "build"))?
            .map_err(|_| Failure::new("SIMULATION_PREPARE_FAILED", "build"))?
    }

    pub(crate) fn op_template(
        &self,
        config: &ConfigSnapshot,
        cached: &Selection,
        deadline: Instant,
        shared_candidate: Option<&SharedCandidate>,
    ) -> std::result::Result<Value, Failure> {
        if Instant::now() >= deadline {
            return Err(Failure::new("SIMULATION_TIMEOUT", "build"));
        }
        self.validate_price_identity(cached)?;
        let allowed = config.config.simulation.evm_allowed_targets(&cached.context().chain_key);
        let pools = &cached.view().pools;
        let binding_failure = |error: xone_domain::Error| Failure::new(&error.0, "binding");
        let shared = match shared_candidate {
            Some(SharedCandidate::Suffix(hash)) => self.shared_suffix_binding(config, cached, hash)
                .map(|bound| bound.map(|s| (s.bound.transaction, s.bound.binding_hash))),
            Some(SharedCandidate::Prefix(hash)) => self.shared_prefix_binding(config, cached, hash)
                .map(|bound| bound.map(|s| (s.bound.transaction, s.bound.binding_hash))),
            Some(SharedCandidate::Dag(hash)) => self.shared_dag_binding(config, cached, hash)
                .map(|bound| bound.map(|s| (s.bound.transaction, s.bound.binding_hash))),
            None => Ok(None),
        }.map_err(binding_failure)?;
        if shared_candidate.is_some() && shared.is_none() {
            return Err(Failure::new("EXECUTION_ADAPTER_UNSUPPORTED", "binding"));
        }
        let mixed = shared.is_none().then(|| self.mixed_order(cached, allowed)).flatten()
            .map(|order| order.bind(pools)).transpose().map_err(binding_failure)?;
        let v3 = if shared.is_none() && mixed.is_none() {
            self.v3_order(cached, allowed).map_err(binding_failure)?
                .map(|order| order.bind(pools)).transpose().map_err(binding_failure)?
        } else {
            None
        };
        let split = if shared.is_none() && mixed.is_none() && v3.is_none() {
            self.split_binding(cached, allowed).map_err(binding_failure)?
        } else {
            None
        };
        let direct = if shared.is_none() && mixed.is_none() && v3.is_none() && split.is_none() {
            Some(self.direct_binding(cached, allowed).map_err(binding_failure)?)
        } else {
            None
        };
        let (transaction, binding) = if let Some((tx, binding)) = &shared {
            (tx, binding.as_str())
        } else if let Some(mixed) = &mixed {
            (&mixed.transaction, mixed.binding_hash.as_str())
        } else if let Some(v3) = &v3 {
            (&v3.transaction, v3.binding_hash.as_str())
        } else if let Some(split) = &split {
            (&split.bound.transaction, split.bound.binding_hash.as_str())
        } else {
            direct.as_ref().ok_or_else(|| Failure::new("EXECUTION_ADAPTER_UNSUPPORTED", "binding"))?.transaction()
        };
        self.checked_genesis(config, cached)?;
        let fixture = &self.bundle.fixture;
        let fork = fixture
            .validate_historical_op_environment(cached.snapshot())
            .map_err(|_| Failure::new("SIMULATION_ENVIRONMENT_MISMATCH", "build"))?;
        let tx = direct.as_ref().and_then(|_| self.wrap_model(cached, false))
            .map_or(&self.bundle.transaction_context, |wrap| &wrap.swap_context);
        let env = &fixture.execution_environment;
        let caller = fixture
            .accounts
            .iter()
            .find(|a| a.address.eq_ignore_ascii_case(&transaction.from))
            .filter(|a| a.exists)
            .ok_or_else(|| Failure::new("SIMULATION_OBSERVATION_UNAVAILABLE", "build"))?;
        let bytes = hex::decode(
            transaction
                .data
                .strip_prefix("0x")
                .ok_or_else(|| Failure::new("SIMULATION_WORKER_BINDING", "build"))?,
        )
        .map_err(|_| Failure::new("SIMULATION_WORKER_BINDING", "build"))?;
        let intrinsic = 21000u64
            + bytes
                .iter()
                .map(|n| if *n == 0 { 4u64 } else { 16u64 })
                .sum::<u64>();
        if tx.chain_id != env.chain_id
            || tx.nonce != caller.nonce
            || tx.gas_limit < intrinsic
            || tx.gas_limit > self.budget.max_transaction_gas
            || tx.gas_limit > env.gas_limit
            || tx.gas_price < env.base_fee
            || tx
                .max_priority_fee_per_gas
                .as_ref()
                .is_some_and(|tip| tip > &tx.gas_price)
        {
            return Err(Failure::new("SIMULATION_TRANSACTION_CONTEXT", "build"));
        }
        let mut rpc = json!({"from":transaction.from,"to":transaction.to,"data":transaction.data,
                "value":format!("0x{:x}",transaction.value.0),"chainId":format!("0x{:x}",tx.chain_id),
                "nonce":format!("0x{:x}",tx.nonce),"gas":format!("0x{:x}",tx.gas_limit)});
        if let Some(tip) = &tx.max_priority_fee_per_gas {
            rpc["type"] = "0x2".into();
            rpc["maxFeePerGas"] = format!("0x{:x}", tx.gas_price.0).into();
            rpc["maxPriorityFeePerGas"] = format!("0x{:x}", tip.0).into();
            rpc["accessList"] = json!([]);
        } else {
            rpc["type"] = "0x0".into();
            rpc["gasPrice"] = format!("0x{:x}", tx.gas_price.0).into();
        }
        if transaction.value != Amount::zero() {
            return Err(Failure::new("SIMULATION_TRANSACTION_CONTEXT", "build"));
        }
        let attributes_calldata = self
            .bundle
            .op_attributes_calldata
            .as_deref()
            .ok_or_else(|| Failure::new("SIMULATION_WORKER_OP_BINDING", "fee_reserve"))?;
        let attributes =
            xone_simulation::worker::historical_op_attributes(env, attributes_calldata)
                .map_err(|e| Failure::new(&e.0, "fee_reserve"))?;
        let max_signed_bytes =
            xone_simulation::op_transaction::max_signed_zero_value_call_bytes(tx, bytes.len())
                .map_err(|e| Failure::new(&e.0, "fee_reserve"))?;
        let reserve = xone_simulation::revm_backend::unsigned_op_fee_reserve(
            fork,
            env.timestamp,
            tx,
            &attributes,
            max_signed_bytes,
        )
        .map_err(|_| Failure::new("SIMULATION_WORKER_OP_BINDING", "fee_reserve"))?;
        let max_execution = &reserve.maximum_execution_fee_native;
        if &caller.balance < max_execution {
            return Err(Failure::new("SIMULATION_TRANSACTION_CONTEXT", "build"));
        }
        let mut fee_reserve = serde_json::to_value(&reserve)
            .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "fee_reserve"))?;
        fee_reserve["scope"] = "UNSIGNED_OP_CALL_TEMPLATE_WITH_FIXED_FIELDS".into();
        fee_reserve["bindingHash"] = binding.into();
        fee_reserve["transactionTemplateHash"] = hash(&rpc)
            .map_err(|e| Failure::new(&e.0, "fee_reserve"))?
            .into();
        fee_reserve["sourceBalanceCoversUpperBound"] =
            (caller.balance >= reserve.maximum_total_fee_native).into();
        let quoted =
            &cached.response()["quality"]["costRanking"]["preSignatureFeeReserves"]["selected"];
        if shared_candidate.is_none() && !quoted.is_null()
            && (quoted["preSignatureFeeReserve"] != fee_reserve
                || quoted["bundleHash"] != self.bundle_sha256
                || quoted["sourceAnchor"] != json!(self.bundle.fixture.state_anchor))
        {
            return Err(Failure::new(
                "OP_FEE_RESERVE_BINDING_MISMATCH",
                "fee_reserve",
            ));
        }
        if Instant::now() >= deadline {
            return Err(Failure::new("SIMULATION_TIMEOUT", "build"));
        }
        let mut template = json!({"bindingHash":binding,"bundleHash":self.bundle_sha256,
                "purpose":"LOCAL_HISTORICAL_OP_SIGNED_SIMULATION","authority":"PROVIDED_LOCAL_STATE",
                "transaction":transaction,"transactionContext":tx,"rpcTransaction":rpc,
                "sourceAnchor":self.bundle.fixture.state_anchor,"executionEnvironment":env,
                "requiredSigners":[transaction.from],"requiresSignature":true,"signed":false,"submitted":false,
                "ready":false,"blockers":["SIGNED_OP_CHAIN_COST_AND_FUNDING_VALIDATION_REQUIRED"],
                "maximumExecutionReserveNative":max_execution,"preSignatureFeeReserve":fee_reserve,"completeChainFeeNative":Value::Null,
                "chainFeeCompleteness":"AWAITING_SIGNED_ENVELOPE","verified":false});
        // Publish only the validated L1Block call for the V3 wallet. Keep it
        // outside rpcTransaction and include it in the final build hash.
        if v3.is_some() {
            template["rollupAttributesCalldata"] = attributes_calldata.into();
        }
        Ok(template)
    }

    fn validate_price_identity(&self, cached: &Selection) -> std::result::Result<(), Failure> {
        let expected = crate::transaction_economics::quoted_price_identity(
            &cached.response()["quality"]["costRanking"],
        ).map_err(|e| Failure::new(&e.0, "transaction_economics"))?;
        if let Some(expected) = expected {
            let current = self
                .valuation_store
                .as_ref()
                .map(|s| s.snapshot())
                .transpose()
                .map_err(|e| Failure::new(&e.0, "transaction_economics"))?;
            let actual = if self.prices_pinned {
                self.valuation.as_ref()
            } else {
                current.as_ref()
            };
            if actual.map(|p| (p.book_hash(), p.revision())) != Some(expected) {
                return Err(Failure::new(
                    "NATIVE_VALUATION_QUOTE_PRICE_CHANGED",
                    "transaction_economics",
                ));
            }
        }
        Ok(())
    }

    fn checked_genesis<'a>(
        &self,
        config: &'a ConfigSnapshot,
        cached: &Selection,
    ) -> std::result::Result<&'a str, Failure> {
        let genesis = &config
            .config
            .chains
            .iter()
            .find(|c| c.key == cached.context().chain_key)
            .ok_or_else(|| Failure::new("SIMULATION_STATE_CHAIN_MISMATCH", "anchor"))?
            .genesis_hash;
        if !self.matches_snapshot(cached.snapshot(), genesis) {
            return Err(Failure::new("SIMULATION_ANCHOR_MISMATCH", "anchor"));
        }
        Ok(genesis)
    }

    fn worker_request(
        &self,
        config: &ConfigSnapshot,
        cached: &Selection,
        prepared: Option<WorkerPreparation>,
        signed: Option<SignedOpRequest>,
        shared_candidate: Option<&SharedCandidate>,
        timeout_ms: u64,
    ) -> std::result::Result<WorkerRequest, Failure> {
        self.validate_price_identity(cached)?;
        let allowed = config.config.simulation.evm_allowed_targets(&cached.context().chain_key);
        let pancake = if cached.paths().iter().flat_map(|edges| edges.iter())
            .any(|edge| edge.protocol == pancake_v3::PROFILE)
        {
            let unsupported = || Failure::new("EXECUTION_ADAPTER_UNSUPPORTED", "pancake_v3");
            let cfg = config.config.api.pancake_v3_preparation.as_ref().ok_or_else(unsupported)?;
            if prepared.is_none() || signed.is_some() || shared_candidate.is_some()
                || !allowed.iter().any(|target| target == pancake_v3::ROUTER)
            {
                return Err(unsupported());
            }
            let order = WorkerPancakeV3 {
                plan: cached.standalone_order(),
                token_code_sha256: cfg.token_code_sha256.clone(),
            };
            let bound = order.bind(&cached.view().pools).map_err(|_| unsupported())?;
            if !self.covers_pancake_pool(bound.pool(), &cfg.token_code_sha256) {
                return Err(unsupported());
            }
            Some(order)
        } else {
            None
        };
        let mixed = if shared_candidate.is_none() { self.mixed_order(cached, allowed) } else { None };
        let v3 = if shared_candidate.is_none() && mixed.is_none() {
            self.v3_order(cached, allowed).map_err(|e| Failure::new(&e.0, "binding"))?
        } else {
            None
        };
        let trident = if shared_candidate.is_none() && mixed.is_none() && v3.is_none() {
            trident_order(config, cached).map_err(|e| Failure::new(&e.0, "binding"))?
        } else {
            None
        };
        let singleton = (shared_candidate.is_none() && mixed.is_none() && v3.is_none()
            && trident.is_none() && self.uses_singleton_cancun())
            .then(|| singleton_order(config, cached))
            .transpose()
            .map_err(|e| Failure::new(&e.0, "binding"))?;
        let (shared_suffix, shared_prefix) = match shared_candidate {
            Some(SharedCandidate::Suffix(expected)) => (
                Some(
                    self.shared_suffix_binding(config, cached, expected)
                        .map_err(|e| Failure::new(&e.0, "binding"))?
                        .ok_or_else(|| {
                            Failure::new("EXECUTION_SHARED_SUFFIX_UNAVAILABLE", "binding")
                        })?,
                ),
                None,
            ),
            Some(SharedCandidate::Prefix(expected)) => (
                None,
                Some(
                    self.shared_prefix_binding(config, cached, expected)
                        .map_err(|e| Failure::new(&e.0, "binding"))?
                        .ok_or_else(|| {
                            Failure::new("EXECUTION_SHARED_PREFIX_UNAVAILABLE", "binding")
                        })?,
                ),
            ),
            _ => (None, None),
        };
        let shared_dag = if let Some(SharedCandidate::Dag(expected)) = shared_candidate {
            Some(
                self.shared_dag_binding(config, cached, expected)
                    .map_err(|e| Failure::new(&e.0, "binding"))?
                    .ok_or_else(|| Failure::new("EXECUTION_SHARED_DAG_UNAVAILABLE", "binding"))?,
            )
        } else {
            None
        };
        let split = if shared_candidate.is_none() && mixed.is_none() && v3.is_none() && trident.is_none() {
            self.split_binding(cached, allowed)
                .map_err(|e| Failure::new(&e.0, "binding"))?
        } else {
            None
        };
        let signed_op_supported = v3.is_some() || mixed.is_some() || split.is_some() || shared_candidate.is_some();
        if signed_op_supported && self.has_op_source() && signed.is_none() {
            return Err(Failure::new("SIMULATION_OP_SIGNATURE_REQUIRED_OR_UNSUPPORTED", "op_authentication"));
        }
        let (bound, exact_out_bound) = if pancake.is_some() {
            (None, None)
        } else if split.is_some()
            || singleton.is_some()
            || trident.is_some()
            || v3.is_some()
            || mixed.is_some()
            || shared_candidate.is_some()
        {
            if prepared.is_some() || (!signed_op_supported && (signed.is_some() || self.has_op_source())) {
                return Err(Failure::new("EXECUTION_ADAPTER_UNSUPPORTED", "binding"));
            }
            (None, None)
        } else {
            match self
                .direct_binding(cached, allowed)
                .map_err(|e| Failure::new(&e.0, "binding"))?
            {
                DirectBinding::ExactIn(bound) => (Some(bound), None),
                DirectBinding::ExactOut(bound) => (None, Some(bound)),
            }
        };
        let genesis = self.checked_genesis(config, cached)?;
        let op_user = match (&self.bundle.op_attributes_calldata, signed) {
            (Some(attributes), Some(signed)) if prepared.is_none() => Some(WorkerOpUser {
                transaction_hash: signed.transaction_hash,
                signed_wire: signed.signed_wire,
                attributes_calldata: attributes.clone(),
            }),
            (_, None) if prepared.is_none() => None,
            (None, None) => None,
            _ => {
                return Err(Failure::new(
                    "SIMULATION_OP_SIGNATURE_REQUIRED_OR_UNSUPPORTED",
                    "op_authentication",
                ))
            }
        };
        let wrap_model = if shared_candidate.is_none() && mixed.is_none() && v3.is_none() && trident.is_none() {
            self.wrap_model(cached, split.is_some())
        } else {
            None
        };
        let direct_wrap = wrap_model
            .filter(|_| split.is_none())
            .map(|m| m.sequence.clone());
        let transaction_context = if let Some(m) = wrap_model {
            if op_user.is_some() || prepared.is_some() {
                return Err(Failure::new("SIMULATION_WRAP_SOURCE", "binding"));
            }
            m.swap_context.clone()
        } else if let Some(op) = &op_user {
            let authenticated = op
                .authenticated_context(&self.bundle.fixture, &cached.context().caller, &self.budget)
                .map_err(|_| Failure::new("SIMULATION_WORKER_OP_BINDING", "op_authentication"))?;
            xone_simulation::evm_fixture::op_context(&authenticated)
                .map_err(|_| Failure::new("SIMULATION_WORKER_OP_BINDING", "op_authentication"))?
        } else if split
            .as_ref()
            .is_some_and(|s| s.approval_sequence.is_some())
        {
            self.bundle
                .approval_replay
                .as_ref()
                .ok_or_else(|| {
                    Failure::new(
                        "SIMULATION_APPROVAL_SEQUENCE_BINDING",
                        "transaction_context",
                    )
                })?
                .swap_context
                .clone()
        } else {
            prepared
                .as_ref()
                .map(WorkerPreparation::transaction_context)
                .unwrap_or_else(|| self.bundle.transaction_context.clone())
        };
        let request = WorkerRequest {
            pancake_v3: pancake,
            mixed,
            v3,
            trident,
            singleton,
            direct_wrap,
            op_user,
            split,
            shared_suffix,
            shared_prefix,
            shared_dag,
            protocol: WORKER_PROTOCOL.into(),
            bound,
            exact_out_bound,
            pools: cached.view().pools.to_vec(),
            allowed_targets: allowed.to_vec(),
            fixture: self.bundle.fixture.clone(),
            transaction_context,
            prepared,
            budget: self.budget.clone(),
            expected_genesis_hash: genesis.into(),
            timeout_ms,
        };
        Ok(request)
    }

    pub async fn execute(
        self: Arc<Self>,
        config: Arc<ConfigSnapshot>,
        cached: impl Into<Selection>,
        deadline: Instant,
    ) -> std::result::Result<Value, Failure> {
        self.execute_inner(config, cached.into(), deadline, None, None)
            .await
    }
    pub async fn execute_prepared(
        self: Arc<Self>,
        config: Arc<ConfigSnapshot>,
        cached: Selection,
        deadline: Instant,
        prepared: WorkerPreparation,
    ) -> std::result::Result<Value, Failure> {
        self.execute_inner(config, cached, deadline, Some(prepared), None)
            .await
    }
    pub async fn execute_shared(
        self: Arc<Self>,
        config: Arc<ConfigSnapshot>,
        cached: Selection,
        deadline: Instant,
        candidate: SharedCandidate,
        signed: Option<SignedOpRequest>,
    ) -> std::result::Result<Value, Failure> {
        self.execute_shared_reserved(config, cached, deadline, candidate, signed, None)
            .await
    }
    pub(super) async fn execute_shared_reserved(
        self: Arc<Self>,
        config: Arc<ConfigSnapshot>,
        cached: Selection,
        deadline: Instant,
        candidate: SharedCandidate,
        signed: Option<SignedOpRequest>,
        reservation: Option<OwnedSemaphorePermit>,
    ) -> std::result::Result<Value, Failure> {
        let state = self
            .pin_prices()
            .map_err(|e| Failure::new(&e.0, "transaction_economics"))?;
        state
            .execute_pinned(config, cached, deadline, None, signed, None, Some(candidate), reservation)
            .await
    }
    pub async fn execute_signed_op(
        self: Arc<Self>,
        config: Arc<ConfigSnapshot>,
        cached: Selection,
        deadline: Instant,
        signed: SignedOpRequest,
    ) -> std::result::Result<Value, Failure> {
        self.execute_inner(config, cached, deadline, None, Some(signed))
            .await
    }
    pub async fn execute_signed_evm(
        self: Arc<Self>,
        config: Arc<ConfigSnapshot>,
        cached: Selection,
        deadline: Instant,
        signed: SignedEvmTransaction,
    ) -> std::result::Result<Value, Failure> {
        let state = self
            .pin_prices()
            .map_err(|e| Failure::new(&e.0, "transaction_economics"))?;
        state
            .execute_pinned(config, cached, deadline, None, None, Some(signed), None, None)
            .await
    }
    async fn execute_inner(
        self: Arc<Self>,
        config: Arc<ConfigSnapshot>,
        cached: Selection,
        deadline: Instant,
        prepared: Option<WorkerPreparation>,
        signed: Option<SignedOpRequest>,
    ) -> std::result::Result<Value, Failure> {
        let state = if self.prices_pinned {
            self
        } else {
            self.pin_prices()
                .map_err(|e| Failure::new(&e.0, "transaction_economics"))?
        };
        state
            .execute_pinned(config, cached, deadline, prepared, signed, None, None, None)
            .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn execute_pinned(
        self: Arc<Self>,
        config: Arc<ConfigSnapshot>,
        cached: Selection,
        deadline: Instant,
        prepared: Option<WorkerPreparation>,
        signed: Option<SignedOpRequest>,
        signed_evm: Option<SignedEvmTransaction>,
        shared_candidate: Option<SharedCandidate>,
        reservation: Option<OwnedSemaphorePermit>,
    ) -> std::result::Result<Value, Failure> {
        if self
            .fixture()
            .execution_environment
            .restricted_v3_version()
            .is_some()
            && (prepared.is_some()
                || signed.is_some()
                || signed_evm.is_some()
                || shared_candidate.is_some())
        {
            return Err(Failure::new(
                "EXECUTION_ADAPTER_UNSUPPORTED",
                "restricted_v3_local",
            ));
        }
        if self.bundle.op_attributes_calldata.is_some() != signed.is_some()
            || (signed.is_some() && prepared.is_some())
        {
            return Err(Failure::new(
                "SIMULATION_OP_SIGNATURE_REQUIRED_OR_UNSUPPORTED",
                "op_authentication",
            ));
        }
        let permit = match reservation {
            Some(permit) if Arc::ptr_eq(permit.semaphore(), &self.permits)
                && permit.num_permits() == 1 => permit,
            Some(_) => return Err(Failure::new("SIMULATION_INVALID_RESERVATION", "admission")),
            None => self
                .permits
                .clone()
                .try_acquire_owned()
                .map_err(|_| Failure::new("SIMULATION_BUSY", "admission"))?,
        };
        let cancellation = Arc::new(AtomicBool::new(false));
        let _cancel_on_drop = CancelOnDrop(cancellation.clone());
        // This task owns the permit until all child cleanup is complete. Dropping the
        // HTTP handler only signals cancellation; it cannot detach an unowned child.
        let job_cancellation = cancellation.clone();
        let mut job = tokio::spawn(crate::quote_metrics::inherit(async move {
            let cancellation = job_cancellation;
            let _permit = permit;
            let state = self.clone();
            let economic_context = cached.context().clone();
            let fee_config = config.clone();
            let timeout_ms = config.config.simulation.timeout_ms.min(60_000);
            let parallel = cfg!(unix)
                && config.config.simulation.evm_worker_sha256.is_some()
                && prepared.is_none()
                && signed.is_none()
                && signed_evm.is_none();
            let prepared = tokio::task::spawn_blocking(move || {
                let mut request = state.worker_request(
                    &config,
                    &cached,
                    prepared,
                    signed,
                    shared_candidate.as_ref(),
                    timeout_ms,
                )?;
                if let Some(signed) = signed_evm {
                    request
                        .singleton
                        .as_mut()
                        .ok_or_else(|| {
                            Failure::new("EXECUTION_ADAPTER_UNSUPPORTED", "singleton_signed")
                        })?
                        .signed_transaction = Some(signed);
                }
                let prepared =
                    PreparedExecution::from_source(request, state.wrap_source.as_deref())?;
                if !parallel {
                    state.check_worker(config.config.simulation.evm_worker_sha256.as_deref())?;
                }
                Ok::<_, Failure>(prepared)
            });
            // Join both blocking jobs even on error or HTTP cancellation. The
            // permit remains owned here, and preparation errors take precedence.
            let check = async {
                if !parallel {
                    return Ok(None);
                }
                let state = self.clone();
                let pin = fee_config.config.simulation.evm_worker_sha256.clone();
                tokio::task::spawn_blocking(move || state.check_worker(pin.as_deref()))
                    .await
                    .map_err(|_| Failure::new("SIMULATION_PREPARE_FAILED", "prepare"))?
            };
            let (prepared, checked) = tokio::join!(prepared, check);
            let PreparedExecution { input, commitment } =
                prepared.map_err(|_| Failure::new("SIMULATION_PREPARE_FAILED", "prepare"))??;
            let stamp = checked?;
            if cancellation.load(Ordering::Acquire) {
                return Err(Failure::new("SIMULATION_CANCELLED", "spawn"));
            }
            if Instant::now() >= deadline {
                return Err(Failure::new("SIMULATION_TIMEOUT", "spawn"));
            }
            let mut command = Command::new(&self.worker_path);
            command.arg("--evm-simulation-worker");
            #[cfg(test)]
            if let Some(launch) = &self.test_launch {
                command = launch.command();
            }
            let output = run_process(command, input, deadline, cancellation.clone(), stamp).await?;
            let worker_hash = self.worker_sha256.clone();
            let parsed =
                tokio::task::spawn_blocking(move || decode_response(&output, &worker_hash));
            let outcome = parsed
                .await
                .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "response"))??;
            if cancellation.load(Ordering::Acquire) {
                return Err(Failure::new("SIMULATION_CANCELLED", "response"));
            }
            if Instant::now() >= deadline {
                return Err(Failure::new("SIMULATION_TIMEOUT", "response"));
            }
            if outcome.prepared.as_ref().map(|p| {
                (
                    p.preparation_hash.clone(),
                    p.exact_out_preparation_hash.clone(),
                )
            }) != commitment.expected_preparation
            {
                return Err(Failure::new("SIMULATION_WORKER_PROTOCOL", "preparation"));
            }
            let estimate_arbitrum_fee = commitment.estimate_arbitrum_fee();
            let mut response = if commitment.op.is_some() {
                let typed =
                    serde_json::from_value::<xone_simulation::evm_fixture::SimulationOutcome>(
                        outcome.outcome.clone(),
                    )
                    .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "op_receipt"))?;
                let image = self._image.clone();
                // Retain the owned commitment in this blocking task; a dropped HTTP
                // future only signals cancellation and never abandons budget ownership.
                let control = xone_simulation::revm_backend::ExecutionControl {
                    cancellation: cancellation.clone(),
                    deadline: Some(deadline),
                    progress: None,
                };
                let audited = tokio::task::spawn_blocking(move || {
                    let audit = commitment
                        .op
                        .as_ref()
                        .unwrap()
                        .audit(image, &typed, control)
                        .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "op_fee_audit"))?;
                    op_diagnostic_response(outcome.outcome, &commitment, audit)
                })
                .await
                .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "op_fee_audit"))??;
                let mut response = audited;
                response["bundleHash"] = self.bundle_sha256.clone().into();
                response["workerHash"] = self.worker_sha256.clone().into();
                response
            } else {
                diagnostic_response(
                    outcome.outcome,
                    &commitment,
                    &self.bundle_sha256,
                    &self.worker_sha256,
                )?
            };
            if estimate_arbitrum_fee {
                if cancellation.load(Ordering::Acquire) {
                    return Err(Failure::new("SIMULATION_CANCELLED", "arbitrum_fee"));
                }
                // Use the source H already checked by worker_request. The simulated
                // H+1 base fee is a different input to the local execution ledger.
                crate::arbitrum_fee::apply(
                    &fee_config,
                    &self.bundle.fixture.state_anchor,
                    &mut response,
                    deadline,
                )
                .await;
            }
            if let Some(valuation) = &self.valuation {
                valuation
                    .apply(&economic_context, &mut response)
                    .map_err(|_| {
                        Failure::new("SIMULATION_WORKER_PROTOCOL", "transaction_economics")
                    })?;
            }
            self.check_current_prices()
                .map_err(|e| Failure::new(&e.0, "transaction_economics"))?;
            if let Some(prepared) = outcome.prepared {
                response["preparedExecution"] = serde_json::to_value(prepared)
                    .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "preparation"))?;
            }
            if cancellation.load(Ordering::Acquire) {
                return Err(Failure::new("SIMULATION_CANCELLED", "response"));
            }
            if Instant::now() >= deadline {
                return Err(Failure::new("SIMULATION_TIMEOUT", "response"));
            }
            Ok(response)
        }));
        tokio::select! {
            result = &mut job => result.map_err(|_| Failure::new("SIMULATION_SUPERVISOR_FAILED", "supervisor"))?,
            _ = tokio::time::sleep_until(deadline.into()) => {
                cancellation.store(true, Ordering::Release);
                // The signalled owned job keeps its permit through process reap.
                Err(Failure::new("SIMULATION_TIMEOUT", "supervisor"))
            }
        }
    }
}

fn op_diagnostic_response(
    outcome: Value,
    commitment: &ExecutionCommitment,
    audit: xone_simulation::worker_op::OpReceiptAudit,
) -> std::result::Result<Value, Failure> {
    let fees = serde_json::to_value(&audit.fees.costs)
        .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "op_fee_audit"))?;
    let payer = &audit.fees.payer_cost;
    let gas = outcome["execution"]["gas_used"]
        .as_u64()
        .ok_or_else(|| Failure::new("SIMULATION_WORKER_PROTOCOL", "op_receipt"))?;
    let success = outcome["matches_plan"] == true && outcome["execution"]["status"] == "SUCCESS";
    let mut costs = json!({"schemaVersion":1,"modelVersion":xone_execution_preparation::op_chain_cost::VERSION,
            "chainKey":commitment.transaction.chain_key,"bindingHash":commitment.binding_hash,
            "scope":"SIGNED_LOCAL_HISTORICAL_OP_TRANSACTION","authority":"PROVIDED_LOCAL_STATE",
            "nativeUnit":"EVM_NATIVE_ATOMS","gasUnits":gas.to_string(),
            "gasNative":fees["execution_fee"],"l1DataNative":fees["l1_data_fee"],"operatorNative":fees["operator_fee"],
            "nativeKnownSubtotal":fees["gross_charge"],"nativeKnownSubtotalKind":"GROSS_CHAIN_TRANSACTION_CHARGE",
            "payerNetNativeDebit":payer.net_native_debit,"feeCreditsReturnedToPayerNative":payer.fee_credits_returned_to_payer,
            "maximumFundingNative":fees["maximum_funding"],"upfrontChargeNative":fees["upfront_charge"],
            "executionGasRefundNative":fees["execution_gas_refund"],"operatorGasRefundNative":fees["operator_gas_refund"],
            "feeBreakdown":[{"kind":"OP_EXECUTION","amountNative":fees["execution_fee"],"parts":{
                "baseFeeToVaultNative":fees["base_fee_to_vault"],"priorityFeeNative":fees["priority_fee_to_beneficiary"]}},
                {"kind":"OP_L1_DATA","amountNative":fees["l1_data_fee"]},{"kind":"OP_OPERATOR","amountNative":fees["operator_fee"]}],
            "sourceEvidence":{"kind":"AUDITED_SIGNED_OP_TRANSACTION","transactionHash":audit.transaction_hash,
                "receiptHash":outcome["receipt_hash"],"sourceFixtureHash":outcome["source_fixture_hash"],
                "signedEnvelopeSha256":fees["encoded_transaction_sha256"],"rollupAttributesSha256":fees["attributes_sha256"]},
            "balanceReconciliation":{"status":"MATCHED","scope":"SIGNED_ZERO_VALUE_FEE_ONLY_TRANSACTION","source":"RETAINED_BUNDLE_FEE_ACCOUNTS"},
            "maximumFundingAdmission":"SOURCE_BALANCE_COVERS_SIGNED_OP_MAXIMUM_FUNDING",
            "parentFeeAuditReads":audit.fees.telemetry.reads.reads,"parentFeeAuditReadBytes":audit.fees.telemetry.reads.bytes,
            "totalUsage":audit.total_usage,"chainFeeCompleteness":"SIGNED_LOCAL_HISTORICAL_OP_TRANSACTION",
            "totalNativeEstimate":Value::Null,"approvalNative":Value::Null,"netBuyAmountEstimate":Value::Null,"netSellAmountEstimate":Value::Null,
            "missingComponents":["ADDITIONAL_APPROVAL_OR_FUNDING_OPERATIONS","TRUSTED_TOKEN_PRICE_CONVERSION"],
            "unavailableReason":"COMPLETE_QUOTE_ECONOMIC_COST_COVERAGE_UNAVAILABLE","deductedFromQuoteOutput":false});
    let standalone = commitment.standalone.as_ref();
    let allowance_phase = standalone
        .and_then(StandaloneCommitment::allowance_phase)
        .or_else(|| commitment.split_executor.as_ref().map(|_| "split_caller_allowance_before"));
    if let (Some(approval), Some(phase)) = (
        &commitment.approval,
        allowance_phase,
    ) {
        let allowance = approval.observed_allowance(&outcome, phase)
            .map_err(|error| Failure::new(&error.0, "caller_allowance"))?;
        let disclosed = approval.disclose(Some(&allowance), &commitment.binding_hash, "PROVIDED_LOCAL_STATE");
        costs["approvalNative"] = disclosed["additionalApprovalNative"].clone();
        costs["callerApproval"] = disclosed;
    }
    let mut response = json!({"quoteKind":commitment.quote_kind,"bindingHash":commitment.binding_hash,
        "transaction":commitment.transaction,"transactionContext":commitment.transaction_context,
        "executionBaseFee":commitment.execution_base_fee,"executionCoinbase":commitment.execution_coinbase,
        "executor":commitment.executor,"authority":"PROVIDED_LOCAL_STATE",
        "verification":{"level":"LOCAL_SIGNED_HISTORICAL_OP_EXECUTED","success":success,"verified":false},"verified":false,
        "outcome":outcome,"fees":{"evmGasUsed":gas,"gasPriceWei":fees["effective_gas_price"],
            "evmFeeWei":fees["execution_fee"],"l1DataFeeWei":fees["l1_data_fee"],
            "operatorFeeWei":fees["operator_fee"],"totalChargedWei":payer.gross_charge,
            "payerNetDebitWei":payer.net_native_debit,"chainFeeCompleteness":"SIGNED_LOCAL_HISTORICAL_OP_TRANSACTION"},
        "costs":costs});
    if let Some(limits) = standalone.and_then(|entry| entry.route_limits.as_ref()) {
        response["routeLimits"] = limits.clone();
    }
    Ok(response)
}

fn diagnostic_response(
    outcome: Value,
    commitment: &ExecutionCommitment,
    bundle_hash: &str,
    worker_hash: &str,
) -> std::result::Result<Value, Failure> {
    if commitment.wrap.is_some() == outcome["wrap"].is_null() {
        return Err(Failure::new("SIMULATION_WORKER_BINDING", "unexpected_wrap"));
    }
    // This normal worker contract still binds an unsigned Shanghai plan. A
    // signed OP receipt needs its own authenticated envelope/attribute source.
    if commitment
        .approval_sequence
        .as_ref()
        .is_some_and(|s| s.requires_reset())
        == outcome["allowance_reset"].is_null()
        || commitment.approval_sequence.is_some() == outcome["approval"].is_null()
    {
        return Err(Failure::new(
            "SIMULATION_WORKER_BINDING",
            "unexpected_approval",
        ));
    }
    if outcome.get("op_fees").is_some_and(|v| !v.is_null()) {
        return Err(Failure::new(
            "SIMULATION_WORKER_PROTOCOL",
            "op_execution_not_enabled",
        ));
    }
    if let Some(template) = &commitment.split_receipt {
        let bad = || Failure::new("SIMULATION_WORKER_BINDING", "split_receipt");
        let mut input = template.clone();
        input["outcome"] = outcome.clone();
        let receipt = input["outcome"]
            .as_object_mut()
            .and_then(|v| v.remove("receipt_hash"))
            .ok_or_else(bad)?;
        if outcome["source_fixture_hash"] != template["source_fixture_hash"]
            || outcome["simulator_version"] != template["simulator_version"]
            || receipt != hash(&input).map_err(|_| bad())?
        {
            return Err(bad());
        }
    }
    if let Some(singleton) = &commitment.standalone {
        let invalid = || Failure::new("SIMULATION_WORKER_BINDING", "singleton_receipt");
        let mut typed: xone_simulation::evm_fixture::SimulationOutcome =
            serde_json::from_value(outcome.clone()).map_err(|_| invalid())?;
        let receipt = std::mem::take(&mut typed.receipt_hash);
        let expected = hash(&(
            &commitment.binding_hash,
            &commitment.transaction_context,
            &singleton.budget,
            &typed,
        ))
        .map_err(|_| invalid())?;
        if receipt != expected
            || typed.source_fixture_hash != singleton.fixture_hash
            || typed.simulator_version != singleton.simulator_version
            || typed.signed_transaction_hash != singleton.signed_transaction_hash
            || typed.execution.sender_nonce_before != commitment.transaction_context.nonce
            || typed.execution.sender_nonce_before.checked_add(1)
                != Some(typed.execution.sender_nonce_after)
        {
            return Err(invalid());
        }
    }
    let gas = outcome["execution"]["gas_used"]
        .as_u64()
        .ok_or_else(|| Failure::new("SIMULATION_WORKER_PROTOCOL", "receipt"))?;
    let model = xone_execution_preparation::evm_native_cost::measured_native_cost(
        gas,
        commitment.transaction_context.gas_limit,
        &commitment.execution_base_fee,
        &commitment.transaction_context.gas_price,
        commitment
            .transaction_context
            .max_priority_fee_per_gas
            .as_ref(),
    )
    .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "fees"))?;
    let wrapped = if let Some(binding) = &commitment.wrap {
        let bad = || Failure::new("SIMULATION_WRAP_RECEIPT", "wrap_fees");
        let receipt: xone_simulation::evm_fixture::WrapReceipt =
            serde_json::from_value(outcome["wrap"].clone()).map_err(|_| bad())?;
        let swap: NativeFeeMeasurements =
            serde_json::from_value(outcome["native_fees"].clone()).map_err(|_| bad())?;
        if outcome["balances"]["caller_sell_before"] != json!(receipt.token_after)
            || (outcome["matches_plan"] == true
                && outcome["actual_input_consumed"] != json!(receipt.token_after))
        {
            return Err(bad());
        }
        Some((binding, receipt, swap))
    } else {
        None
    };
    let approval = if let Some(seq) = &commitment.approval_sequence {
        let bad = || Failure::new("SIMULATION_APPROVAL_SEQUENCE_RECEIPT", "approval_fees");
        let receipt: xone_simulation::evm_fixture::ApprovalReceipt =
            serde_json::from_value(outcome["approval"].clone()).map_err(|_| bad())?;
        let swap: NativeFeeMeasurements =
            serde_json::from_value(outcome["native_fees"].clone()).map_err(|_| bad())?;
        let mut receipts = Vec::new();
        if seq.requires_reset() {
            receipts.push(
                serde_json::from_value(outcome["allowance_reset"].clone()).map_err(|_| bad())?,
            );
        }
        receipts.push(receipt);
        let audited = seq
            .audit(
                &receipts,
                wrapped
                    .as_ref()
                    .map(|(binding, r, _)| binding.changed_accounts(r)),
                &swap,
            )
            .map_err(|_| bad())?;
        Some((
            receipts.into_iter().zip(audited).collect::<Vec<_>>(),
            swap.caller_before,
            swap.coinbase_before,
        ))
    } else {
        None
    };
    let before = approval
        .as_ref()
        .map(|(_, caller, _)| caller)
        .or_else(|| wrapped.as_ref().map(|(_, r, _)| &r.payer_after))
        .or(commitment.caller_native_before.as_ref())
        .ok_or_else(|| Failure::new("SIMULATION_WORKER_PROTOCOL", "native_fee_funding"))?;
    xone_execution_preparation::evm_native_cost::validate_maximum_funding(&model, before)
        .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "native_fee_funding"))?;
    let mut payer_net_debit = Value::Null;
    let mut returned_priority = Value::Null;
    let mut native_swap_principal = Amount::zero();
    let mut balance_reconciliation =
        json!({"status":"UNAVAILABLE","reason":"LEGACY_NATIVE_BALANCES_NOT_REPORTED"});
    if commitment
        .transaction_context
        .max_priority_fee_per_gas
        .is_some()
        || outcome.get("native_fees").is_some_and(|v| !v.is_null())
    {
        let native: NativeFeeMeasurements = serde_json::from_value(outcome["native_fees"].clone())
            .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "fees"))?;
        if before != &native.caller_before
            || approval
                .as_ref()
                .map(|(_, _, c)| c)
                .or_else(|| wrapped.as_ref().map(|(_, _, s)| &s.coinbase_before))
                .or(commitment.coinbase_native_before.as_ref())
                != Some(&native.coinbase_before)
            || native.effective_gas_price != model.effective_gas_price
            || native.execution_fee != model.execution_fee
            || native.base_fee_burned != model.base_fee_burned
            || native.priority_fee_paid != model.priority_fee_paid
        {
            return Err(Failure::new("SIMULATION_WORKER_PROTOCOL", "fees"));
        }
        let account = |value: &str| {
            if value.len() != 42 || !value.starts_with("0x") {
                return Err(Failure::new(
                    "SIMULATION_WORKER_PROTOCOL",
                    "native_fee_balances",
                ));
            }
            hex::decode(&value[2..])
                .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "native_fee_balances"))
        };
        if commitment.standalone.is_none() && commitment.transaction.value != Amount::zero() {
            return Err(Failure::new(
                "SIMULATION_WORKER_PROTOCOL",
                "native_fee_balances",
            ));
        }
        let same =
            account(&commitment.transaction.from)? == account(&commitment.execution_coinbase)?;
        let mut balances = xone_execution_preparation::evm_native_cost::NativeBalances {
            payer_before: native.caller_before,
            payer_after: native.caller_after,
            beneficiary_before: native.coinbase_before,
            beneficiary_after: native.coinbase_after,
        };
        if let Some(singleton) = &commitment.standalone {
            use xone_domain::singleton::ZERO_ADDRESS;
            let invalid =
                || Failure::new("SIMULATION_WORKER_PROTOCOL", "singleton_native_balances");
            let maximum =
                Amount::checked(&model.gas_limit_reserve.0 + &commitment.transaction.value.0)
                    .map_err(|_| invalid())?;
            if balances.payer_before < maximum {
                return Err(invalid());
            }
            if singleton.context.sell_token == ZERO_ADDRESS {
                let spent: Amount =
                    serde_json::from_value(outcome["actual_input_consumed"].clone())
                        .map_err(|_| invalid())?;
                if spent > commitment.transaction.value {
                    return Err(invalid());
                }
                balances.payer_after =
                    Amount::checked(&balances.payer_after.0 + &spent.0).map_err(|_| invalid())?;
                if same {
                    balances.beneficiary_after =
                        Amount::checked(&balances.beneficiary_after.0 + &spent.0)
                            .map_err(|_| invalid())?;
                }
                native_swap_principal = spent;
            }
            if singleton.context.buy_token == ZERO_ADDRESS {
                let bought: Amount = serde_json::from_value(outcome["actual_buy_amount"].clone())
                    .map_err(|_| invalid())?;
                let recipient = account(&singleton.context.recipient)?;
                for (owner, after) in [
                    (&commitment.transaction.from, &mut balances.payer_after),
                    (
                        &commitment.execution_coinbase,
                        &mut balances.beneficiary_after,
                    ),
                ] {
                    if account(owner)? == recipient {
                        if *after < bought {
                            return Err(invalid());
                        }
                        *after = Amount::checked(&after.0 - &bought.0).map_err(|_| invalid())?;
                    }
                }
            }
        }
        let payer_cost = xone_execution_preparation::evm_native_cost::audited_payer_cost(
            &model, &balances, same,
        )
        .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "native_fee_balances"))?;
        payer_net_debit = serde_json::to_value(&payer_cost.net_native_debit)
            .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "native_fee_balances"))?;
        returned_priority = serde_json::to_value(&payer_cost.priority_returned_to_payer)
            .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "native_fee_balances"))?;
        let scope = if commitment
            .standalone
            .as_ref()
            .is_some_and(|entry| entry.simulator_version == SINGLETON_SIMULATOR_VERSION)
        {
            "BOUND_SINGLETON_TRANSACTION_AFTER_SWAP_TRANSFERS"
        } else {
            "ZERO_VALUE_BOUND_ERC20_TRANSACTION"
        };
        balance_reconciliation = json!({"status":"MATCHED","scope":scope,
            "caller":commitment.transaction.from,"coinbase":commitment.execution_coinbase,"sameAccount":same});
    }
    let mut costs = json!({
        "schemaVersion":1,"modelVersion":xone_execution_preparation::evm_native_cost::VERSION,
        "chainKey":commitment.transaction.chain_key,"bindingHash":commitment.binding_hash,
        "scope":"DECLARED_LOCAL_EVM_TRANSACTION","authority":"PROVIDED_LOCAL_STATE",
        "gasUnits":gas.to_string(),"gasNative":model.execution_fee,
        "nativeUnit":"EVM_NATIVE_ATOMS","balanceReconciliation":balance_reconciliation,
        "gasPriceNativePerUnit":model.effective_gas_price,
        "maxExecutionReserveNative":model.gas_limit_reserve,
        "reserveHeadroomNative":Amount::checked(&model.gas_limit_reserve.0 - &model.execution_fee.0)
            .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "fees"))?,
        "feeBreakdown":[{"kind":"EVM_EXECUTION","amountNative":model.execution_fee,
            "parts":{"baseFeeBurnedNative":model.base_fee_burned,"priorityFeeNative":model.priority_fee_paid}}],
        "nativeKnownSubtotal":model.execution_fee,"nativeKnownSubtotalKind":"GROSS_EXECUTION_CHARGE",
        "payerCostModelVersion":xone_execution_preparation::evm_native_cost::PAYER_COST_VERSION,
        "payerNetNativeDebit":payer_net_debit,"priorityReturnedToPayerNative":returned_priority,
        "maximumFundingAdmission":"SOURCE_BALANCE_COVERS_BOUND_GAS_RESERVE",
        "totalNativeEstimate":Value::Null,
        "l1DataNative":Value::Null,"approvalNative":Value::Null,
        "netBuyAmountEstimate":Value::Null,"netSellAmountEstimate":Value::Null,
        "missingComponents":["CHAIN_SPECIFIC_DATA_OR_OTHER_NATIVE_FEES","ADDITIONAL_APPROVAL_OR_FUNDING_OPERATIONS","TRUSTED_TOKEN_PRICE_CONVERSION"],
        "unavailableReason":"COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE",
        "deductedFromQuoteOutput":false,"chainFeeCompleteness":"LOCAL_EVM_ONLY"
    });
    if outcome["simulator_version"] == ARBITRUM_V3_SIMULATOR_VERSION {
        costs["executionModel"] = "ARBITRUM_ONE_V3_LOCAL_EVM_ESTIMATE".into();
    }
    if let Some(requirement) = &commitment.approval {
        let phase = match commitment.standalone.as_ref().and_then(StandaloneCommitment::allowance_phase) {
            Some(phase) => Some(phase),
            _ if commitment.split_executor.is_some() => Some("split_caller_allowance_before"),
            _ => commitment.wrap.as_ref().map(|_| "direct_caller_allowance_before"),
        };
        let allowance = phase
            .map(|p| requirement.observed_allowance(&outcome, p))
            .transpose()
            .map_err(|e| Failure::new(&e.0, "caller_allowance"))?;
        if let Some(w) = &commitment.wrap {
            if allowance.as_ref() != Some(&w.allowance) {
                return Err(Failure::new(
                    "SIMULATION_APPROVAL_OBSERVATION",
                    "source_allowance",
                ));
            }
        }
        let mut evidence = requirement.disclose(
            allowance.as_ref(),
            &commitment.binding_hash,
            if allowance.is_some() {
                "PROVIDED_LOCAL_STATE"
            } else {
                "UNAVAILABLE"
            },
        );
        if outcome["simulator_version"] == PANCAKE_V3_SIMULATOR_VERSION {
            evidence["scope"] = "CALLER_ERC20_ALLOWANCE_FOR_INPUT_LIMIT".into();
        }
        costs["approvalNative"] = evidence["additionalApprovalNative"].clone();
        costs["callerApproval"] = evidence;
    }
    let mut remaining_reserve = model.gas_limit_reserve.clone();
    if !payer_net_debit.is_null() {
        let bad = || Failure::new("SIMULATION_WORKER_PROTOCOL", "sequence_funding");
        let swap_debit: Amount =
            serde_json::from_value(payer_net_debit.clone()).map_err(|_| bad())?;
        let value = &commitment.transaction.value;
        let reserve = Amount::checked(&model.gas_limit_reserve.0 + &value.0).map_err(|_| bad())?;
        let debit = Amount::checked(&swap_debit.0 + &native_swap_principal.0).map_err(|_| bad())?;
        let operations = approval
            .iter()
            .flat_map(|(receipts, _, _)| receipts.iter())
            .map(|(_, (fee, payer))| (&fee.gas_limit_reserve, &payer.net_native_debit))
            .chain(std::iter::once((&reserve, &debit)));
        let (minimum, spent) =
            xone_execution_preparation::evm_native_cost::sequence_funding(operations)
                .map_err(|_| bad())?;
        remaining_reserve = minimum.clone();
        let opening = wrapped
            .as_ref()
            .map(|(_, r, _)| &r.payer_after)
            .or(commitment.caller_native_before.as_ref())
            .ok_or_else(bad)?;
        if opening < &minimum {
            return Err(bad());
        }
        costs["nativeFunding"] = json!({"scope":"DECLARED_ZERO_VALUE_EVM_OPERATIONS", "payer":commitment.transaction.from,
            "bindingHash":commitment.binding_hash, "sourceBalanceNative":opening, "minimumOpeningBalanceNative":minimum,
            "totalNetDebitNative":spent, "additionalNativeRequired":"0"});
        if *value != Amount::zero() {
            costs["maximumFundingAdmission"] =
                "SOURCE_BALANCE_COVERS_BOUND_VALUE_AND_GAS_RESERVE".into();
            let funding = &mut costs["nativeFunding"];
            funding["scope"] = "DECLARED_NATIVE_VALUE_EVM_OPERATIONS".into();
            funding["transactionValueReservedNative"] = json!(value);
            funding["swapPrincipalNative"] = json!(native_swap_principal);
            funding["networkFeeDebitNative"] =
                json!(Amount::checked(&spent.0 - &native_swap_principal.0).map_err(|_| bad())?);
        }
    }
    if let Some((receipts, _, _)) = approval {
        let bad = || Failure::new("SIMULATION_APPROVAL_SEQUENCE_RECEIPT", "approval_fees");
        let sum = |v: &Value, n: &Amount| -> std::result::Result<Value, Failure> {
            let first: Amount = serde_json::from_value(v.clone()).map_err(|_| bad())?;
            Ok(json!(Amount::checked(first.0 + &n.0).map_err(|_| bad())?))
        };
        let sequence = commitment.approval_sequence.as_ref().ok_or_else(bad)?;
        if costs["callerApproval"]["status"] != "APPROVAL_REQUIRED"
            || (costs["callerApproval"]["observedAllowance"] == "0") == sequence.requires_reset()
        {
            return Err(bad());
        }
        costs["approvalNative"] = json!(Amount::zero());
        for (index, (receipt, (extra, payer))) in receipts.into_iter().enumerate() {
            costs["approvalNative"] = sum(&costs["approvalNative"], &extra.execution_fee)?;
            costs["nativeKnownSubtotal"] =
                sum(&costs["nativeKnownSubtotal"], &extra.execution_fee)?;
            costs["payerNetNativeDebit"] =
                sum(&costs["payerNetNativeDebit"], &payer.net_native_debit)?;
            costs["priorityReturnedToPayerNative"] = sum(
                &costs["priorityReturnedToPayerNative"],
                &payer.priority_returned_to_payer,
            )?;
            let kind = if index == 0 && sequence.requires_reset() {
                "CALLER_ALLOWANCE_RESET"
            } else {
                "CALLER_APPROVAL"
            };
            costs["feeBreakdown"].as_array_mut().ok_or_else(bad)?.insert(index,json!({"kind":kind,"amountNative":extra.execution_fee,"parts":{"baseFeeBurnedNative":extra.base_fee_burned,"priorityFeeNative":extra.priority_fee_paid},"gasUnits":receipt.gas_used.to_string(),"effectiveGasPrice":extra.effective_gas_price,"maxExecutionReserveNative":extra.gas_limit_reserve,"blockHash":receipt.block_hash}));
        }
        costs["callerApproval"]["additionalApprovalNative"] = costs["approvalNative"].clone();
        costs["callerApproval"]["postApprovalStatus"] = json!("EXECUTED_IN_LOCAL_SEQUENCE");
        costs["settlementTimestampMs"] = json!(sequence.settlement_ms());
        costs["gasNativeScope"] = json!("SWAP_TRANSACTION");
        costs["scope"] = json!("DECLARED_LOCAL_APPROVAL_AND_SWAP");
        costs["missingComponents"] = json!([
            "CHAIN_SPECIFIC_DATA_OR_OTHER_NATIVE_FEES",
            "ADDITIONAL_FUNDING_OPERATIONS",
            "TRUSTED_TOKEN_PRICE_CONVERSION"
        ]);
    }
    if let Some((binding, receipt, swap)) = wrapped {
        binding
            .audit(&receipt, &swap, &remaining_reserve, &mut costs)
            .map_err(|e| Failure::new(&e.0, "wrap_fees"))?;
    }
    let success = outcome["matches_plan"] == true && outcome["execution"]["status"] == "SUCCESS";
    let level = if commitment
        .standalone
        .as_ref()
        .is_some_and(|value| value.signed_transaction_hash.is_some())
    {
        "LOCAL_SIGNED_EVM_EXECUTED"
    } else {
        "LOCAL_EVM_EXECUTED"
    };
    let mut result = json!({"quoteKind":commitment.quote_kind,"bindingHash":commitment.binding_hash,"bundleHash":bundle_hash,"workerHash":worker_hash,
        "transaction":commitment.transaction,"transactionContext":commitment.transaction_context,"executionBaseFee":commitment.execution_base_fee,"executionCoinbase":commitment.execution_coinbase,"executor":commitment.executor,
        "verification":{"level":level,"success":success,"verified":false},"verified":false,
        "authority":"PROVIDED_LOCAL_STATE","outcome":outcome,
        "fees":{"evmGasUsed":gas,"gasPriceWei":model.effective_gas_price,"evmFeeWei":model.execution_fee,"chainFeeCompleteness":"LOCAL_EVM_ONLY"},"costs":costs});
    if let Some(executor) = &commitment.split_executor {
        result["splitExecutor"] = json!(executor);
    }
    if let Some(limits) = commitment.standalone.as_ref().and_then(|entry| entry.route_limits.as_ref()) {
        result["routeLimits"] = limits.clone();
    }
    Ok(result)
}

struct LimitedWriter(Vec<u8>);
impl Write for LimitedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.0.len().saturating_add(bytes.len()) > MAX_WORKER_INPUT_BYTES {
            return Err(std::io::Error::other("input limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
async fn cancelled(flag: Arc<AtomicBool>) {
    while !flag.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}
async fn read_limited(
    reader: impl AsyncRead + Unpin,
    cap: usize,
    code: &'static str,
) -> std::result::Result<Vec<u8>, Failure> {
    let mut reader = reader.take(cap as u64 + 1);
    let mut output = Vec::new();
    reader
        .read_to_end(&mut output)
        .await
        .map_err(|_| Failure::new("SIMULATION_WORKER_IO", "read"))?;
    if output.len() > cap {
        return Err(Failure::new(code, "read"));
    }
    Ok(output)
}
async fn run_process(
    mut command: Command,
    input: Vec<u8>,
    deadline: Instant,
    cancellation: Arc<AtomicBool>,
    stamp: Option<std::fs::Metadata>,
) -> std::result::Result<Vec<u8>, Failure> {
    if input.len() > MAX_WORKER_INPUT_BYTES {
        return Err(Failure::new("SIMULATION_WORKER_INPUT_LIMIT", "write"));
    }
    // OS process creation can block (for example while validating a large image
    // on macOS). Keep it off the reactor. The owned job still awaits this handle,
    // and checks its cancellation/deadline immediately after the child exists.
    #[cfg(unix)]
    let spawn_cancelled = cancellation.clone();
    let mut child = tokio::task::spawn_blocking(move || {
        // A concurrent digest may finish before request preparation. Reject
        // changes since the start of that full-file read, just before spawn.
        #[cfg(unix)]
        if let Some(before) = stamp {
            use std::os::unix::fs::MetadataExt;
            let key = |m: &std::fs::Metadata| {
                (
                    m.dev(),
                    m.ino(),
                    m.mode(),
                    m.len(),
                    m.ctime(),
                    m.ctime_nsec(),
                    m.mtime(),
                    m.mtime_nsec(),
                )
            };
            let current = std::fs::symlink_metadata(command.as_std().get_program());
            if !current.is_ok_and(|m| key(&m) == key(&before)) {
                return Err(Failure::new("SIMULATION_WORKER_IDENTITY", "identity"));
            }
            if spawn_cancelled.load(Ordering::Acquire) {
                return Err(Failure::new("SIMULATION_CANCELLED", "spawn"));
            }
            if Instant::now() >= deadline {
                return Err(Failure::new("SIMULATION_TIMEOUT", "spawn"));
            }
        }
        #[cfg(not(unix))]
        let _ = stamp;
        command
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|_| Failure::new("SIMULATION_WORKER_SPAWN", "spawn"))
    })
    .await
    .map_err(|_| Failure::new("SIMULATION_WORKER_SPAWN", "spawn"))??;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let result = {
        let work = async {
            let write = async {
                stdin
                    .write_all(&input)
                    .await
                    .map_err(|_| Failure::new("SIMULATION_WORKER_IO", "write"))?;
                drop(stdin);
                Ok(())
            };
            let wait = async {
                child
                    .wait()
                    .await
                    .map_err(|_| Failure::new("SIMULATION_WORKER_IO", "wait"))
            };
            let (_, output, _, status) = tokio::try_join!(
                write,
                read_limited(
                    stdout,
                    MAX_WORKER_OUTPUT_BYTES,
                    "SIMULATION_WORKER_OUTPUT_LIMIT"
                ),
                read_limited(stderr, MAX_STDERR, "SIMULATION_WORKER_STDERR_LIMIT"),
                wait
            )?;
            if !status.success() {
                return Err(Failure::new("SIMULATION_WORKER_EXIT", "exit"));
            }
            Ok(output)
        };
        tokio::select! {
            value = work => value,
            _ = tokio::time::sleep_until(deadline.into()) => Err(Failure::new("SIMULATION_TIMEOUT", "execute")),
            _ = cancelled(cancellation) => Err(Failure::new("SIMULATION_CANCELLED", "execute")),
        }
    };
    if result.is_err() {
        let _ = child.start_kill();
        child
            .wait()
            .await
            .map_err(|_| Failure::new("SIMULATION_WORKER_REAP", "cleanup"))?;
    }
    result
}
#[derive(Debug)]
struct Decoded {
    outcome: Value,
    prepared: Option<xone_simulation::prepared_evm::PreparedSimulation>,
}
fn decode_response(bytes: &[u8], worker_hash: &str) -> std::result::Result<Decoded, Failure> {
    let response: WorkerResponse = serde_json::from_slice(bytes)
        .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "response"))?;
    if response.protocol != WORKER_PROTOCOL || response.worker_binary_sha256 != worker_hash {
        return Err(Failure::new("SIMULATION_WORKER_IDENTITY", "response"));
    }
    match (response.outcome, response.prepared, response.error) {
        (Some(outcome), None, None) => Ok(Decoded {
            outcome: serde_json::to_value(outcome)
                .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "response"))?,
            prepared: None,
        }),
        (None, Some(prepared), None) => {
            let mut value = serde_json::to_value(&prepared)
                .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "response"))?;
            value
                .as_object_mut()
                .ok_or_else(|| Failure::new("SIMULATION_WORKER_PROTOCOL", "response"))?
                .remove("commitment_hash");
            if hash(&value).map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "response"))?
                != prepared.commitment_hash
            {
                return Err(Failure::new("SIMULATION_WORKER_PROTOCOL", "preparation"));
            }
            Ok(Decoded {
                outcome: serde_json::to_value(&prepared.simulation)
                    .map_err(|_| Failure::new("SIMULATION_WORKER_PROTOCOL", "response"))?,
                prepared: Some(prepared),
            })
        }
        (None, None, Some(error)) => Err(Failure {
            code: serde_json::to_value(error.code)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_else(|| "SIMULATION_WORKER_PROTOCOL".into()),
            phase: error.phase.chars().take(64).collect(),
            usage: serde_json::to_value(error.usage).ok(),
        }),
        _ => Err(Failure::new("SIMULATION_WORKER_PROTOCOL", "response")),
    }
}

#[cfg(test)]
#[derive(Clone)]
struct TestLaunch {
    mode: String,
    pid_file: Option<PathBuf>,
}
#[cfg(test)]
impl TestLaunch {
    fn command(&self) -> Command {
        let script = match self.mode.as_str() {
            "lifecycle-sleep" | "http-cancellation" => {
                Some(r#"printf '%s' "$$" > "$1"; exec /bin/sleep 30"#)
            }
            "lifecycle-stdout" => Some(
                r#"printf '%s' "$$" > "$1"; exec /bin/dd if=/dev/zero bs=1024 count=1025 2>/dev/null"#,
            ),
            "lifecycle-stderr" => {
                Some(r#"printf '%s' "$$" > "$1"; exec /bin/dd if=/dev/zero bs=1024 count=65 1>&2"#)
            }
            "lifecycle-exit" => Some(r#"printf '%s' "$$" > "$1"; exit 7"#),
            _ => None,
        };
        if let Some(script) = script {
            // Lifecycle assertions start at a real, immediately owned PID.
            // They do not measure OS validation of the large Rust test image;
            // protocol/identity and actual EVM worker tests cover that boundary.
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script, "xone-owned-worker"]);
            command.arg(self.pid_file.as_ref().expect("owned worker PID path"));
            return command;
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "local_simulation::tests::worker_probe",
                "--ignored",
                "--nocapture",
            ])
            .env("XONE_PRIVATE_SIMULATION_PROBE_MODE", &self.mode);
        if let Some(path) = &self.pid_file {
            command.env("XONE_PRIVATE_SIMULATION_PID_FILE", path);
        }
        command
    }
}

#[cfg(test)]
#[path = "../../execution-preparation/tests/support/evm_rpc_fixture.rs"]
mod execution_source;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_worker_requires_the_pinned_sibling_without_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let router = dir.path().join("dex-router");
        std::fs::write(&router, b"router image").unwrap();
        let default = resolve_worker(router.clone(), None).unwrap();
        assert_eq!(
            default,
            (router.clone(), executable_sha256(&router).unwrap())
        );
        let worker = dir
            .path()
            .join(format!("xone-evm-worker{}", std::env::consts::EXE_SUFFIX));
        let resolve = |pin: &str| resolve_worker(router.clone(), Some(pin));
        assert!(resolve(&default.1).is_err());
        std::fs::write(&worker, b"worker image").unwrap();
        let digest = executable_sha256(&worker).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert!(resolve(&digest).is_err());
            std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        assert!(resolve(&default.1).is_err());
        assert_eq!(resolve(&digest).unwrap(), (worker.clone(), digest.clone()));
        std::fs::write(&worker, b"changed image").unwrap();
        assert!(worker_digest(&worker, Some(&digest)).is_err());
        #[cfg(unix)]
        {
            let target = dir.path().join("other");
            std::fs::rename(&worker, &target).unwrap();
            std::os::unix::fs::symlink(&target, &worker).unwrap();
            assert!(resolve(&executable_sha256(&target).unwrap()).is_err());
        }
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn explicit_worker_rechecks_the_hashed_file_and_cancellation_at_spawn() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let worker = dir.path().join("worker");
        let replacement = dir.path().join("replacement");
        let marker = dir.path().join("started");
        let script = b"#!/bin/sh\n: > \"$1\"\n";
        for path in [&worker, &replacement] {
            std::fs::write(path, script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let digest = executable_sha256(&worker).unwrap();
        let (_, stamp) = worker_digest(&worker, Some(&digest)).unwrap();
        let run = |cancelled| {
            let mut command = Command::new(&worker);
            command.arg(&marker);
            run_process(
                command,
                Vec::new(),
                Instant::now() + Duration::from_secs(5),
                Arc::new(AtomicBool::new(cancelled)),
                stamp.clone(),
            )
        };
        assert_eq!(run(true).await.unwrap_err().code, "SIMULATION_CANCELLED");
        assert!(!marker.exists());
        run(false).await.unwrap();
        std::fs::remove_file(&marker).unwrap();
        std::fs::rename(&replacement, &worker).unwrap();
        assert_eq!(
            run(false).await.unwrap_err().code,
            "SIMULATION_WORKER_IDENTITY"
        );
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn supervisor_hard_deadline_reaps_child() {
        // Measure termination/reap, not macOS validation of a large newly linked
        // test executable. Lifecycle probes use tiny owned children; the
        // evm-execution smoke separately checks the actual binary/protocol.
        // This child reports its exact owned PID before blocking.
        let pid = pid_path();
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args([
            "-c",
            r#"printf '%s' "$$" > "$1"; exec /bin/sleep 30"#,
            "xone-worker-timeout",
        ]);
        command.arg(&pid);
        let started = std::time::Instant::now();
        let error = run_process(
            command,
            Vec::new(),
            started + std::time::Duration::from_millis(50),
            std::sync::Arc::default(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, "SIMULATION_TIMEOUT");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_reaped(&pid);
    }

    fn pid_path() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "xone-api-worker-{}-{}.pid",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    }
    fn use_owned_cancellation_worker(api: &mut crate::Api, pid: PathBuf) {
        let worker = Arc::get_mut(api.local_simulation.as_mut().unwrap()).unwrap();
        // The cancellation probe actually launches this tiny executable. Keep
        // its real identity guard, rather than timing a debug Rust image hash
        // before the owned child exists. Real Rust worker checks stay separate.
        worker.worker_path = PathBuf::from("/bin/sh");
        worker.worker_sha256 = executable_sha256(&worker.worker_path).unwrap();
        worker.test_launch = Some(TestLaunch {
            mode: "http-cancellation".into(),
            pid_file: Some(pid),
        });
    }
    fn assert_reaped(path: &std::path::Path) {
        if let Ok(pid) = std::fs::read_to_string(path) {
            assert!(
                !std::process::Command::new("/bin/kill")
                    .args(["-0", &pid])
                    .stderr(Stdio::null())
                    .status()
                    .unwrap()
                    .success(),
                "worker {pid} remains alive"
            );
            std::fs::remove_file(path).unwrap();
        }
    }
    #[tokio::test]
    async fn supervisor_enforces_stdout_stderr_caps_and_child_exit() {
        for (mode, expected) in [
            ("lifecycle-stdout", "SIMULATION_WORKER_OUTPUT_LIMIT"),
            ("lifecycle-stderr", "SIMULATION_WORKER_STDERR_LIMIT"),
            ("lifecycle-exit", "SIMULATION_WORKER_EXIT"),
        ] {
            let pid = pid_path();
            let launch = TestLaunch {
                mode: mode.into(),
                pid_file: Some(pid.clone()),
            };
            let error = run_process(
                launch.command(),
                Vec::new(),
                Instant::now() + Duration::from_secs(10),
                Arc::default(),
                None,
            )
            .await
            .unwrap_err();
            assert_eq!(error.code, expected);
            assert_reaped(&pid);
        }
    }
    #[tokio::test]
    async fn supervisor_cancellation_interrupts_blocked_stdin_and_reaps() {
        let pid = pid_path();
        let flag = Arc::new(AtomicBool::new(false));
        let cancel = flag.clone();
        let launch = TestLaunch {
            mode: "lifecycle-sleep".into(),
            pid_file: Some(pid.clone()),
        };
        let task = tokio::spawn(run_process(
            launch.command(),
            vec![0; 1024 * 1024],
            Instant::now() + Duration::from_secs(10),
            flag,
            None,
        ));
        let deadline = Instant::now() + Duration::from_secs(8);
        while !pid.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(pid.exists(), "child did not start");
        cancel.store(true, Ordering::Release);
        assert_eq!(
            task.await.unwrap().unwrap_err().code,
            "SIMULATION_CANCELLED"
        );
        assert_reaped(&pid);
    }
    #[test]
    fn protocol_identity_shape_and_error_redaction_are_enforced() {
        let error = json!({"code":"SIMULATION_DEADLINE","phase":"swap","detail":"private stderr, code and state must not leak","usage":{"reads":0,"read_bytes":0,"instructions":0,"input_bytes":0,"gas_used":0,"executions":0}});
        let response = json!({"protocol":WORKER_PROTOCOL,"worker_binary_sha256":"expected","outcome":null,"error":error});
        let failure =
            decode_response(&serde_json::to_vec(&response).unwrap(), "expected").unwrap_err();
        assert_eq!(failure.code, "SIMULATION_DEADLINE");
        assert_eq!(failure.phase, "swap");
        assert!(!format!("{failure:?}").contains("private stderr"));
        for case in ["protocol", "hash", "no_result", "unknown", "malformed"] {
            let mut value = response.clone();
            match case {
                "protocol" => value["protocol"] = "wrong/1".into(),
                "hash" => value["worker_binary_sha256"] = "other".into(),
                "no_result" => value["error"] = Value::Null,
                "unknown" => value["extra"] = true.into(),
                _ => (),
            }
            let bytes = if case == "malformed" {
                b"not json".to_vec()
            } else {
                serde_json::to_vec(&value).unwrap()
            };
            assert!(decode_response(&bytes, "expected").is_err(), "{case}");
        }
    }
    #[test]
    fn serialization_input_cap_is_enforced_before_spawn() {
        let mut writer = LimitedWriter(vec![0; MAX_WORKER_INPUT_BYTES]);
        assert!(writer.write_all(&[1]).is_err());
    }

    fn outcome(status: &str, matches_plan: bool) -> Value {
        json!({"verified":false,"authority":"PROVIDED_LOCAL_STATE","plan_validation":"BOUND", "execution":{"status":status,"gas_used":21000,"gas_refunded":0,"output":"0x","return_classification":"test","halt_reason":null,"sender_nonce_before":0,"sender_nonce_after":1,"post_state_digest":"digest"},"matches_plan":matches_plan,"balances":{"caller_sell_before":"1","caller_sell_after":"0","recipient_buy_before":"0","recipient_buy_after":"1"},"actual_input_consumed":"1","refund":"0","actual_buy_amount":"1","observations":[],"usage":{"reads":0,"read_bytes":0,"instructions":0,"input_bytes":0,"gas_used":21000,"executions":1},"source_fixture_hash":"fixture","simulator_version":"test-only","receipt_hash":"receipt"})
    }
    fn diagnostic_commitment(gas_price: &str) -> ExecutionCommitment {
        ExecutionCommitment {
            op: None,
            standalone: None,
            binding_hash: "binding".into(),
            quote_kind: "EXACT_IN",
            expected_preparation: None,
            transaction: Transaction {
                chain_key: "evm:31337".into(),
                from: "0x0000000000000000000000000000000000000011".into(),
                to: "0x0000000000000000000000000000000000000022".into(),
                data: "0x38ed1739".into(),
                value: Amount::zero(),
            },
            transaction_context: TransactionContext {
                nonce: 7,
                gas_limit: 1_000_000,
                gas_price: gas_price.parse().unwrap(),
                max_priority_fee_per_gas: None,
                chain_id: 31337,
            },
            execution_base_fee: "1".parse().unwrap(),
            execution_coinbase: "0x0000000000000000000000000000000000000033".into(),
            caller_native_before: Some("1000000000000000000000000000000".parse().unwrap()),
            coinbase_native_before: Some(Amount::zero()),
            approval: None,
            approval_sequence: None,
            wrap: None,
            split_receipt: None,
            split_executor: None,
            executor: json!(ExecutorIdentity {
                target: "0x0000000000000000000000000000000000000022".into(),
                code_sha256: "ab".repeat(32),
                factory: "0x0000000000000000000000000000000000000033".into(),
                factory_code_sha256: "cd".repeat(32),
                adapter_version: "uniswap-v2-router02/1.1.0-beta.0".into(),
            }),
        }
    }
    #[test]
    fn split_receipt_rejects_other_bank_mode_and_modified_fees() {
        let mut commitment = diagnostic_commitment("2");
        let mut result = outcome("SUCCESS", true);
        let template = json!({"bound":{"kind":"EXACT_IN"}, "source_fixture_hash":"fixture", "simulator_version":"test-only"});
        let mut hashed = template.clone();
        result.as_object_mut().unwrap().remove("receipt_hash");
        hashed["outcome"] = result.clone();
        result["receipt_hash"] = json!(hash(&hashed).unwrap());
        commitment.split_receipt = Some(template.clone());
        assert!(diagnostic_response(result.clone(), &commitment, "bundle", "worker").is_ok());
        for field in ["source_fixture_hash", "bound", "simulator_version"] {
            let mut different = template.clone();
            different[field] = json!("other");
            commitment.split_receipt = Some(different);
            assert!(diagnostic_response(result.clone(), &commitment, "bundle", "worker").is_err());
        }
        commitment.split_receipt = Some(template);
        result["execution"]["gas_used"] = json!(21001);
        assert!(diagnostic_response(result, &commitment, "bundle", "worker").is_err());
    }
    #[test]
    fn normal_shanghai_worker_rejects_unbound_op_fee_receipts() {
        let mut value = outcome("SUCCESS", true);
        value["op_fees"] =
            json!({"transaction_hash":"different","chain_cost":{"gross_charge":"0"}});
        let rejected = diagnostic_response(
            value,
            &diagnostic_commitment("2000000000"),
            "bundle",
            "worker",
        );
        assert!(rejected.is_err());
    }
    #[test]
    fn actual_success_and_fee_token_mismatch_never_claim_verified_or_full_chain_fees() {
        for (status, matched, success) in [
            ("SUCCESS", true, true),
            ("SUCCESS", false, false),
            ("REVERT", false, false),
            ("HALT", false, false),
        ] {
            let value = diagnostic_response(
                outcome(status, matched),
                &diagnostic_commitment("2000000000"),
                "bundle",
                "worker",
            )
            .unwrap();
            assert_eq!(value["verification"]["success"], success);
            assert_eq!(value["verified"], false);
            assert_eq!(value["authority"], "PROVIDED_LOCAL_STATE");
            assert_eq!(value["fees"]["evmFeeWei"], "42000000000000");
            assert_eq!(value["fees"]["chainFeeCompleteness"], "LOCAL_EVM_ONLY");
        }
        let mut forged = outcome("SUCCESS", true);
        forged["verified"] = true.into();
        let response = json!({"protocol":WORKER_PROTOCOL,"worker_binary_sha256":"expected","outcome":forged,"error":null});
        assert!(decode_response(&serde_json::to_vec(&response).unwrap(), "expected").is_err());
    }

    #[test]
    fn dynamic_fee_api_reports_measured_effective_price_and_rejects_inconsistent_fees() {
        for (cap, tip, price) in [("10", "2", "3"), ("2", "2", "2"), ("1", "0", "1")] {
            let mut commitment = diagnostic_commitment(cap);
            commitment.transaction_context.gas_limit = 100000;
            commitment.caller_native_before = Some("1000000".parse().unwrap());
            commitment.transaction_context.max_priority_fee_per_gas = Some(tip.parse().unwrap());
            let mut value = outcome("SUCCESS", true);
            let price: u64 = price.parse().unwrap();
            value["native_fees"] = json!({"caller_before":"1000000","caller_after":(1000000 - 21000*price).to_string(),
                "coinbase_before":"0","coinbase_after":(21000*(price-1)).to_string(),
                "effective_gas_price":price.to_string(),"execution_fee":(21000*price).to_string(),
                "base_fee_burned":"21000","priority_fee_paid":(21000*(price-1)).to_string()});
            let response =
                diagnostic_response(value.clone(), &commitment, "bundle", "worker").unwrap();
            assert_eq!(response["fees"]["gasPriceWei"], price.to_string());
            assert_eq!(response["fees"]["evmFeeWei"], (21000 * price).to_string());
            assert_eq!(response["executionBaseFee"], "1");
            assert_eq!(response["fees"]["chainFeeCompleteness"], "LOCAL_EVM_ONLY");
            for field in [
                "effective_gas_price",
                "execution_fee",
                "base_fee_burned",
                "priority_fee_paid",
            ] {
                let mut changed = value.clone();
                changed["native_fees"][field] = "0".into();
                if value["native_fees"][field] == "0" {
                    changed["native_fees"][field] = "1".into();
                }
                assert!(
                    diagnostic_response(changed, &commitment, "bundle", "worker").is_err(),
                    "{field}"
                );
            }
            value.as_object_mut().unwrap().remove("native_fees");
            assert!(diagnostic_response(value, &commitment, "bundle", "worker").is_err());
        }
    }

    #[test]
    fn native_cost_breakdown_discloses_unknown_components_without_double_counting_or_net_claim() {
        let commitment = diagnostic_commitment("2000000000");
        let value =
            diagnostic_response(outcome("SUCCESS", true), &commitment, "bundle", "worker").unwrap();
        let costs = &value["costs"];
        assert_eq!(
            costs["modelVersion"],
            xone_execution_preparation::evm_native_cost::VERSION
        );
        assert_eq!(costs["gasUnits"], "21000");
        assert_eq!(costs["gasNative"], value["fees"]["evmFeeWei"]);
        assert_eq!(costs["nativeKnownSubtotal"], costs["gasNative"]);
        assert_eq!(costs["feeBreakdown"][0]["amountNative"], costs["gasNative"]);
        assert_eq!(costs["maxExecutionReserveNative"], "2000000000000000");
        assert_eq!(costs["reserveHeadroomNative"], "1958000000000000");
        assert_eq!(costs["balanceReconciliation"]["status"], "UNAVAILABLE");
        assert_eq!(costs["deductedFromQuoteOutput"], false);
        assert_eq!(costs["chainFeeCompleteness"], "LOCAL_EVM_ONLY");
        assert!(costs["l1DataNative"].is_null());
        assert!(costs["approvalNative"].is_null());
        assert!(costs["totalNativeEstimate"].is_null());
        assert!(costs["netBuyAmountEstimate"].is_null());
        assert!(costs["netSellAmountEstimate"].is_null());
        assert_eq!(costs["missingComponents"].as_array().unwrap().len(), 3);
        assert_eq!(costs["bindingHash"], commitment.binding_hash);
        assert_eq!(costs["chainKey"], commitment.transaction.chain_key);
        assert_eq!(value["verified"], false);
    }

    #[test]
    fn native_cost_receipt_cannot_exceed_signed_gas_or_use_invalid_base_price() {
        let mut commitment = diagnostic_commitment("2");
        for gas in [0, 20999, commitment.transaction_context.gas_limit + 1] {
            let mut receipt = outcome("SUCCESS", true);
            receipt["execution"]["gas_used"] = gas.into();
            assert!(diagnostic_response(receipt, &commitment, "bundle", "worker").is_err());
        }
        commitment.execution_base_fee = "3".parse().unwrap();
        assert!(
            diagnostic_response(outcome("SUCCESS", true), &commitment, "bundle", "worker").is_err()
        );
        commitment.execution_base_fee = "1".parse().unwrap();
        let mut receipt = outcome("SUCCESS", true);
        receipt["native_fees"] = json!({"execution_fee":"0"});
        assert!(diagnostic_response(receipt, &commitment, "bundle", "worker").is_err());
    }

    #[test]
    fn dynamic_fee_balance_reconciliation_rejects_changed_measurements_and_handles_alias() {
        for same in [false, true] {
            for base in ["0", "1"] {
                let mut commitment = diagnostic_commitment("10");
                commitment.transaction_context.gas_limit = 100000;
                commitment.execution_base_fee = base.parse().unwrap();
                commitment.transaction_context.max_priority_fee_per_gas =
                    Some("2".parse().unwrap());
                if same {
                    commitment.execution_coinbase = commitment.transaction.from.clone();
                }
                let base: u64 = base.parse().unwrap();
                let before = 1_000_000u64;
                let fee = 21_000 * (base + 2);
                let burn = 21_000 * base;
                let tip = 42_000;
                let (payer_after, coinbase_before, coinbase_after) = if same {
                    (before - burn, before, before - burn)
                } else {
                    (before - fee, 17, 17 + tip)
                };
                commitment.caller_native_before = Some(before.to_string().parse().unwrap());
                commitment.coinbase_native_before =
                    Some(coinbase_before.to_string().parse().unwrap());
                let mut value = outcome("SUCCESS", true);
                value["native_fees"] = json!({"caller_before":before.to_string(),"caller_after":payer_after.to_string(),"coinbase_before":coinbase_before.to_string(),"coinbase_after":coinbase_after.to_string(),"effective_gas_price":(base+2).to_string(),"execution_fee":fee.to_string(),"base_fee_burned":burn.to_string(),"priority_fee_paid":tip.to_string()});
                let result =
                    diagnostic_response(value.clone(), &commitment, "bundle", "worker").unwrap();
                assert_eq!(
                    result["costs"]["balanceReconciliation"]["status"],
                    "MATCHED"
                );
                assert_eq!(
                    result["costs"]["balanceReconciliation"]["sameAccount"],
                    same
                );
                assert_eq!(result["executionCoinbase"], commitment.execution_coinbase);
                assert_eq!(result["costs"]["nativeUnit"], "EVM_NATIVE_ATOMS");
                assert_eq!(
                    result["costs"]["payerNetNativeDebit"],
                    (before - payer_after).to_string()
                );
                assert_eq!(
                    result["costs"]["priorityReturnedToPayerNative"],
                    if same { tip.to_string() } else { "0".into() }
                );
                for field in [
                    "caller_before",
                    "caller_after",
                    "coinbase_before",
                    "coinbase_after",
                ] {
                    let mut changed = value.clone();
                    let n: u64 = changed["native_fees"][field]
                        .as_str()
                        .unwrap()
                        .parse()
                        .unwrap();
                    changed["native_fees"][field] = (n + 1).to_string().into();
                    assert!(
                        diagnostic_response(changed, &commitment, "bundle", "worker").is_err(),
                        "{field} same={same}"
                    );
                }
                for fields in [
                    ["caller_before", "caller_after"],
                    ["coinbase_before", "coinbase_after"],
                ] {
                    let mut changed = value.clone();
                    for field in fields {
                        let n: u64 = changed["native_fees"][field]
                            .as_str()
                            .unwrap()
                            .parse()
                            .unwrap();
                        changed["native_fees"][field] = (n + 1).to_string().into();
                    }
                    assert!(
                        diagnostic_response(changed, &commitment, "bundle", "worker").is_err(),
                        "shifted balances must still bind to original input"
                    );
                }
                let before_commitment = commitment.caller_native_before.take();
                assert!(
                    diagnostic_response(value.clone(), &commitment, "bundle", "worker").is_err()
                );
                commitment.caller_native_before = before_commitment;
                commitment.transaction.value = "1".parse().unwrap();
                assert!(diagnostic_response(value, &commitment, "bundle", "worker").is_err());
            }
        }
    }

    #[test]
    fn legacy_fee_balance_reconciliation_binds_source_and_rejects_shifted_or_forged_native_cost() {
        for same in [false, true] {
            for base in ["0", "1"] {
                let mut commitment = diagnostic_commitment("10");
                commitment.transaction_context.gas_limit = 100000;
                commitment.execution_base_fee = base.parse().unwrap();
                commitment.transaction_context.max_priority_fee_per_gas = None;
                if same {
                    commitment.execution_coinbase = commitment.transaction.from.clone();
                }
                let base: u64 = base.parse().unwrap();
                let before = 1_000_000u64;
                let fee = 21_000 * 10;
                let burn = 21_000 * base;
                let tip = 21_000 * (10 - base);
                let (payer_after, coinbase_before, coinbase_after) = if same {
                    (before - burn, before, before - burn)
                } else {
                    (before - fee, 17, 17 + tip)
                };
                commitment.caller_native_before = Some(before.to_string().parse().unwrap());
                commitment.coinbase_native_before =
                    Some(coinbase_before.to_string().parse().unwrap());
                let mut value = outcome("SUCCESS", true);
                value["native_fees"] = json!({"caller_before":before.to_string(),"caller_after":payer_after.to_string(),"coinbase_before":coinbase_before.to_string(),"coinbase_after":coinbase_after.to_string(),"effective_gas_price":"10","execution_fee":fee.to_string(),"base_fee_burned":burn.to_string(),"priority_fee_paid":tip.to_string()});
                let result =
                    diagnostic_response(value.clone(), &commitment, "bundle", "worker").unwrap();
                assert_eq!(
                    result["costs"]["balanceReconciliation"]["status"],
                    "MATCHED"
                );
                assert_eq!(
                    result["costs"]["balanceReconciliation"]["sameAccount"],
                    same
                );
                assert_eq!(result["executionCoinbase"], commitment.execution_coinbase);
                assert_eq!(result["costs"]["nativeUnit"], "EVM_NATIVE_ATOMS");
                assert_eq!(
                    result["costs"]["payerNetNativeDebit"],
                    (before - payer_after).to_string()
                );
                assert_eq!(
                    result["costs"]["priorityReturnedToPayerNative"],
                    if same { tip.to_string() } else { "0".into() }
                );
                for field in [
                    "effective_gas_price",
                    "execution_fee",
                    "base_fee_burned",
                    "priority_fee_paid",
                ] {
                    let mut changed = value.clone();
                    changed["native_fees"][field] = "1".into();
                    assert!(
                        diagnostic_response(changed, &commitment, "bundle", "worker").is_err(),
                        "{field}"
                    );
                }
                for field in [
                    "caller_before",
                    "caller_after",
                    "coinbase_before",
                    "coinbase_after",
                ] {
                    let mut changed = value.clone();
                    let n: u64 = changed["native_fees"][field]
                        .as_str()
                        .unwrap()
                        .parse()
                        .unwrap();
                    changed["native_fees"][field] = (n + 1).to_string().into();
                    assert!(
                        diagnostic_response(changed, &commitment, "bundle", "worker").is_err(),
                        "{field} same={same}"
                    );
                }
                for fields in [
                    ["caller_before", "caller_after"],
                    ["coinbase_before", "coinbase_after"],
                ] {
                    let mut changed = value.clone();
                    for field in fields {
                        let n: u64 = changed["native_fees"][field]
                            .as_str()
                            .unwrap()
                            .parse()
                            .unwrap();
                        changed["native_fees"][field] = (n + 1).to_string().into();
                    }
                    assert!(
                        diagnostic_response(changed, &commitment, "bundle", "worker").is_err(),
                        "shifted balances must still bind to original input"
                    );
                }
                let before_commitment = commitment.caller_native_before.take();
                assert!(
                    diagnostic_response(value.clone(), &commitment, "bundle", "worker").is_err()
                );
                commitment.caller_native_before = before_commitment;
                commitment.transaction.value = "1".parse().unwrap();
                assert!(diagnostic_response(value, &commitment, "bundle", "worker").is_err());
            }
        }
    }

    #[tokio::test]
    async fn evm_backends_are_loaded_only_for_their_configured_chain() {
        let (legacy, _) = api_with_cached_quote().await;
        let mut config = (*legacy.config).clone();
        let first = legacy.evm_simulation_for("evm:31337").unwrap();
        let mut second_bundle = (*first.bundle).clone();
        let mut second_chain = config.config.chains.iter().find(|c| c.key == "evm:31337").unwrap().clone();
        second_chain.key = "evm:31338".into();
        second_bundle.fixture.state_anchor.chain_key = second_chain.key.clone();
        second_bundle.fixture.execution_environment.chain_id = 31338;
        second_bundle.transaction_context.chain_id = 31338;
        config.config.chains.push(second_chain);

        let mut first_file = tempfile::NamedTempFile::new().unwrap();
        serde_json::to_writer(&mut first_file, &first.bundle.as_ref()).unwrap();
        let mut second_file = tempfile::NamedTempFile::new().unwrap();
        serde_json::to_writer(&mut second_file, &second_bundle).unwrap();
        let sim = &mut config.config.simulation;
        let targets = std::mem::take(&mut sim.allowed_targets);
        sim.state_file.clear();
        for (chain, file) in [("evm:31337", &first_file), ("evm:31338", &second_file)] {
            sim.evm_profiles.insert(chain.into(), xone_config::EvmSimulationProfile {
                state_file: file.path().to_string_lossy().into_owned(),
                pancake_prepared_rpc: false,
                allowed_targets: targets.clone(),
                cancun_verified: false,
                cancun_rpc_state: false,
                prague_verified: false,
                prague_rpc_state: false,
                osaka_verified: false,
                osaka_rpc_state: false,
                native_valuation: None,
            });
        }
        let api = crate::Api::new(config.clone()).unwrap();
        for chain in ["evm:31337", "evm:31338"] {
            assert_eq!(api.evm_simulation_for(chain).unwrap().fixture().state_anchor.chain_key, chain);
        }
        assert!(api.evm_simulation_for("evm:1").is_none());

        config.config.simulation.evm_profiles.get_mut("evm:31338").unwrap().state_file =
            first_file.path().to_string_lossy().into_owned();
        assert_eq!(crate::Api::new(config).err().unwrap().0, "SIMULATION_STATE_CHAIN_MISMATCH");
    }

    #[test]
    fn fee_funding_source_must_cover_maximum_even_with_low_spend_and_legacy_net_stays_unknown() {
        let mut commitment = diagnostic_commitment("10");
        let mut value = outcome("SUCCESS", true);
        // Legacy has no post native measurement, but before is still bound to
        // the serialized worker input and must cover the maximum reserve.
        commitment.caller_native_before = Some("9999999".parse().unwrap());
        assert!(diagnostic_response(value.clone(), &commitment, "bundle", "worker").is_err());
        commitment.caller_native_before = Some("10000000".parse().unwrap());
        let legacy = diagnostic_response(value.clone(), &commitment, "bundle", "worker").unwrap();
        assert!(legacy["costs"]["payerNetNativeDebit"].is_null());
        assert_eq!(
            legacy["costs"]["nativeKnownSubtotalKind"],
            "GROSS_EXECUTION_CHARGE"
        );
        commitment.caller_native_before = None;
        assert!(diagnostic_response(value.clone(), &commitment, "bundle", "worker").is_err());
        commitment.transaction_context.max_priority_fee_per_gas = Some("2".parse().unwrap());
        commitment.execution_base_fee = "0".parse().unwrap();
        commitment.execution_coinbase = commitment.transaction.from.clone();
        commitment.caller_native_before = Some(Amount::zero());
        commitment.coinbase_native_before = Some(Amount::zero());
        value["native_fees"] = json!({"caller_before":"0","caller_after":"0","coinbase_before":"0","coinbase_after":"0","effective_gas_price":"2","execution_fee":"42000","base_fee_burned":"0","priority_fee_paid":"42000"});
        assert!(diagnostic_response(value, &commitment, "bundle", "worker").is_err());
    }

    async fn api_with_cached_quote() -> (crate::Api, String) {
        let corpus: Value =
            serde_json::from_str(include_str!("../../../test/contracts/evm-execution.json"))
                .unwrap();
        let c = &corpus["cases"][0];
        let bundle = json!({"schema_version":1,"fixture":{"schema_version":1,"state_anchor":c["state_anchor"],"execution_environment":c["execution_environment"],"accounts":c["accounts"],"block_hashes":c["block_hashes"]},"executor":c["executor"],"transaction_context":{"nonce":c["transaction_context"]["nonce"],"gas_limit":c["transaction_context"]["gas_limit"].as_u64().expect("native fixture schema: transaction_context.gas_limit must be u64"),"gas_price":c["transaction_context"]["gas_price"],"chain_id":c["transaction_context"]["chain_id"]}});
        let file = pid_path().with_extension("json");
        std::fs::write(&file, serde_json::to_vec(&bundle).unwrap()).unwrap();
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.token = "private-supervisor-test-token".into();
        config.config.routing.max_state_age_ms = 315_360_000_000;
        config.config.routing.max_splits = 1;
        config.config.routing.quote_ttl_ms = 60_000;
        let sim = &mut config.config.simulation;
        sim.backend = "revm-fixture".into();
        sim.rpc_url.clear();
        sim.state_file = file.to_string_lossy().into_owned();
        sim.max_state_bytes = 4 << 20;
        sim.max_instructions = 1_000_000;
        sim.max_memory_bytes = 4 << 20;
        sim.concurrency = 1;
        sim.timeout_ms = 10_000;
        sim.allowed_targets = vec![c["executor"]["target"].as_str().unwrap().into()];
        config
            .config
            .chains
            .iter_mut()
            .find(|c| c.key == "evm:31337")
            .unwrap()
            .genesis_hash = bundle["fixture"]["state_anchor"]["genesis_hash"]
            .as_str()
            .unwrap()
            .into();
        let api = crate::Api::new(config).unwrap();
        let captured = api.local_simulation.as_ref().unwrap().bundle_sha256.clone();
        std::fs::write(&file, b"invalid replacement after capture").unwrap();
        assert_eq!(
            api.local_simulation.as_ref().unwrap().bundle_sha256,
            captured
        );
        assert_eq!(
            api.local_simulation
                .as_ref()
                .unwrap()
                .bundle
                .fixture
                .state_anchor
                .block_hash,
            c["state_anchor"]["block_hash"].as_str().unwrap()
        );
        std::fs::remove_file(file).unwrap();
        let mut snapshot: xone_domain::Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        snapshot.pools = vec![serde_json::from_value(c["pool"].clone()).unwrap()];
        snapshot.reference.block = xone_domain::BlockRef {
            chain_key: "evm:31337".into(),
            number_or_slot: c["state_anchor"]["block_number"].as_u64().unwrap(),
            hash: c["state_anchor"]["block_hash"].as_str().unwrap().into(),
            parent_hash: c["state_anchor"]["parent_hash"].as_str().unwrap().into(),
            timestamp_ms: c["state_anchor"]["timestamp"].as_u64().unwrap() * 1000,
        };
        snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
        snapshot.reference.adapter_set_hash = hash(&vec!["uniswap-v2/1"]).unwrap();
        api.replica.install_baseline(snapshot).unwrap();
        let quote = api.quote(serde_json::from_value(json!({"chainKey":"evm:31337","kind":"EXACT_IN","sellToken":c["token_in"],"buyToken":c["token_out"],"sellAmount":c["amount_in"],"caller":c["transaction"]["from"],"recipient":c["recipient"],"slippageBps":50,"verification":"FAST"})).unwrap()).await.unwrap();
        (api, quote["quoteId"].as_str().unwrap().into())
    }

    #[tokio::test]
    async fn post_execution_freshness_is_rechecked_and_evidence_preserves_quote_data() {
        let (api, id) = api_with_cached_quote().await;
        let cached = api.cache.lock().unwrap()[&id].clone();
        let backend = api.local_simulation.as_ref().unwrap();
        let bound = xone_execution_plan::bind_v2_execution(
            &cached.plan,
            &cached.view.pools,
            backend.bundle.executor.as_ref().unwrap(),
            &api.config.config.simulation.allowed_targets,
        )
        .unwrap();
        let request = WorkerRequest {
            pancake_v3: None,
            mixed: None,
            v3: None,
            trident: None,
            singleton: None,
            direct_wrap: None,
            op_user: None,
            split: None,
            shared_suffix: None,
            shared_prefix: None,
            shared_dag: None,
            protocol: WORKER_PROTOCOL.into(),
            bound: Some(bound),
            exact_out_bound: None,
            prepared: None,
            pools: cached.view.pools.to_vec(),
            allowed_targets: api.config.config.simulation.allowed_targets.clone(),
            fixture: backend.bundle.fixture.clone(),
            transaction_context: backend.bundle.transaction_context.clone(),
            budget: backend.budget.clone(),
            expected_genesis_hash: backend.bundle.fixture.state_anchor.genesis_hash.clone(),
            timeout_ms: 10_000,
        };
        let expected_input = serde_json::to_value(&request).unwrap();
        let prepared = PreparedExecution::from_request(request).unwrap();
        let child_input: Value = serde_json::from_slice(&prepared.input).unwrap();
        assert_eq!(child_input, expected_input);
        let response = diagnostic_response(
            outcome("SUCCESS", true),
            &prepared.commitment,
            "bundle",
            "worker",
        )
        .unwrap();
        let result = crate::publish_simulation(&api, &id, &cached, response.clone())
            .unwrap()
            .0;
        let after = api.cache.lock().unwrap()[&id].clone();
        assert_eq!(after.response, cached.response);
        assert_eq!(result["transaction"], child_input["bound"]["transaction"]);
        assert_eq!(
            result["transactionContext"],
            child_input["transaction_context"]
        );
        assert_eq!(result["executor"], child_input["bound"]["executor"]);
        assert_eq!(result["bindingHash"], child_input["bound"]["binding_hash"]);
        assert_eq!(
            serde_json::to_value(&after.plan).unwrap(),
            serde_json::to_value(&cached.plan).unwrap()
        );
        assert_eq!(after.simulation_evidence, Some(result.clone()));
        use tower::ServiceExt;
        let evidence = api
            .handler()
            .oneshot(
                axum::http::Request::builder()
                    .uri(format!("/internal/quotes/{id}/evidence"))
                    .header("authorization", format!("Bearer {}", api.config.token))
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let evidence: Value = serde_json::from_slice(
            &axum::body::to_bytes(evidence.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(evidence["quote"], *cached.response);
        assert_eq!(
            evidence["execution_plan"],
            serde_json::to_value(&cached.plan).unwrap()
        );
        assert_eq!(evidence["simulation_evidence"], result);
        api.cache.lock().unwrap().get_mut(&id).unwrap().expires = 0;
        assert_eq!(
            crate::publish_simulation(&api, &id, &cached, response.clone())
                .unwrap_err()
                .body["error"],
            "QUOTE_EXPIRED"
        );
        api.cache.lock().unwrap().get_mut(&id).unwrap().expires = cached.expires;
        api.replica.suspend("evm:31337");
        assert_eq!(
            crate::publish_simulation(&api, &id, &cached, response)
                .unwrap_err()
                .body["error"],
            "SNAPSHOT_REORGED"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn http_drop_kills_worker_releases_owned_permit_and_keeps_cache_unlocked() {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;
        let (mut api, id) = api_with_cached_quote().await;
        let pid = pid_path();
        use_owned_cancellation_worker(&mut api, pid.clone());
        let handler = api.handler();
        let request = || {
            Request::builder()
                .method("POST")
                .uri(format!("/v1/quotes/{id}/simulate"))
                .header("authorization", format!("Bearer {}", api.config.token))
                .body(Body::empty())
                .unwrap()
        };
        let task = tokio::spawn(handler.oneshot(request()));
        let deadline = Instant::now() + Duration::from_secs(8);
        while !pid.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        if !pid.exists() && task.is_finished() {
            let response = task.await.unwrap().unwrap();
            let status = response.status();
            let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            panic!(
                "worker request completed before startup: {status} {}",
                String::from_utf8_lossy(&body)
            );
        }
        assert!(pid.exists(), "worker did not start");
        assert!(
            api.cache.try_lock().is_ok(),
            "cache lock held during worker I/O"
        );
        let quote_permit = api.permits.clone().try_acquire_owned().unwrap();
        assert_eq!(
            api.local_simulation
                .as_ref()
                .unwrap()
                .permits
                .available_permits(),
            0
        );
        let busy = api.handler().oneshot(request()).await.unwrap();
        assert_eq!(busy.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(busy.headers()["retry-after"], "1");
        drop(quote_permit);
        task.abort();
        let _ = task.await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while api
            .local_simulation
            .as_ref()
            .unwrap()
            .permits
            .available_permits()
            == 0
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            api.local_simulation
                .as_ref()
                .unwrap()
                .permits
                .available_permits(),
            1
        );
        assert_reaped(&pid);
        assert!(api.cache.lock().unwrap()[&id].simulation_evidence.is_none());
    }

    async fn api_with_exact_out_quote() -> (crate::Api, String) {
        let (bound, pools, rpc, original) = super::execution_source::fixture();
        let file = pid_path().with_extension("state.json");
        let value = json!({"schema_version":1,"fixture":{"schema_version":1,
            "state_anchor":original["state_anchor"],"execution_environment":original["execution_environment"],
            "accounts":original["accounts"],"block_hashes":[]},"executor":rpc.executor,
            "transaction_context":original["transaction_context"]});
        std::fs::write(&file, serde_json::to_vec(&value).unwrap()).unwrap();
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.token = "exact-out-local-api-test-20261117".into();
        config
            .config
            .chains
            .retain(|c| c.key == bound.plan.context.chain_key);
        config.config.chains[0].genesis_hash = rpc.genesis_hash;
        config.config.simulation.backend = "revm-fixture".into();
        config.config.simulation.state_file = file.to_str().unwrap().into();
        config.config.simulation.allowed_targets = vec![bound.executor.target.clone()];
        config.config.simulation.max_state_bytes = 8 * 1024 * 1024;
        config.config.simulation.max_state_reads = 8192;
        config.config.simulation.max_instructions = 2_000_000;
        config.config.simulation.max_memory_bytes = 64 * 1024 * 1024;
        config.config.simulation.concurrency = 1;
        config.config.simulation.max_gas = 15_000_000;
        config.config.simulation.timeout_ms = 10000;
        config.config.routing.max_splits = 1;
        config.config.routing.quote_ttl_ms = 60000;
        let api = crate::Api::new(config).unwrap();
        std::fs::remove_file(file).unwrap();
        api.replica
            .install_baseline(xone_domain::Snapshot {
                reference: bound.plan.snapshot.clone(),
                pools,
                source: "RETAINED_ORIGINAL_BANK".into(),
                history_gaps: vec![],
                history_gap_archive: None,
            })
            .unwrap();
        let quote=api.quote_exact_out(serde_json::from_value(json!({"chainKey":bound.plan.context.chain_key,
            "kind":"EXACT_OUT","sellToken":bound.plan.context.sell_token,"buyToken":bound.plan.context.buy_token,
            "buyAmount":bound.plan.allocation.gross_buy_amount,
            "maxSellAmount":Amount::checked(&bound.plan.allocation.sell_amount.0*2u64).unwrap(),
            "caller":bound.plan.context.caller,"recipient":bound.plan.context.recipient,
            "slippageBps":50,"verification":"FAST"})).unwrap()).await.unwrap();
        (api, quote["quoteId"].as_str().unwrap().into())
    }

    #[tokio::test]
    async fn verified_scope_distinguishes_direct_ordered_and_shared_execution() {
        let (api, id) = api_with_exact_out_quote().await;
        let cached = api.exact_out_cache.lock().unwrap()[&id].clone();
        let mut bundle = (*api.local_simulation.as_ref().unwrap().bundle).clone();
        let first_route = cached.plan.allocation.routes[0].edges.as_slice();
        let first_pool = cached.view.pools.iter().find(|pool| pool.pool_id == first_route[0].pool_id).unwrap();
        let mut alternate = first_pool.clone();
        alternate.pool_id = format!("0x{}", "aa".repeat(20));
        alternate.v2.as_mut().unwrap().factory = format!("0x{}", "bb".repeat(20));
        let mut pools = cached.view.pools.to_vec();
        pools.push(alternate.clone());
        let mut config = (*api.config).clone();
        let mut router = bundle.executor.clone().unwrap();
        router.factory = alternate.v2.as_ref().unwrap().factory.clone();
        let split = ordered_v2::SplitExecutor {
            target: format!("0x{}", "cc".repeat(20)),
            code_sha256: "aa".repeat(32),
            router,
        };
        config.config.simulation.allowed_targets.push(split.target.clone());
        let make_scope = |bundle: &LocalSimulationBundle| {
            crate::quote_verification::VerifiedRouteScope::new(&config, bundle, &pools, true)
        };
        let all_shared_edges = [xone_routing::Edge {
            pool_id: alternate.pool_id.clone(),
            ..first_route[0].clone()
        }];
        let shared_path = all_shared_edges.as_slice();

        let scope = make_scope(&bundle);
        assert!(scope.admits_ordered([first_route].into_iter()));
        assert!(scope.exclusion(&alternate).is_some());
        assert!(!scope.admits_ordered([shared_path].into_iter()));

        bundle.shared_prefix_executor = Some(split.clone());
        let scope = make_scope(&bundle);
        assert!(scope.exclusion(&alternate).is_none());
        assert!(!scope.admits_ordered([shared_path, shared_path].into_iter()));

        bundle.split_executor = Some(split);
        let scope = make_scope(&bundle);
        assert!(scope.admits_ordered([shared_path, shared_path].into_iter()));
        assert!(!scope.admits_ordered([first_route, shared_path].into_iter()));
    }

    #[tokio::test]
    async fn busy_candidate_worker_preserves_fast_quotes_without_reusing_the_fallback() {
        let (mut exact_in_api, exact_in_id) = api_with_cached_quote().await;
        let (mut exact_out_api, exact_out_id) = api_with_exact_out_quote().await;
        let exact_in = exact_in_api.cache.lock().unwrap()[&exact_in_id]
            .plan
            .clone();
        let exact_out = exact_out_api.exact_out_cache.lock().unwrap()[&exact_out_id]
            .plan
            .clone();
        // Cost scoring requires signed prices bound to each fixture's own anchor.
        for (api, context) in [
            (&mut exact_in_api, &exact_in.context),
            (&mut exact_out_api, &exact_out.context),
        ] {
            let backend = api.local_simulation.as_ref().unwrap();
            let (_price_file, valuation) = signed_fixture_prices(
                &backend.fixture().state_anchor,
                &context.sell_token,
                &context.buy_token,
            );
            // The original fixture file was removed after loading. Reopen its
            // captured bytes with the price and search budget already set.
            let state = tempfile::NamedTempFile::new().unwrap();
            serde_json::to_writer(state.as_file(), backend.bundle.as_ref()).unwrap();
            let mut config = api.config.as_ref().clone();
            config.config.simulation.state_file = state.path().to_str().unwrap().into();
            config.config.simulation.candidate_cost_max_plans = 1;
            config.config.simulation.native_valuation = Some(valuation);
            let view = api.replica.view(&context.chain_key).unwrap();
            *api = crate::Api::new(crate::fixture_policy::bind(config)).unwrap();
            api.replica.install_baseline(xone_domain::Snapshot {
                reference: view.reference.clone(),
                pools: view.pools.to_vec(),
                source: view.source.clone(),
                history_gaps: view.history_gaps.clone(),
                history_gap_archive: view.history_gap_archive.clone(),
            }).unwrap();
        }
        // Keep the fixture backend's single permit occupied so cost scoring
        // deterministically sees admission pressure without spawning a worker.
        let _in_permit = exact_in_api
            .local_simulation
            .as_ref()
            .unwrap()
            .permits
            .try_acquire()
            .unwrap();
        let _out_permit = exact_out_api
            .local_simulation
            .as_ref()
            .unwrap()
            .permits
            .try_acquire()
            .unwrap();
        let c = &exact_in.context;
        let bid = json!({"chainKey":c.chain_key,"kind":"EXACT_IN","sellToken":c.sell_token,
            "buyToken":c.buy_token,"sellAmount":exact_in.allocation.sell_amount,"caller":c.caller,
            "recipient":c.recipient,"slippageBps":c.slippage_bps,"verification":"FAST"});
        let c = &exact_out.context;
        let ask = json!({"chainKey":c.chain_key,"kind":"EXACT_OUT","sellToken":c.sell_token,
            "buyToken":c.buy_token,"buyAmount":exact_out.allocation.target_output,
            "maxSellAmount":exact_out.allocation.input_budget,"caller":c.caller,
            "recipient":c.recipient,"slippageBps":c.slippage_bps,"verification":"FAST"});
        let exact_in_quote = exact_in_api
            .quote(serde_json::from_value(bid).unwrap())
            .await
            .unwrap();
        let exact_out_quote = exact_out_api
            .quote_exact_out(serde_json::from_value(ask).unwrap())
            .await
            .unwrap();
        assert_eq!(
            exact_in_quote["grossBuyAmount"],
            json!(exact_in.allocation.gross_buy_amount)
        );
        assert_eq!(
            exact_out_quote["requiredSellAmount"],
            json!(exact_out.allocation.required_input)
        );
        for quote in [exact_in_quote, exact_out_quote] {
            let ranking = &quote["quality"]["costRanking"];
            assert_eq!(quote["verification"]["level"], "INDICATIVE");
            assert_eq!(ranking["costAdjustmentApplied"], false);
            assert_eq!(ranking["unavailableReasons"], json!({"SIMULATION_BUSY":1}));
            assert_eq!(ranking["simulationRetryable"], true);
            assert!(!crate::state_policy::can_reuse_quote(&quote));
        }
    }

    #[tokio::test]
    async fn exact_out_worker_request_selects_one_mode_and_preserves_legacy_wire() {
        let (api, id) = api_with_exact_out_quote().await;
        let cached = api.exact_out_cache.lock().unwrap()[&id].clone();
        let backend = api.local_simulation.as_ref().unwrap();
        let bound = xone_execution_plan::bind_v2_exact_out_execution(
            &cached.plan,
            &cached.view.pools,
            backend.bundle.executor.as_ref().unwrap(),
            &api.config.config.simulation.allowed_targets,
        )
        .unwrap();
        let request = WorkerRequest {
            pancake_v3: None,
            mixed: None,
            v3: None,
            trident: None,
            singleton: None,
            direct_wrap: None,
            op_user: None,
            split: None,
            shared_suffix: None,
            shared_prefix: None,
            shared_dag: None,
            protocol: WORKER_PROTOCOL.into(),
            bound: None,
            exact_out_bound: Some(bound),
            prepared: None,
            pools: cached.view.pools.to_vec(),
            allowed_targets: api.config.config.simulation.allowed_targets.clone(),
            fixture: backend.bundle.fixture.clone(),
            transaction_context: backend.bundle.transaction_context.clone(),
            budget: backend.budget.clone(),
            expected_genesis_hash: backend.bundle.fixture.state_anchor.genesis_hash.clone(),
            timeout_ms: 10000,
        };
        let value = serde_json::to_value(&request).unwrap();
        assert!(value.get("bound").is_none());
        let prepared = PreparedExecution::from_request(request.clone()).unwrap();
        assert_eq!(prepared.commitment.quote_kind, "EXACT_OUT");
        assert!(prepared
            .commitment
            .transaction
            .data
            .starts_with("0x8803dbee"));
        let mut missing = request.clone();
        missing.exact_out_bound = None;
        assert!(PreparedExecution::from_request(missing).is_err());
        let (other, other_id) = api_with_cached_quote().await;
        let other_cached = other.cache.lock().unwrap()[&other_id].clone();
        let other_backend = other.local_simulation.as_ref().unwrap();
        let legacy = xone_execution_plan::bind_v2_execution(
            &other_cached.plan,
            &other_cached.view.pools,
            other_backend.bundle.executor.as_ref().unwrap(),
            &other.config.config.simulation.allowed_targets,
        )
        .unwrap();
        let mut ambiguous = request;
        ambiguous.bound = Some(legacy);
        assert!(PreparedExecution::from_request(ambiguous.clone()).is_err());
        ambiguous.exact_out_bound = None;
        let legacy_value = serde_json::to_value(&ambiguous).unwrap();
        assert!(legacy_value.get("bound").unwrap().is_object());
        assert!(legacy_value.get("exact_out_bound").is_none());
    }

    #[tokio::test]
    async fn historical_op_build_discloses_a_template_fee_reserve() {
        historical_op_fixture(None, None).await;
    }

    #[test]
    fn signed_shared_candidates_keep_separate_audited_evidence() {
        let mut baseline = Some(json!({"bindingHash":"baseline"}));
        let mut nodes = std::collections::BTreeMap::new();
        let mut signed = std::collections::BTreeMap::new();
        let quote = json!({"quality":{
            "sharedPrefix":{"candidateHash":"prefix","basisPlanHash":"basis"},
            "sharedSuffix":{"candidateHash":"suffix","basisPlanHash":"basis"},
            "sharedDag":{"candidateHash":"dag","basisPlanHash":"basis"}
        }});
        for (field, candidate) in [
            ("sharedPrefixCandidateHash", "prefix"),
            ("sharedSuffixCandidateHash", "suffix"),
            ("sharedDagCandidateHash", "dag"),
        ] {
            let mut response = json!({"sharedBasisPlanHash":"basis", "verification":{
                "level":"LOCAL_SIGNED_HISTORICAL_OP_EXECUTED", "success":true
            }});
            response[field] = candidate.into();
            crate::record_simulation_evidence(&response, &quote, &mut baseline, &mut nodes, &mut signed)
                .unwrap_or_else(|_| panic!("evidence rejected for {candidate}"));
            assert_eq!(signed[candidate], response);
            response["sharedBasisPlanHash"] = "other".into();
            assert!(crate::record_simulation_evidence(
                &response, &quote, &mut baseline, &mut nodes, &mut signed,
            ).is_err());
        }
        assert_eq!(signed.len(), 3);
        assert_eq!(baseline, Some(json!({"bindingHash":"baseline"})));
        assert!(nodes.is_empty());
    }

    #[tokio::test]
    #[ignore = "requires a built dex-router simulation worker"]
    async fn signed_op_comparison_uses_actual_execution_and_rollup_fees() {
        let worker = PathBuf::from(std::env::var("XONE_OP_COMPARISON_WORKER").unwrap());
        historical_op_fixture(Some(worker), None).await;
    }

    #[tokio::test]
    #[ignore = "requires a built dex-router worker and the original Router02 comparison bank"]
    async fn signed_op_comparison_can_reverse_gross_ranking_across_paths() {
        let worker = PathBuf::from(std::env::var("XONE_OP_COMPARISON_WORKER").unwrap());
        let source = std::env::var("XONE_OP_ROUTE_COMPARISON_BANK").unwrap();
        let bank: Value = serde_json::from_slice(&std::fs::read(source).unwrap()).unwrap();
        assert_eq!(bank["authority"], "LOCAL_ORIGINAL_ROUTER_ROUTE_COMPARISON");
        assert_eq!(bank["passed"], true);
        historical_op_fixture(Some(worker), Some(bank)).await;
    }

    fn signed_fixture_prices(
        anchor: &xone_simulation::evm_fixture::StateAnchor,
        sell_token: &str,
        buy_token: &str,
    ) -> (
        tempfile::NamedTempFile,
        xone_domain::native_valuation::NativeValuationConfig,
    ) {
        use ring::signature::{Ed25519KeyPair, KeyPair};
        use xone_domain::native_valuation::{NativeValuationConfig, PricePolicy};
        use xone_execution_preparation::native_valuation::{
            signing_message, PriceAnchor, PriceBook, PriceObservation, PriceSignature, SignedPrice,
        };

        let timestamp = anchor.timestamp;
        let price_file = tempfile::NamedTempFile::new().unwrap();
        let signers = [
            (
                "fixture-a",
                Ed25519KeyPair::from_seed_unchecked(&[17; 32]).unwrap(),
            ),
            (
                "fixture-b",
                Ed25519KeyPair::from_seed_unchecked(&[29; 32]).unwrap(),
            ),
        ];
        let policy = PricePolicy {
            source_id: "historical-op-fee-reserve-fixture".into(),
            chain_key: anchor.chain_key.clone(),
            genesis_hash: anchor.genesis_hash.clone(),
            token: buy_token.into(),
            signers: signers
                .iter()
                .map(|(id, signer)| ((*id).into(), hex::encode(signer.public_key())))
                .collect(),
            threshold: signers.len(),
            max_age_ms: 10_000,
            max_validity_ms: 10_000,
            market_feed: None,
        };
        let observation = PriceObservation {
            schema_version: 1,
            publication_revision: 0,
            policy_hash: policy.identity().unwrap(),
            anchor: PriceAnchor {
                chain_key: anchor.chain_key.clone(),
                genesis_hash: anchor.genesis_hash.clone(),
                block_number: anchor.block_number,
                block_hash: anchor.block_hash.clone(),
                parent_hash: anchor.parent_hash.clone(),
                timestamp_ms: timestamp * 1000,
            },
            token: policy.token.clone(),
            token_atoms: "1".parse().unwrap(),
            native_atoms: "1".parse().unwrap(),
            observed_at_ms: timestamp * 1000,
            valid_until_ms: timestamp * 1000 + 10_000,
            market_feed: None,
        };
        let sell_policy = PricePolicy {
            token: sell_token.into(),
            ..policy.clone()
        };
        let authorize = |observation: PriceObservation| {
            let message = signing_message(&observation).unwrap();
            SignedPrice {
                observation,
                signatures: signers
                    .iter()
                    .map(|(id, signer)| PriceSignature {
                        key_id: (*id).into(),
                        signature: hex::encode(signer.sign(&message)),
                    })
                    .collect(),
            }
        };
        let book = PriceBook {
            schema_version: 1,
            prices: vec![
                authorize(PriceObservation {
                    token: sell_policy.token.clone(),
                    policy_hash: sell_policy.identity().unwrap(),
                    ..observation.clone()
                }),
                authorize(observation),
            ],
        };
        serde_json::to_writer(price_file.as_file(), &book).unwrap();
        let valuation = NativeValuationConfig {
            observations_file: price_file.path().to_str().unwrap().into(),
            publication_journal: None,
            policies: vec![policy, sell_policy],
        };
        (price_file, valuation)
    }

    #[test]
    fn arbitrum_v3_loads_same_second_headers_only_for_local_unsigned_estimation() {
        use xone_simulation::evm_fixture::ARBITRUM_ONE_GENESIS;
        // Real same-second headers, synthetic executor, no execution claim.
        let fixture: FixtureState = serde_json::from_str(include_str!(
            "../../../test/fixtures/evm/arbitrum-one-v3-local.json"
        )).unwrap();
        let target = format!("0x{:040x}", 1);
        let bundle = json!({
            "schema_version":1, "fixture":fixture,
            "v3_executor":{"target":target,"factory":format!("0x{:040x}",2),
                "code_sha256":"11".repeat(32),"factory_code_sha256":"22".repeat(32),
                "token_code_sha256":{(format!("0x{:040x}",3)):"33".repeat(32),
                    (format!("0x{:040x}",4)):"44".repeat(32)}},
            "transaction_context":{"nonce":0,"gas_limit":500000,"gas_price":"20000000","chain_id":42161}
        });
        let path = pid_path().with_extension("json");
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let chain = &mut config.config.chains[0];
        chain.key = "evm:42161".into();
        chain.genesis_hash = ARBITRUM_ONE_GENESIS.into();
        let sim = &mut config.config.simulation;
        sim.backend = "revm-fixture".into();
        sim.allowed_targets = vec![target];
        sim.max_state_bytes = 1 << 20;
        sim.concurrency = 1;
        let load = |config: &ConfigSnapshot, doc: &Value| {
            std::fs::write(&path, serde_json::to_vec(doc).unwrap()).unwrap();
            LocalSimulation::load_file(config, path.to_str().unwrap(), None, &path, "test-worker")
        };
        assert!(load(&config, &bundle).unwrap().fixture().execution_environment.is_arbitrum_v3_local());
        for (field, value) in [
            ("/fixture/execution_environment/fork", json!("cancun")),
            ("/fixture/execution_environment/parent_hash", json!(format!("0x{}", "55".repeat(32)))),
            ("/transaction_context/chain_id", json!(1)),
            ("/v3_executor", Value::Null),
        ] {
            let mut changed = bundle.clone();
            *changed.pointer_mut(field).unwrap() = value;
            assert!(load(&config, &changed).is_err(), "{field}");
        }
        config.config.simulation.evm_cancun_verified_chain = "evm:42161".into();
        assert!(load(&config, &bundle).is_err());
        for (chain_id, fork) in [(137, "polygon-v3-local"), (43114, "avalanche-v3-local")] {
            let key = format!("evm:{chain_id}");
            let mut local = bundle.clone();
            local["fixture"]["state_anchor"]["chain_key"] = json!(key);
            local["fixture"]["state_anchor"]["genesis_hash"] = json!(format!("0x{chain_id:064x}"));
            local["fixture"]["execution_environment"]["chain_id"] = json!(chain_id);
            local["fixture"]["execution_environment"]["fork"] = json!(fork);
            local["transaction_context"]["chain_id"] = json!(chain_id);
            config.config.chains[0].key = key.clone();
            config.config.simulation.evm_cancun_verified_chain.clear();
            assert!(load(&config, &local).is_err(), "wrong configured genesis");
            config.config.chains[0].genesis_hash = format!("0x{chain_id:064x}");
            let backend = load(&config, &local).unwrap();
            assert_eq!(
                backend
                    .fixture()
                    .execution_environment
                    .restricted_v3_version(),
                restricted_v3_version(&key)
            );
            for (field, value) in [
                ("/fixture/execution_environment/fork", json!("cancun")),
                ("/transaction_context/chain_id", json!(1)),
                ("/v3_executor", Value::Null),
            ] {
                let mut changed = local.clone();
                *changed.pointer_mut(field).unwrap() = value;
                assert!(load(&config, &changed).is_err(), "{field}");
            }
            config.config.simulation.evm_cancun_verified_chain = key;
            assert!(load(&config, &local).is_err());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn arbitrum_valuation_requires_the_same_bank_and_keeps_the_local_debit() {
        let (api, id) = api_with_cached_quote().await;
        let mut context = api.cache.lock().unwrap()[&id].plan.context.clone();
        context.chain_key = "evm:42161".into();
        let mut fixture = api.local_simulation.as_ref().unwrap().fixture().clone();
        fixture.state_anchor.chain_key = context.chain_key.clone();
        fixture.state_anchor.base_fee_per_gas = Some("1".parse().unwrap());
        fixture.execution_environment.chain_id = 42161;
        fixture.execution_environment.timestamp = fixture.state_anchor.timestamp;
        let (_file, policy) = signed_fixture_prices(
            &fixture.state_anchor,
            &context.sell_token,
            &context.buy_token,
        );
        let mut config = (*api.config).clone();
        config.config.simulation.native_valuation = Some(policy);
        let valuation = crate::transaction_economics::ValuationState::load(&config, &fixture)
            .unwrap()
            .unwrap();
        let mut response = json!({
            "bindingHash": "binding",
            "verification": {"success":true},
            "transaction": {"chain_key":context.chain_key,"from":context.caller,
                "to":format!("0x{:040x}", 42),"data":"0x12345678","value":"0"},
            "transactionContext":{"chain_id":42161,"nonce":0,"gas_limit":100000,"gas_price":"1"},
            "outcome":{"actual_input_consumed":"90","actual_buy_amount":"100"},
            "costs":{"bindingHash":"binding","chainKey":context.chain_key,
                "chainFeeCompleteness":"LOCAL_EVM_ONLY","scope":"DECLARED_LOCAL_EVM_TRANSACTION",
                "balanceReconciliation":{"status":"MATCHED"},"nativeUnit":"EVM_NATIVE_ATOMS",
                "payerNetNativeDebit":"3","nativeKnownSubtotal":"4","l1DataNative":null}
        });
        valuation.apply(&context, &mut response).unwrap();
        assert!(response["costs"]["transactionEconomics"].is_null());
        let mut other = response.clone();
        let mut shifted = fixture.state_anchor.clone();
        shifted.block_number += 1;
        crate::arbitrum_fee::attach_test_estimate_at(&mut other, 5, &shifted);
        assert_eq!(
            valuation.apply(&context, &mut other).unwrap_err().0,
            "NATIVE_VALUATION_ANCHOR"
        );
        crate::arbitrum_fee::attach_test_estimate_at(&mut response, 5, &fixture.state_anchor);
        valuation.apply(&context, &mut response).unwrap();
        let costs = &response["costs"];
        assert_eq!(costs["payerNetNativeDebit"], "3");
        assert_eq!(costs["nativeKnownSubtotal"], "4");
        let economics = &costs["transactionEconomics"];
        assert_eq!(economics["costBasis"], crate::transaction_economics::ARBITRUM_COST_BASIS);
        assert_eq!(economics["payerNetNativeDebit"], "8");
        assert_eq!(economics["grossChainFeeNative"], "9");
        assert_eq!(economics["feeAdjustedBuyAmount"], "92");
        assert_eq!(economics["feeAdjustedSellAmount"], "98");
    }

    #[tokio::test]
    async fn arbitrum_posting_rpc_excludes_prepared_and_signed_replays() {
        let mut commitment = diagnostic_commitment("2");
        assert!(!commitment.estimate_arbitrum_fee());
        commitment.transaction.chain_key = "evm:42161".into();
        commitment.transaction_context.chain_id = 42161;
        assert!(commitment.estimate_arbitrum_fee());
        for outer in [None, Some("exact-out".into())] {
            commitment.expected_preparation = Some(("preparation".into(), outer));
            assert!(!commitment.estimate_arbitrum_fee());
        }
        commitment.expected_preparation = None;
        let (api, id) = api_with_cached_quote().await;
        let mut context = api.cache.lock().unwrap()[&id].plan.context.clone();
        context.chain_key = commitment.transaction.chain_key.clone();
        commitment.standalone = Some(StandaloneCommitment {
            simulator_version: SINGLETON_SIMULATOR_VERSION,
            context,
            fixture_hash: "fixture".into(),
            budget: api.local_simulation.as_ref().unwrap().budget.clone(),
            signed_transaction_hash: Some("signed".into()),
            route_limits: None,
        });
        assert!(!commitment.estimate_arbitrum_fee());
        commitment.standalone.as_mut().unwrap().signed_transaction_hash = None;
        assert!(commitment.estimate_arbitrum_fee());
    }

    async fn historical_op_fixture(worker: Option<PathBuf>, route_bank: Option<Value>) {
        use axum::{
            body::Body,
            http::{Request, StatusCode},
        };
        use tower::ServiceExt;

        let (bound, mut pools, rpc, mut original) = super::execution_source::fixture();
        let mut context = bound.plan.context.clone();
        let mut reference = bound.plan.snapshot.clone();
        let mut executor = bound.executor.clone();
        let mut genesis_hash = rpc.genesis_hash;
        let mut sell_amount = bound.plan.allocation.sell_amount.clone();
        let mut buy_amount = bound.plan.allocation.gross_buy_amount.clone();
        if let Some(routes) = &route_bank {
            let bank = &routes["executionBank"];
            let binding = &routes["binding"];
            let first = &bank["runs"][0];
            let header = &bank["state_anchor"];
            original = json!({"state_anchor":header,"execution_environment":first["execution_environment"],
                "accounts":bank["accounts"],"transaction_context":first["transaction_context"]});
            pools = serde_json::from_value(binding["pools"].clone()).unwrap();
            executor = serde_json::from_value(binding["executor"]["router"].clone()).unwrap();
            context.caller = binding["caller"].as_str().unwrap().into();
            context.recipient = binding["recipient"].as_str().unwrap().into();
            context.sell_token = routes["references"][0]["path"][0].as_str().unwrap().into();
            context.buy_token = routes["references"][0]["path"][1].as_str().unwrap().into();
            genesis_hash = header["genesis_hash"].as_str().unwrap().into();
            reference.block.number_or_slot = header["block_number"].as_u64().unwrap();
            reference.block.hash = header["block_hash"].as_str().unwrap().into();
            reference.block.parent_hash = header["parent_hash"].as_str().unwrap().into();
            sell_amount = routes["amount"].as_str().unwrap().parse().unwrap();
            buy_amount = sell_amount.clone();
        }
        let mut anchor = original["state_anchor"].clone();
        let mut environment = original["execution_environment"].clone();
        let mut transaction_context = original["transaction_context"].clone();
        let timestamp = 1_690_000_000u64;
        let chain = "evm:10";
        anchor["chain_key"] = chain.into();
        anchor["timestamp"] = timestamp.into();
        environment["chain_id"] = 10.into();
        environment["timestamp"] = (timestamp + 2).into();
        environment["fork"] = "op-regolith".into();
        transaction_context["chain_id"] = 10.into();
        transaction_context["max_priority_fee_per_gas"] = Value::Null;
        for pool in &mut pools {
            pool.chain_key = chain.into();
            let v2 = pool.v2.as_mut().unwrap().swap.as_mut().unwrap();
            v2.bank_unix_timestamp = timestamp;
            v2.block_timestamp_last = timestamp as u32;
        }
        let mut attributes = hex::decode("015d8eb9").unwrap();
        for word in [
            "1",
            "1690000000",
            "30000000000",
            "0",
            "0",
            "0",
            "188",
            "684000",
        ] {
            attributes.extend(word.parse::<Amount>().unwrap().to_be_bytes().unwrap());
        }
        let storage_word = |value: u64| format!("0x{value:064x}");
        let mut accounts = original["accounts"].as_array().unwrap().clone();
        for pool in &pools {
            let pair = accounts
                .iter_mut()
                .find(|account| account["address"] == pool.pool_id)
                .unwrap();
            let reserve = &mut pair["storage"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|entry| entry["slot"] == storage_word(8))
                .unwrap()["value"];
            *reserve = format!("0x{timestamp:08x}{}", &reserve.as_str().unwrap()[10..]).into();
        }
        let op_accounts = [
            (
                "15",
                vec![
                    json!({"slot":storage_word(1),"value":storage_word(30_000_000_000)}),
                    json!({"slot":storage_word(5),"value":storage_word(188)}),
                    json!({"slot":storage_word(6),"value":storage_word(684_000)}),
                ],
            ),
            ("19", vec![]),
            ("1a", vec![]),
            ("1b", vec![]),
        ];
        for (suffix, storage) in op_accounts {
            accounts.push(
                json!({"address":format!("0x42000000000000000000000000000000000000{suffix}"),
                "exists":true,"balance":"111","nonce":0,"code":"0x","storage":storage}),
            );
        }
        let state = json!({"schema_version":1,"fixture":{"schema_version":1,"state_anchor":anchor,
            "execution_environment":environment,"accounts":accounts,"block_hashes":[]},
            "executor":executor,"transaction_context":transaction_context,
            "op_attributes_calldata":format!("0x{}",hex::encode(&attributes))});
        let temporary = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(temporary.path(), serde_json::to_vec(&state).unwrap()).unwrap();
        let (_price_file, valuation) = signed_fixture_prices(
            &serde_json::from_value(anchor).unwrap(),
            &context.sell_token,
            &context.buy_token,
        );
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.token = "historical-op-fee-reserve-test-token".into();
        config.config.chains.truncate(1);
        config.config.chains[0].key = chain.into();
        config.config.chains[0].genesis_hash = genesis_hash;
        config.config.routing.max_state_age_ms = 315_360_000_000;
        config.config.routing.max_splits = if route_bank.is_some() { 1 } else { 2 };
        if worker.is_some() {
            config.config.routing.quote_ttl_ms = 60_000;
            config.config.simulation.timeout_ms = 20_000;
        }
        let simulation = &mut config.config.simulation;
        simulation.backend = "revm-fixture".into();
        simulation.rpc_url.clear();
        simulation.state_file = temporary.path().to_str().unwrap().into();
        simulation.allowed_targets = vec![executor.target.clone()];
        simulation.max_state_bytes = 8 << 20;
        simulation.max_instructions = 2_000_000;
        simulation.max_memory_bytes = 16 << 20;
        simulation.concurrency = 1;
        simulation.max_gas = 15_000_000;
        let max_plans = if worker.is_some() { 2 } else { 1 };
        simulation.candidate_cost_max_plans = max_plans;
        simulation.native_valuation = Some(valuation);
        let mut api = crate::Api::new(config).unwrap();
        let run_worker = worker.is_some();
        if let Some(path) = worker {
            let backend = Arc::get_mut(api.local_simulation.as_mut().unwrap()).unwrap();
            backend.worker_sha256 = executable_sha256(&path).unwrap();
            backend.worker_path = path;
        }
        reference.block.chain_key = chain.into();
        reference.block.timestamp_ms = timestamp * 1000;
        reference.scope_hash = xone_domain::scope_hash(&pools).unwrap();
        api.replica
            .install_baseline(xone_domain::Snapshot {
                reference,
                pools,
                source: "OP_FEE_RESERVE_FIXTURE".into(),
                history_gaps: vec![],
                history_gap_archive: None,
            })
            .unwrap();
        let common = json!({"chainKey":chain,"sellToken":context.sell_token,"buyToken":context.buy_token,
            "caller":context.caller,"recipient":context.recipient,"slippageBps":50,"verification":"FAST"});
        let mut exact_in = common.clone();
        exact_in["kind"] = "EXACT_IN".into();
        exact_in["sellAmount"] = json!(sell_amount);
        let mut exact_out = common;
        exact_out["kind"] = "EXACT_OUT".into();
        exact_out["buyAmount"] = json!(buy_amount);
        exact_out["maxSellAmount"] = json!(Amount::checked(&sell_amount.0 * 2u8).unwrap());
        let expected_plans = if route_bank.is_some() { 2 } else { 1 };
        for quote in [
            api.quote(serde_json::from_value(exact_in.clone()).unwrap())
                .await
                .unwrap(),
            api.quote_exact_out(serde_json::from_value(exact_out.clone()).unwrap())
                .await
                .unwrap(),
        ] {
            let response = api
                .handler()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(format!(
                            "/v1/quotes/{}/build",
                            quote["quoteId"].as_str().unwrap()
                        ))
                        .header("authorization", format!("Bearer {}", api.config.token))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let built: Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 1 << 20)
                    .await
                    .unwrap(),
            )
            .unwrap();
            assert_eq!(status, StatusCode::OK, "{built}");
            let amounts = &built["preSignatureFeeReserve"];
            assert!(built.get("rollupAttributesCalldata").is_none());
            let ranking = &quote["quality"]["costRanking"];
            assert_eq!(ranking["costAdjustmentApplied"], false);
            assert_eq!(ranking["simulationAttempts"], 0);
            assert_eq!(
                ranking["unavailableReasons"],
                json!({"OP_SIGNED_ENVELOPE_REQUIRED":expected_plans})
            );
            let reserves = &ranking["preSignatureFeeReserves"];
            assert_eq!(reserves["quoteViewId"], quote["quoteViewId"]);
            assert_eq!(reserves["maxPlans"], max_plans);
            assert_eq!(reserves["attemptedPlans"], expected_plans);
            assert_eq!(reserves["budgetExhausted"], false);
            assert_eq!(reserves["unavailableReasons"], json!({}));
            assert_eq!(
                reserves["selected"],
                reserves["byPlanHash"][ranking["selectedPlanHash"].as_str().unwrap()]
            );
            assert_eq!(reserves["selected"]["preSignatureFeeReserve"], *amounts);
            assert_eq!(reserves["selected"]["bundleHash"], built["bundleHash"]);
            assert_eq!(reserves["selected"]["sourceAnchor"], built["sourceAnchor"]);
            assert_eq!(amounts["bindingHash"], built["bindingHash"]);
            assert_eq!(
                amounts["transactionTemplateHash"],
                hash(&built["rpcTransaction"]).unwrap()
            );
            assert_eq!(
                amounts["scope"],
                "UNSIGNED_OP_CALL_TEMPLATE_WITH_FIXED_FIELDS"
            );
            assert_eq!(amounts["maximumOperatorFeeNative"], "0");
            let signed_bytes = u128::from(amounts["maximumSignedEnvelopeBytes"].as_u64().unwrap());
            let l1_bound = (signed_bytes * 16 + 188) * 30_000_000_000 * 684_000 / 1_000_000;
            assert_eq!(amounts["maximumL1DataFeeNative"], l1_bound.to_string());
            assert_eq!(
                amounts["maximumExecutionFeeNative"],
                built["maximumExecutionReserveNative"]
            );
            let execution = amounts["maximumExecutionFeeNative"]
                .as_str()
                .unwrap()
                .parse::<u128>()
                .unwrap();
            assert_eq!(
                amounts["maximumTotalFeeNative"],
                (execution + l1_bound).to_string()
            );
            let balance = original["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|account| account["address"] == context.caller)
                .unwrap()["balance"]
                .as_str()
                .unwrap()
                .parse::<Amount>()
                .unwrap();
            assert_eq!(
                amounts["sourceBalanceCoversUpperBound"],
                balance
                    >= amounts["maximumTotalFeeNative"]
                        .as_str()
                        .unwrap()
                        .parse::<Amount>()
                        .unwrap()
            );
            assert_eq!(built["ready"], false);
            assert!(built["completeChainFeeNative"].is_null());
        }
        if run_worker {
            signed_op_compare_roundtrip(&api, exact_in, exact_out, route_bank.as_ref()).await;
        }
        let mut cached = api.cache.lock().unwrap().values().next().unwrap().clone();
        Arc::make_mut(&mut cached.response)["quality"]["costRanking"]["preSignatureFeeReserves"]["selected"]
            ["preSignatureFeeReserve"]["transactionTemplateHash"] = "other-template".into();
        let failure = api
            .local_simulation
            .as_ref()
            .unwrap()
            .op_template(
                &api.config,
                &Selection::from(cached),
                Instant::now() + Duration::from_secs(5),
                None,
            )
            .unwrap_err();
        assert_eq!(failure.code, "OP_FEE_RESERVE_BINDING_MISMATCH");
    }

    async fn signed_op_compare_roundtrip(
        api: &crate::Api,
        exact_in: Value,
        exact_out: Value,
        route_bank: Option<&Value>,
    ) {
        use axum::{body::Body, http::Request};
        use tower::ServiceExt;

        async fn post(api: &crate::Api, path: &str, body: Value) -> (u16, Value) {
            let response = api
                .handler()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri(path)
                        .header("authorization", format!("Bearer {}", api.config.token))
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status().as_u16();
            let bytes = axum::body::to_bytes(response.into_body(), 2 << 20)
                .await
                .unwrap();
            (status, serde_json::from_slice(&bytes).unwrap())
        }
        let mut prior_mode = None;
        for (path, mut request, field, exact_out) in [
            ("/v1/quote", exact_in, "buyTokenFee", false),
            ("/v1/quote-exact-out", exact_out, "sellTokenFee", true),
        ] {
            if route_bank.is_some() {
                request["constraints"] = json!({"maxHops":2});
            }
            let (status, primary) = post(api, path, request.clone()).await;
            assert_eq!(status, 200, "{primary}");
            if route_bank.is_none() {
                tokio::time::sleep(Duration::from_millis(1100)).await;
            }
            let mut alternate_request = request;
            alternate_request["constraints"] = json!({"maxHops":1});
            let (status, alternate) = post(api, path, alternate_request).await;
            assert_eq!(status, 200, "{alternate}");
            if let Some(bank) = route_bank {
                let direct = usize::from(exact_out) * 2;
                let oracle = &bank["references"];
                let amounts = if exact_out {
                    ("requiredSellAmount", "input")
                } else {
                    ("grossBuyAmount", "output")
                };
                for (quote, expected) in [
                    (&primary, &oracle[direct + 1]),
                    (&alternate, &oracle[direct]),
                ] {
                    let route = &quote["routes"][0];
                    let tokens = if exact_out {
                        &route["tokens"]
                    } else {
                        &route["path"]["tokens"]
                    };
                    assert_eq!(tokens, &expected["path"]);
                    assert_eq!(quote[amounts.0], expected[amounts.1]);
                }
            }
            let ids = [
                primary["quoteId"].as_str().unwrap(),
                alternate["quoteId"].as_str().unwrap(),
            ];
            assert_ne!(ids[0], ids[1], "distinct candidate quote IDs");
            assert_eq!(api.config.config.simulation.candidate_cost_max_plans, 2);
            let comparison = format!("/v1/quotes/{}/compare-signed-op", ids[0]);
            let body = json!({"alternateQuoteIds":[ids[1]]});
            let (_, unavailable) = post(api, &comparison, body.clone()).await;
            assert_eq!(
                unavailable["error"],
                "SIGNED_OP_COMPARISON_EVIDENCE_REQUIRED"
            );
            let (_, unsigned_shared) = post(api, &comparison, json!({
                "alternateSharedCandidates":[{"quoteId":ids[0],"candidateHash":"a".repeat(64)}]
            })).await;
            assert_eq!(unsigned_shared["error"], "SIGNED_OP_COMPARISON_EVIDENCE_REQUIRED");
            let mut outcomes = Vec::new();
            for (index, id) in ids.iter().enumerate() {
                let (status, built) = post(api, &format!("/v1/quotes/{id}/build"), json!({})).await;
                assert_eq!(status, 200, "{built}");
                let signed = sign_legacy_op_fixture(
                    &built["rpcTransaction"],
                    index == 1 && route_bank.is_none(),
                );
                let wire = hex::decode(&signed["signedWire"].as_str().unwrap()[2..]).unwrap();
                let data_gas: u128 = wire.iter().map(|b| if *b == 0 { 4 } else { 16 }).sum();
                let expected_l1 = (data_gas + 188) * 30_000_000_000 * 684_000 / 1_000_000;
                let (status, outcome) = post(
                    api,
                    &format!("/v1/quotes/{id}/simulate"),
                    json!({"signedOpTransaction":signed}),
                )
                .await;
                assert_eq!(status, 200, "{outcome}");
                assert_eq!(outcome["verification"]["success"], true, "{outcome}");
                let gas = u128::from(outcome["fees"]["evmGasUsed"].as_u64().unwrap());
                let gas_price = u128::from_str_radix(
                    &built["rpcTransaction"]["gasPrice"].as_str().unwrap()[2..],
                    16,
                )
                .unwrap();
                assert_eq!(outcome["costs"]["l1DataNative"], expected_l1.to_string());
                assert_eq!(outcome["costs"]["gasNative"], (gas * gas_price).to_string());
                assert_eq!(outcome["costs"]["operatorNative"], "0");
                assert_eq!(
                    outcome["costs"]["payerNetNativeDebit"],
                    (gas * gas_price + expected_l1).to_string()
                );
                if let Some(bank) = route_bank {
                    let reference = &bank["references"][usize::from(exact_out) * 2 + 1 - index];
                    let measured = &outcome["costs"]["transactionEconomics"];
                    assert_eq!(measured["actualInput"], reference["input"]);
                    assert_eq!(measured["actualOutput"], reference["output"]);
                }
                outcomes.push(outcome);
            }
            let (status, ranked) = post(api, &comparison, body.clone()).await;
            assert_eq!(status, 200, "{ranked}");
            assert_eq!(ranked["preferredQuoteId"], ids[1]);
            let rows = ranked["candidates"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            if route_bank.is_some() {
                let amount = |row: &Value, field: &str| {
                    row[field].as_str().unwrap().parse::<u128>().unwrap()
                };
                assert!(amount(&rows[0], "feeAtoms") > amount(&rows[1], "feeAtoms"));
                if exact_out {
                    assert!(amount(&rows[0], "input") < amount(&rows[1], "input"));
                } else {
                    assert!(amount(&rows[0], "output") > amount(&rows[1], "output"));
                }
            }
            for (row, measured) in rows.iter().zip(outcomes.iter()) {
                assert_eq!(
                    row["transactionHash"],
                    measured["costs"]["sourceEvidence"]["transactionHash"]
                );
                let cost = &measured["costs"]["transactionEconomics"];
                assert_eq!(row["feeAtoms"], cost[field]);
                let amount = cost[if exact_out {
                    "actualInput"
                } else {
                    "actualOutput"
                }]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
                let fee = cost[field].as_str().unwrap().parse().unwrap();
                assert_eq!(
                    row["signedObjectiveAtoms"],
                    xone_optimizer::cost_scoring::fee_adjusted_objective(&amount, &fee, exact_out)
                        .to_string()
                );
            }
            let (_, duplicate) =
                post(api, &comparison, json!({"alternateQuoteIds":[ids[0]]})).await;
            assert_eq!(duplicate["error"], "INVALID_SIGNED_OP_COMPARISON");
            if let Some(other) = &prior_mode {
                let (_, incompatible) =
                    post(api, &comparison, json!({"alternateQuoteIds":[other]})).await;
                assert_eq!(
                    incompatible["error"],
                    "SIGNED_OP_COMPARISON_INCOMPATIBLE_QUOTE"
                );
            } else {
                prior_mode = Some(ids[0].to_owned());
                {
                    let mut cache = api.cache.lock().unwrap();
                    cache
                        .get_mut(ids[1])
                        .unwrap()
                        .simulation_evidence
                        .as_mut()
                        .unwrap()["costs"]["sourceEvidence"]["receiptHash"] = "0".repeat(64).into();
                }
                let (_, invalid) = post(api, &comparison, body).await;
                assert_eq!(invalid["error"], "SIGNED_OP_COMPARISON_EVIDENCE_MISMATCH");
            }
        }
    }

    fn sign_legacy_op_fixture(tx: &Value, cheap: bool) -> Value {
        use alloy_primitives::{keccak256, U256};
        use secp256k1::{Message, Secp256k1, SecretKey};

        fn encode_uint(value: U256) -> Vec<u8> {
            let bytes = value.to_be_bytes::<32>();
            alloy_rlp::encode(&bytes[bytes.iter().position(|b| *b != 0).unwrap_or(32)..])
        }
        fn list(bytes: Vec<u8>) -> Vec<u8> {
            let mut out = Vec::new();
            alloy_rlp::Header {
                list: true,
                payload_length: bytes.len(),
            }
            .encode(&mut out);
            out.extend(bytes);
            out
        }
        let number = |key: &str| tx[key].as_str().unwrap().parse::<U256>().unwrap();
        let bytes =
            |key: &str| hex::decode(tx[key].as_str().unwrap().strip_prefix("0x").unwrap()).unwrap();
        let parts = [
            encode_uint(number("nonce")),
            encode_uint(number("gasPrice")),
            encode_uint(number("gas")),
            alloy_rlp::encode(bytes("to").as_slice()),
            encode_uint(number("value")),
            alloy_rlp::encode(bytes("data").as_slice()),
        ]
        .concat();
        let chain = number("chainId");
        let unsigned = list([parts.clone(), encode_uint(chain), vec![0x80, 0x80]].concat());
        let message = Message::from_digest(keccak256(&unsigned).into());
        let mut secret = [0; 32];
        // Known key of the offline V2 fixture.
        secret[31] = 1;
        let secret = SecretKey::from_slice(&secret).unwrap();
        let signer = Secp256k1::new();
        let signed = |attempt: u32| {
            let mut entropy = [0; 32];
            entropy[..4].copy_from_slice(&attempt.to_be_bytes());
            let (recovery, signature) = signer
                .sign_ecdsa_recoverable_with_noncedata(&message, &secret, &entropy)
                .serialize_compact();
            let v = chain * U256::from(2) + U256::from(35 + recovery.to_i32() as u64);
            list(
                [
                    parts.clone(),
                    encode_uint(v),
                    encode_uint(U256::from_be_slice(&signature[..32])),
                    encode_uint(U256::from_be_slice(&signature[32..])),
                ]
                .concat(),
            )
        };
        let data_gas = |wire: &Vec<u8>| {
            wire.iter()
                .map(|byte| if *byte == 0 { 4 } else { 16 })
                .sum::<u64>()
        };
        let wire = if cheap {
            (0..1024).map(signed).min_by_key(data_gas).unwrap()
        } else {
            (0..32).map(signed).max_by_key(data_gas).unwrap()
        };
        json!({"transactionHash":format!("{:#x}",keccak256(&wire)),
            "signedWire":format!("0x{}",hex::encode(wire))})
    }

    #[tokio::test]
    async fn exact_out_publication_rechecks_expiry_view_and_preserves_quote_evidence() {
        let (api, id) = api_with_exact_out_quote().await;
        let cached = api.exact_out_cache.lock().unwrap()[&id].clone();
        let mut response = outcome("SUCCESS", true);
        response =
            json!({"quoteKind":"EXACT_OUT","verification":{"success":true},"outcome":response});
        let result = crate::publish_exact_out_simulation(&api, &id, &cached, response.clone())
            .unwrap()
            .0;
        assert_eq!(result["quoteId"], id);
        assert_eq!(result["planHash"], cached.plan.plan_hash);
        assert_eq!(result["verification"]["verified"], false);
        assert_eq!(
            api.exact_out_cache.lock().unwrap()[&id].response,
            cached.response
        );
        let evidence = api.exact_out_evidence(&id).unwrap();
        assert_eq!(evidence["quote"], *cached.response);
        assert_eq!(evidence["simulation_evidence"], result);
        api.exact_out_cache
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .expires = 0;
        assert_eq!(
            crate::publish_exact_out_simulation(&api, &id, &cached, response.clone())
                .unwrap_err()
                .body["error"],
            "QUOTE_EXPIRED"
        );
        api.exact_out_cache
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .expires = cached.expires;
        api.replica.suspend(&cached.plan.context.chain_key);
        assert_eq!(
            crate::publish_exact_out_simulation(&api, &id, &cached, response)
                .unwrap_err()
                .body["error"],
            "SNAPSHOT_REORGED"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn exact_out_http_cancellation_reaps_worker_and_releases_shared_admission() {
        use tower::ServiceExt;
        let (mut api, id) = api_with_exact_out_quote().await;
        let pid = pid_path();
        use_owned_cancellation_worker(&mut api, pid.clone());
        let request = axum::http::Request::builder()
            .method("POST")
            .uri(format!("/v1/quotes/{id}/simulate"))
            .header("authorization", format!("Bearer {}", api.config.token))
            .body(axum::body::Body::empty())
            .unwrap();
        let task = tokio::spawn(api.handler().oneshot(request));
        let deadline = Instant::now() + Duration::from_secs(8);
        while !pid.exists() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(pid.exists(), "ExactOut worker did not start");
        assert!(api.exact_out_cache.try_lock().is_ok());
        assert_eq!(
            api.local_simulation
                .as_ref()
                .unwrap()
                .permits
                .available_permits(),
            0
        );
        task.abort();
        let _ = task.await;
        let deadline = Instant::now() + Duration::from_secs(5);
        while api
            .local_simulation
            .as_ref()
            .unwrap()
            .permits
            .available_permits()
            == 0
            && Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            api.local_simulation
                .as_ref()
                .unwrap()
                .permits
                .available_permits(),
            1
        );
        assert_reaped(&pid);
        assert!(api.exact_out_cache.lock().unwrap()[&id]
            .simulation_evidence
            .is_none());
    }

    #[tokio::test]
    async fn prepared_cache_replacement_blocks_late_evidence_and_reclaims_bounded_bytes() {
        let (api, id) = api_with_exact_out_quote().await;
        let cached = api.exact_out_cache.lock().unwrap()[&id].clone();
        let backend = api.local_simulation.as_ref().unwrap();
        let funding = xone_execution_preparation::evm::FundingObservation {
            snapshot_hash: hash(&cached.plan.snapshot).unwrap(),
            caller: cached.plan.context.caller.clone(),
            sell_token: cached.plan.context.sell_token.clone(),
            spender: backend.bundle.executor.as_ref().unwrap().target.clone(),
            pending_nonce: backend.bundle.transaction_context.nonce,
            native_balance: "1".parse().unwrap(),
            token_balance: "1".parse().unwrap(),
            allowance: "1".parse().unwrap(),
            base_fee_per_gas: backend
                .bundle
                .fixture
                .execution_environment
                .base_fee
                .clone(),
        };
        let tx = &backend.bundle.transaction_context;
        let input = WorkerPreparation {
            funding,
            fees: xone_execution_preparation::evm::FeeContext {
                chain_id: tx.chain_id,
                nonce: tx.nonce,
                gas_limit: tx.gas_limit,
                max_fee_per_gas: tx.gas_price.clone(),
                max_priority_fee_per_gas: Amount::zero(),
                max_network_fee: "1000000000000000000".parse().unwrap(),
            },
            component: json!({}),
        };
        let capacity = api.evm_preparation_budget.available_permits();
        let first = crate::evm_preparation::Prepared::retain(
            &api,
            "1".repeat(64),
            "a".repeat(64),
            input.clone(),
        )
        .unwrap();
        api.exact_out_cache
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .evm_preparation = Some(first.clone());
        assert!(api.evm_preparation_budget.available_permits() < capacity);
        let late = json!({"apiPreparationHash":first.hash,"verification":{"success":true}});
        let second = crate::evm_preparation::Prepared::retain(
            &api,
            "2".repeat(64),
            "b".repeat(64),
            input.clone(),
        )
        .unwrap();
        api.exact_out_cache
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .evm_preparation = Some(second);
        let error = crate::publish_exact_out_simulation(&api, &id, &cached, late).unwrap_err();
        assert_eq!(error.body["error"], "EVM_PREPARATION_REPLACED");
        assert!(api.exact_out_cache.lock().unwrap()[&id]
            .simulation_evidence
            .is_none());
        api.exact_out_cache
            .lock()
            .unwrap()
            .get_mut(&id)
            .unwrap()
            .expires = 0;
        api.prune_cached_views(u64::MAX).unwrap();
        // The in-flight first handle still owns its reservation.
        assert!(api.evm_preparation_budget.available_permits() < capacity);
        drop(first);
        assert_eq!(api.evm_preparation_budget.available_permits(), capacity);
        let hold = api
            .evm_preparation_budget
            .clone()
            .try_acquire_many_owned(capacity as u32)
            .unwrap();
        let limited =
            crate::evm_preparation::Prepared::retain(&api, "3".repeat(64), "c".repeat(64), input);
        assert!(limited.is_err());
        drop(hold);
        assert_eq!(api.evm_preparation_budget.available_permits(), capacity);
    }

    #[test]
    fn prepared_worker_response_is_exclusive_and_its_outer_commitment_is_recomputed() {
        let mut prepared = json!({"preparation_hash":"component","unsigned_transaction_hash":"wire",
            "exact_out_preparation_hash":"outer-component","simulation":outcome("SUCCESS",true)});
        prepared["commitment_hash"] = hash(&prepared).unwrap().into();
        let response = json!({"protocol":WORKER_PROTOCOL,"worker_binary_sha256":"expected",
            "outcome":null,"prepared":prepared,"error":null});
        let decoded = decode_response(&serde_json::to_vec(&response).unwrap(), "expected").unwrap();
        assert_eq!(decoded.outcome["receipt_hash"], "receipt");
        assert_eq!(
            decoded.prepared.as_ref().unwrap().preparation_hash,
            "component"
        );
        for mode in 0..4 {
            let mut changed = response.clone();
            match mode {
                0 => changed["outcome"] = outcome("SUCCESS", true),
                1 => changed["prepared"]["simulation"]["actual_buy_amount"] = "2".into(),
                2 => changed["prepared"]["simulation"]["verified"] = true.into(),
                _ => changed["prepared"]["extra"] = true.into(),
            }
            assert!(decode_response(&serde_json::to_vec(&changed).unwrap(), "expected").is_err());
        }
    }

    #[tokio::test]
    async fn runtime_evm_independent_capability_requires_matching_bank_and_rpc_preparation() {
        use tower::ServiceExt;
        let (mut api, _) = api_with_exact_out_quote().await;
        let (_, _, rpc, _) = super::execution_source::fixture();
        let reference = api.replica.view(&rpc.chain_key).unwrap().reference.clone();
        let backend = api.local_simulation.as_ref().unwrap();
        assert!(backend.matches_snapshot(&reference, &rpc.genesis_hash));
        let mut wrong = reference.clone();
        wrong.block.hash = format!("0x{}", "ff".repeat(32));
        assert!(!backend.matches_snapshot(&wrong, &rpc.genesis_hash));
        assert!(!backend.matches_snapshot(&reference, &format!("0x{}", "ff".repeat(32))));
        let config = Arc::make_mut(&mut api.config);
        config.config.chains[0].rpc_urls = vec!["http://127.0.0.1:1".into()];
        config.config.api.evm_preparation.insert(
            rpc.chain_key.clone(),
            xone_config::EvmPreparationConfig {
                router: rpc.executor.target,
                router_code_sha256: rpc.executor.code_sha256,
                factory: rpc.executor.factory,
                factory_code_sha256: rpc.executor.factory_code_sha256,
                token_code_sha256: rpc.token_code_sha256,
                timeout_ms: rpc.timeout_ms,
                max_calls: rpc.max_calls,
                max_response_bytes: rpc.max_response_bytes,
            },
        );
        let request = || {
            axum::http::Request::builder()
                .uri("/v1/quote-options")
                .header("authorization", format!("Bearer {}", api.config.token))
                .body(axum::body::Body::empty())
                .unwrap()
        };
        let response = api.handler().oneshot(request()).await.unwrap();
        let value: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            value["chains"][0]["pools"][0]["execution"]["evmIndependentLocalSimulation"],
            true
        );
        api.local_simulation = None;
        let request = axum::http::Request::builder()
            .uri("/v1/quote-options")
            .header("authorization", format!("Bearer {}", api.config.token))
            .body(axum::body::Body::empty())
            .unwrap();
        let response = api.handler().oneshot(request).await.unwrap();
        let value: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            value["chains"][0]["pools"][0]["execution"]["evmIndependentLocalSimulation"],
            false
        );
    }

    #[test]
    #[ignore = "optional current-executable startup probe; actual worker runs in execution smoke"]
    fn worker_probe() {
        if let Ok(path) = std::env::var("XONE_PRIVATE_SIMULATION_PID_FILE") {
            std::fs::write(path, std::process::id().to_string()).unwrap();
        }
        match std::env::var("XONE_PRIVATE_SIMULATION_PROBE_MODE").as_deref() {
            Ok("stdout") => {
                let _ = std::io::stdout().write_all(&vec![b'x'; MAX_WORKER_OUTPUT_BYTES + 1]);
            }
            Ok("stderr") => {
                let _ = std::io::stderr().write_all(&vec![b'x'; MAX_STDERR + 1]);
            }
            Ok("exit") => std::process::exit(7),
            _ => (),
        }
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
}
