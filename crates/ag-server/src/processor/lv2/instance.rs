//! An LV2 plugin instance.
//!
//! Instantiation, activation and state run on the plugin main thread,
//! `run()` on the audio thread. Control port values live in atomics shared
//! by both, so parameter changes need no queue. The LV2 sample rate is fixed
//! at instantiation: when `prepare` asks for another rate (or a bigger
//! block), the plugin is instantiated again and its state carried over.

use std::ffi::{CString, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use ag_protocol::audio::MidiEvent;
use ag_protocol::types::ParameterInfo;
use parking_lot::Mutex;

use super::ffi::*;
use super::host::{self, Features, State, StateFeatures, StateProp, Worker};
use super::{PluginData, PortData, PortKind};
use crate::main_thread;
use crate::processor::{HostCallbacks, PluginInstance, ProcessContext};

const ATOM_CAPACITY: usize = 32768;
const DEFAULT_RATE: f64 = 48000.0;
const DEFAULT_BLOCK: usize = 4096;

struct Lib(libloading::Library);

pub struct Lv2Instance {
    data: PluginData,
    lib: Option<Lib>,
    desc: *const LV2_Descriptor,
    handle: LV2_Handle,
    features: Option<Box<Features>>,
    worker: Worker,
    worker_iface: *const LV2_Worker_Interface,
    state_iface: *const LV2_State_Interface,
    rate: f64,
    block: usize,
    active: bool,
    /// one value per port (control ports only are used)
    values: Arc<Vec<AtomicU32>>,
    controls: Box<[f32]>,
    params: Vec<usize>,
    audio_in: Vec<usize>,
    sc_in: Vec<usize>,
    audio_out: Vec<usize>,
    cv: Vec<usize>,
    atom_in: Vec<usize>,
    atom_out: Vec<usize>,
    latency_port: Option<usize>,
    atom_bufs: Vec<Vec<u64>>,
    outs: Vec<Vec<f32>>,
    zeros: Vec<f32>,
    latency: u32,
    run_lock: Arc<Mutex<()>>,
    callbacks: Option<Arc<dyn HostCallbacks>>,
    urid_sequence: u32,
    urid_chunk: u32,
    urid_midi: u32,
}

// The handle is used on the main thread (on_main) and by the audio thread in
// process(); run() and state restore are serialized by `run_lock`.
unsafe impl Send for Lv2Instance {}

struct SendPtr<T>(*mut T);
unsafe impl<T> Send for SendPtr<T> {}

impl Lv2Instance {
    pub fn create(data: PluginData) -> Result<Self, String> {
        let missing: Vec<&String> = data.required_features.iter().filter(|f| !host::SUPPORTED.contains(&f.as_str())).collect();
        if !missing.is_empty() {
            return Err(format!("unsupported required features: {missing:?}"));
        }
        if let Some(p) = data.ports.iter().find(|p| p.kind == PortKind::Other && !p.optional) {
            return Err(format!("unsupported port type for {}", p.symbol));
        }
        let n = data.ports.iter().map(|p| p.index as usize + 1).max().unwrap_or(0);
        let values = Arc::new((0..n).map(|_| AtomicU32::new(0)).collect::<Vec<_>>());
        for p in &data.ports {
            if p.kind == PortKind::Control {
                let v = p.default.unwrap_or_else(|| p.min.unwrap_or(0.0).max(0.0).min(p.max.unwrap_or(1.0)));
                values[p.index as usize].store(v.to_bits(), Ordering::Relaxed);
            }
        }
        let by = |f: &dyn Fn(&PortData) -> bool| data.ports.iter().filter(|p| f(p)).map(|p| p.index as usize).collect::<Vec<_>>();
        let mut inst = Self {
            params: by(&|p| p.kind == PortKind::Control && p.input && !p.hidden && p.designation.is_none()),
            audio_in: by(&|p| p.kind == PortKind::Audio && p.input && !p.sidechain),
            sc_in: by(&|p| p.kind == PortKind::Audio && p.input && p.sidechain),
            audio_out: by(&|p| p.kind == PortKind::Audio && !p.input),
            cv: by(&|p| p.kind == PortKind::Cv),
            atom_in: by(&|p| p.kind == PortKind::Atom && p.input),
            atom_out: by(&|p| p.kind == PortKind::Atom && !p.input),
            latency_port: data.ports.iter().find(|p| p.kind == PortKind::Control && !p.input && p.latency).map(|p| p.index as usize),
            atom_bufs: (0..n).map(|_| Vec::new()).collect(),
            controls: vec![0.0; n].into_boxed_slice(),
            values,
            data,
            lib: None,
            desc: std::ptr::null(),
            handle: std::ptr::null_mut(),
            features: None,
            worker: Worker::new(),
            worker_iface: std::ptr::null(),
            state_iface: std::ptr::null(),
            rate: DEFAULT_RATE,
            block: DEFAULT_BLOCK,
            active: false,
            outs: Vec::new(),
            zeros: Vec::new(),
            latency: 0,
            run_lock: Arc::new(Mutex::new(())),
            callbacks: None,
            urid_sequence: host::map(&format!("{}Sequence", uri::ATOM)),
            urid_chunk: host::map(&format!("{}Chunk", uri::ATOM)),
            urid_midi: host::map(uri::MIDI_EVENT),
        };
        for &i in inst.atom_in.iter().chain(inst.atom_out.iter()) {
            inst.atom_bufs[i] = vec![0u64; ATOM_CAPACITY / 8];
        }
        inst.on_main(|me| me.instantiate(DEFAULT_RATE, DEFAULT_BLOCK))?;
        Ok(inst)
    }

    fn on_main<R: Send + 'static>(&mut self, f: impl FnOnce(&mut Self) -> R + Send + 'static) -> R {
        let p = SendPtr(self as *mut Self);
        main_thread::run(move || {
            let p = p;
            // SAFETY: the caller holds &mut self and blocks until we return.
            f(unsafe { &mut *p.0 })
        })
    }

    fn instantiate(&mut self, rate: f64, block: usize) -> Result<(), String> {
        if self.lib.is_none() {
            let lib = unsafe { libloading::Library::new(&self.data.binary) }.map_err(|e| format!("dlopen: {e}"))?;
            self.lib = Some(Lib(lib));
        }
        let lib = &self.lib.as_ref().unwrap().0;
        let get = unsafe { lib.get::<DescriptorFn>(b"lv2_descriptor\0") }.map_err(|e| format!("no lv2_descriptor symbol: {e}"))?;
        let mut desc = std::ptr::null();
        for i in 0.. {
            let d = unsafe { get(i) };
            if d.is_null() {
                break;
            }
            let u = unsafe { (*d).uri };
            if !u.is_null() && unsafe { std::ffi::CStr::from_ptr(u) }.to_string_lossy() == self.data.uri {
                desc = d;
                break;
            }
        }
        if desc.is_null() {
            return Err(format!("{} not found in {}", self.data.uri, self.data.binary.display()));
        }
        let features = Features::new(rate, block, &self.worker.shared);
        let mut bundle = self.data.bundle.to_string_lossy().into_owned();
        if !bundle.ends_with(std::path::MAIN_SEPARATOR) {
            bundle.push(std::path::MAIN_SEPARATOR);
        }
        let bundle = CString::new(bundle).map_err(|e| e.to_string())?;
        let instantiate = unsafe { (*desc).instantiate }.ok_or("descriptor has no instantiate")?;
        let handle = unsafe { instantiate(desc, rate, bundle.as_ptr(), features.as_ptr()) };
        if handle.is_null() {
            return Err("instantiate failed".into());
        }
        self.desc = desc;
        self.handle = handle;
        self.features = Some(features);
        self.rate = rate;
        self.block = block;
        let ext = |u: &str| -> *const c_void {
            let c = CString::new(u).unwrap();
            unsafe { (*desc).extension_data }.map(|f| unsafe { f(c.as_ptr()) }).unwrap_or(std::ptr::null())
        };
        self.worker_iface = ext(uri::WORKER_INTERFACE) as *const LV2_Worker_Interface;
        self.state_iface = ext(uri::STATE_INTERFACE) as *const LV2_State_Interface;
        if !self.worker_iface.is_null() {
            self.worker.start(self.worker_iface, handle);
        }
        Ok(())
    }

    fn cleanup(&mut self) {
        self.deactivate();
        self.worker.stop();
        if !self.handle.is_null() {
            if let Some(c) = unsafe { (*self.desc).cleanup } {
                unsafe { c(self.handle) };
            }
            self.handle = std::ptr::null_mut();
        }
        self.features = None;
    }

    fn activate(&mut self) {
        if !self.active {
            if let Some(a) = unsafe { (*self.desc).activate } {
                unsafe { a(self.handle) };
            }
            self.active = true;
        }
    }

    fn deactivate(&mut self) {
        if self.active {
            if let Some(d) = unsafe { (*self.desc).deactivate } {
                unsafe { d(self.handle) };
            }
            self.active = false;
        }
    }

    fn port(&self, index: usize) -> Option<&PortData> {
        self.data.ports.iter().find(|p| p.index as usize == index)
    }

    fn range(&self, p: &PortData) -> (f32, f32) {
        let k = if p.sample_rate { self.rate as f32 } else { 1.0 };
        let min = p.min.unwrap_or(0.0) * k;
        let max = p.max.unwrap_or(1.0) * k;
        if max > min { (min, max) } else { (min, min + 1.0) }
    }

    fn normalize(&self, p: &PortData, v: f32) -> f32 {
        if p.enumeration && !p.scale_points.is_empty() {
            let n = p.scale_points.len();
            let i =
                p.scale_points.iter().enumerate().min_by(|a, b| (a.1.0 - v).abs().total_cmp(&(b.1.0 - v).abs())).map(|x| x.0).unwrap_or(0);
            return if n > 1 { i as f32 / (n - 1) as f32 } else { 0.0 };
        }
        let (min, max) = self.range(p);
        let n = if p.logarithmic && min > 0.0 { (v / min).ln() / (max / min).ln() } else { (v - min) / (max - min) };
        n.clamp(0.0, 1.0)
    }

    fn denormalize(&self, p: &PortData, n: f32) -> f32 {
        let n = n.clamp(0.0, 1.0);
        if p.enumeration && !p.scale_points.is_empty() {
            let i = (n * (p.scale_points.len() - 1) as f32).round() as usize;
            return p.scale_points[i.min(p.scale_points.len() - 1)].0;
        }
        let (min, max) = self.range(p);
        if p.toggled {
            return if n >= 0.5 { max } else { min };
        }
        let v = if p.logarithmic && min > 0.0 { min * (max / min).powf(n) } else { min + n * (max - min) };
        if p.integer { v.round() } else { v }
    }

    fn steps(&self, p: &PortData) -> i32 {
        if p.toggled {
            2
        } else if p.enumeration && !p.scale_points.is_empty() {
            p.scale_points.len() as i32
        } else if p.integer {
            let (min, max) = self.range(p);
            ((max - min).round() as i32 + 1).max(2)
        } else {
            0
        }
    }

    fn text(&self, p: &PortData, v: f32) -> String {
        if let Some((_, l)) = p.scale_points.iter().find(|(x, _)| (*x - v).abs() < 1e-6) {
            return l.clone();
        }
        if p.toggled {
            return if v > 0.5 { "On".into() } else { "Off".into() };
        }
        let num = if p.integer { format!("{}", v.round() as i64) } else { format!("{v:.2}") };
        match &p.unit {
            Some(u) => format!("{num} {u}"),
            None => num,
        }
    }

    fn value(&self, index: usize) -> f32 {
        f32::from_bits(self.values[index].load(Ordering::Relaxed))
    }

    fn set_value(&self, index: usize, v: f32) {
        self.values[index].store(v.to_bits(), Ordering::Relaxed);
    }

    fn save_state(&mut self) -> State {
        let mut st = State::default();
        for p in &self.data.ports {
            if p.kind == PortKind::Control && p.input {
                st.ports.insert(p.symbol.clone(), self.value(p.index as usize));
            }
        }
        if let Some(save) = unsafe { self.state_iface.as_ref() }.and_then(|s| s.save) {
            let mut props: Vec<StateProp> = Vec::new();
            let feats = StateFeatures::new();
            let flags = LV2_STATE_IS_POD | LV2_STATE_IS_PORTABLE;
            let r = unsafe { save(self.handle, host::store_cb, &mut props as *mut _ as *mut c_void, flags, feats.as_ptr()) };
            if r != LV2_STATE_SUCCESS {
                log::warn!("{}: state save failed ({r})", self.data.name);
            }
            st.props = props;
        }
        st
    }

    fn restore_state(&mut self, st: &State) -> Result<(), String> {
        for (sym, v) in &st.ports {
            if let Some(p) = self.data.ports.iter().find(|p| &p.symbol == sym && p.kind == PortKind::Control && p.input) {
                self.set_value(p.index as usize, *v);
            }
        }
        if let (Some(restore), false) = (unsafe { self.state_iface.as_ref() }.and_then(|s| s.restore), st.props.is_empty()) {
            let lock = self.run_lock.clone();
            let _run = lock.lock();
            let feats = StateFeatures::new();
            let r = unsafe {
                restore(
                    self.handle,
                    host::retrieve_cb,
                    &st.props as *const _ as *mut c_void,
                    LV2_STATE_IS_POD | LV2_STATE_IS_PORTABLE,
                    feats.as_ptr(),
                )
            };
            if r != LV2_STATE_SUCCESS {
                return Err(format!("the plugin refused the state ({r})"));
            }
        }
        Ok(())
    }

    fn write_midi(&mut self, port: usize, midi: &[MidiEvent], n: usize) {
        let (seq_t, midi_t) = (self.urid_sequence, self.urid_midi);
        let buf = &mut self.atom_bufs[port];
        let bytes = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * 8) };
        let mut off = std::mem::size_of::<LV2_Atom_Sequence>();
        for ev in midi {
            let len = ev.data.len();
            let need = std::mem::size_of::<LV2_Atom_Event>() + len.next_multiple_of(8);
            if len == 0 || off + need > bytes.len() {
                continue;
            }
            let header = LV2_Atom_Event {
                frames: (ev.sample.max(0) as usize).min(n.saturating_sub(1)) as i64,
                body: LV2_Atom { size: len as u32, type_: midi_t },
            };
            unsafe { std::ptr::write_unaligned(bytes.as_mut_ptr().add(off) as *mut LV2_Atom_Event, header) };
            let d = off + std::mem::size_of::<LV2_Atom_Event>();
            bytes[d..d + len].copy_from_slice(&ev.data);
            off += need;
        }
        let seq = LV2_Atom_Sequence {
            atom: LV2_Atom { size: (off - std::mem::size_of::<LV2_Atom>()) as u32, type_: seq_t },
            body: LV2_Atom_Sequence_Body { unit: 0, pad: 0 },
        };
        unsafe { std::ptr::write_unaligned(bytes.as_mut_ptr() as *mut LV2_Atom_Sequence, seq) };
    }

    fn prepare_out(&mut self, port: usize) {
        let chunk = self.urid_chunk;
        let buf = &mut self.atom_bufs[port];
        let cap = buf.len() * 8;
        let a = LV2_Atom { size: (cap - std::mem::size_of::<LV2_Atom>()) as u32, type_: chunk };
        unsafe { std::ptr::write_unaligned(buf.as_mut_ptr() as *mut LV2_Atom, a) };
    }

    fn read_midi(&self, port: usize, out: &mut Vec<MidiEvent>) {
        let buf = &self.atom_bufs[port];
        let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, buf.len() * 8) };
        let seq: LV2_Atom_Sequence = unsafe { std::ptr::read_unaligned(bytes.as_ptr() as *const LV2_Atom_Sequence) };
        if seq.atom.type_ != self.urid_sequence {
            return;
        }
        let end = (std::mem::size_of::<LV2_Atom>() + seq.atom.size as usize).min(bytes.len());
        let mut off = std::mem::size_of::<LV2_Atom_Sequence>();
        while off + std::mem::size_of::<LV2_Atom_Event>() <= end {
            let ev: LV2_Atom_Event = unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(off) as *const LV2_Atom_Event) };
            let d = off + std::mem::size_of::<LV2_Atom_Event>();
            let len = ev.body.size as usize;
            if d + len > end {
                break;
            }
            if ev.body.type_ == self.urid_midi && len > 0 {
                out.push(MidiEvent { sample: ev.frames as i32, data: bytes[d..d + len].to_vec() });
            }
            off = d + len.next_multiple_of(8);
        }
    }

    fn process_impl(&mut self, ctx: ProcessContext<f32>) {
        let n = ctx.buffer.num_samples();
        if !self.active || n == 0 || self.handle.is_null() {
            return;
        }
        if n > self.block {
            log::warn!("{}: block of {n} samples exceeds the prepared {}", self.data.name, self.block);
            return;
        }
        let lock = self.run_lock.clone();
        let Some(_run) = lock.try_lock() else { return };
        let (desc, h) = (unsafe { &*self.desc }, self.handle);
        let (Some(connect), Some(run)) = (desc.connect_port, desc.run) else { return };

        // controls
        for p in &self.data.ports {
            if p.kind == PortKind::Control && p.input {
                self.controls[p.index as usize] = f32::from_bits(self.values[p.index as usize].load(Ordering::Relaxed));
            }
        }
        for p in self.data.ports.iter().filter(|p| p.kind == PortKind::Control) {
            unsafe { connect(h, p.index, &mut self.controls[p.index as usize] as *mut f32 as *mut c_void) };
        }

        // audio
        if self.zeros.len() < n {
            self.zeros.resize(n, 0.0);
        }
        self.zeros[..n].fill(0.0);
        let buf_ch = ctx.buffer.num_channels();
        for (ch, &port) in self.audio_in.iter().enumerate() {
            let ptr = if ch < ctx.main_in && ch < buf_ch { ctx.buffer.channel_mut(ch).as_mut_ptr() } else { self.zeros.as_mut_ptr() };
            unsafe { connect(h, port as u32, ptr as *mut c_void) };
        }
        for (ch, &port) in self.sc_in.iter().enumerate() {
            let src = ctx.main_in + ch;
            let ptr = if ch < ctx.sidechain && src < buf_ch { ctx.buffer.channel_mut(src).as_mut_ptr() } else { self.zeros.as_mut_ptr() };
            unsafe { connect(h, port as u32, ptr as *mut c_void) };
        }
        let n_out = self.audio_out.len() + self.cv.len();
        self.outs.resize_with(n_out, Vec::new);
        for o in self.outs.iter_mut() {
            if o.len() < n {
                o.resize(n, 0.0);
            }
            o[..n].fill(0.0);
        }
        for (i, &port) in self.audio_out.iter().enumerate() {
            unsafe { connect(h, port as u32, self.outs[i].as_mut_ptr() as *mut c_void) };
        }
        for (i, &port) in self.cv.iter().enumerate() {
            // CV inputs get silence, outputs a scratch buffer
            let ptr = if self.port(port).is_some_and(|p| p.input) {
                self.zeros.as_mut_ptr()
            } else {
                self.outs[self.audio_out.len() + i].as_mut_ptr()
            };
            unsafe { connect(h, port as u32, ptr as *mut c_void) };
        }

        // atoms
        for i in 0..self.atom_in.len() {
            let port = self.atom_in[i];
            let midi = if self.port(port).is_some_and(|p| p.midi) { ctx.midi_in } else { &[] };
            self.write_midi(port, midi, n);
            unsafe { connect(h, port as u32, self.atom_bufs[port].as_mut_ptr() as *mut c_void) };
        }
        for i in 0..self.atom_out.len() {
            let port = self.atom_out[i];
            self.prepare_out(port);
            unsafe { connect(h, port as u32, self.atom_bufs[port].as_mut_ptr() as *mut c_void) };
        }
        for p in self.data.ports.iter().filter(|p| p.kind == PortKind::Other) {
            unsafe { connect(h, p.index, std::ptr::null_mut()) };
        }

        unsafe {
            self.worker.deliver(self.worker_iface, h);
            run(h, n as u32);
            if let Some(end) = self.worker_iface.as_ref().and_then(|w| w.end_run) {
                end(h);
            }
        }

        // results
        for (ch, out) in self.outs.iter().take(self.audio_out.len()).enumerate() {
            if ch < ctx.main_out && ch < buf_ch {
                ctx.buffer.channel_mut(ch)[..n].copy_from_slice(&out[..n]);
            }
        }
        for ch in self.audio_out.len()..ctx.main_out.min(buf_ch) {
            ctx.buffer.channel_mut(ch)[..n].fill(0.0);
        }
        for &port in &self.atom_out {
            self.read_midi(port, ctx.midi_out);
        }
        for p in &self.data.ports {
            if p.kind == PortKind::Control && !p.input {
                self.values[p.index as usize].store(self.controls[p.index as usize].to_bits(), Ordering::Relaxed);
            }
        }
        if let Some(lp) = self.latency_port {
            self.latency = self.controls[lp].max(0.0).round() as u32;
        }
    }

    /// Runs one silent block so the plugin reports its latency.
    fn probe_latency(&mut self) {
        if self.latency_port.is_none() {
            return;
        }
        let n = self.block.min(64);
        let mut buf = ag_protocol::audio::AudioBuffer::<f32>::new(self.audio_in.len().max(self.audio_out.len()).max(1), n);
        let pos = Default::default();
        let mut out = Vec::new();
        let (main_in, main_out) = (self.audio_in.len(), self.audio_out.len());
        self.process_impl(ProcessContext {
            buffer: &mut buf,
            main_in,
            main_out,
            sidechain: 0,
            midi_in: &[],
            midi_out: &mut out,
            pos: &pos,
        });
    }
}

