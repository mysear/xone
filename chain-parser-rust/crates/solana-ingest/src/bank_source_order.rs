//! Rank only configured Yellowstone sessions. A timing sample has no authority
//! to establish ancestry, authenticate a session, or qualify a Bank.
use std::time::{Duration, Instant};

#[derive(Default, Clone)]
struct Sample {
    success: Option<(Instant, Duration)>,
    tried: bool,
}

pub(super) struct SourceOrder(Vec<Sample>);

impl SourceOrder {
    pub(super) fn new(count: usize) -> Self {
        Self(vec![Sample::default(); count])
    }

    pub(super) fn reset(&mut self) {
        for source in &mut self.0 {
            source.tried = false;
        }
    }

    pub(super) fn qualified(&mut self, index: usize, elapsed: Duration) {
        let estimate = self
            .estimate(index)
            .map_or(elapsed, |old| old / 2 + elapsed / 2);
        self.0[index].success = Some((Instant::now(), estimate));
        self.reset();
    }

    fn estimate(&self, index: usize) -> Option<Duration> {
        self.0[index]
            .success
            .filter(|(at, _)| at.elapsed() < Duration::from_secs(300))
            .map(|(_, elapsed)| elapsed)
    }

    // A round never revisits a failed session. When replay candidates run
    // out, the first expired provider gets the existing HEAD_FIRST attempt.
    pub(super) fn next(&mut self, failed: usize, head_first: Option<usize>) -> usize {
        self.0[failed].tried = true;
        if self.0.iter().all(|s| s.tried) {
            self.reset();
            if let Some(first) = head_first {
                return first;
            }
            self.0[failed].tried = true;
        }
        let count = self.0.len();
        (1..count)
            .map(|offset| (failed + offset) % count)
            .filter(|&i| !self.0[i].tried)
            .min_by_key(|&i| self.estimate(i))
            .unwrap_or(failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_unseen_then_choose_fastest_without_repeating_failed_peers() {
        let mut order = SourceOrder::new(4);
        order.qualified(1, Duration::from_secs(2));
        order.qualified(2, Duration::from_secs(1));
        assert_eq!(order.next(0, Some(0)), 3);
        assert_eq!(order.next(3, Some(0)), 2);
        assert_eq!(order.next(2, Some(0)), 1);
        assert_eq!(order.next(1, Some(0)), 0);
        order.qualified(3, Duration::from_secs(3));
        assert_eq!(order.next(0, None), 2);
        assert_eq!(order.next(2, None), 1);
        assert_eq!(order.next(1, None), 3);
    }
}
