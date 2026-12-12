//! Unsigned local V3 estimation only. REVM runs the Shanghai instruction
//! subset used by the original Router and pools, without Nitro precompiles,
//! sequencer state transitions, or Ethereum beacon and history writes.
use super::*;

pub const ARBITRUM_ONE_GENESIS: &str =
    "0x7ee576b35482195fc49205cec9af72ce14f003b9ae69f6ba0faef4514be8b442";
pub const ARBITRUM_V3_LOCAL_FORK: &str = "arbitrum-one-v3-local";
pub const ARBITRUM_V3_SIMULATOR_VERSION: &str =
    "provided-local-state/arbitrum-one-v3-local-shanghai-subset-v1";

fn invalid() -> SimulationError {
    failure(
        SimulationEnvironmentMismatch,
        "arbitrum_v3",
        "invalid Arbitrum One local V3 source or execution environment",
    )
}

impl ExecutionEnvironment {
    pub fn is_arbitrum_v3_local(&self) -> bool {
        self.fork == ARBITRUM_V3_LOCAL_FORK
    }

    // On Nitro the L2 header height identifies the bank, but NUMBER is
    // the L1 number encoded in its mixHash. Match the Go receipt parser.
    pub(super) fn evm_number(&self) -> Result<u64> {
        if !self.is_arbitrum_v3_local() {
            return Ok(self.block_number);
        }
        let mix = fixed::<32>(&self.prevrandao)?;
        let number = u64::from_be_bytes(mix[8..16].try_into().map_err(|_| invalid())?);
        if number == 0 || mix[16..24] == [0; 8] {
            return Err(invalid());
        }
        Ok(number)
    }
}

impl FixtureState {
    /// Validate L2 H and H+1 even before a particular plan is available.
    /// The worker also checks the selected plan's snapshot against H.
    pub fn validate_arbitrum_v3_local(&self) -> Result<()> {
        let h = &self.state_anchor;
        let env = &self.execution_environment;
        if !env.is_arbitrum_v3_local()
            || h.chain_key != "evm:42161"
            || h.genesis_hash != ARBITRUM_ONE_GENESIS
            || env.chain_id != 42161
            || h.block_number < 22_207_817
            || h.block_number.checked_add(1) != Some(env.block_number)
            || h.timestamp == 0
            || env.timestamp < h.timestamp
            || env.gas_limit == 0
            || env.parent_hash != h.block_hash
            || h.block_hash == h.parent_hash
            || env.block_hash == h.block_hash
            || env.block_hash == h.parent_hash
            || word(&h.block_hash)?.is_zero()
            || word(&h.parent_hash)?.is_zero()
            || word(&env.block_hash)?.is_zero()
            || word(h.state_root.as_deref().ok_or_else(invalid)?)?.is_zero()
            || amount(h.base_fee_per_gas.as_ref().ok_or_else(invalid)?)?.is_zero()
            || amount(&env.base_fee)?.is_zero()
            || env.excess_blob_gas.is_some()
            || env.parent_beacon_block_root.is_some()
            // L2 hashes must not satisfy L1 BLOCKHASH lookups. The local
            // database fails on reads lacking an authenticated historical hash.
            || !self.block_hashes.is_empty()
        {
            return Err(invalid());
        }
        address(&env.coinbase)?;
        env.evm_number()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // op-arbitrum-fixed-2026-11-28, 007-sender-history-1 and 005-finalized-header.
    // Only the header fields needed to construct the local environment are copied.
    fn archived() -> FixtureState {
        serde_json::from_str(include_str!(
            "../../../../test/fixtures/evm/arbitrum-one-v3-local.json"
        ))
        .unwrap()
    }

    #[test]
    fn arbitrum_same_second_headers_preserve_l2_identity_and_use_l1_number() {
        let fixture = archived();
        fixture.validate_arbitrum_v3_local().unwrap();
        let env = &fixture.execution_environment;
        assert_eq!(env.evm_number().unwrap(), 0x1948375);
        assert_eq!(env.block_number, 528150486);
        assert!(env.blob_context().unwrap().is_none());
        assert!(env.beacon_root_slots().unwrap().is_none());
        assert!(env.parent_hash_storage_slot().unwrap().is_none());
        assert!(env.atomic_v2_simulator_version().is_none());
    }

    #[test]
    fn arbitrum_rejects_mismatched_headers_and_ethereum_context() {
        let mutations: &[fn(&mut FixtureState)] = &[
            |f| f.state_anchor.chain_key = "evm:1".into(),
            |f| f.state_anchor.genesis_hash = ETHEREUM_MAINNET_GENESIS.into(),
            |f| f.state_anchor.state_root = None,
            |f| f.state_anchor.base_fee_per_gas = None,
            |f| f.execution_environment.chain_id = 1,
            |f| f.execution_environment.fork = "cancun".into(),
            |f| f.execution_environment.block_number += 1,
            |f| f.execution_environment.timestamp -= 1,
            |f| f.execution_environment.parent_hash = f.state_anchor.parent_hash.clone(),
            |f| f.execution_environment.block_hash = f.state_anchor.block_hash.clone(),
            |f| f.execution_environment.excess_blob_gas = Some(0),
            |f| {
                f.execution_environment.parent_beacon_block_root =
                    Some(f.state_anchor.block_hash.clone())
            },
            |f| {
                f.execution_environment
                    .prevrandao
                    .replace_range(18..34, "0000000000000000")
            },
            |f| {
                f.execution_environment
                    .prevrandao
                    .replace_range(34..50, "0000000000000000")
            },
            |f| {
                f.block_hashes.push(FixtureBlockHash {
                    number: f.state_anchor.block_number,
                    hash: f.state_anchor.block_hash.clone(),
                })
            },
        ];
        for (index, mutate) in mutations.iter().enumerate() {
            let mut fixture = archived();
            mutate(&mut fixture);
            assert!(fixture.validate_arbitrum_v3_local().is_err(), "{index}");
        }
    }
}
