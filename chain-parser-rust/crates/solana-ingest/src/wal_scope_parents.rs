//! Retained native parents for independently replaying scope handoffs after the
//! original parent WAL segment has left bounded retention.
use crate::{
    bank_manifest::{read_bounded_bytes, AdmittedCatalog, BankManifest},
    owner_scope::NativeManifestRef,
    service::scope_transition::ScopeTransitionProof,
};
use serde::{de::DeserializeOwned, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::ErrorKind,
    path::{Path, PathBuf},
};
use xone_domain::{err, hash, native_valuation::canonical_hex, Result};

use super::{sync_native_directory, write_native_manifest, NATIVE_MANIFEST_TEMP};

pub(super) const DIRECTORY: &str = "SCOPE_TRANSITIONS";

fn filename(kind: &str, digest: &str) -> Result<String> {
    if !canonical_hex(digest, 32) {
        return Err(err("WAL_SCOPE_TRANSITION_PARENT_BINDING"));
    }
    Ok(format!("{kind}-{digest}.json"))
}

fn names(proof: &ScopeTransitionProof) -> Result<[String; 2]> {
    let evidence = proof
        .previous_evidence()
        .ok_or_else(|| err("WAL_SCOPE_TRANSITION_PARENT_BINDING"))?;
    Ok([
        filename("manifest", proof.previous_manifest_sha256())?,
        filename("catalog", &evidence.catalog_identity)?,
    ])
}

fn inventory(directory: &Path) -> Result<BTreeMap<String, u64>> {
    match std::fs::symlink_metadata(directory) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        _ => return Err(err("WAL_SCOPE_TRANSITION_PARENT_INVENTORY")),
    }
    let mut files = BTreeMap::new();
    for (index, entry) in std::fs::read_dir(directory)
        .map_err(|_| err("WAL_SCOPE_TRANSITION_PARENT_INVENTORY"))?
        .enumerate()
    {
        if index >= 10_000 {
            return Err(err("WAL_SEGMENT_FILE_LIMIT"));
        }
        let entry = entry.map_err(|_| err("WAL_SCOPE_TRANSITION_PARENT_INVENTORY"))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| err("WAL_SCOPE_TRANSITION_PARENT_INVENTORY"))?;
        let recognized = name == NATIVE_MANIFEST_TEMP
            || name
                .strip_prefix("manifest-")
                .or_else(|| name.strip_prefix("catalog-"))
                .and_then(|s| s.strip_suffix(".json"))
                .is_some_and(|digest| canonical_hex(digest, 32));
        if !recognized
            || !entry
                .file_type()
                .map_err(|_| err("WAL_SCOPE_TRANSITION_PARENT_INVENTORY"))?
                .is_file()
        {
            return Err(err("WAL_SCOPE_TRANSITION_PARENT_INVENTORY"));
        }
        let bytes = entry
            .metadata()
            .map_err(|_| err("WAL_SCOPE_TRANSITION_PARENT_INVENTORY"))?
            .len();
        files.insert(name, bytes);
    }
    Ok(files)
}

fn bytes(files: &BTreeMap<String, u64>) -> Result<u64> {
    files.values().try_fold(0u64, |total, n| {
        total
            .checked_add(*n)
            .ok_or_else(|| err("WAL_SCOPE_TRANSITION_PARENT_LIMIT"))
    })
}

pub(super) fn retained_bytes(root: &Path) -> Result<u64> {
    bytes(&inventory(&root.join(DIRECTORY))?)
}

