//! Serves one client: the command connections and the audio worker.

use std::sync::Arc;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Duration;

use ag_protocol::message::Message;
use ag_protocol::stream::Listener;
use ag_protocol::types::*;
use ag_protocol::{HandshakeRequest, Stream};
use base64::Engine;
use parking_lot::Mutex;

use crate::audio_worker::AudioWorker;
use crate::chain::ProcessorChain;
use crate::processor::HostCallbacks;
use crate::server::ServerContext;

/// Notifications from plugins (parameter changes made in the editor, closed
/// editors) are pushed to the client on the command-out connection.
struct Notifier {
    out: Arc<Mutex<Stream>>,
}

impl Notifier {
    fn send(&self, m: Message) {
        if let Err(e) = m.send(&mut self.out.lock()) {
            log::debug!("failed to send notification: {e}");
        }
    }
}

struct ProcCallbacks {
    notifier: Arc<Notifier>,
    idx: Arc<AtomicI32>,
    channel: i32,
}

impl HostCallbacks for ProcCallbacks {
    fn param_value_changed(&self, param_idx: usize, value: f32) {
        self.notifier.send(Message::ParameterValue(ParameterValue {
            idx: self.idx.load(Ordering::Relaxed),
            param_idx: param_idx as i32,
            value,
            channel: self.channel,
        }));
    }

    fn param_gesture(&self, param_idx: usize, starting: bool) {
        self.notifier.send(Message::ParameterGesture(ParameterGesture {
            idx: self.idx.load(Ordering::Relaxed),
            param_idx: param_idx as i32,
            starting,
            channel: self.channel,
        }));
    }

    fn editor_closed(&self) {
        self.notifier.send(Message::HidePlugin(self.idx.load(Ordering::Relaxed)));
    }
}

pub struct Worker {
    cfg: HandshakeRequest,
    ctx: Arc<ServerContext>,
    chain: Arc<ProcessorChain>,
    client_host: String,
    /// Current index of every processor, shared with its callbacks.
    indices: Vec<Arc<AtomicI32>>,
    notifier: Option<Arc<Notifier>>,
    active_editor: Option<(usize, usize)>,
}

const ACCEPT_TIMEOUT: Duration = Duration::from_secs(5);

impl Worker {
    pub fn new(cfg: HandshakeRequest, ctx: Arc<ServerContext>, client_host: String) -> Self {
        let chain = Arc::new(ProcessorChain::new(cfg.clone(), ctx.registry.clone()));
        Self { cfg, ctx, chain, client_host, indices: vec![], notifier: None, active_editor: None }
    }

    /// Accepts the client's connections on `listener` and serves it until it
    /// quits or disconnects.
    pub fn run(mut self, listener: Listener) {
        let ctx = self.ctx.clone();
        let abort = || ctx.is_shutting_down();
        let Some(mut cmd_in) = listener.accept(ACCEPT_TIMEOUT, abort) else {
            log::warn!("no client connected, giving up");
            return;
        };
        let Some(cmd_out) = listener.accept(ACCEPT_TIMEOUT, abort) else {
            log::warn!("failed to establish the command-out connection");
            return;
        };
        let Some(audio) = listener.accept(ACCEPT_TIMEOUT, abort) else {
            log::warn!("failed to establish the audio connection");
            return;
        };
        drop(listener);
        if self.client_host.is_empty() {
            self.client_host = cmd_in.peer_host();
        }
        log::info!(
            "client {} connected: in={} out={} sc={} rate={} block={} double={}",
            self.client_host,
            self.cfg.channels_in,
            self.cfg.channels_out,
            self.cfg.channels_sc,
            self.cfg.sample_rate,
            self.cfg.samples_per_block,
            self.cfg.double_precision
        );
        self.notifier = Some(Arc::new(Notifier { out: Arc::new(Mutex::new(cmd_out)) }));
        let mut audio_worker =
            AudioWorker::start(audio, self.chain.clone(), self.ctx.config().processing_trace_threshold_ms);

        // the plugin list is sent right away
        let list = self.plugin_list();
        if let Err(e) = Message::PluginList(list).send(&mut cmd_in) {
            log::warn!("failed to send plugin list: {e}");
            return;
        }

        while !self.ctx.is_shutting_down() && audio_worker.is_ok() {
            match Message::read(&mut cmd_in, Duration::from_secs(1)) {
                Ok(Message::Quit) => {
                    log::info!("client quit");
                    break;
                }
                Ok(msg) => {
                    let name = msg.name();
                    if let Some(reply) = self.handle(msg) {
                        for r in reply {
                            if let Err(e) = r.send(&mut cmd_in) {
                                log::warn!("failed to reply to {name}: {e}");
                                break;
                            }
                        }
                    }
                }
                Err(e) if e.is_timeout() => {}
                Err(e) => {
                    log::info!("command connection closed: {e}");
                    break;
                }
            }
        }
        self.hide_editor();
        audio_worker.stop();
        self.chain.clear();
        log::info!("worker for {} terminated", self.client_host);
    }

    fn ok() -> Option<Vec<Message>> {
        Some(vec![Message::Result { rc: 0, msg: String::new() }])
    }

