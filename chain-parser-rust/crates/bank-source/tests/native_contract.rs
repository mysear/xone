use serde_json::json;
use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    thread::{self, JoinHandle},
    time::Duration,
};
use xone_bank_source::*;
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "xone-native-contract-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
fn key(n: u8) -> String {
    bs58::encode([n; 32]).into_string()
}
fn request(root: &std::path::Path, session: &str) {
    std::fs::write(root.join(format!("{session}.request")),json!({"version":1,"chain_key":"solana:localnet","genesis_hash":"localnet","source_id":"public","session_id":session,"catalog_identity":"ab".repeat(32),"catalog_revision":1,"scope_accounts":[key(1)],"expires_ms":u64::MAX}).to_string()).unwrap();
}
fn observer(root: &std::path::Path) -> Observer {
    observer_with_refs(root, 8, 4, None)
}
fn observer_with_refs(
    root: &Path,
    max_banks: usize,
    max_sessions: usize,
    refs_endpoint: Option<String>,
) -> Observer {
    let config = source_config(root, max_banks, max_sessions, refs_endpoint);
    request(root, "first");
    let mut observer = Observer::new(config).unwrap();
    observer.genesis("localnet").unwrap();
    observer
}
fn source_config(
    root: &Path,
    max_banks: usize,
    max_sessions: usize,
    refs_endpoint: Option<String>,
) -> SourceConfig {
    let catalog = root.join("catalog");
    std::fs::write(
        &catalog,
        json!({"version":1,"revision":1,"chain_key":"solana:localnet","genesis_hash":"localnet"})
            .to_string(),
    )
    .unwrap();
    SourceConfig {
        chain_key: "solana:localnet".into(),
        genesis_hash: "localnet".into(),
        source_id: "public".into(),
        catalog_file: catalog,
        manifest_directory: root.into(),
        max_bytes: 1000000,
        max_updates: 100,
        max_banks,
        max_sessions,
        refs_endpoint,
        refs_token_file: None,
        shared_reclamation: false,
    }
}
fn write(slot: u64) -> ManifestAccount {
    ManifestAccount {
        pubkey: key(1),
        owner: key(2),
        lamports: 1,
        executable: false,
        rent_epoch: 0,
        write_slot: slot,
        write_bank_id: slot,
        write_version: slot,
        data_base64: "AA==".into(),
        txn_signature_base64: None,
    }
}
fn frozen(o: &mut Observer, slot: u64) -> Vec<BankManifest> {
    try_frozen(o, slot).unwrap()
}
fn try_frozen(o: &mut Observer, slot: u64) -> xone_bank_source::Result<Vec<BankManifest>> {
    try_frozen_from(o, slot, if slot == 10 { None } else { Some(slot - 1) })
}
fn try_frozen_from(
    o: &mut Observer,
    slot: u64,
    parent_bank_id: Option<u64>,
) -> xone_bank_source::Result<Vec<BankManifest>> {
    o.frozen(identity(slot, parent_bank_id), read_frozen_account)
}
fn identity(slot: u64, parent_bank_id: Option<u64>) -> NativeIdentity {
    NativeIdentity {
        slot,
        bank_id: slot,
        blockhash: key(slot as u8),
        state_hash: key(90),
        parent_bank_id,
        timestamp_ms: 1000 + slot,
    }
}
fn read_frozen_account(id: &str) -> xone_bank_source::Result<FrozenAccount> {
    Ok(FrozenAccount {
        pubkey: id.into(),
        owner: key(2),
        lamports: 1,
        executable: false,
        rent_epoch: 0,
        data_base64: "AA==".into(),
    })
}

#[test]
fn installed_native_observer_admits_scope_through_the_freeze_hook() {
    let directory = Temp::new();
    install(source_config(&directory.0, 4, 1, None), "localnet").unwrap();
    assert!(native_observer_enabled());
    frozen_bank_with_receipt_details(identity(10, None), 0, |_| {
        panic!("without a scope no account read is allowed")
    });
    request(&directory.0, "first");
    frozen_bank_with_receipt_details(identity(10, None), 0, |_| {
        panic!("before the notifier is live no account read is allowed")
    });

    for slot in 11..=12 {
        observe_account(AccountNotification {
            slot,
            bank_id: slot,
            pubkey: &[1; 32],
            owner: &[2; 32],
            lamports: 1,
            executable: false,
            rent_epoch: 0,
            write_version: slot,
            data: &[0],
            signature: None,
        });
        frozen_bank_with_receipt_details(identity(slot, Some(slot - 1)), 0, read_frozen_account);
    }
    let manifest: BankManifest = serde_json::from_slice(
        &std::fs::read(directory.0.join("first-12-12.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(manifest.parent.slot, 11);
    assert_eq!(manifest.parent_accounts[0].write_version, 11);
    assert_eq!(manifest.native_writes[0].write_version, 12);
}

#[test]
fn a_gap_over_the_skip_budget_does_not_block_the_next_complete_bank() {
    let directory = Temp::new();
    let mut source = observer_with_refs(&directory.0, 4, 1, None);
    source.observe(write(10)).unwrap();
    frozen(&mut source, 10);
    source.observe(write(16)).unwrap();
    let gap = try_frozen_from(&mut source, 16, Some(10))
        .err()
        .expect("an oversized gap cannot be certified");
    assert_eq!(gap.to_string(), "NATIVE_SOURCE_SKIP_BUDGET");

    source.observe(write(17)).unwrap();
    let next = frozen(&mut source, 17);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].bank.slot, 17);
    assert_eq!(next[0].parent.slot, 16);
    assert_eq!(next[0].parent_accounts[0].write_version, 16);
    assert!(!directory.0.join("first-16-16.json").exists());
}

fn refs_server(
    responses: Vec<(&'static str, serde_json::Value)>,
    on_request: impl Fn() + Send + 'static,
) -> (String, JoinHandle<()>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}/source-refs", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        for (status, value) in responses {
            let mut socket = refs_connection(&listener);
            on_request();
            socket
                .write_all(refs_response(status, &value.to_string()).as_bytes())
                .unwrap();
        }
    });
    (endpoint, server)
}

fn refs_connection(listener: &TcpListener) -> TcpStream {
    let (mut socket, _) = listener.accept().unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let mut request = BufReader::new(&mut socket);
    let mut line = String::new();
    assert_ne!(request.read_line(&mut line).unwrap(), 0);
    assert_eq!(line, "GET /source-refs HTTP/1.1\r\n");
    loop {
        line.clear();
        assert_ne!(request.read_line(&mut line).unwrap(), 0);
        if line == "\r\n" {
            break;
        }
    }
    drop(request);
    socket
}

