//! Reconcile tracked Uniswap V3 storage with the actual REVM overlay.
use super::*;
use xone_domain::{
    v3::V3State,
    v3_oracle::{tick_cumulative, V3OracleObservation},
};

pub(super) fn pack(word: &mut [u8; 32], offset: usize, bytes: &[u8]) {
    let end = word.len() - offset;
    word[end - bytes.len()..end].copy_from_slice(bytes);
}

pub(super) fn pack_amount(
    word: &mut [u8; 32],
    offset: usize,
    width: usize,
    value: &Amount,
) -> Result<()> {
    pack(
        word,
        offset,
        &amount(value)?.to_be_bytes::<32>()[32 - width..],
    );
    Ok(())
}

pub(super) fn pack_cumulative(word: &mut [u8; 32], offset: usize, value: &str) -> Result<()> {
    let raw = tick_cumulative(value)
        .map_err(|error| failure(SimulationBindingMismatch, "v3_tick_cumulative", error))?;
    pack(word, offset, &raw.to_be_bytes()[1..]);
    Ok(())
}

fn tick_slot(tick: i32) -> U256 {
    // Solidity mapping(int24 => Tick.Info) is at slot 5.
    let mut key = [0u8; 64];
    if tick < 0 {
        key[..28].fill(0xff);
    }
    key[28..32].copy_from_slice(&tick.to_be_bytes());
    key[63] = 5;
    U256::from_be_slice(keccak256(key).as_slice())
}

pub(super) fn observation_word(observation: &V3OracleObservation) -> Result<U256> {
    let mut word = [0u8; 32];
    pack(&mut word, 0, &observation.block_timestamp.to_be_bytes());
    pack_cumulative(&mut word, 4, &observation.tick_cumulative)?;
    pack_amount(
        &mut word,
        11,
        20,
        &observation.seconds_per_liquidity_cumulative_x128,
    )?;
    pack(&mut word, 31, &[1]);
    Ok(U256::from_be_bytes(word))
}

/// Original Uniswap V3 packs protocol fees, slot0, and Oracle rows. Track
/// both snapshots for crossed ticks. Other tick slots are not swap outputs.
fn verify_state(
    runner: &mut Runner<'_>,
    image: &Arc<core::StateImage>,
    pool: &str,
    state: &V3State,
    crossed: &BTreeSet<i32>,
    phase: &str,
) -> Result<bool> {
    let mut slot0 = [0u8; 32];
    let mut mask = [0u8; 32];
    pack_amount(&mut slot0, 0, 20, &state.sqrt_price_x96)?;
    pack(&mut slot0, 20, &state.tick.to_be_bytes()[1..]);
    pack(&mut slot0, 29, &[1, state.fee_protocol as u8]);
    pack(&mut mask, 0, &[0xff; 23]);
    pack(&mut mask, 29, &[0xff; 2]);
    if let Some(oracle) = &state.oracle {
        for (offset, value) in [
            (23, oracle.observation_index),
            (25, oracle.observation_cardinality),
            (27, oracle.observation_cardinality_next),
        ] {
            pack(&mut slot0, offset, &(value as u16).to_be_bytes());
            pack(&mut mask, offset, &[0xff; 2]);
        }
    }
    let mut matches = (runner.storage_word(image.clone(), pool, U256::ZERO, phase)?
        & U256::from_be_bytes(mask))
        == U256::from_be_bytes(slot0);
    let mut verify_word = |slot, expected| -> Result<()> {
        matches &= runner.storage_word(image.clone(), pool, slot, phase)? == expected;
        Ok(())
    };
    if let Some(fees) = &state.swap_fees {
        verify_word(U256::from(1), amount(&fees.fee_growth_global0_x128)?)?;
        verify_word(U256::from(2), amount(&fees.fee_growth_global1_x128)?)?;
        let mut protocol_fees = [0u8; 32];
        pack_amount(&mut protocol_fees, 0, 16, &fees.protocol_fees0)?;
        pack_amount(&mut protocol_fees, 16, 16, &fees.protocol_fees1)?;
        verify_word(U256::from(3), U256::from_be_bytes(protocol_fees))?;
        for tick in crossed {
            let row = fees
                .ticks
                .binary_search_by_key(tick, |entry| entry.tick)
                .map_err(|_| {
                    failure(SimulationBindingMismatch, phase, "missing crossed fee tick")
                })?;
            let row = &fees.ticks[row];
            let slot = tick_slot(*tick);
            verify_word(
                slot.wrapping_add(U256::from(1)),
                amount(&row.fee_growth_outside0_x128)?,
            )?;
            verify_word(
                slot.wrapping_add(U256::from(2)),
                amount(&row.fee_growth_outside1_x128)?,
            )?;
        }
    }
    if let Some(oracle) = &state.oracle {
        verify_word(
            U256::from(8 + oracle.observation_index),
            observation_word(&oracle.latest_observation)?,
        )?;
        for tick in crossed {
            let row = oracle
                .ticks
                .binary_search_by_key(tick, |entry| entry.tick)
                .map_err(|_| {
                    failure(
                        SimulationBindingMismatch,
                        phase,
                        "missing crossed Oracle tick",
                    )
                })?;
            let row = &oracle.ticks[row];
            let mut word = [0u8; 32];
            pack_cumulative(&mut word, 0, &row.tick_cumulative_outside)?;
            pack_amount(&mut word, 7, 20, &row.seconds_per_liquidity_outside_x128)?;
            pack(&mut word, 27, &row.seconds_outside.to_be_bytes());
            pack(&mut word, 31, &[1]);
            verify_word(
                tick_slot(*tick).wrapping_add(U256::from(3)),
                U256::from_be_bytes(word),
            )?;
        }
    }
    Ok(matches)
}

pub(super) fn verify(
    runner: &mut Runner<'_>,
    (pre, post): (&Arc<core::StateImage>, &Arc<core::StateImage>),
    pool: &str,
    (before, after): (&V3State, &V3State),
    crossed: &BTreeSet<i32>,
    (source_time, execution_time): (u64, u64),
) -> Result<bool> {
    if before.oracle.is_none() && before.swap_fees.is_none() {
        return Ok(true);
    }
    for (state, time) in [(before, source_time), (after, execution_time)] {
        if state
            .oracle
            .as_ref()
            .is_some_and(|oracle| oracle.bank_unix_timestamp != time)
        {
            return Err(failure(
                SimulationAnchorMismatch,
                "v3_oracle",
                "Oracle clock differs from anchored state",
            ));
        }
    }
    let mut matches = verify_state(runner, pre, pool, before, crossed, "v3_state_before")?;
    matches &= verify_state(runner, post, pool, after, crossed, "v3_state_after")?;
    if let (Some(before), Some(after)) = (&before.oracle, &after.oracle) {
        if before.observation_index != after.observation_index {
            let previous_slot = U256::from(8 + before.observation_index);
            matches &= runner.storage_word(post.clone(), pool, previous_slot, "v3_state_after")?
                == observation_word(&before.latest_observation)?;
        }
    }
    Ok(matches)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packs_mined_observation_with_the_original_pool_layout() {
        // Ethereum 26511767, the USDC/WETH pool's newly written row at index 44.
        let observation = V3OracleObservation {
            block_timestamp: 1795845335,
            tick_cumulative: "34864939034939".into(),
            seconds_per_liquidity_cumulative_x128: "159998541943212197005950616184"
                .parse()
                .unwrap(),
        };
        let expected =
            word("0x01000000000000000204fbb1227799a73049928278001fb5a04e693b6b0a6cd7").unwrap();
        assert_eq!(observation_word(&observation).unwrap(), expected);
    }
}
