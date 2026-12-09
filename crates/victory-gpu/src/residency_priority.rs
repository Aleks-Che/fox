//! WDDM video-memory residency priorities (`ID3D12Device1::SetResidencyPriority`).
//!
//! By default every D3D12 heap and committed resource receives
//! `D3D12_RESIDENCY_PRIORITY_NORMAL`. On 6–12 GiB GPUs under memory pressure,
//! WDDM's video memory manager (`VidMm`) treats render targets, depth-stencil
//! buffers, frame-generation surfaces, and GPU work heaps the same as cold
//! streamed textures or system-memory staging buffers, causing eviction stalls
//! when hot frame resources are paged out across PCIe.
//!
//! This module assigns a four-tier priority hierarchy strictly within D3D12's
//! guaranteed non-privileged range (`LOW`..=`HIGH`; `MAXIMUM` is avoided per
//! Microsoft's D3D12 guidance because it is not guaranteed on all systems):
//!
//! - [`Priority::Critical`] (`D3D12_RESIDENCY_PRIORITY_HIGH`, `0xA001_0000`):
//!   committed render targets, depth-stencil textures, frame generation and
//!   sharpening surfaces, and card-local buffer heaps (`crate::pooled`).
//! - [`Priority::Elevated`] (`0x9000_0000`, midpoint between `NORMAL` and `HIGH`):
//!   committed unordered-access textures, shader-writable card buffers, and
//!   CPU-visible VRAM (`GPU_UPLOAD` / NVAPI CVV, `crate::nvapi`) allocations.
//! - *(Untouched WDDM default `NORMAL`, `0x7800_0000`)*: read-only streamed and
//!   sampled textures, so WDDM trims cold streamed textures before hot targets.
//! - [`Priority::Low`] (`D3D12_RESIDENCY_PRIORITY_LOW`, `0x5000_0000`):
//!   system-memory upload, read-back, and shared staging heaps/buffers.
//!
//! Note: D3D12 requires `SetResidencyPriority` to be called on committed
//! resources or on the owning `ID3D12Heap` (never on placed resources).
//!
//! The tiers ride on the existing `VICTORY_RESIDENCY_PRIORITY` gate
//! (`crate::host::residency_priority`: off with `=0`, and gated on system RAM).
//! `VICTORY_RESIDENCY_TIERS=0` (or `off`/`false`/`no`) leaves the old behaviour
//! byte for byte: everything [`crate::host::keep_on_card`] is given gets `HIGH`
//! and nothing is demoted.
//!
//! Gate decision (RAM vs VRAM): the existing `VICTORY_RESIDENCY_PRIORITY_MIN_GB`
//! gate looks at system RAM while its comment speaks of budgets tightening,
//! which is really about VRAM. Kept as it is, conservatively: system RAM is a
//! proxy for both pools — Windows caps the card's share of the PC's memory
//! (the shared L0 budget staging lives in) at half the RAM, so a small-RAM
//! machine is tight on both sides, and the tiers themselves demote staging
//! (`Low`), which relieves the pressure the gate fears. Switching the gate to
//! VRAM alone would enable the feature on small-RAM/large-VRAM configurations
//! that were never tested; no hardware evidence supports a VRAM threshold yet.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use windows::Win32::Foundation::{E_NOINTERFACE, E_NOTIMPL};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE, D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_CUSTOM, D3D12_HEAP_TYPE_GPU_UPLOAD,
    D3D12_HEAP_TYPE_READBACK, D3D12_HEAP_TYPE_UPLOAD, D3D12_MEMORY_POOL_L1,
    D3D12_RESIDENCY_PRIORITY, D3D12_RESIDENCY_PRIORITY_HIGH, D3D12_RESIDENCY_PRIORITY_LOW,
    ID3D12Device, ID3D12Device1, ID3D12Heap, ID3D12Pageable, ID3D12Resource,
};
use windows::core::Interface;

/// Midpoint between `D3D12_RESIDENCY_PRIORITY_NORMAL` (`0x7800_0000`) and
/// `D3D12_RESIDENCY_PRIORITY_HIGH` (`0xA001_0000`).
const PRIORITY_ELEVATED: D3D12_RESIDENCY_PRIORITY =
    D3D12_RESIDENCY_PRIORITY(0x9000_0000_u32 as i32);

