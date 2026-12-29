// Existing curve_{crypto,meta,ng}_state.rs check frozen OnlineSnapshot
// fixtures. Here we vary the submessages directly, without Pool validation.
use xone_domain::{
    curve_crypto_state::{CurveCryptoRamp, CurveCryptoState},
    curve_meta_state::{CurveMetaBasePoolState, CurveMetaState},
    curve_ng_state::{CurveNGState, Erc4626Rate, OracleRate, StlinkShares},
};
mod wire_support;
use num_bigint::BigUint;
use prost::Message;
use wire_support::*;
use xone_domain::{wire, Amount};

// Local to one seed. Draw each field separately and retry collisions (including
// zero and max), so a swap cannot disappear behind equal numeric values.
struct Sample {
    rng: SplitMix64,
    amounts: Vec<Amount>,
    longs: Vec<u64>,
    ints: Vec<u32>,
}

impl Sample {
    fn new(seed: u64) -> Self {
        Self {
            rng: SplitMix64::new(seed.wrapping_mul(0xd6e8_feb8_6659_fd93)),
            amounts: vec![],
            longs: vec![],
            ints: vec![],
        }
    }
    fn bit(&mut self) -> bool {
        self.rng.next() & 1 != 0
    }
    fn count(&mut self) -> usize {
        (self.rng.next() % 6) as usize
    }
    fn address(&mut self) -> String {
        format!("0x{}", self.rng.hex(20))
    }
    fn hash(&mut self) -> String {
        format!("0x{}", self.rng.hex(32))
    }
    fn amount(&mut self) -> Amount {
        loop {
            let n = match self.rng.next() % 34 {
                0 => BigUint::from(0u8),
                33 => BigUint::from_bytes_be(&[255; 32]),
                len => BigUint::from_bytes_be(&self.rng.bytes(len as usize)),
            };
            let a = Amount(n);
            if !self.amounts.contains(&a) {
                self.amounts.push(a.clone());
                return a;
            }
        }
    }
    fn amounts(&mut self) -> Vec<Amount> {
        (0..self.count()).map(|_| self.amount()).collect()
    }
    fn long(&mut self) -> u64 {
        loop {
            let n = match self.rng.next() % 10 {
                0 => 0,
                1 => u64::MAX,
                bytes => self.rng.next() >> (8 * (9 - bytes)),
            };
            if !self.longs.contains(&n) {
                self.longs.push(n);
                return n;
            }
        }
    }
    fn int(&mut self) -> u32 {
        loop {
            let n = match self.rng.next() % 6 {
                0 => 0,
                1 => u32::MAX,
                bytes => (self.rng.next() as u32) >> (8 * (5 - bytes)),
            };
            if !self.ints.contains(&n) {
                self.ints.push(n);
                return n;
            }
        }
    }
}

// common/protoc/proto/dex/v1/state.proto:4. Independent big-endian
// padding via wire_support, including an explicit 32-byte zero.
fn money(tag: u32, a: &Amount) -> Vec<u8> {
    field_message(tag, &field_bytes(1, &amount(&a.0.to_string())))
}
fn repeated(out: &mut Vec<u8>, tag: u32, values: &[Amount]) {
    for a in values {
        out.extend(money(tag, a));
    }
}
fn scalar(out: &mut Vec<u8>, tag: u32, value: u64) {
    if value != 0 {
        out.extend(field_varint(tag, value));
    }
}
fn raw(out: &mut Vec<u8>, tag: u32, s: &str) {
    if !s.is_empty() {
        out.extend(field_bytes(tag, &hex_bytes(s.trim_start_matches("0x"))));
    }
}

macro_rules! check_wire {
    ($state:ident, $message:ident, $s:expr, $encode:expr, $seed:expr) => {{
        let s = $s;
        let expected = $encode(&s);
        let actual = s.to_proto().unwrap().encode_to_vec();
        assert_eq!(
            actual,
            expected,
            "{} encode seed {}",
            stringify!($state),
            $seed
        );
        let decoded = wire::$message::decode(expected.as_slice()).unwrap();
        assert_eq!(
            $state::from_proto(decoded),
            Ok(s),
            "{} decode seed {}",
            stringify!($state),
            $seed
        );
    }};
}

