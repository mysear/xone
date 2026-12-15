//! Whole-segment retention for owner-committed captures and raw-only segments.
//! The sole writer is closed before rename.
use crate::bank_manifest::BankManifest;
use crate::owner_scope::{CommittedWal, NativeManifestRef};
use crate::stream::{BankId, CapturedFrame, FrameWal, FrameWalLimits, SourceSession, WalCursor};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::{Path, PathBuf},
};
use xone_domain::{err, Result};
#[path = "wal_scope_parents.rs"]
mod scope_parents;
pub(crate) use scope_parents::{persist_scope_parent, prune_scope_parents, read_scope_parent};
const MAX_OWNER_MANIFEST_BYTES: u64 = 4 * 1024 * 1024;
const FRAME_ONLY_MANIFEST: &str = "FRAME_ONLY_SEGMENT.json";
const FRAME_ONLY_TEMP: &str = "FRAME_ONLY_SEGMENT.tmp";
const CAPTURED_MANIFESTS: &str = "CAPTURED_MANIFESTS";
const NATIVE_MANIFEST_TEMP: &str = "manifest.tmp";

pub(crate) fn configured_wal_path(config: &xone_config::ConfigSnapshot, chain: &str) -> PathBuf {
    config
        .resolve(&config.config.state.path)
        .join("yellowstone")
        .join(chain.replace(':', "-"))
}

pub(crate) fn catalog_bytes(active: &Path) -> Result<u64> {
    let catalogs = active.join("NATIVE_CATALOGS");
    let bytes = if catalogs.try_exists().map_err(|_| err("WAL_SEGMENT_READ"))? {
        size(&catalogs)?
    } else {
        0
    };
    bytes.checked_add(scope_parents::retained_bytes(active)?)
        .ok_or_else(|| err("WAL_SEGMENT_BYTE_LIMIT"))
}

pub(crate) fn rotation_needed(
    config: &xone_config::YellowstoneConfig,
    records: u64,
    native_refs: &[crate::owner_scope::NativeManifestRef],
    wal_bytes: u64,
    catalog_bytes: u64,
) -> Result<bool> {
    if records >= config.max_wal_records as u64 || native_refs.len() >= config.max_stream_slots {
        return Ok(true);
    }
    let archive_limit = config
        .archive_retention
        .as_ref()
        .map_or(config.max_wal_bytes as u64, |retention| retention.max_bytes);
    let bytes = native_refs.iter().fold(
        wal_bytes.saturating_add(catalog_bytes).saturating_add(65536),
        |total, reference| total.saturating_add(reference.bytes),
    );
    if bytes >= archive_limit.min(config.max_wal_bytes as u64) / 2 {
        return Ok(true);
    }
    // Leave space for the owner receipt and session inventory, which are
    // written after the native reference list has been finalized.
    let index = serde_json::to_vec(native_refs).map_err(|_| err("WAL_SEGMENT_ENCODING"))?;
    Ok(index.len() as u64 >= archive_limit.min(MAX_OWNER_MANIFEST_BYTES) / 2)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Manifest {
    pub version: u32,
    pub commit: serde_json::Value,
    pub sessions: BTreeSet<String>,
    pub bytes: u64,
    pub checksum: String,
    #[serde(default)]
    pub native_refs: Vec<crate::owner_scope::NativeManifestRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uncommitted_end: Option<crate::stream::WalCursor>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrameOnlyManifest {
    pub version: u32,
    pub chain: String,
    pub sessions: BTreeSet<String>,
    pub last_cursor: WalCursor,
    pub last_frame_generation: u64,
    pub wal_bytes: usize,
    pub checksum: String,
}

pub(crate) fn is_frame_only(path: &Path) -> Result<bool> {
    path.join(FRAME_ONLY_MANIFEST)
        .try_exists()
        .map_err(|_| err("WAL_SEGMENT_READ"))
}

pub(crate) fn frame_only_rotation_pending(path: &Path) -> Result<bool> {
    Ok(is_frame_only(path)?
        || path
            .join(FRAME_ONLY_TEMP)
            .try_exists()
            .map_err(|_| err("WAL_SEGMENT_READ"))?)
}

fn read_frame_only_manifest(path: &Path, max_bytes: u64) -> Result<FrameOnlyManifest> {
    let mut manifest: FrameOnlyManifest = crate::bank_manifest::read_bounded(
        &path.join(FRAME_ONLY_MANIFEST),
        usize::try_from(max_bytes.min(MAX_OWNER_MANIFEST_BYTES))
            .map_err(|_| err("WAL_SEGMENT_BYTE_LIMIT"))?,
    )?;
    let checksum = std::mem::take(&mut manifest.checksum);
    if xone_domain::hash(&manifest)? != checksum {
        return Err(err("WAL_SEGMENT_CHECKSUM"));
    }
    manifest.checksum = checksum;
    if manifest.version != 1 || manifest.last_cursor.sequence == 0 || manifest.sessions.is_empty() {
        return Err(err("WAL_SEGMENT_SCHEMA"));
    }
    Ok(manifest)
}

fn inspect_frame_only_wal(
    path: &Path,
    chain: &str,
    limits: FrameWalLimits,
) -> Result<FrameOnlyManifest> {
    let wal = FrameWal::open_sealed(path, chain, limits)?;
    if wal.is_empty() || wal.recovery_cursor() != WalCursor::start() {
        return Err(err("WAL_FRAME_ONLY_UNCOMMITTED_REQUIRED"));
    }
    let mut sessions = ArchiveSessions::default();
    let mut last = None;
    wal.replay_from(&WalCursor::start(), |record| {
        sessions.observe(&record)?;
        last = Some((record.cursor, record.wal_generation));
        Ok(())
    })?;
    let (last_cursor, last_frame_generation) =
        last.ok_or_else(|| err("WAL_FRAME_ONLY_UNCOMMITTED_REQUIRED"))?;
    let mut manifest = FrameOnlyManifest {
        version: 1,
        chain: chain.to_owned(),
        sessions: sessions.sources.into_keys().collect(),
        last_cursor,
        last_frame_generation,
        wal_bytes: wal.retained_bytes(),
        checksum: String::new(),
    };
    manifest.checksum = xone_domain::hash(&manifest)?;
    Ok(manifest)
}

pub(crate) fn verify_frame_only_archive(
    path: &Path,
    chain: &str,
    limits: FrameWalLimits,
    max_bytes: u64,
    expected_checksum: &str,
) -> Result<FrameOnlyManifest> {
    if !std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_dir())
        || path.join("OWNER_SEGMENT.json").exists()
        || path.join("NATIVE_MANIFESTS").exists()
    {
        return Err(err("WAL_SEGMENT_LAYOUT"));
    }
    if size(path)? > max_bytes {
        return Err(err("WAL_SEGMENT_BYTE_LIMIT"));
    }
    let expected = read_frame_only_manifest(path, max_bytes)?;
    if expected.checksum != expected_checksum {
        return Err(err("WAL_SEGMENT_EXPECTED_CHECKSUM"));
    }
    let observed = inspect_frame_only_wal(path, chain, limits)?;
    if observed != expected {
        return Err(err("WAL_FRAME_ONLY_MANIFEST_BINDING"));
    }
    Ok(observed)
}

pub(crate) struct ArchiveRetention<'a> {
    pub protected_sessions: &'a BTreeSet<String>,
    pub pending_segments: &'a BTreeSet<String>,
    pub max_segments: usize,
    pub max_bytes: u64,
}

