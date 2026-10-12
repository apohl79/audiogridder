//! Structured payloads exchanged on the command connections.

use serde::{Deserialize, Serialize};

/// A plugin as advertised by the server.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginDescription {
    /// Stable identifier, e.g. `clap:com.u-he.diva` or `builtin:gain`.
    pub id: String,
    pub name: String,
    pub vendor: String,
    pub version: String,
    /// Plugin format (`CLAP`, `Builtin`, ...).
    pub format: String,
    pub category: String,
    pub is_instrument: bool,
    pub num_inputs: i32,
    pub num_outputs: i32,
    /// Channel layouts the plugin can be loaded with for the requesting
    /// client ("Default", "Stereo", "Multi-Mono", ...).
    #[serde(default)]
    pub layouts: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginList {
    pub plugins: Vec<PluginDescription>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AddPlugin {
    pub id: String,
    /// Base64 encoded plugin state, empty for a fresh instance.
    #[serde(default)]
    pub settings: String,
    #[serde(default)]
    pub layout: String,
    /// Channel mask for multi-mono loading (one instance per channel).
    #[serde(default)]
    pub mono_channels: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AddPluginResult {
    pub success: bool,
    pub err: String,
    pub latency: i32,
    pub disabled_side_chain: bool,
    pub name: String,
    pub has_editor: bool,
    pub supports_double_precision: bool,
    pub channel_instances: i32,
    pub tail_seconds: f64,
    pub num_output_channels: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ParameterInfo {
    pub idx: i32,
    pub name: String,
    pub label: String,
    pub default_value: f32,
    pub current_value: f32,
    /// 0 for continuous parameters.
    pub num_steps: i32,
    pub is_discrete: bool,
    pub is_boolean: bool,
    pub is_automatable: bool,
    pub category: String,
    /// Display strings for discrete parameters (may be empty).
    #[serde(default)]
    pub all_values: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Parameters {
    /// One entry per channel instance (one for normal loading, N for
    /// multi-mono).
    pub channels: Vec<Vec<ParameterInfo>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ParameterValue {
    pub idx: i32,
    pub param_idx: i32,
    pub value: f32,
    pub channel: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GetParameterValue {
    pub idx: i32,
    pub param_idx: i32,
    pub channel: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParameterGesture {
    pub idx: i32,
    pub param_idx: i32,
    pub starting: bool,
    pub channel: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PluginStatus {
    pub idx: i32,
    pub ok: bool,
    pub err: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonoChannels {
    pub idx: i32,
    pub channels: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditPlugin {
    pub idx: i32,
    pub channel: i32,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exchange {
    pub idx_a: i32,
    pub idx_b: i32,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginSettings {
    pub idx: i32,
    /// Base64 encoded plugin state.
    pub settings: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresetSelect {
    pub idx: i32,
    pub preset: i32,
    pub channel: i32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenBounds {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

/// Snapshot of the server load sent in reply to a `CpuLoad` request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerLoad {
    pub cpu: f32,
    pub workers: i32,
}
