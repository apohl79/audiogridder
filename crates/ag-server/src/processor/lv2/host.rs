//! Host features given to LV2 plugins: URID map, log, worker, state.

use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use parking_lot::{Condvar, Mutex};
use serde::{Deserialize, Serialize};

use super::ffi::*;

// ---------------------------------------------------------------------------
// URID map (process wide)

#[derive(Default)]
struct Urids {
    ids: HashMap<String, u32>,
    uris: Vec<CString>,
}

static URIDS: Mutex<Option<Urids>> = Mutex::new(None);

pub fn map(uri: &str) -> u32 {
    let mut g = URIDS.lock();
    let u = g.get_or_insert_with(Urids::default);
    if let Some(id) = u.ids.get(uri) {
        return *id;
    }
    u.uris.push(CString::new(uri).unwrap_or_default());
    let id = u.uris.len() as u32;
    u.ids.insert(uri.to_string(), id);
    id
}

pub fn unmap(id: u32) -> Option<String> {
    let g = URIDS.lock();
    g.as_ref()?.uris.get(id.checked_sub(1)? as usize).map(|c| c.to_string_lossy().into_owned())
}

unsafe extern "C" fn map_cb(_h: *mut c_void, uri: *const c_char) -> LV2_URID {
    if uri.is_null() {
        return 0;
    }
    map(&unsafe { CStr::from_ptr(uri) }.to_string_lossy())
}

unsafe extern "C" fn unmap_cb(_h: *mut c_void, id: LV2_URID) -> *const c_char {
    let g = URIDS.lock();
    // the CString buffers never move or get freed
    g.as_ref().and_then(|u| u.uris.get(id.wrapping_sub(1) as usize)).map(|c| c.as_ptr()).unwrap_or(std::ptr::null())
}

struct SyncBox<T>(T);
unsafe impl<T> Sync for SyncBox<T> {}

static URID_MAP: SyncBox<LV2_URID_Map> = SyncBox(LV2_URID_Map { handle: std::ptr::null_mut(), map: map_cb });
static URID_UNMAP: SyncBox<LV2_URID_Unmap> = SyncBox(LV2_URID_Unmap { handle: std::ptr::null_mut(), unmap: unmap_cb });

// ---------------------------------------------------------------------------
// log

unsafe fn log_msg(type_: LV2_URID, fmt: *const c_char) -> i32 {
    if fmt.is_null() {
        return 0;
    }
    let msg = unsafe { CStr::from_ptr(fmt) }.to_string_lossy();
    let msg = msg.trim_end();
    match unmap(type_).as_deref().and_then(|t| t.rsplit('#').next().map(str::to_string)).as_deref() {
        Some("Error") => log::error!("lv2: {msg}"),
        Some("Warning") => log::warn!("lv2: {msg}"),
        Some("Trace") => log::trace!("lv2: {msg}"),
        _ => log::info!("lv2: {msg}"),
    }
    msg.len() as i32
}

unsafe extern "C" fn log_printf(_h: *mut c_void, type_: LV2_URID, fmt: *const c_char) -> i32 {
    unsafe { log_msg(type_, fmt) }
}

unsafe extern "C" fn log_vprintf(_h: *mut c_void, type_: LV2_URID, fmt: *const c_char, _ap: *mut c_void) -> i32 {
    unsafe { log_msg(type_, fmt) }
}

static LOG: SyncBox<LV2_Log_Log> = SyncBox(LV2_Log_Log { handle: std::ptr::null_mut(), printf: log_printf, vprintf: log_vprintf });

// ---------------------------------------------------------------------------
// state paths: absolute paths are kept as they are

unsafe extern "C" fn abstract_path(_h: *mut c_void, p: *const c_char) -> *mut c_char {
    if p.is_null() {
        return std::ptr::null_mut();
    }
    unsafe { CStr::from_ptr(p) }.to_owned().into_raw()
}

unsafe extern "C" fn free_path(_h: *mut c_void, p: *mut c_char) {
    if !p.is_null() {
        drop(unsafe { CString::from_raw(p) });
    }
}

static MAP_PATH: SyncBox<LV2_State_Map_Path> =
    SyncBox(LV2_State_Map_Path { handle: std::ptr::null_mut(), abstract_path, absolute_path: abstract_path });
static FREE_PATH: SyncBox<LV2_State_Free_Path> = SyncBox(LV2_State_Free_Path { handle: std::ptr::null_mut(), free_path });

