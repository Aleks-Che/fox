//! Pooled device-local scratch UAV buffers (`UAV_SPARE`) for [`HostList`].
//!
//! Creating a committed `D3D12_HEAP_TYPE_DEFAULT` UAV buffer incurs a synchronous
//! `CreateCommittedResource`, `MakeResident`, and [`mapped`] copy-queue fence wait.
//! `HostList` recycles its `card_budget`, `indirect_args`, `batch_args`, and
//! `card_scratch` buffers through [`UAV_SPARE`], keyed by exact `Width` in
//! power-of-two multiples of 64 KiB.
//!
//! Only buffers guaranteed to be in `D3D12_RESOURCE_STATE_COMMON` and past
//! every in-flight GPU submission ([`retire_uavs`] -> [`drain_retired_uavs`])
//! enter [`UAV_SPARE`], and only scratch consumers that overwrite their ranges
//! before reading take from it (`Host::uav_buffer` retains zero-initialized
//! semantics for `Shadow` and hash buffers).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use super::*;

/// Byte width of [`HostList::card_budget`]: 64 KiB matches D3D12 default-heap
/// placement alignment and shares the 64 KiB bucket with `ahead` and scratch.
pub(super) const CARD_BUDGET_BYTES: u64 = crate::ahead::SIZE;

/// Byte width of one [`HostList::batch_args`] buffer (`BATCHES * JOBS * SLOT == 64 KiB`).
pub(super) const BATCH_ARGS_BYTES: u64 =
    (BATCHES as u64) * (crate::indirect::batch::JOBS as u64) * (crate::indirect::batch::SLOT as u64);

/// Maximum bytes kept in [`UAV_SPARE`] on >= 32+ GiB hosts.
const UAV_SPARE_MOST: u64 = 256 << 20;

/// Maximum bytes kept in [`UAV_SPARE`] when [`crate::residency::limited_host_ram`] is true.
const UAV_SPARE_LIMITED: u64 = 128 << 20;

/// Largest single scratch UAV buffer rounded to a power of two and cached.
const UAV_SPARE_MAX_ITEM: u64 = 16 << 20;

static UAV_SPARE: Mutex<Spare<ID3D12Resource>> = Mutex::new(Spare::new());

type RetiredBatch = (u64, Vec<(ID3D12Resource, u64)>);
static RETIRED_UAVS: Mutex<VecDeque<RetiredBatch>> = Mutex::new(VecDeque::new());

/// `[hits, misses, kept_count, kept_bytes, trimmed_bytes]`.
pub(crate) static UAV_SPARE_STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// Whether [`HostList`] shares device-local scratch UAV buffers through
/// [`UAV_SPARE`] (`VICTORY_UAV_POOL=0` disables pooling for A/B comparisons).
pub(super) fn uav_pool() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_UAV_POOL").is_none_or(|v| v != "0"))
}

pub(super) fn uav_spare_limit() -> u64 {
    if crate::residency::limited_host_ram() {
        UAV_SPARE_LIMITED
    } else {
        UAV_SPARE_MOST
    }
}

/// Rounds a scratch UAV request to a power-of-two multiple of 64 KiB up to
/// [`UAV_SPARE_MAX_ITEM`] (64 KiB multiples above that), keeping bucket counts
/// small while every buffer keeps `GetDesc().Width == requested_bucket_size`.
pub(super) fn uav_bucket_size(size: u64) -> u64 {
    let min = crate::ahead::SIZE;
    let clamped = size.max(min);
    if clamped <= UAV_SPARE_MAX_ITEM {
        clamped
            .checked_next_power_of_two()
            .unwrap_or_else(|| clamped.next_multiple_of(min))
    } else {
        clamped.next_multiple_of(min)
    }
}

/// Takes a `COMMON`-state device-local UAV buffer of exact `size` bytes from
/// [`UAV_SPARE`], falling back to [`Host::uav_buffer`] (`ahead::card_if_ready`
/// for 64 KiB, then fresh creation).
pub(super) fn take_uav(host: &Host, size: u64) -> Option<ID3D12Resource> {
    if uav_pool()
        && size <= UAV_SPARE_MAX_ITEM
        && let Some(buffer) = UAV_SPARE.lock().unwrap_or_else(|e| e.into_inner()).take(size)
    {
        UAV_SPARE_STATS[0].fetch_add(1, Ordering::Relaxed);
        UAV_SPARE_STATS[2].fetch_sub(1, Ordering::Relaxed);
        UAV_SPARE_STATS[3].fetch_sub(size, Ordering::Relaxed);
        return Some(buffer);
    }
    UAV_SPARE_STATS[1].fetch_add(1, Ordering::Relaxed);
    host.uav_buffer(size)
}

