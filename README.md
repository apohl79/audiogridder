# AudioGridder (Rust)

AudioGridder is a network bridge for audio and MIDI that offloads the DSP
processing of audio plugins to remote computers. Run the AudioGridder server
on a machine with spare CPU, insert the AudioGridder plugin in your DAW, and
build remote effect chains or instruments: the remote plugins run on the
server, audio and MIDI travel over the network, and the latency is reported to
the DAW so it can be compensated.

This branch is a rewrite of [AudioGridder](https://github.com/apohl79/audiogridder)
(C++/JUCE, by Andreas Pohl) in 100% Rust. It is **alpha** software.

## Workspace

| crate | what it is |
|---|---|
| `ag-protocol` | wire protocol: handshake, framed command messages, audio/MIDI blocks, TCP and Unix sockets |
| `ag-common` | channel sets and mapping, config files, logging, metrics, mDNS discovery |
| `ag-server` | `audiogridder-server`: plugin host (CLAP, VST3, LV2 and builtin plugins), scanning, per client workers, sandboxing |
| `ag-client` | client library: connection, remote chain control, synchronous or buffered audio streaming |
| `ag-plugin` | the DAW plugin, VST3 and CLAP, effect and instrument (nih-plug + egui) |
| `ag-monitor` | `audiogridder-monitor`: server browser, plugin lists, streaming benchmark |
| `ag-test-clap` | small CLAP plugin used by the tests |
| `ag-test-vst3` | small VST3 plugin (separate processor and controller) used by the tests |
| `ag-test-lv2` | small LV2 plugin (worker, state, MIDI atoms) used by the tests |

## Building

Requires a recent stable Rust (edition 2024). On Linux the plugin GUI needs the
X11/GL development packages (see `.github/workflows/ci.yml`).

```sh
cargo build --release                         # server, monitor, libraries
cargo test --workspace
cargo xtask bundle ag-plugin --release        # target/bundled/AudioGridder.{vst3,clap}
```

## Server

```sh
audiogridder-server                           # id 0, scans the default CLAP, VST3 and LV2 folders
audiogridder-server --id 1 --name studio-pc --clap-folder ~/my-clap --vst3-folder ~/my-vst3 --lv2-folder ~/my-lv2
audiogridder-server --no-vst3 --no-lv2        # CLAP and builtin plugins only
audiogridder-server --sandbox chain           # one process per client
audiogridder-server list                      # print the known plugins
audiogridder-server scan /path/plugin.clap    # what the scanner child process does (.clap, .vst3 or .lv2)
```

The server listens on TCP port `55056 + id` and announces itself on the local
network (`_audiogridder._tcp`). Clients on the same machine use Unix domain
sockets. Plugins are scanned in a child process, so a crashing plugin is added to
a blocklist instead of taking the server down. The configuration lives in
`~/.audiogridder/` (override with `AG_CONFIG_DIR`).

## Plugin

Copy `AudioGridder.vst3` or `AudioGridder.clap` to your plugin folder. Two
plugins are exported: **AudioGridder** (effect, with an optional sidechain
input) and **AudioGridder Instrument**. In the plugin window, pick a server
(found automatically on the network, or typed as `host[:id]`), then add remote
plugins to the chain. Parameters can be edited in the generic editor and bound to
32 automation slots that the DAW can automate. The chain and the plugin states
are saved with the project and restored when the server comes back.

`Buffers` sets how many blocks are buffered: `0` is synchronous (no added
latency, the network round trip must fit into one block), higher values trade
latency for robustness on slow networks.

## Monitor

```sh
audiogridder-monitor servers --watch
audiogridder-monitor plugins studio-pc
audiogridder-monitor bench 192.168.1.20:1 --block 128 --buffers 1
audiogridder-monitor edit studio-pc vst3:<id>  # load a plugin and open its editor on the server
```

## Differences with the C++ version

- Protocol version 14, not compatible with the C++ plugin and server (v13).
- The server hosts CLAP, VST3 and LV2 plugins and a few builtin plugins. VST2
  and AU hosting are not implemented. VST3 hosting works on Linux; the
  Windows code path is written but untested, and macOS is not supported yet.
  VST3 plugins are processed in 32 bit (64 bit chains are converted).
- VST3 editors open in an X11 window on the server (Linux, XWayland works).
- LV2 bundles are read with a built in Turtle parser (no lilv). Supported:
  audio, control, CV and atom (MIDI) ports, URID map, options, worker, log,
  state (saved as JSON) and presets (shown as programs). LV2 plugin UIs are
  not supported, use the generic editor. `LV2_PATH` overrides the default
  folders.
- Remote plugin UIs are not streamed: a plugin editor opens on the server
  machine, and the DAW plugin offers a generic parameter editor instead.
- The plugin is VST3/CLAP only (no AU/AAX/VST2) and the system tray app is
  replaced by the `audiogridder-monitor` command line tool.
- Tested on Linux. macOS and Windows are not tested yet.

## License

MIT, see [COPYING](COPYING). The original AudioGridder is © Andreas Pohl.
