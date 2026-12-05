//! The title's buffer copies, done on the card at their place in the list
//! (`VICTORY_COPIES_IN_PLACE`, on by default; `0`: all at submission, on the
//! CPU, as before).
//!
//! A buffer copy was done in title memory when its list was submitted, before
//! any draw of the submission ran, and the host copies refreshed after it.
//! That is another order than the list's: draws ahead of the copy read what
//! it put; of two copies to the same bytes with a draw behind each, both
//! draws read the second; a source that a dispatch of the same submission
//! writes first was read as it was before it; and a destination the
//! submissions in the air still read changed under them (where its host copy
//! has one side only, `crate::shadow::card_all`).
//!
//! Now the list copies, in the destination's host copy: out of the source's
//! host copy where shaders write that one, else out of upload memory of the
//! list that takes the source's bytes when the list is submitted (a source
//! shaders never wrote is the title's CPU's, or a copy's put there earlier in
//! the submission). What is written there is a shader's write from then on:
//! the bytes are declared, and what the card made of them is put into title
//! memory before the title is told of the submission.
//!
//! Title memory takes the copy at submission as well, as it did: fills of
//! upload memory, textures and host copies that lie over the same bytes read
//! it there. The reference of the destination's host copy takes the same
//! bytes ([`Shadow::placed_copy`]), so what the landing finds is what the card
//! made of them afterwards (a counter copied to zero and counted up; a source
//! that a shader wrote in between), and nothing is sent up over it. Where
//! flights in the air may write the source or the destination this is left to
//! the landing: what they wrote is not in title memory yet, and what they
//! will put there must not stand over this copy's bytes. If a step of the
//! submission reads the destination on the CPU, it waits for them instead
//! ([`Placed::waits`]).
//!
//! Copies to memory that has no host copy yet are done as before: nothing on
//! the card has read or written it. So are those of more than 8 MiB out of
//! memory shaders do not write (streaming).

use super::*;
use crate::shadow::Shadow;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COPIES_IN_PLACE").is_none_or(|v| v != "0"))
}

/// Buffers promoted by a copy decay at an ExecuteCommandLists boundary,
/// not between lists in one call. Keep a list with copies at such a
/// boundary on both sides: earlier shader reads must decay before a copy,
/// and copy destinations must decay before later shader reads.
pub(super) fn submission_parts(parts: &[usize], copies: impl IntoIterator<Item = bool>) -> Vec<usize> {
    let copies: Vec<_> = copies.into_iter().collect();
    let mut cuts = parts.to_vec();
    for (n, copied) in copies.iter().enumerate() {
        if *copied {
            cuts.extend([n, n + 1]);
        }
    }
    cuts.retain(|&n| n > 0 && n < copies.len());
    cuts.sort_unstable();
    cuts.dedup();
    cuts
}

/// The most bytes copied out of memory shaders do not write.
const MOST: usize = 8 << 20;

/// Since the last frame-rate line: copies at their place, their bytes, those
/// out of a host copy, and texture copies out of one.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// Sub-mode bitflags for `VICTORY_NARROW_BARRIERS` (off by default).
///
/// Accepts `1`/`all`/`on`/`true` to enable all paths, `0`/`off`/`false`/`none`
/// (or empty/unset) to disable, or a comma-separated combination of
/// `place`, `groups`, `legacy`, and `sync` to isolate individual paths.
const NARROW_PLACE: u8 = 1 << 0;
const NARROW_GROUPS: u8 = 1 << 1;
const NARROW_LEGACY: u8 = 1 << 2;
const NARROW_SYNC: u8 = 1 << 3;
const NARROW_ALL: u8 = NARROW_PLACE | NARROW_GROUPS | NARROW_LEGACY | NARROW_SYNC;

fn parse_narrow_barriers(raw: Option<&str>) -> u8 {
    let Some(raw) = raw else {
        return 0;
    };
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("0")
        || trimmed.eq_ignore_ascii_case("off")
        || trimmed.eq_ignore_ascii_case("false")
        || trimmed.eq_ignore_ascii_case("none")
    {
        return 0;
    }
    if trimmed == "1"
        || trimmed.eq_ignore_ascii_case("all")
        || trimmed.eq_ignore_ascii_case("on")
        || trimmed.eq_ignore_ascii_case("true")
    {
        return NARROW_ALL;
    }
    let mut mask = 0u8;
    for token in trimmed.split([',', '+']) {
        match token.trim().to_ascii_lowercase().as_str() {
            "place" => mask |= NARROW_PLACE,
            "groups" => mask |= NARROW_GROUPS,
            "legacy" => mask |= NARROW_LEGACY,
            "sync" => mask |= NARROW_SYNC,
            "all" | "1" => mask |= NARROW_ALL,
            _ => {}
        }
    }
    mask
}

