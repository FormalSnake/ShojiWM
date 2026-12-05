//! When an output that keeps failing to render is given up on.
//!
//! A failed frame is dropped and retried: the usual causes (a GPU out of
//! memory while a game holds it, a buffer the driver refused once) pass. An
//! output whose frames have all failed for a while is retired instead of
//! retried forever, and never ends the session.

use std::time::{Duration, Instant};

/// How many failed frames, with no frame in between, before an output is given up on.
pub const SUSTAINED_FAILURES: u32 = 20;
/// How long frames must have kept failing. A failed frame is retried 250ms
/// later at the soonest, so this is met at about the same time as the count;
/// the count keeps a slow trickle of failures from retiring an output whose
/// frames otherwise get through.
pub const SUSTAINED_FOR: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureVerdict {
    Retry,
    Sustained,
}

/// The failures since an output's last good frame.
#[derive(Debug, Default, Clone, Copy)]
pub struct FailureRun {
    first: Option<Instant>,
    count: u32,
}

impl FailureRun {
    pub fn failed(&mut self, now: Instant) -> FailureVerdict {
        let first = *self.first.get_or_insert(now);
        self.count = self.count.saturating_add(1);
        if self.count >= SUSTAINED_FAILURES && now.saturating_duration_since(first) >= SUSTAINED_FOR
        {
            FailureVerdict::Sustained
        } else {
            FailureVerdict::Retry
        }
    }

    pub fn succeeded(&mut self) {
        *self = Self::default();
    }

    pub fn count(&self) -> u32 {
        self.count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_burst_of_failures_is_retried_until_it_has_lasted() {
        let start = Instant::now();
        let mut run = FailureRun::default();
        for frame in 0..100 {
            let now = start + Duration::from_millis(frame * 16);
            assert_eq!(run.failed(now), FailureVerdict::Retry, "frame {frame}");
        }
        assert_eq!(run.failed(start + SUSTAINED_FOR), FailureVerdict::Sustained);
    }

    #[test]
    fn a_few_failures_spread_over_a_long_time_are_retried() {
        let start = Instant::now();
        let mut run = FailureRun::default();
        for minute in 0..(SUSTAINED_FAILURES as u64 - 1) {
            let now = start + Duration::from_secs(60 * minute);
            assert_eq!(run.failed(now), FailureVerdict::Retry);
        }
    }

    #[test]
    fn failures_at_the_retry_backoff_are_sustained_after_five_seconds() {
        let start = Instant::now();
        let mut run = FailureRun::default();
        let mut verdict = FailureVerdict::Retry;
        let mut at = start;
        while verdict == FailureVerdict::Retry {
            verdict = run.failed(at);
            at += Duration::from_millis(250);
        }
        assert_eq!(run.count(), 21);
        assert!(at - start <= SUSTAINED_FOR + Duration::from_millis(500));
    }

    #[test]
    fn a_good_frame_starts_the_count_over() {
        let start = Instant::now();
        let mut run = FailureRun::default();
        for frame in 0..SUSTAINED_FAILURES {
            run.failed(start + Duration::from_millis(u64::from(frame) * 250));
        }
        run.succeeded();
        assert_eq!(run.count(), 0);
        assert_eq!(
            run.failed(start + Duration::from_secs(30)),
            FailureVerdict::Retry
        );
    }
}