fn crypto(r: &mut Sample) -> CurveCryptoState {
    CurveCryptoState {
        gamma: r.amount(),
        out_fee: r.amount(),
        fee_gamma: r.amount(),
        allowed_extra_profit: r.amount(),
        adjustment_step: r.amount(),
        ma_half_time: r.long(),
        invariant: r.amount(),
        price_scale: r.amount(),
        price_oracle: r.amount(),
        last_prices: r.amount(),
        last_prices_timestamp: r.long(),
        xcp_profit: r.amount(),
        xcp_profit_a: r.amount(),
        virtual_price: r.amount(),
        not_adjusted: r.bit(),
        future_a_gamma_time: r.long(),
        lp_token: r.address(),
        lp_token_code_sha256: r.rng.hex(32),
        total_supply: r.amount(),
        admin_receiver: r.address(),
        admin_receiver_balance: r.amount(),
        raw_balances: r.amounts(),
        timestamp: r.long(),
        block_number: r.long(),
        block_hash: r.hash(),
        ramp: r.bit().then(|| CurveCryptoRamp {
            initial_amp: r.amount(),
            initial_gamma: r.amount(),
            initial_time: r.long(),
        }),
    }
}

// state.proto:442-456
fn encode_crypto(s: &CurveCryptoState) -> Vec<u8> {
    let mut o = money(1, &s.gamma);
    o.extend(money(2, &s.out_fee));
    o.extend(money(3, &s.fee_gamma));
    o.extend(money(4, &s.allowed_extra_profit));
    o.extend(money(5, &s.adjustment_step));
    scalar(&mut o, 6, s.ma_half_time);
    o.extend(money(7, &s.invariant));
    o.extend(money(8, &s.price_scale));
    o.extend(money(9, &s.price_oracle));
    o.extend(money(10, &s.last_prices));
    scalar(&mut o, 11, s.last_prices_timestamp);
    o.extend(money(12, &s.xcp_profit));
    o.extend(money(13, &s.xcp_profit_a));
    o.extend(money(14, &s.virtual_price));
    scalar(&mut o, 15, s.not_adjusted.into());
    scalar(&mut o, 16, s.future_a_gamma_time);
    o.extend(field_string(17, &s.lp_token));
    raw(&mut o, 18, &s.lp_token_code_sha256);
    o.extend(money(19, &s.total_supply));
    o.extend(field_string(20, &s.admin_receiver));
    o.extend(money(21, &s.admin_receiver_balance));
    repeated(&mut o, 22, &s.raw_balances);
    scalar(&mut o, 23, s.timestamp);
    scalar(&mut o, 24, s.block_number);
    raw(&mut o, 25, &s.block_hash);
    if let Some(r) = &s.ramp {
        let mut b = money(1, &r.initial_amp);
        b.extend(money(2, &r.initial_gamma));
        scalar(&mut b, 3, r.initial_time);
        o.extend(field_message(26, &b));
    }
    o
}

fn meta(r: &mut Sample) -> CurveMetaState {
    CurveMetaState {
        base_pool: r.address(),
        base_pool_code_sha256: r.rng.hex(32),
        base_virtual_price: r.amount(),
        stored_balances: r.amounts(),
        admin_balances: r.amounts(),
        timestamp: r.long(),
        block_number: r.long(),
        block_hash: r.hash(),
        implementation: r.address(),
        implementation_code_sha256: r.rng.hex(32),
        base_pool_state: r.bit().then(|| CurveMetaBasePoolState {
            balances: r.amounts(),
            admin_balances: r.amounts(),
            rates: r.amounts(),
            amplification: r.amount(),
            fee: r.long(),
            admin_fee: r.long(),
            total_supply: r.amount(),
        }),
    }
}