    fn err(msg: impl Into<String>) -> Option<Vec<Message>> {
        Some(vec![Message::Result { rc: -1, msg: msg.into() }])
    }

    fn rc(ok: bool, err: &str) -> Option<Vec<Message>> {
        if ok { Self::ok() } else { Self::err(err) }
    }

    fn idx(&self, i: i32) -> Option<usize> {
        (i >= 0 && (i as usize) < self.chain.len()).then_some(i as usize)
    }

    fn update_indices(&self) {
        for (i, idx) in self.indices.iter().enumerate() {
            idx.store(i as i32, Ordering::Relaxed);
        }
    }

    /// Handles a request and returns the replies to send on cmd-in.
    pub fn handle(&mut self, msg: Message) -> Option<Vec<Message>> {
        use Message as M;
        match msg {
            M::PluginList(_) => Some(vec![M::PluginList(self.plugin_list())]),
            M::AddPlugin(req) => Some(self.add_plugin(req)),
            M::DelPlugin(i) => {
                let Some(i) = self.idx(i) else { return Self::err("invalid index") };
                if self.active_editor.is_some_and(|(e, _)| e == i) {
                    self.hide_editor();
                }
                let ok = self.chain.del_plugin(i);
                if ok {
                    self.indices.remove(i);
                    self.update_indices();
                }
                Self::rc(ok, "delete failed")
            }
            M::BypassPlugin(i) | M::UnbypassPlugin(i) => {
                let bypass = matches!(msg, M::BypassPlugin(_));
                let ok = self.idx(i).and_then(|i| self.chain.with(i, |p| p.set_bypass(bypass))).is_some();
                Self::rc(ok, "invalid index")
            }
            M::ExchangePlugins(x) => {
                let (Some(a), Some(b)) = (self.idx(x.idx_a), self.idx(x.idx_b)) else {
                    return Self::err("invalid index");
                };
                let ok = self.chain.exchange(a, b);
                if ok {
                    self.indices.swap(a, b);
                    self.update_indices();
                    self.active_editor = self.active_editor.map(|(e, c)| match e {
                        e if e == a => (b, c),
                        e if e == b => (a, c),
                        e => (e, c),
                    });
                }
                Self::rc(ok, "exchange failed")
            }
            M::SetMonoChannels(m) => {
                let ok = self.idx(m.idx).and_then(|i| self.chain.with(i, |p| p.set_mono_channels(m.channels))).is_some();
                Self::rc(ok, "invalid index")
            }
            M::EditPlugin(e) => {
                let Some(i) = self.idx(e.idx) else { return Self::err("invalid index") };
                self.hide_editor();
                let ch = e.channel.max(0) as usize;
                let res = self
                    .chain
                    .with(i, |p| match p.instance_mut(ch) {
                        Some(inst) => inst.show_editor(e.x, e.y),
                        None => Err("invalid channel".into()),
                    })
                    .unwrap_or_else(|| Err("invalid index".into()));
                match res {
                    Ok(()) => {
                        self.active_editor = Some((i, ch));
                        Self::ok()
                    }
                    Err(e) => Self::err(e),
                }
            }
            M::HidePlugin(_) => {
                self.hide_editor();
                Self::ok()
            }
            M::GetScreenBounds(_) => Some(vec![M::ScreenBounds(ScreenBounds::default())]),
            M::GetPluginSettings(i) => {
                let state = self.idx(i).and_then(|i| self.chain.with(i, |p| p.get_state())).unwrap_or_default();
                Some(vec![M::PluginSettings(PluginSettings {
                    idx: i,
                    settings: base64::engine::general_purpose::STANDARD.encode(state),
                })])
            }
            M::SetPluginSettings(s) => {
                let Some(i) = self.idx(s.idx) else { return Self::err("invalid index") };
                let data = match base64::engine::general_purpose::STANDARD.decode(&s.settings) {
                    Ok(d) => d,
                    Err(e) => return Self::err(format!("invalid settings: {e}")),
                };
                match self.chain.with(i, |p| p.set_state(&data)) {
                    Some(Ok(())) => Self::ok(),
                    Some(Err(e)) => Self::err(e),
                    None => Self::err("invalid index"),
                }
            }
            M::RecentsList(_) => {
                let ids = self.ctx.recents.lock().get(&self.client_host);
                let list = ids.iter().filter_map(|id| self.ctx.registry.find(id)).collect();
                Some(vec![M::RecentsList(list)])
            }
            M::Preset(p) => {
                let ok = self
                    .idx(p.idx)
                    .and_then(|i| {
                        self.chain.with(i, |proc| {
                            proc.instance_mut(p.channel.max(0) as usize).map(|inst| inst.set_program(p.preset.max(0) as usize))
                        })
                    })
                    .flatten()
                    .is_some();
                Self::rc(ok, "invalid index")
            }
            M::ParameterValue(v) => {
                if let Some(i) = self.idx(v.idx) {
                    self.chain.with(i, |p| {
                        if let Some(inst) = p.instance_mut(v.channel.max(0) as usize) {
                            inst.set_param(v.param_idx.max(0) as usize, v.value);
                        }
                    });
                }
                None
            }
            M::ParameterGesture(_) => None,
            M::GetParameterValue(g) => {
                let value = self
                    .idx(g.idx)
                    .and_then(|i| {
                        self.chain.with(i, |p| p.instance(g.channel.max(0) as usize).map(|inst| inst.get_param(g.param_idx.max(0) as usize)))
                    })
                    .flatten()
                    .unwrap_or(0.0);
                Some(vec![M::ParameterValue(ParameterValue { idx: g.idx, param_idx: g.param_idx, value, channel: g.channel })])
            }
            M::GetAllParameterValues(i) => {
                let values = self
                    .idx(i)
                    .and_then(|ii| {
                        self.chain.with(ii, |p| {
                            let n = p.parameters().first().map(|v| v.len()).unwrap_or(0);
                            let chans = p.channel_instances().max(1);
                            let mut out = Vec::with_capacity(n * chans);
                            for ch in 0..chans {
                                if let Some(inst) = p.instance(ch) {
                                    for pi in 0..n {
                                        out.push(ParameterValue {
                                            idx: i,
                                            param_idx: pi as i32,
                                            value: inst.get_param(pi),
                                            channel: ch as i32,
                                        });
                                    }
                                }
                            }
                            out
                        })
                    })
                    .unwrap_or_default();
                Some(vec![M::AllParameterValues(values)])
            }
            M::Rescan(wipe) => {
                self.ctx.rescan_async(wipe);
                Self::ok()
            }
            M::Restart => {
                self.ctx.request_restart();
                Self::ok()
            }
            M::CpuLoad(_) => Some(vec![M::CpuLoad(self.ctx.load())]),
            other => {
                log::warn!("unexpected message {}", other.name());
                Some(vec![M::ServerError(format!("unexpected message {}", other.name()))])
            }
        }
    }

