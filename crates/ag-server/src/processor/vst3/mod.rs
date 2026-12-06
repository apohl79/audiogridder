//! VST3 plugin hosting.

// VST3 enums are `c_int` on Windows and `c_uint` elsewhere: the casts are
// only redundant on some platforms.
#![allow(clippy::unnecessary_cast)]

mod editor;
mod host;
mod instance;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use ag_protocol::types::PluginDescription;
use parking_lot::{Mutex, RwLock};
use vst3::Steinberg::*;
use vst3::{ComPtr, ComWrapper};

pub use instance::Vst3Instance;

use super::{PluginFactory, PluginInstance};
use crate::main_thread;
use host::{HostApp, cstring};

pub const FORMAT: &str = "VST3";
pub const ID_PREFIX: &str = "vst3:";
const AUDIO_MODULE_CLASS: &str = "Audio Module Class";

/// A loaded `.vst3` module. Shared by all instances created from it and
/// unloaded (on the main thread) when the last one is gone.
pub struct Vst3Module {
    path: PathBuf,
    factory: Option<ComPtr<IPluginFactory>>,
    host: ComWrapper<HostApp>,
    exit: Option<unsafe extern "system" fn() -> bool>,
    lib: Option<libloading::Library>,
}

// The factory is only used on the plugin main thread.
unsafe impl Send for Vst3Module {}
unsafe impl Sync for Vst3Module {}

static MODULES: Mutex<Option<HashMap<PathBuf, Weak<Vst3Module>>>> = Mutex::new(None);

/// Path of the shared library inside a bundle.
fn binary_path(path: &Path) -> Result<PathBuf, String> {
    if !path.is_dir() {
        // single file module (older Windows/Linux layout)
        return Ok(path.to_path_buf());
    }
    let stem = path.file_stem().ok_or("invalid bundle name")?.to_string_lossy().into_owned();
    let contents = path.join("Contents");
    #[cfg(target_os = "linux")]
    let p = contents.join(format!("{}-linux", std::env::consts::ARCH)).join(format!("{stem}.so"));
    #[cfg(windows)]
    let p = contents.join(if cfg!(target_arch = "aarch64") { "arm64-win" } else { "x86_64-win" }).join(format!("{stem}.vst3"));
    #[cfg(target_os = "macos")]
    let p = contents.join("MacOS").join(&stem);
    if p.exists() { Ok(p) } else { Err(format!("no binary for this platform in bundle ({})", p.display())) }
}

impl Vst3Module {
    pub fn load(path: &Path) -> Result<Arc<Self>, String> {
        let mut guard = MODULES.lock();
        let mods = guard.get_or_insert_with(HashMap::new);
        if let Some(m) = mods.get(path).and_then(|w| w.upgrade()) {
            return Ok(m);
        }
        let p = path.to_path_buf();
        let m = Arc::new(main_thread::run(move || Self::load_on_main(&p))?);
        mods.insert(path.to_path_buf(), Arc::downgrade(&m));
        Ok(m)
    }

    #[cfg(target_os = "macos")]
    fn load_on_main(_path: &Path) -> Result<Self, String> {
        // bundleEntry needs a CFBundleRef
        Err("VST3 hosting is not implemented on macOS yet".into())
    }

