//! Plugin instances and the processor wrapper used by the chain.

pub mod builtin;
pub mod clap;
pub mod lv2;
pub mod vst3;

use ag_protocol::audio::{AudioBuffer, MidiEvent, PositionInfo};
use ag_protocol::types::{ParameterInfo, PluginDescription};

/// Callbacks a plugin instance uses to report changes made on the server
/// side (by the plugin itself or its editor).
pub trait HostCallbacks: Send + Sync {
    fn param_value_changed(&self, _param_idx: usize, _value: f32) {}
    fn param_gesture(&self, _param_idx: usize, _starting: bool) {}
    fn latency_changed(&self) {}
    fn editor_closed(&self) {}
}

pub struct NoCallbacks;
impl HostCallbacks for NoCallbacks {}

/// Everything a plugin needs to process one block.
pub struct ProcessContext<'a, T: ag_protocol::audio::Sample> {
    /// In/out buffer. The first `main_in` channels are the main input,
    /// followed by `sidechain` channels; the plugin writes `main_out`
    /// channels starting at 0.
    pub buffer: &'a mut AudioBuffer<T>,
    pub main_in: usize,
    pub main_out: usize,
    pub sidechain: usize,
    pub midi_in: &'a [MidiEvent],
    pub midi_out: &'a mut Vec<MidiEvent>,
    pub pos: &'a PositionInfo,
}

/// A loaded plugin instance (one per channel in multi-mono mode).
///
/// Methods other than `process_*` are called from the server's plugin main
/// thread; `process_*` is called from the audio thread of the worker.
pub trait PluginInstance: Send {
    fn name(&self) -> String;
    fn num_inputs(&self) -> usize;
    fn num_outputs(&self) -> usize;
    fn num_sidechain(&self) -> usize {
        0
    }
    fn accepts_midi(&self) -> bool {
        false
    }
    fn latency_samples(&self) -> u32 {
        0
    }
    fn tail_seconds(&self) -> f64 {
        0.0
    }
    fn supports_double(&self) -> bool {
        false
    }

    /// Prepares for processing. Called before the first block and whenever
    /// the sample rate or the maximum block size change.
    fn prepare(&mut self, sample_rate: f64, max_block: usize) -> Result<(), String>;
    fn release(&mut self) {}

    fn process_f32(&mut self, ctx: ProcessContext<f32>);

    fn process_f64(&mut self, ctx: ProcessContext<f64>) {
        // default: convert, process in single precision, convert back
        let mut tmp = AudioBuffer::<f32>::default();
        tmp.convert_from(ctx.buffer);
        self.process_f32(ProcessContext {
            buffer: &mut tmp,
            main_in: ctx.main_in,
            main_out: ctx.main_out,
            sidechain: ctx.sidechain,
            midi_in: ctx.midi_in,
            midi_out: ctx.midi_out,
            pos: ctx.pos,
        });
        ctx.buffer.convert_from(&tmp);
    }

    fn parameters(&mut self) -> Vec<ParameterInfo>;
    fn get_param(&self, idx: usize) -> f32;
    fn set_param(&mut self, idx: usize, value: f32);

    fn programs(&self) -> Vec<String> {
        Vec::new()
    }
    fn set_program(&mut self, _idx: usize) {}

    fn get_state(&mut self) -> Vec<u8>;
    fn set_state(&mut self, data: &[u8]) -> Result<(), String>;

    fn has_editor(&self) -> bool {
        false
    }
    fn show_editor(&mut self, _x: i32, _y: i32) -> Result<(), String> {
        Err("plugin has no editor".into())
    }
    fn hide_editor(&mut self) {}
    fn set_callbacks(&mut self, _cb: std::sync::Arc<dyn HostCallbacks>) {}
}

/// Creates plugin instances for a plugin id.
pub trait PluginFactory: Send + Sync {
    /// Formats handled by this factory (`Builtin`, `CLAP`).
    fn format(&self) -> &'static str;
    fn handles(&self, id: &str) -> bool;
    fn create(&self, desc: &PluginDescription, channels: usize) -> Result<Box<dyn PluginInstance>, String>;
}

/// Channel layout requested by the client for a plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Use the chain's channel count (clamped to what the plugin offers).
    Default,
    /// One mono instance per selected channel.
    MultiMono,
    /// A fixed number of channels.
    Channels(usize),
}

impl Layout {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "" | "default" => Layout::Default,
            "multi-mono" => Layout::MultiMono,
            "mono" => Layout::Channels(1),
            "stereo" => Layout::Channels(2),
            other => {
                other.trim_end_matches(" channels").trim_end_matches("ch").trim().parse().map(Layout::Channels).unwrap_or(Layout::Default)
            }
        }
    }

    pub fn describe(n: usize) -> String {
        match n {
            1 => "Mono".into(),
            2 => "Stereo".into(),
            n => format!("{n} Channels"),
        }
    }
}

