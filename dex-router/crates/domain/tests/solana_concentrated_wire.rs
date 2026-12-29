//! five_family_wire.rs and orca_adaptive*.rs cover fixed OnlineSnapshots.
//! Here the independent oracle is for individual state messages, including
//! wire-valid combinations that are not admitted by a particular Pool profile.
use xone_domain::{
    orca::{self, OrcaRewardInfo, OrcaTick, OrcaTickArray, OrcaWhirlpoolState},
    orca_adaptive_state::OrcaAdaptiveState,
    orca_math,
    orca_token_2022::{OrcaToken2022Asset, OrcaToken2022State},
    rayclmm_math,
    raydium::{self, RaydiumCPMMObservation, RaydiumCPMMObservationState, RaydiumCPMMState},
    raydium_clmm::{
        self, RaydiumCLMMArray, RaydiumCLMMBitmapExtension, RaydiumCLMMDynamicFee,
        RaydiumCLMMLimitOrders, RaydiumCLMMObservation, RaydiumCLMMRewardInfo, RaydiumCLMMState,
        RaydiumCLMMTick,
    },
    spl_token_2022,
};
mod wire_support;
use num_bigint::BigUint;
use prost::Message;
use std::collections::BTreeSet;
use wire_support::*;
use xone_domain::{wire, Amount};

// state.proto:4. Read the integer directly, independent of Amount::to_be_bytes.
#[derive(Default)]
struct Bytes(Vec<u8>);
impl Bytes {
    fn uint(&mut self, n: u32, x: impl Into<u64>) {
        let v = x.into();
        if v != 0 {
            self.0.extend(field_varint(n, v));
        }
    }
    fn sint(&mut self, n: u32, x: i32) {
        if x != 0 {
            self.0.extend(field_sint32(n, x));
        }
    }
    fn bytes(&mut self, n: u32, x: &[u8]) {
        if !x.is_empty() {
            self.0.extend(field_bytes(n, x));
        }
    }
    fn text(&mut self, n: u32, x: &str) {
        self.bytes(n, x.as_bytes());
    }
    fn hex(&mut self, n: u32, x: &str) {
        self.bytes(n, &hex_bytes(x.strip_prefix("0x").unwrap_or(x)));
    }
    fn amount(&mut self, n: u32, x: &Amount) {
        let raw = x.0.to_bytes_be();
        let mut padded = [0; 32];
        padded[32 - raw.len()..].copy_from_slice(&raw);
        self.0.extend(field_message(n, &field_bytes(1, &padded)));
    }
    fn message(&mut self, n: u32, write: impl FnOnce(&mut Bytes)) {
        let mut child = Bytes::default();
        write(&mut child);
        self.0.extend(field_message(n, &child.0));
    }
}

fn encode<T>(value: &T, write: fn(&mut Bytes, &T)) -> Vec<u8> {
    let mut out = Bytes::default();
    write(&mut out, value);
    out.0
}

fn check_bytes(seed: u64, actual: Vec<u8>, expected: &[u8]) {
    let offset = actual
        .iter()
        .zip(expected)
        .position(|(a, b)| a != b)
        .unwrap_or(actual.len().min(expected.len()));
    assert!(
        actual == expected,
        "encode seed {seed} byte {offset}: got {:?}, expected {:?}",
        actual.get(offset),
        expected.get(offset)
    );
}

// Prost is only used at the two production boundaries.
macro_rules! check {
    ($seed:expr,$state:ident,$write:ident,$domain:ident,$wire:ident) => {{
        let expected = encode(&$state, $write);
        let actual = $state
            .to_proto()
            .unwrap_or_else(|e| panic!("encode seed {}: {e:?}", $seed));
        check_bytes($seed, actual.encode_to_vec(), &expected);
        let decoded = $domain::from_proto(wire::$wire::decode(expected.as_slice()).unwrap())
            .unwrap_or_else(|e| panic!("decode seed {}: {e:?}", $seed));
        assert_eq!(decoded, $state, "decode seed {}", $seed);
    }};
}

// Each rejection changes one copy of the independently decoded message.
macro_rules! reject {
    ($domain:ident,$source:expr,$p:ident,$change:expr,$code:literal) => {{
        let mut $p = $source.clone();
        $change;
        assert_eq!(
            $domain::from_proto($p).unwrap_err().0,
            $code,
            "{}",
            stringify!($change)
        );
    }};
}

// state.proto:70-115.
fn cpmm(o: &mut Bytes, s: &RaydiumCPMMState) {
    o.text(1, &s.program_id);
    o.text(2, &s.programdata);
    o.hex(3, &s.program_code_sha256);
    o.uint(4, s.deployed_slot);
    o.hex(5, &s.token_program_code_sha256);
    o.text(6, &s.authority);
    o.uint(7, s.authority_bump);
    o.text(8, &s.amm_config);
    o.text(9, &s.vault0);
    o.text(10, &s.vault1);
    o.uint(11, s.raw_vault0);
    o.uint(12, s.raw_vault1);
    o.uint(13, s.protocol_fee_rate);
    o.uint(14, s.fund_fee_rate);
    o.uint(15, s.creator_fee_rate);
    o.uint(16, s.creator_fee_share_rate);
    o.uint(17, s.creator_fee_on);
    o.uint(18, s.creator_fee_enabled);
    o.uint(19, s.protocol_fees0);
    o.uint(20, s.protocol_fees1);
    o.uint(21, s.fund_fees0);
    o.uint(22, s.fund_fees1);
    o.uint(23, s.creator_fees0);
    o.uint(24, s.creator_fees1);
    o.uint(25, s.bank_slot);
    o.uint(26, s.bank_unix_timestamp);
    o.uint(27, s.bank_epoch);
    o.uint(28, s.open_time);
    o.uint(29, s.recent_epoch);
    o.uint(30, s.mint0_decimals);
    o.uint(31, s.mint1_decimals);
    if let Some(a) = &s.observation {
        o.message(50, |o| {
            o.uint(1, a.initialized);
            o.uint(2, a.index);
            o.uint(3, a.last_update_timestamp);
            for e in &a.entries {
                o.message(4, |o| {
                    o.uint(1, e.block_timestamp);
                    o.amount(2, &e.cumulative_token_0_price_x32);
                    o.amount(3, &e.cumulative_token_1_price_x32);
                });
            }
        });
    }
}

