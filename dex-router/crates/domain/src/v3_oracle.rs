//! The observation row and initialized tick fields used by Uniswap V3 swap.
use crate::{err, slipstream_context, v3::V3Tick, wire, Amount, Result};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct V3OracleObservation {
    pub block_timestamp: u32,
    pub tick_cumulative: String,
    pub seconds_per_liquidity_cumulative_x128: Amount,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct V3TickOracle {
    pub tick: i32,
    pub tick_cumulative_outside: String,
    pub seconds_per_liquidity_outside_x128: Amount,
    pub seconds_outside: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct V3OracleState {
    pub bank_unix_timestamp: u64,
    pub observation_index: u32,
    pub observation_cardinality: u32,
    pub observation_cardinality_next: u32,
    pub latest_observation: V3OracleObservation,
    pub ticks: Vec<V3TickOracle>,
}

pub fn tick_cumulative(value: &str) -> Result<i64> {
    slipstream_context::signed56(value).map_err(|_| err("V3_ORACLE_TICK_CUMULATIVE"))
}

fn decode_cumulative(value: &[u8]) -> Result<String> {
    if value.len() != 7 {
        return Err(err("V3_ORACLE_TICK_CUMULATIVE"));
    }
    let fill = if value[0] & 0x80 == 0 { 0 } else { 0xff };
    let mut bytes = [fill; 8];
    bytes[1..].copy_from_slice(value);
    Ok(i64::from_be_bytes(bytes).to_string())
}

fn encode_amount(amount: &Amount) -> Result<Option<wire::Amount>> {
    Ok(Some(wire::Amount {
        uint256_be: amount.to_be_bytes()?.to_vec(),
    }))
}

fn decode_amount(amount: Option<wire::Amount>) -> Result<Amount> {
    Amount::from_be_bytes(
        &amount
            .ok_or_else(|| err("V3_ORACLE_AMOUNT_REQUIRED"))?
            .uint256_be,
    )
}

impl V3OracleObservation {
    pub fn at(&self, time: u32, tick: i32, liquidity: &Amount) -> Result<Self> {
        let (cumulative, seconds_per_liquidity_cumulative_x128) =
            slipstream_context::policy::transform_cumulatives(
                tick_cumulative(&self.tick_cumulative)?,
                &self.seconds_per_liquidity_cumulative_x128,
                time.wrapping_sub(self.block_timestamp),
                tick,
                liquidity,
            );
        Ok(Self {
            block_timestamp: time,
            tick_cumulative: cumulative.to_string(),
            seconds_per_liquidity_cumulative_x128,
        })
    }
}

impl V3OracleState {
    pub(crate) fn validate(&self, ticks: &[V3Tick]) -> Result<()> {
        if self.observation_cardinality == 0
            || self.observation_cardinality > self.observation_cardinality_next
            || self.observation_cardinality_next > u32::from(u16::MAX)
            || self.observation_index >= self.observation_cardinality
        {
            return Err(err("V3_ORACLE_CARDINALITY"));
        }
        if self.bank_unix_timestamp <= u64::from(u32::MAX)
            && u64::from(self.latest_observation.block_timestamp) > self.bank_unix_timestamp
        {
            return Err(err("V3_ORACLE_TIMESTAMP"));
        }
        if self
            .latest_observation
            .seconds_per_liquidity_cumulative_x128
            .0
            .bits()
            > 160
        {
            return Err(err("V3_ORACLE_SECONDS_PER_LIQUIDITY"));
        }
        tick_cumulative(&self.latest_observation.tick_cumulative)?;
        if self.ticks.len() != ticks.len() {
            return Err(err("V3_ORACLE_TICKS"));
        }
        for (oracle, tick) in self.ticks.iter().zip(ticks) {
            if oracle.tick != tick.tick {
                return Err(err("V3_ORACLE_TICKS"));
            }
            if oracle.seconds_per_liquidity_outside_x128.0.bits() > 160 {
                return Err(err("V3_ORACLE_SECONDS_PER_LIQUIDITY"));
            }
            tick_cumulative(&oracle.tick_cumulative_outside)?;
        }
        Ok(())
    }

    pub(crate) fn to_proto(&self) -> Result<wire::V3OracleState> {
        let latest = &self.latest_observation;
        Ok(wire::V3OracleState {
            bank_unix_timestamp: self.bank_unix_timestamp,
            observation_index: self.observation_index,
            observation_cardinality: self.observation_cardinality,
            observation_cardinality_next: self.observation_cardinality_next,
            latest_observation: Some(wire::V3OracleObservation {
                block_timestamp: latest.block_timestamp,
                tick_cumulative: tick_cumulative(&latest.tick_cumulative)?.to_be_bytes()[1..]
                    .to_vec(),
                seconds_per_liquidity_cumulative_x128: encode_amount(
                    &latest.seconds_per_liquidity_cumulative_x128,
                )?,
            }),
            ticks: self
                .ticks
                .iter()
                .map(|tick| {
                    Ok(wire::V3TickOracle {
                        tick: tick.tick,
                        tick_cumulative_outside: tick_cumulative(&tick.tick_cumulative_outside)?
                            .to_be_bytes()[1..]
                            .to_vec(),
                        seconds_per_liquidity_outside_x128: encode_amount(
                            &tick.seconds_per_liquidity_outside_x128,
                        )?,
                        seconds_outside: tick.seconds_outside,
                    })
                })
                .collect::<Result<_>>()?,
        })
    }

    pub(crate) fn from_proto(oracle: wire::V3OracleState) -> Result<Self> {
        let latest = oracle
            .latest_observation
            .ok_or_else(|| err("V3_ORACLE_LATEST_REQUIRED"))?;
        Ok(Self {
            bank_unix_timestamp: oracle.bank_unix_timestamp,
            observation_index: oracle.observation_index,
            observation_cardinality: oracle.observation_cardinality,
            observation_cardinality_next: oracle.observation_cardinality_next,
            latest_observation: V3OracleObservation {
                block_timestamp: latest.block_timestamp,
                tick_cumulative: decode_cumulative(&latest.tick_cumulative)?,
                seconds_per_liquidity_cumulative_x128: decode_amount(
                    latest.seconds_per_liquidity_cumulative_x128,
                )?,
            },
            ticks: oracle
                .ticks
                .into_iter()
                .map(|tick| {
                    Ok(V3TickOracle {
                        tick: tick.tick,
                        tick_cumulative_outside: decode_cumulative(&tick.tick_cumulative_outside)?,
                        seconds_per_liquidity_outside_x128: decode_amount(
                            tick.seconds_per_liquidity_outside_x128,
                        )?,
                        seconds_outside: tick.seconds_outside,
                    })
                })
                .collect::<Result<_>>()?,
        })
    }
}
