//! Default ports, limits and file locations.

use std::path::PathBuf;

pub const SERVER_PORT: u16 = 55056;
pub const CLIENT_PORT: u16 = 55088;
pub const PLUGIN_TRAY_PORT: u16 = 55055;
pub const WORKER_PORT_RANGE: u16 = 1000;

pub const SANDBOX_CMD: &str = "sandbox";
pub const SCAN_CMD: &str = "scan";

pub const PLUGIN_CHANNELS_MAX: usize = 64;
pub const PLUGIN_FX_CHANNELS_IN: i32 = 30;
pub const PLUGIN_FX_CHANNELS_OUT: i32 = 32;
pub const PLUGIN_FX_CHANNELS_SC: i32 = 2;
pub const PLUGIN_INST_CHANNELS_OUT: i32 = 64;

pub const DEFAULT_NUM_OF_BUFFERS: usize = 2;
pub const DEFAULT_NUM_RECENTS: usize = 10;
pub const DEFAULT_LOAD_PLUGIN_TIMEOUT_MS: u64 = 15_000;

pub const MDNS_SERVICE_TYPE: &str = "_audiogridder._tcp.local.";

/// Base directory for configs, caches and logs (`~/.audiogridder` on unix,
/// `%APPDATA%\AudioGridder` on Windows).
pub fn config_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("AG_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    #[cfg(windows)]
    {
        dirs::config_dir().unwrap_or_else(std::env::temp_dir).join("AudioGridder")
    }
    #[cfg(not(windows))]
    {
        dirs::home_dir().unwrap_or_else(std::env::temp_dir).join(".audiogridder")
    }
}

fn with_id(name: &str, id: i32) -> PathBuf {
    config_dir().join(name.replace("{id}", &id.to_string()))
}

pub fn server_config_file(id: i32) -> PathBuf {
    with_id("audiogridderserver{id}.json", id)
}

pub fn known_plugins_file(id: i32) -> PathBuf {
    with_id("audiogridderserver{id}.plugins.json", id)
}

pub fn recents_file(id: i32) -> PathBuf {
    with_id("audiogridderserver{id}.recents.json", id)
}

pub fn scan_blocklist_file(id: i32) -> PathBuf {
    with_id("audiogridderserver{id}.blocklist.json", id)
}

pub fn plugin_config_file() -> PathBuf {
    config_dir().join("audiogridderplugin.json")
}

pub fn plugin_tray_config_file() -> PathBuf {
    config_dir().join("audiogridderplugintray.json")
}

pub fn log_dir() -> PathBuf {
    config_dir().join("logs")
}

pub fn sockets_dir() -> PathBuf {
    config_dir().join("sockets")
}

pub fn server_socket(id: i32) -> PathBuf {
    sockets_dir().join(format!("server-{id}.sock"))
}

pub fn worker_socket(id: i32, n: u16) -> PathBuf {
    sockets_dir().join(format!("worker-{id}-{n}.sock"))
}

pub fn presets_dir() -> PathBuf {
    dirs::document_dir().unwrap_or_else(|| config_dir()).join("AudioGridder Presets")
}

/// Whether local (unix domain socket) connections are supported.
pub const fn local_sockets_supported() -> bool {
    cfg!(unix)
}
