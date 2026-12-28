//! The Pump and DLMM profiles pin hashes of the *actual* executable images.
//! Only load those loader accounts and config, never fixture pool states or cases.
use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::Value;

pub(super) fn deployment(file: &str) -> (PoolConfig, Accounts) {
    #[derive(Deserialize)]
    struct Deployment {
        config: PoolConfig,
        shared_accounts: std::collections::BTreeMap<String, Value>,
    }
    #[derive(Deserialize)]
    struct Wrapped {
        decoder: Deployment,
    }
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test/contracts")
        .join(file);
    let input = std::fs::read(path).unwrap();
    let deployment: Deployment = match file {
        "meteora-mm.json" => serde_json::from_slice::<Wrapped>(&input).unwrap().decoder,
        "pump-bonding-decoder.json" => serde_json::from_slice(&input).unwrap(),
        _ => panic!("unknown deployment {file}"),
    };
    let mut accounts = Accounts::new();
    for (address, raw) in deployment.shared_accounts {
        assert_eq!(raw["owner"], "BPFLoaderUpgradeab1e11111111111111111111111");
        assert_eq!(raw["data"][1], "base64");
        accounts.insert(
            address,
            RpcAccount {
                owner: raw["owner"].as_str().unwrap().into(),
                executable: raw["executable"].as_bool().unwrap(),
                lamports: raw["lamports"].as_u64().unwrap(),
                data: STANDARD.decode(raw["data"][0].as_str().unwrap()).unwrap(),
            },
        );
    }
    (deployment.config, accounts)
}

pub(super) fn clock(slot: u64, timestamp: u64) -> RpcAccount {
    let mut data = vec![0; 40];
    put(&mut data, 0, slot.to_le_bytes());
    put(&mut data, 32, timestamp.to_le_bytes());
    account(SYSVAR, data, false)
}

pub(super) fn spl_mint(supply: u64, decimals: u8) -> RpcAccount {
    let mut data = vec![0; 82];
    put(&mut data, 36, supply.to_le_bytes());
    data[44] = decimals;
    data[45] = 1;
    account(TOKEN, data, false)
}

pub(super) fn spl_vault(mint: &str, authority: &str, balance: u64) -> RpcAccount {
    let mut data = vec![0; 165];
    put_key(&mut data, 0, mint);
    put_key(&mut data, 32, authority);
    put(&mut data, 64, balance.to_le_bytes());
    data[108] = 1;
    account(TOKEN, data, false)
}

// Restore just the altered account, leaving multi-megabyte program images in place.
pub(super) fn reject(
    bank: &mut Accounts,
    id: &str,
    change: impl FnOnce(&mut RpcAccount),
    decode: &impl Fn(&Accounts) -> xone_domain::Result<Pool>,
    error: &str,
) {
    let original = bank[id].clone();
    change(bank.get_mut(id).unwrap());
    let actual = decode(bank).expect_err(error);
    assert_eq!(actual.0, error, "account {id}");
    bank.insert(id.into(), original);
}

pub(super) fn corrupt(
    bank: &mut Accounts,
    rng: &mut Rng,
    pool: &str,
    vault: &str,
    decode: &impl Fn(&Accounts) -> xone_domain::Result<Pool>,
    errors: [&str; 5],
    counts: &mut [usize; 7],
) {
    let [length, disc, owner, token, slot] = errors;
    reject(
        bank,
        pool,
        |a| a.data.truncate(rng.next() as usize % a.data.len()),
        decode,
        length,
    );
    counts[0] += 1;
    reject(
        bank,
        pool,
        |a| a.data.push(rng.next() as u8),
        decode,
        length,
    );
    counts[1] += 1;
    reject(bank, pool, |a| rng.flip(&mut a.data[..8]), decode, disc);
    counts[2] += 1;
    reject(
        bank,
        pool,
        |a| {
            let mut key = bytes(&a.owner);
            rng.flip(&mut key);
            a.owner = bs58::encode(key).into_string();
        },
        decode,
        owner,
    );
    counts[3] += 1;
    reject(bank, vault, |a| rng.flip(&mut a.data[..32]), decode, token);
    counts[4] += 1;
    reject(
        bank,
        vault,
        |a| rng.flip(&mut a.data[32..64]),
        decode,
        token,
    );
    counts[5] += 1;
    // RpcAccount has no per-record context. The bank slot is bound to Clock.
    reject(bank, CLOCK, |a| rng.flip(&mut a.data[..8]), decode, slot);
    counts[6] += 1;
}
