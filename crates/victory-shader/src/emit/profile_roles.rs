//! The roles a title profile gives programs that the translation treats in its own way
//! (`victory_profile`): which programs take the wave-wide form on a 32-lane host, and the
//! patches of a program's code applied before it is translated. Without a profile no program
//! plays a role and none is patched: the translation is the same for every title.

use victory_profile::{CodePatch, ShaderId};

/// Programs of groups of 64 that take the wave-wide form on a 32-lane host.
pub(super) const SCENE_KERNEL_64: &str = "scene_kernel_64";
/// Programs of groups of 128 that take the wave-wide form on a 32-lane host.
pub(super) const WAVE_WIDE: &str = "wave_wide";
/// Programs refused otherwise that take the wave-wide form (`VICTORY_WAVE_WIDE_REFUSED`).
pub(super) const WAVE_WIDE_REFUSED: &str = "wave_wide_refused";
/// A tile-list program whose wave-wide slot allocation is replaced by one slot per lane
/// (`VICTORY_WATER_TILE_APPEND`).
pub(super) const TILE_LIST_APPEND: &str = "tile_list_append";
/// The same program's class test sending tiles with local lights to the plain list
/// (`VICTORY_WATER_LOCAL_PLAIN`).
pub(super) const TILE_LIST_LOCAL_PLAIN: &str = "tile_list_local_plain";
/// Tiled light programs whose single writing lane becomes every lane
/// (`VICTORY_WATER_ALL_WRITE`).
pub(super) const TILED_LIGHT_WRITERS: &str = "tiled_light_writers";
/// Programs of groups of two console waves whose halves meet per console wave where not every
/// thread of the group arrives (`VICTORY_MEET_LOWERING`, [`super::lower::with_half_meets`]).
pub(super) const MEET_LOWERING: &str = "meet_lowering";
/// Programs whose rays are shadow rays, by name (`VICTORY_SHADOW_RAYS_LIT`).
pub(super) const SHADOW_RAYS: &str = "shadow_rays";

/// Whether the program of container digest `digest` plays `role` in the run's profile.
pub(super) fn plays(digest: &[u8; 16], role: &str) -> bool {
    victory_profile::get().is_some_and(|p| p.plays(ShaderId::Digest(*digest), role))
}

/// Whether the profile names a program for `role` by its name, and `container` holds one of
/// those names (each starting with the compute prefix `CS_`).
pub(super) fn named_in(container: &[u8], role: &str) -> bool {
    let Some(profile) = victory_profile::get() else { return false };
    let names: Vec<(usize, u64)> = profile
        .shaders(role)
        .iter()
        .filter_map(|id| match *id {
            ShaderId::Name { len, fnv } => Some((len as usize, fnv)),
            _ => None,
        })
        .collect();
    !names.is_empty()
        && container.windows(3).enumerate().any(|(at, w)| {
            w == b"CS_" && names.iter().any(|&(len, fnv)| container.get(at..at + len).is_some_and(|name| fnv1a(name) == fnv))
        })
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
}

/// Applies the profile's patches for `role` to the code of the program of digest `digest`:
/// all of them where every one's `expect` bytes are in place, else none. Whether any applied.
pub(super) fn patch(digest: &[u8; 16], role: &str, code: &mut [u8]) -> bool {
    let Some(profile) = victory_profile::get() else { return false };
    let patches = profile.code_patches(role, ShaderId::Digest(*digest));
    !patches.is_empty() && apply(patches, code)
}

fn apply(patches: &[CodePatch], code: &mut [u8]) -> bool {
    let fits = |p: &CodePatch| {
        let at = p.offset as usize;
        p.expect.len() == p.replace.len() && code.get(at..at + p.expect.len()) == Some(p.expect.as_slice())
    };
    if !patches.iter().all(fits) {
        return false;
    }
    for p in patches {
        let at = p.offset as usize;
        code[at..at + p.replace.len()].copy_from_slice(&p.replace);
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(offset: u32, expect: &[u8], replace: &[u8]) -> CodePatch {
        CodePatch { offset, expect: expect.to_vec(), replace: replace.to_vec() }
    }

    #[test]
    fn patches_apply_only_where_every_expected_byte_is_in_place() {
        let mut code = vec![0u8, 1, 2, 3, 4, 5, 6, 7];
        assert!(apply(&[p(0, &[0, 1], &[9, 9]), p(6, &[6, 7], &[8, 8])], &mut code));
        assert_eq!(code, [9, 9, 2, 3, 4, 5, 8, 8]);
        // One that does not match: none applies.
        let mut code = vec![0u8, 1, 2, 3];
        assert!(!apply(&[p(0, &[0, 1], &[9, 9]), p(2, &[7, 7], &[8, 8])], &mut code));
        assert_eq!(code, [0, 1, 2, 3]);
        // Past the end, or of another length: none.
        assert!(!apply(&[p(3, &[3, 4], &[0, 0])], &mut code));
        assert!(!apply(&[p(0, &[0], &[1, 1])], &mut code));
    }

    #[test]
    fn without_a_profile_nothing_plays_and_nothing_is_patched() {
        // (No profile is installed in the translator's tests.)
        let mut code = vec![1u8; 8];
        assert!(!plays(&[0; 16], WAVE_WIDE));
        assert!(!patch(&[0; 16], TILED_LIGHT_WRITERS, &mut code));
        assert!(!named_in(b"..CS_Anything..", SHADOW_RAYS));
    }
}
