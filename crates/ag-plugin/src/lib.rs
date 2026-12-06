//! The AudioGridder DAW plugin.
//!
//! Two plugins are exported from the same binary, as VST3 and CLAP:
//! **AudioGridder** (effect, with sidechain input) and **AudioGridder
//! Instrument** (MIDI in, no audio input). Both stream their audio to an
//! AudioGridder server that runs the actual plugin chain.

// the export macros of nih-plug trigger this lint
#![allow(semicolon_in_expressions_from_macros)]

mod editor;
mod manager;
pub mod state;

use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use ag_protocol::audio::{AudioBuffer, MidiEvent, PositionInfo};
use nih_plug::prelude::*;
use nih_plug_egui::EguiState;
use parking_lot::RwLock;

use crate::manager::{AudioConfig, Cmd, Manager};
use crate::state::{NUM_SLOTS, PersistState};

#[derive(Params)]
pub struct SlotParams {
    #[id = "slot"]
    pub value: FloatParam,
}

#[derive(Params)]
pub struct AgParams {
    #[persist = "editor-state"]
    editor_state: Arc<EguiState>,
    #[persist = "ag-state"]
    pub state: Arc<RwLock<PersistState>>,
    /// Generic automation slots that can be bound to remote parameters.
    #[nested(array, group = "Automation")]
    pub slots: Vec<SlotParams>,
}

impl Default for AgParams {
    fn default() -> Self {
        Self {
            editor_state: EguiState::from_size(820, 520),
            state: Arc::new(RwLock::new(PersistState::default())),
            slots: (0..NUM_SLOTS)
                .map(|i| SlotParams {
                    value: FloatParam::new(format!("Slot {}", i + 1), 0.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                        .with_step_size(0.0001),
                })
                .collect(),
        }
    }
}

/// Shared implementation of both variants.
pub struct Core {
    params: Arc<AgParams>,
    manager: Option<Manager>,
    instrument: bool,
    buf: AudioBuffer<f32>,
    midi: Vec<MidiEvent>,
    last_slots: Vec<f32>,
    reported_latency: u32,
    channels: (usize, usize, usize),
}

impl Core {
    fn new(instrument: bool) -> Self {
        Self {
            params: Arc::new(AgParams::default()),
            manager: None,
            instrument,
            buf: AudioBuffer::default(),
            midi: Vec::with_capacity(512),
            last_slots: vec![f32::NAN; NUM_SLOTS],
            reported_latency: 0,
            channels: (0, 2, 0),
        }
    }

    fn manager(&mut self) -> &Manager {
        let (state, inst) = (self.params.state.clone(), self.instrument);
        self.manager.get_or_insert_with(|| Manager::start(state, inst))
    }

    fn editor(&mut self) -> Option<Box<dyn Editor>> {
        let shared = self.manager().shared.clone();
        editor::create(self.params.editor_state.clone(), shared)
    }

    fn initialize(&mut self, layout: &AudioIOLayout, cfg: &BufferConfig) -> bool {
        let ch_in = layout.main_input_channels.map(|c| c.get() as usize).unwrap_or(0);
        let ch_out = layout.main_output_channels.map(|c| c.get() as usize).unwrap_or(0);
        let ch_sc = layout.aux_input_ports.first().map(|c| c.get() as usize).unwrap_or(0);
        self.channels = (ch_in, ch_out, ch_sc);
        let block = cfg.max_buffer_size.max(1) as usize;
        self.buf.set_size((ch_in + ch_sc).max(ch_out), block);
        let audio = AudioConfig {
            sample_rate: cfg.sample_rate as f64,
            block_size: block,
            channels_in: ch_in,
            channels_out: ch_out,
            channels_sc: ch_sc,
        };
        self.manager().shared.send(Cmd::Configure(audio));
        true
    }

