use super::quote_metrics::Mode;
use super::*;
use sha2::{Digest, Sha256};
use xone_config::TenantPolicy;

#[derive(Clone, Copy)]
pub(super) enum Bucket {
    Quote,
    Simulation,
    Internal,
    Peer,
}

pub(super) struct Quotas {
    admin: Counters,
    tenants: BTreeMap<[u8; 32], (String, Counters)>,
    process_modes: Mutex<Window>,
}

// Only configured principals occupy memory. Cloned API handles share the
// counters, but unrelated tenants never wait for the same lock.
type Counters = [Mutex<Window>; 4];

#[derive(Default)]
pub(super) struct Window {
    minute: u64,
    used: u64,
    fast: u64,
    verified: u64,
}

impl Window {
    fn reset(&mut self, minute: u64) {
        if self.minute != minute {
            *self = Self {
                minute,
                ..Self::default()
            };
        }
    }

    fn full(&self, mode: Mode, limits: xone_config::QuoteModeLimits) -> bool {
        match mode {
            Mode::Fast => self.fast >= limits.fast,
            Mode::Verified => self.verified >= limits.verified,
            Mode::Invalid => false,
        }
    }

    fn record(&mut self, mode: Mode) {
        match mode {
            Mode::Fast => self.fast += 1,
            Mode::Verified => self.verified += 1,
            Mode::Invalid => {}
        }
    }
}

impl Quotas {
    pub(super) fn new(config: &ConfigSnapshot) -> Self {
        Self {
            process_modes: Mutex::default(),
            admin: Counters::default(),
            tenants: config
                .config
                .api
                .tenants
                .iter()
                .map(|(id, policy)| {
                    (
                        Sha256::digest(policy.auth_token.as_bytes()).into(),
                        (id.clone(), Counters::default()),
                    )
                })
                .collect(),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Admission<'a> {
    Admin,
    Tenant(&'a Counters, &'a TenantPolicy),
}

impl Admission<'_> {
    pub(super) fn is_admin(self) -> bool {
        matches!(self, Self::Admin)
    }

    pub(super) fn allows_chain(self, chain: &str) -> bool {
        match self {
            Self::Admin => true,
            Self::Tenant(_, policy) => policy.allowed_chains.iter().any(|c| c == chain),
        }
    }

    pub(super) fn allows_mode(self, mode: &str) -> bool {
        match self {
            Self::Admin => true,
            Self::Tenant(_, policy) => policy.allowed_modes.iter().any(|m| m == mode),
        }
    }

    pub(super) fn allows_verification(self, verification: &str) -> bool {
        match self {
            Self::Admin => true,
            Self::Tenant(_, policy) => policy
                .allowed_verifications
                .iter()
                .any(|v| v == verification),
        }
    }

    pub(super) fn allows_source(self, source: &str) -> bool {
        match self {
            Self::Admin => true,
            Self::Tenant(_, policy) => {
                policy.allowed_sources.iter().any(|s| s == source)
                    && policy
                        .allowed_liquidity_sources
                        .iter()
                        .any(|s| s == "local-amm")
            }
        }
    }

    pub(super) fn check_request(
        self,
        chain: &str,
        mode: &str,
        verification: &str,
        constraints: Option<&Constraints>,
    ) -> Result<()> {
        let Self::Tenant(_, policy) = self else {
            return Ok(());
        };
        let sources = &policy.allowed_liquidity_sources;
        if !self.allows_chain(chain)
            || !self.allows_mode(mode)
            || !self.allows_verification(verification)
            || !sources.iter().any(|s| s == "local-amm")
            || constraints
                .and_then(|c| c.allow_sources.as_ref())
                .is_some_and(|requested| requested.iter().any(|s| !sources.contains(s)))
        {
            return Err(err("TENANT_POLICY_DENIED"));
        }
        Ok(())
    }

    // A quote id is not an authorization grant. Check the actual cached
    // view and execution, including entries populated by a different client.
    pub(super) fn check_cached(self, api: &Api, id: &str) -> std::result::Result<(), HttpError> {
        if self.is_admin() {
            return Ok(());
        }
        let selected = load_simulation_quote(api, id)?;
        let response = selected.response();
        let mode = match selected {
            local_simulation::Selection::ExactIn(_) => "EXACT_IN",
            local_simulation::Selection::ExactOut(_) => "EXACT_OUT",
        };
        let verification = match response["verification"]["level"].as_str() {
            Some("VERIFIED") => "VERIFIED",
            Some("INDICATIVE") => "FAST",
            _ => return Err(failure(err("TENANT_POLICY_DENIED"))),
        };
        let chain = &selected.context().chain_key;
        self.check_request(chain, mode, verification, None)
            .map_err(failure)?;
        // A checkpoint may refresh a source label at the same height.
        if !self.allows_source(&selected.view().source)
            || !self.allows_source(&api.replica.view(chain).map_err(failure)?.source)
        {
            return Err(failure(err("TENANT_POLICY_DENIED")));
        }
        Ok(())
    }
}

impl Api {
    pub(super) fn principal(&self, headers: &HeaderMap) -> Result<Admission<'_>> {
        let tenants = &self.config.config.api.tenants;
        if self.config.token.is_empty() && tenants.is_empty() {
            return Ok(Admission::Admin);
        }
        let mut values = headers.get_all("authorization").iter();
        let token = values
            .next()
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .filter(|token| !token.is_empty() && values.next().is_none())
            .ok_or_else(|| err("UNAUTHORIZED"))?;
        if token == self.config.token {
            return Ok(Admission::Admin);
        }
        let key: [u8; 32] = Sha256::digest(token.as_bytes()).into();
        self.quotas
            .tenants
            .get(&key)
            .and_then(|(id, counters)| {
                tenants
                    .get(id)
                    .map(|policy| Admission::Tenant(counters, policy))
            })
            .ok_or_else(|| err("UNAUTHORIZED"))
    }

