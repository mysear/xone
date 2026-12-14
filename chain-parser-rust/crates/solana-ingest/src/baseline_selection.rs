//! Only a fully validated baseline read teaches us the cost of using a provider.
//! Measurements are local to a running owner and never confer readiness.

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tokio::time::Instant;
use xone_config::Chain;
use xone_domain::{err, Result};

const SAMPLE_TTL: Duration = Duration::from_secs(300);
const FAILURE_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Default)]
struct Provider {
    successful_reads: u64,
    failed_reads: u64,
    last_success: Option<Instant>,
    last_success_us: Option<u64>,
    estimate_us: Option<u64>,
    last_failure: Option<Instant>,
}

impl Provider {
    fn prediction(&self, now: Instant) -> Option<u64> {
        self.last_success
            .filter(|time| now.duration_since(*time) < SAMPLE_TTL)
            .and(self.estimate_us)
    }

    fn cooling(&self, now: Instant) -> bool {
        self.last_failure
            .is_some_and(|time| now.duration_since(time) < FAILURE_COOLDOWN)
    }

    fn success(&mut self, now: Instant, elapsed: Duration) {
        let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.estimate_us = Some(self.prediction(now).map_or(us, |old| old.midpoint(us)));
        self.last_success_us = Some(us);
        self.last_success = Some(now);
        self.last_failure = None;
        self.successful_reads = self.successful_reads.saturating_add(1);
    }
}

struct Samples {
    providers: Vec<Provider>,
    last_selected: Option<usize>,
}

#[derive(Clone, Copy)]
pub(super) enum Budget {
    Equal,
    Observed(Duration),
    ProbeBefore(Duration),
}

impl Budget {
    pub(super) fn deadline(self, start: Instant, end: Instant, equal: Instant) -> Instant {
        let remaining = end.saturating_duration_since(start);
        // Allow 20% jitter without spending the entire remaining window on
        // one source. An exploratory read must leave this same allowance for
        // the fastest measured healthy source behind it.
        let allowance = |cost: Duration| {
            if cost < remaining {
                cost + (cost / 5).min((remaining - cost) / 2)
            } else {
                // The estimate no longer fits. Leave a tenth for fallback.
                remaining - remaining / 10
            }
        };
        match self {
            Self::Equal => equal,
            Self::Observed(cost) => equal.max(start + allowance(cost)),
            Self::ProbeBefore(cost) => equal.min(end - allowance(cost)),
        }
        .min(end)
    }
}

impl Samples {
    fn order(&self, now: Instant) -> Vec<usize> {
        let mut indices: Vec<_> = (0..self.providers.len()).collect();
        // Stable configuration order on a cold start or a tie. Use the next
        // regular read to sample an unseen/expired provider. Failed providers
        // stay eligible as a last resort; never discard a fallback.
        indices.sort_by_key(|&i| {
            let provider = &self.providers[i];
            let prediction = provider.prediction(now);
            let oldest_first = if prediction.is_none() {
                provider.last_failure.or(provider.last_success)
            } else {
                None
            };
            (provider.cooling(now), prediction, oldest_first)
        });
        indices
    }

    fn plan(&self, now: Instant) -> Vec<(usize, Budget)> {
        let order = self.order(now);
        let fastest = order.iter().find_map(|&index| {
            let provider = &self.providers[index];
            provider.prediction(now).filter(|_| !provider.cooling(now))
        });
        order
            .into_iter()
            .map(|index| {
                let provider = &self.providers[index];
                let budget = if provider.cooling(now) {
                    Budget::Equal
                } else if let Some(us) = provider.prediction(now) {
                    Budget::Observed(Duration::from_micros(us))
                } else if let Some(us) = fastest {
                    Budget::ProbeBefore(Duration::from_micros(us))
                } else {
                    Budget::Equal
                };
                (index, budget)
            })
            .collect()
    }
}

pub(crate) struct Selection {
    scope: [u8; 32],
    fingerprints: Vec<String>,
    samples: Mutex<Samples>,
}

// The public reanchor entry may use a temporary set of URLs or pools. Match
// the entire configured scope without retaining additional endpoint strings.
fn scope(chain: &Chain) -> Result<[u8; 32]> {
    let mut digest = Sha256::new();
    serde_json::to_writer(&mut digest, chain).map_err(|_| err("HASH_ENCODING"))?;
    // Runtime-only flag, omitted from the serialized Chain.
    digest.update([u8::from(chain.solana_capture_execution_accounts)]);
    Ok(digest.finalize().into())
}

impl Selection {
    pub(crate) fn new(chain: &Chain) -> Result<Self> {
        Ok(Self {
            scope: scope(chain)?,
            fingerprints: chain
                .rpc_urls
                .iter()
                .map(|url| super::source_fingerprint(url))
                .collect(),
            samples: Mutex::new(Samples {
                providers: chain.rpc_urls.iter().map(|_| Provider::default()).collect(),
                last_selected: None,
            }),
        })
    }

