#![allow(dead_code)]

pub fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
    out
}
pub fn key(field: u32, wire_type: u8) -> Vec<u8> {
    varint((field as u64) << 3 | wire_type as u64)
}
pub fn field_varint(field: u32, value: u64) -> Vec<u8> {
    let mut o = key(field, 0);
    o.extend(varint(value));
    o
}
pub fn field_bytes(field: u32, value: &[u8]) -> Vec<u8> {
    let mut o = key(field, 2);
    o.extend(varint(value.len() as u64));
    o.extend(value);
    o
}
pub fn field_string(field: u32, value: &str) -> Vec<u8> {
    field_bytes(field, value.as_bytes())
}
pub fn field_message(field: u32, value: &[u8]) -> Vec<u8> {
    field_bytes(field, value)
}
pub fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}
pub fn field_sint64(field: u32, value: i64) -> Vec<u8> {
    field_varint(field, zigzag(value))
}
pub fn field_sint32(field: u32, value: i32) -> Vec<u8> {
    field_varint(field, zigzag(value as i64))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawField {
    pub number: u32,
    pub wire_type: u8,
    pub value: Vec<u8>,
}
pub fn decode_fields(mut input: &[u8]) -> Vec<RawField> {
    let mut out = Vec::new();
    while !input.is_empty() {
        let (tag, n) = read_varint(input);
        input = &input[n..];
        let number = (tag >> 3) as u32;
        let wire_type = (tag & 7) as u8;
        let (value, used) = match wire_type {
            0 => {
                let (_, n) = read_varint(input);
                (input[..n].to_vec(), n)
            }
            2 => {
                let (len, n) = read_varint(input);
                let len = len as usize;
                (input[n..n + len].to_vec(), n + len)
            }
            _ => panic!("unsupported protobuf wire type {wire_type}"),
        };
        input = &input[used..];
        out.push(RawField {
            number,
            wire_type,
            value,
        });
    }
    out
}
fn read_varint(input: &[u8]) -> (u64, usize) {
    let mut value = 0;
    let mut shift = 0;
    for (i, b) in input.iter().copied().enumerate() {
        value |= u64::from(b & 0x7f) << shift;
        if b & 0x80 == 0 {
            return (value, i + 1);
        }
        shift += 7;
    }
    panic!("truncated varint")
}
pub fn field<'a>(fields: &'a [RawField], number: u32) -> Vec<&'a [u8]> {
    fields
        .iter()
        .filter(|f| f.number == number)
        .map(|f| f.value.as_slice())
        .collect()
}
pub fn amount(value: &str) -> Vec<u8> {
    let mut b = [0u8; 32];
    let n = num_bigint::BigUint::parse_bytes(value.as_bytes(), 10).unwrap();
    let raw = n.to_bytes_be();
    b[32 - raw.len()..].copy_from_slice(&raw);
    b.to_vec()
}
pub fn hex_bytes(s: &str) -> Vec<u8> {
    hex::decode(s).unwrap()
}

#[derive(Clone, Copy)]
pub struct SplitMix64(u64);

impl SplitMix64 {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    pub fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (self.next() >> ((i % 8) * 8)) as u8)
            .collect()
    }

    pub fn hex(&mut self, len: usize) -> String {
        hex::encode(self.bytes(len))
    }

    pub fn text(&mut self, prefix: &str) -> String {
        format!("{prefix}_{:016x}_{:016x}", self.next(), self.next())
    }
}