/// A plugin in the chain: one instance, or one instance per channel in
/// multi-mono mode.
pub struct Processor {
    pub desc: PluginDescription,
    pub layout: Layout,
    instances: Vec<Box<dyn PluginInstance>>,
    /// In multi-mono mode: bit mask of channels that are processed.
    mono_channels: u64,
    bypassed: bool,
    prepared: bool,
    scratch_f: AudioBuffer<f32>,
    scratch_d: AudioBuffer<f64>,
    midi_scratch: Vec<MidiEvent>,
}

impl Processor {
    pub fn new(desc: PluginDescription, layout: Layout, instances: Vec<Box<dyn PluginInstance>>, mono_channels: u64) -> Self {
        Self {
            desc,
            layout,
            instances,
            mono_channels,
            bypassed: false,
            prepared: false,
            scratch_f: AudioBuffer::default(),
            scratch_d: AudioBuffer::default(),
            midi_scratch: Vec::new(),
        }
    }

    pub fn name(&self) -> String {
        self.instances.first().map(|i| i.name()).unwrap_or_else(|| self.desc.name.clone())
    }

    pub fn channel_instances(&self) -> usize {
        if self.layout == Layout::MultiMono { self.instances.len() } else { 0 }
    }

    pub fn instance(&self, channel: usize) -> Option<&dyn PluginInstance> {
        self.instances.get(channel).map(|b| b.as_ref())
    }

    pub fn instance_mut(&mut self, channel: usize) -> Option<&mut (dyn PluginInstance + 'static)> {
        self.instances.get_mut(channel).map(|b| b.as_mut())
    }

    pub fn instances_mut(&mut self) -> impl Iterator<Item = &mut Box<dyn PluginInstance>> {
        self.instances.iter_mut()
    }

    pub fn latency_samples(&self) -> u32 {
        if self.bypassed { 0 } else { self.instances.iter().map(|i| i.latency_samples()).max().unwrap_or(0) }
    }

    pub fn tail_seconds(&self) -> f64 {
        self.instances.first().map(|i| i.tail_seconds()).unwrap_or(0.0)
    }

    pub fn supports_double(&self) -> bool {
        self.instances.iter().all(|i| i.supports_double())
    }

    pub fn has_editor(&self) -> bool {
        self.instances.first().is_some_and(|i| i.has_editor())
    }

    pub fn num_outputs(&self) -> usize {
        match self.layout {
            Layout::MultiMono => self.instances.len(),
            _ => self.instances.first().map(|i| i.num_outputs()).unwrap_or(0),
        }
    }

    pub fn needs_disabled_sidechain(&self) -> bool {
        self.instances.first().is_some_and(|i| i.num_sidechain() == 0)
    }

    pub fn set_bypass(&mut self, b: bool) {
        self.bypassed = b;
    }

    pub fn is_bypassed(&self) -> bool {
        self.bypassed
    }

    pub fn set_mono_channels(&mut self, mask: u64) {
        self.mono_channels = mask;
    }

    pub fn mono_channels(&self) -> u64 {
        self.mono_channels
    }

    pub fn prepare(&mut self, sample_rate: f64, max_block: usize) -> Result<(), String> {
        for i in &mut self.instances {
            i.prepare(sample_rate, max_block)?;
        }
        self.prepared = true;
        Ok(())
    }

    pub fn release(&mut self) {
        if self.prepared {
            for i in &mut self.instances {
                i.release();
            }
            self.prepared = false;
        }
    }

    pub fn is_prepared(&self) -> bool {
        self.prepared
    }

    /// All parameters, per channel instance.
    pub fn parameters(&mut self) -> Vec<Vec<ParameterInfo>> {
        self.instances.iter_mut().map(|i| i.parameters()).collect()
    }

    pub fn programs(&self) -> Vec<String> {
        self.instances.first().map(|i| i.programs()).unwrap_or_default()
    }

