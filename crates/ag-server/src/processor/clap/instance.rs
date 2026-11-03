//! A CLAP plugin instance behind the [`PluginInstance`] trait.

use std::ffi::{CString, c_void};
use std::sync::Arc;
use std::sync::atomic::Ordering;

use ag_protocol::audio::{MidiEvent, PositionInfo, Sample};
use ag_protocol::types::ParameterInfo;
use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::events::*;
use clap_sys::ext::audio_ports::*;
use clap_sys::ext::gui::*;
use clap_sys::ext::latency::{CLAP_EXT_LATENCY, clap_plugin_latency};
use clap_sys::ext::params::*;
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_plugin_state};
use clap_sys::ext::tail::{CLAP_EXT_TAIL, clap_plugin_tail};
use clap_sys::fixedpoint::{CLAP_BEATTIME_FACTOR, CLAP_SECTIME_FACTOR};
use clap_sys::plugin::clap_plugin;
use clap_sys::process::{CLAP_PROCESS_ERROR, clap_process};
use clap_sys::stream::{clap_istream, clap_ostream};

use super::events::{AnyEvent, InputEvents, OutEvent, OutputEvents};
use super::host::HostData;
use super::{ClapLibrary, cstr};
use crate::main_thread;
use crate::processor::{HostCallbacks, PluginInstance, ProcessContext};

#[derive(Debug, Clone)]
struct ParamMeta {
    id: u32,
    flags: u32,
    name: String,
    module: String,
    min: f64,
    max: f64,
    default: f64,
}

impl ParamMeta {
    fn normalize(&self, v: f64) -> f32 {
        if self.max > self.min { ((v - self.min) / (self.max - self.min)).clamp(0.0, 1.0) as f32 } else { 0.0 }
    }

