//! The `clap_host` we hand to plugins and the host extensions we implement.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_void};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::thread::ThreadId;
use std::time::Duration;

use clap_sys::ext::audio_ports::{CLAP_EXT_AUDIO_PORTS, clap_host_audio_ports};
use clap_sys::ext::gui::{CLAP_EXT_GUI, clap_host_gui};
use clap_sys::ext::latency::{CLAP_EXT_LATENCY, clap_host_latency};
use clap_sys::ext::log::{CLAP_EXT_LOG, CLAP_LOG_DEBUG, CLAP_LOG_INFO, CLAP_LOG_WARNING, clap_host_log, clap_log_severity};
use clap_sys::ext::params::{CLAP_EXT_PARAMS, clap_host_params, clap_param_clear_flags, clap_param_rescan_flags};
use clap_sys::ext::state::{CLAP_EXT_STATE, clap_host_state};
use clap_sys::ext::tail::{CLAP_EXT_TAIL, clap_host_tail};
use clap_sys::ext::thread_check::{CLAP_EXT_THREAD_CHECK, clap_host_thread_check};
use clap_sys::ext::timer_support::{CLAP_EXT_TIMER_SUPPORT, clap_host_timer_support, clap_plugin_timer_support};
use clap_sys::host::clap_host;
use clap_sys::id::clap_id;
use clap_sys::plugin::clap_plugin;
use clap_sys::version::CLAP_VERSION;
use parking_lot::Mutex;

use crate::main_thread;
use crate::processor::HostCallbacks;

const HOST_NAME: &CStr = c"AudioGridder";
const HOST_VENDOR: &CStr = c"AudioGridder";
const HOST_URL: &CStr = c"https://audiogridder.com";
const HOST_VERSION: &CStr = c"2.0.0";

/// Shared state between the host callbacks and the instance. Lives in an Arc
/// whose pointer is the `host_data` of the `clap_host`.
pub struct HostData {
    pub host: clap_host,
    pub plugin: AtomicPtr<clap_plugin>,
    pub alive: AtomicBool,
    pub restart_requested: AtomicBool,
    pub flush_requested: AtomicBool,
    pub latency_changed: AtomicBool,
    pub params_changed: AtomicBool,
    pub audio_thread: Mutex<Option<ThreadId>>,
    pub callbacks: Mutex<Option<Arc<dyn HostCallbacks>>>,
    timers: Mutex<HashMap<clap_id, u64>>,
    pub name: Mutex<String>,
}

unsafe impl Send for HostData {}
unsafe impl Sync for HostData {}

impl HostData {
    pub fn new() -> Arc<Self> {
        let data = Arc::new(Self {
            host: clap_host {
                clap_version: CLAP_VERSION,
                host_data: std::ptr::null_mut(),
                name: HOST_NAME.as_ptr(),
                vendor: HOST_VENDOR.as_ptr(),
                url: HOST_URL.as_ptr(),
                version: HOST_VERSION.as_ptr(),
                get_extension: Some(get_extension),
                request_restart: Some(request_restart),
                request_process: Some(request_process),
                request_callback: Some(request_callback),
            },
            plugin: AtomicPtr::new(std::ptr::null_mut()),
            alive: AtomicBool::new(true),
            restart_requested: AtomicBool::new(false),
            flush_requested: AtomicBool::new(false),
            latency_changed: AtomicBool::new(false),
            params_changed: AtomicBool::new(false),
            audio_thread: Mutex::new(None),
            callbacks: Mutex::new(None),
            timers: Mutex::new(HashMap::new()),
            name: Mutex::new(String::new()),
        });
        // host_data must point at the Arc's payload; the Arc is never moved
        // out, so the address is stable.
        let p = Arc::as_ptr(&data) as *mut c_void;
        unsafe {
            let host = &data.host as *const clap_host as *mut clap_host;
            (*host).host_data = p;
        }
        data
    }

    pub fn host_ptr(&self) -> *const clap_host {
        &self.host
    }

    /// Stops callbacks into the plugin (called before it gets destroyed).
    pub fn shutdown(&self) {
        self.alive.store(false, Ordering::SeqCst);
        for (_, t) in self.timers.lock().drain() {
            main_thread::remove_timer(t);
        }
        self.plugin.store(std::ptr::null_mut(), Ordering::SeqCst);
    }