    fn samples(&self) -> Result<MutexGuard<'_, Samples>> {
        self.samples.lock().map_err(|_| err("STATE_LOCK_POISONED"))
    }

    pub(crate) fn matches(&self, chain: &Chain) -> Result<bool> {
        Ok(scope(chain)? == self.scope)
    }

    pub(super) fn plan(&self) -> Result<Vec<(usize, Budget)>> {
        Ok(self.samples()?.plan(Instant::now()))
    }

    pub(crate) fn succeeded(&self, index: usize, elapsed: Duration) -> Result<()> {
        let mut samples = self.samples()?;
        samples.providers[index].success(Instant::now(), elapsed);
        samples.last_selected = Some(index);
        Ok(())
    }

    pub(crate) fn failed(&self, index: usize) -> Result<()> {
        let mut samples = self.samples()?;
        let provider = &mut samples.providers[index];
        provider.failed_reads = provider.failed_reads.saturating_add(1);
        provider.last_failure = Some(Instant::now());
        Ok(())
    }

    pub(crate) fn status(&self) -> Result<Value> {
        let samples = self.samples()?;
        let now = Instant::now();
        let providers: Vec<_> = samples
            .providers
            .iter()
            .zip(&self.fingerprints)
            .map(|(p, id)| {
                json!({
                    "source_sha256": id,
                    "successful_reads": p.successful_reads,
                    "failed_reads": p.failed_reads,
                    "last_success_us": p.last_success_us,
                    "estimated_us": p.prediction(now),
                    "cooling": p.cooling(now),
                })
            })
            .collect();
        Ok(json!({
            "last_selected_sha256": samples.last_selected.map(|index| &self.fingerprints[index]),
            "providers": providers,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promoted_provider_keeps_its_measured_budget_and_a_fallback() {
        let mut samples = Samples {
            providers: vec![Provider::default(), Provider::default()],
            last_selected: None,
        };
        let start = Instant::now();
        let first_slice = |budget: Budget| {
            let equal = start + Duration::from_secs(1);
            let end = start + Duration::from_secs(2);
            budget.deadline(start, end, equal).duration_since(start)
        };
        assert_eq!(
            first_slice(samples.plan(start)[0].1),
            Duration::from_secs(1)
        );
        samples.providers[0].last_failure = Some(start);
        samples.providers[1].success(start, Duration::from_millis(1300));
        let promoted = samples.plan(start)[0];
        assert_eq!(promoted.0, 1);
        assert_eq!(first_slice(promoted.1), Duration::from_millis(1560));
        let retry = start + FAILURE_COOLDOWN;
        let probe = samples.plan(retry)[0];
        assert_eq!(probe.0, 0);
        assert_eq!(first_slice(probe.1), Duration::from_millis(440));
        assert_eq!(
            first_slice(Budget::Observed(Duration::from_millis(1900))),
            Duration::from_millis(1950)
        );
        assert_eq!(
            first_slice(Budget::Observed(Duration::from_secs(3))),
            Duration::from_millis(1800)
        );
        let expired = start + SAMPLE_TTL;
        assert_eq!(
            first_slice(samples.plan(expired)[0].1),
            Duration::from_secs(1)
        );
    }

    #[test]
    fn sample_order_keeps_fallbacks_and_forgets_stale_estimates() {
        let mut samples = Samples {
            providers: (0..3).map(|_| Provider::default()).collect(),
            last_selected: None,
        };
        let start = Instant::now();
        assert_eq!(samples.order(start), [0, 1, 2]);
        samples.providers[0].success(start, Duration::from_micros(100));
        assert_eq!(samples.order(start), [1, 2, 0]);
        assert_eq!(samples.order(start + SAMPLE_TTL), [1, 2, 0]);
        let later = start + Duration::from_secs(1);
        samples.providers[1].success(later, Duration::from_micros(5));
        samples.providers[2].success(later, Duration::from_micros(20));
        assert_eq!(samples.order(later), [1, 2, 0]);
        samples.providers[1].last_failure = Some(later);
        assert_eq!(samples.order(later), [2, 0, 1]);
        assert_eq!(samples.order(later + FAILURE_COOLDOWN), [1, 2, 0]);
        let expired = start + SAMPLE_TTL;
        assert_eq!(samples.order(expired), [0, 1, 2]);
        samples.providers[0].success(expired, Duration::from_micros(20));
        assert_eq!(samples.providers[0].prediction(expired), Some(20));
        assert_eq!(samples.order(expired), [1, 0, 2]);
        samples.providers[0].success(expired, Duration::from_micros(30));
        assert_eq!(samples.providers[0].prediction(expired), Some(25));
        assert_eq!(samples.order(expired), [1, 2, 0]);
    }
}
