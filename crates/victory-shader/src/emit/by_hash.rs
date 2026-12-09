//! Rules for single programs, keyed by hash: what of the translator's sources
//! and per-program tables applies to one container, as one digest
//! ([`rules_for`]) that joins the container in its cache entry's key
//! (`victory-gpu`'s `shader_cache`). The general translator sources
//! ([`crate::sources`]) are keyed globally; what only some programs reach is
//! keyed here, under the same gates `translate` reaches it by:
//!
//! - the per-program tables of [`by_hash`]'s data modules (the entries of
//!   `emit/by_hash/*.rs`): a program's key takes the entries that match it, so
//!   an edit of one entry invalidates only the programs it names;
//! - the scoped subsystem sources ([`crate::scoped_sources`]): a program's key
//!   takes the BLAKE3 of a subsystem's source only when the program reaches
//!   that subsystem (a wave64 compute program of several host waves for
//!   `own_bits` and `pair`, BVH node tests for `intersect`, cube image sites
//!   for `cube_array`, float min/max/med3 for `minmax`, MODE writes for
//!   `round16`, typed buffer stores for `buffer_store`, `ds_sub_u32` for
//!   `memory`, the one transmission tile container for `water_tile_append`).
//!
//! A container nothing applies to keys [`NO_RULES`]. The gates here are
//! conservative supersets of the ones `translate` reaches the subsystems by
//! (a feature scan of the program's console code, not the lowering's own
//! analyses): a program may carry a digest it does not use, never miss one it
//! does. `tests/sources.rs` audits that core reaches the scoped subsystems
//! only at the known sites.

use crate::dxbc::{Container, FourCC};
use crate::native::{HwStage, NativeProgram, StageIo};

// The per-program tables: data entries, not translator sources. Each program's
// key takes the entries that match it (below); `crate::sources` holds none of
// them (`tests/sources.rs`).
pub(crate) mod face_programs;
pub(crate) mod last_resort;
pub(crate) mod unfolded;
pub(crate) mod water_tile;
pub(crate) mod wide_groups;
pub(crate) mod wide_skip;
pub(crate) mod write_only;

/// [`rules_for`] of a program nothing applies to.
pub const NO_RULES: [u8; 32] = [0; 32];

/// The scoped subsystem sources' digests, computed once each.
fn scoped_digest(cell: &'static std::sync::OnceLock<[u8; 32]>, text: &'static str) -> &'static [u8; 32] {
    cell.get_or_init(|| *blake3::hash(text.as_bytes()).as_bytes())
}

fn scoped_own_bits() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_OWN_BITS)
}

fn scoped_intersect() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_INTERSECT)
}

fn scoped_pair() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_PAIR)
}

fn scoped_water_tile() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_WATER_TILE)
}

fn scoped_cube_array() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_CUBE_ARRAY)
}

fn scoped_minmax() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_MINMAX)
}

fn scoped_round16() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_ROUND16)
}

fn scoped_buffer_store() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_BUFFER_STORE)
}

fn scoped_memory() -> &'static [u8; 32] {
    static DIGEST: std::sync::OnceLock<[u8; 32]> = std::sync::OnceLock::new();
    scoped_digest(&DIGEST, crate::SCOPED_MEMORY)
}

/// The program `translate` builds from a container: its first vertex, pixel,
/// compute or mesh program (`emit::translate_plain`), or none.
fn translated_program(c: &Container) -> Option<NativeProgram> {
    let dxil = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
    crate::native_programs(dxil.data)
        .ok()?
        .into_iter()
        .find(|p| matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms))
}

/// The threads to a group of a compute program (0 of any other stage).
fn cs_threads(program: Option<&NativeProgram>) -> u32 {
    match program.map(|p| &p.io) {
        Some(StageIo::Cs(cs)) => cs.threads.iter().product::<u32>(),
        _ => 0,
    }
}