    fn denormalize(&self, v: f32) -> f64 {
        let v = self.min + v.clamp(0.0, 1.0) as f64 * (self.max - self.min);
        if self.flags & CLAP_PARAM_IS_STEPPED != 0 { v.round() } else { v }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Port {
    channels: u32,
    flags: u32,
}

/// Per sample type scratch buffers and pointer arrays.
struct Scratch<T> {
    zeros: Vec<T>,
    outs: Vec<Vec<Vec<T>>>,
    in_ptrs: Vec<Vec<*mut T>>,
    out_ptrs: Vec<Vec<*mut T>>,
}

impl<T> Default for Scratch<T> {
    fn default() -> Self {
        Self { zeros: Vec::new(), outs: Vec::new(), in_ptrs: Vec::new(), out_ptrs: Vec::new() }
    }
}

trait ClapSample: Sample {
    fn set(buf: &mut clap_audio_buffer, ptrs: *mut *mut Self);
    fn scratch(inst: &mut ClapInstance) -> &mut Scratch<Self>;
}

impl ClapSample for f32 {
    fn set(buf: &mut clap_audio_buffer, ptrs: *mut *mut Self) {
        buf.data32 = ptrs;
    }
    fn scratch(inst: &mut ClapInstance) -> &mut Scratch<Self> {
        &mut inst.scratch_f
    }
}

impl ClapSample for f64 {
    fn set(buf: &mut clap_audio_buffer, ptrs: *mut *mut Self) {
        buf.data64 = ptrs;
    }
    fn scratch(inst: &mut ClapInstance) -> &mut Scratch<Self> {
        &mut inst.scratch_d
    }
}

pub struct ClapInstance {
    _lib: Arc<ClapLibrary>,
    host: Arc<HostData>,
    plugin: *const clap_plugin,
    name: String,
    params_ext: *const clap_plugin_params,
    state_ext: *const clap_plugin_state,
    latency_ext: *const clap_plugin_latency,
    tail_ext: *const clap_plugin_tail,
    gui_ext: *const clap_plugin_gui,
    gui_api: Option<&'static std::ffi::CStr>,
    gui_created: bool,
    in_ports: Vec<Port>,
    out_ports: Vec<Port>,
    main_in: Option<usize>,
    sc_in: Option<usize>,
    main_out: Option<usize>,
    params: Vec<ParamMeta>,
    values: Vec<f64>,
    pending: Vec<(u32, f64)>,
    in_events: Box<InputEvents>,
    out_events: Box<OutputEvents>,
    active: bool,
    processing: bool,
    sample_rate: f64,
    max_block: usize,
    latency: u32,
    steady_time: i64,
    scratch_f: Scratch<f32>,
    scratch_d: Scratch<f64>,
    callbacks: Option<Arc<dyn HostCallbacks>>,
}

// The raw pointers are only dereferenced on the plugin main thread (via
// main_thread::run) or on the audio thread in process(), following the CLAP
// threading rules.
unsafe impl Send for ClapInstance {}

struct SendPtr<T>(*mut T);
unsafe impl<T> Send for SendPtr<T> {}

fn platform_gui_api() -> &'static std::ffi::CStr {
    #[cfg(target_os = "macos")]
    {
        CLAP_WINDOW_API_COCOA
    }
    #[cfg(windows)]
    {
        CLAP_WINDOW_API_WIN32
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        CLAP_WINDOW_API_X11
    }
}

impl ClapInstance {
    /// Instantiates plugin `id` of `lib`. `channels` is the channel count the
    /// client asked for (CLAP ports are fixed, so it is informational).
    pub fn create(
        lib: Arc<ClapLibrary>,
        id: &str,
        _channels: usize,
        callbacks: Option<Arc<dyn HostCallbacks>>,
    ) -> Result<Self, String> {
        let host = HostData::new();
        let cid = CString::new(id).map_err(|e| e.to_string())?;
        let lib2 = lib.clone();
        let h2 = host.clone();
        let plugin = main_thread::run(move || -> Result<SendPtr<clap_plugin>, String> {
            let f = lib2.factory().ok_or("bundle has no plugin factory")?;
            let create = f.create_plugin.ok_or("factory has no create_plugin")?;
            let p = unsafe { create(f, h2.host_ptr(), cid.as_ptr()) };
            if p.is_null() {
                return Err(format!("failed to create plugin {}", cid.to_string_lossy()));
            }
            h2.plugin.store(p as *mut _, Ordering::SeqCst);
            let plugin = unsafe { &*p };
            if !plugin.init.is_some_and(|init| unsafe { init(p) }) {
                h2.shutdown();
                if let Some(d) = plugin.destroy {
                    unsafe { d(p) };
                }
                return Err("plugin init failed".into());
            }
            Ok(SendPtr(p as *mut _))
        })?
        .0 as *const clap_plugin;

        let name = unsafe { cstr((*(*plugin).desc).name) };
        *host.name.lock() = name.clone();
        *host.callbacks.lock() = callbacks.clone();
        let mut inst = Self {
            _lib: lib,
            host,
            plugin,
            name,
            params_ext: std::ptr::null(),
            state_ext: std::ptr::null(),
            latency_ext: std::ptr::null(),
            tail_ext: std::ptr::null(),
            gui_ext: std::ptr::null(),
            gui_api: None,
            gui_created: false,
            in_ports: vec![],
            out_ports: vec![],
            main_in: None,
            sc_in: None,
            main_out: None,
            params: vec![],
            values: vec![],
            pending: vec![],
            in_events: InputEvents::new(),
            out_events: OutputEvents::new(),
            active: false,
            processing: false,
            sample_rate: 48000.0,
            max_block: 512,
            latency: 0,
            steady_time: 0,
            scratch_f: Scratch::default(),
            scratch_d: Scratch::default(),
            callbacks,
        };
        inst.on_main(|me| me.query_extensions());
        Ok(inst)
    }

