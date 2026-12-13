# Domain D1 Audit: GPU Core Performance, Memory, Barriers & Pipelines

Target: Windows 10 22H2 x64 (WDDM 2.7 + Agility SDK 620), RTX 4080 Super (16 GB VRAM, Ada), Ryzen 7 7800X3D (8C/16T), 64 GB DDR5-6000.
All verdicts verified against current files on disk (`crates/victory-gpu/`, `larp-main/`, `vodka-main/`). Zero regressions to `OURS-BETTER` subsystems (`residency.rs`/`residency_priority.rs`, `watch.rs`, `shadow.rs`, `land.rs`, `gpudetile.rs`, `tilepool.rs`/`tiles.rs`, `host.rs` non-blocking `sweep()` + 64 MiB `victory-bury`, `queue/behind.rs`, `list/thin.rs` COM pinning).

---

## Executive Priority Summary

| # | Item | Verdict | Priority | Target Files |
|---|---|---|---|---|
| 1 | `victory-list-*` 8 MiB stack (`#905` `VICTORY_WORKER_STACK_MB`) | **UPSTREAM-BETTER (Crash Fix)** | **P0** | `crates/victory-gpu/src/{pipeline.rs, list/thin.rs}` |
| 2 | Thin-list `Front::leave` & `Recording::drop` pending `UPLOAD`/`EXTERNAL` box leak (`#910`) | **UPSTREAM-BETTER (Leak Fix)** | **P0** | `crates/victory-gpu/src/list/thin.rs:169-183, 764-789` |
| 3 | Enhanced Barrier D3D12 spec fixes (`SYNC_ALL` `0x81`, ID 1331 `global_takes`, `subsumes()`, `NO_ACCESS`) | **UPSTREAM-BETTER (Spec Fix)** | **P0** | `crates/victory-gpu/src/list.rs:2950-3068, 3178-3207` |
| 4 | `VICTORY_OPT_RECORD_PRIORITY` (-3.6 ms/frame on 8C Ryzen) | **NEW** | **P1** | `crates/victory-gpu/src/list.rs`, `host.rs` |
| 5 | NVIDIA 3x VRAM committed-RT fix (`placedrt.rs`, `#3285`, `VICTORY_COMMITTED_RT_PLACED`) | **NEW** | **P1** | `crates/victory-gpu/src/{placedrt.rs, resource.rs, host.rs}` |
| 6 | Thin-list `promote_pending` + inline steal + `progress_waiters` + `WORKER_QUANTUM` + single-`Vec` chunk reuse (`#910`) | **UPSTREAM-BETTER** | **P1** | `crates/victory-gpu/src/{list/thin.rs, queue/behind.rs}` |
| 7 | `drivercache.rs` `QueryVirtualMemoryInformation` (`MemoryRegionInfo`) | **UPSTREAM-BETTER** | **P1** | `crates/victory-gpu/src/drivercache.rs` |
| 8 | Upload/Pool bounded lock-free growth (`refill.rs`, `#677`) | **UPSTREAM-BETTER** | **P1** | `crates/victory-gpu/src/{refill.rs, pool.rs, pooled.rs}` |
| 9 | `ChunkSpare` O(1) LIFO stacks (`#909`) + `HostList` `DIRTY_*` bitmask + `Deferred::clear()` outside-lock COM drops | **UPSTREAM-BETTER** | **P1** | `crates/victory-gpu/src/host.rs:3310-3710, 4901-4960, 11198-11293` |
| 10 | `VICTORY_TEXTURE_ALLOC_INFO_CACHE` (`#758`) + `Ranges.max_free` O(1) block skip (`#870`) | **UPSTREAM-BETTER** | **P1 / P2** | `crates/victory-gpu/src/pool.rs:195-440, 1083-1093` |
| 11 | `descriptor/setnames.rs` (`VICTORY_VIEW_SHAPES` lock-free ring + epoch temporary names) | **NEW** | **P1** | `crates/victory-gpu/src/{descriptor/setnames.rs, descriptor.rs}` |
| 12 | `VICTORY_MEMORY_ORPHANS` (`#468`), `VICTORY_KEEP_MIN_FREE_MB` hysteresis + `Work::wake_targets`, `ownedslab` `may_grow` in `pooled.rs`, `release_stale` buffer null (`#910`), `VICTORY_PSO_PREBIND` | **COMPLEMENTARY / NEW** | **P2** | `memory.rs`, `pipeline/make.rs`, `pooled.rs`, `descriptor/host.rs` |
| — | `ROOT_CONSTANTS_FIRST`/`DENY_UNUSED`, `PACK_COPIES`, `ALIAS_SHARE`, `VIEW_AGE`, `INLINE_SMALL_COPIES`, `UMA_SINGLE_COPY`, `FAST_HEAP_TABLES`, `TEXTURE_AT_CACHE`, `COPY_MEMO`, `TEX_BLOCK_MB`, `CATALOG_MMAP`, `KEEP_WORLD_LOAD` | **SKIP / EQUIVALENT / OURS-BETTER** | **SKIP** | N/A |

