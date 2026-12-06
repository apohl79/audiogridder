//! `AG Test Gain VST3`: a stereo gain with a separate edit controller.
//!
//! * parameter 0 "Gain": normalized `v`, gain = `2 v` (default 0.5 = unity)
//! * reports 32 samples of latency
//! * component state = the gain value (f64 little endian)
//! * echoes incoming note on/off events to its event output, transposed by
//!   one octave
//! * processes 32 and 64 bit samples

#![allow(non_snake_case, non_upper_case_globals, clippy::unnecessary_cast)]

use std::cell::Cell;
use std::ffi::{CString, c_char, c_void};
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicU64, Ordering};

use vst3::Steinberg::Vst::*;
use vst3::Steinberg::*;
use vst3::{Class, ComRef, ComWrapper, uid};

pub const NAME: &str = "AG Test Gain VST3";
const LATENCY: u32 = 32;

fn copy_cstring(src: &str, dst: &mut [c_char]) {
    let c = CString::new(src).unwrap_or_default();
    for (s, d) in c.as_bytes_with_nul().iter().zip(dst.iter_mut()) {
        *d = *s as c_char;
    }
    let len = dst.len();
    if c.as_bytes_with_nul().len() > len {
        dst[len - 1] = 0;
    }
}

fn copy_wstring(src: &str, dst: &mut [TChar]) {
    let mut n = 0;
    for (s, d) in src.encode_utf16().zip(dst.iter_mut()) {
        *d = s as TChar;
        n += 1;
    }
    let n = n.min(dst.len() - 1);
    dst[n] = 0;
}

unsafe fn read_f64(stream: *mut IBStream) -> Option<f64> {
    let s = unsafe { ComRef::from_raw(stream) }?;
    let mut b = [0u8; 8];
    let mut read = 0;
    let r = unsafe { s.read(b.as_mut_ptr() as *mut c_void, 8, &mut read) };
    (r == kResultOk && read == 8).then(|| f64::from_le_bytes(b))
}

struct Processor {
    gain: AtomicU64,
}

impl Class for Processor {
    type Interfaces = (IComponent, IAudioProcessor);
}

impl Processor {
    const CID: TUID = uid(0x41470001, 0x56535433, 0x9a1e4c55, 0x11220001);

    fn gain(&self) -> f64 {
        f64::from_bits(self.gain.load(Ordering::Relaxed))
    }
}

impl IPluginBaseTrait for Processor {
    unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
        kResultOk
    }

    unsafe fn terminate(&self) -> tresult {
        kResultOk
    }
}

impl IComponentTrait for Processor {
    unsafe fn getControllerClassId(&self, class_id: *mut TUID) -> tresult {
        unsafe { *class_id = Controller::CID };
        kResultOk
    }

    unsafe fn setIoMode(&self, _mode: IoMode) -> tresult {
        kResultOk
    }

    unsafe fn getBusCount(&self, _media_type: MediaType, _dir: BusDirection) -> i32 {
        1
    }

    unsafe fn getBusInfo(&self, media_type: MediaType, dir: BusDirection, index: i32, bus: *mut BusInfo) -> tresult {
        if index != 0 {
            return kInvalidArgument;
        }
        let bus = unsafe { &mut *bus };
        bus.mediaType = media_type;
        bus.direction = dir;
        bus.busType = BusTypes_::kMain as BusType;
        bus.flags = BusInfo_::BusFlags_::kDefaultActive as u32;
        if media_type == MediaTypes_::kAudio as MediaType {
            bus.channelCount = 2;
            copy_wstring(if dir == BusDirections_::kInput as BusDirection { "Input" } else { "Output" }, &mut bus.name);
        } else {
            bus.channelCount = 16;
            copy_wstring("MIDI", &mut bus.name);
        }
        kResultOk
    }

    unsafe fn getRoutingInfo(&self, _in_info: *mut RoutingInfo, _out_info: *mut RoutingInfo) -> tresult {
        kNotImplemented
    }