fn refs_response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[cfg(unix)]
#[test]
fn shared_exchange_permissions_survive_the_workload_umask() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    const CHILD: &str = "XONE_NATIVE_CONTRACT_PERMISSION_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let child = std::process::Command::new("/bin/sh")
            .args(["-c", "umask 077; exec \"$@\"", "bank-source-permissions"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "shared_exchange_permissions_survive_the_workload_umask", "--nocapture"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(child.status.success(), "{}\n{}", String::from_utf8_lossy(&child.stdout),
                String::from_utf8_lossy(&child.stderr));
        return;
    }

    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;
    let directory = Temp::new();
    let root = &directory.0;
    let session = "mode-test-gc1";
    drop(pin_shared_session(root, session).unwrap());
    let lock_directory = root.join(".xone-retention-locks");
    assert_eq!(mode(&lock_directory), 0o2770);
    let stripe = std::fs::read_dir(&lock_directory).unwrap().next().unwrap().unwrap().path();
    let directory_inode = std::fs::metadata(&lock_directory).unwrap().ino();
    let stripe_inode = std::fs::metadata(&stripe).unwrap().ino();
    assert_eq!(mode(&stripe), 0o660);
    std::fs::set_permissions(&lock_directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&stripe, std::fs::Permissions::from_mode(0o600)).unwrap();
    drop(pin_shared_session(root, session).unwrap());
    assert_eq!(std::fs::metadata(&lock_directory).unwrap().ino(), directory_inode);
    assert_eq!(std::fs::metadata(&stripe).unwrap().ino(), stripe_inode);
    assert_eq!(mode(&lock_directory), 0o700);
    assert_eq!(mode(&stripe), 0o600);

    for shared in [false, true] {
        let directory = Temp::new();
        let root = &directory.0;
        let mut config = source_config(root, 4, 2, None);
        config.shared_reclamation = shared;
        request(root, "first");
        let mut source = Observer::new(config).unwrap();
        source.genesis("localnet").unwrap();
        source.observe(write(10)).unwrap();
        frozen(&mut source, 10);
        let stale = root.join("first-11-11.tmp");
        if shared {
            std::fs::write(&stale, b"previous incomplete publication").unwrap();
        }
        source.observe(write(11)).unwrap();
        assert_eq!(frozen(&mut source, 11)[0].bank.slot, 11);
        assert_eq!(mode(&root.join("first-11-11.json")), if shared { 0o640 } else { 0o600 });
        if shared {
            assert_eq!(std::fs::read(&stale).unwrap(), b"previous incomplete publication");
            assert_eq!(mode(&stale), 0o600);
        }
    }
}

#[cfg(unix)]
#[test]
fn shared_gc_needs_fresh_bridge_authority_and_skips_pinned_stripes() {
    let directory = Temp::new();
    let root = &directory.0;
    let mut allowed = json!({
        "chain_key": "solana:localnet",
        "gc_permitted": true,
        "committed_slot": 5,
        "protected_blockhashes": [key(5)],
    });
    let legacy_reply = allowed.clone();
    allowed["shared_reclamation_version"] = json!(1);
    let bridge_directory = root.clone();
    let (endpoint, server) = refs_server(vec![("200 OK", legacy_reply), ("200 OK", allowed)], move || {
        // A new consumer cannot enter a stripe the exporter is about to reclaim.
        assert_eq!(pin_shared_session(&bridge_directory, "candidate-0-gc1").unwrap_err().to_string(),
                   "NATIVE_SOURCE_SHARED_LOCK_BUSY");
    });
    let mut config = source_config(root, 4, 2, Some(endpoint));
    config.shared_reclamation = true;
    request(root, "first");
    let mut source = Observer::new(config).unwrap();
    source.genesis("localnet").unwrap();
    source.observe(write(10)).unwrap();
    frozen(&mut source, 10);
    source.observe(write(11)).unwrap();
    let template = frozen(&mut source, 11).pop().unwrap();
    let fixtures = [
        ("first", 1),
        ("candidate-1-gc1", 2),
        ("candidate-8-gc1", 3),
        ("candidate-0-gc1", 4),
        ("candidate-2-gc1", 5),
        ("candidate-3-gc1", 6),
    ];
    let paths: Vec<_> = fixtures.iter().map(|&(session, slot)| {
        let mut manifest = template.clone();
        manifest.session_id = session.into();
        manifest.bank.slot = slot;
        manifest.bank.bank_id = slot;
        manifest.bank.blockhash = key(slot as u8);
        let path = root.join(format!("{session}-{slot}-{slot}.json"));
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        path
    }).collect();
    let reader = pin_shared_session(root, "candidate-1-gc1").unwrap();

    source.observe(write(12)).unwrap();
    assert_eq!(frozen(&mut source, 12)[0].bank.slot, 12);
    assert!(paths.iter().all(|path| path.is_file()));

    source.observe(write(13)).unwrap();
    assert_eq!(frozen(&mut source, 13)[0].bank.slot, 13);
    assert!(!paths[3].exists());
    for index in [0, 1, 2, 4, 5] {
        assert!(paths[index].is_file(), "protected manifest {} was removed", paths[index].display());
    }
    drop(reader);
    assert!(pin_shared_session(root, "candidate-0-gc1").is_ok());
    assert!(pin_shared_session(root, "first").is_err());
    server.join().unwrap();
}

#[test]
fn refs_http_failure_and_wrong_chain_preserve_files_and_bank_continuity() {
    let directory = Temp::new();
    let (endpoint, server) = refs_server(vec![
        ("503 Service Unavailable", json!({})),
        ("200 OK", json!({"chain_key":"solana:foreign","gc_permitted":true,
                          "committed_slot":100,"protected_blockhashes":[]})),
    ], || {});
    let mut source = observer_with_refs(&directory.0, 4, 1, Some(endpoint));
    source.observe(write(10)).unwrap();
    frozen(&mut source, 10);
    let first = frozen(&mut source, 11);
    let mut old = first[0].clone();
    old.bank.slot = 1;
    old.bank.bank_id = 1;
    old.bank.blockhash = key(1);
    let retained = directory.0.join("first-1-1.json");
    let original = serde_json::to_vec(&old).unwrap();
    std::fs::write(&retained, &original).unwrap();
    source.observe(write(12)).unwrap();
    let next = frozen(&mut source, 12);
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].parent.blockhash, first[0].bank.blockhash);
    assert_eq!(next[0].native_writes[0].write_version, 12);
    assert_eq!(std::fs::read(retained).unwrap(), original);
    server.join().unwrap();
}

