//! Connection to a server and the command API.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use ag_common::ServerInfo;
use ag_protocol::message::{Message, ty};
use ag_protocol::types::*;
use ag_protocol::{HandshakeRequest, HandshakeResponse, Stream};
use crossbeam_channel::{Receiver, Sender, unbounded};
use parking_lot::Mutex;

use crate::streamer::AudioStreamer;

#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error("not connected")]
    NotConnected,
    #[error("protocol: {0}")]
    Protocol(#[from] ag_protocol::Error),
    #[error("server: {0}")]
    Server(String),
    #[error("unexpected reply {0}")]
    Unexpected(&'static str),
}

pub type Result<T> = std::result::Result<T, ClientError>;

/// Audio configuration announced to the server.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub server: ServerInfo,
    pub channels_in: i32,
    pub channels_out: i32,
    pub channels_sc: i32,
    pub sample_rate: f64,
    pub samples_per_block: i32,
    pub double_precision: bool,
    pub active_channels: u64,
    pub client_id: u64,
    /// Show all plugins regardless of the channel configuration.
    pub no_plugin_list_filter: bool,
    /// Prefer local sockets when the server runs on this machine.
    pub use_local_sockets: bool,
    pub timeout: Duration,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            server: ServerInfo::new("127.0.0.1", 0),
            channels_in: 2,
            channels_out: 2,
            channels_sc: 0,
            sample_rate: 48000.0,
            samples_per_block: 512,
            double_precision: false,
            active_channels: u64::MAX,
            client_id: rand_id(),
            no_plugin_list_filter: false,
            use_local_sockets: true,
            timeout: Duration::from_secs(5),
        }
    }
}

fn rand_id() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    h.write_u32(std::process::id());
    h.finish()
}

impl ClientConfig {
    pub fn handshake(&self) -> HandshakeRequest {
        let mut r = HandshakeRequest::new(
            self.channels_in,
            self.channels_out,
            self.channels_sc,
            self.sample_rate,
            self.samples_per_block,
        );
        r.double_precision = self.double_precision;
        r.client_id = self.client_id;
        r.active_channels = self.active_channels;
        if self.no_plugin_list_filter {
            r.flags |= HandshakeRequest::NO_PLUGINLIST_FILTER;
        }
        r
    }
}

/// Notifications pushed by the server.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    ParameterValue(ParameterValue),
    ParameterGesture(ParameterGesture),
    PluginStatus(PluginStatus),
    /// The editor of plugin `idx` was closed on the server.
    EditorClosed(i32),
    ServerError(String),
    Disconnected,
}

/// What the server returned when loading a plugin.
#[derive(Debug, Clone, Default)]
pub struct LoadedPlugin {
    pub result: AddPluginResult,
    pub presets: Vec<String>,
    pub parameters: Parameters,
}

pub struct Client {
    cfg: ClientConfig,
    cmd: Mutex<Option<Stream>>,
    audio: Mutex<Option<Stream>>,
    plugins: Mutex<Vec<PluginDescription>>,
    connected: Arc<AtomicBool>,
    events_tx: Sender<Event>,
    events_rx: Receiver<Event>,
    reader: Mutex<Option<JoinHandle<()>>>,
    sandboxed: AtomicBool,
}

fn connect_stream(server: &ServerInfo, port_or_n: u16, local: bool, timeout: Duration, is_master: bool) -> Result<Stream> {
    #[cfg(unix)]
    if local {
        let path = if is_master {
            ag_common::defaults::server_socket(server.id)
        } else {
            ag_common::defaults::worker_socket(server.id, port_or_n)
        };
        return Ok(Stream::connect_unix(path)?);
    }
    let _ = (local, is_master);
    Ok(Stream::connect_tcp((server.host.as_str(), port_or_n), timeout)?)
}

impl Client {
    pub fn new(cfg: ClientConfig) -> Self {
        let (events_tx, events_rx) = unbounded();
        Self {
            cfg,
            cmd: Mutex::new(None),
            audio: Mutex::new(None),
            plugins: Mutex::new(Vec::new()),
            connected: Arc::new(AtomicBool::new(false)),
            events_tx,
            events_rx,
            reader: Mutex::new(None),
            sandboxed: AtomicBool::new(false),
        }
    }

    pub fn config(&self) -> &ClientConfig {
        &self.cfg
    }

