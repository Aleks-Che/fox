//! The platform's acceleration-structure builder library, `XboxBvhBuilder.dll`: a class whose
//! methods take the D3D12 ray-tracing structures (a build's description, its inputs, prebuild
//! and postbuild information) and record the library's own compute programs into the title's
//! list. With `VICTORY_HW_RT_CENSUS=1` (off by default) the title's imports of it are bound to
//! the functions here, which note what each call is given and then call the title's own library,
//! so nothing changes in what runs: step P0 of hardware ray tracing (a census of the builds, the
//! rehydrations of shipped structures and the copies, before host structures are built from the
//! same inputs).
//!
//! Bound by the library's export names only. The public D3D12 types (the build description and
//! its inputs, the geometry description, prebuild information) are read as Microsoft's DXR
//! headers lay them out; the console-SDK types (`..._BATCHED_DESC2`, `..._XDXR_STREAM_DESC`) are
//! not read here beyond their first words, logged once so their layout can be observed.

use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};

use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

/// The library's file name.
pub const BUILDER_DLL: &str = "XboxBvhBuilder.dll";

/// The exports interposed, by their names (C++ member functions; the object is the first
/// argument).
const NAMES: [&str; 7] = [
    "?BuildRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@IPEBUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC@@@Z",
    "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z",
    "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z",
    "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z",
    "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z",
    "?RehydrateRaytracingAccelerationStructureBatchedX@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
    "?RehydrateRaytracingAccelerationStructureX@XboxBvhBuilder@@QEAAJPEAUID3D12Device11@@PEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@@Z",
];

/// The title's own functions, by [`NAMES`]' order.
static ORIGINALS: [AtomicUsize; 7] = [const { AtomicUsize::new(0) }; 7];

/// Calls of each kind, by [`NAMES`]' order.
static CALLS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];

/// Whether the census is asked for (`VICTORY_HW_RT_CENSUS=1`).
pub fn census() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT_CENSUS").is_some_and(|v| v == "1"))
}

/// Whether the library's builds, copies, rehydrations and validations are skipped
/// (`VICTORY_BVH_STUB=1`; off by default until drives show it; `0` or unset: they run): only while
/// nothing of ours or the title's uses what they make, so not with the title's structure builder's
/// programs (`VICTORY_BVH_BUILDER=1`), the census (`VICTORY_HW_RT_CENSUS=1`) or hardware ray
/// tracing (`VICTORY_HW_RT=1`, whose host structures are built from these calls).
///
/// Why (PR #418 by wellisrite): with the builder's programs off, the work the library records is
/// dropped on the card anyway (some 320-357 dispatches a frame in a busy area, "a stage of the
/// ray-tracing structure builder, which is off"), while the library still allocates upload memory
/// and descriptors on the CPU for it: a report showed "Failed to allocate upload buffer" at load
/// on Series X and a null write in heavy scenes on Series S, both gone with the calls skipped.
/// The title's node memory is not built without the builder either way (the census: static
/// structures stay packed, dynamic ones are not built), and the stand-in walk answers without it.
///
/// What may differ: a build asked for post-build information (compacted size) leaves it
/// unwritten, and a copy of a skipped build copies nothing. The first of each is logged once a
/// run, so a drive shows whether the title asks for them.
pub fn stub() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let asked = std::env::var_os("VICTORY_BVH_STUB").is_some_and(|v| v == "1");
        let builder = std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1");
        asked && !builder && !census() && !victory_gpu::hwrt::asked()
    })
}

/// The exports skipped with [`stub`], by name: those of [`NAMES`] that make or change a structure
/// (not the prebuild information, which the title sizes its memory by), and the two validations.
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

/// Calls skipped, for a line: builds, copies, rehydrations, validations.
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
    tracing::info!(name, "acceleration-structure builder: skipped (VICTORY_BVH_STUB=1; its structures are not used)");
    Some(ours)
}

/// The first call of a kind skipped is logged, then one in every 65,536, with the count.
fn skip(kind: usize) -> Option<u64> {
    let n = SKIPPED[kind].fetch_add(1, Relaxed) + 1;
    (n == 1 || n.is_multiple_of(65536)).then_some(n)
}