#[test]
fn refs_slow_chunks_do_not_authorize_reclamation_or_break_bank_continuity() {
    let directory = Temp::new();
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}/source-refs", listener.local_addr().unwrap());
    let (delivery_tx, delivery_rx) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let allowed = json!({
            "chain_key": "solana:localnet",
            "gc_permitted": true,
            "committed_slot": 11,
            "protected_blockhashes": [],
        })
        .to_string();
        let timely = refs_response("200 OK", &allowed);
        for _ in 0..3 {
            refs_connection(&listener)
                .write_all(timely.as_bytes())
                .unwrap();
        }

        // The reply grants reclamation if received in full. Keep its closing
        // brace in the last chunk and make progress well inside each old I/O
        // timeout while taking much longer than the entire query budget.
        let mut body = allowed.strip_suffix('}').unwrap().to_owned();
        body.push_str(&" ".repeat(512));
        body.push('}');
        let slow = refs_response("200 OK", &body);
        let mut socket = refs_connection(&listener);
        socket.set_nodelay(true).unwrap();
        let mut sent = 0;
        for chunk in slow.as_bytes().chunks(16) {
            if let Err(error) = socket.write_all(chunk) {
                assert!(matches!(
                    error.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                ));
                break;
            }
            sent += chunk.len();
            thread::sleep(Duration::from_millis(20));
        }
        drop(socket);
        delivery_tx.send((sent, slow.len())).unwrap();

        refs_connection(&listener)
            .write_all(timely.as_bytes())
            .unwrap();
    });
    let mut source = observer_with_refs(&directory.0, 2, 1, Some(endpoint));
    for slot in 10..=12 {
        source.observe(write(slot)).unwrap();
        frozen(&mut source, slot);
    }
    source.observe(write(13)).unwrap();
    let previous = frozen(&mut source, 13).remove(0);
    // Slot 11 fell out of the two-Bank cache after slot 13, but its original
    // same-source manifest is still in the directory.
    let retained = directory.0.join("first-11-11.json");
    let original = std::fs::read(&retained).unwrap();

    source.observe(write(14)).unwrap();
    let next = frozen(&mut source, 14).remove(0);
    let (sent, response_bytes) = delivery_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    let preserved = std::fs::read(&retained);

    source.observe(write(15)).unwrap();
    let successor = frozen(&mut source, 15).remove(0);
    server.join().unwrap();

    assert!(
        (32..response_bytes).contains(&sent),
        "the client must close after receiving multiple chunks and before the authorization reply completes"
    );
    assert_eq!(preserved.unwrap(), original);
    assert_eq!(next.bank.slot, 14);
    assert_eq!(next.parent.blockhash, previous.bank.blockhash);
    assert_eq!(next.native_writes[0].write_version, 14);
    assert_eq!(successor.bank.slot, 15);
    assert_eq!(successor.parent.blockhash, next.bank.blockhash);
    assert_eq!(successor.native_writes[0].write_version, 15);
    assert!(
        !retained.exists(),
        "a timely authorization should reclaim the old manifest"
    );
}

#[test]
fn over_capacity_bank_freeze_reclaims_and_publishes_with_one_refs_response() {
    let directory = Temp::new();
    let root = &directory.0;
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let endpoint = format!("http://{}/source-refs", listener.local_addr().unwrap());
    let server_listener = listener.try_clone().unwrap();
    let server = thread::spawn(move || {
        let unavailable = refs_response("503 Service Unavailable", "{}");
        for _ in 11..=16 {
            refs_connection(&server_listener)
                .write_all(unavailable.as_bytes())
                .unwrap();
        }
        let permitted = refs_response(
            "200 OK",
            &json!({
                "chain_key": "solana:localnet",
                "gc_permitted": true,
                "committed_slot": 14,
                "protected_blockhashes": [],
            })
            .to_string(),
        );
        refs_connection(&server_listener)
            .write_all(permitted.as_bytes())
            .unwrap();
    });

    let mut source = observer_with_refs(root, 2, 1, Some(endpoint));
    for slot in 10..=16 {
        source.observe(write(slot)).unwrap();
        frozen(&mut source, slot);
    }
    for index in 0..3 {
        std::fs::write(root.join(format!("control-{index}")), b"").unwrap();
    }
    let cap = 2 + 8;
    assert_eq!(std::fs::read_dir(root).unwrap().count(), cap + 1);

    // Exercise the overflow through freeze itself, without pre-cleaning the
    // directory through a separate keys() call.
    source.observe(write(17)).unwrap();
    let published = frozen(&mut source, 17);
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].bank.slot, 17);
    assert_eq!(published[0].parent.blockhash, key(16));
    assert_eq!(published[0].native_writes[0].write_version, 17);
    assert!(root.join("first-17-17.json").is_file());
    assert!(std::fs::read_dir(root).unwrap().count() < cap);
    server.join().unwrap();

    // Keep the listener open through freeze. A second connection would be
    // queued even if its request timed out and the exporter still published.
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock,
        "freeze must not query refs again after using the recovery response"
    );
}

