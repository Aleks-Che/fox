//! NVIDIA NVAPI CPU-Visible VRAM (CVV) heaps for cards without D3D12 GPU upload heaps.
//!
//! `D3D12_FEATURE_DATA_D3D12_OPTIONS16::GPUUploadHeapSupported` requires WDDM 3.2 (Windows 11 24H2)
//! on Ampere+ (RTX 30/40/50) and is always reported as `false` on Turing (RTX 20), even when the
//! PCIe BAR1 / Resizable BAR aperture exceeds 256 MiB. On Windows 10 22H2 (WDDM 2.7) it is `false`
//! on every card, so [`crate::host::Host::mapped_card_buffer`] has no CPU-visible VRAM at all.
//! NVAPI CVV (`NvAPI_D3D12_CreateHeap2` with `NV_D3D12_HEAP_FLAG_CPUVISIBLE_VIDMEM = 1`, available
//! since driver R465) provides an independent CPU-visible VRAM path for those NVIDIA configurations.
//!
//! Opt-in via `VICTORY_CVV=1` (off by default; when off, `nvapi64.dll` is not loaded and default
//! behaviour is unchanged). Without the DLL, without an expanded BAR, or on a non-NVIDIA card the
//! probe answers `None` and everything behaves as before.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Foundation::{E_FAIL, E_INVALIDARG};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE, D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT,
    D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L0, ID3D12Device, ID3D12Heap,
};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{GUID, Interface, PCSTR, w};

/// Function IDs from NVIDIA's `nvapi_interface.h`.
const ID_INITIALIZE: u32 = 0x0150_E828;
const ID_QUERY_CPU_VISIBLE_VIDMEM: u32 = 0x2632_2BC3;
const ID_CREATE_HEAP2: u32 = 0x924B_E9D6;

/// `NV_D3D12_HEAP_FLAG_CPUVISIBLE_VIDMEM` from `nvapi.h`.
const NV_D3D12_HEAP_FLAG_CPUVISIBLE_VIDMEM: u32 = 1;

/// Stock non-ReBAR RTX 20/30 cards report 200-256 MiB of CVV; only treat CVV as a
/// Resizable-BAR-class mapped VRAM pool when the aperture exceeds 256 MiB.
pub(crate) const MIN_EXPANDED_BAR_BYTES: u64 = 256 << 20;

/// `NV_HEAP_PARAMS_V1` from `nvapi.h`.
#[repr(C)]
struct NvHeapParams {
    version: u32,
    nv_heap_flags: u32,
}

/// `MAKE_NVAPI_VERSION(NV_HEAP_PARAMS_V1, 1)`.
const NV_HEAP_PARAMS_VER1: u32 = (size_of::<NvHeapParams>() as u32) | (1 << 16);

const _: () = assert!(size_of::<NvHeapParams>() == 8);
const _: () = assert!(NV_HEAP_PARAMS_VER1 == 0x0001_0008);

pub(crate) type QueryInterfaceFn = unsafe extern "C" fn(u32) -> *mut c_void;
type InitializeFn = unsafe extern "C" fn() -> i32;
type QueryCvvFn = unsafe extern "C" fn(*mut c_void, *mut u64, *mut u64) -> i32;
type CreateHeap2Fn = unsafe extern "C" fn(
    *mut c_void,
    *const D3D12_HEAP_DESC,
    *const NvHeapParams,
    *const GUID,
    *mut *mut c_void,
) -> i32;

struct NvApi {
    query_cvv: QueryCvvFn,
    create_heap2: CreateHeap2Fn,
}

/// Whether NVAPI CVV is requested for this run (`VICTORY_CVV=1`; off by default). Read once.
pub(crate) fn asked() -> bool {
    static ASKED: OnceLock<bool> = OnceLock::new();
    *ASKED.get_or_init(|| crate::switch::on("VICTORY_CVV"))
}

