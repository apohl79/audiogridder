//! Talks to a running server with the raw protocol.

mod common;

use std::sync::Arc;
use std::time::Duration;

use ag_protocol::audio::{AudioBuffer, AudioReader, AudioRequest, PositionInfo};
use ag_protocol::message::{Message, ty};
use ag_protocol::types::*;
use ag_protocol::{HandshakeRequest, HandshakeResponse, Stream};
use ag_server::config::{SandboxMode, ServerConfig};
use ag_server::scan::Scanner;
use ag_server::server::{Server, ServerContext};

const T: Duration = Duration::from_secs(5);

fn start(id: i32, sandbox: SandboxMode, worker_port: u16) -> (Arc<ServerContext>, std::thread::JoinHandle<()>) {
    // one config dir for the whole test binary (the env is process wide and
    // inherited by the sandbox processes); configs are separated by id
    static DIR: std::sync::Once = std::sync::Once::new();
    DIR.call_once(|| {
        let dir = std::env::temp_dir().join(format!("ag-e2e-{}", std::process::id()));
        // SAFETY: runs once, before the tests read the variable
        unsafe { std::env::set_var("AG_CONFIG_DIR", &dir) };
    });
    let bundle = common::test_clap_bundle();
    let vst3 = common::test_vst3_bundle();
    let lv2 = common::test_lv2_bundle();
    let cfg = ServerConfig {
        id,
        name: "e2e".into(),
        announce: false,
        local_mode: false,
        sandbox_mode: sandbox,
        worker_port,
        worker_port_max: worker_port + 20,
        clap_folders: vec![bundle.parent().unwrap().into()],
        clap_no_standard_folders: true,
        vst3_folders: vec![vst3.parent().unwrap().into()],
        vst3_no_standard_folders: true,
        lv2_folders: vec![lv2.parent().unwrap().into()],
        lv2_no_standard_folders: true,
        ..Default::default()
    };
    cfg.save().unwrap();
    let exe = std::path::PathBuf::from(env!("CARGO_BIN_EXE_audiogridder-server"));
    let ctx = ServerContext::new(cfg, Scanner::Process(exe.clone()), Some(exe), true);
    let report = ctx.load_plugins(true, true);
    let expected = if cfg!(target_os = "macos") { 2 } else { 3 };
    assert_eq!(report.scanned, expected, "scan via child process: {:?}", report.failed);
    let server = Server::bind(ctx.clone()).unwrap();
    let h = std::thread::spawn(move || server.run());
    (ctx, h)
}

struct Client {
    cmd_in: Stream,
    cmd_out: Stream,
    audio: Stream,
    plugins: Vec<PluginDescription>,
}

fn connect(port: u16, cfg: &HandshakeRequest) -> (Client, HandshakeResponse) {
    let mut m = Stream::connect_tcp(("127.0.0.1", port), T).unwrap();
    cfg.send(&mut m).unwrap();
    let resp = HandshakeResponse::read(&mut m, T).unwrap();
    let wp = resp.port as u16;
    let c = || Stream::connect_tcp(("127.0.0.1", wp), T).unwrap();
    let mut cmd_in = c();
    std::thread::sleep(Duration::from_millis(20));
    let cmd_out = c();
    std::thread::sleep(Duration::from_millis(20));
    let audio = c();
    let Message::PluginList(list) = Message::read_expect(&mut cmd_in, T, ty::PLUGIN_LIST).unwrap() else { unreachable!() };
    (Client { cmd_in, cmd_out, audio, plugins: list.plugins }, resp)
}

impl Client {
    fn req(&mut self, m: Message) -> Message {
        m.send(&mut self.cmd_in).unwrap();
        Message::read(&mut self.cmd_in, T).unwrap()
    }

    fn ok(&mut self, m: Message) {
        match self.req(m) {
            Message::Result { rc: 0, .. } => {}
            other => panic!("unexpected reply {other:?}"),
        }
    }
}

