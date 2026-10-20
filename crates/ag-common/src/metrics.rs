//! Lightweight runtime statistics: byte meters and duration histograms.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Counts events/bytes and computes a per second rate.
#[derive(Debug)]
pub struct Meter {
    total: AtomicU64,
    window: Mutex<(Instant, u64, f64)>,
}

impl Default for Meter {
    fn default() -> Self {
        Self { total: AtomicU64::new(0), window: Mutex::new((Instant::now(), 0, 0.0)) }
    }
}

impl Meter {
    pub fn increment(&self, n: u64) {
        self.total.fetch_add(n, Ordering::Relaxed);
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Rate per second, recomputed at most once per second.
    pub fn rate(&self) -> f64 {
        let mut w = self.window.lock();
        let el = w.0.elapsed();
        if el >= Duration::from_secs(1) {
            let total = self.total();
            w.2 = (total - w.1) as f64 / el.as_secs_f64();
            w.1 = total;
            w.0 = Instant::now();
        }
        w.2
    }
}

/// Summary of a duration statistic, in milliseconds.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq)]
pub struct Histogram {
    pub count: u64,
    pub min: f64,
    pub max: f64,
    pub avg: f64,
    pub p50: f64,
    pub p95: f64,
}

/// Records durations, keeping a bounded window of samples.
#[derive(Debug, Default)]
pub struct TimeStatistic {
    samples: Mutex<Vec<f64>>,
    count: AtomicU64,
}

const WINDOW: usize = 4096;

impl TimeStatistic {
    pub fn record(&self, d: Duration) {
        let ms = d.as_secs_f64() * 1000.0;
        let mut s = self.samples.lock();
        if s.len() >= WINDOW {
            s.remove(0);
        }
        s.push(ms);
        self.count.fetch_add(1, Ordering::Relaxed);
    }

    /// Runs `f` and records how long it took.
    pub fn time<R>(&self, f: impl FnOnce() -> R) -> R {
        let t = Instant::now();
        let r = f();
        self.record(t.elapsed());
        r
    }

    pub fn histogram(&self) -> Histogram {
        let mut s = self.samples.lock().clone();
        if s.is_empty() {
            return Histogram::default();
        }
        s.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let pct = |p: f64| s[((s.len() - 1) as f64 * p).round() as usize];
        Histogram {
            count: self.count.load(Ordering::Relaxed),
            min: s[0],
            max: s[s.len() - 1],
            avg: s.iter().sum::<f64>() / s.len() as f64,
            p50: pct(0.5),
            p95: pct(0.95),
        }
    }

    pub fn clear(&self) {
        self.samples.lock().clear();
    }
}

/// Process wide registry of named statistics.
#[derive(Default)]
pub struct Registry {
    meters: Mutex<HashMap<String, Arc<Meter>>>,
    times: Mutex<HashMap<String, Arc<TimeStatistic>>>,
}

impl Registry {
    pub fn global() -> &'static Registry {
        static R: std::sync::OnceLock<Registry> = std::sync::OnceLock::new();
        R.get_or_init(Registry::default)
    }

    pub fn meter(&self, name: &str) -> Arc<Meter> {
        self.meters.lock().entry(name.to_string()).or_default().clone()
    }

    pub fn time(&self, name: &str) -> Arc<TimeStatistic> {
        self.times.lock().entry(name.to_string()).or_default().clone()
    }

    pub fn remove_time(&self, name: &str) {
        self.times.lock().remove(name);
    }

    /// Snapshot for statistics windows / logging.
    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            meters: self.meters.lock().iter().map(|(k, m)| (k.clone(), (m.total(), m.rate()))).collect(),
            times: self.times.lock().iter().map(|(k, t)| (k.clone(), t.histogram())).collect(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Snapshot {
    /// name → (total, rate per second)
    pub meters: HashMap<String, (u64, f64)>,
    pub times: HashMap<String, Histogram>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram() {
        let t = TimeStatistic::default();
        for ms in 1..=100 {
            t.record(Duration::from_millis(ms));
        }
        let h = t.histogram();
        assert_eq!(h.count, 100);
        assert!((h.min - 1.0).abs() < 0.01);
        assert!((h.max - 100.0).abs() < 0.01);
        assert!((h.p50 - 50.0).abs() <= 1.0);
        assert!((h.p95 - 95.0).abs() <= 1.0);
    }

    #[test]
    fn meter_and_registry() {
        let m = Registry::global().meter("test.bytes");
        m.increment(10);
        Registry::global().meter("test.bytes").increment(5);
        assert_eq!(m.total(), 15);
        assert!(Registry::global().snapshot().meters.contains_key("test.bytes"));
    }
}
