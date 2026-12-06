//! COM objects implemented by the host: host application, component
//! handler, memory stream, parameter changes, event lists and messages.

#![allow(non_snake_case)]

use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use parking_lot::{Mutex, RwLock};
use vst3::Steinberg::Vst::*;
use vst3::Steinberg::*;
use vst3::{Class, ComWrapper, Interface};

use crate::processor::HostCallbacks;

pub(crate) fn copy_wstring(src: &str, dst: &mut [TChar]) {
    let mut n = 0;
    for (s, d) in src.encode_utf16().zip(dst.iter_mut()) {
        *d = s as TChar;
        n += 1;
    }
    let n = n.min(dst.len().saturating_sub(1));
    if let Some(d) = dst.get_mut(n) {
        *d = 0;
    }
}

pub(crate) fn wstring(s: &[TChar]) -> String {
    let len = s.iter().position(|c| *c == 0).unwrap_or(s.len());
    String::from_utf16_lossy(&s[..len])
}

pub(crate) fn cstring(s: &[c_char]) -> String {
    let bytes: Vec<u8> = s.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn iid_eq(p: *const TUID, iid: &[u8; 16]) -> bool {
    !p.is_null() && unsafe { std::slice::from_raw_parts(p as *const u8, 16) } == &iid[..]
}

// ---------------------------------------------------------------------------
// host application

pub(crate) struct HostApp;

impl Class for HostApp {
    type Interfaces = (IHostApplication,);
}

impl IHostApplicationTrait for HostApp {
    unsafe fn getName(&self, name: *mut String128) -> tresult {
        if name.is_null() {
            return kInvalidArgument;
        }
        copy_wstring("AudioGridder", unsafe { &mut *name });
        kResultOk
    }

    unsafe fn createInstance(&self, cid: *mut TUID, iid: *mut TUID, obj: *mut *mut c_void) -> tresult {
        if obj.is_null() {
            return kInvalidArgument;
        }
        let want = |i: &[u8; 16]| iid_eq(cid, i) && iid_eq(iid, i);
        unsafe {
            if want(&IMessage::IID) {
                if let Some(p) = ComWrapper::new(HostMessage::default()).to_com_ptr::<IMessage>() {
                    *obj = p.into_raw() as *mut c_void;
                    return kResultOk;
                }
            }
            if want(&IAttributeList::IID) {
                if let Some(p) = ComWrapper::new(AttrList::default()).to_com_ptr::<IAttributeList>() {
                    *obj = p.into_raw() as *mut c_void;
                    return kResultOk;
                }
            }
            *obj = std::ptr::null_mut();
        }
        kNoInterface
    }
}

pub(crate) fn host_app() -> ComWrapper<HostApp> {
    ComWrapper::new(HostApp)
}

// ---------------------------------------------------------------------------
// component handler

/// State shared between the instance, its component handler and the audio
/// thread.
#[derive(Default)]
pub(crate) struct Shared {
    pub name: Mutex<String>,
    pub callbacks: Mutex<Option<Arc<dyn HostCallbacks>>>,
    /// parameter id → index in the parameter list
    pub index: RwLock<HashMap<u32, usize>>,
    /// controller → processor changes, consumed by the audio thread
    pub to_processor: Mutex<Vec<(u32, f64)>>,
    /// processor → controller changes, consumed on the main thread
    pub to_controller: Mutex<Vec<(u32, f64)>>,
    pub latency_changed: AtomicBool,
    pub params_changed: AtomicBool,
}

impl Shared {
    fn callbacks(&self) -> Option<Arc<dyn HostCallbacks>> {
        self.callbacks.lock().clone()
    }

    pub fn idx(&self, id: u32) -> Option<usize> {
        self.index.read().get(&id).copied()
    }
}

pub(crate) struct ComponentHandler {
    pub shared: Arc<Shared>,
}

impl Class for ComponentHandler {
    type Interfaces = (IComponentHandler,);
}

impl IComponentHandlerTrait for ComponentHandler {
    unsafe fn beginEdit(&self, id: ParamID) -> tresult {
        if let (Some(cb), Some(i)) = (self.shared.callbacks(), self.shared.idx(id)) {
            cb.param_gesture(i, true);
        }
        kResultOk
    }

    unsafe fn performEdit(&self, id: ParamID, value: ParamValue) -> tresult {
        self.shared.to_processor.lock().push((id, value));
        if let (Some(cb), Some(i)) = (self.shared.callbacks(), self.shared.idx(id)) {
            cb.param_value_changed(i, value as f32);
        }
        kResultOk
    }

    unsafe fn endEdit(&self, id: ParamID) -> tresult {
        if let (Some(cb), Some(i)) = (self.shared.callbacks(), self.shared.idx(id)) {
            cb.param_gesture(i, false);
        }
        kResultOk
    }

    unsafe fn restartComponent(&self, flags: int32) -> tresult {
        let flags = flags as u32;
        if flags & RestartFlags_::kLatencyChanged as u32 != 0 {
            self.shared.latency_changed.store(true, Ordering::Release);
            if let Some(cb) = self.shared.callbacks() {
                cb.latency_changed();
            }
        }
        if flags & (RestartFlags_::kParamValuesChanged as u32 | RestartFlags_::kParamTitlesChanged as u32) != 0 {
            self.shared.params_changed.store(true, Ordering::Release);
        }
        kResultOk
    }
}

// ---------------------------------------------------------------------------
// memory stream

#[derive(Default)]
pub(crate) struct MemStream {
    inner: Mutex<(Vec<u8>, usize)>,
}

impl Class for MemStream {
    type Interfaces = (IBStream,);
}

impl MemStream {
    pub fn new(data: Vec<u8>) -> ComWrapper<Self> {
        ComWrapper::new(Self { inner: Mutex::new((data, 0)) })
    }

    pub fn take(&self) -> Vec<u8> {
        std::mem::take(&mut self.inner.lock().0)
    }

    pub fn rewind(&self) {
        self.inner.lock().1 = 0;
    }
}

impl IBStreamTrait for MemStream {
    unsafe fn read(&self, buffer: *mut c_void, num_bytes: int32, read: *mut int32) -> tresult {
        let mut g = self.inner.lock();
        let (data, pos) = &mut *g;
        let n = (num_bytes.max(0) as usize).min(data.len().saturating_sub(*pos));
        if n > 0 && !buffer.is_null() {
            unsafe { std::ptr::copy_nonoverlapping(data.as_ptr().add(*pos), buffer as *mut u8, n) };
        }
        *pos += n;
        if !read.is_null() {
            unsafe { *read = n as int32 };
        }
        kResultOk
    }

    unsafe fn write(&self, buffer: *mut c_void, num_bytes: int32, written: *mut int32) -> tresult {
        if buffer.is_null() || num_bytes < 0 {
            return kInvalidArgument;
        }
        let mut g = self.inner.lock();
        let (data, pos) = &mut *g;
        let n = num_bytes as usize;
        let src = unsafe { std::slice::from_raw_parts(buffer as *const u8, n) };
        if *pos + n > data.len() {
            data.resize(*pos + n, 0);
        }
        data[*pos..*pos + n].copy_from_slice(src);
        *pos += n;
        if !written.is_null() {
            unsafe { *written = n as int32 };
        }
        kResultOk
    }

    unsafe fn seek(&self, pos: int64, mode: int32, result: *mut int64) -> tresult {
        let mut g = self.inner.lock();
        let len = g.0.len() as i64;
        let base = match mode as u32 {
            m if m == IBStream_::IStreamSeekMode_::kIBSeekSet as u32 => 0,
            m if m == IBStream_::IStreamSeekMode_::kIBSeekCur as u32 => g.1 as i64,
            m if m == IBStream_::IStreamSeekMode_::kIBSeekEnd as u32 => len,
            _ => return kInvalidArgument,
        };
        let new = (base + pos).max(0);
        g.1 = new as usize;
        if !result.is_null() {
            unsafe { *result = new };
        }
        kResultOk
    }

    unsafe fn tell(&self, pos: *mut int64) -> tresult {
        if pos.is_null() {
            return kInvalidArgument;
        }
        unsafe { *pos = self.inner.lock().1 as int64 };
        kResultOk
    }
}

// ---------------------------------------------------------------------------
// parameter changes (audio thread only)

pub(crate) struct ParamQueue {
    inner: UnsafeCell<(ParamID, Vec<(i32, f64)>)>,
}

// Only touched by the audio thread during process().
unsafe impl Sync for ParamQueue {}
unsafe impl Send for ParamQueue {}

impl Class for ParamQueue {
    type Interfaces = (IParamValueQueue,);
}

impl IParamValueQueueTrait for ParamQueue {
    unsafe fn getParameterId(&self) -> ParamID {
        unsafe { (*self.inner.get()).0 }
    }

    unsafe fn getPointCount(&self) -> int32 {
        unsafe { (*self.inner.get()).1.len() as int32 }
    }

    unsafe fn getPoint(&self, index: int32, offset: *mut int32, value: *mut ParamValue) -> tresult {
        let q = unsafe { &*self.inner.get() };
        match q.1.get(index.max(0) as usize) {
            Some((o, v)) if index >= 0 => {
                unsafe {
                    if !offset.is_null() {
                        *offset = *o;
                    }
                    if !value.is_null() {
                        *value = *v;
                    }
                }
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn addPoint(&self, offset: int32, value: ParamValue, index: *mut int32) -> tresult {
        let q = unsafe { &mut *self.inner.get() };
        // keep the points ordered by offset, replacing a point at the same offset
        let pos = q.1.iter().position(|(o, _)| *o >= offset).unwrap_or(q.1.len());
        if q.1.get(pos).is_some_and(|(o, _)| *o == offset) {
            q.1[pos].1 = value;
        } else {
            q.1.insert(pos, (offset, value));
        }
        if !index.is_null() {
            unsafe { *index = pos as int32 };
        }
        kResultOk
    }
}

pub(crate) struct ParamChanges {
    inner: UnsafeCell<(Vec<ComWrapper<ParamQueue>>, usize)>,
}

unsafe impl Sync for ParamChanges {}
unsafe impl Send for ParamChanges {}

impl Class for ParamChanges {
    type Interfaces = (IParameterChanges,);
}

impl ParamChanges {
    pub fn new(capacity: usize) -> ComWrapper<Self> {
        let pool = (0..capacity).map(|_| ComWrapper::new(ParamQueue { inner: UnsafeCell::new((0, Vec::with_capacity(16))) })).collect();
        ComWrapper::new(Self { inner: UnsafeCell::new((pool, 0)) })
    }

    /// # Safety
    /// Must not be called while the plugin uses the object.
    pub unsafe fn clear(&self) {
        unsafe { (*self.inner.get()).1 = 0 };
    }

    /// # Safety
    /// See [`clear`](Self::clear).
    pub unsafe fn add(&self, id: u32, offset: i32, value: f64) {
        let q = unsafe { self.queue(id) };
        unsafe { q.addPoint(offset, value, std::ptr::null_mut()) };
    }

    unsafe fn queue(&self, id: u32) -> &ParamQueue {
        let (pool, used) = unsafe { &mut *self.inner.get() };
        if let Some(i) = pool[..*used].iter().position(|q| unsafe { (*q.inner.get()).0 } == id) {
            return &pool[i];
        }
        if *used == pool.len() {
            pool.push(ComWrapper::new(ParamQueue { inner: UnsafeCell::new((0, Vec::with_capacity(16))) }));
        }
        let q = &pool[*used];
        *used += 1;
        unsafe {
            let inner = &mut *q.inner.get();
            inner.0 = id;
            inner.1.clear();
        }
        q
    }

    /// Last value of every changed parameter.
    ///
    /// # Safety
    /// See [`clear`](Self::clear).
    pub unsafe fn last_values(&self) -> impl Iterator<Item = (u32, f64)> + '_ {
        let (pool, used) = unsafe { &*self.inner.get() };
        pool[..*used].iter().filter_map(|q| {
            let inner = unsafe { &*q.inner.get() };
            inner.1.last().map(|(_, v)| (inner.0, *v))
        })
    }
}

impl IParameterChangesTrait for ParamChanges {
    unsafe fn getParameterCount(&self) -> int32 {
        unsafe { (*self.inner.get()).1 as int32 }
    }

    unsafe fn getParameterData(&self, index: int32) -> *mut IParamValueQueue {
        let (pool, used) = unsafe { &*self.inner.get() };
        if index < 0 || index as usize >= *used {
            return std::ptr::null_mut();
        }
        pool[index as usize].as_com_ref::<IParamValueQueue>().map(|r| r.as_ptr()).unwrap_or(std::ptr::null_mut())
    }

    unsafe fn addParameterData(&self, id: *const ParamID, index: *mut int32) -> *mut IParamValueQueue {
        if id.is_null() {
            return std::ptr::null_mut();
        }
        let id = unsafe { *id };
        let q = unsafe { self.queue(id) } as *const ParamQueue;
        let (pool, used) = unsafe { &*self.inner.get() };
        let pos = pool[..*used].iter().position(|w| std::ptr::eq(&**w as *const ParamQueue, q)).unwrap_or(0);
        if !index.is_null() {
            unsafe { *index = pos as int32 };
        }
        pool[pos].as_com_ref::<IParamValueQueue>().map(|r| r.as_ptr()).unwrap_or(std::ptr::null_mut())
    }
}

// ---------------------------------------------------------------------------
// event list (audio thread only)

pub(crate) struct EventList {
    events: UnsafeCell<Vec<Event>>,
}

unsafe impl Sync for EventList {}
unsafe impl Send for EventList {}

impl Class for EventList {
    type Interfaces = (IEventList,);
}

impl EventList {
    pub fn new() -> ComWrapper<Self> {
        ComWrapper::new(Self { events: UnsafeCell::new(Vec::with_capacity(512)) })
    }

    /// # Safety
    /// Must not be called while the plugin uses the list.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn events(&self) -> &mut Vec<Event> {
        unsafe { &mut *self.events.get() }
    }
}

impl IEventListTrait for EventList {
    unsafe fn getEventCount(&self) -> int32 {
        unsafe { (*self.events.get()).len() as int32 }
    }

    unsafe fn getEvent(&self, index: int32, e: *mut Event) -> tresult {
        let ev = unsafe { &*self.events.get() };
        match ev.get(index.max(0) as usize) {
            Some(x) if index >= 0 && !e.is_null() => {
                unsafe { *e = *x };
                kResultOk
            }
            _ => kInvalidArgument,
        }
    }

    unsafe fn addEvent(&self, e: *mut Event) -> tresult {
        if e.is_null() {
            return kInvalidArgument;
        }
        unsafe { (*self.events.get()).push(*e) };
        kResultOk
    }
}

// ---------------------------------------------------------------------------
// messages for processor ↔ controller communication

#[derive(Clone)]
enum Attr {
    Int(i64),
    Float(f64),
    Str(Vec<TChar>),
    Bin(Vec<u8>),
}

#[derive(Default)]
pub(crate) struct AttrList {
    attrs: Mutex<HashMap<String, Attr>>,
}

impl Class for AttrList {
    type Interfaces = (IAttributeList,);
}

fn key(id: *const c_char) -> Option<String> {
    (!id.is_null()).then(|| unsafe { CStr::from_ptr(id) }.to_string_lossy().into_owned())
}

impl IAttributeListTrait for AttrList {
    unsafe fn setInt(&self, id: *const c_char, value: int64) -> tresult {
        let Some(k) = key(id) else { return kInvalidArgument };
        self.attrs.lock().insert(k, Attr::Int(value));
        kResultOk
    }

    unsafe fn getInt(&self, id: *const c_char, value: *mut int64) -> tresult {
        match key(id).and_then(|k| self.attrs.lock().get(&k).cloned()) {
            Some(Attr::Int(v)) if !value.is_null() => {
                unsafe { *value = v };
                kResultOk
            }
            _ => kResultFalse,
        }
    }

    unsafe fn setFloat(&self, id: *const c_char, value: f64) -> tresult {
        let Some(k) = key(id) else { return kInvalidArgument };
        self.attrs.lock().insert(k, Attr::Float(value));
        kResultOk
    }

    unsafe fn getFloat(&self, id: *const c_char, value: *mut f64) -> tresult {
        match key(id).and_then(|k| self.attrs.lock().get(&k).cloned()) {
            Some(Attr::Float(v)) if !value.is_null() => {
                unsafe { *value = v };
                kResultOk
            }
            _ => kResultFalse,
        }
    }

    unsafe fn setString(&self, id: *const c_char, string: *const TChar) -> tresult {
        let Some(k) = key(id) else { return kInvalidArgument };
        if string.is_null() {
            return kInvalidArgument;
        }
        let mut v = Vec::new();
        let mut p = string;
        unsafe {
            while *p != 0 {
                v.push(*p);
                p = p.add(1);
            }
        }
        v.push(0);
        self.attrs.lock().insert(k, Attr::Str(v));
        kResultOk
    }

    unsafe fn getString(&self, id: *const c_char, string: *mut TChar, size_bytes: uint32) -> tresult {
        match key(id).and_then(|k| self.attrs.lock().get(&k).cloned()) {
            Some(Attr::Str(v)) if !string.is_null() && size_bytes >= 2 => {
                let n = v.len().min(size_bytes as usize / 2);
                unsafe {
                    std::ptr::copy_nonoverlapping(v.as_ptr(), string, n);
                    *string.add(n - 1) = 0;
                }
                kResultOk
            }
            _ => kResultFalse,
        }
    }

    unsafe fn setBinary(&self, id: *const c_char, data: *const c_void, size: uint32) -> tresult {
        let Some(k) = key(id) else { return kInvalidArgument };
        let v = if data.is_null() { Vec::new() } else { unsafe { std::slice::from_raw_parts(data as *const u8, size as usize) }.to_vec() };
        self.attrs.lock().insert(k, Attr::Bin(v));
        kResultOk
    }

    unsafe fn getBinary(&self, id: *const c_char, data: *mut *const c_void, size: *mut uint32) -> tresult {
        let Some(k) = key(id) else { return kInvalidArgument };
        let g = self.attrs.lock();
        match g.get(&k) {
            // the pointer stays valid while the attribute is not replaced
            Some(Attr::Bin(v)) if !data.is_null() && !size.is_null() => {
                unsafe {
                    *data = v.as_ptr() as *const c_void;
                    *size = v.len() as uint32;
                }
                kResultOk
            }
            _ => kResultFalse,
        }
    }
}

#[derive(Default)]
pub(crate) struct HostMessage {
    id: Mutex<Option<CString>>,
    attrs: once_attrs::Lazy,
}

mod once_attrs {
    use super::AttrList;
    use std::sync::OnceLock;
    use vst3::ComWrapper;

    #[derive(Default)]
    pub struct Lazy(OnceLock<ComWrapper<AttrList>>);

    impl Lazy {
        pub fn get(&self) -> &ComWrapper<AttrList> {
            self.0.get_or_init(|| ComWrapper::new(AttrList::default()))
        }
    }
}

impl Class for HostMessage {
    type Interfaces = (IMessage,);
}

impl IMessageTrait for HostMessage {
    unsafe fn getMessageID(&self) -> FIDString {
        self.id.lock().as_ref().map(|c| c.as_ptr()).unwrap_or(std::ptr::null())
    }

    unsafe fn setMessageID(&self, id: FIDString) {
        *self.id.lock() = (!id.is_null()).then(|| unsafe { CStr::from_ptr(id) }.to_owned());
    }

    unsafe fn getAttributes(&self) -> *mut IAttributeList {
        self.attrs.get().as_com_ref::<IAttributeList>().map(|r| r.as_ptr()).unwrap_or(std::ptr::null_mut())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vst3::ComRef;

    #[test]
    fn mem_stream_roundtrip() {
        let s = MemStream::new(Vec::new());
        let r = s.as_com_ref::<IBStream>().unwrap();
        let mut n = 0;
        let data = [1u8, 2, 3, 4];
        unsafe { r.write(data.as_ptr() as *mut c_void, 4, &mut n) };
        assert_eq!(n, 4);
        let mut pos = 0;
        unsafe { r.seek(1, IBStream_::IStreamSeekMode_::kIBSeekSet as i32, &mut pos) };
        let mut out = [0u8; 8];
        unsafe { r.read(out.as_mut_ptr() as *mut c_void, 8, &mut n) };
        assert_eq!((pos, n, &out[..3]), (1, 3, &[2u8, 3, 4][..]));
        assert_eq!(s.take(), vec![1, 2, 3, 4]);
    }

    #[test]
    fn param_changes_keep_points_ordered() {
        let c = ParamChanges::new(1);
        unsafe {
            c.add(5, 10, 0.5);
            c.add(5, 0, 0.1);
            c.add(7, 3, 0.7);
            let r = c.as_com_ref::<IParameterChanges>().unwrap();
            assert_eq!(r.getParameterCount(), 2);
            let q = ComRef::from_raw(r.getParameterData(0)).unwrap();
            let (mut o, mut v) = (0, 0.0);
            q.getPoint(0, &mut o, &mut v);
            assert_eq!((o, v), (0, 0.1));
            assert_eq!(c.last_values().collect::<Vec<_>>(), vec![(5, 0.5), (7, 0.7)]);
            c.clear();
            assert_eq!(r.getParameterCount(), 0);
        }
    }

    #[test]
    fn host_creates_messages() {
        let app = host_app();
        let r = app.as_com_ref::<IHostApplication>().unwrap();
        let mut iid: TUID = unsafe { std::mem::transmute(IMessage::IID) };
        let mut obj = std::ptr::null_mut();
        assert_eq!(unsafe { r.createInstance(&mut iid, &mut iid, &mut obj) }, kResultOk);
        let msg = unsafe { vst3::ComPtr::from_raw(obj as *mut IMessage) }.unwrap();
        let id = CString::new("hello").unwrap();
        unsafe {
            msg.setMessageID(id.as_ptr());
            assert_eq!(CStr::from_ptr(msg.getMessageID()).to_str().unwrap(), "hello");
            let attrs = ComRef::from_raw(msg.getAttributes()).unwrap();
            let k = CString::new("x").unwrap();
            attrs.setInt(k.as_ptr(), 42);
            let mut v = 0;
            attrs.getInt(k.as_ptr(), &mut v);
            assert_eq!(v, 42);
        }
    }
}