#[test]
fn directory_cap_retains_frozen_bank_and_replays_it_after_refs_recovery() {
    let directory = Temp::new();
    let allowed = json!({"chain_key":"solana:localnet","gc_permitted":true,
                         "committed_slot":11,"protected_blockhashes":[key(4)]});
    let (endpoint, server) = refs_server(vec![
        ("503 Service Unavailable", json!({})),
        ("200 OK", json!({"chain_key":"solana:localnet","gc_permitted":false,
                          "committed_slot":11,"protected_blockhashes":[]})),
        ("200 OK", allowed.clone()),
        ("200 OK", allowed.clone()),
        ("200 OK", allowed),
    ], || {});
    let root = &directory.0;
    let mut source = observer_with_refs(root, 4, 1, Some(endpoint));
    source.observe(write(10)).unwrap();
    frozen(&mut source, 10);
    let first = frozen(&mut source, 11).remove(0);
    for slot in [1, 2, 3, 4, 5, 20] {
        let mut old = first.clone();
        old.bank.slot = slot;
        old.bank.bank_id = slot;
        old.bank.blockhash = key(slot as u8);
        if slot == 5 {
            old.source_id = "foreign".into();
        }
        std::fs::write(root.join(format!("first-{slot}-{slot}.json")), serde_json::to_vec(&old).unwrap()).unwrap();
    }
    std::fs::write(root.join("another-catalog.json"), b"{}").unwrap();
    std::fs::write(root.join("control-1"), b"").unwrap();
    std::fs::write(root.join("control-2"), b"").unwrap();
    let cap = 4 + 8;
    assert_eq!(std::fs::read_dir(root).unwrap().count(), cap);

    source.observe(write(12)).unwrap();
    let refused = try_frozen(&mut source, 12)
        .err()
        .expect("directory must refuse a new manifest at capacity");
    assert_eq!(refused.to_string(), "NATIVE_SOURCE_DIRECTORY_BUDGET");
    assert_eq!(std::fs::read_dir(root).unwrap().count(), cap);
    assert!(!root.join("first-12-12.json").exists());
    assert!(root.join("first-1-1.json").exists());

    // A pre-existing over-budget directory must also admit scope once enough
    // previously committed, unprotected files can be safely reclaimed.
    std::fs::write(root.join("control-3"), b"").unwrap();
    assert_eq!(source.keys(), vec![key(1)]);
    assert!(std::fs::read_dir(root).unwrap().count() < cap);
    source.observe(write(13)).unwrap();
    let pending = try_frozen(&mut source, 13)
        .err()
        .expect("only one manifest fits after accounting for receiver headroom");
    assert_eq!(pending.to_string(), "NATIVE_SOURCE_DIRECTORY_BUDGET");
    let replayed: BankManifest = serde_json::from_slice(
        &std::fs::read(root.join("first-12-12.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(replayed.parent.blockhash, first.bank.blockhash);
    assert_eq!(replayed.native_writes[0].write_version, 12);
    assert!(!root.join("first-13-13.json").exists());
    assert_eq!(std::fs::read_dir(root).unwrap().count(), cap - 1);

    std::fs::remove_file(root.join("control-2")).unwrap();
    std::fs::remove_file(root.join("control-3")).unwrap();
    source.observe(write(14)).unwrap();
    let recovered = frozen(&mut source, 14);
    assert_eq!(recovered.iter().map(|manifest| manifest.bank.slot).collect::<Vec<_>>(), vec![13, 14]);
    assert_eq!(recovered[0].parent.blockhash, replayed.bank.blockhash);
    assert_eq!(recovered[1].parent.blockhash, recovered[0].bank.blockhash);
    for slot in [1, 2, 3] {
        assert!(!root.join(format!("first-{slot}-{slot}.json")).exists());
    }
    for slot in [4, 5, 11, 12, 13, 14, 20] {
        assert!(root.join(format!("first-{slot}-{slot}.json")).exists());
    }
    assert_eq!(std::fs::read(root.join("another-catalog.json")).unwrap(), b"{}");
    assert_eq!(std::fs::read_dir(root).unwrap().count(), cap - 1);
    server.join().unwrap();
}

#[test]
fn receiver_renewal_between_inventory_and_export_keeps_control_headroom() {
    let directory = Temp::new();
    let pending_renewal = directory.0.join("first.request.tmp");
    let (endpoint, server) = refs_server(vec![("503 Service Unavailable", json!({}))], move || {
        std::fs::write(&pending_renewal, b"receiver is renewing its request").unwrap();
    });
    let mut source = observer_with_refs(&directory.0, 4, 1, Some(endpoint));
    source.observe(write(10)).unwrap();
    frozen(&mut source, 10);
    for index in 0..8 {
        std::fs::write(directory.0.join(format!("control-{index}")), b"").unwrap();
    }
    assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 10);
    let refused = try_frozen(&mut source, 11)
        .err()
        .expect("concurrent request renewal must consume the available headroom");
    assert_eq!(refused.to_string(), "NATIVE_SOURCE_DIRECTORY_BUDGET");
    assert!(!directory.0.join("first-11-11.json").exists());
    assert!(directory.0.join("first.request.tmp").is_file());
    assert_eq!(std::fs::read_dir(&directory.0).unwrap().count(), 11);
    server.join().unwrap();
}
#[test]
fn native_transactions_bind_order_fork_and_frozen_count() {
    let dir = Temp::new();
    let mut source = observer(&dir.0);
    let freeze = |source: &mut Observer, slot, count| {
        source
            .frozen_with_transactions(
                NativeIdentity {
                    slot,
                    bank_id: slot,
                    blockhash: key(slot as u8),
                    state_hash: key(90),
                    parent_bank_id: (slot > 10).then_some(slot - 1),
                    timestamp_ms: 1000 + slot,
                },
                count,
                |id| {
                    Ok(FrozenAccount {
                        pubkey: id.into(),
                        owner: key(2),
                        lamports: 1,
                        executable: false,
                        rent_epoch: 0,
                        data_base64: "AA==".into(),
                    })
                },
            )
            .unwrap()
    };
    source.observe(write(10)).unwrap();
    freeze(&mut source, 10, 0);
    source
        .observe_transactions(11, 99, [(0, [5; 64].as_slice())])
        .unwrap();
    source
        .observe_transactions(11, 11, [(1, [6; 64].as_slice())])
        .unwrap();
    assert!(
        freeze(&mut source, 11, 2).is_empty(),
        "the other fork cannot complete this Bank's indices"
    );
    source.drop_bank(99);

    source
        .observe_transactions(12, 12, [(1, [8; 64].as_slice())])
        .unwrap();
    source
        .observe_transactions(12, 12, [(0, [7; 64].as_slice())])
        .unwrap();
    let manifests = freeze(&mut source, 12, 2);
    let manifest = manifests
        .iter()
        .find(|manifest| manifest.bank.slot == 12)
        .unwrap();
    assert_eq!(manifest.version, 3);
    let expected = NativeTransactionWitness {
        transaction_count: 2,
        ordered_signatures_sha256: ordered_transaction_digest(
            12,
            12,
            &key(12),
            2,
            [[7; 64], [8; 64]],
        ),
        ordered_receipts_sha256: None,
        ordered_receipt_details_sha256: None,
    };
    assert_eq!(manifest.native_transactions.as_ref(), Some(&expected));
    assert_ne!(
        expected.ordered_signatures_sha256,
        ordered_transaction_digest(12, 12, &key(12), 2, [[8; 64], [7; 64]]),
    );
    request(&dir.0, "second");
    let replay = freeze(&mut source, 13, 0);
    assert!(replay.iter().any(|manifest| manifest.bank.slot == 12
        && manifest.session_id == "second"
        && manifest.native_transactions.as_ref() == Some(&expected)));
    assert!(!replay.iter().any(|manifest| manifest.bank.slot == 11));
}

#[test]
fn frozen_native_bank_can_be_rematerialized_for_a_new_receipt_session() {
    let dir = Temp::new();
    let mut o = observer(&dir.0);
    o.observe(write(10)).unwrap();
    frozen(&mut o, 10);
    o.observe(write(11)).unwrap();
    frozen(&mut o, 11);
    request(&dir.0, "second");
    o.observe(write(12)).unwrap();
    let exports = frozen(&mut o, 12);
    assert!(exports.iter().any(|m|m.bank.slot==11 && m.session_id=="second"),"a finalized reconnect needs retained real native bank evidence, not invented cross-session versions");
}

#[test]
fn replay_request_exports_from_the_requested_slot_with_its_original_parent() {
    let dir = Temp::new();
    let mut observer = observer(&dir.0);
    for slot in 10..=12 {
        observer.observe(write(slot)).unwrap();
        frozen(&mut observer, slot);
    }
    replay_request(&dir.0, "replay", 12);

    observer.observe(write(13)).unwrap();
    let exports = frozen(&mut observer, 13);
    assert!(!dir.0.join("replay-11-11.json").exists());
    let requested = exports
        .iter()
        .find(|m| m.session_id == "replay" && m.bank.slot == 12)
        .unwrap();
    assert_eq!(requested.parent.slot, 11);
    assert!(exports
        .iter()
        .any(|m| m.session_id == "replay" && m.bank.slot == 13));
}

fn replay_request(root: &Path, session: &str, from: u64) {
    request(root, session);
    let path = root.join(format!("{session}.request"));
    let mut registration: SessionRequest =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    registration.from_slot = Some(from);
    std::fs::write(path, serde_json::to_vec(&registration).unwrap()).unwrap();
}

fn session_slots(manifests: &[BankManifest], session: &str) -> Vec<u64> {
    manifests
        .iter()
        .filter(|m| m.session_id == session)
        .map(|m| m.bank.slot)
        .collect()
}

#[test]
fn warm_scope_drains_retained_window_without_pacing_ordinary_sessions() {
    let dir = Temp::new();
    let mut source = observer(&dir.0);
    for slot in 10..=19 {
        source.observe(write(slot)).unwrap();
        frozen(&mut source, slot);
    }
    // An eight-Bank window now starts at 12. A missing parent for 12
    // cannot be reconstructed for this new session, even with an earlier floor.
    let warm = format!("{SCOPE_WARM_PREFIX}test-gc1");
    replay_request(&dir.0, &warm, 11);
    replay_request(&dir.0, "scope-legacy", 14);
    request(&dir.0, "scope-warm-without-floor");
    let mut received = Vec::new();
    for slot in 20..=23 {
        source.observe(write(slot)).unwrap();
        let exports = frozen(&mut source, slot);
        assert_eq!(session_slots(&exports, "first"), vec![slot]);
        if slot == 20 {
            assert_eq!(
                session_slots(&exports, "scope-legacy"),
                (14..=20).collect::<Vec<_>>()
            );
            assert_eq!(
                session_slots(&exports, "scope-warm-without-floor"),
                (13..=20).collect::<Vec<_>>()
            );
            assert!(!dir.0.join(format!("{warm}-17-17.json")).exists());
        }
        let batch = session_slots(&exports, &warm);
        assert_eq!(batch.len(), [4, 4, 2, 1][(slot - 20) as usize]);
        received.extend(batch);
        for manifest in exports.iter().filter(|m| m.session_id == warm) {
            assert_eq!(manifest.parent.slot + 1, manifest.bank.slot);
            assert_eq!(manifest.native_writes[0].write_slot, manifest.bank.slot);
        }
    }
    assert_eq!(received, (13..=23).collect::<Vec<_>>());
    assert!(!dir.0.join(format!("{warm}-12-12.json")).exists());
}

#[test]
fn warm_scope_preserves_same_slot_forks_across_batches() {
    let dir = Temp::new();
    let mut source = observer(&dir.0);
    source.observe(write(10)).unwrap();
    frozen(&mut source, 10);
    for id in 11..=15 {
        let mut fork = identity(id, Some(10));
        fork.slot = 11;
        source.frozen(fork, read_frozen_account).unwrap();
    }
    let warm = format!("{SCOPE_WARM_PREFIX}fork");
    replay_request(&dir.0, &warm, 11);
    let batch = |rows: Vec<BankManifest>| {
        rows.iter()
            .filter(|m| m.session_id == warm)
            .map(|m| (m.bank.slot, m.bank.bank_id, m.parent.bank_id))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        batch(frozen(&mut source, 16)),
        vec![(11, 11, 10), (11, 12, 10), (11, 13, 10), (11, 14, 10)]
    );
    assert_eq!(
        batch(frozen(&mut source, 17)),
        vec![(11, 15, 10), (16, 16, 15), (17, 17, 16)]
    );
}

#[test]
fn warm_scope_exports_every_fork_before_count_or_byte_eviction_of_parent() {
    // Bank 10 has one row and a native write, the seven children only
    // inherit that row. The second case fits exactly those nine charges.
    for (max_banks, max_bytes) in [(8, 1_000_000), (16, 9 * (512 + 4))] {
        let dir = Temp::new();
        let mut cfg = source_config(&dir.0, max_banks, 4, None);
        cfg.max_bytes = max_bytes;
        request(&dir.0, "first");
        let mut source = Observer::new(cfg).unwrap();
        source.genesis("localnet").unwrap();
        source.observe(write(10)).unwrap();
        frozen(&mut source, 10);
        for id in 11..=17 {
            let mut fork = identity(id, Some(10));
            fork.slot = 11;
            source.frozen(fork, read_frozen_account).unwrap();
        }
        let warm = format!("{SCOPE_WARM_PREFIX}full");
        replay_request(&dir.0, &warm, 11);
        let exports = frozen(&mut source, 18);
        let forks = exports
            .iter()
            .filter(|m| m.session_id == warm)
            .map(|m| (m.bank.bank_id, m.parent.bank_id))
            .collect::<Vec<_>>();
        assert_eq!(forks, (11..=17).map(|id| (id, 10)).collect::<Vec<_>>());
        assert_eq!(session_slots(&exports, "first"), vec![18]);

        // A fresh session can no longer recover any of the seven siblings.
        // The prewarmed one already has 17 and can continue through 18.
        request(&dir.0, "late");
        let next = frozen(&mut source, 19);
        assert_eq!(session_slots(&next, "late"), vec![18, 19]);
        assert_eq!(session_slots(&next, &warm), vec![18, 19]);
        let retained = next.iter().find(|m| m.session_id == warm).unwrap();
        assert_eq!(retained.parent.bank_id, 17);
    }
}

fn register_wide(dir: &Path, suffix: &str) -> String {
    let session = format!("{SCOPE_WARM_PREFIX}{suffix}");
    replay_request(dir, &session, 11);
    let path = dir.join(format!("{session}.request"));
    let mut request: SessionRequest =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    request.scope_accounts.push(key(3));
    std::fs::write(path, serde_json::to_vec(&request).unwrap()).unwrap();
    session
}

fn detached_warm(dir: &Path, max_updates: usize, max_bytes: usize) -> Observer {
    let mut cfg = source_config(dir, 8, 4, None);
    cfg.max_updates = max_updates;
    cfg.max_bytes = max_bytes;
    request(dir, "first");
    let mut source = Observer::new(cfg).unwrap();
    source.genesis("localnet").unwrap();
    let old = register_wide(dir, "old");
    source.observe(write(10)).unwrap();
    frozen(&mut source, 10);
    std::fs::remove_file(dir.join(format!("{old}.request"))).unwrap();
    assert!(source.keys().contains(&key(3)));
    source
}

#[test]
fn detached_warm_yields_write_versions_in_both_orders_and_fences_equal_final_bytes() {
    for warm_first in [false, true] {
        let dir = Temp::new();
        let mut source = detached_warm(&dir.0, 2, 50_000);
        let mut optional = write(11);
        optional.pubkey = key(3);
        let mut second = write(11);
        second.write_version += 1;
        let mut rows = vec![write(11), second];
        rows.insert(if warm_first { 0 } else { 2 }, optional);
        for row in rows {
            source.observe(row).unwrap();
        }
        // Retry before freeze. Matching final bytes cannot attest the lost write.
        let retry = register_wide(&dir.0, "retry");
        let first = frozen(&mut source, 11);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].session_id, "first");
        assert_eq!(first[0].native_writes.len(), 2);
        assert_eq!(session_slots(&frozen(&mut source, 12), &retry), vec![12]);
    }
}

