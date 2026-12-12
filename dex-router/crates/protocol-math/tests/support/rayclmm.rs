use num_bigint::BigUint;
use xone_domain::raydium_clmm::{RaydiumCLMMArray, RaydiumCLMMTick};
use xone_domain::{rayclmm_math::sqrt_price_from_tick, Amount, Pool};

pub(super) fn pool(right_tick: i32) -> Pool {
    let mut pool: Pool = serde_json::from_str(include_str!(
        "../../../../test/contracts/rayclmm-state.json"
    ))
    .unwrap();
    let data = &mut *pool;
    let state = data.raydium_clmm.as_mut().unwrap();
    // These amounts probe a shallow, zero-fee-balance pool with two initialized ticks.
    // Keep the generated deployment identity and derive PDAs for this test's arrays.
    data.fee_numerator = 3_000;
    state.trade_fee_rate = 3_000;
    state.protocol_fee_rate = 120_000;
    state.fund_fee_rate = 40_000;
    state.tick_spacing = 8;
    state.tick_current = 0;
    state.sqrt_price_x64 = Amount(sqrt_price_from_tick(0).unwrap());
    state.liquidity = amount(1_000_000_000);
    state.fee_growth_global0 = Amount::zero();
    state.fee_growth_global1 = Amount::zero();
    state.protocol_fees0 = 0;
    state.protocol_fees1 = 0;
    state.fund_fees0 = 0;
    state.fund_fees1 = 0;
    state.recent_epoch = 4;
    state.observation_recent_epoch = 4;
    state.bitmap.fill(0);
    state.bitmap[7] = 1 << 63;
    state.bitmap[8] = 1;
    state.tick_arrays = [(-480, Some(-128)), (0, Some(right_tick)), (480, None)]
        .into_iter()
        .map(|(start_tick_index, tick)| RaydiumCLMMArray {
            address: test_array_pda(&data.pool_id, start_tick_index),
            start_tick_index,
            recent_epoch: 4,
            ticks: tick
                .map(|tick| RaydiumCLMMTick {
                    limit_orders: None,
                    reward_growths_outside: Vec::new(),
                    tick,
                    liquidity_gross: amount(1_000_000_000),
                    liquidity_net: "0".into(),
                    fee_growth_outside0: Amount::zero(),
                    fee_growth_outside1: Amount::zero(),
                })
                .into_iter()
                .collect(),
        })
        .collect();
    pool
}
pub(super) fn amount(n: u64) -> Amount {
    Amount(BigUint::from(n))
}

// Numeric bitmap probes still carry real Solana account identities.
pub(super) fn test_array_pda(pool: &str, start: i32) -> String {
    use sha2::{Digest, Sha256};
    let pool = bs58::decode(pool).into_vec().unwrap();
    let program = bs58::decode(xone_domain::raydium_clmm::PROGRAM_ID)
        .into_vec()
        .unwrap();
    for bump in (0..=255u8).rev() {
        let mut h = Sha256::new();
        h.update(b"tick_array");
        h.update(&pool);
        h.update(start.to_be_bytes());
        h.update([bump]);
        h.update(&program);
        h.update(b"ProgramDerivedAddress");
        let raw: [u8; 32] = h.finalize().into();
        if curve25519_dalek::edwards::CompressedEdwardsY(raw)
            .decompress()
            .is_none()
        {
            return bs58::encode(raw).into_string();
        }
    }
    panic!("PDA missing")
}
