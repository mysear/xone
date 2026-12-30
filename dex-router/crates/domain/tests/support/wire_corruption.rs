//! Schema-driven single-fault corruption of an encoded OnlineSnapshot.
//!
//! The message tree is built from the published .proto text, so every changed
//! value is re-encoded with correct outer lengths and reaches validation.
//! A change must be rejected or alter the decoded snapshot. A change that is
//! accepted without any effect fails unless the caller lists its path.
#![allow(dead_code)]
use prost::Message;
use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, AssertUnwindSafe};
use xone_domain::{wire, wire_conversion::{snapshot_from_proto, snapshot_to_proto}, Snapshot};

const PROTO: &str = include_str!("../../../../../common/protoc/proto/dex/v1/state.proto");

#[derive(Clone, Debug)]
struct Field { name: String, kind: String, repeated: bool }
pub struct Schema(BTreeMap<String, BTreeMap<u32, Field>>);

#[derive(Clone, Debug)]
enum Value { Varint(u64), Fixed(u64), Bytes(Vec<u8>), Text(Vec<u8>), Packed(Vec<u64>), Message(Vec<Node>) }
#[derive(Clone, Debug)]
struct Node { number: u32, name: String, kind: String, repeated: bool, value: Value }

pub fn schema() -> Schema {
    let text: String = PROTO.lines().map(|l| l.split("//").next().unwrap()).collect::<Vec<_>>().join(" ");
    assert!(!text.contains("/*") && !text.contains("oneof ") && !text.contains("map<"));
    let mut out = BTreeMap::new();
    for part in text.split("message ").skip(1) {
        let (name, rest) = part.split_once('{').unwrap();
        let body = rest.split_once('}').unwrap().0;
        let mut fields = BTreeMap::new();
        for line in body.split(';').map(str::trim).filter(|l| !l.is_empty() && !l.starts_with("reserved")) {
            let (left, number) = line.split_once('=').unwrap_or_else(|| panic!("proto line {line}"));
            let number = number.split_whitespace().next().unwrap().parse().unwrap();
            let words: Vec<_> = left.split_whitespace().collect();
            let field = Field {
                name: words[words.len() - 1].into(),
                kind: words[words.len() - 2].into(),
                repeated: words[0] == "repeated",
            };
            assert!(fields.insert(number, field).is_none(), "duplicate field number in {name}");
        }
        out.insert(name.trim().to_owned(), fields);
    }
    Schema(out)
}

