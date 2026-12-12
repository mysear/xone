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
}

// Only configured principals occupy memory. Cloned API handles share the
// counters, but unrelated tenants never wait for the same lock.
type Counters = [Mutex<(u64, u64)>; 4];

impl Quotas {
    pub(super) fn new(config: &ConfigSnapshot) -> Self {
        Self {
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
    fn principal(&self, headers: &HeaderMap) -> Result<Admission<'_>> {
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
        let now = now_ms();
        let window = now / RATE_WINDOW_MS;
        if rate.0 != window {
            *rate = (window, 0);
        }
        if rate.1 >= limit {
            self.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
            return Err(HttpError {
                quota_retry_after_secs: Some(quota_retry_after_secs(now)),
                ..failure(err("RATE_LIMITED"))
            });
        }
        rate.1 += 1;
        Ok(())
    }
}
