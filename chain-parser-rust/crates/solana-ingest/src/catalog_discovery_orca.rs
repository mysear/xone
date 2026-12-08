//! Derive a Whirlpool scout's account scope from a candidate account. The
//! caller repeats identity checks against the native Bank and fully decodes it.
use crate::{
    orca::{self, PROGRAM_ID},
    raydium::{key_at, pda, pubkey, RpcAccount},
    rpc::center_tick_window,
};
use xone_config::PoolConfig;
use xone_domain::{
    err,
    orca::{MAX_TICK, MIN_TICK},
    Result,
};

// cc683ec92acb5e7606caa3d8e514d9383e9c7c11, state/whirlpool.rs.
const WHIRLPOOL_DISCRIMINATOR: [u8; 8] = [63, 149, 209, 12, 225, 128, 99, 9];
const WHIRLPOOL_SIZE: usize = 653;
const TICKS_PER_ARRAY: i32 = 88;

pub(super) fn pool_id(template: &PoolConfig, pair: &[String; 2]) -> Result<String> {
    orca::required_accounts(template)?;
    if orca::has_adaptive_oracle(&template.protocol) {
        return Err(err("SOLANA_DISCOVERY_ORCA_ID_REQUIRED"));
    }
    let config = template
        .orca_whirlpool
        .as_ref()
        .ok_or_else(|| err("SOLANA_DISCOVERY_TEMPLATE"))?;
    let starts = &config.tick_array_starts;
    // required_accounts checked contiguous starts and the u16 spacing bound.
    // Static Whirlpool uses its spacing as the fee tier PDA seed.
    let spacing = u16::try_from((starts[1] - starts[0]) / TICKS_PER_ARRAY)
        .map_err(|_| err("ORCA_ARRAY_SEQUENCE"))?;
    Ok(whirlpool_address(&template.accounts[3], pair, spacing)?.0)
}

pub(super) fn build(
    template: &PoolConfig,
    pair: &[String; 2],
    id: &str,
    account: &RpcAccount,
) -> Result<PoolConfig> {
    orca::required_accounts(template)?;
    let state = &account.data;
    if account.owner != PROGRAM_ID
        || account.executable
        || account.lamports == 0
        || state.len() != WHIRLPOOL_SIZE
        || state[..8] != WHIRLPOOL_DISCRIMINATOR
    {
        return Err(err("ACCOUNT_OWNER_OR_LAYOUT"));
    }

    let spacing = u16::from_le_bytes([state[41], state[42]]);
    let tier = u16::from_le_bytes([state[43], state[44]]);
    let adaptive = orca::has_adaptive_oracle(&template.protocol);
    if spacing == 0 || adaptive == (tier == spacing) {
        return Err(err("ORCA_ADAPTIVE_FEE_UNSUPPORTED"));
    }
    let whirlpools_config = &template.accounts[3];
    let (derived_id, bump) = whirlpool_address(whirlpools_config, pair, tier)?;
    if id != derived_id
        || state[40] != bump
        || key_at(state, 8) != *whirlpools_config
        || key_at(state, 101) != pair[0]
        || key_at(state, 181) != pair[1]
    {
        return Err(err("POOL_ACCOUNT_IDENTITY"));
    }

    let tick = i32::from_le_bytes(state[81..85].try_into().unwrap());
    if !(MIN_TICK - 1..=MAX_TICK).contains(&tick) {
        return Err(err("ORCA_TICK_RANGE"));
    }
    let mut pool = template.clone();
    let config = pool
        .orca_whirlpool
        .as_mut()
        .ok_or_else(|| err("SOLANA_DISCOVERY_TEMPLATE"))?;
    let span = i32::from(spacing) * TICKS_PER_ARRAY;
    config.tick_array_starts = center_tick_window(
        tick.div_euclid(span),
        span,
        config.tick_array_starts.len(),
        MIN_TICK.div_euclid(span)..=MAX_TICK.div_euclid(span),
    )
    .ok_or_else(|| err("ORCA_CURRENT_TICK_UNPROVEN"))?;

    pool.id = derived_id;
    pool.token0 = pair[0].clone();
    pool.token1 = pair[1].clone();
    // InitializePool creates ordinary vault accounts, then records their keys in
    // the pool. The native decoder checks those keys and the SPL vault authority.
    pool.accounts = vec![
        pool.id.clone(),
        key_at(state, 133),
        key_at(state, 213),
        whirlpools_config.clone(),
        pool.token0.clone(),
        pool.token1.clone(),
    ];
    // Use the decoder's canonical Oracle, tick array and program dependencies.
    orca::required_accounts(&pool)?;
    Ok(pool)
}

