//! Description of a server as known to clients.

use serde::{Deserialize, Serialize};

use crate::defaults::SERVER_PORT;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerInfo {
    pub host: String,
    /// Server id; the master port is `SERVER_PORT + id`.
    pub id: i32,
    pub name: String,
    pub uuid: String,
    pub load: f32,
    pub local_mode: bool,
    pub version: String,
}

impl ServerInfo {
    pub fn new(host: &str, id: i32) -> Self {
        Self { host: host.to_string(), id, ..Default::default() }
    }

    /// Parses `host`, `host:id` (the old notation) or `name@host:id`.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        let (name, rest) = match s.split_once('@') {
            Some((n, r)) => (n.to_string(), r),
            None => (String::new(), s),
        };
        let (host, id) = match rest.rsplit_once(':') {
            Some((h, i)) if !h.contains(':') || h.starts_with('[') => (h, i.parse().ok()?),
            _ => (rest, 0),
        };
        // a port number is accepted in place of the id
        let max_id = (u16::MAX - SERVER_PORT) as i32;
        let id = if (SERVER_PORT as i32..=u16::MAX as i32).contains(&id) { id - SERVER_PORT as i32 } else { id };
        if !(0..=max_id).contains(&id) {
            return None;
        }
        let host = host.trim_start_matches('[').trim_end_matches(']');
        if host.is_empty() {
            return None;
        }
        Some(Self { host: host.to_string(), id, name, ..Default::default() })
    }

    pub fn port(&self) -> u16 {
        SERVER_PORT + self.id as u16
    }

    pub fn is_local_host(&self) -> bool {
        matches!(self.host.as_str(), "localhost" | "127.0.0.1" | "::1")
    }

    /// Short form used in configs and the plugin UI.
    pub fn to_short_string(&self) -> String {
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.id == 0 { host } else { format!("{host}:{}", self.id) }
    }

    pub fn display_name(&self) -> String {
        if self.name.is_empty() { self.to_short_string() } else { format!("{} ({})", self.name, self.to_short_string()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_variants() {
        let p = ServerInfo::parse(&format!("127.0.0.1:{}", SERVER_PORT + 7)).unwrap();
        assert_eq!((p.id, p.port()), (7, SERVER_PORT + 7));
        assert!(ServerInfo::parse("127.0.0.1:-1").is_none());
        assert!(ServerInfo::parse("127.0.0.1:20000").is_none());
        let s = ServerInfo::parse("studio.local").unwrap();
        assert_eq!((s.host.as_str(), s.id), ("studio.local", 0));
        let s = ServerInfo::parse("192.168.1.10:2").unwrap();
        assert_eq!((s.host.as_str(), s.id, s.port()), ("192.168.1.10", 2, SERVER_PORT + 2));
        let s = ServerInfo::parse("Mac@10.0.0.5:1").unwrap();
        assert_eq!(s.name, "Mac");
        assert_eq!(s.display_name(), "Mac (10.0.0.5:1)");
        let s = ServerInfo::parse("[::1]:3").unwrap();
        assert_eq!((s.host.as_str(), s.id), ("::1", 3));
        assert_eq!(s.to_short_string(), "[::1]:3");
        assert!(ServerInfo::parse("").is_none());
        assert!(ServerInfo::parse("host:x").is_none());
    }
}