    /// Runs `f` on the plugin main thread with exclusive access to `self`.
    fn on_main<R: Send + 'static>(&mut self, f: impl FnOnce(&mut Self) -> R + Send + 'static) -> R {
        let p = SendPtr(self as *mut Self);
        main_thread::run(move || {
            let p = p;
            // SAFETY: the caller holds &mut self and blocks until we return.
            f(unsafe { &mut *p.0 })
        })
    }

    fn on_main_ref<R: Send + 'static>(&self, f: impl FnOnce(&Self) -> R + Send + 'static) -> R {
        let p = SendPtr(self as *const Self as *mut Self);
        main_thread::run(move || {
            let p = p;
            f(unsafe { &*p.0 })
        })
    }

    fn ext<T>(&self, id: &std::ffi::CStr) -> *const T {
        let plugin = unsafe { &*self.plugin };
        match plugin.get_extension {
            Some(g) => unsafe { g(self.plugin, id.as_ptr()) as *const T },
            None => std::ptr::null(),
        }
    }

    fn query_extensions(&mut self) {
        self.params_ext = self.ext(CLAP_EXT_PARAMS);
        self.state_ext = self.ext(CLAP_EXT_STATE);
        self.latency_ext = self.ext(CLAP_EXT_LATENCY);
        self.tail_ext = self.ext(CLAP_EXT_TAIL);
        self.gui_ext = self.ext(CLAP_EXT_GUI);
        if let Some(gui) = unsafe { self.gui_ext.as_ref() } {
            let api = platform_gui_api();
            if gui.is_api_supported.is_some_and(|f| unsafe { f(self.plugin, api.as_ptr(), true) }) {
                self.gui_api = Some(api);
            }
        }
        self.read_ports();
        self.read_params();
    }

    fn read_ports(&mut self) {
        let ports: *const clap_plugin_audio_ports = self.ext(CLAP_EXT_AUDIO_PORTS);
        let read = |is_input: bool| -> Vec<Port> {
            let Some(p) = (unsafe { ports.as_ref() }) else { return vec![] };
            let (Some(count), Some(get)) = (p.count, p.get) else { return vec![] };
            let n = unsafe { count(self.plugin, is_input) };
            (0..n)
                .filter_map(|i| {
                    let mut info: clap_audio_port_info = unsafe { std::mem::zeroed() };
                    unsafe { get(self.plugin, i, is_input, &mut info) }
                        .then_some(Port { channels: info.channel_count, flags: info.flags })
                })
                .collect()
        };
        self.in_ports = read(true);
        self.out_ports = read(false);
        let main = |ports: &[Port]| {
            ports.iter().position(|p| p.flags & CLAP_AUDIO_PORT_IS_MAIN != 0).or(if ports.is_empty() { None } else { Some(0) })
        };
        self.main_in = main(&self.in_ports);
        self.main_out = main(&self.out_ports);
        self.sc_in = (0..self.in_ports.len()).find(|i| Some(*i) != self.main_in);
    }

    fn read_params(&mut self) {
        self.params.clear();
        let Some(p) = (unsafe { self.params_ext.as_ref() }) else { return };
        let (Some(count), Some(get_info)) = (p.count, p.get_info) else { return };
        let n = unsafe { count(self.plugin) };
        for i in 0..n {
            let mut info: clap_param_info = unsafe { std::mem::zeroed() };
            if unsafe { get_info(self.plugin, i, &mut info) } {
                self.params.push(ParamMeta {
                    id: info.id,
                    flags: info.flags,
                    name: unsafe { cstr(info.name.as_ptr()) },
                    module: unsafe { cstr(info.module.as_ptr()) },
                    min: info.min_value,
                    max: info.max_value,
                    default: info.default_value,
                });
            }
        }
        self.values = self.params.iter().map(|m| self.read_value(m.id).unwrap_or(m.default)).collect();
    }

    fn read_value(&self, id: u32) -> Option<f64> {
        let p = unsafe { self.params_ext.as_ref() }?;
        let get = p.get_value?;
        let mut v = 0.0;
        unsafe { get(self.plugin, id, &mut v) }.then_some(v)
    }

    fn value_text(&self, id: u32, v: f64) -> Option<String> {
        let p = unsafe { self.params_ext.as_ref() }?;
        let f = p.value_to_text?;
        let mut buf = [0 as std::ffi::c_char; 128];
        unsafe { f(self.plugin, id, v, buf.as_mut_ptr(), buf.len() as u32) }.then(|| unsafe { cstr(buf.as_ptr()) })
    }

    /// Sends pending parameter changes through `params.flush` (used while
    /// the plugin is not processing).
    fn flush_params(&mut self) {
        let Some(p) = (unsafe { self.params_ext.as_ref() }) else { return };
        let Some(flush) = p.flush else { return };
        self.in_events.events.clear();
        for (id, v) in self.pending.drain(..) {
            self.in_events.events.push(AnyEvent::param(0, id, v));
        }
        self.out_events.events.clear();
        unsafe { flush(self.plugin, self.in_events.raw(), self.out_events.raw()) };
        self.in_events.events.clear();
        self.handle_out_events(None);
    }

    fn handle_out_events(&mut self, mut midi_out: Option<&mut Vec<MidiEvent>>) {
        for e in std::mem::take(&mut self.out_events.events) {
            match e {
                OutEvent::Param { id, value } => {
                    if let Some(idx) = self.params.iter().position(|m| m.id == id) {
                        self.values[idx] = value;
                        if let Some(cb) = &self.callbacks {
                            cb.param_value_changed(idx, self.params[idx].normalize(value));
                        }
                    }
                }
                OutEvent::Gesture { id, begin } => {
                    if let (Some(idx), Some(cb)) = (self.params.iter().position(|m| m.id == id), &self.callbacks) {
                        cb.param_gesture(idx, begin);
                    }
                }
                OutEvent::Midi { time, data, len } => {
                    if let Some(out) = midi_out.as_deref_mut() {
                        out.push(MidiEvent { sample: time as i32, data: data[..len as usize].to_vec() });
                    }
                }
            }
        }
    }

    fn activate(&mut self) -> Result<(), String> {
        let plugin = unsafe { &*self.plugin };
        if self.active {
            self.deactivate();
        }
        let act = plugin.activate.ok_or("plugin has no activate")?;
        if !unsafe { act(self.plugin, self.sample_rate, 1, self.max_block as u32) } {
            return Err("plugin activation failed".into());
        }
        self.active = true;
        self.host.restart_requested.store(false, Ordering::Release);
        self.latency = self.read_latency();
        Ok(())
    }

    fn deactivate(&mut self) {
        let plugin = unsafe { &*self.plugin };
        if self.processing {
            if let Some(stop) = plugin.stop_processing {
                unsafe { stop(self.plugin) };
            }
            self.processing = false;
        }
        if self.active {
            if let Some(d) = plugin.deactivate {
                unsafe { d(self.plugin) };
            }
            self.active = false;
        }
    }

    fn read_latency(&self) -> u32 {
        unsafe { self.latency_ext.as_ref() }.and_then(|l| l.get).map(|g| unsafe { g(self.plugin) }).unwrap_or(0)
    }

    fn transport(pos: &PositionInfo) -> clap_event_transport {
        let mut flags = 0;
        let mut t: clap_event_transport = unsafe { std::mem::zeroed() };
        t.header = clap_event_header {
            size: std::mem::size_of::<clap_event_transport>() as u32,
            time: 0,
            space_id: CLAP_CORE_EVENT_SPACE_ID,
            type_: CLAP_EVENT_TRANSPORT,
            flags: 0,
        };
        if let Some(bpm) = pos.bpm {
            flags |= CLAP_TRANSPORT_HAS_TEMPO;
            t.tempo = bpm;
        }
        if let Some(ppq) = pos.ppq_position {
            flags |= CLAP_TRANSPORT_HAS_BEATS_TIMELINE;
            t.song_pos_beats = (ppq * CLAP_BEATTIME_FACTOR as f64) as i64;
            if let Some(bar) = pos.ppq_position_of_last_bar_start {
                t.bar_start = (bar * CLAP_BEATTIME_FACTOR as f64) as i64;
            }
        }
        if let Some(secs) = pos.time_in_seconds {
            flags |= CLAP_TRANSPORT_HAS_SECONDS_TIMELINE;
            t.song_pos_seconds = (secs * CLAP_SECTIME_FACTOR as f64) as i64;
        }
        if pos.time_sig_numerator > 0 && pos.time_sig_denominator > 0 {
            flags |= CLAP_TRANSPORT_HAS_TIME_SIGNATURE;
            t.tsig_num = pos.time_sig_numerator as u16;
            t.tsig_denom = pos.time_sig_denominator as u16;
        }
        if pos.is_playing {
            flags |= CLAP_TRANSPORT_IS_PLAYING;
        }
        if pos.is_recording {
            flags |= CLAP_TRANSPORT_IS_RECORDING;
        }
        if pos.is_looping {
            flags |= CLAP_TRANSPORT_IS_LOOP_ACTIVE;
            if let (Some(s), Some(e)) = (pos.loop_start_ppq, pos.loop_end_ppq) {
                t.loop_start_beats = (s * CLAP_BEATTIME_FACTOR as f64) as i64;
                t.loop_end_beats = (e * CLAP_BEATTIME_FACTOR as f64) as i64;
            }
        }
        t.flags = flags;
        t
    }

    fn process_impl<T: ClapSample>(&mut self, ctx: ProcessContext<T>) {
        if !self.active {
            return;
        }
        let plugin = unsafe { &*self.plugin };
        {
            let mut at = self.host.audio_thread.lock();
            if at.is_none() {
                *at = Some(std::thread::current().id());
            }
        }
        if !self.processing {
            if !plugin.start_processing.is_none_or(|s| unsafe { s(self.plugin) }) {
                return;
            }
            self.processing = true;
        }
        let n = ctx.buffer.num_samples();

        // events: parameter changes first, then midi
        self.in_events.events.clear();
        for (id, v) in self.pending.drain(..) {
            self.in_events.events.push(AnyEvent::param(0, id, v));
        }
        for ev in ctx.midi_in {
            let t = (ev.sample.max(0) as u32).min(n.saturating_sub(1) as u32);
            if let Some(e) = AnyEvent::midi(t, &ev.data) {
                self.in_events.events.push(e);
            }
        }
        self.in_events.sort();
        self.out_events.events.clear();
        let transport = Self::transport(ctx.pos);

        let (in_ports, out_ports) = (self.in_ports.clone(), self.out_ports.clone());
        let (main_in, sc_in, main_out) = (self.main_in, self.sc_in, self.main_out);
        let scratch = T::scratch(self);
        if scratch.zeros.len() < n {
            scratch.zeros.resize(n, T::default());
        }
        scratch.outs.resize_with(out_ports.len(), Vec::new);
        for (pi, p) in out_ports.iter().enumerate() {
            let o = &mut scratch.outs[pi];
            o.resize_with(p.channels as usize, Vec::new);
            for ch in o.iter_mut() {
                ch.resize(n, T::default());
            }
        }
        let buf_ch = ctx.buffer.num_channels();
        let zeros = scratch.zeros.as_mut_ptr();
        scratch.in_ptrs.resize_with(in_ports.len(), Vec::new);
        for (pi, p) in in_ports.iter().enumerate() {
            let ptrs = &mut scratch.in_ptrs[pi];
            ptrs.clear();
            let base = if Some(pi) == main_in {
                Some(0)
            } else if Some(pi) == sc_in && ctx.sidechain > 0 {
                Some(ctx.main_in)
            } else {
                None
            };
            for ch in 0..p.channels as usize {
                let ptr = match base {
                    Some(b) if b + ch < buf_ch && (Some(pi) == main_in || ch < ctx.sidechain) => {
                        ctx.buffer.channel_mut(b + ch).as_mut_ptr()
                    }
                    _ => zeros,
                };
                ptrs.push(ptr);
            }
        }
        scratch.out_ptrs.resize_with(out_ports.len(), Vec::new);
        for pi in 0..out_ports.len() {
            let ptrs = &mut scratch.out_ptrs[pi];
            ptrs.clear();
            for ch in scratch.outs[pi].iter_mut() {
                ptrs.push(ch.as_mut_ptr());
            }
        }
        let mut ins: Vec<clap_audio_buffer> = in_ports
            .iter()
            .enumerate()
            .map(|(pi, p)| {
                let mut b = clap_audio_buffer {
                    data32: std::ptr::null_mut(),
                    data64: std::ptr::null_mut(),
                    channel_count: p.channels,
                    latency: 0,
                    constant_mask: 0,
                };
                T::set(&mut b, scratch.in_ptrs[pi].as_mut_ptr());
                b
            })
            .collect();
        let mut outs: Vec<clap_audio_buffer> = out_ports
            .iter()
            .enumerate()
            .map(|(pi, p)| {
                let mut b = clap_audio_buffer {
                    data32: std::ptr::null_mut(),
                    data64: std::ptr::null_mut(),
                    channel_count: p.channels,
                    latency: 0,
                    constant_mask: 0,
                };
                T::set(&mut b, scratch.out_ptrs[pi].as_mut_ptr());
                b
            })
            .collect();
        let process = clap_process {
            steady_time: self.steady_time,
            frames_count: n as u32,
            transport: &transport,
            audio_inputs: ins.as_mut_ptr(),
            audio_outputs: outs.as_mut_ptr(),
            audio_inputs_count: ins.len() as u32,
            audio_outputs_count: outs.len() as u32,
            in_events: self.in_events.raw(),
            out_events: self.out_events.raw(),
        };
        let status = match plugin.process {
            Some(p) => unsafe { p(self.plugin, &process) },
            None => CLAP_PROCESS_ERROR,
        };
        self.steady_time += n as i64;
        if status == CLAP_PROCESS_ERROR {
            log::warn!("{}: process returned an error", self.name);
        }
        if let Some(mo) = main_out {
            let scratch = T::scratch(self);
            let chans = (out_ports[mo].channels as usize).min(ctx.main_out).min(buf_ch);
            for ch in 0..chans {
                ctx.buffer.channel_mut(ch)[..n].copy_from_slice(&scratch.outs[mo][ch][..n]);
            }
        }
        self.handle_out_events(Some(ctx.midi_out));
    }
}