impl PluginInstance for Lv2Instance {
    fn name(&self) -> String {
        self.data.name.clone()
    }

    fn num_inputs(&self) -> usize {
        self.audio_in.len()
    }

    fn num_outputs(&self) -> usize {
        self.audio_out.len()
    }

    fn num_sidechain(&self) -> usize {
        self.sc_in.len()
    }

    fn accepts_midi(&self) -> bool {
        self.data.accepts_midi()
    }

    fn latency_samples(&self) -> u32 {
        self.latency
    }

    fn prepare(&mut self, sample_rate: f64, max_block: usize) -> Result<(), String> {
        let max_block = max_block.max(1);
        self.on_main(move |me| {
            if (sample_rate - me.rate).abs() > 0.5 || max_block > me.block {
                // the sample rate is fixed per instance: instantiate again
                let state = me.save_state();
                me.cleanup();
                me.instantiate(sample_rate, max_block.max(DEFAULT_BLOCK))?;
                me.restore_state(&state)?;
            }
            me.activate();
            me.probe_latency();
            Ok(())
        })
    }

    fn release(&mut self) {
        if self.active {
            self.on_main(|me| me.deactivate());
        }
    }

    fn process_f32(&mut self, ctx: ProcessContext<f32>) {
        self.process_impl(ctx)
    }

