//! Hosts the test VST3 plugin (separate processor and controller) through
//! the server's VST3 implementation.

#![cfg(not(target_os = "macos"))]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use ag_protocol::audio::{AudioBuffer, MidiEvent, PositionInfo};
use ag_server::processor::vst3::{Vst3Factory, scan_file};
use ag_server::processor::{HostCallbacks, PluginFactory, PluginInstance, ProcessContext};

#[derive(Default)]
struct Cb(AtomicU32);
impl HostCallbacks for Cb {
    fn param_value_changed(&self, _idx: usize, _v: f32) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn process(p: &mut dyn PluginInstance, input: f32, midi: &[MidiEvent]) -> (AudioBuffer<f32>, Vec<MidiEvent>) {
    let pos = PositionInfo { bpm: Some(120.0), is_playing: true, ppq_position: Some(4.0), ..Default::default() };
    let mut buf = AudioBuffer::<f32>::new(2, 64);
    buf.channel_mut(0).fill(input);
    buf.channel_mut(1).fill(-input);
    let mut midi_out = Vec::new();
    p.process_f32(ProcessContext {
        buffer: &mut buf,
        main_in: 2,
        main_out: 2,
        sidechain: 0,
        midi_in: midi,
        midi_out: &mut midi_out,
        pos: &pos,
    });
    (buf, midi_out)
}

#[test]
fn scan_create_process_state() {
    let bundle = common::test_vst3_bundle();
    let descs = scan_file(&bundle).expect("scan");
    assert_eq!(descs.len(), 1, "only the audio module class is a plugin");
    let d = &descs[0];
    assert!(d.id.starts_with("vst3:") && d.id.len() == 5 + 32, "{}", d.id);
    assert_eq!(d.name, "AG Test Gain VST3");
    assert_eq!((d.vendor.as_str(), d.version.as_str(), d.format.as_str()), ("AudioGridder", "1.0.0", "VST3"));
    assert_eq!((d.num_inputs, d.num_outputs), (2, 2));
    assert!(!d.is_instrument);
    assert_eq!(d.category, "Fx|Tools");

    let f = Vst3Factory::new();
    f.set_path(&d.id, bundle.clone());
    let mut p = f.create(d, 2).expect("create");
    let cb = Arc::new(Cb::default());
    p.set_callbacks(cb.clone());
    assert_eq!(p.name(), "AG Test Gain VST3");
    assert!(p.accepts_midi());

    let params = p.parameters();
    assert_eq!(params.len(), 1);
    assert_eq!(params[0].name, "Gain");
    assert_eq!(params[0].label, "1.00 x");
    assert!((params[0].default_value - 0.5).abs() < 1e-6);
    assert!(params[0].is_automatable);

    // before processing: the value goes to the controller now and to the
    // processor with the first block
    p.set_param(0, 0.25);
    assert!((p.get_param(0) - 0.25).abs() < 1e-6);
    p.prepare(48000.0, 64).unwrap();
    assert_eq!(p.latency_samples(), 32);

    let (buf, midi_out) = process(p.as_mut(), 1.0, &[MidiEvent { sample: 5, data: vec![0x90, 60, 100] }]);
    assert!((buf.channel(0)[0] - 0.5).abs() < 1e-6, "gain 0.25 normalized = 0.5x, got {}", buf.channel(0)[0]);
    assert!((buf.channel(1)[63] + 0.5).abs() < 1e-6);
    assert_eq!(midi_out, vec![MidiEvent { sample: 5, data: vec![0x90, 72, 100] }], "note echo one octave up");

    // automation while processing
    p.set_param(0, 1.0);
    let (buf, _) = process(p.as_mut(), 1.0, &[MidiEvent { sample: 1, data: vec![0x80, 60, 0] }]);
    assert!((buf.channel(0)[10] - 2.0).abs() < 1e-6);
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!((p.get_param(0) - 1.0).abs() < 1e-6);
    assert!(p.parameters()[0].label.starts_with("2.00"));

    // state: component + controller
    let state = p.get_state();
    assert_eq!(&state[..4], b"AGV3");
    let mut q = f.create(d, 2).expect("second instance");
    q.set_state(&state).unwrap();
    assert!((q.get_param(0) - 1.0).abs() < 1e-6, "controller got the component state");
    q.prepare(44100.0, 64).unwrap();
    let (buf, _) = process(q.as_mut(), 0.5, &[]);
    assert!((buf.channel(0)[0] - 1.0).abs() < 1e-6, "processor got the state");
    assert!(q.set_state(b"AGV3\xff\xff").is_err());

    p.release();
    drop(p);
    drop(q);
}

#[test]
fn mono_request_keeps_the_supported_layout() {
    let bundle = common::test_vst3_bundle();
    let d = scan_file(&bundle).unwrap().remove(0);
    let f = Vst3Factory::new();
    f.set_path(&d.id, bundle);
    // the test plugin only does stereo
    let p = f.create(&d, 1).expect("create");
    assert_eq!((p.num_inputs(), p.num_outputs()), (2, 2));
    assert!(f.create(&ag_protocol::types::PluginDescription { id: "vst3:00".into(), ..d.clone() }, 2).is_err());
}
