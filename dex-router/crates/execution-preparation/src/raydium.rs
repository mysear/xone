//! Pinned CP-Swap classic SPL with explicit account creation and WSOL funding.
use super::*;
use xone_domain::raydium as r;

const OBSERVATION_HEADER: usize = 43;
const OBSERVATION_ENTRY: usize = 40;
const OBSERVATION_TRAILER: usize = OBSERVATION_HEADER + r::CPMM_OBSERVATION_COUNT * OBSERVATION_ENTRY;
const OBSERVATION_SIZE: usize = OBSERVATION_TRAILER + 32;

fn owned<'a>(
    bank: &'a BTreeMap<String, Option<Account>>,
    key: &str,
    owner: &str,
    size: usize,
) -> Result<&'a [u8]> {
    let a = get(bank, key)?;
    if a.owner != owner || a.executable || a.data.len() != size {
        return Err(bad());
    }
    Ok(&a.data)
}
fn bump(seeds: &[&[u8]], program: &str, address: &str) -> Result<u8> {
    let target = m::pubkey(address)?;
    for nonce in (0..=255u8).rev() {
        let mut h = Sha256::new();
        for seed in seeds {
            h.update(seed);
        }
        h.update([nonce]);
        h.update(m::pubkey(program)?);
        h.update(b"ProgramDerivedAddress");
        let digest: [u8; 32] = h.finalize().into();
        if digest == target {
            return Ok(nonce);
        }
    }
    Err(bad())
}
pub(super) struct LegAccounts {
    pub addresses: classic_funding::Addresses,
    pub observation: String,
    pub ids: Vec<String>,
}

pub(super) fn leg_accounts(
    s: &SolanaQuote,
    request: &SolanaRequest,
    using_funding: bool,
) -> Result<LegAccounts> {
    let p = &s.pool;
    let state = p.raydium_cpmm.as_ref().ok_or_else(bad)?;
    let (input, output) = if s.zero {
        (&p.token0, &p.token1)
    } else {
        (&p.token1, &p.token0)
    };
    let addresses = classic_funding::Addresses::new(s, request, input, output)?;
    let observation = r::observation_address(&p.pool_id)?;
    let token_pd = m::pda(&[&m::pubkey(TOKEN)?], LOADER)?;
    let mut ids = vec![
        p.pool_id.clone(),
        state.amm_config.clone(),
        state.vault0.clone(),
        state.vault1.clone(),
        p.token0.clone(),
        p.token1.clone(),
        observation.clone(),
        r::PROGRAM_ID.into(),
        state.programdata.clone(),
        TOKEN.into(),
        token_pd,
        addresses.source.clone(),
        addresses.destination.clone(),
        s.context.caller.clone(),
        s.context.recipient.clone(),
        r::CLOCK.into(),
        state.authority.clone(),
        RENT.into(),
    ];
    if using_funding {
        ids.extend([
            SYSTEM.into(),
            ASSOCIATED.into(),
            m::pda(&[&m::pubkey(ASSOCIATED)?], LOADER)?,
        ]);
    }
    let mut unique = std::collections::BTreeSet::new();
    ids.retain(|id| unique.insert(id.clone()));
    Ok(LegAccounts {
        addresses,
        observation,
        ids,
    })
}