// state.proto:116 and 172 share the same first six fields.
fn tick(
    o: &mut Bytes,
    index: i32,
    gross: &Amount,
    net: &str,
    fee0: &Amount,
    fee1: &Amount,
    rewards: &[Amount],
) {
    o.sint(1, index);
    o.amount(2, gross);
    o.bytes(3, &net.parse::<i128>().unwrap().to_be_bytes());
    o.amount(4, fee0);
    o.amount(5, fee1);
    for growth in rewards {
        o.amount(20, growth);
    }
}

// state.proto:175,210. Proto3 repeated fixed64 is packed little-endian.
fn packed(o: &mut Bytes, n: u32, words: &[u64]) {
    let bytes: Vec<_> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    o.bytes(n, &bytes);
}

// state.proto:166-223,378-382.
fn clmm(o: &mut Bytes, s: &RaydiumCLMMState) {
    o.text(1, &s.program_id);
    o.text(2, &s.programdata);
    o.hex(3, &s.program_code_sha256);
    o.uint(4, s.deployed_slot);
    o.hex(5, &s.token_program_code_sha256);
    o.text(6, &s.amm_config);
    o.uint(7, s.pool_bump);
    o.text(8, &s.observation);
    o.text(9, &s.vault0);
    o.text(10, &s.vault1);
    o.uint(11, s.raw_vault0);
    o.uint(12, s.raw_vault1);
    o.uint(13, s.mint0_decimals);
    o.uint(14, s.mint1_decimals);
    o.uint(15, s.bank_slot);
    o.uint(16, s.bank_unix_timestamp);
    o.uint(17, s.bank_epoch);
    o.uint(18, s.trade_fee_rate);
    o.uint(19, s.protocol_fee_rate);
    o.uint(20, s.fund_fee_rate);
    o.uint(21, s.tick_spacing);
    o.amount(22, &s.sqrt_price_x64);
    o.sint(23, s.tick_current);
    o.amount(24, &s.liquidity);
    o.amount(25, &s.fee_growth_global0);
    o.amount(26, &s.fee_growth_global1);
    o.uint(27, s.protocol_fees0);
    o.uint(28, s.protocol_fees1);
    o.uint(29, s.fund_fees0);
    o.uint(30, s.fund_fees1);
    o.uint(31, s.open_time);
    o.uint(32, s.recent_epoch);
    packed(o, 33, &s.bitmap);
    for a in &s.tick_arrays {
        o.message(34, |o| {
            o.text(1, &a.address);
            o.sint(2, a.start_tick_index);
            o.uint(3, a.recent_epoch);
            for t in &a.ticks {
                o.message(4, |o| {
                    tick(
                        o,
                        t.tick,
                        &t.liquidity_gross,
                        &t.liquidity_net,
                        &t.fee_growth_outside0,
                        &t.fee_growth_outside1,
                        &t.reward_growths_outside,
                    );
                    if let Some(l) = &t.limit_orders {
                        o.message(21, |o| {
                            o.uint(1, l.order_phase);
                            o.uint(2, l.orders_amount);
                            o.uint(3, l.part_filled_orders_remaining);
                            o.amount(4, &l.unfilled_ratio_x64);
                        });
                    }
                });
            }
        });
    }
    o.uint(35, s.max_steps);
    o.uint(36, s.observation_initialized);
    o.uint(37, s.observation_index);
    o.uint(38, s.observation_recent_epoch);
    for a in &s.observations {
        o.message(39, |o| {
            o.uint(1, a.block_timestamp);
            if a.tick_cumulative != 0 {
                o.0.extend(field_sint64(2, a.tick_cumulative));
            }
        });
    }
    o.uint(60, s.collect_fee_on);
    if let Some(e) = &s.bitmap_extension {
        o.message(61, |o| {
            o.text(1, &e.address);
            packed(o, 2, &e.positive);
            packed(o, 3, &e.negative);
        });
    }
    o.uint(62, s.seed_index);
    if let Some(d) = &s.dynamic_fee {
        o.message(63, |o| {
            o.uint(1, d.filter_period);
            o.uint(2, d.decay_period);
            o.uint(3, d.reduction_factor);
            o.uint(4, d.dynamic_fee_control);
            o.uint(5, d.max_volatility_accumulator);
            o.sint(6, d.tick_spacing_index_reference);
            o.uint(7, d.volatility_reference);
            o.uint(8, d.volatility_accumulator);
            o.uint(9, d.last_update_timestamp);
        });
    }
    for r in &s.reward_infos {
        o.message(64, |o| {
            o.uint(1, r.reward_state);
            o.uint(2, r.open_time);
            o.uint(3, r.end_time);
            o.uint(4, r.last_update_time);
            o.amount(5, &r.emissions_per_second_x64);
            o.uint(6, r.reward_total_emitted);
            o.uint(7, r.reward_claimed);
            o.text(8, &r.token_mint);
            o.text(9, &r.token_vault);
            o.text(10, &r.authority);
            o.amount(11, &r.reward_growth_global_x64);
        });
    }
}

// state.proto:459-477.
fn adaptive(o: &mut Bytes, a: &OrcaAdaptiveState) {
    o.text(1, &a.whirlpool);
    o.uint(2, a.trade_enable_timestamp);
    o.uint(3, a.filter_period);
    o.uint(4, a.decay_period);
    o.uint(5, a.reduction_factor);
    o.uint(6, a.adaptive_fee_control_factor);
    o.uint(7, a.max_volatility_accumulator);
    o.uint(8, a.tick_group_size);
    o.uint(9, a.major_swap_threshold_ticks);
    o.bytes(10, &a.constants_reserved);
    o.uint(11, a.last_reference_update_timestamp);
    o.uint(12, a.last_major_swap_timestamp);
    o.uint(13, a.volatility_reference);
    o.sint(14, a.tick_group_index_reference);
    o.uint(15, a.volatility_accumulator);
    o.bytes(16, &a.variables_reserved);
    o.bytes(17, &a.reserved);
}

