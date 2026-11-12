//! The chain of processors of one client.

use std::sync::Arc;

use ag_protocol::HandshakeRequest;
use ag_protocol::audio::{AudioBuffer, MidiEvent, PositionInfo};
use base64::Engine;
use parking_lot::Mutex;

use crate::processor::{HostCallbacks, Layout, Processor};
use crate::registry::PluginRegistry;

/// Result of adding a plugin, mirrors the `AddPluginResult` message.
#[derive(Debug, Clone, Default)]
pub struct Added {
    pub index: usize,
    pub name: String,
    pub has_editor: bool,
    pub supports_double: bool,
    pub channel_instances: usize,
    pub tail_seconds: f64,
    pub num_outputs: usize,
    pub disabled_sidechain: bool,
}

pub struct ProcessorChain {
    cfg: HandshakeRequest,
    registry: Arc<PluginRegistry>,
    processors: Mutex<Vec<Processor>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    sample_rate: f64,
    max_block: usize,
    prepared: bool,
}

impl ProcessorChain {
    pub fn new(cfg: HandshakeRequest, registry: Arc<PluginRegistry>) -> Self {
        Self {
            state: Mutex::new(State { sample_rate: cfg.sample_rate, max_block: cfg.samples_per_block as usize, prepared: false }),
            cfg,
            registry,
            processors: Mutex::new(Vec::new()),
        }
    }

    pub fn config(&self) -> &HandshakeRequest {
        &self.cfg
    }

    pub fn registry(&self) -> &Arc<PluginRegistry> {
        &self.registry
    }

