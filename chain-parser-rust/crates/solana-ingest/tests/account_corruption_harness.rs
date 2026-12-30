//! The corruption harness must itself reject the mistakes it exists to find.
#[path = "support/account_corruption.rs"]
mod account_corruption;
#[path = "support/raydium_fixture.rs"]
mod raydium_fixture;

use account_corruption::{check, no_sync, Accounts, Field, Reader, Unread};
use raydium_fixture::{Fixture, CLOCK};
use xone_solana_ingest::raydium::decode_raydium_cpmm;

fn reader(f: &Fixture) -> Reader<'_> {
    Reader {
        name: "raydium-cpmm",
        accounts: f.accounts.clone(),
        decode: Box::new(|a: &Accounts| decode_raydium_cpmm(&f.chain, &f.pool, a, 100)),
        unread: vec![],
        optional: vec![],
        fields: vec![],
        byte_limit: 400,
    }
}

#[test]
fn harness_reports_every_silently_accepted_byte() {
    let f = Fixture::new();
    let error = check(&reader(&f)).unwrap_err();
    println!("{error}");
    assert!(error.contains("silently accepted"), "{error}");
}

#[test]
fn harness_rejects_panics_stale_pools_and_wrong_fields() {
    let f = Fixture::new();
    let good = decode_raydium_cpmm(&f.chain, &f.pool, &f.accounts, 100).unwrap();
    let mut panicking = reader(&f);
    panicking.decode = Box::new(|a| Ok(decode_raydium_cpmm(&f.chain, &f.pool, a, 100).unwrap()));
    assert!(check(&panicking).unwrap_err().contains("panicked"));

    let mut stale = reader(&f);
    stale.decode = Box::new(|a| decode_raydium_cpmm(&f.chain, &f.pool, a, 100).map(|_| good.clone()));
    let error = check(&stale).unwrap_err();
    assert!(error.contains(CLOCK) || error.contains(&f.pool.id), "{error}");

    let mut broken = reader(&f);
    broken.decode = Box::new(|_| Err(xone_domain::Error("ALWAYS".into())));
    assert!(check(&broken).unwrap_err().contains("baseline rejected"));

    let mut unneeded = reader(&f);
    unneeded.unread = f.accounts.iter().map(|(id, a)| Unread { account: id.clone(), bytes: 0..a.data.len(), reason: "test" }).collect();
    unneeded.optional = f.accounts.keys().map(|id| (id.clone(), "test")).collect();
    assert!(check(&unneeded).unwrap_err().contains("never needed"));

    // With only the ranges that are really needed, a wrong offset is caught.
    let mut wrong = reader(&f);
    wrong.unread = std::mem::take(&mut unneeded.unread);
    wrong.optional = unneeded.optional.clone();
    loop {
        match check(&wrong) {
            Err(e) if e.contains("never needed") => {
                let index = wrong.unread.iter().position(|u| e.contains(&format!("{} {:?}", u.account, u.bytes))).unwrap();
                wrong.unread.remove(index);
            }
            Err(e) => panic!("{e}"),
            Ok(report) => { println!("{report:?}"); assert!(report.rejected > 0 && report.visible > 0); break; }
        }
    }
    let state = |offset| Field {
        name: "protocol_fees0", account: f.pool.id.clone(), offset, width: 8, signed: false,
        pool: |p| p.raydium_cpmm.as_ref().unwrap().protocol_fees0.to_string(),
        values: (0..120).collect(), sync: no_sync, min_accepted: 100,
    };
    wrong.fields = vec![state(341)];
    check(&wrong).unwrap();
    wrong.fields = vec![state(349)];
    println!("{}", check(&wrong).unwrap_err());
}
