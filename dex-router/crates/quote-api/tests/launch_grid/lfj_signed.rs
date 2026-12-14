//! Only synthetic callers ever sign. Never persist the key or signed wire.
use super::{build, build_as, Api, StatusCode, Value};
use alloy_primitives::keccak256;
use alloy_rlp::Encodable;
use ring::rand::{SecureRandom, SystemRandom};
use secp256k1::{Message, Secp256k1, SecretKey};
use serde_json::json;
use std::sync::Mutex;

pub(super) const TENANT: &str = "lfj-regression-test-observer";

pub(super) fn identity() -> (SecretKey, String) {
    let mut random = [0; 32];
    SystemRandom::new().fill(&mut random).unwrap();
    let key = SecretKey::from_slice(&random).unwrap();
    let public = key.public_key(&Secp256k1::new()).serialize_uncompressed();
    (
        key,
        format!("0x{}", hex::encode(&keccak256(&public[1..])[12..])),
    )
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Case {
    pub latest: Value,
    pub signed_transaction: String,
    // Sign the preceding ERC-20 call with the same ephemeral owner. Never
    // serialize these wires into the swap VM input or the browser fixtures.
    #[serde(skip)]
    pub approvals: [String; 4],
}

pub(super) const SINGLE_CAP: u64 = 10_000_000_000;
pub(super) const MIXED_CAP: u64 = 30_000_000_000;

pub(super) fn fees(cap: u64) -> Value {
    json!({"gasLimit":"600000","maxFeePerGas":cap.to_string(),"maxPriorityFeePerGas":"100000000"})
}

pub(super) fn request(key: &SecretKey, latest: &Value, nonce: u64, cap: u64) -> Value {
    sign(key, latest, nonce, cap, 100_000_000)
}

fn sign(key: &SecretKey, latest: &Value, nonce: u64, cap: u64, tip: u64) -> Value {
    let envelope = |fields: &[u8]| {
        let mut bytes = vec![2];
        alloy_rlp::Header {
            list: true,
            payload_length: fields.len(),
        }
        .encode(&mut bytes);
        bytes.extend_from_slice(fields);
        bytes
    };
    let mut fields = Vec::new();
    for n in [43114, nonce, tip, cap, 600_000] {
        n.encode(&mut fields);
    }
    let bytes = |k: &str| hex::decode(&latest["transaction"][k].as_str().unwrap()[2..]).unwrap();
    bytes("to").as_slice().encode(&mut fields);
    0u64.encode(&mut fields);
    bytes("data").as_slice().encode(&mut fields);
    fields.push(0xc0);
    let unsigned = envelope(&fields);
    let expected_cap = latest["lfjFees"]["maxFeePerGas"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    if (nonce, cap) == (9, expected_cap) {
        assert_eq!(
            latest["lfjFees"]["unsignedTransaction"],
            format!("0x{}", hex::encode(&unsigned))
        );
    }
    let message = Message::from_digest(keccak256(unsigned).into());
    let (id, sig) = Secp256k1::new()
        .sign_ecdsa_recoverable(&message, key)
        .serialize_compact();
    u8::try_from(id.to_i32()).unwrap().encode(&mut fields);
    for n in sig.chunks_exact(32) {
        n[n.iter().position(|b| *b != 0).unwrap()..].encode(&mut fields);
    }
    let wire = envelope(&fields);
    let mut params = fees(expected_cap);
    params["maxPriorityFeePerGas"] = json!(tip.to_string());
    json!({"fees":params,"bindingHash":latest["bindingHash"],
        "transactionHash":format!("{:#x}",keccak256(&wire)),"signedTransaction":format!("0x{}",hex::encode(wire))})
}

pub(super) async fn verify(
    api: &Api,
    req: &Value,
    q: &Value,
    key: &SecretKey,
    latest: &Value,
    log: &Mutex<Vec<Value>>,
) -> Case {
    let mixed = latest["executionAdapterVersion"] == "xone-lfj-v3/1";
    let cap = if mixed { MIXED_CAP } else { SINGLE_CAP };
    assert_eq!(latest["lfjFees"]["maxFeePerGas"], cap.to_string());
    let signed = request(key, latest, 9, cap);
    let body = json!({"checkLfjSigned":signed});
    build_as(api, q, json!({}), StatusCode::OK, TENANT).await;
    let denied = build_as(api, q, body.clone(), StatusCode::FORBIDDEN, TENANT).await;
    assert_eq!(denied["error"], "TENANT_POLICY_DENIED");
    for mode in ["checkLfjLatest", "checkLfjPreflight"] {
        let conflict = build(
            api,
            q,
            json!({"checkLfjSigned":signed,(mode):fees(cap)}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(conflict["error"], "INVALID_BUILD_REQUEST");
    }
    let checked = build(api, q, body, StatusCode::OK).await;
    let mut expected = latest.clone();
    expected["signedEnvelope"] = json!({"transactionHash":signed["transactionHash"],"signatureVerified":true,"templateMatched":true,"scope":"LOCAL_TYPE_2_ENVELOPE"});
    expected.as_object_mut().unwrap().remove("buildHash");
    expected["buildHash"] = json!(xone_domain::hash(&expected).unwrap());
    assert_eq!(checked, expected);

    let mut binding = signed.clone();
    binding["bindingHash"] = json!("00".repeat(32));
    let mut hash = signed.clone();
    hash["transactionHash"] = json!(format!("0x{}", "00".repeat(32)));
    let rejected = [
        binding,
        hash,
        request(&identity().0, latest, 9, cap),
        request(key, latest, 10, cap),
        request(key, latest, 9, cap + 1),
    ];
    let before = crate::signed_binding::saved(api);
    for wrong in &rejected {
        let mut wrong = wrong.clone();
        wrong["persistBinding"] = json!(true);
        let error = build(
            api,
            q,
            json!({"checkLfjSigned":wrong}),
            StatusCode::UNPROCESSABLE_ENTITY,
        )
        .await;
        assert_eq!(
            error["error"],
            if mixed {
                "LFJ_V3_SIGNED_MISMATCH"
            } else {
                "LFJ_SINGLE_SIGNED_MISMATCH"
            }
        );
    }
    assert!(crate::signed_binding::saved(api) == before);
    let mut persist = signed.clone();
    persist["persistBinding"] = json!(true);
    let body = json!({"checkLfjSigned":persist});
    let registered = build(api, q, body.clone(), StatusCode::OK).await;
    let saved = crate::signed_binding::registered(api, &before, &signed, &registered);
    let retry = build(api, q, body, StatusCode::OK).await;
    assert_eq!(retry["signedEnvelope"], registered["signedEnvelope"]);
    assert!(crate::signed_binding::saved(api) == saved);
    crate::signed_binding::check_frontend(
        api,
        (req, q, None),
        latest,
        &signed,
        &checked,
        &registered,
    )
    .await;
    let captured = serde_json::to_string(&*log.lock().unwrap())
        .unwrap()
        .to_ascii_lowercase();
    for input in rejected.iter().chain([&signed]) {
        let wire = input["signedTransaction"].as_str().unwrap();
        assert!(
            !captured.contains(&wire[wire.len() - 48..]),
            "signature leaked to RPC"
        );
    }
    let approval = &latest["callerApproval"];
    let input = approval["requiredInput"]
        .as_str()
        .unwrap()
        .parse::<u128>()
        .unwrap();
    // Grant, reset, same-block partial spend, and a replacement grant. The
    // replacement keeps the owner, calldata and nonce but doubles both caps.
    let approvals = [(input, 1), (0, 1), (input + 1, 1), (input, 2)].map(|(amount, scale)| {
        let spender = &approval["spender"].as_str().unwrap()[2..];
        let call = json!({"transaction":{"to":approval["token"],
            "data":format!("0x095ea7b3{spender:0>64}{amount:064x}")},
            "lfjFees":{"maxFeePerGas":(cap * scale).to_string()}});
        sign(key, &call, 8, cap * scale, 100_000_000 * scale)["signedTransaction"]
            .as_str()
            .unwrap()
            .to_owned()
    });
    Case {
        latest: latest.clone(),
        signed_transaction: signed["signedTransaction"].as_str().unwrap().into(),
        approvals,
    }
}