/// What of the console code reaches the scoped subsystems: a scan of the
/// program's instructions, a conservative superset of the lowering's own
/// analyses (which decide per site, not per program).
#[derive(Default)]
struct Features {
    /// `image_bvh_intersect_ray` / `image_bvh64_intersect_ray` (`intersect`).
    bvh: bool,
    /// A cube image site, `dim` 3 (`cube_array`).
    cube: bool,
    /// Float maximum, minimum or median of three (`minmax`).
    minmax: bool,
    /// A MODE write: `s_round_mode` or `s_setreg*` (`round16`).
    round16: bool,
    /// A typed-format buffer store (`buffer_store`).
    buffer_store: bool,
    /// `ds_sub_u32`, an LDS atomic subtraction (`memory`).
    memory: bool,
}

impl Features {
    /// Every feature: what a program that does not decode conservatively
    /// carries (its translation fails anyway; the key must not be the one of
    /// a program that reaches nothing).
    const ALL: Self = Self {
        bvh: true,
        cube: true,
        minmax: true,
        round16: true,
        buffer_store: true,
        memory: true,
    };
}

fn scan_features(code: &[u8]) -> Features {
    let Ok(list) = crate::gfx10::decode(code) else {
        return Features::ALL;
    };
    let mut f = Features::default();
    for inst in &list {
        let Some(name) = inst.name() else { continue };
        f.bvh |= matches!(name, "image_bvh_intersect_ray" | "image_bvh64_intersect_ray");
        if let crate::gfx10::Fields::Image { dim, .. } = inst.fields(true) {
            f.cube |= dim == 3;
        }
        f.minmax |= matches!(
            name,
            "v_max_f32" | "v_min_f32" | "v_max3_f32" | "v_min3_f32" | "v_med3_f32"
        ) || name.contains("max_f16")
            || name.contains("min_f16")
            || name.contains("max3_f16")
            || name.contains("min3_f16")
            || name.contains("med3_f16");
        f.round16 |= matches!(name, "s_round_mode" | "s_setreg_imm32_b32" | "s_setreg_b32");
        f.buffer_store |= name.starts_with("buffer_store_format_");
        f.memory |= name == "ds_sub_u32";
    }
    f
}

