//! Compare retained, independently simulated OP transactions at one quote view.
use crate::{
    failure, load_simulation_quote, local_simulation::Selection, now_ms, read_execution_request,
    valid_candidate_hash, Api, HttpError,
};
use axum::{
    extract::{Path, Request, State},
    http::HeaderMap,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};
use xone_domain::{err, hash, Amount, Result, SnapshotRef};
use xone_optimizer::cost_scoring::fee_adjusted_objective;

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ComparisonRequest {
    #[serde(default)]
    alternate_quote_ids: Vec<String>,
    primary_shared_candidate_hash: Option<String>,
    #[serde(default)]
    alternate_shared_candidates: Vec<SharedSelection>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SharedSelection {
    quote_id: String,
    candidate_hash: String,
}

struct Candidate<'a> {
    snapshot: &'a SnapshotRef,
    plan_hash: &'a str,
    input: &'a Amount,
    output: &'a Amount,
    exact_out: Option<(&'a Amount, &'a Amount)>,
    simulation: Option<&'a Value>,
}

impl<'a> From<&'a Selection> for Candidate<'a> {
    fn from(selection: &'a Selection) -> Self {
        match selection {
            Selection::ExactIn(quote) => Self {
                snapshot: &quote.plan.snapshot,
                plan_hash: &quote.plan.plan_hash,
                input: &quote.plan.allocation.sell_amount,
                output: &quote.plan.allocation.gross_buy_amount,
                exact_out: None,
                simulation: quote.simulation_evidence.as_ref(),
            },
            Selection::ExactOut(quote) => Self {
                snapshot: &quote.plan.snapshot,
                plan_hash: &quote.plan.plan_hash,
                input: &quote.plan.allocation.required_input,
                output: quote.plan.allocation.gross_output(),
                exact_out: Some((
                    &quote.plan.allocation.target_output,
                    &quote.plan.allocation.input_budget,
                )),
                simulation: quote.simulation_evidence.as_ref(),
            },
        }
    }
}

fn compatible(primary: &Selection, other: &Selection) -> bool {
    let (a, b) = (Candidate::from(primary), Candidate::from(other));
    let (x, y) = (primary.context(), other.context());
    a.snapshot == b.snapshot
        && primary.view().view_id == other.view().view_id
        && x.chain_key == y.chain_key
        && x.caller == y.caller
        && x.recipient == y.recipient
        && x.sell_token == y.sell_token
        && x.buy_token == y.buy_token
        && x.slippage_bps == y.slippage_bps
        && a.exact_out == b.exact_out
        && (a.exact_out.is_some() || a.input == b.input)
}

