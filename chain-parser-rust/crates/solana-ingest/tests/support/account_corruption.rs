//! Single-fault corruption of a complete, admitted Solana account set.
//!
//! A change must be rejected, or become visible in the decoded pool. A change
//! that is accepted without any effect is a failure unless the byte range is
//! listed in `unread` with the reason it cannot affect the pool.
#![allow(dead_code)]
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicUsize, Ordering};

use xone_domain::Pool;
use xone_solana_ingest::raydium::RpcAccount;

const PROGRAM_BYTES: usize = 64 * 1024;
const PROGRAM_POSITIONS: usize = 24;
const WORKERS: usize = 4;

pub type Accounts = BTreeMap<String, RpcAccount>;

pub struct Unread {
    pub account: String,
    pub bytes: Range<usize>,
    pub reason: &'static str,
}

/// One little-endian number read independently of the production decoder.
pub struct Field {
    pub name: &'static str,
    pub account: String,
    pub offset: usize,
    pub width: usize,
    pub signed: bool,
    pub pool: fn(&Pool) -> String,
    /// Candidate values; out-of-range candidates may be rejected.
    pub values: Vec<i128>,
    /// Updates other account bytes that must agree with a changed value.
    pub sync: fn(&mut Accounts, i128),
    pub min_accepted: usize,
}

pub struct Reader<'a> {
    pub name: &'a str,
    pub accounts: Accounts,
    pub decode: Box<dyn Fn(&Accounts) -> xone_domain::Result<Pool> + Send + Sync + 'a>,
    pub unread: Vec<Unread>,
    /// Account ids whose complete absence or metadata is legitimately unused.
    pub optional: Vec<(String, &'static str)>,
    pub fields: Vec<Field>,
    /// Upper bound on flipped byte positions per account. Accounts larger than
    /// `PROGRAM_BYTES` hold program code whose whole content is hashed, so
    /// they use at most `PROGRAM_POSITIONS`.
    pub byte_limit: usize,
}

#[derive(Default, Debug)]
pub struct Report {
    pub accounts: usize,
    pub corrupted: usize,
    pub rejected: usize,
    pub visible: usize,
    pub unread: usize,
    pub field_values: usize,
    pub codes: BTreeMap<String, usize>,
}

pub fn no_sync(_: &mut Accounts, _: i128) {}

pub fn read_le(data: &[u8], offset: usize, width: usize, signed: bool) -> i128 {
    let mut raw = [0u8; 16];
    raw[..width].copy_from_slice(&data[offset..offset + width]);
    if signed && data[offset + width - 1] & 0x80 != 0 {
        raw[width..].fill(0xff);
    }
    i128::from_le_bytes(raw)
}

fn attempt(reader: &Reader, accounts: &Accounts, at: &str) -> Result<xone_domain::Result<Pool>, String> {
    catch_unwind(AssertUnwindSafe(|| (reader.decode)(accounts)))
        .map_err(|_| format!("{} panicked at {at}", reader.name))
}

type Edit = Box<dyn Fn(&mut RpcAccount)>;

/// Edits are applied one at a time to a shared working set, never materialized
/// together: program accounts are megabytes long.
fn changes(account: &RpcAccount, limit: usize) -> Vec<(String, Option<usize>, Edit)> {
    let mut out: Vec<(String, Option<usize>, Edit)> = vec![
        ("owner".into(), None, Box::new(|a| a.owner = "Stake11111111111111111111111111111111111111".into())),
        ("executable".into(), None, Box::new(|a| a.executable = !a.executable)),
        ("empty".into(), None, Box::new(|a| a.data.clear())),
        ("long".into(), None, Box::new(|a| a.data.push(0))),
        ("short".into(), None, Box::new(|a| { a.data.pop(); })),
    ];
    for cut in [1, 7, 8, 9, account.data.len() / 2] {
        out.push((format!("cut-{cut}"), None, Box::new(move |a| a.data.truncate(cut))));
    }
    let limit = if account.data.len() > PROGRAM_BYTES { limit.min(PROGRAM_POSITIONS) } else { limit };
    let len = account.data.len();
    // An odd stride visits every byte position modulo the common field sizes.
    let mut stride = len.div_ceil(limit.max(1)).max(1);
    if stride > 1 {
        stride |= 1;
    }
    for at in (0..len).step_by(stride) {
        out.push(("flip-low".into(), Some(at), Box::new(move |a| a.data[at] ^= 1)));
        out.push(("flip-high".into(), Some(at), Box::new(move |a| a.data[at] ^= 0x80)));
    }
    out
}

#[derive(Default)]
struct AccountResult {
    report: Report,
    used: BTreeSet<usize>,
    silent: Vec<(String, String, Option<usize>)>,
}

fn corrupt_account(
    reader: &Reader,
    base: &Pool,
    optional: &BTreeMap<&str, &str>,
    set: &mut Accounts,
    id: &str,
) -> Result<AccountResult, String> {
    let mut out = AccountResult::default();
    let original = &reader.accounts[id];
    let mut trials = vec![("missing".to_owned(), None, None)];
    trials.extend(changes(original, reader.byte_limit).into_iter().map(|(name, at, edit)| (name, at, Some(edit))));
    for (name, at, edit) in trials {
        match edit {
            None => { set.remove(id); }
            Some(edit) => {
                let account = set.get_mut(id).unwrap();
                edit(account);
                if account.owner == original.owner && account.executable == original.executable && account.data == original.data {
                    continue;
                }
            }
        }
        let label = format!("{id} {name} {at:?}");
        let got = attempt(reader, set, &label);
        set.insert(id.to_owned(), original.clone());
        out.report.corrupted += 1;
        match got? {
            Err(e) => {
                out.report.rejected += 1;
                *out.report.codes.entry(e.0).or_default() += 1;
            }
            Ok(pool) if pool != *base => {
                out.report.visible += 1;
                pool.validate().map_err(|e| format!("{} accepted an invalid pool at {label}: {}", reader.name, e.0))?;
            }
            Ok(_) => {
                let known = reader.unread.iter().position(|u| u.account == id && at.is_some_and(|b| u.bytes.contains(&b)));
                match known {
                    Some(index) => { out.used.insert(index); out.report.unread += 1; }
                    None if at.is_none() && optional.contains_key(id) => out.report.unread += 1,
                    None => out.silent.push((id.to_owned(), name, at)),
                }
            }
        }
    }
    Ok(out)
}

