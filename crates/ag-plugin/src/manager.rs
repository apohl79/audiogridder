//! Background connection manager.
//!
//! Network operations never run on the audio or GUI threads: the editor and
//! the audio callback send [`Cmd`]s, the manager thread executes them against
//! the [`Client`] and publishes the result in [`UiState`]. It also reconnects
//! automatically and restores the chain after a reconnect.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ag_client::{AudioStreamer, Client, ClientConfig, Event};
use ag_common::ServerInfo;
use ag_common::discovery::Browser;
use ag_protocol::types::{ParameterInfo, PluginDescription};
use crossbeam_channel::{Receiver, Sender, unbounded};
use parking_lot::{Mutex, RwLock};

use crate::state::{ChainEntry, PersistState, PluginDefaults};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioConfig {
    pub sample_rate: f64,
    pub block_size: usize,
    pub channels_in: usize,
    pub channels_out: usize,
    pub channels_sc: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub enum Status {
    #[default]
    NoServer,
    Connecting,
    Connected,
    Error(String),
}

#[derive(Debug, Clone, Default)]
pub struct ChainView {
    pub id: String,
    pub name: String,
    pub bypassed: bool,
    pub has_editor: bool,
    pub presets: Vec<String>,
    /// Parameters per channel instance.
    pub params: Vec<Vec<ParameterInfo>>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Stats {
    pub latency_samples: usize,
    pub roundtrip_ms: f64,
    pub underruns: u64,
    pub server_cpu: f32,
    pub sandboxed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct UiState {
    pub status: Status,
    pub servers: Vec<ServerInfo>,
    pub recent_servers: Vec<String>,
    pub plugins: Vec<PluginDescription>,
    pub recents: Vec<PluginDescription>,
    pub chain: Vec<ChainView>,
    pub stats: Stats,
}

#[derive(Debug, Clone)]
pub enum Cmd {
    Configure(AudioConfig),
    Connect(String),
    Disconnect,
    Add(String),
    Remove(usize),
    Bypass(usize, bool),
    Exchange(usize, usize),
    Edit(usize, usize),
    HideEditor,
    SetParam { plugin: usize, channel: usize, param: usize, value: f32 },
    Preset(usize, usize),
    SetBuffers(usize),
    Rescan,
    Shutdown,
}

pub struct Shared {
    pub persist: Arc<RwLock<PersistState>>,
    pub ui: RwLock<UiState>,
    /// The audio thread only ever `try_lock`s this.
    pub streamer: Mutex<Option<AudioStreamer<f32>>>,
    pub latency: AtomicU32,
    pub tx: Sender<Cmd>,
    instrument: bool,
    running: AtomicBool,
}

impl Shared {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(c);
    }

    pub fn is_instrument(&self) -> bool {
        self.instrument
    }
}

pub struct Manager {
    pub shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Manager {
    pub fn start(persist: Arc<RwLock<PersistState>>, instrument: bool) -> Self {
        let (tx, rx) = unbounded();
        let shared = Arc::new(Shared {
            persist,
            ui: RwLock::new(UiState::default()),
            streamer: Mutex::new(None),
            latency: AtomicU32::new(0),
            tx,
            instrument,
            running: AtomicBool::new(true),
        });
        let s = shared.clone();
        let thread = std::thread::Builder::new()
            .name("ag-plugin-manager".into())
            .spawn(move || Worker::new(s, rx).run())
            .expect("spawn manager");
        Self { shared, thread: Some(thread) }
    }
}

impl Drop for Manager {
    fn drop(&mut self) {
        self.shared.running.store(false, Ordering::SeqCst);
        self.shared.send(Cmd::Shutdown);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Worker {
    shared: Arc<Shared>,
    rx: Receiver<Cmd>,
    audio: Option<AudioConfig>,
    client: Option<Client>,
    browser: Option<Browser>,
    last_attempt: Option<Instant>,
    last_sync: Instant,
    /// set when the remote state changed and must be saved soon
    dirty: Option<Instant>,
}

impl Worker {
    fn new(shared: Arc<Shared>, rx: Receiver<Cmd>) -> Self {
        let browser = Browser::start().map_err(|e| log::warn!("mDNS browsing unavailable: {e}")).ok();
        Self { shared, rx, audio: None, client: None, browser, last_attempt: None, last_sync: Instant::now(), dirty: None }
    }

    fn ui(&self) -> parking_lot::RwLockWriteGuard<'_, UiState> {
        self.shared.ui.write()
    }

    fn run(mut self) {
        {
            let d = PluginDefaults::load();
            let mut p = self.shared.persist.write();
            if p.server.is_empty() {
                p.server = d.last_server.clone();
            }
            self.ui().recent_servers = d.recent_servers;
        }
        while self.shared.running.load(Ordering::SeqCst) {
            match self.rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Cmd::Shutdown) => break,
                Ok(cmd) => self.handle(cmd),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(_) => break,
            }
            self.poll_events();
            self.maintain();
        }
        self.disconnect();
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Configure(cfg) => {
                if self.audio != Some(cfg) {
                    self.audio = Some(cfg);
                    // the server needs the new audio configuration
                    self.disconnect();
                    self.last_attempt = None;
                }
            }
            Cmd::Connect(server) => {
                {
                    let mut p = self.shared.persist.write();
                    p.server = server.trim().to_string();
                    p.server_uuid.clear();
                }
                self.disconnect();
                self.last_attempt = None;
            }
            Cmd::Disconnect => {
                self.shared.persist.write().server.clear();
                self.disconnect();
                self.ui().status = Status::NoServer;
            }
            Cmd::Add(id) => self.add(&id),
            Cmd::Remove(i) => {
                if let Some(c) = &self.client {
                    if let Err(e) = c.del_plugin(i) {
                        log::warn!("remove failed: {e}");
                    }
                }
                let mut p = self.shared.persist.write();
                if i < p.chain.len() {
                    p.chain.remove(i);
                    p.plugin_removed(i);
                }
                drop(p);
                let mut ui = self.ui();
                if i < ui.chain.len() {
                    ui.chain.remove(i);
                }
            }
            Cmd::Bypass(i, b) => {
                if let Some(c) = &self.client {
                    let _ = c.set_bypass(i, b);
                }
                if let Some(e) = self.shared.persist.write().chain.get_mut(i) {
                    e.bypassed = b;
                }
                if let Some(v) = self.ui().chain.get_mut(i) {
                    v.bypassed = b;
                }
            }
            Cmd::Exchange(a, b) => {
                let n = self.shared.persist.read().chain.len();
                if a >= n || b >= n || a == b {
                    return;
                }
                if let Some(c) = &self.client {
                    let _ = c.exchange_plugins(a, b);
                }
                let mut p = self.shared.persist.write();
                p.chain.swap(a, b);
                p.plugins_exchanged(a, b);
                drop(p);
                let mut ui = self.ui();
                if a < ui.chain.len() && b < ui.chain.len() {
                    ui.chain.swap(a, b);
                }
            }
            Cmd::Edit(i, ch) => {
                if let Some(c) = &self.client {
                    if let Err(e) = c.edit_plugin(i, ch) {
                        if let Some(v) = self.ui().chain.get_mut(i) {
                            v.error = Some(e.to_string());
                        }
                    }
                }
            }
            Cmd::HideEditor => {
                if let Some(c) = &self.client {
                    let _ = c.hide_plugin();
                }
            }
            Cmd::SetParam { plugin, channel, param, value } => {
                if let Some(c) = &self.client {
                    let _ = c.set_parameter(plugin, channel, param, value);
                }
                if let Some(p) =
                    self.ui().chain.get_mut(plugin).and_then(|v| v.params.get_mut(channel)).and_then(|v| v.get_mut(param))
                {
                    p.current_value = value;
                }
            }
            Cmd::Preset(i, preset) => {
                if let Some(c) = &self.client {
                    let _ = c.set_preset(i, 0, preset);
                    self.refresh_params(i);
                }
            }
            Cmd::SetBuffers(n) => {
                self.shared.persist.write().num_buffers = n.min(16);
                self.disconnect();
                self.last_attempt = None;
            }
            Cmd::Rescan => {
                if let Some(c) = &self.client {
                    let _ = c.rescan(false);
                }
            }
            Cmd::Shutdown => {}
        }
        if self.client.is_some() {
            self.dirty.get_or_insert_with(Instant::now);
        }
    }

    fn add(&mut self, id: &str) {
        let Some(c) = &self.client else { return };
        match c.add_plugin(id, "", "", 0) {
            Ok(p) => {
                let entry = ChainEntry { id: id.into(), name: p.result.name.clone(), ..Default::default() };
                self.shared.persist.write().chain.push(entry);
                let view = ChainView {
                    id: id.into(),
                    name: p.result.name,
                    bypassed: false,
                    has_editor: p.result.has_editor,
                    presets: p.presets,
                    params: p.parameters.channels,
                    error: None,
                };
                let recents = c.recents().unwrap_or_default();
                let mut ui = self.ui();
                ui.chain.push(view);
                ui.recents = recents;
            }
            Err(e) => {
                log::warn!("failed to add {id}: {e}");
                self.ui().status = Status::Error(format!("failed to add plugin: {e}"));
            }
        }
    }

    fn refresh_params(&mut self, i: usize) {
        let Some(c) = &self.client else { return };
        if let Ok(values) = c.get_all_parameters(i) {
            let mut ui = self.ui();
            if let Some(v) = ui.chain.get_mut(i) {
                for pv in values {
                    if let Some(p) = v.params.get_mut(pv.channel as usize).and_then(|p| p.get_mut(pv.param_idx as usize)) {
                        p.current_value = pv.value;
                    }
                }
            }
        }
    }

    fn disconnect(&mut self) {
        *self.shared.streamer.lock() = None;
        if let Some(c) = self.client.take() {
            self.sync_settings(&c);
            c.close();
        }
        let mut ui = self.ui();
        ui.chain.clear();
        if ui.status == Status::Connected {
            ui.status = Status::Connecting;
        }
    }

    /// Pulls the plugin states from the server so they get saved with the
    /// project.
    fn sync_settings(&self, c: &Client) {
        let n = self.shared.persist.read().chain.len();
        for i in 0..n {
            if let Ok(s) = c.get_plugin_settings(i) {
                if let Some(e) = self.shared.persist.write().chain.get_mut(i) {
                    e.settings = s;
                }
            }
        }
    }

    fn resolve_server(&self) -> Option<ServerInfo> {
        let p = self.shared.persist.read();
        if p.server.is_empty() {
            return None;
        }
        // a server found by uuid wins (its address may have changed)
        if !p.server_uuid.is_empty() {
            if let Some(s) = self.browser.as_ref().and_then(|b| b.find_by_uuid(&p.server_uuid)) {
                return Some(s);
            }
        }
        let mut s = ServerInfo::parse(&p.server)?;
        if let Some(found) = self.browser.as_ref().and_then(|b| b.servers().into_iter().find(|x| x.name == s.host)) {
            s = found;
        }
        Some(s)
    }

    fn connect(&mut self) {
        let (Some(audio), Some(server)) = (self.audio, self.resolve_server()) else {
            if self.shared.persist.read().server.is_empty() {
                self.ui().status = Status::NoServer;
            }
            return;
        };
        self.ui().status = Status::Connecting;
        let cfg = ClientConfig {
            server: server.clone(),
            channels_in: audio.channels_in as i32,
            channels_out: audio.channels_out as i32,
            channels_sc: audio.channels_sc as i32,
            sample_rate: audio.sample_rate,
            samples_per_block: audio.block_size as i32,
            ..Default::default()
        };
        let client = Client::new(cfg);
        if let Err(e) = client.connect() {
            log::info!("connecting to {} failed: {e}", server.display_name());
            self.ui().status = Status::Error(format!("{}: {e}", server.display_name()));
            return;
        }
        PluginDefaults::remember_server(&self.shared.persist.read().server);
        if !server.uuid.is_empty() {
            self.shared.persist.write().server_uuid = server.uuid.clone();
        }
        // restore the chain
        let entries = self.shared.persist.read().chain.clone();
        let mut views = Vec::with_capacity(entries.len());
        for (i, e) in entries.iter().enumerate() {
            let view = match client.add_plugin(&e.id, &e.settings, &e.layout, e.mono_channels) {
                Ok(p) => {
                    if e.bypassed {
                        let _ = client.set_bypass(i, true);
                    }
                    ChainView {
                        id: e.id.clone(),
                        name: p.result.name,
                        bypassed: e.bypassed,
                        has_editor: p.result.has_editor,
                        presets: p.presets,
                        params: p.parameters.channels,
                        error: None,
                    }
                }
                Err(err) => {
                    // keep a placeholder so the indices stay aligned with the server
                    let _ = client.add_plugin("builtin:gain", "", "", 0);
                    let _ = client.set_bypass(i, true);
                    ChainView { id: e.id.clone(), name: e.name.clone(), bypassed: true, error: Some(err.to_string()), ..Default::default() }
                }
            };
            views.push(view);
        }
        let num_buffers = self.shared.persist.read().num_buffers;
        match client.streamer::<f32>(num_buffers) {
            Ok(st) => {
                self.shared.latency.store(st.latency_samples() as u32, Ordering::Relaxed);
                *self.shared.streamer.lock() = Some(st);
            }
            Err(e) => {
                self.ui().status = Status::Error(e.to_string());
                return;
            }
        }
        let plugins = client.plugins();
        let recents = client.recents().unwrap_or_default();
        {
            let mut ui = self.ui();
            ui.status = Status::Connected;
            ui.plugins = plugins;
            ui.recents = recents;
            ui.chain = views;
            ui.stats.sandboxed = client.is_sandboxed();
        }
        self.client = Some(client);
        self.last_sync = Instant::now();
    }

    fn poll_events(&mut self) {
        let Some(c) = &self.client else { return };
        let mut lost = false;
        while let Ok(ev) = c.events().try_recv() {
            match ev {
                Event::ParameterValue(v) => {
                    self.dirty.get_or_insert_with(Instant::now);
                    let mut ui = self.shared.ui.write();
                    if let Some(p) = ui
                        .chain
                        .get_mut(v.idx as usize)
                        .and_then(|x| x.params.get_mut(v.channel as usize))
                        .and_then(|x| x.get_mut(v.param_idx as usize))
                    {
                        p.current_value = v.value;
                    }
                }
                Event::PluginStatus(s) if !s.ok => {
                    if let Some(v) = self.shared.ui.write().chain.get_mut(s.idx as usize) {
                        v.error = Some(s.err);
                    }
                }
                Event::ServerError(e) => self.shared.ui.write().status = Status::Error(e),
                Event::Disconnected => lost = true,
                _ => {}
            }
        }
        if lost {
            log::info!("lost connection, reconnecting");
            *self.shared.streamer.lock() = None;
            self.client = None;
            self.ui().status = Status::Connecting;
            self.ui().chain.clear();
        }
    }

    fn maintain(&mut self) {
        if let Some(b) = &self.browser {
            let servers = b.servers();
            let mut ui = self.shared.ui.write();
            if ui.servers != servers {
                ui.servers = servers;
            }
        }
        let streamer_failed = self.shared.streamer.try_lock().is_some_and(|s| s.as_ref().is_some_and(|s| !s.is_ok()));
        if self.client.as_ref().is_some_and(|c| !c.is_connected()) || streamer_failed {
            *self.shared.streamer.lock() = None;
            self.client = None;
            self.ui().status = Status::Connecting;
        }
        match &self.client {
            None => {
                let due = self.last_attempt.is_none_or(|t| t.elapsed() > Duration::from_secs(2));
                if due && self.audio.is_some() {
                    self.last_attempt = Some(Instant::now());
                    self.connect();
                }
            }
            Some(c) => {
                if self.dirty.is_some_and(|t| t.elapsed() > Duration::from_millis(500)) {
                    self.dirty = None;
                    self.sync_settings(c);
                }
                if self.last_sync.elapsed() > Duration::from_secs(5) {
                    self.last_sync = Instant::now();
                    self.sync_settings(c);
                    let cpu = c.server_load().map(|l| l.cpu).unwrap_or(0.0);
                    let mut stats = self.shared.ui.read().stats.clone();
                    stats.server_cpu = cpu;
                    if let Some(st) = self.shared.streamer.try_lock().and_then(|g| g.as_ref().map(|s| s.stats())) {
                        stats.roundtrip_ms = st.roundtrip_us.load(Ordering::Relaxed) as f64 / 1000.0;
                        stats.underruns = st.underruns.load(Ordering::Relaxed);
                    }
                    stats.latency_samples = self.shared.latency.load(Ordering::Relaxed) as usize;
                    self.shared.ui.write().stats = stats;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ag_protocol::audio::{AudioBuffer, PositionInfo};
    use ag_server::config::{SandboxMode, ServerConfig};
    use ag_server::scan::Scanner;
    use ag_server::server::{Server, ServerContext};

    fn wait(what: &str, f: impl Fn() -> bool) {
        let t = Instant::now();
        while !f() {
            assert!(t.elapsed() < Duration::from_secs(10), "timeout waiting for {what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn connects_restores_chain_and_reconnects() {
        let dir = std::env::temp_dir().join(format!("ag-plugin-test-{}", std::process::id()));
        unsafe { std::env::set_var("AG_CONFIG_DIR", &dir) };
        let start_server = || {
            let cfg = ServerConfig {
                id: 801,
                announce: false,
                sandbox_mode: SandboxMode::None,
                worker_port: 62500,
                worker_port_max: 62599,
                enable_clap: false,
                ..Default::default()
            };
            let ctx = ServerContext::new(cfg, Scanner::InProcess, None, false);
            ctx.load_plugins(false, false);
            let server = Server::bind(ctx.clone()).unwrap();
            (ctx, std::thread::spawn(move || server.run()))
        };
        let (ctx, th) = start_server();

        let persist = Arc::new(RwLock::new(PersistState { num_buffers: 1, ..Default::default() }));
        let m = Manager::start(persist.clone(), false);
        let sh = m.shared.clone();
        sh.send(Cmd::Configure(AudioConfig { sample_rate: 48000.0, block_size: 64, channels_in: 2, channels_out: 2, channels_sc: 0 }));
        sh.send(Cmd::Connect("127.0.0.1:801".into()));
        wait("connected", || sh.ui.read().status == Status::Connected);
        assert!(sh.ui.read().plugins.iter().any(|p| p.id == "builtin:gain"));

        sh.send(Cmd::Add("builtin:gain".into()));
        sh.send(Cmd::Add("builtin:delay".into()));
        wait("chain", || sh.ui.read().chain.len() == 2);
        sh.send(Cmd::SetParam { plugin: 0, channel: 0, param: 0, value: 54.0 / 72.0 });
        sh.send(Cmd::Exchange(0, 1));
        wait("exchange", || sh.ui.read().chain.first().is_some_and(|c| c.id == "builtin:delay"));
        assert_eq!(persist.read().chain[1].id, "builtin:gain");

        // audio goes through the remote chain (-6 dB)
        let process = || {
            let mut b = AudioBuffer::<f32>::new(2, 64);
            b.channel_mut(0).fill(1.0);
            let mut g = sh.streamer.lock();
            g.as_mut().unwrap().process(&mut b, &mut Vec::new(), &PositionInfo::default());
            b.channel(0)[63]
        };
        let mut last = 0.0;
        // 512 samples of delay + 1 buffer
        for _ in 0..16 {
            last = process();
        }
        assert!((last - 0.501).abs() < 1e-2, "got {last}");

        // server restart: the chain comes back with its state
        std::thread::sleep(Duration::from_millis(900)); // let the quick sync happen
        ctx.shutdown();
        th.join().unwrap();
        wait("disconnect", || sh.ui.read().status != Status::Connected);
        assert!(!persist.read().chain[1].settings.is_empty(), "settings synced before losing the server");
        let (ctx, th) = start_server();
        wait("reconnected", || sh.ui.read().status == Status::Connected && sh.ui.read().chain.len() == 2);
        let gain = sh.ui.read().chain[1].params[0][0].current_value;
        assert!((gain - 54.0 / 72.0).abs() < 1e-4, "restored {gain}");

        sh.send(Cmd::Remove(0));
        wait("removed", || sh.ui.read().chain.len() == 1);
        drop(m);
        ctx.shutdown();
        th.join().unwrap();
    }
}
