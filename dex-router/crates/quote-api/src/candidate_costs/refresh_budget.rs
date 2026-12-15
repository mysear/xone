use super::*;
use crate::{
    evm_snapshot::{snapshot, CHAIN},
    state_policy::{mark_plan_published, quote_fee_attempts},
    Admission, Api,
};

#[tokio::test]
async fn refreshed_quotes_share_simulation_attempts_without_charging_cache() {
    for reuse in [false, true] {
        let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let mut api = Api::new(config).unwrap();
        Arc::make_mut(&mut api.config)
            .config
            .simulation
            .candidate_cost_max_plans = 3;
        api.replica.install_baseline(snapshot(1)).unwrap();
        let api = &api;
        let response = api
            .quote_with_current_view(
                CHAIN,
                Admission::Admin,
                None,
                |view, deadline, _| async move {
                    let fresh = view.reference.journal_seq == 2;
                    let mut model = Model::new(
                        api,
                        None,
                        view,
                        Arc::new(AtomicBool::new(false)),
                        deadline,
                        false,
                    );
                    if !fresh {
                        assert_eq!(model.ordinary_plan_budget(), 3);
                        tokio::task::spawn_blocking(move || {
                            assert!(model.charge_execution());
                            model.evidence.insert("old".into(), json!({"fee": 1}));
                            assert!(model.charge_execution());
                            assert!(matches!(
                                model
                                    .worker_failure(err("SIMULATION_BUSY"), deadline)
                                    .unwrap(),
                                CandidateCost::Unavailable
                            ));
                        })
                        .await
                        .unwrap();
                        api.replica.install_baseline(snapshot(2)).unwrap();
                        return Err(err("STATE_TOO_OLD"));
                    }
                    assert_eq!(model.ordinary_plan_budget(), 1);
                    assert_eq!(model.attempts, 0);
                    assert!(model.unavailable.is_empty() && model.evidence.is_empty());
                    if reuse {
                        // This view's producer spent its own allowance.
                        return Ok(json!({"quality":{"costRanking":{
                            "simulationAttempts":2, "sharedSimulationAttempts":1
                        }}}));
                    }
                    assert!(model.charge_execution());
                    assert!(!model.charge_execution());
                    assert_eq!(model.attempts, 1);
                    mark_plan_published();
                    Ok(json!({"quality":{"costRanking":{"simulationAttempts":model.attempts}}}))
                },
            )
            .await
            .unwrap();
        let ranking = &response["quality"]["costRanking"];
        assert_eq!(ranking["simulationAttempts"], if reuse { 2 } else { 1 });
        assert_eq!(
            ranking["requestAttempts"],
            json!({
                "previousSimulationPlans":2,"simulationPlans":if reuse { 2 } else { 3 },
                "previousOpTemplates":0,"opTemplates":0,"reused":reuse,
            })
        );
        let next = api
            .quote_with_current_view(CHAIN, Admission::Admin, None, |_, _, _| async {
                assert_eq!(quote_fee_attempts().unwrap().snapshot(), (0, 0));
                Ok(json!({"quality":{"costRanking":{"simulationAttempts":3}}}))
            })
            .await
            .unwrap();
        assert!(next["quality"]["costRanking"]
            .get("requestAttempts")
            .is_none());
    }
}

#[tokio::test]
async fn refresh_preserves_separate_op_and_shared_limits() {
    let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot(1)).unwrap();
    let api = &api;
    let response = api
        .quote_with_current_view(CHAIN, Admission::Admin, None, |view, _, _| async move {
            let fees = quote_fee_attempts().unwrap();
            if view.reference.journal_seq == 1 {
                assert!(fees.claim_op_template(2));
                assert!(fees.claim_simulation(2));
                api.replica.install_baseline(snapshot(2)).unwrap();
                return Err(err("STATE_TOO_OLD"));
            }
            assert!(fees.claim_op_template(2));
            assert!(!fees.claim_op_template(2));
            assert!(fees.claim_simulation(2));
            assert!(!fees.claim_simulation(2));
            mark_plan_published();
            Ok(json!({"quality":{"costRanking":{
                "simulationAttempts":0,"sharedSimulationAttempts":1,
                "preSignatureFeeReserves":{"attemptedPlans":1}
            }}}))
        })
        .await
        .unwrap();
    assert_eq!(
        response["quality"]["costRanking"]["requestAttempts"],
        json!({
            "previousSimulationPlans":1,"simulationPlans":2,
            "previousOpTemplates":1,"opTemplates":2,"reused":false,
        })
    );
}
