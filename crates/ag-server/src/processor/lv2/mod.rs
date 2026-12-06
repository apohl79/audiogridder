//! LV2 plugin hosting.
//!
//! Bundles are described by Turtle files, read with a small built in triple
//! store (no lilv). Plugin ids are `lv2:<plugin URI>`.

mod ffi;
mod host;
mod instance;
mod rdf;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use ag_protocol::types::PluginDescription;
use parking_lot::RwLock;

pub use instance::Lv2Instance;

use super::{PluginFactory, PluginInstance};
use rdf::{Node, Store, iri_to_path};

pub const FORMAT: &str = "LV2";
pub const ID_PREFIX: &str = "lv2:";

const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
const RDF_VALUE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#value";
const RDFS_SEE_ALSO: &str = "http://www.w3.org/2000/01/rdf-schema#seeAlso";
const RDFS_LABEL: &str = "http://www.w3.org/2000/01/rdf-schema#label";
const DOAP: &str = "http://usefulinc.com/ns/doap#";
const FOAF_NAME: &str = "http://xmlns.com/foaf/0.1/name";
const LV2: &str = "http://lv2plug.in/ns/lv2core#";
const ATOM: &str = "http://lv2plug.in/ns/ext/atom#";
const PPROPS: &str = "http://lv2plug.in/ns/ext/port-props#";
const UNITS: &str = "http://lv2plug.in/ns/extensions/units#";
const PSET: &str = "http://lv2plug.in/ns/ext/presets#";

