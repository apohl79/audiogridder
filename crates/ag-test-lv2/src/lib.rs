//! `AG Test Gain LV2` (`urn:audiogridder:test-gain`), see `bundle/plugin.ttl`.
//!
//! * `gain` (0..2) multiplies the audio, `mode` 1 inverts it, 2 mutes it
//! * reports 16 samples of latency on its latency port
//! * echoes MIDI note on/off one octave up on `midi_out`
//! * counts note ons (state property `urn:audiogridder:test-gain#notes`);
//!   every note on also goes through the worker, which counts them in
//!   `#worked` when its response comes back

#![allow(non_camel_case_types, clippy::missing_safety_doc)]

use std::ffi::{CStr, c_char, c_void};
use std::ptr;

const URI: &CStr = c"urn:audiogridder:test-gain";
const LATENCY: f32 = 16.0;

#[repr(C)]
pub struct LV2_Feature {
    uri: *const c_char,
    data: *mut c_void,
}

#[repr(C)]
pub struct LV2_Descriptor {
    uri: *const c_char,
    instantiate: unsafe extern "C" fn(*const LV2_Descriptor, f64, *const c_char, *const *const LV2_Feature) -> *mut c_void,
    connect_port: unsafe extern "C" fn(*mut c_void, u32, *mut c_void),
    activate: Option<unsafe extern "C" fn(*mut c_void)>,
    run: unsafe extern "C" fn(*mut c_void, u32),
    deactivate: Option<unsafe extern "C" fn(*mut c_void)>,
    cleanup: unsafe extern "C" fn(*mut c_void),
    extension_data: unsafe extern "C" fn(*const c_char) -> *const c_void,
}
unsafe impl Sync for LV2_Descriptor {}

#[repr(C)]
struct UridMap {
    handle: *mut c_void,
    map: unsafe extern "C" fn(*mut c_void, *const c_char) -> u32,
}

#[repr(C)]
struct Schedule {
    handle: *mut c_void,
    schedule_work: unsafe extern "C" fn(*mut c_void, u32, *const c_void) -> u32,
}

type Respond = unsafe extern "C" fn(*mut c_void, u32, *const c_void) -> u32;

#[repr(C)]
struct WorkerInterface {
    work: unsafe extern "C" fn(*mut c_void, Respond, *mut c_void, u32, *const c_void) -> u32,
    work_response: unsafe extern "C" fn(*mut c_void, u32, *const c_void) -> u32,
    end_run: Option<unsafe extern "C" fn(*mut c_void) -> u32>,
}
unsafe impl Sync for WorkerInterface {}

type Store = unsafe extern "C" fn(*mut c_void, u32, *const c_void, usize, u32, u32) -> u32;
type Retrieve = unsafe extern "C" fn(*mut c_void, u32, *mut usize, *mut u32, *mut u32) -> *const c_void;

#[repr(C)]
struct StateInterface {
    save: unsafe extern "C" fn(*mut c_void, Store, *mut c_void, u32, *const *const LV2_Feature) -> u32,
    restore: unsafe extern "C" fn(*mut c_void, Retrieve, *mut c_void, u32, *const *const LV2_Feature) -> u32,
}
unsafe impl Sync for StateInterface {}

