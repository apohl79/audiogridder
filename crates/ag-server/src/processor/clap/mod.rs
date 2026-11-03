//! CLAP plugin hosting.

mod events;
mod host;
mod instance;

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use ag_protocol::types::PluginDescription;
use clap_sys::entry::clap_plugin_entry;
use clap_sys::factory::plugin_factory::{CLAP_PLUGIN_FACTORY_ID, clap_plugin_factory};
use clap_sys::plugin::clap_plugin_descriptor;
use clap_sys::version::clap_version_is_compatible;
use parking_lot::{Mutex, RwLock};

pub use instance::ClapInstance;

use super::{PluginFactory, PluginInstance};
use crate::main_thread;

pub const FORMAT: &str = "CLAP";
pub const ID_PREFIX: &str = "clap:";

/// A loaded CLAP bundle. `init` is called once on load, `deinit` when the last
/// instance using it is gone.
pub struct ClapLibrary {
    path: PathBuf,
    entry: *const clap_plugin_entry,
    // keep the library loaded as long as the entry is used
    _lib: libloading::Library,
}

// The entry is immutable and its functions are thread safe per the CLAP spec
// (init/deinit are only called from the main thread).
unsafe impl Send for ClapLibrary {}
unsafe impl Sync for ClapLibrary {}

static LIBS: Mutex<Option<HashMap<PathBuf, Weak<ClapLibrary>>>> = Mutex::new(None);

/// Returns the shared object of a bundle (on macOS a .clap is a bundle
/// directory).
fn binary_path(path: &Path) -> PathBuf {
    #[cfg(target_os = "macos")]
    if path.is_dir() {
        let name = path.file_stem().unwrap_or_default();
        return path.join("Contents").join("MacOS").join(name);
    }
    path.to_path_buf()
}

impl ClapLibrary {
    pub fn load(path: &Path) -> Result<Arc<Self>, String> {
        let mut guard = LIBS.lock();
        let libs = guard.get_or_insert_with(HashMap::new);
        if let Some(l) = libs.get(path).and_then(|w| w.upgrade()) {
            return Ok(l);
        }
        let p = path.to_path_buf();
        let lib = main_thread::run(move || Self::load_on_main(&p))?;
        let lib = Arc::new(lib);
        libs.insert(path.to_path_buf(), Arc::downgrade(&lib));
        Ok(lib)
    }

