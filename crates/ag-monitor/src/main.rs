//! `audiogridder-monitor`: finds servers on the network, lists their
//! plugins and measures how well audio streams to them.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ag_client::{Client, ClientConfig};
use ag_common::ServerInfo;
use ag_common::discovery::Browser;
use ag_protocol::audio::{AudioBuffer, PositionInfo};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "audiogridder-monitor", version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Shows the servers announced on the local network (mDNS).
    Servers {
        /// Keep watching and print changes.
        #[arg(short, long)]
        watch: bool,
        /// Seconds to wait for announcements.
        #[arg(short, long, default_value_t = 2.0)]
        timeout: f64,
    },
    /// Lists the plugins of a server.
    Plugins {
        /// host[:id] or a server name found by mDNS
        server: String,
        /// Show instruments instead of effects.
        #[arg(short, long)]
        instruments: bool,
    },
    /// Loads a plugin on a server and opens its editor there, until the
    /// editor is closed or Ctrl-C.
    Edit {
        server: String,
        /// Plugin id (see `plugins`).
        plugin: String,
        /// Load the plugin in an instrument chain.
        #[arg(short, long)]
        instrument: bool,
    },
    /// Streams audio through a server and reports round trip times.
    Bench {
        server: String,
        #[arg(long, default_value_t = 48000.0)]
        sample_rate: f64,
        #[arg(long, default_value_t = 256)]
        block: usize,
        #[arg(long, default_value_t = 2)]
        channels: usize,
        /// Number of buffers (0 = synchronous).
        #[arg(long, default_value_t = 0)]
        buffers: usize,
        /// Seconds of audio to stream.
        #[arg(long, default_value_t = 5.0)]
        seconds: f64,
        /// Plugin to load in the chain.
        #[arg(long, default_value = "builtin:gain")]
        plugin: String,
    },
}

