//! Independent trie and log encoding shared by the signed EVM receipt fixtures.
use alloy_primitives::{Bloom, BloomInput};
use alloy_rlp::{Encodable, Header};
use alloy_trie::root::ordered_trie_root_with_encoder;
use serde_json::{json, Value};

pub(super) fn bytes(v: &Value) -> Vec<u8> {
    hex::decode(&v.as_str().unwrap()[2..]).unwrap()
}

pub(super) fn list(fields: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    Header {
        list: true,
        payload_length: fields.len(),
    }
    .encode(&mut out);
    out.extend(fields);
    out
}

pub(super) fn root(wires: &[Vec<u8>]) -> String {
    let hash = ordered_trie_root_with_encoder(wires, |wire, out| out.extend_from_slice(wire));
    format!("{hash:#x}")
}

pub(super) fn receipt_wire(r: &mut Value) -> Vec<u8> {
    let mut bloom = Bloom::default();
    let mut encoded_logs = Vec::new();
    for log in r["logs"].as_array().unwrap() {
        let mut fields = Vec::new();
        let addr = bytes(&log["address"]);
        bloom.accrue(BloomInput::Raw(&addr));
        addr.as_slice().encode(&mut fields);
        let mut topics = Vec::new();
        for topic in log["topics"].as_array().unwrap() {
            let t = bytes(topic);
            bloom.accrue(BloomInput::Raw(&t));
            t.as_slice().encode(&mut topics);
        }
        fields.extend(list(topics));
        bytes(&log["data"]).as_slice().encode(&mut fields);
        encoded_logs.extend(list(fields));
    }
    r["logsBloom"] = json!(format!("0x{}", hex::encode(bloom.as_slice())));
    let number = |k: &str| u64::from_str_radix(&r[k].as_str().unwrap()[2..], 16).unwrap();
    let mut payload = Vec::new();
    number("status").encode(&mut payload);
    number("cumulativeGasUsed").encode(&mut payload);
    bloom.as_slice().encode(&mut payload);
    payload.extend(list(encoded_logs));
    if number("type") == 0x7e {
        number("depositNonce").encode(&mut payload);
        number("depositReceiptVersion").encode(&mut payload);
    }
    let mut wire = vec![u8::try_from(number("type")).unwrap()];
    wire.extend(list(payload));
    wire
}
