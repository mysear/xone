use crate::{raydium, Pool};
use std::collections::{BTreeMap, BTreeSet};

struct PoolAccounts<'a> {
    pool: &'a Pool,
    writable: Vec<&'a str>,
    cpmm_observation: Option<String>,
    read_only: Vec<&'a str>,
    mint_decimals: [u32; 2],
    spl_token_digest: &'a str,
    bank_clock: (u64, u64, u64),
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
    let (mut writable, mut read_only, mint_decimals, spl_token_digest, bank_clock) =
        if let Some(state) = &pool.raydium_cpmm {
            (
                vec![state.vault0.as_str(), &state.vault1],
                vec![
                    state.program_id.as_str(),
                    &state.programdata,
                    &state.amm_config,
                    &state.authority,
                ],
                [state.mint0_decimals, state.mint1_decimals],
                state.token_program_code_sha256.as_str(),
                (state.bank_slot, state.bank_epoch, state.bank_unix_timestamp),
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
            let mut read_only = vec![
                state.program_id.as_str(),
                &state.programdata,
                &state.amm_config,
            ];
            read_only.extend(
                state
                    .reward_infos
                    .iter()
                    .filter(|reward| reward.initialized())
                    .map(|reward| reward.token_mint.as_str()),
            );
            (
                writable,
                read_only,
                [state.mint0_decimals, state.mint1_decimals],
                state.token_program_code_sha256.as_str(),
                (state.bank_slot, state.bank_epoch, state.bank_unix_timestamp),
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
            let mut read_only = vec![
                state.program_id.as_str(),
                &state.programdata,
                &state.whirlpools_config,
            ];
            read_only.extend(
                state
                    .reward_infos
                    .iter()
                    .filter(|reward| reward.initialized())
                    .map(|reward| reward.mint.as_str()),
            );
            if let Some(token_2022) = &state.token_2022 {
                read_only.extend([crate::spl_token_2022::PROGRAM, &token_2022.programdata]);
            }
            (
                writable,
                read_only,
                [state.mint0_decimals, state.mint1_decimals],
                state.token_program_code_sha256.as_str(),
                (state.bank_slot, state.bank_epoch, state.bank_unix_timestamp),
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
        mint_decimals,
        spl_token_digest,
        bank_clock,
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

/// Account roles used to check shared dependencies in a snapshot with Meteora pools.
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

/// Candidate exclusions for pools whose swaps need consistent account and Bank state.
/// These adapters model each writable account through its owning pool.
/// Shared read-only inputs are allowed, including mints and program config.
pub(crate) fn blocked_pools<'a>(
    pools: impl IntoIterator<Item = &'a Pool>,
) -> BTreeMap<String, String> {
    let mut accounts = Vec::new();
    let mut blocked = BTreeMap::new();
    for pool in pools {
        match pool_accounts(pool) {
            Ok(Some(entry)) => accounts.push(entry),
            Ok(None) => {}
            Err(error) => {
                blocked.insert(pool.pool_id.clone(), error.0);
            }
        }
    }
    let mut writers = BTreeMap::new();
    let mut mint_bindings = BTreeMap::new();
    let mut conflicting_mints = BTreeSet::new();
    let mut bank_clocks = BTreeMap::new();
    let mut conflicting_clocks = BTreeSet::new();
    let mut conflicting_accounts = BTreeSet::new();
    for entry in &accounts {
        let id = entry.pool.pool_id.as_str();
        let chain = entry.pool.chain_key.as_str();
        if *bank_clocks.entry(chain).or_insert(entry.bank_clock) != entry.bank_clock {
            conflicting_clocks.insert(chain);
        }
        let token_2022 = entry
            .pool
            .orca_whirlpool
            .as_ref()
            .and_then(|state| state.token_2022.as_ref());
        for (index, mint) in [&entry.pool.token0, &entry.pool.token1]
            .into_iter()
            .enumerate()
        {
            let token_2022_binding = token_2022.and_then(|state| {
                let asset = if index == 0 {
                    &state.token0
                } else {
                    &state.token1
                };
                asset.as_ref().map(|asset| {
                    (
                        state.programdata.as_str(),
                        state.deployed_slot,
                        state.program_code_sha256.as_str(),
                        asset.mint_data.as_str(),
                    )
                })
            });
            let binding = (
                entry.mint_decimals[index],
                token_2022_binding
                    .is_none()
                    .then_some(entry.spl_token_digest),
                token_2022_binding,
            );
            let key = (entry.pool.chain_key.as_str(), mint.as_str());
            if *mint_bindings.entry(key).or_insert(binding) != binding {
                conflicting_mints.insert(key);
            }
        }
        for account in entry.writable() {
            let writer = *writers
                .entry((entry.pool.chain_key.as_str(), account))
                .or_insert(id);
            if writer != id {
                conflicting_accounts.extend([writer, id]);
            }
        }
    }
    for entry in &accounts {
        let id = entry.pool.pool_id.as_str();
        for &account in &entry.read_only {
            if let Some(&writer) = writers.get(&(entry.pool.chain_key.as_str(), account)) {
                conflicting_accounts.extend([writer, id]);
            }
        }
    }
    blocked.extend(
        conflicting_accounts
            .into_iter()
            .map(|id| (id.to_owned(), "SOLANA_POOL_ACCOUNT_CONFLICT".into())),
    );
    for entry in &accounts {
        let pool = entry.pool;
        if conflicting_clocks.contains(pool.chain_key.as_str()) {
            blocked
                .entry(pool.pool_id.clone())
                .or_insert_with(|| "SOLANA_POOL_CLOCK_CONFLICT".into());
        }
        if [&pool.token0, &pool.token1]
            .into_iter()
            .any(|mint| conflicting_mints.contains(&(pool.chain_key.as_str(), mint.as_str())))
        {
            blocked
                .entry(pool.pool_id.clone())
                .or_insert_with(|| "SOLANA_POOL_MINT_CONFLICT".into());
        }
    }
    blocked
}
