//! Plugins built into the server. They need no plugin binaries, which makes
//! them useful to test a setup end to end, and they serve as reference
//! implementations of [`PluginInstance`].

use ag_protocol::audio::{MidiEvent, Sample};
use ag_protocol::types::{ParameterInfo, PluginDescription};

use super::{PluginFactory, PluginInstance, ProcessContext};

pub const GAIN_ID: &str = "builtin:gain";
pub const DELAY_ID: &str = "builtin:delay";
pub const SINE_ID: &str = "builtin:sine";

pub fn descriptions() -> Vec<PluginDescription> {
    let d = |id: &str, name: &str, inst: bool, ins: i32, outs: i32, cat: &str| PluginDescription {
        id: id.into(),
        name: name.into(),
        vendor: "AudioGridder".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        format: "Builtin".into(),
        category: cat.into(),
        is_instrument: inst,
        num_inputs: ins,
        num_outputs: outs,
        layouts: vec![],
    };
    vec![
        d(GAIN_ID, "AG Gain", false, 2, 2, "Fx|Tools"),
        d(DELAY_ID, "AG Latency Delay", false, 2, 2, "Fx|Delay"),
        d(SINE_ID, "AG Sine Synth", true, 0, 2, "Instrument|Synth"),
    ]
}

pub struct BuiltinFactory;

impl PluginFactory for BuiltinFactory {
    fn format(&self) -> &'static str {
        "Builtin"
    }

    fn handles(&self, id: &str) -> bool {
        id.starts_with("builtin:")
    }

    fn create(&self, desc: &PluginDescription, channels: usize) -> Result<Box<dyn PluginInstance>, String> {
        let ch = channels.max(1);
        Ok(match desc.id.as_str() {
            GAIN_ID => Box::new(Gain { channels: ch, gain: 0.0 }),
            DELAY_ID => Box::new(Delay::new(ch)),
            SINE_ID => Box::new(Sine::new(ch)),
            other => return Err(format!("unknown builtin plugin {other}")),
        })
    }
}

fn param(idx: i32, name: &str, label: &str, default: f32, current: f32) -> ParameterInfo {
    ParameterInfo {
        idx,
        name: name.into(),
        label: label.into(),
        default_value: default,
        current_value: current,
        num_steps: 0,
        is_discrete: false,
        is_boolean: false,
        is_automatable: true,
        category: String::new(),
        all_values: vec![],
    }
}

