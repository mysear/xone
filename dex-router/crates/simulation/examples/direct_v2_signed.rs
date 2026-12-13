//! Offline fixture adapter. Never accept signed bytes on the command line.
use serde_json::{json, Value};
use std::io::{self, Read};
use xone_simulation::direct_v2_signed::{verify, Review};

fn run() -> Result<Value, String> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let invalid = || "INVALID_DIRECT_V2_REVIEW".to_owned();
    let mut input = Vec::new();
    io::stdin()
        .lock()
        .take(LIMIT + 1)
        .read_to_end(&mut input)
        .map_err(|_| invalid())?;
    if input.len() > LIMIT as usize {
        return Err(invalid());
    }
    let review: Review = serde_json::from_slice(&input).map_err(|_| invalid())?;
    let verified = verify(&review).map_err(|e| e.0)?;
    let mut report = json!(verified);
    report["ok"] = true.into();
    Ok(report)
}

fn main() {
    let result = run().unwrap_or_else(|error| json!({"ok":false,"error":error}));
    println!("{result}");
}
