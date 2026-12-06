//! The master listener: handshakes, workers and sandboxes.

use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use ag_common::ServerInfo;
use ag_common::defaults;
use ag_common::discovery::Announcer;
use ag_protocol::stream::Listener;
use ag_protocol::types::ServerLoad;
use ag_protocol::{HandshakeRequest, HandshakeResponse, Stream};
use parking_lot::{Mutex, RwLock};

use crate::config::{SandboxMode, ServerConfig};
use crate::processor::clap::ClapFactory;
use crate::processor::lv2::Lv2Factory;
use crate::processor::vst3::Vst3Factory;
use crate::recents::Recents;
use crate::registry::PluginRegistry;
use crate::scan::{self, Blocklist, PluginCache, ScanReport, Scanner};
use crate::worker::Worker;

/// State shared by the master loop, workers and the CLI.
pub struct ServerContext {
    cfg: RwLock<ServerConfig>,
    pub registry: Arc<PluginRegistry>,
    pub clap: Arc<ClapFactory>,
    pub vst3: Arc<Vst3Factory>,
    pub lv2: Arc<Lv2Factory>,
    pub recents: Mutex<Recents>,
    pub scanner: Scanner,
    /// The executable used for sandboxes (`None` = sandboxing unavailable).
    pub exe: Option<PathBuf>,
    /// Write caches/recents to disk.
    pub persist: bool,
    shutdown: AtomicBool,
    restart: AtomicBool,
    scanning: AtomicBool,
    workers: AtomicUsize,
    sandboxes: Mutex<Vec<Child>>,
}

impl ServerContext {
    pub fn new(cfg: ServerConfig, scanner: Scanner, exe: Option<PathBuf>, persist: bool) -> Arc<Self> {
        let clap = Arc::new(ClapFactory::new());
        let vst3 = Arc::new(Vst3Factory::new());
        let lv2 = Arc::new(Lv2Factory::new());
        let registry = Arc::new(PluginRegistry::new(vec![Box::new(clap.clone()), Box::new(vst3.clone()), Box::new(lv2.clone())]));
        let recents = if persist { Recents::load(cfg.id) } else { Recents::default() };
        Arc::new(Self {
            cfg: RwLock::new(cfg),
            registry,
            clap,
            vst3,
            lv2,
            recents: Mutex::new(recents),
            scanner,
            exe,
            persist,
            shutdown: AtomicBool::new(false),
            restart: AtomicBool::new(false),
            scanning: AtomicBool::new(false),
            workers: AtomicUsize::new(0),
            sandboxes: Mutex::new(Vec::new()),
        })
    }

    pub fn config(&self) -> ServerConfig {
        self.cfg.read().clone()
    }

    pub fn update_config(&self, f: impl FnOnce(&mut ServerConfig)) {
        let mut c = self.cfg.write();
        f(&mut c);
        if self.persist {
            if let Err(e) = c.save() {
                log::error!("failed to save config: {e}");
            }
        }
    }

    /// Loads the plugin cache and optionally scans for new plugins.
    pub fn load_plugins(&self, do_scan: bool, wipe: bool) -> ScanReport {
        let cfg = self.config();
        let mut cache = if self.persist && !wipe { PluginCache::load(cfg.id) } else { PluginCache::default() };
        let mut block = if self.persist && !wipe { Blocklist::load(cfg.id) } else { Blocklist::default() };
        let report = if do_scan {
            self.scanning.store(true, Ordering::SeqCst);
            let r = scan::scan(&cfg, &mut cache, &mut block, &self.scanner, &|p| log::info!("scanning {}", p.display()));
            self.scanning.store(false, Ordering::SeqCst);
            if self.persist {
                let _ = cache.save(cfg.id);
                let _ = block.save(cfg.id);
            }
            r
        } else {
            ScanReport::default()
        };
        self.clap.set_paths(cache.paths());
        self.vst3.set_paths(cache.paths());
        self.lv2.set_paths(cache.paths());
        self.registry.set_plugins(cache.plugins());
        log::info!("{} plugins available", self.registry.plugins().len());
        report
    }

    pub fn rescan_async(self: &Arc<Self>, wipe: bool) {
        if self.scanning.swap(true, Ordering::SeqCst) {
            return;
        }
        let me = self.clone();
        std::thread::spawn(move || {
            me.load_plugins(true, wipe);
        });
    }

    pub fn is_scanning(&self) -> bool {
        self.scanning.load(Ordering::SeqCst)
    }

