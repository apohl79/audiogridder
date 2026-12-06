//! A VST3 plugin instance.
//!
//! Threading follows the VST3 rules: everything except `process` runs on the
//! plugin main thread (through `main_thread::run`). The controller ↔
//! processor parameter traffic goes through [`Shared`] queues: edits made by
//! the controller (or its editor) are sent to the processor with the next
//! block, changes reported by the processor are forwarded to the controller
//! by a main thread timer.

#![allow(non_snake_case)]

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use ag_protocol::audio::{MidiEvent, PositionInfo};
use ag_protocol::types::ParameterInfo as AgParameterInfo;
use vst3::Steinberg::Vst::*;
use vst3::Steinberg::*;
use vst3::{ComPtr, ComWrapper};

use super::Vst3Module;
use super::host::{ComponentHandler, EventList, MemStream, ParamChanges, Shared, wstring};
use crate::main_thread;
use crate::processor::{HostCallbacks, PluginInstance, ProcessContext};

const STATE_MAGIC: &[u8; 4] = b"AGV3";

#[derive(Debug, Clone, Copy)]
struct Bus {
    channels: usize,
    main: bool,
    default_active: bool,
}

#[derive(Debug, Clone)]
struct ParamMeta {
    id: u32,
    name: String,
    units: String,
    steps: i32,
    default: f64,
    flags: i32,
    unit: i32,
}

impl ParamMeta {
    fn has(&self, f: u32) -> bool {
        self.flags as u32 & f != 0
    }
}

#[derive(Default)]
struct Scratch {
    zeros: Vec<f32>,
    /// output buses → channels → samples
    outs: Vec<Vec<Vec<f32>>>,
    in_ptrs: Vec<Vec<*mut f32>>,
    out_ptrs: Vec<Vec<*mut f32>>,
    in_bufs: Vec<AudioBusBuffers>,
    out_bufs: Vec<AudioBusBuffers>,
}

pub struct Vst3Instance {
    module: Arc<Vst3Module>,
    shared: Arc<Shared>,
    handler: ComWrapper<ComponentHandler>,
    component: Option<ComPtr<IComponent>>,
    processor: Option<ComPtr<IAudioProcessor>>,
    controller: Option<ComPtr<IEditController>>,
    separate_controller: bool,
    connection: Option<(ComPtr<IConnectionPoint>, ComPtr<IConnectionPoint>)>,
    name: String,
    in_buses: Vec<Bus>,
    out_buses: Vec<Bus>,
    main_in: Option<usize>,
    sc_in: Option<usize>,
    main_out: Option<usize>,
    event_in: bool,
    event_out: bool,
    /// visible parameters
    params: Vec<ParamMeta>,
    program_param: Option<ParamMeta>,
    program_names: Vec<String>,
    /// MIDI controller (0..=127, aftertouch, pitch bend) per channel → param id
    midi_map: Vec<Option<u32>>,
    active: bool,
    processing: bool,
    sample_rate: f64,
    max_block: usize,
    latency: u32,
    continuous_samples: i64,
    in_changes: ComWrapper<ParamChanges>,
    out_changes: ComWrapper<ParamChanges>,
    in_events: ComWrapper<EventList>,
    out_events: ComWrapper<EventList>,
    scratch: Scratch,
    context: Box<vst3::Steinberg::Vst::ProcessContext>,
    timer: Option<u64>,
    pub(super) editor: Option<super::editor::Editor>,
}

// COM pointers are only used on the plugin main thread (on_main) or by the
// audio thread in process(), as the VST3 threading model requires.
unsafe impl Send for Vst3Instance {}

struct SendPtr<T>(*mut T);
unsafe impl<T> Send for SendPtr<T> {}

pub(crate) struct SendCom<T: vst3::Interface>(pub ComPtr<T>);
unsafe impl<T: vst3::Interface> Send for SendCom<T> {}

fn arrangement(channels: usize) -> SpeakerArrangement {
    match channels {
        0 => SpeakerArr::kEmpty,
        1 => SpeakerArr::kMono,
        2 => SpeakerArr::kStereo,
        n => (1u64 << n.min(63)) - 1,
    }
}

const MIDI_MAP_PER_CHANNEL: usize = 130;

