use super::*;
use xone_domain::{BlockRef, SnapshotRef};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StatePolicy {
    pub consistency: Consistency,
    pub max_age_blocks: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Consistency {
    Head,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OwnerObservation {
    snapshot_ref: SnapshotRef,
    observed_head: BlockRef,
    observed_at_ms: u64,
}

impl OwnerObservation {
    fn covers(&self, snapshot: &SnapshotRef, now: u64, max_age_ms: u64) -> bool {
        let owner = &self.snapshot_ref;
        let head = &self.observed_head;
        let hash_valid = |hash: &str| {
            if owner.block.chain_key.starts_with("solana:") {
                return xone_domain::raydium::validate_pubkey(hash).is_ok();
            }
            hash.len() == 66
                && hash.starts_with("0x")
                && hash.as_bytes()[2..]
                    .iter()
                    .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
        };
        owner == snapshot
            && head.chain_key == owner.block.chain_key
            && hash_valid(&head.hash)
            && hash_valid(&head.parent_hash)
            && head.number_or_slot >= owner.block.number_or_slot
            && head.timestamp_ms >= owner.block.timestamp_ms
            && (head.number_or_slot > owner.block.number_or_slot || head == &owner.block)
            && (head
                .number_or_slot
                .saturating_sub(owner.block.number_or_slot)
                != 1
                || head.parent_hash == owner.block.hash)
            && self.observed_at_ms <= now.saturating_add(30_000)
            && now.saturating_sub(self.observed_at_ms) <= max_age_ms
            && head.timestamp_ms <= self.observed_at_ms.saturating_add(30_000)
    }
}

impl Api {
    pub(super) async fn quote_with_current_view<F>(
        &self,
        chain: &str,
        wait_for_fresh_state: bool,
        mut quote: impl FnMut(Arc<QuoteView>, Instant) -> F,
    ) -> Result<Value>
    where
        F: std::future::Future<Output = Result<Value>>,
    {
        let deadline =
            Instant::now() + Duration::from_millis(self.config.config.api.quote_timeout_ms);
        let mut view = self.replica.view(chain)?;
        loop {
            let result = quote(view.clone(), deadline).await;
            if !wait_for_fresh_state || !matches!(&result, Err(error) if error.0 == "STATE_TOO_OLD")
            {
                return result;
            }
            let interval =
                Duration::from_millis(self.config.config.journal.poll_interval_ms.clamp(25, 100));
            loop {
                let now = Instant::now();
                if now >= deadline {
                    return result;
                }
                let current = self.replica.view(chain)?;
                if current.view_id != view.view_id {
                    view = current;
                    break;
                }
                tokio::time::sleep_until((now + interval).min(deadline).into()).await;
            }
        }
    }

    pub(super) async fn apply_state_policy(
        &self,
        view: &QuoteView,
        policy: Option<&StatePolicy>,
        deadline: Instant,
        response: &mut Value,
    ) -> Result<()> {
        let Some(policy) = policy else {
            return Ok(());
        };
        let (observation, age) = self
            .state_policy_observation(view, policy, deadline)
            .await?;
        response["statePolicy"] = json!(policy);
        response["observedHead"] = json!(observation.observed_head);
        response["observedAtMs"] = observation.observed_at_ms.into();
        response["stateAgeBlocks"] = age.into();
        response["stateAgeMs"] = now_ms()
            .saturating_sub(view.reference.block.timestamp_ms)
            .into();
        Ok(())
    }

    pub(super) async fn check_cached_state_policy(
        &self,
        view: &QuoteView,
        quote: &Value,
        deadline: Instant,
    ) -> Result<()> {
        if let Some(policy) = quote.get("statePolicy") {
            let policy =
                StatePolicy::deserialize(policy).map_err(|_| err("INVALID_STATE_POLICY"))?;
            self.state_policy_observation(view, &policy, deadline)
                .await?;
        }
        Ok(())
    }

    async fn state_policy_observation(
        &self,
        view: &QuoteView,
        policy: &StatePolicy,
        deadline: Instant,
    ) -> Result<(OwnerObservation, u64)> {
        let observation = self
            .read_policy_head(view, policy.consistency, deadline)
            .await?;
        self.check_view(view)?;
        let age = observation.observed_head.number_or_slot - view.reference.block.number_or_slot;
        if age > policy.max_age_blocks {
            return Err(err("STATE_TOO_OLD"));
        }
        Ok((observation, age))
    }

    async fn read_policy_head(
        &self,
        view: &QuoteView,
        consistency: Consistency,
        deadline: Instant,
    ) -> Result<OwnerObservation> {
        let chain = &view.reference.block.chain_key;
        if !chain.starts_with("evm:") && !chain.starts_with("solana:") {
            return Err(err("QUOTE_HEAD_UNAVAILABLE"));
        }
        let endpoint = match consistency {
            Consistency::Head => "quote-head",
        };
        let paths: Vec<_> = self
            .config
            .config
            .journal
            .source_urls
            .iter()
            .map(|source| {
                format!(
                    "{}/internal/chains/{chain}/{endpoint}",
                    source.trim_end_matches('/')
                )
            })
            .collect();
        let collect = async {
            let mut attempts = stream::iter(paths)
                .map(|path| async move {
                    let bytes = self.fetch_raw_limited(&path, 4096).await.ok()?;
                    serde_json::from_slice::<OwnerObservation>(&bytes).ok()
                })
                .buffer_unordered(4);
            while let Some(result) = attempts.next().await {
                if let Some(observation) = result.filter(|head| {
                    head.covers(
                        &view.reference,
                        now_ms(),
                        self.config.config.routing.max_state_age_ms,
                    )
                }) {
                    return Ok(observation);
                }
            }
            Err(err("QUOTE_HEAD_UNAVAILABLE"))
        };
        tokio::time::timeout_at(deadline.into(), collect)
            .await
            .map_err(|_| err("BUDGET_EXHAUSTED"))?
    }
}