    pub fn add_recent(&self, host: &str, id: &str) {
        let max = self.cfg.read().num_recents;
        let mut r = self.recents.lock();
        r.add(host, id, max);
        if self.persist {
            let _ = r.save(self.cfg.read().id);
        }
    }

    pub fn load(&self) -> ServerLoad {
        ServerLoad { cpu: crate::cpu::load(), workers: self.workers.load(Ordering::Relaxed) as i32 }
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        for mut c in self.sandboxes.lock().drain(..) {
            let _ = c.kill();
            let _ = c.wait();
        }
    }

    pub fn is_shutting_down(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub fn request_restart(&self) {
        log::info!("restart requested");
        self.restart.store(true, Ordering::SeqCst);
        self.shutdown.store(true, Ordering::SeqCst);
    }

    pub fn restart_requested(&self) -> bool {
        self.restart.load(Ordering::SeqCst)
    }

    pub fn num_workers(&self) -> usize {
        self.workers.load(Ordering::Relaxed)
    }

    fn reap_sandboxes(&self) {
        self.sandboxes.lock().retain_mut(|c| matches!(c.try_wait(), Ok(None)));
    }
}

/// Creates the listener a worker waits on for the client's connections.
/// Returns the listener and the number to send to the client (TCP port or
/// local socket number).
pub fn create_worker_listener(cfg: &ServerConfig, local: bool) -> std::io::Result<(Listener, u16)> {
    #[cfg(unix)]
    if local {
        for n in cfg.worker_port..=cfg.worker_port_max {
            let path = defaults::worker_socket(cfg.id, n);
            if path.exists() {
                continue;
            }
            if let Ok(l) = Listener::bind_unix(&path) {
                return Ok((l, n));
            }
        }
        return Err(std::io::Error::other("no free local worker socket"));
    }
    let _ = local;
    let mut last = None;
    for port in cfg.worker_port..=cfg.worker_port_max {
        match Listener::bind_tcp(&cfg.host, port) {
            Ok(l) => {
                let p = l.local_port().unwrap_or(port);
                return Ok((l, p));
            }
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no worker port available")))
}

pub struct Server {
    ctx: Arc<ServerContext>,
    master: Listener,
    local: Option<Listener>,
    announcer: Option<Announcer>,
}

impl Server {
    /// Binds the master port (and the local socket in local mode).
    pub fn bind(ctx: Arc<ServerContext>) -> std::io::Result<Self> {
        let cfg = ctx.config();
        let master = Listener::bind_tcp(&cfg.host, cfg.port())?;
        let local = if cfg.local_mode && defaults::local_sockets_supported() {
            #[cfg(unix)]
            {
                match Listener::bind_unix(defaults::server_socket(cfg.id)) {
                    Ok(l) => Some(l),
                    Err(e) => {
                        log::warn!("failed to create local listener: {e}");
                        None
                    }
                }
            }
            #[cfg(not(unix))]
            None
        } else {
            None
        };
        let announcer = if cfg.announce {
            let info = ServerInfo {
                host: String::new(),
                id: cfg.id,
                name: cfg.name.clone(),
                uuid: cfg.uuid.clone(),
                load: 0.0,
                local_mode: local.is_some(),
                version: env!("CARGO_PKG_VERSION").into(),
            };
            match Announcer::start(info) {
                Ok(a) => Some(a),
                Err(e) => {
                    log::warn!("mDNS announcement failed: {e}");
                    None
                }
            }
        } else {
            None
        };
        log::info!("server started: ID={} PORT={} NAME={}", cfg.id, cfg.port(), cfg.name);
        Ok(Self { ctx, master, local, announcer })
    }

    pub fn port(&self) -> u16 {
        self.master.local_port().unwrap_or(0)
    }

    pub fn context(&self) -> &Arc<ServerContext> {
        &self.ctx
    }

    /// Accepts clients until the context is shut down.
    pub fn run(&self) {
        let mut ticks = 0u32;
        while !self.ctx.is_shutting_down() {
            let mut client = None;
            if let Some(l) = &self.local {
                if let Some(s) = l.accept(Duration::from_millis(50), || self.ctx.is_shutting_down()) {
                    client = Some((s, true));
                }
            }
            if client.is_none() {
                if let Some(s) = self.master.accept(Duration::from_millis(100), || self.ctx.is_shutting_down()) {
                    client = Some((s, false));
                }
            }
            if let Some((stream, local)) = client {
                let ctx = self.ctx.clone();
                std::thread::Builder::new().name("handshake".into()).spawn(move || handle_client(ctx, stream, local)).ok();
            }
            ticks += 1;
            if ticks % 50 == 0 {
                self.ctx.reap_sandboxes();
                if let Some(a) = &self.announcer {
                    a.set_load(self.ctx.load().cpu);
                }
            }
        }
        log::info!("server stopped");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.ctx.shutdown();
    }
}

fn handle_client(ctx: Arc<ServerContext>, mut stream: Stream, local: bool) {
    let host = stream.peer_host();
    let req = match HandshakeRequest::read(&mut stream, Duration::from_secs(2)).and_then(|r| r.validate().map(|_| r)) {
        Ok(r) => r,
        Err(e) => {
            log::warn!("handshake with {host} failed: {e}");
            return;
        }
    };
    log::info!(
        "new client {host}: id={:x} in={} out={} sc={} rate={} block={}",
        req.client_id,
        req.channels_in,
        req.channels_out,
        req.channels_sc,
        req.sample_rate,
        req.samples_per_block
    );
    let cfg = ctx.config();
    let sandbox = cfg.sandbox_mode == SandboxMode::Chain && ctx.exe.is_some();
    let mut resp_flags = 0;
    if local {
        resp_flags |= HandshakeResponse::LOCAL_MODE;
    }
    if sandbox {
        match spawn_sandbox(&ctx, &req, local, &host) {
            Ok((child, port)) => {
                ctx.sandboxes.lock().push(child);
                let resp =
                    HandshakeResponse { flags: resp_flags | HandshakeResponse::SANDBOX_ENABLED, ..HandshakeResponse::new(port as i32) };
                if let Err(e) = resp.send(&mut stream) {
                    log::warn!("failed to send handshake response: {e}");
                }
            }
            Err(e) => log::error!("failed to start sandbox: {e}"),
        }
        return;
    }
    let (listener, port) = match create_worker_listener(&cfg, local) {
        Ok(x) => x,
        Err(e) => {
            log::error!("failed to create worker listener: {e}");
            return;
        }
    };
    let resp = HandshakeResponse { flags: resp_flags, ..HandshakeResponse::new(port as i32) };
    if let Err(e) = resp.send(&mut stream) {
        log::warn!("failed to send handshake response: {e}");
        return;
    }
    drop(stream);
    ctx.workers.fetch_add(1, Ordering::Relaxed);
    Worker::new(req, ctx.clone(), host).run(listener);
    ctx.workers.fetch_sub(1, Ordering::Relaxed);
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok()).collect()
}

/// Starts a sandbox process for one client and waits for its worker port.
fn spawn_sandbox(ctx: &ServerContext, req: &HandshakeRequest, local: bool, host: &str) -> Result<(Child, u16), String> {
    let exe = ctx.exe.as_ref().ok_or("no executable for sandboxes")?;
    let cfg = ctx.config();
    let mut child = Command::new(exe)
        .arg(defaults::SANDBOX_CMD)
        .args(["--id", &cfg.id.to_string()])
        .args(["--client", host])
        .args(["--handshake", &hex(&req.encode())])
        .args(if local { vec!["--local"] } else { vec![] })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("spawn: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        let mut lines = BufReader::new(stdout).lines();
        let port = lines.by_ref().map_while(Result::ok).find_map(|l| l.strip_prefix("PORT ").and_then(|p| p.trim().parse::<u16>().ok()));
        let _ = tx.send(port);
        // keep draining so the child never blocks on a full pipe
        for _ in lines {}
    });
    match rx.recv_timeout(Duration::from_secs(15)) {
        Ok(Some(port)) => Ok((child, port)),
        _ => {
            let _ = child.kill();
            let _ = child.wait();
            Err("sandbox did not report a port".into())
        }
    }
}

/// Entry point of a sandbox process: serves exactly one client.
pub fn run_sandbox(id: i32, client_host: &str, handshake_hex: &str, local: bool) -> i32 {
    let Some(req) = unhex(handshake_hex).and_then(|b| HandshakeRequest::decode(&b).ok()) else {
        eprintln!("invalid handshake");
        return 1;
    };
    let mut cfg = ServerConfig::load(id);
    cfg.announce = false;
    let ctx = ServerContext::new(cfg.clone(), Scanner::InProcess, None, true);
    ctx.load_plugins(false, false);
    let (listener, port) = match create_worker_listener(&cfg, local) {
        Ok(x) => x,
        Err(e) => {
            eprintln!("failed to create worker listener: {e}");
            return 1;
        }
    };
    println!("PORT {port}");
    use std::io::Write;
    let _ = std::io::stdout().flush();
    ctx.workers.fetch_add(1, Ordering::Relaxed);
    Worker::new(req, ctx.clone(), client_host.to_string()).run(listener);
    0
}
