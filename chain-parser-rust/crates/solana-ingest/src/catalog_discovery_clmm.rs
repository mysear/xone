//! Candidate account plans for Raydium CLMM pools of an approved deployment.
//! Layout and seeds follow the pinned 6d7a0f82 `PoolState` and pool constructors.
use crate::{
    raydium::{key_at, pda, pubkey, RpcAccount},
    raydium_clmm::{required_accounts, PROGRAM_ID},
    rpc::center_tick_window,
};
use xone_config::PoolConfig;
use xone_domain::{
    err,
    raydium_clmm::{
        supports_bitmap_extension, supports_classic_profile, supports_dynamic_fee, MAX_TICK,
        MIN_TICK,
    },
    Result,
};

const POOL_LEN: usize = 1544;
const POOL_DISCRIMINATOR: [u8; 8] = [247, 237, 227, 245, 215, 195, 222, 70];
const TICKS_PER_ARRAY: i32 = 60;

pub(super) fn pool_id(template: &PoolConfig, pair: &[String; 2]) -> Result<String> {
    if template.protocol == "raydium-clmm-custom-seed" {
        return Err(err("SOLANA_DISCOVERY_EXPLICIT_ID_REQUIRED"));
    }
    Ok(pool_address(template, pair, 0)?.0)
}

fn pool_address(
    template: &PoolConfig,
    pair: &[String; 2],
    seed_index: u16,
) -> Result<(String, u8)> {
    if template.program_id != PROGRAM_ID
        || template.raydium_clmm.is_none()
        || template.accounts.len() != 7
        || !supports_classic_profile(&template.protocol)
    {
        return Err(err("SOLANA_DISCOVERY_TEMPLATE"));
    }
    let program = pubkey(PROGRAM_ID)?;
    let config = pubkey(&template.accounts[3])?;
    let mint0 = pubkey(&pair[0])?;
    let mint1 = pubkey(&pair[1])?;
    if mint0 >= mint1 {
        return Err(err("RAYCLMM_MINT_ORDER"));
    }
    let seed_bytes = seed_index.to_le_bytes();
    let seed: &[u8] = if seed_index == 0 { &[] } else { &seed_bytes };
    pda(&[b"pool", &config, &mint0, &mint1, seed], &program)
}