unsafe extern "C" fn ostream_write(s: *const clap_ostream, buf: *const c_void, size: u64) -> i64 {
    let v = unsafe { &mut *((*s).ctx as *mut Vec<u8>) };
    let data = unsafe { std::slice::from_raw_parts(buf as *const u8, size as usize) };
    v.extend_from_slice(data);
    size as i64
}

struct ReadCursor<'a> {
    data: &'a [u8],
    pos: usize,
}

unsafe extern "C" fn istream_read(s: *const clap_istream, buf: *mut c_void, size: u64) -> i64 {
    let c = unsafe { &mut *((*s).ctx as *mut ReadCursor) };
    let n = (size as usize).min(c.data.len() - c.pos);
    unsafe { std::ptr::copy_nonoverlapping(c.data.as_ptr().add(c.pos), buf as *mut u8, n) };
    c.pos += n;
    n as i64
}

impl PluginInstance for ClapInstance {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn num_inputs(&self) -> usize {
        self.main_in.map(|i| self.in_ports[i].channels as usize).unwrap_or(0)
    }

    fn num_outputs(&self) -> usize {
        self.main_out.map(|i| self.out_ports[i].channels as usize).unwrap_or(0)
    }

    fn num_sidechain(&self) -> usize {
        self.sc_in.map(|i| self.in_ports[i].channels as usize).unwrap_or(0)
    }

