//! All four EVM swap corpora. The two *-wire.json files only test protobuf encoding.
use super::{ledger_mut, maximum, price, reference};
use num_traits::Zero;
use serde::Deserialize;
use std::sync::OnceLock;
use xone_domain::{v3::V3BitmapWord, Amount, Pool};

static TEMPLATES: [OnceLock<Pool>; 2] = [OnceLock::new(), OnceLock::new()];

pub(super) fn template(bsc: bool) -> Pool {
    TEMPLATES[bsc as usize].get().unwrap().clone()
}

#[derive(Deserialize)]
struct Corpus {
    cases: Vec<Case>,
    sequences: Vec<Sequence>,
}

#[derive(Deserialize)]
struct Case {
    index: usize,
    pool: Pool,
    expected: Expected,
    original: Original,
    #[serde(flatten)]
    request: Request,
}

#[derive(Deserialize)]
struct Sequence {
    pool: Pool,
    steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    original: Original,
    #[serde(flatten)]
    request: Request,
    #[serde(flatten)]
    expected: Expected,
}

#[derive(Deserialize)]
struct Request {
    zero_for_one: bool,
    input: String,
    target_output: Option<Amount>,
}

#[derive(Deserialize)]
struct Expected {
    reverted: bool,
    #[serde(default)] // Sequence steps are complete and omit this field.
    partial: bool,
    amount_out: Option<Amount>,
    consumed_in: Option<Amount>,
    expected_pool: Pool,
    canonical_pool: Pool,
}

#[derive(Deserialize)]
struct Original {
    sqrt_price_limit_x96: Amount,
    source_after: Source,
}

#[derive(Deserialize)]
struct Source {
    block: Block,
}

#[derive(Deserialize)]
struct Block {
    number: u64,
    hash: String,
    timestamp: u64,
}

// The second fixture projection is a fresh snapshot with its bitmap window
// centered on the post-swap tick, and the actual receipt's block identity.
fn canonical(mut pool: Pool, block: Block) -> Pool {
    let s = ledger_mut(&mut pool);
    assert_eq!(s.timestamp, block.timestamp);
    s.derived = false;
    s.block_hash = block.hash;
    s.block_number = block.number;
    let core = &mut s.core;
    let word = core.tick.div_euclid(core.tick_spacing).div_euclid(256);
    core.tick_words = (word - 1..=word + 1)
        .map(|word_pos| {
            let mut bitmap = Amount::zero();
            for t in &core.ticks {
                let pos = t.tick.div_euclid(core.tick_spacing);
                if pos.div_euclid(256) == word_pos {
                    bitmap.0.set_bit(pos.rem_euclid(256) as u64, true);
                }
            }
            V3BitmapWord { word_pos, bitmap }
        })
        .collect();
    pool
}

fn check(pool: Pool, request: Request, original: Original, e: Expected, out: bool) -> Pool {
    let zero = request.zero_for_one;
    assert_eq!(request.target_output.is_some(), out);
    let amount = match request.target_output {
        Some(target) => {
            assert_eq!(request.input, format!("-{target}"));
            target
        }
        None => request.input.parse().unwrap(),
    };
    let result = reference(&pool, &amount, zero, out);
    let next = if e.reverted {
        assert!(!e.partial && e.amount_out.is_none() && e.consumed_in.is_none());
        assert_eq!(result.unwrap_err().0, "PANCAKE_LM_LIQUIDITY_CURVE");
        // The EVM reverted atomically. Only the fixture projection marks derived.
        let mut unchanged = pool;
        ledger_mut(&mut unchanged).derived = true;
        unchanged
    } else {
        let q = if e.partial {
            // pancake-{v3-lm,bsc4}-reference.cjs and their exact-out counterparts
            // set a +/-650 limit. The strict router exhausts the supplied words.
            // Replay exactly the independent capacity up to the outermost tick.
            assert_eq!(result.unwrap_err().0, "V3_TICK_RANGE_INCOMPLETE");
            let capacity = Amount(maximum(&pool, zero, out));
            assert!(capacity < amount);
            let mut fill = reference(&pool, &capacity, zero, out).unwrap();
            let s = ledger_mut(&mut fill.next_pool);
            assert!(s.core.liquidity.0.is_zero());
            assert_eq!(s.core.tick, if zero { -601 } else { 600 });
            assert_eq!(
                s.core.sqrt_price_x96.0,
                price(if zero { -600 } else { 600 })
            );
            // The last hop has no liquidity, initialized tick, fee, or transfer.
            let limit: i32 = if zero { -650 } else { 650 };
            assert!(s.ticks.iter().all(|t| t.tick.abs() < limit.abs()));
            s.tick = limit;
            s.core.tick = limit;
            s.core.sqrt_price_x96 = Amount(price(limit));
            assert_eq!(s.core.sqrt_price_x96, original.sqrt_price_limit_x96);
            fill
        } else {
            result.unwrap()
        };
        assert_eq!(Some(q.consumed_in), e.consumed_in);
        assert_eq!(Some(q.amount_out), e.amount_out);
        assert_eq!(q.remaining_in, Amount::zero());
        q.next_pool
    };
    assert_eq!(next, e.expected_pool);
    assert_eq!(
        canonical(next.clone(), original.source_after.block),
        e.canonical_pool
    );
    next
}

pub(super) fn verify() {
    for (profile, bsc) in [("lm", false), ("bsc4", true)] {
        for (kind, out) in [("state", false), ("exact-out", true)] {
            let name = format!("pancake-{profile}-{kind}.json");
            let path = format!("{}/../../test/contracts/{name}", env!("CARGO_MANIFEST_DIR"));
            let data: Corpus = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            let (mut full, mut partial, mut reverted, mut steps) = (0, 0, 0, 0);
            assert_eq!(data.cases.len(), if bsc { 68 } else { 104 });
            assert_eq!(data.sequences.len(), if bsc { 5 } else { 4 });
            if !out {
                TEMPLATES[bsc as usize]
                    .set(data.cases[0].pool.clone())
                    .unwrap();
            }
            for (index, c) in data.cases.into_iter().enumerate() {
                assert_eq!(index, c.index);
                assert_eq!(c.pool.pancake_bsc_lm.is_some(), bsc);
                let status = (c.expected.partial, c.expected.reverted);
                check(c.pool, c.request, c.original, c.expected, out);
                match status {
                    (false, false) => full += 1,
                    (true, false) => partial += 1,
                    (false, true) => reverted += 1,
                    (true, true) => panic!("partial and reverted: {name} #{index}"),
                }
            }
            for seq in data.sequences {
                let mut pool = seq.pool;
                assert_eq!(seq.steps.len(), 3);
                for step in seq.steps {
                    assert!(!step.expected.reverted && !step.expected.partial);
                    pool = check(pool, step.request, step.original, step.expected, out);
                    steps += 1;
                }
            }
            let counts = (full, partial, reverted, steps);
            println!("{name}: (complete, partial, reverted, sequence steps) = {counts:?}");
            assert_eq!(
                counts,
                if bsc {
                    (48, 16, 4, 15)
                } else {
                    (80, 20, 4, 12)
                }
            );
        }
    }
}

#[test]
fn reference_matches_original_evm_swaps() {
    super::fixtures();
}