fn score(
    id: &str,
    selection: &Selection,
    shared_hash: Option<&str>,
    (book, revision): (&str, u64),
) -> Result<(impl Ord, Value)> {
    let candidate = Candidate::from(selection);
    let context = selection.context();
    let invalid = || err("SIGNED_OP_COMPARISON_EVIDENCE_MISMATCH");
    let missing = || err("SIGNED_OP_COMPARISON_EVIDENCE_REQUIRED");
    let shared_input;
    let shared_output;
    let (evidence, input, output) = if let Some(digest) = shared_hash {
        use crate::local_simulation::SharedCandidate;
        let evidence = match selection {
            Selection::ExactIn(quote) => quote.shared_op_evidence.get(digest),
            Selection::ExactOut(quote) => quote.shared_op_evidence.get(digest),
        }
        .ok_or_else(missing)?;
        let flow = [
            SharedCandidate::Dag(digest.into()),
            SharedCandidate::Prefix(digest.into()),
            SharedCandidate::Suffix(digest.into()),
        ]
        .into_iter()
        .find(|flow| evidence[flow.response_field()] == digest)
        .ok_or_else(invalid)?;
        let row = crate::shared_candidates::find_evidence(
            &selection.response()["quality"],
            flow.quality_field(),
            digest,
        )
        .ok_or_else(invalid)?;
        if row["basisPlanHash"] != evidence["sharedBasisPlanHash"] {
            return Err(invalid());
        }
        shared_input = row["candidate"]["sellAmount"]
            .as_str()
            .ok_or_else(invalid)?
            .parse::<Amount>()?;
        shared_output = row["candidate"]["buyAmount"]
            .as_str()
            .ok_or_else(invalid)?
            .parse::<Amount>()?;
        if candidate
            .exact_out
            .map_or(&shared_input != candidate.input, |(target, budget)| {
                &shared_output != target || &shared_input > budget
            })
        {
            return Err(invalid());
        }
        (evidence, &shared_input, &shared_output)
    } else {
        (
            candidate.simulation.ok_or_else(missing)?,
            candidate.input,
            candidate.output,
        )
    };
    let costs = &evidence["costs"];
    let economics = &costs["transactionEconomics"];
    let source = &costs["sourceEvidence"];
    let exact_out = candidate.exact_out.is_some();
    let kind = if exact_out { "EXACT_OUT" } else { "EXACT_IN" };
    if evidence["verification"]["success"] != true
        || evidence["verification"]["level"] != "LOCAL_SIGNED_HISTORICAL_OP_EXECUTED"
        || costs["chainFeeCompleteness"] != "SIGNED_LOCAL_HISTORICAL_OP_TRANSACTION"
        || costs["balanceReconciliation"]["status"] != "MATCHED"
        || source["kind"] != "AUDITED_SIGNED_OP_TRANSACTION"
    {
        return Err(err("SIGNED_OP_COMPARISON_EVIDENCE_REQUIRED"));
    }
    if evidence["quoteId"] != id
        || evidence["planHash"] != candidate.plan_hash
        || evidence["quoteKind"] != kind
        || evidence["quoteViewId"] != selection.view().view_id
        || evidence["snapshotRef"]
            != serde_json::to_value(candidate.snapshot).map_err(|_| invalid())?
        || evidence["transaction"]["chain_key"] != context.chain_key
        || evidence["transaction"]["from"] != context.caller
        || economics["feePayer"] != context.caller
        || economics["recipient"] != context.recipient
        || economics["costBasis"] != "SOURCE_AUDITED_PAYER_NET_NATIVE_DEBIT"
        || evidence["outcome"]["actual_input_consumed"] != input.to_string()
        || evidence["outcome"]["actual_buy_amount"] != output.to_string()
        || economics["actualInput"] != evidence["outcome"]["actual_input_consumed"]
        || economics["actualOutput"] != evidence["outcome"]["actual_buy_amount"]
        || economics["payerNetNativeDebit"] != costs["payerNetNativeDebit"]
        || economics["grossChainFeeNative"] != costs["nativeKnownSubtotal"]
        || source["receiptHash"] != evidence["outcome"]["receipt_hash"]
    {
        return Err(invalid());
    }
    let binding = evidence["bindingHash"]
        .as_str()
        .filter(|value| valid_candidate_hash(value))
        .ok_or_else(invalid)?;
    if costs["bindingHash"] != binding || economics["bindingHash"] != binding {
        return Err(invalid());
    }
    let tx_hash = source["transactionHash"]
        .as_str()
        .and_then(|value| value.strip_prefix("0x"))
        .filter(|value| valid_candidate_hash(value))
        .ok_or_else(invalid)?;
    if source["transactionHash"] != evidence["outcome"]["op_fees"]["transaction_hash"]
        || [
            &source["receiptHash"],
            &source["signedEnvelopeSha256"],
            &source["sourceFixtureHash"],
            &source["rollupAttributesSha256"],
            &evidence["bundleHash"],
            &evidence["workerHash"],
        ]
        .iter()
        .any(|value| !value.as_str().is_some_and(valid_candidate_hash))
    {
        return Err(invalid());
    }
    let fee: Amount = economics[if exact_out {
        "sellTokenFee"
    } else {
        "buyTokenFee"
    }]
    .as_str()
    .ok_or_else(|| err("SIGNED_OP_COMPARISON_PRICE_UNAVAILABLE"))?
    .parse()?;
    if economics["priceBookHash"] != book
        || economics["publicationRevision"].as_u64().unwrap_or(0) != revision
    {
        return Err(err("NATIVE_VALUATION_QUOTE_PRICE_CHANGED"));
    }
    let amount = if exact_out { input } else { output };
    let objective = fee_adjusted_objective(amount, &fee, exact_out);
    let mut row = json!({
            "quoteId":id,
            "planHash":candidate.plan_hash,
            "bindingHash":binding,
            "transactionHash":format!("0x{tx_hash}"),
            "receiptHash":source["receiptHash"],
            "signedEnvelopeSha256":source["signedEnvelopeSha256"],
            "sourceFixtureHash":source["sourceFixtureHash"],
            "rollupAttributesSha256":source["rollupAttributesSha256"],
            "bundleHash":evidence["bundleHash"],
            "workerHash":evidence["workerHash"],
            "input":input,
            "output":output,
            "gasNative":costs["gasNative"],
            "l1DataNative":costs["l1DataNative"],
            "operatorNative":costs["operatorNative"],
            "payerNetNativeDebit":costs["payerNetNativeDebit"],
            "feeAtoms":fee,
            "signedObjectiveAtoms":objective.to_string(),
    });
    if let Some(digest) = shared_hash {
        row["sharedCandidateHash"] = digest.into();
        row["sharedBasisPlanHash"] = evidence["sharedBasisPlanHash"].clone();
    }
    Ok((objective, row))
}