    fn hide_editor(&mut self) {
        if let Some((i, ch)) = self.active_editor.take() {
            self.chain.with(i, |p| {
                if let Some(inst) = p.instance_mut(ch) {
                    inst.hide_editor();
                }
            });
        }
    }

    fn add_plugin(&mut self, req: AddPlugin) -> Vec<Message> {
        log::info!("adding plugin {} (layout {:?})", req.id, req.layout);
        if self.ctx.config().is_excluded(&req.id, "") {
            return vec![Message::AddPluginResult(AddPluginResult {
                err: "plugin is excluded on this server".into(),
                ..Default::default()
            })];
        }
        let idx = Arc::new(AtomicI32::new(self.chain.len() as i32));
        let notifier = self.notifier.clone();
        let make = {
            let idx = idx.clone();
            move |ch: usize| -> Arc<dyn HostCallbacks> {
                match &notifier {
                    Some(n) => Arc::new(ProcCallbacks { notifier: n.clone(), idx: idx.clone(), channel: ch as i32 }),
                    None => Arc::new(crate::processor::NoCallbacks),
                }
            }
        };
        match self.chain.add_plugin(&req.id, &req.settings, &req.layout, req.mono_channels, Some(&make)) {
            Ok(a) => {
                self.indices.push(idx);
                self.update_indices();
                let res = AddPluginResult {
                    success: true,
                    err: String::new(),
                    latency: self.chain.latency_samples() as i32,
                    disabled_side_chain: a.disabled_sidechain,
                    name: a.name,
                    has_editor: a.has_editor,
                    supports_double_precision: a.supports_double,
                    channel_instances: a.channel_instances as i32,
                    tail_seconds: a.tail_seconds,
                    num_output_channels: a.num_outputs as i32,
                };
                let (presets, params) = self
                    .chain
                    .with(a.index, |p| (p.programs(), p.parameters()))
                    .unwrap_or_default();
                self.ctx.add_recent(&self.client_host, &req.id);
                vec![
                    Message::AddPluginResult(res),
                    Message::Presets(presets),
                    Message::Parameters(Parameters { channels: params }),
                ]
            }
            Err(e) => {
                log::warn!("failed to add {}: {e}", req.id);
                vec![Message::AddPluginResult(AddPluginResult { err: e, ..Default::default() })]
            }
        }
    }

    /// The plugins offered to this client, with the layouts it can use.
    pub fn plugin_list(&self) -> PluginList {
        let cfg = self.ctx.config();
        let no_filter = self.cfg.is_flag(HandshakeRequest::NO_PLUGINLIST_FILTER);
        let fx = self.cfg.is_fx();
        let plugins = self
            .ctx
            .registry
            .plugins()
            .into_iter()
            .filter(|p| !cfg.is_excluded(&p.id, &p.name))
            .filter(|p| no_filter || if fx { p.num_inputs > 0 } else { p.is_instrument })
            .map(|mut p| {
                let mut layouts = vec!["Default".to_string()];
                if fx && self.cfg.channels_out > 1 {
                    layouts.push("Multi-Mono".into());
                }
                if fx && self.cfg.channels_out > 2 && p.num_outputs == 2 {
                    layouts.push("Stereo".into());
                }
                p.layouts = layouts;
                p
            })
            .collect();
        PluginList { plugins }
    }
}
