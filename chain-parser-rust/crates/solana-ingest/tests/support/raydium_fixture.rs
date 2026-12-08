use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use xone_config::{Chain, PoolConfig};
use xone_solana_ingest::raydium::RpcAccount;
use xone_solana_ingest::rpc::{CPMM_PROGRAM, TOKEN_PROGRAM};

pub(crate) const AUTH: &str = "GpMZbSM2GgvTKHJirzeGfMFoaZ8UR2X7F4v8vHTvxFbL";
pub(crate) const PROGRAMDATA: &str = "DMawCQzbgNTmbzaESc7o6pvL1KAeetY8zA7jNpzntHhU";
pub(crate) const CLOCK: &str = "SysvarC1ock11111111111111111111111111111111";
pub(crate) const BANK_UNIX_TIMESTAMP: u64 = 1000;
const SYSVAR: &str = "Sysvar1111111111111111111111111111111111111";
pub(crate) const LOADER: &str = "BPFLoaderUpgradeab1e11111111111111111111111";
pub(crate) const LOADER2: &str = "BPFLoader2111111111111111111111111111111111";

pub(crate) fn key(byte: u8) -> String {
    bs58::encode([byte; 32]).into_string()
}
fn hash(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}
pub(crate) fn put_key(data: &mut [u8], offset: usize, key: &str) {
    data[offset..offset + 32].copy_from_slice(&bs58::decode(key).into_vec().unwrap());
}
pub(crate) fn put_u64(data: &mut [u8], offset: usize, n: u64) {
    data[offset..offset + 8].copy_from_slice(&n.to_le_bytes());
}
fn account(owner: &str, data: Vec<u8>, executable: bool) -> RpcAccount {
    RpcAccount {
        owner: owner.into(),
        data,
        executable,
        lamports: 10_000_000,
    }
}

pub(crate) struct Fixture {
    pub(crate) chain: Chain,
    pub(crate) pool: PoolConfig,
    pub(crate) accounts: BTreeMap<String, RpcAccount>,
}
impl Fixture {
    pub(crate) fn new() -> Self {
        let ids = vec![
            key(1),
            "HM5LJoRU1xb4K3op9TGxz6udWZgMgVkPsQhXgMjTkxbL".into(),
            "52dRiRbWkzpdLThFBcdffZM2tcutQd5vP2BSxqeZrMgR".into(),
            "9mppGwQVvK1wnpUPoEyAmiXdJVrvnUYhJMrebeAxWMHu".into(),
            key(5),
            key(6),
        ];
        let code = b"pinned cp-swap fixture code";
        let token_code = b"pinned immutable spl-token fixture code";
        let pool: PoolConfig = serde_json::from_value(json!({
            "id": ids[0], "protocol": "raydium-cpmm-creator", "token0": ids[4], "token1": ids[5],
            "program_id": CPMM_PROGRAM, "accounts": ids,
            "fee_numerator": 2500, "fee_denominator": 1000000,
            "raydium_cpmm": {"expected_programdata": PROGRAMDATA,
                "expected_program_code_sha256": hash(code), "expected_deployed_slot": 50,
                "expected_token_program_code_sha256": hash(token_code)}
        }))
        .unwrap();
        let chain: Chain = serde_json::from_value(json!({
            "key": "solana:mainnet", "owner_service": "test-parser", "assignment_version": 1,
            "genesis_hash": key(20), "rpc_urls": [], "confirmation_tag": "finalized",
            "auto_reorg_window": 32, "pools": [pool]
        }))
        .unwrap();
        let mut state = vec![0; 637];
        state[..8].copy_from_slice(&[247, 237, 227, 245, 215, 195, 222, 70]);
        for (off, address) in [
            (8, ids[3].as_str()),
            (40, &key(9)),
            (72, &ids[1]),
            (104, &ids[2]),
            (136, "8ZomKXgUfMSiNqdBZdADNrPLXMd1gv44ydEFicEFdx8M"),
            (168, &ids[4]),
            (200, &ids[5]),
            (232, TOKEN_PROGRAM),
            (264, TOKEN_PROGRAM),
            (296, "4RMj4iVF4TkHLBTKaJ1Ws8AePaLqraWzmXwdYf2AH4yy"),
        ] {
            put_key(&mut state, off, address);
        }
        state[328] = 253;
        state[330..333].copy_from_slice(&[9, 6, 9]);
        for (off, n) in [
            (333, 1000),
            (341, 17),
            (349, 29),
            (357, 40),
            (365, 42),
            (373, 1000),
            (381, 7),
            (397, 13),
            (405, 19),
        ] {
            put_u64(&mut state, off, n);
        }
        state[389] = 2;
        state[390] = 1;
        let mut cfg = vec![0; 236];
        cfg[..8].copy_from_slice(&[218, 244, 33, 104, 203, 203, 43, 111]);
        cfg[8] = 255;
        cfg[10..12].copy_from_slice(&0x1234u16.to_le_bytes());
        for (off, n) in [
            (12, 2500),
            (20, 120000),
            (28, 40000),
            (108, 500),
            (116, 100000),
        ] {
            put_u64(&mut cfg, off, n);
        }
        put_key(&mut cfg, 44, &key(9));
        put_key(&mut cfg, 76, &key(10));
        let mut accounts = BTreeMap::new();
        accounts.insert(ids[0].clone(), account(CPMM_PROGRAM, state, false));
        accounts.insert(ids[3].clone(), account(CPMM_PROGRAM, cfg, false));
        for (i, amount, decimals) in [(0, 10000, 6), (1, 20000, 9)] {
            let mut vault = vec![0; 165];
            put_key(&mut vault, 0, &ids[4 + i]);
            put_key(&mut vault, 32, AUTH);
            put_u64(&mut vault, 64, amount);
            vault[108] = 1;
            accounts.insert(ids[1 + i].clone(), account(TOKEN_PROGRAM, vault, false));
            let mut mint = vec![0; 82];
            mint[44] = decimals;
            mint[45] = 1;
            accounts.insert(ids[4 + i].clone(), account(TOKEN_PROGRAM, mint, false));
        }
        let mut program = vec![0; 36];
        program[..4].copy_from_slice(&2u32.to_le_bytes());
        put_key(&mut program, 4, PROGRAMDATA);
        accounts.insert(CPMM_PROGRAM.into(), account(LOADER, program, true));
        let mut programdata = vec![0; 45];
        programdata[..4].copy_from_slice(&3u32.to_le_bytes());
        put_u64(&mut programdata, 4, 50);
        programdata[12] = 1;
        put_key(&mut programdata, 13, &key(30));
        programdata.extend_from_slice(code);
        accounts.insert(PROGRAMDATA.into(), account(LOADER, programdata, false));
        accounts.insert(
            TOKEN_PROGRAM.into(),
            account(LOADER2, token_code.to_vec(), true),
        );
        let mut clock = vec![0; 40];
        for (off, n) in [
            (0, 100),
            (8, 900),
            (16, 7),
            (24, 8),
            (32, BANK_UNIX_TIMESTAMP),
        ] {
            put_u64(&mut clock, off, n);
        }
        accounts.insert(CLOCK.into(), account(SYSVAR, clock, false));
        Self {
            chain,
            pool,
            accounts,
        }
    }
    pub(crate) fn data(&mut self, index: usize) -> &mut Vec<u8> {
        &mut self
            .accounts
            .get_mut(&self.pool.accounts[index])
            .unwrap()
            .data
    }
}
