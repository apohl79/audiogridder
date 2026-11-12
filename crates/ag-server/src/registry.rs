//! Known plugins and the factories able to instantiate them.

use std::sync::Arc;

use ag_protocol::types::PluginDescription;
use parking_lot::RwLock;

use crate::processor::builtin::{self, BuiltinFactory};
use crate::processor::{PluginFactory, PluginInstance};

pub struct PluginRegistry {
    factories: Vec<Box<dyn PluginFactory>>,
    known: RwLock<Vec<PluginDescription>>,
}

impl PluginRegistry {
    /// A registry with only the builtin plugins.
    pub fn builtin() -> Arc<Self> {
        Arc::new(Self { factories: vec![Box::new(BuiltinFactory)], known: RwLock::new(builtin::descriptions()) })
    }

    pub fn new(factories: Vec<Box<dyn PluginFactory>>) -> Self {
        let mut all: Vec<Box<dyn PluginFactory>> = vec![Box::new(BuiltinFactory)];
        all.extend(factories);
        Self { factories: all, known: RwLock::new(builtin::descriptions()) }
    }

    /// Replaces the scanned plugins (builtins are always kept).
    pub fn set_plugins(&self, mut plugins: Vec<PluginDescription>) {
        let mut all = builtin::descriptions();
        plugins.retain(|p| !p.id.starts_with("builtin:"));
        plugins.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        all.extend(plugins);
        *self.known.write() = all;
    }

    pub fn plugins(&self) -> Vec<PluginDescription> {
        self.known.read().clone()
    }

    pub fn find(&self, id: &str) -> Option<PluginDescription> {
        self.known.read().iter().find(|p| p.id == id).cloned()
    }

    pub fn create(&self, desc: &PluginDescription, channels: usize) -> Result<Box<dyn PluginInstance>, String> {
        let f = self
            .factories
            .iter()
            .find(|f| f.handles(&desc.id))
            .ok_or_else(|| format!("no factory for plugin {}", desc.id))?;
        f.create(desc, channels)
    }
}

impl<T: PluginFactory> PluginFactory for Arc<T> {
    fn format(&self) -> &'static str {
        (**self).format()
    }

    fn handles(&self, id: &str) -> bool {
        (**self).handles(id)
    }

    fn create(&self, desc: &PluginDescription, channels: usize) -> Result<Box<dyn PluginInstance>, String> {
        (**self).create(desc, channels)
    }
}