pub(crate) fn rotate_frame_only(
    active: &Path,
    chain: &str,
    limits: FrameWalLimits,
    retention: ArchiveRetention<'_>,
) -> Result<usize> {
    if active.join("OWNER_SEGMENT.json").exists() || active.join("NATIVE_MANIFESTS").exists() {
        return Err(err("WAL_FRAME_ONLY_UNCOMMITTED_REQUIRED"));
    }
    let manifest = inspect_frame_only_wal(active, chain, limits)?;
    if !manifest.sessions.is_disjoint(retention.protected_sessions) {
        return Err(err("WAL_SEGMENT_REFERENCES_PROTECTED"));
    }
    if is_frame_only(active)? && read_frame_only_manifest(active, retention.max_bytes)? != manifest {
        return Err(err("WAL_FRAME_ONLY_MANIFEST_BINDING"));
    }
    prune_captured_manifests(active, &[])?;
    prune_scope_parents(active, &[])?;
    write_segment_manifest(active, FRAME_ONLY_MANIFEST, FRAME_ONLY_TEMP, &manifest, retention.max_bytes)?;
    archive_sealed_segment(active, &format!("frames-{}", manifest.checksum), retention)
}
pub(crate) fn size(path: &Path) -> Result<u64> {
    let mut total = 0u64;
    let mut entries = 0usize;
    for item in std::fs::read_dir(path).map_err(|_| err("WAL_SEGMENT_READ"))? {
        let item = item.map_err(|_| err("WAL_SEGMENT_READ"))?;
        let kind = item.file_type().map_err(|_| err("WAL_SEGMENT_READ"))?;
        if kind.is_file() {
            total = total
                .checked_add(item.metadata().map_err(|_| err("WAL_SEGMENT_READ"))?.len())
                .ok_or_else(|| err("WAL_SEGMENT_BYTE_LIMIT"))?;
            entries += 1;
        } else if kind.is_dir()
            && (item.file_name() == "NATIVE_MANIFESTS" || item.file_name() == "NATIVE_CATALOGS"
                || item.file_name() == scope_parents::DIRECTORY)
        {
            for native in std::fs::read_dir(item.path()).map_err(|_| err("WAL_SEGMENT_READ"))? {
                let native = native.map_err(|_| err("WAL_SEGMENT_READ"))?;
                if !native
                    .file_type()
                    .map_err(|_| err("WAL_SEGMENT_READ"))?
                    .is_file()
                {
                    return Err(err("WAL_SEGMENT_LAYOUT"));
                }
                total = total
                    .checked_add(
                        native
                            .metadata()
                            .map_err(|_| err("WAL_SEGMENT_READ"))?
                            .len(),
                    )
                    .ok_or_else(|| err("WAL_SEGMENT_BYTE_LIMIT"))?;
                entries += 1;
                if entries > 10000 {
                    return Err(err("WAL_SEGMENT_FILE_LIMIT"));
                }
            }
        } else {
            return Err(err("WAL_SEGMENT_LAYOUT"));
        }
        if entries > 10000 {
            return Err(err("WAL_SEGMENT_FILE_LIMIT"));
        }
    }
    Ok(total)
}
pub(crate) fn read_manifest(path: &Path, max_bytes: u64) -> Result<Manifest> {
    let mut manifest: Manifest = crate::bank_manifest::read_bounded(
        &path.join("OWNER_SEGMENT.json"),
        usize::try_from(max_bytes.min(MAX_OWNER_MANIFEST_BYTES))
            .map_err(|_| err("WAL_SEGMENT_BYTE_LIMIT"))?,
    )?;
    let checksum = std::mem::take(&mut manifest.checksum);
    if xone_domain::hash(&manifest)? != checksum {
        return Err(err("WAL_SEGMENT_CHECKSUM"));
    }
    manifest.checksum = checksum;
    if manifest.version != 1 {
        return Err(err("WAL_SEGMENT_SCHEMA"));
    }
    Ok(manifest)
}

pub(crate) fn owner_segment_name(proof: &CommittedWal) -> String {
    format!("{}-{}", proof.session_id, proof.cursor.sequence)
}

pub(crate) fn recover_rotated_refs(
    active: &Path,
    proof: &CommittedWal,
    refs: &[NativeManifestRef],
    limits: FrameWalLimits,
    max_bytes: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    let root = active.with_extension("archives");
    let destination = root.join(owner_segment_name(proof));
    match std::fs::symlink_metadata(&destination) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(err("WAL_SEGMENT_COMMITTED_ARCHIVE_MISSING"));
        }
        _ => return Err(err("WAL_SEGMENT_LAYOUT")),
    }
    if size(&destination)? > max_bytes {
        return Err(err("WAL_SEGMENT_BYTE_LIMIT"));
    }
    let manifest = read_manifest(&destination, max_bytes)?;
    if manifest.commit != serde_json::to_value(proof).map_err(|_| err("WAL_SEGMENT_ENCODING"))? {
        return Err(err("WAL_SEGMENT_OWNER_BINDING"));
    }
    if manifest.native_refs != refs {
        return Err(err("WAL_NATIVE_MANIFEST_INVENTORY"));
    }
    let inventory = inspect_owner_wal(&destination, proof, limits, cancelled)?;
    if inventory.uncommitted_end != manifest.uncommitted_end {
        return Err(err("WAL_SEGMENT_UNCOMMITTED_TAIL"));
    }
    if !inventory.sessions.keys().eq(manifest.sessions.iter()) {
        return Err(err("WAL_SEGMENT_SESSION_INVENTORY"));
    }
    let native_archive = destination.join("NATIVE_MANIFESTS");
    check_native_inventory(&native_archive, refs)?;
    verify_scope_parents(&destination, refs, max_bytes, cancelled)?;
    let max_read_bytes = usize::try_from(max_bytes).map_err(|_| err("WAL_SEGMENT_BYTE_LIMIT"))?;
    let mut checked_catalogs = BTreeSet::new();
    for reference in refs {
        if cancelled() {
            return Err(err("STREAM_WAL_VERIFY_CANCELLED"));
        }
        let manifest = read_bound_manifest(
            &native_archive.join(&reference.filename), proof, &inventory.sessions, reference, max_read_bytes,
        )?;
        verify_manifest_catalog(&destination, reference, &manifest, max_read_bytes, &mut checked_catalogs)?;
    }
    sync_archive_handoff(active)
}

