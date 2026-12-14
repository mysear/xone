use super::Store;
use serde_json::{json, Value};
use xone_domain::Snapshot;

fn bank_hash(slot: u8) -> String {
    bs58::encode([slot; 32]).into_string()
}

fn evidence(slot: u8, parent: u8, session: &str) -> Value {
    json!({
        "version": 1, "kind": "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK",
        "source_id": "native-source", "session_id": session,
        "proto_commit": crate::stream::PROJECTION_SCHEMA_COMMIT,
        "bank_id": slot, "wal_generation": 1, "wal_cursor": slot,
        "wal_record_sha256": "a".repeat(64), "manifest_sha256": format!("{slot:064x}"),
        "manifest_bytes": 1024, "catalog_revision": 1, "catalog_identity": "c".repeat(64),
        "bank_account_state": {
            "scope_sha256": "e".repeat(64), "state_sha256": format!("{slot:064x}"),
        },
        "finalized_witness": {
            "source_sha256": "d".repeat(64), "slot": slot,
            "blockhash": bank_hash(slot), "parent_slot": parent,
            "previous_blockhash": bank_hash(parent),
        },
    })
}

fn handoff(slot: u8, parent: u8) -> [Snapshot; 2] {
    let mut before = crate::owner_baseline::snapshot(xone_observability::now_ms());
    let old = evidence(100, 99, "old");
    before.source = old.to_string();
    let mut after = before.clone();
    let mut added = after.pools[0].clone();
    added.pool_id = bank_hash(80);
    after.pools.push(added);
    // archive-v1 carries the Bank slot only on the snapshot reference.
    after.reference.scope_hash = xone_domain::scope_hash(&after.pools).unwrap();
    after.reference.block.number_or_slot = slot.into();
    after.reference.block.hash = bank_hash(slot);
    after.reference.block.parent_hash = bank_hash(parent);
    after.reference.journal_seq = 2;
    after.reference.online_generation = 2;
    let mut source = evidence(slot, parent, "new");
    let old_source = serde_json::from_value::<crate::service::StreamEvidence>(old.clone()).unwrap();
    source["scope_transition"] = json!({
        "version": 1, "previous": before.reference,
        "previous_manifest_sha256": old["manifest_sha256"],
        "previous_accounts": old["bank_account_state"],
        "previous_native": crate::service::scope_transition::ScopeTransitionOrigin::from(&old_source),
        "source_id": source["source_id"], "session_id": source["session_id"],
        "first_bank": {"slot": 103, "bank_id": 103},
        "first_bank_blockhash": bank_hash(103), "first_manifest_sha256": format!("{:064x}", 103),
        "parent_accounts": old["bank_account_state"], "shared_accounts": old["bank_account_state"],
        "shared_count": 1,
    });
    after.source = source.to_string();
    [before, after]
}

#[test]
fn reopened_scope_handoff_rechecks_origin_and_finality_with_skipped_slots() {
    // Slot 103 starts the new session. The first published snapshot may be later.
    for (slot, parent) in [(103, 100), (105, 103)] {
        let [before, after] = handoff(slot, parent);
        let earlier = before.reference.block.timestamp_ms - 1;
        let path =
            std::env::temp_dir().join(format!("handoff-reopen-{}-{slot}", std::process::id()));
        let mut store = Store::open(
            &path,
            &before.reference.owner_service,
            before.reference.owner_assignment_version,
        )
        .unwrap();
        store.publish_baseline(before).unwrap();
        store.publish_baseline(after).unwrap();
        store.reopen().unwrap();
        let pair = serde_json::to_value(store.scope_handoff(1).unwrap().unwrap()).unwrap();
        assert_eq!(
            pair["observations"][1]["snapshot_ref"]["block"]["number_or_slot"],
            slot
        );
        assert!(store.scope_handoff(2).unwrap().is_none());
        let key = b"native-scope-handoff/00000000000000000002";
        let original = store.db.get(key).unwrap().unwrap();
        let reject = |store: &mut Store, field: &str, replacement: Value| {
            let mut rows: Value = serde_json::from_slice(&original).unwrap();
            let value = rows.pointer_mut(field).unwrap();
            assert_ne!(*value, replacement);
            *value = replacement;
            store
                .db
                .put(key, serde_json::to_vec(&rows).unwrap())
                .unwrap();
            store.reopen().unwrap();
            assert_eq!(
                store.scope_handoff(1).err().unwrap().0,
                "SCOPE_HANDOFF_CORRUPT",
                "{field}"
            );
        };
        for (field, replacement) in [
            ("/1/snapshot_ref/block/timestamp_ms", json!(earlier)),
            ("/0/owner_source/manifest_sha256", json!("1".repeat(64))),
            ("/0/owner_source/wal_cursor", json!(88)),
            ("/0/owner_source/source_id", json!("other")),
            ("/0/owner_source/catalog_revision", Value::Null),
            ("/0/owner_source/bank_account_state", Value::Null),
            (
                "/0/owner_source/bank_account_state/state_sha256",
                json!("2".repeat(64)),
            ),
            ("/0/owner_source/finalized_witness/slot", json!(99)),
            (
                "/1/owner_source/finalized_witness/blockhash",
                json!(bank_hash(15)),
            ),
            ("/1/owner_source/finalized_witness/parent_slot", json!(99)),
            ("/1/owner_source/session_id", json!("old")),
            (
                "/1/owner_source/scope_transition/previous_native/wal_generation",
                json!(2),
            ),
            (
                "/1/owner_source/scope_transition/previous_native",
                Value::Null,
            ),
            (
                "/1/owner_source/scope_transition/first_bank_blockhash",
                json!(bank_hash(102)),
            ),
        ] {
            reject(&mut store, field, replacement);
        }
        if slot == 103 {
            reject(
                &mut store,
                "/1/owner_source/manifest_sha256",
                json!("9".repeat(64)),
            );
        }
        let mut legacy: Value = serde_json::from_slice(&original).unwrap();
        for row in legacy.as_array_mut().unwrap() {
            let source = row["owner_source"].as_object_mut().unwrap();
            for name in [
                "proto_commit",
                "manifest_bytes",
                "catalog_revision",
                "bank_account_state",
            ] {
                assert!(source.remove(name).is_some());
            }
        }
        store
            .db
            .put(key, serde_json::to_vec(&legacy).unwrap())
            .unwrap();
        store.reopen().unwrap();
        let retained = serde_json::to_value(store.scope_handoff(1).unwrap().unwrap()).unwrap();
        assert_eq!(retained["observations"], legacy);
        store.db.put(key, original).unwrap();
        let journal = super::journal_key(1);
        let record = store.db.get(&journal).unwrap().unwrap();
        for field in ["record_id", "payload_hash"] {
            let mut changed: Value = serde_json::from_slice(&record).unwrap();
            changed[field] = json!("9".repeat(64));
            store
                .db
                .put(&journal, serde_json::to_vec(&changed).unwrap())
                .unwrap();
            store.reopen().unwrap();
            assert_eq!(store.scope_handoff(1).err().unwrap().0, "JOURNAL_CORRUPT");
        }
        store.db.put(journal, record).unwrap();
        store.reopen().unwrap();
        assert_eq!(
            serde_json::to_value(store.scope_handoff(1).unwrap()).unwrap(),
            pair
        );
        drop(store);
        std::fs::remove_dir_all(path).unwrap();
    }
}