// state.proto:425-439
fn encode_meta(s: &CurveMetaState) -> Vec<u8> {
    let mut o = field_string(1, &s.base_pool);
    raw(&mut o, 2, &s.base_pool_code_sha256);
    o.extend(money(3, &s.base_virtual_price));
    repeated(&mut o, 4, &s.stored_balances);
    repeated(&mut o, 5, &s.admin_balances);
    scalar(&mut o, 6, s.timestamp);
    scalar(&mut o, 7, s.block_number);
    raw(&mut o, 8, &s.block_hash);
    o.extend(field_string(9, &s.implementation));
    raw(&mut o, 10, &s.implementation_code_sha256);
    if let Some(b) = &s.base_pool_state {
        let mut v = vec![];
        repeated(&mut v, 1, &b.balances);
        repeated(&mut v, 2, &b.admin_balances);
        repeated(&mut v, 3, &b.rates);
        v.extend(money(4, &b.amplification));
        scalar(&mut v, 5, b.fee);
        scalar(&mut v, 6, b.admin_fee);
        v.extend(money(7, &b.total_supply));
        o.extend(field_message(11, &v));
    }
    o
}

fn ng(r: &mut Sample) -> CurveNGState {
    CurveNGState {
        stored_balances: r.amounts(),
        admin_balances: r.amounts(),
        last_prices_packed: r.amounts(),
        last_d_packed: r.amount(),
        ma_last_time: r.amount(),
        ma_exp_time: r.long(),
        d_ma_time: r.long(),
        timestamp: r.long(),
        block_number: r.long(),
        block_hash: r.hash(),
        offpeg_fee_multiplier: r.amount(),
        erc4626_rates: (0..r.count())
            .map(|_| Erc4626Rate {
                token_index: r.int(),
                underlying_token: r.address(),
                underlying_code_sha256: r.rng.hex(32),
                share_decimals: r.int(),
                underlying_decimals: r.int(),
                converted_assets: r.amount(),
            })
            .collect(),
        // to_proto validates oracle identity and selector, not decimal ranges.
        oracle_rates: (0..r.count())
            .map(|_| OracleRate {
                token_index: r.int(),
                provider: r.address(),
                provider_code_sha256: r.rng.hex(32),
                selector: format!("0x{}", r.rng.hex(4)),
                token_decimals: r.int(),
                observed_rate: r.amount(),
            })
            .collect(),
        rebasing_token_indices: (0..r.count()).map(|_| r.int()).collect(),
        live_balances: r.amounts(),
        stlink_shares: r.bit().then(|| StlinkShares {
            token_index: r.int(),
            pool_shares: r.amount(),
            total_shares: r.amount(),
            total_staked: r.amount(),
        }),
    }
}

// state.proto:387-414, 828-835. Optional uint32 fields retain explicit zeros.
fn encode_ng(s: &CurveNGState) -> Vec<u8> {
    let mut o = vec![];
    repeated(&mut o, 1, &s.stored_balances);
    repeated(&mut o, 2, &s.admin_balances);
    repeated(&mut o, 3, &s.last_prices_packed);
    o.extend(money(4, &s.last_d_packed));
    o.extend(money(5, &s.ma_last_time));
    scalar(&mut o, 6, s.ma_exp_time);
    scalar(&mut o, 7, s.d_ma_time);
    scalar(&mut o, 8, s.timestamp);
    scalar(&mut o, 9, s.block_number);
    raw(&mut o, 10, &s.block_hash);
    o.extend(money(11, &s.offpeg_fee_multiplier));
    for r in &s.erc4626_rates {
        let mut v = field_varint(1, r.token_index.into());
        v.extend(field_string(2, &r.underlying_token));
        raw(&mut v, 3, &r.underlying_code_sha256);
        v.extend(field_varint(4, r.share_decimals.into()));
        v.extend(field_varint(5, r.underlying_decimals.into()));
        v.extend(money(6, &r.converted_assets));
        o.extend(field_message(12, &v));
    }
    for r in &s.oracle_rates {
        let mut v = field_varint(1, r.token_index.into());
        v.extend(field_string(2, &r.provider));
        raw(&mut v, 3, &r.provider_code_sha256);
        raw(&mut v, 4, &r.selector);
        v.extend(field_varint(5, r.token_decimals.into()));
        v.extend(money(6, &r.observed_rate));
        o.extend(field_message(13, &v));
    }
    if !s.rebasing_token_indices.is_empty() {
        let packed: Vec<u8> = s
            .rebasing_token_indices
            .iter()
            .flat_map(|&i| varint(i.into()))
            .collect();
        o.extend(field_bytes(14, &packed));
    }
    repeated(&mut o, 15, &s.live_balances);
    if let Some(t) = &s.stlink_shares {
        let mut v = field_varint(1, t.token_index.into());
        v.extend(money(2, &t.pool_shares));
        v.extend(money(3, &t.total_shares));
        v.extend(money(4, &t.total_staked));
        o.extend(field_message(16, &v));
    }
    o
}

