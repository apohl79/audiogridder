//! The plugin "main thread".
//!
//! Plugin APIs (CLAP in particular) require that instantiation, parameter
//! queries, state and GUI calls all happen on one dedicated main thread, and
//! plugins with editors expect the host to pump timers on it. All workers
//! funnel such calls through this executor; audio processing stays on the
//! workers' audio threads.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::ThreadId;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use parking_lot::Mutex;

type Task = Box<dyn FnOnce() + Send>;

/// A periodic callback run on the main thread (e.g. CLAP timer support).
pub struct Timer {
    pub id: u64,
    pub period: Duration,
    next: Instant,
    pub callback: Box<dyn FnMut() + Send>,
}

struct MainThread {
    tx: Sender<Task>,
    id: ThreadId,
    timers: Mutex<Vec<Timer>>,
    idle: Mutex<Vec<(u64, Box<dyn FnMut() + Send>)>>,
}

static MAIN: OnceLock<MainThread> = OnceLock::new();
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn main_thread() -> &'static MainThread {
    MAIN.get_or_init(|| {
        let (tx, rx): (Sender<Task>, Receiver<Task>) = unbounded();
        let (id_tx, id_rx) = bounded(1);
        std::thread::Builder::new()
            .name("plugin-main".into())
            .spawn(move || {
                id_tx.send(std::thread::current().id()).unwrap();
                run_loop(rx);
            })
            .expect("spawn plugin main thread");
        let id = id_rx.recv().unwrap();
        MainThread { tx, id, timers: Mutex::new(Vec::new()), idle: Mutex::new(Vec::new()) }
    })
}

fn run_loop(rx: Receiver<Task>) {
    loop {
        // wake up at least every 10ms to service timers and idle callbacks
        let wait = MAIN
            .get()
            .and_then(|m| m.timers.lock().iter().map(|t| t.next).min())
            .map(|n| n.saturating_duration_since(Instant::now()).min(Duration::from_millis(10)))
            .unwrap_or(Duration::from_millis(10));
        match rx.recv_timeout(wait) {
            Ok(task) => {
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(task)).is_err() {
                    log::error!("panic in plugin main thread task");
                }
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return,
        }
        if let Some(m) = MAIN.get() {
            let now = Instant::now();
            // take the timers out so callbacks may (un)register timers
            let mut timers = std::mem::take(&mut *m.timers.lock());
            for t in timers.iter_mut().filter(|t| t.next <= now) {
                (t.callback)();
                t.next = now + t.period;
            }
            let mut cur = m.timers.lock();
            timers.append(&mut cur);
            *cur = timers;
            drop(cur);
            let mut idle = std::mem::take(&mut *m.idle.lock());
            for (_, f) in idle.iter_mut() {
                f();
            }
            let mut cur = m.idle.lock();
            idle.append(&mut cur);
            *cur = idle;
        }
    }
}

pub fn is_main_thread() -> bool {
    MAIN.get().is_some_and(|m| m.id == std::thread::current().id())
}

/// Runs `f` on the main thread and waits for the result.
pub fn run<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> R {
    if is_main_thread() {
        return f();
    }
    let (tx, rx) = bounded(1);
    main_thread()
        .tx
        .send(Box::new(move || {
            let _ = tx.send(f());
        }))
        .expect("plugin main thread gone");
    rx.recv().expect("plugin main thread task panicked")
}

/// Runs `f` on the main thread without waiting.
pub fn post(f: impl FnOnce() + Send + 'static) {
    let _ = main_thread().tx.send(Box::new(f));
}

pub fn add_timer(period: Duration, callback: impl FnMut() + Send + 'static) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let period = period.max(Duration::from_millis(5));
    main_thread().timers.lock().push(Timer { id, period, next: Instant::now() + period, callback: Box::new(callback) });
    id
}

pub fn remove_timer(id: u64) -> bool {
    let mut t = main_thread().timers.lock();
    let n = t.len();
    t.retain(|t| t.id != id);
    n != t.len()
}

/// Registers a callback that runs on every main loop iteration (~100 Hz).
pub fn add_idle(callback: impl FnMut() + Send + 'static) -> u64 {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    main_thread().idle.lock().push((id, Box::new(callback)));
    id
}

pub fn remove_idle(id: u64) {
    main_thread().idle.lock().retain(|(i, _)| *i != id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn run_on_main_and_timers() {
        assert!(!is_main_thread());
        assert!(run(is_main_thread));
        assert_eq!(run(|| 21 * 2), 42);
        let hits = Arc::new(AtomicUsize::new(0));
        let h = hits.clone();
        let id = add_timer(Duration::from_millis(10), move || {
            h.fetch_add(1, Ordering::Relaxed);
        });
        std::thread::sleep(Duration::from_millis(120));
        assert!(remove_timer(id));
        assert!(hits.load(Ordering::Relaxed) >= 3);
    }
}
