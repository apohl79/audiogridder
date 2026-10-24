//! Zero configuration server discovery over mDNS/DNS-SD.
//!
//! Servers announce `_audiogridder._tcp` with TXT records carrying their id,
//! name, uuid, load and local mode flag. Clients browse the service type and
//! keep a list of reachable servers.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use parking_lot::Mutex;

use crate::defaults::{MDNS_SERVICE_TYPE, SERVER_PORT};
use crate::server_info::ServerInfo;

#[derive(Debug, thiserror::Error)]
#[error("mdns: {0}")]
pub struct Error(String);

impl From<mdns_sd::Error> for Error {
    fn from(e: mdns_sd::Error) -> Self {
        Error(e.to_string())
    }
}

pub fn host_name() -> String {
    #[cfg(unix)]
    {
        if let Ok(h) = std::fs::read_to_string("/etc/hostname") {
            let h = h.trim();
            if !h.is_empty() {
                return h.to_string();
            }
        }
        if let Ok(o) = std::process::Command::new("hostname").output() {
            let h = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !h.is_empty() {
                return h;
            }
        }
    }
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "audiogridder".into())
}

fn instance_name(info: &ServerInfo) -> String {
    let base = if info.name.is_empty() { host_name() } else { info.name.clone() };
    // instance names must be unique per host and id
    format!("{}-{}", base.replace('.', "-"), info.id)
}

/// Announces a running server.
pub struct Announcer {
    daemon: ServiceDaemon,
    info: Mutex<ServerInfo>,
    fullname: Mutex<String>,
}

impl Announcer {
    pub fn start(info: ServerInfo) -> Result<Self, Error> {
        let daemon = ServiceDaemon::new()?;
        let a = Self { daemon, info: Mutex::new(info), fullname: Mutex::new(String::new()) };
        a.register()?;
        Ok(a)
    }

    fn register(&self) -> Result<(), Error> {
        let info = self.info.lock().clone();
        let props = [
            ("ID", info.id.to_string()),
            ("NAME", info.name.clone()),
            ("UUID", info.uuid.clone()),
            ("LOAD", format!("{:.1}", info.load)),
            ("LOCALMODE", (info.local_mode as i32).to_string()),
            ("VERSION", info.version.clone()),
        ];
        let host = format!("{}.local.", host_name().replace('.', "-"));
        let svc = ServiceInfo::new(MDNS_SERVICE_TYPE, &instance_name(&info), &host, "", info.port(), &props[..])?
            .enable_addr_auto();
        *self.fullname.lock() = svc.get_fullname().to_string();
        self.daemon.register(svc)?;
        Ok(())
    }

    /// Updates the announced load (re-registers when it changed noticeably).
    pub fn set_load(&self, load: f32) {
        let changed = {
            let mut i = self.info.lock();
            let changed = (i.load - load).abs() >= 1.0;
            if changed {
                i.load = load;
            }
            changed
        };
        if changed {
            if let Err(e) = self.register() {
                log::warn!("failed to update mdns record: {e}");
            }
        }
    }

    pub fn set_name(&self, name: &str) {
        let full = self.fullname.lock().clone();
        let _ = self.daemon.unregister(&full);
        self.info.lock().name = name.to_string();
        if let Err(e) = self.register() {
            log::warn!("failed to update mdns record: {e}");
        }
    }
}

impl Drop for Announcer {
    fn drop(&mut self) {
        let full = self.fullname.lock().clone();
        if let Ok(rx) = self.daemon.unregister(&full) {
            let _ = rx.recv_timeout(Duration::from_millis(500));
        }
        let _ = self.daemon.shutdown();
    }
}

