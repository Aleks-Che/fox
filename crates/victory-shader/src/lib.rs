//! Xbox Series shaders to host shaders.
//!
//! An Xbox Series shader is a standard DXBC container ([`dxbc`]). Its `DXIL`
//! part ([`dxil`]) may carry Xbox additions around the LLVM bitcode: an
//! `XDAT` table before it indexing blobs after it, among them `xbop`
//! (compiler options) and the zlib-compressed GFX10 code. The bitcode may use
//! console-only intrinsics, so the GFX10 code is translated in general.

pub mod bvh;
pub mod dxbc;
pub mod dxil;
pub mod emit;
pub mod fold;
pub mod gfx10;
pub mod io;
pub mod ir;
pub mod native;
pub mod resource;
pub(crate) mod scope;
pub mod spill;
pub mod structure;

pub use dxbc::{Container, FourCC, Part};
pub use dxil::{DxilProgram, ShaderKind, XboxExtras};
pub use native::{
    HwStage, LooseMetadata, NativeProgram, ResourceType, RootParam, RootType, UsedResource,
    loose_compute, loose_metadata, native_programs,
};

/// Subsystem sources included per-program via [`emit::rules_for`] rather than
/// hashed into every shader's global key: `emit/own_bits.rs` for wave64 CS
/// of more than 32 threads on wave32 hosts, `emit/intersect.rs` for BVH
/// ray-intersection opcodes, `emit/lower/pair.rs` for the lane-pair form of
/// wave64 CS on wave32 hosts, `emit/water_tile_append.rs` for the one
/// transmission tile container, `emit/lower/cube_array.rs` for cube-array
/// image sites, `emit/lower/minmax.rs` for float min/max/med3 rewrites,
/// `emit/lower/round16.rs` for MODE writes, `emit/lower/buffer_store.rs` for
/// typed buffer stores and `emit/lower/memory.rs` for LDS atomic subtraction.
pub(crate) const SCOPED_OWN_BITS: &str = include_str!("emit/own_bits.rs");
pub(crate) const SCOPED_INTERSECT: &str = include_str!("emit/intersect.rs");
pub(crate) const SCOPED_PAIR: &str = include_str!("emit/lower/pair.rs");
pub(crate) const SCOPED_WATER_TILE: &str = include_str!("emit/water_tile_append.rs");
pub(crate) const SCOPED_CUBE_ARRAY: &str = include_str!("emit/lower/cube_array.rs");
pub(crate) const SCOPED_MINMAX: &str = include_str!("emit/lower/minmax.rs");
pub(crate) const SCOPED_ROUND16: &str = include_str!("emit/lower/round16.rs");
pub(crate) const SCOPED_BUFFER_STORE: &str = include_str!("emit/lower/buffer_store.rs");
pub(crate) const SCOPED_MEMORY: &str = include_str!("emit/lower/memory.rs");
pub(crate) const SCOPED_RAYQUERY: &str = include_str!("emit/rayquery.rs");
pub(crate) const SCOPED_SITES_PLAN: &str = include_str!("emit/sites/plan.rs");
pub(crate) const SCOPED_MESHEXACT: &str = include_str!("emit/meshexact.rs");
pub(crate) const SCOPED_MESHCOUNTS: &str = include_str!("emit/meshcounts.rs");
pub(crate) const SCOPED_PERM: &str = include_str!("emit/lower/perm.rs");
pub(crate) const SCOPED_REFLECTION_FULLRES: &str = include_str!("emit/reflection_fullres.rs");
/// Scoped source of `emit/postfx.rs`, hashed per-program inside [`emit::postfx_key`]
/// only when at least one post-processing strip is active (0% invalidation when all
/// effects remain ON).
pub const SCOPED_POSTFX: &str = include_str!("emit/postfx.rs");

