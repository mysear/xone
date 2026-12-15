//! Isolated local-bank SBF execution. No RPC, keys, signing or broadcasting.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
    sync::{OwnedSemaphorePermit, Semaphore},
};
use xone_domain::{err, hash, Pool, Result};
use xone_execution_plan::solana_signed::verify;
const WORKER: &str = include_str!("../workers/solana_sbf.py");
pub const PROTOCOL: &str = "xone-local-sbf/1";
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRef {
    pub path: String,
    pub sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeManifest {
    pub schema_version: u32,
    pub chain_key: String,
    pub genesis_hash: String,
    pub python_executable: FileRef,
    pub runtime_directory: String,
    pub runtime_files: BTreeMap<String, String>,
    pub banks: Vec<FileRef>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rpc_capture: bool,
    pub max_compute_units: u64,
    pub timeout_ms: u64,
    pub concurrency: usize,
}
struct Bank {
    value: Value,
    pool: Pool,
    sha256: String,
}
pub struct Engine {
    manifest: RuntimeManifest,
    manifest_hash: String,
    python: PathBuf,
    runtime: Arc<tempfile::TempDir>,
    banks: Vec<Bank>,
    permits: Arc<Semaphore>,
    admission: std::sync::Mutex<()>,
}

/// A single candidate owns this interpreter until validation and execution
/// finish. No request is written during the speculative import phase.
pub struct CandidateWorker {
    process: Option<(Child, OwnedSemaphorePermit)>,
    deadline: Instant,
}

impl CandidateWorker {
    fn validated_child(&mut self, engine: &Engine) -> Result<(&mut Child, Duration)> {
        let (child, permit) = self
            .process
            .as_mut()
            .ok_or_else(|| err("SBF_WORKER_START_FAILED"))?;
        if !Arc::ptr_eq(permit.semaphore(), &engine.permits) {
            return Err(err("SBF_CAPTURE_BINDING_INVALID"));
        }
        let budget = self
            .deadline
            .checked_duration_since(Instant::now())
            .filter(|d| !d.is_zero())
            .ok_or_else(|| err("SBF_SIMULATION_TIMEOUT"))?;
        Ok((child, budget))
    }
}

impl Drop for CandidateWorker {
    fn drop(&mut self) {
        let Some((mut child, permit)) = self.process.take() else {
            return;
        };
        if child.id().is_some() {
            // Capture may fail or be cancelled before the first write. Keep
            // admission until wait completes, including when kill races exit.
            let _ = child.start_kill();
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _permit = permit;
                    let _ = child.wait().await;
                });
            }
        }
    }
}
fn digest(raw: &[u8]) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, raw))
}
fn read(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let f = std::fs::File::open(path).map_err(|_| err("SBF_FILE_UNREADABLE"))?;
    let meta = f.metadata().map_err(|_| err("SBF_FILE_UNREADABLE"))?;
    if !meta.is_file() || meta.len() > limit {
        return Err(err("SBF_FILE_LIMIT"));
    }
    let mut raw = Vec::new();
    f.take(limit + 1)
        .read_to_end(&mut raw)
        .map_err(|_| err("SBF_FILE_UNREADABLE"))?;
    if raw.len() as u64 > limit {
        return Err(err("SBF_FILE_LIMIT"));
    }
    Ok(raw)
}
fn resolve(root: &Path, path: &str) -> Result<PathBuf> {
    if path.is_empty() || path.len() > 4096 || path.contains('\0') {
        return Err(err("SBF_MANIFEST_PATH"));
    }
    let p = Path::new(path);
    Ok(if p.is_absolute() {
        p.into()
    } else {
        root.join(p)
    })
}
// The constructor thread owns at most two unused code images. Thread-local
// destruction releases them, while engines and active workers retain their own
// Arc. Only already verified Python code is shared; banks, permits, manifests
// and process execution remain per engine. Every load above still reads and
// hashes the source, and reuse revalidates every materialized file as well.
type RuntimeImage = Arc<tempfile::TempDir>;
thread_local! {
    static VERIFIED_RUNTIMES: RefCell<Vec<(String,RuntimeImage)>> = const { RefCell::new(Vec::new()) };
}
fn materialize_verified_runtime(
    source: &Path,
    expected: &BTreeMap<String, String>,
    files: Vec<(PathBuf, Vec<u8>)>,
) -> Result<RuntimeImage> {
    let source_name = source.to_str().ok_or_else(|| err("SBF_RUNTIME_PATH"))?;
    let key = hash(
        &json!({"source":source_name,"files":expected,"workerSha256":digest(WORKER.as_bytes())}),
    )?;
    let cached = VERIFIED_RUNTIMES.with(|images| {
        let mut images = images.borrow_mut();
        let index = images.iter().position(|entry| entry.0 == key)?;
        let entry = images.remove(index);
        let image = entry.1.clone();
        images.push(entry);
        Some(image)
    });
    if let Some(image) = cached {
        // Source bytes were just hashed against every configured digest.
        // Compare the retained image byte-for-byte with that validated input;
        // a second slow debug SHA pass would add constructor latency without
        // providing a stronger check than exact byte equality.
        if files.len() != expected.len() {
            return Err(err("SBF_RUNTIME_CHANGED"));
        }
        for (name, verified_bytes) in &files {
            if read(&image.path().join(name), verified_bytes.len() as u64)
                .map_err(|_| err("SBF_RUNTIME_CHANGED"))?
                != *verified_bytes
            {
                return Err(err("SBF_RUNTIME_CHANGED"));
            }
        }
        if read(&image.path().join("worker.py"), 1024 * 1024)
            .map_err(|_| err("SBF_RUNTIME_CHANGED"))?
            != WORKER.as_bytes()
        {
            return Err(err("SBF_RUNTIME_CHANGED"));
        }
        return Ok(image);
    }
    let image = Arc::new(
        tempfile::Builder::new()
            .prefix("xone-sbf-runtime-")
            .tempdir()
            .map_err(|_| err("SBF_RUNTIME_UNAVAILABLE"))?,
    );
    for (name, bytes) in files {
        let output = image.path().join(name);
        std::fs::create_dir_all(output.parent().ok_or_else(|| err("SBF_RUNTIME_PATH"))?)
            .map_err(|_| err("SBF_RUNTIME_UNAVAILABLE"))?;
        write_runtime_file(&output, &bytes)?;
    }
    write_runtime_file(&image.path().join("worker.py"), WORKER.as_bytes())?;
    VERIFIED_RUNTIMES.with(|images| {
        let mut images = images.borrow_mut();
        images.push((key, image.clone()));
        if images.len() > 2 {
            images.remove(0);
        }
    });
    Ok(image)
}
fn write_runtime_file(path: &Path, bytes: &[u8]) -> Result<()> {
    std::fs::write(path, bytes).map_err(|_| err("SBF_RUNTIME_UNAVAILABLE"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o400))
            .map_err(|_| err("SBF_RUNTIME_UNAVAILABLE"))?;
    }
    Ok(())
}
impl Engine {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = read(path, 1024 * 1024)?;
        let manifest: RuntimeManifest =
            serde_json::from_slice(&raw).map_err(|_| err("SBF_MANIFEST_INVALID"))?;
        if manifest.schema_version != 1
            || !manifest.chain_key.starts_with("solana:")
            || manifest.genesis_hash.is_empty()
            || !(1..=1_400_000).contains(&manifest.max_compute_units)
            || !(100..=15000).contains(&manifest.timeout_ms)
            || !(1..=8).contains(&manifest.concurrency)
            || manifest.banks.len() > 16
            || (manifest.banks.is_empty() && !manifest.rpc_capture)
            || manifest.runtime_files.len() > 128
            || !manifest.runtime_files.contains_key("solders/__init__.py")
            || !manifest.runtime_files.contains_key("typing_extensions.py")
        {
            return Err(err("SBF_MANIFEST_INVALID"));
        }
        xone_domain::validate_chain(&manifest.chain_key)?;
        let root = path.parent().ok_or_else(|| err("SBF_MANIFEST_PATH"))?;
        let python = resolve(root, &manifest.python_executable.path)?
            .canonicalize()
            .map_err(|_| err("SBF_PYTHON_UNAVAILABLE"))?;
        if digest(&read(&python, 16 * 1024 * 1024)?) != manifest.python_executable.sha256 {
            return Err(err("SBF_PYTHON_CHANGED"));
        }
        let source = resolve(root, &manifest.runtime_directory)?
            .canonicalize()
            .map_err(|_| err("SBF_RUNTIME_UNAVAILABLE"))?;
        let mut verified_files = Vec::new();
        let mut total = 0u64;
        for (name, expected) in &manifest.runtime_files {
            let relative = Path::new(name);
            if relative.is_absolute()
                || relative
                    .components()
                    .any(|c| !matches!(c, std::path::Component::Normal(_)))
                || !(name.starts_with("solders/")
                    || name == "typing_extensions.py"
                    || name.starts_with("jsonalias/"))
                || !matches!(
                    relative.extension().and_then(|s| s.to_str()),
                    Some("py" | "pyi" | "so" | "pyd")
                )
            {
                return Err(err("SBF_RUNTIME_PATH"));
            }
            let input = source
                .join(relative)
                .canonicalize()
                .map_err(|_| err("SBF_RUNTIME_UNAVAILABLE"))?;
            if !input.starts_with(&source) {
                return Err(err("SBF_RUNTIME_PATH"));
            }
            let bytes = read(&input, 80 * 1024 * 1024)?;
            total = total
                .checked_add(bytes.len() as u64)
                .ok_or_else(|| err("SBF_RUNTIME_LIMIT"))?;
            if total > 96 * 1024 * 1024 {
                return Err(err("SBF_RUNTIME_LIMIT"));
            }
            if digest(&bytes) != *expected {
                return Err(err("SBF_RUNTIME_CHANGED"));
            }
            verified_files.push((relative.to_path_buf(), bytes));
        }
        let runtime =
            materialize_verified_runtime(&source, &manifest.runtime_files, verified_files)?;
        let mut banks = Vec::new();
        let mut size = 0u64;
        for file in &manifest.banks {
            let bytes = read(&resolve(root, &file.path)?, 16 * 1024 * 1024)?;
            size += bytes.len() as u64;
            if size > 64 * 1024 * 1024 {
                return Err(err("SBF_BANK_LIMIT"));
            }
            if digest(&bytes) != file.sha256 {
                return Err(err("SBF_BANK_CHANGED"));
            }
            let value: Value =
                serde_json::from_slice(&bytes).map_err(|_| err("SBF_BANK_INVALID"))?;
            let pool: Pool = serde_json::from_value(value["pool"].clone())
                .map_err(|_| err("SBF_BANK_INVALID"))?;
            pool.validate()?;
            if pool.chain_key != manifest.chain_key
                || !(xone_domain::meteora::supports_profile(&pool.protocol)
                    || xone_domain::raydium_clmm::supports_classic_profile(&pool.protocol)
                    || xone_domain::orca::supports_swap_profile(&pool.protocol)
                    || pool.protocol == xone_domain::raydium::PROFILE
                    || xone_domain::pump_amm::supports_profile(&pool.protocol)
                    || pool.protocol == xone_domain::pump::PROFILE)
                || value["accounts"].as_object().is_none_or(|m| m.len() > 128)
            {
                return Err(err("SBF_BANK_INVALID"));
            }
            banks.push(Bank {
                pool,
                value,
                sha256: file.sha256.clone(),
            });
        }
        let permits = Arc::new(Semaphore::new(manifest.concurrency));
        Ok(Self {
            manifest,
            manifest_hash: digest(&raw),
            python,
            runtime,
            banks,
            permits,
            admission: std::sync::Mutex::new(()),
        })
    }
    pub fn available(&self, pool: &Pool, genesis: &str) -> bool {
        self.manifest.chain_key == pool.chain_key
            && self.manifest.genesis_hash == genesis
            && (!(xone_domain::orca::supports_swap_profile(&pool.protocol)
                || xone_domain::raydium_clmm::supports_classic_profile(&pool.protocol))
                || self.manifest.max_compute_units >= 1_400_000)
            && (self.banks.iter().any(|b| b.pool == *pool)
                || (self.manifest.rpc_capture
                    && (xone_domain::meteora::supports_profile(&pool.protocol)
                        || xone_domain::raydium_clmm::supports_classic_profile(&pool.protocol)
                        || xone_domain::orca::supports_swap_profile(&pool.protocol)
                        || pool.protocol == xone_domain::raydium::PROFILE
                        || xone_domain::pump_amm::supports_profile(&pool.protocol)
                        || pool.protocol == xone_domain::pump::PROFILE)))
    }
    pub fn uses_rpc_capture(&self) -> bool {
        self.manifest.rpc_capture
    }

    fn verify_interpreter(&self) -> Result<()> {
        if digest(&read(&self.python, 16 * 1024 * 1024)?) != self.manifest.python_executable.sha256
        {
            return Err(err("SBF_PYTHON_CHANGED"));
        }
        Ok(())
    }

    fn spawn_worker(&self) -> Result<Child> {
        Command::new(&self.python)
            .args(["-I", "-S", "-B"])
            .arg(self.runtime.path().join("worker.py"))
            .arg(self.runtime.path())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| err("SBF_WORKER_START_FAILED"))
    }

    // All admission shares the engine's lock. Never take the last permit
    // speculatively, even transiently. Releases can only increase capacity.
    fn try_admit(&self, speculative: bool) -> Option<OwnedSemaphorePermit> {
        // The mutex serializes only the check and acquisition. The semaphore
        // owns all state and remains consistent after a poisoned lock.
        let _guard = self.admission.lock().unwrap_or_else(|e| e.into_inner());
        if speculative && self.permits.available_permits() < 2 {
            return None;
        }
        self.permits.clone().try_acquire_owned().ok()
    }

    /// The caller bounds the whole candidate (including capture) by deadline.
    /// Keep the normal launch path for longer budgets and leave one permit
    /// available for a simulation that already has a validated bank.
    pub fn prestart_candidate(&self, deadline: Instant) -> Result<Option<CandidateWorker>> {
        let now = Instant::now();
        if deadline <= now {
            return Err(err("SIMULATION_TIMEOUT"));
        }
        if !self.manifest.rpc_capture
            || deadline - now > Duration::from_millis(self.manifest.timeout_ms)
        {
            return Ok(None);
        }
        let Some(permit) = self.try_admit(true) else {
            return Ok(None);
        };
        self.verify_interpreter()?;
        Ok(Some(CandidateWorker {
            process: Some((self.spawn_worker()?, permit)),
            deadline,
        }))
    }
    pub fn available_for_allocation(&self, pool: &Pool, route: &[Pool], genesis: &str) -> bool {
        if route.is_empty() {
            return self.available(pool, genesis);
        }
        self.uses_rpc_capture()
            && (2..=8).contains(&route.len())
            && route.first() == Some(pool)
            && route.iter().all(|pool| self.available(pool, genesis))
    }
    pub async fn simulate(
        &self,
        pool: &Pool,
        caller: &str,
        recipient: &str,
        sell: &str,
        buy: &str,
        preparation: &Value,
    ) -> Result<Value> {
        self.simulate_inner(
            pool,
            caller,
            recipient,
            sell,
            buy,
            preparation,
            None,
            None,
            &[],
            false,
            None,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn simulate_captured(
        &self,
        pool: &Pool,
        caller: &str,
        recipient: &str,
        sell: &str,
        buy: &str,
        preparation: &Value,
        capture: &Value,
    ) -> Result<Value> {
        if !self.manifest.rpc_capture {
            return Err(err("SBF_CAPTURE_NOT_ENABLED"));
        }
        self.simulate_inner(
            pool,
            caller,
            recipient,
            sell,
            buy,
            preparation,
            Some(capture),
            None,
            &[],
            false,
            None,
        )
        .await
    }

    pub async fn simulate_route_captured(
        &self,
        pools: &[Pool],
        context: &xone_execution_plan::Context,
        preparation: &Value,
        capture: &Value,
        signed: Option<&str>,
    ) -> Result<Value> {
        self.validate_route_capture(pools, context, preparation, capture)?;
        self.simulate_inner(
            &pools[0],
            &context.caller,
            &context.recipient,
            &context.sell_token,
            &context.buy_token,
            preparation,
            Some(capture),
            signed,
            pools,
            false,
            None,
        )
        .await
    }

    /// Quote candidates may expose a bound instruction failure for ranking.
    /// Transaction preparation and explicit simulation keep their error API.
    pub async fn simulate_candidate_captured(
        &self,
        pool: &Pool,
        route: &[Pool],
        context: &xone_execution_plan::Context,
        preparation: &Value,
        capture: &Value,
    ) -> Result<Value> {
        self.simulate_candidate_with_worker(pool, route, context, preparation, capture, None)
            .await
    }

    pub async fn simulate_candidate_with_worker(
        &self,
        pool: &Pool,
        route: &[Pool],
        context: &xone_execution_plan::Context,
        preparation: &Value,
        capture: &Value,
        worker: Option<CandidateWorker>,
    ) -> Result<Value> {
        if !self.manifest.rpc_capture {
            return Err(err("SBF_CAPTURE_NOT_ENABLED"));
        }
        if !route.is_empty() {
            self.validate_route_capture(route, context, preparation, capture)?;
            if route.first() != Some(pool) {
                return Err(err("SBF_CAPTURE_BINDING_INVALID"));
            }
        }
        self.simulate_inner(
            pool,
            &context.caller,
            &context.recipient,
            &context.sell_token,
            &context.buy_token,
            preparation,
            Some(capture),
            None,
            route,
            true,
            worker,
        )
        .await
    }

    fn validate_route_capture(
        &self,
        pools: &[Pool],
        context: &xone_execution_plan::Context,
        preparation: &Value,
        capture: &Value,
    ) -> Result<()> {
        let rows = preparation["routeLegs"]
            .as_array()
            .ok_or_else(|| err("SBF_PREPARATION_INVALID"))?;
        if !self.manifest.rpc_capture
            || preparation["operation"] != xone_execution_preparation::SOLANA_CLASSIC_ATOMIC_ROUTE
            || !(2..=8).contains(&pools.len())
            || pools.len() != rows.len()
        {
            return Err(err("SBF_PREPARATION_INVALID"));
        }
        let mut seen = BTreeMap::new();
        for (pool, row) in pools.iter().zip(rows) {
            pool.validate()?;
            if !self.available(pool, &self.manifest.genesis_hash) {
                return Err(err("SBF_BANK_NOT_COVERED"));
            }
            let slot = pool
                .raydium_cpmm
                .as_ref()
                .map(|state| state.bank_slot)
                .or_else(|| pool.orca_whirlpool.as_ref().map(|state| state.bank_slot))
                .or_else(|| pool.raydium_clmm.as_ref().map(|state| state.bank_slot));
            if xone_domain::protocols::solana_atomic_swap_program(&pool.protocol).is_none()
                || pool.chain_key != context.chain_key
                || row["poolId"] != pool.pool_id
                || seen
                    .insert(&pool.pool_id, pool)
                    .is_some_and(|original| original != pool)
                || slot != capture["observedSlot"].as_u64()
            {
                return Err(err("SBF_CAPTURE_BINDING_INVALID"));
            }
        }
        Ok(())
    }
    #[allow(clippy::too_many_arguments)]
    pub async fn simulate_signed(
        &self,
        pool: &Pool,
        caller: &str,
        recipient: &str,
        sell: &str,
        buy: &str,
        preparation: &Value,
        capture: Option<&Value>,
        signed: &str,
    ) -> Result<Value> {
        if capture.is_some() && !self.manifest.rpc_capture {
            return Err(err("SBF_CAPTURE_NOT_ENABLED"));
        }
        self.simulate_inner(
            pool,
            caller,
            recipient,
            sell,
            buy,
            preparation,
            capture,
            Some(signed),
            &[],
            false,
            None,
        )
        .await
    }
    #[allow(clippy::too_many_arguments)]
    async fn simulate_inner(
        &self,
        pool: &Pool,
        caller: &str,
        recipient: &str,
        sell: &str,
        buy: &str,
        preparation: &Value,
        capture: Option<&Value>,
        signed: Option<&str>,
        route: &[Pool],
        return_rejection: bool,
        mut worker: Option<CandidateWorker>,
    ) -> Result<Value> {
        let _permit = if worker.is_none() {
            Some(
                self.try_admit(false)
                    .ok_or_else(|| err("SBF_SIMULATION_BUSY"))?,
            )
        } else {
            None
        };
        self.verify_interpreter()?;
        let mut commitment = preparation.clone();
        commitment
            .as_object_mut()
            .ok_or_else(|| err("SBF_PREPARATION_INVALID"))?
            .remove("preparationHash");
        if preparation["preparationHash"].as_str() != Some(hash(&commitment)?.as_str())
            || preparation["ready"] != true
            || preparation["signed"] != false
            || preparation["submitted"] != false
            || (preparation["operation"] == xone_execution_preparation::SOLANA_CLASSIC_ATOMIC_ROUTE)
                != !route.is_empty()
        {
            return Err(err("SBF_PREPARATION_INVALID"));
        }
        let signed_info = signed
            .map(|wire| -> Result<_> {
                let decode = |value: &str| {
                    if value.len() > 1644 {
                        return Err(err("SIGNED_TRANSACTION_INVALID"));
                    }
                    STANDARD
                        .decode(value)
                        .map_err(|_| err("SIGNED_TRANSACTION_INVALID"))
                };
                let unsigned = preparation["unsignedTransaction"]
                    .as_str()
                    .ok_or_else(|| err("SBF_PREPARATION_INVALID"))?;
                verify(&decode(unsigned)?, &decode(wire)?, caller)
            })
            .transpose()?;
        let orca_claim = preparation["operation"] == "ORCA_COLLECT_REWARD";
        let rayclmm_claim = preparation["operation"] == "RAYCLMM_COLLECT_POSITION";
        let claim = orca_claim || rayclmm_claim;
        if claim && signed.is_some() {
            return Err(err("SBF_SIGNED_CLAIM_UNSUPPORTED"));
        }
        if claim
            && (capture.is_none()
                || preparation["authority"] != caller
                || preparation["recipient"] != recipient)
        {
            return Err(err("SBF_PREPARATION_INVALID"));
        }
        let source = preparation[if rayclmm_claim {
            "position"
        } else if orca_claim {
            "rewardVault"
        } else {
            "sourceTokenAccount"
        }]
        .as_str()
        .ok_or_else(|| err("SBF_PREPARATION_INVALID"))?;
        let destination = preparation[if rayclmm_claim {
            "position"
        } else if orca_claim {
            "rewardAccount"
        } else {
            "destinationTokenAccount"
        }]
        .as_str()
        .ok_or_else(|| err("SBF_PREPARATION_INVALID"))?;
        let captured_bank;
        let bank = if let Some(snapshot) = capture {
            pool.validate()?;
            let slot = pool
                .meteora
                .as_ref()
                .map(|m| m.slot)
                .or_else(|| pool.raydium_cpmm.as_ref().map(|r| r.bank_slot))
                .or_else(|| pool.orca_whirlpool.as_ref().map(|r| r.bank_slot))
                .or_else(|| pool.raydium_clmm.as_ref().map(|r| r.bank_slot))
                .or_else(|| pool.pump.as_ref().map(|r| r.slot))
                .ok_or_else(|| err("SBF_BANK_INVALID"))?;
            let expected_hash = hash(snapshot)?;
            if snapshot["schemaVersion"] != 1
                || snapshot["chainKey"] != pool.chain_key
                || snapshot["chainKey"] != self.manifest.chain_key
                || snapshot["genesisHash"] != self.manifest.genesis_hash
                || snapshot["observedSlot"].as_u64() != Some(slot)
                || preparation["observedSlot"] != snapshot["observedSlot"]
                || preparation["accountSnapshot"]["snapshotHash"].as_str()
                    != Some(expected_hash.as_str())
                || preparation["accountSnapshot"]["observedSlot"] != snapshot["observedSlot"]
            {
                return Err(err("SBF_CAPTURE_BINDING_INVALID"));
            }
            let captured = snapshot["accounts"]
                .as_object()
                .filter(|a| !a.is_empty() && a.len() <= 100)
                .ok_or_else(|| err("SBF_BANK_INVALID"))?;
            let mut accounts = serde_json::Map::new();
            let mut absent = Vec::new();
            for (key, value) in captured {
                // System program is the all-zero public key and is valid here.
                if key != "11111111111111111111111111111111" {
                    xone_domain::raydium::validate_pubkey(key)?;
                }
                if value.is_null() {
                    absent.push(key.clone());
                } else {
                    accounts.insert(key.clone(), value.clone());
                }
            }
            captured_bank = Bank {
                pool: pool.clone(),
                sha256: expected_hash,
                value: json!({"pool":pool,"accounts":accounts,"absentAccounts":absent,"rpcCapture":true,"genesis":self.manifest.genesis_hash,"observedSlot":slot}),
            };
            &captured_bank
        } else {
            let candidates = self
                .banks
                .iter()
                .filter(|b| {
                    b.pool == *pool
                        && b.value["accounts"].get(caller).is_some()
                        && (preparation["sourceAccountCreation"] == true
                            || b.value["accounts"].get(source).is_some())
                        && (preparation["accountCreation"] == true
                            || preparation["unwrapDestinationSol"] == true
                            || b.value["accounts"].get(destination).is_some())
                })
                .collect::<Vec<_>>();
            let bank = candidates
                .first()
                .copied()
                .ok_or_else(|| err("SBF_BANK_NOT_COVERED"))?;
            if candidates
                .iter()
                .skip(1)
                .any(|other| other.sha256 != bank.sha256)
            {
                return Err(err("SBF_BANK_AMBIGUOUS"));
            }
            bank
        };
        let mut request = json!({"protocol":PROTOCOL,"bank":bank.value,"preparation":preparation,"caller":caller,"recipient":recipient,"sellToken":sell,"buyToken":buy,"maxComputeUnits":self.manifest.max_compute_units});
        if !route.is_empty() {
            request["bank"]["routePools"] = json!(route);
        }
        if let Some(signed) = signed {
            request["signedTransaction"] = signed.into();
        }
        let bytes = serde_json::to_vec(&request).map_err(|_| err("SBF_PREPARATION_INVALID"))?;
        if bytes.len() > 16 * 1024 * 1024 {
            return Err(err("SBF_WORKER_INPUT_LIMIT"));
        }
        let mut late;
        let (child, budget) = if let Some(worker) = worker.as_mut() {
            worker.validated_child(self)?
        } else {
            late = self.spawn_worker()?;
            (&mut late, Duration::from_millis(self.manifest.timeout_ms))
        };
        let mut input = child
            .stdin
            .take()
            .ok_or_else(|| err("SBF_WORKER_START_FAILED"))?;
        let output = child
            .stdout
            .take()
            .ok_or_else(|| err("SBF_WORKER_START_FAILED"))?;
        let errors = child
            .stderr
            .take()
            .ok_or_else(|| err("SBF_WORKER_START_FAILED"))?;
        let input_progress = AtomicUsize::new(0);
        let output_progress = AtomicUsize::new(0);
        let error_progress = AtomicUsize::new(0);
        let started = Instant::now();
        let operation = async {
            let send = async {
                for chunk in bytes.chunks(8192) {
                    input
                        .write_all(chunk)
                        .await
                        .map_err(|_| err("SBF_WORKER_IO"))?;
                    input_progress.fetch_add(chunk.len(), Ordering::Relaxed);
                }
                drop(input);
                Ok::<(), xone_domain::Error>(())
            };
            let (_, output, errors) = tokio::try_join!(
                send,
                limited_with_progress(output, 512 * 1024, &output_progress),
                limited_with_progress(errors, 64 * 1024, &error_progress)
            )?;
            let status = child.wait().await.map_err(|_| err("SBF_WORKER_IO"))?;
            if !status.success() {
                let _ = errors;
                return Err(err("SBF_WORKER_FAILED"));
            }
            serde_json::from_slice::<Value>(&output).map_err(|_| err("SBF_WORKER_RESPONSE"))
        };
        let value = tokio::time::timeout(budget, operation).await;
        let mut result = match value {
            Ok(Ok(value)) => value,
            Ok(Err(error)) => {
                let exited = child.try_wait().ok().flatten().is_some();
                eprintln!(
                    "{}",
                    worker_failure_diagnostic(
                        &error.0,
                        started.elapsed(),
                        bytes.len(),
                        input_progress.load(Ordering::Relaxed),
                        output_progress.load(Ordering::Relaxed),
                        error_progress.load(Ordering::Relaxed),
                        exited
                    )
                );
                let _ = child.kill().await;
                return Err(error);
            }
            Err(_) => {
                let exited = child.try_wait().ok().flatten().is_some();
                eprintln!(
                    "{}",
                    worker_failure_diagnostic(
                        "SBF_SIMULATION_TIMEOUT",
                        started.elapsed(),
                        bytes.len(),
                        input_progress.load(Ordering::Relaxed),
                        output_progress.load(Ordering::Relaxed),
                        error_progress.load(Ordering::Relaxed),
                        exited
                    )
                );
                let _ = child.kill().await;
                return Err(err("SBF_SIMULATION_TIMEOUT"));
            }
        };
        let reject = return_rejection
            && result["protocol"] == PROTOCOL
            && result["success"] == false
            && result["error"] == "SBF_TRANSACTION_FAILED"
            && result["sourceBankUnchanged"] == true
            && bound_instruction_failure(&result, preparation, self.manifest.max_compute_units)?;
        if !reject
            && (result["protocol"] != PROTOCOL
                || result["success"] != true
                || result["sourceBankUnchanged"] != true)
        {
            return Err(err(result["error"]
                .as_str()
                .unwrap_or("SBF_WORKER_RESPONSE")));
        }
        if !reject
            && result.get("cpmmObservationAccounts")
                != preparation.get("expectedCpmmObservationAccounts")
        {
            return Err(err("SBF_CPMM_OBSERVATION_POST_STATE"));
        }
        let quantities_match = if rayclmm_claim {
            ["fees", "rewards", "postAccounts"]
                .iter()
                .zip(["fees", "rewards", "expectedPostAccounts"])
                .all(|(actual, expected)| result[*actual] == preparation[expected])
        } else if orca_claim {
            [
                "grossReward",
                "netReward",
                "remainingRewardOwed",
                "transferFee",
            ]
            .iter()
            .all(|key| result[*key] == preparation[*key])
        } else {
            result["actualInput"] == preparation["quotedInput"]
                && result["actualOutput"] == preparation["quotedOutput"]
        };
        let route_mismatch = !route.is_empty()
            && (result["routeLegs"] != preparation["routeLegs"]
                || result["routePathEnds"] != preparation["routePathEnds"]
                || result["routeAtaCreations"] != preparation["routeAtaCreations"]
                || result["routeIntermediateBalancesReconciled"] != true);
        let settlement_rejected = !reject && (!quantities_match || route_mismatch);
        if settlement_rejected {
            if !return_rejection {
                return Err(err("SBF_AMOUNT_MISMATCH"));
            }
            let wire = preparation["unsignedTransaction"]
                .as_str()
                .and_then(|wire| STANDARD.decode(wire).ok())
                .ok_or_else(|| err("SBF_REJECTION_BINDING_INVALID"))?;
            if result["transactionSha256"] != digest(&wire)
                || ["actualInput", "actualOutput"].iter().any(|field| {
                    result[*field].as_str().and_then(|amount| amount.parse::<u64>().ok()).is_none()
                })
            {
                return Err(err("SBF_REJECTION_BINDING_INVALID"));
            }
            result["routeMismatch"] = route_mismatch.into();
        }
        result["level"] = if capture.is_some() {
            "RPC_CAPTURE_SBF_SIMULATED"
        } else {
            "LOCAL_SBF_SIMULATED"
        }
        .into();
        if let Some(info) = signed_info {
            if result["signed"] != true
                || result["walletSignature"] != info.signature
                || result["transactionSha256"] != info.transaction_sha256
            {
                return Err(err("SBF_WORKER_RESPONSE"));
            }
            result["messageSha256"] = info.message_sha256.into();
        }
        result["accountSource"] = if capture.is_some() {
            "PREPARATION_RPC_CAPTURE"
        } else {
            "PINNED_LOCAL_BANK"
        }
        .into();
        result["historicalBankVerified"] = false.into();
        result["bankSha256"] = bank.sha256.clone().into();
        result["runtimeManifestSha256"] = self.manifest_hash.clone().into();
        result["workerSha256"] = digest(WORKER.as_bytes()).into();
        result["preparationHash"] = preparation["preparationHash"].clone();
        result["planHash"] = preparation["planHash"].clone();
        result["quoteViewId"] = preparation["quoteViewId"].clone();
        if reject {
            result["level"] = "RPC_CAPTURE_SBF_INSTRUCTION_REJECTED".into();
        } else if settlement_rejected {
            result["level"] = "RPC_CAPTURE_SBF_SETTLEMENT_REJECTED".into();
        }
        result["evidenceHash"] = hash(&result)?.into();
        Ok(result)
    }
}

fn bound_instruction_failure(
    result: &Value,
    preparation: &Value,
    max_compute: u64,
) -> Result<bool> {
    let Some(instruction) = result["nativeError"]
        .as_object()
        .filter(|object| object.len() == 1)
        .and_then(|object| object.get("InstructionError"))
        .and_then(Value::as_array)
    else {
        // Loading or preflight failure is not an observed instruction revert.
        return Ok(false);
    };
    let bad = || err("SBF_REJECTION_BINDING_INVALID");
    let Some(index) = result["failedInstruction"].as_u64() else {
        return Err(bad());
    };
    let units = result["unitsConsumed"].as_u64().ok_or_else(bad)?;
    let wire = preparation["unsignedTransaction"]
        .as_str()
        .ok_or_else(bad)?;
    if wire.len() > 1644
        || instruction.len() != 2
        || instruction[0].as_u64() != Some(index)
        || index > u64::from(u8::MAX)
        || !(instruction[1].as_str().is_some_and(|code| !code.is_empty())
            || instruction[1].as_object().is_some_and(|custom| {
                custom.len() == 1
                    && custom
                        .get("Custom")
                        .and_then(Value::as_u64)
                        .is_some_and(|code| code <= u64::from(u32::MAX))
            }))
        || units == 0
        || units > max_compute
        || result["transactionSha256"] != digest(&STANDARD.decode(wire).map_err(|_| bad())?)
    {
        return Err(bad());
    }
    Ok(true)
}
fn worker_failure_diagnostic(
    error: &str,
    elapsed: Duration,
    request_bytes: usize,
    input_bytes: usize,
    output_bytes: usize,
    stderr_bytes: usize,
    child_exited: bool,
) -> Value {
    json!({"event":"SBF_WORKER_FAILURE","error":error,"elapsedMs":elapsed.as_millis().min(u128::from(u64::MAX)) as u64,"requestBytes":request_bytes,"inputWrittenBytes":input_bytes,"outputReadBytes":output_bytes,"stderrReadBytes":stderr_bytes,"childExited":child_exited})
}
async fn limited_with_progress(
    mut reader: impl AsyncRead + Unpin,
    limit: usize,
    progress: &AtomicUsize,
) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        let count = reader
            .read(&mut buffer)
            .await
            .map_err(|_| err("SBF_WORKER_IO"))?;
        if count == 0 {
            return Ok(output);
        }
        progress.fetch_add(count, Ordering::Relaxed);
        if output.len() + count > limit {
            return Err(err("SBF_WORKER_OUTPUT_LIMIT"));
        }
        output.extend_from_slice(&buffer[..count]);
    }
}

