use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Deserializer, Serializer};

pub(crate) fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&STANDARD.encode(bytes))
}

pub(crate) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Encoded {
        Base64(String),
        Legacy(Vec<u8>),
    }
    match Encoded::deserialize(deserializer)? {
        Encoded::Base64(value) => STANDARD.decode(value).map_err(serde::de::Error::custom),
        Encoded::Legacy(bytes) => Ok(bytes),
    }
}