    /// Connects (or reconnects) to the server.
    pub fn connect(&self) -> Result<()> {
        self.close();
        let srv = &self.cfg.server;
        let t = self.cfg.timeout;
        // local sockets when the server is on this machine and offers them
        let try_local = self.cfg.use_local_sockets
            && ag_common::defaults::local_sockets_supported()
            && srv.is_local_host()
            && ag_common::defaults::server_socket(srv.id).exists();
        let (mut master, local) = match try_local.then(|| connect_stream(srv, 0, true, t, true)) {
            Some(Ok(s)) => (s, true),
            _ => (connect_stream(srv, srv.port(), false, t, true)?, false),
        };
        self.cfg.handshake().send(&mut master)?;
        let resp = HandshakeResponse::read(&mut master, t)?;
        drop(master);
        self.sandboxed.store(resp.is_flag(HandshakeResponse::SANDBOX_ENABLED), Ordering::Relaxed);
        let local = local && resp.is_flag(HandshakeResponse::LOCAL_MODE);
        let wp = resp.port as u16;
        // the worker accepts the connections in this order
        let mut cmd_in = connect_stream(srv, wp, local, t, false)?;
        let cmd_out = connect_stream(srv, wp, local, t, false)?;
        let audio = connect_stream(srv, wp, local, t, false)?;
        let Message::PluginList(list) = Message::read_expect(&mut cmd_in, t, ty::PLUGIN_LIST)? else {
            return Err(ClientError::Unexpected("PluginList"));
        };
        *self.plugins.lock() = list.plugins;
        *self.cmd.lock() = Some(cmd_in);
        *self.audio.lock() = Some(audio);
        self.connected.store(true, Ordering::SeqCst);
        self.start_reader(cmd_out);
        log::info!("connected to {} (sandbox={}, local={local})", srv.display_name(), self.is_sandboxed());
        Ok(())
    }

