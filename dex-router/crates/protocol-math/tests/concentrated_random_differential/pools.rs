//! The tiny state fixtures supply deployment and account identities only.
use super::{Curve, Protocol::*, VAULT};
use num_bigint::BigUint as N;
use sha2::{Digest, Sha256};
use xone_domain::{
    orca::{OrcaTick, OrcaTickArray},
    raydium_clmm::{RaydiumCLMMArray, RaydiumCLMMTick},
    v3::{V3BitmapWord, V3Tick},
    Amount, Pool,
};

fn array_address(pool: &str, program: &str, start: &[u8]) -> String {
    let pool = bs58::decode(pool).into_vec().unwrap();
    let program = bs58::decode(program).into_vec().unwrap();
    for bump in (0..=255u8).rev() {
        let raw: [u8; 32] = Sha256::new()
            .chain_update(b"tick_array")
            .chain_update(&pool)
            .chain_update(start)
            .chain_update([bump])
            .chain_update(&program)
            .chain_update(b"ProgramDerivedAddress")
            .finalize()
            .into();
        if curve25519_dalek::edwards::CompressedEdwardsY(raw)
            .decompress()
            .is_none()
        {
            return bs58::encode(raw).into_string();
        }
    }
    panic!("no array PDA")
}

impl Curve {
    pub fn pool(&self) -> Pool {
        let json = match self.protocol {
            V3 | Aerodrome => include_str!("../../../../test/contracts/v3-state.json"),
            Orca => include_str!("../../../../test/contracts/orca-state.json"),
            Ray => include_str!("../../../../test/contracts/rayclmm-state.json"),
        };
        let mut pool: Pool = serde_json::from_str(json).unwrap();
        if matches!(self.protocol, Aerodrome) {
            // The static Slipstream profile is the V3 CL implementation with
            // its own deployment identity and fee policy.
            pool.protocol = "aerodrome-slipstream".into();
            pool.adapter_version = "aerodrome-slipstream/cl-1".into();
            pool.v3.as_mut().unwrap().factory_code_sha256 =
                "d81dd9fa73df4092c74e8db184a2d43c54313836717fa978ff963b2462f9e6c4".into();
        }
        pool.fee_numerator = self.fee.into();
        let id = pool.pool_id.clone();
        let size = match self.protocol {
            V3 | Aerodrome => 256,
            Orca => 88,
            Ray => 60,
        };
        let span = self.spacing * size;
        let max = self.protocol.max_tick();
        let low = (-max).div_euclid(span);
        let high = max.div_euclid(span);
        let first = (self.tick.div_euclid(span) - 1).min(high - 2).max(low);
        let arrays = (first..=high.min(first + 2)).map(|index| {
            let start = index * span;
            let ticks: Vec<_> = self
                .ticks
                .iter()
                .copied()
                .filter(|(t, _)| (start..start + span).contains(t))
                .collect();
            let mut bits = N::default();
            for (t, _) in &ticks {
                bits.set_bit(((t - start) / self.spacing) as u64, true);
            }
            (start, Amount(bits), ticks)
        });
        let price = Amount(self.price.clone());
        let liquidity = Amount(N::from(self.liquidity));
        match self.protocol {
            V3 | Aerodrome => {
                let s = pool.v3.as_mut().unwrap();
                s.tick = self.tick;
                s.tick_spacing = self.spacing;
                s.sqrt_price_x96 = price;
                s.liquidity = liquidity;
                s.tick_words = arrays
                    .map(|(start, bitmap, _)| V3BitmapWord {
                        word_pos: start / span,
                        bitmap,
                    })
                    .collect();
                s.ticks = self
                    .ticks
                    .iter()
                    .map(|&(tick, net)| V3Tick {
                        tick,
                        liquidity_gross: Amount(net.unsigned_abs().into()),
                        liquidity_net: net.to_string(),
                    })
                    .collect();
            }
            Orca => {
                let s = pool.orca_whirlpool.as_mut().unwrap();
                s.tick_current_index = self.tick;
                assert_eq!(s.tick_spacing, self.spacing as u32);
                s.sqrt_price_x64 = price;
                s.liquidity = liquidity;
                s.raw_vault0 = VAULT;
                s.raw_vault1 = VAULT;
                s.fee_rate = self.fee;
                s.protocol_fee_rate = 2500;
                s.protocol_fee_owed0 = 0;
                s.protocol_fee_owed1 = 0;
                s.fee_growth_global0 = Amount::zero();
                s.fee_growth_global1 = Amount::zero();
                s.tick_arrays = arrays
                    .map(|(start, bitmap, ticks)| OrcaTickArray {
                        start_tick_index: start,
                        initialized_bitmap: bitmap,
                        layout: "fixed".into(),
                        address: array_address(&id, &s.program_id, start.to_string().as_bytes()),
                        ticks: ticks
                            .into_iter()
                            .map(|(tick, net)| OrcaTick {
                                tick,
                                liquidity_gross: Amount(net.unsigned_abs().into()),
                                liquidity_net: net.to_string(),
                                reward_growths_outside: vec![],
                                fee_growth_outside0: Amount::zero(),
                                fee_growth_outside1: Amount::zero(),
                            })
                            .collect(),
                    })
                    .collect();
            }
            Ray => {
                if self.fee_token0.is_some() {
                    pool.protocol = "raydium-clmm-token-fee".into();
                    pool.adapter_version = "raydium-clmm/6d7a0f82-spl-token-fee-1".into();
                }
                let s = pool.raydium_clmm.as_mut().unwrap();
                s.tick_current = self.tick;
                s.tick_spacing = self.spacing as u32;
                s.sqrt_price_x64 = price;
                s.liquidity = liquidity;
                s.raw_vault0 = VAULT;
                s.raw_vault1 = VAULT;
                s.trade_fee_rate = self.fee;
                s.collect_fee_on = match self.fee_token0 {
                    None => 0,
                    Some(true) => 1,
                    Some(false) => 2,
                };
                // create_amm_config allows protocol+fund <= 1e6. Routing all
                // fees here makes their exact atom count publicly observable.
                s.protocol_fee_rate = 1_000_000;
                s.fund_fee_rate = 0;
                s.protocol_fees0 = 0;
                s.protocol_fees1 = 0;
                s.bitmap.fill(0);
                s.tick_arrays = arrays
                    .map(|(start, _, ticks)| {
                        let bit = (start / span + 512) as usize;
                        if !ticks.is_empty() {
                            s.bitmap[bit / 64] |= 1u64 << (bit % 64);
                        }
                        RaydiumCLMMArray {
                            start_tick_index: start,
                            recent_epoch: s.bank_epoch,
                            address: array_address(&id, &s.program_id, &start.to_be_bytes()),
                            ticks: ticks
                                .into_iter()
                                .map(|(tick, net)| RaydiumCLMMTick {
                                    tick,
                                    liquidity_gross: Amount(net.unsigned_abs().into()),
                                    liquidity_net: net.to_string(),
                                    limit_orders: None,
                                    reward_growths_outside: vec![],
                                    fee_growth_outside0: Amount::zero(),
                                    fee_growth_outside1: Amount::zero(),
                                })
                                .collect(),
                        }
                    })
                    .collect();
            }
        }
        pool.validate()
            .unwrap_or_else(|e| panic!("{self:?}: {e:?}"));
        pool
    }
}
