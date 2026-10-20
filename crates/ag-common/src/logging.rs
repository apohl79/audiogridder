//! Minimal logger writing to stderr and a log file.
//!
//! The level is taken from `AG_LOG` (error, warn, info, debug, trace),
//! defaulting to `info`.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use log::{LevelFilter, Log, Metadata, Record};
use parking_lot::Mutex;

struct Logger {
    file: Option<Mutex<File>>,
    stderr: bool,
    tag: String,
}

fn timestamp() -> String {
    let d = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs();
    let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
    format!("{h:02}:{m:02}:{s:02}.{:03}", d.subsec_millis())
}

impl Log for Logger {
    fn enabled(&self, m: &Metadata) -> bool {
        m.level() <= log::max_level()
    }

    fn log(&self, r: &Record) {
        if !self.enabled(r.metadata()) {
            return;
        }
        let thread = std::thread::current();
        let line = format!(
            "{} {:<5} [{}] [{}] {}\n",
            timestamp(),
            r.level(),
            self.tag,
            thread.name().unwrap_or("-"),
            r.args()
        );
        if self.stderr {
            let _ = std::io::stderr().write_all(line.as_bytes());
        }
        if let Some(f) = &self.file {
            let _ = f.lock().write_all(line.as_bytes());
        }
    }

    fn flush(&self) {
        if let Some(f) = &self.file {
            let _ = f.lock().flush();
        }
    }
}

fn level_from_env() -> LevelFilter {
    match std::env::var("AG_LOG").unwrap_or_default().to_lowercase().as_str() {
        "off" => LevelFilter::Off,
        "error" => LevelFilter::Error,
        "warn" => LevelFilter::Warn,
        "debug" => LevelFilter::Debug,
        "trace" => LevelFilter::Trace,
        _ => LevelFilter::Info,
    }
}

/// Removes old log files, keeping the `keep` most recent ones.
pub fn cleanup(dir: &Path, prefix: &str, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut files: Vec<(SystemTime, PathBuf)> = rd
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(prefix))
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, p) in files.into_iter().skip(keep) {
        let _ = std::fs::remove_file(p);
    }
}

/// Installs the logger. `file_prefix` names the log file in the log directory
/// (`None` = stderr only). Calling it twice is harmless.
pub fn init(tag: &str, file_prefix: Option<&str>, stderr: bool) {
    let file = file_prefix.and_then(|prefix| {
        let dir = crate::defaults::log_dir();
        std::fs::create_dir_all(&dir).ok()?;
        cleanup(&dir, prefix, 10);
        let secs = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let path = dir.join(format!("{prefix}_{secs}_{}.log", std::process::id()));
        OpenOptions::new().create(true).append(true).open(path).ok().map(Mutex::new)
    });
    let logger = Logger { file, stderr, tag: tag.to_string() };
    if log::set_boxed_logger(Box::new(logger)).is_ok() {
        log::set_max_level(level_from_env());
    }
}