    fn accepts_midi(&self) -> bool {
        let np: *const clap_sys::ext::note_ports::clap_plugin_note_ports = self.ext(clap_sys::ext::note_ports::CLAP_EXT_NOTE_PORTS);
        unsafe { np.as_ref() }.and_then(|n| n.count).is_some_and(|c| unsafe { c(self.plugin, true) } > 0)
    }

    fn latency_samples(&self) -> u32 {
        if self.host.latency_changed.swap(false, Ordering::AcqRel) && self.active {
            return self.on_main_ref(|me| me.read_latency());
        }
        self.latency
    }

    fn tail_seconds(&self) -> f64 {
        let tail = self.on_main_ref(|me| {
            unsafe { me.tail_ext.as_ref() }.and_then(|t| t.get).map(|g| unsafe { g(me.plugin) }).unwrap_or(0)
        });
        if tail == u32::MAX { f64::INFINITY } else { tail as f64 / self.sample_rate }
    }

    fn supports_double(&self) -> bool {
        let all64 = |ports: &[Port]| ports.iter().all(|p| p.flags & CLAP_AUDIO_PORT_SUPPORTS_64BITS != 0);
        !self.out_ports.is_empty() && all64(&self.in_ports) && all64(&self.out_ports)
    }

    fn prepare(&mut self, sample_rate: f64, max_block: usize) -> Result<(), String> {
        self.sample_rate = sample_rate;
        self.max_block = max_block;
        self.on_main(|me| me.activate())
    }