#[test]
fn optional_writes_yield_to_transaction_and_frozen_cache_byte_limits() {
    for transaction_pressure in [false, true] {
        let dir = Temp::new();
        let mut optional = write(11);
        optional.pubkey = key(3);
        optional.data_base64 = "AAAA".repeat(1600);
        let max_bytes = serde_json::to_vec(&optional).unwrap().len() + 100;
        let mut source = detached_warm(&dir.0, 8, max_bytes);
        source.observe(optional.clone()).unwrap();
        let exports = if transaction_pressure {
            source.observe_transactions(11, 11, [(0, &[1u8; 64][..])]).unwrap();
            source.frozen_with_transactions(identity(11, Some(10)), 1, read_frozen_account).unwrap()
        } else {
            source.frozen(identity(11, Some(10)), |id| {
                let mut account = read_frozen_account(id)?;
                if id == optional.pubkey {
                    account.data_base64 = optional.data_base64.clone();
                }
                Ok(account)
            }).unwrap()
        };
        assert_eq!(exports.len(), 1);
        assert_eq!(exports[0].session_id, "first");
        assert_eq!(exports[0].native_transactions.is_some(), transaction_pressure);
        assert_eq!(source.keys(), vec![key(1)]);
        let retry = register_wide(&dir.0, "retry");
        assert!(session_slots(&frozen(&mut source, 12), &retry).is_empty());
        assert_eq!(session_slots(&frozen(&mut source, 13), &retry), vec![13]);
    }
}

