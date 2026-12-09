//! Buffer shader resource views by byte offset.
//!
//! `ID3D12Device::CreateShaderResourceView` places a buffer view by element
//! and, on Microsoft's runtime, takes none that ends past the buffer's
//! first 4 GiB: it removes the device (DXGI_ERROR_INVALID_CALL), with or
//! without the debug layer, for raw, typed and structured views alike
//! (measured on D3D12Core 10.0.26100.9278 and on the Agility SDK's
//! 1.620.2; a raw view ending at byte
//! 0xFFFFFFC0 is taken, one ending at 0xFFFFFFF0 is not; unordered access
//! views are not held to it; vkd3d-proton takes any). A view inside a
//! host copy longer than 4 GiB needs a byte offset.
//!
//! `ID3D12Device15::TryCreateShaderResourceView` with
//! `D3D12_SRV_DIMENSION_BUFFER_BYTE_OFFSET` places the view by a 64-bit
//! byte offset and size (Microsoft's `D3D12RevisedCreateViews.md`), is
//! taken anywhere in the buffer, and answers a view it refuses with an
//! error in place of the removal. It needs the Agility SDK's runtime
//! (`apps/victory` names it to the loader) and a driver that reports
//! `D3D12_OPTIONS22.CreateByteOffsetViewsSupported`. Where the device has
//! it every buffer view is made that way; where it has not (the system
//! runtime on Windows 10, vkd3d-proton), by element as before.
//!
//! `VICTORY_BYTE_VIEWS=0` makes every buffer view by element, as on a device
//! without them, so a device removal that goes with this path can be told
//! from one that does not (a view ending past 4 GiB is then refused again).
//!
//! Not to be confused with `VICTORY_ALIAS_VIEW` (`ID3D12Device10`, relaxed
//! format casting): that is another mechanism and is left as it is.

use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::core::{GUID, HRESULT, IUnknown, Interface};

/// `ID3D12Device15`.
const DEVICE15: GUID = GUID::from_u128(0x76cff76f_1e9b_4450_8cdc_34f1af788e5b);
/// `D3D12_FEATURE_D3D12_OPTIONS22`.
const OPTIONS22: D3D12_FEATURE = D3D12_FEATURE(65);
/// `D3D12_SRV_DIMENSION_BUFFER_BYTE_OFFSET`.
const BYTE_OFFSET: D3D12_SRV_DIMENSION = D3D12_SRV_DIMENSION(12);

/// `D3D12_SHADER_RESOURCE_VIEW_DESC` with its `D3D12_BUFFER_SRV_BYTE_OFFSET`.
#[repr(C)]
struct Desc {
    format: DXGI_FORMAT,
    dimension: D3D12_SRV_DIMENSION,
    mapping: u32,
    offset: u64,
    size: u64,
    stride: u32,
    flags: D3D12_BUFFER_SRV_FLAGS,
}
const _: () = assert!(size_of::<Desc>() == size_of::<D3D12_SHADER_RESOURCE_VIEW_DESC>());

type TryCreate = unsafe extern "system" fn(
    *mut c_void,
    *mut c_void,
    *const Desc,
    D3D12_CPU_DESCRIPTOR_HANDLE,
) -> HRESULT;

/// The device as `ID3D12Device15`, with its `TryCreateShaderResourceView`.
struct ByOffset {
    device: IUnknown,
    create: TryCreate,
}
// SAFETY: a D3D12 device is free-threaded.
unsafe impl Send for ByOffset {}
// SAFETY: as above.
unsafe impl Sync for ByOffset {}

/// Asked of the host device once, and said.
fn by_offset(device: &ID3D12Device) -> Option<&'static ByOffset> {
    static BY_OFFSET: OnceLock<Option<ByOffset>> = OnceLock::new();
    BY_OFFSET
        .get_or_init(|| {
            if std::env::var("VICTORY_BYTE_VIEWS").is_ok_and(|v| matches!(v.trim(), "0" | "off")) {
                tracing::info!(
                    "buffer views by byte offset: off (VICTORY_BYTE_VIEWS=0), every buffer view is made by element"
                );
                return None;
            }
            // `D3D12_FEATURE_DATA_D3D12_OPTIONS22`: BOOL ShaderExecutionReorderingActuallyReorders,
            // BOOL CreateByteOffsetViewsSupported, UINT Max1DDispatchSize, UINT Max1DDispatchMeshSize.
            let mut options = [0i32; 4];
            // SAFETY: writes `options` of the given size.
            let asked =
                unsafe { device.CheckFeatureSupport(OPTIONS22, options.as_mut_ptr().cast(), size_of_val(&options) as u32) };
            let supported = asked.is_ok() && options[1] != 0;
            let mut raw: *mut c_void = std::ptr::null_mut();
            // SAFETY: a live device; `raw` takes a reference of its own.
            let device15 = unsafe { device.query(&DEVICE15, &mut raw) }
                .ok()
                .ok()
                .filter(|()| !raw.is_null())
                // SAFETY: the reference `query` gave.
                .map(|()| unsafe { IUnknown::from_raw(raw) });
            tracing::info!(
                device15 = device15.is_some(),
                asked = ?asked.as_ref().err(),
                supported,
                "buffer views by byte offset (ID3D12Device15, D3D12_OPTIONS22): without them a view ending past a \
                 buffer's first 4 GiB is refused by Microsoft's runtime, which removes the device"
            );
            let device = device15.filter(|_| supported)?;
            // `ID3D12Device15` adds RegisterTrimNotificationCallback,
            // UnregisterTrimNotificationCallback and then
            // TryCreateShaderResourceView to `ID3D12Device14`'s methods.
            let index = size_of::<ID3D12Device14_Vtbl>() / size_of::<usize>() + 2;
            // SAFETY: a COM object's first word is its table of methods,
            // which for this interface has more than `index` entries.
            let create = unsafe { *(*device.as_raw().cast::<*const TryCreate>()).add(index) };
            Some(ByOffset { device, create })
        })
        .as_ref()
}