    fn callbacks(&self) -> Option<Arc<dyn HostCallbacks>> {
        self.callbacks.lock().clone()
    }
}

unsafe fn data<'a>(host: *const clap_host) -> Option<&'a HostData> {
    if host.is_null() {
        return None;
    }
    unsafe { ((*host).host_data as *const HostData).as_ref() }
}

/// Upgrades the raw host pointer to an owned Arc (for posting work).
unsafe fn data_arc(host: *const clap_host) -> Option<Arc<HostData>> {
    unsafe {
        let p = (*host).host_data as *const HostData;
        if p.is_null() {
            return None;
        }
        Arc::increment_strong_count(p);
        Some(Arc::from_raw(p))
    }
}

static LOG: clap_host_log = clap_host_log { log: Some(host_log) };
static THREAD_CHECK: clap_host_thread_check =
    clap_host_thread_check { is_main_thread: Some(is_main_thread), is_audio_thread: Some(is_audio_thread) };
static PARAMS: clap_host_params =
    clap_host_params { rescan: Some(params_rescan), clear: Some(params_clear), request_flush: Some(params_request_flush) };
static LATENCY: clap_host_latency = clap_host_latency { changed: Some(latency_changed) };
static TAIL: clap_host_tail = clap_host_tail { changed: Some(tail_changed) };
static STATE: clap_host_state = clap_host_state { mark_dirty: Some(state_mark_dirty) };
static GUI: clap_host_gui = clap_host_gui {
    resize_hints_changed: Some(gui_resize_hints_changed),
    request_resize: Some(gui_request_resize),
    request_show: Some(gui_request_show),
    request_hide: Some(gui_request_hide),
    closed: Some(gui_closed),
};
static TIMER: clap_host_timer_support =
    clap_host_timer_support { register_timer: Some(register_timer), unregister_timer: Some(unregister_timer) };
static AUDIO_PORTS: clap_host_audio_ports =
    clap_host_audio_ports { is_rescan_flag_supported: Some(ports_rescan_supported), rescan: Some(ports_rescan) };

unsafe extern "C" fn get_extension(_host: *const clap_host, id: *const c_char) -> *const c_void {
    if id.is_null() {
        return std::ptr::null();
    }
    let id = unsafe { CStr::from_ptr(id) };
    let p: *const c_void = if id == CLAP_EXT_LOG {
        &LOG as *const _ as _
    } else if id == CLAP_EXT_THREAD_CHECK {
        &THREAD_CHECK as *const _ as _
    } else if id == CLAP_EXT_PARAMS {
        &PARAMS as *const _ as _
    } else if id == CLAP_EXT_LATENCY {
        &LATENCY as *const _ as _
    } else if id == CLAP_EXT_TAIL {
        &TAIL as *const _ as _
    } else if id == CLAP_EXT_STATE {
        &STATE as *const _ as _
    } else if id == CLAP_EXT_GUI {
        &GUI as *const _ as _
    } else if id == CLAP_EXT_TIMER_SUPPORT {
        &TIMER as *const _ as _
    } else if id == CLAP_EXT_AUDIO_PORTS {
        &AUDIO_PORTS as *const _ as _
    } else {
        std::ptr::null()
    };
    p
}

unsafe extern "C" fn request_restart(host: *const clap_host) {
    if let Some(d) = unsafe { data(host) } {
        d.restart_requested.store(true, Ordering::Release);
    }
}

unsafe extern "C" fn request_process(_host: *const clap_host) {
    // we always process, nothing to do
}

unsafe extern "C" fn request_callback(host: *const clap_host) {
    let Some(d) = (unsafe { data_arc(host) }) else { return };
    main_thread::post(move || {
        if !d.alive.load(Ordering::SeqCst) {
            return;
        }
        let p = d.plugin.load(Ordering::SeqCst);
        if let Some(plugin) = unsafe { p.as_ref() } {
            if let Some(f) = plugin.on_main_thread {
                unsafe { f(plugin) };
            }
        }
    });
}

