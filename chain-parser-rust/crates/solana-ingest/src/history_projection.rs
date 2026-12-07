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
    Header,
    Instructions,
    Instruction,
    InnerInstructionGroups,
    InnerInstructionGroup,
    AddressTableLookups,
    AddressTableLookup,
    LoadedAddresses,
    TokenBalances,
    TokenBalance,
    TokenAmount,
    LogMessages,
    LogMessage,
    ReturnData,
    Full,
    Complete,
    Discard,
}

pub(super) fn block_reply(bytes: &[u8]) -> serde_json::Result<Value> {
    decode_reply(bytes, Fields::Reply)
}

pub(super) fn complete_block_reply(bytes: &[u8]) -> serde_json::Result<Value> {
    decode_reply(bytes, Fields::Complete)
}

pub(super) fn restore_transaction(transaction: &Value) -> serde_json::Result<Value> {
    let mut projection = Fields::Transaction.deserialize(transaction)?;
    if let Some(meta) = projection["meta"].as_object_mut() {
        // The validator already checked status against err. Null and absent
        // optional metadata both represent unavailable details.
        meta.retain(|field, value| field != "status" && (field == "err" || !value.is_null()));
    }
    projection.sort_all_objects();
    Ok(projection)
}

fn decode_reply(bytes: &[u8], fields: Fields) -> serde_json::Result<Value> {
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let reply = fields.deserialize(&mut decoder)?;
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
            (Block, "blockHeight") => ("blockHeight", Full),
            (Block, "signatures") => ("signatures", Full),
            (Block, "transactions") => ("transactions", Transactions),
            (Transaction, "version") => ("version", Full),
            (Transaction, "meta") => ("meta", Meta),
            (Transaction, "transaction") => ("transaction", Wire),
            (Wire, "message") => ("message", Message),
            (Wire, "signatures") => ("signatures", Full),
            (Meta, "err") => ("err", Complete),
            (Meta, "status") => ("status", Complete),
            (Meta, "fee") => ("fee", Full),
            (Meta, "loadedAddresses") => ("loadedAddresses", LoadedAddresses),
            (Meta, "preBalances") => ("preBalances", Full),
            (Meta, "postBalances") => ("postBalances", Full),
            (Meta, "preTokenBalances") => ("preTokenBalances", TokenBalances),
            (Meta, "postTokenBalances") => ("postTokenBalances", TokenBalances),
            (Meta, "innerInstructions") => ("innerInstructions", InnerInstructionGroups),
            (Meta, "logMessages") => ("logMessages", LogMessages),
            (Meta, "returnData") => ("returnData", ReturnData),
            (Meta, "computeUnitsConsumed") => ("computeUnitsConsumed", Full),
            (Meta, "costUnits") => ("costUnits", Full),
            (ReturnData, "programId") => ("programId", Full),
            (ReturnData, "data") => ("data", Full),
            (InnerInstructionGroup, "index") => ("index", Full),
            (InnerInstructionGroup, "instructions") => ("instructions", Instructions),
            (TokenBalance, "accountIndex") => ("accountIndex", Full),
            (TokenBalance, "mint") => ("mint", Full),
            (TokenBalance, "owner") => ("owner", Full),
            (TokenBalance, "programId") => ("programId", Full),
            (TokenBalance, "uiTokenAmount") => ("uiTokenAmount", TokenAmount),
            (TokenAmount, "amount") => ("amount", Full),
            (TokenAmount, "decimals") => ("decimals", Full),
            (Message, "transactionConfig") => ("transactionConfig", Complete),
            (Message, "header") => ("header", Header),
            (Message, "accountKeys") => ("accountKeys", Full),
            (Message, "recentBlockhash") => ("recentBlockhash", Full),
            (Message, "instructions") => ("instructions", Instructions),
            (Instruction, "programIdIndex") => ("programIdIndex", Full),
            (Instruction, "accounts") => ("accounts", Full),
            (Instruction, "data") => ("data", Full),
            (Instruction, "stackHeight") => ("stackHeight", Full),
            (Message, "addressTableLookups") => ("addressTableLookups", AddressTableLookups),
            (AddressTableLookup, "accountKey") => ("accountKey", Full),
            (AddressTableLookup, "writableIndexes") => ("writableIndexes", Full),
            (AddressTableLookup, "readonlyIndexes") => ("readonlyIndexes", Full),
            (LoadedAddresses, "writable") => ("writable", Full),
            (LoadedAddresses, "readonly") => ("readonly", Full),
            (Header, "numRequiredSignatures") => ("numRequiredSignatures", Full),
            (Header, "numReadonlySignedAccounts") => ("numReadonlySignedAccounts", Full),
            (Header, "numReadonlyUnsignedAccounts") => ("numReadonlyUnsignedAccounts", Full),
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
        if matches!(self, Self::Complete) {
            while let Some(name) = map.next_key::<String>()? {
                if kept.contains_key(&name) {
                    return Err(serde::de::Error::custom("duplicate block JSON field"));
                }
                kept.insert(name, map.next_value_seed(Self::Complete)?);
            }
            return Ok(Value::Object(kept));
        }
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
        if matches!(self, Self::LogMessages) {
            // Keep the shape needed for validation without retaining log text.
            let mut strings_only = true;
            while let Some(value) = seq.next_element_seed(Self::LogMessage)? {
                strings_only &= value == true;
            }
            return Ok(if strings_only {
                Value::Array(Vec::new())
            } else {
                Value::Bool(false)
            });
        }
        let element = match self {
            Self::Complete => Some(Self::Complete),
            Self::Transactions => Some(Self::Transaction),
            Self::Instructions => Some(Self::Instruction),
            Self::InnerInstructionGroups => Some(Self::InnerInstructionGroup),
            Self::TokenBalances => Some(Self::TokenBalance),
            Self::AddressTableLookups => Some(Self::AddressTableLookup),
            _ => None,
        };
        if let Some(element) = element {
            let mut kept = Vec::new();
            while let Some(value) = seq.next_element_seed(element)? {
                kept.push(value);
            }
            return Ok(Value::Array(kept));
        }
        while seq.next_element_seed(Self::Discard)?.is_some() {}
        self.visit_bool(false)
    }

    fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Value, E> {
        // Only null and container shape matter at these positions.
        Ok(match self {
            Self::Discard => Value::Null,
            Self::Complete => Value::Bool(value),
            _ => Value::Bool(false),
        })
    }

    fn visit_i64<E: serde::de::Error>(self, value: i64) -> Result<Value, E> {
        if matches!(self, Self::Complete) {
            return Ok(value.into());
        }
        self.visit_bool(false)
    }

    fn visit_u64<E: serde::de::Error>(self, value: u64) -> Result<Value, E> {
        if matches!(self, Self::Complete) {
            return Ok(value.into());
        }
        self.visit_bool(false)
    }

    fn visit_f64<E: serde::de::Error>(self, value: f64) -> Result<Value, E> {
        if matches!(self, Self::Complete) {
            return Ok(value.into());
        }
        self.visit_bool(false)
    }

    fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Value, E> {
        if matches!(self, Self::LogMessage) {
            return Ok(Value::Bool(true));
        }
        if matches!(self, Self::Complete) {
            return Ok(value.into());
        }
        self.visit_bool(false)
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }
}
