//! Free functions that resolve a key against one or more layers.

use crate::settings::Settings;

/// Looks `key` up in a single layer. An empty value counts as unset.
pub fn lookup(layer: &Settings, key: &str) -> Option<&str> {
    layer.get(key).filter(|value| !value.is_empty())
}

/// Resolves `key` against the user layer first, then the defaults.
pub fn layered(user: &Settings, defaults: &Settings, key: &str) -> Option<&str> {
    lookup(user, key).or_else(|| lookup(defaults, key))
}

/// The resolved value, or `fallback` when the key is unset.
pub fn or_fallback(value: Option<&str>, fallback: &str) -> &str {
    value.unwrap_or(fallback)
}