pub(super) async fn compare(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Request,
) -> std::result::Result<Json<Value>, HttpError> {
    api.authorize(&headers).map_err(failure)?;
    api.rate_limit().map_err(failure)?;
    let deadline =
        Instant::now() + Duration::from_millis(api.config.config.simulation.timeout_ms.min(60_000));
    let body: ComparisonRequest =
        read_execution_request(&api, request, deadline, "INVALID_SIGNED_OP_COMPARISON").await?;
    let mut requested = vec![(id, body.primary_shared_candidate_hash)];
    requested.extend(body.alternate_quote_ids.into_iter().map(|id| (id, None)));
    requested.extend(
        body.alternate_shared_candidates
            .into_iter()
            .map(|s| (s.quote_id, Some(s.candidate_hash))),
    );
    if requested.len() < 2
        || requested.len()
            > api
                .config
                .config
                .simulation
                .candidate_cost_max_plans
                .min(16)
        || requested.iter().any(|(id, digest)| {
            !valid_candidate_hash(id.strip_prefix("xo-").unwrap_or(id))
                || digest
                    .as_deref()
                    .is_some_and(|digest| !valid_candidate_hash(digest))
        })
        || requested.iter().collect::<BTreeSet<_>>().len() != requested.len()
    {
        return Err(failure(err("INVALID_SIGNED_OP_COMPARISON")));
    }
    let selections = requested
        .iter()
        .map(|(id, _)| load_simulation_quote(&api, id))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let primary = &selections[0];
    let backend = api
        .evm_simulation_for(&primary.context().chain_key)
        .filter(|backend| backend.has_op_source())
        .ok_or_else(|| failure(err("EXECUTION_ADAPTER_UNSUPPORTED")))?
        .pin_prices()
        .map_err(failure)?;
    let price = backend
        .price_identity()
        .ok_or_else(|| failure(err("SIGNED_OP_COMPARISON_PRICE_UNAVAILABLE")))?;
    let exact_out = Candidate::from(primary).exact_out.is_some();
    let mut plans = BTreeSet::new();
    let mut transactions = BTreeSet::new();
    let mut rows = Vec::<Value>::new();
    let mut best = None;
    let mut preferred = 0;
    for ((id, shared_hash), selection) in requested.iter().zip(&selections) {
        if selection.expires() <= now_ms() {
            return Err(failure(err("QUOTE_EXPIRED")));
        }
        if !compatible(primary, selection) {
            return Err(failure(err("SIGNED_OP_COMPARISON_INCOMPATIBLE_QUOTE")));
        }
        api.check_view(selection.view()).map_err(failure)?;
        api.check_quote_prices(selection.response())
            .map_err(failure)?;
        let (objective, row) =
            score(id, selection, shared_hash.as_deref(), price).map_err(failure)?;
        if rows.first().is_some_and(|first| {
            [
                "bundleHash",
                "workerHash",
                "sourceFixtureHash",
                "rollupAttributesSha256",
            ]
            .iter()
            .any(|field| row[*field] != first[*field])
        }) {
            return Err(failure(err("SIGNED_OP_COMPARISON_EVIDENCE_MISMATCH")));
        }
        let transaction_hash = row["transactionHash"]
            .as_str()
            .ok_or_else(|| failure(err("SIGNED_OP_COMPARISON_EVIDENCE_MISMATCH")))?;
        if !plans.insert(
            shared_hash
                .as_deref()
                .unwrap_or(Candidate::from(selection).plan_hash),
        ) || !transactions.insert(transaction_hash.to_owned())
        {
            return Err(failure(err("SIGNED_OP_COMPARISON_DUPLICATE_PLAN")));
        }
        if best.as_ref().is_none_or(|old| {
            if exact_out {
                &objective < old
            } else {
                &objective > old
            }
        }) {
            preferred = rows.len();
            best = Some(objective);
        }
        rows.push(row);
    }
    for selection in &selections {
        api.check_cached_state_policy(selection.view(), selection.response(), deadline)
            .await
            .map_err(failure)?;
    }
    for selection in &selections {
        api.check_view(selection.view()).map_err(failure)?;
        if selection.expires() <= now_ms() {
            return Err(failure(err("QUOTE_EXPIRED")));
        }
    }
    backend.check_current_prices().map_err(failure)?;
    if Instant::now() >= deadline {
        return Err(failure(err("BUDGET_EXHAUSTED")));
    }
    let mut comparison = json!({
        "scope":"REQUESTED_SIGNED_LOCAL_OP_TRANSACTIONS",
        "chainFeeCompleteness":"SIGNED_LOCAL_HISTORICAL_OP_TRANSACTION",
        "objective":if exact_out {"MINIMUM_INPUT_PLUS_NETWORK_FEE"} else {"MAXIMUM_OUTPUT_MINUS_NETWORK_FEE"},
        "objectiveToken":if exact_out {&primary.context().sell_token} else {&primary.context().buy_token},
        "quoteViewId":primary.view().view_id,
        "snapshotRef":Candidate::from(primary).snapshot,
        "priceBookHash":price.0,
        "publicationRevision":price.1,
        "preferredQuoteId":rows[preferred]["quoteId"],
        "additionalOperationsIncluded":false,
        "productionVerified":false,
        "candidates":rows,
    });
    if let Some(digest) = rows[preferred].get("sharedCandidateHash") {
        comparison["preferredSharedCandidateHash"] = digest.clone();
    }
    comparison["comparisonHash"] = hash(&comparison).map_err(failure)?.into();
    Ok(Json(comparison))
}