    fn release(&mut self) {
        if self.active {
            self.on_main(|me| me.deactivate());
        }
    }

    fn process_f32(&mut self, ctx: ProcessContext<f32>) {
        self.process_impl(ctx)
    }

    fn process_f64(&mut self, ctx: ProcessContext<f64>) {
        if self.supports_double() {
            self.process_impl(ctx)
        } else {
            let mut tmp = ag_protocol::audio::AudioBuffer::<f32>::default();
            tmp.convert_from(ctx.buffer);
            self.process_impl(ProcessContext {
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
    }

    fn parameters(&mut self) -> Vec<ParameterInfo> {
        if self.host.params_changed.swap(false, Ordering::AcqRel) {
            self.on_main(|m| m.read_params());
        }
        self.on_main_ref(|me| {
            me.params
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let stepped = m.flags & CLAP_PARAM_IS_STEPPED != 0;
                    let steps = if stepped { (m.max - m.min).round() as i32 + 1 } else { 0 };
                    let all_values = if stepped && steps <= 64 {
                        (0..steps).map(|s| me.value_text(m.id, m.min + s as f64).unwrap_or_else(|| s.to_string())).collect()
                    } else {
                        vec![]
                    };
                    ParameterInfo {
                        idx: i as i32,
                        name: m.name.clone(),
                        label: me.value_text(m.id, me.values[i]).unwrap_or_default(),
                        default_value: m.normalize(m.default),
                        current_value: m.normalize(me.values[i]),
                        num_steps: steps,
                        is_discrete: stepped,
                        is_boolean: stepped && steps == 2,
                        is_automatable: m.flags & CLAP_PARAM_IS_AUTOMATABLE != 0 && m.flags & CLAP_PARAM_IS_READONLY == 0,
                        category: m.module.clone(),
                        all_values,
                    }
                })
                .collect()
        })
    }

    fn get_param(&self, idx: usize) -> f32 {
        let Some(m) = self.params.get(idx) else { return 0.0 };
        if let Some((_, v)) = self.pending.iter().rev().find(|(id, _)| *id == m.id) {
            return m.normalize(*v);
        }
        let id = m.id;
        let v = self.on_main_ref(move |me| me.read_value(id)).unwrap_or(self.values[idx]);
        m.normalize(v)
    }

    fn set_param(&mut self, idx: usize, value: f32) {
        let Some(m) = self.params.get(idx) else { return };
        let v = m.denormalize(value);
        self.values[idx] = v;
        self.pending.push((m.id, v));
        if !self.processing {
            self.on_main(|me| me.flush_params());
        }
    }

    fn get_state(&mut self) -> Vec<u8> {
        self.on_main(|me| {
            let mut data: Vec<u8> = Vec::new();
            let Some(st) = (unsafe { me.state_ext.as_ref() }) else { return data };
            let Some(save) = st.save else { return data };
            let stream = clap_ostream { ctx: &mut data as *mut Vec<u8> as *mut c_void, write: Some(ostream_write) };
            if !unsafe { save(me.plugin, &stream) } {
                log::warn!("{}: state save failed", me.name);
            }
            data
        })
    }

    fn set_state(&mut self, data: &[u8]) -> Result<(), String> {
        let data = data.to_vec();
        self.on_main(move |me| {
            let st = unsafe { me.state_ext.as_ref() }.ok_or("plugin has no state extension")?;
            let load = st.load.ok_or("plugin cannot load state")?;
            let mut cur = ReadCursor { data: &data, pos: 0 };
            let stream = clap_istream { ctx: &mut cur as *mut ReadCursor as *mut c_void, read: Some(istream_read) };
            if !unsafe { load(me.plugin, &stream) } {
                return Err("state load failed".to_string());
            }
            me.values = me.params.iter().map(|m| me.read_value(m.id).unwrap_or(m.default)).collect();
            Ok(())
        })
    }

    fn has_editor(&self) -> bool {
        self.gui_api.is_some()
    }

    fn show_editor(&mut self, _x: i32, _y: i32) -> Result<(), String> {
        let api = self.gui_api.ok_or("no floating editor for this platform")?;
        self.on_main(move |me| {
            let gui = unsafe { me.gui_ext.as_ref() }.ok_or("no gui extension")?;
            if !me.gui_created {
                let create = gui.create.ok_or("gui has no create")?;
                if !unsafe { create(me.plugin, api.as_ptr(), true) } {
                    return Err("failed to create editor".to_string());
                }
                if let Some(title) = gui.suggest_title {
                    let t = CString::new(format!("{} - AudioGridder", me.name)).unwrap_or_default();
                    unsafe { title(me.plugin, t.as_ptr()) };
                }
                me.gui_created = true;
            }
            match gui.show {
                Some(show) if unsafe { show(me.plugin) } => Ok(()),
                _ => Err("failed to show editor".to_string()),
            }
        })
    }

    fn hide_editor(&mut self) {
        if self.gui_created {
            self.on_main(|me| {
                if let Some(hide) = unsafe { me.gui_ext.as_ref() }.and_then(|g| g.hide) {
                    unsafe { hide(me.plugin) };
                }
            });
        }
    }

    fn set_callbacks(&mut self, cb: Arc<dyn HostCallbacks>) {
        *self.host.callbacks.lock() = Some(cb.clone());
        self.callbacks = Some(cb);
    }
}

impl Drop for ClapInstance {
    fn drop(&mut self) {
        self.on_main(|me| {
            if me.gui_created {
                if let Some(destroy) = unsafe { me.gui_ext.as_ref() }.and_then(|g| g.destroy) {
                    unsafe { destroy(me.plugin) };
                }
                me.gui_created = false;
            }
            me.deactivate();
            me.host.shutdown();
            let plugin = unsafe { &*me.plugin };
            if let Some(destroy) = plugin.destroy {
                unsafe { destroy(me.plugin) };
            }
        });
    }
}
