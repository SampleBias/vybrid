//! Key/value settings resolved through a user layer and built-in defaults.

mod resolve;
mod settings;

pub use resolve::{layered, lookup, or_fallback};
pub use settings::Settings;

/// A user layer stacked on top of the defaults.
#[derive(Debug, Default, Clone)]
pub struct Profile {
    user: Settings,
    defaults: Settings,
}

impl Profile {
    pub fn new(user: Settings, defaults: Settings) -> Self {
        Self { user, defaults }
    }

    /// Resolves `key` through both layers.
    pub fn get(&self, key: &str) -> Option<&str> {
        layered(&self.user, &self.defaults, key)
    }

    /// Resolves `scope.key` first and falls back to the unscoped `key`,
    /// so `editor.theme` can override `theme` for one part of the app.
    pub fn get_scoped(&self, scope: &str, key: &str) -> Option<&str> {
        let scoped = format!("{scope}.{key}");
        layered(&self.user, &self.defaults, &scoped).or_else(|| self.get(key))
    }

    /// One `key = value` line per key known to either layer, sorted by key.
    pub fn describe(&self) -> String {
        let mut keys: Vec<&str> = self.user.keys().chain(self.defaults.keys()).collect();
        keys.sort_unstable();
        keys.dedup();
        keys.iter()
            .map(|key| format!("{key} = {}\n", or_fallback(self.get(key), "<unset>")))
            .collect()
    }
}
