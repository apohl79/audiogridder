//! Client library against an in-process server with the builtin plugins.

use std::sync::Arc;
use std::time::Duration;

use ag_client::{Client, ClientConfig, Event};
use ag_common::ServerInfo;
use ag_protocol::audio::{AudioBuffer, MidiEvent, PositionInfo};
use ag_server::config::{SandboxMode, ServerConfig};
use ag_server::scan::Scanner;
use ag_server::server::{Server, ServerContext};

fn init_env() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let dir = std::env::temp_dir().join(format!("ag-client-e2e-{}", std::process::id()));
        unsafe { std::env::set_var("AG_CONFIG_DIR", dir) };
    });
}

struct TestServer {
    ctx: Arc<ServerContext>,
    thread: Option<std::thread::JoinHandle<()>>,
    id: i32,
}

impl TestServer {
    fn start(id: i32, local_mode: bool) -> Self {
        init_env();
        let cfg = ServerConfig {
            id,
            announce: false,
            local_mode,
            sandbox_mode: SandboxMode::None,
            worker_port: 62000 + (id as u16 % 100) * 10,
            worker_port_max: 62000 + (id as u16 % 100) * 10 + 9,
            enable_clap: false,
            ..Default::default()
        };
        let ctx = ServerContext::new(cfg, Scanner::InProcess, None, false);
        ctx.load_plugins(false, false);
        let server = Server::bind(ctx.clone()).unwrap();
        let thread = Some(std::thread::spawn(move || server.run()));
        Self { ctx, thread, id }
    }

    fn client_cfg(&self) -> ClientConfig {
        ClientConfig { server: ServerInfo::new("127.0.0.1", self.id), samples_per_block: 64, ..Default::default() }
    }