// ---------------------------------------------------------------------------
// worker

#[derive(Default)]
pub struct WorkerShared {
    requests: Mutex<VecDeque<Vec<u8>>>,
    responses: Mutex<VecDeque<Vec<u8>>>,
    cv: Condvar,
    stop: AtomicBool,
}

unsafe extern "C" fn schedule_work(h: *mut c_void, size: u32, data: *const c_void) -> LV2_Worker_Status {
    let w = unsafe { &*(h as *const WorkerShared) };
    let body = if data.is_null() { Vec::new() } else { unsafe { std::slice::from_raw_parts(data as *const u8, size as usize) }.to_vec() };
    let mut q = w.requests.lock();
    q.push_back(body);
    w.cv.notify_one();
    LV2_WORKER_SUCCESS
}

unsafe extern "C" fn respond(h: *mut c_void, size: u32, data: *const c_void) -> LV2_Worker_Status {
    let w = unsafe { &*(h as *const WorkerShared) };
    let body = if data.is_null() { Vec::new() } else { unsafe { std::slice::from_raw_parts(data as *const u8, size as usize) }.to_vec() };
    w.responses.lock().push_back(body);
    LV2_WORKER_SUCCESS
}

struct SendPtr<T>(T);
unsafe impl<T> Send for SendPtr<T> {}

pub struct Worker {
    pub shared: Arc<WorkerShared>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    pub fn new() -> Self {
        Self { shared: Arc::new(WorkerShared::default()), thread: None }
    }

    /// Starts the thread that runs `work()` for the instance.
    pub fn start(&mut self, iface: *const LV2_Worker_Interface, instance: LV2_Handle) {
        self.stop();
        self.shared.stop.store(false, Ordering::SeqCst);
        let shared = self.shared.clone();
        let ctx = SendPtr((iface, instance));
        self.thread = Some(
            std::thread::Builder::new()
                .name("lv2-worker".into())
                .spawn(move || {
                    let ctx = ctx;
                    let (iface, instance) = ctx.0;
                    let Some(work) = (unsafe { iface.as_ref() }).and_then(|i| i.work) else { return };
                    loop {
                        let job = {
                            let mut q = shared.requests.lock();
                            loop {
                                if shared.stop.load(Ordering::SeqCst) {
                                    return;
                                }
                                if let Some(j) = q.pop_front() {
                                    break j;
                                }
                                shared.cv.wait(&mut q);
                            }
                        };
                        let h = Arc::as_ptr(&shared) as *mut c_void;
                        unsafe { work(instance, respond, h, job.len() as u32, job.as_ptr() as *const c_void) };
                    }
                })
                .expect("spawn lv2 worker"),
        );
    }

    pub fn stop(&mut self) {
        if let Some(t) = self.thread.take() {
            {
                // under the queue lock, or the wakeup can be lost
                let _q = self.shared.requests.lock();
                self.shared.stop.store(true, Ordering::SeqCst);
                self.shared.cv.notify_all();
            }
            let _ = t.join();
        }
        self.shared.requests.lock().clear();
        self.shared.responses.lock().clear();
    }