fn lv2(local: &str) -> String {
    format!("{LV2}{local}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PortKind {
    Audio,
    Control,
    Cv,
    Atom,
    Other,
}

#[derive(Debug, Clone)]
pub struct PortData {
    pub index: u32,
    pub symbol: String,
    pub name: String,
    pub kind: PortKind,
    pub input: bool,
    pub default: Option<f32>,
    pub min: Option<f32>,
    pub max: Option<f32>,
    pub toggled: bool,
    pub integer: bool,
    pub enumeration: bool,
    pub logarithmic: bool,
    pub sample_rate: bool,
    pub sidechain: bool,
    pub latency: bool,
    pub optional: bool,
    pub hidden: bool,
    /// designation lv2:enabled / lv2:freeWheeling etc.
    pub designation: Option<String>,
    pub midi: bool,
    pub scale_points: Vec<(f32, String)>,
    pub unit: Option<String>,
}

#[derive(Debug, Clone)]
pub struct Preset {
    pub name: String,
    pub values: Vec<(String, f32)>,
}

#[derive(Debug, Clone)]
pub struct PluginData {
    pub uri: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    pub bundle: PathBuf,
    pub binary: PathBuf,
    /// local names of the lv2 classes, e.g. `DelayPlugin`
    pub classes: Vec<String>,
    pub required_features: Vec<String>,
    pub extension_data: Vec<String>,
    pub ports: Vec<PortData>,
    pub presets: Vec<Preset>,
}

impl PluginData {
    pub fn id(&self) -> String {
        format!("{ID_PREFIX}{}", self.uri)
    }

    fn audio(&self, input: bool, sidechain: bool) -> usize {
        self.ports.iter().filter(|p| p.kind == PortKind::Audio && p.input == input && p.sidechain == sidechain).count()
    }

    pub fn num_inputs(&self) -> usize {
        self.audio(true, false)
    }

    pub fn num_outputs(&self) -> usize {
        self.ports.iter().filter(|p| p.kind == PortKind::Audio && !p.input).count()
    }

    pub fn num_sidechain(&self) -> usize {
        self.audio(true, true)
    }

    pub fn accepts_midi(&self) -> bool {
        self.ports.iter().any(|p| p.kind == PortKind::Atom && p.input && p.midi)
    }

    pub fn is_instrument(&self) -> bool {
        self.classes.iter().any(|c| c == "InstrumentPlugin") || (self.num_inputs() == 0 && self.accepts_midi())
    }

    pub fn category(&self) -> String {
        let main = if self.is_instrument() { "Instrument" } else { "Fx" };
        let extra = self
            .classes
            .iter()
            .filter(|c| !matches!(c.as_str(), "Plugin" | "InstrumentPlugin"))
            .map(|c| c.trim_end_matches("Plugin").to_string())
            .filter(|c| !c.is_empty());
        std::iter::once(main.to_string()).chain(extra).collect::<Vec<_>>().join("|")
    }

    pub fn description(&self) -> PluginDescription {
        PluginDescription {
            id: self.id(),
            name: self.name.clone(),
            vendor: self.vendor.clone(),
            version: self.version.clone(),
            format: FORMAT.into(),
            category: self.category(),
            is_instrument: self.is_instrument(),
            num_inputs: self.num_inputs() as i32,
            num_outputs: self.num_outputs() as i32,
            layouts: vec![],
        }
    }
}

fn unit_label(store: &Store, port: &Node) -> Option<String> {
    let u = store.object(port, &format!("{UNITS}unit"))?;
    if let Some(iri) = u.as_iri() {
        let local = iri.strip_prefix(UNITS)?;
        return Some(
            match local {
                "db" => "dB",
                "hz" => "Hz",
                "khz" => "kHz",
                "mhz" => "MHz",
                "ms" => "ms",
                "s" => "s",
                "min" => "min",
                "pc" => "%",
                "bpm" => "BPM",
                "cent" => "ct",
                "semitone12TET" => "st",
                "oct" => "oct",
                "degree" => "°",
                "frame" => "frames",
                "bar" => "bars",
                "beat" => "beats",
                "m" => "m",
                "cm" => "cm",
                "mm" => "mm",
                "km" => "km",
                "inch" => "in",
                "mile" => "mi",
                _ => return None,
            }
            .to_string(),
        );
    }
    store.literal(u, &format!("{UNITS}symbol"))
}

fn read_port(store: &Store, p: &Node) -> Option<PortData> {
    let index = store.number(p, &lv2("index"))? as u32;
    let is = |class: &str| store.has(p, RDF_TYPE, &Node::iri(class));
    let prop = |iri: &str| store.has(p, &lv2("portProperty"), &Node::iri(iri));
    let kind = if is(&lv2("AudioPort")) {
        PortKind::Audio
    } else if is(&lv2("ControlPort")) {
        PortKind::Control
    } else if is(&lv2("CVPort")) {
        PortKind::Cv
    } else if is(&format!("{ATOM}AtomPort")) {
        PortKind::Atom
    } else {
        PortKind::Other
    };
    let designation = store.object(p, &lv2("designation")).and_then(Node::as_iri).map(str::to_string);
    let mut scale_points: Vec<(f32, String)> = store
        .objects(p, &lv2("scalePoint"))
        .filter_map(|sp| Some((store.number(sp, RDF_VALUE)?, store.literal(sp, RDFS_LABEL).unwrap_or_default())))
        .collect();
    scale_points.sort_by(|a, b| a.0.total_cmp(&b.0));
    Some(PortData {
        index,
        symbol: store.literal(p, &lv2("symbol")).unwrap_or_else(|| format!("port{index}")),
        name: store.literal(p, &lv2("name")).unwrap_or_else(|| format!("Port {index}")),
        kind,
        input: is(&lv2("InputPort")),
        default: store.number(p, &lv2("default")),
        min: store.number(p, &lv2("minimum")),
        max: store.number(p, &lv2("maximum")),
        toggled: prop(&lv2("toggled")),
        integer: prop(&lv2("integer")),
        enumeration: prop(&lv2("enumeration")),
        logarithmic: prop(&format!("{PPROPS}logarithmic")),
        sample_rate: prop(&lv2("sampleRate")),
        sidechain: prop(&lv2("isSideChain")),
        latency: prop(&lv2("reportsLatency")) || designation.as_deref() == Some(&lv2("latency")),
        optional: prop(&lv2("connectionOptional")),
        hidden: prop(&format!("{PPROPS}notOnGUI")),
        designation,
        midi: store.has(p, &format!("{ATOM}supports"), &Node::iri(ffi::uri::MIDI_EVENT)),
        scale_points,
        unit: unit_label(store, p),
    })
}

fn read_vendor(store: &Store, plugin: &Node) -> String {
    let name_of = |n: &Node| store.literal(n, FOAF_NAME).or_else(|| store.literal(n, &format!("{DOAP}name")));
    for pred in ["maintainer", "developer"] {
        if let Some(v) = store.object(plugin, &format!("{DOAP}{pred}")).and_then(name_of) {
            return v;
        }
    }
    if let Some(project) = store.object(plugin, &lv2("project")) {
        for pred in ["maintainer", "developer"] {
            if let Some(v) = store.object(project, &format!("{DOAP}{pred}")).and_then(name_of) {
                return v;
            }
        }
        if let Some(n) = store.literal(project, &format!("{DOAP}name")) {
            return n;
        }
    }
    String::new()
}

/// Reads all plugins of a bundle directory, or only the plugin `only`.
pub fn read_bundle(bundle: &Path, only: Option<&str>) -> Result<Vec<PluginData>, String> {
    let bundle = bundle.canonicalize().map_err(|e| format!("{}: {e}", bundle.display()))?;
    let mut store = Store::default();
    store.load(&bundle.join("manifest.ttl"))?;
    let plugin_class = Node::iri(lv2("Plugin"));
    let preset_class = Node::iri(format!("{PSET}Preset"));
    let mut subjects: Vec<Node> =
        store.subjects(RDF_TYPE, &plugin_class).filter(|s| only.is_none_or(|u| s.as_iri() == Some(u))).cloned().collect();
    subjects.dedup();
    let presets: Vec<Node> =
        store.subjects(RDF_TYPE, &preset_class).filter(|p| subjects.iter().any(|s| store.has(p, &lv2("appliesTo"), s))).cloned().collect();
    // load the data files of plugins and presets
    let see_also: Vec<PathBuf> = subjects
        .iter()
        .chain(presets.iter())
        .flat_map(|s| store.objects(s, RDFS_SEE_ALSO).filter_map(Node::as_iri).filter_map(iri_to_path).collect::<Vec<_>>())
        .collect();
    for f in see_also {
        if let Err(e) = store.load(&f) {
            log::warn!("{e}");
        }
    }
    let mut out = Vec::new();
    for s in &subjects {
        let Some(uri) = s.as_iri() else { continue };
        let Some(binary) = store.object(s, &lv2("binary")).and_then(Node::as_iri).and_then(iri_to_path) else {
            log::warn!("{uri}: no binary");
            continue;
        };
        let classes = store.objects(s, RDF_TYPE).filter_map(Node::as_iri).filter_map(|c| c.strip_prefix(LV2)).map(str::to_string).collect();
        let iris = |pred: &str| store.objects(s, &lv2(pred)).filter_map(Node::as_iri).map(str::to_string).collect::<Vec<_>>();
        let mut ports: Vec<PortData> = store.objects(s, &lv2("port")).filter_map(|p| read_port(&store, p)).collect();
        ports.sort_by_key(|p| p.index);
        ports.dedup_by_key(|p| p.index);
        let minor = store.number(s, &lv2("minorVersion"));
        let micro = store.number(s, &lv2("microVersion"));
        let version = match (minor, micro) {
            (Some(a), Some(b)) => format!("{a}.{b}"),
            (Some(a), None) => format!("{a}"),
            _ => String::new(),
        };
        let plugin_presets = presets
            .iter()
            .filter(|p| store.has(p, &lv2("appliesTo"), s))
            .map(|p| Preset {
                name: store
                    .literal(p, RDFS_LABEL)
                    .unwrap_or_else(|| p.as_iri().unwrap_or("preset").rsplit(['#', '/']).next().unwrap_or("").to_string()),
                values: store
                    .objects(p, &lv2("port"))
                    .filter_map(|pv| Some((store.literal(pv, &lv2("symbol"))?, store.number(pv, &format!("{PSET}value"))?)))
                    .collect(),
            })
            .collect();
        out.push(PluginData {
            uri: uri.to_string(),
            name: store.literal(s, &format!("{DOAP}name")).unwrap_or_else(|| uri.to_string()),
            vendor: read_vendor(&store, s),
            version,
            bundle: bundle.clone(),
            binary,
            classes,
            required_features: iris("requiredFeature"),
            extension_data: iris("extensionData"),
            ports,
            presets: plugin_presets,
        });
    }
    Ok(out)
}

/// Scans a bundle: reads its description and instantiates every plugin
/// once. Meant to run in a separate process (`audiogridder-server scan`).
pub fn scan_file(path: &Path) -> Result<Vec<PluginDescription>, String> {
    let mut out = Vec::new();
    for data in read_bundle(path, None)? {
        match Lv2Instance::create(data.clone()) {
            Ok(_) => out.push(data.description()),
            Err(e) => log::warn!("failed to instantiate {} for scanning: {e}", data.uri),
        }
    }
    Ok(out)
}

/// `LV2_PATH`, or the default locations.
pub fn default_search_paths() -> Vec<PathBuf> {
    if let Ok(p) = std::env::var("LV2_PATH") {
        return std::env::split_paths(&p).collect();
    }
    let mut v = Vec::new();
    let home = std::env::var_os("HOME").map(PathBuf::from);
    #[cfg(target_os = "macos")]
    {
        if let Some(h) = &home {
            v.push(h.join("Library/Audio/Plug-Ins/LV2"));
            v.push(h.join(".lv2"));
        }
        v.push("/Library/Audio/Plug-Ins/LV2".into());
    }
    #[cfg(windows)]
    {
        let _ = &home;
        if let Ok(p) = std::env::var("APPDATA") {
            v.push(PathBuf::from(p).join("LV2"));
        }
        if let Ok(p) = std::env::var("COMMONPROGRAMFILES") {
            v.push(PathBuf::from(p).join("LV2"));
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        if let Some(h) = &home {
            v.push(h.join(".lv2"));
        }
        v.push("/usr/lib/lv2".into());
        v.push("/usr/local/lib/lv2".into());
    }
    v
}

/// Bundles (`*.lv2` directories with a manifest) in the given folders.
pub fn find_bundles(folders: &[PathBuf]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for f in folders {
        let Ok(rd) = std::fs::read_dir(f) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() && p.join("manifest.ttl").is_file() {
                out.push(p);
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Creates LV2 instances. Knows which bundle provides which plugin id.
#[derive(Default)]
pub struct Lv2Factory {
    paths: RwLock<HashMap<String, PathBuf>>,
}

impl Lv2Factory {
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

impl PluginFactory for Lv2Factory {
    fn format(&self) -> &'static str {
        FORMAT
    }

    fn handles(&self, id: &str) -> bool {
        id.starts_with(ID_PREFIX)
    }

    fn create(&self, desc: &PluginDescription, _channels: usize) -> Result<Box<dyn PluginInstance>, String> {
        let path = self.paths.read().get(&desc.id).cloned().ok_or_else(|| format!("no bundle known for {}", desc.id))?;
        let uri = desc.id.trim_start_matches(ID_PREFIX);
        let data = read_bundle(&path, Some(uri))?
            .into_iter()
            .find(|d| d.uri == uri)
            .ok_or_else(|| format!("{uri} not found in {}", path.display()))?;
        Ok(Box::new(Lv2Instance::create(data)?))
    }
}