/// The translator's core sources, by which translations kept on disk tell
/// whether this translator made them (`victory-gpu`'s `shader_cache`): a
/// rebuild that changed no file here keeps them.
///
/// Excluded here (all verified in `tests/sources.rs`):
/// - Data files of rules by hash (`emit/by_hash/*.rs`): keyed per program via
///   [`emit::rules_for`].
/// - Scoped subsystem implementations ([`scoped_sources`]): keyed per matching
///   program inside [`emit::rules_for`].
/// - Auxiliary/test/non-translator sources ([`aux_sources`]): never executed
///   by [`emit::translate`].
pub fn sources() -> &'static [&'static str] {
    &[
        include_str!("bvh.rs"),
        include_str!("dxbc.rs"),
        include_str!("dxil.rs"),
        include_str!("emit/bitcode.rs"),
        include_str!("emit/bitcode/census.rs"),
        include_str!("emit/bitcode/opt.rs"),
        include_str!("emit/bitcode/opt/guarded_facts.rs"),
        include_str!("emit/by_hash.rs"),
        include_str!("emit/container.rs"),
        include_str!("emit/cost.rs"),
        include_str!("emit/descriptor_data.rs"),
        include_str!("emit/lower.rs"),
        include_str!("emit/lower/amd.rs"),
        include_str!("emit/lower/analysis.rs"),
        include_str!("emit/lower/trips.rs"),
        include_str!("emit/lds.rs"),
        include_str!("emit/mesh_link.rs"),
        include_str!("emit/mod.rs"),
        include_str!("emit/sampler.rs"),
        include_str!("emit/shader.rs"),
        include_str!("emit/sites.rs"),
        include_str!("emit/threading.rs"),
        include_str!("emit/wave.rs"),
        include_str!("fold.rs"),
        include_str!("gfx10/fields.rs"),
        include_str!("gfx10/mod.rs"),
        include_str!("gfx10/opcodes.rs"),
        include_str!("gfx10/sp3.rs"),
        include_str!("io.rs"),
        include_str!("ir.rs"),
        include_str!("lib.rs"),
        include_str!("native.rs"),
        include_str!("resource.rs"),
        include_str!("scope.rs"),
        include_str!("spill.rs"),
        include_str!("structure.rs"),
    ]
}

/// Optional translation subsystems hashed per-program in [`emit::rules_for`]
/// rather than globally in [`sources`].
pub fn scoped_sources() -> &'static [&'static str] {
    &[
        SCOPED_OWN_BITS,
        SCOPED_INTERSECT,
        SCOPED_PAIR,
        SCOPED_WATER_TILE,
        SCOPED_CUBE_ARRAY,
        SCOPED_MINMAX,
        SCOPED_ROUND16,
        SCOPED_BUFFER_STORE,
        SCOPED_MEMORY,
        SCOPED_RAYQUERY,
        SCOPED_SITES_PLAN,
        SCOPED_MESHEXACT,
        SCOPED_MESHCOUNTS,
        SCOPED_PERM,
        SCOPED_REFLECTION_FULLRES,
        SCOPED_POSTFX,
    ]
}

/// Crate source files outside shader translation (`emit::translate`): offline
/// tests, the host D3D12 test runner (`emit/host.rs`, compiled in prod on
/// Windows through the `host` feature but never changing a translation's
/// output), the DXIL validator wrapper (`emit/validator.rs`, tests only) and
/// the synthetic geometry shader `rect_list_gs` (`emit/rect.rs`, a separate
/// entry point whose bytes self-invalidate through `pipeline/library.rs`'s
/// name). The disputed diagnostics/structure files (`bitcode/census.rs`,
/// `fold.rs`, `spill.rs`, `lower/trips.rs`) stay core conservatively.
pub fn aux_sources() -> &'static [&'static str] {
    &[
        include_str!("emit/census_tests.rs"),
        include_str!("emit/crosslane_tests.rs"),
        include_str!("emit/cube_lod_tests.rs"),
        include_str!("emit/diff_tests.rs"),
        include_str!("emit/dims_tests.rs"),
        include_str!("emit/ds_permute_tests.rs"),
        include_str!("emit/filter3d_tests.rs"),
        include_str!("emit/folded_join_tests.rs"),
        include_str!("emit/folded_tests.rs"),
        include_str!("emit/host.rs"),
        include_str!("emit/intersect_tests.rs"),
        include_str!("emit/lds_loop_tests.rs"),
        include_str!("emit/lds_sub_tests.rs"),
        include_str!("emit/lower/buffer_store_tests.rs"),
        include_str!("emit/lower/tests.rs"),
        include_str!("emit/permlane_tests.rs"),
        include_str!("emit/probe_tests.rs"),
        include_str!("emit/rect.rs"),
        include_str!("emit/sample_offsets_tests.rs"),
        include_str!("emit/size_tests.rs"),
        include_str!("emit/validator.rs"),
        include_str!("emit/valu_tests.rs"),
        include_str!("emit/valu_tests/cost_checks.rs"),
        include_str!("emit/water_tiles_tests.rs"),
        include_str!("emit/waterfall_tests.rs"),
        include_str!("emit/wave64_tests.rs"),
        include_str!("emit/wave64_tests/lockstep_tests.rs"),
    ]
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ShaderError {
    #[error("not a DXBC container")]
    NotDxbc,
    #[error("malformed shader: {0}")]
    Malformed(&'static str),
    #[error("GFX10 code at {offset:#x}: {reason}")]
    Isa { offset: usize, reason: &'static str },
    /// Valid code the translator cannot handle yet: an opcode name or a construct.
    #[error("GFX10 code at {offset:#x}: {what} is not supported")]
    Unsupported { offset: usize, what: &'static str },
}
