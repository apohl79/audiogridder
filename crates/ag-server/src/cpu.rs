//! System CPU load, reported to clients and announced via mDNS.

use parking_lot::Mutex;

static LAST: Mutex<Option<(u64, u64)>> = Mutex::new(None);

#[cfg(target_os = "linux")]
fn read_times() -> Option<(u64, u64)> {
    let s = std::fs::read_to_string("/proc/stat").ok()?;
    let line = s.lines().next()?;
    let v: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
    if v.len() < 4 {
        return None;
    }
    let idle = v[3] + v.get(4).copied().unwrap_or(0);
    let total: u64 = v.iter().sum();
    Some((idle, total))
}

#[cfg(not(target_os = "linux"))]
fn read_times() -> Option<(u64, u64)> {
    None
}

/// CPU usage in percent since the previous call (0 when unknown).
pub fn load() -> f32 {
    let Some((idle, total)) = read_times() else { return 0.0 };
    let mut last = LAST.lock();
    let r = match *last {
        Some((li, lt)) if total > lt => {
            let dt = (total - lt) as f32;
            let di = idle.saturating_sub(li) as f32;
            (100.0 * (1.0 - di / dt)).clamp(0.0, 100.0)
        }
        _ => 0.0,
    };
    *last = Some((idle, total));
    r
}