    #[cfg(not(target_os = "macos"))]
    fn load_on_main(path: &Path) -> Result<Self, String> {
        let bin = binary_path(path)?;
        #[cfg(unix)]
        let (lib, handle) = {
            use libloading::os::unix::{Library, RTLD_LOCAL, RTLD_NOW};
            let l = unsafe { Library::open(Some(&bin), RTLD_NOW | RTLD_LOCAL) }.map_err(|e| format!("dlopen: {e}"))?;
            let h = l.into_raw();
            (libloading::Library::from(unsafe { Library::from_raw(h) }), h)
        };
        #[cfg(windows)]
        let (lib, handle) =
            (unsafe { libloading::Library::new(&bin) }.map_err(|e| format!("LoadLibrary: {e}"))?, std::ptr::null_mut::<std::ffi::c_void>());

        unsafe {
            #[cfg(target_os = "linux")]
            let (entry, exit) = (
                lib.get::<unsafe extern "system" fn(*mut std::ffi::c_void) -> bool>(b"ModuleEntry\0").ok().map(|s| *s),
                lib.get::<unsafe extern "system" fn() -> bool>(b"ModuleExit\0").ok().map(|s| *s),
            );
            #[cfg(windows)]
            let (entry, exit) = (
                lib.get::<unsafe extern "system" fn() -> bool>(b"InitDll\0").ok().map(|s| *s),
                lib.get::<unsafe extern "system" fn() -> bool>(b"ExitDll\0").ok().map(|s| *s),
            );
            if let Some(entry) = entry {
                #[cfg(target_os = "linux")]
                let ok = entry(handle);
                #[cfg(windows)]
                let ok = {
                    let _ = handle;
                    entry()
                };
                if !ok {
                    return Err("module entry failed".into());
                }
            }
            let get = lib
                .get::<unsafe extern "system" fn() -> *mut IPluginFactory>(b"GetPluginFactory\0")
                .map_err(|e| format!("no GetPluginFactory symbol: {e}"))?;
            let factory = ComPtr::from_raw(get()).ok_or("GetPluginFactory returned null")?;
            let host = host::host_app();
            if let Some(f3) = factory.cast::<IPluginFactory3>() {
                if let Some(h) = host.as_com_ref::<Vst::IHostApplication>() {
                    f3.setHostContext(h.as_ptr() as *mut FUnknown);
                }
            }
            Ok(Self { path: path.to_path_buf(), factory: Some(factory), host, exit, lib: Some(lib) })
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn factory(&self) -> &ComPtr<IPluginFactory> {
        self.factory.as_ref().expect("factory is set until drop")
    }

    pub(crate) fn host(&self) -> &ComWrapper<HostApp> {
        &self.host
    }

    /// Audio processor classes of the module.
    pub fn classes(&self) -> Vec<ClassInfo> {
        let f = self.factory();
        let f2 = f.cast::<IPluginFactory2>();
        let mut fi: PFactoryInfo = unsafe { std::mem::zeroed() };
        let factory_vendor = if unsafe { f.getFactoryInfo(&mut fi) } == kResultOk { cstring(&fi.vendor) } else { String::new() };
        let n = unsafe { f.countClasses() };
        let mut out = Vec::new();
        for i in 0..n {
            let mut c = ClassInfo::default();
            let mut info2: PClassInfo2 = unsafe { std::mem::zeroed() };
            if f2.as_ref().is_some_and(|f2| unsafe { f2.getClassInfo2(i, &mut info2) } == kResultOk) {
                c.cid = info2.cid;
                c.category = cstring(&info2.category);
                c.name = cstring(&info2.name);
                c.sub_categories = cstring(&info2.subCategories);
                c.vendor = cstring(&info2.vendor);
                c.version = cstring(&info2.version);
            } else {
                let mut info: PClassInfo = unsafe { std::mem::zeroed() };
                if unsafe { f.getClassInfo(i, &mut info) } != kResultOk {
                    continue;
                }
                c.cid = info.cid;
                c.category = cstring(&info.category);
                c.name = cstring(&info.name);
            }
            if c.vendor.is_empty() {
                c.vendor = factory_vendor.clone();
            }
            if c.category == AUDIO_MODULE_CLASS {
                out.push(c);
            }
        }
        out
    }
}

impl Drop for Vst3Module {
    fn drop(&mut self) {
        let factory = self.factory.take().map(SendBox);
        let exit = self.exit.map(SendBox);
        let lib = self.lib.take().map(SendBox);
        main_thread::run(move || {
            drop(factory);
            if let Some(exit) = exit {
                unsafe { (exit.0)() };
            }
            drop(lib);
        });
    }
}

struct SendBox<T>(T);
unsafe impl<T> Send for SendBox<T> {}

#[derive(Debug, Clone, Default)]
pub struct ClassInfo {
    pub cid: TUID,
    pub category: String,
    pub name: String,
    pub sub_categories: String,
    pub vendor: String,
    pub version: String,
}

impl ClassInfo {
    pub fn id(&self) -> String {
        format!("{ID_PREFIX}{}", cid_to_hex(&self.cid))
    }

    pub fn is_instrument(&self) -> bool {
        self.sub_categories.split('|').any(|c| c.eq_ignore_ascii_case("Instrument"))
    }

    pub fn category(&self) -> String {
        if self.sub_categories.is_empty() {
            if self.is_instrument() { "Instrument".into() } else { "Fx".into() }
        } else {
            self.sub_categories.clone()
        }
    }
}

pub fn cid_to_hex(cid: &TUID) -> String {
    cid.iter().map(|b| format!("{:02X}", *b as u8)).collect()
}

pub fn hex_to_cid(s: &str) -> Option<TUID> {
    if s.len() != 32 {
        return None;
    }
    let mut cid: TUID = [0; 16];
    for (i, c) in cid.iter_mut().enumerate() {
        *c = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()? as std::ffi::c_char;
    }
    Some(cid)
}

/// Scans a module: instantiates every audio class once to read its buses.
/// Meant to run in a separate process (`audiogridder-server scan`).
pub fn scan_file(path: &Path) -> Result<Vec<PluginDescription>, String> {
    let module = Vst3Module::load(path)?;
    let mut out = Vec::new();
    for c in module.classes() {
        match Vst3Instance::create(module.clone(), &c.cid, 0) {
            Ok(inst) => out.push(PluginDescription {
                id: c.id(),
                name: c.name.clone(),
                vendor: c.vendor.clone(),
                version: c.version.clone(),
                format: FORMAT.into(),
                category: c.category(),
                is_instrument: c.is_instrument() || (inst.num_inputs() == 0 && inst.accepts_midi()),
                num_inputs: inst.num_inputs() as i32,
                num_outputs: inst.num_outputs() as i32,
                layouts: vec![],
            }),
            Err(e) => log::warn!("failed to instantiate {} for scanning: {e}", c.name),
        }
    }
    Ok(out)
}

/// Default VST3 locations, plus `VST3_PATH`.
pub fn default_search_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("VST3_PATH") {
        v.extend(std::env::split_paths(&p));
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    #[cfg(target_os = "linux")]
    {
        if let Some(h) = &home {
            v.push(h.join(".vst3"));
        }
        v.push("/usr/lib/vst3".into());
        v.push("/usr/local/lib/vst3".into());
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(h) = &home {
            v.push(h.join("Library/Audio/Plug-Ins/VST3"));
        }
        v.push("/Library/Audio/Plug-Ins/VST3".into());
    }
    #[cfg(windows)]
    {
        let _ = &home;
        if let Ok(p) = std::env::var("COMMONPROGRAMFILES") {
            v.push(PathBuf::from(p).join("VST3"));
        }
        if let Ok(p) = std::env::var("LOCALAPPDATA") {
            v.push(PathBuf::from(p).join("Programs").join("Common").join("VST3"));
        }
    }
    v
}

/// Finds `.vst3` modules below the given folders (bundles are not entered).
pub fn find_bundles(folders: &[PathBuf]) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("vst3")) {
                out.push(p);
            } else if p.is_dir() && depth < 6 {
                walk(&p, depth + 1, out);
            }
        }
    }
    let mut out = Vec::new();
    for f in folders {
        walk(f, 0, &mut out);
    }
    out.sort();
    out.dedup();
    out
}