impl Vst3Instance {
    /// Instantiates class `cid` of `module`. `channels` is the channel count
    /// the client asked for; the main buses are set to it when the plugin
    /// accepts the arrangement. 0 keeps the plugin's default.
    pub fn create(module: Arc<Vst3Module>, cid: &TUID, channels: usize) -> Result<Self, String> {
        let shared = Arc::new(Shared::default());
        let handler = ComWrapper::new(ComponentHandler { shared: shared.clone() });
        let mut inst = Self {
            module,
            shared,
            handler,
            component: None,
            processor: None,
            controller: None,
            separate_controller: false,
            connection: None,
            name: String::new(),
            in_buses: vec![],
            out_buses: vec![],
            main_in: None,
            sc_in: None,
            main_out: None,
            event_in: false,
            event_out: false,
            params: vec![],
            program_param: None,
            program_names: vec![],
            midi_map: vec![None; 16 * MIDI_MAP_PER_CHANNEL],
            active: false,
            processing: false,
            sample_rate: 48000.0,
            max_block: 512,
            latency: 0,
            continuous_samples: 0,
            in_changes: ParamChanges::new(64),
            out_changes: ParamChanges::new(64),
            in_events: EventList::new(),
            out_events: EventList::new(),
            scratch: Scratch::default(),
            context: Box::new(unsafe { std::mem::zeroed() }),
            timer: None,
            editor: None,
        };
        let cid = *cid;
        inst.on_main(move |me| me.init(&cid, channels))?;
        let (shared, ctrl) = (inst.shared.clone(), inst.controller.clone().map(SendCom));
        inst.timer = Some(main_thread::add_timer(Duration::from_millis(30), move || {
            let changes = std::mem::take(&mut *shared.to_controller.lock());
            if changes.is_empty() {
                return;
            }
            let cb = shared.callbacks.lock().clone();
            for (id, v) in changes {
                if let Some(c) = &ctrl {
                    unsafe { c.0.setParamNormalized(id, v) };
                }
                if let (Some(cb), Some(i)) = (&cb, shared.idx(id)) {
                    cb.param_value_changed(i, v as f32);
                }
            }
        }));
        Ok(inst)
    }

    fn host_unknown(&self) -> *mut FUnknown {
        self.module.host().as_com_ref::<IHostApplication>().map(|r| r.as_ptr() as *mut FUnknown).unwrap_or(std::ptr::null_mut())
    }

    fn init(&mut self, cid: &TUID, channels: usize) -> Result<(), String> {
        let factory = self.module.factory();
        let mut obj = std::ptr::null_mut();
        let iid = <IComponent as vst3::Interface>::IID;
        let r = unsafe { factory.createInstance(cid.as_ptr(), iid.as_ptr() as FIDString, &mut obj) };
        let component = if r == kResultOk { unsafe { ComPtr::from_raw(obj as *mut IComponent) } } else { None };
        let component = component.ok_or("failed to create the component")?;
        if unsafe { component.initialize(self.host_unknown()) } != kResultOk {
            return Err("component initialize failed".into());
        }
        self.component = Some(component.clone());
        let processor = component.cast::<IAudioProcessor>().ok_or("component is not an audio processor")?;
        self.processor = Some(processor.clone());

        // controller: same object, or a separate class
        if let Some(c) = component.cast::<IEditController>() {
            self.controller = Some(c);
        } else {
            let mut ccid: TUID = [0; 16];
            if unsafe { component.getControllerClassId(&mut ccid) } == kResultOk && ccid != [0; 16] {
                let iid = <IEditController as vst3::Interface>::IID;
                let mut obj = std::ptr::null_mut();
                if unsafe { factory.createInstance(ccid.as_ptr(), iid.as_ptr() as FIDString, &mut obj) } == kResultOk {
                    if let Some(c) = unsafe { ComPtr::from_raw(obj as *mut IEditController) } {
                        if unsafe { c.initialize(self.host_unknown()) } == kResultOk {
                            self.controller = Some(c);
                            self.separate_controller = true;
                        } else {
                            log::warn!("controller initialize failed");
                        }
                    }
                }
            }
        }
        if self.separate_controller {
            let ctrl = self.controller.as_ref().unwrap();
            if let (Some(a), Some(b)) = (component.cast::<IConnectionPoint>(), ctrl.cast::<IConnectionPoint>()) {
                unsafe {
                    a.connect(b.as_ptr());
                    b.connect(a.as_ptr());
                }
                self.connection = Some((a, b));
            }
            // the controller starts with the component's state
            let s = MemStream::new(Vec::new());
            if let Some(sr) = s.as_com_ref::<IBStream>() {
                if unsafe { component.getState(sr.as_ptr()) } == kResultOk {
                    s.rewind();
                    unsafe { ctrl.setComponentState(sr.as_ptr()) };
                }
            }
        }
        if let (Some(ctrl), Some(h)) = (&self.controller, self.handler.as_com_ref::<IComponentHandler>()) {
            unsafe { ctrl.setComponentHandler(h.as_ptr()) };
        }

        self.read_buses();
        if channels > 0 {
            self.negotiate(channels);
        }
        self.activate_buses();
        self.read_params();
        self.read_midi_map();
        self.read_programs();
        self.name = self.module.classes().into_iter().find(|c| c.cid == *cid).map(|c| c.name).unwrap_or_default();
        *self.shared.name.lock() = self.name.clone();
        Ok(())
    }