pub(crate) fn sync_archive_handoff(active: &Path) -> Result<()> {
    // A previous process may have crashed after rename and before directory fsync.
    let root = active.with_extension("archives");
    if !root.try_exists().map_err(|_| err("WAL_SEGMENT_READ"))? {
        return Ok(());
    }
    for directory in [Some(root.as_path()), active.parent()].into_iter().flatten() {
        std::fs::File::open(directory)
            .and_then(|file| file.sync_all())
            .map_err(|_| err("WAL_SEGMENT_RENAME_UNKNOWN"))?;
    }
    Ok(())
}

pub(crate) fn persist_catalog(
    active: &Path,
    catalog: &crate::bank_manifest::AdmittedCatalog,
    identity: &str,
) -> Result<u64> {
    let directory = active.join("NATIVE_CATALOGS");
    std::fs::create_dir_all(&directory).map_err(|_| err("WAL_NATIVE_CATALOG_WRITE"))?;
    let data = serde_json::to_vec(catalog).map_err(|_| err("WAL_NATIVE_CATALOG_ENCODING"))?;
    let destination = directory.join(format!("{identity}.json"));
    if destination.try_exists().map_err(|_| err("WAL_SEGMENT_READ"))? {
        let saved: crate::bank_manifest::AdmittedCatalog =
            crate::bank_manifest::read_bounded(&destination, data.len())?;
        if saved.identity()? != identity {
            return Err(err("WAL_NATIVE_CATALOG_DIGEST"));
        }
    } else {
        let temp = directory.join("catalog.tmp");
        let mut file = std::fs::File::create(&temp).map_err(|_| err("WAL_NATIVE_CATALOG_WRITE"))?;
        file.write_all(&data)
            .and_then(|_| file.sync_all())
            .map_err(|_| err("WAL_NATIVE_CATALOG_WRITE"))?;
        std::fs::rename(&temp, destination).map_err(|_| err("WAL_NATIVE_CATALOG_WRITE"))?;
    }
    std::fs::File::open(&directory)
        .and_then(|file| file.sync_all())
        .and_then(|()| std::fs::File::open(active)?.sync_all())
        .map_err(|_| err("WAL_NATIVE_CATALOG_WRITE"))?;
    catalog_bytes(active)
}

pub(crate) fn verify_scope_parents(
    root: &Path,
    refs: &[NativeManifestRef],
    max_bytes: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    scope_parents::verify_retained(root, refs, max_bytes, cancelled)
}

pub(crate) fn check_scope_parent_inventory(root: &Path, refs: &[NativeManifestRef]) -> Result<()> {
    scope_parents::check_inventory(root, refs).map(|_| ())
}

pub(crate) fn manifest_filename_key(filename: &str) -> Option<(&str, BankId)> {
    if Path::new(filename).file_name()?.to_str()? != filename {
        return None;
    }
    let (prefix, bank_id) = filename.strip_suffix(".json")?.rsplit_once('-')?;
    let (session, slot) = prefix.rsplit_once('-')?;
    let bank = BankId {
        slot: slot.parse().ok()?,
        bank_id: bank_id.parse().ok()?,
    };
    (!session.is_empty() && filename == format!("{session}-{}-{}.json", bank.slot, bank.bank_id))
        .then_some((session, bank))
}

// A single writer owns the active WAL until it closes for rotation. Once the
// CAPTURED_MANIFESTS entry is durable, new files only change the child directory.
// Retaining both open handles prevents inode reuse after removal.
pub(crate) struct CapturedDirectories {
    active: std::fs::File,
    captured: std::fs::File,
}