    unsafe fn activateBus(&self, _media_type: MediaType, _dir: BusDirection, _index: i32, _state: TBool) -> tresult {
        kResultOk
    }

    unsafe fn setActive(&self, _state: TBool) -> tresult {
        kResultOk
    }

    unsafe fn setState(&self, state: *mut IBStream) -> tresult {
        match unsafe { read_f64(state) } {
            Some(g) => {
                self.gain.store(g.to_bits(), Ordering::Relaxed);
                kResultOk
            }
            None => kResultFalse,
        }
    }

    unsafe fn getState(&self, state: *mut IBStream) -> tresult {
        let Some(s) = (unsafe { ComRef::from_raw(state) }) else { return kInvalidArgument };
        let b = self.gain().to_le_bytes();
        let mut written = 0;
        unsafe { s.write(b.as_ptr() as *mut c_void, 8, &mut written) }
    }
}

impl IAudioProcessorTrait for Processor {
    unsafe fn setBusArrangements(
        &self,
        inputs: *mut SpeakerArrangement,
        num_ins: i32,
        outputs: *mut SpeakerArrangement,
        num_outs: i32,
    ) -> tresult {
        let ok = num_ins == 1 && num_outs == 1 && unsafe { *inputs == SpeakerArr::kStereo && *outputs == SpeakerArr::kStereo };
        if ok { kResultTrue } else { kResultFalse }
    }

    unsafe fn getBusArrangement(&self, _dir: BusDirection, index: i32, arr: *mut SpeakerArrangement) -> tresult {
        if index != 0 {
            return kInvalidArgument;
        }
        unsafe { *arr = SpeakerArr::kStereo };
        kResultOk
    }

    unsafe fn canProcessSampleSize(&self, _size: i32) -> tresult {
        kResultTrue
    }

    unsafe fn getLatencySamples(&self) -> u32 {
        LATENCY
    }

    unsafe fn setupProcessing(&self, _setup: *mut ProcessSetup) -> tresult {
        kResultOk
    }

    unsafe fn setProcessing(&self, _state: TBool) -> tresult {
        kResultOk
    }

    unsafe fn process(&self, data: *mut ProcessData) -> tresult {
        let d = unsafe { &*data };
        if let Some(changes) = unsafe { ComRef::from_raw(d.inputParameterChanges) } {
            for i in 0..unsafe { changes.getParameterCount() } {
                let Some(q) = (unsafe { ComRef::from_raw(changes.getParameterData(i)) }) else { continue };
                let n = unsafe { q.getPointCount() };
                let (mut offset, mut value) = (0, 0.0);
                if unsafe { q.getParameterId() } == 0 && n > 0 && unsafe { q.getPoint(n - 1, &mut offset, &mut value) } == kResultOk {
                    self.gain.store((value * 2.0).to_bits(), Ordering::Relaxed);
                }
            }
        }
        if let (Some(input), Some(output)) = unsafe { (ComRef::from_raw(d.inputEvents), ComRef::from_raw(d.outputEvents)) } {
            for i in 0..unsafe { input.getEventCount() } {
                let mut e: Event = unsafe { std::mem::zeroed() };
                if unsafe { input.getEvent(i, &mut e) } != kResultOk {
                    continue;
                }
                let t = e.r#type as u32;
                if t == Event_::EventTypes_::kNoteOnEvent as u32 {
                    unsafe { e.__field0.noteOn.pitch += 12 };
                } else if t == Event_::EventTypes_::kNoteOffEvent as u32 {
                    unsafe { e.__field0.noteOff.pitch += 12 };
                } else {
                    continue;
                }
                unsafe { output.addEvent(&mut e) };
            }
        }
        if d.numInputs < 1 || d.numOutputs < 1 || d.numSamples <= 0 {
            return kResultOk;
        }
        let n = d.numSamples as usize;
        let gain = self.gain();
        let (ins, outs) = unsafe { (&*d.inputs, &*d.outputs) };
        let channels = ins.numChannels.min(outs.numChannels) as usize;
        unsafe {
            if d.symbolicSampleSize == SymbolicSampleSizes_::kSample64 as i32 {
                let (i, o) = (
                    slice::from_raw_parts(ins.__field0.channelBuffers64, channels),
                    slice::from_raw_parts(outs.__field0.channelBuffers64, channels),
                );
                for ch in 0..channels {
                    let (src, dst) = (slice::from_raw_parts(i[ch], n), slice::from_raw_parts_mut(o[ch], n));
                    for s in 0..n {
                        dst[s] = src[s] * gain;
                    }
                }
            } else {
                let (i, o) = (
                    slice::from_raw_parts(ins.__field0.channelBuffers32, channels),
                    slice::from_raw_parts(outs.__field0.channelBuffers32, channels),
                );
                for ch in 0..channels {
                    let (src, dst) = (slice::from_raw_parts(i[ch], n), slice::from_raw_parts_mut(o[ch], n));
                    for s in 0..n {
                        dst[s] = src[s] * gain as f32;
                    }
                }
            }
        }
        kResultOk
    }

