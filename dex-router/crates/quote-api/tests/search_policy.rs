use serde_json::json;
use xone_domain::{hash, Snapshot};
use xone_quote_api::Api;
#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;

#[tokio::test]
async fn quotes_and_estimates_publish_the_same_policy_and_effective_request_limits() {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "explicit-search-policy-test-credential".into();
    config.config.api.quote_timeout_ms = 5000;
    config.config.routing.max_candidates = 1;
    config.config.routing.max_allocation_evaluations = Some(7);
    let api = Api::new(config).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let sell = format!("0x{:040x}", 31);
    let buy = format!("0x{:040x}", 32);
    snapshot.pools.truncate(2);
    for pool in &mut snapshot.pools {
        pool.token0.clone_from(&sell);
        pool.token1.clone_from(&buy);
    }
    bound_v2_snapshot::bind(&mut snapshot);
    api.replica.install_baseline(snapshot).unwrap();

    let mut digest = None;
    for exact_out in [false, true] {
        let mut hashes = Vec::new();
        for funded in [false, true] {
            for hops in [1, 2] {
                let mut request = json!({
                    "chainKey":"evm:31337", "sellToken":sell, "buyToken":buy,
                    "verification":"FAST", "slippageBps":50, "constraints":{"maxHops":hops},
                });
                if funded {
                    request["caller"] = format!("0x{:040x}", 51).into();
                    request["recipient"] = format!("0x{:040x}", 52).into();
                }
                let quote = if exact_out {
                    request["kind"] = "EXACT_OUT".into();
                    request["buyAmount"] = "100".into();
                    request["maxSellAmount"] = "1000".into();
                    api.quote_exact_out(serde_json::from_value(request).unwrap())
                        .await
                } else {
                    request["kind"] = "EXACT_IN".into();
                    request["sellAmount"] = "100".into();
                    api.quote(serde_json::from_value(request).unwrap()).await
                }
                .unwrap();
                let limits = &quote["searchPolicyLimits"];
                assert_eq!(limits["policyVersion"], "quote-search-policy/187");
                assert_eq!(limits["maxHops"], api.config.config.routing.max_hops);
                assert_eq!(limits["maxAllocationEvaluations"], 7);
                assert_eq!(
                    limits["remainingTimeReserveDivisors"],
                    json!({
                        "candidateRefinement":2, "allocationRefinement":4, "optionalEvidence":2,
                    })
                );
                assert_eq!(
                    limits["feeTopologySeed"]["attemptExclusions"],
                    json!(["SHARED_BASIS_ONLY", "ZERO_FEE_BOUND_DOMINATED"])
                );
                let expected = hash(&json!({
                    "version":limits["policyVersion"], "economicPolicyHash":quote["economicPolicyHash"],
                    "limits":limits, "exactInStrategy":xone_routing::EXACT_IN_SEARCH_STRATEGY,
                    "exactOutStrategy":xone_routing::exact_out::SEARCH_STRATEGY,
                })).unwrap();
                assert_eq!(quote["searchPolicyHash"], expected);
                assert_eq!(*digest.get_or_insert(expected.clone()), expected);
                let quality = &quote["quality"];
                assert_eq!(quality["candidateSearch"]["maxHops"], hops);
                assert_eq!(quality["candidateSearch"]["budgetExhausted"], true);
                assert_eq!(quality["budgetExhausted"], true);
                assert_eq!(quality["allocationSearch"]["maxEvaluations"], 7);
                if funded {
                    assert!(quality["sharedRefinementDeadlineHit"].is_boolean());
                    hashes.push(quote["requestHash"].as_str().unwrap().to_owned());
                } else {
                    assert_eq!(quote["estimateOnly"], true);
                    assert!(quality.get("sharedRefinementDeadlineHit").is_none());
                }
            }
        }
        assert_ne!(hashes[0], hashes[1]);
    }
}
