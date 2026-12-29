//! Fixed OnlineSnapshot vectors already live in five_family_wire.rs, lfj.rs,
//! infinity_bin.rs, slipstream_context.rs and pancake_bsc_lm.rs. These tests
//! instead pin the bytes of each state for independently generated inputs.
use xone_domain::{
    infinity_bin::{InfinityBinEntry, InfinityBinState, InfinityBinTreeWord},
    lfj::{LfjBin, LfjOracle, LfjState},
    pancake_bsc_lm::{self as bsc, PancakeBscLmFlag, PancakeBscLmPredecessor, PancakeBscLmState},
    pancake_lm::{
        PancakeLedgerTick, PancakeLm, PancakeLmState, PancakeLmTick, PancakeMasterChef,
        PancakeObservation,
    },
    singleton::{self, ConcentratedState, SingletonAdvancedState, SingletonCLState, ZERO_ADDRESS},
    slipstream_context::{
        self, SlipstreamDynamicFee, SlipstreamModule, SlipstreamObservation, SlipstreamOrigin,
        SlipstreamState, SlipstreamTick,
    },
    v3::{self, V3BitmapWord, V3State, V3SwapFeeState, V3Tick, V3TickFeeGrowth},
    v3_oracle::{V3OracleObservation, V3OracleState, V3TickOracle},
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

impl Bytes {
    // Explicit optional scalars must retain presence even for zero/false.
    fn present(&mut self, n: u32, x: impl Into<u64>) {
        self.0.extend(field_varint(n, x.into()));
    }
    fn signed(&mut self, n: u32, x: &str, width: usize) {
        let be = x.parse::<i128>().unwrap().to_be_bytes();
        self.bytes(n, &be[16 - width..]);
    }
}

// state.proto:23-24. Also used by ConcentratedState at lines 58-63.
fn ticks(o: &mut Bytes, tag: u32, words: &[V3BitmapWord], ticks: &[V3Tick]) {
    for w in words {
        o.message(tag, |o| {
            o.sint(1, w.word_pos);
            o.amount(2, &w.bitmap);
        });
    }
    for t in ticks {
        o.message(tag + 1, |o| {
            o.sint(1, t.tick);
            o.amount(2, &t.liquidity_gross);
            o.signed(3, &t.liquidity_net, 16);
        });
    }
}

// state.proto:25-50.
fn v3_state(o: &mut Bytes, s: &V3State) {
    o.amount(1, &s.sqrt_price_x96);
    o.sint(2, s.tick);
    o.amount(3, &s.liquidity);
    o.sint(4, s.tick_spacing);
    o.text(5, &s.factory);
    o.hex(6, &s.code_sha256);
    o.uint(7, s.max_steps);
    ticks(o, 8, &s.tick_words, &s.ticks);
    o.uint(20, s.fee_protocol);
    o.hex(21, &s.factory_code_sha256);
    o.text(22, &s.implementation);
    o.hex(23, &s.implementation_code_sha256);
    if let Some(f) = &s.swap_fees {
        o.message(24, |o| {
            o.amount(1, &f.fee_growth_global0_x128);
            o.amount(2, &f.fee_growth_global1_x128);
            o.amount(3, &f.protocol_fees0);
            o.amount(4, &f.protocol_fees1);
            for t in &f.ticks {
                o.message(5, |o| {
                    o.sint(1, t.tick);
                    o.amount(2, &t.fee_growth_outside0_x128);
                    o.amount(3, &t.fee_growth_outside1_x128);
                });
            }
        });
    }
    if let Some(a) = &s.oracle {
        o.message(25, |o| {
            o.uint(1, a.bank_unix_timestamp);
            o.uint(2, a.observation_index);
            o.uint(3, a.observation_cardinality);
            o.uint(4, a.observation_cardinality_next);
            let l = &a.latest_observation;
            o.message(5, |o| {
                o.uint(1, l.block_timestamp);
                o.signed(2, &l.tick_cumulative, 7);
                o.amount(3, &l.seconds_per_liquidity_cumulative_x128);
            });
            for t in &a.ticks {
                o.message(6, |o| {
                    o.sint(1, t.tick);
                    o.signed(2, &t.tick_cumulative_outside, 7);
                    o.amount(3, &t.seconds_per_liquidity_outside_x128);
                    o.uint(4, t.seconds_outside);
                });
            }
        });
    }
}

// state.proto:58-69,384.
fn singleton_cl(o: &mut Bytes, s: &SingletonCLState) {
    o.text(1, &s.manager);
    o.hex(2, &s.manager_code_sha256);
    o.hex(3, &s.pool_id);
    o.uint(4, s.lp_fee);
    o.uint(5, s.protocol_fee0);
    o.uint(6, s.protocol_fee1);
    o.text(7, &s.hooks);
    o.hex(8, &s.parameters);
    let c = &s.core;
    o.message(9, |o| {
        o.amount(1, &c.sqrt_price_x96);
        o.sint(2, c.tick);
        o.amount(3, &c.liquidity);
        o.sint(4, c.tick_spacing);
        o.uint(5, c.max_steps);
        ticks(o, 6, &c.tick_words, &c.ticks);
    });
}
fn advanced(o: &mut Bytes, s: &SingletonAdvancedState) {
    o.text(1, &s.protocol);
    o.text(2, &s.currency0);
    o.text(3, &s.currency1);
    o.uint(4, s.key_fee);
    o.hex(5, &s.snapshot_block_hash);
    o.message(6, |o| singleton_cl(o, &s.snapshot));
    o.text(7, &s.hook_model);
}

// state.proto:479-498 and 587-610. The two bin entries share tags 1..4.
fn bin(o: &mut Bytes, id: u32, a: &Amount, b: &Amount, shares: &Amount) {
    o.uint(1, id);
    o.amount(2, a);
    o.amount(3, b);
    o.amount(4, shares);
}
fn infinity(o: &mut Bytes, s: &InfinityBinState) {
    o.text(1, &s.manager);
    o.hex(2, &s.manager_code_sha256);
    o.text(3, &s.vault);
    o.hex(4, &s.vault_code_sha256);
    o.hex(5, &s.pool_id);
    o.text(6, &s.hooks);
    o.hex(7, &s.parameters);
    o.hex(8, &s.token0_code_sha256);
    o.hex(9, &s.token1_code_sha256);
    o.uint(10, s.bin_step);
    o.uint(11, s.active_id);
    o.uint(12, s.lp_fee);
    o.uint(13, s.protocol_fee0);
    o.uint(14, s.protocol_fee1);
    o.uint(15, s.max_bins);
    o.uint(16, s.max_tree_words);
    o.uint(17, s.max_steps);
    o.amount(18, &s.tree_level0);
    for (n, words) in [(19, &s.tree_level1), (20, &s.tree_level2)] {
        for w in words {
            o.message(n, |o| {
                o.uint(1, w.index);
                o.amount(2, &w.value);
            });
        }
    }
    for b in &s.bins {
        o.message(21, |o| {
            bin(o, b.id, &b.reserve0, &b.reserve1, &b.total_shares)
        });
    }
    o.amount(22, &s.app_reserve0);
    o.amount(23, &s.app_reserve1);
    o.amount(24, &s.protocol_fees0);
    o.amount(25, &s.protocol_fees1);
    o.uint(26, s.block_number);
    o.uint(27, s.timestamp);
    o.hex(28, &s.block_hash);
    if let Some(b) = &s.detached_active {
        o.message(29, |o| {
            bin(o, b.id, &b.reserve0, &b.reserve1, &b.total_shares)
        });
    }
    o.text(30, &s.hook_model);
}
fn lfj(o: &mut Bytes, s: &LfjState) {
    o.hex(1, &s.code_sha256);
    o.text(2, &s.implementation);
    o.hex(3, &s.implementation_code_sha256);
    o.text(4, &s.factory);
    o.hex(5, &s.factory_code_sha256);
    o.hex(6, &s.token0_code_sha256);
    o.hex(7, &s.token1_code_sha256);
    o.hex(8, &s.block_hash);
    o.present(9, s.block_number);
    o.present(10, s.timestamp);
    o.uint(11, s.bin_step);
    o.amount(12, &s.parameters);
    o.amount(13, &s.raw_reserve0);
    o.amount(14, &s.raw_reserve1);
    o.amount(15, &s.protocol_fees0);
    o.amount(16, &s.protocol_fees1);
    for b in &s.bins {
        o.message(17, |o| {
            bin(o, b.id, &b.reserve0, &b.reserve1, &b.total_shares)
        });
    }
    for a in &s.oracle_samples {
        o.message(18, |o| {
            o.uint(1, a.index);
            o.amount(2, &a.data);
        });
    }
    o.uint(19, s.max_bins);
    o.uint(20, s.max_steps);
}

// state.proto:612-655. Optional scalars here are required by the domain.
fn dynamic(o: &mut Bytes, d: &SlipstreamDynamicFee) {
    o.present(1, d.base_fee);
    o.present(2, d.fee_cap);
    o.present(3, d.scaling_factor);
    o.present(4, d.initial_fee_enabled);
    o.present(5, d.initial_fee);
    o.present(6, d.default_scaling_factor);
    o.present(7, d.default_fee_cap);
    o.present(8, d.seconds_ago);
}
fn module(o: &mut Bytes, m: &SlipstreamModule) {
    o.text(1, &m.kind);
    o.text(2, &m.address);
    o.hex(3, &m.code_sha256);
    o.hex(4, &m.template_sha256);
    o.text(5, &m.factory);
    o.present(6, m.custom_fee);
    if let Some(d) = &m.dynamic {
        o.message(7, |o| dynamic(o, d));
    }
}
fn origin(o: &mut Bytes, s: &SlipstreamOrigin) {
    o.text(1, &s.origin);
    o.present(2, s.discount);
    o.present(3, s.view_swap_fee);
    o.present(4, s.view_unstaked_fee);
}
fn slip_tick(o: &mut Bytes, t: &SlipstreamTick) {
    o.0.extend(field_sint32(1, t.tick));
    o.amount(2, &t.liquidity_gross);
    o.signed(3, &t.liquidity_net, 16);
    o.signed(4, &t.staked_liquidity_net, 16);
    o.amount(5, &t.fee_growth_outside0);
    o.amount(6, &t.fee_growth_outside1);
    o.amount(7, &t.reward_growth_outside);
    o.signed(8, &t.tick_cumulative_outside, 7);
    o.amount(9, &t.seconds_per_liquidity_outside_x128);
    o.present(10, t.seconds_outside);
    o.present(11, t.initialized);
}
fn observation(o: &mut Bytes, a: &SlipstreamObservation) {
    o.present(1, a.block_timestamp);
    o.signed(2, &a.tick_cumulative, 7);
    o.amount(3, &a.seconds_per_liquidity_cumulative_x128);
    o.present(4, a.initialized);
}

// state.proto:656-703.
fn slipstream(o: &mut Bytes, s: &SlipstreamState) {
    o.message(1, |o| v3_state(o, &s.core));
    o.hex(2, &s.implementation_template_sha256);
    o.hex(3, &s.factory_template_sha256);
    o.hex(4, &s.token0_code_sha256);
    o.hex(5, &s.token1_code_sha256);
    o.text(6, &s.factory_voter);
    o.hex(7, &s.voter_code_sha256);
    o.text(8, &s.voter_gauge);
    o.present(9, s.voter_gauge_alive);
    o.present(10, s.factory_default_fee);
    o.present(11, s.factory_default_unstaked_fee);
    o.present(12, s.factory_registered);
    o.message(13, |o| module(o, &s.swap_fee_module));
    o.message(14, |o| module(o, &s.unstaked_fee_module));
    for a in &s.origins {
        o.message(15, |o| origin(o, a));
    }
    o.text(16, &s.view_origin);
    o.present(17, s.view_swap_fee);
    o.present(18, s.view_unstaked_fee);
    o.amount(19, &s.raw_balance0);
    o.amount(20, &s.raw_balance1);
    o.amount(21, &s.fee_growth_global0);
    o.amount(22, &s.fee_growth_global1);
    o.amount(23, &s.reward_growth_global);
    o.amount(24, &s.gauge_fees0);
    o.amount(25, &s.gauge_fees1);
    o.amount(26, &s.reward_rate);
    o.amount(27, &s.reward_reserve);
    o.amount(28, &s.period_finish);
    o.amount(29, &s.rollover);
    o.amount(30, &s.staked_liquidity);
    o.present(31, s.last_updated);
    o.amount(32, &s.max_liquidity_per_tick);
    o.text(33, &s.gauge);
    o.text(34, &s.nft);
    o.text(35, &s.factory_registry);
    o.present(36, s.observation_index);
    o.present(37, s.observation_cardinality);
    o.present(38, s.observation_cardinality_next);
    o.present(39, s.unlocked);
    for t in &s.ticks {
        o.message(40, |o| slip_tick(o, t));
    }
    for a in s.observations.iter() {
        o.message(41, |o| observation(o, a));
    }
    o.hex(42, &s.block_hash);
    o.present(43, s.block_number);
    o.present(44, s.timestamp);
    o.present(45, s.max_observations);
    o.present(46, s.derived);
}

// state.proto:705-787. Field 1 of BSC stores the raw ledger, not the
// effective ticks selected by the migration flags.
fn lm_tick(o: &mut Bytes, t: &PancakeLmTick) {
    o.0.extend(field_sint32(1, t.tick));
    o.amount(2, &t.liquidity_gross);
    o.signed(3, &t.liquidity_net, 16);
    o.amount(4, &t.reward_growth_outside);
}
fn ledger(o: &mut Bytes, s: &PancakeLmState) {
    o.message(1, |o| v3_state(o, &s.core));
    o.0.extend(field_sint32(2, s.tick));
    o.present(3, s.fee_protocol);
    o.hex(4, &s.pool_template_sha256);
    o.hex(5, &s.factory_template_sha256);
    o.hex(6, &s.token0_code_sha256);
    o.hex(7, &s.token1_code_sha256);
    o.present(8, s.factory_registered);
    let c = &s.master_chef;
    o.message(9, |o| {
        o.text(1, &c.address);
        o.hex(2, &c.code_sha256);
        o.hex(3, &c.template_sha256);
        o.text(4, &c.cake);
        o.text(5, &c.weth);
        o.text(6, &c.position_manager);
        o.amount(7, &c.pool_pid);
        o.text(8, &c.pool_address);
        o.text(9, &c.pool_token0);
        o.text(10, &c.pool_token1);
        o.present(11, c.pool_fee);
        o.amount(12, &c.pool_alloc_point);
        o.amount(13, &c.total_alloc_point);
        o.amount(14, &c.latest_period_cake_per_second);
        o.amount(15, &c.latest_period_end_time);
        o.amount(16, &c.view_reward_per_second);
        o.amount(17, &c.view_end_time);
    });
    let l = &s.lm;
    o.message(10, |o| {
        o.text(1, &l.address);
        o.hex(2, &l.code_sha256);
        o.hex(3, &l.template_sha256);
        o.text(4, &l.pool);
        o.text(5, &l.master_chef);
        o.amount(6, &l.reward_growth_global);
        o.amount(7, &l.liquidity);
        o.present(8, l.last_reward_timestamp);
        for t in &l.ticks {
            o.message(9, |o| lm_tick(o, t));
        }
    });
    o.amount(11, &s.raw_balance0);
    o.amount(12, &s.raw_balance1);
    o.amount(13, &s.fee_growth_global0);
    o.amount(14, &s.fee_growth_global1);
    o.amount(15, &s.protocol_fees0);
    o.amount(16, &s.protocol_fees1);
    o.amount(17, &s.max_liquidity_per_tick);
    o.present(18, s.observation_index);
    o.present(19, s.observation_cardinality);
    o.present(20, s.observation_cardinality_next);
    o.present(21, s.unlocked);
    for t in &s.ticks {
        o.message(22, |o| {
            o.0.extend(field_sint32(1, t.tick));
            o.amount(2, &t.liquidity_gross);
            o.signed(3, &t.liquidity_net, 16);
            o.amount(4, &t.fee_growth_outside0);
            o.amount(5, &t.fee_growth_outside1);
            o.signed(6, &t.tick_cumulative_outside, 7);
            o.amount(7, &t.seconds_per_liquidity_outside_x128);
            o.present(8, t.seconds_outside);
            o.present(9, t.initialized);
        });
    }
    for a in &s.observations {
        o.message(23, |o| {
            o.present(1, a.block_timestamp);
            o.signed(2, &a.tick_cumulative, 7);
            o.amount(3, &a.seconds_per_liquidity_cumulative_x128);
            o.present(4, a.initialized);
        });
    }
    o.hex(24, &s.block_hash);
    o.present(25, s.block_number);
    o.present(26, s.timestamp);
    o.present(27, s.max_observations);
    o.present(28, s.derived);
}

// state.proto:790-803.
fn flag(o: &mut Bytes, f: &PancakeBscLmFlag) {
    o.0.extend(field_sint32(1, f.tick));
    o.present(2, f.migrated);
}
fn migration(o: &mut Bytes, s: &PancakeBscLmState) {
    o.message(1, |o| ledger(o, &s.ledger));
    o.present(2, s.initialization);
    for f in &s.flags {
        o.message(3, |o| flag(o, f));
    }
    for p in &s.predecessors {
        o.message(4, |o| {
            o.text(1, &p.address);
            o.hex(2, &p.code_sha256);
            o.hex(3, &p.template_sha256);
            for t in &p.ticks {
                o.message(4, |o| lm_tick(o, t));
            }
            for f in &p.flags {
                o.message(5, |o| flag(o, f));
            }
        });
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
    fn address(&mut self) -> String {
        format!("0x{}", self.rng.hex(20))
    }
    fn hash(&mut self) -> String {
        format!("0x{}", self.rng.hex(32))
    }
    fn cumulative(&mut self) -> String {
        match self.count(16) {
            0 => -(1i64 << 55),
            1 => (1i64 << 55) - 1,
            2 => 0,
            _ => (self.rng.next() as i64) >> 8,
        }
        .to_string()
    }
    fn nonzero(&mut self, width: usize) -> Amount {
        loop {
            let a = self.amount(width);
            if a.0.bits() > 0 {
                return a;
            }
        }
    }
    fn u32(&mut self) -> u32 {
        self.small(u32::MAX)
    }
    fn gross_net(&mut self) -> (Amount, String) {
        let gross = self.nonzero(13);
        let net = self.net(&gross);
        (gross, net)
    }
    fn net(&mut self, gross: &Amount) -> String {
        let magnitude = BigUint::from_bytes_be(&self.rng.bytes(13)) % (&gross.0 + 1u8);
        if self.coin() && magnitude.bits() > 0 {
            format!("-{magnitude}")
        } else {
            magnitude.to_string()
        }
    }
}
fn max_liquidity(spacing: i32) -> Amount {
    Amount(BigUint::from(u128::MAX) / (2 * (887272 / spacing) + 1) as u32)
}

// v3.rs:213-325, singleton.rs:35-117. Bitmap words must be contiguous,
// tick lists must exactly expand the bits. Keep the window inside both
// endpoints and leave headroom on both sides for signed liquidity changes.
// Empty windows can exercise zero and the entire uint128 range.
fn core(r: &mut Draw) -> ConcentratedState {
    let tick_spacing = 1 + r.count(512) as i32;
    let span = 256 * tick_spacing;
    let count = 1 + r.count(5) as i32;
    let limit = 887272 / span - 1;
    let first = r.count((2 * limit - count + 1) as u32) as i32 - limit;
    let tick = first * span + r.count((count * span) as u32) as i32;
    let lo = v3::sqrt_ratio_at_tick(tick).unwrap();
    let width = v3::sqrt_ratio_at_tick(tick + 1).unwrap() - &lo;
    let sqrt_price_x96 = Amount(lo + BigUint::from_bytes_be(&r.rng.bytes(20)) % width);
    let mut ticks = Vec::new();
    let mut tick_words = Vec::new();
    for pos in first..first + count {
        let mut bitmap = BigUint::default();
        let bits: BTreeSet<_> = (0..r.count(5)).map(|_| r.count(256)).collect();
        for bit in bits {
            bitmap.set_bit(bit.into(), true);
            let (liquidity_gross, liquidity_net) = r.gross_net();
            ticks.push(V3Tick {
                tick: (pos * 256 + bit as i32) * tick_spacing,
                liquidity_gross,
                liquidity_net,
            });
        }
        tick_words.push(V3BitmapWord {
            word_pos: pos,
            bitmap: Amount(bitmap),
        });
    }
    let liquidity = if ticks.is_empty() {
        r.amount(16)
    } else {
        Amount((BigUint::from(1u8) << 126usize) + r.amount(15).0)
    };
    ConcentratedState {
        sqrt_price_x96,
        tick,
        liquidity,
        tick_spacing,
        max_steps: 1 + r.count(8192),
        tick_words,
        ticks,
    }
}
fn base_v3(r: &mut Draw) -> V3State {
    let c = core(r);
    V3State {
        sqrt_price_x96: c.sqrt_price_x96,
        tick: c.tick,
        liquidity: c.liquidity,
        tick_spacing: c.tick_spacing,
        max_steps: c.max_steps,
        tick_words: c.tick_words,
        ticks: c.ticks,
        factory: r.address(),
        code_sha256: r.rng.hex(32),
        factory_code_sha256: r.rng.hex(32),
        implementation: String::new(),
        implementation_code_sha256: String::new(),
        fee_protocol: 0,
        swap_fees: None,
        oracle: None,
    }
}

// Fees use uint128 protocol counters. Oracle cardinalities fit uint16,
// cumulatives are signed 56-bit and seconds/liquidity fits uint160.
// The two optional projections are independently present, bound by tick.
fn random_v3(seed: u64) -> V3State {
    let mut r = Draw::new(seed);
    let mut s = base_v3(&mut r);
    s.fee_protocol = r.u32();
    if r.coin() {
        s.factory_code_sha256.clear();
    }
    if r.coin() {
        s.implementation = r.address();
        s.implementation_code_sha256 = r.rng.hex(32);
    }
    if r.coin() {
        s.swap_fees = Some(V3SwapFeeState {
            fee_growth_global0_x128: r.amount(32),
            fee_growth_global1_x128: r.amount(32),
            protocol_fees0: r.amount(16),
            protocol_fees1: r.amount(16),
            ticks: s
                .ticks
                .iter()
                .map(|t| V3TickFeeGrowth {
                    tick: t.tick,
                    fee_growth_outside0_x128: r.amount(32),
                    fee_growth_outside1_x128: r.amount(32),
                })
                .collect(),
        });
    }
    if r.coin() {
        let observation_cardinality = 1 + r.count(65000);
        let bank_unix_timestamp = r.wide();
        s.oracle = Some(V3OracleState {
            bank_unix_timestamp,
            observation_index: r.count(observation_cardinality),
            observation_cardinality,
            observation_cardinality_next: observation_cardinality
                + 1
                + r.count(65535 - observation_cardinality),
            latest_observation: V3OracleObservation {
                block_timestamp: r.small(bank_unix_timestamp.min(u32::MAX.into()) as u32),
                tick_cumulative: r.cumulative(),
                seconds_per_liquidity_cumulative_x128: r.amount(20),
            },
            ticks: s
                .ticks
                .iter()
                .map(|t| V3TickOracle {
                    tick: t.tick,
                    tick_cumulative_outside: r.cumulative(),
                    seconds_per_liquidity_outside_x128: r.amount(20),
                    seconds_outside: r.u32(),
                })
                .collect(),
        });
    }
    s
}
#[test]
fn v3_wire() {
    let mut seen = [0; 4];
    for seed in 0..512 {
        let s = random_v3(seed);
        check!(seed, s, v3_state, V3State, V3State);
        seen[2 * s.swap_fees.is_some() as usize + s.oracle.is_some() as usize] += 1;
    }
    assert!(seen.iter().all(|n| *n > 0));
    assert!(seen[1] + seen[3] >= 200 && seen[2] + seen[3] >= 200);
}

// At the price boundaries an empty window must have zero liquidity.
// At tick zero the entire uint128 range is available. The two projections
// are private codecs, so exercise them through their owning V3 message.
#[test]
fn concentrated_endpoints() {
    for (seed, tick) in [(512, -887272i32), (513, 0), (514, 887271)] {
        let mut r = Draw::new(seed);
        let mut v = base_v3(&mut r);
        v.tick = tick;
        v.tick_spacing = 1;
        v.sqrt_price_x96 = Amount(v3::sqrt_ratio_at_tick(tick).unwrap());
        v.liquidity = if tick == 0 {
            Amount(u128::MAX.into())
        } else {
            Amount::zero()
        };
        v.tick_words = vec![V3BitmapWord {
            word_pos: tick.div_euclid(256),
            bitmap: Amount::zero(),
        }];
        v.ticks.clear();
        v.max_steps = 8192;
        v.fee_protocol = u32::MAX;
        let mut s = random_singleton(&mut r);
        s.core = ConcentratedState {
            tick,
            tick_spacing: v.tick_spacing,
            sqrt_price_x96: v.sqrt_price_x96.clone(),
            liquidity: v.liquidity.clone(),
            max_steps: v.max_steps,
            tick_words: v.tick_words.clone(),
            ticks: vec![],
        };
        check!(seed, s, singleton_cl, SingletonCLState, SingletonClState);
        v.oracle = Some(V3OracleState {
            bank_unix_timestamp: if tick == 0 { 0 } else { u64::MAX },
            observation_index: 0,
            observation_cardinality: 1,
            observation_cardinality_next: 65535,
            latest_observation: V3OracleObservation {
                block_timestamp: if tick == 0 { 0 } else { u32::MAX },
                tick_cumulative: match tick.cmp(&0) {
                    std::cmp::Ordering::Less => -(1i64 << 55),
                    std::cmp::Ordering::Equal => 0,
                    std::cmp::Ordering::Greater => (1i64 << 55) - 1,
                }
                .to_string(),
                seconds_per_liquidity_cumulative_x128: Amount(BigUint::from_bytes_be(&[255; 20])),
            },
            ticks: vec![],
        });
        check!(seed, v, v3_state, V3State, V3State);
    }
}

// Legacy hooks must be zero. Advanced identities bind the sorted currencies,
// key fee, spacing, hook flags and parameters into the pool ID.
fn random_singleton(r: &mut Draw) -> SingletonCLState {
    SingletonCLState {
        manager: r.address(),
        manager_code_sha256: r.rng.hex(32),
        pool_id: r.hash(),
        lp_fee: r.small(999999),
        protocol_fee0: r.small(4000),
        protocol_fee1: r.small(4000),
        hooks: ZERO_ADDRESS.into(),
        parameters: if r.coin() { r.hash() } else { String::new() },
        core: core(r),
    }
}
fn random_advanced(seed: u64) -> SingletonAdvancedState {
    let mut r = Draw::new(seed);
    let mut snapshot = random_singleton(&mut r);
    let v4 = r.coin();
    let dynamic = r.coin();
    let settlement = dynamic && r.coin();
    let flags = if settlement {
        if v4 {
            0xcc
        } else {
            0xcc0
        }
    } else {
        0x100
    };
    snapshot.hooks = format!(
        "0x{}{:04x}",
        r.rng.hex(18),
        if v4 { flags } else { r.count(65536) }
    );
    snapshot.parameters = if v4 {
        String::new()
    } else {
        format!("0x{:060x}{flags:04x}", snapshot.core.tick_spacing)
    };
    let limit = if v4 { 1000 } else { 4000 };
    snapshot.protocol_fee0 = r.small(limit);
    snapshot.protocol_fee1 = r.small(limit);
    let mut currencies = [r.address(), r.address()];
    currencies.sort();
    let [currency0, currency1] = currencies;
    let mut s = SingletonAdvancedState {
        protocol: if v4 {
            "uniswap-v4"
        } else {
            "pancake-infinity-cl"
        }
        .into(),
        currency0,
        currency1,
        key_fee: if dynamic {
            singleton::DYNAMIC_FEE_FLAG
        } else {
            snapshot.lp_fee
        },
        snapshot_block_hash: r.hash(),
        snapshot,
        hook_model: if !settlement {
            ""
        } else if v4 {
            singleton::V4_SETTLEMENT_HOOK_MODEL
        } else {
            singleton::INFINITY_SETTLEMENT_HOOK_MODEL
        }
        .into(),
    };
    s.snapshot.pool_id = s.key_id().unwrap();
    s
}
#[test]
fn singleton_wire() {
    for seed in 0..256 {
        let s = random_singleton(&mut Draw::new(seed));
        check!(seed, s, singleton_cl, SingletonCLState, SingletonClState);
    }
}
#[test]
fn advanced_wire() {
    for seed in 0..512 {
        let s = random_advanced(seed);
        check!(
            seed,
            s,
            advanced,
            SingletonAdvancedState,
            SingletonAdvancedState
        );
    }
}

fn random_infinity(seed: u64) -> InfinityBinState {
    let mut r = Draw::new(seed);
    fn entry(r: &mut Draw) -> InfinityBinEntry {
        InfinityBinEntry {
            id: r.u32(),
            reserve0: r.amount(32),
            reserve1: r.amount(32),
            total_shares: r.amount(32),
        }
    }
    fn words(r: &mut Draw) -> Vec<InfinityBinTreeWord> {
        (0..r.count(7))
            .map(|_| InfinityBinTreeWord {
                index: r.u32(),
                value: r.amount(32),
            })
            .collect()
    }
    InfinityBinState {
        manager: r.address(),
        manager_code_sha256: r.rng.hex(32),
        vault: r.address(),
        vault_code_sha256: r.rng.hex(32),
        pool_id: r.hash(),
        hooks: r.address(),
        parameters: r.hash(),
        token0_code_sha256: if r.coin() {
            r.rng.hex(32)
        } else {
            String::new()
        },
        token1_code_sha256: r.rng.hex(32),
        bin_step: r.u32(),
        active_id: r.u32(),
        lp_fee: r.u32(),
        protocol_fee0: r.u32(),
        protocol_fee1: r.u32(),
        max_bins: r.u32(),
        max_tree_words: r.u32(),
        max_steps: r.u32(),
        tree_level0: r.amount(32),
        tree_level1: words(&mut r),
        tree_level2: words(&mut r),
        bins: (0..r.count(8)).map(|_| entry(&mut r)).collect(),
        app_reserve0: r.amount(32),
        app_reserve1: r.amount(32),
        protocol_fees0: r.amount(32),
        protocol_fees1: r.amount(32),
        block_number: r.wide(),
        timestamp: r.wide(),
        block_hash: r.hash(),
        detached_active: r.coin().then(|| entry(&mut r)),
        hook_model: if r.coin() {
            r.rng.text("hook")
        } else {
            String::new()
        },
    }
}
#[test]
fn infinity_wire() {
    for seed in 0..512 {
        let s = random_infinity(seed);
        check!(seed, s, infinity, InfinityBinState, InfinityBinState);
    }
}

// lfj.rs:142-256. Keep the fee product below the checked ceiling,
// reserves equal to sorted bin sums plus fees (uint128), timestamps
// below 2^40, and the active sample recent enough not to need a successor.
fn random_lfj(seed: u64) -> LfjState {
    let mut r = Draw::new(seed);
    let timestamp = r.range(0, (1 << 40) - 1);
    let bin_step = 1 + r.count(65535);
    let ids: BTreeSet<_> = (0..r.count(8)).map(|_| 1 + r.count(0xfffffe)).collect();
    let bins: Vec<_> = ids
        .into_iter()
        .map(|id| LfjBin {
            id,
            reserve0: r.amount(15),
            reserve1: r.amount(15),
            total_shares: r.nonzero(32),
        })
        .collect();
    let protocol_fees0 = r.amount(15);
    let protocol_fees1 = r.amount(15);
    let raw_reserve0 = Amount(
        bins.iter()
            .fold(protocol_fees0.0.clone(), |sum, b| sum + &b.reserve0.0),
    );
    let raw_reserve1 = Amount(
        bins.iter()
            .fold(protocol_fees1.0.clone(), |sum, b| sum + &b.reserve1.0),
    );
    let count = r.count(3);
    let index = if count == 0 { 0 } else { 1 + r.count(65535) };
    let mut oracle_samples = Vec::new();
    if index != 0 {
        let length = index + r.count(65536 - index);
        let age = u64::from(r.count(121)).min(timestamp);
        let data = BigUint::from(length)
            | (BigUint::from_bytes_be(&r.rng.bytes(24)) << 16usize)
            | (BigUint::from(r.count(age as u32 + 1)) << 208usize)
            | (BigUint::from(timestamp - age) << 216usize);
        oracle_samples.push(LfjOracle {
            index,
            data: Amount(data),
        });
        if count == 2 {
            let mut other = 1 + r.count(65535);
            while other == index {
                other = 1 + r.count(65535);
            }
            oracle_samples.push(LfjOracle {
                index: other,
                data: r.amount(32),
            });
            if r.coin() {
                oracle_samples.reverse();
            }
        }
    }
    let parameters = Amount(
        BigUint::from(r.count(128))
            | (BigUint::from(r.count(2048)) << 16usize)
            | (BigUint::from(2048 + r.count(2048)) << 28usize)
            | (BigUint::from(r.count(10001)) << 40usize)
            | (BigUint::from(r.count(512)) << 54usize)
            | (BigUint::from(r.count(2501)) << 78usize)
            | (BigUint::from(r.count(1024)) << 92usize)
            | (BigUint::from(r.rng.next()) << 112usize)
            | (BigUint::from(r.range(0, timestamp)) << 176usize)
            | (BigUint::from(index) << 216usize)
            | (BigUint::from(r.count(1 << 24)) << 232usize),
    );
    LfjState {
        code_sha256: r.rng.hex(32),
        implementation: r.address(),
        implementation_code_sha256: r.rng.hex(32),
        factory: r.address(),
        factory_code_sha256: r.rng.hex(32),
        token0_code_sha256: r.rng.hex(32),
        token1_code_sha256: r.rng.hex(32),
        block_hash: r.hash(),
        block_number: r.wide(),
        timestamp,
        bin_step,
        parameters,
        raw_reserve0,
        raw_reserve1,
        protocol_fees0,
        protocol_fees1,
        bins,
        oracle_samples,
        max_bins: 8 + r.count(4089),
        max_steps: 1 + r.count(8192),
    }
}
#[test]
fn lfj_wire() {
    for seed in 0..256 {
        let s = random_lfj(seed);
        check!(seed, s, lfj, LfjState, LfjState);
    }
}

#[test]
fn lfj_reserve_and_bank_boundaries() {
    let mut s = random_lfj(256);
    s.block_number = u64::MAX;
    s.timestamp = 0;
    s.parameters = Amount::zero();
    s.oracle_samples.clear();
    s.bin_step = 65535;
    s.max_bins = 4096;
    s.max_steps = 8192;
    s.bins = vec![LfjBin {
        id: 0xfffffe,
        reserve0: Amount((u128::MAX - 1).into()),
        reserve1: Amount::zero(),
        total_shares: Amount(BigUint::from_bytes_be(&[255; 32])),
    }];
    s.protocol_fees0 = Amount(1u8.into());
    s.protocol_fees1 = Amount((1u128 << 127).into());
    s.raw_reserve0 = Amount(u128::MAX.into());
    s.raw_reserve1 = s.protocol_fees1.clone();
    check!(256, s, lfj, LfjState, LfjState);
}

// slipstream_context.rs:178-313. Domain limits apply even when the
// submessages are encoded directly. In particular, the unstaked module
// cannot be dynamic inside a context.
fn random_dynamic(r: &mut Draw) -> SlipstreamDynamicFee {
    SlipstreamDynamicFee {
        base_fee: r.small(30000),
        fee_cap: r.small(50000),
        scaling_factor: r.range(0, 1_000_000_000_000_000_000),
        initial_fee_enabled: r.coin(),
        initial_fee: r.small(50000),
        default_scaling_factor: r.range(0, 1_000_000_000_000_000_000),
        default_fee_cap: r.small(50000),
        seconds_ago: 2 + r.count(131068),
    }
}
fn random_module(r: &mut Draw, factory: &str, swap: bool) -> SlipstreamModule {
    let kind = match r.count(if swap { 3 } else { 2 }) {
        0 => "none",
        1 => "custom",
        _ => "dynamic",
    };
    let template = match (kind, swap) {
        ("dynamic", _) => "187b7edb56da74a9674a63daac04c68e4e2f5d5d497e6ee8a8695f4fcec3bcc6",
        ("custom", true) => "ddc9d6554ff8e4a364fb7965029dc7e7f000676c15650cbd336e6fe47209904c",
        ("custom", false) => "7f7aa9b5f067b30673550db0232bfec1c4c21344f1f1fa48bae97189e38fcae7",
        _ => "",
    };
    SlipstreamModule {
        kind: kind.into(),
        address: if kind == "none" {
            ZERO_ADDRESS.into()
        } else {
            r.address()
        },
        code_sha256: if kind == "none" {
            String::new()
        } else {
            r.rng.hex(32)
        },
        template_sha256: template.into(),
        factory: if kind == "none" {
            ZERO_ADDRESS
        } else {
            factory
        }
        .into(),
        custom_fee: if kind == "custom" {
            r.small(if swap { 30000 } else { 500000 })
        } else {
            0
        },
        dynamic: (kind == "dynamic").then(|| random_dynamic(r)),
    }
}

#[test]
fn slipstream_components_wire() {
    for seed in 0..256 {
        let mut r = Draw::new(seed);
        let d = random_dynamic(&mut r);
        check!(seed, d, dynamic, SlipstreamDynamicFee, SlipstreamDynamicFee);
        let factory = r.address();
        let mut m = random_module(&mut r, &factory, true);
        if m.kind != "none" {
            m.template_sha256 = r.rng.hex(32);
        }
        check!(seed, m, module, SlipstreamModule, SlipstreamModule);
        let a = SlipstreamOrigin {
            origin: r.address(),
            discount: r.small(500000),
            view_swap_fee: r.small(100000),
            view_unstaked_fee: r.small(1000000),
        };
        check!(seed, a, origin, SlipstreamOrigin, SlipstreamOrigin);
        let net = match seed {
            0 => i128::MIN,
            1 => i128::MAX,
            2 => 0,
            _ => i128::from_be_bytes(r.rng.bytes(16).try_into().unwrap()),
        };
        let stake = match seed {
            0 => i128::MAX,
            1 => i128::MIN,
            3 => 0,
            _ => i128::from_be_bytes(r.rng.bytes(16).try_into().unwrap()),
        };
        let t = SlipstreamTick {
            tick: match seed {
                0 => i32::MIN,
                1 => i32::MAX,
                2 => 0,
                _ => r.rng.next() as i32,
            },
            liquidity_gross: Amount(
                r.nonzero(16)
                    .0
                    .max(net.unsigned_abs().max(stake.unsigned_abs()).into()),
            ),
            liquidity_net: net.to_string(),
            staked_liquidity_net: stake.to_string(),
            fee_growth_outside0: r.amount(32),
            fee_growth_outside1: r.amount(32),
            reward_growth_outside: r.amount(32),
            tick_cumulative_outside: r.cumulative(),
            seconds_per_liquidity_outside_x128: r.amount(20),
            seconds_outside: r.u32(),
            initialized: true,
        };
        check!(seed, t, slip_tick, SlipstreamTick, SlipstreamTick);
        let initialized = r.coin();
        let obs = SlipstreamObservation {
            block_timestamp: if initialized { r.u32() } else { r.count(2) },
            tick_cumulative: if initialized {
                r.cumulative()
            } else {
                "0".into()
            },
            seconds_per_liquidity_cumulative_x128: if initialized {
                r.amount(20)
            } else {
                Amount::zero()
            },
            initialized,
        };
        check!(
            seed,
            obs,
            observation,
            SlipstreamObservation,
            SlipstreamObservation
        );
    }
}

// slipstream_context.rs:351-563 pins code templates and lock flags,
// prohibits core oracle/fees, requires a matching tick projection and
// chronological ring, and recomputes the origin views. Use the pricing
// policy only to construct valid inputs, never to encode expected bytes.
fn random_slipstream(seed: u64) -> SlipstreamState {
    let mut r = Draw::new(seed);
    let mut core = base_v3(&mut r);
    core.implementation = r.address();
    core.implementation_code_sha256 = r.rng.hex(32);
    let swap_fee_module = random_module(&mut r, &core.factory, true);
    let unstaked_fee_module = random_module(&mut r, &core.factory, false);
    let dynamic = swap_fee_module.dynamic.is_some();
    let origins: Vec<_> = (0..r.count(6) + u32::from(dynamic))
        .map(|_| SlipstreamOrigin {
            origin: r.address(),
            discount: if dynamic { r.small(500000) } else { 0 },
            view_swap_fee: 0,
            view_unstaked_fee: 0,
        })
        .collect();
    let view_origin = if dynamic {
        origins[r.count(origins.len() as u32) as usize]
            .origin
            .clone()
    } else {
        r.address()
    };
    let timestamp = r.range(0, u64::MAX / 1000);
    let observation_cardinality = 1 + r.count(7);
    let observation_index = r.count(observation_cardinality);
    let observation_cardinality_next = observation_cardinality + r.count(5);
    let mut ages = BTreeSet::new();
    while ages.len() < observation_cardinality as usize {
        ages.insert(r.count(200000));
    }
    let mut observations: Vec<_> = ages
        .into_iter()
        .rev()
        .map(|age| SlipstreamObservation {
            block_timestamp: (timestamp as u32).wrapping_sub(age),
            tick_cumulative: r.cumulative(),
            seconds_per_liquidity_cumulative_x128: r.amount(20),
            initialized: true,
        })
        .collect();
    observations.rotate_right((observation_index + 1) as usize);
    observations.extend(
        (observation_cardinality..observation_cardinality_next).map(|_| SlipstreamObservation {
            initialized: false,
            block_timestamp: r.count(2),
            tick_cumulative: "0".into(),
            seconds_per_liquidity_cumulative_x128: Amount::zero(),
        }),
    );
    let ticks = core
        .ticks
        .iter()
        .map(|t| SlipstreamTick {
            tick: t.tick,
            liquidity_gross: t.liquidity_gross.clone(),
            liquidity_net: t.liquidity_net.clone(),
            staked_liquidity_net: r.net(&t.liquidity_gross),
            fee_growth_outside0: r.amount(32),
            fee_growth_outside1: r.amount(32),
            reward_growth_outside: r.amount(32),
            tick_cumulative_outside: r.cumulative(),
            seconds_per_liquidity_outside_x128: r.amount(20),
            seconds_outside: r.u32(),
            initialized: true,
        })
        .collect();
    let staked_liquidity = if core.ticks.is_empty() {
        Amount(r.amount(16).0 % (&core.liquidity.0 + 1u8))
    } else {
        Amount((BigUint::from(1u8) << 124usize) + r.amount(15).0)
    };
    let mut s = SlipstreamState {
        max_liquidity_per_tick: max_liquidity(core.tick_spacing),
        core,
        implementation_template_sha256:
            "82642d5d25fe9bf09e9a7ef46673ca3922f4c47cbffddfc173ce4866aa65c2e4".into(),
        factory_template_sha256: "0a403e2c20be57a38c85a3d298207b1b25d3ba849dcb36b43be50c7983bb7187"
            .into(),
        token0_code_sha256: r.rng.hex(32),
        token1_code_sha256: r.rng.hex(32),
        factory_voter: r.address(),
        voter_code_sha256: slipstream_context::VOTER_RUNTIME_SHA256.into(),
        voter_gauge: r.address(),
        voter_gauge_alive: r.coin(),
        factory_default_fee: 1 + r.count(100000),
        factory_default_unstaked_fee: r.small(500000),
        factory_registered: true,
        swap_fee_module,
        unstaked_fee_module,
        origins,
        view_origin,
        view_swap_fee: 0,
        view_unstaked_fee: 0,
        raw_balance0: r.amount(32),
        raw_balance1: r.amount(32),
        fee_growth_global0: r.amount(32),
        fee_growth_global1: r.amount(32),
        reward_growth_global: r.amount(32),
        gauge_fees0: r.amount(16),
        gauge_fees1: r.amount(16),
        reward_rate: r.amount(32),
        reward_reserve: r.amount(32),
        period_finish: r.amount(32),
        rollover: r.amount(32),
        staked_liquidity,
        last_updated: r.u32(),
        gauge: r.address(),
        nft: r.address(),
        factory_registry: r.address(),
        observation_index,
        observation_cardinality,
        observation_cardinality_next,
        unlocked: true,
        ticks,
        observations: observations.into(),
        block_hash: r.hash(),
        block_number: r.wide(),
        timestamp,
        max_observations: 16 + r.count(4081),
        derived: r.coin(),
    };
    s.view_swap_fee = slipstream_context::policy::swap_fee(&s, &s.view_origin).unwrap();
    s.view_unstaked_fee = slipstream_context::policy::unstaked_fee(&s).unwrap();
    for i in 0..s.origins.len() {
        s.origins[i].view_swap_fee =
            slipstream_context::policy::swap_fee(&s, &s.origins[i].origin).unwrap();
        s.origins[i].view_unstaked_fee = s.view_unstaked_fee;
    }
    s
}
#[test]
fn slipstream_wire() {
    for seed in 0..256 {
        let s = random_slipstream(seed);
        check!(seed, s, slipstream, SlipstreamState, SlipstreamState);
    }
}

// pancake_bsc_lm.rs:51-134 requires three ordered predecessors with fixed
// templates. Only generations 2 and 3 have flags. All four tick vectors
// share indices, but storage values and migration choices are independent.
fn random_migration(seed: u64) -> PancakeBscLmState {
    let mut r = Draw::new(seed);
    let mut core = base_v3(&mut r);
    core.fee_protocol = (r.count(10001) << 16) | r.count(10001);
    let flags = |r: &mut Draw| {
        core.ticks
            .iter()
            .map(|t| PancakeBscLmFlag {
                tick: t.tick,
                migrated: r.coin(),
            })
            .collect()
    };
    let slots = |r: &mut Draw| {
        core.ticks
            .iter()
            .map(|t| {
                let (liquidity_gross, liquidity_net) = r.gross_net();
                PancakeLmTick {
                    tick: t.tick,
                    liquidity_gross,
                    liquidity_net,
                    reward_growth_outside: r.amount(32),
                }
            })
            .collect()
    };
    let flags_local = flags(&mut r);
    let predecessors = bsc::PREDECESSOR_TEMPLATES
        .iter()
        .enumerate()
        .map(|(i, digest)| PancakeBscLmPredecessor {
            address: r.address(),
            code_sha256: r.rng.hex(32),
            template_sha256: (*digest).into(),
            ticks: slots(&mut r),
            flags: if i == 0 { vec![] } else { flags(&mut r) },
        })
        .collect();
    // pancake_lm.rs:183-227,295-428 checks the product before division,
    // binds views, fee halves, full tick projections and ring cardinality.
    let pool_alloc_point = r.nonzero(16);
    let total_alloc_point = r.nonzero(16);
    let latest_period_cake_per_second = r.nonzero(16);
    let latest_period_end_time = r.amount(32);
    let master_chef = PancakeMasterChef {
        address: r.address(),
        code_sha256: r.rng.hex(32),
        template_sha256: bsc::CHEF_TEMPLATE.into(),
        cake: r.address(),
        weth: r.address(),
        position_manager: r.address(),
        pool_pid: r.nonzero(32),
        pool_address: r.address(),
        pool_token0: r.address(),
        pool_token1: r.address(),
        pool_fee: r.small(999999),
        view_reward_per_second: Amount(
            &latest_period_cake_per_second.0 * &pool_alloc_point.0 / &total_alloc_point.0,
        ),
        view_end_time: latest_period_end_time.clone(),
        pool_alloc_point,
        total_alloc_point,
        latest_period_cake_per_second,
        latest_period_end_time,
    };
    let lm = PancakeLm {
        address: r.address(),
        code_sha256: r.rng.hex(32),
        template_sha256: bsc::LM_TEMPLATE.into(),
        pool: master_chef.pool_address.clone(),
        master_chef: master_chef.address.clone(),
        reward_growth_global: r.amount(32),
        liquidity: Amount((BigUint::from(1u8) << 125usize) + r.amount(15).0),
        last_reward_timestamp: r.u32(),
        ticks: slots(&mut r),
    };
    let ticks = core
        .ticks
        .iter()
        .map(|t| PancakeLedgerTick {
            tick: t.tick,
            liquidity_gross: t.liquidity_gross.clone(),
            liquidity_net: t.liquidity_net.clone(),
            fee_growth_outside0: r.amount(32),
            fee_growth_outside1: r.amount(32),
            tick_cumulative_outside: r.cumulative(),
            seconds_per_liquidity_outside_x128: r.amount(20),
            seconds_outside: r.u32(),
            initialized: true,
        })
        .collect();
    let observation_cardinality = 1 + r.count(7);
    let observation_index = r.count(observation_cardinality);
    let observation_cardinality_next = observation_cardinality + r.count(5);
    let observations = (0..observation_cardinality_next)
        .map(|i| {
            let initialized = i == 0 || i == observation_index || r.coin();
            PancakeObservation {
                initialized,
                block_timestamp: if initialized { r.u32() } else { r.count(2) },
                tick_cumulative: if initialized {
                    r.cumulative()
                } else {
                    "0".into()
                },
                seconds_per_liquidity_cumulative_x128: if initialized {
                    r.amount(20)
                } else {
                    Amount::zero()
                },
            }
        })
        .collect();
    let raw_balance0 = r.amount(32);
    let raw_balance1 = r.amount(32);
    let ledger = PancakeLmState {
        tick: core.tick,
        fee_protocol: core.fee_protocol,
        max_liquidity_per_tick: max_liquidity(core.tick_spacing),
        core,
        pool_template_sha256: bsc::POOL_TEMPLATE.into(),
        factory_template_sha256: bsc::FACTORY_TEMPLATE.into(),
        token0_code_sha256: r.rng.hex(32),
        token1_code_sha256: r.rng.hex(32),
        factory_registered: true,
        master_chef,
        lm,
        protocol_fees0: Amount(r.amount(16).0 % (&raw_balance0.0 + 1u8)),
        protocol_fees1: Amount(r.amount(16).0 % (&raw_balance1.0 + 1u8)),
        raw_balance0,
        raw_balance1,
        fee_growth_global0: r.amount(32),
        fee_growth_global1: r.amount(32),
        observation_index,
        observation_cardinality,
        observation_cardinality_next,
        unlocked: true,
        ticks,
        observations,
        block_hash: r.hash(),
        block_number: r.wide(),
        timestamp: r.range(0, u64::MAX / 1000),
        max_observations: 16 + r.count(4081),
        derived: r.coin(),
    };
    PancakeBscLmState {
        ledger,
        initialization: r.coin(),
        flags: flags_local,
        predecessors,
    }
}
#[test]
fn bsc_wire() {
    for seed in 0..256 {
        let s = random_migration(seed);
        check!(seed, s, migration, PancakeBscLmState, PancakeBscLmState);
    }
}

#[test]
fn v3_rejections() {
    let s = (0..512)
        .map(random_v3)
        .find(|s| s.oracle.is_some() && s.swap_fees.is_some() && !s.ticks.is_empty())
        .unwrap();
    let p = wire::V3State::decode(encode(&s, v3_state).as_slice()).unwrap();
    reject!(V3State, p, b, b.sqrt_price_x96 = None, "V3_AMOUNT_REQUIRED");
    reject!(
        V3State,
        p,
        b,
        b.liquidity.as_mut().unwrap().uint256_be.pop(),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
    reject!(V3State, p, b, b.code_sha256.pop(), "V3_CODE_IDENTITY");
    reject!(
        V3State,
        p,
        b,
        b.factory_code_sha256 = vec![0; 33],
        "V3_FACTORY_CODE"
    );
    reject!(
        V3State,
        p,
        b,
        b.implementation_code_sha256 = vec![0; 31],
        "V3_IMPLEMENTATION_IDENTITY"
    );
    reject!(
        V3State,
        p,
        b,
        {
            b.factory_code_sha256.clear();
            b.factory.pop();
        },
        "V3_FACTORY_IDENTITY"
    );
    reject!(V3State, p, b, b.tick_words.clear(), "V3_STATE_LIMIT");
    reject!(
        V3State,
        p,
        b,
        b.ticks[0].liquidity_net_i128_be.pop(),
        "V3_LIQUIDITY_NET_WIDTH"
    );
    reject!(
        V3State,
        p,
        b,
        b.swap_fees.as_mut().unwrap().ticks.pop(),
        "V3_SWAP_FEE_STATE"
    );
    reject!(
        V3State,
        p,
        b,
        b.swap_fees.as_mut().unwrap().protocol_fees0 = None,
        "V3_AMOUNT_REQUIRED"
    );
    reject!(
        V3State,
        p,
        b,
        b.swap_fees.as_mut().unwrap().ticks[0]
            .fee_growth_outside1_x128
            .as_mut()
            .unwrap()
            .uint256_be
            .pop(),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
    reject!(
        V3State,
        p,
        b,
        b.oracle.as_mut().unwrap().ticks.clear(),
        "V3_ORACLE_TICKS"
    );
    reject!(
        V3State,
        p,
        b,
        b.oracle.as_mut().unwrap().observation_cardinality = 0,
        "V3_ORACLE_CARDINALITY"
    );
    reject!(
        V3State,
        p,
        b,
        b.oracle.as_mut().unwrap().latest_observation = None,
        "V3_ORACLE_LATEST_REQUIRED"
    );
    reject!(
        V3State,
        p,
        b,
        b.oracle.as_mut().unwrap().ticks[0]
            .tick_cumulative_outside
            .push(0),
        "V3_ORACLE_TICK_CUMULATIVE"
    );
    reject!(
        V3State,
        p,
        b,
        b.oracle.as_mut().unwrap().ticks[0].seconds_per_liquidity_outside_x128 = None,
        "V3_ORACLE_AMOUNT_REQUIRED"
    );
    reject!(
        V3State,
        p,
        b,
        b.oracle
            .as_mut()
            .unwrap()
            .latest_observation
            .as_mut()
            .unwrap()
            .seconds_per_liquidity_cumulative_x128
            .as_mut()
            .unwrap()
            .uint256_be
            .pop(),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
}
#[test]
fn singleton_rejections() {
    let s = (0..256)
        .map(|n| random_singleton(&mut Draw::new(n)))
        .find(|s| !s.core.ticks.is_empty())
        .unwrap();
    let p = wire::SingletonClState::decode(encode(&s, singleton_cl).as_slice()).unwrap();
    reject!(
        SingletonCLState,
        p,
        b,
        b.core = None,
        "SINGLETON_CORE_REQUIRED"
    );
    reject!(
        SingletonCLState,
        p,
        b,
        b.manager.pop(),
        "POOL_FACTORY_IDENTITY"
    );
    reject!(
        SingletonCLState,
        p,
        b,
        b.pool_id.pop(),
        "SINGLETON_WIRE_REQUIRED"
    );
    reject!(
        SingletonCLState,
        p,
        b,
        b.manager_code_sha256.push(0),
        "SINGLETON_WIRE_REQUIRED"
    );
    reject!(
        SingletonCLState,
        p,
        b,
        b.parameters = vec![0; 31],
        "SINGLETON_WIRE_REQUIRED"
    );
    reject!(
        SingletonCLState,
        p,
        b,
        b.core.as_mut().unwrap().tick_words.clear(),
        "SINGLETON_STATE_LIMIT"
    );
    reject!(
        SingletonCLState,
        p,
        b,
        b.core.as_mut().unwrap().ticks[0]
            .liquidity_net_i128_be
            .pop(),
        "SINGLETON_NET_WIDTH"
    );
    reject!(
        SingletonCLState,
        p,
        b,
        b.core.as_mut().unwrap().liquidity = None,
        "SINGLETON_AMOUNT_REQUIRED"
    );
    reject!(
        SingletonCLState,
        p,
        b,
        b.core
            .as_mut()
            .unwrap()
            .liquidity
            .as_mut()
            .unwrap()
            .uint256_be
            .pop(),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
    let p = wire::SingletonAdvancedState::decode(encode(&random_advanced(0), advanced).as_slice())
        .unwrap();
    reject!(
        SingletonAdvancedState,
        p,
        b,
        b.snapshot = None,
        "SINGLETON_STATE_REQUIRED"
    );
    reject!(
        SingletonAdvancedState,
        p,
        b,
        b.snapshot_block_hash.pop(),
        "SINGLETON_BLOCK_HASH_REQUIRED"
    );
    reject!(
        SingletonAdvancedState,
        p,
        b,
        b.currency1.pop(),
        "POOL_ADDRESS_NOT_CANONICAL"
    );
    reject!(
        SingletonAdvancedState,
        p,
        b,
        b.snapshot.as_mut().unwrap().core = None,
        "SINGLETON_CORE_REQUIRED"
    );
    reject!(
        SingletonAdvancedState,
        p,
        b,
        b.snapshot
            .as_mut()
            .unwrap()
            .core
            .as_mut()
            .unwrap()
            .tick_words
            .clear(),
        "SINGLETON_STATE_LIMIT"
    );
    reject!(
        SingletonAdvancedState,
        p,
        b,
        b.snapshot
            .as_mut()
            .unwrap()
            .core
            .as_mut()
            .unwrap()
            .sqrt_price_x96
            .as_mut()
            .unwrap()
            .uint256_be
            .push(0),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
}
#[test]
fn lfj_rejections() {
    let s = (0..256)
        .map(random_lfj)
        .find(|s| !s.bins.is_empty() && !s.oracle_samples.is_empty())
        .unwrap();
    let p = wire::LfjState::decode(encode(&s, lfj).as_slice()).unwrap();
    reject!(
        LfjState,
        p,
        b,
        b.block_number = None,
        "LFJ_WIRE_BANK_REQUIRED"
    );
    reject!(LfjState, p, b, b.timestamp = None, "LFJ_WIRE_BANK_REQUIRED");
    reject!(LfjState, p, b, b.block_hash.pop(), "LFJ_WIRE_DIGEST_WIDTH");
    reject!(
        LfjState,
        p,
        b,
        b.implementation.pop(),
        "POOL_FACTORY_IDENTITY"
    );
    reject!(
        LfjState,
        p,
        b,
        b.bins[0].reserve1 = None,
        "LFJ_WIRE_AMOUNT_REQUIRED"
    );
    reject!(
        LfjState,
        p,
        b,
        b.oracle_samples[0]
            .data
            .as_mut()
            .unwrap()
            .uint256_be
            .push(0),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
    reject!(LfjState, p, b, b.max_bins = 0, "LFJ_STATE_IDENTITY");
    reject!(
        LfjState,
        p,
        b,
        b.oracle_samples.resize(3, b.oracle_samples[0].clone()),
        "LFJ_ORACLE_SET"
    );
}
#[test]
fn infinity_wire_limits() {
    let s = (0..512)
        .map(random_infinity)
        .find(|s| s.detached_active.is_some() && !s.bins.is_empty())
        .unwrap();
    let p = wire::InfinityBinState::decode(encode(&s, infinity).as_slice()).unwrap();
    reject!(
        InfinityBinState,
        p,
        b,
        b.tree_level0 = None,
        "INFINITY_BIN_AMOUNT_REQUIRED"
    );
    reject!(
        InfinityBinState,
        p,
        b,
        b.detached_active.as_mut().unwrap().reserve0 = None,
        "INFINITY_BIN_AMOUNT_REQUIRED"
    );
    reject!(
        InfinityBinState,
        p,
        b,
        b.bins[0].total_shares.as_mut().unwrap().uint256_be.pop(),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
    reject!(
        InfinityBinState,
        p,
        b,
        b.block_hash.push(0),
        "INFINITY_BIN_BYTES"
    );
    reject!(
        InfinityBinState,
        p,
        b,
        b.manager_code_sha256.pop(),
        "INFINITY_BIN_BYTES"
    );
    reject!(
        InfinityBinState,
        p,
        b,
        b.token0_code_sha256 = vec![0; 1],
        "INFINITY_BIN_BYTES"
    );
    // Wire conversion does not validate addresses or enforce max_bins.
    let mut accepted = s;
    accepted.manager = "x".into();
    accepted.vault.clear();
    accepted.max_bins = 0;
    accepted.token0_code_sha256.clear();
    check!(0, accepted, infinity, InfinityBinState, InfinityBinState);
}
#[test]
fn slipstream_rejections() {
    let s = (0..256)
        .map(random_slipstream)
        .find(|s| s.swap_fee_module.dynamic.is_some() && !s.ticks.is_empty())
        .unwrap();
    let p = wire::SlipstreamState::decode(encode(&s, slipstream).as_slice()).unwrap();
    reject!(
        SlipstreamState,
        p,
        b,
        b.core = None,
        "SLIPSTREAM_WIRE_CORE_REQUIRED"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.derived = None,
        "SLIPSTREAM_WIRE_DERIVED_REQUIRED"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.raw_balance1 = None,
        "SLIPSTREAM_WIRE_AMOUNT_REQUIRED"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.gauge_fees1.as_mut().unwrap().uint256_be.pop(),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.block_hash.pop(),
        "SLIPSTREAM_WIRE_DIGEST_WIDTH"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.gauge.pop(),
        "POOL_ADDRESS_NOT_CANONICAL"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.swap_fee_module = None,
        "SLIPSTREAM_WIRE_SWAP_FEE_MODULE_REQUIRED"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.unstaked_fee_module.as_mut().unwrap().custom_fee = None,
        "SLIPSTREAM_WIRE_CUSTOM_FEE_REQUIRED"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.swap_fee_module.as_mut().unwrap().dynamic = None,
        "SLIPSTREAM_DYNAMIC_STATE_REQUIRED"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.swap_fee_module
            .as_mut()
            .unwrap()
            .dynamic
            .as_mut()
            .unwrap()
            .initial_fee_enabled = None,
        "SLIPSTREAM_WIRE_INITIAL_FEE_ENABLED_REQUIRED"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.origins[0].discount = None,
        "SLIPSTREAM_WIRE_DISCOUNT_REQUIRED"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.origins.clear(),
        "SLIPSTREAM_ORIGIN_SCOPE"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.ticks[0].tick = None,
        "SLIPSTREAM_WIRE_TICK_REQUIRED"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.ticks[0].staked_liquidity_net.pop(),
        "SLIPSTREAM_WIRE_SIGNED_WIDTH"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.ticks.clear(),
        "SLIPSTREAM_FULL_TICK_SET"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.observations[0].tick_cumulative.pop(),
        "SLIPSTREAM_WIRE_SIGNED_WIDTH"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.observations[0].initialized = None,
        "SLIPSTREAM_WIRE_INITIALIZED_REQUIRED"
    );
    reject!(
        SlipstreamState,
        p,
        b,
        b.observations.pop(),
        "SLIPSTREAM_OBSERVATION_SCOPE"
    );
}
#[test]
fn bsc_rejections() {
    let s = (0..256)
        .map(random_migration)
        .find(|s| !s.flags.is_empty())
        .unwrap();
    let p = wire::PancakeBscLmState::decode(encode(&s, migration).as_slice()).unwrap();
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.ledger = None,
        "BSC4_LEDGER_REQUIRED"
    );
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.ledger.as_mut().unwrap().lm = None,
        "BSC4_LM_REQUIRED"
    );
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.ledger.as_mut().unwrap().master_chef = None,
        "BSC4_CHEF_REQUIRED"
    );
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.initialization = None,
        "BSC4_INITIALIZATION_REQUIRED"
    );
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.flags[0].tick = None,
        "BSC4_FLAG_TICK_REQUIRED"
    );
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.predecessors[1].flags[0].migrated = None,
        "BSC4_FLAG_VALUE_REQUIRED"
    );
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.predecessors.pop(),
        "BSC4_MIGRATION_SCOPE"
    );
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.flags.pop(),
        "BSC4_MIGRATION_SCOPE"
    );
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.predecessors[0].address.pop(),
        "POOL_ADDRESS_NOT_CANONICAL"
    );
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.predecessors[0].code_sha256.pop(),
        "BSC4_PREDECESSOR_IDENTITY"
    );
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.predecessors[2].ticks[0]
            .liquidity_gross
            .as_mut()
            .unwrap()
            .uint256_be
            .pop(),
        "UINT256_REQUIRES_32_BE_BYTES"
    );
    reject!(
        PancakeBscLmState,
        p,
        b,
        b.predecessors[2].ticks[0].liquidity_net.pop(),
        "PANCAKE_LM_WIRE_SIGNED_WIDTH"
    );
}
