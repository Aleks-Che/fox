//! What the title profile says of the title's shaders, for the GPU crate
//! (`docs/title-profile-format.md`): which shaders play a role, by the hash
//! the frame listings print or by name. Without a profile no shader plays any
//! role, and each feature that needs one says once that it is off.
//!
//! The roles are read from the profile once, at the first question (the
//! profile is installed before any shader is made), into a table that is
//! then only read: no lock and no allocation per draw.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use victory_profile::ShaderId;

/// One role's shaders.
#[derive(Default)]
struct Role {
    ids: HashSet<u64>,
    /// The same, as the 16 hex digits the frame listings print.
    hashes: Vec<String>,
    names: Vec<crate::ambient::Name>,
}

fn table() -> &'static HashMap<String, Role> {
    static TABLE: OnceLock<HashMap<String, Role>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table: HashMap<String, Role> = HashMap::new();
        let Some(profile) = victory_profile::get() else {
            return table;
        };
        for role in profile.roles() {
            let entry = table.entry(role.to_owned()).or_default();
            for id in profile.shaders(role) {
                match *id {
                    ShaderId::Hash(h) => {
                        if entry.ids.insert(h) {
                            entry.hashes.push(format!("{h:016x}"));
                        }
                    }
                    ShaderId::Name { len, fnv } => entry.names.push(crate::ambient::Name { len: len as usize, fnv }),
                    ShaderId::Digest(_) => {}
                }
            }
        }
        table
    })
}

/// A shader's id from the 16 hex digits the frame listings print.
fn hash_id(hash: &str) -> Option<u64> {
    if hash.len() == 16 { u64::from_str_radix(hash, 16).ok() } else { None }
}

/// Whether the shader whose listed hash is `hash` plays `role`.
pub(crate) fn plays(hash: &str, role: &str) -> bool {
    match (table().get(role), hash_id(hash)) {
        (Some(r), Some(id)) => r.ids.contains(&id),
        _ => false,
    }
}

/// The listed hashes (16 hex digits) of the shaders that play `role`.
pub(crate) fn hashes(role: &str) -> &'static [String] {
    table().get(role).map_or(&[], |r| r.hashes.as_slice())
}

/// The name the profile gives for `role` (the first, if it gives several).
pub(crate) fn name(role: &str) -> Option<crate::ambient::Name> {
    table().get(role).and_then(|r| r.names.first().copied())
}

/// Says once that `feature` is off for want of a title profile, or of the
/// roles it needs in it. Called from the features' one-time checks only
/// (each feature asks [`has`] once into a `OnceLock`), never per draw.
pub(crate) fn without(feature: &'static str) {
    tracing::info!(
        profile = victory_profile::get().is_some(),
        "{feature}: off, as the title profile names no shaders for it (docs/title-profile-format.md)"
    );
}

/// Whether the profile names any shader for `role`; if not, says once (from
/// the caller's `OnceLock`) that `feature` is off.
pub(crate) fn has(role: &str, feature: &'static str) -> bool {
    let any = table().get(role).is_some_and(|r| !r.ids.is_empty() || !r.names.is_empty());
    if !any {
        without(feature);
    }
    any
}
