use super::V3StepTrace;
use num_bigint::BigUint;
use num_traits::One;
use xone_domain::{
    err, slipstream_context::policy::wrapping_tick_cumulative, v3::V3State,
    v3_oracle::tick_cumulative, Amount, Result,
};

pub(super) fn apply(before: &V3State, next: &mut V3State, steps: &[V3StepTrace]) -> Result<()> {
    let tick_changed = next.tick != before.tick;
    let Some(oracle) = &mut next.oracle else {
        return Ok(());
    };
    let time = oracle.bank_unix_timestamp as u32;
    let write = tick_changed && oracle.latest_observation.block_timestamp != time;
    let mut crossings = steps.iter().filter_map(|step| step.crossed_tick).peekable();
    if !write && crossings.peek().is_none() {
        return Ok(());
    }
    // The original swap uses its starting tick and liquidity for every crossing
    // and for the one potential ring write, even after liquidity has changed.
    let latest = oracle
        .latest_observation
        .at(time, before.tick, &before.liquidity)?;
    let cumulative = i128::from(tick_cumulative(&latest.tick_cumulative)?);
    let modulus = BigUint::one() << 160usize;
    let mask = &modulus - BigUint::one();
    for tick in crossings {
        let index = oracle
            .ticks
            .binary_search_by_key(&tick, |row| row.tick)
            .map_err(|_| err("V3_ORACLE_TICKS"))?;
        let row = &mut oracle.ticks[index];
        row.tick_cumulative_outside = wrapping_tick_cumulative(
            cumulative - i128::from(tick_cumulative(&row.tick_cumulative_outside)?),
        )
        .to_string();
        row.seconds_per_liquidity_outside_x128 = Amount(
            ((&modulus + &latest.seconds_per_liquidity_cumulative_x128.0)
                - &row.seconds_per_liquidity_outside_x128.0)
                & &mask,
        );
        row.seconds_outside = time.wrapping_sub(row.seconds_outside);
    }
    if write {
        if oracle.observation_index == oracle.observation_cardinality - 1 {
            oracle.observation_cardinality = oracle.observation_cardinality_next;
        }
        oracle.observation_index = (oracle.observation_index + 1) % oracle.observation_cardinality;
        oracle.latest_observation = latest;
    }
    Ok(())
}