/// Dynamically load `nvapi64.dll` from `System32`, call `NvAPI_Initialize` once,
/// and return `nvapi_QueryInterface`. Shared by both CVV heaps and standalone
/// NVAPI Reflex (`crate::reflex`). The module handle is kept loaded for the
/// lifetime of the process.
pub(crate) fn query_interface() -> Result<QueryInterfaceFn, String> {
    static QUERY: OnceLock<Result<QueryInterfaceFn, String>> = OnceLock::new();
    QUERY
        .get_or_init(|| {
            // SAFETY: `LoadLibraryExW` with `LOAD_LIBRARY_SEARCH_SYSTEM32` and a NUL-terminated static
            // wide literal; `GetProcAddress` with a NUL-terminated ASCII literal. Function pointers are
            // checked for null before transmuting to the exact signatures published in `nvapi.h`.
            unsafe {
                let dll = LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)
                    .map_err(|_| "no nvapi64.dll: the card's driver is not NVIDIA's".to_owned())?;
                let qi_raw = GetProcAddress(
                    dll,
                    PCSTR::from_raw(c"nvapi_QueryInterface".as_ptr().cast()),
                )
                .ok_or_else(|| "nvapi64.dll has no nvapi_QueryInterface".to_owned())?;
                let qi = std::mem::transmute::<unsafe extern "system" fn() -> isize, QueryInterfaceFn>(
                    qi_raw,
                );
                let init_raw = qi(ID_INITIALIZE);
                if init_raw.is_null() {
                    return Err("NVAPI has no NvAPI_Initialize".to_owned());
                }
                let init = std::mem::transmute::<*mut c_void, InitializeFn>(init_raw);
                let init_status = init();
                if init_status != 0 {
                    tracing::warn!(status = init_status, "NvAPI_Initialize failed");
                    return Err(format!("NvAPI_Initialize: status {init_status}"));
                }
                Ok(qi)
            }
        })
        .clone()
}

/// Resolve the CVV entry points via the shared initialized [`query_interface`].
fn api() -> Option<&'static NvApi> {
    static API: OnceLock<Option<NvApi>> = OnceLock::new();
    API.get_or_init(|| {
        let qi = query_interface().ok()?;
        // SAFETY: `qi` is an initialized `nvapi_QueryInterface`; returned function pointers are
        // checked for null before transmuting to the exact signatures published in `nvapi.h`.
        unsafe {
            let query_raw = qi(ID_QUERY_CPU_VISIBLE_VIDMEM);
            let heap2_raw = qi(ID_CREATE_HEAP2);
            if query_raw.is_null() || heap2_raw.is_null() {
                tracing::warn!("nvapi64.dll is missing required CVV entry points");
                return None;
            }
            Some(NvApi {
                query_cvv: std::mem::transmute::<*mut c_void, QueryCvvFn>(query_raw),
                create_heap2: std::mem::transmute::<*mut c_void, CreateHeap2Fn>(heap2_raw),
            })
        }
    })
    .as_ref()
}

/// Align a requested byte size up to D3D12's 64 KiB placement alignment (at least one alignment unit).
fn heap_size_bytes(size: u64) -> Option<u64> {
    let align = u64::from(D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT);
    size.max(1).checked_next_multiple_of(align)
}

/// Whether a reported CVV total represents an expanded BAR1 aperture (> 256 MiB).
pub(crate) fn has_expanded_bar(total: u64) -> bool {
    total > MIN_EXPANDED_BAR_BYTES
}