#[test]
fn warm_retry_recovers_native_writes_while_narrow_owner_remains_registered() {
    let dir = Temp::new();
    let mut source = observer(&dir.0);
    let old = register_wide(&dir.0, "old");
    source.observe(write(10)).unwrap();
    frozen(&mut source, 10);
    assert_eq!(session_slots(&frozen(&mut source, 11), &old), vec![11]);
    std::fs::remove_file(dir.0.join(format!("{old}.request"))).unwrap();
    for slot in 12..=14 {
        assert!(source.keys().contains(&key(3)));
        let mut row = write(slot);
        row.pubkey = key(3);
        source.observe(row).unwrap();
        let only_owner = frozen(&mut source, slot);
        assert_eq!(only_owner.len(), 1);
        assert_eq!(only_owner[0].session_id, "first");
        assert!(only_owner[0].native_writes.is_empty());
    }
    let retry = register_wide(&dir.0, "retry");
    let replay = frozen(&mut source, 15);
    assert_eq!(session_slots(&replay, &retry), vec![11, 12, 13, 14]);
    for manifest in replay.iter().filter(|m| m.session_id == retry && m.bank.slot > 11) {
        assert_eq!(manifest.native_writes.len(), 1);
        assert_eq!(manifest.native_writes[0].pubkey, key(3));
        assert_eq!(manifest.native_writes[0].write_slot, manifest.bank.slot);
    }
}

#[test]
fn replay_attests_the_native_bank_observed_during_a_short_registration_gap() {
    let dir = Temp::new();
    let mut source = observer(&dir.0);
    for slot in 10..=11 {
        source.observe(write(slot)).unwrap();
        frozen(&mut source, slot);
    }
    std::fs::remove_file(dir.0.join("first.request")).unwrap();
    assert_eq!(source.keys(), vec![key(1)]);
    source.observe(write(12)).unwrap();
    assert!(frozen(&mut source, 12).is_empty());

    request(&dir.0, "replay");
    source.observe(write(13)).unwrap();
    let manifests = frozen(&mut source, 13);
    let replayed = manifests
        .iter()
        .find(|manifest| manifest.session_id == "replay" && manifest.bank.slot == 12)
        .unwrap();
    assert_eq!(replayed.parent.slot, 11);
    assert_eq!(
        serde_json::to_value(&replayed.native_writes).unwrap(),
        json!([write(12)])
    );
}

#[test]
fn the_active_owner_exports_while_a_scout_seeds_a_new_parent_account() {
    let dir = Temp::new();
    let mut observer = observer(&dir.0);
    observer.observe(write(10)).unwrap();
    assert!(frozen(&mut observer, 10).is_empty());
    let path = dir.0.join("scout-cpmm.request");
    request(&dir.0, "scout-cpmm");
    let mut scout: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    scout["scope_accounts"] = json!([key(3)]);
    std::fs::write(&path, serde_json::to_vec(&scout).unwrap()).unwrap();

    let seeding = frozen(&mut observer, 11);
    assert_eq!(seeding.len(), 1);
    assert_eq!(seeding[0].session_id, "first");
    assert_eq!(seeding[0].parent_accounts.len(), 1);
    assert_eq!(seeding[0].final_versions[0].pubkey, key(1));
    let next = frozen(&mut observer, 12);
    let first = next.iter().find(|manifest| manifest.session_id == "first").unwrap();
    let scout = next.iter().find(|manifest| manifest.session_id == "scout-cpmm").unwrap();
    assert_eq!(first.final_versions[0].pubkey, key(1));
    assert_eq!(scout.parent_accounts.len(), 1);
    assert_eq!(scout.parent_accounts[0].write_slot, 11);
    assert_eq!(scout.parent_accounts[0].write_version, 0);
    assert_eq!(scout.final_versions[0].pubkey, key(3));
}

#[test]
fn frozen_baseline_without_observed_parent_is_never_reattested_as_a_transition() {
    let dir = Temp::new();
    let mut o = observer(&dir.0);
    o.observe(write(10)).unwrap();
    // A child gets an exact frozen read before the observer has its parent.
    assert!(frozen(&mut o, 11).is_empty());
    assert!(frozen(&mut o, 10).is_empty());
    request(&dir.0, "second");
    let exports = frozen(&mut o, 12);
    assert!(exports.iter().all(|m| m.bank.slot == 12));
    assert!(!dir.0.join("second-11-11.json").exists());
    let baseline = exports.iter().find(|m| m.session_id == "second").unwrap();
    assert_eq!(baseline.parent_accounts[0].write_slot, 11);
    assert_eq!(baseline.parent_accounts[0].write_version, 0);
    assert_eq!(baseline.expected_account_updates, 0);
}

#[test]
fn missing_native_write_refuses_the_bank_transition_and_seeds_the_next_parent() {
    let dir = Temp::new();
    let mut source = observer(&dir.0);
    for slot in 10..=11 {
        source.observe(write(slot)).unwrap();
        frozen(&mut source, slot);
    }
    std::fs::remove_file(dir.0.join("first.request")).unwrap();
    request(&dir.0, "replacement");
    let published = source
        .frozen(identity(12, Some(11)), |id| {
            Ok(FrozenAccount {
                lamports: 2,
                ..read_frozen_account(id)?
            })
        })
        .unwrap();
    assert!(published.iter().all(|manifest| manifest.bank.slot < 12));

    let mut observed = write(13);
    observed.lamports = 3;
    source.observe(observed.clone()).unwrap();
    let published = source
        .frozen(identity(13, Some(12)), |id| {
            Ok(FrozenAccount {
                lamports: 3,
                ..read_frozen_account(id)?
            })
        })
        .unwrap();
    let resumed = published
        .iter()
        .find(|manifest| manifest.bank.slot == 13)
        .unwrap();
    assert_eq!(resumed.parent.slot, 12);
    assert_eq!(resumed.parent_accounts[0].lamports, 2);
    assert_eq!(resumed.parent_accounts[0].write_version, 0);
    assert_eq!(resumed.expected_account_updates, 1);
    assert_eq!(
        serde_json::to_value(&resumed.native_writes).unwrap(),
        json!([observed])
    );
    assert!(!dir.0.join("replacement-12-12.json").exists());
}