---

## Key Implementation Blueprints (D1)

1. **P0 `VICTORY_WORKER_STACK_MB`:** Add `worker_builder()` in `pipeline.rs` (default **8 MiB** native Windows, cap 1024, `0` = OS default) and use it when spawning `victory-list-{i}` in `list/thin.rs:870`.
2. **P0 Thin-list pending box leak:** Add `commands(words)` + `drop_untranslated_boxes(words)` freeing `UPLOAD`/`EXTERNAL` raw boxes in `Front::leave()` (`thin.rs:169`) and on untranslated `inner.chunks` in `Recording::drop()` (`thin.rs:767`).
3. **P0 Enhanced Barrier spec fixes (`list.rs:2950-3207`):** Guard `sa |= SYNC_COMPUTE_SHADING` against `SYNC_ALL (1)`; port `Global::global_takes()` (ID 1331 layout-compatibility + asymmetric `NO_ACCESS` widening to `COMMON -> COMMON`); replace `merge_access` OR-merging in `push_scoped_global` with `Global::subsumes()` deduplication.
4. **P1 `VICTORY_OPT_RECORD_PRIORITY`:** Port `recording_priority()` (`0|1|ab`) in `list.rs` on title `Reset` (raises `NORMAL` recording threads to `THREAD_PRIORITY_HIGHEST`, never lowers `>= HIGHEST`).
5. **P1 `placedrt.rs` (`VICTORY_COMMITTED_RT_PLACED`):** Port `placedrt.rs` for single-sample 2D `R8G8B8A8_UNORM/_SRGB`, `B8G8R8A8_UNORM`, `R10G10B10A2_UNORM` RTs; create dedicated `ALLOW_ONLY_RT_DS_TEXTURES | not_resident()` heap, call `resident(&heap)` + `residency_priority::set_heap(&heap, Critical)` (skipping `resident`/`keep_on_card` on the placed texture!), run `Discard` + `ClearRenderTargetView([0;4])` + layout transition via private `Init` queue.
6. **P1 Thin-list batch scheduling & single-`Vec` reuse:** Unify `Inner` to `chunks: Vec<Vec<u64>>` + `finished: usize`; `Pool::keep(&mut Vec<u64>)` outside-lock drop; `progress_waiters`, `promote_pending()`, inline steal, and `WORKER_QUANTUM = 4` cooperative handoff.
7. **P1 `drivercache.rs`:** Port `QueryVirtualMemoryInformation` (`MemoryRegionInfo`) O(1) VAD extent lookup for `scan_region` / `covers_piece` / `still_view`.
8. **P1 `refill.rs` (`#677`):** Port `Refill` (2s bounded single-owner grow outside mutex) into `pool.rs::Pool::take_with` and `pooled.rs::{SHARED_POOL, CARD_POOL}`.
9. **P1 `host.rs` `ChunkSpare` + `DIRTY_*` + `Deferred::clear()`:** Split `SPARE` into O(1) LIFO `first`/`full` stacks; add `dirty: AtomicU16` on `HostList`; replace `*deferred = Deferred::default()` with capacity-preserving `clear_and_take_drops()` dropping COM objects outside mutex.
10. **P1 `pool.rs` Alloc Info Cache + `max_free`:** Add `RwLock<HashMap<[u64; 6], D3D12_RESOURCE_ALLOCATION_INFO>>` (16,384 cap, `VICTORY_TEXTURE_ALLOC_INFO_CACHE`, default ON) + `Ranges.max_free` O(1) skip.
11. **P1 `descriptor/setnames.rs` (`VICTORY_VIEW_SHAPES`):** Reserve `FRAMED_SHAPE = (SHAPES - 1)` with lock-free recurrence table (`8` frames) + paged ring (256K->1M, 20-bit epoch, 300-frame reuse).
