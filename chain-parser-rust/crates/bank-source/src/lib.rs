//! Native self-hosted Agave observer, NOT a Geyser block reconstruction proof.
//! The supplied pinned patch calls observe_write synchronously at the notifier
//! and freezes a complete scope through Bank::get_account after freeze's lock.
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};
pub mod receipt;
mod retention {
    use crate::{err, set_exchange_mode, Result};
    use sha2::{Digest, Sha256};
    use std::{
        fs::{self, File, OpenOptions, TryLockError},
        io::ErrorKind,
        path::{Path, PathBuf},
    };

    const LOCK_DIRECTORY: &str = ".xone-retention-locks";
    const STRIPES: u8 = 64;

    pub(crate) fn session_stripe(session: &str) -> Option<u8> {
        let prefix = session.strip_suffix("-gc1")?;
        if prefix.is_empty()
            || session.len() > 128
            || !session
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
        Some(Sha256::digest(session.as_bytes())[0] % STRIPES)
    }

    fn open_stripe(directory: &Path, stripe: u8) -> Result<(File, PathBuf)> {
        let lock_directory = directory.join(LOCK_DIRECTORY);
        let created = match fs::create_dir(&lock_directory) {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => false,
            Err(_) => return Err(err("NATIVE_SOURCE_SHARED_LOCK_IO")),
        };
        if !fs::symlink_metadata(&lock_directory)
            .map_err(|_| err("NATIVE_SOURCE_SHARED_LOCK_IO"))?
            .is_dir()
        {
            return Err(err("NATIVE_SOURCE_SHARED_LOCK_IO"));
        }
        if created {
            let lock_dir = File::open(&lock_directory)
                .map_err(|_| err("NATIVE_SOURCE_SHARED_LOCK_IO"))?;
            check_named_inode(&lock_dir, &lock_directory, true)?;
            set_exchange_mode(&lock_dir, 0o2770).map_err(|_| err("NATIVE_SOURCE_SHARED_LOCK_IO"))?;
        }
        let path = lock_directory.join(format!("{stripe:02x}.lock"));
        let options = || {
            let mut options = OpenOptions::new();
            options.read(true).write(true);
            options
        };
        let file = match options().create_new(true).open(&path) {
            Ok(file) => {
                set_exchange_mode(&file, 0o660).map_err(|_| err("NATIVE_SOURCE_SHARED_LOCK_IO"))?;
                file
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&path)
                    .map_err(|_| err("NATIVE_SOURCE_SHARED_LOCK_IO"))?
                    .is_file()
                {
                    return Err(err("NATIVE_SOURCE_SHARED_LOCK_IO"));
                }
                options()
                    .open(&path)
                    .map_err(|_| err("NATIVE_SOURCE_SHARED_LOCK_IO"))?
            }
            Err(_) => return Err(err("NATIVE_SOURCE_SHARED_LOCK_IO")),
        };
        Ok((file, path))
    }

    pub(super) fn check_inode(file: &File, path: &Path) -> Result<()> {
        check_named_inode(file, path, false)
    }

    #[cfg(unix)]
    fn check_named_inode(file: &File, path: &Path, directory: bool) -> Result<()> {
        use std::os::unix::fs::MetadataExt;

        let opened = file
            .metadata()
            .map_err(|_| err("NATIVE_SOURCE_SHARED_LOCK_IO"))?;
        let named = fs::symlink_metadata(path).map_err(|_| err("NATIVE_SOURCE_SHARED_LOCK_IO"))?;
        let correct_type = if directory {
            opened.is_dir() && named.is_dir()
        } else {
            opened.is_file() && named.is_file()
        };
        if !correct_type || (opened.dev(), opened.ino()) != (named.dev(), named.ino()) {
            return Err(err("NATIVE_SOURCE_SHARED_LOCK_IO"));
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn check_named_inode(_file: &File, _path: &Path, _directory: bool) -> Result<()> {
        Err(err("NATIVE_SOURCE_SHARED_LOCK_IO"))
    }

    /// Keep this handle open while the session can read the shared source directory.
    /// The exchange filesystem must provide locks across its clients. Stripe files
    /// are permanent and remain in place while either side can use the exchange.
    pub fn pin_shared_session(directory: &Path, session: &str) -> Result<File> {
        let stripe = session_stripe(session).ok_or_else(|| err("NATIVE_SOURCE_SHARED_SESSION"))?;
        let (file, path) = open_stripe(directory, stripe)?;
        match file.try_lock_shared() {
            Ok(()) => (),
            Err(TryLockError::WouldBlock) => return Err(err("NATIVE_SOURCE_SHARED_LOCK_BUSY")),
            Err(TryLockError::Error(_)) => return Err(err("NATIVE_SOURCE_SHARED_LOCK_IO")),
        }
        check_inode(&file, &path)?;
        Ok(file)
    }

    pub(crate) fn try_reclaim_stripe(directory: &Path, stripe: u8) -> Result<Option<File>> {
        let (file, path) = open_stripe(directory, stripe)?;
        match file.try_lock() {
            Ok(()) => {
                check_inode(&file, &path)?;
                Ok(Some(file))
            }
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(_)) => Err(err("NATIVE_SOURCE_SHARED_LOCK_IO")),
        }
    }
}
pub use retention::pin_shared_session;
#[cfg(test)]
mod request_inventory_tests;
#[derive(Debug)]
pub struct SourceError(String);
impl std::fmt::Display for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for SourceError {}
pub type Result<T> = std::result::Result<T, SourceError>;
pub fn source_error(reason: &str) -> SourceError {
    SourceError(reason.into())
}
fn err(reason: &str) -> SourceError {
    source_error(reason)
}