/// The buffer view `desc` (dimension BUFFER) of `buffer` into the slot `at`:
/// by byte offset where the device has it, else by element. `element` is the
/// bytes of one of its elements (4 for a raw view, the stride of a
/// structured one, the format's size of a typed one). A view the runtime
/// refuses by byte offset leaves the slot as it was, said once.
pub(crate) fn srv(
    device: &ID3D12Device,
    buffer: &ID3D12Resource,
    desc: &D3D12_SHADER_RESOURCE_VIEW_DESC,
    element: u64,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) {
    let Some(by_offset) = by_offset(device).filter(|_| element > 0) else {
        // SAFETY: a live buffer and a slot of a heap of ours.
        unsafe { device.CreateShaderResourceView(buffer, Some(desc), at) };
        return;
    };
    // SAFETY: the caller's view is a buffer's.
    let view = unsafe { desc.Anonymous.Buffer };
    let by_bytes = Desc {
        format: desc.Format,
        dimension: BYTE_OFFSET,
        mapping: desc.Shader4ComponentMapping,
        offset: view.FirstElement * element,
        size: u64::from(view.NumElements) * element,
        stride: view.StructureByteStride,
        flags: view.Flags,
    };
    // SAFETY: the device's own method, a live buffer, a slot of a heap of ours.
    let made =
        unsafe { (by_offset.create)(by_offset.device.as_raw(), buffer.as_raw(), &by_bytes, at) };
    if made.is_err() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::warn!(
                error = %windows::core::Error::from(made),
                format = desc.Format.0,
                offset = format_args!("{:#x}", by_bytes.offset),
                size = format_args!("{:#x}", by_bytes.size),
                stride = by_bytes.stride,
                flags = by_bytes.flags.0,
                "buffer view by byte offset: refused, its slot is left as it was"
            );
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_offset_desc_matches_the_srv_desc_size() {
        assert_eq!(
            size_of::<Desc>(),
            size_of::<D3D12_SHADER_RESOURCE_VIEW_DESC>()
        );
        assert_eq!(
            DEVICE15,
            GUID::from_u128(0x76cff76f_1e9b_4450_8cdc_34f1af788e5b)
        );
        assert_eq!(OPTIONS22.0, 65);
        assert_eq!(BYTE_OFFSET.0, 12);
    }

    /// A byte-offset view is made where the device offers it, and a shader
    /// reads the bytes at the offset; a view ending past the buffer's first
    /// 4 GiB is taken too (by element the runtime refuses it and removes the
    /// device). Only runs on a device with `ID3D12Device15` and
    /// `CreateByteOffsetViewsSupported` (the Agility runtime and a driver
    /// that reports it); elsewhere it returns without making anything.
    #[test]
    fn byte_offset_views_read_the_right_bytes_including_past_4_gib() {
        use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_UNKNOWN,
        };
        use windows::core::s;

        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let device = &host.device;
        if by_offset(device).is_none() {
            return; // no byte-offset views on this device (or VICTORY_BYTE_VIEWS=0)
        }
        // A buffer past 4 GiB: a view ending beyond it is what by-element
        // views are refused for. 4 GiB + 64 KiB of upload memory is a lot to
        // ask of a test machine; where it cannot be had the test says so and
        // tries the small case alone.
        let big: Option<ID3D12Resource> = {
            let heap = D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_UPLOAD,
                ..Default::default()
            };
            let desc = D3D12_RESOURCE_DESC {
                Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
                Width: (1u64 << 32) + (64 << 10),
                Height: 1,
                DepthOrArraySize: 1,
                MipLevels: 1,
                SampleDesc: windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
                ..Default::default()
            };
            let mut buffer: Option<ID3D12Resource> = None;
            // SAFETY: plain committed buffer creation; the out pointer is ours.
            unsafe {
                device
                    .CreateCommittedResource(
                        &heap,
                        D3D12_HEAP_FLAG_NONE,
                        &desc,
                        D3D12_RESOURCE_STATE_GENERIC_READ,
                        None,
                        &mut buffer,
                    )
                    .ok()
                    .and(buffer)
            }
        };
        if big.is_none() {
            eprintln!("no 4 GiB upload buffer could be made here; the past-4-GiB case is skipped");
        }
        if let Some(big) = &big {
            // Upload memory is not zero-filled: put a known dword at the
            // first byte past 4 GiB, where the view will start.
            let mut data = std::ptr::null_mut();
            // SAFETY: a live buffer; the mapping holds its bytes.
            unsafe {
                big.Map(0, None, Some(&mut data)).unwrap();
                data.cast::<u8>()
                    .add(1usize << 32)
                    .cast::<u32>()
                    .write_volatile(0xDEAD_BEEF);
            }
        }
        // The small case: a 64 KiB buffer with a pattern, a raw view starting
        // at byte 1024, and a shader that loads dword 0 of the view.
        let (buffer, data) = host.shared_buffer(64 << 10).unwrap();
        // SAFETY: the mapping holds 64 KiB.
        unsafe {
            for i in 0..(64 << 10) / 4 {
                data.cast::<u32>()
                    .add(i)
                    .write_volatile(0x1000_0000 + i as u32);
            }
        }
        let read_first_dword = |buffer: &ID3D12Resource,
                                first_element: u64,
                                elements: u32|
         -> u32 {
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: DXGI_FORMAT_R32_TYPELESS,
                ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Buffer: D3D12_BUFFER_SRV {
                        FirstElement: first_element,
                        NumElements: elements,
                        StructureByteStride: 0,
                        Flags: D3D12_BUFFER_SRV_FLAG_RAW,
                    },
                },
            };
            // SAFETY: a live buffer, a descriptor heap and a list of the
            // test's own; nothing is read before the work has run.
            unsafe {
                let heap: ID3D12DescriptorHeap = device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: 2,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        ..Default::default()
                    })
                    .unwrap();
                let srv_at = heap.GetCPUDescriptorHandleForHeapStart();
                srv(device, buffer, &desc, 4, srv_at);
                let uav_at = D3D12_CPU_DESCRIPTOR_HANDLE {
                    ptr: srv_at.ptr
                        + device.GetDescriptorHandleIncrementSize(
                            D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        ) as usize,
                };
                let (out, out_data) = host.shared_buffer(256).unwrap();
                let uav_desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_UNKNOWN,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: 0,
                            NumElements: 64,
                            StructureByteStride: 4,
                            CounterOffsetInBytes: 0,
                            Flags: D3D12_BUFFER_UAV_FLAG_NONE,
                        },
                    },
                };
                device.CreateUnorderedAccessView(
                    &out,
                    None::<&ID3D12Resource>,
                    Some(&uav_desc),
                    uav_at,
                );
                let source = r#"
