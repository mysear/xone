use base64::{display::Base64Display, engine::general_purpose::STANDARD, Engine as _};
use serde::{
    de::{Error, SeqAccess, Visitor},
    Deserializer, Serializer,
};
use std::fmt;

pub(crate) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(&Base64Display::new(bytes, &STANDARD))
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    struct StoredBytes;

    impl<'de> Visitor<'de> for StoredBytes {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a Base64 string or array of bytes")
        }

        fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
            STANDARD.decode(value).map_err(E::custom)
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            let mut bytes = Vec::new();
            while let Some(byte) = seq.next_element::<u8>()? {
                bytes.push(byte);
            }
            Ok(bytes)
        }
    }

    deserializer.deserialize_any(StoredBytes)
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    #[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
    struct Receipt {
        #[serde(with = "super")]
        response: Vec<u8>,
    }

    #[test]
    fn stored_receipts_keep_canonical_base64_and_legacy_bytes() {
        let receipt = Receipt {
            response: vec![0, 127, 128, 255],
        };
        let canonical = r#"{"response":"AH+A/w=="}"#;
        assert_eq!(serde_json::to_string(&receipt).unwrap(), canonical);
        assert_eq!(serde_json::from_str::<Receipt>(canonical).unwrap(), receipt);
        assert_eq!(
            serde_json::from_str::<Receipt>(r#"{"response":[0,127,128,255]}"#).unwrap(),
            receipt
        );
        assert_eq!(
            serde_json::from_value::<Receipt>(serde_json::json!({"response": "AH+A/w=="})).unwrap(),
            receipt
        );
        assert_eq!(
            serde_json::from_str::<Receipt>(r#"{"response":"AH+A\/w=="}"#).unwrap(),
            receipt
        );
    }

    #[test]
    fn stored_receipts_reject_invalid_base64_and_legacy_values() {
        for input in [
            r#"{"response":"AH+A/w"}"#,
            r#"{"response":"AH+A/w=!"}"#,
            r#"{"response":[0,256]}"#,
            r#"{"response":[-1]}"#,
            r#"{"response":[1.0]}"#,
            r#"{"response":[null]}"#,
            r#"{"response":null}"#,
        ] {
            assert!(serde_json::from_str::<Receipt>(input).is_err(), "{input}");
        }
    }
}