    fn read_buses(&mut self) {
        let comp = self.component.as_ref().unwrap();
        let read = |dir: BusDirections| -> Vec<Bus> {
            let n = unsafe { comp.getBusCount(MediaTypes_::kAudio as MediaType, dir as BusDirection) };
            (0..n)
                .map(|i| {
                    let mut info: BusInfo = unsafe { std::mem::zeroed() };
                    unsafe { comp.getBusInfo(MediaTypes_::kAudio as MediaType, dir as BusDirection, i, &mut info) };
                    Bus {
                        channels: info.channelCount.max(0) as usize,
                        main: info.busType == BusTypes_::kMain as BusType,
                        default_active: info.flags & BusInfo_::BusFlags_::kDefaultActive as u32 != 0,
                    }
                })
                .collect()
        };
        self.in_buses = read(BusDirections_::kInput);
        self.out_buses = read(BusDirections_::kOutput);
        self.main_in = self.in_buses.iter().position(|b| b.main);
        self.sc_in = self.in_buses.iter().position(|b| !b.main);
        self.main_out = self.out_buses.iter().position(|b| b.main);
        let events = |dir: BusDirections| unsafe { comp.getBusCount(MediaTypes_::kEvent as MediaType, dir as BusDirection) } > 0;
        self.event_in = events(BusDirections_::kInput);
        self.event_out = events(BusDirections_::kOutput);
    }

    /// Asks the plugin to use `channels` on its main buses.
    fn negotiate(&mut self, channels: usize) {
        let proc = self.processor.as_ref().unwrap();
        let current = |dir: BusDirections, buses: &[Bus]| -> Vec<SpeakerArrangement> {
            (0..buses.len())
                .map(|i| {
                    let mut a: SpeakerArrangement = 0;
                    if unsafe { proc.getBusArrangement(dir as BusDirection, i as i32, &mut a) } != kResultOk {
                        a = arrangement(buses[i].channels);
                    }
                    a
                })
                .collect()
        };
        let mut ins = current(BusDirections_::kInput, &self.in_buses);
        let mut outs = current(BusDirections_::kOutput, &self.out_buses);
        if let Some(i) = self.main_in {
            ins[i] = arrangement(channels);
        }
        if let Some(o) = self.main_out {
            outs[o] = arrangement(channels);
        }
        let r = unsafe { proc.setBusArrangements(ins.as_mut_ptr(), ins.len() as i32, outs.as_mut_ptr(), outs.len() as i32) };
        if r == kResultTrue || r == kResultOk {
            self.read_buses();
        } else {
            log::debug!("{}: {channels} channel arrangement refused, keeping the default", self.name);
        }
    }

    fn activate_buses(&mut self) {
        let comp = self.component.as_ref().unwrap();
        for (i, b) in self.in_buses.iter().enumerate() {
            let on = b.main || Some(i) == self.sc_in || b.default_active;
            unsafe { comp.activateBus(MediaTypes_::kAudio as MediaType, BusDirections_::kInput as BusDirection, i as i32, on as TBool) };
        }
        for (i, b) in self.out_buses.iter().enumerate() {
            let on = b.main || b.default_active;
            unsafe { comp.activateBus(MediaTypes_::kAudio as MediaType, BusDirections_::kOutput as BusDirection, i as i32, on as TBool) };
        }
        if self.event_in {
            unsafe { comp.activateBus(MediaTypes_::kEvent as MediaType, BusDirections_::kInput as BusDirection, 0, 1) };
        }
        if self.event_out {
            unsafe { comp.activateBus(MediaTypes_::kEvent as MediaType, BusDirections_::kOutput as BusDirection, 0, 1) };
        }
    }

    fn read_params(&mut self) {
        self.params.clear();
        self.program_param = None;
        let Some(ctrl) = &self.controller else { return };
        let n = unsafe { ctrl.getParameterCount() };
        for i in 0..n {
            let mut info: vst3::Steinberg::Vst::ParameterInfo = unsafe { std::mem::zeroed() };
            if unsafe { ctrl.getParameterInfo(i, &mut info) } != kResultOk {
                continue;
            }
            let m = ParamMeta {
                id: info.id,
                name: wstring(&info.title),
                units: wstring(&info.units),
                steps: info.stepCount,
                default: info.defaultNormalizedValue,
                flags: info.flags,
                unit: info.unitId,
            };
            if m.has(ParameterInfo_::ParameterFlags_::kIsProgramChange as u32) && self.program_param.is_none() {
                self.program_param = Some(m.clone());
            }
            if !m.has(ParameterInfo_::ParameterFlags_::kIsHidden as u32) {
                self.params.push(m);
            }
        }
        *self.shared.index.write() = self.params.iter().enumerate().map(|(i, m)| (m.id, i)).collect();
    }