/// Active sub-mode bitmask for `VICTORY_NARROW_BARRIERS`.
pub(crate) fn narrow_mask() -> u8 {
    static MASK: OnceLock<u8> = OnceLock::new();
    *MASK.get_or_init(|| {
        let raw = std::env::var("VICTORY_NARROW_BARRIERS").ok();
        parse_narrow_barriers(raw.as_deref())
    })
}

/// Whether placed-copy barriers in `place.rs` are narrowed (`place` sub-mode).
pub(crate) fn narrow_place() -> bool {
    narrow_mask() & NARROW_PLACE != 0
}

/// Whether enhanced `Barrier()` groups in `list.rs`/`list/thin.rs` are narrowed (`groups` sub-mode).
pub(crate) fn narrow_groups() -> bool {
    narrow_mask() & NARROW_GROUPS != 0
}

/// Whether legacy buffer `ResourceBarrier` calls in `list.rs` are narrowed (`legacy` sub-mode).
pub(crate) fn narrow_legacy() -> bool {
    narrow_mask() & NARROW_LEGACY != 0
}

/// Whether console pipeline `sync()` calls in `list.rs` are narrowed (`sync` sub-mode).
pub(crate) fn narrow_sync() -> bool {
    narrow_mask() & NARROW_SYNC != 0
}

/// Whether indirect argument clamp barriers (`indirect.rs`, `indirect/batch.rs`,
/// `card_budget`) use Enhanced `D3D12_BUFFER_BARRIER`s instead of legacy UAV/transition
/// barriers (`VICTORY_NARROW_INDIRECT=0` disables; on whenever `narrow_groups()` and
/// host Enhanced Barriers are both active).
pub(crate) fn enhanced_batch_barriers() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        narrow_groups()
            && std::env::var_os("VICTORY_NARROW_INDIRECT").is_none_or(|v| v != "0")
            && host().is_some_and(enhanced_barriers)
    })
}

/// Since the last frame-rate line (when `VICTORY_NARROW_BARRIERS` is enabled):
/// `[0]` place buffer barriers narrowed,
/// `[1..4]` enhanced barrier groups (skipped, narrowed, global fallback),
/// `[4..7]` legacy buffer barriers (skipped, narrowed, global fallback),
/// `[7..9]` pipeline syncs (skipped, global).
pub(crate) static NARROW_STATS: [std::sync::atomic::AtomicU64; 9] = [const { std::sync::atomic::AtomicU64::new(0) }; 9];

/// Detailed per-kind breakdown of narrowed enhanced barriers (`replay_narrow_barrier_groups`):
/// `[0]` tex_trans (legacy per-texture transition), `[1]` tex_prelude (deferred/no-op),
/// `[2]` tex_uav (per-texture UAV), `[3]` buf_uav (`UAV->UAV`), `[4]` buf_war (`NO_ACCESS`),
/// `[5]` buf_common (`COMMON`), `[6]` global_war (`NO_ACCESS`), `[7]` global_common (`COMMON`).
pub(crate) static NARROW_DETAIL: [std::sync::atomic::AtomicU64; 8] = [const { std::sync::atomic::AtomicU64::new(0) }; 8];

pub(super) fn log_narrow(frames: f64) {
    let mask = narrow_mask();
    if mask == 0 {
        return;
    }
    let s: Vec<f64> = NARROW_STATS.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    let d: Vec<f64> = NARROW_DETAIL.iter().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames).collect();
    tracing::info!(
        "narrow barriers per frame (VICTORY_NARROW_BARRIERS mask={mask:#x}): place {:.1} narrowed; groups {:.1} skipped, {:.1} narrowed, {:.1} global \
         [tex_tr={:.1} tex_pre={:.1} tex_uav={:.1} buf_uav={:.1} buf_war={:.1} buf_com={:.1} glb_war={:.1} glb_com={:.1}]; \
         legacy_buf {:.1} skipped, {:.1} narrowed, {:.1} global; sync {:.1} skipped, {:.1} global",
        s[0],
        s[1],
        s[2],
        s[3],
        d[0],
        d[1],
        d[2],
        d[3],
        d[4],
        d[5],
        d[6],
        d[7],
        s[4],
        s[5],
        s[6],
        s[7],
        s[8],
    );
}