/// Residency tier for a committed resource or `ID3D12Heap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Priority {
    /// Render targets, depth-stencil buffers, frame-gen/sharpening surfaces,
    /// and card-local buffer heaps (`D3D12_RESIDENCY_PRIORITY_HIGH`).
    Critical,
    /// Shader-writable UAV textures, card UAV buffers, and CPU-visible VRAM
    /// buffers (strictly above WDDM `NORMAL`, below `Critical`).
    Elevated,
    /// System-memory upload, read-back, and shared staging allocations
    /// (`D3D12_RESIDENCY_PRIORITY_LOW`).
    Low,
}

impl Priority {
    #[inline]
    pub(crate) const fn raw(self) -> D3D12_RESIDENCY_PRIORITY {
        match self {
            Self::Critical => D3D12_RESIDENCY_PRIORITY_HIGH,
            Self::Elevated => PRIORITY_ELEVATED,
            Self::Low => D3D12_RESIDENCY_PRIORITY_LOW,
        }
    }

    #[inline]
    const fn bucket(self) -> usize {
        match self {
            Self::Critical => 0,
            Self::Elevated => 1,
            Self::Low => 2,
        }
    }
}

/// Applied residency priority calls by tier (`[Critical, Elevated, Low]`) plus failures.
static COUNTS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Cleared once if the runtime reports `ID3D12Device1` / `SetResidencyPriority` unsupported.
static SUPPORTED: AtomicBool = AtomicBool::new(true);

fn flag_on(value: Option<&std::ffi::OsStr>) -> bool {
    value
        .and_then(|v| v.to_str())
        .map(str::trim)
        .is_none_or(|v| {
            v != "0"
                && !v.eq_ignore_ascii_case("off")
                && !v.eq_ignore_ascii_case("false")
                && !v.eq_ignore_ascii_case("no")
        })
}

/// Whether the four-tier model is active (`VICTORY_RESIDENCY_TIERS`, default
/// on; `0`/`off`/`false`/`no` leaves the old `HIGH`-only behaviour). Read once.
#[inline]
pub(crate) fn tiers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = flag_on(std::env::var_os("VICTORY_RESIDENCY_TIERS").as_deref());
        tracing::info!(
            on,
            "residency: WDDM tiered residency priorities (VICTORY_RESIDENCY_TIERS)"
        );
        on
    })
}

/// Whether tiered tagging is active at all: the existing
/// `VICTORY_RESIDENCY_PRIORITY` gate (flag and system-RAM minimum,
/// [`crate::host::residency_priority`]) and the tiers switch.
#[inline]
pub(crate) fn enabled() -> bool {
    crate::host::residency_priority() && tiers()
}

/// Classifies a committed texture's `D3D12_RESOURCE_FLAGS` bitmask into a
/// residency tier, or `None` to leave read-only/streamed textures at WDDM's
/// default `NORMAL` priority.
///
/// Bit definitions match `D3D12_RESOURCE_FLAGS`:
/// `0x1` = `ALLOW_RENDER_TARGET`, `0x2` = `ALLOW_DEPTH_STENCIL`,
/// `0x4` = `ALLOW_UNORDERED_ACCESS`.
#[inline]
pub(crate) const fn for_texture_flags(flags: u32) -> Option<Priority> {
    const ALLOW_RENDER_TARGET: u32 = 1;
    const ALLOW_DEPTH_STENCIL: u32 = 2;
    const ALLOW_UNORDERED_ACCESS: u32 = 4;
    if flags & (ALLOW_RENDER_TARGET | ALLOW_DEPTH_STENCIL) != 0 {
        Some(Priority::Critical)
    } else if flags & ALLOW_UNORDERED_ACCESS != 0 {
        Some(Priority::Elevated)
    } else {
        None
    }
}