#[test]
fn crypto_wire() {
    let mut ramps = 0;
    let mut empty = false;
    for seed in 0..1024 {
        let s = crypto(&mut Sample::new(seed));
        ramps += usize::from(s.ramp.is_some());
        empty |= s.raw_balances.is_empty();
        check_wire!(CurveCryptoState, CurveCryptoState, s, encode_crypto, seed);
    }
    assert!(empty && ramps >= 200 && 1024 - ramps >= 200);
}
#[test]
fn meta_wire() {
    let mut bases = 0;
    let mut empty = [false; 5];
    for seed in 0..1024 {
        let s = meta(&mut Sample::new(seed));
        empty[0] |= s.stored_balances.is_empty();
        empty[1] |= s.admin_balances.is_empty();
        if let Some(b) = &s.base_pool_state {
            bases += 1;
            empty[2] |= b.balances.is_empty();
            empty[3] |= b.admin_balances.is_empty();
            empty[4] |= b.rates.is_empty();
        }
        check_wire!(CurveMetaState, CurveMetaState, s, encode_meta, seed);
    }
    assert!(empty.into_iter().all(|v| v));
    assert!(bases >= 200 && 1024 - bases >= 200);
}
#[test]
fn ng_wire() {
    let mut shares = 0;
    let mut empty = [false; 7];
    let mut packed_zero = false;
    let mut packed_max = false;
    for seed in 0..1024 {
        let s = ng(&mut Sample::new(seed));
        shares += usize::from(s.stlink_shares.is_some());
        empty[0] |= s.stored_balances.is_empty();
        empty[1] |= s.admin_balances.is_empty();
        empty[2] |= s.last_prices_packed.is_empty();
        empty[3] |= s.erc4626_rates.is_empty();
        empty[4] |= s.oracle_rates.is_empty();
        empty[5] |= s.rebasing_token_indices.is_empty();
        empty[6] |= s.live_balances.is_empty();
        packed_zero |= s.rebasing_token_indices.contains(&0);
        packed_max |= s.rebasing_token_indices.contains(&u32::MAX);
        check_wire!(CurveNGState, CurveNgState, s, encode_ng, seed);
    }
    assert!(empty.into_iter().all(|v| v));
    assert!(shares >= 200 && 1024 - shares >= 200);
    assert!(packed_zero && packed_max);
}

// Change one field of a hand-built message, descending through the first
// matching child for repeated messages. None removes the field entirely.
fn edit(input: &[u8], path: &[u32], replacement: Option<Vec<u8>>) -> Vec<u8> {
    let mut fields = decode_fields(input);
    let i = fields
        .iter()
        .position(|f| f.number == path[0])
        .unwrap_or_else(|| panic!("missing test field {path:?}"));
    if path.len() > 1 {
        fields[i].value = edit(&fields[i].value, &path[1..], replacement);
    } else if let Some(value) = replacement {
        assert_eq!(fields[i].wire_type, 2);
        fields[i].value = value;
    } else {
        fields.remove(i);
    }
    let mut out = vec![];
    for f in fields {
        if f.wire_type == 0 {
            out.extend(key(f.number, 0));
            out.extend(f.value);
        } else {
            out.extend(field_bytes(f.number, &f.value));
        }
    }
    out
}

