//! Server configuration (`~/.audiogridder/audiogridderserver<id>.json`).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SandboxMode {
    /// All clients are served by worker threads of the server process.
    None,
    /// Every client gets its own sandbox process, so a crashing plugin only
    /// takes down that client's chain.
    #[default]
    Chain,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub id: i32,
    pub name: String,
    pub uuid: String,
    /// Address to bind to, empty = all interfaces.
    pub host: String,
    pub enable_clap: bool,
    pub clap_folders: Vec<PathBuf>,
    pub clap_no_standard_folders: bool,
    pub enable_vst3: bool,
    pub vst3_folders: Vec<PathBuf>,
    pub vst3_no_standard_folders: bool,
    pub enable_lv2: bool,
    pub lv2_folders: Vec<PathBuf>,
    pub lv2_no_standard_folders: bool,
    /// Scan for new plugins on startup.
    pub scan_for_plugins: bool,
    /// Plugin ids or names that are never offered to clients.
    pub exclude: Vec<String>,
    pub sandbox_mode: SandboxMode,
    /// Accept connections over local sockets (faster when the DAW runs on
    /// the same machine).
    pub local_mode: bool,
    pub worker_port: u16,
    pub worker_port_max: u16,
    pub num_recents: usize,
    /// Announce the server via mDNS.
    pub announce: bool,
    /// Log blocks that take longer than this (0 = block duration - 1ms).
    pub processing_trace_threshold_ms: f64,
    /// Seconds a plugin scan may take before the plugin gets blocklisted.
    pub scan_timeout_secs: u64,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            id: 0,
            name: String::new(),
            uuid: String::new(),
            host: String::new(),
            enable_clap: true,
            clap_folders: Vec::new(),
            clap_no_standard_folders: false,
            enable_vst3: true,
            vst3_folders: Vec::new(),
            vst3_no_standard_folders: false,
            enable_lv2: true,
            lv2_folders: Vec::new(),
            lv2_no_standard_folders: false,
            scan_for_plugins: true,
            exclude: Vec::new(),
            sandbox_mode: SandboxMode::default(),
            local_mode: ag_common::defaults::local_sockets_supported(),
            worker_port: ag_common::defaults::CLIENT_PORT,
            worker_port_max: ag_common::defaults::CLIENT_PORT + ag_common::defaults::WORKER_PORT_RANGE,
            num_recents: ag_common::defaults::DEFAULT_NUM_RECENTS,
            announce: true,
            processing_trace_threshold_ms: 0.0,
            scan_timeout_secs: 30,
        }
    }
}

impl ServerConfig {
    pub fn load(id: i32) -> Self {
        let mut c: Self = ag_common::config::load(&ag_common::defaults::server_config_file(id));
        c.id = id;
        if c.uuid.is_empty() {
            c.uuid = uuid::Uuid::new_v4().to_string();
        }
        if c.name.is_empty() {
            c.name = ag_common::discovery::host_name();
        }
        c
    }

    pub fn save(&self) -> std::io::Result<()> {
        ag_common::config::save(&ag_common::defaults::server_config_file(self.id), self)
    }

    pub fn port(&self) -> u16 {
        ag_common::defaults::SERVER_PORT + self.id as u16
    }

    pub fn clap_search_paths(&self) -> Vec<PathBuf> {
        let mut v = self.clap_folders.clone();
        if !self.clap_no_standard_folders {
            v.extend(crate::processor::clap::default_search_paths());
        }
        v
    }

    pub fn vst3_search_paths(&self) -> Vec<PathBuf> {
        let mut v = self.vst3_folders.clone();
        if !self.vst3_no_standard_folders {
            v.extend(crate::processor::vst3::default_search_paths());
        }
        v
    }

    pub fn lv2_search_paths(&self) -> Vec<PathBuf> {
        let mut v = self.lv2_folders.clone();
        if !self.lv2_no_standard_folders {
            v.extend(crate::processor::lv2::default_search_paths());
        }
        v
    }

    pub fn is_excluded(&self, id: &str, name: &str) -> bool {
        self.exclude.iter().any(|e| e == id || e.eq_ignore_ascii_case(name))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_exclude() {
        let mut c = ServerConfig::default();
        assert_eq!(c.port(), 55056);
        c.id = 2;
        assert_eq!(c.port(), 55058);
        c.exclude = vec!["clap:x".into(), "Bad Plugin".into()];
        assert!(c.is_excluded("clap:x", ""));
        assert!(c.is_excluded("clap:y", "bad plugin"));
        assert!(!c.is_excluded("clap:y", "good"));
        let json = serde_json::to_string(&c).unwrap();
        let back: ServerConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(back, c);
        // unknown/missing fields fall back to defaults
        let partial: ServerConfig = serde_json::from_str(r#"{"name":"x","sandbox_mode":"none"}"#).unwrap();
        assert_eq!(partial.sandbox_mode, SandboxMode::None);
        assert!(partial.enable_clap);
        assert!(partial.enable_vst3);
        assert!(partial.enable_lv2);
    }
}
