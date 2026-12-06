//! Plugin editor windows.
//!
//! On Linux the plugin view is embedded into a top level X11 window created
//! by the host (`X11EmbedWindowID`). The frame object also implements
//! `Linux::IRunLoop`: plugins register their file descriptors and timers
//! there, and a main thread timer dispatches them together with the events
//! of the host window (close, resize).

#[cfg(target_os = "linux")]
pub use linux::{Editor, show, supported};

#[cfg(not(target_os = "linux"))]
mod other {
    use super::super::Vst3Instance;

    pub struct Editor;

    pub fn supported() -> bool {
        false
    }

    pub fn show(_inst: &mut Vst3Instance, _x: i32, _y: i32) -> Result<(), String> {
        Err("VST3 editors are only supported on Linux for now".into())
    }
}

#[cfg(not(target_os = "linux"))]
pub use other::{Editor, show, supported};

#[cfg(target_os = "linux")]
mod linux {
    #![allow(non_snake_case)]

    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use parking_lot::Mutex;
    use vst3::Steinberg::Linux::*;
    use vst3::Steinberg::Vst::IEditControllerTrait;
    use vst3::Steinberg::*;
    use vst3::{Class, ComPtr, ComRef, ComWrapper};
    use x11rb::connection::Connection;
    use x11rb::protocol::Event;
    use x11rb::protocol::xproto::{
        AtomEnum, ConfigureWindowAux, ConnectionExt, CreateWindowAux, EventMask, PropMode, StackMode, WindowClass,
    };
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::super::Vst3Instance;
    use super::super::host::Shared;
    use super::super::instance::SendCom;
    use crate::main_thread;

    pub fn supported() -> bool {
        std::env::var_os("DISPLAY").is_some()
    }

    struct TimerEntry {
        handler: SendCom<ITimerHandler>,
        interval: Duration,
        next: Instant,
    }

    /// `IPlugFrame` + `IRunLoop` given to the view.
    pub struct PlugFrame {
        conn: Arc<RustConnection>,
        window: u32,
        handlers: Mutex<Vec<(SendCom<IEventHandler>, i32)>>,
        timers: Mutex<Vec<TimerEntry>>,
    }

    impl Class for PlugFrame {
        type Interfaces = (IPlugFrame, IRunLoop);
    }

    impl IPlugFrameTrait for PlugFrame {
        unsafe fn resizeView(&self, view: *mut IPlugView, size: *mut ViewRect) -> tresult {
            let (Some(view), false) = (unsafe { ComRef::from_raw(view) }, size.is_null()) else { return kInvalidArgument };
            let r = unsafe { *size };
            let (w, h) = ((r.right - r.left).max(1) as u32, (r.bottom - r.top).max(1) as u32);
            let _ = self.conn.configure_window(self.window, &ConfigureWindowAux::new().width(w).height(h));
            let _ = self.conn.flush();
            unsafe { view.onSize(size) };
            kResultTrue
        }
    }

    impl IRunLoopTrait for PlugFrame {
        unsafe fn registerEventHandler(&self, handler: *mut IEventHandler, fd: FileDescriptor) -> tresult {
            match unsafe { ComRef::from_raw(handler) } {
                Some(h) => {
                    self.handlers.lock().push((SendCom(h.to_com_ptr()), fd));
                    kResultTrue
                }
                None => kInvalidArgument,
            }
        }

        unsafe fn unregisterEventHandler(&self, handler: *mut IEventHandler) -> tresult {
            self.handlers.lock().retain(|(h, _)| h.0.as_ptr() != handler);
            kResultTrue
        }

        unsafe fn registerTimer(&self, handler: *mut ITimerHandler, ms: TimerInterval) -> tresult {
            match unsafe { ComRef::from_raw(handler) } {
                Some(h) => {
                    let interval = Duration::from_millis(ms.max(1));
                    self.timers.lock().push(TimerEntry { handler: SendCom(h.to_com_ptr()), interval, next: Instant::now() + interval });
                    kResultTrue
                }
                None => kInvalidArgument,
            }
        }