    // Administrative and signing endpoints remain restricted to the
    // existing service principal even if a tenant can quote the same chain.
    pub(super) fn admit_admin(
        &self,
        headers: &HeaderMap,
        bucket: Bucket,
    ) -> std::result::Result<(), HttpError> {
        match self.principal(headers).map_err(failure)? {
            Admission::Admin => self.charge(Admission::Admin, bucket),
            Admission::Tenant(..) => Err(failure(err("TENANT_POLICY_DENIED"))),
        }
    }

    pub(super) fn admit(
        &self,
        headers: &HeaderMap,
        bucket: Bucket,
    ) -> std::result::Result<Admission<'_>, HttpError> {
        let principal = self.principal(headers).map_err(failure)?;
        self.charge(principal, bucket)?;
        Ok(principal)
    }

    pub(super) fn admit_catalog(
        &self,
        headers: &HeaderMap,
    ) -> std::result::Result<Admission<'_>, HttpError> {
        let principal = self.principal(headers).map_err(failure)?;
        if !principal.is_admin() {
            self.charge(principal, Bucket::Quote)?;
        }
        Ok(principal)
    }

    pub(super) fn charge(
        &self,
        principal: Admission<'_>,
        bucket: Bucket,
    ) -> std::result::Result<(), HttpError> {
        self.charge_with_mode(principal, bucket, None)
    }

    pub(super) fn charge_with_mode(
        &self,
        principal: Admission<'_>,
        bucket: Bucket,
        mode: Option<Mode>,
    ) -> std::result::Result<(), HttpError> {
        let (counters, limit) = match principal {
            Admission::Admin => (
                &self.quotas.admin,
                self.config.config.api.requests_per_minute,
            ),
            Admission::Tenant(counters, policy) => {
                let limit = match bucket {
                    Bucket::Quote => policy.quote_requests_per_minute,
                    Bucket::Simulation => policy.simulation_requests_per_minute,
                    Bucket::Internal | Bucket::Peer => {
                        return Err(failure(err("TENANT_POLICY_DENIED")))
                    }
                };
                (counters, limit)
            }
        };
        let mut rate = counters[bucket as usize]
            .lock()
            .map_err(|_| failure(err("RATE_LOCK")))?;
        // Always acquire the principal first. Check every applicable limit
        // before consuming any quota, including the shared legacy allowance.
        let process_limits = self.config.config.api.quote_mode_requests_per_minute;
        let mut process = mode
            .zip(process_limits)
            .map(|(mode, limits)| {
                self.quotas
                    .process_modes
                    .lock()
                    .map(|window| (window, mode, limits))
                    .map_err(|_| failure(err("RATE_LOCK")))
            })
            .transpose()?;
        let now = now_ms();
        let window = now / RATE_WINDOW_MS;
        rate.reset(window);
        let tenant_full = match principal {
            Admission::Admin => false,
            Admission::Tenant(_, policy) => mode
                .zip(policy.quote_mode_requests_per_minute)
                .is_some_and(|(mode, limits)| rate.full(mode, limits)),
        };
        let process_full = process.as_mut().is_some_and(|(counter, mode, limits)| {
            counter.reset(window);
            counter.full(*mode, *limits)
        });
        if rate.used >= limit || tenant_full || process_full {
            self.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
            return Err(HttpError {
                quota_retry_after_secs: Some(quota_retry_after_secs(now)),
                ..failure(err("RATE_LIMITED"))
            });
        }
        rate.used += 1;
        if let Some(mode) = mode {
            rate.record(mode);
        }
        if let Some((mut counter, mode, _)) = process {
            counter.record(mode);
        }
        Ok(())
    }
}