    /// Delivers the responses to the plugin (audio thread, before run()).
    ///
    /// # Safety
    /// `iface`/`instance` must be valid.
    pub unsafe fn deliver(&self, iface: *const LV2_Worker_Interface, instance: LV2_Handle) {
        let Some(wr) = (unsafe { iface.as_ref() }).and_then(|i| i.work_response) else { return };
        if let Some(mut q) = self.shared.responses.try_lock() {
            while let Some(r) = q.pop_front() {
                unsafe { wr(instance, r.len() as u32, r.as_ptr() as *const c_void) };
            }
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------------------------------------------------------------------------
// features

/// Owns everything the feature array points to.
pub struct Features {
    options: Vec<LV2_Options_Option>,
    option_values: Box<[i32; 4]>,
    sample_rate: Box<f32>,
    schedule: Box<LV2_Worker_Schedule>,
    features: Vec<LV2_Feature>,
    uris: Vec<CString>,
    ptrs: Vec<*const LV2_Feature>,
}

/// Features the host provides (and so the plugin may require).
pub const SUPPORTED: &[&str] = &[
    uri::URID_MAP,
    uri::URID_UNMAP,
    uri::OPTIONS,
    uri::BOUNDED_BLOCK,
    uri::WORKER_SCHEDULE,
    uri::LOG,
    uri::IN_PLACE_BROKEN,
    uri::IS_LIVE,
    uri::HARD_RT,
];

impl Features {
    pub fn new(sample_rate: f64, max_block: usize, worker: &Arc<WorkerShared>) -> Box<Self> {
        let mut f = Box::new(Self {
            options: Vec::new(),
            option_values: Box::new([1, max_block as i32, max_block as i32, 32768]),
            sample_rate: Box::new(sample_rate as f32),
            schedule: Box::new(LV2_Worker_Schedule { handle: Arc::as_ptr(worker) as *mut c_void, schedule_work }),
            features: Vec::new(),
            uris: Vec::new(),
            ptrs: Vec::new(),
        });
        let int = map(&format!("{}Int", uri::ATOM));
        let float = map(&format!("{}Float", uri::ATOM));
        let v = f.option_values.as_ptr();
        let opt = |key: &str, ty: u32, size: u32, value: *const c_void| LV2_Options_Option {
            context: 0,
            subject: 0,
            key: map(key),
            size,
            type_: ty,
            value,
        };
        f.options = vec![
            opt(uri::MIN_BLOCK, int, 4, v as *const c_void),
            opt(uri::MAX_BLOCK, int, 4, unsafe { v.add(1) } as *const c_void),
            opt(uri::NOMINAL_BLOCK, int, 4, unsafe { v.add(2) } as *const c_void),
            opt(uri::SEQUENCE_SIZE, int, 4, unsafe { v.add(3) } as *const c_void),
            opt(uri::SAMPLE_RATE, float, 4, &*f.sample_rate as *const f32 as *const c_void),
            LV2_Options_Option { context: 0, subject: 0, key: 0, size: 0, type_: 0, value: std::ptr::null() },
        ];
        let entries: Vec<(&str, *mut c_void)> = vec![
            (uri::URID_MAP, &URID_MAP.0 as *const _ as *mut c_void),
            (uri::URID_UNMAP, &URID_UNMAP.0 as *const _ as *mut c_void),
            (uri::OPTIONS, f.options.as_ptr() as *mut c_void),
            (uri::BOUNDED_BLOCK, std::ptr::null_mut()),
            (uri::WORKER_SCHEDULE, &*f.schedule as *const _ as *mut c_void),
            (uri::LOG, &LOG.0 as *const _ as *mut c_void),
        ];
        f.uris = entries.iter().map(|(u, _)| CString::new(*u).unwrap()).collect();
        f.features = entries.iter().zip(&f.uris).map(|((_, d), u)| LV2_Feature { uri: u.as_ptr(), data: *d }).collect();
        f.ptrs = f.features.iter().map(|x| x as *const LV2_Feature).chain(std::iter::once(std::ptr::null())).collect();
        f
    }

    pub fn as_ptr(&self) -> *const *const LV2_Feature {
        self.ptrs.as_ptr()
    }
}

/// Features passed to state save/restore.
pub struct StateFeatures {
    _uris: Vec<CString>,
    _features: Vec<LV2_Feature>,
    ptrs: Vec<*const LV2_Feature>,
}

impl StateFeatures {
    pub fn new() -> Self {
        let entries: Vec<(&str, *mut c_void)> = vec![
            (uri::STATE_MAP_PATH, &MAP_PATH.0 as *const _ as *mut c_void),
            (uri::STATE_FREE_PATH, &FREE_PATH.0 as *const _ as *mut c_void),
            (uri::URID_MAP, &URID_MAP.0 as *const _ as *mut c_void),
            (uri::LOG, &LOG.0 as *const _ as *mut c_void),
        ];
        let uris: Vec<CString> = entries.iter().map(|(u, _)| CString::new(*u).unwrap()).collect();
        let features: Vec<LV2_Feature> = entries.iter().zip(&uris).map(|((_, d), u)| LV2_Feature { uri: u.as_ptr(), data: *d }).collect();
        let ptrs = features.iter().map(|x| x as *const LV2_Feature).chain(std::iter::once(std::ptr::null())).collect();
        Self { _uris: uris, _features: features, ptrs }
    }

    pub fn as_ptr(&self) -> *const *const LV2_Feature {
        self.ptrs.as_ptr()
    }
}

// ---------------------------------------------------------------------------
// state

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StateProp {
    pub key: String,
    #[serde(rename = "type")]
    pub type_: String,
    pub flags: u32,
    #[serde(with = "b64")]
    pub value: Vec<u8>,
}

/// Saved state: control port values (by symbol) and plugin properties.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub ports: std::collections::BTreeMap<String, f32>,
    pub props: Vec<StateProp>,
}

mod b64 {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let s = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD.decode(s).map_err(serde::de::Error::custom)
    }
}

pub unsafe extern "C" fn store_cb(h: *mut c_void, key: u32, value: *const c_void, size: usize, type_: u32, flags: u32) -> LV2_State_Status {
    let props = unsafe { &mut *(h as *mut Vec<StateProp>) };
    let (Some(key), Some(type_)) = (unmap(key), unmap(type_)) else { return LV2_STATE_ERR_UNKNOWN };
    let value = if value.is_null() { Vec::new() } else { unsafe { std::slice::from_raw_parts(value as *const u8, size) }.to_vec() };
    props.retain(|p| p.key != key);
    props.push(StateProp { key, type_, flags, value });
    LV2_STATE_SUCCESS
}

pub unsafe extern "C" fn retrieve_cb(h: *mut c_void, key: u32, size: *mut usize, type_: *mut u32, flags: *mut u32) -> *const c_void {
    let props = unsafe { &*(h as *const Vec<StateProp>) };
    let Some(key) = unmap(key) else { return std::ptr::null() };
    match props.iter().find(|p| p.key == key) {
        Some(p) => unsafe {
            if !size.is_null() {
                *size = p.value.len();
            }
            if !type_.is_null() {
                *type_ = map(&p.type_);
            }
            if !flags.is_null() {
                *flags = p.flags;
            }
            p.value.as_ptr() as *const c_void
        },
        None => std::ptr::null(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urids_are_stable() {
        let a = map("urn:ag:test#a");
        assert_eq!(map("urn:ag:test#a"), a);
        assert_ne!(map("urn:ag:test#b"), a);
        assert_eq!(unmap(a).as_deref(), Some("urn:ag:test#a"));
        let c = CString::new("urn:ag:test#a").unwrap();
        assert_eq!(unsafe { map_cb(std::ptr::null_mut(), c.as_ptr()) }, a);
        assert_eq!(unsafe { CStr::from_ptr(unmap_cb(std::ptr::null_mut(), a)) }.to_str().unwrap(), "urn:ag:test#a");
        assert!(unsafe { unmap_cb(std::ptr::null_mut(), 0) }.is_null());
    }

    #[test]
    fn state_store_and_retrieve() {
        let mut props: Vec<StateProp> = Vec::new();
        let (k, t) = (map("urn:ag:test#key"), map("urn:ag:test#type"));
        let data = [1u8, 2, 3];
        unsafe { store_cb(&mut props as *mut _ as *mut c_void, k, data.as_ptr() as *const c_void, 3, t, LV2_STATE_IS_POD) };
        let state = State { ports: [("gain".to_string(), 0.5)].into(), props };
        let json = serde_json::to_vec(&state).unwrap();
        let back: State = serde_json::from_slice(&json).unwrap();
        assert_eq!(back, state);
        let (mut size, mut ty, mut flags) = (0, 0, 0);
        let p = unsafe { retrieve_cb(&back.props as *const _ as *mut c_void, k, &mut size, &mut ty, &mut flags) };
        assert_eq!(unsafe { std::slice::from_raw_parts(p as *const u8, size) }, &data);
        assert_eq!((ty, flags), (t, LV2_STATE_IS_POD));
    }

    #[test]
    fn worker_runs_jobs() {
        let mut w = Worker::new();
        unsafe extern "C" fn work(
            _i: LV2_Handle,
            respond: LV2_Worker_Respond_Function,
            h: *mut c_void,
            size: u32,
            data: *const c_void,
        ) -> LV2_Worker_Status {
            let mut v = unsafe { std::slice::from_raw_parts(data as *const u8, size as usize) }.to_vec();
            v.reverse();
            unsafe { respond(h, v.len() as u32, v.as_ptr() as *const c_void) }
        }
        let iface = LV2_Worker_Interface { work: Some(work), work_response: None, end_run: None };
        w.start(&iface, std::ptr::null_mut());
        unsafe { schedule_work(Arc::as_ptr(&w.shared) as *mut c_void, 3, b"abc".as_ptr() as *const c_void) };
        let t = std::time::Instant::now();
        while w.shared.responses.lock().is_empty() {
            assert!(t.elapsed().as_secs() < 5);
            std::thread::yield_now();
        }
        assert_eq!(w.shared.responses.lock().pop_front().unwrap(), b"cba");
        w.stop();
    }
}