fn main() {
    ag_common::logging::init("monitor", None, true);
    let cli = Cli::parse();
    let res = match cli.cmd {
        Cmd::Servers { watch, timeout } => servers(watch, timeout),
        Cmd::Plugins { server, instruments } => plugins(&server, instruments),
        Cmd::Edit { server, plugin, instrument } => edit(&server, &plugin, instrument),
        Cmd::Bench { server, sample_rate, block, channels, buffers, seconds, plugin } => {
            bench(&server, sample_rate, block, channels, buffers, seconds, &plugin)
        }
    };
    if let Err(e) = res {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

type Result<T> = std::result::Result<T, String>;

fn print_servers(list: &[ServerInfo]) {
    if list.is_empty() {
        println!("no server found");
        return;
    }
    println!("{:<28} {:<22} {:>6} {:>7}  VERSION", "NAME", "ADDRESS", "LOAD", "LOCAL");
    for s in list {
        println!(
            "{:<28} {:<22} {:>5.0}% {:>7}  {}",
            s.display_name(),
            format!("{}:{}", s.host, s.port()),
            s.load,
            if s.local_mode { "yes" } else { "no" },
            s.version
        );
    }
}

fn servers(watch: bool, timeout: f64) -> Result<()> {
    let browser = Browser::start().map_err(|e| e.to_string())?;
    std::thread::sleep(Duration::from_secs_f64(timeout));
    print_servers(&browser.servers());
    if watch {
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let _ = ctrlc::set_handler(move || s.store(true, Ordering::SeqCst));
        browser.on_change(|list| {
            println!();
            print_servers(list);
        });
        while !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

/// Accepts `host[:id]` or the name of a server announced by mDNS.
fn resolve(server: &str) -> Result<ServerInfo> {
    if let Ok(b) = Browser::start() {
        let t = Instant::now();
        while t.elapsed() < Duration::from_millis(1500) {
            if let Some(s) = b.servers().into_iter().find(|s| s.name.eq_ignore_ascii_case(server)) {
                return Ok(s);
            }
            std::thread::sleep(Duration::from_millis(100));
            if ServerInfo::parse(server).is_some_and(|s| s.host.contains('.') || s.host == "localhost") {
                break;
            }
        }
    }
    ServerInfo::parse(server).ok_or_else(|| format!("invalid server: {server}"))
}

fn connect(server: &str, cfg: ClientConfig) -> Result<Client> {
    let info = resolve(server)?;
    let client = Client::new(ClientConfig { server: info.clone(), ..cfg });
    client.connect().map_err(|e| format!("{}: {e}", info.display_name()))?;
    Ok(client)
}

fn plugins(server: &str, instruments: bool) -> Result<()> {
    let cfg = if instruments { ClientConfig { channels_in: 0, channels_out: 2, ..Default::default() } } else { ClientConfig::default() };
    let client = connect(server, cfg)?;
    let list = client.plugins();
    println!("{:<40} {:<24} {:<6} ID", "NAME", "VENDOR", "FORMAT");
    for p in &list {
        println!("{:<40} {:<24} {:<6} {}", p.name, p.vendor, p.format, p.id);
    }
    println!("{} plugins", list.len());
    client.close();
    Ok(())
}

fn edit(server: &str, plugin: &str, instrument: bool) -> Result<()> {
    let cfg = if instrument { ClientConfig { channels_in: 0, channels_out: 2, ..Default::default() } } else { ClientConfig::default() };
    let client = connect(server, cfg)?;
    let p = client.add_plugin(plugin, "", "", 0).map_err(|e| format!("loading {plugin}: {e}"))?;
    if !p.result.has_editor {
        return Err(format!("{} has no editor", p.result.name));
    }
    client.edit_plugin(0, 0).map_err(|e| e.to_string())?;
    println!("editor of {} open on {}, close it or press Ctrl-C", p.result.name, server);
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    let _ = ctrlc::set_handler(move || s.store(true, Ordering::SeqCst));
    while !stop.load(Ordering::SeqCst) {
        match client.events().recv_timeout(Duration::from_millis(100)) {
            Ok(ag_client::Event::EditorClosed(_)) => {
                println!("editor closed");
                break;
            }
            Ok(ag_client::Event::Disconnected) => return Err("server disconnected".into()),
            _ => {}
        }
    }
    let _ = client.hide_plugin();
    client.close();
    Ok(())
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

fn bench(server: &str, sample_rate: f64, block: usize, channels: usize, buffers: usize, seconds: f64, plugin: &str) -> Result<()> {
    let cfg = ClientConfig {
        channels_in: channels as i32,
        channels_out: channels as i32,
        sample_rate,
        samples_per_block: block as i32,
        ..Default::default()
    };
    let client = connect(server, cfg)?;
    client.add_plugin(plugin, "", "", 0).map_err(|e| format!("loading {plugin}: {e}"))?;
    let mut st = client.streamer::<f32>(buffers).map_err(|e| e.to_string())?;
    let block_dur = Duration::from_secs_f64(block as f64 / sample_rate);
    let blocks = ((seconds * sample_rate) / block as f64).ceil() as usize;
    let mut times = Vec::with_capacity(blocks);
    let mut late = 0;
    let mut buf = AudioBuffer::<f32>::new(channels, block);
    let mut midi = Vec::new();
    let start = Instant::now();
    for i in 0..blocks {
        // keep real time pace like a sound card would
        let due = start + block_dur * i as u32;
        if let Some(d) = due.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
        let t = Instant::now();
        if !st.process(&mut buf, &mut midi, &PositionInfo::default()) {
            return Err("streaming failed".into());
        }
        let e = t.elapsed();
        if e > block_dur {
            late += 1;
        }
        times.push(e.as_secs_f64() * 1000.0);
    }
    times.sort_by(|a, b| a.total_cmp(b));
    let stats = st.stats();
    println!("server         {}", resolve(server).map(|s| s.display_name()).unwrap_or_default());
    println!("blocks         {blocks} x {block} samples @ {sample_rate} Hz ({:.2} ms)", block_dur.as_secs_f64() * 1000.0);
    println!("mode           {}", if buffers == 0 { "synchronous".to_string() } else { format!("{buffers} buffers") });
    println!(
        "callback ms    p50 {:.3}  p95 {:.3}  p99 {:.3}  max {:.3}",
        percentile(&times, 0.5),
        percentile(&times, 0.95),
        percentile(&times, 0.99),
        percentile(&times, 1.0)
    );
    println!("late blocks    {late}");
    println!("underruns      {}", stats.underruns.load(Ordering::Relaxed));
    println!("latency        {} samples", st.latency_samples());
    client.close();
    Ok(())
}
