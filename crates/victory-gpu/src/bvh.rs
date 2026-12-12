//! The console's ray-tracing structure builder (`XboxBvhBuilder.dll`) at its API boundary
//! (`VICTORY_HW_RT=1`, off by default).
//!
//! Adapted from LarpCity / VIctory (GPL-3.0, Darner / VIscosity / lobomfz).
//!
//! When `VICTORY_HW_RT=1` is enabled and the host GPU supports D3D12 Raytracing Tier 1.1+,
//! the title's calls into `XboxBvhBuilder.dll` (`GetRaytracingAccelerationStructurePrebuildInfo`,
//! `BuildRaytracingAccelerationStructure*`, `RehydrateRaytracingAccelerationStructure*`,
//! `CopyRaytracingAccelerationStructure`, and the console validation entry points) are
//! dispatched to [`crate::rt`], which answers prebuild sizes from `ID3D12Device5` and records
//! host DXR 1.1 TLAS/BLAS builds, rehydrates, and compaction copies in place of the console
//! compute builder.
//!
//! When `VICTORY_HW_RT` is unset or `0` (default), or when the host GPU is below DXR Tier 1.1:
//! - [`wanted`] and [`active`] are `false`, [`hook`] returns `None`, and [`crate::rt`] stays
//!   completely inert.
//! - If hooks were already placed before host device creation and the device turns out to be
//!   below Tier 1.1, every hooked entry point forwards transparently to the original
//!   `XboxBvhBuilder.dll` function saved at hook registration time.

#[cfg(feature = "diagnostics")]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Set once the builder's hooks are in place ([`hook`], [`now_hooked`]).
static HOOKED: AtomicBool = AtomicBool::new(false);

/// Saved original `XboxBvhBuilder.dll` entry points, used for transparent
/// fallback when the host GPU does not support DXR Tier 1.1+.
static REAL_PREBUILD: AtomicUsize = AtomicUsize::new(0);
static REAL_BUILD_BATCHED: AtomicUsize = AtomicUsize::new(0);
static REAL_BUILD_SINGLE: AtomicUsize = AtomicUsize::new(0);
static REAL_REHYDRATE_BATCHED2X: AtomicUsize = AtomicUsize::new(0);
static REAL_REHYDRATE_BATCHED: AtomicUsize = AtomicUsize::new(0);
static REAL_REHYDRATE_SINGLE: AtomicUsize = AtomicUsize::new(0);
static REAL_COPY: AtomicUsize = AtomicUsize::new(0);
static REAL_CPU_VALIDATE: AtomicUsize = AtomicUsize::new(0);
static REAL_VALIDATE_REHYDRATE: AtomicUsize = AtomicUsize::new(0);

const PREBUILD_PREFIX: &str = "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@";
const BUILD_BATCHED_PREFIX: &str = "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@";
const BUILD_SINGLE_PREFIX: &str = "?BuildRaytracingAccelerationStructure@XboxBvhBuilder@@";
const REHYDRATE_BATCHED2X_PREFIX: &str = "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@";
const REHYDRATE_BATCHED_PREFIX: &str = "?RehydrateRaytracingAccelerationStructureBatchedX@XboxBvhBuilder@@";
const REHYDRATE_SINGLE_PREFIX: &str = "?RehydrateRaytracingAccelerationStructureX@XboxBvhBuilder@@";
const COPY_PREFIX: &str = "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@";
const CPU_VALIDATE_PREFIX: &str = "?CpuValidateResultX@XboxBvhBuilder@@";
const VALIDATE_REHYDRATE_PREFIX: &str = "?ValidateRehydrateAccelerationStructureBuildDesc@XboxBvhBuilder@@";

/// Whether hardware ray tracing (`VICTORY_HW_RT=1`) is requested and not
/// disqualified by the host GPU's ray-tracing tier (`victory_shader::emit::hw_rt`).
pub fn wanted() -> bool {
    victory_shader::emit::hw_rt()
}