    fn start_reader(&self, mut cmd_out: Stream) {
        let tx = self.events_tx.clone();
        let connected = self.connected.clone();
        let h = std::thread::Builder::new()
            .name("ag-client-events".into())
            .spawn(move || {
                while connected.load(Ordering::SeqCst) {
                    let ev = match Message::read(&mut cmd_out, Duration::from_millis(250)) {
                        Ok(Message::ParameterValue(v)) => Event::ParameterValue(v),
                        Ok(Message::ParameterGesture(g)) => Event::ParameterGesture(g),
                        Ok(Message::PluginStatus(s)) => Event::PluginStatus(s),
                        Ok(Message::HidePlugin(i)) => Event::EditorClosed(i),
                        Ok(Message::ServerError(e)) => Event::ServerError(e),
                        Ok(other) => {
                            log::debug!("ignoring notification {}", other.name());
                            continue;
                        }
                        Err(e) if e.is_timeout() => continue,
                        Err(e) => {
                            if connected.swap(false, Ordering::SeqCst) {
                                log::info!("server connection lost: {e}");
                                let _ = tx.send(Event::Disconnected);
                            }
                            break;
                        }
                    };
                    let _ = tx.send(ev);
                }
            })
            .expect("spawn event reader");
        *self.reader.lock() = Some(h);
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    pub fn is_sandboxed(&self) -> bool {
        self.sandboxed.load(Ordering::Relaxed)
    }

    pub fn events(&self) -> &Receiver<Event> {
        &self.events_rx
    }

    /// Takes the audio connection to build an [`AudioStreamer`].
    pub fn streamer<T: ag_protocol::audio::Sample>(&self, num_buffers: usize) -> Result<AudioStreamer<T>> {
        let s = self.audio.lock().take().ok_or(ClientError::NotConnected)?;
        Ok(AudioStreamer::new(s, &self.cfg, num_buffers))
    }

    /// Plugins offered by the server (received on connect).
    pub fn plugins(&self) -> Vec<PluginDescription> {
        self.plugins.lock().clone()
    }

    pub fn close(&self) {
        if let Some(mut s) = self.cmd.lock().take() {
            let _ = Message::Quit.send(&mut s);
            s.shutdown();
        }
        if let Some(s) = self.audio.lock().take() {
            s.shutdown();
        }
        self.connected.store(false, Ordering::SeqCst);
        if let Some(h) = self.reader.lock().take() {
            let _ = h.join();
        }
    }

    fn with_cmd<R>(&self, f: impl FnOnce(&mut Stream) -> Result<R>) -> Result<R> {
        let mut g = self.cmd.lock();
        let s = g.as_mut().ok_or(ClientError::NotConnected)?;
        let r = f(s);
        if let Err(ClientError::Protocol(e)) = &r {
            if !e.is_timeout() {
                log::warn!("command connection failed: {e}");
                if let Some(s) = g.take() {
                    s.shutdown();
                }
                if self.connected.swap(false, Ordering::SeqCst) {
                    let _ = self.events_tx.send(Event::Disconnected);
                }
            }
        }
        r
    }

    fn request(&self, m: Message) -> Result<Message> {
        let t = self.cfg.timeout;
        self.with_cmd(|s| {
            m.send(s)?;
            match Message::read(s, t)? {
                Message::ServerError(e) => Err(ClientError::Server(e)),
                r => Ok(r),
            }
        })
    }

    fn request_ok(&self, m: Message) -> Result<()> {
        match self.request(m)? {
            Message::Result { rc: 0, .. } => Ok(()),
            Message::Result { msg, .. } => Err(ClientError::Server(msg)),
            other => Err(ClientError::Unexpected(other.name())),
        }
    }

    fn send_only(&self, m: Message) -> Result<()> {
        self.with_cmd(|s| Ok(m.send(s)?))
    }

    pub fn refresh_plugin_list(&self) -> Result<Vec<PluginDescription>> {
        match self.request(Message::PluginList(PluginList::default()))? {
            Message::PluginList(l) => {
                *self.plugins.lock() = l.plugins.clone();
                Ok(l.plugins)
            }
            other => Err(ClientError::Unexpected(other.name())),
        }
    }

    pub fn add_plugin(&self, id: &str, settings: &str, layout: &str, mono_channels: u64) -> Result<LoadedPlugin> {
        let req = Message::AddPlugin(AddPlugin {
            id: id.into(),
            settings: settings.into(),
            layout: layout.into(),
            mono_channels,
        });
        // loading can take a while (big sample libraries)
        let t = self.cfg.timeout.max(Duration::from_millis(ag_common::defaults::DEFAULT_LOAD_PLUGIN_TIMEOUT_MS));
        let ct = self.cfg.timeout;
        self.with_cmd(|s| {
            req.send(s)?;
            let Message::AddPluginResult(result) = Message::read_expect(s, t, ty::ADD_PLUGIN_RESULT)? else {
                unreachable!()
            };
            if !result.success {
                return Err(ClientError::Server(result.err));
            }
            let Message::Presets(presets) = Message::read_expect(s, ct, ty::PRESETS)? else { unreachable!() };
            let Message::Parameters(parameters) = Message::read_expect(s, ct, ty::PARAMETERS)? else { unreachable!() };
            Ok(LoadedPlugin { result, presets, parameters })
        })
    }

    pub fn del_plugin(&self, idx: usize) -> Result<()> {
        self.request_ok(Message::DelPlugin(idx as i32))
    }

    pub fn set_bypass(&self, idx: usize, bypass: bool) -> Result<()> {
        let i = idx as i32;
        self.request_ok(if bypass { Message::BypassPlugin(i) } else { Message::UnbypassPlugin(i) })
    }

    pub fn exchange_plugins(&self, a: usize, b: usize) -> Result<()> {
        self.request_ok(Message::ExchangePlugins(Exchange { idx_a: a as i32, idx_b: b as i32 }))
    }

    pub fn set_mono_channels(&self, idx: usize, channels: u64) -> Result<()> {
        self.request_ok(Message::SetMonoChannels(MonoChannels { idx: idx as i32, channels }))
    }

    pub fn edit_plugin(&self, idx: usize, channel: usize) -> Result<()> {
        self.request_ok(Message::EditPlugin(EditPlugin { idx: idx as i32, channel: channel as i32, x: 0, y: 0 }))
    }

    pub fn hide_plugin(&self) -> Result<()> {
        self.request_ok(Message::HidePlugin(-1))
    }

    pub fn get_plugin_settings(&self, idx: usize) -> Result<String> {
        match self.request(Message::GetPluginSettings(idx as i32))? {
            Message::PluginSettings(s) => Ok(s.settings),
            other => Err(ClientError::Unexpected(other.name())),
        }
    }

    pub fn set_plugin_settings(&self, idx: usize, settings: &str) -> Result<()> {
        self.request_ok(Message::SetPluginSettings(PluginSettings { idx: idx as i32, settings: settings.into() }))
    }

    pub fn set_preset(&self, idx: usize, channel: usize, preset: usize) -> Result<()> {
        self.request_ok(Message::Preset(PresetSelect { idx: idx as i32, preset: preset as i32, channel: channel as i32 }))
    }

    /// Sets a normalized parameter value (no reply, suited for automation).
    pub fn set_parameter(&self, idx: usize, channel: usize, param: usize, value: f32) -> Result<()> {
        self.send_only(Message::ParameterValue(ParameterValue {
            idx: idx as i32,
            param_idx: param as i32,
            value,
            channel: channel as i32,
        }))
    }

    pub fn get_parameter(&self, idx: usize, channel: usize, param: usize) -> Result<f32> {
        match self.request(Message::GetParameterValue(GetParameterValue {
            idx: idx as i32,
            param_idx: param as i32,
            channel: channel as i32,
        }))? {
            Message::ParameterValue(v) => Ok(v.value),
            other => Err(ClientError::Unexpected(other.name())),
        }
    }

    pub fn get_all_parameters(&self, idx: usize) -> Result<Vec<ParameterValue>> {
        match self.request(Message::GetAllParameterValues(idx as i32))? {
            Message::AllParameterValues(v) => Ok(v),
            other => Err(ClientError::Unexpected(other.name())),
        }
    }

    pub fn recents(&self) -> Result<Vec<PluginDescription>> {
        match self.request(Message::RecentsList(vec![]))? {
            Message::RecentsList(v) => Ok(v),
            other => Err(ClientError::Unexpected(other.name())),
        }
    }

    pub fn server_load(&self) -> Result<ServerLoad> {
        match self.request(Message::CpuLoad(ServerLoad::default()))? {
            Message::CpuLoad(l) => Ok(l),
            other => Err(ClientError::Unexpected(other.name())),
        }
    }

    pub fn rescan(&self, wipe: bool) -> Result<()> {
        self.request_ok(Message::Rescan(wipe))
    }

    pub fn restart_server(&self) -> Result<()> {
        self.request_ok(Message::Restart)
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}
