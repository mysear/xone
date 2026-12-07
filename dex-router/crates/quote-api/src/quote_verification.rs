use super::{
    candidate_costs, err, evm_receipt, hash, json, local_simulation, now_ms, state_policy, Api,
    Instant, QuoteView, Result, Value,
};
use std::sync::Arc;
use xone_domain::singleton::ZERO_ADDRESS;

pub(super) fn is_verified_v2_execution(quote: &Value) -> bool {
    let verification = &quote["verification"];
    verification["level"] == "VERIFIED"
        && verification["simulatorVersion"]
            == xone_simulation::evm_fixture::ATOMIC_V2_CANCUN_SIMULATOR_VERSION
        && verification["executionSelectionHash"] == quote["executionSelectionHash"]
}

impl Api {
    pub(super) fn verified_backend(
        &self,
        verification: &str,
        chain: &str,
        sell: &str,
        buy: &str,
    ) -> Result<Option<Arc<local_simulation::LocalSimulation>>> {
        if verification != "VERIFIED" {
            return Ok(None);
        }
        let backend = self.local_simulation.as_ref().filter(|backend| {
            chain == self.config.config.simulation.evm_cancun_verified_chain
                && sell != ZERO_ADDRESS
                && buy != ZERO_ADDRESS
                && !backend.has_op_source()
                && backend.fixture().execution_environment.fork == "cancun"
                && backend
                    .fixture()
                    .execution_environment
                    .parent_beacon_block_root
                    .is_some()
        });
        backend
            .cloned()
            .map(Some)
            .ok_or_else(|| err("INDEPENDENT_SIMULATION_UNAVAILABLE"))
    }

