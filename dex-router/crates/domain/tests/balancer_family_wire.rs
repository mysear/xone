// Existing five_family_wire.rs and managed_fee_state.rs exercise frozen
// snapshots. Test individual messages and combinations outside Pool validation.
use xone_domain::{
    managed_fee_state::BalancerManagedState,
    multi_asset::{
        BalancerComposableV6RateCache, BalancerComposableV6State, MultiAsset, MultiAssetState,
    },
    stable::StableState,
    weighted::WeightedState,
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
            rng: SplitMix64::new(seed.wrapping_mul(0x517c_c1b7_2722_0a95)),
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

fn stable(r: &mut Sample) -> StableState {
    // The two balances have one presence constraint in both directions.
    let both = r.bit();
    StableState {
        code_sha256: r.rng.hex(32),
        implementation: if r.bit() { r.address() } else { String::new() },
        implementation_code_sha256: if r.bit() {
            r.rng.hex(32)
        } else {
            String::new()
        },
        factory: if r.bit() { r.address() } else { String::new() },
        factory_code_sha256: if r.bit() {
            r.rng.hex(32)
        } else {
            String::new()
        },
        vault: if r.bit() { r.address() } else { String::new() },
        vault_code_sha256: if r.bit() {
            r.rng.hex(32)
        } else {
            String::new()
        },
        pool_id: if r.bit() { r.hash() } else { String::new() },
        rate0: r.amount(),
        rate1: r.amount(),
        amplification: r.amount(),
        admin_fee: r.long(),
        max_iterations: r.int(),
        raw_balance0: both.then(|| r.amount()),
        raw_balance1: both.then(|| r.amount()),
    }
}

// state.proto:51-57
fn encode_stable(s: &StableState) -> Vec<u8> {
    let mut o = vec![];
    raw(&mut o, 1, &s.code_sha256);
    for (n, addr, digest) in [
        (2, &s.implementation, &s.implementation_code_sha256),
        (4, &s.factory, &s.factory_code_sha256),
        (6, &s.vault, &s.vault_code_sha256),
    ] {
        if !addr.is_empty() {
            o.extend(field_string(n, addr));
        }
        raw(&mut o, n + 1, digest);
    }
    raw(&mut o, 8, &s.pool_id);
    o.extend(money(9, &s.rate0));
    o.extend(money(10, &s.rate1));
    o.extend(money(11, &s.amplification));
    scalar(&mut o, 12, s.admin_fee);
    scalar(&mut o, 13, s.max_iterations.into());
    if let Some(a) = &s.raw_balance0 {
        o.extend(money(20, a));
    }
    if let Some(a) = &s.raw_balance1 {
        o.extend(money(21, a));
    }
    o
}

fn weighted(r: &mut Sample) -> WeightedState {
    WeightedState {
        code_sha256: r.rng.hex(32),
        vault: r.address(),
        vault_code_sha256: r.rng.hex(32),
        pool_id: r.hash(),
        scaling0: r.amount(),
        scaling1: r.amount(),
        weight0: r.amount(),
        weight1: r.amount(),
        token0_code_sha256: r.rng.hex(32),
        token1_code_sha256: r.rng.hex(32),
    }
}

// state.proto:326-337
fn encode_weighted(s: &WeightedState) -> Vec<u8> {
    let mut o = vec![];
    raw(&mut o, 1, &s.code_sha256);
    o.extend(field_string(2, &s.vault));
    raw(&mut o, 3, &s.vault_code_sha256);
    raw(&mut o, 4, &s.pool_id);
    o.extend(money(5, &s.scaling0));
    o.extend(money(6, &s.scaling1));
    o.extend(money(7, &s.weight0));
    o.extend(money(8, &s.weight1));
    raw(&mut o, 9, &s.token0_code_sha256);
    raw(&mut o, 10, &s.token1_code_sha256);
    o
}

fn managed(r: &mut Sample) -> BalancerManagedState {
    BalancerManagedState {
        total_supply: r.amount(),
        protocol_swap_fee: r.amount(),
        management_swap_fee: r.amount(),
        owner: r.address(),
        protocol_collector: r.address(),
        owner_balance: r.amount(),
        protocol_collector_balance: r.amount(),
        timestamp: r.long(),
        block_number: r.long(),
        block_hash: r.hash(),
    }
}

// state.proto:417-422
fn encode_managed(s: &BalancerManagedState) -> Vec<u8> {
    let mut o = money(1, &s.total_supply);
    o.extend(money(2, &s.protocol_swap_fee));
    o.extend(money(3, &s.management_swap_fee));
    o.extend(field_string(4, &s.owner));
    o.extend(field_string(5, &s.protocol_collector));
    o.extend(money(6, &s.owner_balance));
    o.extend(money(7, &s.protocol_collector_balance));
    scalar(&mut o, 8, s.timestamp);
    scalar(&mut o, 9, s.block_number);
    raw(&mut o, 10, &s.block_hash);
    o
}

fn composable(r: &mut Sample) -> BalancerComposableV6State {
    BalancerComposableV6State {
        total_supply: r.amount(),
        last_join_exit_amp: r.amount(),
        last_join_exit_invariant: r.amount(),
        protocol_swap_fee: r.amount(),
        protocol_yield_fee: r.amount(),
        fee_collector: r.address(),
        collector_bpt: r.amount(),
        yield_exempt: r.bit(),
        rate_caches: (0..r.count())
            .map(|_| BalancerComposableV6RateCache {
                token_index: r.int(),
                provider: r.address(),
                provider_code_sha256: r.rng.hex(32),
                current: r.amount(),
                old: r.amount(),
                duration: r.int(),
                expires: r.int(),
                observed_refresh_rate: r.bit().then(|| r.amount()),
            })
            .collect(),
        rate_snapshot_timestamp: r.bit().then(|| r.long()),
    }
}

// state.proto:352-374. Explicit false, duration/expires zero and a present
// timestamp of zero must keep their tags. token_index has no presence bit.
fn encode_composable(s: &BalancerComposableV6State) -> Vec<u8> {
    let mut o = money(1, &s.total_supply);
    o.extend(money(2, &s.last_join_exit_amp));
    o.extend(money(3, &s.last_join_exit_invariant));
    o.extend(money(4, &s.protocol_swap_fee));
    o.extend(money(5, &s.protocol_yield_fee));
    o.extend(field_string(6, &s.fee_collector));
    o.extend(money(7, &s.collector_bpt));
    o.extend(field_varint(8, s.yield_exempt.into()));
    for c in &s.rate_caches {
        let mut b = vec![];
        scalar(&mut b, 1, c.token_index.into());
        b.extend(field_string(2, &c.provider));
        raw(&mut b, 3, &c.provider_code_sha256);
        b.extend(money(4, &c.current));
        b.extend(money(5, &c.old));
        b.extend(field_varint(6, c.duration.into()));
        b.extend(field_varint(7, c.expires.into()));
        if let Some(a) = &c.observed_refresh_rate {
            b.extend(money(8, a));
        }
        o.extend(field_message(9, &b));
    }
    if let Some(t) = s.rate_snapshot_timestamp {
        o.extend(field_varint(10, t));
    }
    o
}

// Reuse only the independently encoded child bodies from curve_*_state.rs
// and managed_v2_wire_golden.rs. The Curve codecs have their own randomized
// tests. Managed V2 internals are outside multi_asset.rs. Extract by hand:
// OnlineSnapshot.pools=2 / PoolState.multi_asset=28 (state.proto:249,228).
// Split at the timestamp so even these children vary independently per seed.
struct Child<T> {
    state: T,
    before: Vec<u8>,
    after: Vec<u8>,
    timestamp_tag: u32,
}
impl<T: serde::de::DeserializeOwned> Child<T> {
    fn load(json: &str, name: &str, tag: u32, timestamp_tag: u32) -> Self {
        let f: serde_json::Value = serde_json::from_str(json).unwrap();
        let state =
            serde_json::from_value(f["snapshot"]["pools"][0]["multi_asset"][name].clone()).unwrap();
        let snapshot = decode_fields(&hex_bytes(f["protobuf_hex"].as_str().unwrap()));
        let pool = decode_fields(field(&snapshot, 2)[0]);
        let multi = decode_fields(field(&pool, 28)[0]);
        let body = field(&multi, tag)[0];
        let fields = decode_fields(body);
        let i = fields
            .iter()
            .position(|f| f.number == timestamp_tag)
            .unwrap();
        let before = join_fields(&fields[..i]);
        let after = join_fields(&fields[i + 1..]);
        Self {
            state,
            before,
            after,
            timestamp_tag,
        }
    }
    fn encode(&self, timestamp: u64, optional: bool) -> Vec<u8> {
        let mut b = self.before.clone();
        if optional || timestamp != 0 {
            b.extend(field_varint(self.timestamp_tag, timestamp));
        }
        b.extend(&self.after);
        b
    }
}
struct Children {
    ng: Child<xone_domain::curve_ng_state::CurveNGState>,
    meta: Child<xone_domain::curve_meta_state::CurveMetaState>,
    crypto: Child<xone_domain::curve_crypto_state::CurveCryptoState>,
    v2: Child<xone_domain::managed_v2_state::BalancerManagedV2State>,
}
impl Children {
    fn load() -> Self {
        // Timestamp tags from state.proto:391,428,454,543 respectively.
        Self {
            ng: Child::load(
                include_str!("../../../test/contracts/curve-ng-service-wire.json"),
                "curve_ng",
                9,
                8,
            ),
            meta: Child::load(
                include_str!("../../../test/contracts/curve-meta-wire.json"),
                "curve_meta",
                11,
                6,
            ),
            crypto: Child::load(
                include_str!("../../../test/contracts/curve-crypto-ramp-wire.json"),
                "curve_crypto",
                12,
                23,
            ),
            v2: Child::load(
                include_str!("../../../test/contracts/managed-v2-aum-wire.json"),
                "managed_v2",
                13,
                1,
            ),
        }
    }
}
fn multi(r: &mut Sample, children: &Children) -> MultiAssetState {
    MultiAssetState {
        code_sha256: r.rng.hex(32),
        vault: r.address(),
        vault_code_sha256: if r.bit() {
            r.rng.hex(32)
        } else {
            String::new()
        },
        pool_id: if r.bit() { r.hash() } else { String::new() },
        assets: (0..r.count())
            .map(|_| MultiAsset {
                token: r.address(),
                balance: r.amount(),
                scaling: r.amount(),
                code_sha256: r.rng.hex(32),
            })
            .collect(),
        weights: r.amounts(),
        amplification: r.amount(),
        admin_fee: r.long(),
        curve_ng: r.bit().then(|| {
            let mut s = children.ng.state.clone();
            s.timestamp = r.long();
            s
        }),
        managed_fees: r.bit().then(|| managed(r)),
        curve_meta: r.bit().then(|| {
            let mut s = children.meta.state.clone();
            s.timestamp = r.long();
            s
        }),
        curve_crypto: r.bit().then(|| {
            let mut s = children.crypto.state.clone();
            s.timestamp = r.long();
            s
        }),
        managed_v2: r.bit().then(|| {
            let mut s = children.v2.state.clone();
            // managed_v2_state.rs:145,276: milliseconds must fit u64 and
            // this unscheduled snapshot must be past both gradual changes.
            let min = s.gradual_fee_end.max(s.gradual_weight_end);
            s.timestamp = min + r.rng.next() % (u64::MAX / 1000 - min + 1);
            s
        }),
        composable_v6: r.bit().then(|| composable(r)),
    }
}

// state.proto:341-350
fn encode_multi(s: &MultiAssetState, c: &Children) -> Vec<u8> {
    let mut o = vec![];
    raw(&mut o, 1, &s.code_sha256);
    o.extend(field_string(2, &s.vault));
    raw(&mut o, 3, &s.vault_code_sha256);
    raw(&mut o, 4, &s.pool_id);
    for a in &s.assets {
        let mut b = field_string(1, &a.token);
        b.extend(money(2, &a.balance));
        b.extend(money(3, &a.scaling));
        raw(&mut b, 4, &a.code_sha256);
        o.extend(field_message(5, &b));
    }
    repeated(&mut o, 6, &s.weights);
    o.extend(money(7, &s.amplification));
    scalar(&mut o, 8, s.admin_fee);
    if let Some(v) = &s.curve_ng {
        o.extend(field_message(9, &c.ng.encode(v.timestamp, false)));
    }
    if let Some(v) = &s.managed_fees {
        o.extend(field_message(10, &encode_managed(v)));
    }
    if let Some(v) = &s.curve_meta {
        o.extend(field_message(11, &c.meta.encode(v.timestamp, false)));
    }
    if let Some(v) = &s.curve_crypto {
        o.extend(field_message(12, &c.crypto.encode(v.timestamp, false)));
    }
    if let Some(v) = &s.managed_v2 {
        o.extend(field_message(13, &c.v2.encode(v.timestamp, true)));
    }
    if let Some(v) = &s.composable_v6 {
        o.extend(field_message(14, &encode_composable(v)));
    }
    o
}

#[test]
fn stable_wire() {
    let mut pairs = 0;
    for seed in 0..1024 {
        let s = stable(&mut Sample::new(seed));
        pairs += usize::from(s.raw_balance0.is_some() && s.raw_balance1.is_some());
        check_wire!(StableState, StableState, s, encode_stable, seed);
    }
    assert!(pairs >= 200 && 1024 - pairs >= 200);
}
#[test]
fn weighted_wire() {
    for seed in 0..1024 {
        check_wire!(
            WeightedState,
            WeightedState,
            weighted(&mut Sample::new(seed)),
            encode_weighted,
            seed
        );
    }
}
#[test]
fn managed_wire() {
    for seed in 0..1024 {
        check_wire!(
            BalancerManagedState,
            BalancerManagedState,
            managed(&mut Sample::new(seed)),
            encode_managed,
            seed
        );
    }
}
#[test]
fn multi_wire() {
    let children = Children::load();
    let mut seen = [false; 64];
    let mut empty = [false; 3];
    let mut v6 = 0;
    let mut cache_options = [false; 4];
    let mut explicit_zero = false;
    for seed in 0..1024 {
        let s = multi(&mut Sample::new(seed), &children);
        empty[0] |= s.assets.is_empty();
        empty[1] |= s.weights.is_empty();
        if let Some(v) = &s.composable_v6 {
            v6 += 1;
            empty[2] |= v.rate_caches.is_empty();
            explicit_zero |= v.rate_snapshot_timestamp == Some(0);
            for cache in &v.rate_caches {
                let options = 2 * usize::from(v.rate_snapshot_timestamp.is_some())
                    + usize::from(cache.observed_refresh_rate.is_some());
                cache_options[options] = true;
            }
        }
        let mask = [
            s.curve_ng.is_some(),
            s.managed_fees.is_some(),
            s.curve_meta.is_some(),
            s.curve_crypto.is_some(),
            s.managed_v2.is_some(),
            s.composable_v6.is_some(),
        ]
        .into_iter()
        .fold(0usize, |bits, present| bits * 2 + usize::from(present));
        seen[mask] = true;
        check_wire!(
            MultiAssetState,
            MultiAssetState,
            s,
            |v| encode_multi(v, &children),
            seed
        );
    }
    assert!(seen.into_iter().all(|present| present));
    assert!(empty.into_iter().all(|v| v));
    assert!(v6 >= 200 && 1024 - v6 >= 200);
    assert!(explicit_zero && cache_options.into_iter().all(|v| v));
}

#[test]
fn multi_propagates_managed_v2_timestamp_errors() {
    let children = Children::load();
    let mut s = multi(&mut Sample::new(0), &children);
    let v = &children.v2.state;
    for (timestamp, code) in [
        (
            v.gradual_fee_end.max(v.gradual_weight_end) - 1,
            "MANAGED_V2_ACTIVE_SCHEDULE_UNSUPPORTED",
        ),
        (u64::MAX / 1000 + 1, "MANAGED_V2_IDENTITY"),
    ] {
        s.managed_v2 = Some(xone_domain::managed_v2_state::BalancerManagedV2State {
            timestamp,
            ..v.clone()
        });
        assert_eq!(s.to_proto().unwrap_err().0, code);
        let bytes = encode_multi(&s, &children);
        let msg = wire::MultiAssetState::decode(bytes.as_slice()).unwrap();
        assert_eq!(MultiAssetState::from_proto(msg).unwrap_err().0, code);
    }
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
    join_fields(&fields)
}
fn join_fields(fields: &[RawField]) -> Vec<u8> {
    let mut out = vec![];
    for f in fields {
        if f.wire_type == 0 {
            out.extend(key(f.number, 0));
            out.extend(&f.value);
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
fn stable_rejections_and_permissive_fields() {
    let mut s = (0..1024)
        .map(|i| stable(&mut Sample::new(i)))
        .find(|s| {
            s.raw_balance0.is_some()
                && !s.pool_id.is_empty()
                && !s.factory_code_sha256.is_empty()
                && !s.implementation_code_sha256.is_empty()
                && !s.vault_code_sha256.is_empty()
        })
        .unwrap();
    s.vault = "x".into();
    s.factory = "0x01".into();
    s.implementation = "impl".into();
    let c = Cases {
        bytes: encode_stable(&s),
        error: &|b| {
            StableState::from_proto(wire::StableState::decode(b).unwrap())
                .unwrap_err()
                .0
        },
    };
    assert_eq!(
        StableState::from_proto(wire::StableState::decode(c.bytes.as_slice()).unwrap()).unwrap(),
        s
    );
    c.required(&[&[9], &[10], &[11]], "STABLE_AMOUNT_REQUIRED");
    c.required(&[&[20], &[21]], "STABLE_RAW_BALANCE_SCOPE");
    c.amounts(&[&[9], &[10], &[11], &[20], &[21]]);
    c.required(&[&[1]], "STABLE_DIGEST_WIDTH");
    c.widths(&[&[1], &[3], &[5], &[7], &[8]], 32, "STABLE_DIGEST_WIDTH");
    let mut unpaired = s.clone();
    unpaired.raw_balance0 = None;
    assert_eq!(
        unpaired.to_proto().unwrap_err().0,
        "STABLE_RAW_BALANCE_SCOPE"
    );
    s.code_sha256 = "01".into();
    assert_eq!(s.to_proto().unwrap().code_sha256, vec![1]);
    s.code_sha256 = "zz".into();
    assert_eq!(s.to_proto().unwrap_err().0, "STABLE_DIGEST");
}

#[test]
fn weighted_rejections_and_permissive_fields() {
    let mut s = weighted(&mut Sample::new(0));
    s.vault = "0x01".into();
    let c = Cases {
        bytes: encode_weighted(&s),
        error: &|b| {
            WeightedState::from_proto(wire::WeightedState::decode(b).unwrap())
                .unwrap_err()
                .0
        },
    };
    assert_eq!(
        WeightedState::from_proto(wire::WeightedState::decode(c.bytes.as_slice()).unwrap())
            .unwrap(),
        s
    );
    let hashes: &[&[u32]] = &[&[1], &[3], &[4], &[9], &[10]];
    c.required(hashes, "WEIGHTED_BYTES_WIDTH");
    c.widths(hashes, 32, "WEIGHTED_BYTES_WIDTH");
    let values: &[&[u32]] = &[&[5], &[6], &[7], &[8]];
    c.required(values, "WEIGHTED_AMOUNT_REQUIRED");
    c.amounts(values);
    s.pool_id = "0x01".into();
    assert_eq!(s.to_proto().unwrap().pool_id, vec![1]);
    s.pool_id = "zz".into();
    assert_eq!(s.to_proto().unwrap_err().0, "WEIGHTED_BYTES");
}

#[test]
fn managed_rejections_and_permissive_fields() {
    let mut s = managed(&mut Sample::new(0));
    s.owner = "x".into();
    s.protocol_collector = "0x02".into();
    let c = Cases {
        bytes: encode_managed(&s),
        error: &|b| {
            BalancerManagedState::from_proto(wire::BalancerManagedState::decode(b).unwrap())
                .unwrap_err()
                .0
        },
    };
    assert_eq!(
        BalancerManagedState::from_proto(
            wire::BalancerManagedState::decode(c.bytes.as_slice()).unwrap()
        )
        .unwrap(),
        s
    );
    let values: &[&[u32]] = &[&[1], &[2], &[3], &[6], &[7]];
    c.required(values, "MANAGED_FEE_AMOUNT_REQUIRED");
    c.amounts(values);
    c.required(&[&[10]], "MANAGED_FEE_BLOCK_HASH");
    c.widths(&[&[10]], 32, "MANAGED_FEE_BLOCK_HASH");
    s.block_hash = "0x01".into();
    assert_eq!(s.to_proto().unwrap_err().0, "MANAGED_FEE_BLOCK_HASH");
}

#[test]
fn multi_rejections_and_permissive_fields() {
    let children = Children::load();
    let mut s = (0..1024)
        .map(|i| multi(&mut Sample::new(i), &children))
        .find(|s| {
            !s.assets.is_empty()
                && !s.weights.is_empty()
                && s.assets.len() != s.weights.len()
                && !s.vault_code_sha256.is_empty()
                && !s.pool_id.is_empty()
                && s.composable_v6
                    .as_ref()
                    .and_then(|v| v.rate_caches.first())
                    .is_some_and(|c| c.observed_refresh_rate.is_some())
        })
        .unwrap();
    // Decoding does not enforce asset/weight counts or address lengths.
    s.vault = "v".into();
    s.assets[0].token = "t".into();
    let v = s.composable_v6.as_mut().unwrap();
    v.fee_collector = "c".into();
    v.rate_caches[0].provider = "p".into();
    let c = Cases {
        bytes: encode_multi(&s, &children),
        error: &|b| {
            MultiAssetState::from_proto(wire::MultiAssetState::decode(b).unwrap())
                .unwrap_err()
                .0
        },
    };
    assert_eq!(
        MultiAssetState::from_proto(wire::MultiAssetState::decode(c.bytes.as_slice()).unwrap())
            .unwrap(),
        s
    );
    let values: &[&[u32]] = &[
        &[5, 2],
        &[5, 3],
        &[7],
        &[14, 1],
        &[14, 2],
        &[14, 3],
        &[14, 4],
        &[14, 5],
        &[14, 7],
        &[14, 9, 4],
        &[14, 9, 5],
    ];
    c.required(values, "MULTI_ASSET_AMOUNT_REQUIRED");
    c.amounts(values);
    c.amounts(&[&[6], &[14, 9, 8]]);
    c.required(&[&[14, 8]], "COMPOSABLE_V6_EXEMPTION_REQUIRED");
    c.required(
        &[&[14, 9, 6], &[14, 9, 7]],
        "COMPOSABLE_V6_RATE_CACHE_REQUIRED",
    );
    c.required(&[&[1], &[5, 4], &[14, 9, 3]], "MULTI_ASSET_BYTES_WIDTH");
    c.widths(
        &[&[1], &[3], &[4], &[5, 4], &[14, 9, 3]],
        32,
        "MULTI_ASSET_BYTES_WIDTH",
    );
    s.assets[0].code_sha256 = "ff".into();
    assert_eq!(s.to_proto().unwrap_err().0, "MULTI_ASSET_BYTES_WIDTH");
    s.assets[0].code_sha256 = "zz".into();
    assert_eq!(s.to_proto().unwrap_err().0, "MULTI_ASSET_BYTES");
}