    fn read_midi_map(&mut self) {
        self.midi_map.iter_mut().for_each(|m| *m = None);
        let Some(mm) = self.controller.as_ref().and_then(|c| c.cast::<IMidiMapping>()) else { return };
        for ch in 0..16i16 {
            for cc in 0..MIDI_MAP_PER_CHANNEL as i16 {
                let mut id: ParamID = 0;
                if unsafe { mm.getMidiControllerAssignment(0, ch, cc, &mut id) } == kResultTrue {
                    self.midi_map[ch as usize * MIDI_MAP_PER_CHANNEL + cc as usize] = Some(id);
                }
            }
        }
    }

    fn read_programs(&mut self) {
        self.program_names.clear();
        let (Some(pp), Some(ui)) = (self.program_param.clone(), self.controller.as_ref().and_then(|c| c.cast::<IUnitInfo>())) else {
            return;
        };
        // the program list of the program change parameter's unit, or the first one
        let mut list = None;
        for i in 0..unsafe { ui.getUnitCount() } {
            let mut u: UnitInfo = unsafe { std::mem::zeroed() };
            if unsafe { ui.getUnitInfo(i, &mut u) } == kResultOk && u.id == pp.unit && u.programListId != kNoProgramListId {
                list = Some(u.programListId);
            }
        }
        let mut info: ProgramListInfo = unsafe { std::mem::zeroed() };
        let list = match list {
            Some(l) => {
                let mut found = None;
                for i in 0..unsafe { ui.getProgramListCount() } {
                    if unsafe { ui.getProgramListInfo(i, &mut info) } == kResultOk && info.id == l {
                        found = Some(info.programCount);
                        break;
                    }
                }
                found.map(|n| (l, n))
            }
            None if unsafe { ui.getProgramListCount() } > 0 && unsafe { ui.getProgramListInfo(0, &mut info) } == kResultOk => {
                Some((info.id, info.programCount))
            }
            None => None,
        };
        if let Some((id, count)) = list {
            for p in 0..count {
                let mut name: String128 = [0; 128];
                let n =
                    if unsafe { ui.getProgramName(id, p, &mut name) } == kResultOk { wstring(&name) } else { format!("Program {}", p + 1) };
                self.program_names.push(n);
            }
        }
    }

    fn read_latency(&mut self) -> u32 {
        self.latency = self.processor.as_ref().map(|p| unsafe { p.getLatencySamples() }).unwrap_or(0);
        self.latency
    }

    fn activate(&mut self) -> Result<(), String> {
        if self.active {
            self.deactivate();
        }
        let proc = self.processor.as_ref().unwrap();
        let mut setup = ProcessSetup {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            maxSamplesPerBlock: self.max_block as i32,
            sampleRate: self.sample_rate,
        };
        if unsafe { proc.setupProcessing(&mut setup) } != kResultOk {
            return Err("setupProcessing failed".into());
        }
        if unsafe { self.component.as_ref().unwrap().setActive(1) } != kResultOk {
            return Err("setActive failed".into());
        }
        self.active = true;
        unsafe { proc.setProcessing(1) };
        self.processing = true;
        self.read_latency();
        Ok(())
    }

    fn deactivate(&mut self) {
        if self.processing {
            unsafe { self.processor.as_ref().unwrap().setProcessing(0) };
            self.processing = false;
        }
        if self.active {
            unsafe { self.component.as_ref().unwrap().setActive(0) };
            self.active = false;
        }
    }

