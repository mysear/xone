//! Explicit execution-only profiles for the Shanghai instruction subset used by
//! standard ERC20 and SwapRouter. No Bor, Coreth or Nitro consensus transition.
use super::*;

pub const POLYGON_V3_SIMULATOR_VERSION: &str =
    "provided-local-state/polygon-v3-local-shanghai-subset-v1";
pub const AVALANCHE_V3_SIMULATOR_VERSION: &str =
    "provided-local-state/avalanche-v3-local-shanghai-subset-v1";

/// Select by chain independently of the supplied environment label.
pub fn restricted_v3_version(chain: &str) -> Option<&'static str> {
    match chain {
        "evm:137" => Some(POLYGON_V3_SIMULATOR_VERSION),
        "evm:43114" => Some(AVALANCHE_V3_SIMULATOR_VERSION),
        "evm:42161" => Some(ARBITRUM_V3_SIMULATOR_VERSION),
        _ => None,
    }
}

impl ExecutionEnvironment {
    pub fn restricted_v3_version(&self) -> Option<&'static str> {
        match self.fork.as_str() {
            "polygon-v3-local" => Some(POLYGON_V3_SIMULATOR_VERSION),
            "avalanche-v3-local" => Some(AVALANCHE_V3_SIMULATOR_VERSION),
            ARBITRUM_V3_LOCAL_FORK => Some(ARBITRUM_V3_SIMULATOR_VERSION),
            _ => None,
        }
    }
}

impl FixtureState {
    pub(super) fn validate_restricted_v3(&self) -> Result<()> {
        let h = &self.state_anchor;
        let env = &self.execution_environment;
        if env.is_arbitrum_v3_local() {
            return self.validate_arbitrum_v3_local();
        }
        let invalid = || {
            failure(
                SimulationEnvironmentMismatch,
                "local_v3",
                "invalid local V3 chain, source or execution environment",
            )
        };
        // The configured genesis and worker's expected genesis are checked
        // separately, allowing a controlled local network with its own genesis.
        let genesis = word(&h.genesis_hash)?;
        let source = word(&h.block_hash)?;
        let parent = word(&h.parent_hash)?;
        let execution = word(&env.block_hash)?;
        if env.restricted_v3_version().is_none()
            || env.restricted_v3_version() != restricted_v3_version(&h.chain_key)
            || chain_id(&h.chain_key)? != env.chain_id
            || h.block_number == 0
            || h.block_number.checked_add(1) != Some(env.block_number)
            || h.timestamp == 0
            || env.timestamp < h.timestamp
            || env.gas_limit == 0
            || env.parent_hash != h.block_hash
            || [genesis, parent, source, execution]
                .iter()
                .any(|v| v.is_zero())
            || source == parent
            || source == genesis
            || execution == parent
            || execution == source
            || execution == genesis
            || word(h.state_root.as_deref().ok_or_else(invalid)?)?.is_zero()
            || amount(h.base_fee_per_gas.as_ref().ok_or_else(invalid)?)?.is_zero()
            || amount(&env.base_fee)?.is_zero()
            || env.excess_blob_gas.is_some()
            || env.parent_beacon_block_root.is_some()
            || !self.block_hashes.is_empty()
        {
            return Err(invalid());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_v3_requires_matching_chain_and_direct_successor_without_beacon_fields() {
        for (chain, fork, version) in [
            (137, "polygon-v3-local", POLYGON_V3_SIMULATOR_VERSION),
            (43114, "avalanche-v3-local", AVALANCHE_V3_SIMULATOR_VERSION),
        ] {
            let mut f: FixtureState = serde_json::from_str(include_str!(
                "../../../../test/fixtures/evm/arbitrum-one-v3-local.json"
            ))
            .unwrap();
            f.state_anchor.chain_key = format!("evm:{chain}");
            f.state_anchor.genesis_hash = format!("0x{chain:064x}");
            f.execution_environment.chain_id = chain;
            f.execution_environment.fork = fork.into();
            f.validate_restricted_v3().unwrap();
            let env = &f.execution_environment;
            assert_eq!(env.restricted_v3_version(), Some(version));
            assert_eq!(env.evm_number().unwrap(), env.block_number);
            assert!(env.atomic_v2_simulator_version().is_none());
            assert!(env.beacon_root_slots().unwrap().is_none());
            let changes: &[fn(&mut FixtureState)] = &[
                |f| f.state_anchor.chain_key = "evm:1".into(),
                |f| f.execution_environment.chain_id = 1,
                |f| f.execution_environment.fork = "cancun".into(),
                |f| f.execution_environment.block_number += 1,
                |f| f.execution_environment.parent_hash = f.state_anchor.parent_hash.clone(),
                |f| f.execution_environment.timestamp -= 1,
                |f| f.execution_environment.excess_blob_gas = Some(0),
                |f| {
                    f.execution_environment.parent_beacon_block_root =
                        Some(f.state_anchor.block_hash.clone())
                },
                |f| f.state_anchor.state_root = None,
                |f| f.state_anchor.base_fee_per_gas = None,
                |f| f.state_anchor.genesis_hash = format!("0x{:064x}", 0),
            ];
            for change in changes {
                let mut bad = f.clone();
                change(&mut bad);
                assert!(bad.validate_restricted_v3().is_err());
            }
        }
    }
}
