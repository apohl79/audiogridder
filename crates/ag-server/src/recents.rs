//! Recently used plugins, per client host.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Recents {
    /// client host → plugin ids, most recent first
    pub hosts: BTreeMap<String, Vec<String>>,
}

impl Recents {
    pub fn load(id: i32) -> Self {
        ag_common::config::load(&ag_common::defaults::recents_file(id))
    }

    pub fn save(&self, id: i32) -> std::io::Result<()> {
        ag_common::config::save(&ag_common::defaults::recents_file(id), self)
    }

    pub fn add(&mut self, host: &str, plugin_id: &str, max: usize) {
        let list = self.hosts.entry(host.to_string()).or_default();
        list.retain(|p| p != plugin_id);
        list.insert(0, plugin_id.to_string());
        list.truncate(max);
    }

    pub fn get(&self, host: &str) -> Vec<String> {
        self.hosts.get(host).cloned().unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn most_recent_first_and_bounded() {
        let mut r = Recents::default();
        for id in ["a", "b", "c", "a"] {
            r.add("10.0.0.1", id, 2);
        }
        assert_eq!(r.get("10.0.0.1"), vec!["a", "c"]);
        assert!(r.get("other").is_empty());
    }
}
