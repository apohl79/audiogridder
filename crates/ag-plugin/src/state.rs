//! State saved with the DAW project.

use serde::{Deserialize, Serialize};

pub const NUM_SLOTS: usize = 32;

/// A plugin of the remote chain.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChainEntry {
    pub id: String,
    pub name: String,
    /// Base64 plugin state as returned by the server.
    pub settings: String,
    pub layout: String,
    pub mono_channels: u64,
    pub bypassed: bool,
}

/// What an automation slot controls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotTarget {
    pub plugin: usize,
    pub channel: usize,
    pub param: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistState {
    /// Server as `host[:id]`.
    pub server: String,
    /// Uuid of the server, used to find it again when its address changed.
    pub server_uuid: String,
    pub chain: Vec<ChainEntry>,
    pub slots: Vec<Option<SlotTarget>>,
    /// Number of buffers for the audio streamer (0 = synchronous).
    pub num_buffers: usize,
}

impl Default for PersistState {
    fn default() -> Self {
        Self {
            server: String::new(),
            server_uuid: String::new(),
            chain: Vec::new(),
            slots: vec![None; NUM_SLOTS],
            num_buffers: ag_common::defaults::DEFAULT_NUM_OF_BUFFERS,
        }
    }
}

impl PersistState {
    pub fn slot_for(&self, t: SlotTarget) -> Option<usize> {
        self.slots.iter().position(|s| *s == Some(t))
    }

    /// Assigns the first free slot to `t`.
    pub fn assign_slot(&mut self, t: SlotTarget) -> Option<usize> {
        if let Some(s) = self.slot_for(t) {
            return Some(s);
        }
        self.slots.resize(NUM_SLOTS, None);
        let free = self.slots.iter().position(|s| s.is_none())?;
        self.slots[free] = Some(t);
        Some(free)
    }

    /// Keeps slot targets valid after a plugin was removed.
    pub fn plugin_removed(&mut self, idx: usize) {
        for s in self.slots.iter_mut() {
            match s {
                Some(t) if t.plugin == idx => *s = None,
                Some(t) if t.plugin > idx => t.plugin -= 1,
                _ => {}
            }
        }
    }

    pub fn plugins_exchanged(&mut self, a: usize, b: usize) {
        for t in self.slots.iter_mut().flatten() {
            if t.plugin == a {
                t.plugin = b;
            } else if t.plugin == b {
                t.plugin = a;
            }
        }
    }
}

/// Defaults for new plugin instances (`~/.audiogridder/audiogridderplugin.json`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginDefaults {
    pub last_server: String,
    pub num_buffers: Option<usize>,
    pub recent_servers: Vec<String>,
}

impl PluginDefaults {
    pub fn load() -> Self {
        ag_common::config::load(&ag_common::defaults::plugin_config_file())
    }

    pub fn remember_server(server: &str) {
        let mut d = Self::load();
        d.last_server = server.to_string();
        d.recent_servers.retain(|s| s != server);
        d.recent_servers.insert(0, server.to_string());
        d.recent_servers.truncate(10);
        let _ = ag_common::config::save(&ag_common::defaults::plugin_config_file(), &d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slots_follow_chain_changes() {
        let mut s = PersistState::default();
        let t = |plugin, param| SlotTarget { plugin, channel: 0, param };
        assert_eq!(s.assign_slot(t(0, 1)), Some(0));
        assert_eq!(s.assign_slot(t(1, 0)), Some(1));
        assert_eq!(s.assign_slot(t(0, 1)), Some(0));
        s.plugins_exchanged(0, 1);
        assert_eq!(s.slots[0], Some(t(1, 1)));
        s.plugin_removed(0);
        assert_eq!(s.slots[1], None);
        assert_eq!(s.slots[0], Some(t(0, 1)));
        let json = serde_json::to_string(&s).unwrap();
        assert_eq!(serde_json::from_str::<PersistState>(&json).unwrap(), s);
    }
}