// state.proto:118-128.
fn tokens(o: &mut Bytes, s: &OrcaToken2022State) {
    o.text(1, &s.programdata);
    o.uint(2, s.deployed_slot);
    o.hex(3, &s.program_code_sha256);
    for (n, asset) in [(4, &s.token0), (5, &s.token1)] {
        if let Some(a) = asset {
            o.message(n, |o| {
                o.hex(1, &a.mint_data);
                o.hex(2, &a.vault_data);
            });
        }
    }
}

// state.proto:116-117,129-165,376.
fn whirlpool(o: &mut Bytes, s: &OrcaWhirlpoolState) {
    o.text(1, &s.program_id);
    o.text(2, &s.programdata);
    o.hex(3, &s.program_code_sha256);
    o.uint(4, s.deployed_slot);
    o.hex(5, &s.token_program_code_sha256);
    o.text(6, &s.whirlpools_config);
    o.uint(7, s.whirlpool_bump);
    o.text(8, &s.oracle);
    o.text(9, &s.vault0);
    o.text(10, &s.vault1);
    o.uint(11, s.raw_vault0);
    o.uint(12, s.raw_vault1);
    o.uint(13, s.mint0_decimals);
    o.uint(14, s.mint1_decimals);
    o.uint(15, s.bank_slot);
    o.uint(16, s.bank_unix_timestamp);
    o.uint(17, s.bank_epoch);
    o.uint(18, s.fee_tier_index);
    o.uint(19, s.fee_rate);
    o.uint(20, s.protocol_fee_rate);
    o.amount(21, &s.sqrt_price_x64);
    o.sint(22, s.tick_current_index);
    o.amount(23, &s.liquidity);
    o.uint(24, s.tick_spacing);
    o.uint(25, s.protocol_fee_owed0);
    o.uint(26, s.protocol_fee_owed1);
    o.amount(27, &s.fee_growth_global0);
    o.amount(28, &s.fee_growth_global1);
    o.uint(29, s.reward_last_updated_timestamp);
    for a in &s.tick_arrays {
        o.message(30, |o| {
            o.text(1, &a.address);
            o.sint(2, a.start_tick_index);
            o.text(3, &a.layout);
            o.amount(4, &a.initialized_bitmap);
            for t in &a.ticks {
                o.message(5, |o| {
                    tick(
                        o,
                        t.tick,
                        &t.liquidity_gross,
                        &t.liquidity_net,
                        &t.fee_growth_outside0,
                        &t.fee_growth_outside1,
                        &t.reward_growths_outside,
                    )
                });
            }
        });
    }
    o.uint(31, s.max_steps);
    for r in &s.reward_infos {
        o.message(50, |o| {
            o.text(1, &r.mint);
            o.text(2, &r.vault);
            o.bytes(3, &r.extension);
            o.amount(4, &r.emissions_per_second_x64);
            o.amount(5, &r.growth_global_x64);
        });
    }
    if let Some(a) = &s.adaptive {
        o.message(51, |o| adaptive(o, a));
    }
    if let Some(t) = &s.token_2022 {
        o.message(52, |o| tokens(o, t));
    }
}

// All draws, including retries for distinct values, are local to this seed.
struct Draw {
    rng: SplitMix64,
    amounts: BTreeSet<BigUint>,
    numbers: BTreeSet<u64>,
}
impl Draw {
    fn new(seed: u64) -> Self {
        Self {
            rng: SplitMix64::new(seed.wrapping_mul(0xd6e8_feb8_6659_fd93)),
            amounts: BTreeSet::new(),
            numbers: BTreeSet::new(),
        }
    }
    fn coin(&mut self) -> bool {
        self.rng.next() & 1 == 1
    }
    fn count(&mut self, n: u32) -> u32 {
        (self.rng.next() % u64::from(n)) as u32
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        let width = hi - lo;
        loop {
            let offset = match self.count(24) {
                0 => 0,
                1 => width,
                2..=7 => {
                    let shift = self.count(64);
                    (self.rng.next() >> shift).min(width)
                }
                _ => self
                    .rng
                    .next()
                    .checked_rem(width.wrapping_add(1))
                    .unwrap_or_else(|| self.rng.next()),
            };
            // Tiny ranges (flags, counts, linked indices) can exhaust their domain.
            if width < 256 || self.numbers.insert(lo + offset) {
                return lo + offset;
            }
        }
    }
    fn wide(&mut self) -> u64 {
        self.range(0, u64::MAX)
    }
    fn small(&mut self, limit: u32) -> u32 {
        self.range(0, limit.into()) as u32
    }
    fn amount(&mut self, bytes: usize) -> Amount {
        loop {
            let v = match self.count(16) {
                0 => BigUint::from(0u8),
                1 => BigUint::from_bytes_be(&vec![255; bytes]),
                _ => {
                    let width = 1 + self.count(bytes as u32) as usize;
                    BigUint::from_bytes_be(&self.rng.bytes(width))
                }
            };
            if self.amounts.insert(v.clone()) {
                return Amount(v);
            }
        }
    }
}

impl Draw {
    fn key(&mut self) -> String {
        bs58::encode(self.rng.bytes(32)).into_string()
    }
    fn decimals(&mut self) -> (u32, u32) {
        let a = self.count(256);
        let mut b = self.count(256);
        while b == a {
            b = self.count(256);
        }
        (a, b)
    }
    fn liquidity_pair(&mut self) -> (Amount, String) {
        let net = match self.count(24) {
            0 => i128::MIN,
            1 => i128::MAX,
            2 => 0,
            _ => i128::from_be_bytes(self.rng.bytes(16).try_into().unwrap()) >> self.count(127),
        };
        let gross = self
            .amount(16)
            .0
            .max(BigUint::from(net.unsigned_abs()))
            .max(1u8.into());
        (Amount(gross), net.to_string())
    }
    fn bits(&mut self, span: u32) -> BTreeSet<u32> {
        let n = self.count(6);
        let mut bits = BTreeSet::new();
        while bits.len() < n as usize {
            bits.insert(self.count(span));
        }
        bits
    }
}