    fn parameters(&mut self) -> Vec<ParameterInfo> {
        self.params
            .iter()
            .enumerate()
            .filter_map(|(i, &port)| {
                let p = self.port(port)?;
                let v = self.value(port);
                let steps = self.steps(p);
                let all_values = if steps > 0 && steps <= 64 {
                    (0..steps).map(|s| self.text(p, self.denormalize(p, s as f32 / (steps - 1).max(1) as f32))).collect()
                } else {
                    vec![]
                };
                Some(ParameterInfo {
                    idx: i as i32,
                    name: p.name.clone(),
                    label: self.text(p, v),
                    default_value: self.normalize(p, p.default.unwrap_or(v)),
                    current_value: self.normalize(p, v),
                    num_steps: steps,
                    is_discrete: steps > 0,
                    is_boolean: p.toggled,
                    is_automatable: true,
                    category: String::new(),
                    all_values,
                })
            })
            .collect()
    }

    fn get_param(&self, idx: usize) -> f32 {
        let Some(&port) = self.params.get(idx) else { return 0.0 };
        self.port(port).map(|p| self.normalize(p, self.value(port))).unwrap_or(0.0)
    }

    fn set_param(&mut self, idx: usize, value: f32) {
        let Some(&port) = self.params.get(idx) else { return };
        if let Some(p) = self.port(port) {
            let v = self.denormalize(p, value);
            self.set_value(port, v);
        }
    }