/// Whether `XboxBvhBuilder.dll` calls have been hooked for host ray tracing.
pub fn hooked() -> bool {
    HOOKED.load(Ordering::Acquire)
}

/// Whether hardware ray tracing is both hooked and enabled on this host.
pub fn active() -> bool {
    hooked() && wanted()
}

/// Matches an `XboxBvhBuilder.dll` export name to `(saved_real_slot, wrapper_address)`.
fn wrapper_of(symbol: &str) -> Option<(&'static AtomicUsize, usize)> {
    if symbol.starts_with(PREBUILD_PREFIX) {
        Some((&REAL_PREBUILD, prebuild as *const () as usize))
    } else if symbol.starts_with(BUILD_BATCHED_PREFIX) {
        Some((&REAL_BUILD_BATCHED, build as *const () as usize))
    } else if symbol.starts_with(BUILD_SINGLE_PREFIX) {
        Some((&REAL_BUILD_SINGLE, build_single as *const () as usize))
    } else if symbol.starts_with(REHYDRATE_BATCHED2X_PREFIX) {
        Some((&REAL_REHYDRATE_BATCHED2X, rehydrate as *const () as usize))
    } else if symbol.starts_with(REHYDRATE_BATCHED_PREFIX) {
        Some((&REAL_REHYDRATE_BATCHED, rehydrate_batched as *const () as usize))
    } else if symbol.starts_with(REHYDRATE_SINGLE_PREFIX) {
        Some((&REAL_REHYDRATE_SINGLE, rehydrate_single as *const () as usize))
    } else if symbol.starts_with(COPY_PREFIX) {
        Some((&REAL_COPY, copy as *const () as usize))
    } else if symbol.starts_with(CPU_VALIDATE_PREFIX) {
        Some((&REAL_CPU_VALIDATE, cpu_validate_result as *const () as usize))
    } else if symbol.starts_with(VALIDATE_REHYDRATE_PREFIX) {
        Some((&REAL_VALIDATE_REHYDRATE, validate_rehydrate as *const () as usize))
    } else {
        None
    }
}

/// Returns our host DXR wrapper address to bind in place of `XboxBvhBuilder.dll`'s
/// `symbol` (saving its original `real` address for fallback), when [`wanted`] is
/// `true`. Returns `None` when `VICTORY_HW_RT` is off or `symbol` is not one of
/// the builder's structure methods.
pub fn hook(symbol: &str, real: usize) -> Option<usize> {
    if !wanted() {
        return None;
    }
    let (slot, wrapper) = wrapper_of(symbol)?;
    slot.store(real, Ordering::Release);
    if !HOOKED.swap(true, Ordering::AcqRel) {
        tracing::info!(
            "ray-tracing structure builder: XboxBvhBuilder.dll hooked for host DXR 1.1+ (VICTORY_HW_RT=1)"
        );
    }
    Some(wrapper)
}

/// Marks the builder's hooks as installed when the caller bound the `extern "system"`
/// entry points directly (storing `console_prebuild` for fallback below DXR Tier 1.1).
pub fn now_hooked(console_prebuild: usize) {
    REAL_PREBUILD.store(console_prebuild, Ordering::Release);
    HOOKED.store(true, Ordering::Release);
    tracing::info!(
        "ray-tracing structure builder: the title's calls into it are hooked (prebuild, build, rehydrate, copy); \
         the host answers them while VICTORY_HW_RT=1 and the GPU supports DXR tier 1.1+"
    );
}

/// Reads a `T` of title memory at `at`; `None` if it is not readable.
fn read<T: Copy + Default>(at: u64) -> Option<T> {
    if at == 0 {
        return None;
    }
    let mut v = T::default();
    // SAFETY: `v` is plain data of `size_of::<T>()` bytes.
    let bytes = unsafe { std::slice::from_raw_parts_mut((&raw mut v).cast::<u8>(), size_of::<T>()) };
    crate::host::read_into(at as *const u8, bytes).then_some(v)
}