// raydium.rs:78-89,204-247. Fixed program/authority, nonnegative net
// reserves, bounded fee rates, ordered bank fields and a 100-entry ring.
fn random_cpmm(seed: u64) -> RaydiumCPMMState {
    let mut r = Draw::new(seed);
    let bank_slot = r.range(1 << 33, u64::MAX);
    let bank_epoch = r.range(1 << 33, u64::MAX);
    let bank_unix_timestamp = r.range(1 << 33, i64::MAX as u64);
    let (mint0_decimals, mint1_decimals) = r.decimals();
    let protocol_fee_rate = r.range(0, 999_000);
    let raw_vault0 = r.range(1 << 33, u64::MAX);
    let raw_vault1 = r.range(1 << 33, u64::MAX);
    RaydiumCPMMState {
        program_id: raydium::PROGRAM_ID.into(),
        programdata: raydium::PROGRAM_DATA.into(),
        program_code_sha256: r.rng.hex(32),
        token_program_code_sha256: r.rng.hex(32),
        deployed_slot: r.range(0, bank_slot),
        authority: "GpMZbSM2GgvTKHJirzeGfMFoaZ8UR2X7F4v8vHTvxFbL".into(),
        authority_bump: 253,
        amm_config: r.key(),
        vault0: r.key(),
        vault1: r.key(),
        raw_vault0,
        raw_vault1,
        protocol_fee_rate,
        fund_fee_rate: r.range(0, 1_000_000 - protocol_fee_rate),
        creator_fee_rate: r.range(0, 1_000_000),
        creator_fee_share_rate: r.range(0, 1_000_000),
        creator_fee_on: r.count(3),
        creator_fee_enabled: r.coin(),
        protocol_fees0: r.range(0, raw_vault0 / 3),
        protocol_fees1: r.range(0, raw_vault1 / 3),
        fund_fees0: r.range(0, raw_vault0 / 3),
        fund_fees1: r.range(0, raw_vault1 / 3),
        creator_fees0: r.range(0, raw_vault0 / 3),
        creator_fees1: r.range(0, raw_vault1 / 3),
        bank_slot,
        bank_epoch,
        bank_unix_timestamp,
        open_time: r.range(0, bank_unix_timestamp),
        recent_epoch: r.range(0, bank_epoch),
        mint0_decimals,
        mint1_decimals,
        observation: r.coin().then(|| RaydiumCPMMObservationState {
            initialized: r.coin(),
            index: r.count(100),
            last_update_timestamp: r.wide(),
            entries: (0..100)
                .map(|_| RaydiumCPMMObservation {
                    block_timestamp: r.wide(),
                    cumulative_token_0_price_x32: r.amount(16),
                    cumulative_token_1_price_x32: r.amount(16),
                })
                .collect(),
        }),
    }
}

// The validators require a contiguous window of 3..=7 arrays, signed
// aligned ticks, and a price in the current tick's interval. Only input
// generation uses tick math. No conversion routine participates in encoding.
fn window(r: &mut Draw, span: i32) -> (i32, i32, i32) {
    let count = 3 + r.count(5) as i32;
    let limit = (443636 / span).min(512);
    let first = r.count((2 * limit - count + 1) as u32) as i32 - limit;
    let current = match r.count(10) {
        0 => first * span,
        1 => (first + count) * span - 1,
        _ => first * span + r.count((count * span) as u32) as i32,
    };
    (first, count, current)
}
fn price(r: &mut Draw, index: i32, math: fn(i32) -> xone_domain::Result<BigUint>) -> Amount {
    let lo = math(index).unwrap();
    let width = math(index + 1).unwrap() - &lo;
    Amount(lo + BigUint::from_bytes_be(&r.rng.bytes(16)) % width)
}