fn whirlpool_address(config: &str, pair: &[String; 2], tier: u16) -> Result<(String, u8)> {
    let mint0 = pubkey(&pair[0])?;
    let mint1 = pubkey(&pair[1])?;
    if mint0 >= mint1 {
        return Err(err("ORCA_MINT_ORDER"));
    }
    pda(
        &[
            b"whirlpool",
            &pubkey(config)?,
            &mint0,
            &mint1,
            &tier.to_le_bytes(),
        ],
        &pubkey(PROGRAM_ID)?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use xone_domain::orca::PROGRAM_DATA;

    fn key(n: u8) -> String {
        bs58::encode([n; 32]).into_string()
    }

    fn template(protocol: &str) -> PoolConfig {
        serde_json::from_value(json!({
            "id": key(1), "protocol": protocol, "program_id": PROGRAM_ID,
            "token0": key(5), "token1": key(6),
            "accounts": [key(1), key(2), key(3), key(4), key(5), key(6)],
            "fee_numerator": 300, "fee_denominator": 1000000,
            "orca_whirlpool": {
                "expected_programdata": PROGRAM_DATA,
                "expected_program_code_sha256": "a".repeat(64),
                "expected_deployed_slot": 123,
                "expected_token_program_code_sha256": "b".repeat(64),
                "tick_array_starts": [-5632, 0, 5632], "max_steps": 128,
            },
        }))
        .unwrap()
    }

    fn candidate(pair: &[String; 2], tier: u16, tick: i32) -> (String, RpcAccount) {
        let (id, bump) = whirlpool_address(&key(4), pair, tier).unwrap();
        let mut data = vec![0; WHIRLPOOL_SIZE];
        data[..8].copy_from_slice(&WHIRLPOOL_DISCRIMINATOR);
        data[8..40].copy_from_slice(&[4; 32]);
        data[40] = bump;
        data[41..43].copy_from_slice(&64u16.to_le_bytes());
        data[43..45].copy_from_slice(&tier.to_le_bytes());
        data[81..85].copy_from_slice(&tick.to_le_bytes());
        data[101..133].copy_from_slice(&pubkey(&pair[0]).unwrap());
        data[133..165].copy_from_slice(&[7; 32]);
        data[181..213].copy_from_slice(&pubkey(&pair[1]).unwrap());
        data[213..245].copy_from_slice(&[8; 32]);
        (
            id,
            RpcAccount {
                owner: PROGRAM_ID.into(),
                data,
                executable: false,
                lamports: 1,
            },
        )
    }

    #[test]
    fn static_candidate_uses_its_own_vaults_and_negative_tick_window() {
        let template = template("orca-whirlpools-static");
        let pair = [key(10), key(11)];
        let (id, account) = candidate(&pair, 64, -5633);
        assert_eq!(pool_id(&template, &pair).unwrap(), id);
        let pool = build(&template, &pair, &id, &account).unwrap();
        assert_eq!(
            pool.accounts,
            [id, key(7), key(8), key(4), key(10), key(11)]
        );
        assert_eq!(
            pool.orca_whirlpool.unwrap().tick_array_starts,
            [-16896, -11264, -5632]
        );
    }

    #[test]
    fn adaptive_candidate_requires_an_explicit_id_bound_to_the_actual_tier() {
        let template = template("orca-whirlpools-adaptive");
        let pair = [key(10), key(11)];
        let (id, mut account) = candidate(&pair, 91, 0);
        assert_eq!(
            pool_id(&template, &pair).unwrap_err().0,
            "SOLANA_DISCOVERY_ORCA_ID_REQUIRED"
        );
        assert_eq!(build(&template, &pair, &id, &account).unwrap().id, id);
        account.data[43..45].copy_from_slice(&92u16.to_le_bytes());
        assert_eq!(
            build(&template, &pair, &id, &account).unwrap_err().0,
            "POOL_ACCOUNT_IDENTITY"
        );
    }
}