/// Whether the host D3D12 device supports Enhanced Barriers (`Options12`).
pub(crate) fn enhanced_barriers(host: &Host) -> bool {
    static ENHANCED: OnceLock<bool> = OnceLock::new();
    *ENHANCED.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        let known = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        known.is_ok() && o.EnhancedBarriersSupported.as_bool()
    })
}

/// Emits enhanced buffer barriers scoped only to `barriers`.
///
/// # Safety
/// `list` is open; every resource inside `barriers` is live for the list's run.
unsafe fn buffer_barriers(list: &ID3D12GraphicsCommandList, barriers: &[D3D12_BUFFER_BARRIER]) -> bool {
    let Ok(list7) = list.cast::<ID3D12GraphicsCommandList7>() else {
        return false;
    };
    let group = [D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_BUFFER,
        NumBarriers: barriers.len() as u32,
        Anonymous: D3D12_BARRIER_GROUP_0 {
            pBufferBarriers: barriers.as_ptr(),
        },
    }];
    // SAFETY: caller guarantees open list and live buffer resources.
    unsafe { list7.Barrier(&group) };
    NARROW_STATS[0].fetch_add(barriers.len() as u64, Ordering::Relaxed);
    true
}

fn buf_barrier(
    resource: &ID3D12Resource,
    sync_before: D3D12_BARRIER_SYNC,
    sync_after: D3D12_BARRIER_SYNC,
    access_before: D3D12_BARRIER_ACCESS,
    access_after: D3D12_BARRIER_ACCESS,
) -> D3D12_BUFFER_BARRIER {
    D3D12_BUFFER_BARRIER {
        SyncBefore: sync_before,
        SyncAfter: sync_after,
        AccessBefore: access_before,
        AccessAfter: access_after,
        pResource: std::mem::ManuallyDrop::new(Some(resource.clone())),
        Offset: 0,
        Size: u64::MAX,
    }
}

/// Releases the cloned COM pointers held inside `ManuallyDrop` entries of `barriers`.
fn drop_buf_barriers(barriers: &mut [D3D12_BUFFER_BARRIER]) {
    for b in barriers {
        // SAFETY: each entry was created with `ManuallyDrop::new(Some(resource.clone()))` once.
        unsafe { std::mem::ManuallyDrop::drop(&mut b.pResource) };
    }
}

/// What the CPU does at submission for a copy at its place in a list.
pub(super) struct Placed {
    pub(super) dst: usize,
    pub(super) src: usize,
    pub(super) len: usize,
    /// The destination's host copy.
    pub(super) shadow: std::sync::Arc<Shadow>,
    /// Upload memory the list copies from, to be given the source's bytes.
    from: Option<usize>,
}

impl Placed {
    #[cfg(test)]
    pub(super) fn for_test(dst: usize, src: usize, len: usize, shadow: std::sync::Arc<Shadow>, from: Option<usize>) -> Self {
        Self { dst, src, len, shadow, from }
    }

    /// Whether the card copies the bytes the CPU takes out of the source at
    /// submission (out of the list's upload memory), not a host copy that
    /// shaders write.
    pub(super) fn from_upload(&self) -> bool {
        self.from.is_some()
    }

    /// Whether flights that write `written` are waited for.
    pub(super) fn waits(&self, written: &[(usize, usize)]) -> Waits {
        let source = touches(written, self.src, self.src + self.len);
        if source && self.from.is_some() {
            return Waits::Yes;
        }
        match source || touches(written, self.dst, self.dst + self.len) {
            true => Waits::ForReaders,
            false => Waits::No,
        }
    }

    /// At submission, in the order of the steps: the list's upload memory
    /// takes the source's bytes and, if `free` (no flight in the air may write
    /// source or destination), title memory at the destination does. Gives
    /// the bytes if it took them.
    pub(super) fn prepare(&self, free: bool) -> Option<Vec<u8>> {
        if !free && self.from.is_none() {
            return None;
        }
        let mut bytes = vec![0u8; self.len];
        // (What is not there reads as zeros, as any copy's source.)
        copy_mapped(bytes.as_mut_ptr(), self.src as *const u8, self.len, false);
        if let Some(to) = self.from {
            // SAFETY: the list's own upload memory of that many bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to as *mut u8, self.len) };
        }
        if !free {
            return None;
        }
        copy_mapped(self.dst as *mut u8, bytes.as_ptr(), self.len, true);
        crate::watch::wrote(self.dst, self.len);
        // Title memory that is not all there was left alone.
        let mut there = vec![0u8; self.len];
        (read_into(self.dst as *const u8, &mut there) && there == bytes).then_some(bytes)
    }
}

