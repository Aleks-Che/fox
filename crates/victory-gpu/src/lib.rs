//! D3D12.X on host D3D12.
//!
//! D3D12.X records commands from code inlined into the title, which writes
//! packets into the command list while its put pointer is below a limit and
//! calls the list's method otherwise. Our lists keep the limits at zero, so
//! every command arrives here as a call, to be run on host D3D12. The
//! title's GPU addresses are CPU addresses (console memory is unified).
//!
//! [`device`] is the device object titles create, [`dxgi`] its adapter side,
//! [`resource`] heaps and resources, [`fence`] fences, [`queue`] command
//! queues, [`list`] command allocators and lists, [`descriptor`]
//! descriptor heaps, [`root`] root signatures, [`query`] query heaps,
//! [`signature`] command signatures, [`pipeline`] pipeline states,
//! [`frame`] frame pacing, [`object`] what all console graphics objects
//! share, [`console`] which console model the title sees. Planned:
//! `present` (swap chain).

#[cfg(all(windows, feature = "aftermath"))]
mod aftermath;
#[cfg(windows)]
mod ahead;
#[cfg(windows)]
mod ambient;
#[cfg(windows)]
pub mod bvh;
#[cfg(windows)]
mod byteviews;
#[cfg(all(windows, feature = "diagnostics"))]
mod capture;
#[cfg(windows)]
mod cardmeter;
#[cfg(windows)]
mod compose;
pub mod console;
#[cfg(windows)]
mod copystat;
#[cfg(all(windows, feature = "diagnostics"))]
mod faultbook;
#[cfg(windows)]
mod cores;
pub mod descriptor;
pub mod device;
#[cfg(windows)]
mod draw;
#[cfg(windows)]
mod drivercache;
#[cfg(windows)]
pub mod dxr;
pub mod dxgi;
#[cfg(windows)]
mod external;
pub mod fence;
pub(crate) mod fetchmem;
pub mod frame;
#[cfg(all(windows, feature = "diagnostics"))]
mod book;
#[cfg(windows)]
pub(crate) mod gpudetile;
#[cfg(windows)]
mod heap;
pub mod hdr;
#[cfg(windows)]
mod host;
pub mod hud_layout;
#[cfg(windows)]
mod indirect;
#[cfg(windows)]
mod inplace;
#[cfg(windows)]
mod pairmiss;
#[cfg(windows)]
#[cfg(windows)]
mod port;
#[cfg(windows)]
mod port_cbv;
#[cfg(windows)]
mod port_journal;
#[cfg(windows)]
mod port_rt;
mod land;
pub mod list;
#[cfg(all(windows, feature = "diagnostics"))]
mod loopreport;
pub mod object;
pub mod pipeline;
#[cfg(windows)]
mod picked;
#[cfg(windows)]
mod placedrt;
#[cfg(windows)]
mod pool;
#[cfg(windows)]
pub(crate) mod pooled;
#[cfg(all(windows, feature = "diagnostics"))]
mod popwatch;
#[cfg(windows)]
mod primitive;
pub mod query;
pub mod queue;
#[cfg(all(windows, feature = "diagnostics"))]
pub mod replay;
#[cfg(windows)]
mod residency;
#[cfg(windows)]
mod residency_priority;
mod rootsig;
pub mod resource;
pub mod root;
#[cfg(windows)]
pub mod overlay;
#[cfg(windows)]
pub mod rr;
#[cfg(windows)]
mod rt;
#[cfg(windows)]
mod safecopy;
#[cfg(windows)]
mod sampler;
#[cfg(windows)]
mod sessionwatch;
#[cfg(windows)]
pub mod shader_cache;
#[cfg(windows)]
pub(crate) mod shader_sources;
#[cfg(windows)]
pub(crate) mod shaders;
#[cfg(windows)]
mod memory;
#[cfg(windows)]
pub mod mip_bias;
#[cfg(windows)]
mod nvapi;
#[cfg(windows)]
mod refill;
#[cfg(windows)]
pub mod reflex;
#[cfg(windows)]
mod shadow;
#[cfg(windows)]
pub mod sharpen;
#[cfg(windows)]
pub mod stall;
#[cfg(windows)]
pub mod streamline;
#[cfg(windows)]
pub(crate) mod tilepool;
#[cfg(windows)]
mod tiles;
pub mod signature;
mod switch;
#[cfg(all(windows, feature = "diagnostics"))]
mod ab;
#[cfg(windows)]
pub mod tdr;
#[cfg(windows)]
mod texture;
pub mod timeline;
#[cfg(windows)]
pub mod titlewrite;
#[cfg(windows)]
mod upload;
#[cfg(windows)]
mod watch;
#[cfg(windows)]
mod texback;

#[cfg(windows)]
pub use host::{
    PerMonitorDpiAwareness, closes_game_window, log_defrag_counters, on_failure, on_window_gone,
    set_vsync, vsync_requested,
};

/// Reserves contiguous upload staging address space early at startup before the
/// title fragments virtual memory.
pub fn reserve_upload_space() {
    #[cfg(windows)]
    {
        upload::reserve_early();
    }
}

/// Records title-side virtual memory protection changes (`VirtualProtect` /
/// `VirtualAlloc`) for GPU shadow tracking.
pub fn title_memory_protection(at: usize, len: usize, protect: u32) {
    #[cfg(windows)]
    {
        shadow::note_memory_protection(at, len, protect);
    }
    #[cfg(not(windows))]
    {
        let _ = (at, len, protect);
    }
}

/// Notes streamed writes to title memory (e.g. DirectStorage / file reads) so
/// watch/shadow views stay coherent.
pub fn stream_memory_written(at: usize, len: usize, all_views: bool) {
    #[cfg(windows)]
    {
        watch::stream_written(at, len, all_views);
    }
    #[cfg(not(windows))]
    {
        let _ = (at, len, all_views);
    }
}

/// Build fingerprint of the shader translator and its dependencies.
pub fn translator_stamp() -> String {
    #[cfg(windows)]
    {
        shader_cache::translator_stamp()
    }
    #[cfg(not(windows))]
    {
        String::new()
    }
}

/// Whether `switch` is on now, if it is one of those `VICTORY_AB` turns on and
/// off while the title runs (`ab`).
#[cfg(all(windows, feature = "diagnostics"))]
pub fn switched(switch: &str) -> Option<bool> {
    ab::pick(switch)
}

/// What the frame is at (`copystat::phase`), for the sampling profiler.
#[cfg(all(windows, feature = "diagnostics"))]
pub fn frame_phase() -> u32 {
    copystat::phase()
}

/// Frames the title has begun (its frame waits that ended), for logs.
pub fn frames_begun() -> u64 {
    frame::current()
}
#[cfg(windows)]
pub use inplace::{title_memory_freeing, title_memory_section, title_memory_section_gone, title_memory_view};
#[cfg(windows)]
pub use shadow::{title_memory_gpu_readonly, title_memory_gpu_writable, title_memory_write_combined};
#[cfg(windows)]
pub use watch::{
    SoftViews, kernel_writing, soft_view_guards, title_memory_allocated, title_memory_freed,
    title_memory_made_real, title_memory_reading, title_memory_remapped, title_memory_remapping,
    title_memory_splitting, title_memory_unmapping, title_memory_written,
    title_placeholder_reserved, use_lazy_views, use_soft_views, writing as kernel_will_write,
};

#[cfg(test)]
mod lockfile {
    include!("../lockfile.rs");
}