        unsafe fn unregisterTimer(&self, handler: *mut ITimerHandler) -> tresult {
            self.timers.lock().retain(|t| t.handler.0.as_ptr() != handler);
            kResultTrue
        }
    }

    impl PlugFrame {
        /// Dispatches ready file descriptors and due timers.
        fn run_once(&self) {
            let handlers: Vec<(ComPtr<IEventHandler>, i32)> = self.handlers.lock().iter().map(|(h, fd)| (h.0.clone(), *fd)).collect();
            if !handlers.is_empty() {
                let mut fds: Vec<libc::pollfd> =
                    handlers.iter().map(|(_, fd)| libc::pollfd { fd: *fd, events: libc::POLLIN, revents: 0 }).collect();
                let n = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, 0) };
                if n > 0 {
                    for (p, (h, fd)) in fds.iter().zip(&handlers) {
                        if p.revents != 0 {
                            unsafe { h.onFDIsSet(*fd) };
                        }
                    }
                }
            }
            let now = Instant::now();
            let due: Vec<ComPtr<ITimerHandler>> = {
                let mut t = self.timers.lock();
                t.iter_mut()
                    .filter(|e| e.next <= now)
                    .map(|e| {
                        e.next = now + e.interval;
                        e.handler.0.clone()
                    })
                    .collect()
            };
            for h in due {
                unsafe { h.onTimer() };
            }
        }
    }

    struct Inner {
        conn: Arc<RustConnection>,
        window: u32,
        delete_atom: u32,
        parts: Mutex<Option<SendCom<IPlugView>>>,
        frame: ComWrapper<PlugFrame>,
        shared: Arc<Shared>,
    }

    impl Inner {
        fn teardown(&self) {
            if let Some(view) = self.parts.lock().take() {
                unsafe {
                    view.0.setFrame(std::ptr::null_mut());
                    view.0.removed();
                }
                drop(view);
                self.frame.handlers.lock().clear();
                self.frame.timers.lock().clear();
                let _ = self.conn.destroy_window(self.window);
                let _ = self.conn.flush();
            }
        }

        fn is_open(&self) -> bool {
            self.parts.lock().is_some()
        }

        fn tick(&self) {
            if !self.is_open() {
                return;
            }
            self.frame.run_once();
            while let Ok(Some(ev)) = self.conn.poll_for_event() {
                match ev {
                    Event::ClientMessage(m) if m.window == self.window && m.data.as_data32()[0] == self.delete_atom => {
                        self.teardown();
                        if let Some(cb) = self.shared.callbacks.lock().clone() {
                            cb.editor_closed();
                        }
                        return;
                    }
                    Event::ConfigureNotify(c) if c.window == self.window => {
                        let view = self.parts.lock().as_ref().map(|v| v.0.clone());
                        if let Some(view) = view {
                            if unsafe { view.canResize() } == kResultTrue {
                                let mut r = ViewRect { left: 0, top: 0, right: c.width as i32, bottom: c.height as i32 };
                                unsafe {
                                    view.checkSizeConstraint(&mut r);
                                    view.onSize(&mut r);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    // Only used on the plugin main thread.
    unsafe impl Send for Inner {}
    unsafe impl Sync for Inner {}

    pub struct Editor {
        inner: Arc<Inner>,
        timer: u64,
    }

    impl Editor {
        fn raise(&self) {
            let c = &self.inner.conn;
            let _ = c.map_window(self.inner.window);
            let _ = c.configure_window(self.inner.window, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE));
            let _ = c.flush();
        }
    }

    impl Drop for Editor {
        fn drop(&mut self) {
            main_thread::remove_timer(self.timer);
            self.inner.teardown();
        }
    }

    fn intern(conn: &RustConnection, name: &str) -> Result<u32, String> {
        Ok(conn.intern_atom(false, name.as_bytes()).map_err(|e| e.to_string())?.reply().map_err(|e| e.to_string())?.atom)
    }

    /// Fixes the window size when the view cannot be resized
    /// (`WM_NORMAL_HINTS` with min = max size).
    fn set_fixed_size(conn: &RustConnection, window: u32, w: u32, h: u32) {
        const P_MIN_SIZE: u32 = 16;
        const P_MAX_SIZE: u32 = 32;
        let mut hints = [0u32; 18];
        hints[0] = P_MIN_SIZE | P_MAX_SIZE;
        hints[5] = w;
        hints[6] = h;
        hints[7] = w;
        hints[8] = h;
        let _ = conn.change_property32(PropMode::REPLACE, window, AtomEnum::WM_NORMAL_HINTS, AtomEnum::WM_SIZE_HINTS, &hints);
    }

    pub fn show(inst: &mut Vst3Instance, x: i32, y: i32) -> Result<(), String> {
        if let Some(e) = &inst.editor {
            if e.inner.is_open() {
                e.raise();
                return Ok(());
            }
        }
        inst.editor = None;
        let ctrl = inst.controller().ok_or("plugin has no edit controller")?.clone();
        let view = unsafe { ComPtr::from_raw(ctrl.createView(vst3::Steinberg::Vst::ViewType::kEditor)) }.ok_or("plugin has no editor")?;
        if unsafe { view.isPlatformTypeSupported(kPlatformTypeX11EmbedWindowID) } != kResultTrue {
            return Err("the editor does not support X11 embedding".into());
        }
        let mut rect = ViewRect { left: 0, top: 0, right: 400, bottom: 300 };
        unsafe { view.getSize(&mut rect) };
        let (w, h) = ((rect.right - rect.left).max(50) as u32, (rect.bottom - rect.top).max(50) as u32);

        let (conn, screen) = x11rb::connect(None).map_err(|e| format!("cannot connect to the X server: {e}"))?;
        let conn = Arc::new(conn);
        let root = conn.setup().roots[screen].root;
        let window = conn.generate_id().map_err(|e| e.to_string())?;
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            window,
            root,
            x.max(0) as i16,
            y.max(0) as i16,
            w as u16,
            h as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
        )
        .map_err(|e| e.to_string())?;
        let title = format!("{} - AudioGridder", inst.name_str());
        let _ = conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_NAME, AtomEnum::STRING, title.as_bytes());
        if let Ok(utf8) = intern(&conn, "UTF8_STRING") {
            if let Ok(net_name) = intern(&conn, "_NET_WM_NAME") {
                let _ = conn.change_property8(PropMode::REPLACE, window, net_name, utf8, title.as_bytes());
            }
        }
        let _ = conn.change_property8(PropMode::REPLACE, window, AtomEnum::WM_CLASS, AtomEnum::STRING, b"audiogridder\0AudioGridder\0");
        let protocols = intern(&conn, "WM_PROTOCOLS")?;
        let delete_atom = intern(&conn, "WM_DELETE_WINDOW")?;
        let _ = conn.change_property32(PropMode::REPLACE, window, protocols, AtomEnum::ATOM, &[delete_atom]);
        if unsafe { view.canResize() } != kResultTrue {
            set_fixed_size(&conn, window, w, h);
        }
        conn.map_window(window).map_err(|e| e.to_string())?;
        conn.flush().map_err(|e| e.to_string())?;

        let frame = ComWrapper::new(PlugFrame { conn: conn.clone(), window, handlers: Mutex::new(vec![]), timers: Mutex::new(vec![]) });
        unsafe {
            if let Some(f) = frame.as_com_ref::<IPlugFrame>() {
                view.setFrame(f.as_ptr());
            }
            if view.attached(window as usize as *mut std::ffi::c_void, kPlatformTypeX11EmbedWindowID) != kResultOk {
                view.setFrame(std::ptr::null_mut());
                let _ = conn.destroy_window(window);
                let _ = conn.flush();
                return Err("the editor could not be attached".into());
            }
        }
        let inner =
            Arc::new(Inner { conn, window, delete_atom, parts: Mutex::new(Some(SendCom(view))), frame, shared: inst.shared_ref().clone() });
        let i2 = inner.clone();
        let timer = main_thread::add_timer(Duration::from_millis(10), move || i2.tick());
        inst.editor = Some(Editor { inner, timer });
        Ok(())
    }
}
