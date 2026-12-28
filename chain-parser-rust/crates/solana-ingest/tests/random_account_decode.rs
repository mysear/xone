//! Independent little-endian writers for the account layouts pinned by solana-ingest.
//! No RPC or shared RNG state. Every sample has to succeed before it can be counted.
use curve25519_dalek::edwards::CompressedEdwardsY;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use xone_config::{Chain, PoolConfig};
use xone_domain::Pool;
use xone_solana_ingest::raydium::RpcAccount;

#[path = "random_account_decode/clmm.rs"]
mod clmm;
#[path = "random_account_decode/cpmm.rs"]
mod cpmm;
#[path = "random_account_decode/meteora.rs"]
mod meteora;
#[path = "random_account_decode/orca.rs"]
mod orca;
#[path = "random_account_decode/programs.rs"]
mod programs;
#[path = "random_account_decode/pump.rs"]
mod pump;

const SAMPLES: usize = 200;
const TRIALS: usize = 30;
const CLOCK: &str = "SysvarC1ock11111111111111111111111111111111";
const SYSVAR: &str = "Sysvar1111111111111111111111111111111111111";
const TOKEN: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
const LOADER: &str = "BPFLoaderUpgradeab1e11111111111111111111111";
const LOADER2: &str = "BPFLoader2111111111111111111111111111111111";
const SYSTEM: &str = "11111111111111111111111111111111";
type Accounts = BTreeMap<String, RpcAccount>;

struct Rng(u64);

impl Rng {
    // SplitMix64, with independent seeds per test.
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn wide(&mut self) -> u128 {
        (u128::from(self.next()) << 64) | u128::from(self.next())
    }

    fn edge(&mut self, i: usize) -> u64 {
        match i % 16 {
            0 => 0,
            1 => 1,
            2 => (1 << 63) - 1,
            3 => 1 << 63,
            4 => (1 << 63) + 1,
            5 => u64::MAX,
            _ => self.next(),
        }
    }

    fn edge128(&mut self, i: usize) -> u128 {
        match i % 16 {
            0..=4 => self.edge(i).into(),
            5 => u128::MAX,
            6 => u64::MAX.into(),
            _ => self.wide(),
        }
    }

    fn flip(&mut self, data: &mut [u8]) {
        let bit = (self.next() as usize) % (data.len() * 8);
        data[bit / 8] ^= 1 << (bit % 8);
    }
}

fn key(n: u8) -> String {
    bs58::encode([n; 32]).into_string()
}

fn bytes(k: &str) -> Vec<u8> {
    bs58::decode(k).into_vec().unwrap()
}

fn put_key(data: &mut [u8], offset: usize, k: &str) {
    data[offset..offset + 32].copy_from_slice(&bytes(k));
}

fn put<const N: usize>(data: &mut [u8], offset: usize, value: [u8; N]) {
    data[offset..offset + N].copy_from_slice(&value);
}

// Solana's canonical PDA is the highest bump whose hash is off the curve.
fn pda(seeds: &[&[u8]], program: &str) -> (String, u8) {
    let program = bytes(program);
    let mut prefix = Sha256::new();
    for seed in seeds {
        prefix.update(seed);
    }
    for bump in (0..=255u8).rev() {
        let hash: [u8; 32] = prefix
            .clone()
            .chain_update([bump])
            .chain_update(&program)
            .chain_update(b"ProgramDerivedAddress")
            .finalize()
            .into();
        if CompressedEdwardsY(hash).decompress().is_none() {
            return (bs58::encode(hash).into_string(), bump);
        }
    }
    panic!("no canonical bump");
}

fn account(owner: &str, data: Vec<u8>, executable: bool) -> RpcAccount {
    RpcAccount {
        owner: owner.into(),
        data,
        executable,
        lamports: 1_000_000_000,
    }
}

const CODE: &[u8] = b"synthetic pinned loader code";
const TOKEN_CODE: &[u8] = b"synthetic SPL code";
fn hash(code: &[u8]) -> String {
    format!("{:x}", Sha256::digest(code))
}

// Same-bank dependencies shared by Whirlpool and CP-Swap.
struct Bank {
    slot: u64,
    epoch: u64,
    now: u64,
    accounts: Accounts,
}