#[cfg(test)]
mod worker_io_tests {
    use super::*;

    #[test]
    fn sbf_digest_matches_sha2_across_padding_and_block_boundaries() {
        use sha2::{Digest, Sha256};

        let worker = WORKER.as_bytes();
        for data in [&[][..], &[0; 55], &[1; 56], &[2; 64], &[3; 65], worker] {
            assert_eq!(digest(data), format!("{:x}", Sha256::digest(data)));
        }
    }

    #[test]
    fn captured_instruction_rejection_binds_the_wire_and_execution() {
        let wire = [1u8; 134];
        let preparation = json!({"unsignedTransaction":STANDARD.encode(wire)});
        let accepted = json!({
            "nativeError":{"InstructionError":[1,{"Custom":17}]},
            "failedInstruction":1,"unitsConsumed":27,"transactionSha256":digest(&wire),
        });
        assert!(bound_instruction_failure(&accepted, &preparation, 100).unwrap());
        for (field, invalid) in [
            ("failedInstruction", json!(2)),
            ("unitsConsumed", json!(0)),
            ("unitsConsumed", json!(101)),
            ("transactionSha256", json!("another transaction")),
        ] {
            let mut conflicting = accepted.clone();
            conflicting[field] = invalid;
            assert_eq!(
                bound_instruction_failure(&conflicting, &preparation, 100)
                    .err()
                    .unwrap()
                    .0,
                "SBF_REJECTION_BINDING_INVALID"
            );
        }
        let loading = json!({"nativeError":"BlockhashNotFound"});
        assert!(!bound_instruction_failure(&loading, &preparation, 100).unwrap());
    }
    #[tokio::test]
    async fn bounded_output_keeps_the_limit_and_counts_observed_bytes() {
        let progress = AtomicUsize::new(0);
        assert_eq!(
            limited_with_progress(&b"original"[..], 8, &progress)
                .await
                .unwrap(),
            b"original"
        );
        assert_eq!(progress.load(Ordering::Relaxed), 8);
        let progress = AtomicUsize::new(0);
        assert_eq!(
            limited_with_progress(&b"oversized"[..], 8, &progress)
                .await
                .unwrap_err()
                .0,
            "SBF_WORKER_OUTPUT_LIMIT"
        );
        assert_eq!(progress.load(Ordering::Relaxed), 9);
    }
    #[test]
    fn failure_diagnostics_contain_counts_not_account_or_transaction_payloads() {
        let result = worker_failure_diagnostic(
            "SBF_SIMULATION_TIMEOUT",
            Duration::from_millis(15001),
            1024,
            512,
            0,
            0,
            false,
        );
        assert_eq!(
            result,
            json!({"event":"SBF_WORKER_FAILURE","error":"SBF_SIMULATION_TIMEOUT","elapsedMs":15001,"requestBytes":1024,"inputWrittenBytes":512,"outputReadBytes":0,"stderrReadBytes":0,"childExited":false})
        );
        assert_eq!(result.as_object().unwrap().len(), 8);
    }
    fn controlled_manifest() -> (tempfile::TempDir, PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        std::fs::create_dir_all(source.join("solders")).unwrap();
        let executable = directory.path().join("python");
        std::fs::write(&executable, b"controlled-executable-identity").unwrap();
        let mut files = BTreeMap::new();
        for (name, data) in [
            ("solders/__init__.py", b"__version__='0.29.0'".as_slice()),
            ("typing_extensions.py", b"# controlled runtime".as_slice()),
        ] {
            std::fs::write(source.join(name), data).unwrap();
            files.insert(name.into(), digest(data));
        }
        let manifest = RuntimeManifest {
            schema_version: 1,
            chain_key: "solana:localnet".into(),
            genesis_hash: "controlled-genesis".into(),
            python_executable: FileRef {
                path: executable.to_str().unwrap().into(),
                sha256: digest(b"controlled-executable-identity"),
            },
            runtime_directory: source.to_str().unwrap().into(),
            runtime_files: files,
            banks: Vec::new(),
            rpc_capture: true,
            max_compute_units: 1_400_000,
            timeout_ms: 15000,
            concurrency: 1,
        };
        let path = directory.path().join("runtime.json");
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        (directory, path)
    }
    #[test]
    fn candidate_prestart_never_borrows_the_last_permit_during_admission() {
        let (_directory, path) = controlled_manifest();
        let mut spec: RuntimeManifest =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        spec.concurrency = 2;
        std::fs::write(&path, serde_json::to_vec(&spec).unwrap()).unwrap();
        let engine = Engine::load(&path).unwrap();
        let gate = std::sync::Barrier::new(2);
        let compete = |speculative| {
            let mut admitted = 0;
            for _ in 0..256 {
                gate.wait();
                let permit = engine.try_admit(speculative);
                admitted += usize::from(permit.is_some());
                gate.wait();
                drop(permit);
            }
            admitted
        };
        std::thread::scope(|scope| {
            let early = scope.spawn(|| compete(true));
            let normal = compete(false);
            early.join().unwrap();
            assert_eq!(normal, 256);
        });
        let early = engine.try_admit(true).unwrap();
        assert!(engine.try_admit(true).is_none());
        let normal = engine.try_admit(false).unwrap();
        assert!(engine.try_admit(false).is_none());
        drop((early, normal));
        assert_eq!(engine.permits.available_permits(), 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn candidate_prestart_respects_capacity_identity_and_cancellation() {
        use std::os::unix::fs::PermissionsExt;
        let (_directory, path) = controlled_manifest();
        let deadline = Instant::now() + Duration::from_secs(10);
        let single = Engine::load(&path).unwrap();
        assert!(single.prestart_candidate(deadline).unwrap().is_none());
        let mut spec = single.manifest.clone();
        let launcher = b"#!/bin/sh\nexec /bin/cat\n";
        std::fs::write(&single.python, launcher).unwrap();
        std::fs::set_permissions(&single.python, std::fs::Permissions::from_mode(0o700)).unwrap();
        spec.python_executable.sha256 = digest(launcher);
        spec.concurrency = 2;
        std::fs::write(&path, serde_json::to_vec(&spec).unwrap()).unwrap();
        let engine = Engine::load(&path).unwrap();
        let other = Engine::load(&path).unwrap();
        assert!(engine
            .prestart_candidate(Instant::now() + Duration::from_secs(60))
            .unwrap()
            .is_none());
        assert!(engine.prestart_candidate(Instant::now()).is_err());
        let mut worker = engine.prestart_candidate(deadline).unwrap().unwrap();
        assert_eq!(engine.permits.available_permits(), 1);
        assert!(engine.prestart_candidate(deadline).unwrap().is_none());
        assert_eq!(
            worker.validated_child(&other).unwrap_err().0,
            "SBF_CAPTURE_BINDING_INVALID"
        );
        let (child, budget) = worker.validated_child(&engine).unwrap();
        assert!(budget <= Duration::from_secs(10));
        assert!(child.try_wait().unwrap().is_none());
        worker.deadline = Instant::now();
        assert_eq!(
            worker.validated_child(&engine).unwrap_err().0,
            "SBF_SIMULATION_TIMEOUT"
        );
        // Abort while the child is still waiting for the first input byte.
        let task = tokio::spawn(async move {
            let _worker = worker;
            std::future::pending::<()>().await;
        });
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let both = tokio::time::timeout(Duration::from_secs(3), engine.permits.acquire_many(2))
            .await
            .unwrap()
            .unwrap();
        drop(both);
        std::fs::write(&engine.python, b"changed").unwrap();
        assert!(matches!(
            engine.prestart_candidate(deadline),
            Err(error) if error.0 == "SBF_PYTHON_CHANGED"
        ));
        assert_eq!(engine.permits.available_permits(), 2);
    }

    #[test]
    fn verified_runtime_code_is_reused_but_engine_limits_remain_distinct() {
        let (_directory, path) = controlled_manifest();
        let first = Engine::load(&path).unwrap();
        let mut manifest: RuntimeManifest =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        manifest.max_compute_units = 200_000;
        manifest.timeout_ms = 100;
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let second = Engine::load(&path).unwrap();
        assert!(Arc::ptr_eq(&first.runtime, &second.runtime));
        assert_ne!(first.manifest_hash, second.manifest_hash);
        assert_eq!(first.manifest.max_compute_units, 1_400_000);
        assert_eq!(second.manifest.max_compute_units, 200_000);
        assert_eq!(first.manifest.timeout_ms, 15000);
        assert_eq!(second.manifest.timeout_ms, 100);
        assert!(!Arc::ptr_eq(&first.permits, &second.permits));
    }
    #[test]
    fn cached_code_does_not_bypass_source_revalidation_or_survive_tampering() {
        let (directory, path) = controlled_manifest();
        let first = Engine::load(&path).unwrap();
        std::fs::write(
            directory.path().join("source/typing_extensions.py"),
            b"changed-source",
        )
        .unwrap();
        assert_eq!(Engine::load(&path).err().unwrap().0, "SBF_RUNTIME_CHANGED");
        std::fs::write(
            directory.path().join("source/typing_extensions.py"),
            b"# controlled runtime",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let worker = first.runtime.path().join("worker.py");
            assert_eq!(
                std::fs::metadata(&worker).unwrap().permissions().mode() & 0o222,
                0
            );
            std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::write(worker, b"changed worker").unwrap();
            assert_eq!(Engine::load(&path).err().unwrap().0, "SBF_RUNTIME_CHANGED");
        }
    }
    #[test]
    fn verified_code_cache_is_bounded_and_eviction_does_not_drop_active_engines() {
        VERIFIED_RUNTIMES.with(|cache| cache.borrow_mut().clear());
        let (_a, pa) = controlled_manifest();
        let first = Engine::load(&pa).unwrap();
        let first_image = first.runtime.path().to_path_buf();
        let (_b, pb) = controlled_manifest();
        let second = Engine::load(&pb).unwrap();
        let (_c, pc) = controlled_manifest();
        let third = Engine::load(&pc).unwrap();
        VERIFIED_RUNTIMES.with(|cache| assert_eq!(cache.borrow().len(), 2));
        assert!(first_image.join("worker.py").is_file());
        assert!(!Arc::ptr_eq(&first.runtime, &second.runtime));
        assert!(!Arc::ptr_eq(&second.runtime, &third.runtime));
        drop(first);
        assert!(!first_image.exists());
    }
}
