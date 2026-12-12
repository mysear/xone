//! One private namespace, one writer under checkpoint_gate. A rename is the
//! durable intent: even after a partial unlink the directory name pins the
//! store, payload, manifest and original age. Never recursively remove a tree.
use super::{AtomicBool, Duration, Ordering, Parser, Remote, RemotePublication};
use std::{fs, path::Path, time::UNIX_EPOCH};
use xone_domain::{err, Result};
use xone_kafka_transport::{
    checkpoint::{self, retention},
    Bootstrap,
};

fn sync(path: &Path) -> Result<()> {
    fs::File::open(path)
        .and_then(|file| file.sync_all())
        .map_err(|_| err("CHECKPOINT_RECLAIM_SYNC"))
}

fn directory(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        _ => Err(err("CHECKPOINT_RECLAIM_DIRECTORY")),
    }
}

struct Intent {
    store: String,
    object: String,
    pin: String,
    modified_ns: u64,
}

impl Intent {
    fn name(&self) -> String {
        format!(
            "{}-{}-{}-{}",
            self.store, self.object, self.pin, self.modified_ns
        )
    }
    fn pending(ledger: &Path) -> Result<Option<Self>> {
        if !directory(ledger)? {
            return Ok(None);
        }
        let invalid = || err("CHECKPOINT_RECLAIM_JOURNAL");
        let mut entries = fs::read_dir(ledger).map_err(|_| invalid())?;
        let Some(entry) = entries.next() else {
            return Ok(None);
        };
        let entry = entry.map_err(|_| invalid())?;
        if entries.next().is_some() || !directory(&entry.path())? {
            return Err(invalid());
        }
        let name = entry.file_name().into_string().map_err(|_| invalid())?;
        let parts: Vec<_> = name.split('-').collect();
        if parts.len() != 4
            || parts[..3].iter().any(|s| {
                s.len() != 64
                    || !s
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            })
        {
            return Err(invalid());
        }
        let intent = Self {
            store: parts[0].into(),
            object: parts[1].into(),
            pin: parts[2].into(),
            modified_ns: parts[3].parse().map_err(|_| invalid())?,
        };
        if intent.name() != name {
            return Err(invalid());
        }
        Ok(Some(intent))
    }
}

fn modified(path: &Path) -> Result<u64> {
    fs::symlink_metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .and_then(|age| u64::try_from(age.as_nanos()).ok())
        .ok_or_else(|| err("CHECKPOINT_RECLAIM_CLOCK"))
}

// Only the exact remote bytes may be removed. In particular a new certificate,
// symlink or unrelated file never becomes part of an interrupted operation.
fn verified_files<'a>(
    dir: &Path,
    expected: &'a [(&'a str, &[u8])],
    resumed: bool,
) -> Result<Vec<&'a str>> {
    let invalid = || err("CHECKPOINT_RECLAIM_CHANGED");
    if !directory(dir)? {
        return Err(invalid());
    }
    let mut files = Vec::new();
    for entry in fs::read_dir(dir).map_err(|_| invalid())? {
        let entry = entry.map_err(|_| invalid())?;
        let (name, bytes) = expected
            .iter()
            .copied()
            .find(|(name, _)| entry.file_name() == *name)
            .ok_or_else(invalid)?;
        let raw = checkpoint::local::read_regular(&entry.path(), bytes.len())?;
        if raw != bytes {
            return Err(invalid());
        }
        files.push(name);
    }
    if !resumed && files.len() != expected.len() {
        return Err(invalid());
    }
    Ok(files)
}