/// Whether a copy waits for flights before its submission is prepared: not;
/// yes, as it takes a source on the CPU that they may write; or only if
/// another step of the submission reads its destination on the CPU.
pub(super) enum Waits {
    No,
    ForReaders,
    Yes,
}

/// Whether a step of `runs` reads one of `ranges` on the CPU.
pub(super) fn read_by(runs: &[&HostList], mut ranges: Vec<(usize, usize)>) -> bool {
    join_ranges(&mut ranges, []);
    runs.iter().any(|list| {
        list.deferred().copies.iter().any(|step| match step {
            &Step::Copy(_, src, len) | &Step::Fill(_, src, len, _) => touches(&ranges, src, src + len),
            Step::Texture(staging) => {
                let (at, len) = staging.memory();
                touches(&ranges, at, at + len)
            }
            &Step::Plane((at, len), _) => touches(&ranges, at, at.saturating_add(len)),
            Step::Host(_, (from, to)) => touches(&ranges, *from, *to),
            Step::Placed(p) => p.from.is_some() && touches(&ranges, p.src, p.src + p.len),
            _ => false,
        })
    })
}

/// Everything recorded so far is done, and seen, before what follows.
///
/// # Safety
/// An open list.
pub(super) unsafe fn wait_for_all(host: &Host, list: &ID3D12GraphicsCommandList) {
    let enhanced = enhanced_barriers(host);
    // SAFETY: the caller's.
    unsafe {
        if enhanced && let Ok(list) = list.cast::<ID3D12GraphicsCommandList7>() {
            let all = [D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_ALL,
                SyncAfter: D3D12_BARRIER_SYNC_ALL,
                AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            }];
            list.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: all.as_ptr(),
                },
            }]);
            return;
        }
        let alias = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    pResourceAfter: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        list.ResourceBarrier(&[alias, uav]);
    }
}

/// The host copy of `[src, src + len)` if shaders write it: what it holds at
/// a place in a list is not what title memory holds at submission.
fn shaders_own(src: usize, len: usize) -> Option<std::sync::Arc<Shadow>> {
    crate::shadow::peek(src as u64, len as u64).filter(|s| s.written() && !s.in_place())
}

