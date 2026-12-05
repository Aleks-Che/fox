//! Host work that a host library records into a title's command list in
//! place of a console one (DLSS in place of the title's FidelityFX
//! upscaling, `crate::streamline`): the title textures' host copies in the
//! states the library is told, prepared as a compute shader's inputs would
//! be, and what was written.
//!
//! Ported from DexNom's fork (DexNom/VIctory, `crates/victory-gpu/src/external.rs`,
//! GPL-3.0-or-later); the work runs where the title's list is translated
//! (`crate::list::external`, also with `VICTORY_THIN=1`).

use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12GraphicsCommandList, ID3D12Resource};

use crate::host::HostList;
use crate::object::This;

/// A title texture's host copy, moved to the host resource `state` in
/// `list`, and the state it is in: `state` without the bits the host copy
/// cannot take (see `host::legal_state`). What the list records next finds
/// it there and must leave it there. The list holds the texture until it is
/// reset. `None` for a buffer.
pub(crate) fn host_texture(list: &HostList, resource: This, state: u32) -> Option<(ID3D12Resource, u32)> {
    let texture = crate::resource::host_resource(resource)?.clone();
    crate::list::ensure_state(list, resource, state);
    let state = crate::host::legal_state(&texture, state);
    Some((texture, state))
}

/// Prepares a title-authored input with the alias, upload and depth twin
/// rules a compute shader's resource view has in the renderer.
pub(crate) fn prepare_input(list: &HostList, resource: This) -> Option<()> {
    let texture = crate::resource::host_resource(resource)?;
    let aliased = crate::resource::alias_of(resource)
        .is_some_and(|source| crate::texture::alias(list, resource, source.get()));
    if !aliased && crate::texture::title_written(texture) {
        crate::texture::upload_from(list, resource, 0);
    }
    list.twin_use(resource, false, false);
    Some(())
}

/// The library wrote `resource` on the host: its contents are there, not in
/// title memory.
pub(crate) fn output_written(resource: This) {
    crate::texture::host_written(resource);
}

/// Sends what the title submitted (the line of submissions first) and
/// settles it, before a library lets go of resources the GPU may still use.
pub(crate) fn finish_submitted() {
    crate::queue::before_sync();
    crate::host::settle_for_fence();
}

/// The host D3D12 device; `None` without a host GPU. (For a host library that makes its own
/// objects.)
pub fn host_device() -> Option<ID3D12Device> {
    crate::host::host().map(|h| h.device.clone())
}

/// The host list at a place of a title list, for a host library to record into
/// ([`record_at`]).
pub struct Recording<'a>(&'a HostList);

impl Recording<'_> {
    /// [`host_texture`] on this list.
    pub fn texture(&self, resource: This, state: u32) -> Option<(ID3D12Resource, u32)> {
        host_texture(self.0, resource, state)
    }

    /// [`prepare_input`] on this list.
    pub fn prepare_input(&self, resource: This) -> Option<()> {
        prepare_input(self.0, resource)
    }

    /// The host command list to record into.
    pub fn commands(&self) -> &ID3D12GraphicsCommandList {
        &self.0.list
    }
}

/// Runs `work` at this place of title list `list` (now, or when the list's calls are translated),
/// as DLSS's upscaling runs; `work` says whether it recorded. False if the list records nowhere.
pub fn record_at(list: This, work: Box<dyn FnOnce(&Recording<'_>) -> bool + Send>) -> bool {
    crate::list::external(list, Box::new(move |host| work(&Recording(host))))
}

/// The host device as a raw COM pointer, for a library that takes one (the device lives as long
/// as the process); `None` without a host GPU.
pub fn host_device_raw() -> Option<*mut std::ffi::c_void> {
    use windows::core::Interface;
    crate::host::host().map(|h| h.device.as_raw())
}

impl Recording<'_> {
    /// [`Recording::texture`] as a raw COM pointer with its width and height; the list holds the
    /// texture until it has run.
    pub fn texture_raw(&self, resource: This, state: u32) -> Option<(*mut std::ffi::c_void, u64, u32, u32)> {
        use windows::core::Interface;
        let (texture, legal) = self.texture(resource, state)?;
        // SAFETY: a live texture.
        let desc = unsafe { texture.GetDesc() };
        Some((texture.as_raw(), desc.Width, desc.Height, legal))
    }

    /// [`Recording::commands`] as a raw COM pointer.
    pub fn commands_raw(&self) -> *mut std::ffi::c_void {
        use windows::core::Interface;
        self.0.list.as_raw()
    }
}

/// [`output_written`], for a host library.
pub fn written(resource: This) {
    output_written(resource);
}

/// [`finish_submitted`], for a host library.
pub fn settle() {
    finish_submitted();
}
