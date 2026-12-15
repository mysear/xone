//! Optional worker-local path arithmetic timer. No cross-thread counter or
//! clock read in uninstrumented projections, benchmarks and replays.
use std::cell::Cell;
use std::time::{Duration, Instant};

thread_local! {
    static ELAPSED: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// Measure path replays on this thread only. A missing sample means no path
/// was evaluated. Restore a surrounding measurement even if work unwinds.
pub fn measure<T>(work: impl FnOnce() -> T, report: impl FnOnce(Duration)) -> T {
    struct Scope<F: FnOnce(Duration)>(Option<Duration>, Option<F>);
    impl<F: FnOnce(Duration)> Drop for Scope<F> {
        fn drop(&mut self) {
            if let (Some(total), Some(report)) = (ELAPSED.replace(self.0), self.1.take()) {
                if total != Duration::ZERO {
                    report(total);
                }
            }
        }
    }
    let _scope = Scope(ELAPSED.replace(Some(Duration::ZERO)), Some(report));
    work()
}

pub(super) struct Timer(Option<(Duration, Instant)>);

pub(super) fn start() -> Timer {
    // Disable nested timing for recursive route evaluation.
    Timer(ELAPSED.take().map(|total| (total, Instant::now())))
}

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some((total, start)) = self.0 {
            ELAPSED.set(Some(total.saturating_add(start.elapsed())));
        }
    }
}