    fn stop(&mut self) {
        self.ctx.shutdown();
        if let Some(t) = self.thread.take() {
            t.join().unwrap();
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn block(n: usize, ch: usize, v: f32) -> AudioBuffer<f32> {
    let mut b = AudioBuffer::new(ch, n);
    for c in 0..ch {
        b.channel_mut(c).fill(v);
    }
    b
}

#[test]
fn chain_control_and_sync_streaming() {
    let srv = TestServer::start(701, false);
    let client = Client::new(srv.client_cfg());
    client.connect().unwrap();
    assert!(!client.is_sandboxed());
    assert!(client.plugins().iter().any(|p| p.id == "builtin:gain"));

    let p = client.add_plugin("builtin:gain", "", "Default", 0).unwrap();
    assert_eq!(p.result.name, "AG Gain");
    assert_eq!(p.presets.len(), 4);
    assert_eq!(p.parameters.channels[0].len(), 1);
    client.set_preset(0, 0, 1).unwrap(); // -6 dB
    assert!((client.get_parameter(0, 0, 0).unwrap() - (54.0 / 72.0)).abs() < 1e-4);

    let mut st = client.streamer::<f32>(0).unwrap();
    let mut buf = block(64, 2, 1.0);
    assert!(st.process(&mut buf, &mut Vec::new(), &PositionInfo::default()));
    assert!((buf.channel(0)[0] - 0.501).abs() < 1e-3);
    assert_eq!(st.latency_samples(), 0);

    client.set_parameter(0, 0, 0, 0.0).unwrap(); // -60 dB
    // set_parameter does not wait for an answer: a request orders it
    assert_eq!(client.get_parameter(0, 0, 0).unwrap(), 0.0);
    let mut buf = block(64, 2, 1.0);
    st.process(&mut buf, &mut Vec::new(), &PositionInfo::default());
    assert!(buf.channel(1)[3] < 0.002);

    let settings = client.get_plugin_settings(0).unwrap();
    client.add_plugin("builtin:gain", &settings, "", 0).unwrap();
    assert_eq!(client.get_parameter(1, 0, 0).unwrap(), 0.0);
    client.set_bypass(0, true).unwrap();
    client.exchange_plugins(0, 1).unwrap();
    client.del_plugin(1).unwrap();
    assert!(client.del_plugin(4).is_err());
    assert_eq!(client.recents().unwrap().len(), 1);
    assert_eq!(client.server_load().unwrap().workers, 1);
    client.close();
}

#[test]
fn buffered_streaming_latency_is_exact() {
    let srv = TestServer::start(702, false);
    let client = Client::new(srv.client_cfg());
    client.connect().unwrap();
    client.add_plugin("builtin:delay", "", "", 0).unwrap();
    client.set_parameter(0, 0, 0, 100.0 / 4096.0).unwrap(); // 100 samples
    client.get_parameter(0, 0, 0).unwrap(); // wait until applied
    let mut st = client.streamer::<f32>(2).unwrap();

    // impulse in sample 10 of the first block
    let mut out = Vec::new();
    let start = std::time::Instant::now();
    let block_dur = Duration::from_secs_f64(64.0 / 48000.0);
    for i in 0..20 {
        // real time pace, like a sound card
        if let Some(d) = (start + block_dur * i).checked_duration_since(std::time::Instant::now()) {
            std::thread::sleep(d);
        }
        let mut b = block(64, 2, 0.0);
        if i == 0 {
            b.channel_mut(0)[10] = 1.0;
        }
        st.process(&mut b, &mut Vec::new(), &PositionInfo::default());
        out.extend_from_slice(b.channel(0));
    }
    let peak = out.iter().position(|v| *v > 0.5).expect("impulse lost");
    assert_eq!(st.latency_samples(), 2 * 64 + 100);
    assert_eq!(peak, 10 + st.latency_samples());
    assert_eq!(st.stats().underruns.load(std::sync::atomic::Ordering::Relaxed), 0);
}

#[test]
fn instrument_with_midi_and_double_precision() {
    let srv = TestServer::start(703, false);
    let cfg = ClientConfig { channels_in: 0, channels_out: 4, double_precision: true, ..srv.client_cfg() };
    let client = Client::new(cfg);
    client.connect().unwrap();
    assert!(client.plugins().iter().all(|p| p.is_instrument));
    client.add_plugin("builtin:sine", "", "", 0).unwrap();
    let mut st = client.streamer::<f64>(0).unwrap();
    let mut b = AudioBuffer::<f64>::new(4, 64);
    let mut midi = vec![MidiEvent { sample: 0, data: vec![0x90, 57, 120] }];
    st.process(&mut b, &mut midi, &PositionInfo::default());
    assert!(b.channel(0).iter().any(|v| v.abs() > 0.01));
    assert_eq!(b.channel(0), b.channel(1));
    assert!(b.channel(2).iter().all(|v| *v == 0.0), "sine is stereo");
}

#[test]
fn only_active_channels_are_processed() {
    let srv = TestServer::start(704, false);
    let mut active = ag_common::ChannelSet::new(0, true);
    active.set_num_channels(4, 4);
    for ch in [0, 2] {
        active.set_input_active(ch, true);
        active.set_output_active(ch, true);
    }
    let cfg = ClientConfig { channels_in: 4, channels_out: 4, active_channels: active.to_bits(), ..srv.client_cfg() };
    let client = Client::new(cfg);
    client.connect().unwrap();
    client.add_plugin("builtin:gain", "", "", 0).unwrap();
    client.set_preset(0, 0, 2).unwrap(); // +6 dB
    let mut st = client.streamer::<f32>(0).unwrap();
    let mut b = AudioBuffer::new(4, 64);
    for ch in 0..4 {
        b.channel_mut(ch).fill(ch as f32 + 1.0);
    }
    st.process(&mut b, &mut Vec::new(), &PositionInfo::default());
    assert!((b.channel(0)[0] - 1.995).abs() < 1e-2);
    assert!((b.channel(2)[0] - 5.986).abs() < 1e-2);
    assert_eq!(b.channel(1)[0], 0.0);
    assert_eq!(b.channel(3)[0], 0.0);
}

#[test]
fn disconnect_is_reported() {
    let mut srv = TestServer::start(705, false);
    let client = Client::new(srv.client_cfg());
    client.connect().unwrap();
    let mut st = client.streamer::<f32>(0).unwrap();
    srv.stop();
    let ev = client.events().recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(ev, Event::Disconnected);
    assert!(!client.is_connected());
    let mut b = block(64, 2, 1.0);
    for _ in 0..3 {
        st.process(&mut b, &mut Vec::new(), &PositionInfo::default());
    }
    assert!(!st.is_ok());
    assert!(client.add_plugin("builtin:gain", "", "", 0).is_err());
}

#[cfg(unix)]
#[test]
fn local_socket_mode() {
    let srv = TestServer::start(706, true);
    assert!(ag_common::defaults::server_socket(706).exists());
    let client = Client::new(srv.client_cfg());
    client.connect().unwrap();
    client.add_plugin("builtin:gain", "", "", 0).unwrap();
    let mut st = client.streamer::<f32>(1).unwrap();
    for _ in 0..4 {
        let mut b = block(64, 2, 1.0);
        assert!(st.process(&mut b, &mut Vec::new(), &PositionInfo::default()));
    }
}