impl Bank {
    fn new(program: &str, pd: &str, rng: &mut Rng, i: usize) -> Self {
        let mut executable = vec![0; 36];
        put(&mut executable, 0, 2u32.to_le_bytes());
        put_key(&mut executable, 4, pd);
        let mut deployment = vec![0; 45];
        put(&mut deployment, 0, 3u32.to_le_bytes());
        put(&mut deployment, 4, 50u64.to_le_bytes());
        deployment.extend_from_slice(CODE);

        let slot = rng.edge(i + 7).max(50);
        let epoch = rng.edge(i + 4);
        let now = 1_700_000_000 + rng.next() % 100_000_000;
        let mut clock = vec![0; 40];
        put(&mut clock, 0, slot.to_le_bytes());
        put(&mut clock, 16, epoch.to_le_bytes());
        put(&mut clock, 32, (now as i64).to_le_bytes());
        let accounts = Accounts::from([
            (program.into(), account(LOADER, executable, true)),
            (pd.into(), account(LOADER, deployment, false)),
            (TOKEN.into(), account(LOADER2, TOKEN_CODE.to_vec(), true)),
            (CLOCK.into(), account(SYSVAR, clock, false)),
        ]);
        Self {
            slot,
            epoch,
            now,
            accounts,
        }
    }

    fn spl(&mut self, mint_key: &str, vault_key: &str, authority: &str, decimals: u8, raw: u64) {
        let mut mint = vec![0; 82];
        mint[44] = decimals;
        mint[45] = 1;
        let mut vault = vec![0; 165];
        put_key(&mut vault, 0, mint_key);
        put_key(&mut vault, 32, authority);
        put(&mut vault, 64, raw.to_le_bytes());
        vault[108] = 1;
        self.accounts
            .insert(mint_key.into(), account(TOKEN, mint, false));
        self.accounts
            .insert(vault_key.into(), account(TOKEN, vault, false));
    }
}

fn finalized(pool: &PoolConfig) -> Chain {
    serde_json::from_value(json!({
        "key":"solana:test", "owner_service":"test-parser", "assignment_version":1,
        "genesis_hash":key(17), "rpc_urls":[], "confirmation_tag":"finalized",
        "auto_reorg_window":32, "pools":[pool]
    }))
    .unwrap()
}

fn check_pair(pool: &Pool, config: &PoolConfig, fee: u64) {
    assert_eq!(pool.chain_key, "solana:test");
    assert_eq!(pool.pool_id, config.id);
    assert_eq!(pool.protocol, config.protocol);
    assert_eq!(pool.token0, config.token0);
    assert_eq!(pool.token1, config.token1);
    assert_eq!(pool.fee_numerator, fee);
    assert_eq!(pool.fee_denominator, 1_000_000);
    assert_eq!(pool.token_behavior, "standard");
}

struct Corruptions<'a> {
    accounts: &'a Accounts,
    decode: &'a dyn Fn(&Accounts) -> xone_domain::Result<Pool>,
    counts: &'a mut BTreeMap<&'static str, usize>,
}

impl Corruptions<'_> {
    // Each edit starts from the exact map that just passed all positive assertions.
    #[track_caller]
    fn reject(
        &mut self,
        name: &'static str,
        id: &str,
        error: &str,
        edit: impl FnOnce(&mut RpcAccount),
    ) {
        let mut bad = self.accounts.clone();
        edit(bad.get_mut(id).unwrap());
        let Err(e) = (self.decode)(&bad) else {
            panic!("accepted corruption {name} at {id}")
        };
        assert_eq!(e.0, error, "{name} at {id}");
        *self.counts.entry(name).or_default() += 1;
    }

    fn common(&mut self, p: &PoolConfig, rng: &mut Rng, discriminator_error: &str) {
        let id = &p.id;
        let vault = &p.accounts[1 + rng.next() as usize % 2];
        let layout = "ACCOUNT_OWNER_OR_LAYOUT";
        self.reject("truncate", id, layout, |a| {
            a.data.truncate(a.data.len() - 1 - rng.next() as usize % 16)
        });
        self.reject("extend", id, layout, |a| a.data.push(rng.next() as u8));
        self.reject("discriminator", id, discriminator_error, |a| {
            rng.flip(&mut a.data[..8])
        });
        self.reject("owner", id, layout, |a| {
            a.owner = key(1 + (rng.next() % 254) as u8)
        });
        self.reject("mint", vault, "POOL_ACCOUNT_IDENTITY", |a| {
            rng.flip(&mut a.data[..32])
        });
        self.reject("authority", vault, "POOL_ACCOUNT_IDENTITY", |a| {
            rng.flip(&mut a.data[32..64])
        });
        // RpcAccount carries no slot. The common bank slot must match the Clock account.
        self.reject("slot", CLOCK, "CLOCK_CONTEXT_MISMATCH", |a| {
            rng.flip(&mut a.data[..8])
        });
    }
}