// raydium_clmm.rs:208-411. 16 base words, 112 words per extension
// side, 100 observations, and either 0 or 3 matching reward columns.
// The CLMM bank timestamp and dynamic update time are limited to u32.
fn random_clmm(seed: u64) -> RaydiumCLMMState {
    let mut r = Draw::new(seed);
    let bank_slot = r.range(1 << 33, u64::MAX);
    let bank_epoch = r.range(1 << 33, u64::MAX);
    let bank_unix_timestamp = r.range(1 << 20, u32::MAX.into());
    let tick_spacing = 1 + r.count(1000);
    let span = tick_spacing as i32 * 60;
    let (first, count, tick_current) = window(&mut r, span);
    let (mint0_decimals, mint1_decimals) = r.decimals();
    let protocol_fee_rate = r.small(999_000);
    let mut bitmap: Vec<_> = (0..16).map(|_| r.wide()).collect();
    let rewards = if r.coin() { 3 } else { 0 };
    let tick_arrays = (first..first + count)
        .map(|i| {
            let bits = r.bits(60);
            let pos = (i + 512) as usize;
            let mask = 1u64 << (pos % 64);
            if bits.is_empty() {
                bitmap[pos / 64] &= !mask;
            } else {
                bitmap[pos / 64] |= mask;
            }
            let ticks = bits
                .into_iter()
                .map(|bit| {
                    let (liquidity_gross, liquidity_net) = r.liquidity_pair();
                    RaydiumCLMMTick {
                        tick: i * span + (bit * tick_spacing) as i32,
                        liquidity_gross,
                        liquidity_net,
                        fee_growth_outside0: r.amount(16),
                        fee_growth_outside1: r.amount(16),
                        reward_growths_outside: (0..rewards).map(|_| r.amount(16)).collect(),
                        limit_orders: r.coin().then(|| RaydiumCLMMLimitOrders {
                            order_phase: r.range(1, u64::MAX),
                            orders_amount: r.range(0, u64::MAX / 2),
                            part_filled_orders_remaining: r.range(0, u64::MAX / 2),
                            unfilled_ratio_x64: if r.count(12) == 0 {
                                Amount((1u128 << 64).into())
                            } else {
                                r.amount(8)
                            },
                        }),
                    }
                })
                .collect();
            RaydiumCLMMArray {
                address: r.key(),
                start_tick_index: i * span,
                recent_epoch: r.range(0, bank_epoch),
                ticks,
            }
        })
        .collect();
    RaydiumCLMMState {
        program_id: raydium_clmm::PROGRAM_ID.into(),
        programdata: raydium_clmm::PROGRAM_DATA.into(),
        program_code_sha256: r.rng.hex(32),
        token_program_code_sha256: r.rng.hex(32),
        deployed_slot: r.range(0, bank_slot),
        amm_config: r.key(),
        pool_bump: r.count(256),
        observation: r.key(),
        vault0: r.key(),
        vault1: r.key(),
        raw_vault0: r.wide(),
        raw_vault1: r.wide(),
        mint0_decimals,
        mint1_decimals,
        bank_slot,
        bank_epoch,
        bank_unix_timestamp,
        trade_fee_rate: r.small(999_999),
        protocol_fee_rate,
        fund_fee_rate: r.small(1_000_000 - protocol_fee_rate),
        tick_spacing,
        tick_current,
        sqrt_price_x64: price(&mut r, tick_current, rayclmm_math::sqrt_price_from_tick),
        liquidity: r.amount(16),
        fee_growth_global0: r.amount(16),
        fee_growth_global1: r.amount(16),
        protocol_fees0: r.wide(),
        protocol_fees1: r.wide(),
        fund_fees0: r.wide(),
        fund_fees1: r.wide(),
        open_time: r.range(0, bank_unix_timestamp - 1),
        recent_epoch: r.range(0, bank_epoch),
        bitmap,
        tick_arrays,
        max_steps: 1 + r.count(8192),
        observation_initialized: r.coin(),
        observation_index: r.count(100),
        observation_recent_epoch: r.range(0, bank_epoch),
        observations: (0..100)
            .map(|_| RaydiumCLMMObservation {
                block_timestamp: r.rng.next() as u32,
                tick_cumulative: match r.count(32) {
                    0 => i64::MIN,
                    1 => i64::MAX,
                    2 => 0,
                    _ => r.rng.next() as i64,
                },
            })
            .collect(),
        collect_fee_on: r.count(3),
        seed_index: r.small(65535),
        bitmap_extension: r.coin().then(|| RaydiumCLMMBitmapExtension {
            address: r.key(),
            positive: (0..112).map(|_| r.wide()).collect(),
            negative: (0..112).map(|_| r.wide()).collect(),
        }),
        dynamic_fee: r.coin().then(|| {
            let filter_period = 1 + r.count(64000);
            let max_volatility_accumulator = r.range(1024, (u32::MAX / tick_spacing).into()) as u32;
            let limit = 443636 / tick_spacing;
            RaydiumCLMMDynamicFee {
                filter_period,
                decay_period: filter_period + 1 + r.count(65535 - filter_period),
                reduction_factor: 1 + r.count(9999),
                dynamic_fee_control: 1 + r.count(99999),
                max_volatility_accumulator,
                tick_spacing_index_reference: r.count(2 * limit + 1) as i32 - limit as i32,
                volatility_reference: r.small(max_volatility_accumulator),
                volatility_accumulator: r.small(max_volatility_accumulator),
                last_update_timestamp: r.range(0, u32::MAX.into()),
            }
        }),
        reward_infos: (0..rewards)
            .map(|_| {
                let open_time = r.range(0, bank_unix_timestamp / 2);
                let reward_total_emitted = r.range(1024, u64::MAX);
                RaydiumCLMMRewardInfo {
                    reward_state: 1 + r.count(3),
                    open_time,
                    end_time: r.range(bank_unix_timestamp + 1, u64::MAX),
                    last_update_time: r.range(open_time, bank_unix_timestamp),
                    emissions_per_second_x64: r.amount(16),
                    reward_total_emitted,
                    reward_claimed: r.range(0, reward_total_emitted),
                    token_mint: r.key(),
                    token_vault: r.key(),
                    authority: r.key(),
                    reward_growth_global_x64: r.amount(16),
                }
            })
            .collect(),
    }
}

// spl_token_2022.rs:17-35,114-138 and orca_token_2022.rs:27-44.
// Keep SPL tags, padding, extension lengths and the parent balance binding.
fn asset(r: &mut Draw, decimals: u32, balance: u64) -> OrcaToken2022Asset {
    let mut mint = r.rng.bytes(278);
    mint[..4].fill(0);
    mint[44] = decimals as u8;
    mint[45] = 1;
    mint[46..50].fill(0);
    mint[82..165].fill(0);
    mint[165..170].copy_from_slice(&[1, 1, 0, 108, 0]);
    let epoch = r.range(0, u64::MAX / 2);
    mint[242..250].copy_from_slice(&epoch.to_le_bytes());
    mint[260..268].copy_from_slice(&r.range(epoch, u64::MAX).to_le_bytes());
    for offset in [258, 276] {
        mint[offset..offset + 2].copy_from_slice(&(r.count(10001) as u16).to_le_bytes());
    }
    let mut vault = r.rng.bytes(178);
    vault[64..72].copy_from_slice(&balance.to_le_bytes());
    vault[72..76].fill(0);
    vault[108] = 1;
    vault[109..113].fill(0);
    vault[121..133].fill(0);
    vault[165..170].copy_from_slice(&[2, 2, 0, 8, 0]);
    vault[170..].copy_from_slice(&r.range(0, u64::MAX - balance).to_le_bytes());
    if r.coin() {
        vault.extend([7, 0, 0, 0]);
    }
    OrcaToken2022Asset {
        mint_data: hex::encode(mint),
        vault_data: hex::encode(vault),
    }
}