#[test]
fn conflicting_native_write_and_frozen_read_poison_the_observer() {
    let dir = Temp::new();
    let mut source = observer(&dir.0);
    source.observe(write(10)).unwrap();
    frozen(&mut source, 10);

    source.observe(write(11)).unwrap();
    let error = source
        .frozen(identity(11, Some(10)), |id| {
            Ok(FrozenAccount {
                lamports: 2,
                ..read_frozen_account(id)?
            })
        })
        .err()
        .expect("a native callback contradicting frozen bytes must fail permanently");
    assert_eq!(error.to_string(), "NATIVE_SOURCE_FINAL_BYTES_MISMATCH");
    assert!(source.observe(write(12)).is_err());
    assert!(try_frozen(&mut source, 12).is_err());
    assert!(!dir.0.join("first-11-11.json").exists());
    assert!(!dir.0.join("first-12-12.json").exists());
}

#[test]
fn native_write_after_freeze_poisoning_never_creates_another_certificate() {
    let dir = Temp::new();
    let mut o = observer(&dir.0);
    o.observe(write(10)).unwrap();
    frozen(&mut o, 10);
    let mut late = write(10);
    late.write_version = 99;
    assert!(
        o.observe(late).is_err(),
        "a write after native frozen completion invalidates that producer authority"
    );
}

#[test]
fn abandoned_unfrozen_forks_release_pending_budget() {
    let dir = Temp::new();
    let mut o = observer(&dir.0);
    o.observe(write(10)).unwrap();
    frozen(&mut o, 10);
    for slot in 11..=35 {
        o.observe(write(1000 + slot)).unwrap();
        o.drop_bank(1000 + slot);
        o.drop_bank(1000 + slot); // repeated native cleanup is harmless
        o.observe(write(slot))
            .expect("abandoned forks must not exhaust pending bank budget");
        frozen(&mut o, slot);
    }
}

#[test]
fn drop_keeps_frozen_baselines_and_integrity_failure() {
    let dir = Temp::new();
    let mut o = observer(&dir.0);
    o.observe(write(10)).unwrap();
    frozen(&mut o, 10);
    o.drop_bank(10);
    o.observe(write(11)).unwrap();
    assert!(
        !frozen(&mut o, 11).is_empty(),
        "a dropped parent remains a frozen baseline"
    );
    let mut late = write(11);
    late.write_version = 99;
    assert!(o.observe(late).is_err());
    o.drop_bank(11);
    assert!(
        o.observe(write(12)).is_err(),
        "drop cannot erase integrity poison"
    );
}

#[test]
fn quality_expired_session_directory_blocks_gc() {
    let dir = Temp::new();
    let mut o = observer(&dir.0);
    o.observe(write(10)).unwrap();
    frozen(&mut o, 10);
    // All entries here are expired receiver requests left by ungraceful exits.
    for i in 0..66 {
        std::fs::write(dir.0.join(format!("expired{i}.request")),json!({"version":1,"chain_key":"solana:localnet","genesis_hash":"localnet","source_id":"public","session_id":format!("expired{i}"),"catalog_identity":"ab".repeat(32),"catalog_revision":1,"scope_accounts":[key(1)],"expires_ms":1}).to_string()).unwrap();
    }
    o.observe(write(11)).unwrap();
    let result = o.frozen(
        NativeIdentity {
            slot: 11,
            bank_id: 11,
            blockhash: key(11),
            state_hash: key(90),
            parent_bank_id: Some(10),
            timestamp_ms: 1011,
        },
        |id| {
            Ok(FrozenAccount {
                pubkey: id.into(),
                owner: key(2),
                lamports: 1,
                executable: false,
                rent_epoch: 0,
                data_base64: "AA==".into(),
            })
        },
    );
    println!(
        "after expired requests: {:?}",
        result.as_ref().map(|m| m.len())
    );
    assert!(
        result.is_ok(),
        "expired requests should permit a new live bank"
    );
}

#[test]
fn expired_cleanup_preserves_live_foreign_and_unknown_files() {
    let dir = Temp::new();
    let mut o = observer(&dir.0);
    o.observe(write(10)).unwrap();
    frozen(&mut o, 10);
    let live_path = dir.0.join("first.request");
    let live = std::fs::read(&live_path).unwrap();
    let mut expired: serde_json::Value = serde_json::from_slice(&live).unwrap();
    expired["session_id"] = json!("retired");
    expired["expires_ms"] = json!(1);
    std::fs::write(dir.0.join("retired.request"), expired.to_string()).unwrap();
    expired["session_id"] = json!("foreign");
    expired["chain_key"] = json!("another-chain");
    let foreign = expired.to_string();
    std::fs::write(dir.0.join("foreign.request"), &foreign).unwrap();
    std::fs::write(dir.0.join("unknown.request"), b"unknown request bytes").unwrap();
    std::fs::write(dir.0.join("protected.json"), b"unknown protected proof").unwrap();
    o.observe(write(11)).unwrap();
    let result = o.frozen(
        NativeIdentity {
            slot: 11,
            bank_id: 11,
            blockhash: key(11),
            state_hash: key(90),
            parent_bank_id: Some(10),
            timestamp_ms: 1011,
        },
        |id| {
            Ok(FrozenAccount {
                pubkey: id.into(),
                owner: key(2),
                lamports: 1,
                executable: false,
                rent_epoch: 0,
                data_base64: "AA==".into(),
            })
        },
    );
    assert!(result.is_err(), "an unknown request must still fail closed");
    assert!(!dir.0.join("retired.request").exists());
    assert_eq!(std::fs::read(live_path).unwrap(), live);
    assert_eq!(
        std::fs::read_to_string(dir.0.join("foreign.request")).unwrap(),
        foreign
    );
    assert_eq!(
        std::fs::read(dir.0.join("unknown.request")).unwrap(),
        b"unknown request bytes"
    );
    assert_eq!(
        std::fs::read(dir.0.join("protected.json")).unwrap(),
        b"unknown protected proof"
    );
}

#[test]
fn expired_cleanup_keeps_scan_bound_and_makes_retry_progress() {
    let dir = Temp::new();
    let mut o = observer(&dir.0);
    o.observe(write(10)).unwrap();
    frozen(&mut o, 10);
    let mut template: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.0.join("first.request")).unwrap()).unwrap();
    template["expires_ms"] = json!(1);
    for i in 0..200 {
        let id = format!("retired{i}");
        template["session_id"] = json!(id);
        std::fs::write(dir.0.join(format!("{id}.request")), template.to_string()).unwrap();
    }
    o.observe(write(11)).unwrap();
    let attempt = |o: &mut Observer| {
        o.frozen(
            NativeIdentity {
                slot: 11,
                bank_id: 11,
                blockhash: key(11),
                state_hash: key(90),
                parent_bank_id: Some(10),
                timestamp_ms: 1011,
            },
            |id| {
                Ok(FrozenAccount {
                    pubkey: id.into(),
                    owner: key(2),
                    lamports: 1,
                    executable: false,
                    rent_epoch: 0,
                    data_base64: "AA==".into(),
                })
            },
        )
    };
    assert!(
        attempt(&mut o).is_err(),
        "200 stale entries cannot all be scanned in a 64-entry maintenance pass"
    );
    let remaining = std::fs::read_dir(&dir.0)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with("retired"))
        .count();
    assert!(
        (136..200).contains(&remaining),
        "cleanup cannot exceed the original 64-entry scan cap; remaining={remaining}"
    );
    let mut recovered = false;
    for _ in 0..4 {
        if attempt(&mut o).is_ok() {
            recovered = true;
            break;
        }
    }
    assert!(
        recovered,
        "each bounded attempt must retire stale entries without poisoning the pending native bank"
    );
}

