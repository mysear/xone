//! A suspended Router can wait for the one complete Bank already being
//! published. The notification alone never authorizes a read.
use super::*;
use tokio::time::Instant;

fn wait_ms(headers: &HeaderMap) -> Option<u64> {
    let all = headers.get_all("x-xone-wait-bank-ms");
    let mut values = all.iter();
    let raw = values.next()?.to_str().ok()?;
    if values.next().is_some() || raw.len() > 3 || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse().ok().filter(|ms| (1..=100).contains(ms))
}

impl StreamStatus {
    pub(super) fn publishing_bank(&self) -> bool {
        self.session_committed
            && self.last_error.is_empty()
            && self.complete_bank_slot.zip(self.published_bank_slot)
                .is_some_and(|(next, old)| next > old)
            && matches!(
                self.phase.as_str(),
                "ASSEMBLING_UNCERTAIN" | "AWAITING_FINALIZED_WITNESS" |
                "VALIDATING_BANK" | "PUBLISHING_BANK" | "CHECKPOINTING_BANK"
            )
    }

    fn finished_bank(&self, pending: &Self) -> bool {
        self.phase == "LIVE"
            && self.session_committed
            && self.last_error.is_empty()
            && self.session_id == pending.session_id
            && self.source_id == pending.source_id
            && self.wal_generation == pending.wal_generation
            && self.catalog_identity == pending.catalog_identity
            && self.complete_bank_slot == pending.complete_bank_slot
            && self.published_bank_slot == pending.complete_bank_slot
    }
}

impl Parser {
    pub(super) fn cancel_bank_wait(&self, key: &str) {
        if let Some(signal) = self.bank_signals.get(key) {
            signal.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        }
    }

    pub(super) async fn current_after_bank(&self, key: &str, headers: &HeaderMap) -> Result<Snapshot> {
        let Some((ms, signal)) = wait_ms(headers).zip(self.bank_signals.get(key))
            .filter(|_| self.source.is_none() && self.config.config.service.mode == "rpc")
        else {
            return self.checked_current(key).await;
        };
        let deadline = Instant::now()
            + Duration::from_millis(ms.min(self.config.config.journal.request_timeout_ms));
        let mut stop = self.stream_stop.subscribe();
        let mut changed = signal.subscribe();
        let epoch = *changed.borrow_and_update();
        let pending = self.stream_status(key)?;
        if !pending.publishing_bank() {
            return self.checked_current(key).await;
        }
        if *stop.borrow() {
            return Err(err("CHAIN_NOT_READY"));
        }
        tokio::select! {
            biased;
            _ = stop.changed() => return Err(err("CHAIN_NOT_READY")),
            _ = tokio::time::sleep_until(deadline) => return Err(err("CHAIN_NOT_READY")),
            result = changed.changed() => result.map_err(|_| err("CHAIN_NOT_READY"))?,
        }
        let revoked = *changed.borrow() != epoch;
        if Instant::now() >= deadline || revoked || !self.stream_status(key)?.finished_bank(&pending) {
            return Err(err("CHAIN_NOT_READY"));
        }
        let snapshot = self.checked_current(key).await?;
        let revoked = *changed.borrow() != epoch || *stop.borrow();
        if revoked
            || Some(snapshot.reference.block.number_or_slot) != pending.complete_bank_slot
            || !self.stream_status(key)?.finished_bank(&pending)
        {
            return Err(err("CHAIN_NOT_READY"));
        }
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bank_wait_requires_one_bounded_decimal_header() {
        const KEY: &str = "x-xone-wait-bank-ms";
        let mut headers = HeaderMap::new();
        assert_eq!(wait_ms(&headers), None);
        for value in ["", "0", "-1", "+1", "1,2", "101", "1000", "2.5"] {
            headers.insert(KEY, value.parse().unwrap());
            assert_eq!(wait_ms(&headers), None);
        }
        for value in [1, 100] {
            headers.insert(KEY, value.to_string().parse().unwrap());
            assert_eq!(wait_ms(&headers), Some(value));
        }
        headers.append(KEY, "1".parse().unwrap());
        assert_eq!(wait_ms(&headers), None);
    }
}
