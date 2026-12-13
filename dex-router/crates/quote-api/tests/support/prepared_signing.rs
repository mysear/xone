use alloy_primitives::keccak256;
use ring::rand::{SecureRandom, SystemRandom};
use secp256k1::{Message, Secp256k1, SecretKey};
use serde_json::{json, Value};

pub fn identity() -> (SecretKey, String) {
    let mut random = [0u8; 32];
    SystemRandom::new().fill(&mut random).unwrap();
    let key = SecretKey::from_slice(&random).unwrap();
    let public = key.public_key(&Secp256k1::new()).serialize_uncompressed();
    let caller = format!("0x{}", hex::encode(&keccak256(&public[1..])[12..]));
    (key, caller)
}

// Sign the exact bytes returned by the HTTP preparation with a disposable local caller.
pub fn signed_request(p: &Value, key: &SecretKey) -> Value {
    use alloy_rlp::{Encodable, Header};

    let wire = hex::decode(
        p["unsignedTransaction"]
            .as_str()
            .unwrap()
            .strip_prefix("0x")
            .unwrap(),
    )
    .unwrap();
    assert_eq!(wire[0], 2);
    let mut payload = &wire[1..];
    let header = Header::decode(&mut payload).unwrap();
    assert!(header.list && header.payload_length == payload.len());
    let message = Message::from_digest(keccak256(&wire).into());
    let (id, sig) = Secp256k1::new()
        .sign_ecdsa_recoverable(&message, key)
        .serialize_compact();
    let mut fields = payload.to_vec();
    u8::try_from(id.to_i32()).unwrap().encode(&mut fields);
    for n in sig.chunks_exact(32) {
        n[n.iter().position(|b| *b != 0).unwrap()..].encode(&mut fields);
    }
    let mut signed = vec![2];
    Header {
        list: true,
        payload_length: fields.len(),
    }
    .encode(&mut signed);
    signed.extend(fields);
    json!({"transactionHash":format!("{:#x}",keccak256(&signed)),
        "signedTransaction":format!("0x{}",hex::encode(signed))})
}
