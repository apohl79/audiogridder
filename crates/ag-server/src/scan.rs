//! Plugin discovery.
//!
//! Each bundle is scanned in a child process (`audiogridder-server scan
//! <path>`), so a plugin crashing while being instantiated cannot take the
//! server down. Bundles that crash or time out are blocklisted; results are
//! cached and bundles are only rescanned when their modification time
//! changes.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use ag_protocol::types::PluginDescription;
use serde::{Deserialize, Serialize};

use crate::config::ServerConfig;
use crate::processor::{clap, lv2, vst3};

/// The plugin cache file.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginCache {
    /// bundle path → scan result
    pub bundles: BTreeMap<PathBuf, CachedBundle>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CachedBundle {
    pub mtime: u64,
    pub plugins: Vec<PluginDescription>,
}

impl PluginCache {
    pub fn load(id: i32) -> Self {
        ag_common::config::load(&ag_common::defaults::known_plugins_file(id))
    }

    pub fn save(&self, id: i32) -> std::io::Result<()> {
        ag_common::config::save(&ag_common::defaults::known_plugins_file(id), self)
    }

    pub fn plugins(&self) -> Vec<PluginDescription> {
        let mut seen = HashSet::new();
        self.bundles.values().flat_map(|b| b.plugins.iter().cloned()).filter(|p| seen.insert(p.id.clone())).collect()
    }

    /// plugin id → bundle
    pub fn paths(&self) -> HashMap<String, PathBuf> {
        self.bundles.iter().flat_map(|(path, b)| b.plugins.iter().map(move |p| (p.id.clone(), path.clone()))).collect()
    }
}

/// Bundles that crashed or hung during a scan.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Blocklist {
    pub bundles: BTreeMap<PathBuf, String>,
}

impl Blocklist {
    pub fn load(id: i32) -> Self {
        ag_common::config::load(&ag_common::defaults::scan_blocklist_file(id))
    }

    pub fn save(&self, id: i32) -> std::io::Result<()> {
        ag_common::config::save(&ag_common::defaults::scan_blocklist_file(id), self)
    }
}

pub fn mtime(path: &Path) -> u64 {
    // an LV2 bundle changes when its description changes
    let manifest = path.join("manifest.ttl");
    if manifest.is_file() {
        return mtime_of(path).max(mtime_of(&manifest));
    }
    mtime_of(path)
}

fn mtime_of(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// How bundles get scanned.
#[derive(Debug, Clone)]
pub enum Scanner {
    /// Spawn `<exe> scan <path>` and read JSON from its stdout.
    Process(PathBuf),
    /// Scan inside this process (tests, or when no executable is available).
    InProcess,
}

impl Scanner {
    pub fn current_exe() -> Self {
        std::env::current_exe().map(Scanner::Process).unwrap_or(Scanner::InProcess)
    }

    fn scan(&self, path: &Path, timeout: Duration) -> Result<Vec<PluginDescription>, String> {
        match self {
            Scanner::InProcess => scan_file(path),
            Scanner::Process(exe) => scan_in_child(exe, path, timeout),
        }
    }
}

fn scan_in_child(exe: &Path, path: &Path, timeout: Duration) -> Result<Vec<PluginDescription>, String> {
    let mut child = Command::new(exe)
        .arg(ag_common::defaults::SCAN_CMD)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn scanner: {e}"))?;
    let mut stdout = child.stdout.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if start.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timeout after {}s", timeout.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let out = reader.join().unwrap_or_default();
    if !status.success() {
        return Err(format!("scanner exited with {status}"));
    }
    let line = out.lines().rev().find(|l| l.starts_with('{') || l.starts_with('[')).unwrap_or("");
    let res: ScanOutput = serde_json::from_str(line).map_err(|e| format!("invalid scanner output: {e}"))?;
    match res {
        ScanOutput { error: Some(e), .. } => Err(e),
        ScanOutput { plugins, .. } => Ok(plugins),
    }
}

/// What `audiogridder-server scan` prints.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ScanOutput {
    pub plugins: Vec<PluginDescription>,
    pub error: Option<String>,
}