/// Returns `COMMON`-state UAV buffers whose GPU work has completed to
/// [`UAV_SPARE`], freeing any overflow past [`uav_spare_limit`] outside the lock.
pub(super) fn give_uavs(buffers: Vec<(ID3D12Resource, u64)>) {
    if buffers.is_empty() {
        return;
    }
    let pool_on = uav_pool();
    let limit = uav_spare_limit();
    let mut freed = Vec::new();
    {
        let mut spare = UAV_SPARE.lock().unwrap_or_else(|e| e.into_inner());
        for (buffer, size) in buffers {
            let rejected = if pool_on && size <= UAV_SPARE_MAX_ITEM {
                spare.give(buffer, size, limit)
            } else {
                Some(buffer)
            };
            match rejected {
                None => {
                    UAV_SPARE_STATS[2].fetch_add(1, Ordering::Relaxed);
                    UAV_SPARE_STATS[3].fetch_add(size, Ordering::Relaxed);
                }
                Some(buffer) => freed.push(buffer),
            }
        }
    }
    drop(freed);
}

/// Returns `buffers` to [`UAV_SPARE`] once all currently started or queued GPU
/// submissions have completed, or immediately when none are in flight.
pub(super) fn retire_uavs(buffers: Vec<(ID3D12Resource, u64)>) {
    if buffers.is_empty() {
        return;
    }
    if !uav_pool() {
        drop(buffers);
        return;
    }
    let started = STARTED.load(Ordering::Acquire) + crate::queue::queued();
    let finished = FINISHED.load(Ordering::Acquire);
    if started <= finished {
        give_uavs(buffers);
        return;
    }
    RETIRED_UAVS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push_back((started, buffers));
}

/// Drains UAV batches whose in-flight submission fence `finished` has completed.
pub(super) fn drain_retired_uavs(finished: u64) {
    let ready: Vec<Vec<(ID3D12Resource, u64)>> = {
        let mut retired = RETIRED_UAVS.lock().unwrap_or_else(|e| e.into_inner());
        let n = retired.iter().take_while(|(at, _)| *at <= finished).count();
        if n == 0 {
            return;
        }
        retired.drain(..n).map(|(_, list)| list).collect()
    };
    for list in ready {
        give_uavs(list);
    }
}

/// Drops idle scratch UAV buffers under host/VRAM pressure.
pub(super) fn trim_uav_spare() {
    let freed: Vec<(ID3D12Resource, u64)> = {
        let mut spare = UAV_SPARE.lock().unwrap_or_else(|e| e.into_inner());
        if spare.kept.is_empty() {
            return;
        }
        spare.bytes = 0;
        std::mem::take(&mut spare.kept)
    };
    let count = freed.len() as u64;
    let bytes: u64 = freed.iter().map(|(_, s)| *s).sum();
    UAV_SPARE_STATS[2].fetch_sub(count, Ordering::Relaxed);
    UAV_SPARE_STATS[3].fetch_sub(bytes, Ordering::Relaxed);
    UAV_SPARE_STATS[4].fetch_add(bytes, Ordering::Relaxed);
    drop(freed);
}

#[cfg(test)]
mod tests {
    use super::{UAV_SPARE_MAX_ITEM, uav_bucket_size};

    #[test]
    fn bucket_size_rounds_to_power_of_two_multiples_of_64k() {
        assert_eq!(uav_bucket_size(1), 64 << 10);
        assert_eq!(uav_bucket_size(256), 64 << 10);
        assert_eq!(uav_bucket_size(64 << 10), 64 << 10);
        assert_eq!(uav_bucket_size((64 << 10) + 1), 128 << 10);
        assert_eq!(uav_bucket_size(UAV_SPARE_MAX_ITEM), UAV_SPARE_MAX_ITEM);
        assert_eq!(uav_bucket_size(UAV_SPARE_MAX_ITEM + 1), UAV_SPARE_MAX_ITEM + (64 << 10));
    }
}
