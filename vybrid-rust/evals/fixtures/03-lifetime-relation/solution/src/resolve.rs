//! Free functions that resolve a key against one or more layers.

use crate::settings::Settings;

/// Looks `key` up in a single layer. An empty value counts as unset.
///
/// The result borrows from `layer` only, so `key` may be a temporary.
pub fn lookup<'a>(layer: &'a Settings, key: &str) -> Option<&'a str> {
    layer.get(key).filter(|value| !value.is_empty())
}

/// Resolves `key` against the user layer first, then the defaults.
///
/// The result may come from either layer, so both share one lifetime.
pub fn layered<'a>(user: &'a Settings, defaults: &'a Settings, key: &str) -> Option<&'a str> {
    lookup(user, key).or_else(|| lookup(defaults, key))
}

/// The resolved value, or `fallback` when the key is unset.
pub fn or_fallback<'a>(value: Option<&'a str>, fallback: &'a str) -> &'a str {
    value.unwrap_or(fallback)
}