/// The bytes of an index buffer in the console's packed format (DXGI format 53
/// in a geometry description), at `ib`, as the builder's triangle loaders read
/// it: a 12-byte header whose first dword's low 17 bits count 16-byte block
/// records after it, then a dword per triangle (the second header dword counts
/// them), then 16-bit indices, which a block record places at up to 2 x 0x1FFFF
/// bytes and a triangle's dword up to 254 bytes further. The end is taken from
/// all block records; 0 if the header cannot be read.
pub(crate) fn packed_indices(ib: u64) -> u64 {
    let (Some(d0), Some(d1)) = (read::<u32>(ib), read::<u32>(ib + 4)) else {
        return 0;
    };
    let blocks = u64::from(d0 & 0x1FFFF);
    let mut records = vec![0u8; (blocks * 16) as usize];
    if records.is_empty() || crate::host::read_into((ib + 12) as *const u8, &mut records) {
        packed_indices_len(d0, d1, &records)
    } else {
        // The records could not be read: fall back to the format's maximum placement.
        packed_indices_len(d0, d1, &[])
    }
}

/// Pure header and block-record length calculation for [`packed_indices`].
fn packed_indices_len(d0: u32, d1: u32, records: &[u8]) -> u64 {
    let blocks = u64::from(d0 & 0x1FFFF);
    let triangles = 12 + 16 * blocks;
    let indices = triangles + 4 * u64::from(d1);
    let mut furthest = 0u64;
    for r in records.chunks_exact(16) {
        let x = u32::from_le_bytes([r[0], r[1], r[2], r[3]]);
        let y = u32::from_le_bytes([r[4], r[5], r[6], r[7]]);
        furthest = furthest.max(u64::from(((x << 2) & 0x1_0000) | (y & 0xFFFF)));
    }
    if records.is_empty() {
        furthest = 0x1FFFF;
    }
    indices + 2 * furthest + 256 + 4
}

/// The address a view of a ray-tracing structure names, for the host structure
/// mapped there (`crate::rt`): a shader resource view of dimension
/// `D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE` (11), its `Location`
/// in dwords 4 and 5. Only while [`active`] is true.
pub(crate) fn structure_view(view: &crate::descriptor::View) -> Option<u64> {
    if !active() {
        return None;
    }
    let crate::descriptor::View::Shader(_, Some(d)) = view else {
        return None;
    };
    if d[1] != 11 {
        return None;
    }
    let at = u64::from(d[4]) | u64::from(d[5]) << 32;
    (at != 0).then_some(at)
}

/// In place of `XboxBvhBuilder::GetRaytracingAccelerationStructurePrebuildInfo(inputs,
/// stream, info)`: `info` (result, scratch and update scratch sizes, 24 bytes) is the
/// host's answer for the D3D12 inputs at `inputs` (`crate::rt`), or without host ray
/// tracing the DLL's own.
pub extern "system" fn prebuild(this: usize, inputs: *const u8, stream: *const u8, info: *mut u8) {
    #[cfg(feature = "tracy")]
    let _zone = victory_tracy::zone!("ray tracing: the title asks a structure's sizes");
    match crate::rt::prebuild(inputs as u64, stream as u64) {
        Some(sizes) if !info.is_null() => {
            // SAFETY: the title's 24-byte out-parameter for prebuild info.
            unsafe { info.cast::<[u64; 3]>().write_unaligned(sizes) };
        }
        Some(_) => {}
        None => {
            let real = REAL_PREBUILD.load(Ordering::Acquire);
            if real != 0 {
                // SAFETY: original DLL function saved at hook time, called with identical ABI.
                let console: extern "system" fn(usize, *const u8, *const u8, *mut u8) =
                    unsafe { std::mem::transmute(real) };
                console(this, inputs, stream, info);
            }
        }
    }
}