// orca.rs:133-304 and orca_adaptive_state.rs:35-75. Adaptive requires
// three rewards, a distinct tier, a group dividing spacing and bank-bounded
// timestamps. Only the first reward extension may contain nonzero bytes.
fn random_orca(seed: u64) -> OrcaWhirlpoolState {
    let mut r = Draw::new(seed);
    let bank_slot = r.range(1 << 33, u64::MAX);
    let bank_unix_timestamp = r.range(1 << 33, i64::MAX as u64);
    let tick_spacing = 1 + r.count(640);
    let span = tick_spacing as i32 * 88;
    let (first, count, tick_current_index) = window(&mut r, span);
    let (mint0_decimals, mint1_decimals) = r.decimals();
    let raw_vault0 = r.wide();
    let raw_vault1 = r.wide();
    let adaptive = r.coin().then(|| {
        let filter_period = 1 + r.count(64000);
        let divisors: Vec<_> = (1..=tick_spacing)
            .filter(|d| tick_spacing % d == 0)
            .collect();
        let tick_group_size = divisors[r.count(divisors.len() as u32) as usize];
        let limit = 443636 / tick_group_size;
        let max_volatility_accumulator = r.range(1024, (u32::MAX / tick_group_size).into()) as u32;
        OrcaAdaptiveState {
            whirlpool: r.key(),
            trade_enable_timestamp: r.range(0, bank_unix_timestamp),
            filter_period,
            decay_period: filter_period + 1 + r.count(65535 - filter_period),
            reduction_factor: r.small(9999),
            adaptive_fee_control_factor: r.small(99999),
            max_volatility_accumulator,
            tick_group_size,
            major_swap_threshold_ticks: 1 + r.count(88 * tick_spacing),
            constants_reserved: r.rng.bytes(16),
            last_reference_update_timestamp: r.range(0, bank_unix_timestamp),
            last_major_swap_timestamp: r.range(0, bank_unix_timestamp),
            volatility_reference: r.small(max_volatility_accumulator),
            tick_group_index_reference: r.count(2 * limit + 1) as i32 - limit as i32,
            volatility_accumulator: r.small(max_volatility_accumulator),
            variables_reserved: r.rng.bytes(16),
            reserved: r.rng.bytes(128),
        }
    });
    let fee_tier_index = if adaptive.is_some() {
        r.range(641, 65535) as u32
    } else {
        tick_spacing
    };
    let rewards = if r.coin() || adaptive.is_some() { 3 } else { 0 };
    let token_2022 = r.coin().then(|| {
        // Both absent is invalid in a Whirlpool.
        let mask = 1 + r.count(3);
        OrcaToken2022State {
            programdata: spl_token_2022::PROGRAMDATA.into(),
            program_code_sha256: r.rng.hex(32),
            deployed_slot: r.range(1, bank_slot),
            token0: (mask & 1 != 0).then(|| asset(&mut r, mint0_decimals, raw_vault0)),
            token1: (mask & 2 != 0).then(|| asset(&mut r, mint1_decimals, raw_vault1)),
        }
    });
    OrcaWhirlpoolState {
        adaptive,
        token_2022,
        program_id: orca::PROGRAM_ID.into(),
        programdata: orca::PROGRAM_DATA.into(),
        program_code_sha256: r.rng.hex(32),
        token_program_code_sha256: r.rng.hex(32),
        deployed_slot: r.range(0, bank_slot),
        whirlpools_config: r.key(),
        whirlpool_bump: r.count(256),
        oracle: r.key(),
        vault0: r.key(),
        vault1: r.key(),
        raw_vault0,
        raw_vault1,
        mint0_decimals,
        mint1_decimals,
        bank_slot,
        bank_unix_timestamp,
        bank_epoch: r.wide(),
        fee_tier_index,
        fee_rate: r.small(60000),
        protocol_fee_rate: r.small(2500),
        sqrt_price_x64: price(&mut r, tick_current_index, orca_math::sqrt_price_from_tick),
        tick_current_index,
        tick_spacing,
        liquidity: r.amount(16),
        protocol_fee_owed0: r.wide(),
        protocol_fee_owed1: r.wide(),
        fee_growth_global0: r.amount(16),
        fee_growth_global1: r.amount(16),
        reward_last_updated_timestamp: r.range(0, bank_unix_timestamp),
        tick_arrays: (first..first + count)
            .map(|i| {
                let layout = ["fixed", "dynamic", "sparse"][r.count(3) as usize];
                let mut bitmap = BigUint::default();
                let bits = if layout == "sparse" {
                    BTreeSet::new()
                } else {
                    r.bits(88)
                };
                let ticks = bits
                    .into_iter()
                    .map(|bit| {
                        bitmap.set_bit(bit.into(), true);
                        let (liquidity_gross, liquidity_net) = r.liquidity_pair();
                        OrcaTick {
                            tick: i * span + (bit * tick_spacing) as i32,
                            liquidity_gross,
                            liquidity_net,
                            fee_growth_outside0: r.amount(16),
                            fee_growth_outside1: r.amount(16),
                            reward_growths_outside: (0..rewards).map(|_| r.amount(16)).collect(),
                        }
                    })
                    .collect();
                OrcaTickArray {
                    address: r.key(),
                    start_tick_index: i * span,
                    layout: layout.into(),
                    initialized_bitmap: Amount(bitmap),
                    ticks,
                }
            })
            .collect(),
        max_steps: 1 + r.count(8192),
        reward_infos: (0..rewards)
            .map(|i| OrcaRewardInfo {
                mint: r.key(),
                vault: r.key(),
                extension: if i == 0 { r.rng.bytes(32) } else { vec![0; 32] },
                emissions_per_second_x64: r.amount(16),
                growth_global_x64: r.amount(16),
            })
            .collect(),
    }
}

#[test]
fn cpmm_wire() {
    let mut rings = 0;
    for seed in 0..512 {
        let s = random_cpmm(seed);
        check!(seed, s, cpmm, RaydiumCPMMState, RaydiumCpmmState);
        rings += usize::from(s.observation.is_some());
    }
    assert!((200..512).contains(&rings));
}

