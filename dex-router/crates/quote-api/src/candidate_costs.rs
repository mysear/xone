//! Optional local execution-cost ranking. Every cost is bound to its own plan;
//! local state and configured oracle authorization confer no production trust.
use crate::{
    exact_out::ExactOutCached,
    local_simulation::{LocalSimulation, Selection, SharedCandidate},
    Cached,
};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use xone_config::ConfigSnapshot;
use xone_domain::{err, Amount, Result};
use xone_execution_plan::{exact_out::ExactOutPlan, Context, Plan};
use xone_optimizer::cost_scoring::{fee_adjusted_objective, CostRanking};
use xone_state_replica::QuoteView;

#[derive(Default)]
struct OpFeeReserves {
    attempts: usize,
    exhausted: bool,
    unavailable: BTreeMap<String, usize>,
    by_plan: BTreeMap<String, Value>,
}

pub(crate) struct Model {
    config: Arc<ConfigSnapshot>,
    backend: Option<Arc<LocalSimulation>>,
    view: Arc<QuoteView>,
    runtime: tokio::runtime::Handle,
    cancelled: Arc<AtomicBool>,
    deadline: Instant,
    attempts: usize,
    unavailable: BTreeMap<String, usize>,
    evidence: BTreeMap<String, Value>,
    op_fee_reserves: Option<OpFeeReserves>,
}
impl Model {
    pub(crate) fn new(
        api: &crate::Api,
        backend: Option<Arc<LocalSimulation>>,
        view: Arc<QuoteView>,
        cancelled: Arc<AtomicBool>,
        deadline: Instant,
    ) -> Self {
        let op_fee_reserves = backend
            .as_ref()
            .filter(|backend| backend.has_op_source())
            .map(|_| OpFeeReserves::default());
        Self {
            config: api.config.clone(),
            backend,
            view,
            runtime: tokio::runtime::Handle::current(),
            cancelled,
            deadline,
            attempts: 0,
            unavailable: BTreeMap::new(),
            evidence: BTreeMap::new(),
            op_fee_reserves,
        }
    }
    fn missing(&mut self, reason: &str) -> Result<Option<Amount>> {
        *self.unavailable.entry(reason.into()).or_default() += 1;
        Ok(None)
    }
    pub(crate) fn exact_in(&mut self, plan: Plan) -> Result<Option<Amount>> {
        let expected_in = plan.allocation.sell_amount.clone();
        let expected_out = plan.allocation.gross_buy_amount.clone();
        let selection = Selection::ExactIn(Cached {
            view: self.view.clone(),
            expires: plan.context.deadline_ms,
            plan,
            response: Value::Null,
            request_hash: String::new(),
            simulation_evidence: None,
            shared_node_evidence: BTreeMap::new(),
            quote_verification_evidence: None,
            evm_preparation: None,
        });
        self.evaluate(selection, &expected_in, &expected_out, false)
    }
    pub(crate) fn exact_out(&mut self, plan: ExactOutPlan) -> Result<Option<Amount>> {
        let expected_in = plan.allocation.required_input.clone();
        let expected_out = plan.allocation.gross_output().clone();
        let selection = Selection::ExactOut(ExactOutCached {
            view: self.view.clone(),
            expires: plan.context.deadline_ms,
            plan,
            response: Value::Null,
            request_hash: String::new(),
            simulation_evidence: None,
            shared_node_evidence: BTreeMap::new(),
            quote_verification_evidence: None,
            evm_preparation: None,
        });
        self.evaluate(selection, &expected_in, &expected_out, true)
    }
    fn evaluate(
        &mut self,
        selection: Selection,
        input: &Amount,
        output: &Amount,
        exact_out: bool,
    ) -> Result<Option<Amount>> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(err("CANCELLED"));
        }
        if Instant::now() >= self.deadline {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        if !self.view.is_valid() {
            return Err(err("STALE_VIEW"));
        }
        let Some(backend) = self.backend.clone() else {
            return self.missing("LOCAL_BACKEND_UNAVAILABLE");
        };
        let genesis = &self
            .config
            .config
            .chains
            .iter()
            .find(|c| c.key == selection.context().chain_key)
            .ok_or_else(|| err("CHAIN_NOT_CONFIGURED"))?
            .genesis_hash;
        if !backend.matches_snapshot(&self.view.reference, genesis) {
            return self.missing("LOCAL_SOURCE_MISMATCH");
        }
        let plan_hash = match &selection {
            Selection::ExactIn(c) => &c.plan.plan_hash,
            Selection::ExactOut(c) => &c.plan.plan_hash,
        };
        if let Some(reserves) = &mut self.op_fee_reserves {
            if !reserves.by_plan.contains_key(plan_hash) {
                if reserves.attempts >= self.config.config.simulation.candidate_cost_max_plans {
                    reserves.exhausted = true;
                } else {
                    reserves.attempts += 1;
                    match backend.op_template(&self.config, &selection, self.deadline) {
                        Ok(template) => {
                            reserves.by_plan.insert(
                                plan_hash.clone(),
                                json!({"input":input,"output":output,
                                    "sourceAnchor":template["sourceAnchor"],
                                    "bundleHash":template["bundleHash"],
                                    "preSignatureFeeReserve":template["preSignatureFeeReserve"]}),
                            );
                        }
                        Err(failure) => *reserves.unavailable.entry(failure.code).or_default() += 1,
                    }
                }
            }
            if self.cancelled.load(Ordering::Acquire) {
                return Err(err("CANCELLED"));
            }
            if Instant::now() >= self.deadline {
                return Err(err("BUDGET_EXHAUSTED"));
            }
            if !self.view.is_valid() {
                return Err(err("STALE_VIEW"));
            }
            return self.missing("OP_SIGNED_ENVELOPE_REQUIRED");
        }
        let binding = match backend.candidate_binding(&self.config, &selection) {
            Ok(binding) => binding,
            Err(e) if e.0 == "EXECUTION_ADAPTER_UNSUPPORTED" => {
                return self.missing("EXECUTION_ADAPTER_UNSUPPORTED")
            }
            Err(e) => return Err(e),
        };
        if self.attempts >= self.config.config.simulation.candidate_cost_max_plans {
            return self.missing("MAX_SIMULATION_PLANS");
        }
        self.attempts += 1;
        let plan_hash = plan_hash.clone();
        let context = selection.context().clone();
        let execution_deadline = self.deadline.min(
            Instant::now()
                + Duration::from_millis(self.config.config.simulation.timeout_ms.min(60_000)),
        );
        let config = self.config.clone();
        let cancelled = self.cancelled.clone();
        let response = self.runtime.block_on(await_execution(
            async move {
                backend
                    .execute(config, selection, execution_deadline)
                    .await
                    .map_err(|e| err(&e.code))
            },
            cancelled,
        ))?;
        if self.cancelled.load(Ordering::Acquire) {
            return Err(err("CANCELLED"));
        }
        if !self.view.is_valid() {
            return Err(err("STALE_VIEW"));
        }
        let cost = audited_cost(&response, &binding, &context, input, output, exact_out)?;
        if cost.is_none() {
            *self
                .unavailable
                .entry("EXECUTION_OR_AUTHORIZED_VALUATION_UNAVAILABLE".into())
                .or_default() += 1;
        }
        self.evidence.insert(plan_hash, response);
        Ok(cost)
    }
    pub(crate) fn finish(self, ranking: &CostRanking, selected_hash: &str) -> Value {
        let mut value = json!({"version":"xone-local-candidate-execution-costs/1","scope":"LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY",
            "costAdjustmentApplied":ranking.cost_adjustment_applied,
            "objective":ranking.objective,"optimizer":ranking,
            "authority":"PROVIDED_LOCAL_STATE_AND_CONFIGURED_ORACLE_QUORUM",
            "chainFeeCompleteness":if self.evidence.is_empty() {"UNAVAILABLE"} else {"LOCAL_EVM_ONLY"},"completeQuoteCostRanking":false,
            "additionalOperationsIncluded":false,"productionVerified":false,
            "maxSimulationPlans":self.config.config.simulation.candidate_cost_max_plans,
            "simulationAttempts":self.attempts,"simulationBudgetExhausted":self.unavailable.contains_key("MAX_SIMULATION_PLANS"),"unavailableReasons":self.unavailable,
            "selectedPlanHash":selected_hash,"selectedExecution":self.evidence.get(selected_hash),
            "candidateExecutions":self.evidence});
        if let Some(reserves) = self.op_fee_reserves {
            value["preSignatureFeeReserves"] = json!({
                "scope":"HISTORICAL_LOCAL_OP_UNSIGNED_CALL_TEMPLATES",
                "quoteViewId":self.view.view_id,
                "maxPlans":self.config.config.simulation.candidate_cost_max_plans,
                "attemptedPlans":reserves.attempts,
                "budgetExhausted":reserves.exhausted,
                "unavailableReasons":reserves.unavailable,
                "selected":reserves.by_plan.get(selected_hash),
                "byPlanHash":reserves.by_plan,
            });
        }
        if self.evidence.values().any(|e| {
            matches!(
                e["costs"]["scope"].as_str(),
                Some(
                    "DECLARED_LOCAL_APPROVAL_AND_SWAP"
                        | "DECLARED_LOCAL_WRAP_AND_SWAP"
                        | "DECLARED_LOCAL_WRAP_APPROVAL_AND_SWAP"
                )
            )
        }) {
            value["scope"] = "LOCAL_EVM_PLAN_NETWORK_FEES".into();
            value["additionalOperationsIncluded"] = true.into();
        }
        if let Some((book, revision)) = self.backend.as_ref().and_then(|b| b.price_identity()) {
            value["priceBookHash"] = book.into();
            value["publicationRevision"] = revision.into();
        }
        value
    }
}
async fn await_execution(
    execution: impl std::future::Future<Output = Result<Value>>,
    cancelled: Arc<AtomicBool>,
) -> Result<Value> {
    tokio::pin!(execution);
    loop {
        tokio::select! {
            result = &mut execution => return result,
            _ = tokio::time::sleep(Duration::from_millis(10)) => {
                if cancelled.load(Ordering::Acquire) { return Err(err("CANCELLED")); }
            }
        }
    }
}

