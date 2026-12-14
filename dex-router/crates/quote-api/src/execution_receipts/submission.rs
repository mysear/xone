//! Coalesce identical Solana submissions before signed simulation. The journal
//! lock serializes admission with durable reservations, never with async work.
use super::{err, Journal, Receipt, Result, Value};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, OwnedSemaphorePermit, Semaphore};

const MAX_WAITERS: usize = 64;

pub(super) struct Flight {
    // Keep neither caller-controlled strings nor signed bytes in the table.
    identity: [[u8; 32]; 4],
    replies: broadcast::Sender<Result<Value>>,
    _permit: OwnedSemaphorePermit,
}

pub(crate) enum Admission {
    Stored(Box<Receipt>),
    Wait(broadcast::Receiver<Result<Value>>),
    Start(Leader),
}

pub(crate) fn admit(
    journal: &Arc<Mutex<Journal>>,
    permits: &Arc<Semaphore>,
    signature: String,
    quote: &str,
    preparation: &str,
    evidence: &str,
    wire: &[u8],
) -> Result<Admission> {
    let identity: [[u8; 32]; 4] = [
        quote.as_bytes(),
        preparation.as_bytes(),
        evidence.as_bytes(),
        wire,
    ]
    .map(|bytes| Sha256::digest(bytes).into());
    let mut state = journal.lock().map_err(|_| err("RECEIPT_LOCK"))?;
    if let Some(active) = state.submissions.get(&signature) {
        if active.identity[..2] != identity[..2] {
            return Err(err("PREPARATION_QUOTE_MISMATCH"));
        }
        if active.identity[2] != identity[2] {
            return Err(err("INDEPENDENT_SIMULATION_REQUIRED"));
        }
        if active.identity[3] != identity[3] {
            return Err(err("SIGNED_TRANSACTION_INVALID"));
        }
        if active.replies.receiver_count() >= MAX_WAITERS {
            return Err(err("SUBMISSION_BUSY"));
        }
        return Ok(Admission::Wait(active.replies.subscribe()));
    }
    if let Some(existing) = state.get(&signature) {
        return Ok(Admission::Stored(Box::new(existing)));
    }
    // Only live permit holders can create entries. Followers never compete
    // with the original submission for execution capacity.
    let permit = permits
        .clone()
        .try_acquire_owned()
        .map_err(|_| err("RATE_LIMITED"))?;
    state.submissions.insert(
        signature.clone(),
        Flight {
            identity,
            replies: broadcast::Sender::new(1),
            _permit: permit,
        },
    );
    Ok(Admission::Start(Leader {
        journal: journal.clone(),
        signature: Some(signature),
    }))
}

pub(crate) struct Leader {
    journal: Arc<Mutex<Journal>>,
    signature: Option<String>,
}

impl Leader {
    fn release(&mut self) -> Option<broadcast::Sender<Result<Value>>> {
        let key = self.signature.take()?;
        let mut state = self.journal.lock().unwrap_or_else(|e| e.into_inner());
        // Return capacity before another admission or waking any followers.
        state.submissions.remove(&key).map(|flight| flight.replies)
    }

    pub(crate) fn finish(mut self, outcome: Result<Value>) -> Result<Value> {
        if let Some(replies) = self.release().filter(|tx| tx.receiver_count() > 0) {
            // All followers may disconnect before the send.
            let _ = replies.send(outcome.clone());
        }
        outcome
    }
}

impl Drop for Leader {
    fn drop(&mut self) {
        // On cancellation the sender closes without a reply. A follower must
        // never take over a potentially dispatched send. Leave durable state
        // untouched for subsequent explicit lookups by signature.
        drop(self.release());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn waiters_are_bounded_per_signature_and_release_capacity_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Arc::new(Mutex::new(
            Journal::open(&dir.path().join("journal"), 1).unwrap(),
        ));
        let permits = Arc::new(Semaphore::new(1));
        let join = |signature: &str| {
            admit(
                &journal,
                &permits,
                signature.into(),
                "quote",
                "prep",
                "evidence",
                b"wire",
            )
        };
        let Admission::Start(leader) = join("first").unwrap() else {
            panic!()
        };
        assert_eq!(join("other").err(), Some(err("RATE_LIMITED")));
        let wait = || {
            let Admission::Wait(receiver) = join("first").unwrap() else {
                panic!()
            };
            receiver
        };
        let mut pending: Vec<_> = (0..MAX_WAITERS).map(|_| wait()).collect();
        assert_eq!(join("first").err(), Some(err("SUBMISSION_BUSY")));
        drop(pending.pop());
        pending.push(wait());
        let failure = Err(err("PREPARATION_STALE_RPC"));
        assert_eq!(leader.finish(failure.clone()), failure);
        assert_eq!(permits.available_permits(), 1);
        for mut receiver in pending {
            assert_eq!(receiver.recv().await.unwrap(), failure);
        }
        let Admission::Start(retry) = join("first").unwrap() else {
            panic!()
        };
        let mut follower = wait();
        drop(retry);
        assert!(matches!(
            follower.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ));
        assert!(journal.lock().unwrap().submissions.is_empty());
        assert_eq!(permits.available_permits(), 1);
    }
}