#[repr(C)]
#[derive(Clone, Copy)]
struct Atom {
    size: u32,
    type_: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Event {
    frames: i64,
    body: Atom,
}

struct Plugin {
    ports: [*mut c_void; 10],
    schedule: *const Schedule,
    urid_sequence: u32,
    urid_midi: u32,
    urid_int: u32,
    key_notes: u32,
    key_worked: u32,
    notes: i32,
    worked: i32,
}

unsafe fn map(m: &UridMap, uri: &CStr) -> u32 {
    unsafe { (m.map)(m.handle, uri.as_ptr()) }
}

unsafe extern "C" fn instantiate(
    _d: *const LV2_Descriptor,
    _rate: f64,
    _bundle: *const c_char,
    features: *const *const LV2_Feature,
) -> *mut c_void {
    let mut urid_map: *const UridMap = ptr::null();
    let mut schedule: *const Schedule = ptr::null();
    let mut f = features;
    unsafe {
        while !f.is_null() && !(*f).is_null() {
            let uri = CStr::from_ptr((**f).uri);
            if uri == c"http://lv2plug.in/ns/ext/urid#map" {
                urid_map = (**f).data as *const UridMap;
            } else if uri == c"http://lv2plug.in/ns/ext/worker#schedule" {
                schedule = (**f).data as *const Schedule;
            }
            f = f.add(1);
        }
        let Some(m) = urid_map.as_ref() else { return ptr::null_mut() };
        let p = Box::new(Plugin {
            ports: [ptr::null_mut(); 10],
            schedule,
            urid_sequence: map(m, c"http://lv2plug.in/ns/ext/atom#Sequence"),
            urid_midi: map(m, c"http://lv2plug.in/ns/ext/midi#MidiEvent"),
            urid_int: map(m, c"http://lv2plug.in/ns/ext/atom#Int"),
            key_notes: map(m, c"urn:audiogridder:test-gain#notes"),
            key_worked: map(m, c"urn:audiogridder:test-gain#worked"),
            notes: 0,
            worked: 0,
        });
        Box::into_raw(p) as *mut c_void
    }
}

unsafe extern "C" fn connect_port(h: *mut c_void, port: u32, data: *mut c_void) {
    let p = unsafe { &mut *(h as *mut Plugin) };
    if let Some(slot) = p.ports.get_mut(port as usize) {
        *slot = data;
    }
}

unsafe extern "C" fn run(h: *mut c_void, n: u32) {
    let p = unsafe { &mut *(h as *mut Plugin) };
    let n = n as usize;
    unsafe {
        let gain = *(p.ports[4] as *const f32);
        let mode = (*(p.ports[8] as *const f32)).round() as i32;
        let g = match mode {
            1 => -gain,
            2 => 0.0,
            _ => gain,
        };
        for ch in 0..2 {
            let (i, o) = (p.ports[ch] as *const f32, p.ports[2 + ch] as *mut f32);
            if i.is_null() || o.is_null() {
                continue;
            }
            for s in 0..n {
                *o.add(s) = *i.add(s) * g;
            }
        }
        if !p.ports[5].is_null() {
            *(p.ports[5] as *mut f32) = LATENCY;
        }

        // MIDI: echo note on/off one octave up
        let (input, output) = (p.ports[6] as *const u8, p.ports[7] as *mut u8);
        if input.is_null() || output.is_null() {
            return;
        }
        let capacity = (*(output as *const Atom)).size as usize + 8;
        let mut out_off = 16usize;
        let in_seq = *(input as *const Atom);
        let end = 8 + in_seq.size as usize;
        let mut off = 16usize;
        if in_seq.type_ == p.urid_sequence {
            while off + 16 <= end {
                let ev = ptr::read_unaligned(input.add(off) as *const Event);
                let data = input.add(off + 16);
                let len = ev.body.size as usize;
                if ev.body.type_ == p.urid_midi && len == 3 {
                    let status = *data & 0xf0;
                    if status == 0x90 || status == 0x80 {
                        if status == 0x90 && *data.add(2) > 0 {
                            p.notes += 1;
                            if let Some(s) = p.schedule.as_ref() {
                                let note = *data.add(1) as u32;
                                (s.schedule_work)(s.handle, 4, &note as *const u32 as *const c_void);
                            }
                        }
                        if out_off + 24 <= capacity {
                            ptr::write_unaligned(
                                output.add(out_off) as *mut Event,
                                Event { frames: ev.frames, body: Atom { size: 3, type_: p.urid_midi } },
                            );
                            let d = output.add(out_off + 16);
                            *d = *data;
                            *d.add(1) = (*data.add(1)).saturating_add(12).min(127);
                            *d.add(2) = *data.add(2);
                            out_off += 24;
                        }
                    }
                }
                off += 16 + len.next_multiple_of(8);
            }
        }
        ptr::write_unaligned(output as *mut Atom, Atom { size: (out_off - 8) as u32, type_: p.urid_sequence });
        ptr::write_unaligned(output.add(8) as *mut [u32; 2], [0, 0]);
    }
}

unsafe extern "C" fn cleanup(h: *mut c_void) {
    drop(unsafe { Box::from_raw(h as *mut Plugin) });
}

unsafe extern "C" fn work(_h: *mut c_void, respond: Respond, handle: *mut c_void, size: u32, data: *const c_void) -> u32 {
    unsafe { respond(handle, size, data) }
}

unsafe extern "C" fn work_response(h: *mut c_void, _size: u32, _data: *const c_void) -> u32 {
    unsafe { (*(h as *mut Plugin)).worked += 1 };
    0
}

unsafe extern "C" fn save(h: *mut c_void, store: Store, handle: *mut c_void, _flags: u32, _f: *const *const LV2_Feature) -> u32 {
    let p = unsafe { &*(h as *const Plugin) };
    unsafe {
        store(handle, p.key_notes, &p.notes as *const i32 as *const c_void, 4, p.urid_int, 3);
        store(handle, p.key_worked, &p.worked as *const i32 as *const c_void, 4, p.urid_int, 3);
    }
    0
}

unsafe extern "C" fn restore(h: *mut c_void, retrieve: Retrieve, handle: *mut c_void, _flags: u32, _f: *const *const LV2_Feature) -> u32 {
    let p = unsafe { &mut *(h as *mut Plugin) };
    let get = |key: u32| -> Option<i32> {
        let (mut size, mut ty, mut flags) = (0usize, 0u32, 0u32);
        let v = unsafe { retrieve(handle, key, &mut size, &mut ty, &mut flags) };
        (!v.is_null() && size == 4 && ty == p.urid_int).then(|| unsafe { *(v as *const i32) })
    };
    if let Some(n) = get(p.key_notes) {
        p.notes = n;
    }
    if let Some(n) = get(p.key_worked) {
        p.worked = n;
    }
    0
}

static WORKER: WorkerInterface = WorkerInterface { work, work_response, end_run: None };
static STATE: StateInterface = StateInterface { save, restore };

unsafe extern "C" fn extension_data(uri: *const c_char) -> *const c_void {
    let uri = unsafe { CStr::from_ptr(uri) };
    if uri == c"http://lv2plug.in/ns/ext/worker#interface" {
        &WORKER as *const _ as *const c_void
    } else if uri == c"http://lv2plug.in/ns/ext/state#interface" {
        &STATE as *const _ as *const c_void
    } else {
        ptr::null()
    }
}

static DESCRIPTOR: LV2_Descriptor =
    LV2_Descriptor { uri: URI.as_ptr(), instantiate, connect_port, activate: None, run, deactivate: None, cleanup, extension_data };

#[unsafe(no_mangle)]
pub extern "C" fn lv2_descriptor(index: u32) -> *const LV2_Descriptor {
    if index == 0 { &DESCRIPTOR } else { ptr::null() }
}