#[test]
fn clmm_wire() {
    let mut seen = [0; 4];
    for seed in 0..512 {
        let s = random_clmm(seed);
        check!(seed, s, clmm, RaydiumCLMMState, RaydiumClmmState);
        seen[2 * s.bitmap_extension.is_some() as usize + s.dynamic_fee.is_some() as usize] += 1;
    }
    assert!(seen.iter().all(|n| *n > 0));
    assert!(seen[1] + seen[3] >= 200 && seen[2] + seen[3] >= 200);
}

#[test]
fn orca_wire() {
    let mut seen = [0; 4];
    for seed in 0..512 {
        let s = random_orca(seed);
        check!(seed, s, whirlpool, OrcaWhirlpoolState, OrcaWhirlpoolState);
        seen[2 * s.adaptive.is_some() as usize + s.token_2022.is_some() as usize] += 1;
    }
    assert!(seen.iter().all(|n| *n > 0));
    assert!(seen[1] + seen[3] >= 200 && seen[2] + seen[3] >= 200);
}

// Partial arrays at the two price endpoints are valid, but initialized
// ticks beyond those endpoints are not. Use empty arrays for these cases.
#[test]
fn solana_tick_endpoints() {
    for (seed, index) in [(512, -443636i32), (513, 0), (514, 443635)] {
        let mut ray = random_clmm(seed);
        ray.tick_current = index;
        ray.tick_spacing = 16;
        ray.dynamic_fee = None;
        ray.sqrt_price_x64 = Amount(rayclmm_math::sqrt_price_from_tick(index).unwrap());
        let first = index.div_euclid(960)
            - if index > 0 {
                ray.tick_arrays.len() as i32 - 1
            } else {
                0
            };
        for (i, a) in ray.tick_arrays.iter_mut().enumerate() {
            let pos = first + i as i32;
            a.start_tick_index = pos * 960;
            a.ticks.clear();
            let bit = (pos + 512) as usize;
            ray.bitmap[bit / 64] &= !(1 << (bit % 64));
        }
        check!(seed, ray, clmm, RaydiumCLMMState, RaydiumClmmState);

        let mut orca = random_orca(seed);
        // Orca additionally accepts MIN_TICK - 1 at the minimum price.
        let tick = match index {
            -443636 => -443637,
            0 => 0,
            _ => 443636,
        };
        orca.tick_current_index = tick;
        orca.sqrt_price_x64 = Amount(orca_math::sqrt_price_from_tick(tick.max(-443636)).unwrap());
        orca.adaptive = None;
        orca.tick_spacing = 1;
        orca.fee_tier_index = 1;
        let first = tick.max(-443636).div_euclid(88)
            - if tick > 0 {
                orca.tick_arrays.len() as i32 - 1
            } else {
                0
            };
        for (i, a) in orca.tick_arrays.iter_mut().enumerate() {
            a.start_tick_index = (first + i as i32) * 88;
            a.initialized_bitmap = Amount::zero();
            a.ticks.clear();
        }
        check!(
            seed,
            orca,
            whirlpool,
            OrcaWhirlpoolState,
            OrcaWhirlpoolState
        );
    }
}

// Direct submessage conversions accept arbitrary reserved/data lengths,
// non-pubkey strings, short hashes and even two absent assets.
#[test]
fn adaptive_wire() {
    for seed in 0..256 {
        let mut r = Draw::new(seed);
        let lengths = [r.count(33), r.count(33), r.count(257)];
        let a = OrcaAdaptiveState {
            whirlpool: r.rng.text("pool"),
            trade_enable_timestamp: r.wide(),
            filter_period: r.small(u32::MAX),
            decay_period: r.small(u32::MAX),
            reduction_factor: r.small(u32::MAX),
            adaptive_fee_control_factor: r.small(u32::MAX),
            max_volatility_accumulator: r.small(u32::MAX),
            tick_group_size: r.small(u32::MAX),
            major_swap_threshold_ticks: r.small(u32::MAX),
            constants_reserved: r.rng.bytes(lengths[0] as usize),
            last_reference_update_timestamp: r.wide(),
            last_major_swap_timestamp: r.wide(),
            volatility_reference: r.small(u32::MAX),
            tick_group_index_reference: match seed {
                0 => i32::MIN,
                1 => i32::MAX,
                2 => 0,
                _ => r.rng.next() as i32,
            },
            volatility_accumulator: r.small(u32::MAX),
            variables_reserved: r.rng.bytes(lengths[1] as usize),
            reserved: r.rng.bytes(lengths[2] as usize),
        };
        let expected = encode(&a, adaptive);
        check_bytes(seed, a.to_proto().encode_to_vec(), &expected);
        assert_eq!(
            OrcaAdaptiveState::from_proto(
                wire::OrcaAdaptiveState::decode(expected.as_slice()).unwrap()
            ),
            a,
            "decode seed {seed}"
        );
    }
}

#[test]
fn token_2022_wire() {
    let mut seen = [false; 4];
    for seed in 0..512 {
        let mut r = Draw::new(seed);
        let mut raw = || {
            let m = r.count(300);
            let v = r.count(200);
            r.coin().then(|| OrcaToken2022Asset {
                mint_data: r.rng.hex(m as usize),
                vault_data: r.rng.hex(v as usize),
            })
        };
        let token0 = raw();
        let token1 = raw();
        let len = r.count(65);
        let s = OrcaToken2022State {
            programdata: r.rng.text("program"),
            deployed_slot: r.wide(),
            program_code_sha256: r.rng.hex(len as usize),
            token0,
            token1,
        };
        let expected = encode(&s, tokens);
        check_bytes(seed, s.to_proto().unwrap().encode_to_vec(), &expected);
        assert_eq!(
            OrcaToken2022State::from_proto(
                wire::OrcaToken2022State::decode(expected.as_slice()).unwrap()
            ),
            s,
            "decode seed {seed}"
        );
        seen[2 * s.token0.is_some() as usize + s.token1.is_some() as usize] = true;
    }
    assert!(seen.iter().all(|v| *v));
}

