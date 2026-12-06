//! `audiogridder-server`: runs the server, or one of the helper modes the
//! server spawns itself (plugin scanner, sandbox).

use std::path::PathBuf;
use std::sync::Arc;

use ag_server::config::{SandboxMode, ServerConfig};
use ag_server::scan::Scanner;
use ag_server::server::{Server, ServerContext, run_sandbox};
use anyhow::Context;
use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser)]
#[command(name = "audiogridder-server", version, about = "AudioGridder server: hosts plugins for remote DAWs")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
    #[command(flatten)]
    run: RunArgs,
}

#[derive(clap::Args, Clone)]
struct RunArgs {
    /// Server id (the master port is 55056 + id).
    #[arg(long, default_value_t = 0)]
    id: i32,
    /// Server name shown to clients.
    #[arg(long)]
    name: Option<String>,
    /// Address to bind to.
    #[arg(long)]
    host: Option<String>,
    /// Do not scan for new plugins on startup (use the cache).
    #[arg(long)]
    no_scan: bool,
    /// Sandbox mode.
    #[arg(long, value_enum)]
    sandbox: Option<SandboxArg>,
    /// Do not announce the server via mDNS.
    #[arg(long)]
    no_announce: bool,
    /// Additional CLAP folder (can be repeated).
    #[arg(long = "clap-folder")]
    clap_folders: Vec<PathBuf>,
    /// Additional VST3 folder (can be repeated).
    #[arg(long = "vst3-folder")]
    vst3_folders: Vec<PathBuf>,
    /// Do not host VST3 plugins.
    #[arg(long)]
    no_vst3: bool,
    /// Additional LV2 folder (can be repeated).
    #[arg(long = "lv2-folder")]
    lv2_folders: Vec<PathBuf>,
    /// Do not host LV2 plugins.
    #[arg(long)]
    no_lv2: bool,
    /// Save the given options to the config file.
    #[arg(long)]
    save: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum SandboxArg {
    None,
    Chain,
}

#[derive(Subcommand)]
enum Cmd {
    /// Scan one plugin bundle and print the result as JSON (used internally).
    Scan { path: PathBuf },
    /// Serve one client in a sandbox process (used internally).
    Sandbox {
        #[arg(long)]
        id: i32,
        #[arg(long)]
        client: String,
        #[arg(long)]
        handshake: String,
        #[arg(long)]
        local: bool,
    },
    /// Scan for plugins and print the plugin list.
    List {
        #[arg(long, default_value_t = 0)]
        id: i32,
        /// Forget cached results and blocklisted plugins first.
        #[arg(long)]
        wipe: bool,
    },
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.cmd {
        Some(Cmd::Scan { path }) => {
            ag_common::logging::init("scan", None, false);
            std::process::exit(ag_server::scan::run_scan_command(&path));
        }
        Some(Cmd::Sandbox { id, client, handshake, local }) => {
            ag_common::logging::init(&format!("sandbox-{client}"), Some(&format!("sandbox{id}")), true);
            std::process::exit(run_sandbox(id, &client, &handshake, local));
        }
        Some(Cmd::List { id, wipe }) => {
            ag_common::logging::init("server", None, true);
            let ctx = ServerContext::new(ServerConfig::load(id), Scanner::current_exe(), None, true);
            let report = ctx.load_plugins(true, wipe);
            for (p, e) in &report.failed {
                eprintln!("failed: {} ({e})", p.display());
            }
            for p in ctx.registry.plugins() {
                println!(
                    "{:<40} {:<8} {:<20} in={} out={}{}",
                    p.name,
                    p.format,
                    p.id,
                    p.num_inputs,
                    p.num_outputs,
                    if p.is_instrument { " [instrument]" } else { "" }
                );
            }
            Ok(())
        }
        None => run(cli.run),
    }
}

fn run(args: RunArgs) -> anyhow::Result<()> {
    ag_common::logging::init("server", Some(&format!("server{}", args.id)), true);
    let mut cfg = ServerConfig::load(args.id);
    if let Some(n) = &args.name {
        cfg.name = n.clone();
    }
    if let Some(h) = &args.host {
        cfg.host = h.clone();
    }
    if let Some(s) = args.sandbox {
        cfg.sandbox_mode = match s {
            SandboxArg::None => SandboxMode::None,
            SandboxArg::Chain => SandboxMode::Chain,
        };
    }
    if args.no_announce {
        cfg.announce = false;
    }
    cfg.clap_folders.extend(args.clap_folders.iter().cloned());
    cfg.clap_folders.sort();
    cfg.clap_folders.dedup();
    cfg.vst3_folders.extend(args.vst3_folders.iter().cloned());
    cfg.vst3_folders.sort();
    cfg.vst3_folders.dedup();
    if args.no_vst3 {
        cfg.enable_vst3 = false;
    }
    cfg.lv2_folders.extend(args.lv2_folders.iter().cloned());
    cfg.lv2_folders.sort();
    cfg.lv2_folders.dedup();
    if args.no_lv2 {
        cfg.enable_lv2 = false;
    }
    if args.save {
        cfg.save().context("saving config")?;
    }
    let exe = std::env::current_exe().ok();
    let ctx = ServerContext::new(cfg.clone(), Scanner::current_exe(), exe, true);
    ctx.load_plugins(cfg.scan_for_plugins && !args.no_scan, false);
    if !args.save {
        // keep generated values (uuid, name) stable across runs
        let _ = ctx.config().save();
    }

    let server = Server::bind(ctx.clone()).with_context(|| format!("binding port {}", cfg.port()))?;
    {
        let ctx: Arc<ServerContext> = ctx.clone();
        ctrlc::set_handler(move || {
            log::info!("shutting down");
            ctx.shutdown();
        })
        .context("installing signal handler")?;
    }
    server.run();
    let restart = ctx.restart_requested();
    drop(server);
    if restart {
        let exe = std::env::current_exe()?;
        let args: Vec<String> = std::env::args().skip(1).collect();
        log::info!("restarting {}", exe.display());
        std::process::Command::new(exe).args(args).spawn()?;
    }
    Ok(())
}