/// In place of `XboxBvhBuilder::BuildRaytracingAccelerationStructureBatched2X(
/// list, count, descs)`: host DXR structures when active, else forwards to original DLL.
pub extern "system" fn build(this: usize, list: usize, count: u32, descs: *const u8) {
    #[cfg(feature = "tracy")]
    let _zone = victory_tracy::zone!("ray tracing: the title builds structures");
    if crate::rt::built(list, count, descs) {
        return;
    }
    let real = REAL_BUILD_BATCHED.load(Ordering::Acquire);
    if real != 0 {
        // SAFETY: original DLL function saved at hook time, called with identical ABI.
        let console: extern "system" fn(usize, usize, u32, *const u8) = unsafe { std::mem::transmute(real) };
        console(this, list, count, descs);
    }
}

/// In place of `XboxBvhBuilder::BuildRaytracingAccelerationStructure(
/// list, desc, postbuild_count, postbuild_descs)`: single-desc host DXR build when
/// active, else forwards to original DLL.
pub extern "system" fn build_single(
    this: usize,
    list: usize,
    desc: *const u8,
    postbuild_count: u32,
    postbuild_descs: *const u8,
) {
    #[cfg(feature = "tracy")]
    let _zone = victory_tracy::zone!("ray tracing: the title builds a structure");
    if crate::rt::built_single(list, desc, postbuild_count, postbuild_descs) {
        return;
    }
    let real = REAL_BUILD_SINGLE.load(Ordering::Acquire);
    if real != 0 {
        // SAFETY: original DLL function saved at hook time, called with identical ABI.
        let console: extern "system" fn(usize, usize, *const u8, u32, *const u8) =
            unsafe { std::mem::transmute(real) };
        console(this, list, desc, postbuild_count, postbuild_descs);
    }
}

/// In place of `XboxBvhBuilder::RehydrateRaytracingAccelerationStructureBatched2X(
/// list, count, descs, cpu)`: host DXR full builds when active, else forwards to original DLL.
pub extern "system" fn rehydrate(this: usize, list: usize, count: u32, descs: *const u8, cpu: *const u64) -> i32 {
    #[cfg(feature = "tracy")]
    let _zone = victory_tracy::zone!("ray tracing: the title rehydrates structures");
    if crate::rt::rehydrated(list, count, descs, cpu) {
        return 0;
    }
    let real = REAL_REHYDRATE_BATCHED2X.load(Ordering::Acquire);
    if real != 0 {
        // SAFETY: original DLL function saved at hook time, called with identical ABI.
        let console: extern "system" fn(usize, usize, u32, *const u8, *const u64) -> i32 =
            unsafe { std::mem::transmute(real) };
        return console(this, list, count, descs, cpu);
    }
    0
}

/// In place of `XboxBvhBuilder::RehydrateRaytracingAccelerationStructureBatchedX(
/// list, count, descs)`: host DXR full builds without CPU header pointers.
pub extern "system" fn rehydrate_batched(this: usize, list: usize, count: u32, descs: *const u8) -> i32 {
    #[cfg(feature = "tracy")]
    let _zone = victory_tracy::zone!("ray tracing: the title rehydrates structures (batched)");
    if crate::rt::rehydrated(list, count, descs, std::ptr::null()) {
        return 0;
    }
    let real = REAL_REHYDRATE_BATCHED.load(Ordering::Acquire);
    if real != 0 {
        // SAFETY: original DLL function saved at hook time, called with identical ABI.
        let console: extern "system" fn(usize, usize, u32, *const u8) -> i32 =
            unsafe { std::mem::transmute(real) };
        return console(this, list, count, descs);
    }
    0
}

/// In place of `XboxBvhBuilder::RehydrateRaytracingAccelerationStructureX(device, desc)`:
/// one-shot host DXR build when active, else forwards to original DLL.
pub extern "system" fn rehydrate_single(this: usize, device: usize, desc: *const u8) -> i32 {
    #[cfg(feature = "tracy")]
    let _zone = victory_tracy::zone!("ray tracing: the title rehydrates a structure");
    if crate::rt::rehydrated_single(desc) {
        return 0;
    }
    let real = REAL_REHYDRATE_SINGLE.load(Ordering::Acquire);
    if real != 0 {
        // SAFETY: original DLL function saved at hook time, called with identical ABI.
        let console: extern "system" fn(usize, usize, *const u8) -> i32 = unsafe { std::mem::transmute(real) };
        return console(this, device, desc);
    }
    0
}