/// Creates VST3 instances. Knows which module provides which plugin id.
#[derive(Default)]
pub struct Vst3Factory {
    paths: RwLock<HashMap<String, PathBuf>>,
}

impl Vst3Factory {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_path(&self, id: &str, path: PathBuf) {
        self.paths.write().insert(id.to_string(), path);
    }

    pub fn set_paths(&self, paths: HashMap<String, PathBuf>) {
        *self.paths.write() = paths;
    }
}

impl PluginFactory for Vst3Factory {
    fn format(&self) -> &'static str {
        FORMAT
    }

    fn handles(&self, id: &str) -> bool {
        id.starts_with(ID_PREFIX)
    }

    fn create(&self, desc: &PluginDescription, channels: usize) -> Result<Box<dyn PluginInstance>, String> {
        let path = self.paths.read().get(&desc.id).cloned().ok_or_else(|| format!("no module known for {}", desc.id))?;
        let cid = hex_to_cid(desc.id.trim_start_matches(ID_PREFIX)).ok_or_else(|| format!("invalid VST3 id {}", desc.id))?;
        let module = Vst3Module::load(&path)?;
        Ok(Box::new(Vst3Instance::create(module, &cid, channels)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cid_hex_roundtrip() {
        let cid: TUID = std::array::from_fn(|i| (i as u8 * 17) as std::ffi::c_char);
        let hex = cid_to_hex(&cid);
        assert_eq!(hex.len(), 32);
        assert_eq!(hex_to_cid(&hex), Some(cid));
        assert_eq!(hex_to_cid("zz"), None);
    }
}