fn parent_objects(
    proof: &ScopeTransitionProof,
    manifest: &BankManifest,
    catalog: &AdmittedCatalog,
) -> Result<()> {
    let old = &proof.previous().block;
    let evidence = proof
        .previous_evidence()
        .ok_or_else(|| err("WAL_SCOPE_TRANSITION_PARENT_BINDING"))?;
    if !matches!(manifest.version, 2..=5)
        || manifest.chain_key != old.chain_key
        || manifest.bank.slot != old.number_or_slot
        || manifest.bank.blockhash != old.hash
        || manifest.parent.blockhash != old.parent_hash
        || manifest.timestamp_ms != old.timestamp_ms
        || evidence.bank_id != manifest.bank.bank_id
        || evidence.source_id != manifest.source_id
        || evidence.session_id != manifest.session_id
        || evidence.catalog_identity != manifest.catalog_identity
        || catalog.version != 1
        || catalog.revision != evidence.catalog_revision
        || catalog.chain_key != manifest.chain_key
        || catalog.genesis_hash != manifest.genesis_hash
        || catalog.identity()? != manifest.catalog_identity
        || hash(manifest)? != proof.previous_manifest_sha256()
    {
        return Err(err("WAL_SCOPE_TRANSITION_PARENT_BINDING"));
    }
    Ok(())
}

fn read_object<T: DeserializeOwned>(path: &Path, max_bytes: u64) -> Result<T> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() && metadata.len() > 0 => {
            if metadata.len() > max_bytes {
                return Err(err("WAL_SCOPE_TRANSITION_PARENT_LIMIT"));
            }
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(err("WAL_SCOPE_TRANSITION_PARENT_MISSING"));
        }
        _ => return Err(err("WAL_SCOPE_TRANSITION_PARENT_BINDING")),
    }
    let limit = usize::try_from(max_bytes).map_err(|_| err("WAL_SCOPE_TRANSITION_PARENT_LIMIT"))?;
    let raw = read_bounded_bytes(path, limit).map_err(|e| match e.0.as_str() {
        "BANK_AUTHORITY_UNAVAILABLE" => err("WAL_SCOPE_TRANSITION_PARENT_MISSING"),
        "BANK_AUTHORITY_LIMIT" => err("WAL_SCOPE_TRANSITION_PARENT_LIMIT"),
        _ => err("WAL_SCOPE_TRANSITION_PARENT_BINDING"),
    })?;
    serde_json::from_slice(&raw).map_err(|_| err("WAL_SCOPE_TRANSITION_PARENT_BINDING"))
}

/// Read each object under max_bytes. The enclosing owner segment accounts for
/// the combined footprint; its manifest and catalog limits are per object.
pub(crate) fn read_scope_parent(
    root: &Path,
    proof: &ScopeTransitionProof,
    max_bytes: u64,
) -> Result<(BankManifest, AdmittedCatalog)> {
    let directory = root.join(DIRECTORY);
    match std::fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(err("WAL_SCOPE_TRANSITION_PARENT_MISSING"));
        }
        _ => return Err(err("WAL_SCOPE_TRANSITION_PARENT_INVENTORY")),
    }
    let [manifest, catalog] = names(proof)?;
    let manifest = read_object(&directory.join(manifest), max_bytes)?;
    let catalog = read_object(&directory.join(catalog), max_bytes)?;
    parent_objects(proof, &manifest, &catalog)?;
    Ok((manifest, catalog))
}

fn encode(value: &impl Serialize) -> Result<Vec<u8>> {
    serde_json::to_vec(value).map_err(|_| err("WAL_SCOPE_TRANSITION_PARENT_BINDING"))
}