    /// Runs `f` on the plugin main thread with exclusive access to `self`.
    pub(super) fn on_main<R: Send + 'static>(&mut self, f: impl FnOnce(&mut Self) -> R + Send + 'static) -> R {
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

    pub(super) fn controller(&self) -> Option<&ComPtr<IEditController>> {
        self.controller.as_ref()
    }

    pub(super) fn name_str(&self) -> &str {
        &self.name
    }

    pub(super) fn shared_ref(&self) -> &Arc<Shared> {
        &self.shared
    }

    fn param_text(&self, id: u32, value: f64) -> Option<String> {
        let c = self.controller.as_ref()?;
        let mut s: String128 = [0; 128];
        (unsafe { c.getParamStringByValue(id, value, &mut s) } == kResultOk).then(|| wstring(&s))
    }

    /// Sends a normalized value to the controller and the processor.
    fn set_param_id(&mut self, id: u32, value: f64) {
        self.shared.to_processor.lock().push((id, value));
        if let Some(c) = self.controller.clone() {
            let c = SendCom(c);
            main_thread::post(move || {
                let c = c;
                unsafe { c.0.setParamNormalized(id, value) };
            });
        }
    }

    fn fill_context(&mut self, pos: &PositionInfo, n: usize) {
        use ProcessContext_::StatesAndFlags_ as F;
        let c = &mut *self.context;
        let mut state = F::kContTimeValid as u32;
        c.sampleRate = self.sample_rate;
        c.continousTimeSamples = self.continuous_samples;
        self.continuous_samples += n as i64;
        c.projectTimeSamples = pos.time_in_samples.unwrap_or(0);
        if pos.is_playing {
            state |= F::kPlaying as u32;
        }
        if pos.is_recording {
            state |= F::kRecording as u32;
        }
        if let Some(bpm) = pos.bpm {
            c.tempo = bpm;
            state |= F::kTempoValid as u32;
        }
        c.timeSigNumerator = pos.time_sig_numerator;
        c.timeSigDenominator = pos.time_sig_denominator;
        state |= F::kTimeSigValid as u32;
        if let Some(ppq) = pos.ppq_position {
            c.projectTimeMusic = ppq;
            state |= F::kProjectTimeMusicValid as u32;
        }
        if let Some(bar) = pos.ppq_position_of_last_bar_start {
            c.barPositionMusic = bar;
            state |= F::kBarPositionValid as u32;
        }
        if let (true, Some(s), Some(e)) = (pos.is_looping, pos.loop_start_ppq, pos.loop_end_ppq) {
            c.cycleStartMusic = s;
            c.cycleEndMusic = e;
            state |= F::kCycleValid as u32 | F::kCycleActive as u32;
        }
        c.state = state;
    }

    fn midi_param(&self, channel: u8, ctrl: usize) -> Option<u32> {
        self.midi_map.get((channel as usize & 15) * MIDI_MAP_PER_CHANNEL + ctrl).copied().flatten()
    }

    /// Converts incoming MIDI into VST3 events and mapped parameter changes.
    unsafe fn push_midi(&mut self, midi: &[MidiEvent], n: usize) {
        let events = unsafe { self.in_events.events() };
        for ev in midi {
            let Some(&status) = ev.data.first() else { continue };
            let t = (ev.sample.max(0) as usize).min(n.saturating_sub(1)) as i32;
            let ch = status & 0x0f;
            let d1 = ev.data.get(1).copied().unwrap_or(0);
            let d2 = ev.data.get(2).copied().unwrap_or(0);
            let mut e: Event = unsafe { std::mem::zeroed() };
            e.sampleOffset = t;
            match status & 0xf0 {
                0x90 if d2 > 0 => {
                    e.r#type = Event_::EventTypes_::kNoteOnEvent as u16;
                    e.__field0.noteOn = NoteOnEvent {
                        channel: ch as i16,
                        pitch: d1 as i16,
                        tuning: 0.0,
                        velocity: d2 as f32 / 127.0,
                        length: 0,
                        noteId: -1,
                    };
                    events.push(e);
                }
                0x80 | 0x90 => {
                    e.r#type = Event_::EventTypes_::kNoteOffEvent as u16;
                    e.__field0.noteOff =
                        NoteOffEvent { channel: ch as i16, pitch: d1 as i16, velocity: d2 as f32 / 127.0, noteId: -1, tuning: 0.0 };
                    events.push(e);
                }
                0xa0 => {
                    e.r#type = Event_::EventTypes_::kPolyPressureEvent as u16;
                    e.__field0.polyPressure =
                        PolyPressureEvent { channel: ch as i16, pitch: d1 as i16, pressure: d2 as f32 / 127.0, noteId: -1 };
                    events.push(e);
                }
                0xb0 => {
                    if let Some(id) = self.midi_param(ch, d1 as usize & 127) {
                        unsafe { self.in_changes.add(id, t, d2 as f64 / 127.0) };
                    }
                }
                0xd0 => {
                    if let Some(id) = self.midi_param(ch, ControllerNumbers_::kAfterTouch as usize) {
                        unsafe { self.in_changes.add(id, t, d1 as f64 / 127.0) };
                    }
                }
                0xe0 => {
                    if let Some(id) = self.midi_param(ch, ControllerNumbers_::kPitchBend as usize) {
                        let v = (d1 as u32 | (d2 as u32) << 7) as f64 / 16383.0;
                        unsafe { self.in_changes.add(id, t, v) };
                    }
                }
                _ => {}
            }
        }
        events.sort_by_key(|e| e.sampleOffset);
    }

    fn process_impl(&mut self, ctx: ProcessContext<f32>) {
        if !self.active {
            return;
        }
        let n = ctx.buffer.num_samples();
        if n == 0 {
            return;
        }
        if n > self.max_block {
            log::warn!("{}: block of {n} samples exceeds the prepared {}", self.name, self.max_block);
            return;
        }
        unsafe {
            self.in_changes.clear();
            self.out_changes.clear();
            self.in_events.events().clear();
            self.out_events.events().clear();
        }
        if let Some(mut q) = self.shared.to_processor.try_lock() {
            for (id, v) in q.drain(..) {
                unsafe { self.in_changes.add(id, 0, v) };
            }
        }
        unsafe { self.push_midi(ctx.midi_in, n) };
        self.fill_context(ctx.pos, n);

        // buffers: inputs read the chain buffer, outputs go to scratch
        let buf_ch = ctx.buffer.num_channels();
        let (main_in, sc_in, main_out) = (self.main_in, self.sc_in, self.main_out);
        let s = &mut self.scratch;
        if s.zeros.len() < n {
            s.zeros.resize(n, 0.0);
        }
        s.zeros[..n].fill(0.0);
        let zeros = s.zeros.as_mut_ptr();
        s.in_ptrs.resize_with(self.in_buses.len(), Vec::new);
        for (bi, b) in self.in_buses.iter().enumerate() {
            let ptrs = &mut s.in_ptrs[bi];
            ptrs.clear();
            for ch in 0..b.channels {
                let src = if Some(bi) == main_in && ch < ctx.main_in && ch < buf_ch {
                    Some(ch)
                } else if Some(bi) == sc_in && ch < ctx.sidechain && ctx.main_in + ch < buf_ch {
                    Some(ctx.main_in + ch)
                } else {
                    None
                };
                ptrs.push(src.map(|c| ctx.buffer.channel_mut(c).as_mut_ptr()).unwrap_or(zeros));
            }
        }
        s.outs.resize_with(self.out_buses.len(), Vec::new);
        s.out_ptrs.resize_with(self.out_buses.len(), Vec::new);
        for (bi, b) in self.out_buses.iter().enumerate() {
            let o = &mut s.outs[bi];
            o.resize_with(b.channels, Vec::new);
            let ptrs = &mut s.out_ptrs[bi];
            ptrs.clear();
            for ch in o.iter_mut() {
                if ch.len() < n {
                    ch.resize(n, 0.0);
                }
                ch[..n].fill(0.0);
                ptrs.push(ch.as_mut_ptr());
            }
        }
        let mk = |ptrs: &mut Vec<*mut f32>| {
            let mut b: AudioBusBuffers = unsafe { std::mem::zeroed() };
            b.numChannels = ptrs.len() as i32;
            b.__field0.channelBuffers32 = ptrs.as_mut_ptr();
            b
        };
        s.in_bufs.clear();
        for p in s.in_ptrs.iter_mut() {
            s.in_bufs.push(mk(p));
        }
        s.out_bufs.clear();
        for p in s.out_ptrs.iter_mut() {
            s.out_bufs.push(mk(p));
        }

        let mut data = ProcessData {
            processMode: ProcessModes_::kRealtime as i32,
            symbolicSampleSize: SymbolicSampleSizes_::kSample32 as i32,
            numSamples: n as i32,
            numInputs: s.in_bufs.len() as i32,
            numOutputs: s.out_bufs.len() as i32,
            inputs: if s.in_bufs.is_empty() { std::ptr::null_mut() } else { s.in_bufs.as_mut_ptr() },
            outputs: if s.out_bufs.is_empty() { std::ptr::null_mut() } else { s.out_bufs.as_mut_ptr() },
            inputParameterChanges: self.in_changes.as_com_ref::<IParameterChanges>().map(|r| r.as_ptr()).unwrap_or(std::ptr::null_mut()),
            outputParameterChanges: self.out_changes.as_com_ref::<IParameterChanges>().map(|r| r.as_ptr()).unwrap_or(std::ptr::null_mut()),
            inputEvents: if self.event_in {
                self.in_events.as_com_ref::<IEventList>().map(|r| r.as_ptr()).unwrap_or(std::ptr::null_mut())
            } else {
                std::ptr::null_mut()
            },
            outputEvents: if self.event_out {
                self.out_events.as_com_ref::<IEventList>().map(|r| r.as_ptr()).unwrap_or(std::ptr::null_mut())
            } else {
                std::ptr::null_mut()
            },
            processContext: &mut *self.context,
        };
        let r = unsafe { self.processor.as_ref().unwrap().process(&mut data) };
        if r != kResultOk && r != kResultTrue {
            log::debug!("{}: process returned {r}", self.name);
        }

        // results
        let out_ch = main_out.map(|o| self.out_buses[o].channels).unwrap_or(0);
        for ch in 0..ctx.main_out.min(buf_ch) {
            let dst = ctx.buffer.channel_mut(ch);
            match main_out {
                Some(o) if ch < out_ch => dst[..n].copy_from_slice(&self.scratch.outs[o][ch][..n]),
                _ => dst[..n].fill(0.0),
            }
        }
        if self.event_out {
            for e in unsafe { self.out_events.events() }.iter() {
                let t = e.r#type as u32;
                let data = unsafe {
                    if t == Event_::EventTypes_::kNoteOnEvent as u32 {
                        let x = e.__field0.noteOn;
                        Some(vec![0x90 | (x.channel as u8 & 15), x.pitch as u8 & 127, ((x.velocity * 127.0).round() as u8).clamp(1, 127)])
                    } else if t == Event_::EventTypes_::kNoteOffEvent as u32 {
                        let x = e.__field0.noteOff;
                        Some(vec![0x80 | (x.channel as u8 & 15), x.pitch as u8 & 127, (x.velocity * 127.0).round() as u8 & 127])
                    } else if t == Event_::EventTypes_::kPolyPressureEvent as u32 {
                        let x = e.__field0.polyPressure;
                        Some(vec![0xa0 | (x.channel as u8 & 15), x.pitch as u8 & 127, (x.pressure * 127.0).round() as u8 & 127])
                    } else if t == Event_::EventTypes_::kLegacyMIDICCOutEvent as u32 {
                        let x = e.__field0.midiCCOut;
                        let ch = x.channel as u8 & 15;
                        match x.controlNumber as usize {
                            c if c < 128 => Some(vec![0xb0 | ch, c as u8, x.value as u8 & 127]),
                            c if c == ControllerNumbers_::kAfterTouch as usize => Some(vec![0xd0 | ch, x.value as u8 & 127]),
                            c if c == ControllerNumbers_::kPitchBend as usize => {
                                Some(vec![0xe0 | ch, x.value as u8 & 127, x.value2 as u8 & 127])
                            }
                            _ => None,
                        }
                    } else {
                        None
                    }
                };
                if let Some(data) = data {
                    ctx.midi_out.push(MidiEvent { sample: e.sampleOffset, data });
                }
            }
        }
        if let Some(mut q) = self.shared.to_controller.try_lock() {
            q.extend(unsafe { self.out_changes.last_values() });
        }
    }
}

