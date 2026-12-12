//! The platform's acceleration-structure builder library, `XboxBvhBuilder.dll`.
//!
//! With `VICTORY_BVH_STUB=1` (off by default; `0` or unset: the title's library
//! runs), builds, copies, rehydrations and validations are replaced with clean
//! stubs while `GetRaytracingAccelerationStructurePrebuildInfo` and constructors
//! remain bound to the title's own library so it still sizes its buffers.
//!
//! Why: when the ray-tracing structure builder's compute shaders are off, the
//! dispatches `XboxBvhBuilder.dll` records are dropped on the GPU anyway while
//! the library still allocates upload memory and descriptors on the CPU.
//! Stubbing those entry points eliminates that overhead and avoids upload
//! buffer exhaustion in heavy scenes.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

/// The library's file name.
pub const BUILDER_DLL: &str = "XboxBvhBuilder.dll";

/// The library's build, copy, prebuild and rehydrate export names (C++ member
/// functions; `this` is the first argument).
const NAMES: [&str; 7] = [
    "?BuildRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@IPEBUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC@@@Z",
    "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z",
    "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z",
    "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z",
    "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z",
    "?RehydrateRaytracingAccelerationStructureBatchedX@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
    "?RehydrateRaytracingAccelerationStructureX@XboxBvhBuilder@@QEAAJPEAUID3D12Device11@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
];

/// Whether the library's builds, copies, rehydrations and validations are skipped
/// (`VICTORY_BVH_STUB=1`; off by default; `0` or unset: they run): only while
/// nothing uses what they make, so never when `VICTORY_BVH_BUILDER=1`.
pub fn stub() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var_os("VICTORY_BVH_STUB").is_some_and(|v| v == "1");
        let builder = std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1");
        #[cfg(windows)]
        let hw_rt = victory_gpu::bvh::wanted();
        #[cfg(not(windows))]
        let hw_rt = false;
        asked && !builder && !hw_rt
    })
}

/// The exports skipped with [`stub`], by name: those of [`NAMES`] that make or
/// change a structure (not prebuild information, which the title sizes its
/// memory by), and the two validations.
const STUBBED: [(&str, Stub); 8] = [
    (NAMES[0], Stub::Build),
    (NAMES[1], Stub::Batched),
    (NAMES[2], Stub::Copy),
    (NAMES[4], Stub::Rehydrate),
    (NAMES[5], Stub::Rehydrate),
    (NAMES[6], Stub::Rehydrate),
    (
        "?CpuValidateResultX@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
        Stub::Nothing,
    ),
    (
        "?ValidateRehydrateAccelerationStructureBuildDesc@XboxBvhBuilder@@QEAAJPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
        Stub::Valid,
    ),
];

/// What a skipped export does instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stub {
    /// Nothing; a request for post-build information is noted ([`stub_build`]).
    Build,
    /// Nothing.
    Batched,
    /// Nothing; noted ([`stub_copy`]).
    Copy,
    /// `S_OK`.
    Rehydrate,
    /// Nothing.
    Nothing,
    /// `S_OK`.
    Valid,
}

/// Calls skipped since the start: builds (both kinds), copies, rehydrations, validations.
static SKIPPED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Calls skipped, for logging: builds, copies, rehydrations, validations.
pub fn skipped() -> [u64; 4] {
    SKIPPED.each_ref().map(|n| n.load(Relaxed))
}

/// Our function for a skipped export, if `name` is one.
fn stub_for(name: &str) -> Option<usize> {
    let (_, kind) = STUBBED.iter().find(|(n, _)| *n == name)?;
    let ours = match kind {
        Stub::Build => stub_build as *const () as usize,
        Stub::Batched => stub_batched as *const () as usize,
        Stub::Copy => stub_copy as *const () as usize,
        Stub::Rehydrate => stub_rehydrate as *const () as usize,
        Stub::Nothing => stub_nothing as *const () as usize,
        Stub::Valid => stub_valid as *const () as usize,
    };
    tracing::info!(
        name,
        "acceleration-structure builder: skipped (VICTORY_BVH_STUB=1; its structures are not used)"
    );
    Some(ours)
}

/// The first call of a kind skipped is logged, then one in every 65,536, with the count.
fn skip(kind: usize) -> Option<u64> {
    let n = SKIPPED[kind].fetch_add(1, Relaxed) + 1;
    (n == 1 || n.is_multiple_of(65536)).then_some(n)
}

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct Inputs {
    kind: u32,
    flags: u32,
    count: u32,
    layout: u32,
    descs: u64,
}

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct BuildDesc {
    dest: u64,
    inputs: Inputs,
    source: u64,
    scratch: u64,
}

/// Reads a `T` from `at` safely through `ReadProcessMemory` on Windows so
/// diagnostic logging never faults on an invalid title pointer.
#[cfg(windows)]
fn read<T: Copy>(at: u64) -> Option<T> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if at == 0 {
        return None;
    }
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    // SAFETY: the kernel copies `size_of::<T>()` bytes into `value` and fails
    // where there is nothing to read; `T` is plain data.
    let ok = unsafe {
        ReadProcessMemory(
            GetCurrentProcess(),
            at as *const _,
            value.as_mut_ptr().cast(),
            std::mem::size_of::<T>(),
            std::ptr::null_mut(),
        )
    };
    // SAFETY: filled whole by a read that succeeded.
    (ok != 0).then(|| unsafe { value.assume_init() })
}

#[cfg(not(windows))]
fn read<T: Copy>(_at: u64) -> Option<T> {
    None
}

