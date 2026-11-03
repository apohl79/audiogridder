//! Input/output event lists handed to CLAP plugins.

use std::ffi::c_void;

use clap_sys::events::*;

/// Storage large enough for every event type we send.
#[repr(C)]
#[derive(Clone, Copy)]
pub union AnyEvent {
    pub header: clap_event_header,
    pub note: clap_event_note,
    pub midi: clap_event_midi,
    pub param: clap_event_param_value,
}

fn header<T>(ty: u16, time: u32) -> clap_event_header {
    clap_event_header {
        size: std::mem::size_of::<T>() as u32,
        time,
        space_id: CLAP_CORE_EVENT_SPACE_ID,
        type_: ty,
        flags: 0,
    }
}

impl AnyEvent {
    pub fn time(&self) -> u32 {
        unsafe { self.header.time }
    }

    pub fn midi(time: u32, data: &[u8]) -> Option<Self> {
        if data.is_empty() || data.len() > 3 {
            return None;
        }
        let status = data[0] & 0xf0;
        let ch = (data[0] & 0x0f) as i16;
        if data.len() == 3 && (status == 0x90 || status == 0x80) {
            let on = status == 0x90 && data[2] > 0;
            let ty = if on { CLAP_EVENT_NOTE_ON } else { CLAP_EVENT_NOTE_OFF };
            return Some(AnyEvent {
                note: clap_event_note {
                    header: header::<clap_event_note>(ty, time),
                    note_id: -1,
                    port_index: 0,
                    channel: ch,
                    key: data[1] as i16,
                    velocity: data[2] as f64 / 127.0,
                },
            });
        }
        let mut d = [0u8; 3];
        d[..data.len()].copy_from_slice(data);
        Some(AnyEvent { midi: clap_event_midi { header: header::<clap_event_midi>(CLAP_EVENT_MIDI, time), port_index: 0, data: d } })
    }

    pub fn param(time: u32, id: u32, value: f64) -> Self {
        AnyEvent {
            param: clap_event_param_value {
                header: header::<clap_event_param_value>(CLAP_EVENT_PARAM_VALUE, time),
                param_id: id,
                cookie: std::ptr::null_mut(),
                note_id: -1,
                port_index: -1,
                channel: -1,
                key: -1,
                value,
            },
        }
    }
}

/// An input event list backed by a Vec (sorted by time before use).
pub struct InputEvents {
    pub events: Vec<AnyEvent>,
    raw: clap_input_events,
}

unsafe extern "C" fn in_size(list: *const clap_input_events) -> u32 {
    let me = unsafe { &*((*list).ctx as *const InputEvents) };
    me.events.len() as u32
}

unsafe extern "C" fn in_get(list: *const clap_input_events, idx: u32) -> *const clap_event_header {
    let me = unsafe { &*((*list).ctx as *const InputEvents) };
    me.events.get(idx as usize).map(|e| unsafe { &e.header as *const _ }).unwrap_or(std::ptr::null())
}

impl InputEvents {
    pub fn new() -> Box<Self> {
        let mut b = Box::new(Self {
            events: Vec::with_capacity(256),
            raw: clap_input_events { ctx: std::ptr::null_mut(), size: Some(in_size), get: Some(in_get) },
        });
        b.raw.ctx = &*b as *const Self as *mut c_void;
        b
    }

    pub fn sort(&mut self) {
        self.events.sort_by_key(|e| e.time());
    }

    pub fn raw(&self) -> *const clap_input_events {
        &self.raw
    }
}

/// Events produced by the plugin.
#[derive(Debug, Clone, Copy)]
pub enum OutEvent {
    Param { id: u32, value: f64 },
    Gesture { id: u32, begin: bool },
    Midi { time: u32, data: [u8; 3], len: u8 },
}

pub struct OutputEvents {
    pub events: Vec<OutEvent>,
    raw: clap_output_events,
}

unsafe extern "C" fn out_push(list: *const clap_output_events, ev: *const clap_event_header) -> bool {
    let me = unsafe { &mut *((*list).ctx as *mut OutputEvents) };
    let h = unsafe { &*ev };
    if h.space_id != CLAP_CORE_EVENT_SPACE_ID {
        return true;
    }
    let e = unsafe {
        match h.type_ {
            CLAP_EVENT_PARAM_VALUE => {
                let p = &*(ev as *const clap_event_param_value);
                OutEvent::Param { id: p.param_id, value: p.value }
            }
            CLAP_EVENT_PARAM_GESTURE_BEGIN | CLAP_EVENT_PARAM_GESTURE_END => {
                let p = &*(ev as *const clap_event_param_gesture);
                OutEvent::Gesture { id: p.param_id, begin: h.type_ == CLAP_EVENT_PARAM_GESTURE_BEGIN }
            }
            CLAP_EVENT_MIDI => {
                let m = &*(ev as *const clap_event_midi);
                OutEvent::Midi { time: h.time, data: m.data, len: 3 }
            }
            CLAP_EVENT_NOTE_ON | CLAP_EVENT_NOTE_OFF => {
                let n = &*(ev as *const clap_event_note);
                let status = if h.type_ == CLAP_EVENT_NOTE_ON { 0x90 } else { 0x80 };
                let vel = (n.velocity.clamp(0.0, 1.0) * 127.0).round() as u8;
                OutEvent::Midi {
                    time: h.time,
                    data: [status | (n.channel.clamp(0, 15) as u8), n.key.clamp(0, 127) as u8, vel],
                    len: 3,
                }
            }
            _ => return true,
        }
    };
    if me.events.len() < me.events.capacity() || me.events.len() < 4096 {
        me.events.push(e);
        true
    } else {
        false
    }
}

impl OutputEvents {
    pub fn new() -> Box<Self> {
        let mut b = Box::new(Self {
            events: Vec::with_capacity(256),
            raw: clap_output_events { ctx: std::ptr::null_mut(), try_push: Some(out_push) },
        });
        b.raw.ctx = &mut *b as *mut Self as *mut c_void;
        b
    }

    pub fn raw(&self) -> *const clap_output_events {
        &self.raw
    }
}