unsafe extern "C" fn host_log(host: *const clap_host, severity: clap_log_severity, msg: *const c_char) {
    let name = unsafe { data(host) }.map(|d| d.name.lock().clone()).unwrap_or_default();
    let msg = unsafe { super::cstr(msg) };
    match severity {
        CLAP_LOG_DEBUG => log::debug!("[{name}] {msg}"),
        CLAP_LOG_INFO => log::info!("[{name}] {msg}"),
        CLAP_LOG_WARNING => log::warn!("[{name}] {msg}"),
        _ => log::error!("[{name}] {msg}"),
    }
}

unsafe extern "C" fn is_main_thread(_host: *const clap_host) -> bool {
    main_thread::is_main_thread()
}

unsafe extern "C" fn is_audio_thread(host: *const clap_host) -> bool {
    unsafe { data(host) }.is_some_and(|d| *d.audio_thread.lock() == Some(std::thread::current().id()))
}

unsafe extern "C" fn params_rescan(host: *const clap_host, _flags: clap_param_rescan_flags) {
    if let Some(d) = unsafe { data(host) } {
        d.params_changed.store(true, Ordering::Release);
    }
}

unsafe extern "C" fn params_clear(_host: *const clap_host, _id: clap_id, _flags: clap_param_clear_flags) {}

unsafe extern "C" fn params_request_flush(host: *const clap_host) {
    if let Some(d) = unsafe { data(host) } {
        d.flush_requested.store(true, Ordering::Release);
    }
}

unsafe extern "C" fn latency_changed(host: *const clap_host) {
    if let Some(d) = unsafe { data(host) } {
        d.latency_changed.store(true, Ordering::Release);
        if let Some(cb) = d.callbacks() {
            cb.latency_changed();
        }
    }
}

unsafe extern "C" fn tail_changed(_host: *const clap_host) {}

unsafe extern "C" fn state_mark_dirty(_host: *const clap_host) {}

unsafe extern "C" fn gui_resize_hints_changed(_host: *const clap_host) {}

unsafe extern "C" fn gui_request_resize(_host: *const clap_host, _w: u32, _h: u32) -> bool {
    // floating windows resize themselves
    true
}

unsafe extern "C" fn gui_request_show(_host: *const clap_host) -> bool {
    true
}

unsafe extern "C" fn gui_request_hide(_host: *const clap_host) -> bool {
    true
}

unsafe extern "C" fn gui_closed(host: *const clap_host, _was_destroyed: bool) {
    if let Some(cb) = unsafe { data(host) }.and_then(|d| d.callbacks()) {
        cb.editor_closed();
    }
}

unsafe extern "C" fn register_timer(host: *const clap_host, period_ms: u32, timer_id: *mut clap_id) -> bool {
    let Some(d) = (unsafe { data_arc(host) }) else { return false };
    if timer_id.is_null() {
        return false;
    }
    let id = {
        let timers = d.timers.lock();
        (0..).find(|i| !timers.contains_key(i)).unwrap()
    };
    let weak = Arc::downgrade(&d);
    let t = main_thread::add_timer(Duration::from_millis(period_ms as u64), move || {
        let Some(d) = weak.upgrade() else { return };
        if !d.alive.load(Ordering::SeqCst) {
            return;
        }
        let p = d.plugin.load(Ordering::SeqCst);
        let Some(plugin) = (unsafe { p.as_ref() }) else { return };
        let Some(get_ext) = plugin.get_extension else { return };
        let ext = unsafe { get_ext(plugin, CLAP_EXT_TIMER_SUPPORT.as_ptr()) } as *const clap_plugin_timer_support;
        if let Some(on_timer) = unsafe { ext.as_ref() }.and_then(|e| e.on_timer) {
            unsafe { on_timer(plugin, id) };
        }
    });
    d.timers.lock().insert(id, t);
    unsafe { *timer_id = id };
    true
}

unsafe extern "C" fn unregister_timer(host: *const clap_host, timer_id: clap_id) -> bool {
    let Some(d) = (unsafe { data(host) }) else { return false };
    match d.timers.lock().remove(&timer_id) {
        Some(t) => main_thread::remove_timer(t),
        None => false,
    }
}

unsafe extern "C" fn ports_rescan_supported(_host: *const clap_host, _flag: u32) -> bool {
    false
}

unsafe extern "C" fn ports_rescan(host: *const clap_host, _flags: u32) {
    if let Some(d) = unsafe { data(host) } {
        d.restart_requested.store(true, Ordering::Release);
    }
}
