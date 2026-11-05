//! A tiny CLAP plugin for the host tests: stereo gain with one parameter,
//! fixed latency, state save/load and MIDI note echo.

#![allow(clippy::missing_safety_doc)]

use std::ffi::{CStr, c_char, c_void};
use std::ptr::null;

use clap_sys::audio_buffer::clap_audio_buffer;
use clap_sys::entry::clap_plugin_entry;
use clap_sys::events::*;
use clap_sys::ext::audio_ports::*;
use clap_sys::ext::latency::{CLAP_EXT_LATENCY, clap_plugin_latency};
use clap_sys::ext::note_ports::*;
use clap_sys::ext::params::*;
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_plugin_state};
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::host::clap_host;
use clap_sys::id::clap_id;
use clap_sys::plugin::{clap_plugin, clap_plugin_descriptor};
use clap_sys::process::{CLAP_PROCESS_CONTINUE, clap_process, clap_process_status};
use clap_sys::stream::{clap_istream, clap_ostream};
use clap_sys::version::CLAP_VERSION;

pub const PLUGIN_ID: &CStr = c"com.audiogridder.test-gain";
pub const GAIN_PARAM_ID: clap_id = 7;
pub const LATENCY: u32 = 32;

struct Features([*const c_char; 3]);
unsafe impl Sync for Features {}
static FEATURES: Features = Features([c"audio-effect".as_ptr(), c"utility".as_ptr(), null()]);

struct Desc(clap_plugin_descriptor);
unsafe impl Sync for Desc {}
static DESCRIPTOR: Desc = Desc(clap_plugin_descriptor {
    clap_version: CLAP_VERSION,
    id: PLUGIN_ID.as_ptr(),
    name: c"AG Test Gain".as_ptr(),
    vendor: c"AudioGridder".as_ptr(),
    url: c"".as_ptr(),
    manual_url: c"".as_ptr(),
    support_url: c"".as_ptr(),
    version: c"1.0.0".as_ptr(),
    description: c"Test plugin".as_ptr(),
    features: &FEATURES.0 as *const _ as *const *const c_char,
});

struct Plugin {
    raw: clap_plugin,
    gain: f64,
    active: bool,
}

unsafe fn me<'a>(p: *const clap_plugin) -> &'a mut Plugin {
    unsafe { &mut *((*p).plugin_data as *mut Plugin) }
}

unsafe extern "C" fn init(_p: *const clap_plugin) -> bool {
    true
}

unsafe extern "C" fn destroy(p: *const clap_plugin) {
    unsafe { drop(Box::from_raw((*p).plugin_data as *mut Plugin)) };
}

unsafe extern "C" fn activate(p: *const clap_plugin, _sr: f64, _min: u32, _max: u32) -> bool {
    unsafe { me(p) }.active = true;
    true
}

unsafe extern "C" fn deactivate(p: *const clap_plugin) {
    unsafe { me(p) }.active = false;
}

unsafe extern "C" fn start_processing(_p: *const clap_plugin) -> bool {
    true
}

unsafe extern "C" fn stop_processing(_p: *const clap_plugin) {}

unsafe extern "C" fn reset(_p: *const clap_plugin) {}

unsafe fn handle_events(plugin: &mut Plugin, input: *const clap_input_events, out: *const clap_output_events) {
    let input = unsafe { &*input };
    let n = unsafe { (input.size.unwrap())(input) };
    for i in 0..n {
        let h = unsafe { &*(input.get.unwrap())(input, i) };
        if h.space_id != CLAP_CORE_EVENT_SPACE_ID {
            continue;
        }
        match h.type_ {
            CLAP_EVENT_PARAM_VALUE => {
                let e = unsafe { &*(h as *const _ as *const clap_event_param_value) };
                if e.param_id == GAIN_PARAM_ID {
                    plugin.gain = e.value.clamp(0.0, 2.0);
                }
            }
            CLAP_EVENT_NOTE_ON | CLAP_EVENT_NOTE_OFF | CLAP_EVENT_MIDI if !out.is_null() => {
                // echo notes back to the host
                let o = unsafe { &*out };
                unsafe { (o.try_push.unwrap())(o, h) };
            }
            _ => {}
        }
    }
}