    fn programs(&self) -> Vec<String> {
        self.data.presets.iter().map(|p| p.name.clone()).collect()
    }

    fn set_program(&mut self, idx: usize) {
        let Some(preset) = self.data.presets.get(idx).cloned() else { return };
        for (sym, v) in preset.values {
            let Some(port) =
                self.data.ports.iter().find(|p| p.symbol == sym && p.kind == PortKind::Control && p.input).map(|p| p.index as usize)
            else {
                continue;
            };
            self.set_value(port, v);
            if let (Some(cb), Some(i)) = (&self.callbacks, self.params.iter().position(|&x| x == port)) {
                cb.param_value_changed(i, self.get_param(i));
            }
        }
    }

    fn get_state(&mut self) -> Vec<u8> {
        let st = self.on_main(|me| me.save_state());
        serde_json::to_vec(&st).unwrap_or_default()
    }

    fn set_state(&mut self, data: &[u8]) -> Result<(), String> {
        let st: State = serde_json::from_slice(data).map_err(|e| format!("invalid LV2 state: {e}"))?;
        self.on_main(move |me| me.restore_state(&st))
    }

    fn set_callbacks(&mut self, cb: Arc<dyn HostCallbacks>) {
        self.callbacks = Some(cb);
    }
}

impl Drop for Lv2Instance {
    fn drop(&mut self) {
        self.on_main(|me| {
            me.cleanup();
            me.lib = None;
        });
    }
}