/// The rules and scoped subsystem sources that apply to `container`, as one
/// digest for its cache entry's key; [`NO_RULES`] when none applies. The
/// tables' entries are fed only when they match this program, the scoped
/// digests only under the gates `translate` reaches them by (supersets: the
/// host's wave size and the switches are in the global key beside this one).
pub fn rules_for(container: &[u8]) -> [u8; 32] {
    let Ok(c) = Container::parse(container) else {
        return NO_RULES;
    };
    // The hash run logs name the program by (`emit::with_program`), beside the
    // digest the container's own header carries (the wide/write-only tables).
    let hash = blake3::hash(container).to_hex();
    let hex16 = &hash[..16];
    let program = translated_program(&c);
    let host32 = super::lower::host_max_wave() == 32;
    let threads = cs_threads(program.as_ref());
    let wave64_cs = program.as_ref().is_some_and(|p| p.wave64 && p.stage == HwStage::Cs);
    let features = program
        .as_ref()
        .map(|p| scan_features(&p.patched_code()))
        .unwrap_or(Features::ALL);

    let mut f = Feed(blake3::Hasher::new());
    let mut any = false;
    macro_rules! tag {
        ($tag:expr) => {{
            f.u64($tag);
            any = true;
        }};
    }

    // The wave-wide default's tables, by the header digest and group size
    // (`emit::wide_by_default`).
    for (want, table) in [
        (64u32, &wide_groups::GROUPS_OF_64[..]),
        (128, &wide_groups::GROUPS_OF_128[..]),
        (512, &wide_groups::GROUPS_OF_512[..]),
    ] {
        if threads == want {
            for entry in table.iter().filter(|e| **e == c.digest) {
                tag!(1);
                f.bytes(entry);
            }
        }
    }
    // The write-only LDS retry's kernels (`emit::known_write_only_kernel`).
    for entry in write_only::WRITE_ONLY_KERNELS.iter().filter(|e| **e == c.digest) {
        tag!(2);
        f.bytes(entry);
    }
    // The LDS bounds' default exemption (`analysis::lds_bounds_exempt`).
    for entry in face_programs::FACE_PROGRAMS.iter().filter(|h| **h == hex16) {
        tag!(3);
        f.bytes(entry.as_bytes());
    }
    // The wave-wide last resort's default skip (`analysis::wide_fallback_skipped`,
    // prefixes) and the LDS last resort's default list (`analysis::last_resort_wanted`).
    for entry in wide_skip::WIDE_SKIP_DEFAULT.iter().filter(|h| hex16.starts_with(*h)) {
        tag!(4);
        f.bytes(entry.as_bytes());
    }
    for entry in last_resort::LAST_RESORT_DEFAULT.iter().filter(|h| hex16.starts_with(*h)) {
        tag!(5);
        f.bytes(entry.as_bytes());
    }
    // The folded form's default skip, by the texts the container holds
    // (`emit::fold_named`).
    for text in unfolded::UNFOLDED_BY_DEFAULT.iter().filter(|t| {
        let t = t.as_bytes();
        c.parts.iter().any(|p| p.data.windows(t.len()).any(|w| w == t))
    }) {
        tag!(6);
        f.bytes(text.as_bytes());
    }
    // The one transmission tile program (`emit::water_tile_append`).
    if c.digest == water_tile::CONTAINER_ID {
        tag!(7);
        f.bytes(&water_tile::CONTAINER_ID);
        f.u64(water_tile::PROGRAM_ID);
        f.usize(water_tile::PROGRAM_BYTES);
    }

    // The scoped subsystems, under the gates `translate` reaches them by.
    // `own_bits`: a wave64 compute program of more than 32 threads on a host
    // of 32-lane waves (`lower.rs`'s exchange, `own_bits::find`).
    if wave64_cs && host32 && threads > 32 {
        tag!(11);
        f.bytes(scoped_own_bits());
    }
    // `intersect`: the console's ray-tracing node test.
    if features.bvh {
        tag!(12);
        f.bytes(scoped_intersect());
    }
    // `pair`: a wave64 compute program of whole console waves on a 32-lane
    // host (`emit_once`'s last form, `widen`'s pairs).
    if wave64_cs && host32 && threads >= 64 && threads % 64 == 0 {
        tag!(13);
        f.bytes(scoped_pair());
    }
    // `water_tile_append`: the one container, on a 32-lane host
    // (`translate_plain`).
    if host32 && c.digest == water_tile::CONTAINER_ID {
        tag!(14);
        f.bytes(scoped_water_tile());
    }
    // `cube_array`: cube image sites.
    if features.cube {
        tag!(15);
        f.bytes(scoped_cube_array());
    }
    // `minmax`: float maximum, minimum, median of three.
    if features.minmax {
        tag!(16);
        f.bytes(scoped_minmax());
    }
    // `round16`: MODE writes.
    if features.round16 {
        tag!(17);
        f.bytes(scoped_round16());
    }
    // `buffer_store`: typed-format buffer stores.
    if features.buffer_store {
        tag!(18);
        f.bytes(scoped_buffer_store());
    }
    // `memory`: LDS atomic subtraction.
    if features.memory {
        tag!(19);
        f.bytes(scoped_memory());
    }

    if any { *f.0.finalize().as_bytes() } else { NO_RULES }
}

/// The encoding [`rules_for`] digests: every number as 8 bytes little-endian,
/// a list with its length first, bytes as they are.
struct Feed(blake3::Hasher);

impl Feed {
    fn u64(&mut self, v: u64) {
        self.0.update(&v.to_le_bytes());
    }

    fn usize(&mut self, v: usize) {
        self.u64(v as u64);
    }

    fn bytes(&mut self, v: &[u8]) {
        self.usize(v.len());
        self.0.update(v);
    }
}