impl PluginInstance for Vst3Instance {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn num_inputs(&self) -> usize {
        self.main_in.map(|i| self.in_buses[i].channels).unwrap_or(0)
    }

    fn num_outputs(&self) -> usize {
        self.main_out.map(|i| self.out_buses[i].channels).unwrap_or(0)
    }

    fn num_sidechain(&self) -> usize {
        self.sc_in.map(|i| self.in_buses[i].channels).unwrap_or(0)
    }

    fn accepts_midi(&self) -> bool {
        self.event_in
    }

    fn latency_samples(&self) -> u32 {
        if self.shared.latency_changed.swap(false, Ordering::AcqRel) {
            let p = SendPtr(self as *const Self as *mut Self);
            return main_thread::run(move || {
                let p = p;
                unsafe { (*p.0).read_latency() }
            });
        }
        self.latency
    }

    fn tail_seconds(&self) -> f64 {
        let tail = self.on_main_ref(|me| me.processor.as_ref().map(|p| unsafe { p.getTailSamples() }).unwrap_or(0));
        if tail == u32::MAX { f64::INFINITY } else { tail as f64 / self.sample_rate }
    }

    fn prepare(&mut self, sample_rate: f64, max_block: usize) -> Result<(), String> {
        self.sample_rate = sample_rate;
        self.max_block = max_block.max(1);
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

    fn parameters(&mut self) -> Vec<AgParameterInfo> {
        if self.shared.params_changed.swap(false, Ordering::AcqRel) {
            self.on_main(|me| me.read_params());
        }
        self.on_main_ref(|me| {
            let Some(c) = &me.controller else { return vec![] };
            me.params
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let value = unsafe { c.getParamNormalized(m.id) };
                    let stepped = m.steps > 0;
                    let all_values = if stepped && m.steps < 64 {
                        (0..=m.steps).map(|s| me.param_text(m.id, s as f64 / m.steps as f64).unwrap_or_else(|| s.to_string())).collect()
                    } else {
                        vec![]
                    };
                    let text = me.param_text(m.id, value).unwrap_or_default();
                    AgParameterInfo {
                        idx: i as i32,
                        name: m.name.clone(),
                        label: if m.units.is_empty() { text } else { format!("{text} {}", m.units) },
                        default_value: m.default as f32,
                        current_value: value as f32,
                        num_steps: if stepped { m.steps + 1 } else { 0 },
                        is_discrete: stepped,
                        is_boolean: m.steps == 1,
                        is_automatable: m.has(ParameterInfo_::ParameterFlags_::kCanAutomate as u32)
                            && !m.has(ParameterInfo_::ParameterFlags_::kIsReadOnly as u32),
                        category: String::new(),
                        all_values,
                    }
                })
                .collect()
        })
    }

    fn get_param(&self, idx: usize) -> f32 {
        let Some(m) = self.params.get(idx) else { return 0.0 };
        let id = m.id;
        if let Some((_, v)) = self.shared.to_processor.lock().iter().rev().find(|(i, _)| *i == id) {
            return *v as f32;
        }
        self.on_main_ref(move |me| me.controller.as_ref().map(|c| unsafe { c.getParamNormalized(id) }).unwrap_or(0.0)) as f32
    }

    fn set_param(&mut self, idx: usize, value: f32) {
        if let Some(id) = self.params.get(idx).map(|m| m.id) {
            self.set_param_id(id, value.clamp(0.0, 1.0) as f64);
        }
    }

    fn programs(&self) -> Vec<String> {
        self.program_names.clone()
    }

    fn set_program(&mut self, idx: usize) {
        let Some(pp) = self.program_param.clone() else { return };
        let v = if pp.steps > 0 { (idx as f64 / pp.steps as f64).clamp(0.0, 1.0) } else { 0.0 };
        self.set_param_id(pp.id, v);
    }

    fn get_state(&mut self) -> Vec<u8> {
        self.on_main(|me| {
            let get = |f: &dyn Fn(*mut IBStream) -> tresult| -> Vec<u8> {
                let s = MemStream::new(Vec::new());
                match s.as_com_ref::<IBStream>() {
                    Some(r) if f(r.as_ptr()) == kResultOk => s.take(),
                    _ => Vec::new(),
                }
            };
            let comp = me.component.clone().unwrap();
            let c = get(&|s| unsafe { comp.getState(s) });
            let k = match &me.controller {
                Some(ctrl) => get(&|s| unsafe { ctrl.getState(s) }),
                None => Vec::new(),
            };
            let mut out = Vec::with_capacity(12 + c.len() + k.len());
            out.extend_from_slice(STATE_MAGIC);
            out.extend_from_slice(&(c.len() as u32).to_le_bytes());
            out.extend_from_slice(&c);
            out.extend_from_slice(&(k.len() as u32).to_le_bytes());
            out.extend_from_slice(&k);
            out
        })
    }

    fn set_state(&mut self, data: &[u8]) -> Result<(), String> {
        let (comp_state, ctrl_state) = split_state(data)?;
        self.on_main(move |me| {
            let comp = me.component.clone().unwrap();
            let s = MemStream::new(comp_state);
            let r = s.as_com_ref::<IBStream>().ok_or("stream")?;
            if unsafe { comp.setState(r.as_ptr()) } != kResultOk {
                return Err("the plugin refused the state".to_string());
            }
            if let Some(ctrl) = &me.controller {
                s.rewind();
                unsafe { ctrl.setComponentState(r.as_ptr()) };
                if !ctrl_state.is_empty() {
                    let s2 = MemStream::new(ctrl_state);
                    if let Some(r2) = s2.as_com_ref::<IBStream>() {
                        unsafe { ctrl.setState(r2.as_ptr()) };
                    }
                }
            }
            Ok(())
        })
    }

    fn has_editor(&self) -> bool {
        super::editor::supported() && self.controller.is_some()
    }

    fn show_editor(&mut self, x: i32, y: i32) -> Result<(), String> {
        self.on_main(move |me| super::editor::show(me, x, y))
    }

    fn hide_editor(&mut self) {
        if self.editor.is_some() {
            self.on_main(|me| me.editor = None);
        }
    }

    fn set_callbacks(&mut self, cb: Arc<dyn HostCallbacks>) {
        *self.shared.callbacks.lock() = Some(cb);
    }
}

