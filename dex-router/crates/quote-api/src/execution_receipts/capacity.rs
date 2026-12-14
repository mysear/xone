use super::*;

impl Receipt {
    fn reserved_bytes(&self) -> u64 {
        if !self.occupies_pending() {
            return 0;
        }
        // The immediate send result and a later settlement are separate
        // writes. Only the settlement can carry a block ancestry proof.
        let settlement = (MAX_ENTRY_BYTES + MAX_ANCESTRY_BYTES) as u64;
        if self.state == State::Submitting {
            settlement + MAX_ENTRY_BYTES as u64
        } else {
            settlement
        }
    }
}

impl Journal {
    pub(super) fn check_append_capacity(&self, size: u64, solana: Option<&Receipt>) -> Result<()> {
        let used = self.bytes + size;
        if used > MAX_JOURNAL_BYTES {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }

        // Derive reservations from the latest durable records, including
        // after restart. No other writer sharing this journal may spend them.
        let reserved: u64 = self.records.values().map(Receipt::reserved_bytes).sum();
        let remaining = match solana {
            Some(next) => {
                let previous = self
                    .records
                    .get(&next.signature)
                    .map_or(0, Receipt::reserved_bytes);
                reserved - previous + next.reserved_bytes()
            }
            None => reserved,
        };
        // A legacy journal may already be overcommitted. Permit a result
        // to consume its own reservation without increasing the shortfall.
        if used + remaining > MAX_JOURNAL_BYTES.max(self.bytes + reserved) {
            return Err(err("RECEIPT_JOURNAL_LIMIT"));
        }
        Ok(())
    }
}
