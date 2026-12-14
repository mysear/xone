//! Prove the post-transaction balanceOf projections for the pinned LFJ routes.
//! Account codeHash commits directly to the runtime's Keccak digest. For a
//! proxy both the pointer and the implementation account must be proven.
use super::{
    account, err, json, keccak256, nodes, quantity, receipt_bytes, rpc, verify_proof, Api, Nibbles,
    Proof, Result, Value, B256, CHAIN, MISMATCH, U256,
};
use alloy_primitives::b256;
use futures_util::future::try_join_all;
use std::collections::BTreeMap;

const WAVAX: &str = "0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7";
const BTC: &str = "0x152b9d0fdc40c096757f570a51e494bd4b943e50";
const USDC: &str = "0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e";
const USDT: &str = "0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7";
const USDC_V2_2: &str = "0x30dfe0469803bce76f8f62ac24b18d33d3d6ffe6";

struct Layout {
    code: B256,
    balances: u8,
    proxy: Option<B256>,
}

// balanceOf (0x70a08231) mapping locations from the archived runtimes
// pinned by execution-preparation/evm_rpc/lfj_single{,/mixed}.rs.
fn layout(token: &str) -> Result<Layout> {
    Ok(match token {
        BTC => Layout {
            code: b256!("953e52cc9e49cef1765949fbd27c080c820d2162078ce033e1b080867c9e4bd6"),
            balances: 0,
            proxy: None,
        },
        WAVAX => Layout {
            code: b256!("be0979d9ff9e744b48d32e81fd67db0d32dfc74120989df9b7b1588e2aff8597"),
            balances: 3,
            proxy: None,
        },
        USDC => Layout {
            code: b256!("7140a935aa3bb55d334d6d325fea277e47674770b10823feefa6f8b2c58af5fc"),
            balances: 9,
            proxy: Some(b256!(
                "7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3"
            )),
        },
        USDT => Layout {
            code: b256!("fc1ea81db44e2de921b958dc92da921a18968ff3f3465bd475fb86dd1af03986"),
            balances: 51,
            proxy: Some(b256!(
                "360894a13ba1a3210667c828492db98dca3e2076cc3735a920a3ca505d382bbc"
            )),
        },
        _ => return Err(err(MISMATCH)),
    })
}

struct Delegate {
    address: String,
    code: B256,
}

fn delegate(token: &str, word: B256) -> Result<Delegate> {
    if word[..12] != [0; 12] {
        return Err(err(MISMATCH));
    }
    let address = format!("0x{}", hex::encode(&word[12..]));
    let code = match (token, address.as_str()) {
        (USDC, USDC_V2_2) => {
            b256!("4ff47fa5d29bc7c2d76a746ea8b176d9509b49dd16d974a186d94af41ecf6d62")
        }
        (USDC, "0xa3fa3d254bf6af295b5b22cc6730b04144314890") => {
            b256!("0d7dde7ac21a8d1bb72a85526e6e68a3de96e7a24504e0dfe7f95287920569ce")
        }
        (USDT, "0xba2a995bd4ab9e605454ccef88169352cd5f75a6") => {
            b256!("48e8de4f461df8825adf6a95d8961532f1845662de2c6c92868dc5b473124b54")
        }
        _ => return Err(err(MISMATCH)),
    };
    Ok(Delegate { address, code })
}

fn physical(mut slot: B256) -> B256 {
    // Coreth reserves bit zero of the first byte for the asset partition.
    slot[0] &= 0xfe;
    slot
}

fn mapping(owner: &str, slot: B256) -> Result<B256> {
    let mut key = [0; 64];
    key[12..32].copy_from_slice(&receipt_bytes::<20>(&json!(owner))?);
    key[32..].copy_from_slice(slot.as_slice());
    Ok(keccak256(&key).into())
}

fn balance_key(owner: &str, slot: u8) -> Result<B256> {
    Ok(physical(mapping(owner, U256::from(slot).into())?))
}

fn allowance_key(owner: &str, spender: &str, slot: u8) -> Result<B256> {
    // The first hash is the nested mapping's Solidity seed. Coreth only
    // partitions the final SLOAD address.
    let inner = mapping(owner, U256::from(slot).into())?;
    Ok(physical(mapping(spender, inner)?))
}