/// Total bytes of NVAPI CPU-visible video memory reported for `device`, cached once per process.
/// Opt-in via `VICTORY_CVV=1`; without it the DLL is never loaded.
pub(crate) fn cpu_visible_vidmem(device: &ID3D12Device) -> Option<u64> {
    static TOTAL: OnceLock<Option<u64>> = OnceLock::new();
    *TOTAL.get_or_init(|| {
        if !asked() {
            return None;
        }
        let api = api()?;
        let mut total = 0u64;
        let mut free = 0u64;
        // SAFETY: `device.as_raw()` is a live `ID3D12Device` pointer and `total`/`free` are valid
        // writable out-parameters matching `NvAPI_D3D12_QueryCpuVisibleVidmem`.
        let status = unsafe { (api.query_cvv)(device.as_raw(), &raw mut total, &raw mut free) };
        if status != 0 || total == 0 {
            tracing::warn!(
                status,
                total,
                "NvAPI_D3D12_QueryCpuVisibleVidmem unavailable"
            );
            return None;
        }
        tracing::info!(
            total_mib = total >> 20,
            free_mib = free >> 20,
            "NVAPI CPU-visible vidmem"
        );
        Some(total)
    })
}

/// Create a CPU-visible VRAM heap via `NvAPI_D3D12_CreateHeap2` (`CUSTOM` + `WRITE_COMBINE` + `L0`,
/// which honours `NV_D3D12_HEAP_FLAG_CPUVISIBLE_VIDMEM` while permitting UAV + `COMMON`).
pub(crate) fn create_cpu_visible_heap(
    device: &ID3D12Device,
    size: u64,
) -> windows::core::Result<ID3D12Heap> {
    let api = api().ok_or_else(|| windows::core::Error::from(E_FAIL))?;
    let bytes = heap_size_bytes(size).ok_or_else(|| windows::core::Error::from(E_INVALIDARG))?;
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: bytes,
        Properties: D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        },
        Alignment: u64::from(D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT),
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let params = NvHeapParams {
        version: NV_HEAP_PARAMS_VER1,
        nv_heap_flags: NV_D3D12_HEAP_FLAG_CPUVISIBLE_VIDMEM,
    };
    let iid = ID3D12Heap::IID;
    let mut raw: *mut c_void = std::ptr::null_mut();
    // SAFETY: `device.as_raw()` is a live `ID3D12Device`; `desc`, `params` and `iid` point to valid
    // structures for the duration of the call. On success (`status == 0` and non-null `raw`), NVAPI
    // returns an owning COM reference to `ID3D12Heap`, which `from_raw` adopts.
    let status = unsafe {
        (api.create_heap2)(
            device.as_raw(),
            &raw const desc,
            &raw const params,
            &raw const iid,
            &raw mut raw,
        )
    };
    if status != 0 || raw.is_null() {
        tracing::warn!(status, bytes, "NvAPI_D3D12_CreateHeap2 failed");
        return Err(windows::core::Error::from(E_FAIL));
    }
    // SAFETY: `raw` is a non-null owning `ID3D12Heap` COM pointer returned by `CreateHeap2`.
    Ok(unsafe { ID3D12Heap::from_raw(raw) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heap_params_layout_and_version_match_nvapi() {
        assert_eq!(size_of::<NvHeapParams>(), 8);
        assert_eq!(NV_HEAP_PARAMS_VER1, 0x0001_0008);
    }

    #[test]
    fn expanded_bar_requires_more_than_256_mib() {
        assert!(!has_expanded_bar(0));
        assert!(!has_expanded_bar(200 << 20));
        assert!(!has_expanded_bar(256 << 20));
        assert!(has_expanded_bar((256 << 20) + 1));
        assert!(has_expanded_bar(16 << 30));
    }

    #[test]
    fn heap_size_rounds_up_to_placement_alignment() {
        let align = u64::from(D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT);
        assert_eq!(heap_size_bytes(0), Some(align));
        assert_eq!(heap_size_bytes(1), Some(align));
        assert_eq!(heap_size_bytes(4096), Some(align));
        assert_eq!(heap_size_bytes(align), Some(align));
        assert_eq!(heap_size_bytes(align + 1), Some(2 * align));
        assert_eq!(heap_size_bytes(u64::MAX), None);
    }

    /// A CVV buffer is mapped, written by the CPU and written by a shader
    /// through its UAV; the card reads what the CPU wrote and the CPU reads
    /// what the shader wrote. Only runs where the CVV backend was chosen
    /// (`VICTORY_CVV=1`, an NVIDIA card with an expanded BAR and no GPU
    /// upload heaps); elsewhere it returns without touching NVAPI.
    #[test]
    fn cvv_buffer_is_written_by_the_cpu_and_by_a_shader() {
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::Win32::Graphics::Direct3D12::*;
        use windows::core::s;

        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        if !crate::host::mapped_card_is_cvv(&host.device) {
            return; // not the CVV backend (no VICTORY_CVV=1, no NVIDIA ReBAR)
        }
        const BYTES: usize = 65536;
        let Some((buffer, data)) = host.mapped_card_buffer(BYTES as u64, true) else {
            panic!("CVV was probed available but no buffer could be made");
        };
        let (back, back_data) = host.shared_buffer(BYTES as u64).unwrap();
        // SAFETY: mappings of `BYTES` bytes; a list, a queue and a fence of
        // the test's own, and nothing is read before the work has run.
        unsafe {
            for i in 0..BYTES {
                data.add(i).write((i * 7 + i / 251) as u8);
            }
            let device = &host.device;
            let source = r#"
RWByteAddressBuffer buf : register(u0);
[RootSignature("UAV(u0)")]
[numthreads(64, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    uint at = id.x * 4u;
    buf.Store(at, buf.Load(at) + 1u);
}
"#;
            let mut code: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
            D3DCompile(
                source.as_ptr().cast(),
                source.len(),
                s!("cvv"),
                None,
                None,
                s!("main"),
                s!("cs_5_1"),
                0,
                0,
                &mut code,
                None,
            )
            .unwrap();
            let code = code.unwrap();
            let bytes = std::slice::from_raw_parts(
                code.GetBufferPointer().cast::<u8>(),
                code.GetBufferSize(),
            );
            let root: ID3D12RootSignature = device.CreateRootSignature(0, bytes).unwrap();
            let pso: ID3D12PipelineState = device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE {
                        pShaderBytecode: bytes.as_ptr().cast(),
                        BytecodeLength: bytes.len(),
                    },
                    ..Default::default()
                })
                .unwrap();
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .unwrap();
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .unwrap();
            // The shader adds one to every dword through the buffer's UAV.
            let heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 1,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    ..Default::default()
                })
                .unwrap();
            let at = heap.GetCPUDescriptorHandleForHeapStart();
            let uav_desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_UAV {
                        FirstElement: 0,
                        NumElements: (BYTES / 4) as u32,
                        StructureByteStride: 0,
                        CounterOffsetInBytes: 0,
                        Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                    },
                },
            };
            device.CreateUnorderedAccessView(&buffer, None::<&ID3D12Resource>, Some(&uav_desc), at);
            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&pso);
            list.SetDescriptorHeaps(&[Some(heap.clone())]);
            list.SetComputeRootDescriptorTable(0, heap.GetGPUDescriptorHandleForHeapStart());
            list.Dispatch((BYTES / 4 / 64) as u32, 1, 1);
            list.CopyBufferRegion(&back, 0, &buffer, 0, BYTES as u64);
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            queue.Signal(&fence, 1).unwrap();
            fence
                .SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default())
                .unwrap();
            for i in 0..BYTES / 4 {
                let wrote = u32::from_le_bytes([
                    (i * 4 * 7 + i * 4 / 251) as u8,
                    ((i * 4 + 1) * 7 + (i * 4 + 1) / 251) as u8,
                    ((i * 4 + 2) * 7 + (i * 4 + 2) / 251) as u8,
                    ((i * 4 + 3) * 7 + (i * 4 + 3) / 251) as u8,
                ]);
                let seen = back_data.cast::<u32>().add(i).read_volatile();
                assert_eq!(seen, wrote.wrapping_add(1), "dword {i}");
            }
            assert!(device.GetDeviceRemovedReason().is_ok());
        }
    }
}