/// In place of `XboxBvhBuilder::CopyRaytracingAccelerationStructure(list, dest,
/// source, mode)`: host clone or compaction copy when active, else forwards to original DLL.
pub extern "system" fn copy(this: usize, list: usize, dest: u64, source: u64, mode: u32) {
    #[cfg(feature = "tracy")]
    let _zone = victory_tracy::zone!("ray tracing: the title copies a structure");
    if crate::rt::copied(list, dest, source, mode) {
        return;
    }
    let real = REAL_COPY.load(Ordering::Acquire);
    if real != 0 {
        // SAFETY: original DLL function saved at hook time, called with identical ABI.
        let console: extern "system" fn(usize, usize, u64, u64, u32) = unsafe { std::mem::transmute(real) };
        console(this, list, dest, source, mode);
    }
}

/// In place of `XboxBvhBuilder::CpuValidateResultX(list, desc)`: no-op while host DXR
/// builds structures (console BVH bytes are not written to title memory).
pub extern "system" fn cpu_validate_result(this: usize, list: usize, desc: *const u8) {
    if crate::rt::is_ready() {
        return;
    }
    let real = REAL_CPU_VALIDATE.load(Ordering::Acquire);
    if real != 0 {
        // SAFETY: original DLL function saved at hook time, called with identical ABI.
        let console: extern "system" fn(usize, usize, *const u8) = unsafe { std::mem::transmute(real) };
        console(this, list, desc);
    }
}

/// In place of `XboxBvhBuilder::ValidateRehydrateAccelerationStructureBuildDesc(desc)`:
/// returns `S_OK` (0) while host DXR builds structures.
pub extern "system" fn validate_rehydrate(this: usize, desc: *const u8) -> i32 {
    if crate::rt::is_ready() {
        return 0;
    }
    let real = REAL_VALIDATE_REHYDRATE.load(Ordering::Acquire);
    if real != 0 {
        // SAFETY: original DLL function saved at hook time, called with identical ABI.
        let console: extern "system" fn(usize, *const u8) -> i32 = unsafe { std::mem::transmute(real) };
        return console(this, desc);
    }
    0
}

/// Optional title structure-memory allocator hook (`xmem_alloc_wc_256_or_break`):
/// returns a host buffer's GPU address when host ray tracing is ready, else calls `title`.
pub fn structure_block(size: u64, title: impl FnOnce(u64) -> u64) -> u64 {
    crate::rt::block(size, title)
}

/// Optional title structure-memory free hook (`xmem_free_bvh`): ends records at `at`
/// and returns whether the title's own free should also run.
pub fn structure_freed(at: u64) -> bool {
    crate::rt::freed(at)
}

/// Optional addresses of a title's structure arena global and allocation-failure counter
/// (0 / `None` when not used, in which case `rt.rs` uses title-agnostic `Slab`/`Lease`
/// storage for all structures).
static ARENA: AtomicUsize = AtomicUsize::new(0);
static FAILURES: AtomicUsize = AtomicUsize::new(0);

pub fn arena_at(global: usize, failures: Option<usize>) {
    ARENA.store(global, Ordering::Release);
    FAILURES.store(failures.unwrap_or(0), Ordering::Release);
}

fn arena_entry(slot: u64) -> Option<(u64, u64)> {
    let global = ARENA.load(Ordering::Acquire) as u64;
    if global == 0 {
        return None;
    }
    let arena = read::<u64>(global).filter(|&a| a != 0)?;
    let entry = read::<u64>(read::<u64>(arena)? + slot).filter(|&f| f != 0)?;
    Some((arena, entry))
}