impl CapturedDirectories {
    #[cfg(unix)]
    fn matches(&self, active: &Path, directory: &Path) -> Result<bool> {
        use std::os::unix::fs::MetadataExt;
        for (path, handle) in [(active, &self.active), (directory, &self.captured)] {
            let entry = std::fs::symlink_metadata(path).map_err(|_| err("WAL_SEGMENT_READ"))?;
            if !entry.is_dir() {
                return Err(err("WAL_SEGMENT_LAYOUT"));
            }
            let pinned = handle.metadata().map_err(|_| err("WAL_SEGMENT_READ"))?;
            if pinned.dev() != entry.dev() || pinned.ino() != entry.ino() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn bind(previous: Option<Self>, active: &Path, directory: &Path) -> Result<(Self, bool)> {
        #[cfg(unix)]
        if let Some(handles) = previous {
            if handles.matches(active, directory)? {
                return Ok((handles, false));
            }
        }
        #[cfg(not(unix))]
        drop(previous);
        let open = |path: &Path| {
            std::fs::File::open(path).map_err(|_| err("WAL_NATIVE_ARCHIVE_WRITE"))
        };
        let handles = Self {
            active: open(active)?,
            captured: open(directory)?,
        };
        #[cfg(unix)]
        if !handles.matches(active, directory)? {
            return Err(err("WAL_SEGMENT_LAYOUT"));
        }
        Ok((handles, true))
    }
}

/// Preserve the verified manifest before the owner can prepare a Unit referring to it.
pub(crate) fn persist_bank_manifest(
    synced: &mut Option<CapturedDirectories>,
    active: &Path,
    filename: &str,
    manifest: &BankManifest,
    max_manifest_bytes: usize,
    remaining_bytes: u64,
) -> Result<(String, u64)> {
    // Every failure leaves the next call responsible for the parent sync.
    let previous = synced.take();
    let (session, bank) = manifest_filename_key(filename)
        .ok_or_else(|| err("WAL_NATIVE_MANIFEST_PATH"))?;
    if manifest.session_id != session || manifest.bank.anchor().bank != bank {
        return Err(err("WAL_SEGMENT_OWNER_BINDING"));
    }
    let digest = xone_domain::hash(manifest)?;
    let directory = active.join(CAPTURED_MANIFESTS);
    let destination = directory.join(filename);
    let data = if destination.try_exists().map_err(|_| err("WAL_SEGMENT_READ"))? {
        None
    } else {
        let data = serde_json::to_vec(manifest).map_err(|_| err("WAL_NATIVE_MANIFEST_ENCODING"))?;
        if data.len() > max_manifest_bytes {
            return Err(err("WAL_NATIVE_MANIFEST_LIMIT"));
        }
        if data.len() as u64 > remaining_bytes {
            return Err(err("WAL_NATIVE_CAPTURE_CAPACITY"));
        }
        std::fs::create_dir_all(&directory).map_err(|_| err("WAL_NATIVE_ARCHIVE_WRITE"))?;
        Some(data)
    };
    let (handles, sync_parent) = CapturedDirectories::bind(previous, active, &directory)?;
    let bytes = if let Some(data) = data {
        install_native_manifest(&directory, filename, &data)?;
        data.len() as u64
    } else {
        let stored: BankManifest =
            crate::bank_manifest::read_bounded(&destination, max_manifest_bytes)?;
        if xone_domain::hash(&stored)? != digest {
            return Err(err("WAL_NATIVE_MANIFEST_DIGEST"));
        }
        0
    };
    handles.captured.sync_all().map_err(|_| err("WAL_NATIVE_ARCHIVE_WRITE"))?;
    if sync_parent {
        handles.active.sync_all().map_err(|_| err("WAL_NATIVE_ARCHIVE_WRITE"))?;
    }
    #[cfg(unix)]
    if !handles.matches(active, &directory)? {
        return Err(err("WAL_SEGMENT_LAYOUT"));
    }
    #[cfg(unix)]
    {
        *synced = Some(handles);
    }
    Ok((digest, bytes))
}

/// Call only with a reconciled owner ledger and an exclusive chain actor.
pub(crate) fn prune_captured_manifests(active: &Path, refs: &[NativeManifestRef]) -> Result<u64> {
    let directory = active.join(CAPTURED_MANIFESTS);
    match std::fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(err("WAL_SEGMENT_LAYOUT")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(_) => return Err(err("WAL_SEGMENT_READ")),
    }
    let entries = std::fs::read_dir(&directory).map_err(|_| err("WAL_SEGMENT_READ"))?;
    let retained: BTreeSet<_> = refs
        .iter()
        .map(|reference| reference.filename.as_str())
        .collect();
    let mut bytes = 0u64;
    let mut changed = false;
    for (index, entry) in entries.enumerate() {
        if index >= 10_000 {
            return Err(err("WAL_SEGMENT_FILE_LIMIT"));
        }
        let entry = entry.map_err(|_| err("WAL_SEGMENT_READ"))?;
        let filename = entry.file_name().into_string().map_err(|_| err("WAL_SEGMENT_LAYOUT"))?;
        if !entry
            .file_type()
            .map_err(|_| err("WAL_SEGMENT_READ"))?
            .is_file()
            || (filename != NATIVE_MANIFEST_TEMP && manifest_filename_key(&filename).is_none())
        {
            return Err(err("WAL_SEGMENT_LAYOUT"));
        }
        if retained.contains(filename.as_str()) {
            let length = entry.metadata().map_err(|_| err("WAL_SEGMENT_READ"))?.len();
            if length == 0 {
                return Err(err("WAL_NATIVE_MANIFEST_LIMIT"));
            }
            bytes = bytes
                .checked_add(length)
                .ok_or_else(|| err("WAL_SEGMENT_BYTE_LIMIT"))?;
        } else {
            std::fs::remove_file(entry.path()).map_err(|_| err("WAL_NATIVE_CAPTURE_GC_UNKNOWN"))?;
            changed = true;
        }
    }
    if bytes == 0 {
        std::fs::remove_dir(&directory).map_err(|_| err("WAL_NATIVE_CAPTURE_GC_UNKNOWN"))?;
        sync_native_directory(active)?;
    } else if changed {
        sync_native_directory(&directory)?;
    }
    Ok(bytes)
}

fn write_native_manifest(directory: &Path, filename: &str, data: &[u8]) -> Result<()> {
    install_native_manifest(directory, filename, data)?;
    sync_native_directory(directory)
}

fn install_native_manifest(directory: &Path, filename: &str, data: &[u8]) -> Result<()> {
    let temp = directory.join(NATIVE_MANIFEST_TEMP);
    let mut file = std::fs::File::create(&temp).map_err(|_| err("WAL_NATIVE_ARCHIVE_WRITE"))?;
    file.write_all(data)
        .and_then(|_| file.sync_all())
        .map_err(|_| err("WAL_NATIVE_ARCHIVE_WRITE"))?;
    std::fs::rename(&temp, directory.join(filename)).map_err(|_| err("WAL_NATIVE_ARCHIVE_WRITE"))
}

fn sync_native_directory(directory: &Path) -> Result<()> {
    std::fs::File::open(directory)
        .and_then(|file| file.sync_all())
        .map_err(|_| err("WAL_NATIVE_ARCHIVE_WRITE"))
}

fn check_native_inventory(directory: &Path, refs: &[NativeManifestRef]) -> Result<()> {
    let invalid = || err("WAL_NATIVE_MANIFEST_INVENTORY");
    let actual: BTreeSet<_> = std::fs::read_dir(directory)
        .map_err(|_| invalid())?
        .map(|entry| entry.map(|file| file.file_name()).map_err(|_| invalid()))
        .collect::<Result<_>>()?;
    let expected: BTreeSet<_> = refs
        .iter()
        .map(|reference| std::ffi::OsString::from(&reference.filename))
        .collect();
    if actual != expected || expected.len() != refs.len() {
        return Err(invalid());
    }
    Ok(())
}

struct OwnerWalInventory {
    sessions: BTreeMap<String, String>,
    uncommitted_end: Option<WalCursor>,
}

struct ArchiveSessionTail {
    source: SourceSession,
    generation: u64,
    last_sequence: u64,
}

/// The capture writer spends one contiguous run per connection. Check even
/// the raw frames that never received a Bank manifest or owner checkpoint.
#[derive(Default)]
pub(crate) struct ArchiveSessions {
    sources: BTreeMap<String, String>,
    active: Option<ArchiveSessionTail>,
}

impl ArchiveSessions {
    pub(crate) fn observe(&mut self, record: &CapturedFrame) -> Result<()> {
        let source = &record.frame.source;
        let sequence = record.frame.sequence;
        if let Some(active) = self.active.as_mut().filter(|active| {
            active.source.session_id == source.session_id
        }) {
            if active.source != *source || active.generation != record.wal_generation {
                return Err(err("WAL_SEGMENT_OWNER_BINDING"));
            }
            if active.last_sequence.checked_add(1) != Some(sequence) {
                return Err(err("WAL_SEGMENT_SOURCE_SEQUENCE"));
            }
            active.last_sequence = sequence;
            return Ok(());
        }
        if self.sources.contains_key(&source.session_id)
            || [&source.source_id, &source.session_id].into_iter().any(|id| {
                id.is_empty() || id.len() > 128
                    || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
            })
        {
            return Err(err("WAL_SEGMENT_SESSION_INVENTORY"));
        }
        if sequence != 1 {
            return Err(err("WAL_SEGMENT_SOURCE_SEQUENCE"));
        }
        self.sources.insert(source.session_id.clone(), source.source_id.clone());
        self.active = Some(ArchiveSessionTail {
            source: source.clone(),
            generation: record.wal_generation,
            last_sequence: sequence,
        });
        Ok(())
    }

    pub(crate) fn matches(&self, expected: &BTreeSet<String>) -> bool {
        self.sources.keys().eq(expected.iter())
    }
}

fn inspect_owner_wal(
    path: &Path,
    proof: &CommittedWal,
    limits: FrameWalLimits,
    cancelled: &impl Fn() -> bool,
) -> Result<OwnerWalInventory> {
    let wal = FrameWal::open_sealed_with_cancel(path, &proof.chain, limits, cancelled)?;
    let receipt = wal.read(proof.cursor.sequence)?;
    if receipt.frame.source.source_id != proof.source_id
        || receipt.frame.source.session_id != proof.session_id
        || receipt.wal_generation != proof.wal_generation
        || receipt.cursor != proof.cursor
    {
        return Err(err("WAL_SEGMENT_OWNER_BINDING"));
    }
    if wal.recovery_cursor() != proof.cursor {
        return Err(err("WAL_SEGMENT_UNCOMMITTED_TAIL"));
    }
    let uncommitted_end = if wal.len() > proof.cursor.sequence {
        Some(wal.read(wal.len())?.cursor)
    } else {
        None
    };
    let mut sessions = ArchiveSessions::default();
    wal.replay_from(&WalCursor::start(), |record| {
        if cancelled() {
            return Err(err("STREAM_WAL_VERIFY_CANCELLED"));
        }
        sessions.observe(&record)
    })?;
    Ok(OwnerWalInventory { sessions: sessions.sources, uncommitted_end })
}

fn manifest_source<'a>(
    reference: &'a NativeManifestRef,
    sessions: &'a BTreeMap<String, String>,
) -> Result<(&'a str, BankId, &'a str)> {
    let (session, bank) = manifest_filename_key(&reference.filename)
        .ok_or_else(|| err("WAL_NATIVE_MANIFEST_PATH"))?;
    let source_id = sessions.get(session).ok_or_else(|| err("WAL_SEGMENT_OWNER_BINDING"))?;
    Ok((session, bank, source_id))
}

fn read_bound_manifest(
    path: &Path,
    proof: &CommittedWal,
    sessions: &BTreeMap<String, String>,
    reference: &NativeManifestRef,
    max_read_bytes: usize,
) -> Result<BankManifest> {
    let (session, bank, source_id) = manifest_source(reference, sessions)?;
    let manifest: BankManifest = crate::bank_manifest::read_bounded(path, max_read_bytes)?;
    if manifest.chain_key != proof.chain
        || manifest.source_id != source_id
        || manifest.session_id != session
        || manifest.bank.anchor().bank != bank
        || manifest.bank.blockhash != reference.blockhash
    {
        return Err(err("WAL_SEGMENT_OWNER_BINDING"));
    }
    if xone_domain::hash(&manifest)? != reference.sha256 {
        return Err(err("WAL_NATIVE_MANIFEST_DIGEST"));
    }
    Ok(manifest)
}

fn verify_manifest_catalog(
    root: &Path,
    reference: &NativeManifestRef,
    manifest: &BankManifest,
    max_read_bytes: usize,
    checked: &mut BTreeSet<String>,
) -> Result<()> {
    let identity = &reference.catalog_identity;
    if identity.is_empty() {
        return Ok(());
    }
    if !xone_domain::native_valuation::canonical_hex(identity, 32) || &manifest.catalog_identity != identity {
        return Err(err("WAL_NATIVE_CATALOG_DIGEST"));
    }
    if checked.insert(identity.clone()) {
        let catalog: crate::bank_manifest::AdmittedCatalog = crate::bank_manifest::read_bounded(
            &root.join("NATIVE_CATALOGS").join(format!("{identity}.json")),
            max_read_bytes,
        )?;
        if catalog.identity()? != *identity {
            return Err(err("WAL_NATIVE_CATALOG_DIGEST"));
        }
    }
    Ok(())
}

/// Caller supplies live references read from the SAME owner ledger after commit.
/// Protected segments are never evicted to make a budget pass.
pub(crate) fn rotate(
    active: &Path,
    proof: CommittedWal,
    retention: ArchiveRetention<'_>,
    native_directories: &BTreeMap<String, PathBuf>,
    native_refs: &[NativeManifestRef],
) -> Result<usize> {
    let ArchiveRetention { max_segments, max_bytes, .. } = retention;
    if max_segments == 0 || max_bytes == 0 || proof.cursor.sequence == 0 {
        return Err(err("WAL_SEGMENT_BUDGET"));
    }
    // The capture worker has closed its writer before inventorying the archive.
    let max_read_bytes = usize::try_from(max_bytes).map_err(|_| err("WAL_SEGMENT_BYTE_LIMIT"))?;
    let OwnerWalInventory { sessions, uncommitted_end } = inspect_owner_wal(active, &proof, FrameWalLimits {
        max_frame_bytes: 32 * 1024 * 1024,
        max_total_bytes: max_read_bytes,
        max_records: 1_000_000,
    }, &|| false)?;
    let native_archive = active.join("NATIVE_MANIFESTS");
    let captured = active.join(CAPTURED_MANIFESTS);
    std::fs::create_dir_all(&native_archive).map_err(|_| err("WAL_NATIVE_ARCHIVE_WRITE"))?;
    // The destination directory must survive before it can replace any captured proof.
    sync_native_directory(active)?;
    let mut checked_catalogs = BTreeSet::new();
    for reference in native_refs {
        let (_, _, source_id) = manifest_source(reference, &sessions)?;
        let read = |path: &Path| read_bound_manifest(path, &proof, &sessions, reference, max_read_bytes);
        let local = captured.join(&reference.filename);
        let destination = native_archive.join(&reference.filename);
        let has_capture = local.try_exists().map_err(|_| err("WAL_SEGMENT_READ"))?;
        let (manifest, write) = if has_capture {
            (read(&local)?, true)
        } else if let Ok(manifest) = read(&destination) {
            // A previous seal may have finished this entry before restarting.
            (manifest, false)
        } else {
            // Owner receipts written before local capture still use their source directory.
            let directory = native_directories
                .get(source_id)
                .ok_or_else(|| err("WAL_SEGMENT_OWNER_BINDING"))?;
            (read(&directory.join(&reference.filename))?, true)
        };
        verify_manifest_catalog(active, reference, &manifest, max_read_bytes, &mut checked_catalogs)?;
        if write {
            let data = serde_json::to_vec(&manifest).map_err(|_| err("WAL_NATIVE_MANIFEST_ENCODING"))?;
            write_native_manifest(&native_archive, &reference.filename, &data)?;
        } else {
            std::fs::File::open(&destination)
                .and_then(|file| file.sync_all())
                .map_err(|_| err("WAL_NATIVE_ARCHIVE_WRITE"))?;
        }
        if has_capture {
            std::fs::remove_file(local).map_err(|_| err("WAL_NATIVE_CAPTURE_GC_UNKNOWN"))?;
            sync_native_directory(&captured)?;
        }
    }
    match std::fs::remove_file(native_archive.join(NATIVE_MANIFEST_TEMP)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(err("WAL_NATIVE_CAPTURE_GC_UNKNOWN")),
    }
    check_native_inventory(&native_archive, native_refs)?;
    sync_native_directory(&native_archive)?;
    prune_captured_manifests(active, &[])?;
    prune_scope_parents(active, native_refs)?;
    verify_scope_parents(active, native_refs, max_bytes, &|| false)?;
    let bytes = size(active)?;
    if bytes > max_bytes {
        return Err(err("WAL_SEGMENT_BYTE_LIMIT"));
    }
    let mut manifest = Manifest {
        version: 1,
        commit: serde_json::to_value(&proof).map_err(|_| err("WAL_SEGMENT_ENCODING"))?,
        sessions: sessions.into_keys().collect(),
        bytes,
        checksum: String::new(),
        native_refs: native_refs.to_vec(),
        uncommitted_end,
    };
    manifest.checksum = xone_domain::hash(&manifest)?;
    write_segment_manifest(
        active,
        "OWNER_SEGMENT.json",
        "OWNER_SEGMENT.tmp",
        &manifest,
        max_bytes,
    )?;
    archive_sealed_segment(active, &owner_segment_name(&proof), retention)
}

fn write_segment_manifest(
    active: &Path,
    filename: &str,
    temporary: &str,
    manifest: &impl Serialize,
    max_bytes: u64,
) -> Result<()> {
    let data = serde_json::to_vec(manifest).map_err(|_| err("WAL_SEGMENT_ENCODING"))?;
    if data.len() as u64 > max_bytes.min(MAX_OWNER_MANIFEST_BYTES) {
        return Err(err("WAL_SEGMENT_MANIFEST_LIMIT"));
    }
    let temp = active.join(temporary);
    let mut file = std::fs::File::create(&temp).map_err(|_| err("WAL_SEGMENT_WRITE"))?;
    file.write_all(&data)
        .and_then(|_| file.sync_all())
        .map_err(|_| err("WAL_SEGMENT_WRITE"))?;
    std::fs::rename(&temp, active.join(filename))
        .map_err(|_| err("WAL_SEGMENT_WRITE"))?;
    std::fs::File::open(active)
        .and_then(|f| f.sync_all())
        .map_err(|_| err("WAL_SEGMENT_WRITE"))
}

fn archived_sessions(path: &Path, max_bytes: u64) -> Result<BTreeSet<String>> {
    if !is_frame_only(path)? {
        return Ok(read_manifest(path, max_bytes)?.sessions);
    }
    if path.join("OWNER_SEGMENT.json").try_exists().map_err(|_| err("WAL_SEGMENT_READ"))? {
        return Err(err("WAL_SEGMENT_LAYOUT"));
    }
    Ok(read_frame_only_manifest(path, max_bytes)?.sessions)
}

// Return the number of old segments retained because their session inventory
// could not be verified. Their physical bytes still count against retention.
fn archive_sealed_segment(
    active: &Path,
    name: &str,
    retention: ArchiveRetention<'_>,
) -> Result<usize> {
    let ArchiveRetention { protected_sessions, pending_segments, max_segments, max_bytes } = retention;
    if max_segments == 0 || max_bytes == 0 {
        return Err(err("WAL_SEGMENT_BUDGET"));
    }
    let root = active.with_extension("archives");
    std::fs::create_dir_all(&root).map_err(|_| err("WAL_SEGMENT_WRITE"))?;
    let destination = root.join(name);
    if destination.exists() {
        return Err(err("WAL_SEGMENT_ALREADY_EXISTS"));
    }
    let mut old = Vec::new();
    let mut total = 0u64;
    let mut unreadable = 0usize;
    for entry in std::fs::read_dir(&root).map_err(|_| err("WAL_SEGMENT_READ"))? {
        let entry = entry.map_err(|_| err("WAL_SEGMENT_READ"))?;
        if !entry.file_type().map_err(|_| err("WAL_SEGMENT_READ"))?.is_dir() {
            return Err(err("WAL_SEGMENT_LAYOUT"));
        }
        let path = entry.path();
        let stored = size(&path)?;
        // The owner identifies pending segments by their durable receipt.
        // Charge them to the same disk quota without trusting their manifest.
        let protected = if entry.file_name().to_str().is_some_and(|name| pending_segments.contains(name)) {
            true
        } else {
            match archived_sessions(&path, max_bytes) {
                Ok(sessions) => !sessions.is_disjoint(protected_sessions),
                Err(_) => {
                    // Without the inventory, no safe eviction is possible.
                    unreadable += 1;
                    true
                }
            }
        };
        total = total.checked_add(stored).ok_or_else(|| err("WAL_SEGMENT_BYTE_LIMIT"))?;
        old.push((path, protected, stored));
        if old.len() > max_segments {
            return Err(err("WAL_SEGMENT_COUNT_LIMIT"));
        }
    }
    // Account for the manifest itself before choosing any GC victims.
    let sealed_bytes = size(active)?;
    if sealed_bytes > max_bytes {
        return Err(err("WAL_SEGMENT_BYTE_LIMIT"));
    }
    old.sort_by(|a, b| a.0.cmp(&b.0));
    let mut retained_count = old.len();
    let mut evictions = Vec::new();
    for (path, protected, stored) in old {
        if retained_count < max_segments
            && total.checked_add(sealed_bytes).is_some_and(|n| n <= max_bytes)
        {
            break;
        }
        if !protected {
            evictions.push(path);
            retained_count -= 1;
            total -= stored;
        }
    }
    if retained_count >= max_segments
        || total.checked_add(sealed_bytes).is_none_or(|n| n > max_bytes)
    {
        return Err(err("WAL_SEGMENT_REFERENCES_PROTECTED"));
    }
    for path in evictions {
        std::fs::remove_dir_all(&path).map_err(|_| err("WAL_SEGMENT_GC_UNKNOWN"))?;
        std::fs::File::open(&root)
            .and_then(|f| f.sync_all())
            .map_err(|_| err("WAL_SEGMENT_GC_UNKNOWN"))?;
    }
    std::fs::rename(active, &destination).map_err(|_| err("WAL_SEGMENT_RENAME_UNKNOWN"))?;
    sync_archive_handoff(active)?;
    Ok(unreadable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stream::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    struct Temp(std::path::PathBuf);
    impl Temp {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "xone-segment-refs-{}-{}",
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
    fn seal(path: &Path, session: &str) -> CommittedWal {
        let mut wal = FrameWal::open(
            path,
            "solana:localnet",
            FrameWalLimits {
                max_frame_bytes: 1024,
                max_total_bytes: 1000000,
                max_records: 10,
            },
        )
        .unwrap();
        let generation = wal.generation();
        let cursor = wal
            .capture(RawFrame {
                source: SourceSession {
                    source_id: "public".into(),
                    session_id: session.into(),
                },
                sequence: 1,
                receive_timestamp_ms: 1000,
                protobuf: vec![1, 2, 3],
            })
            .unwrap();
        wal.checkpoint(&cursor).unwrap();
        CommittedWal {
            chain: "solana:localnet".into(),
            source_id: "public".into(),
            session_id: session.into(),
            wal_generation: generation,
            cursor,
            bank: BankId {
                slot: 10,
                bank_id: 10,
            },
            blockhash: "bank".into(),
            commit_id: "controlled-owner-commit".into(),
            finalized_witness: None,
        }
    }

    fn retention(protected_sessions: &BTreeSet<String>, max_segments: usize) -> ArchiveRetention<'_> {
        static NO_PENDING: std::sync::LazyLock<BTreeSet<String>> =
            std::sync::LazyLock::new(BTreeSet::new);
        ArchiveRetention {
            protected_sessions,
            pending_segments: &NO_PENDING,
            max_segments,
            max_bytes: 1_000_000,
        }
    }

    #[test]
    fn archive_sessions_reject_source_changes_gaps_and_nonconsecutive_runs() {
        let capture = |source: &str, session: &str, generation, sequence| CapturedFrame {
            cursor: WalCursor::start(),
            wal_generation: generation,
            frame: RawFrame {
                source: SourceSession { source_id: source.into(), session_id: session.into() },
                sequence,
                receive_timestamp_ms: 1000,
                protobuf: Vec::new(),
            },
        };
        let mut sessions = ArchiveSessions::default();
        sessions.observe(&capture("primary", "first", 1, 1)).unwrap();
        for (record, reason) in [
            (capture("backup", "first", 1, 2), "WAL_SEGMENT_OWNER_BINDING"),
            (capture("primary", "first", 2, 2), "WAL_SEGMENT_OWNER_BINDING"),
            (capture("primary", "first", 1, 3), "WAL_SEGMENT_SOURCE_SEQUENCE"),
            (capture("backup", "next", 2, 2), "WAL_SEGMENT_SOURCE_SEQUENCE"),
        ] {
            assert_eq!(sessions.observe(&record).unwrap_err().0, reason);
        }
        sessions.observe(&capture("primary", "first", 1, 2)).unwrap();
        sessions.observe(&capture("backup", "next", 2, 1)).unwrap();
        assert_eq!(
            sessions.observe(&capture("primary", "first", 2, 3)).unwrap_err().0,
            "WAL_SEGMENT_SESSION_INVENTORY"
        );
        assert!(sessions.matches(&BTreeSet::from(["first".into(), "next".into()])));
    }

    #[test]
    fn archive_revalidates_actual_record_source_binding_after_writer_close() {
        let dir = Temp::new();
        let active = dir.0.join("active");
        let mut proof = seal(&active, "actual");
        proof.session_id = "wrong-session".into();
        assert!(
            rotate(&active, proof, retention(&BTreeSet::new(), 4), &BTreeMap::new(), &[]).is_err(),
            "a matching cursor digest cannot authorize a different source session"
        );
        assert!(active.exists());
    }
    #[test]
    fn protected_archive_never_evicted_to_make_a_budget_pass() {
        let dir = Temp::new();
        let active = dir.0.join("active");
        let first = seal(&active, "first");
        rotate(
            &active,
            first,
            retention(&BTreeSet::from(["first".into()]), 1),
            &BTreeMap::new(),
            &[],
        )
        .unwrap();
        let second = seal(&active, "second");
        let protected = BTreeSet::from(["first".into(), "second".into()]);
        assert!(rotate(&active, second.clone(), retention(&protected, 1), &BTreeMap::new(), &[]).is_err());
        assert!(active.exists());
        rotate(
            &active,
            second,
            retention(&BTreeSet::from(["second".into()]), 1),
            &BTreeMap::new(),
            &[],
        )
        .unwrap();
        assert_eq!(
            std::fs::read_dir(active.with_extension("archives"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn pending_archive_is_retained_without_loading_its_damaged_manifest() {
        let dir = Temp::new();
        let active = dir.0.join("active");
        let unprotected = BTreeSet::new();
        let first = seal(&active, "first");
        let pending_segments = BTreeSet::from([owner_segment_name(&first)]);
        rotate(&active, first, retention(&unprotected, 2), &BTreeMap::new(), &[]).unwrap();
        let segment = active.with_extension("archives").join("first-1");
        std::fs::write(segment.join("OWNER_SEGMENT.json"), b"invalid").unwrap();

        let second = seal(&active, "second");
        let limits = |max_segments| ArchiveRetention {
            pending_segments: &pending_segments,
            ..retention(&unprotected, max_segments)
        };
        assert_eq!(
            rotate(&active, second.clone(), limits(1), &BTreeMap::new(), &[]).unwrap_err().0,
            "WAL_SEGMENT_REFERENCES_PROTECTED"
        );
        rotate(&active, second, limits(2), &BTreeMap::new(), &[]).unwrap();
        assert!(segment.exists());
        assert!(active.with_extension("archives").join("second-1").exists());

        let third = seal(&active, "third");
        // A later rotation has no pending owner entry for the damaged seal.
        // Count it and keep it, while retiring verified obsolete inventory.
        let unreadable = rotate(&active, third, retention(&unprotected, 2), &BTreeMap::new(), &[]).unwrap();
        assert_eq!(unreadable, 1);
        assert!(segment.exists());
        assert!(!active.with_extension("archives").join("second-1").exists());
        assert!(active.with_extension("archives").join("third-1").exists());
    }

    fn next_manifest() -> BankManifest {
        serde_json::from_value(serde_json::json!({
            "version":1,"chain_key":"solana:localnet","genesis_hash":"localnet",
            "source_id":"public","session_id":"next","catalog_identity":"",
            "parent":{"slot":9,"bank_id":9,"blockhash":"parent"},
            "bank":{"slot":10,"bank_id":10,"blockhash":"bank"},
            "timestamp_ms":1000,"parent_accounts":[],"expected_account_updates":0,
            "final_versions":[],"skipped_slots":[]
        }))
        .unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn parent_sync_is_reused_only_for_the_same_live_directory_pair() {
        let dir = Temp::new();
        let active = dir.0.join("active");
        let child = active.join(CAPTURED_MANIFESTS);
        std::fs::create_dir_all(&child).unwrap();
        let bind = |prior| CapturedDirectories::bind(prior, &active, &child).unwrap();
        let (first, required) = bind(None);
        assert!(required);
        let (same, required) = bind(Some(first));
        assert!(!required);
        assert!(bind(None).1);

        std::fs::remove_dir(&child).unwrap();
        std::fs::create_dir(&child).unwrap();
        let (replaced, required) = bind(Some(same));
        assert!(required);

        // Move the same child into a replacement active WAL.
        let old = dir.0.join("old");
        std::fs::rename(&active, &old).unwrap();
        std::fs::create_dir(&active).unwrap();
        std::fs::rename(old.join(CAPTURED_MANIFESTS), &child).unwrap();
        let (moved, required) = bind(Some(replaced));
        assert!(required);
        let target = dir.0.join("target");
        std::fs::rename(&child, &target).unwrap();
        std::os::unix::fs::symlink(&target, &child).unwrap();
        assert_eq!(
            moved.matches(&active, &child).unwrap_err().0,
            "WAL_SEGMENT_LAYOUT"
        );
    }

    #[cfg(unix)]
    #[test]
    fn manifest_failure_forgets_the_synced_parent_until_success() {
        let dir = Temp::new();
        let active = dir.0.join("active");
        let filename = "next-10-10.json";
        let manifest = next_manifest();
        let mut synced = None;
        let persist = |cache: &mut Option<CapturedDirectories>, remaining| {
            persist_bank_manifest(cache, &active, filename, &manifest, 8192, remaining)
        };
        let (digest, bytes) = persist(&mut synced, 8192).unwrap();
        assert!(bytes > 0 && synced.is_some());
        assert_eq!(persist(&mut synced, 0).unwrap(), (digest, 0));
        let child = active.join(CAPTURED_MANIFESTS);
        std::fs::remove_dir_all(&child).unwrap();
        assert_eq!(
            persist(&mut synced, 0).unwrap_err().0,
            "WAL_NATIVE_CAPTURE_CAPACITY"
        );
        assert!(synced.is_none());
        assert_eq!(persist(&mut synced, bytes).unwrap().1, bytes);
        assert!(synced.unwrap().matches(&active, &child).unwrap());
    }

    #[test]
    fn interrupted_seal_reuses_the_saved_manifest_without_a_source_directory() {
        let dir = Temp::new();
        let active = dir.0.join("active");
        let protected = BTreeSet::from(["retained".into()]);
        let roots = BTreeMap::new();
        let first = seal(&active, "retained");
        rotate(&active, first, retention(&protected, 1), &roots, &[]).unwrap();

        let second = seal(&active, "next");
        let filename = "next-10-10.json";
        let manifest = next_manifest();
        let (sha256, bytes) =
            persist_bank_manifest(&mut None, &active, filename, &manifest, 8192, 8192).unwrap();
        let refs = [NativeManifestRef {
            filename: filename.into(),
            blockhash: "bank".into(),
            sha256,
            bytes,
            catalog_identity: String::new(),
            pool_ids: Vec::new(),
            load_pool_ids: Vec::new(),
            scope_transition: None,
        }];
        assert_eq!(
            rotate(&active, second.clone(), retention(&protected, 1), &roots, &refs)
                .unwrap_err().0,
            "WAL_SEGMENT_REFERENCES_PROTECTED"
        );
        assert!(!active.join(CAPTURED_MANIFESTS).exists());
        assert!(active.join("NATIVE_MANIFESTS").join(filename).is_file());

        rotate(&active, second.clone(), retention(&BTreeSet::new(), 1), &roots, &refs).unwrap();
        let segment = active.with_extension("archives").join("next-1");
        let archived_manifest = segment.join("NATIVE_MANIFESTS").join(filename);
        assert!(archived_manifest.is_file());
        assert_eq!(read_manifest(&segment, 1_000_000).unwrap().native_refs[0].sha256, refs[0].sha256);
        let limits = FrameWalLimits { max_frame_bytes: 1024, max_total_bytes: 1_000_000, max_records: 10 };
        recover_rotated_refs(&active, &second, &refs, limits, 1_000_000, &|| false).unwrap();
        let mut altered_refs = refs.clone();
        altered_refs[0].pool_ids.push("unexpected-scope".into());
        assert_eq!(recover_rotated_refs(&active, &second, &altered_refs, limits, 1_000_000, &|| false)
            .unwrap_err().0, "WAL_NATIVE_MANIFEST_INVENTORY");
        let mut altered_manifest = manifest;
        altered_manifest.timestamp_ms += 1;
        std::fs::write(archived_manifest, serde_json::to_vec(&altered_manifest).unwrap()).unwrap();
        assert_eq!(recover_rotated_refs(&active, &second, &refs, limits, 1_000_000, &|| false)
            .unwrap_err().0, "WAL_NATIVE_MANIFEST_DIGEST");
    }
}
