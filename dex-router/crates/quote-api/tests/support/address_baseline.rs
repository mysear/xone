use xone_domain::Snapshot;

pub const A: &str = "0x000000000000000000000000000000000000000a";
pub const B: &str = "0x000000000000000000000000000000000000000b";
pub const C: &str = "0x000000000000000000000000000000000000000c";

pub fn baseline() -> Snapshot {
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    map_tokens(&mut bank);
    bank
}

// Keep the shared synthetic bank's pool IDs, token ordering and reserves intact.
pub fn map_tokens(bank: &mut Snapshot) {
    for pool in &mut bank.pools {
        let token0 = match pool.token0.as_str() {
            "A" => A,
            "B" => B,
            "C" => C,
            other => panic!("unexpected baseline token {other}"),
        };
        let token1 = match pool.token1.as_str() {
            "A" => A,
            "B" => B,
            "C" => C,
            other => panic!("unexpected baseline token {other}"),
        };
        pool.token0 = token0.into();
        pool.token1 = token1.into();
    }
}