    /// State of all instances: `[n:u32][len:u32][bytes]...`.
    pub fn get_state(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&(self.instances.len() as u32).to_le_bytes());
        for i in &mut self.instances {
            let s = i.get_state();
            out.extend_from_slice(&(s.len() as u32).to_le_bytes());
            out.extend_from_slice(&s);
        }
        out
    }

    pub fn set_state(&mut self, data: &[u8]) -> Result<(), String> {
        let rd = |off: usize| -> Result<u32, String> {
            data.get(off..off + 4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).ok_or_else(|| "truncated state".to_string())
        };
        let n = rd(0)? as usize;
        let mut off = 4;
        for idx in 0..n {
            let len = rd(off)? as usize;
            off += 4;
            let chunk = data.get(off..off + len).ok_or("truncated state")?;
            off += len;
            if let Some(inst) = self.instances.get_mut(idx) {
                inst.set_state(chunk)?;
            }
        }
        Ok(())
    }

    pub fn process_f32(
        &mut self,
        buffer: &mut AudioBuffer<f32>,
        midi: &mut Vec<MidiEvent>,
        pos: &PositionInfo,
        chain_in: usize,
        chain_sc: usize,
    ) {
        let mut scratch = std::mem::take(&mut self.scratch_f);
        self.process(buffer, midi, pos, chain_in, chain_sc, &mut scratch, |i, c| i.process_f32(c));
        self.scratch_f = scratch;
    }

    pub fn process_f64(
        &mut self,
        buffer: &mut AudioBuffer<f64>,
        midi: &mut Vec<MidiEvent>,
        pos: &PositionInfo,
        chain_in: usize,
        chain_sc: usize,
    ) {
        let mut scratch = std::mem::take(&mut self.scratch_d);
        self.process(buffer, midi, pos, chain_in, chain_sc, &mut scratch, |i, c| i.process_f64(c));
        self.scratch_d = scratch;
    }

    #[allow(clippy::too_many_arguments)]
    fn process<T: ag_protocol::audio::Sample>(
        &mut self,
        buffer: &mut AudioBuffer<T>,
        midi: &mut Vec<MidiEvent>,
        pos: &PositionInfo,
        chain_in: usize,
        chain_sc: usize,
        scratch: &mut AudioBuffer<T>,
        f: impl Fn(&mut dyn PluginInstance, ProcessContext<T>),
    ) {
        if self.bypassed || !self.prepared {
            return;
        }
        self.midi_scratch.clear();
        let n = buffer.num_samples();
        if self.layout == Layout::MultiMono {
            for (ch, inst) in self.instances.iter_mut().enumerate() {
                if ch >= buffer.num_channels() || self.mono_channels & (1 << ch) == 0 {
                    continue;
                }
                scratch.set_size(1, n);
                scratch.copy_from(0, 0, buffer, ch, 0, n);
                f(
                    inst.as_mut(),
                    ProcessContext {
                        buffer: scratch,
                        main_in: 1,
                        main_out: 1,
                        sidechain: 0,
                        midi_in: midi,
                        midi_out: &mut self.midi_scratch,
                        pos,
                    },
                );
                buffer.copy_from(ch, 0, scratch, 0, 0, n);
            }
        } else if let Some(inst) = self.instances.first_mut() {
            let p_in = inst.num_inputs();
            let p_out = inst.num_outputs();
            let p_sc = inst.num_sidechain();
            let main_in = p_in.min(chain_in);
            let sidechain = p_sc.min(chain_sc);
            let width = (p_in + p_sc).max(p_out).max(1);
            // build the buffer layout the plugin expects:
            // [main in (p_in)] [sidechain (p_sc)], outputs overwrite from 0
            scratch.set_size(width, n);
            scratch.clear();
            for ch in 0..main_in.min(buffer.num_channels()) {
                scratch.copy_from(ch, 0, buffer, ch, 0, n);
            }
            for s in 0..sidechain {
                let src = chain_in + s;
                if src < buffer.num_channels() {
                    scratch.copy_from(p_in + s, 0, buffer, src, 0, n);
                }
            }
            f(
                inst.as_mut(),
                ProcessContext {
                    buffer: scratch,
                    main_in: p_in,
                    main_out: p_out,
                    sidechain: p_sc,
                    midi_in: midi,
                    midi_out: &mut self.midi_scratch,
                    pos,
                },
            );
            let outs = p_out.min(buffer.num_channels());
            for ch in 0..outs {
                buffer.copy_from(ch, 0, scratch, ch, 0, n);
            }
        }
        if self.instances.first().is_some_and(|i| i.accepts_midi()) {
            // the plugin consumed the midi input, forward what it produced
            std::mem::swap(midi, &mut self.midi_scratch);
        } else if !self.midi_scratch.is_empty() {
            midi.append(&mut self.midi_scratch);
            midi.sort_by_key(|e| e.sample);
        }
    }
}

impl Drop for Processor {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_parse() {
        assert_eq!(Layout::parse("Default"), Layout::Default);
        assert_eq!(Layout::parse("Multi-Mono"), Layout::MultiMono);
        assert_eq!(Layout::parse("Stereo"), Layout::Channels(2));
        assert_eq!(Layout::parse("6 Channels"), Layout::Channels(6));
        assert_eq!(Layout::parse("weird"), Layout::Default);
        assert_eq!(Layout::describe(2), "Stereo");
    }
}