fn exercise(port: u16) {
    let cfg = HandshakeRequest { client_id: 0x42, ..HandshakeRequest::new(2, 2, 0, 48000.0, 64) };
    let (mut c, _) = connect(port, &cfg);
    let ids: Vec<_> = c.plugins.iter().map(|p| p.id.as_str()).collect();
    assert!(ids.contains(&"builtin:gain"));
    assert!(ids.contains(&"clap:com.audiogridder.test-gain"));
    assert!(!ids.contains(&"builtin:sine"), "instruments are filtered for fx clients");
    assert!(c.plugins[0].layouts.contains(&"Multi-Mono".to_string()));

    // add the CLAP plugin and the builtin gain
    let add = |c: &mut Client, id: &str| {
        Message::AddPlugin(AddPlugin { id: id.into(), ..Default::default() }).send(&mut c.cmd_in).unwrap();
        let Message::AddPluginResult(r) = Message::read(&mut c.cmd_in, T).unwrap() else { panic!() };
        assert!(r.success, "{}", r.err);
        let Message::Presets(_) = Message::read(&mut c.cmd_in, T).unwrap() else { panic!() };
        let Message::Parameters(p) = Message::read(&mut c.cmd_in, T).unwrap() else { panic!() };
        (r, p)
    };
    let (r, params) = add(&mut c, "clap:com.audiogridder.test-gain");
    assert_eq!(r.latency, 32);
    assert_eq!(params.channels[0][0].name, "Gain");
    let (r, _) = add(&mut c, "builtin:gain");
    assert_eq!(r.latency, 32);

    // clap gain to 2x, builtin gain to -6 dB => 1.0
    Message::ParameterValue(ParameterValue { idx: 0, param_idx: 0, value: 1.0, channel: 0 }).send(&mut c.cmd_in).unwrap();
    Message::ParameterValue(ParameterValue { idx: 1, param_idx: 0, value: (60.0 - 6.0206) / 72.0, channel: 0 })
        .send(&mut c.cmd_in)
        .unwrap();
    let Message::ParameterValue(v) = c.req(Message::GetParameterValue(GetParameterValue { idx: 0, param_idx: 0, channel: 0 })) else {
        panic!()
    };
    assert!((v.value - 1.0).abs() < 1e-6);

    let mut reader = AudioReader::default();
    let mut process = |c: &mut Client, v: f32| {
        let mut buf = AudioBuffer::<f32>::new(2, 64);
        buf.channel_mut(0).fill(v);
        buf.channel_mut(1).fill(v);
        AudioRequest::send(&mut c.audio, &buf, &[], &PositionInfo::default(), None, None).unwrap();
        let mut out = AudioBuffer::<f32>::new(2, 64);
        let res = reader.read_response(&mut c.audio, &mut out, &mut Vec::new(), T).unwrap();
        (out, res)
    };
    let (out, res) = process(&mut c, 0.25);
    assert_eq!(res.latency_samples, 32);
    assert!((out.channel(0)[0] - 0.25).abs() < 1e-3, "got {}", out.channel(0)[0]);

    // bypass the builtin gain => 2x
    c.ok(Message::BypassPlugin(1));
    let (out, _) = process(&mut c, 0.25);
    assert!((out.channel(1)[5] - 0.5).abs() < 1e-3);
    c.ok(Message::UnbypassPlugin(1));

    // settings roundtrip
    let Message::PluginSettings(s) = c.req(Message::GetPluginSettings(0)) else { panic!() };
    assert!(!s.settings.is_empty());
    c.ok(Message::SetPluginSettings(s));

    let Message::AllParameterValues(all) = c.req(Message::GetAllParameterValues(1)) else { panic!() };
    assert_eq!(all.len(), 1);

    c.ok(Message::ExchangePlugins(Exchange { idx_a: 0, idx_b: 1 }));
    c.ok(Message::DelPlugin(0));
    let Message::Result { rc: -1, .. } = c.req(Message::DelPlugin(7)) else { panic!() };

    let Message::RecentsList(recents) = c.req(Message::RecentsList(vec![])) else { panic!() };
    assert_eq!(recents.len(), 2);
    assert_eq!(recents[0].id, "builtin:gain");

    // VST3: chain is now [clap gain 2x]; add the VST3 gain at 0.5x
    if let Some(v) = c.plugins.iter().find(|p| p.format == "VST3").map(|p| p.id.clone()) {
        let (r, params) = add(&mut c, &v);
        assert_eq!(r.latency, 64);
        assert_eq!(params.channels[0][0].name, "Gain");
        Message::ParameterValue(ParameterValue { idx: 1, param_idx: 0, value: 0.25, channel: 0 }).send(&mut c.cmd_in).unwrap();
        let Message::ParameterValue(v) = c.req(Message::GetParameterValue(GetParameterValue { idx: 1, param_idx: 0, channel: 0 })) else {
            panic!()
        };
        assert!((v.value - 0.25).abs() < 1e-6);
        let (out, res) = process(&mut c, 0.25);
        assert_eq!(res.latency_samples, 64);
        assert!((out.channel(0)[0] - 0.25).abs() < 1e-3, "clap 2x * vst3 0.5x, got {}", out.channel(0)[0]);
        let Message::PluginSettings(s) = c.req(Message::GetPluginSettings(1)) else { panic!() };
        c.ok(Message::SetPluginSettings(s));
    } else {
        assert!(cfg!(target_os = "macos"), "VST3 test plugin not scanned");
    }

    // LV2: append the LV2 gain at 0.5x (16 samples of latency)
    let lv2 = c.plugins.iter().find(|p| p.format == "LV2").map(|p| p.id.clone()).expect("LV2 test plugin not scanned");
    let (before, gain_before) = if cfg!(target_os = "macos") { (32, 0.5) } else { (64, 0.25) };
    let (r, params) = add(&mut c, &lv2);
    assert_eq!(r.latency, before + 16);
    assert_eq!(params.channels[0][0].name, "Gain");
    let idx = if cfg!(target_os = "macos") { 1 } else { 2 };
    Message::ParameterValue(ParameterValue { idx, param_idx: 0, value: 0.25, channel: 0 }).send(&mut c.cmd_in).unwrap();
    let Message::ParameterValue(v) = c.req(Message::GetParameterValue(GetParameterValue { idx, param_idx: 0, channel: 0 })) else {
        panic!()
    };
    assert!((v.value - 0.25).abs() < 1e-6);
    let (out, res) = process(&mut c, 0.25);
    assert_eq!(res.latency_samples, before + 16);
    assert!((out.channel(0)[0] - gain_before * 0.5).abs() < 1e-3, "lv2 0.5x, got {}", out.channel(0)[0]);
    let Message::PluginSettings(s) = c.req(Message::GetPluginSettings(idx)) else { panic!() };
    c.ok(Message::SetPluginSettings(s));

    let Message::CpuLoad(_) = c.req(Message::CpuLoad(Default::default())) else { panic!() };
    Message::Quit.send(&mut c.cmd_in).unwrap();
    drop(c.cmd_out);
}