    unsafe fn getTailSamples(&self) -> u32 {
        0
    }
}

struct Controller {
    /// normalized
    gain: Cell<f64>,
}

impl Class for Controller {
    type Interfaces = (IEditController,);
}

impl Controller {
    const CID: TUID = uid(0x41470001, 0x56535433, 0x9a1e4c55, 0x11220002);
}

impl IPluginBaseTrait for Controller {
    unsafe fn initialize(&self, _context: *mut FUnknown) -> tresult {
        kResultOk
    }

    unsafe fn terminate(&self) -> tresult {
        kResultOk
    }
}

impl IEditControllerTrait for Controller {
    unsafe fn setComponentState(&self, state: *mut IBStream) -> tresult {
        match unsafe { read_f64(state) } {
            Some(g) => {
                self.gain.set(g / 2.0);
                kResultOk
            }
            None => kResultFalse,
        }
    }

    unsafe fn setState(&self, _state: *mut IBStream) -> tresult {
        kResultOk
    }

    unsafe fn getState(&self, _state: *mut IBStream) -> tresult {
        kResultOk
    }

    unsafe fn getParameterCount(&self) -> i32 {
        1
    }

    unsafe fn getParameterInfo(&self, index: i32, info: *mut ParameterInfo) -> tresult {
        if index != 0 {
            return kInvalidArgument;
        }
        let info = unsafe { &mut *info };
        info.id = 0;
        copy_wstring("Gain", &mut info.title);
        copy_wstring("Gain", &mut info.shortTitle);
        copy_wstring("x", &mut info.units);
        info.stepCount = 0;
        info.defaultNormalizedValue = 0.5;
        info.unitId = 0;
        info.flags = ParameterInfo_::ParameterFlags_::kCanAutomate as i32;
        kResultOk
    }

    unsafe fn getParamStringByValue(&self, id: u32, value: f64, string: *mut String128) -> tresult {
        if id != 0 {
            return kInvalidArgument;
        }
        copy_wstring(&format!("{:.2}", value * 2.0), unsafe { &mut *string });
        kResultOk
    }

    unsafe fn getParamValueByString(&self, _id: u32, _string: *mut TChar, _value: *mut f64) -> tresult {
        kNotImplemented
    }

    unsafe fn normalizedParamToPlain(&self, _id: u32, value: f64) -> f64 {
        value * 2.0
    }

    unsafe fn plainParamToNormalized(&self, _id: u32, plain: f64) -> f64 {
        plain / 2.0
    }

    unsafe fn getParamNormalized(&self, id: u32) -> f64 {
        if id == 0 { self.gain.get() } else { 0.0 }
    }

    unsafe fn setParamNormalized(&self, id: u32, value: f64) -> tresult {
        if id != 0 {
            return kInvalidArgument;
        }
        self.gain.set(value);
        kResultOk
    }

    unsafe fn setComponentHandler(&self, _handler: *mut IComponentHandler) -> tresult {
        kResultOk
    }

