use crate::{
    raydium::{key_at, pda, pubkey, required_accounts, RpcAccount},
    rpc::{CPMM_PROGRAM, TOKEN_PROGRAM},
};
use xone_config::PoolConfig;
use xone_domain::{err, raydium::observation_address, Result};

const POOL_DISCRIMINATOR: [u8; 8] = [247, 237, 227, 245, 215, 195, 222, 70];
const POOL_SIZE: usize = 637;

/// Construct the candidate scope from an explicit address and a prospective pool
/// account. The ordinary frozen Bank decoder must still validate all dependencies.
pub(super) fn build(
    template: &PoolConfig,
    pair: &[String; 2],
    id: &str,
    account: &RpcAccount,
) -> Result<PoolConfig> {
    required_accounts(template)?;
    let config = &template.accounts[3];
    let data = &account.data;
    if account.owner != CPMM_PROGRAM
        || account.executable
        || account.lamports == 0
        || data.len() != POOL_SIZE
        || data[..8] != POOL_DISCRIMINATOR
        || data[329] & !3 != 0
    {
        return Err(err("SOLANA_DISCOVERY_CPMM_HINT_LAYOUT"));
    }

    let mint0 = pubkey(&pair[0])?;
    let mint1 = pubkey(&pair[1])?;
    if mint0 >= mint1 {
        return Err(err("RAYDIUM_MINT_ORDER"));
    }
    let program = pubkey(CPMM_PROGRAM)?;
    let pool = pubkey(id)?;
    let canonical = pda(&[b"pool", &pubkey(config)?, &mint0, &mint1], &program)?.0;
    if id == canonical {
        return Err(err("SOLANA_DISCOVERY_CPMM_HINT_CANONICAL"));
    }

    // The pinned program accepts a signer for a noncanonical pool, while the
    // vaults, LP mint and observation PDAs still use the actual pool address.
    let vault0 = pda(&[b"pool_vault", &pool, &mint0], &program)?.0;
    let vault1 = pda(&[b"pool_vault", &pool, &mint1], &program)?.0;
    let lp_mint = pda(&[b"pool_lp_mint", &pool], &program)?.0;
    if key_at(data, 8) != *config
        || key_at(data, 72) != vault0
        || key_at(data, 104) != vault1
        || key_at(data, 136) != lp_mint
        || key_at(data, 168) != pair[0]
        || key_at(data, 200) != pair[1]
        || key_at(data, 232) != TOKEN_PROGRAM
        || key_at(data, 264) != TOKEN_PROGRAM
        || key_at(data, 296) != observation_address(id)?
    {
        return Err(err("SOLANA_DISCOVERY_CPMM_HINT_IDENTITY"));
    }

    let mut candidate = template.clone();
    candidate.id = id.into();
    candidate.token0 = pair[0].clone();
    candidate.token1 = pair[1].clone();
    candidate.accounts = vec![
        id.into(),
        vault0,
        vault1,
        config.clone(),
        pair[0].clone(),
        pair[1].clone(),
    ];
    candidate
        .raydium_cpmm
        .as_mut()
        .ok_or_else(|| err("RAYDIUM_CONFIG_REQUIRED"))?
        .capture_observation = true;
    required_accounts(&candidate)?;
    Ok(candidate)
}
