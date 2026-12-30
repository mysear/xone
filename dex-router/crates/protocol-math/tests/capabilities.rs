use serde_json::Value;
use std::collections::BTreeMap;
use xone_domain::Pool;
fn collect(value: &Value, found: &mut BTreeMap<String, Pool>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect(item, found);
            }
        }
        Value::Object(items) => {
            if items.contains_key("protocol")
                && items.contains_key("reserve0")
                && items.contains_key("adapter_version")
            {
                if let Ok(pool) = serde_json::from_value::<Pool>(value.clone()) {
                    if pool.validate().is_ok() {
                        found.entry(pool.protocol.clone()).or_insert(pool);
                    }
                }
            }
            for item in items.values() {
                collect(item, found);
            }
        }
        _ => {}
    }
}
#[test]
fn capability_labels_cover_existing_versioned_fixture_models_and_reject_unknowns() {
    let directory =
        std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../test/contracts"));
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(directory).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|e| e == "json")
            && path.metadata().unwrap().len() < 8_000_000
        {
            let value: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            collect(&value, &mut found);
        }
    }
    assert!(found.len() > 35, "only {} models", found.len());
    for (protocol, pool) in &found {
        let c = xone_protocol_math::capabilities::describe(pool).unwrap();
        assert_eq!(&c.protocol, protocol);
        assert_eq!(c.adapter_version, pool.adapter_version);
        assert_eq!(
            c.quote_modes.iter().any(|m| m == "EXACT_OUT"),
            xone_protocol_math::exact_out::supports_protocol(protocol)
        );
        assert_eq!(
            c.execution_preparation,
            xone_domain::meteora::supports_profile(protocol)
                || xone_domain::raydium_clmm::supports_classic_profile(protocol)
                || xone_domain::orca::supports_swap_profile(protocol)
                || protocol == xone_domain::raydium::PROFILE
                || xone_domain::pump_amm::supports_profile(protocol)
                || protocol == xone_domain::pump::PROFILE
        );
        assert_eq!(
            c.execution_route_scope.as_deref(),
            c.execution_preparation
                .then_some("SINGLE_POOL_SINGLE_ROUTE")
        );
        assert_eq!(
            c.account_creation,
            xone_domain::pump_amm::supports_profile(protocol)
                || xone_domain::raydium_clmm::supports_classic_profile(protocol)
                || xone_domain::orca::supports_swap_profile(protocol)
                || protocol == xone_domain::raydium::PROFILE
                || xone_domain::meteora::supports_profile(protocol)
                || protocol == xone_domain::pump::PROFILE
        );
        assert_eq!(
            c.native_funding,
            xone_domain::meteora::supports_profile(protocol)
                || xone_domain::raydium_clmm::supports_classic_profile(protocol)
                || xone_domain::orca::supports_classic_profile(protocol)
                || protocol == xone_domain::raydium::PROFILE
                || xone_domain::pump_amm::supports_profile(protocol)
        );
        assert_eq!(c.native_sol_trading, protocol == xone_domain::pump::PROFILE);
        assert_eq!(
            c.wallet_submission,
            c.execution_preparation
                && protocol != xone_domain::orca_token_2022::PROFILE
                && !xone_domain::raydium_clmm::supports_orders(protocol)
        );
        assert_eq!(c.independent_simulation, c.execution_preparation);
        assert!(!c.independent_production_verification && !c.production_ready);
    }
    let mut unknown = found
        .values()
        .find(|p| p.protocol == "uniswap-v2")
        .unwrap()
        .clone();
    unknown.protocol = "unknown-hook".into();
    unknown.adapter_version = "unknown/1".into();
    unknown.v2 = None;
    let c = xone_protocol_math::capabilities::describe(&unknown).unwrap();
    assert!(c.quote_modes.is_empty() && !c.unsigned_transaction && c.execution_blocker.is_some());
}

#[test]
fn protocol_catalog_is_complete_versioned_and_does_not_invent_live_views() {
    let catalog = xone_protocol_math::capabilities::catalog();
    assert_eq!(catalog.len(), xone_domain::protocols::NAMES.len());
    for name in xone_domain::protocols::NAMES {
        let profile = xone_domain::protocols::protocol(name).unwrap();
        assert_eq!(catalog[*name].family, profile.family);
        assert_eq!(catalog[*name].adapter_version, profile.adapter);
        assert_eq!(
            catalog[*name].model_version,
            xone_protocol_math::capabilities::VERSION
        );
    }
}