fn accepted_values(reader: &Reader, field: &Field, values: &[i128]) -> Result<BTreeSet<i128>, String> {
    let mut accepted = BTreeSet::new();
    for &value in values {
        let mut set = reader.accounts.clone();
        set.get_mut(&field.account).unwrap().data[field.offset..field.offset + field.width]
            .copy_from_slice(&value.to_le_bytes()[..field.width]);
        (field.sync)(&mut set, value);
        let written = read_le(&set[&field.account].data, field.offset, field.width, field.signed);
        if let Ok(pool) = attempt(reader, &set, field.name)? {
            if (field.pool)(&pool) != written.to_string() {
                return Err(format!("{} field {} decoded {} from {written}", reader.name, field.name, (field.pool)(&pool)));
            }
            pool.validate().map_err(|e| format!("{} field {} value {written} is invalid: {}", reader.name, field.name, e.0))?;
            accepted.insert(written);
        }
    }
    Ok(accepted)
}

pub fn check(reader: &Reader) -> Result<Report, String> {
    let mut report = Report { accounts: reader.accounts.len(), ..Report::default() };
    let base = attempt(reader, &reader.accounts, "baseline")?
        .map_err(|e| format!("{} baseline rejected: {}", reader.name, e.0))?;
    if attempt(reader, &reader.accounts, "baseline")?.map_err(|e| e.0)? != base {
        return Err(format!("{} baseline is not repeatable", reader.name));
    }
    base.validate().map_err(|e| format!("{} baseline pool is invalid: {}", reader.name, e.0))?;
    let optional: BTreeMap<_, _> = reader.optional.iter().map(|(id, why)| (id.as_str(), *why)).collect();
    let ids: Vec<&String> = reader.accounts.keys().collect();
    let next = AtomicUsize::new(0);
    let results = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS.min(ids.len()))
            .map(|_| {
                scope.spawn(|| {
                    let mut set = reader.accounts.clone();
                    let mut done = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(id) = ids.get(index) else { return Ok(done) };
                        done.push((index, corrupt_account(reader, &base, &optional, &mut set, id)?));
                    }
                })
            })
            .collect();
        workers.into_iter().map(|w| w.join().unwrap()).collect::<Result<Vec<_>, String>>()
    })?;
    let mut results: Vec<_> = results.into_iter().flatten().collect();
    results.sort_by_key(|(index, _)| *index);
    let mut used = BTreeSet::new();
    let mut silent = Vec::new();
    for (_, one) in results {
        report.corrupted += one.report.corrupted;
        report.rejected += one.report.rejected;
        report.visible += one.report.visible;
        report.unread += one.report.unread;
        for (code, count) in one.report.codes {
            *report.codes.entry(code).or_default() += count;
        }
        used.extend(one.used);
        silent.extend(one.silent);
    }
    if !silent.is_empty() {
        let mut lines = Vec::<String>::new();
        let mut open: Option<(String, usize, usize)> = None;
        for (id, name, at) in silent {
            match (at, open.as_mut()) {
                (Some(b), Some((account, _, end))) if *account == id && b <= *end + 64 => *end = b,
                (Some(b), _) => {
                    if let Some((account, start, end)) = open.take() { lines.push(format!("{account} bytes {start}..={end}")); }
                    open = Some((id, b, b));
                }
                (None, _) => lines.push(format!("{id} {name}")),
            }
        }
        if let Some((account, start, end)) = open { lines.push(format!("{account} bytes {start}..={end}")); }
        return Err(format!("{} silently accepted: {}", reader.name, lines.join("; ")));
    }
    if let Some(index) = (0..reader.unread.len()).find(|i| !used.contains(i)) {
        let u = &reader.unread[index];
        return Err(format!("{} lists unread {} {:?} but it was never needed", reader.name, u.account, u.bytes));
    }
    if report.codes.len() < 3 {
        return Err(format!("{} reached only {:?}", reader.name, report.codes));
    }
    for field in &reader.fields {
        let original = read_le(&reader.accounts[&field.account].data, field.offset, field.width, field.signed);
        if (field.pool)(&base) != original.to_string() {
            return Err(format!("{} field {} is {} but bytes hold {original}", reader.name, field.name, (field.pool)(&base)));
        }
        let values: Vec<i128> = field.values.iter().copied().filter(|v| *v != original).collect();
        report.field_values += values.len();
        let parts = std::thread::scope(|scope| {
            let workers: Vec<_> = values
                .chunks(values.len().div_ceil(WORKERS).max(1))
                .map(|chunk| scope.spawn(move || accepted_values(reader, field, chunk)))
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect::<Result<Vec<_>, String>>()
        })?;
        let accepted: BTreeSet<i128> = parts.into_iter().flatten().collect();
        if accepted.len() < field.min_accepted {
            return Err(format!("{} field {} accepted only {} values", reader.name, field.name, accepted.len()));
        }
    }
    Ok(report)
}

pub fn run(reader: Reader) {
    let report = check(&reader).unwrap_or_else(|e| panic!("{e}"));
    println!("reader={} {report:?}", reader.name);
}