pub(crate) async fn disclose_shared_comparisons(
    config: &Arc<ConfigSnapshot>,
    backend: &Arc<LocalSimulation>,
    selected: Selection,
    deadline: Instant,
    response: &mut Value,
) -> Result<()> {
    let mut additional_attempts = 0;
    let exact_out = matches!(selected, Selection::ExactOut(_));
    let mut best = None;
    for flow in [SharedFlow::Suffix, SharedFlow::Prefix, SharedFlow::Dag] {
        if let Some(comparison) = compare_shared(
            config,
            backend,
            &selected,
            deadline,
            flow,
            additional_attempts,
        )
        .await?
        {
            additional_attempts += comparison["attempts"].as_u64().unwrap_or(0);
            let (field, kind, quality_field) = match flow {
                SharedFlow::Suffix => ("sharedSuffixComparison", "SHARED_SUFFIX", "sharedSuffix"),
                SharedFlow::Prefix => ("sharedPrefixComparison", "SHARED_PREFIX", "sharedPrefix"),
                SharedFlow::Dag => ("sharedDagComparison", "SHARED_DAG", "sharedDag"),
            };
            if comparison["preferred"] == kind {
                let shared = &comparison["shared"];
                let parse_amount = |field: &str| -> Result<Amount> {
                    shared[field]
                        .as_str()
                        .and_then(|value| value.parse().ok())
                        .ok_or_else(|| err("CANDIDATE_COST_DISCLOSURE_BINDING"))
                };
                let amount = parse_amount(if exact_out { "input" } else { "output" })?;
                let score = fee_adjusted_objective(&amount, &parse_amount("feeAtoms")?, exact_out);
                if best.as_ref().is_none_or(|(current, _)| {
                    if exact_out {
                        &score < current
                    } else {
                        &score > current
                    }
                }) {
                    let costs = &shared["execution"]["costs"];
                    let mut choice = json!({
                        "kind":kind,
                        "basisPlanHash":comparison["basisPlanHash"],
                        "candidateHash":comparison["candidateHash"],
                        "bindingHash":shared["bindingHash"],
                        "input":shared["input"],
                        "output":shared["output"],
                        "objectiveAtoms":shared["objectiveAtoms"],
                        "feeAtoms":shared["feeAtoms"],
                        "executionBlockHash":backend.fixture().execution_environment.block_hash,
                        "executionFeeNative":costs["gasNative"],
                        "payerNetNativeDebit":costs["payerNetNativeDebit"],
                        "priceBookHash":comparison["priceBookHash"],
                        "publicationRevision":comparison["publicationRevision"],
                        "scope":comparison["scope"],
                        "steps":selected.response()["quality"][quality_field]["candidate"]["steps"],
                    });
                    choice["selectionHash"] = xone_domain::hash(&choice)?.into();
                    best = Some((score, choice));
                }
            }
            response["quality"]["costRanking"][field] = comparison;
        }
    }
    backend.check_current_prices()?;
    if let Some((_, choice)) = best {
        response["quality"]["costRanking"]["executionSelection"] = choice;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum SharedFlow {
    Suffix,
    Prefix,
    Dag,
}

async fn compare_shared(
    config: &Arc<ConfigSnapshot>,
    backend: &Arc<LocalSimulation>,
    selected: &Selection,
    deadline: Instant,
    flow: SharedFlow,
    additional_attempts: u64,
) -> Result<Option<Value>> {
    let quote = selected.response();
    let (field, preferred_shared) = match flow {
        SharedFlow::Prefix => ("sharedPrefix", "SHARED_PREFIX"),
        SharedFlow::Suffix => ("sharedSuffix", "SHARED_SUFFIX"),
        SharedFlow::Dag => ("sharedDag", "SHARED_DAG"),
    };
    let candidate = &quote["quality"][field];
    let Some(candidate_hash) = candidate["candidateHash"].as_str() else {
        return Ok(None);
    };
    let ranking = &quote["quality"]["costRanking"];
    let ordered = &ranking["selectedExecution"];
    let status = |code: &str| json!({"status":code,"candidateHash":candidate_hash,"attempts":0});
    if ordered["verification"]["success"] != true {
        return Ok(Some(status("ORDERED_EXECUTION_UNAVAILABLE")));
    }
    if ranking["simulationAttempts"]
        .as_u64()
        .unwrap_or(u64::MAX)
        .saturating_add(additional_attempts)
        >= config.config.simulation.candidate_cost_max_plans as u64
        || Instant::now() >= deadline
    {
        return Ok(Some(status("SIMULATION_BUDGET_EXHAUSTED")));
    }
    let binding = match flow {
        SharedFlow::Prefix => backend
            .shared_prefix_binding(config, selected, candidate_hash)
            .map(|v| {
                v.map(|v| {
                    (
                        v.bound.binding_hash,
                        v.bound.sell_amount,
                        v.bound.buy_amount,
                    )
                })
            }),
        SharedFlow::Suffix => backend
            .shared_suffix_binding(config, selected, candidate_hash)
            .map(|v| {
                v.map(|v| {
                    (
                        v.bound.binding_hash,
                        v.bound.sell_amount,
                        v.bound.buy_amount,
                    )
                })
            }),
        SharedFlow::Dag => backend
            .shared_dag_binding(config, selected, candidate_hash)
            .map(|v| {
                v.map(|v| {
                    (
                        v.bound.binding_hash,
                        v.bound.sell_amount,
                        v.bound.buy_amount,
                    )
                })
            }),
    };
    let (shared_hash, shared_input, shared_output) = match binding {
        Ok(Some(binding)) => binding,
        Ok(None) => {
            return Ok(Some(status(&format!(
                "{preferred_shared}_EXECUTOR_UNAVAILABLE"
            ))))
        }
        Err(e) if e.0 == "EXECUTION_ADAPTER_UNSUPPORTED" => {
            return Ok(Some(status(&format!(
                "{preferred_shared}_EXECUTOR_UNAVAILABLE"
            ))));
        }
        Err(e) => return Err(e),
    };
    if ordered["costs"]["scope"] != "DECLARED_LOCAL_EVM_TRANSACTION" {
        return Ok(Some(status("ORDERED_FEE_SCOPE_UNSUPPORTED")));
    }
    let context = selected.context();
    let (ordered_input, ordered_output, exact_out) = match selected {
        Selection::ExactIn(q) => (
            &q.plan.allocation.sell_amount,
            &q.plan.allocation.gross_buy_amount,
            false,
        ),
        Selection::ExactOut(q) => (
            &q.plan.allocation.required_input,
            q.plan.allocation.gross_output(),
            true,
        ),
    };
    let hash = backend.candidate_binding(config, selected)?;
    let Some(ordered_fee) = audited_cost(
        ordered,
        &hash,
        context,
        ordered_input,
        ordered_output,
        exact_out,
    )?
    else {
        return Ok(Some(status("ORDERED_VALUATION_UNAVAILABLE")));
    };
    let execution_deadline = deadline.min(
        Instant::now() + Duration::from_millis(config.config.simulation.timeout_ms.min(60_000)),
    );
    let candidate = match flow {
        SharedFlow::Prefix => SharedCandidate::Prefix(candidate_hash.into()),
        SharedFlow::Suffix => SharedCandidate::Suffix(candidate_hash.into()),
        SharedFlow::Dag => SharedCandidate::Dag(candidate_hash.into()),
    };
    let shared = match backend
        .clone()
        .execute_shared(
            config.clone(),
            selected.clone(),
            execution_deadline,
            candidate,
        )
        .await
    {
        Ok(shared) => shared,
        Err(failure) => {
            return Ok(Some(
                json!({"status":format!("{preferred_shared}_EXECUTION_UNAVAILABLE"),"reason":failure.code,"candidateHash":candidate_hash,"attempts":1}),
            ))
        }
    };
    let Some(shared_fee) = audited_cost(
        &shared,
        &shared_hash,
        context,
        &shared_input,
        &shared_output,
        exact_out,
    )?
    else {
        return Ok(Some(
            json!({"status":format!("{preferred_shared}_VALUATION_UNAVAILABLE"),"candidateHash":candidate_hash,"attempts":1}),
        ));
    };
    let economics = &shared["costs"]["transactionEconomics"];
    let ordered_economics = &ordered["costs"]["transactionEconomics"];
    if !ranking["priceBookHash"].is_string()
        || !valuation_matches(ranking, economics)
        || !valuation_matches(ranking, ordered_economics)
    {
        return Err(err("CANDIDATE_COST_VALUATION_BINDING"));
    }
    let ordered_objective = fee_adjusted_objective(
        if exact_out {
            ordered_input
        } else {
            ordered_output
        },
        &ordered_fee,
        exact_out,
    );
    let shared_objective = fee_adjusted_objective(
        if exact_out {
            &shared_input
        } else {
            &shared_output
        },
        &shared_fee,
        exact_out,
    );
    let preferred = if shared_objective == ordered_objective {
        "TIED"
    } else if (shared_objective < ordered_objective) == exact_out {
        preferred_shared
    } else {
        "ORDERED_SPLIT"
    };
    Ok(Some(json!({
        "status":"COMPARED", "candidateHash":candidate_hash, "basisPlanHash":quote["planHash"],
        "scope":"LOCAL_EVM_EXECUTION_FEES", "appliedToQuote":false, "attempts":1,
        "preferred":preferred, "priceBookHash":ranking["priceBookHash"],
        "publicationRevision":ranking["publicationRevision"],
        "ordered":{"bindingHash":hash,"input":ordered_input,"output":ordered_output,
            "feeAtoms":ordered_fee,"objectiveAtoms":ordered_objective.to_string()},
        "shared":{"bindingHash":shared_hash,"input":shared_input,"output":shared_output,
            "feeAtoms":shared_fee,"objectiveAtoms":shared_objective.to_string(),"execution":shared},
    })))
}

fn valuation_matches(ranking: &Value, economics: &Value) -> bool {
    ranking["priceBookHash"] == economics["priceBookHash"]
        && ranking["publicationRevision"].as_u64()
            == Some(economics["publicationRevision"].as_u64().unwrap_or(0))
}

pub(crate) fn recheck_execution_selection(
    choice: &Value,
    response: &Value,
    context: &Context,
    exact_out: bool,
) -> Result<()> {
    let bad = || err("EXECUTION_SELECTION_HASH_MISMATCH");
    let parse = |field: &str| -> Result<Amount> {
        choice[field]
            .as_str()
            .and_then(|value| value.parse().ok())
            .ok_or_else(bad)
    };
    let binding = choice["bindingHash"].as_str().ok_or_else(bad)?;
    let input = parse("input")?;
    let output = parse("output")?;
    let fee = audited_cost(response, binding, context, &input, &output, exact_out)
        .map_err(|_| bad())?
        .ok_or_else(bad)?;
    let costs = &response["costs"];
    if !valuation_matches(choice, &costs["transactionEconomics"]) {
        return Err(err("NATIVE_VALUATION_QUOTE_PRICE_CHANGED"));
    }
    let objective =
        fee_adjusted_objective(if exact_out { &input } else { &output }, &fee, exact_out);
    if parse("executionFeeNative")?.to_string() != costs["gasNative"]
        || parse("payerNetNativeDebit")?.to_string() != costs["payerNetNativeDebit"]
        || fee != parse("feeAtoms")?
        || choice["objectiveAtoms"] != objective.to_string()
    {
        return Err(bad());
    }
    Ok(())
}

/// Publish only the selected, successfully executed plan's partial costs. The
/// map identity and parent-audited amounts are checked again at publication.
pub(crate) fn disclose(
    quote: &mut Value,
    ranking: &Value,
    context: &Context,
    plan_hash: &str,
    input: &Amount,
    output: &Amount,
) -> Result<()> {
    let bad = || err("CANDIDATE_COST_DISCLOSURE_BINDING");
    if ranking["selectedPlanHash"] != plan_hash || quote["planHash"] != plan_hash {
        return Err(bad());
    }
    let execution = &ranking["selectedExecution"];
    if execution != &ranking["candidateExecutions"][plan_hash] {
        return Err(bad());
    }
    if execution.is_null() || execution["verification"]["success"] != true {
        if ranking["costAdjustmentApplied"] == true {
            return Err(bad());
        }
        return Ok(());
    }
    if execution["quoteKind"] != quote["kind"] {
        return Err(bad());
    }
    let binding = execution["bindingHash"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(bad)?;
    let exact_out = quote["kind"] == "EXACT_OUT";
    let cost = audited_cost(execution, binding, context, input, output, exact_out)?;
    let economics = &execution["costs"]["transactionEconomics"];
    if ranking["priceBookHash"].is_string() && !valuation_matches(ranking, economics) {
        return Err(bad());
    }
    let original = quote["costs"].clone();
    let mut costs = execution["costs"].clone();
    if !costs.is_object()
        || costs["totalNativeEstimate"] != Value::Null
        || costs["netBuyAmountEstimate"] != Value::Null
        || costs["netSellAmountEstimate"] != Value::Null
        || costs["deductedFromQuoteOutput"] != false
    {
        return Err(bad());
    }
    // Preserve the existing declaration that unvalued activation penalties do
    // not become transaction fees or silently alter the gross output.
    for field in [
        "proposalActivationCostBuyToken",
        "ignoredConfiguredActivationCostBuyToken",
        "configuredActivationCostApplied",
    ] {
        costs[field] = original[field].clone();
    }
    costs["scope"] = if costs["scope"] == "DECLARED_LOCAL_WRAP_APPROVAL_AND_SWAP" {
        "SELECTED_LOCAL_WRAP_APPROVAL_AND_SWAP"
    } else if costs["scope"] == "DECLARED_LOCAL_WRAP_AND_SWAP" {
        "SELECTED_LOCAL_WRAP_AND_SWAP"
    } else if costs["scope"] == "DECLARED_LOCAL_APPROVAL_AND_SWAP" {
        "SELECTED_LOCAL_APPROVAL_AND_SWAP"
    } else {
        "SELECTED_LOCAL_CANDIDATE_TRANSACTION"
    }
    .into();
    costs["selectedPlanHash"] = plan_hash.into();
    costs["completeQuoteCosts"] = false.into();
    costs["quoteRankingApplied"] = ranking["costAdjustmentApplied"].clone();
    if ranking["costAdjustmentApplied"] == true {
        let cost = cost.ok_or_else(bad)?;
        let (amount, token) = if exact_out {
            (input, &context.sell_token)
        } else {
            (output, &context.buy_token)
        };
        let objective = fee_adjusted_objective(amount, &cost, exact_out).to_string();
        if ranking["optimizer"]["selected_cost_token_units"] != cost.to_string()
            || ranking["optimizer"]["signed_objective_token_units"] != objective
        {
            return Err(bad());
        }
        costs["rankingObjective"] = json!({
            "token": token,
            "signedAmountAtoms": objective,
            "feeAtoms": cost,
            "chainFeeCompleteness": costs["chainFeeCompleteness"],
        });
    }
    costs["tokenValuationStatus"] = if costs["transactionEconomics"]["buyTokenFee"].is_string()
        || costs["transactionEconomics"]["sellTokenFee"].is_string()
    {
        "CONFIGURED_ORACLE_AUTHORIZED_WITH_PER_SIDE_AVAILABILITY"
    } else {
        "UNAVAILABLE"
    }
    .into();
    costs["sourceEvidence"] = json!({"kind":"SAME_SELECTED_PLAN_LOCAL_EXECUTION",
        "planHash":plan_hash,"bindingHash":binding,"bundleHash":execution["bundleHash"],
        "workerHash":execution["workerHash"],"quoteViewId":quote["quoteViewId"],
        "snapshotRef":quote["snapshotRef"],"productionVerified":false});
    if ranking["priceBookHash"].is_string() {
        costs["sourceEvidence"]["priceBookHash"] = ranking["priceBookHash"].clone();
        costs["sourceEvidence"]["publicationRevision"] = ranking["publicationRevision"].clone();
    }
    quote["costs"] = costs;
    Ok(())
}

fn audited_cost(
    response: &Value,
    binding: &str,
    context: &Context,
    input: &Amount,
    output: &Amount,
    exact_out: bool,
) -> Result<Option<Amount>> {
    if response["bindingHash"] != binding
        || response["transaction"]["from"] != context.caller
        || response["transaction"]["chain_key"] != context.chain_key
    {
        return Err(err("CANDIDATE_COST_BINDING"));
    }
    if response["verification"]["success"] != true {
        return Ok(None);
    }
    if response["outcome"]["actual_input_consumed"] != input.to_string()
        || response["outcome"]["actual_buy_amount"] != output.to_string()
        || response["costs"]["balanceReconciliation"]["status"] != "MATCHED"
        || response["costs"]["bindingHash"] != binding
        || response["costs"]["chainFeeCompleteness"] != "LOCAL_EVM_ONLY"
    {
        return Err(err("CANDIDATE_COST_MEASUREMENT"));
    }
    audit_native_funding(response, binding, context, input)?;
    let economics = &response["costs"]["transactionEconomics"];
    if economics.is_null() {
        return Ok(None);
    }
    if economics["bindingHash"] != binding
        || economics["recipient"] != context.recipient
        || economics["payerNetNativeDebit"] != response["costs"]["payerNetNativeDebit"]
        || economics["actualInput"] != input.to_string()
        || economics["actualOutput"] != output.to_string()
        || economics["costBasis"] != "SOURCE_AUDITED_PAYER_NET_NATIVE_DEBIT"
    {
        return Err(err("CANDIDATE_COST_VALUATION_BINDING"));
    }
    // Fee conversion can remain valid when the signed net objective is negative
    // or 257 bits wide. The optimizer compares it without clamping/overflow.
    economics[if exact_out {
        "sellTokenFee"
    } else {
        "buyTokenFee"
    }]
    .as_str()
    .map(str::parse)
    .transpose()
}

fn audit_native_funding(
    response: &Value,
    binding: &str,
    context: &Context,
    input: &Amount,
) -> Result<()> {
    let invalid = || err("CANDIDATE_COST_NATIVE_FUNDING");
    let parse = |value: &Value| -> Result<Amount> {
        value
            .as_str()
            .ok_or_else(invalid)?
            .parse()
            .map_err(|_| invalid())
    };
    let costs = &response["costs"];
    let funding = &costs["nativeFunding"];
    if funding["bindingHash"] != binding
        || funding["payer"] != context.caller
        || funding["additionalNativeRequired"] != "0"
    {
        return Err(invalid());
    }
    let balance = parse(&funding["sourceBalanceNative"])?;
    let minimum = parse(&funding["minimumOpeningBalanceNative"])?;
    let total = parse(&funding["totalNetDebitNative"])?;
    let fee = parse(&costs["payerNetNativeDebit"])?;
    let reserve = parse(&costs["maxExecutionReserveNative"])?;
    let value = parse(&response["transaction"]["value"])?;
    let (principal, value_reserve) = match funding["scope"].as_str() {
        Some("DECLARED_ZERO_VALUE_EVM_OPERATIONS") if value == Amount::zero() => {
            (Amount::zero(), value)
        }
        Some("DECLARED_NATIVE_VALUE_EVM_OPERATIONS")
            if value != Amount::zero()
                && context.sell_token == xone_domain::singleton::ZERO_ADDRESS
                && funding["transactionValueReservedNative"]
                    == response["transaction"]["value"]
                && funding["swapPrincipalNative"] == input.to_string()
                && funding["networkFeeDebitNative"] == costs["payerNetNativeDebit"]
                && input <= &value =>
        {
            (input.clone(), value)
        }
        Some("DECLARED_WRAP_AND_SWAP" | "DECLARED_WRAP_APPROVAL_AND_SWAP")
            if value == Amount::zero()
                && funding["networkFeeDebitNative"] == costs["payerNetNativeDebit"] =>
        {
            let wrap = &response["outcome"]["wrap"];
            let principal = parse(&funding["wrappedPrincipalNative"])?;
            let opening_tokens = parse(&wrap["token_before"])?;
            if principal == Amount::zero()
                || &opening_tokens.0 + &principal.0 != input.0
                || wrap["token_after"] != input.to_string()
                || wrap["transaction"]["value"] != funding["wrappedPrincipalNative"]
                || wrap["payer_before"] != funding["sourceBalanceNative"]
            {
                return Err(invalid());
            }
            (principal.clone(), principal)
        }
        _ => return Err(invalid()),
    };
    if balance < minimum
        || minimum < total
        || minimum.0 < reserve.0 + value_reserve.0
        || total.0 != fee.0 + principal.0
    {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record(fee: &str) -> (Context, Value) {
        let context = Context {
            chain_key: "evm:31337".into(),
            caller: "caller".into(),
            recipient: "recipient".into(),
            sell_token: "sell".into(),
            buy_token: "buy".into(),
            slippage_bps: 50,
            deadline_ms: 123,
        };
        let response = json!({"bindingHash":"binding","transaction":{"from":"caller","chain_key":"evm:31337","value":"0"},
            "verification":{"success":true},"outcome":{"actual_input_consumed":"12","actual_buy_amount":"10"},
            "costs":{"bindingHash":"binding","chainFeeCompleteness":"LOCAL_EVM_ONLY","balanceReconciliation":{"status":"MATCHED"},"payerNetNativeDebit":"3","maxExecutionReserveNative":"30",
                "nativeFunding":{"scope":"DECLARED_ZERO_VALUE_EVM_OPERATIONS","bindingHash":"binding","payer":"caller","sourceBalanceNative":"100","minimumOpeningBalanceNative":"30","totalNetDebitNative":"3","additionalNativeRequired":"0"},
                "transactionEconomics":{"bindingHash":"binding","recipient":"recipient","payerNetNativeDebit":"3","actualInput":"12","actualOutput":"10","costBasis":"SOURCE_AUDITED_PAYER_NET_NATIVE_DEBIT","buyTokenFee":fee,"sellTokenFee":fee}}});
        (context, response)
    }
    #[test]
    fn execution_selection_rejects_changed_fees_or_objective() {
        let (context, mut response) = record("4");
        response["costs"]["gasNative"] = "5".into();
        response["costs"]["transactionEconomics"]["priceBookHash"] = "prices".into();
        response["costs"]["transactionEconomics"]["publicationRevision"] = 1.into();
        for (exact_out, objective) in [(false, "6"), (true, "16")] {
            let choice = json!({
                "bindingHash":"binding", "input":"12", "output":"10",
                "feeAtoms":"4", "objectiveAtoms":objective, "executionFeeNative":"5",
                "payerNetNativeDebit":"3", "priceBookHash":"prices", "publicationRevision":1,
            });
            recheck_execution_selection(&choice, &response, &context, exact_out).unwrap();
            let mut changed = response.clone();
            changed["costs"]["gasNative"] = "6".into();
            assert_eq!(
                recheck_execution_selection(&choice, &changed, &context, exact_out)
                    .unwrap_err()
                    .0,
                "EXECUTION_SELECTION_HASH_MISMATCH"
            );
            // A rounded token fee may stay the same when the native debit changes.
            let mut changed = response.clone();
            changed["costs"]["payerNetNativeDebit"] = "4".into();
            changed["costs"]["nativeFunding"]["totalNetDebitNative"] = "4".into();
            changed["costs"]["transactionEconomics"]["payerNetNativeDebit"] = "4".into();
            assert!(audited_cost(
                &changed,
                "binding",
                &context,
                &"12".parse().unwrap(),
                &"10".parse().unwrap(),
                exact_out
            )
            .is_ok());
            assert_eq!(
                recheck_execution_selection(&choice, &changed, &context, exact_out)
                    .unwrap_err()
                    .0,
                "EXECUTION_SELECTION_HASH_MISMATCH"
            );
            let mut changed_choice = choice.clone();
            changed_choice["objectiveAtoms"] = "0".into();
            assert!(
                recheck_execution_selection(&changed_choice, &response, &context, exact_out)
                    .is_err()
            );
            let mut changed = response.clone();
            changed["costs"]["transactionEconomics"]["publicationRevision"] = 2.into();
            assert_eq!(
                recheck_execution_selection(&choice, &changed, &context, exact_out)
                    .unwrap_err()
                    .0,
                "NATIVE_VALUATION_QUOTE_PRICE_CHANGED"
            );
        }
    }
    #[test]
    fn candidate_execution_costs_reject_cross_plan_amount_recipient_and_fee_audits() {
        let (context, response) = record("4");
        let input = "12".parse().unwrap();
        let output = "10".parse().unwrap();
        for exact in [false, true] {
            assert_eq!(
                audited_cost(&response, "binding", &context, &input, &output, exact).unwrap(),
                Some("4".parse().unwrap())
            );
            for pointer in [
                "/bindingHash",
                "/transaction/from",
                "/transaction/chain_key",
                "/outcome/actual_input_consumed",
                "/outcome/actual_buy_amount",
                "/costs/bindingHash",
                "/costs/chainFeeCompleteness",
                "/costs/balanceReconciliation/status",
                "/costs/nativeFunding/bindingHash",
                "/costs/nativeFunding/payer",
                "/costs/nativeFunding/additionalNativeRequired",
                "/costs/transactionEconomics/bindingHash",
                "/costs/transactionEconomics/recipient",
                "/costs/transactionEconomics/payerNetNativeDebit",
                "/costs/transactionEconomics/actualInput",
                "/costs/transactionEconomics/actualOutput",
                "/costs/transactionEconomics/costBasis",
            ] {
                let mut bad = response.clone();
                *bad.pointer_mut(pointer).unwrap() = "changed".into();
                assert!(
                    audited_cost(&bad, "binding", &context, &input, &output, exact).is_err(),
                    "{pointer}"
                );
            }
        }
    }
    #[test]
    fn candidate_native_funding_binds_principal_and_rejects_underfunding() {
        let input = "12".parse().unwrap();
        let output = "10".parse().unwrap();
        for wrapped in [false, true] {
            let (mut context, mut response) = record("4");
            let funding = &mut response["costs"]["nativeFunding"];
            funding["minimumOpeningBalanceNative"] = if wrapped { "42" } else { "50" }.into();
            funding["totalNetDebitNative"] = "15".into();
            funding["networkFeeDebitNative"] = "3".into();
            if wrapped {
                funding["scope"] = "DECLARED_WRAP_AND_SWAP".into();
                funding["minimumOpeningBalanceNative"] = "41".into();
                funding["totalNetDebitNative"] = "14".into();
                funding["wrappedPrincipalNative"] = "11".into();
                response["outcome"]["wrap"] = json!({"token_before":"1","token_after":"12",
                    "transaction":{"value":"11"},"payer_before":"100"});
            } else {
                funding["scope"] = "DECLARED_NATIVE_VALUE_EVM_OPERATIONS".into();
                funding["transactionValueReservedNative"] = "20".into();
                funding["swapPrincipalNative"] = "12".into();
                response["transaction"]["value"] = "20".into();
                context.sell_token = xone_domain::singleton::ZERO_ADDRESS.into();
            }
            assert_eq!(
                audited_cost(&response, "binding", &context, &input, &output, true).unwrap(),
                Some("4".parse().unwrap())
            );
            for (field, wrong) in [
                ("sourceBalanceNative", "1"),
                ("minimumOpeningBalanceNative", "40"),
                ("totalNetDebitNative", "3"),
                ("networkFeeDebitNative", "15"),
                (
                    if wrapped {
                        "wrappedPrincipalNative"
                    } else {
                        "swapPrincipalNative"
                    },
                    "10",
                ),
            ] {
                let mut changed = response.clone();
                changed["costs"]["nativeFunding"][field] = wrong.into();
                assert_eq!(
                    audited_cost(&changed, "binding", &context, &input, &output, true)
                        .unwrap_err()
                        .0,
                    "CANDIDATE_COST_NATIVE_FUNDING",
                    "{field}"
                );
            }
        }
    }
    #[test]
    fn candidate_costs_preserve_negative_and_wide_objectives_and_unknown_execution() {
        let (context, mut response) = record("20");
        let input = "12".parse().unwrap();
        let output = "10".parse().unwrap();
        response["costs"]["transactionEconomics"]["feeAdjustedBuyAmount"] = Value::Null;
        response["costs"]["transactionEconomics"]["buyUnavailableReason"] =
            "NETWORK_FEE_EXCEEDS_GROSS_OUTPUT".into();
        assert_eq!(
            audited_cost(&response, "binding", &context, &input, &output, false).unwrap(),
            Some("20".parse().unwrap())
        );
        let max = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
        response["costs"]["transactionEconomics"]["sellTokenFee"] = max.into();
        assert_eq!(
            audited_cost(&response, "binding", &context, &input, &output, true).unwrap(),
            Some(max.parse().unwrap())
        );
        response["costs"]["transactionEconomics"]["buyTokenFee"] = Value::Null;
        assert!(
            audited_cost(&response, "binding", &context, &input, &output, false)
                .unwrap()
                .is_none()
        );
        response["verification"]["success"] = false.into();
        assert!(
            audited_cost(&response, "binding", &context, &input, &output, true)
                .unwrap()
                .is_none()
        );
    }
    fn disclosure_record(exact: bool, fee: &str) -> (Context, Value, Value) {
        let (context, mut execution) = record(fee);
        execution["quoteKind"] = if exact { "EXACT_OUT" } else { "EXACT_IN" }.into();
        execution["bundleHash"] = "bundle".into();
        execution["workerHash"] = "worker".into();
        let c = &mut execution["costs"];
        c["scope"] = "DECLARED_LOCAL_EVM_TRANSACTION".into();
        c["authority"] = "PROVIDED_LOCAL_STATE".into();
        c["gasUnits"] = "42".into();
        c["gasNative"] = "3".into();
        c["nativeKnownSubtotal"] = "3".into();
        c["totalNativeEstimate"] = Value::Null;
        c["netBuyAmountEstimate"] = Value::Null;
        c["netSellAmountEstimate"] = Value::Null;
        c["deductedFromQuoteOutput"] = false.into();
        c["feeBreakdown"] = json!([{"kind":"EVM_EXECUTION","amountNative":"3"}]);
        let amount = if exact { "12" } else { "10" }.parse().unwrap();
        let score = fee_adjusted_objective(&amount, &fee.parse().unwrap(), exact).to_string();
        let ranking = json!({"selectedPlanHash":"plan","selectedExecution":execution,
            "candidateExecutions":{"plan":execution},"costAdjustmentApplied":true,
            "optimizer":{"selected_cost_token_units":fee,"signed_objective_token_units":score}});
        let quote = json!({"kind":if exact {"EXACT_OUT"} else {"EXACT_IN"},"planHash":"plan",
            "quoteViewId":"view","snapshotRef":{"block":"source"},
            "costs":crate::cost_fallback::costs(&"7".parse().unwrap())});
        (context, ranking, quote)
    }
    #[test]
    fn selected_candidate_cost_disclosure_reuses_audited_fees_without_claiming_complete_net() {
        for exact in [false, true] {
            for fee in [
                "4",
                "20",
                "115792089237316195423570985008687907853269984665640564039457584007913129639935",
            ] {
                let (context, ranking, mut quote) = disclosure_record(exact, fee);
                disclose(
                    &mut quote,
                    &ranking,
                    &context,
                    "plan",
                    &"12".parse().unwrap(),
                    &"10".parse().unwrap(),
                )
                .unwrap();
                let costs = &quote["costs"];
                for field in [
                    "gasUnits",
                    "gasNative",
                    "nativeKnownSubtotal",
                    "payerNetNativeDebit",
                    "transactionEconomics",
                    "feeBreakdown",
                    "bindingHash",
                ] {
                    assert_eq!(
                        costs[field], ranking["selectedExecution"]["costs"][field],
                        "{field}"
                    );
                }
                assert_eq!(costs["scope"], "SELECTED_LOCAL_CANDIDATE_TRANSACTION");
                assert_eq!(costs["sourceEvidence"]["planHash"], "plan");
                assert_eq!(costs["sourceEvidence"]["quoteViewId"], "view");
                assert_eq!(costs["sourceEvidence"]["snapshotRef"], quote["snapshotRef"]);
                assert_eq!(costs["completeQuoteCosts"], false);
                assert_eq!(
                    costs["rankingObjective"]["token"],
                    if exact { "sell" } else { "buy" }
                );
                assert_eq!(costs["rankingObjective"]["feeAtoms"], fee);
                assert_eq!(
                    costs["rankingObjective"]["signedAmountAtoms"],
                    ranking["optimizer"]["signed_objective_token_units"]
                );
                assert_eq!(
                    costs["rankingObjective"]["chainFeeCompleteness"],
                    "LOCAL_EVM_ONLY"
                );
                assert_eq!(costs["sourceEvidence"]["productionVerified"], false);
                assert_eq!(costs["ignoredConfiguredActivationCostBuyToken"], "7");
                assert_eq!(costs["proposalActivationCostBuyToken"], "0");
                assert_eq!(costs["configuredActivationCostApplied"], false);
                assert!(costs["totalNativeEstimate"].is_null());
                assert!(costs["netBuyAmountEstimate"].is_null());
                assert!(costs["netSellAmountEstimate"].is_null());
                assert_eq!(costs["deductedFromQuoteOutput"], false);
            }
        }
    }
    #[test]
    fn selected_candidate_disclosure_does_not_borrow_other_plans_or_price_missing_fees() {
        for exact in [false, true] {
            let (context, mut ranking, mut quote) = disclosure_record(exact, "4");
            let original = quote.clone();
            ranking["candidateExecutions"]["other"] = ranking["selectedExecution"].clone();
            ranking["candidateExecutions"]
                .as_object_mut()
                .unwrap()
                .remove("plan");
            ranking["selectedExecution"] = Value::Null;
            ranking["costAdjustmentApplied"] = false.into();
            disclose(
                &mut quote,
                &ranking,
                &context,
                "plan",
                &"12".parse().unwrap(),
                &"10".parse().unwrap(),
            )
            .unwrap();
            assert_eq!(quote, original);
            let (context, mut ranking, mut quote) = disclosure_record(exact, "4");
            ranking["costAdjustmentApplied"] = false.into();
            ranking["selectedExecution"]["verification"]["success"] = false.into();
            ranking["candidateExecutions"]["plan"] = ranking["selectedExecution"].clone();
            disclose(
                &mut quote,
                &ranking,
                &context,
                "plan",
                &"12".parse().unwrap(),
                &"10".parse().unwrap(),
            )
            .unwrap();
            assert_eq!(quote, original);
            let (context, mut ranking, mut quote) = disclosure_record(exact, "4");
            ranking["costAdjustmentApplied"] = false.into();
            ranking["selectedExecution"]["costs"]["transactionEconomics"]["buyTokenFee"] =
                Value::Null;
            ranking["selectedExecution"]["costs"]["transactionEconomics"]["sellTokenFee"] =
                Value::Null;
            ranking["candidateExecutions"]["plan"] = ranking["selectedExecution"].clone();
            disclose(
                &mut quote,
                &ranking,
                &context,
                "plan",
                &"12".parse().unwrap(),
                &"10".parse().unwrap(),
            )
            .unwrap();
            assert_eq!(quote["costs"]["gasNative"], "3");
            assert_eq!(quote["costs"]["tokenValuationStatus"], "UNAVAILABLE");
            assert_eq!(quote["costs"]["quoteRankingApplied"], false);
        }
    }
    #[test]
    fn selected_candidate_disclosure_rejects_cross_plan_bindings_amounts_and_scores() {
        for mode in [
            "selected-plan",
            "quote-plan",
            "map",
            "binding",
            "caller",
            "recipient",
            "input",
            "output",
            "kind",
            "score",
            "objective",
            "unknown-score",
            "unknown-fee",
            "total",
            "net",
            "deducted",
            "price-book",
            "publication-revision",
        ] {
            let (context, mut ranking, mut quote) = disclosure_record(false, "4");
            match mode {
                "selected-plan" => ranking["selectedPlanHash"] = "other".into(),
                "quote-plan" => quote["planHash"] = "other".into(),
                "map" => ranking["candidateExecutions"]["plan"] = Value::Null,
                "binding" => ranking["selectedExecution"]["costs"]["bindingHash"] = "other".into(),
                "caller" => ranking["selectedExecution"]["transaction"]["from"] = "other".into(),
                "recipient" => {
                    ranking["selectedExecution"]["costs"]["transactionEconomics"]["recipient"] =
                        "other".into()
                }
                "input" => {
                    ranking["selectedExecution"]["outcome"]["actual_input_consumed"] = "13".into()
                }
                "output" => {
                    ranking["selectedExecution"]["outcome"]["actual_buy_amount"] = "11".into()
                }
                "kind" => ranking["selectedExecution"]["quoteKind"] = "EXACT_OUT".into(),
                "score" => ranking["optimizer"]["selected_cost_token_units"] = "5".into(),
                "objective" => ranking["optimizer"]["signed_objective_token_units"] = "7".into(),
                "unknown-score" => ranking["optimizer"]["selected_cost_token_units"] = Value::Null,
                "unknown-fee" => {
                    ranking["selectedExecution"]["costs"]["transactionEconomics"]["buyTokenFee"] =
                        Value::Null
                }
                "total" => {
                    ranking["selectedExecution"]["costs"]["totalNativeEstimate"] = "3".into()
                }
                "net" => ranking["selectedExecution"]["costs"]["netBuyAmountEstimate"] = "6".into(),
                "price-book" => ranking["priceBookHash"] = "other-book".into(),
                "publication-revision" => {
                    ranking["priceBookHash"] = "book".into();
                    ranking["publicationRevision"] = 8.into();
                    let economics =
                        &mut ranking["selectedExecution"]["costs"]["transactionEconomics"];
                    economics["priceBookHash"] = "book".into();
                    economics["publicationRevision"] = 7.into();
                }
                _ => ranking["selectedExecution"]["costs"]["deductedFromQuoteOutput"] = true.into(),
            }
            if mode != "map" {
                ranking["candidateExecutions"]["plan"] = ranking["selectedExecution"].clone();
            }
            assert!(
                disclose(
                    &mut quote,
                    &ranking,
                    &context,
                    "plan",
                    &"12".parse().unwrap(),
                    &"10".parse().unwrap()
                )
                .is_err(),
                "{mode}"
            );
        }
    }
    #[tokio::test]
    async fn candidate_cost_bridge_cancels_owned_execution_and_preserves_errors() {
        let cancelled = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let guard = crate::CancelOnDrop(dropped.clone());
        let execution = async move {
            let _guard = guard;
            std::future::pending::<Result<Value>>().await
        };
        let signal = cancelled.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            signal.store(true, Ordering::Release);
        });
        let error = tokio::time::timeout(
            Duration::from_secs(1),
            await_execution(execution, cancelled),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(error.0, "CANCELLED");
        assert!(dropped.load(Ordering::Acquire));
        let control = Arc::new(AtomicBool::new(false));
        for code in [
            "SIMULATION_WORKER_PROTOCOL",
            "SIMULATION_BUSY",
            "SIMULATION_TIMEOUT",
        ] {
            let error = await_execution(async { Err(err(code)) }, control.clone())
                .await
                .unwrap_err();
            assert_eq!(error.0, code);
            assert!(!control.load(Ordering::Acquire));
        }
        assert_eq!(
            await_execution(async { Ok(json!(1)) }, control.clone())
                .await
                .unwrap(),
            json!(1)
        );
        assert!(!control.load(Ordering::Acquire));
    }
}