fn split_state(data: &[u8]) -> Result<(Vec<u8>, Vec<u8>), String> {
    if data.len() < 4 || &data[..4] != STATE_MAGIC {
        // raw component state
        return Ok((data.to_vec(), Vec::new()));
    }
    let rd = |pos: usize| -> Result<(Vec<u8>, usize), String> {
        let len = data.get(pos..pos + 4).ok_or("truncated state")?;
        let len = u32::from_le_bytes(len.try_into().unwrap()) as usize;
        let body = data.get(pos + 4..pos + 4 + len).ok_or("truncated state")?;
        Ok((body.to_vec(), pos + 4 + len))
    };
    let (c, next) = rd(4)?;
    let (k, _) = rd(next)?;
    Ok((c, k))
}

impl Drop for Vst3Instance {
    fn drop(&mut self) {
        if let Some(t) = self.timer.take() {
            main_thread::remove_timer(t);
        }
        self.on_main(|me| {
            me.editor = None;
            me.deactivate();
            if let Some((a, b)) = me.connection.take() {
                unsafe {
                    a.disconnect(b.as_ptr());
                    b.disconnect(a.as_ptr());
                }
            }
            if let Some(c) = me.controller.take() {
                unsafe { c.setComponentHandler(std::ptr::null_mut()) };
                if me.separate_controller {
                    unsafe { c.terminate() };
                }
            }
            me.processor = None;
            if let Some(c) = me.component.take() {
                unsafe { c.terminate() };
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_blob_roundtrip() {
        let mut blob = STATE_MAGIC.to_vec();
        blob.extend_from_slice(&3u32.to_le_bytes());
        blob.extend_from_slice(b"abc");
        blob.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(split_state(&blob).unwrap(), (b"abc".to_vec(), vec![]));
        assert_eq!(split_state(b"raw").unwrap(), (b"raw".to_vec(), vec![]));
        assert!(split_state(&blob[..8]).is_err());
    }

    #[test]
    fn arrangements() {
        assert_eq!(arrangement(1), SpeakerArr::kMono);
        assert_eq!(arrangement(2), SpeakerArr::kStereo);
        assert_eq!(arrangement(4), 0b1111);
    }
}