#[test]
fn workers_in_process() {
    let (ctx, h) = start(901, SandboxMode::None, 61000);
    exercise(ag_common::defaults::SERVER_PORT + 901);
    // instrument client sees the sine synth only
    let cfg = HandshakeRequest::new(0, 2, 0, 44100.0, 128);
    let (c, _) = connect(ag_common::defaults::SERVER_PORT + 901, &cfg);
    assert!(c.plugins.iter().all(|p| p.is_instrument));
    assert!(c.plugins.iter().any(|p| p.id == "builtin:sine"));
    ctx.shutdown();
    h.join().unwrap();
}

#[test]
fn sandbox_per_client() {
    let (ctx, h) = start(902, SandboxMode::Chain, 61100);
    let cfg = HandshakeRequest::new(2, 2, 0, 48000.0, 64);
    let (c, resp) = connect(ag_common::defaults::SERVER_PORT + 902, &cfg);
    assert!(resp.is_flag(HandshakeResponse::SANDBOX_ENABLED));
    drop(c);
    exercise(ag_common::defaults::SERVER_PORT + 902);
    ctx.shutdown();
    h.join().unwrap();
}

#[test]
fn rejects_wrong_version() {
    let (ctx, h) = start(903, SandboxMode::None, 61200);
    let mut m = Stream::connect_tcp(("127.0.0.1", ag_common::defaults::SERVER_PORT + 903), T).unwrap();
    let mut req = HandshakeRequest::new(2, 2, 0, 48000.0, 64);
    req.version = 3;
    req.send(&mut m).unwrap();
    assert!(HandshakeResponse::read(&mut m, Duration::from_secs(2)).is_err());
    ctx.shutdown();
    h.join().unwrap();
}