pub(super) fn build(
    template: &PoolConfig,
    pair: &[String; 2],
    id: &str,
    account: &RpcAccount,
) -> Result<PoolConfig> {
    let state = &account.data;
    if account.owner != PROGRAM_ID
        || account.executable
        || account.lamports == 0
        || state.len() != POOL_LEN
        || state[..8] != POOL_DISCRIMINATOR
    {
        return Err(err("ACCOUNT_OWNER_OR_LAYOUT"));
    }
    if state[389] & 16 != 0 {
        return Err(err("POOL_SWAP_DISABLED"));
    }
    let seed_index = u16::from_le_bytes([state[391], state[392]]);
    if !supports_dynamic_fee(&template.protocol)
        && (template.protocol == "raydium-clmm-custom-seed") != (seed_index > 0)
    {
        return Err(err("RAYCLMM_SEED_PROFILE"));
    }
    let (address, bump) = pool_address(template, pair, seed_index)?;
    if id != address {
        return Err(err("POOL_ACCOUNT_IDENTITY"));
    }

    let program = pubkey(PROGRAM_ID)?;
    let pool_key = pubkey(id)?;
    let config = &template.accounts[3];
    let vault0 = pda(&[b"pool_vault", &pool_key, &pubkey(&pair[0])?], &program)?.0;
    let vault1 = pda(&[b"pool_vault", &pool_key, &pubkey(&pair[1])?], &program)?.0;
    let observation = pda(&[b"observation", &pool_key], &program)?.0;
    let expected = [
        (9, config),
        (73, &pair[0]),
        (105, &pair[1]),
        (137, &vault0),
        (169, &vault1),
        (201, &observation),
    ];
    if state[8] != bump
        || expected
            .iter()
            .any(|(offset, key)| key_at(state, *offset) != **key)
    {
        return Err(err("POOL_ACCOUNT_IDENTITY"));
    }

    let mut candidate = template.clone();
    candidate.id = id.into();
    candidate.token0 = pair[0].clone();
    candidate.token1 = pair[1].clone();
    candidate.accounts = vec![
        address,
        vault0,
        vault1,
        config.clone(),
        pair[0].clone(),
        pair[1].clone(),
        observation,
    ];
    let config = candidate
        .raydium_clmm
        .as_mut()
        .ok_or_else(|| err("RAYCLMM_CONFIG_REQUIRED"))?;
    let starts = &config.tick_array_starts;
    let spacing = i32::from(u16::from_le_bytes([state[235], state[236]]));
    let span = TICKS_PER_ARRAY * spacing;
    if !(1..=1000).contains(&spacing)
        || !(3..=7).contains(&starts.len())
        || i64::from(starts[1]) - i64::from(starts[0]) != i64::from(span)
    {
        return Err(err("RAYCLMM_ARRAY_SEQUENCE"));
    }
    let tick = i32::from_le_bytes(state[269..273].try_into().unwrap());
    if !(MIN_TICK..MAX_TICK).contains(&tick) {
        return Err(err("RAYCLMM_PRICE_TICK"));
    }
    let (lower, upper): (i32, i32) = if supports_bitmap_extension(&candidate.protocol) {
        (-7680, 7679)
    } else {
        (-512, 511)
    };
    config.tick_array_starts = center_tick_window(
        tick.div_euclid(span),
        span,
        starts.len(),
        lower.max(MIN_TICK.div_euclid(span))..=upper.min(MAX_TICK.div_euclid(span)),
    )
    .ok_or_else(|| err("RAYCLMM_CURRENT_TICK_UNPROVEN"))?;
    // The owner decodes these dependencies from a complete native Bank before
    // promoting the candidate. Required-account derivation also pins the bitmap
    // extension, Token program and program deployment for the approved adapter.
    required_accounts(&candidate)?;
    Ok(candidate)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn standard_pool_and_dependencies_match_original_program_fixture() {
        let raw = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../integration/tools/reference/raydium-clmm/base-fixture.json",
        ));
        let fixture: Value = serde_json::from_str(raw).unwrap();
        let template: PoolConfig = serde_json::from_value(fixture["pool_config"].clone()).unwrap();
        let pair = [template.token0.clone(), template.token1.clone()];
        let mut account = RpcAccount::decode(&fixture["rpc_accounts"][&template.id]).unwrap();
        assert_eq!(pool_id(&template, &pair).unwrap(), template.id);
        let candidate = build(&template, &pair, &template.id, &account).unwrap();
        assert_eq!(candidate.accounts, template.accounts);
        assert_eq!(
            serde_json::to_value(required_accounts(&candidate).unwrap()).unwrap(),
            fixture["rpc_request_accounts"]
        );

        account.data[269..273].copy_from_slice(&(-1i32).to_le_bytes());
        let candidate = build(&template, &pair, &template.id, &account).unwrap();
        assert_eq!(
            candidate.raydium_clmm.unwrap().tick_array_starts,
            [-240, -180, -120, -60, 0, 60, 120]
        );

        account.data[391] = 1;
        assert_eq!(
            build(&template, &pair, &template.id, &account)
                .unwrap_err()
                .0,
            "RAYCLMM_SEED_PROFILE"
        );

        let mut custom = template.clone();
        custom.protocol = "raydium-clmm-custom-seed".into();
        assert_eq!(
            pool_id(&custom, &pair).unwrap_err().0,
            "SOLANA_DISCOVERY_EXPLICIT_ID_REQUIRED"
        );
        // Index 1 addresses emitted by the original program's custom-seed reference runner.
        let seeded_id = "98zzGkYxb3BByTeyKd3BSsQvbNhKvuid37ctrPEniQkP";
        account.data[8] = 255;
        account.data[269..273].copy_from_slice(&30720i32.to_le_bytes());
        for (offset, address) in [
            (137, "71myVVUqNGHcDD3Pc3PV72eJ1Zpc1ruA9SPUVv5So5UQ"),
            (169, "5ij5fLvvPBLbnFfvbPMQcJpJJJW28wzmh2ANzUAiL97E"),
            (201, "EuNNLKRg8BBLGoE6g54tW9f1KaaoBynxC6GdPtpY6RYD"),
        ] {
            account.data[offset..offset + 32].copy_from_slice(&pubkey(address).unwrap());
        }
        assert_eq!(
            build(&custom, &pair, &template.id, &account).unwrap_err().0,
            "POOL_ACCOUNT_IDENTITY"
        );
        let seeded = build(&custom, &pair, seeded_id, &account).unwrap();
        assert_eq!(seeded.id, seeded_id);
        assert_eq!(
            required_accounts(&seeded).unwrap().last().unwrap(),
            "FEBWgmX1dxGs7wm526hfDetYw9mso7fvFa4vq9moJPna"
        );
    }
}