struct Cases<'a> {
    bytes: Vec<u8>,
    error: &'a dyn Fn(&[u8]) -> String,
}
impl Cases<'_> {
    fn reject(&self, path: &[u32], value: Option<Vec<u8>>, code: &str) {
        let bytes = edit(&self.bytes, path, value);
        assert_eq!((self.error)(&bytes), code, "field {path:?}");
    }
    fn required(&self, paths: &[&[u32]], code: &str) {
        for path in paths {
            self.reject(path, None, code);
        }
    }
    fn widths(&self, paths: &[&[u32]], width: usize, code: &str) {
        for path in paths {
            for n in [width - 1, width + 1] {
                self.reject(path, Some(vec![0x55; n]), code);
            }
        }
    }
    fn amounts(&self, paths: &[&[u32]]) {
        for path in paths {
            let mut p = path.to_vec();
            p.push(1);
            self.widths(&[&p], 32, "UINT256_REQUIRES_32_BE_BYTES");
            self.reject(&p, None, "UINT256_REQUIRES_32_BE_BYTES");
        }
    }
}

#[test]
fn crypto_rejections_and_permissive_fields() {
    let mut s = (0..1024)
        .map(|i| crypto(&mut Sample::new(i)))
        .find(|s| s.ramp.is_some() && s.raw_balances.len() == 1)
        .unwrap();
    // Wire accepts one balance and arbitrary address strings.
    s.lp_token = "0x01".into();
    s.admin_receiver = "x".into();
    let c = Cases {
        bytes: encode_crypto(&s),
        error: &|b| {
            CurveCryptoState::from_proto(wire::CurveCryptoState::decode(b).unwrap())
                .unwrap_err()
                .0
        },
    };
    assert_eq!(
        CurveCryptoState::from_proto(wire::CurveCryptoState::decode(c.bytes.as_slice()).unwrap())
            .unwrap(),
        s
    );
    let required: &[&[u32]] = &[
        &[1],
        &[2],
        &[3],
        &[4],
        &[5],
        &[7],
        &[8],
        &[9],
        &[10],
        &[12],
        &[13],
        &[14],
        &[19],
        &[21],
        &[26, 1],
        &[26, 2],
    ];
    c.required(required, "CURVE_CRYPTO_AMOUNT_REQUIRED");
    c.amounts(required);
    c.amounts(&[&[22]]);
    c.required(&[&[18], &[25]], "CURVE_CRYPTO_BYTES_WIDTH");
    c.widths(&[&[18], &[25]], 32, "CURVE_CRYPTO_BYTES_WIDTH");
    s.block_hash.pop();
    assert_eq!(s.to_proto().unwrap_err().0, "CURVE_CRYPTO_BYTES_WIDTH");
}

#[test]
fn meta_rejections_and_permissive_fields() {
    let mut s = (0..1024)
        .map(|i| meta(&mut Sample::new(i)))
        .find(|s| {
            !s.stored_balances.is_empty()
                && !s.admin_balances.is_empty()
                && s.base_pool_state.as_ref().is_some_and(|b| {
                    b.balances.len() == 1 && !b.admin_balances.is_empty() && !b.rates.is_empty()
                })
        })
        .unwrap();
    s.base_pool = "bad".into();
    s.implementation = "0x00".into();
    let c = Cases {
        bytes: encode_meta(&s),
        error: &|b| {
            CurveMetaState::from_proto(wire::CurveMetaState::decode(b).unwrap())
                .unwrap_err()
                .0
        },
    };
    // Base pool arity and addresses are checked outside from_proto.
    assert_eq!(
        CurveMetaState::from_proto(wire::CurveMetaState::decode(c.bytes.as_slice()).unwrap())
            .unwrap(),
        s
    );
    c.required(&[&[3], &[11, 4], &[11, 7]], "CURVE_META_AMOUNT_REQUIRED");
    c.amounts(&[
        &[3],
        &[4],
        &[5],
        &[11, 1],
        &[11, 2],
        &[11, 3],
        &[11, 4],
        &[11, 7],
    ]);
    let hashes: &[&[u32]] = &[&[2], &[8], &[10]];
    c.required(hashes, "CURVE_META_BYTES_WIDTH");
    c.widths(hashes, 32, "CURVE_META_BYTES_WIDTH");
    s.implementation_code_sha256.push_str("ff");
    assert_eq!(s.to_proto().unwrap_err().0, "CURVE_META_BYTES_WIDTH");
}

