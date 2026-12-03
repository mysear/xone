//! Select only the full-block fields needed to verify compact history pages.

use serde::de::{DeserializeSeed, MapAccess, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};
use std::fmt;

#[derive(Clone, Copy)]
enum Fields {
    Reply,
    Error,
    Block,
    Transactions,
    Transaction,
    Wire,
    Meta,
    Message,
    Shape,
    Full,
    Discard,
}

pub(super) fn block_reply(bytes: &[u8]) -> serde_json::Result<Value> {
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let reply = Fields::Reply.deserialize(&mut decoder)?;
    decoder.end()?;
    Ok(reply)
}

struct Key(Fields);

impl<'de> DeserializeSeed<'de> for Key {
    type Value = Option<(&'static str, Fields)>;

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<Self::Value, D::Error> {
        decoder.deserialize_identifier(self)
    }
}

impl Visitor<'_> for Key {
    type Value = Option<(&'static str, Fields)>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON object key")
    }

    fn visit_str<E: serde::de::Error>(self, key: &str) -> Result<Self::Value, E> {
        use Fields::*;
        Ok(Some(match (self.0, key) {
            (Reply, "jsonrpc") => ("jsonrpc", Full),
            (Reply, "id") => ("id", Full),
            (Reply, "error") => ("error", Error),
            (Reply, "result") => ("result", Block),
            (Error, "code") => ("code", Full),
            (Block, "blockhash") => ("blockhash", Full),
            (Block, "previousBlockhash") => ("previousBlockhash", Full),
            (Block, "parentSlot") => ("parentSlot", Full),
            (Block, "blockTime") => ("blockTime", Full),
            (Block, "signatures") => ("signatures", Full),
            (Block, "transactions") => ("transactions", Transactions),
            (Transaction, "version") => ("version", Full),
            (Transaction, "meta") => ("meta", Meta),
            (Transaction, "transaction") => ("transaction", Wire),
            (Wire, "message") => ("message", Message),
            (Wire, "signatures") => ("signatures", Full),
            (Meta, "err") => ("err", Discard),
            (Meta, "fee") => ("fee", Full),
            (Message, "transactionConfig") => ("transactionConfig", Shape),
            _ => return Ok(None),
        }))
    }
}

impl<'de> DeserializeSeed<'de> for Fields {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, decoder: D) -> Result<Value, D::Error> {
        match self {
            Self::Full => Value::deserialize(decoder),
            _ => decoder.deserialize_any(self),
        }
    }
}

impl<'de> Visitor<'de> for Fields {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Value, M::Error> {
        let mut kept = Map::new();
        while let Some(field) = map.next_key_seed(Key(self))? {
            if let Some((name, projection)) = field {
                if kept.contains_key(name) {
                    return Err(serde::de::Error::duplicate_field(name));
                }
                kept.insert(name.into(), map.next_value_seed(projection)?);
            } else {
                // Parse discarded values too. The normal JSON decoder still
                // checks strings, numbers, nesting and trailing data.
                map.next_value_seed(Self::Discard)?;
            }
        }
        Ok(match self {
            Self::Discard => Value::Null,
            _ => Value::Object(kept),
        })
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        if matches!(self, Self::Transactions) {
            let mut kept = Vec::new();
            while let Some(tx) = seq.next_element_seed(Self::Transaction)? {
                kept.push(tx);
            }
            return Ok(Value::Array(kept));
        }
        while seq.next_element_seed(Self::Discard)?.is_some() {}
        self.visit_bool(false)
    }

    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Value, E> {
        // Only null and container shape matter at these positions.
        Ok(match self {
            Self::Discard => Value::Null,
            _ => Value::Bool(false),
        })
    }

    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Value, E> {
        self.visit_bool(false)
    }

    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Value, E> {
        self.visit_bool(false)
    }

    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Value, E> {
        self.visit_bool(false)
    }

    fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Value, E> {
        self.visit_bool(false)
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
}