/// The first `n` dwords at `at`, for diagnostic logging.
fn words(at: *const c_void, n: usize) -> String {
    if at.is_null() {
        return "null".into();
    }
    (0..n)
        .map(|i| {
            read::<u32>(at as u64 + 4 * i as u64)
                .map_or_else(|| "????????".to_owned(), |w| format!("{w:08x}"))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

extern "system" fn stub_build(
    _this: *mut c_void,
    _list: *mut c_void,
    desc: *const BuildDesc,
    posts: u32,
    post: *const c_void,
) {
    static ASKED: std::sync::Once = std::sync::Once::new();
    if posts > 0 {
        ASKED.call_once(|| {
            let dest = read::<BuildDesc>(desc as u64).map_or(0, |d| d.dest);
            tracing::warn!(
                posts,
                dest = format_args!("{dest:#x}"),
                first = %words(post, 4),
                "acceleration-structure builder: a skipped build asked for post-build information, which is left unwritten (VICTORY_BVH_STUB; once a run)"
            );
        });
    }
    if let Some(n) = skip(0) {
        tracing::info!(n, "acceleration-structure builder: builds skipped (VICTORY_BVH_STUB)");
    }
}

extern "system" fn stub_batched(
    _this: *mut c_void,
    _list: *mut c_void,
    _count: u32,
    _descs: *const c_void,
) {
    if let Some(n) = skip(0) {
        tracing::info!(n, "acceleration-structure builder: builds skipped (VICTORY_BVH_STUB)");
    }
}

extern "system" fn stub_copy(
    _this: *mut c_void,
    _list: *mut c_void,
    dest: u64,
    source: u64,
    mode: u32,
) {
    static ASKED: std::sync::Once = std::sync::Once::new();
    ASKED.call_once(|| {
        tracing::warn!(
            dest = format_args!("{dest:#x}"),
            source = format_args!("{source:#x}"),
            mode,
            "acceleration-structure builder: a copy of a skipped build copies nothing (VICTORY_BVH_STUB; once a run)"
        );
    });
    if let Some(n) = skip(1) {
        tracing::info!(n, "acceleration-structure builder: copies skipped (VICTORY_BVH_STUB)");
    }
}

extern "system" fn stub_rehydrate(
    _this: *mut c_void,
    _a: *mut c_void,
    _b: u64,
    _c: *const c_void,
    _d: *const c_void,
) -> i32 {
    if let Some(n) = skip(2) {
        tracing::info!(n, "acceleration-structure builder: rehydrations skipped (VICTORY_BVH_STUB)");
    }
    0
}

extern "system" fn stub_nothing(_this: *mut c_void, _list: *mut c_void, _desc: *const c_void) {
    if let Some(n) = skip(3) {
        tracing::info!(n, "acceleration-structure builder: validations skipped (VICTORY_BVH_STUB)");
    }
}

extern "system" fn stub_valid(_this: *mut c_void, _desc: *const c_void) -> i32 {
    if let Some(n) = skip(3) {
        tracing::info!(n, "acceleration-structure builder: validations skipped (VICTORY_BVH_STUB)");
    }
    0
}

/// Binds the title's imports of [`BUILDER_DLL`] to no-op stubs when [`stub`] is
/// on, leaving prebuild queries and other exports bound to `inner`.
pub struct Interpose<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for Interpose<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        let found = self.inner.resolve(dll, symbol);
        if !dll.eq_ignore_ascii_case(BUILDER_DLL) || !stub() {
            return found;
        }
        if let (Resolution::Found { .. }, ImportSymbol::Name { name, .. }) = (&found, symbol)
            && let Some(ours) = stub_for(name)
        {
            return Resolution::Found {
                address: ours,
                provenance: Provenance::Hle,
            };
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The skipped exports: every name once, prebuild info not among them (the
    /// title sizes its memory by it), each with its kind.
    #[test]
    fn the_skipped_exports_are_the_builds_copies_rehydrations_and_validations() {
        let names: Vec<&str> = STUBBED.iter().map(|(n, _)| *n).collect();
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), names.len());
        assert!(
            !names.contains(&NAMES[3]),
            "the prebuild information stays the library's"
        );
        assert_eq!(
            STUBBED
                .iter()
                .filter(|(_, k)| *k == Stub::Rehydrate)
                .count(),
            3
        );
        assert!(
            STUBBED
                .iter()
                .any(|(n, k)| *n == NAMES[2] && *k == Stub::Copy)
        );
        assert!(stub_for(NAMES[0]).is_some());
        assert!(stub_for(NAMES[3]).is_none());
        assert!(stub_for("?Set64BitMortonCodes@XboxBvhBuilder@@QEAAX_N@Z").is_none());
    }

    #[test]
    fn the_public_types_have_the_dxr_headers_sizes() {
        assert_eq!(std::mem::size_of::<Inputs>(), 24);
        assert_eq!(std::mem::size_of::<BuildDesc>(), 48);
    }

    #[test]
    fn stub_functions_count_calls_and_return_ok() {
        let before = skipped();
        stub_build(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
            0,
            std::ptr::null(),
        );
        stub_batched(std::ptr::null_mut(), std::ptr::null_mut(), 0, std::ptr::null());
        stub_copy(std::ptr::null_mut(), std::ptr::null_mut(), 0, 0, 0);
        assert_eq!(
            stub_rehydrate(
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
                std::ptr::null()
            ),
            0
        );
        stub_nothing(std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
        assert_eq!(stub_valid(std::ptr::null_mut(), std::ptr::null()), 0);
        let after = skipped();
        assert_eq!(after[0] - before[0], 2);
        assert_eq!(after[1] - before[1], 1);
        assert_eq!(after[2] - before[2], 1);
        assert_eq!(after[3] - before[3], 2);
    }
}
