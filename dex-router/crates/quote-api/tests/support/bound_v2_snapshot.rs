use xone_domain::{protocols::V2State, v2_swap, Amount, Snapshot};

// Full block-bound balances allow the funded ExactOut path to replay the
// same pools as the addressless estimate.
pub fn bind(snapshot: &mut Snapshot) {
    let block = &snapshot.reference.block;
    for pool in &mut snapshot.pools {
        pool.protocol = v2_swap::PROFILE.into();
        pool.adapter_version = v2_swap::ADAPTER.into();
        pool.v2 = Some(V2State {
            factory: format!("0x{:040x}", 41),
            code_sha256: v2_swap::PAIR_CODE_SHA256.into(),
            swap: Some(v2_swap::V2SwapState {
                raw_balance0: pool.reserve0.clone(),
                raw_balance1: pool.reserve1.clone(),
                block_timestamp_last: (block.timestamp_ms / 1000) as u32,
                price0_cumulative_last: Amount::zero(),
                price1_cumulative_last: Amount::zero(),
                unlocked: true,
                factory_code_sha256: v2_swap::FACTORY_CODE_SHA256.into(),
                bank_block_number: block.number_or_slot,
                bank_block_hash: block.hash.clone(),
                bank_unix_timestamp: block.timestamp_ms / 1000,
            }),
        });
    }
    snapshot.reference.adapter_set_hash = xone_domain::hash(&[v2_swap::ADAPTER]).unwrap();
    snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
}