/// Stage both objects before the owner can commit any reference to the parent.
/// Return the total occupied bytes in the active sidecar directory, including
/// previously staged parents and excluding any removed interrupted temp write.
pub(crate) fn persist_scope_parent(
    active: &Path,
    proof: &ScopeTransitionProof,
    manifest: &BankManifest,
    catalog: &AdmittedCatalog,
    max_bytes: u64,
) -> Result<u64> {
    parent_objects(proof, manifest, catalog)?;
    let [manifest_name, catalog_name] = names(proof)?;
    let directory = active.join(DIRECTORY);
    let mut files = inventory(&directory)?;
    if files.remove(NATIVE_MANIFEST_TEMP).is_some() {
        remove(&directory.join(NATIVE_MANIFEST_TEMP))?;
        sync_native_directory(&directory)?;
    }
    let candidates = [
        (manifest_name, encode(manifest)?),
        (catalog_name, encode(catalog)?),
    ];
    let mut total = bytes(&files)?;
    for (name, data) in &candidates {
        if files.contains_key(name) {
            continue;
        }
        total = total
            .checked_add(data.len() as u64)
            .ok_or_else(|| err("WAL_SCOPE_TRANSITION_PARENT_LIMIT"))?;
    }
    if total > max_bytes {
        return Err(err("WAL_SCOPE_TRANSITION_PARENT_LIMIT"));
    }
    std::fs::create_dir_all(&directory).map_err(|_| err("WAL_SCOPE_TRANSITION_PARENT_WRITE"))?;
    for (name, data) in &candidates {
        if !files.contains_key(name) {
            write_native_manifest(&directory, name, data)?;
        }
    }
    read_scope_parent(active, proof, max_bytes)?;
    sync_native_directory(&directory)?;
    sync_native_directory(active)?;
    Ok(total)
}

fn expected_files(refs: &[NativeManifestRef]) -> Result<BTreeSet<String>> {
    let mut retained = BTreeSet::new();
    for reference in refs {
        let Some(proof) = &reference.scope_transition else {
            continue;
        };
        if !proof.matches_first_manifest(
            &reference.filename,
            &reference.blockhash,
            &reference.sha256,
        ) {
            return Err(err("WAL_SCOPE_TRANSITION_PARENT_BINDING"));
        }
        retained.extend(names(proof)?);
    }
    Ok(retained)
}

fn remove(path: &Path) -> Result<()> {
    std::fs::remove_file(path).map_err(|_| err("WAL_SCOPE_TRANSITION_PARENT_GC_UNKNOWN"))
}

/// Only after owner reconciliation and while holding the chain actor.
pub(crate) fn prune_scope_parents(active: &Path, refs: &[NativeManifestRef]) -> Result<u64> {
    let directory = active.join(DIRECTORY);
    let retained = expected_files(refs)?;
    let mut files = inventory(&directory)?;
    if retained.iter().any(|name| !files.contains_key(name)) {
        return Err(err("WAL_SCOPE_TRANSITION_PARENT_MISSING"));
    }
    let mut garbage: Vec<PathBuf> = Vec::new();
    files.retain(|name, _| {
        let keep = retained.contains(name);
        if !keep {
            garbage.push(directory.join(name));
        }
        keep
    });
    for path in &garbage {
        remove(path)?;
    }
    if files.is_empty() {
        match std::fs::remove_dir(&directory) {
            Ok(()) => sync_native_directory(active)?,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(_) => return Err(err("WAL_SCOPE_TRANSITION_PARENT_GC_UNKNOWN")),
        }
    } else if !garbage.is_empty() {
        sync_native_directory(&directory)?;
    }
    bytes(&files)
}

pub(super) fn verify_retained(
    root: &Path,
    refs: &[NativeManifestRef],
    max_bytes: u64,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    if check_inventory(root, refs)? > max_bytes {
        return Err(err("WAL_SCOPE_TRANSITION_PARENT_LIMIT"));
    }
    for reference in refs {
        if cancelled() {
            return Err(err("STREAM_WAL_VERIFY_CANCELLED"));
        }
        if let Some(proof) = &reference.scope_transition {
            read_scope_parent(root, proof, max_bytes)?;
        }
    }
    Ok(())
}

pub(super) fn check_inventory(root: &Path, refs: &[NativeManifestRef]) -> Result<u64> {
    let expected = expected_files(refs)?;
    let files = inventory(&root.join(DIRECTORY))?;
    if expected.iter().any(|name| !files.contains_key(name)) {
        return Err(err("WAL_SCOPE_TRANSITION_PARENT_MISSING"));
    }
    if !expected.iter().eq(files.keys()) {
        return Err(err("WAL_SCOPE_TRANSITION_PARENT_INVENTORY"));
    }
    bytes(&files)
}
