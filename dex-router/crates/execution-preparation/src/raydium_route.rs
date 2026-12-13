//! Unsigned atomic messages for ordered SPL and Token-2022 swap paths.
use super::*;
use std::collections::BTreeSet;
use xone_execution_plan::solana_unsigned::MAX_INSTRUCTIONS;
use xone_domain::protocols::solana_atomic_swap_program;
use xone_domain::spl_token_2022::PROGRAM as TOKEN22;
use xone_protocol_math::{exact_out::quote_exact_out, orca_two_hop, quote_exact_in};

#[derive(Debug)]
pub(super) struct AtomicLeg {
    quote: SolanaQuote,
    orca_tick: Option<i32>,
    rayclmm: Option<RayclmmWindow>,
    input_transfer_fee: u64,
    output_transfer_fee: u64,
    orca_two_hop: Option<OrcaTwoHopLeg>,
    cpmm_observation_digest: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum OrcaTwoHopLeg {
    First,
    Second,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RayclmmWindow {
    tick_before: i32,
    arrays: Vec<String>,
}

enum LegAccounts {
    Cpmm(raydium::LegAccounts),
    Orca(orca::LegAccounts),
    Rayclmm(rayclmm::LegAccounts),
}

impl LegAccounts {
    fn resolve(leg: &AtomicLeg, request: &SolanaRequest) -> Result<Self> {
        if leg.orca_tick.is_some() {
            orca::leg_accounts(&leg.quote, request, false).map(Self::Orca)
        } else if leg.rayclmm.is_some() {
            rayclmm::leg_accounts(&leg.quote, request, false).map(Self::Rayclmm)
        } else {
            raydium::leg_accounts(&leg.quote, request, false).map(Self::Cpmm)
        }
    }
    fn addresses(&self) -> &classic_funding::Addresses {
        match self {
            Self::Cpmm(cpmm) => &cpmm.addresses,
            Self::Orca(orca) => &orca.addresses,
            Self::Rayclmm(clmm) => &clmm.addresses,
        }
    }
    fn ids(&self) -> &[String] {
        match self {
            Self::Cpmm(cpmm) => &cpmm.ids,
            Self::Orca(orca) => &orca.ids,
            Self::Rayclmm(clmm) => &clmm.ids,
        }
    }
    fn verify_bank(
        &self,
        leg: &AtomicLeg,
        bank: &BTreeMap<String, Option<Account>>,
        slot: u64,
    ) -> Result<()> {
        match self {
            Self::Cpmm(cpmm) => {
                raydium::verify_leg_bank(&leg.quote, &cpmm.observation, bank, slot, false)
            }
            Self::Orca(_) => orca::verify_leg_bank(&leg.quote, bank, slot, false),
            Self::Rayclmm(clmm) => rayclmm::verify_leg_bank(&leg.quote, clmm, bank, slot, false),
        }
    }
    fn swap(&self, leg: &AtomicLeg) -> Result<Instruction> {
        match self {
            Self::Cpmm(cpmm) => raydium::swap_instruction(&leg.quote, cpmm),
            Self::Orca(orca_leg) => orca::swap_instruction(
                &leg.quote,
                &orca_leg.addresses,
                leg.orca_tick.ok_or_else(bad)?,
            ),
            Self::Rayclmm(clmm) => rayclmm::swap_instruction(
                &leg.quote,
                &clmm.addresses,
                &leg.rayclmm.as_ref().ok_or_else(bad)?.arrays,
                true,
            ),
        }
    }
}

pub struct SolanaRouteLeg {
    pub pool: Pool,
    pub zero_for_one: bool,
    pub input: u64,
    pub output: u64,
}

pub struct SolanaRouteQuote {
    pub context: Context,
    pub plan_hash: String,
    pub quote_view_id: String,
    pub snapshot: SnapshotRef,
    pub exact_out: bool,
    pub limit: u64,
    pub quoted_input: u64,
    pub quoted_output: u64,
    pub legs: Vec<SolanaRouteLeg>,
    /// Exclusive leg offsets of the ordered paths in the allocation.
    pub path_ends: Vec<usize>,
    /// First leg offset of each committed Whirlpool vault-to-vault pair.
    pub orca_two_hop_starts: Vec<usize>,
}

pub async fn prepare_solana_route_captured_from_sources(
    urls: &[String],
    genesis_hash: &str,
    route: &SolanaRouteQuote,
    deadline: tokio::time::Instant,
) -> Result<SolanaPreparation> {
    prepare_solana_route_with_budget(urls, genesis_hash, route, deadline, None).await
}

pub async fn prepare_solana_route_with_budget(
    urls: &[String],
    genesis_hash: &str,
    route: &SolanaRouteQuote,
    deadline: tokio::time::Instant,
    max_touched_ticks: Option<u64>,
) -> Result<SolanaPreparation> {
    prepare_solana_route_with_price(urls, genesis_hash, route, deadline, max_touched_ticks, 0).await
}

pub async fn prepare_solana_route_with_price(
    urls: &[String],
    genesis_hash: &str,
    route: &SolanaRouteQuote,
    deadline: tokio::time::Instant,
    max_touched_ticks: Option<u64>,
    micro_lamports: u64,
) -> Result<SolanaPreparation> {
    let legs = replay_for_preparation(deadline, max_touched_ticks, || route.validated_legs())?;
    let budget = SwapBudget::new(micro_lamports, needs_route_compute_budget(&legs), legs.len())?;
    let scope = PreparationBinding {
        context: &route.context,
        plan_hash: &route.plan_hash,
        quote_view_id: &route.quote_view_id,
        snapshot: &route.snapshot,
    };
    prepare_from_sources(
        urls,
        genesis_hash,
        scope,
        PreparationTask::AtomicRoute(route, legs),
        budget,
        deadline,
    )
    .await
}

impl SolanaRouteQuote {
    fn paths(&self) -> Result<Vec<std::ops::Range<usize>>> {
        let mut start = 0;
        let mut paths = Vec::new();
        for &end in &self.path_ends {
            if end <= start || end > self.legs.len() {
                return Err(err("PREPARATION_SOLANA_ROUTE_MISMATCH"));
            }
            paths.push(start..end);
            start = end;
        }
        if start != self.legs.len() {
            return Err(err("PREPARATION_SOLANA_ROUTE_MISMATCH"));
        }
        Ok(paths)
    }

    fn validated_legs(&self) -> Result<Vec<AtomicLeg>> {
        self.validate_route(2)
    }

    /// Check the packet with existing token accounts. Account creation and
    /// other bank-dependent requirements are checked during RPC preparation.
    pub fn validate_swap_packet(&self) -> Result<()> {
        self.validate_swap_packet_with_price(0)
    }

    pub fn validate_swap_packet_with_price(&self, micro_lamports: u64) -> Result<()> {
        let legs = self.validated_legs()?;
        let accounts = route_accounts(&legs)?;
        let mut instructions =
            SwapBudget::new(micro_lamports, needs_route_compute_budget(&legs), legs.len())?.prefix();
        for index in 0..legs.len() {
            if let Some(instruction) = route_swap_instruction(&legs, &accounts, index)? {
                instructions.push(instruction);
            }
        }
        if instructions.len() > MAX_INSTRUCTIONS {
            return Err(err("PREPARATION_TRANSACTION_TOO_LARGE"));
        }
        let message = compile_message_many(
            &self.context.caller,
            &self.snapshot.block.hash,
            &instructions,
        )?;
        unsigned_packet(&message).map(drop)
    }

    /// The instruction amount and threshold for each leg, in execution order.
    pub fn instruction_amount_limits(&self) -> Result<Vec<(u64, u64)>> {
        self.amount_limits_for_paths(&self.paths()?)
    }

    fn amount_limits_for_paths(
        &self,
        paths: &[std::ops::Range<usize>],
    ) -> Result<Vec<(u64, u64)>> {
        let invalid = || err("PREPARATION_SOLANA_ROUTE_MISMATCH");
        if self.quoted_input == 0
            || self.quoted_output == 0
            || (self.exact_out && self.limit < self.quoted_input)
            || (!self.exact_out && self.limit > self.quoted_output)
        {
            return Err(invalid());
        }
        let mut cumulative_in = 0u64;
        let mut cumulative_out = 0u64;
        let mut terms = Vec::with_capacity(self.legs.len());
        for range in paths {
            let path = &self.legs[range.clone()];
            let prior_in = cumulative_in;
            let prior_out = cumulative_out;
            cumulative_in = cumulative_in.checked_add(path[0].input).ok_or_else(invalid)?;
            cumulative_out = cumulative_out
                .checked_add(path.last().ok_or_else(invalid)?.output)
                .ok_or_else(invalid)?;
            if cumulative_in > self.quoted_input || cumulative_out > self.quoted_output {
                return Err(invalid());
            }
            let path_limit = if self.exact_out {
                share(self.limit, prior_in, cumulative_in, self.quoted_input)
            } else {
                share(self.limit, prior_out, cumulative_out, self.quoted_output)
            };
            terms.extend(path.iter().enumerate().map(|(index, leg)| {
                if self.exact_out {
                    (
                        leg.output,
                        if index == 0 { path_limit } else { leg.input },
                    )
                } else {
                    (
                        leg.input,
                        if index + 1 == path.len() { path_limit } else { leg.output },
                    )
                }
            }));
        }
        if cumulative_in != self.quoted_input || cumulative_out != self.quoted_output {
            return Err(invalid());
        }
        Ok(terms)
    }

    fn validate_route(&self, min_legs: usize) -> Result<Vec<AtomicLeg>> {
        let invalid = || err("PREPARATION_SOLANA_ROUTE_MISMATCH");
        let ctx = &self.context;
        if !(min_legs..=MAX_INSTRUCTIONS).contains(&self.legs.len())
            || self
                .legs
                .iter()
                .any(|leg| solana_atomic_swap_program(&leg.pool.protocol).is_none())
        {
            return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
        }
        if self.plan_hash.len() != 64
            || !self
                .plan_hash
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || ctx.chain_key != self.snapshot.block.chain_key
        {
            return Err(invalid());
        }
        let paths = self.paths()?;
        let terms = self.amount_limits_for_paths(&paths)?;
        if self
            .orca_two_hop_starts
            .windows(2)
            .any(|starts| starts[1].saturating_sub(starts[0]) < 2)
            || self.orca_two_hop_starts.iter().any(|&start| {
                !paths
                    .iter()
                    .any(|path| path.contains(&start) && start + 1 < path.end)
            })
        {
            return Err(invalid());
        }
        let mut pools = BTreeMap::new();
        for leg in &self.legs {
            let bank_slot = leg
                .pool
                .raydium_cpmm
                .as_ref()
                .map(|state| state.bank_slot)
                .or_else(|| {
                    leg.pool
                        .orca_whirlpool
                        .as_ref()
                        .map(|state| state.bank_slot)
                })
                .or_else(|| leg.pool.raydium_clmm.as_ref().map(|state| state.bank_slot))
                .ok_or_else(invalid)?;
            if leg.pool.chain_key != ctx.chain_key
                || bank_slot != self.snapshot.block.number_or_slot
                || pools
                    .insert(leg.pool.pool_id.as_str(), leg.pool.clone())
                    .is_some_and(|pool| pool != leg.pool)
            {
                return Err(invalid());
            }
        }
        if !xone_domain::unavailable_pool_reasons(pools.values())?.is_empty() {
            return Err(invalid());
        }
        let mut legs = Vec::with_capacity(self.legs.len());
        for range in paths {
            let path_start = range.start;
            let path = &self.legs[range];
            let input = path[0].input;
            let mut seen = BTreeSet::from([ctx.sell_token.as_str()]);
            let mut previous = ctx.sell_token.as_str();
            let mut previous_output = input;
            let mut native_second = None;
            for (i, leg) in path.iter().enumerate() {
                let pool = pools.get(leg.pool.pool_id.as_str()).ok_or_else(invalid)?;
                let (sell, buy) = if leg.zero_for_one {
                    (&leg.pool.token0, &leg.pool.token1)
                } else {
                    (&leg.pool.token1, &leg.pool.token0)
                };
                let last = i + 1 == path.len();
                if !seen.insert(buy)
                    || previous != sell
                    || previous_output != leg.input
                    || leg.input == 0
                    || leg.output == 0
                    || (last && buy != &ctx.buy_token)
                {
                    return Err(invalid());
                }
                let mut orca_two_hop = None;
                let next = if let Some(second) = native_second.take() {
                    orca_two_hop = Some(OrcaTwoHopLeg::Second);
                    second
                } else if self
                    .orca_two_hop_starts
                    .binary_search(&(path_start + i))
                    .is_ok()
                {
                    let second = path.get(i + 1).ok_or_else(invalid)?;
                    let second_pool = pools
                        .get(second.pool.pool_id.as_str())
                        .ok_or_else(invalid)?;
                    let pair = ((pool, leg.zero_for_one), (second_pool, second.zero_for_one));
                    let swap = if self.exact_out {
                        orca_two_hop::quote_exact_out(
                            pair.0,
                            pair.1,
                            &Amount(second.output.into()),
                        )?
                    } else {
                        orca_two_hop::quote_exact_in(pair.0, pair.1, &Amount(leg.input.into()))?
                    };
                    if swap.first.consumed_in != Amount(leg.input.into())
                        || leg.output != swap.intermediate_gross
                        || second.input != swap.intermediate_gross
                        || swap.second.amount_out != Amount(second.output.into())
                    {
                        return Err(invalid());
                    }
                    orca_two_hop = Some(OrcaTwoHopLeg::First);
                    native_second = Some(swap.second.next_pool);
                    swap.first.next_pool
                } else if self.exact_out {
                    let swap = quote_exact_out(pool, &Amount(leg.output.into()), leg.zero_for_one)?;
                    if swap.amount_in != Amount(leg.input.into())
                        || swap.amount_out != Amount(leg.output.into())
                    {
                        return Err(invalid());
                    }
                    swap.next_pool
                } else {
                    let swap = quote_exact_in(pool, &Amount(leg.input.into()), leg.zero_for_one)?;
                    if swap.consumed_in != Amount(leg.input.into())
                        || swap.amount_out != Amount(leg.output.into())
                    {
                        return Err(invalid());
                    }
                    swap.next_pool
                };
                let (amount, limit) = terms[path_start + i];
                let orca_tick = pool
                    .orca_whirlpool
                    .as_ref()
                    .map(|state| state.tick_current_index);
                let rayclmm = pool
                    .raydium_clmm
                    .as_ref()
                    .map(|state| -> Result<_> {
                        Ok(RayclmmWindow {
                            tick_before: state.tick_current,
                            arrays: rayclmm::swap_arrays(state, leg.zero_for_one)?,
                        })
                    })
                    .transpose()?;
                let (input_transfer_fee, output_transfer_fee) =
                    match (&pool.orca_whirlpool, &next.orca_whirlpool) {
                        (Some(before), Some(after)) if before.token_2022.is_some() => {
                            let vault_delta = if leg.zero_for_one {
                                (
                                    after.raw_vault0.checked_sub(before.raw_vault0),
                                    before.raw_vault1.checked_sub(after.raw_vault1),
                                )
                            } else {
                                (
                                    after.raw_vault1.checked_sub(before.raw_vault1),
                                    before.raw_vault0.checked_sub(after.raw_vault0),
                                )
                            };
                            (
                                leg.input
                                    .checked_sub(vault_delta.0.ok_or_else(invalid)?)
                                    .ok_or_else(invalid)?,
                                vault_delta
                                    .1
                                    .ok_or_else(invalid)?
                                    .checked_sub(leg.output)
                                    .ok_or_else(invalid)?,
                            )
                        }
                        _ => (0, 0),
                    };
                let cpmm_observation_digest = raydium::observation_digest(&next)?;
                pools.insert(leg.pool.pool_id.as_str(), next);
                let mut context = ctx.clone();
                context.sell_token.clone_from(sell);
                context.buy_token.clone_from(buy);
                if !last {
                    context.recipient.clone_from(&ctx.caller);
                }
                legs.push(AtomicLeg {
                    orca_tick,
                    rayclmm,
                    input_transfer_fee,
                    output_transfer_fee,
                    orca_two_hop,
                    cpmm_observation_digest,
                    quote: SolanaQuote {
                        context,
                        pool: leg.pool.clone(),
                        plan_hash: self.plan_hash.clone(),
                        quote_view_id: self.quote_view_id.clone(),
                        snapshot: self.snapshot.clone(),
                        zero: leg.zero_for_one,
                        exact: self.exact_out,
                        amount,
                        limit,
                        expected_input: leg.input,
                        expected_output: leg.output,
                    },
                });
                previous = buy;
                previous_output = leg.output;
            }
        }
        Ok(legs)
    }
}

fn needs_route_compute_budget(legs: &[AtomicLeg]) -> bool {
    legs.iter()
        .any(|leg| leg.orca_tick.is_some() || leg.rayclmm.is_some())
}

/// Cumulative proportional limits assign the integer remainder exactly once.
fn share(limit: u64, before: u64, after: u64, total: u64) -> u64 {
    let boundary = |n| u128::from(limit) * u128::from(n) / u128::from(total);
    (boundary(after) - boundary(before)) as u64
}

fn route_accounts(legs: &[AtomicLeg]) -> Result<Vec<LegAccounts>> {
    legs.iter()
        .enumerate()
        .map(|(index, leg)| {
            let mut request = SolanaRequest::default();
            match leg.orca_two_hop {
                Some(OrcaTwoHopLeg::First) => {
                    let second = &legs.get(index + 1).ok_or_else(bad)?.quote;
                    request.destination_token_account = Some(orca::swap_vaults(second)?.0.into());
                }
                Some(OrcaTwoHopLeg::Second) => {
                    request.source_token_account = Some(orca::swap_vaults(&leg.quote)?.0.into());
                }
                None => {}
            }
            LegAccounts::resolve(leg, &request)
        })
        .collect()
}

fn route_swap_instruction(
    legs: &[AtomicLeg],
    accounts: &[LegAccounts],
    index: usize,
) -> Result<Option<Instruction>> {
    let step = &legs[index];
    let account = &accounts[index];
    match step.orca_two_hop {
        Some(OrcaTwoHopLeg::First) => {
            let second = legs.get(index + 1).ok_or_else(bad)?;
            let second_account = accounts.get(index + 1).ok_or_else(bad)?;
            Ok(Some(orca::two_hop_instruction(
                (
                    &step.quote,
                    account.addresses(),
                    step.orca_tick.ok_or_else(bad)?,
                ),
                (
                    &second.quote,
                    second_account.addresses(),
                    second.orca_tick.ok_or_else(bad)?,
                ),
            )?))
        }
        Some(OrcaTwoHopLeg::Second) => Ok(None),
        None => account.swap(step).map(Some),
    }
}

#[derive(serde::Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
struct HistoricalTokenAccount<'a> {
    mint: &'a str,
    owner: &'a str,
    token_program: &'a str,
    #[serde(serialize_with = "serialize_lamports")]
    initial: u64,
    #[serde(serialize_with = "serialize_lamports")]
    final_amount: u64,
}

#[derive(Default)]
struct HistoricalVaultDelta {
    balance: i128,
    withheld: u128,
}

/// Compile the ordinary swap instructions for test-funded accounts in a sealed Bank.
/// The recipe carries no live readiness, recent blockhash lease or fee attestation.
pub fn archived_swap_plan(route: &SolanaRouteQuote) -> Result<Value> {
    let legs = route.validate_route(1)?;
    let accounts = route_accounts(&legs)?;
    let token_input = &accounts.first().ok_or_else(bad)?.addresses().source;
    let token_output = &accounts.last().ok_or_else(bad)?.addresses().destination;
    let mut wallets = BTreeMap::new();
    let mut wallet_withheld = BTreeMap::<_, u128>::new();
    let mut vaults = BTreeMap::<_, HistoricalVaultDelta>::new();
    let mut instructions = Vec::new();
    let mut pools = BTreeSet::new();
    let mut leg_rows = Vec::with_capacity(legs.len());
    let mut add_wallet = |address, owner, mint, program| {
        let row = HistoricalTokenAccount {
            owner,
            mint,
            token_program: program,
            initial: if address == token_input {
                route.quoted_input
            } else {
                0
            },
            final_amount: if address == token_output {
                route.quoted_output
            } else {
                0
            },
        };
        if wallets
            .get(address)
            .is_some_and(|existing| existing != &row)
        {
            return Err(bad());
        }
        wallets.insert(address, row);
        Ok(())
    };
    if needs_route_compute_budget(&legs) {
        instructions.push(orca::compute_instruction());
    }
    for (index, (step, account)) in legs.iter().zip(&accounts).enumerate() {
        let leg = &step.quote;
        let addr = account.addresses();
        let starts_path = index == 0 || route.path_ends.contains(&index);
        let ends_path = route.path_ends.contains(&(index + 1));
        if (starts_path && addr.source != *token_input)
            || (!starts_path && addr.source != accounts[index - 1].addresses().destination)
            || (ends_path && addr.destination != *token_output)
        {
            return Err(bad());
        }
        if step.orca_two_hop != Some(OrcaTwoHopLeg::Second) {
            add_wallet(
                &addr.source,
                &leg.context.caller,
                &leg.context.sell_token,
                addr.source_program,
            )?;
        }
        if step.orca_two_hop != Some(OrcaTwoHopLeg::First) {
            add_wallet(
                &addr.destination,
                &leg.context.recipient,
                &leg.context.buy_token,
                addr.destination_program,
            )?;
            if step.output_transfer_fee > 0 {
                *wallet_withheld.entry(&addr.destination).or_default() +=
                    u128::from(step.output_transfer_fee);
            }
        }
        let (a, b) = if let Some(state) = &leg.pool.raydium_cpmm {
            (&state.vault0, &state.vault1)
        } else if let Some(state) = &leg.pool.raydium_clmm {
            (&state.vault0, &state.vault1)
        } else if let Some(state) = &leg.pool.orca_whirlpool {
            (&state.vault0, &state.vault1)
        } else {
            return Err(bad());
        };
        let (input_vault, output_vault) = if leg.zero { (a, b) } else { (b, a) };
        let input = vaults.entry(input_vault).or_default();
        input.balance += i128::from(leg.expected_input) - i128::from(step.input_transfer_fee);
        input.withheld += u128::from(step.input_transfer_fee);
        vaults.entry(output_vault).or_default().balance -=
            i128::from(leg.expected_output) + i128::from(step.output_transfer_fee);
        if let Some(instruction) = route_swap_instruction(&legs, &accounts, index)? {
            instructions.push(instruction);
        }
        pools.insert(&leg.pool.pool_id);
        leg_rows.push(json!({"poolId":leg.pool.pool_id, "input":leg.expected_input.to_string(),
            "output":leg.expected_output.to_string(), "inputTransferFee":step.input_transfer_fee.to_string(),
            "outputTransferFee":step.output_transfer_fee.to_string(), "orcaTwoHop":step.orca_two_hop}));
    }
    if instructions.len() > MAX_INSTRUCTIONS || token_input == token_output {
        return Err(err("PREPARATION_TRANSACTION_TOO_LARGE"));
    }
    let message = compile_message_many(
        &route.context.caller,
        &route.snapshot.block.hash,
        &instructions,
    )?;
    let wire = unsigned_packet(&message)?;
    let vaults: BTreeMap<_, _> = vaults
        .into_iter()
        .map(|(key, delta)| {
            (
                key,
                json!({
                    "balance":delta.balance.to_string(), "withheld":delta.withheld.to_string()
                }),
            )
        })
        .collect();
    let wallet_withheld: BTreeMap<_, _> = wallet_withheld
        .into_iter()
        .map(|(key, value)| (key, value.to_string()))
        .collect();
    Ok(
        json!({"evidenceOnly":true, "inputAmount":route.quoted_input.to_string(),
        "outputAmount":route.quoted_output.to_string(), "sourceTokenAccount":token_input,
        "destinationTokenAccount":token_output, "walletAccounts":wallets, "walletWithheld":wallet_withheld, "vaultDeltas":vaults,
        "pathEnds":route.path_ends, "legs":leg_rows, "poolIds":pools, "instructions":instructions,
        "unsignedTransaction":STANDARD.encode(wire)}),
    )
}

pub(super) async fn resolve(
    rpc: &Rpc,
    route: &SolanaRouteQuote,
    legs: &[AtomicLeg],
    budget: SwapBudget,
) -> Result<Value> {
    let ctx = &route.context;
    let slot = route.snapshot.block.number_or_slot;
    let accounts = route_accounts(legs)?;
    let funding_accounts = [
        SYSTEM.to_owned(),
        ASSOCIATED.to_owned(),
        m::pda(&[&m::pubkey(ASSOCIATED)?], LOADER)?,
    ];
    let uses_two_hop = !route.orca_two_hop_starts.is_empty();
    let swap_accounts = accounts
        .iter()
        .flat_map(|leg| leg.ids().iter().cloned())
        .chain(uses_two_hop.then(|| MEMO.into()))
        .chain(budget.priced().then(|| orca::COMPUTE_BUDGET.into()))
        .collect::<BTreeSet<_>>();
    let ids = swap_accounts
        .iter()
        .cloned()
        .chain(funding_accounts.iter().cloned())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    if ids.len() > 100 {
        return Err(err("PREPARATION_TRANSACTION_TOO_LARGE"));
    }
    let response = rpc.capture_accounts(&ids, slot).await?;
    require_quote_slot(response["context"]["slot"].as_u64(), slot)?;
    let values = response["value"]
        .as_array()
        .filter(|values| values.len() == ids.len())
        .ok_or_else(bad)?;
    let bank = ids
        .iter()
        .zip(values)
        .map(|(key, value)| Ok((key.clone(), account(value)?)))
        .collect::<Result<BTreeMap<_, _>>>()?;
    budget.check_program(&bank)?;
    if uses_two_hop {
        if get(&bank, MEMO)?.owner != IMMUTABLE {
            return Err(err("PREPARATION_PROGRAM_CHANGED"));
        }
        code(&bank, MEMO, MEMO_CODE, slot, None)?;
    }
    let source = &accounts.first().ok_or_else(bad)?.addresses().source;
    let destination = &accounts.last().ok_or_else(bad)?.addresses().destination;
    let source_program = accounts.first().ok_or_else(bad)?.addresses().source_program;
    let destination_program = accounts
        .last()
        .ok_or_else(bad)?
        .addresses()
        .destination_program;
    let required = if route.exact_out {
        route.limit
    } else {
        route.quoted_input
    };
    let mut instructions = Vec::with_capacity(legs.len());
    let mut rows = Vec::with_capacity(legs.len());
    let mut checked_pools = BTreeSet::new();
    let mut cpmm_observations = BTreeMap::new();
    let mut creations = RouteAtaFunding::default();
    let mut destination_transfer_fee = 0u64;
    let mut withheld_by_address = BTreeMap::new();
    let needs_compute_budget = needs_route_compute_budget(legs);
    for (i, (step, acc)) in legs.iter().zip(&accounts).enumerate() {
        let leg = &step.quote;
        let addresses = acc.addresses();
        let native_input = step.orca_two_hop == Some(OrcaTwoHopLeg::Second);
        let native_output = step.orca_two_hop == Some(OrcaTwoHopLeg::First);
        if checked_pools.insert(&leg.pool.pool_id) {
            acc.verify_bank(step, &bank, slot)?;
        }
        if let LegAccounts::Cpmm(cpmm) = acc {
            if let Some(digest) = &step.cpmm_observation_digest {
                // A split may revisit the same pool. Commit the final replay state for its PDA.
                cpmm_observations.insert(
                    &cpmm.observation,
                    raydium::observation_witness(&bank, &cpmm.observation, digest)?,
                );
            }
        }
        let balance = route_token_balance(
            &bank,
            &addresses.source,
            &leg.context.sell_token,
            if native_input {
                &leg.pool.pool_id
            } else {
                &ctx.caller
            },
            addresses.source_program,
        )?;
        let balance = match balance {
            Some(balance) => balance,
            None if native_input => return Err(bad()),
            None => match creations.by_address.get(&addresses.source) {
                Some(entry)
                    if entry.owner == ctx.caller
                        && entry.mint == leg.context.sell_token
                        && entry.token_program == addresses.source_program =>
                {
                    entry.initial
                }
                _ => return Ok(blocked("SOURCE_ACCOUNT_MISSING")),
            },
        };
        let destination_balance = match route_token_balance(
            &bank,
            &addresses.destination,
            &leg.context.buy_token,
            if native_output {
                &legs.get(i + 1).ok_or_else(bad)?.quote.pool.pool_id
            } else {
                &leg.context.recipient
            },
            addresses.destination_program,
        )? {
            Some(balance) => balance,
            None if native_output => return Err(bad()),
            None => creations.add(
                &bank,
                &addresses.destination,
                &leg.context.recipient,
                &leg.context.buy_token,
                addresses.destination_program,
                slot,
            )?,
        };
        if i == 0 && balance < required {
            return Ok(blocked("INSUFFICIENT_TOKEN_BALANCE"));
        }
        let starts_path = i == 0 || route.path_ends.contains(&i);
        let ends_path = route.path_ends.contains(&(i + 1));
        if (starts_path
            && (&addresses.source != source || addresses.source_program != source_program))
            || (!starts_path
                && (accounts[i - 1].addresses().destination != addresses.source
                    || accounts[i - 1].addresses().destination_program != addresses.source_program))
            || (ends_path
                && (&addresses.destination != destination
                    || addresses.destination_program != destination_program))
        {
            return Err(err("PREPARATION_SOLANA_ROUTE_MISMATCH"));
        }
        if !native_output {
            destination_balance
                .checked_add(if ends_path {
                    route.quoted_output
                } else {
                    leg.expected_output
                })
                .ok_or_else(bad)?;
        }
        if addresses.destination_program == TOKEN22 && !native_output {
            let accumulated = withheld_by_address.entry(&addresses.destination).or_insert(
                bank.get(&addresses.destination)
                    .and_then(Option::as_ref)
                    .filter(|account| !empty_system(account))
                    .map(withheld)
                    .transpose()?
                    .unwrap_or(0),
            );
            *accumulated = accumulated
                .checked_add(step.output_transfer_fee)
                .ok_or_else(bad)?;
        }
        if ends_path {
            destination_transfer_fee = destination_transfer_fee
                .checked_add(step.output_transfer_fee)
                .ok_or_else(bad)?;
        }
        if let Some(instruction) = route_swap_instruction(legs, &accounts, i)? {
            instructions.push(instruction);
        }
        rows.push(json!({"poolId":leg.pool.pool_id,"protocol":leg.pool.protocol,"orcaTickBefore":step.orca_tick,"rayclmmWindow":step.rayclmm,"orcaTwoHop":step.orca_two_hop,
            "sellToken":leg.context.sell_token,"buyToken":leg.context.buy_token,
            "sourceTokenProgram":addresses.source_program,"destinationTokenProgram":addresses.destination_program,
            "sourceTokenAccount":addresses.source,"destinationTokenAccount":addresses.destination,
            "sourceInitialTokenBalance":balance.to_string(),"destinationInitialTokenBalance":destination_balance.to_string(),
            "inputTransferFee":step.input_transfer_fee.to_string(),"outputTransferFee":step.output_transfer_fee.to_string(),
            "input":leg.expected_input.to_string(),"output":leg.expected_output.to_string(),"amount":leg.amount.to_string(),"limit":leg.limit.to_string()}));
    }
    let payer = get(&bank, &ctx.caller)?;
    if payer.owner != SYSTEM || payer.executable || !payer.data.is_empty() {
        return Err(bad());
    }
    let compute = budget.prefix();
    if instructions.len() + creations.by_address.len() + compute.len()
        > MAX_INSTRUCTIONS
    {
        return Err(err("PREPARATION_TRANSACTION_TOO_LARGE"));
    }
    let mut prefix = compute
        .into_iter()
        .chain(creations.by_address.iter().map(|(address, entry)| {
            create_ata(
                &ctx.caller,
                address,
                &entry.owner,
                &entry.mint,
                entry.token_program,
            )
        }))
        .collect::<Vec<_>>();
    prefix.append(&mut instructions);
    let recent = rpc.latest_blockhash(slot).await?;
    require_quote_slot(Some(recent.observed_slot), slot)?;
    if recent.hash != route.snapshot.block.hash {
        return Err(err("PREPARATION_BLOCK_CONFLICT"));
    }
    let message = compile_message_many(&ctx.caller, &recent.hash, &prefix)?;
    let wire = unsigned_packet(&message)?;
    let (fee, fee_slot) = rpc.message_fee(&message, &recent).await?;
    require_quote_slot(Some(fee_slot), slot)?;
    if payer.lamports < fee {
        return Ok(blocked("INSUFFICIENT_FEE_BALANCE"));
    }
    let funding = fee.checked_add(creations.rent).ok_or_else(bad)?;
    if payer.lamports < funding {
        return Ok(blocked("INSUFFICIENT_RENT_BALANCE"));
    }
    if creations.by_address.is_empty() {
        let mut capture = rpc
            .capture
            .accounts
            .lock()
            .map_err(|_| err("PREPARATION_CAPTURE_LOCK"))?;
        let snapshot = capture.as_mut().ok_or_else(bad)?;
        for key in &funding_accounts {
            if !swap_accounts.contains(key) {
                snapshot.accounts.remove(key);
            }
        }
    }
    let ata_creations = creations.by_address.values().collect::<Vec<_>>();
    let mut result = json!({
        "operation": SOLANA_CLASSIC_ATOMIC_ROUTE,"routeLegs":rows,"routePathEnds":route.path_ends,"exactOut":route.exact_out,
        "quoteViewId":route.quote_view_id,"snapshotRef":route.snapshot,"planHash":route.plan_hash,"ready":true,"blockers":[],
        "observedSlot":slot,"blockhashObservedSlot":recent.observed_slot,"recentBlockhash":recent.hash,"lastValidBlockHeight":recent.last_valid_block_height,
        "instructions":prefix,"messageBase64":STANDARD.encode(&message),"unsignedTransaction":STANDARD.encode(wire),
        "requiredSigners":[ctx.caller],"simulationRequired":true,"signed":false,"submitted":false,
    });
    let mut settlement = json!({
        "sourceTokenAccount":source,"destinationTokenAccount":destination,"sourceTokenProgram":source_program,"destinationTokenProgram":destination_program,
        "requiredInput":required.to_string(),"quotedInput":route.quoted_input.to_string(),"quotedOutput":route.quoted_output.to_string(),"allocationLimit":route.limit.to_string(),
        "payerLamports":payer.lamports.to_string(),"rentLamports":creations.rent.to_string(),"rentRefundLamports":"0","wrapLamports":"0",
        "feeLamports":fee.to_string(),"totalFundingLamports":funding.to_string(),"expectedPayerLamportDelta":(-i128::from(funding)).to_string(),
        "expectedResidualWsol":if ctx.sell_token == xone_domain::pump_amm::WSOL {
            (token(get(&bank, source)?, &ctx.sell_token, &ctx.caller, TOKEN)? - route.quoted_input).to_string()
        } else { "0".into() },
        "expectedDestinationInitialTokenBalance":rows.last().ok_or_else(bad)?["destinationInitialTokenBalance"],
        "expectedDestinationTransferFee":destination_transfer_fee.to_string(),"accountCreation":creations.by_address.contains_key(destination),"sourceAccountCreation":false,
        "refundWrappedSource":false,"unwrapDestinationSol":false,"settlementAsset":ctx.buy_token,
    });
    result
        .as_object_mut()
        .ok_or_else(bad)?
        .append(settlement.as_object_mut().ok_or_else(bad)?);
    result["routeAtaCreations"] = json!(ata_creations);
    if !cpmm_observations.is_empty() {
        result["expectedCpmmObservationAccounts"] =
            Value::Array(cpmm_observations.into_values().collect());
    }
    if needs_compute_budget {
        result["computeUnitLimit"] = orca::COMPUTE_LIMIT.into();
    }
    Ok(result)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RouteAta {
    address: String,
    owner: String,
    mint: String,
    token_program: &'static str,
    #[serde(serialize_with = "serialize_lamports")]
    prefunded_lamports: u64,
    #[serde(serialize_with = "serialize_lamports")]
    rent_lamports: u64,
    #[serde(serialize_with = "serialize_lamports")]
    #[serde(rename = "initialTokenAmount")]
    initial: u64,
}

fn serialize_lamports<S: serde::Serializer>(
    value: &u64,
    s: S,
) -> std::result::Result<S::Ok, S::Error> {
    s.collect_str(value)
}

#[derive(Default)]
struct RouteAtaFunding {
    by_address: BTreeMap<String, RouteAta>,
    minimum: BTreeMap<&'static str, u64>,
    rent: u64,
}

impl RouteAtaFunding {
    fn add(
        &mut self,
        bank: &BTreeMap<String, Option<Account>>,
        address: &str,
        owner: &str,
        mint: &str,
        token_program: &'static str,
        slot: u64,
    ) -> Result<u64> {
        if let Some(existing) = self.by_address.get(address) {
            if existing.owner != owner
                || existing.mint != mint
                || existing.token_program != token_program
            {
                return Err(bad());
            }
            return Ok(existing.initial);
        }
        let minimum = match self.minimum.get(token_program) {
            Some(&minimum) => minimum,
            None => {
                code(bank, ASSOCIATED, ASSOCIATED_CODE, slot, None)?;
                let system = get(bank, SYSTEM)?;
                if !system.executable
                    || system.owner != "NativeLoader1111111111111111111111111111111"
                {
                    return Err(bad());
                }
                let size = match token_program {
                    TOKEN => 165,
                    TOKEN22 => 182,
                    _ => return Err(bad()),
                };
                let minimum = ata_rent(get(bank, RENT)?, size)?;
                self.minimum.insert(token_program, minimum);
                minimum
            }
        };
        if address != ata(owner, mint, token_program)? {
            return Err(bad());
        }
        let prefunded_lamports = match bank.get(address).and_then(Option::as_ref) {
            Some(a) if empty_system(a) => a.lamports,
            None => 0,
            _ => return Err(bad()),
        };
        let rent_lamports = minimum.saturating_sub(prefunded_lamports);
        let initial = if mint == xone_domain::pump_amm::WSOL {
            prefunded_lamports.saturating_sub(minimum)
        } else {
            0
        };
        self.rent = self.rent.checked_add(rent_lamports).ok_or_else(bad)?;
        self.by_address.insert(
            address.into(),
            RouteAta {
                address: address.into(),
                owner: owner.into(),
                mint: mint.into(),
                token_program,
                prefunded_lamports,
                rent_lamports,
                initial,
            },
        );
        Ok(initial)
    }
}

fn ata_rent(account: &Account, size: u64) -> Result<u64> {
    if account.owner != SYSVAR
        || account.executable
        || account.data.len() != 17
        || account.data[16] > 100
    {
        return Err(bad());
    }
    let bytes = &account.data;
    let threshold = f64::from_le_bytes(bytes[8..16].try_into().map_err(|_| bad())?);
    let base = (128u64 + size)
        .checked_mul(m::u64_at(bytes, 0))
        .ok_or_else(bad)?;
    let minimum = (base as f64) * threshold;
    if !minimum.is_finite() || minimum < 1.0 || minimum >= u64::MAX as f64 {
        return Err(bad());
    }
    Ok(minimum as u64)
}

fn route_token_balance(
    bank: &BTreeMap<String, Option<Account>>,
    id: &str,
    mint: &str,
    owner: &str,
    token_program: &str,
) -> Result<Option<u64>> {
    match bank.get(id).and_then(Option::as_ref) {
        None => Ok(None),
        Some(account)
            if account.owner == SYSTEM && !account.executable && account.data.is_empty() =>
        {
            Ok(None)
        }
        Some(account) => token(account, mint, owner, token_program).map(Some),
    }
}

fn blocked(reason: &str) -> Value {
    json!({"ready":false,"blockers":[reason],"signed":false,"submitted":false,"unsignedTransaction":Value::Null})
}

fn require_quote_slot(observed: Option<u64>, slot: u64) -> Result<()> {
    match observed {
        Some(height) if height == slot => Ok(()),
        Some(height) if height > slot => Err(err("SOLANA_CANDIDATE_FEE_BANK_MOVED")),
        Some(_) => Err(err("PREPARATION_STALE_RPC")),
        None => Err(bad()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xone_domain::raydium as cpmm;
    use xone_protocol_math::raydium as math;

    fn route(exact_out: bool) -> SolanaRouteQuote {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../test/contracts/raydium-execution-bank.json"
        ))
        .unwrap();
        let bank = &fixture["cases"][0];
        let first: Pool = serde_json::from_value(bank["pool"].clone()).unwrap();
        let mut second = first.clone();
        second.pool_id = m::pda(&[b"route-second-pool"], cpmm::PROGRAM_ID).unwrap();
        let destination_mint = m::pda(&[b"route-final-mint"], cpmm::PROGRAM_ID).unwrap();
        let second_zero = m::pubkey(&first.token1).unwrap() < m::pubkey(&destination_mint).unwrap();
        (second.token0, second.token1) = if second_zero {
            (first.token1.clone(), destination_mint.clone())
        } else {
            (destination_mint.clone(), first.token1.clone())
        };
        let data = &mut *second;
        let second_state = data.raydium_cpmm.as_mut().unwrap();
        // The intermediate mint is token1 on the first leg. Its decimals
        // follow the mint when the second pool's canonical order flips.
        if second_zero {
            std::mem::swap(
                &mut second_state.mint0_decimals,
                &mut second_state.mint1_decimals,
            );
        }
        let pool_key = m::pubkey(&data.pool_id).unwrap();
        let vault = |mint: &str| {
            m::pda(
                &[b"pool_vault", &pool_key, &m::pubkey(mint).unwrap()],
                cpmm::PROGRAM_ID,
            )
            .unwrap()
        };
        second_state.vault0 = vault(&data.token0);
        second_state.vault1 = vault(&data.token1);
        let slot = second_state.bank_slot;
        let number = |a: Amount| u64::try_from(a.0).unwrap();
        let to_amount = |n: u64| Amount(n.into());
        let (input, middle, output) = if exact_out {
            let output = 10_000;
            let middle = number(
                math::quote_exact_out(&second, &to_amount(output), second_zero)
                    .unwrap()
                    .amount_in,
            );
            let input = number(
                math::quote_exact_out(&first, &to_amount(middle), true)
                    .unwrap()
                    .amount_in,
            );
            (input, middle, output)
        } else {
            let input = 10_000_000;
            let middle = number(
                math::quote_exact_in(&first, &to_amount(input), true)
                    .unwrap()
                    .amount_out,
            );
            let output = number(
                math::quote_exact_in(&second, &to_amount(middle), second_zero)
                    .unwrap()
                    .amount_out,
            );
            (input, middle, output)
        };
        let mut snapshot: xone_domain::Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        snapshot.reference.block.number_or_slot = slot;
        snapshot
            .reference
            .block
            .chain_key
            .clone_from(&first.chain_key);
        snapshot.reference.block.hash = bank["blockhash"].as_str().unwrap().into();
        SolanaRouteQuote {
            context: Context {
                chain_key: first.chain_key.clone(),
                caller: bank["caller"].as_str().unwrap().into(),
                recipient: bank["recipient"].as_str().unwrap().into(),
                sell_token: first.token0.clone(),
                buy_token: destination_mint,
                slippage_bps: 50,
                deadline_ms: u64::MAX,
            },
            plan_hash: "1".repeat(64),
            quote_view_id: "cpmm-route-test".into(),
            snapshot: snapshot.reference,
            exact_out,
            limit: if exact_out { input + 1 } else { output - 1 },
            quoted_input: input,
            quoted_output: output,
            legs: vec![
                SolanaRouteLeg {
                    pool: first,
                    zero_for_one: true,
                    input,
                    output: middle,
                },
                SolanaRouteLeg {
                    pool: second,
                    zero_for_one: second_zero,
                    input: middle,
                    output,
                },
            ],
            path_ends: vec![2],
            orca_two_hop_starts: Vec::new(),
        }
    }

    #[test]
    fn minimum_swap_packet_rejects_a_split_that_fits_the_instruction_count_only() {
        for exact_out in [false, true] {
            let mut quote = route(exact_out);
            let leg = quote.legs.remove(0);
            quote.context.buy_token.clone_from(&leg.pool.token1);
            let make_leg = |index: usize| {
                let mut pool = leg.pool.clone();
                pool.pool_id =
                    m::pda(&[b"packet-test", &index.to_le_bytes()], cpmm::PROGRAM_ID).unwrap();
                let pool_key = m::pubkey(&pool.pool_id).unwrap();
                let vault = |mint| {
                    m::pda(
                        &[b"pool_vault", &pool_key, &m::pubkey(mint).unwrap()],
                        cpmm::PROGRAM_ID,
                    )
                    .unwrap()
                };
                let data = &mut *pool;
                let state = data.raydium_cpmm.as_mut().unwrap();
                state.vault0 = vault(&data.token0);
                state.vault1 = vault(&data.token1);
                SolanaRouteLeg {
                    pool,
                    zero_for_one: leg.zero_for_one,
                    input: leg.input,
                    output: leg.output,
                }
            };
            for count in [2, MAX_INSTRUCTIONS] {
                quote.legs = (0..count).map(make_leg).collect();
                quote.path_ends = (1..=count).collect();
                quote.quoted_input = leg.input * count as u64;
                quote.quoted_output = leg.output * count as u64;
                quote.limit = if exact_out {
                    quote.quoted_input
                } else {
                    quote.quoted_output
                };
                if count == 2 {
                    quote.validate_swap_packet().unwrap();
                } else {
                    assert_eq!(
                        quote.validate_swap_packet().unwrap_err().0,
                        "PREPARATION_TRANSACTION_TOO_LARGE",
                    );
                }
            }
        }
    }

    #[test]
    fn route_message_binds_ordered_amounts_and_intermediate_ata_for_both_directions() {
        for exact_out in [false, true] {
            let mut route = route(exact_out);
            let legs = route.validated_legs().unwrap();
            let request = SolanaRequest::default();
            let first = LegAccounts::resolve(&legs[0], &request).unwrap();
            let second = LegAccounts::resolve(&legs[1], &request).unwrap();
            assert_eq!(first.addresses().destination, second.addresses().source);
            let first_ix = first.swap(&legs[0]).unwrap();
            let second_ix = second.swap(&legs[1]).unwrap();
            let first_data = STANDARD.decode(&first_ix.data_base64).unwrap();
            let second_data = STANDARD.decode(&second_ix.data_base64).unwrap();
            let intermediate = route.legs[0].output.to_le_bytes();
            assert_eq!(&first_data[16..], &intermediate);
            assert_eq!(&second_data[8..16], &intermediate);
            let wire = compile_message_many(
                &route.context.caller,
                &route.snapshot.block.hash,
                &[first_ix, second_ix],
            )
            .and_then(|message| unsigned_packet(&message))
            .unwrap();
            assert!(wire.len() <= 1232);

            route.legs[1].input += 1;
            assert_eq!(
                route.validated_legs().unwrap_err().0,
                "PREPARATION_SOLANA_ROUTE_MISMATCH"
            );
            route.legs[1].input -= 1;
            route.legs[1].pool.raydium_cpmm.as_mut().unwrap().bank_slot += 1;
            assert_eq!(
                route.validated_legs().unwrap_err().0,
                "PREPARATION_SOLANA_ROUTE_MISMATCH"
            );
        }
        assert!(require_quote_slot(Some(42), 42).is_ok());
        assert_eq!(
            require_quote_slot(Some(43), 42).unwrap_err().0,
            "SOLANA_CANDIDATE_FEE_BANK_MOVED"
        );
    }

    #[test]
    fn native_orca_pair_commits_one_instruction_and_only_wallet_endpoints() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../test/contracts/orca-execution-bank.json"
        ))
        .unwrap();
        let first: Pool = serde_json::from_value(fixture["cases"][0]["pool"].clone()).unwrap();
        let mut second = first.clone();
        let new_key = |n| m::key(&[n; 32], 0);
        // This mint keeps the fixture's Whirlpool bump at 255.
        second.token0 = new_key(2);
        let data = &mut *second;
        let state = data.orca_whirlpool.as_mut().unwrap();
        let program = xone_domain::orca::PROGRAM_ID;
        data.pool_id = m::pda(
            &[
                b"whirlpool",
                &m::pubkey(&state.whirlpools_config).unwrap(),
                &m::pubkey(&data.token0).unwrap(),
                &m::pubkey(&data.token1).unwrap(),
                &(state.fee_tier_index as u16).to_le_bytes(),
            ],
            program,
        )
        .unwrap();
        let pool_key = m::pubkey(&data.pool_id).unwrap();
        let slot = state.bank_slot;
        state.vault0 = new_key(11);
        state.vault1 = new_key(12);
        state.oracle = m::pda(&[b"oracle", &pool_key], program).unwrap();
        for (i, reward) in state.reward_infos.iter_mut().enumerate() {
            if reward.initialized() {
                reward.vault = new_key(14 + u8::try_from(i).unwrap());
            }
        }
        for array in &mut state.tick_arrays {
            array.address = m::pda(
                &[
                    b"tick_array",
                    &pool_key,
                    array.start_tick_index.to_string().as_bytes(),
                ],
                program,
            )
            .unwrap();
        }
        for exact_out in [false, true] {
            let amount = Amount(100_000u64.into());
            let pair = if exact_out {
                orca_two_hop::quote_exact_out((&first, true), (&second, false), &amount).unwrap()
            } else {
                orca_two_hop::quote_exact_in((&first, true), (&second, false), &amount).unwrap()
            };
            let mut route = route(exact_out);
            route.snapshot.block.number_or_slot = slot;
            route.context.sell_token.clone_from(&first.token0);
            route.context.buy_token.clone_from(&second.token0);
            route.quoted_input = u64::try_from(&pair.first.consumed_in.0).unwrap();
            route.quoted_output = u64::try_from(&pair.second.amount_out.0).unwrap();
            route.limit = if exact_out {
                route.quoted_input + 1
            } else {
                route.quoted_output - 1
            };
            route.legs = vec![
                SolanaRouteLeg {
                    pool: first.clone(),
                    zero_for_one: true,
                    input: route.quoted_input,
                    output: pair.intermediate_gross,
                },
                SolanaRouteLeg {
                    pool: second.clone(),
                    zero_for_one: false,
                    input: pair.intermediate_gross,
                    output: route.quoted_output,
                },
            ];
            route.orca_two_hop_starts = vec![0];
            let legs = route.validated_legs().unwrap();
            let accounts = route_accounts(&legs).unwrap();
            let first = &legs[0];
            let second = &legs[1];
            let instruction = orca::two_hop_instruction(
                (
                    &first.quote,
                    accounts[0].addresses(),
                    first.orca_tick.unwrap(),
                ),
                (
                    &second.quote,
                    accounts[1].addresses(),
                    second.orca_tick.unwrap(),
                ),
            )
            .unwrap();
            let data = STANDARD.decode(&instruction.data_base64).unwrap();
            assert_eq!(&data[..8], &Sha256::digest(b"global:two_hop_swap_v2")[..8]);
            assert_eq!(&data[8..16], &100_000u64.to_le_bytes());
            assert_eq!(&data[16..24], &route.limit.to_le_bytes());
            assert_eq!(&data[24..27], &[u8::from(!exact_out), 1, 0]);
            let vault = orca::swap_vaults(&second.quote).unwrap().0;
            assert_eq!(accounts[0].addresses().destination, vault);
            assert_eq!(accounts[1].addresses().source, vault);
            let unused = ata(&route.context.caller, &first.quote.context.buy_token, TOKEN).unwrap();
            assert!(accounts.iter().all(|leg| !leg.ids().contains(&unused)));
            assert!(instruction
                .accounts
                .iter()
                .all(|meta| meta.pubkey != unused));
            assert!(compile_message_many(
                &route.context.caller,
                &route.snapshot.block.hash,
                &[orca::compute_instruction(), instruction]
            )
            .and_then(|message| unsigned_packet(&message))
            .is_ok());
            let archived = archived_swap_plan(&route).unwrap();
            assert_eq!(archived["instructions"].as_array().unwrap().len(), 2);
            assert_eq!(archived["walletAccounts"].as_object().unwrap().len(), 2);
            assert!(archived["walletAccounts"].get(&unused).is_none());
            assert!(archived["vaultDeltas"].get(vault).is_some());

            route.legs[0].output += 1;
            assert_eq!(
                route.validated_legs().unwrap_err().0,
                "PREPARATION_SOLANA_ROUTE_MISMATCH"
            );
        }
    }

    #[test]
    fn split_paths_replay_shared_pool_and_preserve_the_aggregate_limit() {
        let amount = |n: u64| Amount(n.into());
        let atoms = |n: Amount| u64::try_from(n.0).unwrap();
        for exact_out in [false, true] {
            let mut route = route(exact_out);
            for leg in &mut route.legs {
                let state = leg.pool.raydium_cpmm.as_mut().unwrap();
                state.observation = Some(cpmm::RaydiumCPMMObservationState {
                    initialized: false,
                    index: 0,
                    last_update_timestamp: 0,
                    entries: vec![
                        cpmm::RaydiumCPMMObservation {
                            block_timestamp: 0,
                            cumulative_token_0_price_x32: Amount::zero(),
                            cumulative_token_1_price_x32: Amount::zero(),
                        };
                        cpmm::CPMM_OBSERVATION_COUNT
                    ],
                });
            }
            let first = &route.legs[0];
            let last = &route.legs[1];
            let mut other = last.pool.clone();
            other.pool_id = m::pda(&[b"route-third-pool"], cpmm::PROGRAM_ID).unwrap();
            let pool_key = m::pubkey(&other.pool_id).unwrap();
            let vault = |mint: &str| {
                m::pda(
                    &[b"pool_vault", &pool_key, &m::pubkey(mint).unwrap()],
                    cpmm::PROGRAM_ID,
                )
                .unwrap()
            };
            let data = &mut *other;
            let state = data.raydium_cpmm.as_mut().unwrap();
            state.vault0 = vault(&data.token0);
            state.vault1 = vault(&data.token1);

            let (input, middle, output, stale) = if exact_out {
                let next =
                    math::quote_exact_out(&first.pool, &amount(first.output), first.zero_for_one)
                        .unwrap()
                        .next_pool;
                let output = 1_000_000;
                let middle = atoms(
                    math::quote_exact_out(&other, &amount(output), last.zero_for_one)
                        .unwrap()
                        .amount_in,
                );
                let input = atoms(
                    math::quote_exact_out(&next, &amount(middle), first.zero_for_one)
                        .unwrap()
                        .amount_in,
                );
                let stale = atoms(
                    math::quote_exact_out(&first.pool, &amount(middle), first.zero_for_one)
                        .unwrap()
                        .amount_in,
                );
                (input, middle, output, stale)
            } else {
                let next =
                    math::quote_exact_in(&first.pool, &amount(first.input), first.zero_for_one)
                        .unwrap()
                        .next_pool;
                let input = 10_000_000;
                let middle = atoms(
                    math::quote_exact_in(&next, &amount(input), first.zero_for_one)
                        .unwrap()
                        .amount_out,
                );
                let output = atoms(
                    math::quote_exact_in(&other, &amount(middle), last.zero_for_one)
                        .unwrap()
                        .amount_out,
                );
                let stale = atoms(
                    math::quote_exact_in(&first.pool, &amount(input), first.zero_for_one)
                        .unwrap()
                        .amount_out,
                );
                (input, middle, output, stale)
            };
            assert_ne!(stale, if exact_out { input } else { middle });
            let shared_pool = first.pool.clone();
            let shared_direction = first.zero_for_one;
            let last_direction = last.zero_for_one;
            route.legs.extend([
                SolanaRouteLeg {
                    pool: shared_pool,
                    zero_for_one: shared_direction,
                    input,
                    output: middle,
                },
                SolanaRouteLeg {
                    pool: other,
                    zero_for_one: last_direction,
                    input: middle,
                    output,
                },
            ]);
            route.path_ends = vec![2, 4];
            route.quoted_input += input;
            route.quoted_output += output;
            route.limit = if exact_out {
                route.quoted_input + 11
            } else {
                route.quoted_output - 11
            };
            let legs = route.validated_legs().unwrap();
            let limits = if exact_out {
                [legs[0].quote.limit, legs[2].quote.limit]
            } else {
                [legs[1].quote.limit, legs[3].quote.limit]
            };
            assert_eq!(limits.iter().sum::<u64>(), route.limit);
            assert_eq!(legs[0].quote.pool, legs[2].quote.pool);
            assert!(legs[2].cpmm_observation_digest.is_some());
            assert_eq!(
                legs[2].cpmm_observation_digest,
                legs[0].cpmm_observation_digest
            );
            assert_ne!(
                legs[2].cpmm_observation_digest,
                raydium::observation_digest(&legs[2].quote.pool).unwrap()
            );
            let request = SolanaRequest::default();
            let instructions = legs
                .iter()
                .map(|leg| {
                    LegAccounts::resolve(leg, &request).and_then(|accounts| accounts.swap(leg))
                })
                .collect::<Result<Vec<_>>>()
                .unwrap();
            assert!(compile_message_many(
                &route.context.caller,
                &route.snapshot.block.hash,
                &instructions
            )
            .and_then(|message| unsigned_packet(&message))
            .is_ok());
            let archived = archived_swap_plan(&route).unwrap();
            assert_eq!(archived["pathEnds"], json!([2, 4]));
            assert_eq!(archived["walletAccounts"].as_object().unwrap().len(), 3);
            let shared = route.legs[0].pool.raydium_cpmm.as_ref().unwrap();
            let source_vault = if shared_direction {
                &shared.vault0
            } else {
                &shared.vault1
            };
            assert_eq!(
                archived["vaultDeltas"][source_vault]["balance"],
                route.quoted_input.to_string()
            );
            let intermediate = ata(
                &route.context.caller,
                &legs[0].quote.context.buy_token,
                TOKEN,
            )
            .unwrap();
            assert_eq!(archived["walletAccounts"][intermediate]["finalAmount"], "0");
            if exact_out {
                route.legs[2].input = stale;
                route.quoted_input = route.legs[0].input + stale;
            } else {
                route.legs[2].output = stale;
            }
            assert_eq!(
                route.validated_legs().unwrap_err().0,
                "PREPARATION_SOLANA_ROUTE_MISMATCH"
            );
        }
    }

    #[test]
    fn funded_exact_out_concentrated_cpmm_paths_build_atomic_messages_in_both_directions() {
        for (fixture, program) in [
            (
                include_str!("../../../test/contracts/orca-execution-bank.json"),
                xone_domain::orca::PROGRAM_ID,
            ),
            (
                include_str!("../../../test/contracts/rayclmm-execution-bank.json"),
                xone_domain::raydium_clmm::PROGRAM_ID,
            ),
        ] {
            let fixture: Value = serde_json::from_str(fixture).unwrap();
            let pool = serde_json::from_value(fixture["cases"][0]["pool"].clone()).unwrap();
            check_funded_exact_out_cpmm_path(pool, program);
        }
    }

    fn check_funded_exact_out_cpmm_path(concentrated: Pool, concentrated_program: &str) {
        use xone_optimizer::exact_out::{evaluate_allocation, ExactOutProposal};
        use xone_routing::{Edge, Funds};
        let initial = route(false);
        // Reuse the route's existing intermediate-to-end pool, including
        // its mint ordering, decimals and the vault PDAs bound to that pair.
        let mut cpmm = initial.legs[1].pool.clone();
        let (slot, epoch, time) = if let Some(state) = &concentrated.orca_whirlpool {
            (state.bank_slot, state.bank_epoch, state.bank_unix_timestamp)
        } else {
            let state = concentrated.raydium_clmm.as_ref().unwrap();
            (state.bank_slot, state.bank_epoch, state.bank_unix_timestamp)
        };
        let end = initial.context.buy_token.clone();
        let cpmm_dir = m::pubkey(&end).unwrap() < m::pubkey(&concentrated.token1).unwrap();
        let (source, intermediate) = if cpmm_dir {
            (&cpmm.token0, &cpmm.token1)
        } else {
            (&cpmm.token1, &cpmm.token0)
        };
        assert_eq!(source, &end);
        assert_eq!(intermediate, &concentrated.token1);
        let cp_state = cpmm.raydium_cpmm.as_mut().unwrap();
        cp_state.bank_slot = slot;
        cp_state.bank_epoch = epoch;
        cp_state.bank_unix_timestamp = time;
        assert_eq!(cpmm.chain_key, concentrated.chain_key);
        let edge = |pool: &Pool, zero: bool| Edge {
            orca_two_hop: false,
            pool_id: pool.pool_id.clone(),
            protocol: pool.protocol.clone(),
            zero_for_one: zero,
            from_token: None,
            to: if zero {
                pool.token1.clone()
            } else {
                pool.token0.clone()
            },
        };
        let mut snapshot = initial.snapshot;
        snapshot.block.number_or_slot = slot;
        for reverse in [false, true] {
            let (sell, buy, edges) = if reverse {
                (
                    concentrated.token0.clone(),
                    end.clone(),
                    vec![edge(&concentrated, true), edge(&cpmm, !cpmm_dir)],
                )
            } else {
                (
                    end.clone(),
                    concentrated.token0.clone(),
                    vec![edge(&cpmm, cpmm_dir), edge(&concentrated, false)],
                )
            };
            let mut context = initial.context.clone();
            context.sell_token = sell;
            context.buy_token = buy;
            let target = Amount(10_000u64.into());
            let allocation = evaluate_allocation(
                &[cpmm.clone(), concentrated.clone()],
                &[ExactOutProposal {
                    edges,
                    amount_out: target.clone(),
                }],
                &target,
                &Amount(100_000_000u64.into()),
                Funds {
                    sender: &context.caller,
                    recipient: &context.recipient,
                },
            )
            .unwrap();
            assert!(allocation.routes[0].factory.is_empty());
            let plan = xone_execution_plan::exact_out::build(
                &context,
                &allocation,
                &snapshot,
                "test-policy",
            )
            .unwrap();
            let path = &plan.allocation.routes[0];
            let number = |amount: &Amount| u64::try_from(&amount.0).unwrap();
            let quote = SolanaRouteQuote {
                context,
                snapshot: snapshot.clone(),
                plan_hash: plan.plan_hash,
                quote_view_id: "mixed-solana".into(),
                exact_out: true,
                limit: number(&plan.max_sell_amount),
                quoted_input: number(&plan.allocation.required_input),
                quoted_output: number(&target),
                path_ends: vec![2],
                orca_two_hop_starts: Vec::new(),
                legs: path
                    .edges
                    .iter()
                    .zip(path.amounts.windows(2))
                    .map(|(edge, amounts)| SolanaRouteLeg {
                        pool: if edge.pool_id == cpmm.pool_id {
                            cpmm.clone()
                        } else {
                            concentrated.clone()
                        },
                        zero_for_one: edge.zero_for_one,
                        input: number(&amounts[0]),
                        output: number(&amounts[1]),
                    })
                    .collect(),
            };
            let legs = quote.validated_legs().unwrap();
            let request = SolanaRequest::default();
            let instructions = std::iter::once(orca::compute_instruction())
                .chain(legs.iter().map(|leg| {
                    LegAccounts::resolve(leg, &request)
                        .unwrap()
                        .swap(leg)
                        .unwrap()
                }))
                .collect::<Vec<_>>();
            let programs = instructions
                .iter()
                .map(|ix| ix.program_id.as_str())
                .collect::<Vec<_>>();
            assert_eq!(
                programs,
                if reverse {
                    vec![orca::COMPUTE_BUDGET, concentrated_program, cpmm::PROGRAM_ID]
                } else {
                    vec![orca::COMPUTE_BUDGET, cpmm::PROGRAM_ID, concentrated_program]
                }
            );
            if let Some(state) = &concentrated.raydium_clmm {
                let index = if reverse { 0 } else { 1 };
                let window = legs[index].rayclmm.as_ref().unwrap();
                assert_eq!(window.tick_before, state.tick_current);
                assert_eq!(window.arrays, rayclmm::swap_arrays(state, reverse).unwrap());
                let instruction = &instructions[index + 1];
                let data = STANDARD.decode(&instruction.data_base64).unwrap();
                assert_eq!(&data[24..40], &[0; 16]);
                assert_eq!(data[40], 0);
            }
            assert!(compile_message_many(
                &quote.context.caller,
                &snapshot.block.hash,
                &instructions
            )
            .and_then(|message| unsigned_packet(&message))
            .is_ok());
            let mut conflicting = allocation;
            conflicting.routes[0].factory = concentrated_program.into();
            assert!(xone_execution_plan::exact_out::build(
                &quote.context,
                &conflicting,
                &snapshot,
                "test-policy"
            )
            .is_err());
        }
    }

    #[test]
    fn route_ata_deposits_use_captured_rent_and_prefunding_once() {
        let mut rent_data = 3480u64.to_le_bytes().to_vec();
        rent_data.extend(2.0f64.to_le_bytes());
        rent_data.push(50);
        let rent_account = Account {
            owner: SYSVAR.into(),
            data: rent_data,
            lamports: 1,
            executable: false,
        };
        let minimum = ata_rent(&rent_account, 165).unwrap();
        let fee_account_minimum = ata_rent(&rent_account, 182).unwrap();
        assert_eq!(minimum, 2_039_280);
        assert_eq!(fee_account_minimum, 2_157_600);
        let route = route(false);
        let mint = &route.legs[0].pool.token1;
        let owner = &route.context.caller;
        let address = ata(owner, mint, TOKEN).unwrap();
        let prefunded = Account {
            owner: SYSTEM.into(),
            data: Vec::new(),
            lamports: 42,
            executable: false,
        };
        let bank = BTreeMap::from([(address.clone(), Some(prefunded))]);
        let mut funding = RouteAtaFunding {
            minimum: BTreeMap::from([(TOKEN, minimum), (TOKEN22, fee_account_minimum)]),
            ..RouteAtaFunding::default()
        };
        assert_eq!(
            funding
                .add(&bank, &address, owner, mint, TOKEN, 10)
                .unwrap(),
            0
        );
        assert_eq!(
            funding
                .add(&bank, &address, owner, mint, TOKEN, 10)
                .unwrap(),
            0
        );
        assert_eq!(funding.by_address.len(), 1);
        assert_eq!(funding.rent, minimum - 42);
        let native = xone_domain::pump_amm::WSOL;
        let wsol_address = ata(owner, native, TOKEN).unwrap();
        let bank = BTreeMap::from([(
            wsol_address.clone(),
            Some(Account {
                owner: SYSTEM.into(),
                data: Vec::new(),
                lamports: minimum + 19,
                executable: false,
            }),
        )]);
        assert_eq!(
            funding
                .add(&bank, &wsol_address, owner, native, TOKEN, 10)
                .unwrap(),
            19
        );
        assert_eq!(funding.rent, minimum - 42);
        let fee_address = ata(owner, mint, TOKEN22).unwrap();
        assert_eq!(
            funding
                .add(&bank, &fee_address, owner, mint, TOKEN22, 10)
                .unwrap(),
            0
        );
        assert_eq!(funding.rent, minimum - 42 + fee_account_minimum);
    }

    #[test]
    fn rpc_settlement_accounts_for_both_route_ata_deposits_and_intermediate_tokens() {
        let route = route(false);
        let context = &route.context;
        let intermediate = &route.legs[0].pool.token1;
        let source = ata(&context.caller, &context.sell_token, TOKEN).unwrap();
        let transit = ata(&context.caller, intermediate, TOKEN).unwrap();
        let destination = ata(&context.recipient, &context.buy_token, TOKEN).unwrap();
        let fee = 5_000u64;
        let minimum = 2_039_280u64;
        let prefund = 42u64;
        let total_rent = minimum * 2 - prefund;
        let payer = 99_000_000u64;
        let mut prepared = json!({"operation": SOLANA_CLASSIC_ATOMIC_ROUTE,"routePathEnds":[2],
            "routeLegs":[{"destinationTokenAccount":transit,"buyToken":intermediate,
                "destinationTokenProgram":TOKEN,"destinationInitialTokenBalance":"0"},
                {"destinationTokenAccount":destination,"buyToken":context.buy_token}],
            "routeAtaCreations":[{"address":transit},{"address":destination}],
            "sourceTokenAccount":source,"destinationTokenAccount":destination,
            "sourceTokenProgram":TOKEN,"destinationTokenProgram":TOKEN,"accountCreation":true,
            "feeLamports":fee.to_string(),"rentLamports":total_rent.to_string(),
            "rentRefundLamports":"0","wrapLamports":"0","quotedInput":route.quoted_input.to_string(),
            "quotedOutput":route.quoted_output.to_string(),"expectedPayerLamportDelta":(-i128::from(fee + total_rent)).to_string()});
        let system = |lamports| json!({"owner":SYSTEM,"lamports":lamports,"executable":false,"data":["","base64"]});
        let token = |mint: &str, owner: &str, atoms: u64| {
            let mut bytes = vec![0; 165];
            bytes[..32].copy_from_slice(&m::pubkey(mint).unwrap());
            bytes[32..64].copy_from_slice(&m::pubkey(owner).unwrap());
            bytes[64..72].copy_from_slice(&atoms.to_le_bytes());
            bytes[108] = 1;
            let mut lamports = minimum;
            if mint == xone_domain::pump_amm::WSOL {
                bytes[109] = 1;
                bytes[113..121].copy_from_slice(&minimum.to_le_bytes());
                lamports += atoms;
            }
            json!({"owner":TOKEN,"lamports":lamports,"executable":false,"data":[STANDARD.encode(bytes),"base64"]})
        };
        let before = [
            token(&context.sell_token, &context.caller, route.quoted_input),
            Value::Null,
            system(payer),
            system(prefund),
        ];
        let mut after = [
            token(&context.sell_token, &context.caller, 0),
            token(&context.buy_token, &context.recipient, route.quoted_output),
            system(payer - fee - total_rent),
            token(intermediate, &context.caller, 0),
        ];
        assert_eq!(
            verify_simulated_settlement(context, &prepared, &before, &after, fee).unwrap(),
            (route.quoted_input, route.quoted_output)
        );
        // A pre-existing transit balance may be nonzero, but changing both
        // sides by the same amount cannot bypass the original commitment.
        let mut existing = prepared.clone();
        existing["routeAtaCreations"] = json!([{"address":destination}]);
        existing["rentLamports"] = minimum.to_string().into();
        existing["expectedPayerLamportDelta"] = (-i128::from(fee + minimum)).to_string().into();
        let mut opening = before.clone();
        let mut ending = after.clone();
        opening[3] = token(intermediate, &context.caller, 7);
        ending[3] = opening[3].clone();
        ending[2] = system(payer - fee - minimum);
        let check =
            |p: &Value, a: &[Value; 4]| verify_simulated_settlement(context, p, &opening, a, fee);
        assert!(check(&existing, &ending).is_err());
        existing["routeLegs"][0]["destinationInitialTokenBalance"] = "7".into();
        check(&existing, &ending).unwrap();
        ending[3]["lamports"] = (minimum + 1).into();
        assert!(check(&existing, &ending).is_err());
        ending[3] = opening[3].clone();
        let mut raw = STANDARD
            .decode(ending[3]["data"][0].as_str().unwrap())
            .unwrap();
        raw[76] ^= 1;
        ending[3]["data"][0] = STANDARD.encode(raw).into();
        assert!(check(&existing, &ending).is_err());
        after[3] = token(intermediate, &context.caller, 1);
        assert_eq!(
            verify_simulated_settlement(context, &prepared, &before, &after, fee)
                .unwrap_err()
                .0,
            "PREPARATION_SIMULATION_AMOUNT_MISMATCH"
        );
        after[3] = token(intermediate, &context.caller, 0);
        after[3]["lamports"] = (minimum + 1).into();
        assert_eq!(
            verify_simulated_settlement(context, &prepared, &before, &after, fee)
                .unwrap_err()
                .0,
            "PREPARATION_RENT_CHANGED"
        );
        // A fee-bearing transit account has zero spendable credit even when
        // the incoming transfer leaves withheld tokens on the account.
        let transit_mint = intermediate;
        let fee_transit = ata(&context.caller, transit_mint, TOKEN22).unwrap();
        prepared["routeLegs"][0] = json!({"destinationTokenAccount":fee_transit,
            "buyToken":transit_mint,"destinationTokenProgram":TOKEN22,"outputTransferFee":"13",
            "destinationInitialTokenBalance":"0"});
        prepared["routeAtaCreations"][0]["address"] = fee_transit.into();
        let fee_rent = 2_157_600u64;
        let total_rent = total_rent - minimum + fee_rent;
        prepared["rentLamports"] = total_rent.to_string().into();
        prepared["expectedPayerLamportDelta"] = (-i128::from(fee + total_rent)).to_string().into();
        after[2] = system(payer - fee - total_rent);
        after[3] = token(transit_mint, &context.caller, 0);
        after[3]["owner"] = TOKEN22.into();
        after[3]["lamports"] = fee_rent.into();
        let mut data = STANDARD
            .decode(after[3]["data"][0].as_str().unwrap())
            .unwrap();
        data.extend([2, 7, 0, 0, 0, 2, 0, 8, 0]);
        data.extend(13u64.to_le_bytes());
        after[3]["data"][0] = STANDARD.encode(&data).into();
        assert_eq!(
            verify_simulated_settlement(context, &prepared, &before, &after, fee).unwrap(),
            (route.quoted_input, route.quoted_output)
        );
        data[174] = 12;
        after[3]["data"][0] = STANDARD.encode(&data).into();
        assert_eq!(
            verify_simulated_settlement(context, &prepared, &before, &after, fee)
                .unwrap_err()
                .0,
            "PREPARATION_SIMULATION_FEE_MISMATCH"
        );
    }
}