pub(crate) fn handed_out(at: u64) -> u64 {
    let Some((arena, entry)) = arena_entry(0x48) else { return 0 };
    // SAFETY: optional title arena size vtable entry.
    let size: extern "system" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(entry as usize) };
    size(arena, at)
}

pub(crate) fn in_arena(at: u64) -> bool {
    let Some((arena, entry)) = arena_entry(0xC0) else { return false };
    // SAFETY: optional title arena owns vtable entry.
    let owns: extern "system" fn(u64, u64) -> u8 = unsafe { std::mem::transmute(entry as usize) };
    owns(arena, at) != 0
}

#[cfg(feature = "diagnostics")]
pub(crate) fn alloc_failures() -> Option<u64> {
    let at = FAILURES.load(Ordering::Acquire) as u64;
    if at == 0 {
        return None;
    }
    Some(read::<u64>(at)?.max(read::<u64>(at + 8)?))
}

/// Binds since the last report of each program that walks structures ([`walker_bound`]).
#[cfg(feature = "diagnostics")]
static WALKS: Mutex<Vec<(String, u64)>> = Mutex::new(Vec::new());

/// Counts a dispatch bind of a program that walks ray-tracing structures or traces
/// host structures (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn walker_bound(hash: &str) {
    let mut w = WALKS.lock().unwrap_or_else(|e| e.into_inner());
    match w.iter_mut().find(|e| e.0 == hash) {
        Some(e) => e.1 += 1,
        None => w.push((hash.to_owned(), 1)),
    }
}

/// Diagnostic frame report for structure-walking programs.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    let mut walks = std::mem::take(&mut *WALKS.lock().unwrap_or_else(|e| e.into_inner()));
    if !walks.is_empty() {
        walks.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let text: Vec<String> = walks
            .iter()
            .map(|(hash, n)| {
                let name = WALKERS.iter().find(|w| w.0 == hash).map_or("", |w| w.1);
                format!("{hash} {name} {:.2}", *n as f64 / frames)
            })
            .collect();
        tracing::debug!(
            "  programs that walk structures, binds for a dispatch per frame ({} programs): {}",
            walks.len(),
            text.join(", ")
        );
    }
}

#[cfg(feature = "diagnostics")]
const WALKERS: [(&str, &str); 13] = [
    ("0873f80dd84a3c5c", "RaytraceShadows_Mixed"),
    ("17829ac71aab4e8d", "RTDistantShadowTraceTemporalUpsample4X32_Tiled"),
    ("32ed072b9f845048", "LaserLightShadowRaytracing"),
    ("3592426e3e9142d8", "Primary_GatherVBuffer_WithFar"),
    ("36f04a4ed0ad1d9b", "GatherAlphaVBuffer_WithFar"),
    ("559d9f0184e15fe3", "TraceShadowRays_Checkerboard"),
    ("6d7fe7745ab9c6d8", "RaytraceVBuffer_RayBinning_ShaderBinning_Mixed_WithFar"),
    ("a1b20bc47e3c9597", "RTDistantShadowTrace32_Tiled"),
    ("afeea48bbb9913ad", "RTDistantShadowTraceLeakPlugTemporalUpsample4X32_Tiled"),
    ("b58eb3ca6ee46427", "IrradianceCache_GatherVBuffer_WithFar"),
    ("e8c962358d862e3f", "RTDistantShadowTraceLeakPlug32_Tiled"),
    ("f22a76fcb967ee59", "ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning_WithFar"),
    ("f607780aa8e502d0", "IrradianceCache_ShadowTrace_WithFar"),
];