#[test]
fn cpmm_rejections() {
    let s = (0..512)
        .map(random_cpmm)
        .find(|s| s.observation.is_some())
        .unwrap();
    let p = wire::RaydiumCpmmState::decode(encode(&s, cpmm).as_slice()).unwrap();
    reject!(
        RaydiumCPMMState,
        p,
        b,
        b.vault0 = "1".into(),
        "SOLANA_PUBKEY_IDENTITY"
    );
    reject!(
        RaydiumCPMMState,
        p,
        b,
        b.program_code_sha256.pop(),
        "RAYDIUM_DIGEST_WIDTH"
    );
    reject!(
        RaydiumCPMMState,
        p,
        b,
        b.token_program_code_sha256.push(1),
        "RAYDIUM_DIGEST_WIDTH"
    );
    reject!(
        RaydiumCPMMState,
        p,
        b,
        b.observation.as_mut().unwrap().entries.pop(),
        "RAYDIUM_OBSERVATION_STATE"
    );
    reject!(
        RaydiumCPMMState,
        p,
        b,
        b.observation.as_mut().unwrap().entries[0].cumulative_token_0_price_x32 = None,
        "RAYDIUM_OBSERVATION_STATE"
    );
    reject!(
        RaydiumCPMMState,
        p,
        b,
        b.observation.as_mut().unwrap().entries[0]
            .cumulative_token_1_price_x32
            .as_mut()
            .unwrap()
            .uint256_be
            .pop(),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
}

#[test]
fn clmm_rejections() {
    let s = (0..512)
        .map(random_clmm)
        .find(|s| {
            s.bitmap_extension.is_some()
                && s.dynamic_fee.is_some()
                && !s.reward_infos.is_empty()
                && s.tick_arrays
                    .iter()
                    .any(|a| a.ticks.iter().any(|t| t.limit_orders.is_some()))
        })
        .unwrap();
    let p = wire::RaydiumClmmState::decode(encode(&s, clmm).as_slice()).unwrap();
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.vault1 = "1".into(),
        "SOLANA_PUBKEY_IDENTITY"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.program_code_sha256.pop(),
        "RAYCLMM_DIGEST_WIDTH"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.token_program_code_sha256.push(0),
        "RAYCLMM_DIGEST_WIDTH"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.liquidity = None,
        "RAYCLMM_AMOUNT_REQUIRED"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.sqrt_price_x64.as_mut().unwrap().uint256_be.push(0),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.tick_arrays
            .iter_mut()
            .flat_map(|a| &mut a.ticks)
            .find_map(|t| t.limit_orders.as_mut())
            .unwrap()
            .unfilled_ratio_x64 = None,
        "RAYCLMM_AMOUNT_REQUIRED"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.tick_arrays
            .iter_mut()
            .flat_map(|a| &mut a.ticks)
            .next()
            .unwrap()
            .liquidity_net_i128_be
            .pop(),
        "RAYCLMM_NET_WIDTH"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.bitmap.pop(),
        "RAYCLMM_STATE_PARAMETERS"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.observations.pop(),
        "RAYCLMM_STATE_PARAMETERS"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.tick_arrays.truncate(2),
        "RAYCLMM_STATE_PARAMETERS"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.bitmap_extension.as_mut().unwrap().negative.pop(),
        "RAYCLMM_EXTENSION_WIDTH"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.reward_infos.pop(),
        "RAYCLMM_REWARD_COUNT"
    );
    reject!(
        RaydiumCLMMState,
        p,
        b,
        b.dynamic_fee.as_mut().unwrap().filter_period = 0,
        "RAYCLMM_DYNAMIC_PARAMETERS"
    );
}

#[test]
fn orca_rejections() {
    let s = (0..512)
        .map(random_orca)
        .find(|s| {
            s.adaptive.is_some()
                && s.token_2022.as_ref().is_some_and(|t| t.token0.is_some())
                && s.tick_arrays.iter().any(|a| !a.ticks.is_empty())
        })
        .unwrap();
    let p = wire::OrcaWhirlpoolState::decode(encode(&s, whirlpool).as_slice()).unwrap();
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.oracle = "1".into(),
        "SOLANA_PUBKEY_IDENTITY"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.program_code_sha256.pop(),
        "ORCA_DIGEST_WIDTH"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.token_program_code_sha256.push(0),
        "ORCA_DIGEST_WIDTH"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.fee_growth_global1 = None,
        "ORCA_AMOUNT_REQUIRED"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.tick_arrays[0]
            .initialized_bitmap
            .as_mut()
            .unwrap()
            .uint256_be
            .pop(),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.tick_arrays
            .iter_mut()
            .flat_map(|a| &mut a.ticks)
            .next()
            .unwrap()
            .liquidity_net_i128_be
            .push(0),
        "ORCA_NET_WIDTH"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.tick_arrays.clear(),
        "ORCA_STATIC_PARAMETERS"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.reward_infos.pop(),
        "ORCA_REWARD_COUNT"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.adaptive.as_mut().unwrap().reserved.pop(),
        "ORCA_ADAPTIVE_RESERVED_WIDTH"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.token_2022.as_mut().unwrap().program_code_sha256.pop(),
        "ORCA_TOKEN2022_DEPLOYMENT"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        {
            let t = b.token_2022.as_mut().unwrap();
            t.token0 = None;
            t.token1 = None;
        },
        "ORCA_TOKEN2022_DEPLOYMENT"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.token_2022
            .as_mut()
            .unwrap()
            .token0
            .as_mut()
            .unwrap()
            .mint_data
            .pop(),
        "TOKEN2022_MINT_EXTENSIONS"
    );
    reject!(
        OrcaWhirlpoolState,
        p,
        b,
        b.token_2022
            .as_mut()
            .unwrap()
            .token0
            .as_mut()
            .unwrap()
            .vault_data
            .pop(),
        "TOKEN2022_ACCOUNT_EXTENSIONS"
    );
}