fn storage(root: B256, proofs: &Value, key: B256) -> Result<B256> {
    let entry = proofs
        .as_array()
        .and_then(|entries| {
            let expected = format!("{key:#x}");
            entries.iter().find(|entry| entry["key"] == expected)
        })
        .ok_or_else(|| err(MISMATCH))?;
    let value = quantity(&entry["value"])?.to_be_bytes()?;
    let encoded = (value != [0; 32]).then(|| alloy_rlp::encode(U256::from_be_bytes(value)));
    verify_proof(
        root,
        Nibbles::unpack(keccak256(key.as_slice())),
        encoded,
        &nodes(&entry["proof"])?,
    )
    .map_err(|_| err(MISMATCH))?;
    Ok(value.into())
}

struct Plan<'a> {
    token: &'a str,
    layout: Layout,
    keys: BTreeMap<B256, &'a str>,
    allowance: Option<(B256, U256)>,
}

impl<'a> Plan<'a> {
    fn new(token: &'a str, owners: &'a Value) -> Result<Self> {
        let layout = layout(token)?;
        let mut keys = BTreeMap::new();
        for owner in owners.as_object().ok_or_else(|| err(MISMATCH))?.keys() {
            let key = balance_key(owner, layout.balances)?;
            if Some(key) == layout.proxy.map(physical) || keys.insert(key, owner.as_str()).is_some()
            {
                return Err(err(MISMATCH));
            }
        }
        if keys.is_empty() {
            return Err(err(MISMATCH));
        }
        Ok(Self {
            token,
            layout,
            keys,
            allowance: None,
        })
    }

    fn include_allowance(&mut self, observation: &Value) -> Result<()> {
        let bad = || err(MISMATCH);
        // In all supported layouts the nested allowance mapping follows
        // the balances mapping. No packed balance flags apply to allowances.
        let key = allowance_key(
            observation["owner"].as_str().ok_or_else(bad)?,
            observation["spender"].as_str().ok_or_else(bad)?,
            self.layout.balances + 1,
        )?;
        if self.keys.contains_key(&key) || self.layout.proxy.map(physical) == Some(key) {
            return Err(bad());
        }
        let after = U256::from_str_radix(observation["after"].as_str().ok_or_else(bad)?, 10)
            .map_err(|_| bad())?;
        self.allowance = Some((key, after));
        Ok(())
    }

    fn slots(&self) -> Vec<String> {
        self.keys
            .keys()
            .copied()
            .chain(self.layout.proxy.map(physical))
            .chain(self.allowance.map(|(key, _)| key))
            .map(|key| format!("{key:#x}"))
            .collect()
    }

    fn verify(&self, root: B256, proof: &Value) -> Result<(Value, Option<Delegate>)> {
        let count = self.keys.len()
            + usize::from(self.layout.proxy.is_some())
            + usize::from(self.allowance.is_some());
        let leaf = account(root, &json!(self.token), proof, count)?;
        if leaf.code_hash != self.layout.code {
            return Err(err(MISMATCH));
        }
        // Every requested key is distinct and the response length is exact.
        // Looking up each key tolerates reordering but rejects duplicates.
        let read = |key| storage(leaf.storage_root, &proof["storageProof"], key);
        if let Some((key, expected)) = self.allowance {
            if U256::from_be_bytes(read(key)?.0) != expected {
                return Err(err(MISMATCH));
            }
        }
        let implementation = self
            .layout
            .proxy
            .map(|slot| delegate(self.token, read(physical(slot))?))
            .transpose()?;
        let mut after = json!({});
        for (&key, &owner) in &self.keys {
            let mut word = read(key)?;
            // Only FiatTokenV2_2 masks the blacklist bit (runtime PC 0x41da).
            // The historical implementation returns all 256 bits at 0x2798.
            if implementation
                .as_ref()
                .is_some_and(|d| d.address == USDC_V2_2)
            {
                word[0] &= 0x7f;
            }
            after[owner] = json!(U256::from_be_bytes(word.0).to_string());
        }
        Ok((after, implementation))
    }
}

pub(in super::super) fn approval_token(token: &str, mixed: bool) -> bool {
    matches!((mixed, token), (true, BTC | USDT) | (false, WAVAX | USDC))
}

