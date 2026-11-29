//! Does a plain copy from an upload buffer into a buffer in the card's memory
//! run on this PC? `victory replay` lost the device at its first copy of 14 MB
//! or more (2026-11-29); this is that copy with nothing else around it.
//!
//!     cargo run --release -p victory-gpu --example gpu_copy_probe -- [vendor id in hex, default 10de]
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::Interface;

fn buffer(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, size: u64, state: D3D12_RESOURCE_STATES) -> windows::core::Result<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation.
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made)? };
    made.ok_or_else(windows::core::Error::empty)
}

fn main() -> windows::core::Result<()> {
    let vendor = std::env::args().nth(1).and_then(|v| u32::from_str_radix(&v, 16).ok()).unwrap_or(0x10de);
    // SAFETY: plain creation, queries and one copy per size.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
        let mut adapter = None;
        for i in 0.. {
            let Ok(a) = factory.EnumAdapters1(i) else { break };
            let d = a.GetDesc1()?;
            println!("adapter {i}: {} vendor {:x} device {:x}", String::from_utf16_lossy(&d.Description).trim_end_matches('\0'), d.VendorId, d.DeviceId);
            if d.VendorId == vendor && adapter.is_none() {
                adapter = Some(a);
            }
        }
        let mut device: Option<ID3D12Device> = None;
        match &adapter {
            Some(a) => D3D12CreateDevice(a, D3D_FEATURE_LEVEL_12_0, &mut device)?,
            None => D3D12CreateDevice(None, D3D_FEATURE_LEVEL_12_0, &mut device)?,
        }
        let device = device.ok_or_else(windows::core::Error::empty)?;
        let queue: ID3D12CommandQueue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })?;
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
        let event = CreateEventW(None, false, false, None)?;
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
        let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
        list.Close()?;
        let mut value = 0u64;
        for mb in [0u64, 1, 8, 16, 32, 64, 256] {
            let size = if mb == 0 { 256 } else { mb << 20 };
            let from = buffer(&device, D3D12_HEAP_TYPE_UPLOAD, size, D3D12_RESOURCE_STATE_GENERIC_READ)?;
            let to = buffer(&device, D3D12_HEAP_TYPE_DEFAULT, size, D3D12_RESOURCE_STATE_COMMON)?;
            let mut data = std::ptr::null_mut();
            from.Map(0, None, Some(&mut data))?;
            std::ptr::write_bytes(data.cast::<u8>(), 0x5a, size as usize);
            let began = std::time::Instant::now();
            allocator.Reset()?;
            list.Reset(&allocator, None)?;
            list.CopyBufferRegion(&to, 0, &from, 0, size);
            list.Close()?;
            queue.ExecuteCommandLists(&[Some(list.cast()?)]);
            value += 1;
            queue.Signal(&fence, value)?;
            fence.SetEventOnCompletion(value, event)?;
            let waited = WaitForSingleObject(event, 20_000);
            let removed = device.GetDeviceRemovedReason();
            println!("copy of {size} bytes: waited {:?}, {:.1} ms, device {removed:?}", waited, began.elapsed().as_secs_f64() * 1e3);
            if removed.is_err() {
                break;
            }
        }
        let _ = CloseHandle(event);
    }
    Ok(())
}