    fn process<P: Plugin>(&mut self, buffer: &mut Buffer, aux: &mut AuxiliaryBuffers, ctx: &mut impl ProcessContext<P>) -> ProcessStatus {
        let Some(manager) = &self.manager else { return ProcessStatus::Normal };
        let shared = &manager.shared;

        // automation slots
        if let Some(state) = self.params.state.try_read() {
            for (i, slot) in self.params.slots.iter().enumerate() {
                let v = slot.value.value();
                if v != self.last_slots[i] {
                    let first = self.last_slots[i].is_nan();
                    self.last_slots[i] = v;
                    if let (false, Some(Some(t))) = (first, state.slots.get(i)) {
                        shared.send(Cmd::SetParam { plugin: t.plugin, channel: t.channel, param: t.param, value: v });
                    }
                }
            }
        }

        let t = ctx.transport();
        let pos = PositionInfo {
            bpm: t.tempo,
            time_sig_numerator: t.time_sig_numerator.unwrap_or(4),
            time_sig_denominator: t.time_sig_denominator.unwrap_or(4),
            time_in_samples: t.pos_samples(),
            time_in_seconds: t.pos_seconds(),
            ppq_position: t.pos_beats(),
            ppq_position_of_last_bar_start: t.bar_start_pos_beats(),
            loop_start_ppq: t.loop_range_beats().map(|r| r.0),
            loop_end_ppq: t.loop_range_beats().map(|r| r.1),
            is_playing: t.playing,
            is_recording: t.recording,
            is_looping: t.loop_range_beats().is_some(),
        };

        self.midi.clear();
        while let Some(ev) = ctx.next_event() {
            let timing = ev.timing();
            if let Some(nih_plug::midi::MidiResult::Basic(data)) = ev.as_midi() {
                self.midi.push(MidiEvent { sample: timing as i32, data: data.to_vec() });
            }
        }

        let n = buffer.samples();
        let (ch_in, ch_out, ch_sc) = self.channels;
        let width = (ch_in + ch_sc).max(ch_out);
        self.buf.set_size(width, n);
        {
            let main = buffer.as_slice();
            for ch in 0..ch_in.min(main.len()) {
                self.buf.channel_mut(ch).copy_from_slice(&main[ch][..n]);
            }
            if let Some(sc) = aux.inputs.first_mut() {
                let sc = sc.as_slice();
                for ch in 0..ch_sc.min(sc.len()) {
                    self.buf.channel_mut(ch_in + ch).copy_from_slice(&sc[ch][..n]);
                }
            }
        }

        let processed = match shared.streamer.try_lock() {
            Some(mut guard) => match guard.as_mut() {
                Some(st) => {
                    let ok = st.process(&mut self.buf, &mut self.midi, &pos);
                    let lat = st.latency_samples() as u32;
                    shared.latency.store(lat, Ordering::Relaxed);
                    if lat != self.reported_latency {
                        self.reported_latency = lat;
                        ctx.set_latency_samples(lat);
                    }
                    ok
                }
                None => false,
            },
            None => false,
        };

        let main = buffer.as_slice();
        if processed {
            for ch in 0..ch_out.min(main.len()) {
                main[ch][..n].copy_from_slice(&self.buf.channel(ch)[..n]);
            }
            for ev in self.midi.drain(..) {
                if let Ok(e) = NoteEvent::from_midi(ev.sample.max(0) as u32, &ev.data) {
                    ctx.send_event(e);
                }
            }
        } else if self.instrument {
            for ch in main.iter_mut() {
                ch.fill(0.0);
            }
        }
        // effects pass the dry signal through while disconnected
        ProcessStatus::Normal
    }
}

macro_rules! variant {
    (
        $ty:ident, $name:literal, $instrument:literal, $clap_id:literal, $vst3_id:literal,
        $clap_features:expr, $vst3_cats:expr, $layouts:expr, $midi_in:expr
    ) => {
        pub struct $ty(Core);

        impl Default for $ty {
            fn default() -> Self {
                Self(Core::new($instrument))
            }
        }

        impl Plugin for $ty {
            const NAME: &'static str = $name;
            const VENDOR: &'static str = "AudioGridder";
            const URL: &'static str = "https://audiogridder.com";
            const EMAIL: &'static str = "";
            const VERSION: &'static str = env!("CARGO_PKG_VERSION");
            const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = $layouts;
            const MIDI_INPUT: MidiConfig = $midi_in;
            const MIDI_OUTPUT: MidiConfig = MidiConfig::MidiCCs;
            const SAMPLE_ACCURATE_AUTOMATION: bool = false;
            type SysExMessage = ();
            type BackgroundTask = ();

            fn params(&self) -> Arc<dyn Params> {
                self.0.params.clone()
            }

            fn editor(&mut self, _ex: AsyncExecutor<Self>) -> Option<Box<dyn Editor>> {
                self.0.editor()
            }

            fn initialize(&mut self, layout: &AudioIOLayout, cfg: &BufferConfig, _ctx: &mut impl InitContext<Self>) -> bool {
                self.0.initialize(layout, cfg)
            }

            fn process(&mut self, buffer: &mut Buffer, aux: &mut AuxiliaryBuffers, ctx: &mut impl ProcessContext<Self>) -> ProcessStatus {
                self.0.process(buffer, aux, ctx)
            }
        }

        impl ClapPlugin for $ty {
            const CLAP_ID: &'static str = $clap_id;
            const CLAP_DESCRIPTION: Option<&'static str> = Some("Offloads plugin processing to an AudioGridder server");
            const CLAP_MANUAL_URL: Option<&'static str> = Some(Self::URL);
            const CLAP_SUPPORT_URL: Option<&'static str> = None;
            const CLAP_FEATURES: &'static [ClapFeature] = $clap_features;
        }

        impl Vst3Plugin for $ty {
            const VST3_CLASS_ID: [u8; 16] = *$vst3_id;
            const VST3_SUBCATEGORIES: &'static [Vst3SubCategory] = $vst3_cats;
        }
    };
}

const fn nz(n: u32) -> NonZeroU32 {
    match NonZeroU32::new(n) {
        Some(v) => v,
        None => panic!("zero channels"),
    }
}

const FX_LAYOUTS: &[AudioIOLayout] = &[
    AudioIOLayout {
        main_input_channels: Some(nz(2)),
        main_output_channels: Some(nz(2)),
        aux_input_ports: &[nz(2)],
        ..AudioIOLayout::const_default()
    },
    AudioIOLayout { main_input_channels: Some(nz(2)), main_output_channels: Some(nz(2)), ..AudioIOLayout::const_default() },
    AudioIOLayout { main_input_channels: Some(nz(1)), main_output_channels: Some(nz(1)), ..AudioIOLayout::const_default() },
    AudioIOLayout { main_input_channels: Some(nz(6)), main_output_channels: Some(nz(6)), ..AudioIOLayout::const_default() },
    AudioIOLayout { main_input_channels: Some(nz(8)), main_output_channels: Some(nz(8)), ..AudioIOLayout::const_default() },
];

const INST_LAYOUTS: &[AudioIOLayout] = &[
    AudioIOLayout { main_input_channels: None, main_output_channels: Some(nz(2)), ..AudioIOLayout::const_default() },
    AudioIOLayout { main_input_channels: None, main_output_channels: Some(nz(8)), ..AudioIOLayout::const_default() },
];

variant!(
    AudioGridderFx,
    "AudioGridder",
    false,
    "com.audiogridder.fx",
    b"AudioGridderFx01",
    &[ClapFeature::AudioEffect, ClapFeature::Stereo, ClapFeature::Utility],
    &[Vst3SubCategory::Fx, Vst3SubCategory::Tools],
    FX_LAYOUTS,
    MidiConfig::MidiCCs
);

variant!(
    AudioGridderInstrument,
    "AudioGridder Instrument",
    true,
    "com.audiogridder.instrument",
    b"AudioGridderIns1",
    &[ClapFeature::Instrument, ClapFeature::Synthesizer, ClapFeature::Stereo],
    &[Vst3SubCategory::Instrument, Vst3SubCategory::Synth],
    INST_LAYOUTS,
    MidiConfig::MidiCCs
);

nih_export_clap!(AudioGridderFx, AudioGridderInstrument);
nih_export_vst3!(AudioGridderFx, AudioGridderInstrument);