#[test]
fn addressed_exact_out_catalog_is_reciprocal_and_quote_only() {
    use xone_protocol_math::capabilities::{catalog, exact_out_combination_protocols};
    let catalog = catalog();
    let mut memberships = 0;
    for (protocol, capability) in &catalog {
        if capability.exact_out_combinations.is_empty() {
            continue;
        }
        assert!(capability.quote_modes.iter().any(|m| m == "EXACT_OUT"));
        assert!(!capability.execution_preparation && !capability.wallet_submission);
        assert!(!capability.independent_production_verification && !capability.production_ready);
        assert!(capability.execution_route_scope.is_none());
        for entry in &capability.exact_out_combinations {
            memberships += 1;
            assert_eq!(
                entry.protocols,
                exact_out_combination_protocols(&entry.chain_key)
            );
            assert!(entry.protocols.contains(protocol));
            assert_eq!(entry.max_hops, 8);
            assert_eq!(entry.verification, "FAST");
            assert!(entry.ordered_splits && entry.requires_caller && entry.requires_recipient);
            assert!(
                entry.requires_standard_tokens
                    && entry.requires_deployment_match
                    && entry.quote_only
            );
            for peer in &entry.protocols {
                assert!(catalog[peer]
                    .exact_out_combinations
                    .iter()
                    .any(|reverse| reverse.chain_key == entry.chain_key
                        && reverse.protocols == entry.protocols));
            }
        }
    }
    assert_eq!(memberships, 10);
    assert!(exact_out_combination_protocols("evm:31337").is_empty());
    let first = |protocol: &str| &catalog[protocol].exact_out_combinations[0];
    assert_eq!(
        first("aerodrome-v2-volatile").required_state,
        "OBSERVED_RAW_BALANCES"
    );
    assert_eq!(first("pancake-v2").required_state, "COMPLETE_V2_SWAP_STATE");
    assert_eq!(
        first("pancake-v3-bsc-lm-v4").required_state,
        "V3_LM_REWARD_LEDGER"
    );
    assert_eq!(
        first("aerodrome-slipstream-context").fee_policy,
        "ORIGIN_BOUND"
    );
    assert_eq!(
        first("lfj-lb-v21").surplus_policy,
        "EXPLICIT_INTERMEDIATE_AND_OUTPUT_SURPLUS"
    );
    assert_eq!(
        catalog["curve-plain2-basic"].surplus_policy,
        "MINIMUM_TARGET_WITH_SURPLUS"
    );
    assert_eq!(
        catalog["curve-metausd-direct"].surplus_policy,
        "MINIMUM_TARGET_WITH_SURPLUS"
    );
    assert_eq!(
        catalog["lfj-lb-v21"].surplus_policy,
        "MINIMUM_TARGET_WITH_SURPLUS"
    );
    assert_eq!(
        catalog["sushiswap-trident-constant-product"].surplus_policy,
        "MINIMUM_TARGET_WITH_SURPLUS"
    );
    assert_eq!(
        catalog["meteora-dlmm-orders"].surplus_policy,
        "MINIMUM_TARGET_WITH_SURPLUS"
    );
    assert_eq!(
        catalog["pump-bonding-sol-classic"].surplus_policy,
        "MINIMUM_TARGET_WITH_SURPLUS"
    );
    assert_eq!(
        catalog["pump-bonding-sol-migration"].surplus_policy,
        "MINIMUM_TARGET_WITH_SURPLUS"
    );
    assert_eq!(
        catalog["pump-amm-classic-wsol"].surplus_policy,
        "MINIMUM_TARGET_WITH_SURPLUS"
    );
    assert_eq!(
        catalog["pump-amm-classic-wsol-boost"].surplus_policy,
        "MINIMUM_TARGET_WITH_SURPLUS"
    );
    assert_eq!(catalog["uniswap-v2"].surplus_policy, "EXACT_TARGET");
}

#[test]
fn protocol_view_selects_only_its_chain_without_expanding_legacy_scopes() {
    use xone_protocol_math::capabilities::{catalog, describe, ProtocolCapabilities};
    let data: Value =
        serde_json::from_str(include_str!("../../../test/contracts/v3-exact-out.json")).unwrap();
    let mut pool: Pool = serde_json::from_value(data["cases"][0]["pool"].clone()).unwrap();
    let model = &catalog()["uniswap-v3"];
    assert_eq!(model.exact_out_combinations.len(), 3);
    for chain in ["evm:1", "evm:10", "evm:56", "evm:8453", "evm:43114"] {
        pool.chain_key = chain.into();
        let view = describe(&pool).unwrap();
        assert_eq!(view.exact_out_route_scope, model.exact_out_route_scope);
        assert_eq!(
            view.exact_out_combinations,
            model
                .exact_out_combinations
                .iter()
                .filter(|entry| entry.chain_key == chain)
                .cloned()
                .collect::<Vec<_>>()
        );
    }
    let mut json = serde_json::to_value(model).unwrap();
    assert_eq!(json["exactOutCombinations"][0]["quoteOnly"], true);
    json.as_object_mut().unwrap().remove("exactOutCombinations");
    json.as_object_mut().unwrap().remove("surplusPolicy");
    json["modelVersion"] = "xone-protocol-capabilities/42".into();
    let old: ProtocolCapabilities = serde_json::from_value(json).unwrap();
    assert!(old.exact_out_combinations.is_empty());
    assert_eq!(old.surplus_policy, "EXACT_TARGET");
}