pub(super) fn maintain(
    parser: &Parser,
    key: &str,
    root: &Path,
    boot: &Bootstrap,
    stopped: &AtomicBool,
) -> Result<()> {
    let journal = &parser.config.config.journal;
    let store = journal
        .checkpoint_store
        .as_ref()
        .ok_or_else(|| err("CHECKPOINT_STORE_REQUIRED"))?;
    let policy = store
        .local_retention
        .as_ref()
        .filter(|p| p.reclaim_enabled && p.auto_reclaim)
        .ok_or_else(|| err("CHECKPOINT_RECLAIM_DISABLED"))?;
    let policy: retention::Policy = serde_json::from_value(
        serde_json::to_value(policy).map_err(|_| err("CHECKPOINT_RETENTION_CONFIG"))?,
    )
    .map_err(|_| err("CHECKPOINT_RETENTION_CONFIG"))?;
    policy.validate()?;
    let public = root.join("public-v2");
    let ledger = root.join("reclaim-v1");
    if !directory(root)? {
        return Ok(());
    }
    let pending = Intent::pending(&ledger)?;
    if !directory(&public)? {
        return if pending.is_some() {
            Err(err("CHECKPOINT_RECLAIM_DIRECTORY"))
        } else {
            Ok(())
        };
    }
    let clock =
        || i64::try_from(xone_observability::now_ms()).map_err(|_| err("CHECKPOINT_RECLAIM_CLOCK"));
    let now = clock()?;
    let guard = || {
        if stopped.load(Ordering::Acquire)
            || *parser.stream_stop.borrow()
            || !parser.started.load(Ordering::Acquire)
        {
            return Err(err("CHECKPOINT_CANCELLED"));
        }
        let current = parser.stores[key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .bootstrap_head()?;
        if current.0 != boot.snapshot.reference || current.1 != boot.cursor {
            return Err(err("CHECKPOINT_RETENTION_SOURCE_CHANGED"));
        }
        Ok(())
    };
    let maximum = journal.max_payload_bytes;
    let plan = retention::plan_with_pending(
        root,
        boot,
        maximum,
        &store.base_url,
        &policy,
        now,
        pending.as_ref().map(|p| p.object.as_str()),
        guard,
    )?;
    let resumed = pending.is_some();
    // Advance at most one object per publication, always starting with the
    // oldest eligible backup. A pending operation takes priority over new work.
    let intent = if let Some(intent) = pending {
        intent
    } else {
        let Some(row) = plan
            .objects
            .iter()
            .filter(|r| r.selected && r.files == 3)
            .min_by_key(|r| r.reference.as_ref().map(|s| s.journal_seq))
        else {
            return Ok(());
        };
        Intent {
            store: plan.store_sha256.clone(),
            object: row.object_sha256.clone(),
            pin: row.manifest_sha256.clone(),
            modified_ns: modified(&public.join(&row.object_sha256).join("manifest.json"))?,
        }
    };
    if intent.store != plan.store_sha256 {
        return Err(err("CHECKPOINT_RECLAIM_STORE_CHANGED"));
    }
    let remote = Remote::new(
        store,
        journal
            .source_auth_tokens
            .get(&store.base_url)
            .map(String::as_str)
            .unwrap_or(""),
        Duration::from_millis(journal.request_timeout_ms),
    )?;
    let runtime = tokio::runtime::Handle::current();
    let url = format!(
        "{}/public-v2/{}/manifest.json",
        store.base_url, intent.object
    );
    let budget = policy.max_read_bytes - plan.read_bytes;
    if plan.scanned_entries + 4 > policy.max_entries {
        return Err(err("CHECKPOINT_RETENTION_SCAN_BUDGET"));
    }
    guard()?;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(journal.request_timeout_ms);
    let raw = runtime
        .block_on(tokio::time::timeout_at(
            deadline,
            remote.get(&url, budget.min(65536) as usize),
        ))
        .map_err(|_| err("CHECKPOINT_DEADLINE"))??
        .ok_or_else(|| err("CHECKPOINT_RECLAIM_REMOTE_BACKUP"))?;
    let manifest = checkpoint::parse_manifest(&raw, &intent.pin, maximum)?;
    let old = &manifest.reference;
    let head = &boot.snapshot.reference;
    let cutoff = i128::from(now) - i128::from(policy.min_age_ms);
    if manifest.sha256 != intent.object
        || old.block.chain_key != head.block.chain_key
        || old.owner_service != head.owner_service
        || old.owner_assignment_version > head.owner_assignment_version
        || old.writer_epoch > head.writer_epoch
        || old.canonical_epoch > head.canonical_epoch
        || old.journal_seq > head.journal_seq
        || i128::from(old.block.timestamp_ms) > cutoff
        || i128::from(intent.modified_ns) > cutoff * 1_000_000
    {
        return Err(err("CHECKPOINT_RECLAIM_PROTECTED"));
    }
    let newer = plan
        .objects
        .iter()
        .filter(|r| {
            r.reason != "FUTURE_IDENTITY"
                && r.reference.as_ref().is_some_and(|s| {
                    s.journal_seq > old.journal_seq
                        || s.journal_seq == old.journal_seq && r.object_sha256 < intent.object
                })
        })
        .count();
    if newer < policy.keep_latest as usize {
        return Err(err("CHECKPOINT_RECLAIM_PROTECTED"));
    }
    let certificate = serde_json::to_vec(&RemotePublication {
        manifest: manifest.clone(),
        manifest_url: url,
        manifest_sha256: intent.pin.clone(),
    })
    .map_err(|_| err("CHECKPOINT_CERTIFICATE_ENCODING"))?;
    if 2 * (manifest.size + raw.len() as u64) + certificate.len() as u64 > budget {
        return Err(err("CHECKPOINT_RECLAIM_READ_BUDGET"));
    }
    guard()?;
    let payload = runtime
        .block_on(tokio::time::timeout_at(
            deadline,
            remote.read_payload(&manifest),
        ))
        .map_err(|_| err("CHECKPOINT_DEADLINE"))??;
    checkpoint::decode(&raw, &payload, &intent.pin, maximum)?;
    let marker = remote.marker_name();
    let expected = [
        ("manifest.json", raw.as_slice()),
        ("bootstrap.pb", payload.as_slice()),
        (marker.as_str(), certificate.as_slice()),
    ];
    let staged = ledger.join(intent.name());
    let original = public.join(&intent.object);
    let dir = if resumed { &staged } else { &original };
    guard()?;
    let files = verified_files(dir, &expected, resumed)?;
    if files.contains(&"manifest.json")
        && modified(&dir.join("manifest.json"))? != intent.modified_ns
    {
        return Err(err("CHECKPOINT_RECLAIM_CHANGED"));
    }
    let authorize = || {
        guard()?;
        if runtime.block_on(parser.checked_current(key))?.reference != boot.snapshot.reference {
            return Err(err("CHECKPOINT_RETENTION_SOURCE_CHANGED"));
        }
        let elapsed = clock()? - now;
        if elapsed < 0 || elapsed as u64 > policy.plan_ttl_ms {
            return Err(err("CHECKPOINT_RECLAIM_PLAN_EXPIRED"));
        }
        guard()
    };
    if !resumed {
        authorize()?;
        if !directory(&ledger)? {
            fs::create_dir(&ledger).map_err(|_| err("CHECKPOINT_RECLAIM_DIRECTORY"))?;
            sync(root)?;
        }
        if Intent::pending(&ledger)?.is_some() {
            return Err(err("CHECKPOINT_RECLAIM_PENDING"));
        }
        fs::rename(&original, &staged).map_err(|_| err("CHECKPOINT_RECLAIM_RENAME"))?;
        sync(&ledger)?;
        sync(&public)?;
    }
    for file in files {
        authorize()?;
        fs::remove_file(staged.join(file)).map_err(|_| err("CHECKPOINT_RECLAIM_UNLINK"))?;
    }
    sync(&staged)?;
    authorize()?;
    fs::remove_dir(staged).map_err(|_| err("CHECKPOINT_RECLAIM_DIRECTORY"))?;
    sync(&ledger)?;
    parser.logger.event("info","checkpoint.reclaimed",serde_json::json!({"chain_key":key,"automatic":true,"resumed":resumed,"object_sha256":intent.object,"completed_objects":1}));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{periodic_tests::committed, remote_tests::Fixture};
    use super::*;
    use reqwest::StatusCode;
    use sha2::{Digest, Sha256};

    async fn prepared(max_files: u64) -> (Fixture, std::path::PathBuf, Vec<RemotePublication>) {
        let f = Fixture::new_options(
            3600000,
            false,
            "",
            Some(xone_config::CheckpointBudget {
                max_bytes: 1 << 20,
                max_files,
                max_entries: 256,
            }),
            Some(xone_config::CheckpointRetention {
                auto_reclaim: true,
                reclaim_enabled: true,
                plan_ttl_ms: 30000,
                keep_latest: 2,
                min_age_ms: 1,
                max_remove: 1,
                max_objects: 32,
                max_entries: 256,
                max_read_bytes: 1 << 20,
            }),
        )
        .await;
        let mut config = f.parser.config.config.clone();
        config.validate("chain-parser-rust").unwrap();
        config
            .journal
            .checkpoint_store
            .as_mut()
            .unwrap()
            .local_budget = None;
        assert_eq!(
            config.validate("chain-parser-rust").unwrap_err().0,
            "CHECKPOINT_RECLAIM_AUTO_CONFIG"
        );
        let root = f
            .parser
            .config
            .resolve(&f.parser.config.config.state.path)
            .join("checkpoints")
            .join(f.key.replace(':', "-"));
        let mut publications = Vec::new();
        for i in 0..3 {
            if i > 0 {
                committed(&f, &f.key, 100 + i);
            }
            let (status, value) = f.publish().await;
            assert_eq!(status, StatusCode::OK, "{value}");
            let p: RemotePublication =
                serde_json::from_value(value["remote_checkpoints"][0].clone()).unwrap();
            publications.push(p);
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
        (f, root, publications)
    }

    #[tokio::test]
    async fn rust_automatic_reclaim_requires_remote_backup_before_admitting_new_checkpoint() {
        let (f, root, publications) = prepared(10).await;
        let oldest = &publications[0].manifest.sha256;
        let public = root.join("public-v2");
        let old = public.join(oldest);
        committed(&f, &f.key, 103);
        f.objects.lock().unwrap().failed_id = Some(oldest.clone());
        assert_eq!(f.publish().await.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(old.join("bootstrap.pb").is_file());
        assert!(!root.join("reclaim-v1").exists());
        f.objects.lock().unwrap().failed_id = None;
        let (status, value) = f.publish().await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert!(!old.exists());
        assert!(f
            .objects
            .lock()
            .unwrap()
            .data
            .contains_key(&format!("/bucket/public-v2/{oldest}/manifest.json")));
        for p in &publications[1..] {
            assert!(public
                .join(&p.manifest.sha256)
                .join("bootstrap.pb")
                .is_file());
        }
        assert_eq!(f.catalog().await.0, StatusCode::OK);
        f.close().await;
    }

    #[tokio::test]
    async fn rust_automatic_reclaim_skips_multiple_certificates_before_counting_quota() {
        let (f, root, publications) = prepared(14).await;
        let public = root.join("public-v2");
        let oldest = public.join(&publications[0].manifest.sha256);
        let second = public.join(&publications[1].manifest.sha256);
        let mut backup = publications[0].clone();
        let base = "https://backup.example/bucket";
        backup.manifest_url = format!("{base}/public-v2/{}/manifest.json", backup.manifest.sha256);
        let certificate = oldest.join(format!("remote-{}.json", hex::encode(Sha256::digest(base))));
        fs::write(&certificate, serde_json::to_vec(&backup).unwrap()).unwrap();
        committed(&f, &f.key, 103);
        let (status, value) = f.publish().await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert!(second.exists());
        committed(&f, &f.key, 104);
        let (status, value) = f.publish().await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert!(oldest.join("bootstrap.pb").is_file());
        assert!(certificate.is_file());
        assert!(!second.exists());
        assert!(public.join(&publications[2].manifest.sha256).exists());
        f.close().await;
    }

    #[tokio::test]
    async fn rust_automatic_reclaim_resumes_partial_unlink_and_rechecks_candidates() {
        let (f, root, publications) = prepared(10).await;
        let first = &publications[0];
        let public = root.join("public-v2");
        let old = public.join(&first.manifest.sha256);
        let ledger = root.join("reclaim-v1");
        fs::create_dir(&ledger).unwrap();
        let intent = Intent {
            store: hex::encode(Sha256::digest(f.base.as_bytes())),
            object: first.manifest.sha256.clone(),
            pin: first.manifest_sha256.clone(),
            modified_ns: modified(&old.join("manifest.json")).unwrap(),
        };
        let pending = ledger.join(intent.name());
        fs::rename(&old, &pending).unwrap();
        fs::remove_file(pending.join("bootstrap.pb")).unwrap();
        let candidate = public.join(format!("candidate-{}.json", "1".repeat(64)));
        fs::write(&candidate, serde_json::to_vec(first).unwrap()).unwrap();
        assert_eq!(f.publish().await.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(pending.join("manifest.json").exists());
        fs::remove_file(candidate).unwrap();
        f.objects.lock().unwrap().mode = "corrupt-read".into();
        assert_eq!(f.publish().await.0, StatusCode::SERVICE_UNAVAILABLE);
        assert!(pending.join("manifest.json").exists());
        f.objects.lock().unwrap().mode.clear();
        let (status, value) = f.publish().await;
        assert_eq!(status, StatusCode::OK, "{value}");
        assert!(!pending.exists());
        assert_eq!(f.catalog().await.0, StatusCode::OK);
        f.close().await;
    }
}