ByteAddressBuffer src : register(t0);
RWStructuredBuffer<uint> dst : register(u0);
[RootSignature("SRV(t0), UAV(u0)")]
[numthreads(1, 1, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    dst[0] = src.Load(0);
}
"#;
                let mut code: Option<windows::Win32::Graphics::Direct3D::ID3DBlob> = None;
                D3DCompile(
                    source.as_ptr().cast(),
                    source.len(),
                    s!("byteviews"),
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
                list.SetComputeRootSignature(&root);
                list.SetPipelineState(&pso);
                list.SetDescriptorHeaps(&[Some(heap.clone())]);
                list.SetComputeRootDescriptorTable(0, heap.GetGPUDescriptorHandleForHeapStart());
                list.SetComputeRootDescriptorTable(
                    1,
                    D3D12_GPU_DESCRIPTOR_HANDLE {
                        ptr: heap.GetGPUDescriptorHandleForHeapStart().ptr
                            + device.GetDescriptorHandleIncrementSize(
                                D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                            ) as u64,
                    },
                );
                list.Dispatch(1, 1, 1);
                list.Close().unwrap();
                queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
                let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
                queue.Signal(&fence, 1).unwrap();
                fence
                    .SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default())
                    .unwrap();
                out_data.cast::<u32>().read_volatile()
            }
        };
        // The view starts at byte 1024 (dword 256): the shader must read the
        // dword written there, not the buffer's first one.
        assert_eq!(read_first_dword(&buffer, 256, 1024), 0x1000_0000 + 256);
        if let Some(big) = &big {
            // A view ending past 4 GiB: by element Microsoft's runtime
            // refuses it (and removes the device); by byte offset it is taken.
            let first = (1u64 << 32) / 4; // the first dword past 4 GiB
            assert_eq!(read_first_dword(big, first, 16), 0xDEAD_BEEF);
            assert!(unsafe { device.GetDeviceRemovedReason() }.is_ok());
        }
    }
}