    unsafe fn createView(&self, _name: *const c_char) -> *mut IPlugView {
        ptr::null_mut()
    }
}

struct Factory;

impl Class for Factory {
    type Interfaces = (IPluginFactory2,);
}

impl Factory {
    fn info2(index: i32) -> Option<PClassInfo2> {
        let mut info: PClassInfo2 = unsafe { std::mem::zeroed() };
        let (cid, category) = match index {
            0 => (Processor::CID, "Audio Module Class"),
            1 => (Controller::CID, "Component Controller Class"),
            _ => return None,
        };
        info.cid = cid;
        info.cardinality = PClassInfo_::ClassCardinality_::kManyInstances as int32;
        copy_cstring(category, &mut info.category);
        copy_cstring(NAME, &mut info.name);
        copy_cstring("Fx|Tools", &mut info.subCategories);
        copy_cstring("AudioGridder", &mut info.vendor);
        copy_cstring("1.0.0", &mut info.version);
        copy_cstring("VST 3.7", &mut info.sdkVersion);
        Some(info)
    }
}

impl IPluginFactoryTrait for Factory {
    unsafe fn getFactoryInfo(&self, info: *mut PFactoryInfo) -> tresult {
        let info = unsafe { &mut *info };
        copy_cstring("AudioGridder", &mut info.vendor);
        copy_cstring("", &mut info.url);
        copy_cstring("", &mut info.email);
        info.flags = PFactoryInfo_::FactoryFlags_::kUnicode as int32;
        kResultOk
    }

    unsafe fn countClasses(&self) -> i32 {
        2
    }

    unsafe fn getClassInfo(&self, index: i32, info: *mut PClassInfo) -> tresult {
        let Some(i2) = Self::info2(index) else { return kInvalidArgument };
        let info = unsafe { &mut *info };
        info.cid = i2.cid;
        info.cardinality = i2.cardinality;
        info.category = i2.category;
        info.name = i2.name;
        kResultOk
    }

    unsafe fn createInstance(&self, cid: FIDString, iid: FIDString, obj: *mut *mut c_void) -> tresult {
        let instance = match unsafe { *(cid as *const TUID) } {
            Processor::CID => ComWrapper::new(Processor { gain: AtomicU64::new(1.0f64.to_bits()) }).to_com_ptr::<FUnknown>(),
            Controller::CID => ComWrapper::new(Controller { gain: Cell::new(0.5) }).to_com_ptr::<FUnknown>(),
            _ => None,
        };
        match instance {
            Some(i) => {
                let p = i.as_ptr();
                unsafe { ((*(*p).vtbl).queryInterface)(p, iid as *mut TUID, obj) }
            }
            None => kInvalidArgument,
        }
    }
}

impl IPluginFactory2Trait for Factory {
    unsafe fn getClassInfo2(&self, index: i32, info: *mut PClassInfo2) -> tresult {
        match Self::info2(index) {
            Some(i) => {
                unsafe { *info = i };
                kResultOk
            }
            None => kInvalidArgument,
        }
    }
}

#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn InitDll() -> bool {
    true
}

#[cfg(target_os = "windows")]
#[unsafe(no_mangle)]
extern "system" fn ExitDll() -> bool {
    true
}

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
extern "system" fn bundleEntry(_bundle_ref: *mut c_void) -> bool {
    true
}

#[cfg(target_os = "macos")]
#[unsafe(no_mangle)]
extern "system" fn bundleExit() -> bool {
    true
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "system" fn ModuleEntry(_library_handle: *mut c_void) -> bool {
    true
}

#[cfg(target_os = "linux")]
#[unsafe(no_mangle)]
extern "system" fn ModuleExit() -> bool {
    true
}

#[unsafe(no_mangle)]
extern "system" fn GetPluginFactory() -> *mut IPluginFactory {
    ComWrapper::new(Factory).to_com_ptr::<IPluginFactory2>().map(|p| p.into_raw() as *mut IPluginFactory).unwrap_or(ptr::null_mut())
}