/// In a timing run (`VICTORY_GPU_TIMING`), logs per-frame GPU time of structure-walking
/// compute programs (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn timing_line(by: &[(String, (u64, u64, u64))], frames: f64) {
    let hash_of = |what: &str| -> Option<String> {
        let at = what.find("[compute ")? + "[compute ".len();
        Some(what[at..].chars().take(16).collect())
    };
    let ms = |us: u64| us as f64 / 1e3 / frames;
    let mut walks: Vec<(&'static str, u64, u64, u64)> = Vec::new();
    for (what, (n, us, longest)) in by {
        let Some(hash) = hash_of(what) else { continue };
        if let Some((_, name)) = WALKERS.iter().find(|(h, _)| *h == hash) {
            match walks.iter_mut().find(|w| w.0 == *name) {
                Some(w) => (w.1, w.2, w.3) = (w.1 + n, w.2 + us, w.3.max(*longest)),
                None => walks.push((name, *n, *us, *longest)),
            }
        }
    }
    walks.sort_by_key(|w| std::cmp::Reverse(w.2));
    let walk_text: Vec<String> = walks
        .iter()
        .map(|(name, n, us, longest)| {
            format!(
                "{name} {:.2} ms in {:.1} (longest {:.2} ms)",
                ms(*us),
                *n as f64 / frames,
                *longest as f64 / 1e3
            )
        })
        .collect();
    tracing::debug!(
        "  the card's time (timing run), ray tracing: the programs that walk structures {:.1} ms a frame: {}",
        ms(walks.iter().map(|w| w.2).sum()),
        if walk_text.is_empty() { "none".to_owned() } else { walk_text.join(", ") },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(x: u32, y: u32) -> [u8; 16] {
        let mut r = [0u8; 16];
        r[0..4].copy_from_slice(&x.to_le_bytes());
        r[4..8].copy_from_slice(&y.to_le_bytes());
        r
    }

    #[test]
    fn packed_indices_len_preserved_within_old_cap() {
        let blocks = 100u32;
        let d1 = 50u32;
        let mut records = Vec::new();
        for i in 0..blocks {
            records.extend_from_slice(&record(0, if i == 30 { 0x1234 } else { 0 }));
        }
        let expected = 12 + 16 * u64::from(blocks) + 4 * u64::from(d1) + 2 * 0x1234 + 256 + 4;
        assert_eq!(packed_indices_len(blocks, d1, &records), expected);
    }

    #[test]
    fn packed_indices_len_scans_past_4096_records() {
        let blocks = 5000u32;
        let d1 = 10000u32;
        let mut records = Vec::new();
        for i in 0..blocks {
            records.extend_from_slice(&record(0, if i == 4500 { 0xFFFF } else { 0 }));
        }
        let expected = 12 + 16 * u64::from(blocks) + 4 * u64::from(d1) + 2 * 0xFFFF + 256 + 4;
        assert_eq!(expected, 251342);
        assert_eq!(packed_indices_len(blocks, d1, &records), expected);
    }

    #[test]
    fn wrapper_matches_all_builder_exports_and_ignores_others() {
        for sym in [
            "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z",
            "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z",
            "?BuildRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@IPEBUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC@@@Z",
            "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z",
            "?RehydrateRaytracingAccelerationStructureBatchedX@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
            "?RehydrateRaytracingAccelerationStructureX@XboxBvhBuilder@@QEAAJPEAUID3D12Device11@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
            "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z",
            "?CpuValidateResultX@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
            "?ValidateRehydrateAccelerationStructureBuildDesc@XboxBvhBuilder@@QEAAJPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
        ] {
            assert!(wrapper_of(sym).is_some(), "expected wrapper for {sym}");
        }
        assert!(wrapper_of("?Set64BitMortonCodes@XboxBvhBuilder@@QEAAX_N@Z").is_none());
        assert!(wrapper_of("??0XboxBvhBuilder@@QEAA@XZ").is_none());
    }

    #[test]
    fn hw_rt_hook_defaults_off() {
        if std::env::var_os("VICTORY_HW_RT").is_none() {
            assert!(!wanted(), "VICTORY_HW_RT must default to off");
            assert!(!active());
            assert!(hook(PREBUILD_PREFIX, 0x1234).is_none());
        }
    }
}