#[test]
fn ng_rejections_and_permissive_fields() {
    let mut s = (0..1024)
        .map(|i| ng(&mut Sample::new(i)))
        .find(|s| {
            s.stlink_shares.is_some()
                && !s.erc4626_rates.is_empty()
                && !s.oracle_rates.is_empty()
                && !s.live_balances.is_empty()
                && !s.last_prices_packed.is_empty()
                && !s.stored_balances.is_empty()
                && !s.admin_balances.is_empty()
                && s.stored_balances.len() != s.admin_balances.len()
        })
        .unwrap();
    s.erc4626_rates[0].underlying_token = "bad".into();
    s.oracle_rates[0].provider = "0x01".into();
    let c = Cases {
        bytes: encode_ng(&s),
        error: &|b| {
            CurveNGState::from_proto(wire::CurveNgState::decode(b).unwrap())
                .unwrap_err()
                .0
        },
    };
    // Decoding preserves mismatched lengths and short addresses even though
    // the encoder validates oracle providers.
    assert_eq!(
        CurveNGState::from_proto(wire::CurveNgState::decode(c.bytes.as_slice()).unwrap()).unwrap(),
        s
    );
    let required: &[&[u32]] = &[
        &[4],
        &[5],
        &[11],
        &[12, 6],
        &[13, 6],
        &[16, 2],
        &[16, 3],
        &[16, 4],
    ];
    c.required(required, "CURVE_NG_AMOUNT_REQUIRED");
    c.amounts(required);
    c.amounts(&[&[1], &[2], &[3], &[15]]);
    c.required(&[&[10]], "CURVE_NG_BLOCK_HASH");
    c.widths(&[&[10]], 32, "CURVE_NG_BLOCK_HASH");
    c.required(
        &[&[12, 1], &[12, 3], &[12, 4], &[12, 5]],
        "CURVE_NG_ERC4626_WIRE",
    );
    c.widths(&[&[12, 3]], 32, "CURVE_NG_ERC4626_WIRE");
    c.required(
        &[&[13, 1], &[13, 3], &[13, 4], &[13, 5]],
        "CURVE_NG_ORACLE_WIRE",
    );
    c.widths(&[&[13, 3]], 32, "CURVE_NG_ORACLE_WIRE");
    c.widths(&[&[13, 4]], 4, "CURVE_NG_ORACLE_WIRE");
    c.required(&[&[16, 1]], "CURVE_NG_STLINK_WIRE");
    assert_eq!(s.to_proto().unwrap_err().0, "POOL_FACTORY_IDENTITY");
    s.oracle_rates[0].provider = format!("0x{}", "55".repeat(20));
    s.oracle_rates[0].selector.push_str("ab");
    assert_eq!(s.to_proto().unwrap_err().0, "CURVE_NG_ORACLE_IDENTITY");
    s.oracle_rates[0].provider_code_sha256.push_str("ff");
    assert_eq!(s.to_proto().unwrap_err().0, "POOL_CODE_IDENTITY");
    s.erc4626_rates[0].underlying_code_sha256.clear();
    assert_eq!(s.to_proto().unwrap_err().0, "CURVE_NG_ERC4626_IDENTITY");
}