fn varint(raw: &[u8], at: &mut usize) -> u64 {
    let (mut value, mut shift) = (0u64, 0);
    loop {
        let b = raw[*at];
        *at += 1;
        value |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 { return value; }
        shift += 7;
    }
}
fn put(mut value: u64, out: &mut Vec<u8>) {
    while value >= 128 { out.push(value as u8 | 128); value >>= 7; }
    out.push(value as u8);
}
impl Schema {
    fn parse(&self, message: &str, raw: &[u8]) -> Vec<Node> {
        let fields = self.0.get(message).unwrap_or_else(|| panic!("unknown message {message}"));
        let (mut at, mut out) = (0, Vec::new());
        while at < raw.len() {
            let tag = varint(raw, &mut at);
            let number = (tag >> 3) as u32;
            let f = fields.get(&number).unwrap_or_else(|| panic!("unknown field {message}.{number}"));
            let value = match tag & 7 {
                0 => Value::Varint(varint(raw, &mut at)),
                1 => { at += 8; Value::Fixed(u64::from_le_bytes(raw[at - 8..at].try_into().unwrap())) }
                2 => {
                    let len = varint(raw, &mut at) as usize;
                    at += len;
                    let bytes = &raw[at - len..at];
                    match f.kind.as_str() {
                        "bytes" => Value::Bytes(bytes.to_vec()),
                        "string" => Value::Text(bytes.to_vec()),
                        "fixed64" => Value::Packed(bytes.chunks(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect()),
                        kind if self.0.contains_key(kind) => Value::Message(self.parse(kind, bytes)),
                        _ => {
                            let (mut i, mut v) = (0, Vec::new());
                            while i < bytes.len() { v.push(varint(bytes, &mut i)); }
                            Value::Packed(v)
                        }
                    }
                }
                other => panic!("wire type {other} in {message}"),
            };
            out.push(Node { number, name: f.name.clone(), kind: f.kind.clone(), repeated: f.repeated, value });
        }
        out
    }
}
fn write(nodes: &[Node]) -> Vec<u8> {
    let mut out = Vec::new();
    for n in nodes {
        let tag = u64::from(n.number) << 3;
        match &n.value {
            Value::Varint(v) => { put(tag, &mut out); put(*v, &mut out); }
            Value::Fixed(v) => { put(tag | 1, &mut out); out.extend(v.to_le_bytes()); }
            Value::Bytes(v) | Value::Text(v) => { put(tag | 2, &mut out); put(v.len() as u64, &mut out); out.extend(v); }
            Value::Message(m) => { let v = write(m); put(tag | 2, &mut out); put(v.len() as u64, &mut out); out.extend(v); }
            Value::Packed(v) => {
                let mut raw = Vec::new();
                for x in v { if n.kind == "fixed64" { raw.extend(x.to_le_bytes()) } else { put(*x, &mut raw) } }
                put(tag | 2, &mut out); put(raw.len() as u64, &mut out); out.extend(raw);
            }
        }
    }
    out
}

/// One changed node as a list of replacements for it.
fn replacements(n: &Node) -> Vec<(String, Vec<Node>)> {
    let with = |value| vec![Node { value, ..n.clone() }];
    let mut out = vec![("drop".to_owned(), Vec::new())];
    if n.repeated && !matches!(n.value, Value::Packed(_)) { out.push(("repeat".into(), vec![n.clone(), n.clone()])); }
    match &n.value {
        Value::Varint(v) if n.kind == "bool" => out.push(("flip".into(), with(Value::Varint(v ^ 1)))),
        Value::Varint(v) => {
            let mut seen = BTreeSet::from([*v]);
            // Keep 32-bit fields inside their width: a wider varint would only
            // test prost truncation. sint/int fields receive their own encodings.
            let max = if n.kind.ends_with("32") { u64::from(u32::MAX) } else { u64::MAX };
            for (name, x) in [("zero", 0), ("one", 1), ("less", v.wrapping_sub(1)), ("more", v.wrapping_add(1)),
                ("2^31", 1 << 31), ("2^32", 1 << 32), ("2^63", 1 << 63), ("max", max)] {
                if x <= max && seen.insert(x) { out.push((name.into(), with(Value::Varint(x)))); }
            }
        }
        Value::Fixed(v) => for bit in [0, 31, 63] { out.push((format!("bit{bit}"), with(Value::Fixed(v ^ 1 << bit)))); },
        Value::Text(v) => {
            out.push(("extend".into(), with(Value::Text([v.as_slice(), b"0"].concat()))));
            if let Some((last, head)) = v.split_last() {
                out.push(("shorten".into(), with(Value::Text(head.to_vec()))));
                let next = if *last == b'1' { b'2' } else { b'1' };
                out.push(("last".into(), with(Value::Text([head, &[next]].concat()))));
                if v.iter().any(u8::is_ascii_alphabetic) {
                    out.push(("case".into(), with(Value::Text(v.iter().map(|b| if b.is_ascii_lowercase() { b.to_ascii_uppercase() } else { b.to_ascii_lowercase() }).collect()))));
                }
            }
        }
        Value::Bytes(v) => {
            out.push(("extend".into(), with(Value::Bytes([v.as_slice(), &[0]].concat()))));
            if !v.is_empty() {
                out.push(("shorten".into(), with(Value::Bytes(v[..v.len() - 1].to_vec()))));
                for (name, at, bits) in [("low", v.len() - 1, 1), ("high", 0, 0x80), ("middle", v.len() / 2, 0x10)] {
                    let mut x = v.clone();
                    x[at] ^= bits;
                    out.push((name.into(), with(Value::Bytes(x))));
                }
                for (name, b) in [("zeros", 0), ("ones", 0xff)] {
                    if v.iter().any(|x| *x != b) { out.push((name.into(), with(Value::Bytes(vec![b; v.len()])))); }
                }
            }
        }
        Value::Packed(v) => {
            for (name, at) in [("first", 0), ("final", v.len().saturating_sub(1))] {
                if at < v.len() {
                    let mut x = v.clone();
                    x[at] ^= 1;
                    out.push((format!("{name} item"), with(Value::Packed(x))));
                }
            }
            if !v.is_empty() { out.push(("short list".into(), with(Value::Packed(v[1..].to_vec())))); }
            out.push(("long list".into(), with(Value::Packed([v.as_slice(), &[1]].concat()))));
        }
        Value::Message(m) => if !m.is_empty() { out.push(("empty".into(), with(Value::Message(Vec::new())))) },
    }
    out
}

struct Change { path: String, label: String, at: Vec<usize>, span: usize, with: Vec<Node> }

/// `samples` bounds how many occurrences of one named path are changed.
fn changes(nodes: &[Node], samples: usize) -> Vec<Change> {
    fn walk(nodes: &[Node], prefix: &str, at: &mut Vec<usize>, out: &mut Vec<Change>) {
        for (i, n) in nodes.iter().enumerate() {
            let path = if prefix.is_empty() { n.name.clone() } else { format!("{prefix}.{}", n.name) };
            at.push(i);
            let mut add = |label: String, span, with| out.push(Change { path: path.clone(), label, at: at.clone(), span, with });
            for (label, with) in replacements(n) { add(label, 1, with); }
            if n.repeated && (i == 0 || nodes[i - 1].number != n.number) {
                let run = nodes[i..].iter().take_while(|x| x.number == n.number).count();
                add("clear".into(), run, Vec::new());
            }
            if let Some(next) = nodes.get(i + 1).filter(|x| {
                n.repeated && x.number == n.number && write(std::slice::from_ref(*x)) != write(std::slice::from_ref(n))
            }) {
                add("swap".into(), 2, vec![next.clone(), n.clone()]);
            }
            if let Value::Message(children) = &n.value { walk(children, &path, at, out); }
            at.pop();
        }
    }
    let mut all = Vec::new();
    walk(nodes, "", &mut Vec::new(), &mut all);
    let mut total = BTreeMap::<(String, String), usize>::new();
    for c in &all { *total.entry((c.path.clone(), c.label.clone())).or_default() += 1; }
    let mut seen = BTreeMap::<(String, String), usize>::new();
    all.retain(|c| {
        let key = (c.path.clone(), c.label.clone());
        let n = total[&key];
        let i = seen.entry(key).or_default();
        let index = *i;
        *i += 1;
        n <= samples || (0..samples).any(|k| k * (n - 1) / (samples - 1).max(1) == index)
    });
    all
}
fn apply(nodes: &[Node], change: &Change) -> Vec<Node> {
    fn edit(nodes: &mut Vec<Node>, at: &[usize], change: &Change) {
        if let [i] = at {
            nodes.splice(*i..*i + change.span, change.with.iter().cloned());
        } else if let Value::Message(children) = &mut nodes[at[0]].value {
            edit(children, &at[1..], change);
        } else { unreachable!() }
    }
    let mut out = nodes.to_vec();
    edit(&mut out, &change.at, change);
    out
}

#[derive(Default, Debug)]
pub struct Report {
    pub paths: BTreeSet<String>,
    pub samples: usize,
    pub rejected: usize,
    pub visible: usize,
    /// path -> changes that were accepted without altering the snapshot
    pub ignored: BTreeMap<String, BTreeSet<String>>,
    /// path -> changes that were accepted and altered the snapshot
    pub accepted: BTreeMap<String, BTreeSet<String>>,
    pub codes: BTreeMap<String, usize>,
}

fn decode(raw: &[u8]) -> Result<Snapshot, String> {
    let message = wire::OnlineSnapshot::decode(raw).map_err(|e| format!("PROST {e}"))?;
    snapshot_from_proto(message).map_err(|e| e.0)
}

/// Changes every field whose path satisfies `select` and classifies the result.
/// `resign` may repair envelope hashes that would otherwise hide the change.
pub fn corrupt(
    name: &str, base: &wire::OnlineSnapshot, samples: usize,
    select: &dyn Fn(&str) -> bool, resign: &dyn Fn(&mut wire::OnlineSnapshot),
) -> Report {
    assert!(samples >= 2);
    let raw = base.encode_to_vec();
    let tree = schema().parse("OnlineSnapshot", &raw);
    assert_eq!(write(&tree), raw, "{name}: writer differs from prost");
    let good = decode(&raw).unwrap_or_else(|e| panic!("{name}: rejected baseline {e}"));
    let mut report = Report::default();
    for change in changes(&tree, samples) {
        if !select(&change.path) { continue; }
        let at = format!("{name} {} {} {:?}", change.path, change.label, change.at);
        let mut message = wire::OnlineSnapshot::decode(write(&apply(&tree, &change)).as_slice());
        if let Ok(message) = &mut message { resign(message); }
        report.paths.insert(change.path.clone());
        report.samples += 1;
        let result = catch_unwind(AssertUnwindSafe(|| match message {
            Ok(message) => decode(&message.encode_to_vec()),
            Err(error) => Err(format!("PROST {error}")),
        })).unwrap_or_else(|_| panic!("panicked: {at}"));
        match result {
            Err(code) => {
                assert!(!code.is_empty(), "empty error: {at}");
                report.rejected += 1;
                *report.codes.entry(code).or_default() += 1;
            }
            Ok(state) => {
                let encoded = snapshot_to_proto(&state).unwrap_or_else(|e| panic!("cannot re-encode {}: {at}", e.0));
                assert_eq!(decode(&encoded.encode_to_vec()).as_ref(), Ok(&state), "round trip: {at}");
                if state == good {
                    report.ignored.entry(change.path).or_default().insert(change.label);
                } else {
                    report.visible += 1;
                    report.accepted.entry(change.path).or_default().insert(change.label);
                }
            }
        }
    }
    report
}
