//! The title's GPU-driven culling chain never runs without its pipelines
//! (`VICTORY_CULL_FIRST`, on by default; `=0` or `=off` disables it).
//!
//! Ported from VODKA (`larp-gpu/src/cullfirst.rs`, GPL-3.0-or-later;
//! originally from DILIH's `DILIH_CULL_FIRST` / `cullwatch`).
//!
//! Each frame the title builds a depth pyramid (`CS_InitDepthPyramid3x3`,
//! `CS_DepthPyramid2`/`4`, `PS_DownsampleMinDepth`), resets its counts
//! (`CS_InitBatchCullDispatchArgs`, `CS_BatchCullInitArgs`,
//! `CS_InitTotalCulledMeshlets`, `CS_ClearCulledMeshletOffsets`,
//! `CS_AllocBatchCSCullOutput`) and culls (`CS_BatchCullMeshlets` and its
//! forms, `CS_Prop_`/`Tree_`/`Grass_`/`Slod_`/`Simple_BatchCull`,
//! `CS_Visibility`, `CS_CullMaskPass`) into the counts its indirect mesh
//! dispatches read. One of them dropped leaves those draws with another
//! frame's counts: trees and objects flicker in and out. So a pipeline with
//! one of these programs is waited for synchronously before its first
//! dispatch and prioritized ahead of cold shaders.

use std::sync::{Arc, OnceLock};

use super::Shader;

/// The program name a shader container carries (`group:Name_hash`, ending
/// in `_Wrapped` in the container).
pub(crate) fn program_name(container: &[u8]) -> Option<&str> {
    const END: &[u8] = b"_Wrapped";
    let at = container.windows(END.len()).position(|w| w == END)?;
    let start = container[..at]
        .iter()
        .rposition(|&b| !(b.is_ascii_alphanumeric() || b == b'_' || b == b':'))
        .map_or(0, |i| i + 1);
    (at - start >= 4)
        .then(|| std::str::from_utf8(&container[start..at]).ok())
        .flatten()
}

/// A program name without its group (`group:`) and its 8-hex-digit hash suffix (`_445ed429`).
fn bare(name: &str) -> &str {
    let name = name.rsplit(':').next().unwrap_or(name);
    match name.rsplit_once('_') {
        Some((head, tail)) if tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_hexdigit()) => head,
        _ => name,
    }
}

/// Whether the program named `name` builds the depth pyramid, resets the
/// culling counts, or culls visibility/meshlets.
pub(crate) fn in_chain(name: &str) -> bool {
    let n = bare(name);
    let has = |s: &str| n.contains(s);
    has("DepthPyramid")
        || has("DownsampleMinDepth")
        || has("HiZ")
        || has("Hiz")
        || has("BatchCull")
        || has("CullMeshlets")
        || has("CulledMeshlet")
        || has("BatchCSCull")
        || has("BatchNoCull")
        || has("CullMaskPass")
        || n == "CS_Visibility"
}

/// Whether a `stage` shader with `container` is part of the culling chain
/// (compute and pixel programs only).
pub(crate) fn of_container(stage: &str, container: &[u8]) -> bool {
    matches!(stage, "compute" | "pixel") && program_name(container).is_some_and(in_chain)
}

/// Whether any shader in `shaders` belongs to the GPU culling chain.
pub(crate) fn in_shaders(shaders: &[Arc<Shader>]) -> bool {
    shaders.iter().any(|s| of_container(s.stage, &s.container))
}

/// `VICTORY_CULL_FIRST` (on by default; `=0` / `=off` / `=false` / `=no` disables).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let off = std::env::var("VICTORY_CULL_FIRST").is_ok_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "0" | "off" | "false" | "no"
            )
        });
        let on = !off;
        tracing::info!(
            on,
            "culling: the title's culling chain waits for its pipelines and is never skipped (VICTORY_CULL_FIRST)"
        );
        on
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_read_from_the_container() {
        assert_eq!(
            program_name(b"\0\x01billboard_nobump:CS_RaytracingResolve_a56bfb9c_Wrapped\0"),
            Some("billboard_nobump:CS_RaytracingResolve_a56bfb9c")
        );
        assert_eq!(program_name(b"nothing here"), None);
    }

    #[test]
    fn the_chain_is_known_by_name() {
        for n in [
            "g:CS_InitDepthPyramid3x3_0123abcd",
            "CS_DepthPyramid4",
            "PS_DownsampleMinDepth",
            "CS_InitBatchCullDispatchArgs",
            "CS_BatchCullInitArgs",
            "CS_InitTotalCulledMeshlets",
            "CS_ClearCulledMeshletOffsets",
            "CS_AllocBatchCSCullOutput",
            "x:CS_BatchCullMeshlets_Prev_deadbeef",
            "CS_Tree_BatchCull",
            "CS_Visibility",
            "CS_CullMaskPass",
        ] {
            assert!(in_chain(n), "{n}");
        }
        for n in [
            "CS_LodBlend",
            "CS_RaytracingResolve",
            "PS_Visibility2",
            "CS_Tonemap_0123abcd",
        ] {
            assert!(!in_chain(n), "{n}");
        }
        assert!(of_container("compute", b"a:CS_Tree_BatchCull_0123abcd_Wrapped"));
        assert!(!of_container("vertex", b"a:CS_Tree_BatchCull_0123abcd_Wrapped"));
    }
}
