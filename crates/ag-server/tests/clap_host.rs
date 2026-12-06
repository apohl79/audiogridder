//! Hosts the test CLAP plugin through the server's CLAP implementation.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use ag_protocol::audio::{AudioBuffer, MidiEvent, PositionInfo};
use ag_server::processor::clap::{ClapFactory, scan_file};
use ag_server::processor::{HostCallbacks, PluginFactory, ProcessContext};

#[derive(Default)]
struct Cb(AtomicU32);
impl HostCallbacks for Cb {
    fn param_value_changed(&self, _idx: usize, _v: f32) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

#[test]
fn scan_create_process_state() {
    let bundle = common::test_clap_bundle();
    let descs = scan_file(&bundle).expect("scan");
    assert_eq!(descs.len(), 1);
    let d = &descs[0];
    assert_eq!(d.id, "clap:com.audiogridder.test-gain");
    assert_eq!(d.name, "AG Test Gain");
    assert_eq!((d.num_inputs, d.num_outputs), (2, 2));
    assert!(!d.is_instrument);
    assert_eq!(d.category, "Fx|Utility");

    let f = ClapFactory::new();
    f.set_path(&d.id, bundle.clone());
    let mut p = f.create(d, 2).expect("create");
    p.set_callbacks(Arc::new(Cb::default()));
    assert_eq!(p.name(), "AG Test Gain");
    assert!(p.supports_double());
    assert!(p.accepts_midi());
    assert!(!p.has_editor());

    let params = p.parameters();
    assert_eq!(params.len(), 1);
    assert_eq!(params[0].name, "Gain");
    assert!((params[0].default_value - 0.5).abs() < 1e-6);
    assert_eq!(params[0].label, "1.00x");

    // set a parameter while not processing (goes through params.flush)
    p.set_param(0, 0.25);
    assert!((p.get_param(0) - 0.25).abs() < 1e-6);

    p.prepare(48000.0, 64).unwrap();
    assert_eq!(p.latency_samples(), 32);

    let pos = PositionInfo { bpm: Some(120.0), is_playing: true, ..Default::default() };
    let mut buf = AudioBuffer::<f32>::new(2, 64);
    buf.channel_mut(0).fill(1.0);
    buf.channel_mut(1).fill(-1.0);
    let midi = vec![MidiEvent { sample: 5, data: vec![0x90, 64, 127] }];
    let mut midi_out = Vec::new();
    p.process_f32(ProcessContext {
        buffer: &mut buf,
        main_in: 2,
        main_out: 2,
        sidechain: 0,
        midi_in: &midi,
        midi_out: &mut midi_out,
        pos: &pos,
    });
    // gain 0.25 of the 0..2 range = 0.5x
    assert!((buf.channel(0)[0] - 0.5).abs() < 1e-6);
    assert!((buf.channel(1)[63] + 0.5).abs() < 1e-6);
    assert_eq!(midi_out, midi, "note echo");

    // automation while processing (sent as events with the next block)
    p.set_param(0, 1.0);
    let mut bufd = AudioBuffer::<f64>::new(2, 64);
    bufd.channel_mut(0).fill(1.0);
    p.process_f64(ProcessContext {
        buffer: &mut bufd,
        main_in: 2,
        main_out: 2,
        sidechain: 0,
        midi_in: &[],
        midi_out: &mut Vec::new(),
        pos: &pos,
    });
    assert!((bufd.channel(0)[10] - 2.0).abs() < 1e-9);

    // state roundtrip into a second instance
    let state = p.get_state();
    assert_eq!(state.len(), 8);
    let mut p2 = f.create(d, 2).unwrap();
    p2.set_state(&state).unwrap();
    assert!((p2.get_param(0) - 1.0).abs() < 1e-6);
    p.release();
}

#[test]
fn folder_scan_cache_and_blocklist() {
    use ag_server::config::ServerConfig;
    use ag_server::scan::{Blocklist, PluginCache, Scanner, scan};

    let bundle = common::test_clap_bundle();
    let dir = tempfile::tempdir().unwrap();
    std::fs::copy(&bundle, dir.path().join("good.clap")).unwrap();
    std::fs::write(dir.path().join("broken.clap"), b"not a shared object").unwrap();

    let cfg = ServerConfig {
        clap_folders: vec![dir.path().into()],
        clap_no_standard_folders: true,
        vst3_no_standard_folders: true,
        lv2_no_standard_folders: true,
        ..Default::default()
    };
    let (mut cache, mut block) = (PluginCache::default(), Blocklist::default());
    let r = scan(&cfg, &mut cache, &mut block, &Scanner::InProcess, &|_| {});
    assert_eq!(r.scanned, 1);
    assert_eq!(r.failed.len(), 1);
    assert!(block.bundles.keys().any(|p| p.ends_with("broken.clap")));
    assert_eq!(cache.plugins().len(), 1);

    // second run: everything comes from the cache or the blocklist
    let r = scan(&cfg, &mut cache, &mut block, &Scanner::InProcess, &|_| {});
    assert_eq!((r.scanned, r.cached, r.skipped_blocklisted), (0, 1, 1));

    // removed bundles disappear from the cache
    std::fs::remove_file(dir.path().join("good.clap")).unwrap();
    scan(&cfg, &mut cache, &mut block, &Scanner::InProcess, &|_| {});
    assert!(cache.plugins().is_empty());
}