/// Classifies a heap by its properties: card-local memory is `Critical`,
/// CPU-visible VRAM (`GPU_UPLOAD`, or NVAPI CVV's `CUSTOM` + write-combine +
/// L0) is `Elevated`, and system-memory upload/read-back/shared staging is
/// `Low`.
pub(crate) fn for_heap_properties(properties: &D3D12_HEAP_PROPERTIES) -> Priority {
    match properties.Type {
        D3D12_HEAP_TYPE_GPU_UPLOAD => Priority::Elevated,
        D3D12_HEAP_TYPE_UPLOAD | D3D12_HEAP_TYPE_READBACK => Priority::Low,
        D3D12_HEAP_TYPE_CUSTOM => match properties.CPUPageProperty {
            // No CPU mapping: card-local (L1) is Critical; an L0 heap nothing
            // maps is staging all the same.
            D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE => {
                if properties.MemoryPoolPreference == D3D12_MEMORY_POOL_L1 {
                    Priority::Critical
                } else {
                    Priority::Low
                }
            }
            // Write-combined CPU-visible L0 is the NVAPI CVV shape; the
            // write-back one is the PC's memory shared with the card.
            D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE => Priority::Elevated,
            _ => Priority::Low,
        },
        // DEFAULT and anything else: the card's own memory.
        _ => Priority::Critical,
    }
}

/// Sets the WDDM residency priority of a **committed** `ID3D12Resource`.
///
/// Must not be called on placed resources (call [`set_heap`] on their owning
/// `ID3D12Heap` instead).
pub(crate) fn set_resource(device: &ID3D12Device, resource: &ID3D12Resource, priority: Priority) {
    if !enabled() || !SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(pageable) = resource.cast::<ID3D12Pageable>() {
        set_pageable(device, &pageable, priority);
    }
}

/// Sets the WDDM residency priority of an `ID3D12Heap` (covering all resources
/// placed inside it).
pub(crate) fn set_heap(device: &ID3D12Device, heap: &ID3D12Heap, priority: Priority) {
    if !enabled() || !SUPPORTED.load(Ordering::Relaxed) {
        return;
    }
    if let Ok(pageable) = heap.cast::<ID3D12Pageable>() {
        set_pageable(device, &pageable, priority);
    }
}

fn set_pageable(device: &ID3D12Device, pageable: &ID3D12Pageable, priority: Priority) {
    let Ok(device1) = device.cast::<ID3D12Device1>() else {
        if SUPPORTED.swap(false, Ordering::Relaxed) {
            tracing::info!(
                "residency: ID3D12Device1 unavailable; leaving default residency priorities"
            );
        }
        return;
    };
    let objects = [Some(pageable.clone())];
    let priorities = [priority.raw()];
    // SAFETY: `objects` and `priorities` are valid 1-element arrays backed by a live pageable.
    let result = unsafe { device1.SetResidencyPriority(1, objects.as_ptr(), priorities.as_ptr()) };
    match result {
        Ok(()) => {
            COUNTS[priority.bucket()].fetch_add(1, Ordering::Relaxed);
        }
        Err(e) if e.code() == E_NOTIMPL || e.code() == E_NOINTERFACE => {
            if SUPPORTED.swap(false, Ordering::Relaxed) {
                tracing::info!(error = %e, "residency: SetResidencyPriority unsupported; leaving default priorities");
            }
        }
        Err(e) => {
            COUNTS[3].fetch_add(1, Ordering::Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Ordering::Relaxed) {
                tracing::debug!(error = %e, ?priority, "residency: SetResidencyPriority failed (said once)");
            }
        }
    }
}

/// Applied calls by tier (`[Critical, Elevated, Low]`) plus failures.
pub(crate) fn counts() -> [u64; 4] {
    [
        COUNTS[0].load(Ordering::Relaxed),
        COUNTS[1].load(Ordering::Relaxed),
        COUNTS[2].load(Ordering::Relaxed),
        COUNTS[3].load(Ordering::Relaxed),
    ]
}

