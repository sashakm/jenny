//! What a client records, and what a scenario reports.

use std::collections::BTreeMap;
use std::time::Duration;

use hdrhistogram::Histogram;
use serde::{Deserialize, Serialize};

/// The highest latency recorded exactly: a minute, in microseconds. Slower requests are
/// recorded as this.
const MAX_LATENCY_US: u64 = 60_000_000;

/// How a request ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// A 2xx, or gRPC's `OK`.
    Ok,
    /// Any other status: an error.
    Status(u16),
    /// A gRPC status other than `OK`, by its canonical name (`FAILED_PRECONDITION`): an
    /// error.
    Code(&'static str),
    /// No response (refused, reset, timed out): an error, with no latency.
    Transport,
}

/// One client's measurements, merged into the scenario's at the end.
pub struct Recorder {
    latency: Histogram<u64>,
    requests: u64,
    ok: u64,
    errors: BTreeMap<String, u64>,
}

impl Default for Recorder {
    fn default() -> Self {
        Self {
            latency: Histogram::new_with_bounds(1, MAX_LATENCY_US, 3)
                .expect("valid histogram bounds"),
            requests: 0,
            ok: 0,
            errors: BTreeMap::new(),
        }
    }
}

impl Recorder {
    /// A request that took `latency` and ended as `outcome`. Every response's latency is
    /// recorded, an error status's too; a transport error has none.
    pub fn record(&mut self, latency: Duration, outcome: Outcome) {
        self.requests += 1;
        let error = match outcome {
            Outcome::Ok => {
                self.ok += 1;
                None
            }
            Outcome::Status(status) => Some(status.to_string()),
            Outcome::Code(code) => Some(code.to_string()),
            Outcome::Transport => Some("transport".to_string()),
        };
        if outcome != Outcome::Transport {
            let us = u64::try_from(latency.as_micros()).unwrap_or(u64::MAX);
            self.latency.saturating_record(us.clamp(1, MAX_LATENCY_US));
        }
        if let Some(error) = error {
            *self.errors.entry(error).or_default() += 1;
        }
    }

    pub fn merge(&mut self, other: &Recorder) {
        self.requests += other.requests;
        self.ok += other.ok;
        self.latency
            .add(&other.latency)
            .expect("histograms of the same bounds");
        for (error, count) in &other.errors {
            *self.errors.entry(error.clone()).or_default() += count;
        }
    }

    /// The scenario's numbers, over a measurement window of `window`.
    pub fn summary(&self, window: Duration) -> Summary {
        let at = |quantile: f64| {
            if self.latency.is_empty() {
                0
            } else {
                self.latency.value_at_quantile(quantile)
            }
        };
        let seconds = window.as_secs_f64();
        Summary {
            requests: self.requests,
            requests_per_second: if seconds > 0.0 {
                self.ok as f64 / seconds
            } else {
                0.0
            },
            latency_us: Latency {
                p50: at(0.50),
                p90: at(0.90),
                p99: at(0.99),
                p99_9: at(0.999),
                max: if self.latency.is_empty() {
                    0
                } else {
                    self.latency.max()
                },
            },
            errors: self.errors.clone(),
        }
    }
}

/// A scenario's numbers, as the report keeps them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    /// Requests started in the measurement window and answered, or failed, since.
    pub requests: u64,
    /// Successful (2xx, or gRPC `OK`) requests per second: errors, fast or not, are not throughput.
    pub requests_per_second: f64,
    pub latency_us: Latency,
    /// Error counts by HTTP status (`"412"`), gRPC status (`"FAILED_PRECONDITION"`), or
    /// `"transport"`.
    pub errors: BTreeMap<String, u64>,
}

impl Summary {
    pub fn error_count(&self) -> u64 {
        self.errors.values().sum()
    }
}

/// Latency percentiles in microseconds, at three significant digits.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Latency {
    pub p50: u64,
    pub p90: u64,
    pub p99: u64,
    pub p99_9: u64,
    pub max: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn micros(us: u64) -> Duration {
        Duration::from_micros(us)
    }

    /// Within the histogram's three significant digits.
    fn close(actual: u64, expected: u64) -> bool {
        actual.abs_diff(expected) <= expected / 500 + 1
    }

    #[test]
    fn merged_recorders_report_percentiles_of_every_sample() {
        // 1..=1000 µs, split across two clients.
        let mut a = Recorder::default();
        let mut b = Recorder::default();
        for us in 1..=1000 {
            let client = if us % 2 == 0 { &mut a } else { &mut b };
            client.record(micros(us), Outcome::Ok);
        }
        a.merge(&b);
        let summary = a.summary(Duration::from_secs(2));
        assert_eq!(summary.requests, 1000);
        assert_eq!(summary.requests_per_second, 500.0);
        let latency = &summary.latency_us;
        assert!(close(latency.p50, 500), "{latency:?}");
        assert!(close(latency.p90, 900), "{latency:?}");
        assert!(close(latency.p99, 990), "{latency:?}");
        assert!(close(latency.p99_9, 999), "{latency:?}");
        assert!(close(latency.max, 1000), "{latency:?}");
        assert!(summary.errors.is_empty());
    }

    #[test]
    fn errors_are_counted_by_status_and_transport_has_no_latency() {
        let mut a = Recorder::default();
        a.record(micros(100), Outcome::Ok);
        a.record(micros(5_000), Outcome::Status(412));
        let mut b = Recorder::default();
        b.record(micros(10), Outcome::Status(412));
        b.record(micros(9_999_999), Outcome::Transport);
        b.record(micros(200), Outcome::Status(503));
        b.record(micros(300), Outcome::Code("FAILED_PRECONDITION"));
        a.record(micros(400), Outcome::Code("FAILED_PRECONDITION"));
        a.merge(&b);
        let summary = a.summary(Duration::from_secs(1));
        assert_eq!(summary.requests, 7);
        assert_eq!(
            summary.errors,
            BTreeMap::from([
                ("412".to_string(), 2),
                ("503".to_string(), 1),
                ("FAILED_PRECONDITION".to_string(), 2),
                ("transport".to_string(), 1)
            ])
        );
        assert_eq!(summary.error_count(), 6);
        // One success in the second: the errors are not throughput.
        assert_eq!(summary.requests_per_second, 1.0);
        // The transport error's ten seconds are not a latency.
        assert!(close(summary.latency_us.max, 5_000));
    }

    #[test]
    fn an_empty_recorder_reports_zeros() {
        let summary = Recorder::default().summary(Duration::ZERO);
        assert_eq!(summary.requests, 0);
        assert_eq!(summary.requests_per_second, 0.0);
        assert_eq!(summary.latency_us.max, 0);
        assert_eq!(summary.latency_us.p50, 0);
    }

    #[test]
    fn latencies_past_a_minute_are_clamped_not_lost() {
        let mut recorder = Recorder::default();
        recorder.record(Duration::from_secs(120), Outcome::Ok);
        let summary = recorder.summary(Duration::from_secs(1));
        assert_eq!(summary.requests, 1);
        assert!(close(summary.latency_us.max, MAX_LATENCY_US));
    }
}