/// Scans a bundle with the host matching its extension.
pub fn scan_file(path: &Path) -> Result<Vec<PluginDescription>, String> {
    match path.extension().map(|e| e.to_string_lossy().to_lowercase()).as_deref() {
        Some("clap") => clap::scan_file(path),
        Some("vst3") => vst3::scan_file(path),
        _ if path.join("manifest.ttl").is_file() => lv2::scan_file(path),
        _ => Err(format!("unknown plugin format: {}", path.display())),
    }
}

/// Entry point of the `scan` sub command.
pub fn run_scan_command(path: &Path) -> i32 {
    let out = match scan_file(path) {
        Ok(plugins) => ScanOutput { plugins, error: None },
        Err(e) => ScanOutput { plugins: vec![], error: Some(e) },
    };
    println!("{}", serde_json::to_string(&out).unwrap());
    0
}

#[derive(Debug, Default, Clone)]
pub struct ScanReport {
    pub scanned: usize,
    pub cached: usize,
    pub failed: Vec<(PathBuf, String)>,
    pub skipped_blocklisted: usize,
}

/// Scans all configured folders, updating `cache` and `blocklist`.
pub fn scan(
    cfg: &ServerConfig,
    cache: &mut PluginCache,
    blocklist: &mut Blocklist,
    scanner: &Scanner,
    progress: &(dyn Fn(&Path) + Sync),
) -> ScanReport {
    let mut report = ScanReport::default();
    let mut bundles = Vec::new();
    if cfg.enable_clap {
        bundles.extend(clap::find_bundles(&cfg.clap_search_paths()));
    }
    if cfg.enable_vst3 {
        bundles.extend(vst3::find_bundles(&cfg.vst3_search_paths()));
    }
    if cfg.enable_lv2 {
        bundles.extend(lv2::find_bundles(&cfg.lv2_search_paths()));
    }
    let present: HashSet<_> = bundles.iter().cloned().collect();
    cache.bundles.retain(|p, _| present.contains(p));

    let todo: Vec<PathBuf> = bundles
        .into_iter()
        .filter(|p| {
            if blocklist.bundles.contains_key(p) {
                report.skipped_blocklisted += 1;
                return false;
            }
            match cache.bundles.get(p) {
                Some(c) if c.mtime == mtime(p) => {
                    report.cached += 1;
                    false
                }
                _ => true,
            }
        })
        .collect();

    let timeout = Duration::from_secs(cfg.scan_timeout_secs.max(1));
    let workers = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(8);
    let results: Vec<(PathBuf, Result<Vec<PluginDescription>, String>)> = std::thread::scope(|s| {
        let chunks: Vec<Vec<PathBuf>> = (0..workers).map(|w| todo.iter().skip(w).step_by(workers).cloned().collect()).collect();
        let handles: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                s.spawn(move || {
                    chunk
                        .into_iter()
                        .map(|p| {
                            progress(&p);
                            let r = scanner.scan(&p, timeout);
                            (p, r)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
    });

    for (path, res) in results {
        match res {
            Ok(plugins) => {
                report.scanned += 1;
                log::info!("scanned {}: {} plugin(s)", path.display(), plugins.len());
                cache.bundles.insert(path.clone(), CachedBundle { mtime: mtime(&path), plugins });
            }
            Err(e) => {
                log::warn!("scan of {} failed: {e}", path.display());
                blocklist.bundles.insert(path.clone(), e.clone());
                report.failed.push((path, e));
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_paths_and_dedup() {
        let mut c = PluginCache::default();
        let p = |id: &str| PluginDescription { id: id.into(), ..Default::default() };
        c.bundles.insert("/a.clap".into(), CachedBundle { mtime: 1, plugins: vec![p("clap:a"), p("clap:b")] });
        c.bundles.insert("/b.clap".into(), CachedBundle { mtime: 1, plugins: vec![p("clap:b")] });
        assert_eq!(c.plugins().len(), 2);
        let paths = c.paths();
        assert_eq!(paths["clap:a"], PathBuf::from("/a.clap"));
    }

    #[test]
    fn missing_scanner_binary_fails_cleanly() {
        let r = scan_in_child(Path::new("/nonexistent/scanner"), Path::new("/x.clap"), Duration::from_secs(1));
        assert!(r.is_err());
        assert!(scan_file(Path::new("/x.unknown")).is_err());
    }
}