impl HostList {
    /// Copies `len` bytes of title memory at `src` to `dst`, at this place of
    /// the list (see the file). `false` if it is to be done at submission.
    pub(crate) fn place_copy(&self, dst: usize, src: usize, len: usize) -> bool {
        if !on() {
            return false;
        }
        let Some(host) = host() else {
            return false;
        };
        let Some(to) = crate::shadow::peek(dst as u64, len as u64).filter(|s| !s.in_place()) else {
            return false;
        };
        let own = shaders_own(src, len);
        let scratch = match &own {
            Some(_) => None,
            None if len <= MOST => match self.scratch_at(len as u64) {
                Some(scratch) => Some(scratch),
                None => return false,
            },
            None => return false,
        };
        let at = to.offset(dst as u64);
        // What the title's CPU wrote around and under it so far goes first.
        to.refresh(self, dst as u64, len as u64);
        let narrow = narrow_place() && enhanced_barriers(host);
        // SAFETY (both): an open list; live buffers (the list holds the
        // copies and its scratch memory), ranges inside them.
        if narrow {
            let mut pre = Vec::with_capacity(2);
            if let Some(from) = &own {
                if from.buffer.as_raw() == to.buffer.as_raw() {
                    pre.push(buf_barrier(
                        &to.buffer,
                        D3D12_BARRIER_SYNC_ALL,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_COMMON,
                        D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    ));
                } else {
                    pre.push(buf_barrier(
                        &from.buffer,
                        D3D12_BARRIER_SYNC_ALL,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_COMMON,
                        D3D12_BARRIER_ACCESS_COPY_SOURCE,
                    ));
                    pre.push(buf_barrier(
                        &to.buffer,
                        D3D12_BARRIER_SYNC_ALL,
                        D3D12_BARRIER_SYNC_COPY,
                        D3D12_BARRIER_ACCESS_COMMON,
                        D3D12_BARRIER_ACCESS_COPY_DEST,
                    ));
                }
            } else {
                pre.push(buf_barrier(
                    &to.buffer,
                    D3D12_BARRIER_SYNC_ALL,
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_ACCESS_COMMON,
                    D3D12_BARRIER_ACCESS_COPY_DEST,
                ));
            }
            let ok = unsafe { buffer_barriers(&self.list, &pre) };
            drop_buf_barriers(&mut pre);
            if !ok {
                unsafe { wait_for_all(host, &self.list) };
            }
        } else {
            unsafe { wait_for_all(host, &self.list) };
        }
        match (&own, &scratch) {
            (Some(from), _) => {
                from.refresh(self, src as u64, len as u64);
                let offset = from.offset(src as u64);
                if from.buffer.as_raw() == to.buffer.as_raw() {
                    let Some(between) = self.between(host, len as u64) else {
                        return false;
                    };
                    unsafe {
                        self.list.CopyBufferRegion(&between, 0, &from.buffer, offset, len as u64);
                        if narrow {
                            let mut mid = [
                                buf_barrier(
                                    &between,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_ACCESS_COPY_DEST,
                                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                                ),
                                buf_barrier(
                                    &to.buffer,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_SYNC_COPY,
                                    D3D12_BARRIER_ACCESS_COPY_SOURCE,
                                    D3D12_BARRIER_ACCESS_COPY_DEST,
                                ),
                            ];
                            let ok = buffer_barriers(&self.list, &mid);
                            drop_buf_barriers(&mut mid);
                            if !ok {
                                self.list.ResourceBarrier(&[transition(
                                    &between,
                                    D3D12_RESOURCE_STATE_COPY_DEST,
                                    D3D12_RESOURCE_STATE_COPY_SOURCE,
                                )]);
                                wait_for_all(host, &self.list);
                            }
                        } else {
                            self.list.ResourceBarrier(&[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                            wait_for_all(host, &self.list);
                        }
                        self.list.CopyBufferRegion(&to.buffer, at, &between, 0, len as u64);
                    }
                } else {
                    unsafe { self.list.CopyBufferRegion(&to.buffer, at, &from.buffer, offset, len as u64) };
                }
                STATS[2].fetch_add(1, Ordering::Relaxed);
            }
            (None, Some((from, offset, _))) => unsafe {
                self.list.CopyBufferRegion(&to.buffer, at, from, *offset, len as u64);
            },
            (None, None) => return false,
        }
        if narrow {
            let mut post = Vec::with_capacity(2);
            post.push(buf_barrier(
                &to.buffer,
                D3D12_BARRIER_SYNC_COPY,
                D3D12_BARRIER_SYNC_ALL,
                D3D12_BARRIER_ACCESS_COPY_DEST,
                D3D12_BARRIER_ACCESS_COMMON,
            ));
            // Order subsequent writes to `from.buffer` after this copy finishes reading it
            // (pure WAR: execution-only NO_ACCESS when `narrow_war()` is enabled).
            if let Some(from) = &own
                && from.buffer.as_raw() != to.buffer.as_raw()
            {
                let (ab, aa) = if crate::list::narrow_war() {
                    (D3D12_BARRIER_ACCESS_NO_ACCESS, D3D12_BARRIER_ACCESS_NO_ACCESS)
                } else {
                    (D3D12_BARRIER_ACCESS_COPY_SOURCE, D3D12_BARRIER_ACCESS_COMMON)
                };
                post.push(buf_barrier(
                    &from.buffer,
                    D3D12_BARRIER_SYNC_COPY,
                    D3D12_BARRIER_SYNC_ALL,
                    ab,
                    aa,
                ));
            }
            // SAFETY: an open list; live destination (and source) buffers.
            let ok = unsafe { buffer_barriers(&self.list, &post) };
            drop_buf_barriers(&mut post);
            if !ok {
                // SAFETY: an open list.
                unsafe { wait_for_all(host, &self.list) };
            }
        } else {
            // SAFETY: an open list.
            unsafe { wait_for_all(host, &self.list) };
        }
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(len as u64, Ordering::Relaxed);
        to.gpu_writes(self, dst as u64, len as u64);
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Placed(Placed {
            dst,
            src,
            len,
            shadow: to,
            from: scratch.map(|s| s.2 as usize),
        }));
        deferred.placed_ranges.push((dst, dst.saturating_add(len)));
        self.has_placed.store(true, Ordering::Release);
        deferred.title_written();
        self.changed_something();
        self.changed_buffers();
        true
    }

    /// For a copy of `[src, src + len)` into a texture: a buffer (readable by
    /// copies) that holds what shaders wrote there, at this place of the list.
    /// `None` where shaders do not write it.
    pub(crate) fn place_source(&self, src: usize, len: usize) -> Option<ID3D12Resource> {
        if !on() {
            return None;
        }
        let host = host()?;
        let from = shaders_own(src, len)?;
        let between = self.between(host, len as u64)?;
        from.refresh(self, src as u64, len as u64);
        STATS[3].fetch_add(1, Ordering::Relaxed);
        // SAFETY: an open list; live buffers, ranges inside them.
        unsafe {
            wait_for_all(host, &self.list);
            self.list.CopyBufferRegion(&between, 0, &from.buffer, from.offset(src as u64), len as u64);
            self.list.ResourceBarrier(&[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            wait_for_all(host, &self.list);
        }
        Some(between)
    }

    /// A device-local scratch buffer recycled through [`uav_pool`] once this
    /// list's submission completes, avoiding synchronous `CreateCommittedResource`
    /// + `MakeResident` + [`mapped`] waits on overlapping `place_copy` calls.
    fn between(&self, host: &Host, len: u64) -> Option<ID3D12Resource> {
        let alloc = uav_pool::uav_bucket_size(len.max(1));
        let buffer = uav_pool::take_uav(host, alloc)?;
        name(&buffer, || "bytes between copies".into());
        self.deferred().retired_uavs.push((buffer.clone(), alloc));
        Some(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_lists_keep_existing_submission_boundaries() {
        assert_eq!(submission_parts(&[2], [false; 4]), [2]);
        assert_eq!(submission_parts(&[2], [true, false, true, false]), [1, 2, 3]);
        assert_eq!(submission_parts(&[], [false, true, false, false]), [1, 2]);
        assert!(submission_parts(&[], [true]).is_empty());
    }

    #[test]
    fn narrow_barriers_submode_parsing() {
        assert_eq!(parse_narrow_barriers(None), 0);
        assert_eq!(parse_narrow_barriers(Some("")), 0);
        assert_eq!(parse_narrow_barriers(Some("0")), 0);
        assert_eq!(parse_narrow_barriers(Some("off")), 0);
        assert_eq!(parse_narrow_barriers(Some("none")), 0);
        assert_eq!(parse_narrow_barriers(Some("1")), NARROW_ALL);
        assert_eq!(parse_narrow_barriers(Some("all")), NARROW_ALL);
        assert_eq!(parse_narrow_barriers(Some("place")), NARROW_PLACE);
        assert_eq!(parse_narrow_barriers(Some("groups")), NARROW_GROUPS);
        assert_eq!(parse_narrow_barriers(Some("legacy")), NARROW_LEGACY);
        assert_eq!(parse_narrow_barriers(Some("sync")), NARROW_SYNC);
        assert_eq!(parse_narrow_barriers(Some("place, sync")), NARROW_PLACE | NARROW_SYNC);
        assert_eq!(parse_narrow_barriers(Some("GROUPS+legacy")), NARROW_GROUPS | NARROW_LEGACY);
    }

    /// What copies with two sides cost to make (ignored: a measurement for
    /// `VICTORY_CARD_ALL`): buffers of 64 KiB on the card and in the PC's
    /// memory.
    #[test]
    #[ignore]
    fn small_buffers_cost() {
        let Some(host) = super::host() else {
            return;
        };
        const N: usize = 1000;
        let used = || host.video_memory_fresh().map_or(0, |m| m[1] >> 20);
        let before = used();
        let t = std::time::Instant::now();
        let card: Vec<_> = (0..N).map(|_| host.uav_buffer(1 << 16)).collect();
        let card_us = t.elapsed().as_micros() as f64 / N as f64;
        let after = used();
        let t = std::time::Instant::now();
        let pc: Vec<_> = (0..N).map(|_| host.shared_buffer(1 << 16)).collect();
        let pc_us = t.elapsed().as_micros() as f64 / N as f64;
        println!(
            "{N} buffers of 64 KiB: on the card {card_us:.0} us each, {} MB of its memory; in the PC's memory {pc_us:.0} us each",
            after.saturating_sub(before)
        );
        drop((card, pc));
    }
}