unsafe extern "C" fn process(p: *const clap_plugin, process: *const clap_process) -> clap_process_status {
    let plugin = unsafe { me(p) };
    let pr = unsafe { &*process };
    unsafe { handle_events(plugin, pr.in_events, pr.out_events) };
    if pr.audio_inputs_count < 1 || pr.audio_outputs_count < 1 {
        return CLAP_PROCESS_CONTINUE;
    }
    let inp: &clap_audio_buffer = unsafe { &*pr.audio_inputs };
    let out: &clap_audio_buffer = unsafe { &*pr.audio_outputs };
    let n = pr.frames_count as usize;
    for ch in 0..out.channel_count.min(inp.channel_count) as usize {
        unsafe {
            if !out.data64.is_null() {
                let i = std::slice::from_raw_parts(*inp.data64.add(ch), n);
                let o = std::slice::from_raw_parts_mut(*out.data64.add(ch), n);
                for (o, i) in o.iter_mut().zip(i) {
                    *o = i * plugin.gain;
                }
            } else {
                let i = std::slice::from_raw_parts(*inp.data32.add(ch), n);
                let o = std::slice::from_raw_parts_mut(*out.data32.add(ch), n);
                for (o, i) in o.iter_mut().zip(i) {
                    *o = i * plugin.gain as f32;
                }
            }
        }
    }
    CLAP_PROCESS_CONTINUE
}

// --- audio ports
unsafe extern "C" fn ports_count(_p: *const clap_plugin, _is_input: bool) -> u32 {
    1
}

unsafe extern "C" fn ports_get(_p: *const clap_plugin, idx: u32, _is_input: bool, info: *mut clap_audio_port_info) -> bool {
    if idx != 0 {
        return false;
    }
    let info = unsafe { &mut *info };
    info.id = 0;
    info.name = [0; 256];
    info.flags = CLAP_AUDIO_PORT_IS_MAIN | CLAP_AUDIO_PORT_SUPPORTS_64BITS;
    info.channel_count = 2;
    info.port_type = CLAP_PORT_STEREO.as_ptr();
    info.in_place_pair = 0;
    true
}

static AUDIO_PORTS: clap_plugin_audio_ports = clap_plugin_audio_ports { count: Some(ports_count), get: Some(ports_get) };

// --- note ports
unsafe extern "C" fn note_count(_p: *const clap_plugin, _is_input: bool) -> u32 {
    1
}

unsafe extern "C" fn note_get(_p: *const clap_plugin, idx: u32, _is_input: bool, info: *mut clap_note_port_info) -> bool {
    if idx != 0 {
        return false;
    }
    let info = unsafe { &mut *info };
    info.id = 0;
    info.supported_dialects = CLAP_NOTE_DIALECT_CLAP | CLAP_NOTE_DIALECT_MIDI;
    info.preferred_dialect = CLAP_NOTE_DIALECT_CLAP;
    info.name = [0; 256];
    true
}

static NOTE_PORTS: clap_plugin_note_ports = clap_plugin_note_ports { count: Some(note_count), get: Some(note_get) };

// --- params
unsafe extern "C" fn params_count(_p: *const clap_plugin) -> u32 {
    1
}

unsafe extern "C" fn params_info(_p: *const clap_plugin, idx: u32, info: *mut clap_param_info) -> bool {
    if idx != 0 {
        return false;
    }
    let info = unsafe { &mut *info };
    info.id = GAIN_PARAM_ID;
    info.flags = CLAP_PARAM_IS_AUTOMATABLE;
    info.cookie = std::ptr::null_mut();
    info.name = [0; 256];
    for (d, s) in info.name.iter_mut().zip(b"Gain") {
        *d = *s as c_char;
    }
    info.module = [0; 1024];
    info.min_value = 0.0;
    info.max_value = 2.0;
    info.default_value = 1.0;
    true
}

unsafe extern "C" fn params_value(p: *const clap_plugin, id: clap_id, out: *mut f64) -> bool {
    if id != GAIN_PARAM_ID {
        return false;
    }
    unsafe { *out = me(p).gain };
    true
}

unsafe extern "C" fn params_to_text(_p: *const clap_plugin, _id: clap_id, v: f64, buf: *mut c_char, cap: u32) -> bool {
    let s = format!("{v:.2}x\0");
    if s.len() > cap as usize {
        return false;
    }
    unsafe { std::ptr::copy_nonoverlapping(s.as_ptr() as *const c_char, buf, s.len()) };
    true
}

unsafe extern "C" fn params_from_text(_p: *const clap_plugin, _id: clap_id, _t: *const c_char, _v: *mut f64) -> bool {
    false
}

unsafe extern "C" fn params_flush(p: *const clap_plugin, input: *const clap_input_events, out: *const clap_output_events) {
    unsafe { handle_events(me(p), input, out) };
}