#[test]
fn cleanup_restores_renewed_request_from_interrupted_quarantine() {
    let dir = Temp::new();
    let mut o = observer(&dir.0);
    o.observe(write(10)).unwrap();
    frozen(&mut o, 10);
    let original = dir.0.join("first.request");
    let bytes = std::fs::read(&original).unwrap();
    let staged = dir.0.join(".xone-expired-first-interrupted.request");
    std::fs::rename(&original, &staged).unwrap();
    o.observe(write(11)).unwrap();
    frozen(&mut o, 11);
    assert_eq!(
        std::fs::read(original).unwrap(),
        bytes,
        "an unexpired moved request must be restored, never GCed"
    );
    assert!(!staged.exists());
}

#[test]
fn cleanup_never_overwrites_concurrent_renewal() {
    let dir = Temp::new();
    let mut o = observer(&dir.0);
    o.observe(write(10)).unwrap();
    frozen(&mut o, 10);
    let original = dir.0.join("first.request");
    let bytes = std::fs::read(&original).unwrap();
    let staged = dir.0.join(".xone-expired-first-interrupted.request");
    std::fs::write(&staged, &bytes).unwrap();
    o.observe(write(11)).unwrap();
    let result = o.frozen(
        NativeIdentity {
            slot: 11,
            bank_id: 11,
            blockhash: key(11),
            state_hash: key(90),
            parent_bank_id: Some(10),
            timestamp_ms: 1011,
        },
        |id| {
            Ok(FrozenAccount {
                pubkey: id.into(),
                owner: key(2),
                lamports: 1,
                executable: false,
                rent_epoch: 0,
                data_base64: "AA==".into(),
            })
        },
    );
    assert!(
        result.is_err(),
        "ambiguous live quarantine must remain fail closed"
    );
    assert_eq!(std::fs::read(original).unwrap(), bytes);
    assert_eq!(std::fs::read(staged).unwrap(), bytes);
}

fn cold_keys_reclaim_before_freeze_gate(expired: usize) {
    let dir = Temp::new();
    let mut o = observer(&dir.0);
    // No keys(), account callback or freeze may warm the Observer before the
    // crashed receivers' files are installed: this is the native cold gate.
    let live = std::fs::read(dir.0.join("first.request")).unwrap();
    let mut template: serde_json::Value = serde_json::from_slice(&live).unwrap();
    template["expires_ms"] = json!(1);
    for i in 0..expired {
        let id = format!("cold{i}");
        template["session_id"] = json!(id);
        std::fs::write(dir.0.join(format!("{id}.request")), template.to_string()).unwrap();
    }
    let proof = b"unknown protected proof";
    std::fs::write(dir.0.join("unknown-proof.json"), proof).unwrap();
    template["session_id"] = json!("foreign");
    template["chain_key"] = json!("another-chain");
    let foreign = template.to_string();
    std::fs::write(dir.0.join("foreign.request"), &foreign).unwrap();
    let mut ready = false;
    for retry in 0..5 {
        let keys = o.keys();
        let remaining = std::fs::read_dir(&dir.0)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("cold"))
            .count();
        println!(
            "cold retry={retry} expired={expired} keys={} remaining={remaining}",
            keys.len()
        );
        if retry == 0 && expired == 200 {
            assert!(
                keys.is_empty(),
                "an incomplete inventory cannot open the freeze gate"
            );
            assert!((136..200).contains(&remaining), "one maintenance pass must respect the original 64-entry cap: remaining={remaining}");
        }
        if !keys.is_empty() {
            assert_eq!(keys, vec![key(1)]);
            ready = true;
            break;
        }
    }
    assert!(
        ready,
        "cold configured_keys must reclaim expired receivers before the freeze gate"
    );
    assert_eq!(std::fs::read(dir.0.join("first.request")).unwrap(), live);
    assert_eq!(
        std::fs::read(dir.0.join("unknown-proof.json")).unwrap(),
        proof
    );
    assert_eq!(
        std::fs::read_to_string(dir.0.join("foreign.request")).unwrap(),
        foreign
    );
    o.observe(write(10)).unwrap();
    frozen(&mut o, 10);
    o.observe(write(11)).unwrap();
    assert!(
        !frozen(&mut o, 11).is_empty(),
        "actual native writes and parent completion still gate export"
    );
}

#[test]
fn cold_keys_reclaim_66_expired_requests_before_freeze_gate() {
    cold_keys_reclaim_before_freeze_gate(66);
}
#[test]
fn cold_keys_reclaim_200_expired_requests_in_bounded_attempts() {
    cold_keys_reclaim_before_freeze_gate(200);
}

#[test]
fn cold_keys_still_create_an_absent_manifest_directory() {
    let dir = Temp::new();
    let _seed = observer(&dir.0);
    let manifests = dir.0.join("new-manifests");
    let mut o = Observer::new(SourceConfig {
        chain_key: "solana:localnet".into(),
        genesis_hash: "localnet".into(),
        source_id: "public".into(),
        catalog_file: dir.0.join("catalog"),
        manifest_directory: manifests.clone(),
        max_bytes: 1000000,
        max_updates: 100,
        max_banks: 8,
        max_sessions: 4,
        refs_endpoint: None,
        refs_token_file: None,
        shared_reclamation: false,
    })
    .unwrap();
    o.genesis("localnet").unwrap();
    assert!(!manifests.exists());
    assert!(o.keys().is_empty());
    assert!(
        manifests.is_dir(),
        "maintenance must preserve the original cold directory initialization"
    );
    request(&manifests, "first");
    assert_eq!(o.keys(), vec![key(1)]);
}

#[test]
fn first_real_native_write_version_zero_is_retained_without_poisoning() {
    let directory = Temp::new();
    let mut source = observer(&directory.0);
    let mut row = write(10);
    row.write_version = 0;
    source
        .observe(row.clone())
        .expect("Agave's first notifier version is zero");
    source
        .observe(row.clone())
        .expect("identical callback remains idempotent");
    frozen(&mut source, 10);
    let manifests = frozen(&mut source, 11);
    let manifest = manifests.iter().find(|m| m.bank.slot == 11).unwrap();
    assert_eq!(manifest.parent_accounts[0].write_version, 0);
    assert_eq!(
        manifest.expected_account_updates, 0,
        "inherited version zero must not fabricate an observed child write"
    );
    assert!(manifest.native_writes.is_empty());
    let mut next = write(12);
    next.write_version = 1;
    source.observe(next).unwrap();
    assert!(frozen(&mut source, 12).iter().any(|m| m.bank.slot == 12));

    let conflict_directory = Temp::new();
    let mut conflict = observer(&conflict_directory.0);
    conflict.observe(row.clone()).unwrap();
    row.data_base64 = "AQ==".into();
    assert!(
        conflict.observe(row).is_err(),
        "conflicting duplicate version zero must poison the source"
    );
}
