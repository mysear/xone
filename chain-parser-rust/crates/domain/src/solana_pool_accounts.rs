use crate::{raydium, Pool};
use std::collections::{BTreeMap, BTreeSet};

struct PoolAccounts<'a> {
    pool: &'a Pool,
    writable: Vec<&'a str>,
    cpmm_observation: Option<String>,
    read_only: Vec<&'a str>,
}

impl PoolAccounts<'_> {
    fn writable(&self) -> impl Iterator<Item = &str> {
        self.writable
            .iter()
            .copied()
            .chain(self.cpmm_observation.as_deref())
    }
}

fn pool_accounts(pool: &Pool) -> crate::Result<Option<PoolAccounts<'_>>> {
    let (mut writable, mut read_only) = if let Some(state) = &pool.raydium_cpmm {
        (
            vec![state.vault0.as_str(), &state.vault1],
            vec![
                state.program_id.as_str(),
                &state.programdata,
                &state.amm_config,
                &state.authority,
            ],
        )
    } else if let Some(state) = &pool.raydium_clmm {
        let mut writable = vec![state.vault0.as_str(), &state.vault1, &state.observation];
        writable.extend(state.tick_arrays.iter().map(|array| array.address.as_str()));
        writable.extend(
            state
                .bitmap_extension
                .iter()
                .map(|bitmap| bitmap.address.as_str()),
        );
        writable.extend(
            state
                .reward_infos
                .iter()
                .filter(|reward| reward.initialized())
                .map(|reward| reward.token_vault.as_str()),
        );
        (
            writable,
            vec![
                state.program_id.as_str(),
                &state.programdata,
                &state.amm_config,
            ],
        )
    } else if let Some(state) = &pool.orca_whirlpool {
        let mut writable = vec![state.vault0.as_str(), &state.vault1, &state.oracle];
        writable.extend(state.tick_arrays.iter().map(|array| array.address.as_str()));
        writable.extend(
            state
                .reward_infos
                .iter()
                .filter(|reward| reward.initialized())
                .map(|reward| reward.vault.as_str()),
        );
        (
            writable,
            vec![
                state.program_id.as_str(),
                &state.programdata,
                &state.whirlpools_config,
            ],
        )
    } else {
        return Ok(None);
    };
    let cpmm_observation = pool
        .raydium_cpmm
        .as_ref()
        .and_then(|state| state.observation.as_ref())
        .map(|_| raydium::observation_address(&pool.pool_id))
        .transpose()?;
    writable.push(&pool.pool_id);
    read_only.extend([
        pool.token0.as_str(),
        &pool.token1,
        raydium::CLOCK,
        raydium::TOKEN_PROGRAM,
    ]);
    Ok(Some(PoolAccounts {
        pool,
        writable,
        cpmm_observation,
        read_only,
    }))
}

pub(crate) fn quote_accounts(pool: &Pool) -> crate::Result<Vec<String>> {
    if let Some(state) = &pool.meteora {
        return state.internal_accounts(pool);
    }
    Ok(pool_accounts(pool)?.map_or_else(Vec::new, |accounts| {
        accounts
            .writable()
            .chain(accounts.read_only.iter().copied())
            .map(str::to_owned)
            .collect()
    }))
}

pub(crate) fn account_access(pool: &Pool) -> crate::Result<(Vec<String>, Vec<&str>)> {
    Ok(pool_accounts(pool)?.map_or_else(
        || (vec![pool.pool_id.clone()], Vec::new()),
        |accounts| {
            (
                accounts.writable().map(str::to_owned).collect(),
                accounts.read_only,
            )
        },
    ))
}

/// These adapters model each writable account through its owning pool.
/// Shared read-only inputs are allowed, including mints and program config.
pub(crate) fn blocked_pools<'a>(
    pools: impl IntoIterator<Item = &'a Pool>,
) -> BTreeMap<String, String> {
    let mut accounts = Vec::new();
    let mut errors = BTreeMap::new();
    for pool in pools {
        match pool_accounts(pool) {
            Ok(Some(entry)) => accounts.push(entry),
            Ok(None) => {}
            Err(err) => {
                errors.insert(pool.pool_id.clone(), err.to_string());
            }
        }
    }
    let mut writers = BTreeMap::new();
    let mut blocked = BTreeSet::new();
    for entry in &accounts {
        let id = entry.pool.pool_id.as_str();
        for account in entry.writable() {
            let writer = *writers
                .entry((entry.pool.chain_key.as_str(), account))
                .or_insert(id);
            if writer != id {
                blocked.extend([writer, id]);
            }
        }
    }
    for entry in &accounts {
        let id = entry.pool.pool_id.as_str();
        for &account in &entry.read_only {
            if let Some(&writer) = writers.get(&(entry.pool.chain_key.as_str(), account)) {
                if writer != id {
                    blocked.extend([writer, id]);
                }
            }
        }
    }
    errors.extend(
        blocked
            .into_iter()
            .map(|id| (id.to_owned(), "SOLANA_POOL_ACCOUNT_CONFLICT".into())),
    );
    errors
}