extern "system" fn stub_build(_this: *mut c_void, _list: *mut c_void, desc: *const BuildDesc, posts: u32, post: *const c_void) {
    static ASKED: std::sync::Once = std::sync::Once::new();
    if posts > 0 {
        // `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC`: where, and which.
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

extern "system" fn stub_batched(_this: *mut c_void, _list: *mut c_void, _count: u32, _descs: *const c_void) {
    if let Some(n) = skip(0) {
        tracing::info!(n, "acceleration-structure builder: builds skipped (VICTORY_BVH_STUB)");
    }
}

extern "system" fn stub_copy(_this: *mut c_void, _list: *mut c_void, dest: u64, source: u64, mode: u32) {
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

extern "system" fn stub_rehydrate(_this: *mut c_void, _a: *mut c_void, _b: u64, _c: *const c_void, _d: *const c_void) -> i32 {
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

/// Binds the title's imports of [`BUILDER_DLL`] to the functions here while the census is on,
/// keeping what `inner` binds them to (the title's own library) for them to call; with [`stub`]
/// the builds and their kin to ones that do nothing; otherwise binds as `inner` does.
pub struct Interpose<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for Interpose<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        let found = self.inner.resolve(dll, symbol);
        if !dll.eq_ignore_ascii_case(BUILDER_DLL) {
            return found;
        }
        if stub() {
            if let (Resolution::Found { .. }, ImportSymbol::Name { name, .. }) = (&found, symbol)
                && let Some(ours) = stub_for(name)
            {
                return Resolution::Found { address: ours, provenance: Provenance::Hle };
            }
            return found;
        }
        if !(census() || victory_gpu::hwrt::asked()) {
            return found;
        }
        match (&found, symbol) {
            (&Resolution::Found { address, .. }, ImportSymbol::Name { name, .. }) => match interpose(name, address) {
                Some(ours) => Resolution::Found { address: ours, provenance: Provenance::Hle },
                None => found,
            },
            _ => found,
        }
    }
}

/// Keeps `original` as the title's `name` and gives ours, if we have one.
fn interpose(name: &str, original: usize) -> Option<usize> {
    let i = NAMES.iter().position(|n| *n == name)?;
    ORIGINALS[i].store(original, Relaxed);
    let ours = [
        build as *const () as usize,
        build_batched2 as *const () as usize,
        copy as *const () as usize,
        prebuild as *const () as usize,
        rehydrate_batched2 as *const () as usize,
        rehydrate_batched as *const () as usize,
        rehydrate as *const () as usize,
    ][i];
    tracing::info!(export = i, "acceleration-structure census: the title's builder library call goes through ours (VICTORY_HW_RT_CENSUS)");
    Some(ours)
}

fn original<F: Copy>(i: usize) -> Option<F> {
    let address = ORIGINALS[i].load(Relaxed);
    // SAFETY: `F` is the export's own function type at each call site; the address is the
    // title's function, kept by `interpose`.
    (address != 0).then(|| unsafe { std::mem::transmute_copy::<usize, F>(&address) })
}

/// The first calls of a kind are logged whole, then one in every 4,096, with the count.
fn counted(i: usize) -> Option<u64> {
    let n = CALLS[i].fetch_add(1, Relaxed) + 1;
    (n <= 16 || n.is_multiple_of(4096)).then_some(n)
}

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS` (Microsoft's DXR header).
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

/// `D3D12_RAYTRACING_GEOMETRY_DESC` (triangles; procedural boxes share the first two words).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct GeometryDesc {
    kind: u32,
    flags: u32,
    transform: u64,
    index_format: u32,
    vertex_format: u32,
    index_count: u32,
    vertex_count: u32,
    index_buffer: u64,
    vertex_buffer: u64,
    vertex_stride: u64,
}

/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
struct PrebuildInfo {
    result_max: u64,
    scratch: u64,
    update_scratch: u64,
}

/// A `T` read from `at` through the kernel (`ReadProcessMemory`), which fails where nothing can be
/// read instead of faulting: the census follows the title's pointers only this way.
fn read<T: Copy>(at: u64) -> Option<T> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if at == 0 {
        return None;
    }
    let mut value = std::mem::MaybeUninit::<T>::uninit();
    // SAFETY: the kernel copies at most `size_of::<T>()` bytes into `value` and fails where there
    // is nothing to read; `T` is plain data (the DXR structs, words).
    let ok = unsafe {
        ReadProcessMemory(GetCurrentProcess(), at as *const _, value.as_mut_ptr().cast(), std::mem::size_of::<T>(), std::ptr::null_mut())
    };
    // SAFETY: filled whole by a read that succeeded.
    (ok != 0).then(|| unsafe { value.assume_init() })
}

/// `n` `T`s from `at`, read through the kernel in one call; `None` if they cannot be read.
fn read_array<T: Copy>(at: u64, n: usize) -> Option<Vec<T>> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    if at == 0 || n == 0 {
        return (n == 0).then(Vec::new);
    }
    let mut out: Vec<T> = Vec::with_capacity(n);
    // SAFETY: the kernel copies at most `n * size_of::<T>()` bytes into room for `n` `T`s and
    // fails where nothing can be read; `T` is plain data.
    let ok = unsafe {
        ReadProcessMemory(GetCurrentProcess(), at as *const _, out.as_mut_ptr().cast(), n * std::mem::size_of::<T>(), std::ptr::null_mut())
    };
    if ok == 0 {
        return None;
    }
    // SAFETY: filled whole by the read that succeeded.
    unsafe { out.set_len(n) };
    Some(out)
}

/// What `inputs` describe, for the log: kind (0 top level, 1 bottom level), flags, count and,
/// for a bottom level given as an array, its first geometry.
fn describe(inputs: &Inputs) -> String {
    let mut s = format!("kind {} flags {:#x} count {} layout {}", inputs.kind, inputs.flags, inputs.count, inputs.layout);
    if inputs.kind == 1 && inputs.count > 0 && inputs.descs != 0 {
        // A bottom level's geometry descriptions, as the title passes them (an array, or an array
        // of pointers to them), read only through the kernel.
        let at = if inputs.layout == 0 { Some(inputs.descs) } else { read::<u64>(inputs.descs) };
        let Some(first) = at.and_then(read::<GeometryDesc>) else {
            return s + "; first geometry unreadable";
        };
        s += &format!(
            "; first geometry: kind {} flags {:#x} transform {} index format {} vertex format {} indices {} vertices {} index buffer {:#x} vertex buffer {:#x} stride {}",
            first.kind,
            first.flags,
            first.transform != 0,
            first.index_format,
            first.vertex_format,
            first.index_count,
            first.vertex_count,
            first.index_buffer,
            first.vertex_buffer,
            first.vertex_stride
        );
    }
    s
}

/// The first `n` dwords at `at`, for a type whose layout is to be observed.
fn words(at: *const c_void, n: usize) -> String {
    if at.is_null() {
        return "null".into();
    }
    (0..n)
        .map(|i| read::<u32>(at as u64 + 4 * i as u64).map_or_else(|| "????????".to_owned(), |w| format!("{w:08x}")))
        .collect::<Vec<_>>()
        .join(" ")
}

extern "system" fn build(this: *mut c_void, list: *mut c_void, desc: *const BuildDesc, posts: u32, post: *const c_void) {
    if let Some(n) = counted(0)
        && let Some(d) = read::<BuildDesc>(desc as u64)
    {
        tracing::info!(
            n,
            dest = format_args!("{:#x}", d.dest),
            source = format_args!("{:#x}", d.source),
            postbuild = posts,
            "acceleration-structure census: build: {}",
            describe(&d.inputs)
        );
    }
    type F = extern "system" fn(*mut c_void, *mut c_void, *const BuildDesc, u32, *const c_void);
    if let Some(f) = original::<F>(0) {
        f(this, list, desc, posts, post);
    }
    // Hardware ray tracing (P1): the same build, kept for a host structure beside the title's.
    if victory_gpu::hwrt::enabled() {
        match read::<BuildDesc>(desc as u64).and_then(|d| host_inputs(&d.inputs).map(|i| (d.dest, i))) {
            Some((dest, inputs)) => {
                victory_gpu::hwrt::asked_build(dest, inputs, posts > 0);
                victory_gpu::hwrt::record_at(list.cast_const());
            }
            None => victory_gpu::hwrt::dropped(),
        }
    }
}

/// The most geometries a bottom level is read with (more: the build is dropped, and counted).
const MOST_GEOMETRIES: u32 = 4096;

/// A build's inputs for a host structure, read through the guarded reads; `None` if they cannot be
/// read or are not of a kind taken (procedural boxes, more than [`MOST_GEOMETRIES`]).
fn host_inputs(inputs: &Inputs) -> Option<victory_gpu::hwrt::Inputs> {
    match inputs.kind {
        0 => Some(victory_gpu::hwrt::Inputs::Top { instances: inputs.descs, count: inputs.count, flags: inputs.flags, layout: inputs.layout }),
        1 if inputs.count <= MOST_GEOMETRIES => {
            // An array is read in one call; an array of pointers one description at a time.
            let array = if inputs.layout == 0 { Some(read_array::<GeometryDesc>(inputs.descs, inputs.count as usize)?) } else { None };
            let geometries = (0..u64::from(inputs.count))
                .map(|i| {
                    let g = match &array {
                        Some(all) => all[i as usize],
                        None => read::<u64>(inputs.descs + i * 8).and_then(read::<GeometryDesc>)?,
                    };
                    // Triangles only (kind 0); procedural boxes are a later stage.
                    (g.kind == 0).then_some(victory_gpu::hwrt::Geometry {
                        flags: g.flags,
                        transform: g.transform,
                        index_format: g.index_format,
                        vertex_format: g.vertex_format,
                        index_count: g.index_count,
                        vertex_count: g.vertex_count,
                        index_buffer: g.index_buffer,
                        vertex_buffer: g.vertex_buffer,
                        vertex_stride: g.vertex_stride,
                    })
                })
                .collect::<Option<Vec<_>>>()?;
            Some(victory_gpu::hwrt::Inputs::Bottom { geometries, flags: inputs.flags })
        }
        _ => None,
    }
}

extern "system" fn build_batched2(this: *mut c_void, list: *mut c_void, count: u32, descs: *const c_void) {
    if let Some(n) = counted(1) {
        tracing::info!(n, count, first_words = %words(descs, 16), "acceleration-structure census: batched build (console type, layout observed)");
    }
    type F = extern "system" fn(*mut c_void, *mut c_void, u32, *const c_void);
    if let Some(f) = original::<F>(1) {
        f(this, list, count, descs);
    }
}

extern "system" fn copy(this: *mut c_void, list: *mut c_void, dest: u64, source: u64, mode: u32) {
    if let Some(n) = counted(2) {
        tracing::info!(n, dest = format_args!("{dest:#x}"), source = format_args!("{source:#x}"), mode, "acceleration-structure census: copy (1 compact)");
    }
    type F = extern "system" fn(*mut c_void, *mut c_void, u64, u64, u32);
    if let Some(f) = original::<F>(2) {
        f(this, list, dest, source, mode);
    }
    victory_gpu::hwrt::asked_copy(dest, source, mode);
}

extern "system" fn prebuild(this: *mut c_void, inputs: *const Inputs, stream: *const c_void, info: *mut PrebuildInfo) {
    type F = extern "system" fn(*mut c_void, *const Inputs, *const c_void, *mut PrebuildInfo);
    if let Some(f) = original::<F>(3) {
        f(this, inputs, stream, info);
    }
    if let Some(n) = counted(3)
        && let (Some(i), Some(p)) = (read::<Inputs>(inputs as u64), read::<PrebuildInfo>(info as u64))
    {
        tracing::info!(
            n,
            result = p.result_max,
            scratch = p.scratch,
            update_scratch = p.update_scratch,
            stream = %words(stream, 8),
            "acceleration-structure census: prebuild: {}",
            describe(&i)
        );
    }
}

extern "system" fn rehydrate_batched2(this: *mut c_void, list: *mut c_void, count: u32, descs: *const BuildDesc, sizes: *const u64) -> i32 {
    if let Some(n) = counted(4) {
        // (Only the first description's words: what its inputs' union holds for a shipped
        // structure is what the census is to find out, so nothing is followed.)
        tracing::info!(n, count, first = %words(descs.cast(), 12), sizes = %words(sizes.cast(), 4), "acceleration-structure census: batched rehydrate (2)");
    }
    type F = extern "system" fn(*mut c_void, *mut c_void, u32, *const BuildDesc, *const u64) -> i32;
    let r = original::<F>(4).map_or_else(unbound, |f| f(this, list, count, descs, sizes));
    rehydrated(count, descs);
    r
}

extern "system" fn rehydrate_batched(this: *mut c_void, list: *mut c_void, count: u32, descs: *const BuildDesc) -> i32 {
    if let Some(n) = counted(5) {
        tracing::info!(n, count, first = %words(descs.cast(), 12), "acceleration-structure census: batched rehydrate");
    }
    type F = extern "system" fn(*mut c_void, *mut c_void, u32, *const BuildDesc) -> i32;
    let r = original::<F>(5).map_or_else(unbound, |f| f(this, list, count, descs));
    rehydrated(count, descs);
    r
}

extern "system" fn rehydrate(this: *mut c_void, device: *mut c_void, desc: *const BuildDesc) -> i32 {
    if let Some(n) = counted(6) {
        tracing::info!(n, desc = %words(desc.cast(), 12), "acceleration-structure census: rehydrate (on the device, no list)");
    }
    type F = extern "system" fn(*mut c_void, *mut c_void, *const BuildDesc) -> i32;
    let r = original::<F>(6).map_or_else(unbound, |f| f(this, device, desc));
    if victory_gpu::hwrt::enabled()
        && let Some(d) = read::<BuildDesc>(desc as u64)
    {
        victory_gpu::hwrt::asked_rehydrate(d.dest);
    }
    r
}

/// The destinations of a batched rehydrate's `count` descriptions, handed to hardware ray tracing
/// (each read through the guarded read; at most [`MOST_GEOMETRIES`] of them).
fn rehydrated(count: u32, descs: *const BuildDesc) {
    if !victory_gpu::hwrt::enabled() {
        return;
    }
    for i in 0..u64::from(count.min(MOST_GEOMETRIES)) {
        match read::<BuildDesc>(descs as u64 + i * 48) {
            Some(d) => victory_gpu::hwrt::asked_rehydrate(d.dest),
            None => victory_gpu::hwrt::dropped(),
        }
    }
}

/// What a rehydrate answers if the title's own function were not bound: a failure (said once),
/// never success, so the title does not trace a structure nobody unpacked.
fn unbound() -> i32 {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| tracing::error!("acceleration-structure census: a rehydrate with the title's own function not bound: failed"));
    0x8000_4005_u32 as i32
}

/// For the five-second line: calls of each kind so far (build, batched build, copy, prebuild,
/// batched rehydrate 2, batched rehydrate, rehydrate).
pub fn calls() -> [u64; 7] {
    std::array::from_fn(|i| CALLS[i].load(Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The skipped exports: every name once, the prebuild information and the constructor not
    /// among them (the title sizes its memory by the first), each with its kind.
    #[test]
    fn the_skipped_exports_are_the_builds_copies_rehydrations_and_validations() {
        let names: Vec<&str> = STUBBED.iter().map(|(n, _)| *n).collect();
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), names.len());
        assert!(!names.contains(&NAMES[3]), "the prebuild information stays the library's");
        assert_eq!(STUBBED.iter().filter(|(_, k)| *k == Stub::Rehydrate).count(), 3);
        assert!(STUBBED.iter().any(|(n, k)| *n == NAMES[2] && *k == Stub::Copy));
    }

    #[test]
    fn the_public_types_have_the_dxr_headers_sizes() {
        assert_eq!(std::mem::size_of::<Inputs>(), 24);
        assert_eq!(std::mem::size_of::<BuildDesc>(), 48);
        assert_eq!(std::mem::size_of::<GeometryDesc>(), 56);
        assert_eq!(std::mem::size_of::<PrebuildInfo>(), 24);
    }

    #[test]
    fn only_the_builder_librarys_named_exports_are_interposed() {
        assert!(interpose("?Set64BitMortonCodes@XboxBvhBuilder@@QEAAX_N@Z", 1).is_none());
        assert!(interpose(NAMES[2], 0x1234).is_some());
        assert_eq!(ORIGINALS[2].load(Relaxed), 0x1234);
    }

    #[test]
    fn a_bottom_level_is_described_by_its_first_geometry() {
        let geometry = GeometryDesc {
            kind: 0,
            flags: 1,
            transform: 0,
            index_format: 42,
            vertex_format: 6,
            index_count: 36,
            vertex_count: 8,
            index_buffer: 0x1000,
            vertex_buffer: 0x2000,
            vertex_stride: 12,
        };
        let inputs = Inputs { kind: 1, flags: 0, count: 1, layout: 0, descs: &raw const geometry as u64 };
        let s = describe(&inputs);
        assert!(s.contains("indices 36 vertices 8") && s.contains("stride 12"), "{s}");
    }
}