fn to_server_info(svc: &ServiceInfo) -> Option<ServerInfo> {
    let addr = svc
        .get_addresses()
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| svc.get_addresses().iter().next())?
        .to_string();
    let id = svc
        .get_property_val_str("ID")
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| svc.get_port().saturating_sub(SERVER_PORT) as i32);
    Some(ServerInfo {
        host: addr,
        id,
        name: svc.get_property_val_str("NAME").unwrap_or_default().to_string(),
        uuid: svc.get_property_val_str("UUID").unwrap_or_default().to_string(),
        load: svc.get_property_val_str("LOAD").and_then(|s| s.parse().ok()).unwrap_or(0.0),
        local_mode: svc.get_property_val_str("LOCALMODE") == Some("1"),
        version: svc.get_property_val_str("VERSION").unwrap_or_default().to_string(),
    })
}

type Callback = Box<dyn Fn(&[ServerInfo]) + Send + Sync>;

/// Browses for servers in the background.
pub struct Browser {
    daemon: ServiceDaemon,
    servers: Arc<Mutex<HashMap<String, ServerInfo>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    callbacks: Arc<Mutex<Vec<Callback>>>,
}

impl Browser {
    pub fn start() -> Result<Self, Error> {
        let daemon = ServiceDaemon::new()?;
        let rx = daemon.browse(MDNS_SERVICE_TYPE)?;
        let servers: Arc<Mutex<HashMap<String, ServerInfo>>> = Default::default();
        let stop = Arc::new(AtomicBool::new(false));
        let callbacks: Arc<Mutex<Vec<Callback>>> = Default::default();
        let thread = {
            let (servers, stop, callbacks) = (servers.clone(), stop.clone(), callbacks.clone());
            std::thread::Builder::new()
                .name("mdns-browser".into())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let ev = match rx.recv_timeout(Duration::from_millis(250)) {
                            Ok(ev) => ev,
                            Err(flume_err) if flume_err.to_string().contains("disconnected") => break,
                            Err(_) => continue,
                        };
                        let changed = match ev {
                            ServiceEvent::ServiceResolved(svc) => match to_server_info(&svc) {
                                Some(si) => {
                                    log::debug!("server found: {}", si.display_name());
                                    servers.lock().insert(svc.get_fullname().to_string(), si);
                                    true
                                }
                                None => false,
                            },
                            ServiceEvent::ServiceRemoved(_, full) => servers.lock().remove(&full).is_some(),
                            _ => false,
                        };
                        if changed {
                            let list = Self::sorted(&servers);
                            for cb in callbacks.lock().iter() {
                                cb(&list);
                            }
                        }
                    }
                })
                .expect("spawn mdns browser")
        };
        Ok(Self { daemon, servers, stop, thread: Some(thread), callbacks })
    }

    fn sorted(servers: &Mutex<HashMap<String, ServerInfo>>) -> Vec<ServerInfo> {
        let mut v: Vec<_> = servers.lock().values().cloned().collect();
        v.sort_by(|a, b| a.display_name().cmp(&b.display_name()));
        v.dedup_by(|a, b| a.host == b.host && a.id == b.id);
        v
    }

    pub fn servers(&self) -> Vec<ServerInfo> {
        Self::sorted(&self.servers)
    }

    /// Looks up a server by uuid (servers may change their address).
    pub fn find_by_uuid(&self, uuid: &str) -> Option<ServerInfo> {
        self.servers().into_iter().find(|s| s.uuid == uuid)
    }

    pub fn on_change(&self, f: impl Fn(&[ServerInfo]) + Send + Sync + 'static) {
        self.callbacks.lock().push(Box::new(f));
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.daemon.stop_browse(MDNS_SERVICE_TYPE);
        let _ = self.daemon.shutdown();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs multicast on the test machine: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn announce_and_browse() {
        let info = ServerInfo { id: 7, name: "ag-test".into(), uuid: "u-1".into(), ..Default::default() };
        let _a = Announcer::start(info).unwrap();
        let b = Browser::start().unwrap();
        let mut found = None;
        for _ in 0..50 {
            found = b.find_by_uuid("u-1");
            if found.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let s = found.expect("server not discovered");
        assert_eq!(s.id, 7);
        assert_eq!(s.name, "ag-test");
    }
}
