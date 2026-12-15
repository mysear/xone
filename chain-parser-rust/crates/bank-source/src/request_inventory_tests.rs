use super::{Observer, SessionRequest, SourceConfig};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "xone-native-request-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn observer(&self) -> Observer {
        let catalog = self.0.join("catalog.json");
        fs::write(
            &catalog,
            json!({"version": 1, "revision": 1, "chain_key": "solana:localnet", "genesis_hash": "localnet"})
                .to_string(),
        )
        .unwrap();
        let manifests = self.0.join("manifests");
        fs::create_dir(&manifests).unwrap();
        Observer::new(SourceConfig {
            chain_key: "solana:localnet".into(),
            genesis_hash: "localnet".into(),
            source_id: "primary".into(),
            catalog_file: catalog,
            manifest_directory: manifests,
            max_bytes: 8192,
            max_updates: 8,
            max_banks: 8,
            max_sessions: 2,
            refs_endpoint: None,
            refs_token_file: None,
            shared_reclamation: false,
        })
        .unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn request(directory: &Path, session: &str) -> PathBuf {
    let path = directory.join(format!("{session}.request"));
    let request = SessionRequest {
        version: 1,
        chain_key: "solana:localnet".into(),
        genesis_hash: "localnet".into(),
        source_id: "primary".into(),
        session_id: session.into(),
        catalog_identity: "ab".repeat(32),
        catalog_revision: 1,
        scope_accounts: vec![bs58::encode([1u8; 32]).into_string()],
        from_slot: None,
        expires_ms: u64::MAX,
    };
    fs::write(&path, serde_json::to_vec(&request).unwrap()).unwrap();
    path
}

#[test]
fn warm_observation_expires_without_owner_renewal_and_yields_to_active_keys() {
    let fixture = Fixture::new();
    let mut observer = fixture.observer();
    observer.config.max_updates = 2;
    let directory = &observer.config.manifest_directory;
    let owner: SessionRequest =
        serde_json::from_slice(&fs::read(request(directory, "owner")).unwrap()).unwrap();
    let mut warm = owner.clone();
    warm.session_id = format!("{}retry", super::SCOPE_WARM_PREFIX);
    warm.from_slot = Some(11);
    let extra = bs58::encode([2u8; 32]).into_string();
    warm.scope_accounts.push(extra.clone());
    for expiry in [1_500, u64::MAX] {
        warm.expires_ms = expiry;
        let limit = expiry.min(6_000);
        observer.scope_from_requests(&[owner.clone(), warm.clone()], 1_000).unwrap();
        observer.scope_from_requests(std::slice::from_ref(&owner), limit - 1).unwrap();
        assert!(observer.scope.contains_key(&extra));
        observer.scope_from_requests(&[], limit).unwrap();
        assert!(!observer.scope.contains_key(&extra));
        assert_eq!(observer.scope.len(), 1);
    }

    observer.scope_from_requests(&[owner.clone(), warm], 7_000).unwrap();
    let mut expanded = owner;
    let live = bs58::encode([3u8; 32]).into_string();
    expanded.scope_accounts.push(live.clone());
    observer.scope_from_requests(&[expanded], 7_001).unwrap();
    assert!(observer.scope.contains_key(&live));
    assert!(!observer.scope.contains_key(&extra));
    assert_eq!(observer.scope_bytes.len(), 2);
}

#[test]
fn unregister_between_enumeration_and_read_keeps_the_other_session() {
    let fixture = Fixture::new();
    let observer = fixture.observer();
    let directory = &observer.config.manifest_directory;
    let retiring = request(directory, "retiring");
    let active = request(directory, "active");
    let cleanup_entries = fs::read_dir(directory).unwrap().collect::<Vec<_>>();
    let session_entries = fs::read_dir(directory).unwrap().collect::<Vec<_>>();
    fs::remove_file(retiring).unwrap();

    observer
        .clean_expired_request_entries(cleanup_entries.into_iter(), 1)
        .unwrap();
    let sessions = observer
        .sessions_from_entries(session_entries.into_iter(), 1)
        .unwrap()
        .requests;
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, "active");

    fs::write(active, b"malformed JSON").unwrap();
    let rejected = observer
        .sessions(1)
        .err()
        .expect("active request must fail");
    assert_eq!(rejected.to_string(), "NATIVE_SOURCE_SCHEMA");
}

#[test]
fn losing_the_inventory_directory_is_not_an_unregistered_session() {
    let fixture = Fixture::new();
    let observer = fixture.observer();
    let directory = &observer.config.manifest_directory;
    request(directory, "active");
    let cleanup_entries = fs::read_dir(directory).unwrap().collect::<Vec<_>>();
    let session_entries = fs::read_dir(directory).unwrap().collect::<Vec<_>>();
    fs::remove_dir_all(directory).unwrap();

    let cleanup = observer
        .clean_expired_request_entries(cleanup_entries.into_iter(), 1)
        .unwrap_err();
    assert_eq!(cleanup.to_string(), "NATIVE_SOURCE_IO");
    let admission = observer
        .sessions_from_entries(session_entries.into_iter(), 1)
        .err()
        .expect("missing inventory must fail");
    assert_eq!(admission.to_string(), "NATIVE_SOURCE_IO");
}