    pub(super) async fn finalize_quote_execution(
        &self,
        verified_backend: Option<Arc<local_simulation::LocalSimulation>>,
        cost_backend: Option<&Arc<local_simulation::LocalSimulation>>,
        selected: local_simulation::Selection,
        response: &mut Value,
        deadline: Instant,
    ) -> Result<Option<Value>> {
        let preferred = if let Some(backend) = cost_backend {
            candidate_costs::disclose_shared_comparisons(
                &self.config,
                backend,
                selected.clone(),
                state_policy::allocation_refinement_cutoff(deadline),
                response,
            )
            .await?
        } else {
            None
        };
        let Some(backend) = verified_backend else {
            if let Some(preferred) = preferred {
                preferred.apply(&selected, response)?;
            }
            return Ok(None);
        };
        let chain = self
            .config
            .config
            .chains
            .iter()
            .find(|chain| chain.key == selected.context().chain_key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        self.check_verified_view(selected.view(), selected.expires())?;
        let backend = if self.config.config.simulation.evm_cancun_verified_rpc_state {
            if backend.fixture().state_anchor.chain_key != chain.key
                || backend.fixture().state_anchor.genesis_hash != chain.genesis_hash
            {
                return Err(err("INDEPENDENT_SIMULATION_UNAVAILABLE"));
            }
            let fixture = evm_receipt::refresh_simulation_fixture(
                self,
                backend.fixture(),
                &selected.view().reference.block,
                deadline,
            )
            .await
            .map_err(verification_error)?;
            let caller = selected.context().caller.clone();
            let prepared = tokio::task::spawn_blocking(move || {
                backend.with_verified_fixture(fixture, &caller)
            });
            tokio::time::timeout_at(deadline.into(), prepared)
                .await
                .map_err(|_| err("BUDGET_EXHAUSTED"))?
                .map_err(|_| err("SIMULATION_FAILED"))?
                .map_err(|_| err("SIMULATION_FAILED"))?
        } else {
            if !backend.matches_snapshot(&selected.view().reference, &chain.genesis_hash) {
                return Err(err("INDEPENDENT_SIMULATION_UNAVAILABLE"));
            }
            backend
        };
        if let Some(preferred) = preferred {
            let mut candidate_quote = response.clone();
            preferred.apply(&selected, &mut candidate_quote)?;
            // Keep half of the remaining request time for independent verification
            // of the ordered candidate if the preferred one fails locally or at the node.
            let shared_deadline = state_policy::candidate_refinement_cutoff(deadline);
            match self
                .verify_execution(&backend, &selected, &mut candidate_quote, shared_deadline)
                .await
            {
                Ok(evidence) => {
                    *response = candidate_quote;
                    return Ok(Some(evidence));
                }
                Err(error)
                    if matches!(
                        error.0.as_str(),
                        "INDEPENDENT_SIMULATION_UNAVAILABLE"
                            | "SIMULATION_FAILED"
                            | "BUDGET_EXHAUSTED"
                    ) =>
                {
                    if error.0 == "BUDGET_EXHAUSTED" {
                        response["quality"]["budgetExhausted"] = true.into();
                        response["quality"]["costRanking"]["sharedSimulationDeadlineHit"] = true.into();
                    }
                    response["quality"]["costRanking"]["sharedVerificationFallback"] =
                        error.0.into();
                }
                Err(error) => return Err(error),
            }
        }
        self.verify_execution(&backend, &selected, response, deadline)
            .await
            .map(Some)
    }

    async fn verify_execution(
        &self,
        backend: &Arc<local_simulation::LocalSimulation>,
        selected: &local_simulation::Selection,
        quote: &mut Value,
        deadline: Instant,
    ) -> Result<Value> {
        self.check_verified_view(selected.view(), selected.expires())?;
        let execution_selection = quote["executionSelectionHash"].as_str();
        let choice = &quote["quality"]["costRanking"]["executionSelection"];
        let replay = if let Some(selection_hash) = execution_selection {
            if choice["selectionHash"] != selection_hash {
                return Err(err("EXECUTION_SELECTION_HASH_MISMATCH"));
            }
            if choice["executionBlockHash"] != backend.fixture().execution_environment.block_hash {
                return Err(err("SNAPSHOT_REORGED"));
            }
            let shared = local_simulation::SharedCandidate::from_execution_selection(choice)?;
            let replay = backend
                .clone()
                .execute_shared(self.config.clone(), selected.clone(), deadline, shared)
                .await
                .map_err(verification_error)?;
            candidate_costs::recheck_execution_selection(
                choice,
                &replay,
                selected.context(),
                matches!(selected, local_simulation::Selection::ExactOut(_)),
            )?;
            replay
        } else {
            backend
                .clone()
                .execute(self.config.clone(), selected.clone(), deadline)
                .await
                .map_err(verification_error)?
        };
        let native = evm_receipt::compare_simulation(
            self,
            backend.fixture(),
            selected.context(),
            &replay,
            None,
            deadline,
        )
        .await
        .map_err(verification_error)?;
        if !native["settlement"].is_object()
            || native["settlement"]["actualInputConsumed"] != quote["consumedIn"]
            || native["settlement"]["actualBuyAmount"] != quote["grossBuyAmount"]
            || execution_selection.is_some()
                && replay["outcome"]["simulator_version"]
                    != xone_simulation::evm_fixture::ATOMIC_V2_CANCUN_SIMULATOR_VERSION
        {
            return Err(err("SIMULATION_FAILED"));
        }
        self.check_verified_view(selected.view(), selected.expires())?;
        let simulator_version = &replay["outcome"]["simulator_version"];
        let plan_hash = &quote["planHash"];
        let mut evidence = json!({
            "planHash":plan_hash,"snapshotRef":selected.view().reference,
            "requestHash":quote["requestHash"],"workerHash":replay["workerHash"],
            "bundleHash":replay["bundleHash"],"simulatorVersion":simulator_version,
            "nodeSimulation":native,
        });
        if let Some(hash) = execution_selection {
            evidence["executionSelectionHash"] = hash.into();
        }
        let mut verification = json!({
            "level":"VERIFIED","success":true,"planHash":plan_hash,
            "simulatorVersion":simulator_version,"evidenceId":hash(&evidence)?,
        });
        if let Some(hash) = execution_selection {
            verification["executionSelectionHash"] = hash.into();
        }
        quote["verification"] = verification;
        Ok(evidence)
    }

    pub(super) async fn recheck_verified_quote(
        &self,
        evidence: Option<&Value>,
        view: &QuoteView,
        expires: u64,
        deadline: Instant,
    ) -> Result<()> {
        self.check_verified_view(view, expires)?;
        let source = &view.reference.block;
        let evidence = evidence.ok_or_else(|| err("SIMULATION_FAILED"))?;
        let native = &evidence["nodeSimulation"];
        let execution_hash = native["executionContextBlockHash"]
            .as_str()
            .filter(|_| native["sourceBlockHash"] == source.hash)
            .ok_or_else(|| err("SIMULATION_FAILED"))?;
        evm_receipt::recheck_simulation_context(self, source, execution_hash, deadline)
            .await
            .map_err(verification_error)?;
        self.check_verified_view(view, expires)
    }

    fn check_verified_view(&self, view: &QuoteView, expires: u64) -> Result<()> {
        self.check_view(view)?;
        if self.replica.view(&view.reference.block.chain_key)?.view_id != view.view_id {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        if expires <= now_ms() {
            return Err(err("QUOTE_EXPIRED"));
        }
        Ok(())
    }
}

fn verification_error(failure: local_simulation::Failure) -> xone_domain::Error {
    err(match failure.code.as_str() {
        "SIMULATION_TIMEOUT" | "SIMULATION_DEADLINE" => "BUDGET_EXHAUSTED",
        "SIMULATION_BUSY" => "RATE_LIMITED",
        "EVM_NODE_RECEIPT_REORGED" | "EVM_NODE_SIMULATION_REORGED" => "SNAPSHOT_REORGED",
        "EXECUTION_ADAPTER_UNSUPPORTED" | "EVM_NODE_SIMULATION_UNSUPPORTED" => {
            "INDEPENDENT_SIMULATION_UNAVAILABLE"
        }
        _ => "SIMULATION_FAILED",
    })
}