    pub fn len(&self) -> usize {
        self.processors.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Prepares all processors. Called by the audio worker before the first
    /// block.
    pub fn prepare(&self, sample_rate: f64, max_block: usize) {
        let mut st = self.state.lock();
        st.sample_rate = sample_rate;
        st.max_block = max_block;
        st.prepared = true;
        for p in self.processors.lock().iter_mut() {
            if let Err(e) = p.prepare(sample_rate, max_block) {
                log::error!("failed to prepare {}: {e}", p.name());
            }
        }
    }

    pub fn release(&self) {
        self.state.lock().prepared = false;
        for p in self.processors.lock().iter_mut() {
            p.release();
        }
    }

    fn channels_for(&self, desc: &ag_protocol::types::PluginDescription, layout: Layout) -> usize {
        let out = self.cfg.channels_out.max(1) as usize;
        match layout {
            Layout::MultiMono => 1,
            Layout::Channels(n) => n.min(out).max(1),
            Layout::Default if self.cfg.is_fx() => out,
            Layout::Default => (desc.num_outputs.max(1) as usize).min(out),
        }
    }

    /// Loads a plugin and appends it to the chain.
    pub fn add_plugin(
        &self,
        id: &str,
        settings_b64: &str,
        layout: &str,
        mono_channels: u64,
        callbacks: Option<&dyn Fn(usize) -> Arc<dyn HostCallbacks>>,
    ) -> Result<Added, String> {
        let desc = self.registry.find(id).ok_or_else(|| format!("plugin {id} not found"))?;
        let layout = Layout::parse(layout);
        let channels = self.channels_for(&desc, layout);
        let count = if layout == Layout::MultiMono { self.cfg.channels_out.max(1) as usize } else { 1 };
        let mut instances = Vec::with_capacity(count);
        for ch in 0..count {
            let mut inst = self.registry.create(&desc, channels)?;
            if let Some(make) = callbacks {
                inst.set_callbacks(make(ch));
            }
            instances.push(inst);
        }
        let mono = if mono_channels == 0 { u64::MAX } else { mono_channels };
        let mut proc = Processor::new(desc, layout, instances, mono);
        if !settings_b64.is_empty() {
            let data = base64::engine::general_purpose::STANDARD
                .decode(settings_b64)
                .map_err(|e| format!("invalid settings: {e}"))?;
            if let Err(e) = proc.set_state(&data) {
                log::warn!("failed to restore state of {id}: {e}");
            }
        }
        {
            let st = self.state.lock();
            if st.prepared {
                proc.prepare(st.sample_rate, st.max_block)?;
            }
        }
        let added = Added {
            index: 0,
            name: proc.name(),
            has_editor: proc.has_editor(),
            supports_double: proc.supports_double(),
            channel_instances: proc.channel_instances(),
            tail_seconds: if proc.tail_seconds().is_finite() { proc.tail_seconds() } else { 0.0 },
            num_outputs: proc.num_outputs(),
            disabled_sidechain: self.cfg.channels_sc > 0 && proc.needs_disabled_sidechain(),
        };
        let mut procs = self.processors.lock();
        procs.push(proc);
        Ok(Added { index: procs.len() - 1, ..added })
    }

    /// Prepares a processor that was added before the chain got prepared, or
    /// after it got released.
    fn ensure_prepared(&self, procs: &mut [Processor]) {
        let st = self.state.lock();
        if st.prepared {
            for p in procs.iter_mut().filter(|p| !p.is_prepared()) {
                if let Err(e) = p.prepare(st.sample_rate, st.max_block) {
                    log::error!("failed to prepare {}: {e}", p.name());
                }
            }
        }
    }

    pub fn del_plugin(&self, idx: usize) -> bool {
        let mut procs = self.processors.lock();
        if idx < procs.len() {
            let p = procs.remove(idx);
            drop(procs);
            drop(p);
            true
        } else {
            false
        }
    }

    pub fn exchange(&self, a: usize, b: usize) -> bool {
        let mut procs = self.processors.lock();
        if a < procs.len() && b < procs.len() {
            procs.swap(a, b);
            true
        } else {
            false
        }
    }

    /// Runs `f` with exclusive access to processor `idx`.
    pub fn with<R>(&self, idx: usize, f: impl FnOnce(&mut Processor) -> R) -> Option<R> {
        self.processors.lock().get_mut(idx).map(f)
    }

    pub fn clear(&self) {
        let procs = std::mem::take(&mut *self.processors.lock());
        drop(procs);
    }

    pub fn latency_samples(&self) -> u32 {
        self.processors.lock().iter().map(|p| p.latency_samples()).sum()
    }

    pub fn supports_double(&self) -> bool {
        self.processors.lock().iter().all(|p| p.supports_double())
    }

    pub fn tail_seconds(&self) -> f64 {
        self.processors
            .lock()
            .iter()
            .rev()
            .find(|p| !p.is_bypassed())
            .map(|p| p.tail_seconds())
            .unwrap_or(0.0)
    }

    pub fn sidechain_disabled(&self) -> bool {
        self.cfg.channels_sc > 0 && self.processors.lock().iter().any(|p| p.needs_disabled_sidechain())
    }

    pub fn describe(&self) -> String {
        self.processors.lock().iter().map(|p| p.name()).collect::<Vec<_>>().join(" > ")
    }

    pub fn process_f32(&self, buffer: &mut AudioBuffer<f32>, midi: &mut Vec<MidiEvent>, pos: &PositionInfo) {
        let mut procs = self.processors.lock();
        self.ensure_prepared(&mut procs);
        let (cin, csc) = (self.cfg.channels_in.max(0) as usize, self.cfg.channels_sc.max(0) as usize);
        for p in procs.iter_mut() {
            p.process_f32(buffer, midi, pos, cin, csc);
        }
    }

    pub fn process_f64(&self, buffer: &mut AudioBuffer<f64>, midi: &mut Vec<MidiEvent>, pos: &PositionInfo) {
        let mut procs = self.processors.lock();
        self.ensure_prepared(&mut procs);
        let (cin, csc) = (self.cfg.channels_in.max(0) as usize, self.cfg.channels_sc.max(0) as usize);
        for p in procs.iter_mut() {
            p.process_f64(buffer, midi, pos, cin, csc);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::processor::builtin::{DELAY_ID, GAIN_ID, SINE_ID};

    fn fx_chain() -> ProcessorChain {
        ProcessorChain::new(HandshakeRequest::new(2, 2, 0, 48000.0, 64), PluginRegistry::builtin())
    }

    #[test]
    fn add_process_reorder_delete() {
        let chain = fx_chain();
        let a = chain.add_plugin(GAIN_ID, "", "Default", 0, None).unwrap();
        assert_eq!(a.index, 0);
        assert!(a.supports_double);
        chain.add_plugin(DELAY_ID, "", "Default", 0, None).unwrap();
        assert_eq!(chain.latency_samples(), 512);
        assert_eq!(chain.describe(), "AG Gain > AG Latency Delay");
        chain.prepare(48000.0, 64);

        // -6 dB on the gain
        chain.with(0, |p| p.instance_mut(0).unwrap().set_param(0, (-6.0206 + 60.0) / 72.0));
        // no delay
        chain.with(1, |p| p.instance_mut(0).unwrap().set_param(0, 0.0));
        assert_eq!(chain.latency_samples(), 0);
        let mut buf = AudioBuffer::<f32>::new(2, 64);
        buf.channel_mut(0).fill(1.0);
        chain.process_f32(&mut buf, &mut Vec::new(), &PositionInfo::default());
        assert!((buf.channel(0)[10] - 0.5).abs() < 1e-3);

        // bypass
        chain.with(0, |p| p.set_bypass(true));
        buf.channel_mut(0).fill(1.0);
        chain.process_f32(&mut buf, &mut Vec::new(), &PositionInfo::default());
        assert_eq!(buf.channel(0)[10], 1.0);

        assert!(chain.exchange(0, 1));
        assert_eq!(chain.describe(), "AG Latency Delay > AG Gain");
        assert!(chain.del_plugin(0));
        assert!(!chain.del_plugin(5));
        assert_eq!(chain.len(), 1);
    }

    #[test]
    fn settings_restore_and_multi_mono() {
        let chain = fx_chain();
        chain.add_plugin(GAIN_ID, "", "Multi-Mono", 0b01, None).unwrap();
        chain.prepare(48000.0, 16);
        chain.with(0, |p| {
            p.instance_mut(0).unwrap().set_param(0, 0.0); // -60 dB on channel 0
            p.instance_mut(1).unwrap().set_param(0, 0.0); // ignored: channel 1 not in mask
        });
        let mut buf = AudioBuffer::<f64>::new(2, 16);
        buf.channel_mut(0).fill(1.0);
        buf.channel_mut(1).fill(1.0);
        chain.process_f64(&mut buf, &mut Vec::new(), &PositionInfo::default());
        assert!(buf.channel(0)[0] < 0.01);
        assert_eq!(buf.channel(1)[0], 1.0);

        let state = chain.with(0, |p| p.get_state()).unwrap();
        let b64 = base64::engine::general_purpose::STANDARD.encode(state);
        let chain2 = fx_chain();
        let a = chain2.add_plugin(GAIN_ID, &b64, "Multi-Mono", 0, None).unwrap();
        assert_eq!(a.channel_instances, 2);
        assert_eq!(chain2.with(0, |p| p.instance(0).unwrap().get_param(0)).unwrap(), 0.0);
    }

    #[test]
    fn instrument_chain() {
        let chain = ProcessorChain::new(HandshakeRequest::new(0, 8, 0, 44100.0, 128), PluginRegistry::builtin());
        let a = chain.add_plugin(SINE_ID, "", "", 0, None).unwrap();
        assert_eq!(a.num_outputs, 2);
        chain.prepare(44100.0, 128);
        let mut buf = AudioBuffer::<f32>::new(8, 128);
        let mut midi = vec![MidiEvent { sample: 0, data: vec![0x90, 60, 100] }];
        chain.process_f32(&mut buf, &mut midi, &PositionInfo::default());
        assert!(buf.magnitude() > 0.01);
        assert_eq!(buf.channel(2).iter().map(|v| v.abs()).sum::<f32>(), 0.0);
        assert!(chain.add_plugin("builtin:nope", "", "", 0, None).is_err());
    }
}