static PARAMS: clap_plugin_params = clap_plugin_params {
    count: Some(params_count),
    get_info: Some(params_info),
    get_value: Some(params_value),
    value_to_text: Some(params_to_text),
    text_to_value: Some(params_from_text),
    flush: Some(params_flush),
};

// --- latency
unsafe extern "C" fn latency_get(_p: *const clap_plugin) -> u32 {
    LATENCY
}

static LATENCY_EXT: clap_plugin_latency = clap_plugin_latency { get: Some(latency_get) };

// --- state
unsafe extern "C" fn state_save(p: *const clap_plugin, s: *const clap_ostream) -> bool {
    let bytes = unsafe { me(p) }.gain.to_le_bytes();
    let s = unsafe { &*s };
    unsafe { (s.write.unwrap())(s, bytes.as_ptr() as *const c_void, 8) == 8 }
}

unsafe extern "C" fn state_load(p: *const clap_plugin, s: *const clap_istream) -> bool {
    let mut bytes = [0u8; 8];
    let s = unsafe { &*s };
    if unsafe { (s.read.unwrap())(s, bytes.as_mut_ptr() as *mut c_void, 8) } != 8 {
        return false;
    }
    unsafe { me(p) }.gain = f64::from_le_bytes(bytes);
    true
}

static STATE: clap_plugin_state = clap_plugin_state { save: Some(state_save), load: Some(state_load) };

unsafe extern "C" fn get_extension(_p: *const clap_plugin, id: *const c_char) -> *const c_void {
    let id = unsafe { CStr::from_ptr(id) };
    if id == CLAP_EXT_AUDIO_PORTS {
        &AUDIO_PORTS as *const _ as _
    } else if id == CLAP_EXT_NOTE_PORTS {
        &NOTE_PORTS as *const _ as _
    } else if id == CLAP_EXT_PARAMS {
        &PARAMS as *const _ as _
    } else if id == CLAP_EXT_LATENCY {
        &LATENCY_EXT as *const _ as _
    } else if id == CLAP_EXT_STATE {
        &STATE as *const _ as _
    } else {
        null()
    }
}

unsafe extern "C" fn on_main_thread(_p: *const clap_plugin) {}

// --- factory
unsafe extern "C" fn factory_count(_f: *const clap_plugin_factory) -> u32 {
    1
}

unsafe extern "C" fn factory_desc(_f: *const clap_plugin_factory, idx: u32) -> *const clap_plugin_descriptor {
    if idx == 0 { &DESCRIPTOR.0 } else { null() }
}

unsafe extern "C" fn factory_create(
    _f: *const clap_plugin_factory,
    _host: *const clap_host,
    id: *const c_char,
) -> *const clap_plugin {
    if unsafe { CStr::from_ptr(id) } != PLUGIN_ID {
        return null();
    }
    let b = Box::new(Plugin {
        raw: clap_plugin {
            desc: &DESCRIPTOR.0,
            plugin_data: std::ptr::null_mut(),
            init: Some(init),
            destroy: Some(destroy),
            activate: Some(activate),
            deactivate: Some(deactivate),
            start_processing: Some(start_processing),
            stop_processing: Some(stop_processing),
            reset: Some(reset),
            process: Some(process),
            get_extension: Some(get_extension),
            on_main_thread: Some(on_main_thread),
        },
        gain: 1.0,
        active: false,
    });
    let p = Box::into_raw(b);
    unsafe {
        (*p).raw.plugin_data = p as *mut c_void;
        &(*p).raw
    }
}

static FACTORY: clap_plugin_factory = clap_plugin_factory {
    get_plugin_count: Some(factory_count),
    get_plugin_descriptor: Some(factory_desc),
    create_plugin: Some(factory_create),
};

unsafe extern "C" fn entry_init(_path: *const c_char) -> bool {
    true
}

unsafe extern "C" fn entry_deinit() {}

unsafe extern "C" fn entry_get_factory(id: *const c_char) -> *const c_void {
    if unsafe { CStr::from_ptr(id) } == CLAP_PLUGIN_FACTORY_ID { &FACTORY as *const _ as _ } else { null() }
}

#[unsafe(no_mangle)]
#[used]
pub static clap_entry: clap_plugin_entry = clap_plugin_entry {
    clap_version: CLAP_VERSION,
    init: Some(entry_init),
    deinit: Some(entry_deinit),
    get_factory: Some(entry_get_factory),
};