/// The counts for the log, at most once a minute (from the once-a-second
/// sweep, `crate::host::sweep`); silent while nothing was tagged.
pub(crate) fn log_counts() {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::coarse_ms();
    let next = NEXT.load(Ordering::Relaxed);
    if now < next
        || NEXT
            .compare_exchange(
                next,
                now.saturating_add(60_000),
                Ordering::Relaxed,
                Ordering::Relaxed,
            )
            .is_err()
    {
        return;
    }
    let [critical, elevated, low, failed] = counts();
    if critical + elevated + low + failed == 0 {
        return;
    }
    tracing::info!(
        critical,
        elevated,
        low,
        failed,
        "residency priorities applied since the start (VICTORY_RESIDENCY_TIERS=0: HIGH only, as before)"
    );
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use windows::Win32::Graphics::Direct3D12::{
        D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS, D3D12_HEAP_FLAG_NONE,
        D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_UPLOAD,
        D3D12_RESIDENCY_PRIORITY_HIGH, D3D12_RESIDENCY_PRIORITY_LOW,
        D3D12_RESIDENCY_PRIORITY_MAXIMUM, D3D12_RESIDENCY_PRIORITY_MINIMUM,
        D3D12_RESIDENCY_PRIORITY_NORMAL, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_BUFFER,
        D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON,
        D3D12_RESOURCE_STATE_GENERIC_READ, D3D12_TEXTURE_LAYOUT_ROW_MAJOR, ID3D12Heap,
        ID3D12Resource,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

    use super::{Priority, counts, flag_on, for_texture_flags, set_heap, set_resource};

    #[test]
    fn env_flag_defaults_on_and_respects_disable_values() {
        assert!(flag_on(None));
        assert!(flag_on(Some(OsStr::new(""))));
        assert!(flag_on(Some(OsStr::new("1"))));
        assert!(flag_on(Some(OsStr::new("on"))));
        assert!(flag_on(Some(OsStr::new("true"))));
        for off in [
            "0", "off", "OFF", "false", "FALSE", "no", "NO", " 0 ", "off\r\n", "\tfalse ",
        ] {
            assert!(
                !flag_on(Some(OsStr::new(off))),
                "{off:?} should disable residency priorities"
            );
        }
    }

    #[test]
    fn priority_ordering_stays_within_d3d12_guaranteed_range() {
        let min = D3D12_RESIDENCY_PRIORITY_MINIMUM.0 as u32;
        let low = Priority::Low.raw().0 as u32;
        let normal = D3D12_RESIDENCY_PRIORITY_NORMAL.0 as u32;
        let elevated = Priority::Elevated.raw().0 as u32;
        let critical = Priority::Critical.raw().0 as u32;
        let max = D3D12_RESIDENCY_PRIORITY_MAXIMUM.0 as u32;

        assert_eq!(low, D3D12_RESIDENCY_PRIORITY_LOW.0 as u32);
        assert_eq!(critical, D3D12_RESIDENCY_PRIORITY_HIGH.0 as u32);
        assert!(min < low);
        assert!(low < normal);
        assert!(normal < elevated);
        assert!(elevated < critical);
        assert!(critical < max);
    }

    #[test]
    fn texture_flags_classify_targets_uavs_and_read_only_textures() {
        // Plain read-only / streamed texture -> untouched WDDM NORMAL.
        assert_eq!(for_texture_flags(0), None);
        // Deny-shader-resource (0x8) without RT/DS/UAV -> untouched NORMAL.
        assert_eq!(for_texture_flags(0x8), None);
        // Render target, depth-stencil, or combined with UAV -> Critical.
        assert_eq!(for_texture_flags(0x1), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x2), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x1 | 0x4), Some(Priority::Critical));
        assert_eq!(for_texture_flags(0x2 | 0x4), Some(Priority::Critical));
        // Compute UAV-only texture -> Elevated.
        assert_eq!(for_texture_flags(0x4), Some(Priority::Elevated));
    }

    #[test]
    fn heap_properties_classify_card_cpu_visible_and_staging_memory() {
        use super::for_heap_properties;
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE, D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE, D3D12_HEAP_TYPE_CUSTOM,
            D3D12_HEAP_TYPE_GPU_UPLOAD, D3D12_HEAP_TYPE_READBACK, D3D12_MEMORY_POOL_L0,
            D3D12_MEMORY_POOL_L1,
        };
        let props = |ty, cpu, pool| D3D12_HEAP_PROPERTIES {
            Type: ty,
            CPUPageProperty: cpu,
            MemoryPoolPreference: pool,
            ..Default::default()
        };
        // Card-local DEFAULT heaps (the pooled card buffers).
        assert_eq!(
            for_heap_properties(&props(
                D3D12_HEAP_TYPE_DEFAULT,
                D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
                D3D12_MEMORY_POOL_L0
            )),
            Priority::Critical
        );
        // CPU-visible VRAM: GPU upload heaps and the NVAPI CVV shape.
        assert_eq!(
            for_heap_properties(&props(
                D3D12_HEAP_TYPE_GPU_UPLOAD,
                D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
                D3D12_MEMORY_POOL_L0
            )),
            Priority::Elevated
        );
        assert_eq!(
            for_heap_properties(&props(
                D3D12_HEAP_TYPE_CUSTOM,
                D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
                D3D12_MEMORY_POOL_L0
            )),
            Priority::Elevated
        );
        // System-memory upload, read-back and write-back shared staging.
        assert_eq!(
            for_heap_properties(&props(
                D3D12_HEAP_TYPE_UPLOAD,
                D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
                D3D12_MEMORY_POOL_L0
            )),
            Priority::Low
        );
        assert_eq!(
            for_heap_properties(&props(
                D3D12_HEAP_TYPE_READBACK,
                D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                D3D12_MEMORY_POOL_L0
            )),
            Priority::Low
        );
        assert_eq!(
            for_heap_properties(&props(
                D3D12_HEAP_TYPE_CUSTOM,
                D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                D3D12_MEMORY_POOL_L0
            )),
            Priority::Low
        );
        // A CUSTOM heap in the card's own pool, nothing CPU-mapped.
        assert_eq!(
            for_heap_properties(&props(
                D3D12_HEAP_TYPE_CUSTOM,
                D3D12_CPU_PAGE_PROPERTY_NOT_AVAILABLE,
                D3D12_MEMORY_POOL_L1
            )),
            Priority::Critical
        );
    }

    #[test]
    fn set_residency_priority_succeeds_for_all_tiers_on_hardware() {
        let Some(host) = crate::host::host() else {
            return; // no host GPU here
        };
        let device = &host.device;
        // The tiers must be active for the counts to move (the master gate
        // needs its system-RAM minimum; the test says so when it does not).
        if !super::enabled() {
            eprintln!(
                "residency tiers not enabled here (VICTORY_RESIDENCY_PRIORITY / RAM gate / VICTORY_RESIDENCY_TIERS)"
            );
            return;
        }

        let before = counts();

        // 1. Committed DEFAULT UAV buffer -> Elevated.
        let default_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_DEFAULT,
            ..Default::default()
        };
        let uav_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 65536,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let mut uav_buf: Option<ID3D12Resource> = None;
        // SAFETY: plain committed buffer creation.
        unsafe {
            device.CreateCommittedResource(
                &default_heap,
                D3D12_HEAP_FLAG_NONE,
                &uav_desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut uav_buf,
            )
        }
        .expect("CreateCommittedResource (default) failed");
        set_resource(device, uav_buf.as_ref().unwrap(), Priority::Elevated);

        // 2. Committed UPLOAD buffer -> Low.
        let upload_heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let upload_desc = D3D12_RESOURCE_DESC {
            Flags: Default::default(),
            ..uav_desc
        };
        let mut upload_buf: Option<ID3D12Resource> = None;
        // SAFETY: plain committed upload buffer creation.
        unsafe {
            device.CreateCommittedResource(
                &upload_heap,
                D3D12_HEAP_FLAG_NONE,
                &upload_desc,
                D3D12_RESOURCE_STATE_GENERIC_READ,
                None,
                &mut upload_buf,
            )
        }
        .expect("CreateCommittedResource (upload) failed");
        set_resource(device, upload_buf.as_ref().unwrap(), Priority::Low);

        // 3. Card ID3D12Heap -> Critical.
        let heap_desc = D3D12_HEAP_DESC {
            SizeInBytes: 65536,
            Properties: default_heap,
            Alignment: 0,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
        };
        let mut card_heap: Option<ID3D12Heap> = None;
        // SAFETY: plain heap creation.
        unsafe { device.CreateHeap(&heap_desc, &mut card_heap) }.expect("CreateHeap failed");
        set_heap(device, card_heap.as_ref().unwrap(), Priority::Critical);

        let after = counts();
        // (At least one each, not exactly one: other GPU tests running in
        // parallel tag resources through `keep_on_card` meanwhile. Run with
        // `--test-threads=1` for the exact counts.)
        assert!(
            after[0] > before[0],
            "Critical heap priority should succeed"
        );
        assert!(
            after[1] > before[1],
            "Elevated resource priority should succeed"
        );
        assert!(after[2] > before[2], "Low resource priority should succeed");
        assert_eq!(
            after[3] - before[3],
            0,
            "no SetResidencyPriority errors expected"
        );
    }
}