#[cfg(unix)]
fn set_exchange_mode(file: &std::fs::File, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    file.set_permissions(std::fs::Permissions::from_mode(mode))?;
    if file.metadata()?.permissions().mode() & 0o7777 != mode {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_exchange_mode(_file: &std::fs::File, _mode: u32) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Set the permissions of a newly created request or manifest in a shared
/// Bank exchange before publishing its pathname. Pass the new file's own handle.
pub fn share_exchange_file(file: &std::fs::File) -> Result<()> {
    let error = || err("NATIVE_SOURCE_SHARED_FILE_PERMISSIONS");
    if !file.metadata().map_err(|_| error())?.is_file() {
        return Err(error());
    }
    set_exchange_mode(file, 0o640).map_err(|_| error())
}

fn key(value: &str) -> Result<[u8; 32]> {
    bs58::decode(value)
        .into_vec()
        .map_err(|_| err("NATIVE_SOURCE_PUBKEY"))?
        .try_into()
        .map_err(|_| err("NATIVE_SOURCE_PUBKEY"))
}
fn read_bounded<T: serde::de::DeserializeOwned>(path: &std::path::Path, max: usize) -> Result<T> {
    let file = std::fs::File::open(path).map_err(|_| err("NATIVE_SOURCE_IO"))?;
    read_bounded_file(file, max)
}
fn read_bounded_file<T: serde::de::DeserializeOwned>(file: impl std::io::Read, max: usize) -> Result<T> {
    use std::io::Read;
    let mut b = Vec::new();
    file.take(max as u64 + 1)
        .read_to_end(&mut b)
        .map_err(|_| err("NATIVE_SOURCE_IO"))?;
    if b.len() > max {
        return Err(err("NATIVE_SOURCE_BYTE_BUDGET"));
    }
    serde_json::from_slice(&b).map_err(|_| err("NATIVE_SOURCE_SCHEMA"))
}
fn request_entry_disappeared(path: &std::path::Path, error: &std::io::Error) -> bool {
    // An absent target of an existing symlink, or an absent inventory
    // directory, must still fail closed.
    error.kind() == std::io::ErrorKind::NotFound
        && std::fs::symlink_metadata(path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        && path
            .parent()
            .and_then(|parent| std::fs::metadata(parent).ok())
            .is_some_and(|metadata| metadata.is_dir())
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ManifestAccount {
    pub pubkey: String,
    pub owner: String,
    pub lamports: u64,
    pub executable: bool,
    pub rent_epoch: u64,
    pub write_slot: u64,
    pub write_bank_id: u64,
    pub write_version: u64,
    pub data_base64: String,
    pub txn_signature_base64: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct FinalVersion {
    pub pubkey: String,
    pub write_version: u64,
    pub account_sha256: String,
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ManifestAnchor {
    pub slot: u64,
    pub bank_id: u64,
    pub blockhash: String,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeTransactionWitness {
    pub transaction_count: u64,
    pub ordered_signatures_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordered_receipts_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordered_receipt_details_sha256: Option<String>,
}
impl NativeTransactionWitness {
    pub fn valid(&self, max_updates: usize) -> bool {
        let digest = |value: &str| {
            value.len() == 64 && value.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        };
        self.transaction_count <= max_updates as u64
            && digest(&self.ordered_signatures_sha256)
            && self.ordered_receipts_sha256.as_deref().is_none_or(digest)
            && self.ordered_receipt_details_sha256.as_deref().is_none_or(|value| {
                self.ordered_receipts_sha256.is_some() && digest(value)
            })
    }
}

fn transaction_digest_prefix(
    domain: &[u8],
    slot: u64,
    bank_id: u64,
    blockhash: &str,
    transaction_count: u64,
) -> Sha256 {
    let mut digest = Sha256::new();
    digest.update(domain);
    digest.update(slot.to_be_bytes());
    digest.update(bank_id.to_be_bytes());
    digest.update((blockhash.len() as u64).to_be_bytes());
    digest.update(blockhash.as_bytes());
    digest.update(transaction_count.to_be_bytes());
    digest
}

pub fn ordered_transaction_digest(
    slot: u64,
    bank_id: u64,
    blockhash: &str,
    transaction_count: u64,
    signatures: impl IntoIterator<Item = [u8; 64]>,
) -> String {
    let mut digest = transaction_digest_prefix(
        b"xone/solana/frozen-bank-transactions-v1\0",
        slot,
        bank_id,
        blockhash,
        transaction_count,
    );
    for signature in signatures {
        digest.update(signature);
    }
    format!("{:x}", digest.finalize())
}

pub fn receipt_core_digest(
    fee: u64,
    compute_units: u64,
    cost_units: Option<u64>,
    error: Option<&serde_json::Value>,
    pre_balances: &[u64],
    post_balances: &[u64],
) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(b"xone/solana/native-receipt-core-v1\0");
    digest.update(fee.to_be_bytes());
    digest.update(compute_units.to_be_bytes());
    digest.update([u8::from(cost_units.is_some())]);
    if let Some(cost) = cost_units {
        digest.update(cost.to_be_bytes());
    }
    let error = error.map_or_else(String::new, serde_json::Value::to_string);
    digest.update((error.len() as u64).to_be_bytes());
    digest.update(error.as_bytes());
    for balances in [pre_balances, post_balances] {
        digest.update((balances.len() as u64).to_be_bytes());
        for value in balances {
            digest.update(value.to_be_bytes());
        }
    }
    digest.finalize().into()
}

pub fn ordered_receipt_digest(
    slot: u64,
    bank_id: u64,
    blockhash: &str,
    transaction_count: u64,
    rows: impl IntoIterator<Item = ([u8; 64], [u8; 32])>,
) -> String {
    ordered_receipts_for(
        b"xone/solana/frozen-bank-receipts-v1\0",
        slot,
        bank_id,
        blockhash,
        transaction_count,
        rows,
    )
}

pub fn ordered_receipt_details_digest(
    slot: u64,
    bank_id: u64,
    blockhash: &str,
    transaction_count: u64,
    rows: impl IntoIterator<Item = ([u8; 64], [u8; 32])>,
) -> String {
    ordered_receipts_for(
        b"xone/solana/frozen-bank-receipt-details-v1\0",
        slot,
        bank_id,
        blockhash,
        transaction_count,
        rows,
    )
}

fn ordered_receipts_for(
    domain: &[u8],
    slot: u64,
    bank_id: u64,
    blockhash: &str,
    transaction_count: u64,
    rows: impl IntoIterator<Item = ([u8; 64], [u8; 32])>,
) -> String {
    let mut digest = transaction_digest_prefix(domain, slot, bank_id, blockhash, transaction_count);
    for (signature, receipt) in rows {
        digest.update(signature);
        digest.update(receipt);
    }
    format!("{:x}", digest.finalize())
}

fn native_manifest_version(transactions: Option<&NativeTransactionWitness>) -> u32 {
    match transactions {
        Some(witness) if witness.ordered_receipt_details_sha256.is_some() => 5,
        Some(witness) if witness.ordered_receipts_sha256.is_some() => 4,
        Some(_) => 3,
        None => 2,
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct BankManifest {
    pub version: u32,
    pub chain_key: String,
    pub genesis_hash: String,
    pub source_id: String,
    pub session_id: String,
    pub catalog_identity: String,
    pub parent: ManifestAnchor,
    pub bank: ManifestAnchor,
    pub timestamp_ms: u64,
    pub parent_accounts: Vec<ManifestAccount>,
    pub expected_account_updates: u64,
    pub final_versions: Vec<FinalVersion>,
    pub skipped_slots: Vec<u64>,
    #[serde(default)]
    pub native_writes: Vec<ManifestAccount>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_transactions: Option<NativeTransactionWitness>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Catalog {
    version: u32,
    revision: u64,
    chain_key: String,
    genesis_hash: String,
}
fn fingerprint(a: &ManifestAccount) -> Result<String> {
    let mut h = Sha256::new();
    h.update(b"xone/solana/account-v1\0");
    h.update(a.write_slot.to_be_bytes());
    h.update(a.write_bank_id.to_be_bytes());
    h.update(key(&a.pubkey)?);
    h.update(key(&a.owner)?);
    h.update(a.lamports.to_be_bytes());
    h.update([u8::from(a.executable), 0]);
    h.update(a.rent_epoch.to_be_bytes());
    h.update(a.write_version.to_be_bytes());
    let data = STANDARD
        .decode(&a.data_base64)
        .map_err(|_| err("NATIVE_SOURCE_DATA"))?;
    h.update((data.len() as u64).to_be_bytes());
    h.update(data);
    if let Some(s) = &a.txn_signature_base64 {
        let s = STANDARD
            .decode(s)
            .map_err(|_| err("NATIVE_SOURCE_SIGNATURE"))?;
        if s.len() != 64 {
            return Err(err("NATIVE_SOURCE_SIGNATURE"));
        }
        h.update([1]);
        h.update(s);
    } else {
        h.update([0]);
    }
    Ok(format!("{:x}", h.finalize()))
}
pub const AGAVE_TAG: &str = "v4.3.0";
pub const YELLOWSTONE_PIN: &str = "10f0af69d150637d8e3eaaf83b179d640988dd3c";
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeIdentity {
    pub slot: u64,
    pub bank_id: u64,
    pub blockhash: String,
    pub state_hash: String,
    pub parent_bank_id: Option<u64>,
    pub timestamp_ms: u64,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenAccount {
    pub pubkey: String,
    pub owner: String,
    pub lamports: u64,
    pub executable: bool,
    pub rent_epoch: u64,
    pub data_base64: String,
}
impl FrozenAccount {
    /// Canonical state for an address the frozen Bank lookup proved absent.
    pub fn absent(pubkey: &str) -> Self {
        Self {
            pubkey: pubkey.to_owned(),
            owner: "11111111111111111111111111111111".into(),
            lamports: 0,
            executable: false,
            rent_epoch: 0,
            data_base64: String::new(),
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceConfig {
    pub chain_key: String,
    pub genesis_hash: String,
    pub source_id: String,
    pub catalog_file: PathBuf,
    pub manifest_directory: PathBuf,
    pub max_bytes: usize,
    pub max_updates: usize,
    pub max_banks: usize,
    pub max_sessions: usize,
    #[serde(default)]
    pub refs_endpoint: Option<String>,
    #[serde(default)]
    pub refs_token_file: Option<PathBuf>,
    #[serde(default)]
    pub shared_reclamation: bool,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionRequest {
    pub version: u32,
    pub chain_key: String,
    pub genesis_hash: String,
    pub source_id: String,
    pub session_id: String,
    pub catalog_identity: String,
    pub catalog_revision: u64,
    pub scope_accounts: Vec<String>,
    #[serde(default)]
    pub from_slot: Option<u64>,
    pub expires_ms: u64,
}
#[derive(Clone)]
struct Frozen {
    writes: Vec<ManifestAccount>,
    identity: NativeIdentity,
    rows: BTreeMap<String, ManifestAccount>,
    complete_transition: bool,
    native_transactions: Option<NativeTransactionWitness>,
}
struct Writes {
    rows: BTreeMap<(String, u64), ManifestAccount>,
    bytes: usize,
}
struct CommittedTransactions {
    slot: u64,
    rows: BTreeMap<usize, CommittedRow>,
}
#[derive(PartialEq, Eq)]
struct CommittedRow {
    signature: [u8; 64],
    receipt: Option<[u8; 32]>,
    details: Option<[u8; 32]>,
}
const NATIVE_TRANSACTION_ROW_BYTES: usize = 192;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum TransactionEvidence {
    Signatures,
    ReceiptCore,
    ReceiptDetails,
}
struct SessionInventory {
    requests: Vec<SessionRequest>,
    entries: usize,
    reclaimed_on_admission: bool,
}
pub struct Observer {
    config: SourceConfig,
    catalog: Catalog,
    scope: BTreeSet<String>,
    scope_bytes: BTreeSet<[u8; 32]>,
    scope_expires_ms: u64,
    genesis: Option<String>,
    notifier_live: bool,
    writes: BTreeMap<u64, Writes>,
    transactions: BTreeMap<u64, CommittedTransactions>,
    transaction_bytes: usize,
    banks: BTreeMap<u64, Frozen>,
    failed: Option<String>,
}
impl Observer {
    pub fn new(config: SourceConfig) -> Result<Self> {
        if config.max_bytes == 0
            || config.max_updates == 0
            || config.max_banks < 2
            || config.max_sessions == 0
        {
            return Err(err("NATIVE_SOURCE_BUDGET"));
        }
        let catalog: Catalog = read_bounded(&config.catalog_file, config.max_bytes)?;
        if catalog.version != 1
            || catalog.chain_key != config.chain_key
            || catalog.genesis_hash != config.genesis_hash
        {
            return Err(err("NATIVE_SOURCE_CHAIN"));
        }
        let scope = BTreeSet::new();
        Ok(Self {
            config,
            catalog,
            scope,
            scope_bytes: BTreeSet::new(),
            scope_expires_ms: 0,
            genesis: None,
            notifier_live: false,
            writes: BTreeMap::new(),
            transactions: BTreeMap::new(),
            transaction_bytes: 0,
            banks: BTreeMap::new(),
            failed: None,
        })
    }
    pub fn genesis(&mut self, actual: &str) -> Result<()> {
        if actual != self.config.genesis_hash {
            self.failed = Some("NATIVE_SOURCE_GENESIS".into());
            return Err(err("NATIVE_SOURCE_GENESIS"));
        }
        self.genesis = Some(actual.into());
        Ok(())
    }
    pub fn keys(&mut self) -> Vec<String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |t| t.as_millis() as u64);
        let _ = self.refresh_scope(now);
        self.scope.iter().cloned().collect()
    }
    fn refresh_scope(&mut self, now: u64) -> Result<()> {
        // Keep explicit scope lookups able to recover an over-budget directory
        // before the observer has admitted its first scope.
        self.clean_expired_requests(now)?;
        let inventory = self.sessions(now)?;
        self.scope_from_requests(&inventory.requests, now)
    }
    fn scope_from_requests(&mut self, requests: &[SessionRequest], now: u64) -> Result<()> {
        // Keep observing the admitted accounts through a transport reconnect
        // within the original lease. Only active requests receive manifests.
        if requests.is_empty() && now < self.scope_expires_ms {
            return Ok(());
        }
        let mut scope = BTreeSet::new();
        for r in requests {
            for id in &r.scope_accounts {
                key(id)?;
                scope.insert(id.clone());
                if scope.len() > self.config.max_updates {
                    return self.poison("NATIVE_SOURCE_SCOPE_BUDGET");
                }
            }
        }
        self.scope_bytes = scope
            .iter()
            .map(|id| key(id))
            .collect::<Result<BTreeSet<_>>>()?;
        self.scope = scope;
        self.scope_expires_ms = requests
            .iter()
            .map(|r| r.expires_ms)
            .min()
            .map_or(0, |expires| expires.min(now.saturating_add(5_000)));
        Ok(())
    }
    pub fn observe(&mut self, row: ManifestAccount) -> Result<()> {
        self.notifier_live = true;
        if self.scope.is_empty() {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |t| t.as_millis() as u64);
            self.refresh_scope(now)?;
        }
        if let Some(error) = &self.failed {
            return Err(err(error));
        }
        if self.banks.contains_key(&row.write_bank_id) {
            return self.poison("NATIVE_SOURCE_WRITE_AFTER_FREEZE");
        }
        if !self.scope.contains(&row.pubkey) {
            return Ok(());
        }
        key(&row.pubkey)?;
        key(&row.owner)?;
        // Agave starts its actual notifier counter at zero. Presence in this
        // callback, source/bank identity and conflict checks establish an
        // observed write; the numeric value is not a missing-metadata marker.
        self.check_pending_bank(row.write_bank_id)?;
        let bytes = serde_json::to_vec(&row)
            .map_err(|_| err("NATIVE_SOURCE_ENCODING"))?
            .len();
        let total = self
            .writes
            .values()
            .map(|w| w.bytes)
            .sum::<usize>()
            .saturating_add(self.transaction_bytes);
        if total
            .checked_add(bytes)
            .is_none_or(|n| n > self.config.max_bytes)
        {
            return self.poison("NATIVE_SOURCE_BYTE_BUDGET");
        }
        let w = self
            .writes
            .entry(row.write_bank_id)
            .or_insert_with(|| Writes {
                rows: BTreeMap::new(),
                bytes: 0,
            });
        if let Some(old) = w.rows.get(&(row.pubkey.clone(), row.write_version)) {
            if serde_json::to_vec(old).ok() != serde_json::to_vec(&row).ok() {
                return self.poison("NATIVE_SOURCE_WRITE_CONFLICT");
            }
            return Ok(());
        }
        if w.rows.len() >= self.config.max_updates {
            return self.poison("NATIVE_SOURCE_UPDATE_BUDGET");
        }
        w.bytes += bytes;
        w.rows.insert((row.pubkey.clone(), row.write_version), row);
        Ok(())
    }
    fn poison<T>(&mut self, reason: &str) -> Result<T> {
        self.failed = Some(reason.into());
        Err(err(reason))
    }
    fn check_pending_bank(&mut self, bank_id: u64) -> Result<()> {
        if self.writes.contains_key(&bank_id) || self.transactions.contains_key(&bank_id) {
            return Ok(());
        }
        let transaction_only = self
            .transactions
            .keys()
            .filter(|id| !self.writes.contains_key(id))
            .count();
        if self.writes.len() + transaction_only >= self.config.max_banks {
            return self.poison("NATIVE_SOURCE_BANK_BUDGET");
        }
        Ok(())
    }
    pub fn observe_transactions<'a>(
        &mut self,
        slot: u64,
        bank_id: u64,
        transactions: impl IntoIterator<Item = (usize, &'a [u8])>,
    ) -> Result<()> {
        self.observe_transaction_rows(
            slot,
            bank_id,
            transactions.into_iter().map(|(index, signature)| (index, signature, None, None)),
        )
    }

    pub fn observe_transaction_receipts<'a>(
        &mut self,
        slot: u64,
        bank_id: u64,
        receipts: impl IntoIterator<Item = (usize, &'a [u8], [u8; 32])>,
    ) -> Result<()> {
        self.observe_transaction_rows(
            slot,
            bank_id,
            receipts.into_iter().map(|(index, signature, digest)| (index, signature, Some(digest), None)),
        )
    }

    pub fn observe_transaction_receipt_details<'a>(
        &mut self,
        slot: u64,
        bank_id: u64,
        receipts: impl IntoIterator<Item = (usize, &'a [u8], [u8; 32], [u8; 32])>,
    ) -> Result<()> {
        self.observe_transaction_rows(
            slot,
            bank_id,
            receipts.into_iter().map(|(index, signature, core, details)| {
                (index, signature, Some(core), Some(details))
            }),
        )
    }

    fn observe_transaction_rows<'a>(
        &mut self,
        slot: u64,
        bank_id: u64,
        transactions: impl IntoIterator<Item = (usize, &'a [u8], Option<[u8; 32]>, Option<[u8; 32]>)>,
    ) -> Result<()> {
        if self.scope.is_empty() || self.banks.contains_key(&bank_id) {
            return Ok(());
        }
        if let Some(reason) = self.failed.as_deref() {
            return Err(err(reason));
        }
        let write_bytes = self
            .writes
            .values()
            .map(|writes| writes.bytes)
            .sum::<usize>();
        for (index, signature, receipt, details) in transactions {
            let Ok(signature) = <[u8; 64]>::try_from(signature) else {
                return self.poison("NATIVE_SOURCE_TRANSACTION_SIGNATURE");
            };
            if index >= self.config.max_updates {
                return self.poison("NATIVE_SOURCE_TRANSACTION_BUDGET");
            }
            self.check_pending_bank(bank_id)?;
            let bank = self
                .transactions
                .entry(bank_id)
                .or_insert_with(|| CommittedTransactions {
                    slot,
                    rows: BTreeMap::new(),
                });
            if bank.slot != slot {
                return self.poison("NATIVE_SOURCE_TRANSACTION_BANK");
            }
            let row = CommittedRow { signature, receipt, details };
            if let Some(previous) = bank.rows.get(&index) {
                if *previous != row {
                    return self.poison("NATIVE_SOURCE_TRANSACTION_CONFLICT");
                }
                continue;
            }
            let bytes = self
                .transaction_bytes
                .saturating_add(NATIVE_TRANSACTION_ROW_BYTES);
            if bytes.saturating_add(write_bytes) > self.config.max_bytes {
                return self.poison("NATIVE_SOURCE_BYTE_BUDGET");
            }
            bank.rows.insert(index, row);
            self.transaction_bytes = bytes;
        }
        Ok(())
    }

    fn take_transactions(&mut self, bank_id: u64) -> Option<CommittedTransactions> {
        let transactions = self.transactions.remove(&bank_id)?;
        self.transaction_bytes -= transactions.rows.len() * NATIVE_TRANSACTION_ROW_BYTES;
        Some(transactions)
    }
    /// Called only by the native Bank destructor for this exact bank identity.
    /// Frozen evidence may still anchor live children or retained owner references.
    /// Cleanup does not reset any integrity or resource failure.
    pub fn drop_bank(&mut self, bank_id: u64) {
        self.writes.remove(&bank_id);
        self.take_transactions(bank_id);
    }

    /// `read` MUST be the patched native frozen Bank read, not RPC or stream bytes.
    pub fn frozen(
        &mut self,
        id: NativeIdentity,
        read: impl Fn(&str) -> Result<FrozenAccount>,
    ) -> Result<Vec<BankManifest>> {
        self.freeze(id, None, read)
    }

    /// The count is read from the same frozen native Bank after commit ends.
    pub fn frozen_with_transactions(
        &mut self,
        id: NativeIdentity,
        count: u64,
        read: impl Fn(&str) -> Result<FrozenAccount>,
    ) -> Result<Vec<BankManifest>> {
        self.freeze(id, Some((count, TransactionEvidence::Signatures)), read)
    }

    pub fn frozen_with_receipts(
        &mut self,
        id: NativeIdentity,
        count: u64,
        read: impl Fn(&str) -> Result<FrozenAccount>,
    ) -> Result<Vec<BankManifest>> {
        self.freeze(id, Some((count, TransactionEvidence::ReceiptCore)), read)
    }

    pub fn frozen_with_receipt_details(
        &mut self,
        id: NativeIdentity,
        count: u64,
        read: impl Fn(&str) -> Result<FrozenAccount>,
    ) -> Result<Vec<BankManifest>> {
        self.freeze(id, Some((count, TransactionEvidence::ReceiptDetails)), read)
    }

    fn freeze(
        &mut self,
        id: NativeIdentity,
        native_transaction_count: Option<(u64, TransactionEvidence)>,
        read: impl Fn(&str) -> Result<FrozenAccount>,
    ) -> Result<Vec<BankManifest>> {
        if let Some(reason) = self.failed.as_deref() {
            return Err(err(reason));
        }
        if self.genesis.as_deref() != Some(&self.config.genesis_hash) {
            return Err(err("NATIVE_SOURCE_AUTHORITY_UNAVAILABLE"));
        }
        if let Some(old) = self.banks.get(&id.bank_id) {
            if old.identity.state_hash == id.state_hash && old.identity.slot == id.slot {
                return Ok(vec![]);
            }
            return self.poison("NATIVE_SOURCE_BANK_ID_REUSE");
        }
        if id.state_hash.is_empty() || key(&id.state_hash).is_err() || key(&id.blockhash).is_err() {
            return Err(err("NATIVE_SOURCE_BANK_IDENTITY"));
        }
        let fresh: Catalog = read_bounded(&self.config.catalog_file, self.config.max_bytes)?;
        if fresh.chain_key != self.catalog.chain_key
            || fresh.genesis_hash != self.catalog.genesis_hash
            || fresh.revision < self.catalog.revision
        {
            return Err(err("NATIVE_SOURCE_CATALOG_FENCE"));
        }
        if fresh.revision != self.catalog.revision {
            self.scope_expires_ms = 0;
        }
        self.catalog = fresh;
        let control_now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |t| t.as_millis() as u64);
        // Reuse one complete inventory for scope, export and re-attestation.
        // One bounded maintenance pass + one admission pass replaces the three
        // former directory scans; neither the scan nor per-file byte cap grows.
        self.clean_expired_requests(control_now)?;
        let inventory = self.sessions(control_now)?;
        self.scope_from_requests(&inventory.requests, control_now)?;
        if self.scope.is_empty() {
            self.drop_bank(id.bank_id);
            return Ok(vec![]);
        }
        if !self.notifier_live {
            return Err(err("NATIVE_SOURCE_AUTHORITY_UNAVAILABLE"));
        }
        let observed_transactions = self.take_transactions(id.bank_id);
        let native_transactions = native_transaction_count.and_then(|(transaction_count, evidence)| {
            let rows = match observed_transactions {
                Some(observed) if observed.slot == id.slot => observed.rows,
                None if transaction_count == 0 => BTreeMap::new(),
                _ => return None,
            };
            let receipts_required = evidence >= TransactionEvidence::ReceiptCore;
            let details_required = evidence == TransactionEvidence::ReceiptDetails;
            if rows.len() as u64 != transaction_count
                || !rows.keys().copied().eq(0..rows.len())
                || (receipts_required && rows.values().any(|row| row.receipt.is_none()))
                || (details_required && rows.values().any(|row| row.details.is_none()))
            {
                return None;
            }
            Some(NativeTransactionWitness {
                transaction_count,
                ordered_signatures_sha256: ordered_transaction_digest(
                    id.slot,
                    id.bank_id,
                    &id.blockhash,
                    transaction_count,
                    rows.values().map(|row| row.signature),
                ),
                ordered_receipts_sha256: receipts_required.then(|| {
                    ordered_receipt_digest(
                        id.slot,
                        id.bank_id,
                        &id.blockhash,
                        transaction_count,
                        rows.values().filter_map(|row| Some((row.signature, row.receipt?))),
                    )
                }),
                ordered_receipt_details_sha256: details_required.then(|| {
                    ordered_receipt_details_digest(
                        id.slot,
                        id.bank_id,
                        &id.blockhash,
                        transaction_count,
                        rows.values().filter_map(|row| Some((row.signature, row.details?))),
                    )
                }),
            })
        });
        let parent = id.parent_bank_id.and_then(|p| self.banks.get(&p)).cloned();
        let updates = self.writes.remove(&id.bank_id).unwrap_or(Writes {
            rows: BTreeMap::new(),
            bytes: 0,
        });
        let mut rows = BTreeMap::new();
        let mut bytes = 0usize;
        let mut missing_writes = false;
        if parent.is_some() && native_transaction_count.is_some() && native_transactions.is_none() {
            eprintln!(
                "xone native bank scope export skipped: incomplete transactions at slot {} bank {}",
                id.slot, id.bank_id
            );
        }
        for pubkey in &self.scope {
            let frozen = read(pubkey)?;
            if frozen.pubkey != *pubkey {
                return Err(err("NATIVE_SOURCE_READ_KEY"));
            }
            let latest = updates
                .rows
                .iter()
                .rfind(|((key, _), _)| key == pubkey)
                .map(|(_, r)| r);
            let previous = parent.as_ref().and_then(|p| p.rows.get(pubkey));
            let row = if let Some(row) = latest {
                if !same_state(row, &frozen) {
                    return self.poison("NATIVE_SOURCE_FINAL_BYTES_MISMATCH");
                }
                row.clone()
            } else if let Some(row) = previous.filter(|row| same_state(row, &frozen)) {
                row.clone()
            } else {
                // A changed parent row without a callback proves the transition
                // incomplete. The immutable read can still seed the next Bank.
                missing_writes |= previous.is_some();
                // Explicit frozen-bank baseline state, version 0; this is never presented
                // as a historical native write. The consumer gets it only as parent state.
                ManifestAccount {
                    pubkey: pubkey.clone(),
                    owner: frozen.owner,
                    lamports: frozen.lamports,
                    executable: frozen.executable,
                    rent_epoch: frozen.rent_epoch,
                    write_slot: id.slot,
                    write_bank_id: id.bank_id,
                    write_version: 0,
                    data_base64: frozen.data_base64,
                    txn_signature_base64: None,
                }
            };
            bytes = bytes
                .checked_add(
                    serde_json::to_vec(&row)
                        .map_err(|_| err("NATIVE_SOURCE_ENCODING"))?
                        .len(),
                )
                .ok_or_else(|| err("NATIVE_SOURCE_BYTE_BUDGET"))?;
            if bytes > self.config.max_bytes {
                return self.poison("NATIVE_SOURCE_BYTE_BUDGET");
            }
            rows.insert(pubkey.clone(), row);
        }
        if missing_writes {
            eprintln!(
                "xone native bank scope export skipped: incomplete account writes at slot {} bank {}",
                id.slot, id.bank_id
            );
        }
        let complete_transition = parent.is_some()
            && !missing_writes
            && (native_transaction_count.is_none() || native_transactions.is_some());
        let cache_bytes = bytes.saturating_add(updates.bytes);
        if cache_bytes > self.config.max_bytes {
            return self.poison("NATIVE_SOURCE_BYTE_BUDGET");
        }
        let frozen = Frozen {
            identity: id,
            rows,
            complete_transition,
            native_transactions,
            writes: updates.rows.into_values().filter(|r| self.scope.contains(&r.pubkey)).collect(),
        };
        let exported = self.export_manifests(&inventory, parent.as_ref(), &frozen);
        // The frozen state has already passed the native account and transaction
        // checks. Keep it as the next Bank's parent even if file delivery failed.
        while !self.banks.is_empty()
            && self
                .banks
                .values()
                .map(|b| {
                    b.rows
                        .values()
                        .map(|r| r.data_base64.len() + 512)
                        .sum::<usize>()
                        .saturating_add(
                            b.writes
                                .iter()
                                .map(|r| r.data_base64.len() + 512)
                                .sum::<usize>(),
                        )
                })
                .sum::<usize>()
                .saturating_add(cache_bytes)
                > self.config.max_bytes
        {
            let old = *self
                .banks
                .keys()
                .next()
                .ok_or_else(|| err("NATIVE_SOURCE_BANK_BUDGET"))?;
            self.banks.remove(&old);
        }
        self.banks.insert(frozen.identity.bank_id, frozen);
        while self.banks.len() > self.config.max_banks {
            let old = *self
                .banks
                .keys()
                .next()
                .ok_or_else(|| err("NATIVE_SOURCE_BANK_BUDGET"))?;
            self.banks.remove(&old);
        }
        exported
    }
    fn export_manifests(
        &self,
        inventory: &SessionInventory,
        parent: Option<&Frozen>,
        frozen: &Frozen,
    ) -> Result<Vec<BankManifest>> {
        let current_parent = parent.filter(|_| frozen.complete_transition);
        // An over-budget admission can already have completed the authorized
        // maintenance pass and returned a fresh directory count.
        let mut remaining = if !inventory.reclaimed_on_admission
            && current_parent.is_some()
            && self.gc_manifests()? > 0
        {
            self.current_manifest_slots()?
        } else {
            self.manifest_slots(inventory.entries)?
        };
        let mut manifests = vec![];
        let mut at_capacity = false;
        let mut transitions = self
            .banks
            .values()
            .filter(|bank| bank.complete_transition)
            .filter_map(|bank| {
                let parent = self.banks.get(&bank.identity.parent_bank_id?)?;
                self.within_skip_budget(parent, bank).then_some((parent, bank))
            })
            .collect::<Vec<_>>();
        if let Some(parent) = current_parent {
            transitions.push((parent, frozen));
        }
        transitions.sort_unstable_by_key(|(_, bank)| (bank.identity.slot, bank.identity.bank_id));
        for request in &inventory.requests {
            // A receiver may need an earlier Bank before it can commit a newer
            // one. Give its oldest eligible transition the first available slot.
            for (parent, bank) in &transitions {
                if request.from_slot.is_some_and(|from| bank.identity.slot < from) {
                    continue;
                }
                match self.publish_scoped_manifest(
                    request,
                    parent,
                    bank,
                    &mut remaining,
                    &mut manifests,
                ) {
                    Ok(blocked) => at_capacity |= blocked,
                    Err(error)
                        if bank.identity.bank_id != frozen.identity.bank_id
                            && error.0 == "NATIVE_SOURCE_BYTE_BUDGET" =>
                    {
                        eprintln!(
                            "xone retained bank manifest exceeds byte budget at slot {}",
                            bank.identity.slot
                        );
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        if at_capacity {
            return Err(err("NATIVE_SOURCE_DIRECTORY_BUDGET"));
        }
        Ok(manifests)
    }
    // Returns whether a missing, otherwise publishable manifest hit the cap.
    fn publish_scoped_manifest(
        &self,
        request: &SessionRequest,
        parent: &Frozen,
        bank: &Frozen,
        remaining: &mut usize,
        published: &mut Vec<BankManifest>,
    ) -> Result<bool> {
        let root = &self.config.manifest_directory;
        let path = root.join(manifest_filename(
            &request.session_id,
            bank.identity.slot,
            bank.identity.bank_id,
        ));
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => return Ok(false),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(err("NATIVE_SOURCE_IO")),
        }
        let Some(manifest) = self.scoped_manifest(request, parent, bank)? else {
            return Ok(false);
        };
        if *remaining <= self.config.max_sessions {
            *remaining = self.current_manifest_slots()?;
        }
        if *remaining == 0 {
            return Ok(true);
        }
        atomic_manifest(
            root,
            &path,
            &manifest,
            self.config.max_bytes,
            self.config.shared_reclamation,
        )?;
        *remaining -= 1;
        published.push(manifest);
        Ok(false)
    }
    fn manifest_slots(&self, entries: usize) -> Result<usize> {
        // Request registrations and renewals run in the receiver process.
        // Keep one spare entry per session for their concurrent control writes.
        Ok(self
            .directory_budget()?
            .saturating_sub(entries)
            .saturating_sub(self.config.max_sessions))
    }
    fn current_manifest_slots(&self) -> Result<usize> {
        let entries = std::fs::read_dir(&self.config.manifest_directory)
            .map_err(|_| err("NATIVE_SOURCE_IO"))?
            .take(self.directory_budget()?)
            .try_fold(0, |count, entry| entry.map(|_| count + 1))
            .map_err(|_| err("NATIVE_SOURCE_IO"))?;
        self.manifest_slots(entries)
    }
    fn within_skip_budget(&self, parent: &Frozen, bank: &Frozen) -> bool {
        bank.identity.slot > parent.identity.slot
            && bank.identity.slot - parent.identity.slot - 1 <= self.config.max_banks as u64
    }
    fn scoped_manifest(&self, request: &SessionRequest, parent: &Frozen, bank: &Frozen) -> Result<Option<BankManifest>> {
        let scope: BTreeSet<_> = request.scope_accounts.iter().collect();
        if !bank.complete_transition
            || request.from_slot.is_some_and(|from| bank.identity.slot < from)
            || scope.is_empty()
            || scope.iter().any(|id| !parent.rows.contains_key(*id) || !bank.rows.contains_key(*id))
        {
            return Ok(None);
        }
        // A skipped range is accepted only from actual parent/child Bank identities.
        if !self.within_skip_budget(parent, bank) {
            return Err(err("NATIVE_SOURCE_SKIP_BUDGET"));
        }
        let native_writes = bank.writes.iter().filter(|row| scope.contains(&row.pubkey)).cloned().collect::<Vec<_>>();
        Ok(Some(BankManifest {
            version: native_manifest_version(bank.native_transactions.as_ref()),
            chain_key: self.config.chain_key.clone(),
            genesis_hash: self.config.genesis_hash.clone(),
            source_id: self.config.source_id.clone(),
            session_id: request.session_id.clone(),
            catalog_identity: request.catalog_identity.clone(),
            parent: ManifestAnchor {
                slot: parent.identity.slot,
                bank_id: parent.identity.bank_id,
                blockhash: parent.identity.blockhash.clone(),
            },
            bank: ManifestAnchor {
                slot: bank.identity.slot,
                bank_id: bank.identity.bank_id,
                blockhash: bank.identity.blockhash.clone(),
            },
            timestamp_ms: bank.identity.timestamp_ms,
            parent_accounts: scope.iter().map(|id| parent.rows[*id].clone()).collect(),
            expected_account_updates: native_writes.len() as u64,
            final_versions: scope.iter().map(|id| {
                let row = &bank.rows[*id];
                Ok(FinalVersion {
                    pubkey: row.pubkey.clone(),
                    write_version: row.write_version,
                    account_sha256: fingerprint(row)?,
                })
            }).collect::<Result<Vec<_>>>()?,
            skipped_slots: (parent.identity.slot + 1..bank.identity.slot).collect(),
            native_writes,
            native_transactions: bank.native_transactions.clone(),
        }))
    }
    fn gc_manifests(&self) -> Result<usize> {
        let Some(endpoint) = &self.config.refs_endpoint else {
            return Ok(0);
        };
        if self.config.shared_reclamation {
            return self.gc_shared_manifests(endpoint);
        }
        let Some(refs) = self.gc_refs(endpoint) else {
            return Ok(0);
        };
        self.reclaim_manifests(
            self.manifest_paths()?.filter(|path| {
                // Shared-reader files need shared authorization even if the
                // exporter has not yet been configured for the shared bridge.
                path.as_ref().map_or(true, |path| {
                    manifest_session(path).and_then(retention::session_stripe).is_none()
                })
            }),
            &refs,
        )
    }

    fn gc_refs(&self, endpoint: &str) -> Option<LiveRefs> {
        match live_refs(
            endpoint,
            self.config.refs_token_file.as_deref(),
            self.config.max_bytes,
        ) {
            Ok(refs)
                if refs.chain_key == self.config.chain_key
                    && refs.gc_permitted
                    && (!self.config.shared_reclamation || refs.shared_reclamation_version == Some(1)) =>
            {
                Some(refs)
            }
            Ok(_) => None,
            Err(error) => {
                eprintln!("xone native bank manifest reclamation deferred: {error}");
                None
            }
        }
    }

    fn gc_shared_manifests(&self, endpoint: &str) -> Result<usize> {
        let mut stripes = BTreeMap::<u8, Vec<PathBuf>>::new();
        for path in self.manifest_paths()? {
            let path = path?;
            if let Some(stripe) = manifest_session(&path).and_then(retention::session_stripe) {
                stripes.entry(stripe).or_default().push(path);
            }
        }
        let mut locks = Vec::new();
        let mut candidates = Vec::new();
        for (stripe, paths) in stripes {
            match retention::try_reclaim_stripe(&self.config.manifest_directory, stripe) {
                Ok(Some(lock)) => {
                    locks.push(lock);
                    candidates.extend(paths);
                }
                Ok(None) => (),
                Err(error) => eprintln!("xone native bank manifest reclamation deferred: {error}"),
            }
        }
        if candidates.is_empty() {
            return Ok(0);
        }
        // Read fresh references once, after excluding new readers on these
        // stripes. Keep their locks through the removal and directory sync.
        let Some(refs) = self.gc_refs(endpoint) else {
            return Ok(0);
        };
        let reclaimed = self.reclaim_manifests(candidates.into_iter().map(Ok), &refs);
        drop(locks);
        reclaimed
    }

    fn manifest_paths(&self) -> Result<impl Iterator<Item = Result<PathBuf>>> {
        let entries = std::fs::read_dir(&self.config.manifest_directory)
            .map_err(|_| err("NATIVE_SOURCE_IO"))?;
        Ok(entries.take(self.directory_budget()?).filter_map(|entry| {
            let entry = match entry {
                Ok(entry) => entry,
                Err(_) => return Some(Err(err("NATIVE_SOURCE_IO"))),
            };
            let path = entry.path();
            manifest_session(&path)?;
            match entry.file_type() {
                Ok(kind) if kind.is_file() => Some(Ok(path)),
                Ok(_) => None,
                Err(_) => Some(Err(err("NATIVE_SOURCE_IO"))),
            }
        }))
    }

    fn reclaim_manifests(
        &self,
        paths: impl IntoIterator<Item = Result<PathBuf>>,
        refs: &LiveRefs,
    ) -> Result<usize> {
        let retained = self
            .banks
            .values()
            .map(|b| b.identity.blockhash.as_str())
            .collect::<BTreeSet<_>>();
        let mut reclaimed = 0;
        for path in paths {
            let path = path?;
            let file = std::fs::File::open(&path).map_err(|_| err("NATIVE_SOURCE_IO"))?;
            if self.config.shared_reclamation && retention::check_inode(&file, &path).is_err() {
                continue;
            }
            let manifest: BankManifest = read_bounded_file(&file, self.config.max_bytes)?;
            if manifest.chain_key == self.config.chain_key
                && manifest.genesis_hash == self.config.genesis_hash
                && manifest.source_id == self.config.source_id
                && path.file_name().is_some_and(|name| name == manifest_filename(
                    &manifest.session_id, manifest.bank.slot, manifest.bank.bank_id,
                ).as_str())
                && manifest.bank.slot <= refs.committed_slot
                && !retained.contains(manifest.bank.blockhash.as_str())
                && !refs
                    .protected_blockhashes
                    .contains(&manifest.bank.blockhash)
            {
                if self.config.shared_reclamation && retention::check_inode(&file, &path).is_err() {
                    continue;
                }
                std::fs::remove_file(path).map_err(|_| err("NATIVE_SOURCE_GC_UNKNOWN"))?;
                reclaimed += 1;
            }
        }
        if reclaimed > 0 {
            std::fs::File::open(&self.config.manifest_directory)
                .and_then(|f| f.sync_all())
                .map_err(|_| err("NATIVE_SOURCE_GC_UNKNOWN"))?;
        }
        Ok(reclaimed)
    }
    fn directory_budget(&self) -> Result<usize> {
        self.config
            .max_sessions
            .checked_mul(8)
            .and_then(|n| {
                self.config
                    .max_banks
                    .checked_mul(self.config.max_sessions)
                    .and_then(|m| n.checked_add(m))
            })
            .ok_or_else(|| err("NATIVE_SOURCE_DIRECTORY_BUDGET"))
    }
    fn owned_request(&self, path: &std::path::Path, r: &SessionRequest) -> bool {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let filename = name == format!("{}.request", r.session_id)
            || (name.starts_with(&format!(".xone-expired-{}-", r.session_id))
                && name.ends_with(".request"));
        filename
            && r.version == 1
            && r.chain_key == self.config.chain_key
            && r.genesis_hash == self.config.genesis_hash
            && r.source_id == self.config.source_id
            && r.catalog_revision > 0
            && r.catalog_identity.len() == 64
            && r.catalog_identity.bytes().all(|c| c.is_ascii_hexdigit())
            && !r.session_id.is_empty()
            && r.session_id
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            && !r.scope_accounts.is_empty()
            && r.scope_accounts.len() <= self.config.max_updates
            && r.scope_accounts.iter().all(|id| key(id).is_ok())
    }
    fn restore_request(&self, staged: &std::path::Path, original: &std::path::Path) -> Result<()> {
        // create-only restoration cannot overwrite a receiver renewal. Ambiguous
        // staging remains retained rather than deleting any possibly live bytes.
        std::fs::hard_link(staged, original).map_err(|_| err("NATIVE_SOURCE_GC_UNKNOWN"))?;
        std::fs::remove_file(staged).map_err(|_| err("NATIVE_SOURCE_GC_UNKNOWN"))
    }
    fn clean_expired_requests(&self, now: u64) -> Result<()> {
        let directory = &self.config.manifest_directory;
        std::fs::create_dir_all(directory).map_err(|_| err("NATIVE_SOURCE_IO"))?;
        let entries = std::fs::read_dir(directory).map_err(|_| err("NATIVE_SOURCE_IO"))?;
        self.clean_expired_request_entries(entries, now)
    }
    fn clean_expired_request_entries(
        &self,
        entries: impl Iterator<Item = std::io::Result<std::fs::DirEntry>>,
        now: u64,
    ) -> Result<()> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let directory = &self.config.manifest_directory;
        let mut changed = false;
        for entry in entries.take(self.directory_budget()?) {
            let path = entry.map_err(|_| err("NATIVE_SOURCE_IO"))?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("request") {
                continue;
            }
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(error) if request_entry_disappeared(&path, &error) => continue,
                Err(_) => return Err(err("NATIVE_SOURCE_IO")),
            };
            if !metadata.file_type().is_file() {
                continue;
            }
            let Ok(r) =
                read_bounded::<SessionRequest>(&path, self.config.max_bytes.min(4 * 1024 * 1024))
            else {
                continue;
            };
            if !self.owned_request(&path, &r) {
                continue;
            }
            let staged = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".xone-expired-"));
            if staged {
                if r.expires_ms <= now {
                    std::fs::remove_file(&path).map_err(|_| err("NATIVE_SOURCE_GC_UNKNOWN"))?;
                } else {
                    self.restore_request(
                        &path,
                        &directory.join(format!("{}.request", r.session_id)),
                    )?;
                }
                changed = true;
                continue;
            }
            if r.expires_ms > now {
                continue;
            }
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |t| t.as_nanos());
            let staged = directory.join(format!(
                ".xone-expired-{}-{}-{nonce}-{}.request",
                r.session_id,
                std::process::id(),
                NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            // Claim the unique destination, then move the actual directory entry.
            let stage = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&staged)
                .map_err(|_| err("NATIVE_SOURCE_GC_UNKNOWN"))?;
            drop(stage);
            if let Err(e) = std::fs::rename(&path, &staged) {
                std::fs::remove_file(&staged).map_err(|_| err("NATIVE_SOURCE_GC_UNKNOWN"))?;
                if e.kind() == std::io::ErrorKind::NotFound {
                    continue;
                }
                return Err(err("NATIVE_SOURCE_GC_UNKNOWN"));
            }
            // A renewal can replace the path between initial read and rename.
            // Re-read the moved inode; never unlink a renewed/unknown request.
            let moved =
                read_bounded::<SessionRequest>(&staged, self.config.max_bytes.min(4 * 1024 * 1024));
            match moved {
                Ok(ref moved) if self.owned_request(&staged, moved) && moved.expires_ms <= now => {
                    std::fs::remove_file(&staged).map_err(|_| err("NATIVE_SOURCE_GC_UNKNOWN"))?;
                }
                _ => {
                    self.restore_request(&staged, &path)?;
                }
            }
            changed = true;
        }
        if changed {
            std::fs::File::open(directory)
                .and_then(|f| f.sync_all())
                .map_err(|_| err("NATIVE_SOURCE_GC_UNKNOWN"))?;
        }
        Ok(())
    }
    fn sessions(&self, now: u64) -> Result<SessionInventory> {
        std::fs::create_dir_all(&self.config.manifest_directory)
            .map_err(|_| err("NATIVE_SOURCE_IO"))?;
        let entries = || {
            std::fs::read_dir(&self.config.manifest_directory).map_err(|_| err("NATIVE_SOURCE_IO"))
        };
        match self.sessions_from_entries(entries()?, now) {
            Err(error) if error.0 == "NATIVE_SOURCE_DIRECTORY_BUDGET" => {
                if self.gc_manifests()? == 0 {
                    return Err(error);
                }
                let mut inventory = self.sessions_from_entries(entries()?, now)?;
                inventory.reclaimed_on_admission = true;
                Ok(inventory)
            }
            result => result,
        }
    }
    fn sessions_from_entries(
        &self,
        entries: impl Iterator<Item = std::io::Result<std::fs::DirEntry>>,
        now: u64,
    ) -> Result<SessionInventory> {
        let mut requests = vec![];
        let mut scout: Option<SessionRequest> = None;
        let mut examined = 0;
        let limit = self.directory_budget()?;
        for row in entries {
            let path = row.map_err(|_| err("NATIVE_SOURCE_IO"))?.path();
            examined += 1;
            if examined > limit {
                return Err(err("NATIVE_SOURCE_DIRECTORY_BUDGET"));
            }
            if path.extension().and_then(|s| s.to_str()) != Some("request") {
                continue;
            }
            let scouting = path.file_name().and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("scout-"));
            if scouting {
                // Discovery can use a spare session. A rejected, stale or
                // concurrently removed request must not interrupt the owner.
                if let Ok(candidate) = read_bounded(&path, self.config.max_bytes.min(4 * 1024 * 1024)) {
                    if self.owned_request(&path, &candidate)
                        && candidate.expires_ms > now
                        && candidate.catalog_revision == self.catalog.revision
                        && scout.as_ref().is_none_or(|prior| candidate.session_id < prior.session_id)
                    {
                        scout = Some(candidate);
                    }
                }
                continue;
            }
            let file = match std::fs::File::open(&path) {
                Ok(file) => file,
                Err(error) if request_entry_disappeared(&path, &error) => continue,
                Err(_) => return Err(err("NATIVE_SOURCE_IO")),
            };
            let r: SessionRequest = read_bounded_file(file, self.config.max_bytes.min(4 * 1024 * 1024))?;
            if r.expires_ms <= now {
                continue;
            }
            if r.version != 1
                || r.chain_key != self.config.chain_key
                || r.genesis_hash != self.config.genesis_hash
                || r.source_id != self.config.source_id
                || r.catalog_revision != self.catalog.revision
                || r.catalog_identity.len() != 64
                || !r
                    .session_id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            {
                return Err(err("NATIVE_SOURCE_REQUEST"));
            }
            if requests.len() >= self.config.max_sessions {
                return Err(err("NATIVE_SOURCE_SESSION_BUDGET"));
            }
            requests.push(r);
        }
        if let Some(scout) = scout.filter(|_| requests.len() < self.config.max_sessions) {
            let all_keys = requests.iter().chain(std::iter::once(&scout))
                .flat_map(|request| &request.scope_accounts).collect::<BTreeSet<_>>();
            if all_keys.len() <= self.config.max_updates {
                requests.push(scout);
            }
        }
        Ok(SessionInventory {
            requests,
            entries: examined,
            reclaimed_on_admission: false,
        })
    }
}
fn same_state(a: &ManifestAccount, b: &FrozenAccount) -> bool {
    if a.pubkey != b.pubkey {
        return false;
    }
    // The frozen lookup hides drained accounts. Preserve the original
    // notifier payload and version when it proves the same absence.
    if b.lamports == 0 {
        return a.lamports == 0;
    }
    a.owner == b.owner
        && a.lamports == b.lamports
        && a.executable == b.executable
        && a.rent_epoch == b.rent_epoch
        && a.data_base64 == b.data_base64
}
fn manifest_filename(session_id: &str, slot: u64, bank_id: u64) -> String {
    format!("{session_id}-{slot}-{bank_id}.json")
}
fn manifest_session(path: &Path) -> Option<&str> {
    if path.extension()?.to_str()? != "json" {
        return None;
    }
    let mut parts = path.file_stem()?.to_str()?.rsplitn(3, '-');
    parts.next()?.parse::<u64>().ok()?;
    parts.next()?.parse::<u64>().ok()?;
    let session = parts.next()?;
    (!session.is_empty() && session.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        .then_some(session)
}
fn atomic_manifest(root: &Path, path: &Path, m: &BankManifest, max: usize, shared: bool) -> Result<()> {
    let bytes = serde_json::to_vec(m).map_err(|_| err("NATIVE_SOURCE_ENCODING"))?;
    if bytes.len() > max {
        return Err(err("NATIVE_SOURCE_BYTE_BUDGET"));
    }
    let (tmp, mut file) = if shared {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| err("NATIVE_SOURCE_IO"))?
            .as_nanos();
        let tmp = path.with_extension(format!("{:x}-{nonce:x}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&tmp).map_err(|_| err("NATIVE_SOURCE_IO"))?;
        (tmp, file)
    } else {
        let tmp = path.with_extension("tmp");
        let file = std::fs::File::create(&tmp).map_err(|_| err("NATIVE_SOURCE_IO"))?;
        (tmp, file)
    };
    let result = (|| {
        file.write_all(&bytes).map_err(|_| err("NATIVE_SOURCE_IO"))?;
        if shared {
            share_exchange_file(&file)?;
        }
        file.sync_all().map_err(|_| err("NATIVE_SOURCE_IO"))?;
        std::fs::rename(&tmp, path).map_err(|_| err("NATIVE_SOURCE_IO"))?;
        std::fs::File::open(root)
            .and_then(|f| f.sync_all())
            .map_err(|_| err("NATIVE_SOURCE_IO"))
    })();
    if shared && result.is_err() {
        // The exclusive open only gives this publisher authority over its own temporary file.
        let _ = std::fs::remove_file(&tmp);
    }
    result
}
static OBSERVER: OnceLock<Mutex<Option<Observer>>> = OnceLock::new();
fn global() -> &'static Mutex<Option<Observer>> {
    OBSERVER.get_or_init(|| Mutex::new(None))
}
pub fn install(config: SourceConfig, genesis: &str) -> Result<()> {
    let mut observer = Observer::new(config)?;
    observer.genesis(genesis)?;
    *global().lock().map_err(|_| err("NATIVE_SOURCE_LOCK"))? = Some(observer);
    Ok(())
}
pub fn initialize(genesis: &str) {
    if let Some(path) = std::env::var_os("XONE_BANK_SOURCE_CONFIG") {
        let result = read_bounded::<SourceConfig>(&PathBuf::from(path), 4 * 1024 * 1024)
            .and_then(|c| install(c, genesis));
        if result.is_err() {
            eprintln!("xone native bank source initialization failed");
        }
    }
}
pub fn configured_keys() -> Vec<String> {
    global()
        .lock()
        .ok()
        .and_then(|mut g| g.as_mut().map(Observer::keys))
        .unwrap_or_default()
}
pub fn native_observer_enabled() -> bool {
    OBSERVER
        .get()
        .is_some_and(|observer| observer.lock().is_ok_and(|value| value.is_some()))
}
pub struct AccountNotification<'a> {
    pub slot: u64,
    pub bank_id: u64,
    pub pubkey: &'a [u8],
    pub owner: &'a [u8],
    pub lamports: u64,
    pub executable: bool,
    pub rent_epoch: u64,
    pub write_version: u64,
    pub data: &'a [u8],
    pub signature: Option<&'a [u8]>,
}
pub fn observe_account(n: AccountNotification<'_>) {
    if let Ok(mut g) = global().lock() {
        if let Some(observer) = g.as_mut() {
            observer.notifier_live = true;
            let Ok(pubkey_bytes) = <&[u8; 32]>::try_from(n.pubkey) else {
                return;
            };
            if !observer.scope_bytes.contains(pubkey_bytes) {
                return;
            }
            let pubkey = bs58::encode(n.pubkey).into_string();
            if n.data.len() > observer.config.max_bytes {
                let _ = observer.poison::<()>("NATIVE_SOURCE_BYTE_BUDGET");
                return;
            }
            let _ = observer.observe(ManifestAccount {
                pubkey,
                owner: bs58::encode(n.owner).into_string(),
                lamports: n.lamports,
                executable: n.executable,
                rent_epoch: n.rent_epoch,
                write_slot: n.slot,
                write_bank_id: n.bank_id,
                write_version: n.write_version,
                data_base64: STANDARD.encode(n.data),
                txn_signature_base64: n.signature.map(|v| STANDARD.encode(v)),
            });
        }
    }
}

/// Release pending observations when the real native Bank is destroyed.
/// Unknown/repeated IDs are harmless; immutable frozen evidence remains retained.
pub fn drop_bank(bank_id: u64) {
    if let Ok(mut g) = global().lock() {
        if let Some(observer) = g.as_mut() {
            observer.drop_bank(bank_id);
        }
    }
}

/// Record the native committed-status batch before it reaches the asynchronous
/// status service or any Yellowstone subscription. Indices are assigned by
/// the leader's recorded entry order or original ledger replay.
pub fn observe_committed_transactions<'a>(
    slot: u64,
    bank_id: u64,
    transactions: impl IntoIterator<Item = (usize, &'a [u8])>,
) {
    if let Ok(mut g) = global().lock() {
        if let Some(observer) = g.as_mut() {
            let _ = observer.observe_transactions(slot, bank_id, transactions);
        }
    }
}

/// Bind the receipt fields available before publishing the native status batch.
pub fn observe_committed_receipts<'a>(
    slot: u64,
    bank_id: u64,
    receipts: impl IntoIterator<Item = (usize, &'a [u8], [u8; 32])>,
) {
    if let Ok(mut g) = global().lock() {
        if let Some(observer) = g.as_mut() {
            let _ = observer.observe_transaction_receipts(slot, bank_id, receipts);
        }
    }
}

/// Record the full receipt projection before the status batch is published.
pub fn observe_committed_receipt_details<'a>(
    slot: u64,
    bank_id: u64,
    receipts: impl IntoIterator<Item = (usize, &'a [u8], [u8; 32], [u8; 32])>,
) {
    if let Ok(mut g) = global().lock() {
        if let Some(observer) = g.as_mut() {
            let _ = observer.observe_transaction_receipt_details(slot, bank_id, receipts);
        }
    }
}

pub fn frozen_bank(
    identity: NativeIdentity,
    executed_transaction_count: u64,
    read: impl Fn(&str) -> Result<FrozenAccount>,
) {
    if let Ok(mut g) = global().lock() {
        if let Some(observer) = g.as_mut() {
            if let Err(error) =
                observer.frozen_with_receipts(identity, executed_transaction_count, read)
            {
                eprintln!("xone native bank scope export refused: {error}");
            }
        }
    }
}

pub fn frozen_bank_with_receipt_details(
    identity: NativeIdentity,
    executed_transaction_count: u64,
    read: impl Fn(&str) -> Result<FrozenAccount>,
) {
    if let Ok(mut g) = global().lock() {
        if let Some(observer) = g.as_mut() {
            if let Err(error) = observer.frozen_with_receipt_details(identity, executed_transaction_count, read) {
                eprintln!("xone native bank scope export refused: {error}");
            }
        }
    }
}

#[derive(Deserialize)]
struct LiveRefs {
    chain_key: String,
    protected_blockhashes: BTreeSet<String>,
    gc_permitted: bool,
    #[serde(default)]
    committed_slot: u64,
    #[serde(default)]
    shared_reclamation_version: Option<u32>,
}
fn live_refs(endpoint: &str, token: Option<&std::path::Path>, max: usize) -> Result<LiveRefs> {
    use std::io::Read;
    use std::time::{Duration, Instant};
    let raw = endpoint
        .strip_prefix("http://127.0.0.1:")
        .ok_or_else(|| err("NATIVE_SOURCE_REFS_ENDPOINT"))?;
    let (port, path) = raw
        .split_once('/')
        .ok_or_else(|| err("NATIVE_SOURCE_REFS_ENDPOINT"))?;
    if path.bytes().any(|b| b.is_ascii_control()) {
        return Err(err("NATIVE_SOURCE_REFS_ENDPOINT"));
    }
    let port = port
        .parse::<u16>()
        .map_err(|_| err("NATIVE_SOURCE_REFS_ENDPOINT"))?;
    let deadline = Instant::now() + Duration::from_millis(100);
    let remaining = || {
        let time = deadline.saturating_duration_since(Instant::now());
        if time.is_zero() {
            return Err(err("NATIVE_SOURCE_REFS_UNAVAILABLE"));
        }
        // Socket timeouts can truncate a submillisecond interval to zero.
        // Round up here and check the exact deadline again after the last read.
        Ok(Duration::from_millis(
            time.as_secs() * 1000 + u64::from(time.subsec_nanos().div_ceil(1_000_000)),
        ))
    };
    let auth = if let Some(path) = token {
        // Local filesystem waits cannot be interrupted by a socket timeout.
        // Read only a regular, size-bounded token before opening the socket.
        if !std::fs::metadata(path)
            .map_err(|_| err("NATIVE_SOURCE_REFS_TOKEN"))?
            .is_file()
        {
            return Err(err("NATIVE_SOURCE_REFS_TOKEN"));
        }
        let mut bytes = String::new();
        std::fs::File::open(path)
            .map_err(|_| err("NATIVE_SOURCE_REFS_TOKEN"))?
            .take(4097)
            .read_to_string(&mut bytes)
            .map_err(|_| err("NATIVE_SOURCE_REFS_TOKEN"))?;
        let bytes = bytes.trim();
        if bytes.len() > 4096 || bytes.bytes().any(|b| b.is_ascii_control()) {
            return Err(err("NATIVE_SOURCE_REFS_TOKEN"));
        }
        format!("Authorization: Bearer {bytes}\r\n")
    } else {
        String::new()
    };
    let request = format!(
        "GET /{path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}Connection: close\r\n\r\n"
    );
    let response_limit = max
        .checked_add(16_385)
        .ok_or_else(|| err("NATIVE_SOURCE_REFS_BUDGET"))?;
    let mut socket = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        remaining()?,
    )
    .map_err(|_| err("NATIVE_SOURCE_REFS_UNAVAILABLE"))?;
    let mut unsent = request.as_bytes();
    while !unsent.is_empty() {
        socket
            .set_write_timeout(Some(remaining()?))
            .map_err(|_| err("NATIVE_SOURCE_REFS_UNAVAILABLE"))?;
        match socket.write(unsent) {
            Ok(n) if n > 0 => unsent = &unsent[n..],
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            _ => return Err(err("NATIVE_SOURCE_REFS_UNAVAILABLE")),
        }
    }
    let mut raw = Vec::new();
    let mut chunk = [0; 8192];
    while raw.len() < response_limit {
        socket
            .set_read_timeout(Some(remaining()?))
            .map_err(|_| err("NATIVE_SOURCE_REFS_UNAVAILABLE"))?;
        let available = chunk.len().min(response_limit - raw.len());
        match socket.read(&mut chunk[..available]) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&chunk[..n]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(err("NATIVE_SOURCE_REFS_UNAVAILABLE")),
        }
    }
    remaining()?;
    if raw.len() == response_limit {
        return Err(err("NATIVE_SOURCE_REFS_BUDGET"));
    }
    let split = raw
        .windows(4)
        .position(|b| b == b"\r\n\r\n")
        .ok_or_else(|| err("NATIVE_SOURCE_REFS_HTTP"))?;
    if !raw.starts_with(b"HTTP/1.1 200 ") || split > 16384 {
        return Err(err("NATIVE_SOURCE_REFS_HTTP"));
    }
    let refs = serde_json::from_slice(&raw[split + 4..])
        .map_err(|_| err("NATIVE_SOURCE_REFS_SCHEMA"))?;
    remaining()?;
    Ok(refs)
}