async fn read_plan(api: &Api, proof: &Proof, plan: &Plan<'_>) -> Result<(Value, Option<Delegate>)> {
    let bad = || err(MISMATCH);
    let root = B256::from(receipt_bytes::<32>(&proof.state_root)?);
    let read = |address: &str, slots: Vec<String>| {
        rpc(
            api,
            CHAIN,
            "eth_getProof",
            json!([address, slots, {"blockHash":proof.block["hash"],"requireCanonical":true}]),
        )
    };
    let response = read(plan.token, plan.slots()).await?;
    let (after, implementation) = plan.verify(root, &response).map_err(|_| bad())?;
    if let Some(d) = &implementation {
        let response = read(&d.address, vec![]).await?;
        let leaf = account(root, &json!(d.address), &response, 0).map_err(|_| bad())?;
        if leaf.code_hash != d.code {
            return Err(bad());
        }
    }
    Ok((after, implementation))
}

/// Observe the implementation and allowance at the end of the execution
/// block. A later call in the same block may have spent the allowance.
pub(in super::super) async fn approval(
    api: &Api,
    proof: &Proof,
    token: &str,
    owner: &str,
    spender: &str,
    prove: bool,
) -> Result<(String, Option<Value>)> {
    use super::super::super::{allowance, receipt_hex, token_read, BalancePoint};
    let hash = proof.block["hash"].as_str().ok_or_else(|| err(MISMATCH))?;
    let at = json!({"blockHash":hash,"requireCanonical":true});
    let check_code = |address: &str, expected: B256| {
        let params = json!([address, at]);
        async move {
            let code = rpc(api, CHAIN, "eth_getCode", params).await?;
            let bytes = hex::decode(receipt_hex(&code)?).map_err(|_| err(MISMATCH))?;
            if B256::from(keccak256(&bytes)) != expected {
                return Err(err(MISMATCH));
            }
            Ok(())
        }
    };
    let layout = layout(token)?;
    check_code(token, layout.code).await?;
    let implementation = if let Some(slot) = layout.proxy {
        let raw = rpc(
            api,
            CHAIN,
            "eth_getStorageAt",
            json!([token, format!("{slot:#x}"), at]),
        )
        .await?;
        let d = delegate(token, receipt_bytes::<32>(&raw)?.into())?;
        check_code(&d.address, d.code).await?;
        Some(d.address)
    } else {
        None
    };
    let after = token_read(
        api,
        CHAIN,
        allowance::call(owner, token, spender),
        BalancePoint::Block(hash, None),
    )
    .await?
    .to_string();
    if !prove {
        return Ok((after, None));
    }
    if proof.commitment["windowEnd"] != proof.block["number"] {
        return Err(err(MISMATCH));
    }
    let mut plan = Plan {
        token,
        layout,
        keys: BTreeMap::new(),
        allowance: None,
    };
    plan.include_allowance(&json!({"owner":owner,"spender":spender,"after":after}))?;
    let (_, proven) = read_plan(api, proof, &plan).await?;
    if proven.map(|d| d.address) != implementation {
        return Err(err(MISMATCH));
    }
    let evidence = json!({"stateRoot":proof.state_root,"anchorHash":proof.commitment["anchorHash"],
        "blockHash":hash,"token":token,"owner":owner,"spender":spender,"allowanceAfter":after});
    Ok((after, Some(evidence)))
}

pub(in super::super) async fn tokens(api: &Api, proof: &Proof, balances: &Value) -> Result<Value> {
    let bad = || err(MISMATCH);
    let observed = balances["tokens"]
        .as_object()
        .filter(|m| !m.is_empty())
        .ok_or_else(bad)?;
    let allowance = balances.get("allowance");
    let checks = observed.iter().map(|(token, owners)| async move {
        let mut plan = Plan::new(token, owners)?;
        if let Some(observation) = allowance.filter(|a| a["token"] == token.as_str()) {
            plan.include_allowance(observation)?;
        }
        let (after, _) = read_plan(api, proof, &plan).await?;
        if plan
            .keys
            .values()
            .any(|&owner| owners[owner]["after"] != after[owner])
        {
            return Err(bad());
        }
        Ok((token, after))
    });
    let tokens: BTreeMap<_, _> = try_join_all(checks).await?.into_iter().collect();
    let mut result = json!({"stateRoot":proof.state_root, "anchorHash":proof.commitment["anchorHash"],
        "blockHash":proof.block["hash"], "tokens":tokens});
    if let Some(a) = allowance {
        if !observed.contains_key(a["token"].as_str().ok_or_else(bad)?) {
            return Err(bad());
        }
        result["allowance"] = json!({"token":a["token"],"owner":a["owner"],
            "spender":a["spender"],"after":a["after"]});
    }
    Ok(result)
}

