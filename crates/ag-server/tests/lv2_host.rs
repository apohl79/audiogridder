//! Hosts the test LV2 plugin through the server's LV2 implementation.

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use ag_protocol::audio::{AudioBuffer, MidiEvent, PositionInfo};
use ag_server::processor::lv2::{Lv2Factory, find_bundles, scan_file};
use ag_server::processor::{HostCallbacks, PluginFactory, PluginInstance, ProcessContext};

#[derive(Default)]
struct Cb(AtomicU32);
impl HostCallbacks for Cb {
    fn param_value_changed(&self, _idx: usize, _v: f32) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn process(p: &mut dyn PluginInstance, input: f32, midi: &[MidiEvent]) -> (AudioBuffer<f32>, Vec<MidiEvent>) {
    let pos = PositionInfo::default();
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

fn state_value(state: &[u8], key: &str) -> i32 {
    let v: serde_json::Value = serde_json::from_slice(state).unwrap();
    let prop = v["props"].as_array().unwrap().iter().find(|p| p["key"] == key).unwrap_or_else(|| panic!("no {key} in {v}"));
    use base64::Engine;
    let b = base64::engine::general_purpose::STANDARD.decode(prop["value"].as_str().unwrap()).unwrap();
    i32::from_le_bytes(b[..4].try_into().unwrap())
}

#[test]
fn scan_create_process_state() {
    let bundle = common::test_lv2_bundle();
    assert_eq!(find_bundles(&[bundle.parent().unwrap().to_path_buf()]), vec![bundle.clone()]);
    let descs = scan_file(&bundle).expect("scan");
    assert_eq!(descs.len(), 1);
    let d = &descs[0];
    assert_eq!(d.id, "lv2:urn:audiogridder:test-gain");
    assert_eq!(d.name, "AG Test Gain LV2");
    assert_eq!((d.vendor.as_str(), d.version.as_str(), d.format.as_str()), ("AudioGridder", "1.2", "LV2"));
    assert_eq!((d.num_inputs, d.num_outputs), (2, 2));
    assert!(!d.is_instrument);
    assert_eq!(d.category, "Fx|Amplifier");

    let f = Lv2Factory::new();
    f.set_path(&d.id, bundle.clone());
    let mut p = f.create(d, 2).expect("create");
    let cb = Arc::new(Cb::default());
    p.set_callbacks(cb.clone());
    assert_eq!(p.name(), "AG Test Gain LV2");
    assert!(p.accepts_midi());
    assert_eq!((p.num_inputs(), p.num_outputs(), p.num_sidechain()), (2, 2, 0));

    // parameters: gain, mode, freq (the latency output is not one)
    let params = p.parameters();
    let names: Vec<&str> = params.iter().map(|x| x.name.as_str()).collect();
    assert_eq!(names, ["Gain", "Mode", "Frequency"]);
    assert!((params[0].current_value - 0.5).abs() < 1e-6);
    assert_eq!(params[0].label, "1.00");
    assert_eq!((params[1].num_steps, params[1].label.as_str()), (3, "Normal"));
    assert_eq!(params[1].all_values, ["Normal", "Invert", "Mute"]);
    assert_eq!(params[2].label, "1000.00 Hz");
    // logarithmic: 1000 Hz between 20 and 20000 is at log(50)/log(1000)
    assert!((params[2].current_value - (50f32.ln() / 1000f32.ln())).abs() < 1e-4);

    p.prepare(44100.0, 64).expect("prepare");
    assert_eq!(p.latency_samples(), 16);

    let (buf, _) = process(&mut *p, 0.25, &[]);
    assert!((buf.channel(0)[10] - 0.25).abs() < 1e-6);
    assert!((buf.channel(1)[10] + 0.25).abs() < 1e-6);

    p.set_param(0, 1.0); // gain 2
    assert!((p.get_param(0) - 1.0).abs() < 1e-6);
    let (buf, _) = process(&mut *p, 0.25, &[]);
    assert!((buf.channel(0)[0] - 0.5).abs() < 1e-6);
    p.set_param(1, 0.5); // invert
    let (buf, _) = process(&mut *p, 0.25, &[]);
    assert!((buf.channel(0)[0] + 0.5).abs() < 1e-6);
    p.set_param(1, 1.0); // mute
    let (buf, _) = process(&mut *p, 0.25, &[]);
    assert_eq!(buf.channel(0)[0], 0.0);

    // MIDI echo, one octave up; note ons go through the worker
    let notes = [MidiEvent { sample: 3, data: vec![0x90, 60, 100] }, MidiEvent { sample: 40, data: vec![0x80, 60, 0] }];
    let (_, out) = process(&mut *p, 0.0, &notes);
    assert_eq!(out.len(), 2);
    assert_eq!((out[0].sample, out[0].data.as_slice()), (3, &[0x90u8, 72, 100][..]));
    assert_eq!((out[1].sample, out[1].data.as_slice()), (40, &[0x80u8, 72, 0][..]));
    // the worker response is delivered before the next run()
    let t = std::time::Instant::now();
    loop {
        process(&mut *p, 0.0, &[]);
        if state_value(&p.get_state(), "urn:audiogridder:test-gain#worked") == 1 {
            break;
        }
        assert!(t.elapsed().as_secs() < 5, "the worker never answered");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }

    // presets are programs
    assert_eq!(p.programs(), ["Half"]);
    let before = cb.0.load(Ordering::Relaxed);
    p.set_program(0);
    assert!(cb.0.load(Ordering::Relaxed) >= before + 2);
    assert!((p.get_param(0) - 0.25).abs() < 1e-6);
    assert_eq!(p.get_param(1), 0.0);

    // state: ports and properties, into a fresh instance
    let state = p.get_state();
    assert_eq!(state_value(&state, "urn:audiogridder:test-gain#notes"), 1);
    let mut q = f.create(d, 2).expect("create 2");
    q.set_state(&state).expect("set_state");
    assert!((q.get_param(0) - 0.25).abs() < 1e-6);
    assert_eq!(state_value(&q.get_state(), "urn:audiogridder:test-gain#notes"), 1);
    assert!(q.set_state(b"garbage").is_err());

    // another sample rate instantiates again and keeps the state
    q.prepare(96000.0, 128).expect("prepare 96k");
    assert_eq!(state_value(&q.get_state(), "urn:audiogridder:test-gain#notes"), 1);
    assert!((q.get_param(0) - 0.25).abs() < 1e-6);
    let (buf, _) = process(&mut *q, 1.0, &[]);
    assert!((buf.channel(0)[0] - 0.5).abs() < 1e-6);
    q.release();
    p.release();
}

#[test]
fn unknown_bundle() {
    assert!(scan_file(std::path::Path::new("/nonexistent/x.lv2")).is_err());
    let f = Lv2Factory::new();
    let d = ag_protocol::types::PluginDescription { id: "lv2:urn:none".into(), ..Default::default() };
    assert!(f.create(&d, 2).is_err());
}