pub(super) fn verify_leg_bank(
    s: &SolanaQuote,
    observation: &str,
    bank: &BTreeMap<String, Option<Account>>,
    slot: u64,
    using_funding: bool,
) -> Result<()> {
    let p = &s.pool;
    let state = p.raydium_cpmm.as_ref().ok_or_else(bad)?;
    let pool_key = m::pubkey(&p.pool_id)?;
    code(
        bank,
        r::PROGRAM_ID,
        &state.program_code_sha256,
        slot,
        Some(state.deployed_slot),
    )?;
    code(bank, TOKEN, &state.token_program_code_sha256, slot, None)?;
    if using_funding {
        code(bank, ASSOCIATED, ASSOCIATED_CODE, slot, None)?;
        let system = get(bank, SYSTEM)?;
        if !system.executable || system.owner != "NativeLoader1111111111111111111111111111111" {
            return Err(bad());
        }
    }

    let raw = owned(bank, &p.pool_id, r::PROGRAM_ID, 637)?;
    let cfg = owned(bank, &state.amm_config, r::PROGRAM_ID, 236)?;
    if raw[..8] != [247, 237, 227, 245, 215, 195, 222, 70]
        || cfg[..8] != [218, 244, 33, 104, 203, 203, 43, 111]
        || raw[329] & !7 != 0
        || raw[329] & 4 != 0
        || raw[390] > 1
        || cfg[9] > 1
        || raw[391..397]
            .iter()
            .chain(raw[413..].iter())
            .any(|b| *b != 0)
        || cfg[124..].iter().any(|b| *b != 0)
    {
        return Err(err("PREPARATION_ACCOUNT_INVALID"));
    }
    let index = u16::from_le_bytes(cfg[10..12].try_into().map_err(|_| bad())?).to_be_bytes();
    if m::pda(&[b"amm_config", &index], r::PROGRAM_ID)? != state.amm_config
        || cfg[8] != bump(&[b"amm_config", &index], r::PROGRAM_ID, &state.amm_config)?
        || m::pda(&[b"vault_and_lp_mint_auth_seed"], r::PROGRAM_ID)? != state.authority
        || u32::from(raw[328]) != state.authority_bump
        || raw[330] != 9
        || m::key(raw, 136) != m::pda(&[b"pool_lp_mint", &pool_key], r::PROGRAM_ID)?
        || m::key(raw, 296) != observation
    {
        return Err(bad());
    }
    for (offset, want) in [
        (8, &state.amm_config),
        (72, &state.vault0),
        (104, &state.vault1),
        (168, &p.token0),
        (200, &p.token1),
    ] {
        if m::key(raw, offset) != *want {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
    }
    for (offset, want) in [
        (341, state.protocol_fees0),
        (349, state.protocol_fees1),
        (357, state.fund_fees0),
        (365, state.fund_fees1),
        (373, state.open_time),
        (381, state.recent_epoch),
        (397, state.creator_fees0),
        (405, state.creator_fees1),
    ] {
        if m::u64_at(raw, offset) != want {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
    }
    if u32::from(raw[331]) != state.mint0_decimals
        || u32::from(raw[332]) != state.mint1_decimals
        || u32::from(raw[389]) != state.creator_fee_on
        || (raw[390] == 1) != state.creator_fee_enabled
    {
        return Err(err("QUOTE_STATE_CHANGED"));
    }
    for (offset, want) in [
        (12, p.fee_numerator),
        (20, state.protocol_fee_rate),
        (28, state.fund_fee_rate),
        (108, state.creator_fee_rate),
        (116, state.creator_fee_share_rate),
    ] {
        if m::u64_at(cfg, offset) != want {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
    }
    let clock = owned(
        bank,
        r::CLOCK,
        "Sysvar1111111111111111111111111111111111111",
        40,
    )?;
    if m::u64_at(clock, 0) != slot
        || slot != state.bank_slot
        || m::u64_at(clock, 16) != state.bank_epoch
        || m::u64_at(clock, 32) != state.bank_unix_timestamp
    {
        return Err(err("QUOTE_CLOCK_CHANGED"));
    }
    let obs = owned(bank, observation, r::PROGRAM_ID, OBSERVATION_SIZE)?;
    verify_observation(obs, &p.pool_id, &p.protocol, state.observation.as_ref())?;
    for (i, (mint, vault, balance, decimals)) in [
        (
            &p.token0,
            &state.vault0,
            state.raw_vault0,
            state.mint0_decimals,
        ),
        (
            &p.token1,
            &state.vault1,
            state.raw_vault1,
            state.mint1_decimals,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let data = owned(bank, mint, TOKEN, 82)?;
        if data[45] != 1
            || u32::from(data[44]) != decimals
            || m::key(raw, 232 + i * 32) != TOKEN
            || m::pda(
                &[b"pool_vault", &pool_key, &m::pubkey(mint)?],
                r::PROGRAM_ID,
            )? != *vault
            || token(get(bank, vault)?, mint, &state.authority, TOKEN)? != balance
        {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
    }
    Ok(())
}

fn verify_observation(
    data: &[u8],
    pool: &str,
    protocol: &str,
    expected: Option<&r::RaydiumCPMMObservationState>,
) -> Result<()> {
    let index = m::u16_at(data, 9);
    if data[..8] != m::discriminator("ObservationState")
        || data[8] > 1
        || usize::from(index) >= r::CPMM_OBSERVATION_COUNT
        || m::key(data, 11) != pool
    {
        return Err(bad());
    }
    if let Some(expected) = expected {
        if data != observation_bytes(pool, protocol, expected)?.as_slice() {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
    }
    Ok(())
}

fn observation_bytes(
    pool: &str,
    protocol: &str,
    state: &r::RaydiumCPMMObservationState,
) -> Result<[u8; OBSERVATION_SIZE]> {
    if state.entries.len() != r::CPMM_OBSERVATION_COUNT
        || state.index as usize >= r::CPMM_OBSERVATION_COUNT
        || (protocol == r::LEGACY_PROFILE && state.last_update_timestamp != 0)
    {
        return Err(bad());
    }
    let mut data = [0u8; OBSERVATION_SIZE];
    data[..8].copy_from_slice(&m::discriminator("ObservationState"));
    data[8] = u8::from(state.initialized);
    data[9..11].copy_from_slice(&(state.index as u16).to_le_bytes());
    data[11..OBSERVATION_HEADER].copy_from_slice(&m::pubkey(pool)?);
    data[OBSERVATION_TRAILER..OBSERVATION_TRAILER + 8]
        .copy_from_slice(&state.last_update_timestamp.to_le_bytes());
    for (bytes, entry) in data[OBSERVATION_HEADER..OBSERVATION_TRAILER]
        .chunks_exact_mut(OBSERVATION_ENTRY)
        .zip(&state.entries)
    {
        let amount = |value: &Amount| u128::try_from(&value.0).map_err(|_| bad());
        bytes[..8].copy_from_slice(&entry.block_timestamp.to_le_bytes());
        bytes[8..24].copy_from_slice(&amount(&entry.cumulative_token_0_price_x32)?.to_le_bytes());
        bytes[24..].copy_from_slice(&amount(&entry.cumulative_token_1_price_x32)?.to_le_bytes());
    }
    Ok(data)
}

pub(super) fn observation_digest(pool: &Pool) -> Result<Option<String>> {
    pool.raydium_cpmm
        .as_ref()
        .and_then(|state| state.observation.as_ref())
        .map(|observation| {
            let bytes = observation_bytes(&pool.pool_id, &pool.protocol, observation)?;
            Ok(format!("{:x}", Sha256::digest(bytes)))
        })
        .transpose()
}

pub(super) fn observation_witness(
    bank: &BTreeMap<String, Option<Account>>,
    address: &str,
    digest: &str,
) -> Result<Value> {
    Ok(json!({
        "address": address, "owner": r::PROGRAM_ID,
        "lamports": get(bank, address)?.lamports.to_string(), "dataSha256": digest,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bank_checks_the_observation_ring_bound_to_the_quote() {
        let pool = r::PROGRAM_DATA;
        let row = 43 + 76 * 40;
        let trailer = 43 + 100 * 40;
        for protocol in [r::PROFILE, r::LEGACY_PROFILE] {
            let last_update = if protocol == r::PROFILE { 11 } else { 0u64 };
            let mut data = [0u8; 4075];
            data[..8].copy_from_slice(&m::discriminator("ObservationState"));
            data[8] = 1;
            data[9..11].copy_from_slice(&9u16.to_le_bytes());
            data[11..43].copy_from_slice(&m::pubkey(pool).unwrap());
            data[row..row + 8].copy_from_slice(&7u64.to_le_bytes());
            data[row + 8..row + 24].copy_from_slice(&12u128.to_le_bytes());
            data[row + 24..row + 40].copy_from_slice(&17u128.to_le_bytes());
            data[trailer..trailer + 8].copy_from_slice(&last_update.to_le_bytes());

            let mut expected = r::RaydiumCPMMObservationState {
                initialized: true,
                index: 9,
                last_update_timestamp: last_update,
                entries: vec![
                    r::RaydiumCPMMObservation {
                        block_timestamp: 0,
                        cumulative_token_0_price_x32: Amount::zero(),
                        cumulative_token_1_price_x32: Amount::zero(),
                    };
                    r::CPMM_OBSERVATION_COUNT
                ],
            };
            expected.entries[76] = r::RaydiumCPMMObservation {
                block_timestamp: 7,
                cumulative_token_0_price_x32: Amount::checked(12u128.into()).unwrap(),
                cumulative_token_1_price_x32: Amount::checked(17u128.into()).unwrap(),
            };
            verify_observation(&data, pool, protocol, Some(&expected)).unwrap();
            for offset in [8, 9, row, row + 8, row + 24, trailer, trailer + 8] {
                data[offset] ^= 1;
                verify_observation(&data, pool, protocol, None).unwrap();
                assert_eq!(
                    verify_observation(&data, pool, protocol, Some(&expected))
                        .unwrap_err()
                        .0,
                    "QUOTE_STATE_CHANGED",
                );
                data[offset] ^= 1;
            }
        }
    }
}

pub(super) fn swap_instruction(s: &SolanaQuote, leg: &LegAccounts) -> Result<Instruction> {
    let p = &s.pool;
    let state = p.raydium_cpmm.as_ref().ok_or_else(bad)?;
    let (input, output, iv, ov) = if s.zero {
        (&p.token0, &p.token1, &state.vault0, &state.vault1)
    } else {
        (&p.token1, &p.token0, &state.vault1, &state.vault0)
    };
    let instruction_name = if s.exact {
        "global:swap_base_output"
    } else {
        "global:swap_base_input"
    };
    let discriminator = Sha256::digest(instruction_name.as_bytes());
    let mut data = discriminator[..8].to_vec();
    for n in if s.exact {
        [s.limit, s.amount]
    } else {
        [s.amount, s.limit]
    } {
        data.extend(n.to_le_bytes());
    }
    let accounts = vec![
        meta(&s.context.caller, true, true),
        meta(&state.authority, false, false),
        meta(&state.amm_config, false, false),
        meta(&p.pool_id, false, true),
        meta(&leg.addresses.source, false, true),
        meta(&leg.addresses.destination, false, true),
        meta(iv, false, true),
        meta(ov, false, true),
        meta(TOKEN, false, false),
        meta(TOKEN, false, false),
        meta(input, false, false),
        meta(output, false, false),
        meta(&leg.observation, false, true),
    ];
    Ok(Instruction {
        program_id: r::PROGRAM_ID.into(),
        accounts,
        data_base64: STANDARD.encode(data),
    })
}

pub(super) async fn resolve(
    rpc: &Rpc,
    s: &SolanaQuote,
    request: SolanaRequest,
    next_pool: Option<&Pool>,
    budget: SwapBudget,
) -> Result<Value> {
    let using_funding = request.create_destination_ata
        || request.wrap_source_sol
        || request.refund_wrapped_source
        || request.unwrap_destination_sol;
    let mut leg = leg_accounts(s, &request, using_funding)?;
    if budget.priced() {
        leg.ids.push(orca::COMPUTE_BUDGET.into());
    }
    let ids = &leg.ids;
    let source = &leg.addresses.source;
    let destination = &leg.addresses.destination;
    let minimum_slot = s.pool.raydium_cpmm.as_ref().ok_or_else(bad)?.bank_slot;
    let response = rpc.capture_accounts(ids, minimum_slot).await?;
    let slot = response["context"]["slot"].as_u64().ok_or_else(bad)?;
    if slot < minimum_slot {
        return Err(err("PREPARATION_STALE_RPC"));
    }
    let values = response["value"]
        .as_array()
        .filter(|v| v.len() == ids.len())
        .ok_or_else(bad)?;
    let bank = ids
        .iter()
        .zip(values)
        .map(|(key, v)| Ok((key.clone(), account(v)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    verify_leg_bank(s, &leg.observation, &bank, slot, using_funding)?;
    budget.check_program(&bank)?;
    let required = if s.exact { s.limit } else { s.amount };
    let mut funding =
        classic_funding::prepare(rpc, &bank, s, &request, &leg.addresses, required).await?;
    funding.result["observedSlot"] = slot.into();
    if !funding.result["blockers"]
        .as_array()
        .ok_or_else(bad)?
        .is_empty()
    {
        return Ok(funding.result);
    }
    let recent_blockhash = rpc.latest_blockhash(slot).await?;
    let blockhash = recent_blockhash.hash.as_str();
    let last = recent_blockhash.last_valid_block_height;
    let mut instructions = budget.prefix();
    instructions.append(&mut funding.prefix);
    instructions.push(swap_instruction(s, &leg)?);
    instructions.extend(std::mem::take(&mut funding.suffix));
    let (message, wire) = SwapBudget::compile(&s.context.caller, blockhash, &instructions)?;
    let (cost, fee_slot) = rpc.message_fee(&message, &recent_blockhash).await?;
    if !funding.finish(s, &request, cost)? {
        return Ok(funding.result);
    }
    let mut result = funding.result;
    if s.pool
        .raydium_cpmm
        .as_ref()
        .is_some_and(|state| state.observation.is_some())
    {
        let digest = observation_digest(next_pool.ok_or_else(bad)?)?.ok_or_else(bad)?;
        result["expectedCpmmObservationAccounts"] =
            json!([observation_witness(&bank, &leg.observation, &digest)?]);
    }
    result["ready"] = true.into();
    result["recentBlockhash"] = blockhash.into();
    result["blockhashObservedSlot"] = recent_blockhash.observed_slot.into();
    result["lastValidBlockHeight"] = last.into();
    result["instructions"] = json!(instructions);
    if request.simulate {
        let response=rpc.call("simulateTransaction",json!([STANDARD.encode(&wire),{"encoding":"base64","commitment":"finalized","minContextSlot":fee_slot,"sigVerify":false,"replaceRecentBlockhash":false,"accounts":{"encoding":"base64","addresses":[source,destination,s.context.caller]}}])).await?;
        let observed = response["context"]["slot"]
            .as_u64()
            .filter(|n| *n >= fee_slot)
            .ok_or_else(bad)?;
        let v = &response["value"];
        if v.get("err") != Some(&Value::Null) {
            return Err(err("PREPARATION_SIMULATION_FAILED"));
        }
        let after = v["accounts"]
            .as_array()
            .filter(|v| v.len() == 3)
            .ok_or_else(bad)?;
        let before = [
            values[ids.iter().position(|v| v == source).ok_or_else(bad)?].clone(),
            values[ids.iter().position(|v| v == destination).ok_or_else(bad)?].clone(),
            values[ids
                .iter()
                .position(|v| v == &s.context.caller)
                .ok_or_else(bad)?]
            .clone(),
        ];
        let (paid, received) =
            verify_simulated_settlement(&s.context, &result, &before, after, cost)?;
        result["simulation"] = json!({"level":"RPC_SIMULATED","success":true,"observedSlot":observed,"actualInput":paid.to_string(),"actualOutput":received.to_string(),"unitsConsumed":v["unitsConsumed"],"independentProductionVerification":false});
    }
    result["messageBase64"] = STANDARD.encode(message).into();
    result["unsignedTransaction"] = STANDARD.encode(wire).into();
    result["requiredSigners"] = json!([s.context.caller]);
    result["preparationHash"] = hash(&result)?.into();
    Ok(result)
}