fn state_f32(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

fn read_state_f32(data: &[u8], n: usize) -> Result<Vec<f32>, String> {
    if data.len() != n * 4 {
        return Err(format!("invalid state size {} (expected {})", data.len(), n * 4));
    }
    Ok(data.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect())
}

/// Gain: one parameter, -60..+12 dB, normalized 0..1 (default 0 dB).
pub struct Gain {
    channels: usize,
    /// dB
    gain: f32,
}

const GAIN_MIN: f32 = -60.0;
const GAIN_MAX: f32 = 12.0;

impl Gain {
    fn norm(db: f32) -> f32 {
        (db - GAIN_MIN) / (GAIN_MAX - GAIN_MIN)
    }

    fn process<T: Sample>(&mut self, ctx: ProcessContext<T>) {
        let lin = 10f64.powf(self.gain as f64 / 20.0);
        let n = ctx.main_out.min(ctx.buffer.num_channels());
        for ch in 0..n {
            for v in ctx.buffer.channel_mut(ch) {
                *v = T::from_f64(v.to_f64() * lin);
            }
        }
    }
}

impl PluginInstance for Gain {
    fn name(&self) -> String {
        "AG Gain".into()
    }
    fn num_inputs(&self) -> usize {
        self.channels
    }
    fn num_outputs(&self) -> usize {
        self.channels
    }
    fn supports_double(&self) -> bool {
        true
    }
    fn prepare(&mut self, _sr: f64, _max: usize) -> Result<(), String> {
        Ok(())
    }
    fn process_f32(&mut self, ctx: ProcessContext<f32>) {
        self.process(ctx)
    }
    fn process_f64(&mut self, ctx: ProcessContext<f64>) {
        self.process(ctx)
    }
    fn parameters(&mut self) -> Vec<ParameterInfo> {
        vec![param(0, "Gain", "dB", Self::norm(0.0), Self::norm(self.gain))]
    }
    fn get_param(&self, idx: usize) -> f32 {
        if idx == 0 { Self::norm(self.gain) } else { 0.0 }
    }
    fn set_param(&mut self, idx: usize, value: f32) {
        if idx == 0 {
            self.gain = GAIN_MIN + value.clamp(0.0, 1.0) * (GAIN_MAX - GAIN_MIN);
        }
    }
    fn programs(&self) -> Vec<String> {
        vec!["0 dB".into(), "-6 dB".into(), "+6 dB".into(), "Mute".into()]
    }
    fn set_program(&mut self, idx: usize) {
        self.gain = match idx {
            1 => -6.0,
            2 => 6.0,
            3 => GAIN_MIN,
            _ => 0.0,
        };
    }
    fn get_state(&mut self) -> Vec<u8> {
        state_f32(&[self.gain])
    }
    fn set_state(&mut self, data: &[u8]) -> Result<(), String> {
        self.gain = read_state_f32(data, 1)?[0].clamp(GAIN_MIN, GAIN_MAX);
        Ok(())
    }
}

/// Delays the signal by a configurable number of samples and reports it as
/// latency. Used to test latency compensation.
pub struct Delay {
    channels: usize,
    delay: usize,
    lines: Vec<Vec<f64>>,
    pos: usize,
}

const DELAY_MAX: usize = 4096;

impl Delay {
    fn new(channels: usize) -> Self {
        let mut d = Self { channels, delay: 0, lines: vec![], pos: 0 };
        d.set_delay(512);
        d
    }

    fn set_delay(&mut self, samples: usize) {
        self.delay = samples.min(DELAY_MAX);
        self.lines = vec![vec![0.0; self.delay.max(1)]; self.channels];
        self.pos = 0;
    }

    fn process<T: Sample>(&mut self, ctx: ProcessContext<T>) {
        if self.delay == 0 {
            return;
        }
        let n = ctx.buffer.num_samples();
        let chans = self.channels.min(ctx.buffer.num_channels());
        let mut pos = self.pos;
        for ch in 0..chans {
            pos = self.pos;
            let line = &mut self.lines[ch];
            let data = ctx.buffer.channel_mut(ch);
            for v in data.iter_mut().take(n) {
                let out = line[pos];
                line[pos] = v.to_f64();
                *v = T::from_f64(out);
                pos = (pos + 1) % self.delay;
            }
        }
        self.pos = pos;
    }
}

impl PluginInstance for Delay {
    fn name(&self) -> String {
        "AG Latency Delay".into()
    }
    fn num_inputs(&self) -> usize {
        self.channels
    }
    fn num_outputs(&self) -> usize {
        self.channels
    }
    fn latency_samples(&self) -> u32 {
        self.delay as u32
    }
    fn supports_double(&self) -> bool {
        true
    }
    fn prepare(&mut self, _sr: f64, _max: usize) -> Result<(), String> {
        let d = self.delay;
        self.set_delay(d);
        Ok(())
    }
    fn process_f32(&mut self, ctx: ProcessContext<f32>) {
        self.process(ctx)
    }
    fn process_f64(&mut self, ctx: ProcessContext<f64>) {
        self.process(ctx)
    }
    fn parameters(&mut self) -> Vec<ParameterInfo> {
        let mut p = param(0, "Delay", "samples", 512.0 / DELAY_MAX as f32, self.get_param(0));
        p.is_automatable = false;
        vec![p]
    }
    fn get_param(&self, idx: usize) -> f32 {
        if idx == 0 { self.delay as f32 / DELAY_MAX as f32 } else { 0.0 }
    }
    fn set_param(&mut self, idx: usize, value: f32) {
        if idx == 0 {
            self.set_delay((value.clamp(0.0, 1.0) * DELAY_MAX as f32).round() as usize);
        }
    }
    fn get_state(&mut self) -> Vec<u8> {
        state_f32(&[self.delay as f32])
    }
    fn set_state(&mut self, data: &[u8]) -> Result<(), String> {
        let d = read_state_f32(data, 1)?[0];
        self.set_delay(d.max(0.0) as usize);
        Ok(())
    }
}

/// Polyphonic sine synth driven by MIDI notes.
pub struct Sine {
    channels: usize,
    sample_rate: f64,
    level: f32,
    voices: Vec<Voice>,
}

#[derive(Clone, Copy)]
struct Voice {
    note: u8,
    phase: f64,
    inc: f64,
    amp: f64,
    release: bool,
}

impl Sine {
    fn new(channels: usize) -> Self {
        Self { channels, sample_rate: 48000.0, level: 0.5, voices: Vec::new() }
    }

    fn handle(&mut self, ev: &MidiEvent) {
        if ev.data.len() < 3 {
            return;
        }
        let (status, note, vel) = (ev.data[0] & 0xf0, ev.data[1], ev.data[2]);
        match status {
            0x90 if vel > 0 => {
                let freq = 440.0 * 2f64.powf((note as f64 - 69.0) / 12.0);
                self.voices.retain(|v| v.note != note);
                if self.voices.len() < 32 {
                    self.voices.push(Voice {
                        note,
                        phase: 0.0,
                        inc: freq / self.sample_rate,
                        amp: vel as f64 / 127.0,
                        release: false,
                    });
                }
            }
            0x80 | 0x90 => {
                for v in self.voices.iter_mut().filter(|v| v.note == note) {
                    v.release = true;
                }
            }
            0xb0 if note == 123 => self.voices.clear(),
            _ => {}
        }
    }

    fn process<T: Sample>(&mut self, ctx: ProcessContext<T>) {
        let n = ctx.buffer.num_samples();
        let chans = ctx.main_out.min(ctx.buffer.num_channels());
        let mut events = ctx.midi_in.iter().peekable();
        let level = self.level as f64 * 0.3;
        for s in 0..n {
            while let Some(ev) = events.next_if(|e| e.sample as usize <= s) {
                self.handle(ev);
            }
            let mut out = 0.0;
            for v in self.voices.iter_mut() {
                out += (v.phase * std::f64::consts::TAU).sin() * v.amp;
                v.phase = (v.phase + v.inc).fract();
                if v.release {
                    v.amp *= 0.999;
                }
            }
            let out = out * level;
            for ch in 0..chans {
                ctx.buffer.channel_mut(ch)[s] = T::from_f64(out);
            }
        }
        for ev in events {
            self.handle(ev);
        }
        self.voices.retain(|v| v.amp > 1e-4);
    }
}

impl PluginInstance for Sine {
    fn name(&self) -> String {
        "AG Sine Synth".into()
    }
    fn num_inputs(&self) -> usize {
        0
    }
    fn num_outputs(&self) -> usize {
        self.channels
    }
    fn accepts_midi(&self) -> bool {
        true
    }
    fn tail_seconds(&self) -> f64 {
        0.5
    }
    fn supports_double(&self) -> bool {
        true
    }
    fn prepare(&mut self, sr: f64, _max: usize) -> Result<(), String> {
        self.sample_rate = sr;
        self.voices.clear();
        Ok(())
    }
    fn release(&mut self) {
        self.voices.clear();
    }
    fn process_f32(&mut self, ctx: ProcessContext<f32>) {
        self.process(ctx)
    }
    fn process_f64(&mut self, ctx: ProcessContext<f64>) {
        self.process(ctx)
    }
    fn parameters(&mut self) -> Vec<ParameterInfo> {
        vec![param(0, "Level", "", 0.5, self.level)]
    }
    fn get_param(&self, idx: usize) -> f32 {
        if idx == 0 { self.level } else { 0.0 }
    }
    fn set_param(&mut self, idx: usize, value: f32) {
        if idx == 0 {
            self.level = value.clamp(0.0, 1.0);
        }
    }
    fn get_state(&mut self) -> Vec<u8> {
        state_f32(&[self.level])
    }
    fn set_state(&mut self, data: &[u8]) -> Result<(), String> {
        self.level = read_state_f32(data, 1)?[0].clamp(0.0, 1.0);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ag_protocol::audio::{AudioBuffer, PositionInfo};

    fn run<T: Sample>(p: &mut dyn PluginInstance, buf: &mut AudioBuffer<T>, midi: &[MidiEvent], f: impl Fn(&mut dyn PluginInstance, ProcessContext<T>)) {
        let mut out = Vec::new();
        let pos = PositionInfo::default();
        let (i, o) = (p.num_inputs(), p.num_outputs());
        f(p, ProcessContext { buffer: buf, main_in: i, main_out: o, sidechain: 0, midi_in: midi, midi_out: &mut out, pos: &pos });
    }

    #[test]
    fn gain_applies_db() {
        let f = BuiltinFactory;
        let desc = &descriptions()[0];
        let mut g = f.create(desc, 2).unwrap();
        g.prepare(48000.0, 64).unwrap();
        g.set_param(0, Gain::norm(-6.0206));
        let mut buf = AudioBuffer::<f32>::new(2, 4);
        buf.channel_mut(0).fill(1.0);
        run(g.as_mut(), &mut buf, &[], |p, c| p.process_f32(c));
        assert!((buf.channel(0)[0] - 0.5).abs() < 1e-3);
        let st = g.get_state();
        let mut g2 = f.create(desc, 2).unwrap();
        g2.set_state(&st).unwrap();
        assert!((g2.get_param(0) - g.get_param(0)).abs() < 1e-6);
    }

    #[test]
    fn delay_delays_and_reports_latency() {
        let mut d = Delay::new(1);
        d.set_delay(3);
        assert_eq!(d.latency_samples(), 3);
        let mut buf = AudioBuffer::<f64>::new(1, 6);
        buf.channel_mut(0).copy_from_slice(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0]);
        run(&mut d, &mut buf, &[], |p, c| p.process_f64(c));
        assert_eq!(buf.channel(0), &[0.0, 0.0, 0.0, 1.0, 2.0, 3.0]);
    }

    #[test]
    fn sine_plays_notes() {
        let mut s = Sine::new(2);
        s.prepare(48000.0, 256).unwrap();
        let mut buf = AudioBuffer::<f32>::new(2, 256);
        let on = [MidiEvent { sample: 0, data: vec![0x90, 69, 127] }];
        run(&mut s, &mut buf, &on, |p, c| p.process_f32(c));
        assert!(buf.magnitude() > 0.05);
        assert_eq!(buf.channel(0), buf.channel(1));
        let off = [MidiEvent { sample: 0, data: vec![0xb0, 123, 0] }];
        run(&mut s, &mut buf, &off, |p, c| p.process_f32(c));
        assert_eq!(buf.magnitude(), 0.0);
    }
}