#[test]
fn allowance_uses_unpartitioned_mapping_seed_and_full_width_amount() {
    let owner = "0x1111111111111111111111111111111111111111";
    let spender = "0x2222222222222222222222222222222222222222";
    let balances = json!({(owner):{"after":"0"}});
    let mut plan = Plan::new(USDC, &balances).unwrap();
    plan.include_allowance(&json!({"owner":owner,"spender":spender,"after":U256::MAX.to_string()}))
        .unwrap();
    // ABI-encoded slot 10 yields an inner hash starting 0x03 and an outer
    // hash starting 0xd3, of which only the latter gets the Coreth mask.
    assert_eq!(
        plan.allowance,
        Some((
            b256!("d2cdd44d7d7ece8c5edc9108997693ec601b7c3096f834862b79eeb60139b9f7"),
            U256::MAX
        ))
    );
    assert_eq!(plan.slots().len(), 3);
}

#[test]
fn archived_coreth_token_proofs_at_99661976() {
    use std::{path::Path, process::Command};
    let load = |suffix: &str| -> Value {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../test/fixtures/native-contract-storage/testdata")
            .join(format!("avalanche-99661976{suffix}.json.gz"));
        let bytes = Command::new("gzip").arg("-dc").arg(path).output().unwrap();
        assert!(bytes.status.success());
        serde_json::from_slice(&bytes.stdout).unwrap()
    };
    let result = |entry: &Value| {
        let response: Value = serde_json::from_str(entry["response"].as_str().unwrap()).unwrap();
        response["result"].clone()
    };
    let headers = load("");
    let target = result(&headers["99661976"]);
    let anchor = result(&headers["99661982"]);
    assert_eq!(anchor["settledHeight"], target["number"]);
    let root = B256::from(receipt_bytes::<32>(&anchor["stateRoot"]).unwrap());
    let stale = B256::from(receipt_bytes::<32>(&target["stateRoot"]).unwrap());
    let post = load("-v3-post-access-state");
    let window = load("-window-state");
    for (archive, token, expected) in [
        (
            &post,
            WAVAX,
            json!({
                "0x030b6d2b19a834535987f20ca2958039b572694c":"46",
                "0x29deccd2f4fdb046d24585d01b1dcdfb902acacd":"82542890832592",
                "0xc010a798f9eed73395a9c72520298ba33a48a2b7":"4163221974011480643",
                "0xc4729e56b831d74bbc18797e0e17a295fa77488c":"171132324650470389",
                "0xdb66686ac8bea67400cf9e5dd6c8849575b90148":"975955459977656",
                "0xfae3f424a0a47706811521e3ee268f00cfb5c45e":"272364874699926020822791"
            }),
        ),
        (
            &post,
            USDC,
            json!({
                "0x06380c0e0912312b5150364b9dc4542ba0dbbc85":"205658236598",
                "0x29deccd2f4fdb046d24585d01b1dcdfb902acacd":"0",
                "0xfae3f424a0a47706811521e3ee268f00cfb5c45e":"391941420472"
            }),
        ),
        (
            &window,
            USDT,
            json!({
                "0x0a7e3e04fb45af4233a27bcf23f2c94f5babcf39":"3894672704080",
                "0x6e591317c2595e446928b50096770a273f17538a":"61828177171",
                "0xf89d7b9c864f589bbf53a82105107622b35eaa40":"3894694934399"
            }),
        ),
    ] {
        let get = |address: &str| {
            let entry = &archive[format!("{address}-eth_getProof")];
            assert_eq!(entry["request"]["params"][2]["blockHash"], target["hash"]);
            result(entry)
        };
        let plan = Plan::new(token, &expected).unwrap();
        let mut proof = get(token);
        // The archives also requested non-balance slots. Keep exactly the
        // requested entries, retaining all original paths, values and nodes.
        let slots = plan.slots();
        proof["storageProof"]
            .as_array_mut()
            .unwrap()
            .retain(|row| slots.iter().any(|key| row["key"] == *key));
        let (after, implementation) = plan.verify(root, &proof).unwrap();
        assert_eq!(after, expected);
        if let Some(d) = implementation {
            let response = get(&d.address);
            assert_eq!(
                account(root, &json!(d.address), &response, 0)
                    .unwrap()
                    .code_hash,
                d.code
            );
        }
        assert!(plan.verify(stale, &proof).is_err());
        proof["storageProof"][1] = proof["storageProof"][0].clone();
        assert!(plan.verify(root, &proof).is_err());
    }
}