    fn load_on_main(path: &Path) -> Result<Self, String> {
        let lib = unsafe { libloading::Library::new(binary_path(path)) }.map_err(|e| format!("dlopen: {e}"))?;
        let entry: *const clap_plugin_entry = unsafe {
            let sym = lib
                .get::<*const clap_plugin_entry>(b"clap_entry\0")
                .map_err(|e| format!("no clap_entry symbol: {e}"))?;
            *sym
        };
        if entry.is_null() {
            return Err("clap_entry is null".into());
        }
        let e = unsafe { &*entry };
        if !clap_version_is_compatible(e.clap_version) {
            return Err(format!(
                "incompatible CLAP version {}.{}.{}",
                e.clap_version.major, e.clap_version.minor, e.clap_version.revision
            ));
        }
        let cpath = CString::new(path.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
        let init = e.init.ok_or("entry has no init")?;
        if !unsafe { init(cpath.as_ptr()) } {
            return Err("clap_entry.init failed".into());
        }
        Ok(Self { path: path.to_path_buf(), entry, _lib: lib })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn factory(&self) -> Option<&clap_plugin_factory> {
        let e = unsafe { &*self.entry };
        let get = e.get_factory?;
        let f = unsafe { get(CLAP_PLUGIN_FACTORY_ID.as_ptr()) } as *const clap_plugin_factory;
        unsafe { f.as_ref() }
    }

    /// Descriptors of all plugins in the bundle (without port information).
    pub fn descriptors(&self) -> Vec<RawDescriptor> {
        let Some(f) = self.factory() else { return Vec::new() };
        let (Some(count), Some(get)) = (f.get_plugin_count, f.get_plugin_descriptor) else { return Vec::new() };
        let n = unsafe { count(f) };
        (0..n)
            .filter_map(|i| unsafe { get(f, i).as_ref() })
            .map(|d| unsafe { RawDescriptor::from_raw(d) })
            .collect()
    }
}

impl Drop for ClapLibrary {
    fn drop(&mut self) {
        let e = unsafe { &*self.entry };
        if let Some(deinit) = e.deinit {
            // deinit must run on the main thread
            let deinit = SendFn(deinit);
            main_thread::run(move || {
                let d = deinit;
                unsafe { (d.0)() }
            });
        }
    }
}

struct SendFn(unsafe extern "C" fn());
unsafe impl Send for SendFn {}

pub(crate) unsafe fn cstr(p: *const c_char) -> String {
    if p.is_null() { String::new() } else { unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned() }
}

#[derive(Debug, Clone, Default)]
pub struct RawDescriptor {
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub description: String,
    pub features: Vec<String>,
}

impl RawDescriptor {
    unsafe fn from_raw(d: &clap_plugin_descriptor) -> Self {
        let mut features = Vec::new();
        if !d.features.is_null() {
            let mut p = d.features;
            unsafe {
                while !(*p).is_null() {
                    features.push(cstr(*p));
                    p = p.add(1);
                }
            }
        }
        unsafe {
            Self {
                id: cstr(d.id),
                name: cstr(d.name),
                vendor: cstr(d.vendor),
                version: cstr(d.version),
                description: cstr(d.description),
                features,
            }
        }
    }

    pub fn is_instrument(&self) -> bool {
        self.features.iter().any(|f| f == "instrument")
    }

    pub fn category(&self) -> String {
        let main = if self.is_instrument() { "Instrument" } else { "Fx" };
        let extra: Vec<_> = self
            .features
            .iter()
            .filter(|f| !matches!(f.as_str(), "instrument" | "audio-effect" | "stereo" | "mono" | "surround"))
            .map(|f| {
                let mut c = f.chars();
                c.next().map(|h| h.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            })
            .collect();
        std::iter::once(main.to_string()).chain(extra).collect::<Vec<_>>().join("|")
    }
}

/// Scans a bundle: loads it and instantiates every plugin once to read its
/// ports. Meant to run in a separate process (`audiogridder-server scan`),
/// because broken plugins can crash.
pub fn scan_file(path: &Path) -> Result<Vec<PluginDescription>, String> {
    let lib = ClapLibrary::load(path)?;
    let mut out = Vec::new();
    for d in lib.descriptors() {
        let (ins, outs) = match ClapInstance::create(lib.clone(), &d.id, 0, None) {
            Ok(inst) => (inst.num_inputs() as i32, inst.num_outputs() as i32),
            Err(e) => {
                log::warn!("failed to instantiate {} for scanning: {e}", d.id);
                continue;
            }
        };
        out.push(PluginDescription {
            id: format!("{ID_PREFIX}{}", d.id),
            name: d.name.clone(),
            vendor: d.vendor.clone(),
            version: d.version.clone(),
            format: FORMAT.into(),
            category: d.category(),
            is_instrument: d.is_instrument(),
            num_inputs: ins,
            num_outputs: outs,
            layouts: vec![],
        });
    }
    Ok(out)
}

/// Default search paths per the CLAP spec, plus `CLAP_PATH`.
pub fn default_search_paths() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if let Ok(p) = std::env::var("CLAP_PATH") {
        v.extend(std::env::split_paths(&p));
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(h) = dirs_home() {
            v.push(h.join(".clap"));
        }
        v.push("/usr/lib/clap".into());
        v.push("/usr/local/lib/clap".into());
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(h) = dirs_home() {
            v.push(h.join("Library/Audio/Plug-Ins/CLAP"));
        }
        v.push("/Library/Audio/Plug-Ins/CLAP".into());
    }
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("COMMONPROGRAMFILES") {
            v.push(PathBuf::from(p).join("CLAP"));
        }
        if let Ok(p) = std::env::var("LOCALAPPDATA") {
            v.push(PathBuf::from(p).join("Programs").join("Common").join("CLAP"));
        }
    }
    v
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

/// Finds `.clap` bundles below the given folders.
pub fn find_bundles(folders: &[PathBuf]) -> Vec<PathBuf> {
    fn walk(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("clap")) {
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

/// Creates CLAP instances. Knows which bundle provides which plugin id.
#[derive(Default)]
pub struct ClapFactory {
    paths: RwLock<HashMap<String, PathBuf>>,
}

impl ClapFactory {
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

impl PluginFactory for ClapFactory {
    fn format(&self) -> &'static str {
        FORMAT
    }

    fn handles(&self, id: &str) -> bool {
        id.starts_with(ID_PREFIX)
    }

    fn create(&self, desc: &PluginDescription, channels: usize) -> Result<Box<dyn PluginInstance>, String> {
        let path = self.paths.read().get(&desc.id).cloned().ok_or_else(|| format!("no bundle known for {}", desc.id))?;
        let lib = ClapLibrary::load(&path)?;
        let clap_id = desc.id.trim_start_matches(ID_PREFIX);
        Ok(Box::new(ClapInstance::create(lib, clap_id, channels, None)?))
    }
}
